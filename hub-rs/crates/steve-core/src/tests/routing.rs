//! Thread routing R3: questions are researched in the conversation, work
//! becomes items, unclear requests get a card, corrections work both ways, and the router never fails
//! into an item. The research executor is `FakeResearch`; the router is a fixed fake.

use crate::error::msg;
use crate::repo::{Message, WS};
use crate::testkit::{FakeResearch, Kit, Step};
use crate::thread::RerouteTo;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use steve_runtime::testkit::eventually_sync;

const A1: &str = "现在steve的知识系统是怎么运作的？给我讲一下";
const A3: &str = "事项页面信息太散了，得优化一下，你看看怎么设计一下";

/// The router answers with `f(message)`; the answer tier answers “直接回答”.
fn router(k: &Kit, f: impl Fn(&str) -> Value + Send + Sync + 'static) {
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            // A batch must receive an ordered array; invalid replies are not replayed one by one.
            if let Some((_, messages)) = p.rsplit_once("The user sent these messages in a row,") {
                let answers = messages
                    .lines()
                    .skip(1)
                    .map_while(|line| {
                        let (index, text) = line.trim_start().split_once(": ")?;
                        index.parse::<usize>().ok()?;
                        serde_json::from_str::<String>(text).ok()
                    })
                    .map(|text| f(&text))
                    .collect();
                return Ok(Value::Array(answers).to_string());
            }
            let m = p
                .lines()
                .rfind(|l| l.starts_with("User message: "))
                .and_then(|l| serde_json::from_str::<String>(&l["User message: ".len()..]).ok())
                .unwrap_or_default();
            Ok(f(&m).to_string())
        } else if p.starts_with("You are Steve") {
            Ok(r#"{"thought":"想","answer":"直接回答","offers":null}"#.into())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
}

/// The script of A1: one knowledge search, three files read, the answer in two parts.
fn a1_research() -> Arc<FakeResearch> {
    FakeResearch::new(vec![
        Step::Tool("steve_knowledge_search", "知识系统"),
        Step::Text("知识系统分三层：入库、检索、注入对话。"),
        Step::Sleep(80),
        Step::Tool("Read", "hub-rs/crates/steve-knowledge/src/lib.rs"),
        Step::Tool("Read", "hub-rs/crates/steve-knowledge/src/retrieve.rs"),
        Step::Tool("Read", "hub-rs/crates/steve-knowledge/src/context.rs"),
        Step::Text("检索用 FTS5 加向量 [1]。"),
        Step::Sleep(80),
    ])
}

fn items(k: &Kit) -> usize {
    k.db().items(WS).unwrap().len()
}

/// Wait (≤5 s) for `n` messages.
async fn settle(k: &Kit, n: usize) -> Vec<Message> {
    for _ in 0..500 {
        let ms = k.db().messages(WS).unwrap();
        if ms.len() >= n {
            return ms;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("waited for {n}: {:#?}", k.db().messages(WS).unwrap());
}

fn route_log(k: &Kit, mid: &str) -> steve_store::ReplyReceipt {
    route_opt(k, mid).expect("a reply receipt row")
}

fn route_opt(k: &Kit, mid: &str) -> Option<steve_store::ReplyReceipt> {
    k.db()
        .store()
        .read(|r| steve_store::thread::receipt_by_origin(r, mid))
        .unwrap()
}

#[tokio::test]
async fn a1_a_question_is_researched_in_the_conversation() {
    let k = Kit::new();
    let fr = a1_research();
    assert!(k.core.set_researcher(fr.clone()));
    /* the model of 11-01 made it an item; the guards make it research */
    router(
        &k,
        |_| json!({"kind": "item", "confidence": 0.9, "signals": ["deliverable"], "title": "讲解知识系统", "goal": "梳理 Steve 知识系统的运作", "bot": "steve", "project": null}),
    );
    let before = items(&k);
    let mid = k.core.say(WS, A1, &[]).unwrap();
    let ms = settle(&k, 2).await;
    let a = &ms[1];
    assert_eq!(items(&k), before, "no item");
    assert_eq!(a.item_id, None);
    assert_eq!(
        a.text,
        "知识系统分三层：入库、检索、注入对话。检索用 FTS5 加向量 [1]。"
    );
    let st = &a.meta["steps"];
    assert_eq!(st["route"]["kind"], "research");
    assert_eq!(st["route"]["modelKind"], "item");
    assert_eq!(st["route"]["guard"], "4");
    let tools: Vec<(&str, &str)> = st["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["name"].as_str().unwrap(),
                t["args"]["brief"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(tools[0].0, "steve_knowledge_search");
    assert_eq!(tools.iter().filter(|t| t.0 == "Read").count(), 3);
    assert_eq!(st["research"]["tools"], 4);
    assert_eq!(st["research"]["model"], "fake-research");
    assert_eq!(a.meta["chat"], A1, "the answer can be made an item");
    assert_eq!(a.meta["origin"], json!(mid));
    /* rule 4 keeps what the model wanted as an offer */
    assert_eq!(a.meta["offers"][0]["title"], "讲解知识系统");
    assert_eq!(a.meta["offers"][0]["state"], "open");
    /* drafts went out before the reply was stored */
    let ev = k.events.lock().unwrap().clone();
    let stored = ev
        .iter()
        .position(|e| {
            *e == steve_types::BusEvent::from(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Message {
                    space: a.space.clone(),
                    ws: steve_types::WorkspaceId::from(steve_store::WS),
                    id: {
                        let value: String = a.id.clone();
                        steve_types::MessageId::from(value)
                    },
                },
            ))
        })
        .unwrap();
    let drafts = ev[..stored]
        .iter()
        .filter(|e| matches!(e, steve_types::BusEvent::Live(steve_types::LiveEvent::Work(steve_types::WorkLiveEvent::SteveDraft { mid: m, .. })) if m.as_str() == mid.as_str()))
        .count();
    assert!(drafts >= 2, "{drafts} drafts");
    assert!(
        ev.iter()
            .any(|e| matches!(e, steve_types::BusEvent::Live(steve_types::LiveEvent::Work(steve_types::WorkLiveEvent::SteveTool { name, .. })) if name == "Read"))
    );
    assert!(ev.iter().any(|e| matches!(
        e,
        steve_types::BusEvent::Live(steve_types::LiveEvent::Work(
            steve_types::WorkLiveEvent::SteveThinking {
                on: true,
                ws,
                space: None,
                mid: Some(_),
                phase: Some(phase),
                started_at: Some(_),
                at: Some(_),
            }
        )) if ws.as_str() == WS && phase == "research"
    )));
    /* the request the executor got */
    let req = fr.seen.lock().unwrap()[0].clone();
    assert_eq!(
        (req.question.as_str(), req.mid.as_str()),
        (A1, mid.as_str())
    );
    /* durable reply receipt and task */
    let l = route_log(&k, &mid);
    assert_eq!(
        (l.model_kind.as_str(), l.route_kind.as_str()),
        ("item", "research")
    );
    assert_eq!(l.route_guard.as_deref(), Some("4"));
    assert_eq!(l.reply_message_id.as_deref(), Some(a.id.as_str()));
    assert_eq!(l.outcome, "answered");
    assert_eq!(l.tools, 4);
    assert!(l.first_text_ms.is_some());
    let tasks = k
        .db()
        .store()
        .read(|r| steve_store::thread::tasks_of_origin(r, &mid))
        .unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].status, "settled");

    /* taking the offer is not a correction; who took it asked for the item (a member only) */
    steve_store::core_fixture::thread::owner(k.db().store(), WS, "usr_dev", "dev", "Dev");
    let h = k
        .core
        .offer(WS, &a.id, true, None, Some("usr_dev"))
        .unwrap();
    let item = h.item.unwrap();
    let by = steve_store::core_fixture::thread::requested_by(k.db().store(), &item.id);
    assert_eq!(by.as_deref(), Some("usr_dev"));
    assert_eq!(item.title, "讲解知识系统");
    let l = route_log(&k, &mid);
    assert_eq!(l.route_override, None);
    assert_eq!(l.route_outcome.as_deref(), Some("offer_taken"));
    assert_eq!(
        k.db().message(&a.id).unwrap().unwrap().meta["offers"][0]["state"],
        "taken"
    );
    let ti = k
        .db()
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, &item.id))
        .unwrap()
        .unwrap();
    assert_eq!(ti.origin_message_id, mid);
    assert!(ti.from_question);
    /* a second click: 409 with the same result */
    let again = k.core.offer(WS, &a.id, true, None, None).unwrap();
    assert!(again.already);
    assert_eq!(again.item.unwrap().id, item.id);
}

#[tokio::test]
async fn a4b_making_an_answer_an_item_is_a_correction_with_the_answer_as_context() {
    let k = Kit::new();
    k.core.set_researcher(a1_research());
    router(&k, |m| {
        if m == A1 {
            json!({"kind": "research", "confidence": 0.9, "signals": ["question"]})
        } else {
            json!({"kind": "item", "title": "知识系统文档", "goal": "写一份知识系统说明", "bot": "dev"})
        }
    });
    let mid = k.core.say(WS, A1, &[]).unwrap();
    let ms = settle(&k, 2).await;
    assert!(ms[1].meta.get("offers").is_none());
    let item = k.core.promote(WS, &ms[1].id, None).await.unwrap();
    let s = k.db().sessions_of_item(&item.id).unwrap().pop().unwrap();
    let opening = &k.rt.prompts_of(&s.id)[0];
    assert!(
        opening.contains("这件事来自你和用户的主线对话。"),
        "{opening}"
    );
    assert!(opening.contains(A1));
    assert!(opening.contains("知识系统分三层：入库、检索、注入对话。检索用 FTS5 加向量 [1]。"));
    assert!(opening.contains(
        "读过的文件：hub-rs/crates/steve-knowledge/src/lib.rs、hub-rs/crates/steve-knowledge/src/retrieve.rs、hub-rs/crates/steve-knowledge/src/context.rs"
    ));
    let l = route_log(&k, &mid);
    assert_eq!(l.route_override.as_deref(), Some("to_item"));
    assert_eq!(l.item_id.as_deref(), Some(item.id.as_str()));
    /* reroute {to: item} is the same button */
    let h = k
        .core
        .reroute(WS, &ms[1].id, RerouteTo::Item, None)
        .await
        .unwrap();
    assert_eq!(h.item.unwrap().id, item.id);
}

#[tokio::test]
async fn a2_a_clear_change_becomes_an_item() {
    let k = Kit::new();
    router(
        &k,
        |_| json!({"kind": "item", "confidence": 0.95, "signals": ["change"], "title": "改发送按钮文字", "goal": "把发送按钮文字改成“发送给 Steve”", "bot": "steve", "reply": "好，交给它了。 标签：前端。"}),
    );
    let before = items(&k);
    let mid = k
        .core
        .say(WS, "帮我把对话页发送按钮的文字改成‘发送给 Steve’", &[])
        .unwrap();
    let ms = settle(&k, 2).await;
    assert_eq!(items(&k), before + 1);
    let id = ms[1].item_id.clone().unwrap();
    assert_eq!(
        ms[1].text, "好，交给 Steve 开发 Bot 了，做完请你验收。",
        "the router's tag note is dropped; an uncategorized item has no tag suffix"
    );
    let ti = k
        .db()
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, &id))
        .unwrap()
        .unwrap();
    assert_eq!(ti.origin_message_id, mid);
    assert_eq!(ti.reply_message_id.as_deref(), Some(ms[1].id.as_str()));
    let l = route_log(&k, &mid);
    assert_eq!(
        (l.route_kind.as_str(), l.item_id.as_deref()),
        ("item", Some(id.as_str()))
    );
}

/// Your own conversation no longer asks “在这里出方案，还是建成事项？” (ST-33): an unclear request is
/// answered here with a plan, and the work is offered as an item.
#[tokio::test]
async fn a3_an_unclear_request_is_planned_here_and_offered() {
    let k = Kit::new();
    k.core.set_researcher(a1_research());
    router(
        &k,
        |_| json!({"kind": "item", "confidence": 0.6, "signals": ["change"], "title": "事项页布局优化", "goal": "重新设计事项页面", "bot": "steve"}),
    );
    let before = items(&k);
    let mid = k.core.say(WS, A3, &[]).unwrap();
    let ms = settle(&k, 2).await;
    let a = &ms[1];
    assert_eq!(items(&k), before, "no item");
    assert!(a.meta.get("suggest").is_none(), "no card asking first");
    assert!(a.text.starts_with("知识系统分三层"), "researched in place");
    assert_eq!(a.meta["offers"][0]["title"], "事项页布局优化");
    assert_eq!(a.meta["offers"][0]["state"], "open");
    let l = route_log(&k, &mid);
    assert_eq!(
        (l.route_kind.as_str(), l.route_guard.as_deref()),
        ("research", Some("3"))
    );
    /* the offer makes the item in one click */
    let h = k.core.offer(WS, &a.id, true, None, None).unwrap();
    assert_eq!(h.item.unwrap().title, "事项页布局优化");
    assert_eq!(items(&k), before + 1);
}

#[tokio::test]
async fn a4a_an_item_goes_back_into_the_conversation() {
    let k = Kit::new();
    k.core.set_researcher(a1_research());
    router(
        &k,
        |_| json!({"kind": "item", "confidence": 0.95, "signals": ["change"], "title": "改按钮", "bot": "steve"}),
    );
    let mid = k.core.say(WS, "帮我把 X 改成 Y", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let id = ms[1].item_id.clone().unwrap();
    let s = k.db().sessions_of_item(&id).unwrap().pop().unwrap();
    let h = k
        .core
        .reroute(WS, &ms[1].id, RerouteTo::Inline, None)
        .await
        .unwrap();
    // the item is being cancelled: its running turn is stopped, the close follows the turn's end
    assert_eq!(h.item.as_ref().unwrap().phase.as_str(), "closing");
    eventually_sync(
        "The fake runtime records cancellation of the target session.",
        || k.rt.st().cancelled.contains(&s.id),
    )
    .await;
    k.rt.end_turn(&k.core, &s.id, "cancelled", None);
    assert_eq!(k.item_label(&id), "drop");
    assert!(k.rt.st().released.contains(&s.id) || k.rt.st().cancelled.contains(&s.id));
    assert!(
        k.timeline_texts(&id)
            .contains(&"改在对话里回答".to_string())
    );
    let ms = settle(&k, 3).await;
    let ans = ms.last().unwrap();
    assert_eq!(ans.meta["reply_to"], json!(ms[1].id));
    assert!(ans.text.starts_with("知识系统分三层"));
    let l = route_log(&k, &mid);
    assert_eq!(l.route_override.as_deref(), Some("to_inline"));
    assert_eq!(
        k.db()
            .store()
            .read(|r| steve_store::thread::tasks_of_origin(r, &mid))
            .unwrap()
            .len(),
        2
    );
    /* an accepted item can't go back */
    let done = k.item("done", "完成", None);
    let m = k
        .db()
        .message_add(WS, "steve", "建了", Some(&done), None)
        .unwrap();
    let e = k
        .core
        .reroute(WS, &m, RerouteTo::Inline, None)
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "这件事项已经验收，不能改回对话");
    assert!(matches!(e, crate::CoreError::Status(409, _)));
    let e = k
        .core
        .reroute(WS, "msg_nope", RerouteTo::Item, None)
        .await
        .unwrap_err();
    assert!(matches!(e, crate::CoreError::Status(404, _)));
}

#[tokio::test]
async fn a_failing_router_fails_explicitly_without_making_an_item() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Err(msg("Command timed out after 60000 ms"))
        } else {
            Ok(r#"{"thought":"","answer":"不应回落到直接回答"}"#.into())
        }
    });
    let before = items(&k);
    for t in ["帮我把 X 改成 Y", "把登录页改成深色模式", A1] {
        let mid = k.core.say(WS, t, &[]).unwrap();
        eventually_sync(
            "The conversation route is bound to an explicit failure reply.",
            || route_opt(&k, &mid).is_some_and(|l| l.reply_message_id.is_some()),
        )
        .await;
        let l = route_log(&k, &mid);
        let reply = k
            .db()
            .messages(WS)
            .unwrap()
            .into_iter()
            .find(|m| Some(&m.id) == l.reply_message_id.as_ref())
            .expect("explicit failure reply message");
        assert_eq!(reply.meta["error"], json!(true));
        assert_eq!(reply.meta["error_code"], json!("route_failed"));
        assert_eq!(reply.item_id, None);
    }
    assert_eq!(items(&k), before);
    /* unusable JSON too */
    k.gw.set(|p, _| {
        Ok(if p.starts_with("You are the router") {
            r#"{"kind":"build"}"#.into()
        } else {
            r#"{"answer":"好"}"#.into()
        })
    });
    let mid = k.core.say(WS, "随便", &[]).unwrap();
    eventually_sync(
        "The conversation route is bound to an explicit failure reply.",
        || route_opt(&k, &mid).is_some_and(|l| l.reply_message_id.is_some()),
    )
    .await;
    let l = route_log(&k, &mid);
    let reply = k
        .db()
        .messages(WS)
        .unwrap()
        .into_iter()
        .find(|m| Some(&m.id) == l.reply_message_id.as_ref())
        .expect("explicit failure reply message");
    assert_eq!(reply.meta["error"], json!(true));
    assert_eq!(reply.meta["error_code"], json!("route_failed"));
    assert_eq!(items(&k), before);
}

#[tokio::test]
async fn a_router_blocked_by_local_node_updating_surfaces_updating_notice() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Err(crate::gateway::GatewayError::LocalNodeUpdating.into())
        } else {
            Ok(r#"{"thought":"","answer":"不应直接回答"}"#.into())
        }
    });
    let before = items(&k);
    let mid = k.core.say(WS, "帮我看看最近的状态", &[]).unwrap();
    eventually_sync(
        "The conversation route is bound to a local_node_updating notice.",
        || route_opt(&k, &mid).is_some_and(|l| l.reply_message_id.is_some()),
    )
    .await;
    let l = route_log(&k, &mid);
    let reply = k
        .db()
        .messages(WS)
        .unwrap()
        .into_iter()
        .find(|m| Some(&m.id) == l.reply_message_id.as_ref())
        .expect("local_node_updating reply message");
    assert_eq!(reply.meta["error"], json!(true));
    assert_eq!(reply.meta["error_code"], json!("local_node_updating"));
    assert!(
        reply.text.contains("本机 Node 正在更新"),
        "expected local_node_updating notice, got: {}",
        reply.text
    );
    assert_eq!(reply.item_id, None);
    assert_eq!(items(&k), before);
}

#[tokio::test]
async fn research_without_mounted_researcher_fails_explicitly() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(r#"{"kind":"research","confidence":0.95}"#.into())
        } else {
            Ok(r#"{"thought":"","answer":"不应静默回落为 answer"}"#.into())
        }
    });
    let mid = k
        .core
        .say(WS, "今天 steve 的知识系统是怎么运作的？", &[])
        .unwrap();
    eventually_sync(
        "research route without researcher emits explicit failure",
        || route_opt(&k, &mid).is_some_and(|l| l.reply_message_id.is_some()),
    )
    .await;
    let l = route_log(&k, &mid);
    let reply = k
        .db()
        .messages(WS)
        .unwrap()
        .into_iter()
        .find(|m| Some(&m.id) == l.reply_message_id.as_ref())
        .expect("researcher_unavailable reply");
    assert_eq!(reply.meta["error"], json!(true));
    assert_eq!(reply.meta["error_code"], json!("researcher_unavailable"));
}

/// What is said while Steve is on a turn waits for it: held in view, editable and withdrawable until
/// the turn ends; a stop ends the turn at once with the partial answer, and the queue goes next,
/// in strict FIFO order — each message once.
#[tokio::test(flavor = "multi_thread")]
async fn while_research_runs_messages_wait_and_can_be_changed_or_withdrawn() {
    use steve_store::Views;
    let k = Kit::new();
    let fr = FakeResearch::new(vec![Step::Text("部分"), Step::Gate, Step::Text("回答")]);
    k.core.set_researcher(fr.clone());
    router(&k, |m| {
        if m.starts_with("修") {
            json!({"kind": "item", "confidence": 0.9, "signals": ["change"], "title": m})
        } else {
            json!({"kind": "research", "confidence": 0.9, "signals": ["question"]})
        }
    });
    let q1 = k.core.say(WS, "问题一是什么？", &[]).unwrap();
    eventually_sync(
        "The research turn starts before another message is submitted.",
        || k.core.researching(WS),
    )
    .await;
    assert!(k.core.main_busy(WS).unwrap());
    let before = items(&k);
    let fix = k.core.say(WS, "修登录页", &[]).unwrap();
    let q2 = k.core.say(WS, "问题二？", &[]).unwrap();
    let q3 = k.core.say(WS, "问题三？", &[]).unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let is_held = |id: &str| {
        k.db()
            .store()
            .read(|r| r.message_views().of(WS, &[id.to_string()]))
            .unwrap()
            .first()
            .is_some_and(|v| serde_json::to_value(&v.meta).unwrap()["held"] == true)
    };
    for m in [&fix, &q2, &q3] {
        assert!(is_held(m), "{m} should be held in view");
        assert!(route_opt(&k, m).is_none(), "not routed while the turn runs");
    }
    assert_eq!(items(&k), before, "work waits too");
    /* changed while it waits: the new words are what gets routed */
    assert!(
        k.core
            .thread_queued_edit(WS, &q2, "问题二改过了？")
            .unwrap()
    );
    assert_eq!(k.db().message(&q2).unwrap().unwrap().text, "问题二改过了？");
    /* withdrawn: hidden tombstone retained so retries cannot resurrect it, and absent from views */
    let (t, _) = k.core.thread_queued_withdraw(WS, &q3).unwrap().unwrap();
    assert_eq!(t, "问题三？");
    let tomb = k.db().message(&q3).unwrap().expect("tombstone retained");
    assert_eq!(tomb.meta["hidden"], true);
    assert_eq!(tomb.meta["withdrawn"], true);
    assert!(
        k.db()
            .store()
            .read(|r| r.message_views().of(WS, std::slice::from_ref(&q3)))
            .unwrap()
            .is_empty()
    );
    assert!(k.core.thread_queued_withdraw(WS, &q3).unwrap().is_none());
    /* stop the running one: its partial answer stays, marked; the queue goes next */
    assert!(k.core.stop(WS).unwrap());
    eventually_sync(
        "The interrupted conversation turn stores its stopped receipt.",
        || route_opt(&k, &q1).is_some_and(|r| r.outcome == "stopped"),
    )
    .await;
    let r1 = route_log(&k, &q1).reply_message_id.unwrap();
    assert_eq!(
        k.db().message(&r1).unwrap().unwrap().text,
        "部分\n\n（已停下）"
    );
    fr.open(10);
    eventually_sync("Routing creates exactly one new work item.", || {
        items(&k) == before + 1
    })
    .await;
    eventually_sync("The conversation route is bound to a reply.", || {
        route_opt(&k, &q2).is_some_and(|l| l.reply_message_id.is_some())
    })
    .await;
    /* gone once it went: no more changes */
    assert!(!k.core.thread_queued_edit(WS, &q2, "太晚了").unwrap());
    assert!(k.core.thread_queued_withdraw(WS, &q2).unwrap().is_none());
    for m in [&fix, &q2] {
        assert!(!is_held(m), "{m} no longer held");
    }
    let calls: Vec<String> =
        k.gw.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with("You are the router"))
            .cloned()
            .collect();
    let routed: Vec<String> = calls
        .iter()
        .filter_map(|p| {
            p.lines()
                .rfind(|l| l.starts_with("User message: "))
                .map(String::from)
        })
        .collect();
    /* serial routing: q1, fix, and edited q2 routed in order; withdrawn q3 never routed */
    assert_eq!(
        routed,
        vec![
            "User message: \"问题一是什么？\"",
            "User message: \"修登录页\"",
            "User message: \"问题二改过了？\"",
        ],
        "q1 once, fix once, edited q2 routed once with new text, withdrawn never"
    );
}

#[tokio::test]
async fn an_answer_with_an_offer_is_taken_by_a_confirmation() {
    let k = Kit::new();
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            if p.contains("User message: \"好，改吧\"") {
                assert!(p.contains("（提议：让评论支持 markdown）"), "the router sees the offer");
                Ok(r#"{"kind":"item","confidence":0.9,"signals":["explicit"],"title":"x"}"#.into())
            } else {
                Ok(r#"{"kind":"answer","confidence":0.8}"#.into())
            }
        } else {
            Ok(r#"{"thought":"","answer":"评论现在是纯文本。","offers":[{"title":"修评论渲染","goal":"让评论支持 markdown"}]}"#.into())
        }
    });
    k.core
        .say(WS, "帮我确认评论对 markdown 的支持", &[])
        .unwrap();
    let ms = settle(&k, 2).await;
    assert_eq!(ms[1].meta["offers"][0]["title"], "修评论渲染");
    let mid = k.core.say(WS, "好，改吧", &[]).unwrap();
    let ms = settle(&k, 4).await;
    let item = ms[3].item_id.clone().unwrap();
    assert_eq!(k.db().item(&item).unwrap().unwrap().title, "修评论渲染");
    assert_eq!(
        k.db().message(&ms[1].id).unwrap().unwrap().meta["offers"][0]["state"],
        "taken"
    );
    let first = route_log(&k, &ms[0].id);
    assert_eq!(first.route_outcome.as_deref(), Some("offer_taken"));
    assert_eq!(first.route_override, None);
    assert_eq!(
        route_log(&k, &mid).reply_message_id.as_deref(),
        Some(ms[3].id.as_str())
    );
}

#[tokio::test]
async fn item_references_are_context_for_new_work() {
    for status in ["run", "done", "drop", "fail"] {
        for placement in ["bare", "hash", "middle", "lowercase"] {
            let k = Kit::new();
            let old = k.item(status, "执行", None);
            if status == "fail" {
                steve_store::core_fixture::item(
                    k.db().store(),
                    &old,
                    steve_store::core_fixture::ItemState::Failed,
                );
            }
            let session = k.session(&old, if status == "run" { "idle" } else { "ended" });
            let reference = match placement {
                "bare" => old.clone(),
                "hash" => format!("#{old}"),
                "middle" => format!("根据 {old} 的结果，"),
                _ => old.to_lowercase(),
            };
            let text = format!("{reference} 已开 issues #417–#420，请给每个 issue 分别建一个事项");
            router(&k, |_| {
                json!({"kind":"item", "confidence":0.95, "signals":["explicit"],
                "title":"逐项跟进 issue", "bot":"dev"})
            });
            let before = k.db().timeline(&old).unwrap().len();
            let file = k.file("issues.txt", "text/plain", b"issue context");
            let mid = k.core.say(WS, &text, std::slice::from_ref(&file)).unwrap();
            let ms = settle(&k, 2).await;
            let new = ms[1].item_id.as_deref().expect("new tracked work");
            assert_ne!(new, old, "{status}/{placement}: {}", ms[1].text);
            assert_eq!(
                k.db()
                    .goals(new)
                    .unwrap()
                    .last()
                    .unwrap()
                    .text
                    .lines()
                    .next(),
                Some(text.as_str())
            );
            assert_eq!(route_log(&k, &mid).route_kind, "item");
            assert_eq!(items(&k), 2);
            assert_eq!(k.db().timeline(&old).unwrap().len(), before);
            assert!(k.rt.prompts_of(&session).is_empty());
            assert!(k.db().queued(&session).unwrap().is_empty());
            assert_eq!(
                k.db().message(&mid).unwrap().unwrap().meta["files"],
                json!([file])
            );
        }
    }
}

#[tokio::test]
async fn model_supplement_is_not_overridden_by_explicit_regex() {
    let k = Kit::new();
    let old = k.item("run", "执行", None);
    let _s = k.session(&old, "idle");
    let target = old.clone();
    router(&k, move |_| {
        json!({"kind":"supplement", "confidence":0.95, "item":target,
        "reply":"已送到旧事项", "bot":"dev"})
    });
    let text = format!("补充给 {old}：顺便跟进一下");
    k.core.say(WS, &text, &[]).unwrap();
    let ms = settle(&k, 2).await;
    assert_eq!(ms[1].item_id.as_deref(), Some(old.as_str()));
    assert_eq!(items(&k), 1);
    assert!(
        k.db()
            .timeline(&old)
            .unwrap()
            .iter()
            .any(|e| e.text.contains("顺便跟进一下"))
    );
}

#[tokio::test]
async fn structured_typed_refs_survive_steps_4_5_6_and_attach_relations() {
    use steve_store::SubmitInput;
    use steve_types::{ItemRelationKind, ThreadRef};

    fn has_relates_link(k: &Kit, a: &str, b: &str) -> bool {
        let links = k.db().store().links();
        links
            .from(WS, "item", a)
            .unwrap()
            .into_iter()
            .chain(links.from(WS, "item", b).unwrap())
            .any(|l| {
                l.predicate == "related"
                    && ((l.subject_id == a && l.object_id == b)
                        || (l.subject_id == b && l.object_id == a))
            })
    }

    // Step 4 (confirms) & Step 6 (OBVIOUS_REPLY) with typed refs must NOT bypass routing and drop refs.
    for msg in ["好，改吧", "谢谢"] {
        let k = Kit::new();
        let ref_item = k.item("run", "关联背景", None);
        if msg == "好，改吧" {
            let fr = FakeResearch::new(vec![Step::Text("先给个方案。")]);
            *fr.offers.lock().unwrap() =
                vec![crate::gateway::Offer::new("方案 A", "按方案 A 推进")];
            k.core.set_researcher(fr);
            router(&k, |m| {
                if m == "研究一下方案 A" {
                    json!({"kind":"research","confidence":0.95})
                } else {
                    json!({
                        "kind": "item",
                        "confidence": 0.96,
                        "signals": ["change"],
                        "title": "带着关联建事项",
                        "goal": "确认时附带结构化关系",
                        "bot": "dev"
                    })
                }
            });
            k.core.say(WS, "研究一下方案 A", &[]).unwrap();
            let ms0 = settle(&k, 2).await;
            assert_eq!(ms0[1].meta["offers"][0]["state"], "open");
        } else {
            router(&k, |_| {
                json!({
                    "kind": "item",
                    "confidence": 0.96,
                    "signals": ["change"],
                    "title": "致谢附带任务",
                    "goal": "验证 Step 6 不会吞掉 refs",
                    "bot": "dev"
                })
            });
        }

        let before_msgs = k.db().messages(WS).unwrap().len();
        k.core
            .say_to(
                WS,
                None,
                msg,
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![ThreadRef::Item {
                        id: ref_item.clone().into(),
                        title: Some("关联背景".into()),
                        relation: Some(ItemRelationKind::Relates),
                        why: Some("步骤防丢测试".into()),
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms = settle(&k, before_msgs + 2).await;
        let created_id = ms.last().unwrap().item_id.as_deref().expect("new item");
        assert_ne!(created_id, ref_item);
        assert!(
            has_relates_link(&k, created_id, &ref_item),
            "typed Relates ref must not be dropped for `{msg}`"
        );
    }

    // Step 5 (needs_machine_tools on non-research hands-on conv) with Blocks ref skips preflight
    // so typed Blocks ref survives and merges into initial deps before session launch (Must-Fix #2).
    {
        let k = Kit::new();
        let prereq = k.item("run", "前置任务", None);
        let target = prereq.clone();
        router(&k, move |_| {
            json!({
                "kind": "item",
                "confidence": 0.96,
                "signals": ["change"],
                "title": "阻塞后续测试",
                "goal": "先确认磁盘再继续",
                "bot": "dev",
                "relations": [{"item": target, "kind": "blocks", "why": "model relation"}]
            })
        });
        let refs = vec![ThreadRef::Item {
            id: prereq.clone().into(),
            title: Some("前置任务".into()),
            relation: Some(ItemRelationKind::Blocks),
            why: Some("结构化阻塞".into()),
        }];
        let refs_json = serde_json::to_string(&refs).unwrap();
        let ref_ids = [prereq.clone()];
        let conv_json = serde_json::to_string(&crate::thread::Conv {
            space: crate::thread::MAIN.into(),
            research: false,
            items: true,
            owner_only: false,
            start: true,
            hands_on: true,
        })
        .unwrap();
        let submit_key = crate::util::uid("sub");
        let mid_text = "看看磁盘空间还有多少";
        let payload_digest = format!("step5-{}", submit_key);
        k.db()
            .store()
            .write(|w| {
                steve_store::thread::submit_message(
                    w,
                    &SubmitInput {
                        ws: WS,
                        space: crate::thread::MAIN,
                        actor_key: "",
                        submit_key: &submit_key,
                        payload_digest: &payload_digest,
                        text: mid_text,
                        item_id: None,
                        meta: &json!({"refs": refs}),
                        user_id: None,
                        project_id: None,
                        conv_json: Some(&conv_json),
                        to_item: None,
                        to_reply_to: None,
                        ref_item_ids: &ref_ids,
                        refs_json: Some(&refs_json),
                        file_ids: &[],
                        files_json: None,
                        mentions_json: None,
                        enqueue_task: true,
                        dedup_in_flight: false,
                        validate_refs: true,
                    },
                )
            })
            .unwrap();
        k.core.wake_space(WS, crate::thread::MAIN);
        eventually_sync(
            "hands_on message with typed Blocks ref creates item",
            || {
                k.db()
                    .items(WS)
                    .unwrap()
                    .iter()
                    .any(|i| i.title == "阻塞后续测试")
            },
        )
        .await;
        let created = k
            .db()
            .items(WS)
            .unwrap()
            .into_iter()
            .find(|i| i.title == "阻塞后续测试")
            .unwrap();
        assert_eq!(k.db().deps_of(&created.id).unwrap(), vec![prereq]);
        assert!(
            k.db().sessions_of_item(&created.id).unwrap().is_empty(),
            "Must-Fix #2: item with Blocks ref must start blocked without launching a premature session"
        );
    }
}

#[tokio::test]
async fn clear_textual_supplements_still_reach_unfinished_items() {
    for status in ["run", "pause", "wait"] {
        let k = Kit::new();
        let old = k.item(status, "执行", None);
        let session = k.session(&old, "idle");
        let target = old.clone();
        router(
            &k,
            move |_| json!({"kind":"supplement", "confidence":0.95, "item":target}),
        );
        let text = format!("追加到 #{old}：记得覆盖跨日统计");
        k.core.say(WS, &text, &[]).unwrap();
        let ms = settle(&k, 2).await;
        assert_eq!(ms[1].text, format!("已作为补充送到 {old}。"));
        assert_eq!(k.rt.prompts_of(&session), vec![format!("补充信息：{text}")]);
        assert_eq!(items(&k), 1);
    }
}

#[tokio::test]
async fn questions_about_a_finished_item_remain_in_the_conversation() {
    for kind in ["status", "research"] {
        let k = Kit::new();
        let old = k.item("done", "收尾", None);
        let session = k.session(&old, "ended");
        let target = old.clone();
        router(
            &k,
            move |_| json!({"kind":kind, "confidence":0.95, "item":target}),
        );
        assert!(
            k.core
                .set_researcher(FakeResearch::new(vec![Step::Text("旧事项的结论")]))
        );
        k.core
            .say(WS, &format!("#{old} 进展怎么样了？"), &[])
            .unwrap();
        let ms = settle(&k, 2).await;
        assert!(ms[1].meta.get("error").is_none());
        assert_eq!(ms[1].item_id, None);
        assert_eq!(items(&k), 1);
        assert!(k.rt.prompts_of(&session).is_empty());
        assert!(k.db().queued(&session).unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_named_but_unsure_supplement_answers_inline_with_offer() {
    let k = Kit::new();
    let old = k.item("run", "执行", None);
    let session = k.session(&old, "idle");
    let target = old.clone();
    router(&k, move |_| {
        json!({"kind":"supplement", "confidence":0.6, "item":target,
        "title":"补充统计", "goal":"统计按小时展示"})
    });
    let text = format!("#{old} 那个统计也处理一下");
    let mid = k.core.say(WS, &text, &[]).unwrap();
    let ms = settle(&k, 2).await;
    assert_eq!(route_log(&k, &mid).route_kind, "research");
    assert!(ms[1].meta.get("suggest").is_none());
    assert_eq!(ms[1].meta["offers"][0]["state"], "open");
    assert!(k.rt.prompts_of(&session).is_empty());
    let first = k.core.offer(WS, &ms[1].id, true, None, None).unwrap();
    let second = k.core.offer(WS, &ms[1].id, true, None, None).unwrap();
    assert_ne!(first.item.unwrap().id, old);
    assert!(second.already);
}

#[tokio::test]
async fn a_closed_supplement_offers_separate_work_without_losing_the_request() {
    for status in ["done", "drop", "fail"] {
        for confidence in [0.6, 0.95] {
            let k = Kit::new();
            k.core.set_researcher(FakeResearch::new(vec![Step::Text(
                "已查看，建议另建事项。",
            )]));
            let old = k.item(status, "收尾", None);
            if status == "fail" {
                steve_store::core_fixture::item(
                    k.db().store(),
                    &old,
                    steve_store::core_fixture::ItemState::Failed,
                );
            }
            let session = k.session(&old, "ended");
            let target = old.clone();
            let req_text = format!("{old} 的统计也需要调整");
            let req_goal = req_text.clone();
            router(&k, move |_| {
                json!({
                    "kind": "supplement",
                    "confidence": confidence,
                    "item": target,
                    "title": "补充统计",
                    "goal": req_goal,
                    "reply": "已送到旧事项",
                    "bot": "dev"
                })
            });
            let file = k.file("context.txt", "text/plain", b"keep this");
            let mid = k
                .core
                .say(WS, &req_text, std::slice::from_ref(&file))
                .unwrap();
            let ms = settle(&k, 2).await;
            let card = &ms[1];
            assert!(card.meta.get("error").is_none(), "{card:#?}");

            if confidence < 0.8 {
                assert_eq!(card.meta["offers"][0]["state"], "open", "{card:#?}");
                let made = k
                    .core
                    .offer(WS, &card.id, true, None, None)
                    .unwrap()
                    .item
                    .unwrap();
                assert_ne!(made.id, old);
                assert_eq!(
                    k.db()
                        .goals(&made.id)
                        .unwrap()
                        .last()
                        .unwrap()
                        .text
                        .lines()
                        .next(),
                    Some(req_text.as_str())
                );
                assert!(
                    k.core
                        .offer(WS, &card.id, true, None, None)
                        .unwrap()
                        .already
                );
                assert_eq!(items(&k), 2);
                assert!(k.db().item(&old).unwrap().unwrap().is_closed());
            } else if status == "drop" {
                assert_eq!(card.meta["cancelled_routes"][0]["item_id"], old);
                assert_eq!(card.meta["cancelled_routes"][0]["state"], "open");
                assert_eq!(items(&k), 1);
                assert!(k.db().item(&old).unwrap().unwrap().is_closed());
            } else {
                assert_eq!(card.item_id.as_deref(), Some(old.as_str()));
                assert_eq!(card.meta["cycle_reopens"][0]["item_id"], old);
                assert_eq!(card.meta["cycle_reopens"][0]["new_cycle"], 2);
                assert_eq!(card.meta["cycle_reopens"][0]["state"], "active");
                assert_eq!(k.db().item(&old).unwrap().unwrap().cycle, 2);
                assert_eq!(items(&k), 1);
                let links = k.db().store().links().from(WS, "item", &old).unwrap();
                assert!(
                    links.iter().any(|l| {
                        l.object_id == old
                            && l.predicate == "from"
                            && l.props.get("prev_cycle") == Some(&json!(1))
                            && l.props.get("new_cycle") == Some(&json!(2))
                    }),
                    "expected self-From cycle reopen link: {links:?}"
                );
            }

            assert!(k.rt.prompts_of(&session).is_empty());
            assert!(k.db().queued(&session).unwrap().is_empty());
            assert_eq!(k.db().session(&session).unwrap().unwrap().status, "ended");
            if confidence < 0.8 || status != "drop" {
                assert!(
                    k.rt.st()
                        .files
                        .iter()
                        .any(|(_, files)| files.contains(&file)),
                    "attached file must be forwarded without loss"
                );
            }
            let _ = route_log(&k, &mid);
        }
    }
}

#[tokio::test]
async fn a_closed_supplement_can_be_made_into_work_from_the_message_menu() {
    let k = Kit::new();
    let old = k.item("done", "收尾", None);
    let target = old.clone();
    router(
        &k,
        move |_| json!({"kind":"supplement", "confidence":0.95, "item":target}),
    );
    let text = format!("{old} 的统计也需要调整");
    let mid = k.core.say(WS, &text, &[]).unwrap();
    let ms = settle(&k, 2).await;
    let made = k
        .core
        .reroute(WS, &ms[1].id, RerouteTo::Item, None)
        .await
        .unwrap()
        .item
        .unwrap();
    assert_ne!(made.id, old);
    assert_eq!(k.db().goal(&made.id).unwrap(), text);
    assert_eq!(items(&k), 2);
    assert!(
        k.core
            .reroute(WS, &mid, RerouteTo::Item, None)
            .await
            .unwrap()
            .already
    );
}

#[tokio::test]
async fn stale_focus_and_quotes_of_closed_items_go_through_the_router() {
    // Direct `to.item` to a closed item deterministically opens a new cycle on that item;
    // quoting a reply of a closed item (`to.reply_to`) does not carry implicit focus into closed items and goes through the router.
    {
        let k = Kit::new();
        let old = k.item("done", "收尾", None);
        k.core.set_researcher(FakeResearch::new(vec![]));
        router(&k, |_| panic!("explicit `to.item` must bypass router"));
        let to = crate::thread::SayTo {
            item: Some(old.clone()),
            reply_to: None,
            ..Default::default()
        };
        k.core
            .say_to(WS, None, "补充修复边界", &[], &[], to)
            .unwrap();
        let ms = settle(&k, 2).await;
        let reply = ms.last().unwrap();
        assert_eq!(reply.item_id.as_deref(), Some(old.as_str()));
        assert_eq!(reply.meta["cycle_reopens"][0]["item_id"], old);
        assert_eq!(reply.meta["cycle_reopens"][0]["new_cycle"], 2);
        assert_eq!(k.db().item(&old).unwrap().unwrap().cycle, 2);
        assert_eq!(items(&k), 1);
    }
    {
        let k = Kit::new();
        let old = k.item("done", "收尾", None);
        let message = k
            .db()
            .message_add(WS, "steve", "旧交付", Some(&old), None)
            .unwrap();
        router(
            &k,
            |_| json!({"kind":"item", "confidence":0.95, "signals":["change"], "bot":"dev"}),
        );
        let to = crate::thread::SayTo {
            item: None,
            reply_to: Some(message),
            ..Default::default()
        };
        k.core.say_to(WS, None, "修复登录页", &[], &[], to).unwrap();
        let ms = settle(&k, 3).await;
        assert_ne!(ms[2].item_id.as_deref().expect("new work"), old);
        assert!(ms[2].meta.get("error").is_none());
        assert_eq!(items(&k), 2);
    }
}

#[tokio::test]
async fn a_supplement_target_closing_during_routing_is_checked_again() {
    let k = Kit::new();
    let old = k.item("run", "执行", None);
    let target = old.clone();
    let db = k.db().clone();
    router(&k, move |_| {
        steve_store::core_fixture::item(
            db.store(),
            &target,
            steve_store::core_fixture::ItemState::Closed {
                outcome: "completed",
            },
        );
        json!({"kind":"supplement", "confidence":0.95, "item":target})
    });
    k.core
        .say(WS, &format!("追加到 {old}：覆盖跨日统计"), &[])
        .unwrap();
    let ms = settle(&k, 2).await;
    assert_eq!(
        items(&k),
        1,
        "closed target must open a new cycle, never duplicate"
    );
    assert_eq!(k.db().item(&old).unwrap().unwrap().cycle, 2);
    assert_eq!(ms[1].meta["cycle_reopens"][0]["item_id"], old);
    assert_eq!(ms[1].meta["cycle_reopens"][0]["state"], "active");
    assert!(ms[1].meta.get("error").is_none());
}

#[tokio::test]
async fn status_and_supplement_and_unsure_supplement() {
    let k = Kit::new();
    let i = k.item("run", "执行", None);
    let s = k.session(&i, "idle");
    let item = i.clone();
    router(&k, move |m| {
        if m.contains("进展") {
            json!({"kind": "status", "item": item, "confidence": 0.9})
        } else if m.contains("先别改") {
            json!({"kind": "supplement", "item": item, "confidence": 0.9})
        } else {
            json!({"kind": "supplement", "item": item, "confidence": 0.5})
        }
    });
    k.core.say(WS, &format!("{i} 进展怎样了？"), &[]).unwrap();
    let ms = settle(&k, 2).await;
    assert!(ms[1].text.starts_with(&format!("{i}「")), "{}", ms[1].text);
    assert!(
        k.rt.prompts_of(&s).is_empty(),
        "asking about it does not disturb it"
    );
    k.core.say(WS, "先别改列表页", &[]).unwrap();
    let ms = settle(&k, 4).await;
    assert_eq!(ms[3].text, format!("已作为补充送到 {i}。"));
    assert_eq!(k.rt.prompts_of(&s).len(), 1);
    k.core.say(WS, "标题再短一点", &[]).unwrap();
    let ms = settle(&k, 6).await;
    assert!(ms[5].meta.get("suggest").is_none());
    assert_eq!(ms[5].meta["offers"][0]["state"], "open");
    /* the menu on a user message: send it to an item */
    let h = k
        .core
        .reroute(WS, &ms[4].id, RerouteTo::Supplement(i.clone()), None)
        .await
        .unwrap();
    assert_eq!(h.item.unwrap().id, i);
    let sent = |k: &Kit| k.rt.prompts_of(&s).len() + k.db().queued(&s).unwrap().len();
    assert_eq!(sent(&k), 2);
    assert_eq!(
        route_log(&k, &ms[4].id).route_override.as_deref(),
        Some("to_supplement")
    );
}

#[tokio::test]
async fn hub_restart_interrupts_research() {
    let k = Kit::new();
    let mid = k.db().message_add(WS, "me", "问", None, None).unwrap();
    let task_id = k
        .db()
        .store()
        .write(|w| {
            let now = steve_store::now();
            let _ = steve_store::thread::enqueue_revision(
                w,
                &steve_store::NewRevisionTask {
                    ws: WS,
                    space: crate::thread::MAIN,
                    origin_message_id: &mid,
                    user_id: None,
                    project_id: None,
                    conv_json: None,
                    to_item: None,
                    to_reply_to: None,
                    refs_json: None,
                    files_json: None,
                    mentions_json: None,
                    reply_to_message_id: None,
                    forced_kind: Some("research"),
                    route_json: None,
                    offer_json: None,
                    prev_receipt_id: None,
                    read_task_intent_key: None,
                },
            )?;
            let lease = steve_store::uid("lease");
            let claimed = steve_store::thread::claim_head(w, WS, crate::thread::MAIN, &lease, now)?
                .expect("claimed task");
            Ok::<_, steve_store::StoreError>(claimed.id)
        })
        .unwrap();
    k.core.thread_recover().unwrap();
    assert_eq!(
        k.db()
            .store()
            .read(|r| steve_store::thread::task_by_id(r, &task_id))
            .unwrap()
            .unwrap()
            .status,
        "settled"
    );
    let receipt = route_log(&k, &mid);
    assert_eq!(receipt.outcome, "unknown");
    let last = k.db().messages(WS).unwrap().pop().unwrap();
    assert_eq!(last.meta["unknown"], json!(true));
    assert!(!last.text.contains("继续回答"));
}

/// A2 + R4: an item from the conversation reports back there, at the right place, and the user can talk
/// to it from the conversation.
#[tokio::test]
async fn r4_an_item_from_the_conversation_reports_back() {
    let k = Kit::new();
    k.manual_acceptance();
    router(&k, |m| {
        if m.contains("改成") {
            json!({"kind": "item", "confidence": 0.95, "signals": ["change"], "title": "改发送按钮", "goal": "把发送按钮文字改成“发送给 Steve”", "bot": "steve"})
        } else {
            json!({"kind": "answer", "confidence": 0.9})
        }
    });
    k.core.say(WS, "发送按钮现在叫什么？", &[]).unwrap();
    settle(&k, 2).await;
    let origin = k
        .core
        .say(WS, "帮我把对话页发送按钮的文字改成‘发送给 Steve’", &[])
        .unwrap();
    let ms = settle(&k, 4).await;
    let announce = ms[3].clone();
    let id = announce.item_id.clone().unwrap();
    let ti = k
        .db()
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, &id))
        .unwrap()
        .unwrap();
    assert_eq!(ti.origin_message_id, origin);
    let s = k.db().sessions_of_item(&id).unwrap().pop().unwrap();
    let opening = &k.rt.prompts_of(&s.id)[0];
    assert!(
        opening.contains("这件事来自你和用户的主线对话。"),
        "{opening}"
    );
    assert!(
        opening.contains("发送按钮现在叫什么？"),
        "the conversation before it"
    );
    assert!(opening.contains("第一段用三句话以内写结论"));

    /* the announcement carries the item's one card */
    let card = |k: &Kit| -> Vec<crate::repo::Message> {
        k.db()
            .messages(WS)
            .unwrap()
            .into_iter()
            .filter(|m| !crate::thread::hidden(m) && m.meta["card"]["item"] == json!(id))
            .collect()
    };
    assert_eq!(card(&k)[0].id, announce.id);
    assert_eq!(card(&k)[0].meta["card"]["state"], "run");

    /* nothing much below the card: it updates in place, no message of its own */
    k.rt.say(&s.id, "要用中文引号吗");
    k.core
        .tool_ask(&s, "按钮文字要带引号吗？", &["要".into(), "不要".into()])
        .unwrap();
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    let a = k.db().message(&announce.id).unwrap().unwrap();
    assert_eq!(a.meta["card"]["state"], "ask");
    assert_eq!(a.meta["card"]["text"], "按钮文字要带引号吗？");
    let dec = a.meta["card"]["decision"].as_str().unwrap().to_string();
    assert_eq!(k.db().messages(WS).unwrap().len(), 4, "no new message");
    /* answered in the conversation: the item gets the answer */
    k.core.resolve(&dec, "不要", "", "me").unwrap();
    assert!(k.rt.prompts_of(&s.id).iter().any(|p| p.contains("不要")));

    /* the card is far up by now: a delivery to accept moves it to the bottom, quoting the origin once */
    router(&k, |_| json!({"kind": "answer", "confidence": 0.9}));
    k.core.say(WS, "顺便问一下天气", &[]).unwrap();
    settle(&k, 6).await;
    k.core.say(WS, "明天呢", &[]).unwrap();
    settle(&k, 8).await;
    k.core
        .tool_deliver(
            &s,
            "按钮改好了，文字是发送给 Steve。\n\n细节：改了 composer.tsx。",
            &[],
            &[],
            &[],
        )
        .unwrap();
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    let last = k.db().messages(WS).unwrap().pop().unwrap();
    assert_eq!(last.item_id.as_deref(), Some(id.as_str()));
    assert_eq!(last.meta["card_only"], true);
    assert_eq!(last.meta["card"]["state"], "deliver");
    assert_eq!(last.meta["reply_to"], json!(origin));
    assert_eq!(
        last.meta["card"]["delivery"]["text"], "按钮改好了，文字是发送给 Steve。",
        "the first paragraph"
    );
    assert!(last.meta["card"]["delivery"]["decision"].is_string());
    assert_eq!(card(&k).len(), 1, "one card");
    let a = k.db().message(&announce.id).unwrap().unwrap();
    assert!(
        a.meta.get("card").is_none() && !crate::thread::hidden(&a),
        "the announcement stays, without the card"
    );

    /* quote-reply to the card: forwarded to the item; the card moves under it and the reply grows there */
    let before = k.rt.prompts_of(&s.id).len();
    let fwd = k
        .core
        .say_to(
            WS,
            None,
            "标题再短一点",
            &[],
            &[],
            crate::thread::SayTo {
                item: None,
                reply_to: Some(last.id.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let ms = settle(&k, 11).await;
    let ack = ms[10].clone();
    assert_eq!(ack.text, format!("已作为补充送到 {id}。"));
    assert!(
        crate::thread::hidden(&k.db().message(&last.id).unwrap().unwrap()),
        "the card-only message steps aside"
    );
    assert_eq!(card(&k).len(), 1);
    assert_eq!(card(&k)[0].id, ack.id);
    eventually_sync(
        "The item receives its follow-up prompt or a queued message.",
        || k.rt.prompts_of(&s.id).len() > before || !k.db().queued(&s.id).unwrap().is_empty(),
    )
    .await;
    let s = k.db().sessions_of_item(&id).unwrap().pop().unwrap();
    k.rt.say(&s.id, "好，改成了“发送”。");
    let n0 = k.db().messages(WS).unwrap().len();
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    assert_eq!(
        k.db().messages(WS).unwrap().len(),
        n0,
        "the reply is no message of its own"
    );
    let back = k.db().message(&ack.id).unwrap().unwrap();
    assert_eq!(back.meta["card"]["reply"]["ref"], json!(fwd));
    assert!(
        back.meta["card"]["reply"]["text"]
            .as_str()
            .unwrap()
            .contains("改成了")
    );
    assert_eq!(
        back.meta["card"]["delivery"]["text"], "按钮改好了，文字是发送给 Steve。",
        "the delivery came along"
    );

    /* explicit `to.item` bypasses regexes & router and delivers deterministically */
    let n = k.rt.prompts_of(&s.id).len() + k.db().queued(&s.id).unwrap().len();
    k.core
        .say_to(
            WS,
            None,
            "进展怎么样了？",
            &[],
            &[],
            crate::thread::SayTo {
                item: Some(id.clone()),
                reply_to: None,
                ..Default::default()
            },
        )
        .unwrap();
    let ms = k.db().messages(WS).unwrap();
    let n0 = ms.len();
    let ms = settle(&k, n0 + 1).await;
    let ack = ms.last().unwrap();
    assert_eq!(ack.text, format!("已作为补充送到 {id}。"));
    assert_eq!(ack.meta["supplement_summaries"][0]["item_id"], id);
    eventually_sync(
        "explicit `to.item` delivers to the item without regex shortcut",
        || k.rt.prompts_of(&s.id).len() + k.db().queued(&s.id).unwrap().len() == n + 1,
    )
    .await;

    /* a release failure is a notification, not a line in the conversation */
    let n0 = k.db().messages(WS).unwrap().len();
    steve_store::notify::post(
        k.db().store(),
        WS,
        "release",
        steve_store::notify::NoticeClass::item_fail(&id),
        "发布失败了",
    )
    .unwrap();
    assert_eq!(k.db().messages(WS).unwrap().len(), n0);
    assert_eq!(
        steve_store::notify::list_recent(k.db().store(), WS, 100).unwrap()[0].text,
        "发布失败了"
    );

    /* lifecycle events never add messages: released and done land on the same card */
    crate::thread::flowback::flow(
        k.db(),
        &id,
        crate::thread::flowback::Update {
            kind: "release",
            text: "v9".into(),
            ..Default::default()
        },
    )
    .unwrap();
    crate::thread::flowback::flow(
        k.db(),
        &id,
        crate::thread::flowback::Update {
            kind: "done",
            text: format!("{id} 完成"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(k.db().messages(WS).unwrap().len(), n0);
    let c = &card(&k)[0].meta["card"];
    assert_eq!(
        (c["state"].as_str(), c["released"]["version"].as_str()),
        (Some("done"), Some("v9"))
    );
    assert!(c.get("decision").is_none());

    /* a failed build afterwards is its own line: the version stays a version */
    crate::thread::flowback::flow(
        k.db(),
        &id,
        crate::thread::flowback::Update {
            kind: "build",
            text: format!("{id} v9 的 Release 构建失败（failure）：https://ci/1。"),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(k.db().messages(WS).unwrap().len(), n0);
    let c = &card(&k)[0].meta["card"];
    assert_eq!(c["released"]["version"], "v9");
    assert!(
        c["build"]["text"]
            .as_str()
            .unwrap()
            .contains("Release 构建失败")
    );
}

#[tokio::test]
async fn r4_other_items_are_untouched() {
    let k = Kit::new();
    let i = k.item("run", "执行", None);
    let s = k.session(&i, "idle");
    let s = k.db().session(&s).unwrap().unwrap();
    let n = k.db().messages(WS).unwrap().len();
    k.core.tool_ask(&s, "问题？", &["a".into()]).unwrap();
    k.core.tool_deliver(&s, "做完了", &[], &[], &[]).unwrap();
    assert_eq!(k.db().messages(WS).unwrap().len(), n);
}

#[tokio::test]
async fn a_follow_up_resumes_the_research_session() {
    let k = Kit::new();
    let fr = a1_research();
    k.core.set_researcher(fr.clone());
    router(
        &k,
        |_| json!({"kind": "research", "confidence": 0.9, "signals": ["question"]}),
    );
    let q1 = k.core.say(WS, A1, &[]).unwrap();
    settle(&k, 2).await;
    let run1 = route_log(&k, &q1);
    assert_eq!(run1.harness_session.as_deref(), Some("cs_1"));
    assert_eq!(run1.harness.as_deref(), Some("claude-code"));
    let q2 = k.core.say(WS, "重点讲检索那块", &[]).unwrap();
    settle(&k, 4).await;
    let seen = fr.seen.lock().unwrap().clone();
    assert!(seen[0].resume.is_none());
    let r = seen[1].resume.clone().expect("a follow-up resumes");
    assert_eq!(
        (r.run.as_str(), r.session.as_str(), r.model.as_str()),
        (run1.id.as_str(), "cs_1", "fake-research")
    );
    // one that has to start over finds the earlier answer among its recent messages
    assert!(
        seen[1]
            .history
            .iter()
            .any(|h| h.author == "steve" && h.text.starts_with("知识系统分三层"))
    );
    let run2 = route_log(&k, &q2);
    assert_eq!(run2.harness_session.as_deref(), Some("cs_1"));
    /* the run had its own MCP token while it ran, cleared at the end */
    let mcp = seen[1].mcp.clone().unwrap();
    assert!(mcp.url.ends_with("/mcp"));
    let t2 = k
        .db()
        .store()
        .read(|r| steve_store::thread::tasks_of_origin(r, &q2))
        .unwrap();
    assert_eq!(t2[0].token_hash, None);
    assert!(
        k.db()
            .store()
            .read(|r| steve_store::thread::active_task_by_token(r, &mcp.token))
            .unwrap()
            .is_none()
    );
    /* something else in between: a fresh run */
    k.db()
        .message_add(
            WS,
            "steve",
            "已发布新版本",
            None,
            Some(&json!({"notice": {"kind": "release", "level": "ok", "ref": "ntc_test"}})),
        )
        .unwrap();
    k.core.say(WS, "再问一个", &[]).unwrap();
    settle(&k, 7).await;
    assert!(fr.seen.lock().unwrap()[2].resume.is_none());
}

/// Screenshots (prod 11-02 12:00, “我看不到你指的那块内容”): research gets the question's files, a
/// follow-up without files gets the screenshot it follows up on, a direct answer gets the image inline,
/// and the router's history says which messages came with files.
#[tokio::test]
async fn screenshots_reach_research_answers_and_follow_ups() {
    let k = Kit::new();
    let fr = a1_research();
    k.core.set_researcher(fr.clone());
    router(&k, |m| {
        if m.contains("看不出来") {
            json!({"kind": "answer", "confidence": 0.9})
        } else {
            json!({"kind": "research", "confidence": 0.9, "signals": ["question"]})
        }
    });
    let f = k.file("截图.png", "image/png", b"\x89PNG fake");
    k.core
        .say(WS, "这是啥机制？看着好乱啊", std::slice::from_ref(&f))
        .unwrap();
    settle(&k, 2).await;
    {
        let seen = fr.seen.lock().unwrap();
        assert_eq!(seen[0].files, vec![f.clone()]);
        assert!(seen[0].earlier_files.is_empty());
    }
    /* a follow-up answered directly: the screenshot it is about goes inline */
    /* not a plain question (a plain one is researched without the router, #52) */
    k.core.say(WS, "这样你也看不出来", &[]).unwrap();
    settle(&k, 4).await;
    let calls = k.gw.calls.lock().unwrap().clone();
    let route = calls
        .iter()
        .rfind(|c| c.starts_with("You are the router"))
        .unwrap();
    assert!(
        route.contains("这是啥机制？看着好乱啊\\n（附带 1 个附件：截图.png）"),
        "the router's history names the files: {route}"
    );
    let ans = calls.last().unwrap();
    assert!(ans.contains("用户在前面的消息里附带了 1 个附件"), "{ans}");
    let imgs = k.gw.images.lock().unwrap().last().unwrap().clone();
    assert_eq!(imgs.len(), 1, "the image goes inline");
    assert_eq!(imgs[0]["source"]["media_type"], "image/png");
    /* a research follow-up gets it too */
    k.core.say(WS, "那这块代码在哪", &[]).unwrap();
    settle(&k, 6).await;
    let seen = fr.seen.lock().unwrap().clone();
    assert!(seen[1].files.is_empty());
    assert_eq!(seen[1].earlier_files, vec![f]);
}

/// A message forwarded to an item carries its attachments into the item's session.
#[tokio::test]
async fn forwarded_messages_carry_their_files() {
    let k = Kit::new();
    router(
        &k,
        |_| json!({"kind": "item", "confidence": 0.95, "signals": ["change"], "title": "改按钮", "bot": "steve"}),
    );
    k.core.say(WS, "把按钮改一下", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let id = ms[1].item_id.clone().unwrap();
    let s = k.db().sessions_of_item(&id).unwrap().pop().unwrap();
    k.rt.end_turn(&k.core, &s.id, "end_turn", None);
    let f = k.file("新图.png", "image/png", b"\x89PNG fake");
    k.core
        .say_to(
            WS,
            None,
            "照这张图改",
            std::slice::from_ref(&f),
            &[],
            crate::thread::SayTo {
                item: Some(id.clone()),
                reply_to: None,
                ..Default::default()
            },
        )
        .unwrap();
    settle(&k, 4).await;
    eventually_sync(
        "The forwarded message delivers its original attachment to the item.",
        || {
            k.rt.st()
                .files
                .iter()
                .any(|(sid, fs)| *sid == s.id && fs.contains(&f))
                || k.db()
                    .queued(&s.id)
                    .unwrap()
                    .iter()
                    .any(|q| q.files.contains(&f))
        },
    )
    .await;
    let tl = k.db().timeline(&id).unwrap();
    assert!(tl.iter().any(|t| t.text == "照这张图改"));
}

#[tokio::test]
async fn personal_attention_tracks_only_final_owned_inline_run_receipts() {
    let k = Kit::new();
    steve_store::core_fixture::thread::owner(
        k.db().store(),
        WS,
        "attention_user",
        "attention_user",
        "Reader",
    );
    router(&k, |_| json!({"kind":"answer"}));
    let mid = k
        .core
        .say_as(WS, Some("attention_user"), "概括这个概念", &[], &[])
        .unwrap();
    eventually_sync(
        "The inline conversation run records its final completion receipt.",
        || route_opt(&k, &mid).is_some_and(|r| r.outcome == "answered"),
    )
    .await;
    let receipt = route_log(&k, &mid);
    let reply = receipt
        .reply_message_id
        .as_ref()
        .expect("short answer names its persisted final receipt");
    let (entries, upper) =
        steve_store::core_fixture::thread::attention(k.db().store(), WS, "attention_user").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(&entries[0].id, reply);
    assert_eq!(entries[0].order, Some(upper));
    assert!(k.db().message(reply).unwrap().unwrap().meta["run_receipt"] == true);
    // An unowned workspace answer is not assigned to the signed-in user's attention.
    let unowned = k.core.say(WS, "再概括一下", &[]).unwrap();
    eventually_sync(
        "The inline conversation run records its final completion receipt.",
        || route_opt(&k, &unowned).is_some_and(|r| r.outcome == "answered"),
    )
    .await;
    assert_eq!(
        steve_store::core_fixture::thread::attention(k.db().store(), WS, "attention_user")
            .unwrap()
            .0
            .len(),
        1
    );
}

#[tokio::test]
async fn personal_attention_tracks_actual_stopped_short_answer_receipt() {
    let k = Kit::new();
    steve_store::core_fixture::thread::owner(
        k.db().store(),
        WS,
        "attention_user",
        "attention_user",
        "Reader",
    );
    router(&k, |_| json!({"kind":"answer"}));
    *k.gw.slow.lock().unwrap() = Some(("You are Steve", Duration::from_secs(60)));
    let mid = k
        .core
        .say_as(WS, Some("attention_user"), "概括这个概念", &[], &[])
        .unwrap();
    eventually_sync("The answer prompt reaches the fake model gateway.", || {
        k.gw.calls
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.starts_with("You are Steve"))
    })
    .await;
    assert!(k.core.stop(WS).unwrap());
    eventually_sync(
        "The interrupted conversation turn stores its stopped receipt.",
        || route_opt(&k, &mid).is_some_and(|r| r.outcome == "stopped"),
    )
    .await;
    let receipt = route_log(&k, &mid);
    let id = receipt
        .reply_message_id
        .as_ref()
        .expect("stopped answer names persisted receipt");
    let reply = k.db().message(id).unwrap().unwrap();
    assert_eq!(reply.meta["run_receipt"], true);
    assert_eq!(reply.meta["stopped"], true);
    assert_eq!(
        reply.meta["system"], true,
        "stopped receipt retains the upstream system-note classification"
    );
    assert_eq!(reply.meta["origin"], mid);
    let (entries, _) =
        steve_store::core_fixture::thread::attention(k.db().store(), WS, "attention_user").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(&entries[0].id, id);
    assert_eq!(
        steve_store::core_fixture::thread::attention_target(
            k.db().store(),
            WS,
            "attention_user",
            id
        )
        .unwrap()
        .0,
        *id
    );
}

#[test]
fn a_notice_written_in_a_transaction_stays_or_goes_with_it() {
    let k = Kit::new();
    let told = |text: &str, keep: bool| {
        k.db().store().write(|w| {
            steve_store::notify::post_in(
                w,
                WS,
                "system",
                steve_store::notify::NoticeClass::itemless_fail(
                    steve_store::notify::NoticeCause::OutboxDead {
                        consumer_id: "test_tx_notice",
                    },
                ),
                text,
            )?;
            if keep {
                Ok(())
            } else {
                Err(steve_store::StoreError::NotFound(
                    "the rest of the write failed",
                ))
            }
        })
    };
    assert!(told("没写下来", false).is_err());
    assert!(
        steve_store::notify::list_recent(k.db().store(), WS, 100)
            .unwrap()
            .is_empty()
    );
    assert!(k.db().messages(WS).unwrap().is_empty());
    told("写下来了", true).unwrap();
    let n = steve_store::notify::list_recent(k.db().store(), WS, 100).unwrap();
    assert_eq!((n.len(), n[0].text.as_str()), (1, "写下来了"));
    // a failure without an item also leaves its line in the conversation, pointing at the notice
    let ms = k.db().messages(WS).unwrap();
    assert_eq!(
        (ms.len(), &ms[0].meta["notice"]["ref"]),
        (1, &json!(n[0].id))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn maintenance_keeps_incoming_chat_durable_and_resumes_it_once() {
    let k = Kit::new();
    router(
        &k,
        |_| json!({"kind":"answer","confidence":1.0,"why":"direct"}),
    );
    k.db().store().maintenance_set(true).unwrap();
    let mid = k.core.say(WS, "维护中排队", &[]).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(k.db().store().activities().is_empty());
    assert!(route_opt(&k, &mid).is_none());
    assert_eq!(
        steve_store::core_fixture::thread::thread_task_count(
            k.db().store(),
            Some((&mid, "queued"))
        ),
        1
    );
    k.core.thread_ready().unwrap();
    k.db().store().maintenance_set(false).unwrap();
    k.core.thread_ready().unwrap();
    steve_runtime::testkit::eventually_sync(
        "The incoming chat message receives its durable run receipt.",
        || {
            k.db()
                .messages(WS)
                .unwrap()
                .iter()
                .any(|m| m.meta["run_receipt"] == true)
        },
    )
    .await;
    assert_eq!(
        k.db()
            .store()
            .read(|r| steve_store::thread::tasks_of_origin(r, &mid))
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn failed_research_tool_keeps_a_safe_diagnostic_in_reply_metadata() {
    let k = Kit::new();
    assert!(k.core.set_researcher(FakeResearch::new(vec![
        Step::ToolFailure("steve_item_read", "ST-23", "permission_denied"),
        Step::Text("暂时无法查询。"),
    ])));
    router(
        &k,
        |_| json!({"kind":"research","confidence":0.9,"signals":["lookup"],"title":"查询事项"}),
    );
    k.core.say(WS, "查询 ST-23 的进展", &[]).unwrap();
    let messages = settle(&k, 2).await;
    let tool = &messages[1].meta["steps"]["tools"][0];
    assert_eq!(tool["status"], "failed");
    assert_eq!(tool["error"], "permission_denied");
    assert_eq!(tool["args"], json!({"brief":"ST-23"}));
}

#[tokio::test]
async fn a_research_guard_stop_keeps_one_neutral_note_in_the_saved_reply() {
    for partial in [
        "已有部分结果。",
        "已有部分结果。\n\n（本次查询在工具检查时停止，尚未完成。）",
    ] {
        let k = Kit::new();
        assert!(k.core.set_researcher(FakeResearch::new(vec![
            Step::Text(partial),
            Step::End(crate::thread::RunEnd::Violated),
        ])));
        router(
            &k,
            |_| json!({"kind":"research","confidence":0.9,"signals":["lookup"],"title":"查询事项"}),
        );
        let mid = k.core.say(WS, "查询 ST-23 的进展", &[]).unwrap();
        eventually_sync("The conversation route is bound to a reply.", || {
            route_opt(&k, &mid).is_some_and(|l| l.reply_message_id.is_some())
        })
        .await;
        let reply = k
            .db()
            .message(&route_log(&k, &mid).reply_message_id.unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            reply.text,
            "已有部分结果。\n\n（本次查询在工具检查时停止，尚未完成。）"
        );
        assert_eq!(reply.meta["steps"]["research"]["stopped"], "violation");
        assert_eq!(route_log(&k, &mid).outcome, "failed");
    }
}

#[tokio::test]
async fn research_reads_the_items_the_conversation_names_up_front() {
    let k = Kit::new();
    let item = k.item("run", "执行", None);
    k.db()
        .timeline_add(&item, "dev", "progress", "正在改对话页样式", None)
        .unwrap();
    let fr = FakeResearch::new(vec![Step::Text("在改样式。"), Step::Text("对。")]);
    assert!(k.core.set_researcher(fr.clone()));
    router(
        &k,
        |_| json!({"kind":"research","confidence":0.9,"signals":["lookup"],"title":"查询事项"}),
    );
    k.core
        .say(WS, &format!("查一下 {} 的进展", item.to_lowercase()), &[])
        .unwrap();
    settle(&k, 2).await;
    // a follow-up that names nothing still gets the item from the turn before
    k.core.say(WS, "是的", &[]).unwrap();
    settle(&k, 4).await;
    let seen = fr.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    for r in &seen {
        assert!(
            r.context.contains("对话提到的事项（已读取）"),
            "{}",
            r.context
        );
        assert!(
            r.context.contains(&item) && r.context.contains("正在改对话页样式"),
            "{}",
            r.context
        );
    }
}

/// A failure on the card is over once the item works again: going on from the card, resuming it, the bot
/// reporting progress. The card goes back to running in place; the failure stays in the timeline.
#[tokio::test]
async fn a_failure_on_the_card_clears_when_the_item_goes_on() {
    let k = Kit::new();
    router(
        &k,
        |_| json!({"kind": "item", "confidence": 0.95, "signals": ["change"], "title": "改按钮", "bot": "steve"}),
    );
    k.core.say(WS, "把按钮改一下", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let id = ms[1].item_id.clone().unwrap();
    let s = k.db().sessions_of_item(&id).unwrap().pop().unwrap();
    let card = |k: &Kit| {
        k.db()
            .messages(WS)
            .unwrap()
            .into_iter()
            .rfind(|m| !crate::thread::hidden(m) && m.meta["card"]["item"] == json!(id))
            .unwrap()
            .meta["card"]
            .clone()
    };
    let stop = |k: &Kit| {
        k.rt.say(&s.id, "测试都通过了");
        k.rt.end_turn(&k.core, &s.id, "end_turn", None);
        let c = card(k);
        assert_eq!(c["state"], "fail");
        assert!(c["text"].as_str().unwrap().contains("Agent 停下来了"));
        c["decision"].as_str().unwrap().to_string()
    };

    /* went on from the card */
    let d = stop(&k);
    k.core.resolve(&d, "continue", "", "me").unwrap();
    let c = card(&k);
    assert_eq!(c["state"], "run");
    assert!(c.get("text").is_none() && c.get("decision").is_none());

    /* looked at, then resumed: the line stays while it is paused */
    let d = stop(&k);
    k.core.resolve(&d, "look", "", "me").unwrap();
    assert_eq!(card(&k)["state"], "fail");
    k.core
        .item_action(&id, crate::ItemAction::Resume, "me")
        .unwrap();
    assert_eq!(card(&k)["state"], "run");

    /* the bot reports progress */
    stop(&k);
    k.core.tool_update(&s, "继续改", &[]).unwrap();
    assert_eq!(card(&k)["state"], "run");

    /* the failures stay in the item's history */
    let tl = k.db().timeline(&id).unwrap();
    assert_eq!(
        tl.iter()
            .filter(|t| t.text.starts_with("Agent 停下来了"))
            .count(),
        3
    );
}

/// A tool call is on the live line from the moment it begins: `steve.tool` with `running` and the
/// call's category, then the finished one.
#[tokio::test]
async fn a_tool_call_is_shown_while_it_runs() {
    let k = Kit::new();
    let fr = FakeResearch::new(vec![
        Step::Running("Bash", "exec", "du -sh ~"),
        Step::Sleep(20),
        Step::Tool("Bash", "du -sh ~"),
        Step::Text("主目录 12G。"),
    ]);
    assert!(k.core.set_researcher(fr.clone()));
    router(
        &k,
        |_| json!({"kind": "research", "confidence": 0.9, "signals": ["lookup"], "title": "", "goal": "", "bot": "steve", "project": null}),
    );
    let mid = k.core.say(WS, "主目录占了多少", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let calls: Vec<(String, String, String, bool)> = k
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            steve_types::BusEvent::Live(steve_types::LiveEvent::Work(
                steve_types::WorkLiveEvent::SteveTool {
                    mid: m,
                    name,
                    brief,
                    kind,
                    running,
                    ..
                },
            )) if m.as_str() == mid.as_str() => {
                Some((name.clone(), kind.clone(), brief.clone(), *running))
            }
            _ => None,
        })
        .collect();
    let call = |kind: &str, running| ("Bash".into(), kind.into(), "du -sh ~".into(), running);
    assert_eq!(calls, [call("exec", true), call("", false)]);
    /* only what finished is a step of the answer */
    let tools = ms[1].meta["steps"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert_eq!(tools[0]["status"], "ok");
}

#[tokio::test]
async fn offer_carries_route_tags_into_preview_and_item() {
    let k = Kit::new();
    let tag = k
        .db()
        .tag_create(WS, "文档", "domain", "文档与资料", "owner")
        .unwrap();
    k.db()
        .store()
        .bots()
        .seed(
            "bot_doc",
            false,
            &steve_store::NewBot {
                name: "文档".into(),
                role: Some("写和整理文档".into()),
                harness: "fixture".into(),
                perm_mode: Some("auto".into()),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
    let res = FakeResearch::new(vec![Step::Text("已梳理现状。")]);
    *res.offers.lock().unwrap() = vec![crate::gateway::Offer {
        title: "更新说明".into(),
        goal: "整理本周变更".into(),
        bot: Some("bot_doc".into()),
        why: Some("文档 Bot 负责整理文档与变更说明".into()),
        ..Default::default()
    }];
    k.core.set_researcher(res);
    let tid = tag.id.clone();
    router(&k, move |_| {
        json!({
            "kind": "item",
            "confidence": 0.6,
            "signals": ["change"],
            "title": "更新说明",
            "goal": "整理本周变更",
            "tags": [tid],
            "project": null
        })
    });
    k.core
        .say(WS, "本周变更是不是得整理一下，你看看", &[])
        .unwrap();
    let ms = settle(&k, 2).await;
    let offer = &ms[1].meta["offers"][0];
    assert_eq!(offer["state"], "open", "{offer}");
    assert_eq!(offer["tags"], json!([tag.id]), "{offer}");
    assert_eq!(offer["bot"], "bot_doc", "{offer}");
    assert_eq!(offer["reason"], "steve_selected", "{offer}");
    assert_eq!(offer["why"], "文档 Bot 负责整理文档与变更说明", "{offer}");
    assert!(offer.get("rejected").is_none(), "{offer}");

    let handled = k.core.offer(WS, &ms[1].id, true, None, None).unwrap();
    let item = handled.item.unwrap();
    assert_eq!(item.bot_id.as_deref(), Some("bot_doc"));
    assert!(k.db().tags_of_item(&item.id).unwrap().contains(&tag.id));
    let initial = k
        .db()
        .store()
        .read(|r| steve_store::bot_dispatch::initial(r, &item.id))
        .unwrap()
        .unwrap();
    assert_eq!(
        initial.explanation.reason,
        steve_types::PlacementReason::SteveSelected
    );
    assert_eq!(
        initial.explanation.why.as_deref(),
        Some("文档 Bot 负责整理文档与变更说明")
    );
}

#[tokio::test]
async fn offer_invalid_steve_choice_is_rejected_without_silent_swap() {
    let k = Kit::new();
    for (id, enabled) in [("bot_doc", true), ("bot_off", false)] {
        k.db()
            .store()
            .bots()
            .seed(
                id,
                false,
                &steve_store::NewBot {
                    name: id.into(),
                    harness: "fixture".into(),
                    enabled: Some(enabled),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();
    }
    let res = FakeResearch::new(vec![Step::Text("建议交给 bot_off 处理。")]);
    *res.offers.lock().unwrap() = vec![crate::gateway::Offer {
        title: "整理变更".into(),
        goal: "补齐本周文档".into(),
        bot: Some("bot_off".into()),
        why: Some("曾经做过类似任务".into()),
        ..Default::default()
    }];
    k.core.set_researcher(res);
    router(&k, |_| {
        json!({
            "kind": "item",
            "confidence": 0.6,
            "signals": ["change"],
            "title": "整理变更",
            "goal": "补齐本周文档",
            "project": null
        })
    });
    k.core.say(WS, "你看看这份文档要怎么改", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let offer = &ms[1].meta["offers"][0];
    assert_eq!(offer["state"], "open", "{offer}");
    assert_eq!(offer["bot"], "bot_off", "{offer}");
    assert_eq!(offer["rejected"], "bot", "{offer}");
    assert!(offer.get("reason").is_none(), "{offer}");

    // Taking without owner override must return 409 placement refusal, never silently swap to dev.
    let err = k.core.offer(WS, &ms[1].id, true, None, None).unwrap_err();
    assert!(
        matches!(
            err,
            crate::CoreError::OfferPlacement {
                blocked: steve_types::PlacementBlocked {
                    reason: steve_types::PlacementRejection::Bot,
                    ..
                },
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(items(&k), 0);

    // Owner overriding to an eligible Bot succeeds and records Explicit.
    let handled = k
        .core
        .offer(WS, &ms[1].id, true, Some("bot_doc"), None)
        .unwrap();
    let item = handled.item.unwrap();
    assert_eq!(item.bot_id.as_deref(), Some("bot_doc"));
    let initial = k
        .db()
        .store()
        .read(|r| steve_store::bot_dispatch::initial(r, &item.id))
        .unwrap()
        .unwrap();
    assert_eq!(
        initial.explanation.reason,
        steve_types::PlacementReason::Explicit
    );
}

#[tokio::test]
async fn offer_explicit_bot_override_and_failed_override_recovery() {
    let k = Kit::new();
    for (id, enabled) in [("bot_doc", true), ("bot_off", false)] {
        k.db()
            .store()
            .bots()
            .seed(
                id,
                false,
                &steve_store::NewBot {
                    name: id.into(),
                    harness: "fixture".into(),
                    enabled: Some(enabled),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();
    }
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({"kind": "answer", "confidence": 0.9}).to_string())
        } else {
            Ok(json!({
                "thought": "想",
                "answer": "直接回答",
                "offers": [{"title": "补文档", "goal": "补齐说明"}]
            })
            .to_string())
        }
    });
    k.core.say(WS, "帮我看下这部分", &[]).unwrap();
    let ms = settle(&k, 2).await;
    // With >=2 eligible Bots and no Steve selection, OFFER leaves bot unset instead of scoring.
    assert!(
        ms[1].meta["offers"][0]["bot"].is_null(),
        "{}",
        ms[1].meta["offers"][0]
    );
    assert!(
        ms[1].meta["offers"][0].get("rejected").is_none(),
        "{}",
        ms[1].meta["offers"][0]
    );

    let err = k
        .core
        .offer(WS, &ms[1].id, true, Some("bot_off"), None)
        .unwrap_err();
    assert!(
        matches!(
            err,
            crate::CoreError::OfferPlacement {
                blocked: steve_types::PlacementBlocked {
                    reason: steve_types::PlacementRejection::Bot,
                    ..
                },
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(
        k.db().message(&ms[1].id).unwrap().unwrap().meta["offers"][0]["state"],
        "open"
    );
    assert_eq!(items(&k), 0);

    let ok = k
        .core
        .offer(WS, &ms[1].id, true, Some("bot_doc"), None)
        .unwrap();
    let item = ok.item.unwrap();
    assert_eq!(item.bot_id.as_deref(), Some("bot_doc"));
    let initial = k
        .db()
        .store()
        .read(|r| steve_store::bot_dispatch::initial(r, &item.id))
        .unwrap()
        .unwrap();
    assert_eq!(
        initial.explanation.reason,
        steve_types::PlacementReason::Explicit
    );
    let saved = k.db().message(&ms[1].id).unwrap().unwrap();
    assert_eq!(saved.meta["offers"][0]["state"], "taken");
    assert_eq!(saved.meta["offers"][0]["bot"], "bot_doc");
    assert_eq!(saved.meta["offers"][0]["reason"], "explicit");
    assert!(saved.meta["offers"][0].get("rejected").is_none());
}

#[tokio::test]
async fn multi_offer_decomposition_validates_atomically_and_wires_toposorted_deps() {
    let k = Kit::new();
    steve_store::testkit::hub::mutations::seed_users(db_store(&k)).unwrap();
    db_store(&k)
        .write::<_, steve_store::StoreError>(|tx| {
            for id in ["mini", "mbp"] {
                let code = format!("code-{id}");
                steve_store::nodes::create_pairing_as(tx, &code, "u", 1, 9999, true)?;
                steve_store::nodes::claim_pairing(
                    tx,
                    &code,
                    &steve_store::nodes::NewNode {
                        node_id: id,
                        name: id,
                        pubkey: &[0u8; 32],
                        fingerprint: id,
                    },
                    2,
                )?;
            }
            steve_store::bot_admin::set_bindings(tx, WS, "dev", &["mini".into(), "mbp".into()])?;
            steve_store::nodes::set_tags(tx, "mini", &["macos".into()])?;
            steve_store::nodes::set_tags(tx, "mbp", &["macos".into(), "fast".into()])?;
            Ok(())
        })
        .unwrap();

    let res = FakeResearch::new(vec![Step::Text("已拆解成先改接口再写 UI 两步。")]);
    *res.offers.lock().unwrap() = vec![
        crate::gateway::Offer {
            key: Some("ui".into()),
            title: "前端页面".into(),
            goal: "接入新接口".into(),
            node_tags: vec!["macos".into(), "fast".into()],
            project: Some(None),
            deps: vec!["api".into()],
            ..Default::default()
        },
        crate::gateway::Offer {
            key: Some("api".into()),
            title: "后端接口".into(),
            goal: "实现新 API".into(),
            node: Some("mini".into()),
            project: Some(None),
            ..Default::default()
        },
        crate::gateway::Offer {
            key: Some("skip".into()),
            title: "顺手清理".into(),
            goal: "无关清理".into(),
            ..Default::default()
        },
    ];
    k.core.set_researcher(res);
    router(
        &k,
        |_| json!({"kind": "research", "confidence": 0.9, "signals": ["question"]}),
    );
    k.core.say(WS, "把这块重构拆一下怎么分工", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let msg_id = ms[1].id.clone();
    assert_eq!(ms[1].meta["offers"].as_array().unwrap().len(), 3);
    assert_eq!(ms[1].meta["offers"][0]["deps"], json!(["api"]));

    // Dismiss the optional third card alone without disturbing "ui" or "api".
    let dismissed = k
        .core
        .offer_action(
            WS,
            &msg_id,
            crate::thread::OfferAction::Dismiss {
                offer_ids: vec!["skip".into()],
            },
            None,
        )
        .unwrap();
    assert!(!dismissed.already);
    let mid_msg = k.db().message(&msg_id).unwrap().unwrap();
    assert_eq!(mid_msg.meta["offers"][2]["state"], "dismissed");
    assert_eq!(mid_msg.meta["offers"][0]["state"], "open");
    assert_eq!(mid_msg.meta["offers"][1]["state"], "open");

    // Cannot take dependent card "ui" alone while sibling "api" is still open.
    let err = k
        .core
        .offer_action(
            WS,
            &msg_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("ui".into()),
                overrides: Default::default(),
            },
            None,
        )
        .unwrap_err();
    assert!(matches!(err, crate::CoreError::Status(400, _)), "{err}");
    assert_eq!(items(&k), 0);

    // Atomic batch pre-validation: invalid node on "ui" blocks the whole batch with zero items created.
    let blocked_batch = k
        .core
        .offer_action(
            WS,
            &msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "api".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "ui".into(),
                        overrides: crate::thread::OfferOverride {
                            node: Some(Some("nonexistent-node".into())),
                            ..Default::default()
                        },
                    },
                ],
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(blocked_batch, crate::CoreError::OfferPlacement { .. }),
        "{blocked_batch}"
    );
    assert_eq!(items(&k), 0, "failed batch must leave zero partial items");

    // Batch take succeeds in topological order ("api" created before "ui"), wiring dependency & nodes.
    let batch = k
        .core
        .offer_action(
            WS,
            &msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "ui".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "api".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    assert!(!batch.already);
    assert_eq!(batch.items.len(), 2);
    let api_item = &batch.items[0];
    let ui_item = &batch.items[1];
    assert_eq!(api_item.title, "后端接口");
    assert_eq!(ui_item.title, "前端页面");

    let api_place = db_store(&k)
        .read(|r| steve_store::bot_dispatch::initial(r, &api_item.id))
        .unwrap()
        .unwrap();
    let ui_place = db_store(&k)
        .read(|r| steve_store::bot_dispatch::initial(r, &ui_item.id))
        .unwrap()
        .unwrap();
    assert_eq!(api_place.node.as_str(), "mini");
    assert_eq!(ui_place.node.as_str(), "mbp");

    let ui_deps = db_store(&k).deps().of(&ui_item.id).unwrap();
    assert_eq!(ui_deps, vec![api_item.id.clone()]);
}

fn db_store(k: &Kit) -> &steve_store::Store {
    k.db().store()
}

#[tokio::test]
async fn reroute_to_item_and_promote_succeed_when_router_fails() {
    let k = Kit::new();
    let prj = k
        .db()
        .store()
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "p".into(),
                description: String::new(),
                device_id: "hub".into(),
                path: "/tmp/p".into(),
                kind: "dir".into(),
                worktree: false,
                default_bot: None,
                release: None,
                ..Default::default()
            },
        )
        .unwrap();
    k.db()
        .store()
        .bots()
        .patch_in(
            WS,
            "steve",
            &steve_store::BotPatch {
                default_project: Some(Some(prj.id.clone())),
                ..Default::default()
            },
            "me",
        )
        .unwrap();

    // 1. User message routed to answer, then router starts failing; reroute(Item) still creates an item.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({"kind": "answer", "confidence": 0.9}).to_string())
        } else {
            Ok(json!({"thought": "", "answer": "先聊两句"}).to_string())
        }
    });
    let q = "这是一个超过二十四个字的普通话题我们先在这里简单聊两句";
    let origin = k.core.say(WS, q, &[]).unwrap();
    let ms = settle(&k, 2).await;
    assert_eq!(items(&k), 0);

    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Err(msg("Command timed out after 60000 ms"))
        } else {
            Err(msg("unexpected"))
        }
    });
    let rerouted = k
        .core
        .reroute(WS, &origin, RerouteTo::Item, None)
        .await
        .unwrap();
    assert!(!rerouted.already);
    let made = rerouted.item.unwrap();
    assert_eq!(made.title, crate::thread::fallback_title(q));
    assert!(made.title_fallback);
    assert_eq!(made.project_id, None);
    assert_eq!(k.db().goal(&made.id).unwrap(), q);

    // 2. Promoting an assistant chat reply when router returns unusable output also creates an item.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({"kind": "answer", "confidence": 0.9}).to_string())
        } else {
            Ok(json!({"thought": "", "answer": "可以这样改。"}).to_string())
        }
    });
    let q2 = "帮我梳理另一个同样超过二十四个字的聊天转事项请求";
    k.core.say(WS, q2, &[]).unwrap();
    let ms2 = settle(&k, ms.len() + 3).await;
    let chat_reply = ms2.last().unwrap().id.clone();

    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok("not valid json".into())
        } else {
            Err(msg("unexpected"))
        }
    });
    let promoted = k.core.promote(WS, &chat_reply, None).await.unwrap();
    assert_eq!(promoted.title, crate::thread::fallback_title(q2));
    assert!(promoted.title_fallback);
    assert_eq!(promoted.project_id, None);
    assert_eq!(k.db().goal(&promoted.id).unwrap(), q2);
}

#[tokio::test]
async fn unusable_router_output_retries_once_then_succeeds_or_fails_explicitly() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. First router output is unusable, second succeeds -> turn recovers without failing.
    let k = Kit::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            let n = c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok("not json at all".into())
            } else {
                Ok(json!({"kind": "answer", "confidence": 0.9}).to_string())
            }
        } else {
            Ok(json!({"thought": "", "answer": "重试后回答"}).to_string())
        }
    });
    let mid = k.core.say(WS, "随便聊句什么", &[]).unwrap();
    let ms = settle(&k, 2).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(ms[1].text, "重试后回答");
    assert_eq!(route_log(&k, &mid).outcome, "answered");

    // 2. Persistent unusable output exhausts the single retry and commits localized failure.
    let calls_fail = Arc::new(AtomicUsize::new(0));
    let cf = calls_fail.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            cf.fetch_add(1, Ordering::SeqCst);
            Ok("still invalid".into())
        } else {
            Ok(json!({"thought": "", "answer": "不应回答"}).to_string())
        }
    });
    let mid2 = k.core.say(WS, "再来一句", &[]).unwrap();
    eventually_sync(
        "persistent unusable router output fails after bounded retry",
        || route_opt(&k, &mid2).is_some_and(|l| l.reply_message_id.is_some()),
    )
    .await;
    assert_eq!(calls_fail.load(Ordering::SeqCst), 2);
    let l = route_log(&k, &mid2);
    assert_eq!(l.outcome, "failed");
    assert_eq!(l.error_code.as_deref(), Some("route_failed"));
    let reply = k
        .db()
        .message(l.reply_message_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(reply.text, steve_i18n::t!("core.thread.route_failed"));
}

#[tokio::test]
async fn batch_offer_posts_dedicated_cards_so_flowback_never_collides_and_supports_retries() {
    use steve_types::{DecisionStatus, OfferState, ThreadOffer};

    let k = Kit::new();
    let offer_reply = json!({
        "thought": "",
        "answer": "拆解为两步卡片推进。",
        "offers": [
            {"key": "a", "title": "步 A", "goal": "执行步 A", "bot": "dev", "project": null},
            {"key": "b", "title": "步 B", "goal": "执行步 B", "bot": "dev", "project": null, "deps": ["a"]}
        ]
    })
    .to_string();
    let reply_clone = offer_reply.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            Ok(r#"{"kind":"answer","confidence":0.9}"#.into())
        } else {
            Ok(reply_clone.clone())
        }
    });
    k.core.say(WS, "请帮我拆两步做", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let offer_msg_id = ms[1].id.clone();

    let taken_all = k
        .core
        .offer_action(
            WS,
            &offer_msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "a".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "b".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    assert!(!taken_all.already);
    let msg_taken = k.db().message(&offer_msg_id).unwrap().unwrap();
    let offers_after: Vec<ThreadOffer> =
        serde_json::from_value(msg_taken.meta["offers"].clone()).unwrap();
    assert_eq!(offers_after.len(), 2);
    assert_eq!(offers_after[0].state, OfferState::Taken);
    assert_eq!(offers_after[1].state, OfferState::Taken);
    let item_a = offers_after[0].item.clone().unwrap();
    let item_b = offers_after[1].item.clone().unwrap();
    assert_ne!(item_a, item_b);

    // M2: Retrying an already-taken card in the batch returns `already = true` idempotently.
    let retry_handled = k
        .core
        .offer_action(
            WS,
            &offer_msg_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("b".into()),
                overrides: Default::default(),
            },
            None,
        )
        .unwrap();
    assert!(retry_handled.already);

    // #1225: One uncarded batch summary message + one dedicated `card_only` card message per item,
    // all quoting `offer_msg_id` so batch cards and later flow-back relocations show their offer title.
    let origin_id = ms[0].id.clone();
    let all_msgs = k.db().messages(WS).unwrap();
    let summary = all_msgs
        .iter()
        .find(|m| {
            m.meta.get("reply_to").and_then(Value::as_str) == Some(offer_msg_id.as_str())
                && m.meta.get("card").is_none()
        })
        .expect("uncarded batch summary message");
    assert_eq!(summary.meta["batch_items"], json!([item_a, item_b]));
    let card_msgs: Vec<_> = all_msgs
        .iter()
        .filter(|m| {
            m.meta.get("origin").and_then(Value::as_str) == Some(origin_id.as_str())
                && m.meta.get("card_only").and_then(Value::as_bool) == Some(true)
        })
        .collect();
    assert_eq!(card_msgs.len(), 2, "{all_msgs:#?}");
    assert!(
        card_msgs
            .iter()
            .all(|m| m.meta.get("reply_to").and_then(Value::as_str) == Some(offer_msg_id.as_str())),
        "batch card_only messages must quote the offer message: {card_msgs:#?}"
    );
    let card_a_id = card_msgs
        .iter()
        .find(|m| {
            m.meta
                .get("card")
                .and_then(|c| c.get("item"))
                .and_then(Value::as_str)
                == Some(item_a.as_str())
        })
        .expect("card_a host")
        .id
        .clone();
    let card_b_id = card_msgs
        .iter()
        .find(|m| {
            m.meta
                .get("card")
                .and_then(|c| c.get("item"))
                .and_then(Value::as_str)
                == Some(item_b.as_str())
        })
        .expect("card_b host")
        .id
        .clone();
    assert_ne!(card_a_id, card_b_id);

    // Flowback events (`deliver` on A, `reply` on B) update each item's own card without overwriting the other.
    crate::thread::flowback::flow(
        k.db(),
        &item_a,
        crate::thread::flowback::Update {
            kind: "deliver",
            text: "A 交付摘要".into(),
            decision: Some("dec_a".into()),
            reference: None,
            full: false,
        },
    )
    .unwrap();
    crate::thread::flowback::flow(
        k.db(),
        &item_b,
        crate::thread::flowback::Update {
            kind: "reply",
            text: "B 进展汇报".into(),
            decision: None,
            reference: None,
            full: false,
        },
    )
    .unwrap();
    let card_a_after = k.db().message(&card_a_id).unwrap().unwrap();
    let card_b_after = k.db().message(&card_b_id).unwrap().unwrap();
    assert_eq!(card_a_after.meta["card"]["item"], json!(item_a));
    assert_eq!(
        card_a_after.meta["card"]["delivery"]["decision"],
        json!("dec_a")
    );
    assert_eq!(card_a_after.meta["card"]["decision"], json!("dec_a"));
    assert!(card_a_after.meta["card"].get("reply").is_none());

    assert_eq!(card_b_after.meta["card"]["item"], json!(item_b));
    assert_eq!(
        card_b_after.meta["card"]["reply"]["text"],
        json!("B 进展汇报")
    );
    assert!(card_b_after.meta["card"].get("delivery").is_none());
    assert!(card_b_after.meta["card"].get("decision").is_none());

    // M2: Dismissing prerequisite card A lets dependent card B be dispatched alone.
    k.core.say(WS, "再来两步试试单独派发", &[]).unwrap();
    let ms2 = settle(&k, all_msgs.len() + 2).await;
    let msg2_id = ms2.last().unwrap().id.clone();
    k.core
        .offer_action(
            WS,
            &msg2_id,
            crate::thread::OfferAction::Dismiss {
                offer_ids: vec!["a".into()],
            },
            None,
        )
        .unwrap();
    let _taken_q = k
        .core
        .offer_action(
            WS,
            &msg2_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("b".into()),
                overrides: Default::default(),
            },
            None,
        )
        .unwrap();
    let msg2_taken = k.db().message(&msg2_id).unwrap().unwrap();
    let offers2: Vec<ThreadOffer> =
        serde_json::from_value(msg2_taken.meta["offers"].clone()).unwrap();
    assert_eq!(offers2[0].state, OfferState::Dismissed);
    assert_eq!(offers2[1].state, OfferState::Taken);
    let item_q = offers2[1].item.as_deref().unwrap();
    assert!(k.db().store().deps().of(item_q).unwrap().is_empty());

    // #8: Unplaced batch items localize waiting state instead of rendering "交给 它".
    k.db()
        .store()
        .bots()
        .patch(
            "dev",
            &steve_store::BotPatch {
                enabled: Some(false),
                ..Default::default()
            },
            "u",
        )
        .unwrap();
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(r#"{"kind":"answer","confidence":0.9}"#.into())
        } else {
            Ok(json!({
                "thought": "",
                "answer": "无可执行 Bot 时的两步方案。",
                "offers": [
                    {"key": "u1", "title": "无Bot一步", "goal": "G1", "project": null},
                    {"key": "u2", "title": "无Bot二步", "goal": "G2", "project": null}
                ]
            })
            .to_string())
        }
    });
    let count_before_unplaced = k.db().messages(WS).unwrap().len();
    k.core.say(WS, "无 Bot 时拆解测试", &[]).unwrap();
    let ms3 = settle(&k, count_before_unplaced + 2).await;
    let msg3_id = ms3.last().unwrap().id.clone();
    k.core
        .offer_action(
            WS,
            &msg3_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "u1".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "u2".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    let summary3 = k
        .db()
        .messages(WS)
        .unwrap()
        .into_iter()
        .find(|m| {
            m.meta.get("reply_to").and_then(Value::as_str) == Some(msg3_id.as_str())
                && m.meta.get("card").is_none()
        })
        .expect("unplaced batch summary");
    assert!(!summary3.text.contains("交给 它"), "{}", summary3.text);
    assert!(
        summary3.text.contains("待选执行 Bot") || summary3.text.contains("awaiting Bot selection"),
        "{}",
        summary3.text
    );
    let _ = DecisionStatus::Open;
}

#[tokio::test]
async fn batch_offer_prevalidation_slot_reclaim_mid_batch_persistence_and_pin_clears_tags() {
    use steve_types::{OfferState, PlacementBlocked, PlacementRejection, ThreadOffer};

    let k = Kit::new();
    steve_store::testkit::hub::mutations::seed_users(k.db().store()).unwrap();
    k.db()
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            let code = "code-mini";
            steve_store::nodes::create_pairing_as(tx, code, "u", 1, 9999, true)?;
            steve_store::nodes::claim_pairing(
                tx,
                code,
                &steve_store::nodes::NewNode {
                    node_id: "mini",
                    name: "mini",
                    pubkey: &[0u8; 32],
                    fingerprint: "mini",
                },
                2,
            )?;
            steve_store::bot_admin::set_bindings(tx, WS, "dev", &["mini".into()])?;
            steve_store::nodes::set_tags(tx, "mini", &["fast".into()])?;
            Ok(())
        })
        .unwrap();

    // Blocker #2 (store slot reclaim): rejected dispatch slot can be claimed again cleanly.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(r#"{"kind":"answer","confidence":0.9}"#.into())
        } else {
            Ok(json!({
                "thought": "",
                "answer": "两步拆解。",
                "offers": [
                    {"key": "first", "title": "步一", "goal": "正常目标", "bot": "dev", "project": null},
                    {"key": "second", "title": "步二", "goal": "无Bot坏项目", "project": "missing-proj"}
                ]
            })
            .to_string())
        }
    });
    k.core.say(WS, "检查预校验与槽位回收", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let origin_id = ms[0].id.clone();
    let offer_msg_id = ms[1].id.clone();

    let disp_id = match k
        .db()
        .store()
        .write(|w| {
            steve_store::thread::claim_dispatch_slot(
                w,
                WS,
                &origin_id,
                "create_item",
                "slot:reclaim-test",
                false,
                1,
            )
        })
        .unwrap()
    {
        steve_store::thread::DispatchClaim::Claimed(d) => d.id,
        other => panic!("expected Claimed, got {other:?}"),
    };
    k.db()
        .store()
        .write(|w| steve_store::thread::settle_dispatch(w, &disp_id, "rejected", None, None, 2))
        .unwrap();
    let reclaimed_id = match k
        .db()
        .store()
        .write(|w| {
            steve_store::thread::claim_dispatch_slot(
                w,
                WS,
                &origin_id,
                "create_item",
                "slot:reclaim-test",
                false,
                3,
            )
        })
        .unwrap()
    {
        steve_store::thread::DispatchClaim::Claimed(d) => d.id,
        other => panic!("rejected dispatch slot must reclaim on retry, got {other:?}"),
    };
    assert_eq!(reclaimed_id, disp_id);
    k.db()
        .store()
        .write(|w| {
            steve_store::thread::settle_dispatch(w, &reclaimed_id, "rejected", None, None, 4)
        })
        .unwrap();

    // Blocker #2 (atomicity for unplaced second card): invalid `project` fails pre-validation with 0 items created.
    let err = k
        .core
        .offer_action(
            WS,
            &offer_msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "first".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "second".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            crate::CoreError::OfferPlacement {
                ref offer_id,
                blocked: PlacementBlocked {
                    reason: PlacementRejection::Project,
                    ..
                },
                ..
            } if offer_id == "second"
        ),
        "{err}"
    );
    assert_eq!(items(&k), 0);

    // Passing `project: Some(None)` override on `second` unblocks both cards atomically.
    k.core
        .offer_action(
            WS,
            &offer_msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "first".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "second".into(),
                        overrides: crate::thread::OfferOverride {
                            project: Some(None),
                            ..Default::default()
                        },
                    },
                ],
            },
            None,
        )
        .unwrap();
    assert_eq!(items(&k), 2);

    // Blocker #2 (mid-batch partial persistence): if card 2 fails inside creation after card 1
    // already succeeded, card 1 stays `taken` with its own card message (no orphaned items).
    let before_mid = k.db().messages(WS).unwrap().len();
    k.core.say(WS, "再来一组中途失败测试", &[]).unwrap();
    let ms_mid = settle(&k, before_mid + 2).await;
    let mid_msg = ms_mid.last().unwrap().clone();
    let mid_msg_id = mid_msg.id.clone();
    let mid_origin = mid_msg.meta["origin"].as_str().unwrap().to_string();
    let mid_slot2 = format!("offer:{mid_msg_id}:second");
    let mut patched_meta = mid_msg.meta.clone();
    patched_meta["offers"][1]["project"] = Value::Null;
    k.db()
        .message_patch_meta(&mid_msg_id, &patched_meta)
        .unwrap();
    k.db()
        .store()
        .write(|w| {
            let disp = match steve_store::thread::claim_dispatch_slot(
                w,
                WS,
                &mid_origin,
                "create_item",
                &mid_slot2,
                false,
                1,
            )? {
                steve_store::thread::DispatchClaim::Claimed(d)
                | steve_store::thread::DispatchClaim::Existing(d) => d.id,
            };
            steve_store::thread::settle_dispatch(w, &disp, "unknown", None, None, 2)
        })
        .unwrap();

    let mid_err = k
        .core
        .offer_action(
            WS,
            &mid_msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "first".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "second".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap_err();
    assert_eq!(
        items(&k),
        3,
        "only card 1 created before card 2 error ({mid_err})"
    );
    let mid_after = k.db().message(&mid_msg_id).unwrap().unwrap();
    let mid_offers: Vec<ThreadOffer> =
        serde_json::from_value(mid_after.meta["offers"].clone()).unwrap();
    assert_eq!(mid_offers[0].state, OfferState::Taken);
    let surviving_item = mid_offers[0]
        .item
        .clone()
        .expect("card 1 persisted item id");
    assert_eq!(mid_offers[1].state, OfferState::Open);
    assert!(
        k.db().messages(WS).unwrap().iter().any(|m| {
            m.meta
                .get("card")
                .and_then(|c| c.get("item"))
                .and_then(Value::as_str)
                == Some(surviving_item.as_str())
        }),
        "card 1 must have a host card posted even when card 2 failed mid-batch"
    );

    // #3: Pinning Node clears inherited `node_tags` unless explicit `node_tags` are also supplied.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(r#"{"kind":"answer","confidence":0.9}"#.into())
        } else {
            Ok(json!({
                "thought": "",
                "answer": "需要 gpu 标签的单卡。",
                "offers": [
                    {"key": "pin_test", "title": "标签清零卡", "goal": "验证固定节点", "bot": "dev", "node_tags": ["gpu"], "project": null}
                ]
            })
            .to_string())
        }
    });
    let before_pin = k.db().messages(WS).unwrap().len();
    k.core.say(WS, "测试固定节点清除继承标签", &[]).unwrap();
    let ms_pin = settle(&k, before_pin + 2).await;
    let pin_msg_id = ms_pin.last().unwrap().id.clone();

    // Explicit `node` + explicit `node_tags: ["gpu"]` preserves `"gpu"` and fails with card title in OfferPlacement.
    let err_with_tags = k
        .core
        .offer_action(
            WS,
            &pin_msg_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("pin_test".into()),
                overrides: crate::thread::OfferOverride {
                    node: Some(Some("mini".into())),
                    node_tags: Some(vec!["gpu".into()]),
                    ..Default::default()
                },
            },
            None,
        )
        .unwrap_err();
    assert!(matches!(
        err_with_tags,
        crate::CoreError::OfferPlacement {
            ref offer_id,
            ref offer_title,
            blocked: PlacementBlocked {
                reason: PlacementRejection::Tag,
                ..
            },
        } if offer_id == "pin_test" && offer_title == "标签清零卡"
    ));

    // Pinning `node: Some("mini")` without `node_tags` override clears inherited `"gpu"` -> succeeds cleanly.
    let _pinned = k
        .core
        .offer_action(
            WS,
            &pin_msg_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("pin_test".into()),
                overrides: crate::thread::OfferOverride {
                    node: Some(Some("mini".into())),
                    node_tags: None,
                    ..Default::default()
                },
            },
            None,
        )
        .unwrap();
    let pinned_msg = k.db().message(&pin_msg_id).unwrap().unwrap();
    let pinned_offers: Vec<ThreadOffer> =
        serde_json::from_value(pinned_msg.meta["offers"].clone()).unwrap();
    let pinned_item = pinned_offers[0].item.as_deref().unwrap();
    let saved_tags = k
        .db()
        .store()
        .read(|r| steve_store::nodes::item_tags(r, pinned_item))
        .unwrap();
    assert!(
        saved_tags.is_empty(),
        "expected cleared tags, got {saved_tags:?}"
    );
}

/// Waits deterministically (via `FakeRuntime::stopped` `Notify`, no polling sleep) for any
/// in-flight stop triggered by `ItemAction::Drop` / `reroute(RerouteTo::Inline)` to reach the
/// fake runtime, ends each cancelled turn, and verifies the item reaches `drop`.
async fn finish_dropped(k: &Kit, item_id: &str) {
    for s in k.db().sessions_of_item(item_id).unwrap() {
        let sid = s.id.clone();
        steve_runtime::testkit::eventually_notified(
            format!("Fake runtime observes cancel or terminal drop for {sid}."),
            &k.rt.stopped,
            || async { k.rt.st().cancelled.contains(&sid) || k.item_label(item_id) == "drop" },
        )
        .await;
        if k.rt.st().cancelled.contains(&s.id) && k.item_label(item_id) != "drop" {
            k.rt.end_turn(&k.core, &s.id, "cancelled", None);
        }
    }
    assert_eq!(k.item_label(item_id), "drop");
}

#[tokio::test]
async fn multi_offer_confirm_guard_keys_warnings_cycles_and_batch_reroute_inline() {
    use crate::gateway::Offer;
    use steve_types::{OfferWarning, ThreadOffer};

    // #5, #6, M4: Numeric/positional key collisions ("0","1","2"), duplicate keys, bad deps,
    // cycle breaking, and invalid/excess node_tags emit typed OfferWarnings in offers_meta.
    let k = Kit::new();
    let raw_offers: Vec<Offer> = serde_json::from_value(json!([
        {"key": "0", "title": "零号", "goal": "G0", "node_tags": ["ok", "bad tag"]},
        {"key": "1", "title": "一号", "goal": "G1", "deps": ["0", "1", "nope", "later"]},
        {"key": "2", "title": "二号", "goal": "G2", "deps": ["3"]},
        {"key": "dup", "title": "重复 A", "goal": "GD1"},
        {"key": "dup", "title": "重复 B", "goal": "GD2"},
        {"key": "cy_a", "title": "环 A", "goal": "GC1", "deps": ["cy_b"]},
        {"key": "cy_b", "title": "环 B", "goal": "GC2", "deps": ["cy_a"]},
        {"key": "k8", "title": "八号", "goal": "G8"},
        {"key": "k9", "title": "九号", "goal": "G9"},
        {"key": "k10", "title": "十号", "goal": "G10"},
        {"key": "k11", "title": "十一号", "goal": "G11"},
        {"key": "k12", "title": "十二号", "goal": "G12"},
        {"key": "later", "title": "超限十三号", "goal": "G13"}
    ]))
    .unwrap();
    let meta = k.core.offers_meta(WS, &raw_offers, None, &[]).unwrap();
    let parsed: Vec<ThreadOffer> = serde_json::from_value(meta).unwrap();
    assert_eq!(parsed.len(), crate::gateway::MAX_OFFERS_PER_REPLY);
    assert_eq!(parsed[0].id, "0");
    assert_eq!(parsed[0].node_tags, vec!["ok".to_string()]);
    assert!(parsed[0].warnings.contains(&OfferWarning::InvalidNodeTags));
    assert_eq!(parsed[1].id, "1");
    assert_eq!(
        parsed[1].deps,
        vec!["0".to_string()],
        "explicit key '0' must resolve accurately without positional-alias collision"
    );
    assert!(
        parsed[1]
            .warnings
            .contains(&OfferWarning::SelfDep { dep: "1".into() })
    );
    assert!(
        parsed[1]
            .warnings
            .contains(&OfferWarning::UnknownDep { dep: "nope".into() })
    );
    assert!(parsed[1].warnings.contains(&OfferWarning::BeyondCapDep {
        dep: "later".into()
    }));
    assert_eq!(parsed[4].id, "5");
    assert!(
        parsed[4]
            .warnings
            .contains(&OfferWarning::DuplicateKey { key: "dup".into() })
    );
    assert!(
        parsed
            .iter()
            .flat_map(|o| o.warnings.iter())
            .any(|w| matches!(w, OfferWarning::CycleBroken { .. })),
        "cycle between cy_a and cy_b must emit CycleBroken warning: {parsed:?}"
    );

    // #4, M4, #7: Confirming with bare "好" asks for card selection on >1 open offers; forced cycle returns 400;
    // batch `reroute(to: Inline)` drops all created items and frees their dispatch slots.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            let m = p
                .lines()
                .rfind(|l| l.starts_with("User message: "))
                .and_then(|l| serde_json::from_str::<String>(&l["User message: ".len()..]).ok())
                .unwrap_or_default();
            assert_ne!(
                m, "好",
                "bare confirmation of multiple open offers must be handled before router"
            );
            Ok(r#"{"kind":"answer","confidence":0.95}"#.into())
        } else {
            Ok(json!({
                "thought": "",
                "answer": "两张卡方案。",
                "offers": [
                    {"key": "r1", "title": "步 1", "goal": "G1", "bot": "dev", "project": null},
                    {"key": "r2", "title": "步 2", "goal": "G2", "bot": "dev", "project": null, "deps": ["r1"]}
                ]
            })
            .to_string())
        }
    });
    k.core.say(WS, "出两张卡片", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let msg_id = ms[1].id.clone();

    // Bare "好" must NOT auto-dispatch card 0 and must reply asking user to pick a card or Dispatch all.
    k.core.say(WS, "好", &[]).unwrap();
    let ms2 = settle(&k, 4).await;
    assert_eq!(items(&k), 0);
    assert_eq!(
        ms2[3].text,
        steve_i18n::t!("core.thread.offer_confirm_multiple", count = 2)
    );

    // TakeOne without offer_id and RerouteTo::Item on >1 open offers both return 400.
    let err_select = k
        .core
        .offer_action(
            WS,
            &msg_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: None,
                overrides: Default::default(),
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(err_select, crate::CoreError::Status(400, _)),
        "{err_select}"
    );
    let err_reroute_item = k
        .core
        .reroute(WS, &msg_id, RerouteTo::Item, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err_reroute_item, crate::CoreError::Status(400, _)),
        "{err_reroute_item}"
    );

    // M4: Direct cycle injected into persisted `meta.offers` returns localized 400 cycle error.
    let original_meta = k.db().message(&msg_id).unwrap().unwrap().meta;
    let mut cyclic_meta = original_meta.clone();
    cyclic_meta["offers"][0]["deps"] = json!(["r2"]);
    k.db().message_patch_meta(&msg_id, &cyclic_meta).unwrap();
    let cyc_err = k
        .core
        .offer_action(
            WS,
            &msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "r1".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "r2".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(cyc_err, crate::CoreError::Status(400, _)),
        "{cyc_err}"
    );
    assert_eq!(
        cyc_err.to_string(),
        steve_i18n::t!("core.thread.offer_cycle")
    );
    k.db().message_patch_meta(&msg_id, &original_meta).unwrap();

    // #7: Batch dispatch then reroute back to Inline drops both items and frees both dispatch slots.
    let _taken_batch = k
        .core
        .offer_action(
            WS,
            &msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "r1".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "r2".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    let taken = k.db().message(&msg_id).unwrap().unwrap();
    let taken_offers: Vec<ThreadOffer> =
        serde_json::from_value(taken.meta["offers"].clone()).unwrap();
    let id1 = taken_offers[0].item.clone().unwrap();
    let id2 = taken_offers[1].item.clone().unwrap();
    k.gw.set(|_, _| Ok(r#"{"thought":"","answer":"改回对话的综合回答","offers":null}"#.into()));
    // Hold `stop_gate` on a helper thread across `reroute` (never holding a sync guard across
    // `.await`) to deterministically exercise late cancellation delivery from `Tx::drop`'s
    // `spawn_blocking` worker, then release and await cancellation via `FakeRuntime::stopped`.
    let rt_for_gate = k.rt.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let gate_thread = std::thread::spawn(move || {
        let _gate = rt_for_gate.stop_gate.write().unwrap();
        locked_tx.send(()).unwrap();
        let _ = release_rx.recv();
    });
    locked_rx.recv().unwrap();
    let reroute_res = k.core.reroute(WS, &msg_id, RerouteTo::Inline, None).await;
    let s1_ids: Vec<String> = k
        .db()
        .sessions_of_item(&id1)
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    let cancel_held =
        !s1_ids.is_empty() && s1_ids.iter().all(|sid| !k.rt.st().cancelled.contains(sid));
    release_tx.send(()).unwrap();
    gate_thread.join().unwrap();
    reroute_res.unwrap();
    assert!(
        cancel_held,
        "stop_gate must hold reroute's off-lock cancel until released"
    );
    finish_dropped(&k, &id1).await;
    finish_dropped(&k, &id2).await;
    assert_eq!(k.item_label(&id1), "drop");
    assert_eq!(k.item_label(&id2), "drop");
    let remaining_applied = k
        .db()
        .store()
        .read(|r| steve_store::thread::dispatches_by_origin(r, WS, &ms[0].id, "create_item"))
        .unwrap()
        .into_iter()
        .filter(|d| d.state == "applied")
        .count();
    assert_eq!(
        remaining_applied, 0,
        "reroute(inline) must release every batch dispatch slot"
    );
}

#[tokio::test]
async fn batch_reroute_inline_protects_delivered_items_scopes_to_card_and_reresearches() {
    use steve_types::{DecisionStatus, ThreadOffer};

    let k = Kit::new();
    let fr = FakeResearch::new(vec![Step::Text("重新调研方案")]);
    *fr.offers.lock().unwrap() = vec![
        crate::gateway::Offer {
            key: Some("a".into()),
            title: "任务 A".into(),
            goal: "新 A".into(),
            bot: Some("dev".into()),
            node: None,
            node_tags: vec![],
            project: Some(None),
            deps: vec![],
            relations: vec![],
            why: None,
            ..Default::default()
        },
        crate::gateway::Offer {
            key: Some("b".into()),
            title: "任务 B".into(),
            goal: "新 B".into(),
            bot: Some("dev".into()),
            node: None,
            node_tags: vec![],
            project: Some(None),
            deps: vec![],
            relations: vec![],
            why: None,
            ..Default::default()
        },
    ];
    k.core.set_researcher(fr);
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(r#"{"kind":"answer","confidence":0.95}"#.into())
        } else {
            Ok(json!({
                "thought": "",
                "answer": "拆成两张卡片。",
                "offers": [
                    {"key": "a", "title": "任务 A", "goal": "做 A", "bot": "dev", "project": null},
                    {"key": "b", "title": "任务 B", "goal": "做 B", "bot": "dev", "project": null}
                ]
            })
            .to_string())
        }
    });

    let origin = k.core.say(WS, "派两张卡测试交付保护", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let offer_msg_id = ms[1].id.clone();

    let taken = k
        .core
        .offer_action(
            WS,
            &offer_msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "a".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "b".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    let id_a = taken.items[0].id.clone();
    let id_b = taken.items[1].id.clone();
    let summary_msg_id = taken.message_id.clone();
    let all_msgs = k.db().messages(WS).unwrap();
    let card_a_msg_id = all_msgs
        .iter()
        .find(|m| m.item_id.as_deref() == Some(id_a.as_str()) && m.meta.get("card").is_some())
        .expect("card A")
        .id
        .clone();
    let card_b_msg_id = all_msgs
        .iter()
        .find(|m| m.item_id.as_deref() == Some(id_b.as_str()) && m.meta.get("card").is_some())
        .expect("card B")
        .id
        .clone();

    // Deliver item A so it has an open `accept` decision; B remains active.
    k.db()
        .item_patch(&id_a, crate::patch![accept_mode: Some("human".to_string())])
        .unwrap();
    let s_a = k.db().sessions_of_item(&id_a).unwrap().pop().unwrap();
    k.core
        .tool_deliver(&s_a, "A 的交付摘要内容", &[], &[], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &s_a.id, "end_turn", None);
    assert!(
        k.db()
            .decisions_of_item(&id_a)
            .unwrap()
            .iter()
            .any(|d| d.kind == "accept" && d.status == DecisionStatus::Open),
        "item A must have an open accept decision"
    );

    // 1. Whole-batch reroute from origin, offer, or summary must return 409 naming A and drop neither A nor B.
    for trigger_msg in [&origin, &offer_msg_id, &summary_msg_id] {
        let err = k
            .core
            .reroute(WS, trigger_msg, RerouteTo::Inline, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::CoreError::Status(409, _)) && err.to_string().contains(&id_a),
            "expected 409 naming {id_a} for {trigger_msg}, got: {err}"
        );
        assert_eq!(k.item_label(&id_a), "wait");
        assert_eq!(k.item_label(&id_b), "run");
        assert!(
            k.db()
                .decisions_of_item(&id_a)
                .unwrap()
                .iter()
                .any(|d| d.kind == "accept" && d.status == DecisionStatus::Open)
        );
    }

    // 2. Rerouting from delivered item A's card posts A's delivery summary without dropping A or B.
    let handled_a = k
        .core
        .reroute(WS, &card_a_msg_id, RerouteTo::Inline, None)
        .await
        .unwrap();
    assert!(!handled_a.already);
    let posted = k.db().message(&handled_a.message_id).unwrap().unwrap();
    assert!(posted.text.contains("A 的交付摘要内容"));
    assert_eq!(k.item_label(&id_a), "wait");
    assert_eq!(k.item_label(&id_b), "run");
    assert!(
        k.db()
            .decisions_of_item(&id_a)
            .unwrap()
            .iter()
            .any(|d| d.kind == "accept" && d.status == DecisionStatus::Open)
    );

    // 3. Rerouting from undelivered item B's card drops ONLY B (and updates B's card to `drop`), leaving A intact.
    let before_msgs = k.db().messages(WS).unwrap().len();
    k.core
        .reroute(WS, &card_b_msg_id, RerouteTo::Inline, None)
        .await
        .unwrap();
    finish_dropped(&k, &id_b).await;
    assert_eq!(k.item_label(&id_b), "drop");
    assert_eq!(k.item_label(&id_a), "wait");
    assert!(
        k.db()
            .decisions_of_item(&id_a)
            .unwrap()
            .iter()
            .any(|d| d.kind == "accept" && d.status == DecisionStatus::Open),
        "item A's open accept decision must survive when only B is rerouted inline"
    );
    let card_b_after = k.db().message(&card_b_msg_id).unwrap().unwrap();
    assert_eq!(
        card_b_after.meta["card"]["state"], "drop",
        "Minor #3: dropped card must record state=drop instead of staying run"
    );
    let settled_reroute = settle(&k, before_msgs + 1).await;
    assert!(
        settled_reroute
            .last()
            .unwrap()
            .text
            .contains("重新调研方案")
    );

    // 4. Separate single-card dispatches from one 2-card offer: rerouting B drops ONLY B.
    let origin2 = k.core.say(WS, "分别派发两张卡测试", &[]).unwrap();
    let ms2 = settle(&k, settled_reroute.len() + 2).await;
    let offer2_id = ms2.last().unwrap().id.clone();
    let h1 = k
        .core
        .offer_action(
            WS,
            &offer2_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("a".into()),
                overrides: Default::default(),
            },
            None,
        )
        .unwrap();
    let h2 = k
        .core
        .offer_action(
            WS,
            &offer2_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("b".into()),
                overrides: Default::default(),
            },
            None,
        )
        .unwrap();
    let sep_a = h1.item.unwrap().id;
    let sep_b = h2.item.unwrap().id;
    let ann_b_id = h2.message_id;
    k.db()
        .item_patch(
            &sep_a,
            crate::patch![accept_mode: Some("human".to_string())],
        )
        .unwrap();
    let s_sep_a = k.db().sessions_of_item(&sep_a).unwrap().pop().unwrap();
    k.core
        .tool_deliver(&s_sep_a, "单派 A 交付", &[], &[], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &s_sep_a.id, "end_turn", None);
    let before_sep_reroute = k.db().messages(WS).unwrap().len();
    k.core
        .reroute(WS, &ann_b_id, RerouteTo::Inline, None)
        .await
        .unwrap();
    finish_dropped(&k, &sep_b).await;
    assert_eq!(k.item_label(&sep_b), "drop");
    assert_eq!(k.item_label(&sep_a), "wait");
    let _ = settle(&k, before_sep_reroute + 1).await;
    let _ = origin2;

    // 5. Full batch reroute + real re-research + taking new cards creates brand-new items and marks old cards `drop`.
    let before_say3 = k.db().messages(WS).unwrap().len();
    let origin3 = k.core.say(WS, "整批改回并重新派发", &[]).unwrap();
    let ms3 = settle(&k, before_say3 + 2).await;
    let offer3_id = ms3.last().unwrap().id.clone();
    let batch3 = k
        .core
        .offer_action(
            WS,
            &offer3_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "a".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "b".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    let old1 = batch3.items[0].id.clone();
    let old2 = batch3.items[1].id.clone();
    let before_reroute3 = k.db().messages(WS).unwrap().len();
    k.core
        .reroute(WS, &origin3, RerouteTo::Inline, None)
        .await
        .unwrap();
    for id in [&old1, &old2] {
        finish_dropped(&k, id).await;
        assert_eq!(k.item_label(id), "drop");
        assert!(
            k.db()
                .store()
                .read(|r| steve_store::thread::dispatch_by_item(r, id))
                .unwrap()
                .is_some(),
            "dispatch_by_item must stay resolvable for dropped flowback"
        );
    }
    let after_reroute3 = settle(&k, before_reroute3 + 1).await;
    for old_id in [&old1, &old2] {
        let dropped_card = after_reroute3
            .iter()
            .find(|m| {
                m.meta
                    .get("card")
                    .and_then(|c| c.get("item"))
                    .and_then(Value::as_str)
                    == Some(old_id.as_str())
            })
            .expect("old item card");
        assert_eq!(dropped_card.meta["card"]["state"], "drop");
    }
    let reresearch_msg = after_reroute3.last().unwrap();
    let new_offers: Vec<ThreadOffer> =
        serde_json::from_value(reresearch_msg.meta["offers"].clone()).unwrap();
    assert_eq!(new_offers.len(), 2);
    let retaken = k
        .core
        .offer_action(
            WS,
            &reresearch_msg.id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: new_offers[0].id.clone(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: new_offers[1].id.clone(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    assert!(!retaken.already);
    assert_eq!(retaken.items.len(), 2);
    assert_ne!(retaken.items[0].id, old1);
    assert_ne!(retaken.items[0].id, old2);
    assert_ne!(retaken.items[1].id, old1);
    assert_ne!(retaken.items[1].id, old2);
}

#[tokio::test]
async fn batch_offer_edge_cases_truncate_warning_partial_confirm_and_localized_error() {
    use steve_types::{OfferWarning, ThreadOffer};

    // Minor #1: real `split_offers` -> `offers_meta` keeps 12, preserves BeyondCapDep on dep "k13",
    // AND emits `offers_truncated` on the first offer card.
    let k = Kit::new();
    let mut raw_list = Vec::new();
    for i in 1..=14 {
        let mut obj = json!({
            "key": format!("k{i}"),
            "title": format!("步骤 {i}"),
            "goal": format!("目标 {i}"),
        });
        if i == 1 {
            obj["deps"] = json!(["k13"]);
        }
        raw_list.push(obj);
    }
    let (_txt, split) = crate::gateway::split_offers(&format!("OFFER: {}", Value::Array(raw_list)));
    let meta = k.core.offers_meta(WS, &split, None, &[]).unwrap();
    let parsed: Vec<ThreadOffer> = serde_json::from_value(meta).unwrap();
    assert_eq!(parsed.len(), crate::gateway::MAX_OFFERS_PER_REPLY);
    assert!(
        parsed[0]
            .warnings
            .contains(&OfferWarning::BeyondCapDep { dep: "k13".into() }),
        "split_offers -> offers_meta must detect BeyondCapDep: {:?}",
        parsed[0].warnings
    );
    assert!(
        parsed[0].warnings.contains(&OfferWarning::OffersTruncated {
            kept: 12,
            total: 14
        }),
        "expected OffersTruncated warning on first card: {:?}",
        parsed[0].warnings
    );

    // Minor #2: 3-card batch -> take 2 via TakeAll -> `batch_items` summary message exists ->
    // bare "好" must skip the batch_items message and dispatch the 3rd remaining card.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            let m = p
                .lines()
                .rfind(|l| l.starts_with("User message: "))
                .and_then(|l| serde_json::from_str::<String>(&l["User message: ".len()..]).ok())
                .unwrap_or_default();
            assert_ne!(
                m, "好",
                "bare confirmation with 1 remaining open offer must skip batch_items summary and bypass router"
            );
            Ok(r#"{"kind":"answer","confidence":0.95}"#.into())
        } else {
            Ok(json!({
                "thought": "",
                "answer": "三步拆解方案。",
                "offers": [
                    {"key": "o1", "title": "步一", "goal": "G1", "bot": "dev", "project": null},
                    {"key": "o2", "title": "步二", "goal": "G2", "bot": "dev", "project": null},
                    {"key": "o3", "title": "步三", "goal": "G3", "bot": "dev", "project": null}
                ]
            })
            .to_string())
        }
    });
    k.core.say(WS, "拆三步", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let three_offer_msg_id = ms[1].id.clone();
    k.core
        .offer_action(
            WS,
            &three_offer_msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "o1".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "o2".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    assert_eq!(items(&k), 2);
    k.core.say(WS, "好", &[]).unwrap();
    let _ms_after = settle(&k, 7).await;
    assert_eq!(
        items(&k),
        3,
        "bare confirmation after partial batch take must still take the 3rd open offer"
    );

    // Minor #6: bare "好" taking a blocked single offer surfaces localized title + reason instead of raw `project`.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(r#"{"kind":"answer","confidence":0.95}"#.into())
        } else {
            Ok(json!({
                "thought": "",
                "answer": "给你准备了一张需要缺失项目的卡。",
                "offers": [
                    {"key": "bad", "title": "坏项目卡片", "goal": "G", "bot": "dev", "project": "missing-proj"}
                ]
            })
            .to_string())
        }
    });
    k.core.say(WS, "再来一个阻塞的卡片", &[]).unwrap();
    let ms_bad = settle(&k, 9).await;
    let count_before = ms_bad.len();
    k.core.say(WS, "好", &[]).unwrap();
    let ms_err = settle(&k, count_before + 2).await;
    let err_msg = ms_err.last().expect("error reply");
    assert_eq!(err_msg.meta["error"], json!(true), "{err_msg:?}");
    assert!(
        err_msg.text.contains("坏项目卡片") && !err_msg.text.ends_with("：project）"),
        "blocked confirm error must include localized title and reason, got: {}",
        err_msg.text
    );
}

#[tokio::test]
async fn delivery_report_with_exclusive_plans_proposes_once_routes_picks_and_respects_dismiss() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steve_types::{OfferState, ThreadOffer};

    let k = Kit::new();
    k.manual_acceptance();
    let delivery_calls = Arc::new(AtomicUsize::new(0));
    let delivery_calls_cb = delivery_calls.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            let m = p
                .lines()
                .rfind(|l| l.starts_with("User message: "))
                .and_then(|l| serde_json::from_str::<String>(&l["User message: ".len()..]).ok())
                .unwrap_or_default();
            if p.contains("Active open offer card in this conversation") {
                if m == "做 B" {
                    return Ok(json!({
                        "kind": "offer",
                        "confidence": 0.96,
                        "offer_action": {"action": "take", "offer_ids": ["B"]},
                        "reply": "好的，按方案 B 开工。"
                    })
                    .to_string());
                }
                if m == "按推荐来" {
                    return Ok(json!({
                        "kind": "offer",
                        "confidence": 0.96,
                        "offer_action": {"action": "take", "offer_ids": ["A"]},
                        "reply": "好的，按推荐方案 A 开工。"
                    })
                    .to_string());
                }
                if m == "不用" {
                    return Ok(json!({
                        "kind": "offer",
                        "confidence": 0.96,
                        "offer_action": {"action": "dismiss", "offer_ids": []},
                        "reply": "好的，已收起。"
                    })
                    .to_string());
                }
            }
            return Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["explicit", "deliverable"],
                "title": "缓存方案对比调研",
                "goal": "调研两种缓存方案并给出推荐与取舍",
                "project": null
            })
            .to_string());
        }
        if p.contains("follow-up work into \"offers\"") {
            delivery_calls_cb.fetch_add(1, Ordering::SeqCst);
            return Ok(json!({
                "offers": [
                    {
                        "key": "A",
                        "title": "采用方案 A",
                        "goal": "按方案 A 接入本地缓存",
                        "group": "plan",
                        "recommended": true,
                        "rationale": "改动最小、复用现有缓存（推荐）",
                        "bot": "dev",
                        "project": null
                    },
                    {
                        "key": "B",
                        "title": "采用方案 B",
                        "goal": "按方案 B 搭建独立缓存层",
                        "group": "plan",
                        "recommended": false,
                        "rationale": "吞吐上限更高，但引入新运维节点",
                        "bot": "dev",
                        "project": null
                    }
                ]
            })
            .to_string());
        }
        Err(msg("unexpected prompt"))
    });

    // 1. Start report item from conversation and verify Bot prompt includes option trade-off instruction.
    let origin1 = k.core.say(WS, "帮忙对比两种缓存方案", &[]).unwrap();
    let ms1 = settle(&k, 2).await;
    let id1 = ms1[1].item_id.clone().expect("first report item");
    let s1 = k.db().sessions_of_item(&id1).unwrap().pop().unwrap();
    let prompt1 = k.rt.prompts_of(&s1.id)[0].clone();
    assert!(
        prompt1.contains("When presenting multiple plans or options, clearly state each option's trade-offs and your recommended choice."),
        "Bot steve_deliver prompt must remind Bots to explain trade-offs & recommendations"
    );

    k.core
        .tool_deliver(
            &s1,
            "报告对比了方案 A 与方案 B。\n\n方案 A 改动小（推荐），方案 B 长期吞吐高。",
            &[crate::runtime::Output {
                kind: "report".into(),
                title: "缓存对比报告".into(),
                location: Some("outputs/cache-report.md".into()),
                role: None,
            }],
            &[],
            &[],
        )
        .unwrap();
    k.rt.end_turn(&k.core, &s1.id, "end_turn", None);

    // Wait for async "answer -> offer" extraction on flow-back host.
    let expected_key1 = format!("{id1}:1:1");
    steve_runtime::testkit::eventually("delivery offers attach to report flow-back", || async {
        k.db()
            .message(&ms1[1].id)
            .ok()
            .flatten()
            .is_some_and(|m| m.meta["delivery_offer_key"] == json!(expected_key1))
    })
    .await;
    assert_eq!(delivery_calls.load(Ordering::SeqCst), 1);

    let host1 = k.db().message(&ms1[1].id).unwrap().unwrap();
    let offers1: Vec<ThreadOffer> = serde_json::from_value(host1.meta["offers"].clone()).unwrap();
    assert_eq!(offers1.len(), 2);
    assert_eq!(offers1[0].group.as_deref(), Some("plan"));
    assert!(offers1[0].recommended);
    assert_eq!(offers1[1].group.as_deref(), Some("plan"));
    assert!(!offers1[1].recommended);

    // Cannot dispatch both mutually exclusive options in one TakeAll.
    let multi_err = k
        .core
        .offer_action(
            WS,
            &host1.id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "A".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "B".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap_err();
    assert!(
        matches!(multi_err, crate::error::CoreError::Status(400, _)),
        "TakeAll within an exclusive group must return 400, got: {multi_err:?}"
    );

    // 2. Bare "好" when a single exclusive group has multiple open plans asks which plan to implement.
    let before_ask = k.db().messages(WS).unwrap().len();
    k.core.say(WS, "好", &[]).unwrap();
    let after_ask = settle(&k, before_ask + 2).await;
    let ask_msg = after_ask.last().unwrap();
    assert_eq!(ask_msg.meta["offer_ref"], json!(host1.id));
    assert_eq!(
        ask_msg.meta["ask"]["options"],
        json!(["采用方案 A（推荐）", "采用方案 B"])
    );
    assert_eq!(items(&k), 1, "bare confirm must not start either option");

    // 3. Conversational "做 B" routes via kind="offer", starts Plan B, auto-dismisses A, keeps parent card intact.
    let before_b = after_ask.len();
    k.core.say(WS, "做 B", &[]).unwrap();
    let after_b = settle(&k, before_b + 2).await;
    assert_eq!(items(&k), 2);
    let host1_after = k.db().message(&host1.id).unwrap().unwrap();
    let offers1_after: Vec<ThreadOffer> =
        serde_json::from_value(host1_after.meta["offers"].clone()).unwrap();
    let offer_a = offers1_after.iter().find(|o| o.id == "A").unwrap();
    let offer_b = offers1_after.iter().find(|o| o.id == "B").unwrap();
    assert_eq!(offer_a.state, OfferState::Dismissed);
    assert_eq!(offer_b.state, OfferState::Taken);
    let child_b_id = offer_b.item.clone().expect("Plan B item id");
    assert_eq!(host1_after.meta["card"]["item"], json!(id1));
    assert!(
        host1_after.meta.get("promoted").is_none(),
        "flow-back host must stay owned by parent item, never overwritten by promoted child"
    );
    let origin1_receipt = route_log(&k, &origin1);
    assert_eq!(
        origin1_receipt.item_id.as_deref(),
        Some(id1.as_str()),
        "parent item receipt must stay untouched"
    );
    assert_ne!(child_b_id, id1);
    assert!(
        after_b
            .iter()
            .any(|m| m.item_id.as_deref() == Some(child_b_id.as_str()))
    );

    // 4. Conversational "按推荐来" on a second exclusive report picks the recommended option (A) and auto-dismisses B.
    let before_r2 = after_b.len();
    k.core.say(WS, "再对比两个索引方案", &[]).unwrap();
    let ms2 = settle(&k, before_r2 + 2).await;
    let id2 = ms2.last().unwrap().item_id.clone().expect("report 2 item");
    let s2 = k.db().sessions_of_item(&id2).unwrap().pop().unwrap();
    let expected_key2 = format!("{id2}:1:1");
    k.core
        .tool_deliver(&s2, "建议方案 A（推荐）或方案 B。", &[], &[], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &s2.id, "end_turn", None);
    let host2_id = ms2.last().unwrap().id.clone();
    steve_runtime::testkit::eventually("report 2 delivery offers attached", || async {
        k.db()
            .message(&host2_id)
            .ok()
            .flatten()
            .is_some_and(|m| m.meta["delivery_offer_key"] == json!(expected_key2))
    })
    .await;

    let before_rec = k.db().messages(WS).unwrap().len();
    k.core.say(WS, "按推荐来", &[]).unwrap();
    let _after_rec = settle(&k, before_rec + 2).await;
    let host2_after = k.db().message(&host2_id).unwrap().unwrap();
    let offers2_after: Vec<ThreadOffer> =
        serde_json::from_value(host2_after.meta["offers"].clone()).unwrap();
    assert_eq!(
        offers2_after.iter().find(|o| o.id == "A").unwrap().state,
        OfferState::Taken
    );
    assert_eq!(
        offers2_after.iter().find(|o| o.id == "B").unwrap().state,
        OfferState::Dismissed
    );

    // 5. User says "不用" -> dismisses permanently, survives done transition & repeated extraction with 0 extra calls.
    let before_r3 = k.db().messages(WS).unwrap().len();
    k.core.say(WS, "对比第三组设计方案", &[]).unwrap();
    let ms3 = settle(&k, before_r3 + 2).await;
    let id3 = ms3.last().unwrap().item_id.clone().expect("report 3 item");
    let s3 = k.db().sessions_of_item(&id3).unwrap().pop().unwrap();
    let expected_key3 = format!("{id3}:1:1");
    k.core
        .tool_deliver(&s3, "提供方案 A 与方案 B 备选。", &[], &[], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &s3.id, "end_turn", None);
    let host3_id = ms3.last().unwrap().id.clone();
    steve_runtime::testkit::eventually("report 3 delivery offers attached", || async {
        k.db()
            .message(&host3_id)
            .ok()
            .flatten()
            .is_some_and(|m| m.meta["delivery_offer_key"] == json!(expected_key3))
    })
    .await;

    let items_before_dismiss = items(&k);
    let before_no = k.db().messages(WS).unwrap().len();
    let dismiss_origin = k.core.say(WS, "不用", &[]).unwrap();
    let after_no = settle(&k, before_no + 2).await;
    assert_eq!(items(&k), items_before_dismiss);
    assert_eq!(
        route_log(&k, &dismiss_origin).route_outcome.as_deref(),
        Some("offer_dismissed")
    );
    assert!(after_no.last().unwrap().text.contains("收起"));

    // Accept the report delivery (transitions card state -> done) and verify offers stay dismissed.
    let host3_dismissed = k.db().message(&host3_id).unwrap().unwrap();
    let dec3 = host3_dismissed.meta["card"]["decision"]
        .as_str()
        .expect("accept decision")
        .to_string();
    k.core.resolve(&dec3, "pass", "", "me").unwrap();

    let calls_before_recheck = delivery_calls.load(Ordering::SeqCst);
    let item3 = k.db().item(&id3).unwrap().unwrap();
    let repeated = k
        .core
        .evaluate_delivery_offers(crate::thread::flowback::DeliveryOfferJob {
            ws: WS.into(),
            item_id: id3.clone(),
            cycle: item3.cycle,
            delivery_revision: item3.delivery_revision,
            message_id: host3_id.clone(),
            summary: "提供方案 A 与方案 B 备选。".into(),
            outputs: vec![],
            checks: vec![],
        })
        .await
        .unwrap();
    assert!(repeated.is_empty());
    assert_eq!(
        delivery_calls.load(Ordering::SeqCst),
        calls_before_recheck,
        "idempotency guard must skip model calls for already-processed (item, cycle, delivery_revision)"
    );
    let host3_final = k.db().message(&host3_id).unwrap().unwrap();
    assert_eq!(host3_final.meta["card"]["state"], "done");
    let offers3_final: Vec<ThreadOffer> =
        serde_json::from_value(host3_final.meta["offers"].clone()).unwrap();
    assert!(
        offers3_final
            .iter()
            .all(|o| o.state == OfferState::Dismissed)
    );
}

#[tokio::test]
async fn delivery_review_issues_and_merged_pr_and_group_normalization() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steve_types::{OfferState, OfferWarning, ThreadOffer};

    let k = Kit::new();
    let delivery_calls = Arc::new(AtomicUsize::new(0));
    let delivery_calls_cb = delivery_calls.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            let m = p
                .lines()
                .rfind(|l| l.starts_with("User message: "))
                .and_then(|l| serde_json::from_str::<String>(&l["User message: ".len()..]).ok())
                .unwrap_or_default();
            let title = if m.contains("评审") {
                "评审支付模块改动"
            } else {
                "修复登录崩溃并合入"
            };
            return Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["explicit", "deliverable"],
                "title": title,
                "goal": m,
                "project": null
            })
            .to_string());
        }
        if p.contains("follow-up work into \"offers\"") {
            let n = delivery_calls_cb.fetch_add(1, Ordering::SeqCst);
            if p.contains("发现 3 处可修问题") {
                return Ok(json!({
                    "offers": [
                        {"key": "f1", "title": "补全幂等校验", "goal": "给支付接口补全幂等键检查", "bot": "dev", "project": null},
                        {"key": "f2", "title": "超时释放锁", "goal": "异常退出时释放分布式锁", "bot": "dev", "project": null},
                        {"key": "f3", "title": "透传错误码", "goal": "透传网关原始错误码", "bot": "dev", "project": null}
                    ]
                })
                .to_string());
            }
            if n >= 1 && p.contains("PR #401 已合入") {
                return Ok(json!({"offers": []}).to_string());
            }
            return Ok(json!({"offers": []}).to_string());
        }
        Err(msg("unexpected prompt"))
    });

    // 1. Review report with 3 fixable issues -> 3 independent offers (no exclusive group), all takeable via TakeAll.
    k.core.say(WS, "帮我评审支付模块改动", &[]).unwrap();
    let ms1 = settle(&k, 2).await;
    let rev_item = ms1[1].item_id.clone().expect("review item");
    let rev_sess = k.db().sessions_of_item(&rev_item).unwrap().pop().unwrap();
    k.core
        .tool_deliver(
            &rev_sess,
            "评审完成，发现 3 处可修问题：幂等校验缺失、锁超时未释放、错误码吞掉。",
            &[],
            &[],
            &[],
        )
        .unwrap();
    k.rt.end_turn(&k.core, &rev_sess.id, "end_turn", None);
    let rev_key = format!("{rev_item}:1:1");
    steve_runtime::testkit::eventually("3 independent review offers attached", || async {
        k.db()
            .message(&ms1[1].id)
            .ok()
            .flatten()
            .is_some_and(|m| m.meta["delivery_offer_key"] == json!(rev_key))
    })
    .await;
    let rev_host = k.db().message(&ms1[1].id).unwrap().unwrap();
    let rev_offers: Vec<ThreadOffer> =
        serde_json::from_value(rev_host.meta["offers"].clone()).unwrap();
    assert_eq!(rev_offers.len(), 3);
    assert!(
        rev_offers
            .iter()
            .all(|o| o.group.is_none() && !o.recommended)
    );
    let taken_all = k
        .core
        .offer_action(
            WS,
            &rev_host.id,
            crate::thread::OfferAction::TakeAll { items: vec![] },
            None,
        )
        .unwrap();
    assert_eq!(taken_all.items.len(), 3);

    // 2. Merged PR pure code delivery -> no follow-up offers attached.
    let before_code = k.db().messages(WS).unwrap().len();
    k.core.say(WS, "修一下登录崩溃并合入", &[]).unwrap();
    let ms2 = settle(&k, before_code + 2).await;
    let code_host_id = ms2.last().unwrap().id.clone();
    let code_item = ms2.last().unwrap().item_id.clone().expect("code item");
    let code_sess = k.db().sessions_of_item(&code_item).unwrap().pop().unwrap();
    k.core
        .tool_deliver(
            &code_sess,
            "已完成登录空指针修复，PR #401 已合入 main，CI 全绿。",
            &[],
            &[crate::runtime::Check {
                name: "CI gate".into(),
                passed: true,
                operated: false,
                scope: Some("unit".into()),
            }],
            &[],
        )
        .unwrap();
    k.rt.end_turn(&k.core, &code_sess.id, "end_turn", None);
    let code_key = format!("{code_item}:1:1");
    steve_runtime::testkit::eventually(
        "merged PR delivery stamps offer key without offers",
        || async {
            k.db()
                .message(&code_host_id)
                .ok()
                .flatten()
                .is_some_and(|m| m.meta["delivery_offer_key"] == json!(code_key))
        },
    )
    .await;
    let code_host = k.db().message(&code_host_id).unwrap().unwrap();
    assert!(
        code_host.meta.get("offers").is_none(),
        "merged PR pure code delivery must not generate offer cards: {:?}",
        code_host.meta
    );

    // 3. Normalization rules: singleton group cleared, duplicate recommended keeps first,
    // intra-group deps stripped with warning, and mixed group + independent item executes cleanly.
    let raw = vec![
        crate::gateway::Offer {
            key: Some("A".into()),
            title: "互斥 A".into(),
            goal: "做 A".into(),
            bot: Some("dev".into()),
            project: Some(None),
            group: Some("g1".into()),
            recommended: true,
            ..Default::default()
        },
        crate::gateway::Offer {
            key: Some("B".into()),
            title: "互斥 B".into(),
            goal: "做 B".into(),
            bot: Some("dev".into()),
            project: Some(None),
            group: Some("g1".into()),
            recommended: true,
            deps: vec!["A".into()],
            ..Default::default()
        },
        crate::gateway::Offer {
            key: Some("C".into()),
            title: "单成员分组清空".into(),
            goal: "做 C".into(),
            bot: Some("dev".into()),
            project: Some(None),
            group: Some("solo".into()),
            recommended: true,
            ..Default::default()
        },
    ];
    let normalized_val = k.core.offers_meta(WS, &raw, None, &[]).unwrap();
    let norm: Vec<ThreadOffer> = serde_json::from_value(normalized_val).unwrap();
    assert_eq!(norm[0].group.as_deref(), Some("g1"));
    assert!(norm[0].recommended);
    assert_eq!(norm[1].group.as_deref(), Some("g1"));
    assert!(
        !norm[1].recommended,
        "only the first recommended option in an exclusive group stays recommended"
    );
    assert!(norm[1].deps.is_empty());
    assert!(
        norm[1]
            .warnings
            .contains(&OfferWarning::ExclusiveGroupDep { dep: "A".into() })
    );
    assert!(
        norm[2].group.is_none() && !norm[2].recommended,
        "singleton group (<2 offers) must normalize back to independent offer"
    );

    let msg_id = k
        .db()
        .message_add_in(
            WS,
            "steve",
            "steve",
            "混合方案测试",
            None,
            &json!({"offers": serde_json::to_value(&norm).unwrap()}),
        )
        .unwrap();
    let mixed_take = k
        .core
        .offer_action(
            WS,
            &msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "B".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "C".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    assert_eq!(mixed_take.items.len(), 2);
    let after_mixed: Vec<ThreadOffer> =
        serde_json::from_value(k.db().message(&msg_id).unwrap().unwrap().meta["offers"].clone())
            .unwrap();
    assert_eq!(
        after_mixed.iter().find(|o| o.id == "A").unwrap().state,
        OfferState::Dismissed
    );
    assert_eq!(
        after_mixed.iter().find(|o| o.id == "B").unwrap().state,
        OfferState::Taken
    );
    assert_eq!(
        after_mixed.iter().find(|o| o.id == "C").unwrap().state,
        OfferState::Taken
    );
}

#[tokio::test]
async fn delivery_rework_isolates_same_group_offers_and_rewrites_colliding_dep_ids() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steve_types::{OfferState, ThreadOffer};

    let k = Kit::new();
    k.manual_acceptance();
    let round_counter = Arc::new(AtomicUsize::new(0));
    let round_counter_cb = round_counter.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            return Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["explicit", "deliverable"],
                "title": "设计接入方案",
                "goal": "调研并给出可切换的接入方案",
                "project": null
            })
            .to_string());
        }
        if p.contains("follow-up work into \"offers\"") {
            let n = round_counter_cb.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Ok(json!({
                    "offers": [
                        {
                            "key": "A",
                            "title": "方案 A",
                            "goal": "第一轮方案 A",
                            "group": "plan",
                            "recommended": true,
                            "rationale": "第一轮推荐",
                            "bot": "dev",
                            "project": null
                        },
                        {
                            "key": "B",
                            "title": "方案 B",
                            "goal": "第一轮方案 B",
                            "group": "plan",
                            "recommended": false,
                            "rationale": "第一轮备选",
                            "bot": "dev",
                            "project": null
                        }
                    ]
                })
                .to_string());
            }
            return Ok(json!({
                "offers": [
                    {
                        "key": "X",
                        "title": "方案 X",
                        "goal": "第二轮方案 X",
                        "group": "plan",
                        "recommended": true,
                        "rationale": "第二轮推荐",
                        "bot": "dev",
                        "project": null
                    },
                    {
                        "key": "Y",
                        "title": "方案 Y",
                        "goal": "第二轮方案 Y",
                        "group": "plan",
                        "recommended": false,
                        "rationale": "第二轮备选",
                        "bot": "dev",
                        "project": null
                    },
                    {
                        "key": "A",
                        "title": "第二轮前置任务",
                        "goal": "实现第二轮前置任务",
                        "bot": "dev",
                        "project": null
                    },
                    {
                        "key": "C",
                        "title": "第二轮后续任务",
                        "goal": "依赖第二轮前置任务",
                        "deps": ["A"],
                        "bot": "dev",
                        "project": null
                    }
                ]
            })
            .to_string());
        }
        Err(msg("unexpected prompt"))
    });

    // 1. Deliver rev-1 with exclusive group "plan" (A, B) and take A -> item_r1.
    k.core.say(WS, "帮忙调研接入方案", &[]).unwrap();
    let ms1 = settle(&k, 2).await;
    let host_id = ms1[1].id.clone();
    let item_id = ms1[1].item_id.clone().expect("parent item");
    let s1 = k.db().sessions_of_item(&item_id).unwrap().pop().unwrap();
    k.core
        .tool_deliver(&s1, "第一轮对比方案 A 与方案 B。", &[], &[], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &s1.id, "end_turn", None);

    let key1 = format!("{item_id}:1:1");
    steve_runtime::testkit::eventually("rev-1 delivery offers attached", || async {
        k.db()
            .message(&host_id)
            .ok()
            .flatten()
            .is_some_and(|m| m.meta["delivery_offer_key"] == json!(key1))
    })
    .await;

    let taken_a = k
        .core
        .offer_action(
            WS,
            &host_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("A".into()),
                overrides: Default::default(),
            },
            None,
        )
        .unwrap();
    assert!(!taken_a.already);
    let item_r1 = taken_a.item.expect("rev-1 item A").id;

    // 2. Request rework on the parent item and deliver rev-2 reusing the same host message.
    let host_r1 = k.db().message(&host_id).unwrap().unwrap();
    let dec1 = host_r1.meta["card"]["decision"]
        .as_str()
        .expect("rev-1 accept decision")
        .to_string();
    k.core
        .resolve(&dec1, "rework", "补充方案 X/Y", "me")
        .unwrap();

    steve_runtime::testkit::eventually("rework starts second session or resumes", || async {
        k.db()
            .sessions_of_item(&item_id)
            .unwrap_or_default()
            .into_iter()
            .any(|s| s.status != "ended")
    })
    .await;
    let s2 = k
        .db()
        .sessions_of_item(&item_id)
        .unwrap()
        .into_iter()
        .rfind(|s| s.status != "ended")
        .expect("active rework session");
    k.core
        .tool_deliver(
            &s2,
            "第二轮补充方案 X 与方案 Y，并新增前置/后续任务。",
            &[],
            &[],
            &[],
        )
        .unwrap();
    k.rt.end_turn(&k.core, &s2.id, "end_turn", None);

    let key2 = format!("{item_id}:1:2");
    steve_runtime::testkit::eventually("rev-2 delivery offers attached to same host", || async {
        k.db()
            .message(&host_id)
            .ok()
            .flatten()
            .is_some_and(|m| m.meta["delivery_offer_key"] == json!(key2))
    })
    .await;

    let host_r2 = k.db().message(&host_id).unwrap().unwrap();
    let offers_r2: Vec<ThreadOffer> =
        serde_json::from_value(host_r2.meta["offers"].clone()).unwrap();
    let offer_a_r1 = offers_r2
        .iter()
        .find(|o| o.id == "A")
        .expect("rev-1 offer A");
    assert_eq!(offer_a_r1.round.as_deref(), Some(key1.as_str()));
    assert_eq!(
        offers_r2
            .iter()
            .find(|o| o.id == "X")
            .and_then(|o| o.round.as_deref()),
        Some(key2.as_str())
    );
    assert_eq!(
        offers_r2
            .iter()
            .find(|o| o.id == "Y")
            .and_then(|o| o.round.as_deref()),
        Some(key2.as_str())
    );
    let offer_a_r2 = offers_r2
        .iter()
        .find(|o| o.id == "A-r2-1")
        .expect("colliding rev-2 offer A must be renamed to A-r2-1");
    assert_eq!(offer_a_r2.state, OfferState::Open);
    assert_eq!(offer_a_r2.round.as_deref(), Some(key2.as_str()));
    let offer_c_r2 = offers_r2
        .iter()
        .find(|o| o.id == "C")
        .expect("rev-2 offer C");
    assert_eq!(offer_c_r2.round.as_deref(), Some(key2.as_str()));
    assert_eq!(
        offer_c_r2.deps,
        vec!["A-r2-1".to_string()],
        "colliding offer rename must rewrite sibling deps in the same batch: {offers_r2:?}"
    );

    // 3. Picking rev-2 exclusive plan X (same group: "plan" as rev-1 A) must create a brand-new item!
    let taken_x = k
        .core
        .offer_action(
            WS,
            &host_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("X".into()),
                overrides: Default::default(),
            },
            None,
        )
        .unwrap();
    assert!(
        !taken_x.already,
        "rev-2 exclusive group `plan` must not be locked out by rev-1 taken `plan`: {taken_x:?}"
    );
    let item_r2 = taken_x.item.expect("rev-2 item X").id;
    assert_ne!(item_r2, item_r1);

    let after_x: Vec<ThreadOffer> =
        serde_json::from_value(k.db().message(&host_id).unwrap().unwrap().meta["offers"].clone())
            .unwrap();
    assert_eq!(
        after_x.iter().find(|o| o.id == "A").unwrap().state,
        OfferState::Taken
    );
    assert_eq!(
        after_x
            .iter()
            .find(|o| o.id == "A")
            .unwrap()
            .item
            .as_deref(),
        Some(item_r1.as_str())
    );
    assert_eq!(
        after_x.iter().find(|o| o.id == "X").unwrap().state,
        OfferState::Taken
    );
    assert_eq!(
        after_x
            .iter()
            .find(|o| o.id == "X")
            .unwrap()
            .item
            .as_deref(),
        Some(item_r2.as_str())
    );
    assert_eq!(
        after_x.iter().find(|o| o.id == "Y").unwrap().state,
        OfferState::Dismissed
    );

    // Retrying dismissed rev-2 sibling Y points to item_r2 (not rev-1 item_r1).
    let retry_y = k
        .core
        .offer_action(
            WS,
            &host_id,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("Y".into()),
                overrides: Default::default(),
            },
            None,
        )
        .unwrap();
    assert!(retry_y.already);
    assert_eq!(
        retry_y.item.as_ref().map(|i| i.id.as_str()),
        Some(item_r2.as_str())
    );

    // 4. Taking A-r2-1 + C creates two new items where C depends on A-r2-1's new item (not item_r1).
    let taken_ac = k
        .core
        .offer_action(
            WS,
            &host_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "A-r2-1".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "C".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    assert!(!taken_ac.already);
    assert_eq!(taken_ac.items.len(), 2);
    let item_a_r2 = &taken_ac.items[0].id;
    let item_c_r2 = &taken_ac.items[1].id;
    assert_ne!(item_a_r2, &item_r1);
    let c_deps = k.db().store().deps().of(item_c_r2).unwrap();
    assert_eq!(c_deps, vec![item_a_r2.clone()]);

    // 5. Direct evaluate_delivery_offers call returns renamed IDs and rewritten deps when colliding.
    let standalone_id = k.item("active", "", None);
    let direct_msg = k
        .db()
        .message_add_in(
            WS,
            "steve",
            "steve",
            "直接返回值检查",
            Some(&standalone_id),
            &json!({
                "card": {"item": standalone_id, "state": "deliver"},
                "offers": [
                    {
                        "id": "A",
                        "title": "旧前置",
                        "goal": "旧",
                        "project": null,
                        "tags": [],
                        "deps": [],
                        "state": "taken",
                        "item": item_r1,
                        "round": format!("{standalone_id}:1:0")
                    }
                ]
            }),
        )
        .unwrap();
    let standalone = k.db().item(&standalone_id).unwrap().unwrap();
    let returned = k
        .core
        .evaluate_delivery_offers(crate::thread::flowback::DeliveryOfferJob {
            ws: WS.into(),
            item_id: standalone_id.clone(),
            cycle: standalone.cycle,
            delivery_revision: standalone.delivery_revision,
            message_id: direct_msg,
            summary: "独立交付返回值检查。".into(),
            outputs: vec![],
            checks: vec![],
        })
        .await
        .unwrap();
    let expected_direct_round = format!(
        "{standalone_id}:{}:{}",
        standalone.cycle, standalone.delivery_revision
    );
    let ret_a = returned
        .iter()
        .find(|o| o.title == "第二轮前置任务")
        .unwrap();
    assert_eq!(ret_a.id, format!("A-r{}-1", standalone.delivery_revision));
    assert_eq!(ret_a.round.as_deref(), Some(expected_direct_round.as_str()));
    let ret_c = returned.iter().find(|o| o.id == "C").unwrap();
    assert_eq!(ret_c.deps, vec![ret_a.id.clone()]);
}

#[tokio::test]
async fn chat_offer_take_after_concurrent_ui_dismiss_does_not_record_offer_taken() {
    let k = Kit::new();
    let offer_msg_id = k
        .db()
        .message_add_in(
            WS,
            "steve",
            "steve",
            "请选择后续方案",
            None,
            &json!({
                "offers": [
                    {
                        "id": "A",
                        "title": "方案 A",
                        "goal": "做 A",
                        "project": null,
                        "tags": [],
                        "bot": "dev",
                        "deps": [],
                        "group": "plan",
                        "recommended": true,
                        "state": "open"
                    },
                    {
                        "id": "B",
                        "title": "方案 B",
                        "goal": "做 B",
                        "project": null,
                        "tags": [],
                        "bot": "dev",
                        "deps": [],
                        "group": "plan",
                        "recommended": false,
                        "state": "open"
                    }
                ]
            }),
        )
        .unwrap();
    let core_cb = k.core.clone();
    let msg_cb = offer_msg_id.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            core_cb
                .offer_action(
                    WS,
                    &msg_cb,
                    crate::thread::OfferAction::Dismiss { offer_ids: vec![] },
                    Some("me"),
                )
                .unwrap();
            return Ok(json!({
                "kind": "offer",
                "confidence": 0.96,
                "offer_action": {"action": "take", "offer_ids": ["B"]},
                "reply": "好的，做 B。"
            })
            .to_string());
        }
        Err(msg("unexpected prompt"))
    });

    let before_items = items(&k);
    let before_msgs = k.db().messages(WS).unwrap().len();
    let origin = k.core.say(WS, "做 B", &[]).unwrap();
    let ms = settle(&k, before_msgs + 2).await;
    assert_eq!(items(&k), before_items);
    let log = route_log(&k, &origin);
    assert_eq!(log.route_outcome, None);
    let reply = ms.last().unwrap();
    assert_ne!(reply.id, offer_msg_id);
    assert_eq!(reply.meta["reply_to"], json!(offer_msg_id));
    assert_eq!(
        reply.text,
        steve_i18n::t!("core.thread.offer_already_closed")
    );
}

fn seed_github_repo(k: &Kit, repo_id: &str, full_name: &str, project_id: &str) {
    let (owner, name) = full_name.split_once('/').unwrap();
    k.db()
        .store()
        .write(|w| {
            if steve_store::Connections(w).get("conn_gh_test")?.is_none() {
                let party = steve_store::Contacts::new(w)
                    .insert(WS, &steve_store::NewParty::new("contact", "Owner", "owner"))?;
                let acc = steve_store::Accounts(w).insert(
                    WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: "github".into(),
                        family: "code".into(),
                        party_id: party.id,
                        kind: "user".into(),
                        handle: "owner".into(),
                        handle_display: "owner".into(),
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "manual".into(),
                        source_label: "test".into(),
                    },
                )?;
                steve_store::Connections(w).insert(&steve_store::ConnRow {
                    id: "conn_gh_test".into(),
                    workspace_id: WS.into(),
                    account_id: acc.id,
                    adapter: "github".into(),
                    auth: "oauth".into(),
                    granted_scopes: vec![],
                    caps: vec!["repo.read".into()],
                    disabled_caps: vec![],
                    credential_item: None,
                    status: "ok".into(),
                    health: steve_store::HealthState::default(),
                    config: json!({}),
                    last_sync: None,
                    created_by: "owner".into(),
                    revision: 1,
                    created: 1,
                    updated: 1,
                })?;
            }
            steve_store::github::insert_repo(
                w,
                &steve_store::github::RepoRow {
                    id: repo_id.into(),
                    workspace_id: WS.into(),
                    connection_id: "conn_gh_test".into(),
                    gh_id: 700_000 + i64::from(repo_id.bytes().map(u32::from).sum::<u32>()),
                    owner: owner.into(),
                    name: name.into(),
                    full_name: full_name.into(),
                    default_branch: "main".into(),
                    private: false,
                    project_id: Some(project_id.into()),
                    ingest: "poll".into(),
                    hook_id: None,
                    last_delivery: None,
                    poll_state: json!({}),
                    settings: json!({}),
                    enabled: true,
                    revision: 1,
                    created: 1,
                    updated: 1,
                },
            )?;
            Ok::<_, crate::CoreError>(())
        })
        .unwrap();
}

#[tokio::test]
async fn direct_item_st_254_st_255_st_263_generated_and_fallback_paths() {
    let cases = [
        (
            "ST-254",
            "请为 steve 项目建一个事项接手 GitHub #706（对话页：平台标签、IM 式会话页），在已推送的分支 design/im-chat 上继续做，开一个 PR（Closes #706）。\n\n背景：\n在 #706 里把平台标签、IM 式会话页做好。",
            "请为 steve 项目建一个事项接手 GitHub #706",
            "接手 #706 完成平台标签与 IM 式会话页",
            "feat",
        ),
        (
            "ST-255",
            "请为 steve 项目建一个事项、一个 PR：Web 主色从蓝改成墨黑（主人 11-30 拍板）。\n背景：主色方案确认。",
            "Web 主色从蓝改成墨黑（主人 11-30 拍板）",
            "将 Web 主色调整为墨黑",
            "feat",
        ),
        (
            "ST-263",
            "请为 steve 项目建一个事项、一个 PR（主人 11-30 早上的反馈）：0.18 的事项页和会话页降噪以后虽然简洁了，但有两个问题——1）列表行缺少关键信息；2）会话页底部间距不对。",
            "0.18 的事项页和会话页降噪以后虽然简洁了，但有两个问题",
            "优化 0.18 事项页列表信息与会话页间距",
            "feat",
        ),
    ];

    for use_fallback in [false, true] {
        let k = Kit::new();
        let steve_dir = tempfile::tempdir().unwrap();
        let design_dir = tempfile::tempdir().unwrap();
        let steve_proj = k
            .db()
            .project_create(
                WS,
                "steve",
                "Steve repo",
                &steve_dir.path().to_string_lossy(),
                "git",
                false,
                None,
                None,
            )
            .unwrap();
        let _design_proj = k
            .db()
            .project_create(
                WS,
                "design",
                "Design notes",
                &design_dir.path().to_string_lossy(),
                "dir",
                false,
                None,
                None,
            )
            .unwrap();
        seed_github_repo(&k, "ghr_steve", "Infranite/steve", &steve_proj.id);

        let bug_id = super::flows::kind_id(&k, "bug");
        let feat_id = super::flows::kind_id(&k, "feat");
        let expected_start = k.db().messages(WS).unwrap().len();

        for (idx, (label, prompt, expected_fb, generated_title, _kind)) in cases.iter().enumerate()
        {
            let gen_title = generated_title.to_string();
            let feat_clone = feat_id.clone();
            let bug_clone = bug_id.clone();
            k.gw.set(move |p, _| {
                if use_fallback {
                    return Err(crate::error::msg("fast model unavailable"));
                }
                if p.starts_with("You name a single work item") {
                    // Intentionally test tag guard: even if model tried `bug` with `is_defect_fix: false`,
                    // `parse_named_item` strips `bug`; for `feat`, keeps it at >= 0.8 confidence.
                    Ok(json!({
                        "title": gen_title,
                        "tag": if gen_title.contains("Web") { bug_clone.clone() } else { feat_clone.clone() },
                        "tag_confidence": 0.9,
                        "is_defect_fix": false,
                        "project": null,
                        "project_needed": false
                    })
                    .to_string())
                } else {
                    Err(crate::error::msg("unexpected prompt"))
                }
            });

            k.core
                .say(WS, &format!("@Steve开发 {prompt}"), &[])
                .unwrap();
            let ms = settle(&k, expected_start + (idx + 1) * 2).await;
            let reply = ms.last().unwrap();
            let iid = reply
                .item_id
                .as_deref()
                .unwrap_or_else(|| panic!("{label} should create item directly, got: {reply:?}"));
            let item = k.db().item(iid).unwrap().unwrap();
            assert_eq!(
                item.project_id.as_deref(),
                Some(steve_proj.id.as_str()),
                "{label} (fallback={use_fallback}) must attach to steve project"
            );
            assert!(
                crate::thread::title::has_balanced_brackets(&item.title),
                "{label} title unbalanced: {}",
                item.title
            );
            assert!(!item.title.ends_with('但'), "{label}: {}", item.title);
            assert!(!item.title.contains("分支 de"), "{label}: {}", item.title);

            if use_fallback {
                assert_eq!(item.title, *expected_fb, "{label} fallback mismatch");
                assert!(item.title_fallback, "{label} must mark title_fallback=true");
                assert!(
                    k.db().tags_of_item(&item.id).unwrap().is_empty(),
                    "{label} fallback must not guess tags"
                );
            } else {
                assert_eq!(
                    item.title, *generated_title,
                    "{label} generated title mismatch"
                );
                assert!(
                    !item.title_fallback,
                    "{label} must mark title_fallback=false"
                );
                let tags = k.db().tags_of_item(&item.id).unwrap();
                assert!(
                    !tags.contains(&bug_id),
                    "{label} UI/design/feature work must NEVER be tagged bug: {tags:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn github_issue_or_sole_repo_attaches_project_deterministically() {
    let k = Kit::new();
    let steve_dir = tempfile::tempdir().unwrap();
    let notes_dir = tempfile::tempdir().unwrap();
    let steve_proj = k
        .db()
        .project_create(
            WS,
            "steve",
            "Steve repo",
            &steve_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    let _notes_proj = k
        .db()
        .project_create(
            WS,
            "notes",
            "Personal notes",
            &notes_dir.path().to_string_lossy(),
            "dir",
            false,
            None,
            None,
        )
        .unwrap();
    seed_github_repo(&k, "ghr_steve", "Infranite/steve", &steve_proj.id);

    // Register #651 in gh_issues (leaving #665 absent to also exercise sole enabled repo).
    k.db()
        .store()
        .write(|w| {
            steve_store::github::upsert_issue(
                w,
                &steve_store::github::IssueRow {
                    id: "ghi_651".into(),
                    workspace_id: WS.into(),
                    repo_id: "ghr_steve".into(),
                    number: 651,
                    title: "Chat layout fix".into(),
                    url: "https://github.com/Infranite/steve/issues/651".into(),
                    state: "open".into(),
                    labels: vec![],
                    author_login: "owner".into(),
                    author_account_id: None,
                    item_id: None,
                    created: 1,
                    updated: 1,
                },
            )?;
            Ok::<_, crate::CoreError>(())
        })
        .unwrap();

    k.gw.set(|_, _| Err(crate::error::msg("fast title off")));
    k.core
        .say(
            WS,
            "@Steve开发 建个事项：跟进 GitHub #651 的详情卡渲染",
            &[],
        )
        .unwrap();
    let ms1 = settle(&k, 2).await;
    let item1 = k
        .db()
        .item(ms1[1].item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item1.project_id.as_deref(), Some(steve_proj.id.as_str()));

    k.core
        .say(
            WS,
            "@Steve开发 建个事项：修复 GitHub #665 提到的同步异常",
            &[],
        )
        .unwrap();
    let ms2 = settle(&k, 4).await;
    let item2 = k
        .db()
        .item(ms2[3].item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item2.project_id.as_deref(), Some(steve_proj.id.as_str()));
}

#[tokio::test]
async fn ambiguous_multi_project_work_offers_before_creating_and_accepts_selection() {
    let k = Kit::new();
    let alpha_dir = tempfile::tempdir().unwrap();
    let beta_dir = tempfile::tempdir().unwrap();
    let alpha = k
        .db()
        .project_create(
            WS,
            "alpha",
            "Alpha service",
            &alpha_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    let beta = k
        .db()
        .project_create(
            WS,
            "beta",
            "Beta web",
            &beta_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    seed_github_repo(&k, "ghr_alpha", "org/alpha", &alpha.id);
    seed_github_repo(&k, "ghr_beta", "org/beta", &beta.id);

    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["explicit", "change"],
                "title": "修复 GitHub #999 的 PR 冲突",
                "goal": "修复 GitHub #999 的 PR 冲突",
                "project": null,
                "project_needed": true
            })
            .to_string())
        } else {
            Err(crate::error::msg("unexpected"))
        }
    });

    // 1. Ambiguous project work opens a pre-creation OFFER card; NO item is created yet.
    k.core
        .say(WS, "建一个事项：修复 GitHub #999 的 PR 冲突", &[])
        .unwrap();
    let ms = settle(&k, 2).await;
    assert_eq!(items(&k), 0, "must not create unplaced item before asking");
    let card1 = &ms[1];
    assert!(card1.item_id.is_none());
    assert_eq!(card1.meta["offers"][0]["state"], "open");
    assert_eq!(card1.meta["offers"][0]["project_needed"], true);

    // Accepting without picking a project is refused cleanly (400).
    let missing_err = k.core.offer(WS, &card1.id, true, None, None).unwrap_err();
    assert!(matches!(missing_err, crate::CoreError::Status(400, _)));

    // Accepting via OfferOverride attaches directly to alpha.
    let taken = k
        .core
        .offer_action(
            WS,
            &card1.id,
            crate::thread::OfferAction::TakeOne {
                offer_id: None,
                overrides: crate::thread::OfferOverride {
                    project: Some(Some(alpha.id.clone())),
                    ..Default::default()
                },
            },
            None,
        )
        .unwrap();
    let made1 = taken.item.unwrap();
    assert_eq!(made1.project_id.as_deref(), Some(alpha.id.as_str()));
    assert_eq!(made1.title, "修复 GitHub #999 的 PR 冲突");

    // 2. Ambiguous work can also be resolved by replying with the project name in chat.
    let before2 = k.db().messages(WS).unwrap().len();
    k.core
        .say(WS, "建一个事项：检查 PR 构建失败原因", &[])
        .unwrap();
    let ms2 = settle(&k, before2 + 2).await;
    assert_eq!(items(&k), 1);
    let card2 = ms2.last().unwrap();
    assert_eq!(card2.meta["offers"][0]["project_needed"], true, "{card2:?}");

    let before3 = ms2.len();
    k.core.say(WS, "beta", &[]).unwrap();
    let ms3 = settle(&k, before3 + 2).await;
    assert_eq!(items(&k), 2);
    let reply_id = ms3.last().unwrap().id.clone();
    let made2 = k
        .db()
        .items(WS)
        .unwrap()
        .into_iter()
        .find(|i| i.id != made1.id)
        .unwrap();
    assert_eq!(made2.project_id.as_deref(), Some(beta.id.as_str()));
    assert!(!reply_id.is_empty());
}

#[tokio::test]
async fn chat_item_without_project_inherits_bot_default_project_unless_explicitly_none() {
    let k = Kit::new();
    let proj_dir = tempfile::tempdir().unwrap();
    let prj = k
        .db()
        .project_create(
            WS,
            "steve",
            "Steve repo",
            &proj_dir.path().to_string_lossy(),
            "dir",
            false,
            None,
            None,
        )
        .unwrap();
    k.db()
        .store()
        .bots()
        .patch_in(
            WS,
            "dev",
            &steve_store::BotPatch {
                default_project: Some(Some(prj.id.clone())),
                ..Default::default()
            },
            "me",
        )
        .unwrap();

    // 1. Direct @dev mention without mentioning a project must inherit `dev`'s `default_project`.
    k.gw.set(|p, _| {
        if p.starts_with("You name a single work item") {
            Ok(json!({
                "title": "梳理列表排序逻辑",
                "tag": null,
                "tag_confidence": 0.5,
                "is_defect_fix": false,
                "project": null,
                "project_needed": false,
                "explicit_no_project": false
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core
        .say(WS, "@Steve开发 整理一下列表排序逻辑", &[])
        .unwrap();
    let ms1 = settle(&k, 2).await;
    let item1 = k
        .db()
        .item(ms1.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item1.bot_id.as_deref(), Some("dev"));
    assert_eq!(
        item1.project_id.as_deref(),
        Some(prj.id.as_str()),
        "@dev without explicit project must inherit dev's default_project"
    );

    // 2. Router `kind = "item"` with `"explicit"` signal and no project inherits sole candidate Bot's `default_project`.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["explicit"],
                "title": "重构配置保存校验",
                "goal": "重构配置保存校验",
                "project": null,
                "explicit_no_project": false,
                "tags": []
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core
        .say(WS, "帮我建个事项：重构配置保存校验", &[])
        .unwrap();
    let ms2 = settle(&k, 4).await;
    let item2 = k
        .db()
        .item(ms2.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item2.project_id.as_deref(), Some(prj.id.as_str()));

    // 3. Router `kind = "item"` without project inherits `dev`'s `default_project`.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.92,
                "signals": ["change"],
                "title": "调整状态角标颜色",
                "goal": "调整状态角标颜色",
                "project": null,
                "explicit_no_project": false,
                "tags": []
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core.say(WS, "把状态角标颜色调成中性灰", &[]).unwrap();
    let ms3 = settle(&k, 6).await;
    let item3 = k
        .db()
        .item(ms3.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item3.project_id.as_deref(), Some(prj.id.as_str()));

    // 4. Offer without project inherits `dev`'s `default_project` when taken with default override.
    let offer_msg_id = k
        .db()
        .message_add_in(
            WS,
            "steve",
            "steve",
            "需要做个小优化吗？",
            None,
            &json!({
                "origin": ms3[0].id,
                "offers": [{
                    "id": "1",
                    "title": "补充单元测试覆盖",
                    "goal": "补充单元测试覆盖",
                    "project": null,
                    "tags": [],
                    "state": "open"
                }]
            }),
        )
        .unwrap();
    let taken_default = k.core.offer(WS, &offer_msg_id, true, None, None).unwrap();
    let item4 = taken_default.item.unwrap();
    assert_eq!(item4.project_id.as_deref(), Some(prj.id.as_str()));

    // 5. Explicit `explicit_no_project: true` from model MUST override `default_project` to `None`.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.92,
                "signals": ["change"],
                "title": "记一条暂存备忘",
                "goal": "记一条暂存备忘",
                "project": null,
                "explicit_no_project": true,
                "tags": []
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    let before5 = k.db().messages(WS).unwrap().len();
    k.core
        .say(WS, "建一个暂存任务，不关联任何项目", &[])
        .unwrap();
    let ms5 = settle(&k, before5 + 2).await;
    let item5 = k
        .db()
        .item(ms5.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        item5.project_id, None,
        "explicit_no_project=true must override bot_default_project to None"
    );

    // 6. Explicit OfferOverride { project: Some(None) } MUST override `default_project` to `None`.
    let offer_msg_2 = k
        .db()
        .message_add_in(
            WS,
            "steve",
            "steve",
            "建在暂存吗？",
            None,
            &json!({
                "offers": [{
                    "id": "1",
                    "title": "独立文档草稿",
                    "goal": "独立文档草稿",
                    "project": null,
                    "tags": [],
                    "state": "open"
                }]
            }),
        )
        .unwrap();
    let taken_none = k
        .core
        .offer_action(
            WS,
            &offer_msg_2,
            crate::thread::OfferAction::TakeOne {
                offer_id: Some("1".into()),
                overrides: crate::thread::OfferOverride {
                    project: Some(None),
                    ..Default::default()
                },
            },
            None,
        )
        .unwrap();
    assert_eq!(taken_none.item.unwrap().project_id, None);
}

#[tokio::test]
async fn project_needed_offer_reminder_preserves_offer_ref_for_followup_reply() {
    let k = Kit::new();
    let alpha_dir = tempfile::tempdir().unwrap();
    let beta_dir = tempfile::tempdir().unwrap();
    let _alpha = k
        .db()
        .project_create(
            WS,
            "alpha",
            "Alpha",
            &alpha_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    let beta = k
        .db()
        .project_create(
            WS,
            "beta",
            "Beta",
            &beta_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();

    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["explicit"],
                "title": "检查多项目配置",
                "goal": "检查多项目配置",
                "project": null,
                "project_needed": true
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });

    k.core.say(WS, "建一个事项：检查多项目配置", &[]).unwrap();
    let ms1 = settle(&k, 2).await;
    let card_id = ms1[1].id.clone();

    // User replies "好" without picking a project -> gets reminder carrying offer_ref.
    k.core.say(WS, "好", &[]).unwrap();
    let ms2 = settle(&k, 4).await;
    let reminder = ms2.last().unwrap();
    assert_eq!(reminder.meta["offer_ref"], json!(card_id));
    assert_eq!(items(&k), 0);

    // User then replies "beta" -> resolves via reminder's offer_ref and creates item on beta.
    k.core.say(WS, "beta", &[]).unwrap();
    let ms3 = settle(&k, 6).await;
    let reply = ms3.last().unwrap();
    let item = k
        .db()
        .item(reply.item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item.project_id.as_deref(), Some(beta.id.as_str()));
}

#[tokio::test]
async fn step4_project_needed_rejects_natural_language_hijack_and_preserves_offer_ref_on_placement_err()
 {
    let k = Kit::new();
    let alpha_dir = tempfile::tempdir().unwrap();
    let beta_dir = tempfile::tempdir().unwrap();
    let alpha = k
        .db()
        .project_create(
            WS,
            "alpha",
            "Alpha",
            &alpha_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    let beta = k
        .db()
        .project_create(
            WS,
            "beta",
            "Beta",
            &beta_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();

    // 1. Open a project_needed card with [alpha, beta].
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["explicit"],
                "title": "检查多项目构建",
                "goal": "检查多项目构建",
                "project": null,
                "project_needed": true
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core.say(WS, "建一个事项：检查多项目构建", &[]).unwrap();
    let ms1 = settle(&k, 2).await;
    let card_id = ms1[1].id.clone();

    // 2. Negations, unrelated commands, and questions mentioning `alpha` MUST reach the router and create 0 items.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            if p.contains("不要建在 alpha，算了") {
                Ok(json!({
                    "kind": "offer",
                    "confidence": 0.95,
                    "offer_action": {"action": "dismiss", "offer_ids": []},
                    "reply": "好的，先不建这个事项。"
                })
                .to_string())
            } else {
                Ok(json!({"kind": "research", "confidence": 0.9}).to_string())
            }
        } else {
            Ok(json!({"thought": "", "answer": "已经帮你查完 alpha 状态。"}).to_string())
        }
    });

    for (expected_len, msg_text) in [
        (4, "先不建了，帮我查一下 alpha 最近的日志"),
        (6, "alpha 的 CI 怎么挂了？"),
        (8, "不要建在 alpha，算了"),
    ] {
        k.core.say(WS, msg_text, &[]).unwrap();
        let ms = settle(&k, expected_len).await;
        assert_eq!(items(&k), 0, "must not hijack: {msg_text}");
        assert!(ms.last().unwrap().item_id.is_none());
    }

    // 3. Re-open a project_needed card, archive alpha so Step 4 placement fails -> must reply cleanly with offer_ref.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["explicit"],
                "title": "恢复项目选择链路",
                "goal": "恢复项目选择链路",
                "project": null,
                "project_needed": true
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core.say(WS, "建一个事项：恢复项目选择链路", &[]).unwrap();
    let ms_card2 = settle(&k, 10).await;
    let card2_id = ms_card2.last().unwrap().id.clone();
    assert_ne!(card2_id, card_id);

    k.db()
        .project_patch(
            &alpha.id,
            json!({"archived": true}).as_object().unwrap(),
            "me",
        )
        .unwrap();

    k.core.say(WS, "alpha", &[]).unwrap();
    let ms_err = settle(&k, 12).await;
    let err_reply = ms_err.last().unwrap();
    assert_eq!(items(&k), 0);
    assert!(
        err_reply.meta.get("error").is_none(),
        "placement failure must not emit meta.error: {err_reply:?}"
    );
    assert_eq!(err_reply.meta["offer_ref"], json!(card2_id));

    // Following up with "beta" resolves via preserved offer_ref and creates the item on beta.
    k.core.say(WS, "beta", &[]).unwrap();
    let ms_ok = settle(&k, 14).await;
    let ok_reply = ms_ok.last().unwrap();
    let made = k
        .db()
        .item(ok_reply.item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(made.project_id.as_deref(), Some(beta.id.as_str()));
}

#[tokio::test]
async fn step8_execute_offer_reply_passes_project_overrides_and_preserves_offer_ref_on_error() {
    let k = Kit::new();
    let alpha_dir = tempfile::tempdir().unwrap();
    let beta_dir = tempfile::tempdir().unwrap();
    let alpha = k
        .db()
        .project_create(
            WS,
            "alpha",
            "Alpha",
            &alpha_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    let beta = k
        .db()
        .project_create(
            WS,
            "beta",
            "Beta",
            &beta_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    k.db()
        .store()
        .bots()
        .patch_in(
            WS,
            "dev",
            &steve_store::BotPatch {
                default_project: Some(Some(beta.id.clone())),
                ..Default::default()
            },
            "me",
        )
        .unwrap();

    // 1. Open first project_needed card.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            let m = p
                .lines()
                .rfind(|l| l.starts_with("User message: "))
                .and_then(|l| serde_json::from_str::<String>(&l["User message: ".len()..]).ok())
                .unwrap_or_default();
            if m == "建一个事项：梳理暂存提议" {
                Ok(json!({
                    "kind": "item",
                    "confidence": 0.95,
                    "signals": ["explicit"],
                    "title": "梳理暂存提议",
                    "goal": "梳理暂存提议",
                    "project": null,
                    "project_needed": true
                })
                .to_string())
            } else if m == "先做吧" {
                Ok(json!({
                    "kind": "offer",
                    "confidence": 0.95,
                    "offer_action": {"action": "take", "offer_ids": []},
                    "project": null,
                    "explicit_no_project": false
                })
                .to_string())
            } else if m == "放暂存吧" {
                Ok(json!({
                    "kind": "offer",
                    "confidence": 0.95,
                    "offer_action": {"action": "take", "offer_ids": []},
                    "project": null,
                    "explicit_no_project": true
                })
                .to_string())
            } else {
                Err(msg("unexpected router message"))
            }
        } else {
            Err(msg("unexpected prompt"))
        }
    });

    k.core.say(WS, "建一个事项：梳理暂存提议", &[]).unwrap();
    let ms1 = settle(&k, 2).await;
    let card1_id = ms1.last().unwrap().id.clone();

    // Router takes offer without specifying project -> 400 error reply preserves `offer_ref`.
    k.core.say(WS, "先做吧", &[]).unwrap();
    let ms2 = settle(&k, 4).await;
    let err_reply = ms2.last().unwrap();
    assert_eq!(items(&k), 0);
    assert!(err_reply.meta.get("error").is_none(), "{err_reply:?}");
    assert_eq!(err_reply.meta["offer_ref"], json!(card1_id));

    // User then says "放暂存吧" -> Step 8 passes `explicit_no_project: true` -> overrides `dev.default_project` to None.
    k.core.say(WS, "放暂存吧", &[]).unwrap();
    let ms3 = settle(&k, 6).await;
    let item1 = k
        .db()
        .item(ms3.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item1.project_id, None);

    // 2. Open second project_needed card and complete via natural-language project selection in Step 8.
    let alpha_id = alpha.id.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            let m = p
                .lines()
                .rfind(|l| l.starts_with("User message: "))
                .and_then(|l| serde_json::from_str::<String>(&l["User message: ".len()..]).ok())
                .unwrap_or_default();
            if m == "建一个事项：梳理待定提议" {
                Ok(json!({
                    "kind": "item",
                    "confidence": 0.95,
                    "signals": ["explicit"],
                    "title": "梳理 alpha 提议",
                    "goal": "梳理 alpha 提议",
                    "project": null,
                    "project_needed": true
                })
                .to_string())
            } else if m == "放到 alpha 那边" {
                Ok(json!({
                    "kind": "offer",
                    "confidence": 0.95,
                    "offer_action": {"action": "take", "offer_ids": []},
                    "project": alpha_id.clone(),
                    "explicit_no_project": false
                })
                .to_string())
            } else {
                Err(msg("unexpected prompt"))
            }
        } else {
            Err(msg("unexpected prompt"))
        }
    });

    k.core.say(WS, "建一个事项：梳理待定提议", &[]).unwrap();
    let ms4 = settle(&k, 8).await;
    assert!(ms4.last().unwrap().item_id.is_none(), "{ms4:?}");
    k.core.say(WS, "放到 alpha 那边", &[]).unwrap();
    let ms5 = settle(&k, 10).await;
    let item2 = k
        .db()
        .item(ms5.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item2.project_id.as_deref(), Some(alpha.id.as_str()));
}

#[tokio::test]
async fn reroute_promote_direct_ambiguous_and_bot_project_needed_card_consistency() {
    let k = Kit::new();
    let alpha_dir = tempfile::tempdir().unwrap();
    let beta_dir = tempfile::tempdir().unwrap();
    let alpha = k
        .db()
        .project_create(
            WS,
            "alpha",
            "Alpha",
            &alpha_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    let beta = k
        .db()
        .project_create(
            WS,
            "beta",
            "Beta",
            &beta_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    k.db()
        .store()
        .bots()
        .patch_in(
            WS,
            "dev",
            &steve_store::BotPatch {
                default_project: Some(Some(alpha.id.clone())),
                ..Default::default()
            },
            "me",
        )
        .unwrap();

    // 1. reroute(RerouteTo::Item) and promote() honor `explicit_no_project: true` over bot.default_project.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({"kind": "answer", "confidence": 0.9}).to_string())
        } else {
            Ok(json!({"thought": "", "answer": "先聊一下方案。"}).to_string())
        }
    });
    let origin1 = k.core.say(WS, "先聊聊临时梳理，不用挂项目", &[]).unwrap();
    let ms1 = settle(&k, 2).await;

    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["change"],
                "title": "临时梳理记录",
                "goal": "临时梳理记录",
                "project": null,
                "explicit_no_project": true
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    let rerouted = k
        .core
        .reroute(WS, &origin1, RerouteTo::Item, None)
        .await
        .unwrap();
    assert_eq!(rerouted.item.unwrap().project_id, None);

    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({"kind": "answer", "confidence": 0.9}).to_string())
        } else {
            Ok(json!({"thought": "", "answer": "这是一条聊天草稿。"}).to_string())
        }
    });
    k.core.say(WS, "再聊一条不用挂项目的草稿", &[]).unwrap();
    let ms2 = settle(&k, ms1.len() + 3).await;
    let chat_reply_id = ms2.last().unwrap().id.clone();

    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.95,
                "signals": ["change"],
                "title": "聊天草稿转事项",
                "goal": "聊天草稿转事项",
                "project": null,
                "explicit_no_project": true
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    let promoted = k.core.promote(WS, &chat_reply_id, None).await.unwrap();
    assert_eq!(promoted.project_id, None);

    // 2. Direct create with deterministic Ambiguous (`GitHub #999`) respects model's project & explicit_no_project.
    let beta_id = beta.id.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You name a single work item") {
            Ok(json!({
                "title": "直建指定项目 beta",
                "tag": null,
                "tag_confidence": 0.4,
                "is_defect_fix": false,
                "project": beta_id.clone(),
                "project_needed": false,
                "explicit_no_project": false
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    let before3 = k.db().messages(WS).unwrap().len();
    k.core
        .say(WS, "@Steve开发 修复 GitHub #999 的冲突", &[])
        .unwrap();
    let ms3 = settle(&k, before3 + 2).await;
    let item_beta = k
        .db()
        .item(ms3.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item_beta.project_id.as_deref(), Some(beta.id.as_str()));

    k.gw.set(|p, _| {
        if p.starts_with("You name a single work item") {
            Ok(json!({
                "title": "直建显式暂存",
                "tag": null,
                "tag_confidence": 0.4,
                "is_defect_fix": false,
                "project": null,
                "project_needed": false,
                "explicit_no_project": true
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core
        .say(WS, "@Steve开发 清理 GitHub #998 暂存事项", &[])
        .unwrap();
    let ms4 = settle(&k, ms3.len() + 2).await;
    let item_scratch = k
        .db()
        .item(ms4.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item_scratch.project_id, None);

    // 3. Direct `@Bot` + `project_needed: true` must open an offer card WITHOUT falsely setting `rejected`.
    k.gw.set(|p, _| {
        if p.starts_with("You name a single work item") {
            Ok(json!({
                "title": "带 Bot 待定项目提议",
                "tag": null,
                "tag_confidence": 0.4,
                "is_defect_fix": false,
                "project": null,
                "project_needed": true,
                "explicit_no_project": false
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core
        .say(WS, "@Steve开发 修复 GitHub #997 的 PR 冲突", &[])
        .unwrap();
    let ms5 = settle(&k, ms4.len() + 2).await;
    let card = ms5.last().unwrap();
    assert!(card.item_id.is_none());
    assert_eq!(card.meta["offers"][0]["project_needed"], json!(true));
    assert_eq!(card.meta["offers"][0]["bot"], json!("dev"));
    assert!(
        card.meta["offers"][0].get("rejected").is_none()
            || card.meta["offers"][0]["rejected"].is_null(),
        "project_needed card with explicit @Bot must not pre-reject placement: {card:?}"
    );
}

#[tokio::test]
async fn at_bot_prefix_does_not_leak_into_project_inference_with_steve_and_acme_projects() {
    let k = Kit::new();
    let steve_dir = tempfile::tempdir().unwrap();
    let acme_dir = tempfile::tempdir().unwrap();
    let _steve = k
        .db()
        .project_create(
            WS,
            "steve",
            "Steve repo",
            &steve_dir.path().to_string_lossy(),
            "dir",
            false,
            None,
            None,
        )
        .unwrap();
    let acme = k
        .db()
        .project_create(
            WS,
            "acme",
            "Acme app",
            &acme_dir.path().to_string_lossy(),
            "dir",
            false,
            None,
            None,
        )
        .unwrap();
    k.db()
        .store()
        .bots()
        .patch_in(
            WS,
            "dev",
            &steve_store::BotPatch {
                default_project: Some(Some(acme.id.clone())),
                ..Default::default()
            },
            "me",
        )
        .unwrap();

    k.gw.set(|p, _| {
        if p.starts_with("You name a single work item") {
            Ok(json!({
                "title": "给 acme 加登录页",
                "tag": null,
                "tag_confidence": 0.4,
                "is_defect_fix": false,
                "project": null,
                "project_needed": false,
                "explicit_no_project": false
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core.say(WS, "@Steve开发 给 acme 加登录页", &[]).unwrap();
    let ms1 = settle(&k, 2).await;
    let item1 = k
        .db()
        .item(ms1.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item1.bot_id.as_deref(), Some("dev"));
    assert_eq!(
        item1.project_id.as_deref(),
        Some(acme.id.as_str()),
        "@Steve开发 + acme must match acme instead of Ambiguous(steve, acme)"
    );

    k.core
        .say(WS, "@Steve开发 整理一下列表排序逻辑", &[])
        .unwrap();
    let ms2 = settle(&k, 4).await;
    let item2 = k
        .db()
        .item(ms2.last().unwrap().item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item2.bot_id.as_deref(), Some("dev"));
    assert_eq!(
        item2.project_id.as_deref(),
        Some(acme.id.as_str()),
        "@Steve开发 without project must inherit dev.default_project (acme), not hijack to steve"
    );

    let name_prompts: Vec<String> =
        k.gw.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.starts_with("You name a single work item"))
            .cloned()
            .collect();
    assert_eq!(name_prompts.len(), 2);
    for p in &name_prompts {
        assert!(
            !p.contains("@Steve开发"),
            "name_item prompt must not contain @Bot prefix: {p}"
        );
    }
    assert!(
        name_prompts[0].contains("User message: \"给 acme 加登录页\""),
        "{}",
        name_prompts[0]
    );
    assert!(
        name_prompts[1].contains("User message: \"整理一下列表排序逻辑\""),
        "{}",
        name_prompts[1]
    );
}

#[tokio::test]
async fn explicit_no_project_overrides_matched_project_in_direct_and_step8_routes() {
    let k = Kit::new();
    let alpha_dir = tempfile::tempdir().unwrap();
    let alpha = k
        .db()
        .project_create(
            WS,
            "alpha",
            "Alpha",
            &alpha_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    k.db()
        .store()
        .bots()
        .patch_in(
            WS,
            "dev",
            &steve_store::BotPatch {
                default_project: Some(Some(alpha.id.clone())),
                ..Default::default()
            },
            "me",
        )
        .unwrap();

    // 1. Direct item path (`prepare_and_execute_direct_item`) with text mentioning `alpha`.
    k.gw.set(|p, _| {
        if p.starts_with("You name a single work item") {
            Ok(json!({
                "title": "记录 alpha 调研",
                "tag": null,
                "tag_confidence": 0.4,
                "is_defect_fix": false,
                "project": null,
                "project_needed": false,
                "explicit_no_project": true
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core
        .say(WS, "@Steve开发 记录 alpha 调研，不要关联任何项目", &[])
        .unwrap();
    let ms1 = settle(&k, 2).await;
    let reply1 = ms1.last().unwrap();
    let item1 = k
        .db()
        .item(reply1.item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item1.project_id, None);
    assert_eq!(reply1.meta["steps"]["route"]["project"], Value::Null);
    assert_eq!(route_log(&k, &ms1[0].id).project_id, None);

    // 2. Step 8 router path (`resolve_step8_project_or_offer`) with text mentioning `alpha`.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.94,
                "signals": ["change"],
                "title": "记录 alpha 架构演进想法",
                "goal": "记录 alpha 架构演进想法",
                "project": null,
                "explicit_no_project": true,
                "tags": []
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    k.core
        .say(WS, "整理一下 alpha 架构演进想法，暂时不绑项目", &[])
        .unwrap();
    let ms2 = settle(&k, 4).await;
    let reply2 = ms2.last().unwrap();
    let item2 = k
        .db()
        .item(reply2.item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item2.project_id, None);
    assert_eq!(reply2.meta["steps"]["route"]["project"], Value::Null);
    assert_eq!(route_log(&k, &ms2[2].id).project_id, None);
}

#[tokio::test]
async fn thread_offer_preserves_explicit_null_project_across_persistence_and_accept() {
    let k = Kit::new();
    let alpha_dir = tempfile::tempdir().unwrap();
    let alpha = k
        .db()
        .project_create(
            WS,
            "alpha",
            "Alpha",
            &alpha_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    k.db()
        .store()
        .bots()
        .patch_in(
            WS,
            "dev",
            &steve_store::BotPatch {
                default_project: Some(Some(alpha.id.clone())),
                ..Default::default()
            },
            "me",
        )
        .unwrap();

    // Offer explicitly setting `"project": null` must persist `explicit_no_project: true` and stay `None` on accept.
    let (_, split_null) = crate::gateway::split_offers(
        r#"OFFER: {"title":"独立暂存调研","goal":"独立暂存调研","project":null}"#,
    );
    let meta_null = k
        .core
        .offers_meta(WS, &split_null, Some(alpha.id.as_str()), &[])
        .unwrap();
    let parsed_null: Vec<steve_types::ThreadOffer> =
        serde_json::from_value(meta_null.clone()).unwrap();
    assert!(parsed_null[0].explicit_no_project);
    assert_eq!(parsed_null[0].project, None);
    let offer_msg_null = k
        .db()
        .message_add_in(
            WS,
            "steve",
            "steve",
            "按暂存提议？",
            None,
            &json!({ "offers": meta_null }),
        )
        .unwrap();
    let taken_null = k.core.offer(WS, &offer_msg_null, true, None, None).unwrap();
    assert_eq!(taken_null.item.unwrap().project_id, None);

    // Control: omitted `"project"` keeps `explicit_no_project: false` and inherits `default_project`.
    let (_, split_default) =
        crate::gateway::split_offers(r#"OFFER: {"title":"默认项目调研","goal":"默认项目调研"}"#);
    let meta_default = k
        .core
        .offers_meta(WS, &split_default, Some(alpha.id.as_str()), &[])
        .unwrap();
    let parsed_default: Vec<steve_types::ThreadOffer> =
        serde_json::from_value(meta_default.clone()).unwrap();
    assert!(!parsed_default[0].explicit_no_project);
    assert_eq!(
        parsed_default[0].project.as_deref(),
        Some(alpha.id.as_str())
    );
    let offer_msg_default = k
        .db()
        .message_add_in(
            WS,
            "steve",
            "steve",
            "按默认项目提议？",
            None,
            &json!({ "offers": meta_default }),
        )
        .unwrap();
    let taken_default = k
        .core
        .offer(WS, &offer_msg_default, true, None, None)
        .unwrap();
    assert_eq!(
        taken_default.item.unwrap().project_id.as_deref(),
        Some(alpha.id.as_str())
    );
}

#[tokio::test]
async fn step8_project_resolution_syncs_reply_steps_route_meta() {
    let k = Kit::new();
    let alpha_dir = tempfile::tempdir().unwrap();
    let beta_dir = tempfile::tempdir().unwrap();
    let alpha = k
        .db()
        .project_create(
            WS,
            "alpha",
            "Alpha",
            &alpha_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();
    let _beta = k
        .db()
        .project_create(
            WS,
            "beta",
            "Beta",
            &beta_dir.path().to_string_lossy(),
            "git",
            false,
            None,
            None,
        )
        .unwrap();

    // 1. `ProjectMatch::Matched` fills missing `r.project` -> `reply.meta["steps"]["route"]["project"]` must update.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.94,
                "signals": ["change"],
                "title": "整理 alpha 构建缓存清理逻辑",
                "goal": "整理 alpha 构建缓存清理逻辑",
                "project": null,
                "tags": []
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    let origin1 = k
        .core
        .say(WS, "把 alpha 的构建缓存清理逻辑整理一下", &[])
        .unwrap();
    let ms1 = settle(&k, 2).await;
    let reply1 = ms1.last().unwrap();
    let item1 = k
        .db()
        .item(reply1.item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item1.project_id.as_deref(), Some(alpha.id.as_str()));
    assert_eq!(reply1.meta["steps"]["route"]["project"], json!(alpha.id));
    assert_eq!(
        route_log(&k, &origin1).project_id.as_deref(),
        Some(alpha.id.as_str())
    );

    // 2. `explicit_no_project: true` clears a router-supplied `project` -> `reply.meta["steps"]["route"]["project"]` must be null.
    let alpha_id = alpha.id.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.94,
                "signals": ["change"],
                "title": "整理 alpha 复盘笔记",
                "goal": "整理 alpha 复盘笔记",
                "project": alpha_id,
                "explicit_no_project": true,
                "tags": []
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    let origin2 = k
        .core
        .say(WS, "整理一下 alpha 复盘笔记，别绑定项目", &[])
        .unwrap();
    let ms2 = settle(&k, 4).await;
    let reply2 = ms2.last().unwrap();
    let item2 = k
        .db()
        .item(reply2.item_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(item2.project_id, None);
    assert_eq!(reply2.meta["steps"]["route"]["project"], Value::Null);
    assert_eq!(route_log(&k, &origin2).project_id, None);

    // 3. `ProjectMatch::Ambiguous` downgrades to project-selection offer -> `reply.meta["steps"]["route"]` updates kind/guard.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.94,
                "signals": ["change"],
                "title": "同步 alpha 和 beta 构建脚本",
                "goal": "同步 alpha 和 beta 构建脚本",
                "project": null,
                "tags": []
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    let origin3 = k
        .core
        .say(WS, "把 alpha 和 beta 的构建脚本同步一下", &[])
        .unwrap();
    let ms3 = settle(&k, 6).await;
    let reply3 = ms3.last().unwrap();
    assert!(reply3.item_id.is_none());
    assert_eq!(reply3.meta["offers"][0]["project_needed"], true);
    assert_eq!(reply3.meta["steps"]["route"]["kind"], "answer");
    assert_eq!(reply3.meta["steps"]["route"]["guard"], "project");
    assert_eq!(reply3.meta["steps"]["route"]["project"], Value::Null);
    let log3 = route_log(&k, &origin3);
    assert_eq!(log3.route_kind, "answer");
    assert_eq!(log3.route_guard.as_deref(), Some("project"));

    // Close the active offer card before Step 4 so the next message routes through Step 8.
    k.core.offer(WS, &reply3.id, false, None, None).unwrap();

    // 4. `project_needed: true` without deterministic match -> `reply.meta["steps"]["route"]` updates kind/guard.
    k.gw.set(|p, _| {
        if p.starts_with("You are the router") {
            Ok(json!({
                "kind": "item",
                "confidence": 0.94,
                "signals": ["change"],
                "title": "重构接口超时重连逻辑",
                "goal": "重构接口超时重连逻辑",
                "project": null,
                "project_needed": true,
                "tags": []
            })
            .to_string())
        } else {
            Err(msg("unexpected prompt"))
        }
    });
    let origin4 = k.core.say(WS, "把接口超时重连逻辑重构一下", &[]).unwrap();
    let ms4 = settle(&k, 8).await;
    let reply4 = ms4.last().unwrap();
    assert!(reply4.item_id.is_none());
    assert_eq!(reply4.meta["offers"][0]["project_needed"], true);
    assert_eq!(reply4.meta["steps"]["route"]["kind"], "answer");
    assert_eq!(reply4.meta["steps"]["route"]["guard"], "project");
    assert_eq!(reply4.meta["steps"]["route"]["project"], Value::Null);
    let log4 = route_log(&k, &origin4);
    assert_eq!(log4.route_kind, "answer");
    assert_eq!(log4.route_guard.as_deref(), Some("project"));
}

#[tokio::test]
async fn multi_task_offers_preserve_chat_files_and_sibling_relations() {
    use steve_types::{ItemRelationKind, ThreadRef};

    let k = Kit::new();
    let ref_ctx = k.item("run", "背景资料", None);
    router(&k, |_| {
        json!({
            "kind": "item",
            "confidence": 0.96,
            "signals": ["change"],
            "tasks": [
                {"key": "api", "title": "补后端接口", "goal": "新增校验接口", "bot": "dev"},
                {
                    "key": "ui",
                    "title": "补前端提示",
                    "goal": "接入新接口并提示",
                    "bot": "dev",
                    "relations": [{"item": "API", "kind": "blocks", "why": "先后端再前端"}]
                }
            ]
        })
    });

    let file = k.file("spec.md", "text/markdown", b"# Spec\nmust survive confirm");
    k.core
        .say_to(
            WS,
            None,
            "拆两步做：1 补后端接口；2 补前端提示",
            std::slice::from_ref(&file),
            &[],
            crate::thread::SayTo {
                refs: vec![ThreadRef::Item {
                    id: ref_ctx.clone().into(),
                    title: Some("背景资料".into()),
                    relation: Some(ItemRelationKind::Relates),
                    why: Some("需求来源".into()),
                }],
                ..Default::default()
            },
        )
        .unwrap();

    let ms = settle(&k, 2).await;
    let batch_reply = &ms[1];
    assert_eq!(
        batch_reply.meta["chatFiles"],
        json!([file]),
        "Must-Fix #1: multi-task offer reply must retain chatFiles"
    );
    let offers = batch_reply.meta["offers"].as_array().expect("multi offers");
    assert_eq!(offers.len(), 2);
    assert_eq!(offers[1]["deps"], json!(["api"]));
    assert_eq!(offers[1]["relations"][0]["item_id"], json!("api"));
    assert_eq!(offers[1]["relations"][0]["kind"], json!("blocks"));
    assert_eq!(items(&k), 1);

    let took = k
        .core
        .offer_action(
            WS,
            &batch_reply.id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "ui".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "api".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            Some("me"),
        )
        .unwrap();
    assert_eq!(took.items.len(), 2);
    let api_item = &took.items[0].id;
    let ui_item = &took.items[1].id;
    assert_eq!(k.db().deps_of(ui_item).unwrap(), vec![api_item.clone()]);
    assert!(
        k.db().sessions_of_item(ui_item).unwrap().is_empty(),
        "blocked sibling must not launch a session before api finishes"
    );
    let links = k.db().store().links();
    for created_id in [api_item, ui_item] {
        let has_rel = links
            .from(WS, "item", created_id)
            .unwrap()
            .into_iter()
            .chain(links.from(WS, "item", &ref_ctx).unwrap())
            .any(|l| {
                l.predicate == "related"
                    && ((l.subject_id == *created_id && l.object_id == ref_ctx)
                        || (l.subject_id == ref_ctx && l.object_id == *created_id))
            });
        assert!(has_rel, "structured Relates must attach to {created_id}");
    }
    assert!(
        k.rt.st().files.iter().any(|(_, fs)| fs.contains(&file)),
        "chatFiles must be forwarded to the started session of {api_item}"
    );
    let ui_tl = k.db().timeline(ui_item).unwrap();
    assert!(
        ui_tl.iter().any(|e| e.files.contains(&file)),
        "chatFiles must land on blocked sibling {ui_item} timeline: {ui_tl:?}"
    );
}

#[tokio::test]
async fn deliver_item_refs_closing_fail_missing_atomic_and_extra_relations() {
    use steve_types::{ItemRelationKind, ThreadRef};

    // 1. Closing(Fail) produces Ask reply + Ask metric, never SupplementActive or duplicate item.
    {
        let k = Kit::new();
        let closing_id = k.item("run", "收尾中", None);
        let closing_json = serde_json::to_string(&steve_types::CloseRequest {
            kind: steve_types::CloseKind::Fail,
            reason: "boom".into(),
            by: "me".into(),
            at: steve_store::now(),
            frozen_revision: 1,
            scope_revision: 1,
            ..Default::default()
        })
        .unwrap();
        steve_store::core_fixture::item(
            k.db().store(),
            &closing_id,
            steve_store::core_fixture::ItemState::Phase("closing"),
        );
        steve_store::core_fixture::item(
            k.db().store(),
            &closing_id,
            steve_store::core_fixture::ItemState::Closing(&closing_json),
        );
        k.core
            .say_to(
                WS,
                None,
                "补充一条失败前说明",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![ThreadRef::Item {
                        id: closing_id.clone().into(),
                        title: None,
                        relation: None,
                        why: None,
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms = settle(&k, 2).await;
        let reply = &ms[1];
        assert_eq!(reply.item_id, None);
        assert_eq!(
            reply.text,
            steve_i18n::t!("core.thread.item_closing_wait", id = closing_id)
        );
        assert_eq!(
            reply.meta["steps"]["route"]["delivery"],
            json!("ask"),
            "Must-Fix #3: Closing(Fail) must record Ask delivery, not SupplementActive"
        );
        assert_eq!(items(&k), 1);
    }

    // 2. Cancelled & Closed targets preserve typed `extra_relations` on card metadata & DB.
    {
        let k = Kit::new();
        let cancel_id = k.item("drop", "已取消事项", None);
        let closed_id = k.item("done", "已完成事项", None);
        let ctx_id = k.item("run", "上下文事项", None);

        k.core
            .say_to(
                WS,
                None,
                "重启取消项并关联上下文",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: cancel_id.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: ctx_id.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Relates),
                            why: Some("背景来源".into()),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms1 = settle(&k, 2).await;
        let cancel_card = &ms1[1].meta["cancelled_routes"][0];
        assert_eq!(cancel_card["item_id"], json!(cancel_id));
        assert_eq!(
            cancel_card["extra_relations"][0]["item_id"],
            json!(ctx_id),
            "Must-Fix #3: cancelled card must persist extra_relations"
        );
        assert_eq!(cancel_card["extra_relations"][0]["kind"], json!("relates"));

        k.core
            .say_to(
                WS,
                None,
                "补充已完成事项并带上关联",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: closed_id.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: ctx_id.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Relates),
                            why: Some("跨周期关联".into()),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms2 = settle(&k, 4).await;
        let reopen_card = &ms2[3].meta["cycle_reopens"][0];
        assert_eq!(reopen_card["item_id"], json!(closed_id));
        assert_eq!(
            reopen_card["extra_relations"][0]["item_id"],
            json!(ctx_id),
            "Must-Fix #3: cycle_reopen card must persist extra_relations"
        );
        let links = k.db().store().links();
        let has_rel = links
            .from(WS, "item", &closed_id)
            .unwrap()
            .into_iter()
            .chain(links.from(WS, "item", &ctx_id).unwrap())
            .any(|l| {
                l.predicate == "related"
                    && ((l.subject_id == closed_id && l.object_id == ctx_id)
                        || (l.subject_id == ctx_id && l.object_id == closed_id))
            });
        assert!(
            has_rel,
            "extra_relations must be applied onto reopened item"
        );
    }

    // 3. Multi-target deliver_item_refs fails atomically when any target does not exist.
    {
        let k = Kit::new();
        let valid_id = k.item("done", "已完成且不应被误重开", None);
        k.core
            .say_to(
                WS,
                None,
                "不应该部分执行",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: valid_id.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: "ST-9999".into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap_err();
        let valid_item = k.db().item(&valid_id).unwrap().unwrap();
        assert!(valid_item.is_closed());
        assert_eq!(valid_item.cycle, 1);
        assert!(k.db().timeline(&valid_id).unwrap().is_empty());
    }
}

#[tokio::test]
async fn guest_route_ctx_isolates_items_and_rejects_private_relations() {
    let k = Kit::new();
    let private_id = k.item("run", "私有事项禁止群聊关联", None);

    let owner_ctx = k.core.route_ctx_in(WS, false).unwrap();
    assert!(owner_ctx.items.contains(&private_id));

    let guest_ctx = k.core.route_ctx_in(WS, true).unwrap();
    assert!(
        guest_ctx.items.is_empty(),
        "guest route context must expose no workspace item IDs"
    );
    assert!(guest_ctx.recent_items.is_empty());

    let router_json = json!({
        "kind": "item",
        "confidence": 0.95,
        "signals": ["explicit"],
        "title": "群聊合法新事项",
        "goal": "只建群聊新事项",
        "bot": "dev",
        "project": null,
        "relations": [
            {"item": private_id, "kind": "blocks", "why": "越权依赖"}
        ]
    })
    .to_string();

    let parsed = crate::gateway::parse_route(&guest_ctx, "帮群里建一个任务", &router_json, false)
        .expect("guest route result");
    assert!(parsed.relations.is_empty());
    assert_eq!(parsed.relations_rejected, 1);

    let reply_json = router_json.clone();
    k.gw.set(move |prompt, _| {
        if prompt.starts_with("You are the router") {
            Ok(reply_json.clone())
        } else {
            Err(msg("unexpected prompt"))
        }
    });

    const GUEST_SPACE: &str = "chan:guest-group";
    k.core
        .say_in(
            WS,
            crate::thread::Conv {
                owner_only: false,
                space: GUEST_SPACE.into(),
                research: false,
                items: true,
                start: true,
                hands_on: false,
            },
            "帮群里建一个任务",
            &json!({"chan": {"message": "cm_guest_1", "space_name": "测试群", "sender": "访客", "provider": "feishu"}}),
        )
        .unwrap();

    let mut ms = Vec::new();
    eventually_sync(
        steve_runtime::testkit::on_timeout(|| async {
            format!(
                "waited for guest announce: {:#?}",
                k.db().messages_in(WS, GUEST_SPACE, 200).unwrap()
            )
        }),
        || {
            ms = k.db().messages_in(WS, GUEST_SPACE, 200).unwrap();
            ms.len() >= 2
        },
    )
    .await;

    let announce = ms
        .iter()
        .find(|m| m.author == "steve" && m.item_id.is_some())
        .expect("guest-created item announcement");
    let new_item_id = announce.item_id.clone().unwrap();
    assert_ne!(new_item_id, private_id);

    assert_eq!(announce.meta["steps"]["route"]["relations"], json!([]));
    assert!(k.db().deps_of(&new_item_id).unwrap().is_empty());
    let links = k.db().store().links();
    assert!(links.from(WS, "item", &new_item_id).unwrap().is_empty());
    assert!(links.from(WS, "item", &private_id).unwrap().is_empty());
}

#[test]
fn apply_item_relations_relaxes_only_dep_cycle_not_other_errors() {
    use steve_types::ItemRelationKind;

    let k = Kit::new();
    let item_a = k.item("run", "任务 A", None);
    let item_b = k.item("run", "任务 B", None);
    steve_store::core_fixture::workspace(k.db().store(), "ws_other", "工作区二", "OT", 1, 0);
    k.db()
        .store()
        .bots()
        .set_workspaces("steve", &[WS.into(), "ws_other".into()])
        .unwrap();
    let foreign_item = k
        .core
        .create_item(crate::CreateItem {
            ws: "ws_other".into(),
            goal: "g".into(),
            title: "外工作区任务".into(),
            ..crate::CreateItem::test_me("", "", "")
        })
        .unwrap();

    // Establish A blocks B (`item_deps`: item_a -> item_b).
    k.db()
        .dep_add_checked_with_meta(&item_a, &item_b, "前置", "structured")
        .unwrap();

    // Applying B blocks A causes `CoreError::DepCycle`, which relaxes to `Relates`.
    k.core.apply_item_relations(
        WS,
        &item_b,
        &[(
            item_a.clone(),
            ItemRelationKind::Blocks,
            "回边防环".into(),
            "structured".into(),
        )],
        "me",
    );
    let links = k.db().store().links();
    assert!(
        links
            .from(WS, "item", &item_b)
            .unwrap()
            .into_iter()
            .chain(links.from(WS, "item", &item_a).unwrap())
            .any(|l| {
                l.predicate == "related"
                    && ((l.subject_id == item_b && l.object_id == item_a)
                        || (l.subject_id == item_a && l.object_id == item_b))
            }),
        "DepCycle on Blocks must relax to Relates"
    );

    // Non-cycle errors (missing ID or foreign workspace item -> 404) must NOT relax to Relates.
    k.core.apply_item_relations(
        WS,
        &item_a,
        &[
            (
                "ST-99999".into(),
                ItemRelationKind::Blocks,
                "不存在的目标".into(),
                "structured".into(),
            ),
            (
                foreign_item.id.clone(),
                ItemRelationKind::Blocks,
                "跨工作区目标".into(),
                "structured".into(),
            ),
        ],
        "me",
    );
    assert!(
        !links
            .from(WS, "item", &item_a)
            .unwrap()
            .into_iter()
            .any(|l| l.subject_id == "ST-99999"
                || l.object_id == "ST-99999"
                || l.subject_id == foreign_item.id
                || l.object_id == foreign_item.id),
        "non-cycle errors must never downgrade to Relates links"
    );
}

#[tokio::test]
async fn offer_flowback_relocation_preserves_offer_reply_to_for_single_batch_and_direct_items() {
    use crate::thread::flowback::{FAR, Update, adopt, flow};
    use steve_types::ThreadOffer;

    let add_gap = |k: &Kit, prefix: &str| {
        for i in 0..FAR {
            k.db()
                .message_add_in(
                    WS,
                    crate::thread::MAIN,
                    "me",
                    &format!("{prefix}-{i}"),
                    None,
                    &json!({}),
                )
                .unwrap();
        }
    };

    // 1. Single proactive offer attached to Steve's reply to an unrelated greeting ("hi"):
    //    relocating past FAR (twice, and after adopt onto a plain reply without meta.reply_to)
    //    must preserve `offer_msg_id` while keeping `dispatch_by_item.origin_message_id` intact.
    let k = Kit::new();
    let single_reply = json!({
        "thought": "",
        "answer": "你好，有什么可以帮你的？",
        "offers": [
            {"title": "排查线上告警", "goal": "检查告警原因", "bot": "dev", "project": null}
        ]
    })
    .to_string();
    let sr = single_reply.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            Ok(r#"{"kind":"answer","confidence":0.9}"#.into())
        } else {
            Ok(sr.clone())
        }
    });
    let single_origin = k.core.say(WS, "hi", &[]).unwrap();
    let ms = settle(&k, 2).await;
    let single_offer_msg_id = ms[1].id.clone();
    assert_eq!(ms[1].meta["origin"], json!(single_origin));

    let handled = k
        .core
        .offer(WS, &single_offer_msg_id, true, None, None)
        .unwrap();
    let single_item = handled.item.unwrap().id;
    let announce_id = handled.message_id;
    let ti = k
        .db()
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, &single_item))
        .unwrap()
        .unwrap();
    assert_eq!(ti.origin_message_id, single_origin);
    assert_eq!(ti.reply_message_id.as_deref(), Some(announce_id.as_str()));
    assert_eq!(
        k.db().message(&announce_id).unwrap().unwrap().meta["reply_to"],
        json!(single_offer_msg_id)
    );

    add_gap(&k, "single-gap-1");
    let moved1_id = flow(
        k.db(),
        &single_item,
        Update {
            kind: "deliver",
            text: "已定位原因".into(),
            decision: Some("dec_single_1".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .expect("first single-offer relocation");
    let moved1 = k.db().message(&moved1_id).unwrap().unwrap();
    assert_ne!(moved1.id, announce_id);
    assert_eq!(moved1.meta["card_only"], true);
    assert_eq!(moved1.meta["reply_to"], json!(single_offer_msg_id));
    assert_ne!(moved1.meta["reply_to"], json!(single_origin));

    add_gap(&k, "single-gap-2");
    let moved2_id = flow(
        k.db(),
        &single_item,
        Update {
            kind: "fail",
            text: "需要处理".into(),
            decision: Some("dec_single_2".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .expect("second single-offer relocation");
    let moved2 = k.db().message(&moved2_id).unwrap().unwrap();
    assert_eq!(moved2.meta["card_only"], true);
    assert_eq!(moved2.meta["reply_to"], json!(single_offer_msg_id));

    // Priority-2 fallback: if the latest visible host has no `meta.reply_to` (e.g. a later `adopt`),
    // `resolve_reply_to` falls back to `ti.reply_message_id`'s `meta.reply_to` before `origin_message_id`.
    let plain_adopt_id = k
        .db()
        .message_add_in(
            WS,
            crate::thread::MAIN,
            "steve",
            "收到补充信息。",
            Some(&single_item),
            &json!({"origin": "sup_1"}),
        )
        .unwrap();
    adopt(k.db(), &single_item, &plain_adopt_id).unwrap();
    add_gap(&k, "single-gap-3");
    let moved3_id = flow(
        k.db(),
        &single_item,
        Update {
            kind: "ask",
            text: "确认继续吗？".into(),
            decision: Some("dec_single_3".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .expect("priority-2 fallback relocation");
    let moved3 = k.db().message(&moved3_id).unwrap().unwrap();
    assert_eq!(moved3.meta["card_only"], true);
    assert_eq!(moved3.meta["reply_to"], json!(single_offer_msg_id));

    // 2. Batch offer acceptance -> relocate past FAR keeps `batch_offer_msg_id` on every item's card.
    let batch_reply = json!({
        "thought": "",
        "answer": "拆两步来做。",
        "offers": [
            {"key": "a", "title": "步 A", "goal": "执行步 A", "bot": "dev", "project": null},
            {"key": "b", "title": "步 B", "goal": "执行步 B", "bot": "dev", "project": null, "deps": ["a"]}
        ]
    })
    .to_string();
    let br = batch_reply.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            Ok(r#"{"kind":"answer","confidence":0.9}"#.into())
        } else {
            Ok(br.clone())
        }
    });
    let base_count = k.db().messages(WS).unwrap().len();
    let batch_origin = k.core.say(WS, "你好，顺便问一句", &[]).unwrap();
    let ms = settle(&k, base_count + 2).await;
    let batch_offer_msg_id = ms.last().unwrap().id.clone();

    k.core
        .offer_action(
            WS,
            &batch_offer_msg_id,
            crate::thread::OfferAction::TakeAll {
                items: vec![
                    crate::thread::OfferBatchItem {
                        offer_id: "a".into(),
                        overrides: Default::default(),
                    },
                    crate::thread::OfferBatchItem {
                        offer_id: "b".into(),
                        overrides: Default::default(),
                    },
                ],
            },
            None,
        )
        .unwrap();
    let offers_after: Vec<ThreadOffer> = serde_json::from_value(
        k.db().message(&batch_offer_msg_id).unwrap().unwrap().meta["offers"].clone(),
    )
    .unwrap();
    let item_a = offers_after[0].item.clone().unwrap();
    let item_b = offers_after[1].item.clone().unwrap();
    for item_id in [&item_a, &item_b] {
        let bti = k
            .db()
            .store()
            .read(|r| steve_store::thread::dispatch_by_item(r, item_id))
            .unwrap()
            .unwrap();
        assert_eq!(bti.origin_message_id, batch_origin);
        let init_host = k
            .db()
            .message(bti.reply_message_id.as_deref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(init_host.meta["card_only"], true);
        assert_eq!(init_host.meta["reply_to"], json!(batch_offer_msg_id));
    }

    add_gap(&k, "batch-gap");
    let moved_a_id = flow(
        k.db(),
        &item_a,
        Update {
            kind: "deliver",
            text: "A 完成".into(),
            decision: Some("dec_ba".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .expect("batch item A relocation");
    let moved_b_id = flow(
        k.db(),
        &item_b,
        Update {
            kind: "fail",
            text: "B 失败".into(),
            decision: Some("dec_bb".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .expect("batch item B relocation");
    for moved_id in [moved_a_id, moved_b_id] {
        let moved = k.db().message(&moved_id).unwrap().unwrap();
        assert_eq!(moved.meta["card_only"], true);
        assert_eq!(moved.meta["reply_to"], json!(batch_offer_msg_id));
        assert_ne!(moved.meta["reply_to"], json!(batch_origin));
    }

    // 3. Direct user-created item (announcement has no meta.reply_to) still falls back to `ti.origin_message_id`.
    router(&k, |_| {
        json!({
            "kind": "item",
            "confidence": 0.95,
            "signals": ["deliverable"],
            "title": "直接建单",
            "goal": "直接执行",
            "bot": "dev",
            "project": null
        })
    });
    let base_count = k.db().messages(WS).unwrap().len();
    let direct_origin = k.core.say(WS, "直接建个事项修一下登录", &[]).unwrap();
    let ms = settle(&k, base_count + 2).await;
    let direct_announce = ms.last().unwrap();
    let direct_item = direct_announce.item_id.clone().unwrap();
    assert!(direct_announce.meta.get("reply_to").is_none());

    add_gap(&k, "direct-gap");
    let moved_direct_id = flow(
        k.db(),
        &direct_item,
        Update {
            kind: "ask",
            text: "确认直接重命名？".into(),
            decision: Some("dec_direct".into()),
            ..Default::default()
        },
    )
    .unwrap()
    .expect("direct item relocation");
    let moved_direct = k.db().message(&moved_direct_id).unwrap().unwrap();
    assert_eq!(moved_direct.meta["card_only"], true);
    assert_eq!(moved_direct.meta["reply_to"], json!(direct_origin));
}

#[tokio::test]
async fn route_action_undo_progress_guard_cleanup_and_cancelled_actions() {
    use steve_types::{ItemRelationKind, ThreadRef, ThreadRouteAction};

    // 1. UndoReopen cleans up cycle 2 sessions, queued rows, item_dispatch_jobs, open decisions,
    //    self-From link, and extra_relations; and restores closed/archived state.
    {
        let k = Kit::new();
        let closed_id = k.item("done", "已完成且归档", None);
        k.db()
            .item_patch(&closed_id, crate::patch![archived: true])
            .unwrap();
        let ctx_id = k.item("run", "补充关联事项", None);
        let req_text = "补充重新打开并携带额外关系";
        k.core
            .say_to(
                WS,
                None,
                req_text,
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: closed_id.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: ctx_id.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Relates),
                            why: Some("上下文关联".into()),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms = settle(&k, 2).await;
        let reply = &ms[1];
        assert_eq!(reply.meta["cycle_reopens"][0]["new_cycle"], 2);
        let s2 = k
            .core
            .tx()
            .active_session(&closed_id)
            .unwrap()
            .expect("cycle 2 session");
        k.db()
            .queue_add(&s2.id, "待清理排队消息", "me", &[])
            .unwrap();
        k.db()
            .decision_create(steve_store::NewDecision {
                workspace_id: WS.into(),
                item_id: Some(closed_id.clone()),
                session_id: Some(s2.id.clone()),
                kind: "ask".into(),
                question: "测试未决问题".into(),
                ..Default::default()
            })
            .unwrap();

        let undone = k
            .core
            .thread_route_action(
                WS,
                &reply.id,
                &closed_id,
                ThreadRouteAction::UndoReopen,
                Some("me"),
            )
            .unwrap();
        assert_eq!(undone.state, "undone");
        // Double click returns 409 already.
        assert!(matches!(
            k.core.thread_route_action(
                WS,
                &reply.id,
                &closed_id,
                ThreadRouteAction::UndoReopen,
                Some("me"),
            ),
            Err(crate::CoreError::Status(409, _))
        ));
        let restored = k.db().item(&closed_id).unwrap().unwrap();
        assert!(restored.is_closed());
        assert_eq!(restored.cycle, 1);
        assert!(restored.archived);
        assert_eq!(k.db().session(&s2.id).unwrap().unwrap().status, "ended");
        assert!(k.db().queued(&s2.id).unwrap().is_empty());
        assert!(
            k.db()
                .decisions_of_item(&closed_id)
                .unwrap()
                .into_iter()
                .all(|d| d.status != steve_types::DecisionStatus::Open)
        );
        assert!(
            k.db()
                .store()
                .links()
                .from(WS, "item", &closed_id)
                .unwrap()
                .is_empty()
        );
    }

    // 2. UndoReopen refuses when new cycle already has delivery_revision > 0 or wf_runs or closed.
    {
        let k = Kit::new();
        let closed_id = k.item("done", "已交付后不能撤销", None);
        k.core
            .say_to(
                WS,
                None,
                "打开第二轮",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![ThreadRef::Item {
                        id: closed_id.clone().into(),
                        title: None,
                        relation: None,
                        why: None,
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms = settle(&k, 2).await;
        let reply = &ms[1];
        let s2 = k
            .core
            .tx()
            .active_session(&closed_id)
            .unwrap()
            .expect("cycle 2 session");
        k.core
            .tool_deliver(&s2, "第二轮已交付", &[], &[], &[])
            .unwrap();
        assert!(matches!(
            k.core.thread_route_action(
                WS,
                &reply.id,
                &closed_id,
                ThreadRouteAction::UndoReopen,
                Some("me"),
            ),
            Err(crate::CoreError::Status(409, _))
        ));
    }

    // 3. Reopen rejects CLOSING(Cancel); CreateNew drops archived project, merges Blocks before launch, attaches From + extra_relations.
    {
        let k = Kit::new();
        let closing_cancel = k.item("run", "取消收尾中", None);
        let closing_json = serde_json::to_string(&steve_types::CloseRequest {
            kind: steve_types::CloseKind::Cancel,
            reason: "cancel".into(),
            by: "me".into(),
            at: steve_store::now(),
            frozen_revision: 1,
            scope_revision: 1,
            ..Default::default()
        })
        .unwrap();
        steve_store::core_fixture::item(
            k.db().store(),
            &closing_cancel,
            steve_store::core_fixture::ItemState::Phase("closing"),
        );
        steve_store::core_fixture::item(
            k.db().store(),
            &closing_cancel,
            steve_store::core_fixture::ItemState::Closing(&closing_json),
        );
        k.core
            .say_to(
                WS,
                None,
                "取消关闭中点重开应拒绝",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![ThreadRef::Item {
                        id: closing_cancel.clone().into(),
                        title: None,
                        relation: None,
                        why: None,
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms1 = settle(&k, 2).await;
        assert!(matches!(
            k.core.thread_route_action(
                WS,
                &ms1[1].id,
                &closing_cancel,
                ThreadRouteAction::Reopen,
                Some("me"),
            ),
            Err(crate::CoreError::Status(409, _))
        ));

        let proj = k
            .db()
            .store()
            .projects()
            .create(
                WS,
                &steve_store::NewProject {
                    name: "旧项目".into(),
                    description: String::new(),
                    device_id: String::new(),
                    path: "/tmp/old-proj".into(),
                    kind: "git".into(),
                    worktree: true,
                    default_bot: None,
                    release: None,
                    remote_url: None,
                    default_branch: None,
                    review_skill_id: None,
                    pre_merge_checks: Vec::new(),
                    build_artifact_paths: Vec::new(),
                },
            )
            .unwrap();
        k.db()
            .store()
            .projects()
            .patch(
                &proj.id,
                &steve_store::ProjectPatch {
                    archived: Some(true),
                    ..Default::default()
                },
                "me",
            )
            .unwrap();
        let cancelled = k.item("drop", "带归档项目的取消项", None);
        k.db()
            .item_patch(&cancelled, crate::patch![project_id: proj.id.as_str()])
            .unwrap();
        let dep_item = k.item("run", "前置事项", None);
        let rel_item = k.item("run", "关联事项", None);
        k.core
            .say_to(
                WS,
                None,
                "基于已取消事项新建并带上前后置关系",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: cancelled.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: dep_item.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Blocks),
                            why: Some("先完成前置".into()),
                        },
                        ThreadRef::Item {
                            id: rel_item.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Relates),
                            why: Some("背景参考".into()),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms2 = settle(&k, 4).await;
        let res = k
            .core
            .thread_route_action(
                WS,
                &ms2[3].id,
                &cancelled,
                ThreadRouteAction::CreateNew,
                Some("me"),
            )
            .unwrap();
        assert_eq!(res.state, "created_new");
        let created_id = res.result_item_id.as_ref().unwrap().as_str();
        let created_item = k.db().item(created_id).unwrap().unwrap();
        assert_eq!(
            created_item.project_id, None,
            "archived project must not be inherited"
        );
        assert_eq!(k.db().deps_of(created_id).unwrap(), vec![dep_item.clone()]);
        assert!(
            k.db().sessions_of_item(created_id).unwrap().is_empty(),
            "Blocks relation merged pre-creation must prevent session launch"
        );
        let links = k.db().store().links().from(WS, "item", created_id).unwrap();
        assert!(
            links
                .iter()
                .any(|l| l.predicate == "from" && l.object_id == cancelled)
        );
        // Double CreateNew returns localized 409 (never raw "already").
        let dup_err = k
            .core
            .thread_route_action(
                WS,
                &ms2[3].id,
                &cancelled,
                ThreadRouteAction::CreateNew,
                Some("me"),
            )
            .unwrap_err();
        assert!(
            matches!(&dup_err, crate::CoreError::Status(409, msg) if msg != "already" && !msg.is_empty()),
            "expected localized 409, got: {dup_err:?}"
        );
    }
}

#[tokio::test]
async fn route_action_undo_with_open_blocks_preserves_prior_relations_and_retires_session_cycle() {
    use steve_types::{ItemRelationKind, ThreadRef, ThreadRouteAction};

    let has_relates = |k: &Kit, a: &str, b: &str| -> bool {
        let links = k.db().store().links();
        links
            .from(WS, "item", a)
            .unwrap()
            .into_iter()
            .chain(links.from(WS, "item", b).unwrap())
            .any(|l| {
                l.predicate == "related"
                    && ((l.subject_id == a && l.object_id == b)
                        || (l.subject_id == b && l.object_id == a))
            })
    };

    // Part A: UndoReopen with unfinished `Blocks` (passes `item_dependencies_completion_gate`),
    // cleans up waits/forwarded/deferred_supplement/downgraded Relates, rejects extra manual open
    // dep with atomic 409 rollback, and preserves pre-existing cycle-1 deps & links (even when updated).
    {
        let k = Kit::new();
        let prior_dep = k.item("done", "第一轮已完成前置", None);
        let prior_rel = k.item("run", "第一轮既有关联", None);
        let cyclic_rel = k.item("run", "第一轮既有且成环目标", None);
        let cyclic_new = k.item("run", "第二轮新增成环目标", None);
        let open_dep = k.item("run", "第二轮未完成前置", None);
        let manual_dep = k.item("run", "第二轮手动新增前置", None);
        let closed_id = k.item("done", "带既有关系的已完成项", None);

        // Ensure `acceptance IS NOT 'owner'` so `item_dependencies_completion_gate` trigger is active.
        assert_ne!(
            k.db()
                .item(&closed_id)
                .unwrap()
                .unwrap()
                .acceptance
                .as_deref(),
            Some("owner")
        );
        k.db()
            .dep_add_checked_with_meta(&closed_id, &prior_dep, "第一轮前置", "manual")
            .unwrap();
        k.db()
            .item_relations()
            .upsert_link(
                WS,
                &closed_id,
                &prior_rel,
                ItemRelationKind::Relates,
                "第一轮关联",
                "manual",
                None,
            )
            .unwrap();
        k.db()
            .item_relations()
            .upsert_link(
                WS,
                &closed_id,
                &cyclic_rel,
                ItemRelationKind::Relates,
                "第一轮成环关联",
                "manual",
                None,
            )
            .unwrap();
        // Make `cyclic_rel` and `cyclic_new` depend on `closed_id` so `closed_id -> *` cycles.
        k.db()
            .dep_add_checked_with_meta(&cyclic_rel, &closed_id, "反向前置", "manual")
            .unwrap();
        k.db()
            .dep_add_checked_with_meta(&cyclic_new, &closed_id, "反向前置", "manual")
            .unwrap();

        k.core
            .say_to(
                WS,
                None,
                "第二轮补充并附带未完成前置与成环关系",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: closed_id.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: prior_dep.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Blocks),
                            why: Some("更新第一轮前置说明".into()),
                        },
                        ThreadRef::Item {
                            id: prior_rel.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Relates),
                            why: Some("更新第一轮关联说明".into()),
                        },
                        ThreadRef::Item {
                            id: cyclic_rel.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Blocks),
                            why: Some("成环降级但第一轮已有".into()),
                        },
                        ThreadRef::Item {
                            id: cyclic_new.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Blocks),
                            why: Some("成环降级且为新增".into()),
                        },
                        ThreadRef::Item {
                            id: open_dep.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Blocks),
                            why: Some("新未完成前置".into()),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms = settle(&k, 2).await;
        let reply = &ms[1];
        assert_eq!(reply.meta["cycle_reopens"][0]["new_cycle"], 2);
        // Only the two genuinely newly inserted relations (`cyclic_new` as downgraded `relates`,
        // and `open_dep` as `blocks`) should be recorded on the reopen card.
        let persisted = reply.meta["cycle_reopens"][0]["extra_relations"]
            .as_array()
            .expect("extra_relations array");
        assert_eq!(persisted.len(), 2, "got: {persisted:?}");
        assert!(
            persisted
                .iter()
                .any(|r| r["item_id"] == cyclic_new && r["kind"] == "relates")
        );
        assert!(
            persisted
                .iter()
                .any(|r| r["item_id"] == open_dep && r["kind"] == "blocks")
        );
        assert!(
            k.db().sessions_of_item(&closed_id).unwrap().is_empty(),
            "unfinished Blocks dep applied pre-forward must prevent cycle-2 session launch"
        );
        assert!(
            k.db()
                .store()
                .dependency_waits()
                .get(&closed_id)
                .unwrap()
                .is_some_and(|w| w.cycle == 2 && w.state == "waiting")
        );
        assert!(has_relates(&k, &closed_id, &cyclic_new));

        // Unrelated manual open prerequisite added during cycle 2 -> clean 409 with atomic rollback.
        k.db()
            .dep_add_checked_with_meta(&closed_id, &manual_dep, "手动前置", "manual")
            .unwrap();
        let blocked_undo = k.core.thread_route_action(
            WS,
            &reply.id,
            &closed_id,
            ThreadRouteAction::UndoReopen,
            Some("me"),
        );
        assert!(
            matches!(blocked_undo, Err(crate::CoreError::Status(409, _))),
            "expected 409 when extra manual open dep exists, got: {blocked_undo:?}"
        );
        assert!(
            k.db().deps_of(&closed_id).unwrap().contains(&open_dep),
            "rolled-back UndoReopen must not drop open_dep"
        );
        assert!(
            k.db()
                .store()
                .dependency_waits()
                .get(&closed_id)
                .unwrap()
                .is_some(),
            "rolled-back UndoReopen must keep dependency wait"
        );
        k.db().dep_remove(&closed_id, &manual_dep).unwrap();

        // UndoReopen now succeeds without hitting SQLite trigger 500.
        let undone = k
            .core
            .thread_route_action(
                WS,
                &reply.id,
                &closed_id,
                ThreadRouteAction::UndoReopen,
                Some("me"),
            )
            .unwrap();
        assert_eq!(undone.state, "undone");
        let restored = k.db().item(&closed_id).unwrap().unwrap();
        assert!(restored.is_closed());
        assert_eq!(restored.outcome.as_deref(), Some("completed"));
        assert_eq!(restored.cycle, 1);
        assert_eq!(k.db().deps_of(&closed_id).unwrap(), vec![prior_dep.clone()]);
        assert!(has_relates(&k, &closed_id, &prior_rel));
        assert!(has_relates(&k, &closed_id, &cyclic_rel));
        assert!(!has_relates(&k, &closed_id, &cyclic_new));
        assert!(
            k.db()
                .store()
                .write(|w| steve_store::thread::take_forwarded(w, &closed_id))
                .unwrap()
                .is_none(),
            "forwarded entry must be cleared on UndoReopen"
        );
        assert!(
            k.db()
                .timeline(&closed_id)
                .unwrap()
                .into_iter()
                .all(|e| e.kind != "deferred_supplement:2"),
            "deferred_supplement:2 must be cleaned up on UndoReopen"
        );
        // Reopening later to cycle 2 must not encounter a leftover cycle-2 dependency wait.
        let reopened_again = k.core.tx().start_new_cycle(&closed_id, "me", None).unwrap();
        assert_eq!(reopened_again.cycle, 2);
        assert!(
            k.db()
                .store()
                .dependency_waits()
                .get(&closed_id)
                .unwrap()
                .is_none()
        );
    }

    // Part B: Undone cycle-2 session gets `cycle = 0` and cannot be resurrected when item later
    // reopens to cycle 2 with no new session yet; old `forwarded` does not fire on later turn.
    {
        let k = Kit::new();
        let closed_id = k.item("done", "撤销后再重开不复活旧会话", None);
        k.core
            .say_to(
                WS,
                None,
                "误触发的第二轮问题？",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![ThreadRef::Item {
                        id: closed_id.clone().into(),
                        title: None,
                        relation: None,
                        why: None,
                    }],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms = settle(&k, 2).await;
        let reply = &ms[1];
        let s2_undone = k
            .core
            .tx()
            .active_session(&closed_id)
            .unwrap()
            .expect("cycle 2 session");
        let prompts_before_undo = k.rt.prompts_of(&s2_undone.id).len();

        k.core
            .thread_route_action(
                WS,
                &reply.id,
                &closed_id,
                ThreadRouteAction::UndoReopen,
                Some("me"),
            )
            .unwrap();
        let after_undo = k.db().session(&s2_undone.id).unwrap().unwrap();
        assert_eq!(after_undo.status, "ended");
        assert_eq!(after_undo.cycle, steve_store::UNDONE_SESSION_CYCLE);

        // Localized duplicate 409 check across both en and zh-CN.
        for locale in [steve_i18n::EN, steve_i18n::ZH_CN] {
            let err = steve_i18n::with(locale, || {
                k.core
                    .thread_route_action(
                        WS,
                        &reply.id,
                        &closed_id,
                        ThreadRouteAction::UndoReopen,
                        Some("me"),
                    )
                    .unwrap_err()
            });
            assert!(
                matches!(&err, crate::CoreError::Status(409, m) if m != "already" && !m.is_empty()),
                "locale {locale}: expected localized 409, got {err:?}"
            );
        }

        // Legitimately reopen to cycle 2 (no session created yet).
        let reopened = k.core.tx().start_new_cycle(&closed_id, "me", None).unwrap();
        assert_eq!(reopened.cycle, 2);
        assert!(k.core.tx().active_session(&closed_id).unwrap().is_none());

        // queued_send_now targeting the undone session is refused in both idle and ended states.
        k.db()
            .session_patch(&s2_undone.id, crate::patch![status: "idle"])
            .unwrap();
        k.db()
            .queue_add(&s2_undone.id, "残留排队", "me", &[])
            .unwrap();
        let qid = k.db().queued(&s2_undone.id).unwrap().pop().unwrap().id;
        assert!(k.core.queued_send_now(&s2_undone.id, &qid).is_err());
        k.db()
            .session_patch(&s2_undone.id, crate::patch![status: "ended"])
            .unwrap();
        assert!(k.core.queued_send_now(&s2_undone.id, &qid).is_err());

        // session_message targeting the undone session must start a brand-new cycle-2 session,
        // never resurrecting `s2_undone`.
        k.core
            .session_message(&s2_undone.id, "合法第二轮消息", false, &[], "me")
            .unwrap();
        let still_dead = k.db().session(&s2_undone.id).unwrap().unwrap();
        assert_eq!(still_dead.status, "ended");
        assert_eq!(still_dead.cycle, steve_store::UNDONE_SESSION_CYCLE);
        assert_eq!(k.rt.prompts_of(&s2_undone.id).len(), prompts_before_undo);
        let fresh = k
            .core
            .tx()
            .active_session(&closed_id)
            .unwrap()
            .expect("fresh cycle 2 session");
        assert_ne!(fresh.id, s2_undone.id);
        assert_eq!(fresh.cycle, 2);

        // Ending the fresh cycle-2 turn must not flow back the undone origin's forwarded reference.
        assert!(
            k.db()
                .store()
                .write(|w| steve_store::thread::take_forwarded(w, &closed_id))
                .unwrap()
                .is_none()
        );
    }

    // Part C: CancelledRouteCards::Reopen applies `Blocks` BEFORE `forward_slot`, deferring launch
    // until prerequisite completes and delivering the supplement verbatim once unblocked.
    {
        let k = Kit::new();
        let cancelled = k.item("drop", "带前置的取消重开项", None);
        let prereq = k.item("run", "必须先完成的前置", None);
        k.core
            .say_to(
                WS,
                None,
                "等前置完成后重开执行这段完整需求",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: cancelled.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: prereq.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Blocks),
                            why: Some("先完成前置".into()),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms = settle(&k, 2).await;
        let res = k
            .core
            .thread_route_action(
                WS,
                &ms[1].id,
                &cancelled,
                ThreadRouteAction::Reopen,
                Some("me"),
            )
            .unwrap();
        assert_eq!(res.state, "reopened");
        assert_eq!(k.db().deps_of(&cancelled).unwrap(), vec![prereq.clone()]);
        assert!(
            k.db().sessions_of_item(&cancelled).unwrap().is_empty(),
            "Blocks relation must block session launch during CancelledRouteCards::Reopen"
        );
        assert!(
            k.db()
                .store()
                .dependency_waits()
                .get(&cancelled)
                .unwrap()
                .is_some_and(|w| w.cycle == 2 && w.state == "waiting")
        );
        assert!(
            k.db()
                .timeline(&cancelled)
                .unwrap()
                .iter()
                .any(|e| e.kind == "deferred_supplement:2"
                    && e.text == "等前置完成后重开执行这段完整需求")
        );

        // Complete prerequisite -> lifecycle_tick starts cycle-2 session carrying deferred supplement.
        k.finish(&prereq).unwrap();
        k.core.lifecycle_tick().unwrap();
        let s2 = k
            .core
            .tx()
            .active_session(&cancelled)
            .unwrap()
            .expect("session launched after prerequisite finished");
        assert_eq!(s2.cycle, 2);
        let prompts = k.rt.prompts_of(&s2.id).join("\n");
        assert!(
            prompts.contains("等前置完成后重开执行这段完整需求"),
            "expected deferred supplement in opening prompt, got: {prompts}"
        );
        assert!(
            k.db()
                .timeline(&cancelled)
                .unwrap()
                .iter()
                .all(|e| e.kind != "deferred_supplement:2"),
            "deferred_supplement:2 must be consumed once cycle-2 session starts"
        );
    }
}

#[tokio::test]
async fn open_item_with_live_session_defers_blocked_route_supplements_and_consumes_once() {
    use crate::runtime::AgentRuntime;
    use steve_types::{ItemRelationKind, ThreadRef, ThreadRouteAction};

    let file_ids_for = |k: &Kit, sid: &str| -> Vec<String> {
        k.rt.st()
            .files
            .iter()
            .filter(|(s, _)| s == sid)
            .flat_map(|(_, list)| list.iter().map(|f| f.id.clone()))
            .collect()
    };

    // 1. Open item with a live session receives a routed supplement carrying an open `Blocks` dep
    //    via `deliver_item_refs`: must defer cleanly (no DependencyWait 500), deliver once with
    //    attachment on unblock, and never replay on a subsequent dependency wait in the same cycle.
    {
        let k = Kit::new();
        let open = k
            .core
            .create_item(crate::CreateItem {
                ws: WS.into(),
                title: "已有活跃会话的开放事项".into(),
                goal: "验证路由补充附带未完成前置时延后投递".into(),
                ..crate::CreateItem::test_me("", "", "")
            })
            .unwrap();
        let s1 = k
            .core
            .tx()
            .active_session(&open.id)
            .unwrap()
            .expect("live cycle-1 session");
        let prereq1 = k.item("run", "前置一", None);
        let prereq2 = k.item("run", "前置二", None);
        let before_prompts = k.rt.prompts_of(&s1.id).len();
        let f1 = k.file("one.md", "text/markdown", b"one");

        k.core
            .say_to(
                WS,
                None,
                "等前置一完成后继续",
                std::slice::from_ref(&f1),
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: open.id.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: prereq1.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Blocks),
                            why: Some("先完成前置一".into()),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms = settle(&k, 2).await;
        assert!(
            ms[1].meta.get("supplement_summaries").is_some(),
            "expected supplement ack without error, got: {:?}",
            ms[1]
        );
        if k.rt.running(&s1.id).is_some() {
            k.rt.end_turn(&k.core, &s1.id, "cancelled", None);
        }
        assert_eq!(k.db().deps_of(&open.id).unwrap(), vec![prereq1.clone()]);
        assert_eq!(
            k.rt.prompts_of(&s1.id).len(),
            before_prompts,
            "blocked supplement must not prompt live session before prerequisite completes"
        );
        assert!(
            k.db()
                .store()
                .dependency_waits()
                .get(&open.id)
                .unwrap()
                .is_some_and(|w| w.cycle == 1 && w.state == "waiting")
        );
        assert!(
            k.db()
                .timeline(&open.id)
                .unwrap()
                .iter()
                .any(|e| e.kind == "deferred_supplement:1"
                    && e.text == "等前置一完成后继续"
                    && e.files.iter().any(|f| f.id == f1.id))
        );

        k.finish(&prereq1).unwrap();
        k.core.lifecycle_tick().unwrap();
        let prompts_after_1 = k.rt.prompts_of(&s1.id);
        assert_eq!(prompts_after_1.len(), before_prompts + 1);
        let wake_1 = prompts_after_1.last().unwrap();
        assert!(wake_1.contains("补充信息：等前置一完成后继续"), "{wake_1}");
        assert_eq!(
            file_ids_for(&k, &s1.id)
                .iter()
                .filter(|id| id.as_str() == f1.id)
                .count(),
            1
        );
        assert!(
            k.db()
                .timeline(&open.id)
                .unwrap()
                .iter()
                .all(|e| e.kind != "deferred_supplement:1"),
            "deferred_supplement:1 must be deleted after delivery"
        );

        // Second blocked supplement in the same cycle must NOT replay the first supplement/file.
        k.core
            .say_to(
                WS,
                None,
                "等前置二完成后再补",
                &[],
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: open.id.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: prereq2.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Blocks),
                            why: Some("先完成前置二".into()),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        let _ = settle(&k, 4).await;
        if k.rt.running(&s1.id).is_some() {
            k.rt.end_turn(&k.core, &s1.id, "cancelled", None);
        }
        k.finish(&prereq2).unwrap();
        k.core.lifecycle_tick().unwrap();
        let prompts_after_2 = k.rt.prompts_of(&s1.id);
        assert_eq!(prompts_after_2.len(), before_prompts + 2);
        let wake_2 = prompts_after_2.last().unwrap();
        assert!(wake_2.contains("补充信息：等前置二完成后再补"), "{wake_2}");
        assert!(
            !wake_2.contains("等前置一完成后继续"),
            "consumed supplement must not replay: {wake_2}"
        );
        assert_eq!(
            file_ids_for(&k, &s1.id)
                .iter()
                .filter(|id| id.as_str() == f1.id)
                .count(),
            1,
            "consumed attachment must not replay"
        );
        assert!(
            k.db()
                .timeline(&open.id)
                .unwrap()
                .iter()
                .all(|e| e.kind != "deferred_supplement:1")
        );
    }

    // 2. `CancelledRouteCards::Reopen` when target was already manually reopened with a live
    //    session (`s.is_some()`), plus session-bound `wait_for_dependencies(automatic)` resume.
    {
        let k = Kit::new();
        let cancelled = k.item("drop", "已手动重开的取消事项", None);
        let prereq3 = k.item("run", "前置三", None);
        let prereq4 = k.item("run", "前置四", None);
        let f2 = k.file("two.md", "text/markdown", b"two");
        let f3 = k.file("three.md", "text/markdown", b"three");

        k.core
            .say_to(
                WS,
                None,
                "已手动重开后再点卡片重开",
                std::slice::from_ref(&f2),
                &[],
                crate::thread::SayTo {
                    refs: vec![
                        ThreadRef::Item {
                            id: cancelled.clone().into(),
                            title: None,
                            relation: None,
                            why: None,
                        },
                        ThreadRef::Item {
                            id: prereq3.clone().into(),
                            title: None,
                            relation: Some(ItemRelationKind::Blocks),
                            why: Some("先完成前置三".into()),
                        },
                    ],
                    ..Default::default()
                },
            )
            .unwrap();
        let ms = settle(&k, 2).await;

        // Owner manually reopens and starts a live cycle-2 session before clicking card Reopen.
        let reopened = k.core.tx().start_new_cycle(&cancelled, "me", None).unwrap();
        assert_eq!(reopened.cycle, 2);
        k.core
            .supplement(
                &cancelled,
                "先手动开工",
                crate::SupplementMode::Auto,
                &[],
                "me",
            )
            .unwrap();
        let s2 = k
            .core
            .tx()
            .active_session(&cancelled)
            .unwrap()
            .expect("live cycle-2 session");
        assert_eq!(s2.cycle, 2);
        if k.rt.running(&s2.id).is_some() {
            k.rt.end_turn(&k.core, &s2.id, "cancelled", None);
        }
        let prompts_before = k.rt.prompts_of(&s2.id).len();

        let res = k
            .core
            .thread_route_action(
                WS,
                &ms[1].id,
                &cancelled,
                ThreadRouteAction::Reopen,
                Some("me"),
            )
            .unwrap();
        assert_eq!(res.state, "reopened");
        assert_eq!(k.db().deps_of(&cancelled).unwrap(), vec![prereq3.clone()]);
        assert_eq!(k.rt.prompts_of(&s2.id).len(), prompts_before);
        assert!(
            k.db()
                .store()
                .dependency_waits()
                .get(&cancelled)
                .unwrap()
                .is_some_and(|w| w.cycle == 2 && w.state == "waiting")
        );

        k.finish(&prereq3).unwrap();
        k.core.lifecycle_tick().unwrap();
        let prompts_after = k.rt.prompts_of(&s2.id);
        assert_eq!(prompts_after.len(), prompts_before + 1);
        let wake = prompts_after.last().unwrap();
        assert!(
            wake.contains("补充信息：已手动重开后再点卡片重开"),
            "{wake}"
        );
        assert!(file_ids_for(&k, &s2.id).iter().any(|id| id == &f2.id));
        assert!(
            k.db()
                .timeline(&cancelled)
                .unwrap()
                .iter()
                .all(|e| e.kind != "deferred_supplement:2")
        );

        // Session-bound wait_for_dependencies(automatic) also delivers & clears deferred supplements.
        if k.rt.running(&s2.id).is_some() {
            k.rt.end_turn(&k.core, &s2.id, "cancelled", None);
        }
        let s2_fresh = k.db().session(&s2.id).unwrap().unwrap();
        k.core
            .tool_item_dependencies(
                &s2_fresh,
                serde_json::json!({
                    "action": "wait",
                    "deps": [prereq4.clone()],
                    "resume": "automatic",
                    "reason": "等四号前置"
                }),
            )
            .unwrap();
        k.core
            .supplement(
                &cancelled,
                "登记等待期间补充",
                crate::SupplementMode::Auto,
                std::slice::from_ref(&f3),
                "me",
            )
            .unwrap();
        let before_dep_resume = k.rt.prompts_of(&s2.id).len();
        k.finish(&prereq4).unwrap();
        k.core.lifecycle_tick().unwrap();
        let prompts_after_resume = k.rt.prompts_of(&s2.id);
        assert_eq!(prompts_after_resume.len(), before_dep_resume + 1);
        let wake_resume = prompts_after_resume.last().unwrap();
        assert!(
            wake_resume.contains("补充信息：登记等待期间补充"),
            "{wake_resume}"
        );
        assert!(file_ids_for(&k, &s2.id).iter().any(|id| id == &f3.id));
        assert!(
            k.db()
                .timeline(&cancelled)
                .unwrap()
                .iter()
                .all(|e| e.kind != "deferred_supplement:2")
        );
    }
}

#[tokio::test]
async fn router_needs_tools_retries_once_and_surfaces_route_needs_tools_without_research() {
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. NeedsTools on attempt #1 retries once with explicit no-tools reminder and succeeds on #2.
    let k = Kit::new();
    let seen_prompts: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(vec![]));
    let sp = seen_prompts.clone();
    let router_calls = Arc::new(AtomicUsize::new(0));
    let rc = router_calls.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            sp.lock().unwrap().push(p.to_string());
            let n = rc.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Err(crate::gateway::GatewayError::NeedsTools.into())
            } else {
                Ok(json!({"kind": "answer", "confidence": 0.9, "signals": []}).to_string())
            }
        } else {
            Ok(json!({"thought": "", "answer": "ok"}).to_string())
        }
    });
    let mid = k.core.say(WS, "帮我看看这个方案", &[]).unwrap();
    let ms = settle(&k, 2).await;
    assert_eq!(router_calls.load(Ordering::SeqCst), 2);
    assert_eq!(ms[1].text, "ok");
    assert_eq!(route_log(&k, &mid).outcome, "answered");
    assert!(
        !seen_prompts.lock().unwrap()[0].contains("REMINDER: ALL tools are disabled"),
        "initial prompt must not carry retry reminder"
    );
    assert!(
        seen_prompts.lock().unwrap()[1].contains("REMINDER: ALL tools are disabled"),
        "retry prompt must append explicit tool-ban reminder: {}",
        seen_prompts.lock().unwrap()[1]
    );

    // 2. Persistent NeedsTools stops after 1 retry, never falls back to research, and surfaces route_needs_tools.
    let before_items = items(&k);
    let persistent_calls = Arc::new(AtomicUsize::new(0));
    let pc = persistent_calls.clone();
    k.gw.set(move |p, _| {
        if p.starts_with("You are the router") {
            pc.fetch_add(1, Ordering::SeqCst);
            Err(crate::gateway::GatewayError::NeedsTools.into())
        } else {
            panic!("NeedsTools must never fall back to research/answer: {p}");
        }
    });
    let mid2 = k.core.say(WS, "再来问一次", &[]).unwrap();
    eventually_sync(
        "persistent NeedsTools router failure surfaces actionable route_needs_tools reply",
        || route_opt(&k, &mid2).is_some_and(|l| l.reply_message_id.is_some()),
    )
    .await;
    assert_eq!(persistent_calls.load(Ordering::SeqCst), 2);
    assert_eq!(items(&k), before_items);
    let l = route_log(&k, &mid2);
    assert_eq!(l.outcome, "failed");
    assert_eq!(l.error_code.as_deref(), Some("route_needs_tools"));
    let reply = k
        .db()
        .message(l.reply_message_id.as_deref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(reply.meta["error"], json!(true));
    assert_eq!(reply.meta["error_code"], json!("route_needs_tools"));
    assert_eq!(reply.meta["origin"], json!(mid2));
    assert_eq!(
        reply.text,
        steve_i18n::t!("core.thread.route_failed_needs_tools")
    );
}

#[tokio::test]
async fn router_needs_tools_retry_switches_to_fallback_model_when_configured() {
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;

    struct ScriptOneModel {
        calls: Arc<StdMutex<Vec<(String, String)>>>,
    }

    #[async_trait]
    impl crate::gateway::OneModel for ScriptOneModel {
        async fn once(
            &self,
            call: &crate::gateway::OneCall<'_>,
            model: &str,
            _effort: Option<steve_types::ReasoningEffort>,
            _on_text: Option<crate::gateway::OnText<'_>>,
        ) -> crate::gateway::Tried {
            self.calls
                .lock()
                .unwrap()
                .push((call.harness.to_string(), model.to_string()));
            if call.prompt.starts_with("You are the router") {
                if model == "gemini-flash-lite" {
                    crate::gateway::Tried::of(
                        Err(crate::gateway::OneShotError::ToolRefused),
                        vec![],
                    )
                } else {
                    crate::gateway::Tried::of(
                        Ok((
                            json!({"kind": "answer", "confidence": 0.9, "signals": []}).to_string(),
                            None,
                        )),
                        vec![],
                    )
                }
            } else {
                crate::gateway::Tried::of(
                    Ok((
                        json!({"thought": "", "answer": "fallback ok"}).to_string(),
                        None,
                    )),
                    vec![],
                )
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = crate::CoreConfig::for_home(dir.path());
    cfg.resume_delay = Duration::from_secs(3600);
    cfg.takeover_continues = 0;
    cfg.gh = "/nonexistent/gh".into();
    cfg.disk = crate::workspace::DiskPolicy {
        floor: 0,
        low: 0,
        idle_ms: i64::MAX,
        alert_bytes: Some(0),
        item_warn_bytes: u64::MAX,
    };
    for d in [&cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let raw = steve_store::Store::open(
        dir.path().join("data/steve.sqlite3"),
        steve_store::NoPublisher,
    )
    .unwrap();
    let store = crate::repo::Db::new(raw.clone());
    let rt = Arc::new(crate::testkit::FakeRuntime {
        store: store.clone(),
        s: StdMutex::new(crate::testkit::FakeState::default()),
        flushed: tokio::sync::Notify::new(),
        stopped: tokio::sync::Notify::new(),
        stop_gate: std::sync::RwLock::new(()),
    });
    let models = crate::models::Models::new(raw, crate::models::Defaults::of(&cfg));
    models.set_harnesses(Arc::new(|| {
        let mut list = crate::harnesses::builtin();
        for h in list.iter_mut().filter(|h| h.id == "antigravity") {
            h.ready = Some(true);
            h.models = ["gemini-flash-lite", "gemini-flash"]
                .into_iter()
                .map(|m| crate::harnesses::HarnessModel {
                    id: m.into(),
                    name: None,
                    description: None,
                    efforts: None,
                })
                .collect();
        }
        list
    }));

    let calls = Arc::new(StdMutex::new(vec![]));
    let gw = Arc::new(crate::gateway::SingleModelGateway {
        one: ScriptOneModel {
            calls: calls.clone(),
        },
        fast: vec![],
        smart: vec![],
        models: Some(models.clone()),
    });
    let core = crate::Core::new(store, rt, gw, cfg);
    core.seed().unwrap();
    core.store()
        .bot_seed(
            "dev",
            false,
            crate::orchestrator::dev_bot(None),
            crate::repo::WS,
        )
        .unwrap();
    models
        .apply(
            WS,
            &json!({
                "purposes": {
                    "route": {
                        "harness": "antigravity",
                        "models": ["gemini-flash-lite", "gemini-flash"]
                    }
                }
            }),
            "me",
        )
        .unwrap();

    let mid = core.say(WS, "帮我看看这个方案", &[]).unwrap();
    eventually_sync("fallback model router completes reply", || {
        core.store()
            .store()
            .read(|r| steve_store::thread::receipt_by_origin(r, &mid))
            .unwrap()
            .is_some_and(|l| l.reply_message_id.is_some())
    })
    .await;

    let recorded = calls.lock().unwrap().clone();
    assert!(
        recorded.len() >= 2,
        "expected NeedsTools retry on fallback model, recorded={recorded:?}"
    );
    assert_eq!(
        &recorded[..2],
        &[
            ("antigravity".to_string(), "gemini-flash-lite".to_string()),
            ("antigravity".to_string(), "gemini-flash".to_string()),
        ]
    );
}

#[tokio::test]
async fn route_scope_turn_reuses_tools_off_retry_refs_and_research_task_namespace() {
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;

    struct CallRecord {
        model: String,
        purpose: &'static str,
        required_tools: crate::gateway::ThinkTools,
        auth_scope: crate::gateway::ThinkTools,
        prompt: String,
    }

    struct ScriptScopeRouter {
        calls: Arc<StdMutex<Vec<CallRecord>>>,
        replies: Arc<StdMutex<VecDeque<std::result::Result<String, crate::gateway::OneShotError>>>>,
    }

    #[async_trait]
    impl crate::gateway::OneModel for ScriptScopeRouter {
        async fn once(
            &self,
            call: &crate::gateway::OneCall<'_>,
            model: &str,
            _effort: Option<steve_types::ReasoningEffort>,
            _on_text: Option<crate::gateway::OnText<'_>>,
        ) -> crate::gateway::Tried {
            self.calls.lock().unwrap().push(CallRecord {
                model: model.to_string(),
                purpose: call.spec.purpose,
                required_tools: call.spec.required_tools.clone(),
                auth_scope: call.spec.auth_scope.clone(),
                prompt: call.prompt.to_string(),
            });
            let next = self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Err(crate::gateway::OneShotError::ToolRefused));
            crate::gateway::Tried::of(next.map(|s| (s, None)), vec![])
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = crate::CoreConfig::for_home(dir.path());
    cfg.resume_delay = Duration::from_secs(3600);
    cfg.takeover_continues = 0;
    cfg.gh = "/nonexistent/gh".into();
    cfg.disk = crate::workspace::DiskPolicy {
        floor: 0,
        low: 0,
        idle_ms: i64::MAX,
        alert_bytes: Some(0),
        item_warn_bytes: u64::MAX,
    };
    for d in [&cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    let raw = steve_store::Store::open(
        dir.path().join("data/steve.sqlite3"),
        steve_store::NoPublisher,
    )
    .unwrap();
    let store = crate::repo::Db::new(raw.clone());
    let rt = Arc::new(crate::testkit::FakeRuntime {
        store: store.clone(),
        s: StdMutex::new(crate::testkit::FakeState::default()),
        flushed: tokio::sync::Notify::new(),
        stopped: tokio::sync::Notify::new(),
        stop_gate: std::sync::RwLock::new(()),
    });
    let models = crate::models::Models::new(raw, crate::models::Defaults::of(&cfg));
    models.set_harnesses(Arc::new(|| {
        let mut list = crate::harnesses::builtin();
        for h in list.iter_mut().filter(|h| h.id == "antigravity") {
            h.ready = Some(true);
            h.models = ["gemini-flash-lite", "gemini-flash"]
                .into_iter()
                .map(|m| crate::harnesses::HarnessModel {
                    id: m.into(),
                    name: None,
                    description: None,
                    efforts: None,
                })
                .collect();
        }
        list
    }));
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let replies = Arc::new(StdMutex::new(VecDeque::new()));
    let gw = Arc::new(crate::gateway::SingleModelGateway {
        one: ScriptScopeRouter {
            calls: calls.clone(),
            replies: replies.clone(),
        },
        fast: vec![],
        smart: vec![],
        models: Some(models.clone()),
    });
    let core = crate::Core::new(store, rt, gw, cfg);
    core.seed().unwrap();
    models
        .apply(
            WS,
            &json!({
                "purposes": {
                    "route": {
                        "harness": "antigravity",
                        "models": ["gemini-flash-lite", "gemini-flash"]
                    }
                }
            }),
            "me",
        )
        .unwrap();

    // 1. Obvious reply executes with zero model calls.
    let obvious = core
        .route_scope_turn(crate::ScopeRouteRequest {
            ws: WS.into(),
            text: "谢谢！".into(),
            history: vec![],
            active_tasks: vec![],
            refs: vec![],
            isolate_workspace_catalog: false,
        })
        .await
        .unwrap();
    assert_eq!(obvious.kind, crate::ScopeRouteKind::Answer);
    assert!(!obvious.used_model);
    assert!(calls.lock().unwrap().is_empty());

    // 2. NeedsTools retries strictly once with alternate model, ThinkTools::None, no-tools reminder,
    //    passes ThreadRef text through, and resolves `task:<ref_code>` separately from `items.id`.
    replies
        .lock()
        .unwrap()
        .push_back(Err(crate::gateway::OneShotError::ToolRefused));
    replies.lock().unwrap().push_back(Ok(json!({
        "kind": "supplement",
        "confidence": 0.92,
        "item": "task:aabbccddeef1",
        "signals": []
    })
    .to_string()));
    let needs_tools_retries = Arc::new(std::sync::atomic::AtomicU64::new(0));
    struct RetryCounter(Arc<std::sync::atomic::AtomicU64>);
    impl metrics::CounterFn for RetryCounter {
        fn increment(&self, v: u64) {
            self.0.fetch_add(v, std::sync::atomic::Ordering::SeqCst);
        }
        fn absolute(&self, _v: u64) {}
    }
    struct RetryRecorder(Arc<std::sync::atomic::AtomicU64>);
    impl metrics::Recorder for RetryRecorder {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let is_needs_tools = key.name() == "steve_router_retries_total"
                && key
                    .labels()
                    .any(|l| l.key() == "reason" && l.value() == "needs_tools");
            if is_needs_tools {
                metrics::Counter::from_arc(Arc::new(RetryCounter(self.0.clone())))
            } else {
                metrics::Counter::noop()
            }
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }
    struct WithRec<F> {
        rec: Arc<RetryRecorder>,
        fut: std::pin::Pin<Box<F>>,
    }
    impl<F: std::future::Future> std::future::Future for WithRec<F> {
        type Output = F::Output;
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            let rec = self.rec.clone();
            metrics::with_local_recorder(rec.as_ref(), || self.fut.as_mut().poll(cx))
        }
    }
    let rec = Arc::new(RetryRecorder(needs_tools_retries.clone()));
    let routed = WithRec {
        rec: rec.clone(),
        fut: Box::pin(core.route_scope_turn(crate::ScopeRouteRequest {
            ws: WS.into(),
            text: "把超时日志也一起查一下".into(),
            history: vec![],
            active_tasks: vec![
                crate::ScopeRouteTask::ResearchTask {
                    ref_code: "aabbccddeef1".into(),
                    title: "排查网关超时".into(),
                    origin: "帮我查下网关超时".into(),
                },
                crate::ScopeRouteTask::Item {
                    item_id: "ST-7".into(),
                    ref_code: "112233445566".into(),
                    title: "修复脚本".into(),
                    status: "run".into(),
                    origin: "修一下脚本".into(),
                },
            ],
            refs: vec![steve_types::ThreadRef::Item {
                id: steve_types::ItemId::from("ST-7"),
                title: Some("修复脚本".into()),
                relation: None,
                why: Some("quoted_message".into()),
            }],
            isolate_workspace_catalog: false,
        })),
    }
    .await
    .unwrap();
    assert_eq!(
        needs_tools_retries.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "expected steve_router_retries_total{{reason=\"needs_tools\"}} == 1"
    );
    assert_eq!(routed.kind, crate::ScopeRouteKind::Supplement);
    assert_eq!(
        routed.target,
        Some(crate::ScopeRouteTarget::ResearchTask {
            ref_code: "aabbccddeef1".into(),
        })
    );
    assert!(routed.used_model);
    {
        let log = calls.lock().unwrap();
        assert_eq!(log.len(), 2, "expected exactly 1 NeedsTools retry");
        assert_eq!(log[0].model, "gemini-flash-lite");
        assert_eq!(log[1].model, "gemini-flash");
        assert_eq!(log[0].purpose, "route");
        assert_eq!(log[1].purpose, "route");
        assert_eq!(log[0].required_tools, crate::gateway::ThinkTools::None);
        assert_eq!(log[0].auth_scope, crate::gateway::ThinkTools::None);
        assert_eq!(log[1].required_tools, crate::gateway::ThinkTools::None);
        assert_eq!(log[1].auth_scope, crate::gateway::ThinkTools::None);
        assert!(log[0].prompt.contains("ST-7"));
        assert!(log[0].prompt.contains("task:aabbccddeef1"));
        assert!(
            log[1].prompt.len() > log[0].prompt.len(),
            "retry should include no-tools reminder"
        );
    }

    // 3. Second consecutive ToolRefused returns explicit error with zero items created.
    calls.lock().unwrap().clear();
    replies
        .lock()
        .unwrap()
        .push_back(Err(crate::gateway::OneShotError::ToolRefused));
    replies
        .lock()
        .unwrap()
        .push_back(Err(crate::gateway::OneShotError::ToolRefused));
    let err = core
        .route_scope_turn(crate::ScopeRouteRequest {
            ws: WS.into(),
            text: "帮我排查磁盘告警".into(),
            history: vec![],
            active_tasks: vec![],
            refs: vec![],
            isolate_workspace_catalog: false,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, crate::ScopeRouteError::Failed(_)));
    assert_eq!(calls.lock().unwrap().len(), 2);
    assert!(core.store().items(WS).unwrap().is_empty());

    // 4. Bare ref_code without `task:` prefix must never match a ResearchTask; with >=2 tasks ask.
    replies.lock().unwrap().push_back(Ok(json!({
        "kind": "supplement",
        "confidence": 0.95,
        "item": "aabbccddeef1",
        "signals": []
    })
    .to_string()));
    let isolated = core
        .route_scope_turn(crate::ScopeRouteRequest {
            ws: WS.into(),
            text: "顺便加一下过滤".into(),
            history: vec![],
            active_tasks: vec![crate::ScopeRouteTask::ResearchTask {
                ref_code: "aabbccddeef1".into(),
                title: "排查网关超时".into(),
                origin: "帮我查下网关超时".into(),
            }],
            refs: vec![],
            isolate_workspace_catalog: false,
        })
        .await
        .unwrap();
    assert_eq!(isolated.target, None);
    assert_eq!(isolated.kind, crate::ScopeRouteKind::Research);

    // 5. P0-2: scope routing drops unrelated workspace recent_items / researching / items allowlist
    //    unconditionally, and additionally strips projects / bots / tags when
    //    `isolate_workspace_catalog = true`.
    let secret_item = core
        .create_item(crate::CreateItem {
            ws: WS.into(),
            goal: "confidential merge plan".into(),
            title: "SECRET_OTHER_SCOPE_ITEM_TITLE".into(),
            ..crate::CreateItem::test_me("", "", "")
        })
        .unwrap();
    core.store()
        .store()
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "SECRET_PROJECT_ALPHA".into(),
                description: "internal alpha repo".into(),
                device_id: "hub".into(),
                path: "/tmp/secret-alpha".into(),
                kind: "dir".into(),
                worktree: false,
                default_bot: None,
                release: None,
                ..Default::default()
            },
        )
        .unwrap();
    core.store()
        .store()
        .bots()
        .seed(
            "bot_secret_catalog",
            false,
            &steve_store::NewBot {
                name: "SECRET_BOT_BETA".into(),
                role: Some("internal ops specialist".into()),
                harness: "fixture".into(),
                perm_mode: Some("auto".into()),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
    core.store()
        .store()
        .tags()
        .create(
            WS,
            &steve_store::NewTag {
                name: "SECRET_TAG_GAMMA".into(),
                cat: "domain".into(),
                description: "internal tag".into(),
            },
            "me",
        )
        .unwrap();

    calls.lock().unwrap().clear();
    replies.lock().unwrap().push_back(Ok(json!({
        "kind": "supplement",
        "confidence": 0.95,
        "item": secret_item.id,
        "signals": []
    })
    .to_string()));
    let internal_routed = core
        .route_scope_turn(crate::ScopeRouteRequest {
            ws: WS.into(),
            text: "补充一下刚才那件事".into(),
            history: vec![],
            active_tasks: vec![],
            refs: vec![],
            isolate_workspace_catalog: false,
        })
        .await
        .unwrap();
    assert_eq!(
        internal_routed.target, None,
        "unrelated workspace item must be excluded from scope allowlist"
    );
    {
        let log = calls.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert!(
            !log[0].prompt.contains("SECRET_OTHER_SCOPE_ITEM_TITLE"),
            "unrelated recent workspace item leaked into scope route prompt"
        );
        assert!(
            !log[0].prompt.contains(&secret_item.id),
            "unrelated workspace item id leaked into scope route prompt"
        );
    }

    calls.lock().unwrap().clear();
    replies.lock().unwrap().push_back(Ok(json!({
        "kind": "ask",
        "confidence": 0.85,
        "reply": "能具体说明下范围吗？",
        "signals": []
    })
    .to_string()));
    let _ = core
        .route_scope_turn(crate::ScopeRouteRequest {
            ws: WS.into(),
            text: "帮我看下这个项目".into(),
            history: vec![],
            active_tasks: vec![],
            refs: vec![],
            isolate_workspace_catalog: true,
        })
        .await
        .unwrap();
    {
        let log = calls.lock().unwrap();
        assert_eq!(log.len(), 1);
        let prompt = &log[0].prompt;
        assert!(!prompt.contains("SECRET_OTHER_SCOPE_ITEM_TITLE"));
        assert!(!prompt.contains(&secret_item.id));
        assert!(
            !prompt.contains("SECRET_PROJECT_ALPHA"),
            "workspace project leaked when isolate_workspace_catalog=true"
        );
        assert!(
            !prompt.contains("SECRET_BOT_BETA"),
            "workspace bot leaked when isolate_workspace_catalog=true"
        );
        assert!(
            !prompt.contains("SECRET_TAG_GAMMA"),
            "workspace tag leaked when isolate_workspace_catalog=true"
        );
    }
}
