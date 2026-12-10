//! The Hub's coordinator against the fake Node: Hub decisions become commands, Node facts become
//! the Hub's state, once.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use steve_runtime::testkit::eventually_sync;
use steve_store::testkit::hub::node_checks;
use steve_store::testkit::hub::node_fixtures as fixtures;

use steve_hub::wire::acp_stats;
use steve_hub::wire::node_runtime::{
    ApprovalTarget, AttemptFacts, Binding, ConfigChange, Configured, NodeDomain, NodeRuntime,
    Planned, Release, Sink,
};
use steve_node_api::testkit::{FakeNode, Scripted, build};
use steve_node_api::*;
use steve_store::{BusEvent, FileRef, FnPublisher, Store, StoreError};

use steve_runtime::{Clock, FakeClock};

#[derive(Default)]
struct Ends(
    Mutex<Vec<(String, String, Option<String>)>>,
    Mutex<Vec<String>>,
    Mutex<Vec<AttemptFacts>>,
    Mutex<Option<steve_harness_spec::NativeApprovalFallback>>,
    /// The store the attempts' statistics rows go to, as the wired Hub books them.
    std::sync::OnceLock<Store>,
    /// The attempt each turn end named, in the order of `.0`.
    Mutex<Vec<Option<String>>>,
    /// While set, `attempt_finished` holds the apply worker there (mid-pass); `.7` says it does.
    std::sync::atomic::AtomicBool,
    std::sync::atomic::AtomicBool,
);

impl NodeDomain for Ends {
    fn approval(&self, _: &str) -> steve_store::Result<Option<ApprovalTarget>> {
        Ok(self.3.lock().unwrap().map(|native| ApprovalTarget {
            mode: PermissionMode::Auto,
            policy: steve_types::ApprovalMode::Auto,
            native: Some(native),
            native_id: Some("fixture-auto".into()),
            policy_supported: true,
        }))
    }

    fn turn_ended(&self, session: &str, attempt: Option<&str>, stop: &str, error: Option<String>) {
        self.0
            .lock()
            .unwrap()
            .push((session.into(), stop.into(), error));
        self.5.lock().unwrap().push(attempt.map(String::from));
    }
    fn attempt_started(
        &self,
        session: &str,
        attempt: &str,
        ordinal: i64,
        user_seq: Option<i64>,
        at: i64,
    ) {
        if let Some(store) = self.4.get() {
            acp_stats::node_attempt_started(store, session, attempt, ordinal, user_seq, at);
        }
        self.1
            .lock()
            .unwrap()
            .push(format!("{attempt}:{}", user_seq.is_some()));
    }
    fn attempt_finished(
        &self,
        session: &str,
        attempt: &str,
        c: &Completion,
        f: &AttemptFacts,
        at: i64,
    ) {
        if let Some(store) = self.4.get() {
            acp_stats::node_attempt_finished(store, session, attempt, c, f, at);
        }
        self.2.lock().unwrap().push(f.clone());
        while self.6.load(std::sync::atomic::Ordering::SeqCst) {
            self.7.store(true, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

struct H {
    _dir: tempfile::TempDir,
    store: Store,
    node: Arc<FakeNode>,
    rt: Arc<NodeRuntime>,
    clock: Option<Arc<FakeClock>>,
    ends: Arc<Ends>,
    seen: Arc<Tee>,
    published: Arc<Mutex<Vec<BusEvent>>>,
}

/// Forwards to the Hub and keeps what went through, to send it again.
struct Tee {
    to: Sink,
    seen: Mutex<Vec<NodeEvent>>,
    /// While set, batches are kept here (late delivery), not passed on.
    stash: Mutex<Option<Vec<EventBatch>>>,
}

#[async_trait::async_trait]
impl EventSink for Tee {
    async fn commit(&self, batch: EventBatch) -> ApiResult<EventAck> {
        self.seen
            .lock()
            .unwrap()
            .extend(batch.events.iter().cloned());
        if let Some(kept) = self.stash.lock().unwrap().as_mut() {
            kept.push(batch);
            return Ok(EventAck { durable: vec![] });
        }
        self.to.commit(batch).await
    }
}

fn turn_of(e: &ExecutionRef) -> TurnId {
    match e {
        ExecutionRef::Turn { turn, .. } => turn.clone(),
        _ => panic!("not a turn"),
    }
}

const S: &str = "s1";

fn hub() -> H {
    hub_with_clock(None)
}

fn clocked_hub() -> H {
    hub_with_clock(Some(Arc::new(FakeClock::new(steve_store::now()))))
}

fn hub_with_clock(clock: Option<Arc<FakeClock>>) -> H {
    let dir = tempfile::tempdir().unwrap();
    let published = Arc::new(Mutex::new(vec![]));
    let p = published.clone();
    let store = Store::open(
        dir.path().join("steve.sqlite3"),
        FnPublisher(move |e| p.lock().unwrap().push(e)),
    )
    .unwrap();
    store.ensure_workspace().unwrap();
    steve_store::testkit::hub::node_fixtures::seed_sessions(&store, &S).unwrap();
    let node = FakeNode::new("n1");
    let ends = Arc::new(Ends::default());
    let _ = ends.4.set(store.clone());
    let rt = match &clock {
        Some(clock) => {
            NodeRuntime::with_clock(store.clone(), node.clone(), ends.clone(), clock.clone())
        }
        None => NodeRuntime::new(store.clone(), node.clone(), ends.clone()),
    };
    let seen = Arc::new(Tee {
        to: Sink(Arc::downgrade(&rt)),
        seen: Mutex::new(vec![]),
        stash: Mutex::new(None),
    });
    node.connect(seen.clone());
    rt.start();
    H {
        _dir: dir,
        store,
        node,
        rt,
        clock,
        ends,
        seen,
        published,
    }
}

impl H {
    fn clock(&self) -> &FakeClock {
        self.clock.as_deref().expect("clocked fixture")
    }

    async fn advance_to(&self, at: i64) {
        self.clock().advance_to(at);
        eventually_sync("sender observed advanced clock", || {
            self.clock().observed(at)
        })
        .await;
    }

    fn bind(&self) {
        self.rt
            .bind(&Binding {
                session: S.into(),
                resource: format!("item:{S}"),
                prepare: PrepareKind::Scratch,
                choice: build::choice(),
                policy: build::policy(),
            })
            .unwrap();
    }

    fn phase(&self) -> String {
        node_checks::binding_phase_by_session(&self.store, &S).unwrap()
    }

    fn methods(&self) -> Vec<&'static str> {
        self.node.log().into_iter().map(|(m, _)| m).collect()
    }

    /// The attempts the Node took, in order.
    fn attempts(&self) -> Vec<ExecutionRef> {
        let rows: Vec<String> = fixtures::ordered_attempt_executions(&self.store).unwrap();
        rows.iter()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }

    fn ends(&self) -> Vec<(String, String, Option<String>)> {
        self.ends.0.lock().unwrap().clone()
    }
}

/// A permission request that expires `ttl_ms` from now on the Hub's clock.
fn perm_ttl(pid: &str, exec: ExecutionRef, command: &str, ttl_ms: i64) -> PermissionRequest {
    let mut r = build::permission(pid, exec, command);
    r.expires_at = Timestamp(steve_store::now() + ttl_ms);
    r
}

/// A permission request well within its time.
fn perm(pid: &str, exec: ExecutionRef, command: &str) -> PermissionRequest {
    perm_ttl(pid, exec, command, 600_000)
}

fn text(exec: &ExecutionRef, t: &str) -> (Subject, EventBody) {
    (
        Subject::Execution(exec.clone()),
        EventBody::TextDelta {
            message: "m1".into(),
            block: "b1".into(),
            utf8_offset: 0,
            text: t.into(),
        },
    )
}

#[tokio::test]
async fn bind_prepares_opens_then_runs_what_is_queued() {
    let h = hub();
    h.bind();
    // queued while opening: it waits for the open, then goes as one turn
    assert_eq!(h.rt.prompt(S, "hello", "user", &[]).unwrap(), Planned::Busy);
    eventually_sync("start_turn", || h.methods().contains(&"start_turn")).await;
    assert_eq!(
        h.methods(),
        ["prepare_workspace", "open_session", "start_turn"]
    );
    eventually_sync("active", || h.phase() == "active").await;
    assert!(h.rt.is_busy(S));

    let exec = h.attempts()[0].clone();
    let (s, b) = text(&exec, "hi there");
    h.node.emit(s, b).await.unwrap();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || !h.ends().is_empty()).await;

    assert_eq!(h.ends(), [(S.to_string(), "end_turn".to_string(), None)]);
    assert_eq!(h.phase(), "ready");
    assert!(!h.rt.is_busy(S));
    let texts: i64 = node_checks::event_count_text_steve_v1(&h.store).unwrap();
    assert_eq!(texts, 1);
    let receipt: String = node_checks::command_state_by_method(&h.store, "start_turn").unwrap();
    assert_eq!(receipt, "finished");
    let dispatched: String = node_checks::dispatch_state_node(&h.store).unwrap();
    assert_eq!(dispatched, "completed");
    assert_eq!(h.node.unacked(), 0, "every event was acknowledged");
}

#[tokio::test]
async fn a_message_during_a_turn_goes_next_and_the_item_hears_one_end() {
    let h = hub();
    h.bind();
    let first = h.running("one").await;
    assert_eq!(
        h.rt.prompt(S, "two", "user", &[]).unwrap(),
        Planned::Busy,
        "waits for the turn"
    );

    h.node.finish(&first, build::done()).await.unwrap();
    eventually_sync("second attempt", || h.attempts().len() == 2).await;
    assert!(h.ends().is_empty(), "the turn goes on with what was queued");
    let second = h.attempts()[1].clone();
    assert_ne!(turn_of(&first), turn_of(&second), "a new logical turn");
    h.wait_for_start(&second).await;
    h.node.finish(&second, build::done()).await.unwrap();
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.ends().len(), 1);
    assert_eq!(
        h.node.unacked(),
        0,
        "both starts and completions reached the Hub"
    );
}

#[tokio::test]
async fn a_passing_failure_with_no_tool_run_is_a_new_attempt_of_the_same_turn() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("attempt", || h.attempts().len() == 1).await;
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let first = h.attempts()[0].clone();
    let mut c = build::done();
    c.outcome = Outcome::Failed;
    c.stop_reason = "error".into();
    c.transient = true;
    c.error = Some(Error::later(Code::Unavailable, "temporary service failure"));
    h.node.finish(&first, c).await.unwrap();
    eventually_sync("retry planned", || h.attempts().len() == 2).await;
    let second = h.attempts()[1].clone();
    assert_eq!(turn_of(&first), turn_of(&second), "the same turn");
    assert_ne!(first.attempt(), second.attempt(), "a new attempt");
    assert!(h.ends().is_empty());
    assert!(h.rt.is_busy(S), "the turn keeps its session while it waits");
    let wait: i64 = node_checks::latest_command_retry_delay_start_turn(&h.store).unwrap();
    assert!(wait >= 19_000, "the retry waits ({wait} ms)");
}

/// B2b: the item hears the end of a turn under its last attempt, the gateway retry that ended it,
/// and a flush names the attempt it planned.
#[tokio::test]
async fn the_turn_end_names_the_last_attempt_of_its_retry_chain() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.count("start_turn") == 1).await;
    let first = h.attempts()[0].clone();
    h.transient_failure(&first).await;
    let retry = h.attempts()[1].clone();
    assert_eq!(
        h.rt.active_attempt(S).unwrap().as_deref(),
        Some(retry.attempt().as_str())
    );
    assert!(
        h.rt.same_turn(first.attempt().as_str(), retry.attempt().as_str())
            .unwrap()
    );
    // the retry goes now instead of after its wait
    steve_store::testkit::hub::node_fixtures::set_node_commands_retry_at(&h.store).unwrap();
    eventually_sync("retry sent", || h.count("start_turn") == 2).await;
    h.node.finish(&retry, build::done()).await.unwrap();
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.ends().len(), 1, "one end for the turn");
    assert_eq!(
        *h.ends.5.lock().unwrap(),
        [Some(retry.attempt().to_string())]
    );

    // the next turn, planned by a flush, is a turn of its own
    h.store.queued().add(S, "next", "user", &[]).unwrap();
    let (planned, next) = h.rt.flush_turn(S, None).unwrap();
    assert_eq!(planned, Planned::Created);
    let next = next.expect("the planned attempt");
    assert_eq!(h.rt.active_attempt(S).unwrap(), Some(next.clone()));
    assert!(!h.rt.same_turn(retry.attempt().as_str(), &next).unwrap());
}

#[tokio::test]
async fn a_failure_after_a_tool_ran_ends_the_turn() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let first = h.attempts()[0].clone();
    let mut c = build::done();
    c.outcome = Outcome::Failed;
    c.stop_reason = "error".into();
    c.transient = true;
    c.error = Some(Error::later(Code::Unavailable, "temporary service failure"));
    c.acted = true;
    h.node.finish(&first, c).await.unwrap();
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.attempts().len(), 1, "no retry once something ran");
}

#[tokio::test]
async fn cancel_targets_the_attempt_running_when_asked() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("cancel sent", || h.methods().contains(&"cancel")).await;
    let (_, op) = h
        .node
        .log()
        .into_iter()
        .find(|(m, _)| *m == "start_turn")
        .unwrap();
    assert!(h.node.cancel_requested(&op));
    let mut c = build::done();
    c.outcome = Outcome::Cancelled;
    c.stop_reason = "cancelled".into();
    c.transient = true;
    c.error = Some(Error::later(Code::Unavailable, "temporary service failure"));
    h.node.finish(&exec, c).await.unwrap();
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.attempts().len(), 1, "a cancelled turn is not retried");
    assert!(!h.rt.cancel(S).unwrap(), "nothing left to cancel");
}

#[tokio::test]
async fn cancel_attempt_with_an_old_attempt_queues_nothing() {
    let h = hub();
    h.bind();
    let exec = h.running("hello").await;
    let a1 = h.rt.active_attempt(S).unwrap().expect("a1 runs");
    h.rt.prompt(S, "next", "user", &[]).unwrap();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("the next turn", || h.attempts().len() == 2).await;
    let a2 = h.rt.active_attempt(S).unwrap().expect("a2 runs");
    assert_ne!(a1, a2);
    eventually_sync("a2 sent", || {
        h.methods().iter().filter(|m| **m == "start_turn").count() == 2
    })
    .await;
    assert!(!h.rt.cancel_attempt(S, &a1).unwrap(), "a1 is over");
    assert!(!h.rt.cancel_attempt(S, "att_nobody").unwrap());
    let cancels = || node_checks::command_count_stops(&h.store).unwrap();
    assert_eq!(cancels(), 0, "no command for a stale attempt");
    assert!(h.rt.is_busy(S), "a2 still runs");
    assert!(h.rt.cancel_attempt(S, &a2).unwrap());
    // queued now, or once the Node is known to hold a2's start
    eventually_sync("a2's cancel", || cancels() == 1).await;
}

/// Issue (B2a review): a stop frozen on an attempt that then failed in passing reaches its gateway
/// retry (the same turn, a new attempt, the same turn token); it never reaches
/// the next turn.
#[tokio::test]
async fn cancel_attempt_reaches_the_retry_of_its_turn() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "one", "user", &[]).unwrap();
    eventually_sync("started", || h.count("start_turn") == 1).await;
    let a1 = h.rt.active_attempt(S).unwrap().expect("a1 runs");
    let first = h.attempts()[0].clone();
    h.transient_failure(&first).await;
    let retry = h.rt.active_attempt(S).unwrap().expect("the retry waits");
    assert_ne!(a1, retry);
    let op: String =
        node_checks::latest_command_operation_id_by_method(&h.store, "start_turn").unwrap();

    assert!(
        h.rt.cancel_attempt(S, &a1).unwrap(),
        "the turn of a1 still runs"
    );
    let state: String = node_checks::command_state_by_operation(&h.store, &op).unwrap();
    assert_eq!(state, "rejected", "the retry is settled here, never sent");
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.ends(), [(S.to_string(), "cancelled".to_string(), None)]);
    assert_eq!(h.count("start_turn"), 1, "no second start_turn");
    assert!(!h.rt.is_busy(S));

    // a stop of that turn, late, leaves the next turn alone
    h.rt.prompt(S, "two", "user", &[]).unwrap();
    eventually_sync("the next turn", || h.count("start_turn") == 2).await;
    assert!(!h.rt.cancel_attempt(S, &a1).unwrap(), "a1's turn is over");
    assert!(!h.rt.cancel_attempt(S, &retry).unwrap());
    let cancels: i64 = node_checks::command_count_stops(&h.store).unwrap();
    assert_eq!(cancels, 0, "nothing queued for the next turn");
    assert!(h.rt.is_busy(S), "the next turn still runs");
}

#[tokio::test]
async fn the_same_events_again_are_stored_once() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    let (s, b) = text(&exec, "x");
    h.node.emit(s, b).await.unwrap();
    // the Node did not hear the ack and sends what it kept again
    let replay = h.seen.seen.lock().unwrap().clone();
    eventually_sync("applied", || {
        node_checks::event_count_by_kind(&h.store, "text").unwrap() == 1
    })
    .await;
    let before: i64 = node_checks::event_count(&h.store).unwrap();
    let sink = Sink(Arc::downgrade(&h.rt));
    sink.commit(EventBatch {
        events: replay.clone(),
    })
    .await
    .unwrap();
    sink.commit(EventBatch { events: replay }).await.unwrap();
    assert_eq!(node_checks::event_count(&h.store).unwrap(), before);
}

#[tokio::test]
async fn a_busy_node_gets_the_very_same_command_again() {
    let h = hub();
    // a Node out of room
    h.node.refuse(
        "start_turn",
        Some(Error::later(Code::Exhausted, "scripted refusal")),
    );
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("refused", || {
        node_checks::command_coalesce_max_lease_generation_0_start_turn(&h.store).unwrap() >= 1
    })
    .await;
    let state: String = node_checks::command_state_by_method(&h.store, "start_turn").unwrap();
    assert_eq!(
        state, "pending",
        "exhausted is sent again, never a new attempt"
    );
    assert_eq!(h.attempts().len(), 1);
}

/// Issue: a Node out of room (Exhausted) was asked again every second, forever, and nobody was
/// told. Now the same command waits longer each time and the session hears it once.
#[tokio::test]
async fn an_exhausted_node_backs_off_tells_the_session_once_and_runs_the_same_command_later() {
    let h = clocked_hub();
    h.node.refuse(
        "start_turn",
        Some(Error::later(Code::Exhausted, "scripted refusal")),
    );
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    let exhausted = || {
        node_checks::command_max_json_extract_receipt_exhausted_start_turn(&h.store)
            .unwrap()
            .unwrap_or(0)
    };
    let mut delays = vec![];
    for n in 1..=3 {
        eventually_sync("refused again", || exhausted() == n).await;
        // the time between the refusal and the next send
        delays.push(node_checks::start_turn_retry_delay_since_update(&h.store).unwrap());
        let at: i64 = node_checks::command_retry_at_by_method(&h.store, "start_turn").unwrap();
        h.advance_to(at - 1).await;
        assert_eq!(exhausted(), n, "no resend before the persisted deadline");
        if n < 3 {
            h.advance_to(at).await;
        }
    }
    for (d, want) in delays.iter().zip([2_000, 4_000, 8_000]) {
        assert!((want..want + 50).contains(d), "{delays:?}");
    }
    let notes: i64 = node_checks::node_refusal_notice_count(&h.store).unwrap();
    assert_eq!(notes, 1, "one note, not one per retry");
    assert_eq!(h.attempts().len(), 1, "never a new attempt");
    let state: String = node_checks::command_state_by_method(&h.store, "start_turn").unwrap();
    assert_eq!(state, "pending");
    assert!(!h.methods().contains(&"start_turn"));

    // room again: the very same operation runs, once
    h.node.refuse("start_turn", None);
    h.advance_to(node_checks::command_retry_at_by_method(&h.store, "start_turn").unwrap())
        .await;
    eventually_sync("start_turn", || h.methods().contains(&"start_turn")).await;
    eventually_sync("active", || h.phase() == "active").await;
    let ran: Vec<_> = h
        .node
        .log()
        .into_iter()
        .filter(|(m, _)| *m == "start_turn")
        .collect();
    assert_eq!(ran.len(), 1);
    let op: String = node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap();
    assert_eq!(ran[0].1.to_string(), op);
    let commands: i64 = node_checks::command_count_by_method(&h.store, "start_turn").unwrap();
    assert_eq!(commands, 1);
    assert_eq!(h.attempts().len(), 1);
}

#[tokio::test]
async fn an_exhausted_refusal_with_retry_never_rejects_immediately() {
    let h = hub();
    h.node.refuse(
        "start_turn",
        Some(Error::new(Code::Exhausted, "permanent exhausted fixture").retry(Retry::Never)),
    );
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("rejected", || {
        node_checks::command_state_by_method(&h.store, "start_turn").is_ok_and(|s| s == "rejected")
            && !h.ends().is_empty()
    })
    .await;
    assert_eq!(h.commands("start_turn"), 1);
    assert!(matches!(
        h.ends().as_slice(),
        [(_, reason, _)] if reason == "error"
    ));
}

#[tokio::test]
async fn steves_lead_goes_first_once_and_attachments_go_by_hash() {
    let h = hub();
    steve_store::testkit::hub::node_fixtures::seed_files(&h.store, &"a".repeat(64)).unwrap();
    h.bind();
    let f = FileRef {
        id: "f1".into(),
        name: "a.txt".into(),
        mime: "text/plain".into(),
        size: 3,
    };
    h.rt.prompt(S, "look", "user", std::slice::from_ref(&f))
        .unwrap();
    // the open is not done yet: the lead joins the queue in front, once
    eventually_sync("opened", || {
        h.methods().contains(&"start_turn") || h.phase() == "ready"
    })
    .await;
    let _ = h.rt.flush(S, Some(("lead", "steve")));
    let _ = h.rt.flush(S, Some(("lead", "steve")));
    eventually_sync("attempt", || h.attempts().len() == 1).await;
    let spec: String = node_checks::attempt_spec(&h.store).unwrap();
    let spec: TurnSpec = serde_json::from_str(&spec).unwrap();
    let Part::Text { text } = &spec.run.prompt[0] else {
        panic!("text first")
    };
    assert!(text == "look" || text == "lead\n\nlook", "{text}");
    assert!(
        spec.run
            .prompt
            .iter()
            .any(|p| matches!(p, Part::File { name, .. } if name == "a.txt"))
    );
    let users: i64 = node_checks::event_count_user_steve_v1(&h.store).unwrap();
    assert!(users >= 1);
    let published = h.published.lock().unwrap();
    assert!(
        published
            .iter()
            .any(|e| matches!(e, steve_types::BusEvent::Live(steve_types::LiveEvent::Work(steve_types::WorkLiveEvent::Event { kind, .. })) if kind == "user")),
        "the browser hears the turn's messages"
    );
}

/// N0e-E9: a message whose attachment the Hub no longer has goes without it instead of staying
/// queued.
#[tokio::test]
async fn a_message_whose_file_is_gone_goes_without_it() {
    let h = hub();
    h.bind();
    let f = FileRef {
        id: "f_gone".into(),
        name: "gone.txt".into(),
        mime: "text/plain".into(),
        size: 3,
    };
    h.rt.prompt(S, "still here", "user", std::slice::from_ref(&f))
        .unwrap();
    eventually_sync("attempt", || h.attempts().len() == 1).await;
    let spec: String = node_checks::attempt_spec(&h.store).unwrap();
    let spec: TurnSpec = serde_json::from_str(&spec).unwrap();
    assert!(
        matches!(&spec.run.prompt[..], [Part::Text { text }] if text == "still here"),
        "{:?}",
        spec.run.prompt
    );
    let queued: i64 = node_checks::queued_count(&h.store).unwrap();
    assert_eq!(queued, 0, "not left queued");
}

#[tokio::test]
async fn a_permission_is_a_card_and_its_answer_goes_to_the_very_request() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    let req = perm("p1", exec.clone(), "git push");
    h.node.ask_permission(req.clone()).await.unwrap();
    eventually_sync("card", || {
        node_checks::decision_count_tool_call_open(&h.store).unwrap() == 1
    })
    .await;
    let d: String = node_checks::decision_id_by_subject_type(&h.store, "tool_call").unwrap();
    let q: String = node_checks::decision_question_by_subject_type(&h.store, "tool_call").unwrap();
    assert_eq!(q, "允许执行：git push");
    let shown: i64 = node_checks::event_count_by_kind(&h.store, "permission").unwrap();
    assert_eq!(shown, 1);
    // the same request again (a replay) makes no second card
    let replay = h.seen.seen.lock().unwrap().clone();
    Sink(Arc::downgrade(&h.rt))
        .commit(EventBatch { events: replay })
        .await
        .unwrap();
    assert!(
        h.rt.answer_permission(steve_core::PermissionAnswer::resolve(
            &d,
            1,
            "owner",
            "allow_once",
            ""
        ))
        .unwrap()
    );
    eventually_sync("answered", || h.methods().contains(&"resolve_permission")).await;
    eventually_sync("card settled", || {
        node_checks::decision_status_by_id(&h.store, &d).unwrap() == "resolved"
    })
    .await;
    assert_eq!(
        node_checks::decision_count_by_subject_type(&h.store, "tool_call").unwrap(),
        1
    );
    assert!(
        !h.rt
            .answer_permission(steve_core::PermissionAnswer::resolve(
                &d,
                1,
                "owner",
                "allow_once",
                ""
            ))
            .unwrap(),
        "answered once"
    );
}

#[tokio::test]
async fn permission_card_preserves_verbatim_command_and_digest_binding() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    let raw_cmd = "TOKEN_LIMIT=4000 curl -H \"Authorization: Bearer abc.def\" \"https://example.com/item/42?id=99&token=url_tok_123\" ghp_testToken123456";
    let req = perm("p-verbatim", exec.clone(), raw_cmd);
    h.node.ask_permission(req.clone()).await.unwrap();
    eventually_sync("card", || {
        node_checks::decision_count_tool_call_open(&h.store).unwrap() == 1
    })
    .await;
    let d_id: String = node_checks::decision_id_by_subject_type(&h.store, "tool_call").unwrap();
    let dec = h.store.decisions().get(&d_id).unwrap().unwrap();
    assert_eq!(dec.question, format!("允许执行：{raw_cmd}"));
    assert!(dec.draft.contains("TOKEN_LIMIT=4000"), "{}", dec.draft);
    assert!(
        dec.draft
            .contains("https://example.com/item/42?id=99&token=url_tok_123"),
        "{}",
        dec.draft
    );
    assert!(dec.draft.contains("Bearer abc.def"), "{}", dec.draft);
    assert!(dec.draft.contains("ghp_testToken123456"), "{}", dec.draft);
    assert!(!dec.draft.contains("[REDACTED]"), "{}", dec.draft);

    let events = h.store.events().after(S, 0, 100).unwrap();
    let perm_ev = events
        .iter()
        .find(|e| e.kind == "permission")
        .expect("permission event");
    let perm_title = perm_ev.data["title"].as_str().unwrap();
    assert_eq!(perm_title, raw_cmd);
    assert!(!perm_title.contains("[REDACTED]"), "{perm_title}");

    assert!(
        h.rt.answer_permission(steve_core::PermissionAnswer::resolve(
            &d_id,
            1,
            "owner",
            "allow_once",
            ""
        ))
        .unwrap()
    );
    eventually_sync("answered", || h.methods().contains(&"resolve_permission")).await;
    eventually_sync("card settled", || {
        node_checks::decision_status_by_id(&h.store, &d_id).unwrap() == "resolved"
    })
    .await;
    let sent = h.seen.seen.lock().unwrap();
    assert!(!sent.is_empty());
    let commands = h.methods();
    assert!(commands.contains(&"resolve_permission"));
}

#[tokio::test]
async fn a_card_expires_with_its_attempt() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    h.node
        .ask_permission(perm("p1", exec.clone(), "rm -rf x"))
        .await
        .unwrap();
    eventually_sync("card", || {
        node_checks::decision_count_by_subject_type(&h.store, "tool_call").unwrap() == 1
    })
    .await;
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("expired", || {
        node_checks::decision_status_by_subject_type(&h.store, "tool_call").unwrap() == "expired"
    })
    .await;
    let d: String = node_checks::decision_id_by_subject_type(&h.store, "tool_call").unwrap();
    assert_eq!(h.perm_state(&d), "expired");
    assert!(
        !h.rt
            .answer_permission(steve_core::PermissionAnswer::resolve(
                &d,
                1,
                "owner",
                "allow_once",
                ""
            ))
            .unwrap()
    );
}

fn usage(id: &str, cost: &str) -> EventBody {
    EventBody::Usage {
        report: UsageReport {
            report_id: id.into(),
            model: Some("sonnet".into()),
            meter_epoch: Epoch::try_from("m1".to_string()).unwrap(),
            scope: UsageScope::Main,
            measurement: Measurement::Cumulative,
            tokens: Tokens::default(),
            context_used: Some(1000),
            context_limit: Some(200_000),
            cost: Some(Money {
                decimal: cost.into(),
                currency: "USD".into(),
            }),
        },
    }
}

#[tokio::test]
async fn usage_and_tools_reach_the_session_and_the_attempts_statistics() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    let sub = || Subject::Execution(exec.clone());
    h.node.emit(sub(), usage("u1", "0.5")).await.unwrap();
    h.node.emit(sub(), usage("u2", "0.8")).await.unwrap();
    let tool = ToolView {
        id: CallId::try_from("c1".to_string()).unwrap(),
        parent: None,
        origin: ToolOrigin::Harness,
        name: "Bash".into(),
        category: ToolCategory::Exec,
        title: "ls".into(),
        description: None,
        target: Some("ls".into()),
        phase: ToolPhase::Running,
        action: None,
        evidence: None,
        result: vec![],
        error: None,
        duration_ms: None,
    };
    h.node
        .emit(sub(), EventBody::ToolChanged { tool: tool.clone() })
        .await
        .unwrap();
    let mut failed = tool;
    failed.phase = ToolPhase::Failed;
    h.node
        .emit(sub(), EventBody::ToolChanged { tool: failed })
        .await
        .unwrap();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    let cost: f64 = node_checks::session_cost_by_id(&h.store, &S).unwrap();
    assert!(
        (cost - 0.8).abs() < 1e-9,
        "the running total, counted once: {cost}"
    );
    let used: i64 = node_checks::session_used_by_id(&h.store, &S).unwrap();
    assert_eq!(used, 1000);
    assert_eq!(h.ends.1.lock().unwrap().len(), 1, "started once");
    assert!(
        h.ends.1.lock().unwrap()[0].ends_with(":true"),
        "answers the prompt"
    );
    let f = h.ends.2.lock().unwrap()[0].clone();
    assert_eq!((f.tools, f.tool_errors), (1, 1));
    assert_eq!(f.tool_kinds.get("exec"), Some(&1));
    assert_eq!(f.tool_kinds.get("tool:Bash"), Some(&1));
    assert!((f.cost.unwrap() - 0.8).abs() < 1e-9);
}

#[tokio::test]
async fn live_usage_survives_restart_report_replay_final_and_cancel() {
    let mut h = hub();
    h.bind();
    h.rt.prompt(S, "live usage", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    let live = |id: &str, measurement: Measurement, n: u64| {
        let EventBody::Usage { mut report } = usage(id, "0") else {
            unreachable!()
        };
        report.cost = None;
        report.measurement = measurement;
        report.tokens = Tokens {
            input: Some(n),
            output: Some(0),
            cache_read: Some(0),
            cache_write: Some(0),
            reasoning: None,
        };
        EventBody::Usage { report }
    };
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            live("first", Measurement::Delta, 100),
        )
        .await
        .unwrap();
    eventually_sync("live booked before end", || {
        node_checks::usage_records_coalesce_sum_input_0(&h.store).unwrap() == 100
    })
    .await;
    assert_eq!(node_checks::turn_count_without_ended(&h.store).unwrap(), 1);
    h.restart_hub().await;
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            live("first", Measurement::Delta, 100),
        )
        .await
        .unwrap();
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            live("snapshot", Measurement::Cumulative, 120),
        )
        .await
        .unwrap();
    eventually_sync("snapshot replaces delta", || {
        node_checks::usage_records_sum_input(&h.store).unwrap() == 120
    })
    .await;
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            live("final", Measurement::Final, 140),
        )
        .await
        .unwrap();
    eventually_sync("final replaces snapshot", || {
        node_checks::usage_records_sum_input(&h.store).unwrap() == 140
    })
    .await;
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            live("late-delta", Measurement::Delta, 900),
        )
        .await
        .unwrap();
    eventually_sync("late report applied", || {
        node_checks::usage_reports_count(&h.store).unwrap() == 4
    })
    .await;
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("cancel sent", || h.methods().contains(&"cancel")).await;
    let mut completion = build::done();
    completion.outcome = Outcome::Cancelled;
    completion.stop_reason = "cancelled".into();
    h.node.finish(&exec, completion).await.unwrap();
    eventually_sync("cancelled", || !h.ends().is_empty()).await;
    let replay = h.seen.seen.lock().unwrap().clone();
    Sink(Arc::downgrade(&h.rt))
        .commit(EventBatch { events: replay })
        .await
        .unwrap();
    assert_eq!(node_checks::usage_records_sum_input(&h.store).unwrap(), 140);
    assert_eq!(node_checks::stat_daily_sum_input(&h.store).unwrap(), 140);
    assert_eq!(node_checks::stat_daily_sum_turns(&h.store).unwrap(), 1);
}

/// M3: what a Node reports as cost is checked before it reaches the session. NaN, inf, negative
/// and non-decimal figures add nothing (they could clear or lower the cost), a running total that
/// went down adds nothing, a jump past the per-report cap or past the attempt's cap is refused,
/// and context sizes too big to be real are ignored. So the cost only ever goes up, within caps.
#[tokio::test]
async fn bad_cost_reports_never_clear_lower_or_inflate_the_cost() {
    let h = hub();
    h.rt.set_cost_caps(steve_hub::wire::node_runtime::CostCaps::new(5.0, 6.0));
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    let sub = || Subject::Execution(exec.clone());
    let cost = || node_checks::optional_session_cost_by_id(&h.store, &S).unwrap();
    h.node.emit(sub(), usage("u1", "1")).await.unwrap();
    for (i, bad) in [
        "NaN", "inf", "-inf", "-1000", "-1e300", "1e300", "0x10", " 2",
    ]
    .iter()
    .enumerate()
    {
        h.node
            .emit(sub(), usage(&format!("bad{i}"), bad))
            .await
            .unwrap();
    }
    // lower than the running total: nothing comes off
    h.node.emit(sub(), usage("u2", "0.5")).await.unwrap();
    // a jump of 10 is past one report's cap: refused, and the total moves on from it
    h.node.emit(sub(), usage("u3", "11")).await.unwrap();
    h.node.emit(sub(), usage("u4", "13")).await.unwrap();
    // 1 + 2 so far; 3.5 more would pass the attempt's 6
    h.node.emit(sub(), usage("u5", "16.5")).await.unwrap();
    let mut huge = usage("u6", "13.5");
    if let EventBody::Usage { report } = &mut huge {
        report.context_used = Some(u64::MAX);
        report.context_limit = Some(u64::MAX);
    }
    h.node.emit(sub(), huge).await.unwrap();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    let c = cost().expect("never cleared");
    assert!((c - 3.0).abs() < 1e-9, "1, then 2 (11 to 13): {c}");
    let used: i64 = node_checks::session_used_by_id(&h.store, &S).unwrap();
    assert_eq!(used, 1000, "an impossible context size is ignored");
    let f = h.ends.2.lock().unwrap()[0].clone();
    assert!(
        (f.cost.unwrap() - 3.0).abs() < 1e-9,
        "the statistics see the same: {:?}",
        f.cost
    );
}

impl H {
    /// Runs one turn to its end, leaving the session ready.
    async fn one_turn(&self, text: &str) {
        let before = self.ends().len();
        let exec = self.running(text).await;
        self.node.finish(&exec, build::done()).await.unwrap();
        eventually_sync("turn end", || self.ends().len() > before).await;
        eventually_sync("ready", || self.phase() == "ready").await;
    }

    fn count(&self, method: &str) -> usize {
        self.methods().iter().filter(|m| **m == method).count()
    }
}

#[tokio::test]
async fn release_lets_an_idle_session_go_and_only_an_idle_one() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    assert_eq!(h.rt.release(S).unwrap(), Release::Busy, "busy: not let go");
    let exec = h.attempts()[0].clone();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("ready", || h.phase() == "ready").await;

    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    assert_eq!(h.phase(), "releasing");
    assert!(
        matches!(h.rt.release(S).unwrap(), Release::Pending(_)),
        "already being let go"
    );
    eventually_sync("released", || h.phase() == "released").await;
    assert_eq!(h.count("release_session"), 1);
    let receipt: String =
        node_checks::command_state_by_method(&h.store, "release_session").unwrap();
    assert_eq!(receipt, "finished");
    assert_eq!(
        h.rt.release(S).unwrap(),
        Release::Gone,
        "nothing open to let go"
    );
    assert!(!h.rt.is_busy(S));
}

#[tokio::test]
async fn a_released_session_opens_again_for_the_next_message_with_its_resume_handle() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    eventually_sync("released", || h.phase() == "released").await;

    assert_eq!(
        h.rt.prompt(S, "again", "user", &[]).unwrap(),
        Planned::Busy,
        "waits for the open"
    );
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert_eq!(
        h.methods(),
        [
            "prepare_workspace",
            "open_session",
            "start_turn",
            "release_session",
            "open_session",
            "start_turn"
        ]
    );
    let resume: Option<String> = node_checks::latest_command_resume_open_session(&h.store).unwrap();
    assert!(resume.is_some(), "continues the same conversation");
    let first: Option<String> = node_checks::first_command_resume_open_session(&h.store).unwrap();
    assert!(first.is_none(), "the first open had nothing to resume");
}

#[tokio::test]
async fn a_message_queued_while_releasing_reopens_once_the_release_is_done() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    // both before the release goes out (one thread: nothing is sent until the test waits)
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    assert_eq!(h.rt.prompt(S, "more", "user", &[]).unwrap(), Planned::Busy);
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.count("release_session"), 1);
    assert_eq!(h.count("open_session"), 2, "opened again after the release");
    let queued: i64 = node_checks::queued_count_by_session(&h.store, &S).unwrap();
    assert_eq!(queued, 0, "the message went with the turn");
    let exec = h.attempts().last().unwrap().clone();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("second end", || h.ends().len() == 2).await;
    assert_eq!(h.phase(), "ready");
}

/// A4: an open session idle past the limit is let go once; the next
/// message opens it again, resuming the conversation.
#[tokio::test]
async fn an_idle_session_is_let_go_once_and_the_next_message_resumes_it() {
    let h = hub();
    h.rt.set_idle_release(300);
    h.bind();
    h.one_turn("hello").await;
    eventually_sync("released", || h.phase() == "released").await;
    // more passes of the worker let nothing else go
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(h.count("release_session"), 1);

    assert_eq!(h.rt.prompt(S, "again", "user", &[]).unwrap(), Planned::Busy);
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.count("open_session"), 2);
    let resume: Option<String> = node_checks::latest_command_resume_open_session(&h.store).unwrap();
    assert!(resume.is_some(), "continues the same conversation");
}

#[tokio::test]
async fn a_session_with_a_turn_running_is_not_let_go_however_long_it_takes() {
    let h = hub();
    h.rt.set_idle_release(0);
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(h.phase(), "active");
    assert_eq!(h.count("release_session"), 0);
    // over: idle from now, let go
    let exec = h.attempts()[0].clone();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("released", || h.phase() == "released").await;
    assert_eq!(h.count("release_session"), 1);
}

#[tokio::test]
async fn a_session_with_a_message_waiting_is_not_let_go() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    // held (an upgrade drain): the message waits in the queue of a session that is open
    h.rt.hold(true);
    assert_eq!(h.rt.prompt(S, "later", "user", &[]).unwrap(), Planned::Held);
    h.rt.set_idle_release(0);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(h.phase(), "ready");
    assert_eq!(h.count("release_session"), 0);
}

/// Review of A4 with N1-6: an idle session paused on a faulted stream is sent no new command,
/// its idle release included, until reconciliation.
#[tokio::test]
async fn an_idle_session_on_a_faulted_stream_is_not_let_go() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    let stream = derived_id("session", S);
    let n = fixtures::fault_stream(&h.store, &stream).unwrap();
    assert_eq!(n, 1, "the session's stream is known");
    h.rt.set_idle_release(0);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(h.phase(), "ready");
    assert_eq!(h.count("release_session"), 0);
}

#[tokio::test]
async fn a_session_with_an_open_card_is_not_let_go() {
    let h = hub();
    h.rt.set_idle_release(0);
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    h.node
        .ask_permission(perm("p1", exec.clone(), "git push"))
        .await
        .unwrap();
    eventually_sync("card", || {
        node_checks::decision_count_tool_call_open(&h.store).unwrap() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(h.count("release_session"), 0, "waits on the person");
    assert_eq!(h.phase(), "active");
}

#[tokio::test]
async fn an_unknown_attempt_keeps_its_session_and_cancel_abandons_it() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    eventually_sync("active", || h.phase() == "active").await;
    let exec = h.attempts()[0].clone();
    let (_, start_op) = h
        .node
        .log()
        .into_iter()
        .find(|(m, _)| *m == "start_turn")
        .unwrap();
    // the Node restarted and cannot tell what the attempt did
    h.node.lose_track(&exec).unwrap();
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            EventBody::OperationChanged {
                receipt: Receipt {
                    operation: start_op.clone(),
                    state: Observed::Unknown {
                        reason: "node restarted".into(),
                    },
                },
            },
        )
        .await
        .unwrap();
    eventually_sync("unknown", || {
        node_checks::attempt_state(&h.store).unwrap() == "unknown"
    })
    .await;
    assert_eq!(
        h.rt.prompt(S, "next", "user", &[]).unwrap(),
        Planned::Busy,
        "an unknown attempt keeps its session"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        h.attempts().len(),
        1,
        "never sent again, never worked around"
    );
    assert!(h.rt.is_busy(S));

    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("abandon sent", || h.methods().contains(&"abandon")).await;
    assert!(!h.methods().contains(&"cancel"), "abandoned, not cancelled");
    let target: String = node_checks::command_target_abandon(&h.store).unwrap();
    assert_eq!(
        target,
        start_op.as_str(),
        "the very attempt that was unknown"
    );

    // the Node proves it stopped: the turn is over, interrupted
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.ends()[0].1, "abandoned");
    let dispatched: String = node_checks::first_dispatch_state_node(&h.store).unwrap();
    assert_eq!(dispatched, "interrupted");
    assert_eq!(h.count("abandon"), 1);
    // the harness went with it: what waited opens the session again before its turn
    eventually_sync("next turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.count("open_session"), 2);
    let refused: i64 = node_checks::command_count_start_turn_rejected(&h.store).unwrap();
    assert_eq!(refused, 0, "no turn on a released session");
    assert_eq!(h.attempts().len(), 2);
    assert_ne!(turn_of(&h.attempts()[0]), turn_of(&h.attempts()[1]));
}

/// A Node whose host did not come up: its sessions refuse work instead of queueing it.
#[tokio::test]
async fn a_stopped_runtime_refuses_instead_of_queueing() {
    let h = hub();
    h.bind();
    eventually_sync("ready", || h.phase() == "ready").await;
    h.rt.stop("its tools did not connect");
    let e = h.rt.prompt(S, "hello", "user", &[]).unwrap_err();
    assert!(e.to_string().contains("not running"), "{e}");
    assert!(h.rt.flush(S, Some(("lead", "steve"))).is_err());
    assert!(h.rt.cancel(S).is_err());
    assert!(h.rt.release(S).is_err());
    let queued: i64 = node_checks::queued_count_by_session(&h.store, &S).unwrap();
    assert_eq!(queued, 0, "nothing waits for a sender that never runs");
    assert_eq!(h.count("start_turn"), 0);
    // a new session is not bound to it either
    let e =
        h.rt.bind(&Binding {
            session: "s2".into(),
            resource: "item:s2".into(),
            prepare: PrepareKind::Scratch,
            choice: build::choice(),
            policy: build::policy(),
        })
        .unwrap_err();
    assert!(e.to_string().contains("not running"), "{e}");
    let bound: i64 = node_checks::binding_count_by_session(&h.store, "s2").unwrap();
    assert_eq!(bound, 0);
}

/// The Node let the session go by itself, then refuses to open it again: the session is not
/// wedged in `opening`; the user hears why, and only a human retry can open it.
#[tokio::test]
async fn a_refused_reopen_does_not_wedge_the_session() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    // the Node says it is released, but the fake still holds it open: the open is refused
    let mut view = h
        .seen
        .seen
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|e| match &e.body {
            EventBody::SessionChanged { view } => Some(view.clone()),
            _ => None,
        })
        .unwrap();
    view.phase = SessionPhase::Released;
    h.node
        .emit(
            Subject::Session {
                session: SessionId::new(S).unwrap(),
            },
            EventBody::SessionChanged { view },
        )
        .await
        .unwrap();
    eventually_sync("released", || h.phase() == "released").await;
    let ends = h.ends().len();
    assert_eq!(h.rt.prompt(S, "again", "user", &[]).unwrap(), Planned::Busy);
    eventually_sync("refused open reported", || h.ends().len() == ends + 1).await;
    let (session, stop, error) = h.ends().last().unwrap().clone();
    assert_eq!(
        (session.as_str(), stop.as_str()),
        (S, steve_store::SESSION_START_FAILURE)
    );
    assert!(error.unwrap().contains("没能重新打开会话"));
    assert_eq!(h.phase(), "released", "back where it was, not opening");
    let state: String =
        node_checks::latest_command_state_by_method(&h.store, "open_session").unwrap();
    assert_eq!(state, "rejected");
    let opens: i64 = node_checks::command_count_by_method(&h.store, "open_session").unwrap();
    assert_eq!(opens, 2, "never sent again by itself");
    let queued: i64 = node_checks::queued_count_by_session(&h.store, &S).unwrap();
    assert_eq!(queued, 1, "the message still waits");

    // once the Node has really let it go, an explicit retry opens it and both go
    h.node
        .release_session(build::cmd("op_test_release", SessionId::new(S).unwrap()))
        .await
        .unwrap();
    assert_eq!(h.rt.prompt(S, "third", "user", &[]).unwrap(), Planned::Held);
    h.rt.retry_open(S, &build::choice()).unwrap();
    eventually_sync("reopened turn", || h.count("start_turn") == 2).await;
    let opens: i64 = node_checks::command_count_by_method(&h.store, "open_session").unwrap();
    assert_eq!(opens, 3);
    let queued: i64 = node_checks::queued_count_by_session(&h.store, &S).unwrap();
    assert_eq!(queued, 0);
}

/// An applied event delivered again (the Node never heard the ack) is acknowledged and nothing
/// happens.
#[tokio::test]
async fn an_event_delivered_again_is_acknowledged_and_not_applied_again() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("attempt", || h.attempts().len() == 1).await;
    let exec = h.attempts()[0].clone();
    eventually_sync("running", || h.phase() == "active").await;
    let (s, b) = text(&exec, "x");
    h.node.emit(s, b).await.unwrap();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || h.ends().len() == 1).await;
    let events: i64 = node_checks::event_count(&h.store).unwrap();
    let marks: Vec<(String, i64)> = fixtures::stream_watermarks(&h.store).unwrap();

    let replay = h.seen.seen.lock().unwrap().clone();
    let ack = h
        .seen
        .to
        .commit(EventBatch {
            events: replay.clone(),
        })
        .await
        .unwrap();
    let streams: std::collections::HashSet<_> =
        replay.iter().map(|e| e.cursor.stream.clone()).collect();
    assert_eq!(
        ack.durable.len(),
        streams.len(),
        "every stream acknowledged"
    );
    for w in &ack.durable {
        let top = replay
            .iter()
            .filter(|e| e.cursor.stream == w.stream)
            .map(|e| e.cursor.seq)
            .max()
            .unwrap();
        assert_eq!(w.seq, top);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(node_checks::event_count(&h.store).unwrap(), events);
    let again: Vec<(String, i64)> = fixtures::stream_watermarks(&h.store).unwrap();
    assert_eq!(again, marks);
    assert_eq!(h.ends().len(), 1, "the turn ended once");
}

/// A released session opens again where it left off: with the resume handle of the Node's last
/// view of it.
#[tokio::test]
async fn a_released_session_opens_again_with_its_resume_handle() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    eventually_sync("released", || h.phase() == "released").await;
    h.rt.prompt(S, "again", "user", &[]).unwrap();
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    let resume: Option<String> = node_checks::latest_command_resume_open_session(&h.store).unwrap();
    assert!(resume.is_some());
}

// ── D5: release, refusals, Hub restart and reconciliation ──

impl H {
    /// The Hub process restarts on the same database and the same Node: a new coordinator that
    /// reconciles with the Node before it sends anything.
    async fn restart_hub(&mut self) {
        self.restart_hub_at(None).await;
    }

    /// [`Self::restart_hub`], the clock moved to `at` before the new coordinator starts.
    async fn restart_hub_at(&mut self, at: Option<i64>) {
        let rt = match &self.clock {
            Some(clock) => NodeRuntime::with_clock(
                self.store.clone(),
                self.node.clone(),
                self.ends.clone(),
                clock.clone(),
            ),
            None => NodeRuntime::new(self.store.clone(), self.node.clone(), self.ends.clone()),
        };
        let seen = Arc::new(Tee {
            to: Sink(Arc::downgrade(&rt)),
            seen: Mutex::new(vec![]),
            stash: Mutex::new(None),
        });
        self.node.connect(seen.clone());
        let old = Arc::downgrade(&self.rt);
        self.rt = rt;
        self.seen = seen;
        eventually_sync("old Hub gone", || old.upgrade().is_none()).await;
        if let Some(at) = at {
            self.clock().advance_to(at);
        }
        // the boot closes the statistics rows the restart cut, before anything runs
        acp_stats::interrupt_open(&self.store, steve_store::now());
        self.rt.start();
        eventually_sync("reconciled", || self.rt.is_reconciled()).await;
    }

    /// The statistics rows of the attempts: (ended, stop_reason), in the attempts' order.
    fn stat_rows(&self) -> Vec<(Option<i64>, Option<String>)> {
        fixtures::attempt_statistics(&self.store).unwrap()
    }

    /// The prompt text of the n-th attempt.
    fn prompt_of(&self, n: usize) -> String {
        node_checks::nth_attempt_prompt_0_text(&self.store, n as i64).unwrap()
    }

    fn systems(&self, like: &str) -> i64 {
        node_checks::event_count_by_session_system_by_text(&self.store, &S, &format!("%{}%", like))
            .unwrap()
    }

    /// The state of the latest command of `method` (open and release ids are random).
    fn last_state(&self, method: &str) -> String {
        node_checks::latest_command_state_by_method(&self.store, &method).unwrap()
    }

    fn state_of(&self, op: &str) -> String {
        node_checks::command_state_by_operation(&self.store, &op).unwrap()
    }
}

#[tokio::test]
async fn restart_leaves_a_single_unsettled_attempt_until_explicit_abandon() {
    let mut h = hub();
    h.bind();
    h.rt.prompt(S, "first", "user", &[]).unwrap();
    eventually_sync("running", || {
        node_checks::attempt_count_by_state(&h.store, "running").unwrap() == 1
    })
    .await;
    h.node.restart();
    for _ in 0..2 {
        h.restart_hub().await;
        eventually_sync("unknown", || {
            node_checks::attempt_count_by_state(&h.store, "unknown").unwrap() == 1
        })
        .await;
        assert!(h.ends().is_empty());
        assert_eq!(h.count("start_turn"), 1);
        assert_eq!(h.count("abandon"), 0);
    }
    h.rt.cancel(S).unwrap();
    eventually_sync("confirmed stop", || h.ends().len() == 1).await;
    assert_eq!(h.ends()[0].1, "abandoned");
    assert_eq!(h.count("abandon"), 1);
}

/// B6: a person who pressed Stop on the attempt before the Hub's own abandon landed is answered
/// as a Stop: the turn ends `abandoned`, never continued.
#[tokio::test]
async fn a_stop_pressed_on_a_restart_cut_turn_stays_a_stop() {
    let mut h = hub();
    h.bind();
    h.rt.prompt(S, "first", "user", &[]).unwrap();
    eventually_sync("running", || {
        node_checks::attempt_count_by_state(&h.store, "running").unwrap() == 1
    })
    .await;
    h.node.restart();
    h.restart_hub().await;
    assert_eq!(h.planned("abandon"), 0);
    assert_eq!(
        node_checks::attempt_state(&h.store).unwrap(),
        "unknown",
        "still unknown: yours"
    );
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("abandoned", || h.ends().len() == 1).await;
    assert_eq!(h.ends()[0].1, "abandoned", "a Stop is never continued");
}

/// A restart lets every Node session go silently: an idle one is found released, so the next
/// message opens it again instead of a turn the Node refuses.
#[tokio::test]
async fn a_restart_lets_an_idle_session_go_and_the_next_message_opens_it_again() {
    let mut h = hub();
    h.bind();
    h.one_turn("hello").await;
    h.node.restart();
    h.restart_hub().await;
    assert_eq!(h.phase(), "released");
    h.rt.prompt(S, "again", "user", &[]).unwrap();
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.count("open_session"), 2);
    let refused: i64 = node_checks::command_count_start_turn_rejected(&h.store).unwrap();
    assert_eq!(refused, 0);
}

/// An open permission card whose request the Node no longer waits for (it restarted) expires.
#[tokio::test]
async fn reconciling_expires_cards_nobody_waits_for() {
    let mut h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("running", || {
        node_checks::attempt_count_by_state(&h.store, "running").unwrap() == 1
    })
    .await;
    let exec = h.attempts()[0].clone();
    h.node
        .ask_permission(perm("p1", exec, "rm -rf build"))
        .await
        .unwrap();
    eventually_sync("card", || {
        node_checks::decision_count_by_status(&h.store, "open").unwrap() == 1
    })
    .await;
    h.node.restart();
    h.restart_hub().await;
    assert_eq!(node_checks::decision_status(&h.store).unwrap(), "expired");
}

/// Issue: a turn the Node refuses because it had let the session go was never accepted: it is not
/// a failed turn. The session opens again and the same turn goes as a new attempt.
#[tokio::test]
async fn a_turn_refused_on_a_released_session_goes_again_after_a_reopen() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    // the Node lets the session go and the Hub does not hear of it
    h.node.restart();
    assert_eq!(h.phase(), "ready");
    h.rt.prompt(S, "again", "user", &[]).unwrap();
    eventually_sync("second turn accepted", || h.count("start_turn") == 2).await;
    assert_eq!(h.count("open_session"), 2, "opened again");
    let refused: i64 = node_checks::command_count_start_turn_rejected(&h.store).unwrap();
    assert_eq!(refused, 1);
    let turns: i64 = node_checks::attempt_distinct_turn_id_count(&h.store).unwrap();
    assert_eq!(turns, 2, "the same turn, a new attempt");
    assert!(h.prompt_of(2).contains("again"));
    let users: i64 = node_checks::event_count_by_session_user_matching_text(&h.store, &S).unwrap();
    assert_eq!(users, 1, "the message shows once");
    assert_eq!(h.ends().len(), 1, "no turn end for the refusal");
    let exec = h.attempts()[2].clone();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("end", || h.ends().len() == 2).await;
    let dispatched: String = node_checks::latest_dispatch_state_node(&h.store).unwrap();
    assert_eq!(dispatched, "completed");
}

/// Issue: a turn refused for good ends, and the business side hears its end.
#[tokio::test]
async fn a_turn_refused_for_good_ends_and_the_item_hears_it() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    h.node
        .refuse_next("start_turn", Error::new(Code::Unsupported, "no"));
    h.rt.prompt(S, "again", "user", &[]).unwrap();
    eventually_sync("end", || h.ends().len() == 2).await;
    assert_eq!(h.ends()[1].1, "error");
    assert_eq!(h.phase(), "ready");
    assert!(!h.rt.is_busy(S));
}

/// Issue: a release the Node refuses leaves the session ready (not releasing for good), and what
/// waited meanwhile runs.
#[tokio::test]
async fn a_refused_release_leaves_the_session_ready_and_what_waited_runs() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    h.node
        .refuse_next("release_session", Error::new(Code::Invalid, "no"));
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    assert_eq!(h.rt.prompt(S, "more", "user", &[]).unwrap(), Planned::Busy);
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.count("open_session"), 1, "never let go");
    assert_eq!(h.last_state("release_session"), "rejected");
}

/// Issue: an open the Node refuses leaves the session released (not opening for good); the
/// message stays queued, and more input cannot replace an explicit human retry.
#[tokio::test]
async fn a_refused_reopen_leaves_the_session_released_until_a_human_retries() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    eventually_sync("released", || h.phase() == "released").await;
    h.node
        .refuse_next("open_session", Error::new(Code::Invalid, "no workspace"));
    h.rt.prompt(S, "more", "user", &[]).unwrap();
    eventually_sync("refused", || h.last_state("open_session") == "rejected").await;
    assert_eq!(h.phase(), "released");
    assert!(!h.rt.is_busy(S));
    assert_eq!(h.systems("没能打开"), 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.count("open_session"), 1, "not retried by itself");
    assert_eq!(h.rt.prompt(S, "again", "user", &[]).unwrap(), Planned::Held);
    h.rt.retry_open(S, &build::choice()).unwrap();
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert!(h.prompt_of(1).contains("more") && h.prompt_of(1).contains("again"));
}

/// A refused abandon remains the receipt of repeated stops against the same attempt.
#[tokio::test]
async fn a_second_stop_preserves_a_refused_abandon() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("running", || {
        node_checks::attempt_count_by_state(&h.store, "running").unwrap() == 1
    })
    .await;
    let (_, op) = h
        .node
        .log()
        .into_iter()
        .find(|(m, _)| *m == "start_turn")
        .unwrap();
    let exec = h.attempts()[0].clone();
    h.node.lose_track(&exec).unwrap();
    h.node
        .emit(
            Subject::Operation {
                operation: op.clone(),
            },
            EventBody::OperationChanged {
                receipt: h.node.receipt(&op).unwrap(),
            },
        )
        .await
        .unwrap();
    eventually_sync("unknown", || {
        node_checks::attempt_state(&h.store).unwrap() == "unknown"
    })
    .await;
    let a: String = node_checks::attempt_attempt_id(&h.store).unwrap();
    h.node
        .refuse_next("abandon", Error::new(Code::Conflict, "not now"));
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("refused", || {
        h.state_of(&format!("abandon:{a}:r0")) == "rejected"
    })
    .await;
    assert_eq!(h.systems("放弃这次执行没有成功"), 1, "shown");
    assert!(h.rt.is_busy(S));

    assert!(h.rt.cancel(S).unwrap());
    assert_eq!(h.planned("abandon"), 1);
    assert!(h.ends().is_empty());
    assert!(h.rt.is_uncertain(S));
}

/// Issue: Steve's lead on a released, idle session with nothing queued is queued and opens it.
#[tokio::test]
async fn a_lead_on_a_released_idle_session_opens_it() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    eventually_sync("released", || h.phase() == "released").await;
    assert_eq!(
        h.rt.flush(S, Some(("go on", "steve"))).unwrap(),
        Planned::Busy
    );
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.count("open_session"), 2);
    assert!(h.prompt_of(1).contains("go on"));
}

/// Issue: a `Released` view from before the last open, delivered late, does not let the session
/// open now go.
#[tokio::test]
async fn a_late_release_view_does_not_let_a_reopened_session_go() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    // the stream is late from here on; answers still come
    *h.seen.stash.lock().unwrap() = Some(vec![]);
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    eventually_sync("released", || h.phase() == "released").await;
    // a message reopens it, then is withdrawn before its turn: the session ends up idle and ready
    h.rt.prompt(S, "x", "user", &[]).unwrap();
    steve_store::testkit::hub::node_fixtures::clear_queued(&h.store).unwrap();
    eventually_sync("ready", || h.phase() == "ready").await;
    let late = h.seen.stash.lock().unwrap().take().unwrap();
    assert!(!late.is_empty());
    for b in late {
        h.seen.to.commit(b).await.unwrap();
    }
    assert_eq!(h.phase(), "ready", "the old view says nothing of this open");
    assert_eq!(h.count("open_session"), 2);
}

/// A business-ended session's release asked during its turn is done once the turn is over.
#[tokio::test]
async fn an_ended_session_is_let_go_when_its_turn_is_over() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    steve_store::testkit::hub::node_fixtures::set_sessions_status_ended(&h.store).unwrap();
    assert!(
        matches!(h.rt.release(S).unwrap(), Release::Pending(_)),
        "ended: queued for when the turn is over"
    );
    let exec = h.attempts()[0].clone();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("released", || h.phase() == "released").await;
    assert_eq!(h.count("release_session"), 1);
}

const S2: &str = "s2";

/// A binding of `session` to the item's one workspace (a successor shares its predecessor's).
fn on_the_item(session: &str) -> Binding {
    Binding {
        session: session.into(),
        resource: "item:i1".into(),
        prepare: PrepareKind::Scratch,
        choice: build::choice(),
        policy: build::policy(),
    }
}

impl H {
    /// The business side ends `S` for a successor `S2` (a rollover): `S`'s release, then `S2`
    /// bound after it, with a message waiting.
    fn hand_off(&self) -> String {
        steve_store::testkit::hub::node_fixtures::set_sessions_status_ended_and_sessions(
            &self.store,
            &S,
            &S2,
        )
        .unwrap();
        let Release::Pending(op) = self.rt.release(S).unwrap() else {
            panic!("an ended session's release is on its way");
        };
        self.rt.bind_after(&on_the_item(S2), Some(&op)).unwrap();
        self.rt.prompt(S2, "continue", "user", &[]).unwrap();
        op
    }

    fn phase_of(&self, s: &str) -> String {
        node_checks::binding_phase_by_session(&self.store, &s).unwrap()
    }
}

/// B4 / D2: a handoff while the old turn runs waits for it. The successor's harness is not opened
/// (its prepare not even leased) until the old turn is over and its release is done: never two
/// harnesses in one worktree.
#[tokio::test]
async fn a_handoff_mid_turn_opens_the_successor_only_after_the_old_harness_is_let_go() {
    let h = hub();
    h.rt.bind(&on_the_item(S)).unwrap();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    let op = h.hand_off();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        h.methods(),
        ["prepare_workspace", "open_session", "start_turn"],
        "the successor waits for the old turn"
    );
    assert_eq!(h.phase_of(S2), "opening");
    assert!(h.rt.is_busy(S2));

    let exec = h.attempts()[0].clone();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("the successor's turn", || h.count("start_turn") == 2).await;
    assert_eq!(
        h.methods(),
        [
            "prepare_workspace",
            "open_session",
            "start_turn",
            "release_session",
            "prepare_workspace",
            "open_session",
            "start_turn"
        ]
    );
    assert_eq!(
        h.state_of(&op),
        "finished",
        "the very release it waited for"
    );
    assert_eq!(h.count("release_session"), 1);
    assert_eq!(h.phase_of(S), "released");
    assert_eq!(h.node.most_open_in_a_workspace(), 1, "never two at once");
    assert_eq!(h.prompt_of(1), "continue");
}

/// A release the Node refuses on a handoff: the old harness is still open in the worktree, so the
/// successor is not let open beside it, nor left waiting for good on the refused release. The
/// release is asked again and the successor, told why it waits, opens once that one is done.
#[tokio::test]
async fn a_refused_release_keeps_the_successor_waiting() {
    let h = hub();
    h.rt.bind(&on_the_item(S)).unwrap();
    h.one_turn("hello").await;
    h.node
        .refuse_next("release_session", Error::new(Code::Invalid, "no"));
    let op = h.hand_off();
    eventually_sync("refused", || h.state_of(&op) == "rejected").await;
    assert_eq!(
        h.count("prepare_workspace"),
        1,
        "not beside the old harness"
    );
    assert_eq!(h.phase_of(S2), "opening");
    assert_eq!(h.count("start_turn"), 1);
    assert_eq!(h.phase_of(S2), "opening");
    assert_eq!(
        node_checks::release_command_count_for_session(&h.store, &S).unwrap(),
        1
    );
}

/// A stop the Node accepted but has not carried out yet (a reassign, or end_and_release on a
/// handoff: stop, then the release): the old turn still runs, so there is no release, and the
/// successor does not start.
#[tokio::test]
async fn a_stop_accepted_but_not_done_holds_the_release_and_the_successor() {
    let h = hub();
    h.rt.bind(&on_the_item(S)).unwrap();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    assert!(h.rt.cancel(S).unwrap());
    let op = h.hand_off();
    eventually_sync("cancel accepted", || h.count("cancel") == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.count("release_session"), 0);
    assert_eq!(h.count("prepare_workspace"), 1, "no successor start");
    assert_eq!(h.state_of(&op), "pending");

    let exec = h.attempts()[0].clone();
    let mut stopped = build::done();
    stopped.outcome = Outcome::Cancelled;
    stopped.stop_reason = "cancelled".into();
    h.node.finish(&exec, stopped).await.unwrap();
    eventually_sync("the successor's turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.state_of(&op), "finished");
    assert_eq!(h.node.most_open_in_a_workspace(), 1);
}

/// The oracle the test above relies on: without the dependency the two harnesses do share the
/// worktree for a while.
#[tokio::test]
async fn without_the_dependency_a_successor_opens_beside_the_old_harness() {
    let h = hub();
    h.rt.bind(&on_the_item(S)).unwrap();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    steve_store::testkit::hub::node_fixtures::seed_starting_session(&h.store, &S2).unwrap();
    h.rt.bind(&on_the_item(S2)).unwrap();
    eventually_sync("opened", || h.phase_of(S2) == "ready").await;
    assert_eq!(h.node.most_open_in_a_workspace(), 2);
}

/// A handoff before the old open is sent rejects that open without starting its harness.
/// Its release settles without going out and the successor can open.
#[tokio::test]
async fn a_handoff_before_the_old_open_is_sent_never_opens_the_ended_session() {
    let h = hub();
    h.rt.bind(&on_the_item(S)).unwrap();
    // one thread: nothing went out yet
    let op = h.hand_off();
    eventually_sync("the successor's turn", || h.count("start_turn") == 1).await;
    assert_eq!(h.state_of(&op), "finished");
    assert_eq!(h.count("release_session"), 0, "nothing was open to let go");
    assert_eq!(h.phase_of(S), "released");
    assert_eq!(h.node.most_open_in_a_workspace(), 1);
}

/// A successor's prepare that waited behind its predecessor longer than a command's window is
/// issued again when it finally goes (the Node would refuse it as past accept_before).
#[tokio::test]
async fn a_command_that_waited_past_its_window_goes_issued_again() {
    let h = hub();
    h.rt.bind(&on_the_item(S)).unwrap();
    let exec = h.running("hello").await;
    let release = h.hand_off();
    let prepare = format!("prepare:{S2}:r0");
    let past = steve_store::now() - 1;
    steve_store::testkit::hub::node_planning::expire_command_window(&h.store, &prepare, past)
        .unwrap();
    let accept_before =
        || node_checks::command_accept_before_by_operation(&h.store, &prepare).unwrap();
    assert_eq!(accept_before(), past);
    h.node.set_now(past + 1);
    h.node.finish(&exec, build::done()).await.unwrap();
    let successor = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "the successor's turn (release: {}, prepare: {}, phase: {}, commands: {:?})",
            h.state_of(&release),
            h.state_of(&prepare),
            h.phase_of(S2),
            h.methods()
        )
    });
    eventually_sync(successor, || h.count("start_turn") == 2).await;
    assert!(accept_before() > past);
}

/// B4: a release receipt that is not the session's last release's (an earlier one, come late)
/// does not move the session: it stays releasing until its own release is known.
#[tokio::test]
async fn a_stale_release_receipt_does_not_move_a_reopened_session() {
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    let Release::Pending(first) = h.rt.release(S).unwrap() else {
        panic!("idle: let go");
    };
    eventually_sync("released", || h.phase() == "released").await;
    h.one_turn("again").await;
    // the second release: the Node cannot tell what became of it
    h.node.script_once("release_session", Scripted::Unknown);
    let Release::Pending(second) = h.rt.release(S).unwrap() else {
        panic!("idle: let go");
    };
    assert_ne!(first, second);
    eventually_sync("unknown", || h.state_of(&second) == "unknown").await;
    // as if the first one's final receipt had never come in, and comes now
    steve_store::testkit::hub::node_fixtures::set_node_commands_state_accepted(&h.store, &first)
        .unwrap();
    let op: OperationId = first.clone().try_into().unwrap();
    h.node
        .emit(
            Subject::Operation {
                operation: op.clone(),
            },
            EventBody::OperationChanged {
                receipt: h.node.receipt(&op).unwrap(),
            },
        )
        .await
        .unwrap();
    eventually_sync("applied", || h.state_of(&first) == "finished").await;
    assert_eq!(
        h.phase(),
        "releasing",
        "the second release is not known yet"
    );
    assert!(h.rt.is_busy(S));
}

/// D5 acceptance "回滚": with the Node not enabled, a Node-bound session's messages are queued
/// (never handed to another backend); once the Node is back they go after reconciliation.
#[tokio::test]
async fn a_parked_session_queues_and_goes_once_the_node_is_back() {
    let mut h = hub();
    h.bind();
    h.one_turn("hello").await;
    let store = h.store.clone();
    assert!(steve_hub::wire::node_runtime::bound(&store, S));
    assert!(!steve_hub::wire::node_runtime::bound(&store, "other"));
    let now = steve_store::now();
    steve_hub::wire::node_runtime::park(&store, S, "while off", "user", &[], now).unwrap();
    steve_hub::wire::node_runtime::park(&store, S, "and more", "user", &[], now).unwrap();
    assert_eq!(
        steve_store::testkit::hub::node_process::event_count_by_session_system(store.path(), S)
            .unwrap(),
        1,
        "told once"
    );
    let queued: i64 = node_checks::queued_count(&h.store).unwrap();
    assert_eq!(queued, 2);
    assert_eq!(h.count("start_turn"), 1);
    h.node.restart();
    h.restart_hub().await;
    eventually_sync("parked messages go", || h.count("start_turn") == 2).await;
    assert!(h.prompt_of(1).contains("while off") && h.prompt_of(1).contains("and more"));
}

/// 断线或重启后不重跑: a Hub that restarts and gets the same permission request again makes no
/// second card and nothing answers the Node on its own.
#[tokio::test]
async fn a_replayed_permission_after_a_restart_is_neither_a_new_card_nor_answered() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    h.node
        .ask_permission(perm("p1", exec.clone(), "kill 4242"))
        .await
        .unwrap();
    eventually_sync("card", || h.cards().len() == 1).await;
    let replay = h.seen.seen.lock().unwrap().clone();

    // a second Hub process on the same ledger
    let ends = Arc::new(Ends::default());
    let second = NodeRuntime::new(h.store.clone(), h.node.clone(), ends.clone());
    second.start();
    eventually_sync("reconciled", || second.is_reconciled()).await;
    Sink(Arc::downgrade(&second))
        .commit(EventBatch { events: replay })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        node_checks::decision_count_by_subject_type(&h.store, "tool_call").unwrap(),
        1
    );
    assert_eq!(
        node_checks::decision_status_by_subject_type(&h.store, "tool_call").unwrap(),
        "open"
    );
    assert!(!h.methods().contains(&"resolve_permission"));
}

// ── D5: permission card expiry, and no late answer or cancel on a newer attempt ──

impl H {
    fn perm_state(&self, decision: &str) -> String {
        node_checks::permission_state_by_decision(&self.store, &decision).unwrap()
    }

    fn status(&self, decision: &str) -> String {
        node_checks::decision_status_by_id(&self.store, &decision).unwrap()
    }

    fn commands(&self, method: &str) -> i64 {
        node_checks::command_count_by_method(&self.store, &method).unwrap()
    }

    fn cmd_state(&self, op: &str) -> String {
        node_checks::command_state_by_operation(&self.store, &op).unwrap()
    }

    fn cards(&self) -> Vec<String> {
        fixtures::permission_card_ids(&self.store).unwrap()
    }

    /// A turn whose start is committed on the Hub.
    async fn running(&self, text: &str) -> ExecutionRef {
        let n = self.attempts().len();
        self.rt.prompt(S, text, "user", &[]).unwrap();
        eventually_sync("attempt", || self.attempts().len() == n + 1).await;
        let exec = self.attempts().pop().unwrap();
        self.wait_for_start(&exec).await;
        exec
    }

    async fn wait_for_start(&self, exec: &ExecutionRef) {
        // Observe the durable start and receipt before emitting an end or a stop.
        eventually_sync("committed attempt start and receipt", || {
            node_checks::attempt_start_committed(&self.store, exec.attempt().as_str()).unwrap()
        })
        .await;
    }

    /// The Hub stops and another one starts on the same store and Node after `pause`.
    async fn restart(&mut self, pause: Duration) {
        let gone = Arc::downgrade(&self.rt);
        let next = NodeRuntime::new(self.store.clone(), self.node.clone(), self.ends.clone());
        drop(std::mem::replace(&mut self.rt, next));
        eventually_sync("old Hub gone", || gone.upgrade().is_none()).await;
        tokio::time::sleep(pause).await;
        self.node.connect(Arc::new(Sink(Arc::downgrade(&self.rt))));
        self.rt.start();
    }
}

#[tokio::test]
async fn a_card_expires_at_its_expires_at() {
    let h = hub();
    h.bind();
    let exec = h.running("hello").await;
    let request = perm_ttl("p1", exec.clone(), "rm x", 60_000);
    let deadline = request.expires_at.0;
    h.node.ask_permission(request).await.unwrap();
    eventually_sync("card", || h.cards().len() == 1).await;
    let d = h.cards()[0].clone();
    assert_eq!(h.status(&d), "open");
    // only the Hub's clock: the Node says nothing
    NodeRuntime::expire_permissions(&h.store, deadline - 1).unwrap();
    assert_eq!(h.status(&d), "open");
    NodeRuntime::expire_permissions(&h.store, deadline).unwrap();
    assert_eq!(h.status(&d), "expired");
    assert_eq!(h.perm_state(&d), "expired");
    let op = format!("answer:{d}:r0");
    eventually_sync("reject sent", || h.cmd_state(&op) == "finished").await;
    assert_eq!(h.commands("resolve_permission"), 1);
    let decided: String = node_checks::command_decision_by_operation(&h.store, &op).unwrap();
    assert_eq!(decided, "reject");
    assert_eq!(h.count("resolve_permission"), 1, "the Node took the reject");
    eventually_sync("Node's resolution applied", || h.node.unacked() == 0).await;
    assert_eq!(
        h.status(&d),
        "expired",
        "the Node's confirmation leaves the card"
    );
    assert_eq!(h.perm_state(&d), "expired");
    assert!(
        !h.rt
            .answer_permission(steve_core::PermissionAnswer::resolve(
                &d,
                1,
                "owner",
                "allow_once",
                ""
            ))
            .unwrap()
    );
    assert_eq!(h.commands("resolve_permission"), 1);
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || h.ends().len() == 1).await;
    assert_eq!(h.ends()[0].1, "end_turn");
}

#[tokio::test]
async fn a_request_already_past_expires_at_is_closed_at_once() {
    let h = hub();
    h.bind();
    let exec = h.running("hello").await;
    h.node
        .ask_permission(perm_ttl("p1", exec.clone(), "rm x", -1))
        .await
        .unwrap();
    eventually_sync("card", || h.cards().len() == 1).await;
    let d = h.cards()[0].clone();
    eventually_sync("expired", || h.status(&d) == "expired").await;
    assert_eq!(
        h.commands("resolve_permission"),
        1,
        "the Node is told to reject"
    );
    assert_eq!(h.perm_state(&d), "expired");
}

#[tokio::test]
async fn a_refused_answer_is_not_an_answer() {
    let h = hub();
    h.bind();
    let exec = h.running("hello").await;
    h.node
        .ask_permission(perm_ttl("p1", exec.clone(), "rm x", 60_000))
        .await
        .unwrap();
    eventually_sync("card", || h.cards().len() == 1).await;
    let d = h.cards()[0].clone();
    // the Node's clock is past the request's expiry
    h.node.set_now(steve_store::now() + 120_000);
    assert!(
        h.rt.answer_permission(steve_core::PermissionAnswer::resolve(
            &d,
            1,
            "owner",
            "allow_once",
            ""
        ))
        .unwrap()
    );
    assert_eq!(h.perm_state(&d), "answering");
    eventually_sync("refused", || {
        h.cmd_state(&format!("answer:{d}:r0")) == "rejected"
    })
    .await;
    assert_eq!(h.perm_state(&d), "refused");
    assert_eq!(
        h.status(&d),
        "resolved",
        "the recorded choice survives the Node refusing to apply it"
    );
}

#[tokio::test]
async fn an_overdue_card_expires_after_a_restart() {
    let mut h = hub();
    h.bind();
    let exec = h.running("hello").await;
    h.node
        .ask_permission(perm_ttl("p1", exec.clone(), "rm x", 400))
        .await
        .unwrap();
    eventually_sync("card", || h.cards().len() == 1).await;
    let d = h.cards()[0].clone();
    h.restart(Duration::from_millis(600)).await;
    NodeRuntime::expire_permissions(&h.store, steve_store::now()).unwrap();
    assert_eq!(h.status(&d), "expired");
    assert_eq!(h.commands("resolve_permission"), 1);
}

#[tokio::test]
async fn a_card_closes_when_its_attempt_ends_without_the_nodes_expiry() {
    let h = hub();
    h.bind();
    let exec = h.running("hello").await;
    h.node
        .ask_permission(perm("p1", exec.clone(), "rm x"))
        .await
        .unwrap();
    eventually_sync("card", || h.cards().len() == 1).await;
    let d = h.cards()[0].clone();
    // a Node that ends the attempt and says nothing of its waits
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            EventBody::AttemptEnded {
                completion: build::done(),
            },
        )
        .await
        .unwrap();
    eventually_sync("closed", || h.status(&d) == "expired").await;
    assert_eq!(h.perm_state(&d), "expired");
    assert_eq!(h.commands("resolve_permission"), 0);
    assert!(
        !h.rt
            .answer_permission(steve_core::PermissionAnswer::resolve(
                &d,
                1,
                "owner",
                "allow_once",
                ""
            ))
            .unwrap()
    );
}

#[tokio::test]
async fn a_late_answer_never_reaches_a_newer_attempt() {
    let h = hub();
    h.bind();
    h.node.refuse(
        "resolve_permission",
        Some(Error::later(Code::Unavailable, "scripted refusal")),
    );
    let a = h.running("one").await;
    h.node
        .ask_permission(perm("p1", a.clone(), "rm x"))
        .await
        .unwrap();
    eventually_sync("card A", || h.cards().len() == 1).await;
    let da = h.cards()[0].clone();
    assert!(
        h.rt.answer_permission(steve_core::PermissionAnswer::resolve(
            &da,
            1,
            "owner",
            "allow_once",
            ""
        ))
        .unwrap()
    );
    assert_eq!(h.perm_state(&da), "answering");
    h.node.finish(&a, build::done()).await.unwrap();
    eventually_sync("turn A end", || h.ends().len() == 1).await;
    eventually_sync("the old request closed", || h.perm_state(&da) == "expired").await;
    assert_eq!(h.status(&da), "resolved");

    // attempt B asks the very same thing under the very same id
    let b = h.running("two").await;
    h.node
        .ask_permission(perm("p1", b.clone(), "rm x"))
        .await
        .unwrap();
    eventually_sync("card B", || h.cards().len() == 2).await;
    let db = h.cards()[1].clone();
    assert_ne!(da, db);
    assert_eq!(h.status(&db), "open");

    // the old answer gets through now: the Node refuses it, nothing of B moves
    h.node.refuse("resolve_permission", None);
    eventually_sync("old answer refused", || {
        h.cmd_state(&format!("answer:{da}:r0")) == "rejected"
    })
    .await;
    assert_eq!(h.perm_state(&da), "expired");
    assert_eq!(h.status(&db), "open");
    assert_eq!(h.perm_state(&db), "waiting");

    // B's own answer is its own command
    assert!(
        h.rt.answer_permission(steve_core::PermissionAnswer::resolve(
            &db,
            1,
            "owner",
            "allow_once",
            ""
        ))
        .unwrap()
    );
    eventually_sync("B applied", || h.perm_state(&db) == "applied").await;
    eventually_sync("B resolved", || h.status(&db) == "resolved").await;
    assert_eq!(h.commands("resolve_permission"), 2);
    let applied = h
        .seen
        .seen
        .lock()
        .unwrap()
        .iter()
        .find_map(|e| match &e.body {
            EventBody::PermissionResolved { resolution } => Some(resolution.execution.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(applied, b);
}

#[tokio::test]
async fn an_old_cancel_never_hits_a_newer_attempt() {
    let h = hub();
    h.bind();
    h.node.refuse(
        "cancel",
        Some(Error::later(Code::Unavailable, "scripted refusal")),
    );
    let a = h.running("one").await;
    assert!(h.rt.cancel(S).unwrap());
    let a_id = a.attempt().to_string();
    let a_op: String = node_checks::attempt_operation_id_by_attempt(&h.store, &a_id).unwrap();
    let (target_attempt, target): (String, String) =
        steve_store::testkit::hub::node_fixtures::cancel_command_targets(&h.store).unwrap();
    assert_eq!((target_attempt, target), (a_id, a_op));
    // A ends normally before the cancel gets through
    h.node.finish(&a, build::done()).await.unwrap();
    eventually_sync("turn A end", || h.ends().len() == 1).await;

    let b = h.running("two").await;
    h.node.refuse("cancel", None);
    eventually_sync("cancel delivered", || h.count("cancel") == 1).await;
    let b_op: String =
        node_checks::attempt_operation_id_by_attempt(&h.store, b.attempt().as_str()).unwrap();
    assert!(
        !h.node
            .cancel_requested(&OperationId::try_from(b_op).unwrap())
    );
    let flagged: i64 =
        node_checks::attempt_cancel_requested_by_attempt(&h.store, b.attempt().as_str()).unwrap();
    assert_eq!(flagged, 0);
    h.node.finish(&b, build::done()).await.unwrap();
    eventually_sync("turn B end", || h.ends().len() == 2).await;
    assert_eq!(h.ends()[1].1, "end_turn");
    assert_eq!(h.attempts().len(), 2);
    assert!(!h.rt.cancel(S).unwrap());
}

// ── D5: set_mode / configure_session for Node sessions ──

impl H {
    fn desired(&self) -> Option<String> {
        node_checks::binding_desired_config_by_session(&self.store, &S).unwrap()
    }

    fn mode(&self, p: PermissionMode) -> Configured {
        self.rt
            .configure(
                S,
                &ConfigChange {
                    permissions: Some(p),
                    ..Default::default()
                },
            )
            .unwrap()
    }

    /// The permission mode the last attempt was started with.
    fn last_mode(&self) -> String {
        node_checks::latest_attempt_policy_permissions(&self.store).unwrap()
    }

    fn cfg_states(&self) -> Vec<String> {
        fixtures::configuration_states(&self.store).unwrap()
    }

    fn said(&self, text: &str) -> bool {
        node_checks::event_count_system_by_text(&self.store, &format!("%{}%", text)).unwrap() > 0
    }

    async fn ready(&self) {
        eventually_sync("ready", || self.phase() == "ready").await;
    }
}

#[tokio::test]
async fn an_idle_session_is_configured_through_the_node() {
    let h = hub();
    h.bind();
    h.ready().await;
    eventually_sync("revision kept", || {
        node_checks::optional_binding_node_revision(&h.store)
            .unwrap()
            .is_some()
    })
    .await;
    let known: String = node_checks::binding_node_revision(&h.store).unwrap();
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    assert_eq!(h.phase(), "configuring");
    assert!(h.rt.is_busy(S));
    eventually_sync("applied", || h.cfg_states() == ["finished"]).await;
    h.ready().await;
    assert_eq!(h.desired(), None);
    let expected: String = node_checks::command_expected_configure_session(&h.store).unwrap();
    assert_eq!(expected, known);
    assert!(h.said("已切换"));
    // the next turn carries the new mode and the Node takes it
    h.one_turn("hello").await;
    assert_eq!(h.last_mode(), "full_access");
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Unchanged);
}

#[tokio::test]
async fn a_change_during_a_turn_waits_for_its_end_and_goes_before_the_next() {
    let h = hub();
    h.bind();
    let a = h.running("one").await;
    eventually_sync("active", || h.phase() == "active").await;
    assert_eq!(h.rt.prompt(S, "two", "user", &[]).unwrap(), Planned::Busy);
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Pending);
    assert!(h.said("将在当前回合结束后生效"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        h.count("configure_session"),
        0,
        "never under a running attempt"
    );
    h.node.finish(&a, build::done()).await.unwrap();
    eventually_sync("second start", || h.count("start_turn") == 2).await;
    let order: Vec<_> = h
        .methods()
        .into_iter()
        .filter(|m| matches!(*m, "start_turn" | "configure_session"))
        .collect();
    assert_eq!(order, ["start_turn", "configure_session", "start_turn"]);
    assert_eq!(h.last_mode(), "full_access");
    assert_eq!(h.desired(), None);
}

#[tokio::test]
async fn model_and_effort_changes_go_through_configure() {
    let h = hub();
    h.bind();
    h.ready().await;
    let c =
        h.rt.configure(
            S,
            &ConfigChange {
                model: Some(Some("m2".into())),
                effort: Some(Some(steve_types::ReasoningEffort::High)),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(c, Configured::Sent);
    eventually_sync("applied", || h.cfg_states() == ["finished"]).await;
    h.ready().await;
    eventually_sync("model recorded", || {
        node_checks::session_model_by_id(&h.store, &S)
            .unwrap()
            .as_deref()
            == Some("m2")
    })
    .await;
    let effort: String = node_checks::session_reasoning_effort_by_id(&h.store, &S).unwrap();
    assert_eq!(effort, "high");
    h.one_turn("hello").await;
    let model: String = node_checks::attempt_choice_model(&h.store).unwrap();
    assert_eq!(model, "m2");
    assert_eq!(h.last_mode(), "ask", "the mode stays");
}

#[tokio::test]
async fn a_lost_answer_sends_the_very_same_configure_again() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.node.script_once("configure_session", Scripted::DropReply);
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("applied", || h.cfg_states() == ["finished"]).await;
    let leases: i64 =
        node_checks::command_lease_generation_by_method(&h.store, "configure_session").unwrap();
    assert!(leases >= 2, "sent again: {leases}");
    assert_eq!(h.count("configure_session"), 1, "applied once");
    h.ready().await;
    h.one_turn("hello").await;
    assert_eq!(h.last_mode(), "full_access");
}

#[tokio::test]
async fn an_unknown_configure_holds_the_session_and_is_never_resent() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.node.script_once("configure_session", Scripted::Unknown);
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("unknown", || h.cfg_states() == ["unknown"]).await;
    assert_eq!(h.phase(), "configuring");
    assert!(h.rt.is_busy(S));
    assert!(h.rt.running_turns() >= 1, "a drain waits for it");
    assert_eq!(h.rt.prompt(S, "hello", "user", &[]).unwrap(), Planned::Busy);
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert_eq!(h.count("configure_session"), 1);
    assert_eq!(h.cfg_states(), ["unknown"]);
    assert_eq!(h.count("start_turn"), 0);
    assert!(h.said("结果未知"));
}

#[tokio::test]
async fn a_stale_revision_is_refreshed_with_a_new_operation() {
    let h = hub();
    h.bind();
    h.ready().await;
    // the Hub's last view of the session is behind the Node's
    steve_store::testkit::hub::node_fixtures::set_runtime_sessions_node_revision_r0(&h.store)
        .unwrap();
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("refreshed", || h.cfg_states() == ["rejected", "finished"]).await;
    h.ready().await;
    assert_eq!(h.desired(), None);
    assert_eq!(h.count("configure_session"), 1);
}

#[tokio::test]
async fn refreshes_are_bounded() {
    let h = hub();
    h.bind();
    h.ready().await;
    for _ in 0..3 {
        h.node.script_once(
            "configure_session",
            Scripted::Refuse(Error::new(Code::Conflict, "the session changed since")),
        );
    }
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("given up", || h.said("未能切换")).await;
    assert_eq!(h.cfg_states(), ["rejected", "rejected", "rejected"]);
    h.ready().await;
    assert_eq!(h.desired(), None, "a widening falls back");
    h.one_turn("hello").await;
    assert_eq!(h.last_mode(), "ask");
}

#[tokio::test]
async fn a_refused_widening_falls_back_and_a_refused_narrowing_releases() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.node.script_once(
        "configure_session",
        Scripted::Refuse(Error::new(Code::Unsupported, "no")),
    );
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("refused", || h.cfg_states() == ["rejected"]).await;
    h.ready().await;
    assert_eq!(h.desired(), None);
    assert!(h.said("未能切换"));
    h.one_turn("one").await;
    assert_eq!(h.last_mode(), "ask");

    // now wide, then a narrowing the Node refuses: the session is let go and opens narrow
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("wide", || h.cfg_states() == ["rejected", "finished"]).await;
    h.ready().await;
    h.node.script_once(
        "configure_session",
        Scripted::Refuse(Error::new(Code::Unsupported, "no")),
    );
    assert_eq!(h.mode(PermissionMode::Ask), Configured::Sent);
    eventually_sync("released", || h.phase() == "released").await;
    assert!(h.desired().is_some(), "the narrowing holds");
    assert_eq!(h.count("release_session"), 1);
    let exec = h.running("two").await;
    let opened: String =
        node_checks::latest_command_policy_permissions_open_session(&h.store).unwrap();
    assert_eq!(opened, "ask");
    assert_eq!(h.last_mode(), "ask", "never a turn wider than asked");
    assert_eq!(h.desired(), None);
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || h.ends().len() == 2).await;
}

#[tokio::test]
async fn a_released_session_takes_the_change_when_it_opens_again() {
    let h = hub();
    h.bind();
    h.ready().await;
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    eventually_sync("released", || h.phase() == "released").await;
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::OnReopen);
    h.one_turn("hello").await;
    assert_eq!(h.count("configure_session"), 0);
    let opened: String =
        node_checks::latest_command_policy_permissions_open_session(&h.store).unwrap();
    assert_eq!(opened, "full_access");
    assert_eq!(h.last_mode(), "full_access");
    assert_eq!(h.desired(), None);
}

#[tokio::test]
async fn a_pending_change_skips_the_automatic_retry() {
    let h = hub();
    h.bind();
    let a = h.running("hello").await;
    assert_eq!(h.mode(PermissionMode::Plan), Configured::Pending);
    let mut c = build::done();
    c.outcome = Outcome::Failed;
    c.stop_reason = "error".into();
    c.transient = true;
    c.error = Some(Error::later(Code::Unavailable, "temporary service failure"));
    h.node.finish(&a, c).await.unwrap();
    eventually_sync("turn end", || h.ends().len() == 1).await;
    eventually_sync("configure", || h.count("configure_session") == 1).await;
    assert_eq!(h.attempts().len(), 1, "no second attempt with the old mode");
    eventually_sync("applied", || h.cfg_states() == ["finished"]).await;
    h.ready().await;
    assert_eq!(h.desired(), None);
}

#[tokio::test]
async fn no_configure_goes_out_under_hold() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.rt.hold(true);
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Pending);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.commands("configure_session"), 0);
    h.rt.hold(false);
    h.one_turn("hello").await;
    let order: Vec<_> = h
        .methods()
        .into_iter()
        .filter(|m| matches!(*m, "start_turn" | "configure_session"))
        .collect();
    assert_eq!(order, ["configure_session", "start_turn"]);
    assert_eq!(h.last_mode(), "full_access");
}

/// What the item page shows: a change made while a turn runs reads as waiting for the turn's end,
/// with the harness still in the mode it started with, never as in force; once the Node confirmed
/// the configure, it is applied.
#[tokio::test]
async fn a_change_reads_as_applied_only_once_the_node_confirmed_it() {
    let h = hub();
    h.bind();
    let a = h.running("one").await;
    eventually_sync("active", || h.phase() == "active").await;
    let st = || h.rt.mode_state(S).unwrap().expect("a session of this Node");
    assert_eq!(st().applied.as_deref(), Some("ask"));
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Pending);
    let s = st();
    assert_eq!(s.applied.as_deref(), Some("ask"), "not in force yet");
    assert_eq!(s.desired.as_deref(), Some("full_access"));
    assert!(s.busy && !s.sending && s.refused.is_none());
    h.node.finish(&a, build::done()).await.unwrap();
    eventually_sync("applied", || h.cfg_states() == ["finished"]).await;
    h.ready().await;
    let s = st();
    assert_eq!(s.applied.as_deref(), Some("full_access"));
    assert_eq!(s.desired, None);
    assert!(!s.busy);
    assert!(h.rt.mode_state("nope").unwrap().is_none());
}

/// A configure the Node (its owner's ceiling, the harness) refused reads as refused with what it
/// said, the mode in force unchanged; one that later goes through clears it.
#[tokio::test]
async fn a_refused_change_reads_as_refused_with_the_nodes_reason() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.node.script_once(
        "configure_session",
        Scripted::Refuse(Error::new(
            Code::Forbidden,
            "this node's owner allows at most permission mode auto here (asked: full_access)",
        )),
    );
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("refused", || h.cfg_states() == ["rejected"]).await;
    h.ready().await;
    let s = h.rt.mode_state(S).unwrap().unwrap();
    assert_eq!(s.applied.as_deref(), Some("ask"));
    assert_eq!(s.desired, None, "a widening falls back");
    assert_eq!(
        node_checks::mode_refusal_code(&h.store).unwrap().unwrap(),
        "forbidden"
    );
    assert!(
        s.refused
            .as_deref()
            .unwrap()
            .contains("at most permission mode auto")
    );
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("applied", || h.cfg_states() == ["rejected", "finished"]).await;
    h.ready().await;
    let s = h.rt.mode_state(S).unwrap().unwrap();
    assert_eq!(s.applied.as_deref(), Some("full_access"));
    assert_eq!(s.refused, None);
    assert_eq!(node_checks::mode_refusal_code(&h.store).unwrap(), None);
}

#[tokio::test]
async fn a_node_ceiling_refusing_full_access_does_not_retry_on_idle_boundaries() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.node.script_once(
        "configure_session",
        Scripted::Refuse(Error::new(
            Code::Forbidden,
            "this node's owner allows at most permission mode auto here (asked: full_access)",
        )),
    );
    // Request FullAccess: ceiling rejects it and session stays on ask.
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("full_access refused", || h.cfg_states() == ["rejected"]).await;
    h.ready().await;
    let s = h.rt.mode_state(S).unwrap().unwrap();
    assert_eq!(s.applied.as_deref(), Some("ask"));
    assert!(
        s.refused
            .as_deref()
            .is_some_and(|r| r.contains("at most permission mode auto"))
    );

    // Subsequent turn under the same policy does not keep re-sending the refused widening.
    *h.ends.3.lock().unwrap() = Some(steve_harness_spec::NativeApprovalFallback::AskOwner);
    let exec = h.running("follow-up under refused widening").await;
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn finished", || h.ends().len() == 1).await;
    assert_eq!(
        h.cfg_states(),
        ["rejected"],
        "refused widening must not retry automatically"
    );
}

/// Reconnect keeps a card the Node still waits for; it never answers it on its own.
#[tokio::test]
async fn a_card_the_node_still_waits_for_stays_open_after_a_restart() {
    let mut h = hub();
    h.bind();
    let exec = h.running("hello").await;
    h.node
        .ask_permission(perm("p1", exec.clone(), "cargo build"))
        .await
        .unwrap();
    eventually_sync("card", || h.cards().len() == 1).await;
    let d = h.cards()[0].clone();
    h.restart(Duration::ZERO).await;
    eventually_sync("reconciled", || h.rt.is_reconciled()).await;
    assert_eq!(h.cards(), std::slice::from_ref(&d), "no second card");
    assert_eq!(h.status(&d), "open");
    assert!(!h.methods().contains(&"resolve_permission"));
}

#[tokio::test]
async fn a_desired_change_survives_a_hub_restart() {
    let mut h = hub();
    h.bind();
    let a = h.running("hello").await;
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Pending);
    h.restart(Duration::ZERO).await;
    h.node.finish(&a, build::done()).await.unwrap();
    eventually_sync("configure", || h.count("configure_session") == 1).await;
    eventually_sync("applied", || h.cfg_states() == ["finished"]).await;
    h.ready().await;
    assert_eq!(h.desired(), None);
}

// ── queued messages of a Node session: hold, send-now, edit and delete ──

impl H {
    /// The text of every `start_turn` the Hub wrote, in order (sent or not).
    fn turn_texts(&self) -> Vec<String> {
        fixtures::planned_prompt_texts(&self.store).unwrap()
    }

    fn queued(&self) -> i64 {
        node_checks::queued_count_by_session(&self.store, &S).unwrap()
    }

    fn queued_id(&self, text: &str) -> String {
        node_checks::queued_id_by_session_by_text(&self.store, &S, &text).unwrap()
    }

    async fn transient_failure(&self, exec: &ExecutionRef) {
        let mut c = build::done();
        c.outcome = Outcome::Failed;
        c.stop_reason = "error".into();
        c.transient = true;
        c.error = Some(Error::later(Code::Unavailable, "temporary service failure"));
        let n = self.attempts().len();
        self.node.finish(exec, c).await.unwrap();
        eventually_sync("retry planned", || self.attempts().len() == n + 1).await;
    }
}

#[tokio::test]
async fn hold_keeps_the_queue_through_a_turn_end() {
    // D5 acceptance: hold 下队列不被排空
    let h = hub();
    h.bind();
    h.rt.prompt(S, "one", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    h.rt.hold(true);
    assert_eq!(h.rt.prompt(S, "two", "user", &[]).unwrap(), Planned::Held);
    let first = h.attempts()[0].clone();
    h.node.finish(&first, build::done()).await.unwrap();
    eventually_sync("ready", || h.phase() == "ready").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.count("start_turn"), 1, "nothing starts under the hold");
    assert_eq!(h.queued(), 1, "the queue is kept");
    let dispatched: i64 = node_checks::dispatch_count_by_text(&h.store, "two").unwrap();
    assert_eq!(dispatched, 0);
    assert_eq!(h.phase(), "ready");

    h.rt.hold(false);
    assert_eq!(h.rt.flush(S, None).unwrap(), Planned::Created);
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.turn_texts()[1], "two");
    assert_eq!(h.queued(), 0);
}

#[tokio::test]
async fn hold_keeps_the_queue_through_open_and_release_receipts() {
    let h = hub();
    // a bind's open receipt under the hold claims nothing
    h.rt.hold(true);
    h.bind();
    assert_eq!(h.rt.prompt(S, "one", "user", &[]).unwrap(), Planned::Held);
    eventually_sync("ready", || h.phase() == "ready").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.count("start_turn"), 0);
    assert_eq!(h.queued(), 1);
    h.rt.hold(false);
    assert_eq!(h.rt.flush(S, None).unwrap(), Planned::Created);
    eventually_sync("first turn", || h.count("start_turn") == 1).await;
    let exec = h.attempts()[0].clone();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("ready again", || {
        h.phase() == "ready" && !h.ends().is_empty()
    })
    .await;

    // a release receipt under the hold neither claims nor reopens
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    h.rt.hold(true);
    assert_eq!(h.rt.prompt(S, "two", "user", &[]).unwrap(), Planned::Held);
    eventually_sync("released", || h.phase() == "released").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        h.count("open_session"),
        1,
        "not opened again under the hold"
    );
    assert_eq!(h.count("start_turn"), 1);
    assert_eq!(h.queued(), 1);

    h.rt.hold(false);
    assert_eq!(
        h.rt.flush(S, None).unwrap(),
        Planned::Busy,
        "it opens first"
    );
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.count("open_session"), 2);
    assert_eq!(h.turn_texts()[1], "two");
}

#[tokio::test]
async fn persisted_maintenance_holds_node_turns() {
    let h = hub();
    // set before the restart: nobody calls hold, the store remembers
    h.store.maintenance_set(true).unwrap();
    h.bind();
    assert!(h.rt.is_holding());
    assert_eq!(h.rt.prompt(S, "one", "user", &[]).unwrap(), Planned::Held);
    eventually_sync("ready", || h.phase() == "ready").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.count("start_turn"), 0);
    assert_eq!(h.queued(), 1);
    h.store.maintenance_set(false).unwrap();
    assert!(!h.rt.is_holding());
    assert_eq!(h.rt.flush(S, None).unwrap(), Planned::Created);
    eventually_sync("turn", || h.count("start_turn") == 1).await;
}

#[tokio::test]
async fn a_claimed_message_cannot_be_edited_removed_or_moved() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "one", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    h.rt.prompt(S, "two", "user", &[]).unwrap();
    let id = h.queued_id("two");
    let first = h.attempts()[0].clone();
    h.node.finish(&first, build::done()).await.unwrap();
    eventually_sync("second turn", || h.count("start_turn") == 2).await;

    let queued = h.store.queued();
    assert!(queued.edit(S, &id, "changed").unwrap().is_none());
    assert!(queued.remove(S, &id).unwrap().is_none());
    assert!(queued.to_front(S, &id).unwrap().is_none());
    let dispatched: String = node_checks::latest_dispatch_text_node(&h.store).unwrap();
    assert_eq!(dispatched, "two");
    assert_eq!(h.turn_texts()[1], "two");

    // a retry sends the frozen prompt, not the queue
    let second = h.attempts()[1].clone();
    h.transient_failure(&second).await;
    assert_eq!(h.turn_texts(), ["one", "two", "two"]);
}

#[tokio::test]
async fn an_edit_before_the_claim_is_what_the_turn_sends() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "one", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    h.rt.prompt(S, "two", "user", &[]).unwrap();
    let id = h.queued_id("two");
    assert!(h.store.queued().edit(S, &id, "two'").unwrap().is_some());
    let first = h.attempts()[0].clone();
    h.node.finish(&first, build::done()).await.unwrap();
    eventually_sync("second turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.turn_texts(), ["one", "two'"]);
}

#[tokio::test]
async fn an_uncertain_turn_reports_uncertain_and_nothing_abandons_it_implicitly() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("active", || h.phase() == "active").await;
    assert!(!h.rt.is_uncertain(S));
    let exec = h.attempts()[0].clone();
    let (_, op) = h
        .node
        .log()
        .into_iter()
        .find(|(m, _)| *m == "start_turn")
        .unwrap();
    h.node.lose_track(&exec).unwrap();
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            EventBody::OperationChanged {
                receipt: Receipt {
                    operation: op,
                    state: Observed::Unknown {
                        reason: "node restarted".into(),
                    },
                },
            },
        )
        .await
        .unwrap();
    eventually_sync("uncertain", || h.rt.is_uncertain(S)).await;
    h.rt.prompt(S, "next", "user", &[]).unwrap();
    assert_ne!(h.rt.flush(S, None).unwrap(), Planned::Created);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let abandons: i64 = node_checks::command_count_stops(&h.store).unwrap();
    assert_eq!(abandons, 0, "only an explicit cancel gives it up");
    assert_eq!(h.count("start_turn"), 1, "never sent again");
    assert_eq!(h.queued(), 1);
}

#[tokio::test]
async fn cancel_in_retry_wait_never_sends_the_pending_attempt() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "one", "user", &[]).unwrap();
    eventually_sync("started", || h.count("start_turn") == 1).await;
    let first = h.attempts()[0].clone();
    h.transient_failure(&first).await;
    let retry: String =
        node_checks::latest_command_operation_id_by_method(&h.store, "start_turn").unwrap();
    assert_eq!(h.rt.prompt(S, "two", "user", &[]).unwrap(), Planned::Busy);

    assert!(h.rt.cancel(S).unwrap(), "the waiting retry is cancelled");
    let state: String = node_checks::command_state_by_operation(&h.store, &retry).unwrap();
    assert_eq!(state, "rejected", "settled here, never sent");
    let cancels: i64 = node_checks::command_count_stops(&h.store).unwrap();
    assert_eq!(cancels, 0);
    let dispatched: String = node_checks::dispatch_state_node_one(&h.store).unwrap();
    assert_eq!(dispatched, "cancelled");
    // what waited goes next, a new turn
    eventually_sync("next turn", || h.count("start_turn") == 2).await;
    assert_eq!(h.turn_texts(), ["one", "one", "two"]);
    assert!(
        !h.node.log().iter().any(|(_, o)| o.as_str() == retry),
        "the retry never reached the Node"
    );
    assert!(h.ends().is_empty(), "the item goes on with the next turn");
    // the cancelled retry never started: it has no statistics row
    let retry_rows: i64 = node_checks::turn_count_by_operation(&h.store, &retry).unwrap();
    assert_eq!(retry_rows, 0);
    let exec = h.attempts().last().unwrap().clone();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.ends().len(), 1);
}

#[tokio::test]
async fn cancel_in_retry_wait_with_nothing_queued_tells_the_item_once() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "one", "user", &[]).unwrap();
    eventually_sync("started", || h.count("start_turn") == 1).await;
    let first = h.attempts()[0].clone();
    h.transient_failure(&first).await;
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.ends(), [(S.to_string(), "cancelled".to_string(), None)]);
    assert_eq!(h.phase(), "ready");
    assert!(!h.rt.is_busy(S));
    assert!(!h.rt.cancel(S).unwrap(), "nothing left to cancel");
}

/// B2b review: a turn ended by a local cancel is told before a newer turn whose end the same
/// apply pass reaches. The worker is held mid-pass; meanwhile the waiting retry is cancelled here
/// (its end is left for the worker), a new turn runs and finishes. The item hears the cancelled
/// turn first, then the new one: never an older end after a newer one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_locally_settled_end_is_told_before_a_newer_turns_end() {
    use std::sync::atomic::Ordering::SeqCst;
    let h = hub();
    h.bind();
    h.rt.prompt(S, "one", "user", &[]).unwrap();
    eventually_sync("started", || h.count("start_turn") == 1).await;
    let first = h.attempts()[0].clone();
    h.ends.6.store(true, SeqCst);
    h.transient_failure(&first).await;
    eventually_sync("worker held", || h.ends.7.load(SeqCst)).await;
    let retry = h.attempts()[1].clone();

    assert!(h.rt.cancel(S).unwrap(), "the waiting retry is settled here");
    assert_eq!(
        h.rt.prompt(S, "two", "user", &[]).unwrap(),
        Planned::Created
    );
    eventually_sync("second sent", || h.count("start_turn") == 2).await;
    let second = h.attempts().last().unwrap().clone();
    assert!(
        !h.rt
            .same_turn(retry.attempt().as_str(), second.attempt().as_str())
            .unwrap()
    );
    h.node.finish(&second, build::done()).await.unwrap();
    h.ends.6.store(false, SeqCst);

    eventually_sync("both ends", || h.ends().len() == 2).await;
    assert_eq!(
        *h.ends.5.lock().unwrap(),
        [
            Some(retry.attempt().to_string()),
            Some(second.attempt().to_string())
        ],
        "in commit order"
    );
    assert_eq!(h.ends()[0].1, "cancelled");
    assert_eq!(h.ends()[1].1, "end_turn");
}

/// Issue: a start_turn the Node refused before accepting (no capacity), stopped while it waits to
/// go again, never ran: it is settled here and never goes out again (no cancel the Node would
/// refuse for a target it does not know).
#[tokio::test]
async fn a_start_turn_refused_before_acceptance_is_settled_by_stop() {
    let h = hub();
    // a Node out of room
    h.node.refuse(
        "start_turn",
        Some(Error::later(Code::Exhausted, "scripted refusal")),
    );
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("leased", || {
        node_checks::command_coalesce_max_lease_generation_0_start_turn(&h.store).unwrap() >= 1
    })
    .await;
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("cancelled", || !h.ends().is_empty()).await;
    assert_eq!(h.ends()[0].1, "cancelled");
    assert_eq!(
        node_checks::command_state_by_method(&h.store, "start_turn").unwrap(),
        "rejected"
    );
    let cancels: i64 = node_checks::command_count_by_method(&h.store, "cancel").unwrap();
    assert_eq!(cancels, 0, "nothing to cancel on the Node");
    h.node.refuse("start_turn", None);
    tokio::time::sleep(Duration::from_millis(1_300)).await;
    assert_eq!(h.count("start_turn"), 0, "never sent again");
    assert!(!h.rt.is_busy(S));
    assert!(
        h.stat_rows().is_empty(),
        "it never started: no statistics row"
    );
}

/// The absence of a Node receipt cannot release an uncertain turn or schedule a replacement.
#[tokio::test]
async fn an_unconfirmed_start_is_held_when_the_node_has_no_receipt() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.node.refuse(
        "start_turn",
        Some(Error::new(Code::OutcomeUnknown, "scripted refusal")),
    );
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("uncertain", || h.rt.is_uncertain(S)).await;
    h.node.refuse("start_turn", None);
    h.rt.reconcile_again().await.unwrap();
    assert_ne!(h.rt.flush(S, None).unwrap(), Planned::Created);
    assert!(h.rt.is_uncertain(S));
    assert_eq!(h.commands("start_turn"), 1);
    assert_eq!(h.commands("cancel"), 0);
    assert!(h.ends().is_empty());
}

/// Issue: a start_turn whose first send was uncertain and whose next send was refused before
/// acceptance (busy) was settled by a stop as never sent, though the first send may have reached the
/// Node: the cancel goes to the Node instead, and the attempt is not ended here.
#[tokio::test]
async fn a_refusal_after_an_uncertain_send_still_sends_the_cancel() {
    let h = hub();
    h.bind();
    h.ready().await;
    // the Node's stream is late: nothing says the turn started
    *h.seen.stash.lock().unwrap() = Some(vec![]);
    h.node.script_once("start_turn", Scripted::DropReply);
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("uncertain", || {
        node_checks::uncertain_start_count(&h.store).unwrap() == 1
    })
    .await;
    let generation: i64 =
        node_checks::command_lease_generation_by_method(&h.store, "start_turn").unwrap();
    assert!(h.rt.cancel(S).unwrap());
    assert_eq!(
        h.commands("cancel"),
        0,
        "held back: the Node may not know it yet"
    );
    h.node.refuse(
        "start_turn",
        Some(Error::later(Code::Busy, "scripted refusal")),
    );
    eventually_sync("refused", || {
        node_checks::unleased_start_count_by_generation(&h.store, generation as i64).unwrap() == 1
    })
    .await;
    let op = node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap();
    assert_eq!(h.sent(&op), 1, "one accepted start despite two leases");
    assert!(h.ends().is_empty(), "never settled here");
    assert!(h.rt.is_busy(S));
    h.node.refuse("start_turn", None);
    let late = h.seen.stash.lock().unwrap().take().unwrap();
    for b in late {
        h.seen.to.commit(b).await.unwrap();
    }
    eventually_sync("cancel sent", || h.count("cancel") == 1).await;
    let op: String = node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap();
    assert!(h.node.cancel_requested(&OperationId::try_from(op).unwrap()));
    assert_eq!(h.count("start_turn"), 1, "it ran once");
}

/// Repeated stops retain the original refusal.
#[tokio::test]
async fn a_second_stop_preserves_a_refused_cancel() {
    let h = hub();
    h.bind();
    let _a = h.running("one").await;
    h.node
        .refuse_next("cancel", Error::new(Code::Invalid, "not now"));
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("refused", || {
        node_checks::command_count_cancel_rejected(&h.store).unwrap() == 1
    })
    .await;
    assert!(h.rt.cancel(S).unwrap());
    assert_eq!(h.commands("cancel"), 1);
    assert!(h.ends().is_empty());
}

/// A missing journal entry and a refused abandon leave the attempt uncertain.
#[tokio::test]
async fn a_missing_node_record_does_not_prove_that_the_attempt_stopped() {
    let mut h = hub();
    h.bind();
    h.rt.prompt(S, "first", "user", &[]).unwrap();
    eventually_sync("running", || {
        node_checks::attempt_count_by_state(&h.store, "running").unwrap() == 1
    })
    .await;
    let op: String = node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap();
    h.node.restart();
    h.node.forget(&OperationId::try_from(op).unwrap());
    h.restart_hub().await;
    assert_eq!(node_checks::attempt_state(&h.store).unwrap(), "unknown");
    assert!(h.rt.is_busy(S));
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("abandon refused", || h.last_state("abandon") == "rejected").await;
    assert!(h.rt.is_uncertain(S));
    assert_eq!(h.count("start_turn"), 1);
    assert!(h.ends().is_empty());
    assert!(h.rt.cancel(S).unwrap());
    assert_eq!(h.planned("abandon"), 1);
}

/// N1-3: the Node's journal is made again mid-session (its home deleted). What the Hub sent is no
/// record there, so reconciling makes the running attempt unknown and never sends it again; the
/// new journal's events on the same session stream come in a new epoch with new ids, so the Hub
/// takes them beside the old ones without a conflict and the Node's delivery drains.
#[tokio::test]
async fn a_new_node_journal_mid_session_is_taken_in_without_a_conflict() {
    let mut h = hub();
    h.bind();
    h.one_turn("hello").await;
    h.rt.prompt(S, "second", "user", &[]).unwrap();
    eventually_sync("running", || {
        node_checks::attempt_count_by_state(&h.store, "running").unwrap() == 1
    })
    .await;
    let old_epochs: Vec<String> = fixtures::stream_epochs(&h.store).unwrap();
    assert_eq!(old_epochs, ["e1"]);

    h.node.reset_journal();
    h.restart_hub().await;
    assert_eq!(
        node_checks::latest_attempt_state(&h.store).unwrap(),
        "unknown",
        "the Node has no record of the running attempt"
    );
    assert!(h.rt.is_busy(S));

    // the new journal speaks on the same session stream again, from seq 1
    let failures = h.node.delivery_failures();
    build::ready(&h.node, S).await;
    eventually_sync("delivered", || h.node.unacked() == 0).await;
    assert_eq!(h.node.delivery_failures(), failures, "no batch was refused");
    let stream = derived_id("session", S);
    let fresh: i64 = node_checks::stream_applied_by_stream_j1(&h.store, &stream).unwrap();
    assert!(fresh >= 1, "the new epoch is applied");
    let old: i64 = node_checks::stream_count_by_stream_e1_without_fault(&h.store, &stream).unwrap();
    assert_eq!(old, 1, "beside the old one");
    assert_eq!(
        h.count("start_turn"),
        2,
        "the unknown attempt is never sent again"
    );
}

/// N1-6 (D5): an event of session A that cannot be applied faults A's stream and is acknowledged;
/// A's stream applies nothing more and A is never run again, while B's turn completes and the
/// Node's delivery drains.
#[tokio::test]
async fn an_event_that_cannot_be_applied_faults_its_stream_and_the_others_go_on() {
    const B: &str = "s2";
    let h = hub();
    steve_store::testkit::hub::node_fixtures::seed_sessions(&h.store, &B).unwrap();
    h.bind();
    h.rt.bind(&Binding {
        session: B.into(),
        resource: format!("item:{B}"),
        prepare: PrepareKind::Scratch,
        choice: build::choice(),
        policy: build::policy(),
    })
    .unwrap();
    let attempt_of = |session: &str| -> Option<ExecutionRef> {
        fixtures::active_execution(&h.store, session)
            .unwrap()
            .map(|s| serde_json::from_str(&s).unwrap())
    };
    h.rt.prompt(S, "a", "user", &[]).unwrap();
    h.rt.prompt(B, "b", "user", &[]).unwrap();
    eventually_sync("both running", || {
        attempt_of(S).is_some() && attempt_of(B).is_some() && h.count("start_turn") == 2
    })
    .await;
    let (a, b) = (attempt_of(S).unwrap(), attempt_of(B).unwrap());
    let (s, t) = text(&a, "first");
    h.node.emit(s, t).await.unwrap();
    eventually_sync("delivered", || h.node.unacked() == 0).await;
    assert!(!h.rt.is_uncertain(S));

    // the store refuses one of A's events
    steve_store::testkit::hub::mutations::create_refuse(&h.store).unwrap();
    let failures = h.node.delivery_failures();
    let (s, t) = text(&a, "conflicting");
    h.node.emit(s, t).await.unwrap();
    let (s, t) = text(&b, "fine");
    h.node.emit(s, t).await.unwrap();
    h.node.finish(&b, build::done()).await.unwrap();
    eventually_sync("B's turn ends", || h.ends().iter().any(|e| e.0 == B)).await;
    assert_eq!(h.node.unacked(), 0, "the failed event is acknowledged too");
    assert_eq!(h.node.delivery_failures(), failures, "no batch was refused");

    let stream = derived_id("session", S);
    let (fault, session, reason): (String, String, String) =
        steve_store::testkit::hub::node_fixtures::stream_fault_record(&h.store, &stream).unwrap();
    assert_eq!((fault.as_str(), session.as_str()), ("failed", S));
    assert!(reason.contains("refused"), "{reason}");
    assert!(h.rt.is_uncertain(S), "A is never run again");
    assert!(!h.rt.is_uncertain(B));
    let note = |session: &str| -> i64 {
        node_checks::unapplied_event_notice_count(&h.store, &session).unwrap()
    };
    assert_eq!((note(S), note(B)), (1, 0), "one note, on A");
    // U10: the note says it will not recover and the page offers the way forward
    let flagged: i64 = node_checks::faulted_session_notice_count(&h.store, &S).unwrap();
    assert_eq!(flagged, 1, "the note offers a new session");

    // A's stream applies nothing more: its end waits, and nothing is run again
    h.node.finish(&a, build::done()).await.unwrap();
    eventually_sync("delivered", || h.node.unacked() == 0).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!h.ends().iter().any(|e| e.0 == S));
    assert!(h.rt.is_busy(S));
    assert_eq!(note(S), 1, "still one note");
    let tampered: i64 = node_checks::conflicting_replay_notice_count(&h.store, &S).unwrap();
    assert_eq!(
        tampered, 0,
        "the conflicting event never reached the conversation"
    );
    h.rt.prompt(S, "next", "user", &[]).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.count("start_turn"), 2, "A is never run again meanwhile");
}

/// Review of N1-6: a session whose stream faults while it is idle starts nothing new on the Node
/// until reconciliation (what it ran would never be applied): its next message stays queued, while
/// another session still plans.
#[tokio::test]
async fn an_idle_session_on_a_faulted_stream_plans_no_turn() {
    const B: &str = "s2";
    let h = hub();
    steve_store::testkit::hub::node_fixtures::seed_sessions(&h.store, &B).unwrap();
    h.bind();
    h.rt.bind(&Binding {
        session: B.into(),
        resource: format!("item:{B}"),
        prepare: PrepareKind::Scratch,
        choice: build::choice(),
        policy: build::policy(),
    })
    .unwrap();
    h.rt.prompt(S, "a", "user", &[]).unwrap();
    eventually_sync("A started", || {
        h.attempts().len() == 1 && h.count("start_turn") == 1
    })
    .await;
    let a = h.attempts()[0].clone();
    let (s, t) = text(&a, "first");
    h.node.emit(s, t).await.unwrap();
    h.node.finish(&a, build::done()).await.unwrap();
    eventually_sync("A's turn ends", || h.ends().iter().any(|e| e.0 == S)).await;
    eventually_sync("delivered", || h.node.unacked() == 0).await;
    assert!(!h.rt.is_busy(S), "A is idle");

    // the next event on A's stream cannot be applied while A is idle
    let view = h
        .seen
        .seen
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|e| match &e.body {
            EventBody::SessionChanged { view }
                if e.subject
                    == (Subject::Session {
                        session: SessionId::new(S).unwrap(),
                    }) =>
            {
                Some(view.clone())
            }
            _ => None,
        })
        .unwrap();
    steve_store::testkit::hub::mutations::create_refuse_for_an_idle_session_on_a_faulted_stream_plans_no_turn(&h.store).unwrap();
    h.node
        .emit(
            Subject::Session {
                session: SessionId::new(S).unwrap(),
            },
            EventBody::SessionChanged { view },
        )
        .await
        .unwrap();
    eventually_sync("delivered", || h.node.unacked() == 0).await;
    let stream = derived_id("session", S);
    assert_eq!(
        node_checks::required_stream_fault_by_stream(&h.store, &stream).unwrap(),
        "failed"
    );
    assert!(h.rt.is_uncertain(S));

    assert_eq!(h.rt.prompt(S, "next", "user", &[]).unwrap(), Planned::Held);
    assert_eq!(h.rt.flush(S, None).unwrap(), Planned::Held);
    assert_eq!(
        h.rt.flush(S, Some(("lead", "steve"))).unwrap(),
        Planned::Held
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.count("start_turn"), 1, "nothing new starts on A");
    let queued: i64 = node_checks::queued_count_by_session_next(&h.store, &S).unwrap();
    assert_eq!(queued, 1, "the message waits in the queue");

    assert_eq!(h.rt.prompt(B, "b", "user", &[]).unwrap(), Planned::Created);
    eventually_sync("B started", || h.count("start_turn") == 2).await;
}

/// Issue: an AttemptStarted applied after reconciliation made the attempt unknown leaves it
/// unknown (Stop still abandons it).
#[tokio::test]
async fn a_late_attempt_started_never_revives_an_unknown_attempt() {
    let h = hub();
    h.bind();
    let a = h.running("one").await;
    steve_store::testkit::hub::node_fixtures::set_runtime_attempts_state_unknown(&h.store).unwrap();
    h.node
        .emit(Subject::Execution(a.clone()), EventBody::AttemptStarted)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(node_checks::attempt_state(&h.store).unwrap(), "unknown");
    assert!(h.rt.is_uncertain(S));
}

// ── sessions.status and the harness id ──

impl H {
    fn session_status(&self) -> String {
        node_checks::session_status_by_id(&self.store, &S).unwrap()
    }

    fn acp_id(&self) -> Option<String> {
        node_checks::session_acp_session_id_by_id(&self.store, &S).unwrap()
    }
}

/// A Node session's row says running from an attempt's start
/// until its turn is over, then idle; and it keeps the harness's own session id (ST-28).
#[tokio::test]
async fn a_turn_sets_the_session_running_then_idle_and_keeps_the_harness_id() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("running", || h.session_status() == "running").await;
    let view = h
        .node
        .session(SessionId::try_from(S.to_string()).unwrap())
        .await
        .unwrap();
    let resume = view.resume.expect("the fake Node has a resume handle");
    eventually_sync("harness id", || h.acp_id().is_some()).await;
    assert_eq!(h.acp_id().as_deref(), Some(resume.as_str()));
    let exec = h.attempts()[0].clone();
    h.wait_for_start(&exec).await;
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || h.ends().len() == 1).await;
    assert_eq!(h.session_status(), "idle");

    // a message during a turn: the session stays running across the turn end that has a next
    h.rt.prompt(S, "two", "user", &[]).unwrap();
    eventually_sync("second running", || h.attempts().len() == 2).await;
    eventually_sync("running again", || h.session_status() == "running").await;
    h.rt.prompt(S, "three", "user", &[]).unwrap();
    let second = h.attempts()[1].clone();
    h.wait_for_start(&second).await;
    h.node.finish(&second, build::done()).await.unwrap();
    eventually_sync("third planned", || h.attempts().len() == 3).await;
    assert_eq!(h.session_status(), "running", "a turn follows");
    let third = h.attempts()[2].clone();
    h.wait_for_start(&third).await;
    h.node.finish(&third, build::done()).await.unwrap();
    eventually_sync("idle", || h.session_status() == "idle").await;
}

#[tokio::test]
async fn a_failed_turn_leaves_the_session_in_error_and_a_retry_stays_running() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let first = h.attempts()[0].clone();
    let mut c = build::done();
    c.outcome = Outcome::Failed;
    c.stop_reason = "error".into();
    c.transient = true;
    c.error = Some(Error::later(Code::Unavailable, "temporary service failure"));
    h.node.finish(&first, c).await.unwrap();
    eventually_sync("retry planned", || h.attempts().len() == 2).await;
    assert_eq!(h.session_status(), "running", "a retry is the same turn");
    h.rt.cancel(S).unwrap();
    eventually_sync("cancelled", || h.ends().len() == 1).await;
    assert_eq!(h.session_status(), "idle");

    h.rt.prompt(S, "again", "user", &[]).unwrap();
    eventually_sync("second started", || h.count("start_turn") == 2).await;
    let exec = h.attempts().last().unwrap().clone();
    let mut c = build::done();
    c.outcome = Outcome::Failed;
    c.stop_reason = "error".into();
    c.acted = true;
    h.node.finish(&exec, c).await.unwrap();
    eventually_sync("turn end", || h.ends().len() == 2).await;
    assert_eq!(h.session_status(), "error");
}

#[tokio::test]
async fn an_ended_session_stays_ended_through_its_last_turn() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("running", || h.session_status() == "running").await;
    steve_store::testkit::hub::node_fixtures::set_sessions_status_ended(&h.store).unwrap();
    let exec = h.attempts()[0].clone();
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("released", || h.phase() == "released").await;
    assert_eq!(h.session_status(), "ended");
}

/// An attempt nobody can tell the end of after a restart is still running as far as the session
/// row goes, until Stop gives it up.
#[tokio::test]
async fn an_unknown_attempt_keeps_the_session_running_until_it_is_abandoned() {
    let mut h = hub();
    h.bind();
    h.rt.prompt(S, "first", "user", &[]).unwrap();
    eventually_sync("running", || h.session_status() == "running").await;
    h.node.restart();
    h.restart_hub().await;
    assert_eq!(h.planned("abandon"), 0);
    assert_eq!(node_checks::attempt_state(&h.store).unwrap(), "unknown");
    assert_eq!(h.session_status(), "running");
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("abandoned", || h.ends().len() == 1).await;
    assert_eq!(h.session_status(), "idle");
}

/// Review L2: a turn is under way from the moment it is planned, not from the Node's
/// AttemptStarted. A restart while the Node is still opening or loading the harness leaves the
/// attempt unknown before it ever started; the row must not keep the last turn's `idle`.
#[tokio::test]
async fn an_attempt_unknown_before_it_started_keeps_the_session_running() {
    let mut h = hub();
    h.bind();
    h.one_turn("first").await;
    assert_eq!(h.session_status(), "idle");
    assert!(h.acp_id().is_some());
    // the Node's facts are late from here on: its AttemptStarted never reaches this Hub
    *h.seen.stash.lock().unwrap() = Some(vec![]);
    h.rt.prompt(S, "second", "user", &[]).unwrap();
    eventually_sync("second planned", || h.attempts().len() == 2).await;
    assert_eq!(
        h.session_status(),
        "running",
        "the harness has a session already"
    );
    eventually_sync("sent", || h.count("start_turn") == 2).await;
    assert_eq!(
        node_checks::latest_attempt_state(&h.store).unwrap(),
        "planned"
    );
    let late = h.seen.stash.lock().unwrap().take().unwrap();
    h.node.restart();
    h.restart_hub().await;
    assert_eq!(h.planned("abandon"), 0);
    assert_eq!(
        node_checks::latest_attempt_state(&h.store).unwrap(),
        "unknown"
    );
    assert!(h.rt.is_uncertain(S));
    assert_eq!(h.session_status(), "running");
    // what the Node said before its restart arrives late (its AttemptStarted among it): it
    // changes nothing, and the stream goes on
    assert!(!late.is_empty());
    for b in late {
        h.seen.to.commit(b).await.unwrap();
    }
    assert_eq!(h.session_status(), "running");
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("abandoned", || h.ends().len() == 2).await;
    assert_eq!(h.session_status(), "idle");
}

/// Before the harness has a session of its own, a planned turn shows `starting`; its start makes
/// it `running`.
#[tokio::test]
async fn a_first_turn_is_starting_until_its_attempt_starts() {
    let h = hub();
    steve_store::testkit::hub::node_fixtures::set_sessions_status_idle(&h.store).unwrap();
    *h.seen.stash.lock().unwrap() = Some(vec![]);
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("planned", || h.attempts().len() == 1).await;
    assert_eq!(h.acp_id(), None);
    assert_eq!(h.session_status(), "starting");
    let late = h.seen.stash.lock().unwrap().take().unwrap();
    for b in late {
        h.seen.to.commit(b).await.unwrap();
    }
    eventually_sync("running", || h.session_status() == "running").await;
}

/// N1-3 review: a recreated journal hands out revisions the old one also had. A `Released` of the
/// new journal from before the last open, delivered late, says nothing of that open, even when
/// the old journal holds a view with the open's revision: the session open now does not go.
#[tokio::test]
async fn a_late_release_of_a_new_journal_does_not_let_a_reopened_session_go() {
    let mut h = hub();
    h.bind();
    // the old journal: a turn, a release, a reopen
    h.one_turn("hello").await;
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    eventually_sync("released", || h.phase() == "released").await;
    let reopen = |h: &H, text: &str| {
        h.rt.prompt(S, text, "user", &[]).unwrap();
        steve_store::testkit::hub::node_fixtures::clear_queued(&h.store).unwrap();
    };
    reopen(&h, "x");
    eventually_sync("ready", || h.phase() == "ready").await;
    let old: Vec<String> = fixtures::observed_revisions(&h.store).unwrap();

    // the same again on a new journal, its stream late from the release on
    h.node.reset_journal();
    h.restart_hub().await;
    assert_eq!(h.phase(), "released");
    // the new journal has the workspace again (the Hub making it again is not this case)
    h.node
        .prepare_workspace(build::cmd(
            "op_prep_again",
            build::prepare(&format!("item:{S}")),
        ))
        .await
        .unwrap();
    h.one_turn("again").await;
    *h.seen.stash.lock().unwrap() = Some(vec![]);
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    eventually_sync("released", || h.phase() == "released").await;
    reopen(&h, "y");
    eventually_sync("ready", || h.phase() == "ready").await;
    let opened: String =
        node_checks::latest_command_payload_state_result_revision_open_session(&h.store).unwrap();
    assert!(
        !old.contains(&opened),
        "a new journal's revision {opened} is none of the old journal's {old:?}"
    );
    let late = h.seen.stash.lock().unwrap().take().unwrap();
    assert!(!late.is_empty());
    for b in late {
        h.seen.to.commit(b).await.unwrap();
    }
    assert_eq!(h.phase(), "ready", "the old view says nothing of this open");
    assert_eq!(h.count("release_session"), 2);
}

// ── what an upgrade drain waits for (L3, D1) ──

/// A turn waiting for a permission answer holds the drain until it is answered and the turn ends;
/// an opening harness counts too, an idle one does not.
#[tokio::test]
async fn working_counts_a_turn_waiting_for_a_permission_until_it_settles() {
    let h = hub();
    *h.seen.stash.lock().unwrap() = Some(vec![]);
    h.bind();
    eventually_sync("opening", || h.phase() == "opening").await;
    assert_eq!(h.rt.working(), 1, "a harness opening is Node work");
    let late = h.seen.stash.lock().unwrap().take().unwrap();
    for b in late {
        h.seen.to.commit(b).await.unwrap();
    }
    h.ready().await;
    assert_eq!(h.rt.working(), 0, "an idle harness holds nothing");

    let exec = h.running("hello").await;
    assert_eq!(h.rt.working(), 1);
    h.node
        .ask_permission(perm("p1", exec.clone(), "git push"))
        .await
        .unwrap();
    eventually_sync("card", || h.cards().len() == 1).await;
    assert_eq!(h.rt.working(), 1, "a permission wait holds the drain");
    let d = h.cards()[0].clone();
    assert!(
        h.rt.answer_permission(steve_core::PermissionAnswer::resolve(
            &d,
            1,
            "owner",
            "allow_once",
            ""
        ))
        .unwrap()
    );
    eventually_sync("answered", || h.status(&d) == "resolved").await;
    assert_eq!(h.rt.working(), 1, "the turn goes on after the answer");
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || h.ends().len() == 1).await;
    h.ready().await;
    assert_eq!(h.rt.working(), 0);
}

/// A card that expires unanswered ends its wait: once the turn is over, nothing is left.
#[tokio::test]
async fn working_drops_to_zero_after_an_expired_card_and_the_turn_end() {
    let h = hub();
    h.bind();
    let exec = h.running("hello").await;
    let request = perm_ttl("p1", exec.clone(), "rm x", 60_000);
    let deadline = request.expires_at.0;
    h.node.ask_permission(request).await.unwrap();
    eventually_sync("card", || h.cards().len() == 1).await;
    assert_eq!(h.rt.working(), 1);
    let d = h.cards()[0].clone();
    NodeRuntime::expire_permissions(&h.store, deadline - 1).unwrap();
    assert_eq!(h.status(&d), "open");
    NodeRuntime::expire_permissions(&h.store, deadline).unwrap();
    assert_eq!(h.status(&d), "expired");
    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || h.ends().len() == 1).await;
    h.ready().await;
    assert_eq!(h.rt.working(), 0);
}

/// An attempt nobody can tell the outcome of holds the drain until Stop settles it.
#[tokio::test]
async fn working_counts_an_unknown_attempt_until_it_is_abandoned() {
    let h = hub();
    h.bind();
    let exec = h.running("hello").await;
    let (_, start_op) = h
        .node
        .log()
        .into_iter()
        .find(|(m, _)| *m == "start_turn")
        .unwrap();
    h.node.lose_track(&exec).unwrap();
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            EventBody::OperationChanged {
                receipt: Receipt {
                    operation: start_op,
                    state: Observed::Unknown {
                        reason: "node restarted".into(),
                    },
                },
            },
        )
        .await
        .unwrap();
    eventually_sync("unknown", || {
        node_checks::attempt_state(&h.store).unwrap() == "unknown"
    })
    .await;
    assert_eq!(h.rt.working(), 1, "an unknown attempt holds the drain");
    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("abandoned", || h.ends().len() == 1).await;
    // the harness went with it: nothing waits, so nothing reopens it
    eventually_sync("settled", || h.rt.working() == 0).await;
}

/// A Node stopped at boot (its tools did not connect) refuses the Stop that would settle its open
/// or unknown turns: it holds no drain, or an upgrade, the one way to fix it, could never seal.
#[tokio::test]
async fn a_stopped_node_holds_no_drain_with_an_open_or_unknown_turn() {
    let h = hub();
    h.bind();
    let exec = h.running("hello").await;
    let (_, start_op) = h
        .node
        .log()
        .into_iter()
        .find(|(m, _)| *m == "start_turn")
        .unwrap();
    h.node.lose_track(&exec).unwrap();
    h.node
        .emit(
            Subject::Execution(exec.clone()),
            EventBody::OperationChanged {
                receipt: Receipt {
                    operation: start_op,
                    state: Observed::Unknown {
                        reason: "node restarted".into(),
                    },
                },
            },
        )
        .await
        .unwrap();
    eventually_sync("unknown", || {
        node_checks::attempt_state(&h.store).unwrap() == "unknown"
    })
    .await;
    assert_eq!(h.rt.working(), 1);
    h.rt.stop("its tools did not connect");
    assert!(h.rt.cancel(S).is_err(), "a stopped Node cannot abandon it");
    assert_eq!(h.rt.working(), 0, "a stopped Node runs nothing");
    // the turn itself is left as it was, unknown, for a Node that runs again
    assert_eq!(node_checks::attempt_state(&h.store).unwrap(), "unknown");
}

/// A configure whose outcome is unknown keeps the session configuring: the drain waits for it.
#[tokio::test]
async fn working_counts_a_configuring_harness() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.node.script_once("configure_session", Scripted::Unknown);
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("unknown", || h.cfg_states() == ["unknown"]).await;
    assert_eq!(h.phase(), "configuring");
    assert_eq!(h.rt.working(), 1);
}

/// Only this Node's work holds its drain count: a turn of a session bound to another Node (a
/// remote one, which outlives the Hub's restart) is not this coordinator's.
#[tokio::test]
async fn working_counts_only_this_nodes_sessions() {
    let h = hub();
    h.bind();
    h.ready().await;
    let _exec = h.running("hello").await;
    assert_eq!(h.rt.working(), 1);
    steve_store::testkit::hub::node_fixtures::set_runtime_sessions_node_id_elsewhere(&h.store, &S)
        .unwrap();
    assert_eq!(h.rt.working(), 0, "another Node's turn");
}

// ── N1-7: reconcile compares the Node's stream heads with what the Hub applied ──

/// A Hub that takes nothing in: every batch is refused, so it stays in the Node's journal.
struct Refusing;

#[async_trait::async_trait]
impl EventSink for Refusing {
    async fn commit(&self, _: EventBatch) -> ApiResult<EventAck> {
        Err(Error::new(Code::Internal, "the commit failed"))
    }
}

impl H {
    /// One turn of `S` run to its end, every event delivered and acknowledged.
    async fn ended_turn(&self) {
        let before = self.ends().len();
        let exec = self.running("hello").await;
        let (s, b) = text(&exec, "x");
        self.node.emit(s, b).await.unwrap();
        self.node.finish(&exec, build::done()).await.unwrap();
        eventually_sync("turn end", || self.ends().len() == before + 1).await;
        eventually_sync("acknowledged", || self.node.unacked() == 0).await;
    }

    /// The Hub's database goes back (a restored backup): it holds none of `S`'s stream any more,
    /// which the Node has already acknowledged and dropped.
    fn forget_session_stream(&self) {
        let stream = derived_id("session", S);
        let n = fixtures::forget_stream(&self.store, &stream).unwrap();
        assert_eq!(n, 1, "the session's stream was held");
    }

    fn fault_of_session_stream(&self) -> Option<String> {
        node_checks::stream_fault_by_stream(&self.store, &derived_id("session", S)).unwrap()
    }
}

/// The Hub's commits fail while the turn runs to its end, then the Hub restarts: reconcile pulls
/// what it missed by replay and applies it before it plans anything new; nothing is stored twice
/// and the Node's journal drains.
#[tokio::test]
async fn reconcile_replays_what_the_hub_missed_before_the_first_new_plan() {
    let mut h = hub();
    h.bind();
    h.rt.prompt(S, "first", "user", &[]).unwrap();
    eventually_sync("attempt", || h.attempts().len() == 1).await;
    let exec = h.attempts()[0].clone();
    eventually_sync("running", || h.phase() == "active").await;
    h.node.connect(Arc::new(Refusing));
    let (s, b) = text(&exec, "missed");
    h.node.emit(s, b).await.unwrap();
    h.node.finish(&exec, build::done()).await.unwrap();
    assert!(h.node.delivery_failures() >= 2);
    assert!(h.node.unacked() >= 2, "kept for replay");
    assert_eq!(
        h.rt.prompt(S, "second", "user", &[]).unwrap(),
        Planned::Busy
    );
    assert!(h.ends().is_empty(), "the Hub never heard the end");

    h.restart_hub().await;
    eventually_sync("the second turn", || h.count("start_turn") == 2).await;
    let texts: i64 = node_checks::replayed_text_count(&h.store).unwrap();
    assert_eq!(texts, 1, "replayed once");
    let first: bool = node_checks::text_before_second_user_message(&h.store).unwrap();
    assert!(first, "applied before the next turn was planned");
    // told after its event's commit: the next turn may be sent before that
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.ends(), [(S.to_string(), "end_turn".to_string(), None)]);
    let dup: i64 = node_checks::duplicate_node_event_count(&h.store).unwrap();
    assert_eq!(dup, 0);
    eventually_sync("the journal drained", || h.node.unacked() == 0).await;
    assert_eq!(node_checks::stream_count_with_value(&h.store).unwrap(), 0);
}

/// The Hub's database went back below what the Node already acknowledged and dropped: the stream
/// faults `gap`, the session is noted and uncertain, and nothing is planned for it.
#[tokio::test]
async fn a_gap_below_the_nodes_acknowledged_mark_faults_and_plans_nothing() {
    let mut h = hub();
    h.bind();
    h.ended_turn().await;
    h.forget_session_stream();

    h.restart_hub().await;
    assert_eq!(h.fault_of_session_stream().as_deref(), Some("gap"));
    assert_eq!(h.systems("无法取回"), 1, "the session is told once");
    assert!(h.rt.is_uncertain(S));
    assert_eq!(h.rt.prompt(S, "after", "user", &[]).unwrap(), Planned::Held);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.count("start_turn"), 1, "nothing planned for it");

    // the next reconcile neither notes it again nor lifts it
    h.restart_hub().await;
    assert_eq!(h.systems("无法取回"), 1);
    assert_eq!(h.rt.prompt(S, "again", "user", &[]).unwrap(), Planned::Held);
}

/// The Node's journal went back in the same epoch (it produced less than the Hub holds): `ahead`.
#[tokio::test]
async fn a_node_journal_behind_the_hub_faults_ahead() {
    let mut h = hub();
    h.bind();
    h.ended_turn().await;
    h.node.rewind(S);

    h.restart_hub().await;
    assert_eq!(h.fault_of_session_stream().as_deref(), Some("ahead"));
    assert_eq!(h.systems("回到了较早的状态"), 1);
    assert!(h.rt.is_uncertain(S));
    assert_eq!(h.rt.prompt(S, "after", "user", &[]).unwrap(), Planned::Held);
}

/// The Node runs a turn of the session the Hub has no record of: reconcile notes the session and
/// holds it; no command goes out for it and that turn is never given up on its own.
#[tokio::test]
async fn node_work_the_hub_does_not_know_holds_the_session_and_sends_nothing() {
    let mut h = hub();
    h.bind();
    eventually_sync("ready", || h.phase() == "ready").await;
    let op = OperationId::new("op_stranger").unwrap();
    h.node
        .start_turn(build::cmd(
            op.as_str(),
            build::turn_on("n1", S, "t_stranger", "a_stranger", "not the Hub's"),
        ))
        .await
        .unwrap();
    let sent = h.methods().len();

    h.restart_hub().await;
    assert_eq!(h.systems("没有它的记录"), 1, "the session is told");
    assert!(h.rt.is_uncertain(S));
    assert_eq!(h.rt.prompt(S, "next", "user", &[]).unwrap(), Planned::Held);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(h.methods().len(), sent, "no command sent");
    assert!(
        !h.node.receipt(&op).unwrap().state.is_finished(),
        "never given up"
    );
    let known: i64 = node_checks::command_count_by_operation(&h.store, "op_stranger").unwrap();
    assert_eq!(known, 0);

    // a Node restart reconciles again: still held, told once
    h.rt.reconcile_again().await.unwrap();
    assert_eq!(h.systems("没有它的记录"), 1);
    assert_eq!(h.rt.prompt(S, "more", "user", &[]).unwrap(), Planned::Held);
}

/// The Hub restarts while a turn runs, and the Node pushes events right after the snapshot was read
/// (its heads are those of before): the Hub then holds more than the snapshot's head. The Node's
/// current head says it did not go back: no `ahead`, nothing held, the turn goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn events_pushed_while_reconcile_reads_the_snapshot_do_not_fault_ahead() {
    let mut h = hub();
    h.bind();
    h.rt.prompt(S, "first", "user", &[]).unwrap();
    eventually_sync("attempt", || h.attempts().len() == 1).await;
    let exec = h.attempts()[0].clone();
    eventually_sync("running", || h.phase() == "active").await;
    eventually_sync("the Node runs it", || h.count("start_turn") == 1).await;
    let (s, b) = text(&exec, "before");
    h.node.emit(s, b).await.unwrap();
    eventually_sync("acknowledged", || h.node.unacked() == 0).await;

    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (node, a, e) = (h.node.clone(), armed.clone(), exec.clone());
    h.node.set_hook(move |p| {
        if p == testkit::Point::AfterSnapshot && a.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let (s, b) = text(&e, "during");
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(node.emit(s, b))
            })
            .unwrap();
        }
    });
    h.restart_hub().await;
    assert!(
        !armed.load(std::sync::atomic::Ordering::SeqCst),
        "the Node pushed while reconcile ran"
    );
    assert_eq!(h.fault_of_session_stream(), None);
    assert_eq!(h.systems("回到了较早的状态"), 0);
    assert!(!h.rt.is_uncertain(S));

    h.node.finish(&exec, build::done()).await.unwrap();
    eventually_sync("turn end", || h.ends().len() == 1).await;
    let during: i64 = node_checks::text_during_disconnect_count(&h.store).unwrap();
    assert_eq!(during, 1);
    assert_eq!(
        h.rt.prompt(S, "next", "user", &[]).unwrap(),
        Planned::Created
    );
}

/// An event bigger than a replay page (256 KiB) is pulled alone in a bigger one: reconcile does not
/// fail on it, and it is stored once.
#[tokio::test]
async fn reconcile_replays_an_event_bigger_than_a_page() {
    let mut h = hub();
    h.bind();
    h.rt.prompt(S, "first", "user", &[]).unwrap();
    eventually_sync("attempt", || h.attempts().len() == 1).await;
    let exec = h.attempts()[0].clone();
    eventually_sync("running", || h.phase() == "active").await;
    eventually_sync("the Node runs it", || h.count("start_turn") == 1).await;
    h.node.connect(Arc::new(Refusing));
    let big = format!("big{}", "x".repeat(300 * 1024));
    let (s, b) = text(&exec, &big);
    h.node.emit(s, b).await.unwrap();
    h.node.finish(&exec, build::done()).await.unwrap();
    assert!(h.node.unacked() >= 2, "kept for replay");

    h.restart_hub().await;
    let bigs: i64 = node_checks::large_text_count(&h.store).unwrap();
    assert_eq!(bigs, 1, "replayed once");
    // the end is told once its event's commit is over, which reconcile does not wait for
    eventually_sync("turn end", || !h.ends().is_empty()).await;
    assert_eq!(h.ends(), [(S.to_string(), "end_turn".to_string(), None)]);
    eventually_sync("the journal drained", || h.node.unacked() == 0).await;
}

// ── N1-8: Stop retires a control whose outcome is unknown, by one explicit recover (D7) ──

impl H {
    /// Rows of `method` the Hub planned.
    fn planned(&self, method: &str) -> i64 {
        node_checks::command_count_by_method(&self.store, &method).unwrap()
    }

    /// How often the Node accepted `op`.
    fn sent(&self, op: &str) -> usize {
        self.node
            .log()
            .iter()
            .filter(|(_, o)| o.as_str() == op)
            .count()
    }

    /// The latest recover's target.
    fn recover_target(&self) -> String {
        node_checks::latest_command_target_recover(&self.store).unwrap()
    }

    /// Runs the attempt the Node took last to its end; the session goes back to ready.
    async fn finish_last(&self) {
        let before = self.ends().len();
        let exec = self.attempts().last().unwrap().clone();
        self.wait_for_start(&exec).await;
        self.node.finish(&exec, build::done()).await.unwrap();
        eventually_sync("turn end", || self.ends().len() > before).await;
    }
}

#[tokio::test]
async fn stop_retires_an_unknown_open_once_and_preserves_the_queue() {
    let h = hub();
    h.node.script_once("open_session", Scripted::Unknown);
    h.bind();
    assert_eq!(h.rt.prompt(S, "hello", "user", &[]).unwrap(), Planned::Busy);
    eventually_sync("unknown", || {
        h.state_of(&format!("open:{S}:r0")) == "unknown"
    })
    .await;
    assert!(
        h.systems("点停止可撤回") >= 1,
        "the session says how to get out"
    );
    // the recover waits at the Node (busy, the very same command again later)
    h.node.refuse(
        "recover",
        Some(Error::later(Code::Busy, "scripted refusal")),
    );
    assert!(h.rt.user_stop(S).unwrap());
    assert!(
        h.rt.user_stop(S).unwrap(),
        "the one on its way is not doubled"
    );
    assert_eq!(h.planned("recover"), 1);
    assert_eq!(h.recover_target(), format!("open:{S}:r0"));
    let expected: String = node_checks::command_expected_recover(&h.store).unwrap();
    assert!(expected.starts_with("sha256:"), "frozen when planned");
    h.node.refuse("recover", None);
    eventually_sync("recover completed", || {
        h.last_state("recover") == "finished"
    })
    .await;
    assert_eq!(h.count("recover"), 1);
    assert_eq!(h.sent(&format!("open:{S}:r0")), 1);
    assert_eq!(h.planned("open_session"), 1);
    assert_eq!(h.planned("start_turn"), 0);
    assert_eq!(h.queued(), 1);
    assert_eq!(h.systems("不算成功"), 1);
}

#[tokio::test]
async fn stop_retires_an_unknown_release_and_the_next_message_reopens() {
    let h = hub();
    h.bind();
    eventually_sync("ready", || h.phase() == "ready").await;
    h.node.script_once("release_session", Scripted::Unknown);
    assert!(matches!(h.rt.release(S).unwrap(), Release::Pending(_)));
    eventually_sync("unknown", || h.last_state("release_session") == "unknown").await;
    assert_eq!(h.phase(), "releasing");
    assert!(h.rt.user_stop(S).unwrap());
    eventually_sync("released", || h.phase() == "released").await;
    assert_eq!(h.count("recover"), 1);
    h.rt.prompt(S, "next", "user", &[]).unwrap();
    eventually_sync("the turn", || h.count("start_turn") == 1).await;
    assert_eq!(
        h.count("release_session"),
        1,
        "the target is never sent again"
    );
    assert_eq!(h.count("open_session"), 2);
    h.finish_last().await;
}

/// Review of B4 with N1-8: on a handoff the old session's release comes back unknown and Stop
/// retires it. Nothing proves the old harness gone from the shared worktree, so it is asked to let
/// go again under a new id and the successor, told why it waits, opens after that one (not never,
/// and not beside the old harness).
#[tokio::test]
async fn retiring_an_unknown_release_keeps_the_successor_waiting() {
    let h = hub();
    h.rt.bind(&on_the_item(S)).unwrap();
    h.one_turn("hello").await;
    h.node.script_once("release_session", Scripted::Unknown);
    let op = h.hand_off();
    eventually_sync("unknown", || h.state_of(&op) == "unknown").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.count("prepare_workspace"), 1, "the successor waits");
    assert!(h.rt.user_stop(S).unwrap());
    eventually_sync("recover", || h.count("recover") == 1).await;
    assert_eq!(h.sent(&op), 1);
    assert_eq!(h.count("start_turn"), 1);
    assert_eq!(h.phase_of(S2), "opening");
    assert_eq!(
        node_checks::release_command_count_for_session(&h.store, &S).unwrap(),
        1
    );
}

#[tokio::test]
async fn stop_retires_an_unknown_configure_and_the_reopen_carries_the_change() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.node.script_once("configure_session", Scripted::Unknown);
    assert_eq!(h.mode(PermissionMode::FullAccess), Configured::Sent);
    eventually_sync("unknown", || h.cfg_states() == ["unknown"]).await;
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    assert!(h.rt.user_stop(S).unwrap());
    eventually_sync("the queued turn", || h.count("start_turn") == 1).await;
    assert_eq!(h.count("recover"), 1);
    assert_eq!(
        h.count("configure_session"),
        1,
        "the target is never sent again"
    );
    // the target's end comes on the Node's event stream, not with the recover's answer that
    // reopened the session: it may be applied after the queued turn started
    eventually_sync("the target's end applied", || {
        h.cfg_states() == ["finished"]
    })
    .await;
    assert_eq!(h.count("open_session"), 2);
    assert_eq!(
        h.last_mode(),
        "full_access",
        "the change goes with the reopen"
    );
    h.finish_last().await;
}

#[tokio::test]
async fn stop_retires_an_unknown_prepare_and_rejects_the_dependent_open() {
    let h = hub();
    h.node.script_once("prepare_workspace", Scripted::Unknown);
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("unknown", || {
        h.state_of(&format!("prepare:{S}:r0")) == "unknown"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.count("open_session"), 0, "the open waits on its prepare");
    assert!(h.rt.user_stop(S).unwrap());
    eventually_sync("dependent open rejected", || {
        h.state_of(&format!("open:{S}:r0")) == "rejected"
    })
    .await;
    assert_eq!(h.count("recover"), 1);
    assert_eq!(h.sent(&format!("prepare:{S}:r0")), 1);
    assert_eq!(h.planned("prepare_workspace"), 1);
    assert_eq!(h.count("open_session"), 0);
    assert_eq!(h.planned("start_turn"), 0);
    assert_eq!(h.queued(), 1);
}

#[tokio::test]
async fn an_unsupported_recover_keeps_the_session_held_and_the_next_stop_asks_again() {
    let h = hub();
    h.node.script_once("open_session", Scripted::Unknown);
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("unknown", || {
        h.state_of(&format!("open:{S}:r0")) == "unknown"
    })
    .await;
    h.node.refuse(
        "recover",
        Some(Error::new(Code::Unsupported, "scripted refusal")),
    );
    assert!(h.rt.user_stop(S).unwrap());
    eventually_sync("refused", || h.last_state("recover") == "rejected").await;
    assert_eq!(h.systems("需要人工核验 Node 状态"), 1);
    assert_eq!(h.phase(), "opening", "still held");
    assert!(h.rt.is_busy(S));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.planned("recover"), 1, "nothing asks again on its own");
    assert_eq!(h.count("start_turn"), 0);

    h.node.refuse("recover", None);
    assert!(h.rt.user_stop(S).unwrap());
    assert_eq!(h.planned("recover"), 2);
    let second = node_checks::latest_command_operation_id_by_method(&h.store, "recover").unwrap();
    assert_eq!(second, format!("recover:open:{S}:r0:r1"));
    eventually_sync("recover finished", || h.last_state("recover") == "finished").await;
    assert_eq!(h.sent(&format!("open:{S}:r0")), 1);
    assert_eq!(h.planned("start_turn"), 0);
    assert_eq!(h.queued(), 1);
}

#[tokio::test]
async fn stop_retires_an_unknown_abandon_without_arming_another() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("running", || {
        node_checks::attempt_count_by_state(&h.store, "running").unwrap() == 1
    })
    .await;
    let (_, op) = h
        .node
        .log()
        .into_iter()
        .find(|(m, _)| *m == "start_turn")
        .unwrap();
    let exec = h.attempts()[0].clone();
    h.node.lose_track(&exec).unwrap();
    h.node
        .emit(
            Subject::Operation {
                operation: op.clone(),
            },
            EventBody::OperationChanged {
                receipt: h.node.receipt(&op).unwrap(),
            },
        )
        .await
        .unwrap();
    eventually_sync("unknown", || {
        node_checks::attempt_state(&h.store).unwrap() == "unknown"
    })
    .await;
    let a: String = node_checks::attempt_attempt_id(&h.store).unwrap();
    h.node.script_once("abandon", Scripted::Unknown);
    assert!(h.rt.user_stop(S).unwrap());
    eventually_sync("abandon unknown", || {
        h.state_of(&format!("abandon:{a}:r0")) == "unknown"
    })
    .await;

    // the abandon nobody can tell the end of is retired first, nothing else goes
    assert!(h.rt.user_stop(S).unwrap());
    assert_eq!(h.recover_target(), format!("abandon:{a}:r0"));
    eventually_sync("recovered", || h.last_state("recover") == "finished").await;
    assert_eq!(h.planned("abandon"), 1);
    assert_eq!(h.systems("已撤回结果未知的放弃操作"), 1);
    assert_eq!(
        node_checks::attempt_state(&h.store).unwrap(),
        "unknown",
        "the attempt stays unknown"
    );
    assert!(h.rt.is_busy(S));

    assert!(h.rt.user_stop(S).unwrap());
    assert_eq!(h.planned("abandon"), 1);
    assert_eq!(h.planned("recover"), 1);
    assert_eq!(h.sent(&format!("abandon:{a}:r0")), 1);
    assert!(h.rt.is_uncertain(S));
}

#[tokio::test]
async fn stop_retires_an_unknown_answer_and_leaves_its_attempt_alone() {
    let h = hub();
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("started", || h.methods().contains(&"start_turn")).await;
    let exec = h.attempts()[0].clone();
    h.node
        .ask_permission(perm("p1", exec.clone(), "git push"))
        .await
        .unwrap();
    eventually_sync("card", || {
        node_checks::decision_count_tool_call_open(&h.store).unwrap() == 1
    })
    .await;
    let d: String = node_checks::decision_id_by_subject_type(&h.store, "tool_call").unwrap();
    h.node.script_once("resolve_permission", Scripted::Unknown);
    assert!(
        h.rt.answer_permission(steve_core::PermissionAnswer::resolve(
            &d,
            1,
            "owner",
            "allow_once",
            ""
        ))
        .unwrap()
    );
    eventually_sync("answer unknown", || {
        h.state_of(&format!("answer:{d}:r0")) == "unknown"
    })
    .await;
    h.finish_last().await;
    let completion: String = node_checks::attempt_completion(&h.store).unwrap();

    assert!(h.rt.user_stop(S).unwrap());
    eventually_sync("recovered", || h.last_state("recover") == "finished").await;
    assert_eq!(h.recover_target(), format!("answer:{d}:r0"));
    assert_eq!(h.systems("已撤回结果未知的授权回复"), 1);
    let card: String = node_checks::decision_status_by_id(&h.store, &d).unwrap();
    assert_ne!(card, "open", "the card is closed");
    assert_eq!(
        node_checks::attempt_completion(&h.store).unwrap(),
        completion,
        "the attempt is unchanged"
    );
    assert_eq!(
        h.count("resolve_permission"),
        1,
        "the target is never sent again"
    );
    assert!(h.rt.user_stop(S).is_ok_and(|x| !x), "nothing left to stop");
}

#[tokio::test]
async fn a_target_end_pushed_before_the_recover_answer_is_merged_waits_for_the_recover() {
    let h = hub();
    h.node.script_once("open_session", Scripted::Unknown);
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("unknown", || {
        h.state_of(&format!("open:{S}:r0")) == "unknown"
    })
    .await;
    // the Node retires the target and pushes its end, the recover's own answer is lost: the
    // target's end is applied while the recover is still pending here (maybe sent)
    h.node.script_once("recover", Scripted::DropReply);
    assert!(h.rt.user_stop(S).unwrap());
    eventually_sync("the target's end applied", || {
        h.state_of(&format!("open:{S}:r0")) == "finished"
    })
    .await;
    assert_eq!(
        h.last_state("recover"),
        "pending",
        "its answer not merged yet"
    );
    assert_eq!(h.phase(), "opening", "not taken as a failed open");
    assert_eq!(h.count("start_turn"), 0);
    eventually_sync("recover receipt", || h.last_state("recover") == "finished").await;
    assert_eq!(h.planned("recover"), 1);
    assert_eq!(h.systems("不算成功"), 1);
    assert_eq!(h.planned("open_session"), 1);
    assert_eq!(h.planned("start_turn"), 0);
    assert_eq!(h.queued(), 1);
}

#[tokio::test]
async fn a_lifecycle_cancel_never_retires_an_unknown_prepare() {
    let h = hub();
    h.node.script_once("prepare_workspace", Scripted::Unknown);
    h.bind();
    h.rt.prompt(S, "hello", "user", &[]).unwrap();
    eventually_sync("unknown", || {
        h.state_of(&format!("prepare:{S}:r0")) == "unknown"
    })
    .await;
    // an item cancelled, done or paused cancels its session: nothing to cancel, nothing retired
    assert!(!h.rt.cancel(S).unwrap());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.planned("recover"), 0);
    assert_eq!(h.planned("prepare_workspace"), 1, "nothing prepared again");
    assert_eq!(
        h.state_of(&format!("open:{S}:r0")),
        "pending",
        "the open still waits on its prepare"
    );
    assert_eq!(h.systems("已撤回"), 0);
}

/// The principal's own variables on this Node (`node_env`) go with the open, and only theirs:
/// the Node's owner, alone in the workspace, on an item they asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_open_carries_the_principals_variables_on_this_node() {
    let h = hub();
    steve_store::testkit::hub::mutations::seed_users_item_id_i1_id_s1(&h.store).unwrap();
    h.bind();
    let request: String = node_checks::command_request_by_method(&h.store, "open_session").unwrap();
    let v: serde_json::Value = serde_json::from_str(&request).unwrap();
    assert_eq!(
        v["body"]["env"],
        serde_json::json!([["NPM_TOKEN", "tok"]]),
        "{v}"
    );
}

/// With `STEVE_PRINCIPAL_STATE=on` a new session gets its principal's own harness directory on
/// the Node, recorded on the session; only the Node's owner starts from their own settings there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_session_gets_its_principals_own_harness_directory() {
    for (node_owner, imports) in [("u", true), ("someone-else", false)] {
        let h = hub();
        fixtures::seed_principal_session(&h.store, node_owner).unwrap();
        h.rt.set_principal_state(true);
        h.bind();
        let request: String =
            node_checks::command_request_by_method(&h.store, "open_session").unwrap();
        let v: serde_json::Value = serde_json::from_str(&request).unwrap();
        let state = &v["body"]["state"];
        let dir = state["dir"].as_str().unwrap().to_string();
        assert_eq!(dir.split('/').count(), 4, "{dir}");
        assert!(
            dir.starts_with("default-") && dir.contains("/u-") && dir.contains("/dev-"),
            "{dir}"
        );
        assert_eq!(state["import_owner"], imports, "{v}");
        let recorded: String = node_checks::binding_state_dir_by_session(&h.store, "s1").unwrap();
        assert_eq!(recorded, dir);
    }
}

#[tokio::test]
async fn saved_capacity_queues_and_increasing_it_dispatches_the_same_turn() {
    let h = hub();
    steve_store::testkit::hub::node_fixtures::seed_nodes_and_sessions(&h.store).unwrap();
    h.bind();
    h.rt.prompt(S, "first", "user", &[]).unwrap();
    eventually_sync("first active", || {
        h.count("start_turn") == 1 && h.phase() == "active"
    })
    .await;
    h.rt.bind(&Binding {
        session: "s2".into(),
        resource: "item:s2".into(),
        prepare: PrepareKind::Scratch,
        choice: build::choice(),
        policy: build::policy(),
    })
    .unwrap();
    h.rt.prompt("s2", "second", "user", &[]).unwrap();
    eventually_sync("capacity queued", || {
        node_checks::command_count_by_method(&h.store, "start_turn").unwrap() == 2
    })
    .await;
    eventually_sync("capacity reason projected", || {
        h.store
            .read(|r| steve_store::runtime::sessions_waiting_for_room(r))
            .unwrap()
            .len()
            == 1
    })
    .await;
    assert_eq!(h.count("start_turn"), 1);
    let queued: String = node_checks::command_operation_id_start_turn_pending(&h.store).unwrap();
    assert_eq!(
        node_checks::command_lease_generation_start_turn_pending_for_selected_row(&h.store)
            .unwrap(),
        0,
        "never sent while full"
    );
    assert_eq!(
        h.node.probe(false).await.unwrap().capacity.sessions,
        1,
        "actual limiter follows saved value"
    );
    h.store
        .write::<_, StoreError>(|tx| {
            assert!(steve_store::nodes::set_max_sessions(tx, "n1", "u", 2)?);
            Ok(())
        })
        .unwrap();
    eventually_sync("second dispatched", || h.count("start_turn") == 2).await;
    assert_eq!(h.node.probe(false).await.unwrap().capacity.sessions, 2);
    assert!(
        h.node
            .log()
            .iter()
            .any(|(m, op)| *m == "start_turn" && op.as_str() == queued)
    );
    eventually_sync("capacity wait cleared", || {
        h.store
            .read(|r| steve_store::runtime::sessions_waiting_for_room(r))
            .unwrap()
            .is_empty()
    })
    .await;
    assert_eq!(
        node_checks::attempt_count(&h.store).unwrap(),
        2,
        "no new retry attempt"
    );
    // Cancel remains dispatchable even though every slot is occupied.
    assert!(h.rt.cancel("s2").unwrap());
    eventually_sync("cancel reached Node", || h.count("cancel") == 1).await;
    for exec in h.attempts() {
        let _ = h.node.finish(&exec, build::done()).await;
    }
}

#[tokio::test]
async fn accounting_vectors_cross_node_admission_and_the_shared_gateway_boundary() {
    #[derive(serde::Deserialize)]
    struct Case {
        name: String,
        fallback_model: String,
        reports: Vec<UsageReport>,
        tokens: Tokens,
        cost_usd: Option<f64>,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!(
        "../../steve-node-api/tests/fixtures/accounting.json"
    ))
    .unwrap();
    for c in cases {
        let h = hub();
        h.bind();
        h.rt.prompt(S, "accounting vector", "user", &[]).unwrap();
        // The command log precedes stream delivery. The real Node's stream sender
        // preserves order, so wait for the fake Node's start to be durable before
        // sending a separate usage batch on the same stream.
        eventually_sync(
            steve_runtime::testkit::on_timeout(|| async {
                format!(
                    "{}: start committed (phase {}, {} events unacked)",
                    c.name,
                    h.phase(),
                    h.node.unacked()
                )
            }),
            || {
                h.methods().contains(&"start_turn")
                    && h.node.unacked() == 0
                    && h.phase() == "active"
            },
        )
        .await;
        let exec = h.attempts()[0].clone();
        let mut seen = std::collections::HashSet::new();
        for r in &c.reports {
            h.node
                .emit(
                    Subject::Execution(exec.clone()),
                    EventBody::Usage { report: r.clone() },
                )
                .await
                .unwrap();
            if r.scope != UsageScope::Background {
                seen.insert(r.report_id.clone());
            }
            eventually_sync("durable report", || {
                node_checks::usage_reports_count(&h.store).unwrap() == seen.len() as i64
            })
            .await;
        }
        let tried = steve_core::gateway::Tried::of(
            Ok(("ok".into(), None)),
            steve_core::gateway::merged_usage(c.reports, &c.fallback_model),
        );
        let totals = node_checks::usage_token_totals(&h.store).unwrap();
        for ((column, want), got) in [
            ("input", c.tokens.input),
            ("output", c.tokens.output),
            ("cache_read", c.tokens.cache_read),
            ("cache_write", c.tokens.cache_write),
        ]
        .into_iter()
        .zip(totals)
        {
            assert_eq!(got, want.map(|v| v as i64), "{} {column}", c.name);
        }
        let cost = node_checks::usage_records_sum_cost_reported(&h.store).unwrap();
        assert_eq!(cost, c.cost_usd, "{} ledger cost", c.name);
        assert_eq!(
            cost,
            tried
                .usage
                .iter()
                .filter_map(|u| u.cost_reported)
                .reduce(|a, b| a + b),
            "{} gateway cost",
            c.name
        );
        h.node.finish(&exec, build::done()).await.unwrap();
        eventually_sync("settled", || !h.ends().is_empty()).await;
        assert_eq!(
            node_checks::usage_records_sum_cost_reported(&h.store).unwrap(),
            cost,
            "{} end replay",
            c.name
        );
    }
}

/// A startup failure survives a runtime restart. If an owner retries and it fails again,
/// one new card represents that failure while the previous answer remains recorded.
#[tokio::test]
async fn startup_failure_holds_the_queue_and_keeps_the_previous_answer() {
    let h = hub();
    h.node.refuse_next(
        "open_session",
        Error::new(Code::Invalid, "unsupported effort"),
    );
    h.bind();
    h.rt.prompt(S, "initial task", "steve", &[]).unwrap();
    eventually_sync("blocked startup", || {
        h.phase() == "released" && !h.ends().is_empty()
    })
    .await;
    assert_eq!(h.store.sessions().get(S).unwrap().unwrap().status, "error");
    let card: String = node_checks::decision_id_by_subject_type(&h.store, "session_start").unwrap();
    assert_eq!(node_checks::queued_count(&h.store).unwrap(), 1);
    for _ in 0..5 {
        assert_eq!(h.rt.flush(S, None).unwrap(), Planned::Held);
    }
    assert_eq!(
        node_checks::command_count_by_method(&h.store, "open_session").unwrap(),
        1
    );
    assert_eq!(h.count("start_turn"), 0);
    assert_eq!(node_checks::decision_count(&h.store).unwrap(), 1);
    // A fresh coordinator reads the same durable stop without being started or contacting a Node.
    let restarted = NodeRuntime::new(h.store.clone(), h.node.clone(), h.ends.clone());
    assert_eq!(restarted.flush(S, None).unwrap(), Planned::Held);
    h.store
        .decisions()
        .resolve(
            &card,
            &serde_json::json!({"choice":"retry"}),
            steve_store::decision_repo::DecisionChange::Resolve,
            None,
        )
        .unwrap();
    h.node.refuse_next(
        "open_session",
        Error::new(Code::Invalid, "unsupported effort"),
    );
    h.rt.retry_open(S, &build::choice()).unwrap();
    eventually_sync("retry failed", || {
        node_checks::command_count_by_method(&h.store, "open_session").unwrap() == 2
            && h.phase() == "released"
    })
    .await;
    assert_eq!(node_checks::decision_count(&h.store).unwrap(), 2);
    assert_eq!(
        h.store.decisions().get(&card).unwrap().unwrap().status,
        steve_types::DecisionStatus::Resolved
    );
    let open = h.store.decisions().open(steve_store::WS).unwrap();
    assert_eq!(open.len(), 1);
    assert_ne!(open[0].id, card);
    assert_eq!(open[0].subject_type, "session_start");
    h.rt.retry_open(S, &build::choice()).unwrap();
    eventually_sync("retry started the queued task", || {
        h.count("start_turn") == 1
    })
    .await;
    assert_eq!(node_checks::queued_count(&h.store).unwrap(), 0);
    assert!(h.store.sessions().stop(S).unwrap().is_none());
}

/// ST-174: queues on ended sessions must never reopen the old harness, including when
/// a handoff races an in-flight failure. Queueing and explicit retry cannot bypass retirement.
#[tokio::test]
async fn startup_handoff_discards_queued_input_and_never_reopens_the_ended_session() {
    let h = hub();
    h.node
        .refuse_next("open_session", Error::new(Code::Invalid, "bad model"));
    h.rt.bind(&on_the_item(S)).unwrap();
    h.rt.prompt(S, "initial task", "steve", &[]).unwrap();
    eventually_sync("failure", || {
        h.phase() == "released" && !h.ends().is_empty()
    })
    .await;
    assert_eq!(
        node_checks::decision_count_by_subject_type(&h.store, "session_start").unwrap(),
        1
    );
    h.store
        .sessions()
        .patch(
            S,
            &steve_store::SessionPatch {
                status: Some("ended".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(h.rt.release(S).unwrap(), Release::Gone);
    steve_store::testkit::hub::node_fixtures::seed_starting_session(&h.store, &S2).unwrap();
    h.rt.bind(&on_the_item(S2)).unwrap();
    h.rt.prompt(S2, "successor protocol", "steve", &[]).unwrap();
    eventually_sync("successor", || h.count("start_turn") == 1).await;
    assert!(h.store.queued().list(S).unwrap().is_empty());
    assert_eq!(
        node_checks::decision_count_by_subject_type(&h.store, "session_start").unwrap(),
        1
    );
    assert_eq!(
        node_checks::decision_count_session_start_open(&h.store).unwrap(),
        0
    );
    assert!(h.rt.prompt(S, "late", "user", &[]).is_err());
    assert!(h.rt.retry_open(S, &build::choice()).is_err());
    // Inject a queue left by an older build; reconciliation/flush repairs it without opening.
    steve_store::testkit::hub::node_fixtures::seed_queued(&h.store, &S).unwrap();
    for _ in 0..5 {
        assert_eq!(h.rt.flush(S, None).unwrap(), Planned::Held);
    }
    assert!(h.store.queued().list(S).unwrap().is_empty());
    assert_eq!(
        node_checks::command_count_open_session(&h.store).unwrap(),
        1
    );
}

#[tokio::test]
async fn startup_preflight_uses_the_actual_node_offer_and_preserves_defaults() {
    let h = hub();
    let mut caps = h.node.probe(false).await.unwrap().harnesses;
    let cap = &mut caps[0];
    cap.adapter = Some(AdapterInfo {
        title: "Fixture".into(),
        builtin: false,
        status: AdapterStatus::Ready,
        version: None,
        load_session: true,
        list_sessions: false,
        mcp_http: true,
        embedded_context: false,
        auth: vec![],
        install_hint: None,
        system_prompt: false,
        resume_command: None,
        fork_command: None,
        error: None,
        session_error: None,
        session_auth_required: None,
        execution_modes: None,
        capabilities: None,
        missing_command: None,
        minimum_cli_version: None,
        cli_requirement_met: None,
        session: Some(AdapterOffer {
            modes: vec![PermissionMode::Ask],
            models: vec![],
            default_model: None,
            efforts: vec![],
            variant_models: vec![],
        }),
    });
    h.node.set_harnesses(caps);
    h.bind(); // build::choice names a model, while this Node only offers its default.
    h.rt.prompt(S, "task", "steve", &[]).unwrap();
    eventually_sync("preflight blocked", || {
        h.phase() == "released" && !h.ends().is_empty()
    })
    .await;
    assert_eq!(
        h.count("open_session"),
        0,
        "incompatible selection never reaches the harness"
    );
    let mut default = build::choice();
    default.model = None;
    h.rt.retry_open(S, &default).unwrap();
    eventually_sync("default starts", || h.count("start_turn") == 1).await;
    assert_eq!(h.count("open_session"), 1);
}

#[tokio::test]
async fn native_fallback_never_allows_and_only_the_declared_owner_route_asks() {
    use steve_harness_spec::NativeApprovalFallback;
    use steve_store::statistics::{ReportScope, approval};
    for fallback in [
        NativeApprovalFallback::AskOwner,
        NativeApprovalFallback::Reject,
    ] {
        let h = hub();
        *h.ends.3.lock().unwrap() = Some(fallback);
        h.bind();
        h.ready().await;
        assert_eq!(
            h.rt.mode_state(S).unwrap().unwrap().applied.as_deref(),
            Some("auto")
        );
        let exec = h.running("hello").await;
        h.node
            .ask_permission(perm("native-fallback", exec, "write fixture"))
            .await
            .unwrap();
        eventually_sync("permission recorded", || h.cards().len() == 1).await;
        let d = &h.cards()[0];
        let result = if fallback == NativeApprovalFallback::Reject {
            eventually_sync("native fallback rejected", || h.perm_state(d) == "applied").await;
            assert_eq!(h.status(d), "expired", "never waits for the owner");
            assert_eq!(h.commands("resolve_permission"), 1);
            let operation =
                node_checks::command_operation_id_by_method(&h.store, "resolve_permission")
                    .unwrap();
            let choice = node_checks::command_decision_by_operation(&h.store, &operation).unwrap();
            assert_eq!(choice, "reject");
            "rejected"
        } else {
            assert_eq!(h.status(d), "open");
            assert_eq!(h.commands("resolve_permission"), 0);
            "pending"
        };
        let stats = h
            .store
            .read(|r| {
                approval::report(
                    r,
                    ReportScope {
                        ws: "default",
                        lo: 0,
                        hi: i64::MAX,
                        project: None,
                        bot: None,
                    },
                )
            })
            .unwrap();
        assert_eq!((stats.sessions, stats.turns, stats.permissions), (1, 1, 1));
        assert_eq!(stats.permissions_by_resolver["harness_native"][result], 1);
    }
}

/// Legacy Nodes (without Node-side byte-budgeted snapshot paging) can exceed `MAX_FRAME` when
/// asked for `SNAPSHOT_PAGE_LIMIT_DEFAULT` (200) ~1.5 KB entries at once. Over the real wire
/// framing (`Conn`/`NodeServer`/`RemoteNode`), `read_snapshot` and `NodeRuntime::reconcile` must
/// observe `Code::Exhausted`, halve the page limit automatically, retrieve every entry, and
/// complete reconciliation so new sessions open normally.
#[tokio::test]
async fn reconcile_halves_snapshot_page_limit_for_legacy_200_entry_node() {
    use steve_hub::wire::node_runtime::{SNAPSHOT_PAGE_LIMIT_DEFAULT, read_snapshot};
    use steve_node_wire::{Conn, ConnOptions, NodeServer, RemoteNode, ServeHub};

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("steve.sqlite3"), FnPublisher(|_| {})).unwrap();
    store.ensure_workspace().unwrap();
    fixtures::seed_sessions(&store, &S).unwrap();

    // Seed a legacy count-paged FakeNode with 200 finished exec ops (~1.5 KB each -> ~300 KB total
    // > MAX_FRAME = 294,912 B; 100 entries -> ~150 KB < MAX_FRAME).
    let fake = FakeNode::new("legacy_local");
    let prep = fake
        .prepare_workspace(build::cmd(
            "op_prep_legacy",
            Prepare {
                resource: "item:legacy".into(),
                kind: PrepareKind::Scratch,
            },
        ))
        .await
        .unwrap();
    let ws = match prep.state {
        Observed::Finished {
            result: Some(OperationResult::Workspace(v)),
            ..
        } => v.workspace,
        other => panic!("expected workspace prepare result, got {other:?}"),
    };
    let payload = "x".repeat(1_350);
    for i in 0..200 {
        fake.answer_exec(ExecResult {
            exit_code: Some(0),
            stdout: payload.clone(),
            stderr: String::new(),
            truncated: false,
        });
        fake.exec(build::cmd(
            &format!("op_legacy_{i:04}"),
            ExecSpec {
                workspace: ws.clone(),
                command: "echo ok".into(),
                cwd: None,
                policy: build::policy(),
                limits: build::limits(),
                env: vec![],
                secrets: vec![],
                unsandboxed: false,
                env_mode: ExecEnvMode::Inherit,
            },
        ))
        .await
        .unwrap();
    }
    // Sanity check: a single 200-entry page indeed overflows MAX_FRAME over the wire.
    let single_page_size = serde_json::to_vec(
        &fake
            .snapshot(PageRequest {
                cursor: None,
                limit: SNAPSHOT_PAGE_LIMIT_DEFAULT,
            })
            .await
            .unwrap(),
    )
    .unwrap()
    .len();
    assert!(
        single_page_size > MAX_FRAME,
        "200x1.5KB fixture ({single_page_size} B) must exceed MAX_FRAME ({MAX_FRAME} B)"
    );
    let baseline_requests = fake.snapshot_requests().len();

    // Wire FakeNode through real steve-node-wire framing so MAX_FRAME returns Code::Exhausted.
    let (h_end, n_end) = steve_node_wire::testkit::pair();
    let hub_sink = Arc::new(steve_node_api::testkit::RecordingSink::default());
    struct NoopTools;
    #[async_trait::async_trait]
    impl HubTools for NoopTools {
        async fn catalog(&self, _: ExecutionRef) -> ApiResult<Catalog> {
            Ok(Catalog {
                revision: Revision::new("c1").unwrap(),
                tools: vec![],
            })
        }
        async fn session_catalog(&self, _: SessionId) -> ApiResult<Catalog> {
            Ok(Catalog {
                revision: Revision::new("c1").unwrap(),
                tools: vec![],
            })
        }
        async fn call(&self, _: ToolCall) -> ApiResult<ToolResult> {
            Err(Error::new(Code::Unsupported, "unused"))
        }
        async fn call_status(&self, _: ToolKey) -> ApiResult<ToolResult> {
            Err(Error::new(Code::Unsupported, "unused"))
        }
        async fn cancel_call(&self, _: ToolKey) -> ApiResult<ToolResult> {
            Err(Error::new(Code::Unsupported, "unused"))
        }
    }
    let hub_conn = Conn::spawn(
        h_end.sink,
        h_end.stream,
        1,
        Arc::new(ServeHub {
            sink: hub_sink,
            tools: Arc::new(NoopTools),
            files: None,
            secrets: None,
        }),
        ConnOptions {
            side: "h",
            ..Default::default()
        },
    );
    let _node_conn = Conn::spawn(
        n_end.sink,
        n_end.stream,
        1,
        NodeServer::new(fake.clone()),
        ConnOptions {
            side: "n",
            ..Default::default()
        },
    );
    let remote = RemoteNode::new(fake.id().clone());
    remote.attach(hub_conn, false);

    // 1. Direct read_snapshot retrieves all 201 entries after halving 200 -> 100.
    let snap = read_snapshot(remote.as_ref(), SNAPSHOT_PAGE_LIMIT_DEFAULT)
        .await
        .unwrap();
    assert_eq!(snap.entries.len(), 201);
    let after_read = fake.snapshot_requests();
    let read_limits: Vec<u32> = after_read[baseline_requests..]
        .iter()
        .map(|r| r.limit)
        .collect();
    assert_eq!(
        read_limits[..3],
        [
            SNAPSHOT_PAGE_LIMIT_DEFAULT,
            SNAPSHOT_PAGE_LIMIT_DEFAULT / 2,
            SNAPSHOT_PAGE_LIMIT_DEFAULT / 2
        ],
        "expected initial 200 to halve to 100 and continue paging: {read_limits:?}"
    );
    assert!(after_read[baseline_requests].cursor.is_none());
    assert!(after_read[baseline_requests + 1].cursor.is_none());
    assert!(after_read[baseline_requests + 2].cursor.is_some());

    // 2. NodeRuntime::reconcile succeeds over the same link and unblocks opening a new session.
    let ends = Arc::new(Ends::default());
    let rt = NodeRuntime::new(store.clone(), remote.clone(), ends);
    fake.connect(Arc::new(Sink(Arc::downgrade(&rt))));
    let before_reconcile = fake.snapshot_requests().len();
    rt.reconcile().await.unwrap();
    let reconcile_limits: Vec<u32> = fake.snapshot_requests()[before_reconcile..]
        .iter()
        .map(|r| r.limit)
        .collect();
    assert_eq!(reconcile_limits[0], SNAPSHOT_PAGE_LIMIT_DEFAULT);
    assert_eq!(reconcile_limits[1], SNAPSHOT_PAGE_LIMIT_DEFAULT / 2);

    rt.bind(&Binding {
        session: S.into(),
        resource: format!("item:{S}"),
        prepare: PrepareKind::Scratch,
        choice: build::choice(),
        policy: build::policy(),
    })
    .unwrap();
    rt.start();
    eventually_sync("reconciled and opened session s1", || {
        rt.is_reconciled()
            && node_checks::binding_phase_by_session(&store, &S).unwrap_or_default() == "ready"
    })
    .await;
}

#[tokio::test]
async fn cancel_after_prompt_on_unsent_start_turn_still_delivers_both_prompts_in_order() {
    let h = hub();
    h.bind();
    h.ready().await;
    h.node.refuse(
        "start_turn",
        Some(Error::later(Code::Busy, "hold start_turn")),
    );
    h.rt.prompt(S, "one", "user", &[]).unwrap();
    let start_op = node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap();
    eventually_sync("refused before acceptance", || {
        node_checks::command_lease_generation_by_method(&h.store, "start_turn").unwrap() >= 1
    })
    .await;

    assert_eq!(h.rt.prompt(S, "two", "user", &[]).unwrap(), Planned::Busy);
    assert!(h.rt.cancel_after_prompt(S).unwrap());
    assert_eq!(
        h.cmd_state(&start_op),
        "pending",
        "AfterPrompt must not cancel an unsent start_turn locally"
    );
    assert_eq!(h.commands("cancel"), 0);

    h.node.refuse("start_turn", None);
    eventually_sync("cancel sent with AfterPrompt", || h.count("cancel") == 1).await;
    let op_id = OperationId::try_from(start_op).unwrap();
    assert_eq!(h.node.cancel_mode(&op_id), Some(CancelMode::AfterPrompt));
    assert_eq!(h.turn_texts(), ["one"]);

    let first = h.attempts()[0].clone();
    let mut cancelled = build::done();
    cancelled.outcome = Outcome::Cancelled;
    h.node.finish(&first, cancelled).await.unwrap();
    eventually_sync("second turn starts", || h.count("start_turn") == 2).await;
    assert_eq!(h.turn_texts(), ["one", "two"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn immediate_cancel_upgrades_pending_after_prompt_cancel() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use steve_node_api::testkit::Point;

    // Part 1: unsent start_turn stays pending under AfterPrompt preserving Node send backoff, then Immediate settles it locally.
    let h1 = clocked_hub();
    h1.bind();
    h1.ready().await;
    h1.node
        .refuse("start_turn", Some(Error::later(Code::Busy, "hold")));
    h1.rt.prompt(S, "one", "user", &[]).unwrap();
    let op_a = node_checks::command_operation_id_by_method(&h1.store, "start_turn").unwrap();
    eventually_sync("refused once with send backoff", || {
        node_checks::command_lease_generation_by_method(&h1.store, "start_turn").unwrap() >= 1
            && node_checks::command_retry_at_by_operation(&h1.store, &op_a).unwrap()
                > h1.clock().now()
            && h1.cmd_state(&op_a) == "pending"
    })
    .await;
    let retry_before = node_checks::command_retry_at_by_operation(&h1.store, &op_a).unwrap();
    assert!(retry_before > h1.clock().now());
    assert!(h1.rt.cancel_after_prompt(S).unwrap());
    assert_eq!(
        node_checks::command_retry_at_by_operation(&h1.store, &op_a).unwrap(),
        retry_before,
        "AfterPrompt must preserve Node Busy send-level backoff"
    );
    assert_eq!(h1.cmd_state(&op_a), "pending");
    assert!(h1.rt.cancel(S).unwrap());
    assert_eq!(h1.cmd_state(&op_a), "rejected");
    assert_eq!(h1.commands("cancel"), 0);
    h1.node.refuse("start_turn", None);
    eventually_sync("unsent turn ended", || !h1.ends().is_empty()).await;

    // Part 2: Immediate arriving while AfterPrompt cancel r0 is unsettled triggers r1 once r0 finishes.
    let h2 = hub();
    h2.bind();
    let exec = h2.running("two").await;
    let op_b =
        node_checks::attempt_operation_id_by_attempt(&h2.store, exec.attempt().as_str()).unwrap();
    let op_b_id = OperationId::try_from(op_b).unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let gate_hook = gate.clone();
    let held_once = AtomicBool::new(false);
    h2.node.set_hook(move |point| {
        if matches!(point, Point::BeforeAccept("cancel")) && !held_once.swap(true, Ordering::SeqCst)
        {
            let _ = entered_tx.send(());
            let (lock, cv) = &*gate_hook;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
        }
    });

    assert!(h2.rt.cancel_after_prompt(S).unwrap());
    tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
        .await
        .unwrap();

    // r0 is currently in BeforeAccept("cancel") so Intent::Cancel is Unsettled.
    assert!(h2.rt.cancel(S).unwrap());
    assert_eq!(h2.commands("cancel"), 1);

    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    eventually_sync("upgraded Immediate cancel dispatched", || {
        h2.commands("cancel") == 2 && h2.count("cancel") == 2
    })
    .await;
    assert_eq!(h2.node.cancel_mode(&op_b_id), Some(CancelMode::Immediate));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_not_open_reopen_under_after_prompt_carries_after_prompt_to_replacement_attempt() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use steve_node_api::testkit::Point;

    // 1) AfterPrompt during pre-accept SessionNotOpen reopens, starts replacement attempt,
    //    and sends Cancel { mode: AfterPrompt } on the replacement attempt instead of dropping.
    let h = hub();
    h.bind();
    h.one_turn("hello").await;
    h.node.restart();
    assert_eq!(h.phase(), "ready");

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let gate_hook = gate.clone();
    let held_once = AtomicBool::new(false);
    h.node.set_hook(move |point| {
        if matches!(point, Point::BeforeAccept("start_turn"))
            && !held_once.swap(true, Ordering::SeqCst)
        {
            let _ = entered_tx.send(());
            let (lock, cv) = &*gate_hook;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
        }
    });

    h.rt.prompt(S, "again", "user", &[]).unwrap();
    tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
        .await
        .unwrap();
    assert!(h.rt.cancel_after_prompt(S).unwrap());

    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    eventually_sync(
        "reopened and replacement start_turn + AfterPrompt cancel sent",
        || h.count("open_session") == 2 && h.count("start_turn") == 2 && h.count("cancel") == 1,
    )
    .await;
    let turns: i64 = node_checks::attempt_distinct_turn_id_count(&h.store).unwrap();
    assert_eq!(turns, 2, "replacement attempt must belong to the same turn");
    assert!(h.prompt_of(2).contains("again"));
    let op2 = node_checks::latest_command_operation_id_by_method(&h.store, "start_turn").unwrap();
    assert_eq!(
        h.node.cancel_mode(&OperationId::try_from(op2).unwrap()),
        Some(CancelMode::AfterPrompt)
    );
    let exec2 = h.attempts()[2].clone();
    let mut cancelled = build::done();
    cancelled.outcome = Outcome::Cancelled;
    cancelled.stop_reason = "cancelled".into();
    h.node.finish(&exec2, cancelled).await.unwrap();
    eventually_sync("cancelled end", || h.ends().len() == 2).await;
    assert_eq!(h.ends()[1].1, "cancelled");

    // 2) Negative guard: Immediate cancel under SessionNotOpen must NOT reopen; ends in "error".
    let h_imm = hub();
    h_imm.bind();
    h_imm.one_turn("hello").await;
    h_imm.node.restart();

    let (entered_tx2, entered_rx2) = std::sync::mpsc::channel();
    let gate2 = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let gate2_hook = gate2.clone();
    let held_once2 = AtomicBool::new(false);
    h_imm.node.set_hook(move |point| {
        if matches!(point, Point::BeforeAccept("start_turn"))
            && !held_once2.swap(true, Ordering::SeqCst)
        {
            let _ = entered_tx2.send(());
            let (lock, cv) = &*gate2_hook;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
        }
    });

    h_imm.rt.prompt(S, "again", "user", &[]).unwrap();
    tokio::task::spawn_blocking(move || entered_rx2.recv().unwrap())
        .await
        .unwrap();
    assert!(h_imm.rt.cancel(S).unwrap());

    {
        let (lock, cv) = &*gate2;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    eventually_sync("immediate refused ends error", || h_imm.ends().len() == 2).await;
    assert_eq!(h_imm.count("open_session"), 1, "Immediate must not reopen");
    assert_eq!(h_imm.ends()[1].1, "error");
    assert!(!h_imm.rt.is_busy(S));
}

#[tokio::test]
async fn gateway_retry_under_after_prompt_carries_after_prompt_to_retry_attempt() {
    // 1) AfterPrompt arriving during gateway retry backoff expedites `start_turn` without waiting
    //    for the retry delay, carries AfterPrompt to the retry attempt, and lets queued follow-up
    //    work start once the cancelled retry settles.
    let h = clocked_hub();
    h.bind();
    let exec1 = h.running("hello").await;
    h.transient_failure(&exec1).await;
    let exec2 = h.attempts()[1].clone();
    assert!(
        h.rt.same_turn(exec1.attempt().as_str(), exec2.attempt().as_str())
            .unwrap()
    );
    let op2 =
        node_checks::attempt_operation_id_by_attempt(&h.store, exec2.attempt().as_str()).unwrap();
    assert!(
        node_checks::command_retry_at_by_operation(&h.store, &op2).unwrap() > h.clock().now(),
        "retry must be scheduled in the future before AfterPrompt arrives"
    );
    assert_eq!(
        h.count("start_turn"),
        1,
        "retry must stay on gateway backoff before AfterPrompt arrives"
    );
    assert_eq!(h.rt.prompt(S, "two", "user", &[]).unwrap(), Planned::Busy);
    assert!(h.rt.cancel_after_prompt(S).unwrap());
    assert!(
        node_checks::command_retry_at_by_operation(&h.store, &op2).unwrap() <= h.clock().now(),
        "AfterPrompt must pull waiting gateway retry retry_at to now"
    );

    eventually_sync(
        "expedited retry start_turn and AfterPrompt cancel sent",
        || h.count("start_turn") == 2 && h.count("cancel") == 1,
    )
    .await;
    assert_eq!(
        h.node.cancel_mode(&OperationId::try_from(op2).unwrap()),
        Some(CancelMode::AfterPrompt)
    );

    let mut cancelled = build::done();
    cancelled.outcome = Outcome::Cancelled;
    cancelled.stop_reason = "cancelled".into();
    h.node.finish(&exec2, cancelled.clone()).await.unwrap();
    eventually_sync("follow-up starts after cancelled retry", || {
        h.count("start_turn") == 3
    })
    .await;
    assert_eq!(h.attempts().len(), 3);
    assert_eq!(h.turn_texts(), ["hello", "hello", "two"]);
    let exec3 = h.attempts()[2].clone();
    assert!(
        !h.rt
            .same_turn(exec2.attempt().as_str(), exec3.attempt().as_str())
            .unwrap()
    );
    assert!(h.ends().is_empty());
    h.node.finish(&exec3, build::done()).await.unwrap();
    eventually_sync("follow-up turn ends", || h.ends().len() == 1).await;
    assert_eq!(h.ends()[0].1, "end_turn");

    // 2) AfterPrompt already requested before a pre-cancel `Retry::Later` failure retries with
    //    zero backoff and carries AfterPrompt to the retry attempt without sleeping or skipping retry_at.
    let h2 = clocked_hub();
    h2.bind();
    let exec2_a = h2.running("hello").await;
    assert!(h2.rt.cancel_after_prompt(S).unwrap());
    eventually_sync("first cancel sent", || h2.count("cancel") == 1).await;

    h2.transient_failure(&exec2_a).await;
    let exec2_b = h2.attempts()[1].clone();
    assert!(
        h2.rt
            .same_turn(exec2_a.attempt().as_str(), exec2_b.attempt().as_str())
            .unwrap()
    );
    let op2_b = node_checks::attempt_operation_id_by_attempt(&h2.store, exec2_b.attempt().as_str())
        .unwrap();
    assert!(
        node_checks::command_retry_at_by_operation(&h2.store, &op2_b).unwrap() <= h2.clock().now(),
        "AfterPrompt gateway retry must schedule retry_at <= now with zero backoff"
    );
    assert!(h2.ends().is_empty());

    eventually_sync(
        "zero-backoff retry start_turn and AfterPrompt cancel sent",
        || h2.count("start_turn") == 2 && h2.count("cancel") == 2,
    )
    .await;
    assert_eq!(
        h2.node.cancel_mode(&OperationId::try_from(op2_b).unwrap()),
        Some(CancelMode::AfterPrompt)
    );
    h2.node.finish(&exec2_b, cancelled).await.unwrap();
    eventually_sync("cancelled end", || h2.ends().len() == 1).await;
    assert_eq!(h2.ends()[0].1, "cancelled");
    assert_eq!(h2.attempts().len(), 2);

    // 3) Negative guard: Immediate cancel suppresses gateway retry cleanly.
    let h_imm = clocked_hub();
    h_imm.bind();
    let exec_imm = h_imm.running("hello").await;
    assert!(h_imm.rt.cancel(S).unwrap());
    eventually_sync("immediate cancel sent", || h_imm.count("cancel") == 1).await;

    let mut c = build::done();
    c.outcome = Outcome::Failed;
    c.stop_reason = "error".into();
    c.transient = true;
    c.error = Some(Error::later(Code::Unavailable, "temporary service failure"));
    h_imm.node.finish(&exec_imm, c).await.unwrap();
    eventually_sync("immediate ends without retry", || h_imm.ends().len() == 1).await;
    assert_eq!(h_imm.attempts().len(), 1);
}

#[tokio::test]
async fn immediate_stop_succeeds_after_refused_after_prompt_cancel() {
    let h = hub();
    h.bind();
    let exec = h.running("one").await;
    let start_op = node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap();
    h.node
        .refuse_next("cancel", Error::new(Code::Invalid, "not now"));
    assert!(h.rt.cancel_after_prompt(S).unwrap());
    eventually_sync("after_prompt cancel refused", || {
        node_checks::command_count_cancel_rejected(&h.store).unwrap() == 1
    })
    .await;

    assert!(h.rt.cancel(S).unwrap());
    eventually_sync("immediate stop sent after refused after_prompt", || {
        h.count("cancel") == 1
    })
    .await;
    assert_eq!(h.commands("cancel"), 2);
    assert_eq!(
        h.node
            .cancel_mode(&OperationId::try_from(start_op).unwrap()),
        Some(CancelMode::Immediate)
    );

    let mut cancelled = build::done();
    cancelled.outcome = Outcome::Cancelled;
    cancelled.stop_reason = "cancelled".into();
    h.node.finish(&exec, cancelled).await.unwrap();
    eventually_sync("cancelled end", || h.ends().len() == 1).await;
    assert_eq!(h.ends()[0].1, "cancelled");
}

#[tokio::test]
async fn after_prompt_preserves_node_send_level_backoff() {
    let h = clocked_hub();
    h.bind();
    h.ready().await;
    h.node
        .refuse("start_turn", Some(Error::later(Code::Exhausted, "budget")));
    h.rt.prompt(S, "one", "user", &[]).unwrap();
    let op = node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap();
    eventually_sync("refused once with send backoff", || {
        node_checks::command_lease_generation_by_method(&h.store, "start_turn").unwrap() >= 1
            && node_checks::command_retry_at_by_operation(&h.store, &op).unwrap() > h.clock().now()
            && h.cmd_state(&op) == "pending"
    })
    .await;

    let retry_at = node_checks::command_retry_at_by_operation(&h.store, &op).unwrap();
    assert!(retry_at > h.clock().now());
    assert!(h.rt.cancel_after_prompt(S).unwrap());
    assert_eq!(
        node_checks::command_retry_at_by_operation(&h.store, &op).unwrap(),
        retry_at,
        "AfterPrompt must not bypass Node Exhausted send-level backoff"
    );

    h.advance_to(retry_at - 1).await;
    assert_eq!(
        node_checks::command_lease_generation_by_method(&h.store, "start_turn").unwrap(),
        1,
        "start_turn must not resend before Node send-level deadline"
    );

    h.node.refuse("start_turn", None);
    h.advance_to(retry_at).await;
    eventually_sync(
        "start_turn and AfterPrompt cancel sent after backoff",
        || h.count("start_turn") == 1 && h.count("cancel") == 1,
    )
    .await;
    assert_eq!(
        h.node.cancel_mode(&OperationId::try_from(op).unwrap()),
        Some(CancelMode::AfterPrompt)
    );
}

#[tokio::test]
async fn after_prompt_zero_backoff_retry_respects_retry_cap() {
    let h = clocked_hub();
    h.bind();
    let mut current = h.running("hello").await;
    assert!(h.rt.cancel_after_prompt(S).unwrap());
    eventually_sync("initial cancel sent", || h.count("cancel") == 1).await;

    for retry_idx in 0..3usize {
        h.transient_failure(&current).await;
        let next = h.attempts()[retry_idx + 1].clone();
        assert!(
            h.rt.same_turn(current.attempt().as_str(), next.attempt().as_str())
                .unwrap()
        );
        let next_op =
            node_checks::attempt_operation_id_by_attempt(&h.store, next.attempt().as_str())
                .unwrap();
        assert!(
            node_checks::command_retry_at_by_operation(&h.store, &next_op).unwrap()
                <= h.clock().now(),
            "zero-backoff retry #{retry_idx} must schedule retry_at <= now"
        );
        eventually_sync("zero-backoff retry and AfterPrompt cancel sent", || {
            h.count("start_turn") == retry_idx + 2 && h.count("cancel") == retry_idx + 2
        })
        .await;
        assert_eq!(
            h.node.cancel_mode(&OperationId::try_from(next_op).unwrap()),
            Some(CancelMode::AfterPrompt)
        );
        current = next;
    }

    let mut fourth = build::done();
    fourth.outcome = Outcome::Failed;
    fourth.stop_reason = "error".into();
    fourth.transient = true;
    fourth.error = Some(Error::later(Code::Unavailable, "temporary service failure"));
    h.node.finish(&current, fourth).await.unwrap();

    eventually_sync("retry cap ends turn after 4th failure", || {
        h.ends().len() == 1
    })
    .await;
    assert_eq!(
        h.ends()[0].1,
        steve_core::runtime::MODEL_SERVICE_UNAVAILABLE
    );
    assert_eq!(h.attempts().len(), 4);
    assert_eq!(h.count("start_turn"), 4);
    assert!(!h.rt.is_busy(S));
}

#[path = "node_runtime/restart_matrix.rs"]
mod restart_matrix;
