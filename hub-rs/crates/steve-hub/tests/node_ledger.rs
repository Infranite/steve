//! The ledger of workspace operations that must not run twice (exec, git_apply), against the fake
//! Node: written before it is sent, sent once, and never sent blind after an uncertain send.

use std::sync::Arc;
use std::time::Duration;
use steve_runtime::testkit::{eventually_sync, on_timeout};
use steve_store::testkit::hub::node_checks;

use steve_hub::wire::node_runtime::{AttemptFacts, NodeDomain, NodeRuntime, Sink};
use steve_node_api::testkit::{FakeNode, Scripted, build};
use steve_node_api::*;
use steve_store::Store;

struct Quiet;

impl NodeDomain for Quiet {
    fn turn_ended(&self, _: &str, _: Option<&str>, _: &str, _: Option<String>) {}
    fn attempt_started(&self, _: &str, _: &str, _: i64, _: Option<i64>, _: i64) {}
    fn attempt_finished(&self, _: &str, _: &str, _: &Completion, _: &AttemptFacts, _: i64) {}
}

struct H {
    _dir: tempfile::TempDir,
    store: Store,
    node: Arc<FakeNode>,
}

const RESOURCE: &str = "project:p1";

async fn hub() -> H {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
    store.ensure_workspace().unwrap();
    let node = FakeNode::new("n1");
    node.prepare_workspace(build::cmd("op_w", build::prepare(RESOURCE)))
        .await
        .unwrap();
    H {
        _dir: dir,
        store,
        node,
    }
}

impl H {
    /// A coordinator on the store and the Node, not started (a Hub that has not booted yet).
    fn coordinator(&self) -> Arc<NodeRuntime> {
        let rt = NodeRuntime::new(self.store.clone(), self.node.clone(), Arc::new(Quiet));
        self.node.connect(Arc::new(Sink(Arc::downgrade(&rt))));
        rt
    }

    fn execs(&self) -> usize {
        self.node
            .log()
            .into_iter()
            .filter(|(m, _)| *m == "exec")
            .count()
    }
}

fn spec(command: &str) -> ExecSpec {
    ExecSpec {
        workspace: build::workspace("n1", RESOURCE),
        command: command.into(),
        cwd: None,
        policy: build::policy(),
        limits: build::limits(),
        env: vec![],
        secrets: vec![],
        unsandboxed: false,
        env_mode: ExecEnvMode::Inherit,
    }
}

async fn settled(rt: &NodeRuntime, op: &str) -> steve_hub::wire::node_runtime::LedgerEntry {
    let mut settled = None;
    eventually_sync(
        on_timeout(|| async {
            format!(
                "Operation {op} settles in the durable ledger: {:?}",
                rt.ledger(op).unwrap()
            )
        }),
        || {
            settled = rt.ledger(op).unwrap().filter(|e| e.is_settled());
            settled.is_some()
        },
    )
    .await;
    settled.expect("settled ledger entry observed")
}

fn exec_result(e: &steve_hub::wire::node_runtime::LedgerEntry) -> Option<ExecResult> {
    match &e.receipt.as_ref()?.state {
        Observed::Finished {
            result: Some(OperationResult::Exec(r)),
            ..
        } => Some(r.clone()),
        _ => None,
    }
}

#[tokio::test]
async fn written_before_the_crash_it_is_sent_once_after_the_restart() {
    let h = hub().await;
    h.node.answer_exec(ExecResult {
        exit_code: Some(0),
        stdout: "built".into(),
        stderr: String::new(),
        truncated: false,
    });
    // the Hub writes the operation and stops before its sender ran
    let first = h.coordinator();
    assert!(
        first
            .submit("op_x1", "flow_run:r1", "exec", spec("make"))
            .unwrap()
    );
    drop(first);
    assert_eq!(h.execs(), 0);
    let subject: String = node_checks::command_subject_op_x1(&h.store).unwrap();
    assert_eq!(subject, "flow_run:r1");

    let rt = h.coordinator();
    // what the caller asks again after the restart is the same operation, not a second one
    assert!(
        !rt.submit("op_x1", "flow_run:r1", "exec", spec("make"))
            .unwrap()
    );
    assert!(
        rt.submit("op_x1", "flow_run:r1", "exec", spec("rm -rf"))
            .is_err(),
        "the same id for another command"
    );
    rt.start();
    let e = settled(&rt, "op_x1").await;
    assert_eq!(e.state, "finished");
    assert_eq!(e.subject, "flow_run:r1");
    assert_eq!(exec_result(&e).unwrap().stdout, "built");
    assert_eq!(h.execs(), 1);
    // nothing goes again later
    // Deliberate no-resend window after completion; absence is not a readiness condition.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.execs(), 1);
}

#[tokio::test]
async fn a_lost_reply_is_asked_about_never_run_again() {
    let h = hub().await;
    h.node.script_once("exec", Scripted::DropReply);
    let rt = h.coordinator();
    rt.start();
    rt.submit("op_x2", "push:i1", "exec", spec("git push"))
        .unwrap();
    let e = settled(&rt, "op_x2").await;
    assert_eq!(e.state, "finished");
    assert!(exec_result(&e).is_some());
    assert_eq!(
        h.execs(),
        1,
        "ran once; the Hub asked instead of sending again"
    );
}

#[tokio::test]
async fn maybe_sent_with_no_record_on_the_node_is_unknown_and_never_sent() {
    let h = hub().await;
    let first = h.coordinator();
    first
        .submit(
            "op_x3",
            "tidy:i1",
            "exec",
            spec("python3 ops/cut-release.py cut"),
        )
        .unwrap();
    drop(first);
    // the Hub had leased it (it may have been sent) when it stopped
    steve_store::testkit::hub::node_fixtures::set_node_commands_maybe_sent(&h.store).unwrap();
    let rt = h.coordinator();
    rt.start();
    let e = settled(&rt, "op_x3").await;
    assert_eq!(e.state, "unknown");
    // Deliberate no-reexecution window for an uncertain command.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.execs(), 0, "an uncertain operation is never re-executed");
    assert_eq!(rt.ledger("op_x3").unwrap().unwrap().state, "unknown");
}

#[tokio::test]
async fn sent_before_the_crash_it_is_taken_from_the_node() {
    let h = hub().await;
    let first = h.coordinator();
    first
        .submit("op_x4", "vault_use:u1", "exec", spec("deploy"))
        .unwrap();
    drop(first);
    // it reached the Node, and the Hub stopped before it recorded the answer
    let request: String = node_checks::command_request_by_operation(&h.store, "op_x4").unwrap();
    let c: Command<ExecSpec> = serde_json::from_str(&request).unwrap();
    h.node.exec(c).await.unwrap();
    steve_store::testkit::hub::node_fixtures::mark_yielded_exec_possibly_sent(&h.store).unwrap();
    let rt = h.coordinator();
    rt.start();
    let e = settled(&rt, "op_x4").await;
    assert_eq!(e.state, "finished");
    assert_eq!(h.execs(), 1);
}

#[tokio::test]
async fn only_workspace_effects_with_a_subject_go_through_the_ledger() {
    let h = hub().await;
    let rt = h.coordinator();
    assert!(rt.submit("op_y1", "nothing", "exec", spec("x")).is_err());
    assert!(
        rt.submit("op_y2", "flow_run:r1", "start_turn", spec("x"))
            .is_err()
    );
    assert!(rt.ledger("op_y1").unwrap().is_none());
}

#[tokio::test]
async fn exhausted_node_keeps_pending_ledger_readable_and_executes_once() {
    let h = hub().await;
    let clock = Arc::new(steve_runtime::FakeClock::new(steve_store::now()));
    let rt = NodeRuntime::with_clock(
        h.store.clone(),
        h.node.clone(),
        Arc::new(Quiet),
        clock.clone(),
    );
    h.node.connect(Arc::new(Sink(Arc::downgrade(&rt))));
    h.node.refuse(
        "exec",
        Some(Error::later(Code::Exhausted, "no command capacity")),
    );
    h.node.answer_exec(ExecResult {
        exit_code: Some(0),
        stdout: "ok\n".into(),
        stderr: String::new(),
        truncated: false,
    });
    rt.start();

    assert!(
        rt.submit("op_cap", "flow_run:r_cap", "exec", spec("echo once"))
            .unwrap()
    );
    eventually_sync("exhausted capacity recorded on pending command", || {
        node_checks::command_receipt_by_operation(&h.store, "op_cap")
            .unwrap()
            .is_some_and(|raw| raw.contains("\"exhausted\":1") && raw.contains("\"last_error\""))
    })
    .await;

    let pending = rt
        .ledger("op_cap")
        .unwrap()
        .expect("pending entry readable while exhausted");
    assert_eq!(pending.state, "pending");
    assert!(pending.receipt.is_none());
    assert!(pending.refusal.is_none());
    assert_eq!(h.execs(), 0);

    h.node.refuse("exec", None);
    let retry_at = node_checks::command_retry_at_by_method(&h.store, "exec").unwrap();
    clock.advance_to(retry_at);
    let done = settled(&rt, "op_cap").await;
    assert_eq!(done.state, "finished");
    assert_eq!(exec_result(&done).unwrap().stdout, "ok\n");
    assert_eq!(h.execs(), 1);
}
