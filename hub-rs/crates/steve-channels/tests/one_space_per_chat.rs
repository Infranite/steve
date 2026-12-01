//! One space per platform chat (migration 88): your account through a channel service that names
//! the bot's platform joins the bot's space as one more identity, whichever came first; a message
//! both received is stored once and carries both identities (`seen_by`); another member of the
//! workspace can read all stored copies in single-user mode, with identity records preserved. A generic service
//! that names no platform keeps its own space.

#[path = "support/digest_env.rs"]
mod digest_env;
use digest_env::TestEnv;
use std::sync::Arc;
use steve_store::testkit::channels::inspect;
use steve_store::testkit::channels::seed;

use serde_json::{Value, json};
use steve_channels::channel::Sender;
use steve_channels::ext::{ChannelDecl, MessageIds};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::{Channels, HandleRef, Inbound, InboundMessage, SpaceKind, messages};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::accounts::repo::NewAccount;
use steve_modules::contacts::service::ensure_base;
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::uid;
use tempfile::TempDir;

/// Your account through a channel service: no message ids, no bot app of its own.
const SIDE: &str = "test_self";
const T: i64 = 1_700_000_000_000;

struct H {
    env: TestEnv,
    _keys: TempDir,
    conns: Connections,
    ch: Channels,
    /// The fake bot's connection (provider ids).
    bot: String,
    /// Your connection through the service.
    mine: String,
}

/// `precision`: the side's time precision; the bot's is 1 ms.
fn setup(precision: i64, proxy_config: Value) -> H {
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core.clone());
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    // the Hub's clock where the messages are: they are news, not history
    env.clock.set(T);
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    let fake = Arc::new(FakeChannel::new());
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(fake.clone())
    .usage(Arc::new(steve_channels::usage::ChannelUsage))
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow))
        .adapter(fake.clone())
        .decl(
            ChannelDecl::new(FakeChannel::ID)
                .handle_system(FakeChannel::SYSTEM)
                .created_precision_ms(1),
        )
        .decl(
            ChannelDecl::new(SIDE)
                .handle_system(FakeChannel::SYSTEM)
                .message_ids(MessageIds::None)
                .created_precision_ms(precision),
        )
        .build();
    let (bot, _) = FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("bot");
    let mine = env
        .store()
        .write(|w| -> steve_modules::ApiResult<String> {
            let me = ensure_base(w, &caller(WS, ME))?;
            let a = steve_store::Accounts(w).insert(
                WS,
                &NewAccount {
                    system_id: FakeChannel::SYSTEM.into(),
                    family: "slack_user".into(),
                    party_id: me.id,
                    kind: "personal".into(),
                    handle: "upx".into(),
                    handle_display: "upx".into(),
                    display_name: "我".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let con = uid("con");
            steve_store::Connections(w).insert(&steve_store::ConnRow {
                id: con.clone(),
                workspace_id: WS.into(),
                account_id: a.id,
                adapter: SIDE.into(),
                auth: "none".into(),
                granted_scopes: vec![],
                caps: vec!["msg.receive".into(), "msg.send_as_user".into()],
                credential_item: None,
                status: "ok".into(),
                health: Default::default(),
                config: proxy_config.clone(),
                last_sync: None,
                created_by: ME.into(),
                revision: 1,
                created: 1,
                updated: 1,
            })?;
            Ok(con)
        })
        .expect("your connection");
    fake.space(
        "G1",
        "运维群",
        SpaceKind::Group,
        false,
        &[("ualice", "王小丽"), ("ubob", "张伟")],
    );
    H {
        env,
        _keys: keys,
        conns,
        ch,
        bot,
        mine,
    }
}

/// Alice on the bot, with a provider id.
fn bot_copy(id: &str, text: &str, created: i64) -> InboundMessage {
    let mut m = FakeChannel::message("G1", id, "ualice", text);
    m.created = created;
    m
}

/// Alice on your side, without one: known by her email there, with her chat handle as an alias.
fn own_copy(text: &str, created: i64, source: Option<&str>) -> InboundMessage {
    let sender = Sender::new(HandleRef::new("mail", "alice@example.com"))
        .alias(FakeChannel::handle("ualice"));
    let m = InboundMessage::without_id("G1", sender, text, created);
    match source {
        Some(s) => m.source_id(s),
        None => m,
    }
}

async fn push(h: &H, conn: &str, m: InboundMessage) -> Inbound {
    h.ch.on_inbound(WS, conn, m).await.expect("inbound")
}

fn spaces_of_g1(h: &H) -> Vec<String> {
    inspect::spaces::space_id_by_g1_rows(h.env.store())
        .unwrap()
        .into_iter()
        .map(|r| r[0].as_str().unwrap().to_string())
        .collect()
}

/// `(text, seen_by)` of the stored messages, oldest first.
fn seen(h: &H) -> Vec<(String, i64)> {
    inspect::messages::message_text_seen_by_by_incoming(h.env.store())
        .unwrap()
        .into_iter()
        .map(|r| (r[0].as_str().unwrap().to_string(), r[1].as_i64().unwrap()))
        .collect()
}

fn page_as(h: &H, space: &str, user: &str) -> Vec<String> {
    let (space, user) = (space.to_string(), user.to_string());
    messages::page(h.env.store(), &space, &user, None, 50)
        .expect("page")
        .into_iter()
        .rev()
        .map(|m| m.text.unwrap_or_default())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_bot_and_your_account_through_a_service_share_one_space_and_one_copy() {
    let h = setup(1000, json!({ "platform": FakeChannel::SYSTEM }));
    push(&h, &h.bot, bot_copy("om_1", "今天发布吗", T)).await;
    // your copy of the same message, and one only you received
    let dup = push(&h, &h.mine, own_copy("今天发布吗", T + 200, Some("ev1"))).await;
    assert!(dup.duplicate);
    push(&h, &h.mine, own_copy("我先看一下", T + 5_000, Some("ev2"))).await;
    let spaces = spaces_of_g1(&h);
    assert_eq!(spaces.len(), 1, "one space for the chat");
    let ids = inspect::spaces::space_identity_connection_id_ordinal_owner_user_by_space(
        h.env.store(),
        &spaces[0],
    )
    .unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(
        (ids[0][0].as_str(), ids[0][1].as_i64(), &ids[0][2]),
        (Some(h.bot.as_str()), Some(0), &Value::Null)
    );
    assert_eq!(
        (ids[1][0].as_str(), ids[1][1].as_i64(), ids[1][2].as_str()),
        (Some(h.mine.as_str()), Some(1), Some(ME))
    );
    assert_eq!(
        seen(&h),
        [
            ("今天发布吗".to_string(), 0b11),
            ("我先看一下".to_string(), 0b10)
        ]
    );
    // the bot speaks there; your account only listens
    let space = spaces[0].clone();
    let voice = h
        .env
        .store()
        .read(move |r| steve_channels::spaces::voice(r, &space))
        .expect("voice");
    assert_eq!(voice.as_deref(), Some(h.bot.as_str()));
    // Single-user reads include both identities; receipt and outbound voice identity stay intact.
    assert_eq!(
        page_as(&h, &spaces[0], "someone_else"),
        ["今天发布吗", "我先看一下"]
    );
    assert_eq!(page_as(&h, &spaces[0], ME), ["今天发布吗", "我先看一下"]);
    let before_reads = seen(&h);
    h.env
        .store()
        .read(|_| -> steve_modules::ApiResult<()> {
            let page = messages::page_before(h.env.store(), &spaces[0], "someone_else", None, 50)?;
            assert_eq!(page.len(), 2);
            let older = messages::page_before(
                h.env.store(),
                &spaces[0],
                "someone_else",
                Some((page[0].created, &page[0].id)),
                50,
            )?;
            assert_eq!(older.len(), 1);
            assert_eq!(older[0].text.as_deref(), Some("今天发布吗"));
            Ok(())
        })
        .unwrap();
    assert_eq!(
        seen(&h),
        before_reads,
        "reads must not rewrite receiving identity bits"
    );
    // A historical bit with no remaining identity row must not hide the message either.
    seed::messages::reset_fixture_seen_by(h.env.store()).unwrap();
    assert_eq!(page_as(&h, &spaces[0], "someone_else").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bot_that_comes_later_joins_the_space_your_account_made() {
    let h = setup(1000, json!({ "platform": FakeChannel::SYSTEM }));
    push(&h, &h.mine, own_copy("只有我看到的", T, Some("ev0"))).await;
    push(&h, &h.bot, bot_copy("om_2", "大家好", T + 10_000)).await;
    let spaces = spaces_of_g1(&h);
    assert_eq!(spaces.len(), 1, "{spaces:?}");
    // Joining a bot does not restrict single-user reads of the earlier personal copy.
    assert_eq!(
        page_as(&h, &spaces[0], "someone_else"),
        ["只有我看到的", "大家好"]
    );
    assert_eq!(page_as(&h, &spaces[0], ME), ["只有我看到的", "大家好"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_that_names_no_platform_keeps_its_own_space() {
    let h = setup(1000, json!({}));
    push(&h, &h.bot, bot_copy("om_1", "今天发布吗", T)).await;
    push(&h, &h.mine, own_copy("我先看一下", T + 5_000, Some("ev2"))).await;
    assert_eq!(spaces_of_g1(&h).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn reinstalled_connection_backfill_and_live_rejoin_disconnected_space_and_create_new_spaces()
{
    use steve_channels::inbound::{History, LABEL_HISTORY_BACKFILL};
    use steve_channels::{Next, spaces};
    use steve_modules::ApiError;

    let h = setup(1000, json!({ "platform": FakeChannel::SYSTEM }));
    // Initial personal connection creates space G1 with space_settings.
    let first =
        h.ch.on_message(WS, &h.mine, own_copy("before uninstall", T, Some("ev_old")))
            .await
            .expect("initial message");
    let space_id = first.space_id.clone();

    // Uninstalling / disconnecting removes space_settings and marks the space left.
    h.conns
        .disconnect(&caller(WS, ME), &h.mine)
        .await
        .expect("disconnect old personal connection");
    assert_eq!(
        inspect::spaces::count_space_settings_by_workspace(h.env.store(), WS).unwrap(),
        0
    );
    let left_row = h
        .env
        .store()
        .read(|r| steve_store::channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .expect("historical space kept");
    assert_eq!(left_row.status, "left");

    // Reinstalled connection on the same platform (no active spaces of its own yet).
    let reinstalled = h
        .env
        .store()
        .write(|w| -> steve_modules::ApiResult<String> {
            let account = steve_store::accounts::by_any_handle(w, WS, "upx")?
                .expect("personal account retained");
            let con = uid("con");
            steve_store::Connections(w).insert(&steve_store::ConnRow {
                id: con.clone(),
                workspace_id: WS.into(),
                account_id: account,
                adapter: SIDE.into(),
                auth: "none".into(),
                granted_scopes: vec![],
                caps: vec!["msg.receive".into(), "msg.send_as_user".into()],
                credential_item: None,
                status: "ok".into(),
                health: Default::default(),
                config: json!({ "platform": FakeChannel::SYSTEM }),
                last_sync: None,
                created_by: ME.into(),
                revision: 1,
                created: T + 10_000,
                updated: T + 10_000,
            })?;
            Ok(con)
        })
        .expect("reinstalled connection");

    // 1. Backfill message (before watermark) for previously disconnected G1 rejoins the space,
    // restores space_settings and reactivates it instead of failing with ApiError::NotFound.
    let backfill_rejoin =
        h.ch.on_message(
            WS,
            &reinstalled,
            own_copy("backfill after reinstall", T + 1_000, Some("ev_bf1")).backfill(),
        )
        .await
        .expect("rejoin backfill must succeed");
    assert_eq!(backfill_rejoin.space_id, space_id);
    assert_eq!(backfill_rejoin.history, Some(History::Backfill));
    assert_eq!(backfill_rejoin.next, Next::Record(LABEL_HISTORY_BACKFILL));
    let rejoined_row = h
        .env
        .store()
        .read(|r| steve_store::channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .expect("rejoined space");
    assert_eq!(rejoined_row.status, "active");
    assert_eq!(rejoined_row.connection_id, reinstalled);
    h.env
        .store()
        .read(|r| spaces::settings(r, &space_id))
        .expect("space_settings restored on rejoin");
    assert_eq!(
        page_as(&h, &space_id, ME),
        ["before uninstall", "backfill after reinstall"]
    );

    // 2. Backfill message for a genuinely unknown space creates it and records only.
    let mut new_backfill =
        own_copy("unknown chat backfill", T + 2_000, Some("ev_bf_new")).backfill();
    new_backfill.space_ext_id = "G_NEW_BACKFILL".into();
    new_backfill.space_name = Some("New Backfill Group".into());
    let created_bf =
        h.ch.on_message(WS, &reinstalled, new_backfill)
            .await
            .expect("unknown backfill creates space");
    assert!(created_bf.space_created);
    assert_eq!(created_bf.history, Some(History::Backfill));
    assert_eq!(created_bf.next, Next::Record(LABEL_HISTORY_BACKFILL));
    h.env
        .store()
        .read(|r| spaces::settings(r, &created_bf.space_id))
        .expect("new backfill space has settings");

    // 3. Live message for a genuinely unknown space still creates it normally.
    let mut new_live = own_copy("unknown chat live", T + 15_000, Some("ev_live_new"));
    new_live.space_ext_id = "G_NEW_LIVE".into();
    new_live.space_name = Some("New Live Group".into());
    let created_live =
        h.ch.on_message(WS, &reinstalled, new_live)
            .await
            .expect("unknown live creates space");
    assert!(created_live.space_created);
    assert_eq!(created_live.history, None);

    // 4. Verify NotFound and Internal storage errors stay distinctly typed at the inbound boundary.
    seed::spaces::drop_space_settings_on_touch(h.env.store(), "G_NF").unwrap();
    let mut nf_msg = own_copy("missing space settings", T + 16_000, Some("ev_nf"));
    nf_msg.space_ext_id = "G_NF".into();
    let nf_err =
        h.ch.on_message(WS, &reinstalled, nf_msg)
            .await
            .expect_err("missing space_settings returns NotFound");
    assert!(matches!(nf_err, ApiError::NotFound(_)), "{nf_err:?}");
    seed::spaces::clear_drop_space_settings_on_touch(h.env.store()).unwrap();

    seed::messages::fail_inbound_message_writes(h.env.store()).unwrap();
    let mut store_err_msg = own_copy("storage fault", T + 17_000, Some("ev_store_err"));
    store_err_msg.space_ext_id = "G_STORE_ERR".into();
    let store_err =
        h.ch.on_message(WS, &reinstalled, store_err_msg)
            .await
            .expect_err("storage failure returns Internal");
    assert!(matches!(store_err, ApiError::Internal(_)), "{store_err:?}");
    seed::messages::clear_inbound_message_write_fault(h.env.store()).unwrap();
}
