//! End-to-end tests for remote-Node projects and portable Git repositories:
//! 1. Remote Node with `exec: false` (`execs = 0`) rejects browse/project registration with 403.
//! 2. Remote Node with `exec: true` supports `browse_dir`, directory project binding, persisted
//!    `project-roots.json`, strict single-Node dispatch, and offline blocking (no Hub fallback).
//! 3. Portable Git project (`node: "none"`) dispatches via node tags onto a remote Node using
//!    `PrepareKind::RemoteGit` mirrors/worktrees and picks up newly pushed commits.
//! 4. Portable Git project with an initial checkout Node still runs via `PrepareKind::RemoteGit`
//!    on another eligible Node (Hub) when the initial Node goes offline.

#[path = "support/local_node.rs"]
mod local_node;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Once,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use serde_json::{Value, json};
use steve_acp::AcpConfig;
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_node::{LocalNode, NodeConfig, PolicyCeiling, Root, Storage};
use steve_node_api::*;
use steve_node_cli::config::{Home as NodeHome, Pairing};
use steve_node_wire::tls::Trust;
use steve_node_wire::{
    Conn, ConnOptions, Identity, NodeServer,
    handshake::{self, NodeIntro},
};
use steve_runtime::testkit::eventually;

static ENV_INIT: Once = Once::new();

fn init_env() {
    ENV_INIT.call_once(|| {
        // SAFETY: initialized once before spawning any Hub/Node runtime in this test binary.
        unsafe {
            std::env::set_var("STEVE_FORBID_REAL_HOSTS", "1");
            std::env::set_var("STEVE_NODE_LOOPBACK_PLAINTEXT", "1");
        }
        steve_modules::net::forbid_in_this_process();
    });
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .expect("run git");
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

struct DumbHttpGitServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DumbHttpGitServer {
    fn start(root: PathBuf) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind git http");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local_addr");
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
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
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

    fn url(&self, repo_name: &str) -> String {
        format!("http://{}/{repo_name}", self.addr)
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

fn init_bare_repo(
    root: &Path,
    bare_name: &str,
    filename: &str,
    content: &str,
) -> (PathBuf, PathBuf) {
    let bare = root.join(bare_name);
    let work = root.join(format!("{bare_name}-work"));
    std::fs::create_dir_all(&bare).expect("mkdir bare");
    std::fs::create_dir_all(&work).expect("mkdir work");
    git(&bare, &["init", "--bare", "-b", "main"]);
    git(&work, &["init", "-b", "main"]);
    std::fs::write(work.join(filename), content).expect("write initial file");
    git(&work, &["add", filename]);
    git(&work, &["commit", "-m", "init"]);
    git(
        &work,
        &["remote", "add", "origin", bare.to_str().expect("utf8")],
    );
    git(&work, &["push", "-u", "origin", "main"]);
    git(&bare, &["update-server-info"]);
    (bare, work)
}

fn push_commit(work: &Path, bare: &Path, filename: &str, content: &str, msg: &str) {
    std::fs::write(work.join(filename), content).expect("write commit file");
    git(work, &["add", filename]);
    git(work, &["commit", "-m", msg]);
    git(work, &["push", "origin", "main"]);
    git(bare, &["update-server-info"]);
}

fn write_fake_adapter_wrapper(dir: &Path, tag: &str) -> (PathBuf, PathBuf) {
    let log = dir.join(format!("{tag}-acp.log"));
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../steve-acp/tests/fake-acp.js");
    let wrapper = dir.join(format!("{tag}-adapter.sh"));
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexport FAKE_ACP_SHAPE=claude099\nexport FAKE_ACP_LOG='{}'\nexec node '{}' \"$@\"\n",
            log.display(),
            fake.display()
        ),
    )
    .expect("write adapter wrapper");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    (wrapper, log)
}

fn acp_lines(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

fn acp_spawns_with_file(log: &Path, filename: &str, expected_content: &str) -> Vec<PathBuf> {
    acp_lines(log)
        .into_iter()
        .filter_map(|v| {
            let cwd = v["spawn"]["cwd"].as_str()?;
            let path = PathBuf::from(cwd);
            let body = std::fs::read_to_string(path.join(filename)).ok()?;
            (body == expected_content).then_some(path)
        })
        .collect()
}

struct Env {
    _root: tempfile::TempDir,
    local_node: Option<local_node::AttachedLocalNode>,
    store: steve_store::Store,
    base: String,
    http: reqwest::Client,
    cookie: String,
    hub_acp_log: PathBuf,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Env {
    async fn start() -> Self {
        init_env();
        let root = tempfile::tempdir().expect("tempdir");
        let home = root.path().join("hub");
        std::fs::create_dir_all(&home).expect("mkdir hub");
        let (hub_adapter, hub_acp_log) = write_fake_adapter_wrapper(root.path(), "hub");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let base = format!("http://127.0.0.1:{port}");

        let mut vars = HashMap::<String, String>::new();
        for (k, v) in [
            ("HOME", home.display().to_string()),
            ("STEVE_HOME", home.join("steve").display().to_string()),
            ("STEVE_PORT", port.to_string()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", base.clone()),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("STEVE_NODE_LISTEN", "1".into()),
            ("STEVE_NODE_LOOPBACK_PLAINTEXT", "1".into()),
            ("STEVE_LOCAL_NODE_PORT", "0".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", hub_adapter.display().to_string()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", home.join("no-web").display().to_string()),
        ] {
            vars.insert(k.into(), v);
        }
        let vars = Arc::new(vars);
        let get = {
            let vars = vars.clone();
            move |k: &str| vars.get(k).cloned()
        };
        let cfg = Arc::new(Config::from_vars(&get).expect("config"));
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).expect("dirs");
        }
        let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get.clone())).expect("wire");
        let store = w.modules.as_ref().expect("modules").store.clone();
        let local = local_node::attach(&w, &cfg, &vars).await;
        let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
            .with_nodes(w.nodes.clone())
            .with_workspaces(Some(w.workspaces.clone()))
            .with_modules(w.modules);
        steve_hub::app::boot(&st).await.expect("boot");
        local_node::start_jobs(w.jobs, &st.jobs);
        let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
        let r = http
            .get(format!("{base}/auth/dev"))
            .send()
            .await
            .expect("dev login");
        let cookie = r
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|c| c.starts_with("steve_session"))
            .map(|c| c.split(';').next().unwrap_or_default().to_string())
            .expect("session cookie");

        Self {
            _root: root,
            local_node: local,
            store,
            base,
            http,
            cookie,
            hub_acp_log,
            server,
        }
    }

    async fn call_as(
        &self,
        cookie: &str,
        ws: Option<&str>,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut cookie_hdr = cookie.to_string();
        if let Some(ws) = ws {
            cookie_hdr.push_str(&format!("; steve_ws={ws}"));
        }
        let mut req = self
            .http
            .request(
                reqwest::Method::from_bytes(method.as_bytes()).expect("method"),
                format!("{}{path}", self.base),
            )
            .header("cookie", cookie_hdr)
            .header("origin", &self.base);
        if let Some(ws) = ws {
            req = req.header("x-steve-ws", ws);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.expect("http send");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        let json = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, json)
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call_as(&self.cookie, None, method, path, body).await
    }

    async fn setup_sse(&self, body: Value) -> (u16, Vec<Value>) {
        let r = self
            .http
            .post(format!("{}/api/projects/setup", self.base))
            .header("cookie", &self.cookie)
            .json(&body)
            .send()
            .await
            .expect("setup post");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        if status != 200 {
            let v = serde_json::from_str(&text).unwrap_or(Value::String(text));
            return (status, vec![v]);
        }
        let mut events = Vec::new();
        for line in text.lines() {
            if let Some(payload) = line.strip_prefix("data: ")
                && let Ok(v) = serde_json::from_str::<Value>(payload)
            {
                events.push(v);
            }
        }
        (status, events)
    }

    async fn node_row(&self, node_id: &str) -> Option<Value> {
        let (s, v) = self.call("GET", "/api/nodes", None).await;
        assert_eq!(s, 200, "{v}");
        v["nodes"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["node_id"] == node_id).cloned())
    }

    async fn wait_node_ready(&self, node_id: &str) -> Value {
        eventually(
            &format!("node {node_id} linked with capabilities"),
            || async {
                self.node_row(node_id)
                    .await
                    .is_some_and(|row| row["linked"] == true && !row["exec_allowed"].is_null())
            },
        )
        .await;
        self.node_row(node_id).await.expect("node row after wait")
    }

    async fn wait_node_offline(&self, node_id: &str) {
        eventually(&format!("node {node_id} offline"), || async {
            self.node_row(node_id)
                .await
                .is_some_and(|row| row["linked"] == false)
        })
        .await;
    }

    async fn wait_candidates(&self, bot_id: &str, nodes: &[&str]) {
        let path = format!("/api/bots/{bot_id}/execution-nodes");
        eventually(&format!("candidates ready on {path}"), || async {
            let (s, v) = self.call("GET", &path, None).await;
            assert_eq!(s, 200, "{v}");
            if v["candidates"].as_array().is_some_and(|rows| {
                nodes.iter().all(|id| {
                    rows.iter()
                        .any(|r| r["id"] == *id && r["state"] == "candidate")
                })
            }) {
                return true;
            }
            let _ = self
                .call(
                    "GET",
                    "/api/system/models?harness=claude-code&fresh=1",
                    None,
                )
                .await;
            false
        })
        .await;
    }

    async fn item_session(&self, item_id: &str) -> Option<Value> {
        let (s, v) = self
            .call(
                "GET",
                &format!("/api/views?kind=session&items={item_id}"),
                None,
            )
            .await;
        assert_eq!(s, 200, "{v}");
        v["views"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["item_id"] == item_id).cloned())
    }
}

struct RemoteNode {
    _dir: tempfile::TempDir,
    home: NodeHome,
    pairing: Pairing,
    node_id: NodeId,
    state_dir: PathBuf,
    work_dir: PathBuf,
    ro_dir: PathBuf,
    user_home: PathBuf,
    outside_dir: PathBuf,
    acp_adapter: PathBuf,
    acp_log: PathBuf,
    exec_allowed: bool,
    local: Option<LocalNode>,
    dial_task: Option<tokio::task::JoinHandle<()>>,
}

impl RemoteNode {
    async fn pair(env: &Env, name: &str, exec_allowed: bool) -> Self {
        let dir = tempfile::tempdir().expect("remote node dir");
        let node_home_dir = dir.path().join("node-home");
        std::fs::create_dir_all(&node_home_dir).expect("mkdir node-home");
        std::fs::write(
            node_home_dir.join(NODE_POLICY_FILE),
            format!(
                r#"{{"max_permissions":"auto","full_network":true,"exec":{exec_allowed},"jobs":false}}"#
            ),
        )
        .expect("write initial policy.json");
        let home = NodeHome(node_home_dir.clone());
        let (acp_adapter, acp_log) = write_fake_adapter_wrapper(dir.path(), name);

        let (s, v) = env
            .call("POST", "/api/nodes/pairings", Some(json!({})))
            .await;
        assert_eq!(s, 200, "{v}");
        let code = v["code"].as_str().expect("pairing code");

        let pairing = steve_node_cli::dial::pair(&home, &env.base, code, None, name)
            .await
            .expect("pair remote node");
        let (s, confirm) = env
            .call(
                "POST",
                &format!("/api/nodes/{}/confirm", pairing.node_id),
                Some(json!({})),
            )
            .await;
        assert_eq!(s, 200, "{confirm}");

        let node_id = NodeId::new(pairing.node_id.clone()).expect("node id");
        let state_dir = dir.path().join("node-state");
        let work_dir = dir.path().join("workspace");
        let ro_dir = dir.path().join("ro-work");
        let user_home = dir.path().join("user-home");
        let outside_dir = dir.path().join("outside");
        for d in [
            &state_dir,
            &work_dir,
            &ro_dir,
            &user_home,
            &user_home.join(".ssh"),
            &outside_dir,
        ] {
            std::fs::create_dir_all(d).expect("mkdir node dir");
        }

        Self {
            _dir: dir,
            home,
            pairing,
            node_id,
            state_dir,
            work_dir,
            ro_dir,
            user_home,
            outside_dir,
            acp_adapter,
            acp_log,
            exec_allowed,
            local: None,
            dial_task: None,
        }
    }

    fn build_local(&self) -> LocalNode {
        let cfg = NodeConfig {
            ceiling: if self.exec_allowed {
                PolicyCeiling::unlimited()
            } else {
                PolicyCeiling::default()
            },
            node: self.node_id.clone(),
            home: self.state_dir.clone(),
            acp: AcpConfig {
                declared: Default::default(),
                adapters: HashMap::from([("claude-code".into(), self.acp_adapter.clone())]),
                node: "node".into(),
                claude_executable: "claude".into(),
                claude_config_dir: None,
                steve_home: self.home.0.clone(),
                codex_home: self.home.0.join("codex"),
                user_home: self.user_home.clone(),
                version: "test".into(),
            },
            roots: vec![
                Root {
                    id: RootId::new("work").unwrap(),
                    path: self.work_dir.clone(),
                    display: "work".into(),
                    access: RootAccess::ReadWrite,
                },
                Root {
                    id: RootId::new("ro-work").unwrap(),
                    path: self.ro_dir.clone(),
                    display: "ro-work".into(),
                    access: RootAccess::ReadOnly,
                },
            ],
            capacity: Capacity {
                sessions: 4,
                jobs: 0,
                execs: if self.exec_allowed { 4 } else { 0 },
            },
            storage: Storage::default(),
        };
        LocalNode::open(cfg).expect("open remote LocalNode")
    }

    async fn start(&mut self, env: &Env) {
        let local = self.build_local();
        local.enable_policy_control(
            self.home.0.clone(),
            steve_node::REMOTE_EXEC_CAPACITY,
            0,
            None,
        );
        local.reload_policy_now();
        let pairing = self.pairing.clone();
        let id = Identity::load(&self.home.identity()).expect("load identity");
        let node = local.clone();
        let task = tokio::spawn(async move {
            let _ =
                steve_node_cli::dial::serve(node, &pairing, &id, &Trust::LoopbackPlaintext).await;
        });
        self.local = Some(local);
        self.dial_task = Some(task);
        env.wait_node_ready(self.node_id.as_str()).await;
    }

    async fn stop(&mut self, env: &Env) {
        if let Some(task) = self.dial_task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(local) = self.local.take() {
            local.shutdown().await;
        }
        env.wait_node_offline(self.node_id.as_str()).await;
    }
}

impl Drop for RemoteNode {
    fn drop(&mut self) {
        if let Some(task) = self.dial_task.take() {
            task.abort();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_directory_projects_and_portable_git_work_end_to_end() {
    let mut env = Env::start().await;

    let git_root = tempfile::tempdir().expect("git root");
    let (bare1, work1) = init_bare_repo(git_root.path(), "app-one.git", "v1.txt", "v1\n");
    let (_bare2, _work2) = init_bare_repo(git_root.path(), "app-two.git", "v1.txt", "r2-v1\n");
    let git_http = DumbHttpGitServer::start(git_root.path().to_path_buf());
    let repo1_url = git_http.url("app-one.git");
    let repo2_url = git_http.url("app-two.git");

    // 1. Remote Node with exec=false must be visible in /api/nodes and refused for browse & create.
    let mut readonly = RemoteNode::pair(&env, "readonly-node", false).await;
    readonly.start(&env).await;
    let ro_row = env.node_row(readonly.node_id.as_str()).await.unwrap();
    assert_eq!(ro_row["exec_allowed"], false);
    assert_eq!(ro_row["project_ops"], false);

    let ro_dir = readonly._dir.path().join("ro-project");
    std::fs::create_dir_all(&ro_dir).expect("mkdir ro-project");
    let (s, browse_denied) = env
        .call(
            "GET",
            &format!(
                "/api/fs/browse?node={}&path={}",
                readonly.node_id,
                ro_dir.display()
            ),
            None,
        )
        .await;
    assert_eq!(
        s, 403,
        "browse on exec=false must be refused: {browse_denied}"
    );

    let (s, create_denied) = env
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "denied-ro",
                "path": ro_dir.display().to_string(),
                "node": readonly.node_id.as_str(),
            })),
        )
        .await;
    assert_eq!(
        s, 403,
        "create on exec=false must be refused: {create_denied}"
    );
    readonly.stop(&env).await;

    // 2. Remote Node with exec=true (simulating linux-dev-node) supports browse, register_root,
    //    strict single-Node dispatch, and offline blocking.
    let mut boe = RemoteNode::pair(&env, "linux-dev-node", true).await;
    boe.start(&env).await;
    let boe_id = boe.node_id.to_string();
    let boe_row = env.node_row(&boe_id).await.unwrap();
    assert_eq!(boe_row["exec_allowed"], true);
    assert_eq!(boe_row["project_ops"], true);
    assert_eq!(boe_row["remote_git"], true);

    let boe_parent = boe._dir.path().join("workspace");
    let boe_existing = boe_parent.join("existing-repo");
    std::fs::create_dir_all(&boe_existing).expect("mkdir existing");
    let (s, browsed) = env
        .call(
            "GET",
            &format!("/api/fs/browse?node={boe_id}&path={}", boe_parent.display()),
            None,
        )
        .await;
    assert_eq!(s, 200, "remote browse: {browsed}");
    assert!(
        browsed["dirs"]
            .as_array()
            .is_some_and(|ds| ds.iter().any(|d| d["name"] == "existing-repo")),
        "expected existing-repo in {browsed}"
    );

    let (s, created) = env
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "boe-existing",
                "path": boe_existing.display().to_string(),
                "node": boe_id,
            })),
        )
        .await;
    assert_eq!(s, 200, "create remote existing project: {created}");
    let existing_proj_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["device_id"], boe_id.as_str());
    assert!(created["remote_url"].is_null());
    let canonical_existing = std::fs::canonicalize(&boe_existing).expect("canonical");
    assert_eq!(
        created["path"],
        canonical_existing.to_string_lossy().as_ref()
    );

    let roots_file = boe.state_dir.join("project-roots.json");
    let persisted = std::fs::read_to_string(&roots_file).expect("project-roots.json written");
    assert!(
        persisted.contains(&canonical_existing.to_string_lossy().to_string()),
        "persisted roots missing path: {persisted}"
    );

    // Create multi-node Bot ("local" + linux-dev-node) and Hub-only Bot ("local").
    let (s, multi_bot) = env
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name": "multi-bot",
                "harness": "claude-code",
                "model": "kiro/claude-opus-5-5",
                "perm_mode": "ask"
            })),
        )
        .await;
    assert_eq!(s, 200, "{multi_bot}");
    let multi_bot_id = multi_bot["id"].as_str().unwrap().to_string();
    env.wait_candidates(&multi_bot_id, &["local", &boe_id])
        .await;
    let (s, v) = env
        .call(
            "PUT",
            &format!("/api/bots/{multi_bot_id}/execution-nodes"),
            Some(json!({ "nodes": ["local", boe_id] })),
        )
        .await;
    assert_eq!(s, 200, "{v}");

    let (s, hub_bot) = env
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name": "hub-bot",
                "harness": "claude-code",
                "model": "kiro/claude-opus-5-5",
                "perm_mode": "ask"
            })),
        )
        .await;
    assert_eq!(s, 200, "{hub_bot}");
    let hub_bot_id = hub_bot["id"].as_str().unwrap().to_string();
    let (s, v) = env
        .call(
            "PUT",
            &format!("/api/bots/{hub_bot_id}/execution-nodes"),
            Some(json!({ "nodes": ["local"] })),
        )
        .await;
    assert_eq!(s, 200, "{v}");

    // Dispatch an item on the directory-bound project -> must land strictly on linux-dev-node, never Hub.
    let (s, item1) = env
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Existing Remote Task",
                "goal": "@say hello-boe-dir",
                "bot": multi_bot_id,
                "project": existing_proj_id,
            })),
        )
        .await;
    assert_eq!(s, 200, "{item1}");
    let item1_id = item1["id"].as_str().unwrap().to_string();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(sess) = env.item_session(&item1_id).await
            && sess["node_id"] == boe_id.as_str()
            && !acp_lines(&boe.acp_log).is_empty()
        {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let sess = env.item_session(&item1_id).await;
            let (ist, idetail) = env
                .call("GET", &format!("/api/items/{item1_id}"), None)
                .await;
            let n = env.node_row(&boe_id).await;
            let logs = acp_lines(&boe.acp_log);
            panic!(
                "timed out waiting for item1 on linux-dev-node:\nsess={sess:?}\nitem({ist})={idetail}\nnode={n:?}\nboe_acp={logs:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        acp_lines(&env.hub_acp_log).is_empty(),
        "Hub must not execute remote directory-bound project"
    );

    // Stop linux-dev-node: another item for the directory-bound project MUST block instead of falling back to Hub;
    // reopening LocalNode offline still reports persisted project-roots.json in probe(false).
    boe.stop(&env).await;
    {
        let reopened = boe.build_local();
        let caps = reopened.probe(false).await.expect("probe reopened");
        reopened.shutdown().await;
        let expected_root_id =
            host_root_id(canonical_existing.to_str().expect("utf8")).expect("root id");
        assert!(
            caps.roots.iter().any(|r| r.id == expected_root_id),
            "reopened LocalNode must retain persisted project root ({expected_root_id:?}) in probe(): {:?}",
            caps.roots
        );
    }

    let (s, item_offline) = env
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Blocked When BOE Offline",
                "goal": "@say should-block",
                "bot": multi_bot_id,
                "project": existing_proj_id,
            })),
        )
        .await;
    if s == 409 {
        assert!(
            !item_offline["placement"].is_null(),
            "409 must include typed placement block reason: {item_offline}"
        );
    } else {
        assert_eq!(s, 200, "{item_offline}");
        let item_offline_id = item_offline["id"].as_str().unwrap().to_string();
        eventually(
            "item_offline records blocked dispatch without Hub session",
            || async {
                let (st, detail) = env
                    .call("GET", &format!("/api/items/{item_offline_id}"), None)
                    .await;
                if st != 200 {
                    return false;
                }
                !detail["dispatch"]["blocked"].is_null()
            },
        )
        .await;
        assert!(
            env.item_session(&item_offline_id).await.is_none(),
            "directory-bound project must not open a Hub fallback session when bound Node is offline"
        );
    }
    assert!(
        acp_lines(&env.hub_acp_log).is_empty(),
        "Hub ACP must still have zero runs"
    );

    // Bring linux-dev-node back online and wait for link reconciliation + harness readiness.
    boe.start(&env).await;
    env.wait_candidates(&multi_bot_id, &["local", &boe_id])
        .await;

    // 3. Portable Git without initial Node (node: "none") + tag-routed PrepareKind::RemoteGit + v2 fetch.
    let (s, events) = env
        .setup_sse(json!({
            "name": "portable-none",
            "mode": "clone",
            "node": "none",
            "remote": repo1_url,
            "worktree": true,
        }))
        .await;
    assert_eq!(s, 200, "{events:?}");
    let portable = events
        .iter()
        .find_map(|e| e.get("project").cloned())
        .unwrap_or_else(|| panic!("expected project SSE event: {events:?}"));
    let portable_id = portable["id"].as_str().unwrap().to_string();
    assert_eq!(portable["device_id"], "");
    assert_eq!(portable["path"], "");
    assert_eq!(portable["remote_url"], repo1_url.as_str());
    assert_eq!(portable["kind"], "git");
    assert_eq!(portable["worktree"], true);

    let (s, tag_res) = env
        .call(
            "PUT",
            &format!("/api/node-tags/{boe_id}"),
            Some(json!({ "tags": ["linux"] })),
        )
        .await;
    assert_eq!(s, 200, "{tag_res}");

    let (s, item_v1) = env
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Portable V1",
                "goal": "@say portable-v1",
                "bot": multi_bot_id,
                "project": portable_id,
                "node_tags": ["linux"],
            })),
        )
        .await;
    assert_eq!(s, 200, "{item_v1}");
    let item_v1_id = item_v1["id"].as_str().unwrap().to_string();
    eventually(
        "portable git item1 runs on linux-tagged linux-dev-node with v1.txt",
        || async {
            env.item_session(&item_v1_id).await.is_some_and(|sess| {
                sess["node_id"] == boe_id.as_str()
                    && !acp_spawns_with_file(&boe.acp_log, "v1.txt", "v1\n").is_empty()
            })
        },
    )
    .await;

    // Push commit 2 and ensure second item fetches commit 2 into its fresh RemoteGit worktree.
    push_commit(&work1, &bare1, "v2.txt", "v2\n", "second commit");
    let (s, item_v2) = env
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Portable V2",
                "goal": "@say portable-v2",
                "bot": multi_bot_id,
                "project": portable_id,
                "node_tags": ["linux"],
            })),
        )
        .await;
    assert_eq!(s, 200, "{item_v2}");
    let item_v2_id = item_v2["id"].as_str().unwrap().to_string();
    eventually(
        "portable git item2 fetches v2.txt on linux-dev-node",
        || async {
            env.item_session(&item_v2_id).await.is_some_and(|sess| {
                sess["node_id"] == boe_id.as_str()
                    && !acp_spawns_with_file(&boe.acp_log, "v2.txt", "v2\n").is_empty()
            })
        },
    )
    .await;

    // 4. Portable Git WITH initial Node = linux-dev-node: preview & clone on linux-dev-node, then stop linux-dev-node and
    //    verify a Hub Bot still executes an item via PrepareKind::RemoteGit on Hub.
    let (s, preview) = env
        .call(
            "POST",
            "/api/projects/setup/preview",
            Some(json!({
                "parent": boe_parent.display().to_string(),
                "directory": "first-clone",
                "node": boe_id,
            })),
        )
        .await;
    assert_eq!(s, 200, "remote setup preview: {preview}");
    let preview_path = preview["path"].as_str().unwrap().to_string();

    let (s, events2) = env
        .setup_sse(json!({
            "name": "portable-initial",
            "mode": "clone",
            "node": boe_id,
            "parent": boe_parent.display().to_string(),
            "directory": "first-clone",
            "preview": preview_path,
            "remote": repo2_url,
            "worktree": true,
        }))
        .await;
    assert_eq!(s, 200, "{events2:?}");
    let initial_proj = events2
        .iter()
        .find_map(|e| e.get("project").cloned())
        .unwrap_or_else(|| panic!("expected project SSE event: {events2:?}"));
    let initial_proj_id = initial_proj["id"].as_str().unwrap().to_string();
    assert_eq!(initial_proj["device_id"], boe_id.as_str());
    assert_eq!(initial_proj["remote_url"], repo2_url.as_str());
    let cloned_dir = boe_parent.join("first-clone");
    assert!(
        cloned_dir.join("v1.txt").is_file(),
        "initial remote clone missing v1.txt at {}",
        cloned_dir.display()
    );

    boe.stop(&env).await;
    let (s, item_fallback) = env
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Portable Runs On Hub When Initial Node Offline",
                "goal": "@say hub-remote-git",
                "bot": hub_bot_id,
                "project": initial_proj_id,
            })),
        )
        .await;
    assert_eq!(s, 200, "{item_fallback}");
    let item_fallback_id = item_fallback["id"].as_str().unwrap().to_string();
    eventually(
        "portable project runs on Hub via RemoteGit while initial Node is offline",
        || async {
            env.item_session(&item_fallback_id)
                .await
                .is_some_and(|sess| {
                    sess["node_id"] == "local"
                        && !acp_spawns_with_file(&env.hub_acp_log, "v1.txt", "r2-v1\n").is_empty()
                })
        },
    )
    .await;

    if let Some(ln) = env.local_node.take() {
        ln.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_projects_security_boundaries_and_lifecycle_e2e() {
    let mut env = Env::start().await;
    let mut boe = RemoteNode::pair(&env, "sec-node", true).await;
    boe.start(&env).await;
    let boe_id = boe.node_id.to_string();

    // Prepare sensitive files, outside directories, read-only subdirectories, and symlink traps.
    let ssh_dir = boe.user_home.join(".ssh");
    std::fs::write(ssh_dir.join("id_ed25519"), "SECRET_SSH_PRIVATE_KEY\n").unwrap();
    let secret_outside = boe.outside_dir.join("secret.txt");
    std::fs::write(&secret_outside, "TOP_SECRET_README_BODY\n").unwrap();
    let ro_sub = boe.ro_dir.join("sub-ro");
    std::fs::create_dir_all(&ro_sub).unwrap();
    let escape_link = boe.work_dir.join("escape-outside");
    let ssh_link = boe.work_dir.join("escape-ssh");
    let readme_repo = boe.work_dir.join("readme-repo");
    std::fs::create_dir_all(&readme_repo).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&boe.outside_dir, &escape_link).unwrap();
        std::os::unix::fs::symlink(&ssh_dir, &ssh_link).unwrap();
        std::os::unix::fs::symlink(&secret_outside, readme_repo.join("README.md")).unwrap();
    }

    // B2: remote Node browse / describe / register_root / setup_preview refuse sensitive & outside paths,
    // ReadOnly roots (for write/create/setup), and symlinks escaping configured roots.
    let forbidden_read_paths = [
        PathBuf::from("/etc"),
        boe.home.0.clone(),
        boe.state_dir.clone(),
        boe.user_home.clone(),
        ssh_dir.clone(),
        boe.outside_dir.clone(),
        escape_link.clone(),
        ssh_link.clone(),
    ];
    for p in &forbidden_read_paths {
        let (s, body) = env
            .call(
                "GET",
                &format!("/api/fs/browse?node={boe_id}&path={}", p.display()),
                None,
            )
            .await;
        assert_eq!(s, 403, "B2 browse must refuse {}: {body}", p.display());

        let (s, body) = env
            .call(
                "POST",
                "/api/projects/describe",
                Some(json!({
                    "path": p.display().to_string(),
                    "node": boe_id,
                })),
            )
            .await;
        assert_eq!(s, 403, "B2 describe must refuse {}: {body}", p.display());
    }

    let (s, work_listing) = env
        .call(
            "GET",
            &format!(
                "/api/fs/browse?node={boe_id}&path={}",
                boe.work_dir.display()
            ),
            None,
        )
        .await;
    assert_eq!(s, 200, "allowed work_dir browse failed: {work_listing}");
    let listed_names: Vec<&str> = work_listing["dirs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(
        !listed_names.contains(&"escape-outside") && !listed_names.contains(&"escape-ssh"),
        "B2 browse must omit escaping symlinks: {listed_names:?}"
    );

    // B2: describe_dir uses O_NOFOLLOW for README candidates and never leaks symlink targets.
    let desc = boe
        .local
        .as_ref()
        .unwrap()
        .describe_dir(DescribeDirRequest {
            path: readme_repo.display().to_string(),
            with_readme: true,
        })
        .await
        .expect("describe readme_repo");
    assert!(
        desc.readmes.is_empty(),
        "B2 symlink README must not be read: {:?}",
        desc.readmes
    );
    let (_, desc_http) = env
        .call(
            "POST",
            "/api/projects/describe",
            Some(json!({
                "path": readme_repo.display().to_string(),
                "node": boe_id,
            })),
        )
        .await;
    assert!(
        !desc_http.to_string().contains("TOP_SECRET_README_BODY"),
        "HTTP describe leaked symlink target: {desc_http}"
    );

    let mut forbidden_write_paths = forbidden_read_paths.to_vec();
    forbidden_write_paths.push(boe.ro_dir.clone());
    forbidden_write_paths.push(ro_sub.clone());
    for p in &forbidden_write_paths {
        let (s, body) = env
            .call(
                "POST",
                "/api/projects",
                Some(json!({
                    "name": "b2-attack",
                    "path": p.display().to_string(),
                    "node": boe_id,
                })),
            )
            .await;
        assert_eq!(s, 403, "B2 create must refuse {}: {body}", p.display());

        let (s, body) = env
            .call(
                "POST",
                "/api/projects/setup/preview",
                Some(json!({
                    "parent": p.display().to_string(),
                    "directory": "evil-subdir",
                    "node": boe_id,
                })),
            )
            .await;
        assert_eq!(
            s,
            403,
            "B2 setup/preview must refuse {}: {body}",
            p.display()
        );
    }

    // B5: Live policy.json hot-reload revocation (`exec: false`) takes effect immediately without
    // restarting the Node, updating /api/nodes and blocking browse/create with 403.
    std::fs::write(
        boe.home.0.join(NODE_POLICY_FILE),
        r#"{"max_permissions":"auto","full_network":true,"exec":false,"jobs":false}"#,
    )
    .unwrap();
    boe.local.as_ref().unwrap().reload_policy_now();
    eventually("B5 policy revocation propagates to /api/nodes", || async {
        env.node_row(&boe_id).await.is_some_and(|r| {
            r["exec_allowed"] == false && r["project_ops"] == false && r["remote_git"] == false
        })
    })
    .await;

    let (s, browse_after_revoke) = env
        .call(
            "GET",
            &format!(
                "/api/fs/browse?node={boe_id}&path={}",
                boe.work_dir.display()
            ),
            None,
        )
        .await;
    assert_eq!(
        s, 403,
        "B5 live browse after exec=false must fail with 403: {browse_after_revoke}"
    );
    let (s, create_after_revoke) = env
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "b5-after-revoke",
                "path": readme_repo.display().to_string(),
                "node": boe_id,
            })),
        )
        .await;
    assert_eq!(
        s, 403,
        "B5 live POST /api/projects after exec=false must fail with 403: {create_after_revoke}"
    );

    // Flip exec back to true via live reload and confirm recovery.
    std::fs::write(
        boe.home.0.join(NODE_POLICY_FILE),
        r#"{"max_permissions":"auto","full_network":true,"exec":true,"jobs":false}"#,
    )
    .unwrap();
    boe.local.as_ref().unwrap().reload_policy_now();
    eventually("B5 policy re-enable propagates to /api/nodes", || async {
        env.node_row(&boe_id).await.is_some_and(|r| {
            r["exec_allowed"] == true && r["project_ops"] == true && r["remote_git"] == true
        })
    })
    .await;
    let (s, browse_after_reenable) = env
        .call(
            "GET",
            &format!(
                "/api/fs/browse?node={boe_id}&path={}",
                boe.work_dir.display()
            ),
            None,
        )
        .await;
    assert_eq!(
        s, 200,
        "B5 browse after re-enable failed: {browse_after_reenable}"
    );

    // B7: POST /api/projects enforces require_fs_owner, and resolve_project_node hides other users'
    // paused/active Node existence and state behind 404.
    let (s, ws_shared) = env
        .call(
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "Shared WS" })),
        )
        .await;
    assert_eq!(s, 200, "{ws_shared}");
    let ws_shared_id = ws_shared["id"].as_str().unwrap().to_string();

    let bob_token = "tok_bob_b7_remote_projects";
    let _bob_id = steve_store::testkit::hub::api::seed_member_session(
        &env.store,
        "sub_bob_b7",
        "Bob",
        &[&ws_shared_id],
        bob_token,
    )
    .unwrap();
    let bob_cookie = format!("steve_session={bob_token}");

    let hub_probe_dir = env._root.path().join("bob-hub-probe");
    let remote_probe_dir = boe.work_dir.join("bob-remote-probe");
    std::fs::create_dir_all(&hub_probe_dir).unwrap();
    std::fs::create_dir_all(&remote_probe_dir).unwrap();

    let (s, bob_hub) = env
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "POST",
            "/api/projects",
            Some(json!({
                "name": "bob-hub",
                "path": hub_probe_dir.display().to_string(),
            })),
        )
        .await;
    assert_eq!(
        s, 403,
        "B7 member POST /api/projects on Hub must return 403: {bob_hub}"
    );

    let (s, bob_rem) = env
        .call_as(
            &bob_cookie,
            Some(&ws_shared_id),
            "POST",
            "/api/projects",
            Some(json!({
                "name": "bob-remote",
                "path": remote_probe_dir.display().to_string(),
                "node": boe_id,
            })),
        )
        .await;
    assert_eq!(
        s, 403,
        "B7 member POST /api/projects on remote Node must return 403: {bob_rem}"
    );
    let roots_file = boe.state_dir.join("project-roots.json");
    let roots_text = std::fs::read_to_string(&roots_file).unwrap_or_default();
    assert!(
        !roots_text.contains("bob-remote-probe"),
        "B7 denied member registered remote root: {roots_text}"
    );

    // Second independent owner Carol (passes require_fs_owner, hits resolve_project_node).
    let carol_id = env
        .store
        .users()
        .create("sub_carol_b7", "Carol", None, "owner")
        .unwrap();
    let carol_token = "tok_carol_b7_remote_projects";
    env.store
        .auth_sessions()
        .create(&carol_id, carol_token, 3_600_000)
        .unwrap();
    let carol_cookie = format!("steve_session={carol_token}");
    let (s, ws_carol) = env
        .call_as(
            &carol_cookie,
            None,
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "Carol WS" })),
        )
        .await;
    assert_eq!(s, 200, "{ws_carol}");
    let ws_carol_id = ws_carol["id"].as_str().unwrap().to_string();
    steve_store::testkit::hub::authority::remove_member(&env.store, "default", &carol_id).unwrap();

    // Pause Alice's Node: Alice sees 403 (paused); Carol sees 404 identical to nonexistent node_id.
    let (s, paused) = env
        .call(
            "POST",
            &format!("/api/nodes/{boe_id}/pause"),
            Some(json!({})),
        )
        .await;
    assert_eq!(s, 200, "{paused}");

    let (s, owner_paused) = env
        .call(
            "GET",
            &format!(
                "/api/fs/browse?node={boe_id}&path={}",
                boe.work_dir.display()
            ),
            None,
        )
        .await;
    assert_eq!(
        s, 403,
        "owner must get 403 on own paused node: {owner_paused}"
    );

    for target_node in [boe_id.as_str(), "n_does_not_exist"] {
        let (s, b_resp) = env
            .call_as(
                &carol_cookie,
                Some(&ws_carol_id),
                "GET",
                &format!("/api/fs/browse?node={target_node}&path=/tmp"),
                None,
            )
            .await;
        assert_eq!(
            s, 404,
            "B7 Carol browse on {target_node} must be 404: {b_resp}"
        );

        let (s, d_resp) = env
            .call_as(
                &carol_cookie,
                Some(&ws_carol_id),
                "POST",
                "/api/projects/describe",
                Some(json!({ "path": "/tmp", "node": target_node })),
            )
            .await;
        assert_eq!(
            s, 404,
            "B7 Carol describe on {target_node} must be 404: {d_resp}"
        );

        let (s, c_resp) = env
            .call_as(
                &carol_cookie,
                Some(&ws_carol_id),
                "POST",
                "/api/projects",
                Some(json!({ "name": "probe", "path": "/tmp", "node": target_node })),
            )
            .await;
        assert_eq!(
            s, 404,
            "B7 Carol create on {target_node} must be 404: {c_resp}"
        );
    }

    let (s, resumed) = env
        .call(
            "POST",
            &format!("/api/nodes/{boe_id}/resume"),
            Some(json!({})),
        )
        .await;
    assert_eq!(s, 200, "{resumed}");
    eventually("boe browse succeeds after resume", || async {
        env.call(
            "GET",
            &format!(
                "/api/fs/browse?node={boe_id}&path={}",
                boe.work_dir.display()
            ),
            None,
        )
        .await
        .0 == 200
    })
    .await;
    let (s, carol_after_resume) = env
        .call_as(
            &carol_cookie,
            Some(&ws_carol_id),
            "GET",
            &format!("/api/fs/browse?node={boe_id}&path=/tmp"),
            None,
        )
        .await;
    assert_eq!(
        s, 404,
        "B7 Carol must still get 404 after owner resumes node: {carol_after_resume}"
    );

    // M2: Older Node with execs > 0 and no FEATURE_REMOTE_PROJECT_OPS must return 409
    // node_upgrade_required (not 403 node_exec_disabled).
    let legacy_home_dir = tempfile::tempdir().expect("legacy home");
    let legacy_home = NodeHome(legacy_home_dir.path().to_path_buf());
    let (s, p_code) = env
        .call("POST", "/api/nodes/pairings", Some(json!({})))
        .await;
    assert_eq!(s, 200, "{p_code}");
    let legacy_code = p_code["code"].as_str().unwrap();
    let legacy_pairing =
        steve_node_cli::dial::pair(&legacy_home, &env.base, legacy_code, None, "legacy-node")
            .await
            .expect("pair legacy");
    let (s, c_res) = env
        .call(
            "POST",
            &format!("/api/nodes/{}/confirm", legacy_pairing.node_id),
            Some(json!({})),
        )
        .await;
    assert_eq!(s, 200, "{c_res}");
    let legacy_id = Identity::load(&legacy_home.identity()).expect("legacy id");
    let legacy_node_id = NodeId::new(legacy_pairing.node_id.clone()).unwrap();
    let fake = steve_node_api::testkit::FakeNode::new(legacy_node_id.as_str());
    fake.set_capacity(Capacity {
        sessions: 4,
        jobs: 0,
        execs: 4,
    });
    let ws_url = format!(
        "ws://{}/node/ws",
        env.base.strip_prefix("http://").expect("http base")
    );
    let (mut sink, mut stream) = steve_node_wire::tls::connect(&ws_url, &Trust::LoopbackPlaintext)
        .await
        .expect("tls connect");
    let (_, welcome) = handshake::dial_as(
        &mut sink,
        &mut stream,
        NodeIntro {
            node: &legacy_node_id,
            identity: &legacy_id,
            incarnation: 1,
            hub_id: Some(&legacy_pairing.hub_id),
            hub_key: None,
        },
        PROTOCOL,
    )
    .await
    .expect("handshake dial_as");
    let legacy_conn = Conn::spawn(
        sink,
        stream,
        welcome.generation,
        NodeServer::new(fake),
        ConnOptions {
            side: "n",
            ..Default::default()
        },
    );
    let legacy_row = env.wait_node_ready(legacy_node_id.as_str()).await;
    assert_eq!(legacy_row["exec_allowed"], true, "{legacy_row}");
    assert_eq!(legacy_row["project_ops"], false, "{legacy_row}");
    assert_eq!(legacy_row["remote_git"], false, "{legacy_row}");

    let (s, legacy_browse) = env
        .call(
            "GET",
            &format!("/api/fs/browse?node={legacy_node_id}&path=/tmp"),
            None,
        )
        .await;
    assert_eq!(
        s, 409,
        "M2 legacy node browse must return 409 upgrade required: {legacy_browse}"
    );
    let (s, legacy_create) = env
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "legacy-proj",
                "path": "/tmp",
                "node": legacy_node_id.as_str(),
            })),
        )
        .await;
    assert_eq!(
        s, 409,
        "M2 legacy node create must return 409 upgrade required: {legacy_create}"
    );
    legacy_conn.close(None, steve_node_wire::close::GOODBYE, "done");

    // M3: Duplicate registration returns 400 with no orphan root; archiving removes root only once
    // no active project across any workspace still references that (device_id, path).
    let repo_a = boe.work_dir.join("repo-a");
    std::fs::create_dir_all(&repo_a).unwrap();
    let canon_a = std::fs::canonicalize(&repo_a)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let (s, created_a) = env
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "repo-a",
                "path": repo_a.display().to_string(),
                "node": boe_id,
            })),
        )
        .await;
    assert_eq!(s, 200, "{created_a}");
    let proj_a_id = created_a["id"].as_str().unwrap().to_string();

    let count_root_path = |target: &str| -> usize {
        let txt = std::fs::read_to_string(&roots_file).unwrap();
        let arr: Vec<Value> = serde_json::from_str(&txt).unwrap();
        arr.iter()
            .filter(|entry| entry["path"].as_str() == Some(target))
            .count()
    };
    assert_eq!(count_root_path(&canon_a), 1);

    let (s, dup_a) = env
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "repo-a-dup",
                "path": repo_a.display().to_string(),
                "node": boe_id,
            })),
        )
        .await;
    assert_eq!(s, 400, "M3 duplicate project must return 400: {dup_a}");
    assert_eq!(count_root_path(&canon_a), 1);

    let (s, arch_a) = env
        .call(
            "PATCH",
            &format!("/api/projects/{proj_a_id}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(s, 200, "{arch_a}");
    assert_eq!(
        count_root_path(&canon_a),
        0,
        "M3 archive must revoke remote project root when unused"
    );

    let shared_dir = boe.work_dir.join("shared-multi-ws");
    std::fs::create_dir_all(&shared_dir).unwrap();
    let canon_shared = std::fs::canonicalize(&shared_dir)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let (s, s1) = env
        .call(
            "POST",
            "/api/projects",
            Some(json!({
                "name": "shared-default",
                "path": shared_dir.display().to_string(),
                "node": boe_id,
            })),
        )
        .await;
    assert_eq!(s, 200, "{s1}");
    let s1_id = s1["id"].as_str().unwrap().to_string();

    let (s, ws_alice_2) = env
        .call(
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "Alice Solo WS 2" })),
        )
        .await;
    assert_eq!(s, 200, "{ws_alice_2}");
    let ws_alice_2_id = ws_alice_2["id"].as_str().unwrap().to_string();

    let (s, s2) = env
        .call_as(
            &env.cookie,
            Some(&ws_alice_2_id),
            "POST",
            "/api/projects",
            Some(json!({
                "name": "shared-ws",
                "path": shared_dir.display().to_string(),
                "node": boe_id,
            })),
        )
        .await;
    assert_eq!(s, 200, "{s2}");
    let s2_id = s2["id"].as_str().unwrap().to_string();
    assert_eq!(count_root_path(&canon_shared), 1);

    let (s, arch_s1) = env
        .call(
            "PATCH",
            &format!("/api/projects/{s1_id}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(s, 200, "{arch_s1}");
    assert_eq!(
        count_root_path(&canon_shared),
        1,
        "M3 root must remain while active project exists in another workspace"
    );

    let (s, arch_s2) = env
        .call_as(
            &env.cookie,
            Some(&ws_alice_2_id),
            "PATCH",
            &format!("/api/projects/{s2_id}"),
            Some(json!({ "archived": true })),
        )
        .await;
    assert_eq!(s, 200, "{arch_s2}");
    assert_eq!(
        count_root_path(&canon_shared),
        0,
        "M3 root must be revoked once the last active project referencing it is archived"
    );

    boe.stop(&env).await;
    if let Some(ln) = env.local_node.take() {
        ln.shutdown().await;
    }
}
