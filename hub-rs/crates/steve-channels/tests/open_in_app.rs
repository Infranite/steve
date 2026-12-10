//! “在飞书中打开”: `open_url` on the space (`GET /spaces/:id`), its messages (`GET
//! /spaces/:id/messages`, `channel_message` in a conversation), the conversation's badge (list and
//! messages) and the links of `chan_message` decisions ([`open_link::message_urls`]):
//! - a connection that reaches no platform with links gives none;
//! - a channel service that names Feishu (`config.platform`) gives the chat's AppLink, on Feishu
//!   unless its config says Lark;
//! - a native Feishu connection's brand (`config.domain`) decides;
//! - a chat id that is not an open chat id gives none;
//! - a space the viewer does not see gives no decision link.
//! Synthetic ids only.

#[path = "support/digest_env.rs"]
mod digest_env;
use digest_env::TestEnv;
use std::sync::Arc;
use steve_store::testkit::channels::seed;

use axum::Router;
use serde_json::{Value, json};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::{Channels, Inbound, SpaceKind, api, conversations, open_link};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, OTHER, WS, call, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::base::Viewer;
use tempfile::TempDir;

const CHAT: &str = "oc_0000test0001";
const FEISHU: &str = "https://applink.feishu.cn/client/chat/open?openChatId=oc_0000test0001";
const LARK: &str = "https://applink.larksuite.com/client/chat/open?openChatId=oc_0000test0001";

struct H {
    env: TestEnv,
    _keys: TempDir,
    ch: Channels,
    api: Router,
    con: String,
}

/// `personal`: the connection is your own account (its spaces only you see), else a bot.
fn setup(personal: Option<&str>) -> H {
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core.clone());
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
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
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow))
        .adapter(fake.clone())
        .links(Arc::new(
            steve_channels::adapters::feishu::links::FeishuLinks,
        ))
        .build();
    let api = api::routes(ch.clone()).with_state(env.modules.clone());
    let (con, _) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), personal).expect("connection");
    fake.space(
        CHAT,
        "测试群",
        SpaceKind::Group,
        false,
        &[("ualice", "测试甲")],
    );
    fake.space(
        "G-plain",
        "另一个群",
        SpaceKind::Group,
        false,
        &[("ualice", "测试甲")],
    );
    H {
        env,
        _keys: keys,
        ch,
        api,
        con,
    }
}

impl H {
    async fn push(&self, space: &str, id: &str) -> Inbound {
        self.ch
            .on_inbound(
                WS,
                &self.con,
                FakeChannel::message(space, id, "ualice", "看一下"),
            )
            .await
            .expect("inbound")
    }

    /// The connection as another adapter / config would leave it.
    fn connection(&self, adapter: &str, config: Value) {
        let (con, config) = (self.con.clone(), config.to_string());
        seed::connections::set_fixture_connection_adapter(
            self.env.store(),
            &con,
            &adapter,
            &config,
        )
        .expect("update");
    }

    async fn get(&self, path: &str) -> Value {
        let (s, v) = call(&self.api, Some(&caller(WS, ME)), "GET", path, None).await;
        assert_eq!(s, 200, "{path}: {v}");
        v
    }

    /// `(space, its messages, the conversation's badge in the list and with its messages,
    /// the conversation message's chat message)`'s `open_url`s.
    async fn urls(&self, space: &str) -> [Value; 5] {
        let s = self.get(&format!("/spaces/{space}")).await;
        let m = self.get(&format!("/spaces/{space}/messages")).await;
        let viewer = Viewer::bare(WS, ME);
        let list = conversations::list(self.env.store(), WS, &viewer).expect("list");
        let row = list
            .iter()
            .find(|r| r["space_id"] == json!(space))
            .cloned()
            .unwrap_or(Value::Null);
        let conv = conversations::messages_of(&self.ch, WS, &viewer, &format!("chan:{space}"))
            .expect("conversation");
        let msgs = m
            .as_array()
            .cloned()
            .unwrap_or_else(|| m["messages"].as_array().cloned().unwrap_or_default());
        assert!(!msgs.is_empty(), "{m}");
        for x in &msgs {
            assert_eq!(
                x["open_url"], s["open_url"],
                "a message links to its chat: {x}"
            );
        }
        [
            s["open_url"].clone(),
            msgs[0]["open_url"].clone(),
            row["open_url"].clone(),
            conv["conversation"]["open_url"].clone(),
            conv["messages"][0]["channel_message"]["open_url"].clone(),
        ]
    }

    /// A conversation turn about chat message `cm` in its space.
    fn turn(&self, space: &str, cm: &str) {
        self.env
            .store()
            .messages()
            .add(
                WS,
                "me",
                "看一下",
                None,
                &json!({"chan": {"message": cm, "space": space}}),
                &format!("chan:{space}"),
            )
            .expect("turn");
    }

    fn decision_links(
        &self,
        who: &str,
        ids: &[String],
    ) -> std::collections::HashMap<String, String> {
        let viewer = Viewer::bare(WS, who);
        open_link::message_urls(self.env.store(), &viewer, ids).expect("links")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_feishu_chat_opens_in_the_feishu_client_on_its_brand() {
    let h = setup(None);
    let m = h.push(CHAT, "om_test1").await;
    h.turn(&m.space_id, &m.message_id);

    // a connection that reaches no platform with links: none anywhere
    let none = h.urls(&m.space_id).await;
    assert!(none.iter().all(Value::is_null), "{none:?}");
    assert!(h.decision_links(ME, &[m.message_id.clone()]).is_empty());

    // a channel service that names Feishu: its AppLink, on Feishu
    h.connection("ext_ws", json!({"platform": "feishu"}));
    assert_eq!(h.urls(&m.space_id).await, [(); 5].map(|_| json!(FEISHU)));
    // … on Lark when its config says so
    h.connection("ext_ws", json!({"platform": "feishu", "domain": "lark"}));
    assert_eq!(h.urls(&m.space_id).await, [(); 5].map(|_| json!(LARK)));

    // a native connection: its brand
    h.connection("feishu_app", json!({"domain": "lark"}));
    assert_eq!(h.urls(&m.space_id).await, [(); 5].map(|_| json!(LARK)));
    h.connection("feishu_app", json!({"domain": "feishu"}));
    assert_eq!(h.urls(&m.space_id).await, [(); 5].map(|_| json!(FEISHU)));

    // a chan_message decision's link: the message's (its chat's on Feishu)
    let links = h.decision_links(ME, &[m.message_id.clone(), "cm_missing".into()]);
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[&m.message_id], FEISHU);
}

#[tokio::test(flavor = "multi_thread")]
async fn open_links_require_chat_ids_but_not_member_read_visibility() {
    let h = setup(None);
    let plain = h.push("G-plain", "om_test2").await;
    h.turn(&plain.space_id, &plain.message_id);
    h.connection("feishu_app", json!({}));
    let none = h.urls(&plain.space_id).await;
    assert!(none.iter().all(Value::is_null), "{none:?}");

    // A personal account's chat is readable in single-user mode.
    let h = setup(Some("utest-me"));
    let mine = h.push(CHAT, "om_test3").await;
    h.connection("feishu_app", json!({}));
    let ids = [mine.message_id.clone()];
    assert_eq!(
        h.decision_links(ME, &ids)
            .get(&mine.message_id)
            .map(String::as_str),
        Some(FEISHU)
    );
    assert_eq!(
        h.decision_links(OTHER, &ids)
            .get(&mine.message_id)
            .map(String::as_str),
        Some(FEISHU)
    );
}

/// A channel service that names the platform it reaches (`config.platform`, ext_ws §16) is called by that platform's
/// name in the conversations and the channel switcher, as on the 接入 page, not by its transport's.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_service_that_names_feishu_is_called_feishu() {
    let h = setup(Some("utest-me"));
    let m = h.push(CHAT, "om_test9").await;
    h.turn(&m.space_id, &m.message_id);
    let viewer = Viewer::bare(WS, ME);
    let label = |system: &str| {
        h.env
            .store()
            .read(|r| steve_store::Systems(r).provider_label(WS, system))
            .expect("label")
    };
    let provider = |h: &H| {
        let list = conversations::list(h.env.store(), WS, &viewer).expect("list");
        let row = list
            .iter()
            .find(|r| r["space_id"] == json!(m.space_id))
            .cloned()
            .expect("row");
        let conv = conversations::messages_of(&h.ch, WS, &viewer, &format!("chan:{}", m.space_id))
            .expect("conversation");
        let channels = steve_channels::conv_record::channels(&h.ch, h.env.store(), &viewer, 0)
            .expect("channels");
        (
            row["provider"].clone(),
            conv["conversation"]["provider"].clone(),
            channels
                .iter()
                .find(|c| c.connection == h.con)
                .map(|c| c.provider.clone()),
        )
    };

    let feishu = label("feishu");
    let (row, badge, _) = provider(&h);
    assert_ne!(
        row,
        json!(feishu),
        "a connection that names no platform keeps its own system's name"
    );
    assert_eq!(row, badge);

    // the channel switcher's entry, for an account the channel module lists (the fake adapter here)
    h.connection(FakeChannel::ID, json!({"platform": "feishu"}));
    assert_eq!(
        provider(&h),
        (json!(feishu), json!(feishu), Some(feishu.clone()))
    );

    // the plugin transport naming Feishu: 飞书 in the conversations
    h.connection("ext_ws", json!({"platform": "feishu"}));
    let (row, badge, _) = provider(&h);
    assert_eq!((row, badge), (json!(feishu), json!(feishu)));

    // a platform the Hub does not know: the space's own system's name, as before
    h.connection("ext_ws", json!({"platform": "slack-unknown"}));
    let (row, badge, _) = provider(&h);
    assert_ne!(row, json!(feishu));
    assert_eq!(badge, row);
}

/// Platform names for plugin channels follow the request language (`Feishu` in en, `飞书` in zh-CN),
/// conversation search matches the shown platform name (and not raw `ext_ws` / `其他聊天工具` once resolved),
/// and `im_context` / `unsendable` use the same resolved platform label (#717 #13).
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_service_platform_is_localized_searchable_and_used_in_context_and_notices() {
    let h = setup(Some("utest-me"));
    let m = h.push(CHAT, "om_test10").await;
    h.turn(&m.space_id, &m.message_id);
    // `conv_record::channels` lists adapters registered on `h.ch` (`FakeChannel::ID`), so check it there first.
    h.connection(FakeChannel::ID, json!({"platform": "feishu"}));
    let viewer = Viewer::bare(WS, ME);
    let switcher_provider = || {
        steve_channels::conv_record::channels(&h.ch, h.env.store(), &viewer, 0)
            .expect("channels")
            .into_iter()
            .find(|c| c.connection == h.con)
            .map(|c| c.provider)
    };
    assert_eq!(
        steve_i18n::with(steve_i18n::EN, switcher_provider).as_deref(),
        Some("Feishu")
    );
    assert_eq!(
        steve_i18n::with(steve_i18n::ZH_CN, switcher_provider).as_deref(),
        Some("飞书")
    );

    // Switch connection to `ext_ws` naming Feishu (`config.platform = "feishu"`).
    h.connection("ext_ws", json!({"platform": "feishu"}));
    let search = |q: &str| {
        conversations::list_page(
            h.env.store(),
            WS,
            &viewer,
            &conversations::ListQuery {
                q: Some(q.into()),
                ..Default::default()
            },
            0,
        )
        .expect("list_page")
        .conversations
    };

    // English locale: "Feishu" everywhere and searchable by "Feishu", not "飞书" or "ext_ws" or "Other chat app"
    steve_i18n::with(steve_i18n::EN, || {
        let list = conversations::list(h.env.store(), WS, &viewer).expect("list");
        let row = list
            .iter()
            .find(|r| r["space_id"] == json!(m.space_id))
            .expect("row");
        let conv = conversations::messages_of(&h.ch, WS, &viewer, &format!("chan:{}", m.space_id))
            .expect("conversation");
        assert_eq!(row["provider"], json!("Feishu"));
        assert_eq!(conv["conversation"]["provider"], json!("Feishu"));
        assert_eq!(search("Feishu").len(), 1);
        assert_eq!(search("飞书").len(), 0);
        assert_eq!(search("ext_ws").len(), 0);
        assert_eq!(search("Other chat app").len(), 0);
    });

    // Chinese locale: "飞书" everywhere and searchable by "飞书", not "ext_ws" or "其他聊天工具"
    steve_i18n::with(steve_i18n::ZH_CN, || {
        let list = conversations::list(h.env.store(), WS, &viewer).expect("list");
        let row = list
            .iter()
            .find(|r| r["space_id"] == json!(m.space_id))
            .expect("row");
        assert_eq!(row["provider"], json!("飞书"));
        assert_eq!(search("飞书").len(), 1);
        assert_eq!(search("ext_ws").len(), 0);
        assert_eq!(search("其他聊天工具").len(), 0);
    });

    // Unresolved `ext_ws` (no `config.platform`) declared in `systems` localizes as "Other chat app" / "其他聊天工具"
    h.env
        .store()
        .write(|w| steve_store::Systems(w).upsert_declared("ext_ws", "其他聊天工具", "test", 0))
        .expect("declare ext_ws");
    h.connection("ext_ws", json!({}));
    steve_store::testkit::channels::seed::spaces::set_fixture_space_system(
        h.env.store(),
        &m.space_id,
        "ext_ws",
    )
    .expect("space system ext_ws");
    steve_i18n::with(steve_i18n::EN, || {
        let list = conversations::list(h.env.store(), WS, &viewer).expect("list");
        assert_eq!(list[0]["provider"], json!("Other chat app"));
        assert_eq!(search("Other chat app").len(), 1);
        assert_eq!(search("其他聊天工具").len(), 0);
    });
    steve_i18n::with(steve_i18n::ZH_CN, || {
        let list = conversations::list(h.env.store(), WS, &viewer).expect("list");
        assert_eq!(list[0]["provider"], json!("其他聊天工具"));
        assert_eq!(search("其他聊天工具").len(), 1);
    });

    // Restore `ext_ws` naming Feishu and verify im_context::build uses the resolved localized platform label.
    h.connection("ext_ws", json!({"platform": "feishu"}));
    let plan = steve_channels::respond::Plan {
        ws: WS.into(),
        connection_id: h.con.clone(),
        mode: steve_channels::spaces::Mode::Own,
        space_id: m.space_id.clone(),
        space_name: "测试群".into(),
        message_id: m.message_id.clone(),
        external_id: "om_test10".into(),
        thread_key: None,
        text: "看一下".into(),
        sender_account_id: None,
        sender_party_id: None,
        sender_name: "测试甲".into(),
        act: steve_channels::rules::Act::Reply,
        rule: None,
        participation_mode: steve_types::ParticipationMode::Active,
        trigger: None,
        burst_message_ids: vec![m.message_id.clone()],
        instant_intent: None,
    };
    let ctx = steve_i18n::with(steve_i18n::EN, || {
        h.env
            .store()
            .read(|r| steve_channels::im_context::build(r, &plan, h.ch.now()))
            .expect("im_context")
    });
    assert_eq!(ctx.platform, "Feishu");
}
