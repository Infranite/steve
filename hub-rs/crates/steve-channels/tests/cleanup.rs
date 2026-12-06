//! Cleaning up what an identity brought in (`steve_channels::cleanup`): the dry run, the text
//! purge, the full cleanup with everything referenced kept, a disconnected identity by its
//! account, the backup taken first, the leftovers list, and the confirmation.

#[path = "support/cleanup_backup.rs"]
mod cleanup_backup;
#[path = "support/digest_env.rs"]
mod digest_env;
use digest_env::TestEnv;
use std::sync::Arc;
use steve_store::testkit::channels::inspect;
use steve_store::testkit::channels::seed;
use steve_store::testkit::channels::seed::people::Bot;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use serde_json::{Value, json};
use steve_channels::adapters::feishu::FeishuApp;
use steve_channels::fake::feishu::{FakeFeishu, ids};
use steve_channels::{Channels, channels_api, space_decisions};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use tempfile::TempDir;
use tower::ServiceExt;

struct H {
    env: TestEnv,
    _keys: TempDir,
    _fake: FakeFeishu,
    api: Router,
}

async fn setup() -> (H, String, String) {
    setup_with_backup(Some(false)).await
}

async fn setup_with_backup(fail: Option<bool>) -> (H, String, String) {
    let fake = FakeFeishu::start().await.expect("fake feishu");
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
        space_decisions::register(r);
    });
    steve_store::testkit::channels::seed::people::bots(env.store(), &[Bot::default()]).unwrap();
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    vault.init(WS, ME).expect("vault init");
    let app = Arc::new(FeishuApp::new());
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(vec!["http://hub.test:8440".into()], true, |_| None),
    )
    .provider(app.clone())
    .usage(Arc::new(steve_channels::usage::ChannelUsage))
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow))
        .adapter(app)
        .build();
    let routes = channels_api::routes(ch);
    let routes = if let Some(fail) = fail {
        let backup = cleanup_backup::port(
            env.store().path().to_owned(),
            env.dir.path().join("backups"),
            fail,
        );
        routes.layer(axum::Extension(backup))
    } else {
        routes
    };
    let api = connections::routes(conns)
        .merge(routes)
        .with_state(env.modules.clone());
    let h = H {
        env,
        _keys: keys,
        _fake: fake,
        api,
    };
    let (st, v) = h
        .call(
            "POST",
            "/channels",
            Some(json!({
                "adapter": "feishu_app",
                "fields": {"App ID": ids::APP_ID, "App Secret": ids::APP_SECRET},
                "config": {"api_base": h._fake.base_url()},
            })),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let con = v["connection"]["id"]
        .as_str()
        .or(v["connection_id"].as_str())
        .or(v["id"].as_str())
        .expect("connection id")
        .to_string();
    let acc = inspect::connections::account_id(h.env.store(), &con).unwrap();
    (h, con, acc)
}

impl H {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call_in_workspace(method, path, body, WS).await
    }

    async fn call_in_workspace(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        ws: &str,
    ) -> (u16, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "hub.test:8440");
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let mut req = req
            .body(match body {
                Some(b) => Body::from(b.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(caller(ws, ME));
        let res = self.api.clone().oneshot(req).await.expect("infallible");
        let status = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .expect("body");
        let v = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, v)
    }

    /// Spaces of `con` (or, `con` empty, of disconnected account `acc`): 客户群 with an auto
    /// contact (Ann), a confirmed one (Bob) and a shared auto one (Cat); 项目群 whose one message
    /// an item points at (Cat is there too), and 空群.
    fn seed(&self, p: &str, con: &str, acc: &str) {
        seed::spaces::seed_cleanup_spaces(
            self.env.store(),
            p,
            (!con.is_empty()).then_some(con),
            acc,
        )
        .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_then_text_purge() {
    let (h, con, acc) = setup().await;
    let base = inspect::spaces::spaces_for_connection(h.env.store(), &con).unwrap();
    h.seed("", &con, "");

    // confirm is required, and the target
    let (st, _) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({"connection_id": con, "level": "text"})),
        )
        .await;
    assert_eq!(st, 400);
    let (st, _) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"level": "text"})),
        )
        .await;
    assert_eq!(st, 400);
    let (st, _) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": "con_nope", "level": "text"})),
        )
        .await;
    assert_eq!(st, 404);

    // dry run: m1, m2, m4 lose their text; m3 is an item's, kept with its text
    let (st, v) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": con, "level": "text"})),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["messages"], 3, "{v}");
    assert_eq!(v["spaces"], 2 + base, "{v}");
    assert_eq!(v["contacts"], 0);
    assert_eq!(v["kept_count"], 1);
    assert_eq!(
        v["kept"][0],
        json!({"kind": "message", "id": "m3", "name": "项目群", "reason": "被事项引用"})
    );
    assert!(v.get("backup").is_none());
    assert_eq!(
        inspect::messages::count_chan_messages_by_text_null(h.env.store()).unwrap(),
        0,
        "a preview changes nothing"
    );
    h.env.take_events();

    let (st, v) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({"connection_id": con, "level": "text", "confirm": true})),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["messages"], 3);
    let evs = h.env.take_events();
    assert!(
        evs.iter().any(|e| matches!(
            e,
            steve_types::BusEvent::Domain(steve_types::DomainEvent::Channels(
                steve_types::ChannelsEvent::SpaceCleanup { id, ws }
            )) if id.as_str() == acc && ws.as_str() == WS
        )),
        "cleanup::run must emit ChannelsEvent::SpaceCleanup for {acc}, got {evs:?}"
    );
    let backup = v["backup"].as_str().expect("backup");
    assert!(steve_types::backup::SnapshotId::try_from(backup.to_owned()).is_ok());
    assert_eq!(
        inspect::messages::count_chan_messages_by_text_null_count(h.env.store()).unwrap(),
        3
    );
    assert_eq!(
        inspect::messages::message_text_by_m3(h.env.store()).unwrap(),
        "帮我跟进报价"
    );
    assert_eq!(
        inspect::messages::count_chan_messages(h.env.store()).unwrap(),
        4,
        "rows stay"
    );
    assert_eq!(
        inspect::signals::count_ext_events_by_ev1(h.env.store()).unwrap(),
        1
    );
    assert_eq!(
        inspect::audit::count_audit_by_channel_cleanup(h.env.store(), backup).unwrap(),
        1
    );
    // nothing left to purge
    let (st, v) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": con, "level": "text"})),
        )
        .await;
    assert_eq!((st, v["messages"].as_i64()), (200, Some(0)));
}

#[tokio::test(flavor = "multi_thread")]
async fn everything_but_what_is_referenced() {
    let (h, con, acc) = setup().await;
    h.seed("", &con, "");
    // Cat is also in a group of another account; Bob was confirmed by hand
    seed::people::seed_everything_but_what_is_referenced(h.env.store()).unwrap();
    let (st, v) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": con, "level": "all"})),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let kept: Vec<(String, String)> = v["kept"]
        .as_array()
        .expect("kept")
        .iter()
        .map(|k| {
            (
                format!(
                    "{}:{}",
                    k["kind"].as_str().unwrap_or(""),
                    k["id"].as_str().unwrap_or("")
                ),
                k["reason"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    assert!(
        kept.contains(&("message:m3".into(), "被事项引用".into())),
        "{kept:?}"
    );
    assert!(
        kept.contains(&("space:sp_b".into(), "里面有被引用的消息".into())),
        "{kept:?}"
    );
    assert!(
        kept.contains(&("contact:bob".into(), "你确认过".into())),
        "{kept:?}"
    );
    assert!(
        kept.contains(&("contact:cat".into(), "在别的群里".into())),
        "{kept:?}"
    );
    assert_eq!(v["contacts"], 1, "Ann: {v}");
    assert_eq!(v["accounts"], 1);
    assert_eq!(v["messages_purged"], 1, "m4 in the kept 项目群");
    let spaces = v["spaces"].as_i64().expect("spaces");
    assert!(spaces >= 2, "客户群 and 空群: {v}");

    let (st, v) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({"connection_id": con, "level": "all", "confirm": true})),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        inspect::spaces::count_spaces_by_ids(h.env.store()).unwrap(),
        0
    );
    assert_eq!(
        inspect::spaces::count_spaces_by_sp_b(h.env.store()).unwrap(),
        1
    );
    assert_eq!(
        inspect::messages::count_chan_messages_count_2(h.env.store()).unwrap(),
        0
    );
    assert_eq!(
        inspect::spaces::count_space_members(h.env.store()).unwrap(),
        0
    );
    assert_eq!(
        inspect::signals::count_ext_events_by_ev1_count(h.env.store()).unwrap(),
        0,
        "an unused signal goes"
    );
    assert_eq!(
        inspect::messages::message_text_by_m3(h.env.store()).unwrap(),
        "帮我跟进报价"
    );
    assert_eq!(
        inspect::messages::count_chan_messages_by_m4_and_text_null(h.env.store()).unwrap(),
        1
    );
    assert_eq!(
        inspect::people::count_parties_by_ann(h.env.store()).unwrap(),
        0,
        "auto contact deleted"
    );
    assert_eq!(
        inspect::people::count_accounts_by_a_ann(h.env.store()).unwrap(),
        0
    );
    assert_eq!(
        inspect::people::count_account_handles(h.env.store()).unwrap(),
        0
    );
    assert_eq!(inspect::people::count_links(h.env.store()).unwrap(), 0);
    assert_eq!(
        inspect::people::count_parties_by_ids(h.env.store()).unwrap(),
        2
    );
    // the identity itself is untouched
    assert_eq!(
        inspect::people::account_count(h.env.store(), &acc).unwrap(),
        1
    );
    assert_eq!(
        inspect::connections::count_by_id(h.env.store(), &con).unwrap(),
        1
    );
    assert!(
        steve_types::backup::SnapshotId::try_from(v["backup"].as_str().unwrap().to_owned()).is_ok()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disconnected_identity_by_its_account() {
    let (h, _con, _) = setup().await;
    seed::people::seed_disconnected_identity_by_its_account(h.env.store()).unwrap();
    h.seed("x", "", "acc_old");

    let (st, v) = h.call("GET", "/channels/cleanup/leftovers", None).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        v,
        json!([{"account_id": "acc_old", "name": "旧应用", "system_id": "feishu", "spaces": 3, "messages": 4}])
    );

    let (st, v) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({"account_id": "acc_old", "level": "all", "confirm": true})),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        (
            v["spaces"].as_i64(),
            v["messages"].as_i64(),
            v["contacts"].as_i64()
        ),
        (Some(2), Some(2), Some(1)),
        "{v}"
    );
    assert_eq!(v["name"], "旧应用");
    assert_eq!(
        inspect::spaces::count_spaces_count(h.env.store()).unwrap(),
        1,
        "项目群 stays"
    );
    let (_, v) = h.call("GET", "/channels/cleanup/leftovers", None).await;
    assert_eq!(v[0]["spaces"], 1);
    let (st, _) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"account_id": "acc_nope", "level": "all"})),
        )
        .await;
    assert_eq!(st, 404);
}

/// One space per chat: a space your identity sees is its to clean only while no other live identity
/// sees it; one it is an identity of (first seen through another, since gone) counts as its own.
#[tokio::test(flavor = "multi_thread")]
async fn only_spaces_no_other_live_identity_sees() {
    let (h, con, _) = setup().await;
    let base = inspect::spaces::spaces_for_connection(h.env.store(), &con).unwrap();
    h.seed("", &con, "");
    seed::people::seed_only_spaces_no_other_live_identity_sees(
        h.env.store(),
        &format!(r#"{{"app_connection":"{}"}}"#, con),
        &con,
    )
    .unwrap();
    let (st, v) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": con, "level": "all"})),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    // 客户群 (sp_a) is yours too: kept out; 空群 (sp_c, the other identity left) and sp_d count;
    // 项目群 (sp_b) has an item's message
    assert_eq!(v["spaces"], 2 + base, "{v}");
    let (st, v) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({"connection_id": con, "level": "all", "confirm": true})),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        inspect::spaces::count_spaces_by_ids_count(h.env.store()).unwrap(),
        0
    );
    assert_eq!(
        inspect::spaces::count_space_identities(h.env.store()).unwrap(),
        0
    );
    assert_eq!(
        inspect::spaces::count_spaces_by_sp_a(h.env.store()).unwrap(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn standalone_decisions_are_previewed_and_deleted_atomically() {
    let (h, con, _) = setup().await;
    h.seed("", &con, "");
    seed::decisions::seed_standalone_decisions_are_previewed_and_deleted_atomically(h.env.store())
        .unwrap();
    let req = json!({"connection_id":con,"level":"all"});
    let (st, preview) = h
        .call("POST", "/channels/cleanup/preview", Some(req.clone()))
        .await;
    assert_eq!(st, 200, "{preview}");
    assert_eq!(preview["decisions"], 2);
    let mut run = req.clone();
    run["confirm"] = json!(true);
    let (st, _) = h.call("POST", "/channels/cleanup", Some(run.clone())).await;
    assert_ne!(st, 200);
    assert_eq!(
        inspect::decisions::count_decisions_by_ids(h.env.store()).unwrap(),
        2
    );
    run["decision_ids"] = preview["decision_ids"].clone();
    seed::harness::install_fail_cleanup(h.env.store()).unwrap();
    let (st, _) = h.call("POST", "/channels/cleanup", Some(run.clone())).await;
    assert_ne!(st, 200);
    assert_eq!(
        inspect::decisions::count_decisions_by_ids(h.env.store()).unwrap(),
        2
    );
    assert_eq!(
        inspect::messages::message_decision_id_by_m1(h.env.store()).unwrap(),
        "d1"
    );
    seed::harness::remove_fail_cleanup(h.env.store()).unwrap();
    let (st, result) = h.call("POST", "/channels/cleanup", Some(run)).await;
    assert_eq!(st, 200, "{result}");
    assert_eq!(result["decisions"], 2);
    assert_eq!(
        inspect::decisions::count_decisions_by_ids(h.env.store()).unwrap(),
        0
    );
    assert_eq!(
        inspect::messages::count_chan_messages_count_3(h.env.store()).unwrap(),
        0
    );
    assert_eq!(
        inspect::signals::count_ext_events_count_4(h.env.store()).unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_decision_and_changed_preview_are_not_deleted() {
    let (h, con, _) = setup().await;
    h.seed("", &con, "");
    seed::decisions::seed_shared_decision_and_changed_preview_are_not_deleted(h.env.store())
        .unwrap();
    let req = json!({"connection_id":con,"level":"all"});
    let (_, preview) = h
        .call("POST", "/channels/cleanup/preview", Some(req.clone()))
        .await;
    assert_eq!(preview["decisions"], 0);
    seed::messages::clear_message_decision_id(h.env.store()).unwrap();
    let mut run = req;
    run["confirm"] = json!(true);
    run["decision_ids"] = preview["decision_ids"].clone();
    let (st, _) = h.call("POST", "/channels/cleanup", Some(run)).await;
    assert_ne!(st, 200);
    assert_eq!(
        inspect::decisions::count_decisions_by_shared(h.env.store()).unwrap(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn foreign_workspace_and_item_decisions_remain() {
    let (h, con, _) = setup().await;
    h.seed("", &con, "");
    seed::decisions::seed_decision_foreign(h.env.store()).unwrap();
    let req = json!({"connection_id":con,"level":"all","confirm":true});
    let (st, preview) = h
        .call("POST", "/channels/cleanup/preview", Some(req.clone()))
        .await;
    assert_eq!(st, 200, "{preview}");
    assert_eq!(preview["decisions"], 0);
    let (st, result) = h.call("POST", "/channels/cleanup", Some(req)).await;
    assert_eq!(st, 200, "{result}");
    assert_eq!(
        inspect::decisions::count_decisions_by_ids_count(h.env.store()).unwrap(),
        2
    );
    assert_eq!(
        inspect::spaces::count_spaces_by_ids(h.env.store()).unwrap(),
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn another_workspace_cannot_preview_or_delete() {
    let (h, con, _) = setup().await;
    h.seed("", &con, "");
    for path in ["/channels/cleanup/preview", "/channels/cleanup"] {
        let (st, _) = h
            .call_in_workspace(
                "POST",
                path,
                Some(json!({"connection_id":con,"level":"all","confirm":true})),
                "other",
            )
            .await;
        assert_ne!(st, 200);
    }
    assert_eq!(
        inspect::messages::count_chan_messages_by_m1(h.env.store()).unwrap(),
        1
    );
}

fn seed_output_records(h: &H, con: &str) {
    seed::delivery::seed_seed_output_records(h.env.store(), &con).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn output_intents_follow_text_purge_without_losing_fingerprints_or_receipts() {
    let (h, con, _) = setup().await;
    h.seed("", &con, "");
    seed_output_records(&h, &con);
    let (st, result) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({"connection_id":con,"level":"text","confirm":true})),
        )
        .await;
    assert_eq!(st, 200, "{result}");
    assert_eq!(
        inspect::delivery::output_delivery_content_by_output_delete(h.env.store()).unwrap(),
        "{}"
    );
    assert_eq!(
        inspect::delivery::output_delivery_fingerprint_by_output_delete(h.env.store()).unwrap(),
        "original-hash"
    );
    assert_eq!(
        inspect::delivery::count_output_deliveries_by_output_delete(h.env.store()).unwrap(),
        1
    );
    assert_eq!(
        inspect::delivery::output_delivery_markdown_by_output_keep(h.env.store()).unwrap(),
        "retained",
        "referenced messages remain protected"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn output_foreign_keys_follow_full_cleanup_and_rollback() {
    let (h, con, _) = setup().await;
    h.seed("", &con, "");
    seed_output_records(&h, &con);
    let req = json!({"connection_id":con,"level":"all","confirm":true});
    seed::harness::install_fail_output_cleanup(h.env.store()).unwrap();
    assert_ne!(
        h.call("POST", "/channels/cleanup", Some(req.clone()))
            .await
            .0,
        200
    );
    assert_eq!(
        inspect::delivery::count_output_deliveries(h.env.store()).unwrap(),
        2
    );
    assert_eq!(
        inspect::output_channel_preferences::count_output_channel_preferences(h.env.store())
            .unwrap(),
        2
    );
    seed::harness::remove_fail_output_cleanup(h.env.store()).unwrap();
    let (st, result) = h.call("POST", "/channels/cleanup", Some(req)).await;
    assert_eq!(st, 200, "{result}");
    assert_eq!(
        inspect::delivery::count_output_deliveries_by_output_delete_count(h.env.store()).unwrap(),
        0
    );
    assert_eq!(
        inspect::delivery::count_output_deliveries_by_output_keep(h.env.store()).unwrap(),
        1
    );
    assert_eq!(
        inspect::output_channel_preferences::count_output_channel_preferences_count(h.env.store())
            .unwrap(),
        0
    );
    assert_eq!(
        inspect::output_channel_preferences::count_output_channel_preferences_count_2(
            h.env.store()
        )
        .unwrap(),
        1
    );
    assert_eq!(
        inspect::pragma_foreign_key_check::count_pragma_foreign_key_check(h.env.store()).unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_or_failed_backup_capability_prevents_cleanup() {
    for fail in [None, Some(true)] {
        let (h, con, acc) = setup_with_backup(fail).await;
        h.seed("", &con, &acc);
        let request = json!({"connection_id":con,"level":"all","confirm":true});
        let (status, before) = h
            .call("POST", "/channels/cleanup/preview", Some(request.clone()))
            .await;
        assert_eq!(status, 200, "{before}");
        assert!(before["spaces"].as_u64().unwrap() > 0);
        let (status, result) = h
            .call("POST", "/channels/cleanup", Some(request.clone()))
            .await;
        assert_eq!(status, 500, "{result}");
        let (status, after) = h
            .call("POST", "/channels/cleanup/preview", Some(request))
            .await;
        assert_eq!(status, 200);
        assert_eq!(before, after, "backup must fail before any deletion");
        assert!(!h.env.dir.path().join("backups").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn zero_space_connection_cleanup_skips_backup_and_succeeds() {
    let (h, con, _) = setup_with_backup(None).await;
    assert_eq!(
        inspect::spaces::spaces_for_connection(h.env.store(), &con).unwrap(),
        0
    );

    let (status, preview) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": con, "level": "all"})),
        )
        .await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["spaces"], 0, "{preview}");
    assert_eq!(preview["messages"], 0, "{preview}");
    assert_eq!(preview["messages_purged"], 0, "{preview}");
    assert_eq!(preview["contacts"], 0, "{preview}");
    assert_eq!(preview["accounts"], 0, "{preview}");
    assert_eq!(preview["decisions"], 0, "{preview}");

    let (status, result) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({"connection_id": con, "level": "all", "confirm": true})),
        )
        .await;
    assert_eq!(status, 200, "{result}");
    assert!(
        result.get("backup").is_none(),
        "no-op skips backup: {result}"
    );
    assert!(!h.env.dir.path().join("backups").exists());

    let audit = h.env.store().audit_page(WS, ME, None, 200).unwrap();
    let entry = audit
        .entries
        .iter()
        .find(|e| e.action == "channel.cleanup")
        .expect("channel.cleanup audit entry");
    assert!(entry.detail["backup"].is_null(), "{entry:?}");
    assert_eq!(entry.detail["spaces"], 0, "{entry:?}");
    assert_eq!(entry.detail["messages"], 0, "{entry:?}");
    assert_eq!(entry.detail["messages_purged"], 0, "{entry:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn kept_space_standalone_decision_protects_message_from_text_purge() {
    let (h, con, _) = setup().await;
    h.seed("", &con, "");
    seed::decisions::seed_decision(h.env.store(), "d_kept_m4", 1, "m4").unwrap();

    let (status, preview) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": con, "level": "all"})),
        )
        .await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(
        preview["messages_purged"], 0,
        "standalone decision on m4 must protect m4 from kept-space purge: {preview}"
    );
    let decs = preview["decision_ids"].as_array().expect("decision_ids");
    assert!(
        !decs.iter().any(|d| d == "d_kept_m4"),
        "decision protecting kept message must stay: {preview}"
    );

    let (status, run_res) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({
                "connection_id": con,
                "level": "all",
                "confirm": true,
                "decision_ids": preview["decision_ids"],
            })),
        )
        .await;
    assert_eq!(status, 200, "{run_res}");
    assert_eq!(run_res["messages_purged"], 0, "{run_res}");
    assert_eq!(
        inspect::messages::message_text(h.env.store(), "m4").unwrap(),
        vec![json!("顺便问下")]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn targeted_space_ids_deletes_only_requested_duplicates_and_keeps_oc_and_dm() {
    let (h, con, acc) = setup().await;
    seed::spaces::seed_targeted_cleanup_prod_shape(h.env.store(), &con, &acc).unwrap();

    let preview_req = json!({
        "connection_id": con,
        "level": "all",
        "space_ids": ["sp_dup_1", "sp_dup_2", "sp_dup_1"],
    });
    let (st, preview) = h
        .call("POST", "/channels/cleanup/preview", Some(preview_req))
        .await;
    assert_eq!(st, 200, "{preview}");
    assert_eq!(preview["spaces"], 2, "{preview}");
    assert_eq!(preview["messages"], 3, "{preview}");
    assert_eq!(preview["messages_purged"], 0, "{preview}");
    assert_eq!(preview["contacts"], 1, "{preview}");
    assert_eq!(preview["accounts"], 1, "{preview}");
    assert!(
        preview["kept"]
            .as_array()
            .expect("kept")
            .iter()
            .any(|k| k["kind"] == "contact"
                && k["id"] == "p_shared"
                && k["reason"] == "在别的群里"),
        "{preview}"
    );
    assert!(!h.env.dir.path().join("backups").exists());

    let (st, result) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({
                "connection_id": con,
                "level": "all",
                "confirm": true,
                "space_ids": ["sp_dup_1", "sp_dup_2", "sp_dup_1"],
                "decision_ids": preview["decision_ids"],
            })),
        )
        .await;
    assert_eq!(st, 200, "{result}");
    assert_eq!(result["spaces"], 2, "{result}");
    assert_eq!(result["messages"], 3, "{result}");
    assert_eq!(result["messages_purged"], 0, "{result}");
    assert_eq!(result["contacts"], 1, "{result}");

    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dup_1").unwrap(),
        0
    );
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dup_2").unwrap(),
        0
    );
    assert_eq!(
        inspect::spaces::count_digest_cursor(h.env.store(), WS, "space:sp_dup_1").unwrap(),
        0
    );
    assert_eq!(
        inspect::people::count_party_by_id(h.env.store(), "p_dup_only").unwrap(),
        0
    );

    // Original oc_ group, numeric DM, untouched duplicate groups, and shared contact survive.
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_oc_group").unwrap(),
        1
    );
    assert_eq!(
        inspect::messages::count_chan_messages_by_space(h.env.store(), "sp_oc_group").unwrap(),
        2
    );
    assert_eq!(
        inspect::spaces::count_digest_cursor(h.env.store(), WS, "space:sp_oc_group").unwrap(),
        1
    );
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dm_num").unwrap(),
        1
    );
    assert_eq!(
        inspect::messages::count_chan_messages_by_space(h.env.store(), "sp_dm_num").unwrap(),
        1
    );
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dup_thread").unwrap(),
        1
    );
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dup_item").unwrap(),
        1
    );
    assert_eq!(
        inspect::people::count_party_by_id(h.env.store(), "p_shared").unwrap(),
        1
    );
    assert_eq!(
        inspect::people::count_party_by_id(h.env.store(), "p_lin").unwrap(),
        1
    );

    let backup = result["backup"].as_str().expect("backup");
    let detail_str =
        inspect::audit::audit_detail_for_cleanup_backup(h.env.store(), backup).unwrap();
    let detail: Value = serde_json::from_str(&detail_str).unwrap();
    assert_eq!(detail["space_ids"], json!(["sp_dup_1", "sp_dup_2"]));
    assert_eq!(
        inspect::pragma_foreign_key_check::count_pragma_foreign_key_check(h.env.store()).unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn targeted_space_ids_protects_conversation_messages_and_never_purges_kept_space_text() {
    let (h, con, acc) = setup().await;
    seed::spaces::seed_targeted_cleanup_prod_shape(h.env.store(), &con, &acc).unwrap();

    // Whole-connection mode still protects sp_dup_thread by `messages` and keeps existing purge_in_kept behavior.
    let (st, whole_preview) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": con, "level": "all"})),
        )
        .await;
    assert_eq!(st, 200, "{whole_preview}");
    let whole_kept = whole_preview["kept"].as_array().expect("kept");
    assert!(
        whole_kept.iter().any(|k| {
            k["kind"] == "space" && k["id"] == "sp_dup_thread" && k["reason"] == "有相关的对话记录"
        }),
        "{whole_preview}"
    );
    assert!(whole_preview["messages_purged"].as_i64().unwrap_or(0) >= 2);

    // All-kept targeted run deletes/purges nothing and skips taking a DB backup (#988 fast path).
    let (st, kept_only_run) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({
                "connection_id": con,
                "level": "all",
                "confirm": true,
                "space_ids": ["sp_dup_thread", "sp_dup_item"],
            })),
        )
        .await;
    assert_eq!(st, 200, "{kept_only_run}");
    assert_eq!(kept_only_run["spaces"], 0, "{kept_only_run}");
    assert_eq!(kept_only_run["messages_purged"], 0, "{kept_only_run}");
    assert!(kept_only_run.get("backup").is_none(), "{kept_only_run}");
    assert!(!h.env.dir.path().join("backups").exists());
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "m_dup_thread_1").unwrap(),
        (Some("keep my body".into()), "[]".into())
    );
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "m_dup_item_free").unwrap(),
        (
            Some("free msg in kept space".into()),
            r#"[{"file":"fil_kept"}]"#.into()
        )
    );

    // Mixed cleanable + kept targeted space_ids deletes sp_dup_1 while keeping sp_dup_thread & sp_dup_item untouched.
    let target_ids = json!(["sp_dup_1", "sp_dup_thread", "sp_dup_item"]);
    let (st, preview) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": con, "level": "all", "space_ids": target_ids})),
        )
        .await;
    assert_eq!(st, 200, "{preview}");
    assert_eq!(preview["spaces"], 1, "{preview}");
    assert_eq!(preview["messages"], 2, "{preview}");
    assert_eq!(preview["messages_purged"], 0, "{preview}");
    let kept = preview["kept"].as_array().expect("kept");
    assert!(
        kept.iter().any(|k| {
            k["kind"] == "space" && k["id"] == "sp_dup_thread" && k["reason"] == "有相关的对话记录"
        }),
        "{preview}"
    );
    assert!(
        kept.iter().any(|k| {
            k["kind"] == "space" && k["id"] == "sp_dup_item" && k["reason"] == "里面有被引用的消息"
        }),
        "{preview}"
    );
    assert!(
        kept.iter().any(|k| k["kind"] == "message"
            && k["id"] == "m_dup_item_ref"
            && k["reason"] == "被事项引用"),
        "{preview}"
    );

    let (st, result) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({
                "connection_id": con,
                "level": "all",
                "confirm": true,
                "space_ids": target_ids,
                "decision_ids": preview["decision_ids"],
            })),
        )
        .await;
    assert_eq!(st, 200, "{result}");
    assert_eq!(result["spaces"], 1, "{result}");
    assert_eq!(result["messages_purged"], 0, "{result}");
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dup_1").unwrap(),
        0
    );
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dup_thread").unwrap(),
        1
    );
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dup_item").unwrap(),
        1
    );
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "m_dup_thread_1").unwrap(),
        (Some("keep my body".into()), "[]".into())
    );
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "m_dup_item_ref").unwrap(),
        (Some("item msg".into()), "[]".into())
    );
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "m_dup_item_free").unwrap(),
        (
            Some("free msg in kept space".into()),
            r#"[{"file":"fil_kept"}]"#.into()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn targeted_space_ids_rejects_invalid_foreign_unowned_shared_or_empty_atomically() {
    let (h, con, acc) = setup().await;
    seed::spaces::seed_targeted_cleanup_prod_shape(h.env.store(), &con, &acc).unwrap();

    let too_many: Vec<String> = (0..=steve_channels::cleanup::MAX_CLEANUP_SPACE_IDS)
        .map(|i| format!("sp_{i}"))
        .collect();
    let invalid_cases = vec![
        json!([]),
        json!(["sp_dup_1", ""]),
        json!(["   "]),
        json!(["sp_dup_1", "sp_missing"]),
        json!(["sp_dup_1", "sp_foreign"]),
        json!(["sp_dup_1", "sp_other_conn"]),
        json!(["sp_dup_1", "sp_shared_conn"]),
        json!(too_many),
    ];

    let mut missing_err = None;
    let mut foreign_err = None;
    for bad_ids in invalid_cases {
        for (path, confirm) in [
            ("/channels/cleanup/preview", false),
            ("/channels/cleanup", true),
        ] {
            let mut body = json!({
                "connection_id": con,
                "level": "all",
                "space_ids": bad_ids,
            });
            if confirm {
                body["confirm"] = json!(true);
            }
            let (st, resp) = h.call("POST", path, Some(body)).await;
            assert_eq!(st, 400, "path={path} ids={bad_ids}: {resp}");
            let msg = resp["error"].as_str().expect("error").to_string();
            if bad_ids == json!(["sp_dup_1", "sp_missing"]) {
                missing_err = Some(msg);
            } else if bad_ids == json!(["sp_dup_1", "sp_foreign"]) {
                foreign_err = Some(msg);
            }
        }
    }
    assert_eq!(
        missing_err.unwrap().replace("sp_missing", "ID"),
        foreign_err.unwrap().replace("sp_foreign", "ID"),
        "foreign workspace IDs must be indistinguishable from missing IDs"
    );
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dup_1").unwrap(),
        1
    );
    assert!(!h.env.dir.path().join("backups").exists());

    // TOCTOU: another connection joins sp_dup_1 after preview; run rejects before backup/deletion.
    let (st, preview) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({"connection_id": con, "level": "all", "space_ids": ["sp_dup_1"]})),
        )
        .await;
    assert_eq!(st, 200, "{preview}");
    seed::spaces::seed_other_live_identity(h.env.store(), WS, "sp_dup_1", "con_other", 1).unwrap();
    let (st, run_resp) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({
                "connection_id": con,
                "level": "all",
                "confirm": true,
                "space_ids": ["sp_dup_1"],
                "decision_ids": preview["decision_ids"],
            })),
        )
        .await;
    assert_eq!(st, 400, "{run_resp}");
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "sp_dup_1").unwrap(),
        1
    );
    assert!(!h.env.dir.path().join("backups").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn targeted_space_ids_text_level_and_disconnected_account() {
    let (h, con, acc) = setup().await;
    seed::spaces::seed_targeted_cleanup_prod_shape(h.env.store(), &con, &acc).unwrap();

    // Level::Text scoped to sp_dup_1 clears only sp_dup_1 messages.
    let (st, text_resp) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({
                "connection_id": con,
                "level": "text",
                "confirm": true,
                "space_ids": ["sp_dup_1"],
            })),
        )
        .await;
    assert_eq!(st, 200, "{text_resp}");
    assert_eq!(text_resp["spaces"], 1, "{text_resp}");
    assert_eq!(text_resp["messages"], 2, "{text_resp}");
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "m_dup_1a").unwrap(),
        (None, "[]".into())
    );
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "m_oc_1").unwrap(),
        (Some("oc msg 1".into()), "[]".into())
    );
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "m_dm_1").unwrap(),
        (Some("dm msg 1".into()), "[]".into())
    );
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "m_dup_2a").unwrap(),
        (Some("dup 2a".into()), "[]".into())
    );

    // Disconnected account with targeted space_ids cleans only xsp_a and refuses live con's sp_oc_group.
    let (st, acc_preview) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({
                "account_id": "acc_old_targeted",
                "level": "all",
                "space_ids": ["xsp_a"],
            })),
        )
        .await;
    assert_eq!(st, 200, "{acc_preview}");
    assert_eq!(acc_preview["spaces"], 1, "{acc_preview}");
    let (st, acc_run) = h
        .call(
            "POST",
            "/channels/cleanup",
            Some(json!({
                "account_id": "acc_old_targeted",
                "level": "all",
                "confirm": true,
                "space_ids": ["xsp_a"],
                "decision_ids": acc_preview["decision_ids"],
            })),
        )
        .await;
    assert_eq!(st, 200, "{acc_run}");
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "xsp_a").unwrap(),
        0
    );
    assert_eq!(
        inspect::spaces::count_space_by_id(h.env.store(), "xsp_keep").unwrap(),
        1
    );
    assert_eq!(
        inspect::messages::message_text_and_attachments(h.env.store(), "xm_keep").unwrap(),
        (Some("old keep".into()), "[]".into())
    );

    let (st, wrong_target) = h
        .call(
            "POST",
            "/channels/cleanup/preview",
            Some(json!({
                "account_id": "acc_old_targeted",
                "level": "all",
                "space_ids": ["sp_oc_group"],
            })),
        )
        .await;
    assert_eq!(st, 400, "{wrong_target}");
}
