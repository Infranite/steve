//! Contracts verifying that conversation loading (`conv.rs`) canonicalizes merged parties
//! across channel senders, outbound messages, `@mentions`, `accounts.party_id`, and mail messages.

#[path = "support/digest_env.rs"]
mod digest_env;

use digest_env::TestEnv;
use serde_json::json;
use steve_digest::{ConvRef, conv};
use steve_modules::contacts::merge::merge_tx_confirmed;
use steve_modules::contacts::service as contacts;
use steve_modules::testkit::{ME, WS, caller};
use steve_store::account_rows::NewAccount;
use steve_store::base::{Viewer, Visibility};
use steve_store::mail::{self, MessageRow, ThreadRow};
use steve_store::testkit::digest as fixture;
use steve_store::{Accounts, ConnRow, Connections, Contacts, NewParty, StoreError, Systems};

const AT: i64 = 1_800_000_000_000;

struct Parties {
    me: String,
    dup: String,
    dup2: String,
    bob: String,
    bob_dup: String,
    acc_dup: String,
    acc_still_on_dup: String,
    acc_bob_dup: String,
}

fn setup() -> (TestEnv, Parties) {
    let e = TestEnv::new(|_| {});
    let (viewer, me_party) = contacts::start(&e.modules, &caller(WS, ME)).unwrap();

    let (dup, dup2, bob, bob_dup, acc_dup, acc_still_on_dup, acc_bob_dup) = e
        .store()
        .write(|tx| {
            fixture::bot_space(tx)?;
            Systems(tx).upsert_declared("test", "Test", "test", 1)?;

            let mut mk_contact = |name: &str| {
                Contacts::new(tx).insert(
                    WS,
                    &NewParty {
                        visibility: Visibility::Workspace,
                        ..NewParty::new("contact", name, ME)
                    },
                )
            };
            let dup = mk_contact("Demo Owner Dup")?;
            let dup2 = mk_contact("Demo Owner Dup 2")?;
            let bob = mk_contact("Demo Contact B")?;
            let bob_dup = mk_contact("Demo Contact B Alt")?;

            // Build explicit 2-hop merge chain: dup2 -> dup -> me_party, and bob_dup -> bob.
            merge_tx_confirmed(tx, &[], &viewer, ME, &dup2.id, &dup.id)
                .map_err(|err| StoreError::Hook(format!("{err:?}")))?;
            merge_tx_confirmed(tx, &[], &viewer, ME, &dup.id, &me_party.id)
                .map_err(|err| StoreError::Hook(format!("{err:?}")))?;
            Contacts::new(tx).set_merged_into(&dup2.id, Some(&dup.id))?;
            merge_tx_confirmed(tx, &[], &viewer, ME, &bob_dup.id, &bob.id)
                .map_err(|err| StoreError::Hook(format!("{err:?}")))?;

            let mut accs = Accounts(tx);
            let acc_dup = accs.insert(
                WS,
                &NewAccount {
                    system_id: "test".into(),
                    family: "other".into(),
                    party_id: dup.id.clone(),
                    kind: "personal".into(),
                    handle: "owner_alt".into(),
                    handle_display: "Owner Alt".into(),
                    display_name: "Demo Owner Alt".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "fixture".into(),
                    source_label: "Fixture".into(),
                },
            )?;
            let acc_still_on_dup = accs.insert(
                WS,
                &NewAccount {
                    system_id: "test".into(),
                    family: "other".into(),
                    party_id: dup.id.clone(),
                    kind: "personal".into(),
                    handle: "owner_legacy".into(),
                    handle_display: "Owner Legacy".into(),
                    display_name: "Demo Owner Legacy".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "fixture".into(),
                    source_label: "Fixture".into(),
                },
            )?;
            let acc_bob_dup = accs.insert(
                WS,
                &NewAccount {
                    system_id: "test".into(),
                    family: "other".into(),
                    party_id: bob_dup.id.clone(),
                    kind: "personal".into(),
                    handle: "bob_alt".into(),
                    handle_display: "Bob Alt".into(),
                    display_name: "Demo Contact B Alt".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "fixture".into(),
                    source_label: "Fixture".into(),
                },
            )?;
            Ok::<_, StoreError>((
                dup,
                dup2,
                bob,
                bob_dup,
                acc_dup,
                acc_still_on_dup,
                acc_bob_dup,
            ))
        })
        .unwrap();

    let _ = &Viewer::bare(WS, ME);
    let parties = Parties {
        me: me_party.id,
        dup: dup.id,
        dup2: dup2.id,
        bob: bob.id,
        bob_dup: bob_dup.id,
        acc_dup: acc_dup.id,
        acc_still_on_dup: acc_still_on_dup.id,
        acc_bob_dup: acc_bob_dup.id,
    };
    (e, parties)
}

#[test]
fn channel_message_from_party_merged_into_me_is_mine() {
    let (e, p) = setup();
    let cv = ConvRef::new("space", "s1");

    e.store()
        .write(|tx| {
            let insert_in = |tx: &mut steve_store::W<'_>,
                             ext_id: &str,
                             sender_account_id: Option<&str>,
                             sender_party_id: Option<&str>,
                             mentions: serde_json::Value,
                             created: i64| {
                steve_store::channel_message_repo::ingress::insert(
                    tx,
                    &steve_store::channel_message_repo::ingress::NewInbound {
                        ws: WS,
                        space_id: "s1",
                        external_id: ext_id,
                        thread_key: None,
                        reply_to: None,
                        root_id: None,
                        sender_account_id,
                        sender_party_id,
                        text: ext_id,
                        attachments: &json!([]),
                        mentions: &mentions,
                        created,
                        content_key: None,
                        fallback_from: None,
                        history: None,
                        seen_by: 0,
                    },
                )
                .map_err(|err| StoreError::Hook(err.to_string()))
            };

            insert_in(tx, "in_direct_dup", None, Some(&p.dup), json!([]), AT)?;
            insert_in(
                tx,
                "in_two_hop_dup",
                Some(&p.acc_dup),
                Some(&p.dup2),
                json!([]),
                AT + 10,
            )?;
            insert_in(
                tx,
                "in_acc_on_dup",
                Some(&p.acc_still_on_dup),
                None,
                json!([]),
                AT + 20,
            )?;

            // Outbound message sent via an account still pointing to the merged owner party.
            steve_store::channel_message_repo::outbound::insert(
                tx,
                &steve_store::channel_message_repo::outbound::NewMessage {
                    id: "out_merged_sender",
                    ws: WS,
                    space: "s1",
                    thread: None,
                    reply_to: None,
                    account: Some(&p.acc_still_on_dup),
                    persona: None,
                    on_behalf: "none",
                    text: Some("out_merged_sender"),
                    status: "sent",
                    created: AT + 30,
                },
            )?;

            insert_in(
                tx,
                "in_bob_mentions",
                None,
                Some(&p.bob_dup),
                json!([
                    {"account_id": p.acc_still_on_dup, "name": "Demo Owner Legacy"},
                    {"account_id": p.acc_bob_dup, "name": "Demo Contact B Alt"}
                ]),
                AT + 40,
            )?;

            Ok::<_, StoreError>(())
        })
        .unwrap();

    let msgs = e
        .store()
        .read(|c| conv::read_after(c, WS, &cv, 0, "", 20))
        .unwrap();
    assert_eq!(msgs.len(), 5);

    // 1) Direct sender_party_id merged into me -> mine = true, canonical party = me.
    assert_eq!(msgs[0].sender.party.as_deref(), Some(p.me.as_str()));
    assert!(msgs[0].sender.mine, "direct merged sender must be mine");
    assert!(!msgs[0].sender.bot);

    // 2) Two-hop merged sender_party_id + account -> mine = true, canonical party = me.
    assert_eq!(msgs[1].sender.party.as_deref(), Some(p.me.as_str()));
    assert!(msgs[1].sender.mine, "2-hop merged sender must be mine");
    assert!(!msgs[1].sender.bot);

    // 3) Null sender_party_id with sender_account_id pointing to merged party -> resolves via account.
    assert_eq!(msgs[2].sender.party.as_deref(), Some(p.me.as_str()));
    assert!(msgs[2].sender.mine, "account on merged party must be mine");

    // 4) Outbound message from account on merged owner party keeps mine = true and is not relabeled as Steve bot.
    assert_eq!(msgs[3].sender.party.as_deref(), Some(p.me.as_str()));
    assert!(
        msgs[3].sender.mine,
        "outbound merged owner sender must be mine"
    );
    assert!(!msgs[3].sender.bot);

    // 5) Ordinary merged sender + mentions resolve to their canonical targets.
    assert_eq!(msgs[4].sender.party.as_deref(), Some(p.bob.as_str()));
    assert!(!msgs[4].sender.mine);
    assert_eq!(msgs[4].mentions.len(), 2);
    assert_eq!(msgs[4].mentions[0].party.as_deref(), Some(p.me.as_str()));
    assert!(msgs[4].mentions[0].mine);
    assert_eq!(msgs[4].mentions[1].party.as_deref(), Some(p.bob.as_str()));
    assert!(!msgs[4].mentions[1].mine);
}

#[test]
fn mail_message_from_party_merged_into_me_is_mine() {
    let (e, p) = setup();
    let cv = ConvRef::new("mail_thread", "mt_merge");

    e.store()
        .write(|w| {
            Connections(w).insert(&ConnRow {
                id: "conn_mail_merge".into(),
                workspace_id: WS.into(),
                account_id: p.acc_dup.clone(),
                adapter: "fixture".into(),
                auth: "none".into(),
                granted_scopes: vec![],
                caps: vec![],
                disabled_caps: vec![],
                credential_item: None,
                status: "ok".into(),
                health: Default::default(),
                config: json!({}),
                last_sync: None,
                created_by: ME.into(),
                revision: 1,
                created: 1,
                updated: 1,
            })?;
            mail::insert_thread(
                w,
                &ThreadRow {
                    id: "mt_merge".into(),
                    workspace_id: WS.into(),
                    connection_id: "conn_mail_merge".into(),
                    thread_key: "thread-merge".into(),
                    subject: "Merged party mail".into(),
                    last_at: AT,
                    count: 1,
                    unread: 0,
                    participants: vec![],
                    state: "waiting".into(),
                    visibility: "private".into(),
                    created_by: ME.into(),
                },
                AT,
            )?;
            mail::insert_message(
                w,
                &MessageRow {
                    id: "mail_merged_1".into(),
                    workspace_id: WS.into(),
                    connection_id: "conn_mail_merge".into(),
                    thread_id: "mt_merge".into(),
                    ext_id: "ext_mail_1".into(),
                    message_id: Some("<mail-merged-1>".into()),
                    in_reply_to: None,
                    refs: vec![],
                    folders: vec![],
                    flags: vec![],
                    direction: "in".into(),
                    from_addr: "owner.alt@example.invalid".into(),
                    from_name: "Demo Owner Dup".into(),
                    from_account_id: Some(p.acc_dup.clone()),
                    from_party_id: Some(p.dup.clone()),
                    reply_to: None,
                    to_addrs: json!([
                        {"account_id": p.acc_bob_dup, "name": "Demo Contact B Alt", "addr": "bob.alt@example.invalid"}
                    ]),
                    cc_addrs: json!([]),
                    subject: "Merged party mail".into(),
                    snippet: "hello".into(),
                    date: AT,
                    size: 5,
                    has_attachments: false,
                    bulk: false,
                    body_text: Some("hello".into()),
                    body_new: None,
                    has_html: false,
                    raw_path: None,
                    purged: None,
                    event_id: None,
                    status: "received".into(),
                    created: AT,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let msgs = e
        .store()
        .read(|c| conv::read_after(c, WS, &cv, 0, "", 20))
        .unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].sender.party.as_deref(), Some(p.me.as_str()));
    assert!(msgs[0].sender.mine);
    assert_eq!(msgs[0].mentions.len(), 1);
    assert_eq!(msgs[0].mentions[0].party.as_deref(), Some(p.bob.as_str()));
    assert!(!msgs[0].mentions[0].mine);
}
