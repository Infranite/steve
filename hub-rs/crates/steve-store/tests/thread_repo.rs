//! Durable thread storage contract (migration 125): submit idempotency & withdrawal tombstones,
//! per-space serial head CAS, fenced commits, boot recovery, single dispatch per origin,
//! outbound delivery refs, and typed notices.

mod common;

use common::*;
use serde_json::json;
use steve_store::thread;
use steve_store::*;

fn with_steve() -> T {
    let t = fresh();
    t.store
        .bots()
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
    t
}

fn item(s: &Store, title: &str) -> String {
    s.items()
        .create(
            WS,
            &NewItem {
                tags: common::task_tags(s, WS),
                title: title.into(),
                goal: title.into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: Some(steve_types::ItemPhase::Active),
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
        .unwrap()
        .id
}

#[test]
fn submit_idempotency_digest_conflict_and_withdrawal_tombstone() {
    let t = with_steve();
    let s = &t.store;

    let first = s
        .write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws: WS,
                    space: thread::MAIN_SPACE,
                    actor_key: "u1",
                    submit_key: "cid_1",
                    payload_digest: "digest_a",
                    text: "hello",
                    item_id: None,
                    meta: &json!({}),
                    user_id: Some("u1"),
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task: true,
                    dedup_in_flight: true,
                    validate_refs: true,
                },
            )
        })
        .unwrap();
    let SubmitOutcome::Accepted {
        message_id,
        task_id,
        input_seq,
    } = first
    else {
        panic!("expected accepted");
    };
    assert!(task_id.is_some());
    assert_eq!(input_seq, 1);

    // Same key + same digest -> idempotent duplicate
    let dup = s
        .write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws: WS,
                    space: thread::MAIN_SPACE,
                    actor_key: "u1",
                    submit_key: "cid_1",
                    payload_digest: "digest_a",
                    text: "hello",
                    item_id: None,
                    meta: &json!({}),
                    user_id: Some("u1"),
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task: true,
                    dedup_in_flight: true,
                    validate_refs: true,
                },
            )
        })
        .unwrap();
    assert_eq!(
        dup,
        SubmitOutcome::Duplicate {
            message_id: message_id.clone(),
            task_id,
            input_seq: 1,
            in_flight: false,
        }
    );

    // Same key + different digest -> Conflict
    let conflict = s
        .write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws: WS,
                    space: thread::MAIN_SPACE,
                    actor_key: "u1",
                    submit_key: "cid_1",
                    payload_digest: "digest_b",
                    text: "changed",
                    item_id: None,
                    meta: &json!({}),
                    user_id: Some("u1"),
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task: true,
                    dedup_in_flight: true,
                    validate_refs: true,
                },
            )
        })
        .unwrap();
    assert_eq!(
        conflict,
        SubmitOutcome::Conflict {
            reason: "payload_mismatch"
        }
    );

    // Withdraw while queued -> hidden tombstone retained and blocks retry forever
    let wd = s
        .write(|w| thread::withdraw_queued(w, WS, &message_id))
        .unwrap();
    assert!(matches!(wd, WithdrawOutcome::Withdrawn { .. }));
    let tomb = s.messages().get(&message_id).unwrap().unwrap();
    assert_eq!(tomb.meta["hidden"], json!(true));
    assert_eq!(tomb.meta["withdrawn"], json!(true));

    let retry_after_wd = s
        .write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws: WS,
                    space: thread::MAIN_SPACE,
                    actor_key: "u1",
                    submit_key: "cid_1",
                    payload_digest: "digest_a",
                    text: "hello",
                    item_id: None,
                    meta: &json!({}),
                    user_id: Some("u1"),
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task: true,
                    dedup_in_flight: true,
                    validate_refs: true,
                },
            )
        })
        .unwrap();
    assert_eq!(
        retry_after_wd,
        SubmitOutcome::Conflict {
            reason: "withdrawn"
        }
    );
}

#[test]
fn claim_head_serial_fenced_commit_and_boot_recovery() {
    let t = with_steve();
    let s = &t.store;

    let mut mids = Vec::new();
    for (i, key) in ["k1", "k2", "k3"].iter().enumerate() {
        let out = s
            .write(|w| {
                thread::submit_message(
                    w,
                    &SubmitInput {
                        ws: WS,
                        space: thread::MAIN_SPACE,
                        actor_key: "u1",
                        submit_key: key,
                        payload_digest: key,
                        text: &format!("q{i}"),
                        item_id: None,
                        meta: &json!({}),
                        user_id: Some("u1"),
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        ref_item_ids: &[],
                        refs_json: None,
                        file_ids: &[],
                        files_json: None,
                        mentions_json: None,
                        enqueue_task: true,
                        dedup_in_flight: true,
                        validate_refs: false,
                    },
                )
            })
            .unwrap();
        let SubmitOutcome::Accepted { message_id, .. } = out else {
            panic!("expected accepted");
        };
        mids.push(message_id);
    }

    // Per-space serial head CAS: only head (k1) can be claimed; second claim returns None.
    let t1 = s
        .write(|w| thread::claim_head(w, WS, thread::MAIN_SPACE, "lease_1", 10))
        .unwrap()
        .expect("head claimed");
    assert_eq!(t1.origin_message_id, mids[0]);
    assert!(
        s.write(|w| thread::claim_head(w, WS, thread::MAIN_SPACE, "lease_2", 11))
            .unwrap()
            .is_none()
    );

    // Wrong lease or stale generation is fenced with 0 writes.
    let fenced = s
        .write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &t1.id,
                    lease_token: "wrong_lease",
                    expected_generation: t1.generation,
                    allow_cancelled_stop: false,
                    outcome: "answered",
                    reply_text: Some("stale"),
                    existing_reply_id: None,
                    reply_item_id: None,
                    reply_meta: &json!({}),
                    error_code: None,
                    route_kind: "answer",
                    model_kind: "answer",
                    route_guard: None,
                    route_model: None,
                    route_confidence: Some(0.9),
                    route_signals: &[],
                    route_ms: 10,
                    route_outcome: None,
                    item_id: None,
                    dispatch: ReceiptDispatch::NoDispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: Some("u1"),
                    project_id: None,
                    answer_model: None,
                    harness: None,
                    harness_session: None,
                    tools: 0,
                    turns: 0,
                    first_text_ms: None,
                    error_detail: None,
                    record_attention_commit: true,
                },
            )
        })
        .unwrap();
    assert_eq!(fenced, CommitOutcome::Fenced);

    // Valid commit settles t1 and unlocks head t2.
    let committed = s
        .write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &t1.id,
                    lease_token: "lease_1",
                    expected_generation: t1.generation,
                    allow_cancelled_stop: false,
                    outcome: "answered",
                    reply_text: Some("a0"),
                    existing_reply_id: None,
                    reply_item_id: None,
                    reply_meta: &json!({}),
                    error_code: None,
                    route_kind: "answer",
                    model_kind: "answer",
                    route_guard: None,
                    route_model: None,
                    route_confidence: Some(0.9),
                    route_signals: &["q".into()],
                    route_ms: 12,
                    route_outcome: None,
                    item_id: None,
                    dispatch: ReceiptDispatch::NoDispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: Some("u1"),
                    project_id: None,
                    answer_model: None,
                    harness: Some("claude-code"),
                    harness_session: Some("sess_1"),
                    tools: 2,
                    turns: 1,
                    first_text_ms: Some(50),
                    error_detail: None,
                    record_attention_commit: true,
                },
            )
        })
        .unwrap();
    assert!(matches!(committed, CommitOutcome::Committed { .. }));
    let it = item(s, "转成事项");
    let DispatchClaim::Claimed(d_ov) = s
        .write(|w| thread::claim_dispatch(w, WS, &mids[0], "create_item", false, 19))
        .unwrap()
    else {
        panic!("expected claimed dispatch");
    };
    s.write(|w| thread::settle_dispatch(w, &d_ov.id, "applied", Some(&it), None, 19))
        .unwrap();
    assert!(
        s.write(|w| {
            thread::update_receipt_override(
                w,
                &mids[0],
                "to_item",
                Some(&it),
                ReceiptDispatch::Dispatched(&d_ov.id),
                20,
            )
        })
        .unwrap()
    );
    assert!(
        !s.write(|w| {
            thread::update_receipt_override(
                w,
                &mids[0],
                "to_inline",
                None,
                ReceiptDispatch::NoDispatch,
                21,
            )
        })
        .unwrap()
    );
    let rcpt = s
        .read(|r| thread::receipt_by_origin(r, &mids[0]))
        .unwrap()
        .unwrap();
    assert_eq!(rcpt.route_override.as_deref(), Some("to_item"));
    assert_eq!(rcpt.item_id.as_deref(), Some(it.as_str()));
    assert_eq!(rcpt.dispatch_ref_id.as_deref(), Some(d_ov.id.as_str()));

    // Claim t2, simulate crash -> recovery settles t2 as 'unknown' and leaves t3 'queued'.
    let t2 = s
        .write(|w| thread::claim_head(w, WS, thread::MAIN_SPACE, "lease_crash", 30))
        .unwrap()
        .expect("t2 claimed");
    assert_eq!(t2.origin_message_id, mids[1]);
    let recovered = s
        .write(|w| thread::recover_claimed_tasks(w, "crash unknown", 40))
        .unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].task_id, t2.id);
    let r2 = s
        .read(|r| thread::receipt_by_task(r, &t2.id))
        .unwrap()
        .unwrap();
    assert_eq!(r2.outcome, "unknown");
    let t3 = s
        .write(|w| thread::claim_head(w, WS, thread::MAIN_SPACE, "lease_3", 50))
        .unwrap()
        .expect("t3 still queued");
    assert_eq!(t3.origin_message_id, mids[2]);
}

#[test]
fn dispatch_delivery_and_notice_contracts() {
    let t = with_steve();
    let s = &t.store;
    let it = item(s, "改按钮");

    // Dispatch claim is unique per (ws, origin, effect_kind) and cascades on item delete.
    let c1 = s
        .write(|w| thread::claim_dispatch(w, WS, "msg_a", "create_item", true, 1))
        .unwrap();
    let DispatchClaim::Claimed(d) = c1 else {
        panic!("expected claimed");
    };
    s.write(|w| thread::settle_dispatch(w, &d.id, "applied", Some(&it), Some("msg_r"), 2))
        .unwrap();
    let c2 = s
        .write(|w| thread::claim_dispatch(w, WS, "msg_a", "create_item", false, 3))
        .unwrap();
    assert!(matches!(c2, DispatchClaim::Existing(e) if e.target_item_id.as_deref() == Some(&it)));
    assert!(
        s.write(|w| thread::set_dispatch_follow(w, &it, false))
            .unwrap()
    );
    s.write(|w| thread::set_dispatch_last_post(w, &it, 9))
        .unwrap();
    let fetched = s
        .read(|r| thread::dispatch_by_item(r, &it))
        .unwrap()
        .unwrap();
    assert_eq!((fetched.follow, fetched.last_post), (false, Some(9)));
    s.items().remove(&it).unwrap();
    assert!(
        s.read(|r| thread::dispatch_by_item(r, &it))
            .unwrap()
            .is_none()
    );

    // Delivery ref blocks a second send once settled as 'unknown' or 'sent'.
    let dc1 = s
        .write(|w| {
            thread::claim_delivery_ref(w, WS, "chan:sp1", "msg_o", "said", "conv:msg_o:said", 1)
        })
        .unwrap();
    assert!(matches!(dc1, DeliveryRefClaim::Claimed(_)));
    s.write(|w| {
        thread::settle_delivery_ref(w, WS, "chan:sp1", "msg_o", "said", "unknown", None, 2)
    })
    .unwrap();
    let dc2 = s
        .write(|w| {
            thread::claim_delivery_ref(
                w,
                WS,
                "chan:sp1",
                "msg_o",
                "failure_note",
                "conv:msg_o:failure_note",
                3,
            )
        })
        .unwrap();
    assert!(matches!(dc2, DeliveryRefClaim::Blocked(_)));

    // Notices: later release supersedes open release failure; closing an item-less failure marks its host line closed.
    let n1_id = s
        .write(|w| {
            notify::post_in(
                w,
                WS,
                "release",
                notify::NoticeClass::item_fail("ST-1"),
                "fail 1",
            )
        })
        .unwrap();
    let _n2_id = s
        .write(|w| {
            notify::post_in(
                w,
                WS,
                "release",
                notify::NoticeClass::success(Some("ST-1")),
                "ok",
            )
        })
        .unwrap();
    let list = s.read(|r| thread::list_notices(r, WS, 10)).unwrap();
    assert_eq!(list.len(), 2);
    assert!(
        list.iter()
            .find(|n| n.id == n1_id)
            .unwrap()
            .closed_at
            .is_some()
    );

    let cause = notify::NoticeCause::UnlinkedRelease { version: "0.0.1" };
    let n3_id = s
        .write(|w| {
            notify::post_in(
                w,
                WS,
                "release",
                notify::NoticeClass::itemless_fail(cause),
                "fail unlinked",
            )
        })
        .unwrap();
    s.write(|w| notify::close_cause_in(w, WS, cause, notify::NoticeCloseReason::Recovered, 30))
        .unwrap();
    let n3 = s
        .read(|r| thread::list_notices(r, WS, 10))
        .unwrap()
        .into_iter()
        .find(|n| n.id == n3_id)
        .unwrap();
    assert!(n3.closed_at.is_some());
    assert_eq!(n3.closed_by.as_deref(), Some("recovered"));
    // Host line view reflects closed=true via thread_notices.
    let host_mid = n3.host_message_id.unwrap();
    let view = s
        .read(|r| r.message_views().of(WS, std::slice::from_ref(&host_mid)))
        .unwrap();
    let meta: serde_json::Value = serde_json::to_value(&view[0].meta).unwrap();
    assert_eq!(meta["notice"]["closed"], json!(true));
}

#[test]
fn receipt_dispatch_contract_enforces_real_refs() {
    let t = with_steve();
    let s = &t.store;
    let it = item(s, "已有事项");

    let submit_and_claim = |key: &str, text: &str, lease: &str| {
        let SubmitOutcome::Accepted { message_id, .. } = s
            .write(|w| {
                thread::submit_message(
                    w,
                    &SubmitInput {
                        ws: WS,
                        space: thread::MAIN_SPACE,
                        actor_key: "u1",
                        submit_key: key,
                        payload_digest: key,
                        text,
                        item_id: None,
                        meta: &json!({}),
                        user_id: Some("u1"),
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        ref_item_ids: &[],
                        refs_json: None,
                        file_ids: &[],
                        files_json: None,
                        mentions_json: None,
                        enqueue_task: true,
                        dedup_in_flight: true,
                        validate_refs: false,
                    },
                )
            })
            .unwrap()
        else {
            panic!("expected accepted");
        };
        let task = s
            .write(|w| thread::claim_head(w, WS, thread::MAIN_SPACE, lease, 10))
            .unwrap()
            .expect("claimed");
        (message_id, task)
    };

    // 1. Handed-off create_item receipt: NoDispatch and nonexistent refs are rejected; real ref commits.
    let (m_create, t_create) = submit_and_claim("k_create", "建个事项", "l_create");
    let commit_with = |task: &ThreadTask,
                       lease: &str,
                       outcome: &str,
                       route_kind: &str,
                       item_id: Option<&str>,
                       dispatch: ReceiptDispatch<'_>| {
        s.write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &task.id,
                    lease_token: lease,
                    expected_generation: task.generation,
                    allow_cancelled_stop: false,
                    outcome,
                    reply_text: Some("ok"),
                    existing_reply_id: None,
                    reply_item_id: item_id,
                    reply_meta: &json!({}),
                    error_code: None,
                    route_kind,
                    model_kind: route_kind,
                    route_guard: None,
                    route_model: None,
                    route_confidence: Some(1.0),
                    route_signals: &[],
                    route_ms: 1,
                    route_outcome: None,
                    item_id,
                    dispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: Some("u1"),
                    project_id: None,
                    answer_model: None,
                    harness: None,
                    harness_session: None,
                    tools: 0,
                    turns: 0,
                    first_text_ms: None,
                    error_detail: None,
                    record_attention_commit: false,
                },
            )
        })
    };

    assert!(matches!(
        commit_with(
            &t_create,
            "l_create",
            "handed_off",
            "item",
            Some(&it),
            ReceiptDispatch::NoDispatch,
        ),
        Err(StoreError::Rejected(_))
    ));
    assert!(matches!(
        commit_with(
            &t_create,
            "l_create",
            "handed_off",
            "item",
            Some(&it),
            ReceiptDispatch::Dispatched("disp_missing"),
        ),
        Err(StoreError::Rejected(_))
    ));
    let DispatchClaim::Claimed(d_create) = s
        .write(|w| thread::claim_dispatch(w, WS, &m_create, "create_item", false, 11))
        .unwrap()
    else {
        panic!("expected claimed create_item");
    };
    s.write(|w| thread::settle_dispatch(w, &d_create.id, "applied", Some(&it), None, 12))
        .unwrap();
    let CommitOutcome::Committed { receipt, .. } = commit_with(
        &t_create,
        "l_create",
        "handed_off",
        "item",
        Some(&it),
        ReceiptDispatch::Dispatched(&d_create.id),
    )
    .unwrap() else {
        panic!("expected committed create receipt");
    };
    assert_eq!(
        receipt.dispatch_ref_id.as_deref(),
        Some(d_create.id.as_str())
    );

    // 2. Handed-off append_item receipt links its durable append_item dispatch ref.
    let (m_append, t_append) = submit_and_claim("k_append", "补充一下", "l_append");
    let DispatchClaim::Claimed(d_append) = s
        .write(|w| thread::claim_dispatch(w, WS, &m_append, "append_item", false, 13))
        .unwrap()
    else {
        panic!("expected claimed append_item");
    };
    s.write(|w| thread::settle_dispatch(w, &d_append.id, "applied", Some(&it), None, 14))
        .unwrap();
    let CommitOutcome::Committed { receipt, .. } = commit_with(
        &t_append,
        "l_append",
        "handed_off",
        "supplement",
        Some(&it),
        ReceiptDispatch::Dispatched(&d_append.id),
    )
    .unwrap() else {
        panic!("expected committed append receipt");
    };
    assert_eq!(
        receipt.dispatch_ref_id.as_deref(),
        Some(d_append.id.as_str())
    );
    assert_eq!(
        s.read(|r| thread::dispatch_by_id(r, &d_append.id))
            .unwrap()
            .unwrap()
            .effect_kind,
        "append_item"
    );

    // 3. Plain reply receipt uses explicit NoDispatch and leaves dispatch_ref_id NULL.
    let (_m_plain, t_plain) = submit_and_claim("k_plain", "你好", "l_plain");
    let CommitOutcome::Committed { receipt, .. } = commit_with(
        &t_plain,
        "l_plain",
        "answered",
        "answer",
        None,
        ReceiptDispatch::NoDispatch,
    )
    .unwrap() else {
        panic!("expected committed plain receipt");
    };
    assert_eq!(receipt.dispatch_ref_id, None);
}

#[test]
fn claiming_a_held_message_places_it_after_the_preceding_reply() {
    let t = with_steve();
    let s = &t.store;
    let submit = |key: &str, text: &str| {
        let SubmitOutcome::Accepted { message_id, .. } = s
            .write(|w| {
                thread::submit_message(
                    w,
                    &SubmitInput {
                        ws: WS,
                        space: "steve",
                        actor_key: "u1",
                        submit_key: key,
                        payload_digest: key,
                        text,
                        item_id: None,
                        meta: &serde_json::Value::Null,
                        user_id: Some("u1"),
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        ref_item_ids: &[],
                        refs_json: None,
                        file_ids: &[],
                        files_json: None,
                        mentions_json: None,
                        enqueue_task: true,
                        dedup_in_flight: true,
                        validate_refs: false,
                    },
                )
            })
            .unwrap()
        else {
            panic!("expected accepted");
        };
        message_id
    };

    let m1 = submit("k_hold_1", "慢慢说");
    let t1 = s
        .write(|w| thread::claim_head(w, WS, "steve", "lease_1", 100))
        .unwrap()
        .unwrap();
    let m2 = submit("k_hold_2", "排队一");
    let m3 = submit("k_hold_3", "排队二");
    assert_eq!(
        s.write(|w| thread::edit_queued(w, WS, &m2, "排队一改过", "k_hold_2_ed"))
            .unwrap(),
        EditQueuedOutcome::Updated
    );
    assert!(matches!(
        s.write(|w| thread::withdraw_queued(w, WS, &m3)).unwrap(),
        WithdrawOutcome::Withdrawn { .. }
    ));

    // Preceding turn stops and writes its reply; m2 is still queued.
    let stop_meta = json!({"origin": m1, "stopped": true});
    let committed = s
        .write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &t1.id,
                    lease_token: "lease_1",
                    expected_generation: t1.generation,
                    allow_cancelled_stop: true,
                    outcome: "stopped",
                    reply_text: Some("好，停下了。要我换个方式就直接说。"),
                    existing_reply_id: None,
                    reply_item_id: None,
                    reply_meta: &stop_meta,
                    error_code: None,
                    route_kind: "answer",
                    model_kind: "answer",
                    route_guard: None,
                    route_model: None,
                    route_confidence: None,
                    route_signals: &[],
                    route_ms: 0,
                    route_outcome: None,
                    item_id: None,
                    dispatch: ReceiptDispatch::NoDispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: Some("u1"),
                    project_id: None,
                    answer_model: None,
                    harness: None,
                    harness_session: None,
                    tools: 0,
                    turns: 0,
                    first_text_ms: None,
                    error_detail: None,
                    record_attention_commit: false,
                },
            )
        })
        .unwrap();
    assert!(matches!(committed, CommitOutcome::Committed { .. }));

    // Claiming the held message advances its created timestamp strictly after the stop reply,
    // and its reply follows strictly after it.
    let t2 = s
        .write(|w| thread::claim_head(w, WS, "steve", "lease_2", 100))
        .unwrap()
        .unwrap();
    assert_eq!(t2.origin_message_id, m2);
    let reply_meta = json!({"origin": m2});
    let committed2 = s
        .write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &t2.id,
                    lease_token: "lease_2",
                    expected_generation: t2.generation,
                    allow_cancelled_stop: false,
                    outcome: "answered",
                    reply_text: Some("评论是纯文本。"),
                    existing_reply_id: None,
                    reply_item_id: None,
                    reply_meta: &reply_meta,
                    error_code: None,
                    route_kind: "answer",
                    model_kind: "answer",
                    route_guard: None,
                    route_model: None,
                    route_confidence: None,
                    route_signals: &[],
                    route_ms: 0,
                    route_outcome: None,
                    item_id: None,
                    dispatch: ReceiptDispatch::NoDispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: Some("u1"),
                    project_id: None,
                    answer_model: None,
                    harness: None,
                    harness_session: None,
                    tools: 0,
                    turns: 0,
                    first_text_ms: None,
                    error_detail: None,
                    record_attention_commit: false,
                },
            )
        })
        .unwrap();
    assert!(matches!(committed2, CommitOutcome::Committed { .. }));

    let (views, _) = s
        .read(|r| {
            r.message_views().history(
                WS,
                &steve_store::views::Page {
                    before: None,
                    limit: 20,
                },
            )
        })
        .unwrap();
    let texts: Vec<&str> = views.iter().rev().map(|v| v.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "慢慢说",
            "好，停下了。要我换个方式就直接说。",
            "排队一改过",
            "评论是纯文本。",
        ]
    );
}

#[test]
fn submit_message_dedups_inflight_same_digest_and_releases_after_terminal() {
    let t = with_steve();
    let s = &t.store;

    let submit_one = |space: &str,
                      actor_key: &str,
                      submit_key: &str,
                      payload_digest: &str,
                      text: &str,
                      enqueue_task: bool| {
        s.write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws: WS,
                    space,
                    actor_key,
                    submit_key,
                    payload_digest,
                    text,
                    item_id: None,
                    meta: &json!({}),
                    user_id: (!actor_key.is_empty()).then_some(actor_key),
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task,
                    dedup_in_flight: true,
                    validate_refs: false,
                },
            )
        })
        .unwrap()
    };

    // 1. First submission -> Accepted.
    let SubmitOutcome::Accepted {
        message_id: m1,
        task_id: t1,
        input_seq: seq1,
    } = submit_one(thread::MAIN_SPACE, "u1", "k1", "d_same", "查一下磁盘", true)
    else {
        panic!("expected first submit to be accepted");
    };
    let t1_id = t1.clone().expect("queued task id");

    // 2. Resend with a DIFFERENT submit_key while task is queued -> Duplicate reusing m1/t1.
    let dup_queued = submit_one(thread::MAIN_SPACE, "u1", "k2", "d_same", "查一下磁盘", true);
    assert!(
        matches!(
            &dup_queued,
            SubmitOutcome::Duplicate {
                message_id,
                task_id,
                input_seq,
                in_flight: true,
            } if message_id == &m1 && task_id.as_deref() == Some(t1_id.as_str()) && *input_seq == seq1
        ),
        "queued resend with new submit_key should dedup, got {dup_queued:?}"
    );
    // Retrying with the SAME submit_key stays an idempotent same-key replay (`in_flight: false`).
    let dup_same_key = submit_one(thread::MAIN_SPACE, "u1", "k1", "d_same", "查一下磁盘", true);
    assert!(
        matches!(
            &dup_same_key,
            SubmitOutcome::Duplicate {
                message_id,
                in_flight: false,
                ..
            } if message_id == &m1
        ),
        "same submit_key retry must report in_flight: false, got {dup_same_key:?}"
    );
    assert_eq!(
        s.messages()
            .list(WS, thread::MAIN_SPACE, 200)
            .unwrap()
            .len(),
        1
    );

    // 3. Claim task (now claimed) and resend with another submit_key -> still Duplicate.
    let claimed = s
        .write(|w| thread::claim_head(w, WS, thread::MAIN_SPACE, "lease_dedup", 10))
        .unwrap()
        .expect("claimed head");
    assert_eq!(claimed.id, t1_id);
    let dup_claimed = submit_one(thread::MAIN_SPACE, "u1", "k3", "d_same", "查一下磁盘", true);
    assert!(
        matches!(
            &dup_claimed,
            SubmitOutcome::Duplicate {
                message_id,
                task_id,
                input_seq,
                in_flight: true,
            } if message_id == &m1 && task_id.as_deref() == Some(t1_id.as_str()) && *input_seq == seq1
        ),
        "claimed resend with new submit_key should dedup, got {dup_claimed:?}"
    );

    // 4. Isolation axes while claimed: different actor / different space / different digest / enqueue_task=false.
    assert!(matches!(
        submit_one(
            thread::MAIN_SPACE,
            "u2",
            "k_u2",
            "d_same",
            "查一下磁盘",
            true
        ),
        SubmitOutcome::Accepted { .. }
    ));
    assert!(matches!(
        submit_one("chan:sp_other", "u1", "k_sp", "d_same", "查一下磁盘", true),
        SubmitOutcome::Accepted { .. }
    ));
    assert!(matches!(
        submit_one(
            thread::MAIN_SPACE,
            "u1",
            "k_diff",
            "d_other",
            "看下日志",
            true
        ),
        SubmitOutcome::Accepted { .. }
    ));
    assert!(matches!(
        submit_one(
            thread::MAIN_SPACE,
            "u1",
            "k_notask",
            "d_same",
            "查一下磁盘",
            false
        ),
        SubmitOutcome::Accepted { .. }
    ));

    // 5. Settle the original claimed task -> new identical submission is Accepted!
    let settled = s
        .write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &claimed.id,
                    lease_token: "lease_dedup",
                    expected_generation: claimed.generation,
                    allow_cancelled_stop: false,
                    outcome: "answered",
                    reply_text: Some("ok"),
                    existing_reply_id: None,
                    reply_item_id: None,
                    reply_meta: &json!({}),
                    error_code: None,
                    route_kind: "answer",
                    model_kind: "answer",
                    route_guard: None,
                    route_model: None,
                    route_confidence: None,
                    route_signals: &[],
                    route_ms: 0,
                    route_outcome: None,
                    item_id: None,
                    dispatch: ReceiptDispatch::NoDispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: Some("u1"),
                    project_id: None,
                    answer_model: None,
                    harness: None,
                    harness_session: None,
                    tools: 0,
                    turns: 0,
                    first_text_ms: None,
                    error_detail: None,
                    record_attention_commit: false,
                },
            )
        })
        .unwrap();
    assert!(matches!(settled, CommitOutcome::Committed { .. }));
    let after_settle = submit_one(thread::MAIN_SPACE, "u1", "k4", "d_same", "查一下磁盘", true);
    assert!(
        matches!(&after_settle, SubmitOutcome::Accepted { message_id, .. } if message_id != &m1),
        "identical message after task settlement must be accepted, got {after_settle:?}"
    );

    // 6. edit_queued updates active digest; withdraw_queued releases digest for new submit_key while keeping old key Conflict.
    let sp_q = "chan:sp_edit_wd";
    let SubmitOutcome::Accepted {
        message_id: m_orig,
        task_id: t_orig,
        ..
    } = submit_one(sp_q, "u1", "k_orig", "d_orig", "orig", true)
    else {
        panic!("expected accepted");
    };
    assert_eq!(
        s.write(|w| thread::edit_queued(w, WS, &m_orig, "edited", "d_edited"))
            .unwrap(),
        EditQueuedOutcome::Updated
    );
    assert!(matches!(
        submit_one(sp_q, "u1", "k_orig_resend", "d_orig", "orig", true),
        SubmitOutcome::Accepted { .. }
    ));
    let dup_edited = submit_one(sp_q, "u1", "k_edited_resend", "d_edited", "edited", true);
    assert!(
        matches!(
            &dup_edited,
            SubmitOutcome::Duplicate { message_id, task_id, in_flight: true, .. }
                if message_id == &m_orig && task_id == &t_orig
        ),
        "edited queued digest should dedup, got {dup_edited:?}"
    );
    assert!(matches!(
        s.write(|w| thread::withdraw_queued(w, WS, &m_orig))
            .unwrap(),
        WithdrawOutcome::Withdrawn { .. }
    ));
    assert!(matches!(
        submit_one(sp_q, "u1", "k_after_wd", "d_edited", "edited", true),
        SubmitOutcome::Accepted { .. }
    ));
    assert_eq!(
        submit_one(sp_q, "u1", "k_orig", "d_orig", "orig", true),
        SubmitOutcome::Conflict {
            reason: "withdrawn"
        }
    );
}

#[test]
fn submit_message_skips_inflight_dedup_when_actor_key_empty() {
    let t = with_steve();
    let s = &t.store;
    let submit_anon = |submit_key: &str, text: &str, dedup_in_flight: bool| {
        s.write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws: WS,
                    space: "chan:sp_anon",
                    actor_key: "",
                    submit_key,
                    payload_digest: "d_same",
                    text,
                    item_id: None,
                    meta: &json!({}),
                    user_id: None,
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task: true,
                    dedup_in_flight,
                    validate_refs: false,
                },
            )
        })
        .unwrap()
    };

    let SubmitOutcome::Accepted {
        message_id: m1,
        task_id: t1,
        ..
    } = submit_anon("k_anon_1", "在吗", true)
    else {
        panic!("expected first anonymous submit to be accepted");
    };
    let m2_outcome = submit_anon("k_anon_2", "在吗", true);
    assert!(
        matches!(&m2_outcome, SubmitOutcome::Accepted { message_id, .. } if message_id != &m1),
        "empty actor_key must fail open without cross-user in-flight dedup, got {m2_outcome:?}"
    );
    let _ = t1;

    // Step 1 exact same submit_key replay still stays idempotent (`in_flight: false`).
    let replay = submit_anon("k_anon_1", "在吗", true);
    assert!(
        matches!(
            &replay,
            SubmitOutcome::Duplicate {
                message_id,
                in_flight: false,
                ..
            } if message_id == &m1
        ),
        "exact same submit_key must remain idempotent even with empty actor_key, got {replay:?}"
    );

    // Explicitly passing `dedup_in_flight: false` skips Step 2b even for identified actors,
    // while keeping Step 1 same-key idempotency intact.
    let submit_identified = |submit_key: &str, dedup_in_flight: bool| {
        s.write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws: WS,
                    space: "chan:sp_anon",
                    actor_key: "party:pty_rich",
                    submit_key,
                    payload_digest: "d_rich_same",
                    text: "[消息]",
                    item_id: None,
                    meta: &json!({}),
                    user_id: None,
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task: true,
                    dedup_in_flight,
                    validate_refs: false,
                },
            )
        })
        .unwrap()
    };
    let SubmitOutcome::Accepted { message_id: r1, .. } = submit_identified("k_rich_1", false)
    else {
        panic!("expected accepted");
    };
    let r2 = submit_identified("k_rich_2", false);
    assert!(
        matches!(&r2, SubmitOutcome::Accepted { message_id, .. } if message_id != &r1),
        "dedup_in_flight=false must bypass Step 2b for rich/quoted turns, got {r2:?}"
    );
    let r1_replay = submit_identified("k_rich_1", false);
    assert!(matches!(
        &r1_replay,
        SubmitOutcome::Duplicate { message_id, in_flight: false, .. } if message_id == &r1
    ));
}

#[test]
fn main_thread_steve_messages_require_non_empty_meta_or_item_and_commit_reply_populates_meta() {
    let t = with_steve();
    let s = &t.store;
    let it = item(s, "linked item");

    // All three write entrypoints must reject untyped Steve main-thread rows with StoreError::UntypedSteveMessage.
    let untyped_values = [
        serde_json::Value::Null,
        json!({}),
        json!(""),
        json!("bad"),
        json!(true),
        json!(1),
        json!([]),
    ];
    for bad_meta in &untyped_values {
        let err_add = s
            .messages()
            .add(
                WS,
                "steve",
                "untyped via add",
                None,
                bad_meta,
                thread::MAIN_SPACE,
            )
            .unwrap_err();
        assert!(
            matches!(err_add, StoreError::UntypedSteveMessage),
            "messages().add with {bad_meta:?} should fail with UntypedSteveMessage, got {err_add:?}"
        );

        let err_append = s
            .write(|w| {
                steve_store::append_message(
                    w,
                    WS,
                    "steve",
                    "untyped via append",
                    None,
                    bad_meta,
                    thread::MAIN_SPACE,
                )
            })
            .unwrap_err();
        assert!(
            matches!(err_append, StoreError::UntypedSteveMessage),
            "append_message with {bad_meta:?} should fail with UntypedSteveMessage, got {err_append:?}"
        );

        let err_ev = s
            .write(|w| {
                MessageEvidence(w).add(
                    WS,
                    "steve",
                    "untyped via evidence",
                    None,
                    bad_meta,
                    thread::MAIN_SPACE,
                )
            })
            .unwrap_err();
        assert!(
            matches!(err_ev, StoreError::UntypedSteveMessage),
            "MessageEvidence::add with {bad_meta:?} should fail with UntypedSteveMessage, got {err_ev:?}"
        );
    }
    assert!(
        s.messages()
            .list(WS, thread::MAIN_SPACE, 50)
            .unwrap()
            .is_empty()
    );

    // Item-linked Steve messages, user messages, non-main space messages, and typed main-thread
    // Steve messages are all allowed.
    assert!(
        s.messages()
            .add(
                WS,
                "steve",
                "item update",
                Some(&it),
                &json!({}),
                thread::MAIN_SPACE
            )
            .is_ok()
    );
    assert!(
        s.messages()
            .add(
                WS,
                "me",
                "hello",
                None,
                &serde_json::Value::Null,
                thread::MAIN_SPACE
            )
            .is_ok()
    );
    assert!(
        s.messages()
            .add(WS, "steve", "channel msg", None, &json!({}), "chan:sp_1")
            .is_ok()
    );
    assert!(
        s.messages()
            .add(
                WS,
                "steve",
                "welcome",
                None,
                &json!({"onboard": true}),
                thread::MAIN_SPACE
            )
            .is_ok()
    );

    // `commit_reply` with `reply_meta = Null` or non-object still writes `origin`, `run`, `receipt`,
    // and passes the guard instead of being rejected or persisted with NULL meta.
    let sub_null = s
        .write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws: WS,
                    space: thread::MAIN_SPACE,
                    actor_key: "u1",
                    submit_key: "k_null_reply",
                    payload_digest: "d_null",
                    text: "question 1",
                    item_id: None,
                    meta: &json!({}),
                    user_id: Some("u1"),
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task: true,
                    dedup_in_flight: true,
                    validate_refs: false,
                },
            )
        })
        .unwrap();
    let SubmitOutcome::Accepted {
        message_id: q1_id,
        task_id: Some(t1_id),
        ..
    } = sub_null
    else {
        panic!("expected accepted");
    };
    let claimed = s
        .write(|w| thread::claim_head(w, WS, thread::MAIN_SPACE, "lease_null", 10))
        .unwrap()
        .expect("claimed");
    assert_eq!(claimed.id, t1_id);
    let CommitOutcome::Committed {
        reply_message_id: Some(r1_id),
        receipt: rcpt1_id,
        ..
    } = s
        .write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &claimed.id,
                    lease_token: "lease_null",
                    expected_generation: claimed.generation,
                    allow_cancelled_stop: false,
                    outcome: "answered",
                    reply_text: Some("normal answer with null meta"),
                    existing_reply_id: None,
                    reply_item_id: None,
                    reply_meta: &serde_json::Value::Null,
                    error_code: None,
                    route_kind: "answer",
                    model_kind: "answer",
                    route_guard: None,
                    route_model: None,
                    route_confidence: None,
                    route_signals: &[],
                    route_ms: 0,
                    route_outcome: None,
                    item_id: None,
                    dispatch: ReceiptDispatch::NoDispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: Some("u1"),
                    project_id: None,
                    answer_model: None,
                    harness: None,
                    harness_session: None,
                    tools: 0,
                    turns: 0,
                    first_text_ms: None,
                    error_detail: None,
                    record_attention_commit: true,
                },
            )
        })
        .unwrap()
    else {
        panic!("expected committed reply");
    };
    let r1 = s.messages().get(&r1_id).unwrap().expect("stored reply");
    assert_eq!(r1.meta["origin"], json!(q1_id));
    assert_eq!(r1.meta["run"], json!(t1_id));
    assert_eq!(r1.meta["receipt"], json!(rcpt1_id.id));
    assert_eq!(r1.meta["run_receipt"], json!(true));

    // Also verify a non-object `reply_meta` (e.g. string `"bad"`) is normalized into an object.
    let sub_str = s
        .write(|w| {
            thread::submit_message(
                w,
                &SubmitInput {
                    ws: WS,
                    space: thread::MAIN_SPACE,
                    actor_key: "u1",
                    submit_key: "k_str_reply",
                    payload_digest: "d_str",
                    text: "question 2",
                    item_id: None,
                    meta: &json!({}),
                    user_id: Some("u1"),
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    ref_item_ids: &[],
                    refs_json: None,
                    file_ids: &[],
                    files_json: None,
                    mentions_json: None,
                    enqueue_task: true,
                    dedup_in_flight: true,
                    validate_refs: false,
                },
            )
        })
        .unwrap();
    let SubmitOutcome::Accepted {
        message_id: q2_id,
        task_id: Some(t2_id),
        ..
    } = sub_str
    else {
        panic!("expected accepted");
    };
    let claimed2 = s
        .write(|w| thread::claim_head(w, WS, thread::MAIN_SPACE, "lease_str", 10))
        .unwrap()
        .expect("claimed 2");
    assert_eq!(claimed2.id, t2_id);
    let CommitOutcome::Committed {
        reply_message_id: Some(r2_id),
        receipt: rcpt2,
        ..
    } = s
        .write(|w| {
            thread::commit_reply(
                w,
                &CommitReplyInput {
                    task_id: &claimed2.id,
                    lease_token: "lease_str",
                    expected_generation: claimed2.generation,
                    allow_cancelled_stop: false,
                    outcome: "answered",
                    reply_text: Some("normal answer with string meta"),
                    existing_reply_id: None,
                    reply_item_id: None,
                    reply_meta: &json!("bad"),
                    error_code: None,
                    route_kind: "answer",
                    model_kind: "answer",
                    route_guard: None,
                    route_model: None,
                    route_confidence: None,
                    route_signals: &[],
                    route_ms: 0,
                    route_outcome: None,
                    item_id: None,
                    dispatch: ReceiptDispatch::NoDispatch,
                    delivery_ref_id: None,
                    model_call_id: None,
                    user_id: Some("u1"),
                    project_id: None,
                    answer_model: None,
                    harness: None,
                    harness_session: None,
                    tools: 0,
                    turns: 0,
                    first_text_ms: None,
                    error_detail: None,
                    record_attention_commit: false,
                },
            )
        })
        .unwrap()
    else {
        panic!("expected committed reply 2");
    };
    let r2 = s.messages().get(&r2_id).unwrap().expect("stored reply 2");
    assert_eq!(r2.meta["origin"], json!(q2_id));
    assert_eq!(r2.meta["run"], json!(t2_id));
    assert_eq!(r2.meta["receipt"], json!(rcpt2.id));
    assert!(r2.meta.get("run_receipt").is_none());
}

#[test]
fn patch_meta_and_text_meta_enforce_guard_and_record_metrics() {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct CounterRec(Mutex<BTreeMap<String, u64>>);
    struct Handle(Arc<CounterRec>, String);
    impl metrics::CounterFn for Handle {
        fn increment(&self, v: u64) {
            *self.0.0.lock().unwrap().entry(self.1.clone()).or_default() += v;
        }
        fn absolute(&self, v: u64) {
            self.0.0.lock().unwrap().insert(self.1.clone(), v);
        }
    }
    struct LocalRec(Arc<CounterRec>);
    impl metrics::Recorder for LocalRec {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let mut labels: Vec<String> = key
                .labels()
                .map(|l| format!("{}={}", l.key(), l.value()))
                .collect();
            labels.sort();
            let id = format!("{}[{}]", key.name(), labels.join(","));
            metrics::Counter::from_arc(Arc::new(Handle(self.0.clone(), id)))
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    let t = with_steve();
    let s = &t.store;
    let counts = Arc::new(CounterRec::default());
    let rec = LocalRec(counts.clone());
    metrics::with_local_recorder(&rec, || {
        let _ = s
            .messages()
            .add(WS, "steve", "blocked", None, &json!({}), thread::MAIN_SPACE)
            .unwrap_err();
    });

    let typed_id = s
        .messages()
        .add(
            WS,
            "steve",
            "initial text",
            None,
            &json!({"origin": "msg_1"}),
            thread::MAIN_SPACE,
        )
        .unwrap();
    let user_id = s
        .messages()
        .add(
            WS,
            "me",
            "user text",
            None,
            &serde_json::Value::Null,
            thread::MAIN_SPACE,
        )
        .unwrap();
    let it = item(s, "Task");
    let item_steve_id = s
        .messages()
        .add(
            WS,
            "steve",
            "item text",
            Some(&it),
            &json!({"step": 1}),
            thread::MAIN_SPACE,
        )
        .unwrap();

    metrics::with_local_recorder(&rec, || {
        for bad in [&serde_json::Value::Null, &json!({}), &json!("str")] {
            let e1 = s.messages().patch_meta(&typed_id, bad).unwrap_err();
            assert!(matches!(e1, StoreError::UntypedSteveMessage));
            let e2 = s
                .messages()
                .patch_text_meta(&typed_id, "overwritten", bad)
                .unwrap_err();
            assert!(matches!(e2, StoreError::UntypedSteveMessage));
        }
    });
    let preserved = s.messages().get(&typed_id).unwrap().unwrap();
    assert_eq!(preserved.text, "initial text");
    assert_eq!(preserved.meta, json!({"origin": "msg_1"}));

    // Allowed patches: non-empty object on main-thread steve row, and Null/{} on user or item rows.
    s.messages()
        .patch_text_meta(&typed_id, "updated", &json!({"origin": "msg_2"}))
        .unwrap();
    assert_eq!(
        s.messages().get(&typed_id).unwrap().unwrap().text,
        "updated"
    );
    s.messages().patch_meta(&user_id, &json!({})).unwrap();
    s.messages()
        .patch_text_meta(&item_steve_id, "item v2", &serde_json::Value::Null)
        .unwrap();

    let map = counts.0.lock().unwrap();
    assert_eq!(
        map.get("steve_store_untyped_message_rejections_total[op=insert]"),
        Some(&1)
    );
    assert_eq!(
        map.get("steve_store_untyped_message_rejections_total[op=patch]"),
        Some(&6)
    );
    drop(map);
}
