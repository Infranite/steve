//! Device facts and configuration against the real isolated HTTP service.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_store::Store;

#[path = "support/local_node.rs"]
mod local_node;

struct Env {
    _home: tempfile::TempDir,
    _local_node: Option<local_node::AttachedLocalNode>,
    db: PathBuf,
    base: String,
    http: reqwest::Client,
    owner_cookie: String,
}

impl Env {
    fn store(&self) -> Store {
        Store::open(&self.db, steve_store::FnPublisher(|_| {})).expect("store")
    }

    async fn get(&self, path: &str, cookie: Option<&str>, ws: Option<&str>) -> (u16, Value) {
        let mut req = self.http.get(format!("{}{path}", self.base));
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        if let Some(w) = ws {
            req = req.header("x-steve-ws", w);
        }
        let r = req.send().await.expect("request");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn put(&self, path: &str, cookie: Option<&str>, body: Value) -> (u16, Value) {
        let mut req = self.http.put(format!("{}{path}", self.base)).json(&body);
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        let r = req.send().await.expect("request");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn post(&self, path: &str, cookie: Option<&str>, body: Value) -> (u16, Value) {
        let mut req = self.http.post(format!("{}{path}", self.base)).json(&body);
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        let r = req.send().await.expect("request");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
}

async fn start(local: bool) -> Env {
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path().to_path_buf();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    assert_ne!(port, 8440);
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
        ("STEVE_NO_RESUME", "1".into()),
        ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
        ("STEVE_MODELS_FAST", "claude-haiku-5-5".into()),
        ("STEVE_MODELS_SMART", "claude-sonnet-5-5".into()),
        ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
        ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
    ] {
        vars.insert(k.into(), v);
    }
    if local {
        vars.insert("STEVE_LOCAL_NODE_PORT".into(), "0".into());
        vars.remove("STEVE_NO_RESUME");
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
        .with_node(w.node.clone())
        .with_nodes(w.nodes.clone())
        .with_workspaces(Some(w.workspaces.clone()))
        .with_modules(w.modules)
        .with_oidc(w.oidc.clone());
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
    let owner_cookie = r
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("steve_session="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string())
        .expect("owner session cookie");
    let store = Store::open(cfg.db_path(), steve_store::FnPublisher(|_| {})).expect("store");
    assert!(store.access().owner().unwrap().is_some());
    Env {
        _home: home,
        _local_node: local_node,
        db: cfg.db_path(),
        base,
        http,
        owner_cookie,
    }
}

async fn patch(e: &Env, cookie: &str, body: Value) -> (u16, Value) {
    let r = e
        .http
        .patch(format!("{}/api/devices/hub", e.base))
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn harness_reports_require_login_and_an_inert_copy_stays_offline() {
    let e = start(false).await;
    let (status, _) = e.get("/api/node-harnesses", None, None).await;
    assert_eq!(status, 401);
    let (status, report) = e
        .get("/api/node-harnesses", Some(&e.owner_cookie), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(report["nodes"]["local"]["state"], "offline");
    assert!(report["nodes"]["local"]["checked_at"].is_null());
    let (status, report) = e
        .get(
            "/api/node-harnesses/local?fresh=1",
            Some(&e.owner_cookie),
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(report["report"]["state"], "offline");
    assert!(report["report"]["harnesses"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn device_config_requires_owner_revision_and_returns_committed_receipt() {
    let e = start(true).await;
    let d = ready(&e).await;
    assert_eq!(d["id"], "hub");
    assert_eq!(d["node_id"], "local");
    assert_eq!(d["can_configure"], true);
    assert_eq!(d["eligibility"]["state"], "unknown");
    assert!(d["occupancy"].is_null());
    let revision = d["revision"].as_i64().unwrap();
    for revision in [Value::Null, json!(-1), json!(0.5)] {
        let (code, error) = patch(
            &e,
            &e.owner_cookie,
            json!({"revision":revision,"status":"paused"}),
        )
        .await;
        assert_eq!(code, 400);
        assert_eq!(
            error["error"],
            "device_revision_required_refresh_or_upgrade"
        );
    }
    let (code, error) = patch(&e, &e.owner_cookie, json!({"status":"paused"})).await;
    assert_eq!(code, 400);
    assert_eq!(
        error["error"],
        "device_revision_required_refresh_or_upgrade"
    );
    let (status, receipt) = patch(
        &e,
        &e.owner_cookie,
        json!({"revision":revision,"status":"paused","max_sessions":2}),
    )
    .await;
    assert_eq!(status, 200, "{receipt}");
    assert_eq!(receipt["device"]["revision"], revision + 1);
    assert_eq!(receipt["device"]["status"], "paused");
    assert_eq!(
        patch(
            &e,
            &e.owner_cookie,
            json!({"revision":revision,"max_sessions":3})
        )
        .await
        .0,
        409
    );
    assert_eq!(
        patch(
            &e,
            &e.owner_cookie,
            json!({"revision":revision+1,"max_sessions":0})
        )
        .await
        .0,
        400
    );
    assert_eq!(e.store().devices().list().unwrap()[0].max_sessions, 2);
    let store = e.store();
    let member = store
        .users()
        .create("member-sub", "Member", None, "member")
        .unwrap();
    store
        .auth_sessions()
        .create(&member, "device-member-token", 86400000)
        .unwrap();
    let cookie = "steve_session=device-member-token";
    assert_eq!(
        patch(&e, &cookie, json!({"revision":revision+1,"max_sessions":3}))
            .await
            .0,
        403
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn device_role_or_name_never_establishes_local_binding_on_a_diagnostic_hub() {
    let e = start(false).await;
    let d = wait_hub_device(&e, "hub device registration in /api/devices", |_| true).await;
    assert_eq!(d["id"], "hub");
    assert!(d["node_id"].is_null());
    assert!(d["connected"].is_null());
    assert_eq!(d["can_configure"], false);
    assert_eq!(d["config_reason"], "unmapped");
    assert_eq!(
        patch(&e, &e.owner_cookie, json!({"revision":0,"max_sessions":3}))
            .await
            .0,
        409
    );
}

async fn wait_hub_device(e: &Env, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
    let observed = Arc::new(std::sync::Mutex::new(None));
    let matched = Arc::new(std::sync::Mutex::new(None));
    let observed_diag = observed.clone();
    let diagnostic = steve_runtime::testkit::on_timeout(|| async move {
        let last = observed_diag.lock().unwrap().clone();
        format!("{what}; last={last:?}")
    });
    steve_runtime::testkit::eventually(diagnostic, || async {
        let (status, list) = e.get("/api/devices", Some(&e.owner_cookie), None).await;
        *observed.lock().unwrap() = Some((status, list.clone()));
        if status != 200 {
            return false;
        }
        let found = list["devices"]
            .as_array()
            .and_then(|arr| arr.iter().find(|d| d["id"] == "hub" && matches(d)))
            .cloned();
        if let Some(d) = found {
            *matched.lock().unwrap() = Some(d);
            true
        } else {
            false
        }
    })
    .await;
    let device = matched.lock().unwrap().clone().expect("matched hub device");
    device
}

async fn ready(e: &Env) -> Value {
    wait_hub_device(e, "local node connection in /api/devices", |d| {
        d["connected"] == true
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn revoked_owner_waiting_for_sqlite_writer_cannot_patch_any_device_field() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let e = start(true).await;
    ready(&e).await;
    let owner = e.store().access().owner().unwrap().unwrap().id;
    // Each field independently, twice: status/name must not bypass max_sessions protection.
    for field in ["status", "name", "max_sessions"]
        .into_iter()
        .cycle()
        .take(6)
    {
        let (_, before) = e.get("/api/devices", Some(&e.owner_cookie), None).await;
        let before = before["devices"][0].clone();
        let mut body = json!({"revision":before["revision"]});
        body[field] = match field {
            "status" => json!("paused"),
            "name" => json!("Revoked write"),
            _ => json!(32),
        };
        let body = body.to_string();
        let revocation =
            steve_store::testkit::hub::api::PendingOwnerRevocation::begin(&e.db, &owner).unwrap();
        let addr = e.base.strip_prefix("http://").unwrap();
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(format!("PATCH /api/devices/hub HTTP/1.1\r\nHost: {addr}\r\nCookie: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n", e.owner_cookie, body.len()).as_bytes()).await.unwrap();
        // Hyper only emits 100 Continue when the handler polls Bytes. require_user and
        // the Ctx parts extractor have therefore already read the still-committed owner.
        let mut interim = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !interim.ends_with(b"\r\n\r\n") {
                interim.push(stream.read_u8().await.unwrap());
            }
        })
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(interim).unwrap(),
            "HTTP/1.1 100 Continue\r\n\r\n"
        );
        stream.write_all(body.as_bytes()).await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), stream.read_u8())
                .await
                .is_err(),
            "must wait for writer"
        );
        revocation.commit().unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stream.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(response.starts_with("HTTP/1.1 403"), "{field}: {response}");
        let (_, after) = e.get("/api/devices", Some(&e.owner_cookie), None).await;
        let after = &after["devices"][0];
        for key in ["revision", "status", "name", "max_sessions"] {
            assert_eq!(after[key], before[key], "{field}: {key}");
        }
        assert_eq!(after["can_configure"], false);
        steve_store::testkit::hub::api::restore_owner(&e.db, &owner).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn full_range_roundtrip_pause_resume_validation_and_concurrent_cas() {
    let e = start(true).await;
    let mut d = ready(&e).await;
    // Persisted 32 is a supported existing installation, not a value to clamp on read/save.
    steve_store::testkit::hub::hub_fixtures::set_devices_max_sessions_32(&e.store()).unwrap();
    d["max_sessions"] = json!(32);
    for (status, limit) in [
        ("paused", 32),
        ("active", 32),
        ("active", 256),
        ("active", 32),
    ] {
        let (code, r) = patch(
            &e,
            &e.owner_cookie,
            json!({"revision":d["revision"],"status":status,"max_sessions":limit}),
        )
        .await;
        assert_eq!(code, 200, "{r}");
        assert_eq!(r["device"]["max_sessions"], limit);
        assert_eq!(r["device"]["can_configure"], true);
        let (_, read) = e.get("/api/devices", Some(&e.owner_cookie), None).await;
        assert_eq!(read["devices"][0]["revision"], r["device"]["revision"]);
        assert_eq!(read["devices"][0]["max_sessions"], limit);
        assert_eq!(read["devices"][0]["status"], status);
        d = r["device"].clone();
    }
    for limit in [json!(0), json!(257), json!(1.5)] {
        assert_eq!(patch(&e,&e.owner_cookie,json!({"revision":d["revision"],"status":"paused","name":"Invalid","max_sessions":limit})).await.0,400);
        let persisted = e.store().devices().list().unwrap().remove(0);
        assert_eq!(persisted.revision, d["revision"].as_i64().unwrap());
        assert_eq!(persisted.max_sessions, 32);
        assert_ne!(persisted.name, "Invalid");
        assert_eq!(persisted.status, "active");
    }
    assert_eq!(
        patch(&e, &e.owner_cookie, json!({"status":"paused"}))
            .await
            .0,
        400
    );
    assert_eq!(
        patch(&e, &e.owner_cookie, json!({"revision":0,"max_sessions":32}))
            .await
            .0,
        409
    );
    let (a, b) = tokio::join!(
        patch(
            &e,
            &e.owner_cookie,
            json!({"revision":d["revision"],"max_sessions":32})
        ),
        patch(
            &e,
            &e.owner_cookie,
            json!({"revision":d["revision"],"max_sessions":256})
        )
    );
    let mut codes = [a.0, b.0];
    codes.sort();
    assert_eq!(codes, [200, 409]);
    let persisted = e.store().devices().list().unwrap().remove(0);
    assert_eq!(persisted.revision, d["revision"].as_i64().unwrap() + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn node_experience_redesign_apis_enforce_owner_and_state_contracts() {
    // 1. Inert off_router mounts explicit routes without panicking on dispatch routes,
    //    and enforces admin privilege on /nodes/maintenance-log.
    let off = start(false).await;
    let off_store = off.store();
    let off_member = off_store
        .users()
        .create("off-member-754", "Off Member", None, "member")
        .unwrap();
    off_store
        .auth_sessions()
        .create(&off_member, "off-member-754-tok", 86_400_000)
        .unwrap();
    let off_member_cookie = "steve_session=off-member-754-tok";
    let (s, _) = off
        .get("/api/nodes/maintenance-log", Some(off_member_cookie), None)
        .await;
    assert_eq!(s, 403);
    let (s, nodes_off) = off.get("/api/nodes", Some(&off.owner_cookie), None).await;
    assert_eq!(s, 200);
    assert_eq!(nodes_off, json!({ "nodes": [], "off": true }));
    let (s, log_off) = off
        .get("/api/nodes/maintenance-log", Some(&off.owner_cookie), None)
        .await;
    assert_eq!(s, 200);
    assert_eq!(log_off, json!({ "entries": [] }));
    let (s, _) = off
        .post(
            "/api/nodes/n1/policy-requests",
            Some(&off.owner_cookie),
            json!({}),
        )
        .await;
    assert_eq!(s, 409);

    // 2. Live local node covers harness state, maintenance log, auto-archive, dispatch, & binding.
    let e = start(true).await;
    let d = ready(&e).await;
    let store = e.store();
    let member = store
        .users()
        .create("member-754-sub", "Member 754", None, "member")
        .unwrap();
    store
        .auth_sessions()
        .create(&member, "member-754-tok", 86_400_000)
        .unwrap();
    let member_cookie = "steve_session=member-754-tok";

    // Probe harnesses first so `claude-code` appears in the cached view.
    let (s, probe_res) = e
        .get(
            "/api/node-harnesses/local?fresh=1",
            Some(&e.owner_cookie),
            None,
        )
        .await;
    assert_eq!(s, 200, "{probe_res}");

    // PUT /api/node-harnesses/{id}/{harness}/state: validation, unknown node, member 403, owner disabled -> enabled -> auto.
    let (s, _) = e
        .put(
            "/api/node-harnesses/local/bad%20tool/state",
            Some(&e.owner_cookie),
            json!({ "state": "disabled" }),
        )
        .await;
    assert_eq!(s, 400);
    assert!(
        store
            .read(|r| steve_store::nodes::list_harness_overrides(r, "local"))
            .unwrap()
            .is_empty()
    );
    let (s, _) = e
        .put(
            "/api/node-harnesses/node_missing_754/claude-code/state",
            Some(&e.owner_cookie),
            json!({ "state": "disabled" }),
        )
        .await;
    assert_eq!(s, 403);
    assert!(
        store
            .read(|r| steve_store::nodes::list_harness_overrides(r, "node_missing_754"))
            .unwrap()
            .is_empty()
    );
    let (s, _) = e
        .put(
            "/api/node-harnesses/local/claude-code/state",
            Some(member_cookie),
            json!({ "state": "disabled" }),
        )
        .await;
    assert_eq!(s, 403);
    let (s, dis_res) = e
        .put(
            "/api/node-harnesses/local/claude-code/state",
            Some(&e.owner_cookie),
            json!({ "state": "disabled" }),
        )
        .await;
    assert_eq!(s, 200, "{dis_res}");
    if let Some(claude) = dis_res["report"]["harnesses"]
        .as_array()
        .and_then(|hs| hs.iter().find(|h| h["id"] == "claude-code"))
    {
        assert_eq!(claude["takeover"], "disabled");
        assert_eq!(claude["override_state"], "disabled");
        assert!(claude["disabled_undo_until"].as_i64().is_some());
    }
    let (s, en_res) = e
        .put(
            "/api/node-harnesses/local/claude-code/state",
            Some(&e.owner_cookie),
            json!({ "state": "enabled" }),
        )
        .await;
    assert_eq!(s, 200, "{en_res}");
    if let Some(claude) = en_res["report"]["harnesses"]
        .as_array()
        .and_then(|hs| hs.iter().find(|h| h["id"] == "claude-code"))
    {
        assert_eq!(claude["takeover"], "managed");
        assert_eq!(claude["override_state"], "enabled");
        assert!(claude["disabled_undo_until"].is_null());
    }
    let (s, auto_res) = e
        .put(
            "/api/node-harnesses/local/claude-code/state",
            Some(&e.owner_cookie),
            json!({ "state": "auto" }),
        )
        .await;
    assert_eq!(s, 200, "{auto_res}");

    // GET /api/nodes/maintenance-log: member 403, owner 200 with recorded harness actions.
    let (s, _) = e
        .get("/api/nodes/maintenance-log", Some(member_cookie), None)
        .await;
    assert_eq!(s, 403);
    let (s, log_res) = e
        .get("/api/nodes/maintenance-log", Some(&e.owner_cookie), None)
        .await;
    assert_eq!(s, 200, "{log_res}");
    let entries = log_res["entries"].as_array().unwrap();
    for action in ["disable", "enable", "auto_state"] {
        assert!(
            entries
                .iter()
                .any(|row| row["category"] == "harness" && row["action"] == action),
            "expected {action} in maintenance log: {log_res}"
        );
    }

    // Seed a revoked never-seen remote node and check GET /api/nodes?include_archived=1.
    let owner_id = store.access().owner().unwrap().unwrap().id;
    store
        .write(|tx| {
            let now_ms = 1_700_000_000_000;
            steve_store::nodes::create_pairing_as(
                tx,
                "ghost-code-hash",
                &owner_id,
                now_ms,
                now_ms + 600_000,
                true,
            )?;
            let pubkey = [7u8; 32];
            let claimed = steve_store::nodes::claim_pairing(
                tx,
                "ghost-code-hash",
                &steve_store::nodes::NewNode {
                    node_id: "node_ghost_754",
                    name: "Ghost Node",
                    pubkey: &pubkey,
                    fingerprint: "fp_ghost",
                },
                now_ms,
            )?;
            assert!(claimed.is_some());
            assert!(steve_store::nodes::revoke(
                tx,
                "node_ghost_754",
                &owner_id,
                now_ms + 1
            )?);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let (s, def_nodes) = e.get("/api/nodes", Some(&e.owner_cookie), None).await;
    assert_eq!(s, 200, "{def_nodes}");
    assert_eq!(def_nodes["archived_count"], 1);
    assert!(
        !def_nodes["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["node_id"] == "node_ghost_754")
    );
    let (s, all_nodes) = e
        .get("/api/nodes?include_archived=1", Some(&e.owner_cookie), None)
        .await;
    assert_eq!(s, 200, "{all_nodes}");
    let ghost = all_nodes["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == "node_ghost_754")
        .expect("include_archived=1 returns revoked never-seen node");
    assert_eq!(ghost["auto_archived"], true);

    // Seed specialist bot, test dispatch & local pause via devices.status, and bot binding APIs.
    let bot = store
        .bots()
        .create(
            steve_store::WS,
            &steve_store::NewBot {
                name: "Bot Alpha".into(),
                harness: "claude-code".into(),
                enabled: Some(true),
                ..Default::default()
            },
            &owner_id,
        )
        .unwrap()
        .unwrap();
    store
        .write(|tx| {
            steve_store::bot_admin::set_bindings(
                tx,
                steve_store::WS,
                &bot.id,
                &["local".to_string()],
            )
        })
        .unwrap();

    // Pause Hub local device (`devices.status = "paused"`) -> local dispatch must report `paused`.
    let (s, paused_dev) = patch(
        &e,
        &e.owner_cookie,
        json!({ "revision": d["revision"], "status": "paused" }),
    )
    .await;
    assert_eq!(s, 200, "{paused_dev}");
    let (s, disp) = e
        .get("/api/nodes/local/dispatch", Some(&e.owner_cookie), None)
        .await;
    assert_eq!(s, 200, "{disp}");
    let row = disp["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["bot_id"] == bot.id)
        .expect("specialist bot in dispatch view");
    assert_eq!(row["eligible"], false);
    assert_eq!(row["reason_code"], "paused");
    assert_eq!(row["action_kind"], "resume_node");
    assert_eq!(row["bound"], true);

    // Binding API: member -> 403; ineligible bind while paused -> 409; unbind -> 200 + log.
    let (s, _) = e
        .put(
            &format!("/api/nodes/local/bots/{}", bot.id),
            Some(member_cookie),
            json!({ "bound": false }),
        )
        .await;
    assert_eq!(s, 403);
    let (s, _) = e
        .put(
            &format!("/api/nodes/local/bots/{}", bot.id),
            Some(&e.owner_cookie),
            json!({ "bound": true }),
        )
        .await;
    assert_eq!(s, 409);
    let (s, unbound) = e
        .put(
            &format!("/api/nodes/local/bots/{}", bot.id),
            Some(&e.owner_cookie),
            json!({ "bound": false }),
        )
        .await;
    assert_eq!(s, 200, "{unbound}");
    let urow = unbound["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["bot_id"] == bot.id)
        .unwrap();
    assert_eq!(urow["bound"], false);

    let (s, log_after) = e
        .get(
            "/api/nodes/maintenance-log?node_id=local",
            Some(&e.owner_cookie),
            None,
        )
        .await;
    assert_eq!(s, 200, "{log_after}");
    assert!(
        log_after["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["category"] == "dispatch" && row["action"] == "unbind_bot"),
        "expected unbind_bot in maintenance log: {log_after}"
    );

    // Cross-member isolation on GET /api/nodes/{id}/dispatch and unbinding paused/unauthorized remote Node.
    let owner_remote = "node_owner_754";
    let member_remote = "node_member_754";
    store
        .write(|tx| {
            let now_ms = 1_700_000_000_000;
            steve_store::nodes::create_pairing_as(
                tx,
                "owner-code-hash",
                &owner_id,
                now_ms,
                now_ms + 600_000,
                true,
            )?;
            let pub_owner = [8u8; 32];
            let claimed_owner = steve_store::nodes::claim_pairing(
                tx,
                "owner-code-hash",
                &steve_store::nodes::NewNode {
                    node_id: owner_remote,
                    name: "Owner Remote",
                    pubkey: &pub_owner,
                    fingerprint: "fp_owner_754",
                },
                now_ms,
            )?;
            assert!(claimed_owner.is_some());

            steve_store::nodes::create_pairing_as(
                tx,
                "member-code-hash",
                &member,
                now_ms,
                now_ms + 600_000,
                true,
            )?;
            let pub_member = [9u8; 32];
            let claimed_member = steve_store::nodes::claim_pairing(
                tx,
                "member-code-hash",
                &steve_store::nodes::NewNode {
                    node_id: member_remote,
                    name: "Member Remote",
                    pubkey: &pub_member,
                    fingerprint: "fp_member_754",
                },
                now_ms,
            )?;
            assert!(claimed_member.is_some());
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // Cross-owner dispatch reads fail closed with 404 while each owner can inspect their own Node.
    assert_eq!(
        e.get(
            &format!("/api/nodes/{owner_remote}/dispatch"),
            Some(member_cookie),
            None,
        )
        .await
        .0,
        404
    );
    assert_eq!(
        e.get(
            &format!("/api/nodes/{member_remote}/dispatch"),
            Some(&e.owner_cookie),
            None,
        )
        .await
        .0,
        404
    );
    assert_eq!(
        e.get(
            &format!("/api/nodes/{owner_remote}/dispatch"),
            Some(&e.owner_cookie),
            None,
        )
        .await
        .0,
        200
    );
    assert_eq!(
        e.get(
            &format!("/api/nodes/{member_remote}/dispatch"),
            Some(member_cookie),
            None,
        )
        .await
        .0,
        200
    );

    // Pause `owner_remote` and bind `bot` to it: re-binding refuses 409, unbinding succeeds 200.
    store
        .write(|tx| {
            assert!(steve_store::nodes::set_state(
                tx,
                owner_remote,
                &owner_id,
                "active",
                "paused",
            )?);
            steve_store::bot_admin::set_bindings(
                tx,
                steve_store::WS,
                &bot.id,
                &[owner_remote.to_string()],
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let (s, _) = e
        .put(
            &format!("/api/nodes/{owner_remote}/bots/{}", bot.id),
            Some(&e.owner_cookie),
            json!({ "bound": true }),
        )
        .await;
    assert_eq!(s, 409);
    let (s, unbound_remote) = e
        .put(
            &format!("/api/nodes/{owner_remote}/bots/{}", bot.id),
            Some(&e.owner_cookie),
            json!({ "bound": false }),
        )
        .await;
    assert_eq!(s, 200, "{unbound_remote}");
    let ur_row = unbound_remote["bots"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["bot_id"] == bot.id)
        .unwrap();
    assert_eq!(ur_row["bound"], false);
    assert!(
        !store
            .read(|r| steve_store::bot_dispatch::bindings(r, steve_store::WS, &bot.id))
            .unwrap()
            .contains(&owner_remote.to_string())
    );
    let (s, log_remote) = e
        .get(
            &format!("/api/nodes/maintenance-log?node_id={owner_remote}"),
            Some(&e.owner_cookie),
            None,
        )
        .await;
    assert_eq!(s, 200, "{log_remote}");
    assert!(
        log_remote["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["category"] == "dispatch" && row["action"] == "unbind_bot"),
        "expected remote unbind_bot in maintenance log: {log_remote}"
    );
}
