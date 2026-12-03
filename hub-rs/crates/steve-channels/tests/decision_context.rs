//! Decision-card message context (`GET /chan-messages/:id/context`) and anchored conversation
//! record jumps (`GET /conversations/:space/record?around=&after=&after_id=`) (#917).
//! Synthetic fixtures only.

#[path = "support/digest_env.rs"]
mod digest_env;
use digest_env::TestEnv;
use std::sync::Arc;

use axum::Router;
use serde_json::{Value, json};
use steve_channels::conv_record::{self, RecordQuery};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::{Channels, Inbound, SpaceKind, api};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::Clock;
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, WS, call, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::base::Viewer;
use tempfile::TempDir;

const CHAT: &str = "oc_0000ctx0001";
const CHAT_B: &str = "oc_0000ctx0002";

struct H {
    env: TestEnv,
    _keys: TempDir,
    ch: Channels,
    api: Router,
    con: String,
    fake: Arc<FakeChannel>,
}

fn setup() -> H {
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
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), Some(ME)).expect("connection");
    fake.space(
        CHAT,
        "方案讨论群",
        SpaceKind::Group,
        false,
        &[("ualice", "林知远"), ("ubob", "陈宁")],
    );
    fake.space(
        CHAT_B,
        "另一个私密群",
        SpaceKind::Group,
        false,
        &[("ualice", "林知远"), ("ubob", "陈宁")],
    );
    H {
        env,
        _keys: keys,
        ch,
        api,
        con,
        fake,
    }
}

impl H {
    async fn push(&self, ext_id: &str, sender: &str, text: &str) -> Inbound {
        self.push_in(CHAT, ext_id, sender, text).await
    }

    async fn push_in(&self, chat: &str, ext_id: &str, sender: &str, text: &str) -> Inbound {
        self.env.clock.advance(1_000);
        let mut msg = FakeChannel::message(chat, ext_id, sender, text);
        msg.created = self.env.clock.now();
        self.ch
            .on_inbound(WS, &self.con, msg)
            .await
            .expect("inbound")
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.get_as(WS, ME, path).await
    }

    async fn get_as(&self, ws: &str, user: &str, path: &str) -> (u16, Value) {
        call(&self.api, Some(&caller(ws, user)), "GET", path, None).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn inbound_context_returns_full_untruncated_original_and_preceding_messages() {
    let h = setup();
    let _m0 = h.push("m0", "ubob", "第一条早期背景消息").await;
    let m1 = h
        .push("m1", "ubob", "第二条前置消息：版本范围已确认。")
        .await;
    let m2 = h
        .push("m2", "ualice", "第三条前置消息：周四下午大家都有空。")
        .await;
    let m3 = h
        .push("m3", "ubob", "第四条前置消息：我把清单贴下面。")
        .await;

    // Deliberately much longer than decide::EXCERPT_LINE_MAX (80 chars), with multiple paragraphs.
    let long_original = "各位好，周四下午三点评审前需要确认以下四件事：\n\
        1. 灰度放量窗口是否保留在周五上午十点，回滚预案和演练记录由值班同学统一汇总；\n\
        2. 监控告警阈值从 2% 收紧到 1%，避免核心接口尾部延迟抖动在放量阶段被漏报；\n\
        3. 客户侧变更通知草稿需要在今天下班前定稿，请主人确认是否可以按这个口径统一回复大家；\n\
        4. 测试环境的压测报告已补充到评审文档，峰值 QPS 达到线上日常的三倍且连接池水位平稳。";
    assert!(long_original.chars().count() > steve_channels::decide::EXCERPT_LINE_MAX * 2);

    let target = h.push("m4", "ualice", long_original).await;

    let (status, ctx) = h
        .get(&format!("/chan-messages/{}/context", target.message_id))
        .await;
    assert_eq!(status, 200, "inbound context must succeed: {ctx}");
    assert_eq!(ctx["direction"], json!("in"));
    assert_eq!(ctx["space"]["id"], json!(target.space_id));
    assert_eq!(ctx["space"]["name"], json!("方案讨论群"));
    assert_eq!(ctx["reply_to"]["id"], json!(target.message_id));
    assert_eq!(ctx["reply_to"]["sender"], json!("林知远"));
    assert_eq!(
        ctx["reply_to"]["text"],
        json!(long_original),
        "full original message must preserve every character and newline without truncation"
    );

    let before = ctx["before"].as_array().expect("before array");
    assert_eq!(before.len(), 3, "three preceding messages before target");
    let before_ids: Vec<&str> = before
        .iter()
        .map(|b| b["id"].as_str().expect("before id"))
        .collect();
    assert_eq!(
        before_ids,
        vec![
            m1.message_id.as_str(),
            m2.message_id.as_str(),
            m3.message_id.as_str(),
        ],
        "preceding messages must stay oldest-first"
    );
    assert_eq!(before[0]["text"], json!("第二条前置消息：版本范围已确认。"));
    assert_eq!(before[2]["text"], json!("第四条前置消息：我把清单贴下面。"));
    assert_eq!(
        ctx["text"],
        Value::Null,
        "inbound subject has no outbound draft body"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn record_around_returns_centered_context_window_and_newer_cursor() {
    let h = setup();
    let mut ids = Vec::new();
    let mut space_id = String::new();
    for i in 0..25 {
        let sender = if i % 2 == 0 { "ualice" } else { "ubob" };
        let res = h
            .push(
                &format!("ext_{i:02}"),
                sender,
                &format!("第 {i:02} 条讨论消息"),
            )
            .await;
        space_id = res.space_id;
        ids.push(res.message_id);
    }

    let viewer = Viewer::bare(WS, ME);
    let conv = format!("chan:{space_id}");

    // Jump to message index 10 with a 7-message window (3 before + target + 3 after).
    let around = conv_record::record(
        h.env.store(),
        WS,
        &viewer,
        &conv,
        &RecordQuery {
            around: Some(ids[10].clone()),
            limit: Some(7),
            ..Default::default()
        },
    )
    .expect("around query");

    assert_eq!(around["around_found"], json!(true));
    assert_eq!(around["has_more"], json!(true));
    assert_eq!(around["has_newer"], json!(true));
    let slice_ids: Vec<&str> = around["records"]
        .as_array()
        .expect("records")
        .iter()
        .map(|r| r["id"].as_str().expect("id"))
        .collect();
    let expected: Vec<&str> = ids[7..=13].iter().map(String::as_str).collect();
    assert_eq!(
        slice_ids, expected,
        "centered oldest-first slice around index 10"
    );
    assert_eq!(around["next"]["before_id"], json!(ids[7]));
    assert_eq!(around["newer"]["after_id"], json!(ids[13]));

    // Page forward using the `newer` cursor.
    let newer_page = conv_record::record(
        h.env.store(),
        WS,
        &viewer,
        &conv,
        &RecordQuery {
            after: around["newer"]["after"].as_i64(),
            after_id: around["newer"]["after_id"].as_str().map(String::from),
            limit: Some(5),
            ..Default::default()
        },
    )
    .expect("after query");
    let newer_ids: Vec<&str> = newer_page["records"]
        .as_array()
        .expect("records")
        .iter()
        .map(|r| r["id"].as_str().expect("id"))
        .collect();
    let expected_newer: Vec<&str> = ids[14..=18].iter().map(String::as_str).collect();
    assert_eq!(newer_ids, expected_newer);
    assert_eq!(newer_page["has_newer"], json!(true));

    // Missing target falls back cleanly to latest messages with around_found = false.
    let miss = conv_record::record(
        h.env.store(),
        WS,
        &viewer,
        &conv,
        &RecordQuery {
            around: Some("cm_does_not_exist".into()),
            limit: Some(5),
            ..Default::default()
        },
    )
    .expect("missing around falls back");
    assert_eq!(miss["around_found"], json!(false));
    assert_eq!(miss["around_reason"], json!("missing"));
    assert_eq!(miss["has_newer"], json!(false));
    assert_eq!(miss["newer"], Value::Null);
    let miss_ids: Vec<&str> = miss["records"]
        .as_array()
        .expect("records")
        .iter()
        .map(|r| r["id"].as_str().expect("id"))
        .collect();
    let expected_latest: Vec<&str> = ids[20..25].iter().map(String::as_str).collect();
    assert_eq!(miss_ids, expected_latest);

    // Invalid cursor combinations are deterministically rejected.
    for bad in [
        RecordQuery {
            around: Some("   ".into()),
            ..Default::default()
        },
        RecordQuery {
            around: Some(ids[10].clone()),
            before: Some(1),
            before_id: Some(ids[9].clone()),
            ..Default::default()
        },
        RecordQuery {
            before: Some(1),
            before_id: Some(ids[9].clone()),
            after: Some(2),
            after_id: Some(ids[11].clone()),
            ..Default::default()
        },
        RecordQuery {
            after: Some(1),
            ..Default::default()
        },
    ] {
        assert!(
            conv_record::record(h.env.store(), WS, &viewer, &conv, &bad).is_err(),
            "invalid query must fail: {bad:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn purged_anchor_falls_back_to_latest_with_purged_reason() {
    let h = setup();
    let mut ids = Vec::new();
    let mut space_id = String::new();
    let mut purge_cutoff = 0;
    for i in 0..10 {
        let res = h
            .push(
                &format!("p_{i:02}"),
                "ualice",
                &format!("保留期消息 {i:02}"),
            )
            .await;
        if i == 2 {
            purge_cutoff = h.env.clock.now() + 1;
        }
        space_id = res.space_id;
        ids.push(res.message_id);
    }

    let now = h.env.clock.now() + 10_000;
    let purged_count = h
        .env
        .store()
        .write(|w| {
            steve_store::channel_message_repo::retention::purge_before(w, WS, purge_cutoff, now, 50)
        })
        .expect("purge_before");
    assert_eq!(purged_count, 3, "messages 0..=2 should be purged");

    let viewer = Viewer::bare(WS, ME);
    let conv = format!("chan:{space_id}");
    let res = conv_record::record(
        h.env.store(),
        WS,
        &viewer,
        &conv,
        &RecordQuery {
            around: Some(ids[2].clone()),
            limit: Some(4),
            ..Default::default()
        },
    )
    .expect("purged anchor falls back to latest");

    assert_eq!(res["around_found"], json!(false));
    assert_eq!(res["around_reason"], json!("purged"));
    assert_eq!(res["has_newer"], json!(false));
    assert_eq!(res["newer"], Value::Null);
    let returned_ids: Vec<&str> = res["records"]
        .as_array()
        .expect("records")
        .iter()
        .map(|r| r["id"].as_str().expect("id"))
        .collect();
    let expected_latest: Vec<&str> = ids[6..10].iter().map(String::as_str).collect();
    assert_eq!(returned_ids, expected_latest);
}

#[tokio::test(flavor = "multi_thread")]
async fn context_and_record_around_enforce_workspace_member_and_space_isolation() {
    let h = setup();
    let msg_a1 = h.push_in(CHAT, "iso_a1", "ualice", "空间 A 第一条").await;
    let msg_a2 = h.push_in(CHAT, "iso_a2", "ubob", "空间 A 第二条").await;
    let msg_b = h
        .push_in(CHAT_B, "iso_b1", "ualice", "空间 B 内部机密内容")
        .await;
    assert_ne!(msg_a1.space_id, msg_b.space_id);

    // Create a second isolated workspace `ws_other` with an outsider user who is NOT a member of `WS`.
    const OUTSIDER: &str = "usr_outsider";
    h.env
        .store()
        .write(|w| {
            steve_store::Workspaces(w).insert("ws_other", "Other WS", 1)?;
            steve_store::UserRows(w)
                .insert(OUTSIDER, "ws_other", "outsider", "Outsider", "owner", 1)?;
            steve_store::Members::new(w).add("ws_other", OUTSIDER, "owner", 1)
        })
        .expect("seed second workspace");

    // 1. Cross-workspace GET /chan-messages/{id}/context returns the exact same 404 body as a
    //    nonexistent id (no cross-workspace existence oracle).
    let (st_missing, body_missing) = h
        .get_as(
            "ws_other",
            OUTSIDER,
            "/chan-messages/cm_does_not_exist/context",
        )
        .await;
    let (st_cross_ws, body_cross_ws) = h
        .get_as(
            "ws_other",
            OUTSIDER,
            &format!("/chan-messages/{}/context", msg_a1.message_id),
        )
        .await;
    assert_eq!(st_missing, 404);
    assert_eq!(st_cross_ws, 404);
    assert_eq!(
        body_cross_ws, body_missing,
        "cross-workspace message id must be indistinguishable from a nonexistent id"
    );

    // 2. Non-member caller on the target workspace gets the same 404 on /context and Err on record?around=.
    let (st_non_member, body_non_member) = h
        .get_as(
            WS,
            OUTSIDER,
            &format!("/chan-messages/{}/context", msg_a1.message_id),
        )
        .await;
    assert_eq!(st_non_member, 404);
    assert_eq!(body_non_member, body_missing);

    let conv_a = format!("chan:{}", msg_a1.space_id);
    assert!(
        conv_record::record(
            h.env.store(),
            WS,
            &Viewer::bare(WS, OUTSIDER),
            &conv_a,
            &RecordQuery {
                around: Some(msg_a1.message_id.clone()),
                ..Default::default()
            },
        )
        .is_err(),
        "non-member must not read around records"
    );
    assert!(
        conv_record::record(
            h.env.store(),
            "ws_other",
            &Viewer::bare("ws_other", OUTSIDER),
            &conv_a,
            &RecordQuery {
                around: Some(msg_a1.message_id.clone()),
                ..Default::default()
            },
        )
        .is_err(),
        "other workspace must not read space A around records"
    );

    // 3. Cross-space around query within the same workspace must fall back to Space A's latest
    //    messages without leaking Space B's message.
    let cross_space = conv_record::record(
        h.env.store(),
        WS,
        &Viewer::bare(WS, ME),
        &conv_a,
        &RecordQuery {
            around: Some(msg_b.message_id.clone()),
            ..Default::default()
        },
    )
    .expect("cross-space around falls back cleanly");
    assert_eq!(cross_space["around_found"], json!(false));
    assert_eq!(cross_space["around_reason"], json!("missing"));
    let ids: Vec<&str> = cross_space["records"]
        .as_array()
        .expect("records")
        .iter()
        .map(|r| r["id"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids,
        vec![msg_a1.message_id.as_str(), msg_a2.message_id.as_str()]
    );
    assert!(
        !cross_space.to_string().contains("空间 B 内部机密内容"),
        "space B content must never appear in space A fallback"
    );
    let _ = &h.fake;
}
