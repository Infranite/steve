//! N2 acceptance on the real `steve-hub` binary with remote Nodes on (`STEVE_NODE_LISTEN=1`), and
//! a second Node in its own process with its own `STEVE_HOME`:
//! - the Hub has no harness (its adapters are `/usr/bin/false`); a new item of a Bot whose
//!   execution Node is the remote one is bound there and runs a whole turn over the real
//!   WebSocket (fake ACP), with a permission card answered on the Hub;
//! - the Hub killed mid-turn: the Node keeps the turn going, the restarted Hub catches up and the
//!   turn is never sent again; the Node killed mid-turn: the attempt is `unknown` afterwards and
//!   never re-run;
//! - another Node cannot speak for this Node's session (events, tools), nor dial as it.
//!
//! The Node process is this test binary run again in child mode ([`node_child`]): it runs what
//! the `steve-node` binary runs (`steve_node_cli::dial::{pair, run}`), since a test of this
//! package cannot rely on another package's binary being built.
//!
//! No real host, no real agent, never `~/.steve` or the production port.

mod handed;
mod node_harness;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use steve_runtime::testkit::eventually;
use steve_runtime::testkit::eventually_sync;
use steve_runtime::testkit::process::{Command, ProcessGuard};
use steve_store::testkit::hub::node_process;

use serde_json::{Value, json};
use steve_node_api::testkit::FakeNode;
use steve_node_api::*;
use steve_node_wire::{Identity, RemoteSink, RemoteTools, identity};

const VERSION: &str = "0.9.0";

fn tail(p: &Path) -> String {
    let s = std::fs::read_to_string(p).unwrap_or_default();
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(40)..].join("\n")
}

// ── the Hub ──

struct Home {
    dir: tempfile::TempDir,
    /// The Hub's port, held by the test for every Hub it starts on this home (#429).
    socket: handed::Socket,
    port: u16,
    web: PathBuf,
}

impl Home {
    fn new() -> Home {
        let dir = tempfile::tempdir().expect("tmp");
        let web = dir.path().join("web");
        std::fs::create_dir_all(&web).expect("web");
        std::fs::write(web.join("index.html"), "<html><head></head></html>").expect("index");
        std::fs::write(
            web.join("release.json"),
            json!({"version": VERSION}).to_string(),
        )
        .expect("web version");
        let socket = handed::Socket::new();
        Home {
            port: socket.port(),
            socket,
            web,
            dir,
        }
    }
    fn steve(&self) -> PathBuf {
        self.dir.path().join("steve")
    }
    fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
    fn db_path(&self) -> std::path::PathBuf {
        self.steve().join("data/steve.sqlite3")
    }
    fn log(&self) -> String {
        tail(&self.dir.path().join("hub.log"))
    }
}

/// A running Hub process (its own process group, reaped by [`ProcessGuard`]).
struct Hub(ProcessGuard);

impl Hub {
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The Hub with remote Nodes on and no harness of its own.
fn spawn_hub(h: &Home) -> Hub {
    let mut c = handed::command(env!("CARGO_BIN_EXE_steve-hub"), &[("hub", &h.socket)]);
    c.env("HOME", h.dir.path())
        .env("STEVE_HOME", h.steve())
        .env("STEVE_PORT", h.port.to_string())
        .env("STEVE_HOST", "127.0.0.1")
        .env("STEVE_PUBLIC_URL", h.base())
        .env("STEVE_DEV_LOGIN", "1")
        .env("STEVE_REPO", "/nonexistent")
        .env("STEVE_VAULT_KEYSTORE", "file")
        .env("STEVE_FORBID_REAL_HOSTS", "1")
        .env("STEVE_VERSION", VERSION)
        .env("STEVE_WEB_DIR", &h.web)
        .env("STEVE_NODE_LISTEN", "1")
        // no harness on the Hub's machine: whatever the Hub itself would start fails
        .env("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false")
        .env_remove("STEVE_HARNESS_MANIFEST")
        .env_remove("FAKE_ACP_LOG")
        .env_remove("STEVE_NODE_MODE")
        .env("STEVE_LOCAL_NODE_PORT", "0")
        .env_remove("STEVE_NODE_TLS_PIN")
        .env_remove("STEVE_NODE_TURN_LIMIT_MS")
        .env_remove("STEVE_NO_RESUME")
        .env_remove("STEVE_UPGRADE_ID")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("STEVE_KB_STORE")
        .env_remove("STEVE_OPENVIKING_KEY_FILE")
        .env_remove("STEVE_OPENVIKING_URL")
        .env_remove("STEVE_OPENVIKING_ACCOUNT")
        .env_remove("STEVE_OIDC_ISSUER")
        .stdout(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(h.dir.path().join("hub.log"))
                .expect("hub log"),
        )
        .stderr(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(h.dir.path().join("hub.log"))
                .expect("hub log"),
        )
        .process_group(0);
    for (_, var, _) in steve_acp::adapters::builtin_commands(Path::new("")) {
        c.env(var, "/usr/bin/false");
    }
    Hub(c.spawn().expect("spawn hub"))
}

async fn serving(h: &Home) {
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!("the Hub serves; log:\n{}", h.log())
    });
    eventually(diagnostic, || async {
        let Ok(r) = reqwest::Client::new()
            .get(format!("{}/healthz", h.base()))
            .timeout(Duration::from_secs(2))
            .send()
            .await
        else {
            return false;
        };
        r.json::<Value>().await.is_ok_and(|v| v["ok"] == true)
    })
    .await;
}

struct Client {
    http: reqwest::Client,
    base: String,
    cookie: String,
}

impl Client {
    async fn login(h: &Home) -> Client {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
        let r = http
            .get(format!("{}/auth/dev", h.base()))
            .send()
            .await
            .expect("dev login");
        let cookie = r
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|c| c.starts_with("steve_session_"))
            .map(|c| c.split(';').next().unwrap_or_default().to_string())
            .expect("session cookie");
        Client {
            http,
            base: h.base(),
            cookie,
        }
    }
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut req = self
            .http
            .request(
                reqwest::Method::from_bytes(method.as_bytes()).expect("method"),
                format!("{}{path}", self.base),
            )
            .header("cookie", &self.cookie);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.expect("request");
        let st = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            st,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
    async fn candidates_ready(&self, path: &str, nodes: &[&str]) -> bool {
        let (status, value) = self.call("GET", path, None).await;
        assert_eq!(status, 200, "{value}");
        if value["candidates"].as_array().is_some_and(|rows| {
            nodes.iter().all(|id| {
                rows.iter()
                    .any(|row| row["id"] == *id && row["state"] == "candidate")
            })
        }) {
            return true;
        }
        // A cold probe can time out while the adapter starts. Refresh again while waiting for
        // the reports rather than depending on the background polling interval.
        let (status, report) = self
            .call(
                "GET",
                "/api/system/models?harness=claude-code&fresh=1",
                None,
            )
            .await;
        assert_eq!(status, 200, "{report}");
        false
    }
    async fn say(&self, sid: &str, text: &str) {
        let (st, v) = self
            .call(
                "POST",
                &format!("/api/sessions/{sid}/messages"),
                Some(json!({"text": text})),
            )
            .await;
        assert_eq!(st, 200, "message: {v}");
    }
    /// A new item (no project) on the claude-code bot, and the session it opened.
    /// A new item (no project) of the Bot [`setup`] bound to the second Node.
    async fn item(&self, h: &Home, goal: &str) -> String {
        let (_, state) = self.call("GET", "/api/shell", None).await;
        let bot = state["bots"]
            .as_array()
            .and_then(|bs| bs.iter().find(|b| b["name"] == REMOTE_BOT))
            .and_then(|b| b["id"].as_str())
            .expect("the remote Bot")
            .to_string();
        self.item_on(h, goal, &bot).await
    }
    /// A new item (no project) on `bot`, and the session it opened.
    async fn item_on(&self, h: &Home, goal: &str, bot: &str) -> String {
        let (st, i) = self
            .call(
                "POST",
                "/api/items",
                Some(json!({"goal": goal, "title": "N2 验收", "bot": bot, "project": null})),
            )
            .await;
        assert_eq!(st, 200, "{i}");
        let item = i["id"].as_str().expect("item").to_string();
        let mut sid = None;
        eventually_sync("The item receives its session binding.", || {
            sid = node_process::session_id_by_item(&h.db_path(), &item).unwrap();
            sid.is_some()
        })
        .await;
        sid.expect("session")
    }
    async fn code(&self) -> String {
        let (st, v) = self
            .call("POST", "/api/nodes/pairings", Some(json!({})))
            .await;
        assert_eq!(st, 200, "{v}");
        v["code"].as_str().expect("code").to_string()
    }
    async fn confirm(&self, node: &str) {
        let (st, v) = self
            .call(
                "POST",
                &format!("/api/nodes/{node}/confirm"),
                Some(json!({})),
            )
            .await;
        assert_eq!(st, 200, "confirm: {v}");
    }
}

/// The agent's text entries of `sid` that contain `needle` (stored as `steve.v1`).
fn said(h: &Home, sid: &str, needle: &str) -> i64 {
    node_process::agent_text_count(&h.db_path(), sid, needle).unwrap()
}

/// What the Hub holds about `sid` (for failing assertions).
fn dump(h: &Home, sid: &str) -> String {
    node_process::session_dump(&h.db_path(), sid).unwrap()
}

fn attempts(h: &Home, sid: &str, state: &str) -> i64 {
    node_process::attempt_count(&h.db_path(), sid, state).unwrap()
}

// ── the second Node ──

/// A Node's home: the scripted adapter as its only harness, nothing shared with the Hub's.
struct NodeHome {
    dir: tempfile::TempDir,
}

impl NodeHome {
    fn new() -> NodeHome {
        let dir = tempfile::tempdir().expect("tmp");
        let steve = dir.path().join("steve");
        std::fs::create_dir_all(&steve).unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../steve-acp/tests/fake-acp.js");
        let adapter = dir.path().join("adapter.sh");
        std::fs::write(
            &adapter,
            format!(
                "#!/bin/sh\nexport FAKE_ACP_LOG='{}'\nexec node '{}' \"$@\"\n",
                dir.path().join("acp.log").display(),
                fake.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            steve.join("harness.json"),
            json!({"adapters": {"claude-code": adapter}}).to_string(),
        )
        .unwrap();
        NodeHome { dir }
    }
    fn path(&self) -> &Path {
        self.dir.path()
    }
    fn steve(&self) -> PathBuf {
        self.dir.path().join("steve")
    }
    /// Prompts the Node's agent got that contain `token`.
    fn got(&self, token: &str) -> usize {
        std::fs::read_to_string(self.path().join("acp.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|m| m["method"] == "session/prompt" && m.to_string().contains(token))
            .count()
    }
    fn log(&self) -> String {
        tail(&self.path().join("node.log"))
    }
    fn cmd(&self, mode: &str) -> Command {
        let mut c = Command::new(std::env::current_exe().expect("test binary"));
        c.args(["--exact", "node_child", "--nocapture", "--test-threads=1"])
            .env("STEVE_N2_CHILD", mode)
            .env("HOME", self.path())
            .env("STEVE_HOME", self.steve())
            .env("STEVE_NODE_LOOPBACK_PLAINTEXT", "1")
            .env("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false")
            .env_remove("STEVE_HARNESS_MANIFEST")
            .env_remove("STEVE_PAIR_CODE")
            .env_remove("FAKE_ACP_LOG")
            .stdin(Stdio::null());
        let adapter = self.path().join("adapter.sh");
        for (id, var, _) in steve_acp::adapters::builtin_commands(Path::new("")) {
            if id == "claude-code" {
                c.env(var, &adapter);
            } else {
                c.env(var, "/usr/bin/false");
            }
        }
        c
    }
    /// `steve-node pair <hub>` with the code in the environment: the Node's id.
    fn pair(&self, hub: &Home, code: &str) -> String {
        let out = self
            .cmd("pair")
            .env("STEVE_N2_HUB", hub.base())
            .env("STEVE_PAIR_CODE", code)
            .output()
            .expect("pair");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text.lines()
            // libtest may print `test node_child ... ` on the same line first
            .find_map(|l| l.split_once("N2-PAIRED ").map(|(_, id)| id))
            .expect("paired")
            .trim()
            .to_string()
    }
    /// `steve-node run`, in its own process group.
    fn run(&self) -> NodeProc {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path().join("node.log"))
            .expect("node log");
        let child = self
            .cmd("run")
            .stdout(log.try_clone().expect("log"))
            .stderr(log)
            .process_group(0)
            .spawn()
            .expect("spawn node");
        NodeProc(child)
    }
}

struct NodeProc(ProcessGuard);

impl NodeProc {
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
    fn alive(&mut self) -> bool {
        matches!(self.0.try_wait(), Ok(None))
    }
}

/// The `steve-node` binary's commands, when this test binary is started as a Node; a no-op in
/// a normal test run.
#[tokio::test(flavor = "multi_thread")]
async fn node_child() {
    let Ok(mode) = std::env::var("STEVE_N2_CHILD") else {
        return;
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new("info"))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
    let home = steve_node_cli::config::Home::from_env().expect("home");
    match mode.as_str() {
        "pair" => {
            let url = std::env::var("STEVE_N2_HUB").expect("hub url");
            let code = std::env::var("STEVE_PAIR_CODE").expect("code");
            let p = steve_node_cli::dial::pair(&home, &url, &code, None, "second")
                .await
                .expect("pair");
            println!("N2-PAIRED {}", p.node_id);
        }
        "run" => {
            if let Err(e) = steve_node_cli::dial::run(&home).await {
                eprintln!("steve-node: {e:#}");
                std::process::exit(1);
            }
        }
        _ => panic!("unknown child mode {mode}"),
    }
}

/// The worker Bot whose execution Node is the second Node ([`setup`]).
const REMOTE_BOT: &str = "Remote worker";

/// A Hub with a Bot whose new sessions go to a freshly paired second Node, which is running and
/// linked.
async fn setup() -> (Home, Hub, NodeHome, NodeProc, String) {
    let h = Home::new();
    let hub = spawn_hub(&h);
    serving(&h).await;
    let c = Client::login(&h).await;
    let n = NodeHome::new();
    // the adapter offers its models and modes, so the Node can be a candidate for the Bot
    let adapter = n.path().join("adapter.sh");
    let plain = std::fs::read_to_string(&adapter).unwrap();
    std::fs::write(
        &adapter,
        plain.replace("exec node", "export FAKE_ACP_SHAPE=claude099\nexec node"),
    )
    .unwrap();
    let code = c.code().await;
    let node = n.pair(&h, &code);
    // M1: pairing handed the Node the Hub's identity key; every welcome is checked against it
    let hub_key = steve_node_wire::Identity::load(&h.steve().join("secrets/hub-identity.key"))
        .expect("the hub's identity key")
        .public();
    let paired: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(n.steve().join("node/node.json")).expect("node.json"),
    )
    .expect("pairing");
    assert_eq!(paired["hub_key"], hex::encode(hub_key));
    c.confirm(&node).await;
    let p = n.run();
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The remote Node completes its first live link generation; Hub log:\n{}\nnode:\n{}",
            h.log(),
            n.log()
        )
    });
    eventually_sync(diagnostic, || {
        node_process::node_generation_by_node_id(&h.db_path(), &node).unwrap() > 0
    })
    .await;
    // the owner binds the Node as the Bot's execution Node once it is a candidate for it
    let (st, bot) = c
        .call(
            "POST",
            "/api/bots",
            Some(json!({"name": REMOTE_BOT, "harness": "claude-code",
                        "model": "kiro/claude-opus-5-5", "perm_mode": "ask"})),
        )
        .await;
    assert_eq!(st, 200, "{bot}");
    let path = format!("/api/bots/{}/execution-nodes", bot["id"].as_str().unwrap());
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        let (status, candidates) = c.call("GET", &path, None).await;
        format!(
            "The second Node is a candidate for the Bot; {status} {candidates}\nHub:\n{}\nNode:\n{}",
            h.log(),
            n.log()
        )
    });
    eventually(diagnostic, || async {
        c.candidates_ready(&path, &[node.as_str()]).await
    })
    .await;
    let (st, v) = c.call("PUT", &path, Some(json!({"nodes": [node]}))).await;
    assert_eq!(st, 200, "{v}");
    (h, hub, n, p, node)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_node_runs_a_whole_item() {
    let (h, _hub, n, mut p, node) = setup().await;
    let c = Client::login(&h).await;
    let sid = c.item(&h, "远程验收 @say hello-remote-5R").await;
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The session stores the expected reply text; Hub log:\n{}\nnode:\n{}",
            h.log(),
            n.log()
        )
    });
    eventually_sync(diagnostic, || said(&h, &sid, "hello-remote-5R") > 0).await;
    assert_eq!(
        node_process::binding_node_id_by_session(&h.db_path(), &sid)
            .unwrap()
            .as_deref(),
        Some(node.as_str()),
        "bound to the second Node"
    );
    eventually_sync("The session has a finished runtime attempt.", || {
        attempts(&h, &sid, "finished") >= 1
    })
    .await;
    assert_eq!(n.got("hello-remote-5R"), 1, "the Node's agent got it once");

    // a permission request becomes a card on the Hub; its answer reaches the Node's agent
    c.say(&sid, "@perm Bash").await;
    let mut card = None;
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The session has an open tool-call permission card; Hub log:\n{}\nnode:\n{}",
            h.log(),
            n.log()
        )
    });
    eventually_sync(diagnostic, || {
        card = node_process::decision_id_by_session_tool_call_open(&h.db_path(), &sid).unwrap();
        card.is_some()
    })
    .await;
    let card = card.expect("card");
    let (st, v) = c
        .call(
            "POST",
            &format!("/api/decisions/{card}"),
            Some(json!({"choice": "allow_once"})),
        )
        .await;
    assert_eq!(st, 200, "answer: {v}");
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The session transcript contains the selected permission response; the Node's agent got the answer; node:\n{}",
            n.log()
        )
    });
    eventually_sync(diagnostic, || said(&h, &sid, "perm:selected:") > 0).await;

    // The default local model-job host may exist, but this item's turns and transcript belong
    // only to the remote Node.
    assert_eq!(
        node_process::event_count_by_session_not_finished(&h.db_path(), &sid).unwrap(),
        0
    );
    assert_eq!(
        node_process::attempt_count_by_session_local(&h.db_path(), &sid).unwrap(),
        0,
        "the item's turns never ran on the local model-job host"
    );
    assert!(n.steve().join("node/local").exists(), "the Node's own home");
    assert!(p.alive());
}

#[tokio::test(flavor = "multi_thread")]
async fn hub_restart_keeps_the_work_going_and_nothing_runs_twice() {
    let (h, mut hub, n, mut p, _) = setup().await;
    let c = Client::login(&h).await;
    let sid = c
        .item(&h, "重启验收 @say one-8T @sleep 6000 @say two-8T")
        .await;
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The session stores the expected reply text; Hub log:\n{}\nnode:\n{}",
            h.log(),
            n.log()
        )
    });
    eventually_sync(diagnostic, || said(&h, &sid, "one-8T") > 0).await;
    // the Hub goes away mid-turn; the Node keeps running the turn and comes back to the new Hub
    hub.kill();
    let _hub = spawn_hub(&h);
    serving(&h).await;
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The session stores the expected reply text; Hub log:\n{}\nnode:\n{}",
            h.log(),
            n.log()
        )
    });
    eventually_sync(diagnostic, || said(&h, &sid, "two-8T") > 0).await;
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The session has a finished runtime attempt; {}\nhub:\n{}\nnode:\n{}",
            dump(&h, &sid),
            h.log(),
            n.log()
        )
    });
    eventually_sync(diagnostic, || attempts(&h, &sid, "finished") >= 1).await;
    assert!(p.alive(), "the Node kept running");
    assert_eq!(n.got("one-8T"), 1, "never sent again");
    assert_eq!(
        said(&h, &sid, "one-8T"),
        1,
        "stored once: {}",
        dump(&h, &sid)
    );
    assert_eq!(
        node_process::command_count_start_turn(&h.db_path(), &sid).unwrap(),
        1,
        "{}",
        dump(&h, &sid)
    );
    assert_eq!(attempts(&h, &sid, "unknown"), 0, "{}", dump(&h, &sid));

    // A Node restart leaves the interrupted operation awaiting reconciliation.
    let c = Client::login(&h).await;
    c.say(&sid, "断电验收-K7 @sleep 600000").await;
    eventually_sync(
        "The fake adapter records the target prompt exactly once.",
        || n.got("断电验收-K7") == 1,
    )
    .await;
    p.kill();
    let _p = n.run();
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The interrupted Node attempt remains unknown after restart; {}\nhub:\n{}\nnode:\n{}",
            dump(&h, &sid),
            h.log(),
            n.log()
        )
    });
    eventually_sync(diagnostic, || attempts(&h, &sid, "unknown") == 1).await;
    // Deliberate cross-process quiet window: a late resend must still be observed.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(n.got("断电验收-K7"), 1, "never re-run");
}

/// Pairs an in-process Node (a fresh key) the way `steve-node pair` does; its id.
async fn pair_in_process(h: &Home, c: &Client, id: &Identity) -> NodeId {
    let code = c.code().await;
    let pk = id.public();
    let sig = id.sign(&identity::pair_message(&code, &pk));
    let r = reqwest::Client::new()
        .post(format!("{}/node/pair", h.base()))
        .json(&json!({"code": code, "pubkey": hex::encode(pk), "name": "intruder", "sig": hex::encode(sig)}))
        .send()
        .await
        .expect("pair");
    assert_eq!(r.status().as_u16(), 200);
    let v: Value = r.json().await.expect("json");
    let node = v["node_id"].as_str().expect("node id").to_string();
    c.confirm(&node).await;
    NodeId::new(node).expect("id")
}

#[tokio::test(flavor = "multi_thread")]
async fn another_nodes_session_is_refused() {
    let (h, mut hub, n, _p, node) = setup().await;
    let c = Client::login(&h).await;
    let sid = c.item(&h, "隔离验收 @say iso-3M @sleep 600000").await;
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The correct Node receives the isolated session prompt; node:\n{}",
            n.log()
        )
    });
    eventually_sync(diagnostic, || n.got("iso-3M") == 1).await;
    // what the harness said is in before the count below is taken
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The isolated session stores its reply from the correct Node; node:\n{}",
            n.log()
        )
    });
    eventually_sync(diagnostic, || said(&h, &sid, "iso-3M") >= 1).await;
    let exec: ExecutionRef = serde_json::from_str(
        &node_process::attempt_a_execution_by_session(&h.db_path(), &sid)
            .unwrap()
            .expect("attempt"),
    )
    .expect("execution");

    // a second paired Node, linked over the real listener
    let idb = Identity::generate().expect("key");
    let b = pair_in_process(&h, &c, &idb).await;
    let hub_id = node_process::setting_value_default_by_key(&h.db_path(), "node.hub_id")
        .unwrap()
        .expect("hub id");
    let ws = format!("ws://127.0.0.1:{}/node/ws", h.port);
    let fb = FakeNode::new(b.as_str());
    let lb = node_harness::dial_url(&ws, &hub_id, &idb, &b, fb.clone(), 1)
        .await
        .expect("B links");
    fb.connect(Arc::new(RemoteSink(lb.link.clone())));
    let before = node_process::event_count_by_session_events(&h.db_path(), &sid).unwrap();

    // B reports text for A's attempt: refused whole, nothing stored, audited
    let e = RemoteSink(lb.link.clone())
        .commit(EventBatch {
            events: vec![NodeEvent {
                schema: 1,
                id: EventId::new("forged_1").unwrap(),
                at: Timestamp(1),
                cursor: Watermark {
                    stream: StreamId::new("st_forged").unwrap(),
                    epoch: Epoch::new("e1").unwrap(),
                    seq: 1,
                },
                subject: Subject::Execution(exec.clone()),
                body: EventBody::TextDelta {
                    message: "m".into(),
                    block: "b".into(),
                    utf8_offset: 0,
                    text: "I am A".into(),
                },
            }],
        })
        .await
        .expect_err("refused");
    assert_eq!(e.code, Code::Forbidden);
    assert_eq!(
        node_process::event_count_by_session_events(&h.db_path(), &sid).unwrap(),
        before
    );
    assert_eq!(said(&h, &sid, "I am A"), 0);
    assert_eq!(
        node_process::node_audit_count_by_node_id_foreign_event(&h.db_path(), b.as_str()).unwrap(),
        1
    );

    // B calls Steve's tools as A's attempt: refused
    let r = RemoteTools(lb.link.clone())
        .call(ToolCall {
            id: CallId::new("c1").unwrap(),
            execution: exec.clone(),
            catalog: Revision::new("c1").unwrap(),
            name: "steve_update".into(),
            args: json!({"now": "x"}),
            deadline: Timestamp(i64::MAX / 2),
        })
        .await;
    assert!(
        matches!(&r, Err(e) if e.code == Code::Forbidden)
            || matches!(&r, Ok(ToolResult::Failed { error }) if error.code == Code::Forbidden),
        "{r:?}"
    );

    // B's own work, as the Hub would hold it (a session, turn, attempt and command bound to B),
    // so B's events pass the subject check: only the ids in their bodies point at A's session
    {
        node_process::seed_remote_attempt(&h.db_path(), &sid, b.as_str()).unwrap();
    }
    // B has a session here now, so a Hub restart starts B's coordinator: B's events reach it
    hub.kill();
    let _hub = spawn_hub(&h);
    serving(&h).await;
    let fb = FakeNode::new(b.as_str());
    let lb = node_harness::dial_url(&ws, &hub_id, &idb, &b, fb.clone(), 1)
        .await
        .expect("B links again");
    fb.connect(Arc::new(RemoteSink(lb.link.clone())));
    let own_b = ExecutionRef::Turn {
        session: SessionId::new("s_b_own").unwrap(),
        turn: TurnId::new("t_b_own").unwrap(),
        attempt: AttemptId::new("a_b_own").unwrap(),
    };
    let spoof = |n: u64, subject: Subject, body: EventBody| EventBatch {
        events: vec![NodeEvent {
            schema: 1,
            id: EventId::new(format!("spoof_{n}")).unwrap(),
            at: Timestamp(1),
            cursor: Watermark {
                stream: StreamId::new(format!("st_spoof_{n}")).unwrap(),
                epoch: Epoch::new("e1").unwrap(),
                seq: 1,
            },
            subject,
            body,
        }],
    };
    let a_revision = node_process::binding_node_revision_by_session(&h.db_path(), &sid).unwrap();
    let a_op = node_process::attempt_a_operation_id_by_session(&h.db_path(), &sid)
        .unwrap()
        .expect("A's operation");
    let a_receipt = node_process::command_receipt_by_operation(&h.db_path(), &a_op).unwrap();
    let action = Action::Delete { paths: vec![] };
    let spoofs = [
        // a card on A's session from B's own turn: the request names A's session
        spoof(
            1,
            Subject::Execution(own_b.clone()),
            EventBody::PermissionRequested {
                request: PermissionRequest {
                    id: PermissionId::new("perm_spoof").unwrap(),
                    execution: ExecutionRef::Turn {
                        session: SessionId::new(sid.clone()).unwrap(),
                        turn: TurnId::new("t_b_own").unwrap(),
                        attempt: AttemptId::new("a_b_own").unwrap(),
                    },
                    invocation: CallId::new("call_spoof").unwrap(),
                    title: "rm -rf spoofed".into(),
                    digest: permission_digest(&action, &[]).unwrap(),
                    action,
                    preconditions: vec![],
                    choices: vec![PermissionDecision::AllowOnce, PermissionDecision::Reject],
                    expires_at: Timestamp(i64::MAX / 2),
                    own_pids: vec![],
                },
            },
        ),
        // B's own session reports a view of A's session (its revision)
        spoof(
            2,
            Subject::Session {
                session: SessionId::new("s_b_own").unwrap(),
            },
            EventBody::SessionChanged {
                view: SessionView {
                    id: SessionId::new(sid.clone()).unwrap(),
                    revision: Revision::new("rev_spoofed").unwrap(),
                    phase: SessionPhase::Released,
                    active: None,
                    effective: HarnessChoice {
                        harness: "codex".into(),
                        model: Some("spoofed-model".into()),
                        effort: None,
                    },
                    effort_mapping: None,
                    effective_permissions: PermissionMode::Ask,
                    guarantees: vec![],
                    resume: None,
                },
            },
        ),
        // B's own operation carries the receipt of A's turn
        spoof(
            3,
            Subject::Operation {
                operation: OperationId::new("op_b_own").unwrap(),
            },
            EventBody::OperationChanged {
                receipt: Receipt {
                    operation: OperationId::new(a_op.clone()).unwrap(),
                    state: Observed::Unknown {
                        reason: "spoofed".into(),
                    },
                },
            },
        ),
    ];
    for batch in spoofs {
        let e = RemoteSink(lb.link.clone())
            .commit(batch.clone())
            .await
            .expect_err("a body naming another node's work is refused");
        assert_eq!(e.code, Code::Forbidden, "{batch:?}");
    }
    assert_eq!(
        node_process::decision_count_by_session(&h.db_path(), &sid).unwrap(),
        0,
        "no card on A's session"
    );
    assert_eq!(
        node_process::event_count_by_session_permission(&h.db_path(), &sid).unwrap(),
        0
    );
    assert_eq!(
        node_process::binding_node_revision_by_session(&h.db_path(), &sid).unwrap(),
        a_revision,
        "A's session revision untouched"
    );
    assert_eq!(
        node_process::command_receipt_by_operation(&h.db_path(), &a_op).unwrap(),
        a_receipt,
        "A's receipt untouched"
    );
    assert_eq!(
        node_process::node_audit_count_by_node_id_foreign_event(&h.db_path(), b.as_str()).unwrap(),
        4
    );

    // another Node's own process claiming to be A is refused at the handshake, and stops
    let nb = NodeHome::new();
    let code = c.code().await;
    let real_b = nb.pair(&h, &code);
    c.confirm(&real_b).await;
    let f = nb.steve().join("node/node.json");
    let mut pairing: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
    pairing["node_id"] = json!(node);
    std::fs::write(&f, pairing.to_string()).unwrap();
    let mut impostor = nb.run();
    let t0 = std::time::Instant::now();
    let mut status = None;
    eventually_sync(
        "The impostor Node process exits; its refusal status and log are checked next.",
        || {
            if let Ok(Some(s)) = impostor.0.try_wait() {
                status = Some(s);
                return true;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(30),
                "refused, not retried forever; node:\n{}",
                nb.log()
            );
            false
        },
    )
    .await;
    let status = status.expect("impostor exit observed");
    assert!(!status.success());
    assert!(nb.log().contains("refused"), "{}", nb.log());
    // and A's turn is untouched
    assert_eq!(n.got("iso-3M"), 1);
    assert_eq!(attempts(&h, &sid, "unknown"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn bot_teams_keep_discovery_separate_from_authorized_dispatch() {
    let h = Home::new();
    let _hub = spawn_hub(&h);
    serving(&h).await;
    let c = Client::login(&h).await;
    let (_, bot) = c
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name":"Team worker", "harness":"claude-code",
                "model":"kiro/claude-opus-5-5", "perm_mode":"ask"
            })),
        )
        .await;
    let bot = bot["id"].as_str().expect("Bot created");
    let path = format!("/api/bots/{bot}/execution-nodes");
    let a = NodeHome::new();
    let b = NodeHome::new();
    for home in [&a, &b] {
        let p = home.path().join("adapter.sh");
        let plain = std::fs::read_to_string(&p).unwrap();
        std::fs::write(
            &p,
            plain.replace("exec node", "export FAKE_ACP_SHAPE=claude099\nexec node"),
        )
        .unwrap();
    }
    let p = a.path().join("adapter.sh");
    let plain = std::fs::read_to_string(&p).unwrap();
    std::fs::write(
        &p,
        plain.replace(
            "exec node",
            "export FAKE_ACP_MODEL_ALIAS=option=team-a-only\nexec node",
        ),
    )
    .unwrap();
    let id_a = a.pair(&h, &c.code().await);
    let id_b = b.pair(&h, &c.code().await);
    c.confirm(&id_a).await;
    c.confirm(&id_b).await;
    let _proc_a = a.run();
    let mut proc_b = b.run();
    eventually_sync(
        "Both test Nodes complete their live link generations.",
        || {
            [&id_a, &id_b]
                .iter()
                .all(|id| node_process::node_generation_by_node_id(&h.db_path(), id).unwrap() > 0)
        },
    )
    .await;
    // A linked Node is pending until its first probe lands; wait for both to become candidates.
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        let (_, candidates) = c.call("GET", &path, None).await;
        format!(
            "Both test Nodes are candidates; {candidates}\nHub:\n{}",
            h.log()
        )
    });
    eventually(diagnostic, || async {
        c.candidates_ready(&path, &[id_a.as_str(), id_b.as_str()])
            .await
    })
    .await;
    let (status, discovery) = c.call("GET", &path, None).await;
    assert_eq!(status, 200, "{discovery}");
    assert_eq!(
        discovery["bindings"],
        json!(["local"]),
        "discovery is not authorization: {discovery}"
    );
    for id in [&id_a, &id_b] {
        assert!(
            discovery["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| { n["id"] == id.as_str() && n["state"] == "candidate" }),
            "{id}: {discovery}"
        );
    }

    let (_, limited) = c
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name":"Only A", "harness":"claude-code", "model":"team-a-only"
            })),
        )
        .await;
    let limited_path = format!(
        "/api/bots/{}/execution-nodes",
        limited["id"].as_str().unwrap()
    );
    let (_, limited) = c.call("GET", &limited_path, None).await;
    assert!(
        limited["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == id_b && n["reason"] == "model"),
        "{limited}"
    );
    let (st, v) = c
        .call("PUT", &limited_path, Some(json!({"nodes":[id_b]})))
        .await;
    assert_eq!(st, 409, "{v}");

    let (st, v) = c.call("PUT", &path, Some(json!({"nodes":[id_a]}))).await;
    assert_eq!(st, 200, "{v}");
    let (st, v) = c
        .call(
            "POST",
            "/api/bot-teams",
            Some(json!({
                "name":"Unbound", "members":[{"bot":bot,"nodes":[id_b]}]
            })),
        )
        .await;
    assert_eq!(st, 409, "a Team cannot grant a candidate: {v}");

    let (st, v) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title":"Original team", "goal":"@say bound-before-team", "bot":bot, "project":null
            })),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    async fn session_of(c: &Client, item: &str) -> Value {
        let (status, view) = c
            .call(
                "GET",
                &format!("/api/views?kind=session&items={item}"),
                None,
            )
            .await;
        assert_eq!(status, 200, "{view}");
        assert_eq!(view["views"].as_array().unwrap().len(), 1, "{view}");
        view["views"][0].clone()
    }
    let old_id = v["id"].as_str().unwrap();
    assert_eq!(session_of(&c, old_id).await["node_id"], id_a);
    assert_eq!(b.got("bound-before-team"), 0);

    let (st, v) = c
        .call("PUT", &path, Some(json!({"nodes":[id_b,id_a]})))
        .await;
    assert_eq!(st, 200, "{v}");
    let mut team_ids = vec![];
    for (name, nodes) in [
        ("A only", json!([id_a])),
        ("B only", json!([id_b])),
        ("Both", Value::Null),
    ] {
        let (st, v) = c
            .call(
                "POST",
                "/api/bot-teams",
                Some(json!({"name":name,"members":[{"bot":bot,"nodes":nodes}]})),
            )
            .await;
        assert_eq!(st, 200, "{v}");
        team_ids.push(v["id"].as_str().unwrap().to_string());
    }
    let [team_a, team_b, both] = team_ids.as_slice() else {
        unreachable!()
    };
    async fn default_team(c: &Client, team: &str) {
        let (st, v) = c
            .call("PUT", "/api/bot-teams/default", Some(json!({"team":team})))
            .await;
        assert_eq!(st, 200, "{v}");
    }
    async fn make(c: &Client, bot: &str, team: Option<&str>, goal: &str) -> Value {
        let mut body = json!({"title":"Team test","bot":bot,"project":null,"goal":goal});
        if let Some(team) = team {
            body["team"] = json!(team);
        }
        let (st, v) = c.call("POST", "/api/items", Some(body)).await;
        assert_eq!(st, 200, "{v}");
        let (st, v) = c
            .call(
                "GET",
                &format!("/api/items/{}", v["id"].as_str().unwrap()),
                None,
            )
            .await;
        assert_eq!(st, 200, "{v}");
        v
    }
    default_team(&c, team_a).await;
    let run = make(&c, bot, None, "@sleep 4500 @say never-moved").await;
    let rid = run["id"].as_str().unwrap();
    let session = session_of(&c, rid).await;
    let sid = session["id"].as_str().unwrap();
    assert_eq!(run["dispatch"]["team"]["id"], team_a.as_str());
    assert_eq!(run["dispatch"]["team"]["source"], "default");
    assert_eq!(session["node_id"], id_a);
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "Node A receives the session originally pinned to it; A received work: {}",
            a.log()
        )
    });
    eventually_sync(diagnostic, || a.got("never-moved") == 1).await;
    default_team(&c, team_b).await;
    let second = make(&c, bot, None, "@say default-to-B").await;
    assert_eq!(
        session_of(&c, second["id"].as_str().unwrap()).await["node_id"],
        id_b
    );
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "Node B receives the new default session; B received work: {}",
            b.log()
        )
    });
    eventually_sync(diagnostic, || b.got("default-to-B") == 1).await;
    let explicit = make(&c, bot, Some(team_a), "@say team-override").await;
    assert_eq!(explicit["dispatch"]["team"]["source"], "explicit");
    assert_eq!(
        session_of(&c, explicit["id"].as_str().unwrap()).await["node_id"],
        id_a
    );
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The old session completes on its original Node; old session completed: {}",
            dump(&h, sid)
        )
    });
    eventually_sync(diagnostic, || said(&h, sid, "never-moved") > 0).await;
    assert_eq!(b.got("never-moved"), 0);
    let (_, again) = c.call("GET", &format!("/api/items/{rid}"), None).await;
    let again_session = session_of(&c, rid).await;
    assert_eq!(again_session["id"], sid);
    assert_eq!(again_session["node_id"], id_a);
    assert_eq!(again["dispatch"]["team"]["id"], team_a.as_str());

    proc_b.kill();
    eventually(
        "The placement response reports the unavailable Node as offline.",
        || async {
            let (_, v) = c.call("GET", &path, None).await;
            v["candidates"].as_array().is_some_and(|ns| {
                ns.iter()
                    .any(|n| n["id"] == id_b && n["reason"] == "offline")
            })
        },
    )
    .await;
    let (status, blocked) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Blocked Team", "bot": bot, "project": null, "goal": "@say must-not-cross"
            })),
        )
        .await;
    assert_eq!(status, 409, "{blocked}");
    assert_eq!(blocked["placement"]["reason"], "offline");
    assert_eq!(a.got("must-not-cross"), 0);
    let fallback = make(&c, bot, Some(both), "@say fallback-to-A").await;
    let fallback = session_of(&c, fallback["id"].as_str().unwrap()).await;
    assert_eq!(fallback["node_id"], id_a);
    assert_eq!(fallback["placement"]["reason"], "explicit");
    assert!(
        fallback["placement"]["rejected"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["reason"] == "offline")
    );
    // A second workspace member removes the remote owner's exclusive admission. Use a
    // fixture user, not credentials, and assert that formerly granted device reports vanish.
    node_process::seed_nonowner_member(&h.db_path()).unwrap();
    let (_, hidden) = c.call("GET", &path, None).await;
    assert!(!hidden.to_string().contains(&id_a), "{hidden}");
    assert!(!hidden.to_string().contains(&id_b), "{hidden}");
    let (_, presets) = c.call("GET", "/api/bot-teams", None).await;
    assert!(!presets.to_string().contains(&id_a), "{presets}");
    assert!(!presets.to_string().contains(&id_b), "{presets}");
    let narrowed = presets["teams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == team_a.as_str())
        .unwrap();
    assert_eq!(narrowed["members"][0]["nodes"], json!([]));
    let (status, refused) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Blocked Team", "bot": bot, "team": team_a, "project": null,
                "goal": "@say must-not-share"
            })),
        )
        .await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["placement"]["reason"], "unauthorized");
    assert_eq!(a.got("must-not-share"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn load_balanced_tag_aware_and_pinned_node_dispatch() {
    let h = Home::new();
    let _hub = spawn_hub(&h);
    serving(&h).await;
    let c = Client::login(&h).await;
    let (_, bot) = c
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name": "Balanced worker", "harness": "claude-code",
                "model": "kiro/claude-opus-5-5", "perm_mode": "ask"
            })),
        )
        .await;
    let bot = bot["id"].as_str().expect("Bot created").to_string();
    let path = format!("/api/bots/{bot}/execution-nodes");
    let a = NodeHome::new();
    let b = NodeHome::new();
    for home in [&a, &b] {
        let p = home.path().join("adapter.sh");
        let plain = std::fs::read_to_string(&p).unwrap();
        std::fs::write(
            &p,
            plain.replace("exec node", "export FAKE_ACP_SHAPE=claude099\nexec node"),
        )
        .unwrap();
    }
    let id_a = a.pair(&h, &c.code().await);
    let id_b = b.pair(&h, &c.code().await);
    c.confirm(&id_a).await;
    c.confirm(&id_b).await;
    let _proc_a = a.run();
    let mut proc_b = b.run();
    eventually_sync(
        "Both test Nodes complete their live link generations.",
        || {
            [&id_a, &id_b]
                .iter()
                .all(|id| node_process::node_generation_by_node_id(&h.db_path(), id).unwrap() > 0)
        },
    )
    .await;
    eventually("Both test Nodes become candidates.", || async {
        c.candidates_ready(&path, &[id_a.as_str(), id_b.as_str()])
            .await
    })
    .await;

    // Bind id_a first, then id_b: legacy first-bound dispatch would send everything to id_a.
    let (st, v) = c
        .call("PUT", &path, Some(json!({"nodes": [id_a, id_b]})))
        .await;
    assert_eq!(st, 200, "{v}");

    let (st, v) = c
        .call(
            "PUT",
            &format!("/api/node-tags/{id_a}"),
            Some(json!({"tags": ["macos", "heavy"]})),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let (st, v) = c
        .call(
            "PUT",
            &format!("/api/node-tags/{id_b}"),
            Some(json!({"tags": ["macos", "fast"]})),
        )
        .await;
    assert_eq!(st, 200, "{v}");

    async fn session_of(c: &Client, item: &str) -> Value {
        let (status, view) = c
            .call(
                "GET",
                &format!("/api/views?kind=session&items={item}"),
                None,
            )
            .await;
        assert_eq!(status, 200, "{view}");
        assert_eq!(view["views"].as_array().unwrap().len(), 1, "{view}");
        view["views"][0].clone()
    }

    // 1. Load-balanced selection across id_a and id_b.
    let (st, first) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "LB 1", "bot": bot, "project": null,
                "goal": "@sleep 6000 @say lb-one"
            })),
        )
        .await;
    assert_eq!(st, 200, "{first}");
    let first_node = session_of(&c, first["id"].as_str().unwrap()).await["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(first_node == id_a || first_node == id_b, "{first_node}");
    eventually(
        "The first Node reflects its active session in dispatch-nodes.",
        || async {
            let (st, v) = c.call("GET", "/api/dispatch-nodes", None).await;
            st == 200
                && v["nodes"].as_array().is_some_and(|ns| {
                    ns.iter().any(|n| {
                        n["id"] == first_node.as_str()
                            && n["active_sessions"].as_i64().unwrap_or(0) >= 1
                    })
                })
        },
    )
    .await;

    let (st, second) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "LB 2", "bot": bot, "project": null, "goal": "@say lb-two"
            })),
        )
        .await;
    assert_eq!(st, 200, "{second}");
    let second_node = session_of(&c, second["id"].as_str().unwrap()).await["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(
        second_node, first_node,
        "load balancing should choose the idle Node instead of piling on the active one"
    );
    let other_home = if second_node == id_a { &a } else { &b };
    eventually_sync("Idle Node runs the second item.", || {
        other_home.got("lb-two") == 1
    })
    .await;

    // 2. Multi-tag AND matching: only id_b carries both "macos" and "fast".
    let (st, tagged) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Tag AND", "bot": bot, "project": null,
                "node_tags": ["macos", "fast"],
                "goal": "@say tag-fast"
            })),
        )
        .await;
    assert_eq!(st, 200, "{tagged}");
    assert_eq!(
        session_of(&c, tagged["id"].as_str().unwrap()).await["node_id"],
        id_b
    );
    eventually_sync("Node B executes the multi-tag item.", || {
        b.got("tag-fast") == 1
    })
    .await;

    let (st, missing_tag) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Missing tag", "bot": bot, "project": null,
                "node_tags": ["macos", "nonexistent"],
                "goal": "@say never-tag"
            })),
        )
        .await;
    assert_eq!(st, 409, "{missing_tag}");
    assert_eq!(missing_tag["placement"]["reason"], "tag");

    // 3. Explicit Node pinning: strictly uses specified Node even when loaded, and never falls back silently.
    let (st, pin_busy) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Busy A", "bot": bot, "project": null,
                "node": id_a, "goal": "@sleep 6000 @say busy-pin-a"
            })),
        )
        .await;
    assert_eq!(st, 200, "{pin_busy}");
    eventually(
        "Node A shows active turn load before positive pin check.",
        || async {
            let (st, v) = c.call("GET", "/api/dispatch-nodes", None).await;
            st == 200
                && v["nodes"].as_array().is_some_and(|ns| {
                    ns.iter().any(|n| {
                        n["id"] == id_a.as_str() && n["active_sessions"].as_i64().unwrap_or(0) >= 1
                    })
                })
        },
    )
    .await;

    let (st, pinned) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Pinned A", "bot": bot, "project": null,
                "node": id_a, "goal": "@say pinned-a"
            })),
        )
        .await;
    assert_eq!(st, 200, "{pinned}");
    let pinned_id = pinned["id"].as_str().unwrap();
    let pinned_sess = session_of(&c, pinned_id).await;
    assert_eq!(pinned_sess["node_id"], id_a);
    assert_eq!(pinned_sess["placement"]["reason"], "explicit");
    let store = steve_store::Store::open(&h.db_path(), steve_store::NoPublisher).unwrap();
    let pinned_initial = store
        .read(|r| steve_store::bot_dispatch::initial(r, pinned_id))
        .unwrap()
        .expect("initial bot placement");
    assert_eq!(
        pinned_initial.required_node.as_ref().map(|n| n.as_str()),
        Some(id_a.as_str())
    );
    eventually_sync(
        "Node A runs the explicitly pinned item even while busy.",
        || a.got("pinned-a") == 1,
    )
    .await;

    proc_b.kill();
    eventually("Node B becomes offline.", || async {
        let (_, v) = c.call("GET", &path, None).await;
        v["candidates"].as_array().is_some_and(|ns| {
            ns.iter()
                .any(|n| n["id"] == id_b && n["reason"] == "offline")
        })
    })
    .await;

    let (st, pinned_offline) = c
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title": "Pinned offline B", "bot": bot, "project": null,
                "node": id_b, "goal": "@say must-not-fallback-a"
            })),
        )
        .await;
    assert_eq!(st, 409, "{pinned_offline}");
    assert_eq!(pinned_offline["placement"]["reason"], "offline");
    assert_eq!(a.got("must-not-fallback-a"), 0);
}
