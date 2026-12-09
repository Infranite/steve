//! The new modules as mounted in the binary: behind the login with a `Caller`, their SSE events scoped to
//! the workspace, the `tz` setting, and module config drafts dispatched to steve-modules. Runs the real
//! binary on a temp STEVE_HOME, with a file keystore and an optional offline model-job Node.

use std::time::Duration;
use steve_runtime::testkit::process::ProcessGuard;
use steve_store::testkit::hub::api as fixtures;

use futures::StreamExt;

/// The event modules, in process (S1/S2, G2, E1, C1/F1/F5/F6).
mod wired;
use serde_json::{Value, json};

mod handed;

struct Hub {
    _child: ProcessGuard,
    base: String,
    home: tempfile::TempDir,
    /// Its port, held by the test (#429).
    _socket: handed::Socket,
}

async fn start() -> Hub {
    start_with_model(false).await
}

async fn start_with_model(model: bool) -> Hub {
    let home = tempfile::tempdir().expect("tmp");
    let web = home.path().join("no-web");
    start_in(home, &web, model).await
}

#[allow(clippy::zombie_processes)] // Hub::drop kills and waits
async fn start_in(home: tempfile::TempDir, web_dir: &std::path::Path, model: bool) -> Hub {
    // the port is the test's own from before the Hub starts (handed to it), so no other test's Hub
    // can be on it
    let socket = handed::Socket::new();
    let port = socket.port();
    assert_ne!(port, 8440);
    let (out, log) = (home.path().join("hub.out"), home.path().join("hub.log"));
    let mut child = spawn_hub(&home, web_dir, &socket, &out, &log, model);
    let base = format!("http://127.0.0.1:{port}");
    // 30 s: a loaded machine (load average ~100) has taken more than 10
    for _ in 0..600 {
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        if reqwest::Client::new()
            .get(format!("{base}/healthz"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return Hub {
                _child: child,
                base,
                home,
                _socket: socket,
            };
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let exited = child.try_wait().ok().flatten();
    let _ = child.kill();
    let _ = child.wait();
    let tail = |p: &std::path::Path| {
        let s = std::fs::read_to_string(p).unwrap_or_default();
        let l: Vec<&str> = s.lines().collect();
        l[l.len().saturating_sub(40)..].join("\n")
    };
    panic!(
        "hub did not start (exited: {exited:?}); its output ends:\n{}\nits log ends:\n{}",
        tail(&out),
        tail(&log)
    );
}

fn spawn_hub(
    home: &tempfile::TempDir,
    web_dir: &std::path::Path,
    socket: &handed::Socket,
    out: &std::path::Path,
    log: &std::path::Path,
    model: bool,
) -> ProcessGuard {
    let fake = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/contract/fake-claude.mjs"
    );
    let adapter = if model { fake } else { "/usr/bin/false" };
    let port = socket.port();
    handed::command(env!("CARGO_BIN_EXE_steve-hub"), &[("hub", socket)])
        .env("HOME", home.path())
        .env("STEVE_HOME", home.path().join("steve"))
        .env("STEVE_PORT", port.to_string())
        .env("STEVE_HOST", "127.0.0.1")
        .env("STEVE_PUBLIC_URL", format!("http://127.0.0.1:{port}"))
        .env("STEVE_DEV_LOGIN", "1")
        .env("STEVE_REPO", "/nonexistent")
        .env("STEVE_VAULT_KEYSTORE", "file")
        .env("STEVE_FORBID_REAL_HOSTS", "1")
        .env("STEVE_NO_RESUME", if model { "0" } else { "1" })
        .env_remove("STEVE_NODE_MODE")
        .env("STEVE_NODE_LISTEN", if model { "1" } else { "0" })
        .env("STEVE_LOCAL_NODE_PORT", "0")
        .env("STEVE_BACKUP", "off")
        .env("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false")
        .env("STEVE_ADAPTER_CLAUDE", adapter)
        .env("STEVE_ADAPTER_CODEX", adapter)
        .env("STEVE_ADAPTER_PI", "/usr/bin/false")
        .env("CODEX_EXECUTABLE", home.path().join("codex"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env("STEVE_WEB_DIR", web_dir)
        .env_remove("STEVE_OIDC_ISSUER")
        // the machine's own knowledge store (STEVE_KB_STORE=openviking on a Steve host) is not the test's
        .env_remove("STEVE_KB_STORE")
        .env_remove("STEVE_OPENVIKING_KEY_FILE")
        .env_remove("STEVE_OPENVIKING_URL")
        .env_remove("STEVE_OPENVIKING_ACCOUNT")
        .stdout(std::fs::File::create(out).expect("out"))
        .stderr(std::fs::File::create(log).expect("log"))
        .spawn()
        .expect("spawn hub")
}

struct Client {
    http: reqwest::Client,
    base: String,
    cookie: String,
}

impl Client {
    async fn login(hub: &Hub) -> Client {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
        let r = http
            .get(format!("{}/auth/dev", hub.base))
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
            base: hub.base.clone(),
            cookie,
        }
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        ws: Option<&str>,
    ) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.base))
            .header("cookie", &self.cookie);
        if let Some(w) = ws {
            req = req.header("x-steve-ws", w);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.expect("send");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    /// Frames of `/api/stream` for `ws` while `during` runs.
    async fn frames<F: std::future::Future<Output = ()>>(&self, ws: &str, during: F) -> Vec<Value> {
        let r = self
            .http
            .get(format!("{}/api/stream", self.base))
            .header("cookie", &self.cookie)
            .header("x-steve-ws", ws)
            .send()
            .await
            .expect("stream");
        let mut body = r.bytes_stream();
        tokio::time::sleep(Duration::from_millis(200)).await;
        during.await;
        let mut buf = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        while let Ok(Some(Ok(chunk))) = tokio::time::timeout_at(deadline, body.next()).await {
            buf.push_str(&String::from_utf8_lossy(&chunk));
        }
        buf.split("\n\n")
            .filter_map(|f| f.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str(d).ok())
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn modules_are_mounted_behind_the_login() {
    let hub = start().await;
    let anon = reqwest::get(format!("{}/api/contacts", hub.base))
        .await
        .expect("anon");
    assert_eq!(
        anon.status().as_u16(),
        401,
        "module routes need the session"
    );

    let c = Client::login(&hub).await;
    for path in [
        "/api/contacts",
        "/api/systems",
        "/api/accounts",
        "/api/schedules",
        "/api/vault/status",
        "/api/teams",
        "/api/me/contact",
    ] {
        let (s, v) = c.call("GET", path, None, None).await;
        assert!(s == 200, "{path}: {s} {v}");
    }
    let (s, v) = c
        .call(
            "POST",
            "/api/contacts",
            Some(json!({ "name": "张三" })),
            None,
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let (_, list) = c.call("GET", "/api/contacts", None, None).await;
    assert!(list.to_string().contains("张三"), "{list}");
}

#[tokio::test(flavor = "multi_thread")]
async fn module_events_stay_in_their_workspace() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    let (_, w) = c
        .call(
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "另一个" })),
            None,
        )
        .await;
    let ws2 = w["id"].as_str().expect("ws id").to_string();

    let mine = c
        .frames("default", async {
            c.call(
                "POST",
                "/api/contacts",
                Some(json!({ "name": "李四" })),
                None,
            )
            .await;
        })
        .await;
    assert!(
        mine.iter()
            .any(|e| e["type"] == "party" && e["ws"] == "default"),
        "{mine:?}"
    );
    let other = c
        .frames(&ws2, async {
            c.call(
                "POST",
                "/api/contacts",
                Some(json!({ "name": "王五" })),
                None,
            )
            .await;
        })
        .await;
    assert!(
        !other.iter().any(|e| e["type"] == "party"),
        "a module event leaked into another workspace: {other:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn user_timezone_is_the_single_setting_and_defaults_to_hub_zone() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    let hub_tz = steve_runtime::tz::Zone::system().name();

    // Workspace settings no longer carry a separate `tz`, device-only `reduceMotion`, or
    // stats-owned `stats.timezone`.
    let (_, schema) = c.call("GET", "/api/settings/schema", None, None).await;
    assert!(
        schema["general"]
            .as_array()
            .and_then(|g| g.iter().find(|s| s["key"] == "tz"))
            .is_none(),
        "workspace settings must not expose tz: {schema}"
    );
    assert_eq!(
        schema["look"],
        json!([]),
        "look schema must not expose reduceMotion: {schema}"
    );
    assert_eq!(
        c.call("PATCH", "/api/settings", Some(json!({ "tz": "UTC" })), None)
            .await
            .0,
        400
    );
    for (key, val) in [
        ("reduceMotion", "开"),
        ("reduceMotion", "关"),
        ("stats.timezone", "UTC"),
    ] {
        assert_eq!(
            c.call("PATCH", "/api/settings", Some(json!({ key: val })), None)
                .await
                .0,
            400,
            "PATCH /api/settings must reject {key}={val}"
        );
    }

    // 1) New user (unset): resolves to Hub machine timezone, never hardcoded UTC.
    let (code, tz) = c.call("GET", "/api/me/timezone", None, None).await;
    assert_eq!(code, 200, "{tz}");
    assert_eq!(tz["explicit"], json!(null));
    assert_eq!(tz["effective"], json!(hub_tz));
    assert_eq!(tz["hub"], json!(hub_tz));
    assert_eq!(tz["source"], json!("hub"));
    let (_, st) = c.call("GET", "/api/shell", None, None).await;
    assert_eq!(st["timezone"], tz);

    // Invalid names, "system", and bare offsets are rejected.
    for bad in ["Mars/Base", "system", "+08:00", ""] {
        let (code, body) = c
            .call(
                "PUT",
                "/api/me/timezone",
                Some(json!({ "timezone": bad })),
                None,
            )
            .await;
        assert_eq!(code, 400, "bad timezone {bad:?} must be rejected: {body}");
    }

    // 2) Explicit "UTC" selection is preserved as an intentional user choice.
    let (code, utc) = c
        .call(
            "PUT",
            "/api/me/timezone",
            Some(json!({ "timezone": "UTC" })),
            None,
        )
        .await;
    assert_eq!(code, 200, "{utc}");
    assert_eq!(utc["explicit"], json!("UTC"));
    assert_eq!(utc["effective"], json!("UTC"));
    assert_eq!(utc["source"], json!("user"));
    let (_, me) = c.call("GET", "/api/me", None, None).await;
    assert_eq!(me["timezone"], utc);

    // 3) Explicit non-UTC zone overrides Hub across shell and notification/calendar consumers.
    let (code, tokyo) = c
        .call(
            "PUT",
            "/api/me/timezone",
            Some(json!({ "timezone": "Asia/Tokyo" })),
            None,
        )
        .await;
    assert_eq!(code, 200, "{tokyo}");
    assert_eq!(tokyo["explicit"], json!("Asia/Tokyo"));
    assert_eq!(tokyo["effective"], json!("Asia/Tokyo"));
    assert_eq!(tokyo["source"], json!("user"));
    let (_, st) = c.call("GET", "/api/shell", None, None).await;
    assert_eq!(st["timezone"]["effective"], json!("Asia/Tokyo"));

    // 4) Clearing back to null follows Hub machine timezone again.
    let (code, reset) = c
        .call(
            "PUT",
            "/api/me/timezone",
            Some(json!({ "timezone": null })),
            None,
        )
        .await;
    assert_eq!(code, 200, "{reset}");
    assert_eq!(reset["explicit"], json!(null));
    assert_eq!(reset["effective"], json!(hub_tz));
    assert_eq!(reset["source"], json!("hub"));
}

#[tokio::test(flavor = "multi_thread")]
async fn retired_workspace_settings_lang_and_home_are_rejected_and_omitted() {
    let hub = start().await;
    let c = Client::login(&hub).await;

    let (code, schema) = c.call("GET", "/api/settings/schema", None, None).await;
    assert_eq!(code, 200, "{schema}");
    let general = schema["general"].as_array().expect("general schema array");
    let general_keys: Vec<&str> = general.iter().filter_map(|s| s["key"].as_str()).collect();
    assert_eq!(general_keys, ["awayH"], "general schema keys: {schema}");

    let (code, st) = c.call("GET", "/api/shell", None, None).await;
    assert_eq!(code, 200, "{st}");
    let settings = st["settings"].as_object().expect("shell settings");
    assert_eq!(settings.get("awayH"), Some(&json!("4")));
    assert!(!settings.contains_key("lang"));
    assert!(!settings.contains_key("home"));

    for bad in [json!({ "lang": "English" }), json!({ "home": "事项" })] {
        let (code, body) = c
            .call("PATCH", "/api/settings", Some(bad.clone()), None)
            .await;
        assert_eq!(code, 400, "retired setting {bad} must fail: {body}");
    }

    let (code, body) = c
        .call(
            "PATCH",
            "/api/settings",
            Some(json!({ "awayH": "8" })),
            None,
        )
        .await;
    assert_eq!(code, 200, "{body}");

    let (_, st) = c.call("GET", "/api/shell", None, None).await;
    assert_eq!(st["settings"]["awayH"], json!("8"));
    assert!(st["settings"].get("lang").is_none());
    assert!(st["settings"].get("home").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn model_settings() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    let (code, v) = c.call("GET", "/api/settings/models", None, None).await;
    assert_eq!(code, 200, "{v}");
    let ps = v["purposes"].as_array().expect("purposes");
    let keys: Vec<&str> = ps.iter().filter_map(|p| p["key"].as_str()).collect();
    assert_eq!(
        keys,
        [
            "route",
            "chat",
            "research",
            "dispatch",
            "title",
            "extract",
            "disclosure",
            "draft",
            "flow",
            "mail",
            "compose",
            "judge"
        ]
    );
    assert_eq!(ps[0]["label"], "分流");
    // Steve is a bot: the seeded Steve bot (Claude Code, no model: the harness's own default)
    // makes the judgments, and every purpose follows it; nothing is written as an override
    assert_eq!(v["steve"]["runs_on"], "claude-code");
    assert_eq!(v["steve"]["model"], Value::Null);
    assert_eq!(v["steve"]["models"], json!([]));
    assert_eq!(ps[0]["value"], Value::Null);
    assert_eq!(ps[0]["follows"], true);
    assert_eq!(ps[0]["recommended"], Value::Null);
    assert_eq!(
        ps[2]["effective"],
        json!({"harness": "claude-code", "models": []})
    );
    fn h_of<'a>(v: &'a Value, id: &str) -> &'a Value {
        v["harnesses"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["id"] == id)
            .unwrap()
    }
    fn a_of<'a>(v: &'a Value, id: &str) -> &'a Value {
        v["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["harness"] == id)
            .unwrap()
    }
    assert_eq!(a_of(&v, "claude-code")["default"], Value::Null);
    assert_eq!(h_of(&v, "claude-code")["efforts"][4]["key"], "max");
    assert_eq!(h_of(&v, "codex")["id"], "codex");
    assert_eq!(h_of(&v, "gemini")["id"], "gemini");
    assert_eq!(h_of(&v, "antigravity")["id"], "antigravity");
    assert_eq!(v["harnesses"].as_array().unwrap().len(), 18);
    let native = v["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "pi")
        .unwrap();
    assert_eq!(native["modes"], json!(["full_access"]));
    let (code, v) = c
        .call(
            "PATCH",
            "/api/settings/models",
            Some(json!({"purposes": {"route": {"harness": "codex", "models": ["gpt-6-sol"], "effort": "low"}}, "agents": {"codex": "gpt-6-sol"}})),
            None,
        )
        .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(
        v["purposes"][0]["effective"],
        json!({"harness": "codex", "models": ["gpt-6-sol"], "effort": "low"})
    );
    assert_eq!(a_of(&v, "codex")["value"], "gpt-6-sol");
    assert_eq!(
        c.call(
            "PATCH",
            "/api/settings/models",
            Some(json!({"purposes": {"route": {"models": ["a b"]}}})),
            None
        )
        .await,
        (
            400,
            json!({"error": "分流 的模型名不对：a b", "code":"invalid", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
    assert_eq!(
        c.call(
            "PATCH",
            "/api/settings/models",
            Some(json!({"purposes": {"nope": null}})),
            None
        )
        .await
        .0,
        400
    );
    // in the workspace settings (bootstrap) too, so every client sees the change
    let (_, st) = c.call("GET", "/api/shell", None, None).await;
    assert_eq!(
        st["settings"]["models.route"]["models"],
        json!(["gpt-6-sol"])
    );
    // the Steve bot's harness and model move every purpose that follows it
    let (code, _) = c
        .call(
            "PATCH",
            "/api/bots/steve",
            Some(json!({"harness": "codex", "model": "gpt-6-luna"})),
            None,
        )
        .await;
    assert_eq!(code, 200);
    let (_, v) = c.call("GET", "/api/settings/models", None, None).await;
    assert_eq!(
        v["purposes"][1]["effective"],
        json!({"harness": "codex", "models": ["gpt-6-luna"]})
    );
}

/// A provider outage cannot prevent saving a different default; no harness session is started.
#[tokio::test(flavor = "multi_thread")]
async fn select_default_model_without_inference() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    let (_, before) = c.call("GET", "/api/settings/models", None, None).await;
    let choice = json!({"harness": "codex", "model": "gpt-test", "expected_revision": before["bot_revision"], "follow_purposes": true});
    let (code, v) = c
        .call(
            "POST",
            "/api/settings/models/select",
            Some(choice.clone()),
            None,
        )
        .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["steve"]["harness"], "codex");
    assert_eq!(v["steve"]["model"], "gpt-test");
    for p in v["purposes"].as_array().unwrap() {
        assert_eq!(p["follows"], true);
        assert_eq!(p["effective"]["harness"], "codex");
        assert_eq!(p["effective"]["models"][0], "gpt-test");
    }
    assert_eq!(
        c.call("POST", "/api/settings/models/select", Some(choice), None)
            .await
            .0,
        409
    );
    let bad = json!({"harness":"unknown", "model": "bad model", "expected_revision":v["bot_revision"], "follow_purposes": true});
    assert_eq!(
        c.call("POST", "/api/settings/models/select", Some(bad), None)
            .await
            .0,
        400
    );
    let (_, after) = c.call("GET", "/api/settings/models", None, None).await;
    assert_eq!(after["steve"], v["steve"]);
    let roles = json!({"harness":"codex", "model":"primary-model", "expected_revision":after["bot_revision"], "follow_purposes":true,
        "lightweight":{"harness":"claude-code", "models":["small-model"]}});
    let (code, assigned) = c
        .call("POST", "/api/settings/models/select", Some(roles), None)
        .await;
    assert_eq!(code, 200, "{assigned}");
    assert_eq!(
        assigned["lightweight_effective"]["models"][0],
        "small-model"
    );
    for p in assigned["purposes"].as_array().unwrap() {
        assert_eq!(
            p["effective"]["models"][0],
            if p["role"] == "lightweight" {
                "small-model"
            } else {
                "primary-model"
            }
        );
        assert_eq!(p["value"], Value::Null);
    }
}

/// `GET /api/system/models`: what each harness adapter offers (with the Node off: the list its
/// manifest declares), never anything of the harness's own settings (no key helper runs, no key is
/// read). An adapter the Hub does not have is refused.
#[tokio::test(flavor = "multi_thread")]
async fn system_models_lists_what_each_harness_offers_and_never_the_keys() {
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path();
    std::fs::create_dir_all(h.join(".claude")).unwrap();
    let helper = h.join("key-helper.sh");
    std::fs::write(
        &helper,
        format!(
            "#!/bin/sh\ntouch '{}'\necho sk-ant-HELPER\n",
            h.join("helper-ran").display()
        ),
    )
    .unwrap();
    std::fs::write(
        h.join(".claude/settings.json"),
        json!({
            "apiKeyHelper": helper.display().to_string(),
            "env": {"ANTHROPIC_AUTH_TOKEN": "sk-ant-ENVTOKEN"},
        })
        .to_string(),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let web = h.join("no-web");
    let hub = start_in(home, &web, false).await;
    let c = Client::login(&hub).await;
    let (code, v) = c
        .call("GET", "/api/system/models?harness=claude-code", None, None)
        .await;
    assert_eq!(code, 200, "{v}");
    let ids: Vec<&str> = v["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        ["claude-opus-5-5", "claude-sonnet-5-5", "claude-haiku-5-5"]
    );
    assert_eq!(
        v["families"],
        json!(["Claude Opus", "Claude Sonnet", "Claude Haiku"])
    );
    assert!(v["efforts"].as_array().is_some_and(|e| !e.is_empty()));
    let text = v.to_string();
    for secret in ["sk-ant", "key-helper", "apiKeyHelper", "ENVTOKEN"] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
    let (code, v) = c
        .call("GET", "/api/system/models?harness=codex", None, None)
        .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["name"], "Codex");
    // before any probe Codex offers its declared list, as Claude Code does
    let ids: Vec<&str> = v["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        ["gpt-6.1-sol", "gpt-6-sol", "gpt-6-luna", "gpt-5.6-luna"]
    );
    assert_eq!(v["families"], json!(["GPT"]));
    let (code, v) = c
        .call("GET", "/api/system/models?harness=gemini", None, None)
        .await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(v["name"], "Gemini CLI");
    assert_eq!(
        c.call(
            "GET",
            "/api/system/models?harness=no-such-harness",
            None,
            None
        )
        .await
        .0,
        400
    );
    // nothing ran the key helper
    assert!(!hub.home.path().join("helper-ran").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn module_config_drafts_go_to_the_modules() {
    let hub = start_with_model(true).await;
    let c = Client::login(&hub).await;
    // `schedule` is a module target kind: accepted by validation and drafted by steve-modules
    let (s, d) = c
        .call(
            "POST",
            "/api/config/draft",
            Some(json!({ "target": { "kind": "schedule" }, "text": "每天早上九点给我汇报" })),
            None,
        )
        .await;
    assert_eq!(s, 200, "{d}");
    let id = d["id"].as_str().expect("draft id").to_string();
    // the stored changeset answers apply (not core's in-memory "这份草稿已经失效" 500)
    let (s, v) = c
        .call("POST", &format!("/api/config/{id}/apply"), None, None)
        .await;
    assert!(s == 200 || s == 409 || s == 400, "{s} {v}");
    // a module draft is dropped once; a core draft id is dropped even when it is already gone
    let (s, d) = c
        .call(
            "POST",
            "/api/config/draft",
            Some(json!({ "target": { "kind": "schedule" }, "text": "每天早上九点给我汇报" })),
            None,
        )
        .await;
    assert_eq!(s, 200, "{d}");
    let drop = format!("/api/config/{}/drop", d["id"].as_str().expect("draft id"));
    assert_eq!(
        c.call("POST", &drop, None, None).await,
        (200, json!({ "ok": true }))
    );
    assert_eq!(c.call("POST", &drop, None, None).await.0, 409);
    // unknown changeset ids fail closed with 409 on the unified persisted engine
    assert_eq!(
        c.call("POST", "/api/config/chg_0000000000000000/drop", None, None)
            .await
            .0,
        409
    );
    let (s, v) = c
        .call("POST", "/api/config/chg_0000000000000000/apply", None, None)
        .await;
    assert_eq!(
        (s, v),
        (
            409,
            json!({"error": "这份草稿已经失效，请重新说一次", "code":"conflict", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
    // contacts registered its targets (and merge its decision handlers)
    let (s, v) = c
        .call(
            "POST",
            "/api/config/draft",
            Some(json!({ "target": { "kind": "contact" }, "text": "加一个联系人叫钱七" })),
            None,
        )
        .await;
    assert_ne!(
        v,
        json!({"error": "参数不对：target.kind", "code":"invalid", "retry":{"kind":"never"}, "reason":null, "params":{}}),
        "{s} {v}"
    );
    // an unknown kind is still a validation error
    assert_eq!(
        c.call(
            "POST",
            "/api/config/draft",
            Some(json!({ "target": { "kind": "nope" }, "text": "x" })),
            None
        )
        .await,
        (
            400,
            json!({"error": "参数不对：target.kind", "code":"invalid", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_module_decision_is_undone_through_the_route() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    let db = hub.home.path().join("steve/data/steve.sqlite3");
    fixtures::seed_attribute_decision(&db).unwrap();
    let def = || fixtures::fixture_attribute_status(&db).unwrap();
    let (s, d) = c
        .call(
            "POST",
            "/api/decisions/dec_undo",
            Some(json!({ "choice": "yes" })),
            None,
        )
        .await;
    assert_eq!(s, 200, "{d}");
    assert_eq!(d["undo"], json!({ "operation": "domain" }));
    assert_eq!(def(), "active");
    let (s, d) = c
        .call("POST", "/api/decisions/dec_undo/undo", None, None)
        .await;
    assert_eq!(s, 200, "{d}");
    assert_eq!(d["status"], json!("open"));
    assert_eq!(def(), "proposed", "the handler's before_undo ran");
    assert_eq!(
        c.call("POST", "/api/decisions/dec_undo/undo", None, None)
            .await,
        (
            500,
            json!({"error": "这个决定不能撤销", "code":"internal", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
}

fn fixture_item(hub: &Hub, requester: Option<String>) -> String {
    let db = hub.home.path().join("steve/data/steve.sqlite3");
    let store = steve_store::Store::open(db, steve_store::NoPublisher).unwrap();
    let ws = steve_store::WS;
    store
        .items()
        .create(
            ws,
            &steve_store::NewItem {
                title: "x".into(),
                goal: "x".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                requested_by: requester,
                tags: vec![store.tags().kinds(ws).unwrap().remove(0).id],
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap()
        .unwrap()
        .id
}

/// An item whose session gets the bearer token `test-token`; returns an MCP caller with that token.
/// The diagnostic Hub refuses session execution. The fixture inserts an idle session for
/// its Steve tools.
async fn agent_session(
    hub: &Hub,
    c: &Client,
) -> impl Fn(Value) -> std::pin::Pin<Box<dyn std::future::Future<Output = (u16, String)> + Send>> {
    let (status, me) = c.call("GET", "/api/me", None, None).await;
    assert_eq!(status, 200, "{me}");
    let requester = me["user"]["id"].as_str().expect("signed-in user");
    let id = fixture_item(hub, Some(requester.into()));
    let db = hub.home.path().join("steve/data/steve.sqlite3");
    let hash = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"test-token"));
    fixtures::seed_mcp_fixture_session(&db, &id, &hash).unwrap();
    let (http, url) = (c.http.clone(), format!("{}/mcp", c.base));
    move |body: Value| {
        let (http, url) = (http.clone(), url.clone());
        Box::pin(async move {
            let r = http
                .post(url)
                .header("authorization", "Bearer test-token")
                .header("accept", "application/json, text/event-stream")
                .json(&body)
                .send()
                .await
                .expect("mcp");
            (r.status().as_u16(), r.text().await.unwrap_or_default())
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn contacts_tools_are_served_over_mcp() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    c.call(
        "POST",
        "/api/contacts",
        Some(json!({ "name": "赵六" })),
        None,
    )
    .await;
    let mcp = agent_session(&hub, &c).await;
    let (s, list) = mcp(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    assert_eq!(s, 200, "{list}");
    for t in [
        "steve_update",
        "steve_deliver",
        "steve_workflow_run",
        "steve_tools_search",
        "steve_tool_call",
    ] {
        assert!(list.contains(t), "{t} missing: {list}");
    }
    // the chat reading tool is routed: a conversation the session cannot see is an error it reads
    let (s, out) = mcp(json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "steve_im_read", "arguments": { "space": "spc_nope" } } })).await;
    assert_eq!(s, 200, "{out}");
    assert!(
        out.contains("\"isError\":true") && out.contains("spc_nope"),
        "{out}"
    );
    let rpc = |name: &str, args: Value| json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":name,"arguments":args}});
    let (s, found) = mcp(rpc(
        "steve_contacts",
        json!({"action":"find","query":"赵六"}),
    ))
    .await;
    assert_eq!(s, 200, "{found}");
    assert!(found.contains("赵六"), "{found}");
    // The consolidated endpoint works both directly and through search/call.
    let (_, canonical) = mcp(rpc(
        "steve_tool_call",
        json!({"name":"steve_contacts","arguments":{"action":"find","query":"赵六"}}),
    ))
    .await;
    assert!(canonical.contains("赵六"), "{canonical}");
    // A family's operation is no tool of its own.
    for (old, old_args) in [
        ("steve_contacts_find", json!({"query":"赵六"})),
        ("steve_github_status", json!({})),
        ("steve_mail_thread", json!({})),
        ("steve_matters_search", json!({"query":"x"})),
    ] {
        let (_, out) = mcp(rpc(old, old_args)).await;
        assert!(out.contains("not found"), "{old}: {out}");
    }
    // A pin of the family loads its entry once.
    for name in ["steve_contacts"] {
        assert_eq!(
            c.call(
                "PUT",
                &format!("/api/bots/steve/tool-pins/tool/{name}"),
                None,
                None
            )
            .await
            .0,
            200
        );
    }
    let (_, pinned) = mcp(json!({"jsonrpc":"2.0","id":10,"method":"tools/list"})).await;
    let pinned: Value = serde_json::from_str(&pinned).unwrap();
    let tools = pinned["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10);
    assert_eq!(
        tools
            .iter()
            .filter(|t| t["name"] == "steve_contacts")
            .count(),
        1
    );
    assert!(tools.iter().all(|t| t["name"] != "steve_whois"));
    let (_, invalid) = mcp(rpc(
        "steve_contacts",
        json!({"action":"whois","query":"赵六","role":"owner"}),
    ))
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&invalid).unwrap()["result"]["isError"],
        true
    );

    // without the bearer: refused like the Steve tools
    let r = c.http.post(format!("{}/mcp", c.base)).json(&json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "steve_contacts", "arguments": { "action": "find", "query": "x" } } })).send().await.expect("mcp");
    assert_eq!(r.status().as_u16(), 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn panels_and_mentions() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    let id = fixture_item(&hub, None);
    assert_eq!(
        c.call("GET", &format!("/api/items/{id}/panels"), None, None)
            .await,
        (200, json!([]))
    );
    assert_eq!(
        c.call("GET", "/api/items/ST-999/panels", None, None).await,
        (
            404,
            json!({"error": "没有这个事项", "code":"not_found", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
    let (s, v) = c
        .call(
            "POST",
            &format!("/api/items/{id}/panels/github.pr:x/actions/merge"),
            None,
            None,
        )
        .await;
    assert_eq!(s, 404, "{v}");
    let (s, v) = c
        .call(
            "POST",
            "/api/thread",
            Some(json!({ "text": "问问 @张三", "mentions": [{ "kind": "robot", "id": "" }] })),
            None,
        )
        .await;
    assert_eq!(s, 400, "{v}");
    assert!(
        v["error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("参数不对：mentions.0.kind"),
        "{v}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn knowledge_is_mounted_and_scoped() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    for path in [
        "/api/kb/sources",
        "/api/kb/docs",
        "/api/kb/mems",
        "/api/kb/search?q=x",
    ] {
        let (s, v) = c.call("GET", path, None, None).await;
        assert!(s == 200 || s == 400, "{path}: {s} {v}");
    }
    let (_, w) = c
        .call(
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "别处" })),
            None,
        )
        .await;
    let ws2 = w["id"].as_str().expect("ws").to_string();
    let note = json!({ "title": "部署说明", "body": "先跑测试再发布" });
    let mine = c
        .frames("default", async {
            assert_eq!(
                c.call("POST", "/api/kb/notes", Some(note.clone()), None)
                    .await
                    .0,
                200
            );
        })
        .await;
    assert!(
        mine.iter()
            .any(|e| e["type"] == "kb" && e["ws"] == "default"),
        "{mine:?}"
    );
    let other = c
        .frames(&ws2, async {
            c.call("POST", "/api/kb/notes", Some(note.clone()), None)
                .await;
        })
        .await;
    assert!(!other.iter().any(|e| e["type"] == "kb"), "{other:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn knowledge_note_is_found_over_http_and_mcp() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    let note = json!({ "title": "发布流程", "body": "发布前先跑灰度验证，再全量上线。" });
    let (s, doc) = c.call("POST", "/api/kb/notes", Some(note), None).await;
    assert_eq!(s, 200, "{doc}");
    let (s, found) = c
        .call("GET", "/api/kb/search?q=%E7%81%B0%E5%BA%A6", None, None)
        .await;
    assert_eq!(s, 200, "{found}");
    let hits = found["hits"].as_array().expect("hits");
    assert!(
        hits.iter().any(|h| h.to_string().contains("灰度")),
        "{found}"
    );

    let mcp = agent_session(&hub, &c).await;
    let (s, list) = mcp(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    assert_eq!(s, 200, "{list}");
    for t in [
        "steve_update",
        "steve_knowledge_search",
        "steve_tools_search",
        "steve_tool_call",
    ] {
        assert!(list.contains(t), "{t} missing: {list}");
    }
    for t in ["steve_remember", "steve_memory_list", "steve_memory_tidy"] {
        // Search a specific tool: the default first page may also contain digest memory tools.
        let (_, discovered) = mcp(json!({"jsonrpc":"2.0", "id":10, "method":"tools/call", "params":{"name":"steve_tools_search", "arguments":{"query":t,"resource":"memory"}}})).await;
        assert!(discovered.contains(t), "{t} missing: {discovered}");
    }
    // the memory upkeep tools answer over the same endpoint
    let (s, out) = mcp(json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": { "name": "steve_memory_list", "arguments": {} } })).await;
    assert_eq!(s, 200, "{out}");
    assert!(out.contains("memories"), "{out}");
    // the item was raised by the logged-in user, so the session sees their private note
    let (s, out) = mcp(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "steve_knowledge_search", "arguments": { "query": "灰度验证" } } })).await;
    assert_eq!(s, 200, "{out}");
    assert!(out.contains("发布流程") && out.contains("灰度"), "{out}");
    assert!(!out.contains("\"isError\":true"), "{out}");
    let (s, out) = mcp(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "steve_remember", "arguments": { "text": "发布要先灰度", "kind": "rule" } } })).await;
    assert_eq!(s, 200, "{out}");
    assert!(out.contains("Saved silently to "), "{out}");
}

/// Steve's reply to the `n`-th user message (counting from 1), from `/api/views/page?kind=message`. The item's own
/// cards (卡住了, 完成 …) are posts of their own, not replies: the fake adapter fails at once, and on a
/// busy machine its card can land before the reply.
async fn steve_reply(c: &Client, n: usize) -> Value {
    for _ in 0..200 {
        let (_, st) = c
            .call("GET", "/api/views/page?kind=message", None, None)
            .await;
        let replies: Vec<Value> = st["views"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .filter(|m| {
                m["author"] == "steve" && !m["item_id"].is_null() && m["meta"]["card_only"] != true
            })
            .cloned()
            .collect();
        if replies.len() >= n {
            return replies[n - 1].clone();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no reply");
}

#[tokio::test(flavor = "multi_thread")]
async fn thread_links_mentions_and_infers_people() {
    let hub = start_with_model(true).await;
    let c = Client::login(&hub).await;
    let (_, zhang) = c
        .call(
            "POST",
            "/api/contacts",
            Some(json!({ "name": "张三" })),
            None,
        )
        .await;
    let zid = zhang["id"].as_str().expect("contact").to_string();
    c.call(
        "POST",
        "/api/contacts",
        Some(json!({ "name": "李雷" })),
        None,
    )
    .await;

    let (s, v) = c
        .call(
            "POST",
            "/api/thread",
            Some(json!({ "text": "请 @张三 核对报价", "mentions": [{ "kind": "party", "id": zid }] })),
            None,
        )
        .await;
    assert_eq!(s, 200, "{v}");
    let r = steve_reply(&c, 1).await;
    assert!(
        r["text"]
            .as_str()
            .unwrap_or_default()
            .ends_with(" 关联了 张三。"),
        "{r}"
    );
    let item = r["item_id"].as_str().expect("item").to_string();
    let (_, people) = c
        .call("GET", &format!("/api/items/{item}/people"), None, None)
        .await;
    assert!(people.to_string().contains("张三"), "{people}");
    assert!(!people.to_string().contains("李雷"), "{people}");

    // no mentions: the names in the text are inferred, and the reply says nothing about it
    c.call(
        "POST",
        "/api/thread",
        Some(json!({ "text": "让李雷整理一下合同" })),
        None,
    )
    .await;
    let r = steve_reply(&c, 2).await;
    assert!(
        !r["text"].as_str().unwrap_or_default().contains("关联了"),
        "{r}"
    );
    let item = r["item_id"].as_str().expect("item").to_string();
    let (_, people) = c
        .call("GET", &format!("/api/items/{item}/people"), None, None)
        .await;
    assert!(people.to_string().contains("李雷"), "{people}");
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_passkeys_and_github_are_mounted() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    for path in [
        "/api/connections",
        "/api/connections/adapters",
        "/api/passkeys",
    ] {
        let (s, v) = c.call("GET", path, None, None).await;
        assert_eq!(s, 200, "{path}: {v}");
    }
    let (_, adapters) = c.call("GET", "/api/connections/adapters", None, None).await;
    // the GitHub App connects through its manifest flow, so only the token form is listed
    assert!(adapters.to_string().contains("github_pat"), "{adapters}");
    // 接入: every registered adapter under its provider, no provider without one, no connection yet
    let (s, ig) = c
        .call("GET", "/api/connections/integrations", None, None)
        .await;
    assert_eq!(s, 200, "{ig}");
    let ps = ig["providers"].as_array().expect("providers");
    let ids: Vec<_> = ps.iter().filter_map(|p| p["id"].as_str()).collect();
    assert_eq!(ids, ["feishu", "github", "mail", "ext_ws", "ics"], "{ig}");
    let status = |id: &str| {
        ps.iter()
            .find(|p| p["id"] == id)
            .map(|p| p["status"].clone())
    };
    assert_eq!(status("feishu"), Some(json!("supported")));
    assert_eq!(status("mail"), Some(json!("supported")));
    assert!(ps.iter().all(|p| p.get("planned").is_none()), "{ig}");
    let feishu = &ps[0];
    let adapters: Vec<_> = feishu["adapters"]
        .as_array()
        .expect("adapters")
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    assert_eq!(adapters, ["feishu_app", "feishu_user"]);
    // each with what its channel side declares and whom it pairs with
    let user = &feishu["adapters"][1];
    assert_eq!(user["identity"], "self");
    assert_eq!(user["pairing"]["with"], json!(["feishu_app"]));
    assert_eq!(user["channel"]["mode"], "self");
    assert_eq!(user["channel"]["receive"], "poll");
    assert_eq!(
        user["channel"]["start"],
        json!([{"kind": "oauth"}, {"kind": "device"}])
    );
    let app = &feishu["adapters"][0];
    assert_eq!(app["channel"]["receive"], "long_connection");
    assert_eq!(app["channel"]["start"], json!([{"kind": "form"}]));
    assert_eq!(app["pairing"], Value::Null);
    // the external channel: you, through a channel service, made from its credential form
    let ext = ps.iter().find(|p| p["id"] == "ext_ws").expect("ext_ws");
    let side = &ext["adapters"][0];
    assert_eq!(side["id"], "ext_ws");
    assert_eq!(side["identity"], "self");
    assert_eq!(side["pairing"], Value::Null);
    assert_eq!(side["channel"]["mode"], "self");
    assert_eq!(side["channel"]["receive"], "long_connection");
    assert_eq!(side["channel"]["message_ids"], "none");
    assert_eq!(side["channel"]["start"], json!([{"kind": "form"}]));
    assert!(
        feishu["areas"]
            .to_string()
            .contains(r#"{"area":"minutes","state":"planned"}"#)
    );
    assert!(ps.iter().all(|p| p["connections"] == json!([])));
    assert!(
        ig["callback_urls"][0]
            .as_str()
            .is_some_and(|u| u.ends_with("/auth/connect/callback"))
    );
    let anon = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let get = |path: &str| anon.get(format!("{}{path}", hub.base)).send();
    // behind the login like every /api route
    assert_eq!(get("/api/connections").await.expect("get").status(), 401);
    // browser navigations: no session is a redirect with an error, not a 401
    for (path, to) in [
        (
            "/auth/connect/callback?code=x&state=y",
            "/#/settings/connections/accounts?error=",
        ),
        (
            "/api/github/app/manifest/callback?code=x&state=y",
            "/#/settings/connections/github?error=",
        ),
        (
            "/api/github/app/installed?installation_id=1",
            "/#/settings/connections/github?error=",
        ),
    ] {
        let r = get(path).await.expect("get");
        assert_eq!(r.status(), 302, "{path}");
        let loc = r
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(loc.starts_with(to), "{path}: {loc}");
    }
    // POST stays login-only
    let r = anon
        .post(format!("{}/api/github/app/manifest", hub.base))
        .json(&json!({}))
        .send()
        .await
        .expect("post");
    assert_eq!(r.status(), 401);
    // the auth routes next to the callback still answer
    assert_eq!(get("/auth/dev").await.expect("dev").status(), 302);
}

#[tokio::test(flavor = "multi_thread")]
async fn web_dir_is_read_per_request() {
    let home = tempfile::tempdir().expect("tmp");
    let web = home.path().join("steve/web");
    let current = web.join("current");
    let hub = start_in(home, &current, false).await;
    let http = reqwest::Client::new();
    let get = |path: &str| http.get(format!("{}{path}", hub.base)).send();
    let header = |r: &reqwest::Response, h: &str| {
        r.headers()
            .get(h)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let health = |v: Value| v["web_version"].as_str().map(str::to_string);

    // no web installed yet
    let r = get("/").await.expect("get");
    assert_eq!(
        (r.status().as_u16(), header(&r, "cache-control")),
        (503, "no-store".into())
    );
    assert_eq!(
        r.text().await.unwrap_or_default(),
        "Steve web is not installed"
    );
    let v: Value = get("/healthz")
        .await
        .expect("h")
        .json()
        .await
        .expect("json");
    assert_eq!(health(v), Some(String::new()));

    // a release: web/<ver> and the current link
    for (ver, js) in [("w1", "one"), ("w2", "two")] {
        let d = web.join(ver);
        std::fs::create_dir_all(d.join("assets")).expect("mkdir");
        std::fs::write(d.join("index.html"), format!("<html>{ver}</html>")).expect("w");
        std::fs::write(d.join(format!("assets/app-{ver}.js")), js).expect("w");
        std::fs::write(d.join("release.json"), format!(r#"{{"version":"{ver}"}}"#)).expect("w");
    }
    std::os::unix::fs::symlink(web.join("w1"), &current).expect("link");
    let r = get("/").await.expect("get");
    assert_eq!(
        (r.status().as_u16(), header(&r, "cache-control")),
        (200, "no-store".into())
    );
    assert_eq!(r.text().await.unwrap_or_default(), "<html>w1</html>");
    let r = get("/items/ST-1").await.expect("spa");
    assert_eq!(header(&r, "cache-control"), "no-store");
    assert_eq!(r.text().await.unwrap_or_default(), "<html>w1</html>");
    let r = get("/assets/app-w1.js").await.expect("asset");
    assert_eq!(
        (r.status().as_u16(), header(&r, "cache-control")),
        (200, "public, max-age=31536000, immutable".into())
    );
    assert_eq!(
        get("/release.json").await.expect("rel").status().as_u16(),
        404
    );
    let v: Value = get("/healthz")
        .await
        .expect("h")
        .json()
        .await
        .expect("json");
    assert_eq!(health(v), Some("w1".into()));

    // switched while the Hub runs (atomic rename of a new link, like release-lib.sh)
    let next = web.join("current.new");
    std::os::unix::fs::symlink(web.join("w2"), &next).expect("link");
    std::fs::rename(&next, &current).expect("switch");
    assert_eq!(
        get("/")
            .await
            .expect("get")
            .text()
            .await
            .unwrap_or_default(),
        "<html>w2</html>"
    );
    // a tab on the old build: its hashed asset is gone, and that is a 404, not index.html
    let r = get("/assets/app-w1.js").await.expect("gone");
    assert_eq!(r.status().as_u16(), 404);
    assert_eq!(r.text().await.unwrap_or_default(), "not found");
    let v: Value = get("/healthz")
        .await
        .expect("h")
        .json()
        .await
        .expect("json");
    assert_eq!(health(v), Some("w2".into()));
    let c = Client::login(&hub).await;
    let (_, me) = c.call("GET", "/api/me", None, None).await;
    assert_eq!(me["web_version"], "w2");
    let (_, st) = c.call("GET", "/api/shell", None, None).await;
    assert_eq!(st["web_version"], "w2");
}

/// Ownership: “我” owns Steve's bots and the Hub device once created, a new Bot is
/// owned by its creator, a 负责人 set over REST is undone through `/api/config/:id/undo`, and the
/// ownership tools are served over MCP.
#[tokio::test(flavor = "multi_thread")]
async fn ownership_routes_and_tools() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    let (s, me) = c.call("GET", "/api/me/contact", None, None).await;
    assert_eq!(s, 200, "{me}");
    let (s, v) = c.call("GET", "/api/stewards/bot/steve", None, None).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["stewards"][0]["person_id"], me["id"], "{v}");
    // the Hub device registers in the background at boot, before or after “我”
    let mut v = Value::Null;
    for _ in 0..100 {
        let (s, x) = c.call("GET", "/api/stewards/device/hub", None, None).await;
        v = x;
        if s == 200 && v["stewards"][0]["person_id"] == me["id"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(v["stewards"][0]["person_id"], me["id"], "{v}");

    let (s, bot) = c
        .call(
            "POST",
            "/api/bots",
            Some(json!({ "name": "值班", "harness": "claude-code" })),
            None,
        )
        .await;
    assert_eq!(s, 200, "{bot}");
    let bid = bot["id"].as_str().expect("bot id");
    let (_, v) = c
        .call("GET", &format!("/api/stewards/bot/{bid}"), None, None)
        .await;
    assert_eq!(v["stewards"][0]["person_id"], me["id"], "{v}");

    let (s, dup) = c
        .call("POST", &format!("/api/bots/{bid}/duplicate"), None, None)
        .await;
    assert_eq!(s, 200, "{dup}");
    let dup_id = dup["id"].as_str().expect("duplicate bot id");
    assert_eq!(dup["enabled"], false);
    let (_, v) = c
        .call("GET", &format!("/api/stewards/bot/{dup_id}"), None, None)
        .await;
    assert_eq!(v["stewards"][0]["person_id"], me["id"], "{v}");

    let (_, zhang) = c
        .call(
            "POST",
            "/api/contacts",
            Some(json!({ "name": "张三" })),
            None,
        )
        .await;
    let (s, v) = c
        .call(
            "PUT",
            &format!("/api/stewards/bot/{bid}"),
            Some(json!({ "person_id": zhang["id"] })),
            None,
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["stewards"][0]["person_name"], "张三");
    let (s, h) = c
        .call(
            "GET",
            &format!("/api/people/{}/holdings", zhang["id"].as_str().unwrap()),
            None,
            None,
        )
        .await;
    assert_eq!(
        (s, &h["responsible"][0]["object"]["object_id"]),
        (200, &json!(bid)),
        "{h}"
    );
    let undo = v["undo"].as_str().expect("undo");
    let (s, u) = c
        .call("POST", &format!("/api/config/{undo}/undo"), None, None)
        .await;
    assert_eq!(s, 200, "{u}");
    let (_, v) = c
        .call("GET", &format!("/api/stewards/bot/{bid}"), None, None)
        .await;
    assert_eq!(v["stewards"][0]["person_id"], me["id"], "{v}");
    let (s, v) = c.call("GET", "/api/stewards/unowned", None, None).await;
    assert_eq!(s, 200, "{v}");
    assert!(v["objects"].is_array(), "{v}");

    let mcp = agent_session(&hub, &c).await;
    let (s, list) = mcp(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).await;
    assert_eq!(s, 200, "{list}");
    assert!(
        !list.contains("steve_whois"),
        "not loaded by default: {list}"
    );
    let (_, list) = mcp(json!({"jsonrpc":"2.0", "id":3, "method":"tools/call", "params":{"name":"steve_tools_search", "arguments":{"resource":"contact"}}})).await;
    for t in ["steve_contacts", "steve_steward_propose"] {
        assert!(list.contains(t), "{t} missing: {list}");
    }
    let (s, out) = mcp(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "steve_contacts", "arguments": { "action": "whois", "query": "值班" } } })).await;
    assert_eq!(s, 200, "{out}");
    assert!(
        out.contains("Bot「值班」") && out.contains("负责人 (owner)"),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn conversation_preferences_and_pagination_are_wired() {
    let hub = start().await;
    let c = Client::login(&hub).await;
    fixtures::seed_conversation_preferences(&hub.home.path().join("steve/data/steve.sqlite3"))
        .unwrap();
    let path = "/api/conversations/chan%3Aspc_pref/preferences";
    let anon = reqwest::Client::new()
        .patch(format!("{}{path}", hub.base))
        .json(&json!({"closed": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(anon.status().as_u16(), 401);
    let (status, v) = c
        .call(
            "GET",
            "/api/conversations?q=preference&state=open&limit=50&offset=0",
            None,
            None,
        )
        .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["conversations"][0]["space"], "chan:spc_pref");
    assert_eq!(v["conversations"][0]["closed"], false);
    assert_eq!(
        (v["total"].clone(), v["has_more"].clone()),
        (json!(1), json!(false))
    );
    let (status, v) = c
        .call("PATCH", path, Some(json!({"closed": true})), None)
        .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["ok"], true);
    let (_, v) = c
        .call("GET", "/api/conversations?state=open&limit=50", None, None)
        .await;
    assert_eq!(v["conversations"], json!([]));
    let (_, v) = c
        .call(
            "GET",
            "/api/conversations?state=closed&limit=50",
            None,
            None,
        )
        .await;
    assert_eq!(v["conversations"][0]["closed"], true);
    assert_eq!(
        c.call("PATCH", path, Some(json!({"closed": false})), None)
            .await
            .0,
        200
    );
    // Closed state remains a strict boolean; malformed input is rejected by the HTTP extractor.
    assert_eq!(
        c.call("PATCH", path, Some(json!({"closed": "true"})), None)
            .await
            .0,
        422
    );
    assert_eq!(c.call("PATCH", path, Some(json!({})), None).await.0, 422);
    assert_eq!(
        c.call(
            "PATCH",
            "/api/conversations/chan%3Amissing/preferences",
            Some(json!({"closed": true})),
            None
        )
        .await
        .0,
        404
    );
    assert_eq!(
        c.call("GET", "/api/conversations?limit=201", None, None)
            .await
            .0,
        400
    );
    let (_, v) = c
        .call(
            "GET",
            "/api/conversations/chan%3Aspc_pref/messages",
            None,
            None,
        )
        .await;
    assert_eq!(v["messages"][0]["text"], "keep this history");

    // the record (#243): the space's channel messages, what is new, the read marker, the switcher
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    fixtures::seed_channel_record(&hub.home.path().join("steve/data/steve.sqlite3"), now).unwrap();
    let record = "/api/conversations/chan%3Aspc_pref/record";
    let (s, v) = c.call("GET", record, None, None).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["records"][0]["text"], "hello from the chat", "{v}");
    assert_eq!(v["records"][0]["handling"]["state"], "none", "{v}");
    assert_eq!(v["has_more"], false);
    assert_eq!(
        c.call("GET", &format!("{record}?limit=0"), None, None)
            .await
            .0,
        400
    );
    assert_eq!(
        c.call(
            "GET",
            "/api/conversations/chan%3Amissing/record",
            None,
            None
        )
        .await
        .0,
        404
    );
    let unread = |v: &Value| v["conversations"][0]["unread"].clone();
    let (_, v) = c
        .call("GET", "/api/conversations?limit=50", None, None)
        .await;
    assert_eq!(unread(&v), json!(1), "{v}");
    let read = "/api/conversations/chan%3Aspc_pref/read";
    let (s, v) = c.call("POST", read, Some(json!({"at": now})), None).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(c.call("POST", read, Some(json!({})), None).await.0, 422);
    let (_, v) = c
        .call("GET", "/api/conversations?limit=50", None, None)
        .await;
    assert_eq!(unread(&v), json!(0), "{v}");
    let (s, v) = c
        .call("GET", "/api/conversations/channels", None, None)
        .await;
    assert_eq!(s, 200, "{v}");
    assert!(v["channels"].is_array(), "{v}");
}

impl Client {
    /// `PUT` raw bytes; the status, the content type and the body.
    async fn put_bytes(&self, path: &str, body: Vec<u8>) -> (u16, Value) {
        let r = self
            .http
            .put(format!("{}{path}", self.base))
            .header("cookie", &self.cookie)
            .header("content-type", "application/octet-stream")
            .body(body)
            .send()
            .await
            .expect("send");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn contact_avatars_are_squared_stored_and_cleared() {
    use image::{ImageFormat, Rgb, RgbImage};
    let hub = start().await;
    let c = Client::login(&hub).await;
    let (_, me) = c.call("GET", "/api/me/contact", None, None).await;
    assert_eq!(me["avatar"], json!({}), "{me}");

    let wide = RgbImage::from_fn(900, 300, |x, _| {
        if (300..600).contains(&x) {
            Rgb([0, 200, 0])
        } else {
            Rgb([200, 0, 0])
        }
    });
    let mut png = Vec::new();
    wide.write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png)
        .unwrap();
    let (s, v) = c.put_bytes("/api/contacts/me/avatar", png.clone()).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["is_me"], true);
    let file = v["avatar"]["file"].as_str().expect("file id").to_string();
    assert!(file.starts_with("fil"), "{v}");

    // the stored picture is a 256px JPEG of the centre, served like any attachment
    let r = c
        .http
        .get(format!("{}/api/files/{file}", c.base))
        .header("cookie", &c.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(r.headers()["content-type"], "image/jpeg");
    let img = image::load_from_memory(&r.bytes().await.unwrap()).unwrap();
    assert_eq!((img.width(), img.height()), (256, 256));
    let mid = img.to_rgb8().get_pixel(128, 128).0;
    assert!(mid[1] > 150 && mid[0] < 80, "the centre: {mid:?}");
    // never the bytes in the contact's JSON
    let (_, me) = c.call("GET", "/api/me/contact", None, None).await;
    assert_eq!(me["avatar"], json!({ "file": file }));

    // other people get one the same way
    let (_, zs) = c
        .call(
            "POST",
            "/api/contacts",
            Some(json!({ "name": "张三" })),
            None,
        )
        .await;
    let zid = zs["id"].as_str().unwrap().to_string();
    let (s, v) = c
        .put_bytes(&format!("/api/contacts/{zid}/avatar"), png.clone())
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["avatar"]["file"], json!(file), "same bytes, same file");
    let (_, list) = c.call("GET", "/api/contacts", None, None).await;
    let z = list
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == json!(zid))
        .unwrap();
    assert_eq!(z["avatar"]["file"], json!(file), "the list carries it too");

    // only PNG, JPEG and WebP; a broken picture; a contact that is not there; too large
    let (s, v) = c
        .put_bytes(
            "/api/contacts/me/avatar",
            b"GIF89a\x01\x00\x01\x00".to_vec(),
        )
        .await;
    assert_eq!(s, 415, "{v}");
    let (s, _) = c
        .put_bytes("/api/contacts/me/avatar", b"<svg onload=alert(1)>".to_vec())
        .await;
    assert_eq!(s, 415);
    let (s, _) = c
        .put_bytes("/api/contacts/me/avatar", png[..40].to_vec())
        .await;
    assert_eq!(s, 400);
    let (s, _) = c
        .put_bytes("/api/contacts/ct_nope/avatar", png.clone())
        .await;
    assert_eq!(s, 404);
    let (s, _) = c
        .put_bytes("/api/contacts/me/avatar", vec![0x89; 11 * 1024 * 1024])
        .await;
    assert_eq!(s, 413);

    // back to initials
    let (s, v) = c
        .call("DELETE", "/api/contacts/me/avatar", None, None)
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["avatar"], json!({}));
    let (_, z) = c
        .call("GET", &format!("/api/contacts/{zid}"), None, None)
        .await;
    assert_eq!(z["avatar"]["file"], json!(file), "only 我's went");
}

/// The real Hub endpoint discovers a plugin once, checks its schema, proxies calls, and lists
/// per-Bot pins. No external services or model backend are used.
#[tokio::test(flavor = "multi_thread")]
async fn tools_are_searched_validated_proxied_and_pinned_through_the_hub() {
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    #[derive(Clone, Default)]
    struct Counts {
        initialized: Arc<AtomicUsize>,
        called: Arc<AtomicUsize>,
    }
    async fn remote(
        State(count): State<Counts>,
        headers: HeaderMap,
        Json(msg): Json<Value>,
    ) -> axum::response::Response {
        assert_eq!(headers.get("x-plugin-key").unwrap(), "plugin-secret");
        if msg["method"] != "initialize" {
            assert_eq!(headers.get("mcp-session-id").unwrap(), "plugin-session");
        }
        let result = match msg["method"].as_str().unwrap() {
            "initialize" => {
                count.initialized.fetch_add(1, Ordering::SeqCst);
                json!({"protocolVersion":"2025-06-18", "capabilities":{"tools":{}}, "serverInfo":{"name":"fixture", "version":"1"}})
            }
            "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
            "tools/list" => json!({"tools":[{
                "name":"echo", "description":"Echo an item reference.",
                "inputSchema":{"type":"object", "$defs":{"id":{"type":"string", "pattern":"^ST-[0-9]+$"}},
                    "properties":{"id":{"$ref":"#/$defs/id"}}, "required":["id"], "additionalProperties":false},
                "annotations":{"readOnlyHint":true, "idempotentHint":true}
            }]}),
            "tools/call" => {
                count.called.fetch_add(1, Ordering::SeqCst);
                json!({"content":[{"type":"text", "text":msg["params"]["arguments"]["id"]}]})
            }
            other => panic!("unexpected MCP method {other}"),
        };
        (
            [("mcp-session-id", "plugin-session")],
            Json(json!({"jsonrpc":"2.0", "id":msg["id"], "result":result})),
        )
            .into_response()
    }
    let counts = Counts::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app = Router::new()
        .route("/mcp", post(remote))
        .with_state(counts.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let hub = start().await;
    let c = Client::login(&hub).await;
    assert_eq!(c.call("POST", "/api/vault/init", None, None).await.0, 200);
    let (code, plugin) = c.call("POST", "/api/capabilities/mcp-servers", Some(json!({
        "name":"fixture", "transport":"http", "url":url,
        "headers":[{"name":"x-plugin-key", "value":"plugin-secret", "secret":true}], "bot":"steve"
    })), None).await;
    assert_eq!(code, 200, "{plugin}");
    let id = plugin["id"].as_str().unwrap();
    let mcp = agent_session(&hub, &c).await;
    let rpc = |name: &str, args: Value| json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":name, "arguments":args}});
    let (_, list) = mcp(json!({"jsonrpc":"2.0", "id":2, "method":"tools/list"})).await;
    let list: Value = serde_json::from_str(&list).unwrap();
    assert_eq!(
        list["result"]["tools"].as_array().unwrap().len(),
        9,
        "{list}"
    );
    let (_, result) = mcp(rpc(
        "steve_tools_search",
        json!({"query":"echo", "source":"fixture", "kind":"read"}),
    ))
    .await;
    let result: Value = serde_json::from_str(&result).unwrap();
    assert_ne!(result["result"]["isError"], true, "{result}");
    let search: Value =
        serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(search["tools"][0]["name"], "fixture__echo", "{search}");
    assert_eq!(search["tools"][0]["annotations"]["idempotentHint"], true);
    for args in [json!({"id":"bad"}), json!({"id":"ST-1", "extra":true})] {
        let (_, out) = mcp(rpc(
            "steve_tool_call",
            json!({"name":"fixture__echo", "arguments":args}),
        ))
        .await;
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["result"]["isError"],
            true,
            "{out}"
        );
    }
    assert_eq!(
        counts.called.load(Ordering::SeqCst),
        0,
        "invalid arguments never reach the server"
    );
    let (_, out) = mcp(rpc(
        "steve_tool_call",
        json!({"name":"fixture__echo", "arguments":{"id":"ST-7"}}),
    ))
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["result"]["content"][0]["text"],
        "ST-7",
        "{out}"
    );
    let pin = "/api/bots/steve/tool-pins/tool/fixture__echo";
    assert_eq!(c.call("PUT", pin, None, None).await.0, 200);
    let (_, list) = mcp(json!({"jsonrpc":"2.0", "id":3, "method":"tools/list"})).await;
    let list: Value = serde_json::from_str(&list).unwrap();
    assert_eq!(
        list["result"]["tools"].as_array().unwrap().len(),
        10,
        "{list}"
    );
    let (_, out) = mcp(rpc("fixture__echo", json!({"id":"ST-8"}))).await;
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["result"]["content"][0]["text"],
        "ST-8"
    );
    assert_eq!(
        counts.initialized.load(Ordering::SeqCst),
        1,
        "one shared MCP connection, not one per call"
    );
    assert_eq!(counts.called.load(Ordering::SeqCst), 2);
    // Wait only for the asynchronous usage accounting, not a model or external service.
    let mut usage = Value::Null;
    for _ in 0..100 {
        usage = c.call("GET", "/api/bots/steve/tools", None, None).await.1;
        if usage["usage"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u["tool"] == "fixture__echo" && u["called"] == 2)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let row = usage["usage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["tool"] == "fixture__echo")
        .unwrap();
    assert_eq!(row["searched"], 1, "{usage}");
    assert_eq!(row["called"], 2, "{usage}");
    c.call(
        "PUT",
        &format!("/api/bots/steve/capabilities/mcp/{id}"),
        Some(json!({"enabled":false})),
        None,
    )
    .await;
    let (_, out) = mcp(rpc(
        "steve_tool_call",
        json!({"name":"fixture__echo", "arguments":{"id":"ST-9"}}),
    ))
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["result"]["isError"],
        true
    );
    assert_eq!(
        counts.called.load(Ordering::SeqCst),
        2,
        "disabling revokes calls, even with a cached catalog and pin"
    );
    c.call(
        "PUT",
        &format!("/api/bots/steve/capabilities/mcp/{id}"),
        Some(json!({"enabled":true})),
        None,
    )
    .await;
    c.call("DELETE", pin, None, None).await;
    let (_, list) = mcp(json!({"jsonrpc":"2.0", "id":4, "method":"tools/list"})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&list).unwrap()["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        9
    );
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn github_tools_are_listed_for_github_project_sessions() {
    let hub = start().await;
    let c = Client::login(&hub).await;

    // Session whose item has no project keeps only the 9 core tools.
    let plain_mcp = agent_session(&hub, &c).await;
    let (s, plain_list) =
        plain_mcp(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await;
    assert_eq!(s, 200, "{plain_list}");
    let plain_tools = serde_json::from_str::<Value>(&plain_list).unwrap()["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(plain_tools.len(), 9);
    assert!(plain_tools.iter().all(|t| {
        t["name"] != "steve_github_read"
            && t["name"] != "steve_github_open_pr"
            && t["name"] != "steve_github_merge_pr"
            && t["name"] != "steve_github_open_issue"
    }));

    // Seed a Git project linked to an enabled GitHub repo, an item on it, and a session token.
    let (s, me) = c.call("GET", "/api/me", None, None).await;
    assert_eq!(s, 200, "{me}");
    let me_id = me["user"]["id"].as_str().expect("user id");
    let me_party = me["user"]["party_id"].as_str().expect("party id");

    let db = hub.home.path().join("steve/data/steve.sqlite3");
    let conn_id = steve_store::testkit::hub::wiring::seed_wired_connection(
        &db,
        me_id,
        me_party,
        "github_app",
        "github",
        "owner",
    )
    .unwrap();
    let store = steve_store::Store::open(db, steve_store::NoPublisher).unwrap();
    let ws = steve_store::WS;
    let prj = store
        .projects()
        .create(
            ws,
            &steve_store::NewProject {
                name: "steve".into(),
                device_id: "hub".into(),
                path: "/tmp/steve".into(),
                kind: "git".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let kind_tag = store.tags().kinds(ws).unwrap().remove(0).id;
    let gh_item = store
        .items()
        .create(
            ws,
            &steve_store::NewItem {
                title: "gh".into(),
                goal: "gh".into(),
                bot_id: "steve".into(),
                project_id: Some(prj.id.clone()),
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![kind_tag],
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap()
        .unwrap();
    store
        .write(|w| {
            steve_store::github::insert_repo(
                w,
                &steve_store::github::RepoRow {
                    id: "ghr_mod".into(),
                    workspace_id: ws.into(),
                    connection_id: conn_id.clone(),
                    gh_id: 909,
                    owner: "acme".into(),
                    name: "steve".into(),
                    full_name: "acme/steve".into(),
                    default_branch: "main".into(),
                    private: false,
                    project_id: Some(prj.id.clone()),
                    ingest: "app".into(),
                    hook_id: None,
                    last_delivery: None,
                    poll_state: json!({}),
                    settings: json!({}),
                    enabled: true,
                    revision: 1,
                    created: 1,
                    updated: 1,
                },
            )
        })
        .unwrap();
    store
        .sessions()
        .create(&steve_store::NewSession {
            workspace_id: ws.into(),
            item_id: Some(gh_item.id),
            bot_id: Some("steve".into()),
            harness: "claude-code".into(),
            token: "gh-test-token".into(),
            ..Default::default()
        })
        .unwrap();

    let list_tools = || async {
        let resp = c
            .http
            .post(format!("{}/mcp", c.base))
            .header("authorization", "Bearer gh-test-token")
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
            .send()
            .await
            .expect("mcp");
        assert_eq!(resp.status().as_u16(), 200);
        let body = resp.text().await.unwrap();
        serde_json::from_str::<Value>(&body).unwrap()["result"]["tools"]
            .as_array()
            .unwrap()
            .clone()
    };

    let gh_tools = list_tools().await;
    assert!(
        gh_tools.iter().any(|t| t["name"] == "steve_github_read"),
        "expected steve_github_read in {gh_tools:?}"
    );
    assert!(
        gh_tools.iter().any(|t| t["name"] == "steve_github_open_pr"),
        "expected steve_github_open_pr in {gh_tools:?}"
    );
    assert!(
        gh_tools
            .iter()
            .any(|t| t["name"] == "steve_github_merge_pr"),
        "expected steve_github_merge_pr in {gh_tools:?}"
    );
    assert!(
        gh_tools
            .iter()
            .any(|t| t["name"] == "steve_github_open_issue"),
        "expected steve_github_open_issue in {gh_tools:?}"
    );
    assert!(
        gh_tools.iter().all(|t| t["name"] != "steve_github_comment"),
        "write comment tool should stay out of default list: {gh_tools:?}"
    );

    // Archiving the project hides GitHub tools even when gh_repos.enabled is still true.
    store
        .projects()
        .patch(
            &prj.id,
            &steve_store::ProjectPatch {
                archived: Some(true),
                ..Default::default()
            },
            me_id,
        )
        .unwrap();
    let archived_tools = list_tools().await;
    assert!(
        archived_tools.iter().all(|t| {
            t["name"] != "steve_github_read"
                && t["name"] != "steve_github_open_pr"
                && t["name"] != "steve_github_merge_pr"
                && t["name"] != "steve_github_open_issue"
        }),
        "archived project must not expose GitHub tools: {archived_tools:?}"
    );

    // Restoring the project brings them back; revoking the connection hides them again.
    store
        .projects()
        .patch(
            &prj.id,
            &steve_store::ProjectPatch {
                archived: Some(false),
                ..Default::default()
            },
            me_id,
        )
        .unwrap();
    let restored_tools = list_tools().await;
    assert!(
        restored_tools
            .iter()
            .any(|t| t["name"] == "steve_github_read")
            && restored_tools
                .iter()
                .any(|t| t["name"] == "steve_github_open_pr")
            && restored_tools
                .iter()
                .any(|t| t["name"] == "steve_github_merge_pr")
            && restored_tools
                .iter()
                .any(|t| t["name"] == "steve_github_open_issue"),
        "restored active project should re-expose GitHub tools: {restored_tools:?}"
    );

    steve_store::github::fixtures::Seed::UpdateConnectionsStatus
        .write(&store, &[&"revoked", &conn_id])
        .unwrap();
    let revoked_tools = list_tools().await;
    assert!(
        revoked_tools.iter().all(|t| {
            t["name"] != "steve_github_read"
                && t["name"] != "steve_github_open_pr"
                && t["name"] != "steve_github_merge_pr"
                && t["name"] != "steve_github_open_issue"
        }),
        "revoked connection must not expose GitHub tools: {revoked_tools:?}"
    );
}
