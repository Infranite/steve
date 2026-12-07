//! Pairing and claiming in the connection framework: a provider declares which connections its
//! connections pair with ([`ConnectionProvider::pairing`]), checked on every way in and again in the
//! commit, re-paired with `PATCH /connections/:id {app_connection}`; a provider that proves who
//! signed in ([`ConnectionProvider::claims_self`]) merges the unconfirmed contact holding that
//! identity (primary handle, extra handles, aliases) into “我” before the account is attached.

mod conn_support;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use steve_store::testkit::modules::connections_pairing as fixture;

use async_trait::async_trait;
use conn_support::*;
use serde_json::{Value, json};
use steve_modules::accounts::connections::{
    AccountInfo, AuthKind, ConnCx, ConnectionProvider, FieldDef, Owner, Pairing, ProviderError,
    StartCx,
};
use steve_modules::accounts::{Hints, identify};
use steve_modules::testkit::{ME, OTHER, WS, caller};
use zeroize::Zeroizing;

/// A credential side: `test_bot` (an app bot, no pair) or `test_self` (you, paired with a bot).
struct Side {
    id: &'static str,
    system: &'static str,
    pairing: Option<Pairing>,
    claims: bool,
    account: Mutex<AccountInfo>,
    /// The pair `verify` saw ([`ConnCx::paired`]).
    seen_pair: Mutex<Option<String>>,
    /// [`ConnectionProvider::config_version`].
    version: AtomicU32,
}

const FIELDS: [FieldDef; 1] = [FieldDef::secret("token", "Token")];

impl Side {
    fn bot(handle: &str) -> Self {
        Self {
            id: "test_bot",
            system: "feishu_app",
            pairing: None,
            claims: true,
            account: Mutex::new(
                AccountInfo::new(handle, "测试机器人")
                    .kind("app_bot")
                    .owner(Owner::Bot),
            ),
            seen_pair: Mutex::new(None),
            version: AtomicU32::new(1),
        }
    }

    fn me(id: &'static str, required: bool, claims: bool, handle: &str) -> Self {
        Self {
            id,
            system: "feishu",
            pairing: Some(Pairing {
                with: vec!["test_bot".into()],
                required,
            }),
            claims,
            account: Mutex::new(AccountInfo::new(handle, "李雷")),
            seen_pair: Mutex::new(None),
            version: AtomicU32::new(1),
        }
    }

    fn set(&self, a: AccountInfo) {
        *self.account.lock().expect("lock") = a;
    }
}

#[async_trait]
impl ConnectionProvider for Side {
    fn id(&self) -> &str {
        self.id
    }
    fn system(&self) -> &str {
        self.system
    }
    fn name(&self) -> &str {
        self.id
    }
    fn caps(&self) -> &[&'static str] {
        &["msg.receive"]
    }
    fn auth(&self) -> AuthKind {
        AuthKind::Credential
    }
    fn fields(&self) -> &[FieldDef] {
        &FIELDS
    }
    fn pairing(&self) -> Option<Pairing> {
        self.pairing.clone()
    }
    fn claims_self(&self) -> bool {
        self.claims
    }
    /// `config.endpoint`, when there is one: https, on a host the Hub allows, nothing secret in it.
    fn check_config(&self, cx: &StartCx<'_>, config: &Value) -> Result<(), ProviderError> {
        let Some(e) = config.get("endpoint").and_then(Value::as_str) else {
            return Ok(());
        };
        let allowed = cx.var("STEVE_TEST_ENDPOINT_HOSTS").unwrap_or_default();
        let host = e
            .strip_prefix("https://")
            .and_then(|r| r.split('/').next())
            .filter(|h| !h.contains('@'));
        match host {
            Some(h) if !e.contains('?') && allowed.split(',').any(|a| a == h) => Ok(()),
            _ => Err(ProviderError::Config("endpoint".into())),
        }
    }
    fn config_version(&self) -> u32 {
        self.version.load(Ordering::SeqCst)
    }
    async fn verify(&self, cx: &ConnCx) -> Result<AccountInfo, ProviderError> {
        *self.seen_pair.lock().expect("lock") = cx.paired().map(|p| p.id.clone());
        Ok(self.account.lock().expect("lock").clone())
    }
}

fn pair_of(h: &H, conn: &str) -> Value {
    fixture::paired_app(h.env.store(), conn).unwrap()
}

async fn create(h: &H, adapter: &str, config: Value) -> (u16, Value) {
    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "POST",
        "/connections",
        Some(json!({"adapter": adapter, "fields": {"token": "t-1"}, "config": config})),
        None,
    )
    .await;
    (s, v)
}

async fn patch(h: &H, id: &str, body: Value) -> (u16, Value) {
    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "PATCH",
        &format!("/connections/{id}"),
        Some(body),
        None,
    )
    .await;
    (s, v)
}

fn sides(me: Side) -> (H, Arc<Side>, Arc<Side>) {
    let bot = Arc::new(Side::bot("cli_one"));
    let me = Arc::new(me);
    let h = setup(vec![bot.clone(), me.clone()]);
    (h, bot, me)
}

fn me_party(h: &H) -> String {
    fixture::owner_contact(h.env.store(), ME)
        .unwrap()
        .as_str()
        .expect("me")
        .to_string()
}

/// A contact a channel made for `handle` of `system`, before anyone connected it.
fn seen_by_a_channel(h: &H, system: &str, handle: &str) -> String {
    h.env
        .store()
        .write(|tx| identify(tx, WS, ME, system, handle, &Hints::default()))
        .expect("identify")
        .party_id
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_is_checked_and_completed_on_the_way_in() {
    let (h, bot, me) = sides(Side::me("test_self", true, false, "on_me"));

    // a required pair with no bot yet: refused before anything is stored
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (400, Some("要先接入「test_bot」，再接入这个连接"))
    );
    assert_eq!(fixture::connection_count(h.env.store()).unwrap(), json!(0));

    // a provider that does not pair takes no pair
    let (s, v) = create(&h, "test_bot", json!({"app_connection": "con_x"})).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (400, Some("这种连接不和别的连接配对"))
    );
    let (s, v) = create(&h, "test_bot", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let bot1 = v["id"].as_str().expect("id").to_string();

    // the only bot is picked; verify sees it
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let mine = v["id"].as_str().expect("id").to_string();
    assert_eq!(pair_of(&h, &mine), json!(bot1));
    assert_eq!(
        me.seen_pair.lock().expect("lock").as_deref(),
        Some(bot1.as_str())
    );
    let cx = h.conns.cx(WS, &mine).expect("cx");
    let p = cx.paired().expect("paired");
    assert_eq!(
        (p.id.as_str(), p.adapter.as_str(), p.ok),
        (bot1.as_str(), "test_bot", true)
    );

    // two bots: a required pair must be named
    bot.set(
        AccountInfo::new("cli_two", "第二个机器人")
            .kind("app_bot")
            .owner(Owner::Bot),
    );
    let (s, v) = create(&h, "test_bot", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let bot2 = v["id"].as_str().expect("id").to_string();
    me.set(AccountInfo::new("on_me2", "李雷"));
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (400, Some("可以配对的连接不止一个，请选一个"))
    );
    // not a connection of an adapter it pairs with; not one that is there
    let (s, v) = create(&h, "test_self", json!({"app_connection": mine})).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (400, Some("「test_self」不能和这个连接配对"))
    );
    let (s, _) = create(&h, "test_self", json!({"app_connection": "con_nope"})).await;
    assert_eq!(s, 404);
    let (s, _) = create(&h, "test_self", json!({"app_connection": 7})).await;
    assert_eq!(s, 400);
    // a revoked bot is no pair
    fixture::revoke_connection(h.env.store(), &bot2).expect("revoke");
    let (s, v) = create(&h, "test_self", json!({"app_connection": bot2})).await;
    assert_eq!(
        (s, v["error"].as_str()),
        (409, Some("要配对的连接已经断开了"))
    );
    // …and no candidate either: the other bot is picked
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(pair_of(&h, v["id"].as_str().expect("id")), json!(bot1));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_pair_is_checked_again_in_the_commit() {
    let (h, _bot, _me) = sides(Side::me("test_self", true, false, "on_me"));
    let (_, v) = create(&h, "test_bot", json!({})).await;
    let bot = v["id"].as_str().expect("id").to_string();
    // the bot went between the start of a flow and its end: the connect refuses, nothing is kept
    fixture::revoke_connection(h.env.store(), &bot).expect("revoke");
    let e = h
        .conns
        .connect(
            &caller(WS, ME),
            "test_self",
            vec![("token".into(), Zeroizing::new("t-1".into()))],
            json!({"app_connection": bot}),
            Vec::new(),
            None,
            None,
        )
        .await
        .expect_err("revoked pair");
    assert!(e.to_string().contains("要配对的连接已经断开了"), "{e}");
    assert_eq!(
        fixture::adapter_connections(h.env.store(), "test_self").unwrap(),
        json!(0)
    );

    // a new credential for a connection whose pair went is refused the same way
    fixture::enable_connection(h.env.store(), &bot).expect("back");
    let (_, v) = create(&h, "test_self", json!({})).await;
    let mine = v["id"].as_str().expect("id").to_string();
    fixture::revoke_connection(h.env.store(), &bot).expect("revoke");
    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "PUT",
        &format!("/connections/{mine}/credential"),
        Some(json!({"fields": {"token": "t-2"}})),
        None,
    )
    .await;
    assert_eq!(
        (s, v["error"].as_str()),
        (409, Some("要配对的连接已经断开了"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_is_paired_again_with_a_patch() {
    let (h, bot, _me) = sides(Side::me("test_self", true, false, "on_me"));
    let (_, v) = create(&h, "test_bot", json!({})).await;
    let bot1 = v["id"].as_str().expect("id").to_string();
    let (_, v) = create(&h, "test_self", json!({})).await;
    let mine = v["id"].as_str().expect("id").to_string();
    bot.set(
        AccountInfo::new("cli_two", "第二个机器人")
            .kind("app_bot")
            .owner(Owner::Bot),
    );
    let (_, v) = create(&h, "test_bot", json!({})).await;
    let bot2 = v["id"].as_str().expect("id").to_string();

    let (s, v) = patch(&h, &mine, json!({"app_connection": bot2})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(pair_of(&h, &mine), json!(bot2));
    assert_eq!(
        fixture::pairing_audits(h.env.store(), &mine).unwrap(),
        json!(1)
    );
    // a required pair is not dropped; the same checks as connecting
    let (s, _) = patch(&h, &mine, json!({"app_connection": null})).await;
    assert_eq!(s, 400);
    let (s, _) = patch(&h, &mine, json!({"app_connection": mine})).await;
    assert_eq!(s, 400);
    let (s, _) = patch(&h, &bot1, json!({"app_connection": bot2})).await;
    assert_eq!(s, 400, "a bot does not pair");
    assert_eq!(pair_of(&h, &mine), json!(bot2));
    // other fields of the patch still work alongside
    let (s, v) = patch(&h, &mine, json!({"app_connection": bot1, "paused": true})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["status"], "paused");
    assert_eq!(pair_of(&h, &mine), json!(bot1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_that_is_not_required_may_be_dropped() {
    let (h, _bot, _me) = sides(Side::me("test_self", false, false, "on_me"));
    // no bot: connected without a pair
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let mine = v["id"].as_str().expect("id").to_string();
    assert_eq!(pair_of(&h, &mine), Value::Null);
    let (_, v) = create(&h, "test_bot", json!({})).await;
    let bot = v["id"].as_str().expect("id").to_string();
    let (s, _) = patch(&h, &mine, json!({"app_connection": bot})).await;
    assert_eq!(s, 200);
    assert_eq!(pair_of(&h, &mine), json!(bot));
    let (s, _) = patch(&h, &mine, json!({"app_connection": null})).await;
    assert_eq!(s, 200);
    assert_eq!(pair_of(&h, &mine), Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_credential_side_claims_into_me_only_when_it_attests_the_handle() {
    // without opting in: the contact a channel made stays, the connect says who holds the account
    let (h, _bot, _me) = sides(Side::me("test_self", false, false, "on_me"));
    let seen = seen_by_a_channel(&h, "feishu", "on_me");
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 409, "{v}");
    assert_eq!(
        fixture::party_status(h.env.store(), &seen).unwrap(),
        json!("active")
    );

    // opted in: merged into 我, then the account is attached there; the extra handle and the alias
    // find their contacts too, and the alias becomes 我's account
    let (h, _bot, me) = sides(Side::me("test_self", false, true, "on_me"));
    let seen = seen_by_a_channel(&h, "feishu", "on_me");
    let by_mail = seen_by_a_channel(&h, "mail", "lilei@example.com");
    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_me")
            .alias("mail", "LiLei@example.com")
            .alias("github", "lilei"),
    );
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let me_id = me_party(&h);
    for p in [&seen, &by_mail] {
        assert_eq!(
            (
                fixture::party_status(h.env.store(), p).unwrap(),
                fixture::merged_into(h.env.store(), p).unwrap()
            ),
            (json!("merged"), json!(me_id))
        );
    }
    let acc = v["account_id"].as_str().expect("account").to_string();
    assert_eq!(
        fixture::party_for_account(h.env.store(), &acc).unwrap(),
        json!(me_id)
    );
    assert_eq!(
        fixture::github_party(h.env.store(), "lilei").unwrap(),
        json!(me_id),
        "an alias nobody held is 我's account now"
    );

    // a contact someone confirmed by hand is never merged
    let (h, _bot, _me) = sides(Side::me("test_self", false, true, "on_me"));
    let seen = seen_by_a_channel(&h, "feishu", "on_me");
    fixture::confirm_contact(h.env.store(), &seen).expect("confirm");
    let (s, _) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 409);
    assert_eq!(
        fixture::party_status(h.env.store(), &seen).unwrap(),
        json!("active")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bot_never_claims() {
    // the bot side says it claims, but its account is not yours: nothing is merged into 我
    let (h, _bot, _me) = sides(Side::me("test_self", false, false, "on_me"));
    let seen = seen_by_a_channel(&h, "feishu_app", "cli_one");
    let (s, _) = create(&h, "test_bot", json!({})).await;
    assert_eq!(s, 409);
    assert_eq!(
        fixture::party_status(h.env.store(), &seen).unwrap(),
        json!("active")
    );
}

/// What a flow's callback does with the config its start took ([`Connections::connect`] with the
/// flow's copy): the connection is re-authorized with it.
async fn finish_flow(h: &H, adapter: &str, config: Value, reauth_of: &str) {
    h.conns
        .connect(
            &caller(WS, ME),
            adapter,
            vec![("token".into(), Zeroizing::new("t-9".into()))],
            config,
            Vec::new(),
            None,
            Some(reauth_of.to_string()),
        )
        .await
        .expect("reauthorized");
}

fn config_of(h: &H, conn: &str) -> Value {
    let raw = fixture::connection_config(h.env.store(), conn).unwrap();
    serde_json::from_str(raw.as_str().expect("config")).expect("json")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_re_pair_made_while_a_flow_was_out_stands() {
    let (h, bot, _me) = sides(Side::me("test_self", true, false, "on_me"));
    let (_, v) = create(&h, "test_bot", json!({})).await;
    let bot1 = v["id"].as_str().expect("id").to_string();
    let (_, v) = create(&h, "test_self", json!({})).await;
    let mine = v["id"].as_str().expect("id").to_string();
    bot.set(
        AccountInfo::new("cli_two", "第二个机器人")
            .kind("app_bot")
            .owner(Owner::Bot),
    );
    let (_, v) = create(&h, "test_bot", json!({})).await;
    let bot2 = v["id"].as_str().expect("id").to_string();

    // a re-authorization starts with the row's config (paired with bot1)…
    let flow = config_of(&h, &mine);
    assert_eq!(flow["app_connection"], json!(bot1));
    // …you pair it with bot2 meanwhile…
    let (s, v) = patch(&h, &mine, json!({"app_connection": bot2})).await;
    assert_eq!(s, 200, "{v}");
    // …and the callback does not put bot1 back
    finish_flow(&h, "test_self", flow, &mine).await;
    assert_eq!(pair_of(&h, &mine), json!(bot2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pair_dropped_while_a_flow_was_out_stays_dropped() {
    let (h, _bot, _me) = sides(Side::me("test_self", false, false, "on_me"));
    let (_, v) = create(&h, "test_bot", json!({})).await;
    let bot = v["id"].as_str().expect("id").to_string();
    let (_, v) = create(&h, "test_self", json!({})).await;
    let mine = v["id"].as_str().expect("id").to_string();
    assert_eq!(pair_of(&h, &mine), json!(bot));

    let flow = config_of(&h, &mine);
    let (s, _) = patch(&h, &mine, json!({"app_connection": null})).await;
    assert_eq!(s, 200);
    // neither the flow's copy nor the only candidate pairs it again
    finish_flow(&h, "test_self", flow.clone(), &mine).await;
    assert_eq!(pair_of(&h, &mine), Value::Null);

    // a pair the commit drops is gone from the row, not left from before (a blank one here)
    fixture::clear_pair(h.env.store(), &mine).expect("blank pair");
    finish_flow(&h, "test_self", flow, &mine).await;
    assert!(
        config_of(&h, &mine).get("app_connection").is_none(),
        "{}",
        config_of(&h, &mine)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_provider_checks_the_config_on_the_way_in() {
    let (h, _bot, _me) = sides(Side::me("test_self", false, false, "on_me"));
    for bad in [
        "http://chat.example.com/api",
        "https://evil.example.net/api",
        "https://user:pw@chat.example.com/api",
        "https://chat.example.com/api?token=x",
    ] {
        let (s, v) = create(&h, "test_self", json!({"endpoint": bad})).await;
        assert_eq!(s, 400, "{bad}: {v}");
        assert_eq!(v["error"], "连接配置不对：endpoint", "{bad}");
    }
    assert_eq!(fixture::connection_count(h.env.store()).unwrap(), json!(0));
    let (s, v) = create(
        &h,
        "test_self",
        json!({"endpoint": "https://chat.example.com/api", "_v": 9}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let mine = v["id"].as_str().expect("id").to_string();
    let c = config_of(&h, &mine);
    assert_eq!(c["endpoint"], "https://chat.example.com/api");
    assert!(
        c.get("_v").is_none(),
        "a request does not set the version: {c}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_stored_under_another_version_waits_for_a_new_authorization() {
    let (h, _bot, me) = sides(Side::me("test_self", false, false, "on_me"));
    let (_, v) = create(&h, "test_self", json!({})).await;
    let mine = v["id"].as_str().expect("id").to_string();
    assert!(
        config_of(&h, &mine).get("_v").is_none(),
        "version 1 stores nothing"
    );
    assert_eq!(h.conns.check_versions().expect("check"), 0);

    // the provider's stored shape changed (or another provider took its id)
    me.version.store(2, Ordering::SeqCst);
    assert_eq!(h.conns.check_versions().expect("check"), 1);
    assert_eq!(
        fixture::connection_status(h.env.store(), &mine).unwrap(),
        json!("reauth")
    );
    assert_eq!(
        fixture::open_decision_count(h.env.store(), &mine).unwrap(),
        json!(1)
    );
    assert_eq!(h.conns.check_versions().expect("again"), 0, "marked once");

    // a new credential stores the current version; nothing is marked again
    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "PUT",
        &format!("/connections/{mine}/credential"),
        Some(json!({"fields": {"token": "t-2"}})),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(config_of(&h, &mine)["_v"], json!(2));
    assert_eq!(
        fixture::connection_status(h.env.store(), &mine).unwrap(),
        json!("ok")
    );
    assert_eq!(h.conns.check_versions().expect("check"), 0);
}

/// A connection whose adapter is not installed (its extension left the assembly) is still listed,
/// marked not installed, under the provider of its system; testing it says why it can't be;
/// disconnecting it works. The adapters list says who pairs with whom.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_without_its_adapter_is_listed_as_not_installed() {
    let (h, _bot, _me) = sides(Side::me("test_self", false, false, "on_me"));
    let (s, v) = create(&h, "test_bot", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let mine = v["id"].as_str().expect("id").to_string();
    let get = |path: String| {
        let api = h.api.clone();
        async move {
            let (s, v, _) = send(&api, Some(&caller(WS, ME)), "GET", &path, None, None).await;
            (s, v)
        }
    };
    let (_, ig) = get("/connections/integrations".into()).await;
    let adapters: Vec<&Value> = ig["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .flat_map(|p| p["adapters"].as_array().expect("adapters"))
        .collect();
    let me = adapters
        .iter()
        .find(|a| a["id"] == "test_self")
        .expect("test_self");
    assert_eq!(
        me["pairing"],
        json!({"with": ["test_bot"], "required": false})
    );
    assert_eq!(me["channel"], Value::Null, "no channel side declared here");
    let bot = adapters
        .iter()
        .find(|a| a["id"] == "test_bot")
        .expect("test_bot");
    assert_eq!(bot["pairing"], Value::Null);

    // the adapter goes away (another id took its place)
    fixture::unregister_adapter(h.env.store(), &mine).expect("update");
    let (s, one) = get(format!("/connections/{mine}")).await;
    assert_eq!(s, 200, "{one}");
    assert_eq!(one["installed"], false);
    let (_, ig) = get("/connections/integrations".into()).await;
    let listed: Vec<&Value> = ig["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .flat_map(|p| p["connections"].as_array().expect("connections"))
        .filter(|c| c["id"] == mine.as_str())
        .collect();
    assert_eq!(listed.len(), 1, "{ig}");
    assert_eq!(listed[0]["installed"], false);
    assert_eq!(listed[0]["adapter"], "test_gone");
    assert_eq!(listed[0]["capabilities"], json!([]));
    assert_eq!(listed[0]["caps"], json!([]));
    assert_eq!(listed[0]["available_caps"], json!([]));

    // Pausing, resuming, empty PATCH, and update_config on an uninstalled adapter must NEVER wipe
    // stored `connections.caps` in SQLite; explicit `caps` PATCH is refused until the adapter returns.
    assert_eq!(
        fixture::raw_caps_and_disabled(h.env.store(), &mine).expect("raw before"),
        (vec!["msg.receive".to_string()], Vec::<String>::new())
    );
    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "PATCH",
        &format!("/connections/{mine}"),
        Some(json!({})),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        fixture::raw_caps_and_disabled(h.env.store(), &mine).expect("after empty patch"),
        (vec!["msg.receive".to_string()], Vec::<String>::new()),
        "empty PATCH on uninstalled adapter must preserve stored caps"
    );
    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "PATCH",
        &format!("/connections/{mine}"),
        Some(json!({"paused": true})),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["status"], "paused");
    assert_eq!(
        fixture::raw_caps_and_disabled(h.env.store(), &mine).expect("after pause"),
        (vec!["msg.receive".to_string()], Vec::<String>::new()),
        "PATCH paused=true on uninstalled adapter must preserve stored caps"
    );
    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "PATCH",
        &format!("/connections/{mine}"),
        Some(json!({"paused": false})),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["status"], "ok");
    assert_eq!(
        fixture::raw_caps_and_disabled(h.env.store(), &mine).expect("after resume"),
        (vec!["msg.receive".to_string()], Vec::<String>::new()),
        "PATCH paused=false on uninstalled adapter must preserve stored caps"
    );
    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "PATCH",
        &format!("/connections/{mine}"),
        Some(json!({"caps": []})),
        None,
    )
    .await;
    assert_eq!(s, 400, "{v}");
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("适配器未安装（test_gone）")),
        "{v}"
    );
    assert_eq!(
        fixture::raw_caps_and_disabled(h.env.store(), &mine).expect("after refused caps patch"),
        (vec!["msg.receive".to_string()], Vec::<String>::new())
    );
    h.conns
        .update_config(WS, &mine, |cfg| {
            cfg["note"] = json!("retained");
            true
        })
        .await;
    assert_eq!(
        fixture::raw_caps_and_disabled(h.env.store(), &mine).expect("after update_config"),
        (vec!["msg.receive".to_string()], Vec::<String>::new()),
        "update_config on uninstalled adapter must preserve stored caps"
    );

    // Once the adapter returns, the original stored caps are immediately live again.
    fixture::set_adapter(h.env.store(), &mine, "test_self").expect("restore");
    let (s, restored) = get(format!("/connections/{mine}")).await;
    assert_eq!(s, 200, "{restored}");
    assert_eq!(restored["installed"], true);
    assert_eq!(restored["caps"], json!(["msg.receive"]));
    fixture::unregister_adapter(h.env.store(), &mine).expect("unregister again");

    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "POST",
        &format!("/connections/{mine}/test"),
        None,
        None,
    )
    .await;
    assert_eq!(s, 400, "{v}");
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("适配器未安装（test_gone）")),
        "{v}"
    );
    let (s, v, _) = send(
        &h.api,
        Some(&caller(WS, ME)),
        "DELETE",
        &format!("/connections/{mine}"),
        None,
        None,
    )
    .await;
    assert!(s == 200 || s == 204, "{s} {v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reauth_reclaims_post_connect_contact_and_attaches_unclaimed_key() {
    let (h, _bot, me) = sides(Side::me("test_self", false, true, "on_me"));
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let conn = v["id"].as_str().expect("id").to_string();
    let me_id = me_party(&h);

    // After initial connect, a channel or peer sync sees two separate unconfirmed contacts via
    // keys that the provider will only later report upon reauth.
    let seen_extra = seen_by_a_channel(&h, "feishu", "ou_me_after");
    let seen_mail = seen_by_a_channel(&h, "mail", "lilei_after@example.com");

    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_me_after")
            .alias("mail", "LiLei_After@example.com")
            .alias("github", "lilei_after"),
    );
    finish_flow(&h, "test_self", config_of(&h, &conn), &conn).await;

    for p in [&seen_extra, &seen_mail] {
        assert_eq!(
            (
                fixture::party_status(h.env.store(), p).unwrap(),
                fixture::merged_into(h.env.store(), p).unwrap(),
            ),
            (json!("merged"), json!(me_id)),
            "reauth must reclaim post-connect contact {p} into 我"
        );
    }
    assert_eq!(
        fixture::github_party(h.env.store(), "lilei_after").unwrap(),
        json!(me_id),
        "reauth must attach newly discovered unclaimed alias to 我"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reauth_to_wrong_account_refuses_and_leaves_unconfirmed_contact_active() {
    let (h, _bot, me) = sides(Side::me("test_self", false, true, "on_me"));
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let conn = v["id"].as_str().expect("id").to_string();

    let other = seen_by_a_channel(&h, "feishu", "on_other");
    me.set(AccountInfo::new("on_other", "其他人"));
    let res = h
        .conns
        .connect(
            &caller(WS, ME),
            "test_self",
            vec![("token".into(), Zeroizing::new("t-other".into()))],
            config_of(&h, &conn),
            Vec::new(),
            None,
            Some(conn.clone()),
        )
        .await;
    assert!(res.is_err(), "reauth to another account must be refused");
    assert_eq!(
        (
            fixture::party_status(h.env.store(), &other).unwrap(),
            fixture::merged_into(h.env.store(), &other).unwrap(),
        ),
        (json!("active"), Value::Null),
        "refused wrong-account reauth must roll back and leave other contact active"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reclaim_proposes_merge_once_for_confirmed_contact_and_respects_not_same() {
    let (h, _bot, me) = sides(Side::me("test_self", false, true, "on_me"));
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let conn = v["id"].as_str().expect("id").to_string();
    let me_id = me_party(&h);

    let confirmed_extra = seen_by_a_channel(&h, "feishu", "ou_confirmed");
    let confirmed_mail = seen_by_a_channel(&h, "mail", "confirmed@example.com");
    fixture::confirm_contact(h.env.store(), &confirmed_extra).expect("confirm extra");
    fixture::confirm_contact(h.env.store(), &confirmed_mail).expect("confirm mail");

    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_confirmed")
            .alias("mail", "confirmed@example.com"),
    );
    finish_flow(&h, "test_self", config_of(&h, &conn), &conn).await;

    for p in [&confirmed_extra, &confirmed_mail] {
        assert_eq!(
            fixture::party_status(h.env.store(), p).unwrap(),
            json!("active"),
            "manually confirmed contact {p} must never be auto-merged"
        );
        let open = fixture::open_merge_proposals(h.env.store(), p, &me_id).unwrap();
        assert_eq!(
            open.len(),
            1,
            "confirmed contact {p} must open exactly one party_merge proposal"
        );
        assert!(open[0].1.is_some(), "proposal must link a decision");
    }

    // Re-running reclaim/reauth must not create duplicate open proposals.
    finish_flow(&h, "test_self", config_of(&h, &conn), &conn).await;
    let extra_open =
        fixture::open_merge_proposals(h.env.store(), &confirmed_extra, &me_id).unwrap();
    let mail_open = fixture::open_merge_proposals(h.env.store(), &confirmed_mail, &me_id).unwrap();
    assert_eq!(extra_open.len(), 1);
    assert_eq!(mail_open.len(), 1);

    // Resolving a proposal as not_same (rejected) suppresses future re-proposals.
    fixture::reject_merge_proposal(h.env.store(), &extra_open[0].0).expect("reject");
    finish_flow(&h, "test_self", config_of(&h, &conn), &conn).await;
    assert_eq!(
        fixture::open_merge_proposals(h.env.store(), &confirmed_extra, &me_id)
            .unwrap()
            .len(),
        0,
        "rejected proposal must not be re-proposed on subsequent reauth"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reclaim_ignores_bot_contacts_other_me_and_display_name_only_contacts() {
    use steve_modules::accounts::service::{self as asvc, NewAccountBody};

    let (h, bot, me) = sides(Side::me("test_self", false, true, "on_me"));
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let self_conn = v["id"].as_str().expect("id").to_string();
    let (_, bot_v) = create(&h, "test_bot", json!({})).await;
    let bot_conn = bot_v["id"].as_str().expect("bot id").to_string();
    let me_id = me_party(&h);

    // 1. A bot contact holding a key never merges or gets proposed.
    let bot_contact = h
        .env
        .store()
        .write(|tx| {
            identify(
                tx,
                WS,
                ME,
                "feishu",
                "ou_bot_contact",
                &Hints {
                    kind: Some("bot".into()),
                    ..Hints::default()
                },
            )
        })
        .unwrap()
        .party_id;

    // 2. Another workspace member's “我” holding a key never merges or gets proposed.
    let (_other_viewer, other_me) =
        asvc::start(&h.env.modules, &caller(WS, OTHER)).expect("other me");
    asvc::create(
        &h.env.modules,
        &h.conns,
        &caller(WS, OTHER),
        NewAccountBody {
            system_id: "mail".into(),
            party_id: None,
            kind: "personal".into(),
            handle: "other_me@example.com".into(),
            display_name: Some("Other".into()),
        },
    )
    .expect("other mail record");

    // 3. Same display name without a matching structured handle never merges or proposes.
    let namesake = h
        .env
        .store()
        .write(|tx| {
            identify(
                tx,
                WS,
                ME,
                "feishu",
                "ou_unrelated_namesake",
                &Hints {
                    display_name: Some("李雷".into()),
                    ..Hints::default()
                },
            )
        })
        .unwrap()
        .party_id;

    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_bot_contact")
            .alias("mail", "other_me@example.com"),
    );
    finish_flow(&h, "test_self", config_of(&h, &self_conn), &self_conn).await;

    // Bot provider reauth also never claims any unconfirmed contact.
    let seen_by_bot = seen_by_a_channel(&h, "feishu_app", "cli_extra");
    bot.set(
        AccountInfo::new("cli_one", "测试机器人")
            .kind("app_bot")
            .owner(Owner::Bot)
            .extra_handle("cli_extra"),
    );
    finish_flow(&h, "test_bot", config_of(&h, &bot_conn), &bot_conn).await;
    assert_eq!(
        fixture::party_status(h.env.store(), &seen_by_bot).unwrap(),
        json!("active"),
        "bot reauth must never claim an unconfirmed contact"
    );
    assert!(
        fixture::open_merge_proposals(h.env.store(), &seen_by_bot, &me_id)
            .unwrap()
            .is_empty()
    );

    for p in [&bot_contact, &other_me.id, &namesake] {
        assert_eq!(
            fixture::party_status(h.env.store(), p).unwrap(),
            json!("active"),
            "{p} must remain active"
        );
        assert!(
            fixture::open_merge_proposals(h.env.store(), p, &me_id)
                .unwrap()
                .is_empty(),
            "{p} must not open any merge proposal"
        );
    }
}

fn assert_github_party_absent(store: &steve_store::Store, handle: &str) {
    assert_eq!(
        store
            .read(|r| steve_store::Accounts(r).by_handle(WS, "github_user", handle))
            .unwrap(),
        None,
        "expected no github_user handle for {handle}"
    );
    assert_eq!(
        fixture::github_party_opt(store, handle).expect("query github_party_opt"),
        None,
        "expected no github account row for {handle}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reclaim_refuses_legacy_unproven_me_party_without_me_rel() {
    let (h, _bot, me) = sides(Side::me("test_self", false, true, "on_me"));
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let conn = v["id"].as_str().expect("id").to_string();
    let me_id = me_party(&h);

    // Simulate legacy 129.sql:5-59 name-matched user_id backfill (lacks `"me"` rel and `party.create` audit).
    fixture::strip_me_proof(h.env.store(), &me_id).expect("strip me proof");

    let unconfirmed_extra = seen_by_a_channel(&h, "feishu", "ou_unproven");
    let confirmed_mail = seen_by_a_channel(&h, "mail", "unproven_conf@example.com");
    fixture::confirm_contact(h.env.store(), &confirmed_mail).expect("confirm");

    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_unproven")
            .alias("mail", "unproven_conf@example.com")
            .alias("github", "unproven_gh"),
    );

    let info = me.account.lock().expect("lock").clone();
    let report = h
        .conns
        .reclaim_self(WS, &conn, info)
        .await
        .expect("reclaim_self");
    assert!(report.skipped_unproven_me);
    assert!(report.merged.is_empty());
    assert!(report.proposed.is_empty());
    assert_eq!(report.attached, 0);

    for p in [&unconfirmed_extra, &confirmed_mail] {
        assert_eq!(
            fixture::party_status(h.env.store(), p).unwrap(),
            json!("active")
        );
        assert!(
            fixture::open_merge_proposals(h.env.store(), p, &me_id)
                .unwrap()
                .is_empty()
        );
    }
    assert_eq!(
        fixture::handle_row_count(h.env.store(), WS, "github_user", "unproven_gh").unwrap(),
        0
    );
    assert_github_party_absent(h.env.store(), "unproven_gh");

    // Reauth on the unproven `me` row must refuse merging/proposing contacts AND must not attach
    // newly introduced unclaimed `extra_handles` or `aliases` onto the unproven row.
    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_unproven")
            .extra_handle("ou_unproven_new")
            .alias("mail", "unproven_conf@example.com")
            .alias("github", "unproven_gh_reauth"),
    );
    finish_flow(&h, "test_self", config_of(&h, &conn), &conn).await;
    for p in [&unconfirmed_extra, &confirmed_mail] {
        assert_eq!(
            fixture::party_status(h.env.store(), p).unwrap(),
            json!("active")
        );
        assert!(
            fixture::open_merge_proposals(h.env.store(), p, &me_id)
                .unwrap()
                .is_empty()
        );
    }
    let reauth_extra = h
        .env
        .store()
        .read(|r| steve_store::Accounts(r).by_handle(WS, "feishu_user", "ou_unproven_new"))
        .unwrap();
    assert!(
        reauth_extra.is_none(),
        "reauth must not attach new extra_handle onto unproven me row: feishu={reauth_extra:?}"
    );
    assert_github_party_absent(h.env.store(), "unproven_gh_reauth");
    assert_eq!(
        fixture::handle_row_count(h.env.store(), WS, "feishu_user", "ou_unproven_new").unwrap(),
        0
    );
    assert_eq!(
        fixture::handle_row_count(h.env.store(), WS, "github_user", "unproven_gh_reauth").unwrap(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reauth_without_claims_self_skips_unclaimed_attach_on_unproven_me() {
    let (h, _bot, me) = sides(Side::me("test_self_noclaim", false, false, "on_me"));
    let (s, v) = create(&h, "test_self_noclaim", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let conn = v["id"].as_str().expect("id").to_string();
    let me_id = me_party(&h);

    fixture::strip_me_proof(h.env.store(), &me_id).expect("strip me proof");

    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_noclaim_new")
            .alias("github", "noclaim_gh_new"),
    );
    finish_flow(&h, "test_self_noclaim", config_of(&h, &conn), &conn).await;

    assert_eq!(
        h.env
            .store()
            .read(|r| steve_store::Accounts(r).by_handle(WS, "feishu_user", "ou_noclaim_new"))
            .unwrap(),
        None,
        "reauth without claims_self must not attach extra_handle onto unproven me row"
    );
    assert_eq!(
        fixture::handle_row_count(h.env.store(), WS, "feishu_user", "ou_noclaim_new").unwrap(),
        0
    );
    assert_eq!(
        fixture::handle_row_count(h.env.store(), WS, "github_user", "noclaim_gh_new").unwrap(),
        0
    );
    assert_github_party_absent(h.env.store(), "noclaim_gh_new");
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_reclaim_self_across_two_connections_is_order_independent() {
    // Store writes are serialized by the write mutex + `BEGIN IMMEDIATE`, and every input used to
    // decide merge/propose/attach is re-read inside the write transaction; SQL idempotency is
    // locked directly in `merge_proposals::tests` and `account_rows::tests`. Here we verify
    // both explicit execution orders succeed without error and converge to identical state.
    async fn run_order(first_is_a: bool) {
        let bot = Arc::new(Side::bot("cli_one"));
        let me_a = Arc::new(Side::me("test_self_a", false, true, "on_me_a"));
        let me_b = Arc::new(Side::me("test_self_b", false, true, "on_me_b"));
        let h = setup(vec![bot, me_a, me_b]);

        let (s, v) = create(&h, "test_self_a", json!({})).await;
        assert_eq!(s, 200, "{v}");
        let conn_a = v["id"].as_str().expect("id").to_string();
        let (s, v) = create(&h, "test_self_b", json!({})).await;
        assert_eq!(s, 200, "{v}");
        let conn_b = v["id"].as_str().expect("id").to_string();
        let me_id = me_party(&h);

        let claimable = seen_by_a_channel(&h, "feishu", "ou_conc_claim");
        let confirmed = seen_by_a_channel(&h, "feishu", "ou_conc_conf");
        fixture::confirm_contact(h.env.store(), &confirmed).expect("confirm");

        let info_a = AccountInfo::new("on_me_a", "李雷")
            .extra_handle("ou_conc_claim")
            .extra_handle("ou_conc_conf")
            .alias("github", "conc_gh")
            .alias("mail", "conc_mail@example.com");
        let info_b = AccountInfo::new("on_me_b", "李雷")
            .extra_handle("ou_conc_claim")
            .extra_handle("ou_conc_conf")
            .alias("github", "conc_gh")
            .alias("mail", "conc_mail@example.com");

        let (r_first, r_second) = if first_is_a {
            let a = h
                .conns
                .reclaim_self(WS, &conn_a, info_a)
                .await
                .expect("first reclaim_self (conn_a)");
            let b = h
                .conns
                .reclaim_self(WS, &conn_b, info_b)
                .await
                .expect("second reclaim_self (conn_b)");
            (a, b)
        } else {
            let b = h
                .conns
                .reclaim_self(WS, &conn_b, info_b)
                .await
                .expect("first reclaim_self (conn_b)");
            let a = h
                .conns
                .reclaim_self(WS, &conn_a, info_a)
                .await
                .expect("second reclaim_self (conn_a)");
            (b, a)
        };
        assert_eq!(r_first.merged.len(), 1);
        assert!(r_second.merged.is_empty());
        assert_eq!(
            fixture::merge_count(h.env.store(), &claimable, &me_id).unwrap(),
            1
        );
        assert_eq!(
            (
                fixture::party_status(h.env.store(), &claimable).unwrap(),
                fixture::merged_into(h.env.store(), &claimable).unwrap(),
            ),
            (json!("merged"), json!(me_id))
        );
        assert_eq!(
            fixture::party_status(h.env.store(), &confirmed).unwrap(),
            json!("active")
        );
        assert_eq!(
            fixture::open_merge_proposals(h.env.store(), &confirmed, &me_id)
                .unwrap()
                .len(),
            1
        );
        // Primary key guarantees <= 1 handle row; assert it is present and resolves to `me_id`.
        assert_eq!(
            fixture::handle_row_count(h.env.store(), WS, "github_user", "conc_gh").unwrap(),
            1
        );
        assert_eq!(
            fixture::handle_row_count(h.env.store(), WS, "email", "conc_mail@example.com").unwrap(),
            1
        );
        assert_eq!(
            fixture::github_party(h.env.store(), "conc_gh").unwrap(),
            json!(me_id)
        );
        let email_acc = h
            .env
            .store()
            .read(|r| steve_store::Accounts(r).by_handle(WS, "email", "conc_mail@example.com"))
            .unwrap()
            .expect("email account attached");
        assert_eq!(
            fixture::party_for_account(h.env.store(), &email_acc).unwrap(),
            json!(me_id)
        );
    }

    run_order(true).await;
    run_order(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reclaim_self_and_reauth_are_order_independent() {
    // Verify both sequential orderings (reclaim then reauth, and reauth then reclaim)
    // succeed without error and produce identical converged ownership and open proposals.
    async fn run_order(reclaim_first: bool) {
        let bot = Arc::new(Side::bot("cli_one"));
        let me_a = Arc::new(Side::me("test_self_a", false, true, "on_me_a"));
        let me_b = Arc::new(Side::me("test_self_b", false, true, "on_me_b"));
        let h = setup(vec![bot, me_a, me_b.clone()]);

        let (s, v) = create(&h, "test_self_a", json!({})).await;
        assert_eq!(s, 200, "{v}");
        let conn_a = v["id"].as_str().expect("id").to_string();
        let (s, v) = create(&h, "test_self_b", json!({})).await;
        assert_eq!(s, 200, "{v}");
        let conn_b = v["id"].as_str().expect("id").to_string();
        let me_id = me_party(&h);

        let claimable = seen_by_a_channel(&h, "feishu", "ou_race_claim");
        let confirmed = seen_by_a_channel(&h, "feishu", "ou_race_conf");
        fixture::confirm_contact(h.env.store(), &confirmed).expect("confirm");

        let info_a = AccountInfo::new("on_me_a", "李雷")
            .extra_handle("ou_race_claim")
            .extra_handle("ou_race_conf")
            .alias("github", "race_gh")
            .alias("mail", "race_mail@example.com");
        me_b.set(
            AccountInfo::new("on_me_b", "李雷")
                .extra_handle("ou_race_claim")
                .extra_handle("ou_race_conf")
                .alias("github", "race_gh")
                .alias("mail", "race_mail@example.com"),
        );

        let cfg_b = config_of(&h, &conn_b);
        if reclaim_first {
            h.conns
                .reclaim_self(WS, &conn_a, info_a)
                .await
                .expect("reclaim_self before reauth");
            finish_flow(&h, "test_self_b", cfg_b, &conn_b).await;
        } else {
            finish_flow(&h, "test_self_b", cfg_b, &conn_b).await;
            h.conns
                .reclaim_self(WS, &conn_a, info_a)
                .await
                .expect("reclaim_self after reauth");
        }

        assert_eq!(
            fixture::merge_count(h.env.store(), &claimable, &me_id).unwrap(),
            1
        );
        assert_eq!(
            (
                fixture::party_status(h.env.store(), &claimable).unwrap(),
                fixture::merged_into(h.env.store(), &claimable).unwrap(),
            ),
            (json!("merged"), json!(me_id))
        );
        assert_eq!(
            fixture::party_status(h.env.store(), &confirmed).unwrap(),
            json!("active")
        );
        assert_eq!(
            fixture::open_merge_proposals(h.env.store(), &confirmed, &me_id)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            fixture::handle_row_count(h.env.store(), WS, "github_user", "race_gh").unwrap(),
            1
        );
        assert_eq!(
            fixture::handle_row_count(h.env.store(), WS, "email", "race_mail@example.com").unwrap(),
            1
        );
        assert_eq!(
            fixture::github_party(h.env.store(), "race_gh").unwrap(),
            json!(me_id)
        );
        let email_acc = h
            .env
            .store()
            .read(|r| steve_store::Accounts(r).by_handle(WS, "email", "race_mail@example.com"))
            .unwrap()
            .expect("email account attached");
        assert_eq!(
            fixture::party_for_account(h.env.store(), &email_acc).unwrap(),
            json!(me_id)
        );
    }

    run_order(true).await;
    run_order(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reclaim_accepts_me_party_proven_by_create_audit_without_me_rel() {
    let (h, _bot, me) = sides(Side::me("test_self", false, true, "on_me"));
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let conn = v["id"].as_str().expect("id").to_string();
    let me_id = me_party(&h);

    // Strip `"me"` rel while keeping the `party.create { "me": true }` audit written by `ensure_base`.
    fixture::strip_me_rel(h.env.store(), &me_id).expect("strip me rel");

    let claimable_extra = seen_by_a_channel(&h, "feishu", "ou_audit_proven");
    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_audit_proven")
            .alias("github", "audit_proven_gh"),
    );

    let info = me.account.lock().expect("lock").clone();
    let report = h
        .conns
        .reclaim_self(WS, &conn, info)
        .await
        .expect("reclaim_self");
    assert!(
        !report.skipped_unproven_me,
        "party.create me:true audit must satisfy verified me check"
    );
    assert_eq!(report.merged.len(), 1);
    assert_eq!(
        (
            fixture::party_status(h.env.store(), &claimable_extra).unwrap(),
            fixture::merged_into(h.env.store(), &claimable_extra).unwrap(),
        ),
        (json!("merged"), json!(me_id))
    );
    assert_eq!(
        fixture::github_party(h.env.store(), "audit_proven_gh").unwrap(),
        json!(me_id)
    );

    // Audit-only proof must also let reauth `Upserting::finish` attach unclaimed keys cleanly.
    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_audit_reauth_new")
            .alias("github", "audit_reauth_gh"),
    );
    finish_flow(&h, "test_self", config_of(&h, &conn), &conn).await;
    assert_eq!(
        h.env
            .store()
            .read(|r| steve_store::Accounts(r).by_handle(WS, "feishu_user", "ou_audit_reauth_new"))
            .unwrap()
            .map(|acc_id| fixture::party_for_account(h.env.store(), &acc_id).unwrap()),
        Some(json!(me_id)),
        "reauth on audit-proven me row must attach new extra_handle"
    );
    assert_eq!(
        fixture::github_party(h.env.store(), "audit_reauth_gh").unwrap(),
        json!(me_id),
        "reauth on audit-proven me row must attach new alias"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn split_contacts_are_not_remerged_or_reproposed_on_reconnect_or_reauth() {
    use steve_modules::contacts::merge::{merge_tx_confirmed, pending, split_tx};
    use steve_store::base::Viewer;
    use steve_store::{Accounts, MergeProposals};
    use steve_types::{DecisionPrompt, MergeProposalReason};

    let (h, _bot, me) = sides(Side::me("test_self", false, true, "on_me"));
    let (s, v) = create(&h, "test_self", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let conn = v["id"].as_str().expect("id").to_string();
    let me_id = me_party(&h);

    let claimable_contact = seen_by_a_channel(&h, "feishu", "ou_split_claim");
    let confirmed_contact = seen_by_a_channel(&h, "mail", "split_conf@example.com");
    fixture::confirm_contact(h.env.store(), &confirmed_contact).expect("confirm contact");

    let claim_acc = h
        .env
        .store()
        .read(|r| Accounts(r).by_handle(WS, "feishu_user", "ou_split_claim"))
        .unwrap()
        .expect("claimable account");
    let conf_acc = h
        .env
        .store()
        .read(|r| Accounts(r).by_handle(WS, "email", "split_conf@example.com"))
        .unwrap()
        .expect("confirmed account");

    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_split_claim")
            .alias("mail", "split_conf@example.com"),
    );
    let info = me.account.lock().expect("lock").clone();
    let first = h
        .conns
        .reclaim_self(WS, &conn, info.clone())
        .await
        .expect("first reclaim_self");
    assert_eq!(first.merged.len(), 1);
    assert_eq!(first.proposed.len(), 1);
    let claim_merge_id = first.merged[0].clone();

    let expected_reason = MergeProposalReason::VerifiedSelfHandle {
        handle: "split_conf@example.com".into(),
    };
    let stored = h
        .env
        .store()
        .read(|r| MergeProposals(r).pending(WS))
        .unwrap();
    let stored_prop = stored
        .iter()
        .find(|p| p.from == confirmed_contact && p.into == me_id)
        .expect("stored proposal");
    assert_eq!(stored_prop.reason, expected_reason);

    let ports = steve_modules::accounts::ports();
    let api_pending = pending(&h.env.modules, &ports, &caller(WS, ME)).expect("GET /merges");
    let api_prop = api_pending
        .proposals
        .iter()
        .find(|p| p.id == stored_prop.id)
        .expect("api proposal");
    assert_eq!(api_prop.reason, expected_reason);

    let dec = h
        .env
        .store()
        .read(|r| steve_store::DecisionRows(r).get(stored_prop.decision.as_deref().unwrap()))
        .unwrap()
        .expect("party_merge decision");
    assert!(dec.draft.is_empty());
    assert!(dec.question.is_empty());
    match dec.question_template {
        Some(DecisionPrompt::PartyMerge(prompt)) => {
            assert_eq!(prompt.handle, "split_conf@example.com");
            assert_eq!(prompt.into_name, api_prop.into.head.name);
            assert_eq!(prompt.reason, expected_reason);
            assert_eq!(prompt.from, api_prop.from_card);
            assert_eq!(prompt.into, api_prop.into_card);
            assert_eq!(prompt.from.party_id, confirmed_contact);
            assert_eq!(prompt.from.email.as_deref(), Some("split_conf@example.com"));
            assert_eq!(prompt.into.party_id, me_id);
        }
        other => panic!("expected PartyMerge prompt, got {other:?}"),
    }

    // Merge the confirmed contact too, then split both merges (LIFO) back to their own contacts.
    let conf_merge_id = h
        .env
        .store()
        .write(|tx| {
            let viewer = Viewer::bare(WS, ME);
            merge_tx_confirmed(tx, &ports.hooks, &viewer, ME, &confirmed_contact, &me_id)
        })
        .expect("merge confirmed");

    h.env
        .store()
        .write(|tx| {
            let viewer = Viewer::bare(WS, ME);
            split_tx(tx, &ports.hooks, &viewer, ME, &conf_merge_id)?;
            split_tx(tx, &ports.hooks, &viewer, ME, &claim_merge_id)?;
            Ok::<_, steve_modules::ApiError>(())
        })
        .expect("split both merges");

    for (party, acc) in [
        (&claimable_contact, &claim_acc),
        (&confirmed_contact, &conf_acc),
    ] {
        assert_eq!(
            (
                fixture::party_status(h.env.store(), party).unwrap(),
                fixture::merged_into(h.env.store(), party).unwrap(),
                fixture::party_for_account(h.env.store(), acc).unwrap(),
            ),
            (json!("active"), Value::Null, json!(party)),
            "split must restore {party} and move its account back"
        );
    }

    // Subsequent reclaim_self (next reconnect handshake) must NOT re-merge or re-propose split contacts.
    let second = h
        .conns
        .reclaim_self(WS, &conn, info)
        .await
        .expect("second reclaim_self");
    assert!(
        second.merged.is_empty(),
        "split contact must not re-merge on reconnect: {second:?}"
    );
    assert!(
        second.proposed.is_empty(),
        "split contact must not re-propose on reconnect: {second:?}"
    );

    // Subsequent reauth carrying both split keys + one fresh key leaves split contacts untouched while still attaching fresh key.
    me.set(
        AccountInfo::new("on_me", "李雷")
            .extra_handle("ou_split_claim")
            .extra_handle("ou_split_fresh")
            .alias("mail", "split_conf@example.com"),
    );
    finish_flow(&h, "test_self", config_of(&h, &conn), &conn).await;

    for (party, acc) in [
        (&claimable_contact, &claim_acc),
        (&confirmed_contact, &conf_acc),
    ] {
        assert_eq!(
            fixture::party_status(h.env.store(), party).unwrap(),
            json!("active"),
            "split contact {party} must stay active across reconnect and reauth"
        );
        assert_eq!(
            fixture::merged_into(h.env.store(), party).unwrap(),
            Value::Null
        );
        assert_eq!(
            fixture::merge_count(h.env.store(), party, &me_id).unwrap(),
            1,
            "split contact {party} must not merge a second time"
        );
        assert!(
            fixture::open_merge_proposals(h.env.store(), party, &me_id)
                .unwrap()
                .is_empty(),
            "split contact {party} must not open a new merge proposal"
        );
        assert_eq!(
            fixture::party_for_account(h.env.store(), acc).unwrap(),
            json!(party),
            "account {acc} must remain on split contact {party}"
        );
    }

    let fresh_acc = h
        .env
        .store()
        .read(|r| Accounts(r).by_handle(WS, "feishu_user", "ou_split_fresh"))
        .unwrap()
        .expect("fresh extra handle must attach to me");
    assert_eq!(
        fixture::party_for_account(h.env.store(), &fresh_acc).unwrap(),
        json!(me_id)
    );
}
