//! `/api/system/workspaces` on the wired Hub: the disk report with the configured thresholds and
//! folders no item points at, and a reclaim pass on demand. Temp STEVE_HOME, adapters `/usr/bin/false`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;

#[path = "support/local_node.rs"]
mod local_node;

struct Env {
    _home: tempfile::TempDir,
    _local_node: Option<local_node::AttachedLocalNode>,
    store: steve_store::Store,
    domain: Arc<steve_hub::wire::core::CoreDomain>,
    base: String,
    http: reqwest::Client,
    cookie: String,
    worktrees: std::path::PathBuf,
    scratch: std::path::PathBuf,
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
}

async fn start(local: bool) -> Env {
    start_with(local, &[]).await
}

async fn start_with(local: bool, extra_vars: &[(&str, &str)]) -> Env {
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
        ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
        ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
        ("STEVE_DISK_FLOOR_GB", "7".into()),
        ("STEVE_DISK_LOW_GB", "9".into()),
    ] {
        vars.insert(k.into(), v);
    }
    if local {
        vars.remove("STEVE_NO_RESUME");
        vars.insert("STEVE_LOCAL_NODE_PORT".into(), "0".into());
    }
    for (k, v) in extra_vars {
        vars.insert((*k).into(), (*v).into());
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
    let store = w.backend.0.clone();
    let domain = w.domain.clone();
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
        _home: home,
        _local_node: local_node,
        store,
        domain,
        base,
        http,
        cookie,
        worktrees: cfg.worktrees.clone(),
        scratch: cfg.scratch.clone(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn workspaces_report_and_reclaim() {
    let e = start(true).await;
    std::fs::create_dir_all(e.worktrees.join("OLD-1")).expect("orphan");
    std::fs::write(e.worktrees.join("OLD-1/f"), vec![0u8; 8192]).expect("orphan file");
    let (s, v) = e.call("GET", "/api/system/workspaces", None).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["policy"]["floor"], 7u64 << 30, "{v}");
    assert_eq!(v["policy"]["low"], 9u64 << 30, "{v}");
    assert!(v["free"].as_u64().is_some_and(|f| f > 0), "{v}");
    assert_eq!(v["entries"], Value::Array(vec![]));
    let orphans = v["orphans"].as_array().expect("orphans");
    assert_eq!(orphans.len(), 1, "{v}");
    assert!(orphans[0]["path"].as_str().unwrap().ends_with("OLD-1"));
    assert!(orphans[0]["bytes"].as_u64().unwrap() >= 8192);

    /* the boot pass may still run: a second caller is told it was skipped, never blocked */
    let end = tokio::time::Instant::now() + Duration::from_secs(20);
    steve_runtime::testkit::eventually(
        "A reclaim request runs after the boot pass releases it.",
        || async {
            let (s, v) = e.call("POST", "/api/system/workspaces/reclaim", None).await;
            assert_eq!(s, 200, "{v}");
            if v["skipped"] == false {
                assert_eq!(v["removed"], Value::Array(vec![]));
                assert!(v["free_after"].as_u64().is_some(), "{v}");
                true
            } else {
                assert!(tokio::time::Instant::now() < end, "never ran: {v}");
                false
            }
        },
    )
    .await;
    assert!(
        e.worktrees.join("OLD-1/f").exists(),
        "a folder no item points at is never deleted"
    );
}

/// The data page asks where the database and its copies are: the Hub's own paths, the daily copy as
/// it is started (this Hub runs with NO_RESUME, as one on a copy of a real database does, so it makes
/// none), and no copy yet on a Hub that has just started.
#[tokio::test(flavor = "multi_thread")]
async fn the_owner_reads_where_the_database_and_its_copies_are() {
    let e = start(false).await;
    let (s, v) = e.call("GET", "/api/system/backup", None).await;
    assert_eq!(s, 200, "{v}");
    let (database, dir) = (v["database"].as_str().unwrap(), v["dir"].as_str().unwrap());
    assert!(database.ends_with("/data/steve.sqlite3"), "{v}");
    assert!(std::path::Path::new(database).exists(), "{v}");
    assert_eq!(
        std::path::Path::new(dir),
        std::path::Path::new(database)
            .parent()
            .and_then(|d| d.parent())
            .unwrap()
            .join("backups/restic")
    );
    assert_eq!(v["available"], false, "{v}");
    assert_eq!(v["settings"]["keep_days"], 7, "{v}");
    assert_eq!(v["last"], Value::Null, "{v}");
    assert_eq!(v["repository"], Value::Null, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn project_artifact_paths_item_reclaim_and_disk_low_decision_http() {
    let e = start_with(
        true,
        &[
            ("STEVE_DISK_ALERT_GB", "1000000"),
            ("STEVE_ITEM_DISK_WARN_GB", "0.0005"),
        ],
    )
    .await;

    // 1. Project build_artifact_paths validation & persistence.
    let proj_dir = e._home.path().join("custom-app");
    std::fs::create_dir_all(&proj_dir).expect("proj dir");
    let (s, bad) = e
        .call(
            "POST",
            "/api/projects",
            Some(serde_json::json!({
                "name": "BadProj",
                "path": proj_dir.to_string_lossy(),
                "build_artifact_paths": ["../escape"],
            })),
        )
        .await;
    assert_eq!(s, 400, "{bad}");

    let (s, proj) = e
        .call(
            "POST",
            "/api/projects",
            Some(serde_json::json!({
                "name": "GoodProj",
                "path": proj_dir.to_string_lossy(),
                "build_artifact_paths": ["out/build"],
            })),
        )
        .await;
    assert_eq!(s, 200, "{proj}");
    let pid = proj["id"].as_str().unwrap().to_string();
    assert_eq!(
        proj["build_artifact_paths"],
        serde_json::json!(["out/build"])
    );

    let (s, proj2) = e
        .call(
            "PATCH",
            &format!("/api/projects/{pid}"),
            Some(serde_json::json!({ "build_artifact_paths": ["dist-cache"] })),
        )
        .await;
    assert_eq!(s, 200, "{proj2}");
    assert_eq!(
        proj2["build_artifact_paths"],
        serde_json::json!(["dist-cache"])
    );

    // 2. Seed an item with build artifacts (`target/` + custom `dist-cache/`) + source + `outputs/`.
    let (s, item) = e
        .call(
            "POST",
            "/api/items",
            Some(serde_json::json!({
                "goal": "Artifact HTTP test",
                "title": "Artifact HTTP test",
                "project": pid,
                "mode": "propose",
            })),
        )
        .await;
    assert_eq!(s, 200, "{item}");
    let item_id = item["id"].as_str().unwrap().to_string();
    let sc = e.scratch.join(&item_id);
    std::fs::create_dir_all(sc.join("target/debug")).unwrap();
    std::fs::write(sc.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    std::fs::write(sc.join("target/debug/app"), vec![1u8; 700 * 1024]).unwrap();
    std::fs::create_dir_all(sc.join("dist-cache")).unwrap();
    std::fs::write(sc.join("dist-cache/bundle.js"), vec![2u8; 100 * 1024]).unwrap();
    std::fs::write(sc.join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::create_dir_all(sc.join("outputs")).unwrap();
    std::fs::write(sc.join("outputs/report.md"), "# Report\n").unwrap();

    // Non-owner member cannot PATCH build_artifact_paths (P0-1) or POST reclaim-artifacts (P1-3).
    steve_store::testkit::hub::api::seed_member_session(
        &e.store,
        "sub_non_owner",
        "NonOwner",
        &["default"],
        "tok_non_owner_disk",
    )
    .expect("seed non-owner member");
    let patch_forbidden = e
        .http
        .patch(format!("{}/api/projects/{pid}", e.base))
        .header("cookie", "steve_session=tok_non_owner_disk")
        .json(&serde_json::json!({ "build_artifact_paths": ["src"] }))
        .send()
        .await
        .expect("non-owner patch");
    assert_eq!(patch_forbidden.status().as_u16(), 403);
    let reclaim_forbidden = e
        .http
        .post(format!("{}/api/items/{item_id}/reclaim-artifacts", e.base))
        .header("cookie", "steve_session=tok_non_owner_disk")
        .send()
        .await
        .expect("non-owner reclaim");
    assert_eq!(reclaim_forbidden.status().as_u16(), 403);
    assert!(sc.join("dist-cache/bundle.js").exists());

    // 3. `GET /api/system/workspaces` is strictly read-only (does NOT open `disk_low` card),
    //    while populating volumes, alert_threshold, and cached `disk_usage`.
    let (s, ws_rep) = e.call("GET", "/api/system/workspaces", None).await;
    assert_eq!(s, 200, "{ws_rep}");
    assert!(
        !ws_rep["volumes"].as_array().unwrap().is_empty(),
        "{ws_rep}"
    );
    assert!(ws_rep["alert_threshold"].as_u64().unwrap() > 0, "{ws_rep}");
    assert!(
        e.store
            .decisions()
            .open("default")
            .unwrap()
            .into_iter()
            .all(|d| d.subject_type != "disk_low"),
        "GET /api/system/workspaces must stay read-only and never open decisions"
    );

    let (s, got_item) = e.call("GET", &format!("/api/items/{item_id}"), None).await;
    assert_eq!(s, 200, "{got_item}");
    assert_eq!(got_item["disk_usage"]["exceeds_warn"], true, "{got_item}");
    assert!(
        got_item["disk_usage"]["cache_bytes"].as_u64().unwrap() >= 700 * 1024,
        "{got_item}"
    );

    // 4. Explicit background alert sync opens `DISK_LOW` card, and one-click `reclaim_all` cleans & settles.
    e.domain
        .sync_disk_alert_decision()
        .await
        .expect("sync disk alert");
    let found_card: std::sync::Mutex<Option<(String, i64)>> = std::sync::Mutex::new(None);
    steve_runtime::testkit::eventually("open disk_low card appears in snapshot", || async {
        let (s, snap) = e.call("GET", "/api/snapshot?kinds=decision", None).await;
        if s != 200 {
            return false;
        }
        let Some(cards) = snap["views"]["decision"].as_array() else {
            return false;
        };
        if let Some(card) = cards
            .iter()
            .find(|d| d["subject_type"] == "disk_low" && d["status"] == "open")
        {
            *found_card.lock().unwrap() = Some((
                card["id"].as_str().unwrap().to_string(),
                card["revision"].as_i64().unwrap(),
            ));
            return true;
        }
        false
    })
    .await;
    let (dec_id, rev) = found_card.into_inner().unwrap().expect("disk_low card");
    let (s, resolved) = e
        .call(
            "POST",
            &format!("/api/decisions/{dec_id}"),
            Some(serde_json::json!({ "choice": "reclaim_all", "revision": rev })),
        )
        .await;
    assert_eq!(s, 200, "{resolved}");
    assert_eq!(resolved["status"], "resolved", "{resolved}");
    assert!(!sc.join("target").exists() && !sc.join("dist-cache").exists());
    assert!(sc.join("main.rs").exists() && sc.join("outputs/report.md").exists());

    // 5. Seed another build cache and reclaim via `POST /api/items/:id/reclaim-artifacts`.
    std::fs::create_dir_all(sc.join("dist-cache")).unwrap();
    std::fs::write(sc.join("dist-cache/bundle2.js"), vec![3u8; 64 * 1024]).unwrap();
    let (s, reclaimed) = e
        .call(
            "POST",
            &format!("/api/items/{item_id}/reclaim-artifacts"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{reclaimed}");
    assert!(!sc.join("dist-cache").exists());
    assert!(sc.join("main.rs").exists() && sc.join("outputs/report.md").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn unsubmitted_inventory_endpoint_requires_auth_and_returns_report_for_owner() {
    let e = start(true).await;
    let unauth = e
        .http
        .get(format!("{}/api/system/workspaces/unsubmitted", e.base))
        .send()
        .await
        .expect("unauth request");
    assert!(
        unauth.status().as_u16() == 401 || unauth.status().as_u16() == 403,
        "unexpected unauth status: {}",
        unauth.status()
    );

    let (s, v) = e
        .call("GET", "/api/system/workspaces/unsubmitted", None)
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["scanned_items"], 0, "{v}");
    assert_eq!(v["excluded_landed"], 0, "{v}");
    assert_eq!(v["excluded_waived"], 0, "{v}");
    assert_eq!(v["entries"], Value::Array(vec![]), "{v}");
    assert!(v["measured_at"].as_i64().is_some(), "{v}");

    steve_store::testkit::hub::api::seed_member_session(
        &e.store,
        "sub_bob",
        "Bob",
        &["default"],
        "tok_bob_unsub",
    )
    .expect("seed non-admin member");
    let member_resp = e
        .http
        .get(format!("{}/api/system/workspaces/unsubmitted", e.base))
        .header("cookie", "steve_session=tok_bob_unsub")
        .send()
        .await
        .expect("non-admin request");
    assert_eq!(member_resp.status().as_u16(), 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn project_create_gates_build_artifact_paths_to_hub_admin_release_owner() {
    let e = start(true).await;
    let ws_owner_token = "tok_ws_owner_non_admin_r3";
    let ws_owner_id = steve_store::testkit::hub::api::seed_member_session(
        &e.store,
        "sub_ws_owner_non_admin_r3",
        "WsOwnerNonAdmin",
        &[],
        ws_owner_token,
    )
    .expect("seed non-hub-admin user");
    let ws = e
        .store
        .workspaces()
        .create(
            &steve_store::NewWorkspace {
                name: "NonAdminCreateWS".into(),
                description: None,
                item_prefix: Some("NA".into()),
            },
            &ws_owner_id,
        )
        .expect("create owned workspace");
    let ws_owner_cookie = format!("steve_session={ws_owner_token}; steve_ws={}", ws.id);

    // Non-hub-admin workspace owner cannot set non-empty `build_artifact_paths` on portable create.
    let blocked = e
        .http
        .post(format!("{}/api/projects", e.base))
        .header("cookie", &ws_owner_cookie)
        .json(&serde_json::json!({
            "name": "blocked-artifacts",
            "remote_url": "https://github.com/example/r3-blocked.git",
            "build_artifact_paths": ["dist"],
        }))
        .send()
        .await
        .expect("blocked portable create");
    assert_eq!(blocked.status().as_u16(), 403);
    assert!(
        e.store
            .projects()
            .list(&ws.id, true)
            .expect("list ws projects")
            .is_empty(),
        "rejected portable create must not persist a project"
    );

    // Same non-hub-admin workspace owner CAN create portable projects when omitted or empty.
    for (name, payload) in [
        (
            "portable-omitted",
            serde_json::json!({
                "name": "portable-omitted",
                "remote_url": "https://github.com/example/r3-omitted.git",
            }),
        ),
        (
            "portable-empty",
            serde_json::json!({
                "name": "portable-empty",
                "remote_url": "https://github.com/example/r3-empty.git",
                "build_artifact_paths": [],
            }),
        ),
    ] {
        let resp = e
            .http
            .post(format!("{}/api/projects", e.base))
            .header("cookie", &ws_owner_cookie)
            .json(&payload)
            .send()
            .await
            .expect("allowed portable create");
        let status = resp.status().as_u16();
        let body: Value = resp.json().await.expect("json body");
        assert_eq!(status, 200, "{name}: {body}");
        assert_eq!(
            body["build_artifact_paths"],
            serde_json::json!([]),
            "{body}"
        );
    }

    // Hub admin who is a non-owner member of `ws` also gets 403 on `POST /api/projects/setup`
    // before any filesystem directory setup happens.
    let (s, me) = e.call("GET", "/api/me", None).await;
    assert_eq!(s, 200, "{me}");
    let admin_id = me["user"]["id"]
        .as_str()
        .expect("admin user id")
        .to_string();
    e.store
        .write::<_, steve_store::StoreError>(|tx| {
            steve_store::Members::new(tx).add(&ws.id, &admin_id, "member", 0)?;
            Ok(())
        })
        .expect("add hub admin as workspace member");
    let setup_parent = tempfile::tempdir().expect("setup parent");
    let setup_preview = setup_parent.path().join("should-not-exist");
    let setup_cookie = format!("{}; steve_ws={}", e.cookie, ws.id);
    let setup_blocked = e
        .http
        .post(format!("{}/api/projects/setup", e.base))
        .header("cookie", &setup_cookie)
        .json(&serde_json::json!({
            "mode": "empty",
            "node": "hub",
            "parent": setup_parent.path().display().to_string(),
            "directory": "should-not-exist",
            "preview": setup_preview.display().to_string(),
            "name": "setup-blocked",
            "build_artifact_paths": ["dist"],
        }))
        .send()
        .await
        .expect("blocked setup create");
    let setup_status = setup_blocked.status().as_u16();
    let setup_body = setup_blocked.text().await.unwrap_or_default();
    assert_eq!(setup_status, 403, "{setup_body}");
    assert!(
        !setup_preview.exists(),
        "rejected setup must fail before creating target directory"
    );

    // Hub admin + workspace owner (`default` workspace) CAN create with non-empty `build_artifact_paths`.
    let (s, created) = e
        .call(
            "POST",
            "/api/projects",
            Some(serde_json::json!({
                "name": "admin-artifacts",
                "remote_url": "https://github.com/example/r3-admin.git",
                "build_artifact_paths": ["dist-cache"],
            })),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    assert_eq!(
        created["build_artifact_paths"],
        serde_json::json!(["dist-cache"]),
        "{created}"
    );
}
