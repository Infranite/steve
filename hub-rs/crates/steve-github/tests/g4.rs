//! G4 acceptance: an item without a linked repo gets the fixed hint; a CI log comes back as GitHub
//! has it (a token in it too); an agent's comment without a grant is a decision and END, `grant_8h` posts it and lets
//! the second one through directly; the panel JSON has the expected shape; `rerun_failed` reruns the
//! failed workflow; an agent's `steve_github_open_pr` opens a draft PR after your yes and tells
//! the session.
//!
//! Only the fake GitHub and its local bare remote; nothing here talks to github.com.

mod support_git_nodes;

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use steve_store::github::fixtures::{FixtureValue, Inspect, Seed};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use serde_json::{Value, json};
use steve_github::fake::{FakeGitHub, defaults};
use steve_github::{GitHub, GitHubEnv, accept, comment, manifest, mcp, repos};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::contacts::mcp::McpCx;
use steve_modules::testkit::{ME, OTHER, TestEnv, WS, call, caller};
use steve_modules::vault::keystore::FileKeyStore;
use steve_modules::vault::mcp::ToolOut;
use steve_modules::vault::{SessionSink, Vault};
use steve_modules::{Caller, decisions, panels};
use tempfile::TempDir;
use tower::ServiceExt;

const ORIGIN: &str = "http://hub.test:8440";
const REPO: &str = defaults::REPO;
const PROJECT: &str = "prj_g";
const BRANCH: &str = "steve/st-1";
const BOT: &str = "bot_fe";
const SESSION: &str = "ses_g4";
const FAKE_TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";

type Sent = (Option<String>, Option<String>, String);

#[derive(Default)]
struct Sink(Mutex<Vec<Sent>>);

#[async_trait]
impl SessionSink for Sink {
    async fn send(&self, _ws: &str, item: Option<&str>, session: Option<&str>, text: &str) {
        self.0.lock().expect("lock").push((
            item.map(Into::into),
            session.map(Into::into),
            text.into(),
        ));
    }
}

impl Sink {
    fn texts(&self) -> Vec<String> {
        self.0
            .lock()
            .expect("lock")
            .iter()
            .map(|s| s.2.clone())
            .collect()
    }
}

struct H {
    env: TestEnv,
    _keys: TempDir,
    gh: GitHub,
    api: Router,
    fake: FakeGitHub,
    sink: Arc<Sink>,
    work: TempDir,
    conn: String,
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str) -> String {
    std::fs::write(dir.join(file), text).expect("write");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

async fn nav(r: &Router, who: &Caller, uri: &str) -> u16 {
    let mut req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(who.clone());
    let res = r.clone().oneshot(req).await.expect("infallible");
    let _ = res.headers().get(header::LOCATION);
    res.status().as_u16()
}

fn q(h: &H, field: Inspect, p: &[&dyn FixtureValue]) -> Value {
    field.read(h.env.store(), p).expect("fixture assertion")
}

fn exec(h: &H, change: Seed, p: &[&dyn FixtureValue]) {
    change.write(h.env.store(), p).expect("fixture update");
}

/// The fake GitHub with a bare remote, the App installed, the repo linked to a git project whose
/// working copy has `main` and `steve/st-1` one commit ahead; a bot `前端 Bot`.
async fn setup() -> H {
    setup_with_visibility(true).await
}

async fn setup_with_visibility(private: bool) -> H {
    let fake = FakeGitHub::start().await.expect("fake github");
    fake.with(|w| {
        if let Some(r) = w.repos.get_mut(REPO) {
            r.private = private;
        }
    });
    let bare = fake.bare_remote(REPO).expect("bare remote");
    let git_root = bare
        .parent()
        .and_then(Path::parent)
        .expect("root")
        .display()
        .to_string();
    let work = tempfile::tempdir().expect("work");
    let w = work.path();
    git(w, &["init", "-q", "-b", "main"]);
    commit(w, "README.md", "demo\n");
    git(
        w,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/steve-test/demo.git",
        ],
    );
    git(w, &["push", "-q", &bare.display().to_string(), "main:main"]);
    git(w, &["update-ref", "refs/remotes/origin/main", "main"]);
    git(w, &["checkout", "-q", "-b", BRANCH]);
    commit(w, "fix.txt", "fixed\n");
    git(w, &["checkout", "-q", "main"]);

    let mut slot = None;
    let env = TestEnv::new(|r| {
        connections::register(r);
        slot = Some(accept::register(r));
    });
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    vault.init(WS, ME).expect("vault init");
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
            git_base: git_root,
            ..Default::default()
        },
        std::sync::Arc::new(steve_runtime::cache::Caches::new(Default::default())),
    );
    slot.expect("slot").bind(&gh);
    let sink = Arc::new(Sink::default());
    gh.set_session_sink(sink.clone());
    gh.set_git_nodes(support_git_nodes::TestGitNodes::new(env.store().clone()));
    let api = manifest::routes(gh.clone())
        .merge(repos::routes(gh.clone()))
        .merge(comment::routes(gh.clone()))
        .merge(connections::routes(conns.clone()))
        .with_state(env.modules.clone());

    env.store()
        .write::<_, steve_store::StoreError>(|c| {
            Seed::InsertProjects2.apply(c, &[&PROJECT, &WS, &w.display().to_string()])?;
            Seed::InsertProjects3.apply(c, &[&WS])?;
            for (id, name) in [(BOT, "前端 Bot"), ("bot_be", "后端 Bot")] {
                Seed::InsertBots2.apply(c, &[&id, &WS, &name])?;
                Seed::InsertBotWorkspaces.apply(c, &[&id, &WS])?;
            }
            Ok(())
        })
        .expect("seed");

    let mut h = H {
        env,
        _keys: keys,
        gh,
        api,
        fake,
        sink,
        work,
        conn: String::new(),
    };
    h.conn = install(&h).await;
    let me = caller(WS, ME);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({"connection_id": h.conn, "gh_id": defaults::REPO_ID, "project_id": PROJECT})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    h.gh.settle().await;
    h
}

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
    let uri = format!("/github/app/manifest/callback?code={code}&state={state}");
    assert_eq!(nav(&h.api, &me, &uri).await, 302);
    let uri = format!(
        "/github/app/installed?installation_id={}&setup_action=install",
        defaults::INSTALLATION_ID
    );
    assert_eq!(nav(&h.api, &me, &uri).await, 302);
    q(h, Inspect::ConnectionsId2, &[])
        .as_str()
        .expect("connection")
        .to_string()
}

fn item(h: &H, no: i64, project: Option<&str>, branch: Option<&str>) -> String {
    let id = format!("ST-{no}");
    let cwd = h.work.path().display().to_string();
    exec(
        h,
        Seed::InsertBranchItem,
        &[&id, &WS, &no, &cwd, &branch, &project],
    );
    id
}

fn cx(item: Option<&str>, bot: &str) -> McpCx {
    McpCx {
        ws: WS.into(),
        user: ME.into(),
        bot_id: bot.into(),
        item_id: item.map(Into::into),
        session_id: Some(SESSION.into()),
        ..Default::default()
    }
}

async fn tool(h: &H, cx: &McpCx, name: &str, args: Value) -> Result<ToolOut, String> {
    mcp::call(&h.gh, cx, name, &args).await
}

/// A PR from the item's branch with a failed Actions check `build` (log set) and a passed
/// external check `lint`, synced into the Hub. Returns `(number, build job id)`.
async fn pr_with_failure(h: &H, log: &str) -> (u64, u64) {
    let sha = git(h.work.path(), &["rev-parse", BRANCH]);
    let n = h
        .fake
        .open_pr(
            REPO,
            BRANCH,
            &sha,
            "fix: 保留 return_to",
            "",
            defaults::USER,
        )
        .expect("pr");
    let job = h.fake.set_check(REPO, &sha, "build", Some("failure"));
    h.fake.set_job_log(job, log);
    h.fake
        .set_external_check(REPO, &sha, "lint", Some("success"));
    let repo = q(h, Inspect::GhReposId, &[]);
    h.gh.poll_repo(repo.as_str().expect("repo"))
        .await
        .expect("poll");
    h.gh.settle().await;
    (n, job)
}

async fn answer(h: &H, id: &str, choice: &str, text: &str) -> Value {
    let (m, who, id, choice, text) = (
        h.env.modules.clone(),
        caller(WS, ME),
        id.to_string(),
        choice.to_string(),
        text.to_string(),
    );
    let d = tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m, &who, &id, &choice, &text).expect("a module decision")
    })
    .await
    .expect("join")
    .expect("answered");
    h.gh.settle().await;
    d.result
}

fn open_decision(h: &H, subject_type: &str) -> Option<(String, String, String)> {
    steve_store::github::fixtures::open_decision(h.env.store(), subject_type).expect("decision")
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlinked_item_gets_the_fixed_hint() {
    let h = setup().await;
    let plain = item(&h, 1, None, Some(BRANCH));
    let other = item(&h, 2, Some("prj_other"), None);
    let write_calls = [
        (mcp::CI_LOG, json!({"job": "build"})),
        (mcp::COMMENT, json!({"body": "LGTM"})),
        (mcp::OPEN_PR, json!({"title": "t", "body": "b"})),
        (mcp::MERGE_PR, json!({})),
        (mcp::OPEN_ISSUE, json!({"title": "t", "body": "b"})),
    ];
    for (it, want_code) in [
        (Some(plain.as_str()), "no_project"),
        (Some(other.as_str()), "not_git_project"),
        (None, "no_item_context"),
    ] {
        let o = tool(&h, &cx(it, BOT), mcp::STATUS, json!({}))
            .await
            .expect("status ok");
        assert!(
            o.text.contains(want_code),
            "status on {it:?}: {} (expected {want_code})",
            o.text
        );
        assert!(!o.awaiting_approval);
        for (name, args) in &write_calls {
            let e = tool(&h, &cx(it, BOT), name, args.clone())
                .await
                .expect_err("unlinked write/log tool must error");
            assert!(
                e.contains(want_code),
                "{name} on {it:?}: {e} (expected {want_code})"
            );
        }
    }
    assert!(open_decision(&h, steve_store::github::COMMENT_SUBJECT_TYPE).is_none());
    assert!(open_decision(&h, accept::PR_OPEN).is_none());
    assert!(open_decision(&h, accept::ISSUE_OPEN).is_none());
    // argument errors come before the hint, in steve-mcp's wording
    let e = tool(&h, &cx(Some(&plain), BOT), mcp::CI_LOG, json!({}))
        .await
        .expect_err("invalid");
    assert!(
        e.starts_with("MCP error -32602: Input validation error"),
        "{e}"
    );
    assert_eq!(mcp::tools().len(), 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn status_and_a_ci_log() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c = cx(Some(&id), BOT);
    // no PR yet: the repo and its default branch
    let o = tool(&h, &c, mcp::STATUS, json!({})).await.expect("status");
    assert_eq!(
        o.text,
        format!(
            "No pull request is linked to this item yet. Repository {REPO} (default branch main). This item's branch: {BRANCH}."
        )
    );

    // a token in the log too: the log comes back as GitHub has it
    let mut log: Vec<String> = (0..400).map(|i| format!("step {i}")).collect();
    log[50] = format!("export GITHUB_TOKEN={FAKE_TOKEN}");
    log[60] = "##[error]Process completed with exit code 1.".into();
    let (n, job) = pr_with_failure(&h, &log.join("\n")).await;

    let o = tool(&h, &c, mcp::STATUS, json!({})).await.expect("status");
    let sha = git(h.work.path(), &["rev-parse", BRANCH]);
    let first = o.text.lines().next().expect("line");
    assert_eq!(
        first,
        format!(
            "#{n} fix: 保留 return_to · open · head {BRANCH}@{} · checks: failure",
            &sha[..7]
        )
    );
    assert!(
        o.text.contains(&format!("✗ build (job {job})")),
        "{}",
        o.text
    );
    assert!(o.text.contains("✓ lint\n"), "{}", o.text);
    assert!(o.text.contains("review: none"), "{}", o.text);

    for by in ["build", &job.to_string()] {
        let o = tool(&h, &c, mcp::CI_LOG, json!({"job": by}))
            .await
            .expect("log");
        let t = &o.text;
        assert!(
            t.starts_with(&format!("Log of build (job {job}) on PR #{n}:\n")),
            "{t}"
        );
        assert!(t.contains("##[error]Process completed with exit code 1."));
        assert!(t.contains(FAKE_TOKEN), "{t}");
        // error context and the tail; the start of the log is left out
        assert!(t.contains("step 40\n") && t.contains("step 399"));
        assert!(!t.contains("step 39\n"));
    }
    // a check from another CI app has no log here
    let o = tool(&h, &c, mcp::CI_LOG, json!({"job": "lint"}))
        .await
        .expect("lint");
    assert!(
        o.text
            .starts_with("This check is not from GitHub Actions; open "),
        "{}",
        o.text
    );
    let e = tool(&h, &c, mcp::CI_LOG, json!({"job": "e2e"}))
        .await
        .expect_err("unknown");
    assert_eq!(
        e,
        "No check \"e2e\" on this item's pull requests. Call steve_github_status."
    );
    // the log is never stored
    assert_eq!(q(&h, Inspect::GhChecksCount2, &[]), json!(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_asks_first_then_grant_8h_lets_the_next_through() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let (n, _) = pr_with_failure(&h, "ok\n").await;
    let c = cx(Some(&id), BOT);

    let o = tool(
        &h,
        &c,
        mcp::COMMENT,
        json!({"body": format!("修好了，令牌 {FAKE_TOKEN} 别管")}),
    )
    .await
    .expect("comment");
    assert_eq!(
        o.text,
        "Approval requested. End your turn now. The user's answer will arrive as your next message."
    );
    assert!(o.awaiting_approval);
    assert!(h.fake.comments(REPO, n).is_empty(), "nothing posted yet");
    let (dec, question, draft) =
        open_decision(&h, steve_store::github::COMMENT_SUBJECT_TYPE).expect("asked");
    assert_eq!(question, format!("前端 Bot 想在 PR #{n} 评论"));
    assert!(
        draft.contains(FAKE_TOKEN),
        "the draft is as written: {draft}"
    );
    assert_eq!(
        q(
            &h,
            Inspect::DecisionsOptionsRequestedBySessionIdItemId,
            &[&dec]
        ),
        json!(format!(r#"["yes","no","grant_8h"] {BOT} {SESSION} {id}"#))
    );

    let r = answer(&h, &dec, "grant_8h", "").await;
    let grant = r["grant"].as_str().expect("grant").to_string();
    let posted = h.fake.comments(REPO, n);
    assert_eq!(posted.len(), 1);
    /* posted as written: Steve masks nothing (the owner approved this text) */
    assert_eq!(posted[0], format!("修好了，令牌 {FAKE_TOKEN} 别管"));
    assert_eq!(
        q(
            &h,
            Inspect::GrantsCapabilitySubjectTypeSubjectIdResourceTypeDecisionId,
            &[&grant]
        ),
        json!(format!("github.comment bot {BOT} repo {dec}"))
    );
    let hours = q(&h, Inspect::GrantsUntilCreated, &[&grant]);
    assert_eq!(hours, json!(8));
    let told = h.sink.texts();
    assert_eq!(told.len(), 1);
    assert!(
        told[0].starts_with(&format!(
            "用户批准了这条评论，已发到 PR #{n}：https://github.com/"
        )),
        "{}",
        told[0]
    );

    // the second comment goes out directly
    let o = tool(&h, &c, mcp::COMMENT, json!({"body": "又推了一次"}))
        .await
        .expect("comment");
    assert!(!o.awaiting_approval);
    assert!(
        o.text.starts_with("Commented: https://github.com/"),
        "{}",
        o.text
    );
    assert_eq!(h.fake.comments(REPO, n).len(), 2);
    assert!(open_decision(&h, steve_store::github::COMMENT_SUBJECT_TYPE).is_none());
    assert_eq!(q(&h, Inspect::AuditCount, &[]), json!(2));

    // another bot is still asked; `no` posts nothing and tells its session
    let o = tool(
        &h,
        &cx(Some(&id), "bot_be"),
        mcp::COMMENT,
        json!({"body": "我也说一句"}),
    )
    .await
    .expect("comment");
    assert!(o.awaiting_approval);
    let (dec, question, _) =
        open_decision(&h, steve_store::github::COMMENT_SUBJECT_TYPE).expect("asked");
    assert_eq!(question, format!("后端 Bot 想在 PR #{n} 评论"));
    answer(&h, &dec, "no", "").await;
    assert_eq!(h.fake.comments(REPO, n).len(), 2);
    assert_eq!(
        h.sink.texts().last().map(String::as_str),
        Some(comment::DENIED)
    );

    // a revoked or expired grant no longer counts
    exec(&h, Seed::GrantsUntil, &[]);
    let o = tool(&h, &c, mcp::COMMENT, json!({"body": "第三条"}))
        .await
        .expect("comment");
    assert!(o.awaiting_approval);

    // no such PR
    let e = tool(&h, &c, mcp::COMMENT, json!({"body": "x", "number": 999}))
        .await
        .expect_err("missing");
    assert_eq!(e, format!("No pull request #999 in {REPO}."));
}

#[tokio::test(flavor = "multi_thread")]
async fn your_own_comment_posts_directly() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let (n, _) = pr_with_failure(&h, "ok\n").await;
    let pr = q(&h, Inspect::GhPrsId2, &[&id]);
    let me = caller(WS, ME);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/comments",
        Some(&json!({"target": "pr", "id": pr, "body": "看起来不错"})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert!(v["url"].as_str().expect("url").contains("#issuecomment-"));
    assert_eq!(h.fake.comments(REPO, n), ["看起来不错"]);
    let (s, _) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/comments",
        Some(&json!({"target": "issue", "id": pr, "body": "x"})),
    )
    .await;
    assert_eq!(s, 404);
    let (s, _) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/comments",
        Some(&json!({"target": "pr", "id": pr, "body": "  "})),
    )
    .await;
    assert_eq!(s, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_panel_matches_section_7_and_reruns_failed_checks() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let (n, job) = pr_with_failure(&h, "boom\n").await;
    let ps = h
        .env
        .modules
        .blocking({
            let id = id.clone();
            move |m| panels::panels(m, WS, ME, &id)
        })
        .await
        .expect("panels");
    assert_eq!(ps.len(), 1);
    let pr_id = q(&h, Inspect::GhPrsId2, &[&id]);
    let pr_id = pr_id.as_str().expect("id");
    let url = q(&h, Inspect::GhPrsUrl2, &[&id]);
    let mut v = serde_json::to_value(&ps[0]).expect("json");
    assert!(v["updated"].as_i64().expect("updated") > 0);
    v["updated"] = json!(0);
    for r in v["rows"].as_array_mut().expect("rows") {
        assert!(
            r["href"]
                .as_str()
                .expect("href")
                .starts_with("https://github.com/")
        );
        r["href"] = json!("…");
    }
    assert_eq!(
        v,
        json!({
            "id": format!("github.pr:{pr_id}"),
            "plugin": "github",
            "title": "PR 与检查",
            "head": {"text": format!("#{n} fix: 保留 return_to"), "href": url, "badges": []},
            "rows": [
                {"state": "fail", "text": "build", "sub": "刚刚", "href": "…"},
                {"state": "ok", "text": "lint", "sub": "刚刚", "href": "…"}
            ],
            "foot": "1 项检查失败",
            "actions": [
                {"id": "rerun_failed", "label": "重跑失败的检查"},
                {"id": "open", "label": "在 GitHub 打开", "href": url}
            ],
            "updated": 0
        })
    );

    let me = caller(WS, ME);
    let panel = format!("github.pr:{pr_id}");
    let run = h.fake.run_of(job).expect("run");
    let o = panels::action(&h.env.modules, &me, &id, &panel, "rerun_failed")
        .await
        .expect("rerun");
    assert_eq!(o.message.as_deref(), Some("已重跑 1 个工作流里失败的检查"));
    assert_eq!(h.fake.reruns(run), 1);
    assert_eq!(q(&h, Inspect::AuditCount2, &[]), json!(1));
    // another item's panel, or an unknown action: 404
    let other = item(&h, 2, Some(PROJECT), None);
    let e = panels::action(&h.env.modules, &me, &other, &panel, "rerun_failed")
        .await
        .expect_err("not its panel");
    assert_eq!(
        e.to_string(),
        steve_modules::ApiError::not_found("面板").to_string()
    );
    let e = panels::action(&h.env.modules, &me, &id, &panel, "merge")
        .await
        .expect_err("unknown");
    assert_eq!(
        e.to_string(),
        steve_modules::ApiError::not_found("操作").to_string()
    );

    // all green, item waiting for acceptance: no rerun button, the foot
    let sha = git(h.work.path(), &["rev-parse", BRANCH]);
    h.fake.set_check(REPO, &sha, "build", Some("success"));
    let repo = q(&h, Inspect::GhReposId, &[]);
    h.gh.poll_repo(repo.as_str().expect("repo"))
        .await
        .expect("poll");
    exec(&h, Seed::SetItemActive, &[&id]);
    let ps = h
        .env
        .modules
        .blocking({
            let id = id.clone();
            move |m| panels::panels(m, WS, ME, &id)
        })
        .await
        .expect("panels");
    assert_eq!(ps[0].foot.as_deref(), Some("2 项检查通过"));
    assert_eq!(
        ps[0]
            .actions
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["open"]
    );
    let e = panels::action(&h.env.modules, &me, &id, &panel, "rerun_failed")
        .await
        .expect_err("nothing failed");
    assert_eq!(
        e.to_string(),
        steve_modules::ApiError::conflict("没有失败的检查可以重跑").to_string()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_asks_for_a_draft_pr_and_hears_back() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c = cx(Some(&id), BOT);
    let o = tool(
        &h,
        &c,
        mcp::OPEN_PR,
        json!({"title": "WIP: 保留 return_to", "body": "先跑一下 CI"}),
    )
    .await
    .expect("open_pr");
    assert!(o.awaiting_approval);
    assert!(o.text.starts_with("Approval requested. End your turn now."));
    let (dec, question, draft) = open_decision(&h, accept::PR_OPEN).expect("asked");
    assert!(
        question.is_empty(),
        "question_template decisions leave raw question empty"
    );
    let stored = h
        .env
        .store()
        .read(|r| steve_store::decision_repo::get(r, &dec))
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.question_template,
        Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            repo: REPO.into(),
            base: "main".into(),
            base_source: steve_types::PullRequestBaseSource::RepoDefault,
            title: "WIP: 保留 return_to".into(),
            draft: true,
            pat_login: None,
        })
    );
    assert_eq!(draft, "WIP: 保留 return_to\n\n先跑一下 CI");
    // asked once at a time
    let e = tool(&h, &c, mcp::OPEN_PR, json!({"title": "again", "body": ""}))
        .await
        .expect_err("pending");
    assert!(e.contains("has not answered"), "{e}");
    assert!(
        !h.fake.branches(REPO).contains_key(BRANCH),
        "nothing pushed yet"
    );

    answer(&h, &dec, "yes", "").await;
    let n = q(&h, Inspect::GhPrsNumber2, &[&id]);
    let n = n.as_i64().expect("PR opened") as u64;
    let pull = h.fake.pull(REPO, n).expect("PR opened");
    assert!(pull.draft, "an agent's PR is a draft by default");
    assert_eq!(pull.head_ref, BRANCH);
    assert!(h.fake.branches(REPO).contains_key(BRANCH), "pushed");
    let told = h.sink.texts();
    assert_eq!(told.len(), 1);
    assert!(
        told[0].starts_with(&format!("用户批准了开 PR。分支已推送，草稿 PR #{n} 已开：")),
        "{}",
        told[0]
    );
    // the item is not finished: this was before acceptance
    assert_eq!(q(&h, Inspect::ItemPhase, &[&id]), json!("active"));
    // now there is an open PR from the branch
    let e = tool(&h, &c, mcp::OPEN_PR, json!({"title": "again", "body": ""}))
        .await
        .expect_err("already open");
    assert!(
        e.starts_with(&format!("A pull request from {BRANCH} is already open")),
        "{e}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_false_and_no() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c = cx(Some(&id), BOT);
    tool(
        &h,
        &c,
        mcp::OPEN_PR,
        json!({"title": "修复", "body": "", "draft": false}),
    )
    .await
    .expect("open_pr");
    let (dec, question, _) = open_decision(&h, accept::PR_OPEN).expect("asked");
    assert!(question.is_empty());
    let stored = h
        .env
        .store()
        .read(|r| steve_store::decision_repo::get(r, &dec))
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.question_template,
        Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            repo: REPO.into(),
            base: "main".into(),
            base_source: steve_types::PullRequestBaseSource::RepoDefault,
            title: "修复".into(),
            draft: false,
            pat_login: None,
        })
    );
    answer(&h, &dec, "no", "").await;
    assert!(
        h.fake
            .calls_to("POST", &format!("/repos/{REPO}/pulls"))
            .is_empty()
    );
    assert_eq!(h.sink.texts(), [accept::PR_DENIED]);

    tool(
        &h,
        &c,
        mcp::OPEN_PR,
        json!({"title": "修复", "body": "", "draft": false}),
    )
    .await
    .expect("open_pr");
    let (dec, _, _) = open_decision(&h, accept::PR_OPEN).expect("asked");
    answer(&h, &dec, "yes", "").await;
    let n = q(&h, Inspect::GhPrsNumber2, &[&id]);
    let n = n.as_i64().expect("PR opened") as u64;
    assert!(!h.fake.pull(REPO, n).expect("PR").draft);
}

/// Y4: a write is checked when it happens: a paused connection or `repo.write` turned off refuses
/// the comment with the reason, and nothing reaches GitHub; resumed, it goes through.
#[tokio::test(flavor = "multi_thread")]
async fn a_comment_is_refused_while_the_connection_cannot_write() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let (n, _) = pr_with_failure(&h, "ok\n").await;
    let pr = q(&h, Inspect::GhPrsId2, &[&id]);
    let conn = q(&h, Inspect::GhReposConnectionId, &[]);
    let conn = conn.as_str().expect("connection").to_string();
    let me = caller(WS, ME);
    let set = |status: &str, caps: &str| {
        h.env
            .store()
            .write::<_, steve_store::StoreError>(|tx| {
                Seed::UpdateConnectionsStatus2.apply(tx, &[&status, &caps, &conn])?;
                Ok::<_, steve_store::StoreError>(())
            })
            .expect("set");
    };
    for (status, caps, why) in [
        ("paused", r#"["repo.read","repo.write","events"]"#, "已暂停"),
        ("ok", r#"["repo.read","events"]"#, "repo.write"),
    ] {
        set(status, caps);
        let (s, v) = call(
            &h.api,
            Some(&me),
            "POST",
            "/github/comments",
            Some(&json!({"target": "pr", "id": pr, "body": "看起来不错"})),
        )
        .await;
        assert_ne!(s, 200, "{status}: {v}");
        assert!(v.to_string().contains(why), "{status}: {v}");
        assert!(h.fake.comments(REPO, n).is_empty(), "{status}");
    }
    set("ok", r#"["repo.read","repo.write","events"]"#);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/comments",
        Some(&json!({"target": "pr", "id": pr, "body": "看起来不错"})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(h.fake.comments(REPO, n), ["看起来不错"]);
}

/// Y2: GitHub posted the approved comment but the answer was lost: unknown, and the session hears
/// it may be out; the next run finds that comment (same body, no other effect's) and does not post
/// it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_posted_comment_whose_answer_was_lost_is_found_not_posted_twice() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let (n, _) = pr_with_failure(&h, "ok\n").await;
    let c = cx(Some(&id), BOT);
    tool(&h, &c, mcp::COMMENT, json!({"body": "修好了"}))
        .await
        .expect("comment");
    let (dec, _, _) = open_decision(&h, steve_store::github::COMMENT_SUBJECT_TYPE).expect("asked");
    h.fake
        .fail_next_on("/comments", steve_github::fake::Fault::LostAnswer);
    answer(&h, &dec, "yes", "").await;
    assert_eq!(h.fake.comments(REPO, n).len(), 1, "it went out");
    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec]), json!("unknown"));
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec]), json!("done"));
    assert_eq!(h.fake.comments(REPO, n).len(), 1, "not posted twice");
}

/// Y2 (Codex E4 review): a comment that may have been posted and is not on GitHub (it failed, or
/// someone deleted it) is not posted again by itself: stuck, and the session hears why.
#[tokio::test(flavor = "multi_thread")]
async fn a_comment_not_found_after_a_failure_is_not_posted_again() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let (n, _) = pr_with_failure(&h, "ok\n").await;
    let c = cx(Some(&id), BOT);
    tool(&h, &c, mcp::COMMENT, json!({"body": "修好了"}))
        .await
        .expect("comment");
    let (dec, _, _) = open_decision(&h, steve_store::github::COMMENT_SUBJECT_TYPE).expect("asked");
    h.fake.fail_next_on(
        "/comments",
        steve_github::fake::Fault::Status {
            status: 502,
            message: "Bad Gateway".into(),
        },
    );
    answer(&h, &dec, "yes", "").await;
    assert!(h.fake.comments(REPO, n).is_empty());
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    h.gh.settle().await;
    assert!(
        h.fake.comments(REPO, n).is_empty(),
        "not posted again by itself"
    );
    assert_eq!(
        q(&h, Inspect::GhEffectsStateNextAt, &[&dec]),
        json!("unknown|1")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_through_a_pat_says_it_posts_as_your_account() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let (n, _) = pr_with_failure(&h, "ok\n").await;
    // the repo's connection is a PAT: what it posts is yours on GitHub
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| Ok(Seed::UpdateConnectionsAdapter.apply(c, &[])?))
        .expect("pat");
    let c = cx(Some(&id), BOT);
    let o = tool(&h, &c, mcp::COMMENT, json!({"body": "修好了"}))
        .await
        .expect("comment");
    assert!(o.awaiting_approval);
    let (_, question, _) =
        open_decision(&h, steve_store::github::COMMENT_SUBJECT_TYPE).expect("asked");
    assert!(
        question.starts_with(&format!("前端 Bot 想在 PR #{n} 评论（以你的 GitHub 账号")),
        "{question}"
    );
}

#[derive(Default)]
struct CounterMap(Mutex<std::collections::BTreeMap<(String, Vec<(String, String)>), u64>>);

struct LocalCounter {
    key: (String, Vec<(String, String)>),
    map: Arc<CounterMap>,
}

impl metrics::CounterFn for LocalCounter {
    fn increment(&self, value: u64) {
        let mut guard = self.map.0.lock().expect("lock");
        *guard.entry(self.key.clone()).or_insert(0) += value;
    }

    fn absolute(&self, value: u64) {
        let mut guard = self.map.0.lock().expect("lock");
        guard
            .entry(self.key.clone())
            .and_modify(|v| *v = (*v).max(value))
            .or_insert(value);
    }
}

struct LocalMetrics(Arc<CounterMap>);

impl LocalMetrics {
    fn new() -> Self {
        Self(Arc::new(CounterMap::default()))
    }

    fn count(&self, outcome: &str) -> u64 {
        self.metric_count("steve_github_repo_resolve_total", "outcome", outcome)
    }

    fn metric_count(&self, name: &str, label_key: &str, label_value: &str) -> u64 {
        let guard = self.0.0.lock().expect("lock");
        guard
            .get(&(
                name.to_string(),
                vec![(label_key.to_string(), label_value.to_string())],
            ))
            .copied()
            .unwrap_or(0)
    }
}

impl metrics::Recorder for LocalMetrics {
    fn describe_counter(
        &self,
        _key: metrics::KeyName,
        _unit: Option<metrics::Unit>,
        _description: metrics::SharedString,
    ) {
    }
    fn describe_gauge(
        &self,
        _key: metrics::KeyName,
        _unit: Option<metrics::Unit>,
        _description: metrics::SharedString,
    ) {
    }
    fn describe_histogram(
        &self,
        _key: metrics::KeyName,
        _unit: Option<metrics::Unit>,
        _description: metrics::SharedString,
    ) {
    }
    fn register_counter(
        &self,
        key: &metrics::Key,
        _metadata: &metrics::Metadata<'_>,
    ) -> metrics::Counter {
        let labels = key
            .labels()
            .map(|l| (l.key().to_string(), l.value().to_string()))
            .collect();
        metrics::Counter::from_arc(Arc::new(LocalCounter {
            key: (key.name().to_string(), labels),
            map: self.0.clone(),
        }))
    }
    fn register_gauge(
        &self,
        _key: &metrics::Key,
        _metadata: &metrics::Metadata<'_>,
    ) -> metrics::Gauge {
        metrics::Gauge::noop()
    }
    fn register_histogram(
        &self,
        _key: &metrics::Key,
        _metadata: &metrics::Metadata<'_>,
    ) -> metrics::Histogram {
        metrics::Histogram::noop()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn readonly_tools_only_suggest_binding_and_never_mutate_gh_repos() {
    let h = setup().await;
    let me = caller(WS, ME);
    let initial_repo = h
        .env
        .store()
        .read(|c| steve_store::github::repo_of_project(c, WS, PROJECT))
        .expect("read")
        .expect("repo");
    let repo_id = initial_repo.id.clone();

    // Unbind the project so resolution inspects origin via GitNodes::origins.
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": null})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let unbound_rev = h
        .env
        .store()
        .read(|c| steve_store::github::repo_get(c, &repo_id))
        .expect("read")
        .expect("repo")
        .revision;

    // Simulate a restricted agent tampering with .git/config (`git remote set-url origin`) to
    // point at a synced workspace repository and then invoking read-only `steve_github_read`
    // (`status`). Read-only and unconfirmed paths must only suggest the binding and never mutate
    // `gh_repos`.
    git(
        h.work.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/other/unrelated.git",
        ],
    );
    git(
        h.work.path(),
        &[
            "remote",
            "set-url",
            "origin",
            "https://github.com/steve-test/demo.git",
        ],
    );
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let metrics_rec = LocalMetrics::new();
    let guard = metrics::set_default_local_recorder(&metrics_rec);

    let status = tool(&h, &cx(Some(&id), BOT), mcp::STATUS, json!({}))
        .await
        .expect("status");
    assert!(!status.awaiting_approval);
    assert!(
        status.text.contains("repo_suggested")
            && status
                .text
                .contains(&format!("#/settings/connections/github/{repo_id}")),
        "{}",
        status.text
    );

    let open_err = tool(
        &h,
        &cx(Some(&id), BOT),
        mcp::OPEN_PR,
        json!({"title": "fix(github): suggested bind", "body": "Requires explicit bind."}),
    )
    .await
    .expect_err("open_pr must not auto-bind");
    assert!(
        open_err.contains("repo_suggested")
            && open_err.contains(&format!("#/settings/connections/github/{repo_id}")),
        "{open_err}"
    );
    assert_eq!(metrics_rec.count("repo_suggested"), 2);

    let after = h
        .env
        .store()
        .read(|c| steve_store::github::repo_get(c, &repo_id))
        .expect("read")
        .expect("repo");
    assert_eq!(after.project_id, None);
    assert_eq!(after.revision, unbound_rev);

    let audit = h
        .env
        .store()
        .audit_page(WS, ME, None, 20)
        .expect("audit page");
    assert!(
        !audit
            .entries
            .iter()
            .any(|e| e.action == "github.repo_auto_link_project"),
        "read path must never emit github.repo_auto_link_project: {:?}",
        audit.entries
    );

    // Once the owner confirms binding explicitly via PATCH /github/repos/{id}, open_pr succeeds.
    let (s, patched) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": PROJECT})),
    )
    .await;
    assert_eq!(s, 200, "{patched}");

    let o = tool(
        &h,
        &cx(Some(&id), BOT),
        mcp::OPEN_PR,
        json!({"title": "fix(github): explicit bind", "body": "Bound by owner."}),
    )
    .await
    .expect("open_pr after explicit bind");
    assert!(o.awaiting_approval);
    assert_eq!(metrics_rec.count("direct"), 1);
    drop(guard);

    let (dec, _, _) = open_decision(&h, accept::PR_OPEN).expect("decision");
    answer(&h, &dec, "yes", "").await;
    let n = q(&h, Inspect::GhPrsNumber2, &[&id])
        .as_i64()
        .expect("PR opened") as u64;
    let pull = h.fake.pull(REPO, n).expect("pull");
    assert!(pull.draft, "draft PR expected");
    assert_eq!(pull.head_ref, BRANCH);
    assert!(h.fake.branches(REPO).contains_key(BRANCH));
}

#[tokio::test(flavor = "multi_thread")]
async fn push_and_open_does_not_rebind_after_owner_unbinds() {
    let h = setup().await;
    let me = caller(WS, ME);
    let repo_id = h
        .env
        .store()
        .read(|c| steve_store::github::repo_of_project(c, WS, PROJECT))
        .expect("read")
        .expect("repo")
        .id;

    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let o = tool(
        &h,
        &cx(Some(&id), BOT),
        mcp::OPEN_PR,
        json!({"title": "fix(github): unbind race", "body": "Owner unbinds before effect runs."}),
    )
    .await
    .expect("open_pr");
    assert!(o.awaiting_approval);
    let (dec, _, _) = open_decision(&h, accept::PR_OPEN).expect("decision");

    // Settle the decision synchronously without running effects yet, then owner unbinds the repo.
    let (m, who, dec_id) = (h.env.modules.clone(), caller(WS, ME), dec.clone());
    tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m, &who, &dec_id, "yes", "").expect("decision dispatch")
    })
    .await
    .expect("join")
    .expect("resolved");

    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": null})),
    )
    .await;
    assert_eq!(s, 200, "{v}");

    let ran = h.gh.run_effects().await;
    assert_eq!(ran, 1);

    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec]), json!("failed"));
    let repo_after = h
        .env
        .store()
        .read(|c| steve_store::github::repo_get(c, &repo_id))
        .expect("read")
        .expect("repo");
    assert_eq!(repo_after.project_id, None, "must not rebind after unbind");
    assert!(!h.fake.branches(REPO).contains_key(BRANCH));
    assert_eq!(q(&h, Inspect::GhPrsCount, &[]), json!(0));
    assert!(
        h.sink.texts().iter().any(|t| t.contains("开 PR 失败")),
        "expected failure message in session sink: {:?}",
        h.sink.texts()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn readonly_resolve_never_creates_ghost_party_for_non_user_callers() {
    let h = setup().await;
    let me = caller(WS, ME);
    let repo_id = h
        .env
        .store()
        .read(|c| steve_store::github::repo_of_project(c, WS, PROJECT))
        .expect("read")
        .expect("repo")
        .id;

    // Unbind the project and add a personal PAT connection, then revoke the org App connection so
    // only a personal PAT connection remains active.
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": null})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let parties_before_shared =
        steve_store::github::fixtures::table_counts(h.env.store()).expect("counts")["parties"];
    let shared_res =
        h.gh.resolve_project_repo(WS, "svc:default", PROJECT)
            .await
            .expect("resolve with active org connection");
    assert!(
        matches!(
            shared_res,
            steve_github::resolve::ProjectRepoResolution::Unlinked(
                steve_github::resolve::UnlinkedReason::RepoSuggested { .. }
            )
        ),
        "expected repo_suggested with active shared org connection, got {shared_res:?}"
    );
    let parties_after_shared =
        steve_store::github::fixtures::table_counts(h.env.store()).expect("counts")["parties"];
    assert_eq!(parties_after_shared, parties_before_shared);

    let (s, pat_conn) = call(
        &h.api,
        Some(&me),
        "POST",
        "/connections",
        Some(&json!({
            "adapter": "github_pat",
            "fields": {"令牌": defaults::PAT},
            "config": {"api_base": h.fake.url()}
        })),
    )
    .await;
    assert_eq!(s, 200, "{pat_conn}");
    exec(&h, Seed::UpdateConnectionsStatus, &[&"revoked", &h.conn]);

    let counts_before = steve_store::github::fixtures::table_counts(h.env.store()).expect("counts");
    let parties_before = counts_before["parties"];
    let audits_before = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audits")
        .entries
        .len();
    h.env.take_events();

    let id = item(&h, 4, Some(PROJECT), Some(BRANCH));
    for non_user in ["svc:default", BOT, ""] {
        let res =
            h.gh.resolve_project_repo(WS, non_user, PROJECT)
                .await
                .expect("resolve");
        assert!(
            matches!(
                res,
                steve_github::resolve::ProjectRepoResolution::Unlinked(
                    steve_github::resolve::UnlinkedReason::RepoNotAccessible { .. }
                )
            ),
            "expected repo_not_accessible for {non_user:?}, got {res:?}"
        );

        let mut svc_cx = cx(Some(&id), BOT);
        svc_cx.user = non_user.to_string();
        let status = tool(&h, &svc_cx, mcp::STATUS, json!({}))
            .await
            .expect("status");
        assert!(
            status.text.contains("repo_not_accessible"),
            "expected repo_not_accessible in status for {non_user:?}: {}",
            status.text
        );
    }

    let counts_after = steve_store::github::fixtures::table_counts(h.env.store()).expect("counts");
    assert_eq!(counts_after["parties"], parties_before);
    for non_user in ["svc:default", BOT] {
        let ghost = h
            .env
            .store()
            .read(|c| steve_store::Contacts::new(c).me(WS, non_user))
            .expect("read");
        assert!(
            ghost.is_none(),
            "ghost party created for {non_user}: {ghost:?}"
        );
    }
    let audits_after = h.env.store().audit_page(WS, ME, None, 100).expect("audits");
    assert_eq!(audits_after.entries.len(), audits_before);
    assert!(
        !audits_after
            .entries
            .iter()
            .any(|e| e.action == "party.create" && e.actor != ME),
        "unexpected party.create audit: {:?}",
        audits_after.entries
    );
    let party_events: Vec<_> = h
        .env
        .take_events()
        .into_iter()
        .filter(|e| matches!(e.as_domain(), Some(steve_types::DomainEvent::People(_))))
        .collect();
    assert!(
        party_events.is_empty(),
        "unexpected party SSE events: {party_events:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn revoked_connection_is_filtered_in_resolve_prompt_and_patch() {
    use steve_modules::context::PromptContext as _;

    let h = setup().await;
    let me = caller(WS, ME);
    let store = h.env.store();
    let repo_id = store
        .read(|c| steve_store::github::repo_of_project(c, WS, PROJECT))
        .expect("read")
        .expect("repo")
        .id;
    let id = item(&h, 5, Some(PROJECT), Some(BRANCH));
    let it = store.items().get(&id).unwrap().unwrap();

    exec(&h, Seed::UpdateConnectionsStatus, &[&"revoked", &h.conn]);

    let res =
        h.gh.resolve_project_repo(WS, ME, PROJECT)
            .await
            .expect("resolve");
    assert!(
        matches!(
            res,
            steve_github::resolve::ProjectRepoResolution::Unlinked(
                steve_github::resolve::UnlinkedReason::RepoConnectionRevoked { .. }
            )
        ),
        "expected repo_connection_revoked, got {res:?}"
    );
    let status = tool(&h, &cx(Some(&id), BOT), mcp::STATUS, json!({}))
        .await
        .expect("status");
    assert!(
        status.text.contains("repo_connection_revoked")
            && status.text.contains("#/settings/connections/github"),
        "{}",
        status.text
    );
    let open_err = tool(
        &h,
        &cx(Some(&id), BOT),
        mcp::OPEN_PR,
        json!({"title": "fix", "body": "body"}),
    )
    .await
    .expect_err("open_pr must fail on revoked connection");
    assert!(open_err.contains("repo_connection_revoked"), "{open_err}");

    assert!(
        steve_github::prompt::GhPromptContext
            .session(store, WS, &it)
            .is_none(),
        "prompt context must stay empty when all GitHub connections are revoked"
    );

    // Explicit re-bind under a revoked connection is rejected (409), while unbinding stays allowed.
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": PROJECT})),
    )
    .await;
    assert_eq!(s, 409, "{v}");

    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": null})),
    )
    .await;
    assert_eq!(s, 200, "{v}");

    let after_unbind =
        h.gh.resolve_project_repo(WS, ME, PROJECT)
            .await
            .expect("resolve");
    assert!(
        matches!(
            after_unbind,
            steve_github::resolve::ProjectRepoResolution::Unlinked(
                steve_github::resolve::UnlinkedReason::NoGitHubConnection {
                    detected_origin: Some(_),
                    ..
                }
            )
        ),
        "expected no_github_connection after unbinding revoked repo, got {after_unbind:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn storage_error_is_typed_recorded_and_never_leaks_sqlite_details() {
    let h = setup().await;
    let id = item(&h, 9, Some(PROJECT), Some(BRANCH));
    exec(&h, Seed::DropGhRepos, &[]);

    let metrics_rec = LocalMetrics::new();
    let guard = metrics::set_default_local_recorder(&metrics_rec);

    let err =
        h.gh.resolve_project_repo(WS, ME, PROJECT)
            .await
            .expect_err("dropped table must return ResolveError::Storage");
    assert!(matches!(
        err,
        steve_github::resolve::ResolveError::Storage(_)
    ));
    let err_lower = err.to_string().to_lowercase();
    assert!(!err_lower.contains("sqlite"), "{err}");
    assert!(!err_lower.contains("no such table"), "{err}");
    assert!(!err_lower.contains("gh_repos"), "{err}");

    let mcp_err = tool(&h, &cx(Some(&id), BOT), mcp::STATUS, json!({}))
        .await
        .expect_err("mcp status must surface opaque internal error on storage failure");
    assert_eq!(
        mcp_err,
        "Steve could not do this right now. Try again later."
    );
    assert_eq!(metrics_rec.count("storage_error"), 2);
    drop(guard);
}

#[tokio::test(flavor = "multi_thread")]
async fn gh_prompt_context_reflects_repo_and_connection_state() {
    use steve_modules::context::PromptContext as _;

    let h = setup().await;
    let me = caller(WS, ME);
    let store = h.env.store();
    let repo_id = store
        .read(|c| steve_store::github::repo_of_project(c, WS, PROJECT))
        .expect("read")
        .expect("repo")
        .id;

    let enabled_id = item(&h, 10, Some(PROJECT), Some(BRANCH));
    let enabled_item = store.items().get(&enabled_id).unwrap().unwrap();
    let enabled = steve_github::prompt::GhPromptContext
        .session(store, WS, &enabled_item)
        .expect("enabled prompt context");
    assert!(
        enabled.task_context.contains(REPO),
        "{}",
        enabled.task_context
    );
    assert!(
        enabled.task_context.contains("steve_github_open_pr"),
        "{}",
        enabled.task_context
    );

    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let disabled = steve_github::prompt::GhPromptContext
        .session(store, WS, &enabled_item)
        .expect("disabled prompt context");
    assert!(
        disabled
            .task_context
            .contains(&format!("#/settings/connections/github/{repo_id}"))
            && disabled.task_context.contains("disabled"),
        "{}",
        disabled.task_context
    );

    let unbound_prj = store
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "UnboundGit".into(),
                device_id: "node_remote_1".into(),
                path: "/tmp/unbound".into(),
                kind: "git".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let unbound_id = item(&h, 11, Some(&unbound_prj.id), Some(BRANCH));
    let unbound_item = store.items().get(&unbound_id).unwrap().unwrap();
    let unbound = steve_github::prompt::GhPromptContext
        .session(store, WS, &unbound_item)
        .expect("unbound git project prompt context");
    assert!(
        unbound.task_context.contains("steve_github_read")
            && unbound
                .task_context
                .contains("#/settings/connections/github")
            && !unbound.task_context.contains("auto-bind"),
        "{}",
        unbound.task_context
    );

    store
        .projects()
        .patch(
            &unbound_prj.id,
            &steve_store::ProjectPatch {
                archived: Some(true),
                ..Default::default()
            },
            ME,
        )
        .unwrap();
    assert!(
        steve_github::prompt::GhPromptContext
            .session(store, WS, &unbound_item)
            .is_none(),
        "archived project should emit no prompt context"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn open_pr_through_pat_notes_it_posts_as_your_account() {
    let h = setup().await;
    let id = item(&h, 2, Some(PROJECT), Some(BRANCH));
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|c| Ok(Seed::UpdateConnectionsAdapter.apply(c, &[])?))
        .expect("pat");
    let o = tool(
        &h,
        &cx(Some(&id), BOT),
        mcp::OPEN_PR,
        json!({"title": "feat: pat note", "body": "Body"}),
    )
    .await
    .expect("open_pr");
    assert!(o.awaiting_approval);
    let (dec_id, question, _) = open_decision(&h, accept::PR_OPEN).expect("asked");
    assert!(question.is_empty());
    let stored = h
        .env
        .store()
        .read(|r| steve_store::decision_repo::get(r, &dec_id))
        .unwrap()
        .unwrap();
    match stored.question_template {
        Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            pat_login: Some(login),
            ..
        }) => assert!(!login.is_empty(), "expected non-empty PAT login"),
        other => panic!("expected OpenGithubPullRequest with pat_login, got: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_repo_returns_repo_disabled_with_recovery_route() {
    let h = setup().await;
    let me = caller(WS, ME);
    let repo_id = h
        .env
        .store()
        .read(|c| steve_store::github::repo_of_project(c, WS, PROJECT))
        .expect("read")
        .expect("repo")
        .id;
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, 200, "{v}");

    let id = item(&h, 3, Some(PROJECT), Some(BRANCH));
    let status = tool(&h, &cx(Some(&id), BOT), mcp::STATUS, json!({}))
        .await
        .expect("status");
    assert!(
        status.text.contains("repo_disabled")
            && status
                .text
                .contains(&format!("#/settings/connections/github/{repo_id}")),
        "{}",
        status.text
    );
    let err = tool(
        &h,
        &cx(Some(&id), BOT),
        mcp::OPEN_PR,
        json!({"title": "fix", "body": "body"}),
    )
    .await
    .expect_err("open_pr error");
    assert!(
        err.contains("repo_disabled")
            && err.contains(&format!("#/settings/connections/github/{repo_id}")),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn patch_repo_enforces_connection_ownership_and_revoked_enable_guard() {
    let h = setup().await;
    let me = caller(WS, ME);
    let other = caller(WS, OTHER);
    let store = h.env.store();

    let pat_gh_id = h.fake.add_repo("steve-test/pat-owned", true, "main");
    let (s, pat_conn) = call(
        &h.api,
        Some(&me),
        "POST",
        "/connections",
        Some(&json!({
            "adapter": "github_pat",
            "fields": {"令牌": defaults::PAT},
            "config": {"api_base": h.fake.url()}
        })),
    )
    .await;
    assert_eq!(s, 200, "{pat_conn}");
    let pat_conn_id = pat_conn["id"].as_str().expect("pat conn id").to_string();

    let other_prj = store
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "PatProject".into(),
                device_id: "hub".into(),
                path: "/tmp/pat-project".into(),
                kind: "git".into(),
                ..Default::default()
            },
        )
        .expect("project");
    let extra_prj = store
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "ExtraProject".into(),
                device_id: "hub".into(),
                path: "/tmp/extra-project".into(),
                kind: "git".into(),
                ..Default::default()
            },
        )
        .expect("extra project");

    let (s, linked) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({
            "connection_id": pat_conn_id,
            "gh_id": pat_gh_id,
            "project_id": other_prj.id
        })),
    )
    .await;
    assert_eq!(s, 200, "{linked}");
    let repo_id = linked["id"].as_str().expect("repo_id").to_string();

    // Another workspace member cannot mutate any field on someone else's personal PAT repository.
    for payload in [
        json!({"project_id": null}),
        json!({"project_id": extra_prj.id}),
        json!({"enabled": false}),
        json!({"enabled": true}),
        json!({"settings": {"merge_method": "rebase"}}),
    ] {
        let (s, v) = call(
            &h.api,
            Some(&other),
            "PATCH",
            &format!("/github/repos/{repo_id}"),
            Some(&payload),
        )
        .await;
        assert_eq!(s, 404, "expected 404 for {payload}: {v}");
    }
    let unchanged = store
        .read(|c| steve_store::github::repo_get(c, &repo_id))
        .expect("read")
        .expect("repo");
    assert_eq!(unchanged.project_id.as_deref(), Some(other_prj.id.as_str()));
    assert!(unchanged.enabled);
    assert_eq!(unchanged.revision, 1);

    // Owner disables repo, connection is revoked, then re-enabling or re-binding is refused (409),
    // while unbinding remains allowed for the connection owner.
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, 200, "{v}");

    exec(
        &h,
        Seed::UpdateConnectionsStatus,
        &[&"revoked", &pat_conn_id],
    );

    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"enabled": true})),
    )
    .await;
    assert_eq!(
        s, 409,
        "re-enabling under revoked connection must fail: {v}"
    );
    let after_enable = store
        .read(|c| steve_store::github::repo_get(c, &repo_id))
        .expect("read")
        .expect("repo");
    assert!(!after_enable.enabled);

    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": extra_prj.id})),
    )
    .await;
    assert_eq!(s, 409, "re-binding under revoked connection must fail: {v}");

    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": null})),
    )
    .await;
    assert_eq!(
        s, 200,
        "owner unbind under revoked connection must succeed: {v}"
    );
    assert_eq!(v["project"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn disabled_repo_fallback_hides_invisible_pat_and_excludes_other_active_project() {
    let h = setup().await;
    let me = caller(WS, ME);
    let store = h.env.store();

    let app_repo_id = store
        .read(|c| steve_store::github::repo_of_project(c, WS, PROJECT))
        .expect("read")
        .expect("repo")
        .id;
    let (s, v) = call(
        &h.api,
        Some(&me),
        "DELETE",
        &format!("/github/repos/{app_repo_id}"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");

    // Case 1: Disabled & unbound repository on ME's personal PAT while shared org App is active.
    let (s, pat_conn) = call(
        &h.api,
        Some(&me),
        "POST",
        "/connections",
        Some(&json!({
            "adapter": "github_pat",
            "fields": {"令牌": defaults::PAT},
            "config": {"api_base": h.fake.url()}
        })),
    )
    .await;
    assert_eq!(s, 200, "{pat_conn}");
    let pat_conn_id = pat_conn["id"].as_str().expect("pat conn id").to_string();

    let (s, pat_linked) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({"connection_id": pat_conn_id, "gh_id": defaults::REPO_ID})),
    )
    .await;
    assert_eq!(s, 200, "{pat_linked}");
    let pat_repo_id = pat_linked["id"].as_str().expect("pat repo id").to_string();
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{pat_repo_id}"),
        Some(&json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, 200, "{v}");

    let item_id = item(&h, 12, Some(PROJECT), Some(BRANCH));
    for hidden_caller in ["svc:default", BOT, "", OTHER] {
        let res =
            h.gh.resolve_project_repo(WS, hidden_caller, PROJECT)
                .await
                .expect("resolve");
        assert!(
            matches!(
                res,
                steve_github::resolve::ProjectRepoResolution::Unlinked(
                    steve_github::resolve::UnlinkedReason::RepoNotAccessible { .. }
                )
            ),
            "expected repo_not_accessible for {hidden_caller:?} with active org app, got {res:?}"
        );
        let mut hidden_cx = cx(Some(&item_id), BOT);
        hidden_cx.user = hidden_caller.to_string();
        let status = tool(&h, &hidden_cx, mcp::STATUS, json!({}))
            .await
            .expect("status");
        assert!(
            status.text.contains("repo_not_accessible") && !status.text.contains(&pat_repo_id),
            "status leaked invisible pat_repo_id for {hidden_caller:?}: {}",
            status.text
        );
    }

    let owner_res =
        h.gh.resolve_project_repo(WS, ME, PROJECT)
            .await
            .expect("resolve owner");
    assert!(
        matches!(
            owner_res,
            steve_github::resolve::ProjectRepoResolution::Unlinked(
                steve_github::resolve::UnlinkedReason::RepoDisabled { ref repo_id, .. }
            ) if repo_id == &pat_repo_id
        ),
        "expected repo_disabled for PAT owner, got {owner_res:?}"
    );

    // Subcase 1b: Even when the shared org App is revoked, callers who cannot see ME's PAT get RepoNotAccessible.
    exec(&h, Seed::UpdateConnectionsStatus, &[&"revoked", &h.conn]);
    for hidden_caller in ["svc:default", BOT, "", OTHER] {
        let res =
            h.gh.resolve_project_repo(WS, hidden_caller, PROJECT)
                .await
                .expect("resolve");
        assert!(
            matches!(
                res,
                steve_github::resolve::ProjectRepoResolution::Unlinked(
                    steve_github::resolve::UnlinkedReason::RepoNotAccessible { .. }
                )
            ),
            "expected repo_not_accessible for {hidden_caller:?} without org app, got {res:?}"
        );
    }

    // Case 2: Disabled repo bound to another active project -> RepoBoundElsewhere (for visible caller)
    // and RepoNotAccessible (for invisible PAT callers).
    let other_active = store
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "OtherActiveGit".into(),
                device_id: "hub".into(),
                path: "/tmp/other-active".into(),
                kind: "git".into(),
                ..Default::default()
            },
        )
        .expect("other active git");
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{pat_repo_id}"),
        Some(&json!({"project_id": other_active.id})),
    )
    .await;
    assert_eq!(s, 200, "{v}");

    let owner_bound =
        h.gh.resolve_project_repo(WS, ME, PROJECT)
            .await
            .expect("resolve owner bound elsewhere");
    assert!(
        matches!(
            owner_bound,
            steve_github::resolve::ProjectRepoResolution::Unlinked(
                steve_github::resolve::UnlinkedReason::RepoBoundElsewhere {
                    ref repo_id,
                    ref other_project_id,
                    ..
                }
            ) if repo_id == &pat_repo_id && other_project_id == &other_active.id
        ),
        "expected repo_bound_elsewhere for disabled repo bound elsewhere, got {owner_bound:?}"
    );
    for hidden_caller in ["svc:default", OTHER] {
        let res =
            h.gh.resolve_project_repo(WS, hidden_caller, PROJECT)
                .await
                .expect("resolve hidden bound elsewhere");
        assert!(
            matches!(
                res,
                steve_github::resolve::ProjectRepoResolution::Unlinked(
                    steve_github::resolve::UnlinkedReason::RepoNotAccessible { .. }
                )
            ),
            "expected repo_not_accessible for hidden disabled repo bound elsewhere ({hidden_caller}), got {res:?}"
        );
    }

    // Re-verify on a workspace-visible org App repo bound to other_active and disabled.
    let (s, v) = call(
        &h.api,
        Some(&me),
        "DELETE",
        &format!("/github/repos/{pat_repo_id}"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    exec(&h, Seed::UpdateConnectionsStatus, &[&"ok", &h.conn]);
    let (s, shared_linked) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({
            "connection_id": h.conn,
            "gh_id": defaults::REPO_ID,
            "project_id": other_active.id
        })),
    )
    .await;
    assert_eq!(s, 200, "{shared_linked}");
    let shared_repo_id = shared_linked["id"]
        .as_str()
        .expect("shared repo id")
        .to_string();
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{shared_repo_id}"),
        Some(&json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, 200, "{v}");

    for visible_caller in [ME, OTHER, BOT] {
        let res =
            h.gh.resolve_project_repo(WS, visible_caller, PROJECT)
                .await
                .expect("resolve shared disabled bound elsewhere");
        assert!(
            matches!(
                res,
                steve_github::resolve::ProjectRepoResolution::Unlinked(
                    steve_github::resolve::UnlinkedReason::RepoBoundElsewhere {
                        ref repo_id,
                        ref other_project_id,
                        ..
                    }
                ) if repo_id == &shared_repo_id && other_project_id == &other_active.id
            ),
            "expected repo_bound_elsewhere for shared disabled repo bound elsewhere ({visible_caller}), got {res:?}"
        );
    }
}

async fn assert_revoked_pr_blocks_all_tools(
    h: &H,
    item_id: &str,
    conn_id: &str,
    pr_number: u64,
    job_id: u64,
) {
    let tool_cx = cx(Some(item_id), BOT);
    let before = tool(h, &tool_cx, mcp::STATUS, json!({}))
        .await
        .expect("status before revoke");
    assert!(
        before.text.contains(&format!("#{pr_number}")),
        "expected existing PR #{pr_number} before revoke, got: {}",
        before.text
    );

    // Clear recorded calls without revoking tokens on the fake server so any guard bypass
    // would succeed in making real external API requests with the stored credential.
    h.fake.clear_calls();
    exec(h, Seed::UpdateConnectionsStatus, &[&"revoked", &conn_id]);

    let status = tool(h, &tool_cx, mcp::STATUS, json!({}))
        .await
        .expect("status after revoke");
    assert!(!status.awaiting_approval);
    assert!(
        status.text.contains("repo_connection_revoked")
            && status.text.contains("#/settings/connections/github")
            && !status.text.contains(&format!("#{pr_number}")),
        "status leaked revoked PR or missed repo_connection_revoked: {}",
        status.text
    );

    for job in ["build".to_string(), job_id.to_string()] {
        let err = tool(h, &tool_cx, mcp::CI_LOG, json!({"job": job}))
            .await
            .expect_err("ci_log must fail after revoke");
        assert!(
            err.contains("repo_connection_revoked"),
            "ci_log({job}) error: {err}"
        );
    }

    for args in [
        json!({"body": "comment after revoke"}),
        json!({"body": "explicit pr", "number": pr_number}),
    ] {
        let err = tool(h, &tool_cx, mcp::COMMENT, args.clone())
            .await
            .expect_err("comment must fail after revoke");
        assert!(
            err.contains("repo_connection_revoked"),
            "comment({args}) error: {err}"
        );
    }

    let open_err = tool(
        h,
        &tool_cx,
        mcp::OPEN_PR,
        json!({"title": "fix", "body": "body"}),
    )
    .await
    .expect_err("open_pr must fail after revoke");
    assert!(
        open_err.contains("repo_connection_revoked"),
        "open_pr error: {open_err}"
    );

    let open_issue_err = tool(
        h,
        &tool_cx,
        mcp::OPEN_ISSUE,
        json!({"title": "fix", "body": "body"}),
    )
    .await
    .expect_err("open_issue must fail after revoke");
    assert!(
        open_issue_err.contains("repo_connection_revoked"),
        "open_issue error: {open_issue_err}"
    );

    assert!(
        h.fake.calls().is_empty(),
        "expected zero external GitHub API calls after connection revocation, got: {:?}",
        h.fake.calls()
    );
    assert!(open_decision(h, steve_store::github::COMMENT_SUBJECT_TYPE).is_none());
    assert!(open_decision(h, accept::PR_OPEN).is_none());
    assert!(open_decision(h, accept::ISSUE_OPEN).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn revoked_connection_with_existing_pr_blocks_all_github_mcp_tools() {
    // Case 1: GitHub App connection with synced gh_prs + failed Actions job.
    let h_app = setup().await;
    let app_item = item(&h_app, 1, Some(PROJECT), Some(BRANCH));
    let (app_pr, app_job) = pr_with_failure(&h_app, "step 1\n##[error]app boom\n").await;
    assert_revoked_pr_blocks_all_tools(&h_app, &app_item, &h_app.conn, app_pr, app_job).await;

    // Case 2: PAT connection with synced gh_prs + failed Actions job.
    let h_pat = setup().await;
    let me = caller(WS, ME);
    let app_repo_id = h_pat
        .env
        .store()
        .read(|c| steve_store::github::repo_of_project(c, WS, PROJECT))
        .expect("read")
        .expect("repo")
        .id;
    let (s, v) = call(
        &h_pat.api,
        Some(&me),
        "DELETE",
        &format!("/github/repos/{app_repo_id}"),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");

    let (s, pat_conn) = call(
        &h_pat.api,
        Some(&me),
        "POST",
        "/connections",
        Some(&json!({
            "adapter": "github_pat",
            "fields": {"令牌": defaults::PAT},
            "config": {"api_base": h_pat.fake.url()}
        })),
    )
    .await;
    assert_eq!(s, 200, "{pat_conn}");
    let pat_conn_id = pat_conn["id"].as_str().expect("pat conn id").to_string();

    let (s, pat_linked) = call(
        &h_pat.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({
            "connection_id": pat_conn_id,
            "gh_id": defaults::REPO_ID,
            "project_id": PROJECT
        })),
    )
    .await;
    assert_eq!(s, 200, "{pat_linked}");

    let pat_item = item(&h_pat, 2, Some(PROJECT), Some(BRANCH));
    let (pat_pr, pat_job) = pr_with_failure(&h_pat, "step 1\n##[error]pat boom\n").await;
    assert_revoked_pr_blocks_all_tools(&h_pat, &pat_item, &pat_conn_id, pat_pr, pat_job).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn open_issue_approval_flow_links_issue_and_prevents_duplicates_before_pr() {
    use steve_types::DecisionPrompt;

    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c = cx(Some(&id), BOT);

    let o = tool(
        &h,
        &c,
        mcp::OPEN_ISSUE,
        json!({
            "title": "Track retry timeout fix",
            "body": "Needed so the PR can reference Closes #N.",
            "labels": ["bug", "ci", "bug"]
        }),
    )
    .await
    .expect("open_issue");
    assert!(o.awaiting_approval);
    assert!(o.text.starts_with("Approval requested. End your turn now."));
    assert!(
        h.fake
            .calls_to("POST", &format!("/repos/{REPO}/issues"))
            .is_empty(),
        "must not create issue before owner approval"
    );

    let (dec_id, _question, draft) = open_decision(&h, accept::ISSUE_OPEN).expect("asked");
    assert_eq!(
        draft,
        "Track retry timeout fix\n\nNeeded so the PR can reference Closes #N."
    );
    let dec = h
        .env
        .store()
        .read(|r| steve_store::decision_repo::get(r, &dec_id))
        .expect("read decision")
        .expect("decision");
    assert_eq!(
        dec.question_template,
        Some(DecisionPrompt::OpenGithubIssue {
            repo: REPO.into(),
            title: "Track retry timeout fix".into(),
            public_repo: false,
            labels: vec!["bug".into(), "ci".into()],
            pat_login: None,
            disclosure_warning: None,
        })
    );

    // Second request while pending is refused.
    let err = tool(
        &h,
        &c,
        mcp::OPEN_ISSUE,
        json!({"title": "Another", "body": "Body"}),
    )
    .await
    .expect_err("pending");
    assert!(err.contains("has not answered"), "{err}");

    // Non-owner cannot approve opening a GitHub issue.
    let other_who = caller(WS, OTHER);
    let m = h.env.modules.clone();
    let dec_for_other = dec_id.clone();
    let other_res = tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m, &other_who, &dec_for_other, "yes", "").expect("module")
    })
    .await
    .expect("join");
    assert!(other_res.is_err(), "non-owner approval must be refused");
    assert!(h.fake.issues_of(REPO).is_empty());

    // Owner approves with edited title/body -> issue created, synced, linked to item, and session told.
    answer(
        &h,
        &dec_id,
        "yes",
        "Fix retry timeout on webhook worker\n\nUpdated description from owner.",
    )
    .await;
    let created = h.fake.issues_of(REPO);
    assert_eq!(created.len(), 1);
    let issue = &created[0];
    assert_eq!(issue.title, "Fix retry timeout on webhook worker");
    assert_eq!(issue.body, "Updated description from owner.");
    assert_eq!(issue.labels, vec!["bug", "ci"]);

    let linked = h
        .env
        .store()
        .read(|r| steve_store::github::issues_of_item(r, WS, &id))
        .expect("issues_of_item");
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].number, issue.number as i64);

    let told = h.sink.texts();
    assert_eq!(told.len(), 1);
    assert!(
        told[0].contains(&format!("Issue #{} 已创建", issue.number))
            && told[0].contains(&format!("Closes #{}", issue.number)),
        "{}",
        told[0]
    );

    // `steve_github_status` now shows the linked issue so the agent can reuse Closes #N in its PR.
    let st = tool(&h, &c, mcp::STATUS, json!({})).await.expect("status");
    assert!(
        st.text.contains("Linked issues:")
            && st
                .text
                .contains(&format!("#{} Fix retry timeout", issue.number)),
        "{}",
        st.text
    );

    // Asking to open another issue on the same item while this linked issue is open is refused.
    let dup = tool(
        &h,
        &c,
        mcp::OPEN_ISSUE,
        json!({"title": "Second issue", "body": "Should reuse existing"}),
    )
    .await
    .expect_err("duplicate linked issue");
    assert!(dup.contains(&format!("Closes #{}", issue.number)), "{dup}");
}

#[tokio::test(flavor = "multi_thread")]
async fn open_issue_reuses_existing_open_repo_issue_and_handles_rejection() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c = cx(Some(&id), BOT);

    // Seed an existing open issue in the repository (not linked to the item yet).
    let repo_row = h
        .env
        .store()
        .read(|r| steve_store::github::repo_of_project(r, WS, PROJECT))
        .expect("read")
        .expect("repo");
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            steve_store::github::upsert_issue(
                tx,
                &steve_store::github::IssueRow {
                    id: "ghi_existing_77".into(),
                    workspace_id: WS.into(),
                    repo_id: repo_row.id.clone(),
                    number: 77,
                    title: "Fix timeout on retry".into(),
                    url: format!("https://github.com/{REPO}/issues/77"),
                    state: "open".into(),
                    labels: vec!["bug".into()],
                    author_login: defaults::USER.into(),
                    author_account_id: None,
                    item_id: None,
                    created: 100,
                    updated: 200,
                },
            )?;
            Ok(())
        })
        .expect("seed existing issue");

    // Status surfaces existing open issues in the repo for reuse before PR.
    let st = tool(&h, &c, mcp::STATUS, json!({})).await.expect("status");
    assert!(
        st.text.contains("Open issues in") && st.text.contains("#77 Fix timeout on retry"),
        "{}",
        st.text
    );

    // Exact normalized title match is refused with reuse guidance.
    let err = tool(
        &h,
        &c,
        mcp::OPEN_ISSUE,
        json!({"title": "  fix timeout on retry ", "body": "Details"}),
    )
    .await
    .expect_err("matching open issue");
    assert!(err.contains("Closes #77"), "{err}");

    // Distinct title opens an approval card; owner rejection sends nothing to GitHub.
    tool(
        &h,
        &c,
        mcp::OPEN_ISSUE,
        json!({"title": "Distinct tracking issue", "body": "Details"}),
    )
    .await
    .expect("open_issue");
    let (dec_id, _, _) = open_decision(&h, accept::ISSUE_OPEN).expect("asked");
    answer(&h, &dec_id, "no", "").await;
    assert!(
        h.fake
            .calls_to("POST", &format!("/repos/{REPO}/issues"))
            .is_empty()
    );
    assert_eq!(h.sink.texts(), [accept::ISSUE_DENIED]);
}

#[tokio::test(flavor = "multi_thread")]
async fn open_issue_public_repo_boundary_flags_public_visibility_and_outbound_disclosure() {
    use steve_modules::outbound::{
        Audience, CheckCx, CheckResult, KnowledgeUse, OutboundCheck, Span, Verdict,
    };
    use steve_types::{DecisionPrompt, OutboundDisclosureWarning};

    struct PublicLeakCheck;

    #[async_trait]
    impl OutboundCheck for PublicLeakCheck {
        async fn check(
            &self,
            _cx: &CheckCx,
            audience: &Audience,
            text: &str,
            _knowledge: &[KnowledgeUse],
        ) -> CheckResult {
            assert!(audience.external, "GitHub audience must be external");
            assert!(
                audience.description.contains("公开仓库"),
                "public repo audience must say 公开仓库: {}",
                audience.description
            );
            if text.contains("INTERNAL-SECRET-CODENAME") {
                CheckResult {
                    verdict: Verdict::Leak,
                    entries: Vec::new(),
                    spans: vec![Span {
                        text: "INTERNAL-SECRET-CODENAME".into(),
                        reason: "internal codename".into(),
                    }],
                    check_model: Some("test-check".into()),
                    skipped: None,
                }
            } else {
                CheckResult {
                    verdict: Verdict::Pass,
                    entries: Vec::new(),
                    spans: Vec::new(),
                    check_model: Some("test-check".into()),
                    skipped: None,
                }
            }
        }
    }

    // Build harness with PublicLeakCheck registered and a public repository (private = false).
    let fake = FakeGitHub::start().await.expect("fake github");
    let bare = fake.bare_remote(REPO).expect("bare remote");
    let git_root = bare
        .parent()
        .and_then(Path::parent)
        .expect("root")
        .display()
        .to_string();
    let work = tempfile::tempdir().expect("work");
    let w = work.path();
    git(w, &["init", "-q", "-b", "main"]);
    commit(w, "a.txt", "hi\n");
    git(
        w,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/steve-test/demo.git",
        ],
    );
    git(w, &["push", "-q", &bare.display().to_string(), "main:main"]);

    let mut slot = None;
    let env = TestEnv::new(|r| {
        connections::register(r);
        slot = Some(accept::register(r));
        r.outbound_check(Box::new(PublicLeakCheck));
    });
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    vault.init(WS, ME).expect("vault init");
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
            git_base: git_root,
            ..Default::default()
        },
        std::sync::Arc::new(steve_runtime::cache::Caches::new(Default::default())),
    );
    slot.expect("slot").bind(&gh);
    let sink = Arc::new(Sink::default());
    gh.set_session_sink(sink.clone());
    let api = manifest::routes(gh.clone())
        .merge(repos::routes(gh.clone()))
        .merge(comment::routes(gh.clone()))
        .merge(connections::routes(conns.clone()))
        .with_state(env.modules.clone());
    env.store()
        .write::<_, steve_store::StoreError>(|c| {
            Seed::InsertProjects2.apply(c, &[&PROJECT, &WS, &w.display().to_string()])?;
            Seed::InsertBots2.apply(c, &[&BOT, &WS, &"前端 Bot"])?;
            Seed::InsertBotWorkspaces.apply(c, &[&BOT, &WS])?;
            Ok(())
        })
        .expect("seed");
    let mut h = H {
        env,
        _keys: keys,
        gh,
        api,
        fake,
        sink,
        work,
        conn: String::new(),
    };
    h.conn = install(&h).await;
    let me = caller(WS, ME);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({"connection_id": h.conn, "gh_id": defaults::REPO_ID, "project_id": PROJECT})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    // Mark repo as public (`private = false`).
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            let mut r = steve_store::github::repo_of_project(tx, WS, PROJECT)?.expect("repo");
            r.private = false;
            steve_store::github::update_repo(tx, &r)?;
            Ok(())
        })
        .expect("mark public");

    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c = cx(Some(&id), BOT);
    let body = "Mentions INTERNAL-SECRET-CODENAME in diagnostics";
    let o = tool(
        &h,
        &c,
        mcp::OPEN_ISSUE,
        json!({"title": "Public bug report", "body": body}),
    )
    .await
    .expect("open_issue");
    assert!(o.awaiting_approval);

    let (dec_id, _, draft) = open_decision(&h, accept::ISSUE_OPEN).expect("asked");
    // No auto-masking: draft stays verbatim for owner inspection.
    assert!(draft.contains("INTERNAL-SECRET-CODENAME"), "{draft}");
    let dec = h
        .env
        .store()
        .read(|r| steve_store::decision_repo::get(r, &dec_id))
        .expect("read")
        .expect("dec");
    assert_eq!(
        dec.question_template,
        Some(DecisionPrompt::OpenGithubIssue {
            repo: REPO.into(),
            title: "Public bug report".into(),
            public_repo: true,
            labels: vec![],
            pat_login: None,
            disclosure_warning: Some(OutboundDisclosureWarning::Leak),
        })
    );

    // Owner edits out internal text and approves -> published cleanly to public repo.
    answer(
        &h,
        &dec_id,
        "yes",
        "Public bug report\n\nSanitized public description.",
    )
    .await;
    let created = h.fake.issues_of(REPO);
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].body, "Sanitized public description.");
}

#[tokio::test(flavor = "multi_thread")]
async fn open_issue_rejects_repo_rebind_and_private_to_public_drift() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c = cx(Some(&id), BOT);

    let orig_repo = h
        .env
        .store()
        .read(|r| steve_store::github::repo_of_project(r, WS, PROJECT))
        .expect("read")
        .expect("orig repo");

    // 1. Repository rebound between card creation and execution -> Fail::definite, zero POSTs.
    tool(
        &h,
        &c,
        mcp::OPEN_ISSUE,
        json!({"title": "Before rebind", "body": "Details"}),
    )
    .await
    .expect("open_issue");
    let (dec_rebind, _, _) = open_decision(&h, accept::ISSUE_OPEN).expect("asked");

    let other_gh_id = h.fake.add_repo("steve-test/other", true, "main");
    let other_repo_id = "ghr_other_rebind";
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            let mut orig = steve_store::github::repo_of_project(tx, WS, PROJECT)?.expect("repo");
            orig.project_id = None;
            steve_store::github::update_repo(tx, &orig)?;
            steve_store::github::insert_repo(
                tx,
                &steve_store::github::RepoRow {
                    id: other_repo_id.into(),
                    workspace_id: WS.into(),
                    connection_id: h.conn.clone(),
                    gh_id: other_gh_id as i64,
                    owner: "steve-test".into(),
                    name: "other".into(),
                    full_name: "steve-test/other".into(),
                    default_branch: "main".into(),
                    private: true,
                    project_id: Some(PROJECT.into()),
                    ingest: "poll".into(),
                    hook_id: None,
                    last_delivery: None,
                    poll_state: json!({}),
                    settings: json!({}),
                    enabled: true,
                    revision: 1,
                    created: 100,
                    updated: 100,
                },
            )?;
            Ok(())
        })
        .expect("rebind project to other repo");

    answer(&h, &dec_rebind, "yes", "").await;
    assert_eq!(
        q(&h, Inspect::GhEffectsState, &[&dec_rebind]),
        json!("failed")
    );
    assert!(
        h.fake
            .calls_to("POST", &format!("/repos/{REPO}/issues"))
            .is_empty()
    );
    assert!(
        h.fake
            .calls_to("POST", "/repos/steve-test/other/issues")
            .is_empty()
    );

    // Rebind back to the original private repository for visibility escalation checks.
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            let mut other = steve_store::github::repo_get(tx, other_repo_id)?.expect("other");
            other.project_id = None;
            steve_store::github::update_repo(tx, &other)?;
            let mut orig = steve_store::github::repo_get(tx, &orig_repo.id)?.expect("orig");
            orig.project_id = Some(PROJECT.into());
            steve_store::github::update_repo(tx, &orig)?;
            Ok(())
        })
        .expect("rebind back to orig repo");

    // 2. Local DB private -> public flip while pending -> Fail::definite, zero POSTs.
    tool(
        &h,
        &c,
        mcp::OPEN_ISSUE,
        json!({"title": "Local public flip", "body": "Details"}),
    )
    .await
    .expect("open_issue");
    let (dec_local_pub, _, _) = open_decision(&h, accept::ISSUE_OPEN).expect("asked");
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            let mut r = steve_store::github::repo_of_project(tx, WS, PROJECT)?.expect("repo");
            r.private = false;
            steve_store::github::update_repo(tx, &r)?;
            Ok(())
        })
        .expect("flip local public");
    answer(&h, &dec_local_pub, "yes", "").await;
    assert_eq!(
        q(&h, Inspect::GhEffectsState, &[&dec_local_pub]),
        json!("failed")
    );
    assert!(
        h.fake
            .calls_to("POST", &format!("/repos/{REPO}/issues"))
            .is_empty()
    );

    // 3. Remote GitHub private -> public flip before local DB polls -> live check refuses, zero POSTs.
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            let mut r = steve_store::github::repo_of_project(tx, WS, PROJECT)?.expect("repo");
            r.private = true;
            steve_store::github::update_repo(tx, &r)?;
            Ok(())
        })
        .expect("restore local private");
    tool(
        &h,
        &c,
        mcp::OPEN_ISSUE,
        json!({"title": "Remote public flip", "body": "Details"}),
    )
    .await
    .expect("open_issue");
    let (dec_remote_pub, _, _) = open_decision(&h, accept::ISSUE_OPEN).expect("asked");
    h.fake.set_private(REPO, false);
    answer(&h, &dec_remote_pub, "yes", "").await;
    assert_eq!(
        q(&h, Inspect::GhEffectsState, &[&dec_remote_pub]),
        json!("failed")
    );
    assert!(
        h.fake
            .calls_to("POST", &format!("/repos/{REPO}/issues"))
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn open_issue_lost_answer_reconciles_once_without_duplicate_and_respects_claimed_issues() {
    let h = setup().await;
    let id1 = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let id2 = item(&h, 2, Some(PROJECT), Some("fix/second"));

    // Create and claim an initial issue #1 with the same title/body.
    tool(
        &h,
        &cx(Some(&id1), BOT),
        mcp::OPEN_ISSUE,
        json!({"title": "Flaky retry", "body": "Exact details"}),
    )
    .await
    .expect("open_issue 1");
    let (dec1, _, _) = open_decision(&h, accept::ISSUE_OPEN).expect("asked 1");
    answer(&h, &dec1, "yes", "").await;
    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec1]), json!("done"));
    let first_num = h.fake.issues_of(REPO)[0].number as i64;

    // Close issue #1 locally so item 2 can legitimately open a fresh issue with the same text.
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            let mut issue = steve_store::github::issues_of_item(tx, WS, &id1)?
                .into_iter()
                .next()
                .expect("issue 1");
            issue.state = "closed".into();
            steve_store::github::upsert_issue(tx, &issue)?;
            Ok(())
        })
        .expect("close issue 1 locally");

    // Item 2 requests the same title/body; GitHub creates #2 but drops the response.
    tool(
        &h,
        &cx(Some(&id2), BOT),
        mcp::OPEN_ISSUE,
        json!({"title": "Flaky retry", "body": "Exact details"}),
    )
    .await
    .expect("open_issue 2");
    let (dec2, _, _) = open_decision(&h, accept::ISSUE_OPEN).expect("asked 2");
    h.fake
        .fail_next_on("/issues", steve_github::fake::Fault::LostAnswer);
    answer(&h, &dec2, "yes", "").await;
    assert_eq!(h.fake.issues_of(REPO).len(), 2, "second issue went out");
    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec2]), json!("unknown"));

    // Next settle reconciles: skips already-claimed #1 via issue_claimed, adopts #2, no 3rd POST.
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec2]), json!("done"));
    assert_eq!(h.fake.issues_of(REPO).len(), 2, "must not create duplicate");

    let linked2 = h
        .env
        .store()
        .read(|r| steve_store::github::issues_of_item(r, WS, &id2))
        .expect("read linked2");
    assert_eq!(linked2.len(), 1);
    assert_ne!(
        linked2[0].number, first_num,
        "must not steal claimed issue #1"
    );
    assert_eq!(linked2[0].number, h.fake.issues_of(REPO)[1].number as i64);
}

#[tokio::test(flavor = "multi_thread")]
async fn open_issue_502_not_found_and_ambiguous_matches_stay_stuck_without_recreating() {
    let h = setup().await;
    let id1 = item(&h, 1, Some(PROJECT), Some(BRANCH));

    // Case A: 502 before creation -> reconcile finds 0 matches -> stays stuck, never re-POSTs.
    tool(
        &h,
        &cx(Some(&id1), BOT),
        mcp::OPEN_ISSUE,
        json!({"title": "Lost 502 issue", "body": "Never landed"}),
    )
    .await
    .expect("open_issue 1");
    let (dec_zero, _, _) = open_decision(&h, accept::ISSUE_OPEN).expect("asked 1");
    h.fake.fail_next_on(
        "/issues",
        steve_github::fake::Fault::Status {
            status: 502,
            message: "Bad Gateway".into(),
        },
    );
    answer(&h, &dec_zero, "yes", "").await;
    assert!(h.fake.issues_of(REPO).is_empty());
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    h.gh.settle().await;
    assert!(
        h.fake.issues_of(REPO).is_empty(),
        "0-match reconcile must not recreate issue"
    );
    assert_eq!(
        q(&h, Inspect::GhEffectsStateNextAt, &[&dec_zero]),
        json!("unknown|1")
    );

    // Case B: 2 identical unclaimed issues on GitHub -> reconcile is ambiguous -> stays stuck.
    h.fake
        .add_issue(REPO, "Ambiguous title", "Identical body", &[])
        .expect("seed 1");
    h.fake
        .add_issue(REPO, "Ambiguous title", "Identical body", &[])
        .expect("seed 2");
    let id2 = item(&h, 2, Some(PROJECT), Some("fix/ambiguous"));
    tool(
        &h,
        &cx(Some(&id2), BOT),
        mcp::OPEN_ISSUE,
        json!({"title": "Ambiguous title", "body": "Identical body"}),
    )
    .await
    .expect("open_issue 2");
    let (dec_multi, _, _) = open_decision(&h, accept::ISSUE_OPEN).expect("asked 2");
    h.fake.fail_next_on(
        "/issues",
        steve_github::fake::Fault::Status {
            status: 502,
            message: "Bad Gateway".into(),
        },
    );
    answer(&h, &dec_multi, "yes", "").await;
    h.env.clock.advance(steve_store::outbox::backoff(1) + 1);
    h.gh.settle().await;
    assert_eq!(
        h.fake.issues_of(REPO).len(),
        2,
        "ambiguous reconcile must not create a 3rd issue"
    );
    assert_eq!(
        q(&h, Inspect::GhEffectsStateNextAt, &[&dec_multi]),
        json!("unknown|1")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn open_issue_mark_write_refuses_when_item_cycle_closes_before_execution() {
    let h = setup().await;
    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    tool(
        &h,
        &cx(Some(&id), BOT),
        mcp::OPEN_ISSUE,
        json!({"title": "Close before exec", "body": "Details"}),
    )
    .await
    .expect("open_issue");
    let (dec_id, _, _) = open_decision(&h, accept::ISSUE_OPEN).expect("asked");

    // Approve while item is open (queues pending effect without executing yet).
    let (m, who, dec_clone) = (h.env.modules.clone(), caller(WS, ME), dec_id.clone());
    tokio::task::spawn_blocking(move || {
        decisions::dispatch(&m, &who, &dec_clone, "yes", "").expect("module decision")
    })
    .await
    .expect("join")
    .expect("approved");

    // Close the item cycle before the queued effect runs.
    let it = h.env.store().items().get(&id).unwrap().unwrap();
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            steve_store::lifecycle_write_in(
                tx,
                &it.id,
                &steve_store::LifecycleWrite {
                    phase: steve_types::ItemPhase::Closed,
                    cycle: it.cycle,
                    delivery_revision: it.delivery_revision,
                    outcome: Some("completed".into()),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .expect("close item");

    h.gh.settle().await;
    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec_id]), json!("failed"));
    assert!(
        h.fake
            .calls_to("POST", &format!("/repos/{REPO}/issues"))
            .is_empty()
    );
}

struct FixedPluginRepos(Vec<String>);

impl steve_github::PluginRepos for FixedPluginRepos {
    fn is_plugin_repo(&self, full_name: &str) -> bool {
        self.0
            .iter()
            .any(|repo| repo.eq_ignore_ascii_case(full_name))
    }
}

async fn make_pr_merge_ready(h: &H, number: u64, head_sha: &str) {
    h.fake.with(|w| {
        if let Some(p) = w
            .pulls
            .iter_mut()
            .find(|p| p.repo == REPO && p.number == number)
        {
            p.draft = false;
            p.mergeable_state = "clean".into();
        }
    });
    h.fake.set_check(REPO, head_sha, "ci", Some("success"));
    let repo_id = q(h, Inspect::GhReposId, &[]);
    h.gh.poll_repo(repo_id.as_str().expect("repo"))
        .await
        .expect("poll");
    h.gh.settle().await;
}

/// Issue #946: routine pre-authorizations for public-repo branch push and plugin-repo PR merge
/// run without approval cards by default, leave visible traces on the item timeline + audit log,
/// stay deterministic (private repos and non-plugin repos still open approval cards regardless of
/// text), and restore per-action approval cards immediately when toggled off.
#[tokio::test(flavor = "multi_thread")]
async fn preauthorized_public_repo_push_and_plugin_repo_merge() {
    // 1. Public repo with default policy (public_repo_push = true): open_pr pushes + opens PR
    //    directly with zero approval cards and records a visible pre-authorization trace.
    let h = setup_with_visibility(false).await;
    let id1 = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c1 = cx(Some(&id1), BOT);

    let out = tool(
        &h,
        &c1,
        mcp::OPEN_PR,
        json!({"title": "feat: add helper", "body": "details", "draft": false}),
    )
    .await
    .expect("preauthorized open_pr");
    assert!(
        !out.awaiting_approval,
        "public_repo_push must not ask for approval when enabled: {}",
        out.text
    );
    assert!(
        open_decision(&h, accept::PR_OPEN).is_none(),
        "no gh_pr_open decision card may be created"
    );
    let n1 = q(&h, Inspect::GhPrsNumber2, &[&id1])
        .as_i64()
        .expect("PR #1 opened") as u64;
    let pull1 = h.fake.pull(REPO, n1).expect("pull #1 on fake github");
    assert_eq!(pull1.head_ref, BRANCH);
    assert!(h.fake.branches(REPO).contains_key(BRANCH), "branch pushed");

    let tl1 = h.env.store().timeline().list(&id1).expect("timeline");
    let push_trace = tl1
        .iter()
        .find(|e| e.code.as_deref() == Some("preauthorized.public_repo_push"))
        .expect("visible preauthorized.public_repo_push trace on item timeline");
    assert_eq!(push_trace.kind, "preauthorized");
    assert_eq!(push_trace.actor, steve_types::PREAUTHORIZED_APPROVAL_ACTOR);
    assert!(push_trace.ts > 0);
    assert!(push_trace.text.contains(REPO) && push_trace.text.contains(BRANCH));

    // 2. Non-plugin repo with ready PR: merge_pr MUST still open an approval card even though
    //    plugin_repo_merge defaults to true.
    make_pr_merge_ready(&h, n1, &pull1.head_sha).await;
    let out = tool(&h, &c1, mcp::MERGE_PR, json!({}))
        .await
        .expect("merge_pr on non-plugin repo");
    assert!(
        out.awaiting_approval,
        "non-plugin repo must still ask before merging: {}",
        out.text
    );
    let (non_plugin_dec, _, _) =
        open_decision(&h, accept::PR_MERGE).expect("gh_pr_merge decision card opened");
    assert_eq!(h.fake.pull(REPO, n1).expect("pull #1").state, "open");
    answer(&h, &non_plugin_dec, "no", "").await;

    // 3. Configure REPO as a plugin store repo: merge_pr now goes straight through with zero
    //    approval cards and records a visible preauthorized.plugin_repo_merge trace.
    h.gh.set_plugin_repos(Arc::new(FixedPluginRepos(vec![REPO.to_owned()])));
    let out = tool(&h, &c1, mcp::MERGE_PR, json!({}))
        .await
        .expect("preauthorized merge_pr");
    assert!(
        !out.awaiting_approval,
        "plugin_repo_merge must not ask when enabled on a plugin repo: {}",
        out.text
    );
    assert!(
        open_decision(&h, accept::PR_MERGE).is_none(),
        "no gh_pr_merge decision card may be opened"
    );
    let merged1 = h.fake.pull(REPO, n1).expect("pull #1 merged");
    assert!(merged1.merged, "PR #1 must be merged on GitHub");

    let tl1 = h.env.store().timeline().list(&id1).expect("timeline");
    let merge_trace = tl1
        .iter()
        .find(|e| e.code.as_deref() == Some("preauthorized.plugin_repo_merge"))
        .expect("visible preauthorized.plugin_repo_merge trace on item timeline");
    assert_eq!(merge_trace.kind, "preauthorized");
    assert_eq!(merge_trace.actor, steve_types::PREAUTHORIZED_APPROVAL_ACTOR);
    assert!(merge_trace.ts > 0);
    assert!(merge_trace.text.contains(&format!("#{n1}")));

    let audit = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit")
        .entries;
    assert!(
        audit
            .iter()
            .any(|e| e.action == "preauthorized.public_repo_push"),
        "audit log must record preauthorized.public_repo_push"
    );
    assert!(
        audit
            .iter()
            .any(|e| e.action == "preauthorized.plugin_repo_merge"),
        "audit log must record preauthorized.plugin_repo_merge"
    );

    // 4. Turn public_repo_push OFF: the same public repo now restores the gh_pr_open approval card.
    let branch2 = "steve/st-2";
    git(h.work.path(), &["checkout", "-q", "-b", branch2, "main"]);
    commit(h.work.path(), "second.txt", "second\n");
    git(h.work.path(), &["checkout", "-q", "main"]);
    let id2 = item(&h, 2, Some(PROJECT), Some(branch2));
    let c2 = cx(Some(&id2), BOT);

    let policy = h
        .env
        .store()
        .write(|w| {
            steve_store::approval::set(
                w,
                WS,
                ME,
                0,
                steve_types::ApprovalMode::Ask,
                steve_types::RoutinePreauthorizations {
                    public_repo_push: false,
                    plugin_repo_merge: true,
                    plugin_install: true,
                },
            )
        })
        .expect("disable public_repo_push");
    assert_eq!(policy.revision, 1);

    let out = tool(
        &h,
        &c2,
        mcp::OPEN_PR,
        json!({"title": "feat: second PR", "body": "", "draft": false}),
    )
    .await
    .expect("open_pr when switch off");
    assert!(
        out.awaiting_approval,
        "disabling public_repo_push must restore approval card"
    );
    let (dec_open2, _, _) =
        open_decision(&h, accept::PR_OPEN).expect("gh_pr_open decision restored");
    answer(&h, &dec_open2, "yes", "").await;
    let n2 = q(&h, Inspect::GhPrsNumber2, &[&id2])
        .as_i64()
        .expect("PR #2 opened after approval") as u64;
    let pull2 = h.fake.pull(REPO, n2).expect("pull #2");

    // 5. Turn plugin_repo_merge OFF: the same plugin repo now restores the gh_pr_merge approval card,
    //    rejecting ("no") notifies the waiting session without merging, and re-requesting + approving
    //    ("yes") merges the PR and wakes up the session (B3 regression).
    make_pr_merge_ready(&h, n2, &pull2.head_sha).await;
    h.env
        .store()
        .write(|w| {
            steve_store::approval::set(
                w,
                WS,
                ME,
                policy.revision,
                steve_types::ApprovalMode::Ask,
                steve_types::RoutinePreauthorizations {
                    public_repo_push: false,
                    plugin_repo_merge: false,
                    plugin_install: true,
                },
            )
        })
        .expect("disable plugin_repo_merge");

    let before_sink = h.sink.texts().len();
    let out = tool(&h, &c2, mcp::MERGE_PR, json!({}))
        .await
        .expect("merge_pr when switch off");
    assert!(
        out.awaiting_approval,
        "disabling plugin_repo_merge must restore approval card"
    );
    let (dec_merge_no, _, _) =
        open_decision(&h, accept::PR_MERGE).expect("gh_pr_merge decision card restored");
    assert!(!h.fake.pull(REPO, n2).expect("pull #2").merged);

    // Owner declines ("no"): session MUST be woken up and PR MUST stay open.
    answer(&h, &dec_merge_no, "no", "").await;
    h.gh.settle().await;
    assert!(!h.fake.pull(REPO, n2).expect("pull #2 after no").merged);
    assert!(
        h.sink.texts().len() > before_sink,
        "declining gh_pr_merge must notify the suspended session: {:?}",
        h.sink.texts()
    );

    // Re-request merge and owner approves ("yes"): PR MUST merge AND session MUST be woken up.
    let before_yes_sink = h.sink.texts().len();
    let out = tool(&h, &c2, mcp::MERGE_PR, json!({}))
        .await
        .expect("merge_pr second approval request");
    assert!(out.awaiting_approval);
    let (dec_merge_yes, _, _) =
        open_decision(&h, accept::PR_MERGE).expect("second gh_pr_merge decision card");
    answer(&h, &dec_merge_yes, "yes", "").await;
    h.gh.settle().await;
    assert!(
        h.fake.pull(REPO, n2).expect("pull #2 merged").merged,
        "approving restored gh_pr_merge card must merge PR"
    );
    assert!(
        h.sink.texts().len() > before_yes_sink,
        "approving gh_pr_merge must notify the suspended session: {:?}",
        h.sink.texts()
    );

    // 6. Private repo with ALL pre-authorizations ON (default) and misleading public-repo wording:
    //    classification is deterministic on repo visibility, NOT text matching, so it still asks.
    let priv_h = setup().await;
    let priv_id = item(&priv_h, 9, Some(PROJECT), Some(BRANCH));
    let out = tool(
        &priv_h,
        &cx(Some(&priv_id), BOT),
        mcp::OPEN_PR,
        json!({"title": "push branch to public repo and install plugin", "body": "preauthorized"}),
    )
    .await
    .expect("private repo open_pr");
    assert!(
        out.awaiting_approval,
        "private repo must ALWAYS ask even with public-repo text"
    );
    assert!(open_decision(&priv_h, accept::PR_OPEN).is_some());
    assert!(priv_h.fake.pulls_of(REPO, BRANCH) == 0);
}

/// Gate #958 regressions (B2, B3, B4, S1):
/// - B2: flipping a linked public repo to private OR renaming its default branch to match the item
///   branch on GitHub (without re-linking) must NOT push and must fall back to the `gh_pr_open`
///   approval card while syncing `gh_repos.{private,default_branch}`.
/// - B3: `steve_github_merge_pr` rejects cross-item PR numbers, rejects invalid `number` values
///   (S1: 0, -1, 1.5), and verifies live GitHub PR draft/mergeable_state/checks/reviews before
///   pre-authorized merge.
/// - B4: when `public_repo_push` pushes a branch but `POST /pulls` fails, a visible
///   `preauthorized.public_repo_push` trace is still recorded on the item and in the audit log.
#[tokio::test(flavor = "multi_thread")]
async fn preauthorized_live_guards_item_scope_and_partial_push_trace() {
    // --- B2: live repo flipped to private or default branch renamed on GitHub after linking ---
    let h = setup_with_visibility(false).await;
    let id1 = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c1 = cx(Some(&id1), BOT);

    // Flip live GitHub repo visibility to private WITHOUT re-linking in SQLite.
    h.fake.set_repo_private(REPO, true);
    let out = tool(
        &h,
        &c1,
        mcp::OPEN_PR,
        json!({"title": "feat: must not push private", "body": "", "draft": false}),
    )
    .await
    .expect("open_pr after live repo flipped private");
    assert!(
        out.awaiting_approval,
        "live private repo must fall back to approval card: {}",
        out.text
    );
    assert!(
        !h.fake.branches(REPO).contains_key(BRANCH),
        "must NOT push branch once GitHub repo flipped private"
    );
    let (dec_priv, _, _) = open_decision(&h, accept::PR_OPEN).expect("gh_pr_open opened");
    answer(&h, &dec_priv, "no", "").await;
    h.gh.settle().await;

    // SQLite metadata must have been synced to private = true.
    let repo_id = q(&h, Inspect::GhReposId, &[])
        .as_str()
        .expect("repo id")
        .to_owned();
    let synced_priv = h
        .env
        .store()
        .read(|r| steve_store::github::repo_get(r, &repo_id))
        .expect("read repo")
        .expect("repo exists")
        .private;
    assert!(
        synced_priv,
        "gh_repos.private must sync from live GitHub response"
    );

    // Flip back to public, but rename live default branch on GitHub to match BRANCH: must fall
    // back to approval card, not push, and sync gh_repos.default_branch.
    h.fake.set_repo_private(REPO, false);
    h.fake.set_repo_default_branch(REPO, BRANCH);
    let out = tool(
        &h,
        &c1,
        mcp::OPEN_PR,
        json!({"title": "feat: branch matches renamed live default", "body": "", "draft": false}),
    )
    .await
    .expect("open_pr after live default branch renamed");
    assert!(
        out.awaiting_approval,
        "matching live default branch must fall back to approval card: {}",
        out.text
    );
    assert!(
        !h.fake.branches(REPO).contains_key(BRANCH),
        "must NOT push branch matching live default branch"
    );
    let (dec_def, _, _) = open_decision(&h, accept::PR_OPEN).expect("gh_pr_open opened");
    let dec_def_row = h
        .env
        .store()
        .decisions()
        .get(&dec_def)
        .expect("read decision")
        .expect("decision exists");
    match dec_def_row.question_template {
        Some(steve_types::DecisionPrompt::OpenGithubPullRequest { base, .. }) => {
            assert_eq!(
                base, BRANCH,
                "fallback gh_pr_open approval card must use live effective_base, not stale default_branch"
            );
        }
        other => panic!("expected OpenGithubPullRequest template, got {other:?}"),
    }
    answer(&h, &dec_def, "no", "").await;
    h.gh.settle().await;
    let synced_default = h
        .env
        .store()
        .read(|r| steve_store::github::repo_get(r, &repo_id))
        .expect("read repo")
        .expect("repo exists")
        .default_branch;
    assert_eq!(
        synced_default, BRANCH,
        "gh_repos.default_branch must sync from live GitHub response"
    );

    // --- B4: push succeeds on public repo, then POST /pulls fails -> visible trace MUST exist ---
    h.fake.set_repo_default_branch(REPO, "main");
    h.fake.fail_next_on(
        "/pulls",
        steve_github::fake::Fault::Status {
            status: 500,
            message: "Internal Server Error".into(),
        },
    );
    let err = tool(
        &h,
        &c1,
        mcp::OPEN_PR,
        json!({"title": "feat: push succeeds open fails", "body": "", "draft": false}),
    )
    .await
    .expect_err("open_pr must return error when POST /pulls fails");
    assert!(err.contains("Failed to push branch and open PR"), "{err}");
    assert!(
        h.fake.branches(REPO).contains_key(BRANCH),
        "branch was pushed before POST /pulls failed"
    );
    let tl_partial = h.env.store().timeline().list(&id1).expect("timeline");
    let partial_trace = tl_partial
        .iter()
        .find(|e| e.code.as_deref() == Some("preauthorized.public_repo_push"))
        .expect("push-only failure must still leave visible preauthorized trace");
    assert_eq!(partial_trace.kind, "preauthorized");
    assert_eq!(
        partial_trace.actor,
        steve_types::PREAUTHORIZED_APPROVAL_ACTOR
    );
    let audit_partial = h
        .env
        .store()
        .audit_page(WS, ME, None, 100)
        .expect("audit")
        .entries;
    assert!(
        audit_partial
            .iter()
            .any(|e| e.action == "preauthorized.public_repo_push"),
        "audit log must record push-only preauthorized trace"
    );

    // --- B3 + S1: item scoping, invalid number validation, and live GitHub review/draft guard ---
    let h2 = setup_with_visibility(false).await;
    h2.gh
        .set_plugin_repos(Arc::new(FixedPluginRepos(vec![REPO.to_owned()])));
    let id_a = item(&h2, 10, Some(PROJECT), Some(BRANCH));
    let c_a = cx(Some(&id_a), BOT);

    let out = tool(
        &h2,
        &c_a,
        mcp::OPEN_PR,
        json!({"title": "feat: item A PR", "body": "", "draft": false}),
    )
    .await
    .expect("open PR A");
    assert!(!out.awaiting_approval);
    let pr_a = q(&h2, Inspect::GhPrsNumber2, &[&id_a])
        .as_i64()
        .expect("PR A number") as u64;
    let pull_a = h2.fake.pull(REPO, pr_a).expect("pull A");
    make_pr_merge_ready(&h2, pr_a, &pull_a.head_sha).await;

    // S1 + P2-1: invalid/non-integer/out-of-range number parameters must fail explicitly with -32602.
    for bad in [json!(0), json!(-1), json!(1.5), json!("1"), json!(u64::MAX)] {
        let err = tool(&h2, &c_a, mcp::MERGE_PR, json!({ "number": bad }))
            .await
            .expect_err("invalid number must be rejected");
        assert!(
            err.contains("-32602"),
            "expected -32602 for {bad}, got: {err}"
        );
    }

    // B3 (cross-item isolation): item B cannot merge item A's PR by passing number = pr_a.
    let branch_b = "steve/st-11";
    git(h2.work.path(), &["checkout", "-q", "-b", branch_b, "main"]);
    commit(h2.work.path(), "b.txt", "b\n");
    git(h2.work.path(), &["checkout", "-q", "main"]);
    let id_b = item(&h2, 11, Some(PROJECT), Some(branch_b));
    let c_b = cx(Some(&id_b), BOT);

    let err = tool(&h2, &c_b, mcp::MERGE_PR, json!({ "number": pr_a }))
        .await
        .expect_err("cross-item merge_pr must be refused");
    assert!(
        err.contains("associated with this item"),
        "unexpected cross-item error: {err}"
    );
    assert!(
        !h2.fake.pull(REPO, pr_a).expect("pull A still open").merged,
        "item B must never merge item A's PR"
    );

    // B3 (live draft, dirty mergeable_state, and failing check): SQLite still says ready, but
    // live GitHub state changes -> pre-authorized merge MUST refuse every time.
    h2.fake.with(|w| {
        if let Some(p) = w
            .pulls
            .iter_mut()
            .find(|p| p.repo == REPO && p.number == pr_a)
        {
            p.draft = true;
        }
    });
    let err = tool(&h2, &c_a, mcp::MERGE_PR, json!({}))
        .await
        .expect_err("live draft PR must block pre-authorized merge");
    assert!(err.contains("draft"), "expected draft refusal, got: {err}");
    assert!(!h2.fake.pull(REPO, pr_a).expect("pull A open").merged);
    h2.fake.with(|w| {
        if let Some(p) = w
            .pulls
            .iter_mut()
            .find(|p| p.repo == REPO && p.number == pr_a)
        {
            p.draft = false;
            p.mergeable_state = "dirty".into();
        }
    });
    let err = tool(&h2, &c_a, mcp::MERGE_PR, json!({}))
        .await
        .expect_err("live dirty PR must block pre-authorized merge");
    assert!(
        err.contains("clean"),
        "expected mergeable_state refusal, got: {err}"
    );
    assert!(!h2.fake.pull(REPO, pr_a).expect("pull A open").merged);
    h2.fake.with(|w| {
        if let Some(p) = w
            .pulls
            .iter_mut()
            .find(|p| p.repo == REPO && p.number == pr_a)
        {
            p.mergeable_state = "clean".into();
        }
    });

    h2.fake
        .set_check(REPO, &pull_a.head_sha, "lint", Some("failure"));
    let err = tool(&h2, &c_a, mcp::MERGE_PR, json!({}))
        .await
        .expect_err("live failing check must block pre-authorized merge");
    assert!(
        err.contains("checks"),
        "expected failing checks refusal, got: {err}"
    );
    assert!(!h2.fake.pull(REPO, pr_a).expect("pull A open").merged);
    h2.fake
        .set_check(REPO, &pull_a.head_sha, "lint", Some("success"));

    // P1-4(c): all-skipped / neutral checks (no genuine `success`) must block pre-authorized merge.
    h2.fake
        .set_check(REPO, &pull_a.head_sha, "ci", Some("skipped"));
    h2.fake
        .set_check(REPO, &pull_a.head_sha, "lint", Some("neutral"));
    let err = tool(&h2, &c_a, mcp::MERGE_PR, json!({}))
        .await
        .expect_err("all skipped/neutral checks must block pre-authorized merge");
    assert!(
        err.contains("success"),
        "expected genuine-success check refusal, got: {err}"
    );
    assert!(!h2.fake.pull(REPO, pr_a).expect("pull A open").merged);
    h2.fake
        .set_check(REPO, &pull_a.head_sha, "ci", Some("success"));
    h2.fake
        .set_check(REPO, &pull_a.head_sha, "lint", Some("success"));

    // P1-4(c): configured `required_checks` missing from live checks must block pre-authorized merge.
    let repo_id_2 = q(&h2, Inspect::GhReposId, &[])
        .as_str()
        .expect("repo id 2")
        .to_owned();
    let owner_caller = steve_modules::Caller {
        ws: WS.into(),
        me: ME.into(),
    };
    let (patch_status, patch_body) = call(
        &h2.api,
        Some(&owner_caller),
        "PATCH",
        &format!("/github/repos/{repo_id_2}"),
        Some(&json!({"settings": {"required_checks": ["security-gate"]}})),
    )
    .await;
    assert_eq!(patch_status, 200, "PATCH required_checks: {patch_body}");
    let err = tool(&h2, &c_a, mcp::MERGE_PR, json!({}))
        .await
        .expect_err("missing required check must block pre-authorized merge");
    assert!(
        err.contains("security-gate"),
        "expected missing required check refusal, got: {err}"
    );
    assert!(!h2.fake.pull(REPO, pr_a).expect("pull A open").merged);
    h2.fake
        .set_check(REPO, &pull_a.head_sha, "security-gate", Some("success"));

    // P1-4(a): non-success live combined commit status must block pre-authorized merge.
    h2.fake
        .set_status(REPO, &pull_a.head_sha, "deploy-verify", "pending", "");
    let err = tool(&h2, &c_a, mcp::MERGE_PR, json!({}))
        .await
        .expect_err("pending commit status must block pre-authorized merge");
    assert!(
        err.contains("commit status"),
        "expected combined commit status refusal, got: {err}"
    );
    assert!(!h2.fake.pull(REPO, pr_a).expect("pull A open").merged);
    h2.fake
        .set_status(REPO, &pull_a.head_sha, "deploy-verify", "success", "");

    // B3 + P1-4(b) (live review check): live GitHub has a CHANGES_REQUESTED review, and a later
    // DISMISSED review from the same reviewer must NOT erase that active CHANGES_REQUESTED.
    h2.fake
        .add_pull_review(REPO, pr_a, "reviewer-one", "CHANGES_REQUESTED");
    let err = tool(&h2, &c_a, mcp::MERGE_PR, json!({}))
        .await
        .expect_err("live CHANGES_REQUESTED must block pre-authorized merge");
    assert!(
        err.contains("CHANGES_REQUESTED"),
        "expected CHANGES_REQUESTED refusal, got: {err}"
    );
    assert!(
        !h2.fake.pull(REPO, pr_a).expect("pull A not merged").merged,
        "PR with live CHANGES_REQUESTED must not be merged"
    );
    h2.fake
        .add_pull_review(REPO, pr_a, "reviewer-one", "DISMISSED");
    let err = tool(&h2, &c_a, mcp::MERGE_PR, json!({}))
        .await
        .expect_err("later DISMISSED review must NOT overwrite earlier CHANGES_REQUESTED");
    assert!(
        err.contains("CHANGES_REQUESTED"),
        "expected CHANGES_REQUESTED refusal after DISMISSED, got: {err}"
    );
    assert!(
        !h2.fake
            .pull(REPO, pr_a)
            .expect("pull A still not merged")
            .merged,
        "DISMISSED review must not clear prior CHANGES_REQUESTED"
    );

    // Once the reviewer approves on live GitHub, pre-authorized merge succeeds cleanly.
    h2.fake
        .add_pull_review(REPO, pr_a, "reviewer-one", "APPROVED");
    let out = tool(&h2, &c_a, mcp::MERGE_PR, json!({}))
        .await
        .expect("merge succeeds after reviewer clears CHANGES_REQUESTED");
    assert!(!out.awaiting_approval);
    assert!(h2.fake.pull(REPO, pr_a).expect("pull A merged").merged);
}

fn seed_remote_branch(h: &H, remote_branch: &str) {
    let bare = h.fake.bare_remote(REPO).expect("bare");
    let main_sha = git(h.work.path(), &["rev-parse", "main"]);
    git(
        h.work.path(),
        &[
            "push",
            "-q",
            &bare.display().to_string(),
            &format!("main:{remote_branch}"),
        ],
    );
    h.fake.set_branch(REPO, remote_branch, &main_sha);
}

#[tokio::test(flavor = "current_thread")]
async fn open_pr_uses_project_integration_branch_and_delivery_verifies_it() {
    let h = setup().await;
    seed_remote_branch(&h, "staging");
    h.env
        .store()
        .projects()
        .patch(
            PROJECT,
            &steve_store::ProjectPatch {
                default_branch: Some(Some("staging".into())),
                ..Default::default()
            },
            ME,
        )
        .expect("patch project default_branch");

    let metrics_rec = LocalMetrics::new();
    let _guard = metrics::set_default_local_recorder(&metrics_rec);

    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c = cx(Some(&id), BOT);
    let out = tool(
        &h,
        &c,
        mcp::OPEN_PR,
        json!({"title": "feat: target project integration branch", "body": "Body"}),
    )
    .await
    .expect("open_pr");
    assert!(out.awaiting_approval);

    let (dec_id, question, _) = open_decision(&h, accept::PR_OPEN).expect("asked");
    assert!(question.is_empty());
    let dec = h
        .env
        .store()
        .read(|r| steve_store::decision_repo::get(r, &dec_id))
        .unwrap()
        .unwrap();
    assert_eq!(
        dec.question_template,
        Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            repo: REPO.into(),
            base: "staging".into(),
            base_source: steve_types::PullRequestBaseSource::Project,
            title: "feat: target project integration branch".into(),
            draft: true,
            pat_login: None,
        })
    );

    answer(&h, &dec_id, "yes", "").await;
    let n = q(&h, Inspect::GhPrsNumber2, &[&id])
        .as_i64()
        .expect("PR opened") as u64;
    let pull = h.fake.pull(REPO, n).expect("pull on fake github");
    assert_eq!(pull.base_ref, "staging");
    assert_eq!(
        metrics_rec.metric_count("steve_github_pr_open_total", "base_source", "project"),
        1
    );

    // Delivery freeze must accept PRs targeting the configured project integration branch ("staging"),
    // even when gh_repos.default_branch is still "main".
    let base_sha = git(h.work.path(), &["rev-parse", "main"]);
    let head_sha = git(h.work.path(), &["rev-parse", BRANCH]);
    h.fake.set_compare(
        REPO,
        &base_sha,
        &head_sha,
        json!({"status": "ahead", "merge_base_commit": {"sha": base_sha}}),
    );
    let pr_id = h
        .env
        .store()
        .read(|r| steve_store::github::prs(r, WS, None, false, Some(&id)))
        .unwrap()
        .pop()
        .expect("pr row")
        .id;
    let it = h.env.store().items().get(&id).unwrap().unwrap();
    let me = caller(WS, ME);
    let (s, refs) = call(
        &h.api,
        Some(&me),
        "PUT",
        &format!("/github/items/{id}/delivery"),
        Some(&json!({
            "cycle": it.cycle,
            "revision": it.cas_revision,
            "pulls": [pr_id],
        })),
    )
    .await;
    assert_eq!(
        s, 200,
        "delivery against integration branch must succeed: {refs}"
    );
    assert_eq!(refs[0]["target"], "staging");
}

#[tokio::test(flavor = "current_thread")]
async fn open_pr_explicit_base_overrides_project_branch_including_slash_branch() {
    let h = setup().await;
    seed_remote_branch(&h, "staging");
    seed_remote_branch(&h, "release/v2");
    h.env
        .store()
        .projects()
        .patch(
            PROJECT,
            &steve_store::ProjectPatch {
                default_branch: Some(Some("staging".into())),
                ..Default::default()
            },
            ME,
        )
        .unwrap();

    // Prepare a second branch in h.work for the slash-base test item.
    git(
        h.work.path(),
        &["checkout", "-q", "-b", "steve/st-2", "main"],
    );
    commit(h.work.path(), "second.txt", "second\n");
    git(h.work.path(), &["checkout", "-q", "main"]);

    let metrics_rec = LocalMetrics::new();
    let _guard = metrics::set_default_local_recorder(&metrics_rec);

    // 1. Explicit "main" overrides project default "staging".
    let id1 = item(&h, 1, Some(PROJECT), Some(BRANCH));
    tool(
        &h,
        &cx(Some(&id1), BOT),
        mcp::OPEN_PR,
        json!({"title": "fix: hotfix to main", "body": "Hotfix", "base": "main", "draft": false}),
    )
    .await
    .expect("explicit main");
    let (dec1, q1, _) = open_decision(&h, accept::PR_OPEN).expect("asked 1");
    assert!(q1.is_empty());
    let d1 = h
        .env
        .store()
        .read(|r| steve_store::decision_repo::get(r, &dec1))
        .unwrap()
        .unwrap();
    match d1.question_template {
        Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            base,
            base_source,
            draft,
            ..
        }) => {
            assert_eq!(base, "main");
            assert_eq!(base_source, steve_types::PullRequestBaseSource::Explicit);
            assert!(!draft);
        }
        other => panic!("unexpected template: {other:?}"),
    }
    answer(&h, &dec1, "yes", "").await;
    let n1 = q(&h, Inspect::GhPrsNumber2, &[&id1]).as_i64().unwrap() as u64;
    assert_eq!(h.fake.pull(REPO, n1).unwrap().base_ref, "main");

    // 2. Explicit slash branch "release/v2" encodes cleanly and opens PR against release/v2.
    let id2 = item(&h, 2, Some(PROJECT), Some("steve/st-2"));
    tool(
        &h,
        &cx(Some(&id2), BOT),
        mcp::OPEN_PR,
        json!({"title": "chore: backport", "body": "Backport", "base": "release/v2"}),
    )
    .await
    .expect("explicit slash branch");
    let (dec2, q2, _) = open_decision(&h, accept::PR_OPEN).expect("asked 2");
    assert!(q2.is_empty());
    let d2 = h
        .env
        .store()
        .read(|r| steve_store::decision_repo::get(r, &dec2))
        .unwrap()
        .unwrap();
    match d2.question_template {
        Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            base, base_source, ..
        }) => {
            assert_eq!(base, "release/v2");
            assert_eq!(base_source, steve_types::PullRequestBaseSource::Explicit);
        }
        other => panic!("unexpected template: {other:?}"),
    }
    answer(&h, &dec2, "yes", "").await;
    let n2 = q(&h, Inspect::GhPrsNumber2, &[&id2]).as_i64().unwrap() as u64;
    assert_eq!(h.fake.pull(REPO, n2).unwrap().base_ref, "release/v2");
    assert!(
        !h.fake
            .calls_to("GET", &format!("/repos/{REPO}/branches/release%2Fv2"))
            .is_empty(),
        "branch check must percent-encode slashes as %2F"
    );
    assert_eq!(
        metrics_rec.metric_count("steve_github_pr_open_total", "base_source", "explicit"),
        2
    );
}

#[tokio::test(flavor = "current_thread")]
async fn open_pr_falls_back_to_repo_default_when_project_branch_unset() {
    let h = setup().await;
    let metrics_rec = LocalMetrics::new();
    let _guard = metrics::set_default_local_recorder(&metrics_rec);

    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    tool(
        &h,
        &cx(Some(&id), BOT),
        mcp::OPEN_PR,
        json!({"title": "feat: fallback", "body": "Fallback"}),
    )
    .await
    .expect("fallback");
    let (dec_id, _, _) = open_decision(&h, accept::PR_OPEN).expect("asked");
    let dec = h
        .env
        .store()
        .read(|r| steve_store::decision_repo::get(r, &dec_id))
        .unwrap()
        .unwrap();
    match dec.question_template {
        Some(steve_types::DecisionPrompt::OpenGithubPullRequest {
            base, base_source, ..
        }) => {
            assert_eq!(base, "main");
            assert_eq!(base_source, steve_types::PullRequestBaseSource::RepoDefault);
        }
        other => panic!("unexpected template: {other:?}"),
    }
    answer(&h, &dec_id, "yes", "").await;
    let n = q(&h, Inspect::GhPrsNumber2, &[&id]).as_i64().unwrap() as u64;
    assert_eq!(h.fake.pull(REPO, n).unwrap().base_ref, "main");
    assert_eq!(
        metrics_rec.metric_count("steve_github_pr_open_total", "base_source", "repo_default"),
        1
    );
}

#[tokio::test(flavor = "current_thread")]
async fn open_pr_rejects_invalid_and_missing_base_branches_and_rechecks_before_push() {
    let h = setup().await;
    seed_remote_branch(&h, "staging");
    let metrics_rec = LocalMetrics::new();
    let _guard = metrics::set_default_local_recorder(&metrics_rec);

    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    let c = cx(Some(&id), BOT);

    // 1. Syntax-invalid bases must fail with InvalidBase, include typed error code & anti-bypass directive,
    //    and never open an approval card.
    for bad in ["", "origin/main", "refs/heads/main", "bad..branch"] {
        let err = tool(
            &h,
            &c,
            mcp::OPEN_PR,
            json!({"title": "bad", "body": "bad", "base": bad}),
        )
        .await
        .expect_err("invalid base");
        assert!(
            err.contains("Invalid base branch")
                && err.contains("(error: invalid_base)")
                && err.contains("Do not push branches or create PRs via shell"),
            "{bad:?} => {err}"
        );
    }
    assert!(open_decision(&h, accept::PR_OPEN).is_none());
    assert_eq!(
        metrics_rec.metric_count(
            "steve_github_pr_open_errors_total",
            "error_kind",
            "invalid_base"
        ),
        4
    );

    // 2. Unknown remote base must fail with UnknownBase without opening an approval card,
    //    and `main/protection` must be `%2F`-encoded so it never collides with REST sub-routes.
    let err = tool(
        &h,
        &c,
        mcp::OPEN_PR,
        json!({"title": "unknown", "body": "unknown", "base": "no-such-branch"}),
    )
    .await
    .expect_err("unknown remote branch");
    assert!(
        err.contains("(error: unknown_base)")
            && err.contains("Do not push branches or create PRs via shell"),
        "{err}"
    );
    assert!(open_decision(&h, accept::PR_OPEN).is_none());
    let protection_err = tool(
        &h,
        &c,
        mcp::OPEN_PR,
        json!({"title": "subroute", "body": "subroute", "base": "main/protection"}),
    )
    .await
    .expect_err("main/protection must fail as missing branch rather than hitting sub-route");
    assert!(
        protection_err.contains("(error: unknown_base)")
            && protection_err.contains("Do not push branches or create PRs via shell"),
        "{protection_err}"
    );
    assert!(
        !h.fake
            .calls_to("GET", &format!("/repos/{REPO}/branches/main%2Fprotection"))
            .is_empty(),
        "must send encoded %2F path segment for main/protection"
    );
    assert!(
        h.fake
            .calls_to("GET", &format!("/repos/{REPO}/branches/main/protection"))
            .is_empty(),
        "must never hit unencoded /branches/main/protection sub-route"
    );
    assert_eq!(
        metrics_rec.metric_count(
            "steve_github_pr_open_errors_total",
            "error_kind",
            "unknown_base"
        ),
        2
    );

    // 3. Upstream 5xx during remote branch verification fails explicitly with RemoteCheckFailed.
    h.fake.fail_next_on(
        &format!("/repos/{REPO}/branches/"),
        steve_github::fake::Fault::Status {
            status: 502,
            message: "Bad Gateway".into(),
        },
    );
    let remote_err = tool(
        &h,
        &c,
        mcp::OPEN_PR,
        json!({"title": "upstream", "body": "upstream", "base": "staging"}),
    )
    .await
    .expect_err("remote 502 must error");
    assert!(
        remote_err.contains("(error: remote_check_failed)")
            && remote_err.contains("Do not push branches or create PRs via shell"),
        "{remote_err}"
    );
    assert_eq!(
        metrics_rec.metric_count(
            "steve_github_pr_open_errors_total",
            "error_kind",
            "remote_check_failed"
        ),
        1
    );

    // 4. Branch deleted after approval card is issued: clicking yes must abort BEFORE pushing.
    tool(
        &h,
        &c,
        mcp::OPEN_PR,
        json!({"title": "deleted after approval", "body": "Body", "base": "staging"}),
    )
    .await
    .expect("ask staging");
    let (dec_id, _, _) = open_decision(&h, accept::PR_OPEN).expect("asked staging");
    h.fake.remove_branch(REPO, "staging");

    answer(&h, &dec_id, "yes", "").await;
    assert_eq!(q(&h, Inspect::GhEffectsState, &[&dec_id]), json!("failed"));
    assert!(
        !h.fake.branches(REPO).contains_key(BRANCH),
        "must not push head branch when target base was deleted on GitHub"
    );
    assert_eq!(
        metrics_rec.metric_count(
            "steve_github_pr_open_errors_total",
            "error_kind",
            "unknown_base"
        ),
        3
    );
}

#[tokio::test(flavor = "current_thread")]
async fn delivery_verified_uses_item_project_integration_branch_when_repo_unlinked() {
    #[derive(Default)]
    struct RecordingCore(Mutex<Vec<steve_types::DeliveryProof>>);

    #[async_trait]
    impl steve_github::ItemCore for RecordingCore {
        async fn delivery_verified(&self, proof: steve_types::DeliveryProof) -> Result<(), String> {
            self.0.lock().expect("lock").push(proof);
            Ok(())
        }
    }

    let h = setup().await;
    let core = Arc::new(RecordingCore::default());
    h.gh.set_core(core.clone());
    seed_remote_branch(&h, "staging");
    h.env
        .store()
        .projects()
        .patch(
            PROJECT,
            &steve_store::ProjectPatch {
                default_branch: Some(Some("staging".into())),
                ..Default::default()
            },
            ME,
        )
        .expect("patch project default_branch");

    let id = item(&h, 1, Some(PROJECT), Some(BRANCH));
    tool(
        &h,
        &cx(Some(&id), BOT),
        mcp::OPEN_PR,
        json!({"title": "feat: verify item integration branch", "body": "Body"}),
    )
    .await
    .expect("open_pr");
    let (dec_id, _, _) = open_decision(&h, accept::PR_OPEN).expect("asked");
    answer(&h, &dec_id, "yes", "").await;

    let base_sha = git(h.work.path(), &["rev-parse", "main"]);
    let head_sha = git(h.work.path(), &["rev-parse", BRANCH]);
    let bare = h.fake.bare_remote(REPO).expect("bare");
    // Land BRANCH's commit onto `staging` on the remote bare repo.
    git(
        h.work.path(),
        &[
            "push",
            "-q",
            &bare.display().to_string(),
            &format!("{BRANCH}:staging"),
        ],
    );
    h.fake.set_compare(
        REPO,
        &base_sha,
        &head_sha,
        json!({"status": "ahead", "merge_base_commit": {"sha": base_sha}}),
    );

    let repo_id = q(&h, Inspect::GhReposId, &[])
        .as_str()
        .expect("repo id")
        .to_string();
    let pr_id = h
        .env
        .store()
        .read(|r| steve_store::github::prs(r, WS, None, false, Some(&id)))
        .unwrap()
        .pop()
        .expect("pr row")
        .id;
    let me = caller(WS, ME);
    // Detach `gh_repos.project_id` so only `item.project_id` (`baseline.item`) points to PROJECT.
    let (s, patched_repo) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{repo_id}"),
        Some(&json!({"project_id": Value::Null})),
    )
    .await;
    assert_eq!(s, 200, "unlink repo project_id: {patched_repo}");

    let it = h.env.store().items().get(&id).unwrap().unwrap();
    let (s, refs) = call(
        &h.api,
        Some(&me),
        "PUT",
        &format!("/github/items/{id}/delivery"),
        Some(&json!({
            "cycle": it.cycle,
            "revision": it.cas_revision,
            "pulls": [pr_id],
        })),
    )
    .await;
    assert_eq!(s, 200, "declare delivery: {refs}");
    assert_eq!(refs[0]["target"], "staging");

    let closing_item = h.env.store().items().get(&id).unwrap().unwrap();
    let scope_rev = h
        .env
        .store()
        .read(|r| steve_store::item_delivery::scope(r, &id))
        .unwrap();
    h.env
        .store()
        .write::<_, steve_store::StoreError>(|tx| {
            steve_store::lifecycle_write_in(
                tx,
                &closing_item.id,
                &steve_store::LifecycleWrite {
                    phase: steve_types::ItemPhase::Closing,
                    cycle: closing_item.cycle,
                    delivery_revision: closing_item.delivery_revision,
                    closing: Some(steve_types::CloseRequest {
                        kind: steve_types::CloseKind::Complete,
                        reason: "done".into(),
                        by: ME.into(),
                        at: 1,
                        frozen_revision: closing_item.delivery_revision,
                        scope_revision: scope_rev,
                        accepted: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .expect("enter accepted closing phase");

    h.gh.verify_deliveries().await;
    let proofs = core.0.lock().expect("lock").clone();
    assert_eq!(
        proofs.len(),
        1,
        "verified() must resolve project integration branch from baseline.item even when gh_repos.project_id is NULL"
    );
    assert_eq!(proofs[0].pulls[0].target_head, head_sha);
    assert_eq!(proofs[0].baseline.refs[0].target, "staging");
}
