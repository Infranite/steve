//! Ownership: the defaults when “我” is created, the REST of an
//! object's stewards with undo through the change records, a person's holdings and the unowned list,
//! merges and deletes moving the rows, bot parties from identification, the sender card, and the MCP
//! tools with a chat proposal confirmed and undone through the decision.

use axum::Router;
use serde_json::{Value, json};
use steve_modules::accounts::{self, Hints, identify};
use steve_modules::changes as records;
use steve_modules::contacts::mcp::{self, McpCx};
use steve_modules::contacts::{self, changes, merge};
use steve_modules::testkit::{ME, TestEnv, WS, call, caller};
use steve_modules::{Caller, Registry};
use steve_store::base::Viewer;
use steve_store::testkit::modules::ownership as fixture;

fn env() -> TestEnv {
    let t = TestEnv::new(|r: &mut Registry| {
        accounts::register(r);
        changes::register(r, &accounts::ports());
        merge::register(r, &accounts::ports());
    });
    fixture::seed_steward_bots(t.store()).unwrap();
    t
}

fn app(t: &TestEnv) -> Router {
    contacts::routes(accounts::ports())
        .merge(accounts::routes(t.connections()))
        .with_state(t.modules.clone())
}

fn me() -> Caller {
    caller(WS, ME)
}

async fn req(r: &Router, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    call(r, Some(&me()), method, path, body.as_ref()).await
}

async fn ok(r: &Router, method: &str, path: &str, body: Option<Value>) -> Value {
    let (s, b) = req(r, method, path, body).await;
    assert_eq!(s, 200, "{method} {path}: {b}");
    b
}

fn rows(t: &TestEnv) -> Vec<String> {
    fixture::steward_rows(t.store()).expect("rows")
}

fn owners(v: &Value) -> Vec<String> {
    v["stewards"]
        .as_array()
        .expect("stewards")
        .iter()
        .map(|s| s["person_name"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn cx() -> McpCx {
    McpCx {
        ws: WS.into(),
        user: ME.into(),
        bot_id: "steve".into(),
        item_id: Some("ST-1".into()),
        session_id: None,
        ..Default::default()
    }
}

fn tool(t: &TestEnv, name: &str, args: Value) -> Result<String, String> {
    mcp::call_sync(&t.modules, &accounts::ports(), &cx(), name, &args)
}

async fn setup(r: &Router) -> (String, String) {
    let me = ok(r, "GET", "/me/contact", None).await["id"]
        .as_str()
        .expect("me")
        .to_string();
    let zhang = ok(r, "POST", "/contacts", Some(json!({ "name": "张三" }))).await["id"]
        .as_str()
        .expect("id")
        .to_string();
    (me, zhang)
}

#[tokio::test]
async fn me_gets_the_bots_personas_and_hub_device_and_edits_undo() {
    let t = env();
    let r = app(&t);
    let (me, zhang) = setup(&r).await;
    assert_eq!(
        rows(&t),
        vec![
            format!("bot steve {me} owner seed confirmed"),
            format!("device hub {me} owner seed confirmed"),
            format!("persona per_s {me} owner seed confirmed"),
        ]
    );

    // the chip: set 张三 as the 负责人, replacing “我”
    let v = ok(
        &r,
        "PUT",
        "/stewards/bot/steve",
        Some(json!({ "person_id": zhang })),
    )
    .await;
    assert_eq!(owners(&v), vec!["张三"]);
    assert_eq!(v["object"]["name"], "Steve");
    let undo = v["undo"].as_str().expect("undo").to_string();
    let cs: (String, String) =
        fixture::changeset_status_and_changes(t.store(), &undo).expect("changeset");
    assert_eq!(cs.0, "applied");
    assert!(
        cs.1.contains("「Steve」的负责人") && cs.1.contains("张三"),
        "{}",
        cs.1
    );
    // setting the same again records nothing
    let v = ok(
        &r,
        "PUT",
        "/stewards/bot/steve",
        Some(json!({ "person_id": zhang })),
    )
    .await;
    assert!(v["undo"].is_null(), "{v}");

    // 张三's holdings
    let h = ok(&r, "GET", &format!("/people/{zhang}/holdings"), None).await;
    assert_eq!(h["responsible"][0]["object"]["object_type"], "bot");
    assert_eq!(h["responsible"][0]["role_label"], "负责人");

    // undo through the change record puts “我” back
    records::undo(&t.modules, &caller(WS, ME), &undo).expect("undone");
    let v = ok(&r, "GET", "/stewards/bot/steve", None).await;
    assert_eq!(owners(&v), vec!["Dev"]);

    // remove: the bot shows up as unowned; undo brings the owner back
    let v = ok(&r, "DELETE", "/stewards/bot/steve", None).await;
    assert!(owners(&v).is_empty());
    let u = ok(&r, "GET", "/stewards/unowned", None).await;
    let unowned: Vec<String> = u["objects"]
        .as_array()
        .expect("objects")
        .iter()
        .map(|o| {
            format!(
                "{} {}",
                o["object_type"].as_str().unwrap(),
                o["object_id"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(unowned, vec!["bot steve", "device dev_laptop"]);
    records::undo(
        &t.modules,
        &caller(WS, ME),
        v["undo"].as_str().expect("undo"),
    )
    .expect("undone");
    assert!(rows(&t).contains(&format!("bot steve {me} owner seed confirmed")));

    // a second role keeps the owner
    let v = ok(
        &r,
        "PUT",
        "/stewards/device/hub",
        Some(json!({ "person_id": zhang, "role": "maintainer" })),
    )
    .await;
    assert_eq!(owners(&v), vec!["Dev", "张三"]);
}

#[tokio::test]
async fn rest_errors() {
    let t = env();
    let r = app(&t);
    let (_, zhang) = setup(&r).await;
    let (s, b) = req(&r, "GET", "/stewards/bot/nope", None).await;
    assert_eq!((s, b), (404, json!({ "error": "没有这个 Bot" })));
    let (s, _) = req(&r, "GET", "/stewards/old/steve", None).await;
    assert_eq!(s, 400);
    // a deleted bot is gone
    let (s, _) = req(&r, "GET", "/stewards/bot/old", None).await;
    assert_eq!(s, 404);
    let (s, _) = req(
        &r,
        "PUT",
        "/stewards/bot/steve",
        Some(json!({ "person_id": "ct_nobody" })),
    )
    .await;
    assert_eq!(s, 404);
    let (s, _) = req(
        &r,
        "PUT",
        "/stewards/bot/steve",
        Some(json!({ "person_id": zhang, "role": "boss" })),
    )
    .await;
    assert_eq!(s, 400);
    // a bot cannot be responsible
    let bot = ok(
        &r,
        "POST",
        "/contacts",
        Some(json!({ "name": "告警小助手", "kind": "bot" })),
    )
    .await;
    let (s, b) = req(
        &r,
        "PUT",
        "/stewards/bot/steve",
        Some(json!({ "person_id": bot["id"] })),
    )
    .await;
    assert_eq!((s, b), (400, json!({ "error": "机器人不能做负责人" })));
}

#[tokio::test]
async fn merge_moves_rows_and_split_restores_them_delete_forgets() {
    let t = env();
    let r = app(&t);
    let (_, zhang) = setup(&r).await;
    let zhang2 = ok(
        &r,
        "POST",
        "/contacts",
        Some(json!({ "name": "张三（旧）" })),
    )
    .await["id"]
        .as_str()
        .expect("id")
        .to_string();
    ok(
        &r,
        "PUT",
        "/stewards/persona/per_s",
        Some(json!({ "person_id": zhang2, "replace": false })),
    )
    .await;
    ok(
        &r,
        "PUT",
        "/stewards/device/hub",
        Some(json!({ "person_id": zhang2, "replace": false })),
    )
    .await;
    ok(
        &r,
        "PUT",
        "/stewards/device/hub",
        Some(json!({ "person_id": zhang, "replace": false })),
    )
    .await;

    let m = ok(
        &r,
        "POST",
        &format!("/contacts/{zhang2}/merge"),
        Some(json!({ "into": zhang })),
    )
    .await;
    let rs = rows(&t);
    assert!(
        rs.contains(&format!("persona per_s {zhang} owner manual confirmed")),
        "{rs:?}"
    );
    assert!(!rs.iter().any(|x| x.contains(&zhang2)), "{rs:?}");
    let mg = m["merge_id"]
        .as_str()
        .or(m["id"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| fixture::merge_id(t.store()).expect("merge"));
    ok(&r, "POST", &format!("/merges/{mg}/split"), None).await;
    let rs = rows(&t);
    assert!(
        rs.contains(&format!("persona per_s {zhang2} owner manual confirmed")),
        "{rs:?}"
    );
    assert!(
        rs.contains(&format!("device hub {zhang2} owner manual confirmed")),
        "{rs:?}"
    );
    assert!(
        rs.contains(&format!("device hub {zhang} owner manual confirmed")),
        "{rs:?}"
    );

    ok(&r, "DELETE", &format!("/contacts/{zhang2}"), None).await;
    assert!(!rows(&t).iter().any(|x| x.contains(&zhang2)));
}

#[tokio::test]
async fn bots_seen_in_chat_cards_tools_and_chat_proposals() {
    let t = env();
    let r = app(&t);
    let (_, zhang) = setup(&r).await;
    fixture::seed_feishu_system(t.store()).unwrap();
    // another bot in a group: its own bot party, nobody's
    let got = t
        .store()
        .write(|tx| {
            identify(
                tx,
                WS,
                ME,
                "feishu",
                "cli_alarm",
                &Hints {
                    display_name: Some("告警小助手".into()),
                    kind: Some("bot".into()),
                    ..Hints::default()
                },
            )
        })
        .expect("identify");
    assert!(got.created && !got.is_ours && got.proposal.is_none());
    let bot = got.party_id.clone();
    let kind: String = fixture::contact_kind(t.store(), &bot).expect("kind");
    assert_eq!(kind, "bot");
    let u = ok(&r, "GET", "/stewards/unowned", None).await;
    assert!(u.to_string().contains("告警小助手"), "{u}");

    let card = |t: &TestEnv| {
        t.store()
            .read::<_, steve_store::StoreError>(|r| {
                let v = Viewer::bare(WS, ME);
                Ok(contacts::contact_cards(r, &v, std::slice::from_ref(&bot)).expect("cards"))
            })
            .expect("card")[0]
            .text
            .clone()
    };
    assert!(
        card(&t).starts_with("告警小助手（机器人；负责人未知"),
        "{}",
        card(&t)
    );

    // chat: “这是张三的机器人” → recorded at once (no card), one changeset to undo
    let out = tool(
        &t,
        "steve_steward_propose",
        json!({ "object": "告警小助手", "person": "张三", "basis": "群里说这是张三的机器人" }),
    )
    .expect("propose");
    assert_eq!(out, contacts::ownership_mcp::RECORDED);
    assert!(rows(&t).contains(&format!("party {bot} {zhang} owner chat confirmed")));
    let open: i64 = fixture::open_steward_decisions(t.store()).expect("decisions");
    assert_eq!(open, 0, "no confirm card");
    let again = tool(
        &t,
        "steve_steward_propose",
        json!({ "object": bot, "person": zhang }),
    )
    .expect("again");
    assert!(again.starts_with("Already recorded"), "{again}");
    assert!(card(&t).contains("负责人 张三"), "{}", card(&t));

    // whois: account → bot party → 负责人
    let w = tool(&t, "steve_whois", json!({ "query": "cli_alarm" })).expect("whois");
    assert!(
        w.contains("告警小助手")
            && w.contains("Identity of: 告警小助手 (a bot")
            && w.contains("负责人 (owner): 张三"),
        "{w}"
    );
    let w = tool(&t, "steve_whois", json!({ "query": "Mac mini" })).expect("whois");
    assert!(
        w.contains("设备「Mac mini」") && w.contains("负责人 (owner): Dev"),
        "{w}"
    );
    let w = tool(&t, "steve_whois", json!({ "query": "nothing-like-this" })).expect("whois");
    assert!(w.starts_with("No account"), "{w}");

    // holdings: 张三 is responsible for the bot; “我” for Steve's things
    let h = tool(&t, "steve_person_holdings", json!({ "person": "张三" })).expect("holdings");
    assert!(
        h.contains("Responsible for:") && h.contains("机器人「告警小助手」"),
        "{h}"
    );
    let h = tool(&t, "steve_person_holdings", json!({ "person": "我" })).expect("holdings");
    assert!(
        h.contains("Bot「Steve」") && h.contains("设备「Mac mini」"),
        "{h}"
    );
    let h = tool(
        &t,
        "steve_person_holdings",
        json!({ "person": "告警小助手" }),
    )
    .expect("holdings");
    assert!(h.contains("负责人: 张三"), "{h}");
    // contacts_find mentions it too
    let f = tool(&t, "steve_contacts_find", json!({ "query": "张三" })).expect("find");
    assert!(
        f.contains("Responsible for: 机器人「告警小助手」(负责人)"),
        "{f}"
    );

    // the user takes it back within 24 hours: the changeset undoes it
    let cs: String = fixture::latest_applied_changeset(t.store()).expect("changeset");
    records::undo(&t.modules, &me(), &cs).expect("undone");
    assert!(!rows(&t).iter().any(|x| x.contains(&bot)));

    // bad arguments
    let e = tool(
        &t,
        "steve_steward_propose",
        json!({ "object": "nothing", "person": "张三" }),
    )
    .unwrap_err();
    assert!(e.contains("Nothing matches"), "{e}");
    let e = tool(
        &t,
        "steve_steward_propose",
        json!({ "object": "Steve", "person": "告警小助手" }),
    )
    .unwrap_err();
    assert!(e.contains("Several match") || e.contains("is a bot"), "{e}");
    let e = tool(
        &t,
        "steve_steward_propose",
        json!({ "object": "steve", "person": "张三", "role": "boss" }),
    )
    .unwrap_err();
    assert!(e.contains("Invalid option"), "{e}");
}

#[tokio::test]
async fn low_confidence_steward_proposal_is_silent_and_high_confidence_applies_with_24h_undo() {
    let t = env();
    let r = app(&t);
    let (_, zhang) = setup(&r).await;

    let bot_info = t
        .store()
        .read::<_, steve_store::StoreError>(|c| {
            Ok(contacts::stewards::object_info(c, WS, "bot", "steve").expect("obj"))
        })
        .expect("read")
        .expect("bot");
    let zhang_party = t
        .store()
        .read::<_, steve_store::StoreError>(|c| {
            Ok(steve_store::Contacts::new(c).party(&zhang).expect("party"))
        })
        .expect("read")
        .expect("zhang");

    // Low-confidence propose: silently records status=proposed, decision_id=None, 0 decisions opened.
    let prop = t
        .store()
        .write(|tx| {
            contacts::stewards::propose(
                tx,
                WS,
                &bot_info,
                &zhang_party,
                "maintainer",
                "可能是张三维护",
                "steve",
                None,
            )
        })
        .expect("propose");
    assert!(matches!(prop, contacts::stewards::Proposed::Opened(_)));
    assert_eq!(
        fixture::open_steward_decisions(t.store()).expect("decisions"),
        0,
        "low-confidence steward proposal must open 0 decisions"
    );
    assert!(rows(&t).contains(&format!("bot steve {zhang} maintainer chat proposed")));

    // High-confidence apply_with_undo: confirms directly, 0 decisions opened, 24h undoable changeset.
    let applied = t
        .store()
        .write(|tx| {
            contacts::stewards::apply_with_undo(
                tx,
                WS,
                &bot_info,
                &zhang_party,
                "maintainer",
                "群里确认由张三维护",
                "steve",
                None,
            )
        })
        .expect("apply_with_undo");
    let cs_id = match applied {
        contacts::stewards::Proposed::Opened(id) => id,
        other => panic!("expected changeset id, got {other:?}"),
    };
    assert_eq!(
        fixture::open_steward_decisions(t.store()).expect("decisions"),
        0,
        "high-confidence steward assignment must open 0 decisions"
    );
    assert!(rows(&t).contains(&format!("bot steve {zhang} maintainer chat confirmed")));
    let cs = fixture::changeset_status_and_changes(t.store(), &cs_id).expect("changeset");
    assert_eq!(cs.0, "applied");
    let notices = steve_store::notify::list_recent(t.store(), WS, 20).expect("notices");
    assert!(
        notices
            .iter()
            .any(|n| n.kind == "steward" && n.text.contains(&cs_id)),
        "expected passive steward notification referencing {cs_id}, got {notices:?}"
    );

    // 24h undo restores the previous proposed row cleanly.
    records::undo(&t.modules, &me(), &cs_id).expect("undo");
    assert!(rows(&t).contains(&format!("bot steve {zhang} maintainer chat proposed")));
}

#[tokio::test]
async fn steward_events_track_object_ownership_changes() {
    let t = env();
    let r = app(&t);
    let alice = ok(&r, "POST", "/contacts", Some(json!({ "name": "Alice" }))).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let has_steward = |evs: &[steve_types::BusEvent], kind: &str, obj_id: &str| {
        evs.iter().any(|e| {
            matches!(
                e,
                steve_types::BusEvent::Domain(steve_types::DomainEvent::People(
                    steve_types::PeopleEvent::Steward { object_type, id, ws }
                )) if object_type == kind && id == obj_id && ws.as_str() == WS
            )
        })
    };

    t.take_events();
    ok(
        &r,
        "PUT",
        "/stewards/bot/steve",
        Some(json!({ "person_id": alice })),
    )
    .await;
    let put_evs = t.take_events();
    assert!(
        has_steward(&put_evs, "bot", "steve"),
        "PUT steward must emit PeopleEvent::Steward, got {put_evs:?}"
    );

    ok(&r, "DELETE", "/stewards/bot/steve", None).await;
    let del_evs = t.take_events();
    assert!(
        has_steward(&del_evs, "bot", "steve"),
        "DELETE steward must emit PeopleEvent::Steward, got {del_evs:?}"
    );
}

#[tokio::test]
async fn deleting_contact_emits_steward_events_for_cleared_objects() {
    use steve_store::{Steward, Stewards};

    let t = env();
    let r = app(&t);
    let alice = ok(&r, "POST", "/contacts", Some(json!({ "name": "Alice" }))).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let bob = ok(&r, "POST", "/contacts", Some(json!({ "name": "Bob" }))).await["id"]
        .as_str()
        .unwrap()
        .to_string();

    t.store()
        .write(|tx| {
            Stewards(tx).put(&Steward::new(WS, "bot", "steve", &alice, "owner", "manual"))?;
            Stewards(tx).put(&Steward::new(
                WS,
                "bot",
                "steve",
                &alice,
                "maintainer",
                "manual",
            ))?;
            Stewards(tx).put(&Steward::new(
                WS, "device", "dev_1", &alice, "owner", "manual",
            ))?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("seed stewards");

    let steward_evs = |evs: Vec<steve_types::BusEvent>| -> Vec<(String, String)> {
        evs.into_iter()
            .filter_map(|e| match e {
                steve_types::BusEvent::Domain(steve_types::DomainEvent::People(
                    steve_types::PeopleEvent::Steward {
                        object_type,
                        id,
                        ws,
                    },
                )) if ws.as_str() == WS => Some((object_type, id)),
                _ => None,
            })
            .collect()
    };

    t.take_events();
    ok(&r, "DELETE", &format!("/contacts/{alice}"), None).await;
    let alice_stewards = steward_evs(t.take_events());
    assert_eq!(
        alice_stewards,
        vec![
            ("bot".to_string(), "steve".to_string()),
            ("device".to_string(), "dev_1".to_string()),
        ],
        "deleting a contact must emit deduplicated steward events once per cleared object, got {alice_stewards:?}"
    );

    t.take_events();
    ok(&r, "DELETE", &format!("/contacts/{bob}"), None).await;
    let bob_stewards = steward_evs(t.take_events());
    assert!(
        bob_stewards.is_empty(),
        "deleting a contact with zero steward rows must emit 0 steward events, got {bob_stewards:?}"
    );
}
