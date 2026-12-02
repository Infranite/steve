//! The external channel (`ext_ws`) end to end against a fake channel service speaking the
//! protocol (`steve_channels::fake::ext_ws`): the Hub's conformance checklist and test vectors
//! (protocol §11.2, §11.3). A connection is made through the credential form, its feed runs under
//! the connection runtime, and every message goes through the real inbound pipeline.

#[path = "support/digest_env.rs"]
mod digest_env;
use digest_env::TestEnv;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use steve_runtime::testkit::eventually_sync;
use steve_store::testkit::channels::inspect;
use steve_store::testkit::channels::seed;

use serde_json::{Value, json};
use steve_channels::adapters::ext_ws::{self, ExtWs, ExtWsHook, Timing};
use steve_channels::channel::{ActAsUser, ActTarget, MessageRef, OutContent, SendKey};
use steve_channels::fake::ext_ws::{self as fake, FakeExtWs};
use steve_channels::history::HistoryRead;
use steve_channels::inbound::{LABEL_HISTORY_BACKFILL, LABEL_HISTORY_BEFORE, LABEL_OWN};
use steve_channels::lifecycle::ConnectionRuntime;
use steve_channels::media::{MediaError, MediaFetch};
use steve_channels::{Channels, HandleRef};
use steve_flow::testkit::FakeCore;
use steve_flow::{AdapterError, FlowSetup, LinearExecutor};
use steve_modules::Clock;
use steve_modules::accounts::connections::{
    self, BlockScope, ConnCx, Connections, ConnectionsConfig, ProviderError,
};
use steve_modules::accounts::service::ensure_seeds;
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use tempfile::TempDir;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

const T: Duration = Duration::from_secs(10);

fn timing() -> Timing {
    Timing {
        ping: Duration::from_millis(300),
        silence: Duration::from_secs(3),
        hello: Duration::from_secs(3),
        call: Duration::from_secs(3),
        history: Duration::from_secs(3),
        media: Duration::from_secs(3),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(400),
        stable: Duration::from_secs(1),
    }
}

struct H {
    env: TestEnv,
    _keys: TempDir,
    fake: FakeExtWs,
    ext: Arc<ExtWs>,
    bot: Arc<ExtWs>,
    conns: Connections,
    ch: Channels,
    /// The Hub's clock when the test started (the fake's clock too).
    t0: i64,
}

async fn setup() -> H {
    setup_with_ids(steve_channels::ext::MessageIds::None).await
}

async fn setup_with_ids(ids: steve_channels::ext::MessageIds) -> H {
    let fake = FakeExtWs::start().await.expect("fake service");
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let disclosure = steve_channels::disclosure::Disclosure::new();
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
        r.outbound_check(Box::new(disclosure.clone()));
    });
    disclosure.bind(env.store().clone(), env.gateway.clone());
    let t0 = env.clock.now();
    fake.with(|w| w.now = Some(t0));
    env.store()
        .write(|w| ensure_seeds(w, WS))
        .expect("account seeds");
    env.store()
        .write(|w| {
            steve_store::Systems(w).upsert_declared(
                ext_ws::SYSTEM,
                ext_ws::SYSTEM_LABEL,
                "ext_ws",
                steve_store::now(),
            )
        })
        .expect("systems");
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    vault.init(WS, ME).expect("vault init");
    let ext = Arc::new(ExtWs::with_timing(timing()));
    let bot = Arc::new(ExtWs::bot_with_timing(timing()));
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(ext.clone())
    .provider(bot.clone())
    .usage(Arc::new(steve_channels::usage::ChannelUsage))
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow))
        .decl(ext_ws::decl().message_ids(ids))
        .decl(ext_ws::bot_decl())
        .adapter(bot.clone())
        .media(bot.clone())
        .connector(bot.clone())
        .history(bot.clone())
        .profiles(bot.clone())
        .media(ext.clone())
        .connector(ext.clone())
        .history(ext.clone())
        .profiles(ext.clone())
        .build();
    H {
        env,
        _keys: keys,
        fake,
        ext,
        bot,
        conns,
        ch,
        t0,
    }
}

fn fields(url: &str, token: &str) -> BTreeMap<String, Zeroizing<String>> {
    let mut f = BTreeMap::new();
    f.insert(ext_ws::URL.to_string(), Zeroizing::new(url.to_string()));
    f.insert(ext_ws::TOKEN.to_string(), Zeroizing::new(token.to_string()));
    f
}

impl H {
    async fn connect(&self) -> String {
        self.conns
            .create(
                &caller(WS, ME),
                ext_ws::ADAPTER,
                &fields(&self.fake.url(), fake::TOKEN),
                json!({}),
            )
            .await
            .expect("connected")
            .id
    }

    fn cx(&self, id: &str) -> ConnCx {
        self.conns.cx(WS, id).expect("cx")
    }

    /// The connection runtime with the feed, every event so far published.
    fn runtime(&self) -> (ConnectionRuntime, mpsc::Sender<steve_types::Notification>) {
        let rt = ConnectionRuntime::builder(self.ch.clone())
            .hook(
                ext_ws::ADAPTER,
                Some(ext_ws::decl()),
                Arc::new(ExtWsHook::new(self.ch.clone(), self.ext.clone())),
            )
            .hook(
                ext_ws::BOT_ADAPTER,
                Some(ext_ws::bot_decl()),
                Arc::new(ExtWsHook::new(self.ch.clone(), self.bot.clone())),
            )
            .build();
        let (tx, rx) = mpsc::channel(256);
        drop(rt.start(rx));
        self.publish(&tx);
        (rt, tx)
    }

    fn publish(&self, tx: &mpsc::Sender<steve_types::Notification>) {
        for e in self.env.take_events() {
            let _ = tx.try_send(steve_modules::testkit::notification(e));
        }
    }

    /// The messages of chat `chat`: `[text, history, outcome_label]`, oldest first.
    fn messages(&self, chat: &str) -> Vec<Vec<Value>> {
        inspect::messages::message_text_history_coalescee_by_external(self.env.store(), chat)
            .unwrap()
    }

    fn status(&self, id: &str) -> String {
        inspect::connections::connection_status_by_id(self.env.store(), id).unwrap()[0][0]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    fn cursor(&self, id: &str) -> Option<Value> {
        self.ch
            .store()
            .read(|r| steve_store::channel_positions::external_token(r, id, ext_ws::CURSOR))
            .expect("feed cursor")
            .and_then(|token| serde_json::from_str(&token).ok())
    }

    /// The fake's subscriptions so far.
    fn subscribes(&self) -> Vec<Value> {
        self.fake.calls("changes.subscribe")
    }
}

fn msg(h: &H, chat: &str, source: &str, from: &str, text: &str, dt: i64) -> Value {
    fake::message(chat, source, from, text, h.t0 + dt)
}

// ---------------------------------------------------------------------------------------------
// Connecting.

#[tokio::test(flavor = "multi_thread")]
async fn connecting_checks_the_url_says_hello_and_claims_who_is_signed_in() {
    let h = setup().await;
    let id = h.connect().await;
    // hello first, then me.get (§11.2)
    let log: Vec<String> = h
        .fake
        .with(|w| w.log.iter().map(|(m, _)| m.clone()).collect());
    assert_eq!(&log[..2], ["hello", "me.get"]);
    let hello = &h.fake.calls("hello")[0];
    assert_eq!(hello["protocol"], json!({"min": 1, "max": 1}));
    assert_eq!(hello["client"]["name"], "steve-hub");
    let r = inspect::connections::connection_handle_config_by_id(h.env.store(), &id).unwrap();
    assert_eq!(r[0][0], format!("{}:id:{}", fake::REALM, fake::ME));
    let config: Value = serde_json::from_str(r[0][1].as_str().unwrap()).unwrap();
    assert_eq!(config["realm"], fake::REALM);
    assert_eq!(config["me"], json!({"kind": "id", "value": fake::ME}));
    assert_eq!(config["url"], h.fake.url());
    assert!(
        !r[0][1].as_str().unwrap().contains(fake::TOKEN),
        "the token is never in config"
    );
    // the email alias is claimed into 我 with the primary handle
    let mail = inspect::people::account_count_by_user(h.env.store(), ME).unwrap();
    assert_eq!(mail[0][0], 1, "{mail:?}");

    // V2 at the form: a URL that is refused never dials
    let upgrades = h.fake.with(|w| w.upgrades);
    for bad in [
        "ws://localhost:7788/".to_string(),
        "ws://192.168.1.5/".into(),
        "wss://evil#@127.0.0.1/".into(),
        format!("{}?token=x", h.fake.url()),
        "https://a.example/".into(),
    ] {
        let e = h
            .conns
            .create(
                &caller(WS, ME),
                ext_ws::ADAPTER,
                &fields(&bad, fake::TOKEN),
                json!({}),
            )
            .await;
        assert!(e.is_err(), "{bad} accepted");
    }
    assert_eq!(h.fake.with(|w| w.upgrades), upgrades);
    // a token of the wrong shape is refused before a dial; a wrong one at the upgrade (401)
    assert!(
        h.conns
            .create(
                &caller(WS, ME),
                ext_ws::ADAPTER,
                &fields(&h.fake.url(), "short"),
                json!({})
            )
            .await
            .is_err()
    );
    let e = h
        .conns
        .create(
            &caller(WS, ME),
            ext_ws::ADAPTER,
            &fields(&h.fake.url(), "a-wrong-token-0123456"),
            json!({}),
        )
        .await;
    assert!(e.is_err());
    assert_eq!(h.fake.with(|w| w.refused_upgrades), 1);
}

/// V1: no common version, or a required feature missing, refuses the connection.
#[tokio::test(flavor = "multi_thread")]
async fn v1_a_service_without_a_common_version_or_a_required_feature_is_refused() {
    let h = setup().await;
    h.fake.with(|w| w.versions = vec![2]);
    let e = h
        .conns
        .create(
            &caller(WS, ME),
            ext_ws::ADAPTER,
            &fields(&h.fake.url(), fake::TOKEN),
            json!({}),
        )
        .await
        .expect_err("refused");
    assert!(format!("{e:?}").contains("协议版本"), "{e:?}");
    h.fake.with(|w| {
        w.versions = vec![1, 2];
        w.features.retain(|f| f != "messages.history");
    });
    let e = h
        .conns
        .create(
            &caller(WS, ME),
            ext_ws::ADAPTER,
            &fields(&h.fake.url(), fake::TOKEN),
            json!({}),
        )
        .await
        .expect_err("refused");
    assert!(format!("{e:?}").contains("messages.history"), "{e:?}");
}

// ---------------------------------------------------------------------------------------------
// The feed.

/// A live message is stored and acted on; the cursor is saved before the ack (§5.3); V4: a
/// message from before the watermark is only recorded.
#[tokio::test(flavor = "multi_thread")]
async fn the_feed_stores_then_saves_the_cursor_then_acks() {
    let h = setup().await;
    let id = h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    assert_eq!(h.subscribes()[0]["from"], "now");
    eventually_sync("connection healthy", || h.status(&id) == "ok").await;

    let seq = h
        .fake
        .push_message(msg(&h, "c_42", "ev_1", "u_7", "hello there", 1));
    eventually_sync("acked", || h.fake.acked() == seq).await;
    let m = h.messages("c_42");
    assert_eq!(m.len(), 1, "{m:?}");
    assert_eq!(m[0][0], "hello there");
    assert_eq!(m[0][1], Value::Null, "a live message");
    // the body was fetched with messages.get (the item has metadata only)
    assert_eq!(
        h.fake.calls("messages.get")[0]["items"][0],
        json!({"chat_id": "c_42", "source_id": "ev_1", "id": "m_ev_1"})
    );
    assert_eq!(h.cursor(&id).expect("cursor")["cursor"], format!("c:{seq}"));
    // the space got its name from the message
    let name = inspect::spaces::space_name_kind_by_c_42(h.env.store()).unwrap();
    assert_eq!(name[0], vec![json!("Chat c_42"), json!("group")]);

    // V4: written before the subscription's watermark → only recorded
    let old = msg(&h, "c_42", "ev_0", "u_7", "from before", -10_000);
    let seq = h.fake.push_message(old);
    eventually_sync("acked", || h.fake.acked() == seq).await;
    let m = h.messages("c_42");
    assert_eq!(m[0][0], "from before");
    assert_eq!(m[0][1], "backfill");
    assert_eq!(m[0][2], LABEL_HISTORY_BACKFILL);
    rt.shutdown().await;
}

/// V5: a redelivered batch (its ack was lost) is stored once and acked again.
#[tokio::test(flavor = "multi_thread")]
async fn v5_a_redelivery_is_stored_once_and_acked() {
    let h = setup().await;
    h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    h.fake.with(|w| w.lose_acks = true);
    let seq = h
        .fake
        .push_message(msg(&h, "c_42", "ev_1", "u_7", "once", 1));
    eventually_sync("acked once", || h.fake.calls("changes.ack").len() == 1).await;
    assert_eq!(h.fake.acked(), 0, "the ack was lost");
    h.fake.with(|w| w.lose_acks = false);
    h.fake.redeliver();
    eventually_sync("acked again", || h.fake.acked() == seq).await;
    assert_eq!(h.fake.calls("changes.ack").len(), 2);
    assert_eq!(h.messages("c_42").len(), 1);
    rt.shutdown().await;
}

/// V6: after a disconnect the feed resumes after the saved cursor; nothing acked comes again.
/// A remote crash costs liveness only.
#[tokio::test(flavor = "multi_thread")]
async fn v6_a_reconnect_resumes_from_the_saved_cursor() {
    let h = setup().await;
    let id = h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    let seq = h
        .fake
        .push_message(msg(&h, "c_42", "ev_1", "u_7", "one", 1));
    eventually_sync("acked", || h.fake.acked() == seq).await;
    h.fake.drop_all();
    eventually_sync("resubscribed", || h.subscribes().len() == 2).await;
    assert_eq!(
        h.subscribes()[1]["from"],
        json!({"cursor": format!("c:{seq}")})
    );
    // what came while it was away arrives after the resume
    let seq2 = h
        .fake
        .push_message(msg(&h, "c_42", "ev_2", "u_7", "two", 2));
    eventually_sync("acked", || h.fake.acked() == seq2).await;
    let m = h.messages("c_42");
    assert_eq!(m.len(), 2, "{m:?}");
    assert!(m.iter().all(|r| r[1].is_null()));
    assert_eq!(h.status(&id), "ok");
    rt.shutdown().await;
    assert!(
        h.fake.calls("disconnect").is_empty(),
        "network drop, reconnect, and Hub runtime shutdown must never send disconnect/revoke RPC"
    );
}

/// A service that gave no name at connect time names the account on a later connect; a name you
/// set yourself is never replaced.
#[tokio::test(flavor = "multi_thread")]
async fn the_account_takes_the_name_the_service_gives_later_unless_you_named_it() {
    let h = setup().await;
    h.fake.with(|w| w.me_display = String::new());
    let id = h.connect().await;
    let name = |h: &H| {
        inspect::connections::connection_display_name_by_id(h.env.store(), &id).unwrap()[0][0]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(name(&h), fake::ME, "no name yet: the handle's value");
    h.fake.with(|w| w.me_display = "Ada".into());
    let (rt, _tx) = h.runtime();
    eventually_sync("named", || name(&h) == "Ada").await;
    // renamed by you: a later connect keeps your name
    seed::people::rename_ada_at_work(h.env.store(), &id).unwrap();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    h.fake.drop_all();
    eventually_sync("resubscribed", || h.subscribes().len() == 2).await;
    assert_eq!(name(&h), "Ada (work)");
    rt.shutdown().await;
}

/// §16: the platform a service names is stored at connect and follows the service on every
/// connect; it is not part of the identity.
#[tokio::test(flavor = "multi_thread")]
async fn the_platform_a_service_names_is_kept_current_and_never_an_account_change() {
    let h = setup().await;
    h.fake.with(|w| w.platform = Some("feishu".into()));
    let id = h.connect().await;
    let platform = |h: &H| {
        let r = inspect::connections::connection_config_by_id(h.env.store(), &id).unwrap();
        let c: Value = serde_json::from_str(r[0][0].as_str().unwrap()).unwrap();
        c["platform"].clone()
    };
    assert_eq!(platform(&h), json!("feishu"));
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    // the service stops saying it: regrouped on the next connect, the connection stays
    h.fake.with(|w| w.platform = None);
    h.fake.drop_all();
    eventually_sync("resubscribed", || h.subscribes().len() == 2).await;
    eventually_sync("platform cleared", || platform(&h).is_null()).await;
    assert_eq!(h.status(&id), "ok");
    rt.shutdown().await;
    assert!(
        h.fake.calls("disconnect").is_empty(),
        "network drop, reconnect, and Hub runtime shutdown must never send disconnect/revoke RPC"
    );
}

/// V7: a cursor the service discarded → subscribe at now, and the time since the cursor was
/// saved is read back from history for every chat, only recorded.
#[tokio::test(flavor = "multi_thread")]
async fn v7_a_cursor_too_old_is_repaired_from_history_as_backfill() {
    let h = setup().await;
    let id = h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    let seq = h
        .fake
        .push_message(msg(&h, "c_42", "ev_1", "u_7", "seen", 1));
    eventually_sync("acked", || h.fake.acked() == seq).await;
    let at = h.cursor(&id).unwrap()["at"].as_i64().unwrap();
    // while away: one message the feed lost, and the cursor discarded
    h.fake.with(|w| {
        w.too_old.insert(format!("c:{seq}"));
        w.now = Some(h.t0 + 60_000);
    });
    h.fake
        .add_message(msg(&h, "c_42", "ev_lost", "u_7", "lost while away", 30_000));
    h.fake.drop_all();
    eventually_sync("history read", || {
        !h.fake.calls("messages.history").is_empty()
    })
    .await;
    let subs = h.subscribes();
    assert_eq!(subs[1]["from"], json!({"cursor": format!("c:{seq}")}));
    assert_eq!(subs[2]["from"], "now");
    let read = &h.fake.calls("messages.history")[0];
    assert_eq!(read["chat_id"], "c_42");
    assert_eq!(read["from_ms"], at);
    assert_eq!(read["to_ms"], h.t0 + 60_000);
    eventually_sync("backfilled", || h.messages("c_42").len() == 2).await;
    let m = h.messages("c_42");
    assert_eq!(m[1][0], "lost while away");
    assert_eq!(m[1][1], "backfill");
    assert_eq!(
        m[0][1],
        Value::Null,
        "the one seen before is not duplicated"
    );
    rt.shutdown().await;
}

/// V8: a gap item is repaired by reading history; what is found is only recorded, and a message
/// the Hub has already is not duplicated.
#[tokio::test(flavor = "multi_thread")]
async fn v8_a_gap_is_read_back_and_recorded_only() {
    let h = setup().await;
    h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    let seq = h
        .fake
        .push_message(msg(&h, "c_42", "ev_1", "u_7", "known", 150));
    eventually_sync("acked", || h.fake.acked() == seq).await;
    h.fake
        .add_message(msg(&h, "c_42", "ev_2", "u_8", "in the gap", 160));
    let seq = h.fake.push(vec![json!({"type": "gap", "chats": ["c_42"],
        "from_ms": h.t0 + 100, "to_ms": h.t0 + 200, "reason": "upstream reconnect"})]);
    eventually_sync("acked", || h.fake.acked() == seq).await;
    let read = &h.fake.calls("messages.history")[0];
    assert_eq!(
        (
            read["chat_id"].clone(),
            read["from_ms"].clone(),
            read["to_ms"].clone(),
            read["limit"].clone()
        ),
        (
            json!("c_42"),
            json!(h.t0 + 100),
            json!(h.t0 + 200),
            json!(50)
        )
    );
    let m = h.messages("c_42");
    assert_eq!(m.len(), 2, "{m:?}");
    assert_eq!(m[0][1], Value::Null);
    assert_eq!(
        (m[1][0].clone(), m[1][1].clone()),
        (json!("in the gap"), json!("backfill"))
    );

    // a window the service could not see whole is noted for the next report
    h.fake.with(|w| w.incomplete = true);
    let seq = h.fake.push(vec![json!({"type": "gap", "chats": ["*"],
        "from_ms": h.t0 + 100, "to_ms": h.t0 + 200})]);
    eventually_sync("acked", || h.fake.acked() == seq).await;
    let notes =
        inspect::digest_entries::digest_entrie_text_by_workspace(h.env.store(), WS).unwrap();
    assert_eq!(notes.len(), 1, "{notes:?}");
    rt.shutdown().await;
}

/// V9: your own message (`is_mine`, or a handle claimed as you) is stored as yours and never
/// answered.
#[tokio::test(flavor = "multi_thread")]
async fn v9_own_messages_are_recorded_never_answered() {
    let h = setup().await;
    h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    let mut mine = msg(&h, "c_42", "ev_1", "u_somebody", "@Ada note to self", 1);
    mine["is_mine"] = true.into();
    mine["mentions"] =
        json!([{"user": {"kind": "id", "value": fake::ME}, "name": "Ada", "is_me": true}]);
    let seq = h.fake.push_message(mine);
    eventually_sync("acked", || h.fake.acked() == seq).await;
    // `is_mine: false`, but the sender's handle is the one claimed as you
    let seq = h
        .fake
        .push_message(msg(&h, "c_42", "ev_2", fake::ME, "also me", 2));
    eventually_sync("acked", || h.fake.acked() == seq).await;
    let m = h.messages("c_42");
    assert_eq!(m.len(), 2, "{m:?}");
    assert!(m.iter().all(|r| r[2] == LABEL_OWN), "{m:?}");
    // nothing was sent
    assert!(h.fake.with(|w| w.writes.is_empty()));
    rt.shutdown().await;
}

/// V15: a batch over `max_batch_items` is not acked, and the socket is closed.
#[tokio::test(flavor = "multi_thread")]
async fn v15_a_batch_over_the_limit_closes_the_socket_unacked() {
    let h = setup().await;
    h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    let items: Vec<Value> = (0..101)
        .map(|i| fake::item_of(&msg(&h, "c_1", &format!("e{i}"), "u_7", "x", 1)))
        .collect();
    h.fake.push(items);
    eventually_sync("reconnected", || h.subscribes().len() == 2).await;
    // never acked; the next subscription starts at now
    assert!(h.fake.calls("changes.ack").is_empty());
    assert_eq!(h.subscribes()[1]["from"], "now");
    rt.shutdown().await;
}

/// V13: an expired session is shown and nothing is written; once it is back, the identity is
/// checked again and the feed resumes from the cursor.
#[tokio::test(flavor = "multi_thread")]
async fn v13_an_expired_session_waits_for_ok_then_resumes() {
    let h = setup().await;
    let id = h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    eventually_sync("connection healthy", || h.status(&id) == "ok").await;
    let seq = h
        .fake
        .push_message(msg(&h, "c_42", "ev_1", "u_7", "one", 1));
    eventually_sync("acked", || h.fake.acked() == seq).await;
    h.fake.notify(
        "session.status",
        json!({"status": "expired", "write_policy": "allowed"}),
    );
    eventually_sync("shown", || {
        inspect::connections::connection_health_by_id(h.env.store(), &id).unwrap()[0][0]
            .as_str()
            .is_some_and(|e| e.contains("重新登录"))
    })
    .await;
    // no writes while expired
    let cx = h.cx(&id);
    let e = h
        .ext
        .send(
            &cx,
            &ActTarget::Space {
                ext_id: "c_42".into(),
            },
            &OutContent::text("hi"),
            &SendKey("k_exp".into()),
        )
        .await;
    assert!(
        matches!(e, Err(AdapterError::Provider(ProviderError::Rejected(_)))),
        "{e:?}"
    );
    assert!(h.fake.calls("messages.send").is_empty());
    let me_calls = h.fake.calls("me.get").len();
    h.fake.notify(
        "session.status",
        json!({"status": "ok", "write_policy": "allowed"}),
    );
    eventually_sync("resubscribed", || h.subscribes().len() == 2).await;
    assert_eq!(h.fake.calls("me.get").len(), me_calls + 1);
    assert_eq!(
        h.subscribes()[1]["from"],
        json!({"cursor": format!("c:{seq}")})
    );
    eventually_sync("healthy again", || h.status(&id) == "ok").await;
    rt.shutdown().await;
}

/// An upgrade refused with 401 sets the connection to re-authorization; it is not redialled in
/// a loop.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_token_needs_reauthorization_without_a_reconnect_loop() {
    let h = setup().await;
    let id = h.connect().await;
    h.fake.with(|w| w.token = "another-token-0123456789".into());
    let (rt, tx) = h.runtime();
    eventually_sync("reauth", || h.status(&id) == "reauth").await;
    h.publish(&tx);
    eventually_sync("the revoked connection's run has stopped", || {
        rt.running().is_empty()
    })
    .await;
    let refused = h.fake.with(|w| w.refused_upgrades);
    // Negative window: once the revoked run stops, prove no later redial occurs.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        h.fake.with(|w| w.refused_upgrades),
        refused,
        "no redial loop"
    );
    assert!(rt.running().is_empty());
    rt.shutdown().await;
}

// ---------------------------------------------------------------------------------------------
// Writes as you.

fn space(chat: &str) -> ActTarget {
    ActTarget::Space {
        ext_id: chat.into(),
    }
}

/// V11: the same idempotency key gives the same result and one message; other params with it
/// are a conflict. A reply names its target; reactions and recall go through.
#[tokio::test(flavor = "multi_thread")]
async fn v11_writes_carry_the_sender_and_an_idempotency_key() {
    let h = setup().await;
    let id = h.connect().await;
    let cx = h.cx(&id);
    let a = h
        .ext
        .send(
            &cx,
            &space("c_42"),
            &OutContent::text("hi"),
            &SendKey("cm_1".into()),
        )
        .await
        .expect("sent");
    let b = h
        .ext
        .send(
            &cx,
            &space("c_42"),
            &OutContent::text("hi"),
            &SendKey("cm_1".into()),
        )
        .await
        .expect("sent again");
    assert_eq!(a, b);
    assert_eq!(a.source_id.as_deref(), Some("out_1"));
    assert_eq!(a.ext_id.as_deref(), Some("m_out_1"));
    assert_eq!(
        h.fake.with(|w| w.writes.len()),
        1,
        "one message at the remote"
    );
    let sent = &h.fake.calls("messages.send")[0];
    assert_eq!(
        sent["expected_sender"],
        json!({"kind": "id", "value": fake::ME})
    );
    assert_eq!(sent["idempotency_key"], "cm_1");
    let e = h
        .ext
        .send(
            &cx,
            &space("c_42"),
            &OutContent::text("other"),
            &SendKey("cm_1".into()),
        )
        .await;
    assert!(
        matches!(e, Err(AdapterError::Provider(ProviderError::Rejected(_)))),
        "{e:?}"
    );

    let to = {
        let mut r = MessageRef::platform("c_42", "m_9");
        r.source_id = Some("ev_9".into());
        r
    };
    let mut out = OutContent::text("re");
    out.at = vec![format!("{}:id:u_7", fake::REALM)];
    h.ext
        .send(
            &cx,
            &ActTarget::Reply {
                to: to.clone(),
                in_thread: true,
            },
            &out,
            &SendKey("cm_2".into()),
        )
        .await
        .expect("replied");
    let reply = &h.fake.calls("messages.reply")[0];
    assert_eq!(reply["to"], json!({"source_id": "ev_9", "id": "m_9"}));
    assert_eq!(reply["in_thread"], true);
    assert_eq!(reply["mentions"], json!([{"kind": "id", "value": "u_7"}]));
    let r = h
        .ext
        .add_reaction(&cx, &to, steve_channels::channel::ReactionKind::Ack)
        .await
        .expect("reacted");
    assert!(r.starts_with("r_"));
    assert_eq!(h.fake.calls("reactions.add")[0]["emoji"], "👀");
    h.ext.remove_reaction(&cx, &to, &r).await.expect("removed");
    h.ext.recall(&cx, &to).await.expect("recalled");
    assert_eq!(h.fake.calls("messages.recall").len(), 1);
}

/// V10: someone else signed in at the service: the write is refused before any side effect, and
/// it is a re-authorization.
#[tokio::test(flavor = "multi_thread")]
async fn v10_a_write_while_someone_else_is_signed_in_is_refused() {
    let h = setup().await;
    let id = h.connect().await;
    h.fake
        .with(|w| w.signed_in = json!({"kind": "id", "value": "u_999"}));
    let cx = h.cx(&id);
    let e = h
        .ext
        .send(
            &cx,
            &space("c_42"),
            &OutContent::text("hi"),
            &SendKey("cm_1".into()),
        )
        .await;
    // the session opened for the write sees the change at me.get already
    assert!(
        matches!(e, Err(AdapterError::Provider(ProviderError::Auth(_)))),
        "{e:?}"
    );
    assert!(h.fake.with(|w| w.writes.is_empty()));
    // over the feed's session the server refuses it with account_changed
    h.fake
        .with(|w| w.signed_in = json!({"kind": "id", "value": fake::ME}));
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    h.fake
        .with(|w| w.signed_in = json!({"kind": "id", "value": "u_999"}));
    let e = h
        .ext
        .send(
            &cx,
            &space("c_42"),
            &OutContent::text("hi"),
            &SendKey("cm_2".into()),
        )
        .await;
    assert!(
        matches!(e, Err(AdapterError::Provider(ProviderError::Auth(_)))),
        "{e:?}"
    );
    assert_eq!(h.fake.calls("messages.send").len(), 1);
    assert!(h.fake.with(|w| w.writes.is_empty()));
    rt.shutdown().await;
}

/// V12: writes are paced at `write_per_sec`; after `rate_limited` the retry waits the hint and
/// keeps the key.
#[tokio::test(flavor = "multi_thread")]
async fn v12_writes_are_paced_and_rate_limits_honoured() {
    let h = setup().await;
    let id = h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || h.subscribes().len() == 1).await;
    let cx = h.cx(&id);
    let t0 = std::time::Instant::now();
    for i in 0..10 {
        h.ext
            .send(
                &cx,
                &space("c_42"),
                &OutContent::text("x"),
                &SendKey(format!("cm_{i}")),
            )
            .await
            .expect("sent");
    }
    // a burst of 5, then 5 more at 5/s
    assert!(
        t0.elapsed() >= Duration::from_millis(900),
        "{:?}",
        t0.elapsed()
    );
    h.fake.with(|w| w.rate_limit_next = Some(800));
    let t1 = std::time::Instant::now();
    h.ext
        .send(
            &cx,
            &space("c_42"),
            &OutContent::text("y"),
            &SendKey("cm_rl".into()),
        )
        .await
        .expect("sent after the limit");
    assert!(
        t1.elapsed() >= Duration::from_millis(800),
        "{:?}",
        t1.elapsed()
    );
    let tries: Vec<Value> = h
        .fake
        .calls("messages.send")
        .into_iter()
        .filter(|p| p["idempotency_key"] == "cm_rl")
        .collect();
    assert_eq!(tries.len(), 2);
    rt.shutdown().await;
}

/// V14: with `write_policy: forbidden` a write is refused inside the Hub; the service sees none.
#[tokio::test(flavor = "multi_thread")]
async fn v14_read_only_refuses_writes_locally() {
    let h = setup().await;
    h.fake.with(|w| w.write_policy = "forbidden".into());
    let id = h.connect().await;
    let cx = h.cx(&id);
    let e = h
        .ext
        .send(
            &cx,
            &space("c_42"),
            &OutContent::text("hi"),
            &SendKey("cm_1".into()),
        )
        .await;
    assert!(
        matches!(
            e,
            Err(AdapterError::Provider(ProviderError::Blocked(
                BlockScope::Connection,
                _
            )))
        ),
        "{e:?}"
    );
    assert!(h.fake.calls("messages.send").is_empty());
    let error = h
        .ext
        .add_reaction(
            &cx,
            &MessageRef::platform("c_42", "m_9"),
            steve_channels::ReactionKind::Ack,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            AdapterError::Provider(ProviderError::Blocked(BlockScope::Connection, _))
        ),
        "{error:?}"
    );
    assert!(
        h.fake.calls("reactions.add").is_empty(),
        "global read-only rejects reactions before RPC"
    );
}

/// Exercise the actual adapter boundary, deliberately retaining a ConnCx from before a toggle.
async fn personal_write(h: &H, cx: &ConnCx, method: &str) -> Result<(), AdapterError> {
    let target = MessageRef::platform("gate-chat", "m_target");
    match method {
        "messages.send" => h
            .ext
            .send(
                cx,
                &space("gate-chat"),
                &OutContent::text("new send"),
                &SendKey("gate-send".into()),
            )
            .await
            .map(|_| ()),
        "messages.reply" => h
            .ext
            .send(
                cx,
                &ActTarget::Reply {
                    to: target,
                    in_thread: true,
                },
                &OutContent::text("new reply"),
                &SendKey("gate-reply".into()),
            )
            .await
            .map(|_| ()),
        "messages.recall" => h.ext.recall(cx, &target).await,
        "reactions.add" => h
            .ext
            .add_reaction(cx, &target, steve_channels::ReactionKind::Ack)
            .await
            .map(|_| ()),
        "reactions.remove" => h.ext.remove_reaction(cx, &target, "r_target").await,
        _ => unreachable!(),
    }
}

const PERSONAL_WRITES: [&str; 5] = [
    "messages.send",
    "messages.reply",
    "messages.recall",
    "reactions.add",
    "reactions.remove",
];

#[tokio::test(flavor = "multi_thread")]
async fn every_personal_write_requires_both_gates_without_confusing_their_sources() {
    for (hub_on, policy, target_blocked) in [
        (false, "allowed", false),
        (false, "restricted", false),
        (false, "forbidden", false),
        (true, "forbidden", false),
        (true, "restricted", true),
        (true, "restricted", false),
        (true, "allowed", false),
    ] {
        let h = setup().await;
        h.fake.with(|w| {
            w.write_policy = policy.into();
            if target_blocked {
                w.forbidden_targets.insert("gate-chat".into());
            }
        });
        let id = h.connect().await;
        let cx = h.cx(&id);
        if !hub_on {
            h.conns
                .patch(&caller(WS, ME), &id, None, Some(vec!["msg.receive".into()]))
                .unwrap();
        }
        let handshakes = h.fake.calls("hello").len();
        for method in PERSONAL_WRITES {
            let result = personal_write(&h, &cx, method).await;
            let sent = hub_on && policy != "forbidden" && !target_blocked;
            assert_eq!(
                result.is_ok(),
                sent,
                "hub={hub_on}, policy={policy}, method={method}: {result:?}"
            );
            if !hub_on {
                let error = result.unwrap_err();
                assert!(
                    matches!(error, AdapterError::Provider(ProviderError::Rejected(_))),
                    "{error:?}"
                );
                assert!(error.to_string().contains("Hub:"));
                assert!(error.to_string().contains("msg.send_as_user"));
            } else if !sent {
                let error = result.unwrap_err();
                let scope = if target_blocked {
                    BlockScope::Target
                } else {
                    BlockScope::Connection
                };
                assert!(
                    matches!(error, AdapterError::Provider(ProviderError::Blocked(s, _)) if s == scope),
                    "{error:?}"
                );
                assert!(error.to_string().contains(if target_blocked {
                    "target_forbidden"
                } else {
                    "session.write_policy=forbidden"
                }));
            }
            assert_eq!(
                h.fake.calls(method).len(),
                usize::from(hub_on && policy != "forbidden"),
                "{method}: denied local writes never reach the service"
            );
        }
        assert_eq!(
            h.fake.with(|w| w.writes.len()),
            if hub_on && policy != "forbidden" && !target_blocked {
                5
            } else {
                0
            }
        );
        if !hub_on {
            assert_eq!(
                h.fake.calls("hello").len(),
                handshakes,
                "Hub refusal precedes even dialing"
            );
        }
        // Read and write facts remain independent in both APIs, even when both gates are closed.
        let who = caller(WS, ME);
        let account = h.conns.get(&who, &id).unwrap();
        assert_eq!(account.caps.iter().any(|c| c == "msg.send_as_user"), hub_on);
        assert_eq!(
            account.detail.as_ref().unwrap()["external_write_policy"]["policy"],
            policy
        );
        let integrations = serde_json::to_value(h.conns.integrations(&who).unwrap()).unwrap();
        let c = &integrations["providers"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| p["connections"].as_array().unwrap())
            .find(|c| c["id"] == id)
            .unwrap();
        assert_eq!(c["detail"], serde_json::to_value(account.detail).unwrap());
        assert_eq!(
            c["capabilities"][1]["state"],
            if hub_on { "on" } else { "off" }
        );
        h.ext
            .read(&cx, "gate-chat", h.t0, h.t0 + 100, 1)
            .await
            .unwrap();
        assert!(
            !h.fake.calls("messages.history").is_empty(),
            "reads still work with either gate closed"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn personal_writes_recheck_both_gates_after_rate_limit_backoff() {
    for hub in [true, false] {
        let h = Arc::new(setup().await);
        let id = h.connect().await;
        let (rt, _tx) = h.runtime();
        eventually_sync("subscribed", || !h.subscribes().is_empty()).await;
        h.fake.with(|w| w.rate_limit_next = Some(1_500));
        let pending = {
            let h = h.clone();
            let cx = h.cx(&id);
            tokio::spawn(async move { personal_write(&h, &cx, "messages.send").await })
        };
        eventually_sync("rate limited", || h.fake.calls("messages.send").len() == 1).await;
        if hub {
            h.conns
                .patch(&caller(WS, ME), &id, None, Some(vec!["msg.receive".into()]))
                .unwrap();
        } else {
            h.fake.with(|w| w.write_policy = "forbidden".into());
            h.fake.notify(
                "session.status",
                json!({"status":"ok", "write_policy":"forbidden"}),
            );
            eventually_sync("policy recorded", || {
                h.conns.get(&caller(WS, ME), &id).unwrap().detail.unwrap()["external_write_policy"]
                    ["policy"]
                    == "forbidden"
            })
            .await;
        }
        let error = pending.await.unwrap().unwrap_err().to_string();
        assert!(
            error.contains(if hub {
                "Hub:"
            } else {
                "session.write_policy=forbidden"
            }),
            "{error}"
        );
        assert_eq!(
            h.fake.calls("messages.send").len(),
            1,
            "backoff cannot retain a stale grant"
        );
        assert!(h.fake.with(|w| w.writes.is_empty()));
        rt.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn enabling_personal_writes_keeps_history_read_only_and_does_not_replay_denials() {
    let h = setup().await;
    let id = h.connect().await;
    let cx = h.cx(&id);
    h.conns
        .patch(&caller(WS, ME), &id, None, Some(vec!["msg.receive".into()]))
        .unwrap();
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || !h.subscribes().is_empty()).await;
    for method in PERSONAL_WRITES {
        assert!(personal_write(&h, &cx, method).await.is_err());
    }
    h.env.clock.advance(5 * 60_000);
    h.conns
        .patch(
            &caller(WS, ME),
            &id,
            None,
            Some(vec!["msg.receive".into(), "msg.send_as_user".into()]),
        )
        .unwrap();
    // Arrives on the still-open subscription after enabling, but predates the new Hub watermark.
    let seq = h.fake.push_message(msg(
        &h,
        "gate-chat",
        "old-on-enable",
        "u_7",
        "old while disabled",
        1,
    ));
    eventually_sync("history acknowledged", || h.fake.acked() >= seq).await;
    let old = h.messages("gate-chat");
    assert_eq!(
        old[0][2], LABEL_HISTORY_BEFORE,
        "enabling does not start historical automation: {old:?}"
    );
    assert!(
        h.fake.with(|w| w.writes.is_empty()),
        "neither denied operations nor history are replayed"
    );
    // Only a new explicit operation can write, including through a context from before enabling.
    personal_write(&h, &cx, "messages.send").await.unwrap();
    assert_eq!(h.fake.with(|w| w.writes.len()), 1);
    h.conns
        .patch(&caller(WS, ME), &id, Some(true), None)
        .unwrap();
    assert!(
        personal_write(&h, &cx, "messages.recall")
            .await
            .unwrap_err()
            .to_string()
            .contains("Hub:")
    );
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_personal_connector_writes_cannot_bypass_the_hub_gate() {
    use steve_channels::connector::{ConnectorTools, Manifest};
    let h = setup().await;
    h.fake.with(|w| w.connector = Some(connector_manifest()));
    let id = h.connect().await;
    let cx = h.cx(&id);
    let manifest = Manifest::parse(&connector_manifest()).unwrap();
    let op = manifest
        .operations
        .iter()
        .find(|o| o.name == "update")
        .unwrap();
    h.conns
        .patch(&caller(WS, ME), &id, None, Some(vec!["msg.receive".into()]))
        .unwrap();
    let args = json!({"reference":"remote-id", "text":"new text"});
    let error = h
        .ext
        .call(&cx, op, args.clone(), "write-disabled")
        .await
        .unwrap_err();
    assert!(error.contains("Hub:"), "{error}");
    assert!(h.fake.calls("connector.call").is_empty());
    h.conns
        .patch(
            &caller(WS, ME),
            &id,
            None,
            Some(vec!["msg.receive".into(), "msg.send_as_user".into()]),
        )
        .unwrap();
    h.fake.with(|w| w.write_policy = "forbidden".into());
    let error = h
        .ext
        .call(&cx, op, args.clone(), "service-disabled")
        .await
        .unwrap_err();
    assert!(error.contains("session.write_policy=forbidden"), "{error}");
    assert!(h.fake.calls("connector.call").is_empty());
    h.fake.with(|w| w.write_policy = "allowed".into());
    h.ext.call(&cx, op, args, "new-write").await.unwrap();
    assert_eq!(h.fake.with(|w| w.writes.len()), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn personal_reactions_and_connector_writes_recheck_the_hub_after_pacing() {
    use steve_channels::connector::{ConnectorTools, Manifest};
    for connector in [false, true] {
        let h = Arc::new(setup().await);
        h.fake.with(|w| {
            w.limits["write_per_sec"] = json!(0.5);
            w.limits["write_burst"] = json!(1);
            w.connector = Some(connector_manifest());
        });
        let id = h.connect().await;
        let cx = h.cx(&id);
        personal_write(&h, &cx, "messages.send").await.unwrap();
        let handshakes = h.fake.calls("hello").len();
        let pending = {
            let h = h.clone();
            tokio::spawn(async move {
                if connector {
                    let manifest = Manifest::parse(&connector_manifest()).unwrap();
                    let op = manifest
                        .operations
                        .iter()
                        .find(|o| o.name == "update")
                        .unwrap();
                    h.ext
                        .call(
                            &cx,
                            op,
                            json!({"reference":"remote-id","text":"after pacing"}),
                            "paced-write",
                        )
                        .await
                        .map(|_| ())
                } else {
                    personal_write(&h, &cx, "reactions.add")
                        .await
                        .map_err(|e| e.to_string())
                }
            })
        };
        // A second hello proves the operation passed the initial Hub check. The first write
        // consumed its burst token, so this operation cannot dispatch before the pacing wait.
        eventually_sync("write session opened", || {
            h.fake.calls("hello").len() > handshakes
        })
        .await;
        h.conns
            .patch(&caller(WS, ME), &id, None, Some(vec!["msg.receive".into()]))
            .unwrap();
        let error = pending.await.unwrap().unwrap_err();
        assert!(error.contains("Hub:"), "{error}");
        assert!(h.fake.calls("reactions.add").is_empty());
        assert!(h.fake.calls("connector.call").is_empty());
        assert_eq!(
            h.fake.with(|w| w.writes.len()),
            1,
            "only the earlier explicit send was written"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Reads: history for an agent, media, people.

#[tokio::test(flavor = "multi_thread")]
async fn history_media_and_people_are_read_through_the_service() {
    let h = setup().await;
    let id = h.connect().await;
    let cx = h.cx(&id);
    for i in 0..60 {
        h.fake.add_message(msg(
            &h,
            "c_42",
            &format!("e{i}"),
            "u_7",
            &format!("m{i}"),
            i * 10,
        ));
    }
    // the Hub's range includes its end; pages are followed up to the limit
    let got = h
        .ext
        .read(&cx, "c_42", h.t0, h.t0 + 590, 55)
        .await
        .expect("history");
    assert_eq!(got.len(), 55);
    assert_eq!(got[0].text, "m0");
    assert_eq!(got[0].via.as_deref(), Some("history"));
    assert_eq!(got[0].source_id.as_deref(), Some("e0"));
    assert_eq!(
        got[0].sender.handle,
        HandleRef::new(ext_ws::SYSTEM, format!("{}:id:u_7", fake::REALM))
    );
    let reads = h.fake.calls("messages.history");
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[0]["to_ms"], h.t0 + 591);

    h.fake.with(|w| {
        w.media.insert("k_1".into(), b"PNGDATA".to_vec());
    });
    let mut r = MessageRef::platform("c_42", "m_e1");
    r.source_id = Some("e1".into());
    assert_eq!(
        h.ext.download(&cx, &r, "k_1", true, 1024).await,
        Ok(b"PNGDATA".to_vec())
    );
    assert_eq!(
        h.ext.download(&cx, &r, "k_1", true, 3).await,
        Err(MediaError::TooLarge)
    );
    assert_eq!(
        h.ext.download(&cx, &r, "nope", true, 1024).await,
        Err(MediaError::NotFound)
    );

    h.fake.with(|w| {
        w.people.insert(
            "u_7".into(),
            json!({"user": {"kind": "id", "value": "u_7"}, "display": "Grace",
                "email": "grace@example.com", "directory": true}),
        );
    });
    use steve_channels::channel::{ProfileAdapter, ProfileQuery};
    let a = h
        .ext
        .resolve_profiles(
            &cx,
            &ProfileQuery {
                space_ext_id: None,
                handles: vec![HandleRef::new(
                    ext_ws::SYSTEM,
                    format!("{}:id:u_7", fake::REALM),
                )],
                want_tenant: false,
            },
        )
        .await
        .expect("people");
    assert_eq!(a.profiles.len(), 1);
    assert_eq!(a.profiles[0].name, "Grace");
    assert_eq!(a.profiles[0].email.as_deref(), Some("grace@example.com"));
}

// Generic connector extension. Nothing in these tests contacts a real account or platform.
fn connector_manifest() -> Value {
    json!({"version":1,"id":"example","events":["issue.updated"],"operations":[
        {"name":"search","capability":"search","description":"Search documents on this account",
         "inputSchema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false},
         "annotations":{"readOnlyHint":true,"steve":{"resources":["document"],"asYou":false}}},
        {"name":"read","capability":"read","description":"Read an original by its Hub reference",
         "inputSchema":{"type":"object","properties":{"reference":{"type":"string"}},"required":["reference"],"additionalProperties":false},
         "annotations":{"readOnlyHint":true,"steve":{"resources":["document"],"asYou":false}},"bindings":{"reference":"reference"}},
        {"name":"update","capability":"write","description":"Update a referenced original",
         "inputSchema":{"type":"object","properties":{"reference":{"type":"string"},"text":{"type":"string"}},"required":["reference","text"],"additionalProperties":false},
         "annotations":{"readOnlyHint":false,"destructiveHint":true,"steve":{"resources":["document"],"asYou":true}},"bindings":{"reference":"reference"}}
    ]})
}

#[tokio::test(flavor = "multi_thread")]
async fn connector_discovery_explicit_read_references_and_unknown_write() {
    let h = setup().await;
    h.fake.with(|w| {
        w.connector = Some(connector_manifest());
        // Generic connectors need neither messaging history nor media support.
        w.features = vec!["me".into(), "changes".into()];
        w.connector_results.insert(
            "search".into(),
            json!({"content":[{"type":"text","text":"One document"}],"references":[{
            "kind":"reference","external_id":"provider-document-1","conversation_id":"project-1",
            "source_message_id":"provider-message-7","original_type":"document","title":"Design",
            "body":"must not persist","reference_id":"forged-by-plugin"}]}),
        );
        w.connector_results.insert(
            "read".into(),
            json!({"content":[{"type":"text","text":"Original fetched on demand"}]}),
        );
    });
    let conn = h.connect().await;
    let who = caller(WS, ME);
    let tools = h.ch.connector_tools(&who).await.unwrap();
    assert_eq!(tools.len(), 3);
    assert!(h.fake.calls("messages.history").is_empty());
    assert!(h.fake.calls("connector.call").is_empty());
    let search = &tools
        .iter()
        .find(|t| t.operation.name == "search")
        .unwrap()
        .name;
    let read = &tools
        .iter()
        .find(|t| t.operation.name == "read")
        .unwrap()
        .name;
    let write = &tools
        .iter()
        .find(|t| t.operation.name == "update")
        .unwrap()
        .name;
    let result =
        h.ch.connector_call(&who, search, json!({"query":"Design"}), "search-1")
            .await
            .unwrap();
    let reference = result["references"][0]["reference_id"].as_str().unwrap();
    assert!(reference.starts_with("ref_"));
    assert_ne!(reference, "forged-by-plugin");
    assert!(result["references"][0].get("external_id").is_none());
    assert!(result["references"][0].get("body").is_none());
    assert!(
        inspect::messages::message_id(h.env.store())
            .unwrap()
            .is_empty(),
        "search must not import history"
    );
    assert!(
        h.ch.connector_call(
            &who,
            read,
            json!({"reference":"provider-document-1"}),
            "bad-id"
        )
        .await
        .is_err()
    );
    assert!(
        h.ch.connector_call(
            &who,
            read,
            json!({"reference":reference,"unexpected":true}),
            "bad-schema"
        )
        .await
        .is_err()
    );
    let original =
        h.ch.connector_call(&who, read, json!({"reference":reference}), "read-1")
            .await
            .unwrap();
    assert_eq!(original["content"][0]["text"], "Original fetched on demand");
    assert_eq!(
        h.fake.calls("connector.call").last().unwrap()["arguments"]["reference"],
        "provider-document-1"
    );
    h.fake.with(|w| w.lose_connector_response = true);
    let unknown =
        h.ch.connector_call(
            &who,
            write,
            json!({"reference":reference,"text":"updated"}),
            "write-1",
        )
        .await
        .unwrap();
    assert_eq!(unknown["status"], "unknown");
    assert_eq!(unknown["retry"], false);
    assert_eq!(
        h.fake.with(|w| w.writes.len()),
        1,
        "writes must not be replayed"
    );
    seed::delivery::expire_connector_reference(h.env.store(), reference).unwrap();
    assert!(
        h.ch.connector_call(&who, read, json!({"reference":reference}), "expired")
            .await
            .unwrap_err()
            .contains("expired")
    );
    // A second personal account cannot use the first account's Hub-issued reference.
    h.fake
        .with(|w| w.signed_in = json!({"kind":"id","value":"u_other"}));
    let other = h.connect().await;
    assert_ne!(other, conn);
    let name = steve_channels::connector::tool_name(&other, "read");
    assert!(
        h.ch.connector_call(&who, &name, json!({"reference":reference}), "cross-account")
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn connector_events_reconnect_dedupe_and_no_automatic_backfill() {
    let h = setup().await;
    h.fake.with(|w| w.connector = Some(connector_manifest()));
    let _id = h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || !h.subscribes().is_empty()).await;
    let event = json!({"type":"event","event_type":"issue.updated","event_id":"stable-1",
        "occurred_ms": h.t0+1,"summary":"Issue updated","conversation_id":"project-1","topic_id":"issue-7",
        "space_id":"forged-hub-space","message_id":"forged-hub-message"});
    let seq = h.fake.push(vec![event.clone()]);
    eventually_sync("acked event", || h.fake.acked() == seq).await;
    h.fake.drop_all();
    eventually_sync("connector reconnected", || h.subscribes().len() == 2).await;
    assert_eq!(
        h.subscribes()[1]["from"],
        json!({"cursor":format!("c:{seq}")})
    );
    let seq = h.fake.push(vec![
        event,
        json!({"type":"gap","chats":["project-1"],"from_ms":h.t0-1000,"to_ms":h.t0}),
    ]);
    eventually_sync("acked duplicate and gap", || h.fake.acked() == seq).await;
    let rows = inspect::signals::signal_id_payload(h.env.store()).unwrap();
    assert_eq!(rows.len(), 1, "stable event ID deduplicates");
    assert!(!rows[0][1].as_str().unwrap().contains("forged-hub"));
    assert!(h.fake.calls("messages.history").is_empty());
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connector_rich_message_keeps_only_reference_metadata() {
    let h = setup().await;
    h.fake.with(|w| w.connector = Some(connector_manifest()));
    let _conn = h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || !h.subscribes().is_empty()).await;
    let mut m = msg(&h, "pr-7", "rich-1", "u_7", "Pull request description", 1);
    m["chat_kind"] = json!("pr");
    m["thread_id"] = json!("topic-7");
    m["reply_to"] = json!({"id":"parent-message"});
    m["sender"]["aliases"] = json!([{"kind":"email","value":"dev@example.org"}]);
    m["attachments"] = json!([
        {"type":"document","key":"original-key","title":"Design","size":42,"body":"must not persist","reference_id":"forged"},
        {"type":"webpage","key":"page-key","url":"https://example.org/design","html":"must not persist"}
    ]);
    let seq = h.fake.push_message(m);
    eventually_sync("rich reference ack", || h.fake.acked() == seq).await;
    let rows =
        inspect::messages::message_id_attachments_kind_thread_key_by_pr_7(h.env.store()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][2], "pr");
    assert_eq!(rows[0][3], "topic-7");
    assert_eq!(rows[0][4], "parent-message");
    let a: Value = serde_json::from_str(rows[0][1].as_str().unwrap()).unwrap();
    assert!(a[0]["reference_id"].as_str().unwrap().starts_with("ref_"));
    assert!(a[0].get("body").is_none());
    assert!(a[1].get("html").is_none());
    let presented = h
        .env
        .store()
        .read(|r| {
            Ok::<_, steve_modules::ApiError>(
                steve_channels::media::present(r, rows[0][0].as_str().unwrap()).unwrap(),
            )
        })
        .unwrap();
    assert!(presented.1[0].get("key").is_none());
    assert!(h.fake.calls("media.download").is_empty());
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connector_catalog_and_references_do_not_bypass_current_permissions() {
    let h = setup().await;
    h.fake.with(|w| {
        w.connector = Some(connector_manifest());
    });
    let conn = h.connect().await;
    let who = caller(WS, ME);
    let name = steve_channels::connector::tool_name(&conn, "search");
    assert_eq!(h.ch.connector_tools(&who).await.unwrap().len(), 3);
    let unknown_user = caller(WS, "not-the-account-owner");
    assert!(
        h.ch.connector_tools(&unknown_user)
            .await
            .unwrap_or_default()
            .is_empty()
    );
    h.conns
        .patch(&who, &conn, None, Some(vec!["msg.receive".into()]))
        .unwrap();
    assert_eq!(
        h.ch.connector_tools(&who).await.unwrap().len(),
        2,
        "disabled write cap hides write operations"
    );
    h.conns.patch(&who, &conn, Some(true), None).unwrap();
    assert!(
        h.ch.connector_call(&who, &name, json!({"query":"anything"}), "paused")
            .await
            .is_err()
    );
    assert!(h.fake.calls("connector.call").is_empty());
    h.conns.patch(&who, &conn, Some(false), None).unwrap();
    h.fake.with(|w| {
        w.connector.as_mut().unwrap()["operations"] = json!([]);
    });
    assert!(
        h.ch.connector_call(&who, &name, json!({"query":"anything"}), "removed")
            .await
            .unwrap_err()
            .contains("no longer declared")
    );
    assert!(
        h.fake.calls("connector.call").is_empty(),
        "cached connect metadata is not a dispatch grant"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn connector_message_binding_uses_provider_id_or_connection_source_never_hub_fingerprint() {
    let h = setup().await;
    let mut manifest = connector_manifest();
    manifest["operations"].as_array_mut().unwrap().push(json!({
        "name":"read_message","capability":"read","description":"Read one known message",
        "inputSchema":{"type":"object","properties":{"message":{"type":"string"}},"required":["message"],"additionalProperties":false},
        "annotations":{"readOnlyHint":true},"bindings":{"message":"message"}
    }));
    h.fake.with(|w| w.connector = Some(manifest));
    let conn = h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || !h.subscribes().is_empty()).await;
    let mut no_id = msg(
        &h,
        "c_42",
        "source-without-platform-id",
        "u_7",
        "No platform ID",
        1,
    );
    no_id.as_object_mut().unwrap().remove("id");
    let seq = h.fake.push_message(no_id);
    eventually_sync("stored fallback message", || h.fake.acked() == seq).await;
    let seq = h.fake.push_message(msg(
        &h,
        "c_42",
        "source-with-platform-id",
        "u_7",
        "Has platform ID",
        2,
    ));
    eventually_sync("stored platform message", || h.fake.acked() == seq).await;
    let rows =
        inspect::messages::message_id_external_id_source_id_by_connection(h.env.store(), &conn)
            .unwrap();
    assert_eq!(rows.len(), 2);
    let name = steve_channels::connector::tool_name(&conn, "read_message");
    let fallback_hub = rows
        .iter()
        .find(|row| row[2] == "source-without-platform-id")
        .unwrap()[0]
        .as_str()
        .unwrap()
        .to_string();
    for row in rows {
        let hub = row[0].as_str().unwrap();
        let stored = row[1].as_str().unwrap();
        let source = row[2].as_str().unwrap();
        h.ch.connector_call(
            &caller(WS, ME),
            &name,
            json!({"message":hub}),
            "read-message",
        )
        .await
        .unwrap();
        let calls = h.fake.calls("connector.call");
        assert!(
            !calls.last().unwrap()["arguments"]
                .to_string()
                .contains("fp:"),
            "no Hub fingerprint in any connector.call argument"
        );
        let remote = calls.last().unwrap()["arguments"]["message"]
            .as_str()
            .unwrap();
        assert!(
            !remote.starts_with("fp:"),
            "Hub-only content IDs must never reach the provider"
        );
        assert_eq!(
            remote,
            if source == "source-without-platform-id" {
                assert!(stored.starts_with("fp:"));
                source
            } else {
                assert_eq!(stored, "m_source-with-platform-id");
                stored
            }
        );
    }
    // The connection's delivery mapping is required when the platform supplied no message ID.
    seed::messages::forget_seen_message(h.env.store(), &conn, &fallback_hub).unwrap();
    let before = h.fake.calls("connector.call").len();
    assert!(
        h.ch.connector_call(
            &caller(WS, ME),
            &name,
            json!({"message":fallback_hub}),
            "missing-source"
        )
        .await
        .is_err()
    );
    assert_eq!(
        h.fake.calls("connector.call").len(),
        before,
        "missing source must be refused before dispatch"
    );
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn connector_participants_aliases_and_departed_conversation_cannot_reuse_references() {
    let h = setup().await;
    h.fake.with(|w| {
        let mut manifest = connector_manifest();
        manifest["operations"].as_array_mut().unwrap().push(json!({
            "name":"message","description":"Read one message","capability":"read",
            "inputSchema":{"type":"object","properties":{"message":{"type":"string"}},"required":["message"],"additionalProperties":false},
            "annotations":{"readOnlyHint":true},"bindings":{"message":"message"}
        }));
        w.connector = Some(manifest);
        w.connector_results.insert("search".into(), json!({"references":[{
            "kind":"reference","external_id":"doc","conversation_id":"issue-9","original_type":"document"
        }]}));
    });
    let conn = h.connect().await;
    let (rt, _tx) = h.runtime();
    eventually_sync("subscribed", || !h.subscribes().is_empty()).await;
    let seq = h
        .fake
        .push_message(msg(&h, "issue-9", "message-9", "u_7", "Issue", 1));
    eventually_sync("message ack", || h.fake.acked() == seq).await;
    let member = json!({"id":{"kind":"id","value":"u_8"},"display":"Contributor",
        "aliases":[{"kind":"email","value":"contributor@example.org"}],"role":"admin"});
    let seq = h.fake.push(vec![json!({"type":"participants","conversation_id":"issue-9","change":"added","members":[member.clone()]})]);
    eventually_sync("participant ack", || h.fake.acked() == seq).await;
    let found = inspect::spaces::space_member_role_by_issue_9(h.env.store()).unwrap();
    assert_eq!(
        found.len(),
        1,
        "participant alias resolves to the member's party"
    );
    assert_eq!(found[0][0], "admin");
    let seq = h.fake.push(vec![json!({"type":"participants","conversation_id":"issue-9","change":"removed","members":[member]})]);
    eventually_sync("participant removal ack", || h.fake.acked() == seq).await;
    assert!(
        inspect::spaces::space_member_account_id(h.env.store())
            .unwrap()
            .is_empty()
    );
    let who = caller(WS, ME);
    let search = steve_channels::connector::tool_name(&conn, "search");
    let read = steve_channels::connector::tool_name(&conn, "read");
    let message = steve_channels::connector::tool_name(&conn, "message");
    let result =
        h.ch.connector_call(&who, &search, json!({"query":"doc"}), "search")
            .await
            .unwrap();
    let reference = result["references"][0]["reference_id"].as_str().unwrap();
    h.ch.connector_call(&who, &read, json!({"reference":reference}), "before-leave")
        .await
        .unwrap();
    let rows = inspect::messages::message_id_space_id_by_issue_9(h.env.store()).unwrap();
    let (id, space) = (rows[0][0].as_str().unwrap(), rows[0][1].as_str().unwrap());
    seed::spaces::leave_space_identity(h.env.store(), &space, &conn).unwrap();
    let before = h.fake.calls("connector.call").len();
    for (tool, args) in [
        (&read, json!({"reference":reference})),
        (&message, json!({"message":id})),
    ] {
        assert!(
            h.ch.connector_call(&who, tool, args, "after-leave")
                .await
                .is_err()
        );
    }
    assert_eq!(
        h.fake.calls("connector.call").len(),
        before,
        "first-seen-via is not current membership"
    );
    assert!(h.fake.calls("messages.history").is_empty());
    rt.shutdown().await;
}

// Explicit bot identity exercises the same credential form, lifecycle, inbound and real Outbox.
fn bot_identity(h: &H) {
    h.fake.with(|w| {
        w.identity = Some("bot".into());
        w.account_identity = Some("bot".into());
    });
}

async fn connect_bot(h: &H) -> String {
    h.conns
        .create(
            &caller(WS, ME),
            ext_ws::BOT_ADAPTER,
            &fields(&h.fake.url(), fake::TOKEN),
            json!({}),
        )
        .await
        .expect("bot connected")
        .id
}

/// A read-only connection (§3.6): the first refused message opens the one card saying how to
/// allow sending, later ones are kept as not sent without a card, a rule's acknowledgement is not
/// drafted, and the service reporting writes allowed lifts it at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_connection_gives_one_notice_and_lifts_when_writes_are_allowed() {
    use steve_channels::deliver::{Auth, Delivered, OutRequest, OutTarget, Outbound, Purpose};
    use steve_channels::outbound::{BLOCKED_OPTIONS, OutLink, Outbox};
    use steve_channels::{spaces, write_blocks};
    use steve_store::base::Viewer;

    let h = setup().await;
    bot_identity(&h);
    h.fake.with(|w| w.write_policy = "forbidden".into());
    let id = connect_bot(&h).await;
    let (rt, _tx) = h.runtime();
    eventually_sync("bot subscribed", || h.subscribes().len() == 1).await;
    let now = h.ch.now();
    h.env
        .store()
        .write(|tx| {
            spaces::set_account_rules(
                tx,
                &Viewer::bare(WS, ME),
                &id,
                &json!([{"when":{"kind":"all"},"act":"reply"}]),
                now,
            )
        })
        .unwrap();
    for _ in 0..4 {
        h.env.gateway.script(
            steve_channels::disclosure::CHECK_HEAD,
            r#"{"verdict":"pass","spans":[]}"#,
        );
    }
    let outbox = Outbox::new(OutLink::new());
    let ask = |n: i64| {
        let h = &h;
        async move {
            let (ev, text) = (format!("ro_in_{n}"), format!("hello bot {n}"));
            let seq = h
                .fake
                .push_message(msg(h, "ro_chat", &ev, "u_somebody", &text, n));
            eventually_sync("inbound stored", || h.fake.acked() >= seq).await;
            let source = inspect::messages::message_id_by_ro_chat_and_incoming_and_text(
                h.env.store(),
                &text,
            )
            .unwrap()[0][0]
                .as_str()
                .unwrap()
                .to_string();
            steve_channels::flow_actions::plan_of(h.env.store(), WS, &source).unwrap()
        }
    };
    let reply = |plan: &steve_channels::respond::Plan, purpose: Purpose| OutRequest {
        target: OutTarget::reply(plan),
        text: "bot answer".into(),
        purpose,
        approve: false,
        generation: None,
        auth: Auth::Rule {
            source: plan.message_id.clone(),
            act: steve_channels::rules::Act::Reply,
        },
        operation_id: None,
    };
    let cards = || {
        inspect::decisions::decision_options_question_by_connection_and_fail(h.env.store(), &id)
            .unwrap()
    };

    // The first automatic refusal opens a full recovery card; retries require human action.
    // New bot groups default to silent record (#213); activate the group so rule replies send.
    let plan = ask(1).await;
    assert!(plan.muted, "new bot groups default to silent record");
    h.env
        .store()
        .write(|tx| {
            spaces::patch(
                tx,
                &Viewer::bare(WS, ME),
                &plan.space_id,
                &spaces::SpacePatch {
                    muted: Some(false),
                    ..Default::default()
                },
                now,
            )
        })
        .unwrap();
    let first = outbox
        .deliver(&h.ch, &reply(&plan, Purpose::Reply))
        .await
        .unwrap();
    assert!(matches!(first, Delivered::Failed { .. }), "{first:?}");
    let c = cards();
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!(
        serde_json::from_str::<Value>(c[0][0].as_str().unwrap()).unwrap(),
        json!(BLOCKED_OPTIONS)
    );
    assert!(
        c[0][1].as_str().unwrap().contains("允许这个连接发送"),
        "{c:?}"
    );
    assert!(h.fake.calls("messages.send").is_empty());
    assert!(h.fake.calls("messages.reply").is_empty());

    // the next one: not sent, kept, no second card
    let plan = ask(2).await;
    let second = outbox
        .deliver(&h.ch, &reply(&plan, Purpose::Reply))
        .await
        .unwrap();
    let Delivered::Blocked { message_id } = second else {
        panic!("{second:?}")
    };
    assert_eq!(
        inspect::messages::message_status_decision_id_by_id(h.env.store(), &message_id).unwrap()[0],
        vec![json!("failed"), Value::Null]
    );
    assert_eq!(cards().len(), 1);
    // a rule's acknowledgement is not even drafted there
    let ack = outbox
        .deliver(&h.ch, &reply(&plan, Purpose::Item))
        .await
        .unwrap();
    assert_eq!(
        ack.skip_detail().map(|s| s.code),
        Some(steve_channels::skip::SkipReason::WriteBlocked)
    );
    let space = plan.space_id.clone();
    assert!(
        h.env
            .store()
            .read(|r| write_blocks::active(r, &id, &space, h.ch.now()))
            .unwrap()
            .is_some()
    );

    // the service allows writes again: lifted at once, and the next reply goes out
    h.fake.with(|w| w.write_policy = "allowed".into());
    h.fake.notify(
        "session.status",
        json!({"status": "ok", "write_policy": "allowed"}),
    );
    eventually_sync("lifted", || {
        h.env
            .store()
            .read(|r| write_blocks::active(r, &id, &space, h.ch.now()))
            .unwrap()
            .is_none()
    })
    .await;
    let plan = ask(3).await;
    let sent = outbox
        .deliver(&h.ch, &reply(&plan, Purpose::Reply))
        .await
        .unwrap();
    let id_sent = match sent {
        Delivered::Sent { message_id } | Delivered::Queued { message_id } => message_id,
        other => panic!("{other:?}"),
    };
    h.env.clock.advance(10_000);
    outbox.send_due(&h.ch).await;
    assert_eq!(
        inspect::messages::message_status_by_id(h.env.store(), &id_sent).unwrap()[0][0],
        "sent"
    );
    assert_eq!(cards().len(), 1);
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bot_connect_claims_a_bot_not_me_and_outbox_sends_as_bot_with_source_receipt() {
    use steve_channels::deliver::{Auth, OutRequest, OutTarget, Purpose};
    use steve_channels::outbound::{OutLink, Outbox};
    use steve_channels::spaces;
    use steve_store::base::Viewer;

    let h = setup().await;
    bot_identity(&h);
    h.fake.with(|w| w.source_only = true);
    let id = connect_bot(&h).await;
    let account =
        inspect::connections::connection_kind_contact_kind_user_id_caps_by_id(h.env.store(), &id)
            .unwrap();
    assert_eq!(account[0][0], "app_bot");
    assert_eq!(account[0][1], "bot");
    assert!(account[0][2].is_null(), "a bot is not me: {account:?}");
    let caps: Vec<String> = serde_json::from_str(account[0][3].as_str().unwrap()).unwrap();
    assert!(caps.iter().any(|c| c == "msg.send"));
    assert!(!caps.iter().any(|c| c == "msg.send_as_user"));
    assert!(h.conns.cx_for(WS, &id, Some("msg.send_as_user")).is_err());
    let alias = inspect::people::account_contact_kind_user_id(h.env.store()).unwrap();
    assert_eq!(alias[0][0], "bot");
    assert!(alias[0][1].is_null());

    let (rt, _tx) = h.runtime();
    eventually_sync("bot subscribed", || h.subscribes().len() == 1).await;
    assert_eq!(
        inspect::connections::channel_settings_mode_by_connection_rows(h.env.store(), &id).unwrap()
            [0][0],
        "bot"
    );
    let mut incoming = msg(&h, "bot_chat", "bot_in", "u_somebody", "hello bot", 1);
    incoming["id"] = Value::Null;
    let seq = h.fake.push_message(incoming);
    eventually_sync("bot inbound stored", || h.fake.acked() == seq).await;
    let inbound = inspect::messages::message_id_space_id_by_bot_chat(h.env.store()).unwrap();
    let source = inbound[0][0].as_str().unwrap().to_string();
    let space_id = inbound[0][1].as_str().unwrap().to_string();
    let plan = steve_channels::flow_actions::plan_of(h.env.store(), WS, &source).unwrap();
    assert_eq!(plan.mode, spaces::Mode::Bot);
    assert!(plan.muted, "new bot groups default to silent record");
    // A source-only reply keeps its real remote source_id, not the Hub's fp: id.
    let now = h.ch.now();
    h.env
        .store()
        .write(|tx| {
            spaces::set_account_rules(
                tx,
                &Viewer::bare(WS, ME),
                &id,
                &json!([{"when":{"kind":"all"},"act":"reply"}]),
                now,
            )?;
            spaces::patch(
                tx,
                &Viewer::bare(WS, ME),
                &space_id,
                &spaces::SpacePatch {
                    muted: Some(false),
                    ..Default::default()
                },
                now,
            )
        })
        .unwrap();
    h.env.gateway.script(
        steve_channels::disclosure::CHECK_HEAD,
        r#"{"verdict":"pass","spans":[]}"#,
    );
    let outbox = Outbox::new(OutLink::new());
    let (result, check) = outbox
        .deliver_checked(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&plan),
                text: "bot answer".into(),
                purpose: Purpose::Reply,
                approve: false,
                generation: None,
                auth: Auth::Rule {
                    source: source.clone(),
                    act: steve_channels::rules::Act::Reply,
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    let out_id = match result {
        steve_channels::deliver::Delivered::Sent { message_id }
        | steve_channels::deliver::Delivered::Queued { message_id } => message_id,
        other => panic!("bot must use the real outbound path: {other:?}, disclosure: {check:?}"),
    };
    h.env.clock.advance(10_000);
    outbox.send_due(&h.ch).await;
    assert_eq!(
        inspect::messages::message_status_by_id(h.env.store(), &out_id).unwrap()[0][0],
        "sent"
    );
    let writes = h.fake.with(|w| w.writes.clone());
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0].0, "messages.reply");
    assert_eq!(writes[0].1["to"]["source_id"], "bot_in");
    assert_eq!(
        writes[0].1["expected_sender"],
        json!({"kind":"id","value":fake::ME})
    );
    assert!(writes[0].1["idempotency_key"].as_str().is_some());
    let receipt = inspect::messages::seen_message_source_id_by_connection_and_message(
        h.env.store(),
        &id,
        &out_id,
    )
    .unwrap();
    assert_eq!(receipt[0][0], writes[0].2["source_id"]);
    assert!(!space_id.is_empty());
    assert!(writes[0].2["id"].is_null());
    assert_eq!(writes[0].1["expected_identity"], "bot");
    let mut echo = msg(
        &h,
        "bot_chat",
        writes[0].2["source_id"].as_str().unwrap(),
        fake::ME,
        "bot answer",
        2,
    );
    echo["id"] = Value::Null;
    echo["is_mine"] = true.into();
    echo["sender"]["is_bot"] = true.into();
    let seq = h.fake.push_message(echo);
    eventually_sync("bot echo acked", || h.fake.acked() == seq).await;
    assert_eq!(
        inspect::messages::message_count_by_space(h.env.store(), &space_id).unwrap()[0][0],
        2,
        "source receipt deduplicates the bot's source-only echo"
    );
    // Identity switches on a live socket, even with the same handle, must be refused remotely.
    h.fake.with(|w| w.account_identity = Some("self".into()));
    assert!(
        steve_channels::channel::ChannelAdapter::send_message(
            h.bot.as_ref(),
            &h.cx(&id),
            &space("bot_chat"),
            &OutContent::text("must not become as you"),
            &SendKey("live-flip".into())
        )
        .await
        .is_err()
    );
    // A bot can never reach the self trait even when called directly by a mistaken caller.
    assert!(
        ActAsUser::send(
            h.bot.as_ref(),
            &h.cx(&id),
            &space("bot_chat"),
            &OutContent::text("not as you"),
            &SendKey("wrong".into())
        )
        .await
        .is_err()
    );
    assert_eq!(h.fake.with(|w| w.writes.len()), 1);
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bot_identity_must_be_explicit_and_match_both_hello_and_account() {
    for (hello, account) in [
        (None, None),
        (Some("bot"), None),
        (Some("self"), Some("bot")),
        (Some("bot"), Some("self")),
        (Some("unknown"), Some("bot")),
    ] {
        let h = setup().await;
        h.fake.with(|w| {
            w.identity = hello.map(str::to_string);
            w.account_identity = account.map(str::to_string);
        });
        assert!(
            h.conns
                .create(
                    &caller(WS, ME),
                    ext_ws::BOT_ADAPTER,
                    &fields(&h.fake.url(), fake::TOKEN),
                    json!({})
                )
                .await
                .is_err()
        );
        assert!(
            inspect::connections::connection_id(h.env.store())
                .unwrap()
                .is_empty()
        );
        assert!(h.fake.with(|w| w.writes.is_empty()));
    }
    let h = setup().await;
    bot_identity(&h);
    assert!(
        h.conns
            .create(
                &caller(WS, ME),
                ext_ws::ADAPTER,
                &fields(&h.fake.url(), fake::TOKEN),
                json!({})
            )
            .await
            .is_err(),
        "self cannot accept bot identity"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_account_cannot_be_reused_between_bot_and_self() {
    // Both directions retain the existing connection, owner and caps; no takeover or merge.
    for first_bot in [false, true] {
        let h = setup().await;
        let id = if first_bot {
            bot_identity(&h);
            connect_bot(&h).await
        } else {
            h.connect().await
        };
        let before =
            inspect::connections::connection_party_id_adapter_caps_by_id(h.env.store(), &id)
                .unwrap();
        h.fake.with(|w| {
            let identity = if first_bot { "self" } else { "bot" };
            w.identity = Some(identity.into());
            w.account_identity = Some(identity.into());
        });
        let other = if first_bot {
            ext_ws::ADAPTER
        } else {
            ext_ws::BOT_ADAPTER
        };
        assert!(
            h.conns
                .create(
                    &caller(WS, ME),
                    other,
                    &fields(&h.fake.url(), fake::TOKEN),
                    json!({})
                )
                .await
                .is_err()
        );
        assert_eq!(
            inspect::connections::connection_party_id_adapter_caps_by_id(h.env.store(), &id)
                .unwrap(),
            before
        );
        assert_eq!(
            inspect::connections::connection_count(h.env.store()).unwrap()[0][0],
            1
        );
        // The original provider also refuses a remote identity flip, before writing.
        let ext = if first_bot { &h.bot } else { &h.ext };
        let result = if first_bot {
            steve_channels::channel::ChannelAdapter::send_message(
                ext.as_ref(),
                &h.cx(&id),
                &space("c"),
                &OutContent::text("wrong identity"),
                &SendKey("flip".into()),
            )
            .await
        } else {
            ActAsUser::send(
                ext.as_ref(),
                &h.cx(&id),
                &space("c"),
                &OutContent::text("wrong identity"),
                &SendKey("flip".into()),
            )
            .await
        };
        assert!(result.is_err());
        assert!(h.fake.with(|w| w.writes.is_empty()));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn bot_connector_writes_require_bot_caps_and_never_discover_as_you_operations() {
    let h = setup().await;
    bot_identity(&h);
    h.fake.with(|w| {
        let mut manifest = connector_manifest();
        let mut bot_write = manifest["operations"][2].clone();
        bot_write["name"] = "update_bot".into();
        bot_write["annotations"]["steve"]["asYou"] = false.into();
        manifest["operations"]
            .as_array_mut()
            .unwrap()
            .push(bot_write);
        // Even a read advertised as as-you must not appear on a bot account.
        let mut as_you_read = manifest["operations"][1].clone();
        as_you_read["name"] = "read_as_you".into();
        as_you_read["annotations"]["steve"]["asYou"] = true.into();
        manifest["operations"]
            .as_array_mut()
            .unwrap()
            .push(as_you_read);
        w.connector = Some(manifest);
        w.features = vec!["me".into(), "changes".into()];
        w.connector_results.insert(
            "search".into(),
            json!({"references":[{
                "kind":"reference","external_id":"document-1","original_type":"document"
            }]}),
        );
    });
    let conn = connect_bot(&h).await;
    let who = caller(WS, ME);
    let tools = h.ch.connector_tools(&who).await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.operation.name.as_str()).collect();
    assert_eq!(names, ["search", "read", "update_bot"]);
    for denied in ["update", "read_as_you"] {
        assert!(
            h.ch.connector_call(
                &who,
                &steve_channels::connector::tool_name(&conn, denied),
                json!({"reference":"anything","text":"do not send"}),
                "wrong-identity"
            )
            .await
            .is_err()
        );
    }
    let search = steve_channels::connector::tool_name(&conn, "search");
    let found =
        h.ch.connector_call(&who, &search, json!({"query":"document"}), "search")
            .await
            .unwrap();
    let reference = found["references"][0]["reference_id"].as_str().unwrap();
    let update = steve_channels::connector::tool_name(&conn, "update_bot");
    h.ch.connector_call(
        &who,
        &update,
        json!({"reference":reference,"text":"bot edit"}),
        "bot-write",
    )
    .await
    .unwrap();
    let writes = h.fake.with(|w| w.writes.clone());
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].1["expected_identity"], "bot");
    assert_eq!(writes[0].1["arguments"]["reference"], "document-1");
    seed::connections::permit_receive_only(h.env.store(), &conn).unwrap();
    assert!(
        h.ch.connector_call(
            &who,
            &update,
            json!({"reference":reference,"text":"revoked"}),
            "revoked"
        )
        .await
        .is_err()
    );
    assert_eq!(h.fake.with(|w| w.writes.len()), 1);
    assert!(h.fake.calls("messages.history").is_empty());
}

/// ST-162: target_forbidden is a target policy refusal, with its original code, not disclosure.
#[tokio::test(flavor = "multi_thread")]
async fn target_refusal_preserves_ext_ws_code_and_recovers_without_disabling_other_chats() {
    let h = setup().await;
    h.fake.with(|w| {
        w.write_policy = "restricted".into();
        w.forbidden_targets.insert("c_42".into());
    });
    let id = h.connect().await;
    let cx = h.cx(&id);
    let err = h
        .ext
        .send(
            &cx,
            &space("c_42"),
            &OutContent::text("full proposed text"),
            &SendKey("cm_recover_target".into()),
        )
        .await
        .unwrap_err();
    let AdapterError::Provider(ProviderError::Blocked(BlockScope::Target, why)) = err else {
        panic!("{err:?}")
    };
    assert!(why.contains("target_forbidden (-32016)"), "{why}");
    assert!(!why.contains("泄露"));
    h.ext
        .send(
            &cx,
            &space("c_other"),
            &OutContent::text("other conversation"),
            &SendKey("cm_other_target".into()),
        )
        .await
        .unwrap();
    assert_eq!(h.fake.with(|w| w.writes.len()), 1);
    h.fake.with(|w| {
        w.forbidden_targets.clear();
    });
    let key = SendKey("cm_recover_target".into());
    let body = OutContent::text("full proposed text");
    let first = h.ext.send(&cx, &space("c_42"), &body, &key).await.unwrap();
    let again = h.ext.send(&cx, &space("c_42"), &body, &key).await.unwrap();
    assert_eq!(first, again);
    assert_eq!(
        h.fake.with(|w| w
            .writes
            .iter()
            .filter(|(_, p, _)| p["idempotency_key"] == "cm_recover_target")
            .count()),
        1
    );
}

#[test]
fn personal_send_retains_the_protocol_dedupe_window() {
    // Outbox dispatches personal accounts through ActAsUser, not ChannelAdapter. Both routes
    // must expose the protocol's 24-hour guarantee after a lost response or a Hub restart.
    let ext = ExtWs::new();
    let personal: &dyn ActAsUser = &ext;
    assert_eq!(personal.send_dedup(), Some(Duration::from_secs(24 * 3600)));
}

/// Reactions are writes too; a target-level policy refusal is not a missing reaction feature.
#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_reaction_keeps_its_target_scope_and_leaves_other_chats_writable() {
    let h = setup().await;
    h.fake.with(|w| {
        w.write_policy = "restricted".into();
        w.forbidden_targets.insert("c_42".into());
    });
    let id = h.connect().await;
    let cx = h.cx(&id);
    let error = h
        .ext
        .add_reaction(
            &cx,
            &MessageRef::platform("c_42", "m_9"),
            steve_channels::ReactionKind::Ack,
        )
        .await
        .unwrap_err();
    let AdapterError::Provider(ProviderError::Blocked(BlockScope::Target, why)) = error else {
        panic!("{error:?}")
    };
    assert!(why.contains("target_forbidden (-32016)"));
    h.ext
        .add_reaction(
            &cx,
            &MessageRef::platform("c_other", "m_other"),
            steve_channels::ReactionKind::Ack,
        )
        .await
        .unwrap();
    assert_eq!(
        h.fake.calls("reactions.add").len(),
        2,
        "a target refusal does not make other chats read-only"
    );
    assert_eq!(
        h.fake.with(|w| w.writes.len()),
        1,
        "only the accepted reaction had a side effect"
    );
}

// No polling delay: let the socket and store workers make progress and bound the whole wait.
async fn feed_wait(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(T, async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("feed progress");
}

#[tokio::test(flavor = "multi_thread")]
async fn permanently_invalid_inbound_is_retained_and_diagnosed_before_ack() {
    // Exercise an inbound contract refusal with the real pipeline (the normal external
    // adapter accepts absent platform ids; this fixture deliberately requires one).
    let h = setup_with_ids(steve_channels::ext::MessageIds::Platform).await;
    let id = h.connect().await;
    let (rt, _tx) = h.runtime();
    feed_wait(|| h.subscribes().len() == 1).await;
    let mut invalid = msg(&h, "c_dead", "dead_1", "u_7", "retain this input", 1);
    // The wire accepts this message; the stricter fixture contract refuses it.
    invalid["id"] = Value::Null;
    let seq = h.fake.push_message(invalid);
    feed_wait(|| h.fake.acked() == seq).await;
    assert_eq!(h.messages("c_dead").len(), 0);
    let dead =
        inspect::chan_ext_ws_dead_letters::chan_ext_ws_dead_letter_source_id_payload_by_connection(
            h.env.store(),
            &id,
        )
        .unwrap();
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0][0], "dead_1");
    assert!(dead[0][1].as_str().unwrap().contains("retain this input"));
    assert_eq!(
        inspect::audit::audit_action_by_target_and_channel_dead_letter(h.env.store(), &id)
            .unwrap()
            .len(),
        1
    );
    h.fake.redeliver();
    let next = h
        .fake
        .push_message(msg(&h, "c_dead", "good_2", "u_7", "next input", 2));
    feed_wait(|| h.fake.acked() == next).await;
    assert_eq!(
        inspect::chan_ext_ws_dead_letters::chan_ext_ws_dead_letter_source_id_by_connection(
            h.env.store(),
            &id
        )
        .unwrap()
        .len(),
        1
    );
    assert_eq!(h.messages("c_dead").len(), 1);
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn storage_failure_keeps_batch_cursor_for_retry() {
    let h = setup().await;
    let id = h.connect().await;
    let (rt, _tx) = h.runtime();
    feed_wait(|| h.subscribes().len() == 1).await;
    let initial = h
        .fake
        .push_message(msg(&h, "c_retry", "initial", "u_7", "first", 1));
    feed_wait(|| h.fake.acked() == initial).await;
    // A genuine storage write failure produces ApiError::Internal and must disconnect unacked.
    seed::messages::fail_inbound_message_writes(h.env.store()).unwrap();
    let retry = h
        .fake
        .push_message(msg(&h, "c_retry", "retry", "u_7", "retry me", 2));
    feed_wait(|| h.fake.sockets() == 0).await;
    rt.shutdown().await;
    assert_eq!(h.fake.acked(), initial);
    assert_eq!(h.cursor(&id).unwrap()["cursor"], format!("c:{initial}"));
    assert!(
        inspect::chan_ext_ws_dead_letters::chan_ext_ws_dead_letter_source_id_by_connection(
            h.env.store(),
            &id,
        )
        .unwrap()
        .is_empty(),
        "storage failures must retry, never dead-letter"
    );
    seed::messages::clear_inbound_message_write_fault(h.env.store()).unwrap();
    let (rt, _tx) = h.runtime();
    feed_wait(|| h.fake.acked() == retry).await;
    assert_eq!(h.messages("c_retry").len(), 2);
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn before_watermark_unknown_and_rejoined_spaces_advance_cursor_without_closing_session() {
    let h = setup().await;
    h.fake.with(|w| w.platform = Some("feishu".into()));
    let old_id = h.connect().await;
    let (rt, _tx) = h.runtime();
    feed_wait(|| h.subscribes().len() == 1).await;

    // 1. New connection + before-watermark message + genuinely unknown space -> creates space,
    // records as backfill, keeps the session open, advances cursor and acks.
    let seq_bf_new = h.fake.push_message(msg(
        &h,
        "c_new_bf",
        "bf_new",
        "u_7",
        "old in new chat",
        -10_000,
    ));
    feed_wait(|| h.fake.acked() == seq_bf_new).await;
    assert_eq!(h.subscribes().len(), 1, "session stayed open");
    assert_eq!(
        h.cursor(&old_id).expect("cursor")["cursor"],
        format!("c:{seq_bf_new}")
    );
    let m = h.messages("c_new_bf");
    assert_eq!(m.len(), 1, "{m:?}");
    assert_eq!(m[0][0], "old in new chat");
    assert_eq!(m[0][1], "backfill");
    assert_eq!(m[0][2], LABEL_HISTORY_BACKFILL);

    // 2. Live message for an unknown space still creates the space normally.
    let seq_live = h.fake.push_message(msg(
        &h,
        "c_rejoin",
        "live_1",
        "u_7",
        "live before uninstall",
        1,
    ));
    feed_wait(|| h.fake.acked() == seq_live).await;
    let m = h.messages("c_rejoin");
    assert_eq!(m.len(), 1, "{m:?}");
    assert_eq!(m[0][1], Value::Null);
    rt.shutdown().await;

    // 3. Disconnect (removes space_settings, marks spaces left) and reinstall on same platform:
    // a before-watermark message for the old chat rejoins it cleanly instead of looping.
    h.conns
        .disconnect(&caller(WS, ME), &old_id)
        .await
        .expect("disconnect old connection");
    assert_eq!(
        inspect::spaces::count_space_settings_by_workspace(h.env.store(), WS).unwrap(),
        0
    );
    let new_id = h.connect().await;
    let subs_before = h.subscribes().len();
    let (rt, _tx) = h.runtime();
    feed_wait(|| h.subscribes().len() == subs_before + 1).await;
    let seq_rejoin = h.fake.push_message(msg(
        &h,
        "c_rejoin",
        "bf_rejoin",
        "u_7",
        "before watermark after reinstall",
        -5_000,
    ));
    feed_wait(|| h.fake.acked() == seq_rejoin).await;
    assert_eq!(
        h.subscribes().len(),
        subs_before + 1,
        "reinstalled connection must not disconnect on before-watermark message"
    );
    assert_eq!(
        h.cursor(&new_id).expect("new cursor")["cursor"],
        format!("c:{seq_rejoin}")
    );
    let m = h.messages("c_rejoin");
    assert_eq!(m.len(), 2, "{m:?}");
    assert_eq!(m[0][0], "before watermark after reinstall");
    assert_eq!(m[0][1], "backfill");
    assert_eq!(m[0][2], LABEL_HISTORY_BACKFILL);
    assert_eq!(m[1][0], "live before uninstall");
    assert_eq!(m[1][1], Value::Null);
    assert!(
        inspect::spaces::count_space_settings_by_workspace(h.env.store(), WS).unwrap() >= 1,
        "space_settings restored on rejoin"
    );
    assert!(
        inspect::chan_ext_ws_dead_letters::chan_ext_ws_dead_letter_source_id_by_connection(
            h.env.store(),
            &new_id,
        )
        .unwrap()
        .is_empty()
    );
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn not_found_inbound_dead_letters_and_advances_cursor_without_closing_session() {
    let h = setup().await;
    let id = h.connect().await;
    let (rt, _tx) = h.runtime();
    feed_wait(|| h.subscribes().len() == 1).await;

    seed::spaces::drop_space_settings_on_touch(h.env.store(), "c_nf").unwrap();
    let seq_nf = h
        .fake
        .push_message(msg(&h, "c_nf", "nf_1", "u_7", "triggers not found", 1));
    feed_wait(|| h.fake.acked() == seq_nf).await;
    assert_eq!(
        h.subscribes().len(),
        1,
        "NotFound on one message must not close the session"
    );
    assert_eq!(
        h.cursor(&id).expect("cursor")["cursor"],
        format!("c:{seq_nf}")
    );
    assert_eq!(h.messages("c_nf").len(), 0);
    let dead =
        inspect::chan_ext_ws_dead_letters::chan_ext_ws_dead_letter_source_id_payload_by_connection(
            h.env.store(),
            &id,
        )
        .unwrap();
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0][0], "nf_1");
    let audit =
        inspect::audit::audit_detail_by_target_and_channel_dead_letter(h.env.store(), &id).unwrap();
    assert_eq!(audit.len(), 1);
    let detail: Value = serde_json::from_str(audit[0][0].as_str().unwrap()).unwrap();
    assert_eq!(detail["reason"], "not_found");

    seed::spaces::clear_drop_space_settings_on_touch(h.env.store()).unwrap();
    let seq_ok = h
        .fake
        .push_message(msg(&h, "c_ok", "ok_2", "u_7", "next message works", 2));
    feed_wait(|| h.fake.acked() == seq_ok).await;
    assert_eq!(h.subscribes().len(), 1, "still on the same session");
    assert_eq!(h.messages("c_ok").len(), 1);
    rt.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_feed_message_is_retained_before_ack() {
    let h = setup().await;
    let id = h.connect().await;
    let (rt, _tx) = h.runtime();
    feed_wait(|| h.subscribes().len() == 1).await;
    let seq = h.fake.push(vec![
        json!({"type": "message", "chat_id": "c_bad", "source_id": "bad"}),
    ]);
    feed_wait(|| h.fake.acked() == seq).await;
    let dead = inspect::chan_ext_ws_dead_letters::chan_ext_ws_dead_letter_payload_by_connection(
        h.env.store(),
        &id,
    )
    .unwrap();
    assert_eq!(dead.len(), 1);
    assert!(dead[0][0].as_str().unwrap().contains("bad"));
    assert_eq!(
        inspect::audit::audit_action_by_target_and_channel_dead_letter(h.env.store(), &id)
            .unwrap()
            .len(),
        1
    );
    rt.shutdown().await;
}
