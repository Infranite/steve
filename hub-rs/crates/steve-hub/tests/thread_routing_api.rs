//! Thread routing over HTTP on the wired Hub (thread-routing R3): a clear change becomes an item,
//! “改成在这里回答” takes it back, an answer's offer is taken once (then 409), and the new endpoints check
//! their input. The model is a stand-in harness adapter that only answers Steve's own calls.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;

const ADAPTER_MODELS: [&str; 2] = ["fixture-smart", "fixture-fast"];

#[path = "support/local_node.rs"]
mod local_node;

struct Env {
    _home: tempfile::TempDir,
    _local_node: Option<local_node::AttachedLocalNode>,
    db: std::path::PathBuf,
    base: String,
    http: reqwest::Client,
    cookie: String,
}

impl Env {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call_headers(method, path, &[], body).await
    }

    async fn call_ws(
        &self,
        method: &str,
        path: &str,
        ws: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        self.call_headers(method, path, &[("x-steve-ws", ws)], body)
            .await
    }

    async fn call_headers(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<Value>,
    ) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.base))
            .header("cookie", &self.cookie);
        for (k, v) in headers {
            req = req.header(*k, *v);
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

    async fn thread(&self) -> Vec<Value> {
        let (_, st) = self.call("GET", "/api/views/page?kind=message", None).await;
        st["views"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .cloned()
            .collect()
    }

    /// Wait (≤10 s) until the conversation has `n` messages.
    async fn settle(&self, n: usize) -> Vec<Value> {
        for _ in 0..200 {
            let t = self.thread().await;
            if t.len() >= n {
                return t;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("waited for {n}: {:#?}", self.thread().await);
    }
}

/// A harness adapter that routes by the message and answers with an offer.
fn fake_adapter(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("adapter.mjs");
    let stub = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/contract/acp-stub.mjs");
    let body = format!(
        r#"#!/usr/bin/env node
// the router's rules come as the session's system prompt, the message as the prompt
import {{ serve }} from "{stub}"
const item = {{kind: "item", confidence: 0.95, signals: ["change"], title: "改按钮", goal: "把 X 改成 Y", bot: "steve"}}
const answer = {{kind: "answer", confidence: 0.9}}
const reply = {{thought: "", answer: "评论是纯文本。", offers: [{{title: "修评论", goal: "让评论支持 markdown"}}]}}
serve((head, rest) => {{
  const all = head + "\n" + rest
  if (all.includes("You are the router")) {{
    const line = all.split("\n").findLast(l => l.startsWith("User message: "))
    const text = line ? JSON.parse(line.slice("User message: ".length)) : ""
    if (text.includes("已开 issues #417")) return JSON.stringify(item)
    if (text.includes("强制补充")) return JSON.stringify({{kind:"supplement",confidence:0.95,item:text.match(/ST-\d+/)?.[0]}})
    if (text.includes("A2A 暂存测试")) return JSON.stringify({{kind:"item",confidence:0.95,signals:["change"],title:"A2A 暂存测试",goal:"A2A 暂存测试",project:null,explicit_no_project:true}})
    if (text.includes("A2A 默认项目测试")) return JSON.stringify({{kind:"item",confidence:0.95,signals:["change"],title:"A2A 默认项目测试",goal:"A2A 默认项目测试",project:null,explicit_no_project:false}})
    if (text.includes("A2A 路由异常默认项目测试")) return "not valid json"
    if (text.includes("安排两件事")) return JSON.stringify({{kind:"item",confidence:0.95,signals:["change"],tasks:[{{"key":"t1","title":"接口限流","goal":"实现接口限流","bot":"steve"}},{{"key":"t2","title":"监控告警","goal":"基于限流补告警","bot":"steve","deps":["t1"]}}]}})
    if (text.includes("按模型补充到")) return JSON.stringify({{kind:"supplement",confidence:0.96,item:text.match(/ST-[0-9]+/)?.[0],itemWhy:"正文中提到编号"}})
    if (text.includes("假编号补充")) return JSON.stringify({{kind:"supplement",confidence:0.96,item:"ST-99999",itemWhy:"假引用"}})
    if (text.includes("弱前置引用")) return JSON.stringify({{kind:"item",confidence:0.95,signals:["change"],title:"跟随开发",goal:"跟随开发目标",bot:"steve",relations:[{{"item":text.match(/ST-[0-9]+/)?.[0],"kind":"blocks","why":"也许需要先做","uncertain":true}}]}})
    return JSON.stringify(all.includes('User message: "帮我把') ? item : answer)
  }}
  if (!all.includes("排队") && all.includes("慢慢说")) {{
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 20000)
  }}
  if (all.includes("拆解多张")) {{
    return JSON.stringify({{
      thought: "",
      answer: "可以拆成两步推进。",
      offers: [
        {{key: "step1", title: "第一步", goal: "完成第一步", node_tags: ["fast"]}},
        {{key: "step2", title: "第二步", goal: "完成第二步", deps: ["step1"], node: "local"}}
      ]
    }})
  }}
  return JSON.stringify(reply)
}}, {models})
"#,
        models = json!(ADAPTER_MODELS)
    );
    std::fs::write(&p, body).expect("write adapter");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    p
}

async fn start() -> Env {
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path().to_path_buf();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    assert_ne!(port, 8440);
    let adapter = fake_adapter(&h).display().to_string();
    let mut vars: HashMap<String, String> = HashMap::new();
    for (k, v) in [
        ("HOME", h.display().to_string()),
        ("STEVE_HOME", h.join("steve").display().to_string()),
        ("STEVE_PORT", port.to_string()),
        ("STEVE_HOST", "127.0.0.1".into()),
        ("STEVE_PUBLIC_URL", format!("http://127.0.0.1:{port}")),
        ("STEVE_DEV_LOGIN", "1".into()),
        ("STEVE_REPO", "/nonexistent".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_FORBID_REAL_HOSTS", "1".into()),
        // Route and execute only on the isolated local Node with the fixture adapter.
        ("STEVE_NO_RESUME", "0".into()),
        ("STEVE_LOCAL_NODE_PORT", "0".into()),
        ("STEVE_BACKUP", "off".into()),
        ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
        ("CODEX_EXECUTABLE", "/usr/bin/false".into()),
        ("STEVE_MODELS_FAST", ADAPTER_MODELS[1].into()),
        ("STEVE_MODELS_SMART", ADAPTER_MODELS[0].into()),
        ("STEVE_ADAPTER_CLAUDE", adapter.clone()),
        ("STEVE_ADAPTER_CODEX", adapter),
        ("STEVE_ADAPTER_PI", "/usr/bin/false".into()),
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
    w.domain
        .harnesses(true)
        .await
        .expect("probe model catalogue");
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
        db: cfg.db_path(),
        base,
        http,
        cookie,
    }
}

/// #427: reproduce both the textual-reference shortcut and a mistaken model supplement on an
/// isolated, fully wired Hub. No real model or installation state is used.
#[tokio::test]
async fn a_finished_item_never_swallows_a_main_conversation_request() {
    let e = start().await;
    let (s, old) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "title":"旧工作", "goal":"旧工作", "bot":"steve", "mode":"propose"
            })),
        )
        .await;
    assert_eq!(s, 200, "{old}");
    let old = old["id"].as_str().unwrap();
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/items/{old}/actions"),
            Some(json!({"action":"drop"})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = e.call("GET", &format!("/api/items/{old}"), None).await;
    assert_eq!(s, 200);
    assert_eq!(v["phase"], "closed", "{v}");

    let before = e.thread().await.len();
    let text = format!("#{old} 已开 issues #417–#420，请给每个 issue 分别建一个事项");
    let (s, v) = e
        .call("POST", "/api/thread", Some(json!({"text":text})))
        .await;
    assert_eq!(s, 200, "{v}");
    let thread = e.settle(before + 2).await;
    let reply = thread.last().unwrap();
    assert_eq!(thread[before]["text"], text);
    assert_ne!(reply["item_id"].as_str().expect("new work"), old);
    assert_eq!(reply["meta"]["steps"]["route"]["kind"], "item");
    assert!(reply["meta"].get("error").is_none(), "{reply}");

    let before = thread.len();
    let text = format!("{old} 强制补充：统计也需要调整");
    let (s, v) = e
        .call("POST", "/api/thread", Some(json!({"text":text})))
        .await;
    assert_eq!(s, 200, "{v}");
    let thread = e.settle(before + 2).await;
    let card = thread.last().unwrap();
    assert_eq!(
        card["meta"]["cancelled_routes"][0]["item_id"], old,
        "{card}"
    );
    assert_eq!(
        card["meta"]["cancelled_routes"][0]["state"], "open",
        "{card}"
    );
    assert_eq!(
        card["meta"]["steps"]["route"]["delivery"],
        "cancelled_prompt"
    );
    assert!(card["meta"].get("error").is_none(), "{card}");
    let (_, v) = e.call("GET", &format!("/api/items/{old}"), None).await;
    assert_eq!(v["phase"], "closed");
}

#[tokio::test]
async fn thread_routing_api() {
    let e = start().await;
    /* a clear change becomes an item */
    let (s, _) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "帮我把 X 改成 Y"})),
        )
        .await;
    assert_eq!(s, 200);
    let t = e.settle(2).await;
    let reply = t[1].clone();
    let item = reply["item_id"].as_str().expect("an item").to_string();
    assert_eq!(reply["meta"]["steps"]["route"]["kind"], "item");

    /* input checks */
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/thread/{}/reroute", reply["id"].as_str().unwrap()),
            Some(json!({"to": "nowhere"})),
        )
        .await;
    assert_eq!((s, v["error"].as_str()), (400, Some("参数不对：to")));
    let (s, v) = e
        .call(
            "POST",
            "/api/thread/msg_nope/reroute",
            Some(json!({"to": "item"})),
        )
        .await;
    assert_eq!((s, v["error"].as_str()), (404, Some("没有这条消息")));
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/thread/{}/offer", reply["id"].as_str().unwrap()),
            Some(json!({})),
        )
        .await;
    assert_eq!(s, 400);

    // The close may need to wait for the local Node to release its running turn.
    let (s, v) = e
        .call(
            "POST",
            &format!("/api/thread/{}/reroute", reply["id"].as_str().unwrap()),
            Some(json!({"to": "inline"})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    steve_runtime::testkit::eventually("Rerouting closes the item after Node release.", || async {
        let (_, item) = e.call("GET", &format!("/api/items/{item}"), None).await;
        item["phase"] == "closed" && item["outcome"] == "cancelled"
    })
    .await;
    let t = e.settle(3).await;
    assert_eq!(t[2]["meta"]["reply_to"], reply["id"]);
    let (s, v) = e.call("GET", &format!("/api/items/{item}"), None).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["phase"], "closed", "{v}");
    assert_eq!(v["outcome"], "cancelled", "{v}");

    /* a question is answered with an offer; taking it twice: the second is 409 with the same item
    (a request in it, so the router sees it: a plain question would be researched without it) */
    e.call(
        "POST",
        "/api/thread",
        Some(json!({"text": "评论支持 markdown 吗，你看看"})),
    )
    .await;
    let t = e.settle(5).await;
    let ans = t[4].clone();
    assert_eq!(ans["meta"]["offers"][0]["state"], "open", "{ans}");
    let path = format!("/api/thread/{}/offer", ans["id"].as_str().unwrap());
    let (s, v) = e.call("POST", &path, Some(json!({"take": true}))).await;
    assert_eq!(s, 200, "{v}");
    let made = v["item"]["id"].as_str().unwrap().to_string();
    assert_eq!(v["item"]["title"], "修评论");
    let (s, v) = e.call("POST", &path, Some(json!({"take": true}))).await;
    assert_eq!((s, v["error"].as_str()), (409, Some("已经处理过了")));
    assert_eq!(v["item"]["id"], json!(made));

    /* runs and follow */
    let (s, v) = e.call("POST", "/api/thread/runs/tr_nope/stop", None).await;
    assert_eq!((s, v["ok"].as_bool()), (200, Some(false)));
    let (s, v) = e.call("DELETE", "/api/thread/runs/tr_nope", None).await;
    assert_eq!((s, v["ok"].as_bool()), (200, Some(false)));
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/items/{made}/thread"),
            Some(json!({"follow": false})),
        )
        .await;
    assert_eq!(s, 200);
    let (s, _) = e
        .call(
            "PATCH",
            "/api/items/ST-999/thread",
            Some(json!({"follow": false})),
        )
        .await;
    assert_eq!(s, 404);
}

// #524: this goes through the owner's actual suggestion button endpoint, not create_item directly.
async fn take_offer_with_team_worker(enabled: bool) {
    let e = start().await;
    let (s, b) = e
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name":"Team worker", "harness":"claude-code", "perm_mode":"plan"
            })),
        )
        .await;
    assert_eq!(s, 200, "{b}");
    let bot = b["id"].as_str().unwrap();
    let (s, team) = e
        .call(
            "POST",
            "/api/bot-teams",
            Some(json!({
                "name":"Team", "members":[{"bot":bot,"nodes":null}]
            })),
        )
        .await;
    assert_eq!(s, 200, "{team}");
    let (s, v) = e
        .call(
            "PUT",
            "/api/bot-teams/default",
            Some(json!({"team":team["id"]})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let bot_path = format!("/api/bots/{bot}");
    if !enabled {
        let (s, v) = e
            .call("PATCH", &bot_path, Some(json!({"enabled":false})))
            .await;
        assert_eq!(s, 200, "{v}");
    }
    let (s, v) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text":"评论支持 markdown 吗，你看看"})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let messages = e.settle(2).await;
    let offer = &messages[1];
    assert_eq!(
        offer["meta"]["offers"][0]["bot"],
        json!(enabled.then_some(bot)),
        "{offer}"
    );
    let path = format!("/api/thread/{}/offer", offer["id"].as_str().unwrap());
    let (s, v) = e.call("POST", &path, Some(json!({"take":true}))).await;
    assert_eq!(s, 200, "{v}");
    let item = v["item"]["id"].as_str().expect("saved item");
    let (s, detail) = e.call("GET", &format!("/api/items/{item}"), None).await;
    assert_eq!(s, 200, "{detail}");
    assert_eq!(detail["dispatch"]["team"]["id"], team["id"]);
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let assigned = || store.items().get(item).unwrap().unwrap().bot_id;
    assert_eq!(assigned().as_deref(), enabled.then_some(bot));
    assert_eq!(
        store
            .read(|r| steve_store::thread::dispatch_by_item(r, item))
            .unwrap()
            .unwrap()
            .origin_message_id,
        messages[0]["id"].as_str().unwrap()
    );

    if enabled {
        assert!(detail["dispatch"]["blocked"].is_null());
        let fact = store
            .read(|r| steve_store::bot_dispatch::initial(r, item))
            .unwrap()
            .unwrap();
        assert_eq!(fact.explanation.bot.as_str(), bot);
    } else {
        assert_eq!(detail["dispatch"]["blocked"]["reason"], "bot", "{detail}");
        assert!(store.sessions().of_item(item).unwrap().is_empty());
        // Steve opened one workspace-scoped AskOwner no_executor decision card covering this item.
        let (s, snap) = e.call("GET", "/api/snapshot?kinds=decision", None).await;
        assert_eq!(s, 200, "{snap}");
        let no_exec: Vec<&Value> = snap["views"]["decision"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["subject_type"] == "no_executor" && d["status"] == "open")
            .collect();
        assert_eq!(no_exec.len(), 1, "{snap}");
        assert_eq!(no_exec[0]["question"]["template"]["code"], "no_executor");
        assert_eq!(no_exec[0]["question"]["template"]["items"][0]["id"], item);

        // Hub rejects adding main bot ("steve") into Team members with a typed reason.
        let (s, bad_team) = e
            .call(
                "POST",
                "/api/bot-teams",
                Some(json!({
                    "name":"Bad Team", "members":[{"bot":"steve","nodes":null}]
                })),
            )
            .await;
        assert_eq!(s, 400, "{bad_team}");
        assert_eq!(
            bad_team["reason"], "config.team_member_main_bot",
            "{bad_team}"
        );
        let (s, bad_update) = e
            .call(
                "PUT",
                &format!("/api/bot-teams/{}", team["id"].as_str().unwrap()),
                Some(json!({
                    "name":"Team", "members":[{"bot":bot,"nodes":null},{"bot":"steve","nodes":null}]
                })),
            )
            .await;
        assert_eq!(s, 400, "{bad_update}");
        assert_eq!(
            bad_update["reason"], "config.team_member_main_bot",
            "{bad_update}"
        );

        let (s, again) = e.call("POST", &path, Some(json!({"take":true}))).await;
        assert_eq!(s, 409, "{again}");
        assert_eq!(again["item"]["id"], item);

        // Explicit selection of Steve remains allowed even when a default Team is active,
        // while an ordinary Bot outside the Team is still refused with outside_team.
        let (s, explicit_steve) = e
            .call(
                "POST",
                "/api/items",
                Some(json!({
                    "title":"Explicit Steve", "goal":"Coordinate", "project":null, "bot":"steve"
                })),
            )
            .await;
        assert_eq!(s, 200, "{explicit_steve}");
        assert_eq!(explicit_steve["bot_id"], "steve");
        let (s, outsider_bot) = e
            .call(
                "POST",
                "/api/bots",
                Some(json!({
                    "name":"Outsider", "harness":"claude-code", "perm_mode":"plan"
                })),
            )
            .await;
        assert_eq!(s, 200, "{outsider_bot}");
        let (s, strict) = e
            .call(
                "POST",
                "/api/items",
                Some(json!({
                    "title":"Explicit Outsider", "goal":"Work", "project":null,
                    "bot": outsider_bot["id"].as_str().unwrap()
                })),
            )
            .await;
        assert_eq!(s, 409, "{strict}");
        assert_eq!(strict["placement"]["reason"], "outside_team", "{strict}");

        // Workspace setting noExecutor can be toggled by owner via PATCH /api/settings.
        let (s, v) = e
            .call(
                "PATCH",
                "/api/settings",
                Some(json!({"noExecutor":"steve"})),
            )
            .await;
        assert_eq!(s, 200, "{v}");
        let (s, v) = e
            .call("PATCH", "/api/settings", Some(json!({"noExecutor":"ask"})))
            .await;
        assert_eq!(s, 200, "{v}");

        let (s, v) = e
            .call("PATCH", &bot_path, Some(json!({"enabled":true})))
            .await;
        assert_eq!(s, 200, "{v}");
        let (s, v) = e
            .call(
                "POST",
                &format!("/api/items/{item}/reassign"),
                Some(json!({"bot":bot})),
            )
            .await;
        assert_eq!(s, 200, "{v}");
        assert_eq!(assigned().as_deref(), Some(bot));
    }
    let sessions = store.sessions().of_item(item).unwrap();
    assert_eq!(sessions[0].bot_id.as_deref(), Some(bot));
    assert_ne!(sessions[0].status, "ended", "{sessions:?}");
}

#[tokio::test]
async fn taking_an_offer_uses_the_eligible_team_bot_not_the_routed_main_bot() {
    take_offer_with_team_worker(true).await;
}

#[tokio::test]
async fn taking_an_offer_keeps_the_item_when_the_default_team_has_no_eligible_bot() {
    take_offer_with_team_worker(false).await;
}

#[tokio::test]
async fn taking_an_offer_allows_explicit_bot_override_and_validates_bot_input() {
    let e = start().await;
    let (s, bot_a) = e
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name":"Bot A", "harness":"claude-code", "perm_mode":"plan"
            })),
        )
        .await;
    assert_eq!(s, 200, "{bot_a}");
    let (s, bot_b) = e
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name":"Bot B", "harness":"claude-code", "perm_mode":"plan"
            })),
        )
        .await;
    assert_eq!(s, 200, "{bot_b}");
    let bot_b_id = bot_b["id"].as_str().unwrap().to_string();

    let (s, bot_off) = e
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name":"Bot Off", "harness":"claude-code", "perm_mode":"plan"
            })),
        )
        .await;
    assert_eq!(s, 200, "{bot_off}");
    let bot_off_id = bot_off["id"].as_str().unwrap().to_string();
    let (s, disabled) = e
        .call(
            "PATCH",
            &format!("/api/bots/{bot_off_id}"),
            Some(json!({"enabled": false})),
        )
        .await;
    assert_eq!(s, 200, "{disabled}");

    let (s, v) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text":"评论支持 markdown 吗，你看看"})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let messages = e.settle(2).await;
    let offer = &messages[1];
    assert_eq!(offer["meta"]["offers"][0]["state"], "open", "{offer}");
    let path = format!("/api/thread/{}/offer", offer["id"].as_str().unwrap());

    let too_long = "b".repeat(129);
    let (s, bad) = e
        .call("POST", &path, Some(json!({"take": true, "bot": too_long})))
        .await;
    assert_eq!(s, 400, "{bad}");

    // Blocked explicit override returns structured placement error and keeps the offer open.
    let (s, blocked) = e
        .call(
            "POST",
            &path,
            Some(json!({"take": true, "bot": bot_off_id})),
        )
        .await;
    assert_eq!(s, 409, "{blocked}");
    assert_eq!(blocked["placement"]["reason"], "bot", "{blocked}");

    let (s, taken) = e
        .call("POST", &path, Some(json!({"take": true, "bot": bot_b_id})))
        .await;
    assert_eq!(s, 200, "{taken}");
    let item_id = taken["item"]["id"].as_str().unwrap().to_string();
    assert_eq!(taken["item"]["bot_id"], json!(bot_b_id), "{taken}");

    let (s, item_detail) = e.call("GET", &format!("/api/items/{item_id}"), None).await;
    assert_eq!(s, 200, "{item_detail}");
    assert_eq!(item_detail["bot_id"], json!(bot_b_id), "{item_detail}");

    let (s, item_views) = e
        .call("GET", &format!("/api/views?kind=item&ids={item_id}"), None)
        .await;
    assert_eq!(s, 200, "{item_views}");
    let item_view = item_views["views"]
        .as_array()
        .and_then(|xs| xs.iter().find(|x| x["id"] == item_id.as_str()))
        .expect("item view");
    assert_eq!(item_view["bot_id"], json!(bot_b_id), "{item_view}");
    assert_eq!(
        item_view["placement"]["bot"],
        json!(bot_b_id),
        "{item_view}"
    );
    assert_eq!(item_view["placement"]["reason"], "explicit", "{item_view}");

    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let initial = store
        .read(|r| steve_store::bot_dispatch::initial(r, &item_id))
        .unwrap()
        .expect("recorded initial placement");
    assert_eq!(initial.explanation.bot.as_str(), bot_b_id);
    assert_eq!(
        initial.explanation.reason,
        steve_types::PlacementReason::Explicit
    );

    let offer_id = offer["id"].as_str().unwrap();
    let (s, msg_views) = e
        .call(
            "GET",
            &format!("/api/views?kind=message&ids={offer_id}"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{msg_views}");
    let offer_view = msg_views["views"]
        .as_array()
        .and_then(|xs| xs.iter().find(|x| x["id"] == offer_id))
        .expect("offer message view");
    assert_eq!(
        offer_view["meta"]["offers"][0]["state"], "taken",
        "{offer_view}"
    );
    assert_eq!(
        offer_view["meta"]["offers"][0]["bot"],
        json!(bot_b_id),
        "{offer_view}"
    );
    assert_eq!(
        offer_view["meta"]["offers"][0]["reason"], "explicit",
        "{offer_view}"
    );

    let (s, again) = e.call("POST", &path, Some(json!({"take": true}))).await;
    assert_eq!(s, 409, "{again}");
    assert_eq!(again["item"]["id"], json!(item_id));
}

/// While Steve answers, what is said waits (`meta.held`), can be changed or withdrawn, and goes after the
/// turn; stop ends the answer at once and says so (ST-33).
#[tokio::test]
async fn messages_wait_for_the_turn_and_stop_ends_it() {
    let e = start().await;
    let (s, _) = e
        .call("POST", "/api/thread", Some(json!({"text": "慢慢说"})))
        .await;
    assert_eq!(s, 200);
    let mut busy = false;
    for _ in 0..100 {
        let (_, st) = e.call("GET", "/api/summary", None).await;
        if st["thinking"] == true && st["live"]["started_at"].is_i64() {
            assert!(st["live"]["last_activity_at"].is_i64(), "{st}");
            assert!(
                st["live"]["run"].as_str().is_some_and(|s| !s.is_empty()),
                "{st}"
            );
            busy = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        busy,
        "the page knows Steve is on a turn and exposes its live snapshot"
    );
    for t in ["排队一", "排队二"] {
        let (s, _) = e
            .call("POST", "/api/thread", Some(json!({"text": t})))
            .await;
        assert_eq!(s, 200);
    }
    let t = e.settle(3).await;
    let held: Vec<&Value> = t.iter().filter(|m| m["meta"]["held"] == true).collect();
    assert_eq!(held.len(), 2, "{t:#?}");
    let (one, two) = (
        held[0]["id"].as_str().unwrap().to_string(),
        held[1]["id"].as_str().unwrap().to_string(),
    );
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/thread/queued/{one}"),
            Some(json!({"text": " "})),
        )
        .await;
    assert_eq!(s, 400);
    // changed to a text with a token in it: taken as written
    let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/thread/queued/{one}"),
            Some(json!({"text": format!("排队一 {token}")})),
        )
        .await;
    assert_eq!(s, 200);
    let (_, st) = e.call("GET", "/api/views/page?kind=message", None).await;
    let thread = st["views"].to_string();
    assert!(thread.contains(&format!("排队一 {token}")), "{thread}");
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/thread/queued/{one}"),
            Some(json!({"text": "排队一改过"})),
        )
        .await;
    assert_eq!(s, 200);
    let (s, v) = e
        .call("DELETE", &format!("/api/thread/queued/{two}"), None)
        .await;
    assert_eq!((s, v["text"].as_str()), (200, Some("排队二")));
    let (s, v) = e.call("POST", "/api/thread/stop", None).await;
    assert_eq!((s, v["ok"].as_bool()), (200, Some(true)));
    let t = e.settle(4).await;
    let texts: Vec<&str> = t.iter().map(|m| m["text"].as_str().unwrap()).collect();
    assert_eq!(
        texts[..3],
        ["慢慢说", "好，停下了。要我换个方式就直接说。", "排队一改过"],
        "{t:#?}"
    );
    assert_eq!(t[1]["meta"]["stopped"], true);
    assert!(t[2]["meta"]["held"].is_null());
    assert!(!texts.contains(&"排队二"));
    let (s, _) = e
        .call("DELETE", &format!("/api/thread/queued/{one}"), None)
        .await;
    assert_eq!(s, 409, "gone once it went");
    let (_, idle_st) = e.call("GET", "/api/summary", None).await;
    assert!(
        idle_st.get("live").is_none(),
        "live clears when settled: {idle_st}"
    );
}

/// A research run's token sees only the four read-only tools; a session token or none gets nothing.
#[tokio::test]
async fn research_runs_get_read_only_mcp() {
    let e = start().await;
    e.call(
        "POST",
        "/api/thread",
        Some(json!({"text": "帮我把 X 改成 Y"})),
    )
    .await;
    let t = e.settle(2).await;
    let item = t[1]["item_id"].as_str().unwrap().to_string();
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let seed_task = |space: &str, origin_id: &str, tok: &str| {
        store
            .write(|w| {
                let now = steve_store::now();
                let _ = steve_store::thread::enqueue_revision(
                    w,
                    &steve_store::NewRevisionTask {
                        ws: "default",
                        space,
                        origin_message_id: origin_id,
                        user_id: None,
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        refs_json: None,
                        files_json: None,
                        mentions_json: None,
                        reply_to_message_id: None,
                        forced_kind: Some("research"),
                        route_json: None,
                        offer_json: None,
                        prev_receipt_id: None,
                        read_task_intent_key: None,
                    },
                )?;
                let lease = steve_store::uid("lease");
                let claimed = steve_store::thread::claim_head(w, "default", space, &lease, now)?
                    .expect("claimed research task");
                steve_store::thread::set_task_token(
                    w,
                    &claimed.id,
                    &lease,
                    claimed.generation,
                    Some(&steve_store::sha(tok)),
                )?;
                Ok::<_, steve_store::StoreError>((claimed.id, lease, claimed.generation))
            })
            .unwrap()
    };
    let token = "research-token-1";
    let (run_id, run_lease, run_gen) = seed_task("steve", t[0]["id"].as_str().unwrap(), token);
    // a run answering a message in another active internal channel space gets no workspace sessions
    steve_store::testkit::hub::authority::seed_thread_channel(&store, "elsewhere", "msg_elsewhere")
        .unwrap();
    let _other = seed_task("chan:elsewhere", "msg_elsewhere", "research-token-2");
    let rpc = |body: Value, tok: &'static str| {
        let http = e.http.clone();
        let url = format!("{}/mcp", e.base);
        async move {
            let r = http
                .post(url)
                .header("authorization", format!("Bearer {tok}"))
                .header("accept", "application/json, text/event-stream")
                .json(&body)
                .send()
                .await
                .unwrap();
            let s = r.status().as_u16();
            (s, r.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    // Diagnostics use the real owner REST identity and the same read-only MCP run.
    let debug = format!("/api/items/{item}/debug");
    let (status, snapshot) = e.call("GET", &debug, None).await;
    assert_eq!(status, 200, "{snapshot}");
    assert_eq!(snapshot["item"]["id"], item);
    assert_eq!(snapshot["can_capture"], true);
    assert_eq!(
        snapshot["capture"]["active"], true,
        "new items capture by default"
    );
    assert_eq!(
        snapshot["capture"]["expires_at"].as_i64().unwrap()
            - snapshot["capture"]["started_at"].as_i64().unwrap(),
        30 * 60_000
    );
    assert!(snapshot["state"].is_object());
    let (status, enabled) = e
        .call("POST", &debug, Some(json!({"enabled":true,"minutes":30})))
        .await;
    assert_eq!(status, 200, "{enabled}");
    assert_eq!(enabled["capture"]["active"], true);
    assert!(
        enabled["state"].is_object(),
        "POST returns the complete explain view"
    );
    assert_eq!(
        e.call("POST", &debug, Some(json!({"enabled":true,"minutes":61})))
            .await
            .0,
        400
    );
    for n in 0..3 {
        let _ = store
            .diagnostics()
            .record(steve_store::diagnostics::Record {
                workspace_id: "default".into(),
                item_id: Some(item.clone()),
                kind: "test.event".into(),
                reason_code: format!("fixture_{n}"),
                severity: if n == 2 {
                    steve_store::diagnostics::Severity::Error
                } else {
                    steve_store::diagnostics::Severity::Info
                },
                ..Default::default()
            });
    }
    let mut persisted = false;
    for _ in 0..100 {
        let page = store
            .diagnostics()
            .events(
                "default",
                &item,
                steve_store::diagnostics::Filter {
                    kind: Some("test.event".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        if page["events"].as_array().unwrap().len() == 3 {
            persisted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        persisted,
        "the asynchronous recorder persisted the fixture events"
    );
    let (status, first) = e
        .call(
            "GET",
            &format!("{debug}/events?limit=1&kinds=test.event"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{first}");
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    let cursor = first["next_cursor"].as_str().unwrap();
    let (status, next) = e
        .call(
            "GET",
            &format!("{debug}/events?limit=1&kinds=test.event&cursor={cursor}"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{next}");
    assert_eq!(next["snapshot_cursor"], first["snapshot_cursor"]);
    assert_ne!(
        next["events"][0]["event_id"],
        first["events"][0]["event_id"]
    );
    assert_eq!(
        e.call(
            "GET",
            &format!("{debug}/events?cursor={cursor}&kinds=changed"),
            None
        )
        .await
        .0,
        400
    );
    let event_id = first["events"][0]["event_id"].as_str().unwrap();
    let (status, detail) = e
        .call("GET", &format!("{debug}/events?event_id={event_id}"), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(detail["events"].as_array().unwrap().len(), 1);
    assert_eq!(detail["events"][0]["event_id"], event_id);
    let (status, errors) = e
        .call(
            "GET",
            &format!("{debug}/events?kinds=test.event&severity=error"),
            None,
        )
        .await;
    assert_eq!(status, 200, "{errors}");
    assert_eq!(errors["events"].as_array().unwrap().len(), 1);
    assert_eq!(errors["events"][0]["reason_code"], "fixture_2");
    assert_eq!(
        e.call("GET", &format!("{debug}/events?severity=fatal"), None)
            .await
            .0,
        400
    );
    let (_, reply) = rpc(json!({"jsonrpc":"2.0","id":"debug","method":"tools/call","params":{"name":"steve_debug","arguments":{"action":"explain","item_id":item}}}), token).await;
    let full: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(full["access"], "full");
    assert_eq!(
        full["can_capture"], false,
        "the Agent never receives capture authority"
    );
    let (_, reply) = rpc(json!({"jsonrpc":"2.0","id":"events","method":"tools/call","params":{"name":"steve_debug","arguments":{"action":"events","item_id":item,"event_id":event_id}}}), token).await;
    let page: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(page["events"][0]["event_id"], event_id);
    for args in [
        json!({"action":"capture","item_id":item}),
        json!({"action":"events","item_id":item,"workspace_id":"elsewhere"}),
        json!({"action":"explain","item_id":item,"session_id":"forged"}),
    ] {
        let (_, denied) = rpc(json!({"jsonrpc":"2.0","id":"invalid_debug","method":"tools/call","params":{"name":"steve_debug","arguments":args}}), token).await;
        assert_eq!(denied["result"]["isError"], true, "{denied}");
    }
    steve_store::testkit::hub::hub_fixtures::seed_workspaces_and_items(&store).unwrap();
    for suffix in ["debug", "debug/events"] {
        assert_eq!(
            e.call("GET", &format!("/api/items/foreign-item/{suffix}"), None)
                .await
                .0,
            404
        );
    }
    assert_eq!(
        e.call(
            "POST",
            "/api/items/foreign-item/debug",
            Some(json!({"enabled":true}))
        )
        .await
        .0,
        404
    );
    for action in ["explain", "events"] {
        let (_, denied) = rpc(json!({"jsonrpc":"2.0","id":"foreign_debug","method":"tools/call","params":{"name":"steve_debug","arguments":{"action":action,"item_id":"foreign-item"}}}), token).await;
        assert_eq!(denied["result"]["isError"], true, "{denied}");
    }
    let (s, v) = rpc(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}), token).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["serverInfo"]["name"], "steve");
    let (_, v) = rpc(
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        token,
    )
    .await;
    let names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    let unique: std::collections::BTreeSet<_> = names.iter().copied().collect();
    assert_eq!(unique.len(), names.len(), "tools are not duplicated");
    assert_eq!(
        unique,
        std::collections::BTreeSet::from([
            "steve_knowledge_search",
            "steve_knowledge_read",
            "steve_items_search",
            "steve_item_read",
            "steve_sessions_list",
            "steve_bots_list",
            "steve_nodes_list",
            "steve_debug",
            "steve_node_read",
            "steve_node_exec",
            "steve_node_harness_maintain",
            "steve_node_maintenance_log",
        ])
    );
    for tool in v["result"]["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let expected_ro = !matches!(name, "steve_node_exec" | "steve_node_harness_maintain");
        assert_eq!(tool["annotations"]["readOnlyHint"], expected_ro, "{tool}");
        assert_eq!(tool["annotations"]["destructiveHint"], false, "{tool}");
    }
    let (_, other_list) = rpc(
        json!({"jsonrpc": "2.0", "id": "other_list", "method": "tools/list"}),
        "research-token-2",
    )
    .await;
    let other_unique: std::collections::BTreeSet<&str> = other_list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        other_unique,
        std::collections::BTreeSet::from([
            "steve_knowledge_search",
            "steve_knowledge_read",
            "steve_items_search",
            "steve_item_read",
            "steve_sessions_list",
            "steve_bots_list",
            "steve_nodes_list",
            "steve_debug",
            "steve_im_history",
            "steve_im_media",
            "steve_im_thread",
        ])
    );
    for tool in other_list["result"]["tools"].as_array().unwrap() {
        assert_eq!(tool["annotations"]["readOnlyHint"], true, "{tool}");
        assert_eq!(tool["annotations"]["destructiveHint"], false, "{tool}");
    }
    for denied_tool in ["steve_node_read", "steve_node_exec"] {
        let (_, denied) = rpc(
            json!({"jsonrpc": "2.0", "id": denied_tool, "method": "tools/call", "params": {"name": denied_tool, "arguments": {"node": "local"}}}),
            "research-token-2",
        )
        .await;
        assert_eq!(denied["result"]["isError"], true, "{denied}");
        assert_eq!(
            denied["result"]["content"][0]["text"],
            "This tool is not available in a read-only research run."
        );
    }
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "steve_deliver", "arguments": {"summary": "x", "outputs": [], "checks": []}}}), token).await;
    assert_eq!(v["result"]["isError"], true);
    assert_eq!(
        v["result"]["content"][0]["text"],
        "This tool is not available in a read-only research run."
    );
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "steve_items_search", "arguments": {"query": "改按钮"}}}), token).await;
    assert!(
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(&item),
        "{v}"
    );
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "steve_item_read", "arguments": {"id": item}}}), token).await;
    let initial = v["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        initial.contains("目标：把 X 改成 Y") && initial.contains("当前目标版本：1"),
        "{initial}"
    );
    assert!(!initial.contains("原始目标"));
    assert_eq!(
        store.items().add_goal(&item, "调整后的当前目标").unwrap(),
        2
    );
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": "goal_versions", "method": "tools/call", "params": {"name": "steve_item_read", "arguments": {"id": item}}}), token).await;
    let goals = v["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        goals.contains("目标：调整后的当前目标\n当前目标版本：2"),
        "{goals}"
    );
    assert!(goals.contains("原始目标（版本 1）：把 X 改成 Y"), "{goals}");
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "steve_item_read", "arguments": {"id": "ST-999"}}}), token).await;
    assert_eq!(v["result"]["isError"], true);
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "steve_sessions_list", "arguments": {}}}), token).await;
    let t = v["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(v["result"]["isError"].is_null(), "{v}");
    assert!(t.starts_with("共 ") && t.contains("正在运行"), "{t}");
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "steve_sessions_list", "arguments": {}}}), "research-token-2").await;
    assert_eq!(v["result"]["isError"], true, "{v}");
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": "bots_ok", "method": "tools/call", "params": {"name": "steve_bots_list", "arguments": {}}}), token).await;
    assert!(v["result"]["isError"].is_null(), "{v}");
    let bots_json: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(bots_json["bots"].is_array(), "{bots_json}");
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": "nodes_ok", "method": "tools/call", "params": {"name": "steve_nodes_list", "arguments": {}}}), token).await;
    assert!(v["result"]["isError"].is_null(), "{v}");
    let nodes_json: Value =
        serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(nodes_json["nodes"].is_array(), "{nodes_json}");
    for tool_name in ["steve_bots_list", "steve_nodes_list"] {
        let (_, denied) = rpc(json!({"jsonrpc": "2.0", "id": tool_name, "method": "tools/call", "params": {"name": tool_name, "arguments": {}}}), "research-token-2").await;
        assert_eq!(denied["result"]["isError"], true, "{denied}");
    }
    /* someone else listens: the item tools see only what this conversation produced */
    let text = |v: &Value| {
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "steve_items_search", "arguments": {"query": "改"}}}), "research-token-2").await;
    assert_eq!(
        text(&v),
        "No items match.",
        "an item of another conversation is not there"
    );
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "steve_item_read", "arguments": {"id": item}}}), "research-token-2").await;
    assert_eq!(v["result"]["isError"], true, "{v}");
    // the item came from a group chat; a run answering in that chat sees it, title, status and goal only
    steve_store::testkit::hub::authority::seed_thread_group(&store, &item).unwrap();
    let _grp = seed_task("chan:spc_t", "msg_grp_2", "research-token-3");
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": {"name": "steve_items_search", "arguments": {"query": "改"}}}), "research-token-3").await;
    assert!(
        text(&v).contains(&item) && !text(&v).contains("现在："),
        "{v}"
    );
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 13, "method": "tools/call", "params": {"name": "steve_item_read", "arguments": {"id": item}}}), "research-token-3").await;
    let t = text(&v);
    assert!(
        t.contains("目标：调整后的当前目标")
            && !t.contains("现在：")
            && !t.contains("时间线")
            && !t.contains("原始目标")
            && !t.contains("把 X 改成 Y"),
        "{t}"
    );
    let (_, reply) = rpc(json!({"jsonrpc":"2.0","id":"shared_debug","method":"tools/call","params":{"name":"steve_debug","arguments":{"action":"explain","item_id":item}}}), "research-token-3").await;
    let safe: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(safe["access"], "summary");
    assert!(safe.get("state").is_none() && safe.get("sessions").is_none());
    let (_, denied) = rpc(json!({"jsonrpc":"2.0","id":"shared_events","method":"tools/call","params":{"name":"steve_debug","arguments":{"action":"events","item_id":item}}}), "research-token-3").await;
    assert_eq!(denied["result"]["isError"], true);
    // An ordinary workspace member can read the item, but cannot enable capture.
    steve_store::testkit::hub::hub_fixtures::demote_workspace_owners(&store).unwrap();
    let (status, member) = e.call("GET", &debug, None).await;
    assert_eq!(status, 200);
    assert_eq!(member["can_capture"], false);
    assert_eq!(
        e.call("POST", &debug, Some(json!({"enabled":false})))
            .await
            .0,
        403
    );
    steve_store::testkit::hub::hub_fixtures::set_users_role_owner(&store).unwrap();
    let (status, stopped) = e.call("POST", &debug, Some(json!({"enabled":false}))).await;
    assert_eq!(status, 200);
    assert_eq!(stopped["capture"]["active"], false);
    let (_, v) = rpc(json!({"jsonrpc": "2.0", "id": 14, "method": "tools/call", "params": {"name": "steve_items_search", "arguments": {"query": "改"}}}), "research-token-2").await;
    assert_eq!(text(&v), "No items match.", "still not for a run elsewhere");
    // missing origin message fails closed to space-only (refuses workspace item search)
    let _missing = seed_task("chan:missing", "msg_missing", "research-token-missing");
    let (_, denied) = rpc(json!({"jsonrpc": "2.0", "id": 15, "method": "tools/call", "params": {"name": "steve_items_search", "arguments": {"query": "改"}}}), "research-token-missing").await;
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert_eq!(
        text(&denied),
        "This tool is not available in a read-only research run."
    );
    // origin message exists in `messages`, but `spaces` has no matching row -> fails closed (`conversations.rs` missing-space branch)
    steve_store::testkit::hub::authority::seed_orphan_channel_message(
        &store,
        "missing_space",
        "msg_orphan",
    )
    .unwrap();
    let _orphan = seed_task("chan:missing_space", "msg_orphan", "research-token-orphan");
    let (_, orphan_denied) = rpc(
        json!({"jsonrpc": "2.0", "id": 16, "method": "tools/call", "params": {"name": "steve_items_search", "arguments": {"query": "改"}}}),
        "research-token-orphan",
    )
    .await;
    assert_eq!(orphan_denied["result"]["isError"], true, "{orphan_denied}");
    assert_eq!(
        text(&orphan_denied),
        "This tool is not available in a read-only research run."
    );
    /* the run ended: the token is dead */
    store
        .write(|w| {
            steve_store::thread::set_task_token(w, &run_id, &run_lease, run_gen, None)?;
            let _ = steve_store::thread::request_stop_task(
                w,
                "default",
                &run_id,
                "test",
                "stopped",
                steve_store::now(),
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let (s, _) = rpc(
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"}),
        token,
    )
    .await;
    assert_eq!(s, 401);
}

/// A retried send (the same draft's `client_id`) is answered like the first and sends nothing new;
/// the same for a retried new-item form (#29).
#[tokio::test]
async fn retried_sends_go_once() {
    let e = start().await;
    let (s, _) = e
        .call("POST", "/api/thread", Some(json!({"text": "慢慢说"})))
        .await;
    assert_eq!(s, 200);
    for _ in 0..100 {
        let (_, st) = e.call("GET", "/api/summary", None).await;
        if st["thinking"] == true {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for text in ["排队一", "排队一", "排队二"] {
        let id = if text == "排队一" {
            "draft-1"
        } else {
            "draft-2"
        };
        let (s, v) = e
            .call(
                "POST",
                "/api/thread",
                Some(json!({"text": text, "client_id": id})),
            )
            .await;
        assert_eq!((s, v["ok"].as_bool()), (200, Some(true)));
    }
    let t = e.settle(3).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t2 = e.thread().await;
    let held: Vec<&str> = t2
        .iter()
        .filter(|m| m["meta"]["held"] == true)
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(held, ["排队一", "排队二"], "{t:#?}");
    let (s, _) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "x", "client_id": ""})),
        )
        .await;
    assert_eq!(s, 400, "an empty client_id is refused");

    let (_, state) = e.call("GET", "/api/shell", None).await;
    let bot = state["bots"][0]["id"].as_str().expect("bot").to_string();
    let form = json!({"goal": "做一个新页面", "title": "新页面", "bot": bot, "project": null,
        "mode": "propose", "client_id": "form-1"});
    let (s, a) = e.call("POST", "/api/items", Some(form.clone())).await;
    assert_eq!(s, 200, "{a}");
    let (s, b) = e.call("POST", "/api/items", Some(form)).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(a["id"], b["id"]);
    let (_, state) = e.call("GET", "/api/snapshot?kinds=item", None).await;
    let made = state["views"]["item"]
        .as_array()
        .expect("items")
        .iter()
        .filter(|i| i["title"] == "新页面" || i["t"] == "新页面")
        .count();
    assert_eq!(made, 1, "{:#?}", state["views"]);

    let (s, v) = e.call("POST", "/api/thread/stop", None).await;
    assert_eq!((s, v["ok"].as_bool()), (200, Some(true)));
}

/// The first meeting: the owner starts it, its tools exist for the run answering them in Steve's
/// own conversation while it is on, and what they write is what the pages show.
#[tokio::test]
async fn the_first_meeting_writes_through_its_own_tools() {
    let e = start().await;
    let (s, v) = e.call("POST", "/api/onboard/start", None).await;
    assert_eq!(s, 200, "{v}");
    let hello = v["message"].as_str().unwrap().to_string();
    let t = e.settle(1).await;
    assert_eq!(
        (t[0]["id"].as_str(), t[0]["author"].as_str()),
        (Some(hello.as_str()), Some("steve"))
    );
    assert_eq!(t[0]["meta"]["onboard"], true);
    let onboard = || async {
        let (_, st) = e.call("GET", "/api/shell", None).await;
        st["settings"]["onboard"].clone()
    };
    assert_eq!(onboard().await, "pending");
    assert_eq!(e.call("GET", "/api/shell", None).await.1["owner"], true);
    let (_, v) = e.call("POST", "/api/onboard/start", None).await;
    assert_eq!(v["message"], hello.as_str(), "one meeting, one welcome");
    assert_eq!(e.thread().await.len(), 1);

    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    steve_store::testkit::hub::authority::seed_thread_channel(&store, "elsewhere", "msg_elsewhere")
        .unwrap();
    for (space, message, token) in [
        ("steve", hello.as_str(), "meet-token-1"),
        ("chan:elsewhere", "msg_elsewhere", "meet-token-2"),
    ] {
        store
            .write(|w| {
                let now = steve_store::now();
                let _ = steve_store::thread::enqueue_revision(
                    w,
                    &steve_store::NewRevisionTask {
                        ws: "default",
                        space,
                        origin_message_id: message,
                        user_id: None,
                        project_id: None,
                        conv_json: None,
                        to_item: None,
                        to_reply_to: None,
                        refs_json: None,
                        files_json: None,
                        mentions_json: None,
                        reply_to_message_id: None,
                        forced_kind: Some("research"),
                        route_json: None,
                        offer_json: None,
                        prev_receipt_id: None,
                        read_task_intent_key: None,
                    },
                )?;
                let lease = steve_store::uid("lease");
                let claimed = steve_store::thread::claim_head(w, "default", space, &lease, now)?
                    .expect("claimed meeting task");
                steve_store::thread::set_task_token(
                    w,
                    &claimed.id,
                    &lease,
                    claimed.generation,
                    Some(&steve_store::sha(token)),
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
    }
    let rpc = |body: Value, tok: &'static str| {
        let http = e.http.clone();
        let url = format!("{}/mcp", e.base);
        async move {
            let r = http
                .post(url)
                .header("authorization", format!("Bearer {tok}"))
                .header("accept", "application/json, text/event-stream")
                .json(&body)
                .send()
                .await
                .unwrap();
            r.json::<Value>().await.unwrap_or(Value::Null)
        }
    };
    let names = |tok: &'static str| {
        let listing = rpc(
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            tok,
        );
        async move {
            let v = listing.await;
            v["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        }
    };
    /* (the tool's text, whether it is an error) */
    let tool = |tok: &'static str, name: &str, args: Value| {
        let call = rpc(
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": name, "arguments": args}}),
            tok,
        );
        async move {
            let v = call.await;
            (
                v["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                v["result"]["isError"] == true,
            )
        }
    };
    const ALL: [&str; 4] = [
        "steve_onboard_profile",
        "steve_onboard_models",
        "steve_onboard_bots",
        "steve_onboard_done",
    ];
    let mine = names("meet-token-1").await;
    assert!(ALL.iter().all(|t| mine.iter().any(|n| n == t)), "{mine:?}");
    assert!(mine.iter().any(|n| n == "steve_items_search"), "{mine:?}");
    /* a run that answers nothing in Steve's own conversation neither sees nor reaches them */
    let other = names("meet-token-2").await;
    assert!(
        !other.iter().any(|n| n.starts_with("steve_onboard")),
        "{other:?}"
    );
    let (said, failed) = tool(
        "meet-token-2",
        "steve_onboard_profile",
        json!({"name": "别人"}),
    )
    .await;
    assert!(failed && said.contains("first meeting is not on"), "{said}");

    /* the profile: the "me" contact and confirmed memories about it */
    let (said, failed) = tool(
        "meet-token-1",
        "steve_onboard_profile",
        json!({"name": "小李", "about": "后端工程师，用 Steve 管自己的开源项目", "facts": ["主要写 Rust"], "preferences": ["回答先给结论"]}),
    )
    .await;
    assert!(
        !failed && said.contains("小李") && said.contains("2 memories"),
        "{said}"
    );
    let (_, me) = e.call("GET", "/api/contacts/me", None).await;
    assert_eq!(me["name"], "小李", "{me}");
    assert_eq!(me["note"], "后端工程师，用 Steve 管自己的开源项目", "{me}");
    let (_, mems) = e.call("GET", "/api/parties/me/memories", None).await;
    let mems = mems.to_string();
    assert!(
        mems.contains("主要写 Rust") && mems.contains("回答先给结论"),
        "{mems}"
    );
    let (said, failed) = tool(
        "meet-token-1",
        "steve_onboard_profile",
        json!({"facts": ["主要写 Rust"]}),
    )
    .await;
    assert!(!failed && said.contains("1 already known"), "{said}");
    let (said, failed) = tool("meet-token-1", "steve_onboard_profile", json!({})).await;
    assert!(failed && said.contains("Nothing to save"), "{said}");

    /* the models: the list first, then a choice from it */
    // Wait for the model-job Node's report so the tool uses the adapter's catalogue.
    let (status, catalog) = e.call("GET", "/api/system/models?fresh=1", None).await;
    assert_eq!(status, 200, "{catalog}");
    let (said, failed) = tool("meet-token-1", "steve_onboard_models", json!({})).await;
    assert!(!failed, "{said}");
    let seen: Value = serde_json::from_str(&said).unwrap();
    let harness = seen["steve"]["harness"].as_str().unwrap().to_string();
    assert!(
        seen["purposes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["key"] == "route"),
        "{seen}"
    );
    let offered: Vec<String> = seen["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == harness.as_str())
        .unwrap()["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(offered, ADAPTER_MODELS, "{seen}");
    let fast = offered.last().unwrap().clone();
    let (said, failed) = tool(
        "meet-token-1",
        "steve_onboard_models",
        json!({"purposes": {"route": {"models": [fast]}, "title": {"harness": harness, "models": [fast]}}}),
    )
    .await;
    assert!(!failed, "{said}");
    let (_, view) = e.call("GET", "/api/settings/models", None).await;
    let route = view["purposes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["key"] == "route")
        .unwrap()
        .clone();
    assert_eq!(route["value"]["harness"], harness.as_str(), "{route}");
    assert_eq!(route["value"]["models"], json!([fast]), "{route}");
    let (said, failed) = tool(
        "meet-token-1",
        "steve_onboard_models",
        json!({"purposes": {"route": {"models": ["no-such-model"]}}}),
    )
    .await;
    assert!(failed && said.contains("is not a model of"), "{said}");
    let (said, failed) = tool(
        "meet-token-1",
        "steve_onboard_models",
        json!({"purposes": {"route": {"harness": "no-such-harness", "models": [fast]}}}),
    )
    .await;
    assert!(failed && said.contains("no harness"), "{said}");

    /* the Bots: created as the Bots page creates them, once */
    let bots = || async {
        let (_, st) = e.call("GET", "/api/shell", None).await;
        st["bots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let before = bots().await.len();
    /* without arguments: the Bots there are, to see before proposing more */
    let (said, failed) = tool("meet-token-1", "steve_onboard_bots", json!({})).await;
    let listed: Value = serde_json::from_str(&said).expect(&said);
    assert!(!failed && listed["bots"].as_array().unwrap().len() == before);
    assert!(listed["bots"][0]["name"].is_string() && listed["bots"][0]["role"].is_string());
    assert_eq!(bots().await.len(), before);
    let (said, failed) = tool(
        "meet-token-1",
        "steve_onboard_bots",
        json!({"bots": [{"name": "x".repeat(41)}]}),
    )
    .await;
    assert!(failed && said.contains("longer than 40"), "{said}");
    // Validate the entire batch before creating anything, including adapter-specific effort.
    for effort in [json!("turbo"), json!(42)] {
        let (said, failed) = tool(
            "meet-token-1", "steve_onboard_bots",
            json!({"bots": [{"name": "must not be created"}, {"name": "invalid effort", "reasoning_effort": effort}]}),
        ).await;
        assert!(failed, "{said}");
        assert_eq!(bots().await.len(), before);
    }
    let (said, failed) = tool(
        "meet-token-1",
        "steve_onboard_bots",
        json!({"bots": [
            {"name": "代码审查", "role": "审查每个改动", "rules": "先读 diff，再读测试。", "model": fast, "reasoning_effort": "high"},
            {"name": "写文档", "role": "写和改文档", "persona": "简洁", "reasoning_effort": null},
        ]}),
    )
    .await;
    assert!(
        !failed && said.contains("Created: 代码审查, 写文档."),
        "{said}"
    );
    let now = bots().await;
    assert_eq!(now.len(), before + 2, "{now:?}");
    let (said, failed) = tool("meet-token-1", "steve_onboard_bots", json!({})).await;
    assert!(!failed, "{said}");
    let listed: Value = serde_json::from_str(&said).unwrap();
    let review = listed["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "代码审查")
        .unwrap();
    assert_eq!(review["reasoning_effort"], "high");
    assert_eq!(review["model"], fast);
    let docs = listed["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "写文档")
        .unwrap();
    assert_eq!(docs["reasoning_effort"], "default");
    assert_eq!(
        store
            .bots()
            .list(Some("default"))
            .unwrap()
            .iter()
            .find(|b| b.name == "代码审查")
            .unwrap()
            .reasoning_effort,
        steve_types::ReasoningEffort::High
    );
    let (said, failed) = tool(
        "meet-token-1",
        "steve_onboard_bots",
        json!({"bots": [{"name": "代码审查"}]}),
    )
    .await;
    assert!(!failed && said.contains("Skipped"), "{said}");
    assert_eq!(bots().await.len(), before + 2);
    let audited: i64 =
        steve_store::testkit::hub::hub_fixtures::audit_count_selected(&store).unwrap();
    assert_eq!(audited, 2 + 1 + 2, "every write is in the audit log");

    /* over: the tools close */
    let (said, failed) = tool("meet-token-1", "steve_onboard_done", json!({})).await;
    assert!(!failed, "{said}");
    assert_eq!(onboard().await, "done");
    let after = names("meet-token-1").await;
    assert!(
        !after.iter().any(|n| n.starts_with("steve_onboard")),
        "{after:?}"
    );
    let (said, failed) = tool(
        "meet-token-1",
        "steve_onboard_profile",
        json!({"name": "再来"}),
    )
    .await;
    assert!(failed && said.contains("first meeting is not on"), "{said}");
    let (_, me) = e.call("GET", "/api/contacts/me", None).await;
    assert_eq!(me["name"], "小李");

    /* meeting again is a new welcome; skipping ends it; neither is a member's to do */
    let (_, v) = e.call("POST", "/api/onboard/start", None).await;
    assert_ne!(v["message"], hello.as_str());
    assert_eq!(onboard().await, "pending");
    assert_eq!(e.call("POST", "/api/onboard/skip", None).await.0, 200);
    assert_eq!(onboard().await, "done");

    /* the trail as the settings read it, newest first: the meeting's own entries say what it began,
     * saved and how it ended, each write has its entry, and the ids come with what they are called */
    let (s, page) = e.call("GET", "/api/audit?limit=200", None).await;
    assert_eq!((s, &page["more"]), (200, &json!(false)), "{page}");
    let entries = page["entries"].as_array().unwrap();
    assert!(
        entries
            .windows(2)
            .all(|w| w[0]["id"].as_i64() > w[1]["id"].as_i64()),
        "{page}"
    );
    let meeting: Vec<(&str, &Value)> = entries
        .iter()
        .rev()
        .map(|x| (x["action"].as_str().unwrap(), &x["detail"]))
        .filter(|(a, _)| a.starts_with("onboard."))
        .collect();
    let expect = [
        ("onboard.start", json!({})),
        (
            "onboard.profile",
            json!({"fields": ["name", "note"], "memories": 2, "known": 0}),
        ),
        ("onboard.models", json!({"purposes": ["route", "title"]})),
        (
            "onboard.bots",
            json!({"created": ["代码审查", "写文档"], "skipped": []}),
        ),
        ("onboard.end", json!({"how": "done"})),
        ("onboard.start", json!({})),
        ("onboard.end", json!({"how": "skip"})),
    ];
    assert_eq!(
        meeting,
        expect.iter().map(|(a, d)| (*a, d)).collect::<Vec<_>>()
    );
    let made: Vec<&Value> = entries
        .iter()
        .filter(|x| x["action"] == "bot.create")
        .collect();
    assert_eq!(made[0]["detail"]["name"], "写文档", "{page}");
    let names = &page["names"];
    assert_eq!(names[made[0]["target"].as_str().unwrap()], "写文档");
    let saved = entries.iter().find(|x| x["action"] == "mm.create").unwrap();
    let text = names[saved["target"].as_str().unwrap()].as_str().unwrap();
    assert!(["主要写 Rust", "回答先给结论"].contains(&text), "{page}");
    assert_eq!(names[saved["detail"]["about"].as_str().unwrap()], "小李");
    let (_, who) = e.call("GET", "/api/me", None).await;
    assert_eq!(names[saved["actor"].as_str().unwrap()], who["user"]["name"]);
    /* what another member keeps to themselves is not named for the owner: the entry stays, its
     * memory's text does not come with it */
    let theirs = saved["target"].as_str().unwrap().to_string();
    steve_store::testkit::hub::hub_fixtures::set_mems_visibility_private(&store, &theirs).unwrap();
    let (_, again) = e.call("GET", "/api/audit?limit=200", None).await;
    assert_eq!(again["entries"], page["entries"]);
    assert!(again["names"].get(&theirs).is_none(), "{again}");
    assert_eq!(
        again["names"][made[0]["target"].as_str().unwrap()],
        "写文档"
    );
    /* a page at a time: `before` is the oldest entry already shown */
    let (_, first) = e.call("GET", "/api/audit?limit=3", None).await;
    let shown = first["entries"].as_array().unwrap();
    assert_eq!((shown.len(), &first["more"]), (3, &json!(true)));
    let next = format!("/api/audit?limit=3&before={}", shown[2]["id"]);
    let (_, second) = e.call("GET", &next, None).await;
    assert_eq!(second["entries"][0]["id"], entries[3]["id"]);

    steve_store::testkit::hub::hub_fixtures::demote_workspace_owners(&store).unwrap();
    assert_eq!(e.call("POST", "/api/onboard/start", None).await.0, 403);
    assert_eq!(e.call("POST", "/api/onboard/skip", None).await.0, 403);
    assert_eq!(e.call("GET", "/api/audit", None).await.0, 403);
}

#[tokio::test]
async fn multi_offer_batch_dispatch_with_deps_and_node_overrides() {
    let e = start().await;
    let (s, nodes_before) = e.call("GET", "/api/dispatch-nodes", None).await;
    assert_eq!(s, 200, "{nodes_before}");
    assert!(
        nodes_before["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == "local" && n["online"] == true),
        "{nodes_before}"
    );

    let (s, tags_res) = e
        .call(
            "PUT",
            "/api/node-tags/local",
            Some(json!({"tags": ["fast", "macos"]})),
        )
        .await;
    assert_eq!(s, 200, "{tags_res}");

    let (s, nodes_after) = e.call("GET", "/api/dispatch-nodes", None).await;
    assert_eq!(s, 200, "{nodes_after}");
    let local_summary = nodes_after["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["id"] == "local")
        .expect("local node summary");
    assert_eq!(local_summary["tags"], json!(["fast", "macos"]));
    assert_eq!(nodes_after["tags"], json!(["fast", "macos"]));

    let (s, bot_a) = e
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name": "Bot A", "harness": "claude-code", "perm_mode": "plan"
            })),
        )
        .await;
    assert_eq!(s, 200, "{bot_a}");
    let bot_a_id = bot_a["id"].as_str().unwrap().to_string();
    let (s, bot_b) = e
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name": "Bot B", "harness": "claude-code", "perm_mode": "plan"
            })),
        )
        .await;
    assert_eq!(s, 200, "{bot_b}");
    let bot_b_id = bot_b["id"].as_str().unwrap().to_string();

    let (s, v) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "帮我拆解多张卡片推进"})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let messages = e.settle(2).await;
    let card = &messages[1];
    let offers = card["meta"]["offers"].as_array().expect("offers array");
    assert_eq!(offers.len(), 2, "{card}");
    assert_eq!(offers[0]["id"], "step1");
    assert_eq!(offers[0]["state"], "open");
    assert_eq!(offers[1]["id"], "step2");
    assert_eq!(offers[1]["deps"], json!(["step1"]));

    let offer_path = format!("/api/thread/{}/offer", card["id"].as_str().unwrap());

    // Blocked pre-validation must keep both offers open atomically, including when a later card fails.
    let (s, blocked) = e
        .call(
            "POST",
            &offer_path,
            Some(json!({
                "take": true,
                "items": [
                    {"offer_id": "step1", "bot": bot_a_id, "node_tags": ["fast"]},
                    {"offer_id": "step2", "bot": bot_b_id, "node_tags": ["nonexistent"]}
                ]
            })),
        )
        .await;
    assert_eq!(s, 409, "{blocked}");
    assert_eq!(blocked["placement"]["reason"], "tag", "{blocked}");
    assert_eq!(blocked["offer_id"], "step2", "{blocked}");
    assert!(
        blocked["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("第二步")),
        "409 error must identify the failing card: {blocked}"
    );
    let (snap_s, snap_after_blocked) = e.call("GET", "/api/snapshot?kinds=item", None).await;
    assert_eq!(snap_s, 200, "{snap_after_blocked}");
    assert_eq!(
        snap_after_blocked["views"]["item"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "pre-validation failure on card 2 must create 0 items: {snap_after_blocked}"
    );

    // Oversized `node_tags` (> 8) is rejected with 400 Invalid.
    let nine_tags: Vec<String> = (0..9).map(|i| format!("tag{i}")).collect();
    let (s, too_many) = e
        .call(
            "POST",
            &offer_path,
            Some(json!({
                "take": true,
                "offer_id": "step1",
                "bot": bot_a_id,
                "node_tags": nine_tags
            })),
        )
        .await;
    assert_eq!(s, 400, "{too_many}");

    // Batch dispatch with dependency, per-card overrides, and project unbind (`project: null`).
    let (s, taken) = e
        .call(
            "POST",
            &offer_path,
            Some(json!({
                "take": true,
                "items": [
                    {"offer_id": "step1", "bot": bot_a_id, "node_tags": ["fast"], "project": null},
                    {"offer_id": "step2", "bot": bot_b_id, "node": "local", "project": null}
                ]
            })),
        )
        .await;
    assert_eq!(s, 200, "{taken}");
    let created = taken["items"].as_array().expect("created items");
    assert_eq!(created.len(), 2, "{taken}");
    let item1 = created[0]["id"].as_str().unwrap().to_string();
    let item2 = created[1]["id"].as_str().unwrap().to_string();
    assert_eq!(created[0]["bot_id"], json!(bot_a_id));
    assert_eq!(created[1]["bot_id"], json!(bot_b_id));
    assert_eq!(created[0]["project_id"], Value::Null);
    assert_eq!(created[1]["project_id"], Value::Null);

    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let item1_tags = store
        .read(|r| steve_store::nodes::item_tags(r, &item1))
        .unwrap();
    assert_eq!(item1_tags, vec!["fast".to_string()]);
    let deps_of_item2 = store.deps().of(&item2).unwrap();
    assert_eq!(deps_of_item2, vec![item1]);

    // Separate batch message: test partial single dismiss (`take:false, items:[...]`) and pinning clearing inherited `node_tags`.
    let before_v2 = e.thread().await.len();
    assert_eq!(
        before_v2,
        messages.len() + 3,
        "batch take must post 1 summary message + 2 per-item card messages"
    );
    let (s, v2) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "再拆解多张卡片测试局部不用与固定节点清标签"})),
        )
        .await;
    assert_eq!(s, 200, "{v2}");
    let messages2 = e.settle(before_v2 + 2).await;
    let card2 = messages2
        .iter()
        .rfind(|m| m["meta"]["offers"].as_array().is_some())
        .expect("second offer card");
    assert_ne!(card2["id"], card["id"]);
    let offer_path2 = format!("/api/thread/{}/offer", card2["id"].as_str().unwrap());

    let (s, dis_step2) = e
        .call(
            "POST",
            &offer_path2,
            Some(json!({
                "take": false,
                "items": [{"offer_id": "step2"}]
            })),
        )
        .await;
    assert_eq!(s, 200, "{dis_step2}");
    let after_partial_dismiss = store
        .messages()
        .get(card2["id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(after_partial_dismiss.meta["offers"][0]["state"], "open");
    assert_eq!(
        after_partial_dismiss.meta["offers"][1]["state"],
        "dismissed"
    );

    // Taking step1 with an explicit node pin (`node: "local"`) clears inherited `node_tags: ["fast"]`.
    let (s, pinned_take) = e
        .call(
            "POST",
            &offer_path2,
            Some(json!({
                "take": true,
                "offer_id": "step1",
                "bot": bot_a_id,
                "node": "local",
                "project": null
            })),
        )
        .await;
    assert_eq!(s, 200, "{pinned_take}");
    let pinned_id = pinned_take["item"]["id"].as_str().unwrap().to_string();
    let pinned_tags = store
        .read(|r| steve_store::nodes::item_tags(r, &pinned_id))
        .unwrap();
    assert!(
        pinned_tags.is_empty(),
        "explicit node pin must clear inherited node_tags unless explicitly re-supplied: {pinned_tags:?}"
    );
}

#[tokio::test]
async fn item_node_tags_require_array_reject_legacy_tag_and_enforce_workspace_auth() {
    let e = start().await;
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();

    let (s, created) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "goal": "验证 node-tag 严格契约与工作空间鉴权",
                "project": null,
                "node_tags": ["gpu"]
            })),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    let item_id = created["id"].as_str().expect("item id").to_string();
    let tag_path = format!("/api/items/{item_id}/node-tag");

    // 1. Legacy `tag`, missing `tags`, `tags: null`, and non-string array entries must all return 400 and preserve ["gpu"].
    let (s, legacy_err) = e.call("PUT", &tag_path, Some(json!({"tag": "fast"}))).await;
    assert_eq!(s, 400, "{legacy_err}");
    assert!(
        legacy_err["error"]
            .as_str()
            .is_some_and(|m| m.contains("tags")),
        "error should direct callers to `tags`: {legacy_err}"
    );

    for bad_body in [
        json!({}),
        json!({"tags": null}),
        json!({"tags": ["fast", 123]}),
    ] {
        let (s, err) = e.call("PUT", &tag_path, Some(bad_body.clone())).await;
        assert_eq!(s, 400, "expected 400 for {bad_body}, got {err}");
    }
    let still_gpu = store
        .read(|r| steve_store::nodes::item_tags(r, &item_id))
        .unwrap();
    assert_eq!(still_gpu, vec!["gpu".to_string()]);

    // 2. Cross-workspace and nonexistent item requests must return 404 without mutating tags.
    let (s, ws2) = e
        .call("POST", "/api/workspaces", Some(json!({"name": "Other WS"})))
        .await;
    assert_eq!(s, 200, "{ws2}");
    let ws2_id = ws2["id"].as_str().expect("ws2 id");

    let (s, cross_err) = e
        .call_ws("PUT", &tag_path, ws2_id, Some(json!({"tags": ["fast"]})))
        .await;
    assert_eq!(s, 404, "{cross_err}");
    let (s, missing_err) = e
        .call(
            "PUT",
            "/api/items/ST-99999/node-tag",
            Some(json!({"tags": ["fast"]})),
        )
        .await;
    assert_eq!(s, 404, "{missing_err}");
    let still_gpu_after_404 = store
        .read(|r| steve_store::nodes::item_tags(r, &item_id))
        .unwrap();
    assert_eq!(still_gpu_after_404, vec!["gpu".to_string()]);

    // 3. Explicit empty `tags: []` clears required tags in the owning workspace.
    let (s, cleared_res) = e.call("PUT", &tag_path, Some(json!({"tags": []}))).await;
    assert_eq!(s, 200, "{cleared_res}");
    let cleared_tags = store
        .read(|r| steve_store::nodes::item_tags(r, &item_id))
        .unwrap();
    assert!(cleared_tags.is_empty());
}

#[tokio::test]
async fn project_needed_offer_requires_project_and_rename_clears_title_fallback() {
    let e = start().await;
    let alpha_dir = e._home.path().join("alpha");
    let beta_dir = e._home.path().join("beta");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::create_dir_all(&beta_dir).unwrap();

    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let alpha = store
        .projects()
        .create(
            "default",
            &steve_store::NewProject {
                name: "alpha".into(),
                description: "Alpha service".into(),
                device_id: "hub".into(),
                path: alpha_dir.to_string_lossy().into_owned(),
                kind: "dir".into(),
                worktree: false,
                default_bot: None,
                release: None,
                remote_url: None,
                default_branch: None,
                review_skill_id: None,
                pre_merge_checks: Vec::new(),
            },
        )
        .unwrap();
    let alpha_id = alpha.id;
    let _beta = store
        .projects()
        .create(
            "default",
            &steve_store::NewProject {
                name: "beta".into(),
                description: "Beta service".into(),
                device_id: "hub".into(),
                path: beta_dir.to_string_lossy().into_owned(),
                kind: "dir".into(),
                worktree: false,
                default_bot: None,
                release: None,
                remote_url: None,
                default_branch: None,
                review_skill_id: None,
                pre_merge_checks: Vec::new(),
            },
        )
        .unwrap();

    // 1. Ambiguous project work routed via thread must open a pre-creation project_needed OFFER card.
    let before = e.thread().await.len();
    let (s, res) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "帮我把 GitHub #999 的冲突修了"})),
        )
        .await;
    assert_eq!(s, 200, "{res}");
    let thread = e.settle(before + 2).await;
    let card = thread.last().unwrap();
    assert!(
        card["item_id"].is_null(),
        "no unplaced item before project selection: {card}"
    );
    assert_eq!(card["meta"]["offers"][0]["state"], "open");
    assert_eq!(card["meta"]["offers"][0]["project_needed"], true);
    let offer_msg_id = card["id"].as_str().unwrap();

    // Missing project returns 400; unknown project returns 409 placement refusal without creating an item.
    let (s, err) = e
        .call(
            "POST",
            &format!("/api/thread/{offer_msg_id}/offer"),
            Some(json!({"take": true})),
        )
        .await;
    assert_eq!(s, 400, "{err}");
    let (s, err2) = e
        .call(
            "POST",
            &format!("/api/thread/{offer_msg_id}/offer"),
            Some(json!({"take": true, "project": "nonexistent_proj"})),
        )
        .await;
    assert_eq!(s, 409, "{err2}");
    assert_eq!(err2["placement"]["reason"], "project", "{err2}");

    // Selecting alpha creates the item on alpha cleanly.
    let (s, taken) = e
        .call(
            "POST",
            &format!("/api/thread/{offer_msg_id}/offer"),
            Some(json!({"take": true, "project": alpha_id})),
        )
        .await;
    assert_eq!(s, 200, "{taken}");
    let created_id = taken["item"]["id"].as_str().unwrap().to_string();
    let (s, got) = e
        .call("GET", &format!("/api/items/{created_id}"), None)
        .await;
    assert_eq!(s, 200);
    assert_eq!(got["project_id"], alpha_id);

    // 2. Fallback-titled item is surfaced with title_fallback=true and clears on PATCH rename.
    let (s, fb) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({"goal": "先确认列表行信息密度再调整弹窗对齐，然后补全验收"})),
        )
        .await;
    assert_eq!(s, 200, "{fb}");
    let fb_id = fb["id"].as_str().unwrap().to_string();
    assert_eq!(fb["title_fallback"], json!(true), "{fb}");

    let (s, views) = e
        .call("GET", &format!("/api/views?kind=item&ids={fb_id}"), None)
        .await;
    assert_eq!(s, 200, "{views}");
    let view = views["views"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == fb_id)
        .expect("fallback item in views");
    assert_eq!(view["title_fallback"], json!(true), "{view}");

    // Blank rename is rejected; valid rename clears title_fallback to false.
    let (s, bad) = e
        .call(
            "PATCH",
            &format!("/api/items/{fb_id}"),
            Some(json!({"title": "   "})),
        )
        .await;
    assert_eq!(s, 400, "{bad}");

    let (s, renamed) = e
        .call(
            "PATCH",
            &format!("/api/items/{fb_id}"),
            Some(json!({"title": "调整列表信息密度与弹窗对齐"})),
        )
        .await;
    assert_eq!(s, 200, "{renamed}");
    let (s, got2) = e.call("GET", &format!("/api/items/{fb_id}"), None).await;
    assert_eq!(s, 200);
    assert_eq!(got2["title"], "调整列表信息密度与弹窗对齐");
    assert_eq!(got2["title_fallback"], json!(false), "{got2}");

    let (s, views2) = e
        .call("GET", &format!("/api/views?kind=item&ids={fb_id}"), None)
        .await;
    assert_eq!(s, 200, "{views2}");
    let view2 = views2["views"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == fb_id)
        .unwrap();
    assert!(
        view2.get("title_fallback").is_none() || view2["title_fallback"] == json!(false),
        "{view2}"
    );
}

#[tokio::test]
async fn a2a_message_send_respects_bot_default_project_and_explicit_no_project() {
    let e = start().await;
    let prj_dir = e._home.path().join("a2a_proj");
    std::fs::create_dir_all(&prj_dir).unwrap();
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let prj = store
        .projects()
        .create(
            "default",
            &steve_store::NewProject {
                name: "a2a-proj".into(),
                description: "A2A default project".into(),
                device_id: "hub".into(),
                path: prj_dir.to_string_lossy().into_owned(),
                kind: "dir".into(),
                worktree: false,
                default_bot: None,
                release: None,
                remote_url: None,
                default_branch: None,
                review_skill_id: None,
                pre_merge_checks: Vec::new(),
            },
        )
        .unwrap();
    let (sb, worker) = e
        .call(
            "POST",
            "/api/bots",
            Some(json!({
                "name": "A2A Worker",
                "harness": "claude-code",
                "perm_mode": "plan",
                "default_project": prj.id.clone()
            })),
        )
        .await;
    assert_eq!(sb, 200, "{worker}");
    let worker_id = worker["id"].as_str().expect("worker id");
    let owner = store.access().owner().unwrap().expect("owner");
    let (_, token) = store
        .access()
        .token_create(&owner.id, "A2A route client", None)
        .unwrap();
    let bearer = format!("Bearer {token}");

    let (s1, r1) = e
        .call_headers(
            "POST",
            "/a2a",
            &[("authorization", bearer.as_str())],
            Some(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "message/send",
                "params": {
                    "message": {
                        "role": "user",
                        "parts": [{"kind": "text", "text": "A2A 默认项目测试"}]
                    }
                }
            })),
        )
        .await;
    assert_eq!(s1, 200, "{r1}");
    let id1 = r1["result"]["id"].as_str().expect("id1");
    let item1 = store.items().get(id1).unwrap().unwrap();
    assert_eq!(item1.bot_id.as_deref(), Some(worker_id));
    assert_eq!(item1.project_id.as_deref(), Some(prj.id.as_str()));

    let (s2, r2) = e
        .call_headers(
            "POST",
            "/a2a",
            &[("authorization", bearer.as_str())],
            Some(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "message/send",
                "params": {
                    "message": {
                        "role": "user",
                        "parts": [{"kind": "text", "text": "A2A 暂存测试"}]
                    }
                }
            })),
        )
        .await;
    assert_eq!(s2, 200, "{r2}");
    let id2 = r2["result"]["id"].as_str().expect("id2");
    let item2 = store.items().get(id2).unwrap().unwrap();
    assert_eq!(item2.bot_id.as_deref(), Some(worker_id));
    assert_eq!(item2.project_id, None);

    let (s3, r3) = e
        .call_headers(
            "POST",
            "/a2a",
            &[("authorization", bearer.as_str())],
            Some(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "message/send",
                "params": {
                    "message": {
                        "role": "user",
                        "parts": [{"kind": "text", "text": "A2A 路由异常默认项目测试"}]
                    }
                }
            })),
        )
        .await;
    assert_eq!(s3, 200, "{r3}");
    let id3 = r3["result"]["id"].as_str().expect("id3");
    let item3 = store.items().get(id3).unwrap().unwrap();
    assert!(item3.title_fallback);
    assert_eq!(item3.bot_id.as_deref(), Some(worker_id));
    assert_eq!(item3.project_id.as_deref(), Some(prj.id.as_str()));
}

#[tokio::test]
async fn structured_refs_routing_and_validation_over_http() {
    let e = start().await;
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();

    let (s, item_a) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({"title": "路由目标 A", "goal": "结构化引用测试 A", "project": null, "bot": "steve"})),
        )
        .await;
    assert_eq!(s, 200, "{item_a}");
    let id_a = item_a["id"].as_str().unwrap().to_string();

    // 1. Over-limit refs (> MAX_THREAD_REFS) rejected with 400.
    let too_many: Vec<Value> = (0..=steve_types::MAX_THREAD_REFS)
        .map(|_| json!({"kind": "item", "id": id_a}))
        .collect();
    let (s, err_v) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "too many refs", "refs": too_many})),
        )
        .await;
    assert_eq!(s, 400, "{err_v}");

    // 2. Nonexistent ref rejected with 404.
    let (s, nf_v) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "missing ref", "refs": [{"kind": "item", "id": "ST-99999"}]})),
        )
        .await;
    assert_eq!(s, 404, "{nf_v}");

    // 3. Long structured supplement lands verbatim in timeline while card summary is bounded.
    let long_text = "x".repeat(220);
    let (s, say_res) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": long_text, "refs": [{"kind": "item", "id": id_a}]})),
        )
        .await;
    assert_eq!(s, 200, "{say_res}");
    let ms = e.settle(2).await;
    let reply_long = &ms[1];
    assert_eq!(reply_long["item_id"], id_a);
    assert_eq!(
        reply_long["meta"]["supplement_summaries"][0]["truncated"],
        true
    );
    assert!(
        reply_long["meta"]["supplement_summaries"][0]["summary"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            <= 160
    );
    let (s, det_a) = e.call("GET", &format!("/api/items/{id_a}"), None).await;
    assert_eq!(s, 200, "{det_a}");
    assert!(
        det_a["timeline"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["text"].as_str() == Some(long_text.as_str())),
        "full long supplement must be stored verbatim in item timeline"
    );

    // 4. Closed target reopens into cycle 2 with cycle_reopens card + self-From link.
    steve_store::core_fixture::item(
        &store,
        &id_a,
        steve_store::core_fixture::ItemState::Closed {
            outcome: "completed",
        },
    );
    let (s, _) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "关闭后补充开新轮", "refs": [{"kind": "item", "id": id_a}]})),
        )
        .await;
    assert_eq!(s, 200);
    let ms = e.settle(4).await;
    assert_eq!(ms[3]["meta"]["cycle_reopens"][0]["item_id"], id_a);
    assert_eq!(ms[3]["meta"]["cycle_reopens"][0]["new_cycle"], 2);
    assert_eq!(store.items().get(&id_a).unwrap().unwrap().cycle, 2);

    // 5. Typed Blocks ref creates blocked item without premature session launch; multi-task offers preserve sibling deps.
    let (s, _) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({
                "text": "帮我把新任务排在后面",
                "refs": [{"kind": "item", "id": id_a, "relation": "blocks", "why": "先A再新任务"}]
            })),
        )
        .await;
    assert_eq!(s, 200);
    let ms = e.settle(6).await;
    let blocked_item = ms[5]["item_id"].as_str().expect("created blocked item");
    assert_ne!(blocked_item, id_a);
    assert_eq!(store.deps().of(blocked_item).unwrap(), vec![id_a.clone()]);
    assert!(store.sessions().of_item(blocked_item).unwrap().is_empty());

    let (s, _) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "安排两件事：接口限流与监控告警"})),
        )
        .await;
    assert_eq!(s, 200);
    let ms = e.settle(8).await;
    let offers = ms[7]["meta"]["offers"]
        .as_array()
        .expect("multi-task offers");
    assert_eq!(offers.len(), 2);
    assert_eq!(offers[1]["deps"], json!(["t1"]));
}

#[tokio::test]
async fn cycle_isolation_session_link_and_route_action_over_http() {
    let e = start().await;
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();

    // 1. POST /api/thread/:id/route-action handles UndoReopen & Reopen / CreateNew over HTTP.
    let (s, item_done) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({"title": "周期撤销测试项", "goal": "第一轮已完成", "project": null, "bot": "steve"})),
        )
        .await;
    assert_eq!(s, 200, "{item_done}");
    let done_id = item_done["id"].as_str().unwrap().to_string();
    steve_store::core_fixture::item(
        &store,
        &done_id,
        steve_store::core_fixture::ItemState::Closed {
            outcome: "completed",
        },
    );

    let (s, _) = e
        .call(
            "POST",
            "/api/thread",
            Some(json!({"text": "重新打开做第二轮", "refs": [{"kind": "item", "id": done_id}]})),
        )
        .await;
    assert_eq!(s, 200);
    let ms = e.settle(2).await;
    let reopen_msg_id = ms[1]["id"].as_str().unwrap();
    assert_eq!(store.items().get(&done_id).unwrap().unwrap().cycle, 2);

    // Link an ad-hoc session to cycle-2 open item -> must sync session.cycle = 2.
    let adhoc = store
        .sessions()
        .create(&steve_store::NewSession {
            workspace_id: steve_store::WS.into(),
            item_id: None,
            cycle: 1,
            bot_id: Some("steve".into()),
            harness: "claude-code".into(),
            cwd: "/tmp".into(),
            title: "adhoc".into(),
            token: steve_store::uid("tok"),
            model: None,
            reasoning_effort: steve_types::ReasoningEffort::Default,
        })
        .unwrap();
    let (s, link_ok) = e
        .call(
            "POST",
            &format!("/api/sessions/{}/link", adhoc.id),
            Some(json!({"item": done_id})),
        )
        .await;
    assert_eq!(s, 200, "{link_ok}");
    assert_eq!(store.sessions().get(&adhoc.id).unwrap().unwrap().cycle, 2);

    // Historical cycle-1 session already bound to `done_id` cannot be re-linked to mutate cycle -> 409.
    let hist_c1 = store
        .sessions()
        .create(&steve_store::NewSession {
            workspace_id: steve_store::WS.into(),
            item_id: Some(done_id.clone()),
            cycle: 1,
            bot_id: Some("steve".into()),
            harness: "claude-code".into(),
            cwd: "/tmp".into(),
            title: "hist-c1".into(),
            token: steve_store::uid("tok"),
            model: None,
            reasoning_effort: steve_types::ReasoningEffort::Default,
        })
        .unwrap();
    let (s, relink_self) = e
        .call(
            "POST",
            &format!("/api/sessions/{}/link", hist_c1.id),
            Some(json!({"item": done_id})),
        )
        .await;
    assert_eq!(s, 409, "{relink_self}");
    assert_eq!(store.sessions().get(&hist_c1.id).unwrap().unwrap().cycle, 1);

    // Another item's bound session cannot be hijacked via /link -> 409.
    let (s, other_item) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({"title": "他项", "goal": "防止劫持", "project": null, "bot": "steve"})),
        )
        .await;
    assert_eq!(s, 200, "{other_item}");
    let other_id = other_item["id"].as_str().unwrap().to_string();
    let (s, hijack) = e
        .call(
            "POST",
            &format!("/api/sessions/{}/link", adhoc.id),
            Some(json!({"item": other_id})),
        )
        .await;
    assert_eq!(s, 409, "{hijack}");
    assert_eq!(
        store
            .sessions()
            .get(&adhoc.id)
            .unwrap()
            .unwrap()
            .item_id
            .as_deref(),
        Some(done_id.as_str())
    );

    // Cross-workspace route-action returns 404 without mutating state.
    let (s, other_ws) = e
        .call("POST", "/api/workspaces", Some(json!({"name": "隔离空间"})))
        .await;
    assert_eq!(s, 200, "{other_ws}");
    let other_ws_id = other_ws["id"].as_str().unwrap().to_string();
    let (s, cross_ws_undo) = e
        .call_ws(
            "POST",
            &format!("/api/thread/{reopen_msg_id}/route-action"),
            &other_ws_id,
            Some(json!({"item_id": done_id, "action": "undo_reopen"})),
        )
        .await;
    assert_eq!(s, 404, "{cross_ws_undo}");
    assert_eq!(store.items().get(&done_id).unwrap().unwrap().cycle, 2);

    // UndoReopen over HTTP -> restores cycle 1 closed item, ends cycle 2 sessions (with cycle=0),
    // and rejects double click with localized 409 (never raw "already").
    let (s, undo_res) = e
        .call(
            "POST",
            &format!("/api/thread/{reopen_msg_id}/route-action"),
            Some(json!({"item_id": done_id, "action": "undo_reopen"})),
        )
        .await;
    assert_eq!(s, 200, "{undo_res}");
    assert_eq!(undo_res["state"], "undone");
    assert_eq!(store.items().get(&done_id).unwrap().unwrap().cycle, 1);
    assert!(store.items().get(&done_id).unwrap().unwrap().is_closed());
    let adhoc_after = store.sessions().get(&adhoc.id).unwrap().unwrap();
    assert_eq!(adhoc_after.status, "ended");
    assert_eq!(adhoc_after.cycle, steve_store::UNDONE_SESSION_CYCLE);
    let (s, undo_dup) = e
        .call(
            "POST",
            &format!("/api/thread/{reopen_msg_id}/route-action"),
            Some(json!({"item_id": done_id, "action": "undo_reopen"})),
        )
        .await;
    assert_eq!(s, 409, "{undo_dup}");
    assert_ne!(undo_dup["error"].as_str(), Some("already"), "{undo_dup}");

    // Linking an unbound live session to an already closed or closing item returns 409.
    let adhoc2 = store
        .sessions()
        .create(&steve_store::NewSession {
            workspace_id: steve_store::WS.into(),
            item_id: None,
            cycle: 1,
            bot_id: Some("steve".into()),
            harness: "claude-code".into(),
            cwd: "/tmp".into(),
            title: "adhoc2".into(),
            token: steve_store::uid("tok"),
            model: None,
            reasoning_effort: steve_types::ReasoningEffort::Default,
        })
        .unwrap();
    let (s, link_closed) = e
        .call(
            "POST",
            &format!("/api/sessions/{}/link", adhoc2.id),
            Some(json!({"item": done_id})),
        )
        .await;
    assert_eq!(s, 409, "{link_closed}");

    steve_store::core_fixture::item(
        &store,
        &other_id,
        steve_store::core_fixture::ItemState::Phase("closing"),
    );
    let (s, link_closing) = e
        .call(
            "POST",
            &format!("/api/sessions/{}/link", adhoc2.id),
            Some(json!({"item": other_id})),
        )
        .await;
    assert_eq!(s, 409, "{link_closing}");

    // Target item with kind != "task" returns 409.
    let non_task = store
        .items()
        .create(
            steve_store::WS,
            &steve_store::NewItem {
                title: "非任务事项".into(),
                goal: "目标".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: Some("goal".into()),
                phase: Some(steve_types::ItemPhase::Active),
                source: None,
                parent: None,
                tags: vec![],
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap()
        .unwrap();
    let (s, link_non_task) = e
        .call(
            "POST",
            &format!("/api/sessions/{}/link", adhoc2.id),
            Some(json!({"item": non_task.id})),
        )
        .await;
    assert_eq!(s, 409, "{link_non_task}");

    // Ended or readonly imported session cannot be linked to an open task -> 409.
    let (s, open_task) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({"title": "开放任务", "goal": "校验会话状态", "project": null, "bot": "steve"})),
        )
        .await;
    assert_eq!(s, 200, "{open_task}");
    let open_task_id = open_task["id"].as_str().unwrap().to_string();

    store
        .sessions()
        .patch(
            &adhoc2.id,
            &steve_store::SessionPatch {
                status: Some("ended".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let (s, link_ended) = e
        .call(
            "POST",
            &format!("/api/sessions/{}/link", adhoc2.id),
            Some(json!({"item": open_task_id})),
        )
        .await;
    assert_eq!(s, 409, "{link_ended}");

    let imported_id = store
        .sessions()
        .insert_imported(&steve_store::ImportedSession {
            workspace_id: steve_store::WS.into(),
            harness: "claude-code".into(),
            cwd: "/tmp".into(),
            title: "readonly-import".into(),
            source: "local".into(),
            import_key: steve_store::uid("imp"),
            created: steve_store::now(),
        })
        .unwrap();
    // Set non-ended so the test exercises the `readonly` check specifically, not `ended`.
    store
        .sessions()
        .patch(
            &imported_id,
            &steve_store::SessionPatch {
                status: Some("idle".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let (s, link_ro) = e
        .call(
            "POST",
            &format!("/api/sessions/{imported_id}/link"),
            Some(json!({"item": open_task_id})),
        )
        .await;
    assert_eq!(s, 409, "{link_ro}");

    // Cross-workspace session link (both foreign session and foreign target item) returns 404.
    let (s, link_cross_ws) = e
        .call_ws(
            "POST",
            &format!("/api/sessions/{}/link", adhoc2.id),
            &other_ws_id,
            Some(json!({"item": open_task_id})),
        )
        .await;
    assert_eq!(s, 404, "{link_cross_ws}");
    let other_ws_session = store
        .sessions()
        .create(&steve_store::NewSession {
            workspace_id: other_ws_id.clone(),
            item_id: None,
            cycle: 1,
            bot_id: Some("steve".into()),
            harness: "claude-code".into(),
            cwd: "/tmp".into(),
            title: "other-ws-adhoc".into(),
            token: steve_store::uid("tok"),
            model: None,
            reasoning_effort: steve_types::ReasoningEffort::Default,
        })
        .unwrap();
    let (s, link_cross_item) = e
        .call_ws(
            "POST",
            &format!("/api/sessions/{}/link", other_ws_session.id),
            &other_ws_id,
            Some(json!({"item": open_task_id})),
        )
        .await;
    assert_eq!(s, 404, "{link_cross_item}");
}

#[tokio::test]
async fn item_relations_http_crud_precreation_blocks_and_retype_safety() {
    let e = start().await;
    let (_, a) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({"goal": "前置或任务 A", "project": null})),
        )
        .await;
    let (_, b) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({"goal": "任务 B", "project": null})),
        )
        .await;
    let id_a = a["id"].as_str().unwrap().to_string();
    let id_b = b["id"].as_str().unwrap().to_string();

    // 1. POST /api/items with initial `blocks` merges into initial `deps` BEFORE launch (0 sessions started on blocked C).
    let (s, c) = e
        .call(
            "POST",
            "/api/items",
            Some(json!({
                "goal": "阻塞新建事项 C",
                "project": null,
                "relations": [{"target": id_a, "kind": "blocks", "reason": "必须先完成 A"}]
            })),
        )
        .await;
    assert_eq!(s, 200, "{c}");
    let id_c = c["id"].as_str().unwrap().to_string();
    let (_, det_c) = e.call("GET", &format!("/api/items/{id_c}"), None).await;
    assert_eq!(
        det_c["deps"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|x| *x == &id_a)
            .count(),
        1
    );
    assert!(
        det_c["sessionIds"].as_array().unwrap().is_empty(),
        "pre-creation Blocks must prevent premature session launch: {det_c}"
    );
    assert!(
        det_c["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["item_id"] == id_a
                && r["kind"] == "blocks"
                && r["reason"] == "必须先完成 A")
    );

    // Cancel B and attach `relates` from A -> cancelled B.
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/items/{id_b}/actions"),
            Some(json!({"action": "drop"})),
        )
        .await;
    assert_eq!(s, 200);
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/items/{id_a}/relations"),
            Some(json!({"target": id_b, "kind": "relates", "reason": "引用已取消项"})),
        )
        .await;
    assert_eq!(s, 200);

    // 2. Retype non-existent relation returns 404.
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/items/{id_b}/relations/{id_c}"),
            Some(json!({"from_kind": "from", "to_kind": "relates"})),
        )
        .await;
    assert_eq!(s, 404);

    // 3. Cycle rollback on retype: `A relates C` -> `blocks` conflicts with `C blocks A`.
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/items/{id_a}/relations"),
            Some(json!({"target": id_c, "kind": "relates", "reason": "互相关联"})),
        )
        .await;
    assert_eq!(s, 200);
    let (s, cyc) = e
        .call(
            "PATCH",
            &format!("/api/items/{id_a}/relations/{id_c}"),
            Some(json!({"from_kind": "relates", "to_kind": "blocks"})),
        )
        .await;
    assert_eq!(s, 400, "{cyc}");
    let (_, det_a_after_cycle) = e.call("GET", &format!("/api/items/{id_a}"), None).await;
    assert!(
        det_a_after_cycle["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["item_id"] == id_c && r["kind"] == "relates"),
        "failed cycle retype must preserve relates edge: {det_a_after_cycle}"
    );

    // 4. Incoming Blocks -> From on A toward C (`C blocks A` -> `C from A`), orientation preserved!
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/items/{id_a}/relations/{id_c}"),
            Some(json!({"from_kind": "blocks", "to_kind": "from", "direction": "incoming"})),
        )
        .await;
    assert_eq!(s, 200);
    let (_, det_a) = e.call("GET", &format!("/api/items/{id_a}"), None).await;
    let (_, det_c_after) = e.call("GET", &format!("/api/items/{id_c}"), None).await;
    assert!(
        det_c_after["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["item_id"] == id_a && r["kind"] == "from")
    );
    assert!(
        !det_a["relations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["item_id"] == id_c && r["kind"] == "from")
    );

    // 5. List snapshot relations_count matches GET /api/items/{id} relations.len().
    let (_, snap) = e.call("GET", "/api/snapshot", None).await;
    let list_a = snap["views"]["item"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == id_a)
        .unwrap();
    let expected_a = det_a["relations"].as_array().unwrap().len();
    assert_eq!(
        list_a
            .get("relations_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize,
        expected_a
    );

    // 6. DELETE self-loop relation returns 400 (protects cycle-reopen self-From links).
    let (s, self_del) = e
        .call(
            "DELETE",
            &format!("/api/items/{id_a}/relations/{id_a}?kind=from"),
            None,
        )
        .await;
    assert_eq!(s, 400, "{self_del}");

    // 7. PATCH same-kind with `reason: ""` clears stored reason; repeating is a Noop (no extra timeline).
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/items/{id_a}/relations/{id_b}"),
            Some(json!({"from_kind": "relates", "to_kind": "relates", "reason": ""})),
        )
        .await;
    assert_eq!(s, 200);
    let (_, det_a_cleared) = e.call("GET", &format!("/api/items/{id_a}"), None).await;
    let rel_ab = det_a_cleared["relations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["item_id"] == id_b && r["kind"] == "relates")
        .unwrap();
    assert!(
        rel_ab.get("reason").is_none() || rel_ab["reason"].is_null(),
        "{rel_ab}"
    );
    let tl_len = det_a_cleared["timeline"].as_array().unwrap().len();
    let (s, _) = e
        .call(
            "PATCH",
            &format!("/api/items/{id_a}/relations/{id_b}"),
            Some(json!({"from_kind": "relates", "to_kind": "relates", "reason": ""})),
        )
        .await;
    assert_eq!(s, 200);
    let (_, det_a_repeat) = e.call("GET", &format!("/api/items/{id_a}"), None).await;
    assert_eq!(det_a_repeat["timeline"].as_array().unwrap().len(), tl_len);

    // 8. Cross-workspace relation CRUD endpoints return 404 without mutating state.
    let (s, other_ws) = e
        .call("POST", "/api/workspaces", Some(json!({"name": "隔离空间"})))
        .await;
    assert_eq!(s, 200, "{other_ws}");
    let other_ws_id = other_ws["id"].as_str().unwrap();
    let (s, _) = e
        .call_ws(
            "GET",
            &format!("/api/items/{id_a}/relations"),
            other_ws_id,
            None,
        )
        .await;
    assert_eq!(s, 404);
    let (s, _) = e
        .call_ws(
            "POST",
            &format!("/api/items/{id_a}/relations"),
            other_ws_id,
            Some(json!({"target": id_b, "kind": "from"})),
        )
        .await;
    assert_eq!(s, 404);
    let (s, _) = e
        .call_ws(
            "PATCH",
            &format!("/api/items/{id_a}/relations/{id_b}"),
            other_ws_id,
            Some(json!({"from_kind": "relates", "to_kind": "from"})),
        )
        .await;
    assert_eq!(s, 404);
    let (s, _) = e
        .call_ws(
            "DELETE",
            &format!("/api/items/{id_a}/relations/{id_b}?kind=relates"),
            other_ws_id,
            None,
        )
        .await;
    assert_eq!(s, 404);
}
