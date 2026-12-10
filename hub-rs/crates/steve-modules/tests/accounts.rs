//! Slice A1 acceptance: the four identification paths (Feishu
//! union_id/open_id, the prefix rule excluding `noreply`, same name + same organization giving a
//! proposal), handle conflicts 409, accounts following a merge and coming back on split — plus the REST
//! branches, the contacts ports and the change operations. Tables from migration 5 (steve-store).

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use serde_json::{Value, json};
use steve_modules::accounts::connections::{
    AccountInfo, AuthKind, ConnCx, ConnectionProvider, ProviderError,
};
use steve_modules::accounts::{self, AccountHooks, ExtraHandle, Hints, Identified, identify};
use steve_modules::changes::{self, Origin, Plan, Prepared};
use steve_modules::contacts::{self, PartyHooks};
use steve_modules::testkit::{ME, OTHER, TestEnv, WS, WS2, call, caller};
use steve_modules::{ApiError, Caller};
use steve_store::testkit::modules::accounts as fixtures;
use steve_types::{
    AvatarRef, DecisionPrompt, DecisionStatus, MergePartyCard, MergeProposalReason,
    PartyMergePrompt,
};

struct TestGmailProvider;

#[async_trait]
impl ConnectionProvider for TestGmailProvider {
    fn id(&self) -> &str {
        "gmail"
    }
    fn system(&self) -> &str {
        "gmail"
    }
    fn name(&self) -> &str {
        "Gmail"
    }
    fn caps(&self) -> &[&'static str] {
        &["mail.read"]
    }
    fn auth(&self) -> AuthKind {
        AuthKind::Credential
    }
    async fn verify(&self, _cx: &ConnCx) -> Result<AccountInfo, ProviderError> {
        Err(ProviderError::Unsupported)
    }
}

fn env() -> TestEnv {
    TestEnv::new(accounts::register)
}

fn app(t: &TestEnv) -> Router {
    contacts::routes(accounts::ports())
        .merge(accounts::routes(
            t.connections_with(vec![Arc::new(TestGmailProvider)]),
        ))
        .with_state(t.modules.clone())
}

fn me() -> Caller {
    caller(WS, ME)
}

async fn req(
    r: &Router,
    who: &Caller,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    call(r, Some(who), method, path, body.as_ref()).await
}

async fn ok(r: &Router, method: &str, path: &str, body: Value) -> Value {
    let (s, b) = req(r, &me(), method, path, Some(body)).await;
    assert_eq!(s, 200, "{method} {path}: {b}");
    b
}

fn err(msg: &str) -> Value {
    json!({ "error": msg })
}

fn id(v: &Value) -> String {
    v["id"].as_str().expect("id").to_string()
}

fn account(t: &TestEnv, id: &str) -> steve_store::account_rows::Account {
    t.store()
        .read(|r| steve_store::Accounts(r).get(id))
        .unwrap()
        .unwrap()
}

fn party(t: &TestEnv, id: &str) -> steve_store::Party {
    t.store().read(|r| r.contacts().party(id)).unwrap().unwrap()
}

fn own_org(t: &TestEnv) -> String {
    t.store()
        .read(|r| r.contacts().own_org(WS))
        .unwrap()
        .unwrap()
        .id
}

fn works_at(t: &TestEnv, subject: &str, org: &str) -> usize {
    let source = steve_store::base::ObjRef::new("party", subject);
    t.store()
        .read(|r| steve_store::base::links::Links(r).from(WS, &source, Some("works_at")))
        .unwrap()
        .into_iter()
        .filter(|row| row.object_id == org && row.source == "infer")
        .count()
}

fn ident(t: &TestEnv, system: &str, handle: &str, hints: &Hints) -> Result<Identified, ApiError> {
    t.store()
        .write(|tx| identify(tx, WS, ME, system, handle, hints))
}

fn named(n: &str) -> Hints {
    Hints {
        display_name: Some(n.into()),
        ..Default::default()
    }
}

/// Acme (acme.com, acme.io) with Sarah Chen working there and owning sarah@acme.com.
struct Acme {
    org: String,
    sarah: String,
    sarah_mail: String,
}

async fn acme(r: &Router) -> Acme {
    let org = id(&ok(r, "POST", "/orgs", json!({ "name": "Acme", "kind": "customer", "domains": ["acme.com", "acme.io"], "aliases": ["Acme Inc."] })).await);
    let sarah = id(&ok(
        r,
        "POST",
        "/contacts",
        json!({ "name": "Sarah Chen", "aliases": ["Sarah"], "org_id": org, "title": "产品经理" }),
    )
    .await);
    let a = ok(r, "POST", "/accounts", json!({ "system_id": "mail", "party_id": sarah, "kind": "work_email", "handle": "sarah@acme.com" })).await;
    Acme {
        org,
        sarah,
        sarah_mail: id(&a),
    }
}

// ---------------------------------------------------------------- Step 1: exact handles

#[tokio::test]
async fn exact_handle_finds_the_owner_and_follows_merges() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    let got = ident(&t, "mail", "  Sarah@ACME.com ", &named("whoever")).unwrap();
    assert_eq!(
        got,
        Identified {
            account_id: a.sarah_mail.clone(),
            party_id: a.sarah.clone(),
            is_ours: false,
            created: false,
            proposal: None
        }
    );
    // a merged owner resolves to the contact it was merged into
    let tom = id(&ok(&r, "POST", "/contacts", json!({ "name": "Tom" })).await);
    fixtures::merge_marker(t.store(), &a.sarah, Some(&tom)).unwrap();
    let got = ident(&t, "gmail", "sarah@acme.com", &Hints::default()).unwrap();
    assert_eq!((got.party_id.as_str(), got.created), (tom.as_str(), false));
}

#[tokio::test]
async fn own_organization_accounts_are_ours() {
    let t = env();
    let r = app(&t);
    ok(&r, "GET", "/me/contact", Value::Null).await;
    let org: String = own_org(&t);
    ok(&r, "POST", "/accounts", json!({ "system_id": "feishu_app", "party_id": org, "kind": "app_bot", "handle": "cli_a5f", "display_name": "值班小运" })).await;
    let got = ident(&t, "feishu_app", "cli_a5f", &Hints::default()).unwrap();
    assert!(got.is_ours && !got.created);
    assert_eq!(got.party_id, org);
}

#[tokio::test]
async fn feishu_union_id_and_open_ids() {
    let t = env();
    let hints = Hints {
        display_name: Some("李雷".into()),
        extra: vec![ExtraHandle {
            handle: "ou_app1".into(),
            connection_id: Some("con_app1".into()),
        }],
        source_label: Some("Steve 开发群".into()),
        ..Default::default()
    };
    let first = ident(&t, "feishu", "on_union1", &hints).unwrap();
    assert!(first.created && !first.is_ours);
    let rows = t
        .store()
        .read(|r| steve_store::Accounts(r).handles_of(&first.account_id))
        .unwrap()
        .len();
    assert_eq!(rows, 2);
    let conn = t
        .store()
        .read(|r| steve_store::Accounts(r).handles_of(&first.account_id))
        .unwrap()
        .into_iter()
        .find(|(handle, _)| handle == "ou_app1")
        .unwrap()
        .1
        .unwrap();
    assert_eq!(conn, "con_app1");
    let primary = account(&t, &first.account_id).handle;
    assert_eq!(primary, "on_union1");

    // a message under that app carries only the open_id
    let again = ident(&t, "feishu", "ou_app1", &Hints::default()).unwrap();
    assert_eq!(
        (again.account_id.as_str(), again.created),
        (first.account_id.as_str(), false)
    );

    // another app of the same developer: same union_id, a new open_id is remembered with it
    let other_app = Hints {
        extra: vec![ExtraHandle {
            handle: "ou_app2".into(),
            connection_id: Some("con_app2".into()),
        }],
        ..Default::default()
    };
    let third = ident(&t, "feishu", "on_union1", &other_app).unwrap();
    assert_eq!(third.account_id, first.account_id);
    let via2 = ident(&t, "feishu", "ou_app2", &Hints::default()).unwrap();
    assert_eq!(via2.account_id, first.account_id);
    // only open_id known and it was seen before through the union_id → same account; nothing new
    let n: i64 = fixtures::account_count(t.store()).unwrap();
    assert_eq!(n, 1);
    let kind = party(&t, &first.party_id).contact_kind.unwrap();
    assert_eq!(kind, "unconfirmed");
    let label: String = account(&t, &first.account_id).source_label;
    assert_eq!(label, "Steve 开发群");
}

// ---------------------------------------------------------------- Step 2: the prefix rule

#[tokio::test]
async fn prefix_rule_attaches_same_local_part_in_the_same_org() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    let got = ident(&t, "mail", "sarah@acme.io", &named("S. Chen")).unwrap();
    assert!(got.created && got.proposal.is_none());
    assert_eq!(got.party_id, a.sarah);
    let acc = ok(
        &r,
        "GET",
        &format!("/accounts/{}", got.account_id),
        Value::Null,
    )
    .await;
    assert_eq!(acc["party"]["id"], json!(a.sarah));
    assert_eq!(acc["source"], "rule:email_prefix");
    assert_eq!(acc["source_label"], "邮箱前缀规则");
    assert_eq!(acc["confidence"], json!(0.9));
    assert_eq!(acc["verified"], true);
    assert_eq!(acc["kind"], "work_email");

    // same prefix under a domain of no organization: same_org_only keeps it apart
    let gmail = ident(&t, "mail", "sarah@gmail.com", &Hints::default()).unwrap();
    assert_ne!(gmail.party_id, a.sarah);
}

#[tokio::test]
async fn prefix_rule_excludes_public_prefixes_and_short_ones() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    ok(&r, "POST", "/accounts", json!({ "system_id": "mail", "party_id": a.sarah, "kind": "shared_mailbox", "handle": "noreply@acme.com" })).await;
    ok(&r, "POST", "/accounts", json!({ "system_id": "mail", "party_id": a.sarah, "kind": "work_email", "handle": "sc@acme.com" })).await;
    let n = ident(&t, "mail", "noreply@acme.io", &Hints::default()).unwrap();
    assert_ne!(n.party_id, a.sarah, "noreply is excluded");
    let s = ident(&t, "mail", "sc@acme.io", &Hints::default()).unwrap();
    assert_ne!(s.party_id, a.sarah, "shorter than min_len 3");
    // new unconfirmed contacts at Acme (the domain's organization)
    let works = works_at(&t, &n.party_id, &a.org);
    assert_eq!(works, 1);
}

#[tokio::test]
async fn prefix_rule_follows_its_settings() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    let rules = ok(&r, "GET", "/match-rules", Value::Null).await;
    assert_eq!(rules.as_array().unwrap().len(), 1);
    let rule = &rules[0];
    assert_eq!(rule["kind"], "email_prefix");
    assert_eq!(rule["family"], "email");
    assert_eq!(rule["enabled"], true);
    assert_eq!(
        rule["config"],
        json!({ "same_org_only": true, "exclude": ["admin", "info", "noreply", "support", "hello"], "min_len": 3 })
    );
    let rid = id(rule);

    // off: nothing is attached by prefix
    let b = ok(
        &r,
        "PATCH",
        &format!("/match-rules/{rid}"),
        json!({ "enabled": false }),
    )
    .await;
    assert_eq!(b["enabled"], false);
    let off = ident(&t, "mail", "sarah@acme.io", &Hints::default()).unwrap();
    assert_ne!(off.party_id, a.sarah);

    // on again, across organizations, and “sarah” excluded
    let b = ok(
        &r,
        "PATCH",
        &format!("/match-rules/{rid}"),
        json!({ "enabled": true, "config": { "same_org_only": false, "exclude": [" Sarah "] } }),
    )
    .await;
    assert_eq!(b["config"]["exclude"], json!(["sarah"]));
    assert_eq!(b["config"]["min_len"], 3);
    let ex = ident(&t, "mail", "sarah@gmail.com", &Hints::default()).unwrap();
    assert_ne!(ex.party_id, a.sarah);
    ok(
        &r,
        "PATCH",
        &format!("/match-rules/{rid}"),
        json!({ "config": { "exclude": [] } }),
    )
    .await;
    let cross = ident(&t, "mail", "sarah@outlook.com", &Hints::default()).unwrap();
    // three owners have a “sarah@” mailbox by now (Sarah and the contacts behind sarah@acme.io, sarah@gmail.com): ambiguous
    assert_ne!(cross.party_id, a.sarah);

    // validation and ownership
    let (s, e) = req(
        &r,
        &me(),
        "PATCH",
        &format!("/match-rules/{rid}"),
        Some(json!({ "config": { "min_len": 11 } })),
    )
    .await;
    assert_eq!((s, e), (400, err("参数不对：config.min_len")));
    let many: Vec<String> = (0..51).map(|i| format!("p{i}")).collect();
    let (s, _) = req(
        &r,
        &me(),
        "PATCH",
        &format!("/match-rules/{rid}"),
        Some(json!({ "config": { "exclude": many } })),
    )
    .await;
    assert_eq!(s, 400);
    let (s, e) = req(
        &r,
        &caller(WS2, ME),
        "PATCH",
        &format!("/match-rules/{rid}"),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!((s, e), (404, err("没有这个规则")));
}

#[tokio::test]
async fn prefix_rule_with_unique_owner_across_two_domains() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    // another person with the same local part at another organization does not interfere
    let globex = id(&ok(
        &r,
        "POST",
        "/orgs",
        json!({ "name": "Globex", "domains": ["globex.io"] }),
    )
    .await);
    let other = id(&ok(
        &r,
        "POST",
        "/contacts",
        json!({ "name": "Sarah Lee", "org_id": globex }),
    )
    .await);
    ok(&r, "POST", "/accounts", json!({ "system_id": "mail", "party_id": other, "kind": "work_email", "handle": "sarah@globex.io" })).await;
    let got = ident(&t, "outlook", "SARAH@acme.io", &Hints::default()).unwrap();
    assert_eq!(got.party_id, a.sarah);
}

// ---------------------------------------------------------------- Step 3: proposals

#[tokio::test]
async fn same_name_and_signature_org_gives_a_proposal() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    let hints = Hints {
        display_name: Some("Sarah Chen".into()),
        signature_org: Some("Acme".into()),
        source_label: Some("邮件 · 10-29".into()),
        ..Default::default()
    };
    let got = ident(&t, "mail", "sarah.c.design@gmail.com", &hints).unwrap();
    assert!(got.created);
    assert_ne!(got.party_id, a.sarah, "never merged silently");
    let mp = got.proposal.clone().expect("proposal");

    let proposal = fixtures::proposal(t.store(), &mp).unwrap();
    let (from, into, reason, conf, status, dec) = (
        proposal.from_id,
        proposal.into_id,
        proposal.reason,
        proposal.confidence,
        proposal.status,
        proposal.decision.unwrap(),
    );
    assert_eq!(
        (from.as_str(), into.as_str()),
        (got.party_id.as_str(), a.sarah.as_str())
    );
    let expected_reason = MergeProposalReason::SignatureSameOrg {
        display_name: "Sarah Chen".into(),
        signature_org: "Acme".into(),
        contact_name: "Sarah Chen".into(),
    };
    assert_eq!(reason, expected_reason);
    assert_eq!((conf, status.as_str()), (0.6, "open"));

    let d = t
        .store()
        .read(|r| steve_store::DecisionRows(r).get(&dec))
        .unwrap()
        .unwrap();
    assert_eq!(d.kind, "propose");
    assert_eq!(d.subject_type, "party_merge");
    assert_eq!(d.subject_id, mp);
    assert!(d.question.is_empty(), "expected empty raw question");
    assert!(
        d.draft.is_empty(),
        "party_merge must not stuff reason JSON into draft"
    );
    assert_eq!(
        d.question_template,
        Some(DecisionPrompt::PartyMerge(Box::new(PartyMergePrompt {
            handle: "sarah.c.design@gmail.com".into(),
            into_name: "Sarah Chen".into(),
            reason: expected_reason,
            from: MergePartyCard {
                party_id: got.party_id.clone(),
                name: "Sarah Chen".into(),
                org: None,
                dept: None,
                title: None,
                email: Some("sarah.c.design@gmail.com".into()),
                handle: Some("sarah.c.design@gmail.com".into()),
                system_name: Some("邮件".into()),
                handle_opaque: false,
                avatar: AvatarRef::default(),
            },
            into: MergePartyCard {
                party_id: a.sarah.clone(),
                name: "Sarah Chen".into(),
                org: Some("Acme".into()),
                dept: None,
                title: Some("产品经理".into()),
                email: Some("sarah@acme.com".into()),
                handle: Some("sarah@acme.com".into()),
                system_name: Some("邮件".into()),
                handle_opaque: false,
                avatar: AvatarRef::default(),
            },
        })))
    );
    assert_eq!(d.options, vec!["merge".to_string(), "not_same".to_string()]);
    assert_eq!(d.status, steve_types::DecisionStatus::Open);
    assert!(d.item_id.is_none());

    // Low-risk merge proposals fold out of the "待我决定" Decide tier (zero Decide cards).
    let open_views = t
        .store()
        .read(|r| steve_store::views::Views::decision_views(r).open())
        .unwrap();
    let view = open_views
        .iter()
        .find(|v| v.id.as_str() == dec)
        .expect("decision view");
    assert_eq!(view.tier, steve_types::DecisionTier::Folded);
    assert_eq!(view.folded, Some(steve_types::FoldReason::LowPriority));
    assert_eq!(
        open_views
            .iter()
            .filter(|v| v.tier == steve_types::DecisionTier::Decide)
            .count(),
        0
    );

    // the new contact is unconfirmed; the account is not verified yet
    let p = party(&t, &got.party_id).contact_kind.unwrap();
    assert_eq!(p, "unconfirmed");
    let acc = ok(
        &r,
        "GET",
        &format!("/accounts/{}", got.account_id),
        Value::Null,
    )
    .await;
    assert_eq!(acc["verified"], false);
    assert_eq!(acc["confidence"], json!(0.6));
    assert_eq!(acc["source_label"], "邮件 · 10-29");
    assert_eq!(acc["kind"], "personal");

    // seen again: the same account, no second proposal
    let again = ident(&t, "mail", "sarah.c.design@gmail.com", &hints).unwrap();
    assert_eq!((again.created, again.proposal), (false, None));
    let n: i64 = fixtures::proposal_count(t.store()).unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn same_name_by_alias_and_domain_org() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    // the prefix differs, the domain is Acme's, the display name is an alias
    let got = ident(&t, "mail", "s.chen@acme.io", &named("sarah")).unwrap();
    assert!(got.proposal.is_some());
    let reason = fixtures::proposal(t.store(), got.proposal.as_deref().unwrap())
        .unwrap()
        .reason;
    assert_eq!(
        reason,
        MergeProposalReason::SameNameSameOrg {
            display_name: "sarah".into(),
            org_name: "Acme".into(),
            contact_name: "Sarah Chen".into(),
        }
    );
    let into: String = fixtures::proposal(t.store(), got.proposal.as_deref().unwrap())
        .unwrap()
        .into_id;
    assert_eq!(into, a.sarah);
}

#[tokio::test]
async fn same_name_without_same_org_is_no_clue() {
    let t = env();
    let r = app(&t);
    acme(&r).await;
    // same name, signature names another organization
    let hints = Hints {
        display_name: Some("Sarah Chen".into()),
        signature_org: Some("Initech".into()),
        ..Default::default()
    };
    let got = ident(&t, "mail", "sc.design@gmail.com", &hints).unwrap();
    assert!(got.proposal.is_none());
    // a one-character name is no clue either
    let one = ident(&t, "mail", "x@acme.io", &named("S")).unwrap();
    assert!(one.proposal.is_none());
    let n: i64 = fixtures::proposal_count(t.store()).unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn unknown_handle_creates_an_unconfirmed_contact() {
    let t = env();
    let r = app(&t);
    let globex = id(&ok(
        &r,
        "POST",
        "/orgs",
        json!({ "name": "Globex", "domains": ["globex.io"] }),
    )
    .await);
    t.take_events();
    let got = ident(&t, "mail", "Hank@Globex.io", &named("Hank Scorpio")).unwrap();
    assert!(got.created && got.proposal.is_none() && !got.is_ours);
    let raw = party(&t, &got.party_id);
    let (name, kind, vis) = (raw.name, raw.contact_kind.unwrap(), raw.visibility.code());
    assert_eq!(
        (name.as_str(), kind.as_str(), vis.as_str()),
        ("Hank Scorpio", "unconfirmed", "workspace")
    );
    let works = works_at(&t, &got.party_id, &globex);
    assert_eq!(works, 1);
    let acc = ok(
        &r,
        "GET",
        &format!("/accounts/{}", got.account_id),
        Value::Null,
    )
    .await;
    assert_eq!(acc["handle"], "hank@globex.io");
    assert_eq!(acc["display_name"], "Hank Scorpio");
    assert_eq!(acc["kind"], "work_email");
    assert_eq!(acc["source"], "identify");
    assert_eq!(acc["verified"], true);
    // unconfirmed contacts stay out of the default list, show up under kind=unconfirmed
    let list = ok(&r, "GET", "/contacts?kind=unconfirmed", Value::Null).await;
    assert_eq!(list[0]["id"], json!(got.party_id));
    assert_eq!(list[0]["accounts"], 1);
    let evs = t.take_events();
    assert!(evs.contains(&steve_types::BusEvent::Domain(
        steve_types::DomainEvent::People(steve_types::PeopleEvent::Account {
            id: {
                let value: String = got.account_id.clone();
                steve_types::AccountId::from(value)
            },
            ws: {
                let value: String = WS.into();
                steve_types::WorkspaceId::from(value)
            }
        })
    )));
    assert!(evs.contains(&steve_types::BusEvent::Domain(
        steve_types::DomainEvent::People(steve_types::PeopleEvent::Party {
            id: {
                let value: String = got.party_id.clone();
                steve_types::PartyId::from(value)
            },
            ws: {
                let value: String = WS.into();
                steve_types::WorkspaceId::from(value)
            }
        })
    )));

    // no display name, no organization: named after the handle, no job
    let bare = ident(&t, "github", "Octocat", &Hints::default()).unwrap();
    let name = party(&t, &bare.party_id).name;
    assert_eq!(name, "octocat");
    let jobs = t
        .store()
        .read(|r| {
            steve_store::base::links::Links(r).from(
                WS,
                &steve_store::base::ObjRef::new("party", &bare.party_id),
                None,
            )
        })
        .unwrap()
        .len();
    assert_eq!(jobs, 0);
}

#[tokio::test]
async fn identify_rejects_unknown_systems_and_empty_handles() {
    let t = env();
    assert_eq!(
        ident(&t, "nope", "x", &Hints::default()),
        Err(ApiError::not_found("系统"))
    );
    assert_eq!(
        ident(&t, "mail", "not-an-email", &Hints::default()),
        Err(ApiError::invalid("handle"))
    );
    assert_eq!(
        ident(&t, "phone", "abc", &Hints::default()),
        Err(ApiError::invalid("handle"))
    );
}

// ---------------------------------------------------------------- REST: accounts

#[tokio::test]
async fn record_list_and_get_accounts() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    t.take_events();
    let mine = ok(&r, "POST", "/accounts", json!({ "system_id": "aws", "kind": "root", "handle": " 123456789012 ", "display_name": "AWS 主账号" })).await;
    assert_eq!(
        mine["system"],
        json!({ "id": "aws", "name": "AWS", "kind": "cloud" })
    );
    assert_eq!(mine["party"]["is_me"], true);
    assert_eq!(mine["party"]["type"], "contact");
    assert_eq!(mine["handle"], "123456789012");
    assert_eq!(mine["display_name"], "AWS 主账号");
    assert_eq!(mine["source_label"], "你填的");
    assert_eq!(mine["verified"], true);
    assert_eq!(mine["connection"], Value::Null);
    assert_eq!(mine["vault_items"], json!([]));
    assert_eq!(mine["revision"], 1);
    let evs = t.take_events();
    assert!(evs.contains(&steve_types::BusEvent::Domain(
        steve_types::DomainEvent::People(steve_types::PeopleEvent::Account {
            id: {
                let value: String = id(&mine);
                steve_types::AccountId::from(value)
            },
            ws: {
                let value: String = WS.into();
                steve_types::WorkspaceId::from(value)
            }
        })
    )));

    let org: String = own_org(&t);
    let bot = ok(&r, "POST", "/accounts", json!({ "system_id": "feishu_app", "party_id": org, "kind": "app_bot", "handle": "cli_b81" })).await;
    assert_eq!(bot["display_name"], "cli_b81", "falls back to the handle");

    let ids = |v: &Value| v.as_array().unwrap().iter().map(id).collect::<Vec<_>>();
    assert_eq!(
        ids(&ok(&r, "GET", "/accounts?scope=mine", Value::Null).await),
        vec![id(&mine)]
    );
    assert_eq!(
        ids(&ok(&r, "GET", "/accounts?scope=company", Value::Null).await),
        vec![id(&bot)]
    );
    assert_eq!(
        ids(&ok(&r, "GET", "/accounts?scope=others", Value::Null).await),
        vec![a.sarah_mail.clone()]
    );
    assert_eq!(
        ids(&ok(
            &r,
            "GET",
            &format!("/accounts?party={}", a.sarah),
            Value::Null
        )
        .await),
        vec![a.sarah_mail.clone()]
    );
    assert_eq!(
        ids(&ok(&r, "GET", "/accounts?party=me&system=aws", Value::Null).await),
        vec![id(&mine)]
    );
    assert_eq!(
        ids(&ok(&r, "GET", "/accounts?system=mail", Value::Null).await),
        vec![a.sarah_mail.clone()]
    );
    assert_eq!(
        ok(&r, "GET", "/accounts", Value::Null)
            .await
            .as_array()
            .unwrap()
            .len(),
        3
    );

    let (s, e) = req(&r, &me(), "GET", "/accounts?scope=all", None).await;
    assert_eq!((s, e), (400, err("参数不对：scope")));
    let (s, e) = req(&r, &me(), "GET", "/accounts?party=ct_nope", None).await;
    assert_eq!((s, e), (404, err("没有这个联系人")));
    let (s, e) = req(
        &r,
        &me(),
        "GET",
        &format!("/accounts?party={}", a.org),
        None,
    )
    .await;
    assert_eq!(s, 200, "{e}");

    // another workspace sees none of it
    let w2 = caller(WS2, ME);
    let (s, e) = req(&r, &w2, "GET", &format!("/accounts/{}", a.sarah_mail), None).await;
    assert_eq!((s, e), (404, err("没有这个账号")));
    let (s, b) = req(&r, &w2, "GET", "/accounts", None).await;
    assert_eq!((s, b), (200, json!([])));
    let (s, e) = req(
        &r,
        &w2,
        "GET",
        &format!("/accounts?party={}", a.sarah),
        None,
    )
    .await;
    assert_eq!((s, e), (404, err("没有这个联系人")));
}

#[tokio::test]
async fn single_user_reads_accounts_of_private_contacts() {
    let t = env();
    let r = app(&t);
    let other = caller(WS, OTHER);
    let (_, p) = req(
        &r,
        &other,
        "POST",
        "/contacts",
        Some(json!({ "name": "秘密", "visibility": "private" })),
    )
    .await;
    let (s, a) = req(&r, &other, "POST", "/accounts", Some(json!({ "system_id": "phone", "party_id": id(&p), "kind": "phone", "handle": "+86 138 0000 0000" }))).await;
    assert_eq!(s, 200, "{a}");
    assert_eq!(a["handle"], "+86 138 0000 0000");
    let (s, got) = req(&r, &me(), "GET", &format!("/accounts/{}", id(&a)), None).await;
    assert_eq!(s, 200, "{got}");
    assert_eq!(got["id"], a["id"]);
    let list = ok(&r, "GET", "/accounts", Value::Null).await;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == a["id"])
    );
    let scoped = ok(
        &r,
        "GET",
        &format!("/accounts?party={}", id(&p)),
        Value::Null,
    )
    .await;
    assert!(
        scoped
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == a["id"])
    );
    let (s, changed) = req(
        &r,
        &me(),
        "PATCH",
        &format!("/accounts/{}", id(&a)),
        Some(json!({"display_name": "可读取的私人联系人账号"})),
    )
    .await;
    assert_eq!(s, 200, "{changed}");
    assert_eq!(changed["display_name"], "可读取的私人联系人账号");
    assert_eq!(changed["party"]["id"], p["id"]);
    let added = ok(&r, "POST", "/accounts", json!({"system_id": "phone", "party_id": id(&p), "kind": "phone", "handle": "+86 139 0000 0000"})).await;
    assert_eq!(added["party"]["id"], p["id"]);
    for account in [&a, &added] {
        let (s, _) = req(
            &r,
            &caller(WS2, ME),
            "GET",
            &format!("/accounts/{}", id(account)),
            None,
        )
        .await;
        assert_eq!(s, 404);
    }
    let (s, removed) = req(
        &r,
        &me(),
        "DELETE",
        &format!("/accounts/{}", id(&added)),
        None,
    )
    .await;
    assert_eq!(s, 200, "{removed}");
}

#[tokio::test]
async fn handle_conflicts_are_409() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    for h in ["sarah@acme.com", " SARAH@acme.COM", "sa rah@acme.com"] {
        let (s, e) = req(
            &r,
            &me(),
            "POST",
            "/accounts",
            Some(json!({ "system_id": "mail", "kind": "personal", "handle": h })),
        )
        .await;
        assert_eq!(
            (s, e),
            (409, err("这个账号已经记在「Sarah Chen」名下")),
            "{h}"
        );
    }
    // the family is shared: Gmail and the generic mail system are the same mailbox
    let (s, _) = req(
        &r,
        &me(),
        "POST",
        "/accounts",
        Some(json!({ "system_id": "gmail", "kind": "personal", "handle": "sarah@acme.com" })),
    )
    .await;
    assert_eq!(s, 409);
    // another family is another handle
    let (s, b) = req(
        &r,
        &me(),
        "POST",
        "/accounts",
        Some(json!({ "system_id": "github", "kind": "personal", "handle": "sarah@acme.com" })),
    )
    .await;
    assert_eq!(s, 200, "{b}");
    let n: i64 = t
        .store()
        .read::<_, steve_store::StoreError>(|r| {
            Ok(steve_store::Accounts(r).of_party(WS, &a.sarah)?.len() as i64)
        })
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn record_validation() {
    let t = env();
    let r = app(&t);
    let cases = [
        (
            json!({ "system_id": "mail", "kind": "x", "handle": "a@b.c" }),
            400,
            err("参数不对：kind"),
        ),
        (
            json!({ "system_id": "mail", "kind": "personal", "handle": "  " }),
            400,
            err("参数不对：handle"),
        ),
        (
            json!({ "system_id": "mail", "kind": "personal", "handle": "x".repeat(201) }),
            400,
            err("参数不对：handle"),
        ),
        (
            json!({ "system_id": "mail", "kind": "personal", "handle": "no-at" }),
            400,
            err("参数不对：handle"),
        ),
        (
            json!({ "system_id": "nope", "kind": "personal", "handle": "a" }),
            404,
            err("没有这个系统"),
        ),
        (
            json!({ "system_id": "mail", "party_id": "ct_nope", "kind": "personal", "handle": "a@b.c" }),
            404,
            err("没有这个联系人"),
        ),
        (
            json!({ "kind": "personal", "handle": "a@b.c" }),
            400,
            err("参数不对：system_id"),
        ),
    ];
    for (body, status, e) in cases {
        let (s, b) = req(&r, &me(), "POST", "/accounts", Some(body.clone())).await;
        assert_eq!((s, b), (status, e), "{body}");
    }
    let (s, _) = call(&r, None, "GET", "/accounts", None).await;
    assert_eq!(s, 401);
}

#[tokio::test]
async fn cards_keep_only_the_last_four_digits() {
    let t = env();
    let r = app(&t);
    let card = ok(&r, "POST", "/accounts", json!({ "system_id": "bank", "kind": "bank_card", "handle": "6225 8812 3456 4821", "display_name": "招商银行信用卡" })).await;
    assert_eq!(card["handle"], "•••• 4821");
    let a = fixtures::sole_handle(t.store()).unwrap();
    let (h, d) = (a.0, a.1);
    assert_eq!((h.as_str(), d.as_str()), ("card:4821:bank", "•••• 4821"));
    // The full card number (in any formatting) and its non-last-4 digit runs must never appear
    // anywhere in the database (accounts, handles, audit, revisions). Check 8+ digit runs and
    // spaced/hyphenated pairs rather than an isolated 4-digit fragment that can collide with
    // generated IDs or timestamps.
    let dump = fixtures::account_storage_text(t.store()).unwrap();
    for forbidden in [
        "6225881234564821",
        "6225 8812 3456 4821",
        "6225-8812-3456-4821",
        "62258812",
        "88123456",
        "34564821",
        "6225 8812",
        "8812 3456",
        "3456 4821",
    ] {
        assert!(
            !dump.contains(forbidden),
            "card number fragment {forbidden:?} leaked into account storage dump: {dump}"
        );
    }
    let (s, _) = req(
        &r,
        &me(),
        "POST",
        "/accounts",
        Some(json!({ "system_id": "bank", "kind": "bank_card", "handle": "123" })),
    )
    .await;
    assert_eq!(s, 400);
    let (s, e) = req(
        &r,
        &me(),
        "POST",
        "/accounts",
        Some(json!({ "system_id": "bank", "kind": "bank_card", "handle": "0000 4821" })),
    )
    .await;
    assert_eq!((s, e), (409, err("这个账号已经记在「Dev」名下")));
}

#[tokio::test]
async fn systems_are_seeded() {
    let t = env();
    let r = app(&t);
    let s = ok(&r, "GET", "/systems", Value::Null).await;
    let ids: Vec<&str> = s
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "steve",
            "mail",
            "gmail",
            "outlook",
            "icloud",
            "feishu",
            "feishu_app",
            "slack",
            "gcal",
            "github",
            "aws",
            "phone",
            "bank",
            "feishu_tenant"
        ]
    );
    let gcal = &s[8];
    assert_eq!(gcal["kind"], "calendar");
    assert_eq!(gcal["family"], "email");
    assert_eq!(gcal["plugin"], "builtin:gcal");
    assert_eq!(gcal["builtin"], true);
    // a workspace's own system shows after the built-in ones
    fixtures::workspace_jira(t.store()).unwrap();
    let s = ok(&r, "GET", "/systems", Value::Null).await;
    assert_eq!(s.as_array().unwrap().last().unwrap()["id"], "jira");
    let (_, b) = req(&r, &caller(WS2, ME), "GET", "/systems", None).await;
    assert_eq!(b.as_array().unwrap().len(), 14);
}

#[tokio::test]
async fn patch_moves_and_verifies() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    let got = ident(
        &t,
        "mail",
        "sarah.c.design@gmail.com",
        &Hints {
            display_name: Some("Sarah Chen".into()),
            signature_org: Some("Acme".into()),
            ..Default::default()
        },
    )
    .unwrap();
    t.take_events();
    let b = ok(
        &r,
        "PATCH",
        &format!("/accounts/{}", got.account_id),
        json!({ "party_id": a.sarah }),
    )
    .await;
    assert_eq!(b["party"]["id"], json!(a.sarah));
    assert_eq!(b["verified"], true);
    assert_eq!(b["confidence"], json!(1.0));
    assert_eq!(b["revision"], 2);
    let (action, detail) = fixtures::last_audit(t.store(), Some(&got.account_id)).unwrap();
    assert_eq!(action, "account.move");
    assert_eq!(
        serde_json::from_str::<Value>(&detail).unwrap(),
        json!({ "from": got.party_id, "to": a.sarah })
    );
    let patch: String = fixtures::account_revision(t.store(), &got.account_id).unwrap();
    let patch: Value = serde_json::from_str(&patch).unwrap();
    assert_eq!(patch["before"]["party_id"], json!(got.party_id));
    assert_eq!(patch["after"]["party_id"], json!(a.sarah));
    let evs = t.take_events();
    assert!(evs.contains(&steve_types::BusEvent::Domain(
        steve_types::DomainEvent::People(steve_types::PeopleEvent::Party {
            id: {
                let value: String = a.sarah.clone();
                steve_types::PartyId::from(value)
            },
            ws: {
                let value: String = WS.into();
                steve_types::WorkspaceId::from(value)
            }
        })
    )));
    assert!(evs.contains(&steve_types::BusEvent::Domain(
        steve_types::DomainEvent::People(steve_types::PeopleEvent::Party {
            id: {
                let value: String = got.party_id.clone();
                steve_types::PartyId::from(value)
            },
            ws: {
                let value: String = WS.into();
                steve_types::WorkspaceId::from(value)
            }
        })
    )));

    let b = ok(
        &r,
        "PATCH",
        &format!("/accounts/{}", got.account_id),
        json!({ "display_name": "Sarah 的私人邮箱", "kind": "personal" }),
    )
    .await;
    assert_eq!(
        (b["display_name"].clone(), b["revision"].clone()),
        (json!("Sarah 的私人邮箱"), json!(3))
    );
    let action: String = fixtures::last_audit(t.store(), None).unwrap().0;
    assert_eq!(action, "account.update");
    // nothing changed: no new revision
    let b = ok(
        &r,
        "PATCH",
        &format!("/accounts/{}", got.account_id),
        json!({ "kind": "personal" }),
    )
    .await;
    assert_eq!(b["revision"], 3);

    let (s, e) = req(
        &r,
        &me(),
        "PATCH",
        &format!("/accounts/{}", got.account_id),
        Some(json!({ "verified": false })),
    )
    .await;
    assert_eq!((s, e), (400, err("参数不对：verified")));
    let (s, e) = req(
        &r,
        &me(),
        "PATCH",
        &format!("/accounts/{}", got.account_id),
        Some(json!({ "kind": "boss" })),
    )
    .await;
    assert_eq!((s, e), (400, err("参数不对：kind")));
    let (s, e) = req(
        &r,
        &me(),
        "PATCH",
        &format!("/accounts/{}", got.account_id),
        Some(json!({ "party_id": "org_nope" })),
    )
    .await;
    assert_eq!((s, e), (404, err("没有这个联系人")));
    let (s, e) = req(
        &r,
        &caller(WS2, ME),
        "PATCH",
        &format!("/accounts/{}", got.account_id),
        Some(json!({ "kind": "other" })),
    )
    .await;
    assert_eq!((s, e), (404, err("没有这个账号")));
}

#[tokio::test]
async fn connected_accounts_stay_with_us() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    let mine = ok(
        &r,
        "POST",
        "/accounts",
        json!({ "system_id": "gmail", "kind": "personal", "handle": "dev@example.test" }),
    )
    .await;
    fixtures::gmail_connection(t.store(), &id(&mine), true).unwrap();
    let got = ok(&r, "GET", &format!("/accounts/{}", id(&mine)), Value::Null).await;
    assert_eq!(
        got["connection"],
        json!({
            "id": "con_1",
            "status": "ok",
            "caps": ["mail.read"],
            "last_sync": null,
            "adapter": "gmail",
            "identity": "account",
        })
    );
    let (s, e) = req(
        &r,
        &me(),
        "PATCH",
        &format!("/accounts/{}", id(&mine)),
        Some(json!({ "party_id": a.sarah })),
    )
    .await;
    assert_eq!(
        (s, e),
        (400, err("已接入 Steve 的账号只能属于你、本公司或团队"))
    );
    let (s, e) = req(
        &r,
        &me(),
        "DELETE",
        &format!("/accounts/{}", id(&mine)),
        None,
    )
    .await;
    assert_eq!((s, e), (409, err("先断开 Steve 的接入")));
    let n: i64 = fixtures::account_count(t.store()).unwrap();
    assert_eq!(n, 2);
}

/// A shared and a personal vault with an item each linked to `account`, plus the system vault.
fn vault_items(t: &TestEnv, account: &str) {
    fixtures::linked_vault_items(t.store(), account).unwrap();
}

#[tokio::test]
async fn delete_unlinks_vault_items() {
    let t = env();
    let r = app(&t);
    let acc = ok(
        &r,
        "POST",
        "/accounts",
        json!({ "system_id": "aws", "kind": "root", "handle": "123456789012" }),
    )
    .await;
    vault_items(&t, &id(&acc));
    let got = ok(&r, "GET", &format!("/accounts/{}", id(&acc)), Value::Null).await;
    assert_eq!(
        got["vault_items"],
        json!([{ "id": "vi_s", "title": "AWS 登录" }]),
        "only items the caller may see"
    );
    let (s, b) = req(
        &r,
        &me(),
        "DELETE",
        &format!("/accounts/{}", id(&acc)),
        None,
    )
    .await;
    assert_eq!((s, b), (200, json!({ "ok": true })));
    let linked: i64 = fixtures::vault_item_count(t.store(), true).unwrap();
    let items: i64 = fixtures::vault_item_count(t.store(), false).unwrap();
    let handles: i64 = fixtures::handle_count(t.store()).unwrap();
    assert_eq!((linked, items, handles), (0, 3, 0));
    let (s, e) = req(&r, &me(), "GET", &format!("/accounts/{}", id(&acc)), None).await;
    assert_eq!((s, e), (404, err("没有这个账号")));
    let action: String = fixtures::last_audit(t.store(), None).unwrap().0;
    assert_eq!(action, "account.delete");
}

// ---------------------------------------------------------------- contacts ports

#[tokio::test]
async fn contacts_count_and_search_accounts() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    ok(&r, "POST", "/accounts", json!({ "system_id": "github", "party_id": a.sarah, "kind": "personal", "handle": "SarahC" })).await;
    let list = ok(&r, "GET", "/contacts", Value::Null).await;
    let sarah = list
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == json!(a.sarah))
        .unwrap();
    assert_eq!(sarah["accounts"], 2);
    let found = ok(&r, "GET", "/contacts?q=ACME.COM", Value::Null).await;
    assert_eq!(
        found.as_array().unwrap().iter().map(id).collect::<Vec<_>>(),
        vec![a.sarah.clone()]
    );
    let found = ok(&r, "GET", "/contacts?q=sarahc", Value::Null).await;
    assert_eq!(found[0]["id"], json!(a.sarah));
    // `_` in a query is literal
    assert_eq!(
        ok(&r, "GET", "/contacts?q=sarah_acme", Value::Null).await,
        json!([])
    );
}

#[tokio::test]
async fn deleting_a_contact_deletes_its_accounts() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    vault_items(&t, &a.sarah_mail);
    t.take_events();
    let (s, b) = req(&r, &me(), "DELETE", &format!("/contacts/{}", a.sarah), None).await;
    assert_eq!((s, b), (200, json!({ "ok": true })));
    let n: i64 = fixtures::account_count(t.store()).unwrap();
    let h: i64 = fixtures::handle_count(t.store()).unwrap();
    let linked: i64 = fixtures::vault_item_count(t.store(), true).unwrap();
    assert_eq!((n, h, linked), (0, 0, 0));
    assert!(t.take_events().contains(&steve_types::BusEvent::Domain(
        steve_types::DomainEvent::People(steve_types::PeopleEvent::Account {
            id: {
                let value: String = a.sarah_mail.clone();
                steve_types::AccountId::from(value)
            },
            ws: {
                let value: String = WS.into();
                steve_types::WorkspaceId::from(value)
            }
        })
    )));
    // the handle is free again
    ok(
        &r,
        "POST",
        "/accounts",
        json!({ "system_id": "mail", "kind": "personal", "handle": "sarah@acme.com" }),
    )
    .await;
}

#[tokio::test]
async fn deleting_a_contact_with_a_connected_account_rolls_back() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    fixtures::gmail_connection(t.store(), &a.sarah_mail, false).unwrap();
    let (s, e) = req(&r, &me(), "DELETE", &format!("/contacts/{}", a.sarah), None).await;
    assert_eq!((s, e), (409, err("先断开 Steve 的接入")));
    let st = party(&t, &a.sarah).status;
    assert_eq!(st, "active");
}

#[tokio::test]
async fn accounts_follow_a_merge_and_come_back_on_split() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    let got = ident(
        &t,
        "mail",
        "sarah.c.design@gmail.com",
        &Hints {
            display_name: Some("Sarah Chen".into()),
            signature_org: Some("Acme".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let extra = ok(&r, "POST", "/accounts", json!({ "system_id": "phone", "party_id": got.party_id, "kind": "phone", "handle": "+1 415 555 0123" })).await;
    let hooks = AccountHooks;
    assert_eq!(hooks.name(), "vault");
    t.take_events();

    let moved = t
        .store()
        .write(|tx| {
            hooks.on_merge(
                tx,
                &steve_modules::contacts::MergeContext {
                    ws: WS,
                    merge_id: "mg_test",
                    from: &got.party_id,
                    into: &a.sarah,
                    actor: ME,
                    origin: contacts::MergeOrigin::Confirmed,
                    now: 1,
                },
            )
        })
        .unwrap();
    assert_eq!(moved, json!({ "accounts": [got.account_id, id(&extra)] }));
    let on_sarah = ok(
        &r,
        "GET",
        &format!("/accounts?party={}", a.sarah),
        Value::Null,
    )
    .await;
    assert_eq!(on_sarah.as_array().unwrap().len(), 3);
    assert!(t.take_events().contains(&steve_types::BusEvent::Domain(
        steve_types::DomainEvent::People(steve_types::PeopleEvent::Account {
            id: {
                let value: String = got.account_id.clone();
                steve_types::AccountId::from(value)
            },
            ws: {
                let value: String = WS.into();
                steve_types::WorkspaceId::from(value)
            }
        })
    )));
    // what the merge record will hold under moved.hooks.vault
    fixtures::merge_marker(t.store(), &got.party_id, Some(&a.sarah)).unwrap();
    let again = ident(&t, "mail", "sarah.c.design@gmail.com", &Hints::default()).unwrap();
    assert_eq!(again.party_id, a.sarah);

    // one account moved by hand since the merge stays where you put it
    let tom = id(&ok(&r, "POST", "/contacts", json!({ "name": "Tom" })).await);
    ok(
        &r,
        "PATCH",
        &format!("/accounts/{}", id(&extra)),
        json!({ "party_id": tom }),
    )
    .await;
    fixtures::merge_marker(t.store(), &got.party_id, None).unwrap();
    t.store()
        .write(|tx| {
            hooks.on_split(
                tx,
                &steve_modules::contacts::SplitContext {
                    ws: WS,
                    merge_id: "mg_test",
                    from: &got.party_id,
                    into: &a.sarah,
                    actor: ME,
                    now: 2,
                },
                &moved,
            )
        })
        .unwrap();
    let back = ok(
        &r,
        "GET",
        &format!("/accounts?party={}", got.party_id),
        Value::Null,
    )
    .await;
    assert_eq!(
        back.as_array().unwrap().iter().map(id).collect::<Vec<_>>(),
        vec![got.account_id.clone()]
    );
    let on_sarah = ok(
        &r,
        "GET",
        &format!("/accounts?party={}", a.sarah),
        Value::Null,
    )
    .await;
    assert_eq!(
        on_sarah
            .as_array()
            .unwrap()
            .iter()
            .map(id)
            .collect::<Vec<_>>(),
        vec![a.sarah_mail.clone()]
    );
    let on_tom = ok(&r, "GET", &format!("/accounts?party={tom}"), Value::Null).await;
    assert_eq!(on_tom[0]["id"], json!(id(&extra)));
    // an empty or foreign `moved` does nothing
    t.store()
        .write(|tx| {
            hooks.on_split(
                tx,
                &steve_modules::contacts::SplitContext {
                    ws: WS,
                    merge_id: "mg_test",
                    from: &got.party_id,
                    into: &a.sarah,
                    actor: ME,
                    now: 3,
                },
                &Value::Null,
            )
        })
        .unwrap();
}

// ---------------------------------------------------------------- change operations

fn prepared() -> Prepared {
    Prepared {
        target_id: None,
        revision: None,
        title: "测试".into(),
        href: "#/contacts".into(),
        subject: "test".into(),
        fields: Vec::new(),
        ops: Vec::new(),
        free_text: None,
        context: Value::Null,
    }
}

fn plan(t: &TestEnv, ops: Vec<Value>) -> String {
    changes::store_plan(
        &t.modules,
        &me(),
        "contact",
        &prepared(),
        Plan {
            ops,
            changes: Vec::new(),
        },
        Origin::default(),
    )
    .unwrap()
    .id
}

#[tokio::test]
async fn account_add_applies_and_undoes() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    let cs = plan(
        &t,
        vec![
            json!({ "op": "account.add", "party": a.sarah, "system": "phone", "handle": "+1 (415) 555-0123" }),
        ],
    );
    let res = changes::apply(&t.modules, &me(), &cs).unwrap();
    assert_eq!(res["ok"], true);
    let mut rows = fixtures::phone_accounts(t.store()).unwrap();
    assert_eq!(rows.len(), 1);
    let (handle, kind, source, label) = rows.pop().unwrap();
    assert_eq!(
        (
            handle.as_str(),
            kind.as_str(),
            source.as_str(),
            label.as_str()
        ),
        ("+14155550123", "phone", "chat", "你说的")
    );
    changes::undo(&t.modules, &me(), &cs).unwrap();
    let n: i64 = fixtures::phone_accounts(t.store()).unwrap().len() as i64;
    assert_eq!(n, 0);

    // a taken handle refuses the whole changeset
    let cs = plan(
        &t,
        vec![
            json!({ "op": "account.add", "party": a.sarah, "system": "mail", "handle": "sarah@acme.com" }),
        ],
    );
    let e = changes::apply(&t.modules, &me(), &cs).unwrap_err();
    assert_eq!(e, ApiError::conflict("这个账号已经记在「Sarah Chen」名下"));
    let cs = plan(
        &t,
        vec![
            json!({ "op": "account.add", "party": "ct_nope", "system": "mail", "handle": "x@y.z" }),
        ],
    );
    assert_eq!(
        changes::apply(&t.modules, &me(), &cs).unwrap_err(),
        ApiError::not_found("联系人")
    );
}

#[tokio::test]
async fn account_patch_applies_and_undoes() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    let tom = id(&ok(&r, "POST", "/contacts", json!({ "name": "Tom" })).await);
    let cs = plan(
        &t,
        vec![
            json!({ "op": "account.patch", "id": a.sarah_mail, "owner": tom, "display_name": "共用邮箱" }),
        ],
    );
    changes::apply(&t.modules, &me(), &cs).unwrap();
    let acc = ok(
        &r,
        "GET",
        &format!("/accounts/{}", a.sarah_mail),
        Value::Null,
    )
    .await;
    assert_eq!(
        (acc["party"]["id"].clone(), acc["display_name"].clone()),
        (json!(tom), json!("共用邮箱"))
    );
    changes::undo(&t.modules, &me(), &cs).unwrap();
    let acc = ok(
        &r,
        "GET",
        &format!("/accounts/{}", a.sarah_mail),
        Value::Null,
    )
    .await;
    assert_eq!(acc["party"]["id"], json!(a.sarah));
    assert_eq!(acc["display_name"], "sarah@acme.com");
    assert_eq!(acc["revision"], 3);
    let cs = plan(
        &t,
        vec![json!({ "op": "account.patch", "id": "acc_nope", "kind": "other" })],
    );
    assert_eq!(
        changes::apply(&t.modules, &me(), &cs).unwrap_err(),
        ApiError::not_found("账号")
    );
}

#[tokio::test]
async fn plugin_accounts_resolve_real_platform_and_hide_opaque_handles_in_labels_holdings_and_pending()
 {
    let t = env();
    let r = app(&t);
    let me_id = id(&ok(&r, "GET", "/me/contact", Value::Null).await);
    ok(
        &r,
        "PATCH",
        &format!("/contacts/{me_id}"),
        json!({ "name": "张明" }),
    )
    .await;
    let colleague = id(&ok(&r, "POST", "/contacts", json!({ "name": "李四" })).await);

    let (feishu_native, openlark_acc, connector_acc, colleague_ext, space_ext, unresolved_ext) = t
        .store()
        .write(|w| {
            steve_store::Systems(w).upsert_declared("ext_ws", "其他聊天工具", "ext_ws", 1)?;
            let mut accs = steve_store::Accounts(w);
            let feishu_native = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "feishu".into(),
                    family: "feishu_user".into(),
                    party_id: me_id.clone(),
                    kind: "personal".into(),
                    handle: "on_57d81faa093cd4bd01372f0f4cb0c665".into(),
                    handle_display: "on_57d81faa093cd4bd01372f0f4cb0c665".into(),
                    display_name: String::new(),
                    verified: true,
                    confidence: 1.0,
                    source: "sync".into(),
                    source_label: "飞书通讯录".into(),
                },
            )?;
            accs.add_handle(
                WS,
                "feishu_user",
                "ou_082e2586aa11",
                &feishu_native.id,
                Some("con_bot"),
            )?;

            let openlark_acc = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: me_id.clone(),
                    kind: "personal".into(),
                    handle: "lark-1:id:7308551234".into(),
                    handle_display: "lark-1:id:7308551234".into(),
                    display_name: "张明".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: "你接入".into(),
                },
            )?;
            let connector_acc = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: me_id.clone(),
                    kind: "personal".into(),
                    handle: "lark-conn-1:id:7308551234".into(),
                    handle_display: "lark-conn-1:id:7308551234".into(),
                    display_name: "张明".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: "你接入".into(),
                },
            )?;
            let colleague_ext = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: colleague.clone(),
                    kind: "personal".into(),
                    handle: "lark-1:id:888888".into(),
                    handle_display: "lark-1:id:888888".into(),
                    display_name: "李四".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "identify".into(),
                    source_label: "群聊".into(),
                },
            )?;
            // Disconnected account with no matching live connection realm, only space_members -> space_identities
            let space_ext = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: colleague.clone(),
                    kind: "personal".into(),
                    handle: "old-realm:id:777777".into(),
                    handle_display: "old-realm:id:777777".into(),
                    display_name: String::new(),
                    verified: true,
                    confidence: 1.0,
                    source: "identify".into(),
                    source_label: "历史群".into(),
                },
            )?;
            // Truly unresolved ext_ws account (no platform declared anywhere)
            let unresolved_ext = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: colleague.clone(),
                    kind: "personal".into(),
                    handle: "custom-1:id:555".into(),
                    handle_display: "custom-1:id:555".into(),
                    display_name: "Custom".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "identify".into(),
                    source_label: String::new(),
                },
            )?;

            let mut conns = steve_store::Connections(w);
            conns.insert(&steve_store::ConnRow {
                id: "con_openlark".into(),
                workspace_id: WS.into(),
                account_id: openlark_acc.id.clone(),
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: vec![],
                caps: vec!["msg.receive".into(), "msg.send_as_user".into()],
                disabled_caps: vec![],
                credential_item: None,
                status: "ok".into(),
                health: Default::default(),
                config: json!({
                    "platform": "feishu",
                    "realm": "lark-1",
                    "identity": "self",
                    "plugin_id": "openlark",
                    "tenant_name": "星火科技",
                }),
                last_sync: Some(100),
                created_by: ME.into(),
                revision: 1,
                created: 1,
                updated: 1,
            })?;
            conns.insert(&steve_store::ConnRow {
                id: "con_connector".into(),
                workspace_id: WS.into(),
                account_id: connector_acc.id.clone(),
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: vec![],
                caps: vec!["cal.read".into()],
                disabled_caps: vec![],
                credential_item: None,
                status: "ok".into(),
                health: Default::default(),
                config: json!({
                    "platform": "feishu",
                    "realm": "lark-conn-1",
                    "identity": "self",
                    "plugin_id": "openlark-connector",
                }),
                last_sync: Some(100),
                created_by: ME.into(),
                revision: 1,
                created: 2,
                updated: 2,
            })?;

            steve_store::Stewards(w).put(&steve_store::Steward::new(
                WS,
                "connection",
                "con_openlark",
                &me_id,
                "owner",
                "connect",
            ))?;

            steve_store::channel_spaces::registration::create(
                w,
                &steve_store::channel_spaces::registration::Space {
                    ws: WS,
                    system: "ext_ws",
                    connection: "con_openlark",
                    kind: "group",
                    external: "oc_history_room",
                    name: "历史群",
                    member_count: 2,
                    bot_count: None,
                    membership_verified_conn: None,
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("feishu"),
                    now: 10,
                },
            )?;
            let space_id = steve_store::channel_spaces::rows::by_chat(w, WS, "oc_history_room")?
                .into_iter()
                .next()
                .expect("space row")
                .id;
            steve_store::channel_spaces::members::add(
                w,
                WS,
                &space_id,
                &space_ext.id,
                "member",
                10,
            )?;

            // Unconfirmed nameless user seen on lark-1
            identify(w, WS, ME, "ext_ws", "lark-1:id:999999", &Hints::default())?;

            Ok::<_, ApiError>((
                feishu_native.id,
                openlark_acc.id,
                connector_acc.id,
                colleague_ext.id,
                space_ext.id,
                unresolved_ext.id,
            ))
        })
        .unwrap();

    // 1. Owner accounts: all three Feishu accounts resolve to feishu with readable labels and handles
    let mine = ok(&r, "GET", "/accounts?party=me", Value::Null).await;
    let mine = mine.as_array().unwrap();
    assert_eq!(mine.len(), 3);
    for a in mine {
        assert_eq!(a["system"]["id"], "feishu", "{a}");
        assert_eq!(a["system"]["name"], "飞书", "{a}");
        assert_eq!(a["handle_opaque"], true, "{a}");
        assert_eq!(a["label"], "张明", "{a}");
    }
    let native = mine.iter().find(|a| a["id"] == feishu_native).unwrap();
    assert_eq!(native["handles"].as_array().unwrap().len(), 2);
    assert_eq!(native["handles"][1]["handle"], "ou_082e2586aa11");
    assert_eq!(native["handles"][1]["connection_id"], "con_bot");

    let openlark = mine.iter().find(|a| a["id"] == openlark_acc).unwrap();
    assert_eq!(openlark["connection"]["identity"], "self");
    assert_eq!(openlark["connection"]["plugin_id"], "openlark");
    assert_eq!(openlark["connection"]["tenant_name"], "星火科技");

    let connector = mine.iter().find(|a| a["id"] == connector_acc).unwrap();
    assert_eq!(connector["connection"]["plugin_id"], "openlark-connector");

    // 2. System filter matches resolved platform, leaving only truly unresolved accounts under ext_ws
    let feishu_list = ok(&r, "GET", "/accounts?system=feishu", Value::Null).await;
    let feishu_ids: Vec<&str> = feishu_list
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    for expected in [
        feishu_native.as_str(),
        openlark_acc.as_str(),
        connector_acc.as_str(),
        colleague_ext.as_str(),
        space_ext.as_str(),
    ] {
        assert!(
            feishu_ids.contains(&expected),
            "missing {expected} in {feishu_ids:?}"
        );
    }
    assert!(!feishu_ids.contains(&unresolved_ext.as_str()));

    let ext_only = ok(&r, "GET", "/accounts?system=ext_ws", Value::Null).await;
    let ext_ids: Vec<&str> = ext_only
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(ext_ids, vec![unresolved_ext.as_str()]);

    // 3. Holdings: accounts grouped under feishu and responsible connection detail hides raw handle/ext_ws
    let h = ok(&r, "GET", "/people/me/holdings", Value::Null).await;
    let groups = h["accounts"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{h}");
    assert_eq!(groups[0]["system_id"], "feishu");
    assert_eq!(groups[0]["system"], "飞书");
    assert_eq!(groups[0]["accounts"].as_array().unwrap().len(), 3);
    assert!(
        groups[0]["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["opaque"] == true && a["label"] == "张明")
    );

    let conn_holding = h["responsible"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["object"]["object_id"] == "con_openlark")
        .expect("connection holding");
    assert_eq!(conn_holding["object"]["name"], "张明");
    assert_eq!(conn_holding["object"]["detail"], "飞书");

    // 4. Pending unconfirmed ext_ws user: resolved as 飞书 and marked nameless (no raw lark-1:id: label)
    let pending = ok(&r, "GET", "/merges", Value::Null).await;
    let unconfirmed = pending["unconfirmed"].as_array().unwrap();
    let unknown = unconfirmed
        .iter()
        .find(|u| u["account"]["handle"] == "lark-1:id:999999")
        .expect("unconfirmed ext_ws user");
    assert_eq!(unknown["nameless"], true);
    assert_eq!(unknown["label"], "未知飞书用户");
    assert_eq!(unknown["account"]["system"], "feishu");
    assert_eq!(unknown["account"]["system_name"], "飞书");
    assert_eq!(unknown["account"]["opaque"], true);
}

#[tokio::test]
async fn opaque_suffix_and_fallback_party_names_never_leak_and_platform_filter_is_scoped() {
    let t = env();
    let r = app(&t);
    let me = ok(&r, "GET", "/me/contact", Value::Null).await;
    let me_id = id(&me);
    let confirmed = id(&ok(&r, "POST", "/contacts", json!({ "name": "王五" })).await);

    let (
        tail_party,
        tail_acc,
        slack_party,
        slack_acc,
        short_party,
        short_acc,
        sibling_ext_acc,
        shared_realm_acc,
        github_acc,
    ) = t
        .store()
        .write(|w| {
            steve_store::Systems(w).upsert_declared("ext_ws", "其他聊天工具", "ext_ws", 1)?;
            let mut contacts = steve_store::Contacts::new(w);
            let unconfirmed_party = |name: &str| {
                let mut p = steve_modules::contacts::repo::NewParty::new("contact", name, ME);
                p.contact_kind = Some("unconfirmed".into());
                p
            };
            let tail_party = contacts.insert(WS, &unconfirmed_party("7308551234"))?.id;
            let slack_party = contacts.insert(WS, &unconfirmed_party("U0123ABCD"))?.id;
            let short_party = contacts.insert(WS, &unconfirmed_party("cli_b81"))?.id;

            let mut accs = steve_store::Accounts(w);
            // Active lark-1 connection (ok) so lark-1 resolves to feishu
            let owner_lark = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: me_id.clone(),
                    kind: "personal".into(),
                    handle: "lark-1:id:100".into(),
                    handle_display: "lark-1:id:100".into(),
                    display_name: "主人".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: "你接入".into(),
                },
            )?;
            // 1) ext_ws account whose display_name & party.name are the :value tail ("7308551234")
            let tail_acc = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: tail_party.clone(),
                    kind: "personal".into(),
                    handle: "lark-1:id:7308551234".into(),
                    handle_display: "lark-1:id:7308551234".into(),
                    display_name: "7308551234".into(),
                    verified: false,
                    confidence: 1.0,
                    source: "identify".into(),
                    source_label: "群聊".into(),
                },
            )?;
            // 2) Non-prefixed Slack opaque ID ("U0123ABCD") as party.name + sibling ext_ws account
            let slack_acc = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "slack".into(),
                    family: "slack_user".into(),
                    party_id: slack_party.clone(),
                    kind: "personal".into(),
                    handle: "U0123ABCD".into(),
                    handle_display: "U0123ABCD".into(),
                    display_name: String::new(),
                    verified: false,
                    confidence: 1.0,
                    source: "identify".into(),
                    source_label: "Slack".into(),
                },
            )?;
            let sibling_ext_acc = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: slack_party.clone(),
                    kind: "personal".into(),
                    handle: "lark-1:id:888999".into(),
                    handle_display: "lark-1:id:888999".into(),
                    display_name: String::new(),
                    verified: false,
                    confidence: 1.0,
                    source: "identify".into(),
                    source_label: "群聊".into(),
                },
            )?;
            // 3) Short-suffix secondary handle ("cli_b81") stored in display_name & party.name
            let short_acc = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "feishu".into(),
                    family: "feishu_user".into(),
                    party_id: short_party.clone(),
                    kind: "personal".into(),
                    handle: "on_57d81faa093cd4bd".into(),
                    handle_display: "on_57d81faa093cd4bd".into(),
                    display_name: "cli_b81".into(),
                    verified: false,
                    confidence: 1.0,
                    source: "identify".into(),
                    source_label: "飞书".into(),
                },
            )?;
            accs.add_handle(WS, "feishu_app", "cli_b81", &short_acc.id, None)?;

            // 4) Shared realm collision: revoked connection (earlier ID) vs active ok connection
            let revoked_host = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: me_id.clone(),
                    kind: "personal".into(),
                    handle: "shared-realm:id:1".into(),
                    handle_display: "shared-realm:id:1".into(),
                    display_name: "旧连接".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let ok_host = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: me_id.clone(),
                    kind: "personal".into(),
                    handle: "shared-realm:id:2".into(),
                    handle_display: "shared-realm:id:2".into(),
                    display_name: "新连接".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let shared_realm_acc = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: confirmed.clone(),
                    kind: "personal".into(),
                    handle: "shared-realm:id:42".into(),
                    handle_display: "shared-realm:id:42".into(),
                    display_name: "王五".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "identify".into(),
                    source_label: String::new(),
                },
            )?;

            // 5) Unrelated non-opaque account for SQL system filter verification
            let github_acc = accs.insert(
                WS,
                &steve_store::account_rows::NewAccount {
                    system_id: "github".into(),
                    family: "github_user".into(),
                    party_id: me_id.clone(),
                    kind: "personal".into(),
                    handle: "octocat".into(),
                    handle_display: "octocat".into(),
                    display_name: "GitHub 主号".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "me".into(),
                    source_label: "你填的".into(),
                },
            )?;

            let mut conns = steve_store::Connections(w);
            conns.insert(&steve_store::ConnRow {
                id: "con_lark".into(),
                workspace_id: WS.into(),
                account_id: owner_lark.id.clone(),
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: vec![],
                caps: vec!["msg.receive".into()],
                disabled_caps: vec![],
                credential_item: None,
                status: "ok".into(),
                health: Default::default(),
                config: json!({ "platform": "feishu", "realm": "lark-1" }),
                last_sync: Some(10),
                created_by: ME.into(),
                revision: 1,
                created: 1,
                updated: 1,
            })?;
            // Lexicographically earlier ID is revoked (slack), later ID is ok (feishu)
            conns.insert(&steve_store::ConnRow {
                id: "con_a_revoked".into(),
                workspace_id: WS.into(),
                account_id: revoked_host.id.clone(),
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: vec![],
                caps: vec![],
                disabled_caps: vec![],
                credential_item: None,
                status: "revoked".into(),
                health: Default::default(),
                config: json!({ "platform": "slack", "realm": "shared-realm" }),
                last_sync: None,
                created_by: ME.into(),
                revision: 1,
                created: 1,
                updated: 1,
            })?;
            conns.insert(&steve_store::ConnRow {
                id: "con_z_active".into(),
                workspace_id: WS.into(),
                account_id: ok_host.id.clone(),
                adapter: "ext_ws".into(),
                auth: "credential".into(),
                granted_scopes: vec![],
                caps: vec!["msg.receive".into()],
                disabled_caps: vec![],
                credential_item: None,
                status: "ok".into(),
                health: Default::default(),
                config: json!({ "platform": "feishu", "realm": "shared-realm" }),
                last_sync: Some(20),
                created_by: ME.into(),
                revision: 1,
                created: 2,
                updated: 2,
            })?;

            // Merge proposal from short_party (whose party.name is secondary handle "cli_b81")
            steve_store::MergeProposals(w).insert(&steve_store::NewMergeProposal {
                id: "mp_short",
                workspace: WS,
                from: &short_party,
                into: &confirmed,
                account: &short_acc.id,
                reason: &MergeProposalReason::ExternalHandleMatch {
                    name: "Confirmed".into(),
                },
                confidence: 0.7,
            })?;

            Ok::<_, ApiError>((
                tail_party,
                tail_acc.id,
                slack_party,
                slack_acc.id,
                short_party,
                short_acc.id,
                sibling_ext_acc.id,
                shared_realm_acc.id,
                github_acc.id,
            ))
        })
        .unwrap();

    // GET /accounts: none of the raw tails / non-prefixed IDs / short secondary handles leak into label
    let all = ok(&r, "GET", "/accounts", Value::Null).await;
    let find_acc = |acc_id: &str| {
        all.as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == acc_id)
            .cloned()
            .unwrap_or_else(|| panic!("missing account {acc_id}"))
    };
    assert_eq!(
        find_acc(&tail_acc)["label"],
        "",
        "must not leak :value tail"
    );
    assert_eq!(
        find_acc(&slack_acc)["label"],
        "",
        "must not leak raw Slack ID"
    );
    assert_eq!(
        find_acc(&short_acc)["label"],
        "",
        "must not leak short secondary handle"
    );
    assert_eq!(
        find_acc(&sibling_ext_acc)["label"],
        "",
        "must not leak sibling opaque party_name"
    );
    assert_eq!(
        find_acc(&shared_realm_acc)["system"]["id"],
        "feishu",
        "non-revoked connection must beat revoked connection on realm collision"
    );
    assert_eq!(find_acc(&github_acc)["label"], "GitHub 主号");

    // GET /accounts?system= filters strictly by resolved platform and excludes unrelated systems
    let feishu_ids: Vec<String> = ok(&r, "GET", "/accounts?system=feishu", Value::Null)
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect();
    assert!(feishu_ids.contains(&tail_acc));
    assert!(feishu_ids.contains(&short_acc));
    assert!(feishu_ids.contains(&shared_realm_acc));
    assert!(!feishu_ids.contains(&slack_acc));
    assert!(!feishu_ids.contains(&github_acc));

    let gh_ids: Vec<String> = ok(&r, "GET", "/accounts?system=github", Value::Null)
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(gh_ids, vec![github_acc.clone()]);

    // GET /people/:id/holdings: label stays empty for tail and short secondary handle accounts
    for (party_id, acc_id) in [(&tail_party, &tail_acc), (&short_party, &short_acc)] {
        let h = ok(
            &r,
            "GET",
            &format!("/people/{party_id}/holdings"),
            Value::Null,
        )
        .await;
        let found = h["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["accounts"].as_array().unwrap())
            .find(|a| a["id"] == acc_id.as_str())
            .expect("account in holdings");
        assert_eq!(found["opaque"], true);
        assert_eq!(found["label"], "", "holdings label must not leak raw ID");
    }

    // GET /merges: unconfirmed AND proposals both suppress tail / raw / secondary handles
    let merges = ok(&r, "GET", "/merges", Value::Null).await;
    let unconfirmed = merges["unconfirmed"].as_array().unwrap();
    for (party_id, forbidden) in [
        (&tail_party, "7308551234"),
        (&slack_party, "U0123ABCD"),
        (&short_party, "cli_b81"),
    ] {
        let row = unconfirmed
            .iter()
            .find(|u| u["id"] == party_id.as_str())
            .unwrap_or_else(|| panic!("missing unconfirmed {party_id}"));
        assert_eq!(row["nameless"], true, "{row}");
        assert_ne!(row["label"], forbidden, "{row}");
    }
    let proposal = merges["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "mp_short")
        .expect("merge proposal");
    assert_eq!(proposal["from_label"], "未知飞书用户");
    assert_eq!(proposal["from_card"]["system_name"], "飞书");
    assert_eq!(proposal["from_card"]["handle_opaque"], true);
    assert!(proposal.get("from_nameless").is_none());
    assert!(proposal.get("account").is_none());
}

#[tokio::test]
async fn account_connection_out_converges_caps_and_hides_uninstalled_adapter_caps() {
    struct ConvergingProvider;

    #[async_trait]
    impl ConnectionProvider for ConvergingProvider {
        fn id(&self) -> &str {
            "gmail"
        }
        fn system(&self) -> &str {
            "gmail"
        }
        fn name(&self) -> &str {
            "Gmail"
        }
        fn caps(&self) -> &[&'static str] {
            &["mail.read", "cal.read"]
        }
        fn default_caps_for(&self, available: &[String], _config: &Value) -> Vec<String> {
            available
                .iter()
                .filter(|c| c.as_str() == "cal.read")
                .cloned()
                .collect()
        }
        fn auth(&self) -> AuthKind {
            AuthKind::Credential
        }
        async fn verify(&self, _cx: &ConnCx) -> Result<AccountInfo, ProviderError> {
            Err(ProviderError::Unsupported)
        }
    }

    let t = env();
    let r = contacts::routes(accounts::ports())
        .merge(accounts::routes(
            t.connections_with(vec![Arc::new(ConvergingProvider)]),
        ))
        .with_state(t.modules.clone());
    let mine = ok(
        &r,
        "POST",
        "/accounts",
        json!({ "system_id": "gmail", "kind": "personal", "handle": "conv@example.test" }),
    )
    .await;
    let acc_id = id(&mine);
    fixtures::gmail_connection(t.store(), &acc_id, true).unwrap();

    // Inject stale unavailable cap alongside `mail.read`, without disabling default `cal.read`.
    t.store()
        .write(|w| {
            let mut row = steve_store::Connections(w)
                .get("con_1")?
                .expect("connection exists");
            row.caps = vec!["mail.read".into(), "stale.legacy".into()];
            row.disabled_caps = Vec::new();
            steve_store::Connections(w).update(&row, steve_store::now())
        })
        .unwrap();

    let got = ok(&r, "GET", &format!("/accounts/{acc_id}"), Value::Null).await;
    assert_eq!(got["connection"]["caps"], json!(["mail.read", "cal.read"]));
    let listed = ok(&r, "GET", "/accounts?scope=mine", Value::Null).await;
    let listed_acc = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == acc_id)
        .expect("account in list");
    assert_eq!(
        listed_acc["connection"]["caps"],
        json!(["mail.read", "cal.read"])
    );

    // Explicitly disabling `cal.read` suppresses the default on both detail and list.
    t.store()
        .write(|w| {
            let mut row = steve_store::Connections(w)
                .get("con_1")?
                .expect("connection exists");
            row.disabled_caps = vec!["cal.read".into()];
            steve_store::Connections(w).update(&row, steve_store::now())
        })
        .unwrap();
    let got_off = ok(&r, "GET", &format!("/accounts/{acc_id}"), Value::Null).await;
    assert_eq!(got_off["connection"]["caps"], json!(["mail.read"]));

    // Uninstalled adapter reports `[]` without touching stored rows.
    let uninstalled = contacts::routes(accounts::ports())
        .merge(accounts::routes(t.connections()))
        .with_state(t.modules.clone());
    let got_uninstalled = ok(
        &uninstalled,
        "GET",
        &format!("/accounts/{acc_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(got_uninstalled["connection"]["caps"], json!([]));
}

#[tokio::test]
async fn touch_sync_emits_no_connection_events() {
    let t = env();
    let r = app(&t);
    let mine = ok(
        &r,
        "POST",
        "/accounts",
        json!({ "system_id": "mail", "kind": "work_email", "handle": "sync@acme.com" }),
    )
    .await;
    let acc_id = id(&mine);
    fixtures::gmail_connection(t.store(), &acc_id, true).unwrap();
    let conns = t.connections();
    t.take_events();

    conns.touch_sync(WS, "con_1").unwrap();
    let row = t
        .store()
        .read(|r| steve_store::Connections(r).get("con_1"))
        .unwrap()
        .expect("connection exists");
    assert!(row.last_sync.is_some());

    let evs = t.take_events();
    assert!(
        !evs.iter().any(|e| matches!(
            e,
            steve_types::BusEvent::Domain(steve_types::DomainEvent::Channels(
                steve_types::ChannelsEvent::Connection { .. }
            ))
        )),
        "touch_sync is data-plane bookkeeping and must emit 0 Connection events, got {evs:?}"
    );
}

#[tokio::test]
async fn account_config_events_follow_explicit_mutations_not_background_enrichment() {
    let t = env();
    let r = app(&t);
    let has_account = |evs: &[steve_types::BusEvent], acc_id: &str| {
        evs.iter().any(|e| {
            matches!(
                e,
                steve_types::BusEvent::Domain(steve_types::DomainEvent::People(
                    steve_types::PeopleEvent::Account { id, .. }
                )) if id.as_str() == acc_id
            )
        })
    };
    let count_account_config = |evs: &[steve_types::BusEvent]| {
        evs.iter()
            .filter(|e| {
                matches!(
                    e,
                    steve_types::BusEvent::Domain(steve_types::DomainEvent::People(
                        steve_types::PeopleEvent::AccountConfig { .. }
                    ))
                )
            })
            .count()
    };

    // 1. Data-plane identify and enrich (including Background merge_tx) emit Account but 0 AccountConfig.
    let known = ident(
        &t,
        "mail",
        "alex.data@example.com",
        &Hints {
            display_name: Some("Alex Data".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let unc = ident(&t, "github", "alex-gh", &Hints::default()).unwrap();
    t.take_events();

    let hooks: Vec<Arc<dyn PartyHooks>> = vec![Arc::new(AccountHooks)];
    let enriched = t
        .store()
        .write(|tx| {
            accounts::enrich(
                tx,
                &hooks,
                WS,
                ME,
                &unc.account_id,
                &accounts::Enrichment {
                    name: Some("Alex Data".into()),
                    email: Some("alex.data@example.com".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    assert_eq!(
        enriched.merged_into.as_deref(),
        Some(known.party_id.as_str())
    );
    let bg_evs = t.take_events();
    assert!(
        has_account(&bg_evs, &unc.account_id),
        "enrich/background merge should still emit PeopleEvent::Account, got {bg_evs:?}"
    );
    assert_eq!(
        count_account_config(&bg_evs),
        0,
        "background identify/enrich/merge must emit 0 AccountConfig events, got {bg_evs:?}"
    );
    assert!(
        !bg_evs.iter().any(|e| matches!(
            e,
            steve_types::BusEvent::Domain(steve_types::DomainEvent::People(
                steve_types::PeopleEvent::Steward { .. }
            ))
        )),
        "background enrich merge of non-steward contacts must emit 0 Steward events, got {bg_evs:?}"
    );

    // 2. Explicit account create / patch / confirmed merge / split / delete emit Account AND AccountConfig.
    t.take_events();
    let created = ok(
        &r,
        "POST",
        "/accounts",
        json!({ "system_id": "mail", "kind": "work_email", "handle": "cfg@example.com" }),
    )
    .await;
    let cfg_id = id(&created);
    let create_evs = t.take_events();
    assert!(has_account(&create_evs, &cfg_id));
    assert_eq!(count_account_config(&create_evs), 1, "{create_evs:?}");

    ok(
        &r,
        "PATCH",
        &format!("/accounts/{cfg_id}"),
        json!({ "display_name": "Config Owner" }),
    )
    .await;
    let patch_evs = t.take_events();
    assert!(has_account(&patch_evs, &cfg_id));
    assert_eq!(count_account_config(&patch_evs), 1, "{patch_evs:?}");

    let party_b = id(&ok(&r, "POST", "/contacts", json!({ "name": "Merge Src" })).await);
    let merge_acc = ok(
        &r,
        "POST",
        "/accounts",
        json!({ "system_id": "phone", "party_id": party_b, "kind": "phone", "handle": "+1 415 555 0199" }),
    )
    .await;
    let merge_acc_id = id(&merge_acc);
    t.take_events();

    let moved = t
        .store()
        .write(|tx| {
            AccountHooks.on_merge(
                tx,
                &contacts::MergeContext {
                    ws: WS,
                    merge_id: "mg_cfg",
                    from: &party_b,
                    into: &known.party_id,
                    actor: ME,
                    origin: contacts::MergeOrigin::Confirmed,
                    now: 1,
                },
            )
        })
        .unwrap();
    assert_eq!(moved, json!({ "accounts": [merge_acc_id] }));
    let merge_evs = t.take_events();
    assert_eq!(
        count_account_config(&merge_evs),
        1,
        "Confirmed merge must emit 1 AccountConfig, got {merge_evs:?}"
    );

    t.store()
        .write(|tx| {
            AccountHooks.on_split(
                tx,
                &contacts::SplitContext {
                    ws: WS,
                    merge_id: "mg_cfg",
                    from: &party_b,
                    into: &known.party_id,
                    actor: ME,
                    now: 2,
                },
                &moved,
            )
        })
        .unwrap();
    let split_evs = t.take_events();
    assert_eq!(
        count_account_config(&split_evs),
        1,
        "Split must emit 1 AccountConfig, got {split_evs:?}"
    );

    let (st, _) = req(&r, &me(), "DELETE", &format!("/accounts/{cfg_id}"), None).await;
    assert_eq!(st, 200);
    let del_evs = t.take_events();
    assert!(has_account(&del_evs, &cfg_id));
    assert_eq!(count_account_config(&del_evs), 1, "{del_evs:?}");
}

#[tokio::test]
async fn duplicate_name_across_different_orgs_suppresses_all_name_proposals() {
    let t = env();
    let r = app(&t);
    let a = acme(&r).await;
    // A second confirmed contact named "Sarah Chen" in another org makes the name ambiguous.
    let globex = id(&ok(
        &r,
        "POST",
        "/orgs",
        json!({ "name": "Globex", "kind": "customer", "domains": ["globex.com"] }),
    )
    .await);
    id(&ok(
        &r,
        "POST",
        "/contacts",
        json!({ "name": "Sarah Chen", "org_id": globex, "title": "设计师" }),
    )
    .await);

    // SameNameSameOrg (domain belongs to Acme) must NOT propose when two contacts share the name.
    let by_domain = ident(&t, "mail", "sarah.new@acme.io", &named("Sarah Chen")).unwrap();
    assert!(by_domain.created);
    assert!(by_domain.proposal.is_none());
    assert_ne!(by_domain.party_id, a.sarah);

    // SignatureSameOrg must NOT propose either.
    let by_sig = ident(
        &t,
        "mail",
        "sarah.sig@gmail.com",
        &Hints {
            display_name: Some("Sarah Chen".into()),
            signature_org: Some("Acme".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(by_sig.created);
    assert!(by_sig.proposal.is_none());
    assert_eq!(fixtures::proposal_count(t.store()).unwrap(), 0);
}

#[tokio::test]
async fn sequential_namesakes_second_suppresses_and_expires_first_name_proposal() {
    let t = TestEnv::new(|r| {
        accounts::register(r);
        contacts::merge::register(r, &accounts::ports());
    });
    let r = app(&t);
    let org = id(&ok(
        &r,
        "POST",
        "/orgs",
        json!({ "name": "Future", "domains": ["future.io"] }),
    )
    .await);
    let known = id(&ok(
        &r,
        "POST",
        "/contacts",
        json!({ "name": "林北", "org_id": org, "title": "架构师" }),
    )
    .await);

    // Incoming #1 with unique confirmed "林北" opens a name-based proposal.
    let first = ident(&t, "mail", "lin1@future.io", &named("林北")).unwrap();
    let mp1 = first.proposal.clone().expect("first proposal");
    let dec1 = fixtures::proposal(t.store(), &mp1)
        .unwrap()
        .decision
        .unwrap();
    let pending_before = ok(&r, "GET", "/merges", Value::Null).await;
    assert!(
        pending_before["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == mp1),
        "unique namesake proposal must appear in GET /merges: {pending_before}"
    );

    // Incoming #2 with the same name sees >=2 active humans named "林北":
    // no proposal for #2, distinct contacts, #1 vanishes from GET /merges, and confirming #1 expires it.
    let second = ident(&t, "mail", "lin2@future.io", &named("林北")).unwrap();
    assert!(second.proposal.is_none());
    assert_ne!(second.party_id, first.party_id);
    assert_ne!(second.party_id, known);

    let pending_after = ok(&r, "GET", "/merges", Value::Null).await;
    assert!(
        !pending_after["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == mp1),
        "ambiguous proposal must not be listed in GET /merges: {pending_after}"
    );

    let settled = steve_modules::decisions::dispatch(&t.modules, &me(), &dec1, "merge", "")
        .expect("registered")
        .unwrap();
    assert_eq!(settled.status, DecisionStatus::Expired);
    assert_eq!(
        fixtures::proposal(t.store(), &mp1).unwrap().status,
        "expired"
    );
    assert_eq!(party(&t, &first.party_id).status, "active");
    assert_eq!(party(&t, &known).status, "active");
}

#[tokio::test]
async fn two_namesake_strangers_never_merge_or_propose() {
    let t = env();
    let r = app(&t);
    ok(
        &r,
        "POST",
        "/orgs",
        json!({ "name": "Acme", "domains": ["acme.io"] }),
    )
    .await;

    let first = ident(&t, "mail", "zhang1@acme.io", &named("张伟")).unwrap();
    let second = ident(&t, "mail", "zhang2@acme.io", &named("张伟")).unwrap();
    assert_ne!(first.party_id, second.party_id);
    assert!(first.proposal.is_none());
    assert!(second.proposal.is_none());
    assert_eq!(fixtures::proposal_count(t.store()).unwrap(), 0);
}

#[tokio::test]
async fn me_party_with_same_name_and_org_never_receives_fuzzy_name_proposal() {
    let t = env();
    let r = app(&t);
    let me_party = ok(&r, "GET", "/me/contact", Value::Null).await;
    let me_id = id(&me_party);
    let org = id(&ok(
        &r,
        "POST",
        "/orgs",
        json!({ "name": "Acme", "domains": ["acme.io"] }),
    )
    .await);
    ok(
        &r,
        "PATCH",
        &format!("/contacts/{me_id}"),
        json!({ "name": "林北" }),
    )
    .await;
    ok(
        &r,
        "POST",
        &format!("/contacts/{me_id}/jobs"),
        json!({ "org_id": org, "title": "负责人" }),
    )
    .await;

    let got = ident(&t, "mail", "lin.other@acme.io", &named("林北")).unwrap();
    assert!(got.created);
    assert_ne!(got.party_id, me_id);
    assert!(got.proposal.is_none(), "never fuzzy-propose into me");
    assert_eq!(fixtures::proposal_count(t.store()).unwrap(), 0);
}

#[tokio::test]
async fn prefix_rule_skips_me_party_while_unique_non_me_still_matches() {
    let t = env();
    let r = app(&t);
    let me_party = ok(&r, "GET", "/me/contact", Value::Null).await;
    let me_id = id(&me_party);
    let a = acme(&r).await;
    ok(
        &r,
        "POST",
        "/accounts",
        json!({ "system_id": "mail", "party_id": me_id, "kind": "work_email", "handle": "lee@acme.com" }),
    )
    .await;

    // Prefix match onto "me" must be refused so "我" only links via verified unique IDs.
    let lee = ident(&t, "mail", "lee@acme.io", &Hints::default()).unwrap();
    assert!(lee.created);
    assert_ne!(lee.party_id, me_id);
    assert!(!lee.is_ours);

    // Unique non-"me" prefix match still attaches normally.
    let sarah = ident(&t, "mail", "sarah@acme.io", &Hints::default()).unwrap();
    assert_eq!(sarah.party_id, a.sarah);
}

#[tokio::test]
async fn fuzzy_proposal_populates_distinguishing_card_with_dept_title_email_handle_and_avatar() {
    let t = env();
    let r = app(&t);
    let org = id(&ok(
        &r,
        "POST",
        "/orgs",
        json!({ "name": "StarMap", "domains": ["starmap.example"] }),
    )
    .await);
    let target = id(&ok(
        &r,
        "POST",
        "/contacts",
        json!({ "name": "周海", "org_id": org, "title": "架构师" }),
    )
    .await);
    ok(
        &r,
        "PATCH",
        &format!("/contacts/{target}/jobs/{org}"),
        json!({ "dept": "基础平台", "title": "首席架构师" }),
    )
    .await;
    ok(
        &r,
        "POST",
        "/accounts",
        json!({ "system_id": "mail", "party_id": target, "kind": "work_email", "handle": "zhouhai@starmap.example" }),
    )
    .await;
    t.store()
        .write(|tx| {
            tx.contacts().set_avatar(
                &target,
                &json!({ "url": "/api/parties/avatar_zhouhai/avatar" }),
            )
        })
        .unwrap();

    let got = ident(
        &t,
        "mail",
        "zhou.hai.ext@gmail.com",
        &Hints {
            display_name: Some("周海".into()),
            signature_org: Some("StarMap".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let mp = got.proposal.clone().expect("proposal");
    let dec_id = fixtures::proposal(t.store(), &mp)
        .unwrap()
        .decision
        .unwrap();
    let d = t
        .store()
        .read(|r| steve_store::DecisionRows(r).get(&dec_id))
        .unwrap()
        .unwrap();
    match d.question_template {
        Some(DecisionPrompt::PartyMerge(prompt)) => {
            assert_eq!(prompt.from.party_id, got.party_id);
            assert_eq!(prompt.from.email.as_deref(), Some("zhou.hai.ext@gmail.com"));
            assert_eq!(prompt.into.party_id, target);
            assert_eq!(prompt.into.org.as_deref(), Some("StarMap"));
            assert_eq!(prompt.into.dept.as_deref(), Some("基础平台"));
            assert_eq!(prompt.into.title.as_deref(), Some("首席架构师"));
            assert_eq!(
                prompt.into.email.as_deref(),
                Some("zhouhai@starmap.example")
            );
            assert_eq!(
                prompt.into.avatar.url.as_deref(),
                Some("/api/parties/avatar_zhouhai/avatar")
            );
        }
        other => panic!("expected PartyMerge prompt, got {other:?}"),
    }
}
