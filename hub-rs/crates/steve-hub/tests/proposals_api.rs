//! End-to-end HTTP + Store + Lifecycle integration tests for the Proposal Pool (ST-270):
//! work repeat-merge & party linking, life calendar briefing integration, code review follow-up
//! & maintenance skip, chat offer parking & start/dismiss/undo, single-project parent synthesis
//! + cross-project guard + agent return + parent finish/drop, weekly cap 2 modes & settings
//! undo, record-only search isolation from KB, and output feedback parking.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, header};
use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_runtime::testkit::eventually;
use steve_store::{Contacts, NewItem, NewParty, NewProject, Store, StoreError};
use tower::ServiceExt as _;

const LOOPBACK_PEER: ([u8; 4], u16) = ([127, 0, 0, 1], 18802);

struct Env {
    _home: tempfile::TempDir,
    app: axum::Router,
    cookie: String,
    owner_id: String,
    store: Store,
    db: PathBuf,
    jobs: Arc<steve_hub::jobs::Tasks>,
}

impl Env {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let (status, _, text) =
            send_req_with_body(&self.app, Some(&self.cookie), None, method, path, body).await;
        let parsed = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, parsed)
    }

    async fn call_as(
        &self,
        cookie: &str,
        ws: Option<&str>,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut cookie_hdr = cookie.to_owned();
        if let Some(ws) = ws {
            cookie_hdr.push_str(&format!("; steve_ws={ws}"));
        }
        let (status, _, text) =
            send_req_with_body(&self.app, Some(&cookie_hdr), ws, method, path, body).await;
        let parsed = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, parsed)
    }
}

async fn send_req_with_body(
    app: &axum::Router,
    cookie: Option<&str>,
    ws_hdr: Option<&str>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, axum::http::HeaderMap, String) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).expect("method"))
        .uri(path)
        .header(header::HOST, "127.0.0.1:18802");
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    if let Some(ws) = ws_hdr {
        b = b.header("x-steve-ws", ws);
    }
    let req_body = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&v).expect("serialize json body"))
        }
        None => Body::empty(),
    };
    let mut req = b.body(req_body).expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(LOOPBACK_PEER)));
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

async fn start_hub() -> Env {
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path().to_path_buf();
    let port = LOOPBACK_PEER.1;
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
    let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get)).expect("wire");
    let workspaces = w.workspaces.clone();
    let store = w.domain.core.store().store().clone();
    let db = cfg.db_path();
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
        .with_modules(w.modules)
        .with_workspaces(Some(workspaces));
    let jobs = st.jobs.clone();
    steve_hub::app::boot(&st).await.expect("boot");
    for job in w.jobs {
        if !matches!(job.name, "node.service.supervise" | "node.service.listen") {
            job.start(&jobs);
        }
    }
    let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);
    let (status, headers, body) =
        send_req_with_body(&app, None, None, "GET", "/auth/dev", None).await;
    assert!(
        status == 200 || status == 302 || status == 303,
        "dev login failed: {status} {body}"
    );
    let owner_id = store
        .access()
        .owner()
        .expect("owner")
        .expect("seeded owner")
        .id;
    let cookie = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("steve_session="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string())
        .expect("session cookie");
    Env {
        _home: home,
        app,
        cookie,
        owner_id,
        store,
        db,
        jobs,
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn proposal_pool_work_life_code_park_search_and_cap_flows() {
    let e = start_hub().await;
    let now = now_ms();

    // Seed one party (colleague) and one code project.
    let alice = e
        .store
        .write(|w| {
            Contacts::new(w).insert(
                "default",
                &NewParty {
                    kind: "person".into(),
                    name: "Alice Chen".into(),
                    aliases: vec![],
                    rels: vec!["colleague".into()],
                    important: false,
                    note: String::new(),
                    contact_kind: None,
                    org_kind: None,
                    user_id: None,
                    visibility: steve_store::base::Visibility::Workspace,
                    source: "manual".into(),
                    source_ref: None,
                    created_by: "me".into(),
                },
            )
        })
        .expect("insert party");
    let code_project = e
        .store
        .projects()
        .create(
            "default",
            &NewProject {
                name: "steve-core".into(),
                description: "Core runtime".into(),
                ..Default::default()
            },
        )
        .expect("insert project");

    // 1. Work scenario: colleague channel request -> pool linked to party -> repeat merges & wakes at 3.
    let (s, first) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Add quarterly metrics export CSV",
                "source_kind": "channel_msg",
                "source_quote": "Not urgent, maybe add quarterly metrics CSV export later",
                "source_link": "#/channels/msg_work_1",
                "source_thread_key": "chan:ops-sync",
                "proposer_party_id": alice.id,
                "proposer_name": "Alice Chen",
                "known_context": "Product Ops wants Q1 export",
                "why_parked": "Non-urgent request from ops group",
                "capability_kind": "can_do",
                "tags": ["Analytics"],
                "is_auto": true
            })),
        )
        .await;
    assert_eq!(s, 200, "{first}");
    assert_eq!(first["outcome"], "created_resting");
    let work_id = first["proposal"]["id"].as_str().unwrap().to_owned();
    assert_eq!(first["proposal"]["occurrences"], 1);
    assert_eq!(first["proposal"]["attention_due"], false);

    let (s, second) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Add quarterly metrics export CSV",
                "source_kind": "channel_msg",
                "source_quote": "Ping again on quarterly CSV when free",
                "source_link": "#/channels/msg_work_2",
                "source_thread_key": "chan:ops-sync",
                "proposer_party_id": alice.id,
                "proposer_name": "Alice Chen",
                "is_auto": true
            })),
        )
        .await;
    assert_eq!(s, 200, "{second}");
    assert_eq!(second["outcome"], "merged_existing");
    assert_eq!(second["proposal"]["id"], work_id);
    assert_eq!(second["proposal"]["occurrences"], 2);

    let (s, third) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Add quarterly metrics export CSV",
                "source_kind": "mail",
                "source_quote": "Finance also asked for CSV export",
                "source_link": "#/mail/thread_fin",
                "proposer_party_id": alice.id,
                "proposer_name": "Alice Chen",
                "is_auto": true
            })),
        )
        .await;
    assert_eq!(s, 200, "{third}");
    assert_eq!(third["outcome"], "merged_existing");
    assert_eq!(third["proposal"]["occurrences"], 3);
    assert_eq!(third["proposal"]["attention_due"], true);
    assert_eq!(third["proposal"]["attention_reason"], "repeated");

    let (s, party_list) = e
        .call("GET", &format!("/api/parties/{}/proposals", alice.id), None)
        .await;
    assert_eq!(s, 200, "{party_list}");
    assert_eq!(party_list["proposals"].as_array().map(Vec::len), Some(1));
    assert_eq!(party_list["proposals"][0]["id"], work_id);

    // 2. Life scenario: calendar_day proposal within 3-day lead surfaces in attention AND morning brief agenda.
    let two_days_ms = 2 * 24 * 60 * 60 * 1000i64;
    let (s, life) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Prepare anniversary gift and dinner reservation",
                "source_kind": "manual",
                "source_quote": "Anniversary coming up this Saturday",
                "proposer_name": "Owner",
                "capability_kind": "owner_only",
                "why_parked": "Wait until 3 days before anniversary",
                "wake_kind": "calendar_day",
                "wake_at": now + two_days_ms,
                "wake_condition_label": "3 days before anniversary"
            })),
        )
        .await;
    assert_eq!(s, 200, "{life}");
    assert_eq!(life["proposal"]["attention_due"], true);
    assert_eq!(life["proposal"]["attention_reason"], "date_soon");

    let agenda = e
        .store
        .read(|r| {
            let zone = steve_modules::zone::Zone::for_user(r, "default", Some(&e.owner_id))?;
            steve_digest::brief::day_agenda(r, "default", &e.owner_id, zone, now)
        })
        .expect("day_agenda");
    assert!(
        agenda
            .proposals
            .iter()
            .any(|p| p.id == life["proposal"]["id"].as_str().unwrap()),
        "life calendar proposal must surface in day_agenda: {:?}",
        agenda.proposals
    );

    // 3. Code scenario: review follow-up links to project; maintenance item skipped with audit log.
    let (s, code_prop) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Harden webhook signature constant-time check",
                "source_kind": "review",
                "source_quote": "Follow-up after merge from reviewer",
                "source_link": "#/items/ST-101",
                "project_id": code_project.id,
                "project_assign_mode": "deterministic",
                "tags": ["Security"],
                "is_auto": true
            })),
        )
        .await;
    assert_eq!(s, 200, "{code_prop}");
    assert_eq!(code_prop["outcome"], "created_resting");
    assert_eq!(code_prop["proposal"]["project_id"], code_project.id);

    let (s, maint_skip) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Refactor minor clippy lint in test helper",
                "source_kind": "review",
                "project_id": code_project.id,
                "is_auto": true,
                "is_maintenance": true,
                "maintenance_reason": "Pure test helper cleanup"
            })),
        )
        .await;
    assert_eq!(s, 200, "{maint_skip}");
    assert_eq!(maint_skip["outcome"], "skipped_maintenance");
    assert!(maint_skip["proposal"].is_null());

    // 4. Offer "先放着" -> pool -> Start carries full context -> Dismiss & Audit Undo.
    let msg_id = e
        .store
        .messages()
        .add(
            "default",
            "steve",
            "Can turn this optimization into an item later.",
            None,
            &json!({
                "offers": [{
                    "id": "off_cache_1",
                    "title": "Add LRU response cache header",
                    "goal": "Set Cache-Control and ETag on read endpoints",
                    "project": code_project.id,
                    "tags": [],
                    "bot": "dev",
                    "node": null,
                    "node_tags": [],
                    "deps": [],
                    "reason": "steve_selected",
                    "why": "Low urgency perf tweak",
                    "state": "open"
                }]
            }),
            "steve",
        )
        .expect("seed offer msg");
    let (s, parked_offer) = e
        .call(
            "POST",
            &format!("/api/thread/{msg_id}/offer"),
            Some(json!({
                "take": false,
                "park": true,
                "offer_id": "off_cache_1",
                "why_parked": "Defer optimization until next sprint"
            })),
        )
        .await;
    assert_eq!(s, 200, "{parked_offer}");
    let parked_pid = parked_offer["proposal_ids"][0]
        .as_str()
        .expect("parked proposal id")
        .to_owned();
    let msg_after = e.store.messages().get(&msg_id).unwrap().unwrap();
    assert_eq!(msg_after.meta["offers"][0]["state"], "parked");
    assert_eq!(msg_after.meta["offers"][0]["proposal_id"], parked_pid);

    let (s, started_res) = e
        .call(
            "POST",
            &format!("/api/proposals/{parked_pid}/start"),
            Some(json!({})),
        )
        .await;
    assert_eq!(s, 200, "{started_res}");
    let started_item_id = started_res["item_id"].as_str().unwrap().to_owned();
    assert_eq!(started_res["proposals"][0]["status"], "started");
    assert_eq!(started_res["proposals"][0]["started_mode"], "single");
    let (_, item_detail) = e
        .call("GET", &format!("/api/items/{started_item_id}"), None)
        .await;
    let item_goal = item_detail["goal"].as_str().unwrap_or("");
    assert!(
        item_goal.contains("Add LRU response cache header")
            && item_goal.contains("Defer optimization until next sprint"),
        "started item goal missing context: {item_goal}"
    );

    let (s, dismissed) = e
        .call(
            "POST",
            &format!("/api/proposals/{work_id}/dismiss"),
            Some(json!({ "reason": "Covered by BI warehouse rollout" })),
        )
        .await;
    assert_eq!(s, 200, "{dismissed}");
    assert_eq!(dismissed["status"], "dismissed");
    assert_eq!(
        dismissed["dismiss_reason"],
        "Covered by BI warehouse rollout"
    );

    // 5. Settings weekly cap (2 modes only: limit/unlimited), invalid range 400, overflow to observing + pull + audit undo.
    let (s, bad_cap) = e
        .call(
            "PUT",
            "/api/proposals/settings",
            Some(json!({
                "weekly_cap_mode": "limit",
                "weekly_cap_limit": 2,
                "weekly_digest_enabled": true
            })),
        )
        .await;
    assert_eq!(s, 400, "{bad_cap}");

    let (s, initial_settings) = e.call("GET", "/api/proposals/settings", None).await;
    assert_eq!(s, 200, "{initial_settings}");
    let (s, upd_cap) = e
        .call(
            "PUT",
            "/api/proposals/settings",
            Some(json!({
                "weekly_cap_mode": "limit",
                "weekly_cap_limit": 5,
                "weekly_digest_enabled": true,
                "expected_revision": initial_settings["revision"]
            })),
        )
        .await;
    assert_eq!(s, 200, "{upd_cap}");
    assert_eq!(upd_cap["weekly_cap_limit"], 5);
    assert_eq!(upd_cap["revision"], 1);

    // Seed enough auto-ingests to exceed limit=5 -> extra goes to observing without loss.
    let mut observing_id = None;
    for i in 0..5 {
        let (s, res) = e
            .call(
                "POST",
                "/api/proposals",
                Some(json!({
                    "title": format!("Auto intake item #{i}"),
                    "source_kind": "steve_found",
                    "source_external_ref": format!("auto-ref-{i}"),
                    "is_auto": true
                })),
            )
            .await;
        assert_eq!(s, 200, "{res}");
        if res["outcome"] == "created_observing" {
            observing_id = res["proposal"]["id"].as_str().map(str::to_owned);
        }
    }
    let obs_pid = observing_id.expect("at least one overflow to observing");
    let (s, pulled) = e
        .call("POST", &format!("/api/proposals/{obs_pid}/pull"), None)
        .await;
    assert_eq!(s, 200, "{pulled}");
    assert_eq!(pulled["status"], "resting");

    // Undo the settings change in audit log -> cap returns to 35.
    let (s, audit) = e.call("GET", "/api/proposals/audit", None).await;
    assert_eq!(s, 200, "{audit}");
    let settings_audit_id = audit["logs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["action"] == "settings_updated" && row["undoable"] == true)
        .and_then(|row| row["id"].as_str())
        .expect("undoable settings audit")
        .to_owned();
    let (s, undone) = e
        .call(
            "POST",
            &format!("/api/proposals/audit/{settings_audit_id}/undo"),
            None,
        )
        .await;
    assert_eq!(s, 200, "{undone}");
    assert_eq!(undone["undone_at"].is_i64(), true);
    let (s, after_undo_settings) = e.call("GET", "/api/proposals/settings", None).await;
    assert_eq!(s, 200, "{after_undo_settings}");
    assert_eq!(after_undo_settings["weekly_cap_limit"], 35);

    // Switch to unlimited mode and verify accepted.
    let (s, unlim) = e
        .call(
            "PUT",
            "/api/proposals/settings",
            Some(json!({
                "weekly_cap_mode": "unlimited",
                "weekly_cap_limit": 35,
                "weekly_digest_enabled": false,
                "expected_revision": after_undo_settings["revision"]
            })),
        )
        .await;
    assert_eq!(s, 200, "{unlim}");
    assert_eq!(unlim["weekly_cap_mode"], "unlimited");

    // 6. Record search classifies results as "records" and leaves knowledge index untouched.
    let (s, search_res) = e
        .call("GET", "/api/proposals/search?q=anniversary", None)
        .await;
    assert_eq!(s, 200, "{search_res}");
    assert_eq!(search_res["kind"], "records");
    assert_eq!(search_res["proposals"].as_array().map(Vec::len), Some(1));
    let kb_rows = steve_store::testkit::knowledge::search_index_rows(&e.store).unwrap();
    assert_eq!(kb_rows, 0, "proposals must not pollute knowledge index");

    // 7. Feedback "我再想想" parks draft output annotations into proposal pool and clears draft notes.
    let ann_item = e
        .store
        .items()
        .create(
            "default",
            &NewItem {
                title: "Design review artifact".into(),
                goal: "Check visual polish".into(),
                bot_id: String::new(),
                project_id: Some(code_project.id.clone()),
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
                requested_by: Some(e.owner_id.clone()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: e.owner_id.clone(),
                    },
                },
            },
        )
        .expect("seed annotation item")
        .expect("created annotation item");
    steve_store::testkit::hub::api::seed_annotations(&e.db, &ann_item.id).expect("seed artifacts");
    let (s, created_ann) = e
        .call(
            "POST",
            &format!("/api/items/{}/annotations", ann_item.id),
            Some(json!({
                "art": "art_b",
                "path": "screen.png",
                "anchor": { "type": "file" },
                "note": "Save compact card spacing exploration for next polish pass"
            })),
        )
        .await;
    assert_eq!(s, 200, "{created_ann}");
    let ann_id = created_ann["id"].as_str().unwrap().to_owned();
    let (s, parked_ann) = e
        .call(
            "POST",
            &format!("/api/items/{}/annotations/park", ann_item.id),
            Some(json!({
                "ids": [ann_id],
                "why_parked": "Revisit in next UI polish round"
            })),
        )
        .await;
    assert_eq!(s, 200, "{parked_ann}");
    assert_eq!(parked_ann["outcome"], "created_resting");
    assert_eq!(parked_ann["proposal"]["source_kind"], "feedback");
    assert_eq!(parked_ann["proposal"]["project_id"], code_project.id);
    let remaining_anns = e.store.annotations().list(&ann_item.id).unwrap();
    assert!(
        remaining_anns.is_empty(),
        "parked draft annotation should be cleared: {remaining_anns:?}"
    );
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/items/{}/annotations/park", ann_item.id),
            Some(json!({ "ids": [ann_id] })),
        )
        .await;
    assert_eq!(s, 400);
    e.jobs.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn proposal_parent_synthesis_return_finish_and_drop_lifecycle() {
    let e = start_hub().await;

    let proj_a = e
        .store
        .projects()
        .create(
            "default",
            &NewProject {
                name: "web-app".into(),
                description: "Frontend web".into(),
                ..Default::default()
            },
        )
        .expect("proj A");
    let proj_b = e
        .store
        .projects()
        .create(
            "default",
            &NewProject {
                name: "mobile-app".into(),
                description: "Mobile client".into(),
                ..Default::default()
            },
        )
        .expect("proj B");

    let mut ids_a = Vec::new();
    for (idx, tag) in [(1, "UI"), (2, "Perf"), (3, "Accessibility")] {
        let (s, created) = e
            .call(
                "POST",
                "/api/proposals",
                Some(json!({
                    "title": format!("Web cleanup task #{idx}"),
                    "source_kind": "review",
                    "source_quote": format!("Quote from review #{idx}"),
                    "source_link": format!("#/items/ST-1{idx}"),
                    "project_id": proj_a.id,
                    "project_assign_mode": "deterministic",
                    "tags": [tag],
                    "proposer_name": format!("Reviewer {idx}"),
                    "recommendation": format!("Apply fix #{idx}")
                })),
            )
            .await;
        assert_eq!(s, 200, "{created}");
        ids_a.push(created["proposal"]["id"].as_str().unwrap().to_owned());
    }

    let (s, prop_b) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Mobile splash animation fix",
                "source_kind": "manual",
                "project_id": proj_b.id,
                "project_assign_mode": "deterministic"
            })),
        )
        .await;
    assert_eq!(s, 200, "{prop_b}");
    let id_b = prop_b["proposal"]["id"].as_str().unwrap().to_owned();

    // Cross-project synthesis must be rejected with 400.
    let (s, cross_err) = e
        .call(
            "POST",
            "/api/proposals/synthesize",
            Some(json!({
                "proposal_ids": [ids_a[0], id_b],
                "title": "Invalid cross-project bundle",
                "dispatch": true
            })),
        )
        .await;
    assert_eq!(s, 400, "cross-project synthesis must fail: {cross_err}");

    // Single-project synthesis of 3 proposals -> 1 parent item with deterministic goal & union tags.
    let (s, synth) = e
        .call(
            "POST",
            "/api/proposals/synthesize",
            Some(json!({
                "proposal_ids": ids_a,
                "title": "Web Q4 UI Polish Epic",
                "dispatch": true
            })),
        )
        .await;
    assert_eq!(s, 200, "{synth}");
    let parent_id = synth["item_id"].as_str().unwrap().to_owned();
    assert_eq!(synth["proposals"].as_array().map(Vec::len), Some(3));
    for p in synth["proposals"].as_array().unwrap() {
        assert_eq!(p["status"], "started");
        assert_eq!(p["started_item_id"], parent_id);
        assert_eq!(p["started_mode"], "parent_synthesis");
    }

    let (_, parent_detail) = e
        .call("GET", &format!("/api/items/{parent_id}"), None)
        .await;
    let parent_goal = parent_detail["goal"].as_str().unwrap_or("");
    for idx in 1..=3 {
        assert!(
            parent_goal.contains(&format!("Web cleanup task #{idx}"))
                && parent_goal.contains(&format!("Quote from review #{idx}")),
            "parent goal missing proposal #{idx}: {parent_goal}"
        );
    }

    // Agent returns proposal #2 back to pool with reason.
    let (s, returned) = e
        .call(
            "POST",
            &format!("/api/proposals/{}/return", ids_a[1]),
            Some(json!({
                "reason": "Blocked on design token audit first",
                "parent_item_id": parent_id
            })),
        )
        .await;
    assert_eq!(s, 200, "{returned}");
    assert_eq!(returned["status"], "resting");
    assert_eq!(
        returned["parent_synthesis_reason"],
        "Blocked on design token audit first"
    );

    let (s, item_props) = e
        .call("GET", &format!("/api/items/{parent_id}/proposals"), None)
        .await;
    assert_eq!(s, 200, "{item_props}");
    assert_eq!(item_props["is_parent_synthesis"], true);
    assert_eq!(item_props["active_count"], 2);
    assert_eq!(item_props["returned_count"], 1);

    // Finishing the parent item completes the remaining 2 linked proposals (via async ItemHooks worker).
    let (s, fin) = e
        .call(
            "POST",
            &format!("/api/items/{parent_id}/lifecycle"),
            Some(json!({
                "command": "finish",
                "expected_cycle": parent_detail["lifecycle"]["cycle"],
                "expected_revision": parent_detail["lifecycle"]["revision"]
            })),
        )
        .await;
    assert_eq!(s, 200, "{fin}");
    eventually(
        "parent finish hook marks remaining linked proposals done",
        || async {
            let (_, done_check) = e
                .call("GET", &format!("/api/proposals/{}", ids_a[0]), None)
                .await;
            done_check["proposal"]["status"] == "done"
        },
    )
    .await;
    let (_, still_resting) = e
        .call("GET", &format!("/api/proposals/{}", ids_a[1]), None)
        .await;
    assert_eq!(still_resting["proposal"]["status"], "resting");

    // Synthesize a second bundle and drop the parent item -> proposal returns to resting.
    let (s, synth2) = e
        .call(
            "POST",
            "/api/proposals/synthesize",
            Some(json!({
                "proposal_ids": [id_b],
                "title": "Mobile Splash Epic",
                "dispatch": true
            })),
        )
        .await;
    assert_eq!(s, 200, "{synth2}");
    let parent2_id = synth2["item_id"].as_str().unwrap().to_owned();
    let (s, dropped) = e
        .call(
            "POST",
            &format!("/api/items/{parent2_id}/actions"),
            Some(json!({ "action": "drop" })),
        )
        .await;
    assert_eq!(s, 200, "{dropped}");
    eventually(
        "parent drop hook returns linked proposal to resting",
        || async {
            let (_, after_drop) = e.call("GET", &format!("/api/proposals/{id_b}"), None).await;
            after_drop["proposal"]["status"] == "resting"
                && after_drop["proposal"]["started_item_id"].is_null()
        },
    )
    .await;

    // Sanity check StoreError conversion remains unused-free across test assertions.
    let _ = std::marker::PhantomData::<StoreError>;
    e.jobs.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn proposal_pool_security_boundaries_null_clear_and_validation() {
    let e = start_hub().await;

    // Seed a second workspace isolated from `default`.
    let (s, ws_other) = e
        .call(
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "Other WS" })),
        )
        .await;
    assert_eq!(s, 200, "{ws_other}");
    let ws_other_id = ws_other["id"].as_str().unwrap().to_owned();

    // Seed project & party in `default`.
    let proj_default = e
        .store
        .projects()
        .create(
            "default",
            &NewProject {
                name: "Default Project".into(),
                kind: "general".into(),
                path: "/tmp/prop-sec-default".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let party_default = e
        .store
        .write(|w| {
            Contacts::new(w).insert(
                "default",
                &NewParty {
                    kind: "person".into(),
                    name: "Dana".into(),
                    aliases: vec![],
                    rels: vec!["colleague".into()],
                    important: false,
                    note: String::new(),
                    contact_kind: None,
                    org_kind: None,
                    user_id: None,
                    visibility: steve_store::base::Visibility::Workspace,
                    source: "manual".into(),
                    source_ref: None,
                    created_by: "owner".into(),
                },
            )
        })
        .unwrap();

    // Seed a non-owner member in `default`.
    let member_token = "tok_member_proposals_r2";
    let _member_id = steve_store::testkit::hub::api::seed_member_session(
        &e.store,
        "sub_member_prop",
        "Member Bob",
        &["default"],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");

    // Owner updates settings & adds filter rule so there is an undoable settings audit and rule.
    let (s, _) = e
        .call(
            "PUT",
            "/api/proposals/settings",
            Some(json!({
                "weekly_cap_mode": "limit",
                "weekly_cap_limit": 10,
                "weekly_digest_enabled": true
            })),
        )
        .await;
    assert_eq!(s, 200);
    let (s, audits) = e.call("GET", "/api/proposals/audit?limit=10", None).await;
    assert_eq!(s, 200);
    let settings_audit_id = audits["logs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["undo_kind"] == "restore_settings")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (s, rule) = e
        .call(
            "POST",
            "/api/proposals/filter-rules",
            Some(json!({
                "rule_kind": "exclude_maintenance_review",
                "target_value": "",
                "reason": "skip chores"
            })),
        )
        .await;
    assert_eq!(s, 200, "{rule}");
    let rule_id = rule["id"].as_str().unwrap().to_owned();

    // Non-owner gets 403 on settings update, filter-rule create/delete, and RestoreSettings undo.
    let (s, _) = e
        .call_as(
            &member_cookie,
            Some("default"),
            "PUT",
            "/api/proposals/settings",
            Some(json!({
                "weekly_cap_mode": "unlimited",
                "weekly_cap_limit": 35,
                "weekly_digest_enabled": false
            })),
        )
        .await;
    assert_eq!(s, 403);
    let (s, _) = e
        .call_as(
            &member_cookie,
            Some("default"),
            "POST",
            "/api/proposals/filter-rules",
            Some(json!({
                "rule_kind": "exclude_source_kind",
                "target_value": "mail",
                "reason": "nope"
            })),
        )
        .await;
    assert_eq!(s, 403);
    let (s, _) = e
        .call_as(
            &member_cookie,
            Some("default"),
            "DELETE",
            &format!("/api/proposals/filter-rules/{rule_id}"),
            None,
        )
        .await;
    assert_eq!(s, 403);
    let (s, _) = e
        .call_as(
            &member_cookie,
            Some("default"),
            "POST",
            &format!("/api/proposals/audit/{settings_audit_id}/undo"),
            None,
        )
        .await;
    assert_eq!(s, 403);

    // Unsafe source_link & oversized title return 400.
    let (s, _) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Bad link",
                "source_kind": "manual",
                "source_link": "javascript:alert(1)"
            })),
        )
        .await;
    assert_eq!(s, 400);
    let (s, _) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "x".repeat(400),
                "source_kind": "manual"
            })),
        )
        .await;
    assert_eq!(s, 400);

    // Contradictory {take: true, park: true} and oversized why_parked on offer return 400.
    let (s, _) = e
        .call(
            "POST",
            "/api/thread/msg_dummy/offer",
            Some(json!({ "take": true, "park": true })),
        )
        .await;
    assert_eq!(s, 400);
    let (s, _) = e
        .call(
            "POST",
            "/api/thread/msg_dummy/offer",
            Some(json!({
                "take": false,
                "park": true,
                "why_parked": "x".repeat(steve_types::MAX_PROPOSAL_REASON_CHARS + 1)
            })),
        )
        .await;
    assert_eq!(s, 400);

    // Create proposal in `default` with project & wake fields, then PATCH with explicit JSON null.
    let (s, created) = e
        .call(
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Nullable fields proposal",
                "source_kind": "manual",
                "project_id": proj_default.id,
                "proposer_party_id": party_default.id,
                "wake_kind": "date",
                "wake_at": 1_900_000_000_000_i64,
                "wake_condition_label": "next quarter"
            })),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    assert_eq!(created["audit"]["action"], "recorded");
    let pid = created["proposal"]["id"].as_str().unwrap().to_owned();

    let (s, patched) = e
        .call(
            "PATCH",
            &format!("/api/proposals/{pid}"),
            Some(json!({
                "project_id": null,
                "wake_kind": "none",
                "wake_at": null,
                "wake_condition_label": null
            })),
        )
        .await;
    assert_eq!(s, 200, "{patched}");
    assert!(patched["project_id"].is_null());
    assert!(patched["wake_at"].is_null());
    assert_eq!(patched["wake_condition_label"], "");

    // Duplicate proposal_ids in synthesize rejected with 400.
    let (s, _) = e
        .call(
            "POST",
            "/api/proposals/synthesize",
            Some(json!({ "proposal_ids": [pid, pid], "title": "Dup" })),
        )
        .await;
    assert_eq!(s, 400);

    // Cross-workspace requests return 404 (never leak or mutate `default` data).
    let (s, _) = e
        .call_as(
            &e.cookie,
            Some(&ws_other_id),
            "GET",
            &format!("/api/proposals/{pid}"),
            None,
        )
        .await;
    assert_eq!(s, 404);
    let (s, _) = e
        .call_as(
            &e.cookie,
            Some(&ws_other_id),
            "PATCH",
            &format!("/api/proposals/{pid}"),
            Some(json!({ "title": "Hijack" })),
        )
        .await;
    assert_eq!(s, 404);
    let (s, _) = e
        .call_as(
            &e.cookie,
            Some(&ws_other_id),
            "POST",
            &format!("/api/proposals/{pid}/start"),
            Some(json!({})),
        )
        .await;
    assert_eq!(s, 404);
    let (s, _) = e
        .call_as(
            &e.cookie,
            Some(&ws_other_id),
            "GET",
            &format!("/api/parties/{}/proposals", party_default.id),
            None,
        )
        .await;
    assert_eq!(s, 404);
    let (s, _) = e
        .call_as(
            &e.cookie,
            Some(&ws_other_id),
            "POST",
            "/api/proposals",
            Some(json!({
                "title": "Cross-ws project ref",
                "source_kind": "manual",
                "project_id": proj_default.id
            })),
        )
        .await;
    assert_eq!(s, 404);

    // Start twice -> second returns 409 without spawning a second item.
    let (s, first_start) = e
        .call(
            "POST",
            &format!("/api/proposals/{pid}/start"),
            Some(json!({})),
        )
        .await;
    assert_eq!(s, 200, "{first_start}");
    let (s, second_start) = e
        .call(
            "POST",
            &format!("/api/proposals/{pid}/start"),
            Some(json!({})),
        )
        .await;
    assert_eq!(s, 409, "{second_start}");

    // Dismissing an already-started proposal returns 409.
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/proposals/{pid}/dismiss"),
            Some(json!({ "reason": "cannot dismiss started" })),
        )
        .await;
    assert_eq!(s, 409);

    // Pulling a non-observing proposal returns 409.
    let (s, _) = e
        .call("POST", &format!("/api/proposals/{pid}/pull"), None)
        .await;
    assert_eq!(s, 409);

    // Owner undoing the same audit entry twice returns 200 then 409.
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/proposals/audit/{settings_audit_id}/undo"),
            None,
        )
        .await;
    assert_eq!(s, 200);
    let (s, _) = e
        .call(
            "POST",
            &format!("/api/proposals/audit/{settings_audit_id}/undo"),
            None,
        )
        .await;
    assert_eq!(s, 409);

    e.jobs.stop().await;
}
