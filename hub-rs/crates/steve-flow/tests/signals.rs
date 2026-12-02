//! S1 acceptance plus the rules and the `/signals`, `/sources`
//! routes, on a temp store with the fake event adapter.

use std::sync::Arc;
use std::time::Duration;
use steve_store::testkit::flow as fixtures;

use axum::body::Bytes;
use axum::http::HeaderMap;
use serde_json::{Value, json};
use steve_flow::adapter::{ActorRef, DropReason, Ingested, PushRequest, RawEvent};
use steve_flow::ingest::{self, LABEL_NO_FLOW, LABEL_RECORD};
use steve_flow::testkit::{FakeEventAdapter, FlowEnv};
use steve_flow::{AdapterError, EventAdapter, EventSink, retention, signals};
use steve_modules::testkit::{ME, OTHER, WS, WS2, call, caller};
use steve_store::BusEvent;

const DAY: i64 = 24 * 3_600_000;

fn setup(fake: FakeEventAdapter) -> (FlowEnv, Arc<FakeEventAdapter>) {
    let fake = Arc::new(fake);
    let e = FlowEnv::with_events(vec![fake.clone() as Arc<dyn EventAdapter>]);
    (e, fake)
}

fn polling() -> (FlowEnv, Arc<FakeEventAdapter>) {
    setup(FakeEventAdapter::poll_every(Duration::from_secs(120)))
}

async fn get(e: &FlowEnv, who: &str, path: &str) -> (u16, Value) {
    call(&e.router(), Some(&caller(WS, who)), "GET", path, None).await
}

async fn patch_source(e: &FlowEnv, body: Value) -> Value {
    let (st, v) = call(
        &e.router(),
        Some(&caller(WS, ME)),
        "PATCH",
        "/sources/fake_mail",
        Some(&body),
    )
    .await;
    assert_eq!(st, 200, "{v}");
    v
}

fn events(e: &FlowEnv) -> Vec<(String, String, String, String)> {
    fixtures::event_outcomes(e.env.store()).unwrap()
}

fn push_req(sig: &str, body: Value) -> PushRequest {
    let mut headers = HeaderMap::new();
    headers.insert("x-fake-signature", sig.parse().unwrap());
    PushRequest {
        headers,
        body: Bytes::from(body.to_string()),
    }
}

#[tokio::test]
async fn three_pushed_two_stored_all_recorded() {
    let (e, _) = setup(FakeEventAdapter::push());
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    // the IMPORTANT scope only records
    patch_source(
        &e,
        json!({"scopes": [{"connection_id": con, "ext_id": "IMPORTANT", "mode": "record"}]}),
    )
    .await;
    let body = json!([
        {"type": "mail.new", "id": "m1", "summary": "Sarah：周五评审能改到下午 2 点吗？"},
        {"type": "mail.new", "id": "m1", "summary": "Sarah：周五评审能改到下午 2 点吗？"},
        {"type": "mail.new", "id": "m2", "scope": "IMPORTANT", "summary": "季度账单"},
        {"type": "mail.bulk", "id": "m3", "summary": "订阅周刊"},
    ]);
    let out = ingest::push(&e.flow, WS, &con, &push_req("ok", body))
        .await
        .unwrap();
    assert!(matches!(out[0], Ingested::Stored { .. }));
    assert_eq!(
        out[1],
        Ingested::Duplicate {
            id: out[0].id().unwrap().into()
        }
    );
    assert!(matches!(out[2], Ingested::Stored { .. }));
    assert_eq!(out[3], Ingested::Dropped(DropReason::TypeOff));
    let rows = events(&e);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        (
            "m1".into(),
            "mail.new".into(),
            "recorded".into(),
            LABEL_NO_FLOW.into()
        )
    );
    assert_eq!(
        rows[1],
        (
            "m2".into(),
            "mail.new".into(),
            "recorded".into(),
            LABEL_RECORD.into()
        )
    );
    // the dropped one still counts on the source page
    let (_, v) = get(&e, ME, "/sources").await;
    let bulk = v[0]["types"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "mail.bulk")
        .unwrap()
        .clone();
    assert_eq!(bulk["on"], false);
    assert_eq!(bulk["n24"], 1);
}

#[tokio::test]
async fn bad_signature_writes_nothing() {
    let (e, _) = setup(FakeEventAdapter::push());
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let r = ingest::push(
        &e.flow,
        WS,
        &con,
        &push_req(
            "nope",
            json!([{"type": "mail.new", "id": "m1", "summary": "x"}]),
        ),
    )
    .await;
    assert_eq!(r, Err(AdapterError::BadSignature));
    assert!(events(&e).is_empty());
    // a polling connection does not take pushes
    let (p, _) = polling();
    let con2 = p.connection(WS, FakeEventAdapter::ID, None, ME);
    let r = ingest::push(&p.flow, WS, &con2, &push_req("ok", json!([]))).await;
    assert_eq!(r, Err(AdapterError::BadSignature));
}

#[tokio::test]
async fn paused_receives_nothing_and_resume_does_not_catch_up() {
    let (e, fake) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    // first poll sets the cursor at the end: no backlog
    fake.emit(FakeEventAdapter::event(
        "mail.new",
        "old",
        "INBOX",
        "旧邮件",
    ));
    assert_eq!(ingest::poll_connection(&e.flow, WS, &con).await.unwrap(), 0);

    fake.emit(FakeEventAdapter::event("mail.new", "a", "INBOX", "第一封"));
    assert_eq!(ingest::poll_connection(&e.flow, WS, &con).await.unwrap(), 1);

    let v = patch_source(&e, json!({"paused": true})).await;
    assert_eq!(v["paused"], true);
    fake.emit(FakeEventAdapter::event(
        "mail.new",
        "b",
        "INBOX",
        "暂停期间",
    ));
    assert_eq!(ingest::poll_connection(&e.flow, WS, &con).await.unwrap(), 0);

    let v = patch_source(&e, json!({"paused": false})).await;
    assert_eq!(v["paused"], false);
    assert_eq!(ingest::poll_connection(&e.flow, WS, &con).await.unwrap(), 0);
    fake.emit(FakeEventAdapter::event(
        "mail.new",
        "c",
        "INBOX",
        "恢复以后",
    ));
    assert_eq!(ingest::poll_connection(&e.flow, WS, &con).await.unwrap(), 1);

    let ids: Vec<String> = events(&e).into_iter().map(|r| r.0).collect();
    assert_eq!(ids, ["a", "c"]);
    // direct ingest while paused is dropped as well
    patch_source(&e, json!({"paused": true})).await;
    let r = e
        .flow
        .ingest(
            WS,
            Some(&con),
            FakeEventAdapter::event("mail.new", "d", "INBOX", "x"),
        )
        .await
        .unwrap();
    assert_eq!(r, Ingested::Dropped(DropReason::Paused));
}

#[tokio::test]
async fn poller_backs_off_after_a_failure() {
    let (e, fake) = polling();
    e.connection(WS, FakeEventAdapter::ID, None, ME);
    let mut p = steve_flow::Poller::new(e.flow.clone());
    assert_eq!(p.tick().await, 1);
    assert_eq!(p.tick().await, 0, "not due again yet");
    e.env.clock.advance(120_000);
    *fake.fail_next.lock().unwrap() =
        Some(steve_modules::accounts::connections::ProviderError::Transient("连不上".into()));
    assert_eq!(p.tick().await, 1);
    e.env.clock.advance(120_000);
    assert_eq!(
        p.tick().await,
        0,
        "backing off: 4 minutes after one failure"
    );
    e.env.clock.advance(120_000);
    assert_eq!(p.tick().await, 1);
}

#[tokio::test]
async fn raw_is_gone_after_retention_but_the_summary_stays() {
    let (e, _) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let r = e
        .flow
        .ingest(
            WS,
            Some(&con),
            FakeEventAdapter::event("mail.new", "m1", "INBOX", "合同终稿"),
        )
        .await
        .unwrap();
    let id = r.id().unwrap().to_string();
    // a run that handled it keeps its node and timing, loses its data
    fixtures::seed_handled_signal(e.env.store(), &id).unwrap();
    let (st, v) = get(&e, ME, &format!("/signals/{id}/raw")).await;
    assert_eq!(st, 200);
    assert_eq!(v["payload"]["text"], "原文：合同终稿");

    e.env.clock.advance(6 * DAY);
    let s = retention::sweep(&e.flow, e.flow.now()).unwrap();
    assert_eq!(s.payloads, 0, "keepRaw defaults to 7 days");

    e.env.clock.advance(2 * DAY);
    let s = retention::sweep(&e.flow, e.flow.now()).unwrap();
    assert_eq!((s.payloads, s.runs), (1, 1));
    let (st, v) = get(&e, ME, &format!("/signals/{id}/raw")).await;
    assert_eq!(st, 410);
    assert_eq!(v["error"], signals::RAW_GONE);
    let (st, v) = get(&e, ME, &format!("/signals/{id}")).await;
    assert_eq!(st, 200);
    assert_eq!(v["summary"], "合同终稿");
    assert_eq!(v["raw_available"], false);
    let step = &v["runs"][0]["steps"][0];
    assert_eq!(step["input"], json!({"purged": true}));
    assert_eq!(step["output"], json!({"purged": true}));
    assert_eq!(step["node_id"], "t");
    assert_eq!(step["ms"], 0.5);
    assert_eq!(
        e.run_row("run_x").context,
        serde_json::from_str::<Value>(retention::PURGED).unwrap()
    );

    // the event row goes after a year
    e.env.clock.advance(400 * DAY);
    let s = retention::sweep(&e.flow, e.flow.now()).unwrap();
    assert_eq!(s.events_deleted, 1);
}

#[tokio::test]
async fn keep_raw_setting_is_read_per_workspace() {
    let (e, _) = polling();
    fixtures::raw_retention_settings(e.env.store()).unwrap();
    e.env
        .store()
        .read::<_, steve_store::StoreError>(|c| {
            assert_eq!(retention::keep_raw_days(c, WS).unwrap(), 30);
            assert_eq!(
                retention::keep_raw_days(c, WS2).unwrap(),
                7,
                "not an allowed value"
            );
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    assert_eq!(retention::keep_raw_setting()["def"], "7");
}

#[tokio::test]
async fn single_user_reads_private_events_without_crossing_workspaces_or_connection_ownership() {
    let (e, _) = polling();
    let mine = e.connection(WS, FakeEventAdapter::ID, Some(OTHER), OTHER);
    let shared = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let p = e
        .flow
        .ingest(
            WS,
            Some(&mine),
            FakeEventAdapter::event("mail.new", "p1", "INBOX", "私人邮件"),
        )
        .await
        .unwrap();
    let s = e
        .flow
        .ingest(
            WS,
            Some(&shared),
            FakeEventAdapter::event("mail.new", "s1", "INBOX", "公共邮箱"),
        )
        .await
        .unwrap();
    let (pid, sid) = (p.id().unwrap(), s.id().unwrap());

    let (st, _) = get(&e, ME, &format!("/signals/{pid}")).await;
    assert_eq!(st, 200);
    let (st, _) = get(&e, ME, &format!("/signals/{pid}/raw")).await;
    assert_eq!(st, 200);
    let (st, _) = get(&e, OTHER, &format!("/signals/{sid}")).await;
    assert_eq!(st, 200);
    let (st, v) = get(&e, ME, &format!("/signals/{pid}")).await;
    assert_eq!(st, 200);
    assert_eq!(v["connection"]["id"], mine.as_str());

    let (_, v) = get(&e, OTHER, "/signals").await;
    assert_eq!(v["stats"]["total"], 2);
    assert!(
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == pid)
    );
    let (_, v) = get(&e, ME, "/signals").await;
    assert_eq!(v["stats"]["total"], 2);
    // another workspace sees neither
    let (st, _) = call(
        &e.router(),
        Some(&caller(WS2, ME)),
        "GET",
        &format!("/signals/{sid}"),
        None,
    )
    .await;
    assert_eq!(st, 404);
    // Connection ownership remains independent of reading its stored signals.
    let (_, v) = get(&e, ME, "/sources").await;
    assert_eq!(v[0]["connections"].as_array().unwrap().len(), 1);
    // Read audiences still cover personal signals whose connection disappeared.
    for visibility in ["private", "team:unjoined", "space:unjoined"] {
        steve_store::testkit::flow::signal_without_connection(e.env.store(), pid, visibility)
            .unwrap();
        let viewer = steve_store::base::Viewer::bare(WS, ME);
        e.env
            .store()
            .read::<_, steve_store::StoreError>(|r| {
                let found = signals::list(r, &viewer, &signals::Filter::default())?;
                assert_eq!(found["stats"]["total"], 2);
                assert_eq!(signals::own(r, &viewer, pid)?.id, pid);
                assert!(signals::raw(r, &viewer, pid)?.is_some());
                assert!(signals::own(r, &steve_store::base::Viewer::bare(WS2, ME), pid).is_err());
                Ok(())
            })
            .unwrap();
    }
}

#[tokio::test]
async fn sender_is_identified_and_shown() {
    let (e, _) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let mut ev = FakeEventAdapter::event("mail.new", "m1", "INBOX", "Sarah（Acme）：评审改时间");
    ev.actor = Some(ActorRef::handle(
        "mail",
        "sarah@acme.example",
        Some("Sarah Chen".into()),
    ));
    ev.group_key = Some("acme.example".into());
    let id = e
        .flow
        .ingest(WS, Some(&con), ev)
        .await
        .unwrap()
        .id()
        .unwrap()
        .to_string();
    let (_, v) = get(&e, ME, &format!("/signals/{id}")).await;
    assert_eq!(v["actor"]["name"], "Sarah Chen");
    assert!(v["actor"]["party_id"].as_str().unwrap().starts_with("ct"));
    assert_eq!(v["group_key"], "acme.example");
}

#[tokio::test]
async fn list_filters_and_stats() {
    let (e, _) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    for (id, s) in [("a", "合同终稿"), ("b", "周报"), ("c", "发票")] {
        e.flow
            .ingest(
                WS,
                Some(&con),
                FakeEventAdapter::event("mail.new", id, "INBOX", s),
            )
            .await
            .unwrap();
    }
    fixtures::seed_signal_needs_reply(e.env.store()).unwrap();
    let (_, v) = get(&e, ME, "/signals").await;
    assert_eq!(
        v["stats"],
        json!({"total": 3, "need": 1, "failed": 0, "blocked": 0, "item": 0, "linked": 0, "quiet": 2})
    );
    assert_eq!(v["by_flow"], json!([]));
    assert_eq!(v["blocked_groups"], json!([]));
    assert_eq!(v["items"][0]["summary"], "发票", "newest first");
    let (_, v) = get(&e, ME, "/signals?q=%E5%91%A8%E6%8A%A5").await; // 周报
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    let (_, v) = get(&e, ME, "/signals?q=%E7%A1%AE%E8%AE%A4").await; // 确认 (outcome label)
    assert_eq!(v["items"][0]["summary"], "合同终稿");
    let (_, v) = get(&e, ME, "/signals?q=%E9%82%AE%E4%BB%B6").await; // 邮件 (source name)
    assert_eq!(v["items"].as_array().unwrap().len(), 3);
    let (_, v) = get(&e, ME, "/signals?outcome=need").await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    assert_eq!(v["stats"]["total"], 3);
    let (_, v) = get(&e, ME, "/signals?source=github").await;
    assert_eq!(v["stats"]["total"], 0);
    let (st, _) = get(&e, ME, "/signals?range=1y").await;
    assert_eq!(st, 400);
    e.env.clock.advance(3 * DAY);
    let (_, v) = get(&e, ME, "/signals").await;
    assert_eq!(v["stats"]["total"], 0);
    let (_, v) = get(&e, ME, "/signals?range=7d").await;
    assert_eq!(v["stats"]["total"], 3);
}

#[tokio::test]
async fn list_day_boundary_prefers_user_timezone_then_hub_zone() {
    use chrono::DateTime;

    let (e, _) = polling();
    let now = DateTime::parse_from_rfc3339("2026-11-18T23:30:00Z")
        .unwrap()
        .timestamp_millis();
    e.env.clock.set(now);
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    e.flow
        .ingest(
            WS,
            Some(&con),
            FakeEventAdapter::event("mail.new", "a", "INBOX", "boundary"),
        )
        .await
        .unwrap();
    fixtures::signal_timezone_boundary(e.env.store(), WS, ME, now).unwrap();
    // Tokyo is already Nov 19: yesterday's signal is excluded, unlike London's Nov 18.
    let path = "/signals?range=today";
    let (st, v) = get(&e, ME, path).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["stats"]["total"], 0);
    fixtures::set_user_timezone(e.env.store(), ME, Some("Europe/London")).unwrap();
    let (st, v) = get(&e, ME, path).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["stats"]["total"], 1, "user London includes Nov 18");
    fixtures::set_user_timezone(e.env.store(), ME, None).unwrap();
    let since = signals::Range::Today.since(now, steve_runtime::tz::Zone::system().name());
    let (st, v) = get(&e, ME, path).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        v["stats"]["total"],
        i64::from(now - 12 * 3_600_000 >= since)
    );
}

/// An enabled flow with an event trigger on `mail` taking `types`.
fn flow_with_trigger(e: &FlowEnv, id: &str, types: Value, conns: Value) {
    fixtures::seed_mail_trigger(e.env.store(), id, &types, &conns).unwrap();
}

#[tokio::test]
async fn matching_triggers_open_runs_and_the_event_settles() {
    let (e, _) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let other = e.connection(WS, FakeEventAdapter::ID, None, ME);
    flow_with_trigger(&e, "flw_a", json!(["mail.new"]), json!([]));
    flow_with_trigger(&e, "flw_b", json!(["mail.reply"]), json!([]));
    flow_with_trigger(&e, "flw_c", json!([]), json!([other]));

    // a reply is also a mail.new: flw_a and flw_b take it, flw_c is for the other connection
    let mut ev = FakeEventAdapter::event("mail.reply", "r1", "INBOX", "回复：报价");
    ev.also = vec!["mail.new".into()];
    let Ingested::Stored { id, runs } = e.flow.ingest(WS, Some(&con), ev).await.unwrap() else {
        panic!("not stored")
    };
    assert_eq!(runs.len(), 2);
    let rows = e.event_runs(&id);
    let mut flows: Vec<_> = rows.iter().map(|r| r.flow_id.as_str()).collect();
    flows.sort_unstable();
    assert_eq!(flows, ["flw_a", "flw_b"]);
    assert!(rows.iter().all(|r| r.flow_version == 2));

    // the graphs are only a trigger: both runs end without a result, so the event is `recorded`
    let last = std::sync::Mutex::new(Value::Null);
    steve_runtime::testkit::eventually("both triggered graphs settle as recorded", || async {
        let (_, v) = get(&e, ME, &format!("/signals/{id}")).await;
        let ready = v["outcome"] == "recorded" && v["runs"][1]["status"] == "done";
        *last.lock().unwrap() = v;
        ready
    })
    .await;
    let v = last.into_inner().unwrap();
    assert_eq!(v["runs"].as_array().unwrap().len(), 2);
    assert_eq!(v["flow"]["name"], "邮件分诊");
}

#[tokio::test]
async fn settle_takes_the_heaviest_outcome() {
    let (e, _) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let id = e
        .flow
        .ingest(
            WS,
            Some(&con),
            FakeEventAdapter::event("mail.new", "m", "INBOX", "x"),
        )
        .await
        .unwrap()
        .id()
        .unwrap()
        .to_string();
    let run = |rid: &str, status: &str, outcome: Option<&str>, label: &str, ctx: Value| {
        fixtures::seed_signal_run(
            e.env.store(),
            &fixtures::SignalRunFixture {
                rid,
                id: &id,
                status,
                outcome,
                label,
                ctx: &ctx,
            },
        )
        .unwrap();
    };
    let settle = || e.env.store().write(|tx| signals::settle(tx, &id)).unwrap();
    let row = || fixtures::signal_settlement(e.env.store(), &id).unwrap();
    run("r1", "failed", None, "出错了", json!({}));
    run("r2", "running", None, "", json!({}));
    settle();
    assert_eq!(row().0, "pending", "a run is still going");
    let mut run_row = e.run_row("r2");
    run_row.status = "done".into();
    e.env
        .store()
        .write(|w| steve_store::RunRows(w).save(&run_row))
        .unwrap();
    settle();
    assert_eq!(row().0, "failed");
    run("r3", "done", Some("digest"), "进汇报", json!({}));
    run(
        "r4",
        "done",
        Some("item"),
        "建了事项",
        json!({"reason": "有截止日期"}),
    );
    run("r5", "done", Some("ignored"), "已忽略", json!({}));
    assert!(settle().is_some());
    assert_eq!(
        row(),
        (
            "item".into(),
            "建了事项".into(),
            "有截止日期".into(),
            Some("r4".into()),
            Some("ST-9".into())
        )
    );
    assert!(settle().is_none(), "unchanged");
}

#[tokio::test]
async fn waiting_event_nodes_are_found() {
    use async_trait::async_trait;
    use std::sync::Mutex;
    use steve_flow::{FlowCx, FlowError, RunExecutor, RunStatus};

    #[derive(Default)]
    struct Spy(Mutex<Vec<(String, String, String)>>);
    #[async_trait]
    impl RunExecutor for Spy {
        async fn drive(&self, _: &FlowCx, _: &str) -> Result<RunStatus, FlowError> {
            Ok(RunStatus::Done)
        }
        async fn resume_event(
            &self,
            _: &FlowCx,
            run: &str,
            node: &str,
            evt: &str,
        ) -> Result<RunStatus, FlowError> {
            self.0
                .lock()
                .unwrap()
                .push((run.into(), node.into(), evt.into()));
            Ok(RunStatus::Running)
        }
    }
    let fake = Arc::new(FakeEventAdapter::poll_every(Duration::from_secs(60)));
    let base = FlowEnv::with_events(vec![fake.clone() as Arc<dyn EventAdapter>]);
    let spy = Arc::new(Spy::default());
    let setup = steve_flow::FlowSetup::new(base.core.clone());
    let flow = setup.build(base.env.modules.clone(), spy.clone());
    let con = base.connection(WS, FakeEventAdapter::ID, None, ME);
    fixtures::seed_mail_and_github_waits(base.env.store()).unwrap();
    // an event that must not drive a flow on (a bot the channel's loop guard stopped) wakes nothing
    let mut quiet = FakeEventAdapter::event("mail.reply", "m0", "INBOX", "回复");
    quiet.actor = None;
    quiet.wake = false;
    ingest::ingest(&flow, WS, Some(&con), quiet).await.unwrap();
    // Negative window: the muted event must not enqueue a delayed resume callback.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(spy.0.lock().unwrap().is_empty(), "not woken");
    // `flow` has no adapters: the type defaults are “on”
    let mut ev = FakeEventAdapter::event("mail.reply", "m", "INBOX", "回复");
    ev.actor = None;
    let r = ingest::ingest(&flow, WS, Some(&con), ev).await.unwrap();
    steve_runtime::testkit::eventually_sync("the matching event resumes its wait node", || {
        !spy.0.lock().unwrap().is_empty()
    })
    .await;
    assert_eq!(
        *spy.0.lock().unwrap(),
        vec![("run_w".into(), "w".into(), r.id().unwrap().to_string())]
    );
}

#[tokio::test]
async fn sources_page_patch_and_refresh_scopes() {
    let (e, fake) = polling();
    let (_, v) = get(&e, ME, "/sources").await;
    assert_eq!(v[0]["adapter"], "fake_mail");
    assert_eq!(v[0]["paused"], false);
    assert_eq!(v[0]["connections"], json!([]));
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    flow_with_trigger(&e, "flw_a", json!(["mail.new"]), json!([]));

    let (st, v) = call(
        &e.router(),
        Some(&caller(WS, ME)),
        "POST",
        "/sources/fake_mail/refresh-scopes",
        None,
    )
    .await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        v["scopes"],
        json!([
            {"connection_id": con, "ext_id": "INBOX", "name": "收件箱", "mode": "receive"},
            {"connection_id": con, "ext_id": "IMPORTANT", "name": "重要", "mode": "receive"},
        ])
    );
    let new = &v["types"][0];
    assert_eq!(
        (
            new["key"].as_str(),
            new["on"].as_bool(),
            new["flows"].as_i64()
        ),
        (Some("mail.new"), Some(true), Some(1))
    );

    let v = patch_source(
        &e,
        json!({"triage_bot": "ops", "types": {"mail.new": {"on": false}},
               "scopes": [{"connection_id": con, "ext_id": "IMPORTANT", "mode": "ignore"}]}),
    )
    .await;
    assert_eq!(v["triage_bot"], "ops");
    assert_eq!(v["types"][0]["on"], false);
    assert_eq!(v["scopes"][1]["mode"], "ignore");
    // a refresh keeps modes, drops vanished scopes, adds new ones as receive
    *fake.scopes.lock().unwrap() = vec![
        steve_flow::ScopeDef::new("IMPORTANT", "重要"),
        steve_flow::ScopeDef::new("WORK", "工作"),
    ];
    let (_, v) = call(
        &e.router(),
        Some(&caller(WS, ME)),
        "POST",
        "/sources/fake_mail/refresh-scopes",
        None,
    )
    .await;
    assert_eq!(
        v["scopes"],
        json!([
            {"connection_id": con, "ext_id": "IMPORTANT", "name": "重要", "mode": "ignore"},
            {"connection_id": con, "ext_id": "WORK", "name": "工作", "mode": "receive"},
        ])
    );
    let r = e
        .flow
        .ingest(
            WS,
            Some(&con),
            FakeEventAdapter::event("mail.reply", "x", "IMPORTANT", "x"),
        )
        .await
        .unwrap();
    assert_eq!(r, Ingested::Dropped(DropReason::ScopeIgnored));

    // errors
    let r = |body: Value, path: &'static str| {
        let router = e.router();
        async move { call(&router, Some(&caller(WS, ME)), "PATCH", path, Some(&body)).await }
    };
    assert_eq!(r(json!({"paused": true}), "/sources/nope").await.0, 404);
    let (st, v) = r(json!({"triage_bot": "w2bot"}), "/sources/fake_mail").await;
    assert_eq!((st, v["error"].as_str()), (404, Some("没有这个 Bot")));
    let (st, v) = r(
        json!({"types": {"mail.nope": {"on": true}}}),
        "/sources/fake_mail",
    )
    .await;
    assert_eq!((st, v["error"].as_str()), (400, Some("参数不对：types")));
    let (st, _) = r(
        json!({"scopes": [{"connection_id": "con_x", "ext_id": "A", "mode": "record"}]}),
        "/sources/fake_mail",
    )
    .await;
    assert_eq!(st, 404);
    let (st, _) = r(json!({"triage_bot": null}), "/sources/fake_mail").await;
    assert_eq!(st, 200);
}

#[tokio::test]
async fn signal_events_are_coalesced() {
    let (e, _) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    e.env.take_events();
    let mut last = String::new();
    for i in 0..5 {
        last = e
            .flow
            .ingest(
                WS,
                Some(&con),
                FakeEventAdapter::event("mail.new", &format!("m{i}"), "INBOX", "x"),
            )
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
    }
    // Freeze only after the real ingest writes completed. The existing observation window now
    // runs in virtual time, visiting intermediate timer deadlines rather than jumping past them.
    tokio::time::pause();
    steve_runtime::testkit::quiet_for(signals::COALESCE + Duration::from_millis(200)).await;
    let sig: Vec<BusEvent> = e
        .env
        .take_events()
        .into_iter()
        .filter(|x| {
            matches!(
                x,
                steve_types::BusEvent::Domain(steve_types::DomainEvent::Automation(
                    steve_types::AutomationEvent::Signal { .. }
                ))
            )
        })
        .collect();
    assert_eq!(
        sig,
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Automation(steve_types::AutomationEvent::Signal {
                id: {
                    let value: String = last;
                    steve_types::SignalId::from(value)
                },
                ws: {
                    let value: String = WS.into();
                    steve_types::WorkspaceId::from(value)
                }
            })
        )]
    );
}

#[tokio::test]
async fn ingest_rules_without_a_connection() {
    let (e, _) = polling();
    // time/item/manual events have no connection; dedupe by source
    let ev = RawEvent::new("item", "item.done", "ST-3", 1, "ST-3 完成了");
    let a = e.flow.ingest(WS, None, ev.clone()).await.unwrap();
    let b = e.flow.ingest(WS, None, ev.clone()).await.unwrap();
    assert_eq!(
        b,
        Ingested::Duplicate {
            id: a.id().unwrap().into()
        }
    );
    // the same id in another workspace is another event
    let c = e.flow.ingest(WS2, None, ev).await.unwrap();
    assert!(matches!(c, Ingested::Stored { .. }));
    // record_only, summaries cut to 200 characters
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let mut ev = FakeEventAdapter::event("mail.new", "old", "INBOX", &"长".repeat(300));
    ev.record_only = Some("接入时同步的旧邮件".into());
    flow_with_trigger(&e, "flw_a", json!([]), json!([]));
    let r = e.flow.ingest(WS, Some(&con), ev).await.unwrap();
    assert_eq!(
        r,
        Ingested::Stored {
            id: r.id().unwrap().into(),
            runs: vec![]
        }
    );
    let (_, v) = get(&e, ME, &format!("/signals/{}", r.id().unwrap())).await;
    assert_eq!(v["outcome_label"], "接入时同步的旧邮件");
    assert_eq!(v["summary"].as_str().unwrap().chars().count(), 200);
    // a connection of another workspace
    let err = e
        .flow
        .ingest(
            WS2,
            Some(&con),
            FakeEventAdapter::event("mail.new", "z", "INBOX", "x"),
        )
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "没有这个连接");
    let err = e
        .flow
        .ingest(WS, None, RawEvent::new("item", "", "x", 1, "x"))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "参数不对：type_key");
}

/// Y1: an event that can't be stored stops the pass before the cursor moves; the next poll reads
/// the batch again, what was stored before it is a duplicate, nothing is lost. A malformed event is
/// skipped instead (it would hold the source forever).
#[tokio::test]
async fn a_failed_event_keeps_the_cursor_and_the_next_poll_reads_it_again() {
    let (e, fake) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    assert_eq!(ingest::poll_connection(&e.flow, WS, &con).await.unwrap(), 0);
    fixtures::reject_second_signal(e.env.store()).unwrap();
    for id in ["a", "b", "c"] {
        fake.emit(FakeEventAdapter::event("mail.new", id, "INBOX", id));
    }
    fake.emit(FakeEventAdapter::event("", "bad", "INBOX", "没有类型"));
    assert!(ingest::poll_connection(&e.flow, WS, &con).await.is_err());
    let ids = |e: &FlowEnv| -> Vec<String> { events(e).into_iter().map(|r| r.0).collect() };
    assert_eq!(ids(&e), ["a"], "stopped at b, c not read past it");
    fixtures::allow_second_signal(e.env.store()).unwrap();
    assert_eq!(ingest::poll_connection(&e.flow, WS, &con).await.unwrap(), 2);
    assert_eq!(
        ids(&e),
        ["a", "b", "c"],
        "a again is a duplicate, the malformed one skipped"
    );
    assert_eq!(ingest::poll_connection(&e.flow, WS, &con).await.unwrap(), 0);
}

#[tokio::test]
async fn stats_and_flow_counts_aggregate_beyond_max_list_without_truncation() {
    use steve_store::{NewRun, RunRows, SignalRows, SignalTriage};
    use steve_types::SignalBlocker;

    let (e, _) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let mut ids = Vec::new();
    // Seed 525 events (more than MAX_LIST = 500) with strictly ascending timestamps.
    // The oldest 6 events have failed / blocked / linked outcomes that fall past the 500-item page cap.
    for i in 0..525_i64 {
        e.env.clock.advance(10);
        let id = e
            .flow
            .ingest(
                WS,
                Some(&con),
                FakeEventAdapter::event(
                    "mail.new",
                    &format!("ev_{i}"),
                    "INBOX",
                    &format!("信号 {i}"),
                ),
            )
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string();
        ids.push(id);
    }

    let harness_blocker = SignalBlocker::harness_unavailable(
        "cli_too_old",
        Some("claude-code".into()),
        Some("local".into()),
    );
    let conn_blocker =
        SignalBlocker::connection_unavailable("token_expired", Some("github_app".into()));

    e.env
        .store()
        .write(|w| {
            // 3 older failed events on flw_a
            for id in &ids[0..3] {
                SignalRows(w).settle(
                    WS,
                    id,
                    &SignalTriage {
                        outcome: "failed".into(),
                        label: "模型调用超时".into(),
                        reason: "bot timed out".into(),
                        handled_by: None,
                        flow: Some("flw_a".into()),
                        run: None,
                        item: None,
                        decision: None,
                    },
                )?;
            }
            // 2 older blocked events on flw_b sharing the same harness blocker, plus 1 on flw_a with a connection blocker
            for (idx, (id, flow_id, blocker, label, reason)) in [
                (
                    &ids[3],
                    "flw_b",
                    &harness_blocker,
                    "Claude CLI 版本过旧",
                    "请前往设备页升级 Claude CLI",
                ),
                (
                    &ids[4],
                    "flw_b",
                    &harness_blocker,
                    "Claude CLI 版本过旧",
                    "请前往设备页升级 Claude CLI",
                ),
                (
                    &ids[5],
                    "flw_a",
                    &conn_blocker,
                    "GitHub 连接需要重新授权",
                    "token 已失效",
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let run_id = RunRows(w).insert(&NewRun {
                    ws: WS,
                    flow_id,
                    flow_version: 1,
                    trigger_kind: "event",
                    status: "done",
                    outcome_label: label,
                    error: None,
                    cursor: None,
                    context: &json!({ "blocker": blocker, "reason": reason }),
                    now: 100 + idx as i64,
                })?;
                SignalRows(w).settle(
                    WS,
                    id,
                    &SignalTriage {
                        outcome: "blocked".into(),
                        label: label.into(),
                        reason: reason.into(),
                        handled_by: None,
                        flow: Some(flow_id.into()),
                        run: Some(run_id),
                        item: None,
                        decision: None,
                    },
                )?;
            }
            // 1 older linked event
            SignalRows(w).settle(
                WS,
                &ids[6],
                &SignalTriage {
                    outcome: "linked".into(),
                    label: "关联到已有事项".into(),
                    reason: "已有在途 PR #12".into(),
                    handled_by: None,
                    flow: Some("flw_b".into()),
                    run: None,
                    item: Some("ST-42".into()),
                    decision: None,
                },
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let (st, v) = get(&e, ME, "/signals").await;
    assert_eq!(st, 200, "{v}");
    let items = v["items"].as_array().unwrap();
    assert_eq!(items.len(), signals::MAX_LIST as usize);
    // Confirm the 500 returned rows are all newer `recorded` rows (none of the 7 older ones appear in items).
    assert!(items.iter().all(|row| row["outcome"] == "recorded"));
    // Yet stats, by_flow and blocked_groups reflect the COMPLETE un-truncated window.
    assert_eq!(
        v["stats"],
        json!({
            "total": 525,
            "need": 0,
            "failed": 3,
            "blocked": 3,
            "item": 0,
            "linked": 1,
            "quiet": 518
        })
    );
    assert_eq!(
        v["by_flow"],
        json!([
            {"flow_id": "flw_a", "failed": 3, "blocked": 1},
            {"flow_id": "flw_b", "failed": 0, "blocked": 2}
        ])
    );
    let groups = v["blocked_groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["count"], 2);
    assert_eq!(groups[0]["blocker"]["kind"], "harness_unavailable");
    assert_eq!(groups[0]["blocker"]["code"], "cli_too_old");
    assert_eq!(groups[0]["blocker"]["repair"], "devices");
    assert_eq!(groups[1]["count"], 1);
    assert_eq!(groups[1]["blocker"]["kind"], "connection_unavailable");
    assert_eq!(groups[1]["blocker"]["repair"], "connections");
    assert_eq!(groups[1]["blocker"]["adapter"], "github_app");

    // Outcome filter narrows `items` while keeping full-window `stats` (single and comma-separated).
    let (st, filtered) = get(&e, ME, "/signals?outcome=blocked").await;
    assert_eq!(st, 200, "{filtered}");
    assert_eq!(filtered["items"].as_array().unwrap().len(), 3);
    assert_eq!(filtered["stats"]["blocked"], 3);
    assert_eq!(filtered["stats"]["failed"], 3);

    let (st, item_group) = get(&e, ME, "/signals?outcome=item,linked").await;
    assert_eq!(st, 200, "{item_group}");
    assert_eq!(item_group["items"].as_array().unwrap().len(), 1);
    assert_eq!(item_group["items"][0]["outcome"], "linked");
    assert_eq!(item_group["stats"]["linked"], 1);
}

#[tokio::test]
async fn blocked_and_skip_reason_outcomes_settle_and_project_cleanly() {
    use steve_types::{SignalBlocker, SignalSkipReason};

    let (e, _) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let ingest_one = |ext: &str, summary: &str| {
        let flow = e.flow.clone();
        let con = con.clone();
        let ext = ext.to_string();
        let summary = summary.to_string();
        async move {
            flow.ingest(
                WS,
                Some(&con),
                FakeEventAdapter::event("mail.new", &ext, "INBOX", &summary),
            )
            .await
            .unwrap()
            .id()
            .unwrap()
            .to_string()
        }
    };

    // 1. Blocked beats ignored/digest/recorded, while item/linked/need beat blocked.
    let ev_blocked = ingest_one("b1", "PR #10 评审").await;
    let blocker = SignalBlocker::local_node_updating();
    fixtures::seed_signal_run(
        e.env.store(),
        &fixtures::SignalRunFixture {
            rid: "r_ign",
            id: &ev_blocked,
            status: "done",
            outcome: Some("ignored"),
            label: "已忽略",
            ctx: &json!({"skip_reason": SignalSkipReason::RuleSkipped}),
        },
    )
    .unwrap();
    fixtures::seed_signal_run(
        e.env.store(),
        &fixtures::SignalRunFixture {
            rid: "r_blk",
            id: &ev_blocked,
            status: "done",
            outcome: Some("blocked"),
            label: "本机 Node 正在更新",
            ctx: &json!({"blocker": blocker, "reason": "本机 Node 正在更新，当前回合结束后将自动恢复"}),
        },
    )
    .unwrap();
    e.env
        .store()
        .write(|tx| signals::settle(tx, &ev_blocked))
        .unwrap();

    let (st, detail) = get(&e, ME, &format!("/signals/{ev_blocked}")).await;
    assert_eq!(st, 200, "{detail}");
    assert_eq!(detail["outcome"], "blocked");
    assert_eq!(detail["blocker"]["kind"], "node_unavailable");
    assert_eq!(detail["blocker"]["code"], "local_node_updating");
    assert_eq!(detail["blocker"]["repair"], "devices");
    let blk_run = detail["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "r_blk")
        .unwrap();
    assert_eq!(blk_run["blocker"]["code"], "local_node_updating");

    // 2. Ignored signals project typed `skip_reason` strictly from explicit typed declarations
    // (never guessing from domain-specific string tables).
    let ev_stale = ingest_one("s1", "PR #11 已合并").await;
    fixtures::seed_signal_run(
        e.env.store(),
        &fixtures::SignalRunFixture {
            rid: "r_stale",
            id: &ev_stale,
            status: "done",
            outcome: Some("ignored"),
            label: "PR 已合并",
            ctx: &json!({"skip_reason": SignalSkipReason::TargetStale, "reason": "PR #11 已合并，跳过旧版本评审"}),
        },
    )
    .unwrap();
    e.env
        .store()
        .write(|tx| signals::settle(tx, &ev_stale))
        .unwrap();

    let ev_rule = ingest_one("s2", "Issue #22 已有在途 PR").await;
    fixtures::seed_signal_run(
        e.env.store(),
        &fixtures::SignalRunFixture {
            rid: "r_rule",
            id: &ev_rule,
            status: "done",
            outcome: Some("ignored"),
            label: "已有在途 PR #12 关联，跳过初筛",
            ctx: &json!({"input": {"skip_reason": SignalSkipReason::RuleSkipped}}),
        },
    )
    .unwrap();
    e.env
        .store()
        .write(|tx| signals::settle(tx, &ev_rule))
        .unwrap();

    let ev_untyped = ingest_one("s3", "未分类跳过").await;
    fixtures::seed_signal_run(
        e.env.store(),
        &fixtures::SignalRunFixture {
            rid: "r_untyped",
            id: &ev_untyped,
            status: "done",
            outcome: Some("ignored"),
            label: "已跳过",
            ctx: &json!({"input": {"reason": "pr_merged"}}),
        },
    )
    .unwrap();
    e.env
        .store()
        .write(|tx| signals::settle(tx, &ev_untyped))
        .unwrap();

    let (st, list) = get(&e, ME, "/signals").await;
    assert_eq!(st, 200, "{list}");
    let items = list["items"].as_array().unwrap();
    let stale_row = items.iter().find(|x| x["id"] == ev_stale).unwrap();
    let rule_row = items.iter().find(|x| x["id"] == ev_rule).unwrap();
    let untyped_row = items.iter().find(|x| x["id"] == ev_untyped).unwrap();
    assert_eq!(stale_row["skip_reason"], "target_stale");
    assert_eq!(rule_row["skip_reason"], "rule_skipped");
    assert!(untyped_row.get("skip_reason").is_none());
    assert_eq!(
        list["stats"],
        json!({"total": 4, "need": 0, "failed": 0, "blocked": 1, "item": 0, "linked": 0, "quiet": 3})
    );
}

#[tokio::test]
async fn retention_sweep_preserves_typed_blocker_and_skip_reason_while_purging_raw_payload() {
    use steve_types::{SignalBlocker, SignalSkipReason};

    let (e, _) = polling();
    let con = e.connection(WS, FakeEventAdapter::ID, None, ME);
    let ev_blocked = e
        .flow
        .ingest(
            WS,
            Some(&con),
            FakeEventAdapter::event("mail.new", "ret_blk", "INBOX", "GitHub 授权失效"),
        )
        .await
        .unwrap()
        .id()
        .unwrap()
        .to_string();
    let ev_ignored = e
        .flow
        .ingest(
            WS,
            Some(&con),
            FakeEventAdapter::event("mail.new", "ret_ign", "INBOX", "PR 已关闭"),
        )
        .await
        .unwrap()
        .id()
        .unwrap()
        .to_string();

    let conn_blocker =
        SignalBlocker::connection_unavailable("token_expired", Some("github_app".into()));
    fixtures::seed_signal_run(
        e.env.store(),
        &fixtures::SignalRunFixture {
            rid: "r_ret_blk",
            id: &ev_blocked,
            status: "done",
            outcome: Some("blocked"),
            label: "GitHub 授权失效",
            ctx: &json!({
                "event": {"payload": {"secret": "should-be-purged"}},
                "blocker": conn_blocker,
                "reason": "token expired"
            }),
        },
    )
    .unwrap();
    fixtures::seed_signal_run(
        e.env.store(),
        &fixtures::SignalRunFixture {
            rid: "r_ret_ign",
            id: &ev_ignored,
            status: "done",
            outcome: Some("ignored"),
            label: "PR 已关闭",
            ctx: &json!({
                "event": {"payload": {"secret": "should-be-purged"}},
                "skip_reason": SignalSkipReason::TargetStale
            }),
        },
    )
    .unwrap();
    e.env
        .store()
        .write(|tx| {
            signals::settle(tx, &ev_blocked)?;
            signals::settle(tx, &ev_ignored)
        })
        .unwrap();

    // Advance past keepRaw (7 days) and sweep.
    e.env.clock.advance(8 * DAY);
    let swept = retention::sweep(&e.flow, e.flow.now()).unwrap();
    assert_eq!((swept.payloads, swept.runs), (2, 2));

    // Raw payloads and event context were purged.
    let (st, _) = get(&e, ME, &format!("/signals/{ev_blocked}/raw")).await;
    assert_eq!(st, 410);
    let blk_ctx = e.run_row("r_ret_blk").context;
    assert_eq!(blk_ctx["purged"], json!(true));
    assert!(blk_ctx.get("event").is_none());
    let ign_ctx = e.run_row("r_ret_ign").context;
    assert_eq!(ign_ctx["purged"], json!(true));
    assert!(ign_ctx.get("event").is_none());

    // Yet structured blocker (repair target + adapter) and skip_reason survive intact!
    let (st, detail_blk) = get(&e, ME, &format!("/signals/{ev_blocked}")).await;
    assert_eq!(st, 200, "{detail_blk}");
    assert_eq!(detail_blk["raw_available"], false);
    assert_eq!(detail_blk["blocker"]["repair"], "connections");
    assert_eq!(detail_blk["blocker"]["adapter"], "github_app");
    assert_eq!(detail_blk["runs"][0]["blocker"]["adapter"], "github_app");

    let (st, detail_ign) = get(&e, ME, &format!("/signals/{ev_ignored}")).await;
    assert_eq!(st, 200, "{detail_ign}");
    assert_eq!(detail_ign["raw_available"], false);
    assert_eq!(detail_ign["skip_reason"], "target_stale");
    assert_eq!(detail_ign["runs"][0]["skip_reason"], "target_stale");

    let listed = e
        .env
        .store()
        .read(|r| {
            let viewer = steve_store::base::Viewer::bare(WS, ME);
            signals::list(r, &viewer, &signals::Filter::default())
        })
        .unwrap();
    assert_eq!(
        listed["blocked_groups"][0]["blocker"]["repair"],
        "connections"
    );
    assert_eq!(
        listed["blocked_groups"][0]["blocker"]["adapter"],
        "github_app"
    );
}
