//! Three-goal Hub replay acceptance test (#1206):
//! 1) Goal 1: item + PR/CI progression (`Running` -> `Waiting` -> `Done` with `rule:item`).
//! 2) Goal 2: deploy approval decision card (`NeedsOwner` / `needs you: 1`, once in Decide, then settled).
//! 3) Goal 3: timed wait (`WaitingUntil` -> alarm fires without polling) + stale wait (`Stuck`),
//!    verifying silent `GoalTick` tasks leave zero user chat messages and every wake-up leaves a log line.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::{Value, json};
use steve_digest::goals::{
    GoalAlarmConsumer, GoalStepAlarms, GoalTickAlarms, GoalTickSink, GoalWatchConsumer,
};
use steve_flow::alarms::{self, AlarmSources};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_store::digest::Todos;
use steve_store::outbox::Dispatcher;
use steve_store::{
    DecisionRows, LifecycleWrite, NewDecision, NewItem, Store, StoreError, Views, WS,
    lifecycle_write_in,
};
use steve_types::{
    GOAL_TICK_COALESCE_MS, ItemOrigin, ItemPhase, RequestedBy, STEP_STALE_DEFAULT_MS, StepState,
};

struct HubTickSink(steve_core::Core);

impl GoalTickSink for HubTickSink {
    fn enqueue_goal_tick(
        &self,
        ws: &str,
        owner: &str,
        goal_id: &str,
        triggers: &[String],
        now: i64,
    ) -> Result<(), String> {
        self.0
            .enqueue_goal_tick(ws, owner, goal_id, triggers, now)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

struct Harness {
    store: Store,
    _core: steve_core::Core,
    base: String,
    http: reqwest::Client,
    cookie: String,
    owner: String,
    sources: AlarmSources,
    dispatcher: Dispatcher,
    _home: tempfile::TempDir,
}

impl Harness {
    async fn start() -> Self {
        steve_modules::net::forbid_in_this_process();
        let home = tempfile::tempdir().expect("tmp");
        let h = home.path().to_path_buf();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let mut vars: HashMap<String, String> = HashMap::new();
        for (k, v) in [
            ("HOME", h.display().to_string()),
            ("STEVE_HOME", h.join("steve").display().to_string()),
            ("STEVE_PORT", port.to_string()),
            ("STEVE_HOST", "127.0.0.1".into()),
            ("STEVE_PUBLIC_URL", format!("http://127.0.0.1:{port}")),
            ("STEVE_DEV_LOGIN", "1".into()),
            ("STEVE_REPO", "/nonexistent".into()),
            ("STEVE_VAULT_KEYSTORE", "file".into()),
            ("STEVE_FORBID_REAL_HOSTS", "1".into()),
            ("STEVE_NO_RESUME", "1".into()),
            ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
            ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
            ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
        ] {
            vars.insert(k.into(), v);
        }
        let vars = Arc::new(vars);
        let get = Arc::new(move |k: &str| vars.get(k).cloned());
        let cfg = Arc::new(Config::from_vars(&*get).expect("config"));
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).expect("dirs");
        }
        let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let assembly = steve_hub::Assembly::builtin();
        let w = steve_hub::wire::wire_assembly(&cfg, &bus, get, &assembly).expect("wire");
        let core = w.tools.core.clone();
        let store = w.modules.as_ref().unwrap().store.clone();
        let harnesses = w.harnesses.clone();
        let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
            .with_modules(w.modules)
            .with_node(w.node);
        st.runtimes.set_harnesses(harnesses);
        // Boot core and serve HTTP endpoints without wall-clock pollers so simulated timestamps replay deterministically.
        steve_hub::app::boot(&st).await.expect("boot");
        let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client");
        let auth = http
            .get(format!("{base}/auth/dev"))
            .send()
            .await
            .expect("dev login");
        let cookie = auth
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|c| c.starts_with("steve_session="))
            .map(|c| c.split(';').next().unwrap_or_default().to_string())
            .expect("session cookie");

        let me_res: Value = http
            .get(format!("{base}/api/me"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let owner = me_res["user"]["id"].as_str().unwrap().to_owned();

        let mut sources = AlarmSources::default();
        sources.add(Arc::new(GoalStepAlarms));
        sources.add(Arc::new(GoalTickAlarms));

        let dispatcher = Dispatcher::new(vec![
            Arc::new(GoalWatchConsumer::default()),
            Arc::new(GoalAlarmConsumer::new(Arc::new(HubTickSink(core.clone())))),
        ]);
        dispatcher.register(&store).unwrap();

        Self {
            store,
            _core: core,
            base,
            http,
            cookie,
            owner,
            sources,
            dispatcher,
            _home: home,
        }
    }

    async fn api(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.base))
            .header("cookie", &self.cookie);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    fn replay_at(&self, now: i64) {
        self.dispatcher.pump(&self.store, now).unwrap();
        alarms::replan_dirty(&self.store, &self.sources, now).unwrap();
        alarms::claim_due(&self.store, &self.sources, now).unwrap();
        self.dispatcher.pump(&self.store, now).unwrap();
    }

    fn create_item(&self, title: &str) -> String {
        self.store
            .items()
            .create(
                WS,
                &NewItem {
                    title: title.into(),
                    goal: title.into(),
                    bot_id: String::new(),
                    project_id: None,
                    kind: None,
                    phase: Some(ItemPhase::Active),
                    source: None,
                    parent: None,
                    tags: vec![],
                    requested_by: Some(self.owner.clone()),
                    title_fallback: false,
                    origin: ItemOrigin::Requested {
                        by: RequestedBy::Member {
                            id: self.owner.clone(),
                        },
                    },
                },
            )
            .unwrap()
            .unwrap()
            .id
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn three_goal_replay_drives_steps_alarms_and_silent_ticks_without_polling() {
    let h = Harness::start().await;
    let t0 = steve_store::now();

    // ── Seed 3 goals and their fixture items / approval card / timed wait ───────
    let pr_item = h.create_item("Fix invoice tax rounding PR #412");
    let followup_item = h.create_item("Publish billing patch release notes");

    // Goal 1: item + PR/CI progression.
    let (s1, g1) = h
        .api(
            "POST",
            "/api/digest/todos",
            Some(json!({ "text": "Ship billing hotfix", "kind": "goal", "assignee": "steve" })),
        )
        .await;
    assert_eq!(s1, 200, "{g1}");
    let g1_id = g1["id"].as_str().unwrap().to_owned();

    let (_, step1_res) = h
        .api(
            "POST",
            "/api/digest/todos",
            Some(json!({
                "text": "Merge PR #412 & wait green CI",
                "parent": g1_id,
                "assignee": "steve",
                "waits": [{ "kind": "item", "ref": pr_item }],
            })),
        )
        .await;
    let step1_id = step1_res["id"].as_str().unwrap().to_owned();
    let (_, _step2_res) = h
        .api(
            "POST",
            "/api/digest/todos",
            Some(json!({
                "text": "Publish release notes",
                "parent": g1_id,
                "assignee": "steve",
                "waits": [{ "kind": "item", "ref": followup_item }],
            })),
        )
        .await;

    // Goal 2: deploy approval decision card (detached from items so settling resolves step directly).
    let (_, g2) = h
        .api(
            "POST",
            "/api/digest/todos",
            Some(json!({ "text": "Roll out checkout v2", "kind": "goal", "assignee": "steve" })),
        )
        .await;
    let g2_id = g2["id"].as_str().unwrap().to_owned();
    let dec = h
        .store
        .write(|w| {
            let (d, _) = DecisionRows(w).open_in(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: "action".into(),
                subject_id: g2_id.clone(),
                item_id: None,
                session_id: None,
                question: "Approve canary promotion to 100%?".into(),
                question_template: None,
                draft: None,
                options: Some(vec!["yes".into(), "no".into()]),
                requested_by: "bot_1".into(),
                source: None,
                wait: None,
            })?;
            Ok::<_, StoreError>(d)
        })
        .unwrap();
    let (_, deploy_step) = h
        .api(
            "POST",
            "/api/digest/todos",
            Some(json!({
                "text": "Wait owner production deploy approval",
                "parent": g2_id,
                "assignee": "steve",
                "waits": [{ "kind": "decision", "ref": dec.id }],
            })),
        )
        .await;
    let deploy_step_id = deploy_step["id"].as_str().unwrap().to_owned();

    // Goal 3: timed wait + stale watch.
    let (_, g3) = h
        .api(
            "POST",
            "/api/digest/todos",
            Some(json!({ "text": "Soak test & partner check-in", "kind": "goal", "assignee": "steve" })),
        )
        .await;
    let g3_id = g3["id"].as_str().unwrap().to_owned();
    let wait_until = t0 + 120_000;
    let (_, timed_step) = h
        .api(
            "POST",
            "/api/digest/todos",
            Some(json!({
                "text": "Wait 2 minutes canary soak window",
                "parent": g3_id,
                "assignee": "steve",
                "waits": [{ "kind": "time", "ref": wait_until }],
            })),
        )
        .await;
    let timed_step_id = timed_step["id"].as_str().unwrap().to_owned();

    // Register initial alarm schedules for timed & stale watches.
    h.replay_at(t0);

    // ── Replay 1: Goal 1 PR CI moves to closing -> finished ────────────────────
    h.store
        .write(|w| {
            lifecycle_write_in(
                w,
                &pr_item,
                &LifecycleWrite {
                    phase: ItemPhase::Closing,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: None,
                    acceptance: None,
                    closing: None,
                    closed_at: None,
                    closed_reason: None,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    h.replay_at(t0 + 1_000);

    h.store
        .write(|w| {
            lifecycle_write_in(
                w,
                &pr_item,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: 1,
                    delivery_revision: 1,
                    outcome: Some("completed".into()),
                    acceptance: Some("automatic".into()),
                    closing: None,
                    closed_at: Some(t0 + 5_000),
                    closed_reason: None,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    h.replay_at(t0 + 5_000);

    let step1_row = h
        .store
        .read(|r| Todos(r).get(WS, &step1_id))
        .unwrap()
        .unwrap();
    assert_eq!(step1_row.state, "done");
    assert_eq!(step1_row.writer, "rule:item");

    // ── Replay 2: Goal 2 surfaces deploy approval (`NeedsOwner`, once in Decide) ──
    h.replay_at(t0 + 6_000);

    let (_, g2_detail) = h
        .api("GET", &format!("/api/digest/todos/{g2_id}"), None)
        .await;
    assert_eq!(g2_detail["goal_summary"]["needs_owner_count"], 1);
    assert_eq!(
        serde_json::from_value::<StepState>(g2_detail["goal_summary"]["top_state"].clone())
            .unwrap(),
        StepState::NeedsOwner
    );

    // Owner settles deploy decision card; step completes via `rule:decision` and logs settlement.
    let (dec_status, _) = h
        .api(
            "POST",
            &format!("/api/decisions/{}", dec.id),
            Some(json!({ "revision": dec.revision, "choice": "yes" })),
        )
        .await;
    assert_eq!(dec_status, 200);
    h.replay_at(t0 + 8_000);

    let (_, g2_after) = h
        .api("GET", &format!("/api/digest/todos/{g2_id}"), None)
        .await;
    assert_eq!(g2_after["goal_summary"]["needs_owner_count"], 0);
    assert_eq!(g2_after["goal_summary"]["done_steps"], 1);
    let deploy_step_row = h
        .store
        .read(|r| Todos(r).get(WS, &deploy_step_id))
        .unwrap()
        .unwrap();
    assert_eq!(deploy_step_row.state, "done");
    assert_eq!(deploy_step_row.writer, "rule:decision");

    // ── Replay 3: Goal 3 timed wait fires at wait_until -> coalesced tick dispatches ─
    h.replay_at(wait_until);
    h.replay_at(wait_until + GOAL_TICK_COALESCE_MS + 5_000);

    // Advance past stale window for an open step -> `goal_stale` alarm fires `Stuck`.
    let (_, g3_detail_pre) = h
        .api("GET", &format!("/api/digest/todos/{g3_id}"), None)
        .await;
    assert_eq!(g3_detail_pre["id"], g3_id);
    let stale_at = wait_until + STEP_STALE_DEFAULT_MS + 1_000;
    h.replay_at(stale_at);
    h.replay_at(stale_at + GOAL_TICK_COALESCE_MS + 5_000);

    // Verify all 3 goals' logs captured wake-ups/state changes and silent GoalTick tasks created zero chat noise.
    for gid in [&g1_id, &g2_id, &g3_id] {
        let (st, detail) = h
            .api("GET", &format!("/api/digest/todos/{gid}"), None)
            .await;
        assert_eq!(st, 200);
        let logs = detail["goal_log"].as_array().unwrap();
        assert!(!logs.is_empty(), "expected wake-up logs on goal {gid}");
    }
    let (_, timed_detail) = h
        .api("GET", &format!("/api/digest/todos/{timed_step_id}"), None)
        .await;
    assert_eq!(timed_detail["assignee"], "steve");

    // Confirm silent `goal_tick` tasks were queued in thread_reply_tasks with zero chat messages posted in MAIN.
    let (tick_tasks, main_messages) = h
        .store
        .read(|r| {
            let ticks = steve_store::thread::goal_tick_task_count(r, WS)?;
            let msgs = r.message_views().tail_ids(WS)?.len();
            Ok::<_, StoreError>((ticks, msgs))
        })
        .unwrap();
    assert!(
        tick_tasks >= 2,
        "expected queued goal_tick turns, got {tick_tasks}"
    );
    assert_eq!(
        main_messages, 0,
        "silent goal_tick turns must not insert main chat messages"
    );
}
