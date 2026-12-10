//! Guest conversations: an IM space's turns are routed like web chat in a conversation
//! of their own (`chan:<space>`), answered in the host's voice, and never configure Steve or talk to
//! items; follow-ups continue the same conversation; items made there flow back there.

use crate::error::msg;
use crate::repo::{Message, WS};
use crate::testkit::Kit;
use crate::thread::{Conv, ConvHost};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SPACE: &str = "chan:spc_ops";

#[derive(Default)]
struct Host {
    answered: Mutex<Vec<String>>,
    said: Mutex<Vec<(String, String)>>,
    said_notify: tokio::sync::Notify,
}

async fn wait_said(
    said: &Mutex<Vec<(String, String)>>,
    notify: &tokio::sync::Notify,
    space: &str,
    id: &str,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if said
                .lock()
                .unwrap()
                .iter()
                .any(|(s, m)| s == space && m == id)
            {
                return;
            }
            notified.await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for host.said({space}, {id}); got {:?}",
            said.lock().unwrap()
        )
    });
}

impl Host {
    async fn wait_said(&self, space: &str, id: &str) {
        wait_said(&self.said, &self.said_notify, space, id).await;
    }
}

#[async_trait::async_trait]
impl ConvHost for Host {
    async fn answer(
        &self,
        _ws: &str,
        _space: &str,
        origin: &str,
    ) -> Result<crate::thread::GuestAnswer, steve_modules::gateway::GatewayError> {
        self.answered.lock().unwrap().push(origin.into());
        Ok("以值班小运的身份回答".into())
    }
    fn research_context(&self, _ws: &str, _space: &str, _origin: &str) -> String {
        "这次的问题来自渠道「运维群」".into()
    }
    fn said(&self, _ws: &str, space: &str, id: &str) {
        self.said.lock().unwrap().push((space.into(), id.into()));
        self.said_notify.notify_waiters();
    }
}

/// The router answers with `f(message)` and records the prompts it saw.
fn router(
    k: &Kit,
    seen: Arc<Mutex<Vec<String>>>,
    f: impl Fn(&str) -> Value + Send + Sync + 'static,
) {
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            seen.lock().unwrap().push(p.to_string());
            let m = p
                .lines()
                .rfind(|l| l.starts_with("User message: "))
                .and_then(|l| serde_json::from_str::<String>(&l["User message: ".len()..]).ok())
                .unwrap_or_default();
            Ok(f(&m).to_string())
        } else if p.starts_with("You are Steve") {
            Ok(r#"{"thought":"想","answer":"主线的回答","offers":null}"#.into())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
}

async fn settle(k: &Kit, space: &str, n: usize) -> Vec<Message> {
    let mut ms = Vec::new();
    steve_runtime::testkit::eventually_sync(
        steve_runtime::testkit::on_timeout(|| async {
            format!(
                "waited for {n}: {:#?}",
                k.db().messages_in(WS, space, 200).unwrap()
            )
        }),
        || {
            ms = k.db().messages_in(WS, space, 200).unwrap();
            ms.len() >= n
        },
    )
    .await;
    ms
}

/// Someone else speaking in a group (not the owner: what they ask for waits for the owner's yes).
fn guest(research: bool, items: bool) -> Conv {
    Conv {
        owner_only: false,
        space: SPACE.into(),
        research,
        items,
        start: false,
        hands_on: false,
    }
}

fn turn(k: &Kit, text: &str, c: Conv) -> String {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    k.core
        .say_in(
            WS,
            c,
            text,
            &json!({"chan": {"message": format!("cm_x_{n}"), "space_name": "运维群", "sender": "李雷", "provider": "飞书"}}),
        )
        .unwrap()
}

#[tokio::test]
async fn main_channel_turns_report_outcomes_without_using_the_hosts_voice() {
    let k = Kit::new();
    let host = Arc::new(Host::default());
    k.core.set_conv_host(host.clone());
    router(
        &k,
        Arc::new(Mutex::new(vec![])),
        |_| json!({"kind": "answer", "confidence": 1}),
    );
    let origin = k
        .core
        .say_in(
            WS,
            Conv::main(),
            "聊聊磁盘",
            &json!({"chan": {"message": "cm_web", "web": true}}),
        )
        .unwrap();
    let ms = settle(&k, crate::thread::MAIN, 2).await;
    assert_eq!(ms[1].text, "主线的回答");
    assert_eq!(ms[1].meta["origin"], origin);
    host.wait_said(crate::thread::MAIN, &ms[1].id).await;
    let mut expected = vec![(crate::thread::MAIN.to_string(), ms[1].id.clone())];
    assert_eq!(host.said.lock().unwrap().clone(), expected);
    assert!(host.answered.lock().unwrap().is_empty());

    // The same hook handles failure and stop receipts, including system messages.
    for outcome in ["error", "stopped"] {
        let mut meta = json!({"origin": origin, "system": true});
        meta[outcome] = json!(true);
        let id = k
            .core
            .post(WS, crate::thread::MAIN, outcome, None, Some(&meta))
            .unwrap();
        expected.push((crate::thread::MAIN.into(), id));
    }
    assert_eq!(host.said.lock().unwrap().clone(), expected);

    // Ordinary main-conversation turns and an unscoped note never reach the host.
    let ordinary = k
        .db()
        .message_add_in(WS, crate::thread::MAIN, "me", "你好", None, &json!({}))
        .unwrap();
    for meta in [
        json!({"onboard": true}),
        json!({"notice": {"kind": "system", "level": "info", "ref": "ntc_test"}}),
        json!({"origin": ordinary}),
        json!({"origin": "missing"}),
    ] {
        k.core
            .post(WS, crate::thread::MAIN, "你好", None, Some(&meta))
            .unwrap();
    }
    assert_eq!(host.said.lock().unwrap().clone(), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_main_channel_turn_during_routing_or_queueing_reports_its_origin() {
    for stop_kind in ["routing", "queued_run"] {
        let queued = stop_kind == "queued_run";
        let k = Kit::new();
        let host = Arc::new(Host::default());
        k.core.set_conv_host(host.clone());
        let store = k.db().store().clone();
        router(
            &k,
            Arc::new(Mutex::new(vec![])),
            move |_| json!({"kind": "answer", "confidence": 1}),
        );
        if queued {
            store.maintenance_set(true).unwrap();
        } else {
            *k.gw.slow.lock().unwrap() = Some(("You are the router", Duration::from_secs(30)));
        }
        let origin = k
            .core
            .say_in(
                WS,
                Conv::main(),
                "慢慢答",
                &json!({"chan": {"message": format!("cm_web_{stop_kind}"), "web": true}}),
            )
            .unwrap();
        if queued {
            let task = store
                .read(|r| steve_store::thread::tasks_of_origin(r, &origin))
                .unwrap()
                .remove(0);
            assert!(k.core.stop_run(WS, &task.id).unwrap());
            assert!(!k.core.stop_run(WS, &task.id).unwrap());
        } else {
            steve_runtime::testkit::eventually_sync(
                "The gateway has received the routing request.",
                || {
                    k.gw.calls
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|p| p.starts_with("You are the router"))
                },
            )
            .await;
            assert!(k.core.stop(WS).unwrap());
        }
        let ms = settle(&k, crate::thread::MAIN, 2).await;
        assert_eq!(ms[1].meta["origin"], origin);
        assert_eq!(ms[1].meta["stopped"], true);
        host.wait_said(crate::thread::MAIN, &ms[1].id).await;
        let said = host.said.lock().unwrap().clone();
        assert_eq!(said, [(crate::thread::MAIN.into(), ms[1].id.clone())]);
        k.db().store().maintenance_set(false).unwrap();
        steve_runtime::testkit::eventually_sync("The main conversation is no longer busy.", || {
            !k.core.main_busy(WS).unwrap()
        })
        .await;
        let said = host.said.lock().unwrap().clone();
        assert_eq!(said, [(crate::thread::MAIN.into(), ms[1].id.clone())]);
        assert_eq!(k.db().messages(WS).unwrap().len(), 2, "one stop receipt");
    }
}

#[tokio::test]
async fn guest_turns_are_routed_and_answered_in_their_own_conversation() {
    let k = Kit::new();
    let host = Arc::new(Host::default());
    assert!(k.core.set_conv_host(host.clone()));
    let seen = Arc::new(Mutex::new(vec![]));
    router(&k, seen.clone(), |m| {
        if m.contains("以后") {
            json!({"kind": "config", "confidence": 0.9, "signals": [], "title": "", "goal": "", "bot": "steve"})
        } else {
            json!({"kind": "answer", "confidence": 0.9, "signals": ["question"], "title": "", "goal": "", "bot": "steve"})
        }
    });
    let a = turn(&k, "部署挂了怎么办", guest(true, true));
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(ms[0].author, "me");
    assert_eq!(ms[1].author, "steve");
    assert_eq!(
        ms[1].text, "以值班小运的身份回答",
        "the host's voice, not the main bot's"
    );
    assert_eq!(ms[1].meta["origin"], json!(a));
    assert_eq!(*host.answered.lock().unwrap(), std::slice::from_ref(&a));
    host.wait_said(SPACE, &ms[1].id).await;
    let said = host.said.lock().unwrap().clone();
    assert_eq!(said, [(SPACE.to_string(), ms[1].id.clone())]);
    assert!(
        k.db().messages(WS).unwrap().is_empty(),
        "the web conversation is untouched"
    );

    // a follow-up continues the same conversation: the router sees the first exchange
    let b = turn(&k, "以后都直接回滚吧", guest(true, true));
    let ms = settle(&k, SPACE, 4).await;
    let p = seen.lock().unwrap().last().cloned().unwrap();
    assert!(
        p.contains("部署挂了怎么办") && p.contains("以值班小运的身份回答"),
        "{p}"
    );
    // configuration never comes from a chat
    assert_eq!(ms[3].meta["steps"]["route"]["kind"], "answer");
    assert_eq!(ms[3].meta["steps"]["route"]["guard"], "guest");
    assert!(ms[3].meta.get("proposal").is_none());
    assert_eq!(ms[3].meta["origin"], json!(b));

    // “#ST-n …” and /汇报 are ordinary text there
    turn(&k, "/汇报", guest(true, true));
    let ms = settle(&k, SPACE, 6).await;
    assert_eq!(ms[5].text, "以值班小运的身份回答");
}

#[tokio::test]
async fn work_from_a_chat_becomes_an_item_only_when_the_host_allows_it() {
    let k = Kit::new();
    let host = Arc::new(Host::default());
    k.core.set_conv_host(host.clone());
    let seen = Arc::new(Mutex::new(vec![]));
    router(
        &k,
        seen,
        |_| json!({"kind": "item", "confidence": 0.95, "signals": ["explicit", "change"], "title": "修告警脚本", "goal": "把告警脚本的阈值修好", "bot": "steve", "reply": "好，交给它了。"}),
    );
    let before = k.db().items(WS).unwrap().len();
    // a space with outside members: answered in place, the work offered to you in the conversation
    turn(&k, "把告警脚本修一下", guest(false, false));
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(k.db().items(WS).unwrap().len(), before);
    assert_eq!(ms[1].item_id, None);
    assert_eq!(ms[1].meta["offers"][0]["title"], "修告警脚本");
    assert_eq!(ms[1].meta["steps"]["route"]["guard"], "guest");

    // an internal space with a non-owner sender: opens an item-less proposal card first, with zero pre-created items
    let mid = turn(&k, "把告警脚本修一下", guest(true, true));
    let ms = settle(&k, SPACE, 4).await;
    assert_eq!(
        ms[3].item_id, None,
        "non-owner chat proposal must not pre-create item"
    );
    assert_eq!(k.db().items(WS).unwrap().len(), before);
    let open: Vec<_> = k
        .db()
        .decisions_open(WS)
        .unwrap()
        .into_iter()
        .filter(|d| {
            d.kind == "propose"
                && d.subject_type == steve_types::ITEM_PROPOSAL_SUBJECT_TYPE
                && d.item_id.is_none()
        })
        .collect();
    assert_eq!(
        open.len(),
        1,
        "one item-less item_proposal card asks you first"
    );
    // your approval, however much was said since, creates & starts it with the conversation it came from
    for n in 0..210 {
        k.db()
            .message_add_in(WS, SPACE, "me", &format!("闲聊 {n}"), None, &json!({}))
            .unwrap();
    }
    let resolved = k.core.resolve(&open[0].id, "create", "", "me").unwrap();
    let id = resolved.result["item_id"]
        .as_str()
        .expect("approved chat proposal must record created item_id")
        .to_owned();
    let ti = k
        .db()
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, &id))
        .unwrap()
        .unwrap();
    assert_eq!(ti.origin_message_id, mid);
    let it = k.db().item(&id).unwrap().unwrap();
    assert_eq!(it.origin, "inferred");
    assert_eq!(it.source.1, steve_types::ItemSourceKind::ChatProposal);
    let ses = k.db().store().sessions().of_item(&id).unwrap();
    assert_eq!(ses.len(), 1, "it runs now");
    let first =
        k.rt.prompts_of(&ses[0].id)
            .first()
            .cloned()
            .unwrap_or_default();
    assert!(
        first.contains("把告警脚本修一下") && first.contains("运维群"),
        "{first}"
    );
    // you asking in the same group: the work starts
    let mine = turn(
        &k,
        "把告警脚本也改一下",
        Conv {
            start: true,
            ..guest(true, true)
        },
    );
    let mut own = None;
    steve_runtime::testkit::eventually_sync(
        "The owner's conversation is bound to its new item.",
        || {
            own = steve_store::core_fixture::thread::conversation_item(k.db().store(), &mine);
            own.is_some()
        },
    )
    .await;
    let own = own.expect("your item");
    assert_ne!(own, id);
    assert_eq!(
        k.db().item(&own).unwrap().unwrap().source.1,
        steve_types::ItemSourceKind::Chat
    );
    assert!(
        k.db()
            .store()
            .decisions()
            .of_item(&own)
            .unwrap()
            .iter()
            .all(|d| d.kind != "propose")
    );
    assert_eq!(
        k.db()
            .store()
            .read(|r| steve_store::thread::dispatch_by_item(r, &own))
            .unwrap()
            .unwrap()
            .origin_message_id,
        mine
    );
    let announce_msg = k
        .db()
        .messages_in(WS, SPACE, 200)
        .unwrap()
        .into_iter()
        .find(|m| m.item_id.as_deref() == Some(id.as_str()) && m.meta["origin"] == json!(mid))
        .expect("approved proposal announcement message in SPACE");
    assert_eq!(
        ti.reply_message_id.as_deref(),
        Some(announce_msg.id.as_str())
    );
    host.wait_said(SPACE, &announce_msg.id).await;
    let said = host.said.lock().unwrap().clone();
    assert!(
        said.iter()
            .any(|(s, m)| s == SPACE && *m == announce_msg.id)
    );
    // flow-back goes to the chat's conversation, not the web's
    crate::thread::flowback::flow(
        k.db(),
        &id,
        crate::thread::flowback::Update {
            kind: "done",
            text: "ST 完成".into(),
            decision: None,
            reference: None,
            full: false,
        },
    )
    .unwrap();
    assert!(k.db().messages(WS).unwrap().is_empty());
    let ms = k.db().messages_in(WS, SPACE, 200).unwrap();
    assert!(ms.iter().any(|m| m.meta["card"]["item"] == json!(id)));
}

#[tokio::test]
async fn the_owners_private_chat_answers_with_tools() {
    use crate::testkit::{FakeResearch, Step};
    let k = Kit::new();
    let host = Arc::new(Host::default());
    assert!(k.core.set_conv_host(host.clone()));
    let fr = FakeResearch::new(vec![Step::Text("在跑 2 个会话。")]);
    assert!(k.core.set_researcher(fr.clone()));
    router(
        &k,
        Arc::new(Mutex::new(vec![])),
        |_| json!({"kind": "answer", "confidence": 0.9, "signals": ["question"], "title": "", "goal": "", "bot": "steve"}),
    );
    let item = k.item("run", "执行", None);
    let mine = Conv {
        owner_only: true,
        ..guest(true, true)
    };
    k.core
        .say_in(
            WS,
            mine,
            &format!("{item} 现在怎么样"),
            &json!({"chan": {"message": "cm_me", "owner_only": true}}),
        )
        .unwrap();
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(ms[1].meta["steps"]["route"]["kind"], "research");
    assert_eq!(ms[1].meta["steps"]["route"]["guard"], "owner");
    assert!(
        host.answered.lock().unwrap().is_empty(),
        "no tool-less answer"
    );
    let seen = fr.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "a run with tools");
    assert!(
        seen[0].context.contains("对话提到的事项（已读取）"),
        "{}",
        seen[0].context
    );
}

#[tokio::test]
async fn a_shared_chat_gets_no_items_read_up_front() {
    use crate::testkit::{FakeResearch, Step};
    let k = Kit::new();
    let host = Arc::new(Host::default());
    assert!(k.core.set_conv_host(host.clone()));
    let fr = FakeResearch::new(vec![Step::Text("查不到。")]);
    assert!(k.core.set_researcher(fr.clone()));
    router(
        &k,
        Arc::new(Mutex::new(vec![])),
        |_| json!({"kind": "research", "confidence": 0.9, "signals": ["lookup"], "title": "", "goal": "", "bot": "steve"}),
    );
    let item = k.item("run", "执行", None);
    turn(&k, &format!("{item} 现在怎么样"), guest(true, true));
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(ms[1].meta["steps"]["route"]["kind"], "research");
    let seen = fr.seen.lock().unwrap().clone();
    assert!(
        !seen[0].context.contains("对话提到的事项"),
        "{}",
        seen[0].context
    );
}

/// A run has the owner's own access only where the instance's owner asks and they alone read the
/// answer; the router hears about the Hub's machine in Steve's own conversation only.
#[tokio::test]
async fn only_the_owner_alone_gets_a_run_with_their_own_access() {
    use crate::testkit::{FakeResearch, Step};
    use crate::thread::MAIN;
    const MACHINE: &str = "acts on the machine the Hub runs on";
    let k = Kit::new();
    let host = Arc::new(Host::default());
    assert!(k.core.set_conv_host(host.clone()));
    let fr = FakeResearch::new(vec![Step::Text("看过了。")]);
    assert!(k.core.set_researcher(fr.clone()));
    let prompts = Arc::new(Mutex::new(vec![]));
    router(
        &k,
        prompts.clone(),
        |_| json!({"kind": "research", "confidence": 0.9, "signals": ["lookup"], "title": "", "goal": "", "bot": "steve"}),
    );
    let full = |n: usize| fr.seen.lock().unwrap()[n].full;
    /* what the router was told when it routed `text` (a plain question is not routed at all) */
    let told = |text: &str| {
        let ps = prompts.lock().unwrap();
        ps.iter()
            .rfind(|p| p.contains(text))
            .map(|p| p.contains(MACHINE))
    };
    let mine = || Conv {
        owner_only: true,
        ..guest(true, true)
    };
    let private1 = json!({"chan": {"message": "cm_me_1", "owner_only": true}});
    let private2 = json!({"chan": {"message": "cm_me_2", "owner_only": true}});

    /* an instance with one user: whoever writes in Steve's own conversation is the owner */
    assert!(k.db().store().users().count().unwrap() <= 1);
    k.core
        .say(WS, "把下载目录里的截图归到一个文件夹", &[])
        .unwrap();
    settle(&k, MAIN, 2).await;
    assert!(full(0));
    assert_eq!(told("归到一个文件夹"), Some(true));
    k.core
        .say_in(WS, mine(), "把桌面上的截图也归进去", &private1)
        .unwrap();
    settle(&k, SPACE, 2).await;
    assert!(full(1), "the owner's private chat");
    assert_ne!(
        told("也归进去"),
        Some(true),
        "a chat is not Steve's own conversation"
    );
    turn(&k, "把服务器上的日志清一下", guest(true, true));
    settle(&k, SPACE, 4).await;
    assert!(!full(2), "a shared chat stays read-only");
    assert_eq!(told("日志清一下"), Some(false));

    /* several users: the owner, by role */
    let users = k.db().store().users();
    let owner = users.create("local:lee", "Lee", None, "owner").unwrap();
    let member = users.create("local:sam", "Sam", None, "member").unwrap();
    k.core
        .say_as(WS, Some(&owner), "装一下 ripgrep", &[], &[])
        .unwrap();
    settle(&k, MAIN, 4).await;
    assert!(full(3));
    k.core
        .say_as(WS, Some(&member), "装一下 fd", &[], &[])
        .unwrap();
    settle(&k, MAIN, 6).await;
    assert!(!full(4), "a member reads, as before");
    assert_eq!(
        told("装一下 fd"),
        Some(true),
        "the conversation is the same; the run is not"
    );
    k.core.say(WS, "装一下 jq", &[]).unwrap();
    settle(&k, MAIN, 8).await;
    assert!(!full(5), "nobody in particular is not the owner");
    k.core.say_in(WS, mine(), "装一下 bat", &private2).unwrap();
    settle(&k, SPACE, 6).await;
    assert!(!full(6));
    assert_eq!(fr.seen.lock().unwrap().len(), 7);
}

/// A host whose model reaches for a tool its answer may not use: a request that needs the machine
/// (“看下我现在磁盘情况”). The channel's composer reports it in its own words around the gateway's.
#[derive(Default)]
struct NeedsTools {
    answered: Mutex<usize>,
    said: Mutex<Vec<(String, String)>>,
    said_notify: tokio::sync::Notify,
}

impl NeedsTools {
    async fn wait_said(&self, space: &str, id: &str) {
        wait_said(&self.said, &self.said_notify, space, id).await;
    }
}

#[async_trait::async_trait]
impl ConvHost for NeedsTools {
    async fn answer(
        &self,
        _ws: &str,
        _space: &str,
        _origin: &str,
    ) -> Result<crate::thread::GuestAnswer, steve_modules::gateway::GatewayError> {
        *self.answered.lock().unwrap() += 1;
        Err(steve_modules::gateway::GatewayError::NeedsTools)
    }
    fn research_context(&self, _ws: &str, _space: &str, _origin: &str) -> String {
        String::new()
    }
    fn said(&self, _ws: &str, space: &str, id: &str) {
        self.said.lock().unwrap().push((space.into(), id.into()));
        self.said_notify.notify_waiters();
    }
}

fn needs_tools_router(k: &Kit) {
    router(
        k,
        Arc::new(Mutex::new(vec![])),
        |_| json!({"kind": "answer", "confidence": 0.9, "signals": ["question"], "title": "看磁盘", "goal": "看看这台机器的磁盘用量", "bot": "steve"}),
    );
}

/// Your own trigger word asked for something only the machine can tell; the answer has no tools,
/// its model reached for one and the call refused it. Before, that failure ended in the log only.
/// Now the question becomes an item a Bot runs, once, said in the conversation (and so in the chat).
#[tokio::test]
async fn an_answer_that_needs_tools_is_handed_to_an_item_once() {
    let k = Kit::new();
    let host = Arc::new(NeedsTools::default());
    assert!(k.core.set_conv_host(host.clone()));
    needs_tools_router(&k);
    let before = k.db().items(WS).unwrap().len();
    // your own trigger word
    let mine = Conv {
        start: true,
        hands_on: true,
        ..guest(true, true)
    };
    let mid = turn(&k, "看下我现在磁盘情况", mine);
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(
        *host.answered.lock().unwrap(),
        0,
        "tool-needing trigger request is preflighted without a tool-less probe"
    );
    let id = ms[1].item_id.clone().expect("handed to an item");
    assert_eq!(k.db().items(WS).unwrap().len(), before + 1);
    assert!(
        ms[1].text.contains(&id) && ms[1].text.contains("跑命令"),
        "says why: {}",
        ms[1].text
    );
    assert_eq!(ms[1].meta["origin"], json!(mid));
    assert_eq!(ms[1].meta["handoff"]["why"], "needs_tools");
    let it = k.db().item(&id).unwrap().unwrap();
    assert_eq!(
        it.source.1,
        steve_types::ItemSourceKind::Chat,
        "yours: the work starts"
    );
    assert_eq!(k.db().goal(&id).unwrap(), "看下我现在磁盘情况");
    let placement = k
        .db()
        .store()
        .read(|r| steve_store::bot_dispatch::initial(r, &id))
        .unwrap()
        .expect("handoff records the chosen Bot");
    assert_eq!(
        it.bot_id.as_deref(),
        Some(placement.explanation.bot.as_str())
    );
    assert_eq!(
        k.db()
            .store()
            .read(|r| steve_store::thread::dispatch_by_item(r, &id))
            .unwrap()
            .unwrap()
            .origin_message_id,
        mid
    );
    let log = k
        .db()
        .store()
        .read(|r| steve_store::thread::receipt_by_origin(r, &mid))
        .unwrap()
        .unwrap();
    assert_eq!(log.route_outcome.as_deref(), Some("needs_tools"));
    assert_eq!(log.item_id.as_deref(), Some(id.as_str()));
    // the announcement reaches the chat through the host, like any item made there
    host.wait_said(SPACE, &ms[1].id).await;
    let said = host.said.lock().unwrap().clone();
    assert!(said.iter().any(|(s, m)| s == SPACE && m == &ms[1].id));

    // once: durable dispatch ref prevents creating a second item for the same origin
    let existing = k
        .db()
        .store()
        .write(|w| {
            steve_store::thread::claim_dispatch(
                w,
                WS,
                &mid,
                "create_item",
                false,
                crate::util::now(),
            )
        })
        .unwrap();
    assert!(matches!(
        existing,
        steve_store::DispatchClaim::Existing(ref d) if d.target_item_id.as_deref() == Some(id.as_str())
    ));
    assert_eq!(k.db().items(WS).unwrap().len(), before + 1);
}

/// Where a turn may not become an item (a chat with outside members), a request that needs tools
/// is not dropped either: the conversation says why in plain words and what to do, marked as a
/// failure so the chat hears of it.
#[tokio::test]
async fn an_answer_that_needs_tools_where_no_item_may_be_made_says_why() {
    let k = Kit::new();
    let host = Arc::new(NeedsTools::default());
    assert!(k.core.set_conv_host(host.clone()));
    needs_tools_router(&k);
    let before = k.db().items(WS).unwrap().len();
    let mine = Conv {
        start: true,
        hands_on: true,
        ..guest(true, false)
    };
    turn(&k, "看下我现在磁盘情况", mine);
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(k.db().items(WS).unwrap().len(), before);
    assert_eq!(ms[1].item_id, None);
    assert_eq!(ms[1].text, crate::thread::handoff::NEEDS_TOOLS_HERE);
    assert_eq!(ms[1].meta["error"], true);
    host.wait_said(SPACE, &ms[1].id).await;
    let said = host.said.lock().unwrap().clone();
    assert!(said.iter().any(|(s, m)| s == SPACE && m == &ms[1].id));
}

/// A turn that is not a trigger word on the owner's account (a Bot's chat, where items are
/// allowed) is not handed to an item on its own when its answer needs tools: it stays a failed
/// answer that says why, as before; “做成事项” is the way to make one.
#[tokio::test]
async fn an_answer_that_needs_tools_in_a_bots_chat_is_not_made_an_item() {
    let k = Kit::new();
    let host = Arc::new(NeedsTools::default());
    assert!(k.core.set_conv_host(host.clone()));
    needs_tools_router(&k);
    let before = k.db().items(WS).unwrap().len();
    let mid = turn(
        &k,
        "看下我现在磁盘情况",
        Conv {
            start: true,
            ..guest(true, true)
        },
    );
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(*host.answered.lock().unwrap(), 1);
    assert_eq!(
        k.db().items(WS).unwrap().len(),
        before,
        "no item on its own"
    );
    assert_eq!(ms[1].item_id, None);
    assert_eq!(ms[1].text, crate::thread::handoff::NEEDS_TOOLS_HERE);
    assert_eq!(ms[1].meta["error"], true);
    let log = k
        .db()
        .store()
        .read(|r| steve_store::thread::receipt_by_origin(r, &mid))
        .unwrap()
        .unwrap();
    assert_eq!(log.item_id, None);
}

/// The router's clarifying question (with options the chat would get spelled out) is never put to a
/// guest conversation: the host answers in its own words instead.
#[tokio::test]
async fn a_guest_never_gets_the_routers_question() {
    let k = Kit::new();
    let host = Arc::new(Host::default());
    assert!(k.core.set_conv_host(host.clone()));
    router(&k, Arc::new(Mutex::new(vec![])), |_| {
        json!({"kind": "ask", "confidence": 0.9, "signals": ["question"], "title": "", "goal": "",
               "bot": "steve", "reply": "你说的“很稳定”具体是指什么？", "options": ["产品", "服务"]})
    });
    let a = turn(&k, "但是真的很稳定", guest(true, true));
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(ms[1].text, "以值班小运的身份回答");
    assert_eq!(ms[1].meta["origin"], json!(a));
    assert!(ms[1].meta.get("ask").is_none(), "{:?}", ms[1].meta);
    assert_eq!(*host.answered.lock().unwrap(), std::slice::from_ref(&a));
}

struct PreparingResearch(tokio::sync::Semaphore);

#[async_trait::async_trait]
impl ConvHost for PreparingResearch {
    async fn answer(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<crate::thread::GuestAnswer, steve_modules::gateway::GatewayError> {
        panic!("research never uses the tool-less answer")
    }
    fn research_context(&self, _: &str, _: &str, _: &str) -> String {
        String::new()
    }
    async fn research_answer(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<crate::thread::GuestAnswer, String> {
        self.0.add_permits(1);
        std::future::pending().await
    }
    fn said(&self, _: &str, _: &str, _: &str) {}
}

#[tokio::test]
async fn stopping_during_research_preparation_keeps_the_result_without_sending_authority() {
    use crate::testkit::{FakeResearch, Step};
    let k = Kit::new();
    let host = Arc::new(PreparingResearch(tokio::sync::Semaphore::new(0)));
    k.core.set_conv_host(host.clone());
    k.core
        .set_researcher(FakeResearch::new(vec![Step::Text("已读到的部分摘要")]));
    router(
        &k,
        Arc::new(Mutex::new(vec![])),
        |_| json!({"kind":"research","confidence":0.99,"signals":["lookup"],"title":"群聊摘要","bot":"steve"}),
    );
    let origin = turn(&k, "总结最近两天", guest(true, true));
    tokio::time::timeout(Duration::from_secs(5), host.0.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let run = k
        .db()
        .store()
        .read(|r| steve_store::thread::tasks_of_origin(r, &origin))
        .unwrap()
        .remove(0);
    assert!(k.core.stop_run(WS, &run.id).unwrap());
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(ms[1].meta["research_result"], "已读到的部分摘要");
    assert_eq!(ms[1].meta["host_reply"]["status"], "ineligible");
    assert!(
        ms[1].meta["host_reply"]["reason"]
            .as_str()
            .unwrap()
            .contains("停止")
    );
    assert_eq!(ms[1].meta["steps"]["research"]["stopped"], "user");
    assert!(ms[1].text.contains("已读到的部分摘要") && ms[1].text.contains("已停下"));
    steve_runtime::testkit::eventually_sync("The stopped research run settles durably.", || {
        k.db()
            .store()
            .read(|r| steve_store::thread::receipt_by_origin(r, &origin))
            .unwrap()
            .is_some_and(|rcpt| rcpt.outcome == "stopped")
    })
    .await;
}

#[tokio::test]
async fn guest_route_and_researcher_failures_omit_owner_config_details() {
    let k = Kit::new();
    let host = Arc::new(Host::default());
    k.core.set_conv_host(host);
    k.gw.set(|_, _| Err(msg("router down")));

    let m1 = turn(&k, "帮忙看看这个", guest(true, false));
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(ms[1].meta["error"], json!(true));
    assert_eq!(ms[1].meta["error_code"], json!("route_failed"));
    assert_eq!(ms[1].text, steve_i18n::t!("core.thread.route_failed_guest"));
    assert!(!ms[1].text.contains("路由模型配置"), "{}", ms[1].text);
    assert_ne!(m1, ms[1].id);

    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({"kind": "research", "confidence": 0.9}).to_string())
        } else {
            Err(msg("unexpected"))
        }
    });
    turn(
        &k,
        "帮我梳理并分析这个系统现在是怎么运作的",
        guest(true, false),
    );
    let ms = settle(&k, SPACE, 4).await;
    assert_eq!(ms[3].meta["error"], json!(true));
    assert_eq!(ms[3].meta["error_code"], json!("researcher_unavailable"));
    assert_eq!(
        ms[3].text,
        steve_i18n::t!("core.thread.researcher_unavailable_guest")
    );
    assert!(!ms[3].text.contains("本机 Node"), "{}", ms[3].text);
}

#[tokio::test]
async fn owner_command_in_non_owner_only_space_routes_calendar_lookup_to_research() {
    use crate::testkit::{FakeResearch, Step};

    let k = Kit::new();
    let host = Arc::new(Host::default());
    assert!(k.core.set_conv_host(host.clone()));
    let res = FakeResearch::new(vec![Step::Text("今天 14:00 有评审会")]);
    assert!(k.core.set_researcher(res.clone()));

    let routed = Arc::new(Mutex::new(Vec::new()));
    router(&k, routed.clone(), |msg| {
        if msg == "看下我今天的日程" {
            json!({"kind": "research", "confidence": 0.9, "signals": ["lookup"], "title": "看日程", "goal": "", "bot": "steve"})
        } else if msg == "Am I free Thursday afternoon?" {
            json!({"kind": "answer", "confidence": 0.9, "signals": ["lookup", "question"], "title": "Check Thursday availability", "goal": "", "bot": "steve"})
        } else if msg == "帮我改一下明天的日程" {
            json!({"kind": "answer", "confidence": 0.9, "signals": ["lookup", "change"], "title": "改日程", "goal": "", "bot": "steve"})
        } else if msg == "今天天气怎么样？" {
            json!({"kind": "answer", "confidence": 0.9, "signals": ["question"], "title": "", "goal": "", "bot": "steve"})
        } else if msg == "帮我把明天的会议改到周五" {
            json!({"kind": "item", "confidence": 0.95, "signals": ["change"], "title": "改会议时间", "goal": "把明天的会议改到周五", "bot": "steve"})
        } else {
            json!({"kind": "answer", "confidence": 0.9, "signals": ["lookup"], "title": "查上下文", "goal": "", "bot": "steve"})
        }
    });

    // Even when `owner_only == false` (e.g. unverified v2 DM or shared internal chat), an owner
    // `/a` lookup/calendar query with `research: true, hands_on: true` must invoke the router
    // and run research.
    let conv = Conv {
        space: SPACE.into(),
        research: true,
        items: false,
        owner_only: false,
        start: true,
        hands_on: true,
    };
    let m1 = turn(&k, "看下我今天的日程", conv.clone());
    let ms = settle(&k, SPACE, 2).await;
    assert_eq!(ms[1].meta["origin"], json!(m1));
    assert_eq!(
        ms[1].meta["research_result"],
        json!("今天 14:00 有评审会"),
        "{:?}",
        ms[1].meta
    );
    assert!(
        host.answered.lock().unwrap().is_empty(),
        "calendar lookup should run research rather than tool-less answer: {:?}",
        host.answered.lock().unwrap()
    );
    assert_eq!(
        routed.lock().unwrap().len(),
        1,
        "short owner `/a` lookup must consult the router"
    );

    // Non-pure-question phrasing routed as `"answer"` with `"lookup"` signal (and no work
    // signal) still upgrades from `"answer"` to `"research"`.
    *res.script.lock().unwrap() = vec![Step::Text("今天只有一场会")];
    let m2 = turn(&k, "帮我看下今天的日程", conv.clone());
    let ms = settle(&k, SPACE, 4).await;
    assert_eq!(ms[3].meta["origin"], json!(m2));
    assert_eq!(ms[3].meta["research_result"], json!("今天只有一场会"));

    // Machine-tool requests consult the router (no regex bypass), do not upgrade to research,
    // and preflight in `answer()` deterministically to `NEEDS_TOOLS_HERE` (0 tool-less probes).
    let before_machine = routed.lock().unwrap().len();
    turn(&k, "看下我现在磁盘情况", conv.clone());
    let ms = settle(&k, SPACE, 6).await;
    assert_eq!(ms[5].text, crate::thread::handoff::NEEDS_TOOLS_HERE);
    assert_eq!(ms[5].meta["error"], json!(true));
    assert!(host.answered.lock().unwrap().is_empty());
    assert_eq!(routed.lock().unwrap().len(), before_machine + 1);

    // Plain short question (`signals: ["question"]`, no `"lookup"`) in a non-owner-only
    // space must stay on the lightweight `answer` path rather than escalating to `research`.
    *res.script.lock().unwrap() = vec![Step::Text("should not run research")];
    let m4 = turn(&k, "今天天气怎么样？", conv.clone());
    let ms = settle(&k, SPACE, 8).await;
    assert_eq!(ms[7].meta["origin"], json!(m4));
    assert!(
        ms[7].meta.get("research_result").is_none(),
        "plain short question in non-owner-only space must not run research: {:?}",
        ms[7].meta
    );
    assert_eq!(
        host.answered.lock().unwrap().as_slice(),
        std::slice::from_ref(&m4),
        "plain short question should use lightweight host.answer"
    );

    // Requests carrying a `"change"` work signal alongside `"lookup"` must NOT upgrade to research,
    // and `kind: "item"` with `items: true` continues creating an item.
    *res.script.lock().unwrap() = vec![Step::Text("should not run research on change")];
    let m5 = turn(&k, "帮我改一下明天的日程", conv.clone());
    let ms = settle(&k, SPACE, 10).await;
    assert_eq!(ms[9].meta["origin"], json!(m5));
    assert!(
        ms[9].meta.get("research_result").is_none(),
        "change signal must prevent lookup research upgrade: {:?}",
        ms[9].meta
    );
    assert_eq!(host.answered.lock().unwrap().as_slice(), &[m4, m5]);

    // Owner `/a` summary & doc lookup queries MUST route to research when router emits `"lookup"`.
    for (idx, q) in [
        "总结一下这个群里最近1000条消息",
        "回顾今天群里聊了什么",
        "查下飞书文档里的发布方案",
    ]
    .iter()
    .enumerate()
    {
        let expected_msgs = 12 + idx * 2;
        *res.script.lock().unwrap() = vec![Step::Text("已汇总")];
        let mid = turn(&k, q, conv.clone());
        let ms = settle(&k, SPACE, expected_msgs).await;
        assert_eq!(ms[expected_msgs - 1].meta["origin"], json!(mid));
        assert_eq!(
            ms[expected_msgs - 1].meta["research_result"],
            json!("已汇总"),
            "expected research route for {q:?}: {:?}",
            ms[expected_msgs - 1].meta
        );
    }

    // Obvious greeting stays lightweight with 0 router calls.
    let before_obvious = routed.lock().unwrap().len();
    let m_bye = turn(&k, "谢谢", conv.clone());
    let ms = settle(&k, SPACE, 18).await;
    assert_eq!(ms[17].meta["origin"], json!(m_bye));
    assert_eq!(routed.lock().unwrap().len(), before_obvious);
    assert_eq!(host.answered.lock().unwrap().len(), 3);

    // Explicit `kind: "item"` when `items: true` still creates an item.
    let items_before = k.db().items(WS).unwrap().len();
    let m_item = turn(
        &k,
        "帮我把明天的会议改到周五",
        Conv {
            items: true,
            ..conv.clone()
        },
    );
    let ms = settle(&k, SPACE, 20).await;
    assert_eq!(ms[19].meta["origin"], json!(m_item));
    assert_eq!(k.db().items(WS).unwrap().len(), items_before + 1);

    // Reverse assertion (`owner_only: true`): even when the router returns `"answer"` without
    // `"lookup"`, `for_owner` upgrades it to research instead of using tool-less `host.answer`.
    let before_owner_only = routed.lock().unwrap().len();
    *res.script.lock().unwrap() = vec![Step::Text("私聊日程")];
    let m_owner_only = turn(
        &k,
        "今天天气怎么样？",
        Conv {
            owner_only: true,
            ..conv.clone()
        },
    );
    let ms = settle(&k, SPACE, 22).await;
    assert_eq!(routed.lock().unwrap().len(), before_owner_only + 1);
    assert_eq!(ms[21].meta["origin"], json!(m_owner_only));
    assert_eq!(ms[21].meta["research_result"], json!("私聊日程"));
    assert_eq!(host.answered.lock().unwrap().len(), 3);

    // Reverse assertion (`hands_on: false`): `"answer"` with `"lookup"` signal stays on
    // lightweight tool-less `answer` rather than upgrading to research.
    let before_non_hands_on = routed.lock().unwrap().len();
    let answered_before_hands_off = host.answered.lock().unwrap().len();
    *res.script.lock().unwrap() = vec![Step::Text("should not run research when hands_on=false")];
    let m_non_hands_on = turn(
        &k,
        "帮我看下今天的日程",
        Conv {
            hands_on: false,
            ..conv.clone()
        },
    );
    let ms = settle(&k, SPACE, 24).await;
    assert_eq!(routed.lock().unwrap().len(), before_non_hands_on + 1);
    assert_eq!(ms[23].meta["origin"], json!(m_non_hands_on));
    assert!(ms[23].meta.get("research_result").is_none());
    assert_eq!(
        host.answered.lock().unwrap().len(),
        answered_before_hands_off + 1
    );
    assert_eq!(host.answered.lock().unwrap().last(), Some(&m_non_hands_on));

    // English `lookup` query: calls the router (`routed.len() + 1`), and upgrades
    // `kind: "answer"` + `signals: ["lookup", "question"]` to research.
    let before_en = routed.lock().unwrap().len();
    let answered_before_en = host.answered.lock().unwrap().len();
    *res.script.lock().unwrap() = vec![Step::Text("Free after 15:00")];
    let m_en = turn(&k, "Am I free Thursday afternoon?", conv);
    let ms = settle(&k, SPACE, 26).await;
    assert_eq!(routed.lock().unwrap().len(), before_en + 1);
    assert_eq!(ms[25].meta["origin"], json!(m_en));
    assert_eq!(ms[25].meta["research_result"], json!("Free after 15:00"));
    assert_eq!(host.answered.lock().unwrap().len(), answered_before_en);
}

#[tokio::test]
async fn skip_workspace_context_omits_hub_chat_context_for_space_only_research() {
    use crate::testkit::{FakeResearch, Step};

    #[derive(Default)]
    struct SpaceOnlyHost {
        skip: Mutex<bool>,
    }

    #[async_trait::async_trait]
    impl ConvHost for SpaceOnlyHost {
        async fn answer(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<crate::thread::GuestAnswer, steve_modules::gateway::GatewayError> {
            Ok("inline".into())
        }
        fn research_context(&self, _: &str, _: &str, _: &str) -> String {
            "<steve_im_context>SPACE_ONLY_HOST_CTX</steve_im_context>".into()
        }
        fn skip_workspace_context(&self, _: &str, _: &str, _: &str) -> bool {
            *self.skip.lock().unwrap()
        }
        fn said(&self, _: &str, _: &str, _: &str) {}
    }

    struct WorkspaceChatCtx;
    impl steve_modules::context::PromptContext for WorkspaceChatCtx {
        fn session(
            &self,
            _: &steve_store::Store,
            _: &str,
            _: &crate::repo::Item,
        ) -> Option<steve_modules::context::SessionPrompt> {
            None
        }
        fn chat(
            &self,
            _: &steve_store::Store,
            _: &str,
            _: &steve_store::base::Viewer,
            _: &str,
        ) -> Option<steve_modules::context::ChatCtx> {
            Some(steve_modules::context::ChatCtx {
                text: "WORKSPACE_SECRET_CHAT_CONTEXT".into(),
                cites: vec![],
            })
        }
    }

    let k = Kit::new();
    let mut reg = steve_modules::Registry::new();
    reg.prompt_context(Box::new(WorkspaceChatCtx));
    k.core.attach_modules(steve_modules::Modules::new(
        k.db().store().clone(),
        k.core.module_gateway(),
        reg,
    ));
    let host = Arc::new(SpaceOnlyHost {
        skip: Mutex::new(true),
    });
    assert!(k.core.set_conv_host(host.clone()));
    let res = FakeResearch::new(vec![Step::Text("ok1")]);
    assert!(k.core.set_researcher(res.clone()));
    router(
        &k,
        Arc::new(Mutex::new(vec![])),
        |_| json!({"kind": "answer", "confidence": 0.9, "signals": ["lookup"], "title": "总结", "goal": "", "bot": "steve"}),
    );

    let conv = Conv {
        space: SPACE.into(),
        research: true,
        items: false,
        owner_only: false,
        start: true,
        hands_on: true,
    };
    turn(&k, "总结一下这个群里最近1000条消息", conv.clone());
    let _ = settle(&k, SPACE, 2).await;

    *host.skip.lock().unwrap() = false;
    *res.script.lock().unwrap() = vec![Step::Text("ok2")];
    turn(&k, "总结一下这个群里最近1000条消息", conv);
    let _ = settle(&k, SPACE, 4).await;

    let seen = res.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0].context.trim(),
        "<steve_im_context>SPACE_ONLY_HOST_CTX</steve_im_context>",
        "skip_workspace_context=true must omit workspace bot/project chat_context: {}",
        seen[0].context
    );
    assert!(!seen[0].context.contains("WORKSPACE_SECRET_CHAT_CONTEXT"));
    assert!(seen[1].context.contains("SPACE_ONLY_HOST_CTX"));
    assert!(
        seen[1].context.contains("WORKSPACE_SECRET_CHAT_CONTEXT"),
        "skip_workspace_context=false must include workspace chat_context: {}",
        seen[1].context
    );
}

#[tokio::test]
async fn must_2_non_owner_channel_space_does_not_reuse_or_persist_resume_session() {
    use crate::testkit::{FakeResearch, Step};

    let k = Kit::new();
    let host = Arc::new(Host::default());
    assert!(k.core.set_conv_host(host));
    let res = FakeResearch::new(vec![Step::Text("第一轮结论")]);
    assert!(k.core.set_researcher(res.clone()));
    router(
        &k,
        Arc::new(Mutex::new(vec![])),
        |_| json!({"kind": "research", "confidence": 0.95, "signals": ["lookup"]}),
    );

    let conv = Conv {
        space: SPACE.into(),
        research: true,
        items: false,
        owner_only: false,
        start: true,
        hands_on: true,
    };
    let _m1 = turn(&k, "总结一下这个群里最近1000条消息", conv.clone());
    let _ = settle(&k, SPACE, 2).await;

    let receipt = k
        .db()
        .store()
        .read(|rd| steve_store::thread::last_resumable_receipt(rd, WS, SPACE))
        .unwrap();
    assert!(
        receipt.is_none(),
        "MUST-2: non-owner channel space must not persist resumable harness session: {receipt:?}"
    );

    *res.script.lock().unwrap() = vec![Step::Text("第二轮结论")];
    let m2 = turn(&k, "总结一下昨天的群聊", conv);
    let _ = settle(&k, SPACE, 4).await;

    // Main conversation still supports resume_for follow-ups.
    *res.script.lock().unwrap() = vec![Step::Text("主线第一轮")];
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({"kind": "research", "confidence": 0.95}).to_string())
        } else {
            Ok(r#"{"thought":"想","answer":"ok","offers":null}"#.into())
        }
    });
    let _q1 = k.core.say(WS, "主线分析系统架构", &[]).unwrap();
    let _ = settle(&k, crate::thread::MAIN, 2).await;
    *res.script.lock().unwrap() = vec![Step::Text("主线第二轮")];
    let q2 = k.core.say(WS, "继续分析检索模块", &[]).unwrap();
    let _ = settle(&k, crate::thread::MAIN, 4).await;

    let seen = res.seen.lock().unwrap();
    let m2_req = seen.iter().find(|r| r.mid == m2).expect("m2 research req");
    assert!(
        m2_req.resume.is_none(),
        "MUST-2: follow-up in non-owner channel space must never resume previous harness session: {:?}",
        m2_req.resume
    );
    let q2_req = seen.iter().find(|r| r.mid == q2).expect("q2 main req");
    assert!(
        q2_req.resume.is_some(),
        "MAIN space follow-up must still resume within window"
    );
}

#[tokio::test]
async fn guest_channel_turn_emits_route_and_answer_thinking_phases() {
    let k = Kit::new();
    let host = Arc::new(Host::default());
    assert!(k.core.set_conv_host(host.clone()));
    let routed = Arc::new(Mutex::new(vec![]));
    router(
        &k,
        routed.clone(),
        |_| json!({"kind": "answer", "confidence": 0.9}),
    );

    let origin = turn(
        &k,
        "今天上午我们在运维群里同步了服务器扩容方案，请你帮我总结并回复",
        guest(true, false),
    );
    let _ms = settle(&k, SPACE, 2).await;
    assert_eq!(routed.lock().unwrap().len(), 1);
    assert_eq!(host.answered.lock().unwrap().len(), 1);

    let ev = k.events.lock().unwrap().clone();
    let phases: Vec<(Option<String>, Option<String>)> = ev
        .iter()
        .filter_map(|e| match e {
            steve_types::BusEvent::Live(steve_types::LiveEvent::Work(
                steve_types::WorkLiveEvent::SteveThinking {
                    on: true,
                    ws,
                    space: Some(s),
                    mid,
                    phase,
                    ..
                },
            )) if ws.as_str() == WS && s == SPACE => {
                Some((mid.as_ref().map(|m| m.as_str().to_owned()), phase.clone()))
            }
            _ => None,
        })
        .collect();
    assert!(
        phases.iter().any(
            |(mid, p)| mid.as_deref() == Some(origin.as_str()) && p.as_deref() == Some("route")
        ),
        "guest channel turn must emit route thinking phase with mid for {origin}, got {phases:?}"
    );
    assert!(
        phases
            .iter()
            .any(|(mid, p)| mid.as_deref() == Some(origin.as_str())
                && p.as_deref() == Some("answer")),
        "guest_answer must emit answer thinking phase with mid for {origin}, got {phases:?}"
    );
}
