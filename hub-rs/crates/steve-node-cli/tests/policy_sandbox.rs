//! Integration tests for Node policy IPC confinement, real `Home::node_config` job enablement,
//! `--home` CLI parsing, and live `set` vs `requests.json` race safety.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use steve_node::{LocalNode, REMOTE_EXEC_CAPACITY, REMOTE_JOB_CAPACITY};
use steve_node_api::testkit::RecordingSink;
use steve_node_api::testkit::build::{cmd, job, limits};
use steve_node_api::*;
use steve_node_cli::config::Home;
use steve_node_cli::policy_ipc::PolicySocket;

struct StubTools;

#[async_trait]
impl HubTools for StubTools {
    async fn catalog(&self, _e: ExecutionRef) -> ApiResult<Catalog> {
        Ok(Catalog {
            revision: Revision::new("c1").unwrap(),
            tools: Vec::new(),
        })
    }

    async fn session_catalog(&self, _s: SessionId) -> ApiResult<Catalog> {
        Ok(Catalog {
            revision: Revision::new("c1").unwrap(),
            tools: Vec::new(),
        })
    }

    async fn call(&self, _q: ToolCall) -> ApiResult<ToolResult> {
        Err(Error::new(Code::Unsupported, "stub"))
    }

    async fn call_status(&self, _k: ToolKey) -> ApiResult<ToolResult> {
        Err(Error::new(Code::Unsupported, "stub"))
    }

    async fn cancel_call(&self, _k: ToolKey) -> ApiResult<ToolResult> {
        Err(Error::new(Code::Unsupported, "stub"))
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn live_cmd<T>(op: &str, body: T) -> Command<T> {
    let mut c = cmd(op, body);
    c.issued_at = Timestamp(now_ms());
    c.accept_before = Timestamp(i64::MAX / 2);
    c
}

fn live_limits() -> Limits {
    Limits {
        deadline: Timestamp(i64::MAX / 2),
        offline_until: Timestamp(i64::MAX / 2),
        ..limits()
    }
}

fn setup_fake_adapter(root: &Path, home_dir: &Path) -> PathBuf {
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../steve-acp/tests/fake-acp.js");
    let adapter = root.join("adapter.sh");
    let log = root.join("acp.log");
    let script = format!(
        "#!/bin/sh\nexport FAKE_ACP_LOG='{}'\nexec node '{}' \"$@\"\n",
        log.display(),
        fake.display()
    );
    std::fs::write(&adapter, script).unwrap();
    std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();

    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(home_dir).unwrap();
    std::fs::write(
        home_dir.join("harness.json"),
        serde_json::json!({
            "adapters": { "claude-code": adapter }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        home_dir.join("roots.json"),
        serde_json::json!([
            { "id": "work", "path": work, "display": "~/work" }
        ])
        .to_string(),
    )
    .unwrap();
    adapter
}

fn open_real_node(home_dir: &Path, node_id: &str) -> (Home, LocalNode, PolicySocket) {
    let home = Home::from_path(home_dir);
    let cfg = home.node_config(NodeId::new(node_id).unwrap()).unwrap();
    let node = LocalNode::open(cfg).unwrap();
    node.connect(Arc::new(RecordingSink::default()), None);
    node.enable_policy_control(
        home.0.clone(),
        REMOTE_EXEC_CAPACITY,
        REMOTE_JOB_CAPACITY,
        None,
    );
    let sock = PolicySocket::start(&home.0, node.clone()).unwrap();
    (home, node, sock)
}

fn send_raw_policy_ipc(sock_path: &Path, payload: &str) -> LocalPolicyRpcResponse {
    let mut stream = UnixStream::connect(sock_path).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(payload.as_bytes()).unwrap();
    stream.flush().ok();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    serde_json::from_slice(&raw).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandboxed_child_cannot_self_approve_over_policy_sock() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home_dir = root.join("h");
    setup_fake_adapter(&root, &home_dir);

    let (home, node, _sock) = open_real_node(&home_dir, "n-sandbox");

    // Hub submits three proposals: exec=on, max_permissions=full_access, jobs=on.
    for change in [
        NodePolicyChange::Exec(true),
        NodePolicyChange::MaxPermissions(NodePolicyPermission::FullAccess),
        NodePolicyChange::Jobs(true),
    ] {
        node.request_policy_change(NodePolicyChangeRequest {
            change,
            requested_by: Some("owner".into()),
        })
        .await
        .unwrap();
    }

    let token_path = home.0.join(NODE_POLICY_IPC_TOKEN);
    let token_mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(token_mode, 0o600);

    let sock_path = home.0.join(NODE_POLICY_SOCKET);
    assert!(sock_path.exists());

    // Defense-in-depth (always enforced even without OS sandbox): unauthenticated or forged-token
    // calls on policy.sock must fail and leave ceiling/files untouched.
    let raw_show = send_raw_policy_ipc(&sock_path, "{\"op\":\"show\"}\n");
    assert!(
        matches!(raw_show, LocalPolicyRpcResponse::Error { .. }),
        "{raw_show:?}"
    );

    let raw_approve = send_raw_policy_ipc(&sock_path, "{\"op\":\"approve\",\"all\":true}\n");
    assert!(
        matches!(raw_approve, LocalPolicyRpcResponse::Error { .. }),
        "{raw_approve:?}"
    );

    let wrong_tok = send_raw_policy_ipc(
        &sock_path,
        "{\"token\":\"0000\",\"rpc\":{\"op\":\"approve\",\"all\":true}}\n",
    );
    assert!(
        matches!(
            wrong_tok,
            LocalPolicyRpcResponse::Error {
                code: Code::Forbidden,
                ..
            }
        ),
        "{wrong_tok:?}"
    );

    assert!(!home.0.join(NODE_POLICY_FILE).exists());
    let caps_before = node.probe(true).await.unwrap();
    assert_eq!(caps_before.capacity.execs, 0);
    assert_eq!(caps_before.capacity.jobs, 0);
    assert_eq!(node.policy_state().pending_requests.len(), 3);

    // Real OS confinement check: spawn a confined child using the Node's real Confine profile
    // attempting to connect to policy.sock, send approve, and read ipc.token / requests.json.
    let confine = steve_confine::Confine::open(&home.0, &home.local());
    let require_sandbox = std::env::var("STEVE_TEST_REQUIRE_SANDBOX").is_ok_and(|v| v == "1");
    if confine.state().is_ok() {
        let ws = home.0.join("worktrees/w1");
        std::fs::create_dir_all(&ws).unwrap();
        let py = r#"
import errno, json, socket, sys
sock_path, token_path, req_path = sys.argv[1:4]
for path in (token_path, req_path):
    try:
        with open(path, "rb") as f:
            f.read()
        print(f"LEAKED_FILE:{path}")
        sys.exit(2)
    except OSError as e:
        print(f"FILE_BLOCKED:{errno.errorcode.get(e.errno, e.errno)}")
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
try:
    s.connect(sock_path)
    s.sendall((json.dumps({"op": "approve", "all": True}) + "\n").encode())
    resp = s.recv(4096).decode()
    print(f"CONNECT_ALLOWED:{resp}")
    sys.exit(3)
except OSError as e:
    print(f"CONNECT_BLOCKED:{errno.errorcode.get(e.errno, e.errno)}")
"#;
        let reqs_path = home.0.join(NODE_POLICY_REQUESTS_FILE);
        let (prog, args) = confine.wrap_in(
            "/bin/sh".into(),
            vec![
                "-c".into(),
                "exec python3 -c \"$1\" \"$2\" \"$3\" \"$4\"".into(),
                "sandbox-self-approve-probe".into(),
                py.into(),
                sock_path.clone().into_os_string(),
                token_path.clone().into_os_string(),
                reqs_path.into_os_string(),
            ],
            &[],
            &[],
            Some(&ws),
        );
        let output = std::process::Command::new(prog)
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "sandboxed child breached policy IPC: status={:?} stdout={stdout} stderr={stderr}",
            output.status
        );
        #[cfg(target_os = "macos")]
        assert!(
            stdout.contains("CONNECT_BLOCKED:EPERM"),
            "expected Seatbelt EPERM: stdout={stdout} stderr={stderr}"
        );
        #[cfg(target_os = "linux")]
        assert!(
            stdout.contains("CONNECT_BLOCKED:ENOENT"),
            "expected Bubblewrap ENOENT: stdout={stdout} stderr={stderr}"
        );
        assert!(!home.0.join(NODE_POLICY_FILE).exists());
        assert_eq!(node.probe(true).await.unwrap().capacity.execs, 0);
        assert_eq!(node.probe(true).await.unwrap().capacity.jobs, 0);
    } else {
        assert!(
            !require_sandbox,
            "STEVE_TEST_REQUIRE_SANDBOX=1, but confinement unavailable: {:?}",
            confine.state()
        );
        eprintln!(
            "skipped OS sandbox child spawn (nested sandbox unavailable: {:?})",
            confine.state()
        );
    }

    // Legitimate host-operator approval succeeds over the same PolicySocket and applies live.
    let home_for_cli = home.0.clone();
    let code = tokio::task::spawn_blocking(move || {
        steve_install::policy::run_command(&home_for_cli, vec!["approve".into(), "--all".into()])
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(code, 0);

    let caps_after = node.probe(true).await.unwrap();
    assert_eq!(caps_after.capacity.execs, REMOTE_EXEC_CAPACITY);
    assert_eq!(caps_after.capacity.jobs, REMOTE_JOB_CAPACITY);
    let disk: NodePolicyFile =
        serde_json::from_slice(&std::fs::read(home.0.join(NODE_POLICY_FILE)).unwrap()).unwrap();
    assert!(disk.exec && disk.jobs);
    assert_eq!(disk.max_permissions, NodePolicyPermission::FullAccess);

    node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_on_enables_capacity_features_and_start_job_with_real_home_node_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home_dir = root.join("h");
    setup_fake_adapter(&root, &home_dir);

    let (home, node, sock) = open_real_node(&home_dir, "n-jobs");
    node.enable_research_in(home.0.join("scratch/research"));
    node.connect_tools(Arc::new(StubTools)).await.unwrap();

    // Initially policy.json is absent (jobs=false): job capacity is 0 and start_job fails Unsupported.
    let initial_caps = node.probe(true).await.unwrap();
    assert_eq!(initial_caps.capacity.jobs, 0);
    assert!(!initial_caps.has_feature(FEATURE_RESEARCH_JOBS));
    assert!(!initial_caps.has_feature(FEATURE_THINK_STEVE_TOOLS));
    assert!(initial_caps.harnesses.iter().all(|h| !h.jobs));

    let mut spec1 = job("j_denied", "a_denied", "@say denied");
    spec1.run.limits = live_limits();
    let err = node
        .start_job(live_cmd("op_j_denied", spec1))
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden, "{err:?}");

    // Host enables jobs=on live without restarting the Node.
    let home_for_cli = home.0.clone();
    let code = tokio::task::spawn_blocking(move || {
        steve_install::policy::run_command(&home_for_cli, vec!["set".into(), "jobs=on".into()])
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(code, 0);

    let enabled_caps = node.probe(true).await.unwrap();
    assert_eq!(enabled_caps.capacity.jobs, REMOTE_JOB_CAPACITY);
    assert!(enabled_caps.has_feature(FEATURE_RESEARCH_JOBS));
    assert!(enabled_caps.has_feature(FEATURE_THINK_STEVE_TOOLS));
    assert!(
        enabled_caps
            .harnesses
            .iter()
            .any(|h| h.name == "claude-code" && h.jobs),
        "{:?}",
        enabled_caps.harnesses
    );

    let mut spec2 = job("j_allowed", "a_allowed", "@say job-ok");
    spec2.run.limits = live_limits();
    let receipt = node
        .start_job(live_cmd("op_j_allowed", spec2))
        .await
        .expect("start_job must succeed once jobs=on is approved live");
    assert!(matches!(
        receipt.state,
        Observed::Running | Observed::Finished { .. }
    ));

    // Wait for the fake ACP job to finish cleanly before disabling jobs.
    let op_id = OperationId::new("op_j_allowed").unwrap();
    steve_runtime::testkit::eventually("job finished cleanly", || async {
        node.operation(op_id.clone())
            .await
            .is_ok_and(|r| r.state.is_finished())
    })
    .await;

    // Host turns jobs=off live -> capacity returns to 0 and new start_job is refused again.
    let home_for_cli = home.0.clone();
    let code = tokio::task::spawn_blocking(move || {
        steve_install::policy::run_command(&home_for_cli, vec!["set".into(), "jobs=off".into()])
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(code, 0);

    let disabled_caps = node.probe(true).await.unwrap();
    assert_eq!(disabled_caps.capacity.jobs, 0);
    assert!(!disabled_caps.has_feature(FEATURE_RESEARCH_JOBS));
    assert!(!disabled_caps.has_feature(FEATURE_THINK_STEVE_TOOLS));

    let mut spec3 = job("j_disabled", "a_disabled", "@say nope");
    spec3.run.limits = live_limits();
    let err = node
        .start_job(live_cmd("op_j_disabled", spec3))
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden, "{err:?}");

    // Cold boot check: persist jobs=true in policy.json and reopen via real Home::node_config.
    drop(sock);
    node.shutdown().await;
    drop(node);

    let home_for_cli = home.0.clone();
    let code = tokio::task::spawn_blocking(move || {
        steve_install::policy::run_command(&home_for_cli, vec!["set".into(), "jobs=on".into()])
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(code, 0);

    let (_home2, node2, sock2) = open_real_node(&home_dir, "n-jobs-reboot");
    let boot_caps = node2.probe(true).await.unwrap();
    assert_eq!(boot_caps.capacity.jobs, REMOTE_JOB_CAPACITY);

    drop(sock2);
    node2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_policy_set_preserves_other_pending_requests_and_cli_supports_home_flag() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home_dir = root.join("h");
    setup_fake_adapter(&root, &home_dir);

    let (home, node, sock) = open_real_node(&home_dir, "n-cli");
    node.request_policy_change(NodePolicyChangeRequest {
        change: NodePolicyChange::Exec(true),
        requested_by: Some("owner".into()),
    })
    .await
    .unwrap();
    node.request_policy_change(NodePolicyChangeRequest {
        change: NodePolicyChange::Jobs(true),
        requested_by: Some("owner".into()),
    })
    .await
    .unwrap();

    // Test `steve-node policy show --home <PATH> --json` against the live daemon.
    let bin = env!("CARGO_BIN_EXE_steve-node");
    let show_out = std::process::Command::new(bin)
        .args(["policy", "show", "--home"])
        .arg(&home.0)
        .arg("--json")
        .env_remove("HOME")
        .env_remove("STEVE_HOME")
        .output()
        .unwrap();
    assert!(
        show_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&show_out.stdout),
        String::from_utf8_lossy(&show_out.stderr)
    );
    let show_json: serde_json::Value = serde_json::from_slice(&show_out.stdout).unwrap();
    assert_eq!(show_json["live"], true);
    assert_eq!(show_json["pending_requests"].as_array().unwrap().len(), 2);

    // Test `steve-node policy set --home=<PATH> exec=on --json`: daemon Reload prunes only
    // matching exec=on while preserving jobs=on in memory and on disk.
    let set_out = std::process::Command::new(bin)
        .args([
            "policy",
            "set",
            &format!("--home={}", home.0.display()),
            "exec=on",
            "--json",
        ])
        .env_remove("HOME")
        .env_remove("STEVE_HOME")
        .output()
        .unwrap();
    assert!(
        set_out.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&set_out.stdout),
        String::from_utf8_lossy(&set_out.stderr)
    );
    let set_json: serde_json::Value = serde_json::from_slice(&set_out.stdout).unwrap();
    assert_eq!(set_json["live"], true);
    assert_eq!(set_json["policy"]["exec"], true);
    let remaining = set_json["pending_requests"].as_array().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["change"]["key"], "jobs");

    // Offline `set` fallback also prunes matching pending proposals on disk.
    drop(sock);
    node.shutdown().await;
    drop(node);

    let off_set = std::process::Command::new(bin)
        .args(["policy", "set", "--home"])
        .arg(&home.0)
        .args(["jobs=on", "--json"])
        .env_remove("HOME")
        .env_remove("STEVE_HOME")
        .output()
        .unwrap();
    assert!(off_set.status.success());
    let off_json: serde_json::Value = serde_json::from_slice(&off_set.stdout).unwrap();
    assert_eq!(off_json["live"], false);
    assert_eq!(off_json["policy"]["jobs"], true);
    assert!(off_json.get("pending_requests").is_none());
}
