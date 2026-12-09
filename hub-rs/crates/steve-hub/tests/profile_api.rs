//! Integration tests for `#1208` Attention P4: private owner profile, directory sync,
//! owner controls over synthesized lines & overrides, 9d vs 20d online hours, source exclusion,
//! multi-member privacy isolation, Bot prompt header budget, and metrics.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, header};
use serde_json::{Value, json};
use steve_channel_api::{CapabilityState, DirectorySpec, MessageContent, TenantInfo, WorkLocation};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{delegated_user_capabilities, full_bot_capabilities};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_knowledge::context::{L1_ME_MAX_CHARS, owner_personal_mems};
use steve_knowledge::profile::{build_prompt_header, refresh_member_profile_facts};
use steve_modules::accounts::{Enrichment, TenantHint, enrich, tenant_org_in_system};
use steve_modules::gateway::{Gateway, GatewayError, GatewayOut, Tier};
use steve_modules::{Caller, Modules, Registry};
use steve_store::base::Viewer;
use steve_store::channel_message_repo::v2::{SentOutboundV2, record_sent_v2};
use steve_store::channel_spaces::registration::{Space as RegSpace, create as create_space};
use steve_store::channel_spaces::rows::{by_chat, get as get_space};
use steve_store::connections::v2::save_state as save_conn_v2;
use steve_store::profile::{ProfileFactKey, ProfileFactRow, ProfileFacts};
use steve_store::{Members, Store, WS};
use steve_types::{PROFILE_HEADER_MAX_CHARS, ProfileFactOrigin, ProfileWorkLocation};
use tower::ServiceExt as _;

static NEXT_PORT: AtomicU16 = AtomicU16::new(19_820);

struct ScriptedGateway {
    reply: Mutex<String>,
}

#[async_trait]
impl Gateway for ScriptedGateway {
    async fn run(
        &self,
        _tier: Tier,
        _prompt: &str,
        _timeout: Duration,
    ) -> Result<GatewayOut, GatewayError> {
        let text = self.reply.lock().unwrap().clone();
        Ok(GatewayOut {
            text,
            model: "fixture-fast".into(),
            ..GatewayOut::default()
        })
    }
}

struct TestEnv {
    _home: tempfile::TempDir,
    app: axum::Router,
    cookie: String,
    store: Store,
    modules: Modules,
    gateway: Arc<ScriptedGateway>,
    owner_id: String,
    port: u16,
}

async fn send_req(
    app: &axum::Router,
    port: u16,
    cookie: Option<&str>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, axum::http::HeaderMap, Value) {
    let mut b = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).expect("method"))
        .uri(path)
        .header(header::HOST, format!("127.0.0.1:{port}"));
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let body = if let Some(v) = body {
        b = b.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&v).expect("json body"))
    } else {
        Body::empty()
    };
    let mut req = b.body(body).expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], port))));
    let resp = app.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("read body");
    let text = String::from_utf8_lossy(&bytes);
    (
        status,
        headers,
        serde_json::from_str(&text).unwrap_or_else(|_| Value::String(text.into_owned())),
    )
}

impl TestEnv {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let (status, _, v) =
            send_req(&self.app, self.port, Some(&self.cookie), method, path, body).await;
        (status, v)
    }

    async fn call_with_cookie(
        &self,
        cookie: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let (status, _, v) = send_req(&self.app, self.port, Some(cookie), method, path, body).await;
        (status, v)
    }
}

async fn start_env() -> TestEnv {
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path().to_path_buf();
    let port = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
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
    let orig_mods = w.modules.expect("modules");
    let store = orig_mods.store.clone();
    let gateway = Arc::new(ScriptedGateway {
        reply: Mutex::new("Initial synthesized overview of the owner.".to_owned()),
    });
    let mods = Modules::new(store.clone(), gateway.clone(), Registry::default());
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
        .with_modules(Some(mods.clone()))
        .with_health_watch(w.health_watch);

    let b = st.backend.clone();
    tokio::task::spawn_blocking(move || b.ensure_workspace())
        .await
        .expect("join")
        .expect("ensure workspace");
    st.domain.seed().await.expect("seed");

    let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);
    let (status, headers, body) = send_req(&app, port, None, "GET", "/auth/dev", None).await;
    assert!(
        status == 200 || status == 302 || status == 303,
        "dev login failed: {status} {body}"
    );
    let cookie = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("steve_session="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string())
        .expect("session cookie");

    let owner_id = store
        .read(|r| Members::new(r).owner(WS))
        .expect("read owner")
        .expect("owner present");

    TestEnv {
        _home: home,
        app,
        cookie,
        store,
        modules: mods,
        gateway,
        owner_id,
        port,
    }
}

const DAY_MS: i64 = 86_400_000;

fn is_utc_weekend(epoch_day: i64) -> bool {
    matches!((epoch_day + 4).rem_euclid(7), 0 | 6)
}

fn utc_day_ms(epoch_day: i64, hour: u32, min: u32) -> i64 {
    epoch_day * DAY_MS + i64::from(hour) * 3_600_000 + i64::from(min) * 60_000
}

fn ensure_owner_channel_and_space(
    store: &Store,
    owner_id: &str,
    space_ext: &str,
    space_name: &str,
    now_ms: i64,
) -> (String, String, String) {
    let caller = Caller {
        ws: WS.to_owned(),
        me: owner_id.to_owned(),
    };
    let (conn_id, _party_id) =
        FakeChannel::seed_connection(store, &caller, Some("alex_handle")).expect("seed connection");
    store
        .write(|w| {
            let acc_id = steve_store::Connections(w)
                .get(&conn_id)?
                .expect("connection row")
                .account_id;
            let sys = steve_store::Accounts(w)
                .get(&acc_id)?
                .expect("account row")
                .system_id;
            let _ = create_space(
                w,
                &RegSpace {
                    ws: WS,
                    system: &sys,
                    connection: &conn_id,
                    kind: "group",
                    external: space_ext,
                    name: space_name,
                    member_count: 2,
                    bot_count: Some(0),
                    membership_verified_conn: Some(&conn_id),
                    has_external: false,
                    disclosure: "all",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now: now_ms,
                },
            )?;
            let spaces = by_chat(w, WS, space_ext)?;
            let space_id = spaces.into_iter().next().expect("created space").id;
            Ok::<_, steve_store::StoreError>((conn_id, acc_id, space_id))
        })
        .expect("ensure space")
}

fn seed_proxy_messages(
    store: &Store,
    conn_id: &str,
    acc_id: &str,
    space_id: &str,
    prefix: &str,
    timestamps_and_texts: &[(i64, &str)],
) {
    store
        .write(|w| {
            for (idx, (ts, text)) in timestamps_and_texts.iter().enumerate() {
                let content = MessageContent::plain(*text);
                record_sent_v2(
                    w,
                    &SentOutboundV2 {
                        id: &format!("{prefix}_{idx}"),
                        ws: WS,
                        connection_id: conn_id,
                        space_id,
                        thread_key: None,
                        reply_to_external: None,
                        reply_to_message_id: None,
                        sender_account_id: Some(acc_id),
                        on_behalf: "proxy",
                        content: &content,
                        platform_id: Some(&format!("ext_{prefix}_{idx}")),
                        source_id: None,
                        sent_at: *ts,
                    },
                )?;
            }
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("seed proxy messages");
}

#[tokio::test]
async fn directory_fixture_populates_bot_prompt_header_under_300_chars_with_rules_and_prefs() {
    let env = start_env().await;
    let now = env.modules.clock.now();

    let (conn_id, acc_id, space_id) = ensure_owner_channel_and_space(
        &env.store,
        &env.owner_id,
        "ext_sp_eng",
        "Platform Chat",
        now,
    );

    // Seed enterprise directory capability (`provides_work_location = true`), works_at, timezone, and facts.
    let mut caps = delegated_user_capabilities();
    caps.directory = CapabilityState::available(DirectorySpec {
        supports_self_context: true,
        supports_people_lookup: true,
        supports_department_list: false,
        supports_department_members: false,
        supports_search: false,
        provides_reporting_line: true,
        provides_work_location: true,
        max_page_limit: 50,
    });
    let mut tenant = TenantInfo::enterprise("acme-realm", "Acme Labs");
    tenant.verified_domains = vec!["acme.example".to_owned()];

    env.store
        .write(|w| {
            let org_id = tenant_org_in_system(
                w,
                WS,
                &env.owner_id,
                "example_chat",
                "Example Chat",
                "v2_directory",
                &TenantHint {
                    key: "example_chat:acme-realm".to_owned(),
                    own: true,
                    name: Some("Acme Labs".to_owned()),
                    seen_in: None,
                },
                &tenant.verified_domains,
            )
            .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))?;
            let _ = save_conn_v2(
                w,
                WS,
                &conn_id,
                steve_channel_api::AccountMode::DelegatedUser,
                &tenant,
                Some(&org_id),
                &caps,
                now,
            )?;
            let _ = enrich(
                w,
                &[],
                WS,
                &env.owner_id,
                &acc_id,
                &Enrichment {
                    org_id: Some(org_id),
                    dept: Some("Engineering / Platform".to_owned()),
                    title: Some("Staff Engineer".to_owned()),
                    directory: true,
                    source_label: Some("v2_directory".to_owned()),
                    ..Default::default()
                },
            )
            .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))?;

            ProfileFacts(w).upsert(&ProfileFactRow {
                workspace_id: WS.to_owned(),
                user_id: env.owner_id.clone(),
                field: ProfileFactKey::DirectoryWorkLocation,
                origin_class: ProfileFactOrigin::DirectorySync,
                value_json: serde_json::to_string(&ProfileWorkLocation {
                    city: Some("Zurich".to_owned()),
                    region: None,
                    country_code: Some("CH".to_owned()),
                    site: None,
                })
                .unwrap(),
                computed_at: now,
                sample_days: 0,
                updated_at: now,
            })?;
            ProfileFacts(w).upsert(&ProfileFactRow {
                workspace_id: WS.to_owned(),
                user_id: env.owner_id.clone(),
                field: ProfileFactKey::DirectoryDepartmentChain,
                origin_class: ProfileFactOrigin::DirectorySync,
                value_json: serde_json::to_string(&vec![
                    "Engineering".to_owned(),
                    "Platform".to_owned(),
                ])
                .unwrap(),
                computed_at: now,
                sample_days: 0,
                updated_at: now,
            })?;
            ProfileFacts(w).upsert(&ProfileFactRow {
                workspace_id: WS.to_owned(),
                user_id: env.owner_id.clone(),
                field: ProfileFactKey::DirectoryManager,
                origin_class: ProfileFactOrigin::DirectorySync,
                value_json: serde_json::to_string("Maya Chen").unwrap(),
                computed_at: now,
                sample_days: 0,
                updated_at: now,
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("seed directory");

    // Set owner name + timezone + seed 20 active weekdays within the last 28 days.
    let (st_patch, _) = env
        .call(
            "PATCH",
            "/api/me/profile/fields",
            Some(json!({
                "name": { "value": "Alex Rivera" },
                "timezone": "Europe/Zurich"
            })),
        )
        .await;
    assert_eq!(st_patch, 200);

    let today_utc = now.div_euclid(DAY_MS);
    let mut day_cursor = today_utc;
    let mut events = Vec::new();
    let mut weekdays_seeded = 0usize;
    while weekdays_seeded < 20 {
        if !is_utc_weekend(day_cursor) {
            if day_cursor == today_utc {
                let day_start = day_cursor * DAY_MS;
                let span = now - day_start;
                for offset in [0, span / 2, span] {
                    events.push((
                        day_start + offset,
                        "Let us ship the contract tests cleanly.",
                    ));
                }
            } else {
                for hr in [9u32, 11, 14, 17, 19] {
                    events.push((
                        utc_day_ms(day_cursor, hr, 0),
                        "Let us ship the contract tests cleanly.",
                    ));
                }
            }
            weekdays_seeded += 1;
        }
        day_cursor -= 1;
    }
    seed_proxy_messages(&env.store, &conn_id, &acc_id, &space_id, "eng", &events);

    // Seed Rules & Preferences in `me.md`.
    let (st1, _) = env
        .call(
            "POST",
            "/api/me/profile/lines",
            Some(json!({ "section": "rule", "text": "Never push directly to main without CI." })),
        )
        .await;
    assert_eq!(st1, 200);
    let (st2, _) = env
        .call(
            "POST",
            "/api/me/profile/lines",
            Some(json!({ "section": "preference", "text": "Keep pull request summaries concise with bullet points." })),
        )
        .await;
    assert_eq!(st2, 200);

    let (rst, refreshed) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": false })),
        )
        .await;
    assert_eq!(rst, 200);
    assert_eq!(refreshed["profile"]["has_directory_plugin"], json!(true));
    assert_eq!(
        refreshed["profile"]["title"]["value"],
        json!("Staff Engineer")
    );
    assert_eq!(refreshed["profile"]["manager"]["value"], json!("Maya Chen"));
    assert_eq!(
        refreshed["profile"]["work_location"]["value"]["city"],
        json!("Zurich")
    );
    assert_eq!(
        refreshed["profile"]["timezone"]["iana"],
        json!("Europe/Zurich")
    );
    assert_eq!(
        refreshed["profile"]["online_hours"]["status"],
        json!("available")
    );

    // Assemble real Bot personal context and verify header + rules + prefs all fit inside budget.
    let (hits, prompt) = env
        .store
        .read(|r| {
            owner_personal_mems(r, &Viewer::bare(WS, &env.owner_id), now)
                .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))
        })
        .expect("owner_personal_mems");

    let first_para = prompt.split("\n\n").next().unwrap_or("");
    assert!(
        first_para.chars().count() <= PROFILE_HEADER_MAX_CHARS,
        "header too long: {first_para}"
    );
    assert!(first_para.starts_with("Owner: Alex Rivera"));
    assert!(first_para.contains("Staff Engineer"));
    assert!(first_para.contains("Engineering / Platform"));
    assert!(first_para.contains("Zurich"));
    assert!(first_para.contains("Europe/Zurich"));
    assert!(first_para.contains("local time "));
    assert!(first_para.contains("usually online: weekdays "));
    assert!(!hits.is_empty());
    assert!(prompt.contains("Never push directly to main without CI."));
    assert!(prompt.contains("Keep pull request summaries concise with bullet points."));
    assert!(
        prompt.chars().count() <= L1_ME_MAX_CHARS + 500,
        "unexpectedly huge prompt: {prompt}"
    );
    let _ = full_bot_capabilities();
    let _ = WorkLocation::default();
}

#[tokio::test]
async fn manual_profile_works_without_any_directory_plugin() {
    let env = start_env().await;
    let now = env.modules.clock.now();

    let (st0, init) = env.call("GET", "/api/me/profile", None).await;
    assert_eq!(st0, 200);
    assert_eq!(init["has_directory_plugin"], json!(false));

    let (st1, patched) = env
        .call(
            "PATCH",
            "/api/me/profile/fields",
            Some(json!({
                "name": { "value": "Jordan Lee" },
                "title": { "value": "Product Lead" },
                "department": { "chain": ["Product", "Core"] },
                "manager": { "value": "Taylor Kim" },
                "work_location": { "value": { "city": "Berlin", "country_code": "DE" } },
                "timezone": "Europe/Berlin",
                "online_hours": {
                    "weekdays": { "start_minute": 570, "end_minute": 1110 }
                },
                "languages": {
                    "shares": [{ "code": "en", "share_pct": 80, "message_count": 40 }]
                },
                "help_with": ["API design reviews"],
                "interests": ["Distributed storage"]
            })),
        )
        .await;
    assert_eq!(st1, 200, "patch failed: {patched}");
    assert_eq!(patched["name"]["value"], json!("Jordan Lee"));
    assert_eq!(patched["name"]["overridden"], json!(true));
    assert_eq!(patched["title"]["value"], json!("Product Lead"));
    assert_eq!(patched["department"]["chain"], json!(["Product", "Core"]));
    assert_eq!(patched["manager"]["value"], json!("Taylor Kim"));
    assert_eq!(patched["work_location"]["value"]["city"], json!("Berlin"));
    assert_eq!(patched["online_hours"]["status"], json!("owner_override"));
    assert_eq!(patched["help_with"], json!(["API design reviews"]));
    assert_eq!(patched["interests"], json!(["Distributed storage"]));

    let (_, prompt) = env
        .store
        .read(|r| {
            owner_personal_mems(r, &Viewer::bare(WS, &env.owner_id), now)
                .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))
        })
        .unwrap();
    assert!(prompt.contains("Jordan Lee"));
    assert!(prompt.contains("Product Lead"));
    assert!(prompt.contains("Berlin"));
    assert!(prompt.contains("Europe/Berlin"));
    assert!(prompt.contains("09:30\u{2013}18:30"));
}

#[tokio::test]
async fn owner_controls_edit_proposes_and_delete_tombstones_survive_resynthesis() {
    let env = start_env().await;

    // Add a Rule so overview synthesis has active atomic content.
    let (st, _) = env
        .call(
            "POST",
            "/api/me/profile/lines",
            Some(json!({ "section": "rule", "text": "Always attach reproducible check outputs." })),
        )
        .await;
    assert_eq!(st, 200);

    // 1. Initial synthesis creates unpinned Overview.
    *env.gateway.reply.lock().unwrap() =
        "Engineer who insists on reproducible checks across every repository.".to_owned();
    let (st1, res1) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": true })),
        )
        .await;
    assert_eq!(st1, 200, "refresh1: {res1}");
    assert_eq!(res1["synthesis_status"], json!("updated"));
    let ov = &res1["profile"]["who_i_am"][0];
    let ov_id = ov["id"].as_str().unwrap().to_owned();
    assert_eq!(ov["pinned"], json!(false));

    // 2. Owner edits the synthesized line -> origin_class=owner_edited and pinned=true.
    let (st2, edited) = env
        .call(
            "PATCH",
            &format!("/api/me/profile/lines/{ov_id}"),
            Some(json!({ "text": "Systems engineer focused on verifiable contracts." })),
        )
        .await;
    assert_eq!(st2, 200, "patch line: {edited}");
    assert_eq!(edited["who_i_am"][0]["origin_class"], json!("owner_edited"));
    assert_eq!(edited["who_i_am"][0]["pinned"], json!(true));
    assert_eq!(
        edited["who_i_am"][0]["text"],
        json!("Systems engineer focused on verifiable contracts.")
    );

    // 3. Re-running synthesis must NOT overwrite; instead creates a proposal.
    *env.gateway.reply.lock().unwrap() =
        "Staff builder focused on automated release verification.".to_owned();
    let (st3, res3) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": true })),
        )
        .await;
    assert_eq!(st3, 200);
    assert_eq!(res3["synthesis_status"], json!("proposed"));
    assert_eq!(
        res3["profile"]["who_i_am"][0]["text"],
        json!("Systems engineer focused on verifiable contracts.")
    );
    let proposals = res3["profile"]["who_i_am"][0]["pending_proposals"]
        .as_array()
        .unwrap();
    assert_eq!(proposals.len(), 1);
    let prop_id = proposals[0]["id"].as_str().unwrap().to_owned();

    // Dismissing clears proposal while keeping owner's text.
    let (st4, dismissed) = env
        .call(
            "POST",
            &format!("/api/me/profile/proposals/{prop_id}/dismiss"),
            None,
        )
        .await;
    assert_eq!(st4, 200);
    assert!(
        dismissed["who_i_am"][0]["pending_proposals"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        dismissed["who_i_am"][0]["text"],
        json!("Systems engineer focused on verifiable contracts.")
    );

    // Re-run synthesis with new candidate and apply it -> updates text!
    *env.gateway.reply.lock().unwrap() =
        "Platform maintainer prioritizing verifiable releases.".to_owned();
    let (st5, res5) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": true })),
        )
        .await;
    assert_eq!(st5, 200);
    let prop2_id = res5["profile"]["who_i_am"][0]["pending_proposals"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (st6, applied) = env
        .call(
            "POST",
            &format!("/api/me/profile/proposals/{prop2_id}/apply"),
            None,
        )
        .await;
    assert_eq!(st6, 200, "apply proposal: {applied}");
    assert_eq!(
        applied["who_i_am"][0]["text"],
        json!("Platform maintainer prioritizing verifiable releases.")
    );

    // 4. Delete the line -> re-running synthesis with the same text must keep it deleted!
    let (st7, deleted) = env
        .call("DELETE", &format!("/api/me/profile/lines/{ov_id}"), None)
        .await;
    assert_eq!(st7, 200);
    assert!(deleted["who_i_am"].as_array().unwrap().is_empty());

    let (st8, res8) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": true })),
        )
        .await;
    assert_eq!(st8, 200);
    assert_eq!(res8["synthesis_status"], json!("tombstoned"));
    assert!(res8["profile"]["who_i_am"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn online_hours_nine_vs_twenty_days_override_and_source_exclusion() {
    let env = start_env().await;
    let now = env.modules.clock.now();
    let today = now.div_euclid(DAY_MS);

    let (conn_id, acc_id, sp_work) =
        ensure_owner_channel_and_space(&env.store, &env.owner_id, "ext_work", "Work Space", now);
    let (_, _, sp_side) =
        ensure_owner_channel_and_space(&env.store, &env.owner_id, "ext_side", "Side Space", now);

    // Actually `sp_work` and `sp_side` may belong to separate seeded connections; let's collect each space's acc/conn cleanly!
    let (sp_side_conn, sp_side_acc) = env
        .store
        .read(|r| {
            let s = get_space(r, &sp_side)?.expect("side space");
            let c = steve_store::Connections(r)
                .get(&s.connection_id)?
                .expect("side conn");
            Ok::<_, steve_store::StoreError>((s.connection_id, c.account_id))
        })
        .unwrap();

    let (st_tz, _) = env
        .call(
            "PATCH",
            "/api/me/profile/fields",
            Some(json!({ "timezone": "UTC" })),
        )
        .await;
    assert_eq!(st_tz, 200);

    // Seed 9 active days in `sp_work`, plus 11 separate weekdays in `sp_side`.
    let mut work_events = Vec::new();
    let mut side_events = Vec::new();
    let mut cursor = today;
    let mut seeded = 0usize;
    while seeded < 20 {
        if !is_utc_weekend(cursor) {
            if seeded < 9 {
                if cursor == today {
                    let day_start = cursor * DAY_MS;
                    let span = now - day_start;
                    for offset in [0, span / 2, span] {
                        work_events.push((day_start + offset, "Morning review update."));
                    }
                } else {
                    for hr in [9u32, 12, 17] {
                        work_events.push((utc_day_ms(cursor, hr, 0), "Morning review update."));
                    }
                }
            } else {
                for hr in [10u32, 14, 18] {
                    side_events.push((utc_day_ms(cursor, hr, 0), "Design sync notes."));
                }
            }
            seeded += 1;
        }
        cursor -= 1;
    }

    seed_proxy_messages(&env.store, &conn_id, &acc_id, &sp_work, "wrk", &work_events);

    let (s9, r9) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": false })),
        )
        .await;
    assert_eq!(s9, 200);
    assert_eq!(
        r9["profile"]["online_hours"]["status"],
        json!("not_enough_data")
    );
    assert_eq!(r9["profile"]["online_hours"]["sample_days"], json!(9));
    let header9 = r9["profile"]["prompt_header_preview"]
        .as_str()
        .unwrap_or("");
    assert!(!header9.contains("usually online:"));

    seed_proxy_messages(
        &env.store,
        &sp_side_conn,
        &sp_side_acc,
        &sp_side,
        "sid",
        &side_events,
    );
    let (s20, r20) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": false })),
        )
        .await;
    assert_eq!(s20, 200);
    assert_eq!(r20["profile"]["online_hours"]["status"], json!("available"));
    assert_eq!(r20["profile"]["online_hours"]["sample_days"], json!(20));
    assert!(r20["profile"]["online_hours"]["windows"]["weekdays"].is_object());

    // Source exclusion: excluding `sp_side` drops active days back below 10 while keeping `sp_side` listed!
    let (sx, rx) = env
        .call(
            "PUT",
            "/api/me/profile/sources",
            Some(json!({
                "kind": "channel_space",
                "source_id": sp_side,
                "excluded": true
            })),
        )
        .await;
    assert_eq!(sx, 200);
    assert_eq!(rx["online_hours"]["status"], json!("not_enough_data"));
    assert_eq!(rx["online_hours"]["sample_days"], json!(9));
    let sources = rx["data_sources"].as_array().unwrap();
    let excluded_entry = sources
        .iter()
        .find(|s| s["source_id"] == sp_side)
        .expect("excluded source stays listed");
    assert_eq!(excluded_entry["excluded"], json!(true));
    assert_eq!(excluded_entry["message_count"], json!(33));

    // Owner override stops recomputation until explicitly cleared.
    let (sov, rov) = env
        .call(
            "PATCH",
            "/api/me/profile/fields",
            Some(json!({
                "online_hours": {
                    "weekdays": { "start_minute": 540, "end_minute": 1080 }
                }
            })),
        )
        .await;
    assert_eq!(sov, 200);
    assert_eq!(rov["online_hours"]["status"], json!("owner_override"));

    let (sr, rr) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": false })),
        )
        .await;
    assert_eq!(sr, 200);
    assert_eq!(
        rr["profile"]["online_hours"]["status"],
        json!("owner_override")
    );
    assert_eq!(
        rr["profile"]["online_hours"]["windows"]["weekdays"],
        json!({ "start_minute": 540, "end_minute": 1080 })
    );

    // Clear override -> falls back to recomputed (currently `not_enough_data` since `sp_side` excluded).
    let (scl, rcl) = env
        .call(
            "PATCH",
            "/api/me/profile/fields",
            Some(json!({ "online_hours": { "clear_override": true } })),
        )
        .await;
    assert_eq!(scl, 200);
    assert_eq!(rcl["online_hours"]["status"], json!("not_enough_data"));
}

#[tokio::test]
async fn multi_member_workspace_isolates_profile_and_blocks_non_owner_memory_edits() {
    let env = start_env().await;

    let (st1, _) = env
        .call(
            "POST",
            "/api/me/profile/lines",
            Some(json!({ "section": "rule", "text": "Owner private negotiating floor." })),
        )
        .await;
    assert_eq!(st1, 200);
    let (st2, _) = env
        .call(
            "PATCH",
            "/api/me/profile/fields",
            Some(json!({ "help_with": ["Owner confidential topic"] })),
        )
        .await;
    assert_eq!(st2, 200);

    // Seed second non-owner workspace member + session cookie using Store repos.
    let member_b = env
        .store
        .users()
        .create(
            "member_b",
            "Sam Patel",
            Some("sam@example.invalid"),
            "member",
        )
        .expect("create member_b");
    let token_b = "tok_member_b_secret";
    env.store
        .auth_sessions()
        .create(&member_b, token_b, 86_400_000)
        .expect("create member_b session");
    let cookie_b = format!("steve_session={token_b}");

    let (sb_get, vb_get) = env
        .call_with_cookie(&cookie_b, "GET", "/api/me/profile", None)
        .await;
    assert_eq!(sb_get, 200);
    assert_eq!(vb_get["user_id"], json!(member_b));
    assert_eq!(vb_get["name"]["value"], json!("Sam Patel"));
    assert_eq!(vb_get["can_edit_memory"], json!(false));
    assert!(vb_get["rules"].as_array().unwrap().is_empty());
    assert!(vb_get["help_with"].as_array().unwrap().is_empty());

    let (sb_post, _) = env
        .call_with_cookie(
            &cookie_b,
            "POST",
            "/api/me/profile/lines",
            Some(json!({ "section": "rule", "text": "Unauthorized write attempt." })),
        )
        .await;
    assert_eq!(sb_post, 403);
}

#[test]
fn all_four_profile_metrics_record_under_local_recorder() {
    use metrics::{
        Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit,
    };

    #[derive(Default)]
    struct CountingRecorder {
        names: Mutex<Vec<String>>,
    }
    struct NoopCounter;
    impl metrics::CounterFn for NoopCounter {
        fn increment(&self, _: u64) {}
        fn absolute(&self, _: u64) {}
    }
    struct NoopGauge;
    impl metrics::GaugeFn for NoopGauge {
        fn increment(&self, _: f64) {}
        fn decrement(&self, _: f64) {}
        fn set(&self, _: f64) {}
    }
    struct NoopHist;
    impl metrics::HistogramFn for NoopHist {
        fn record(&self, _: f64) {}
    }
    impl Recorder for CountingRecorder {
        fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}
        fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
            self.names.lock().unwrap().push(key.name().to_owned());
            Counter::from_arc(Arc::new(NoopCounter))
        }
        fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
            self.names.lock().unwrap().push(key.name().to_owned());
            Gauge::from_arc(Arc::new(NoopGauge))
        }
        fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
            self.names.lock().unwrap().push(key.name().to_owned());
            Histogram::from_arc(Arc::new(NoopHist))
        }
    }

    let rec = CountingRecorder::default();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    metrics::with_local_recorder(&rec, || {
        rt.block_on(async {
            let env = start_env().await;
            let now = env.modules.clock.now();
            refresh_member_profile_facts(&env.store, WS, &env.owner_id, now).unwrap();

            let (st, _, _) = send_req(
                &env.app,
                env.port,
                Some(&env.cookie),
                "PATCH",
                "/api/me/profile/fields",
                Some(json!({ "title": { "value": "Principal Engineer" } })),
            )
            .await;
            assert_eq!(st, 200);

            let header = env
                .store
                .read(|r| {
                    build_prompt_header(r, WS, &env.owner_id, now)
                        .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))
                })
                .unwrap();
            assert!(header.is_some());
        });
    });

    let seen = rec.names.lock().unwrap();
    for expected in [
        "steve_profile_facts_compute_seconds",
        "steve_profile_field_updates_total",
        "steve_profile_header_chars",
        "steve_profile_owner_overrides_total",
    ] {
        assert!(
            seen.iter().any(|n| n == expected),
            "missing metric {expected} in {seen:?}"
        );
    }
}

#[tokio::test]
async fn multi_member_privacy_isolates_activity_mail_focus_and_results() {
    use steve_store::Contacts;
    use steve_store::digest::{Matters, TodoFields, TodoInput, Todos};
    use steve_store::mail::{MessageRow, ThreadRow, insert_message, insert_thread};
    use steve_store::{Items, LifecycleWrite, NewItem, lifecycle_write_in};
    use steve_types::{ItemOrigin, ItemPhase, RequestedBy};

    let env = start_env().await;
    let now = env.modules.clock.now();
    let member2_id = env
        .store
        .users()
        .create("sub_m2", "Bob Member", Some("bob@acme.example"), "member")
        .expect("create second member");
    let (conn_id, _owner_acc, space_id) = ensure_owner_channel_and_space(
        &env.store,
        &env.owner_id,
        "ext_sp_multi",
        "Shared Team Chat",
        now,
    );

    let today_utc = now.div_euclid(DAY_MS);
    let mut weekday_ts = Vec::new();
    let mut day_cursor = today_utc - 1;
    while weekday_ts.len() < 20 {
        if !is_utc_weekend(day_cursor) {
            weekday_ts.push(day_cursor);
        }
        day_cursor -= 1;
    }

    let m2_party = env
        .store
        .read(|r| Contacts::new(r).user_party(WS, &member2_id))
        .expect("member2 party query")
        .expect("member2 party exists");

    env.store
        .write(|w| {
            // Channel outbound messages sent in owner's space WITHOUT sender attribution (`sender_account_id: None`)
            // must NOT be attributed to owner in a multi-member workspace.
            for (idx, day) in weekday_ts.iter().enumerate() {
                let ts = utc_day_ms(*day, 12, 0);
                let content = MessageContent::plain("Shared team ping");
                record_sent_v2(
                    w,
                    &SentOutboundV2 {
                        id: &format!("anon_out_{idx}"),
                        ws: WS,
                        connection_id: &conn_id,
                        space_id: &space_id,
                        thread_key: None,
                        reply_to_external: None,
                        reply_to_message_id: None,
                        sender_account_id: None,
                        on_behalf: "proxy",
                        content: &content,
                        platform_id: Some(&format!("ext_anon_out_{idx}")),
                        source_id: None,
                        sent_at: ts,
                    },
                )?;
            }

            // Mail thread created by owner / using owner's connection, but individual outbound mail has
            // explicit `from_party_id = m2_party`: must NOT be attributed to owner even in owner's thread.
            insert_thread(
                w,
                &ThreadRow {
                    id: "mt_multi_1".into(),
                    workspace_id: WS.into(),
                    connection_id: conn_id.clone(),
                    thread_key: "tk_multi_1".into(),
                    subject: "Shared mailbox".into(),
                    last_at: now,
                    count: 20,
                    unread: 0,
                    participants: vec![],
                    state: "open".into(),
                    visibility: "workspace".into(),
                    created_by: env.owner_id.clone(),
                },
                now,
            )?;
            for (idx, day) in weekday_ts.iter().enumerate() {
                let ts = utc_day_ms(*day, 15, 0);
                insert_message(
                    w,
                    &MessageRow {
                        id: format!("mm_out_{idx}"),
                        workspace_id: WS.into(),
                        connection_id: conn_id.clone(),
                        thread_id: "mt_multi_1".into(),
                        ext_id: format!("ext_mm_{idx}"),
                        message_id: None,
                        in_reply_to: None,
                        refs: vec![],
                        folders: vec!["SENT".into()],
                        flags: vec!["seen".into()],
                        direction: "out".into(),
                        from_addr: "bob@acme.example".into(),
                        from_name: "Bob Member".into(),
                        from_account_id: None,
                        from_party_id: Some(m2_party.clone()),
                        reply_to: None,
                        to_addrs: json!([]),
                        cc_addrs: json!([]),
                        subject: "Shared mailbox".into(),
                        snippet: "Sent by Bob".into(),
                        date: ts,
                        size: 128,
                        has_attachments: false,
                        bulk: false,
                        body_text: Some("Sent by Bob".into()),
                        body_new: None,
                        has_html: false,
                        raw_path: None,
                        purged: None,
                        event_id: None,
                        status: "sent".into(),
                        created: ts,
                    },
                )?;
            }

            // Open & closed goals: owner's vs member2's.
            let _owner_open_goal = Todos(w).insert(TodoInput {
                ws: WS,
                owner: &env.owner_id,
                fields: &TodoFields {
                    kind: "goal".into(),
                    text: "Owner Active Goal".into(),
                    ..Default::default()
                },
                origin: steve_types::TodoOrigin::requested_owner(),
                writer: "you",
                packet: None,
                inferred_kind: None,
                sync: Default::default(),
                now,
            })?;
            let _m2_open_goal = Todos(w).insert(TodoInput {
                ws: WS,
                owner: &member2_id,
                fields: &TodoFields {
                    kind: "goal".into(),
                    text: "Member2 Secret Open Goal".into(),
                    ..Default::default()
                },
                origin: steve_types::TodoOrigin::requested_owner(),
                writer: "you",
                packet: None,
                inferred_kind: None,
                sync: Default::default(),
                now,
            })?;
            let owner_done_goal = Todos(w).insert(TodoInput {
                ws: WS,
                owner: &env.owner_id,
                fields: &TodoFields {
                    kind: "goal".into(),
                    text: "Owner Completed Goal".into(),
                    ..Default::default()
                },
                origin: steve_types::TodoOrigin::requested_owner(),
                writer: "you",
                packet: None,
                inferred_kind: None,
                sync: Default::default(),
                now,
            })?;
            Todos(w).set_state(WS, &owner_done_goal, "done", None, now)?;
            let m2_done_goal = Todos(w).insert(TodoInput {
                ws: WS,
                owner: &member2_id,
                fields: &TodoFields {
                    kind: "goal".into(),
                    text: "Member2 Secret Completed Goal".into(),
                    ..Default::default()
                },
                origin: steve_types::TodoOrigin::requested_owner(),
                writer: "you",
                packet: None,
                inferred_kind: None,
                sync: Default::default(),
                now,
            })?;
            Todos(w).set_state(WS, &m2_done_goal, "done", None, now)?;

            // Completed items: owner's vs member2's.
            let owner_item = Items::create_in(
                w,
                WS,
                &NewItem {
                    title: "Owner Completed Task".into(),
                    goal: "Owner goal".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![],
                    requested_by: Some(env.owner_id.clone()),
                    title_fallback: false,
                    origin: ItemOrigin::Requested {
                        by: RequestedBy::Member {
                            id: env.owner_id.clone(),
                        },
                    },
                },
            )?;
            lifecycle_write_in(
                w,
                &owner_item.id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: None,
                    closing: None,
                    closed_at: Some(now),
                    closed_reason: Some("done".into()),
                },
            )?;
            let m2_item = Items::create_in(
                w,
                WS,
                &NewItem {
                    title: "Member2 Private Task".into(),
                    goal: "Bob goal".into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![],
                    requested_by: Some(member2_id.clone()),
                    title_fallback: false,
                    origin: ItemOrigin::Requested {
                        by: RequestedBy::Member {
                            id: member2_id.clone(),
                        },
                    },
                },
            )?;
            lifecycle_write_in(
                w,
                &m2_item.id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: None,
                    closing: None,
                    closed_at: Some(now),
                    closed_reason: Some("done".into()),
                },
            )?;

            // Open & done matters: owner's vs member2's.
            let _owner_open_matter =
                Matters(w).create(WS, "Owner Active Matter", &env.owner_id, now)?;
            let _m2_open_matter =
                Matters(w).create(WS, "Member2 Secret Matter", &member2_id, now)?;
            let owner_done_matter =
                Matters(w).create(WS, "Owner Done Matter", &env.owner_id, now)?;
            Matters(w).set_state(&owner_done_matter, "done", now)?;
            let m2_done_matter =
                Matters(w).create(WS, "Member2 Secret Done Matter", &member2_id, now)?;
            Matters(w).set_state(&m2_done_matter, "done", now)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("seed multi-member fixtures");

    let (st, res) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": false })),
        )
        .await;
    assert_eq!(st, 200, "refresh: {res}");
    let p = &res["profile"];

    // Neither unattributed channel outbound nor Bob's explicit-from mail counts for owner
    // (the 20 seeded past weekdays must be excluded, leaving at most today's `user.create` audit day).
    assert_eq!(p["online_hours"]["status"], json!("not_enough_data"));
    assert_eq!(p["online_hours"]["sample_days"], json!(1));

    let focus_titles: Vec<&str> = p["current_focus"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x["title"].as_str())
        .collect();
    assert!(
        focus_titles.contains(&"Owner Active Goal"),
        "{focus_titles:?}"
    );
    assert!(
        focus_titles.contains(&"Owner Active Matter"),
        "{focus_titles:?}"
    );
    assert!(
        !focus_titles.contains(&"Member2 Secret Open Goal"),
        "{focus_titles:?}"
    );
    assert!(
        !focus_titles.contains(&"Member2 Secret Matter"),
        "{focus_titles:?}"
    );

    let result_titles: Vec<&str> = p["recent_results"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|x| x["title"].as_str())
        .collect();
    assert!(
        result_titles.contains(&"Owner Completed Goal"),
        "{result_titles:?}"
    );
    assert!(
        result_titles.contains(&"Owner Completed Task"),
        "{result_titles:?}"
    );
    assert!(
        result_titles.contains(&"Owner Done Matter"),
        "{result_titles:?}"
    );
    assert!(
        !result_titles.contains(&"Member2 Secret Completed Goal"),
        "{result_titles:?}"
    );
    assert!(
        !result_titles.contains(&"Member2 Private Task"),
        "{result_titles:?}"
    );
    assert!(
        !result_titles.contains(&"Member2 Secret Done Matter"),
        "{result_titles:?}"
    );
}

#[tokio::test]
async fn create_line_clears_tombstone_and_read_only_source_returns_4xx() {
    use steve_store::base::{Level, Visibility};
    use steve_store::knowledge::{Documents, SourceRole, WriteMode};

    // Part A: delete -> recreate identical text succeeds (tombstone cleared by explicit owner add).
    let env = start_env().await;
    let rule_text = "Always include regression verification commands before delivery.";
    let (st_add1, v1) = env
        .call(
            "POST",
            "/api/me/profile/lines",
            Some(json!({ "section": "rule", "text": rule_text })),
        )
        .await;
    assert_eq!(st_add1, 200, "initial add: {v1}");
    let line_id = v1["rules"][0]["id"].as_str().unwrap().to_owned();

    let (st_del, v_del) = env
        .call("DELETE", &format!("/api/me/profile/lines/{line_id}"), None)
        .await;
    assert_eq!(st_del, 200, "delete: {v_del}");
    assert!(v_del["rules"].as_array().unwrap().is_empty());

    let (st_add2, v2) = env
        .call(
            "POST",
            "/api/me/profile/lines",
            Some(json!({ "section": "rule", "text": rule_text })),
        )
        .await;
    assert_eq!(st_add2, 200, "recreate after delete: {v2}");
    assert_eq!(v2["rules"].as_array().unwrap().len(), 1);
    assert_eq!(v2["rules"][0]["text"], json!(rule_text));

    // Part B: read-only memory source refuses POST /api/me/profile/lines with 4xx (not 200).
    let ro_env = start_env().await;
    let now = ro_env.modules.clock.now();
    let ro_path = ro_env._home.path().join("ro-context");
    std::fs::create_dir_all(&ro_path).expect("mkdir ro-context");
    ro_env
        .store
        .write(|w| {
            Documents(w).insert_source(
                "ks_ro_only",
                WS,
                "folder",
                "ReadOnly Memory Source",
                &json!({ "path": ro_path.to_string_lossy() }),
                &Visibility::Private,
                Level::Reasoning,
                SourceRole::Memory,
                WriteMode::ReadOnly,
                &ro_env.owner_id,
                now,
            )
        })
        .expect("seed read-only memory source");

    let (st_ro, v_ro) = ro_env
        .call(
            "POST",
            "/api/me/profile/lines",
            Some(json!({ "section": "rule", "text": "Cannot write into read-only folder." })),
        )
        .await;
    assert!(
        (400..500).contains(&st_ro),
        "expected 4xx on read-only source, got {st_ro}: {v_ro}"
    );
}

#[tokio::test]
async fn fields_patch_atomic_timezone_recomputes_online_hours_and_rejects_dup_languages() {
    let env = start_env().await;
    let now = env.modules.clock.now();
    let (conn_id, acc_id, space_id) =
        ensure_owner_channel_and_space(&env.store, &env.owner_id, "ext_sp_tz", "TZ Chat", now);

    let today_utc = now.div_euclid(DAY_MS);
    let mut events = Vec::new();
    let mut weekdays_seeded = 0usize;
    let mut day_cursor = today_utc - 1;
    while weekdays_seeded < 20 {
        if !is_utc_weekend(day_cursor) {
            for hr in [1u32, 3, 5, 7, 9] {
                events.push((
                    utc_day_ms(day_cursor, hr, 0),
                    "Checking UTC morning build logs.",
                ));
            }
            weekdays_seeded += 1;
        }
        day_cursor -= 1;
    }
    seed_proxy_messages(&env.store, &conn_id, &acc_id, &space_id, "tz", &events);

    let (st_utc, _) = env
        .call(
            "PATCH",
            "/api/me/profile/fields",
            Some(json!({ "timezone": "UTC" })),
        )
        .await;
    assert_eq!(st_utc, 200);

    let (st_ref, res_ref) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": false })),
        )
        .await;
    assert_eq!(st_ref, 200, "refresh: {res_ref}");
    let utc_start = res_ref["profile"]["online_hours"]["windows"]["weekdays"]["start_minute"]
        .as_u64()
        .expect("utc start_minute");
    assert!(
        utc_start <= 300,
        "expected UTC start <= 300, got {utc_start}"
    );
    let initial_tz = res_ref["profile"]["timezone"]["iana"]
        .as_str()
        .expect("initial timezone")
        .to_owned();
    assert_eq!(initial_tz, "UTC");

    // Case-insensitive duplicate `languages.shares[].code` alongside valid `timezone` must fail atomically (400).
    let (st_bad, res_bad) = env
        .call(
            "PATCH",
            "/api/me/profile/fields",
            Some(json!({
                "timezone": "America/New_York",
                "languages": {
                    "shares": [
                        { "code": "en", "share_pct": 60, "message_count": 60 },
                        { "code": "EN", "share_pct": 40, "message_count": 40 }
                    ]
                }
            })),
        )
        .await;
    assert_eq!(
        st_bad, 400,
        "expected 400 for duplicate language codes: {res_bad}"
    );

    let (st_check, view_after_bad) = env.call("GET", "/api/me/profile", None).await;
    assert_eq!(st_check, 200);
    assert_eq!(
        view_after_bad["timezone"]["iana"].as_str().unwrap(),
        initial_tz,
        "timezone must NOT persist when languages validation fails"
    );

    // Valid timezone change to Asia/Tokyo (UTC+9) recomputes `online_hours` immediately (+540 min).
    let (st_ok, view_ok) = env
        .call(
            "PATCH",
            "/api/me/profile/fields",
            Some(json!({ "timezone": "Asia/Tokyo" })),
        )
        .await;
    assert_eq!(st_ok, 200, "timezone update: {view_ok}");
    assert_eq!(view_ok["timezone"]["iana"], json!("Asia/Tokyo"));
    let tokyo_start = view_ok["online_hours"]["windows"]["weekdays"]["start_minute"]
        .as_u64()
        .expect("tokyo start_minute");
    assert!(
        tokyo_start >= 600,
        "expected Tokyo (+9h) recomputed start >= 600, got {tokyo_start} (was {utc_start})"
    );
}

#[tokio::test]
async fn patch_line_text_and_confirm_preserves_owner_edited_and_revert_update_returns_409() {
    let env = start_env().await;
    let (st_add, _) = env
        .call(
            "POST",
            "/api/me/profile/lines",
            Some(json!({ "section": "rule", "text": "Keep status updates concise." })),
        )
        .await;
    assert_eq!(st_add, 200);

    let (st_ref, ref_res) = env
        .call(
            "POST",
            "/api/me/profile/refresh",
            Some(json!({ "include_synthesis": true })),
        )
        .await;
    assert_eq!(st_ref, 200, "refresh: {ref_res}");
    let ov_id = ref_res["profile"]["who_i_am"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Editing `text` AND passing `confirm: true` together must keep `owner_edited`.
    let (st_patch, edited) = env
        .call(
            "PATCH",
            &format!("/api/me/profile/lines/{ov_id}"),
            Some(json!({
                "text": "Customized and confirmed overview.",
                "confirm": true
            })),
        )
        .await;
    assert_eq!(st_patch, 200, "patch text+confirm: {edited}");
    assert_eq!(edited["who_i_am"][0]["origin_class"], json!("owner_edited"));
    assert_eq!(
        edited["who_i_am"][0]["text"],
        json!("Customized and confirmed overview.")
    );

    // Reverting a non-`add` (`update`) revision must return 409 Conflict instead of deleting the line.
    let update_rev_id = edited["who_i_am"][0]["recent_revisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|rev| rev["op"] == json!("update"))
        .and_then(|rev| rev["id"].as_str())
        .expect("update revision id")
        .to_owned();
    let (st_rev, rev_err) = env
        .call(
            "POST",
            &format!("/api/me/profile/revisions/{update_rev_id}/revert"),
            None,
        )
        .await;
    assert_eq!(
        st_rev, 409,
        "revert update revision must fail 409: {rev_err}"
    );
}
