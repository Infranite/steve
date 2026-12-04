//! Scripted gateway + outbox timeline tests for own-account `/a` command send latency,
//! disclosure checking state, approved draft undo countdown, and owner-private self chats.

#[path = "support/digest_env.rs"]
mod digest_env;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use digest_env::TestEnv;
use serde_json::{Value, json};
use steve_channel_api::ExternalBoundary;
use steve_channels::compose::H_SAFETY;
use steve_channels::conversations::{self, Thread, Turn};
use steve_channels::deliver::Delivered;
use steve_channels::disclosure::Disclosure;
use steve_channels::fake::channel::FakeChannel;
use steve_channels::outbound::{OutLink, Outbox, SEND_DELAY_MS};
use steve_channels::respond::SUBJECT_MESSAGE;
use steve_channels::{Channels, Inbound, InboundMessage, Replies, SpaceKind, conv_record, spaces};
use steve_flow::ports::{Core, ItemRequest};
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::Clock;
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::gateway::{Gateway, GatewayError, GatewayOut, Tier, TimeoutPhase};
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::base::Viewer;
use steve_store::channel_spaces::v2::{SpaceV2MetaUpdate, update_meta};
use steve_store::testkit::channels::seed;
use steve_store::testkit::channels::seed::people::Bot;
use tempfile::TempDir;
use tokio::sync::Notify;

const COMPOSE_REPLY: &str = r#"{"outcome":"reply","text":"今天下午 2 点有周会。","needs_approval":false,"why":"直接回答日程"}"#;
const DISCLOSURE_PASS: &str = r#"{"verdict":"pass","spans":[]}"#;

enum ScriptedAction {
    Immediate(Result<GatewayOut, GatewayError>),
    Paused {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        outcome: Result<GatewayOut, GatewayError>,
    },
}

struct ScriptedDisclosureGateway {
    calls: AtomicUsize,
    actions: Mutex<VecDeque<ScriptedAction>>,
}

impl ScriptedDisclosureGateway {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            actions: Mutex::new(VecDeque::new()),
        })
    }

    fn push(&self, action: ScriptedAction) {
        self.actions.lock().unwrap().push_back(action);
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn ok_out(text: &str) -> GatewayOut {
    GatewayOut {
        text: text.into(),
        model: "claude-haiku-5-5".into(),
        ..Default::default()
    }
}

#[async_trait]
impl Gateway for ScriptedDisclosureGateway {
    async fn run(
        &self,
        _tier: Tier,
        _prompt: &str,
        _timeout: Duration,
    ) -> Result<GatewayOut, GatewayError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let action = self.actions.lock().unwrap().pop_front();
        match action {
            Some(ScriptedAction::Immediate(res)) => res,
            Some(ScriptedAction::Paused {
                entered,
                release,
                outcome,
            }) => {
                entered.notify_one();
                release.notified().await;
                outcome
            }
            None => Ok(ok_out(DISCLOSURE_PASS)),
        }
    }
}

struct FakeThread {
    store: steve_store::Store,
    turns: Mutex<Vec<(String, Turn)>>,
}

impl Thread for FakeThread {
    fn say(&self, ws: &str, turn: Turn) -> Result<String, String> {
        let id = self
            .store
            .messages()
            .add(ws, "me", &turn.text, None, &turn.meta, &turn.space)
            .map_err(|e| e.to_string())?;
        self.turns.lock().unwrap().push((id.clone(), turn));
        Ok(id)
    }
}

struct NoopCore;

#[async_trait]
impl Core for NoopCore {
    async fn create_item(&self, _req: ItemRequest) -> Result<String, String> {
        Ok("ST-1".into())
    }
    async fn pause_item(&self, _ws: &str, _item_id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume_item(&self, _ws: &str, _item_id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn post_steve_message(&self, _ws: &str, _text: &str, _meta: Value) -> Result<(), String> {
        Ok(())
    }
    async fn digest_text(&self, _ws: &str) -> Result<String, String> {
        Ok(String::new())
    }
}

struct H {
    env: TestEnv,
    _keys: TempDir,
    ch: Channels,
    fake: Arc<FakeChannel>,
    outbox: Arc<Outbox>,
    thread: Arc<FakeThread>,
    disclosure_gw: Arc<ScriptedDisclosureGateway>,
    me: String,
    _bot: String,
}

async fn setup() -> H {
    let core = Arc::new(NoopCore);
    let flow_setup = FlowSetup::new(core);
    let disclosure = Disclosure::new();
    let link = OutLink::new();
    let (reg_disclosure, reg_link) = (disclosure.clone(), link.clone());
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
        r.outbound_check(Box::new(reg_disclosure.clone()));
        r.decision(SUBJECT_MESSAGE, reg_link.handler());
        steve_channels::space_decisions::register(r);
    });
    let disclosure_gw = ScriptedDisclosureGateway::new();
    disclosure.bind(env.store().clone(), disclosure_gw.clone());
    link.bind_clock(env.clock.clone());
    seed::people::bots(env.store(), &[Bot::default()]).unwrap();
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
    .usage(Arc::new(steve_channels::usage::ChannelUsage))
    .build();
    let outbox = Arc::new(Outbox::new(link));
    let replies = Arc::new(Replies::new().outbound(outbox.clone()));
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let thread = Arc::new(FakeThread {
        store: env.store().clone(),
        turns: Mutex::new(vec![]),
    });
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow.clone()))
        .adapter(fake.clone())
        .responder(replies)
        .flow(flow)
        .reactor(outbox.clone())
        .thread(thread.clone())
        .build();
    let (me, _) =
        FakeChannel::seed_connection(env.store(), &caller(WS, ME), Some("upx")).expect("me");
    let (bot, _) =
        FakeChannel::seed_bot_connection(env.store(), &caller(WS, ME), "uoncall", "值班小运")
            .expect("bot");
    seed::connections::link_personal_connection(env.store(), &bot, &me).expect("link");
    env.gateway.script(H_SAFETY, COMPOSE_REPLY);
    let h = H {
        env,
        _keys: keys,
        ch,
        fake,
        outbox,
        thread,
        disclosure_gw,
        me,
        _bot: bot,
    };
    let now = h.ch.now();
    h.env
        .store()
        .write(|tx| {
            spaces::set_account_rules(
                tx,
                &Viewer::bare(WS, ME),
                &h.me,
                &json!([{"when": {"kind": "mention_or_dm"}, "act": "record"}]),
                now,
            )?;
            Ok::<_, steve_modules::ApiError>(())
        })
        .unwrap();
    seed::connections::set_channel_trigger(
        h.env.store(),
        &json!({"on": true, "words": ["/a"], "where": ["dm:*"], "who": ["me"], "reply": "thread", "mark": true})
            .to_string(),
        &h.me,
    )
    .unwrap();
    h
}

fn msg(space: &str, id: &str, from: &str, text: &str, at: i64) -> InboundMessage {
    let mut m = FakeChannel::message(space, id, from, text);
    m.created = at;
    m
}

async fn push_and_compose(
    h: &H,
    space_ext: &str,
    ext_id: &str,
    text: &str,
) -> (Inbound, String, String, String) {
    let before = h.thread.turns.lock().unwrap().len();
    let now = h.ch.now();
    let inbound =
        h.ch.on_message(WS, &h.me, msg(space_ext, ext_id, "upx", text, now))
            .await
            .expect("inbound");
    let turns = h.thread.turns.lock().unwrap().clone();
    assert_eq!(turns.len(), before + 1);
    let (turn, t) = turns.last().unwrap().clone();
    let composed = h.ch.conv_reply(WS, &turn, None).await.unwrap().text;
    let reply = h
        .env
        .store()
        .messages()
        .add(
            WS,
            "steve",
            &composed,
            None,
            &json!({"origin": turn}),
            &t.space,
        )
        .unwrap();
    (inbound, turn, t.space, reply)
}

fn find_record(rec: &Value, id: &str) -> Value {
    rec["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("record {id} missing from {rec}"))
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_command_fast_disclosure_shows_checking_then_sends_immediately() {
    let h = setup().await;
    // Incomplete DM metadata fails closed to `SpaceOnly`, exercising the disclosure model check.
    h.fake.space("D_SELF", "", SpaceKind::Dm, false, &[]);
    h.fake.set_space_counts("D_SELF", 0, None, false);
    *h.fake.fail_reactions.lock().unwrap() = true;

    let (inbound, _turn, _conv, reply) =
        push_and_compose(&h, "D_SELF", "in_fast", "/a 看下我今天的日程").await;

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    h.disclosure_gw.push(ScriptedAction::Paused {
        entered: entered.clone(),
        release: release.clone(),
        outcome: Ok(ok_out(DISCLOSURE_PASS)),
    });

    let ch = h.ch.clone();
    let reply_id = reply.clone();
    let deliver_task = tokio::spawn(async move { ch.conv_deliver(WS, &reply_id).await });
    entered.notified().await;

    assert!(
        h.env
            .store()
            .messages()
            .get(&reply)
            .unwrap()
            .unwrap()
            .meta
            .get("chan_out")
            .is_none(),
        "chan_out completion marker must remain unset while disclosure check runs"
    );

    let rec_checking = conv_record::record(
        h.env.store(),
        WS,
        &Viewer::bare(WS, ME),
        &conversations::conv_space(&inbound.space_id),
        &Default::default(),
    )
    .unwrap();
    let in_checking = find_record(&rec_checking, &inbound.message_id);
    assert_eq!(in_checking["handling"]["state"], json!("working"));
    assert_eq!(in_checking["handling"]["out_status"], json!("checking"));
    assert_eq!(in_checking["handling"]["out_send_at"], Value::Null);

    release.notify_one();
    let delivered = deliver_task.await.unwrap().unwrap();
    let Some(Delivered::Sent { message_id }) = delivered else {
        panic!("expected inline Sent on Verdict::Pass, got {delivered:?}");
    };
    assert_eq!(h.disclosure_gw.calls(), 1);
    assert_eq!(h.fake.sent.lock().unwrap().len(), 1);

    let rec_done = conv_record::record(
        h.env.store(),
        WS,
        &Viewer::bare(WS, ME),
        &conversations::conv_space(&inbound.space_id),
        &Default::default(),
    )
    .unwrap();
    let in_done = find_record(&rec_done, &inbound.message_id);
    assert_eq!(in_done["handling"]["state"], json!("answered"));
    assert_eq!(in_done["handling"]["out_status"], json!("sent"));

    let out_done = find_record(&rec_done, &message_id);
    assert_eq!(out_done["out"]["status"], json!("sent"));
    assert_eq!(out_done["out"]["send_at"], Value::Null);
    assert_eq!(
        out_done["sent"], out_done["created"],
        "direct /a Verdict::Pass send must bypass undo delay"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn own_command_disclosure_timeout_drafts_then_single_undo_window_on_approve() {
    let h = setup().await;
    h.fake.space("D_SELF_TO", "", SpaceKind::Dm, false, &[]);
    h.fake.set_space_counts("D_SELF_TO", 0, None, false);

    let (inbound, _turn, conv, reply) =
        push_and_compose(&h, "D_SELF_TO", "in_timeout", "/a 看下我今天的日程").await;

    h.disclosure_gw
        .push(ScriptedAction::Immediate(Err(GatewayError::Timeout(
            TimeoutPhase::Execution,
        ))));

    let delivered = h.ch.conv_deliver(WS, &reply).await.unwrap();
    let Some(Delivered::Drafted {
        message_id,
        decision_id,
    }) = delivered
    else {
        panic!("expected Drafted after execution timeout, got {delivered:?}");
    };
    assert_eq!(h.disclosure_gw.calls(), 1);
    assert_eq!(h.fake.sent.lock().unwrap().len(), 0);

    // Drafts wait for explicit human approval — advancing the clock never auto-sends them.
    h.env.clock.advance(10_400);
    assert_eq!(h.outbox.send_due(&h.ch).await, 0);
    assert_eq!(h.fake.sent.lock().unwrap().len(), 0);

    let t_approve = h.env.clock.now();
    steve_modules::decisions::dispatch(&h.env.modules, &caller(WS, ME), &decision_id, "yes", "")
        .expect("decision handler")
        .expect("approved");

    let expected_send_at = t_approve + SEND_DELAY_MS;
    let rec_pending = conv_record::record(
        h.env.store(),
        WS,
        &Viewer::bare(WS, ME),
        &conv,
        &Default::default(),
    )
    .unwrap();
    let in_pending = find_record(&rec_pending, &inbound.message_id);
    assert_eq!(in_pending["handling"]["state"], json!("working"));
    assert_eq!(in_pending["handling"]["out_status"], json!("pending"));
    assert_eq!(
        in_pending["handling"]["out_send_at"],
        json!(expected_send_at)
    );

    let out_pending = find_record(&rec_pending, &message_id);
    assert_eq!(out_pending["out"]["status"], json!("pending"));
    assert_eq!(out_pending["out"]["send_at"], json!(expected_send_at));

    let msgs = conversations::messages_of(&h.ch, WS, &Viewer::bare(WS, ME), &conv).unwrap();
    let reply_msg = msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == reply)
        .unwrap();
    assert_eq!(reply_msg["meta"]["chan_out"]["status"], json!("pending"));
    assert_eq!(
        reply_msg["meta"]["chan_out"]["send_at"],
        json!(expected_send_at)
    );

    h.env.clock.advance(SEND_DELAY_MS - 1);
    assert_eq!(h.outbox.send_due(&h.ch).await, 0);
    assert_eq!(h.fake.sent.lock().unwrap().len(), 0);

    h.env.clock.advance(1);
    assert_eq!(h.outbox.send_due(&h.ch).await, 1);
    assert_eq!(h.fake.sent.lock().unwrap().len(), 1);
    assert_eq!(
        h.disclosure_gw.calls(),
        1,
        "queue send after approval must not rerun disclosure"
    );

    let rec_sent = conv_record::record(
        h.env.store(),
        WS,
        &Viewer::bare(WS, ME),
        &conv,
        &Default::default(),
    )
    .unwrap();
    let out_sent = find_record(&rec_sent, &message_id);
    assert_eq!(out_sent["out"]["status"], json!("sent"));
    assert_eq!(out_sent["out"]["send_at"], Value::Null);
    assert_eq!(out_sent["sent"], json!(expected_send_at));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verified_owner_only_dm_skips_disclosure_model_check() {
    let h = setup().await;
    h.fake
        .space("D_PRIV_DM", "", SpaceKind::Dm, false, &[("upx", "Owner")]);
    let (inbound, _turn, _conv, reply) =
        push_and_compose(&h, "D_PRIV_DM", "in_dm_1", "/a 在吗").await;

    let now = h.ch.now();
    h.env
        .store()
        .write(|w| {
            update_meta(
                w,
                WS,
                &inbound.space_id,
                &SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(1),
                    human_member_count: Some(1),
                    bot_member_count: Some(0),
                    verified_conn: Some(&h.me),
                },
                now,
            )
        })
        .unwrap();

    let delivered = h.ch.conv_deliver(WS, &reply).await.unwrap();
    assert!(
        matches!(delivered, Some(Delivered::Sent { .. })),
        "verified owner-only DM should send inline: {delivered:?}"
    );
    assert_eq!(
        h.disclosure_gw.calls(),
        0,
        "verified owner-only DM must skip the disclosure model check"
    );
    assert_eq!(h.fake.sent.lock().unwrap().len(), 1);
    let conv_msgs = conversations::messages_of(&h.ch, WS, &Viewer::bare(WS, ME), &_conv).unwrap();
    let reply_msg = conv_msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == reply)
        .unwrap();
    let disc = reply_msg["meta"]["steps"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "disclosure_check")
        .expect("disclosure_check step");
    assert_eq!(disc["description"], json!("verdict=pass skipped=private"));
    assert_eq!(disc["args"]["brief"], json!("verdict=pass skipped=private"));
    assert_eq!(disc["result"]["skipped"], json!("private"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_identity_and_trigger_all_public_skip_model_and_persist_step() {
    use steve_channels::basis;
    use steve_channels::deliver::{Auth, Generation, OutRequest, OutTarget, Outbound, Purpose};
    use steve_knowledge::Hit;
    use steve_modules::outbound::ModelSkipReason;
    use steve_modules::testkit::OTHER;
    use steve_store::base::{Level, Visibility};

    let h = setup().await;
    let (_peer_conn, _) =
        FakeChannel::seed_connection(h.env.store(), &caller(WS, OTHER), Some("upeer"))
            .expect("peer workspace user connection");
    h.fake.space(
        "D_WS_DM",
        "Workspace DM",
        SpaceKind::Dm,
        false,
        &[("upx", "Owner"), ("upeer", "Colleague")],
    );
    let now = h.ch.now();
    let inbound =
        h.ch.on_message(
            WS,
            &h.me,
            msg("D_WS_DM", "in_ws_1", "upx", "/a 帮我回复", now),
        )
        .await
        .expect("inbound");
    let (turn_id, turn) = h.thread.turns.lock().unwrap().last().unwrap().clone();
    h.env
        .store()
        .write(|w| {
            update_meta(
                w,
                WS,
                &inbound.space_id,
                &SpaceV2MetaUpdate {
                    avatar_asset_id: None,
                    native_url: None,
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(2),
                    human_member_count: Some(2),
                    bot_member_count: Some(0),
                    verified_conn: Some(&h.me),
                },
                now,
            )
        })
        .unwrap();

    let make_hit = |i: usize, level: Level, visibility: Visibility| Hit {
        n: i + 1,
        obj_type: "memory_entry".into(),
        obj_id: format!("me_pub_{i:02}"),
        seq: 0,
        title: format!("公开记录 #{i:02}"),
        heading: String::new(),
        text: format!("工作区公开进度记录 {i:02}：周四下午确认发布清单。"),
        label: format!("公开记录 #{i:02}"),
        source_kind: "memory".into(),
        level,
        visibility,
        score: 0.9,
        href: String::new(),
        about: Vec::new(),
    };
    let pub_29: Vec<Hit> = (0..29)
        .map(|i| make_hit(i, Level::Public, Visibility::Workspace))
        .collect();
    let gen_29 = Generation {
        model: "claude-opus-5-5".into(),
        hits: pub_29,
        ..Default::default()
    };

    // 1. Owner trigger reply via `conv_deliver` with 29 public workspace hits -> skips model and
    //    persists `verdict=pass skipped=all_public entries=29` in `disclosure_check`.
    let composed_text = "好的，周四下午一起确认清单。";
    let composed_val = serde_json::to_value(conversations::Composed {
        generation: gen_29,
        text: composed_text.into(),
    })
    .unwrap();
    h.env
        .store()
        .write(|w| {
            steve_store::channel_message_repo::records::set_channel_content(
                w,
                WS,
                &turn_id,
                steve_store::channel_message_repo::records::Content::Generated(&composed_val),
            )
        })
        .unwrap();
    let reply_id = h
        .env
        .store()
        .messages()
        .add(
            WS,
            "steve",
            composed_text,
            None,
            &json!({"origin": turn_id}),
            &turn.space,
        )
        .unwrap();
    let delivered = h.ch.conv_deliver(WS, &reply_id).await.unwrap();
    let sent_id = match delivered {
        Some(Delivered::Sent { message_id, .. }) => message_id,
        other => panic!("expected direct Sent for all-public workspace trigger, got {other:?}"),
    };
    assert_eq!(
        h.disclosure_gw.calls(),
        0,
        "all-public tracked trigger reply must skip model"
    );
    let stored_basis = h
        .env
        .store()
        .read(|r| basis::of_message(r, WS, &sent_id))
        .unwrap()
        .expect("reply_basis saved");
    assert_eq!(stored_basis.verdict, basis::PASS);
    assert_eq!(stored_basis.check_model, None);
    assert_eq!(stored_basis.skipped, Some(ModelSkipReason::AllPublic));
    assert_eq!(
        stored_basis.entries.as_array().unwrap().len(),
        29,
        "skip sentinel must not pollute entries"
    );
    let conv_msgs =
        conversations::messages_of(&h.ch, WS, &Viewer::bare(WS, ME), &turn.space).unwrap();
    let reply_msg = conv_msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == reply_id)
        .unwrap();
    let disc = reply_msg["meta"]["steps"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "disclosure_check")
        .expect("disclosure_check step persisted");
    assert_eq!(
        disc["description"],
        json!("verdict=pass skipped=all_public entries=29")
    );
    assert_eq!(
        disc["args"]["brief"],
        json!("verdict=pass skipped=all_public entries=29")
    );
    assert_eq!(disc["result"]["skipped"], json!("all_public"));
    assert!(disc["result"]["check_model"].is_null());

    let own_plan = steve_channels::flow_actions::plan_of(h.env.store(), WS, &inbound.message_id)
        .expect("plan");

    // 2. Local rule check (step 2) STILL runs when step 3 is skipped: copying a style sample that
    //    the audience has not seen flags a leak with 0 model calls.
    let copied = Generation {
        model: "claude-opus-5-5".into(),
        hits: vec![make_hit(0, Level::Public, Visibility::Workspace)],
        style_samples: vec!["这是一句绝不能照搬的私下语气样本".into()],
        ..Default::default()
    };
    let leaked = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&own_plan),
                text: "好的，这是一句绝不能照搬的私下语气样本。".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(copied),
                auth: Auth::Trigger {
                    source: inbound.message_id.clone(),
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    let leaked_id = match leaked {
        Delivered::Drafted { message_id, .. } => message_id,
        other => panic!("local rule check must still hold copied style sample, got {other:?}"),
    };
    assert_eq!(h.disclosure_gw.calls(), 0);
    let leaked_basis = h
        .env
        .store()
        .read(|r| basis::of_message(r, WS, &leaked_id))
        .unwrap()
        .unwrap();
    assert_eq!(leaked_basis.verdict, basis::DRAFTED);
    assert_eq!(leaked_basis.skipped, Some(ModelSkipReason::AllPublic));
    assert!(!leaked_basis.spans.as_array().unwrap().is_empty());

    // 3. Owner-identity reply draft (`Mode::Own`, `Purpose::Reply`, `approve: true`) with tracked
    //    all-public knowledge settles synchronously with 0 model calls (never stuck on `checking`).
    let own_reply = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&own_plan),
                text: "收到，下午同步。".into(),
                purpose: Purpose::Reply,
                approve: true,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: vec![make_hit(0, Level::Public, Visibility::Workspace)],
                    ..Default::default()
                }),
                auth: Auth::None,
                operation_id: None,
            },
        )
        .await
        .unwrap();
    let own_reply_id = match own_reply {
        Delivered::Drafted { message_id, .. } => message_id,
        other => panic!("expected Drafted for approve=true owner reply, got {other:?}"),
    };
    assert_eq!(h.disclosure_gw.calls(), 0);
    let own_reply_basis = h
        .env
        .store()
        .read(|r| basis::of_message(r, WS, &own_reply_id))
        .unwrap()
        .unwrap();
    assert_eq!(own_reply_basis.verdict, basis::PASS);
    assert_eq!(own_reply_basis.skipped, Some(ModelSkipReason::AllPublic));

    // 4. No-skip cases: model MUST run (`calls` increments by 1 each time) and `skipped == None`.
    // 4a. One non-public knowledge entry (`Conclusion` in another space).
    let mixed = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&own_plan),
                text: "收到，已确认。".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: vec![
                        make_hit(0, Level::Public, Visibility::Workspace),
                        make_hit(1, Level::Conclusion, Visibility::Space("spc_other".into())),
                    ],
                    ..Default::default()
                }),
                auth: Auth::Trigger {
                    source: inbound.message_id.clone(),
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    let mixed_id = mixed.message_id().unwrap().to_string();
    assert_eq!(
        h.disclosure_gw.calls(),
        1,
        "non-public entry must run model"
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| basis::of_message(r, WS, &mixed_id))
            .unwrap()
            .unwrap()
            .skipped,
        None
    );

    // 4b. Tracked generation with empty hits (nothing tracked).
    let _ = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&own_plan),
                text: "收到，空知识。".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: Vec::new(),
                    ..Default::default()
                }),
                auth: Auth::Trigger {
                    source: inbound.message_id.clone(),
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(h.disclosure_gw.calls(), 2, "empty hits must run model");

    // 4c. Untracked text (`generation: None`).
    let _ = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&own_plan),
                text: "固定进度更新。".into(),
                purpose: Purpose::Source,
                approve: false,
                generation: None,
                auth: Auth::Trigger {
                    source: inbound.message_id.clone(),
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(h.disclosure_gw.calls(), 3, "untracked text must run model");

    // 4d. Bot proxy-on-behalf (`Mode::Bot` + `Purpose::Trigger`) with all-public knowledge.
    let mut bot_target = OutTarget::reply(&own_plan);
    bot_target.connection_id = h._bot.clone();
    bot_target.mode = spaces::Mode::Bot;
    let _ = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: bot_target,
                text: "代发消息。".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: vec![make_hit(0, Level::Public, Visibility::Workspace)],
                    ..Default::default()
                }),
                auth: Auth::None,
                operation_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        h.disclosure_gw.calls(),
        4,
        "bot proxy-on-behalf must run model"
    );

    // 4e. External audience with all-public workspace knowledge -> model MUST run.
    h.fake.space(
        "D_EXT_DM",
        "External DM",
        SpaceKind::Dm,
        true,
        &[("upx", "Owner"), ("uext", "Guest")],
    );
    let ext_in =
        h.ch.on_message(
            WS,
            &h.me,
            msg("D_EXT_DM", "in_ext_1", "upx", "/a 回复客户", now),
        )
        .await
        .unwrap();
    let ext_plan = steve_channels::flow_actions::plan_of(h.env.store(), WS, &ext_in.message_id)
        .expect("ext plan");
    let _ = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&ext_plan),
                text: "您好，已收到。".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: vec![make_hit(0, Level::Public, Visibility::Workspace)],
                    ..Default::default()
                }),
                auth: Auth::Trigger {
                    source: ext_in.message_id.clone(),
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        h.disclosure_gw.calls(),
        5,
        "external audience must always run model"
    );

    // 4f. Unverified (`SpaceOnly`, incomplete membership) DM -> model MUST run.
    h.fake.space(
        "D_UNVERIFIED_DM",
        "Unverified DM",
        SpaceKind::Dm,
        false,
        &[("upx", "Owner"), ("upeer", "Colleague")],
    );
    h.fake.set_space_counts("D_UNVERIFIED_DM", 3, None, false);
    let unv_in =
        h.ch.on_message(
            WS,
            &h.me,
            msg("D_UNVERIFIED_DM", "in_unv_1", "upx", "/a 回复", now),
        )
        .await
        .unwrap();
    let unv_plan = steve_channels::flow_actions::plan_of(h.env.store(), WS, &unv_in.message_id)
        .expect("unv plan");
    let unv_scope = h
        .env
        .store()
        .read(|r| {
            let sp =
                steve_store::channel_spaces::rows::get(r, &unv_in.space_id)?.expect("unv space");
            let (acc, _) = steve_channels::bindings::connection_account(r, WS, &h.me)?;
            let a = steve_channels::disclosure::space_audience(r, &sp, &acc, ME, now)?;
            Ok::<_, steve_channels::ChannelError>(a.scopes)
        })
        .unwrap();
    assert!(
        !unv_scope.iter().any(|s| s == "workspace"),
        "fixture must exercise SpaceOnly audience: {unv_scope:?}"
    );
    let _ = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&unv_plan),
                text: "收到，稍后回复。".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: vec![make_hit(0, Level::Public, Visibility::Workspace)],
                    ..Default::default()
                }),
                auth: Auth::Trigger {
                    source: unv_in.message_id.clone(),
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        h.disclosure_gw.calls(),
        6,
        "unverified SpaceOnly audience must run model"
    );

    // 4g. D1: owner trigger with `UntrackedInput::Research` must run step 3 even when all tracked
    //     KB hits are workspace-public.
    let res_own = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&own_plan),
                text: "查完了，周四下午可以发版。".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: vec![make_hit(0, Level::Public, Visibility::Workspace)],
                    untracked_inputs: vec![steve_channels::deliver::UntrackedInput::Research],
                    ..Default::default()
                }),
                auth: Auth::Trigger {
                    source: inbound.message_id.clone(),
                },
                operation_id: None,
            },
        )
        .await
        .unwrap();
    let res_own_id = res_own.message_id().unwrap().to_string();
    assert_eq!(
        h.disclosure_gw.calls(),
        7,
        "Mode::Own trigger with research output must run model"
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| basis::of_message(r, WS, &res_own_id))
            .unwrap()
            .unwrap()
            .skipped,
        None
    );

    // 4h. D1: `Mode::Bot` reply (`Purpose::Reply`) with `UntrackedInput::Research` must also run
    //     step 3 (fixes pre-existing Bot gap too).
    let mut bot_reply_target = OutTarget::reply(&own_plan);
    bot_reply_target.connection_id = h._bot.clone();
    bot_reply_target.mode = spaces::Mode::Bot;
    let _ = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: bot_reply_target,
                text: "查完了，进度正常。".into(),
                purpose: Purpose::Reply,
                approve: false,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: vec![make_hit(0, Level::Public, Visibility::Workspace)],
                    untracked_inputs: vec![steve_channels::deliver::UntrackedInput::Research],
                    ..Default::default()
                }),
                auth: Auth::None,
                operation_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        h.disclosure_gw.calls(),
        8,
        "Mode::Bot reply with research output must run model"
    );

    // 4i. D1 deferred `later_of`: owner reply draft (`approve: true`) with a REAL reloadable
    //     public workspace memory (`complete == true` on reload) plus `Research` enters `checking`,
    //     persists `untracked_inputs: ["research"]` in `chan_messages.composed`, and runs the
    //     model when `send_due` runs `check_later`.
    let pub_mem_id = h
        .env
        .store()
        .write(|w| {
            steve_store::knowledge::Memories(w)
                .create(
                    WS,
                    &steve_store::base::mems::NewMem {
                        kind: "fact".into(),
                        text: "公开进度：周四下午确认发布清单。".into(),
                        source_type: "manual".into(),
                        source_id: None,
                        source_label: "test".into(),
                        visibility: Visibility::Workspace,
                        level: Level::Public,
                        status: "confirmed".into(),
                        valid_until: None,
                        writer: "manual".into(),
                        decision_id: None,
                        created_by: ME.into(),
                        pinned: false,
                        about: Vec::new(),
                    },
                )
                .map(|m| m.id)
        })
        .unwrap();
    let deferred_research = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&own_plan),
                text: "好的，周四下午确认。".into(),
                purpose: Purpose::Reply,
                approve: true,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    anchors: vec![format!("mem:{pub_mem_id}")],
                    untracked_inputs: vec![steve_channels::deliver::UntrackedInput::Research],
                    ..Default::default()
                }),
                auth: Auth::None,
                operation_id: None,
            },
        )
        .await
        .unwrap();
    let deferred_research_id = match deferred_research {
        Delivered::Drafted { message_id, .. } => message_id,
        other => panic!("expected Drafted, got {other:?}"),
    };
    let persisted_composed = h
        .env
        .store()
        .read(|r| {
            steve_store::channel_message_repo::outbound::composer_result(r, &deferred_research_id)
        })
        .unwrap();
    assert_eq!(
        persisted_composed["untracked_inputs"],
        serde_json::json!(["research"])
    );
    let basis_before = h
        .env
        .store()
        .read(|r| basis::of_message(r, WS, &deferred_research_id))
        .unwrap()
        .unwrap();
    assert_eq!(basis_before.verdict, basis::CHECKING);
    assert_eq!(basis_before.skipped, None);
    h.outbox.send_due(&h.ch).await.unwrap();
    steve_runtime::testkit::eventually("deferred research draft runs disclosure model", || async {
        h.disclosure_gw.calls() == 9
    })
    .await;
    steve_runtime::testkit::eventually("deferred research draft settles without skip", || async {
        h.env
            .store()
            .read(|r| basis::of_message(r, WS, &deferred_research_id))
            .ok()
            .flatten()
            .is_some_and(|b| b.verdict == basis::PASS && b.skipped.is_none())
    })
    .await;

    // 4j. D2a + D1 deferred `later_of`: unresolved anchor persists `unresolved_anchor` and runs
    //     step 3 on deferred check even though the remaining basis entry reloads cleanly.
    let deferred_missing = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&own_plan),
                text: "好的，周四下午再核对。".into(),
                purpose: Purpose::Reply,
                approve: true,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    anchors: vec![
                        format!("mem:{pub_mem_id}"),
                        "memory_entry:me_missing_anchor".into(),
                    ],
                    ..Default::default()
                }),
                auth: Auth::None,
                operation_id: None,
            },
        )
        .await
        .unwrap();
    let deferred_missing_id = match deferred_missing {
        Delivered::Drafted { message_id, .. } => message_id,
        other => panic!("expected Drafted, got {other:?}"),
    };
    let persisted_missing = h
        .env
        .store()
        .read(|r| {
            steve_store::channel_message_repo::outbound::composer_result(r, &deferred_missing_id)
        })
        .unwrap();
    assert_eq!(
        persisted_missing["untracked_inputs"],
        serde_json::json!(["unresolved_anchor"])
    );
    h.outbox.send_due(&h.ch).await.unwrap();
    steve_runtime::testkit::eventually("deferred unresolved-anchor draft runs model", || async {
        h.disclosure_gw.calls() == 10
    })
    .await;
    steve_runtime::testkit::eventually(
        "deferred unresolved-anchor settles without skip",
        || async {
            h.env
                .store()
                .read(|r| basis::of_message(r, WS, &deferred_missing_id))
                .ok()
                .flatten()
                .is_some_and(|b| b.verdict == basis::PASS && b.skipped.is_none())
        },
    )
    .await;
}
