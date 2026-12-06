//! The bot's app created from Steve (official PersonalAgent registration, re-implemented natively)
//! and the device-code login's cancel / scopes / brand, on the fake Feishu only: begin → poll →
//! credential saved (sealed with the row) → checked → a new bot connection; one active attempt per
//! person; cancel ordered against the binding; a failed check keeps the credential for a retry;
//! another person's attempt is invisible; a stop is resumed within the original deadline; brand
//! switch to Lark.

#[path = "support/digest_env.rs"]
mod digest_env;
use digest_env::TestEnv;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use steve_runtime::Clock;
use steve_runtime::testkit::{eventually, eventually_sync};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use fixtures::RegistrationRows;
use serde_json::{Value, json};
use steve_channels::adapters::feishu::app_registration::{Bases, Kind, Registrations, routes};
use steve_channels::adapters::feishu::auth::{DeviceFlows, FeishuApp, FeishuUser, device_routes};
use steve_channels::adapters::feishu::client::is_real_host;
use steve_channels::fake::feishu::{Endpoint, FakeFeishu, World, ids};
use steve_modules::Caller;
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, OTHER, WS, WS2, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::feishu_registration::{self, fixtures};
use tempfile::TempDir;
use tower::ServiceExt;
use tracing::field::{Field, Visit};

const ORIGIN: &str = "http://hub.test:8440";
const TICK: Duration = Duration::from_millis(10);

struct H {
    env: TestEnv,
    _keys: TempDir,
    conns: Connections,
    regs: Registrations,
    api: Router,
    fake: FakeFeishu,
}

#[derive(Debug, Clone)]
struct CapturedLog {
    level: tracing::Level,
    fields: BTreeMap<String, String>,
    message: String,
}

#[derive(Default)]
struct LogVisitor {
    fields: BTreeMap<String, String>,
    message: String,
}

impl Visit for LogVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .insert(field.name().to_string(), format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields
                .insert(field.name().to_string(), value.to_string());
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }
}

struct CaptureSubscriber(Arc<Mutex<Vec<CapturedLog>>>);

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = LogVisitor::default();
        event.record(&mut visitor);
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(CapturedLog {
                level: *event.metadata().level(),
                fields: visitor.fields,
                message: visitor.message,
            });
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn log_store() -> &'static Arc<Mutex<Vec<CapturedLog>>> {
    static CAPTURE: OnceLock<Arc<Mutex<Vec<CapturedLog>>>> = OnceLock::new();
    CAPTURE.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let _ = tracing::subscriber::set_global_default(CaptureSubscriber(buf.clone()));
        buf
    })
}

fn log_len() -> usize {
    log_store().lock().unwrap_or_else(|e| e.into_inner()).len()
}

fn logs_since(start: usize) -> Vec<CapturedLog> {
    let logs = log_store().lock().unwrap_or_else(|e| e.into_inner());
    logs[start.min(logs.len())..].to_vec()
}

fn warn_logs_for(id: &str, start: usize) -> Vec<CapturedLog> {
    logs_since(start)
        .into_iter()
        .filter(|l| {
            l.level == tracing::Level::WARN && l.fields.get("registration").is_some_and(|r| r == id)
        })
        .collect()
}

async fn setup() -> H {
    setup_with(World::sample(), Duration::from_secs(30)).await
}

async fn setup_with(world: World, verify_timeout: Duration) -> H {
    let _ = log_store();
    let fake = FakeFeishu::start_with(world).await.expect("fake feishu");
    assert!(!is_real_host(fake.base_url()));
    let env = TestEnv::new(connections::register);
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    vault.init(WS, ME).expect("vault init");
    vault.init(WS, OTHER).ok();
    let cfg = ConnectionsConfig::new(vec![ORIGIN.into()], true, |_| None);
    let user = Arc::new(FeishuUser::with_base(fake.base_url()));
    let conns = Connections::builder(env.modules.clone(), vault.clone(), cfg)
        .provider(Arc::new(FeishuApp::new()))
        .provider(user.clone())
        .build();
    let regs = Registrations::new(conns.clone(), Bases::fake(fake.base_url()))
        .with_tick(TICK)
        .with_verify_timeout(verify_timeout);
    let api = connections::routes(conns.clone())
        .merge(routes(regs.clone()))
        .merge(device_routes(DeviceFlows::new(conns.clone(), user.clone())))
        .with_state(env.modules.clone());
    H {
        env,
        _keys: keys,
        conns,
        regs,
        api,
        fake,
    }
}

async fn send(
    r: &Router,
    who: &Caller,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "hub.test:8440");
    if body.is_some() {
        req = req.header(header::CONTENT_TYPE, "application/json");
    }
    let mut req = req
        .body(
            body.map(|b| Body::from(b.to_string()))
                .unwrap_or_else(Body::empty),
        )
        .expect("request");
    req.extensions_mut().insert(who.clone());
    let res = r.clone().oneshot(req).await.expect("infallible");
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .expect("body");
    let v = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
    (status, v)
}

fn me() -> Caller {
    caller(WS, ME)
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

async fn begin(h: &H, brand: &str) -> Value {
    let (st, v) = send(
        &h.api,
        &me(),
        "POST",
        "/channels/feishu/registrations",
        Some(json!({"brand": brand})),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    v
}

/// Polls `GET :id` until the state is not in `while_in`, advancing the test clock whenever a
/// pending registration is parked in its poll backoff sleep.
async fn settle(h: &H, id: &str, while_in: &[&str]) -> Value {
    let path = format!("/channels/feishu/registrations/{id}");
    let last = Mutex::new(Value::Null);
    eventually(format!("registration {id} leaves {while_in:?}"), || async {
        let value = send(&h.api, &me(), "GET", &path, None).await.1;
        let state = value["state"].as_str().unwrap_or_default();
        let now = h.env.clock.now();
        if state == "pending" && h.env.clock.observed(now) {
            let step =
                value["interval"].as_i64().unwrap_or(1).clamp(1, 60) * TICK.as_millis() as i64;
            h.env.clock.advance(step);
        }
        let ready = !while_in.contains(&state);
        *last.lock().unwrap() = value;
        ready
    })
    .await;
    last.into_inner().unwrap()
}

const ACTIVE: &[&str] = &["pending", "credentials_saved", "verifying"];

/// Waits until the saved credential has been checked: the row reaches `credentials_saved` without an
/// error before the check claims it, so that alone is not the end of the check.
async fn checked(h: &H, id: &str) -> Value {
    let path = format!("/channels/feishu/registrations/{id}");
    let last = Mutex::new(Value::Null);
    eventually(
        format!("registration {id} finishes credential verification"),
        || async {
            let value = send(&h.api, &me(), "GET", &path, None).await.1;
            let st = value["state"].as_str().unwrap_or_default();
            let unchecked = st == "credentials_saved" && value["error_kind"].is_null();
            let ready = !["pending", "verifying"].contains(&st) && !unchecked;
            *last.lock().unwrap() = value;
            ready
        },
    )
    .await;
    last.into_inner().unwrap()
}

fn no_secrets(v: &Value) {
    let t = v.to_string();
    for bad in [
        "device_code",
        "client_secret",
        "dc-",
        ids::APP_SECRET,
        "app_secret",
    ] {
        assert!(!t.contains(bad), "{bad} leaked: {t}");
    }
}

fn begins(h: &H) -> usize {
    h.fake
        .reg_calls()
        .iter()
        .filter(|(_, a)| a == "begin")
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn scan_confirm_and_the_bot_is_connected() {
    let h = setup().await;
    h.fake.reg_polls(vec![
        json!({"error": "authorization_pending"}),
        json!({"error": "slow_down"}),
        h.fake.reg_issued("feishu"),
    ]);
    let v = begin(&h, "feishu").await;
    no_secrets(&v);
    assert_eq!(v["state"], "pending");
    assert!(
        s(&v["verification_uri_complete"]).starts_with(h.fake.base_url()),
        "{v}"
    );
    assert!(!s(&v["user_code"]).is_empty());
    let done = settle(&h, &s(&v["id"]), ACTIVE).await;
    no_secrets(&done);
    assert_eq!(done["state"], "succeeded", "{done}");
    let conn = s(&done["connection_id"]);
    assert_eq!(
        fixtures::connections(h.env.store(), Some("feishu_app")).unwrap(),
        1
    );
    let out = h.conns.get(&me(), &conn).expect("visible connection");
    assert_eq!(out.adapter, "feishu_app");
    // the protocol as the official clients send it
    let forms = h.fake.reg_forms();
    assert_eq!(forms[0]["action"], "begin");
    assert_eq!(forms[0]["archetype"], "PersonalAgent");
    assert_eq!(forms[0]["auth_method"], "client_secret");
    assert_eq!(forms[0]["request_user_info"], "open_id tenant_brand");
    assert!(
        forms[1..]
            .iter()
            .all(|f| f["action"] == "poll" && f["device_code"] == "dc-1")
    );
    assert_eq!(begins(&h), 1);
    // the ticket is gone, the app secret lives in the connection's credential only
    assert_eq!(
        fixtures::registrations(h.env.store(), RegistrationRows::WithTicketOrCredential).unwrap(),
        0
    );
    assert_eq!(
        fixtures::active_credentials(h.env.store(), "飞书应用注册确认码").unwrap(),
        0
    );
    // nothing active any more
    assert_eq!(
        send(
            &h.api,
            &me(),
            "GET",
            "/channels/feishu/registrations/current",
            None
        )
        .await
        .1,
        Value::Null
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn asking_twice_is_one_begin_and_others_see_nothing() {
    let h = setup().await;
    let (a, b) = tokio::join!(begin(&h, "feishu"), begin(&h, "feishu"));
    assert_eq!(a["id"], b["id"], "one attempt per person");
    assert_eq!(begins(&h), 1, "the provider was asked once");
    let id = s(&a["id"]);
    let cur = send(
        &h.api,
        &me(),
        "GET",
        "/channels/feishu/registrations/current",
        None,
    )
    .await
    .1;
    assert_eq!(cur["id"], a["id"]);
    // another person, another workspace: nothing to see or touch
    for who in [caller(WS, OTHER), caller(WS2, ME)] {
        assert_eq!(
            send(
                &h.api,
                &who,
                "GET",
                "/channels/feishu/registrations/current",
                None
            )
            .await
            .1,
            Value::Null
        );
        for (m, p) in [
            ("GET", format!("/channels/feishu/registrations/{id}")),
            (
                "POST",
                format!("/channels/feishu/registrations/{id}/cancel"),
            ),
            ("POST", format!("/channels/feishu/registrations/{id}/retry")),
        ] {
            let (st, v) = send(&h.api, &who, m, &p, None).await;
            assert_eq!(st, 404, "{m} {p}: {v}");
            assert!(!v.to_string().contains(&s(&a["user_code"])));
        }
    }
    // the other person gets their own attempt
    let (st, theirs) = send(
        &h.api,
        &caller(WS, OTHER),
        "POST",
        "/channels/feishu/registrations",
        Some(json!({"brand": "feishu"})),
    )
    .await;
    assert_eq!(st, 200, "{theirs}");
    assert_ne!(theirs["id"], a["id"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_begin_is_an_error_and_keeps_nothing() {
    let h = setup().await;
    h.fake
        .reg_begin(500, json!({"device_code": "dc-x", "user_code": "U"}));
    let (st, v) = send(
        &h.api,
        &me(),
        "POST",
        "/channels/feishu/registrations",
        Some(json!({"brand": "feishu"})),
    )
    .await;
    assert_eq!(st, 400, "HTTP ≥ 400 is never a begin: {v}");
    no_secrets(&v);
    h.fake.reg_begin(
        200,
        json!({"error": "invalid_client", "error_description": "secret dc-zz"}),
    );
    let (st, v) = send(
        &h.api,
        &me(),
        "POST",
        "/channels/feishu/registrations",
        Some(json!({"brand": "feishu"})),
    )
    .await;
    assert_eq!(st, 400);
    assert!(
        !v.to_string().contains("dc-zz"),
        "the provider's text is not passed on: {v}"
    );
    assert_eq!(
        fixtures::registrations(h.env.store(), RegistrationRows::All).unwrap(),
        0
    );
    let (st, _) = send(
        &h.api,
        &me(),
        "POST",
        "/channels/feishu/registrations",
        Some(json!({"brand": "nope"})),
    )
    .await;
    assert_eq!(st, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lark_tenant_switches_the_polled_host_once() {
    let h = setup().await;
    h.fake.reg_polls(vec![
        json!({"error": "authorization_pending", "user_info": {"tenant_brand": "lark"}}),
        json!({"error": "authorization_pending", "user_info": {"tenant_brand": "feishu"}}),
        h.fake.reg_issued("lark"),
    ]);
    let v = begin(&h, "lark").await;
    assert!(
        s(&v["verification_uri_complete"]).starts_with(&format!("{}/lark/", h.fake.base_url())),
        "{v}"
    );
    let done = settle(&h, &s(&v["id"]), ACTIVE).await;
    assert_eq!(
        (done["state"].as_str(), done["brand"].as_str()),
        (Some("succeeded"), Some("lark")),
        "{done}"
    );
    let calls = h.fake.reg_calls();
    assert_eq!(
        calls[0],
        ("feishu".into(), "begin".into()),
        "begin always bootstraps on Feishu"
    );
    assert_eq!(calls[1], ("feishu".into(), "poll".into()));
    assert!(
        calls[2..].iter().all(|(b, _)| b == "lark"),
        "switched once, not back: {calls:?}"
    );
    let domain = fixtures::connection_domain(h.env.store(), "feishu_app").expect("domain");
    assert_eq!(domain, "lark");
}

#[tokio::test(flavor = "multi_thread")]
async fn denied_and_expired_end_and_destroy_the_ticket() {
    let h = setup().await;
    h.fake.reg_polls(vec![
        json!({"error": "access_denied", "error_description": "dc-leak"}),
    ]);
    let v = begin(&h, "feishu").await;
    let done = settle(&h, &s(&v["id"]), ACTIVE).await;
    assert_eq!(
        (done["state"].as_str(), done["error_kind"].as_str()),
        (Some("denied"), Some("denied"))
    );
    no_secrets(&done);
    assert!(!done.to_string().contains("dc-leak"));
    h.fake.reg_polls(vec![json!({"error": "expired_token"})]);
    let v = begin(&h, "feishu").await;
    let done = settle(&h, &s(&v["id"]), ACTIVE).await;
    assert_eq!(done["state"], "expired");
    assert_eq!(
        fixtures::registrations(h.env.store(), RegistrationRows::WithTicket).unwrap(),
        0
    );
    assert_eq!(
        fixtures::active_credentials(h.env.store(), "飞书应用注册确认码").unwrap(),
        0
    );
    assert_eq!(fixtures::connections(h.env.store(), None).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_first_means_never_bound() {
    let h = setup().await;
    let (arrived, release) = h.fake.reg_hold_next_poll();
    let v = begin(&h, "feishu").await;
    let id = s(&v["id"]);
    arrived.await.expect("first poll in flight");
    let (st, c) = send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/cancel"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        (c["state"].as_str(), c["app_may_exist"].as_bool()),
        (Some("cancelled"), Some(true))
    );
    // the provider confirms afterwards: nothing is kept or bound
    release
        .send((200, h.fake.reg_issued("feishu")))
        .expect("release poll");
    eventually_sync("cancelled registration poll task exits", || {
        !h.regs.has_background_task(&id)
    })
    .await;
    let after = settle(&h, &id, ACTIVE).await;
    assert_eq!(after["state"], "cancelled");
    assert_eq!(fixtures::connections(h.env.store(), None).unwrap(), 0);
    assert_eq!(
        fixtures::active_credentials(h.env.store(), "飞书应用%").unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_check_keeps_the_credential_and_retry_binds_once() {
    let h = setup().await;
    h.fake.deny(Endpoint::BotInfo);
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let v = begin(&h, "feishu").await;
    let id = s(&v["id"]);
    let saved = checked(&h, &id).await;
    assert_eq!(saved["state"], "credentials_saved", "{saved}");
    assert_eq!(
        saved["error_kind"],
        Kind::VerifyBotUnavailable.code(),
        "{saved}"
    );
    assert_eq!(saved["feishu_code"], 99991672, "{saved}");
    assert!(
        saved["error"].is_string() && saved["error_kind"].is_string(),
        "{saved}"
    );
    no_secrets(&saved);
    assert_eq!(fixtures::connections(h.env.store(), None).unwrap(), 0);
    assert_eq!(
        fixtures::registrations(h.env.store(), RegistrationRows::WithCredential).unwrap(),
        1,
        "the credential is kept"
    );
    // current still offers it (retryable); asking again does not begin anew
    let cur = send(
        &h.api,
        &me(),
        "GET",
        "/channels/feishu/registrations/current",
        None,
    )
    .await
    .1;
    assert_eq!(cur["id"], json!(id));
    assert_eq!(begin(&h, "feishu").await["id"], json!(id));
    assert_eq!(begins(&h), 1);
    h.fake.allow(Endpoint::BotInfo);
    let (st, retried) = send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/retry"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert!(retried["error"].is_null(), "{retried}");
    assert!(retried["error_kind"].is_null(), "{retried}");
    let done = settle(&h, &id, ACTIVE).await;
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(fixtures::connections(h.env.store(), None).unwrap(), 1);
    assert_eq!(begins(&h), 1, "a retry never begins again");
    let (st, _) = send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/retry"),
        None,
    )
    .await;
    assert_eq!(st, 409, "nothing left to retry");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_saved_credential_destroys_it() {
    let h = setup().await;
    h.fake.deny(Endpoint::BotInfo);
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (_, c) = send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/cancel"),
        None,
    )
    .await;
    assert_eq!(c["state"], "cancelled");
    assert_eq!(
        fixtures::active_credentials(h.env.store(), "飞书应用%").unwrap(),
        0
    );
    h.fake.allow(Endpoint::BotInfo);
    let (st, _) = send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/retry"),
        None,
    )
    .await;
    assert_eq!(st, 409);
    assert_eq!(fixtures::connections(h.env.store(), None).unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_already_connected_is_not_replaced() {
    let h = setup().await;
    // the same app connected by hand first
    let (st, v) = send(
        &h.api,
        &me(),
        "POST",
        "/connections",
        Some(json!({
            "adapter": "feishu_app",
            "fields": {"App ID": ids::APP_ID, "App Secret": ids::APP_SECRET},
            "config": {"api_base": h.fake.base_url()},
        })),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    let before = fixtures::credential_stamp(h.env.store()).expect("credential");
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    let r = checked(&h, &id).await;
    assert_eq!(
        (r["state"].as_str(), r["error_kind"].as_str()),
        (Some("credentials_saved"), Some("conflict")),
        "{r}"
    );
    let after = fixtures::credential_stamp(h.env.store()).expect("credential");
    assert_eq!(before, after, "the existing connection is untouched");
    assert_eq!(fixtures::connections(h.env.store(), None).unwrap(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_is_resumed_within_the_original_deadline() {
    let h = setup().await;
    // the first Hub polls once, then sleeps “forever” (it stopped)
    let stopped = Registrations::new(h.conns.clone(), Bases::fake(h.fake.base_url()))
        .with_tick(Duration::from_secs(3600));
    let v = stopped
        .begin(
            &me(),
            steve_channels::adapters::feishu::app_registration::Brand::Feishu,
        )
        .await
        .expect("begin");
    let id = s(&v["id"]);
    let expires = v["expires_at"].as_i64().expect("deadline");
    eventually_sync(
        "the stopped Hub's first registration poll reached the fake",
        || {
            h.fake
                .reg_calls()
                .iter()
                .any(|(_, action)| action == "poll")
        },
    )
    .await;
    // the next Hub resumes it: same row, same deadline, no new begin
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    assert_eq!(h.regs.resume().expect("resume"), 1);
    let done = settle(&h, &id, ACTIVE).await;
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(done["expires_at"].as_i64(), Some(expires));
    assert_eq!(begins(&h), 1);
    // an attempt whose deadline passed while stopped is not polled again
    let initial_polls = h
        .fake
        .reg_calls()
        .iter()
        .filter(|(_, action)| action == "poll")
        .count();
    let v = stopped
        .begin(
            &me(),
            steve_channels::adapters::feishu::app_registration::Brand::Feishu,
        )
        .await
        .expect("begin");
    let id2 = s(&v["id"]);
    // its first (immediate) poll is done; then the deadline passes while “stopped”
    eventually_sync(
        "the second stopped attempt's initial poll reached the fake",
        || {
            h.fake
                .reg_calls()
                .iter()
                .filter(|(_, action)| action == "poll")
                .count()
                > initial_polls
        },
    )
    .await;
    fixtures::expire(h.env.store(), &id2).expect("age");
    let polls = h.fake.reg_calls().len();
    assert_eq!(h.regs.resume().expect("resume"), 0);
    let r = send(
        &h.api,
        &me(),
        "GET",
        &format!("/channels/feishu/registrations/{id2}"),
        None,
    )
    .await
    .1;
    assert_eq!(r["state"], "expired");
    assert_eq!(
        h.fake.reg_calls().len(),
        polls,
        "no poll after the deadline"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_who_left_gets_nothing_bound() {
    let h = setup().await;
    h.fake.reg_poll_delay(Duration::from_millis(100));
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    fixtures::remove_member(h.env.store(), WS, ME).expect("leave");
    let mut last = Value::Null;
    eventually_sync(
        "registration reports that the initiating member left",
        || {
            let row = h
                .env
                .store()
                .read(|r| feishu_registration::get(r, &id))
                .expect("read")
                .expect("row");
            last = json!([row.state, row.error_kind]);
            last[1] == "member_gone"
        },
    )
    .await;
    assert_eq!(last, json!(["credentials_saved", "member_gone"]));
    assert_eq!(fixtures::connections(h.env.store(), None).unwrap(), 0);
}

// ------------------------------------------------------------------ the device-code login

async fn bot(h: &H) -> String {
    let (st, v) = send(
        &h.api,
        &me(),
        "POST",
        "/connections",
        Some(json!({
            "adapter": "feishu_app",
            "fields": {"App ID": ids::APP_ID, "App Secret": ids::APP_SECRET},
            "config": {"api_base": h.fake.base_url()},
        })),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    s(&v["id"])
}

async fn device(h: &H, body: Value) -> (u16, Value) {
    send(
        &h.api,
        &me(),
        "POST",
        "/channels/feishu/device/start",
        Some(body),
    )
    .await
}

async fn device_done(h: &H, id: &str) -> Value {
    let path = format!("/channels/feishu/device/{id}");
    let last = Mutex::new(Value::Null);
    eventually(format!("device login {id} leaves pending"), || async {
        let value = send(&h.api, &me(), "GET", &path, None).await.1;
        let ready = value["status"] != "pending";
        *last.lock().unwrap() = value;
        ready
    })
    .await;
    last.into_inner().unwrap()
}

fn granted(h: &H, account: &str) -> Vec<String> {
    fixtures::granted_scopes(h.env.store(), account, "feishu_user").expect("scopes")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_login_cancelled_first_is_never_bound() {
    let h = setup().await;
    h.fake.set_device_interval(1);
    let app = bot(&h).await;
    let (st, v) = device(&h, json!({"app_connection": app})).await;
    assert_eq!(st, 200, "{v}");
    let id = s(&v["id"]);
    let (_, c) = send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/device/{id}/cancel"),
        None,
    )
    .await;
    assert_eq!(c["status"], "cancelled");
    assert!(h.fake.device_approve(&s(&v["user_code"])));
    // Negative window: exceed two real device-poll intervals after approval to rule out late binding.
    // This HTTP fake and its spawned credential work are not controlled by the Tokio test clock.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        send(
            &h.api,
            &me(),
            "GET",
            &format!("/channels/feishu/device/{id}"),
            None
        )
        .await
        .1["status"],
        "cancelled"
    );
    assert_eq!(
        fixtures::connections(h.env.store(), Some("feishu_user")).unwrap(),
        0
    );
    // someone else cannot cancel (or see) it
    let (st, _) = send(
        &h.api,
        &caller(WS, OTHER),
        "POST",
        &format!("/channels/feishu/device/{id}/cancel"),
        None,
    )
    .await;
    assert_eq!(st, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_login_refreshed_stays_read_only() {
    let h = setup().await;
    h.fake.set_device_interval(1);
    let app = bot(&h).await;
    let read: Vec<&str> = steve_channels::adapters::feishu::auth::USER_SCOPES
        .iter()
        .copied()
        .filter(|x| *x != "im:message.send_as_user")
        .collect();
    let (st, v) = device(&h, json!({"app_connection": app, "scopes": read})).await;
    assert_eq!(st, 200, "{v}");
    assert!(h.fake.device_approve(&s(&v["user_code"])));
    let ok = device_done(&h, &s(&v["id"])).await;
    assert_eq!(ok["status"], "ok", "{ok}");
    let account = s(&ok["account_id"]);
    let g = granted(&h, &account);
    assert!(!g.iter().any(|x| x == "im:message.send_as_user"), "{g:?}");
    let conn = fixtures::connection_id(h.env.store(), "feishu_user").expect("id");
    let caps = h.conns.get(&me(), &conn).expect("conn").available_caps;
    assert!(!caps.iter().any(|c| c == "msg.send_as_user"), "{caps:?}");
    // re-authorizing it without scopes asks only for what it had (+ offline_access)
    let (st, v) = device(&h, json!({"app_connection": app, "reauth_of": conn})).await;
    assert_eq!(st, 200, "{v}");
    assert!(h.fake.device_approve(&s(&v["user_code"])));
    assert_eq!(device_done(&h, &s(&v["id"])).await["status"], "ok");
    let g2 = granted(&h, &account);
    assert!(
        !g2.iter().any(|x| x == "im:message.send_as_user"),
        "never widened: {g2:?}"
    );
    // adding the missing one keeps the rest
    let (st, v) = device(
        &h,
        json!({"app_connection": app, "reauth_of": conn, "scopes": ["im:message.send_as_user"]}),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    assert!(h.fake.device_approve(&s(&v["user_code"])));
    assert_eq!(device_done(&h, &s(&v["id"])).await["status"], "ok");
    let g3 = granted(&h, &account);
    assert!(g3.iter().any(|x| x == "im:message.send_as_user"), "{g3:?}");
    for x in &g2 {
        assert!(g3.contains(x), "kept {x}: {g3:?}");
    }
    // an undeclared scope is refused
    let (st, _) = device(
        &h,
        json!({"app_connection": app, "scopes": ["admin:everything"]}),
    )
    .await;
    assert_eq!(st, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn re_authorizing_through_another_app_is_refused() {
    let h = setup().await;
    h.fake.set_device_interval(1);
    let app = bot(&h).await;
    let (_, v) = device(&h, json!({"app_connection": app})).await;
    assert!(h.fake.device_approve(&s(&v["user_code"])));
    assert_eq!(device_done(&h, &s(&v["id"])).await["status"], "ok");
    let conn = fixtures::connection_id(h.env.store(), "feishu_user").expect("id");
    // the same app under another connection id stands in for “another app”
    fixtures::change_app_connection(h.env.store(), &conn, "con_other").expect("move");
    let (st, v) = device(&h, json!({"app_connection": app, "reauth_of": conn})).await;
    assert_eq!(st, 400, "{v}");
    // someone else's connection is not theirs to re-authorize
    let (st, _) = send(
        &h.api,
        &caller(WS, OTHER),
        "POST",
        "/channels/feishu/device/start",
        Some(json!({"app_connection": app, "reauth_of": conn})),
    )
    .await;
    assert!(st == 404 || st == 400, "{st}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lark_bot_logs_you_in_on_lark_hosts() {
    let h = setup().await;
    h.fake.set_device_interval(1);
    let (st, v) = send(
        &h.api,
        &me(),
        "POST",
        "/connections",
        Some(json!({
            "adapter": "feishu_app",
            "fields": {"App ID": ids::APP_ID, "App Secret": ids::APP_SECRET, "域名": "lark"},
            "config": {"api_base": format!("{}/lark", h.fake.base_url()), "domain": "lark"},
        })),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    let app = s(&v["id"]);
    let (st, v) = device(&h, json!({"app_connection": app})).await;
    assert_eq!(st, 200, "{v}");
    assert!(h.fake.device_approve(&s(&v["user_code"])));
    let ok = device_done(&h, &s(&v["id"])).await;
    assert_eq!(ok["status"], "ok", "{ok}");
    // every user-side call went to Lark's hosts (the fake's /lark), none to Feishu's
    let user_side: Vec<String> = h
        .fake
        .requests()
        .into_iter()
        .filter(|r| {
            matches!(
                r.endpoint,
                Endpoint::DeviceAuthorization | Endpoint::DeviceToken | Endpoint::UserInfo
            )
        })
        .map(|r| r.path)
        .collect();
    assert!(!user_side.is_empty());
    assert!(
        user_side.iter().all(|p| p.starts_with("/lark/")),
        "{user_side:?}"
    );
    let domain = fixtures::connection_domain(h.env.store(), "feishu_user").expect("domain");
    assert_eq!(domain, "lark");
    // the browser code flow is refused for a Lark app (its credential never goes to Feishu)
    let (st, v) = send(
        &h.api,
        &me(),
        "POST",
        "/connections/oauth/start",
        Some(json!({"adapter": "feishu_user", "config": {"app_connection": app}})),
    )
    .await;
    assert_ne!(st, 200, "{v}");
    assert!(v.to_string().contains("Lark"), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_login_never_replaces_another_members_own_connection() {
    let h = setup().await;
    h.fake.set_device_interval(1);
    let app = bot(&h).await;
    let (_, v) = device(&h, json!({"app_connection": app})).await;
    assert!(h.fake.device_approve(&s(&v["user_code"])));
    assert_eq!(device_done(&h, &s(&v["id"])).await["status"], "ok");
    let before = fixtures::connection_owner_and_credential(h.env.store(), "feishu_user")
        .expect("owner and credential");
    // another member logs in with the same Feishu account (no reauth_of)
    let other = caller(WS, OTHER);
    let (st, v) = send(
        &h.api,
        &other,
        "POST",
        "/channels/feishu/device/start",
        Some(json!({"app_connection": app})),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    assert!(h.fake.device_approve(&s(&v["user_code"])));
    let path = format!("/channels/feishu/device/{}", s(&v["id"]));
    let last = Mutex::new(Value::Null);
    eventually("the other member's device attempt finishes", || async {
        let value = send(&h.api, &other, "GET", &path, None).await.1;
        let ready = value["status"] != "pending";
        *last.lock().unwrap() = value;
        ready
    })
    .await;
    let last = last.into_inner().unwrap();
    assert_eq!(last["status"], "error", "{last}");
    let after = fixtures::connection_owner_and_credential(h.env.store(), "feishu_user")
        .expect("owner and credential");
    assert_eq!(before, after, "the first member's connection is untouched");
    assert_eq!(
        fixtures::connections(h.env.store(), Some("feishu_user")).unwrap(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_died_is_picked_up_again() {
    let h = setup().await;
    h.fake.deny(Endpoint::BotInfo);
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    // as if a check had stopped half-way: verifying, no worker
    fixtures::interrupt_verification(h.env.store(), &id).expect("stuck");
    h.fake.allow(Endpoint::BotInfo);
    let done = settle(&h, &id, ACTIVE).await;
    assert_eq!(done["state"], "succeeded", "{done}");
    assert_eq!(fixtures::connections(h.env.store(), None).unwrap(), 1);
}

async fn assert_current_and_get(h: &H, id: &str) -> (Value, feishu_registration::Registration) {
    let (st_cur, cur) = send(
        &h.api,
        &me(),
        "GET",
        "/channels/feishu/registrations/current",
        None,
    )
    .await;
    assert_eq!(st_cur, 200, "{cur}");
    let (st_get, got) = send(
        &h.api,
        &me(),
        "GET",
        &format!("/channels/feishu/registrations/{id}"),
        None,
    )
    .await;
    assert_eq!(st_get, 200, "{got}");
    assert_eq!(cur, got, "current and /{{id}} answers must match");
    let row = h
        .env
        .store()
        .read(|r| feishu_registration::get(r, id))
        .expect("read row")
        .expect("row exists");
    (got, row)
}

async fn retry_and_check(h: &H, id: &str) -> Value {
    let (st, retried) = send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/retry"),
        None,
    )
    .await;
    assert_eq!(st, 200, "{retried}");
    checked(h, id).await
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_token_rejected_classifies_auth_and_app_codes() {
    let h = setup().await;
    let start = log_len();
    h.fake.fail_next(
        Endpoint::TenantToken,
        400,
        json!({"code": 10014, "msg": "app secret invalid"}),
    );
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert_eq!(
        (
            got["state"].as_str(),
            got["error_kind"].as_str(),
            got["feishu_code"].as_i64(),
            row.error_kind.as_deref(),
        ),
        (
            Some("credentials_saved"),
            Some("verify_token_rejected"),
            Some(10014),
            Some("verify_token_rejected"),
        ),
        "{got}"
    );
    let warns = warn_logs_for(&id, start);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        warns[0].fields.get("error_kind").map(String::as_str),
        Some("verify_token_rejected")
    );
    assert_eq!(
        warns[0].fields.get("feishu_code").map(String::as_str),
        Some("10014")
    );
    assert_eq!(
        warns[0].fields.get("stage").map(String::as_str),
        Some("token")
    );

    let step2 = log_len();
    h.fake.fail_next(
        Endpoint::TenantToken,
        400,
        json!({"code": 10003, "msg": "invalid app_id"}),
    );
    retry_and_check(&h, &id).await;
    let (got, _) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_token_rejected");
    assert_eq!(got["feishu_code"], 10003);
    assert_eq!(
        warn_logs_for(&id, step2)[0]
            .fields
            .get("feishu_code")
            .map(String::as_str),
        Some("10003")
    );

    let step3 = log_len();
    h.fake.fail_next(
        Endpoint::TenantToken,
        400,
        json!({"code": 21001, "msg": "access control denied"}),
    );
    retry_and_check(&h, &id).await;
    let (got, _) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_token_rejected");
    assert_eq!(got["feishu_code"], 21001);
    assert_eq!(
        warn_logs_for(&id, step3)[0]
            .fields
            .get("feishu_code")
            .map(String::as_str),
        Some("21001")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_token_network_classifies_http_5xx_and_connect_error() {
    let h = setup().await;
    let start = log_len();
    h.fake
        .fail_next(Endpoint::TenantToken, 502, json!({"msg": "bad gateway"}));
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_token_network");
    assert!(got["feishu_code"].is_null(), "{got}");
    assert_eq!(row.error_kind.as_deref(), Some("verify_token_network"));
    let warns = warn_logs_for(&id, start);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        warns[0].fields.get("stage").map(String::as_str),
        Some("token")
    );
    assert_eq!(
        warns[0].fields.get("error_kind").map(String::as_str),
        Some("verify_token_network")
    );

    // Real closed loopback port after fake server shuts down.
    let H {
        env,
        _keys: keys,
        conns: _conns,
        regs: _regs,
        api,
        fake,
    } = h;
    drop(fake);
    let step2 = log_len();
    let (st, _) = send(
        &api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/retry"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    let got2 = Mutex::new(Value::Null);
    eventually("closed port verify settles", || async {
        let v = send(
            &api,
            &me(),
            "GET",
            &format!("/channels/feishu/registrations/{id}"),
            None,
        )
        .await
        .1;
        let ready = v["state"] == "credentials_saved" && !v["error_kind"].is_null();
        *got2.lock().unwrap() = v;
        ready
    })
    .await;
    let got2 = got2.into_inner().unwrap();
    assert_eq!(got2["error_kind"], "verify_token_network");
    let warns2 = warn_logs_for(&id, step2);
    assert_eq!(warns2.len(), 1, "{warns2:?}");
    assert_eq!(
        warns2[0].fields.get("error_kind").map(String::as_str),
        Some("verify_token_network")
    );
    drop((env, keys));
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_bot_unavailable_covers_error_code_and_empty_open_id() {
    let h = setup().await;
    let start = log_len();
    h.fake.deny(Endpoint::BotInfo);
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_bot_unavailable");
    assert_eq!(got["feishu_code"], 99991672);
    assert_eq!(row.error_kind.as_deref(), Some("verify_bot_unavailable"));
    let warns = warn_logs_for(&id, start);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        warns[0].fields.get("feishu_code").map(String::as_str),
        Some("99991672")
    );

    let step2 = log_len();
    h.fake.allow(Endpoint::BotInfo);
    h.fake.fail_next(
        Endpoint::BotInfo,
        200,
        json!({"code": 0, "msg": "ok", "bot": {"app_name": "Bot", "open_id": "", "activate_status": 2}}),
    );
    retry_and_check(&h, &id).await;
    let (got2, _) = assert_current_and_get(&h, &id).await;
    assert_eq!(got2["error_kind"], "verify_bot_unavailable");
    assert!(got2["feishu_code"].is_null(), "{got2}");
    let warns2 = warn_logs_for(&id, step2);
    assert_eq!(warns2.len(), 1, "{warns2:?}");
    assert!(
        warns2[0]
            .fields
            .get("detail")
            .is_some_and(|d| d.contains("empty open_id")),
        "{warns2:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_not_self_built_covers_scene_type_and_ws_forbidden() {
    let mut w = World::sample();
    w.app.self_built = false;
    let h = setup_with(w, Duration::from_secs(30)).await;
    let start = log_len();
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_not_self_built");
    assert_eq!(got["scene_type"], 1);
    assert!(got["feishu_code"].is_null(), "{got}");
    assert_eq!(row.error_kind.as_deref(), Some("verify_not_self_built"));
    let warns = warn_logs_for(&id, start);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        warns[0].fields.get("scene_type").map(String::as_str),
        Some("1")
    );

    let step2 = log_len();
    h.fake.deny(Endpoint::AppInfo);
    retry_and_check(&h, &id).await;
    let (got2, _) = assert_current_and_get(&h, &id).await;
    assert_eq!(got2["error_kind"], "verify_not_self_built");
    assert!(got2["scene_type"].is_null(), "{got2}");
    assert_eq!(got2["feishu_code"], 403);
    assert!(s(&got2["error"]).contains("403"), "{got2}");
    let en_got2 = steve_i18n::with(steve_i18n::EN, || h.regs.get(&me(), &id)).expect("en got2");
    assert!(s(&en_got2["error"]).contains("code 403"), "{en_got2}");
    let warns2 = warn_logs_for(&id, step2);
    assert_eq!(warns2.len(), 1, "{warns2:?}");
    assert_eq!(
        warns2[0].fields.get("feishu_code").map(String::as_str),
        Some("403")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_brand_mismatch_covers_token_mismatch_invalid_brand_and_contradictory_poll() {
    let h = setup().await;
    let start = log_len();
    // Requested lark, poll omits tenant_brand so polled brand remains feishu.
    h.fake.reg_polls(vec![json!({
        "client_id": ids::APP_ID,
        "client_secret": ids::APP_SECRET
    })]);
    h.fake.fail_next(
        Endpoint::TenantToken,
        400,
        json!({"code": 10003, "msg": "invalid app_id"}),
    );
    let id = s(&begin(&h, "lark").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_brand_mismatch");
    assert_eq!(got["feishu_code"], 10003);
    assert_eq!(row.error_kind.as_deref(), Some("verify_brand_mismatch"));
    let warns = warn_logs_for(&id, start);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        warns[0].fields.get("error_kind").map(String::as_str),
        Some("verify_brand_mismatch")
    );
    assert_eq!(
        warns[0].fields.get("brand_requested").map(String::as_str),
        Some("lark")
    );

    // Invalid stored brand in DB row.
    let step2 = log_len();
    fixtures::set_brand(h.env.store(), &id, "other_brand").expect("set brand");
    retry_and_check(&h, &id).await;
    let (got2, _) = assert_current_and_get(&h, &id).await;
    assert_eq!(got2["error_kind"], "verify_brand_mismatch");
    let warns2 = warn_logs_for(&id, step2);
    assert_eq!(warns2.len(), 1, "{warns2:?}");
    assert_eq!(
        warns2[0].fields.get("stage").map(String::as_str),
        Some("config")
    );

    // Cancel so we can start a fresh registration for contradictory tenant_brand on Poll::Issued.
    send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/cancel"),
        None,
    )
    .await;
    let step3 = log_len();
    h.fake.reg_polls(vec![
        json!({"error": "authorization_pending", "user_info": {"tenant_brand": "lark"}}),
        h.fake.reg_issued("feishu"),
    ]);
    let id2 = s(&begin(&h, "feishu").await["id"]);
    let done = settle(&h, &id2, ACTIVE).await;
    assert_eq!(done["state"], "failed", "{done}");
    assert_eq!(done["error_kind"], "verify_brand_mismatch", "{done}");
    assert_eq!(done["app_may_exist"], true, "{done}");
    let row2 = h
        .env
        .store()
        .read(|r| feishu_registration::get(r, &id2))
        .expect("read")
        .expect("row");
    assert_eq!(row2.error_kind.as_deref(), Some("verify_brand_mismatch"));
    assert_eq!(warn_logs_for(&id2, step3).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_network_classifies_bot_info_http_5xx() {
    let h = setup().await;
    let start = log_len();
    h.fake
        .fail_next(Endpoint::BotInfo, 502, json!({"msg": "upstream down"}));
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_network");
    assert_eq!(row.error_kind.as_deref(), Some("verify_network"));
    let warns = warn_logs_for(&id, start);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        warns[0].fields.get("stage").map(String::as_str),
        Some("bot_info")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_timeout_classifies_token_and_bot_info_timeouts() {
    let h = setup_with(World::sample(), Duration::from_millis(80)).await;
    let start = log_len();
    h.fake
        .delay_endpoint(Endpoint::TenantToken, Duration::from_millis(400));
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_timeout");
    assert_eq!(row.error_kind.as_deref(), Some("verify_timeout"));
    let warns = warn_logs_for(&id, start);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        warns[0].fields.get("stage").map(String::as_str),
        Some("token")
    );

    let step2 = log_len();
    h.fake.delay_endpoint(Endpoint::TenantToken, Duration::ZERO);
    h.fake
        .delay_endpoint(Endpoint::BotInfo, Duration::from_millis(400));
    retry_and_check(&h, &id).await;
    let (got2, _) = assert_current_and_get(&h, &id).await;
    assert_eq!(got2["error_kind"], "verify_timeout");
    let warns2 = warn_logs_for(&id, step2);
    assert_eq!(warns2.len(), 1, "{warns2:?}");
    assert_eq!(
        warns2[0].fields.get("stage").map(String::as_str),
        Some("bot_info")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_rate_limited_classifies_token_and_bot_info_limits() {
    let h = setup().await;
    let start = log_len();
    h.fake.rate_limit_next(Endpoint::TenantToken, 1);
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_rate_limited");
    assert_eq!(got["feishu_code"], 99991400);
    assert_eq!(row.error_kind.as_deref(), Some("verify_rate_limited"));
    let warns = warn_logs_for(&id, start);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        warns[0].fields.get("stage").map(String::as_str),
        Some("token")
    );
    assert_eq!(
        warns[0].fields.get("feishu_code").map(String::as_str),
        Some("99991400")
    );

    let step2 = log_len();
    h.fake.rate_limit_next(Endpoint::BotInfo, 1);
    retry_and_check(&h, &id).await;
    let (got2, _) = assert_current_and_get(&h, &id).await;
    assert_eq!(got2["error_kind"], "verify_rate_limited");
    assert_eq!(got2["feishu_code"], 99991400);
    let warns2 = warn_logs_for(&id, step2);
    assert_eq!(warns2.len(), 1, "{warns2:?}");
    assert_eq!(
        warns2[0].fields.get("stage").map(String::as_str),
        Some("bot_info")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_upsert_rejected_classifies_rule_refusal() {
    let h = setup().await;
    h.conns.list(&me()).expect("seed systems");
    fixtures::set_system_handle_rule(h.env.store(), "feishu_app", r#"{"normalize":"email"}"#)
        .expect("set handle_rule");
    let start = log_len();
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert_eq!(got["error_kind"], "verify_upsert_rejected");
    assert_eq!(row.error_kind.as_deref(), Some("verify_upsert_rejected"));
    assert_eq!(fixtures::connections(h.env.store(), None).unwrap(), 0);
    let warns = warn_logs_for(&id, start);
    assert_eq!(warns.len(), 1, "{warns:?}");
    assert_eq!(
        warns[0].fields.get("stage").map(String::as_str),
        Some("upsert")
    );

    fixtures::set_system_handle_rule(h.env.store(), "feishu_app", r#"{"normalize":"none"}"#)
        .expect("restore handle_rule");
    send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/retry"),
        None,
    )
    .await;
    let done = settle(&h, &id, ACTIVE).await;
    assert_eq!(done["state"], "succeeded", "{done}");
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_missing_credentials_covers_null_columns_and_destroyed_vault_item() {
    let h = setup().await;
    h.fake.deny(Endpoint::BotInfo);
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id1 = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id1).await;
    h.fake.allow(Endpoint::BotInfo);

    // Subcase A: NULL vault_item.
    let start1 = log_len();
    fixtures::clear_vault_item(h.env.store(), &id1).expect("clear vault_item");
    retry_and_check(&h, &id1).await;
    let (got1, row1) = assert_current_and_get(&h, &id1).await;
    assert_eq!(got1["error_kind"], "verify_missing_credentials");
    assert!(s(&got1["error"]).contains("使用已有应用"), "{got1}");
    assert!(!s(&got1["error"]).contains("关联已有应用"), "{got1}");
    let en_got1 = steve_i18n::with(steve_i18n::EN, || h.regs.get(&me(), &id1)).expect("en got1");
    assert!(
        s(&en_got1["error"]).contains("Use an existing app"),
        "{en_got1}"
    );
    assert_eq!(
        row1.error_kind.as_deref(),
        Some("verify_missing_credentials")
    );
    assert_eq!(
        warn_logs_for(&id1, start1)[0]
            .fields
            .get("stage")
            .map(String::as_str),
        Some("credential")
    );
    send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id1}/cancel"),
        None,
    )
    .await;

    // Subcase B: NULL client_id.
    h.fake.deny(Endpoint::BotInfo);
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id2 = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id2).await;
    h.fake.allow(Endpoint::BotInfo);
    let start2 = log_len();
    fixtures::clear_client_id(h.env.store(), &id2).expect("clear client_id");
    retry_and_check(&h, &id2).await;
    let (got2, _) = assert_current_and_get(&h, &id2).await;
    assert_eq!(got2["error_kind"], "verify_missing_credentials");
    assert_eq!(
        warn_logs_for(&id2, start2)[0]
            .fields
            .get("stage")
            .map(String::as_str),
        Some("credential")
    );
    send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id2}/cancel"),
        None,
    )
    .await;

    // Subcase C: destroyed vault item.
    h.fake.deny(Endpoint::BotInfo);
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id3 = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id3).await;
    h.fake.allow(Endpoint::BotInfo);
    let item = h
        .env
        .store()
        .read(|r| feishu_registration::get(r, &id3))
        .unwrap()
        .unwrap()
        .vault_item
        .expect("vault item");
    let start3 = log_len();
    h.env
        .store()
        .write(|tx| h.conns.destroy_item(tx, WS, ME, &item))
        .expect("destroy item");
    retry_and_check(&h, &id3).await;
    let (got3, _) = assert_current_and_get(&h, &id3).await;
    assert_eq!(got3["error_kind"], "verify_missing_credentials");
    assert_eq!(
        warn_logs_for(&id3, start3)[0]
            .fields
            .get("stage")
            .map(String::as_str),
        Some("credential")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_failure_scrubs_app_secret_and_tenant_token_from_logs_and_responses() {
    const CANARY_SECRET: &str = "sec_canary_never_leak_987654321";
    let h = setup().await;
    h.fake.world(|w| w.app.app_secret = CANARY_SECRET.into());

    let start1 = log_len();
    h.fake.fail_next(
        Endpoint::TenantToken,
        400,
        json!({"code": 21001, "msg": format!("rejected secret={CANARY_SECRET} tail")}),
    );
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got1, row1) = assert_current_and_get(&h, &id).await;
    assert_eq!(got1["error_kind"], "verify_token_rejected");
    let warns1 = warn_logs_for(&id, start1);
    assert_eq!(warns1.len(), 1, "{warns1:?}");
    assert!(!warns1[0].message.is_empty(), "{warns1:?}");
    assert!(
        warns1[0]
            .fields
            .get("detail")
            .is_some_and(|d| d.contains("secret=*** tail")),
        "{warns1:?}"
    );
    for entry in logs_since(start1) {
        let rendered = format!("{entry:?}");
        assert!(
            !entry.message.contains(CANARY_SECRET) && !rendered.contains(CANARY_SECRET),
            "app_secret leaked into logs: {rendered}"
        );
    }
    assert!(!got1.to_string().contains(CANARY_SECRET));
    assert!(!format!("{row1:?}").contains(CANARY_SECRET));

    // Now let TenantToken succeed and echo both CANARY_SECRET and the minted bearer token in BotInfo.
    let start2 = log_len();
    h.fake.fail_next_echo_bearer(
        Endpoint::BotInfo,
        400,
        230099,
        &format!("bot failed secret={CANARY_SECRET} tok:"),
    );
    retry_and_check(&h, &id).await;
    let (got2, row2) = assert_current_and_get(&h, &id).await;
    assert_eq!(got2["error_kind"], "verify_bot_unavailable");
    assert_eq!(got2["feishu_code"], 230099);
    let minted_token = h
        .fake
        .requests_to(Endpoint::BotInfo)
        .last()
        .and_then(|r| r.token.clone())
        .expect("minted token sent to bot info");
    let warns2 = warn_logs_for(&id, start2);
    assert_eq!(warns2.len(), 1, "{warns2:?}");
    let detail2 = warns2[0].fields.get("detail").expect("detail");
    assert!(detail2.contains("secret=***"), "{detail2}");
    assert!(detail2.contains("tok: ***"), "{detail2}");
    for entry in logs_since(start2) {
        let rendered = format!("{entry:?}");
        assert!(
            !entry.message.contains(CANARY_SECRET)
                && !entry.message.contains(&minted_token)
                && !rendered.contains(CANARY_SECRET)
                && !rendered.contains(&minted_token),
            "secret or token leaked into logs: {rendered}"
        );
    }
    for text in [got2.to_string(), format!("{row2:?}")] {
        assert!(!text.contains(CANARY_SECRET));
        assert!(!text.contains(&minted_token));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_error_translates_to_en_and_handles_legacy_verify_failed_rows() {
    let mut w = World::sample();
    w.app.self_built = false;
    let h = setup_with(w, Duration::from_secs(30)).await;
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;

    let en_got = steve_i18n::with(steve_i18n::EN, || h.regs.get(&me(), &id)).expect("en get");
    assert_eq!(en_got["error_kind"], "verify_not_self_built");
    assert_eq!(en_got["scene_type"], 1);
    assert!(
        s(&en_got["error"]).contains("app type 1"),
        "expected English message with scene_type: {en_got}"
    );

    // Pre-existing legacy plain-text verify_failed row still renders brand-neutrally and
    // is overwritten cleanly by either another failure or a subsequent retry success.
    fixtures::set_legacy_verify_failed(h.env.store(), &id, "旧版失败提示").expect("legacy");
    let en_legacy =
        steve_i18n::with(steve_i18n::EN, || h.regs.get(&me(), &id)).expect("legacy get");
    assert_eq!(en_legacy["error_kind"], "verify_failed");
    assert!(en_legacy["scene_type"].is_null(), "{en_legacy}");
    assert!(
        s(&en_legacy["error"]).contains("couldn't connect to the platform"),
        "{en_legacy}"
    );

    // Retry while app is still non-self-built: new structured error_kind overwrites verify_failed.
    retry_and_check(&h, &id).await;
    let (got_fail, row_fail) = assert_current_and_get(&h, &id).await;
    assert_eq!(got_fail["state"], "credentials_saved", "{got_fail}");
    assert_eq!(
        got_fail["error_kind"], "verify_not_self_built",
        "{got_fail}"
    );
    assert_eq!(
        row_fail.error_kind.as_deref(),
        Some("verify_not_self_built")
    );
    assert_ne!(row_fail.error.as_deref(), Some("旧版失败提示"));

    h.fake.world(|w| w.app.self_built = true);
    send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/retry"),
        None,
    )
    .await;
    let done = settle(&h, &id, ACTIVE).await;
    assert_eq!(done["state"], "succeeded", "{done}");
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_after_poll_brand_switch_classifies_bad_app_codes_as_token_rejected() {
    let h = setup().await;
    h.fake.reg_polls(vec![
        json!({"error": "authorization_pending", "user_info": {"tenant_brand": "lark"}}),
        h.fake.reg_issued("lark"),
    ]);
    h.fake.fail_next(
        Endpoint::TenantToken,
        400,
        json!({"code": 10003, "msg": "invalid app_id"}),
    );
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;
    let (got, row) = assert_current_and_get(&h, &id).await;
    assert!(row.switched, "poll should have recorded brand switch");
    assert_eq!(got["brand"], "lark", "{got}");
    assert_eq!(got["error_kind"], "verify_token_rejected", "{got}");
    assert_eq!(got["feishu_code"], 10003, "{got}");

    h.fake.fail_next(
        Endpoint::TenantToken,
        400,
        json!({"code": 10014, "msg": "app unauthorized"}),
    );
    retry_and_check(&h, &id).await;
    let (got2, _) = assert_current_and_get(&h, &id).await;
    assert_eq!(got2["error_kind"], "verify_token_rejected", "{got2}");
    assert_eq!(got2["feishu_code"], 10014, "{got2}");
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_and_ensure_running_skip_saved_row_with_error_kind_only() {
    let h = setup().await;
    h.fake.deny(Endpoint::BotInfo);
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);
    checked(&h, &id).await;

    h.fake.allow(Endpoint::BotInfo);
    fixtures::set_error_kind_only(h.env.store(), &id, "verify_network").expect("kind only");
    let before = h.fake.requests_to(Endpoint::TenantToken).len();

    assert_eq!(
        h.regs.resume().expect("resume"),
        0,
        "resume must skip rows that already carry error_kind"
    );
    let _ = send(
        &h.api,
        &me(),
        "GET",
        "/channels/feishu/registrations/current",
        None,
    )
    .await;
    let _ = send(
        &h.api,
        &me(),
        "GET",
        &format!("/channels/feishu/registrations/{id}"),
        None,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(!h.regs.has_background_task(&id));
    let row = h
        .env
        .store()
        .read(|r| feishu_registration::get(r, &id))
        .expect("read")
        .expect("row");
    assert_eq!(row.state, "credentials_saved");
    assert_eq!(row.error_kind.as_deref(), Some("verify_network"));
    assert_eq!(
        h.fake.requests_to(Endpoint::TenantToken).len(),
        before,
        "ensure_running must not spawn verify for error_kind-only row"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn record_verify_failure_suppresses_warn_when_already_cancelled() {
    let h = setup().await;
    h.fake
        .delay_endpoint(Endpoint::TenantToken, Duration::from_millis(400));
    h.fake.fail_next(
        Endpoint::TenantToken,
        400,
        json!({"code": 21001, "msg": "rejected after cancel"}),
    );
    h.fake.reg_polls(vec![h.fake.reg_issued("feishu")]);
    let id = s(&begin(&h, "feishu").await["id"]);

    eventually_sync("registration reaches verifying state", || {
        h.env
            .store()
            .read(|r| feishu_registration::get(r, &id))
            .ok()
            .flatten()
            .is_some_and(|row| row.state == "verifying")
    })
    .await;

    let start = log_len();
    let (st, cancelled) = send(
        &h.api,
        &me(),
        "POST",
        &format!("/channels/feishu/registrations/{id}/cancel"),
        None,
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(cancelled["state"], "cancelled");

    eventually_sync("verify worker exits after cancel", || {
        !h.regs.has_background_task(&id)
    })
    .await;
    let (st_get, got) = send(
        &h.api,
        &me(),
        "GET",
        &format!("/channels/feishu/registrations/{id}"),
        None,
    )
    .await;
    assert_eq!(st_get, 200, "{got}");
    assert_eq!(got["state"], "cancelled", "{got}");
    let row = h
        .env
        .store()
        .read(|r| feishu_registration::get(r, &id))
        .expect("read row")
        .expect("row exists");
    assert_eq!(row.state, "cancelled");
    assert!(row.error_kind.is_none(), "{row:?}");
    let warns = warn_logs_for(&id, start);
    assert!(
        warns.is_empty(),
        "cancelled verification failure must not emit warn!: {warns:?}"
    );
}
