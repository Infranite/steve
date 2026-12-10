//! The item page's quick actions over HTTP on the wired Hub (pause/resume, mark done and its undo, drop,
//! reopen), with the scripted ACP agent of steve-acp (`fake-acp.js`, run by node) as the claude-code
//! adapter. Temp STEVE_HOME, no real agent or host.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use steve_runtime::testkit::{eventually, eventually_sync};

use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;

#[path = "support/local_node.rs"]
mod local_node;

struct Env {
    /// one Hub at a time in this process: the fake agent's log path is a process env var (see [`start`])
    _one: tokio::sync::MutexGuard<'static, ()>,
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
        self.call_lang(method, path, body, None).await
    }

    async fn call_lang(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        lang: Option<&str>,
    ) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.base))
            .header("cookie", &self.cookie);
        if let Some(l) = lang {
            req = req.header("accept-language", l);
        }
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

    /// The ACP sessions that received a prompt so far, and how many prompts they had in all. Steve's
    /// own one-shot model calls go to the same fake agent in sessions of their own.
    fn prompts_in(
        &self,
        sessions: Option<&std::collections::BTreeSet<String>>,
    ) -> (std::collections::BTreeSet<String>, usize) {
        let mut seen = std::collections::BTreeSet::new();
        let mut n = 0;
        for m in std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|m| m["method"] == "session/prompt")
        {
            let sid = m["params"]["sessionId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if sessions.is_none_or(|s| s.contains(&sid)) {
                n += 1;
            }
            seen.insert(sid);
        }
        (seen, n)
    }

    /// Prompt texts the fake agent received, in order.
    fn prompts(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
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

    async fn session(&self, id: &str) -> Value {
        let (s, v) = self.call("GET", &format!("/api/sessions/{id}"), None).await;
        assert_eq!(s, 200, "{v}");
        v
    }
}

static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn start() -> Env {
    let one = ONE.lock().await;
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
    // the adapter inherits the process env: the log path goes there
    // SAFETY: the tests here take `ONE` first, so one Hub per process sets it, before any adapter starts
    unsafe { std::env::set_var("FAKE_ACP_LOG", &log) };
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
        ("STEVE_ADAPTER_CLAUDE", fake.display().to_string()),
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
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
        .with_nodes(w.nodes.clone())
        .with_workspaces(Some(w.workspaces.clone()))
        .with_modules(w.modules);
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
        _one: one,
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
            Some(json!({"goal": goal, "title": "快捷操作", "bot": bot, "project": null})),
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
    // Receiving the prompt proves the Node started the turn. The recorded fact survives a quick
    // completion, whereas sampling busy/running can miss the entire turn under contention.
    eventually(
        "the fake adapter receives the first item prompt",
        || async {
            let session = e.session(&sid).await;
            let Some(native) = session["harness_session_id"].as_str() else {
                return false;
            };
            let sessions = std::collections::BTreeSet::from([native.to_owned()]);
            e.prompts_in(Some(&sessions)).1 > 0
        },
    )
    .await;
    sid
}

async fn act(e: &Env, iid: &str, action: &str) -> (u16, Value) {
    e.call(
        "POST",
        &format!("/api/items/{iid}/actions"),
        Some(json!({ "action": action })),
    )
    .await
}

async fn finish(e: &Env, iid: &str) -> (u16, Value) {
    let before = lifecycle(e, iid).await;
    command(e, iid, json!({
        "command": "finish", "expected_cycle": before["cycle"], "expected_revision": before["revision"]
    })).await
}

async fn item_of(e: &Env, sid: &str) -> String {
    e.session(sid).await["item_id"]
        .as_str()
        .expect("item id")
        .to_string()
}

async fn lifecycle(e: &Env, iid: &str) -> Value {
    let (s, v) = e.call("GET", &format!("/api/items/{iid}"), None).await;
    assert_eq!(s, 200, "{v}");
    v["lifecycle"].clone()
}

async fn command(e: &Env, iid: &str, body: Value) -> (u16, Value) {
    e.call("POST", &format!("/api/items/{iid}/lifecycle"), Some(body))
        .await
}

#[tokio::test(flavor = "multi_thread")]
async fn creation_blocks_before_opening_a_session_and_completion_starts_it_once() {
    let e = start().await;
    let (_, state) = e.call("GET", "/api/shell", None).await;
    let bot = state["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["harness"] == "claude-code")
        .unwrap()["id"]
        .clone();
    let (status, dep) = e.call("POST", "/api/items", Some(json!({
        "goal":"prerequisite", "title":"prerequisite", "bot":bot, "project":null, "mode":"propose"
    }))).await;
    assert_eq!(status, 200, "{dep}");
    let dep = dep["id"].as_str().unwrap();
    let (status, item) = e.call("POST", "/api/items", Some(json!({
        "goal":"dependent @sleep 20000", "title":"dependent", "bot":bot, "project":null, "deps":[dep]
    }))).await;
    assert_eq!(status, 200, "{item}");
    assert_eq!(item["phase"], "ready", "{item}");
    let id = item["id"].as_str().unwrap();
    let (_, sessions) = e
        .call("GET", &format!("/api/views?kind=session&items={id}"), None)
        .await;
    assert!(
        !sessions["views"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["item_id"] == id)
    );
    let (_, detail) = e.call("GET", &format!("/api/items/{id}"), None).await;
    assert_eq!(detail["dependency_wait"]["open_dependencies"], json!([dep]));
    assert_eq!(detail["dependency_wait"]["waiting"], true);
    assert!(
        detail["decisions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["status"] != "open")
    );
    let (status, result) = finish(&e, dep).await;
    assert_eq!(status, 200, "{result}");
    eventually(
        "Finishing the dependency starts the dependent item session.",
        || async {
            let (_, ss) = e
                .call("GET", &format!("/api/views?kind=session&items={id}"), None)
                .await;
            ss["views"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["item_id"] == id && s["busy"] == true && s["status"] == "running")
        },
    )
    .await;
    let (_, ss) = e
        .call("GET", &format!("/api/views?kind=session&items={id}"), None)
        .await;
    assert_eq!(
        ss["views"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["item_id"] == id)
            .count(),
        1
    );
    // the fake adapter records a prompt after its session is already running: wait for it
    eventually(
        "The dependent prompt explicitly keeps unrelated items out of scope.",
        || async {
            e.prompts()
                .iter()
                .any(|p| p.contains("无需为核对进度读取其他事项或请求扩大读取范围"))
        },
    )
    .await;
    let (status, result) = act(&e, id, "drop").await;
    assert_eq!(status, 200, "{result}");
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_parent_archives_a_historical_failed_child_over_http() {
    let e = start().await;
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let parent = store
        .items()
        .create(
            "default",
            &steve_store::NewItem {
                tags: vec![
                    store
                        .tags()
                        .kinds("default")
                        .unwrap()
                        .into_iter()
                        .find(|tag| tag.name == "feat")
                        .unwrap()
                        .id,
                ],
                title: "parent".into(),
                goal: "fixture parent".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap()
        .unwrap();
    let child = store
        .items()
        .create(
            "default",
            &steve_store::NewItem {
                tags: vec![
                    store
                        .tags()
                        .kinds("default")
                        .unwrap()
                        .into_iter()
                        .find(|tag| tag.name == "feat")
                        .unwrap()
                        .id,
                ],
                title: "failed child".into(),
                goal: "fixture attempt".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: Some(steve_store::Parent {
                    item: Some(Some(parent.id.clone())),
                    ..Default::default()
                }),
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Derived {
                    parent: parent.id.clone(),
                },
            },
        )
        .unwrap()
        .unwrap();
    steve_store::testkit::hub::hub_fixtures::set_items_phase_closed(&store, &child.id).unwrap();
    let before_tidy = steve_store::testkit::hub::outbox_checks::outbox_receipts_count_by_consumer(
        &e.db,
        steve_core::outbox_work::WorkTidy::ID,
    )
    .unwrap();
    let (status, result) = finish(&e, &parent.id).await;
    assert_eq!(status, 200, "{result}");
    // Owner finish closes the parent in one transaction; child retirement runs as durable
    // outbox follow-up work under `work.tidy`, so wait for its receipt before reading the child.
    eventually_sync("work.tidy outbox receipt after finishing parent", || {
        steve_store::testkit::hub::outbox_checks::outbox_receipts_count_by_consumer(
            &e.db,
            steve_core::outbox_work::WorkTidy::ID,
        )
        .unwrap()
            > before_tidy
    })
    .await;
    let (status, read) = e
        .call("GET", &format!("/api/items/{}", child.id), None)
        .await;
    assert_eq!(status, 200, "{read}");
    assert_eq!(read["archived"], true, "{read}");
    assert_eq!(read["outcome"], "failed");
    assert!(read["timeline"].as_array().unwrap().iter().any(|line| {
        line["text"]
            .as_str()
            .is_some_and(|text| text.contains(&format!("随父事项 {} 结束", parent.id)))
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_finish_drop_and_new_cycles() {
    let e = start().await;
    let sid = item(&e, "慢慢做 @sleep 20000").await;
    // the prompt reached the adapter; "finish" must land while the Hub sees the turn running,
    // otherwise it would close an idle item and the test would pass without stopping anything
    eventually("the Hub sees the first turn running", || async {
        let s = e.session(&sid).await;
        s["busy"] == true && s["status"] == "running"
    })
    .await;
    let iid = item_of(&e, &sid).await;
    assert_eq!(lifecycle(&e, &iid).await["phase"], "active");

    // The response is already closed while stopping the running turn is durable follow-up work.
    let (s, v) = finish(&e, &iid).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["item"]["lifecycle"]["phase"], "closed");
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "Finishing the item cancels its running session; the running turn is cancelled: {} {}",
            e.session(&sid).await,
            lifecycle(&e, &iid).await
        )
    });
    eventually(diagnostic, || async {
        e.session(&sid).await["busy"] == false
    })
    .await;
    let l = lifecycle(&e, &iid).await;
    assert_eq!(
        (
            l["outcome"].as_str(),
            l["acceptance"].as_str(),
            l["cycle"].as_i64()
        ),
        (Some("completed"), Some("owner"), Some(1)),
        "{l}"
    );
    let (_, v) = e.call("GET", &format!("/api/items/{iid}"), None).await;
    assert_eq!(v["outcome"], "completed");
    assert_eq!(v["cycles"].as_array().map(Vec::len), Some(1), "{v}");
    let (_, state) = e
        .call("GET", &format!("/api/views?kind=item&ids={iid}"), None)
        .await;
    let row = state["views"]
        .as_array()
        .and_then(|xs| xs.iter().find(|x| x["id"] == iid.as_str()))
        .expect("item in state");
    assert_eq!(row["state"]["kind"], "closed", "{row}");

    assert_eq!(finish(&e, &iid).await.0, 409);
    assert_eq!(act(&e, &iid, "resume").await.0, 409);
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/sessions/{sid}/messages"),
            Some(json!({"text": "还有一件"})),
        )
        .await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(v["error"], "这个事项已经结束了，需要时先新建周期", "{v}");
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/items/{iid}/supplement"),
            Some(json!({"text": "补充"})),
        )
        .await;
    assert_eq!(s, 409, "{v}");

    // the command API: version checked, the answer carries the lifecycle to refresh from
    let (s, v) = command(
        &e,
        &iid,
        json!({"command": "new_cycle", "expected_cycle": 1, "expected_revision": 9}),
    )
    .await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(v["lifecycle"]["phase"], "closed", "{v}");
    let (s, v) = command(&e, &iid, json!({"command": "new_cycle"})).await;
    assert_eq!(s, 400, "versions are required: {v}");
    let rev = l["revision"].as_i64().unwrap();
    let (agent, n) = e.prompts_in(None);
    let (s, v) = command(
        &e,
        &iid,
        json!({"command": "new_cycle", "expected_cycle": 1, "expected_revision": rev}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let l = &v["item"]["lifecycle"];
    assert_eq!(
        (
            l["phase"].as_str(),
            l["cycle"].as_i64(),
            l["delivery_revision"].as_i64()
        ),
        (Some("ready"), Some(2), Some(0)),
        "{v}"
    );
    // without a goal it waits for you: nothing is sent to the agent
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.prompts_in(Some(&agent)).1, n);

    // Pause and resume transition the item phase.
    let (s, v) = act(&e, &iid, "pause").await;
    assert_eq!((s, v["phase"].as_str()), (200, Some("paused")), "{v}");
    let (s, _) = act(&e, &iid, "resume").await;
    assert_eq!(s, 200);
    // no timing here: a rejected or phase-keeping command leaves it ready at once; the whole lifecycle
    // is printed if not, to see what moved it
    let l = lifecycle(&e, &iid).await;
    assert_eq!(l["phase"], "active", "{l}");

    // fail needs a reason; drop is a cancel: nothing runs, it closes at once
    let (s, v) = command(
        &e,
        &iid,
        json!({"command": "fail", "expected_cycle": 2, "expected_revision": l["revision"]}),
    )
    .await;
    assert_eq!(s, 400, "{v}");
    let l = lifecycle(&e, &iid).await;
    assert_eq!(l["phase"], "active", "{l}");
    let (s, v) = act(&e, &iid, "drop").await;
    /* dropped at once, or (a turn still winding down under load) closing as a cancel */
    assert_eq!(s, 200, "{v}");
    assert!(
        v["outcome"] == "cancelled"
            || (v["phase"] == "closing" && v["closing"]["kind"] == "cancel"),
        "{v}"
    );
    // it closes once nothing of it runs (a turn still winding down under load is waited for)
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The finished item closes once its runtime turn has stopped; {}",
            lifecycle(&e, &iid).await
        )
    });
    eventually(diagnostic, || async {
        lifecycle(&e, &iid).await["phase"] == "closed"
    })
    .await;
    let l = lifecycle(&e, &iid).await;
    assert_eq!(
        (l["phase"].as_str(), l["outcome"].as_str()),
        (Some("closed"), Some("cancelled")),
        "{l}"
    );
    let (s, v) = finish(&e, &iid).await;
    assert_eq!(s, 409, "a dropped item can't be marked done: {v}");

    // reopen is a new cycle with a goal from the same rules; the earlier cycles stay as they closed
    let (s, v) = command(
        &e,
        &iid,
        json!({"command": "new_cycle", "expected_cycle": 2, "expected_revision": l["revision"], "goal": "再做一次"}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    eventually(
        "The adapter receives the request for another work cycle.",
        || async { e.prompts().iter().any(|p| p.contains("再做一次")) },
    )
    .await;
    let diagnostic = steve_runtime::testkit::on_timeout(|| async {
        format!(
            "The next work cycle returns the item to its active phase; {}",
            lifecycle(&e, &iid).await
        )
    });
    eventually(diagnostic, || async {
        lifecycle(&e, &iid).await["phase"] == "active"
    })
    .await;
    let (_, v) = e.call("GET", &format!("/api/items/{iid}"), None).await;
    let cycles: Vec<(i64, &str)> = v["cycles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["cycle"].as_i64().unwrap(), c["outcome"].as_str().unwrap()))
        .collect();
    assert_eq!(cycles, [(1, "completed"), (2, "cancelled")]);

    workspace_is_named_never_guessed(&e).await;
    an_item_keeps_exactly_one_category(&e).await;
    timeline_and_tag_errors_project_by_request_language(&e).await;
    optional_delivery_names_do_not_block_creation(&e).await;
}

async fn timeline_and_tag_errors_project_by_request_language(e: &Env) {
    let (_, state) = e.call("GET", "/api/shell", None).await;
    let tags = state["tags"].as_array().expect("tags");
    let kind = |n: &str| {
        tags.iter()
            .find(|t| t["cat"] == "kind" && t["name"] == n)
            .and_then(|t| t["id"].as_str())
            .unwrap()
            .to_string()
    };
    let (feat, bug) = (kind("feat"), kind("bug"));
    let (s, extra) = e
        .call_lang(
            "POST",
            "/api/tags",
            Some(json!({"name": "性能", "cat": "domain", "description": "perf"})),
            Some("en"),
        )
        .await;
    assert_eq!(s, 200, "{extra}");
    let extra = extra["id"].as_str().unwrap().to_string();
    let bot = state["bots"][0]["id"].as_str().unwrap().to_string();

    let (s, created) = e
        .call_lang(
            "POST",
            "/api/items",
            Some(json!({"goal": "Timeline localization test", "title": "Initial title", "bot": bot, "project": null, "mode": "propose"})),
            Some("en"),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    let id = created["id"].as_str().unwrap().to_string();
    let path = format!("/api/items/{id}");

    let (s, v) = e
        .call_lang(
            "PATCH",
            &path,
            Some(json!({"title": "Revised title", "due": "2026-12-31", "tags": [feat, extra]})),
            Some("en"),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = e
        .call_lang(
            "PATCH",
            &path,
            Some(json!({"due": null, "tags": [bug]})),
            Some("en"),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = e
        .call_lang("PATCH", &path, Some(json!({"tags": []})), Some("en"))
        .await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = e
        .call_lang(
            "PUT",
            &format!("{path}/design-gate"),
            Some(json!({"on": true})),
            Some("en"),
        )
        .await;
    assert_eq!(s, 200, "{v}");

    let timeline_texts = |v: &Value| -> Vec<String> {
        v["timeline"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["text"].as_str().map(str::to_string))
            .collect()
    };

    let (s, zh_item) = e.call_lang("GET", &path, None, Some("zh-CN")).await;
    assert_eq!(s, 200, "{zh_item}");
    let zh_texts = timeline_texts(&zh_item);
    for expected in [
        "标题改为「Revised title」",
        "截止时间设为 2026-12-31",
        "移除截止时间",
        "分类设为 feat",
        "分类改为 bug（原来是 feat）",
        "清除分类（原 bug）",
        "添加标签：性能",
        "移除标签：性能",
        "开启设计确认：交付后先由你确认设计，再决定是否实现",
    ] {
        assert!(
            zh_texts.iter().any(|t| t == expected),
            "missing zh timeline `{expected}` in {zh_texts:?}"
        );
    }

    let (s, en_item) = e.call_lang("GET", &path, None, Some("en")).await;
    assert_eq!(s, 200, "{en_item}");
    let en_texts = timeline_texts(&en_item);
    for expected in [
        "Renamed to “Revised title”",
        "Set due date to 2026-12-31",
        "Cleared due date",
        "Set category to feat",
        "Changed category to bug (was feat)",
        "Cleared category (was bug)",
        "Added tags: 性能",
        "Removed tags: 性能",
        "Turned on design confirmation: wait for your confirmation after delivery before implementing",
    ] {
        assert!(
            en_texts.iter().any(|t| t == expected),
            "missing en timeline `{expected}` in {en_texts:?}"
        );
    }

    let (s, zh_tag_err) = e
        .call_lang(
            "POST",
            "/api/tags",
            Some(json!({"name": "需求", "cat": "kind", "description": "x"})),
            Some("zh-CN"),
        )
        .await;
    assert_eq!(s, 409, "{zh_tag_err}");
    assert!(
        zh_tag_err["error"].as_str().unwrap().contains("“类型”只放"),
        "{zh_tag_err}"
    );
    let (s, en_tag_err) = e
        .call_lang(
            "POST",
            "/api/tags",
            Some(json!({"name": "需求", "cat": "kind", "description": "x"})),
            Some("en"),
        )
        .await;
    assert_eq!(s, 409, "{en_tag_err}");
    assert!(
        en_tag_err["error"]
            .as_str()
            .unwrap()
            .contains("“Type” holds only"),
        "{en_tag_err}"
    );
}

async fn optional_delivery_names_do_not_block_creation(e: &Env) {
    let (_, state) = e.call("GET", "/api/shell", None).await;
    let report = state["tags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "报告" && t["cat"] == "delivery")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let (status, body) = e.call("DELETE", &format!("/api/tags/{report}"), None).await;
    assert_eq!(status, 200, "{body}");
    let request = json!({
        "title":"调研报告", "goal":"分析结论", "bot":state["bots"][0]["id"],
        "project":null, "mode":"propose"
    });
    let (status, body) = e.call("POST", "/api/items", Some(request.clone())).await;
    assert_eq!(status, 200, "{body}");
    let (_, state) = e.call("GET", "/api/shell", None).await;
    assert!(
        !state["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "报告"),
        "task creation must not resurrect the deleted tag"
    );
    let (status, ordinary) = e
        .call(
            "POST",
            "/api/tags",
            Some(json!({
                "name":"报告","cat":"domain","description":"user report"
            })),
        )
        .await;
    assert_eq!(status, 200, "{ordinary}");
    assert_eq!(ordinary["cat"], "domain");
    assert_ne!(ordinary["id"], report);
    let (status, body) = e.call("POST", "/api/items", Some(request)).await;
    assert_eq!(status, 200, "{body}");
    let (_, item) = e
        .call(
            "GET",
            &format!("/api/items/{}", body["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert!(!item["tags"].as_array().unwrap().contains(&ordinary["id"]));
    let (_, state) = e.call("GET", "/api/shell", None).await;
    let kept = state["tags"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == ordinary["id"])
        .unwrap();
    assert_eq!(kept["cat"], "domain");
    assert_eq!(kept["description"], "user report");
}

/// ST-34 over HTTP: an item made through the API has one category; no write leaves it with none or two;
/// the categories themselves cannot be deleted, merged or joined.
async fn an_item_keeps_exactly_one_category(e: &Env) {
    let (_, state) = e.call("GET", "/api/shell", None).await;
    let tags = state["tags"].as_array().expect("tags").clone();
    let kind = |n: &str| {
        tags.iter()
            .find(|t| t["cat"] == "kind" && t["name"] == n)
            .and_then(|t| t["id"].as_str())
            .unwrap_or_else(|| panic!("no category {n} in {tags:?}"))
            .to_string()
    };
    let (bug, feat) = (kind("bug"), kind("feat"));
    assert_eq!(tags.iter().filter(|t| t["cat"] == "kind").count(), 6);
    let (s, web) = e
        .call(
            "POST",
            "/api/tags",
            Some(json!({"name": "前端", "cat": "domain", "description": "界面"})),
        )
        .await;
    assert_eq!(s, 200, "{web}");
    let web = web["id"].as_str().unwrap().to_string();
    let bot = state["bots"][0]["id"].as_str().unwrap().to_string();
    let (s, i) = e
        .call("POST", "/api/items", Some(json!({"goal": "做一个新页面", "title": "新页面", "bot": bot, "project": null, "mode": "propose"})))
        .await;
    assert_eq!(s, 200, "{i}");
    let iid = i["id"].as_str().unwrap().to_string();
    let tags_of = |v: &Value| -> Vec<String> {
        v["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap().to_string())
            .collect()
    };
    let (_, v) = e.call("GET", &format!("/api/items/{iid}"), None).await;
    assert_eq!(
        tags_of(&v),
        Vec::<String>::new(),
        "item created without a category stays uncategorized: {v}"
    );

    let path = format!("/api/items/{iid}");
    let (s, v) = e
        .call("PATCH", &path, Some(json!({"tags": [bug, feat, web]})))
        .await;
    assert_eq!(s, 409, "two categories refused → {v}");
    assert!(v["error"].as_str().unwrap().contains("只能有一个"), "{v}");
    let (_, v) = e.call("GET", &path, None).await;
    assert_eq!(
        (tags_of(&v), v["title"].as_str()),
        (Vec::<String>::new(), Some("新页面")),
        "nothing written"
    );
    // clearing the category or keeping domain-only tags is allowed
    let (s, v) = e.call("PATCH", &path, Some(json!({"tags": [feat]}))).await;
    assert_eq!(s, 200, "{v}");
    // switching is one write, the category first
    let (s, v) = e
        .call("PATCH", &path, Some(json!({"tags": [web, bug]})))
        .await;
    assert_eq!(s, 200, "{v}");
    let (_, v) = e.call("GET", &path, None).await;
    assert_eq!(tags_of(&v), [bug.clone(), web.clone()]);
    let texts: Vec<&str> = v["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["text"].as_str())
        .collect();
    assert!(
        texts.contains(&"分类改为 bug（原来是 feat）") && texts.contains(&"添加标签：前端"),
        "{texts:?}"
    );
    // clearing the category removes it cleanly
    let (s, v) = e.call("PATCH", &path, Some(json!({"tags": [web]}))).await;
    assert_eq!(s, 200, "{v}");
    let (_, v) = e.call("GET", &path, None).await;
    assert_eq!(tags_of(&v), [web.clone()]);

    let (s, _) = e.call("DELETE", &format!("/api/tags/{bug}"), None).await;
    assert_eq!(s, 409);
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/tags/{web}/merge"),
            Some(json!({"into": bug})),
        )
        .await;
    assert_eq!(s, 409);
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/tags/{bug}"),
            Some(json!({"name": "fix"})),
        )
        .await;
    assert_eq!(s, 409);
    let (s, _) = e
        .call(
            "POST",
            "/api/tags",
            Some(json!({"name": "需求", "cat": "kind", "description": "x"})),
        )
        .await;
    assert_eq!(s, 409);
}

/// The page says which workspace a request is for (`x-steve-ws`). A workspace the user is not a member of
/// is refused, never swapped for another; a browser write without it (a page loaded before) is refused
/// with "refresh"; a script without the header keeps the cookie's workspace.
async fn workspace_is_named_never_guessed(e: &Env) {
    let send_get = |headers: Vec<(&'static str, String)>| {
        let http = e.http.clone();
        let (url, cookie) = (format!("{}/api/me", e.base), e.cookie.clone());
        async move {
            let mut r = http.get(url).header("cookie", cookie);
            for (k, v) in headers {
                r = r.header(k, v);
            }
            let res = r.send().await.expect("request");
            let s = res.status().as_u16();
            (s, res.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let send_post = |headers: Vec<(&'static str, String)>, name: &str| {
        let http = e.http.clone();
        let (url, cookie) = (format!("{}/api/tags", e.base), e.cookie.clone());
        let body = json!({"name": name, "cat": "topic", "description": "测试"});
        async move {
            let mut r = http.post(url).header("cookie", cookie).json(&body);
            for (k, v) in headers {
                r = r.header(k, v);
            }
            let res = r.send().await.expect("request");
            let s = res.status().as_u16();
            (s, res.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let tag_names = |ws: String| {
        let http = e.http.clone();
        let (url, cookie) = (format!("{}/api/tags", e.base), e.cookie.clone());
        async move {
            let res = http
                .get(url)
                .header("cookie", cookie)
                .header("x-steve-ws", ws)
                .send()
                .await
                .expect("request");
            let s = res.status().as_u16();
            let v = res.json::<Value>().await.unwrap_or(Value::Null);
            assert_eq!(s, 200, "{v}");
            v["tags"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["name"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        }
    };
    let (_, me) = e.call("GET", "/api/me", None).await;
    let ws = me["workspace"]["id"]
        .as_str()
        .or_else(|| me["ws"].as_str())
        .unwrap_or("default")
        .to_string();
    // named and a member: fine, read or write
    let (s, v) = send_get(vec![("x-steve-ws", ws.clone())]).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = send_post(
        vec![
            ("x-steve-ws", ws.clone()),
            ("sec-fetch-site", "same-origin".into()),
        ],
        "ws-named",
    )
    .await;
    assert_eq!((s, v["name"].as_str()), (200, Some("ws-named")), "{v}");
    // a workspace that is not theirs: refused, not another one
    let (s, v) = send_get(vec![("x-steve-ws", "ws_ffffffffffffffff".into())]).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (409, Some("这个页面所在的空间已经不可用了，请刷新页面")),
        "{v}"
    );
    // a browser page that doesn't say: may read, may not write, and never persists on 409
    let (s, _) = send_get(vec![("sec-fetch-site", "same-origin".into())]).await;
    assert_eq!(s, 200);
    let (s, v) = send_post(vec![("sec-fetch-site", "same-origin".into())], "ws-refused").await;
    assert_eq!(
        (s, v["error"].as_str()),
        (409, Some("页面需要刷新后才能继续操作")),
        "{v}"
    );
    let names = tag_names(ws.clone()).await;
    assert!(names.iter().any(|n| n == "ws-named"), "{names:?}");
    assert!(!names.iter().any(|n| n == "ws-refused"), "{names:?}");
    // what can't send a header (an EventSource, an <img>) names it as ?ws=, under the same rule
    let (s, _) = e.call("GET", &format!("/api/me?ws={ws}"), None).await;
    assert_eq!(s, 200);
    let (s, v) = e.call("GET", "/api/me?ws=ws_ffffffffffffffff", None).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (409, Some("这个页面所在的空间已经不可用了，请刷新页面")),
        "{v}"
    );
    // a script (no Fetch Metadata) keeps the cookie's workspace
    let (s, v) = send_post(vec![], "ws-script").await;
    assert_eq!((s, v["name"].as_str()), (200, Some("ws-script")), "{v}");
    // reusing the 409-refused tag name from a script succeeds (proving 409 did not write)
    let (s, v) = send_post(vec![], "ws-refused").await;
    assert_eq!((s, v["name"].as_str()), (200, Some("ws-refused")), "{v}");
    // duplicate names within the workspace still return 400
    let (s, v) = send_post(vec![], "ws-script").await;
    assert_eq!((s, v["error"].as_str()), (400, Some("已有同名标签")), "{v}");
    let names = tag_names(ws).await;
    for expected in ["ws-named", "ws-script", "ws-refused"] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing `{expected}` in {names:?}"
        );
    }
}

#[tokio::test]
async fn browser_write_without_workspace_never_persists_tag() {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    let _one = ONE.lock().await;
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path().to_path_buf();
    let mut vars: HashMap<String, String> = HashMap::new();
    for (k, v) in [
        ("HOME", h.display().to_string()),
        ("STEVE_HOME", h.join("steve").display().to_string()),
        ("STEVE_PORT", "18702".into()),
        ("STEVE_HOST", "127.0.0.1".into()),
        ("STEVE_PUBLIC_URL", "http://127.0.0.1:18702".into()),
        ("STEVE_DEV_LOGIN", "1".into()),
        ("STEVE_REPO", "/nonexistent".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_FORBID_REAL_HOSTS", "1".into()),
        ("STEVE_NO_RESUME", "1".into()),
        ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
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
    let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get.clone())).expect("wire");
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus).with_modules(w.modules);
    steve_hub::app::boot(&st).await.expect("boot");
    let app = steve_hub::app::app(st.clone(), w.auth, w.mcp, w.module_routes, w.root_routes);

    let peer = SocketAddr::from(([127, 0, 0, 1], 18702));
    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/auth/dev")
                .header("host", "127.0.0.1:18702")
                .extension(axum::extract::ConnectInfo(peer))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("steve_session="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string())
        .expect("session cookie");

    let send = |method: &'static str,
                path: &'static str,
                headers: Vec<(&'static str, String)>,
                body: Option<Value>| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            let mut req = Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:18702")
                .header("cookie", &cookie)
                .extension(axum::extract::ConnectInfo(peer));
            for (k, v) in headers {
                req = req.header(k, v);
            }
            let body = match body {
                Some(v) => {
                    req = req.header("content-type", "application/json");
                    Body::from(v.to_string())
                }
                None => Body::empty(),
            };
            let res = app.oneshot(req.body(body).unwrap()).await.unwrap();
            let status = res.status().as_u16();
            let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes)
                    .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into())),
            )
        }
    };

    let (s, me) = send("GET", "/api/me", vec![], None).await;
    assert_eq!(s, 200, "{me}");
    let ws = me["workspace"]["id"]
        .as_str()
        .or_else(|| me["ws"].as_str())
        .unwrap_or("default")
        .to_string();

    for i in 0..20 {
        let refused_name = format!("ws-refused-{i}");
        let (s, v) = send(
            "POST",
            "/api/tags",
            vec![("sec-fetch-site", "same-origin".into())],
            Some(json!({"name": &refused_name, "cat": "topic", "description": "测试"})),
        )
        .await;
        assert_eq!(
            (s, v["error"].as_str()),
            (409, Some("页面需要刷新后才能继续操作")),
            "iter {i}: {v}"
        );

        let (s, v) = send(
            "POST",
            "/api/tags",
            vec![],
            Some(json!({"name": &refused_name, "cat": "topic", "description": "测试"})),
        )
        .await;
        assert_eq!(
            (s, v["name"].as_str()),
            (200, Some(refused_name.as_str())),
            "iter {i}: {v}"
        );

        let named_name = format!("ws-named-{i}");
        let (s, v) = send(
            "POST",
            "/api/tags",
            vec![
                ("x-steve-ws", ws.clone()),
                ("sec-fetch-site", "same-origin".into()),
            ],
            Some(json!({"name": &named_name, "cat": "topic", "description": "测试"})),
        )
        .await;
        assert_eq!(
            (s, v["name"].as_str()),
            (200, Some(named_name.as_str())),
            "iter {i}: {v}"
        );
    }

    let (s, v) = send("GET", "/api/tags", vec![("x-steve-ws", ws)], None).await;
    assert_eq!(s, 200, "{v}");
    let names: Vec<String> = v["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_string))
        .collect();
    for i in 0..20 {
        for expected in [format!("ws-refused-{i}"), format!("ws-named-{i}")] {
            assert!(
                names.iter().any(|n| n == &expected),
                "missing `{expected}` in {names:?}"
            );
        }
    }

    drop(app);
    st.shutdown().await;
    drop(st);
    drop(home);
    drop(_one);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_switches_the_design_gate() {
    let e = start().await;
    let sid = item(&e, "改进页面布局").await;
    let iid = item_of(&e, &sid).await;
    let gate = |v: &Value| v["design_gate"].clone();
    let (_, i) = e.call("GET", &format!("/api/items/{iid}"), None).await;
    assert_eq!(gate(&i), json!(false), "{i}");
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/items/{iid}"),
            Some(json!({"design_gate": true})),
        )
        .await;
    assert_eq!(s, 200);
    let (_, i) = e.call("GET", &format!("/api/items/{iid}"), None).await;
    assert_eq!(
        gate(&i),
        json!(false),
        "the general patch does not switch it"
    );
    for body in [json!({}), json!({"on": "yes"})] {
        let (s, _) = e
            .call("PUT", &format!("/api/items/{iid}/design-gate"), Some(body))
            .await;
        assert_eq!(s, 400);
    }
    let (s, v) = e
        .call(
            "PUT",
            &format!("/api/items/{iid}/design-gate"),
            Some(json!({"on": true})),
        )
        .await;
    assert_eq!((s, gate(&v)), (200, json!(true)), "{v}");
    let (_, i) = e.call("GET", &format!("/api/items/{iid}"), None).await;
    assert!(
        i["timeline"]
            .as_array()
            .is_some_and(|t| t.iter().any(|x| x["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("开启设计确认")))),
        "{i}"
    );
    let store = steve_store::Store::open(&e.db, steve_store::FnPublisher(|_| {})).unwrap();
    let member = store
        .users()
        .create("design-gate-member", "Member", None, "member")
        .unwrap();
    let token = "design-gate-member-token";
    store
        .auth_sessions()
        .create(&member, token, 3_600_000)
        .unwrap();
    let r = e
        .http
        .put(format!("{}/api/items/{iid}/design-gate", e.base))
        .header("cookie", format!("steve_session={token}"))
        .json(&json!({"on": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 403);
    assert!(
        store.items().get(&iid).unwrap().unwrap().design_gate,
        "a member's request changed nothing"
    );
}

#[tokio::test]
async fn project_setup_requires_owner_and_a_current_preview_and_registers_after_creation() {
    let e = start().await;
    let parent = e._home.path().canonicalize().unwrap();
    let mut v = json!({
        "node": "hub", "mode": "empty", "name": "new project",
        "parent": parent, "directory": "fresh", "preview": "not-the-destination",
    });
    for route in ["/api/projects/setup/preview", "/api/projects/setup"] {
        let anon = e
            .http
            .post(format!("{}{route}", e.base))
            .json(&v)
            .send()
            .await
            .unwrap();
        assert_eq!(anon.status(), 401);
    }
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let member = store
        .users()
        .create("setup-member", "Member", None, "member")
        .unwrap();
    let member_token = "project-setup-member-token";
    store
        .auth_sessions()
        .create(&member, member_token, 3_600_000)
        .unwrap();
    for route in ["/api/projects/setup/preview", "/api/projects/setup"] {
        let refused = e
            .http
            .post(format!("{}{route}", e.base))
            .header("cookie", format!("steve_session={member_token}"))
            .json(&v)
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 403);
    }
    let (s, preview) = e
        .call("POST", "/api/projects/setup/preview", Some(v.clone()))
        .await;
    let target = parent.join("fresh");
    assert_eq!(s, 200, "{preview}");
    assert_eq!(preview["path"], json!(target));
    assert!(!target.exists());
    let (s, _) = e.call("POST", "/api/projects/setup", Some(v.clone())).await;
    assert_eq!(s, 409);
    assert!(!target.exists());
    v["preview"] = preview["path"].clone();
    v["node"] = json!("remote");
    let (s, _) = e.call("POST", "/api/projects/setup", Some(v.clone())).await;
    assert_eq!(s, 404, "unknown valid NodeId returns anti-enumeration 404");
    assert!(!target.exists());
    v["node"] = json!("bad/node");
    let (s, _) = e.call("POST", "/api/projects/setup", Some(v.clone())).await;
    assert_eq!(s, 400, "malformed NodeId returns 400");
    assert!(!target.exists());
    v["node"] = json!("hub");
    let (s, answer) = e.call("POST", "/api/projects/setup", Some(v.clone())).await;
    assert_eq!(s, 200, "{answer}");
    let answer: Value = serde_json::from_str(
        answer
            .as_str()
            .unwrap()
            .strip_prefix("data: ")
            .unwrap()
            .trim(),
    )
    .unwrap();
    assert_eq!(answer["project"]["kind"], "dir");
    assert_eq!(answer["project"]["path"], json!(target));
    assert_eq!(target.read_dir().unwrap().count(), 0);
    let (_, state) = e.call("GET", "/api/shell", None).await;
    assert!(
        state["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == &answer["project"])
    );
    let (s, _) = e.call("POST", "/api/projects/setup", Some(v)).await;
    assert_eq!(s, 409, "retry must not overwrite or register again");
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_actions_use_typed_item_state() {
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path().to_path_buf();
    let fake = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../steve-acp/tests/fake-acp.js");
    let mut vars: HashMap<String, String> = HashMap::new();
    for (k, v) in [
        ("HOME", h.display().to_string()),
        ("STEVE_HOME", h.join("steve").display().to_string()),
        ("STEVE_PORT", "18701".into()),
        ("STEVE_HOST", "127.0.0.1".into()),
        ("STEVE_PUBLIC_URL", "http://127.0.0.1:18701".into()),
        ("STEVE_DEV_LOGIN", "1".into()),
        ("STEVE_REPO", "/nonexistent".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_FORBID_REAL_HOSTS", "1".into()),
        ("STEVE_LOCAL_NODE_PORT", "0".into()),
        ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CLAUDE", fake.display().to_string()),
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
    let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get.clone())).expect("wire");
    let local_node = local_node::attach(&w, &cfg, &vars).await;
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
        .with_nodes(w.nodes.clone())
        .with_workspaces(Some(w.workspaces.clone()))
        .with_modules(w.modules);
    steve_hub::app::boot(&st).await.expect("boot");
    local_node::start_jobs(w.jobs, &st.jobs);
    let app = steve_hub::app::app(st.clone(), w.auth, w.mcp, w.module_routes, w.root_routes);

    let peer = SocketAddr::from(([127, 0, 0, 1], 18701));
    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/auth/dev")
                .header("host", "127.0.0.1:18701")
                .extension(axum::extract::ConnectInfo(peer))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("steve_session="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string())
        .expect("session cookie");

    let call = |method: &'static str, path: String, body: Option<Value>| {
        let app = app.clone();
        let cookie = cookie.clone();
        async move {
            let mut req = Request::builder()
                .method(method)
                .uri(&path)
                .header("host", "127.0.0.1:18701")
                .header("cookie", &cookie)
                .extension(axum::extract::ConnectInfo(peer));
            let body = match body {
                Some(v) => {
                    req = req.header("content-type", "application/json");
                    Body::from(v.to_string())
                }
                None => Body::empty(),
            };
            let res = app.oneshot(req.body(body).unwrap()).await.unwrap();
            let status = res.status().as_u16();
            let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
            (
                status,
                serde_json::from_slice(&bytes)
                    .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into())),
            )
        }
    };

    let (_, shell) = call("GET", "/api/shell".into(), None).await;
    let bot = shell["bots"][0]["id"].as_str().expect("bot").to_string();

    let mk = async |title: &str| {
        let (s, v) = call(
            "POST",
            "/api/items".into(),
            Some(json!({
                "goal": title, "title": title, "bot": bot,
                "project": null, "mode": "propose",
            })),
        )
        .await;
        assert_eq!(s, 200, "{v}");
        v["id"].as_str().unwrap().to_string()
    };

    let active_id = mk("bulk active").await;
    let ready_id = mk("bulk ready").await;
    let done_id = mk("bulk done").await;

    // Move active_id from Ready -> Paused -> Active without spawning a session.
    let (s, v) = call(
        "POST",
        "/api/items/bulk".into(),
        Some(json!({ "ids": [&active_id], "op": "pause" })),
    )
    .await;
    assert_eq!((s, v["n"].as_i64()), (200, Some(1)), "{v}");
    let (s, v) = call(
        "POST",
        "/api/items/bulk".into(),
        Some(json!({ "ids": [&active_id], "op": "resume" })),
    )
    .await;
    assert_eq!((s, v["n"].as_i64()), (200, Some(1)), "{v}");
    let (_, detail) = call("GET", format!("/api/items/{active_id}"), None).await;
    assert_eq!(detail["lifecycle"]["phase"], "active", "{detail}");

    // Finish done_id so it is Closed(Finished).
    let (_, done_detail) = call("GET", format!("/api/items/{done_id}"), None).await;
    let (s, v) = call(
        "POST",
        format!("/api/items/{done_id}/lifecycle"),
        Some(json!({
            "command": "finish",
            "expected_cycle": done_detail["lifecycle"]["cycle"],
            "expected_revision": done_detail["lifecycle"]["revision"],
        })),
    )
    .await;
    assert_eq!(s, 200, "{v}");

    // Bulk pause acts on Active + Ready, skips Closed/duplicate/missing IDs.
    let (s, v) = call(
        "POST",
        "/api/items/bulk".into(),
        Some(json!({
            "ids": [&active_id, &ready_id, &done_id, &active_id, "ST-99999"],
            "op": "pause",
        })),
    )
    .await;
    assert_eq!((s, v["n"].as_i64()), (200, Some(2)), "{v}");
    let (_, a) = call("GET", format!("/api/items/{active_id}"), None).await;
    let (_, r) = call("GET", format!("/api/items/{ready_id}"), None).await;
    let (_, d) = call("GET", format!("/api/items/{done_id}"), None).await;
    assert_eq!(a["lifecycle"]["phase"], "paused");
    assert_eq!(r["lifecycle"]["phase"], "paused");
    assert_eq!(d["lifecycle"]["phase"], "closed");

    let (s, v) = call(
        "POST",
        "/api/items/bulk".into(),
        Some(json!({ "ids": [&active_id, &ready_id, &done_id], "op": "pause" })),
    )
    .await;
    assert_eq!((s, v["n"].as_i64()), (200, Some(0)), "{v}");

    // Bulk resume acts only on Paused and skips Active/Closed.
    let (s, v) = call(
        "POST",
        "/api/items/bulk".into(),
        Some(json!({ "ids": [&active_id, &done_id], "op": "resume" })),
    )
    .await;
    assert_eq!((s, v["n"].as_i64()), (200, Some(1)), "{v}");
    let (_, a) = call("GET", format!("/api/items/{active_id}"), None).await;
    let (_, r) = call("GET", format!("/api/items/{ready_id}"), None).await;
    assert_eq!(a["lifecycle"]["phase"], "active");
    assert_eq!(r["lifecycle"]["phase"], "paused");

    let (s, v) = call(
        "POST",
        "/api/items/bulk".into(),
        Some(json!({ "ids": [&active_id, &done_id], "op": "resume" })),
    )
    .await;
    assert_eq!((s, v["n"].as_i64()), (200, Some(0)), "{v}");

    // Bulk drop cancels Active + Paused items while leaving Closed(Finished) untouched.
    let (s, v) = call(
        "POST",
        "/api/items/bulk".into(),
        Some(json!({ "ids": [&active_id, &ready_id, &done_id], "op": "drop" })),
    )
    .await;
    assert_eq!((s, v["n"].as_i64()), (200, Some(2)), "{v}");
    for id in [&active_id, &ready_id] {
        let (_, detail) = call("GET", format!("/api/items/{id}"), None).await;
        assert_eq!(
            (
                detail["lifecycle"]["phase"].as_str(),
                detail["lifecycle"]["outcome"].as_str(),
            ),
            (Some("closed"), Some("cancelled")),
            "{detail}"
        );
    }
    let (_, done_after) = call("GET", format!("/api/items/{done_id}"), None).await;
    assert_eq!(
        (
            done_after["lifecycle"]["phase"].as_str(),
            done_after["lifecycle"]["outcome"].as_str(),
        ),
        (Some("closed"), Some("completed")),
        "{done_after}"
    );

    let (s, v) = call(
        "POST",
        "/api/items/bulk".into(),
        Some(json!({ "ids": [&active_id, &ready_id, &done_id], "op": "drop" })),
    )
    .await;
    assert_eq!((s, v["n"].as_i64()), (200, Some(0)), "{v}");

    st.shutdown().await;
    if let Some(node) = local_node {
        node.shutdown().await;
    }
}
