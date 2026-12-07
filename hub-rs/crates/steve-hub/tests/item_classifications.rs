//! Integration parity & live-update checks for canonical Hub item classifications (#1185):
//!
//! 1. `ItemWait::Decision` vs open decisions (+ live SSE dismissal).
//! 2. `ItemView.project_pending_next_session` vs `items.cwd IS NULL` with non-ended sessions.
//! 3. `ItemView.release_status` vs release decisions, `dismissed_alert_ids`, `thread_notices`,
//!    and item closure.
//! 4. `ItemWait::Queued` across ALL non-ended sessions on an item (+ HTTP delete & `clear_queue`
//!    live updates).
//! 5. `ItemSourceKind` strict typing, retired `Workflow` read-only history, `stats` parity, and
//!    strict erroring on unknown source codes (never falling back to `"chat"`).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_store::decision_repo::DecisionChange;
use steve_store::views::Views as _;
use steve_store::{
    DeviceInfo, ItemPatch, LifecycleWrite, NewDecision, NewItem, NewProject, NewSession,
    SessionPatch, Store, StoreError, WS, lifecycle_write_in, now,
};
use steve_types::{
    ItemPhase, ItemReleaseStatus, ItemSourceKind, ItemWait, ReleaseOutcome, ReleaseTargetKind,
};

const SSE_TIMEOUT: Duration = Duration::from_secs(3);

struct Env {
    _home: tempfile::TempDir,
    base: String,
    http: reqwest::Client,
    cookie: String,
    store: Store,
}

impl Env {
    async fn start() -> Self {
        steve_hub::metrics::install();
        steve_modules::net::forbid_in_this_process();
        let home = tempfile::tempdir().expect("tempdir");
        let h = home.path().to_path_buf();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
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
            ("STEVE_ADAPTER_PI", "/usr/bin/false".into()),
            ("STEVE_NODE_LISTEN", "0".into()),
            ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
        ] {
            vars.insert(k.into(), v);
        }
        let vars = Arc::new(vars);
        let get = {
            let vars = vars.clone();
            move |k: &str| vars.get(k).cloned()
        };
        let cfg = Arc::new(Config::from_vars(&get).expect("config"));
        for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).expect("create dirs");
        }
        let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get.clone())).expect("wire");
        let store = w.modules.as_ref().expect("modules").store.clone();
        let st = AppState::new(cfg.clone(), w.backend, w.domain, bus).with_modules(w.modules);
        steve_hub::app::boot(&st).await.expect("boot");
        for job in w.jobs {
            job.start(&st.jobs);
        }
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
        let r = http
            .get(format!("{base}/auth/dev"))
            .send()
            .await
            .expect("dev login");
        let cookie = r
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|c| c.starts_with("steve_session="))
            .map(|c| c.split(';').next().unwrap_or_default().to_string())
            .expect("session cookie");
        Self {
            _home: home,
            base,
            http,
            cookie,
            store,
        }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.base))
            .header("cookie", &self.cookie)
            .header("x-steve-ws", WS);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.expect("http call");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn item_snapshot(&self) -> (String, Vec<Value>) {
        let (status, snap) = self.call("GET", "/api/snapshot?kinds=item", None).await;
        assert_eq!(status, 200, "{snap}");
        let cursor = snap["cursor"]
            .as_str()
            .expect("snapshot cursor")
            .to_string();
        let items = snap["views"]["item"]
            .as_array()
            .expect("snapshot items")
            .clone();
        (cursor, items)
    }

    async fn item_by_id(&self, id: &str) -> Value {
        let (status, res) = self
            .call("GET", &format!("/api/views?kind=item&ids={id}"), None)
            .await;
        assert_eq!(status, 200, "{res}");
        let views = res["views"].as_array().expect("views array");
        assert_eq!(views.len(), 1, "{res}");
        views[0].clone()
    }

    async fn wait_item_patch(
        &self,
        after: &str,
        item_id: &str,
        ready: tokio::sync::oneshot::Sender<()>,
        pred: impl Fn(&Value) -> bool,
    ) -> Value {
        let r = self
            .http
            .get(format!("{}/api/stream?after={after}", self.base))
            .header("cookie", &self.cookie)
            .header("x-steve-ws", WS)
            .send()
            .await
            .expect("open stream");
        assert_eq!(r.status().as_u16(), 200);
        ready.send(()).expect("signal subscribed");
        let mut body = r.bytes_stream();
        let mut buf = String::new();
        let deadline = tokio::time::Instant::now() + SSE_TIMEOUT;
        while let Ok(Some(Ok(chunk))) = tokio::time::timeout_at(deadline, body.next()).await {
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(end) = buf.find("\n\n") {
                let frame: String = buf.drain(..end + 2).collect();
                for line in frame.lines() {
                    let Some(data) = line.strip_prefix("data: ") else {
                        continue;
                    };
                    let Ok(v) = serde_json::from_str::<Value>(data) else {
                        continue;
                    };
                    if v["type"] != "patch" {
                        continue;
                    }
                    for op in v["ops"].as_array().into_iter().flatten() {
                        if op["type"] == "item"
                            && op["op"] == "upsert"
                            && op["id"] == item_id
                            && let Some(raw_view) = op.get("view")
                            && pred(raw_view)
                        {
                            return raw_view.clone();
                        }
                    }
                }
            }
        }
        panic!("timed out waiting for matching live ItemView patch for {item_id}");
    }
}

fn feat_tag(store: &Store) -> String {
    store
        .tags()
        .kinds(WS)
        .expect("kind tags")
        .into_iter()
        .find(|t| t.name == "feat")
        .expect("feat tag")
        .id
}

fn snap_view(items: &[Value], id: &str) -> Value {
    items
        .iter()
        .find(|v| v["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("missing item {id} in snapshot: {items:?}"))
        .clone()
}

fn has_wait(view: &Value, expected: &str) -> bool {
    view["waits"]
        .as_array()
        .is_some_and(|xs| xs.iter().any(|w| w.as_str() == Some(expected)))
}

fn proj_pending(view: &Value) -> bool {
    view["project_pending_next_session"].as_bool() == Some(true)
}

fn rel_status(view: &Value) -> Option<ItemReleaseStatus> {
    let raw = view.get("release_status")?;
    if raw.is_null() {
        return None;
    }
    Some(serde_json::from_value(raw.clone()).expect("decode ItemReleaseStatus"))
}

fn view_source(view: &Value) -> ItemSourceKind {
    view["source"]
        .as_str()
        .expect("ItemView.source string")
        .parse()
        .expect("valid ItemSourceKind")
}

#[tokio::test(flavor = "multi_thread")]
async fn item_wait_decision_matches_open_decisions_and_updates_live() {
    let e = Env::start().await;
    let tag = feat_tag(&e.store);
    let item = e
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "decision wait item".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                tags: vec![tag],
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();

    let (cursor, items) = e.item_snapshot().await;
    assert!(!has_wait(&snap_view(&items, &item.id), "decision"));

    let (tx, rx) = tokio::sync::oneshot::channel();
    let stream = e.wait_item_patch(&cursor, &item.id, tx, |v| has_wait(v, "decision"));
    let dec = async {
        rx.await.unwrap();
        e.store
            .decisions()
            .create(&NewDecision {
                workspace_id: WS.into(),
                kind: "ask".into(),
                subject_type: "item".into(),
                subject_id: item.id.clone(),
                item_id: Some(item.id.clone()),
                question: "Continue?".into(),
                requested_by: "steve".into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap()
    };
    let (live, dec) = tokio::join!(stream, dec);
    assert!(has_wait(&live, "decision"));

    let (open_decisions, store_hot) = e
        .store
        .read(|r| Ok::<_, StoreError>((r.decision_views().open()?, r.item_views().hot()?)))
        .unwrap();
    assert!(open_decisions.iter().any(|d| d.id.as_str() == dec.id));
    let store_item = store_hot
        .into_iter()
        .find(|i| i.id.as_str() == item.id)
        .unwrap();
    assert!(store_item.waits.contains(&ItemWait::Decision));
    assert!(has_wait(&e.item_by_id(&item.id).await, "decision"));

    let (cursor2, items2) = e.item_snapshot().await;
    assert!(has_wait(&snap_view(&items2, &item.id), "decision"));

    // Dismiss via HTTP endpoint and verify live removal without reconcile().
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    let stream2 = e.wait_item_patch(&cursor2, &item.id, tx2, |v| !has_wait(v, "decision"));
    let dismiss = async {
        rx2.await.unwrap();
        let (st, body) = e
            .call("POST", &format!("/api/decisions/{}/dismiss", dec.id), None)
            .await;
        assert_eq!(st, 200, "{body}");
    };
    let (live2, _) = tokio::join!(stream2, dismiss);
    assert!(!has_wait(&live2, "decision"));

    let (open_after, hot_after) = e
        .store
        .read(|r| Ok::<_, StoreError>((r.decision_views().open()?, r.item_views().hot()?)))
        .unwrap();
    assert!(
        open_after
            .iter()
            .all(|d| d.item_id.as_ref().map(|id| id.as_str()) != Some(item.id.as_str()))
    );
    assert!(
        !hot_after
            .into_iter()
            .find(|i| i.id.as_str() == item.id)
            .unwrap()
            .waits
            .contains(&ItemWait::Decision)
    );
    assert!(!has_wait(&e.item_by_id(&item.id).await, "decision"));
}

#[tokio::test(flavor = "multi_thread")]
async fn project_pending_next_session_matches_cleared_cwd_with_open_session() {
    let e = Env::start().await;
    let tag = feat_tag(&e.store);
    e.store
        .devices()
        .upsert(&DeviceInfo {
            id: "hub".into(),
            name: "Hub".into(),
            roles: vec!["hub".into()],
            os: "linux".into(),
            version: "0.1.0".into(),
        })
        .unwrap();
    let p1 = e
        .store
        .projects()
        .create(
            WS,
            &NewProject {
                name: "proj-one".into(),
                description: "p1".into(),
                device_id: "hub".into(),
                path: "/workspace/p1".into(),
                kind: "local".into(),
                worktree: false,
                default_bot: Some("steve".into()),
                release: None,
                remote_url: None,
                default_branch: None,
            },
        )
        .unwrap();
    let p2 = e
        .store
        .projects()
        .create(
            WS,
            &NewProject {
                name: "proj-two".into(),
                description: "p2".into(),
                device_id: "hub".into(),
                path: "/workspace/p2".into(),
                kind: "local".into(),
                worktree: false,
                default_bot: Some("steve".into()),
                release: None,
                remote_url: None,
                default_branch: None,
            },
        )
        .unwrap();

    let item = e
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "project switch item".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                project_id: Some(p1.id.clone()),
                tags: vec![tag.clone()],
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    e.store
        .items()
        .patch(
            &item.id,
            &ItemPatch {
                cwd: Some(Some("/workspace/p1".into())),
                ..Default::default()
            },
        )
        .unwrap();
    let ses = e
        .store
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(item.id.clone()),
            bot_id: Some("steve".into()),
            harness: "test".into(),
            model: Some("test-model".into()),
            reasoning_effort: Default::default(),
            cwd: "/workspace/p1".into(),
            title: "s1".into(),
            token: "tok".into(),
        })
        .unwrap();

    let (cursor, items) = e.item_snapshot().await;
    assert!(!proj_pending(&snap_view(&items, &item.id)));

    // Switching projects over HTTP clears `cwd` on the item while `ses` remains non-ended.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let stream = e.wait_item_patch(&cursor, &item.id, tx, proj_pending);
    let switch = async {
        rx.await.unwrap();
        let (st, body) = e
            .call(
                "PATCH",
                &format!("/api/items/{}", item.id),
                Some(json!({ "project_id": p2.id })),
            )
            .await;
        assert_eq!(st, 200, "{body}");
    };
    let (live, _) = tokio::join!(stream, switch);
    assert!(proj_pending(&live));

    // Store parity: `items.cwd IS NULL` and a non-ended SessionView for this item exists.
    let raw_cwd_is_null = e
        .store
        .items()
        .get(&item.id)
        .unwrap()
        .expect("stored item")
        .cwd
        .is_none();
    let (open_sessions, hot_views) = e
        .store
        .read(|r| Ok::<_, StoreError>((r.session_views().hot()?, r.item_views().hot()?)))
        .unwrap();
    assert!(raw_cwd_is_null);
    assert!(open_sessions.iter().any(|s| {
        s.item_id.as_ref().map(|id| id.as_str()) == Some(item.id.as_str()) && s.status != "ended"
    }));
    assert!(
        hot_views
            .into_iter()
            .find(|i| i.id.as_str() == item.id)
            .unwrap()
            .project_pending_next_session
    );
    assert!(proj_pending(&e.item_by_id(&item.id).await));

    // Ending the session clears `project_pending_next_session` live.
    let (cursor2, _) = e.item_snapshot().await;
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    let stream2 = e.wait_item_patch(&cursor2, &item.id, tx2, |v| !proj_pending(v));
    let end_sess = async {
        rx2.await.unwrap();
        e.store
            .sessions()
            .patch(
                &ses.id,
                &SessionPatch {
                    status: Some("ended".into()),
                    ..Default::default()
                },
            )
            .unwrap();
    };
    let (live2, _) = tokio::join!(stream2, end_sess);
    assert!(!proj_pending(&live2));

    // Closed & archived item with cwd=None and an open session must still report false.
    let closed_item = e
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "closed cwd-null item".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                tags: vec![tag],
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    e.store
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(closed_item.id.clone()),
            bot_id: Some("steve".into()),
            harness: "test".into(),
            model: None,
            reasoning_effort: Default::default(),
            cwd: "/workspace/p2".into(),
            title: "s2".into(),
            token: "tok2".into(),
        })
        .unwrap();
    e.store
        .write(|w| {
            lifecycle_write_in(
                w,
                &closed_item.id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: closed_item.cycle,
                    delivery_revision: closed_item.delivery_revision,
                    outcome: Some("completed".into()),
                    closed_at: Some(now()),
                    closed_reason: Some("completed".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    e.store
        .items()
        .patch(
            &closed_item.id,
            &ItemPatch {
                archived: Some(true),
                ..Default::default()
            },
        )
        .unwrap();

    assert!(!proj_pending(&e.item_by_id(&closed_item.id).await));
    let (st, arch_page) = e
        .call("GET", "/api/views/page?kind=item&status=archived", None)
        .await;
    assert_eq!(st, 200, "{arch_page}");
    let arch_raw = arch_page["views"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == closed_item.id)
        .expect("archived closed_item");
    assert!(!proj_pending(arch_raw));
}

#[tokio::test(flavor = "multi_thread")]
async fn item_release_status_matches_marks_and_notice_dismissal() {
    let e = Env::start().await;
    let tag = feat_tag(&e.store);
    let item = e
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "release item".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                tags: vec![tag.clone()],
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();

    // Settled approved release transitioning through Releasing -> Released -> NotReleased -> Failed.
    let dec1 = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: item.id.clone(),
            item_id: Some(item.id.clone()),
            question: "Release?".into(),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    e.store
        .decisions()
        .resolve(
            &dec1.id,
            &json!({ "approved": true, "outcome": "releasing", "kind": "hub+web", "version": "0.2.0" }),
            DecisionChange::Resolve,
            None,
        )
        .unwrap();

    let (cursor, items) = e.item_snapshot().await;
    let rel = rel_status(&snap_view(&items, &item.id)).expect("releasing status");
    assert_eq!(rel.decision_id.as_str(), dec1.id);
    assert_eq!(rel.outcome, ReleaseOutcome::Releasing);
    assert_eq!(rel.target_kind, Some(ReleaseTargetKind::HubAndWeb));
    assert_eq!(rel.version.as_deref(), Some("0.2.0"));
    assert_eq!(
        rel_status(&e.item_by_id(&item.id).await).as_ref(),
        Some(&rel)
    );

    // Transition to `released` (`hub`) and check live SSE update.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let stream = e.wait_item_patch(&cursor, &item.id, tx, |v| {
        rel_status(v).is_some_and(|r| r.outcome == ReleaseOutcome::Released)
    });
    let to_released = async {
        rx.await.unwrap();
        e.store
            .decisions()
            .set_result(
                &dec1.id,
                &json!({ "approved": true, "outcome": "released", "kind": "hub", "version": "0.2.1" }),
            )
            .unwrap();
    };
    let (live, _) = tokio::join!(stream, to_released);
    let r_rel = rel_status(&live).unwrap();
    assert_eq!(r_rel.target_kind, Some(ReleaseTargetKind::Hub));
    assert_eq!(r_rel.version.as_deref(), Some("0.2.1"));

    // Transition to `not_released` (`web`).
    e.store
        .decisions()
        .set_result(
            &dec1.id,
            &json!({ "approved": true, "outcome": "not_released", "kind": "web", "reason": "no_changes" }),
        )
        .unwrap();
    let nr = rel_status(&e.item_by_id(&item.id).await).unwrap();
    assert_eq!(nr.outcome, ReleaseOutcome::NotReleased);
    assert_eq!(nr.target_kind, Some(ReleaseTargetKind::Web));
    assert_eq!(nr.reason.as_deref(), Some("no_changes"));

    // Transition to `failed` (`hub_only`).
    e.store
        .decisions()
        .set_result(
            &dec1.id,
            &json!({
                "approved": true,
                "outcome": "failed",
                "kind": "hub+web",
                "hub_ok": true,
                "web_ok": false,
                "reason": "web_failed",
                "note": "check logs"
            }),
        )
        .unwrap();
    let (cursor2, items2) = e.item_snapshot().await;
    let fl = rel_status(&snap_view(&items2, &item.id)).unwrap();
    assert_eq!(fl.outcome, ReleaseOutcome::Failed);
    assert!(fl.hub_only);
    assert_eq!(fl.reason.as_deref(), Some("web_failed"));

    // Dismiss external decision alert id via `close_notice` -> live SSE patch hides failure.
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    let stream2 = e.wait_item_patch(&cursor2, &item.id, tx2, |v| rel_status(v).is_none());
    let close_alert = async {
        rx2.await.unwrap();
        e.store
            .write(|w| steve_store::thread::close_notice(w, WS, &dec1.id, Some("owner"), now()))
            .unwrap();
    };
    let (live2, _) = tokio::join!(stream2, close_alert);
    assert!(rel_status(&live2).is_none());
    let alerts = e
        .store
        .read(|r| steve_store::thread::dismissed_alert_ids(r, WS))
        .unwrap();
    assert!(alerts.contains(&dec1.id), "{alerts:?}");

    // New failed release + `kind="release", level="fail"` notice closed later -> live SSE clears.
    let t_base = now() + 100;
    let dec2 = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: item.id.clone(),
            item_id: Some(item.id.clone()),
            question: "Release 2?".into(),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    e.store
        .decisions()
        .resolve(
            &dec2.id,
            &json!({ "approved": true, "outcome": "failed", "kind": "hub", "reason": "oom" }),
            DecisionChange::Resolve,
            None,
        )
        .unwrap();
    let notice = e
        .store
        .write(|w| {
            steve_store::thread::post_notice_with_causal_key(
                w,
                WS,
                "release",
                "fail",
                "Release failed",
                None,
                None,
                Some(&item.id),
                Some(&dec2.id),
                false,
                t_base,
            )
        })
        .unwrap();
    let (cursor3, items3) = e.item_snapshot().await;
    assert_eq!(
        rel_status(&snap_view(&items3, &item.id))
            .expect("dec2 failed before close")
            .decision_id
            .as_str(),
        dec2.id
    );

    let (tx3, rx3) = tokio::sync::oneshot::channel();
    let stream3 = e.wait_item_patch(&cursor3, &item.id, tx3, |v| rel_status(v).is_none());
    let close_n = async {
        rx3.await.unwrap();
        e.store
            .write(|w| {
                steve_store::thread::close_notice(w, WS, &notice.id, Some("owner"), t_base + 1)
            })
            .unwrap();
    };
    let (live3, _) = tokio::join!(stream3, close_n);
    assert!(rel_status(&live3).is_none());
    let notices = e
        .store
        .read(|r| steve_store::thread::list_notices(r, WS, 20))
        .unwrap();
    assert!(
        notices
            .iter()
            .any(|n| n.id == notice.id && n.closed_at.is_some())
    );

    // Open release decision hides older settled released card; dismissing it still does NOT
    // fall back to older released cards.
    let dec3 = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: item.id.clone(),
            item_id: Some(item.id.clone()),
            question: "Release 3?".into(),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    e.store
        .decisions()
        .resolve(
            &dec3.id,
            &json!({ "approved": true, "outcome": "released", "kind": "hub", "version": "0.3.0" }),
            DecisionChange::Resolve,
            None,
        )
        .unwrap();
    assert_eq!(
        rel_status(&e.item_by_id(&item.id).await)
            .unwrap()
            .decision_id
            .as_str(),
        dec3.id
    );

    let dec4 = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: item.id.clone(),
            item_id: Some(item.id.clone()),
            question: "Release 4?".into(),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    assert!(rel_status(&e.item_by_id(&item.id).await).is_none());

    e.store
        .decisions()
        .resolve(
            &dec4.id,
            &json!({ "approved": false }),
            DecisionChange::Dismiss,
            None,
        )
        .unwrap();
    assert!(
        rel_status(&e.item_by_id(&item.id).await).is_none(),
        "dismissed newer release decision must not fall back to older dec3"
    );

    // Closed item suppresses Failed/NotReleased while preserving Released.
    let closed_released = e
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "closed released".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                tags: vec![tag.clone()],
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    let d_rel = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: closed_released.id.clone(),
            item_id: Some(closed_released.id.clone()),
            question: "Release?".into(),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    e.store
        .decisions()
        .resolve(
            &d_rel.id,
            &json!({ "approved": true, "outcome": "released", "kind": "hub+web", "version": "1.0.0" }),
            DecisionChange::Resolve,
            None,
        )
        .unwrap();

    let closed_failed = e
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "closed failed".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                tags: vec![tag],
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    let d_fail = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: closed_failed.id.clone(),
            item_id: Some(closed_failed.id.clone()),
            question: "Release?".into(),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    e.store
        .decisions()
        .resolve(
            &d_fail.id,
            &json!({ "approved": true, "outcome": "failed", "kind": "web", "reason": "err" }),
            DecisionChange::Resolve,
            None,
        )
        .unwrap();

    e.store
        .write(|w| {
            for it in [&closed_released, &closed_failed] {
                lifecycle_write_in(
                    w,
                    &it.id,
                    &LifecycleWrite {
                        phase: ItemPhase::Closed,
                        cycle: it.cycle,
                        delivery_revision: it.delivery_revision,
                        outcome: Some("completed".into()),
                        closed_at: Some(now()),
                        closed_reason: Some("completed".into()),
                        ..Default::default()
                    },
                )?;
            }
            Ok::<_, StoreError>(())
        })
        .unwrap();

    assert_eq!(
        rel_status(&e.item_by_id(&closed_released.id).await).map(|r| r.outcome),
        Some(ReleaseOutcome::Released)
    );
    assert!(rel_status(&e.item_by_id(&closed_failed.id).await).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn item_wait_queued_matches_all_non_ended_sessions_and_updates_live() {
    let e = Env::start().await;
    let tag = feat_tag(&e.store);
    let item = e
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "queued wait item".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                tags: vec![tag],
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();

    // Two non-ended sessions: s1 (older) will hold the queued message, s2 (newer) has 0 queued rows.
    let s1 = e
        .store
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(item.id.clone()),
            bot_id: Some("steve".into()),
            harness: "test".into(),
            model: None,
            reasoning_effort: Default::default(),
            cwd: "/workspace/q".into(),
            title: "s1".into(),
            token: "t1".into(),
        })
        .unwrap();
    let _s2 = e
        .store
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(item.id.clone()),
            bot_id: Some("steve".into()),
            harness: "test".into(),
            model: None,
            reasoning_effort: Default::default(),
            cwd: "/workspace/q".into(),
            title: "s2".into(),
            token: "t2".into(),
        })
        .unwrap();

    let (cursor, items) = e.item_snapshot().await;
    assert!(!has_wait(&snap_view(&items, &item.id), "queued"));

    let (tx, rx) = tokio::sync::oneshot::channel();
    let stream = e.wait_item_patch(&cursor, &item.id, tx, |v| has_wait(v, "queued"));
    let add_q = async {
        rx.await.unwrap();
        e.store
            .queued()
            .add(&s1.id, "queued follow-up", "web", &[])
            .unwrap();
    };
    let (live, _) = tokio::join!(stream, add_q);
    assert!(has_wait(&live, "queued"));

    // Parity with SessionView.queued sum across all non-ended sessions for this item.
    let (sess_views, hot_items) = e
        .store
        .read(|r| Ok::<_, StoreError>((r.session_views().hot()?, r.item_views().hot()?)))
        .unwrap();
    let q_rows = e.store.queued().list(&s1.id).unwrap();
    let total_q: u32 = sess_views
        .iter()
        .filter(|s| {
            s.item_id.as_ref().map(|id| id.as_str()) == Some(item.id.as_str())
                && s.status != "ended"
        })
        .map(|s| s.queued)
        .sum();
    assert_eq!(total_q, 1);
    assert_eq!(q_rows.len(), 1);
    assert!(
        hot_items
            .into_iter()
            .find(|i| i.id.as_str() == item.id)
            .unwrap()
            .waits
            .contains(&ItemWait::Queued)
    );
    assert!(has_wait(&e.item_by_id(&item.id).await, "queued"));

    // Delete via HTTP and verify live removal.
    let (cursor2, _) = e.item_snapshot().await;
    let qid = q_rows[0].id.clone();
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    let stream2 = e.wait_item_patch(&cursor2, &item.id, tx2, |v| !has_wait(v, "queued"));
    let del_q = async {
        rx2.await.unwrap();
        let (st, body) = e
            .call(
                "DELETE",
                &format!("/api/sessions/{}/queued/{qid}", s1.id),
                None,
            )
            .await;
        assert_eq!(st, 200, "{body}");
    };
    let (live2, _) = tokio::join!(stream2, del_q);
    assert!(!has_wait(&live2, "queued"));

    // Re-add and verify `node_sessions::clear_queue` emits the live removal too.
    let (cursor3, _) = e.item_snapshot().await;
    let (tx3, rx3) = tokio::sync::oneshot::channel();
    let stream3 = e.wait_item_patch(&cursor3, &item.id, tx3, |v| has_wait(v, "queued"));
    let readd = async {
        rx3.await.unwrap();
        e.store
            .queued()
            .add(&s1.id, "queued again", "web", &[])
            .unwrap();
    };
    let _ = tokio::join!(stream3, readd);

    let (cursor4, _) = e.item_snapshot().await;
    let (tx4, rx4) = tokio::sync::oneshot::channel();
    let stream4 = e.wait_item_patch(&cursor4, &item.id, tx4, |v| !has_wait(v, "queued"));
    let clear_q = async {
        rx4.await.unwrap();
        e.store
            .write(|w| steve_store::node_sessions::clear_queue(w, &s1.id))
            .unwrap();
    };
    let (live4, _) = tokio::join!(stream4, clear_q);
    assert!(!has_wait(&live4, "queued"));
    assert!(e.store.queued().list(&s1.id).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn item_source_kind_parity_and_strict_rejection() {
    let e = Env::start().await;
    let tag = feat_tag(&e.store);

    // 1. Strict write validation rejects retired `workflow`, and unknown codes fail to parse.
    let retired = e.store.items().create(
        WS,
        &NewItem {
            title: "retired workflow".into(),
            goal: "g".into(),
            bot_id: "steve".into(),
            source: Some(("Workflow".into(), ItemSourceKind::Workflow)),
            tags: vec![tag.clone()],
            ..Default::default()
        },
    );
    assert!(
        matches!(
            retired,
            Err(StoreError::InvalidItemSource(
                steve_store::ItemSourceError::RetiredKind { ref code }
            )) if code == "workflow"
        ),
        "{retired:?}"
    );

    assert!("mystery".parse::<ItemSourceKind>().is_err());

    // 2. Seed one item per creatable `ItemSourceKind`, plus one archived historical `Workflow` item.
    let mut id_by_kind: HashMap<ItemSourceKind, String> = HashMap::new();
    for &kind in &ItemSourceKind::ALL {
        if !kind.is_creatable() {
            continue;
        }
        let item = e
            .store
            .items()
            .create(
                WS,
                &NewItem {
                    title: format!("src-{}", kind.as_str()),
                    goal: "g".into(),
                    bot_id: "steve".into(),
                    source: Some((format!("label-{}", kind.as_str()), kind)),
                    tags: vec![tag.clone()],
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        id_by_kind.insert(kind, item.id);
    }

    let wf_item = e
        .store
        .items()
        .create(
            WS,
            &NewItem {
                title: "historical workflow".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                tags: vec![tag],
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    e.store
        .write(|w| {
            lifecycle_write_in(
                w,
                &wf_item.id,
                &LifecycleWrite {
                    phase: ItemPhase::Closed,
                    cycle: wf_item.cycle,
                    delivery_revision: wf_item.delivery_revision,
                    outcome: Some("cancelled".into()),
                    closed_at: Some(now()),
                    closed_reason: Some("retired".into()),
                    ..Default::default()
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    steve_store::testkit::hub::views::set_item_source_json(
        &e.store,
        &wf_item.id,
        r#"["Workflow","workflow"]"#,
    )
    .unwrap();
    e.store
        .items()
        .patch(
            &wf_item.id,
            &ItemPatch {
                archived: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    id_by_kind.insert(ItemSourceKind::Workflow, wf_item.id.clone());

    // 3. Parity across Store `ItemViews::{hot, archived}`, `/api/snapshot`, `/api/views/page`, and stats.
    let (hot, (arch, _)) = e
        .store
        .read(|r| {
            Ok::<_, StoreError>((
                r.item_views().hot()?,
                r.item_views().archived(
                    WS,
                    &steve_store::views::Page {
                        before: None,
                        limit: 50,
                    },
                )?,
            ))
        })
        .unwrap();
    let (_, snap_items) = e.item_snapshot().await;
    let snap_views: HashMap<String, Value> = snap_items
        .into_iter()
        .map(|v| {
            let id = v["id"].as_str().expect("id").to_string();
            (id, v)
        })
        .collect();

    let (st, arch_res) = e
        .call("GET", "/api/views/page?kind=item&status=archived", None)
        .await;
    assert_eq!(st, 200, "{arch_res}");
    let arch_api = arch_res["views"].as_array().unwrap();

    let mut expected_stats_counts: HashMap<String, i64> = HashMap::new();
    for (&kind, item_id) in &id_by_kind {
        let store_view = hot
            .iter()
            .chain(arch.iter())
            .find(|v| v.id.as_str() == item_id)
            .expect("item view in store");
        assert_eq!(store_view.source, kind);
        if kind == ItemSourceKind::Workflow {
            let api_v = arch_api
                .iter()
                .find(|v| v["id"].as_str() == Some(item_id.as_str()))
                .unwrap();
            assert_eq!(view_source(api_v), ItemSourceKind::Workflow);
        } else {
            assert_eq!(view_source(&snap_views[item_id]), kind);
        }
        assert_eq!(
            kind.supports_inline_untrusted_fences(),
            matches!(kind, ItemSourceKind::Chan | ItemSourceKind::Sig)
        );
        *expected_stats_counts
            .entry(kind.as_str().to_string())
            .or_default() += 1;
    }

    steve_stats::refresh::rebuild(&e.store, WS).unwrap();
    let (st, sm) = e.call("GET", "/api/stats/summary?range=today", None).await;
    assert_eq!(st, 200, "{sm}");
    let stats_sources = sm["throughput"]["created_by_source"]
        .as_object()
        .expect("created_by_source map");
    let expected_keys: HashSet<&str> = expected_stats_counts.keys().map(String::as_str).collect();
    let got_keys: HashSet<&str> = stats_sources.keys().map(String::as_str).collect();
    assert_eq!(got_keys, expected_keys);
    for (k, expected_n) in &expected_stats_counts {
        assert_eq!(
            stats_sources[k].as_i64(),
            Some(*expected_n),
            "source {k}: {sm}"
        );
    }

    // 4. Corrupt `items.source` in SQL must fail loudly on Store & Hub read (no fallback to `"chat"`).
    let target_id = id_by_kind[&ItemSourceKind::Chat].clone();
    steve_store::testkit::hub::views::set_item_source_json(
        &e.store,
        &target_id,
        r#"["Unknown","mystery"]"#,
    )
    .unwrap();

    let store_err = e
        .store
        .read(|r| r.item_views().of(WS, std::slice::from_ref(&target_id)));
    assert!(
        matches!(
            store_err,
            Err(StoreError::InvalidItemSource(
                steve_store::ItemSourceError::UnknownKind { ref code }
            )) if code == "mystery"
        ),
        "expected UnknownKind on corrupt source: {store_err:?}"
    );
    let item_err = e.store.items().get(&target_id);
    assert!(
        item_err.is_err(),
        "expected Item::from_row to reject corrupt source: {item_err:?}"
    );
    let (status, err_body) = e
        .call(
            "GET",
            &format!("/api/views?kind=item&ids={target_id}"),
            None,
        )
        .await;
    assert!(
        status >= 400,
        "expected HTTP error on corrupt source, got {status}: {err_body}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn decision_release_status_parity_across_views_and_settle() {
    let e = Env::start().await;
    let tag = feat_tag(&e.store);

    let cases: [(&str, Value, Option<ReleaseOutcome>, bool); 7] = [
        (
            "releasing",
            json!({ "approved": true, "outcome": "releasing", "kind": "hub+web", "version": "0.2.0" }),
            Some(ReleaseOutcome::Releasing),
            false,
        ),
        (
            "released",
            json!({ "approved": true, "outcome": "released", "kind": "hub", "version": "0.2.1" }),
            Some(ReleaseOutcome::Released),
            false,
        ),
        (
            "failed_hub_only",
            json!({ "approved": true, "outcome": "failed", "kind": "hub+web", "hub_ok": true, "web_ok": false, "reason": "web_failed", "note": "check logs" }),
            Some(ReleaseOutcome::Failed),
            true,
        ),
        (
            "failed_both",
            json!({ "approved": true, "outcome": "failed", "kind": "hub+web", "hub_ok": false, "web_ok": false, "reason": "hub_failed" }),
            Some(ReleaseOutcome::Failed),
            false,
        ),
        (
            "not_released",
            json!({ "approved": true, "outcome": "not_released", "kind": "web", "reason": "no_changes" }),
            Some(ReleaseOutcome::NotReleased),
            false,
        ),
        (
            "unapproved",
            json!({ "approved": false, "outcome": "released" }),
            None,
            false,
        ),
        (
            "unknown_outcome",
            json!({ "approved": true, "outcome": "unknown" }),
            None,
            false,
        ),
    ];

    let mut pairs = Vec::new();
    for (name, result, expected_outcome, expected_hub_only) in &cases {
        let item = e
            .store
            .items()
            .create(
                WS,
                &NewItem {
                    title: format!("rel-{name}"),
                    goal: "g".into(),
                    bot_id: "steve".into(),
                    tags: vec![tag.clone()],
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        let dec = e
            .store
            .decisions()
            .create(&NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: "release".into(),
                subject_id: item.id.clone(),
                item_id: Some(item.id.clone()),
                question: format!("Release {name}?"),
                requested_by: "steve".into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
        e.store
            .decisions()
            .resolve(&dec.id, result, DecisionChange::Resolve, None)
            .unwrap();
        pairs.push((item.id, dec.id, *expected_outcome, *expected_hub_only));
    }

    let d_dismissed = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: "rel-dismissed".into(),
            item_id: None,
            question: "Dismissed release?".into(),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    e.store
        .decisions()
        .resolve(
            &d_dismissed.id,
            &json!({ "approved": true, "outcome": "released" }),
            DecisionChange::Dismiss,
            None,
        )
        .unwrap();

    // Settled DecisionView list via HTTP must agree with ItemView.release_status and store views.
    let (st, page) = e
        .call(
            "GET",
            "/api/views/page?kind=decision&status=settled&since=0",
            None,
        )
        .await;
    assert_eq!(st, 200, "{page}");
    let settled_api = page["views"].as_array().expect("settled decision views");

    let dec_ids: Vec<String> = pairs.iter().map(|(_, did, _, _)| did.clone()).collect();
    let store_decs = e
        .store
        .read(|r| r.decision_views().of(WS, &dec_ids))
        .unwrap();

    for (item_id, dec_id, expected_outcome, expected_hub_only) in &pairs {
        let item_rel = rel_status(&e.item_by_id(item_id).await);
        let api_dec = settled_api
            .iter()
            .find(|v| v["id"].as_str() == Some(dec_id.as_str()))
            .expect("settled decision view in API");
        let api_dec_rel = rel_status(api_dec);
        let store_dec_rel = store_decs
            .iter()
            .find(|v| v.id.as_str() == dec_id.as_str())
            .and_then(|v| v.release_status.clone());

        assert_eq!(
            api_dec_rel, item_rel,
            "API DecisionView vs ItemView for {dec_id}"
        );
        assert_eq!(
            store_dec_rel, item_rel,
            "Store DecisionView vs ItemView for {dec_id}"
        );
        match expected_outcome {
            Some(outcome) => {
                let rel = api_dec_rel.expect("release_status");
                assert_eq!(rel.decision_id.as_str(), dec_id);
                assert_eq!(rel.outcome, *outcome);
                assert_eq!(rel.hub_only, *expected_hub_only);
            }
            None => assert!(api_dec_rel.is_none(), "expected None for {dec_id}"),
        }
    }

    let api_dismissed = settled_api
        .iter()
        .find(|v| v["id"].as_str() == Some(d_dismissed.id.as_str()))
        .expect("dismissed release decision");
    assert!(rel_status(api_dismissed).is_none());

    // POST /api/decisions/:id must also emit the canonical `release_status` (or omit when rejected).
    let d_post_yes = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: "rel-post-yes".into(),
            item_id: None,
            question: "Release yes?".into(),
            options: Some(vec!["yes".into(), "no".into()]),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    let (st_yes, body_yes) = e
        .call(
            "POST",
            &format!("/api/decisions/{}", d_post_yes.id),
            Some(json!({ "choice": "yes", "revision": d_post_yes.revision })),
        )
        .await;
    assert_eq!(st_yes, 200, "{body_yes}");
    let post_yes_rel = rel_status(&body_yes).expect("POST /api/decisions/:id release_status");
    assert_eq!(post_yes_rel.decision_id.as_str(), d_post_yes.id);
    assert_eq!(post_yes_rel.outcome, ReleaseOutcome::NotReleased);
    assert!(!post_yes_rel.hub_only);
    let view_yes = e
        .store
        .read(|r| {
            r.decision_views()
                .of(WS, std::slice::from_ref(&d_post_yes.id))
        })
        .unwrap();
    assert_eq!(view_yes[0].release_status.as_ref(), Some(&post_yes_rel));

    let d_post_no = e
        .store
        .decisions()
        .create(&NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "release".into(),
            subject_id: "rel-post-no".into(),
            item_id: None,
            question: "Release no?".into(),
            options: Some(vec!["yes".into(), "no".into()]),
            requested_by: "steve".into(),
            ..Default::default()
        })
        .unwrap()
        .unwrap();
    let (st_no, body_no) = e
        .call(
            "POST",
            &format!("/api/decisions/{}", d_post_no.id),
            Some(json!({ "choice": "no", "revision": d_post_no.revision })),
        )
        .await;
    assert_eq!(st_no, 200, "{body_no}");
    assert!(rel_status(&body_no).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn projection_isolates_corrupt_item_source_rows_without_stalling() {
    let e = Env::start().await;
    let tag = feat_tag(&e.store);
    let make_item = |title: &str| {
        e.store
            .items()
            .create(
                WS,
                &NewItem {
                    title: title.into(),
                    goal: title.into(),
                    bot_id: "steve".into(),
                    tags: vec![tag.clone()],
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap()
    };

    let good = make_item("good item");
    let bad_unknown = make_item("bad unknown");
    let bad_json = make_item("bad json");
    let (_, initial) = e.item_snapshot().await;
    assert!(initial.iter().any(|v| v["id"] == good.id));
    assert!(initial.iter().any(|v| v["id"] == bad_unknown.id));
    assert!(initial.iter().any(|v| v["id"] == bad_json.id));

    steve_store::testkit::hub::views::set_item_source_json(
        &e.store,
        &bad_unknown.id,
        r#"["Unknown","mystery"]"#,
    )
    .unwrap();
    steve_store::testkit::hub::views::set_item_source_json(&e.store, &bad_json.id, "not-json")
        .unwrap();

    // Trigger Flush reads on both corrupt rows (via decision events -> `extra_item_ids`),
    // mutate `good`, and create a fresh valid item.
    for (idx, bad_id) in [&bad_unknown.id, &bad_json.id].into_iter().enumerate() {
        e.store
            .decisions()
            .create(&NewDecision {
                workspace_id: WS.into(),
                kind: "ask".into(),
                subject_type: "question".into(),
                subject_id: format!("isolate-http-{idx}"),
                item_id: Some(bad_id.clone()),
                question: "Ping corrupt item?".into(),
                requested_by: "steve".into(),
                ..Default::default()
            })
            .unwrap()
            .unwrap();
    }
    e.store
        .items()
        .patch(
            &good.id,
            &ItemPatch {
                title: Some("good flushed".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let good_after = make_item("good after corruption");

    let deadline = tokio::time::Instant::now() + SSE_TIMEOUT;
    let items = loop {
        let (_, snap) = e.item_snapshot().await;
        let has_updated_good = snap
            .iter()
            .any(|v| v["id"] == good.id && v["title"] == "good flushed");
        let has_after = snap.iter().any(|v| v["id"] == good_after.id);
        let lacks_bad = !snap
            .iter()
            .any(|v| v["id"] == bad_unknown.id || v["id"] == bad_json.id);
        if has_updated_good && has_after && lacks_bad {
            break snap;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "projection stalled instead of isolating corrupt item rows: {snap:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(items.iter().any(|v| v["id"] == good_after.id));

    // Strict GET /api/views?kind=item&ids=... still errors on a directly requested corrupt item.
    let (status, _) = e
        .call(
            "GET",
            &format!("/api/views?kind=item&ids={}", bad_unknown.id),
            None,
        )
        .await;
    assert!(status >= 400);

    let prom = steve_hub::metrics::render().expect("metrics installed");
    assert!(
        prom.lines().any(|line| {
            line.starts_with("steve_projection_skipped_rows_total{")
                && line.contains("kind=\"item\"")
                && line.contains("reason=\"unknown_source_kind\"")
        }),
        "missing unknown_source_kind counter in metrics:\n{prom}"
    );
    assert!(
        prom.lines().any(|line| {
            line.starts_with("steve_projection_skipped_rows_total{")
                && line.contains("kind=\"item\"")
                && line.contains("reason=\"invalid_source_json\"")
        }),
        "missing invalid_source_json counter in metrics:\n{prom}"
    );
}
