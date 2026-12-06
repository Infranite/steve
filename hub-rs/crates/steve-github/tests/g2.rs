//! G2 acceptance: a bad signature is a 401 and writes nothing; a redelivery is
//! processed once; a change seen by the webhook and the poll gives one event; `checks_state`
//! follows the check runs; a repo removed from the installation gets `enabled=0`. Plus the repo endpoints and
//! the PAT repository hook. Everything runs against the fake GitHub; the hooks are served on a real
//! local port so the fake can POST to them.

mod support_git_nodes;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use steve_store::github::fixtures::{FixtureValue, Inspect, Seed};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use serde_json::{Value, json};
use steve_github::fake::{App, FakeGitHub, Fault, WebhookSender, defaults, fixture};
use steve_github::{GitHub, GitHubEnv, RecordingSink, hooks, manifest, repos};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, TestEnv, WS, WS2, call, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_modules::{Caller, Clock};
use tempfile::TempDir;
use tower::ServiceExt;

const ORIGIN: &str = "http://hub.test:8440";
const REPO: &str = defaults::REPO;
const PR_SHA: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

struct H {
    env: TestEnv,
    _keys: TempDir,
    gh: GitHub,
    api: Router,
    fake: FakeGitHub,
    sink: Arc<RecordingSink>,
    /// `http://127.0.0.1:<port>` serving `/hooks/github` and `/hooks/{connection}`.
    hooks: String,
}

impl H {
    fn notices(&self) -> Vec<(String, String)> {
        use steve_types::{DomainEvent, IntegrationsEvent};
        self.env
            .events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event.as_domain() {
                Some(DomainEvent::Integrations(IntegrationsEvent::Gh { id, ws })) => {
                    Some((ws.to_string(), id.clone()))
                }
                _ => None,
            })
            .collect()
    }
}

async fn setup() -> H {
    setup_observing(|_| {}).await
}

async fn setup_observing(observe: impl Fn(&steve_store::BusEvent) + Send + Sync + 'static) -> H {
    let fake = FakeGitHub::start().await.expect("fake github");
    let env = TestEnv::observing(connections::register, observe);
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    vault.init(WS, ME).expect("vault init");
    vault.init(WS2, ME).expect("vault init w2");
    let cfg = ConnectionsConfig::new(vec![ORIGIN.into()], true, |_| None);
    let mut b = Connections::builder(env.modules.clone(), vault.clone(), cfg);
    for p in steve_github::providers() {
        b = b.provider(p);
    }
    let conns = b.build();
    let gh = GitHub::new(
        conns.clone(),
        GitHubEnv {
            api_base: fake.url(),
            ..Default::default()
        },
        std::sync::Arc::new(steve_runtime::cache::Caches::new(Default::default())),
    );
    let sink = RecordingSink::new();
    gh.set_event_sink(sink.clone());
    gh.set_git_nodes(support_git_nodes::TestGitNodes::new(env.store().clone()));
    let api = manifest::routes(gh.clone())
        .merge(repos::routes(gh.clone()))
        .merge(connections::routes(conns.clone()))
        .with_state(env.modules.clone());
    // The root routes: the App hook and the PAT hook the signals route would dispatch here.
    let root: Router = hooks::routes(gh.clone()).merge(
        Router::new()
            .route(
                "/hooks/{connection_id}",
                axum::routing::post(hooks::connection_hook),
            )
            .layer(axum::Extension(gh.clone())),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, root).await;
    });
    let hooks = format!("http://{addr}");
    fake.set_webhook_target(&format!("{hooks}/hooks/github"));
    H {
        env,
        _keys: keys,
        gh,
        api,
        fake,
        sink,
        hooks,
    }
}

async fn nav(r: &Router, who: &Caller, uri: &str) -> (u16, String) {
    let mut req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(who.clone());
    let res = r.clone().oneshot(req).await.expect("infallible");
    let loc = res
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    (res.status().as_u16(), loc)
}

fn q(h: &H, field: Inspect, p: &[&dyn FixtureValue]) -> Value {
    field.read(h.env.store(), p).expect("fixture assertion")
}

/// Row count of every table.
fn counts(h: &H) -> BTreeMap<String, i64> {
    steve_store::github::fixtures::table_counts(h.env.store()).expect("counts")
}

/// Manifest → install: the `github_app` connection.
async fn install(h: &H) -> String {
    let me = caller(WS, ME);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/app/manifest",
        Some(&json!({})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let state = v["state"].as_str().expect("state");
    let code = h.fake.manifest_code();
    let (s, loc) = nav(
        &h.api,
        &me,
        &format!("/github/app/manifest/callback?code={code}&state={state}"),
    )
    .await;
    assert_eq!(
        (s, loc.as_str()),
        (302, "/#/settings/connections/github?app=created")
    );
    let (s, loc) = nav(
        &h.api,
        &me,
        &format!(
            "/github/app/installed?installation_id={}&setup_action=install",
            defaults::INSTALLATION_ID
        ),
    )
    .await;
    assert_eq!((s, loc.as_str()), (302, "/#/settings/connections/github"));
    q(h, Inspect::ConnectionsId2, &[])
        .as_str()
        .expect("connection")
        .to_string()
}

/// A PAT connection for `lee-test`: also makes `lee-test` “your” GitHub account.
async fn pat(h: &H) -> String {
    let me = caller(WS, ME);
    let (s, c) = call(
        &h.api,
        Some(&me),
        "POST",
        "/connections",
        Some(&json!({"adapter": "github_pat", "fields": {"令牌": defaults::PAT}, "config": {"api_base": h.fake.url()}})),
    )
    .await;
    assert_eq!(s, 200, "{c}");
    c["id"].as_str().expect("id").to_string()
}

async fn link(h: &H, conn: &str, gh_id: u64, project: Option<&str>) -> Value {
    let me = caller(WS, ME);
    let mut body = json!({"connection_id": conn, "gh_id": gh_id});
    if let Some(p) = project {
        body["project_id"] = json!(p);
    }
    let (s, v) = call(&h.api, Some(&me), "POST", "/github/repos", Some(&body)).await;
    assert_eq!(s, 200, "{v}");
    h.gh.settle().await;
    v
}

/// App installed, `steve-test/demo` linked, `lee-test` is mine.
async fn ready() -> (H, String, String) {
    installed(setup().await).await
}

async fn installed(h: H) -> (H, String, String) {
    let app = install(&h).await;
    pat(&h).await;
    let r = link(&h, &app, defaults::REPO_ID, None).await;
    let repo = r["id"].as_str().expect("repo").to_string();
    h.sink.clear();
    h.env.take_events();
    (h, app, repo)
}

async fn emit(h: &H, name: &str) -> u16 {
    let d = h.fake.emit_fixture(name).await.expect("emit");
    h.gh.settle().await;
    d.status
}

/// A webhook payload around a PR as the fake renders it.
async fn pr_payload(h: &H, app: &str, number: u64, action: &str) -> Value {
    let conn = h.gh.conn(WS, app).expect("conn");
    let pr = conn
        .get_if_changed(&format!("/repos/{REPO}/pulls/{number}"), None)
        .await
        .expect("pr")
        .body;
    json!({
        "action": action, "number": number, "pull_request": pr,
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID},
        "sender": {"login": defaults::USER, "type": "User"},
    })
}

fn types(h: &H) -> Vec<String> {
    h.sink.types()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_signature_is_401_and_writes_nothing() {
    let (h, _app, _repo) = ready().await;
    // A good delivery first, so the secret is cached and the counts below start settled.
    assert_eq!(emit(&h, "ping").await, 202);
    let before = counts(&h);

    let (event, payload) = fixture("pull_request.opened").expect("fixture");
    let body = serde_json::to_vec(&payload).expect("json");
    let target = format!("{}/hooks/github", h.hooks);
    let forged = WebhookSender::new(&target, b"not the secret".to_vec());
    let d = forged.send(event, &payload).await.expect("send");
    assert_eq!((d.status, d.response.as_str()), (401, ""));

    let right = WebhookSender::new(&target, defaults::WEBHOOK_SECRET.as_bytes().to_vec());
    // tampered body, original signature
    let sig = steve_github::signature::sign(defaults::WEBHOOK_SECRET.as_bytes(), &body);
    let mut tampered = body.clone();
    tampered.extend_from_slice(b" ");
    let d = right
        .send_raw(event, tampered, "d-tampered".into(), Some(sig))
        .await
        .expect("send");
    assert_eq!((d.status, d.response.as_str()), (401, ""));
    // malformed / sha1 header
    for bad in ["", "sha1=abc", "sha256=zz"] {
        let d = right
            .send_raw(event, body.clone(), format!("d-{bad}"), Some(bad.into()))
            .await
            .expect("send");
        assert_eq!(d.status, 401, "{bad:?}");
    }
    // an App that is not ours
    let stranger = WebhookSender::with_target(
        &target,
        defaults::WEBHOOK_SECRET.as_bytes().to_vec(),
        4001,
        "integration",
        999,
    );
    let mut p2 = payload.clone();
    p2["installation"]["id"] = json!(1);
    assert_eq!(stranger.send(event, &p2).await.expect("send").status, 401);
    // no signature at all
    let res = reqwest::Client::new()
        .post(&target)
        .header("X-GitHub-Event", "pull_request")
        .header("X-GitHub-Delivery", "d-nosig")
        .body(body.clone())
        .send()
        .await
        .expect("post");
    assert_eq!(res.status().as_u16(), 401);
    // too big: 413 before anything else
    let router: Router = hooks::routes(h.gh.clone());
    let big = vec![b' '; hooks::BODY_LIMIT + 1];
    let sig = steve_github::signature::sign(defaults::WEBHOOK_SECRET.as_bytes(), &big);
    for declared in [true, false] {
        let mut req = Request::builder()
            .method("POST")
            .uri("/hooks/github")
            .header("X-GitHub-Event", "ping")
            .header("X-GitHub-Delivery", "d-big")
            .header("X-Hub-Signature-256", &sig);
        if declared {
            req = req.header(header::CONTENT_LENGTH, big.len());
        }
        let res = router
            .clone()
            .oneshot(req.body(Body::from(big.clone())).expect("req"))
            .await
            .expect("infallible");
        assert_eq!(res.status().as_u16(), 413, "declared: {declared}");
    }
    // a PAT hook route for a connection that is not a PAT
    let app_conn = q(&h, Inspect::ConnectionsId2, &[]);
    let pat_target = format!("{}/hooks/{}", h.hooks, app_conn.as_str().expect("id"));
    let d = WebhookSender::new(&pat_target, defaults::WEBHOOK_SECRET.as_bytes().to_vec())
        .send(event, &payload)
        .await
        .expect("send");
    assert_eq!(d.status, 401);

    h.gh.settle().await;
    assert_eq!(counts(&h), before, "no new rows anywhere");
    assert!(types(&h).is_empty());
}

/// Headers of an App delivery signed with `secret`.
fn app_headers(event: &str, delivery: &str, secret: &[u8], body: &[u8]) -> axum::http::HeaderMap {
    let mut h = axum::http::HeaderMap::new();
    let sig = steve_github::signature::sign(secret, body);
    for (k, v) in [
        ("X-GitHub-Event", event.to_string()),
        ("X-GitHub-Delivery", delivery.to_string()),
        (
            "X-GitHub-Hook-Installation-Target-Type",
            "integration".to_string(),
        ),
        (
            "X-GitHub-Hook-Installation-Target-ID",
            defaults::APP_ID.to_string(),
        ),
        ("X-Hub-Signature-256", sig),
    ] {
        h.insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).expect("name"),
            v.parse().expect("value"),
        );
    }
    h
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_signature_on_a_cold_cache_writes_nothing() {
    let (h, _app, repo) = ready().await;
    // A new day for the vault's use log, and a Hub that has not opened the secret yet.
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| Ok(Seed::ClearSecretUses.apply(c, &[])?))
        .expect("clear uses");
    let cold = GitHub::new(
        h.gh.connections().clone(),
        GitHubEnv {
            api_base: h.fake.url(),
            ..Default::default()
        },
        std::sync::Arc::new(steve_runtime::cache::Caches::new(Default::default())),
    );
    let (event, payload) = fixture("ping").expect("fixture");
    let body = serde_json::to_vec(&payload).expect("json");
    let before = counts(&h);
    let res = cold
        .receive_app(&app_headers(event, "d-cold-1", b"forged", &body), &body)
        .await;
    assert_eq!(res.status().as_u16(), 401);
    cold.settle().await;
    assert_eq!(counts(&h), before, "no new rows anywhere, cold cache");

    // The real secret: accepted, and now the use is logged (once).
    let ok = app_headers(
        event,
        "d-cold-2",
        defaults::WEBHOOK_SECRET.as_bytes(),
        &body,
    );
    assert_eq!(cold.receive_app(&ok, &body).await.status().as_u16(), 202);
    cold.settle().await;
    let uses = q(&h, Inspect::SecretUsesCount, &[]);
    assert_eq!(uses, json!(1));
    let ok = app_headers(
        event,
        "d-cold-3",
        defaults::WEBHOOK_SECRET.as_bytes(),
        &body,
    );
    assert_eq!(cold.receive_app(&ok, &body).await.status().as_u16(), 202);
    cold.settle().await;
    assert_eq!(q(&h, Inspect::SecretUsesCount2, &[]), json!(1));
    let _ = repo;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_redelivery_is_processed_once() {
    let (h, _app, repo) = ready().await;
    let d = h
        .fake
        .emit_fixture("pull_request.opened")
        .await
        .expect("emit");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
    let again = h.fake.redeliver(&d.id).await.expect("redeliver");
    assert_eq!(again.status, 200);
    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(1));
    assert_eq!(q(&h, Inspect::GhDeliveriesCount, &[&d.id]), json!(1));
    assert_eq!(
        q(&h, Inspect::GhDeliveriesStatusRepoIdWorkspaceId, &[&d.id]),
        json!(format!("ok|{repo}|{WS}"))
    );
    // PR 12 is by the App's bot: Steve opened it.
    assert_eq!(
        q(&h, Inspect::GhPrsOpenedByStateHeadRefChecksState, &[]),
        json!("steve|open|steve/st-12|none")
    );
    // The same change under a new delivery id is applied again but changes nothing.
    let before = h.notices().len();
    assert_eq!(emit(&h, "pull_request.opened").await, 202);
    // Activity subscribers see the new receipt, but the PR did not change.
    let received = h.fake.deliveries().last().expect("receipt").id.clone();
    assert_eq!(&h.notices()[before..], &[(WS.to_string(), received)]);
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(1));
    assert!(
        q(&h, Inspect::GhReposLastDelivery, &[&repo]).is_i64(),
        "last_delivery is set"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn webhook_and_poll_seeing_the_same_change_give_one_event() {
    let (h, app, repo) = ready().await;
    let n = h
        .fake
        .open_pr(
            REPO,
            "steve/st-5",
            "5555555555555555555555555555555555555555",
            "fix: five",
            "",
            "someone",
        )
        .expect("pr");
    let opened = pr_payload(&h, &app, n, "opened").await;
    assert_eq!(
        h.fake
            .emit("pull_request", &opened)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;

    // Merged on GitHub; the webhook arrives, then the poll sees the same.
    let conn = h.gh.conn(WS, &app).expect("conn");
    conn.put(
        &format!("/repos/{REPO}/pulls/{n}/merge"),
        &json!({"merge_method": "squash"}),
    )
    .await
    .expect("merge");
    let closed = pr_payload(&h, &app, n, "closed").await;
    assert_eq!(
        h.fake
            .emit("pull_request", &closed)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    let rep = h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    assert!(rep.applied >= 1, "{rep:?}");
    assert_eq!(types(&h), ["github.pr_merged"]);
    assert!(
        h.sink.duplicates().is_empty(),
        "not even a duplicate reached S1"
    );
    let (_, conn_id, ev) = &h.sink.events()[0];
    assert_eq!(conn_id, &app);
    assert_eq!(
        ev.thread_key.as_deref().map(|t| t.starts_with("pr:ghp_")),
        Some(true)
    );
    assert_eq!(ev.scope_ext_id.as_deref(), Some(REPO));
    assert_eq!(ev.summary, format!("{REPO} · PR #{n} 已合并：fix: five"));
    // A second poll: GitHub answers 304, nothing new.
    let rep = h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    assert!(rep.pulls_unchanged, "{rep:?}");

    // The other way round: the poll sees failing checks first, then the webhook arrives.
    let m = h
        .fake
        .open_pr(
            REPO,
            "steve/st-6",
            "6666666666666666666666666666666666666666",
            "fix: six",
            "",
            "someone",
        )
        .expect("pr");
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    h.sink.clear();
    let job = h.fake.set_check(
        REPO,
        "6666666666666666666666666666666666666666",
        "build",
        Some("failure"),
    );
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    assert_eq!(types(&h), ["github.check_failed"]);
    let ev = h.sink.events()[0].2.clone();
    assert_eq!(ev.summary, format!("{REPO} · PR #{m} 检查失败：build"));
    assert_eq!(ev.payload["failed"][0]["job_id"], json!(job));
    assert_eq!(
        ev.payload["head_sha"],
        json!("6666666666666666666666666666666666666666")
    );
    let run = conn
        .get_if_changed(
            &format!("/repos/{REPO}/commits/6666666666666666666666666666666666666666/check-runs"),
            None,
        )
        .await
        .expect("runs")
        .body["check_runs"][0]
        .clone();
    let payload = json!({"action": "completed", "check_run": run,
        "repository": {"id": defaults::REPO_ID}, "installation": {"id": defaults::INSTALLATION_ID}});
    assert_eq!(
        h.fake
            .emit("check_run", &payload)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    assert_eq!(types(&h), ["github.check_failed"], "still one");
    assert!(h.sink.duplicates().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn checks_state_and_signals_follow_the_spec() {
    let (h, _app, repo) = ready().await;
    // Live-head verification queries GitHub for open PR #12 before emitting check_failed.
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.next_number = 12;
        }
    });
    assert_eq!(
        h.fake.open_pr(
            REPO,
            "steve/st-12",
            PR_SHA,
            "fix: preserve return_to",
            "",
            "steve-test[bot]"
        ),
        Some(12)
    );
    h.fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.next_number = 14;
        }
    });
    assert_eq!(emit(&h, "pull_request.opened").await, 202);
    let state = |h: &H| q(h, Inspect::GhPrsChecksState, &[]);
    assert_eq!(state(&h), json!("none"));

    // A check run in progress: pending.
    h.fake.set_check(REPO, PR_SHA, "build", None);
    h.fake.set_check(REPO, PR_SHA, "e2e", None);
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    assert_eq!(state(&h), json!("pending"));
    // build fails while e2e still runs: failure, but no signal until everything is done.
    h.fake.set_check(REPO, PR_SHA, "build", Some("failure"));
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    assert_eq!(state(&h), json!("failure"));
    assert!(types(&h).is_empty(), "{:?}", types(&h));
    // The suite completes (webhook): the runs are fetched, one event with both failures.
    h.fake.set_check(REPO, PR_SHA, "e2e", Some("timed_out"));
    assert_eq!(emit(&h, "check_suite.completed.failure").await, 202);
    assert_eq!(types(&h), ["github.check_failed"]);
    let ev = h.sink.events()[0].2.clone();
    assert_eq!(ev.summary, format!("{REPO} · PR #12 检查失败：build、e2e"));
    assert_eq!(
        ev.group_key.as_deref(),
        Some(format!("repo:{repo}").as_str())
    );
    assert_eq!(ev.payload["number"], json!(12));
    assert_eq!(ev.payload["failed"].as_array().map(Vec::len), Some(2));
    // job ids of Actions checks are known
    assert_eq!(q(&h, Inspect::GhChecksCount, &[&PR_SHA]), json!(2));

    // Reruns pass: success, `check_passed` once.
    h.sink.clear();
    h.fake.set_check(REPO, PR_SHA, "build", Some("success"));
    h.fake.set_check(REPO, PR_SHA, "e2e", Some("skipped"));
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    assert_eq!(state(&h), json!("success"));
    assert_eq!(emit(&h, "check_suite.completed.success").await, 202);
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    assert_eq!(types(&h), ["github.check_passed"]);
    assert_eq!(h.sink.events()[0].2.summary, "PR #12 检查通过");

    // A legacy status that fails: failure again.
    h.sink.clear();
    let status = json!({"sha": PR_SHA, "context": "ci/legacy", "state": "error", "target_url": "https://ci.example/1",
        "description": "boom", "branches": [], "repository": {"id": defaults::REPO_ID},
        "installation": {"id": defaults::INSTALLATION_ID}, "updated_at": "2026-11-01T00:00:00Z"});
    assert_eq!(
        h.fake.emit("status", &status).await.expect("emit").status,
        202
    );
    h.gh.settle().await;
    assert_eq!(state(&h), json!("failure"));
    assert_eq!(
        q(&h, Inspect::GhChecksKindStatusConclusion, &[]),
        json!("status|completed|failure")
    );
    assert_eq!(types(&h), ["github.check_failed"]);

    // A new head: `checks_state` is that commit's.
    assert_eq!(emit(&h, "pull_request.synchronize").await, 202);
    assert_eq!(
        q(&h, Inspect::GhPrsHeadShaChecksState, &[]),
        json!("b2c3d4e5f60718293a4b5c6d7e8f901234567890|none")
    );

    // Failing checks on the default branch without a PR: a branch signal.
    h.sink.clear();
    let main = defaults::BASE_SHA;
    h.fake.set_check(REPO, main, "build", Some("failure"));
    let (_, mut suite) = fixture("check_suite.completed.failure").expect("fixture");
    suite["check_suite"]["head_sha"] = json!(main);
    suite["check_suite"]["head_branch"] = json!("main");
    suite["check_suite"]["pull_requests"] = json!([]);
    assert_eq!(
        h.fake
            .emit("check_suite", &suite)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    assert_eq!(types(&h), ["github.check_failed"]);
    let ev = h.sink.events()[0].2.clone();
    assert_eq!(ev.summary, format!("{REPO} · main 检查失败：build"));
    assert_eq!(ev.thread_key, Some(format!("branch:{repo}:main")));
}

#[tokio::test(flavor = "multi_thread")]
async fn reviews_comments_issues_and_merges() {
    let (h, _app, repo) = ready().await;
    assert_eq!(emit(&h, "pull_request.opened").await, 202);
    // lee-test (my PAT account) is asked to review.
    assert_eq!(emit(&h, "pull_request.review_requested").await, 202);
    assert_eq!(types(&h), ["github.review_requested"]);
    assert_eq!(
        h.sink.events()[0].2.summary,
        "steve-test[bot] 请你评审 PR #12：fix: preserve return_to"
    );
    assert_eq!(q(&h, Inspect::GhPrsReviewState, &[]), json!("requested"));
    // Approved on a PR Steve opened.
    assert_eq!(emit(&h, "pull_request_review.submitted").await, 202);
    assert_eq!(q(&h, Inspect::GhPrsReviewState, &[]), json!("approved"));
    assert_eq!(types(&h)[1], "github.review");
    assert_eq!(h.sink.events()[1].2.summary, "lee-test 批准了 PR #12");
    // A comment on a PR not linked to an item: no signal.
    assert_eq!(emit(&h, "issue_comment.created").await, 202);
    assert_eq!(types(&h).len(), 2);
    // Once linked (G3 writes item_id), comments become signals.
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            Seed::UpdateGhPrsItemId.apply(tx, &[])?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("link");
    assert_eq!(emit(&h, "issue_comment.created").await, 202);
    assert_eq!(types(&h)[2], "github.pr_comment");
    assert!(
        h.sink.events()[2]
            .2
            .summary
            .starts_with("lee-test 评论了 PR #12：")
    );

    // Issues: the fixture's issue is older than the link — stored, no signal; a new one signals.
    assert_eq!(emit(&h, "issues.opened").await, 202);
    assert_eq!(q(&h, Inspect::GhIssuesCount, &[]), json!(1));
    assert_eq!(types(&h).len(), 3);
    let (_, mut issue) = fixture("issues.opened").expect("fixture");
    let now = chrono::Utc::now() + chrono::Duration::minutes(1);
    issue["issue"]["number"] = json!(40);
    issue["issue"]["id"] = json!(9040);
    issue["issue"]["created_at"] = json!(now.to_rfc3339());
    issue["issue"]["updated_at"] = json!(now.to_rfc3339());
    issue["issue"]["title"] = json!("登录后跳回首页");
    assert_eq!(
        h.fake.emit("issues", &issue).await.expect("emit").status,
        202
    );
    h.gh.settle().await;
    assert_eq!(types(&h)[3], "github.issue_opened");
    assert_eq!(
        h.sink.events()[3].2.summary,
        format!("{REPO} · #40 登录后跳回首页")
    );

    // Merged.
    assert_eq!(emit(&h, "pull_request.closed.merged").await, 202);
    assert_eq!(q(&h, Inspect::GhPrsState, &[]), json!("merged"));
    assert_eq!(types(&h)[4], "github.pr_merged");
    assert_eq!(h.sink.events()[4].2.payload["item_id"], json!("ST-12"));
    assert!(
        h.env
            .take_events()
            .iter()
            .any(|e| matches!(e, steve_types::BusEvent::Domain(steve_types::DomainEvent::Work(steve_types::WorkEvent::Item { id, .. })) if id.as_str() == "ST-12")),
        "the linked item's detail refreshes"
    );

    // REST views.
    let me = caller(WS, ME);
    let (s, prs) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/prs?repo={repo}&state=all"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{prs}");
    assert_eq!(prs[0]["number"], json!(12));
    assert_eq!(prs[0]["state"], json!("merged"));
    assert_eq!(prs[0]["opened_by"], json!("steve"));
    assert_eq!(prs[0]["item"], Value::Null, "ST-12 is not a real item here");
    let (_, open) = call(&h.api, Some(&me), "GET", "/github/prs", None).await;
    assert_eq!(open, json!([]));
    let (s, issues) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/issues?repo={repo}&state=open"),
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(issues.as_array().map(Vec::len), Some(2));
    let (s, ds) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/deliveries?repo={repo}&limit=3"),
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(ds.as_array().map(Vec::len), Some(3));
    assert_eq!(ds[0]["event"], json!("pull_request"));
    assert_eq!(ds[0]["status"], json!("ok"));
    let (s, _) = call(
        &h.api,
        Some(&me),
        "GET",
        "/github/deliveries?limit=101",
        None,
    )
    .await;
    assert_eq!(s, 400);
    // another workspace sees nothing of it
    let other = caller(WS2, ME);
    let (s, e) = call(
        &h.api,
        Some(&other),
        "GET",
        &format!("/github/prs?repo={repo}"),
        None,
    )
    .await;
    assert_eq!((s, &e["error"]), (404, &json!("没有这个仓库")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repo_removed_from_the_installation_is_disabled() {
    let (h, app, repo) = ready().await;
    h.fake
        .remove_from_installation(defaults::INSTALLATION_ID, REPO);
    assert_eq!(emit(&h, "installation_repositories.removed").await, 202);
    assert_eq!(q(&h, Inspect::GhReposEnabled, &[&repo]), json!(0));
    let me = caller(WS, ME);
    let (_, all) = call(&h.api, Some(&me), "GET", "/github", None).await;
    let r = &all["repos"][0];
    assert_eq!(r["enabled"], json!(false));
    assert_eq!(r["healthy"], json!(false));
    assert_eq!(r["problem"], json!("GitHub App 不再能访问这个仓库"));
    assert!(h.notices().iter().any(|(w, id)| w == WS && id == &repo));
    // Later deliveries for it are recorded as ignored.
    let d = h
        .fake
        .emit_fixture("pull_request.opened")
        .await
        .expect("emit");
    h.gh.settle().await;
    assert_eq!(
        q(&h, Inspect::GhDeliveriesStatusError, &[&d.id]),
        json!("ignored|这个仓库已停用")
    );
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(0));
    // The list of linkable repos no longer has it.
    let (_, avail) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/available?connection={app}"),
        None,
    )
    .await;
    assert_eq!(avail, json!([]));
    // An unknown installation is ignored.
    let (_, mut p) = fixture("pull_request.opened").expect("fixture");
    p["installation"]["id"] = json!(777);
    let d = h.fake.emit("pull_request", &p).await.expect("emit");
    h.gh.settle().await;
    assert_eq!(
        q(&h, Inspect::GhDeliveriesStatus, &[&d.id]),
        json!("ignored")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_endpoints() {
    let h = setup().await;
    let app = install(&h).await;
    let me = caller(WS, ME);
    // a git project whose origin is the repo: suggested
    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().to_string_lossy().to_string();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&path)
            .args(args)
            .output()
            .expect("git");
        assert!(ok.status.success());
    };
    git(&["init", "-q"]);
    git(&[
        "remote",
        "add",
        "origin",
        "git@github.com:steve-test/demo.git",
    ]);
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            Seed::InsertProjects.apply(tx, &[&&path])?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("projects");
    let (s, all) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{all}");
    assert_eq!(all["apps"][0]["slug"], json!(defaults::APP_SLUG));
    assert_eq!(all["connections"][0]["kind"], json!("app"));
    assert_eq!(all["connections"][0]["account"], json!("steve-test[bot]"));
    assert_eq!(
        all["suggestions"],
        json!([{"project_id": "prj_demo", "full_name": REPO, "gh_id": defaults::REPO_ID, "connection_id": app}])
    );
    let (s, avail) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/available?connection={app}"),
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        avail,
        json!([{"gh_id": defaults::REPO_ID, "full_name": REPO, "private": true, "linked": false}])
    );
    let (s, _) = call(
        &h.api,
        Some(&caller(WS2, ME)),
        "GET",
        &format!("/github/available?connection={app}"),
        None,
    )
    .await;
    assert_eq!(s, 404);

    // link with the project
    let r = link(&h, &app, defaults::REPO_ID, Some("prj_demo")).await;
    let id = r["id"].as_str().expect("id").to_string();
    assert_eq!(r["project"], json!({"id": "prj_demo", "name": "Demo"}));
    assert_eq!(r["ingest"], json!("app"));
    assert_eq!(r["connection"]["kind"], json!("app"));
    assert_eq!(r["settings"]["merge_method"], json!("squash"));
    // twice → 409; a second repo on the same project → 409; unknown repo → 404
    let (s, e) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({"connection_id": app, "gh_id": defaults::REPO_ID})),
    )
    .await;
    assert_eq!((s, &e["error"]), (409, &json!("这个仓库已经关联过了")));
    let other = h.fake.add_repo("steve-test/other", false, "main");
    h.fake.add_installation(
        defaults::INSTALLATION_ID,
        defaults::ORG,
        "Organization",
        &[REPO, "steve-test/other"],
    );
    let (s, e) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({"connection_id": app, "gh_id": other, "project_id": "prj_demo"})),
    )
    .await;
    assert_eq!(
        (s, &e["error"]),
        (409, &json!(format!("这个项目已经关联了 {REPO}")))
    );
    let (s, e) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({"connection_id": app, "gh_id": 424242})),
    )
    .await;
    assert_eq!((s, &e["error"]), (404, &json!("没有这个仓库")));
    let (_, all) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(all["suggestions"], json!([]));

    // settings
    let (s, e) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{id}"),
        Some(&json!({"settings": {"merge_method": "later"}})),
    )
    .await;
    assert_eq!(
        (s, &e["error"]),
        (400, &json!("参数不对：settings.merge_method"))
    );
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{id}"),
        Some(&json!({"settings": {"merge_method": "rebase"}, "project_id": null})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["settings"]["merge_method"], json!("rebase"));
    assert_eq!(v["project"], Value::Null);
    assert_eq!(v["revision"], json!(2));
    assert_eq!(q(&h, Inspect::RevisionsCount, &[&id]), json!(1));
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{id}"),
        Some(&json!({"settings": {"merge_method": "rebase"}})),
    )
    .await;
    assert_eq!(
        (s, &v["revision"]),
        (200, &json!(2)),
        "no change, no revision"
    );
    let (s, _) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{id}"),
        Some(&json!({"project_id": "prj_nope"})),
    )
    .await;
    assert_eq!(s, 404);
    let (s, _) = call(
        &h.api,
        Some(&caller(WS2, ME)),
        "PATCH",
        &format!("/github/repos/{id}"),
        Some(&json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, 404);

    // sync now
    h.fake.open_pr(
        REPO,
        "feature/x",
        "7777777777777777777777777777777777777777",
        "feat: x",
        "",
        "someone",
    );
    let (s, _) = call(
        &h.api,
        Some(&me),
        "POST",
        &format!("/github/repos/{id}/sync"),
        None,
    )
    .await;
    assert_eq!(s, 202);
    h.gh.settle().await;
    assert_eq!(
        q(&h, Inspect::GhPrsTitleOpenedBy, &[]),
        json!("feat: x|other")
    );

    // unlink: rows go
    let (s, v) = call(
        &h.api,
        Some(&me),
        "DELETE",
        &format!("/github/repos/{id}"),
        None,
    )
    .await;
    assert_eq!((s, v), (200, json!({"ok": true})));
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(0));
    assert_eq!(q(&h, Inspect::GhReposCount, &[]), json!(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn pat_repos_get_a_hook_or_are_polled() {
    let h = setup().await;
    let con = pat(&h).await;
    let r = link(&h, &con, defaults::REPO_ID, None).await;
    let id = r["id"].as_str().expect("id").to_string();
    assert_eq!(r["ingest"], json!("repo_hook"));
    assert_eq!(r["connection"]["kind"], json!("pat"));
    let hooks = h.fake.hooks(REPO);
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0].url, format!("{ORIGIN}/hooks/{con}"));
    assert_eq!(hooks[0].content_type, "json");
    assert!(hooks[0].events.iter().any(|e| e == "check_suite"));
    assert_eq!(hooks[0].secret.len(), 64);
    // The secret is in the vault, not in the row.
    let state = q(&h, Inspect::GhReposPollState, &[&id]);
    assert!(!state.as_str().expect("state").contains(&hooks[0].secret));

    // A delivery on the connection's route, signed with the hook's secret.
    let target = format!("{}/hooks/{con}", h.hooks);
    let sender = WebhookSender::with_target(
        &target,
        hooks[0].secret.as_bytes().to_vec(),
        hooks[0].id,
        "repository",
        defaults::REPO_ID,
    );
    let (event, mut payload) = fixture("pull_request.opened").expect("fixture");
    payload.as_object_mut().expect("obj").remove("installation");
    let d = sender.send(event, &payload).await.expect("send");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(1));
    // The App's secret does not open the PAT route.
    let wrong = WebhookSender::with_target(
        &target,
        defaults::WEBHOOK_SECRET.as_bytes().to_vec(),
        1,
        "repository",
        defaults::REPO_ID,
    );
    assert_eq!(wrong.send(event, &payload).await.expect("send").status, 401);

    // Unlink removes the hook.
    let me = caller(WS, ME);
    let (s, _) = call(
        &h.api,
        Some(&me),
        "DELETE",
        &format!("/github/repos/{id}"),
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert!(h.fake.hooks(REPO).is_empty());

    // Without permission to create hooks: polling.
    h.fake.set_hooks_allowed(REPO, false);
    let r = link(&h, &con, defaults::REPO_ID, None).await;
    assert_eq!(r["ingest"], json!("poll"));
    let id = r["id"].as_str().expect("id").to_string();
    let due =
        h.gh.poll_is_due(&id, h.env.clock.now() + steve_github::poll::POLL_EVERY_MS)
            .expect("due");
    assert!(due, "poll repos are polled every 2 minutes");
}

#[tokio::test(flavor = "multi_thread")]
async fn app_repos_are_polled_when_webhooks_go_quiet() {
    let (h, _app, repo) = ready().await;
    let is_due = |h: &H, at: i64| h.gh.poll_is_due(&repo, at).expect("due");
    let now = h.env.clock.now() + steve_github::poll::POLL_EVERY_MS;
    assert!(!is_due(&h, now), "no linked PR: webhooks only");
    assert_eq!(emit(&h, "pull_request.opened").await, 202);
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            Seed::UpdateGhPrsItemId2.apply(tx, &[])?;
            Ok::<_, steve_store::StoreError>(())
        })
        .expect("link");
    assert!(!is_due(&h, now), "a fresh delivery");
    assert!(
        is_due(&h, now + steve_github::poll::STALE_MS + 1),
        "6 hours without deliveries"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deliveries_are_rate_limited_per_connection() {
    let (h, _app, _repo) = ready().await;
    let mut last = 0;
    for _ in 0..hooks::RATE_PER_MINUTE {
        last = h
            .fake
            .emit_fixture("issue_comment.created")
            .await
            .expect("emit")
            .status;
        assert_eq!(last, 202);
    }
    let d = h
        .fake
        .emit_fixture("issue_comment.created")
        .await
        .expect("emit");
    assert_eq!((last, d.status), (202, 429));
    h.gh.settle().await;
}

/// The secret of a cold cache is read from the vault without logging; only a delivery that
/// verifies writes the vault's use row (and fills the cache), so a forged one writes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_secret_cache_logs_the_vault_use_only_after_the_signature_verifies() {
    let (h, _app, _repo) = ready().await;
    h.gh.settle().await;
    // a second GitHub on the same connections: nothing cached
    let cold = GitHub::new(
        h.gh.connections().clone(),
        h.gh.env().clone(),
        std::sync::Arc::new(steve_runtime::cache::Caches::new(Default::default())),
    );
    cold.set_event_sink(h.sink.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let root: Router = hooks::routes(cold.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, root).await;
    });
    let target = format!("http://{addr}/hooks/github");
    let uses = |h: &H| counts(h).get("secret_uses").copied().unwrap_or(0);
    // nothing logged today yet for the App's webhook secret
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| Ok(Seed::ClearSecretUses.apply(c, &[])?))
        .expect("clear");

    let (event, payload) = fixture("pull_request.opened").expect("fixture");
    let forged = WebhookSender::new(&target, b"not the secret".to_vec());
    for _ in 0..3 {
        let d = forged.send(event, &payload).await.expect("send");
        assert_eq!(d.status, 401);
    }
    assert_eq!(uses(&h), 0, "a forged delivery logs no vault use");

    let right = WebhookSender::new(&target, defaults::WEBHOOK_SECRET.as_bytes().to_vec());
    assert_eq!(
        right
            .send(
                "ping",
                &json!({"zen": "x", "hook_id": 1, "installation": payload["installation"].clone()})
            )
            .await
            .expect("send")
            .status,
        202
    );
    assert_eq!(uses(&h), 1, "the first verified delivery logs the use");
    assert_eq!(
        right
            .send(
                "ping",
                &json!({"zen": "y", "hook_id": 1, "installation": payload["installation"].clone()})
            )
            .await
            .expect("send")
            .status,
        202
    );
    assert_eq!(uses(&h), 1, "cached from then on");
}

/// Y1: a delivery accepted (202, the row `received` with its source and payload committed) but not
/// processed before a restart is processed by the recovery, once; the payload is dropped after.
#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_delivery_a_restart_interrupted_is_processed_by_the_recovery() {
    let (h, app, _repo) = ready().await;
    // the PR exists on GitHub; its delivery was accepted, not processed
    let n = h
        .fake
        .open_pr(
            REPO,
            "steve/st-6",
            "6666666666666666666666666666666666666666",
            "fix: six",
            "",
            "someone",
        )
        .expect("pr");
    let payload = pr_payload(&h, &app, n, "opened").await;
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(0));
    // what `accept` committed before the worker got to it
    let row = steve_store::github::DeliveryRow {
        delivery_id: "d-interrupted".into(),
        workspace_id: Some(WS.into()),
        repo_id: None,
        event: "pull_request".into(),
        action: Some("opened".into()),
        status: steve_store::github::RECEIVED.into(),
        error: None,
        received: steve_store::now(),
    };
    let source = serde_json::to_string(&steve_github::sync::Source::App {
        ws: WS.into(),
        app_id: Some(defaults::APP_ID as i64),
    })
    .unwrap();
    h.env
        .store()
        .write(|w| {
            steve_store::github::Deliveries::new(w)
                .insert_delivery(&row, &source, &payload.to_string())
                .map_err(steve_modules::ApiError::from)
        })
        .expect("insert");
    // GitHub redelivers it meanwhile: known, 200, not processed on the request
    assert_eq!(h.gh.recover_deliveries(), 1);
    assert_eq!(h.gh.recover_deliveries(), 0, "queued once");
    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(1));
    assert_eq!(
        q(&h, Inspect::GhDeliveryInputsStatusCount, &[]),
        json!("ok|0")
    );
    assert_eq!(h.gh.recover_deliveries(), 0, "processed: nothing left");
}

/// A delivery still `received` is not pruned with the old ones.
#[tokio::test(flavor = "multi_thread")]
async fn an_unprocessed_delivery_outlives_the_retention() {
    let (h, _app, _repo) = ready().await;
    let row = steve_store::github::DeliveryRow {
        delivery_id: "d-old".into(),
        workspace_id: Some(WS.into()),
        repo_id: None,
        event: "ping".into(),
        action: None,
        status: steve_store::github::RECEIVED.into(),
        error: None,
        received: 1,
    };
    h.env
        .store()
        .write(|w| {
            steve_store::github::Deliveries::new(w)
                .insert_delivery(&row, "{\"app\":{\"ws\":\"default\"}}", "{}")
                .map_err(steve_modules::ApiError::from)
        })
        .expect("insert");
    h.gh.prune_deliveries();
    assert_eq!(q(&h, Inspect::GhDeliveriesCount2, &[]), json!(1));
}

/// Y1: a signal follows a committed state change through the outbox: processed but not yet
/// delivered when the Hub stops, a later dispatcher (the restarted Hub) delivers it. Before, it went
/// out in memory after the commit, and processing the change again finds nothing left to signal.
#[tokio::test(flavor = "multi_thread")]
async fn a_signal_is_delivered_after_a_restart_between_its_commit_and_its_delivery() {
    let (h, _app, repo) = ready().await;
    let sha = "7777777777777777777777777777777777777777";
    h.fake
        .open_pr(REPO, "steve/st-7", sha, "fix: seven", "", "someone")
        .expect("pr");
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    h.sink.clear();
    h.fake.set_check(REPO, sha, "build", Some("failure"));
    h.gh.poll_repo(&repo).await.expect("poll"); // committed; the Hub "stops" before delivering
    assert!(types(&h).is_empty(), "nothing delivered yet");
    h.gh.poll_repo(&repo).await.expect("poll"); // seen again: no change, no second signal
    let restarted = Arc::new(steve_store::outbox::Dispatcher::new(vec![
        h.gh.outbox_consumer(),
    ]));
    let store = h.env.store().clone();
    let d = restarted.clone();
    tokio::task::spawn_blocking(move || {
        d.register(&store).unwrap();
        d.pump(&store, steve_store::now()).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(types(&h), ["github.check_failed"]);
}

/// A delivery processed late (the recovery, a retry) carries an older view than the one stored
/// meanwhile: it changes nothing. GitHub's `updated_at` orders them.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_view_processed_late_does_not_undo_a_newer_one() {
    let (h, app, _repo) = ready().await;
    let n = h
        .fake
        .open_pr(
            REPO,
            "steve/st-8",
            "8888888888888888888888888888888888888888",
            "fix: eight",
            "",
            "someone",
        )
        .expect("pr");
    let mut opened = pr_payload(&h, &app, n, "opened").await;
    opened["pull_request"]["updated_at"] = json!("2026-01-01T00:00:00Z");
    let mut closed = opened.clone();
    closed["action"] = json!("closed");
    closed["pull_request"]["state"] = json!("closed");
    closed["pull_request"]["updated_at"] = json!("2026-01-02T00:00:00Z");
    // the opened delivery was accepted first but not processed before a restart ...
    let row = steve_store::github::DeliveryRow {
        delivery_id: "d-late".into(),
        workspace_id: Some(WS.into()),
        repo_id: None,
        event: "pull_request".into(),
        action: Some("opened".into()),
        status: steve_store::github::RECEIVED.into(),
        error: None,
        received: 1,
    };
    let source = serde_json::to_string(&steve_github::sync::Source::App {
        ws: WS.into(),
        app_id: Some(defaults::APP_ID as i64),
    })
    .unwrap();
    h.env
        .store()
        .write(|w| {
            steve_store::github::Deliveries::new(w)
                .insert_delivery(&row, &source, &opened.to_string())
                .map_err(steve_modules::ApiError::from)
        })
        .expect("insert");
    // ... the closed one came after and was processed at once
    assert_eq!(
        h.fake
            .emit("pull_request", &closed)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    assert_eq!(h.gh.recover_deliveries(), 1);
    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhPrsState2, &[&(n as i64)]), json!("closed"));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus2, &[]), json!("ok"));
}

/// Y1: a processing that fails (here the store refuses) keeps the delivery `received` with its
/// input; the recovery tries it again after the back-off and it goes through.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_processing_is_tried_again() {
    let (h, _app, _repo) = ready().await;
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| {
            Seed::FailPrWrites.apply(c, &[])?;
            Ok(())
        })
        .unwrap();
    let d = h
        .fake
        .emit_fixture("pull_request.opened")
        .await
        .expect("emit");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
    assert_eq!(
        q(&h, Inspect::GhDeliveriesDStatusIAttempts, &[&d.id]),
        json!("received|1")
    );
    assert_eq!(h.gh.recover_deliveries(), 0, "backing off");
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| {
            Seed::AllowPrWrites.apply(c, &[])?;
            Ok(())
        })
        .unwrap();
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    assert_eq!(h.gh.recover_deliveries(), 1);
    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(1));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));
}

/// Panics on every notice: a processing that crashes after its commit.
/// A processing that panics counts as a failed attempt: still `received`, attempts up by one and
/// backing off, so the recovery doesn't queue it again on every tick (it would panic each time and
/// never reach `failed`).
#[tokio::test(flavor = "multi_thread")]
async fn a_panicking_processing_counts_as_a_failed_attempt() {
    let armed = Arc::new(AtomicBool::new(false));
    let panic_on_publish = armed.clone();
    let h = setup_observing(move |e| {
        if e.wire_type() == "gh" && panic_on_publish.swap(false, Ordering::SeqCst) {
            panic!("test publisher panic");
        }
    })
    .await;
    let (h, _app, _repo) = installed(h).await;
    armed.store(true, Ordering::SeqCst);
    let d = h
        .fake
        .emit_fixture("pull_request.opened")
        .await
        .expect("emit");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
    assert_eq!(
        q(&h, Inspect::GhDeliveriesDStatusIAttemptsDError, &[&d.id]),
        json!("received|1|处理时崩溃")
    );
    assert_eq!(
        h.gh.recover_deliveries(),
        0,
        "backing off, not queued again at once"
    );
}

/// Concurrent or back-to-back `recover_deliveries` calls while the worker finishes accepted
/// deliveries never count or enqueue an already-claimed or already-finished delivery twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recover_deliveries_racing_with_worker_completion_queues_each_once() {
    let (h, app, _repo) = ready().await;
    let total = 40usize;
    let source = serde_json::to_string(&steve_github::sync::Source::App {
        ws: WS.into(),
        app_id: Some(defaults::APP_ID as i64),
    })
    .unwrap();
    for idx in 0..total {
        let n = h
            .fake
            .open_pr(
                REPO,
                &format!("steve/race-{idx}"),
                &format!("{idx:040x}"),
                &format!("fix: race {idx}"),
                "",
                "someone",
            )
            .expect("pr");
        let payload = pr_payload(&h, &app, n, "opened").await;
        let row = steve_store::github::DeliveryRow {
            delivery_id: format!("d-race-{idx}"),
            workspace_id: Some(WS.into()),
            repo_id: None,
            event: "pull_request".into(),
            action: Some("opened".into()),
            status: steve_store::github::RECEIVED.into(),
            error: None,
            received: steve_store::now(),
        };
        h.env
            .store()
            .write(|w| {
                steve_store::github::Deliveries::new(w)
                    .insert_delivery(&row, &source, &payload.to_string())
                    .map_err(steve_modules::ApiError::from)
            })
            .expect("insert");
    }
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let gh = h.gh.clone();
        let done = done.clone();
        handles.push(tokio::task::spawn_blocking(move || {
            let mut n = 0usize;
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                n += gh.recover_deliveries();
            }
            n += gh.recover_deliveries();
            n
        }));
    }
    let mut queued = h.gh.recover_deliveries();
    h.gh.settle().await;
    done.store(true, std::sync::atomic::Ordering::Release);
    for handle in handles {
        queued += handle.await.unwrap();
    }
    h.gh.settle().await;
    assert_eq!(
        queued, total,
        "every accepted delivery is queued at most once"
    );
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(total as i64));
}

fn cursor_prs(h: &H, count: usize) {
    for i in 0..count {
        h.fake
            .open_pr(
                REPO,
                &format!("cursor-{i}"),
                PR_SHA,
                &format!("Cursor {i}"),
                "",
                "someone",
            )
            .unwrap();
    }
    h.fake.with(|w| {
        for (i, pr) in w.pulls.iter_mut().enumerate() {
            pr.state = "closed".into(); // keep this test about pulls, without check polling
            pr.updated = 1_800_000_000 + i as i64;
        }
    });
}

fn poll_state(h: &H, repo: &str) -> Value {
    serde_json::from_str(q(h, Inspect::GhReposPollState, &[&repo]).as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn poll_follows_all_pages_of_120_updates_and_replays_no_deliveries() {
    let (h, _, repo) = ready().await;
    cursor_prs(&h, 120);
    assert_eq!(h.gh.poll_repo(&repo).await.unwrap().applied, 120);
    h.fake.with(|w| {
        for pr in &mut w.pulls {
            pr.updated += 86_400;
            pr.head_sha = format!("updated-{}", pr.number);
        }
    });
    h.fake.clear_calls();
    let r = h.gh.poll_repo(&repo).await.unwrap();
    assert_eq!((r.applied, r.seen), (120, 0));
    let calls = h.fake.calls_to("GET", &format!("/repos/{REPO}/pulls"));
    assert_eq!(calls.len(), 3);
    assert!(calls[0].if_none_match.is_some());
    assert!(calls[1..].iter().all(|c| c.if_none_match.is_none()));
    assert_eq!(q(&h, Inspect::GhPrsCount2, &[&repo]), json!(120));
    assert_eq!(q(&h, Inspect::GhDeliveriesCount3, &[&repo]), json!(240));
    assert!(h.gh.poll_repo(&repo).await.unwrap().pulls_unchanged);
    // A pre-fix installation has an ETag but no watermark: it must scan older pages once.
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| {
            Seed::UpdateGhReposPollState
                .apply(c, &[&&repo])
                .map_err(Into::into)
        })
        .unwrap();
    h.fake.clear_calls();
    let r = h.gh.poll_repo(&repo).await.unwrap();
    assert_eq!((r.applied, r.seen), (0, 120));
    assert!(
        h.fake.calls_to("GET", &format!("/repos/{REPO}/pulls"))[0]
            .if_none_match
            .is_none()
    );
}

#[tokio::test]
async fn poll_page_budget_persists_and_continues_without_a_first_page_304() {
    let (h, _, repo) = ready().await;
    cursor_prs(&h, 520);
    let r = h.gh.poll_repo(&repo).await.unwrap();
    assert_eq!(r.applied, 500);
    assert!(r.pulls_deferred);
    assert!(
        poll_state(&h, &repo)["pulls_scan"]["next"]
            .as_str()
            .unwrap()
            .contains("page=11")
    );
    assert_eq!(
        poll_state(&h, &repo)["pulls_since"].as_i64().unwrap_or(0),
        0
    );
    h.fake.clear_calls();
    let r = h.gh.poll_repo(&repo).await.unwrap();
    assert_eq!((r.applied, r.seen), (20, 0));
    assert!(!r.pulls_deferred);
    let calls = h.fake.calls_to("GET", &format!("/repos/{REPO}/pulls"));
    assert_eq!(calls.len(), 1);
    assert!(calls[0].query.contains("page=11"));
    assert!(calls[0].if_none_match.is_none());
    assert!(poll_state(&h, &repo)["pulls_scan"].is_null());
    assert_eq!(q(&h, Inspect::GhPrsCount2, &[&repo]), json!(520));
    assert!(h.gh.poll_repo(&repo).await.unwrap().pulls_unchanged);
}

#[tokio::test]
async fn poll_same_second_boundary_is_inclusive_across_pages() {
    let (h, _, repo) = ready().await;
    cursor_prs(&h, 120);
    h.fake.with(|w| {
        for pr in &mut w.pulls {
            pr.updated = 1_800_000_000;
        }
    });
    assert_eq!(h.gh.poll_repo(&repo).await.unwrap().applied, 120);
    // Same timestamp, different head: page one changes so the inclusive watermark must cover
    // the other two pages too, even though every timestamp equals the previous watermark.
    h.fake.with(|w| {
        for pr in &mut w.pulls {
            pr.head_sha = "new-head".into();
        }
    });
    assert_eq!(h.gh.poll_repo(&repo).await.unwrap().applied, 120);
}

#[tokio::test]
async fn failed_poll_replays_durable_half_without_duplicate_effects() {
    let (h, _, repo) = ready().await;
    cursor_prs(&h, 120);
    let before = poll_state(&h, &repo);
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| Seed::FailPollMidway.apply(c, &[]))
        .unwrap();
    assert!(h.gh.poll_repo(&repo).await.is_err());
    let after = poll_state(&h, &repo);
    for key in [
        "last_poll",
        "pulls_scan",
        "pulls_since",
        "pulls_etag",
        "last_issues_poll",
        "issues_since",
    ] {
        assert_eq!(
            after.get(key),
            before.get(key),
            "no cursor or ETag ({key}) committed after failure"
        );
    }
    assert_eq!(after["consecutive_failures"], json!(1));
    assert!(
        after["next_retry_at"].as_i64().unwrap_or(0) > h.env.clock.now(),
        "failure records retry backoff: {after}"
    );
    assert_eq!(q(&h, Inspect::GhPrsCount2, &[&repo]), json!(60));
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| Seed::AllowPollWrites.apply(c, &[]))
        .unwrap();
    let r = h.gh.poll_repo(&repo).await.unwrap();
    assert_eq!((r.applied, r.seen), (60, 60));
    assert_eq!(q(&h, Inspect::GhDeliveriesCount3, &[&repo]), json!(120));
    assert_eq!(q(&h, Inspect::GhPrsCount2, &[&repo]), json!(120));
    assert!(h.sink.duplicates().is_empty());
    let recovered = poll_state(&h, &repo);
    assert!(recovered.get("consecutive_failures").is_none());
    assert!(recovered.get("next_retry_at").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_poll_failures_back_off_exponentially_and_reset_on_success() {
    let h = setup().await;
    let con = pat(&h).await;
    h.fake.set_hooks_allowed(REPO, false);
    let linked = link(&h, &con, defaults::REPO_ID, None).await;
    assert_eq!(linked["ingest"], json!("poll"));
    let repo = linked["id"].as_str().expect("repo id").to_string();
    let t0 = h.env.clock.now() + steve_github::poll::POLL_EVERY_MS;
    h.env.clock.set(t0);
    assert!(
        h.gh.poll_is_due(&repo, t0).unwrap(),
        "poll repo is due once POLL_EVERY_MS has elapsed"
    );
    // Inject a persistent failure on delivery writes so poll_due fails cleanly.
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| Seed::FailPollMidway.apply(c, &[]))
        .unwrap();
    cursor_prs(&h, 120);

    // 1st failure: backs off by POLL_FAIL_BACKOFF_BASE_MS (30s).
    assert_eq!(h.gh.poll_due().await, 1);
    let st1 = poll_state(&h, &repo);
    assert_eq!(st1["consecutive_failures"], json!(1));
    let retry1 = st1["next_retry_at"].as_i64().unwrap();
    assert_eq!(retry1, t0 + steve_github::poll::POLL_FAIL_BACKOFF_BASE_MS);
    assert!(
        !h.gh.poll_is_due(&repo, retry1 - 1).unwrap(),
        "must not immediately re-poll before retry1"
    );
    assert!(h.gh.poll_is_due(&repo, retry1).unwrap());

    // Advance clock to retry1 and fail again: backoff doubles (60s).
    h.env.clock.set(retry1);
    assert_eq!(h.gh.poll_due().await, 1);
    let st2 = poll_state(&h, &repo);
    assert_eq!(st2["consecutive_failures"], json!(2));
    let retry2 = st2["next_retry_at"].as_i64().unwrap();
    assert_eq!(
        retry2,
        retry1 + steve_github::poll::POLL_FAIL_BACKOFF_BASE_MS * 2
    );
    assert!(!h.gh.poll_is_due(&repo, retry2 - 1).unwrap());

    // Cap check: high failure count never exceeds POLL_FAIL_BACKOFF_MAX_MS.
    assert_eq!(
        steve_github::poll::poll_failure_backoff_ms(20),
        steve_github::poll::POLL_FAIL_BACKOFF_MAX_MS
    );

    // Allow writes and advance to retry2 -> success resets failure counter and backoff.
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| Seed::AllowPollWrites.apply(c, &[]))
        .unwrap();
    h.env.clock.set(retry2);
    assert_eq!(h.gh.poll_due().await, 1);
    let ok_st = poll_state(&h, &repo);
    assert!(ok_st.get("consecutive_failures").is_none());
    assert!(ok_st.get("next_retry_at").is_none());
    assert_eq!(ok_st["last_poll"], json!(retry2));
    assert!(!h.gh.poll_is_due(&repo, retry2 + 1).unwrap());
    assert!(
        h.gh.poll_is_due(&repo, retry2 + steve_github::poll::POLL_EVERY_MS)
            .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn multiple_apps_list_repos_suggest_links_and_isolate_webhooks() {
    let h = setup().await;
    let me = caller(WS, ME);
    const ORG_APP_ID: u64 = 2002;
    const PERSONAL_INST: u64 = 4242;
    const ORG_INST: u64 = 5353;

    h.fake
        .add_app(
            App {
                id: defaults::APP_ID,
                slug: "steve-personal".into(),
                name: "Steve Personal".into(),
                owner_login: "alice-dev".into(),
                client_id: "Iv23liPERSONAL000001".into(),
                client_secret: defaults::CLIENT_SECRET.into(),
                webhook_secret: defaults::WEBHOOK_SECRET.into(),
                pem: defaults::APP_PRIVATE_KEY_PEM.into(),
            },
            defaults::APP_PUBLIC_KEY_PEM,
            false,
        )
        .expect("personal app");
    h.fake
        .add_app(
            App {
                id: ORG_APP_ID,
                slug: "steve-org".into(),
                name: "Steve Org".into(),
                owner_login: "acme-org".into(),
                client_id: "Iv23liORG00000000002".into(),
                client_secret: "org-client-secret".into(),
                webhook_secret: "org-webhook-secret".into(),
                pem: defaults::APP_PRIVATE_KEY_2_PEM.into(),
            },
            defaults::APP_PUBLIC_KEY_2_PEM,
            true,
        )
        .expect("org app");
    let personal_gh_id = h.fake.add_repo("alice-dev/personal-notes", true, "main");
    let org_gh_id = h.fake.add_repo("acme-org/core-app", true, "main");
    h.fake.add_app_installation(
        defaults::APP_ID,
        PERSONAL_INST,
        "alice-dev",
        "User",
        &["alice-dev/personal-notes"],
    );
    h.fake.add_app_installation(
        ORG_APP_ID,
        ORG_INST,
        "acme-org",
        "Organization",
        &["acme-org/core-app"],
    );

    // Seed a PAT first so we also verify suggestions prefer GitHub App over PAT.
    h.fake.add_pat(defaults::PAT, "alice-dev");
    let _pat_conn = pat(&h).await;

    for (owner, app_id, inst_id) in [
        (None, defaults::APP_ID, PERSONAL_INST),
        (Some("acme-org"), ORG_APP_ID, ORG_INST),
    ] {
        let body = match owner {
            Some(o) => json!({"owner": o}),
            None => json!({}),
        };
        let (s, v) = call(
            &h.api,
            Some(&me),
            "POST",
            "/github/app/manifest",
            Some(&body),
        )
        .await;
        assert_eq!(s, 200, "{v}");
        let state = v["state"].as_str().expect("state");
        let code = h.fake.manifest_code_for(app_id);
        let (s, loc) = nav(
            &h.api,
            &me,
            &format!("/github/app/manifest/callback?code={code}&state={state}"),
        )
        .await;
        assert_eq!(
            (s, loc.as_str()),
            (302, "/#/settings/connections/github?app=created")
        );
        let (s, loc) = nav(
            &h.api,
            &me,
            &format!("/github/app/installed?installation_id={inst_id}&setup_action=install"),
        )
        .await;
        assert_eq!((s, loc.as_str()), (302, "/#/settings/connections/github"));
    }

    // Seed two local git projects matching both App repos' origins.
    let dir1 = tempfile::tempdir().expect("tmp1");
    let dir2 = tempfile::tempdir().expect("tmp2");
    for (dir, remote) in [
        (
            dir1.path(),
            "https://github.com/alice-dev/personal-notes.git",
        ),
        (dir2.path(), "git@github.com:acme-org/core-app.git"),
    ] {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["init", "-q"])
            .output()
            .expect("git init");
        assert!(out.status.success());
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["remote", "add", "origin", remote])
            .output()
            .expect("git remote");
        assert!(out.status.success());
    }
    let p1 = dir1.path().to_string_lossy().to_string();
    let p2 = dir2.path().to_string_lossy().to_string();
    let prj_personal_id = h
        .env
        .store()
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "Personal Notes".into(),
                device_id: "hub".into(),
                path: p1,
                kind: "git".into(),
                ..Default::default()
            },
        )
        .expect("personal project")
        .id;
    let prj_org_id = h
        .env
        .store()
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "Core App".into(),
                device_id: "hub".into(),
                path: p2,
                kind: "git".into(),
                ..Default::default()
            },
        )
        .expect("org project")
        .id;

    let (s, all) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{all}");
    let apps = all["apps"].as_array().expect("apps array");
    assert_eq!(apps.len(), 2);
    let personal_app = apps
        .iter()
        .find(|a| a["slug"] == json!("steve-personal"))
        .expect("personal app in overview");
    let org_app = apps
        .iter()
        .find(|a| a["slug"] == json!("steve-org"))
        .expect("org app in overview");
    assert_eq!(personal_app["installed"], json!(true));
    assert_eq!(personal_app["private"], json!(true));
    assert_eq!(personal_app["installed_account"], json!("alice-dev"));
    assert_eq!(personal_app["account_type"], json!("User"));
    assert_eq!(org_app["installed"], json!(true));
    assert_eq!(org_app["installed_account"], json!("acme-org"));
    assert_eq!(org_app["account_type"], json!("Organization"));

    let personal_conn = personal_app["connection_id"]
        .as_str()
        .expect("personal connection_id")
        .to_string();
    let org_conn = org_app["connection_id"]
        .as_str()
        .expect("org connection_id")
        .to_string();
    assert_ne!(personal_conn, org_conn);

    let conns = all["connections"].as_array().expect("connections array");
    assert_eq!(conns.len(), 3);
    assert!(conns.iter().any(|c| {
        c["id"] == json!(personal_conn)
            && c["app_id"] == json!(defaults::APP_ID)
            && c["target"] == json!("alice-dev")
            && c["target_type"] == json!("User")
    }));
    assert!(conns.iter().any(|c| {
        c["id"] == json!(org_conn)
            && c["app_id"] == json!(ORG_APP_ID)
            && c["target"] == json!("acme-org")
            && c["target_type"] == json!("Organization")
    }));

    // Suggestions match both projects and prefer github_app connections over PAT.
    let suggestions = all["suggestions"].as_array().expect("suggestions array");
    assert_eq!(suggestions.len(), 2, "{all}");
    assert!(suggestions.iter().any(|sg| {
        sg["project_id"] == json!(prj_personal_id)
            && sg["full_name"] == json!("alice-dev/personal-notes")
            && sg["connection_id"] == json!(personal_conn)
    }));
    assert!(suggestions.iter().any(|sg| {
        sg["project_id"] == json!(prj_org_id)
            && sg["full_name"] == json!("acme-org/core-app")
            && sg["connection_id"] == json!(org_conn)
    }));

    // /github/available stays isolated per App connection.
    let (s, avail1) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/available?connection={personal_conn}"),
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        avail1,
        json!([{"gh_id": personal_gh_id, "full_name": "alice-dev/personal-notes", "private": true, "linked": false}])
    );
    let (s, avail2) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/available?connection={org_conn}"),
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        avail2,
        json!([{"gh_id": org_gh_id, "full_name": "acme-org/core-app", "private": true, "linked": false}])
    );

    // Link both repositories and verify per-App webhook delivery routing & isolation.
    let linked_personal = link(&h, &personal_conn, personal_gh_id, Some(&prj_personal_id)).await;
    let linked_org = link(&h, &org_conn, org_gh_id, Some(&prj_org_id)).await;
    let personal_repo_id = linked_personal["id"].as_str().expect("id1").to_string();
    let org_repo_id = linked_org["id"].as_str().expect("id2").to_string();

    let pr1 = h
        .fake
        .open_pr(
            "alice-dev/personal-notes",
            "feat/p1",
            PR_SHA,
            "Personal PR",
            "",
            "someone",
        )
        .expect("pr1");
    let pr2 = h
        .fake
        .open_pr(
            "acme-org/core-app",
            "feat/o1",
            "b1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
            "Org PR",
            "",
            "someone",
        )
        .expect("pr2");
    let pr1_json =
        h.gh.conn(WS, &personal_conn)
            .expect("conn1")
            .get_if_changed(
                &format!("/repos/alice-dev/personal-notes/pulls/{pr1}"),
                None,
            )
            .await
            .expect("pr1 json")
            .body;
    let pr2_json =
        h.gh.conn(WS, &org_conn)
            .expect("conn2")
            .get_if_changed(&format!("/repos/acme-org/core-app/pulls/{pr2}"), None)
            .await
            .expect("pr2 json")
            .body;
    let p1_payload = json!({
        "action": "opened", "number": pr1, "pull_request": pr1_json,
        "repository": {"id": personal_gh_id, "full_name": "alice-dev/personal-notes"},
        "installation": {"id": PERSONAL_INST},
        "sender": {"login": "alice-dev", "type": "User"},
    });
    let p2_payload = json!({
        "action": "opened", "number": pr2, "pull_request": pr2_json,
        "repository": {"id": org_gh_id, "full_name": "acme-org/core-app"},
        "installation": {"id": ORG_INST},
        "sender": {"login": "bob-org", "type": "User"},
    });

    let d1 = h
        .fake
        .emit_for_app(defaults::APP_ID, "pull_request", &p1_payload)
        .await
        .expect("emit1");
    let d2 = h
        .fake
        .emit_for_app(ORG_APP_ID, "pull_request", &p2_payload)
        .await
        .expect("emit2");
    assert_eq!((d1.status, d2.status), (202, 202));
    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d1.id]), json!("ok"));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d2.id]), json!("ok"));
    assert_eq!(q(&h, Inspect::GhPrsCount2, &[&personal_repo_id]), json!(1));
    assert_eq!(q(&h, Inspect::GhPrsCount2, &[&org_repo_id]), json!(1));

    // Wrong webhook secret for org App -> 401 and no delivery row.
    let hook_url = format!("{}/hooks/github", h.hooks);
    let wrong_secret = WebhookSender::with_target(
        &hook_url,
        defaults::WEBHOOK_SECRET.as_bytes().to_vec(),
        6001,
        "integration",
        ORG_APP_ID,
    );
    let bad = wrong_secret
        .send("pull_request", &p2_payload)
        .await
        .expect("bad secret");
    assert_eq!(bad.status, 401);
    assert_eq!(q(&h, Inspect::GhDeliveriesCount, &[&bad.id]), json!(0));

    // Signed by personal App, claiming org installation & repo -> ignored, not attached to org repo.
    let mismatch = h
        .fake
        .emit_for_app(defaults::APP_ID, "pull_request", &p2_payload)
        .await
        .expect("mismatch");
    assert_eq!(mismatch.status, 202);
    h.gh.settle().await;
    let rows = h
        .env
        .store()
        .read(|c| steve_store::github::deliveries(c, WS, None, 20, false))
        .expect("deliveries");
    let row = rows
        .iter()
        .find(|d| d.delivery_id == mismatch.id)
        .expect("mismatch row");
    assert_eq!(row.status, "ignored");
    assert_eq!(row.error.as_deref(), Some("这个安装没有对应的连接"));
    assert_eq!(row.repo_id, None);
    assert_eq!(q(&h, Inspect::GhPrsCount2, &[&org_repo_id]), json!(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn webhook_for_unbound_repository_is_ignored_without_side_effects() {
    let (h, _app, _linked_repo) = ready().await;
    let pat_conn = h
        .env
        .store()
        .read(|c| steve_store::connections::ids_for_adapter(c, WS, "github_pat"))
        .expect("pat conns")
        .into_iter()
        .next()
        .expect("pat conn");

    let unbound_id = h.fake.add_repo("steve-test/unbound-docs", true, "main");
    h.fake.add_installation(
        defaults::INSTALLATION_ID,
        defaults::ORG,
        "Organization",
        &[REPO, "steve-test/unbound-docs"],
    );
    h.fake.clear_calls();
    h.sink.clear();
    h.env.take_events();

    let mut pr_p = fixture("pull_request.opened").expect("pr fixture").1;
    pr_p["repository"] = json!({"id": unbound_id, "full_name": "steve-test/unbound-docs"});
    let mut issue_p = fixture("issues.opened").expect("issue fixture").1;
    issue_p["repository"] = json!({"id": unbound_id, "full_name": "steve-test/unbound-docs"});

    let d_pr = h
        .fake
        .emit("pull_request", &pr_p)
        .await
        .expect("emit unbound pr");
    let d_issue = h
        .fake
        .emit("issues", &issue_p)
        .await
        .expect("emit unbound issue");
    assert_eq!((d_pr.status, d_issue.status), (202, 202));
    h.gh.settle().await;

    let rows = h
        .env
        .store()
        .read(|c| steve_store::github::deliveries(c, WS, None, 20, false))
        .expect("deliveries");
    for id in [&d_pr.id, &d_issue.id] {
        let row = rows
            .iter()
            .find(|r| r.delivery_id == *id)
            .expect("ignored delivery row");
        assert_eq!(row.status, "ignored");
        assert_eq!(row.error.as_deref(), Some("这个仓库没有关联"));
        assert_eq!(row.repo_id, None);
    }
    assert_eq!(counts(&h)["gh_delivery_inputs"], 0);
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(0));
    assert_eq!(q(&h, Inspect::GhIssuesCount, &[]), json!(0));
    assert!(
        h.fake.calls().is_empty(),
        "unbound webhook must not call GitHub API: {:?}",
        h.fake.calls()
    );
    assert!(h.notices().is_empty());
    assert!(h.sink.types().is_empty());

    // PAT repository hook for an unbound repo is rejected immediately (401) without DB writes.
    let pat_sender = WebhookSender::with_target(
        format!("{}/hooks/{pat_conn}", h.hooks),
        defaults::WEBHOOK_SECRET.as_bytes().to_vec(),
        7001,
        "repository",
        unbound_id,
    );
    let d_pat = pat_sender
        .send("pull_request", &pr_p)
        .await
        .expect("send unbound pat hook");
    assert_eq!(d_pat.status, 401);
    assert_eq!(q(&h, Inspect::GhDeliveriesCount, &[&d_pat.id]), json!(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn revoked_app_connection_does_not_shadow_new_active_connection_webhook() {
    let h = setup().await;
    let me = caller(WS, ME);
    const ORG_APP_ID: u64 = 2002;
    const SHARED_INST: u64 = 5555;
    const ORG_SECRET: &str = "org-webhook-secret";

    h.fake
        .add_app(
            App {
                id: defaults::APP_ID,
                slug: "steve-personal".into(),
                name: "Steve Personal".into(),
                owner_login: "alice-dev".into(),
                client_id: "Iv23liPERSONAL000001".into(),
                client_secret: defaults::CLIENT_SECRET.into(),
                webhook_secret: defaults::WEBHOOK_SECRET.into(),
                pem: defaults::APP_PRIVATE_KEY_PEM.into(),
            },
            defaults::APP_PUBLIC_KEY_PEM,
            false,
        )
        .expect("personal app");
    h.fake
        .add_app(
            App {
                id: ORG_APP_ID,
                slug: "steve-org".into(),
                name: "Steve Org".into(),
                owner_login: "acme-org".into(),
                client_id: "Iv23liORG00000000002".into(),
                client_secret: "org-client-secret".into(),
                webhook_secret: ORG_SECRET.into(),
                pem: defaults::APP_PRIVATE_KEY_2_PEM.into(),
            },
            defaults::APP_PUBLIC_KEY_2_PEM,
            true,
        )
        .expect("org app");
    let org_gh_id = h.fake.add_repo("acme-org/core-app", true, "main");
    h.fake.add_app_installation(
        defaults::APP_ID,
        SHARED_INST,
        "alice-dev",
        "User",
        &["acme-org/core-app"],
    );

    // 1. Create and install App 1 on SHARED_INST, then mark its connection revoked.
    let (s, v1) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/app/manifest",
        Some(&json!({})),
    )
    .await;
    assert_eq!(s, 200, "{v1}");
    let state1 = v1["state"].as_str().expect("state1");
    let code1 = h.fake.manifest_code_for(defaults::APP_ID);
    let (s, loc) = nav(
        &h.api,
        &me,
        &format!("/github/app/manifest/callback?code={code1}&state={state1}"),
    )
    .await;
    assert_eq!(
        (s, loc.as_str()),
        (302, "/#/settings/connections/github?app=created")
    );
    let (s, loc) = nav(
        &h.api,
        &me,
        &format!("/github/app/installed?installation_id={SHARED_INST}&setup_action=install"),
    )
    .await;
    assert_eq!((s, loc.as_str()), (302, "/#/settings/connections/github"));

    let old_conn_id = h
        .env
        .store()
        .read(|c| steve_store::connections::app_connections(c, WS, defaults::APP_ID as i64))
        .expect("old app conns")
        .into_iter()
        .next()
        .expect("old conn id");
    Seed::UpdateConnectionsStatus
        .write(h.env.store(), &[&"revoked", &old_conn_id])
        .expect("revoke old conn");

    // 2. Install App 2 on the same SHARED_INST after the old connection was revoked.
    h.fake.add_app_installation(
        ORG_APP_ID,
        SHARED_INST,
        "acme-org",
        "Organization",
        &["acme-org/core-app"],
    );
    let (s, v2) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/app/manifest",
        Some(&json!({"owner": "acme-org"})),
    )
    .await;
    assert_eq!(s, 200, "{v2}");
    let state2 = v2["state"].as_str().expect("state2");
    let code2 = h.fake.manifest_code_for(ORG_APP_ID);
    let (s, loc) = nav(
        &h.api,
        &me,
        &format!("/github/app/manifest/callback?code={code2}&state={state2}"),
    )
    .await;
    assert_eq!(
        (s, loc.as_str()),
        (302, "/#/settings/connections/github?app=created")
    );
    let (s, loc) = nav(
        &h.api,
        &me,
        &format!("/github/app/installed?installation_id={SHARED_INST}&setup_action=install"),
    )
    .await;
    assert_eq!((s, loc.as_str()), (302, "/#/settings/connections/github"));

    let new_conn_id = h
        .env
        .store()
        .read(|c| steve_store::connections::app_connections(c, WS, ORG_APP_ID as i64))
        .expect("new app conns")
        .into_iter()
        .next()
        .expect("new conn id");
    assert_ne!(old_conn_id, new_conn_id);

    // Every installation/App lookup skips the revoked connection.
    let (app_of_inst, old_inst_conns, new_inst_conns, all_inst_conns, old_app_conns) = h
        .env
        .store()
        .read(|c| {
            Ok::<_, steve_store::StoreError>((
                steve_store::connections::app_of_installation(c, SHARED_INST as i64)?,
                steve_store::connections::app_installation_connections(
                    c,
                    WS,
                    defaults::APP_ID as i64,
                    SHARED_INST as i64,
                )?,
                steve_store::connections::app_installation_connections(
                    c,
                    WS,
                    ORG_APP_ID as i64,
                    SHARED_INST as i64,
                )?,
                steve_store::connections::installation_connections(c, WS, SHARED_INST as i64)?,
                steve_store::connections::app_connections(c, WS, defaults::APP_ID as i64)?,
            ))
        })
        .expect("connection queries");
    assert_eq!(app_of_inst, Some(ORG_APP_ID as i64));
    assert!(old_inst_conns.is_empty());
    assert_eq!(new_inst_conns, vec![new_conn_id.clone()]);
    assert_eq!(all_inst_conns, vec![new_conn_id.clone()]);
    assert!(old_app_conns.is_empty());

    let linked = link(&h, &new_conn_id, org_gh_id, None).await;
    let org_repo_id = linked["id"].as_str().expect("repo id").to_string();

    // 3. Deliver a pull_request webhook WITHOUT X-GitHub-Hook-Installation-Target-ID,
    //    forcing hook_app() to resolve via app_of_installation().
    let pr = h
        .fake
        .open_pr(
            "acme-org/core-app",
            "feat/no-target-header",
            PR_SHA,
            "PR after revoke",
            "",
            "someone",
        )
        .expect("pr");
    let pr_json =
        h.gh.conn(WS, &new_conn_id)
            .expect("conn")
            .get_if_changed(&format!("/repos/acme-org/core-app/pulls/{pr}"), None)
            .await
            .expect("pr json")
            .body;
    let payload = json!({
        "action": "opened",
        "number": pr,
        "pull_request": pr_json,
        "repository": {"id": org_gh_id, "full_name": "acme-org/core-app"},
        "installation": {"id": SHARED_INST},
        "sender": {"login": "bob-org", "type": "User"},
    });
    let body = serde_json::to_vec(&payload).expect("json");
    let sig = steve_github::signature::sign(ORG_SECRET.as_bytes(), &body);
    let resp = reqwest::Client::new()
        .post(format!("{}/hooks/github", h.hooks))
        .header("X-GitHub-Event", "pull_request")
        .header("X-GitHub-Delivery", "d-after-revoke-no-target")
        .header("X-Hub-Signature-256", sig)
        .body(body)
        .send()
        .await
        .expect("post webhook");
    assert_eq!(resp.status().as_u16(), 202);

    h.gh.settle().await;
    assert_eq!(
        q(
            &h,
            Inspect::GhDeliveriesStatus,
            &[&"d-after-revoke-no-target"]
        ),
        json!("ok")
    );
    assert_eq!(q(&h, Inspect::GhPrsCount2, &[&org_repo_id]), json!(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn app_ping_ignores_unverified_payload_hook_app_id() {
    let h = setup().await;
    let me = caller(WS, ME);
    const ORG_APP_ID: u64 = 2002;
    const PERSONAL_INST: u64 = 4242;
    const ORG_INST: u64 = 5353;

    h.fake
        .add_app(
            App {
                id: defaults::APP_ID,
                slug: "steve-personal".into(),
                name: "Steve Personal".into(),
                owner_login: "alice-dev".into(),
                client_id: "Iv23liPERSONAL000001".into(),
                client_secret: defaults::CLIENT_SECRET.into(),
                webhook_secret: defaults::WEBHOOK_SECRET.into(),
                pem: defaults::APP_PRIVATE_KEY_PEM.into(),
            },
            defaults::APP_PUBLIC_KEY_PEM,
            false,
        )
        .expect("personal app");
    h.fake
        .add_app(
            App {
                id: ORG_APP_ID,
                slug: "steve-org".into(),
                name: "Steve Org".into(),
                owner_login: "acme-org".into(),
                client_id: "Iv23liORG00000000002".into(),
                client_secret: "org-client-secret".into(),
                webhook_secret: "org-webhook-secret".into(),
                pem: defaults::APP_PRIVATE_KEY_2_PEM.into(),
            },
            defaults::APP_PUBLIC_KEY_2_PEM,
            true,
        )
        .expect("org app");
    let org_gh_id = h.fake.add_repo("acme-org/core-app", true, "main");
    h.fake
        .add_app_installation(defaults::APP_ID, PERSONAL_INST, "alice-dev", "User", &[]);
    h.fake.add_app_installation(
        ORG_APP_ID,
        ORG_INST,
        "acme-org",
        "Organization",
        &["acme-org/core-app"],
    );

    for (owner, app_id, inst_id) in [
        (None, defaults::APP_ID, PERSONAL_INST),
        (Some("acme-org"), ORG_APP_ID, ORG_INST),
    ] {
        let body = match owner {
            Some(o) => json!({"owner": o}),
            None => json!({}),
        };
        let (s, v) = call(
            &h.api,
            Some(&me),
            "POST",
            "/github/app/manifest",
            Some(&body),
        )
        .await;
        assert_eq!(s, 200, "{v}");
        let state = v["state"].as_str().expect("state");
        let code = h.fake.manifest_code_for(app_id);
        let (s, loc) = nav(
            &h.api,
            &me,
            &format!("/github/app/manifest/callback?code={code}&state={state}"),
        )
        .await;
        assert_eq!(
            (s, loc.as_str()),
            (302, "/#/settings/connections/github?app=created")
        );
        let (s, loc) = nav(
            &h.api,
            &me,
            &format!("/github/app/installed?installation_id={inst_id}&setup_action=install"),
        )
        .await;
        assert_eq!((s, loc.as_str()), (302, "/#/settings/connections/github"));
    }

    let org_conn_id = h
        .env
        .store()
        .read(|c| steve_store::connections::app_connections(c, WS, ORG_APP_ID as i64))
        .expect("org conns")
        .into_iter()
        .next()
        .expect("org conn");
    let linked = link(&h, &org_conn_id, org_gh_id, None).await;
    let org_repo_id = linked["id"].as_str().expect("repo id").to_string();
    assert_eq!(
        h.env
            .store()
            .read(|c| steve_store::github::repo_get(c, &org_repo_id))
            .expect("repo")
            .expect("some")
            .last_delivery,
        None
    );

    // 1. Direct Source::App { app_id: None } must NOT trust payload["hook"]["app_id"].
    let spoof_payload = json!({
        "zen": "spoof",
        "hook": {"id": 999, "app_id": ORG_APP_ID}
    });
    let out =
        h.gh.apply(
            &steve_github::sync::Source::App {
                ws: WS.into(),
                app_id: None,
            },
            "ping",
            &spoof_payload,
        )
        .await;
    assert_eq!(out.status, "ok");
    assert_eq!(
        h.env
            .store()
            .read(|c| steve_store::github::repo_get(c, &org_repo_id))
            .expect("repo")
            .expect("some")
            .last_delivery,
        None
    );

    // 2. Signed by App 1 (defaults::APP_ID) with spoofed payload.hook.app_id = ORG_APP_ID:
    //    App 2's repo last_delivery remains untouched.
    let hook_url = format!("{}/hooks/github", h.hooks);
    let personal_sender = WebhookSender::with_target(
        &hook_url,
        defaults::WEBHOOK_SECRET.as_bytes().to_vec(),
        4001,
        "integration",
        defaults::APP_ID,
    );
    let d = personal_sender
        .send("ping", &spoof_payload)
        .await
        .expect("send ping");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));
    assert_eq!(
        h.env
            .store()
            .read(|c| steve_store::github::repo_get(c, &org_repo_id))
            .expect("repo")
            .expect("some")
            .last_delivery,
        None
    );
}

#[test]
fn oversized_webhook_records_payload_too_large_metric() {
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct WebhookMetricSink {
        counts: Arc<Mutex<HashMap<(String, String), u64>>>,
    }

    struct CounterHandle {
        key: (String, String),
        counts: Arc<Mutex<HashMap<(String, String), u64>>>,
    }

    impl metrics::CounterFn for CounterHandle {
        fn increment(&self, value: u64) {
            let mut map = self.counts.lock().unwrap();
            *map.entry(self.key.clone()).or_insert(0) += value;
        }
        fn absolute(&self, value: u64) {
            let mut map = self.counts.lock().unwrap();
            map.insert(self.key.clone(), value);
        }
    }

    impl metrics::Recorder for WebhookMetricSink {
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
            if key.name() == "steve_github_webhook_total" {
                let kind = key
                    .labels()
                    .find(|l| l.key() == "kind")
                    .map(|l| l.value().to_string())
                    .unwrap_or_default();
                let outcome = key
                    .labels()
                    .find(|l| l.key() == "outcome")
                    .map(|l| l.value().to_string())
                    .unwrap_or_default();
                metrics::Counter::from_arc(Arc::new(CounterHandle {
                    key: (kind, outcome),
                    counts: self.counts.clone(),
                }))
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

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let sink = WebhookMetricSink::default();

    metrics::with_local_recorder(&sink, || {
        rt.block_on(async {
            let h = setup().await;
            let router: Router = hooks::routes(h.gh.clone()).merge(
                Router::new()
                    .route(
                        "/hooks/{connection_id}",
                        axum::routing::post(hooks::connection_hook),
                    )
                    .layer(axum::Extension(h.gh.clone())),
            );
            let big = vec![b' '; hooks::BODY_LIMIT + 1];

            for declared in [true, false] {
                let mut app_req = Request::builder()
                    .method("POST")
                    .uri("/hooks/github")
                    .header("X-GitHub-Event", "ping")
                    .header("X-GitHub-Delivery", "d-big-app");
                if declared {
                    app_req = app_req.header(header::CONTENT_LENGTH, big.len());
                }
                let app_res = router
                    .clone()
                    .oneshot(app_req.body(Body::from(big.clone())).expect("app req"))
                    .await
                    .expect("infallible");
                assert_eq!(app_res.status().as_u16(), 413);

                let mut conn_req = Request::builder()
                    .method("POST")
                    .uri("/hooks/con_pat_dummy")
                    .header("X-GitHub-Event", "push")
                    .header("X-GitHub-Delivery", "d-big-conn");
                if declared {
                    conn_req = conn_req.header(header::CONTENT_LENGTH, big.len());
                }
                let conn_res = router
                    .clone()
                    .oneshot(conn_req.body(Body::from(big.clone())).expect("conn req"))
                    .await
                    .expect("infallible");
                assert_eq!(conn_res.status().as_u16(), 413);
            }
        });
    });

    let counts = sink.counts.lock().unwrap();
    assert_eq!(
        counts.get(&("app".to_string(), "payload_too_large".to_string())),
        Some(&2)
    );
    assert_eq!(
        counts.get(&("connection".to_string(), "payload_too_large".to_string())),
        Some(&2)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pat_available_requests_organization_member() {
    let h = setup().await;
    let con = pat(&h).await;
    let me = caller(WS, ME);
    let (s, avail) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/available?connection={con}"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{avail}");
    let calls = h.fake.calls_to("GET", "/user/repos");
    assert!(
        calls.iter().any(|c| c
            .query
            .contains("affiliation=owner,collaborator,organization_member")),
        "expected organization_member affiliation in /user/repos calls: {calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn overview_suggests_repo_id_for_unbound_or_archived_project_repo() {
    let h = setup().await;
    let app = install(&h).await;
    let me = caller(WS, ME);

    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().to_string_lossy().to_string();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&path)
            .args(args)
            .output()
            .expect("git");
        assert!(ok.status.success());
    };
    git(&["init", "-q"]);
    git(&[
        "remote",
        "add",
        "origin",
        "git@github.com:steve-test/demo.git",
    ]);

    let store = h.env.store();
    let active_prj = store
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "RemoteGit".into(),
                device_id: "node_remote_1".into(),
                path: path.clone(),
                kind: "git".into(),
                ..Default::default()
            },
        )
        .expect("active project");
    let to_archive = store
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "ArchivedGit".into(),
                device_id: "hub".into(),
                path: "/tmp/archived".into(),
                kind: "git".into(),
                ..Default::default()
            },
        )
        .expect("archived project");

    let linked = link(&h, &app, defaults::REPO_ID, None).await;
    let repo_id = linked["id"].as_str().expect("repo id").to_string();

    let (s, ov) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{ov}");
    assert_eq!(
        ov["suggestions"],
        json!([{
            "project_id": active_prj.id,
            "full_name": REPO,
            "gh_id": defaults::REPO_ID,
            "connection_id": app,
            "repo_id": repo_id,
        }])
    );

    // Link to an active project first, then archive that project so the binding becomes stale.
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": to_archive.id})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    store
        .projects()
        .patch(
            &to_archive.id,
            &steve_store::ProjectPatch {
                archived: Some(true),
                ..Default::default()
            },
            ME,
        )
        .expect("archive");

    let (s, ov) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{ov}");
    assert_eq!(
        ov["suggestions"],
        json!([{
            "project_id": active_prj.id,
            "full_name": REPO,
            "gh_id": defaults::REPO_ID,
            "connection_id": app,
            "repo_id": repo_id,
        }])
    );

    let (s, patched) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": active_prj.id})),
    )
    .await;
    assert_eq!(s, 200, "{patched}");
    assert_eq!(patched["project"]["id"], json!(active_prj.id));

    let (s, ov) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{ov}");
    assert_eq!(ov["suggestions"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn overview_filters_revoked_connections_and_deduplicates_same_origin_projects() {
    let h = setup().await;
    let app = install(&h).await;
    let me = caller(WS, ME);

    let dir = tempfile::tempdir().expect("tmp");
    let path = dir.path().to_string_lossy().to_string();
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(&path)
        .args(["init", "-q"])
        .output()
        .expect("git init");
    assert!(ok.status.success());
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(&path)
        .args([
            "remote",
            "add",
            "origin",
            "git@github.com:steve-test/demo.git",
        ])
        .output()
        .expect("git remote");
    assert!(ok.status.success());

    let store = h.env.store();
    for name in ["Alpha", "Beta"] {
        store
            .projects()
            .create(
                WS,
                &steve_store::NewProject {
                    name: name.into(),
                    device_id: "hub".into(),
                    path: path.clone(),
                    kind: "git".into(),
                    ..Default::default()
                },
            )
            .expect("create project");
    }

    // Two active Git projects sharing one origin must emit only one suggestion via available().
    let (s, ov) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{ov}");
    let suggs = ov["suggestions"].as_array().expect("suggestions");
    assert_eq!(suggs.len(), 1, "expected deduplicated suggestion: {ov}");
    assert_eq!(suggs[0]["full_name"], json!(REPO));

    // With an unbound gh_repos row, two active projects on the same origin still emit only one.
    let linked = link(&h, &app, defaults::REPO_ID, None).await;
    let repo_id = linked["id"].as_str().expect("repo_id").to_string();
    let (s, ov) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{ov}");
    let suggs = ov["suggestions"].as_array().expect("suggestions");
    assert_eq!(
        suggs.len(),
        1,
        "expected deduplicated repo_id suggestion: {ov}"
    );
    assert_eq!(suggs[0]["repo_id"], json!(repo_id));

    // Pausing the connection excludes its unbound gh_repos row from suggestions while keeping it in connections.
    Seed::UpdateConnectionsStatus
        .write(store, &[&"paused", &app])
        .expect("pause");
    let (s, ov) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{ov}");
    assert_eq!(ov["connections"].as_array().map(Vec::len), Some(1));
    assert_eq!(ov["connections"][0]["status"], json!("paused"));
    assert_eq!(ov["suggestions"], json!([]));

    // Revoking the connection excludes it from overview connections and suggestions.
    Seed::UpdateConnectionsStatus
        .write(store, &[&"revoked", &app])
        .expect("revoke");
    let (s, ov) = call(&h.api, Some(&me), "GET", "/github", None).await;
    assert_eq!(s, 200, "{ov}");
    assert_eq!(ov["connections"], json!([]));
    assert_eq!(ov["suggestions"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_skipped_and_superseded_checks_do_not_emit_failure_signals() {
    let (h, _app, repo) = ready().await;
    let me = caller(WS, ME);

    let emit_main_check_suite = |sha: String, conclusion: String| {
        let h = &h;
        async move {
            let (_, mut suite) = fixture("check_suite.completed.failure").expect("fixture");
            suite["check_suite"]["head_sha"] = json!(sha);
            suite["check_suite"]["head_branch"] = json!("main");
            suite["check_suite"]["conclusion"] = json!(conclusion);
            suite["check_suite"]["pull_requests"] = json!([]);
            assert_eq!(
                h.fake
                    .emit("check_suite", &suite)
                    .await
                    .expect("emit")
                    .status,
                202
            );
            h.gh.settle().await;
        }
    };

    // 1. Cancelled checks on main (e.g. concurrency cancel of 10e7396) emit neither failure nor pass.
    let cancelled_main = "10e7396158c75baf66264863063c8145ad7ca0f8";
    h.fake.set_branch(REPO, "main", cancelled_main);
    h.fake
        .set_check(REPO, cancelled_main, "library", Some("success"));
    let mac_job = h.fake.set_check(
        REPO,
        cancelled_main,
        "plugins (macos-15)",
        Some("cancelled"),
    );
    h.fake.set_check(
        REPO,
        cancelled_main,
        "plugins (ubuntu-22.04)",
        Some("cancelled"),
    );
    let (_, mut run_ev) = fixture("check_run.completed.failure").expect("fixture");
    run_ev["check_run"]["id"] = json!(mac_job);
    run_ev["check_run"]["name"] = json!("plugins (macos-15)");
    run_ev["check_run"]["head_sha"] = json!(cancelled_main);
    run_ev["check_run"]["conclusion"] = json!("cancelled");
    run_ev["check_run"]["check_suite"]["head_branch"] = json!("main");
    run_ev["check_run"]["check_suite"]["head_sha"] = json!(cancelled_main);
    run_ev["check_run"]["check_suite"]["pull_requests"] = json!([]);
    assert_eq!(
        h.fake
            .emit("check_run", &run_ev)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    emit_main_check_suite(cancelled_main.into(), "cancelled".into()).await;
    assert!(
        types(&h).is_empty(),
        "cancelled checks must not emit signals: {:?}",
        types(&h)
    );

    // 2. Skipped check on main emits check_passed, never check_failed.
    let skipped_main = "2222222222222222222222222222222222222222";
    h.fake.set_branch(REPO, "main", skipped_main);
    h.fake
        .set_check(REPO, skipped_main, "lint", Some("skipped"));
    emit_main_check_suite(skipped_main.into(), "success".into()).await;
    assert_eq!(types(&h), ["github.check_passed"]);

    // 3. Cancelled check on an open PR keeps checks_state at "none" and renders as skipped (not fail).
    h.sink.clear();
    let pr_old_sha = "3333333333333333333333333333333333333333";
    let pr_num = h
        .fake
        .open_pr(
            REPO,
            "steve/st-346-pr",
            pr_old_sha,
            "test",
            "",
            defaults::USER,
        )
        .expect("pr");
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    h.sink.clear();
    h.fake
        .set_check(REPO, pr_old_sha, "plugins (macos-15)", Some("cancelled"));
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    assert!(
        types(&h).is_empty(),
        "cancelled PR check must not emit check_failed or check_passed: {:?}",
        types(&h)
    );
    let (s, prs) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/prs?repo={repo}&state=open"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{prs}");
    let pr_view = prs
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["number"] == json!(pr_num))
        .expect("open PR in view");
    assert_eq!(pr_view["checks_state"], json!("none"));
    assert_eq!(pr_view["checks"][0]["state"], json!("skipped"));

    // 4. Real failures (failure / timed_out / action_required / startup_failure) still emit check_failed and ignore cancelled peers.
    h.sink.clear();
    let current_main = "4444444444444444444444444444444444444444";
    h.fake.set_branch(REPO, "main", current_main);
    h.fake
        .set_check(REPO, current_main, "plugins (macos-15)", Some("cancelled"));
    h.fake.set_check(
        REPO,
        current_main,
        "plugins (ubuntu-22.04)",
        Some("timed_out"),
    );
    emit_main_check_suite(current_main.into(), "timed_out".into()).await;
    assert_eq!(types(&h), ["github.check_failed"]);
    let ev = &h.sink.events()[0].2;
    assert_eq!(
        ev.summary,
        format!("{REPO} · main 检查失败：plugins (ubuntu-22.04)")
    );
    assert_eq!(ev.payload["failed"].as_array().map(Vec::len), Some(1));

    h.sink.clear();
    let action_req_main = "4545454545454545454545454545454545454545";
    h.fake.set_branch(REPO, "main", action_req_main);
    h.fake
        .set_check(REPO, action_req_main, "deploy", Some("action_required"));
    emit_main_check_suite(action_req_main.into(), "action_required".into()).await;
    assert_eq!(types(&h), ["github.check_failed"]);

    h.sink.clear();
    let startup_fail_main = "4646464646464646464646464646464646464646";
    h.fake.set_branch(REPO, "main", startup_fail_main);
    h.fake
        .set_check(REPO, startup_fail_main, "workflow", Some("startup_failure"));
    emit_main_check_suite(startup_fail_main.into(), "startup_failure".into()).await;
    assert_eq!(types(&h), ["github.check_failed"]);

    // 5. Superseded commits on main do not emit check_failed via check_run, check_suite, workflow_run, or status.
    // Use distinct unstored SHAs so each branch proves it ran live head verification instead of
    // short-circuiting on a previously settled SHA.
    h.sink.clear();
    let newer_main = "6666666666666666666666666666666666666666";
    h.fake.set_branch(REPO, "main", newer_main);
    let ref_path = format!("/repos/{REPO}/git/ref/heads/main");
    let assert_stored_superseded = |sha: &str, before_calls: usize| {
        let rows = h
            .env
            .store()
            .read(|c| steve_store::github::checks_for_sha(c, &repo, sha))
            .expect("checks_for_sha");
        assert!(!rows.is_empty(), "checks must be persisted for {sha}");
        let after_calls = h.fake.calls_to("GET", &ref_path).len();
        assert!(
            after_calls > before_calls,
            "expected live main head check for {sha}: {before_calls} -> {after_calls}"
        );
        assert!(
            types(&h).is_empty(),
            "superseded main failures must not emit signals for {sha}: {:?}",
            types(&h)
        );
    };

    let sup_run_sha = "5555555555555555555555555555555555555551";
    let old_job = h
        .fake
        .set_check(REPO, sup_run_sha, "build", Some("failure"));
    let (_, mut old_run_ev) = fixture("check_run.completed.failure").expect("fixture");
    old_run_ev["check_run"]["id"] = json!(old_job);
    old_run_ev["check_run"]["head_sha"] = json!(sup_run_sha);
    old_run_ev["check_run"]["check_suite"]["head_branch"] = json!("main");
    old_run_ev["check_run"]["check_suite"]["head_sha"] = json!(sup_run_sha);
    old_run_ev["check_run"]["check_suite"]["pull_requests"] = json!([]);
    let calls_before = h.fake.calls_to("GET", &ref_path).len();
    assert_eq!(
        h.fake
            .emit("check_run", &old_run_ev)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    assert_stored_superseded(sup_run_sha, calls_before);

    let sup_suite_sha = "5555555555555555555555555555555555555552";
    h.fake
        .set_check(REPO, sup_suite_sha, "build", Some("failure"));
    let calls_before = h.fake.calls_to("GET", &ref_path).len();
    emit_main_check_suite(sup_suite_sha.into(), "failure".into()).await;
    assert_stored_superseded(sup_suite_sha, calls_before);

    let sup_wf_sha = "5555555555555555555555555555555555555553";
    let wf_job = h.fake.set_check(REPO, sup_wf_sha, "build", Some("failure"));
    let wf_run = h.fake.run_of(wf_job).expect("run_id");
    let (_, mut wf) = fixture("workflow_run.completed.failure").expect("fixture");
    wf["workflow_run"]["id"] = json!(wf_run);
    wf["workflow_run"]["head_sha"] = json!(sup_wf_sha);
    wf["workflow_run"]["head_branch"] = json!("main");
    wf["workflow_run"]["pull_requests"] = json!([]);
    let calls_before = h.fake.calls_to("GET", &ref_path).len();
    assert_eq!(
        h.fake.emit("workflow_run", &wf).await.expect("emit").status,
        202
    );
    h.gh.settle().await;
    assert_stored_superseded(sup_wf_sha, calls_before);

    let sup_status_sha = "5555555555555555555555555555555555555554";
    let old_status = json!({
        "sha": sup_status_sha,
        "context": "ci/legacy",
        "state": "failure",
        "target_url": "https://ci.example/old",
        "description": "superseded failure",
        "branches": [{"name": "main", "commit": {"sha": newer_main}}],
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID},
        "updated_at": "2026-12-02T00:05:00Z"
    });
    let calls_before = h.fake.calls_to("GET", &ref_path).len();
    assert_eq!(
        h.fake
            .emit("status", &old_status)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    assert_stored_superseded(sup_status_sha, calls_before);

    // 6. Two-step settlement on main: build fails while e2e is pending, then main advances, then e2e completes.
    let race_old = "7777777777777777777777777777777777777777";
    let race_new = "8888888888888888888888888888888888888888";
    h.fake.set_branch(REPO, "main", race_old);
    let race_build = h.fake.set_check(REPO, race_old, "build", Some("failure"));
    let race_e2e = h.fake.set_check(REPO, race_old, "e2e", None);
    let (_, mut race_e2e_run) = fixture("check_run.completed.failure").expect("fixture");
    race_e2e_run["action"] = json!("in_progress");
    race_e2e_run["check_run"]["id"] = json!(race_e2e);
    race_e2e_run["check_run"]["name"] = json!("e2e");
    race_e2e_run["check_run"]["status"] = json!("in_progress");
    race_e2e_run["check_run"]["conclusion"] = json!(null);
    race_e2e_run["check_run"]["completed_at"] = json!(null);
    race_e2e_run["check_run"]["head_sha"] = json!(race_old);
    race_e2e_run["check_run"]["check_suite"]["head_branch"] = json!("main");
    race_e2e_run["check_run"]["check_suite"]["head_sha"] = json!(race_old);
    race_e2e_run["check_run"]["check_suite"]["pull_requests"] = json!([]);
    assert_eq!(
        h.fake
            .emit("check_run", &race_e2e_run)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    let (_, mut race_run) = fixture("check_run.completed.failure").expect("fixture");
    race_run["check_run"]["id"] = json!(race_build);
    race_run["check_run"]["head_sha"] = json!(race_old);
    race_run["check_run"]["check_suite"]["head_branch"] = json!("main");
    race_run["check_run"]["check_suite"]["head_sha"] = json!(race_old);
    race_run["check_run"]["check_suite"]["pull_requests"] = json!([]);
    assert_eq!(
        h.fake
            .emit("check_run", &race_run)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    assert!(types(&h).is_empty(), "e2e still running");

    h.fake.set_branch(REPO, "main", race_new);
    h.fake.set_check(REPO, race_old, "e2e", Some("cancelled"));
    emit_main_check_suite(race_old.into(), "failure".into()).await;
    assert!(
        types(&h).is_empty(),
        "settled after main moved must not emit failure: {:?}",
        types(&h)
    );

    // 7. Superseded PR commit before pull_request.synchronize reaches Hub does not emit check_failed.
    let pr_new_sha = "9999999999999999999999999999999999999999";
    h.fake.push_to_pr(REPO, pr_num, pr_new_sha);
    h.fake
        .set_check(REPO, pr_old_sha, "plugins (macos-15)", Some("failure"));
    let (_, mut pr_suite) = fixture("check_suite.completed.failure").expect("fixture");
    pr_suite["check_suite"]["head_sha"] = json!(pr_old_sha);
    pr_suite["check_suite"]["head_branch"] = json!("steve/st-346-pr");
    pr_suite["check_suite"]["pull_requests"] = json!([]);
    assert_eq!(
        h.fake
            .emit("check_suite", &pr_suite)
            .await
            .expect("emit")
            .status,
        202
    );
    h.gh.settle().await;
    assert!(
        types(&h).is_empty(),
        "superseded PR head must not emit failure: {:?}",
        types(&h)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn live_head_verification_handles_prefix_array_404_403_and_transient_token_errors() {
    let (h, _app, repo) = ready().await;
    let ref_path = format!("/repos/{REPO}/git/ref/heads/main");
    let has_checks = |sha: &str| {
        !h.env
            .store()
            .read(|c| steve_store::github::checks_for_sha(c, &repo, sha))
            .expect("checks_for_sha")
            .is_empty()
    };
    let emit_check_run = |sha: &str, branch: &str, id: u64| {
        let h = &h;
        let sha = sha.to_string();
        let branch = branch.to_string();
        async move {
            let (_, mut run_ev) = fixture("check_run.completed.failure").expect("fixture");
            run_ev["check_run"]["id"] = json!(id);
            run_ev["check_run"]["head_sha"] = json!(sha);
            run_ev["check_run"]["check_suite"]["head_branch"] = json!(branch);
            run_ev["check_run"]["check_suite"]["head_sha"] = json!(sha);
            run_ev["check_run"]["check_suite"]["pull_requests"] = json!([]);
            let d = h.fake.emit("check_run", &run_ev).await.expect("emit");
            assert_eq!(d.status, 202);
            h.gh.settle().await;
            d
        }
    };

    // 1. Deleted `main` when `main-v2` exists returns a 200 prefix array -> Superseded (fail-closed).
    let prefix_sha = "1010101010101010101010101010101010101010";
    let other_sha = "1010101010101010101010101010101010101011";
    h.fake.with(|w| {
        let r = w.repos.get_mut(REPO).expect("repo");
        r.branches.remove("main");
        r.branches.insert("main-v2".into(), other_sha.into());
    });
    let d = emit_check_run(prefix_sha, "main", 9101).await;
    let ref_calls = h.fake.calls_to("GET", &ref_path);
    assert_eq!(ref_calls.last().map(|c| c.status), Some(200));
    assert!(
        types(&h).is_empty(),
        "200 prefix array must mark head Superseded and not emit check_failed: {:?}",
        types(&h)
    );
    assert!(has_checks(prefix_sha), "checks persisted for {prefix_sha}");
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));

    // 2. Deleted `main` with no prefix match returns 404 -> Superseded, ignoring stale status payload SHA.
    h.sink.clear();
    h.fake.with(|w| {
        let r = w.repos.get_mut(REPO).expect("repo");
        r.branches.remove("main");
        r.branches.remove("main-v2");
    });
    let sha_404_branch = "2020202020202020202020202020202020202020";
    let status_404 = json!({
        "sha": sha_404_branch,
        "context": "ci/legacy",
        "state": "failure",
        "target_url": "https://ci.example/404",
        "description": "branch deleted",
        "branches": [{"name": "main", "commit": {"sha": sha_404_branch}}],
        "repository": {"id": defaults::REPO_ID, "full_name": REPO},
        "installation": {"id": defaults::INSTALLATION_ID},
        "updated_at": "2026-12-02T01:00:00Z"
    });
    let d = h.fake.emit("status", &status_404).await.expect("emit");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
    let ref_calls = h.fake.calls_to("GET", &ref_path);
    assert_eq!(ref_calls.last().map(|c| c.status), Some(404));
    assert!(
        types(&h).is_empty(),
        "404 branch head must mark head Superseded and ignore stale status payload SHA: {:?}",
        types(&h)
    );
    assert!(has_checks(sha_404_branch));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));

    // 3. 404 on `/pulls/{n}` -> Superseded (no check_failed, checks persisted, delivery ok).
    h.sink.clear();
    let sha_404_pr = "3030303030303030303030303030303030303030";
    let pr_404 = h
        .fake
        .open_pr(REPO, "steve/st-404", sha_404_pr, "gone pr", "", "someone")
        .expect("pr_404");
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    h.sink.clear();
    h.fake.with(|w| {
        w.pulls.retain(|p| !(p.repo == REPO && p.number == pr_404));
    });
    let d = emit_check_run(sha_404_pr, "steve/st-404", 9102).await;
    let pr_404_path = format!("/repos/{REPO}/pulls/{pr_404}");
    assert_eq!(
        h.fake
            .calls_to("GET", &pr_404_path)
            .last()
            .map(|c| c.status),
        Some(404)
    );
    assert!(
        types(&h).is_empty(),
        "404 PR head must mark head Superseded: {:?}",
        types(&h)
    );
    assert!(has_checks(sha_404_pr));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));

    // 4. 403 on `/git/ref/heads/main` -> retryable failure without half-committing gh_checks;
    // recovery emits check_failed once verified Live.
    h.sink.clear();
    let sha_403_branch = "4040404040404040404040404040404040404040";
    h.fake.set_branch(REPO, "main", sha_403_branch);
    h.fake.fail_next_on(
        &ref_path,
        Fault::Status {
            status: 403,
            message: "Resource not accessible by integration".into(),
        },
    );
    let d = emit_check_run(sha_403_branch, "main", 9103).await;
    assert!(types(&h).is_empty());
    assert!(
        !has_checks(sha_403_branch),
        "403 live-head failure must not half-commit gh_checks"
    );
    assert_eq!(
        q(&h, Inspect::GhDeliveriesDStatusIAttempts, &[&d.id]),
        json!("received|1")
    );
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    assert_eq!(h.gh.recover_deliveries(), 1);
    h.gh.settle().await;
    assert_eq!(types(&h), ["github.check_failed"]);
    assert!(has_checks(sha_403_branch));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));

    // 5. 403 on `/pulls/{n}` -> retryable without half-commit; if PR moves before retry, retry sees Superseded.
    h.sink.clear();
    let sha_403_pr = "5050505050505050505050505050505050505050";
    let sha_403_pr_new = "5151515151515151515151515151515151515151";
    let pr_403 = h
        .fake
        .open_pr(REPO, "steve/st-403", sha_403_pr, "retry pr", "", "someone")
        .expect("pr_403");
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    h.sink.clear();
    let pr_403_path = format!("/repos/{REPO}/pulls/{pr_403}");
    h.fake.fail_next_on(
        &pr_403_path,
        Fault::Status {
            status: 403,
            message: "Forbidden".into(),
        },
    );
    let d = emit_check_run(sha_403_pr, "steve/st-403", 9104).await;
    assert!(types(&h).is_empty());
    assert!(!has_checks(sha_403_pr));
    assert_eq!(
        q(&h, Inspect::GhDeliveriesDStatusIAttempts, &[&d.id]),
        json!("received|1")
    );
    h.fake.push_to_pr(REPO, pr_403, sha_403_pr_new);
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    assert_eq!(h.gh.recover_deliveries(), 1);
    h.gh.settle().await;
    assert!(
        types(&h).is_empty(),
        "retried PR moved before retry must suppress check_failed: {:?}",
        types(&h)
    );
    assert!(has_checks(sha_403_pr));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));

    // 6. Transient token mint error (`GhError::Token(ProviderError::Transient(_))`) is retryable in both
    // check_suite (`is_transient_gh_error`) and verify_heads without half-committing gh_checks.
    h.sink.clear();
    let sha_tok_suite = "6060606060606060606060606060606060606060";
    h.fake.set_branch(REPO, "main", sha_tok_suite);
    h.fake
        .set_check(REPO, sha_tok_suite, "build", Some("failure"));
    h.fake.revoke_tokens();
    h.fake.fail_next_on(
        "/access_tokens",
        Fault::Status {
            status: 503,
            message: "token mint unavailable".into(),
        },
    );
    let (_, mut suite) = fixture("check_suite.completed.failure").expect("fixture");
    suite["check_suite"]["head_sha"] = json!(sha_tok_suite);
    suite["check_suite"]["head_branch"] = json!("main");
    suite["check_suite"]["conclusion"] = json!("failure");
    suite["check_suite"]["pull_requests"] = json!([]);
    let d = h.fake.emit("check_suite", &suite).await.expect("emit");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
    assert!(types(&h).is_empty());
    assert!(!has_checks(sha_tok_suite));
    assert_eq!(
        q(&h, Inspect::GhDeliveriesDStatusIAttempts, &[&d.id]),
        json!("received|1")
    );
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    assert_eq!(h.gh.recover_deliveries(), 1);
    h.gh.settle().await;
    assert_eq!(types(&h), ["github.check_failed"]);
    assert!(has_checks(sha_tok_suite));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));

    h.sink.clear();
    let sha_tok_head = "6161616161616161616161616161616161616161";
    h.fake.set_branch(REPO, "main", sha_tok_head);
    h.fake.revoke_tokens();
    h.fake.fail_next_on(
        "/access_tokens",
        Fault::Status {
            status: 503,
            message: "token mint unavailable".into(),
        },
    );
    let d = emit_check_run(sha_tok_head, "main", 9105).await;
    assert!(types(&h).is_empty());
    assert!(!has_checks(sha_tok_head));
    assert_eq!(
        q(&h, Inspect::GhDeliveriesDStatusIAttempts, &[&d.id]),
        json!("received|1")
    );
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    assert_eq!(h.gh.recover_deliveries(), 1);
    h.gh.settle().await;
    assert_eq!(types(&h), ["github.check_failed"]);
    assert!(has_checks(sha_tok_head));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));

    // 7. Malformed 200 payload (`GhError::Decode`) is retryable without half-committing gh_checks.
    h.sink.clear();
    let sha_decode = "7070707070707070707070707070707070707070";
    h.fake.set_branch(REPO, "main", sha_decode);
    h.fake.fail_next_on(
        &ref_path,
        Fault::Status {
            status: 200,
            message: "unexpected body".into(),
        },
    );
    let d = emit_check_run(sha_decode, "main", 9106).await;
    assert!(types(&h).is_empty());
    assert!(!has_checks(sha_decode));
    assert_eq!(
        q(&h, Inspect::GhDeliveriesDStatusIAttempts, &[&d.id]),
        json!("received|1")
    );
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    assert_eq!(h.gh.recover_deliveries(), 1);
    h.gh.settle().await;
    assert_eq!(types(&h), ["github.check_failed"]);
    assert!(has_checks(sha_decode));
    assert_eq!(q(&h, Inspect::GhDeliveriesStatus, &[&d.id]), json!("ok"));

    // 8. 401 Unauthorized (run last because double-401 marks App connection `reauth`) is retryable
    // and never half-commits gh_checks.
    h.sink.clear();
    let sha_401 = "8080808080808080808080808080808080808080";
    h.fake.set_branch(REPO, "main", sha_401);
    h.fake.fail_next_on(&ref_path, Fault::BadCredentials);
    h.fake.fail_next_on(&ref_path, Fault::BadCredentials);
    let d = emit_check_run(sha_401, "main", 9107).await;
    assert!(types(&h).is_empty());
    assert!(!has_checks(sha_401));
    assert_eq!(
        q(&h, Inspect::GhDeliveriesDStatusIAttempts, &[&d.id]),
        json!("received|1")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_poll_and_webhook_two_step_settlement_verifies_live_head() {
    /// Hold the SQLite write lock long enough for both `spawn_blocking` `apply` calls to complete
    /// their non-failing preflight reads before serializing on the writer lock.
    const CONCURRENT_PREFLIGHT_HOLD: Duration = Duration::from_millis(50);

    let (h, _app, repo) = ready().await;
    let handle = tokio::runtime::Handle::current();

    let run_two_step_race = |branch: &str, sha: &str, pr_num: u64, job_id: u64| {
        let h = &h;
        let repo = repo.clone();
        let handle = handle.clone();
        let branch = branch.to_string();
        let sha = sha.to_string();
        async move {
            let pr_path = format!("/repos/{REPO}/pulls/{pr_num}");
            let poll_payload = json!({
                "sha": sha,
                "check_runs": [],
                "statuses": [{
                    "context": "ci/e2e",
                    "state": "success",
                    "target_url": "https://ci.example/e2e",
                    "description": "passed",
                    "updated_at": "2026-12-02T02:00:00Z"
                }],
                "repository": {"id": defaults::REPO_ID, "full_name": REPO}
            });
            let (_, mut run_payload) = fixture("check_run.completed.failure").expect("fixture");
            run_payload["check_run"]["id"] = json!(job_id);
            run_payload["check_run"]["name"] = json!("build");
            run_payload["check_run"]["status"] = json!("completed");
            run_payload["check_run"]["conclusion"] = json!("failure");
            run_payload["check_run"]["head_sha"] = json!(sha);
            run_payload["check_run"]["check_suite"]["head_branch"] = json!(branch);
            run_payload["check_run"]["check_suite"]["head_sha"] = json!(sha);
            run_payload["check_run"]["check_suite"]["pull_requests"] = json!([]);

            let (lock_tx, lock_rx) = std::sync::mpsc::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let hold_store = h.env.store().clone();
            let holder = tokio::task::spawn_blocking(move || {
                hold_store
                    .write::<_, steve_store::StoreError>(|_tx| {
                        let _ = lock_tx.send(());
                        let _ = release_rx.recv();
                        Ok(())
                    })
                    .expect("hold write lock");
            });
            lock_rx.recv().expect("write lock acquired");

            let poll_started = Arc::new(AtomicBool::new(false));
            let hook_started = Arc::new(AtomicBool::new(false));
            let poll_flag = poll_started.clone();
            let hook_flag = hook_started.clone();

            let poll_gh = h.gh.clone();
            let poll_src = steve_github::sync::Source::Poll {
                repo_id: repo.clone(),
            };
            let poll_handle = handle.clone();
            let poll_task = tokio::task::spawn_blocking(move || {
                poll_flag.store(true, Ordering::SeqCst);
                poll_handle.block_on(poll_gh.apply(&poll_src, "poll_checks", &poll_payload))
            });

            let hook_gh = h.gh.clone();
            let hook_src = steve_github::sync::Source::App {
                ws: WS.into(),
                app_id: Some(defaults::APP_ID as i64),
            };
            let hook_handle = handle.clone();
            let hook_task = tokio::task::spawn_blocking(move || {
                hook_flag.store(true, Ordering::SeqCst);
                hook_handle.block_on(hook_gh.apply(&hook_src, "check_run", &run_payload))
            });

            while !(poll_started.load(Ordering::SeqCst) && hook_started.load(Ordering::SeqCst)) {
                tokio::task::yield_now().await;
            }
            tokio::time::sleep(CONCURRENT_PREFLIGHT_HOLD).await;
            assert!(
                h.fake.calls_to("GET", &pr_path).is_empty(),
                "both non-failing preflights must skip live-head fetch while blocked on write lock"
            );

            drop(release_tx);
            holder.await.expect("holder join");
            let poll_out = poll_task.await.expect("poll join");
            let hook_out = hook_task.await.expect("hook join");
            assert_eq!(poll_out.status, "ok", "poll error: {:?}", poll_out.error);
            assert_eq!(hook_out.status, "ok", "hook error: {:?}", hook_out.error);
            h.gh.settle().await;
        }
    };

    // Part A: Superseded PR before pull_request.synchronize reaches Hub.
    let sup_sha = "9191919191919191919191919191919191919191";
    let sup_new_sha = "9292929292929292929292929292929292929292";
    let sup_pr = h
        .fake
        .open_pr(
            REPO,
            "steve/st-race-sup",
            sup_sha,
            "race sup",
            "",
            "someone",
        )
        .expect("sup_pr");
    let sup_build = h.fake.set_check(REPO, sup_sha, "build", None);
    h.fake
        .set_status(REPO, sup_sha, "ci/e2e", "pending", "https://ci.example/e2e");
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    h.sink.clear();
    h.fake.clear_calls();

    h.fake.push_to_pr(REPO, sup_pr, sup_new_sha);
    run_two_step_race("steve/st-race-sup", sup_sha, sup_pr, sup_build).await;

    let sup_pr_path = format!("/repos/{REPO}/pulls/{sup_pr}");
    assert_eq!(h.fake.calls_to("GET", &sup_pr_path).len(), 1);
    assert!(
        types(&h).is_empty(),
        "concurrent two-step settlement on superseded PR must not emit check_failed: {:?}",
        types(&h)
    );
    let sup_rows = h
        .env
        .store()
        .read(|c| steve_store::github::checks_for_sha(c, &repo, sup_sha))
        .expect("sup_rows");
    assert_eq!(sup_rows.len(), 2);
    assert!(
        sup_rows
            .iter()
            .any(|r| r.name == "build" && r.conclusion.as_deref() == Some("failure"))
    );
    assert!(
        sup_rows
            .iter()
            .any(|r| r.name == "ci/e2e" && r.conclusion.as_deref() == Some("success"))
    );

    // Part B: Live PR emits check_failed exactly once after rolling back and verifying head outside the lock.
    h.sink.clear();
    h.fake.clear_calls();
    let live_sha = "9393939393939393939393939393939393939393";
    let live_pr = h
        .fake
        .open_pr(
            REPO,
            "steve/st-race-live",
            live_sha,
            "race live",
            "",
            "someone",
        )
        .expect("live_pr");
    let live_build = h.fake.set_check(REPO, live_sha, "build", None);
    h.fake.set_status(
        REPO,
        live_sha,
        "ci/e2e",
        "pending",
        "https://ci.example/e2e",
    );
    h.gh.poll_repo(&repo).await.expect("poll");
    h.gh.settle().await;
    h.sink.clear();
    h.fake.clear_calls();

    run_two_step_race("steve/st-race-live", live_sha, live_pr, live_build).await;

    let live_pr_path = format!("/repos/{REPO}/pulls/{live_pr}");
    assert_eq!(h.fake.calls_to("GET", &live_pr_path).len(), 1);
    assert_eq!(types(&h), ["github.check_failed"]);
    let live_rows = h
        .env
        .store()
        .read(|c| steve_store::github::checks_for_sha(c, &repo, live_sha))
        .expect("live_rows");
    assert_eq!(live_rows.len(), 2);
    assert!(
        live_rows
            .iter()
            .any(|r| r.name == "build" && r.conclusion.as_deref() == Some("failure"))
    );
    assert!(
        live_rows
            .iter()
            .any(|r| r.name == "ci/e2e" && r.conclusion.as_deref() == Some("success"))
    );
}
