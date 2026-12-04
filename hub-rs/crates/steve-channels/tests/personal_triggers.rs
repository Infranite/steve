use serde_json::{Value, json};
use steve_channels::deliver::{Auth, OutRequest, OutTarget, Outbound, Purpose};
use steve_channels::{By, Mention, arbiter, conversations};
use steve_modules::testkit::{ME, WS};
use steve_store::testkit::channels::inspect;
use steve_store::testkit::channels::seed;

#[path = "../examples/support/personal_triggers.rs"]
mod support;
use support::Fixture;

fn trigger(i: &steve_channels::Inbound) -> bool {
    matches!(i.response.as_ref().map(|r| &r.by), Some(By::Trigger { .. }))
}
fn handling(f: &Fixture, i: &steve_channels::Inbound) -> Value {
    f.record(&i.space_id)["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == i.message_id)
        .unwrap()["handling"]
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thread_does_not_borrow_another_receiving_connections_command() {
    let f = Fixture::new().await;
    f.configure(&f.second, json!({"on":true,"words":["/bot"],"who":["me"]}));
    let root = f
        .receive(
            &f.me,
            f.message("scope-root", "owner-one", "/bot start here"),
        )
        .await;
    assert!(trigger(&root));
    let copy = f
        .receive(
            &f.second,
            f.message("scope-root", "owner-one", "/bot start here"),
        )
        .await;
    assert!(!trigger(&copy));
    let mut next = f.message(
        "scope-follow",
        "owner-two",
        "a follow-up through another account",
    );
    next.thread_key = Some("scope-root".into());
    assert!(!trigger(&f.receive(&f.second, next).await));
    assert_eq!(f.sends(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn receiving_connection_and_its_author_define_personal_authority() {
    let f = Fixture::new().await;
    // A later setting of another personal connection must not replace the receiver's setting.
    f.configure(&f.second, json!({"on":false,"words":["/else"]}));
    f.configure(&f.other, json!({"on":true,"words":["/other"],"who":["*"]}));
    let a = f
        .receive(&f.me, f.message("a", "owner-one", "/bot answer"))
        .await;
    assert!(trigger(&a));
    assert_eq!(f.sends(), 1);
    assert_ne!(
        handling(&f, &a)["label"],
        steve_channels::inbound::LABEL_OWN
    );
    for (id, conn, from) in [
        ("b", &f.second, "owner-two"),
        ("c", &f.me, "other-member"),
        ("d", &f.bot, "owner-one"),
    ] {
        assert!(!trigger(
            &f.receive(conn, f.message(id, from, "/bot answer")).await
        ));
    }
    assert_eq!(f.sends(), 1);
    // Adapter-confirmed own aliases work at both admission and send time, without merging people.
    let a = f
        .receive(
            &f.me,
            f.message("alias", "new-provider-alias", "/bot alias")
                .mine(true),
        )
        .await;
    assert!(trigger(&a));
    assert_eq!(handling(&f, &a)["state"], "answered");
    assert_eq!(f.sends(), 2);
    // Even a bot claiming mine cannot acquire the personal trigger privilege, with collab enabled.
    seed::spaces::enable_fixture_collaboration(f.env.store(), &a.space_id).unwrap();
    let mut bot = f
        .message("bot-author", "external-bot", "/bot loop")
        .mine(true);
    bot.sender.is_bot = true;
    assert!(!trigger(&f.receive(&f.me, bot).await));
    assert_eq!(f.sends(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn automation_filter_covers_mentions_and_thread_followups_for_every_allowed_author() {
    let f = Fixture::new().await;
    f.configure(
        &f.me,
        json!({"on":true,"words":["/bot"],"who":["*"],"ignore_prefixes":["AUTO:","机器人："]}),
    );
    let root = f
        .receive(&f.me, f.message("root", "owner-one", "/bot start"))
        .await;
    assert!(trigger(&root));
    for (n, text) in [
        "[AI] /bot loop",
        "AUTO: /bot loop",
        "机器人：自动消息",
        "🤖 AI 代答，仅供参考",
        "好的（由 Steve 代发）",
    ]
    .iter()
    .enumerate()
    {
        for (which, from) in ["owner-one", "human"].iter().enumerate() {
            let mut m = f.message(
                &format!("auto-{n}-{which}"),
                from,
                &format!("@Fixture Person {text}"),
            );
            m.mentions.push(Mention {
                handle: None,
                name: "Fixture Person".into(),
                is_connection: true,
            });
            m.thread_key = Some("root".into());
            let a = f.receive(&f.me, m).await;
            assert!(!trigger(&a));
            assert_eq!(handling(&f, &a)["state"], "recorded");
            assert_eq!(handling(&f, &a)["label"], arbiter::LABEL_AUTOMATED);
        }
    }
    assert_eq!(f.sends(), 1);
    let mut follow = f.message("follow", "human", "a real follow-up");
    follow.thread_key = Some("root".into());
    assert!(trigger(&f.receive(&f.me, follow).await));
    assert_eq!(f.sends(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn bot_first_duplicates_are_marked_once_but_history_never_replays() {
    let f = Fixture::new().await;
    let b = f
        .receive(&f.bot, f.message("shared", "owner-one", "/bot answer"))
        .await;
    assert!(!trigger(&b));
    let a = f
        .receive(&f.me, f.message("shared", "owner-one", "/bot answer"))
        .await;
    assert!(a.duplicate && trigger(&a));
    assert_eq!(a.message_id, b.message_id);
    assert_eq!(handling(&f, &a)["state"], "answered");
    assert!(!trigger(
        &f.receive(&f.me, f.message("shared", "owner-one", "/bot answer"))
            .await
    ));
    assert_eq!(f.sends(), 1);
    let mut old = f.message("old", "owner-one", "/bot old request");
    old.created = 1;
    let h = f.receive(&f.bot, old.clone()).await;
    let d = f.receive(&f.me, old).await;
    assert!(h.history.is_some());
    assert!(!trigger(&d));
    assert_eq!(f.sends(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn real_outbound_rows_override_generation_and_reactions_in_both_read_apis() {
    for (scenario, expected) in [
        ("sent", "answered"),
        ("draft", "drafted"),
        ("blocked", "blocked"),
        ("failed", "failed"),
        ("unknown", "unknown"),
    ] {
        let f = Fixture::new().await;
        match scenario {
            "draft" => f.reply(true),
            "blocked" => {
                *f.fake.block_target_send.lock().unwrap() =
                    Some("target_forbidden: fixture policy".into())
            }
            "failed" => *f.fake.fail_send.lock().unwrap() = Some("fixture transport failed".into()),
            "unknown" => *f.fake.lose_answer.lock().unwrap() = true,
            _ => {}
        }
        let a = f
            .receive(&f.me, f.message("result", "owner-one", "/bot answer"))
            .await;
        let out = a
            .response
            .as_ref()
            .unwrap()
            .out_message_id
            .as_ref()
            .unwrap();
        // Remove reaction's answer link: the conversation's durable outbound association suffices.
        seed::messages::mark_reaction_done(f.env.store(), &a.message_id).unwrap();
        let h = handling(&f, &a);
        assert_eq!(h["state"], expected, "{scenario}: {h}");
        assert_eq!(h["out_message_id"], *out);
        let msgs = conversations::messages_of(
            &f.ch,
            WS,
            &steve_store::base::Viewer::bare(WS, ME),
            &conversations::conv_space(&a.space_id),
        )
        .unwrap();
        let reply = msgs["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["meta"]["chan_out"]["message"] == *out)
            .unwrap();
        assert_eq!(
            reply["meta"]["chan_out"]["status"], scenario,
            "{scenario}: {reply}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn send_time_rechecks_receiver_configuration_and_requires_its_receipt() {
    let f = Fixture::new().await;
    let a =
        f.ch.on_inbound(WS, &f.me, f.message("held", "owner-one", "/bot answer"))
            .await
            .unwrap();
    f.configure(
        &f.me,
        json!({"on":true,"words":["/bot"],"ignore_prefixes":["/bot"]}),
    );
    let plan = steve_channels::flow_actions::plan_of(f.env.store(), WS, &a.message_id).unwrap();
    let d = f
        .out
        .deliver(
            &f.ch,
            &OutRequest {
                target: OutTarget::reply(&plan),
                text: "Synthetic late answer.".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(Default::default()),
                auth: Auth::Trigger {
                    source: a.message_id,
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        d,
        steve_channels::deliver::Delivered::Drafted { .. }
    ));
    assert_eq!(f.sends(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_becomes_sent_only_after_human_approval_and_the_undo_window() {
    let f = Fixture::new().await;
    f.reply(true);
    let a = f
        .receive(&f.me, f.message("approve", "owner-one", "/bot draft this"))
        .await;
    assert_eq!(handling(&f, &a)["state"], "drafted");
    assert_eq!(f.sends(), 0);
    let decision = a.response.as_ref().unwrap().decision_id.as_ref().unwrap();
    // Disclosure is asynchronous on drafts. Wait for its actual stored verdict before approval.
    steve_runtime::testkit::eventually(
        "the personal draft disclosure verdict is stored",
        || async {
            let checking =
                inspect::delivery::decision_basis_is_checking(f.env.store(), decision).unwrap();
            if !checking {
                true
            } else {
                f.out.send_due(&f.ch).await;
                false
            }
        },
    )
    .await;
    steve_modules::decisions::dispatch(
        &f.env.modules,
        &steve_modules::testkit::caller(WS, ME),
        decision,
        "yes",
        "",
    )
    .unwrap()
    .unwrap();
    assert_eq!(handling(&f, &a)["state"], "working");
    assert_eq!(f.sends(), 0);
    f.env.clock.advance(60_000);
    f.out.send_due(&f.ch).await;
    assert_eq!(handling(&f, &a)["state"], "answered");
    assert_eq!(f.sends(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn bare_trigger_without_instruction_is_recorded_except_quote_reply() {
    let f = Fixture::new().await;
    f.configure(
        &f.me,
        json!({"on":true,"words":["/a","/bot"],"where":["*"],"who":["*"],"mark":true}),
    );
    // Even if normal rules would draft someone else's message, a bare trigger must stop before
    // guard, triage, compose, draft, and reply.
    f.env
        .store()
        .write(|w| {
            let now = f.ch.now();
            steve_store::channel_spaces::account_settings::patch(
                w,
                &f.me,
                &steve_store::channel_spaces::account_settings::SettingsPatch {
                    rules: Some(&json!([{"when":{"kind":"all"},"act":"draft"}])),
                    ..Default::default()
                },
                now,
            )
        })
        .unwrap();

    // Bare cases from the owner: `/a`, configured word `/bot`, punctuation only, self-mentions only,
    // and plain thread membership without a quote-reply target.
    let mut mention_after = f.message("bare-self-after", "owner-one", "/a @Fixture Person！？");
    mention_after.mentions.push(Mention {
        handle: None,
        name: "Fixture Person".into(),
        is_connection: true,
    });
    let mut mention_before = f.message("bare-self-before", "owner-one", "@Fixture Person /a");
    mention_before.mentions.push(Mention {
        handle: None,
        name: "Fixture Person".into(),
        is_connection: true,
    });
    let mut plain_thread = f.message("bare-thread", "owner-one", "/a");
    plain_thread.thread_key = Some("some-thread".into());
    // Allowed non-owner (`who: ["*"]`) sending bare `/a` with @self (so it would otherwise be
    // addressed and trigger `guard()` + rule routing).
    let mut other_bare = f.message("bare-other", "human", "/a @Fixture Person");
    other_bare.mentions.push(Mention {
        handle: None,
        name: "Fixture Person".into(),
        is_connection: true,
    });

    let mut bare_sticker = f.message("bare-sticker", "owner-one", "/a");
    bare_sticker
        .attachments
        .push(json!({"type": "sticker", "key": "stk_1"}));
    let mut bare_file_sticker = f.message("bare-file-sticker", "owner-one", "/a");
    bare_file_sticker
        .attachments
        .push(json!({"type": "file", "kind": "sticker", "key": "stk_2"}));
    let mut bare_empty_card = f.message("bare-empty-card", "owner-one", "/a");
    bare_empty_card
        .attachments
        .push(json!({"type": "card", "blocks": []}));
    let mut self_mention_emoji = f.message("bare-self-emoji", "owner-one", "/a @Fixture Person👍");
    self_mention_emoji.mentions.push(Mention {
        handle: None,
        name: "Fixture Person".into(),
        is_connection: true,
    });

    let bare_cases = [
        f.message("bare-slash-a", "owner-one", "/a"),
        f.message("bare-slash-a-ws", "owner-one", "  /a \t\n\u{3000} "),
        f.message("bare-word-bot", "owner-one", "/bot"),
        f.message("bare-punct-ascii", "owner-one", "/a !?...,;:"),
        f.message("bare-punct-cjk", "owner-one", "/a ！？。，、…"),
        f.message("bare-punct-attached", "owner-one", "/a！"),
        // B1: Unicode Cf format characters & variation selectors.
        f.message("bare-cf-zwnj", "owner-one", "/a\u{200C}"),
        f.message("bare-cf-zwj", "owner-one", "/a\u{200D}"),
        f.message(
            "bare-cf-bidi",
            "owner-one",
            "/a \u{200E}\u{200F}\u{2066}\u{2069}",
        ),
        f.message("bare-cf-shy", "owner-one", "/a\u{00AD}"),
        f.message("bare-vs", "owner-one", "/a\u{FE0E}\u{FE0F}"),
        // B2: standalone Unicode emoji only.
        f.message("bare-emoji-thumb", "owner-one", "/a 👍"),
        f.message("bare-emoji-heart", "owner-one", "/a ❤️"),
        f.message("bare-emoji-pray", "owner-one", "/a 🙏"),
        f.message(
            "bare-emoji-zwj",
            "owner-one",
            "/a 👨\u{200D}👩\u{200D}👧\u{200D}👦",
        ),
        f.message("bare-emoji-flag", "owner-one", "/a 🇨🇳"),
        self_mention_emoji,
        bare_sticker,
        bare_file_sticker,
        bare_empty_card,
        mention_after,
        mention_before,
        plain_thread,
        other_bare,
    ];

    let mut bare_id_for_auth = String::new();
    for msg in bare_cases {
        let ext = msg.external_id.clone();
        let got = f.receive(&f.me, msg).await;
        if ext == "bare-slash-a" {
            bare_id_for_auth = got.message_id.clone();
        }
        assert!(!trigger(&got), "{ext}: bare trigger must not admit turn");
        assert!(
            got.response
                .as_ref()
                .and_then(|r| r.decision_id.as_ref())
                .is_none(),
            "{ext}: bare trigger must not open a draft/decision"
        );
        let h = handling(&f, &got);
        assert_eq!(h["state"], "recorded", "{ext}: {h}");
        assert_eq!(h["label"], arbiter::LABEL_BARE_TRIGGER, "{ext}: {h}");
        let has_turn = f
            .env
            .store()
            .read(|r| {
                steve_store::channel_message_repo::trigger::has_command_turn(r, WS, &got.message_id)
            })
            .unwrap();
        assert!(
            !has_turn,
            "{ext}: bare trigger must not create a command turn"
        );
    }
    assert_eq!(f.sends(), 0);
    // Bot-first duplicate of a bare `/a` upgrades the recorded label without starting a turn.
    let bot_first = f
        .receive(&f.bot, f.message("bare-dup-shared", "owner-one", "/a"))
        .await;
    assert!(!trigger(&bot_first));
    let own_dup = f
        .receive(&f.me, f.message("bare-dup-shared", "owner-one", "/a"))
        .await;
    assert!(own_dup.duplicate && !trigger(&own_dup));
    assert_eq!(handling(&f, &own_dup)["state"], "recorded");
    assert_eq!(handling(&f, &own_dup)["label"], arbiter::LABEL_BARE_TRIGGER);
    assert_eq!(f.sends(), 0);
    assert!(
        f.env.gateway.prompts.lock().unwrap().is_empty(),
        "bare triggers must not invoke guard, triage, compose, or disclosure models"
    );

    // Send-time `Auth::Trigger` also refuses a bare non-reply trigger message.
    let bare_plan =
        steve_channels::flow_actions::plan_of(f.env.store(), WS, &bare_id_for_auth).unwrap();
    let delivered = f
        .out
        .deliver(
            &f.ch,
            &OutRequest {
                target: OutTarget::reply(&bare_plan),
                text: "Synthetic answer for bare trigger.".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(Default::default()),
                auth: Auth::Trigger {
                    source: bare_id_for_auth.clone(),
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        delivered,
        steve_channels::deliver::Delivered::Drafted { .. }
    ));
    assert_eq!(f.sends(), 0);

    // Trigger + real instruction behaves unchanged.
    let instructed = f
        .receive(&f.me, f.message("real-cmd", "owner-one", "/a 帮我总结"))
        .await;
    assert!(trigger(&instructed));
    assert_eq!(handling(&f, &instructed)["state"], "answered");
    assert_eq!(f.sends(), 1);

    // Trigger + @mention of someone else still counts as an instruction.
    let human_handle = f.message("human-handle-ref", "human", "").sender.handle;
    let mut mention_other = f.message("mention-other", "owner-one", "/a @Human");
    mention_other.mentions.push(Mention {
        handle: Some(human_handle),
        name: "Human".into(),
        is_connection: false,
    });
    let got_other = f.receive(&f.me, mention_other).await;
    assert!(trigger(&got_other));
    assert_eq!(handling(&f, &got_other)["state"], "answered");
    assert_eq!(f.sends(), 2);

    // Exception: bare `/a` as a quote-reply (`reply_to`) keeps existing behavior.
    let mut quote_reply = f.message("bare-quote-reply", "owner-one", "/a");
    quote_reply.reply_to = Some("real-cmd".into());
    let got_quote = f.receive(&f.me, quote_reply).await;
    assert!(trigger(&got_quote));
    assert_eq!(handling(&f, &got_quote)["state"], "answered");
    assert_eq!(f.sends(), 3);

    // v2 `reply_to_message_id` alone (even when legacy `reply_to` is null) also counts as a
    // quote-reply.
    let v2_quote =
        f.ch.on_inbound(WS, &f.me, f.message("bare-v2-quote", "owner-one", "/a"))
            .await
            .unwrap();
    let plain_a = steve_channel_api::MessageContent::plain("/a");
    f.env
        .store()
        .write(|w| {
            steve_store::channel_message_repo::v2::record_v2_fields(
                w,
                WS,
                &v2_quote.space_id,
                &v2_quote.message_id,
                &steve_store::channel_message_repo::v2::V2MessagePatch {
                    content: &plain_a,
                    kind: steve_store::channel_message_repo::v2::MessageRowKind::Message,
                    actor_origin: steve_channel_api::ActorOrigin::SelfManual,
                    reply_to_message_id: Some(&instructed.message_id),
                },
            )
        })
        .unwrap();
    let v2_admitted = f
        .env
        .store()
        .read(|r| {
            let space =
                steve_store::channel_spaces::rows::get_in_workspace(r, WS, &v2_quote.space_id)?
                    .unwrap();
            arbiter::command(r, WS, &space, &f.me, &v2_quote.message_id)
        })
        .unwrap();
    assert!(
        v2_admitted.is_some(),
        "bare trigger with v2 reply_to_message_id must remain admitted"
    );

    // B2: digits, digit keycaps (`2️⃣`), and unparsed provider text tokens (`[ThumbsUp]`) stay
    // admitted as instructions.
    for (ext, text) in [
        ("real-digit", "/a 1"),
        ("real-keycap", "/a 2\u{FE0F}\u{20E3}"),
        ("real-provider-token", "/a [ThumbsUp]"),
    ] {
        let got = f.receive(&f.me, f.message(ext, "owner-one", text)).await;
        assert!(trigger(&got), "{ext}: expected trigger admission");
        assert_eq!(handling(&f, &got)["state"], "answered", "{ext}");
    }
    assert_eq!(f.sends(), 6);

    // Attachment exception: `/a` with an image or file attachment (and no extra text) counts as
    // an instruction ("look at this").
    let mut with_image = f.message("real-img", "owner-one", "/a");
    with_image
        .attachments
        .push(json!({"type": "image", "key": "img_1"}));
    let got_img = f.receive(&f.me, with_image).await;
    assert!(trigger(&got_img), "/a + image must be admitted");
    assert_eq!(handling(&f, &got_img)["state"], "answered");

    let mut with_file = f.message("real-file", "owner-one", "/a");
    with_file
        .attachments
        .push(json!({"type": "file", "kind": "file", "key": "file_1", "name": "report.pdf"}));
    let got_file = f.receive(&f.me, with_file).await;
    assert!(trigger(&got_file), "/a + file must be admitted");
    assert_eq!(handling(&f, &got_file)["state"], "answered");
    assert_eq!(f.sends(), 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn bare_trigger_in_open_item_thread_is_not_forwarded_and_gets_no_ack() {
    let f = Fixture::new().await;
    f.configure(
        &f.me,
        json!({"on":true,"words":["/a"],"where":["*"],"who":["*"],"mark":true}),
    );
    // Receive a thread root on `f.me` and link it to an active handed-off work item.
    let mut root = f.message("item-thread-root", "human", "帮忙排查一下告警");
    root.thread_key = Some("item-thread-1".into());
    let root_in = f.receive(&f.me, root).await;
    let item_id = "item-b3".to_string();
    seed::items::seed_thread_reply_by_the_raiser_goes_to_its_item(f.env.store(), &item_id).unwrap();
    f.env
        .store()
        .write(|w| {
            steve_store::channel_message_repo::ingress::link_item(w, &root_in.message_id, &item_id)
        })
        .unwrap();

    let supplements_count = || {
        f.core
            .calls()
            .into_iter()
            .filter(|c| matches!(c, steve_flow::testkit::CoreCall::Supplement { .. }))
            .count()
    };
    let reactions_before = f.fake.reactions.lock().unwrap().len();
    let prompts_before = f.env.gateway.prompts.lock().unwrap().len();
    let sends_before = f.sends();

    // Bare `/a` and emoji-only `/a 👍` inside the active handed-off item thread must be recorded
    // as `LABEL_BARE_TRIGGER`, NOT forwarded via `supplement` and with NO ack reaction.
    for (ext, text) in [
        ("item-bare-a", "/a"),
        ("item-bare-emoji", "/a 👍"),
        ("item-bare-zwj", "/a\u{200D}"),
    ] {
        let mut reply = f.message(ext, "owner-one", text);
        reply.thread_key = Some("item-thread-1".into());
        let got = f.receive(&f.me, reply).await;
        assert!(!trigger(&got), "{ext}: bare trigger must not admit turn");
        assert!(
            !matches!(
                got.response.as_ref().map(|r| &r.by),
                Some(By::Thread { .. })
            ),
            "{ext}: bare trigger must not forward to item thread: {:?}",
            got.response
        );
        let h = handling(&f, &got);
        assert_eq!(h["state"], "recorded", "{ext}: {h}");
        assert_eq!(h["label"], arbiter::LABEL_BARE_TRIGGER, "{ext}: {h}");
    }
    assert_eq!(
        supplements_count(),
        0,
        "bare trigger in item thread must not supplement the item"
    );
    assert_eq!(
        f.fake.reactions.lock().unwrap().len(),
        reactions_before,
        "bare trigger in item thread must not add an ack reaction"
    );
    assert_eq!(f.env.gateway.prompts.lock().unwrap().len(), prompts_before);
    assert_eq!(f.sends(), sends_before);

    // Non-bare `/a` with an instruction inside the same item thread still forwards to the item.
    let mut real = f.message("item-real-a", "owner-one", "/a 补充日志在 /tmp/a");
    real.thread_key = Some("item-thread-1".into());
    let got_real = f.receive(&f.me, real).await;
    assert_eq!(
        got_real.response.as_ref().map(|r| &r.by),
        Some(&By::Thread {
            item: item_id.clone(),
        })
    );
    assert_eq!(supplements_count(), 1);
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            steve_store::testkit::digest::audit(self.env.store()).unwrap();
        }
    }
}
