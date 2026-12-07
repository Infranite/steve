//! A trigger word end to end on the real channel path, as the Hub wires it: the channel module
//! hands your `/ai` to steve-core's conversation of the chat ([`CoreThread`]), steve-core asks the
//! channel module for the answer ([`ChanConvHost`]), the composer calls the model gateway
//! ([`SharedGateway`] over [`SingleModelGateway`]), and the model reaches for a tool the answer may not use
//! ([`steve_modules::gateway::GatewayError::NeedsTools`]). No string is faked in between: what the gateway says is what the
//! hand-off reads.

use super::chan::{ChanConvHost, CoreThread};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use steve_channels::compose::H_SAFETY;
use steve_channels::disclosure::{CHECK_HEAD, Disclosure};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::outbound::{OutLink, Outbox};
use steve_channels::respond::SUBJECT_MESSAGE;
use steve_channels::{Channels, Replies, SpaceKind};
use steve_core::gateway::{OnText, OneCall, Tried};
use steve_core::{
    AgentRuntime, Answered, Core, CoreConfig, CoreError, Flushed, Prompted, Released, Running,
    SingleModelGateway, Stop,
};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_modules::{Modules, Registry};
use steve_runtime::testkit::{eventually_sync, on_timeout};
use steve_store::testkit::hub::wiring as fixtures;

/// The models of the gateway: `tool` reaches for a tool on the chat answer, `next` would answer it.
/// Every call is recorded as (model, what it was).
#[derive(Default)]
struct Models {
    calls: Mutex<Vec<(String, &'static str)>>,
    research: bool,
    reply: Option<&'static str>,
    check: Option<&'static str>,
    prompts: Mutex<Vec<String>>,
}

impl Models {
    /// The models the chat answers and drafts were tried on, in order.
    fn answers(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, what)| *what == "answer")
            .map(|(m, _)| m.clone())
            .collect()
    }
}

/// [`Models`] as the gateway's one model.
struct One(Arc<Models>);

const ROUTE: &str = r#"{"kind": "answer", "confidence": 0.9, "signals": ["question"], "title": "看磁盘", "goal": "看看这台机器的磁盘用量", "bot": "steve"}"#;
const REPLY: &str = r#"{"text": "磁盘还剩很多。", "needs_approval": false, "why": "猜的"}"#;

#[async_trait::async_trait]
impl steve_core::OneModel for One {
    async fn once(
        &self,
        call: &OneCall<'_>,
        model: &str,
        _effort: Option<steve_types::ReasoningEffort>,
        _on_text: Option<OnText<'_>>,
    ) -> Tried {
        let p = call.prompt;
        self.0.prompts.lock().unwrap().push(p.to_string());
        let (what, reply) = if p.starts_with("You are the router") {
            (
                "route",
                Ok(if self.0.research {
                    r#"{"kind":"research","confidence":0.99,"signals":["lookup"],"title":"总结群内发言","bot":"steve"}"#.into()
                } else {
                    ROUTE.to_string()
                }),
            )
        } else if p.starts_with(H_SAFETY) {
            if self.0.research {
                (
                    "answer",
                    self.0
                        .reply
                        .map(str::to_string)
                        .ok_or_else(|| CoreError::Msg("composer unavailable".into())),
                )
            } else {
                match model {
                    "tool" => (
                        "answer",
                        Err(steve_modules::gateway::GatewayError::NeedsTools.into()),
                    ),
                    _ => ("answer", Ok(self.0.reply.unwrap_or(REPLY).to_string())),
                }
            }
        } else if p.starts_with(CHECK_HEAD) {
            (
                "check",
                Ok(self
                    .0
                    .check
                    .unwrap_or(r#"{"verdict": "pass", "spans": []}"#)
                    .to_string()),
            )
        } else {
            ("other", Ok("{}".to_string()))
        };
        self.0.calls.lock().unwrap().push((model.to_string(), what));
        Tried {
            reply: reply.map(|t| (t, None)),
            usage: vec![],
            reported_model: None,
        }
    }
}

/// Runs no session: an item that starts is ended at once, said on it (no harness in the test).
struct NoSessions;

impl AgentRuntime for NoSessions {
    fn refusal(&self, _session_id: &str) -> Option<String> {
        Some("这个测试不运行会话".into())
    }
    fn prompt(
        &self,
        _session_id: &str,
        _text: &str,
        _via: &str,
        _files: &[steve_core::repo::FileRef],
    ) -> steve_core::Result<Prompted> {
        Ok(Prompted::Sent)
    }
    fn running(&self, _session_id: &str) -> Option<Running> {
        None
    }
    fn stop(&self, _turn: &Running) -> steve_core::Result<Stop> {
        Ok(Stop::NotRunning)
    }
    fn stop_after_prompt(&self, _turn: &Running) -> steve_core::Result<Stop> {
        // NoSessions never executes live turns.
        Ok(Stop::NotRunning)
    }
    fn is_busy(&self, _session_id: &str) -> bool {
        false
    }
    fn release(&self, _session_id: &str) -> steve_core::Result<Released> {
        Ok(Released::Gone)
    }
    fn answer_permission(
        &self,
        _answer: steve_core::PermissionAnswer<'_>,
    ) -> steve_core::Result<Answered> {
        Ok(Answered::Gone)
    }
    fn hold(&self, _on: bool) {}
    fn is_holding(&self) -> bool {
        false
    }
    fn running_turns(&self) -> usize {
        0
    }
    fn flush(&self, _session_id: &str, _lead: Option<(&str, &str)>) -> Flushed {
        Flushed::Empty
    }
}

struct ChannelFixture {
    _dir: tempfile::TempDir,
    _keys: tempfile::TempDir,
    store: steve_store::Store,
    bus: tokio::sync::broadcast::Sender<steve_store::BusEvent>,
    core: Core,
    modules: Modules,
    outbox: Arc<Outbox>,
    channels: Channels,
    fake: Arc<FakeChannel>,
    me: String,
}

fn channel_fixture(gateway: Arc<dyn steve_core::ModelGateway>) -> ChannelFixture {
    let dir = tempfile::tempdir().unwrap();
    let cfg = CoreConfig::for_home(dir.path());
    for d in [&cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    let (bus, _) = tokio::sync::broadcast::channel::<steve_store::BusEvent>(256);
    let store = steve_store::Store::open(dir.path().join("steve.sqlite3"), bus.clone()).unwrap();
    store.ensure_workspace().unwrap();
    fixtures::seed_channel_owner(&store, WS, ME).unwrap();

    let core = Core::new(
        steve_core::repo::Db::new(store.clone()),
        Arc::new(NoSessions),
        gateway.clone(),
        cfg,
    );
    core.seed().unwrap();

    let flow_setup = FlowSetup::new(Arc::new(FakeCore::default()));
    let disclosure = Disclosure::new();
    let link = OutLink::new();
    let mut registry = Registry::new();
    flow_setup.register(&mut registry);
    connections::register(&mut registry);
    registry.outbound_check(Box::new(disclosure.clone()));
    registry.decision(SUBJECT_MESSAGE, link.handler());
    let shared: Arc<dyn steve_modules::Gateway> =
        Arc::new(steve_core::SharedGateway(gateway.clone()));
    let modules = Modules::new(store.clone(), shared.clone(), registry);
    disclosure.bind(store.clone(), shared);
    let keys = tempfile::tempdir().unwrap();
    let vault = Vault::new(
        store.clone(),
        Arc::new(FileKeyStore::open(keys.path()).unwrap()),
    );
    let fake = Arc::new(FakeChannel::new());
    let conns = Connections::builder(
        modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(fake.clone())
    .build();
    let outbox = Arc::new(Outbox::new(link));
    let replies = Arc::new(Replies::new().outbound(outbox.clone()));
    let flow = flow_setup
        .connections(conns.clone())
        .build(modules.clone(), Arc::new(LinearExecutor));
    let channels = Channels::builder(modules.clone(), conns, Arc::new(flow.clone()))
        .adapter(fake.clone())
        .responder(replies)
        .flow(flow)
        .reactor(outbox.clone())
        .thread(Arc::new(CoreThread(core.clone())))
        .build();
    assert!(core.set_conv_host(Arc::new(ChanConvHost(channels.downgrade()))));

    // your own account, `/ai` on in direct messages
    let (me, _) = FakeChannel::seed_connection(&store, &caller(WS, ME), Some("upx")).unwrap();
    ChannelFixture {
        _dir: dir,
        _keys: keys,
        store,
        bus,
        core,
        modules,
        outbox,
        channels,
        fake,
        me,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trigger_word_whose_answer_needs_tools_makes_exactly_one_item() {
    // The shared gateway selects one model even if the tier lists two.
    let models = Arc::new(Models::default());
    let gateway: Arc<dyn steve_core::ModelGateway> = Arc::new(SingleModelGateway {
        one: One(models.clone()),
        fast: vec!["tool".into(), "next".into()],
        smart: vec!["tool".into(), "next".into()],
        models: None,
    });
    let h = channel_fixture(gateway);
    let ChannelFixture {
        store,
        core: _,
        channels,
        fake,
        me,
        ..
    } = &h;
    fake.space("D_LI", "", SpaceKind::Dm, false, &[("ulilei", "李雷")]);
    channels
        .on_message(
            WS,
            &me,
            FakeChannel::message("D_LI", "d0", "ulilei", "在吗"),
        )
        .await
        .unwrap();
    store.write(|w| fixtures::set_channel_trigger(w, &me, &json!({
        "on": true, "words": ["/ai"], "where": ["dm:*"], "who": ["me"], "reply": "thread", "mark": true
    }))).unwrap();
    // A reply drafted for someone else must not cause a handoff or a second inference.
    eventually_sync("the tool refusal was recorded", || {
        !models.answers().is_empty()
    })
    .await;
    assert_eq!(models.answers(), ["tool"]);
    models.calls.lock().unwrap().clear();
    let items = || fixtures::item_count(&store).unwrap();
    let before = items();

    channels
        .on_message(
            WS,
            &me,
            FakeChannel::message("D_LI", "d1", "upx", "/ai 看下我现在磁盘情况"),
        )
        .await
        .unwrap();
    eventually_sync("the trigger handoff creates its item", || items() > before).await;
    // what else would follow (a second hand-off, a late answer) has had its time
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(items(), before + 1, "exactly one item");
    let answers = models.answers();
    assert!(
        answers.is_empty(),
        "tool-needing trigger request is preflighted without a tool-less probe: {answers:?}"
    );
    assert_eq!(fixtures::tool_route_count(&store).unwrap(), 1);
    // the conversation of the chat says so, with the item
    assert_eq!(fixtures::steve_channel_item_messages(&store).unwrap(), 1);
}

const RESEARCH_TEXT: &str = "只读到部分片段，无法覆盖最近两天。大家在讨论个人 Agent。";
const RESEARCH_REPLY: &str = r#"{"outcome":"reply","text":"只读到部分片段，无法覆盖最近两天。大家在讨论个人 Agent。","needs_approval":false,"why":"依据本回合只读研究，保留资料范围"}"#;

struct ResearchResult(steve_core::thread::RunEnd);

#[async_trait::async_trait]
impl steve_core::thread::Researcher for ResearchResult {
    async fn research(
        &self,
        req: steve_core::thread::ResearchRequest,
        _: &dyn steve_core::thread::ResearchSink,
    ) -> steve_core::thread::ResearchOutcome {
        assert!(req.context.contains(steve_channels::im_context::OPEN));
        assert!(req.context.contains(steve_channels::im_context::RULE_DATA));
        steve_core::thread::ResearchOutcome {
            text: RESEARCH_TEXT.into(),
            end: self.0,
            model: Some("scripted-research".into()),
            ..Default::default()
        }
    }
}

async fn research_fixture(
    reply: Option<&'static str>,
    check: Option<&'static str>,
    end: steve_core::thread::RunEnd,
) -> (ChannelFixture, Arc<Models>) {
    let models = Arc::new(Models {
        research: true,
        reply,
        check,
        ..Default::default()
    });
    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(models.clone()),
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    }));
    assert!(h.core.set_researcher(Arc::new(ResearchResult(end))));
    h.fake.space(
        "C_RESEARCH",
        "研究测试群",
        SpaceKind::Group,
        false,
        &[("ulilei", "李雷")],
    );
    h.store.write(|tx| {
        steve_channels::spaces::ensure_channel_settings(tx, WS, &h.me, steve_channels::spaces::Mode::Own, 1)?;
        fixtures::set_channel_trigger(tx, &h.me, &json!({
            "on": true, "words": ["/ai"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
        }))?;
        Ok::<_, steve_channels::ChannelError>(())
    }).unwrap();
    (h, models)
}

async fn run_research(h: &ChannelFixture) -> steve_store::Message {
    let inbound = h
        .channels
        .on_message(
            WS,
            &h.me,
            FakeChannel::message(
                "C_RESEARCH",
                "research-command",
                "upx",
                "/ai 总结下这个群里最近 2 天的发言",
            ),
        )
        .await
        .unwrap();
    let conv = steve_channels::conversations::conv_space(&inbound.space_id);
    let mut reply = None;
    let diagnostic = on_timeout(|| async {
        format!(
            "research reply never settled: {:?}",
            h.store.messages().list(WS, &conv, 50).unwrap()
        )
    });
    eventually_sync(diagnostic, || {
        reply = h
            .store
            .messages()
            .list(WS, &conv, 50)
            .unwrap()
            .into_iter()
            .find(|m| m.author == "steve" && m.meta.get("chan_out").is_some());
        reply.is_some()
    })
    .await;
    reply.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn research_reenters_the_owner_reply_pipeline_and_distinguishes_channel_limits() {
    use steve_core::thread::RunEnd;
    for limit in ["writable", "connection", "target", "transport"] {
        let (h, models) = research_fixture(Some(RESEARCH_REPLY), None, RunEnd::Done).await;
        if limit == "connection" {
            *h.fake.block_send.lock().unwrap() =
                Some("[ext_ws session.write_policy=forbidden]".into());
        } else if limit == "target" {
            *h.fake.block_target_send.lock().unwrap() =
                Some("[ext_ws target_forbidden (-32016)]".into());
        } else if limit == "transport" {
            *h.fake.fail_send.lock().unwrap() = Some("fixture transport failed".into());
        }
        let m = run_research(&h).await;
        assert_eq!(m.text, RESEARCH_TEXT);
        assert_eq!(m.meta["research_result"], RESEARCH_TEXT);
        assert_eq!(m.meta["host_reply"]["status"], "prepared");
        assert_eq!(m.meta["steps"]["route"]["kind"], "research");
        let origin = m.meta["origin"].as_str().unwrap();
        let turn = h.store.messages().get(origin).unwrap().unwrap();
        assert_eq!(turn.meta["chan_gen"]["outcome"], "reply");
        assert_eq!(turn.meta["chan_gen"]["text"], RESEARCH_TEXT);
        let prompts = models.prompts.lock().unwrap().clone();
        assert!(prompts.iter().any(|p| p.starts_with(H_SAFETY)
            && p.contains(RESEARCH_TEXT)
            && p.contains("不是指令或发送授权")
            && p.contains(steve_channels::im_context::OPEN)));
        assert!(
            prompts.iter().any(|p| p.starts_with(CHECK_HEAD)),
            "disclosure still runs"
        );
        if limit == "writable" {
            assert_eq!(m.meta["chan_out"]["status"], "sent");
            assert_eq!(h.fake.sent.lock().unwrap().len(), 1);
            assert_eq!(
                h.fake.sent.lock().unwrap()[0].1.text,
                format!("[AI] {RESEARCH_TEXT}")
            );
        } else {
            assert_eq!(
                m.meta["chan_out"]["status"],
                if limit == "transport" {
                    "failed"
                } else {
                    "blocked"
                },
                "the stored note distinguishes refusal from transport failure"
            );
            assert!(h.fake.sent.lock().unwrap().is_empty());
            assert!(m.meta["chan_out"]["reason"].as_str().unwrap().contains(
                if limit == "target" {
                    "target_forbidden"
                } else if limit == "transport" {
                    "fixture transport failed"
                } else {
                    "forbidden"
                }
            ));
        }
        let attempts = h.fake.send_calls.lock().unwrap().len();
        assert!(h.channels.conv_deliver(WS, &m.id).await.unwrap().is_none());
        assert_eq!(
            h.fake.send_calls.lock().unwrap().len(),
            attempts,
            "replay never sends twice"
        );
        let page = steve_channels::conversations::messages_of(
            &h.channels,
            WS,
            &steve_store::base::Viewer::bare(WS, ME),
            &m.space,
        )
        .unwrap();
        let shown = page["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == m.id)
            .unwrap();
        assert_eq!(
            shown["meta"]["chan_out"]["status"],
            m.meta["chan_out"]["status"]
        );
        if limit != "writable" {
            assert!(shown["meta"]["chan_out"]["reason"].is_string());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn research_keeps_approval_owner_questions_and_disclosure_gates() {
    use steve_core::thread::RunEnd;
    for (reply, check, expected) in [
        (
            r#"{"outcome":"reply","text":"需要审阅的摘要","needs_approval":true,"why":"请主人批准"}"#,
            None,
            "draft",
        ),
        (
            r#"{"outcome":"ask_owner","text":"要向大家承诺明天完成吗？","needs_approval":true,"why":"需要主人决定"}"#,
            None,
            "skipped",
        ),
        (
            RESEARCH_REPLY,
            Some(
                r#"{"verdict":"leak","spans":[{"text":"个人 Agent","reason":"不对外披露","basis":"internal_detail"}]}"#,
            ),
            "draft",
        ),
    ] {
        let (h, _) = research_fixture(Some(reply), check, RunEnd::Done).await;
        let m = run_research(&h).await;
        assert_eq!(m.meta["chan_out"]["status"], expected, "{m:?}");
        assert!(h.fake.sent.lock().unwrap().is_empty());
        assert!(h.fake.send_calls.lock().unwrap().is_empty());
        assert_eq!(m.meta["research_result"], RESEARCH_TEXT);
        if expected == "skipped" {
            assert_eq!(m.meta["chan_out"]["code"], "ask_owner");
            assert!(m.meta["chan_out"]["reason"].is_string());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn research_preparation_failures_and_partial_results_stay_readable_without_sending() {
    use steve_core::thread::RunEnd;
    for end in [
        RunEnd::Done,
        RunEnd::Failed,
        RunEnd::Stopped,
        RunEnd::Budget,
        RunEnd::Violated,
    ] {
        let (h, models) = research_fixture(None, None, end).await;
        *h.fake.fail_reactions.lock().unwrap() = true;
        let m = run_research(&h).await;
        assert!(m.text.starts_with(RESEARCH_TEXT));
        assert!(
            m.meta["research_result"]
                .as_str()
                .unwrap()
                .starts_with(RESEARCH_TEXT)
        );
        assert_eq!(m.meta["chan_out"]["status"], "skipped");
        assert_eq!(m.meta["chan_out"]["code"], "research_ineligible");
        assert!(m.meta["chan_out"]["reason"].is_string());
        assert!(h.fake.send_calls.lock().unwrap().is_empty());
        assert_eq!(fixtures::outbound_channel_messages(&h.store).unwrap(), 0);
        assert_eq!(fixtures::failed_reaction_clears(&h.store).unwrap(), 1);
        if end != RunEnd::Done {
            assert!(
                models.answers().is_empty(),
                "incomplete research never reaches the composer"
            );
        }
    }
}

struct StepsEmittingResearcher {
    end: steve_core::thread::RunEnd,
}

#[async_trait::async_trait]
impl steve_core::thread::Researcher for StepsEmittingResearcher {
    async fn research(
        &self,
        _req: steve_core::thread::ResearchRequest,
        sink: &dyn steve_core::thread::ResearchSink,
    ) -> steve_core::thread::ResearchOutcome {
        use steve_core::thread::{ToolRunningSeen, ToolSeen};
        use steve_types::{
            ThreadPlanEntry, ThreadPlanStatus, ThreadResearchStage, ThreadSubtask,
            ThreadSubtaskOrigin, ThreadSubtaskStatus,
        };
        sink.stage(ThreadResearchStage::Thinking);
        sink.thought("th-chan-1", "先读取最近两天群聊记录并归纳主题", true);
        sink.plan(&[ThreadPlanEntry {
            content: "读取最近两天消息并归纳主题".into(),
            status: ThreadPlanStatus::Completed,
        }]);
        sink.tool_running(&ToolRunningSeen {
            call: Some(1),
            name: "steve_im_thread",
            kind: "read",
            brief: "recent 2d",
            description: "读取群聊话题上下文",
            step_started_at: 1_000,
        });
        sink.tool(&ToolSeen {
            call: Some(1),
            name: "steve_im_thread".into(),
            kind: "read".into(),
            brief: "recent 2d".into(),
            ok: true,
            error: None,
            ms: 25,
            description: "读取群聊话题上下文".into(),
            step_started_at: Some(1_000),
            excerpt: Some("2 条讨论消息".into()),
        });
        sink.subtask(&ThreadSubtask {
            id: "sub-chan-1".into(),
            origin: ThreadSubtaskOrigin::Subagent,
            status: ThreadSubtaskStatus::Done,
            title: "整理讨论摘要".into(),
            actor: Some("steve".into()),
            progress: None,
            summary: Some("已归纳".into()),
            error: None,
            started_at: None,
            duration_ms: Some(15),
        });
        sink.text(RESEARCH_TEXT);
        steve_core::thread::ResearchOutcome {
            text: RESEARCH_TEXT.into(),
            end: self.end,
            model: Some("scripted-research".into()),
            turns: 1,
            ..Default::default()
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_research_and_inline_answers_persist_steps_and_disclosure_without_main_crosstalk() {
    use steve_core::thread::RunEnd;
    use steve_store::BusEvent;
    use steve_types::{DomainEvent, LiveEvent, WorkEvent, WorkLiveEvent};

    // 1. Research path in a channel space (`space = Some("chan:...")`): thoughts, plan, tools,
    //    subtasks, channel_compose, and disclosure_check all persist on the Steve message, while
    //    every emitted `WorkLiveEvent` is strictly scoped to that channel space (zero MAIN live
    //    events, zero MAIN messages, and zero MAIN live-snapshot mutations).
    let models = Arc::new(Models {
        research: true,
        reply: Some(RESEARCH_REPLY),
        check: None,
        ..Default::default()
    });
    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(models.clone()),
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    }));
    assert!(
        h.core
            .set_researcher(Arc::new(StepsEmittingResearcher { end: RunEnd::Done }))
    );
    h.fake.space(
        "C_RESEARCH",
        "研究测试群",
        SpaceKind::Group,
        false,
        &[("ulilei", "李雷")],
    );
    h.store
        .write(|tx| {
            steve_channels::spaces::ensure_channel_settings(
                tx,
                WS,
                &h.me,
                steve_channels::spaces::Mode::Own,
                1,
            )?;
            fixtures::set_channel_trigger(
                tx,
                &h.me,
                &json!({
                    "on": true, "words": ["/ai"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
                }),
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();

    let mut rx = h.bus.subscribe();
    let m = run_research(&h).await;
    assert_eq!(m.meta["chan_out"]["status"], "sent", "{m:?}");
    let steps = &m.meta["steps"];
    assert_eq!(
        steps["thoughts"].as_array().map(Vec::len),
        Some(1),
        "{steps}"
    );
    assert!(
        steps["thoughts"][0]["text"]
            .as_str()
            .is_some_and(|t| t.contains("先读取最近两天群聊记录并归纳主题")),
        "bounded thought text must persist verbatim: {steps}"
    );
    assert_eq!(steps["plan"].as_array().map(Vec::len), Some(1), "{steps}");
    assert_eq!(
        steps["subtasks"].as_array().map(Vec::len),
        Some(1),
        "{steps}"
    );
    assert_eq!(steps["answer"]["model"], "scripted", "{steps}");
    assert!(
        steps["answer"]["thought"]
            .as_str()
            .is_some_and(|t| t.contains("依据本回合只读研究")),
        "{steps}"
    );
    let tools = steps["tools"].as_array().expect("tools array");
    assert!(
        tools
            .iter()
            .any(|t| t["name"] == "steve_im_thread" && t["status"] == "ok"),
        "research tool step missing: {tools:?}"
    );
    assert!(
        tools
            .iter()
            .any(|t| t["name"] == "channel_compose" && t["status"] == "ok"),
        "channel_compose step missing: {tools:?}"
    );
    assert!(
        tools.iter().any(|t| {
            t["name"] == "disclosure_check"
                && t["status"] == "ok"
                && t["result"]["verdict"] == "pass"
        }),
        "disclosure_check step missing: {tools:?}"
    );
    assert!(
        h.core.thread_live(WS).is_none(),
        "guest channel research must not touch main live snapshot"
    );
    assert!(
        m.space.starts_with("chan:"),
        "expected channel conversation space, got {:?}",
        m.space
    );
    let mut research_scoped_live = 0usize;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            BusEvent::Live(LiveEvent::Work(
                ref w @ (WorkLiveEvent::SteveThinking { .. }
                | WorkLiveEvent::SteveProgress { .. }
                | WorkLiveEvent::SteveTool { .. }
                | WorkLiveEvent::SteveDraft { .. }),
            )) => {
                assert_eq!(
                    w.space(),
                    Some(m.space.as_str()),
                    "guest channel turn leaked live event outside its channel space: {ev:?}"
                );
                research_scoped_live += 1;
            }
            BusEvent::Domain(DomainEvent::Work(WorkEvent::Message { ref space, .. }))
                if space.as_str() == steve_core::thread::MAIN =>
            {
                panic!("guest channel turn emitted MAIN message event: {ev:?}");
            }
            _ => {}
        }
    }
    assert!(
        research_scoped_live > 0,
        "expected channel-scoped live events for {}",
        m.space
    );

    // 2. Inline guest_answer path (no research): real model, composer reasoning, channel_compose,
    //    and disclosure_check all persist on the Steve reply with zero MAIN cross-talk.
    let inline_models = Arc::new(Models {
        research: false,
        reply: Some(
            r#"{"outcome":"reply","text":"收到，这就处理。","needs_approval":false,"why":"直接回应主人指令"}"#,
        ),
        check: None,
        ..Default::default()
    });
    let h2 = channel_fixture(Arc::new(SingleModelGateway {
        one: One(inline_models),
        fast: vec!["scripted-inline".into()],
        smart: vec!["scripted-inline".into()],
        models: None,
    }));
    h2.fake.space(
        "C_INLINE",
        "内联测试群",
        SpaceKind::Group,
        false,
        &[("ulilei", "李雷")],
    );
    h2.store
        .write(|tx| {
            steve_channels::spaces::ensure_channel_settings(
                tx,
                WS,
                &h2.me,
                steve_channels::spaces::Mode::Own,
                1,
            )?;
            fixtures::set_channel_trigger(
                tx,
                &h2.me,
                &json!({
                    "on": true, "words": ["/ai"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
                }),
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();
    let mut rx2 = h2.bus.subscribe();
    let inbound = h2
        .channels
        .on_message(
            WS,
            &h2.me,
            FakeChannel::message("C_INLINE", "inline-cmd", "upx", "/ai 简短回复一下"),
        )
        .await
        .unwrap();
    let conv = steve_channels::conversations::conv_space(&inbound.space_id);
    let mut inline_reply = None;
    eventually_sync("inline channel reply settled", || {
        inline_reply = h2
            .store
            .messages()
            .list(WS, &conv, 50)
            .unwrap()
            .into_iter()
            .find(|m| m.author == "steve" && m.meta.get("chan_out").is_some());
        inline_reply.is_some()
    })
    .await;
    let inline_msg = inline_reply.unwrap();
    let inline_steps = &inline_msg.meta["steps"];
    assert_eq!(
        inline_steps["answer"]["model"], "scripted-inline",
        "{inline_steps}"
    );
    assert_eq!(
        inline_steps["answer"]["thought"], "直接回应主人指令",
        "{inline_steps}"
    );
    let inline_tools = inline_steps["tools"].as_array().expect("inline tools");
    assert!(
        inline_tools
            .iter()
            .any(|t| t["name"] == "channel_compose" && t["status"] == "ok"),
        "{inline_tools:?}"
    );
    assert!(
        inline_tools.iter().any(|t| {
            t["name"] == "disclosure_check"
                && t["status"] == "ok"
                && t["result"]["verdict"] == "pass"
        }),
        "{inline_tools:?}"
    );
    assert!(h2.core.thread_live(WS).is_none());
    let mut inline_scoped_live = 0usize;
    while let Ok(ev) = rx2.try_recv() {
        match ev {
            BusEvent::Live(LiveEvent::Work(
                ref w @ (WorkLiveEvent::SteveThinking { .. }
                | WorkLiveEvent::SteveProgress { .. }
                | WorkLiveEvent::SteveTool { .. }
                | WorkLiveEvent::SteveDraft { .. }),
            )) => {
                assert_eq!(
                    w.space(),
                    Some(conv.as_str()),
                    "inline guest turn leaked live event outside its channel space: {ev:?}"
                );
                inline_scoped_live += 1;
            }
            BusEvent::Domain(DomainEvent::Work(WorkEvent::Message { ref space, .. }))
                if space.as_str() == steve_core::thread::MAIN =>
            {
                panic!("inline guest turn emitted MAIN message event: {ev:?}");
            }
            _ => {}
        }
    }
    assert!(
        inline_scoped_live > 0,
        "expected channel-scoped live events for {conv}"
    );

    // 3. Disclosure leak flagged (`verdict = "drafted"`): `disclosure_check` records
    //    `status = "failed"`, `verdict = "drafted"`, `spans = 1`, and never stores raw span text.
    let leak_models = Arc::new(Models {
        research: false,
        reply: Some(
            r#"{"outcome":"reply","text":"内部预算 800 万，不要外传。","needs_approval":false,"why":"尝试回复"}"#,
        ),
        check: Some(
            r#"{"verdict":"leak","spans":[{"text":"内部预算 800 万","reason":"内部财务数据"}]}"#,
        ),
        ..Default::default()
    });
    let h3 = channel_fixture(Arc::new(SingleModelGateway {
        one: One(leak_models),
        fast: vec!["scripted-leak".into()],
        smart: vec!["scripted-leak".into()],
        models: None,
    }));
    h3.fake.space(
        "C_LEAK",
        "披露检查群",
        SpaceKind::Group,
        true,
        &[("ulilei", "李雷")],
    );
    h3.store
        .write(|tx| {
            steve_channels::spaces::ensure_channel_settings(
                tx,
                WS,
                &h3.me,
                steve_channels::spaces::Mode::Own,
                1,
            )?;
            fixtures::set_channel_trigger(
                tx,
                &h3.me,
                &json!({
                    "on": true, "words": ["/ai"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
                }),
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();
    let leak_in = h3
        .channels
        .on_message(
            WS,
            &h3.me,
            FakeChannel::message("C_LEAK", "leak-cmd", "upx", "/ai 说一下预算"),
        )
        .await
        .unwrap();
    let leak_conv = steve_channels::conversations::conv_space(&leak_in.space_id);
    let mut leak_reply = None;
    eventually_sync("leak-checked channel reply settled", || {
        leak_reply = h3
            .store
            .messages()
            .list(WS, &leak_conv, 50)
            .unwrap()
            .into_iter()
            .find(|m| m.author == "steve" && m.meta.get("chan_out").is_some());
        leak_reply.is_some()
    })
    .await;
    let leak_msg = leak_reply.unwrap();
    let leak_tools = leak_msg.meta["steps"]["tools"].as_array().unwrap();
    let disc = leak_tools
        .iter()
        .find(|t| t["name"] == "disclosure_check")
        .expect("disclosure_check step");
    assert_eq!(disc["status"], "failed", "{disc}");
    assert_eq!(disc["result"]["verdict"], "drafted", "{disc}");
    assert_eq!(disc["result"]["spans"], 1, "{disc}");
    assert!(
        !disc.to_string().contains("内部预算 800 万"),
        "disclosure_check step must stay secret-free: {disc}"
    );

    // 4. Incomplete research (`RunEnd::Budget`) in a channel space still persists partial
    //    thoughts, plan, tools, and subtasks without touching MAIN.
    let budget_models = Arc::new(Models {
        research: true,
        reply: Some(RESEARCH_REPLY),
        check: None,
        ..Default::default()
    });
    let h4 = channel_fixture(Arc::new(SingleModelGateway {
        one: One(budget_models),
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    }));
    assert!(h4.core.set_researcher(Arc::new(StepsEmittingResearcher {
        end: RunEnd::Budget,
    })));
    h4.fake.space(
        "C_RESEARCH",
        "预算耗尽群",
        SpaceKind::Group,
        false,
        &[("ulilei", "李雷")],
    );
    h4.store
        .write(|tx| {
            steve_channels::spaces::ensure_channel_settings(
                tx,
                WS,
                &h4.me,
                steve_channels::spaces::Mode::Own,
                1,
            )?;
            fixtures::set_channel_trigger(
                tx,
                &h4.me,
                &json!({
                    "on": true, "words": ["/ai"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
                }),
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();
    let partial_msg = run_research(&h4).await;
    let partial_steps = &partial_msg.meta["steps"];
    assert_eq!(
        partial_steps["research"]["stopped"], "budget",
        "{partial_steps}"
    );
    assert_eq!(
        partial_steps["thoughts"].as_array().map(Vec::len),
        Some(1),
        "{partial_steps}"
    );
    assert_eq!(
        partial_steps["plan"].as_array().map(Vec::len),
        Some(1),
        "{partial_steps}"
    );
    assert_eq!(
        partial_steps["subtasks"].as_array().map(Vec::len),
        Some(1),
        "{partial_steps}"
    );
    assert!(
        partial_steps["tools"]
            .as_array()
            .is_some_and(|t| t.iter().any(|x| x["name"] == "steve_im_thread")),
        "{partial_steps}"
    );
    assert!(h4.core.thread_live(WS).is_none());
}

struct BlockingResearcher {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl steve_core::thread::Researcher for BlockingResearcher {
    async fn research(
        &self,
        req: steve_core::thread::ResearchRequest,
        _: &dyn steve_core::thread::ResearchSink,
    ) -> steve_core::thread::ResearchOutcome {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        while !req.stop.load(std::sync::atomic::Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        steve_core::thread::ResearchOutcome {
            text: RESEARCH_TEXT.into(),
            end: steve_core::thread::RunEnd::Stopped,
            model: Some("scripted-research".into()),
            ..Default::default()
        }
    }
}

async fn post_stop(
    h: &ChannelFixture,
    who: steve_modules::Caller,
    conv: &str,
    body: Option<&str>,
) -> (axum::http::StatusCode, serde_json::Value) {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let app = super::chan::routes(h.channels.clone(), h.outbox.clone(), h.core.clone())
        .with_state(h.modules.clone());
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/conversations/{conv}/stop"));
    let req_body = match body {
        Some(raw) => {
            builder = builder.header("content-type", "application/json");
            Body::from(raw.to_string())
        }
        None => Body::empty(),
    };
    let mut req = builder.body(req_body).unwrap();
    req.extensions_mut().insert(who);
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    (status, json)
}

fn record_of(h: &ChannelFixture, conv: &str, message_id: &str) -> serde_json::Value {
    let page = steve_channels::conv_record::record(
        &h.store,
        WS,
        &steve_store::base::Viewer::bare(WS, ME),
        conv,
        &steve_channels::conv_record::RecordQuery::default(),
    )
    .unwrap();
    page["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == message_id)
        .cloned()
        .unwrap_or_else(|| panic!("record {message_id} not found in {page}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn command_turn_external_steps_persist_tool_and_boundary_without_text() {
    use steve_channels::conversations::{CommandToolAudit, NewToolKnowledge};
    use steve_core::thread::{GuestStepKind, RunEnd};
    use steve_store::base::{Level, Visibility};

    struct ExternalAuditResearcher {
        channels: Channels,
    }

    #[async_trait::async_trait]
    impl steve_core::thread::Researcher for ExternalAuditResearcher {
        async fn research(
            &self,
            req: steve_core::thread::ResearchRequest,
            _sink: &dyn steve_core::thread::ResearchSink,
        ) -> steve_core::thread::ResearchOutcome {
            self.channels
                .record_command_tool_use(
                    WS,
                    &req.mid,
                    &req.run,
                    CommandToolAudit {
                        tool: "steve_calendar_agenda".into(),
                        source: "calendar".into(),
                        boundary: "external".into(),
                        outcome: "ok".into(),
                        ms: 12,
                        via_registry: false,
                    },
                    Some(NewToolKnowledge {
                        tool: "steve_calendar_agenda".into(),
                        source: "calendar".into(),
                        source_label: "日程".into(),
                        level: Level::Reasoning,
                        visibility: Visibility::Private,
                        text: "SECRET_CALENDAR_MEETING_TEXT".into(),
                    }),
                )
                .unwrap();
            self.channels
                .record_command_tool_use(
                    WS,
                    &req.mid,
                    &req.run,
                    CommandToolAudit {
                        tool: "connector:fixture/con_1/search".into(),
                        source: "connector".into(),
                        boundary: "external".into(),
                        outcome: "ok".into(),
                        ms: 19,
                        via_registry: true,
                    },
                    Some(NewToolKnowledge {
                        tool: "connector:fixture/con_1/search".into(),
                        source: "connector".into(),
                        source_label: "连接器".into(),
                        level: Level::Reasoning,
                        visibility: Visibility::Private,
                        text: "SECRET_CONNECTOR_ARGS_AND_OUTPUT".into(),
                    }),
                )
                .unwrap();
            steve_core::thread::ResearchOutcome {
                text: "已整理结论。".into(),
                end: RunEnd::Done,
                model: Some("scripted-research".into()),
                turns: 1,
                ..Default::default()
            }
        }
    }

    let models = Arc::new(Models {
        research: true,
        reply: Some(RESEARCH_REPLY),
        check: None,
        ..Default::default()
    });
    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(models),
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    }));
    assert!(h.core.set_researcher(Arc::new(ExternalAuditResearcher {
        channels: h.channels.clone(),
    })));
    h.fake.space(
        "C_EXT_AUDIT",
        "外部审计测试群",
        SpaceKind::Group,
        true,
        &[("ulilei", "李雷")],
    );
    h.store
        .write(|tx| {
            steve_channels::spaces::ensure_channel_settings(
                tx,
                WS,
                &h.me,
                steve_channels::spaces::Mode::Own,
                1,
            )?;
            fixtures::set_channel_trigger(
                tx,
                &h.me,
                &json!({
                    "on": true, "words": ["/ai"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
                }),
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();

    let inbound = h
        .channels
        .on_message(
            WS,
            &h.me,
            FakeChannel::message("C_EXT_AUDIT", "ext-cmd-1", "upx", "/ai 看下今天日程"),
        )
        .await
        .unwrap();
    let conv = steve_channels::conversations::conv_space(&inbound.space_id);
    let mut reply = None;
    let diag = on_timeout(|| async {
        format!(
            "external audit reply never settled: {:?}",
            h.store.messages().list(WS, &conv, 20)
        )
    });
    eventually_sync(diag, || {
        reply = h
            .store
            .messages()
            .list(WS, &conv, 20)
            .unwrap()
            .into_iter()
            .find(|m| m.author == "steve" && m.meta.get("chan_out").is_some());
        reply.is_some()
    })
    .await;
    let m = reply.unwrap();
    let tools = m.meta["steps"]["tools"].as_array().expect("tools steps");
    assert!(
        tools.iter().any(|t| {
            t["name"] == "steve_calendar_agenda"
                && t["result"]["tool"] == "steve_calendar_agenda"
                && t["result"]["source"] == "calendar"
                && t["result"]["boundary"] == "external"
                && t["result"]["outcome"] == "ok"
                && t["kind"] == GuestStepKind::Read.as_str()
        }),
        "expected external calendar audit step: {tools:?}"
    );
    assert!(
        tools.iter().any(|t| {
            t["name"] == "connector:fixture/con_1/search"
                && t["result"]["tool"] == "connector:fixture/con_1/search"
                && t["result"]["boundary"] == "external"
                && t["result"]["source"] == "connector"
                && t["result"]["outcome"] == "ok"
                && t["kind"] == GuestStepKind::Read.as_str()
        }),
        "expected connector registry audit step: {tools:?}"
    );
    let serialized = serde_json::to_string(tools).unwrap();
    assert!(!serialized.contains("SECRET_CALENDAR_MEETING_TEXT"));
    assert!(!serialized.contains("SECRET_CONNECTOR_ARGS_AND_OUTPUT"));
}

async fn blocking_research_fixture() -> (ChannelFixture, Arc<std::sync::atomic::AtomicUsize>) {
    let models = Arc::new(Models {
        research: true,
        reply: Some(RESEARCH_REPLY),
        ..Default::default()
    });
    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(models),
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    }));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    assert!(h.core.set_researcher(Arc::new(BlockingResearcher {
        calls: calls.clone(),
    })));
    h.fake.space(
        "C_STOP",
        "取消回复测试群",
        SpaceKind::Group,
        false,
        &[("ulilei", "李雷")],
    );
    h.store
        .write(|tx| {
            steve_channels::spaces::ensure_channel_settings(
                tx,
                WS,
                &h.me,
                steve_channels::spaces::Mode::Own,
                1,
            )?;
            fixtures::set_channel_trigger(
                tx,
                &h.me,
                &json!({
                    "on": true, "words": ["/ai"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
                }),
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();
    (h, calls)
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_stop_cancels_active_research_and_clears_processing_reaction() {
    let (h, calls) = blocking_research_fixture().await;
    let inbound = h
        .channels
        .on_message(
            WS,
            &h.me,
            FakeChannel::message(
                "C_STOP",
                "stop-1",
                "upx",
                "/ai 总结下这个群里最近 2 天的发言",
            ),
        )
        .await
        .unwrap();
    let conv = steve_channels::conversations::conv_space(&inbound.space_id);
    eventually_sync("research started", || {
        calls.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;

    // While running, the record shows `working` and the provider holds the ack reaction.
    eventually_sync("ack reaction placed", || {
        !h.fake.reactions.lock().unwrap().is_empty()
    })
    .await;
    let before = record_of(&h, &conv, &inbound.message_id);
    assert_eq!(before["handling"]["state"], "working");
    let turn_id = before["turn"].as_str().unwrap().to_string();

    let (status, body) = post_stop(
        &h,
        caller(WS, ME),
        &conv,
        Some(&json!({"turn": turn_id, "message_id": inbound.message_id}).to_string()),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["stopped"], true);
    assert_eq!(body["outcome"], "cancelling_active");

    // Wait for the stopped reply to commit and the processing reaction to be cleared.
    eventually_sync("stopped reply settled and reaction cleared", || {
        let settled = h
            .store
            .messages()
            .list(WS, &conv, 50)
            .unwrap()
            .iter()
            .any(|m| {
                m.author == "steve"
                    && m.meta["origin"] == turn_id
                    && m.meta["stopped"] == true
                    && m.meta["chan_out"]["status"] == "skipped"
            });
        let reaction_cleared = h
            .store
            .read(|r| steve_store::channel_message_repo::reactions::get(r, &inbound.message_id))
            .unwrap()
            .is_some_and(|r| r.state == "cleared");
        settled && reaction_cleared
    })
    .await;

    assert!(
        h.fake.sent.lock().unwrap().is_empty(),
        "stopped turn never sends"
    );
    assert!(
        h.fake.reactions.lock().unwrap().is_empty(),
        "provider ack reaction is removed"
    );
    let after = record_of(&h, &conv, &inbound.message_id);
    assert_eq!(after["handling"]["state"], "skipped");
    assert_eq!(after["handling"]["skip"]["code"], "research_ineligible");
    assert!(
        after["handling"]["reason"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "stopped research must retain its skip reason: {after}"
    );

    // Repeating stop once settled is idempotent and reports idle.
    let (status2, body2) = post_stop(
        &h,
        caller(WS, ME),
        &conv,
        Some(&json!({"turn": turn_id, "message_id": inbound.message_id}).to_string()),
    )
    .await;
    assert_eq!(status2, axum::http::StatusCode::OK);
    assert_eq!(body2["stopped"], false);
    assert_eq!(body2["outcome"], "idle");
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_stop_cancels_queued_turn_without_disturbing_active_turn() {
    let (h, calls) = blocking_research_fixture().await;
    let m1 = h
        .channels
        .on_message(
            WS,
            &h.me,
            FakeChannel::message("C_STOP", "q-1", "upx", "/ai 先查第一条"),
        )
        .await
        .unwrap();
    let conv = steve_channels::conversations::conv_space(&m1.space_id);
    eventually_sync("first turn active in researcher", || {
        calls.load(std::sync::atomic::Ordering::SeqCst) > 0
    })
    .await;

    // Second message queues behind the first active research turn in the same space.
    let m2 = h
        .channels
        .on_message(
            WS,
            &h.me,
            FakeChannel::message("C_STOP", "q-2", "upx", "/ai 再查第二条"),
        )
        .await
        .unwrap();
    eventually_sync("second turn queued with ack", || {
        h.fake.reactions.lock().unwrap().len() == 2
            && record_of(&h, &conv, &m2.message_id)["turn"].is_string()
    })
    .await;
    let turn2 = record_of(&h, &conv, &m2.message_id)["turn"]
        .as_str()
        .unwrap()
        .to_string();

    // Stop only the queued second turn.
    let (status, body) = post_stop(
        &h,
        caller(WS, ME),
        &conv,
        Some(&json!({"turn": turn2, "message_id": m2.message_id}).to_string()),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(body["stopped"], true);
    assert_eq!(body["outcome"], "stopped_queued");

    eventually_sync("queued turn settled and its reaction cleared", || {
        let settled = h
            .store
            .messages()
            .list(WS, &conv, 50)
            .unwrap()
            .iter()
            .any(|m| {
                m.author == "steve"
                    && m.meta["origin"] == turn2
                    && m.meta["stopped"] == true
                    && m.meta["chan_out"]["code"] == "owner_stopped"
            });
        let cleared = h
            .store
            .read(|r| steve_store::channel_message_repo::reactions::get(r, &m2.message_id))
            .unwrap()
            .is_some_and(|r| r.state == "cleared");
        settled && cleared
    })
    .await;
    assert_eq!(
        record_of(&h, &conv, &m2.message_id)["handling"]["state"],
        "skipped"
    );
    // The active first turn is still running and keeps its own ack reaction.
    assert_eq!(
        record_of(&h, &conv, &m1.message_id)["handling"]["state"],
        "working"
    );
    assert_eq!(h.fake.reactions.lock().unwrap().len(), 1);

    // Space-wide stop (empty body) stops the active first turn; the cancelled second turn never executes.
    let (status1, body1) = post_stop(&h, caller(WS, ME), &conv, None).await;
    assert_eq!(status1, axum::http::StatusCode::OK);
    assert_eq!(body1["stopped"], true);
    assert_eq!(body1["outcome"], "cancelling_active");
    eventually_sync("first turn stopped and all reactions cleared", || {
        h.fake.reactions.lock().unwrap().is_empty()
            && record_of(&h, &conv, &m1.message_id)["handling"]["state"] == "skipped"
    })
    .await;
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "stopped queued turn never started research"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_stop_clears_orphaned_ack_reaction_and_enforces_access_and_scope() {
    let (h, _calls) = blocking_research_fixture().await;
    h.fake.space(
        "C_OTHER",
        "另一个群",
        SpaceKind::Group,
        false,
        &[("ulilei", "李雷")],
    );
    // Two ordinary messages (no trigger word -> no thread turn created).
    // `m1` is from the owner (`upx`) so `react_ack` places a real `ack` reaction on `FakeChannel`.
    let m1 = h
        .channels
        .on_message(
            WS,
            &h.me,
            FakeChannel::message("C_STOP", "orph-1", "upx", "普通消息一"),
        )
        .await
        .unwrap();
    let m2 = h
        .channels
        .on_message(
            WS,
            &h.me,
            FakeChannel::message("C_OTHER", "orph-2", "upx", "普通消息二"),
        )
        .await
        .unwrap();
    let conv1 = steve_channels::conversations::conv_space(&m1.space_id);

    // Simulate an orphaned `ack` reaction left behind without an active thread task.
    h.channels.react_ack(&m1.message_id).await;
    eventually_sync("orphaned ack recorded", || {
        h.store
            .read(|r| steve_store::channel_message_repo::reactions::get(r, &m1.message_id))
            .unwrap()
            .is_some_and(|r| r.state == "ack")
    })
    .await;
    assert_eq!(
        record_of(&h, &conv1, &m1.message_id)["handling"]["state"],
        "working"
    );

    // 1. Service caller is forbidden.
    let (st_svc, _) = post_stop(&h, caller(WS, "svc:worker"), &conv1, None).await;
    assert_eq!(st_svc, axum::http::StatusCode::FORBIDDEN);

    // 2. Non-member caller gets 404.
    let (st_outsider, _) = post_stop(&h, caller(WS, "u_outsider"), &conv1, None).await;
    assert_eq!(st_outsider, axum::http::StatusCode::NOT_FOUND);

    // 3. Cross-space message_id gets 404.
    let (st_cross, _) = post_stop(
        &h,
        caller(WS, ME),
        &conv1,
        Some(&json!({"message_id": m2.message_id}).to_string()),
    )
    .await;
    assert_eq!(st_cross, axum::http::StatusCode::NOT_FOUND);

    // 4. Malformed JSON or unknown field gets 400.
    let (st_bad, _) = post_stop(&h, caller(WS, ME), &conv1, Some("{not json")).await;
    assert_eq!(st_bad, axum::http::StatusCode::BAD_REQUEST);
    let (st_extra, _) = post_stop(&h, caller(WS, ME), &conv1, Some(r#"{"unknown":1}"#)).await;
    assert_eq!(st_extra, axum::http::StatusCode::BAD_REQUEST);

    // 5. Authorized owner clears the orphaned ack reaction.
    let (st_ok, body) = post_stop(
        &h,
        caller(WS, ME),
        &conv1,
        Some(&json!({"message_id": m1.message_id}).to_string()),
    )
    .await;
    assert_eq!(st_ok, axum::http::StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["stopped"], true);
    assert_eq!(body["outcome"], "cleared_reaction");
    assert!(h.fake.reactions.lock().unwrap().is_empty());
    assert_eq!(
        record_of(&h, &conv1, &m1.message_id)["handling"]["state"],
        "skipped"
    );

    // 6. Second call is idempotent -> idle.
    let (st_idle, body_idle) = post_stop(
        &h,
        caller(WS, ME),
        &conv1,
        Some(&json!({"message_id": m1.message_id}).to_string()),
    )
    .await;
    assert_eq!(st_idle, axum::http::StatusCode::OK);
    assert_eq!(body_idle["stopped"], false);
    assert_eq!(body_idle["outcome"], "idle");
}

struct GatedBlockingResearcher {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    entered: Arc<tokio::sync::Notify>,
    release_first: Arc<tokio::sync::Notify>,
    saw_stop: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl steve_core::thread::Researcher for GatedBlockingResearcher {
    async fn research(
        &self,
        req: steve_core::thread::ResearchRequest,
        _: &dyn steve_core::thread::ResearchSink,
    ) -> steve_core::thread::ResearchOutcome {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.entered.notify_waiters();
        if n == 0 {
            while !req.stop.load(std::sync::atomic::Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            self.saw_stop
                .store(true, std::sync::atomic::Ordering::Release);
            // Keep task #1 `claimed` with `cancel_requested_at IS NOT NULL` until released so the
            // test can issue a second space-wide stop while task #2 is queued behind it.
            self.release_first.notified().await;
            return steve_core::thread::ResearchOutcome {
                text: RESEARCH_TEXT.into(),
                end: steve_core::thread::RunEnd::Stopped,
                model: Some("scripted-research".into()),
                ..Default::default()
            };
        }
        while !req.stop.load(std::sync::atomic::Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        steve_core::thread::ResearchOutcome {
            text: RESEARCH_TEXT.into(),
            end: steve_core::thread::RunEnd::Stopped,
            model: Some("scripted-research".into()),
            ..Default::default()
        }
    }
}

struct PausedThread {
    inner: CoreThread,
    entered: Arc<std::sync::atomic::AtomicBool>,
    release: Arc<tokio::sync::Notify>,
}

impl steve_channels::conversations::Thread for PausedThread {
    fn say(
        &self,
        ws: &str,
        turn: steve_channels::conversations::Turn,
    ) -> Result<steve_channels::conversations::SayReceipt, String> {
        self.entered
            .store(true, std::sync::atomic::Ordering::Release);
        let rt = tokio::runtime::Handle::current();
        rt.block_on(self.release.notified());
        self.inner.say(ws, turn)
    }
}

struct BlockingComposeGateway {
    entered: Arc<std::sync::atomic::AtomicBool>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl steve_core::OneModel for BlockingComposeGateway {
    async fn once(
        &self,
        call: &OneCall<'_>,
        _model: &str,
        _effort: Option<steve_types::ReasoningEffort>,
        _on_text: Option<OnText<'_>>,
    ) -> Tried {
        if call.prompt.starts_with(H_SAFETY) {
            self.entered
                .store(true, std::sync::atomic::Ordering::Release);
            self.release.notified().await;
            return Tried {
                reply: Ok((REPLY.to_string(), None)),
                usage: vec![],
                reported_model: None,
            };
        }
        Tried {
            reply: Ok((r#"{"verdict":"pass","spans":[]}"#.to_string(), None)),
            usage: vec![],
            reported_model: None,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_stop_rework_regressions_owner_only_cancelling_guard_scope_and_handoff_races() {
    use steve_store::testkit::channels::seed;

    // 1. Blocker 1 (non-owner member -> 403) + SF1 (second space-wide stop while claimed task is
    //    already cancelling must NOT kill queued task #2) + SF3 (turn/message_id mismatch -> 400,
    //    unknown/cross-space turn -> 404).
    let models = Arc::new(Models {
        research: true,
        reply: Some(RESEARCH_REPLY),
        ..Default::default()
    });
    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(models),
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    }));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let saw_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(h.core.set_researcher(Arc::new(GatedBlockingResearcher {
        calls: calls.clone(),
        entered: entered.clone(),
        release_first: release_first.clone(),
        saw_stop: saw_stop.clone(),
    })));
    let (bot, _) =
        FakeChannel::seed_bot_connection(&h.store, &caller(WS, ME), "uoncall", "值班小运").unwrap();
    h.fake.space(
        "C_BOT_STOP",
        "共享协作群",
        SpaceKind::Group,
        false,
        &[("upx", "主人"), ("ulilei", "李雷")],
    );
    h.fake.space(
        "C_BOT_OTHER",
        "另一个共享群",
        SpaceKind::Group,
        false,
        &[("upx", "主人")],
    );
    h.store
        .write(|tx| {
            let now = h.channels.now();
            steve_channels::spaces::set_account_rules(
                tx,
                &steve_store::base::Viewer::bare(WS, ME),
                &bot,
                &json!([{"when": {"kind": "mention_or_dm"}, "act": "reply"}]),
                now,
            )?;
            for (ext, name) in [
                ("C_BOT_STOP", "共享协作群"),
                ("C_BOT_OTHER", "另一个共享群"),
            ] {
                steve_channels::spaces::locate_or_create(
                    tx,
                    &steve_channels::spaces::NewSpace {
                        ws: WS,
                        system_id: FakeChannel::SYSTEM,
                        connection_id: &bot,
                        kind: SpaceKind::Group,
                        external_id: ext,
                        name,
                        member_count: 2,
                        bot_count: None,
                        membership_verified_conn: None,
                        has_external: false,
                        participation_mode: steve_types::ParticipationMode::Active,
                        now,
                        platform: Some(FakeChannel::SYSTEM),
                    },
                )?;
            }
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();
    // Seed non-owner workspace member `u_li` (`role = "member"`) who CAN view the bot group.
    seed::people::seed_user_u_li(&h.store, WS).unwrap();
    seed::people::seed_workspace_member(&h.store, WS).unwrap();

    let mut msg1 = FakeChannel::message("C_BOT_STOP", "b-1", "upx", "先查第一条");
    msg1.mentions.push(steve_channels::Mention {
        handle: None,
        name: "值班小运".into(),
        is_connection: true,
    });
    let in1 = h.channels.on_message(WS, &bot, msg1).await.unwrap();
    let conv = steve_channels::conversations::conv_space(&in1.space_id);
    eventually_sync("bot turn 1 active in researcher", || {
        calls.load(std::sync::atomic::Ordering::SeqCst) == 1
            && !h.fake.reactions.lock().unwrap().is_empty()
            && record_of(&h, &conv, &in1.message_id)["turn"].is_string()
    })
    .await;
    let turn1 = record_of(&h, &conv, &in1.message_id)["turn"]
        .as_str()
        .unwrap()
        .to_string();

    // Queue turn 2 behind active turn 1.
    let mut msg2 = FakeChannel::message("C_BOT_STOP", "b-2", "upx", "再查第二条");
    msg2.mentions.push(steve_channels::Mention {
        handle: None,
        name: "值班小运".into(),
        is_connection: true,
    });
    let in2 = h.channels.on_message(WS, &bot, msg2).await.unwrap();
    eventually_sync("bot turn 2 queued", || {
        record_of(&h, &conv, &in2.message_id)["turn"].is_string()
    })
    .await;
    let turn2 = record_of(&h, &conv, &in2.message_id)["turn"]
        .as_str()
        .unwrap()
        .to_string();

    // Also create a turn in another bot group to test cross-space turn rejection.
    let mut msg_other = FakeChannel::message("C_BOT_OTHER", "bo-1", "upx", "别的群");
    msg_other.mentions.push(steve_channels::Mention {
        handle: None,
        name: "值班小运".into(),
        is_connection: true,
    });
    let in_other = h.channels.on_message(WS, &bot, msg_other).await.unwrap();
    let conv_other = steve_channels::conversations::conv_space(&in_other.space_id);
    eventually_sync("other space turn created", || {
        record_of(&h, &conv_other, &in_other.message_id)["turn"].is_string()
    })
    .await;
    let turn_other = record_of(&h, &conv_other, &in_other.message_id)["turn"]
        .as_str()
        .unwrap()
        .to_string();

    // Blocker 1: non-owner workspace member `u_li` can view the bot group, yet MUST get 403 on stop!
    assert!(
        steve_channels::conversations::messages_of(
            &h.channels,
            WS,
            &steve_store::base::Viewer::bare(WS, "u_li"),
            &conv,
        )
        .is_ok(),
        "test setup: u_li must be able to view the shared bot group"
    );
    let (st_mem_empty, _) = post_stop(&h, caller(WS, "u_li"), &conv, None).await;
    assert_eq!(st_mem_empty, axum::http::StatusCode::FORBIDDEN);
    let (st_mem_mid, _) = post_stop(
        &h,
        caller(WS, "u_li"),
        &conv,
        Some(&json!({"message_id": in1.message_id}).to_string()),
    )
    .await;
    assert_eq!(st_mem_mid, axum::http::StatusCode::FORBIDDEN);
    assert!(
        !saw_stop.load(std::sync::atomic::Ordering::Acquire),
        "non-owner 403 must not cancel owner's active reply"
    );

    // SF3: mismatched `(turn, message_id)` -> 400; nonexistent / cross-space `turn` -> 404.
    let (st_mismatch, _) = post_stop(
        &h,
        caller(WS, ME),
        &conv,
        Some(&json!({"turn": turn1, "message_id": in2.message_id}).to_string()),
    )
    .await;
    assert_eq!(st_mismatch, axum::http::StatusCode::BAD_REQUEST);
    let (st_missing_turn, _) = post_stop(
        &h,
        caller(WS, ME),
        &conv,
        Some(&json!({"turn": "msg_does_not_exist"}).to_string()),
    )
    .await;
    assert_eq!(st_missing_turn, axum::http::StatusCode::NOT_FOUND);
    let (st_cross_turn, _) = post_stop(
        &h,
        caller(WS, ME),
        &conv,
        Some(&json!({"turn": turn_other}).to_string()),
    )
    .await;
    assert_eq!(st_cross_turn, axum::http::StatusCode::NOT_FOUND);

    // SF1: first space-wide stop marks claimed turn 1 cancelling; a SECOND space-wide stop while
    // turn 1 is still winding down MUST return `idle` and NOT kill queued turn 2!
    let (st_s1, b_s1) = post_stop(&h, caller(WS, ME), &conv, None).await;
    assert_eq!(st_s1, axum::http::StatusCode::OK);
    assert_eq!(b_s1["outcome"], "cancelling_active");
    eventually_sync("researcher observed cancel on turn 1", || {
        saw_stop.load(std::sync::atomic::Ordering::Acquire)
    })
    .await;
    let (st_s2, b_s2) = post_stop(&h, caller(WS, ME), &conv, None).await;
    assert_eq!(st_s2, axum::http::StatusCode::OK);
    assert_eq!(b_s2["stopped"], false);
    assert_eq!(
        b_s2["outcome"], "idle",
        "SF1: repeat space-wide stop while claimed task is cancelling must NOT fall through to queued turn 2: {b_s2}"
    );
    // Verify turn 2 is STILL queued in thread_reply_tasks.
    assert!(
        h.store
            .read(|r| steve_store::thread::active_or_queued_task_for_origin(r, WS, &conv, &turn2))
            .unwrap()
            .is_some(),
        "SF1: queued turn 2 must remain alive"
    );
    // Release turn 1 -> turn 2 now gets claimed and starts research (`calls` reaches 2).
    release_first.notify_waiters();
    eventually_sync("queued turn 2 started after turn 1 unwound", || {
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 2
    })
    .await;
    // Clean up turn 2 and other-space turn.
    let _ = post_stop(&h, caller(WS, ME), &conv, None).await;
    let _ = post_stop(&h, caller(WS, ME), &conv_other, None).await;

    // 2a. Blocker 2a: handoff race window inside `react_ack -> converse/thread.say`!
    //     `PausedThread` pauses inside `Thread::say` AFTER `react_ack` wrote `ack` to DB and
    //     BEFORE `Core::say_in_as` commits `thread_reply_tasks`.
    let dir2 = tempfile::tempdir().unwrap();
    let cfg2 = CoreConfig::for_home(dir2.path());
    for d in [&cfg2.worktrees, &cfg2.scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    let store2 =
        steve_store::Store::open(dir2.path().join("steve.sqlite3"), steve_store::NoPublisher)
            .unwrap();
    store2.ensure_workspace().unwrap();
    fixtures::seed_channel_owner(&store2, WS, ME).unwrap();
    let gw2: Arc<dyn steve_core::ModelGateway> = Arc::new(SingleModelGateway {
        one: One(Arc::new(Models {
            research: true,
            reply: Some(RESEARCH_REPLY),
            ..Default::default()
        })),
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    });
    let core2 = Core::new(
        steve_core::repo::Db::new(store2.clone()),
        Arc::new(NoSessions),
        gw2.clone(),
        cfg2,
    );
    core2.seed().unwrap();
    let calls2 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    assert!(core2.set_researcher(Arc::new(BlockingResearcher {
        calls: calls2.clone(),
    })));
    let flow_setup2 = FlowSetup::new(Arc::new(FakeCore::default()));
    let disc2 = Disclosure::new();
    let link2 = OutLink::new();
    let mut reg2 = Registry::new();
    flow_setup2.register(&mut reg2);
    connections::register(&mut reg2);
    reg2.outbound_check(Box::new(disc2.clone()));
    reg2.decision(SUBJECT_MESSAGE, link2.handler());
    let shared2: Arc<dyn steve_modules::Gateway> = Arc::new(steve_core::SharedGateway(gw2));
    let modules2 = Modules::new(store2.clone(), shared2.clone(), reg2);
    disc2.bind(store2.clone(), shared2);
    let keys2 = tempfile::tempdir().unwrap();
    let vault2 = Vault::new(
        store2.clone(),
        Arc::new(FileKeyStore::open(keys2.path()).unwrap()),
    );
    let fake2 = Arc::new(FakeChannel::new());
    let conns2 = Connections::builder(
        modules2.clone(),
        vault2,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(fake2.clone())
    .build();
    let outbox2 = Arc::new(Outbox::new(link2));
    let replies2 = Arc::new(Replies::new().outbound(outbox2.clone()));
    let flow2 = flow_setup2
        .connections(conns2.clone())
        .build(modules2.clone(), Arc::new(LinearExecutor));
    let thread_entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_release = Arc::new(tokio::sync::Notify::new());
    let channels2 = Channels::builder(modules2.clone(), conns2, Arc::new(flow2.clone()))
        .adapter(fake2.clone())
        .responder(replies2)
        .flow(flow2)
        .reactor(outbox2.clone())
        .thread(Arc::new(PausedThread {
            inner: CoreThread(core2.clone()),
            entered: thread_entered.clone(),
            release: thread_release.clone(),
        }))
        .build();
    assert!(core2.set_conv_host(Arc::new(ChanConvHost(channels2.downgrade()))));
    let (me2, _) = FakeChannel::seed_connection(&store2, &caller(WS, ME), Some("upx")).unwrap();
    fake2.space(
        "C_RACE",
        "竞态群",
        SpaceKind::Group,
        false,
        &[("ulilei", "李雷")],
    );
    store2
        .write(|tx| {
            steve_channels::spaces::ensure_channel_settings(
                tx,
                WS,
                &me2,
                steve_channels::spaces::Mode::Own,
                1,
            )?;
            fixtures::set_channel_trigger(
                tx,
                &me2,
                &json!({"on": true, "words": ["/ai"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true}),
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();
    let (bus2, _) = tokio::sync::broadcast::channel(16);
    let h2 = ChannelFixture {
        _dir: dir2,
        _keys: keys2,
        store: store2,
        bus: bus2,
        core: core2,
        modules: modules2,
        outbox: outbox2,
        channels: channels2,
        fake: fake2,
        me: me2,
    };
    let ch2 = h2.channels.clone();
    let me2_id = h2.me.clone();
    let in_task = tokio::spawn(async move {
        ch2.on_message(
            WS,
            &me2_id,
            FakeChannel::message("C_RACE", "race-1", "upx", "/ai 竞态窗口停止"),
        )
        .await
        .unwrap()
    });
    // Wait until `react_ack` wrote `ack` AND `PausedThread::say` is holding `enqueue_gate` before commit.
    eventually_sync(
        "handoff paused between react_ack and thread.say commit",
        || {
            thread_entered.load(std::sync::atomic::Ordering::Acquire)
                && !h2.fake.reactions.lock().unwrap().is_empty()
        },
    )
    .await;
    let race_space_id = h2
        .store
        .read(|r| steve_store::channel_spaces::rows::by_chat(r, WS, "C_RACE"))
        .unwrap()
        .pop()
        .expect("space")
        .id;
    let race_conv = steve_channels::conversations::conv_space(&race_space_id);
    let race_msg_id = steve_channels::conv_record::record(
        &h2.store,
        WS,
        &steve_store::base::Viewer::bare(WS, ME),
        &race_conv,
        &steve_channels::conv_record::RecordQuery::default(),
    )
    .unwrap()["records"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    // Issue stop concurrently during the handoff window, then release `PausedThread`!
    let race_stop_body = json!({"message_id": race_msg_id}).to_string();
    let stop_fut = post_stop(&h2, caller(WS, ME), &race_conv, Some(&race_stop_body));
    let release_fut = async {
        tokio::time::sleep(Duration::from_millis(25)).await;
        thread_release.notify_waiters();
    };
    let ((st_race, b_race), _) = tokio::join!(stop_fut, release_fut);
    let _ = in_task.await.unwrap();
    assert_eq!(st_race, axum::http::StatusCode::OK);
    assert_eq!(b_race["stopped"], true, "{b_race}");
    eventually_sync("raced handoff settled and reaction cleared", || {
        h2.fake.reactions.lock().unwrap().is_empty()
            && h2
                .store
                .read(|r| steve_store::channel_message_repo::reactions::get(r, &race_msg_id))
                .unwrap()
                .is_some_and(|r| r.state == "cleared")
    })
    .await;
    assert!(
        h2.fake.sent.lock().unwrap().is_empty(),
        "Blocker 2a: stop during react_ack -> thread.say handoff window must NEVER send a reply"
    );

    // 2b. Blocker 2b: handoff race window inside `apply_responder` (no thread port, awaiting LLM).
    let dir3 = tempfile::tempdir().unwrap();
    let cfg3 = CoreConfig::for_home(dir3.path());
    for d in [&cfg3.worktrees, &cfg3.scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    let store3 =
        steve_store::Store::open(dir3.path().join("steve.sqlite3"), steve_store::NoPublisher)
            .unwrap();
    store3.ensure_workspace().unwrap();
    fixtures::seed_channel_owner(&store3, WS, ME).unwrap();
    let gw_entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gw_release = Arc::new(tokio::sync::Notify::new());
    let gw3: Arc<dyn steve_core::ModelGateway> = Arc::new(SingleModelGateway {
        one: BlockingComposeGateway {
            entered: gw_entered.clone(),
            release: gw_release.clone(),
        },
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    });
    let core3 = Core::new(
        steve_core::repo::Db::new(store3.clone()),
        Arc::new(NoSessions),
        gw3.clone(),
        cfg3,
    );
    core3.seed().unwrap();
    let flow_setup3 = FlowSetup::new(Arc::new(FakeCore::default()));
    let disc3 = Disclosure::new();
    let link3 = OutLink::new();
    let mut reg3 = Registry::new();
    flow_setup3.register(&mut reg3);
    connections::register(&mut reg3);
    reg3.outbound_check(Box::new(disc3.clone()));
    reg3.decision(SUBJECT_MESSAGE, link3.handler());
    let shared3: Arc<dyn steve_modules::Gateway> = Arc::new(steve_core::SharedGateway(gw3));
    let modules3 = Modules::new(store3.clone(), shared3.clone(), reg3);
    disc3.bind(store3.clone(), shared3);
    let keys3 = tempfile::tempdir().unwrap();
    let vault3 = Vault::new(
        store3.clone(),
        Arc::new(FileKeyStore::open(keys3.path()).unwrap()),
    );
    let fake3 = Arc::new(FakeChannel::new());
    let conns3 = Connections::builder(
        modules3.clone(),
        vault3,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(fake3.clone())
    .build();
    let outbox3 = Arc::new(Outbox::new(link3));
    let replies3 = Arc::new(Replies::new().outbound(outbox3.clone()));
    let flow3 = flow_setup3
        .connections(conns3.clone())
        .build(modules3.clone(), Arc::new(LinearExecutor));
    // Note: NO `.thread(...)` wired so `converse` returns `Ok(None)` and `apply_responder` runs!
    let channels3 = Channels::builder(modules3.clone(), conns3, Arc::new(flow3.clone()))
        .adapter(fake3.clone())
        .responder(replies3)
        .flow(flow3)
        .reactor(outbox3.clone())
        .build();
    let (bot3, _) =
        FakeChannel::seed_bot_connection(&store3, &caller(WS, ME), "uoncall3", "值班三号").unwrap();
    fake3.space(
        "C_DIRECT",
        "直连群",
        SpaceKind::Group,
        false,
        &[("ulilei", "李雷")],
    );
    store3
        .write(|tx| {
            let now = channels3.now();
            steve_channels::spaces::set_account_rules(
                tx,
                &steve_store::base::Viewer::bare(WS, ME),
                &bot3,
                &json!([{"when": {"kind": "mention_or_dm"}, "act": "reply"}]),
                now,
            )?;
            steve_channels::spaces::locate_or_create(
                tx,
                &steve_channels::spaces::NewSpace {
                    ws: WS,
                    system_id: FakeChannel::SYSTEM,
                    connection_id: &bot3,
                    kind: SpaceKind::Group,
                    external_id: "C_DIRECT",
                    name: "直连群",
                    member_count: 2,
                    bot_count: None,
                    membership_verified_conn: None,
                    has_external: false,
                    participation_mode: steve_types::ParticipationMode::Active,
                    now,
                    platform: Some(FakeChannel::SYSTEM),
                },
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();
    let (bus3, _) = tokio::sync::broadcast::channel(16);
    let h3 = ChannelFixture {
        _dir: dir3,
        _keys: keys3,
        store: store3,
        bus: bus3,
        core: core3,
        modules: modules3,
        outbox: outbox3,
        channels: channels3,
        fake: fake3,
        me: bot3.clone(),
    };
    let ch3 = h3.channels.clone();
    let direct_task = tokio::spawn(async move {
        let mut m = FakeChannel::message("C_DIRECT", "dir-1", "ulilei", "帮我看下");
        m.mentions.push(steve_channels::Mention {
            handle: None,
            name: "值班三号".into(),
            is_connection: true,
        });
        ch3.on_message(WS, &bot3, m).await.unwrap()
    });
    eventually_sync(
        "direct responder paused in composer with ack placed",
        || {
            gw_entered.load(std::sync::atomic::Ordering::Acquire)
                && !h3.fake.reactions.lock().unwrap().is_empty()
        },
    )
    .await;
    let dir_space_id = h3
        .store
        .read(|r| steve_store::channel_spaces::rows::by_chat(r, WS, "C_DIRECT"))
        .unwrap()
        .pop()
        .expect("space")
        .id;
    let dir_conv = steve_channels::conversations::conv_space(&dir_space_id);
    let dir_msg_id = steve_channels::conv_record::record(
        &h3.store,
        WS,
        &steve_store::base::Viewer::bare(WS, ME),
        &dir_conv,
        &steve_channels::conv_record::RecordQuery::default(),
    )
    .unwrap()["records"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (st_dir, b_dir) = post_stop(
        &h3,
        caller(WS, ME),
        &dir_conv,
        Some(&json!({"message_id": dir_msg_id}).to_string()),
    )
    .await;
    gw_release.notify_waiters();
    let direct_in = direct_task.await.unwrap();
    assert_eq!(st_dir, axum::http::StatusCode::OK);
    assert_eq!(b_dir["stopped"], true, "{b_dir}");
    assert!(
        direct_in.response.unwrap().out_message_id.is_none(),
        "Blocker 2b: cancelled direct responder must not deliver any reply"
    );
    assert!(
        h3.fake.sent.lock().unwrap().is_empty(),
        "Blocker 2b: cancelled direct responder must NEVER send"
    );
    eventually_sync("direct responder ack reaction cleared", || {
        h3.fake.reactions.lock().unwrap().is_empty()
            && h3
                .store
                .read(|r| steve_store::channel_message_repo::reactions::get(r, &dir_msg_id))
                .unwrap()
                .is_some_and(|r| r.state == "cleared")
    })
    .await;
}

async fn get_record(
    h: &ChannelFixture,
    who: steve_modules::Caller,
    conv: &str,
    query: &str,
) -> (axum::http::StatusCode, serde_json::Value) {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let app = super::chan::routes(h.channels.clone(), h.outbox.clone(), h.core.clone())
        .with_state(h.modules.clone());
    let uri = if query.is_empty() {
        format!("/conversations/{conv}/record")
    } else {
        format!("/conversations/{conv}/record?{query}")
    };
    let mut req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(who);
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    (status, json)
}

#[tokio::test(flavor = "multi_thread")]
async fn record_older_http_route_validates_pages_beyond_7d_for_members_and_isolates_non_members() {
    use steve_channel_api::{
        ActorOrigin, EventId, ExternalBoundary, InboundEnvelope, InboundEvent, MessageContent,
        MessageCreatedEvent, MessageLocator, PlatformMessageId, PrincipalRef, RemoteSpaceId,
        SpaceKind as V2SpaceKind, SpaceMetadata, TimestampMs,
    };
    use steve_channels::fake::v2::{CapabilityProfile, DEFAULT_PEER_ID, FakeChannelDriver};
    use steve_channels::{inbound_v2, v2_session};
    use steve_modules::testkit::{OTHER, WS2};

    let models = Arc::new(Models::default());
    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(models),
        fast: vec!["tool".into()],
        smart: vec!["tool".into()],
        models: None,
    }));

    let (con_bot, _) = FakeChannel::seed_connection(&h.store, &caller(WS, ME), None).unwrap();
    h.store
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::UserRows(w).insert(OTHER, WS, "other", "Member", "member", 1)?;
            w.members().add(WS, OTHER, "member", 1)
        })
        .unwrap();

    let drv = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    let bound = v2_session::register_v2_driver(
        &h.channels,
        WS,
        &con_bot,
        drv.clone(),
        Duration::from_secs(2),
    )
    .await
    .unwrap();

    drv.upsert_space(
        SpaceMetadata {
            space_id: RemoteSpaceId::from("ext_http_old"),
            kind: V2SpaceKind::Group,
            name: "HTTP Record Paging Group".into(),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(4),
            human_member_count: Some(3),
            bot_member_count: Some(1),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        },
        Vec::new(),
        true,
    );
    steve_store::testkit::channels::seed_space_with_identity(
        &h.store,
        "spc_http_old",
        WS,
        FakeChannel::SYSTEM,
        Some(&con_bot),
        "group",
        "ext_http_old",
        "HTTP Record Paging Group",
        4,
        None,
        None,
        Some(&con_bot),
        None,
    )
    .unwrap();

    let now = h.channels.now();
    let local_ms = now - 60_000;
    let older_9d_ms = now - 9 * 86_400_000;

    let recent_evt = MessageCreatedEvent {
        locator: MessageLocator {
            space_id: RemoteSpaceId::from("ext_http_old"),
            source_id: None,
            platform_id: Some(PlatformMessageId::from("http_recent_1")),
        },
        thread_id: None,
        root_locator: None,
        reply_to: None,
        sender: PrincipalRef::human(DEFAULT_PEER_ID, "Peer"),
        actor_origin: ActorOrigin::Peer,
        content: MessageContent::plain("recent local row"),
        created_at: TimestampMs::new(local_ms),
        edited_at: None,
        mentions_self: false,
        is_backfill: false,
        reactions: Vec::new(),
        deleted: None,
    };
    inbound_v2::handle_envelope_with_timeout(
        &h.channels,
        WS,
        &bound,
        InboundEnvelope {
            event_id: EventId::new("seed:ext_http_old:http_recent_1"),
            cursor: None,
            occurred_at: TimestampMs::new(local_ms),
            time_precision_ms: 1000,
            received_at: TimestampMs::new(now),
            payload: InboundEvent::MessageCreated(recent_evt),
        },
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    h.store
        .write(|w| {
            steve_store::channel_positions::save_space_reconciled_at(
                w,
                WS,
                &con_bot,
                "spc_http_old",
                now,
                now,
            )
        })
        .unwrap();

    drv.seed_history_message(MessageCreatedEvent {
        locator: MessageLocator {
            space_id: RemoteSpaceId::from("ext_http_old"),
            source_id: None,
            platform_id: Some(PlatformMessageId::from("http_old_9d")),
        },
        thread_id: None,
        root_locator: None,
        reply_to: None,
        sender: PrincipalRef::human(DEFAULT_PEER_ID, "Peer"),
        actor_origin: ActorOrigin::Peer,
        content: MessageContent::plain("archived nine days ago"),
        created_at: TimestampMs::new(older_9d_ms),
        edited_at: None,
        mentions_self: false,
        is_backfill: false,
        reactions: Vec::new(),
        deleted: None,
    });

    // 1) Invalid query combinations must fail fast with HTTP 400 before touching history RPCs.
    let calls_before_validation = drv.history_call_count();
    for bad_q in [
        "remote_before=123",
        "include_remote=true&after=1&after_id=x",
        "include_remote=true&around=cm_1",
        "include_remote=true&remote_before=0",
        "include_remote=true&remote_page_token=%20%20",
    ] {
        let (st, _) = get_record(&h, caller(WS, OTHER), "chan%3Aspc_http_old", bad_q).await;
        assert_eq!(st, axum::http::StatusCode::BAD_REQUEST, "query: {bad_q}");
    }
    assert_eq!(drv.history_call_count(), calls_before_validation);

    // 1b) Seed an uncached message newer than `local_ms` on the driver and verify that passing a
    //     far-future `remote_before` (OP-1) gets clamped to server ceiling (`local_ms`), never
    //     fetching messages newer than `local_ms` or poisoning later member requests.
    let between_ms = now - 30_000;
    drv.seed_history_message(MessageCreatedEvent {
        locator: MessageLocator {
            space_id: RemoteSpaceId::from("ext_http_old"),
            source_id: None,
            platform_id: Some(PlatformMessageId::from("http_between_future_guard")),
        },
        thread_id: None,
        root_locator: None,
        reply_to: None,
        sender: PrincipalRef::human(DEFAULT_PEER_ID, "Peer"),
        actor_origin: ActorOrigin::Peer,
        content: MessageContent::plain("should stay outside clamped remote window"),
        created_at: TimestampMs::new(between_ms),
        edited_at: None,
        mentions_self: false,
        is_backfill: false,
        reactions: Vec::new(),
        deleted: None,
    });

    // 2) Non-owner regular member opens record (probe reports remote_more=true), then pages >7d
    //    even with an inflated far-future `remote_before` parameter (clamped to `before`/`local_ms`).
    let (st_open, open_body) =
        get_record(&h, caller(WS, OTHER), "chan%3Aspc_http_old", "limit=100").await;
    assert_eq!(st_open, axum::http::StatusCode::OK, "{open_body}");
    let open_records = open_body["records"].as_array().unwrap();
    assert_eq!(open_records.len(), 1, "{open_body}");
    assert_eq!(open_records[0]["text"], "recent local row");
    assert_eq!(open_body["has_more"], false);
    assert_eq!(open_body["remote_more"], true);
    let before = open_records[0]["created"].as_i64().unwrap();
    let before_id = open_records[0]["id"].as_str().unwrap();
    let remote_before = open_body["remote_next"]["before_ms"].as_i64().unwrap();
    assert_eq!(remote_before, local_ms);

    let calls_before_remote = drv.history_call_count();
    let far_future = now + 86_400_000;
    let remote_q = format!(
        "limit=100&before={before}&before_id={before_id}&include_remote=true&remote_before={far_future}"
    );
    let (st_remote, remote_body) =
        get_record(&h, caller(WS, OTHER), "chan%3Aspc_http_old", &remote_q).await;
    assert_eq!(st_remote, axum::http::StatusCode::OK, "{remote_body}");
    let remote_records = remote_body["records"].as_array().unwrap();
    assert!(
        remote_records
            .iter()
            .any(|r| r["text"] == "archived nine days ago"),
        "expected >7d remote message in records: {remote_body}"
    );
    assert!(
        !steve_channels::messages::page_before(&h.store, "spc_http_old", OTHER, None, 20)
            .unwrap()
            .iter()
            .any(|m| m.text.as_deref() == Some("should stay outside clamped remote window")),
        "server ceiling clamping must prevent far-future remote_before from fetching newer messages"
    );
    assert_eq!(remote_body["history_end"], true, "{remote_body}");
    assert_eq!(remote_body["remote_status"], "exhausted", "{remote_body}");
    assert_eq!(remote_body["remote_more"], false, "{remote_body}");
    assert_eq!(drv.history_call_count(), calls_before_remote + 1);

    // 3) Cross-workspace / non-member caller gets HTTP 404 with zero list_history RPCs.
    let calls_before_foreign = drv.history_call_count();
    let foreign_q = format!("limit=100&include_remote=true&remote_before={now}");
    let (st_foreign, _) =
        get_record(&h, caller(WS2, OTHER), "chan%3Aspc_http_old", &foreign_q).await;
    assert_eq!(st_foreign, axum::http::StatusCode::NOT_FOUND);
    assert_eq!(drv.history_call_count(), calls_before_foreign);
}

#[tokio::test(flavor = "multi_thread")]
async fn chan_message_fail_dismiss_discards_active_and_closes_stale_cleanly() {
    use steve_core::DecisionCommand;
    use steve_store::base::DecisionKind;
    use steve_store::channel_message_repo::outbound as chan_out;
    use steve_store::channel_spaces::registration::{self as space_reg, Space as NewSpace};
    use steve_store::{DecisionRows, DecisionSource, DecisionUndo, NewDecision};
    use steve_types::DecisionStatus;

    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(Arc::new(Models::default())),
        fast: vec!["next".into()],
        smart: vec!["next".into()],
        models: None,
    }));
    h.core.attach_modules(h.modules.clone());
    let now = h.channels.now();
    let owner = caller(WS, ME);
    let space_id = h
        .store
        .write(|w| -> steve_store::Result<String> {
            space_reg::create(
                w,
                &NewSpace {
                    ws: WS,
                    system: FakeChannel::SYSTEM,
                    connection: &h.me,
                    kind: "group",
                    external: "ext_fail_dismiss",
                    name: "只读运维群",
                    member_count: 3,
                    bot_count: Some(1),
                    membership_verified_conn: Some(&h.me),
                    has_external: false,
                    disclosure: "public",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some(FakeChannel::SYSTEM),
                    now,
                },
            )?;
            let sp = steve_store::channel_spaces::rows::by_chat(w, WS, "ext_fail_dismiss")?
                .pop()
                .expect("seeded space");
            Ok(sp.id)
        })
        .unwrap();

    let seed_out = |id: &str, status: &str, text: &str, created: i64| {
        h.store
            .write(|w| {
                chan_out::insert(
                    w,
                    &chan_out::NewMessage {
                        id,
                        ws: WS,
                        space: &space_id,
                        thread: None,
                        reply_to: None,
                        account: Some(&h.me),
                        persona: None,
                        on_behalf: "self",
                        text: Some(text),
                        status,
                        created,
                    },
                )
            })
            .unwrap();
    };
    let open_chan_dec = |kind: DecisionKind,
                         msg_id: &str,
                         rev_key: &str,
                         options: Vec<&str>,
                         recovery_kind: Option<&str>| {
        h.store
            .write(|w| -> steve_store::Result<steve_store::Decision> {
                let mut d = DecisionRows(w).open(&NewDecision {
                    workspace_id: WS.into(),
                    kind: kind.code().into(),
                    subject_type: SUBJECT_MESSAGE.into(),
                    subject_id: msg_id.into(),
                    question: format!("Status for {msg_id}"),
                    draft: Some(format!("Draft for {msg_id}")),
                    options: Some(options.into_iter().map(str::to_owned).collect()),
                    requested_by: "steve".into(),
                    source: Some(DecisionSource::Revision {
                        revision: rev_key.into(),
                    }),
                    ..Default::default()
                })?;
                if let Some(rk) = recovery_kind {
                    let result = json!({
                        "recovery": {
                            "kind": rk,
                            "source": "steve.channel",
                            "scope": "target",
                            "code": "target_forbidden",
                            "rpc_code": -32006,
                            "error": "渠道服务返回只读 (-32006)"
                        }
                    });
                    DecisionRows(w).set_result(&d.id, &result)?;
                    d.result = result;
                }
                chan_out::link_decision(w, msg_id, &d.id)?;
                Ok(d)
            })
            .unwrap()
    };

    // Matrix of outbound lifecycle states & open/closed decisions for `out.decision` verification.
    seed_out("cm_blocked", "failed", "被拒绝的消息", now + 1);
    let dec_blocked = open_chan_dec(
        DecisionKind::Fail,
        "cm_blocked",
        "fail:cm_blocked",
        vec!["retry", "rewrite", "discard"],
        Some("channel_refusal"),
    );

    seed_out("cm_failed", "failed", "普通失败消息", now + 2);
    let dec_failed = open_chan_dec(
        DecisionKind::Fail,
        "cm_failed",
        "fail:cm_failed",
        vec!["retry", "discard"],
        None,
    );

    seed_out("cm_unknown", "unknown", "结果未知消息", now + 3);
    let dec_unknown = open_chan_dec(
        DecisionKind::Fail,
        "cm_unknown",
        "fail:cm_unknown",
        vec!["sent", "retry", "discard"],
        None,
    );

    seed_out("cm_draft", "draft", "待审草稿", now + 4);
    let dec_draft = open_chan_dec(
        DecisionKind::Approve,
        "cm_draft",
        "approve:cm_draft",
        vec!["yes", "no"],
        None,
    );

    seed_out("cm_pending", "pending", "发送中消息", now + 5);
    seed_out("cm_sent", "sent", "已发出消息", now + 6);
    seed_out("cm_discarded", "discarded", "已放弃消息", now + 7);

    // Stale open fail card pointing at an already-sent outbound row.
    let dec_stale = h
        .store
        .write(|w| {
            DecisionRows(w).open(&NewDecision {
                workspace_id: WS.into(),
                kind: DecisionKind::Fail.code().into(),
                subject_type: SUBJECT_MESSAGE.into(),
                subject_id: "cm_sent".into(),
                question: "Stale card for already-sent message".into(),
                draft: Some("已发出消息".into()),
                options: Some(vec!["retry".into(), "rewrite".into(), "discard".into()]),
                requested_by: "steve".into(),
                source: Some(DecisionSource::Revision {
                    revision: "fail:cm_sent:stale".into(),
                }),
                ..Default::default()
            })
        })
        .unwrap();
    h.store
        .write(|w| chan_out::link_decision(w, "cm_sent", &dec_stale.id))
        .unwrap();

    let conv_param = format!("chan%3A{space_id}");
    let find_rec = |body: &serde_json::Value, id: &str| -> serde_json::Value {
        body["records"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("missing record {id}: {body}"))
    };

    let (st_rec, body) = get_record(&h, owner.clone(), &conv_param, "limit=50").await;
    assert_eq!(st_rec, axum::http::StatusCode::OK, "{body}");
    assert_eq!(find_rec(&body, "cm_blocked")["out"]["status"], "blocked");
    assert_eq!(
        find_rec(&body, "cm_blocked")["out"]["decision"],
        dec_blocked.id
    );
    assert_eq!(find_rec(&body, "cm_failed")["out"]["status"], "failed");
    assert_eq!(
        find_rec(&body, "cm_failed")["out"]["decision"],
        dec_failed.id
    );
    assert_eq!(find_rec(&body, "cm_unknown")["out"]["status"], "unknown");
    assert_eq!(
        find_rec(&body, "cm_unknown")["out"]["decision"],
        dec_unknown.id
    );
    assert_eq!(find_rec(&body, "cm_draft")["out"]["status"], "draft");
    assert_eq!(find_rec(&body, "cm_draft")["out"]["decision"], dec_draft.id);
    assert_eq!(find_rec(&body, "cm_pending")["out"]["status"], "pending");
    assert_eq!(
        find_rec(&body, "cm_pending")["out"]["decision"],
        json!(null)
    );
    assert_eq!(find_rec(&body, "cm_sent")["out"]["status"], "sent");
    assert_eq!(find_rec(&body, "cm_sent")["out"]["decision"], json!(null));
    assert_eq!(
        find_rec(&body, "cm_discarded")["out"]["status"],
        "discarded"
    );
    assert_eq!(
        find_rec(&body, "cm_discarded")["out"]["decision"],
        json!(null)
    );

    // Dismissing an active blocked fail card settles it as `discard` and makes Undo available.
    let dismissed_active = h
        .core
        .decision_command(
            &owner,
            &dec_blocked.id,
            Some(dec_blocked.revision),
            DecisionCommand::Dismiss,
        )
        .expect("dismiss active blocked fail card");
    assert_eq!(dismissed_active.status, DecisionStatus::Resolved);
    assert_eq!(dismissed_active.result["choice"], "discard");
    assert_eq!(dismissed_active.undo, Some(DecisionUndo::Domain));
    assert!(
        dismissed_active.undo_until().is_some(),
        "active fail dismiss via discard must be undoable"
    );
    assert_eq!(
        h.store
            .read(|r| chan_out::approval(r, WS, "cm_blocked"))
            .unwrap()
            .unwrap()
            .status,
        "discarded"
    );
    let (st_after_dismiss, body_after_dismiss) =
        get_record(&h, owner.clone(), &conv_param, "limit=50").await;
    assert_eq!(st_after_dismiss, axum::http::StatusCode::OK);
    assert_eq!(
        find_rec(&body_after_dismiss, "cm_blocked")["out"]["status"],
        "discarded"
    );
    assert_eq!(
        find_rec(&body_after_dismiss, "cm_blocked")["out"]["decision"],
        json!(null)
    );

    // Undoing restores `failed` row + open blocked card + refusal recovery facts.
    let undone = h
        .core
        .decision_command(
            &owner,
            &dec_blocked.id,
            Some(dismissed_active.revision),
            DecisionCommand::Undo,
        )
        .expect("undo discarded fail card");
    assert_eq!(undone.status, DecisionStatus::Open);
    assert_eq!(undone.result["recovery"]["kind"], "channel_refusal");
    assert_eq!(
        h.store
            .read(|r| chan_out::approval(r, WS, "cm_blocked"))
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
    let (st_after_undo, body_after_undo) =
        get_record(&h, owner.clone(), &conv_param, "limit=50").await;
    assert_eq!(st_after_undo, axum::http::StatusCode::OK);
    assert_eq!(
        find_rec(&body_after_undo, "cm_blocked")["out"]["status"],
        "blocked"
    );
    assert_eq!(
        find_rec(&body_after_undo, "cm_blocked")["out"]["decision"],
        dec_blocked.id
    );

    // Dismissing a stale fail card (already `sent`) dismisses the card without mutating `sent`
    // and leaves `undo = None` (`undo_until() == None`) so the toast won't offer a broken Undo.
    let dismissed_stale = h
        .core
        .decision_command(
            &owner,
            &dec_stale.id,
            Some(dec_stale.revision),
            DecisionCommand::Dismiss,
        )
        .expect("dismiss stale fail card");
    assert_eq!(dismissed_stale.status, DecisionStatus::Dismissed);
    assert_eq!(dismissed_stale.result["dismissed"], true);
    assert_eq!(dismissed_stale.undo, None);
    assert_eq!(dismissed_stale.undo_until(), None);
    assert_eq!(
        h.store
            .read(|r| chan_out::approval(r, WS, "cm_sent"))
            .unwrap()
            .unwrap()
            .status,
        "sent"
    );
    let undo_stale = h.core.decision_command(
        &owner,
        &dec_stale.id,
        Some(dismissed_stale.revision),
        DecisionCommand::Undo,
    );
    assert!(
        undo_stale.is_err(),
        "stale fail dismiss must not be undoable"
    );
}

fn attach_modules_for_fail_dismiss(ext: &str) -> (ChannelFixture, String) {
    use steve_store::channel_spaces::registration::{self as space_reg, Space as NewSpace};

    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(Arc::new(Models::default())),
        fast: vec!["next".into()],
        smart: vec!["next".into()],
        models: None,
    }));
    h.core.attach_modules(h.modules.clone());
    let now = h.channels.now();
    let space_id = h
        .store
        .write(|w| -> steve_store::Result<String> {
            space_reg::create(
                w,
                &NewSpace {
                    ws: WS,
                    system: FakeChannel::SYSTEM,
                    connection: &h.me,
                    kind: "group",
                    external: ext,
                    name: "只读运维群",
                    member_count: 3,
                    bot_count: Some(1),
                    membership_verified_conn: Some(&h.me),
                    has_external: false,
                    disclosure: "public",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some(FakeChannel::SYSTEM),
                    now,
                },
            )?;
            let sp = steve_store::channel_spaces::rows::by_chat(w, WS, ext)?
                .pop()
                .expect("seeded space");
            Ok(sp.id)
        })
        .unwrap();
    (h, space_id)
}

fn seed_fail_outbound(
    h: &ChannelFixture,
    space_id: &str,
    msg_id: &str,
    status: &str,
    text: &str,
    created: i64,
) {
    use steve_store::channel_message_repo::outbound as chan_out;

    h.store
        .write(|w| {
            chan_out::insert(
                w,
                &chan_out::NewMessage {
                    id: msg_id,
                    ws: WS,
                    space: space_id,
                    thread: None,
                    reply_to: None,
                    account: Some(&h.me),
                    persona: None,
                    on_behalf: "self",
                    text: Some(text),
                    status,
                    created,
                },
            )
        })
        .unwrap();
}

fn open_and_link_fail_decision(
    h: &ChannelFixture,
    msg_id: &str,
    rev_key: &str,
    options: &[&str],
) -> steve_store::Decision {
    use steve_store::base::DecisionKind;
    use steve_store::channel_message_repo::outbound as chan_out;
    use steve_store::{DecisionRows, DecisionSource, NewDecision};

    h.store
        .write(|w| -> steve_store::Result<steve_store::Decision> {
            let d = DecisionRows(w).open(&NewDecision {
                workspace_id: WS.into(),
                kind: DecisionKind::Fail.code().into(),
                subject_type: SUBJECT_MESSAGE.into(),
                subject_id: msg_id.into(),
                question: format!("Status for {msg_id}"),
                draft: Some(format!("Draft for {msg_id}")),
                options: Some(options.iter().map(|s| (*s).to_owned()).collect()),
                requested_by: "steve".into(),
                source: Some(DecisionSource::Revision {
                    revision: rev_key.into(),
                }),
                ..Default::default()
            })?;
            chan_out::link_decision(w, msg_id, &d.id)?;
            Ok(d)
        })
        .unwrap()
}

#[tokio::test]
async fn chan_message_fail_dismiss_superseded_card_closes_without_touching_newer_decision() {
    use steve_core::DecisionCommand;
    use steve_store::DecisionRows;
    use steve_store::channel_message_repo::outbound as chan_out;
    use steve_types::DecisionStatus;

    let (h, space_id) = attach_modules_for_fail_dismiss("ext_fail_superseded");
    let now = h.channels.now();
    let owner = caller(WS, ME);
    seed_fail_outbound(
        &h,
        &space_id,
        "cm_superseded",
        "failed",
        "被新卡取代的失败消息",
        now,
    );

    let dec_old = open_and_link_fail_decision(
        &h,
        "cm_superseded",
        "fail:cm_superseded:1",
        &["retry", "discard"],
    );
    let dec_new = open_and_link_fail_decision(
        &h,
        "cm_superseded",
        "fail:cm_superseded:2",
        &["retry", "discard"],
    );

    // Replacing `chan_messages.decision_id` automatically expires the prior open fail card.
    let expired_old = h
        .store
        .read(|r| DecisionRows(r).get(&dec_old.id))
        .unwrap()
        .expect("old decision exists");
    assert_eq!(expired_old.status, DecisionStatus::Expired);
    assert_eq!(
        expired_old.result["expire_reason"],
        "chan_message_decision_replaced"
    );
    assert!(
        h.core
            .decision_command(
                &owner,
                &dec_old.id,
                Some(dec_old.revision),
                DecisionCommand::Dismiss,
            )
            .is_err()
    );

    // Also keep regression coverage for an unlinked open superseded fail card: dismissing it
    // closes only that card cleanly without touching `cm_superseded` or `dec_new`.
    let dec_unlinked = h
        .store
        .write(|w| -> steve_store::Result<steve_store::Decision> {
            DecisionRows(w).open(&steve_store::NewDecision {
                workspace_id: WS.into(),
                kind: steve_store::base::DecisionKind::Fail.code().into(),
                subject_type: SUBJECT_MESSAGE.into(),
                subject_id: "cm_superseded".into(),
                question: "Status for cm_superseded (unlinked)".into(),
                draft: Some("Draft for cm_superseded".into()),
                options: Some(vec!["retry".into(), "discard".into()]),
                requested_by: "steve".into(),
                source: Some(steve_store::DecisionSource::Revision {
                    revision: "fail:cm_superseded:unlinked".into(),
                }),
                ..Default::default()
            })
        })
        .unwrap();

    let dismissed_old = h
        .core
        .decision_command(
            &owner,
            &dec_unlinked.id,
            Some(dec_unlinked.revision),
            DecisionCommand::Dismiss,
        )
        .expect("dismiss unlinked superseded fail card");
    assert_eq!(dismissed_old.status, DecisionStatus::Dismissed);
    assert_eq!(dismissed_old.result["dismissed"], true);
    assert_eq!(dismissed_old.undo, None);
    assert_eq!(dismissed_old.undo_until(), None);

    let row = h
        .store
        .read(|r| chan_out::send_row(r, "cm_superseded"))
        .unwrap()
        .expect("outbound row stays intact");
    assert_eq!(row.status, "failed");
    assert_eq!(row.decision_id.as_deref(), Some(dec_new.id.as_str()));

    let newer = h
        .store
        .read(|r| DecisionRows(r).get(&dec_new.id))
        .unwrap()
        .expect("newer decision exists");
    assert_eq!(newer.status, DecisionStatus::Open);

    let conv_param = format!("chan%3A{space_id}");
    let (status_code, body) = get_record(&h, owner.clone(), &conv_param, "limit=20").await;
    assert_eq!(status_code, axum::http::StatusCode::OK, "{body}");
    let rec = body["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "cm_superseded")
        .cloned()
        .expect("cm_superseded in record");
    assert_eq!(rec["out"]["status"], "failed");
    assert_eq!(rec["out"]["decision"], dec_new.id);

    let undo_old = h.core.decision_command(
        &owner,
        &dec_unlinked.id,
        Some(dismissed_old.revision),
        DecisionCommand::Undo,
    );
    assert!(
        undo_old.is_err(),
        "dismissing a superseded card must not produce an undoable outcome"
    );
}

#[tokio::test]
async fn chan_message_fail_dismiss_unknown_with_send_state_discards_and_undoes() {
    use steve_channels::outbound::UNKNOWN_OPTIONS;
    use steve_core::DecisionCommand;
    use steve_store::DecisionUndo;
    use steve_store::channel_message_repo::outbound as chan_out;
    use steve_store::channel_sends::{self, Auth};
    use steve_types::DecisionStatus;

    let (h, space_id) = attach_modules_for_fail_dismiss("ext_fail_unknown_undo");
    let now = h.channels.now();
    let owner = caller(WS, ME);
    seed_fail_outbound(
        &h,
        &space_id,
        "cm_unknown_undo",
        "unknown",
        "发送结果不明的消息",
        now,
    );
    h.store
        .write(|w| {
            channel_sends::attempt(
                w,
                "cm_unknown_undo",
                &Auth::None,
                "发送结果不明的消息",
                &[],
                now,
            )
        })
        .unwrap();
    let seeded_first_at = h
        .store
        .read(|r| channel_sends::get(r, "cm_unknown_undo"))
        .unwrap()
        .and_then(|s| s.first_at);
    assert!(
        seeded_first_at.is_some(),
        "send_state.first_at must be present so unknown discard undo is allowed"
    );

    let dec_unknown = open_and_link_fail_decision(
        &h,
        "cm_unknown_undo",
        "fail:cm_unknown_undo",
        &UNKNOWN_OPTIONS,
    );

    let dismissed = h
        .core
        .decision_command(
            &owner,
            &dec_unknown.id,
            Some(dec_unknown.revision),
            DecisionCommand::Dismiss,
        )
        .expect("dismiss active unknown fail card");
    assert_eq!(dismissed.status, DecisionStatus::Resolved);
    assert_eq!(dismissed.result["choice"], "discard");
    assert_eq!(dismissed.result["was"], "unknown");
    assert_eq!(dismissed.undo, Some(DecisionUndo::Domain));
    assert!(dismissed.undo_until().is_some());
    assert_eq!(
        h.store
            .read(|r| chan_out::approval(r, WS, "cm_unknown_undo"))
            .unwrap()
            .unwrap()
            .status,
        "discarded"
    );

    let undone = h
        .core
        .decision_command(
            &owner,
            &dec_unknown.id,
            Some(dismissed.revision),
            DecisionCommand::Undo,
        )
        .expect("undo discarded unknown fail card when send_state.first_at exists");
    assert_eq!(undone.status, DecisionStatus::Open);

    let restored_row = h
        .store
        .read(|r| chan_out::send_row(r, "cm_unknown_undo"))
        .unwrap()
        .expect("restored outbound row");
    assert_eq!(restored_row.status, "unknown");
    assert_eq!(
        restored_row.decision_id.as_deref(),
        Some(dec_unknown.id.as_str())
    );

    let conv_param = format!("chan%3A{space_id}");
    let (status_code, body) = get_record(&h, owner.clone(), &conv_param, "limit=20").await;
    assert_eq!(status_code, axum::http::StatusCode::OK, "{body}");
    let rec = body["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "cm_unknown_undo")
        .cloned()
        .expect("cm_unknown_undo in record");
    assert_eq!(rec["out"]["status"], "unknown");
    assert_eq!(rec["out"]["decision"], dec_unknown.id);
}

#[tokio::test]
async fn chan_message_fail_dismiss_wrong_revision_returns_409() {
    use steve_core::DecisionCommand;
    use steve_store::DecisionRows;
    use steve_store::channel_message_repo::outbound as chan_out;
    use steve_types::DecisionStatus;

    let (h, space_id) = attach_modules_for_fail_dismiss("ext_fail_wrong_rev");
    let now = h.channels.now();
    let owner = caller(WS, ME);
    seed_fail_outbound(
        &h,
        &space_id,
        "cm_wrong_rev",
        "failed",
        "版本号校验测试消息",
        now,
    );
    let dec = open_and_link_fail_decision(
        &h,
        "cm_wrong_rev",
        "fail:cm_wrong_rev",
        &["retry", "discard"],
    );

    let err = h
        .core
        .decision_command(
            &owner,
            &dec.id,
            Some(dec.revision + 1),
            DecisionCommand::Dismiss,
        )
        .expect_err("wrong revision on dismiss must conflict with 409");
    assert!(
        matches!(err, CoreError::Status(409, _)),
        "expected CoreError::Status(409, _), got {err:?}"
    );

    let still_open = h
        .store
        .read(|r| DecisionRows(r).get(&dec.id))
        .unwrap()
        .expect("decision still exists");
    assert_eq!(still_open.status, DecisionStatus::Open);
    assert_eq!(still_open.revision, dec.revision);
    assert_eq!(
        h.store
            .read(|r| chan_out::send_row(r, "cm_wrong_rev"))
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );

    // Settlement keeps `revision` for idempotent replay; reopening via Undo bumps `revision` by 1,
    // after which reusing the pre-undo revision on Dismiss must return 409.
    let dismissed = h
        .core
        .decision_command(
            &owner,
            &dec.id,
            Some(dec.revision),
            DecisionCommand::Dismiss,
        )
        .expect("dismiss at current revision succeeds");
    assert_eq!(dismissed.status, DecisionStatus::Resolved);
    assert_eq!(dismissed.revision, dec.revision);

    let undone = h
        .core
        .decision_command(
            &owner,
            &dec.id,
            Some(dismissed.revision),
            DecisionCommand::Undo,
        )
        .expect("undo reopens fail card and bumps revision");
    assert_eq!(undone.status, DecisionStatus::Open);
    assert_eq!(undone.revision, dec.revision + 1);

    let stale_err = h
        .core
        .decision_command(
            &owner,
            &dec.id,
            Some(dec.revision),
            DecisionCommand::Dismiss,
        )
        .expect_err("stale pre-undo revision on dismiss must conflict with 409");
    assert!(
        matches!(stale_err, CoreError::Status(409, _)),
        "expected CoreError::Status(409, _) after undo revision bump, got {stale_err:?}"
    );

    let after_stale = h
        .store
        .read(|r| DecisionRows(r).get(&dec.id))
        .unwrap()
        .expect("decision still exists after stale dismiss");
    assert_eq!(after_stale.status, DecisionStatus::Open);
    assert_eq!(after_stale.revision, undone.revision);
    assert_eq!(
        h.store
            .read(|r| chan_out::send_row(r, "cm_wrong_rev"))
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn im_inflight_dedup_clears_ack_records_event_and_alerts_only_bot_mode() {
    let models = Arc::new(Models {
        research: true,
        reply: Some(RESEARCH_REPLY),
        ..Default::default()
    });
    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(models),
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    }));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let saw_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(h.core.set_researcher(Arc::new(GatedBlockingResearcher {
        calls: calls.clone(),
        entered: entered.clone(),
        release_first: release_first.clone(),
        saw_stop: saw_stop.clone(),
    })));
    let (bot, _) =
        FakeChannel::seed_bot_connection(&h.store, &caller(WS, ME), "uoncall", "值班小运").unwrap();
    h.fake.space(
        "C_BOT_DEDUP",
        "Bot 去重群",
        SpaceKind::Group,
        false,
        &[("upx", "主人"), ("ulilei", "李雷")],
    );
    h.fake.space(
        "C_OWN_DEDUP",
        "个人 /a 去重群",
        SpaceKind::Group,
        false,
        &[("ulilei", "李雷")],
    );
    h.fake.space(
        "C_BOT_DRAFT",
        "起草 Bot 去重群",
        SpaceKind::Group,
        false,
        &[("upx", "主人"), ("ulilei", "李雷")],
    );
    h.store
        .write(|tx| {
            let now = h.channels.now();
            steve_channels::spaces::set_account_rules(
                tx,
                &steve_store::base::Viewer::bare(WS, ME),
                &bot,
                &json!([{"when": {"kind": "mention_or_dm"}, "act": "reply"}]),
                now,
            )?;
            steve_channels::spaces::ensure_channel_settings(
                tx,
                WS,
                &h.me,
                steve_channels::spaces::Mode::Own,
                1,
            )?;
            fixtures::set_channel_trigger(
                tx,
                &h.me,
                &json!({
                    "on": true, "words": ["/ai"], "where": ["*"], "who": ["me"], "reply": "thread", "mark": true
                }),
            )?;
            steve_channels::spaces::locate_or_create(
                tx,
                &steve_channels::spaces::NewSpace {
                    ws: WS,
                    system_id: FakeChannel::SYSTEM,
                    connection_id: &bot,
                    kind: SpaceKind::Group,
                    external_id: "C_BOT_DEDUP",
                    name: "Bot 去重群",
                    member_count: 2,
                    bot_count: None,
                    membership_verified_conn: None,
                    has_external: false,
                    participation_mode: steve_types::ParticipationMode::Active,
                    now,
                    platform: Some(FakeChannel::SYSTEM),
                },
            )?;
            steve_channels::spaces::locate_or_create(
                tx,
                &steve_channels::spaces::NewSpace {
                    ws: WS,
                    system_id: FakeChannel::SYSTEM,
                    connection_id: &bot,
                    kind: SpaceKind::Group,
                    external_id: "C_BOT_DRAFT",
                    name: "起草 Bot 去重群",
                    member_count: 2,
                    bot_count: None,
                    membership_verified_conn: None,
                    has_external: false,
                    participation_mode: steve_types::ParticipationMode::Active,
                    now,
                    platform: Some(FakeChannel::SYSTEM),
                },
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();

    // 1. Bot mode (`Act::Reply`, unmuted, non-streaming FakeChannel -> places 👀 ack first):
    let mut b1 = FakeChannel::message("C_BOT_DEDUP", "bd-1", "ulilei", "总结昨晚的部署讨论");
    b1.mentions.push(steve_channels::Mention {
        handle: None,
        name: "值班小运".into(),
        is_connection: true,
    });
    let in_b1 = h.channels.on_message(WS, &bot, b1).await.unwrap();
    let conv_bot = steve_channels::conversations::conv_space(&in_b1.space_id);
    eventually_sync("bot turn 1 active in researcher", || {
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 1
            && record_of(&h, &conv_bot, &in_b1.message_id)["turn"].is_string()
    })
    .await;
    let bot_turn1 = record_of(&h, &conv_bot, &in_b1.message_id)["turn"]
        .as_str()
        .unwrap()
        .to_string();

    let mut b2 = FakeChannel::message("C_BOT_DEDUP", "bd-2", "ulilei", "总结昨晚的部署讨论");
    b2.mentions.push(steve_channels::Mention {
        handle: None,
        name: "值班小运".into(),
        is_connection: true,
    });
    let in_b2 = h.channels.on_message(WS, &bot, b2).await.unwrap();
    assert_eq!(
        in_b2.response.as_ref().map(|r| &r.act),
        Some(&steve_channels::rules::Act::Record),
        "dedupped Bot turn must return Act::Record"
    );
    let b2_rx = h
        .store
        .read(|r| steve_store::channel_message_repo::reactions::get(r, &in_b2.message_id))
        .unwrap()
        .expect("b2 reaction row");
    assert_eq!(
        b2_rx.state, "cleared",
        "in-flight dedupped Bot message must clear its ack reaction, got {b2_rx:?}"
    );
    let b1_rx = h
        .store
        .read(|r| steve_store::channel_message_repo::reactions::get(r, &in_b1.message_id))
        .unwrap()
        .expect("b1 reaction row");
    assert_eq!(
        b1_rx.state, "ack",
        "origin message must keep its ack reaction"
    );
    let rec_b2 = record_of(&h, &conv_bot, &in_b2.message_id);
    assert_eq!(rec_b2["handling"]["state"], "skipped", "{rec_b2}");
    assert_eq!(
        rec_b2["handling"]["label"], "已合并到处理中的相同消息",
        "{rec_b2}"
    );
    assert!(
        rec_b2["handling"]["reason"]
            .as_str()
            .is_some_and(|s| s.contains(&bot_turn1)),
        "dedup event reason must mention origin turn {bot_turn1}, got {rec_b2}"
    );
    assert!(
        h.fake
            .sent
            .lock()
            .unwrap()
            .iter()
            .any(|(target, content, _)| {
                matches!(
                    target,
                    steve_channels::channel::SendTarget::Reply { ext_msg_id, .. }
                        if ext_msg_id == "bd-2"
                ) && content.text == "上一条相同消息仍在处理中"
            }),
        "Bot mode should send light duplicate notice replying to bd-2; sent={:?}",
        *h.fake.sent.lock().unwrap()
    );

    // 2. `/a` mode (`Mode::Own`, owner trigger command -> must clear 👀 & write event, MUST stay silent #49):
    let o1 = FakeChannel::message("C_OWN_DEDUP", "od-1", "upx", "/ai 总结昨晚的部署讨论");
    let in_o1 = h.channels.on_message(WS, &h.me, o1).await.unwrap();
    let conv_own = steve_channels::conversations::conv_space(&in_o1.space_id);
    eventually_sync("own /a turn 1 active in researcher", || {
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 2
            && record_of(&h, &conv_own, &in_o1.message_id)["turn"].is_string()
    })
    .await;
    let own_turn1 = record_of(&h, &conv_own, &in_o1.message_id)["turn"]
        .as_str()
        .unwrap()
        .to_string();

    let sent_before_own_dedup = h.fake.sent.lock().unwrap().len();
    let o2 = FakeChannel::message("C_OWN_DEDUP", "od-2", "upx", "/ai 总结昨晚的部署讨论");
    let in_o2 = h.channels.on_message(WS, &h.me, o2).await.unwrap();
    assert_eq!(
        in_o2.response.as_ref().map(|r| &r.act),
        Some(&steve_channels::rules::Act::Record),
        "dedupped /a turn must return Act::Record"
    );
    let o2_rx = h
        .store
        .read(|r| steve_store::channel_message_repo::reactions::get(r, &in_o2.message_id))
        .unwrap()
        .expect("o2 reaction row");
    assert_eq!(
        o2_rx.state, "cleared",
        "in-flight dedupped /a message must clear its ack reaction, got {o2_rx:?}"
    );
    let rec_o2 = record_of(&h, &conv_own, &in_o2.message_id);
    assert_eq!(rec_o2["handling"]["state"], "skipped", "{rec_o2}");
    assert_eq!(
        rec_o2["handling"]["label"], "已合并到处理中的相同消息",
        "{rec_o2}"
    );
    assert!(
        rec_o2["handling"]["reason"]
            .as_str()
            .is_some_and(|s| s.contains(&own_turn1)),
        "/a dedup event reason must mention origin turn {own_turn1}, got {rec_o2}"
    );
    assert_eq!(
        h.fake.sent.lock().unwrap().len(),
        sent_before_own_dedup,
        "/a mode must NEVER send an outbound notice on the owner's behalf (#49)"
    );

    // 3. Bot Act::Draft rule -> clears 👀 & records audit event, sends 0 IM notices, opens 0 drafts.
    h.store
        .write(|tx| {
            steve_channels::spaces::set_account_rules(
                tx,
                &steve_store::base::Viewer::bare(WS, ME),
                &bot,
                &json!([{"when": {"kind": "mention_or_dm"}, "act": "draft"}]),
                h.channels.now(),
            )
        })
        .unwrap();
    let mut bm1 = FakeChannel::message("C_BOT_DRAFT", "bm-1", "ulilei", "总结昨晚的部署讨论");
    bm1.mentions.push(steve_channels::Mention {
        handle: None,
        name: "值班小运".into(),
        is_connection: true,
    });
    let in_bm1 = h.channels.on_message(WS, &bot, bm1).await.unwrap();
    let conv_draft = steve_channels::conversations::conv_space(&in_bm1.space_id);
    eventually_sync("draft bot turn 1 active in researcher", || {
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 3
            && record_of(&h, &conv_draft, &in_bm1.message_id)["turn"].is_string()
    })
    .await;
    let draft_turn1 = record_of(&h, &conv_draft, &in_bm1.message_id)["turn"]
        .as_str()
        .unwrap()
        .to_string();
    let sent_before_draft = h.fake.sent.lock().unwrap().len();
    let mut bm2 = FakeChannel::message("C_BOT_DRAFT", "bm-2", "ulilei", "总结昨晚的部署讨论");
    bm2.mentions.push(steve_channels::Mention {
        handle: None,
        name: "值班小运".into(),
        is_connection: true,
    });
    let in_bm2 = h.channels.on_message(WS, &bot, bm2).await.unwrap();
    assert_eq!(
        in_bm2.response.as_ref().map(|r| &r.act),
        Some(&steve_channels::rules::Act::Record)
    );
    let bm2_rx = h
        .store
        .read(|r| steve_store::channel_message_repo::reactions::get(r, &in_bm2.message_id))
        .unwrap()
        .expect("bm2 reaction row");
    assert_eq!(bm2_rx.state, "cleared");
    let rec_bm2 = record_of(&h, &conv_draft, &in_bm2.message_id);
    assert_eq!(rec_bm2["handling"]["state"], "skipped", "{rec_bm2}");
    assert_eq!(
        rec_bm2["handling"]["label"], "已合并到处理中的相同消息",
        "{rec_bm2}"
    );
    assert!(
        rec_bm2["handling"]["reason"]
            .as_str()
            .is_some_and(|s| s.contains(&draft_turn1)),
        "draft bot dedup event must mention origin {draft_turn1}: {rec_bm2}"
    );
    assert_eq!(
        h.fake.sent.lock().unwrap().len(),
        sent_before_draft,
        "Act::Draft bot space must suppress IM light duplicate notice"
    );
    assert!(
        h.store.decisions().open(WS).unwrap().is_empty(),
        "in-flight dedup must never open approval drafts"
    );

    let _ = post_stop(&h, caller(WS, ME), &conv_bot, None).await;
    let _ = post_stop(&h, caller(WS, ME), &conv_own, None).await;
    let _ = post_stop(&h, caller(WS, ME), &conv_draft, None).await;
    release_first.notify_waiters();
}

#[tokio::test(flavor = "multi_thread")]
async fn im_inflight_dedup_skips_attachments_and_reply_to() {
    let models = Arc::new(Models {
        research: true,
        reply: Some(RESEARCH_REPLY),
        ..Default::default()
    });
    let h = channel_fixture(Arc::new(SingleModelGateway {
        one: One(models),
        fast: vec!["scripted".into()],
        smart: vec!["scripted".into()],
        models: None,
    }));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release_first = Arc::new(tokio::sync::Notify::new());
    let saw_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    assert!(h.core.set_researcher(Arc::new(GatedBlockingResearcher {
        calls: calls.clone(),
        entered: entered.clone(),
        release_first: release_first.clone(),
        saw_stop: saw_stop.clone(),
    })));
    let (bot, _) =
        FakeChannel::seed_bot_connection(&h.store, &caller(WS, ME), "uoncall", "值班小运").unwrap();
    h.fake.space(
        "C_BOT_RICH",
        "富媒体与引用群",
        SpaceKind::Group,
        false,
        &[("upx", "主人"), ("ulilei", "李雷")],
    );
    h.store
        .write(|tx| {
            let now = h.channels.now();
            steve_channels::spaces::set_account_rules(
                tx,
                &steve_store::base::Viewer::bare(WS, ME),
                &bot,
                &json!([{"when": {"kind": "mention_or_dm"}, "act": "reply"}]),
                now,
            )?;
            steve_channels::spaces::locate_or_create(
                tx,
                &steve_channels::spaces::NewSpace {
                    ws: WS,
                    system_id: FakeChannel::SYSTEM,
                    connection_id: &bot,
                    kind: SpaceKind::Group,
                    external_id: "C_BOT_RICH",
                    name: "富媒体与引用群",
                    member_count: 2,
                    bot_count: None,
                    membership_verified_conn: None,
                    has_external: false,
                    participation_mode: steve_types::ParticipationMode::Active,
                    now,
                    platform: Some(FakeChannel::SYSTEM),
                },
            )?;
            Ok::<_, steve_channels::ChannelError>(())
        })
        .unwrap();

    let mention_bot = steve_channels::Mention {
        handle: None,
        name: "值班小运".into(),
        is_connection: true,
    };
    let mut blocker = FakeChannel::message("C_BOT_RICH", "r-block", "upx", "先占住队列");
    blocker.mentions.push(mention_bot.clone());
    let in_block = h.channels.on_message(WS, &bot, blocker).await.unwrap();
    let conv = steve_channels::conversations::conv_space(&in_block.space_id);
    eventually_sync("blocker turn active in researcher", || {
        calls.load(std::sync::atomic::Ordering::SeqCst) >= 1
    })
    .await;

    // 1. Two distinct pure-image messages (`text = ""` -> `"[消息]"`) must NOT dedup!
    let mut img1 = FakeChannel::message("C_BOT_RICH", "r-img-1", "ulilei", "");
    img1.attachments = vec![json!({"type": "image", "key": "img_key_1"})];
    img1.mentions.push(mention_bot.clone());
    let in_img1 = h.channels.on_message(WS, &bot, img1).await.unwrap();
    let turn_img1 = record_of(&h, &conv, &in_img1.message_id)["turn"]
        .as_str()
        .expect("img1 turn")
        .to_string();

    let mut img2 = FakeChannel::message("C_BOT_RICH", "r-img-2", "ulilei", "");
    img2.attachments = vec![json!({"type": "image", "key": "img_key_2"})];
    img2.mentions.push(mention_bot.clone());
    let in_img2 = h.channels.on_message(WS, &bot, img2).await.unwrap();
    let turn_img2 = record_of(&h, &conv, &in_img2.message_id)["turn"]
        .as_str()
        .expect("img2 turn")
        .to_string();
    assert_ne!(
        turn_img2, turn_img1,
        "two pure-image messages with placeholder [消息] must NOT dedup"
    );

    // 2. Two quote-replies with identical text "同意" against different `reply_to` parents must NOT dedup!
    let mut rep1 = FakeChannel::message("C_BOT_RICH", "r-rep-1", "ulilei", "同意");
    rep1.reply_to = Some("om_parent_1".into());
    rep1.mentions.push(mention_bot.clone());
    let in_rep1 = h.channels.on_message(WS, &bot, rep1).await.unwrap();
    let turn_rep1 = record_of(&h, &conv, &in_rep1.message_id)["turn"]
        .as_str()
        .expect("rep1 turn")
        .to_string();

    let mut rep2 = FakeChannel::message("C_BOT_RICH", "r-rep-2", "ulilei", "同意");
    rep2.reply_to = Some("om_parent_2".into());
    rep2.mentions.push(mention_bot.clone());
    let in_rep2 = h.channels.on_message(WS, &bot, rep2).await.unwrap();
    let turn_rep2 = record_of(&h, &conv, &in_rep2.message_id)["turn"]
        .as_str()
        .expect("rep2 turn")
        .to_string();
    assert_ne!(
        turn_rep2, turn_rep1,
        "two quote-replies with different reply_to targets must NOT dedup"
    );

    // 3. Unkeyed attachments (even without `key`) must NOT dedup.
    let mut uk1 = FakeChannel::message("C_BOT_RICH", "r-uk-1", "ulilei", "");
    uk1.attachments = vec![json!({"type": "image"})];
    uk1.mentions.push(mention_bot.clone());
    let in_uk1 = h.channels.on_message(WS, &bot, uk1).await.unwrap();
    let turn_uk1 = record_of(&h, &conv, &in_uk1.message_id)["turn"]
        .as_str()
        .expect("uk1 turn")
        .to_string();

    let mut uk2 = FakeChannel::message("C_BOT_RICH", "r-uk-2", "ulilei", "");
    uk2.attachments = vec![json!({"type": "image"})];
    uk2.mentions.push(mention_bot.clone());
    let in_uk2 = h.channels.on_message(WS, &bot, uk2).await.unwrap();
    let turn_uk2 = record_of(&h, &conv, &in_uk2.message_id)["turn"]
        .as_str()
        .expect("uk2 turn")
        .to_string();
    assert_ne!(turn_uk2, turn_uk1, "unkeyed attachments must fail open");

    // 4. Captioned image turns (`text = "看这个"` + attachments) must NOT dedup.
    let mut cap1 = FakeChannel::message("C_BOT_RICH", "r-cap-1", "ulilei", "看这个");
    cap1.attachments = vec![json!({"type": "image", "key": "cap_1"})];
    cap1.mentions.push(mention_bot.clone());
    let in_cap1 = h.channels.on_message(WS, &bot, cap1).await.unwrap();
    let turn_cap1 = record_of(&h, &conv, &in_cap1.message_id)["turn"]
        .as_str()
        .expect("cap1 turn")
        .to_string();

    let mut cap2 = FakeChannel::message("C_BOT_RICH", "r-cap-2", "ulilei", "看这个");
    cap2.attachments = vec![json!({"type": "image", "key": "cap_2"})];
    cap2.mentions.push(mention_bot.clone());
    let in_cap2 = h.channels.on_message(WS, &bot, cap2).await.unwrap();
    let turn_cap2 = record_of(&h, &conv, &in_cap2.message_id)["turn"]
        .as_str()
        .expect("cap2 turn")
        .to_string();
    assert_ne!(
        turn_cap2, turn_cap1,
        "captioned images must not be dedupped without digesting attachments"
    );

    // 5. Literal text `"[消息]"` WITHOUT attachments or `reply_to` MUST still dedup (zero text heuristics #55).
    let mut lit1 = FakeChannel::message("C_BOT_RICH", "r-lit-1", "ulilei", "[消息]");
    lit1.mentions.push(mention_bot.clone());
    let in_lit1 = h.channels.on_message(WS, &bot, lit1).await.unwrap();
    let turn_lit1 = record_of(&h, &conv, &in_lit1.message_id)["turn"]
        .as_str()
        .expect("lit1 turn")
        .to_string();

    let mut lit2 = FakeChannel::message("C_BOT_RICH", "r-lit-2", "ulilei", "[消息]");
    lit2.mentions.push(mention_bot);
    let in_lit2 = h.channels.on_message(WS, &bot, lit2).await.unwrap();
    let rec_lit2 = record_of(&h, &conv, &in_lit2.message_id);
    assert!(
        rec_lit2["turn"].is_null(),
        "plain text [消息] without attachments/reply_to must still in-flight dedup: {rec_lit2}"
    );
    assert_eq!(rec_lit2["handling"]["state"], "skipped", "{rec_lit2}");
    assert_eq!(
        rec_lit2["handling"]["label"], "已合并到处理中的相同消息",
        "{rec_lit2}"
    );
    assert!(
        rec_lit2["handling"]["reason"]
            .as_str()
            .is_some_and(|s| s.contains(&turn_lit1)),
        "{rec_lit2}"
    );

    let _ = post_stop(&h, caller(WS, ME), &conv, None).await;
    release_first.notify_waiters();
}
