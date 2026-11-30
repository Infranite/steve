//! Security & hot-reload tests for LocalNode execution policy (`policy.json`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use steve_acp::AcpConfig;
use steve_node::{LocalNode, NodeConfig, PolicyCeiling, PolicyNotifier, Root};
use steve_node_api::testkit::RecordingSink;
use steve_node_api::testkit::build::{choice, cmd, limits, policy};
use steve_node_api::*;
use webauthn_authenticator_rs::WebauthnAuthenticator;
use webauthn_authenticator_rs::prelude::{CreationChallengeResponse, RequestChallengeResponse};
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::Url;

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
            }],
            capacity: Capacity {
                sessions: 4,
                jobs: 2,
                execs: 4,
            },
            storage: Default::default(),
        };
        let n = LocalNode::open(cfg).unwrap();
        n.connect(self.sink.clone(), None);
        n.enable_policy_control(self.home.clone(), 4, notifier);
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
    passkey_enrollments: Mutex<Vec<NodePolicyPasskeyEnrollmentView>>,
    applied: Mutex<Vec<NodePolicyAuditEntry>>,
}

impl PolicyNotifier for RecordingNotifier {
    fn notify_request(&self, req: &NodePolicyRequestView) {
        self.events.lock().unwrap().push(req.clone());
    }
    fn notify_passkey_enrollment(&self, req: &NodePolicyPasskeyEnrollmentView) {
        self.passkey_enrollments.lock().unwrap().push(req.clone());
    }
    fn notify_applied(&self, entry: &NodePolicyAuditEntry) {
        self.applied.lock().unwrap().push(entry.clone());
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
                    text: "@sleep 900\n@say hot-reloaded".into(),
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

const TEST_RP_ID: &str = "steve.example.dev";
const TEST_ORIGIN: &str = "https://steve.example.dev";

async fn start_and_finish_passkey_enroll(
    n: &LocalNode,
    key: &mut SoftPasskey,
    label: &str,
    origin: &str,
    rp_id: &str,
) -> (NodePolicyState, String) {
    let chal = n
        .start_policy_passkey_register(NodePolicyPasskeyRegisterStartRequest {
            label: label.into(),
            rp_id: rp_id.into(),
            origin: origin.into(),
            user_id: "u1".into(),
            user_display: "Owner".into(),
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    let ccr: CreationChallengeResponse = serde_json::from_str(chal.options.as_str()).unwrap();
    let cred = key
        .do_registration(Url::parse(origin).unwrap(), ccr)
        .unwrap();
    let raw_cred = RawJson::from_str(&serde_json::to_string(&cred).unwrap()).unwrap();
    let state = n
        .finish_policy_passkey_register(NodePolicyPasskeyRegisterFinishRequest {
            challenge_id: chal.challenge_id,
            origin: origin.into(),
            credential: raw_cred,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    let req_id = state
        .pending_passkey_enrollments
        .iter()
        .find(|p| p.key_id == chal.key_id)
        .expect("pending enrollment")
        .request_id
        .clone();
    (state, req_id)
}

async fn enroll_and_approve(
    n: &LocalNode,
    key: &mut SoftPasskey,
    label: &str,
) -> NodePolicyPasskeyView {
    let (_state, req_id) =
        start_and_finish_passkey_enroll(n, key, label, TEST_ORIGIN, TEST_RP_ID).await;
    let done = n
        .approve_policy_request_local(Some(&req_id), false)
        .unwrap();
    done.state
        .passkeys
        .into_iter()
        .find(|k| k.label == label)
        .expect("approved passkey")
}

async fn start_and_sign_relax(
    n: &LocalNode,
    key: &mut SoftPasskey,
    change: NodePolicyChange,
    origin: &str,
) -> (NodePolicyRelaxChallenge, RawJson) {
    let chal = n
        .start_policy_relax(NodePolicyRelaxStartRequest {
            change,
            origin: origin.into(),
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    let rcr: RequestChallengeResponse = serde_json::from_str(chal.options.as_str()).unwrap();
    let assertion = key
        .do_authentication(Url::parse(origin).unwrap(), rcr)
        .unwrap();
    let raw_assertion = RawJson::from_str(&serde_json::to_string(&assertion).unwrap()).unwrap();
    (chal, raw_assertion)
}

#[tokio::test]
async fn passkey_enrollment_requires_host_confirmation_and_unlocks_multi_key_and_revoke() {
    let t = TestEnv::new();
    let notifier = Arc::new(RecordingNotifier::default());
    let n = t.open_node(PolicyCeiling::default(), Some(notifier.clone()));

    let mut key1 = SoftPasskey::new(true);
    let mut key2 = SoftPasskey::new(true);

    // 1. Register key1 -> creates pending `pke_*`, notifies host, NEVER activates before host approve.
    let (queued, pke1) =
        start_and_finish_passkey_enroll(&n, &mut key1, "MacBook Touch ID", TEST_ORIGIN, TEST_RP_ID)
            .await;
    assert!(pke1.starts_with("pke_"));
    assert!(queued.passkeys.is_empty());
    assert_eq!(queued.pending_passkey_enrollments.len(), 1);
    assert_eq!(notifier.passkey_enrollments.lock().unwrap().len(), 1);
    assert_eq!(
        notifier.passkey_enrollments.lock().unwrap()[0].request_id,
        pke1
    );

    // Cannot relax while key1 is still unapproved.
    let err = n
        .start_policy_relax(NodePolicyRelaxStartRequest {
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden);

    // 2. Host approves `pke_*` -> persisted with 0600, audited as HostApprove + PasskeyEnroll.
    let approved = n.approve_policy_request_local(Some(&pke1), false).unwrap();
    assert_eq!(approved.resolved_passkeys.len(), 1);
    assert_eq!(approved.state.passkeys.len(), 1);
    let key1_id = approved.state.passkeys[0].id.clone();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(t.home.join(NODE_POLICY_PASSKEYS_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Rejecting another enrollment discards it without activating it.
    let (_s2, pke_reject) =
        start_and_finish_passkey_enroll(&n, &mut key2, "Reject Me", TEST_ORIGIN, TEST_RP_ID).await;
    let rejected = n
        .reject_policy_request_local(Some(&pke_reject), false)
        .unwrap();
    assert_eq!(rejected.state.passkeys.len(), 1);
    assert!(rejected.state.pending_passkey_enrollments.is_empty());

    // 3. Enroll & approve a second passkey -> multi-key works.
    let k1_chal = n
        .start_policy_relax(NodePolicyRelaxStartRequest {
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    let k1_rcr: RequestChallengeResponse = serde_json::from_str(k1_chal.options.as_str()).unwrap();
    let k1_allow = k1_rcr.public_key.allow_credentials;

    let key2_meta = enroll_and_approve(&n, &mut key2, "YubiKey Backup").await;
    assert_eq!(n.policy_state().passkeys.len(), 2);

    // Revoking key1 via Web/RPC leaves key2 usable and audits revocation.
    let after_revoke1 = n
        .revoke_policy_passkey(NodePolicyPasskeyRevokeRequest {
            key_id: key1_id.clone(),
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    assert_eq!(after_revoke1.passkeys.len(), 1);
    assert_eq!(after_revoke1.passkeys[0].id, key2_meta.id);
    assert_eq!(
        after_revoke1.recent_audit[0].action,
        NodePolicyAuditAction::PasskeyRevoke
    );
    assert_eq!(
        after_revoke1.recent_audit[0].path,
        NodePolicyAuditPath::WebDirect
    );

    // key1 signature on a post-revocation challenge is refused; key2 still unlocks relaxation.
    let chal_revoked = n
        .start_policy_relax(NodePolicyRelaxStartRequest {
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    let mut rcr_revoked: RequestChallengeResponse =
        serde_json::from_str(chal_revoked.options.as_str()).unwrap();
    rcr_revoked.public_key.allow_credentials = k1_allow;
    let assertion_k1 = RawJson::from_str(
        &serde_json::to_string(
            &key1
                .do_authentication(Url::parse(TEST_ORIGIN).unwrap(), rcr_revoked)
                .unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_revoked.challenge_id,
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            assertion: assertion_k1,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden);

    let (chal_k2, assertion_k2) =
        start_and_sign_relax(&n, &mut key2, NodePolicyChange::Exec(true), TEST_ORIGIN).await;
    let relaxed = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_k2.challenge_id,
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            assertion: assertion_k2,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    assert!(relaxed.policy.exec);

    // Host CLI revocation works too (`revoke_policy_passkey_local`).
    let local_revoke = n.revoke_policy_passkey_local(None, true).unwrap();
    assert_eq!(local_revoke.revoked_passkeys.len(), 1);
    assert!(local_revoke.state.passkeys.is_empty());
    assert_eq!(
        local_revoke.state.recent_audit[0].path,
        NodePolicyAuditPath::HostCli
    );

    n.shutdown().await;
}

#[tokio::test]
async fn valid_passkey_relaxation_updates_policy_audit_and_host_notification() {
    let t = TestEnv::new();
    let notifier = Arc::new(RecordingNotifier::default());
    let n = t.open_node(PolicyCeiling::default(), Some(notifier.clone()));

    let mut key = SoftPasskey::new(true);
    let enrolled = enroll_and_approve(&n, &mut key, "Owner Mac").await;

    let (chal, assertion) =
        start_and_sign_relax(&n, &mut key, NodePolicyChange::Exec(true), TEST_ORIGIN).await;
    assert_eq!(chal.summary.key, NodePolicyKey::Exec);
    assert_eq!(chal.summary.from_value, "off");
    assert_eq!(chal.summary.to_value, "on");

    let state = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal.challenge_id,
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            assertion,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    assert!(state.policy.exec);
    assert!(state.passkeys[0].last_used_at.is_some());

    // Persisted policy.json & audit.json (0600) reflect exact change + metadata.
    let disk: NodePolicyFile =
        serde_json::from_slice(&std::fs::read(t.home.join(NODE_POLICY_FILE)).unwrap()).unwrap();
    assert!(disk.exec);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(t.home.join(NODE_POLICY_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(t.home.join(NODE_POLICY_AUDIT_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    let top = &state.recent_audit[0];
    assert_eq!(top.action, NodePolicyAuditAction::Relax);
    assert_eq!(top.path, NodePolicyAuditPath::WebPasskey);
    assert_eq!(top.actor.as_deref(), Some("u1"));
    assert_eq!(top.passkey_id.as_deref(), Some(enrolled.id.as_str()));
    assert_eq!(top.passkey_label.as_deref(), Some("Owner Mac"));
    assert_eq!(
        top.passkey_fingerprint.as_deref(),
        Some(enrolled.fingerprint.as_str())
    );
    assert_eq!(top.key, Some(NodePolicyKey::Exec));
    assert_eq!(top.from_value.as_deref(), Some("off"));
    assert_eq!(top.to_value.as_deref(), Some("on"));

    // Post-apply host echo notification receives the real applied entry.
    let applied_notes = notifier.applied.lock().unwrap();
    assert_eq!(applied_notes.len(), 1);
    assert_eq!(applied_notes[0].id, top.id);
    assert_eq!(applied_notes[0].to_value.as_deref(), Some("on"));

    n.shutdown().await;
}

#[tokio::test]
async fn forged_replay_counter_regression_expired_mismatch_and_unregistered_all_rejected() {
    let t = TestEnv::new();
    let clock_ms = Arc::new(AtomicI64::new(1_700_000_000_000));
    let clock_ref = clock_ms.clone();
    let n = t.open_node(PolicyCeiling::default(), None);
    n.set_policy_clock_for_test(Arc::new(move || clock_ref.load(Ordering::SeqCst)));

    let mut enrolled_key = SoftPasskey::new(true);
    let _meta = enroll_and_approve(&n, &mut enrolled_key, "Owner Key").await;

    // 1. Forged signature -> Forbidden, policy unchanged, AND single-use challenge cannot be retried.
    let (chal_forged, raw_valid) = start_and_sign_relax(
        &n,
        &mut enrolled_key,
        NodePolicyChange::Exec(true),
        TEST_ORIGIN,
    )
    .await;
    let mut forged_val: serde_json::Value = serde_json::from_str(raw_valid.as_str()).unwrap();
    let mut sig_bytes = URL_SAFE_NO_PAD
        .decode(forged_val["response"]["signature"].as_str().unwrap())
        .unwrap();
    sig_bytes[0] ^= 0xff;
    forged_val["response"]["signature"] = serde_json::json!(URL_SAFE_NO_PAD.encode(sig_bytes));
    let forged_raw = RawJson::from_str(&forged_val.to_string()).unwrap();

    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_forged.challenge_id.clone(),
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            assertion: forged_raw,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden);
    assert!(!n.policy_state().policy.exec);

    // Retry even with the uncorrupted assertion on that consumed challenge_id -> Stale.
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_forged.challenge_id,
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            assertion: raw_valid,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Stale);

    // 2. Counter regression: sign chal_old (counter=2), complete chal_newer (counter=3), then submit chal_old -> Forbidden.
    let (chal_old, assertion_old) = start_and_sign_relax(
        &n,
        &mut enrolled_key,
        NodePolicyChange::Exec(true),
        TEST_ORIGIN,
    )
    .await;
    let (chal_newer, assertion_newer) = start_and_sign_relax(
        &n,
        &mut enrolled_key,
        NodePolicyChange::Jobs(true),
        TEST_ORIGIN,
    )
    .await;
    let jobs_ok = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_newer.challenge_id.clone(),
            change: NodePolicyChange::Jobs(true),
            origin: TEST_ORIGIN.into(),
            assertion: assertion_newer.clone(),
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    assert!(jobs_ok.policy.jobs);

    // Replaying `chal_newer` after success -> Stale.
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_newer.challenge_id,
            change: NodePolicyChange::Jobs(true),
            origin: TEST_ORIGIN.into(),
            assertion: assertion_newer,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Stale);

    // Submitting `chal_old` whose counter (2) is <= stored live counter (3) -> Forbidden!
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_old.challenge_id,
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            assertion: assertion_old,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden);
    assert!(!n.policy_state().policy.exec);

    // 3. Expired challenge -> Stale.
    let (chal_exp, assertion_exp) = start_and_sign_relax(
        &n,
        &mut enrolled_key,
        NodePolicyChange::Exec(true),
        TEST_ORIGIN,
    )
    .await;
    clock_ms.fetch_add(NODE_POLICY_CHALLENGE_TTL_MS + 1, Ordering::SeqCst);
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_exp.challenge_id,
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            assertion: assertion_exp,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Stale);
    assert!(!n.policy_state().policy.exec);

    // 4. Change mismatch (`finish` asks for MaxPermissions(FullAccess) using challenge issued for Exec(true)) -> Forbidden.
    let (chal_mis, assertion_mis) = start_and_sign_relax(
        &n,
        &mut enrolled_key,
        NodePolicyChange::Exec(true),
        TEST_ORIGIN,
    )
    .await;
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_mis.challenge_id,
            change: NodePolicyChange::MaxPermissions(NodePolicyPermission::FullAccess),
            origin: TEST_ORIGIN.into(),
            assertion: assertion_mis,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden);

    // 5. Wrong origin on finish -> Forbidden.
    let (chal_orig, assertion_orig) = start_and_sign_relax(
        &n,
        &mut enrolled_key,
        NodePolicyChange::Exec(true),
        TEST_ORIGIN,
    )
    .await;
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_orig.challenge_id,
            change: NodePolicyChange::Exec(true),
            origin: "https://evil.example.dev".into(),
            assertion: assertion_orig,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden);

    // 6. Underlying policy.json changed mid-flight -> Conflict.
    let (chal_race, assertion_race) = start_and_sign_relax(
        &n,
        &mut enrolled_key,
        NodePolicyChange::MaxPermissions(NodePolicyPermission::FullAccess),
        TEST_ORIGIN,
    )
    .await;
    n.tighten_policy(NodePolicyTightenRequest {
        change: NodePolicyChange::MaxPermissions(NodePolicyPermission::Ask),
        requested_by: Some("u1".into()),
    })
    .await
    .unwrap();
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_race.challenge_id,
            change: NodePolicyChange::MaxPermissions(NodePolicyPermission::FullAccess),
            origin: TEST_ORIGIN.into(),
            assertion: assertion_race,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Conflict);

    // 7. Unregistered key signing a challenge -> Forbidden.
    let mut rogue_key = SoftPasskey::new(true);
    // Populate `rogue_key` with a valid credential for `TEST_RP_ID` using a separate throwaway Node.
    let t_rogue = TestEnv::new();
    let n_rogue = t_rogue.open_node(PolicyCeiling::default(), None);
    let _ = enroll_and_approve(&n_rogue, &mut rogue_key, "Rogue Key").await;
    let rogue_chal = n_rogue
        .start_policy_relax(NodePolicyRelaxStartRequest {
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    let rogue_rcr: RequestChallengeResponse =
        serde_json::from_str(rogue_chal.options.as_str()).unwrap();
    let rogue_allow = rogue_rcr.public_key.allow_credentials;
    n_rogue.shutdown().await;

    let chal_for_owner = n
        .start_policy_relax(NodePolicyRelaxStartRequest {
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap();
    let rcr: RequestChallengeResponse =
        serde_json::from_str(chal_for_owner.options.as_str()).unwrap();
    let mut rcr_any = rcr.clone();
    rcr_any.public_key.allow_credentials = rogue_allow;
    let rogue_assertion = rogue_key
        .do_authentication(Url::parse(TEST_ORIGIN).unwrap(), rcr_any)
        .unwrap();
    let rogue_raw = RawJson::from_str(&serde_json::to_string(&rogue_assertion).unwrap()).unwrap();
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_for_owner.challenge_id,
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            assertion: rogue_raw,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden);
    assert!(!n.policy_state().policy.exec);

    // 8. Key revoked mid-flight between start and finish -> Stale/Forbidden, policy unchanged.
    let (chal_inflight, assertion_inflight) = start_and_sign_relax(
        &n,
        &mut enrolled_key,
        NodePolicyChange::Exec(true),
        TEST_ORIGIN,
    )
    .await;
    n.revoke_policy_passkey_local(None, true).unwrap();
    let err = n
        .finish_policy_relax(NodePolicyRelaxFinishRequest {
            challenge_id: chal_inflight.challenge_id,
            change: NodePolicyChange::Exec(true),
            origin: TEST_ORIGIN.into(),
            assertion: assertion_inflight,
            requested_by: Some("u1".into()),
        })
        .await
        .unwrap_err();
    assert!(err.code == Code::Stale || err.code == Code::Forbidden);
    assert!(!n.policy_state().policy.exec);

    n.shutdown().await;
}

#[tokio::test]
async fn tighten_policy_applies_immediately_without_passkey_and_rejects_widening() {
    let t = TestEnv::new();
    let n = t.open_node(PolicyCeiling::default(), None);

    // Seed permissive policy on disk & approve/reload.
    std::fs::write(
        t.home.join(NODE_POLICY_FILE),
        serde_json::to_vec(&NodePolicyFile {
            max_permissions: NodePolicyPermission::FullAccess,
            full_network: true,
            exec: true,
            jobs: true,
        })
        .unwrap(),
    )
    .unwrap();
    let initial = n.reload_policy_now();
    assert!(initial.policy.exec && initial.policy.jobs && initial.policy.full_network);

    // All 4 safe-direction tightenings apply immediately with NO passkey & NO host approval.
    for change in [
        NodePolicyChange::Exec(false),
        NodePolicyChange::MaxPermissions(NodePolicyPermission::Auto),
        NodePolicyChange::FullNetwork(false),
        NodePolicyChange::Jobs(false),
    ] {
        let state = n
            .tighten_policy(NodePolicyTightenRequest {
                change,
                requested_by: Some("u1".into()),
            })
            .await
            .unwrap();
        assert_eq!(state.recent_audit[0].action, NodePolicyAuditAction::Tighten);
        assert_eq!(state.recent_audit[0].path, NodePolicyAuditPath::WebDirect);
        assert_eq!(state.recent_audit[0].actor.as_deref(), Some("u1"));
    }

    let final_state = n.policy_state();
    assert!(!final_state.policy.exec);
    assert_eq!(
        final_state.policy.max_permissions,
        NodePolicyPermission::Auto
    );
    assert!(!final_state.policy.full_network);
    assert!(!final_state.policy.jobs);

    // Widening through tighten_policy must fail with Forbidden.
    for widen in [
        NodePolicyChange::Exec(true),
        NodePolicyChange::MaxPermissions(NodePolicyPermission::FullAccess),
        NodePolicyChange::FullNetwork(true),
        NodePolicyChange::Jobs(true),
    ] {
        let err = n
            .tighten_policy(NodePolicyTightenRequest {
                change: widen,
                requested_by: Some("u1".into()),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::Forbidden);
    }

    n.shutdown().await;
}
