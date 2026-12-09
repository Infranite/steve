//! Security & hot-reload tests for LocalNode execution policy (`policy.json`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use steve_acp::AcpConfig;
use steve_node::{LocalNode, NodeConfig, PolicyCeiling, PolicyNotifier, Root};
use steve_node_api::testkit::RecordingSink;
use steve_node_api::testkit::build::{choice, cmd, limits, policy};
use steve_node_api::*;

struct TestEnv {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    log: PathBuf,
    adapter: PathBuf,
    sink: Arc<RecordingSink>,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let home = root.join("node");
        let log = root.join("acp.log");
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../steve-acp/tests/fake-acp.js");
        let adapter = root.join("adapter.sh");
        let script = format!(
            "#!/bin/sh\nexport FAKE_ACP_LOG='{}'\nexec node '{}' \"$@\"\n",
            log.display(),
            fake.display()
        );
        std::fs::write(&adapter, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::create_dir_all(root.join("work/proj")).unwrap();
        Self {
            _dir: dir,
            root,
            home,
            log,
            adapter,
            sink: Arc::new(RecordingSink::default()),
        }
    }

    fn open_node(
        &self,
        ceiling: PolicyCeiling,
        notifier: Option<Arc<dyn PolicyNotifier>>,
    ) -> LocalNode {
        let jobs = if ceiling.jobs {
            steve_node::REMOTE_JOB_CAPACITY
        } else {
            0
        };
        let execs = if ceiling.exec {
            steve_node::REMOTE_EXEC_CAPACITY
        } else {
            0
        };
        let cfg = NodeConfig {
            ceiling,
            node: NodeId::new("hub").unwrap(),
            home: self.home.clone(),
            acp: AcpConfig {
                declared: Default::default(),
                adapters: HashMap::from([("claude-code".to_string(), self.adapter.clone())]),
                node: "node".into(),
                claude_executable: "claude".into(),
                claude_config_dir: None,
                steve_home: self.root.join("steve"),
                codex_home: self.root.join("codex"),
                user_home: self.root.clone(),
                version: "test".into(),
            },
            roots: vec![Root {
                id: RootId::new("work").unwrap(),
                path: self.root.join("work"),
                display: "~/work".into(),
                access: RootAccess::ReadWrite,
                category: None,
            }],
            capacity: Capacity {
                sessions: 4,
                jobs,
                execs,
            },
            storage: Default::default(),
        };
        let n = LocalNode::open(cfg).unwrap();
        n.connect(self.sink.clone(), None);
        n.enable_policy_control(
            self.home.clone(),
            steve_node::REMOTE_EXEC_CAPACITY,
            steve_node::REMOTE_JOB_CAPACITY,
            notifier,
        );
        n
    }

    fn text(&self) -> String {
        self.sink
            .contiguous_events()
            .into_iter()
            .filter_map(|e| match e.body {
                EventBody::TextDelta { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    fn attempt_ended(&self, attempt: &str) -> Option<Completion> {
        self.sink
            .contiguous_events()
            .into_iter()
            .find_map(|e| match (&e.subject, e.body) {
                (Subject::Execution(exec), EventBody::AttemptEnded { completion })
                    if exec.attempt().as_str() == attempt =>
                {
                    Some(completion)
                }
                _ => None,
            })
    }
}

#[derive(Default)]
struct RecordingNotifier {
    events: Mutex<Vec<NodePolicyRequestView>>,
}

impl PolicyNotifier for RecordingNotifier {
    fn notify_request(&self, req: &NodePolicyRequestView) {
        self.events.lock().unwrap().push(req.clone());
    }
}

fn ws() -> WorkspaceRef {
    WorkspaceRef {
        node: NodeId::new("hub").unwrap(),
        id: WorkspaceId::new(derived_id("w", "item:x")).unwrap(),
    }
}

fn prepare_x() -> Prepare {
    Prepare {
        resource: "item:x".into(),
        kind: PrepareKind::Existing {
            dir: RootPath {
                root: RootId::new("work").unwrap(),
                rel: RelPath::new("proj").unwrap(),
            },
        },
    }
}

async fn wait_finished(n: &LocalNode, op: &str) -> Observed {
    let op_id = OperationId::new(op).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let r = n.operation(op_id.clone()).await.unwrap();
        if r.state.is_finished() {
            return r.state;
        }
        assert!(std::time::Instant::now() < deadline, "{op}: {:?}", r.state);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn live_limits() -> Limits {
    Limits {
        deadline: Timestamp(i64::MAX / 2),
        offline_until: Timestamp(i64::MAX / 2),
        ..limits()
    }
}

fn now_cmd<T>(op: &str, body: T) -> Command<T> {
    let mut c = cmd(op, body);
    c.issued_at = Timestamp(wall_ms());
    c.accept_before = Timestamp(i64::MAX / 2);
    c
}

fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[tokio::test]
async fn proposal_queues_pending_without_widening_ceiling_or_writing_policy_file() {
    let t = TestEnv::new();
    let notifier = Arc::new(RecordingNotifier::default());
    let n = t.open_node(PolicyCeiling::default(), Some(notifier.clone()));

    let caps = n.probe(true).await.unwrap();
    assert_eq!(caps.capacity.execs, 0);
    assert!(caps.supports_policy_control());
    let host = n.host().await.unwrap();
    let ps = host.policy.unwrap();
    assert!(!ps.policy.exec);
    assert!(ps.configurable);

    let after = n
        .request_policy_change(NodePolicyChangeRequest {
            change: NodePolicyChange::Exec(true),
            requested_by: Some("alice".into()),
        })
        .await
        .unwrap();
    assert!(!after.policy.exec);
    assert_eq!(after.pending_requests.len(), 1);
    assert_eq!(
        after.pending_requests[0].change,
        NodePolicyChange::Exec(true)
    );
    assert_eq!(notifier.events.lock().unwrap().len(), 1);

    // Security invariant: policy.json was NEVER created/widened by Hub proposal.
    assert!(!t.home.join(NODE_POLICY_FILE).exists());
    assert_eq!(n.probe(true).await.unwrap().capacity.execs, 0);
    let err = n
        .exec(now_cmd(
            "op_exec_denied",
            ExecSpec {
                workspace: ws(),
                command: "true".into(),
                cwd: None,
                policy: policy(),
                limits: live_limits(),
                env: vec![],
                secrets: vec![],
                unsandboxed: false,
                env_mode: ExecEnvMode::Inherit,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden);

    n.shutdown().await;
}

#[tokio::test]
async fn rejected_and_expired_proposals_never_widen_ceiling() {
    let t = TestEnv::new();
    let n = t.open_node(PolicyCeiling::default(), None);

    let state = n
        .request_policy_change(NodePolicyChangeRequest {
            change: NodePolicyChange::Exec(true),
            requested_by: Some("alice".into()),
        })
        .await
        .unwrap();
    let req_id = state.pending_requests[0].request_id.clone();

    let rejected = n.reject_policy_request_local(Some(&req_id), false).unwrap();
    assert!(rejected.state.pending_requests.is_empty());
    assert!(!rejected.state.policy.exec);
    assert!(!t.home.join(NODE_POLICY_FILE).exists());

    n.shutdown().await;
    drop(n);

    // Seed an already-expired proposal on disk, reopen Node, and ensure approve refuses it.
    let now = wall_ms();
    let expired_req = NodePolicyRequestView {
        request_id: "pol_expired".into(),
        change: NodePolicyChange::Exec(true),
        status: NodePolicyRequestStatus::Pending,
        requested_by: Some("alice".into()),
        created_at: now - 120_000,
        expires_at: now - 1,
        resolved_at: None,
    };
    let req_path = t.home.join(NODE_POLICY_REQUESTS_FILE);
    std::fs::create_dir_all(req_path.parent().unwrap()).unwrap();
    std::fs::write(&req_path, serde_json::to_vec(&vec![expired_req]).unwrap()).unwrap();

    let n = t.open_node(PolicyCeiling::default(), None);
    let err = n
        .approve_policy_request_local(Some("pol_expired"), false)
        .unwrap_err();
    assert!(matches!(err.code, Code::Stale | Code::NotFound), "{err:?}");
    assert!(!n.policy_state().policy.exec);
    assert!(!t.home.join(NODE_POLICY_FILE).exists());

    n.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_reload_applies_policy_without_restarting_or_interrupting_active_turn() {
    let t = TestEnv::new();
    let n = t.open_node(PolicyCeiling::default(), None);

    n.prepare_workspace(now_cmd("op_prep", prepare_x()))
        .await
        .unwrap();
    assert!(matches!(
        wait_finished(&n, "op_prep").await,
        Observed::Finished {
            outcome: Outcome::Succeeded,
            ..
        }
    ));
    let ws_ref = ws();
    n.open_session(now_cmd(
        "op_open",
        OpenSession {
            session: SessionId::new("s_1").unwrap(),
            workspace: ws_ref.clone(),
            choice: choice(),
            policy: policy(),
            resume: None,
            env: Default::default(),
            state: Default::default(),
            artifact_view: None,
            skills: vec![],
            system_context: None,
        },
    ))
    .await
    .unwrap();
    assert!(matches!(
        wait_finished(&n, "op_open").await,
        Observed::Finished {
            outcome: Outcome::Succeeded,
            ..
        }
    ));

    // Exec is denied initially.
    assert_eq!(
        n.exec(now_cmd(
            "op_x_before",
            ExecSpec {
                workspace: ws_ref.clone(),
                command: "true".into(),
                cwd: None,
                policy: policy(),
                limits: live_limits(),
                env: vec![],
                secrets: vec![],
                unsandboxed: false,
                env_mode: ExecEnvMode::Inherit,
            },
        ))
        .await
        .unwrap_err()
        .code,
        Code::Forbidden
    );

    // Start an in-flight turn that sleeps while we hot-reload policy.json.
    let mut rx = n.subscribe_policy_changes();
    n.start_turn(now_cmd(
        "op_turn",
        TurnSpec {
            session: SessionId::new("s_1").unwrap(),
            turn: TurnId::new("t_1").unwrap(),
            run: RunSpec {
                attempt: AttemptId::new("a_1").unwrap(),
                choice: choice(),
                directory: RunDirectory::Workspace {
                    workspace: ws_ref.clone(),
                },
                prompt: vec![Part::Text {
                    text: "@sleep 3000\n@say hot-reloaded".into(),
                }],
                policy: policy(),
                limits: Limits {
                    deadline: Timestamp(i64::MAX / 2),
                    offline_until: Timestamp(i64::MAX / 2),
                    ..limits()
                },
                continuation: None,
            },
        },
    ))
    .await
    .unwrap();

    steve_runtime::testkit::eventually_sync("adapter received session/prompt", || {
        std::fs::read_to_string(&t.log)
            .unwrap_or_default()
            .contains("\"method\":\"session/prompt\"")
    })
    .await;

    // Write policy.json on disk while the turn is active (no restart!).
    std::fs::write(
        t.home.join(NODE_POLICY_FILE),
        r#"{"max_permissions":"full_access","full_network":true,"exec":true,"jobs":false}"#,
    )
    .unwrap();

    let updated = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let st = rx.recv().await.unwrap();
            if st.policy.exec {
                return st;
            }
        }
    })
    .await
    .expect("hot-reload broadcast within 5s");
    assert_eq!(
        updated.policy.max_permissions,
        NodePolicyPermission::FullAccess
    );
    assert_eq!(n.probe(true).await.unwrap().capacity.execs, 4);

    // Exec is now admitted immediately on the same running LocalNode.
    let exec_res = n
        .exec(now_cmd(
            "op_x_after",
            ExecSpec {
                workspace: ws_ref,
                command: "true".into(),
                cwd: None,
                policy: policy(),
                limits: live_limits(),
                env: vec![],
                secrets: vec![],
                unsandboxed: false,
                env_mode: ExecEnvMode::Inherit,
            },
        ))
        .await;
    assert!(
        exec_res.is_ok(),
        "exec after hot-reload failed: {exec_res:?}"
    );

    // The active turn must finish intact without interruption.
    steve_runtime::testkit::eventually_sync("in-flight turn finished cleanly", || {
        t.attempt_ended("a_1").is_some()
    })
    .await;
    assert_eq!(
        t.attempt_ended("a_1").map(|c| c.outcome),
        Some(Outcome::Succeeded)
    );
    assert!(t.text().contains("hot-reloaded"), "text={}", t.text());

    n.shutdown().await;
}

#[tokio::test]
async fn malformed_policy_file_keeps_previous_ceiling_surfaces_error_and_recovers() {
    let t = TestEnv::new();
    let initial = PolicyCeiling {
        max_permissions: PermissionMode::Auto,
        full_network: true,
        exec: true,
        jobs: false,
    };
    let n = t.open_node(initial, None);
    std::fs::write(
        t.home.join(NODE_POLICY_FILE),
        r#"{"max_permissions":"auto","full_network":true,"exec":true,"jobs":false}"#,
    )
    .unwrap();
    let good = n.reload_policy_now();
    assert!(good.policy.exec);
    assert!(good.reload_error.is_none());

    // Corrupt policy.json with unknown field -> Node retains previous valid ceiling (exec=true).
    std::fs::write(
        t.home.join(NODE_POLICY_FILE),
        r#"{"exec":false,"unknown_field":123}"#,
    )
    .unwrap();
    let err_state = n.reload_policy_now();
    assert!(err_state.reload_error.is_some());
    assert!(
        err_state.policy.exec,
        "must keep previous valid ceiling on parse error"
    );
    assert_eq!(n.probe(true).await.unwrap().capacity.execs, 4);

    // Fix policy.json -> reload_error clears and new ceiling (exec=false) applies.
    std::fs::write(
        t.home.join(NODE_POLICY_FILE),
        r#"{"max_permissions":"plan","full_network":false,"exec":false,"jobs":false}"#,
    )
    .unwrap();
    let recovered = n.reload_policy_now();
    assert!(recovered.reload_error.is_none());
    assert!(!recovered.policy.exec);
    assert_eq!(recovered.policy.max_permissions, NodePolicyPermission::Plan);
    assert_eq!(n.probe(true).await.unwrap().capacity.execs, 0);

    n.shutdown().await;
}

#[tokio::test]
async fn local_approval_writes_policy_and_enables_exec_and_full_access_without_restart() {
    let t = TestEnv::new();
    let n = t.open_node(PolicyCeiling::default(), None);

    n.prepare_workspace(now_cmd("op_prep", prepare_x()))
        .await
        .unwrap();
    assert!(matches!(
        wait_finished(&n, "op_prep").await,
        Observed::Finished {
            outcome: Outcome::Succeeded,
            ..
        }
    ));
    let ws_ref = ws();

    let full_policy = ExecutionPolicy {
        permissions: PermissionMode::FullAccess,
        ..policy()
    };
    let denied = n
        .open_session(now_cmd(
            "op_open_denied",
            OpenSession {
                session: SessionId::new("s_full").unwrap(),
                workspace: ws_ref.clone(),
                choice: choice(),
                policy: full_policy.clone(),
                resume: None,
                env: Default::default(),
                state: Default::default(),
                artifact_view: None,
                skills: vec![],
                system_context: None,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(denied.code, Code::Forbidden);

    n.request_policy_change(NodePolicyChangeRequest {
        change: NodePolicyChange::Exec(true),
        requested_by: Some("owner".into()),
    })
    .await
    .unwrap();
    n.request_policy_change(NodePolicyChangeRequest {
        change: NodePolicyChange::MaxPermissions(NodePolicyPermission::FullAccess),
        requested_by: Some("owner".into()),
    })
    .await
    .unwrap();

    let done = n.approve_policy_request_local(None, true).unwrap();
    assert_eq!(done.resolved.len(), 2);
    assert!(done.state.policy.exec);
    assert_eq!(
        done.state.policy.max_permissions,
        NodePolicyPermission::FullAccess
    );
    assert!(done.state.pending_requests.is_empty());

    let disk: NodePolicyFile =
        serde_json::from_slice(&std::fs::read(t.home.join(NODE_POLICY_FILE)).unwrap()).unwrap();
    assert!(disk.exec);
    assert_eq!(disk.max_permissions, NodePolicyPermission::FullAccess);

    let caps = n.probe(true).await.unwrap();
    assert_eq!(caps.capacity.execs, 4);

    n.open_session(now_cmd(
        "op_open_allowed",
        OpenSession {
            session: SessionId::new("s_full").unwrap(),
            workspace: ws_ref,
            choice: choice(),
            policy: full_policy,
            resume: None,
            env: Default::default(),
            state: Default::default(),
            artifact_view: None,
            skills: vec![],
            system_context: None,
        },
    ))
    .await
    .unwrap();

    n.shutdown().await;
}
