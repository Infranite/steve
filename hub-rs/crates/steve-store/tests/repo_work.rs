#![allow(clippy::unit_arg, clippy::cloned_ref_to_slice_refs)] // terse assertions in tests
//! Items, deps, timeline, artifacts, sessions, events, queued, decisions, messages.

use steve_store::testkit::SqliteFixtures;
mod common;

use common::*;
use serde_json::{Value, json};
use steve_store::*;

fn with_steve() -> T {
    let t = fresh();
    t.store
        .bots()
        .seed(
            "steve",
            true,
            &NewBot {
                name: "Steve".into(),
                harness: "claude-code".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
    t
}

fn new_item(s: &Store, ws: &str, title: &str) -> Item {
    s.items()
        .create(
            ws,
            &NewItem {
                tags: common::task_tags(&s, ws),
                title: title.into(),
                goal: format!("{title} goal"),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                requested_by: Some("usr_dev".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap()
        .unwrap()
}

fn new_session(s: &Store, item: Option<&str>, token: &str) -> Session {
    s.sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: item.map(Into::into),
            cycle: 1,
            bot_id: Some("steve".into()),
            harness: "claude-code".into(),
            model: None,
            reasoning_effort: steve_types::ReasoningEffort::Default,
            cwd: "/tmp".into(),
            title: "t".into(),
            token: token.into(),
        })
        .unwrap()
}

#[test]
fn delivery_tags_are_multi_select_and_do_not_change_the_item_type() {
    let t = with_steve();
    let s = &t.store;
    let kind = s.tags().by_name(WS, "doc").unwrap().unwrap();
    let item = s
        .items()
        .create(
            WS,
            &NewItem {
                title: "设计方案与数据报表".into(),
                goal: "先设计，再交报告".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![kind.id.clone()],
                requested_by: Some("usr_dev".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap()
        .unwrap();
    let names = |s: &Store| -> Vec<String> {
        s.tags()
            .of_item(&item.id)
            .unwrap()
            .into_iter()
            .map(|id| s.tags().get(&id).unwrap().unwrap().name)
            .collect()
    };
    assert_eq!(names(s), vec!["doc"]);
    for (art_kind, title) in [
        ("design", "设计方案"),
        ("data", "数据导出"),
        ("report", "分析报告"),
        ("deploy", "部署记录"),
    ] {
        s.artifacts()
            .add_as(&item.id, art_kind, title, None, Some("result"))
            .unwrap();
    }
    let labels = names(s);
    for name in ["doc", "方案", "数据", "报告", "操作"] {
        assert!(labels.contains(&name.to_string()), "{name}: {labels:?}");
    }
    assert_eq!(
        labels
            .iter()
            .filter(
                |name| ["bug", "feat", "doc", "refactor", "ops", "chore"].contains(&name.as_str())
            )
            .count(),
        1
    );
}

#[test]
fn item_numbers_are_global_per_prefix() {
    let t = with_steve();
    let s = &t.store;
    let a = new_item(s, WS, "a");
    assert_eq!(
        (a.id.as_str(), a.no, a.phase.as_str(), a.kind.as_str()),
        ("ST-1", 1, "ready", "task")
    );
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Work(steve_types::WorkEvent::Item {
                id: {
                    let value: String = "ST-1".into();
                    steve_types::ItemId::from(value)
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    s.fixture_write(|c| Ok(c.execute("INSERT INTO workspaces (id, name, item_prefix, created) VALUES ('w2', 'B', 'ST', 1), ('w3', 'C', 'XY', 1)", [])?)).unwrap();
    assert_eq!(
        new_item(s, "w2", "b").id,
        "ST-2",
        "same prefix in another workspace continues the count"
    );
    assert_eq!(new_item(s, "w3", "c").id, "XY-1");
    assert_eq!(
        new_item(s, "missing-ws", "d").id,
        "ST-3",
        "unknown workspace falls back to ST"
    );
    assert_eq!(s.peek_counter("item:ST").unwrap(), 3);
    let chat = s
        .items()
        .create(
            WS,
            &NewItem {
                title: "c".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: Some("chat".into()),
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
                requested_by: Some("usr_dev".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap()
        .unwrap();
    assert!(chat.id.starts_with("chat_") && chat.no == 0);
    assert_eq!(s.items().all(WS).unwrap().len(), 1, "chats are not listed");
}

#[test]
fn item_json_shape() {
    let t = with_steve();
    let s = &t.store;
    let fork = NewItem {
        tags: common::task_tags(&s, WS),
        title: "派生".into(),
        goal: "g".into(),
        bot_id: "steve".into(),
        project_id: None,
        kind: None,
        source: Some(("派生".into(), steve_types::ItemSourceKind::Fork)),
        parent: Some(Parent {
            item: Some(None),
            session: Some(Some("ses_1".into())),
            at: Some(Some(12)),
        }),
        phase: Some(steve_types::ItemPhase::Paused),
        requested_by: Some("usr_dev".into()),
        title_fallback: false,
        origin: steve_types::ItemOrigin::Derived {
            parent: "ses_1".into(),
        },
    };
    let i = s.items().create(WS, &fork).unwrap().unwrap();
    let j = serde_json::to_value(&i).unwrap();
    assert_eq!(
        j,
        json!({
            "id": "ST-1", "workspace_id": "default", "no": 1, "kind": "task", "title": "派生",
            "bot_id": "steve", "cwd": null, "branch": null, "plan": [], "accept_mode": null,
            "priority": "medium", "archived": false, "created": i.created, "updated": i.updated, "project_id": null, "star": false,
            "due": null, "snooze": null, "source": ["派生", "fork"], "parent": {"item": null, "session": "ses_1", "at": 12},
            "phase": "paused", "cycle": 1, "delivery_revision": 0, "cas_revision": i.cas_revision, "outcome": null, "acceptance": null, "closing": null,
            "closed_at": null, "closed_reason": null, "design_gate": false, "title_fallback": false,
            "origin": "derived", "proposal_id": null, "origin_source_ref": null
        })
    );
    s.fixture_write(|c| {
        let (src, parent): (String, String) =
            c.query_row("SELECT source, parent FROM items", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        assert_eq!(
            (src.as_str(), parent.as_str()),
            (
                r#"["派生","fork"]"#,
                r#"{"item":null,"session":"ses_1","at":12}"#
            )
        );
        // TS fallbacks: bad JSON on plan/snooze still defaults, while corrupt source fails strictly.
        c.execute("UPDATE items SET plan = 'oops', snooze = 'x'", [])?;
        Ok(())
    })
    .unwrap();
    let i = s.items().get("ST-1").unwrap().unwrap();
    assert!(i.plan.is_empty() && i.snooze.is_none());
    assert_eq!(
        i.source,
        ("派生".to_string(), steve_types::ItemSourceKind::Fork)
    );
    steve_store::testkit::hub::views::set_item_source_json(s, "ST-1", "").unwrap();
    assert!(matches!(
        s.items().get("ST-1"),
        Err(StoreError::InvalidItemSource(
            ItemSourceError::InvalidJson { .. }
        ))
    ));
}

#[test]
fn item_patch() {
    let t = with_steve();
    let s = &t.store;
    let i = new_item(s, WS, "a");
    t.events.take();
    assert_eq!(
        s.items()
            .patch(&i.id, &ItemPatch::default())
            .unwrap()
            .unwrap()
            .updated,
        i.updated
    );
    assert!(t.events.take().is_empty(), "empty patch publishes nothing");
    let p = ItemPatch {
        plan: Some(vec![PlanStep {
            step: "一".into(),
            done: true,
            left: false,
        }]),
        star: Some(true),
        cwd: Some(Some("/w".into())),
        snooze: Some(Some(Snooze {
            label: "明天".into(),
            until: 99,
        })),
        ..Default::default()
    };
    let got = s.items().patch(&i.id, &p).unwrap().unwrap();
    assert!(got.star && got.cwd.as_deref() == Some("/w") && got.plan.len() == 1);
    assert_eq!(
        serde_json::to_value(&got).unwrap()["snooze"],
        json!({"label": "明天", "until": 99})
    );
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Work(steve_types::WorkEvent::Item {
                id: {
                    let value: String = i.id.clone();
                    steve_types::ItemId::from(value)
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    // a stored decision undo applies as a patch; explicit null clears
    let undo: ItemPatch = serde_json::from_value(json!({"cwd": null, "snooze": null})).unwrap();
    let got = s.items().patch(&i.id, &undo).unwrap().unwrap();
    assert!(
        got.cwd.is_none() && got.snooze.is_none() && got.star,
        "omitted keys stay"
    );
    s.items()
        .patch(
            &i.id,
            &ItemPatch {
                archived: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(s.items().list(WS, false).unwrap().is_empty());
    assert_eq!(s.items().list(WS, true).unwrap().len(), 1);
}

/// Q1: the design gate is off on a new item and is switched only by its own write; a stored undo or
/// any other patch carrying the key leaves it as it is.
#[test]
fn design_gate_is_off_by_default_and_only_its_own_write_switches_it() {
    let t = with_steve();
    let s = &t.store;
    let i = new_item(s, WS, "a");
    assert!(!i.design_gate);
    t.events.take();
    let on = s.items().set_design_gate(&i.id, true).unwrap().unwrap();
    assert!(on.design_gate);
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Work(steve_types::WorkEvent::Item {
                id: {
                    let value: String = i.id.clone();
                    steve_types::ItemId::from(value)
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    assert!(
        s.items()
            .set_design_gate(&i.id, true)
            .unwrap()
            .unwrap()
            .design_gate
    );
    assert!(t.events.take().is_empty(), "unchanged: nothing published");
    let undo: ItemPatch =
        serde_json::from_value(json!({"now": "x", "design_gate": false})).unwrap();
    assert!(s.items().patch(&i.id, &undo).unwrap().unwrap().design_gate);
    assert!(
        !s.items()
            .set_design_gate(&i.id, false)
            .unwrap()
            .unwrap()
            .design_gate
    );
    assert!(s.items().set_design_gate("ST-404", true).unwrap().is_none());
}

#[test]
fn goals_deps_timeline_artifacts_remove() {
    let t = with_steve();
    let s = &t.store;
    let (a, b) = (new_item(s, WS, "a"), new_item(s, WS, "b"));
    assert_eq!(s.items().goal(&a.id).unwrap(), "a goal");
    assert_eq!(s.items().add_goal(&a.id, "补充").unwrap(), 2);
    assert_eq!(
        s.items()
            .goals(&a.id)
            .unwrap()
            .iter()
            .map(|g| (g.version, g.text.as_str()))
            .collect::<Vec<_>>(),
        [(1, "a goal"), (2, "补充")]
    );
    assert_eq!(s.items().goal(&a.id).unwrap(), "补充");
    assert_eq!(s.items().goal("nope").unwrap(), "");

    s.deps().add(&b.id, &a.id).unwrap();
    s.deps().add(&b.id, &a.id).unwrap();
    assert_eq!(s.deps().of(&b.id).unwrap(), [a.id.clone()]);
    assert_eq!(s.deps().dependents(&a.id).unwrap(), [b.id.clone()]);
    s.timeline()
        .add(&a.id, "me", "me", "你好", Some("ses_x"), &[])
        .unwrap();
    s.artifacts()
        .add(&a.id, "pr", "PR #1", Some("https://example.com/1"))
        .unwrap();
    let tl = s.timeline().list(&a.id).unwrap();
    assert_eq!(
        (tl[0].text.as_str(), tl[0].session_id.as_deref()),
        ("你好", Some("ses_x"))
    );
    assert!(s.artifacts().list(&a.id).unwrap()[0].id.starts_with("art_"));
    t.events.take();

    let ses = new_session(s, Some(&a.id), "tok");
    let dec = s
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "ask".into(),
            subject_type: "item".into(),
            subject_id: a.id.clone(),
            item_id: Some(a.id.clone()),
            question: "q".into(),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    t.events.take();
    s.items().remove(&a.id).unwrap();
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Work(steve_types::WorkEvent::Item {
                id: {
                    let value: String = a.id.clone();
                    steve_types::ItemId::from(value)
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    assert!(s.items().get(&a.id).unwrap().is_none());
    let ses = s.sessions().get(&ses.id).unwrap().unwrap();
    assert_eq!((ses.item_id.clone(), ses.no), (None, 0));
    assert!(
        s.decisions()
            .get(&dec.id)
            .unwrap()
            .unwrap()
            .item_id
            .is_none()
    );
    assert!(s.deps().of(&b.id).unwrap().is_empty() && s.timeline().list(&a.id).unwrap().is_empty());
}

#[test]
fn sessions() {
    let t = with_steve();
    let s = &t.store;
    let i = new_item(s, WS, "a");
    t.events.take();
    let s1 = new_session(s, Some(&i.id), "t1");
    let s2 = new_session(s, Some(&i.id), "t2");
    let free = new_session(s, None, "t3");
    assert_eq!(
        (s1.no, s2.no, free.no, s1.status.as_str(), s1.readonly),
        (1, 2, 1, "starting", 0)
    );
    assert_eq!(
        t.events.take(),
        vec![
            steve_types::BusEvent::Domain(steve_types::DomainEvent::Work(
                steve_types::WorkEvent::Session {
                    id: {
                        let value: String = s1.id.clone();
                        steve_types::SessionId::from(value)
                    },
                    item_id: {
                        let value: Option<Option<String>> = Some(Some(i.id.clone()));
                        value.map(|value| value.map(Into::into))
                    },
                    ws: steve_types::WorkspaceId::from(steve_store::WS)
                }
            )),
            steve_types::BusEvent::Domain(steve_types::DomainEvent::Work(
                steve_types::WorkEvent::Session {
                    id: {
                        let value: String = s2.id.clone();
                        steve_types::SessionId::from(value)
                    },
                    item_id: {
                        let value: Option<Option<String>> = Some(Some(i.id.clone()));
                        value.map(|value| value.map(Into::into))
                    },
                    ws: steve_types::WorkspaceId::from(steve_store::WS)
                }
            )),
            steve_types::BusEvent::Domain(steve_types::DomainEvent::Work(
                steve_types::WorkEvent::Session {
                    id: {
                        let value: String = free.id.clone();
                        steve_types::SessionId::from(value)
                    },
                    item_id: {
                        let value: Option<Option<String>> = Some(None);
                        value.map(|value| value.map(Into::into))
                    },
                    ws: steve_types::WorkspaceId::from(steve_store::WS)
                }
            )),
        ]
    );
    assert_eq!(serde_json::to_value(&s1).unwrap()["readonly"], json!(0));
    assert_eq!(s.sessions().by_token("t2").unwrap().unwrap().id, s2.id);
    assert_eq!(
        s.sessions()
            .of_item(&i.id)
            .unwrap()
            .iter()
            .map(|x| x.no)
            .collect::<Vec<_>>(),
        [1, 2]
    );

    s.sessions()
        .patch(
            &s1.id,
            &SessionPatch {
                status: Some("idle".into()),
                used: Some(Some(10)),
                cost: Some(Some(1.5)),
                ..Default::default()
            },
        )
        .unwrap();
    s.sessions()
        .patch(&s1.id, &SessionPatch::default())
        .unwrap();
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Work(steve_types::WorkEvent::Session {
                id: {
                    let value: String = s1.id.clone();
                    steve_types::SessionId::from(value)
                },
                item_id: {
                    let value: Option<Option<String>> = Some(Some(i.id.clone()));
                    value.map(|value| value.map(Into::into))
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    s.sessions()
        .patch(
            &s1.id,
            &SessionPatch {
                used: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(s.sessions().get(&s1.id).unwrap().unwrap().used, None);
    s.sessions().rotate_token(&s1.id, "new").unwrap();
    assert_eq!(s.sessions().by_token("new").unwrap().unwrap().id, s1.id);
    assert!(s.sessions().by_token("t1").unwrap().is_none());
    // an ended session's token opens nothing; a session that runs again is reachable again
    let end = |status: &str| {
        s.sessions()
            .patch(
                &s1.id,
                &SessionPatch {
                    status: Some(status.into()),
                    ..Default::default()
                },
            )
            .unwrap()
    };
    end("ended");
    assert!(s.sessions().by_token("new").unwrap().is_none());
    end("idle");
    assert_eq!(s.sessions().by_token("new").unwrap().unwrap().id, s1.id);
    assert_eq!(s.sessions().list(Some(WS)).unwrap().len(), 3);
    assert_eq!(s.sessions().list(None).unwrap().len(), 3);
}

#[test]
fn events_paging_and_search() {
    let t = with_steve();
    let s = &t.store;
    let ses = new_session(s, None, "t");
    t.events.take();
    let data = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "你好 needle"}});
    let first = s
        .events()
        .add(&ses.id, "agent_message_chunk", data.clone())
        .unwrap();
    let seqs: Vec<i64> = (0..4)
        .map(|n| {
            s.events()
                .add(&ses.id, "user", json!({"text": n, "via": "me"}))
                .unwrap()
        })
        .collect();
    let evs = t.events.take();
    assert_eq!(evs.len(), 5);
    assert_eq!(
        evs[0],
        steve_types::BusEvent::Live(steve_types::LiveEvent::Work(
            steve_types::WorkLiveEvent::Event {
                session_id: {
                    let value: String = ses.id.clone();
                    steve_types::SessionId::from(value)
                },
                seq: steve_types::Seq(first),
                kind: "agent_message_chunk".into(),
                data: {
                    let value: serde_json::Value = data.clone();
                    steve_types::RawJson::from_str(
                        &serde_json::to_string(&value).expect("JSON value"),
                    )
                    .expect("validated JSON")
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            }
        ))
    );
    // the stored text keeps key order (preserve_order)
    s.fixture_write(|c| {
        let d: String = c.query_row("SELECT data FROM events WHERE seq = ?", [first], |r| r.get(0))?;
        Ok(assert_eq!(d, r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"你好 needle"}}"#))
    })
    .unwrap();
    assert_eq!(s.events().after(&ses.id, 0, 5000).unwrap().len(), 5);
    assert_eq!(
        s.events()
            .after(&ses.id, first, 2)
            .unwrap()
            .iter()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        seqs[..2]
    );
    assert_eq!(s.events().up_to(&ses.id, seqs[0]).unwrap().len(), 2);
    assert_eq!(s.events().after(&ses.id, 0, 1).unwrap()[0].data, data);
    assert_eq!(s.sessions().search(WS, "needle").unwrap(), [ses.id.clone()]);
    assert!(s.sessions().search("other", "needle").unwrap().is_empty());
}

fn queue_session_changed(
    id: &str,
    item_id: Option<Option<steve_types::ItemId>>,
) -> steve_types::BusEvent {
    steve_types::BusEvent::from(steve_types::DomainEvent::from(
        steve_types::WorkEvent::Session {
            id: id.into(),
            item_id,
            ws: WS.into(),
        },
    ))
}

#[test]
fn queued() {
    let t = with_steve();
    let s = &t.store;
    let ses = new_session(s, None, "t");
    t.events.take();
    s.queued().add(&ses.id, "一", "me", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    s.queued().add(&ses.id, "二", "steve", &[]).unwrap();
    let q = s.queued().list(&ses.id).unwrap();
    assert_eq!(
        q.iter().map(|q| q.text.as_str()).collect::<Vec<_>>(),
        ["一", "二"]
    );
    assert_eq!(
        s.queued().get(&q[0].id).unwrap().unwrap().session_id,
        ses.id
    );
    s.queued().drop(&q[0].id).unwrap();
    s.queued().drop("q_missing").unwrap();
    let ev = queue_session_changed(&ses.id, Some(None));
    assert_eq!(t.events.take(), [ev.clone(), ev.clone(), ev.clone()]);
    assert_eq!(
        serde_json::to_string(&steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Work(steve_types::WorkEvent::Session {
                id: {
                    let value: String = "x".into();
                    steve_types::SessionId::from(value)
                },
                item_id: {
                    let value: Option<Option<String>> = None;
                    value.map(|value| value.map(Into::into))
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        ))
        .unwrap(),
        r#"{"type":"session","id":"x","ws":"default"}"#
    );
    let taken = s.queued().take(&ses.id).unwrap();
    assert_eq!(taken.len(), 1);
    assert!(s.queued().list(&ses.id).unwrap().is_empty());
    assert_eq!(
        t.events.take(),
        [queue_session_changed(&ses.id, Some(None))]
    );
}

/// Edit, remove and move-to-front touch only a row still waiting in that session's queue: once a turn
/// took it they change nothing and say so (`None`), so the API can answer 409.
#[test]
fn queued_edit_remove_front() {
    let t = with_steve();
    let s = &t.store;
    let ses = new_session(s, None, "t");
    let other = new_session(s, None, "o");
    for x in ["一", "二", "三"] {
        s.queued().add(&ses.id, x, "me", &[]).unwrap();
    }
    let texts = |s: &steve_store::Store| {
        s.queued()
            .list(&ses.id)
            .unwrap()
            .into_iter()
            .map(|q| q.text)
            .collect::<Vec<_>>()
    };
    let q = s.queued().list(&ses.id).unwrap();
    t.events.take();

    let (before, after) = s.queued().edit(&ses.id, &q[1].id, "二改").unwrap().unwrap();
    assert_eq!((before.text.as_str(), after.text.as_str()), ("二", "二改"));
    assert_eq!(texts(s), ["一", "二改", "三"]);
    // another session's id does not reach this row
    assert!(s.queued().edit(&other.id, &q[1].id, "x").unwrap().is_none());
    assert!(s.queued().remove(&other.id, &q[1].id).unwrap().is_none());

    // to the front, the rest in order; the first stays first
    assert_eq!(
        s.queued()
            .to_front(&ses.id, &q[2].id)
            .unwrap()
            .unwrap()
            .text,
        "三"
    );
    assert_eq!(texts(s), ["三", "一", "二改"]);
    assert_eq!(
        s.queued()
            .to_front(&ses.id, &q[2].id)
            .unwrap()
            .unwrap()
            .text,
        "三"
    );
    assert_eq!(texts(s), ["三", "一", "二改"]);

    assert_eq!(
        s.queued().remove(&ses.id, &q[0].id).unwrap().unwrap().text,
        "一"
    );
    assert_eq!(texts(s), ["三", "二改"]);
    assert_eq!(
        t.events.take().len(),
        3,
        "edit, front and remove publish the session"
    );

    // a turn takes the queue: every later edit/remove/front is a miss and changes nothing
    let taken = s.queued().take(&ses.id).unwrap();
    assert_eq!(
        taken.iter().map(|q| q.text.as_str()).collect::<Vec<_>>(),
        ["三", "二改"]
    );
    assert_eq!(
        t.events.take(),
        [queue_session_changed(&ses.id, Some(None))]
    );
    assert!(
        s.queued()
            .edit(&ses.id, &q[1].id, "晚了")
            .unwrap()
            .is_none()
    );
    assert!(s.queued().remove(&ses.id, &q[1].id).unwrap().is_none());
    assert!(s.queued().to_front(&ses.id, &q[1].id).unwrap().is_none());
    assert!(texts(s).is_empty() && t.events.take().is_empty());
}

#[test]
fn queued_add_unless_waiting() {
    let t = with_steve();
    let s = &t.store;
    let ses = new_session(s, None, "t");
    assert!(
        s.queued()
            .add_unless_waiting(&ses.id, "验收通过", "steve", &[])
            .unwrap()
    );
    t.events.take();
    assert!(
        !s.queued()
            .add_unless_waiting(&ses.id, "验收通过", "me", &[])
            .unwrap()
    );
    assert!(
        t.events.take().is_empty(),
        "nothing added, nothing published"
    );
    assert!(
        s.queued()
            .add_unless_waiting(&ses.id, "另一条", "me", &[])
            .unwrap()
    );
    let q = s.queued().list(&ses.id).unwrap();
    assert_eq!(
        q.iter()
            .map(|q| (q.text.as_str(), q.via.as_str()))
            .collect::<Vec<_>>(),
        [("验收通过", "steve"), ("另一条", "me")]
    );
    // once taken, the same text queues again
    s.queued().take(&ses.id).unwrap();
    assert!(
        s.queued()
            .add_unless_waiting(&ses.id, "验收通过", "me", &[])
            .unwrap()
    );
}

#[test]
fn imported_sessions() {
    let t = with_steve();
    let s = &t.store;
    let p = ImportedSession {
        workspace_id: WS.into(),
        harness: "claude-code".into(),
        cwd: "/w".into(),
        title: "旧会话".into(),
        source: "本机 Claude Code".into(),
        import_key: "cc:/f.jsonl".into(),
        created: 5,
    };
    let id = s.sessions().insert_imported(&p).unwrap();
    assert!(t.events.take().is_empty());
    let got = s.sessions().get(&id).unwrap().unwrap();
    assert_eq!(
        (
            got.readonly,
            got.no,
            got.status.as_str(),
            got.created,
            got.import_key.as_deref()
        ),
        (1, 0, "ended", 5, Some("cc:/f.jsonl"))
    );
    assert!(
        s.sessions().is_imported("cc:/f.jsonl").unwrap()
            && s.sessions().import_keys().unwrap().contains("cc:/f.jsonl")
    );
    s.events()
        .add(&id, "user", json!({"text": "x", "via": "me"}))
        .unwrap();
    assert!(s.queued().add(&id, "q", "me", &[]).is_err());
    assert!(s.queued().add_unless_waiting(&id, "q", "me", &[]).is_err());
    // Removal must clean up queues from older builds too, although new writes are refused.
    s.write::<_, steve_store::StoreError>(|tx| {
        steve_store::testkit::sqlite_writer(tx).execute("INSERT INTO queued(id,session_id,text,via,created) VALUES ('legacy-import-queue',?,'q','me',1)", [&id])?;
        Ok(())
    }).unwrap();
    t.events.take();
    s.sessions().remove(&id).unwrap();
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Work(steve_types::WorkEvent::Session {
                id: {
                    let value: String = id.clone();
                    steve_types::SessionId::from(value)
                },
                item_id: {
                    let value: Option<Option<String>> = None;
                    value.map(|value| value.map(Into::into))
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    assert!(s.sessions().get(&id).unwrap().is_none());
    assert!(s.queued().list(&id).unwrap().is_empty());
}

#[test]
fn decisions() {
    let t = with_steve();
    let s = &t.store;
    let i = new_item(s, WS, "a");
    t.events.take();
    let nd = |item: Option<&str>| NewDecision {
        workspace_id: WS.into(),
        kind: "accept".into(),
        subject_type: "item".into(),
        subject_id: i.id.clone(),
        item_id: item.map(Into::into),
        question: "验收？".into(),
        options: Some(vec!["通过".into(), "继续".into()]),
        requested_by: "steve".into(),
        ..Default::default()
    };
    let d = s.decisions().create(&nd(Some(&i.id))).unwrap().unwrap();
    let j = serde_json::to_value(&d).unwrap();
    assert_eq!(
        (
            j["options"].clone(),
            j["result"].clone(),
            j["undo"].clone(),
            j["status"].clone(),
            j["draft"].clone()
        ),
        (
            json!(["通过", "继续"]),
            Value::Null,
            Value::Null,
            json!("open"),
            json!("")
        )
    );
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Work(steve_types::WorkEvent::Decision {
                id: {
                    let value: String = d.id.clone();
                    steve_types::DecisionId::from(value)
                },
                item_id: {
                    let value: Option<Option<String>> = Some(Some(i.id.clone()));
                    value.map(|value| value.map(Into::into))
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    assert_eq!(s.decisions().open(WS).unwrap().len(), 1);

    let undo = steve_store::DecisionUndo::Resume { revision: Some(1) };
    let r = s
        .decisions()
        .resolve(
            &d.id,
            &json!({"choice": "pass"}),
            steve_store::decision_repo::DecisionChange::Resolve,
            Some(&undo),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        (r.status.as_str(), r.result.clone(), r.undo.clone()),
        ("resolved", json!({"choice": "pass"}), Some(undo))
    );
    assert!(r.resolved.is_some());
    // A second settlement leaves the original answer and event intact.
    let again = s
        .decisions()
        .resolve(
            &d.id,
            &json!({"choice": "continue"}),
            steve_store::decision_repo::DecisionChange::Resolve,
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(again.result, json!({"choice": "pass"}));
    assert_eq!(t.events.take().len(), 1);
    assert!(s.decisions().open(WS).unwrap().is_empty());
    assert_eq!(s.decisions().recent(WS, 0).unwrap().len(), 1);
    assert!(s.decisions().recent(WS, now() + 1000).unwrap().is_empty());

    let back = s.decisions().reopen(&d.id).unwrap().unwrap();
    assert_eq!(
        (
            back.status.as_str(),
            back.result.clone(),
            back.resolved,
            back.undo.clone()
        ),
        ("open", Value::Null, None, None)
    );
    // a falsy undo is stored as NULL
    let e = s
        .decisions()
        .resolve(
            &d.id,
            &json!({"expired": true}),
            steve_store::decision_repo::DecisionChange::Expire,
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!((e.status.as_str(), e.undo.clone()), ("expired", None));
    s.fixture_write(|c| {
        Ok(assert_eq!(
            count(c, "SELECT count(*) FROM decisions WHERE undo IS NULL"),
            1
        ))
    })
    .unwrap();
    assert_eq!(s.decisions().of_item(&i.id).unwrap().len(), 1);

    t.events.take();
    let free = s.decisions().create(&nd(None)).unwrap().unwrap();
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Work(steve_types::WorkEvent::Decision {
                id: {
                    let value: String = free.id.clone();
                    steve_types::DecisionId::from(value)
                },
                item_id: {
                    let value: Option<Option<String>> = Some(None);
                    value.map(|value| value.map(Into::into))
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    s.decisions().reopen("dec_missing").unwrap();
    assert!(
        t.events.take().is_empty(),
        "a missing decision has no workspace"
    );

    use steve_store::views::{DecisionPage, Views};
    s.decisions()
        .resolve(
            &free.id,
            &Value::Null,
            steve_store::decision_repo::DecisionChange::Resolve,
            None,
        )
        .unwrap()
        .unwrap();
    s.write(|tx| -> Result<()> {
        steve_store::testkit::sqlite_writer(tx).execute(
            "UPDATE decisions SET resolved = 100 WHERE id IN (?, ?)",
            [&d.id, &free.id],
        )?;
        Ok(())
    })
    .unwrap();
    let mut expected = [d.id, free.id];
    expected.sort_unstable_by(|a, b| b.cmp(a));
    let mut query = DecisionPage {
        since: 0,
        before: None,
        limit: 1,
    };
    let (first, next) = s.read(|r| r.decision_views().settled(WS, &query)).unwrap();
    assert_eq!(first[0].id.as_str(), expected[0]);
    query.before = Some(next.unwrap());
    let (second, next) = s.read(|r| r.decision_views().settled(WS, &query)).unwrap();
    assert_eq!(second[0].id.as_str(), expected[1]);
    assert!(next.is_none());
}

#[test]
fn messages() {
    let t = with_steve();
    let s = &t.store;
    let ids: Vec<String> = (0..3)
        .map(|n| {
            std::thread::sleep(std::time::Duration::from_millis(2));
            let steve_meta = json!({"origin": "msg_origin"});
            s.messages()
                .add(
                    WS,
                    if n == 1 { "steve" } else { "me" },
                    &format!("m{n}"),
                    None,
                    if n == 1 { &steve_meta } else { &Value::Null },
                    "steve",
                )
                .unwrap()
        })
        .collect();
    assert_eq!(
        t.events.take(),
        ids.iter()
            .map(
                |id| steve_types::BusEvent::Domain(steve_types::DomainEvent::Work(
                    steve_types::WorkEvent::Message {
                        space: "steve".into(),
                        id: {
                            let value: String = id.clone();
                            steve_types::MessageId::from(value)
                        },
                        ws: steve_types::WorkspaceId::from(steve_store::WS)
                    }
                ))
            )
            .collect::<Vec<_>>()
    );
    let last2 = s.messages().list(WS, "steve", 2).unwrap();
    assert_eq!(
        last2.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["m1", "m2"],
        "newest N, oldest first"
    );
    assert_eq!(
        s.messages().last_of(WS, "steve").unwrap().unwrap().id,
        ids[1]
    );
    let m = s.messages().get(&ids[0]).unwrap().unwrap();
    assert_eq!(m.meta, Value::Null);
    s.messages()
        .patch_meta(&ids[0], &json!({"promoted": "ST-6"}))
        .unwrap();
    assert_eq!(
        s.messages().get(&ids[0]).unwrap().unwrap().meta,
        json!({"promoted": "ST-6"})
    );
    let id = s
        .messages()
        .add(WS, "steve", "x", Some("ST-1"), &json!({"k": 1}), "other")
        .unwrap();
    let m = s.messages().get(&id).unwrap().unwrap();
    assert_eq!(
        (m.space.as_str(), m.item_id.as_deref(), m.meta.clone()),
        ("other", Some("ST-1"), json!({"k": 1}))
    );
    assert_eq!(s.messages().list(WS, "steve", 200).unwrap().len(), 3);
}

#[test]
fn messages_written_in_the_same_millisecond_list_in_the_order_written() {
    let t = with_steve();
    let s = &t.store;
    let texts: Vec<String> = (0..200).map(|n| format!("m{n}")).collect();
    for text in &texts {
        s.messages()
            .add(WS, "me", text, None, &Value::Null, "steve")
            .unwrap();
    }
    let ms = s.messages().list(WS, "steve", 500).unwrap();
    assert_eq!(
        ms.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        texts
    );
    assert!(
        ms.windows(2).all(|w| w[0].created < w[1].created),
        "no two share a time"
    );
}

#[test]
fn readers_run_in_parallel_with_writes() {
    let t = with_steve();
    let s = t.store.clone();
    let ses = new_session(&s, None, "t");
    let writer = {
        let (s, id) = (s.clone(), ses.id.clone());
        std::thread::spawn(move || {
            for n in 0..300 {
                s.events().add(&id, "user", json!({"n": n})).unwrap();
            }
        })
    };
    let readers: Vec<_> = (0..6)
        .map(|_| {
            let (s, id) = (s.clone(), ses.id.clone());
            std::thread::spawn(move || {
                let mut last = 0;
                for _ in 0..100 {
                    let n = s.events().after(&id, 0, 5000).unwrap().len();
                    assert!(n >= last, "a reader never sees fewer rows than before");
                    last = n;
                }
            })
        })
        .collect();
    writer.join().unwrap();
    for r in readers {
        r.join().unwrap();
    }
    assert_eq!(s.events().after(&ses.id, 0, 5000).unwrap().len(), 300);
    // readers are read-only connections
    assert!(t.store.events().after(&ses.id, 0, 1).is_ok());
}

#[test]
fn item_deleted_hook_runs_in_the_delete_transaction() {
    let t = with_steve();
    let s = &t.store;
    let keep = new_item(s, WS, "keep");
    let gone = new_item(s, WS, "go");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (log, refuse) = (seen.clone(), keep.id.clone());
    assert!(s.on_item_deleted(move |tx, ws, id| {
        // the row is already gone inside the same transaction
        let n = usize::from(steve_store::ItemReads(tx).title(ws, id).unwrap().is_some());
        log.lock()
            .unwrap()
            .push((ws.to_string(), id.to_string(), n));
        if id == refuse {
            return Err("不许删".into());
        }
        Ok(())
    }));
    assert!(!s.on_item_deleted(|_, _, _| Ok(())));
    s.items().remove(&gone.id).unwrap();
    assert!(s.items().get(&gone.id).unwrap().is_none());
    // a refusing hook rolls the delete back
    let e = s.items().remove(&keep.id).unwrap_err();
    assert_eq!(e.to_string(), "不许删");
    assert!(s.items().get(&keep.id).unwrap().is_some());
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![
            (WS.to_string(), gone.id.clone(), 0),
            (WS.to_string(), keep.id.clone(), 0)
        ]
    );
}

#[tokio::test]
async fn maintenance_admission_is_persistent_and_waiters_resume_on_cancel() {
    let t = with_steve();
    let p = t.store.try_activity("mail_send").unwrap();
    t.store.maintenance_set(true).unwrap();
    assert!(t.store.try_activity("mail_send").is_none());
    assert_eq!(t.store.activities()["mail_send"], 1);
    let reopened = Store::open(t.dir.path().join("steve.sqlite3"), FnPublisher(|_| {})).unwrap();
    assert!(reopened.maintenance());
    assert!(reopened.try_activity("flow").is_none());
    drop(p);
    assert!(t.store.activities().is_empty());
    let s = t.store.clone();
    let waiter = tokio::spawn(async move { s.activity("thread_answer").await });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());
    t.store.maintenance_set(false).unwrap();
    let p = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(t.store.activities()["thread_answer"], 1);
    drop(p);
    assert!(t.store.activities().is_empty());
}

#[tokio::test]
async fn maintenance_allows_nested_work_only_in_an_already_admitted_task() {
    let t = with_steve();
    let p = t.store.try_activity("flow").unwrap();
    t.store
        .admitted(async {
            t.store.maintenance_set(true).unwrap();
            let nested = t
                .store
                .try_activity("mail_send")
                .expect("admitted flow may finish its mail node");
            let unrelated = t.store.clone();
            assert!(
                tokio::spawn(async move { unrelated.try_activity("mail_send").is_none() })
                    .await
                    .unwrap()
            );
            drop(nested);
        })
        .await;
    drop(p);
    assert!(t.store.activities().is_empty());
    assert!(t.store.try_activity("mail_send").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admitted_blocking_workers_can_finish_nested_async_work() {
    let t = with_steve();
    let permit = t.store.try_activity("steve").unwrap();
    t.store.maintenance_set(true).unwrap();
    let store = t.store.clone();
    tokio::task::spawn_blocking(move || {
        store.admitted_sync(|| {
            tokio::runtime::Handle::current().block_on(async {
                let nested = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    store.activity("model"),
                )
                .await
                .expect("an admitted blocking worker can finish its model call");
                let unrelated = store.clone();
                assert!(
                    tokio::spawn(async move { unrelated.try_activity("model").is_none() })
                        .await
                        .unwrap(),
                    "a newly spawned task does not inherit the permit"
                );
                drop(nested);
            });
        });
        assert!(store.try_activity("model").is_none(), "scope was restored");
    })
    .await
    .unwrap();
    assert!(
        !t.store.maintenance_seal(),
        "the parent still owns its permit"
    );
    drop(permit);
    assert!(t.store.maintenance_seal());
}

#[tokio::test]
async fn sealed_drain_refuses_late_running_tokens_until_explicit_cancel() {
    let t = with_steve();
    assert!(
        !t.store.maintenance_seal(),
        "normal operation cannot be sealed"
    );
    t.store.maintenance_set(true).unwrap();
    let existing = t
        .store
        .continuing_activity("mcp_existing_turn", || true)
        .unwrap();
    assert!(
        !t.store.maintenance_seal(),
        "an admitted in-flight RPC must finish first"
    );
    drop(existing);
    assert!(t.store.maintenance_seal());
    // The session database may still say running. Sealing takes precedence over that stale fact.
    assert!(
        t.store
            .continuing_activity("mcp_existing_turn", || true)
            .is_none()
    );
    assert!(t.store.try_activity("mail_send").is_none());
    t.store
        .admitted(async {
            assert!(t.store.try_activity("nested_after_ready").is_none());
        })
        .await;
    t.store.maintenance_set(true).unwrap();
    assert!(
        t.store
            .continuing_activity("retried_post", || true)
            .is_none()
    );
    t.store.maintenance_set(false).unwrap();
    assert!(t.store.try_activity("mail_send").is_some());
    t.store.maintenance_set(true).unwrap();
    assert!(t.store.continuing_activity("new_drain", || true).is_some());
}

#[test]
fn records_and_annotations_drafts_one_send_per_key_and_removal() {
    let t = with_steve();
    let s = &t.store;
    let a = new_item(s, WS, "a");
    s.artifacts()
        .add_as(&a.id, "file", "截图", Some("/tmp/shots"), Some("record"))
        .unwrap();
    s.artifacts()
        .add_as(&a.id, "document", "方案", Some("docs/a.md"), Some("result"))
        .unwrap();
    let arts = s.artifacts().list(&a.id).unwrap();
    assert_eq!(
        s.artifacts().roles(&a.id).unwrap(),
        [
            (arts[0].id.clone(), "record".to_string()),
            (arts[1].id.clone(), "result".to_string())
        ],
        "what the agent said"
    );
    s.artifacts()
        .add_as(&a.id, "file", "x", None, Some("other"))
        .unwrap();
    assert_eq!(
        s.artifacts().roles(&a.id).unwrap().len(),
        2,
        "only known roles"
    );

    let n = s.annotations();
    let region = json!({"type": "region", "x": 0.1, "y": 0.2, "w": 0.3, "h": 0.4});
    let one = n.add(&a.id, &arts[1].id, "", &region, "改一下").unwrap();
    let two = n
        .add(
            &a.id,
            &arts[0].id,
            "a.png",
            &json!({"type": "file"}),
            "偏暗",
        )
        .unwrap();
    assert_eq!((one.status.as_str(), one.anchor.clone()), ("draft", region));
    assert_eq!(
        n.edit(&a.id, &one.id, "改成这样").unwrap().unwrap().note,
        "改成这样"
    );
    assert!(
        n.edit("other", &one.id, "x").unwrap().is_none(),
        "scoped to the item"
    );

    let ids = vec![one.id.clone(), two.id.clone()];
    let c = n.claim(&a.id, &ids, "k1").unwrap();
    assert_eq!((c.again, c.taken.len()), (false, 2));
    assert!(
        n.edit(&a.id, &one.id, "x").unwrap().is_none(),
        "a draft being sent is not edited"
    );
    assert!(!n.remove(&a.id, &one.id).unwrap());
    // the same send again takes nothing new; another send finds nothing left
    let again = n.claim(&a.id, &ids, "k1").unwrap();
    assert_eq!((again.again, again.taken.len()), (true, 2));
    assert!(n.claim(&a.id, &ids, "k2").unwrap().taken.is_empty());

    // a failed send gives the drafts back
    n.settle(&a.id, "k1", false, None).unwrap();
    assert!(
        n.list(&a.id)
            .unwrap()
            .iter()
            .all(|x| x.status == "draft" && x.send_key.is_none())
    );
    let c = n.claim(&a.id, &ids, "k3").unwrap();
    assert_eq!(c.taken.len(), 2);
    n.settle(&a.id, "k3", true, Some(7)).unwrap();
    let l = n.list(&a.id).unwrap();
    assert!(
        l.iter()
            .all(|x| x.status == "sent" && x.timeline_id == Some(7) && x.sent.is_some())
    );
    assert!(!n.remove(&a.id, &two.id).unwrap(), "what was sent stays");

    s.items().remove(&a.id).unwrap();
    assert!(n.list(&a.id).unwrap().is_empty());
    assert!(s.artifacts().roles(&a.id).unwrap().is_empty());
}

#[test]
fn expiring_an_unapplied_answer_preserves_a_recorded_choice() {
    let t = with_steve();
    let s = &t.store;
    let nd = NewDecision {
        workspace_id: WS.into(),
        kind: "approve".into(),
        subject_type: "tool_call".into(),
        subject_id: "p1".into(),
        question: "Allow?".into(),
        requested_by: "steve".into(),
        ..Default::default()
    };
    s.write::<_, StoreError>(|tx| {
        use steve_store::decision_repo::{DecisionChange, choice_receipt, expire_unapplied};

        let open = DecisionRows(tx).open(&nd)?;
        let answered = DecisionRows(tx).open(&nd)?;
        let answer = json!({"optionId": "allow_once"});
        DecisionRows(tx).record_choice(&answered, "owner", "allow_once", "")?;
        assert!(DecisionRows(tx).apply(&answered, DecisionChange::Resolve, &answer, None)?);
        let expired = json!({"expired": true});
        assert!(expire_unapplied(tx, &open.id, &expired)?);
        assert!(!expire_unapplied(tx, &open.id, &expired)?);
        assert!(!expire_unapplied(tx, &answered.id, &expired)?);
        let answered = DecisionRows(tx).get(&answered.id)?.unwrap();
        assert_eq!(answered.status, steve_types::DecisionStatus::Resolved);
        assert_eq!(answered.result, answer);
        assert!(choice_receipt(tx, &answered.id, answered.revision)?.is_some());
        Ok(())
    })
    .unwrap();
}

#[test]
fn decision_revisions_reject_stale_transitions() {
    use steve_store::decision_repo::{DecisionChange, choice_receipt};

    let t = with_steve();
    let s = &t.store;
    let spec = NewDecision {
        workspace_id: WS.into(),
        kind: "confirm".into(),
        subject_type: "test".into(),
        requested_by: "steve".into(),
        ..Default::default()
    };
    s.write::<_, StoreError>(|w| {
        for sequence in 0..1_000 {
            let mut cards = DecisionRows(w);
            let open = cards.open(&spec)?;
            let terminal = match sequence % 4 {
                0 => DecisionChange::Resolve,
                1 => DecisionChange::Dismiss,
                2 => DecisionChange::Expire,
                _ => DecisionChange::Supersede,
            };
            assert!(cards.apply(&open, terminal, &Value::Null, None)?);
            assert!(!cards.apply(&open, DecisionChange::Expire, &Value::Null, None)?);
            let settled = cards.get(&open.id)?.unwrap();
            assert_ne!(settled.status, steve_types::DecisionStatus::Open);

            if terminal == DecisionChange::Resolve {
                cards.record_choice(&settled, "owner", "yes", "")?;
            }
            let can_reopen = matches!(terminal, DecisionChange::Resolve | DecisionChange::Dismiss);
            assert_eq!(
                cards.apply(&settled, DecisionChange::Reopen, &Value::Null, None)?,
                can_reopen,
            );
            if can_reopen {
                assert!(!cards.apply(&open, DecisionChange::Supersede, &Value::Null, None)?);
                let reopened = cards.get(&open.id)?.unwrap();
                assert_eq!(
                    (reopened.status.as_str(), reopened.revision),
                    ("open", open.revision + 1)
                );
            }
            assert_eq!(
                choice_receipt(w, &open.id, open.revision)?.is_some(),
                terminal == DecisionChange::Resolve,
            );
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn replaying_a_decision_creation_keeps_its_original_state() {
    use steve_store::decision_repo::DecisionChange;
    let t = with_steve();
    let mut spec = NewDecision {
        workspace_id: WS.into(),
        kind: "approve".into(),
        subject_type: "tool_call".into(),
        subject_id: "request-1".into(),
        question_template: None,
        source: Some(DecisionSource::Permission {
            node: "node-1".into(),
            attempt: "attempt-1".into(),
        }),
        ..Default::default()
    };
    t.store
        .write::<_, StoreError>(|w| {
            let mut rows = DecisionRows(w);
            let (first, opened) = rows.open_in(&spec)?;
            assert!(opened);
            assert!(rows.apply(
                &first,
                DecisionChange::Resolve,
                &json!({"choice":"yes"}),
                None
            )?);
            let (replay, opened) = rows.open_in(&spec)?;
            assert!(!opened);
            assert_eq!(replay.id, first.id);
            assert_eq!(replay.status, steve_types::DecisionStatus::Resolved);
            spec.source = Some(DecisionSource::Permission {
                node: "node-1".into(),
                attempt: "attempt-2".into(),
            });
            let (next, opened) = rows.open_in(&spec)?;
            assert!(opened);
            assert_ne!(first.id, next.id);
            Ok(())
        })
        .unwrap();
    assert_eq!(t.events.take().len(), 3);
}

#[test]
fn has_task_no_matches_only_workspace_tasks() {
    let t = with_steve();
    let s = &t.store;
    let task_item = new_item(s, WS, "task one");
    let chat_item = s
        .items()
        .create(
            WS,
            &NewItem {
                title: "chat thread".into(),
                goal: "chat".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: Some("chat".into()),
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
                requested_by: Some("usr_dev".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(chat_item.no, 0);

    s.read(|r| {
        let mut reads = steve_store::ItemReads(r);
        assert!(reads.has_task_no(WS, task_item.no).unwrap());
        assert!(!reads.has_task_no(WS, task_item.no + 999).unwrap());
        assert!(!reads.has_task_no("other-ws", task_item.no).unwrap());
        assert!(!reads.has_task_no(WS, 0).unwrap());
        Ok::<_, StoreError>(())
    })
    .unwrap();
}

#[test]
fn item_source_typing_strict_row_and_isolated_view_reads() {
    let t = with_steve();
    let s = &t.store;
    let tags = common::task_tags(s, WS);

    let proposal = s
        .items()
        .create(
            WS,
            &NewItem {
                tags: tags.clone(),
                title: "chat proposal".into(),
                goal: "propose".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: Some((
                    "对话里别人的提议".into(),
                    steve_types::ItemSourceKind::ChatProposal,
                )),
                parent: None,
                requested_by: Some("usr_dev".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(proposal.source.1, steve_types::ItemSourceKind::ChatProposal);

    let retired = s.items().create(
        WS,
        &NewItem {
            tags: tags.clone(),
            title: "retired workflow".into(),
            goal: "g".into(),
            bot_id: "steve".into(),
            project_id: None,
            kind: None,
            phase: None,
            source: Some(("Workflow".into(), steve_types::ItemSourceKind::Workflow)),
            parent: None,
            requested_by: Some("usr_dev".into()),
            title_fallback: false,
            origin: steve_types::ItemOrigin::Requested {
                by: steve_types::RequestedBy::Member {
                    id: "usr_dev".into(),
                },
            },
        },
    );
    assert!(matches!(
        retired,
        Err(StoreError::InvalidItemSource(ItemSourceError::RetiredKind { ref code }))
            if code == "workflow"
    ));

    let valid = new_item(s, WS, "valid item");
    let bad_unknown = new_item(s, WS, "bad unknown item");
    let bad_json = new_item(s, WS, "bad json item");

    steve_store::testkit::hub::views::set_item_source_json(
        s,
        &bad_unknown.id,
        r#"["Unknown","mystery"]"#,
    )
    .unwrap();
    steve_store::testkit::hub::views::set_item_source_json(s, &bad_json.id, "not-json").unwrap();

    // Direct Item::from_row must fail strictly instead of falling back to "chat".
    assert!(matches!(
        s.items().get(&bad_unknown.id),
        Err(StoreError::InvalidItemSource(ItemSourceError::UnknownKind { ref code }))
            if code == "mystery"
    ));
    assert!(matches!(
        s.items().get(&bad_json.id),
        Err(StoreError::InvalidItemSource(
            ItemSourceError::InvalidJson { .. }
        ))
    ));

    // Direct strict ItemViews::of still rejects corrupt rows.
    assert!(matches!(
        s.read(|r| r.item_views().of(WS, std::slice::from_ref(&bad_json.id))),
        Err(StoreError::InvalidItemSource(
            ItemSourceError::InvalidJson { .. }
        ))
    ));

    // Isolated reads keep every valid row and surface each bad row in `skipped`.
    let hot_batch = s.read(|r| r.item_views().hot_isolated()).unwrap();
    assert!(hot_batch.views.iter().any(|v| v.id.as_str() == valid.id));
    assert!(hot_batch.views.iter().any(|v| v.id.as_str() == proposal.id));
    assert!(
        !hot_batch
            .views
            .iter()
            .any(|v| v.id.as_str() == bad_unknown.id)
    );
    assert!(!hot_batch.views.iter().any(|v| v.id.as_str() == bad_json.id));
    assert_eq!(hot_batch.skipped.len(), 2);
    let mut reasons: std::collections::HashMap<String, &'static str> = hot_batch
        .skipped
        .iter()
        .map(|row| (row.id.clone(), row.error.reason_code()))
        .collect();
    assert_eq!(reasons.remove(&bad_unknown.id), Some("unknown_source_kind"));
    assert_eq!(reasons.remove(&bad_json.id), Some("invalid_source_json"));

    let of_batch = s
        .read(|r| {
            r.item_views()
                .of_isolated(WS, &[valid.id.clone(), bad_unknown.id.clone()])
        })
        .unwrap();
    assert_eq!(of_batch.views.len(), 1);
    assert_eq!(of_batch.views[0].id.as_str(), valid.id);
    assert_eq!(of_batch.skipped.len(), 1);
    assert_eq!(of_batch.skipped[0].id, bad_unknown.id);
    assert_eq!(
        of_batch.skipped[0].error.reason_code(),
        "unknown_source_kind"
    );
}

#[test]
fn deps_preserve_non_manual_source_when_reason_is_empty() {
    let t = with_steve();
    let s = &t.store;
    let a = new_item(s, WS, "任务 A");
    let b = new_item(s, WS, "任务 B");
    let c = new_item(s, WS, "任务 C");
    let d = new_item(s, WS, "任务 D");

    // 1. `add_with_meta`: manual + empty reason -> re-adding with empty reason and `structured` updates source.
    assert!(s.deps().add_with_meta(&a.id, &b.id, "", "manual").unwrap());
    assert!(
        !s.deps()
            .add_with_meta(&a.id, &b.id, "", "structured")
            .unwrap()
    );
    let links_a = s.deps().of(&a.id).unwrap();
    assert_eq!(links_a, vec![b.id.clone()]);
    let (reason, source): (String, String) = s
        .fixture_read(|conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT reason, source FROM item_deps WHERE item_id = ?1 AND dep_id = ?2",
                [&a.id, &b.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(reason, "");
    assert_eq!(source, "structured");

    // 2. `add_checked_with_meta`: manual + non-empty reason -> re-adding with `("", "structured")`
    //    upgrades `source` to `"structured"` while keeping existing non-empty `reason`.
    assert!(
        s.deps()
            .add_checked_with_meta(&c.id, &d.id, "manual why", "manual")
            .unwrap()
    );
    assert!(
        !s.deps()
            .add_checked_with_meta(&c.id, &d.id, "", "structured")
            .unwrap()
    );
    let (reason, source): (String, String) = s
        .fixture_read(|conn| {
            Ok::<_, StoreError>(conn.query_row(
                "SELECT reason, source FROM item_deps WHERE item_id = ?1 AND dep_id = ?2",
                [&c.id, &d.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(reason, "manual why");
    assert_eq!(source, "structured");
}
