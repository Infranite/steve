//! The contract's rules, checked against the fake Node, and the wire shape of its types.

use std::sync::{Arc, Barrier};

use serde::{Serialize, de::DeserializeOwned};
use steve_node_api::testkit::{FakeNode, Point, RecordingSink, build::*};
use steve_node_api::*;

fn roundtrip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(v: &T) {
    let s = serde_json::to_string(v).unwrap();
    let back: T = serde_json::from_str(&s).unwrap();
    assert_eq!(&back, v, "{s}");
}

fn op(s: &str) -> OperationId {
    OperationId::new(s).unwrap()
}

fn connected(node: &str) -> (Arc<FakeNode>, Arc<RecordingSink>) {
    let n = FakeNode::new(node);
    let sink = Arc::new(RecordingSink::default());
    n.connect(sink.clone());
    (n, sink)
}

// ── wire shape ──

#[test]
fn types_survive_the_wire() {
    roundtrip(&cmd("op_1", turn("s_1", "t_1", "a_1", "你好")));
    roundtrip(&cmd("op_2", open("s_1", "hub")));
    let req = permission("p_1", exec_turn("s_1", "t_1", "a_1"), "git push");
    roundtrip(&req);
    roundtrip(&answer(&req, PermissionDecision::AllowOnce));
    roundtrip(&Receipt {
        operation: op("op_1"),
        state: Observed::Finished {
            outcome: Outcome::Succeeded,
            result: Some(OperationResult::Execution(done())),
            error: None,
        },
    });
    roundtrip(&Receipt {
        operation: op("op_1"),
        state: Observed::Waiting {
            on: vec![WaitRef::Permission(req.id.clone())],
        },
    });
    roundtrip(&OperationResult::Exec(ExecResult {
        exit_code: Some(2),
        stdout: "x".into(),
        stderr: String::new(),
        truncated: false,
    }));
    roundtrip(&EventBody::Usage {
        report: UsageReport {
            report_id: "u1".into(),
            model: Some("sonnet".into()),
            meter_epoch: Epoch::new("m1").unwrap(),
            scope: UsageScope::Background,
            measurement: Measurement::Delta,
            tokens: Tokens {
                input: Some(u64::MAX),
                output: None,
                ..Default::default()
            },
            context_used: None,
            context_limit: None,
            cost: Some(Money {
                decimal: "0.012".into(),
                currency: "USD".into(),
            }),
        },
    });
    roundtrip(&ReadChunk {
        offset: 0,
        bytes: vec![0, 1, 254, 255],
        eof: true,
    });
    roundtrip(&FileRead {
        path: FileAddress::Root(RootPath {
            root: RootId::new("docs").unwrap(),
            rel: RelPath::new("a/b.md").unwrap(),
        }),
        expected: None,
        offset: 0,
        max: 10,
    });
    roundtrip(&ArtifactRead {
        execution: exec_turn("s_1", "t_1", "a_1"),
        view_digest: Digest::sha256(b"view"),
        location: RelPath::new("report.txt").unwrap(),
        expected: Some(Revision::new("v1").unwrap()),
        offset: 123,
        max: 10,
    });
}

#[test]
fn wire_names_are_steves() {
    let v = serde_json::to_value(EventBody::TextDelta {
        message: "m".into(),
        block: "b".into(),
        utf8_offset: 0,
        text: "x".into(),
    })
    .unwrap();
    assert_eq!(v["type"], "text_delta");
    let v = serde_json::to_value(Subject::Execution(exec_turn("s_1", "t_1", "a_1"))).unwrap();
    assert_eq!(v["of"], "execution");
    assert_eq!(v["type"], "turn");
    // unknown enum values never decode (so they can never mean "allow")
    assert!(serde_json::from_str::<PermissionDecision>("\"allow_always\"").is_err());
    // a malformed digest never decodes
    assert!(serde_json::from_str::<Digest>("\"x\"").is_err());
}

#[test]
fn digests_are_canonical_and_per_method() {
    let a: serde_json::Value =
        serde_json::from_str(r#"{"b":1,"a":{"y":2,"x":[1,{"q":1,"p":2}]}}"#).unwrap();
    let b: serde_json::Value =
        serde_json::from_str(r#"{"a":{"x":[1,{"p":2,"q":1}],"y":2},"b":1}"#).unwrap();
    assert_eq!(digest_of(&a).unwrap(), digest_of(&b).unwrap());
    let c = cmd("op_1", open("s_1", "hub"));
    assert_ne!(
        c.digest("open_session").unwrap(),
        c.digest("release_session").unwrap()
    );
}

// ── commands ──

#[tokio::test]
async fn a_command_runs_once() {
    let (n, sink) = connected("hub");
    ready(&n, "s_1").await;
    let c = cmd("op_t1", turn("s_1", "t_1", "a_1", "hi"));
    let first = n.start_turn(c.clone()).await.unwrap();
    assert_eq!(first.state, Observed::Running);
    // the same command again: the same receipt, nothing new runs, no second event
    assert_eq!(n.start_turn(c.clone()).await.unwrap(), first);
    assert_eq!(
        n.log().iter().filter(|(m, _)| *m == "start_turn").count(),
        1
    );
    assert_eq!(
        sink.kinds()
            .iter()
            .filter(|k| *k == "attempt_started")
            .count(),
        1
    );
    // same id, other content: conflict
    let mut other = c.clone();
    other.body.run.prompt = vec![Part::Text {
        text: "else".into(),
    }];
    assert_eq!(n.start_turn(other).await.unwrap_err().code, Code::Conflict);
    // same id for another method: conflict
    let e = n
        .release_session(cmd("op_t1", SessionId::new("s_1").unwrap()))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Conflict);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_resends_start_once() {
    let (n, sink) = connected("hub");
    ready(&n, "s_1").await;
    // both resends pass the door before either is recorded
    let gate = Arc::new(Barrier::new(2));
    let g = gate.clone();
    n.set_hook(move |p| {
        if p == Point::BeforeAccept("start_turn") {
            g.wait();
        }
    });
    let c = cmd("op_t1", turn("s_1", "t_1", "a_1", "hi"));
    let (a, b) = tokio::join!(
        tokio::spawn({
            let n = n.clone();
            let c = c.clone();
            async move { n.start_turn(c).await }
        }),
        tokio::spawn({
            let n = n.clone();
            let c = c.clone();
            async move { n.start_turn(c).await }
        })
    );
    assert_eq!(a.unwrap().unwrap(), b.unwrap().unwrap());
    assert_eq!(
        sink.kinds()
            .iter()
            .filter(|k| *k == "attempt_started")
            .count(),
        1
    );
}

#[tokio::test]
async fn a_late_command_is_stale_but_a_known_one_reads_back() {
    let n = FakeNode::new("hub");
    let prep = cmd("op_p", prepare("item:x"));
    let r = n.prepare_workspace(prep.clone()).await.unwrap();
    n.set_now(120_000);
    assert_eq!(n.prepare_workspace(prep).await.unwrap(), r);
    let e = n
        .prepare_workspace(cmd("op_p2", prepare("item:y")))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Stale);
    // a window that ends before it begins is invalid
    let mut bad = cmd("op_p3", prepare("item:z"));
    bad.accept_before = Timestamp(10);
    assert_eq!(
        n.prepare_workspace(bad).await.unwrap_err().code,
        Code::Invalid
    );
}

// ── attempts and sessions ──

#[tokio::test]
async fn an_attempt_never_runs_twice() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_a", turn("s_1", "t_1", "a_1", "hi")))
        .await
        .unwrap();
    n.finish(&exec_turn("s_1", "t_1", "a_1"), done())
        .await
        .unwrap();
    let e = n
        .start_turn(cmd("op_b", turn("s_1", "t_1", "a_1", "hi")))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Conflict);
    n.start_turn(cmd("op_c", turn("s_1", "t_1", "a_2", "hi")))
        .await
        .unwrap();
}

#[tokio::test]
async fn one_attempt_per_session_at_a_time() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_a", turn("s_1", "t_1", "a_1", "one")))
        .await
        .unwrap();
    let e = n
        .start_turn(cmd("op_b", turn("s_1", "t_2", "a_2", "two")))
        .await
        .unwrap_err();
    assert_eq!(
        (e.code, e.retry),
        (Code::Busy, Retry::Later { after_ms: None })
    );
    // a refusal is not remembered: the same command goes through once the session is free
    n.finish(&exec_turn("s_1", "t_1", "a_1"), done())
        .await
        .unwrap();
    n.start_turn(cmd("op_b", turn("s_1", "t_2", "a_2", "two")))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_late_end_of_an_old_attempt_does_not_free_the_new_one() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    let a1 = exec_turn("s_1", "t_1", "a_1");
    n.start_turn(cmd("op_1", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    n.finish(&a1, done()).await.unwrap();
    n.start_turn(cmd("op_2", turn("s_1", "t_2", "a_2", "y")))
        .await
        .unwrap();
    // the old end again: a no-op; another end of it: conflict; neither frees a_2's session
    n.finish(&a1, done()).await.unwrap();
    let mut other = done();
    other.outcome = Outcome::Failed;
    assert_eq!(n.finish(&a1, other).await.unwrap_err().code, Code::Conflict);
    let e = n
        .start_turn(cmd("op_3", turn("s_1", "t_3", "a_3", "z")))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Busy);
}

#[tokio::test]
async fn facts_must_name_the_whole_execution() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    ready(&n, "s_2").await;
    n.start_turn(cmd("op_1", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    // the right attempt with the wrong session or turn is refused
    for wrong in [
        exec_turn("s_2", "t_1", "a_1"),
        exec_turn("s_1", "t_9", "a_1"),
    ] {
        assert_eq!(
            n.finish(&wrong, done()).await.unwrap_err().code,
            Code::Invalid
        );
        assert!(n.lose_track(&wrong).is_err());
        assert!(
            n.ask_permission(permission("p_x", wrong.clone(), "ls"))
                .await
                .is_err()
        );
    }
    // and nothing is said for an attempt that is over
    let a1 = exec_turn("s_1", "t_1", "a_1");
    n.finish(&a1, done()).await.unwrap();
    let e = n
        .ask_permission(permission("p_late", a1, "ls"))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Stale);
}

#[tokio::test]
async fn a_turn_runs_in_its_sessions_context() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    let mut scratch = turn("s_1", "t_1", "a_1", "x");
    scratch.run.directory = RunDirectory::Scratch;
    assert_eq!(
        n.start_turn(cmd("op_1", scratch)).await.unwrap_err().code,
        Code::Invalid
    );
    let mut harness = turn("s_1", "t_1", "a_1", "x");
    harness.run.choice.harness = "codex".into();
    assert!(n.start_turn(cmd("op_2", harness)).await.is_err());
    // released: open it again first
    n.release_session(cmd("op_rel", SessionId::new("s_1").unwrap()))
        .await
        .unwrap();
    let e = n
        .start_turn(cmd("op_3", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Invalid);
    n.open_session(cmd("op_reopen", open("s_1", "hub")))
        .await
        .unwrap();
    n.start_turn(cmd("op_3", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    // open while running: busy
    let e = n
        .open_session(cmd("op_again", open("s_1", "hub")))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Busy);
}

#[tokio::test]
async fn configure_checks_the_revision() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    let v = n.session(SessionId::new("s_1").unwrap()).await.unwrap();
    let mut c = ConfigureSession {
        session: v.id.clone(),
        expected: Revision::new("stale").unwrap(),
        choice: choice(),
        policy: policy(),
    };
    assert_eq!(
        n.configure_session(cmd("op_c1", c.clone()))
            .await
            .unwrap_err()
            .code,
        Code::Conflict
    );
    c.expected = v.revision.clone();
    c.choice.model = Some("opus".into());
    n.configure_session(cmd("op_c2", c)).await.unwrap();
    let after = n.session(v.id.clone()).await.unwrap();
    assert_ne!(after.revision, v.revision);
    assert_eq!(after.effective.model.as_deref(), Some("opus"));
}

#[tokio::test]
async fn capacity_and_capabilities_are_enforced() {
    let (n, _) = connected("hub");
    n.set_capacity(Capacity {
        sessions: 1,
        jobs: 0,
        execs: 0,
    });
    ready(&n, "s_1").await;
    ready(&n, "s_2").await;
    n.start_turn(cmd("op_1", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    let e = n
        .start_turn(cmd("op_2", turn("s_2", "t_1", "a_2", "x")))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Exhausted);
    let e = n
        .start_job(cmd("op_j", job("j_1", "a_j", "hi")))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Exhausted);
    let mut sandboxed = job("j_2", "a_j2", "hi");
    sandboxed.run.policy.sandbox = SandboxRequirement::Required {
        guarantees: vec!["fs-readonly".into()],
    };
    n.set_capacity(Capacity {
        sessions: 9,
        jobs: 9,
        execs: 0,
    });
    assert_eq!(
        n.start_job(cmd("op_j2", sandboxed)).await.unwrap_err().code,
        Code::Unsupported
    );
    let mut late = job("j_3", "a_j3", "hi");
    late.run.limits.deadline = Timestamp(5);
    assert_eq!(
        n.start_job(cmd("op_j3", late)).await.unwrap_err().code,
        Code::Stale
    );
}

// ── permissions ──

#[tokio::test]
async fn permission_answers_bind_to_the_request() {
    let (n, sink) = connected("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "push it")))
        .await
        .unwrap();
    let exec = exec_turn("s_1", "t_1", "a_1");
    let req = permission("p_1", exec.clone(), "git push");
    n.ask_permission(req.clone()).await.unwrap();
    n.ask_permission(req.clone()).await.unwrap(); // the same request again: nothing new
    let mut other = req.clone();
    other.title = "another".into();
    assert_eq!(
        n.ask_permission(other).await.unwrap_err().code,
        Code::Conflict
    );
    assert!(
        matches!(n.receipt(&op("op_t")).unwrap().state, Observed::Waiting { ref on } if on.len() == 1)
    );

    let mut wrong = answer(&req, PermissionDecision::AllowOnce);
    wrong.action_digest = Digest::sha256(b"something else");
    assert_eq!(
        n.resolve_permission(cmd("op_w", wrong))
            .await
            .unwrap_err()
            .code,
        Code::Stale
    );

    n.resolve_permission(cmd("op_r", answer(&req, PermissionDecision::AllowOnce)))
        .await
        .unwrap();
    assert_eq!(n.receipt(&op("op_t")).unwrap().state, Observed::Running);
    // resent: same receipt, no second event
    n.resolve_permission(cmd("op_r", answer(&req, PermissionDecision::AllowOnce)))
        .await
        .unwrap();
    assert_eq!(
        sink.kinds()
            .iter()
            .filter(|k| *k == "permission_resolved")
            .count(),
        1
    );
    // another answer later: nobody waits anymore
    let e = n
        .resolve_permission(cmd("op_r2", answer(&req, PermissionDecision::Reject)))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Stale);
}

#[tokio::test]
async fn permission_answers_respect_expiry_and_choices() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    let exec = exec_turn("s_1", "t_1", "a_1");
    let mut only_reject = permission("p_1", exec.clone(), "rm -rf /tmp/x");
    only_reject.choices = vec![PermissionDecision::Reject];
    n.ask_permission(only_reject.clone()).await.unwrap();
    let e = n
        .resolve_permission(cmd(
            "op_a",
            answer(&only_reject, PermissionDecision::AllowOnce),
        ))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Invalid);
    let mut soon = permission("p_2", exec.clone(), "git push");
    soon.expires_at = Timestamp(2_000);
    n.ask_permission(soon.clone()).await.unwrap();
    n.set_now(3_000);
    let e = n
        .resolve_permission(cmd("op_b", answer(&soon, PermissionDecision::AllowOnce)))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Stale);
    // a request whose digest does not match its action is refused
    let mut forged = permission("p_3", exec, "ls");
    forged.preconditions = vec![Precondition::Head {
        workspace: workspace("hub", "item:s_1"),
        commit: "abc".into(),
    }];
    assert_eq!(
        n.ask_permission(forged).await.unwrap_err().code,
        Code::Invalid
    );
}

#[tokio::test]
async fn a_finished_attempt_expires_its_waits() {
    let (n, sink) = connected("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    let exec = exec_turn("s_1", "t_1", "a_1");
    n.ask_permission(permission("p_1", exec.clone(), "rm -rf build"))
        .await
        .unwrap();
    n.finish(&exec, done()).await.unwrap();
    let kinds: Vec<String> = sink
        .kinds()
        .into_iter()
        .filter(|k| k != "session_changed")
        .collect();
    assert_eq!(
        kinds,
        [
            "attempt_started",
            "permission_requested",
            "permission_expired",
            "attempt_ended"
        ]
    );
}

// ── events ──

#[tokio::test]
async fn events_are_numbered_and_acknowledged() {
    let n = FakeNode::new("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    let exec = exec_turn("s_1", "t_1", "a_1");
    for i in 0..3 {
        n.emit(
            Subject::Execution(exec.clone()),
            EventBody::TextDelta {
                message: "m1".into(),
                block: "b1".into(),
                utf8_offset: i,
                text: "a".into(),
            },
        )
        .await
        .unwrap();
    }
    // session_changed (open), attempt_started, three deltas
    let heads = n.streams().await.unwrap();
    assert_eq!(heads.len(), 1);
    assert_eq!((heads[0].produced, heads[0].acknowledged), (5, 0));
    let from = Watermark {
        stream: heads[0].stream.clone(),
        epoch: heads[0].epoch.clone(),
        seq: 0,
    };
    let batch = n.replay(from.clone(), 1 << 20).await.unwrap();
    let seqs: Vec<u64> = batch.events.iter().map(|e| e.cursor.seq).collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5]);
    // too small a budget for even one event is an error, not an empty answer
    assert_eq!(
        n.replay(from.clone(), 10).await.unwrap_err().code,
        Code::Exhausted
    );
    let sink = RecordingSink::default();
    let ack = sink.commit(batch.clone()).await.unwrap();
    assert_eq!(sink.commit(batch).await.unwrap(), ack);
    n.acknowledge(ack).await.unwrap();
    assert_eq!(n.unacked(), 0);
    // what was acknowledged is gone: asking for it is a gap, not an empty batch
    assert_eq!(
        n.replay(from.clone(), 1 << 20).await.unwrap_err().code,
        Code::Gap
    );
    let mut other = from.clone();
    other.epoch = Epoch::new("e2").unwrap();
    assert_eq!(n.replay(other, 1 << 20).await.unwrap_err().code, Code::Gap);
    // an ack ahead of what was produced is refused
    let mut ahead = from;
    ahead.seq = 99;
    assert!(
        n.acknowledge(EventAck {
            durable: vec![ahead]
        })
        .await
        .is_err()
    );
}

#[tokio::test]
async fn the_sink_acknowledges_only_a_contiguous_prefix() {
    let n = FakeNode::new("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    let head = n.streams().await.unwrap().remove(0);
    let all = n
        .replay(
            Watermark {
                stream: head.stream.clone(),
                epoch: head.epoch.clone(),
                seq: 0,
            },
            1 << 20,
        )
        .await
        .unwrap()
        .events;
    let sink = RecordingSink::default();
    // seq 2 alone: nothing contiguous yet
    let ack = sink
        .commit(EventBatch {
            events: vec![all[1].clone()],
        })
        .await
        .unwrap();
    assert!(ack.durable.is_empty());
    // then seq 1: both
    let ack = sink
        .commit(EventBatch {
            events: vec![all[0].clone()],
        })
        .await
        .unwrap();
    assert_eq!(ack.durable[0].seq, 2);
    // another event at a taken position is a conflict
    let mut forged = all[0].clone();
    forged.id = EventId::new("ev_forged").unwrap();
    assert_eq!(
        sink.commit(EventBatch {
            events: vec![forged]
        })
        .await
        .unwrap_err()
        .code,
        Code::Conflict
    );
}

#[tokio::test]
async fn a_hub_that_cannot_commit_gets_the_events_later() {
    let (n, sink) = connected("hub");
    ready(&n, "s_1").await;
    sink.set_failing(true);
    // accepted even though the events could not be delivered
    let r = n
        .start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    assert_eq!(r.state, Observed::Running);
    assert_eq!(n.delivery_failures(), 1);
    sink.set_failing(false);
    let head = n.streams().await.unwrap().remove(0);
    let missed = n
        .replay(
            Watermark {
                stream: head.stream,
                epoch: head.epoch,
                seq: head.acknowledged,
            },
            1 << 20,
        )
        .await
        .unwrap();
    let ack = sink.commit(missed).await.unwrap();
    n.acknowledge(ack).await.unwrap();
    assert_eq!(n.unacked(), 0);
}

// ── unknown, cancel, workspaces ──

#[tokio::test]
async fn unknown_is_not_an_end() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    n.lose_track(&exec_turn("s_1", "t_1", "a_1")).unwrap();
    let r = n.operation(op("op_t")).await.unwrap();
    assert!(matches!(r.state, Observed::Unknown { .. }));
    assert!(!r.state.is_finished());
    let e = n
        .start_turn(cmd("op_t2", turn("s_1", "t_1", "a_2", "x")))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Busy);
    // nor can its workspace be tidied
    let e = n
        .tidy_workspace(cmd(
            "op_tidy",
            Tidy {
                workspace: workspace("hub", "item:s_1"),
                expected: Revision::new("r1").unwrap(),
                keep_branch: false,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Busy);
}

#[tokio::test]
async fn cancel_is_an_intent() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    let r = n
        .cancel(cmd(
            "op_c",
            Cancel {
                target: op("op_t"),
                reason: "paused".into(),
                mode: CancelMode::Immediate,
            },
        ))
        .await
        .unwrap();
    assert!(r.state.is_finished());
    // the target goes on until it really ends (here: normally, before the cancel took effect)
    assert!(n.cancel_requested(&op("op_t")));
    assert_eq!(n.receipt(&op("op_t")).unwrap().state, Observed::Running);
    n.finish(&exec_turn("s_1", "t_1", "a_1"), done())
        .await
        .unwrap();
    let snap = n
        .snapshot(PageRequest {
            cursor: None,
            limit: 2,
        })
        .await
        .unwrap();
    assert_eq!(snap.entries.len(), 2);
    let rest = n
        .snapshot(PageRequest {
            cursor: snap.next.clone(),
            limit: 10,
        })
        .await
        .unwrap();
    assert!(rest.next.is_none());
    assert_eq!(snap.entries.len() + rest.entries.len(), n.log().len());
}

#[tokio::test]
async fn workspaces_are_bound_to_their_node_and_spec() {
    let n = FakeNode::new("mbp");
    let r = n
        .prepare_workspace(cmd("op_w", prepare("item:ST-1")))
        .await
        .unwrap();
    let Observed::Finished {
        result: Some(OperationResult::Workspace(v)),
        ..
    } = r.state
    else {
        panic!("{r:?}")
    };
    assert_eq!(v.workspace.node.as_str(), "mbp");
    // the same resource and spec: the same workspace
    let again = n
        .prepare_workspace(cmd("op_w2", prepare("item:ST-1")))
        .await
        .unwrap();
    assert!(
        matches!(again.state, Observed::Finished { result: Some(OperationResult::Workspace(ref w)), .. } if w.workspace == v.workspace)
    );
    // the same resource otherwise: conflict
    let wt = Prepare {
        resource: "item:ST-1".into(),
        kind: PrepareKind::Worktree {
            repository: RootPath {
                root: RootId::new("code").unwrap(),
                rel: RelPath::new("steve").unwrap(),
            },
            branch: "steve/st-1".into(),
            base: None,
            at: None,
            review: false,
        },
    };
    assert_eq!(
        n.prepare_workspace(cmd("op_w3", wt))
            .await
            .unwrap_err()
            .code,
        Code::Conflict
    );
    // any resource text works, none panics
    n.prepare_workspace(cmd("op_w4", prepare(&"中文 / x".repeat(40))))
        .await
        .unwrap();
    // another node's ids are refused everywhere
    let foreign = workspace("hub", "item:ST-1");
    assert_eq!(
        n.workspace(foreign.clone()).await.unwrap_err().code,
        Code::Forbidden
    );
    let e = n
        .tidy_workspace(cmd(
            "op_t",
            Tidy {
                workspace: foreign,
                expected: Revision::new("r1").unwrap(),
                keep_branch: false,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Forbidden);
    assert_eq!(
        n.open_session(cmd("op_o", open("s_1", "hub")))
            .await
            .unwrap_err()
            .code,
        Code::Forbidden
    );
}

// ── round 4: what the fake must refuse ──

/// The current revision of a workspace the fake prepared.
async fn rev_of(n: &FakeNode, w: WorkspaceRef) -> Revision {
    n.workspace(w).await.unwrap().revision
}

#[tokio::test]
async fn a_turn_cannot_change_the_sessions_configuration() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    let base = turn("s_1", "t_1", "a_1", "x");
    let mut variants = vec![];
    let mut t = base.clone();
    t.run.choice.model = Some("opus".into());
    variants.push(t);
    let mut t = base.clone();
    t.run.choice.effort = Some(steve_node_api::ReasoningEffort::High);
    variants.push(t);
    let mut t = base.clone();
    t.run.policy.permissions = PermissionMode::FullAccess;
    variants.push(t);
    let mut t = base.clone();
    t.run.policy.revision = Revision::new("p2").unwrap();
    variants.push(t);
    let mut t = base.clone();
    t.run.policy.network = NetworkScope::Denied;
    variants.push(t);
    let mut t = base.clone();
    t.run.policy.tools = GrantId::new("g_other").unwrap();
    variants.push(t);
    for (i, v) in variants.into_iter().enumerate() {
        let e = n.start_turn(cmd(&format!("op_v{i}"), v)).await.unwrap_err();
        assert_eq!(e.code, Code::Invalid, "variant {i}");
    }
    // once configured, the old turn is refused and the new one runs
    let v = n.session(SessionId::new("s_1").unwrap()).await.unwrap();
    let mut new_choice = choice();
    new_choice.model = Some("opus".into());
    n.configure_session(cmd(
        "op_conf",
        ConfigureSession {
            session: v.id.clone(),
            expected: v.revision,
            choice: new_choice.clone(),
            policy: policy(),
        },
    ))
    .await
    .unwrap();
    assert!(n.start_turn(cmd("op_old", base.clone())).await.is_err());
    let mut t = base;
    t.run.choice = new_choice;
    n.start_turn(cmd("op_new", t)).await.unwrap();
}

#[tokio::test]
async fn preconditions_are_checked_when_asked_and_when_used() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    let exec = exec_turn("s_1", "t_1", "a_1");
    let w = workspace("hub", "item:s_1");
    let with = |pid: &str, pre: Vec<Precondition>| {
        let mut r = permission(pid, exec.clone(), "make deploy");
        r.preconditions = pre;
        r.digest = permission_digest(&r.action, &r.preconditions).unwrap();
        r
    };
    // a correct digest over a revision that is not the workspace's: refused
    let wrong = with(
        "p_1",
        vec![Precondition::Workspace {
            workspace: w.clone(),
            revision: Revision::new("r999").unwrap(),
        }],
    );
    assert_eq!(n.ask_permission(wrong).await.unwrap_err().code, Code::Stale);
    // file and HEAD conditions are not simulated: refused, not assumed to hold
    let head = with(
        "p_2",
        vec![Precondition::Head {
            workspace: w.clone(),
            commit: "abc".into(),
        }],
    );
    assert_eq!(
        n.ask_permission(head).await.unwrap_err().code,
        Code::Unsupported
    );
    // the right revision: asked; still right when answered: applied
    let good = with(
        "p_3",
        vec![Precondition::Workspace {
            workspace: w.clone(),
            revision: rev_of(&n, w.clone()).await,
        }],
    );
    n.ask_permission(good.clone()).await.unwrap();
    n.resolve_permission(cmd("op_r", answer(&good, PermissionDecision::AllowOnce)))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_tidied_workspace_takes_its_sessions_and_never_comes_back_the_same() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    let w = workspace("hub", "item:s_1");
    let first = rev_of(&n, w.clone()).await;
    let tidy = |op: &str, expected: Revision| {
        cmd(
            op,
            Tidy {
                workspace: w.clone(),
                expected,
                keep_branch: false,
            },
        )
    };
    n.tidy_workspace(tidy("op_tidy1", first.clone()))
        .await
        .unwrap();
    // the idle session opened in it cannot start a turn
    let e = n
        .start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Invalid);
    // prepared again: another revision, so a late tidy aimed at the old one cannot remove it
    n.prepare_workspace(cmd("op_prep2", prepare("item:s_1")))
        .await
        .unwrap();
    let second = rev_of(&n, w.clone()).await;
    assert_ne!(first, second);
    let e = n
        .tidy_workspace(tidy("op_tidy_late", first))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Conflict);
    // the session opens again in the new workspace and runs
    n.open_session(cmd("op_reopen", open("s_1", "hub")))
        .await
        .unwrap();
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_snapshot_is_one_moment_across_its_pages() {
    // no Hub connected: nothing gets acknowledged, so the snapshot's heads stay replayable
    let n = FakeNode::new("hub");
    ready(&n, "s_b").await;
    ready(&n, "s_d").await;
    let first = n
        .snapshot(PageRequest {
            cursor: None,
            limit: 1,
        })
        .await
        .unwrap();
    let heads = first.heads.clone();
    // things happen between the pages
    ready(&n, "s_a").await;
    n.start_turn(cmd("op_t", turn("s_b", "t_1", "a_1", "x")))
        .await
        .unwrap();
    let mut entries = first.entries;
    let mut next = first.next;
    while let Some(c) = next {
        let p = n
            .snapshot(PageRequest {
                cursor: Some(c),
                limit: 1,
            })
            .await
            .unwrap();
        assert_eq!(p.heads, heads, "every page shows the same moment");
        entries.extend(p.entries);
        next = p.next;
    }
    // the four commands of s_b and s_d, nothing of what came after
    assert_eq!(entries.len(), 4);
    assert!(entries.iter().all(|e| e.method != "start_turn"));
    // replaying from the snapshot's heads gives what came after it
    let h = heads
        .iter()
        .find(|h| h.stream.as_str() == "session:s_b")
        .unwrap();
    let later = n
        .replay(
            Watermark {
                stream: h.stream.clone(),
                epoch: h.epoch.clone(),
                seq: h.produced,
            },
            1 << 20,
        )
        .await
        .unwrap();
    assert_eq!(
        later
            .events
            .iter()
            .map(|e| e.cursor.seq)
            .collect::<Vec<_>>(),
        [h.produced + 1]
    );
}

#[tokio::test]
async fn the_sink_checks_a_batch_against_itself() {
    let n = FakeNode::new("hub");
    ready(&n, "s_1").await;
    let head = n.streams().await.unwrap().remove(0);
    let ev = n
        .replay(
            Watermark {
                stream: head.stream,
                epoch: head.epoch,
                seq: 0,
            },
            1 << 20,
        )
        .await
        .unwrap()
        .events
        .remove(0);
    let sink = RecordingSink::default();
    let mut other = ev.clone();
    other.id = EventId::new("ev_other").unwrap();
    let e = sink
        .commit(EventBatch {
            events: vec![ev.clone(), other],
        })
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Conflict);
    assert!(
        sink.events().is_empty(),
        "nothing kept from a refused batch"
    );
    // the very same event twice in a batch is kept once
    sink.commit(EventBatch {
        events: vec![ev.clone(), ev],
    })
    .await
    .unwrap();
    assert_eq!(sink.events().len(), 1);
}

#[tokio::test]
async fn revisions_never_run_out_or_repeat() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    let mut seen = std::collections::HashSet::new();
    for i in 0..200 {
        let v = n.session(SessionId::new("s_1").unwrap()).await.unwrap();
        assert!(seen.insert(v.revision.clone()), "repeated at {i}");
        n.configure_session(cmd(
            &format!("op_c{i}"),
            ConfigureSession {
                session: v.id,
                expected: v.revision,
                choice: choice(),
                policy: policy(),
            },
        ))
        .await
        .unwrap();
    }
    for i in 0..50 {
        n.release_session(cmd(&format!("op_rel{i}"), SessionId::new("s_1").unwrap()))
            .await
            .unwrap();
        n.open_session(cmd(&format!("op_open{i}"), open("s_1", "hub")))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_unenforceable_policy_is_refused_before_anything_changes() {
    let (n, _) = connected("hub");
    n.prepare_workspace(cmd("op_p", prepare("item:s_1")))
        .await
        .unwrap();
    let mut strict = policy();
    strict.sandbox = SandboxRequirement::Required {
        guarantees: vec!["no-network".into()],
    };
    let mut o = open("s_1", "hub");
    o.policy = strict.clone();
    assert_eq!(
        n.open_session(cmd("op_o1", o)).await.unwrap_err().code,
        Code::Unsupported
    );
    assert!(n.session(SessionId::new("s_1").unwrap()).await.is_err());
    n.open_session(cmd("op_o2", open("s_1", "hub")))
        .await
        .unwrap();
    let before = n.session(SessionId::new("s_1").unwrap()).await.unwrap();
    let e = n
        .configure_session(cmd(
            "op_c",
            ConfigureSession {
                session: before.id.clone(),
                expected: before.revision.clone(),
                choice: choice(),
                policy: strict,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unsupported);
    assert_eq!(
        n.session(before.id.clone()).await.unwrap(),
        before,
        "nothing changed"
    );
}

#[test]
fn tool_call_digests_ignore_key_order() {
    let call = |args: &str| ToolCall {
        id: CallId::new("c1").unwrap(),
        execution: exec_turn("s_1", "t_1", "a_1"),
        catalog: Revision::new("c1").unwrap(),
        name: "steve_update".into(),
        args: serde_json::from_str(args).unwrap(),
        deadline: Timestamp(1),
    };
    assert_eq!(
        call(r#"{"a":1,"b":{"y":2,"x":3}}"#).args_digest().unwrap(),
        call(r#"{"b":{"x":3,"y":2},"a":1}"#).args_digest().unwrap()
    );
}

#[tokio::test]
async fn an_unknown_execution_is_abandoned_not_cancelled() {
    let (n, _) = connected("hub");
    ready(&n, "s_1").await;
    n.start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "x")))
        .await
        .unwrap();
    let ab = |op: &str| {
        cmd(
            op,
            Abandon {
                target: OperationId::new("op_t").unwrap(),
                reason: "node restarted".into(),
            },
        )
    };
    // a live one is cancelled, not abandoned
    assert_eq!(
        n.abandon(ab("op_ab1")).await.unwrap_err().code,
        Code::Conflict
    );
    n.lose_track(&exec_turn("s_1", "t_1", "a_1")).unwrap();
    n.abandon(ab("op_ab2")).await.unwrap();
    let r = n
        .operation(OperationId::new("op_t").unwrap())
        .await
        .unwrap();
    assert!(matches!(
        r.state,
        Observed::Finished {
            outcome: Outcome::Interrupted,
            ..
        }
    ));
    // the session is free again once opened again
    n.open_session(cmd("op_reopen", open("s_1", "hub")))
        .await
        .unwrap();
    n.start_turn(cmd("op_t2", turn("s_1", "t_2", "a_2", "y")))
        .await
        .unwrap();
}

/// N0e-E11a: a worktree prepare may name where it goes; one that does not is encoded without the
/// field, so its digest does not depend on the option.
#[test]
fn a_worktree_target_is_optional_on_the_wire() {
    let repo = RootPath {
        root: RootId::new("code").unwrap(),
        rel: RelPath::new("steve").unwrap(),
    };
    let old = serde_json::json!({"type": "worktree", "repository": {"root": "code", "rel": "steve"}, "branch": "steve/st-1"});
    let k: PrepareKind = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(
        k,
        PrepareKind::Worktree {
            repository: repo.clone(),
            branch: "steve/st-1".into(),
            base: None,
            at: None,
            review: false,
        }
    );
    assert_eq!(serde_json::to_value(&k).unwrap(), old);
    let at = PrepareKind::Worktree {
        repository: repo,
        branch: "steve/st-1".into(),
        base: None,
        at: Some(RootPath {
            root: RootId::new("wt").unwrap(),
            rel: RelPath::new("ST-1").unwrap(),
        }),
        review: false,
    };
    let v = serde_json::to_value(&at).unwrap();
    assert_eq!(v["at"], serde_json::json!({"root": "wt", "rel": "ST-1"}));
    assert_eq!(serde_json::from_value::<PrepareKind>(v).unwrap(), at);
    assert_ne!(digest_of(&at).unwrap(), digest_of(&k).unwrap());
}

#[tokio::test]
async fn recording_sink_contiguous_events_waits_for_missing_sequence_and_notifies_on_commit() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let sink = RecordingSink::default();
    let commits = Arc::new(AtomicUsize::new(0));
    let commits_cb = commits.clone();
    sink.on_commit(move || {
        commits_cb.fetch_add(1, Ordering::SeqCst);
    });

    let stream = StreamId::new("session_gap_test").unwrap();
    let epoch = Epoch::new("e1").unwrap();
    let exec = exec_turn("s_1", "t_1", "a_1");
    let ev1 = NodeEvent {
        schema: EVENT_SCHEMA,
        id: EventId::new("ev_1").unwrap(),
        at: Timestamp(1_000),
        cursor: Watermark {
            stream: stream.clone(),
            epoch: epoch.clone(),
            seq: 1,
        },
        subject: Subject::Execution(exec.clone()),
        body: EventBody::TextDelta {
            message: "m1".into(),
            block: "b1".into(),
            utf8_offset: 0,
            text: "cat:EPERM ".into(),
        },
    };
    let ev2 = NodeEvent {
        schema: EVENT_SCHEMA,
        id: EventId::new("ev_2").unwrap(),
        at: Timestamp(1_001),
        cursor: Watermark {
            stream,
            epoch,
            seq: 2,
        },
        subject: Subject::Execution(exec),
        body: EventBody::AttemptEnded { completion: done() },
    };

    // Out-of-order seq=2 arrives before seq=1: held raw, excluded from contiguous prefix.
    let ack2 = sink.commit(EventBatch { events: vec![ev2] }).await.unwrap();
    assert!(ack2.durable.is_empty());
    assert_eq!(sink.events().len(), 1);
    assert!(sink.contiguous_events().is_empty());
    assert_eq!(commits.load(Ordering::SeqCst), 1);

    // Once seq=1 arrives, both events become contiguously visible in stream order.
    let ack1 = sink.commit(EventBatch { events: vec![ev1] }).await.unwrap();
    assert_eq!(ack1.durable.len(), 1);
    assert_eq!(ack1.durable[0].seq, 2);
    assert_eq!(sink.contiguous_events().len(), 2);
    assert_eq!(commits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn fake_node_delivers_concurrent_events_in_record_order() {
    use std::sync::Mutex;
    use std::task::{Poll, Waker};

    #[derive(Default)]
    struct Latch(Mutex<(bool, Option<Waker>)>);
    impl Latch {
        fn set(&self) {
            let waker = {
                let mut g = self.0.lock().unwrap();
                g.0 = true;
                g.1.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        }
        async fn wait(&self) {
            std::future::poll_fn(|cx| {
                let mut g = self.0.lock().unwrap();
                if g.0 {
                    Poll::Ready(())
                } else {
                    g.1 = Some(cx.waker().clone());
                    Poll::Pending
                }
            })
            .await;
        }
    }

    struct SlowFirstCommit {
        seen_seqs: Mutex<Vec<u64>>,
        first_started: Latch,
        release_first: Latch,
    }

    #[async_trait::async_trait]
    impl EventSink for SlowFirstCommit {
        async fn commit(&self, batch: EventBatch) -> ApiResult<EventAck> {
            let seqs: Vec<u64> = batch.events.iter().map(|e| e.cursor.seq).collect();
            let is_attempt_started = batch
                .events
                .iter()
                .any(|e| matches!(e.body, EventBody::AttemptStarted));
            if is_attempt_started {
                self.first_started.set();
                self.release_first.wait().await;
            }
            self.seen_seqs.lock().unwrap().extend(seqs);
            let durable = batch.events.iter().map(|e| e.cursor.clone()).collect();
            Ok(EventAck { durable })
        }
    }

    let n = FakeNode::new("hub");
    let sink = Arc::new(SlowFirstCommit {
        seen_seqs: Mutex::new(vec![]),
        first_started: Latch::default(),
        release_first: Latch::default(),
    });
    n.connect(sink.clone());
    ready(&n, "s_1").await;

    let n_start = n.clone();
    let start_task = tokio::spawn(async move {
        n_start
            .start_turn(cmd("op_t", turn("s_1", "t_1", "a_1", "hi")))
            .await
            .unwrap()
    });
    sink.first_started.wait().await;

    let n_emit = n.clone();
    let emit_task = tokio::spawn(async move {
        n_emit
            .emit(
                Subject::Execution(exec_turn("s_1", "t_1", "a_1")),
                EventBody::TextDelta {
                    message: "m1".into(),
                    block: "b1".into(),
                    utf8_offset: 0,
                    text: "hello".into(),
                },
            )
            .await
            .unwrap()
    });
    // Let emit_task reach FakeNode::deliver while AttemptStarted is still committing.
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    sink.release_first.set();

    start_task.await.unwrap();
    emit_task.await.unwrap();

    let seqs = sink.seen_seqs.lock().unwrap().clone();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "FakeNode must deliver concurrent events strictly in record order, got {seqs:?}"
    );
    assert_eq!(n.unacked(), 0);
}
