//! G5 acceptance: the example as a `gh_repo` draft — its change lines,
//! apply, undo, a stale draft; the `github.comment` grant drafted on the repo and through
//! [`CommentGrants`] (Chinese name, bot / repo / hours parsing, never a guess); an issue turned
//! into an item has a `from` link and is not turned twice; `GET /github/repos/:id`.
//!
//! Only the fake GitHub and a fixed fake model output; nothing here talks to github.com.

use std::sync::Arc;
use steve_store::github::fixtures::{FixtureValue, Inspect, Seed};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, GraphEngine};
use steve_github::config::{COMMENT_LABEL, CommentGrants, GrantCapability, KIND};
use steve_github::fake::{FakeGitHub, defaults};
use steve_github::{GitHub, GitHubEnv, accept, issues, manifest, repos};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::changes::{self, Origin};
use steve_modules::testkit::{ME, OTHER, TestEnv, WS, WS2, call, caller};
use steve_modules::vault::keystore::FileKeyStore;
use steve_modules::{ApiError, vault::Vault};
use steve_store::base::Change;
use tempfile::TempDir;
use tower::ServiceExt;

const ORIGIN: &str = "http://hub.test:8440";
const PROJECT: &str = "prj_g";
const BOT: &str = "bot_fe";

struct H {
    env: TestEnv,
    _keys: TempDir,
    gh: GitHub,
    api: Router,
    fake: FakeGitHub,
    core: Arc<FakeCore>,
    repo: String,
    issue_no: u64,
}

fn q(h: &H, field: Inspect, p: &[&dyn FixtureValue]) -> Value {
    field.read(h.env.store(), p).expect("fixture assertion")
}

async fn nav(r: &Router, uri: &str) -> u16 {
    let mut req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(caller(WS, ME));
    r.clone()
        .oneshot(req)
        .await
        .expect("infallible")
        .status()
        .as_u16()
}

/// The App installed, `steve-test/demo` linked to the project “Demo”, an open issue on GitHub
/// synced by the first poll; bots 前端 Bot (main) and 后端 Bot; flows with a fake steve-core.
async fn setup() -> H {
    let fake = FakeGitHub::start().await.expect("fake github");
    let issue_no = fake
        .add_issue(
            defaults::REPO,
            "登录后跳回首页",
            "登录成功后没有回到 return_to 指的页面。",
            &["bug"],
        )
        .expect("issue");
    let core = Arc::new(FakeCore::default());
    let setup = FlowSetup::new(core.clone());
    let mut slot = None;
    let env = TestEnv::new(|r| {
        connections::register(r);
        setup.register(r);
        slot = Some(accept::register(r));
    });
    *core.store.lock().expect("lock") = Some(env.store().clone());
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    vault.init(WS, ME).expect("vault init");
    let cfg = ConnectionsConfig::new(vec![ORIGIN.into()], true, |_| None);
    let mut b = Connections::builder(env.modules.clone(), vault, cfg);
    for p in steve_github::providers() {
        b = b.provider(p);
    }
    let conns = b.build();
    let flow = setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(GraphEngine));
    let gh = GitHub::new(
        conns.clone(),
        GitHubEnv {
            api_base: fake.url(),
            ..Default::default()
        },
        std::sync::Arc::new(steve_runtime::cache::Caches::new(Default::default())),
    );
    slot.expect("slot").bind(&gh);
    gh.set_flow(flow);
    let api = manifest::routes(gh.clone())
        .merge(repos::routes(gh.clone()))
        .merge(issues::routes(gh.clone()))
        .merge(connections::routes(conns.clone()))
        .with_state(env.modules.clone());

    env.store()
        .write::<_, steve_store::StoreError>(|c| {
            for (id, name) in [(PROJECT, "Demo"), ("prj_other", "Other")] {
                Seed::InsertProjects4.apply(c, &[&id, &WS, &name])?;
            }
            for (id, name, main) in [(BOT, "前端 Bot", 1), ("bot_be", "后端 Bot", 0)] {
                Seed::InsertBots3.apply(c, &[&id, &WS, &name, &main])?;
                Seed::InsertBotWorkspaces.apply(c, &[&id, &WS])?;
            }
            Ok(())
        })
        .expect("seed");

    let me = caller(WS, ME);
    let (s, v) = call(
        &api,
        Some(&me),
        "POST",
        "/github/app/manifest",
        Some(&json!({})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let state = v["state"].as_str().expect("state").to_string();
    let code = fake.manifest_code();
    assert_eq!(
        nav(
            &api,
            &format!("/github/app/manifest/callback?code={code}&state={state}")
        )
        .await,
        302
    );
    assert_eq!(
        nav(
            &api,
            &format!(
                "/github/app/installed?installation_id={}&setup_action=install",
                defaults::INSTALLATION_ID
            )
        )
        .await,
        302
    );
    let conn = steve_store::github::fixtures::app_connection(env.store()).expect("connection");
    let (s, v) = call(
        &api,
        Some(&me),
        "POST",
        "/github/repos",
        Some(&json!({"connection_id": conn, "gh_id": defaults::REPO_ID, "project_id": PROJECT})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let repo = v["id"].as_str().expect("repo id").to_string();
    gh.settle().await;
    H {
        env,
        _keys: keys,
        gh,
        api,
        fake,
        core,
        repo,
        issue_no,
    }
}

fn lines(changes: &[Change]) -> Vec<(String, String, String)> {
    changes
        .iter()
        .map(|c| (c.label.clone(), c.from.clone(), c.to.clone()))
        .collect()
}

fn l(a: &str, b: &str, c: &str) -> (String, String, String) {
    (a.into(), b.into(), c.into())
}

async fn draft(h: &H, request: &str, reply: Value) -> changes::Proposal {
    h.env.gateway.reply(reply.to_string());
    changes::draft(
        &h.env.modules,
        &caller(WS, ME),
        KIND,
        Some(&h.repo),
        request,
        Origin::default(),
    )
    .await
    .expect("draft")
}

async fn repo_json(h: &H) -> Value {
    let (s, v) = call(
        &h.api,
        Some(&caller(WS, ME)),
        "GET",
        &format!("/github/repos/{}", h.repo),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    v
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_detail_has_the_section_8_shape() {
    let h = setup().await;
    let v = repo_json(&h).await;
    assert_eq!(v["id"], json!(h.repo));
    assert_eq!(v["full_name"], defaults::REPO);
    assert_eq!(v["connection"]["kind"], "app");
    assert_eq!(v["project"], json!({"id": PROJECT, "name": "Demo"}));
    assert_eq!(v["open_issues"], 1);
    assert_eq!(v["enabled"], true);
    for k in [
        "private",
        "default_branch",
        "ingest",
        "healthy",
        "last_delivery",
        "open_prs",
        "revision",
    ] {
        assert!(v.get(k).is_some(), "{k} missing: {v}");
    }
    let (s, _) = call(
        &h.api,
        Some(&caller(WS2, ME)),
        "GET",
        &format!("/github/repos/{}", h.repo),
        None,
    )
    .await;
    assert_eq!(s, 404, "another workspace");
    let (s, v) = call(
        &h.api,
        Some(&caller(WS, ME)),
        "GET",
        "/github/repos/ghr_nope",
        None,
    )
    .await;
    assert_eq!((s, v), (404, json!({"error": "没有这个仓库"})));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_section_9_example_drafts_applies_and_undoes() {
    let h = setup().await;
    let me = caller(WS, ME);
    let (s, _) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo),
        Some(&json!({"settings": {"merge_method": "rebase"}})),
    )
    .await;
    assert_eq!(s, 200);
    let rev = repo_json(&h).await["revision"].clone();

    let p = draft(
        &h,
        "demo 仓库的 PR 用 squash",
        json!({"ops": [
            {"op": "set", "key": "merge_method", "value": "squash"},
            {"op": "set", "key": "delete_branch", "value": "是"},
            {"op": "set", "key": "colour", "value": "blue"},
        ]}),
    )
    .await;
    let prompt = h.env.gateway.last_prompt().expect("prompt");
    assert!(
        prompt.contains("the GitHub repository \"steve-test/demo\""),
        "{prompt}"
    );
    assert!(prompt.contains("grant.add"), "{prompt}");
    assert_eq!(p.title, "仓库 steve-test/demo");
    assert_eq!(p.href, format!("#/settings/connections/github/{}", h.repo));
    assert_eq!(p.target, json!({"kind": "gh_repo", "id": h.repo}));
    // delete_branch is already 是: no line for an unchanged value
    assert_eq!(
        lines(&p.changes),
        vec![
            l("合并方式", "rebase", "squash"),
            l("（没认出）", "—", "colour: blue"),
        ]
    );

    let r = changes::apply(&h.env.modules, &me, &p.id).expect("apply");
    assert_eq!(r["ok"], true);
    let v = repo_json(&h).await;
    assert_eq!(v["settings"]["merge_method"], "squash");
    assert_eq!(v["revision"], json!(rev.as_i64().unwrap() + 1));
    assert_eq!(
        q(&h, Inspect::RevisionsCount, &[&h.repo]),
        json!(2),
        "PATCH, apply"
    );

    changes::undo(&h.env.modules, &me, &p.id).expect("undo");
    let v = repo_json(&h).await;
    assert_eq!(v["settings"]["merge_method"], "rebase");
    let again = changes::undo(&h.env.modules, &me, &p.id);
    assert!(again.is_err(), "undone once");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_goes_stale_when_the_repo_changes() {
    let h = setup().await;
    let me = caller(WS, ME);
    let p = draft(
        &h,
        "检查失败时只记录",
        json!({"ops": [{"op": "set", "key": "ci_fail", "value": "只记录"}]}),
    )
    .await;
    assert_eq!(
        lines(&p.changes),
        vec![l("检查失败时", "交给事项修", "只记录")]
    );
    let (s, _) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo),
        Some(&json!({"settings": {"delete_branch": false}})),
    )
    .await;
    assert_eq!(s, 200);
    let e = changes::apply(&h.env.modules, &me, &p.id).expect_err("stale");
    assert_eq!(e.to_string(), changes::STALE);
    assert_eq!(repo_json(&h).await["settings"]["ci_fail"], "supplement");
}

#[tokio::test(flavor = "multi_thread")]
async fn projects_are_matched_by_exact_name_only() {
    let h = setup().await;
    let me = caller(WS, ME);
    let p = draft(
        &h,
        "改成关联 Oth 项目",
        json!({"ops": [{"op": "set", "key": "project", "value": "Oth"}]}),
    )
    .await;
    assert_eq!(
        lines(&p.changes),
        vec![l("关联的项目", "—", "（没认出：Oth）")]
    );
    let p = draft(
        &h,
        "改成关联 Other 项目",
        json!({"ops": [{"op": "set", "key": "project", "value": "Other"}]}),
    )
    .await;
    assert_eq!(lines(&p.changes), vec![l("关联的项目", "Demo", "Other")]);
    changes::apply(&h.env.modules, &me, &p.id).expect("apply");
    assert_eq!(repo_json(&h).await["project"]["id"], "prj_other");
    changes::undo(&h.env.modules, &me, &p.id).expect("undo");
    assert_eq!(repo_json(&h).await["project"]["id"], PROJECT);

    let p = draft(
        &h,
        "不关联项目了",
        json!({"ops": [{"op": "set", "key": "project", "value": null}]}),
    )
    .await;
    assert_eq!(lines(&p.changes), vec![l("关联的项目", "Demo", "（无）")]);
    changes::apply(&h.env.modules, &me, &p.id).expect("apply");
    assert_eq!(repo_json(&h).await["project"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_grant_is_drafted_applied_and_undone() {
    let h = setup().await;
    let me = caller(WS, ME);
    let p = draft(
        &h,
        "授权前端 Bot 在 demo 仓库评论 8 小时",
        json!({"ops": [{"op": "grant.add", "bot": "前端 Bot", "hours": 8}]}),
    )
    .await;
    assert_eq!(
        lines(&p.changes),
        vec![l(
            "授权 前端 Bot",
            "—",
            "在 GitHub 评论（仓库 steve-test/demo），8 小时"
        )]
    );
    changes::apply(&h.env.modules, &me, &p.id).expect("apply");
    let now = steve_store::now();
    let g = h
        .env
        .store()
        .read(|c| steve_github::config::comment_grants(c, WS, now))
        .expect("grants");
    assert_eq!(g.len(), 1);
    assert_eq!((g[0].1.as_str(), g[0].2.as_str()), (BOT, h.repo.as_str()));
    let hours = (g[0].3 - now) as f64 / 3_600_000.0;
    assert!((7.9..=8.01).contains(&hours), "{hours}");
    assert_eq!(q(&h, Inspect::AuditCount3, &[&h.repo]), json!(1));

    changes::undo(&h.env.modules, &me, &p.id).expect("undo");
    assert_eq!(q(&h, Inspect::GrantsCount, &[]), json!(0));

    // Nothing is guessed: an unknown bot, or hours beyond the cap, make no operation.
    let p = draft(
        &h,
        "授权前端在 demo 评论 48 小时",
        json!({"ops": [
            {"op": "grant.add", "bot": "前端", "hours": 8},
            {"op": "grant.add", "bot": "前端 Bot", "hours": 48},
        ]}),
    )
    .await;
    assert_eq!(
        lines(&p.changes),
        vec![
            l("授权", "—", "（没认出：前端）"),
            l("授权 前端 Bot", "—", "（没认出：48，只能 1、8 或 24 小时）"),
        ]
    );
    let r = changes::apply(&h.env.modules, &me, &p.id).expect("apply of nothing");
    assert_eq!(r["ok"], true);
    assert_eq!(
        q(&h, Inspect::GrantsCount2, &[]),
        json!(1),
        "only the revoked one"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_capability_parses_grant_drafts_for_the_vault() {
    let h = setup().await;
    let g = CommentGrants;
    assert_eq!(g.capability(), "github.comment");
    assert_eq!(g.label(), COMMENT_LABEL);
    assert_eq!(g.resource_type(), "repo");
    let repo = h.repo.clone();
    h.env
        .store()
        .read(|c| {
            let err = |e: steve_modules::ApiError| e;
            for said in [
                "demo 仓库",
                "steve-test/demo",
                "Steve-Test/Demo",
                "Demo",
                &repo,
            ] {
                assert_eq!(
                    g.resolve_resource(c, WS, said).map_err(err)?,
                    Some((repo.clone(), "仓库 steve-test/demo".into())),
                    "{said}"
                );
            }
            assert_eq!(g.resolve_resource(c, WS, "dem").map_err(err)?, None);
            assert_eq!(g.resolve_resource(c, WS2, "demo").map_err(err)?, None);
            assert_eq!(
                g.resource_label(c, WS, &repo).map_err(err)?.as_deref(),
                Some("仓库 steve-test/demo")
            );

            let p = g
                .plan_grant(
                    c,
                    WS,
                    &json!({"bot": "前端 Bot", "resource": "demo 仓库", "hours": "8 小时"}),
                )
                .map_err(err)?;
            assert_eq!(
                p.ops,
                vec![json!({"op": "gh.grant.add", "bot": BOT, "repo": repo, "hours": 8})]
            );
            assert_eq!(
                lines(&p.changes),
                vec![l(
                    "授权 前端 Bot",
                    "—",
                    "在 GitHub 评论（仓库 steve-test/demo），8 小时"
                )]
            );
            let p = g
                .plan_grant(
                    c,
                    WS,
                    &json!({"bot": "前端 Bot", "resource": "web", "hours": 1}),
                )
                .map_err(err)?;
            assert!(p.ops.is_empty());
            assert_eq!(
                lines(&p.changes),
                vec![l("授权 前端 Bot", "—", "（没认出：web）")]
            );
            Ok::<_, steve_modules::ApiError>(())
        })
        .expect("checks");
}

#[tokio::test(flavor = "multi_thread")]
async fn repos_are_global_candidates() {
    let h = setup().await;
    let c = changes::candidates(&h.env.modules, &caller(WS, ME)).expect("candidates");
    let line = format!("gh_repo:{} — 仓库 steve-test/demo", h.repo);
    assert!(c.iter().any(|x| x.line() == line), "{c:?}");
    let c = changes::candidates(&h.env.modules, &caller(WS2, ME)).expect("candidates");
    assert!(!c.iter().any(|x| x.code.starts_with("gh_repo:")), "{c:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_issue_becomes_an_item_once_with_a_from_link() {
    let h = setup().await;
    let me = caller(WS, ME);
    let (s, list) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/issues?repo={}", h.repo),
        None,
    )
    .await;
    assert_eq!(s, 200, "{list}");
    let issue = list[0]["id"].as_str().expect("issue").to_string();
    assert_eq!(list[0]["number"], json!(h.issue_no));
    assert_eq!(list[0]["item"], Value::Null);

    let uri = format!("/github/issues/{issue}/to-item");
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        &uri,
        Some(&json!({"mode": "later"})),
    )
    .await;
    assert_eq!((s, v), (400, json!({"error": "参数不对：mode"})));
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        &uri,
        Some(&json!({"bot": "bot_nope"})),
    )
    .await;
    assert_eq!((s, v), (404, json!({"error": "没有这个 Bot"})));
    let (s, _) = call(&h.api, Some(&caller(WS2, ME)), "POST", &uri, None).await;
    assert_eq!(s, 404, "another workspace");
    assert!(h.core.created().is_empty());

    // No body asks the dispatcher to select the Bot.
    let (s, v) = call(&h.api, Some(&me), "POST", &uri, None).await;
    assert_eq!(s, 200, "{v}");
    let item = v["item_id"].as_str().expect("item").to_string();
    let made = h.core.created();
    assert_eq!(made.len(), 1);
    let r = &made[0];
    assert_eq!(r.title, "登录后跳回首页");
    assert_eq!(r.bot, None);
    assert_eq!(r.project.as_deref(), Some(PROJECT));
    assert_eq!(
        r.source,
        ("GitHub".to_string(), steve_types::ItemSourceKind::Sig)
    );
    assert!(!r.propose);
    assert!(
        r.goal.starts_with(&format!(
            "{}\nGitHub Issue steve-test/demo#{}：登录后跳回首页",
            steve_modules::outbound::UNTRUSTED_OPEN,
            h.issue_no
        )),
        "{}",
        r.goal
    );
    assert!(r.goal.contains("没有回到 return_to 指的页面"), "{}", r.goal);
    assert!(
        h.fake
            .calls_to(
                "GET",
                &format!("/repos/steve-test/demo/issues/{}", h.issue_no)
            )
            .len()
            == 1
    );
    assert_eq!(q(&h, Inspect::LinksCount2, &[&item, &issue]), json!(1));
    let (_, list) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/issues?repo={}", h.repo),
        None,
    )
    .await;
    assert_eq!(list[0]["item"]["id"], json!(item));

    // again: the same item, nothing new
    let (s, v) = call(
        &h.api,
        Some(&me),
        "POST",
        &uri,
        Some(&json!({"bot": "bot_be"})),
    )
    .await;
    assert_eq!((s, v["item_id"].clone()), (200, json!(item)));
    assert_eq!(h.core.created().len(), 1);

    // a poll later keeps the link
    h.gh.poll_repo(&h.repo).await.ok();
    h.gh.settle().await;
    let (_, list) = call(
        &h.api,
        Some(&me),
        "GET",
        &format!("/github/issues?repo={}", h.repo),
        None,
    )
    .await;
    assert_eq!(list[0]["item"]["id"], json!(item));
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_patch_op_enforces_connection_ownership_and_revoked_guards_on_apply_and_undo() {
    let h = setup().await;
    let me = caller(WS, ME);
    let other = caller(WS, OTHER);
    let store = h.env.store();

    let pat_gh_id = h.fake.add_repo("steve-test/pat-demo", true, "main");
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
        Some(&json!({
            "connection_id": pat_conn_id,
            "gh_id": pat_gh_id,
            "project_id": "prj_other"
        })),
    )
    .await;
    assert_eq!(s, 200, "{pat_linked}");
    let pat_repo_id = pat_linked["id"].as_str().expect("pat repo id").to_string();

    // Another member cannot draft a gh_repo changeset for ME's personal PAT repository.
    let err = changes::draft(
        &h.env.modules,
        &other,
        KIND,
        Some(&pat_repo_id),
        "不关联项目",
        Origin::default(),
    )
    .await
    .expect_err("other member must not draft for ME's PAT repo");
    assert!(matches!(err, ApiError::NotFound(_)), "{err:?}");

    // ME drafts an unbind changeset, OTHER cannot apply it.
    h.env
        .gateway
        .reply(json!({"ops": [{"op": "set", "key": "project", "value": null}]}).to_string());
    let p = changes::draft(
        &h.env.modules,
        &me,
        KIND,
        Some(&pat_repo_id),
        "不关联项目",
        Origin::default(),
    )
    .await
    .expect("draft");

    let err = changes::apply(&h.env.modules, &other, &p.id)
        .expect_err("other member must not apply gh.repo.patch on ME's PAT repo");
    assert!(matches!(err, ApiError::NotFound(_)), "{err:?}");
    let row = store
        .read(|c| steve_store::github::repo_get(c, &pat_repo_id))
        .expect("read")
        .expect("repo");
    assert_eq!(row.project_id.as_deref(), Some("prj_other"));

    // ME applies it -> succeeds; OTHER cannot undo it.
    changes::apply(&h.env.modules, &me, &p.id).expect("owner apply");
    let err = changes::undo(&h.env.modules, &other, &p.id)
        .expect_err("other member must not undo gh.repo.patch on ME's PAT repo");
    assert!(matches!(err, ApiError::NotFound(_)), "{err:?}");
    let row = store
        .read(|c| steve_store::github::repo_get(c, &pat_repo_id))
        .expect("read")
        .expect("repo");
    assert_eq!(row.project_id, None);

    // Revoking the connection blocks undoing the unbind (cannot rebind revoked repo to project).
    Seed::UpdateConnectionsStatus
        .write(store, &[&"revoked", &pat_conn_id])
        .expect("revoke");
    let err = changes::undo(&h.env.modules, &me, &p.id)
        .expect_err("undoing unbind after connection revocation must fail");
    assert!(matches!(err, ApiError::Conflict(_)), "{err:?}");
    let row = store
        .read(|c| steve_store::github::repo_get(c, &pat_repo_id))
        .expect("read")
        .expect("repo");
    assert_eq!(row.project_id, None);

    // Reactivate, apply an enabled=false changeset, revoke again, then verify both undo (re-enable)
    // and direct apply (enabled=true) are blocked with 409 Conflict.
    Seed::UpdateConnectionsStatus
        .write(store, &[&"ok", &pat_conn_id])
        .expect("reactivate");
    let rev = store
        .read(|c| steve_store::github::repo_get(c, &pat_repo_id))
        .expect("read")
        .expect("repo")
        .revision;
    let cs_disable = store
        .write(|tx| {
            steve_store::base::changesets::ChangeSets(tx).create(
                WS,
                &steve_store::base::changesets::NewChangeset {
                    target_type: KIND.into(),
                    target_id: Some(pat_repo_id.clone()),
                    target_revision: Some(rev),
                    title: "disable repo".into(),
                    href: format!("#/settings/connections/github/{pat_repo_id}"),
                    changes: vec![Change::new("启用", "是", "否")],
                    ops: vec![json!({
                        "op": steve_github::config::OP_PATCH,
                        "id": pat_repo_id,
                        "enabled": false
                    })],
                    origin: "test".into(),
                    request: "disable".into(),
                    basis: "test".into(),
                    created_by: ME.into(),
                },
            )
        })
        .expect("create disable changeset");
    changes::apply(&h.env.modules, &me, &cs_disable.id).expect("apply disable");

    Seed::UpdateConnectionsStatus
        .write(store, &[&"revoked", &pat_conn_id])
        .expect("revoke again");
    let err = changes::undo(&h.env.modules, &me, &cs_disable.id)
        .expect_err("undoing disable after connection revocation must fail");
    assert!(matches!(err, ApiError::Conflict(_)), "{err:?}");
    let row = store
        .read(|c| steve_store::github::repo_get(c, &pat_repo_id))
        .expect("read")
        .expect("repo");
    assert!(!row.enabled);

    let cs_enable = store
        .write(|tx| {
            steve_store::base::changesets::ChangeSets(tx).create(
                WS,
                &steve_store::base::changesets::NewChangeset {
                    target_type: KIND.into(),
                    target_id: Some(pat_repo_id.clone()),
                    target_revision: Some(row.revision),
                    title: "enable repo".into(),
                    href: format!("#/settings/connections/github/{pat_repo_id}"),
                    changes: vec![Change::new("启用", "否", "是")],
                    ops: vec![json!({
                        "op": steve_github::config::OP_PATCH,
                        "id": pat_repo_id,
                        "enabled": true
                    })],
                    origin: "test".into(),
                    request: "enable".into(),
                    basis: "test".into(),
                    created_by: ME.into(),
                },
            )
        })
        .expect("create enable changeset");
    let err = changes::apply(&h.env.modules, &me, &cs_enable.id)
        .expect_err("applying enabled=true under revoked connection must fail");
    assert!(matches!(err, ApiError::Conflict(_)), "{err:?}");
    let row = store
        .read(|c| steve_store::github::repo_get(c, &pat_repo_id))
        .expect("read")
        .expect("repo");
    assert!(!row.enabled);
}

#[tokio::test(flavor = "multi_thread")]
async fn repo_config_emits_gh_config_while_webhook_sync_emits_gh() {
    let h = setup().await;
    let me = caller(WS, ME);
    let types = |evs: &[steve_store::BusEvent]| -> Vec<String> {
        evs.iter()
            .filter_map(|e| {
                serde_json::to_value(e)
                    .ok()?
                    .get("type")?
                    .as_str()
                    .map(str::to_owned)
            })
            .collect()
    };

    // Setup created the app (1 gh_config), linked the repo (1 gh_config), and ran the first poll (data-plane gh).
    let setup_types = types(&h.env.take_events());
    assert_eq!(
        setup_types.iter().filter(|t| *t == "gh_config").count(),
        2,
        "app create and repo link must emit 2 gh_config events, got {setup_types:?}"
    );
    let last_cfg = setup_types.iter().rposition(|t| t == "gh_config").unwrap();
    let first_poll = setup_types.iter().position(|t| t == "gh");
    assert!(
        first_poll.is_none_or(|idx| idx > last_cfg),
        "config setup ops must emit gh_config before initial poll emits gh, got {setup_types:?}"
    );

    // Explicit PATCH /github/repos/:id emits ONLY "gh_config", and repeat no-op PATCH emits [].
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo),
        Some(&json!({"enabled": false})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(types(&h.env.take_events()), vec!["gh_config".to_string()]);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo),
        Some(&json!({"enabled": true})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(types(&h.env.take_events()), vec!["gh_config".to_string()]);
    let (s, v) = call(
        &h.api,
        Some(&me),
        "PATCH",
        &format!("/github/repos/{}", h.repo),
        Some(&json!({"enabled": true})),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert!(types(&h.env.take_events()).is_empty());

    // Webhook PR event emits data-plane "gh" (never "gh_config").
    let hook_router: Router = steve_github::hooks::routes(h.gh.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let hook_server = tokio::spawn(async move {
        let _ = axum::serve(listener, hook_router).await;
    });
    h.fake
        .set_webhook_target(&format!("http://{addr}/hooks/github"));
    let d = h
        .fake
        .emit_fixture("pull_request.opened")
        .await
        .expect("emit pr");
    assert_eq!(d.status, 202);
    h.gh.settle().await;
    hook_server.abort();
    let hook_types = types(&h.env.take_events());
    assert!(
        hook_types.iter().any(|t| t == "gh"),
        "webhook sync must emit data-plane gh, got {hook_types:?}"
    );
    assert!(
        !hook_types.iter().any(|t| t == "gh_config"),
        "webhook sync must not emit gh_config, got {hook_types:?}"
    );

    // Explicit DELETE /github/repos/:id (unlink) emits ONLY "gh_config".
    let (s, v) = call(
        &h.api,
        Some(&me),
        "DELETE",
        &format!("/github/repos/{}", h.repo),
        None,
    )
    .await;
    assert_eq!(s, 200, "{v}");
    let unlink_types = types(&h.env.take_events());
    assert_eq!(unlink_types, vec!["gh_config".to_string()]);
}
