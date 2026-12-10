//! Queued session messages over HTTP on the wired Hub, with the scripted ACP agent of steve-acp
//! (`fake-acp.js`, run by node) as the claude-code adapter: edit, withdraw, send now during a slow
//! turn, and the 409 for a row a turn already took. Temp STEVE_HOME, no real agent or host.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use steve_runtime::testkit::eventually;

use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;

#[path = "support/local_node.rs"]
mod local_node;

struct Env {
    _home: tempfile::TempDir,
    _local_node: Option<local_node::AttachedLocalNode>,
    base: String,
    http: reqwest::Client,
    cookie: String,
    log: PathBuf,
    db: PathBuf,
}

impl Env {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.base))
            .header("cookie", &self.cookie);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.expect("request");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    fn events_log(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect()
    }

    fn first_spawn_pid(&self) -> Option<i32> {
        self.events_log()
            .into_iter()
            .find_map(|m| m["spawn"]["pid"].as_i64())
            .and_then(|pid| i32::try_from(pid).ok())
    }

    fn has_method(&self, method: &str) -> bool {
        self.events_log().into_iter().any(|m| m["method"] == method)
    }

    /// Prompt texts the fake agent received, in order.
    fn prompts(&self) -> Vec<String> {
        self.events_log()
            .into_iter()
            .filter(|m| m["method"] == "session/prompt")
            .map(|m| {
                m["params"]["prompt"]
                    .as_array()
                    .map(|ps| {
                        ps.iter()
                            .filter_map(|p| p["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    /// The open decision `id` as `/api/views/page?kind=decision&status=open` lists it.
    async fn open_decision(&self, id: &str) -> Value {
        let (_, st) = self
            .call("GET", &format!("/api/views?kind=decision&ids={id}"), None)
            .await;
        st["views"]
            .as_array()
            .and_then(|ds| ds.iter().find(|d| d["id"] == id))
            .cloned()
            .unwrap_or(Value::Null)
    }

    async fn session(&self, id: &str) -> Value {
        let (s, v) = self.call("GET", &format!("/api/sessions/{id}"), None).await;
        assert_eq!(s, 200, "{v}");
        v
    }

    async fn queued(&self, id: &str) -> Vec<Value> {
        let (s, v) = self
            .call("GET", &format!("/api/sessions/{id}/queued"), None)
            .await;
        assert_eq!(s, 200, "{v}");
        v.as_array().cloned().unwrap_or_default()
    }

    async fn kinds(&self, id: &str) -> Vec<String> {
        let (_, v) = self
            .call("GET", &format!("/api/sessions/{id}/events"), None)
            .await;
        v["events"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|e| e["kind"].as_str().map(String::from))
            .collect()
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

async fn start() -> Env {
    start_with_env(&[]).await
}

async fn start_with_env(extra_env: &[(&str, String)]) -> Env {
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path().to_path_buf();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    assert_ne!(port, 8440);
    let fake = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../steve-acp/tests/fake-acp.js");
    let log = h.join("acp.log");
    let adapter = h.join("fake-acp.sh");
    let mut script = format!(
        "#!/bin/sh\nexport FAKE_ACP_LOG={}\n",
        shell_quote(&log.display().to_string())
    );
    for (k, v) in extra_env {
        script.push_str(&format!("export {k}={}\n", shell_quote(v)));
    }
    script.push_str(&format!(
        "exec node {} \"$@\"\n",
        shell_quote(&fake.display().to_string())
    ));
    std::fs::write(&adapter, script).expect("write adapter wrapper");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755))
        .expect("chmod adapter wrapper");
    let mut vars: HashMap<String, String> = HashMap::new();
    for (k, v) in [
        ("HOME", h.display().to_string()),
        ("STEVE_HOME", h.join("steve").display().to_string()),
        ("STEVE_PORT", port.to_string()),
        ("STEVE_HOST", "127.0.0.1".into()),
        ("STEVE_PUBLIC_URL", format!("http://127.0.0.1:{port}")),
        ("STEVE_DEV_LOGIN", "1".into()),
        // the fake agent's stops reach the card as they did; Steve's own continues are tested in steve-core
        ("STEVE_TAKEOVER_CONTINUES", "0".into()),
        ("STEVE_REPO", "/nonexistent".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_FORBID_REAL_HOSTS", "1".into()),
        // the local Node runs the sessions (the Hub runs none itself)
        ("STEVE_LOCAL_NODE_PORT", "0".into()),
        ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CLAUDE", adapter.display().to_string()),
        ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
        ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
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
    let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get.clone())).expect("wire");
    let local_node = local_node::attach(&w, &cfg, &vars).await;
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus).with_modules(w.modules);
    steve_hub::app::boot(&st).await.expect("boot");
    local_node::start_jobs(w.jobs, &st.jobs);
    let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    let base = format!("http://127.0.0.1:{port}");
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
        .find(|c| c.starts_with("steve_session="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string())
        .expect("session cookie");
    Env {
        _home: home,
        _local_node: local_node,
        base,
        http,
        cookie,
        log,
        db: cfg.db_path(),
    }
}

/// An item whose first turn runs `goal` on the fake agent; returns its session id.
async fn item(e: &Env, goal: &str) -> String {
    let before = e.prompts().len();
    let (_, state) = e.call("GET", "/api/shell", None).await;
    let bot = state["bots"]
        .as_array()
        .and_then(|bs| bs.iter().find(|b| b["harness"] == "claude-code"))
        .and_then(|b| b["id"].as_str())
        .expect("a claude-code bot")
        .to_string();
    let (s, i) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({"goal": goal, "title": "排队测试", "bot": bot, "project": null})),
        )
        .await;
    assert_eq!(s, 200, "{i}");
    let iid = i["id"].as_str().expect("item id").to_string();
    let (_, ss) = e
        .call("GET", &format!("/api/views?kind=session&items={iid}"), None)
        .await;
    let sid = ss["views"]
        .as_array()
        .and_then(|ss| ss.iter().find(|s| s["item_id"] == iid.as_str()))
        .and_then(|s| s["id"].as_str())
        .unwrap_or_else(|| panic!("no session of {iid} in {ss}"))
        .to_string();
    eventually("The session reports both busy and running.", || async {
        let s = e.session(&sid).await;
        s["busy"] == true && s["status"] == "running"
    })
    .await;
    let prompt_diag = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The adapter receives the item's opening prompt before returning: {:?}",
            e.prompts()
        )
    });
    eventually(prompt_diag, || async { e.prompts().len() == before + 1 }).await;
    sid
}

async fn say(e: &Env, sid: &str, text: &str) -> String {
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/sessions/{sid}/messages"),
            Some(json!({"text": text, "mode": "queue"})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    v["result"].as_str().unwrap_or_default().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn edit_withdraw_and_send_now_during_a_slow_turn() {
    let e = start().await;
    let sid = item(&e, "慢慢做 @sleep 20000").await;
    let (_, st) = e.call("GET", "/api/summary", None).await;
    assert_eq!(st["hold"], Value::Null, "no release hold");

    // an approval the agent asked for from inside its turn: the card says the agent is still finishing
    steve_store::testkit::hub::api::seed_midturn_approval(&e.db, &sid).unwrap();

    for t in ["一", "二", "三"] {
        assert_eq!(say(&e, &sid, t).await, "queued");
    }
    // (the row was written behind the store's back; queueing published, so the state is fresh)
    assert_eq!(e.open_decision("dec_midturn").await["session_id"], sid);
    assert_eq!(e.session(&sid).await["status"], "running");
    let q = e.queued(&sid).await;
    let ids: Vec<String> = q
        .iter()
        .map(|x| x["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        q.iter()
            .map(|x| x["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["一", "二", "三"]
    );

    // edit
    let (s, v) = e
        .call(
            "PATCH",
            &format!("/api/sessions/{sid}/queued/{}", ids[1]),
            Some(json!({"text": "二（改过）"})),
        )
        .await;
    assert_eq!((s, v["text"].as_str()), (200, Some("二（改过）")), "{v}");
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/sessions/{sid}/queued/{}", ids[1]),
            Some(json!({"text": "  "})),
        )
        .await;
    assert_eq!(s, 400, "blank text is refused");

    // withdraw: the row comes back for the composer
    let (s, v) = e
        .call(
            "DELETE",
            &format!("/api/sessions/{sid}/queued/{}", ids[0]),
            None,
        )
        .await;
    assert_eq!((s, v["text"].as_str()), (200, Some("一")), "{v}");
    let (s, _) = e
        .call(
            "DELETE",
            &format!("/api/sessions/{sid}/queued/{}", ids[0]),
            None,
        )
        .await;
    assert_eq!(s, 409, "already gone");

    // another workspace's view is a 404 (a made-up session)
    let (s, _) = e
        .call(
            "DELETE",
            &format!("/api/sessions/ses_nope/queued/{}", ids[2]),
            None,
        )
        .await;
    assert_eq!(s, 404);

    // send now: the slow turn is interrupted, the queue runs next with 三 first
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/sessions/{sid}/queued/{}/send-now", ids[2]),
            None,
        )
        .await;
    assert_eq!((s, v["result"].as_str()), (200, Some("interrupted")), "{v}");
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The adapter receives both queued prompts in order; the next turn starts: {:?}",
            e.prompts()
        )
    });
    eventually(diagnostic, || async { e.prompts().len() == 2 }).await;
    assert_eq!(e.prompts()[1], "三\n\n二（改过）");
    assert!(e.queued(&sid).await.is_empty());

    // the rows are gone with the turn: edit and send-now are 409s, nothing is resent
    for (m, p, b) in [
        (
            "PATCH",
            format!("/api/sessions/{sid}/queued/{}", ids[2]),
            Some(json!({"text": "晚了"})),
        ),
        (
            "POST",
            format!("/api/sessions/{sid}/queued/{}/send-now", ids[2]),
            None,
        ),
    ] {
        let (s, v) = e.call(m, &p, b).await;
        assert_eq!(s, 409, "{m} {p}: {v}");
        assert_eq!(v["error"], "这条消息已经发出，不能再改");
    }
    eventually("The session reports that it is no longer busy.", || async {
        e.session(&sid).await["busy"] == false
    })
    .await;
    assert_eq!(e.prompts().len(), 2);
    let k = e.kinds(&sid).await;
    for x in [
        "queued",
        "queued_edited",
        "queued_removed",
        "queued_sent_now",
        "turn_end",
    ] {
        assert!(k.contains(&x.to_string()), "{x} in {k:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn send_now_during_adapter_startup_delivers_both_prompts_in_order() {
    let gate_dir = tempfile::tempdir().expect("gate tmp");
    let gate = gate_dir.path().join("load.gate");
    let e = start_with_env(&[("FAKE_ACP_LOAD_GATE", gate.display().to_string())]).await;

    let sid = item(&e, "初始 @say ready").await;
    eventually("The initial turn completes.", || async {
        e.session(&sid).await["busy"] == false
    })
    .await;
    assert_eq!(e.prompts().len(), 1);

    // Stop the idle adapter process so the next turn must re-open it via `session/load`, which
    // deterministically stalls on `gate` while the Node is in `Phase::Starting`.
    let pid = e.first_spawn_pid().expect("first fake-acp pid");
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("kill -TERM fake-acp");
    assert!(killed.success(), "kill -TERM {pid}: {killed}");
    eventually("Hub records adapter.exited diagnostic.", || async {
        steve_store::testkit::hub::api::has_adapter_exited_diagnostic(&e.db, &sid).unwrap()
    })
    .await;

    // Start the turn that re-opens the adapter, wait until `session/load` reaches the stalled
    // handshake, then queue and `send-now` during that startup window.
    let _ = say(&e, &sid, "第一轮 @sleep 20000").await;
    eventually("Adapter #2 blocks in session/load startup.", || async {
        e.has_method("session/load")
    })
    .await;
    assert_eq!(e.session(&sid).await["busy"], true);
    assert_eq!(e.session(&sid).await["status"], "running");
    assert_eq!(e.prompts().len(), 1);

    assert_eq!(say(&e, &sid, "第二轮").await, "queued");
    let q = e.queued(&sid).await;
    assert_eq!(q.len(), 1);
    let qid = q[0]["id"].as_str().expect("queued id");
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/sessions/{sid}/queued/{qid}/send-now"),
            None,
        )
        .await;
    assert_eq!((s, v["result"].as_str()), (200, Some("interrupted")), "{v}");

    eventually(
        "Cancel command reaches Node while startup is gated.",
        || async {
            steve_store::testkit::hub::api::has_finished_cancel_command(&e.db, &sid).unwrap()
        },
    )
    .await;
    assert_eq!(
        e.prompts().len(),
        1,
        "startup was not aborted and Turn 1 has not started before opening finishes"
    );

    // Release `session/load` and verify both prompts arrive in order with cancel between them.
    std::fs::write(&gate, "go").expect("open load gate");
    let diag = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The adapter receives both prompts after startup interrupt: {:?}",
            e.prompts()
        )
    });
    eventually(diag, || async { e.prompts().len() == 3 }).await;
    eventually("The session finishes both turns.", || async {
        e.session(&sid).await["busy"] == false
    })
    .await;

    assert_eq!(e.prompts()[1], "第一轮 @sleep 20000");
    assert_eq!(e.prompts()[2], "第二轮");

    let log = e.events_log();
    let load_idx = log
        .iter()
        .position(|m| m["method"] == "session/load")
        .expect("session/load");
    let after_load = &log[load_idx + 1..];
    let p1 = after_load
        .iter()
        .position(|m| {
            m["method"] == "session/prompt"
                && m["params"]["prompt"][0]["text"] == "第一轮 @sleep 20000"
        })
        .expect("prompt 1 after session/load");
    let cancel = after_load
        .iter()
        .position(|m| m["method"] == "session/cancel")
        .expect("cancel after prompt 1");
    let p2 = after_load
        .iter()
        .position(|m| {
            m["method"] == "session/prompt" && m["params"]["prompt"][0]["text"] == "第二轮"
        })
        .expect("prompt 2 after cancel");
    assert!(
        p1 < cancel && cancel < p2,
        "expected prompt1 ({p1}) < cancel ({cancel}) < prompt2 ({p2}) in {after_load:?}"
    );
}
