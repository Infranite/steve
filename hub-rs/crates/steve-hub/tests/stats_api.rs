//! `/api/stats/*` on the wired Hub: parameter checks, the previous range, the price
//! table (validation, audit, revisions), breakdowns adding up to the summary, and the coalesced
//! `stats` SSE frames, and the Models.dev price sync against a catalog served on loopback. Temp
//! STEVE_HOME, adapters `/usr/bin/false`, no real host.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use steve_store::testkit::hub::node_statistics as fixtures;

use futures::StreamExt;
use serde_json::{Value, json};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;

struct Env {
    _home: tempfile::TempDir,
    base: String,
    http: reqwest::Client,
    cookie: String,
    db: std::path::PathBuf,
    projection: Option<Arc<steve_hub::projection::Projection>>,
}

impl Env {
    async fn reconcile(&self) {
        if let Some(projection) = &self.projection {
            projection.reconcile().await.expect("reconcile projection");
        }
    }
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.call_lang(method, path, body, None).await
    }

    async fn call_lang(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        lang: Option<&str>,
    ) -> (u16, Value) {
        let m = reqwest::Method::from_bytes(method.as_bytes()).expect("method");
        let mut req = self
            .http
            .request(m, format!("{}{path}", self.base))
            .header("cookie", &self.cookie);
        if let Some(lang) = lang {
            req = req.header("accept-language", lang);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let r = req.send().await.expect("request");
        let status = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
}

async fn start() -> Env {
    start_with(&[]).await
}

#[tokio::test]
async fn live_accounting_is_the_same_on_session_item_and_summary_http_apis() {
    use steve_node_api::{Epoch, Measurement, Tokens, UsageReport, UsageScope};
    use steve_store::{NewItem, NewSession, NoPublisher, Store, TurnBegin, TurnFinish, WS};
    let e = start().await;
    let s = Store::open(&e.db, NoPublisher).unwrap();
    let item = s
        .items()
        .create(
            WS,
            &NewItem {
                tags: vec![
                    s.tags()
                        .kinds(WS)
                        .unwrap()
                        .into_iter()
                        .find(|tag| tag.name == "feat")
                        .unwrap()
                        .id,
                ],
                title: "live accounting".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "me".into() },
                },
            },
        )
        .unwrap()
        .unwrap()
        .id;
    let sid = s
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: Some(item.clone()),
            bot_id: Some("steve".into()),
            harness: "test".into(),
            model: Some("test-model".into()),
            reasoning_effort: Default::default(),
            cwd: ".".into(),
            title: "stats".into(),
            token: "test".into(),
        })
        .unwrap()
        .id;
    let at = steve_store::now();
    let day = steve_stats::day(at, None);
    let turn = s
        .stats()
        .turn_begin(&TurnBegin {
            workspace_id: WS.into(),
            session_id: sid.clone(),
            item_id: Some(item.clone()),
            harness: "test".into(),
            started: at,
            ..Default::default()
        })
        .unwrap();
    for (phase, measurement, n) in [
        (0, Measurement::Delta, None),
        (1, Measurement::Delta, Some(10)),
        (2, Measurement::Cumulative, Some(20)),
        (3, Measurement::Final, Some(25)),
    ] {
        if let Some(n) = n {
            let r = UsageReport {
                report_id: format!("report-{phase}"),
                model: Some("test-model".into()),
                meter_epoch: Epoch::new("test-epoch").unwrap(),
                scope: UsageScope::Main,
                measurement,
                tokens: Tokens {
                    input: Some(n),
                    output: Some(0),
                    cache_read: Some(0),
                    cache_write: Some(0),
                    reasoning: None,
                },
                cost: None,
                context_used: None,
                context_limit: None,
            };
            assert!(
                s.stats()
                    .usage_report(&turn, &r, "test-model", &day)
                    .unwrap()
            );
            assert!(
                !s.stats()
                    .usage_report(&turn, &r, "test-model", &day)
                    .unwrap()
            );
        }
        for path in [
            format!("/api/stats/sessions/{sid}"),
            format!("/api/stats/items/{item}"),
            format!("/api/stats/summary?range=custom&from={day}&to={day}&phase={phase}"),
        ] {
            let (status, v) = e.call("GET", &path, None).await;
            assert_eq!(status, 200, "{path}: {v}");
            assert_eq!(v["usage"]["total"], json!(n.unwrap_or(0)), "{path}");
            assert_eq!(
                v["usage"]["coverage"]["total"],
                n.map_or(Value::Null, |n| json!(n)),
                "{path}"
            );
            assert_eq!(
                v["usage"]["coverage"]["state"],
                if n.is_some() {
                    "complete"
                } else {
                    "not_reported"
                },
                "{path}"
            );
        }
    }
    let finish = TurnFinish {
        turn_id: turn,
        ended: at + 10,
        day: day.clone(),
        stop_reason: Some("cancelled".into()),
        ..Default::default()
    };
    assert!(s.stats().turn_finish(&finish).unwrap());
    assert!(!s.stats().turn_finish(&finish).unwrap());
    let (status, v) = e
        .call("GET", &format!("/api/stats/sessions/{sid}"), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(v["usage"]["total"], 25);
}

async fn start_with(extra: &[(&str, String)]) -> Env {
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().expect("tmp");
    let h = home.path().to_path_buf();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    assert_ne!(port, 8440);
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
    for (k, v) in extra {
        vars.insert((*k).into(), v.clone());
    }
    let vars = Arc::new(vars);
    let get = {
        let vars = vars.clone();
        move |k: &str| vars.get(k).cloned()
    };
    let cfg = Arc::new(Config::from_vars(&get).expect("config"));
    for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).expect("dirs");
    }
    let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get.clone())).expect("wire");
    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus).with_modules(w.modules);
    steve_hub::app::boot(&st).await.expect("boot");
    for job in w.jobs {
        job.start(&st.jobs);
    }
    let projection = st.projection.clone();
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
    Env {
        _home: home,
        base,
        http,
        cookie,
        db: cfg.db_path(),
        projection,
    }
}

fn days(from: &str, to: &str) -> usize {
    steve_stats::views::days(from, to).len()
}

fn prices(input: f64) -> Value {
    json!({"prices": [{"match": "claude-opus-5-5", "input": input, "output": 20, "cache_read": 0.2, "cache_write": 5}]})
}

#[tokio::test(flavor = "multi_thread")]
async fn realtime_auth_filters_and_dates_are_independent() {
    let e = start().await;
    let (status, empty) = e.call("GET", "/api/stats/realtime", None).await;
    assert_eq!(status, 200, "{empty}");
    assert_eq!(
        (empty["tps"].clone(), empty["state"].clone()),
        (json!(0.0), json!("idle"))
    );
    let at = steve_store::now().div_euclid(1000) * 1000;
    fixtures::seed_realtime_filters(&e.db, at).unwrap();
    for (query, tps, output) in [
        ("", 6.0, 3),
        ("project=p1", 3.0, 2),
        ("bot=b1", 4.0, 2),
        ("project=p1&bot=b1", 1.0, 1),
        (
            "range=broken&from=invalid&to=invalid&hour=99&model=other&source=other&workspace=private",
            6.0,
            3,
        ),
    ] {
        let (status, v) = e
            .call("GET", &format!("/api/stats/realtime?{query}"), None)
            .await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(
            (v["tps"].clone(), v["output_sessions"].clone()),
            (json!(tps), json!(output)),
            "{query}: {v}"
        );
        assert_eq!(v["window_ms"], 10000);
        assert_eq!(v["step_ms"], 1000);
        assert_eq!(v["coverage"]["estimated"], output);
        assert_eq!(v["series"].as_array().unwrap().len(), 60);
        assert_eq!(v["at"].as_i64().unwrap() % 1000, 0);
    }
    for query in ["project=px", "bot=bx", "project=missing", "bot=missing"] {
        assert_eq!(
            e.call("GET", &format!("/api/stats/realtime?{query}"), None)
                .await
                .0,
            404
        );
    }
    let unauth = e
        .http
        .get(format!("{}/api/stats/realtime", e.base))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);
    let forbidden = e
        .http
        .get(format!("{}/api/stats/realtime", e.base))
        .header("cookie", &e.cookie)
        .header("x-steve-ws", "private")
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status().as_u16(), 409); // existing workspace-gone middleware contract
    let normal = e
        .http
        .get(format!("{}/api/stats/realtime", e.base))
        .header("cookie", &e.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(normal.headers()["cache-control"], "no-store");
}

#[tokio::test(flavor = "multi_thread")]
async fn stats_routes() {
    let e = start().await;
    let today = steve_stats::day(steve_store::now(), None);
    // two cube rows today, before anything is cached: 1M opus input = $4, and an unpriced model
    fixtures::seed_usage_summary(&e.db, &today, steve_store::now()).unwrap();

    /* the summary and its previous range */
    let (s, v) = e.call("GET", "/api/stats/summary", None).await;
    assert_eq!(s, 200, "{v}");
    let (from, to) = (
        v["range"]["from"].as_str().unwrap_or_default(),
        v["range"]["to"].as_str().unwrap_or_default(),
    );
    assert_eq!((days(from, to), to), (7, today.as_str()));
    let (pf, pt) = (
        v["prev"]["range"]["from"].as_str().unwrap_or_default(),
        v["prev"]["range"]["to"].as_str().unwrap_or_default(),
    );
    assert_eq!(days(pf, pt), 7);
    assert_eq!(days(pt, from), 2, "prev ends the day before");
    assert!(
        (v["usage"]["est"].as_f64().unwrap_or_default() - 4.6).abs() < 1e-9,
        "{}",
        v["usage"]
    );
    assert_eq!(v["usage"]["hit_rate"], json!(0.75));
    assert_eq!(v["spend"]["unpriced_tokens"], json!(110));
    assert_eq!(v["agents"]["tools"], json!(3));
    for r in ["today", "30d"] {
        let (s, v) = e
            .call("GET", &format!("/api/stats/summary?range={r}"), None)
            .await;
        assert_eq!(s, 200, "{v}");
        let (f, t) = (
            v["range"]["from"].as_str().unwrap_or_default(),
            v["range"]["to"].as_str().unwrap_or_default(),
        );
        assert_eq!(days(f, t), if r == "today" { 1 } else { 30 });
    }

    /* parameter checks */
    for (q, field) in [
        ("range=custom&to=2026-11-01", "from"),
        ("range=custom&from=2026-11-01", "to"),
        ("range=custom&from=2025-10-31&to=2026-11-01", "from"),
        ("range=90d", "range"),
        ("source=nope", "source"),
    ] {
        let (s, v) = e
            .call("GET", &format!("/api/stats/summary?{q}"), None)
            .await;
        assert_eq!(
            (s, v),
            (
                400,
                json!({"error": format!("参数不对：{field}"), "code":"invalid", "retry":{"kind":"never"}, "reason":null, "params":{}})
            ),
            "{q}"
        );
    }
    let (s, v) = e
        .call(
            "GET",
            "/api/stats/summary?range=custom&from=2025-11-01&to=2026-11-01",
            None,
        )
        .await;
    assert_eq!(s, 200, "366 days: {v}");
    let (s, v) = e
        .call("GET", "/api/stats/summary?project=prj_other", None)
        .await;
    assert_eq!(
        (s, v),
        (
            404,
            json!({"error": "没有这个项目", "code":"not_found", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
    let (s, v) = e.call("GET", "/api/stats/summary?bot=nobody", None).await;
    assert_eq!(
        (s, v),
        (
            404,
            json!({"error": "没有这个 Bot", "code":"not_found", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
    let (s, _) = e.call("GET", "/api/stats/items/ST-999", None).await;
    assert_eq!(s, 404);
    let (s, _) = e.call("GET", "/api/stats/sessions/ses_nope", None).await;
    assert_eq!(s, 404);

    /* breakdowns add up to the summary */
    for by in ["model", "source", "purpose", "harness", "bot", "project"] {
        let (s, b) = e
            .call("GET", &format!("/api/stats/breakdown?by={by}"), None)
            .await;
        assert_eq!(s, 200, "{b}");
        let rows = b["rows"].as_array().cloned().unwrap_or_default();
        let est: f64 = rows
            .iter()
            .map(|r| r["est"].as_f64().unwrap_or_default())
            .sum();
        let total: i64 = rows
            .iter()
            .map(|r| r["total"].as_i64().unwrap_or_default())
            .sum();
        assert!((est - 4.6).abs() < 1e-9 && total == 4_000_110, "{by}: {b}");
    }
    let (_, b) = e.call("GET", "/api/stats/breakdown?by=model", None).await;
    assert_eq!(b["rows"][0]["key"], "claude-opus-5-5");
    assert_eq!(b["rows"][1]["priced"], json!(false));
    let (_, b) = e.call("GET", "/api/stats/breakdown?by=tool", None).await;
    let tools: Vec<(String, String, i64)> = b["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            (
                r["key"].as_str().unwrap_or_default().into(),
                r["dim"].as_str().unwrap_or_default().into(),
                r["count"].as_i64().unwrap_or_default(),
            )
        })
        .collect();
    assert!(
        tools.contains(&("tool:Bash".into(), "tool".into(), 2))
            && tools.contains(&("mcp:steve_deliver".into(), "mcp".into(), 1)),
        "{tools:?}"
    );
    let (s, _) = e.call("GET", "/api/stats/breakdown?by=day", None).await;
    assert_eq!(s, 400);

    /* series */
    let (s, v) = e
        .call(
            "GET",
            "/api/stats/series?metric=tokens&group=token_type",
            None,
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["buckets"].as_array().map(Vec::len), Some(7));
    let keys: Vec<&str> = v["series"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["key"].as_str())
        .collect();
    assert_eq!(keys, ["input", "output", "cache_read", "cache_write"]);
    assert_eq!(v["series"][2]["values"][6], json!(3_000_000.0));
    let (s, v) = e
        .call("GET", "/api/stats/series?metric=hit_rate", None)
        .await;
    assert_eq!(
        (s, &v["series"][0]["values"][6]),
        (200, &json!(0.75)),
        "{v}"
    );
    // agent working time and time waiting on you, per day (the daily chart's third line)
    let (s, v) = e
        .call("GET", "/api/stats/series?metric=turn_ms", None)
        .await;
    assert_eq!(
        (s, &v["series"][0]["values"][6]),
        (200, &json!(60_000.0)),
        "{v}"
    );
    let (s, v) = e
        .call("GET", "/api/stats/series?metric=wait_ms", None)
        .await;
    assert_eq!(
        (s, v["buckets"].as_array().map(Vec::len)),
        (200, Some(7)),
        "{v}"
    );
    for q in [
        "metric=wip&group=model",
        "metric=wait_ms&group=model",
        "metric=turn_ms&group=token_type",
        "metric=nope",
        "metric=tokens&bucket=week",
    ] {
        let (s, _) = e.call("GET", &format!("/api/stats/series?{q}"), None).await;
        assert_eq!(s, 400, "{q}");
    }
    /* hours of a one-day range (ST-43) */
    let (s, v) = e
        .call(
            "GET",
            "/api/stats/series?metric=done&range=today&bucket=hour",
            None,
        )
        .await;
    assert_eq!((s, &v["bucket"]), (200, &json!("hour")), "{v}");
    assert_eq!(v["buckets"][0], json!(format!("{today}T00:00")));
    assert_eq!(v["buckets"][23], json!(format!("{today}T23:00")));
    assert_eq!(v["spans"].as_array().map(Vec::len), Some(24));
    assert!(v["tz"].as_str().is_some_and(|z| !z.is_empty()), "{v}");
    let cur = v["current"].as_u64().expect("now is in today") as usize;
    let vals = v["series"][0]["values"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(vals[..=cur].iter().all(|x| x == &json!(0.0)), "{v}");
    assert!(vals[cur + 1..].iter().all(Value::is_null), "{v}");
    let (_, v) = e.call("GET", "/api/stats/series?metric=done", None).await;
    assert_eq!(
        (&v["bucket"], v.get("spans"), v.get("current")),
        (&json!("day"), None, None)
    );
    for (q, field) in [
        ("series?metric=done&bucket=hour", "bucket"),
        ("series?metric=done&range=today&bucket=minute", "bucket"),
        ("items?hour=3", "hour"),
        ("items?range=today&hour=24", "hour"),
        ("breakdown?by=tool&range=today&hour=3", "hour"),
    ] {
        let (s, v) = e.call("GET", &format!("/api/stats/{q}"), None).await;
        assert_eq!(
            (s, v),
            (
                400,
                json!({"error": format!("参数不对：{field}"), "code":"invalid", "retry":{"kind":"never"}, "reason":null, "params":{}})
            ),
            "{q}"
        );
    }
    for q in [
        "items?range=today&hour=3&only=done",
        "breakdown?by=model&range=today&hour=3",
        "series?metric=tokens&group=model&range=custom&from=2026-11-01&to=2026-11-01&bucket=hour",
    ] {
        let (s, v) = e.call("GET", &format!("/api/stats/{q}"), None).await;
        assert_eq!(s, 200, "{q}: {v}");
    }
    let (s, v) = e.call("GET", "/api/stats/items?limit=101", None).await;
    assert_eq!(
        (s, v),
        (
            400,
            json!({"error": "参数不对：limit", "code":"invalid", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
    let (s, v) = e.call("GET", "/api/stats/items", None).await;
    assert_eq!((s, &v["total"]), (200, &json!(0)), "{v}");
    let (s, v) = e.call("GET", "/api/stats/items?only=nope", None).await;
    assert_eq!(
        (s, v),
        (
            400,
            json!({"error": "参数不对：only", "code":"invalid", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
    let (s, v) = e.call("GET", "/api/stats/items?only=done", None).await;
    assert_eq!((s, &v["total"]), (200, &json!(0)), "{v}");

    /* the price table */
    let (s, v) = e.call("GET", "/api/stats/prices", None).await;
    assert_eq!((s, &v["custom"]), (200, &json!(false)), "{v}");
    assert_eq!(v["unpriced"], json!([{"model": "gpt-9", "tokens": 110}]));
    let (s, v) = e
        .call("PUT", "/api/stats/prices", Some(json!({"prices": [{"match": "a", "input": -1, "output": 1, "cache_read": 0, "cache_write": 0}]})))
        .await;
    assert_eq!(
        (s, v),
        (
            400,
            json!({"error": "参数不对：prices[0].input", "code":"invalid", "retry":{"kind":"never"}, "reason":null, "params":{}})
        )
    );
    let (s, v) = e.call("PUT", "/api/stats/prices", Some(prices(8.0))).await;
    assert_eq!(s, 200, "{v}");
    // the cached summary is gone: 1M input at $8
    let (_, v) = e.call("GET", "/api/stats/summary", None).await;
    assert!(
        (v["usage"]["est"].as_f64().unwrap_or_default() - 8.6).abs() < 1e-9,
        "{}",
        v["usage"]
    );
    let (s, _) = e
        .call("PUT", "/api/stats/prices", Some(json!({"prices": null})))
        .await;
    assert_eq!(s, 200);
    let (_, v) = e.call("GET", "/api/stats/prices", None).await;
    assert_eq!(v["custom"], json!(false));
    let (audits, versions) = fixtures::price_history(&e.db).unwrap();
    assert_eq!((audits, versions), (2, vec![1, 2]));
    // Legacy PUT /api/stats/tz is removed; stats day cuts follow workspace `stats.timezone`.
    let (s, _) = e
        .call("PUT", "/api/stats/tz", Some(json!({"tz": "Asia/Shanghai"})))
        .await;
    assert_eq!(s, 404);
    let hub_tz = steve_runtime::tz::Zone::system().name().to_string();
    let (s, initial_prices) = e.call("GET", "/api/stats/prices", None).await;
    assert_eq!(s, 200, "{initial_prices}");
    assert_eq!(initial_prices["tz"], hub_tz);
    assert_eq!(initial_prices["tz_explicit"], json!(null));
    assert_eq!(initial_prices["tz_source"], "hub");
    assert_eq!(initial_prices["can_edit_tz"], true);
    assert!(initial_prices.get("tz_follows_me").is_none());

    // Owner changing personal /api/me/timezone must NOT alter workspace stats timezone.
    let (s, _) = e
        .call(
            "PUT",
            "/api/me/timezone",
            Some(json!({"timezone": "Mars/Base"})),
        )
        .await;
    assert_eq!(s, 400);
    let (s, v) = e
        .call(
            "PUT",
            "/api/me/timezone",
            Some(json!({"timezone": "Asia/Shanghai"})),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["effective"], "Asia/Shanghai");
    assert_eq!(v["source"], "user");
    let (_, prices_after_me_tz) = e.call("GET", "/api/stats/prices", None).await;
    assert_eq!(prices_after_me_tz["tz"], hub_tz);
    assert_eq!(prices_after_me_tz["tz_explicit"], json!(null));
    assert_eq!(prices_after_me_tz["tz_source"], "hub");
    assert_eq!(prices_after_me_tz["can_edit_tz"], true);
    assert!(prices_after_me_tz.get("tz_follows_me").is_none());

    // Non-owner member sees workspace stats timezone with `can_edit_tz: false` and cannot edit it.
    let member_token = "tok_stats_non_owner";
    let store_ro = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    steve_store::testkit::hub::api::seed_member_session(
        &store_ro,
        "sub_stats_member",
        "Member",
        &[steve_store::WS],
        member_token,
    )
    .unwrap();
    drop(store_ro);
    let member_resp = e
        .http
        .get(format!("{}/api/stats/prices", e.base))
        .header("cookie", format!("steve_session={member_token}"))
        .send()
        .await
        .expect("member prices");
    assert_eq!(member_resp.status().as_u16(), 200);
    let member_prices: Value = member_resp.json().await.expect("member prices json");
    assert_eq!(member_prices["tz"], hub_tz);
    assert_eq!(member_prices["can_edit_tz"], false);
    assert!(member_prices.get("tz_follows_me").is_none());

    let member_tz_put = e
        .http
        .put(format!("{}/api/stats/timezone", e.base))
        .header("cookie", format!("steve_session={member_token}"))
        .json(&json!({"timezone": "Europe/Berlin"}))
        .send()
        .await
        .expect("member stats timezone put");
    assert_eq!(member_tz_put.status().as_u16(), 403);

    let (s, _) = e.call("POST", "/api/stats/rebuild", None).await;
    assert_eq!(s, 202);

    /* SSE: a change reaches the browser as a `stats` frame (the throttle's timing is the stream's own
     * unit test's business, not this one's) */
    let r = e
        .http
        .get(format!("{}/api/stream", e.base))
        .header("cookie", &e.cookie)
        .send()
        .await
        .expect("stream");
    let mut body = r.bytes_stream();
    let (s, _) = e.call("PUT", "/api/stats/prices", Some(prices(4.0))).await;
    assert_eq!(s, 200);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(11);
    let mut got = false;
    let mut buf = String::new();
    while !got && let Ok(Some(Ok(chunk))) = tokio::time::timeout_at(deadline, body.next()).await {
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(i) = buf.find("\n\n") {
            let frame: String = buf.drain(..i + 2).collect();
            if let Some(v) = frame
                .strip_prefix("data: ")
                .and_then(|d| serde_json::from_str::<Value>(d.trim()).ok())
                && v["type"] == "stats"
            {
                assert_eq!(v["ws"], "default");
                got = true;
            }
        }
    }
    assert!(got, "no stats frame");
}

/// A Models.dev stand-in on loopback. `mode` 0 serves v1 (etag `"v1"`), 1 answers 500, 2 serves v2
/// (GPT-5 input 1.25 → 3); a request carrying the current etag gets 304. Returns the URL and the
/// `If-None-Match` values seen.
async fn catalog_server(
    mode: Arc<std::sync::atomic::AtomicUsize>,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let s2 = seen.clone();
    let app = axum::Router::new().route(
        "/api.json",
        axum::routing::get(move |h: HeaderMap| {
            let (mode, seen) = (mode.clone(), s2.clone());
            async move {
                let inm = h
                    .get(header::IF_NONE_MATCH)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                seen.lock().unwrap().push(inm.clone());
                let (etag, gpt) = match mode.load(std::sync::atomic::Ordering::SeqCst) {
                    1 => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                    2 => ("\"v2\"", 3.0),
                    _ => ("\"v1\"", 1.25),
                };
                if inm == etag {
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                let body = json!({
                    "openai": {"id": "openai", "models": {
                        "gpt-5": {"name": "GPT-5", "cost": {"input": gpt, "output": 10, "cache_read": 0.125}}
                    }},
                    "anthropic": {"id": "anthropic", "models": {
                        "claude-opus-5-5": {"name": "Claude Opus 5.5", "cost": {"input": 99, "output": 99, "cache_read": 9, "cache_write": 9}}
                    }}
                });
                ([(header::ETAG, etag)], axum::Json(body)).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{port}/api.json"), seen)
}

#[tokio::test(flavor = "multi_thread")]
async fn models_dev_prices() {
    let mode = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (url, seen) = catalog_server(mode.clone()).await;
    let e = start_with(&[("STEVE_PRICE_CATALOG_URL", url)]).await;
    let now = steve_store::now();
    let today = steve_stats::day(now, None);
    let yesterday = steve_stats::day(now - 86_400_000, None);
    let tomorrow = steve_stats::day(now + 86_400_000, None);
    // 1M GPT-5 input yesterday and today, 1M Opus input today (the table has it: $4), an unknown model
    fixtures::seed_catalog_usage(&e.db, &today, &yesterday).unwrap();
    let est = |v: &Value| v["usage"]["est"].as_f64().unwrap_or(-1.0);

    /* before any sync: GPT-5 is unpriced, not free */
    let (_, v) = e.call("GET", "/api/stats/summary", None).await;
    assert!((est(&v) - 4.0).abs() < 1e-9, "{}", v["spend"]);
    assert_eq!(
        v["spend"]["unpriced"],
        json!({"gpt-5": 2_000_000, "mystery-1": 500})
    );
    let (_, p) = e.call("GET", "/api/stats/prices", None).await;
    assert_eq!(
        (&p["catalog"]["enabled"], &p["catalog"]["synced"]),
        (&json!(true), &Value::Null)
    );

    /* the first sync prices GPT-5 on every day; the table keeps Opus at its own price */
    let (s, r) = e
        .call("POST", "/api/stats/prices/sync", Some(json!({})))
        .await;
    assert_eq!(
        (s, &r["models"], &r["changed"]),
        (200, &json!(2), &json!(2)),
        "{r}"
    );
    let (_, v) = e.call("GET", "/api/stats/summary", None).await;
    assert!((est(&v) - (4.0 + 2.5)).abs() < 1e-9, "{}", v["spend"]);
    assert_eq!(v["spend"]["unpriced"], json!({"mystery-1": 500}));
    assert_eq!(
        v["spend"]["priced_by"],
        json!({"models_dev": 2_000_000, "table": 1_000_000})
    );
    assert!(v["spend"]["catalog"]["synced"].as_i64().is_some());
    let (_, p) = e.call("GET", "/api/stats/prices", None).await;
    let model = |p: &Value, m: &str| {
        p["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|x| x["model"] == m)
            .cloned()
            .unwrap_or(Value::Null)
    };
    let gpt = model(&p, "gpt-5");
    assert_eq!(gpt["price"]["source"], "models_dev");
    assert_eq!(gpt["price"]["match"], "openai/gpt-5");
    // cache writes are not listed: priced as input, never as free
    assert_eq!(gpt["price"]["cache_write"], json!(1.25));
    assert_eq!(model(&p, "claude-opus-5-5")["price"]["source"], "table");
    assert_eq!(
        p["unpriced"],
        json!([{"model": "mystery-1", "tokens": 500}])
    );
    let (_, b) = e.call("GET", "/api/stats/breakdown?by=model", None).await;
    let row = |key: &str| {
        b["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["key"] == key)
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(
        (&row("gpt-5")["priced"], &row("gpt-5")["price_source"]),
        (&json!(true), &json!("models_dev"))
    );
    assert_eq!(row("mystery-1")["priced"], json!(false));

    /* a failed sync keeps the last prices and says why */
    mode.store(1, std::sync::atomic::Ordering::SeqCst);
    let (s, r) = e
        .call("POST", "/api/stats/prices/sync", Some(json!({})))
        .await;
    assert_eq!(s, 502, "{r}");
    assert!(
        r["error"]
            .as_str()
            .unwrap_or_default()
            .contains("继续使用上次同步的价格"),
        "{r}"
    );
    let (_, p) = e.call("GET", "/api/stats/prices", None).await;
    assert!(
        p["catalog"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("500"),
        "{p}"
    );
    assert!(p["catalog"]["synced"].as_i64().is_some());
    let (_, v) = e.call("GET", "/api/stats/summary", None).await;
    assert!((est(&v) - 6.5).abs() < 1e-9, "{}", v["spend"]);

    /* unchanged upstream: a 304 on the stored etag, the error is cleared */
    mode.store(0, std::sync::atomic::Ordering::SeqCst);
    let (s, r) = e
        .call("POST", "/api/stats/prices/sync", Some(json!({})))
        .await;
    assert_eq!((s, &r["unchanged"]), (200, &json!(true)), "{r}");
    assert_eq!(
        seen.lock().unwrap().last().map(String::as_str),
        Some("\"v1\"")
    );
    let (_, p) = e.call("GET", "/api/stats/prices", None).await;
    assert_eq!(p["catalog"]["error"], Value::Null);

    /* a price change applies from tomorrow: the days already counted keep their estimate */
    mode.store(2, std::sync::atomic::Ordering::SeqCst);
    let (s, r) = e
        .call("POST", "/api/stats/prices/sync", Some(json!({})))
        .await;
    assert_eq!((s, &r["changed"]), (200, &json!(1)), "{r}");
    let (_, v) = e.call("GET", "/api/stats/summary", None).await;
    assert!((est(&v) - 6.5).abs() < 1e-9, "{}", v["spend"]);
    {
        let book = steve_store::Store::read_file(&e.db, |r| {
            steve_stats::PriceBook::new(vec![]).with_catalog(r, None, ["gpt-5"])
        })
        .unwrap();
        let at = |d: &str| book.quote("gpt-5", d).map(|q| q.price.input);
        assert_eq!(
            (at(&yesterday), at(&today), at(&tomorrow)),
            (Some(1.25), Some(1.25), Some(3.0))
        );
    }

    /* a row of the table overrides the catalog, on every day */
    let (s, _) = e
        .call(
            "PUT",
            "/api/stats/prices",
            Some(json!({"prices": [
                {"match": "claude-opus-5-5", "input": 4, "output": 20, "cache_read": 0.2, "cache_write": 5},
                {"match": "gpt-5", "input": 0.5, "output": 4, "cache_read": 0.05, "cache_write": 0.5, "note": "代理折扣"}
            ]})),
        )
        .await;
    assert_eq!(s, 200);
    let (_, v) = e.call("GET", "/api/stats/summary", None).await;
    assert!((est(&v) - (4.0 + 1.0)).abs() < 1e-9, "{}", v["spend"]);
    assert_eq!(v["spend"]["priced_by"], json!({"table": 3_000_000}));
}

#[tokio::test(flavor = "multi_thread")]
async fn nav_usage_persists_across_days_and_filters_by_range() {
    let e = start().await;
    let at = steve_store::now();
    let (today, tz) = steve_store::Store::read_file(&e.db, |r| {
        let tz = steve_stats::refresh::timezone(r, "default")?;
        Ok((steve_stats::day::day(at, tz), tz))
    })
    .unwrap();
    let (d7_from, _) = steve_stats::views::range("7d", None, None, &today).unwrap();
    let (d30_from, _) = steve_stats::views::range("30d", None, None, &today).unwrap();
    let day_10_ago = steve_stats::day::day(at - 10 * 86_400_000, tz);
    let day_45_ago = steve_stats::day::day(at - 45 * 86_400_000, tz);

    // Seed older daily rows directly into telemetry_daily (simulating previous Hub runs).
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    store
        .write(|w| {
            use steve_store::statistics::{TelemetryDaily, TelemetryMetric};
            TelemetryDaily(w).record_counts(
                "default",
                &day_10_ago,
                TelemetryMetric::WebNavOpen,
                [("chat", 4), ("items", 2)],
            )?;
            TelemetryDaily(w).record_counts(
                "default",
                &day_45_ago,
                TelemetryMetric::WebNavOpen,
                [("chat", 10), ("stats", 1)],
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    drop(store);

    // Record live opens through POST /api/system/web-perf (unknown keys ignored).
    let (status, body) = e
        .call(
            "POST",
            "/api/system/web-perf",
            Some(json!({"page": "inbox", "nav_opens": {"inbox": 3, "chat": 2, "unknown_key": 9}})),
        )
        .await;
    assert_eq!(status, 200, "{body}");

    let (s, d7) = e.call("GET", "/api/stats/nav?range=7d", None).await;
    assert_eq!(s, 200, "{d7}");
    assert_eq!(d7["range"], "7d");
    assert_eq!(d7["from"], d7_from);
    assert_eq!(d7["to"], today);
    assert_eq!(d7["total"], 5);
    assert_eq!(
        d7["items"],
        json!([{"item": "inbox", "opens": 3}, {"item": "chat", "opens": 2}])
    );

    let (s, d30) = e.call("GET", "/api/stats/nav?range=30d", None).await;
    assert_eq!(s, 200, "{d30}");
    assert_eq!(d30["range"], "30d");
    assert_eq!(d30["from"], d30_from);
    assert_eq!(d30["total"], 11);
    assert_eq!(
        d30["items"],
        json!([
            {"item": "chat", "opens": 6},
            {"item": "inbox", "opens": 3},
            {"item": "items", "opens": 2},
        ])
    );

    let (s, all) = e.call("GET", "/api/stats/nav?range=all", None).await;
    assert_eq!(s, 200, "{all}");
    assert_eq!(all["range"], "all");
    assert_eq!(all["from"], day_45_ago);
    assert_eq!(all["total"], 22);
    assert_eq!(
        all["items"],
        json!([
            {"item": "chat", "opens": 16},
            {"item": "inbox", "opens": 3},
            {"item": "items", "opens": 2},
            {"item": "stats", "opens": 1},
        ])
    );

    let (s, _) = e.call("GET", "/api/stats/nav?range=90d", None).await;
    assert_eq!(s, 400);
}

#[tokio::test]
async fn custom_price_table_notes_store_codes_and_project_by_request_language() {
    let e = start().await;
    let (_, zh_default) = e
        .call_lang("GET", "/api/stats/prices", None, Some("zh-CN"))
        .await;
    let zh_official_note = zh_default["prices"][0]["note"].as_str().unwrap().to_owned();
    let zh_combined = steve_i18n::with(steve_i18n::ZH_CN, || {
        steve_stats::prices::note_shown("no_cache; tiered")
    });
    assert_ne!(zh_official_note, "official");
    assert_ne!(zh_combined, "no_cache; tiered");

    let payload = json!({
        "prices": [
            {
                "match": "claude-opus-5-5",
                "input": 4.0,
                "output": 20.0,
                "cache_read": 0.2,
                "cache_write": 5.0,
                "note": zh_official_note
            },
            {
                "match": "custom-model",
                "input": 1.0,
                "output": 2.0,
                "cache_read": 0.1,
                "cache_write": 0.5,
                "note": zh_combined
            },
            {
                "match": "free-text-model",
                "input": 2.0,
                "output": 4.0,
                "cache_read": 0.2,
                "cache_write": 0.5,
                "note": "我自己的内部协议价"
            }
        ]
    });
    let (s, put_res) = e
        .call_lang("PUT", "/api/stats/prices", Some(payload), Some("zh-CN"))
        .await;
    assert_eq!(s, 200, "{put_res}");
    assert_eq!(put_res["prices"][0]["note"], zh_official_note);
    assert_eq!(put_res["prices"][1]["note"], zh_combined);
    assert_eq!(put_res["prices"][2]["note"], "我自己的内部协议价");

    // Stored DB value holds ASCII codes for built-in notes while preserving custom user notes.
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    let stored = store
        .settings()
        .get::<Option<Value>>("default", "stats.prices", None)
        .unwrap()
        .unwrap();
    assert_eq!(stored[0]["note"], "official");
    assert_eq!(stored[1]["note"], "no_cache; tiered");
    assert_eq!(stored[2]["note"], "我自己的内部协议价");
    drop(store);

    // Custom saved tables render in English when requested with `Accept-Language: en`,
    // and back to Chinese when requested with `zh-CN`.
    let (s, en_custom) = e
        .call_lang("GET", "/api/stats/prices", None, Some("en"))
        .await;
    assert_eq!(s, 200, "{en_custom}");
    assert_eq!(en_custom["custom"], true);
    assert_eq!(
        en_custom["prices"][0]["note"],
        steve_i18n::with(steve_i18n::EN, || steve_stats::prices::note_shown(
            "official"
        ))
    );
    assert_eq!(
        en_custom["prices"][1]["note"],
        steve_i18n::with(steve_i18n::EN, || steve_stats::prices::note_shown(
            "no_cache; tiered"
        ))
    );
    assert_eq!(en_custom["prices"][2]["note"], "我自己的内部协议价");

    let (s, zh_custom) = e
        .call_lang("GET", "/api/stats/prices", None, Some("zh-CN"))
        .await;
    assert_eq!(s, 200, "{zh_custom}");
    assert_eq!(zh_custom["prices"][0]["note"], zh_official_note);
    assert_eq!(zh_custom["prices"][1]["note"], zh_combined);
}

#[tokio::test(flavor = "multi_thread")]
async fn stats_timezone_permissions_recut_and_new_workspace_inheritance() {
    let e = start().await;
    let hub_tz = steve_runtime::tz::Zone::system().name().to_string();

    // Seed usage at 2026-11-01T20:00:00Z (`1_793_563_200_000`), which is 2026-11-01 in UTC
    // and 2026-11-02 in Asia/Shanghai.
    fixtures::seed_usage_summary(&e.db, "2026-11-01", 1_793_563_200_000).unwrap();

    // Invalid timezone names are rejected cleanly with 400.
    for bad in ["Mars/Base", "system", "+08:00", ""] {
        let (s, v) = e
            .call(
                "PUT",
                "/api/stats/timezone",
                Some(json!({ "timezone": bad })),
            )
            .await;
        assert_eq!(s, 400, "invalid timezone {bad:?} must fail: {v}");
    }

    // Owner sets workspace stats timezone to UTC and waits for rebuild completion.
    let (s, v) = e
        .call(
            "PUT",
            "/api/stats/timezone",
            Some(json!({ "timezone": "UTC" })),
        )
        .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["explicit"], "UTC");
    assert_eq!(v["effective"], "UTC");
    assert_eq!(v["source"], "workspace");
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();
    for _ in 0..100 {
        let pending = store
            .read(|r| steve_store::statistics::StatRebuilds(r).is_pending(steve_store::WS))
            .unwrap();
        if !pending {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (_, nov1_utc) = e
        .call(
            "GET",
            "/api/stats/summary?range=custom&from=2026-11-01&to=2026-11-01",
            None,
        )
        .await;
    assert_eq!(nov1_utc["usage"]["total"], json!(4_000_110), "{nov1_utc}");

    // Owner changing personal /api/me/timezone must NOT trigger stats rebuild or alter stats tz.
    let (s, me_tz) = e
        .call(
            "PUT",
            "/api/me/timezone",
            Some(json!({ "timezone": "Asia/Shanghai" })),
        )
        .await;
    assert_eq!(s, 200, "{me_tz}");
    let (_, ws_tz) = e.call("GET", "/api/stats/timezone", None).await;
    assert_eq!(ws_tz["explicit"], "UTC");
    assert_eq!(ws_tz["effective"], "UTC");
    assert_eq!(ws_tz["source"], "workspace");
    assert!(
        !store
            .read(|r| steve_store::statistics::StatRebuilds(r).is_pending(steve_store::WS))
            .unwrap()
    );
    let (_, nov1_still_utc) = e
        .call(
            "GET",
            "/api/stats/summary?range=custom&from=2026-11-01&to=2026-11-01",
            None,
        )
        .await;
    assert_eq!(
        nov1_still_utc["usage"]["total"],
        json!(4_000_110),
        "{nov1_still_utc}"
    );

    // Non-owner member cannot change workspace stats timezone (403, no pending rebuild).
    let member_token = "tok_stats_tz_member";
    steve_store::testkit::hub::api::seed_member_session(
        &store,
        "sub_stats_tz_member",
        "Member",
        &[steve_store::WS],
        member_token,
    )
    .unwrap();
    let member_put = e
        .http
        .put(format!("{}/api/stats/timezone", e.base))
        .header("cookie", format!("steve_session={member_token}"))
        .json(&json!({ "timezone": "Asia/Shanghai" }))
        .send()
        .await
        .expect("member stats timezone put");
    assert_eq!(member_put.status().as_u16(), 403);
    assert!(
        !store
            .read(|r| steve_store::statistics::StatRebuilds(r).is_pending(steve_store::WS))
            .unwrap()
    );
    let (_, ws_tz_after_denied) = e.call("GET", "/api/stats/timezone", None).await;
    assert_eq!(ws_tz_after_denied["explicit"], "UTC");

    // Workspace owner updates workspace stats timezone to Asia/Shanghai -> rebuild recuts 20:00Z into 2026-11-02.
    let (s, shanghai) = e
        .call(
            "PUT",
            "/api/stats/timezone",
            Some(json!({ "timezone": "Asia/Shanghai" })),
        )
        .await;
    assert_eq!(s, 200, "{shanghai}");
    assert_eq!(shanghai["explicit"], "Asia/Shanghai");
    assert_eq!(shanghai["effective"], "Asia/Shanghai");
    assert_eq!(shanghai["source"], "workspace");
    assert_eq!(shanghai["rebuilding"], true);
    for _ in 0..100 {
        let pending = store
            .read(|r| steve_store::statistics::StatRebuilds(r).is_pending(steve_store::WS))
            .unwrap();
        if !pending {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !store
            .read(|r| steve_store::statistics::StatRebuilds(r).is_pending(steve_store::WS))
            .unwrap(),
        "background rebuild must clear stat_rebuild_pending"
    );
    let (_, nov1_sh) = e
        .call(
            "GET",
            "/api/stats/summary?range=custom&from=2026-11-01&to=2026-11-01",
            None,
        )
        .await;
    let (_, nov2_sh) = e
        .call(
            "GET",
            "/api/stats/summary?range=custom&from=2026-11-02&to=2026-11-02",
            None,
        )
        .await;
    assert_eq!(nov1_sh["usage"]["total"], json!(0), "{nov1_sh}");
    assert_eq!(nov2_sh["usage"]["total"], json!(4_000_110), "{nov2_sh}");
    let (audits, versions) = fixtures::timezone_history(&e.db, steve_store::WS).unwrap();
    assert_eq!((audits, versions), (2, vec![1, 2]));

    // Resetting workspace stats timezone to null reverts to Hub machine timezone.
    let (s, reset) = e
        .call(
            "PUT",
            "/api/stats/timezone",
            Some(json!({ "timezone": null })),
        )
        .await;
    assert_eq!(s, 200, "{reset}");
    assert_eq!(reset["explicit"], json!(null));
    assert_eq!(reset["effective"], hub_tz);
    assert_eq!(reset["source"], "hub");

    // Creating a new workspace initializes stats.timezone from creator's personal timezone
    // and remains independent of subsequent personal timezone changes.
    let (s, _) = e
        .call(
            "PUT",
            "/api/me/timezone",
            Some(json!({ "timezone": "America/New_York" })),
        )
        .await;
    assert_eq!(s, 200);
    let (s, created) = e
        .call(
            "POST",
            "/api/workspaces",
            Some(json!({ "name": "Timezone Inherit", "item_prefix": "TI" })),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    let new_ws = created["id"]
        .as_str()
        .expect("new workspace id")
        .to_string();
    let new_tz_resp = e
        .http
        .get(format!("{}/api/stats/timezone", e.base))
        .header("cookie", &e.cookie)
        .header("x-steve-ws", &new_ws)
        .send()
        .await
        .expect("new workspace stats timezone");
    assert_eq!(new_tz_resp.status().as_u16(), 200);
    let new_tz: Value = new_tz_resp.json().await.unwrap();
    assert_eq!(new_tz["explicit"], "America/New_York");
    assert_eq!(new_tz["effective"], "America/New_York");
    assert_eq!(new_tz["source"], "workspace");
    assert_eq!(new_tz["can_edit"], true);

    let (s, _) = e
        .call(
            "PUT",
            "/api/me/timezone",
            Some(json!({ "timezone": "Europe/London" })),
        )
        .await;
    assert_eq!(s, 200);
    let after_me_change: Value = e
        .http
        .get(format!("{}/api/stats/timezone", e.base))
        .header("cookie", &e.cookie)
        .header("x-steve-ws", &new_ws)
        .send()
        .await
        .expect("new workspace stats timezone after owner change")
        .json()
        .await
        .unwrap();
    assert_eq!(after_me_change["explicit"], "America/New_York");
    assert_eq!(after_me_change["effective"], "America/New_York");
}

#[tokio::test(flavor = "multi_thread")]
async fn prices_sync_requires_instance_admin() {
    let mode = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (url, seen) = catalog_server(mode).await;
    let e = start_with(&[("STEVE_PRICE_CATALOG_URL", url)]).await;
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();

    let member_token = "tok_member_prices_sync";
    steve_store::testkit::hub::api::seed_member_session(
        &store,
        "sub_member_prices_sync",
        "MemberPricesSync",
        &["default"],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");

    let ws_owner_token = "tok_ws_owner_prices_sync";
    steve_store::testkit::hub::api::seed_principal_session(
        &store,
        "usr_ws_owner_prices_sync",
        "sub_ws_owner_prices_sync",
        "WsOwnerPricesSync",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");
    drop(store);

    let call_sync = |cookie: &str, lang: Option<&str>| {
        let http = e.http.clone();
        let endpoint = format!("{}/api/stats/prices/sync", e.base);
        let cookie = cookie.to_string();
        let lang = lang.map(str::to_string);
        async move {
            let mut req = http
                .post(endpoint)
                .header("cookie", cookie)
                .json(&json!({}));
            if let Some(l) = lang {
                req = req.header("accept-language", l);
            }
            let r = req.send().await.expect("request");
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            (
                status,
                serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)),
            )
        }
    };

    for cookie in [&member_cookie, &ws_owner_cookie] {
        let (s, body) = call_sync(cookie, None).await;
        assert_eq!(
            (s, body["error"].as_str()),
            (403, Some("仅实例管理员可以手动同步价格表")),
            "expected instance-admin 403 for prices/sync: {body}"
        );
    }
    let (s, en_body) = call_sync(&member_cookie, Some("en")).await;
    assert_eq!(
        (s, en_body["error"].as_str()),
        (
            403,
            Some("Only the instance admin can sync the price catalog")
        ),
        "expected localized en 403 error: {en_body}"
    );
    assert!(seen.lock().unwrap().is_empty());

    let (s, body) = e
        .call("POST", "/api/stats/prices/sync", Some(json!({})))
        .await;
    assert_eq!(
        (s, &body["models"], &body["changed"]),
        (200, &json!(2), &json!(2)),
        "{body}"
    );
    assert!(!seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn prices_put_requires_workspace_owner() {
    let e = start().await;
    let store = steve_store::Store::open(&e.db, steve_store::NoPublisher).unwrap();

    let member_token = "tok_member_prices_put";
    steve_store::testkit::hub::api::seed_member_session(
        &store,
        "sub_member_prices_put",
        "MemberPricesPut",
        &["default"],
        member_token,
    )
    .unwrap();
    let member_cookie = format!("steve_session={member_token}");

    let admin_member_token = "tok_admin_member_prices_put";
    steve_store::testkit::hub::api::seed_principal_session(
        &store,
        "usr_admin_member_prices_put",
        "sub_admin_member_prices_put",
        "AdminMemberPricesPut",
        "owner",
        "default",
        "member",
        admin_member_token,
    )
    .unwrap();
    let admin_member_cookie = format!("steve_session={admin_member_token}");

    let ws_owner_token = "tok_ws_owner_prices_put";
    steve_store::testkit::hub::api::seed_principal_session(
        &store,
        "usr_ws_owner_prices_put",
        "sub_ws_owner_prices_put",
        "WsOwnerPricesPut",
        "member",
        "default",
        "owner",
        ws_owner_token,
    )
    .unwrap();
    let ws_owner_cookie = format!("steve_session={ws_owner_token}");
    drop(store);

    let put_as = |cookie: &str, body: Value, lang: Option<&str>| {
        let http = e.http.clone();
        let endpoint = format!("{}/api/stats/prices", e.base);
        let cookie = cookie.to_string();
        let lang = lang.map(str::to_string);
        async move {
            let mut req = http.put(endpoint).header("cookie", cookie).json(&body);
            if let Some(l) = lang {
                req = req.header("accept-language", l);
            }
            let r = req.send().await.expect("request");
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            (
                status,
                serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text)),
            )
        }
    };

    // 1. Plain member and non-ws-owner instance admin are refused before validation/write.
    for payload in [
        prices(8.0),
        json!({"prices": [{"match": "a", "input": -1, "output": 1, "cache_read": 0, "cache_write": 0}]}),
        json!({"prices": null}),
    ] {
        for cookie in [&member_cookie, &admin_member_cookie] {
            let (s, body) = put_as(cookie, payload.clone(), None).await;
            assert_eq!(
                (s, body["error"].as_str()),
                (403, Some("只有工作空间主人可以修改自定义价格表")),
                "expected 403 for {payload}: {body}"
            );
        }
    }
    let (s, en_body) = put_as(&member_cookie, prices(8.0), Some("en")).await;
    assert_eq!(
        (s, en_body["error"].as_str()),
        (
            403,
            Some("Only this workspace's owner can update custom pricing")
        ),
        "expected en 403 error: {en_body}"
    );
    assert_eq!(fixtures::price_history(&e.db).unwrap().0, 0);

    // 2. Workspace owner (even with users.role = member) can save custom prices.
    let (s, saved) = put_as(&ws_owner_cookie, prices(8.0), None).await;
    assert_eq!(s, 200, "workspace owner prices save: {saved}");
    let (_, cur) = e.call("GET", "/api/stats/prices", None).await;
    assert_eq!(cur["custom"], json!(true));
    assert_eq!(cur["prices"][0]["input"], json!(8.0));

    // 3. Non-ws-owners cannot overwrite or reset custom prices either.
    for payload in [prices(2.0), json!({"prices": null})] {
        for cookie in [&member_cookie, &admin_member_cookie] {
            let (s, body) = put_as(cookie, payload.clone(), None).await;
            assert_eq!(s, 403, "expected 403 on overwrite/reset {payload}: {body}");
        }
    }
    let (_, still) = e.call("GET", "/api/stats/prices", None).await;
    assert_eq!(still["custom"], json!(true));
    assert_eq!(still["prices"][0]["input"], json!(8.0));

    // 4. Workspace owner can reset back to defaults.
    let (s, reset_out) = put_as(&ws_owner_cookie, json!({"prices": null}), None).await;
    assert_eq!(s, 200, "workspace owner prices reset: {reset_out}");
    let (_, after_reset) = e.call("GET", "/api/stats/prices", None).await;
    assert_eq!(after_reset["custom"], json!(false));
    assert_eq!(fixtures::price_history(&e.db).unwrap().0, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_stats_and_drill_down_exclude_closed_analysis_reports() {
    use steve_store::base::{
        ObjRef,
        links::{Links, NewLink},
    };
    use steve_store::{LifecycleWrite, NewItem, NoPublisher, Store, WS, lifecycle_write_in, now};
    use steve_types::ItemPhase;

    let e = start().await;
    let (done_id, report_id) = {
        let s = Store::open(&e.db, NoPublisher).unwrap();
        let feat_tag = s
            .tags()
            .kinds(WS)
            .unwrap()
            .into_iter()
            .find(|tag| tag.name == "feat")
            .unwrap()
            .id;
        let real_item = s
            .items()
            .create(
                WS,
                &NewItem {
                    tags: vec![feat_tag.clone()],
                    title: "real completed work".into(),
                    goal: "ship fix".into(),
                    bot_id: "steve".into(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .unwrap()
            .unwrap();
        let report_item = s
            .items()
            .create(
                WS,
                &NewItem {
                    tags: vec![feat_tag],
                    title: "PR #123 analysis report".into(),
                    goal: "analyze PR".into(),
                    bot_id: "steve".into(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .unwrap()
            .unwrap();

        let closed_at = now();
        s.write(|w| {
            for item in [&real_item, &report_item] {
                lifecycle_write_in(
                    w,
                    &item.id,
                    &LifecycleWrite {
                        phase: ItemPhase::Closed,
                        cycle: item.cycle,
                        delivery_revision: item.delivery_revision,
                        outcome: Some("completed".into()),
                        closed_at: Some(closed_at),
                        closed_reason: Some("completed".into()),
                        ..Default::default()
                    },
                )?;
            }
            let mut report_link = NewLink::new(
                ObjRef::new("item", &report_item.id),
                steve_store::github::ANALYSIS_RESULT_PREDICATE,
                ObjRef::new("event", "ev_stats_report"),
                "github",
            );
            report_link.props = json!({
                "subject": {
                    "kind": "pr_review",
                    "repo_id": "ghr_1",
                    "number": 123,
                    "head": "abc1234",
                    "base": "main",
                },
                "report": "LGTM",
            });
            Links(w).add(WS, &report_link)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
        // Seed failure, rework, and cancellation marks on `report_item` to verify
        // all three completion ratios exclude report work on both numerator and denominator
        // while keeping raw counters (`dropped`, `reworks`, `fails`) honest.
        steve_store::testkit::stats::seed_item_mark(
            &s,
            &report_item.id,
            closed_at,
            "fail",
            None,
            Some("error"),
            "dev",
        )
        .unwrap();
        steve_store::testkit::stats::seed_accept_rework(
            &s,
            "d_stats_rework",
            &report_item.id,
            closed_at,
            closed_at,
        )
        .unwrap();
        steve_store::testkit::stats::seed_item_mark(
            &s,
            &report_item.id,
            closed_at,
            "status",
            Some("active"),
            Some("cancelled"),
            "usr_1",
        )
        .unwrap();
        steve_stats::refresh::rebuild(&s, WS).unwrap();
        (real_item.id, report_item.id)
    };

    let (status, sm) = e.call("GET", "/api/stats/summary?range=today", None).await;
    assert_eq!(status, 200, "{sm}");
    assert_eq!(sm["throughput"]["done"], json!(1), "{sm}");
    assert_eq!(sm["throughput"]["dropped"], json!(1), "{sm}");
    assert_eq!(sm["throughput"]["drop_rate"], json!(0.0), "{sm}");
    // created(2) - all_done(2) - dropped(1) = -1
    assert_eq!(sm["throughput"]["net"], json!(-1), "{sm}");
    assert_eq!(sm["quality"]["reworks"], json!(1), "{sm}");
    assert_eq!(sm["quality"]["reworks_per_done"], json!(0.0), "{sm}");
    assert_eq!(sm["quality"]["fails"]["error"], json!(1), "{sm}");
    assert_eq!(sm["quality"]["fails_per_done"], json!(0.0), "{sm}");
    assert_eq!(sm["time"]["lead"]["n"], json!(1), "{sm}");
    assert_eq!(sm["per_item"]["tokens"]["n"], json!(1), "{sm}");

    let (status, day_series) = e
        .call("GET", "/api/stats/series?metric=done&range=today", None)
        .await;
    assert_eq!(status, 200, "{day_series}");
    assert_eq!(
        day_series["series"][0]["values"],
        json!([1.0]),
        "{day_series}"
    );

    let (status, hour_series) = e
        .call(
            "GET",
            "/api/stats/series?metric=done&range=today&bucket=hour",
            None,
        )
        .await;
    assert_eq!(status, 200, "{hour_series}");
    let hour_sum: f64 = hour_series["series"][0]["values"]
        .as_array()
        .expect("hour values array")
        .iter()
        .filter_map(|v| v.as_f64())
        .sum();
    assert_eq!(hour_sum, 1.0, "{hour_series}");

    let (status, done_items) = e
        .call("GET", "/api/stats/items?range=today&only=done", None)
        .await;
    assert_eq!(status, 200, "{done_items}");
    assert_eq!(done_items["total"], json!(1), "{done_items}");
    let done_ids: Vec<&str> = done_items["rows"]
        .as_array()
        .expect("done rows")
        .iter()
        .filter_map(|r| r["item_id"].as_str())
        .collect();
    assert_eq!(done_ids, vec![done_id.as_str()], "{done_items}");

    let (status, all_items) = e.call("GET", "/api/stats/items?range=today", None).await;
    assert_eq!(status, 200, "{all_items}");
    assert_eq!(all_items["total"], json!(2), "{all_items}");
    let all_ids: Vec<&str> = all_items["rows"]
        .as_array()
        .expect("all rows")
        .iter()
        .filter_map(|r| r["item_id"].as_str())
        .collect();
    assert!(all_ids.contains(&done_id.as_str()), "{all_items}");
    assert!(all_ids.contains(&report_id.as_str()), "{all_items}");
}

#[tokio::test]
async fn item_view_is_analysis_report_matches_stats_exclusion() {
    use steve_store::base::{
        ObjRef,
        links::{Links, NewLink},
    };
    use steve_store::{
        ItemPatch, LifecycleWrite, NewItem, NoPublisher, Store, WS, lifecycle_write_in, now,
    };
    use steve_types::ItemPhase;

    let e = start().await;
    let (real_done, title_only, valid_report, corrupt_report, reopened_report, archived_report) = {
        let s = Store::open(&e.db, NoPublisher).unwrap();
        let feat_tag = s
            .tags()
            .kinds(WS)
            .unwrap()
            .into_iter()
            .find(|tag| tag.name == "feat")
            .unwrap()
            .id;
        let create = |title: &str| {
            s.items()
                .create(
                    WS,
                    &NewItem {
                        tags: vec![feat_tag.clone()],
                        title: title.into(),
                        goal: format!("{title} goal"),
                        bot_id: "steve".into(),
                        project_id: None,
                        kind: None,
                        phase: None,
                        source: None,
                        parent: None,
                        requested_by: None,
                        title_fallback: false,
                        origin: steve_types::ItemOrigin::Requested {
                            by: steve_types::RequestedBy::Member { id: "me".into() },
                        },
                    },
                )
                .unwrap()
                .unwrap()
        };
        let real_done = create("real completed work");
        let title_only = create("PR #999 analysis report");
        let valid_report = create("PR #101 review report");
        let corrupt_report = create("Corrupt analysis report");
        let reopened_report = create("Reopened analysis report");
        let archived_report = create("Archived analysis report");

        let closed_at = now();
        s.write(|w| {
            for item in [
                &real_done,
                &title_only,
                &valid_report,
                &corrupt_report,
                &reopened_report,
                &archived_report,
            ] {
                lifecycle_write_in(
                    w,
                    &item.id,
                    &LifecycleWrite {
                        phase: ItemPhase::Closed,
                        cycle: item.cycle,
                        delivery_revision: item.delivery_revision,
                        outcome: Some("completed".into()),
                        closed_at: Some(closed_at),
                        closed_reason: Some("completed".into()),
                        ..Default::default()
                    },
                )?;
            }
            // Reopen reopened_report after its historical completion mark.
            lifecycle_write_in(
                w,
                &reopened_report.id,
                &LifecycleWrite {
                    phase: ItemPhase::Active,
                    cycle: reopened_report.cycle + 1,
                    delivery_revision: reopened_report.delivery_revision,
                    outcome: None,
                    closed_at: None,
                    closed_reason: None,
                    ..Default::default()
                },
            )?;

            let valid_props = json!({
                "subject": {
                    "kind": "pr_review",
                    "repo_id": "ghr_1",
                    "number": 101,
                    "head": "abc1234",
                    "base": "main",
                },
                "report": "LGTM",
            });
            for (item_id, event_id, props) in [
                (&valid_report.id, "ev_parity_valid", valid_props.clone()),
                (&corrupt_report.id, "ev_parity_corrupt", json!("corrupt")),
                (
                    &reopened_report.id,
                    "ev_parity_reopened",
                    valid_props.clone(),
                ),
                (&archived_report.id, "ev_parity_archived", valid_props),
            ] {
                let mut link = NewLink::new(
                    ObjRef::new("item", item_id),
                    steve_store::github::ANALYSIS_RESULT_PREDICATE,
                    ObjRef::new("event", event_id),
                    "github",
                );
                link.props = props;
                Links(w).add(WS, &link)?;
            }
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
        s.items()
            .patch(
                &archived_report.id,
                &ItemPatch {
                    archived: Some(true),
                    ..Default::default()
                },
            )
            .unwrap();
        steve_stats::refresh::rebuild(&s, WS).unwrap();
        (
            real_done.id,
            title_only.id,
            valid_report.id,
            corrupt_report.id,
            reopened_report.id,
            archived_report.id,
        )
    };
    e.reconcile().await;

    let expected = [
        (real_done.as_str(), false, true),
        (title_only.as_str(), false, true),
        (valid_report.as_str(), true, true),
        (corrupt_report.as_str(), true, true),
        (reopened_report.as_str(), true, true),
        (archived_report.as_str(), true, false),
    ];

    // 1. Hot list read (`GET /api/snapshot?kinds=item`)
    let (status, snap) = e.call("GET", "/api/snapshot?kinds=item", None).await;
    assert_eq!(status, 200, "{snap}");
    let hot_items = snap["views"]["item"].as_array().expect("snapshot items");
    for &(id, is_report, is_hot) in &expected {
        let found = hot_items.iter().find(|v| v["id"].as_str() == Some(id));
        if is_hot {
            let v = found.unwrap_or_else(|| panic!("missing hot item {id} in {snap}"));
            assert_eq!(
                v.get("is_analysis_report").and_then(Value::as_bool),
                if is_report { Some(true) } else { None },
                "snapshot mismatch for {id}: {v}"
            );
            if id == corrupt_report {
                assert!(v.get("analysis_report").is_none(), "{v}");
            }
        } else {
            assert!(
                found.is_none(),
                "archived item {id} should not be in hot snapshot"
            );
        }
    }

    // 2. Single-item read (`GET /api/views?kind=item&ids=...`) — also collect completed
    // non-report item IDs directly from returned ItemViews instead of hardcoding expectations below.
    let mut expected_done_ids: Vec<String> = Vec::new();
    for &(id, is_report, _) in &expected {
        let (status, by_id) = e
            .call("GET", &format!("/api/views?kind=item&ids={id}"), None)
            .await;
        assert_eq!(status, 200, "{by_id}");
        let views = by_id["views"].as_array().expect("by_id views");
        assert_eq!(views.len(), 1, "{id}: {by_id}");
        let v = &views[0];
        let reported_flag = v.get("is_analysis_report").and_then(Value::as_bool) == Some(true);
        assert_eq!(
            v.get("is_analysis_report").and_then(Value::as_bool),
            if is_report { Some(true) } else { None },
            "single-item /api/views mismatch for {id}: {v}"
        );
        if id == corrupt_report {
            assert!(v.get("analysis_report").is_none(), "{v}");
        }
        let is_finished = v["state"]["kind"].as_str() == Some("closed")
            && v["state"]["outcome"].as_str() == Some("finished");
        if is_finished && !reported_flag {
            expected_done_ids.push(v["id"].as_str().expect("item view id").to_string());
        }
    }

    // 3. Archived page read (`GET /api/views/page?kind=item&status=archived`)
    let (status, arch) = e
        .call("GET", "/api/views/page?kind=item&status=archived", None)
        .await;
    assert_eq!(status, 200, "{arch}");
    let arch_view = arch["views"]
        .as_array()
        .expect("archived views")
        .iter()
        .find(|v| v["id"].as_str() == Some(archived_report.as_str()))
        .unwrap_or_else(|| panic!("missing archived item in {arch}"));
    assert_eq!(
        arch_view.get("is_analysis_report").and_then(Value::as_bool),
        Some(true),
        "{arch_view}"
    );
    assert!(!expected_done_ids.is_empty());

    // 4. Stats summary + drill-down exclusion must agree with `is_analysis_report`
    let (status, sm) = e.call("GET", "/api/stats/summary?range=today", None).await;
    assert_eq!(status, 200, "{sm}");
    assert_eq!(
        sm["throughput"]["done"],
        json!(expected_done_ids.len()),
        "{sm}"
    );

    let (status, done_items) = e
        .call("GET", "/api/stats/items?range=today&only=done", None)
        .await;
    assert_eq!(status, 200, "{done_items}");
    let mut done_ids: Vec<&str> = done_items["rows"]
        .as_array()
        .expect("done rows")
        .iter()
        .filter_map(|r| r["item_id"].as_str())
        .collect();
    done_ids.sort();
    expected_done_ids.sort();
    let want_done: Vec<&str> = expected_done_ids.iter().map(String::as_str).collect();
    assert_eq!(done_ids, want_done, "{done_items}");
}
