//! LocalNode's commands ([`WorkspaceExecutor::exec`]) with real processes: exit codes and output,
//! the deadline that takes what the command started with it, output that never blocks the
//! command, and a Node that dies while one runs (unknown, never run again).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use steve_runtime::testkit::{eventually, eventually_sync, on_timeout};

use steve_acp::AcpConfig;
use steve_node::{LocalNode, NodeConfig, Root, Storage};
use steve_node_api::testkit::RecordingSink;
use steve_node_api::testkit::build::{cmd, limits, policy};
use steve_node_api::*;

struct T {
    _dir: Option<tempfile::TempDir>,
    root: PathBuf,
}

impl T {
    fn new() -> T {
        let dir = tempfile::tempdir().unwrap();
        let mut t = T::at(dir.path());
        t._dir = Some(dir);
        t
    }

    fn at(root: &Path) -> T {
        std::fs::create_dir_all(root.join("work/proj/sub")).unwrap();
        T {
            root: root.to_path_buf(),
            _dir: None,
        }
    }

    fn config(&self, execs: u32) -> NodeConfig {
        let root = self.root.clone();
        NodeConfig {
            ceiling: steve_node::PolicyCeiling::unlimited(),
            node: NodeId::new("hub").unwrap(),
            home: root.join("node"),
            acp: AcpConfig {
                declared: Default::default(),
                adapters: HashMap::new(),
                node: "node".into(),
                claude_executable: "claude".into(),
                claude_config_dir: None,
                steve_home: root.join("steve"),
                codex_home: root.join("codex"),
                user_home: root.clone(),
                version: "test".into(),
            },
            roots: vec![Root {
                id: RootId::new("work").unwrap(),
                path: root.join("work"),
                display: "~/work".into(),
                access: RootAccess::ReadWrite,
                category: None,
            }],
            capacity: Capacity {
                sessions: 0,
                jobs: 0,
                execs,
            },
            storage: Storage::default(),
        }
    }

    fn node(&self) -> LocalNode {
        let n = LocalNode::open(self.config(4)).unwrap();
        n.connect(Arc::new(RecordingSink::default()), None);
        n
    }
}

fn wall() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn now_cmd<B>(op: &str, body: B) -> Command<B> {
    let mut c = cmd(op, body);
    c.issued_at = Timestamp(wall());
    c.accept_before = Timestamp(wall() + 60_000);
    c
}

async fn finished(n: &LocalNode, op: &str) -> Observed {
    let observed = std::sync::Mutex::new(None);
    eventually(
        on_timeout(|| async {
            let state = n
                .operation(OperationId::new(op).unwrap())
                .await
                .map(|r| r.state);
            format!("operation finished: op={op}, state={state:?}")
        }),
        || async {
            let r = n.operation(OperationId::new(op).unwrap()).await.unwrap();
            if r.state.is_finished() {
                *observed.lock().unwrap() = Some(r.state);
                return true;
            }
            false
        },
    )
    .await;
    observed
        .into_inner()
        .unwrap()
        .expect("finished receipt snapshot")
}

const RESOURCE: &str = "project:p1";

/// The project directory prepared as a workspace.
async fn workspace(n: &LocalNode) -> WorkspaceRef {
    n.prepare_workspace(now_cmd(
        "op_prep",
        Prepare {
            resource: RESOURCE.into(),
            kind: PrepareKind::Existing {
                dir: RootPath {
                    root: RootId::new("work").unwrap(),
                    rel: RelPath::new("proj").unwrap(),
                },
            },
        },
    ))
    .await
    .unwrap();
    match finished(n, "op_prep").await {
        Observed::Finished {
            result: Some(OperationResult::Workspace(v)),
            ..
        } => v.workspace,
        other => panic!("prepare: {other:?}"),
    }
}

fn spec(w: &WorkspaceRef, command: &str, within: Duration) -> ExecSpec {
    ExecSpec {
        workspace: w.clone(),
        command: command.into(),
        cwd: None,
        policy: policy(),
        limits: Limits {
            deadline: Timestamp(wall() + within.as_millis() as i64),
            max_output_bytes: 64 * 1024,
            ..limits()
        },
        env: vec![],
        secrets: vec![],
        unsandboxed: false,
        env_mode: ExecEnvMode::Inherit,
    }
}

/// Runs `s` as `op` and waits for its end: the outcome and the result.
async fn run(n: &LocalNode, op: &str, s: ExecSpec) -> (Outcome, ExecResult) {
    n.exec(now_cmd(op, s)).await.unwrap();
    match finished(n, op).await {
        Observed::Finished {
            outcome,
            result: Some(OperationResult::Exec(r)),
            ..
        } => (outcome, r),
        other => panic!("{op}: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exit_code_and_output() {
    let t = T::new();
    let n = t.node();
    let w = workspace(&n).await;
    let (o, r) = run(
        &n,
        "op_x1",
        spec(
            &w,
            "echo out; echo err >&2; pwd; exit 3",
            Duration::from_secs(10),
        ),
    )
    .await;
    assert_eq!(o, Outcome::Succeeded, "it ran to its end");
    assert_eq!(r.exit_code, Some(3));
    let proj = t.root.join("work/proj").canonicalize().unwrap();
    assert_eq!(r.stdout, format!("out\n{}\n", proj.display()));
    assert_eq!(r.stderr, "err\n");
    assert!(!r.truncated);

    // plain env goes in, the Hub's own control variables never do, stdin is empty
    let mut s = spec(
        &w,
        "echo \"$FOO ${STEVE_UPGRADE_ID-none}\"; cat; pwd",
        Duration::from_secs(10),
    );
    s.env = vec![
        ("FOO".into(), "bar".into()),
        ("STEVE_UPGRADE_ID".into(), "u1".into()),
    ];
    s.cwd = Some(RelPath::new("sub").unwrap());
    let (_, r) = run(&n, "op_x2", s).await;
    assert_eq!(
        r.stdout,
        format!("bar none\n{}\n", proj.join("sub").display())
    );
    // the same command again is the same operation: its answer, not a second run
    let count = t.root.join("count");
    let c = now_cmd(
        "op_x3",
        spec(
            &w,
            &format!("echo once >> '{}'", count.display()),
            Duration::from_secs(10),
        ),
    );
    n.exec(c.clone()).await.unwrap();
    finished(&n, "op_x3").await;
    assert!(n.exec(c).await.unwrap().state.is_finished());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(std::fs::read_to_string(&count).unwrap(), "once\n");

    // a directory that leads out of the workspace is refused
    std::os::unix::fs::symlink("/", t.root.join("work/proj/sub/out")).unwrap();
    let mut s = spec(&w, "true", Duration::from_secs(10));
    s.cwd = Some(RelPath::new("sub/out").unwrap());
    assert_eq!(
        n.exec(now_cmd("op_x4", s)).await.unwrap_err().code,
        Code::Forbidden
    );
    n.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_deadline_takes_what_the_command_started() {
    let t = T::new();
    let n = t.node();
    let w = workspace(&n).await;
    // Both fixtures report a real descendant after spawning it. The first leader exits; the
    // second waits so that the command itself hits its deadline.
    let spawn = "/bin/sleep 30 & printf '%s\\n' \"$!\"";
    let t0 = Instant::now();
    let (o, r) = run(&n, "op_d1", spec(&w, spawn, Duration::from_millis(800))).await;
    assert_eq!((o, r.exit_code), (Outcome::Succeeded, Some(0)));
    let exited_child: libc::pid_t = r.stdout.trim().parse().expect("first descendant PID");
    let (o, r) = run(
        &n,
        "op_d2",
        spec(&w, &format!("{spawn}; wait"), Duration::from_millis(500)),
    )
    .await;
    assert_eq!((o, r.exit_code), (Outcome::TimedOut, None));
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    let timed_out_child: libc::pid_t = r.stdout.trim().parse().expect("second descendant PID");
    for pid in [exited_child, timed_out_child] {
        eventually_sync(format!("descendant {pid} to be gone"), || {
            let rc = unsafe { libc::kill(pid, 0) };
            rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        })
        .await;
    }
    n.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lot_of_stderr_does_not_block() {
    let t = T::new();
    let n = t.node();
    let w = workspace(&n).await;
    let (o, r) = run(
        &n,
        "op_s1",
        spec(
            &w,
            "head -c 300000 /dev/zero | tr '\\0' x >&2; echo done",
            Duration::from_secs(10),
        ),
    )
    .await;
    assert_eq!((o, r.exit_code), (Outcome::Succeeded, Some(0)));
    assert_eq!(r.stdout, "done\n");
    assert_eq!(r.stderr.len(), 64 * 1024, "kept up to the bound");
    assert!(r.stderr.bytes().all(|b| b == b'x'));
    assert!(r.truncated);
    n.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_node_cannot_do_is_refused_before_it_is_taken() {
    // no command capacity: commands are not this Node's
    let none = T::new();
    let n = LocalNode::open(none.config(0)).unwrap();
    n.connect(Arc::new(RecordingSink::default()), None);
    let w = workspace(&n).await;
    let e = n
        .exec(now_cmd("op_r1", spec(&w, "true", Duration::from_secs(5))))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unsupported);
    n.shutdown().await;
    let t = T::new();
    let n = t.node();
    // another Node's workspace, a past deadline, a workspace never prepared
    let mut other = w.clone();
    other.node = NodeId::new("n2").unwrap();
    let e = n
        .exec(now_cmd(
            "op_r2",
            spec(&other, "true", Duration::from_secs(5)),
        ))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Forbidden);
    let mut s = spec(&w, "true", Duration::from_secs(5));
    s.limits.deadline = Timestamp(wall() - 1);
    assert_eq!(
        n.exec(now_cmd("op_r3", s)).await.unwrap_err().code,
        Code::Stale
    );
    let mut ghost = w.clone();
    ghost.id = WorkspaceId::new(derived_id("w", "project:none")).unwrap();
    assert_eq!(
        n.exec(now_cmd(
            "op_r4",
            spec(&ghost, "true", Duration::from_secs(5))
        ))
        .await
        .unwrap_err()
        .code,
        Code::Invalid
    );
    // a running command keeps its workspace: no tidy meanwhile
    let w = workspace(&n).await;
    n.exec(now_cmd(
        "op_r5",
        spec(&w, "sleep 2", Duration::from_secs(10)),
    ))
    .await
    .unwrap();
    let view = n.workspace(w.clone()).await.unwrap();
    let e = n
        .tidy_workspace(now_cmd(
            "op_tidy",
            Tidy {
                workspace: w.clone(),
                expected: view.revision,
                keep_branch: true,
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Busy);
    finished(&n, "op_r5").await;
    n.shutdown().await;
}

// ── secrets (N0e-E7) ──

const TOKEN: &str = "inj-T0ken-value-5521";

fn secret(id: &str, how: SecretDelivery) -> SecretRef {
    SecretRef { id: id.into(), how }
}

/// Every byte under `dir` (the journal, its WAL, whatever else), for the leak check.
fn all_bytes(dir: &Path) -> Vec<u8> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(all_bytes(&p));
        } else if let Ok(b) = std::fs::read(&p) {
            out.extend(b);
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secrets_reach_the_command_and_leave_nothing_behind() {
    let t = T::new();
    let n = t.node();
    let hub = Arc::new(steve_node_api::testkit::FakeSecrets::default());
    n.connect_secrets(hub.clone());
    let w = workspace(&n).await;
    let caps = n.probe(false).await.unwrap();
    assert!(caps.features.iter().any(|f| f == FEATURE_SECRET_FILE));

    // env; stderr too; printed as it is
    hub.give("op_e1", "令牌", TOKEN.as_bytes());
    let mut s = spec(
        &w,
        "echo \"t=$TOK\"; echo err \"$TOK\" >&2",
        Duration::from_secs(10),
    );
    s.secrets = vec![secret("令牌", SecretDelivery::Env { name: "TOK".into() })];
    let (o, r) = run(&n, "op_e1", s).await;
    assert_eq!((o, r.exit_code), (Outcome::Succeeded, Some(0)), "{r:?}");
    assert_eq!(r.stdout, format!("t={TOKEN}\n"));
    assert_eq!(r.stderr, format!("err {TOKEN}\n"));

    // stdin, and the same secret in env as well: taken once
    hub.give("op_e2", "密码", TOKEN.as_bytes());
    let mut s = spec(
        &w,
        "read -r x; [ \"$x\" = \"$EXPECT\" ] && echo same; echo \"$x\"",
        Duration::from_secs(10),
    );
    s.secrets = vec![
        secret("密码", SecretDelivery::Stdin),
        secret(
            "密码",
            SecretDelivery::Env {
                name: "EXPECT".into(),
            },
        ),
    ];
    let (_, r) = run(&n, "op_e2", s).await;
    assert_eq!(r.stdout, format!("same\n{TOKEN}\n"), "{r:?}");

    // a file: private, gone once the command ended
    let stat_mode = if cfg!(target_os = "macos") {
        "stat -f '%Lp'"
    } else {
        "stat -c '%a'"
    };
    hub.give("op_e3", "私钥", TOKEN.as_bytes());
    let mut s = spec(
        &w,
        &format!(
            "echo \"path=$KEYF\"; {stat_mode} \"$KEYF\"; {stat_mode} \"$(dirname \"$KEYF\")\"; cat \"$KEYF\"; echo; dirname \"$KEYF\" > '{}'",
            t.root.join("where").display()
        ),
        Duration::from_secs(10),
    );
    s.secrets = vec![secret("私钥", SecretDelivery::File { env: "KEYF".into() })];
    let (_, r) = run(&n, "op_e3", s).await;
    let lines: Vec<&str> = r.stdout.lines().collect();
    let dir = std::fs::read_to_string(t.root.join("where")).unwrap();
    assert_eq!(
        lines,
        [
            format!("path={}/KEYF", dir.trim()).as_str(),
            "600",
            "700",
            TOKEN
        ],
        "{r:?}"
    );
    assert!(
        !Path::new(dir.trim()).exists(),
        "the temp directory is gone"
    );

    // the deadline: the file goes with the command
    hub.give("op_e4", "k", TOKEN.as_bytes());
    let mut s = spec(
        &w,
        &format!(
            "dirname \"$F\" > '{}'; sleep 30",
            t.root.join("where2").display()
        ),
        Duration::from_millis(600),
    );
    s.secrets = vec![secret("k", SecretDelivery::File { env: "F".into() })];
    let (o, _) = run(&n, "op_e4", s).await;
    assert_eq!(o, Outcome::TimedOut);
    let dir = std::fs::read_to_string(t.root.join("where2")).unwrap();
    assert!(!Path::new(dir.trim()).exists());

    // a value the command uses without printing it
    let unprinted = "unprinted-value-5521";
    hub.give("op_e5", "k", unprinted.as_bytes());
    let mut s = spec(&w, "[ -n \"$K\" ] && echo set", Duration::from_secs(10));
    s.secrets = vec![secret("k", SecretDelivery::Env { name: "K".into() })];
    let (_, r) = run(&n, "op_e5", s).await;
    assert_eq!(r.stdout, "set\n", "{r:?}");

    n.shutdown().await;
    drop(n);
    // the Node keeps what a command printed (its receipt) and no value otherwise: not in the
    // journal, its WAL or anything else, in no form
    let kept = all_bytes(&t.root.join("node"));
    assert!(!kept.is_empty());
    assert!(
        !contains(&kept, unprinted.as_bytes()),
        "a secret in the Node's home"
    );
    assert!(!contains(&kept, hex::encode(unprinted).as_bytes()));
    assert!(!contains(&kept, hex::encode(TOKEN).as_bytes()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_secret_is_taken_once_for_its_own_command() {
    let t = T::new();
    let n = t.node();
    let w = workspace(&n).await;
    let ran = t.root.join("ran");
    let cmd = format!("echo ran >> '{}'", ran.display());
    let with = |op: &str| {
        let mut s = spec(&w, &cmd, Duration::from_secs(10));
        s.secrets = vec![secret("令牌", SecretDelivery::Env { name: "T".into() })];
        (op.to_string(), s)
    };
    let failed = |st: Observed| match st {
        Observed::Finished {
            outcome: Outcome::Failed,
            error: Some(e),
            ..
        } => e,
        other => panic!("{other:?}"),
    };
    // no channel to the Hub: it fails, and nothing runs
    let (op, s) = with("op_t0");
    n.exec(now_cmd(&op, s)).await.unwrap();
    failed(finished(&n, &op).await);

    let hub = Arc::new(steve_node_api::testkit::FakeSecrets::default());
    n.connect_secrets(hub.clone());
    hub.give("op_t1", "令牌", TOKEN.as_bytes());
    // another command naming it: denied, not run
    let (op, s) = with("op_t2");
    n.exec(now_cmd(&op, s)).await.unwrap();
    assert_eq!(failed(finished(&n, &op).await).code, Code::Invalid);
    // its own command: taken, run
    let (op, s) = with("op_t1");
    let c = now_cmd(&op, s);
    n.exec(c.clone()).await.unwrap();
    assert!(matches!(
        finished(&n, &op).await,
        Observed::Finished {
            outcome: Outcome::Succeeded,
            ..
        }
    ));
    // sent again: its receipt, no second take, no second run
    assert!(n.exec(c).await.unwrap().state.is_finished());
    assert_eq!(hub.taken().len(), 1);
    // a replay under a new command: already taken
    let (op, s) = with("op_t3");
    n.exec(now_cmd(&op, s)).await.unwrap();
    let e = failed(finished(&n, &op).await);
    assert!(e.to_string().contains("already taken"), "{e}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(std::fs::read_to_string(&ran).unwrap(), "ran\n");

    // a header is a push's; names must be variables, used once
    for bad in [
        vec![secret(
            "x",
            SecretDelivery::Header {
                name: "Authorization".into(),
            },
        )],
        vec![secret("x", SecretDelivery::Env { name: "A=B".into() })],
        vec![secret("x", SecretDelivery::File { env: "../x".into() })],
        vec![
            secret("x", SecretDelivery::Env { name: "A".into() }),
            secret("y", SecretDelivery::File { env: "A".into() }),
        ],
        vec![
            secret("x", SecretDelivery::Stdin),
            secret("y", SecretDelivery::Stdin),
        ],
    ] {
        let mut s = spec(&w, "true", Duration::from_secs(10));
        s.secrets = bad;
        let e = n.exec(now_cmd("op_bad", s)).await.unwrap_err();
        assert_eq!(e.code, Code::Invalid, "{e}");
    }
    n.shutdown().await;
}

// ── a real crash: the Node is a child process killed with SIGKILL ──

/// Runs in a child process (see `a_node_that_dies_while_a_command_runs_never_runs_it_again`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_exec_process() {
    let Ok(root) = std::env::var("STEVE_EXEC_CHILD_ROOT") else {
        return;
    };
    let t = T::at(Path::new(&root));
    let n = t.node();
    let w = workspace(&n).await;
    let runs = Path::new(&root).join("runs");
    n.exec(now_cmd(
        "op_crash",
        spec(
            &w,
            &format!("echo ran >> '{}'; sleep 60", runs.display()),
            Duration::from_secs(120),
        ),
    ))
    .await
    .unwrap();
    eventually_sync(
        on_timeout(|| async { format!("command wrote its marker: {}", runs.display()) }),
        || {
            if runs.exists() {
                return true;
            }
            false
        },
    )
    .await;
    std::fs::write(Path::new(&root).join("ready"), "").unwrap();
    tokio::time::sleep(Duration::from_secs(120)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_dies_while_a_command_runs_never_runs_it_again() {
    let t = T::new();
    let mut child = steve_runtime::testkit::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_exec_process", "--nocapture"])
        .env("STEVE_EXEC_CHILD_ROOT", &t.root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    eventually_sync(
        on_timeout(|| async { format!("child never got ready: {}", t.root.display()) }),
        || {
            if t.root.join("ready").exists() {
                return true;
            }
            false
        },
    )
    .await;
    child.simulate_crash().unwrap();
    let runs = || std::fs::read_to_string(t.root.join("runs")).unwrap();
    assert_eq!(runs(), "ran\n");

    // the command's group outlived the Node: after the restart it is unknown, and stays so
    let n = t.node();
    let op = OperationId::new("op_crash").unwrap();
    let r = n.operation(op.clone()).await.unwrap();
    assert_eq!(r.state.state_name(), "unknown", "{:?}", r.state);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        n.operation(op.clone()).await.unwrap().state.state_name(),
        "unknown"
    );
    assert_eq!(runs(), "ran\n", "never run a second time");
    // asking again with the same operation gives what the Node knows, nothing new runs
    let w = WorkspaceRef {
        node: NodeId::new("hub").unwrap(),
        id: WorkspaceId::new(derived_id("w", RESOURCE)).unwrap(),
    };
    let r = n
        .exec(now_cmd(
            "op_crash",
            spec(&w, "echo again", Duration::from_secs(5)),
        ))
        .await;
    assert!(r.is_err(), "other content under the same id is a conflict");

    // recover stops what is left; it ends interrupted, and the workspace is free again
    let stored = rusqlite::Connection::open(t.root.join("node/node.sqlite3"))
        .unwrap()
        .query_row("SELECT digest FROM ops WHERE id='op_crash'", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap();
    n.recover(now_cmd(
        "op_recover",
        Recover {
            target: op.clone(),
            expected: Digest::new(stored).unwrap(),
            reason: "the node died".into(),
        },
    ))
    .await
    .unwrap();
    let s = finished(&n, "op_recover").await;
    assert!(
        matches!(
            s,
            Observed::Finished {
                outcome: Outcome::Succeeded,
                ..
            }
        ),
        "{s:?}"
    );
    assert!(matches!(
        n.operation(op).await.unwrap().state,
        Observed::Finished {
            outcome: Outcome::Interrupted,
            ..
        }
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(runs(), "ran\n");
    let (o, _) = run(&n, "op_after", spec(&w, "true", Duration::from_secs(5))).await;
    assert_eq!(o, Outcome::Succeeded);
    n.shutdown().await;
}

/// A command runs in the OS sandbox (path model S12, first stage): it cannot read the Hub's
/// signing keys or the Node's journal under the homes, nor change Steve's programs; it works in its
/// workspace as before.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_cannot_reach_the_control_plane() {
    let t = T::new();
    let steve = t.root.join("steve");
    std::fs::create_dir_all(steve.join("signing")).unwrap();
    std::fs::create_dir_all(steve.join("releases")).unwrap();
    std::fs::write(steve.join("signing/identity.json"), "k").unwrap();
    std::fs::write(steve.join("steve.env"), "STEVE_X=1").unwrap();
    let n = t.node();
    if !steve_confine::seatbelt_works() {
        eprintln!("skipped: no seatbelt here (inside a sandbox already?)");
        return;
    }
    assert_eq!(n.confinement(), Ok("seatbelt"));
    let w = workspace(&n).await;
    let s = steve.display();
    let journal = t.root.join("node/node.sqlite3");
    for (i, cmd) in [
        format!("cat {s}/signing/identity.json"),
        format!("cat {s}/steve.env"),
        format!("head -c1 {}", journal.display()),
        format!("touch {s}/releases/x"),
    ]
    .iter()
    .enumerate()
    {
        let (_, r) = run(
            &n,
            &format!("op_c{i}"),
            spec(&w, cmd, Duration::from_secs(10)),
        )
        .await;
        assert_ne!(r.exit_code, Some(0), "{cmd}: {r:?}");
    }
    let (_, r) = run(
        &n,
        "op_ok",
        spec(&w, "echo hi > f && cat f", Duration::from_secs(10)),
    )
    .await;
    assert_eq!((r.exit_code, r.stdout.as_str()), (Some(0), "hi\n"), "{r:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_exec_rejects_unknown_guarantees_and_denies_workspace_writes() {
    let t = T::new();
    let n = t.node();
    let w = workspace(&n).await;

    // Unknown sandbox guarantees are rejected rather than downgraded.
    let mut bad = spec(&w, "true", Duration::from_secs(5));
    bad.policy.sandbox = SandboxRequirement::Required {
        guarantees: vec!["no-network".into()],
    };
    let err = n.exec(now_cmd("op_bad_sb", bad)).await.unwrap_err();
    assert_eq!(err.code, Code::Unsupported);

    if cfg!(target_os = "macos") && !steve_confine::seatbelt_works() {
        eprintln!("skipped: no seatbelt here");
        return;
    }
    if cfg!(target_os = "linux") && !steve_confine::bwrap_works() {
        eprintln!("skipped: no bwrap here");
        return;
    }

    let caps = n.probe(false).await.unwrap();
    assert!(caps.supports_exec_readonly_sandbox());

    std::fs::write(t.root.join("work/proj/hello.txt"), "readonly-ok\n").unwrap();

    let mut ro_read = spec(&w, "cat hello.txt", Duration::from_secs(10));
    ro_read.policy.sandbox = SandboxRequirement::Required {
        guarantees: vec![SANDBOX_FS_READONLY.into()],
    };
    let (outcome, read_res) = run(&n, "op_ro_read", ro_read).await;
    assert_eq!(outcome, Outcome::Succeeded);
    assert_eq!(read_res.exit_code, Some(0));
    assert_eq!(read_res.stdout, "readonly-ok\n");

    let mut ro_write = spec(&w, "touch blocked_write.txt", Duration::from_secs(10));
    ro_write.policy.sandbox = SandboxRequirement::Required {
        guarantees: vec![SANDBOX_FS_READONLY.into()],
    };
    let (_, write_res) = run(&n, "op_ro_write", ro_write).await;
    assert_ne!(write_res.exit_code, Some(0));
    assert!(!t.root.join("work/proj/blocked_write.txt").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn minimal_env_and_unsandboxed_policy_contract_are_enforced_by_node() {
    let t = T::new();
    let n = t.node();
    let caps = n.probe(true).await.unwrap();
    assert!(
        caps.supports_exec_policy_contract(),
        "node must advertise exec-policy-contract-v1: {:?}",
        caps.features
    );
    let w = workspace(&n).await;

    // 1. unsandboxed=true without FullAccess is refused with Code::Invalid.
    // 1. unsandboxed=true with permissions != FullAccess is refused.
    let mut bad_perm = spec(&w, "true", Duration::from_secs(5));
    bad_perm.unsandboxed = true;
    bad_perm.env_mode = ExecEnvMode::Minimal;
    bad_perm.policy.permissions = PermissionMode::Ask;
    let err = n
        .exec(now_cmd("op_unsbx_bad_perm", bad_perm))
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Invalid, "{err:?}");

    // 1b. unsandboxed=true with env_mode=Inherit is refused with Code::Invalid (943-B1),
    //     so unsandboxed execution can never skip env_clear() and inherit Hub/Node secrets.
    unsafe {
        std::env::set_var("STEVE_TEST_HUB_ENV_SECRET_943_B1", "must-not-leak-943-b1");
    }
    let mut bad_env_mode = spec(
        &w,
        "printf 'LEAK=%s' \"${STEVE_TEST_HUB_ENV_SECRET_943_B1:-}\"",
        Duration::from_secs(5),
    );
    bad_env_mode.unsandboxed = true;
    bad_env_mode.policy.permissions = PermissionMode::FullAccess;
    bad_env_mode.policy.sandbox = SandboxRequirement::None;
    bad_env_mode.env_mode = ExecEnvMode::Inherit;
    let err = n
        .exec(now_cmd("op_unsbx_bad_env_mode", bad_env_mode))
        .await
        .unwrap_err();
    unsafe {
        std::env::remove_var("STEVE_TEST_HUB_ENV_SECRET_943_B1");
    }
    assert_eq!(err.code, Code::Invalid, "{err:?}");

    // 1c. Wire JSON omitting `env_mode` is rejected by serde (no silent Inherit compatibility default).
    let mut raw_val = serde_json::to_value(spec(&w, "true", Duration::from_secs(5))).unwrap();
    raw_val.as_object_mut().unwrap().remove("env_mode");
    assert!(
        serde_json::from_value::<ExecSpec>(raw_val).is_err(),
        "ExecSpec JSON omitting env_mode must fail deserialization"
    );

    // 2. unsandboxed=true with SandboxRequirement::Required is refused with Code::Invalid.
    let mut bad_sbx = spec(&w, "true", Duration::from_secs(5));
    bad_sbx.unsandboxed = true;
    bad_sbx.env_mode = ExecEnvMode::Minimal;
    bad_sbx.policy.permissions = PermissionMode::FullAccess;
    bad_sbx.policy.sandbox = SandboxRequirement::Required {
        guarantees: vec!["fs-readonly".into()],
    };
    let err = n
        .exec(now_cmd("op_unsbx_bad_sbx", bad_sbx))
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Invalid, "{err:?}");

    // 3. A Node whose ceiling caps permissions at Auto refuses FullAccess unsandboxed exec.
    let t_cap = T::new();
    let mut cfg = t_cap.config(4);
    cfg.ceiling = steve_node::PolicyCeiling {
        max_permissions: PermissionMode::Auto,
        full_network: true,
        exec: true,
        jobs: false,
    };
    let n_cap = LocalNode::open(cfg).unwrap();
    n_cap.connect(Arc::new(RecordingSink::default()), None);
    let w_cap = workspace(&n_cap).await;
    let mut capped = spec(&w_cap, "true", Duration::from_secs(5));
    capped.unsandboxed = true;
    capped.env_mode = ExecEnvMode::Minimal;
    capped.policy.permissions = PermissionMode::FullAccess;
    let err = n_cap
        .exec(now_cmd("op_unsbx_capped", capped))
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden, "{err:?}");
    n_cap.shutdown().await;

    // 4. ExecEnvMode::Minimal clears inherited parent secrets while keeping minimal POSIX + explicit env.
    // SAFETY: unique test-only variable name; removed right after the assertion.
    unsafe {
        std::env::set_var("STEVE_TEST_HUB_ENV_SECRET_682", "do-not-leak-682");
    }
    let mut min_spec = spec(
        &w,
        "printf 'SECRET=%s|OP=%s|HAS_PATH=%s' \"${STEVE_TEST_HUB_ENV_SECRET_682:-}\" \"${STEVE_RELEASE_OPERATION:-}\" \"$([ -n \"$PATH\" ] && echo yes || echo no)\"",
        Duration::from_secs(10),
    );
    min_spec.unsandboxed = true;
    min_spec.env_mode = ExecEnvMode::Minimal;
    min_spec.policy.permissions = PermissionMode::FullAccess;
    min_spec.policy.sandbox = SandboxRequirement::None;
    min_spec.env = vec![("STEVE_RELEASE_OPERATION".into(), "op_rel_682".into())];
    let (outcome, ran) = run(&n, "op_min_env", min_spec).await;
    unsafe {
        std::env::remove_var("STEVE_TEST_HUB_ENV_SECRET_682");
    }
    assert_eq!(outcome, Outcome::Succeeded);
    assert_eq!(ran.exit_code, Some(0));
    assert_eq!(
        ran.stdout, "SECRET=|OP=op_rel_682|HAS_PATH=yes",
        "Minimal env must strip parent secrets and pass explicit env: {ran:?}"
    );
    n.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_exec_strips_parent_env_and_hides_sensitive_home_dirs() {
    let t = T::new();
    let ssh_dir = t.root.join(".ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    let ssh_key = ssh_dir.join("id_ed25519");
    std::fs::write(&ssh_key, "SSH-SECRET-SHOULD-NOT-LEAK\n").unwrap();
    let n = t.node();
    let caps = n.probe(true).await.unwrap();
    if !caps.supports_exec_readonly_sandbox() {
        n.shutdown().await;
        return;
    }
    let w = workspace(&n).await;

    // SAFETY: unique test-only env variable removed right after the exec completes.
    unsafe {
        std::env::set_var("STEVE_TEST_READONLY_ENV_SECRET_742", "hub-secret-742");
    }
    let cmd_str = format!(
        "printf 'ENV=%s|SSH=' \"${{STEVE_TEST_READONLY_ENV_SECRET_742:-}}\"; if cat '{}' 2>/dev/null; then echo LEAKED; else echo DENIED; fi",
        ssh_key.display()
    );
    let mut s = spec(&w, &cmd_str, Duration::from_secs(10));
    s.env_mode = ExecEnvMode::Minimal;
    s.policy.permissions = PermissionMode::Plan;
    s.policy.sandbox = SandboxRequirement::Required {
        guarantees: vec![SANDBOX_FS_READONLY.into()],
    };
    let (outcome, ran) = run(&n, "op_ro_sec_742", s).await;
    unsafe {
        std::env::remove_var("STEVE_TEST_READONLY_ENV_SECRET_742");
    }
    assert_eq!(outcome, Outcome::Succeeded, "{ran:?}");
    assert_eq!(ran.exit_code, Some(0), "{ran:?}");
    assert_eq!(
        ran.stdout.trim(),
        "ENV=|SSH=DENIED",
        "readonly exec with Minimal env must strip parent secrets and block ~/.ssh reads: {ran:?}"
    );
    assert!(!ran.stdout.contains("hub-secret-742"));
    assert!(!ran.stdout.contains("SSH-SECRET-SHOULD-NOT-LEAK"));
    n.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn readonly_exec_in_scratch_under_default_dot_steve_home_succeeds_and_denies_ssh() {
    let t = T::new();
    let steve_home = t.root.join(".steve");
    let node_home = steve_home.join("data/node");
    let secrets_dir = steve_home.join("secrets");
    let ssh_dir = t.root.join(".ssh");
    std::fs::create_dir_all(&node_home).unwrap();
    std::fs::create_dir_all(&secrets_dir).unwrap();
    std::fs::create_dir_all(&ssh_dir).unwrap();
    let ssh_key = ssh_dir.join("id_ed25519");
    let secret_file = secrets_dir.join("token.key");
    std::fs::write(&ssh_key, "SSH-SENTINEL-742\n").unwrap();
    std::fs::write(&secret_file, "STEVE-SECRET-742\n").unwrap();

    let mut cfg = t.config(4);
    cfg.acp.steve_home = steve_home;
    cfg.home = node_home;
    let n = LocalNode::open(cfg).unwrap();
    n.connect(Arc::new(RecordingSink::default()), None);
    let caps = n.probe(true).await.unwrap();
    if !caps.supports_exec_readonly_sandbox() {
        n.shutdown().await;
        return;
    }

    n.prepare_workspace(now_cmd(
        "op_prep_scratch_742",
        Prepare {
            resource: "nodeop:scratch:local:default".into(),
            kind: PrepareKind::Scratch,
        },
    ))
    .await
    .unwrap();
    let w = match finished(&n, "op_prep_scratch_742").await {
        Observed::Finished {
            result: Some(OperationResult::Workspace(v)),
            ..
        } => v.workspace,
        other => panic!("prepare scratch: {other:?}"),
    };

    let cmd_str = format!(
        "pwd >/dev/null && ls -a . >/dev/null && printf 'OK|' && (cat '{}' 2>/dev/null && printf 'SSH_LEAK|' || printf 'SSH_DENIED|') && (cat '{}' 2>/dev/null && printf 'SEC_LEAK' || printf 'SEC_DENIED')",
        ssh_key.display(),
        secret_file.display(),
    );
    let mut s = spec(&w, &cmd_str, Duration::from_secs(10));
    s.env_mode = ExecEnvMode::Minimal;
    s.policy.permissions = PermissionMode::Plan;
    s.policy.sandbox = SandboxRequirement::Required {
        guarantees: vec![SANDBOX_FS_READONLY.into()],
    };
    let (outcome, ran) = run(&n, "op_ro_scratch_742", s).await;
    assert_eq!(
        outcome,
        Outcome::Succeeded,
        "readonly Scratch exec under $HOME/.steve must not fail with getcwd EPERM: {ran:?}"
    );
    assert_eq!(ran.exit_code, Some(0), "{ran:?}");
    assert_eq!(ran.stdout.trim(), "OK|SSH_DENIED|SEC_DENIED", "{ran:?}");
    assert!(!ran.stdout.contains("SSH-SENTINEL-742"));
    assert!(!ran.stdout.contains("STEVE-SECRET-742"));
    n.shutdown().await;
}
