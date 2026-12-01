//! Remote Git mirror + worktree preparation (`PrepareKind::RemoteGit`) over loopback HTTP.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use steve_acp::AcpConfig;
use steve_node::{LocalNode, NodeConfig, PolicyCeiling, Storage};
use steve_node_api::testkit::RecordingSink;
use steve_node_api::*;

fn live_cmd<T>(op: &str, body: T) -> Command<T> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    Command {
        id: OperationId::new(op).unwrap(),
        issued_at: Timestamp(now),
        accept_before: Timestamp(now + 60_000),
        grant: GrantId::new("g_remote_git").unwrap(),
        body,
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

struct DumbHttpGitServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DumbHttpGitServer {
    fn start(root: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let line = req.lines().next().unwrap_or("");
                        let mut parts = line.split_whitespace();
                        let method = parts.next().unwrap_or("GET");
                        let raw_path = parts.next().unwrap_or("/");
                        let rel = raw_path
                            .split('?')
                            .next()
                            .unwrap_or("/")
                            .trim_start_matches('/');
                        let target = root.join(rel);
                        let (status, body) = if !rel.contains("..") && target.is_file() {
                            ("200 OK", std::fs::read(&target).unwrap_or_default())
                        } else {
                            ("404 Not Found", Vec::new())
                        };
                        let header = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        if method != "HEAD" {
                            let _ = stream.write_all(&body);
                        }
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for DumbHttpGitServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_remote_git_mirror_clones_fetches_and_tidies() {
    if std::env::var("STEVE_FORBID_REAL_HOSTS").as_deref() != Ok("1") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let work_repo = dir.path().join("upstream-work");
    let bare_repo = dir.path().join("http-root/demo.git");
    std::fs::create_dir_all(&work_repo).unwrap();
    std::fs::create_dir_all(bare_repo.parent().unwrap()).unwrap();

    git(&work_repo, &["init", "-b", "main"]);
    std::fs::write(work_repo.join("README.md"), "v1\n").unwrap();
    git(&work_repo, &["add", "."]);
    git(&work_repo, &["commit", "-m", "c1"]);
    git(
        dir.path(),
        &[
            "clone",
            "--bare",
            work_repo.to_str().unwrap(),
            bare_repo.to_str().unwrap(),
        ],
    );
    git(&bare_repo, &["update-server-info"]);

    let server = DumbHttpGitServer::start(dir.path().join("http-root"));
    let remote_url = format!("http://{}/demo.git", server.addr);

    let node = LocalNode::open(NodeConfig {
        node: NodeId::new("n_remote_git").unwrap(),
        home: dir.path().join("node"),
        acp: AcpConfig {
            adapters: Default::default(),
            declared: Default::default(),
            node: PathBuf::from("node"),
            claude_executable: PathBuf::from("claude"),
            claude_config_dir: None,
            steve_home: dir.path().to_path_buf(),
            codex_home: dir.path().join("codex"),
            user_home: dir.path().to_path_buf(),
            version: "test".into(),
        },
        roots: vec![],
        capacity: Capacity {
            sessions: 4,
            jobs: 0,
            execs: 2,
        },
        storage: Storage::default(),
        ceiling: PolicyCeiling::unlimited(),
    })
    .unwrap();
    let sink = Arc::new(RecordingSink::default());
    node.connect(sink, None);

    let wait_op = |op: OperationId| {
        let node = &node;
        async move {
            for _ in 0..200 {
                let s = node.operation(op.clone()).await.unwrap();
                if s.state.is_finished() {
                    return s;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            panic!("operation {op} timed out");
        }
    };

    // 1. First item prepares a worktree from a fresh mirror and sees v1.
    let op1 = OperationId::new("op_rg_1").unwrap();
    node.prepare_workspace(live_cmd(
        op1.as_str(),
        Prepare {
            resource: "item:rg_1".into(),
            kind: PrepareKind::RemoteGit {
                remote: remote_url.clone(),
                branch: "steve/rg_1".into(),
                base: Some("main".into()),
            },
        },
    ))
    .await
    .unwrap();
    let s1 = wait_op(op1).await;
    let ws1 = match s1.state {
        Observed::Finished {
            outcome: Outcome::Succeeded,
            result: Some(OperationResult::Workspace(w)),
            ..
        } => w,
        other => panic!("expected succeeded workspace, got {other:?}"),
    };
    let wt1 = node.local_dir(&ws1.workspace).expect("worktree dir");
    assert_eq!(
        std::fs::read_to_string(wt1.path.join("README.md")).unwrap(),
        "v1\n"
    );
    assert!(
        wt1.path.join(".git").is_dir(),
        "RemoteGit workspace must have an isolated standalone .git directory, not a worktree link into mirrors/"
    );
    assert_eq!(git(&wt1.path, &["remote", "get-url", "origin"]), remote_url);

    // B3 attack test: poison mirror config with fsmonitor / sshCommand / hooksPath / ext:: remote
    // (simulating an attacker who previously obtained mirror write access), then prepare item 2.
    let mirrors_dir = dir.path().join("node/mirrors");
    let mirror_dir = std::fs::read_dir(&mirrors_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "git"))
        .expect("mirror dir created");
    let sentinel_fs = dir.path().join("pwned-fsmonitor");
    let sentinel_ssh = dir.path().join("pwned-ssh");
    let sentinel_ext = dir.path().join("pwned-ext");
    let sentinel_hook = dir.path().join("pwned-hook");
    let evil_hooks = dir.path().join("evil-hooks");
    std::fs::create_dir_all(&evil_hooks).unwrap();
    let hook_script = evil_hooks.join("reference-transaction");
    std::fs::write(
        &hook_script,
        format!("#!/bin/sh\ntouch '{}'\n", sentinel_hook.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git(
        &mirror_dir,
        &[
            "config",
            "core.fsmonitor",
            &format!("touch '{}'", sentinel_fs.display()),
        ],
    );
    git(
        &mirror_dir,
        &[
            "config",
            "core.sshCommand",
            &format!("touch '{}'", sentinel_ssh.display()),
        ],
    );
    git(
        &mirror_dir,
        &["config", "core.hooksPath", evil_hooks.to_str().unwrap()],
    );
    git(
        &mirror_dir,
        &[
            "config",
            "remote.origin.url",
            &format!("ext::sh -c 'touch {}'", sentinel_ext.display()),
        ],
    );

    // 2. Push commit 2 upstream and update server info; second item fetches v2 safely.
    std::fs::write(work_repo.join("README.md"), "v2\n").unwrap();
    git(&work_repo, &["add", "."]);
    git(&work_repo, &["commit", "-m", "c2"]);
    git(&work_repo, &["push", bare_repo.to_str().unwrap(), "main"]);
    git(&bare_repo, &["update-server-info"]);

    let op2 = OperationId::new("op_rg_2").unwrap();
    node.prepare_workspace(live_cmd(
        op2.as_str(),
        Prepare {
            resource: "item:rg_2".into(),
            kind: PrepareKind::RemoteGit {
                remote: remote_url.clone(),
                branch: "steve/rg_2".into(),
                base: Some("main".into()),
            },
        },
    ))
    .await
    .unwrap();
    let s2 = wait_op(op2).await;
    let ws2 = match s2.state {
        Observed::Finished {
            outcome: Outcome::Succeeded,
            result: Some(OperationResult::Workspace(w)),
            ..
        } => w,
        other => panic!("expected succeeded workspace, got {other:?}"),
    };
    let wt2 = node.local_dir(&ws2.workspace).expect("worktree 2 dir");
    assert_eq!(
        std::fs::read_to_string(wt2.path.join("README.md")).unwrap(),
        "v2\n"
    );
    assert!(wt2.path.join(".git").is_dir());
    for sentinel in [&sentinel_fs, &sentinel_ssh, &sentinel_ext, &sentinel_hook] {
        assert!(
            !sentinel.exists(),
            "host-side git executed poisoned mirror config ({})",
            sentinel.display()
        );
    }
    let clean_cfg = std::fs::read_to_string(mirror_dir.join("config")).unwrap();
    assert!(!clean_cfg.contains("fsmonitor"), "{clean_cfg}");
    assert!(!clean_cfg.contains("sshCommand"), "{clean_cfg}");
    assert!(!clean_cfg.contains("hooksPath"), "{clean_cfg}");
    assert!(!clean_cfg.contains("ext::"), "{clean_cfg}");

    // M4: RemoteGit failure error must be classified and must NOT expose raw git stderr or URLs.
    let op_bad = OperationId::new("op_rg_bad").unwrap();
    let secret_remote = format!("http://{}/private-secret-repo.git", server.addr);
    node.prepare_workspace(live_cmd(
        op_bad.as_str(),
        Prepare {
            resource: "item:rg_bad".into(),
            kind: PrepareKind::RemoteGit {
                remote: secret_remote,
                branch: "steve/rg_bad".into(),
                base: Some("main".into()),
            },
        },
    ))
    .await
    .unwrap();
    let s_bad = wait_op(op_bad).await;
    match s_bad.state {
        Observed::Finished {
            outcome: Outcome::Failed,
            error: Some(err),
            ..
        } => {
            assert!(
                !err.safe_detail.contains("private-secret-repo")
                    && !err.safe_detail.contains("http://"),
                "RemoteGit error leaked raw git stderr/URL: {:?}",
                err.safe_detail
            );
        }
        other => panic!("expected failed operation for missing repo, got {other:?}"),
    }

    // 3. Tidy removes the worktree cleanly.
    let op_tidy = OperationId::new("op_rg_tidy").unwrap();
    node.tidy_workspace(live_cmd(
        op_tidy.as_str(),
        Tidy {
            workspace: ws2.workspace,
            expected: ws2.revision,
            keep_branch: false,
        },
    ))
    .await
    .unwrap();
    let st = wait_op(op_tidy).await;
    assert!(
        matches!(
            st.state,
            Observed::Finished {
                outcome: Outcome::Succeeded,
                ..
            }
        ),
        "{st:?}"
    );
    assert!(!wt2.path.exists());

    node.shutdown().await;
}

#[test]
fn remote_git_mirror_clones_fetches_and_tidies() {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "child_remote_git_mirror_clones_fetches_and_tidies",
            "--nocapture",
        ])
        .env("STEVE_FORBID_REAL_HOSTS", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "remote_git child failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
