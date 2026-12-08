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
use steve_channels::disclosure::{CHECK_HEAD, Disclosure};
use steve_channels::ext::{ChannelDecl, MessageIds};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::outbound::{OutLink, Outbox};
use steve_channels::respond::SUBJECT_MESSAGE;
use steve_channels::{Channels, HandleRef, Inbound, InboundMessage, Replies, SpaceKind, messages};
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
const PASS: &str = r#"{"verdict": "pass", "spans": []}"#;

struct H {
    env: TestEnv,
    _keys: TempDir,
    conns: Connections,
    fake: Arc<FakeChannel>,
    outbox: Arc<Outbox>,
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
    let disclosure = Disclosure::new();
    let link = OutLink::new();
    let reg_disclosure = disclosure.clone();
    let reg_link = link.clone();
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
        r.outbound_check(Box::new(reg_disclosure.clone()));
        r.decision(SUBJECT_MESSAGE, reg_link.handler());
    });
    disclosure.bind(env.store().clone(), env.gateway.clone());
    link.bind_clock(env.clock.clone());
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
    let outbox = Arc::new(Outbox::new(link));
    let replies = Arc::new(Replies::new().outbound(outbox.clone()));
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow))
        .adapter(fake.clone())
        .responder(replies)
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
                disabled_caps: vec![],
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
        fake,
        outbox,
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
    assert!(
        left_row.via.is_empty(),
        "spaces.connection_id is NULL after disconnect"
    );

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
                disabled_caps: vec![],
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
    assert_eq!(
        rejoined_row.via, reinstalled,
        "spaces.connection_id backfilled on rejoin"
    );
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

fn add_personal_connection(h: &H, adapter: &str, config: Value, created: i64) -> (String, String) {
    h.env
        .store()
        .write(|w| -> steve_modules::ApiResult<(String, String)> {
            let account = steve_store::accounts::by_any_handle(w, WS, "upx")?
                .expect("personal account retained");
            let con = uid("con");
            steve_store::Connections(w).insert(&steve_store::ConnRow {
                id: con.clone(),
                workspace_id: WS.into(),
                account_id: account.clone(),
                adapter: adapter.into(),
                auth: "none".into(),
                granted_scopes: vec![],
                caps: vec![
                    "msg.receive".into(),
                    "msg.send".into(),
                    "msg.send_as_user".into(),
                ],
                disabled_caps: vec![],
                credential_item: None,
                status: "ok".into(),
                health: Default::default(),
                config: config.clone(),
                last_sync: None,
                created_by: ME.into(),
                revision: 1,
                created,
                updated: created,
            })?;
            Ok((con, account))
        })
        .expect("personal connection")
}

#[tokio::test(flavor = "multi_thread")]
async fn rejoined_space_restores_connection_and_sends_outbound_successfully() {
    use steve_modules::outbound::{Content, DeliveryIntent, Identity};
    use steve_store::channel_spaces::rows;

    let h = setup(1000, json!({ "platform": FakeChannel::SYSTEM }));
    h.env.gateway.script(CHECK_HEAD, PASS);
    h.conns
        .disconnect(&caller(WS, ME), &h.mine)
        .await
        .expect("release personal account from SIDE connection");

    // 1. Disconnect -> reinstall -> rejoin old group -> outbound send succeeds.
    let (old_conn, account_id) = add_personal_connection(
        &h,
        FakeChannel::ID,
        json!({ "platform": FakeChannel::SYSTEM }),
        T,
    );
    let mut old_msg = FakeChannel::message("G1", "om_old", "ualice", "先记一下");
    old_msg.created = T;
    let first =
        h.ch.on_message(WS, &old_conn, old_msg)
            .await
            .expect("initial message");
    let space_id = first.space_id.clone();

    h.conns
        .disconnect(&caller(WS, ME), &old_conn)
        .await
        .expect("disconnect old connection");
    let left_row = h
        .env
        .store()
        .read(|r| rows::get(r, &space_id))
        .unwrap()
        .expect("left space kept");
    assert_eq!(left_row.status, "left");
    assert!(left_row.via.is_empty());
    assert!(
        h.env
            .store()
            .read(|r| rows::active_route(r, &space_id, Some(&account_id)))
            .unwrap()
            .is_none(),
        "disconnected space has no active outbound route"
    );

    let (reinstalled, _) = add_personal_connection(
        &h,
        FakeChannel::ID,
        json!({ "platform": FakeChannel::SYSTEM }),
        T + 10_000,
    );
    let mut rejoin_msg = FakeChannel::message("G1", "om_rejoin", "ualice", "重装后继续同步");
    rejoin_msg.created = T + 12_000;
    let rejoined =
        h.ch.on_message(WS, &reinstalled, rejoin_msg)
            .await
            .expect("rejoin message succeeds");
    assert_eq!(rejoined.space_id, space_id);

    let rejoined_row = h
        .env
        .store()
        .read(|r| rows::get(r, &space_id))
        .unwrap()
        .expect("rejoined space");
    assert_eq!(rejoined_row.status, "active");
    assert_eq!(rejoined_row.connection_id, reinstalled);
    assert_eq!(
        rejoined_row.via, reinstalled,
        "spaces.connection_id backfilled on rejoin"
    );
    let route = h
        .env
        .store()
        .read(|r| rows::active_route(r, &space_id, Some(&account_id)))
        .unwrap()
        .expect("active route restored");
    assert_eq!(route.connection, reinstalled);
    assert_eq!(route.adapter, FakeChannel::ID);
    assert_eq!(route.space_status, "active");
    assert_eq!(route.connection_status, "ok");

    let submitted = h
        .outbox
        .submit(
            &h.ch,
            &caller(WS, ME),
            DeliveryIntent {
                key: "rejoin-outbound-1".into(),
                identity: Identity::AsYou,
                content: Content {
                    markdown: "收到，已经跟进。".into(),
                    ..Default::default()
                },
                source_message_id: Some(rejoined.message_id.clone()),
                space_id: None,
                party_id: None,
                reason: "reply".into(),
                urgency: "normal".into(),
            },
        )
        .await
        .expect("submit outbound reply on rejoined space");
    let decision_id = submitted
        .decision_id
        .as_deref()
        .expect("as-you reply opens approval card");
    steve_modules::decisions::dispatch(
        &h.env.modules,
        &caller(WS, ME),
        decision_id,
        "yes",
        "收到，已经跟进。",
    )
    .expect("decision handler")
    .expect("approve");
    h.env.clock.advance(11_000);
    assert_eq!(h.outbox.send_due(&h.ch).await, 1);

    let out_msg_id = submitted.message_id.as_str();
    assert_eq!(
        inspect::messages::message_status(h.env.store(), out_msg_id).unwrap()[0],
        json!("sent")
    );
    assert_eq!(
        inspect::audit::audit_count_by_chan_message_send_orphaned_and_target(
            h.env.store(),
            out_msg_id
        )
        .unwrap()[0],
        json!(0)
    );
    {
        let sent = h.fake.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(
            matches!(&sent[0].0, steve_channels::SendTarget::Reply { ext_msg_id, .. } if ext_msg_id == "om_rejoin"),
            "{:?}",
            sent[0].0
        );
        assert!(sent[0].1.text.contains("收到，已经跟进。"));
    }

    // 2. Multi-identity space where the first-seen connection disconnects (spaces.connection_id
    // becomes NULL) while another active identity remains: outbound still resolves active_route.
    h.fake.space(
        "G_SHARED",
        "双身份群",
        SpaceKind::Group,
        false,
        &[("ualice", "王小丽")],
    );
    let mut bot_first = FakeChannel::message("G_SHARED", "om_sh1", "ualice", "机器人先入群");
    bot_first.created = T + 30_000;
    let shared_first =
        h.ch.on_message(WS, &h.bot, bot_first)
            .await
            .expect("bot creates shared space");
    let shared_space = shared_first.space_id.clone();

    let mut me_join = FakeChannel::message("G_SHARED", "om_sh2", "ualice", "个人号同群");
    me_join.created = T + 31_000;
    let shared_me =
        h.ch.on_message(WS, &reinstalled, me_join)
            .await
            .expect("personal joins shared space");
    assert_eq!(shared_me.space_id, shared_space);

    h.conns
        .disconnect(&caller(WS, ME), &h.bot)
        .await
        .expect("disconnect first-seen bot");
    let shared_row = h
        .env
        .store()
        .read(|r| rows::get(r, &shared_space))
        .unwrap()
        .expect("shared space stays active");
    assert_eq!(shared_row.status, "active");
    assert!(
        shared_row.via.is_empty(),
        "spaces.connection_id is NULL after first-seen connection deletion"
    );
    assert_eq!(shared_row.connection_id, reinstalled);

    let shared_out = h
        .outbox
        .submit(
            &h.ch,
            &caller(WS, ME),
            DeliveryIntent {
                key: "shared-null-via-outbound".into(),
                identity: Identity::AsYou,
                content: Content {
                    markdown: "双身份断连后仍可正常发送。".into(),
                    ..Default::default()
                },
                source_message_id: Some(shared_me.message_id.clone()),
                space_id: None,
                party_id: None,
                reason: "reply".into(),
                urgency: "normal".into(),
            },
        )
        .await
        .expect("submit outbound when spaces.connection_id is NULL");
    let shared_dec = shared_out
        .decision_id
        .as_deref()
        .expect("as-you approval decision");
    steve_modules::decisions::dispatch(
        &h.env.modules,
        &caller(WS, ME),
        shared_dec,
        "yes",
        "双身份断连后仍可正常发送。",
    )
    .expect("decision handler")
    .expect("approve");
    h.env.clock.advance(11_000);
    assert_eq!(h.outbox.send_due(&h.ch).await, 1);

    let shared_out_id = shared_out.message_id.as_str();
    assert_eq!(
        inspect::messages::message_status(h.env.store(), shared_out_id).unwrap()[0],
        json!("sent")
    );
    assert_eq!(
        inspect::audit::audit_count_by_chan_message_send_orphaned_and_target(
            h.env.store(),
            shared_out_id
        )
        .unwrap()[0],
        json!(0)
    );
    {
        let sent = h.fake.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(
            matches!(&sent[1].0, steve_channels::SendTarget::Reply { ext_msg_id, .. } if ext_msg_id == "om_sh2"),
            "{:?}",
            sent[1].0
        );
        assert!(sent[1].1.text.contains("双身份断连后仍可正常发送。"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rejoining_disconnected_spaces_restores_default_settings_by_kind_and_mode() {
    use steve_channels::spaces;
    use steve_store::channel_spaces::rows;

    let h = setup(1000, json!({ "platform": FakeChannel::SYSTEM }));

    // Seed three spaces on the initial personal connection:
    // 1. DM ("D_DM"): kind = dm, has_external = false
    let mut dm_init = own_copy("私聊历史消息", T, Some("ev_dm_1"));
    dm_init.space_ext_id = "D_DM".into();
    dm_init.space_kind = Some(SpaceKind::Dm);
    let dm_space =
        h.ch.on_message(WS, &h.mine, dm_init)
            .await
            .expect("create dm")
            .space_id;

    // 2. External group ("G_EXT"): kind = group, has_external = true (via external sender)
    let mut ext_sender = Sender::new(HandleRef::new("mail", "partner@vendor.example"))
        .alias(FakeChannel::handle("upartner"));
    ext_sender.external = true;
    let mut ext_init = InboundMessage::without_id("G_EXT", ext_sender, "外部客户群消息", T + 1_000)
        .source_id("ev_ext_1");
    ext_init.space_kind = Some(SpaceKind::Group);
    let ext_space =
        h.ch.on_message(WS, &h.mine, ext_init)
            .await
            .expect("create external group")
            .space_id;
    assert!(
        h.env
            .store()
            .read(|r| rows::get(r, &ext_space))
            .unwrap()
            .unwrap()
            .has_external
    );

    // 3. Internal group ("G_BOT"): kind = group, has_external = false (will be rejoined by bot)
    let mut bot_grp_init = own_copy("内部研发群消息", T + 2_000, Some("ev_bot_grp_1"));
    bot_grp_init.space_ext_id = "G_BOT".into();
    bot_grp_init.space_kind = Some(SpaceKind::Group);
    let bot_grp_space =
        h.ch.on_message(WS, &h.mine, bot_grp_init)
            .await
            .expect("create internal group")
            .space_id;

    // Disconnect old personal connection -> all space_settings deleted, spaces marked left, via NULL.
    h.conns
        .disconnect(&caller(WS, ME), &h.mine)
        .await
        .expect("disconnect personal");
    assert_eq!(
        inspect::spaces::count_space_settings_by_workspace(h.env.store(), WS).unwrap(),
        0
    );

    let (reinstalled, _) = add_personal_connection(
        &h,
        SIDE,
        json!({ "platform": FakeChannel::SYSTEM }),
        T + 10_000,
    );

    // Rejoin DM without space_kind on inbound message -> preserves kind=dm (disclosure=reasoning, muted=false).
    let mut dm_rejoin = own_copy("重装后私聊", T + 11_000, Some("ev_dm_2")).backfill();
    dm_rejoin.space_ext_id = "D_DM".into();
    assert_eq!(dm_rejoin.space_kind, None);
    let dm_after =
        h.ch.on_message(WS, &reinstalled, dm_rejoin)
            .await
            .expect("rejoin dm");
    assert_eq!(dm_after.space_id, dm_space);
    let dm_settings = h
        .env
        .store()
        .read(|r| spaces::settings(r, &dm_space))
        .expect("dm settings restored");
    assert_eq!(dm_settings.disclosure, "reasoning");
    assert_eq!(
        dm_settings.participation_mode,
        steve_types::ParticipationMode::Active
    );
    let dm_row = h
        .env
        .store()
        .read(|r| rows::get(r, &dm_space))
        .unwrap()
        .unwrap();
    assert_eq!(dm_row.status, "active");
    assert_eq!(dm_row.via, reinstalled);

    // Rejoin external group with an internal sender & no space_info refresh -> keeps has_external=true
    // and restores disclosure=reasoning (must not downgrade to conclusion).
    let mut ext_rejoin = own_copy("重装后外部群内部发言", T + 12_000, Some("ev_ext_2")).backfill();
    ext_rejoin.space_ext_id = "G_EXT".into();
    let ext_after =
        h.ch.on_message(WS, &reinstalled, ext_rejoin)
            .await
            .expect("rejoin external group");
    assert_eq!(ext_after.space_id, ext_space);
    let ext_settings = h
        .env
        .store()
        .read(|r| spaces::settings(r, &ext_space))
        .expect("external group settings restored");
    assert_eq!(ext_settings.disclosure, "reasoning");
    assert_eq!(
        ext_settings.participation_mode,
        steve_types::ParticipationMode::Active
    );
    let ext_row = h
        .env
        .store()
        .read(|r| rows::get(r, &ext_space))
        .unwrap()
        .unwrap();
    assert!(ext_row.has_external);
    assert_eq!(ext_row.via, reinstalled);

    // Rejoin internal group with Bot connection -> defaults to fail-closed muted=true, disclosure=conclusion.
    let mut bot_grp_rejoin =
        FakeChannel::message("G_BOT", "om_bot_rejoin", "ualice", "机器人重入群");
    bot_grp_rejoin.created = T + 13_000;
    bot_grp_rejoin = bot_grp_rejoin.backfill();
    let bot_grp_after =
        h.ch.on_message(WS, &h.bot, bot_grp_rejoin)
            .await
            .expect("bot rejoin internal group");
    assert_eq!(bot_grp_after.space_id, bot_grp_space);
    let bot_grp_settings = h
        .env
        .store()
        .read(|r| spaces::settings(r, &bot_grp_space))
        .expect("bot group settings restored");
    assert_eq!(
        bot_grp_settings.participation_mode,
        steve_types::ParticipationMode::Record
    );
    assert_eq!(bot_grp_settings.disclosure, "conclusion");
    let bot_grp_row = h
        .env
        .store()
        .read(|r| rows::get(r, &bot_grp_space))
        .unwrap()
        .unwrap();
    assert_eq!(bot_grp_row.status, "active");
    assert_eq!(bot_grp_row.via, h.bot);

    // Also verify a Bot rejoining a disconnected DM without space_kind does NOT mute the DM.
    h.conns
        .disconnect(&caller(WS, ME), &reinstalled)
        .await
        .expect("disconnect reinstalled personal");
    let mut bot_dm_rejoin = FakeChannel::message("D_DM", "om_bot_dm", "ualice", "机器人重入私聊");
    bot_dm_rejoin.created = T + 14_000;
    bot_dm_rejoin.space_kind = None;
    bot_dm_rejoin = bot_dm_rejoin.backfill();
    let bot_dm_after =
        h.ch.on_message(WS, &h.bot, bot_dm_rejoin)
            .await
            .expect("bot rejoin dm");
    assert_eq!(bot_dm_after.space_id, dm_space);
    let bot_dm_settings = h
        .env
        .store()
        .read(|r| spaces::settings(r, &dm_space))
        .expect("bot dm settings restored");
    assert_eq!(bot_dm_settings.disclosure, "reasoning");
    assert_eq!(
        bot_dm_settings.participation_mode,
        steve_types::ParticipationMode::Active,
        "rejoining a DM as a bot must not mute it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delayed_or_backfill_messages_after_space_left_keep_space_left() {
    use steve_channels::SpaceEvent;
    use steve_store::channel_spaces::{self, registration, rows};

    let h = setup(1000, json!({ "platform": FakeChannel::SYSTEM }));
    let first =
        h.ch.on_message(
            WS,
            &h.mine,
            own_copy("退群前消息", T, Some("ev_before_left")),
        )
        .await
        .expect("initial message");
    let space_id = first.space_id.clone();
    assert!(
        h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &space_id, &h.mine))
            .unwrap()
    );

    let left =
        h.ch.on_space_event(
            WS,
            &h.mine,
            SpaceEvent::Left {
                space_ext_id: "G1".into(),
                archived: false,
            },
        )
        .await
        .expect("space left event")
        .expect("space change");
    assert_eq!(left.space_id, space_id);
    assert_eq!(left.status, "left");
    let row_after_left = h
        .env
        .store()
        .read(|r| rows::get(r, &space_id))
        .unwrap()
        .expect("space row after left");
    assert_eq!(row_after_left.status, "left");
    assert!(
        !h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &space_id, &h.mine))
            .unwrap(),
        "SpaceEvent::Left must stamp space_identities.left_at"
    );

    // A delayed live message arriving after SpaceEvent::Left must keep both the space `left`
    // and this connection's `space_identities.left_at` intact, emitting 0 Config Space events.
    let space_config_events = |evs: Vec<steve_store::BusEvent>| -> usize {
        evs.into_iter()
            .filter(|e| {
                matches!(
                    e,
                    steve_store::BusEvent::Domain(steve_types::DomainEvent::Channels(
                        steve_types::ChannelsEvent::Space {
                            kind: steve_types::SpaceEventKind::Config,
                            ..
                        }
                    ))
                )
            })
            .count()
    };
    let _ = h.env.take_events();
    let delayed =
        h.ch.on_message(
            WS,
            &h.mine,
            own_copy(
                "退群前延迟到达的消息",
                T + 1_000,
                Some("ev_delayed_after_left"),
            ),
        )
        .await
        .expect("delayed message after left");
    assert_eq!(delayed.space_id, space_id);
    assert_eq!(
        space_config_events(h.env.take_events()),
        0,
        "delayed message on left space must emit 0 Config Space events"
    );
    let row_after_delayed = h
        .env
        .store()
        .read(|r| rows::get(r, &space_id))
        .unwrap()
        .expect("space row after delayed message");
    assert_eq!(
        row_after_delayed.status, "left",
        "delayed message after SpaceEvent::Left must keep space left"
    );
    assert!(
        !h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &space_id, &h.mine))
            .unwrap(),
        "delayed message must not clear space_identities.left_at"
    );

    // A backfill message arriving after SpaceEvent::Left must also keep the space & identity left.
    let _ = h.env.take_events();
    let backfilled =
        h.ch.on_message(
            WS,
            &h.mine,
            own_copy("退群后的回填消息", T + 500, Some("ev_backfill_after_left")).backfill(),
        )
        .await
        .expect("backfill message after left");
    assert_eq!(backfilled.space_id, space_id);
    assert_eq!(
        space_config_events(h.env.take_events()),
        0,
        "backfill message on left space must emit 0 Config Space events"
    );
    let row_after_backfill = h
        .env
        .store()
        .read(|r| rows::get(r, &space_id))
        .unwrap()
        .expect("space row after backfill message");
    assert_eq!(
        row_after_backfill.status, "left",
        "backfill message after SpaceEvent::Left must keep space left"
    );
    assert!(
        !h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &space_id, &h.mine))
            .unwrap(),
        "backfill message must not clear space_identities.left_at"
    );

    // Explicit SpaceEvent::Joined reactivates both the space and the connection's identity row.
    let rejoined =
        h.ch.on_space_event(
            WS,
            &h.mine,
            SpaceEvent::Joined {
                space_ext_id: "G1".into(),
                name: Some("运维群".into()),
                has_external: Some(false),
            },
        )
        .await
        .expect("space joined event")
        .expect("rejoin change");
    assert_eq!(rejoined.space_id, space_id);
    assert_eq!(rejoined.status, "active");
    let row_after_join = h
        .env
        .store()
        .read(|r| rows::get(r, &space_id))
        .unwrap()
        .expect("space row after rejoin");
    assert_eq!(row_after_join.status, "active");
    assert!(
        h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &space_id, &h.mine))
            .unwrap(),
        "explicit SpaceEvent::Joined must clear space_identities.left_at"
    );

    // Even when `space_identities.left_at` is NULL (e.g. direct `status = "left"` row), a delayed
    // message on an already-seen connection does not reactivate the space.
    h.env
        .store()
        .write(|w| registration::set_state(w, &space_id, registration::State::Left, T + 2_000))
        .unwrap();
    let legacy_delayed =
        h.ch.on_message(
            WS,
            &h.mine,
            own_copy("旧态退群延迟消息", T + 2_100, Some("ev_legacy_left")),
        )
        .await
        .expect("legacy left delayed message");
    assert_eq!(legacy_delayed.space_id, space_id);
    assert_eq!(
        h.env
            .store()
            .read(|r| rows::get(r, &space_id))
            .unwrap()
            .unwrap()
            .status,
        "left",
        "delayed message on already-seen identity must keep legacy left space left"
    );

    // Dual-connection case: `h.bot` remains active while `h.mine` leaves; a delayed message on
    // `h.mine` must NOT restore `h.mine` as an active identity, and explicit `Joined` restores it.
    let bot_msg = FakeChannel::message("G1", "om_bot_join_g1", "ualice", "机器人加入");
    let bot_seen =
        h.ch.on_message(WS, &h.bot, bot_msg)
            .await
            .expect("bot sees G1");
    assert_eq!(bot_seen.space_id, space_id);
    assert_eq!(
        h.env
            .store()
            .read(|r| rows::get(r, &space_id))
            .unwrap()
            .unwrap()
            .status,
        "active",
        "a newly-seeing connection must still reactivate a left space"
    );
    h.ch.on_space_event(
        WS,
        &h.mine,
        SpaceEvent::Left {
            space_ext_id: "G1".into(),
            archived: false,
        },
    )
    .await
    .expect("mine leaves shared G1");
    assert_eq!(
        h.env
            .store()
            .read(|r| rows::get(r, &space_id))
            .unwrap()
            .unwrap()
            .status,
        "active",
        "shared space remains active via h.bot"
    );
    h.ch.on_message(
        WS,
        &h.mine,
        own_copy("双连接退群后延迟消息", T + 3_000, Some("ev_dual_delayed")),
    )
    .await
    .expect("dual delayed message");
    assert!(
        !h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &space_id, &h.mine))
            .unwrap(),
        "delayed message on departed identity in shared space must keep left_at set"
    );
    assert!(
        h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &space_id, &h.bot))
            .unwrap()
    );
    h.ch.on_space_event(
        WS,
        &h.mine,
        SpaceEvent::Joined {
            space_ext_id: "G1".into(),
            name: Some("运维群".into()),
            has_external: Some(false),
        },
    )
    .await
    .expect("mine rejoins shared G1");
    assert!(
        h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &space_id, &h.mine))
            .unwrap(),
        "explicit Joined in shared space must restore active identity"
    );

    // If `h.mine` leaves and then the remaining owner (`h.bot`) disconnects leaving `via` empty,
    // a delayed message on departed `h.mine` must NOT hijack `spaces.connection_id` (`via`).
    h.ch.on_space_event(
        WS,
        &h.mine,
        SpaceEvent::Left {
            space_ext_id: "G1".into(),
            archived: false,
        },
    )
    .await
    .expect("mine leaves G1 before bot disconnect");
    seed::spaces::clear_space_connection_id(h.env.store(), &space_id).unwrap();
    h.env
        .store()
        .write(|w| registration::set_state(w, &space_id, registration::State::Left, T + 3_500))
        .unwrap();
    let _ = h.env.take_events();
    h.ch.on_message(
        WS,
        &h.mine,
        own_copy(
            "断开后延迟消息不应劫持 via",
            T + 3_600,
            Some("ev_no_hijack_via"),
        ),
    )
    .await
    .expect("delayed message after via cleared");
    let row_no_hijack = h
        .env
        .store()
        .read(|r| rows::get(r, &space_id))
        .unwrap()
        .unwrap();
    assert_eq!(row_no_hijack.status, "left");
    assert!(
        row_no_hijack.via.is_empty(),
        "departed identity must not hijack cleared spaces.connection_id, got {:?}",
        row_no_hijack.via
    );
    assert_eq!(
        space_config_events(h.env.take_events()),
        0,
        "delayed message on departed identity with cleared via must emit 0 Config events"
    );

    // P1 #3: rejoining a `left` group when `space_info` succeeds (`fresh_info == true`) with
    // `member_count = 0` must still reset stale cached membership counts to 0 (fail-closed).
    h.fake.space(
        "G_REJOIN_ZERO",
        "重入清零群",
        SpaceKind::Group,
        false,
        &[("ualice", "王小丽"), ("ubob", "张伟")],
    );
    h.fake.set_space_counts("G_REJOIN_ZERO", 5, Some(1), false);
    let rj_init =
        h.ch.on_message(
            WS,
            &h.bot,
            FakeChannel::message("G_REJOIN_ZERO", "om_rj_1", "ualice", "初始"),
        )
        .await
        .expect("init G_REJOIN_ZERO");
    let rj_id = rj_init.space_id;
    h.ch.on_space_event(
        WS,
        &h.bot,
        SpaceEvent::Left {
            space_ext_id: "G_REJOIN_ZERO".into(),
            archived: false,
        },
    )
    .await
    .expect("bot leaves G_REJOIN_ZERO");
    // Simulate stale positive count present before rejoin while provider returns member_count = 0.
    h.env
        .store()
        .write(|w| {
            registration::describe(
                w,
                &rj_id,
                "重入清零群",
                5,
                Some(1),
                false,
                Some(&h.bot),
                T + 4_000,
            )
        })
        .unwrap();
    h.fake.set_space_counts("G_REJOIN_ZERO", 0, None, false);
    h.ch.on_space_event(
        WS,
        &h.bot,
        SpaceEvent::Joined {
            space_ext_id: "G_REJOIN_ZERO".into(),
            name: Some("重入清零群".into()),
            has_external: Some(false),
        },
    )
    .await
    .expect("bot rejoins G_REJOIN_ZERO");
    let rj_after = h
        .env
        .store()
        .read(|r| rows::get(r, &rj_id))
        .unwrap()
        .unwrap();
    assert_eq!(rj_after.status, "active");
    assert_eq!(
        rj_after.member_count, 0,
        "rejoining a left group with fresh member_count=0 must clear stale member_count"
    );
    assert_eq!(rj_after.bot_count, None);
    assert_eq!(rj_after.membership_verified_conn, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn archived_unarchived_preserves_left_at_and_blocks_delayed_unarchive_on_left() {
    use steve_channel_api::{
        ChannelDriver, EventId, InboundEnvelope, InboundEvent, RemoteSpaceId, SpaceChangeKind,
        SpaceUpdatedEvent, TimestampMs,
    };
    use steve_channels::fake::v2::{CapabilityProfile, FakeChannelDriver};
    use steve_channels::{SpaceEvent, inbound_v2};
    use steve_store::channel_spaces::{self, members as member_repo, registration, rows};

    let h = setup(1000, json!({ "platform": FakeChannel::SYSTEM }));
    let (bot_b, bot_b_acc) = FakeChannel::seed_bot_connection(
        h.env.store(),
        &caller(WS, ME),
        "ubot_b",
        "测试机器人二号",
    )
    .expect("seed bot_b");

    let driver_a = Arc::new(FakeChannelDriver::new(CapabilityProfile::DegradedScope));
    let hello_a = driver_a.hello().await.unwrap();
    h.ch.drivers().register(h.bot.clone(), driver_a, hello_a);
    let bound_a = h.ch.drivers().get(&h.bot).expect("bound a");

    let driver_b = Arc::new(FakeChannelDriver::new(CapabilityProfile::DegradedScope));
    let hello_b = driver_b.hello().await.unwrap();
    h.ch.drivers().register(bot_b.clone(), driver_b, hello_b);
    let bound_b = h.ch.drivers().get(&bot_b).expect("bound b");

    let space_config_events = |evs: Vec<steve_store::BusEvent>| -> usize {
        evs.into_iter()
            .filter(|e| {
                matches!(
                    e,
                    steve_store::BusEvent::Domain(steve_types::DomainEvent::Channels(
                        steve_types::ChannelsEvent::Space {
                            kind: steve_types::SpaceEventKind::Config,
                            ..
                        }
                    ))
                )
            })
            .count()
    };

    let mut seq = 0i64;
    let send_unarchived = |bound: std::sync::Arc<steve_channels::drivers::BoundDriver>,
                           ext_id: &str,
                           seq: &mut i64| {
        *seq += 1;
        let ts = TimestampMs::new(h.ch.now() + *seq);
        let ev_id = format!("ev_unarch_{}", *seq);
        let ext_id = ext_id.to_owned();
        let ch = h.ch.clone();
        async move {
            inbound_v2::handle_envelope(
                &ch,
                WS,
                &bound,
                InboundEnvelope {
                    event_id: EventId::new(ev_id),
                    cursor: None,
                    occurred_at: ts,
                    time_precision_ms: 1,
                    received_at: ts,
                    payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                        space_id: RemoteSpaceId::from(ext_id),
                        change: SpaceChangeKind::Unarchived,
                        metadata: None,
                    }),
                },
            )
            .await
            .unwrap();
        }
    };

    // Case A: dual-bot `Left -> Archived -> Unarchived` must never resurrect departed `bot_b`
    // or inflate `own_active_bot_count`.
    h.fake.space(
        "G_ARCH",
        "归档群",
        SpaceKind::Group,
        false,
        &[("ualice", "王小丽")],
    );
    let init =
        h.ch.on_message(
            WS,
            &h.bot,
            FakeChannel::message("G_ARCH", "om_arch_1", "ualice", "hello"),
        )
        .await
        .expect("init G_ARCH");
    let arch_id = init.space_id;
    h.env
        .store()
        .write(|w| -> steve_store::Result<()> {
            registration::see(w, WS, &arch_id, &bot_b, Some(FakeChannel::SYSTEM), T)?;
            member_repo::add(w, WS, &arch_id, &bot_b_acc, "bot", T)?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        h.env
            .store()
            .read(|r| member_repo::own_active_bot_count(r, WS, &arch_id))
            .unwrap(),
        2
    );

    // `bot_b` leaves first.
    h.ch.on_space_event(
        WS,
        &bot_b,
        SpaceEvent::Left {
            space_ext_id: "G_ARCH".into(),
            archived: false,
        },
    )
    .await
    .expect("bot_b leaves");
    assert_eq!(
        h.env
            .store()
            .read(|r| member_repo::own_active_bot_count(r, WS, &arch_id))
            .unwrap(),
        1
    );

    // `h.bot` observes chat archival: status becomes `archived`, `h.bot` stays active identity,
    // `bot_b` stays left.
    h.ch.on_space_event(
        WS,
        &h.bot,
        SpaceEvent::Left {
            space_ext_id: "G_ARCH".into(),
            archived: true,
        },
    )
    .await
    .expect("archive G_ARCH");
    assert_eq!(
        h.env
            .store()
            .read(|r| rows::get(r, &arch_id))
            .unwrap()
            .unwrap()
            .status,
        "archived"
    );
    assert!(
        h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &arch_id, &h.bot))
            .unwrap()
    );
    assert!(
        !h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &arch_id, &bot_b))
            .unwrap()
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| member_repo::own_active_bot_count(r, WS, &arch_id))
            .unwrap(),
        1
    );

    // Departed `bot_b` receiving `Unarchived` must NOT unarchive the space or clear its `left_at`.
    let _ = h.env.take_events();
    send_unarchived(bound_b.clone(), "G_ARCH", &mut seq).await;
    assert_eq!(
        h.env
            .store()
            .read(|r| rows::get(r, &arch_id))
            .unwrap()
            .unwrap()
            .status,
        "archived"
    );
    assert!(
        !h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &arch_id, &bot_b))
            .unwrap()
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| member_repo::own_active_bot_count(r, WS, &arch_id))
            .unwrap(),
        1
    );
    assert_eq!(space_config_events(h.env.take_events()), 0);

    // Active `h.bot` receiving `Unarchived` restores `active` while `bot_b` stays departed.
    send_unarchived(bound_a.clone(), "G_ARCH", &mut seq).await;
    assert_eq!(
        h.env
            .store()
            .read(|r| rows::get(r, &arch_id))
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    assert_eq!(space_config_events(h.env.take_events()), 1);
    assert!(
        h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &arch_id, &h.bot))
            .unwrap()
    );
    assert!(
        !h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &arch_id, &bot_b))
            .unwrap()
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| member_repo::own_active_bot_count(r, WS, &arch_id))
            .unwrap(),
        1
    );

    // Case B: dual-active `Archived -> Unarchived x2`: both stay active and the 2nd emits 0 events.
    h.ch.on_space_event(
        WS,
        &bot_b,
        SpaceEvent::Joined {
            space_ext_id: "G_ARCH".into(),
            name: Some("归档群".into()),
            has_external: Some(false),
        },
    )
    .await
    .expect("bot_b rejoins");
    assert_eq!(
        h.env
            .store()
            .read(|r| member_repo::own_active_bot_count(r, WS, &arch_id))
            .unwrap(),
        2
    );
    h.ch.on_space_event(
        WS,
        &h.bot,
        SpaceEvent::Left {
            space_ext_id: "G_ARCH".into(),
            archived: true,
        },
    )
    .await
    .expect("archive dual-active");
    let _ = h.env.take_events();
    send_unarchived(bound_a.clone(), "G_ARCH", &mut seq).await;
    assert_eq!(
        h.env
            .store()
            .read(|r| rows::get(r, &arch_id))
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    assert_eq!(space_config_events(h.env.take_events()), 1);
    send_unarchived(bound_b.clone(), "G_ARCH", &mut seq).await;
    assert_eq!(
        space_config_events(h.env.take_events()),
        0,
        "second Unarchived across sibling active connection must emit 0 Config events"
    );
    assert!(
        h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &arch_id, &h.bot))
            .unwrap()
    );
    assert!(
        h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &arch_id, &bot_b))
            .unwrap()
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| member_repo::own_active_bot_count(r, WS, &arch_id))
            .unwrap(),
        2
    );

    // Case C: delayed `Unarchived` hitting a `status == "left"` space (both with `left_at` set
    // and with legacy `left_at IS NULL`) must keep `status == "left"` and emit 0 Config events.
    h.fake.space(
        "G_LEFT_UA",
        "退群解档",
        SpaceKind::Group,
        false,
        &[("ualice", "王小丽")],
    );
    let left_id =
        h.ch.on_message(
            WS,
            &h.bot,
            FakeChannel::message("G_LEFT_UA", "om_lua_1", "ualice", "hi"),
        )
        .await
        .expect("init G_LEFT_UA")
        .space_id;
    h.ch.on_space_event(
        WS,
        &h.bot,
        SpaceEvent::Left {
            space_ext_id: "G_LEFT_UA".into(),
            archived: false,
        },
    )
    .await
    .expect("bot leaves G_LEFT_UA");
    let _ = h.env.take_events();
    send_unarchived(bound_a.clone(), "G_LEFT_UA", &mut seq).await;
    assert_eq!(
        h.env
            .store()
            .read(|r| rows::get(r, &left_id))
            .unwrap()
            .unwrap()
            .status,
        "left"
    );
    assert!(
        !h.env
            .store()
            .read(|r| channel_spaces::is_active_connection(r, &left_id, &h.bot))
            .unwrap()
    );
    assert_eq!(space_config_events(h.env.take_events()), 0);

    // Legacy `status == "left"` with `left_at IS NULL`.
    h.env
        .store()
        .write(|w| -> steve_store::Result<()> {
            registration::rejoin_identity(w, &left_id, &h.bot)?;
            registration::set_state(w, &left_id, registration::State::Left, T + 5_000)?;
            Ok(())
        })
        .unwrap();
    let _ = h.env.take_events();
    send_unarchived(bound_a, "G_LEFT_UA", &mut seq).await;
    assert_eq!(
        h.env
            .store()
            .read(|r| rows::get(r, &left_id))
            .unwrap()
            .unwrap()
            .status,
        "left",
        "delayed Unarchived must never reactivate a left space even when left_at is NULL"
    );
    assert_eq!(space_config_events(h.env.take_events()), 0);

    // Non-blocking note: `registration::see` on a departed identity whose connection was deleted
    // (`personal_user` == None) must preserve existing `owner_user` instead of overwriting NULL.
    let disc_space =
        h.ch.on_message(
            WS,
            &h.mine,
            own_copy("保留历史 owner_user", T + 6_000, Some("ev_keep_owner")),
        )
        .await
        .expect("init personal space")
        .space_id;
    let old_mine = h.mine.clone();
    h.conns
        .disconnect(&caller(WS, ME), &old_mine)
        .await
        .expect("disconnect personal");
    let sighting = h
        .env
        .store()
        .write(|w| {
            registration::see(
                w,
                WS,
                &disc_space,
                &old_mine,
                Some(FakeChannel::SYSTEM),
                T + 7_000,
            )
        })
        .unwrap();
    assert_eq!(sighting, registration::Sighting::Left);
    let ids = inspect::spaces::space_identity_connection_id_ordinal_owner_user_by_space(
        h.env.store(),
        &disc_space,
    )
    .unwrap();
    let owner_after = ids
        .into_iter()
        .find(|r| r[0].as_str() == Some(old_mine.as_str()))
        .expect("old_mine identity row")[2]
        .as_str()
        .map(str::to_owned);
    assert_eq!(
        owner_after.as_deref(),
        Some(ME),
        "registration::see on departed deleted connection must preserve historical owner_user"
    );
}
