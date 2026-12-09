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
    fn say(
        &self,
        ws: &str,
        turn: Turn,
    ) -> Result<steve_channels::conversations::SayReceipt, String> {
        let id = self
            .store
            .messages()
            .add(ws, "me", &turn.text, None, &turn.meta, &turn.space)
            .map_err(|e| e.to_string())?;
        self.turns.lock().unwrap().push((id.clone(), turn));
        Ok(steve_channels::conversations::SayReceipt::accepted(id))
    }
}

struct NoopCore;

#[async_trait]
impl Core for NoopCore {
    async fn create_item(&self, _req: ItemRequest) -> Result<String, String> {
        Ok("ST-1".into())
    }
    async fn submit_item_candidate(
        &self,
        _req: steve_flow::ports::ItemCandidateRequest,
    ) -> Result<steve_types::IntakeOutcome, String> {
        Ok(steve_types::IntakeOutcome::Proposed {
            decision_id: "dec_noop".into(),
        })
    }
    async fn pause_item(&self, _ws: &str, _item_id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume_item(&self, _ws: &str, _item_id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn digest_text(&self, _ws: &str) -> Result<String, String> {
        Ok(String::new())
    }
    async fn start_scope_session(
        &self,
        _req: steve_flow::ScopeSessionRequest,
    ) -> Result<String, steve_flow::ScopeSessionError> {
        Err(steve_flow::ScopeSessionError::Unwired)
    }
    async fn send_scope_session_message(
        &self,
        _ws: &str,
        _session_id: &str,
        _text: &str,
        _actor: &str,
    ) -> Result<(), steve_flow::ScopeSessionError> {
        Err(steve_flow::ScopeSessionError::Unwired)
    }
    async fn end_scope_session(
        &self,
        _ws: &str,
        _session_id: &str,
    ) -> Result<(), steve_flow::ScopeSessionError> {
        Err(steve_flow::ScopeSessionError::Unwired)
    }
    async fn spawn_scope_item_task(
        &self,
        _req: steve_flow::SpawnScopeItemTask,
    ) -> Result<steve_flow::ScopeTaskCreated, steve_types::ScopeTaskError> {
        Err(steve_types::ScopeTaskError::Unwired)
    }
    async fn drop_item(
        &self,
        _ws: &str,
        _item_id: &str,
        _actor: &str,
    ) -> Result<(), steve_types::ScopeTaskError> {
        Err(steve_types::ScopeTaskError::Unwired)
    }
    async fn route_scope_turn(
        &self,
        _req: steve_flow::ScopeRouteRequest,
    ) -> Result<steve_flow::ScopeRouteOutcome, steve_flow::ScopeRouteError> {
        Err(steve_flow::ScopeRouteError::Unwired)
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
                steve_types::SpaceEventKind::Data,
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
                steve_types::SpaceEventKind::Data,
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
    let _ = h.outbox.send_due(&h.ch).await;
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
    let _ = h.outbox.send_due(&h.ch).await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compose_gather_tracks_d1_d2a_d2b_d2c_d2d_untracked_inputs_and_refuses_skip() {
    use steve_channels::basis;
    use steve_channels::compose::{self, ComposeOpts};
    use steve_channels::deliver::{
        Auth, Generation, OutRequest, OutTarget, Outbound, Purpose, UntrackedInput,
    };
    use steve_knowledge::Hit;
    use steve_modules::testkit::OTHER;
    use steve_store::base::{Level, Visibility};
    use steve_store::knowledge::{
        ChunkMeta, Chunks, ConfidenceTier, Documents, EntryStatus, IndexChunk, MemoryEntries,
        MemoryKind, NewMemoryEntry, OriginClass, SourceRole, SourceTrustTier, WriteMode,
    };

    let h = setup().await;
    let (_peer_conn, _) =
        FakeChannel::seed_connection(h.env.store(), &caller(WS, OTHER), Some("upeer"))
            .expect("peer workspace user connection");
    h.fake.space(
        "D_PROVENANCE",
        "Provenance DM",
        SpaceKind::Dm,
        false,
        &[("upx", "Owner"), ("upeer", "Colleague")],
    );
    let now = h.ch.now();
    let inbound =
        h.ch.on_message(
            WS,
            &h.me,
            msg(
                "D_PROVENANCE",
                "in_prov_1",
                "upx",
                "/a 请总结 apollo_launch 进度",
                now,
            ),
        )
        .await
        .expect("inbound");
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
                steve_types::SpaceEventKind::Data,
                now,
            )
        })
        .unwrap();
    let plan = steve_channels::flow_actions::plan_of(h.env.store(), WS, &inbound.message_id)
        .expect("plan");
    let sender_party = plan.sender_party_id.clone().expect("owner party id");
    let ks = steve_knowledge::port::SqliteStore;

    // 1. Clean baseline with only a `Level::Public` confirmed attr -> `untracked_inputs` empty.
    h.env
        .store()
        .write(|w| {
            steve_store::Attributes(w).insert_value(
                WS,
                &steve_store::NewValue {
                    party_id: sender_party.clone(),
                    key: "timezone".into(),
                    label: "时区".into(),
                    value: "Asia/Shanghai".into(),
                    source: "manual".into(),
                    source_label: "test".into(),
                    source_ref: None,
                    level: Level::Public,
                    status: "confirmed".into(),
                    decision_id: None,
                },
            )
        })
        .unwrap();
    let base_layers =
        compose::gather(h.env.store(), &ks, &plan, &ComposeOpts::default(), now).unwrap();
    assert!(
        base_layers.untracked_inputs.is_empty(),
        "clean workspace card with Public attr must have empty untracked_inputs: {:?}",
        base_layers.untracked_inputs
    );

    // 2. D1: `opts.research = Some(...)` records `UntrackedInput::Research`.
    let res_layers = compose::gather(
        h.env.store(),
        &ks,
        &plan,
        &ComposeOpts {
            research: Some("只读研究工具输出".into()),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    assert_eq!(res_layers.untracked_inputs, vec![UntrackedInput::Research]);

    // 3. D2a: file-backed private `me` memory on contact card enters `anchor_ids` as
    //    `memory_entry:<id>` (never `mem:<id>`).
    let file_id = h
        .env
        .store()
        .write(|w| -> steve_store::Result<String> {
            Documents(w).insert_source(
                "src_prov_me",
                WS,
                "folder",
                "Owner Memory",
                &json!({}),
                &Visibility::Private,
                Level::Reasoning,
                SourceRole::Memory,
                WriteMode::DirectWrite,
                ME,
                now,
            )?;
            let row = MemoryEntries(w).insert(&NewMemoryEntry {
                id: Some("me_prov_priv"),
                workspace_id: WS,
                source_id: "src_prov_me",
                doc_id: None,
                rel_path: "me.md",
                block_anchor: "me_prov_priv",
                obsidian_id: None,
                heading_path: "me",
                line_start: 1,
                line_end: 2,
                content_sha256: "me_prov_priv_sha",
                simhash: 1,
                bigram_fingerprint: "",
                kind: MemoryKind::Fact,
                subject_type: "me",
                subject_id: "me",
                scope_hint: "",
                confidence_tier: ConfidenceTier::Verified,
                origin_class: OriginClass::OwnerFile,
                source_tier: SourceTrustTier::Tier1Owner,
                episode_count: 1,
                correction_count: 0,
                has_conflict: false,
                level: Level::Reasoning,
                visibility: &Visibility::Private,
                pinned: false,
                status: EntryStatus::Active,
                verified_at: Some(now),
                created_by: ME,
                now,
            })?;
            let prose = "私密底线预算 99万元 切勿透露";
            Chunks(w).append(
                &ChunkMeta {
                    ws: WS,
                    kind: "memory_entry",
                    id: &row.id,
                    visibility: &Visibility::Private,
                    level: Level::Reasoning,
                    created_by: ME,
                    source_kind: "memory",
                    label: "me.md",
                    updated: now,
                },
                "me.md",
                IndexChunk {
                    seq: 0,
                    heading: "",
                    text: prose.into(),
                    start: 0,
                    end: prose.len() as i64,
                    terms: String::new(),
                },
            )?;
            Ok(row.id)
        })
        .unwrap();
    let d2a_layers =
        compose::gather(h.env.store(), &ks, &plan, &ComposeOpts::default(), now).unwrap();
    assert!(
        d2a_layers
            .anchor_ids
            .contains(&format!("memory_entry:{file_id}")),
        "file-backed card memory must use memory_entry: prefix: {:?}",
        d2a_layers.anchor_ids
    );
    assert!(
        !d2a_layers.anchor_ids.contains(&format!("mem:{file_id}")),
        "file-backed card memory must not use legacy mem: prefix"
    );

    // 4. D2b (non-Public confirmed attr) sets `ContactCardAttr`.
    let secret_attr = h
        .env
        .store()
        .write(|w| {
            steve_store::Attributes(w).insert_value(
                WS,
                &steve_store::NewValue {
                    party_id: sender_party.clone(),
                    key: "personal_note".into(),
                    label: "私密备注".into(),
                    value: "内部偏好".into(),
                    source: "manual".into(),
                    source_label: "test".into(),
                    source_ref: None,
                    level: Level::Reasoning,
                    status: "confirmed".into(),
                    decision_id: None,
                },
            )
        })
        .unwrap();
    let d2b_layers =
        compose::gather(h.env.store(), &ks, &plan, &ComposeOpts::default(), now).unwrap();
    assert!(
        d2b_layers
            .untracked_inputs
            .contains(&UntrackedInput::ContactCardAttr),
        "non-Public contact card attr must set ContactCardAttr: {:?}",
        d2b_layers.untracked_inputs
    );
    h.env
        .store()
        .write(|w| {
            steve_store::Attributes(w).update_value(
                &secret_attr.id,
                None,
                Some(Level::Public),
                None,
            )
        })
        .unwrap();

    // 5. D2b (Visibility::Private sender party card, even with zero attrs) sets `ContactCardAttr`.
    let priv_party = h
        .env
        .store()
        .write(|w| {
            let mut np = steve_store::NewParty::new("contact", "私密联系人", ME);
            np.visibility = Visibility::Private;
            steve_store::Contacts::new(w).insert(WS, &np)
        })
        .unwrap();
    let mut priv_plan = plan.clone();
    priv_plan.sender_party_id = Some(priv_party.id);
    let priv_card_layers =
        compose::gather(h.env.store(), &ks, &priv_plan, &ComposeOpts::default(), now).unwrap();
    assert!(
        priv_card_layers
            .untracked_inputs
            .contains(&UntrackedInput::ContactCardAttr),
        "Visibility::Private contact card must set ContactCardAttr: {:?}",
        priv_card_layers.untracked_inputs
    );

    // 6. D2c: same-space unsent draft (`H_PENDING`) sets `PendingDraft`.
    let pub_hit = Hit {
        n: 1,
        obj_type: "memory_entry".into(),
        obj_id: "me_pub_clean".into(),
        seq: 0,
        title: "公开进度".into(),
        heading: String::new(),
        text: "公开进度：周四同步。".into(),
        label: "公开进度".into(),
        source_kind: "memory".into(),
        level: Level::Public,
        visibility: Visibility::Workspace,
        score: 0.9,
        href: String::new(),
        about: Vec::new(),
    };
    let _draft = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&plan),
                text: "尚未发出的敏感草稿内容".into(),
                purpose: Purpose::Reply,
                approve: true,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: vec![pub_hit.clone()],
                    ..Default::default()
                }),
                auth: Auth::None,
                operation_id: None,
            },
        )
        .await
        .unwrap();
    let d2c_layers =
        compose::gather(h.env.store(), &ks, &plan, &ComposeOpts::default(), now).unwrap();
    assert!(
        !d2c_layers.pending.is_empty(),
        "fixture must render unsent draft in H_PENDING"
    );
    assert!(
        d2c_layers
            .untracked_inputs
            .contains(&UntrackedInput::PendingDraft),
        "non-empty H_PENDING must set PendingDraft: {:?}",
        d2c_layers.untracked_inputs
    );

    // 7. D2d: `cross_context` open item matching topic sets `CrossContextItem`.
    let created_item = h
        .env
        .store()
        .items()
        .create(
            WS,
            &steve_store::NewItem {
                title: "apollo_launch 内部上线检查".into(),
                goal: "内部核对 apollo_launch 发布节奏".into(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: Vec::new(),
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap();
    assert!(created_item.is_some());
    let d2d_layers =
        compose::gather(h.env.store(), &ks, &plan, &ComposeOpts::default(), now).unwrap();
    assert!(
        d2d_layers
            .cross_hits
            .iter()
            .any(|hit| hit.obj_type == "item"),
        "fixture must inject matching open item via cross_context"
    );
    assert!(
        d2d_layers
            .untracked_inputs
            .contains(&UntrackedInput::CrossContextItem),
        "cross_context open item must set CrossContextItem: {:?}",
        d2d_layers.untracked_inputs
    );

    // 8. End-to-end delivery: every D2b/D2c/D2d marker forces step 3 model review (`skipped == None`).
    let calls_before = h.disclosure_gw.calls();
    for (idx, marker) in [
        UntrackedInput::ContactCardAttr,
        UntrackedInput::PendingDraft,
        UntrackedInput::CrossContextItem,
    ]
    .into_iter()
    .enumerate()
    {
        let out = h
            .outbox
            .deliver(
                &h.ch,
                &OutRequest {
                    target: OutTarget::reply(&plan),
                    text: format!("收到，apollo_launch 第 {idx} 次同步。"),
                    purpose: Purpose::Trigger,
                    approve: false,
                    generation: Some(Generation {
                        model: "claude-opus-5-5".into(),
                        hits: vec![pub_hit.clone()],
                        untracked_inputs: vec![marker],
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
        let mid = out.message_id().unwrap().to_string();
        assert_eq!(
            h.disclosure_gw.calls(),
            calls_before + idx + 1,
            "{marker:?} must run disclosure model"
        );
        assert_eq!(
            h.env
                .store()
                .read(|r| basis::of_message(r, WS, &mid))
                .unwrap()
                .unwrap()
                .skipped,
            None
        );
    }

    // 9. End-to-end D2a proof: private file memory anchor on contact card forces step 3 review.
    let out_d2a = h
        .outbox
        .deliver(
            &h.ch,
            &OutRequest {
                target: OutTarget::reply(&plan),
                text: "收到，周四同步。".into(),
                purpose: Purpose::Trigger,
                approve: false,
                generation: Some(Generation {
                    model: "claude-opus-5-5".into(),
                    hits: vec![pub_hit],
                    anchors: d2a_layers.anchor_ids,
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
    let d2a_mid = out_d2a.message_id().unwrap().to_string();
    assert_eq!(
        h.disclosure_gw.calls(),
        calls_before + 4,
        "private file-backed contact card memory anchor must force step 3 model review"
    );
    assert_eq!(
        h.env
            .store()
            .read(|r| basis::of_message(r, WS, &d2a_mid))
            .unwrap()
            .unwrap()
            .skipped,
        None
    );
}
