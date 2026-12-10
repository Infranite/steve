//! Tests for deterministic unpushed-commit & PR delivery verification (`unpushed_guard.rs`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use steve_modules::Caller;
use steve_node_api as na;
use steve_store::account_rows::NewAccount;
use steve_store::github::{PrRow, RepoRow, insert_repo, repo_of_project, upsert_pr};
use steve_store::{Accounts, ConnRow, Connections, Contacts, HealthState, NewParty};
use steve_types::{DecisionPrompt, DecisionStatus, UNPUSHED_COMMITS};

use crate::DecisionCommand;
use crate::git::tests::{g, repo};
use crate::node_git::{Applied, Ask, NodeGit};
use crate::patch;
use crate::repo::WS;
use crate::runtime::Check;
use crate::testkit::Kit;

fn init_repo_with_origin(root: &Path, name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let base = root.join(name);
    let bare = base.join("origin.git");
    let seed = base.join("seed");
    let local = base.join("repo");
    fs::create_dir_all(&bare).unwrap();
    fs::create_dir_all(&seed).unwrap();
    g(&bare, &["init", "--bare", "-q"]);
    g(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    g(&seed, &["init", "-q", "-b", "main"]);
    g(&seed, &["config", "user.email", "t@t"]);
    g(&seed, &["config", "user.name", "t"]);
    g(&seed, &["config", "commit.gpgsign", "false"]);
    fs::write(seed.join("README.md"), "m0\n").unwrap();
    g(&seed, &["add", "."]);
    g(&seed, &["commit", "-q", "-m", "m0"]);
    g(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]);
    g(&seed, &["push", "-q", "-u", "origin", "main"]);

    let out = std::process::Command::new("git")
        .args([
            "clone",
            "-q",
            &bare.to_string_lossy(),
            &local.to_string_lossy(),
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    g(&local, &["config", "user.email", "t@t"]);
    g(&local, &["config", "user.name", "t"]);
    g(&local, &["config", "commit.gpgsign", "false"]);
    (bare, seed, local)
}

fn enable_auto_accept(k: &Kit) {
    k.db()
        .settings_set(
            WS,
            json!({"accDefault": "auto"}).as_object().unwrap(),
            "owner",
        )
        .unwrap();
}

fn owner_caller(k: &Kit) -> Caller {
    steve_store::testkit::hub::mutations::seed_users(k.db().store()).unwrap();
    Caller {
        ws: WS.into(),
        me: "u".into(),
    }
}

fn pass_check() -> Check {
    Check {
        name: "cargo test".into(),
        passed: true,
        operated: false,
        scope: None,
    }
}

fn setup_worktree_item(
    k: &Kit,
    repo_dir: &Path,
    proj_id: &str,
    tag: &str,
) -> (String, String, String, PathBuf) {
    let id = k.item("run", &format!("任务-{tag}"), Some(proj_id));
    let sid = k.session(&id, "idle");
    let branch = format!("steve/{}", id.to_lowercase());
    let wt = k.core.config().worktrees.join(&id);
    g(
        repo_dir,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            &branch,
            &wt.to_string_lossy(),
            "main",
        ],
    );
    g(&wt, &["config", "user.email", "t@t"]);
    g(&wt, &["config", "user.name", "t"]);
    g(&wt, &["config", "commit.gpgsign", "false"]);
    k.db()
        .item_patch(
            &id,
            patch![
                cwd: wt.to_string_lossy().to_string(),
                branch: branch.as_str()
            ],
        )
        .unwrap();
    (id, sid, branch, wt)
}

struct SeedPr<'a> {
    proj_id: &'a str,
    repo_id: &'a str,
    pr_id: &'a str,
    number: i64,
    branch: &'a str,
    head_sha: &'a str,
    state: &'a str,
    updated: i64,
    item_id: Option<&'a str>,
}

fn seed_pr(k: &Kit, s: SeedPr<'_>) {
    let now = s.updated;
    k.db()
        .store()
        .write(|tx| {
            if repo_of_project(tx, WS, s.proj_id)?.is_none() {
                let party =
                    Contacts::new(tx).insert(WS, &NewParty::new("contact", "Bot", "owner"))?;
                let acc = Accounts(tx).insert(
                    WS,
                    &NewAccount {
                        system_id: "github".into(),
                        family: "git".into(),
                        party_id: party.id,
                        kind: "app".into(),
                        handle: format!("bot-{}", s.repo_id),
                        handle_display: "bot".into(),
                        display_name: "Bot".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "manual".into(),
                        source_label: "test".into(),
                    },
                )?;
                let conn_id = format!("conn_{}", s.repo_id);
                Connections(tx).insert(&ConnRow {
                    id: conn_id.clone(),
                    workspace_id: WS.into(),
                    account_id: acc.id,
                    adapter: "github".into(),
                    auth: "app".into(),
                    granted_scopes: vec![],
                    caps: vec!["repo.read".into()],
                    disabled_caps: vec![],
                    credential_item: None,
                    status: "ok".into(),
                    health: HealthState::default(),
                    config: json!({}),
                    last_sync: None,
                    created_by: "owner".into(),
                    revision: 1,
                    created: now,
                    updated: now,
                })?;
                insert_repo(
                    tx,
                    &RepoRow {
                        id: s.repo_id.into(),
                        workspace_id: WS.into(),
                        connection_id: conn_id,
                        gh_id: 100 + s.number,
                        owner: "acme".into(),
                        name: "steve".into(),
                        full_name: "acme/steve".into(),
                        default_branch: "main".into(),
                        private: false,
                        project_id: Some(s.proj_id.into()),
                        ingest: "poll".into(),
                        hook_id: None,
                        last_delivery: None,
                        poll_state: json!({}),
                        settings: json!({}),
                        enabled: true,
                        revision: 1,
                        created: now,
                        updated: now,
                    },
                )?;
            }
            upsert_pr(
                tx,
                &PrRow {
                    id: s.pr_id.into(),
                    workspace_id: WS.into(),
                    repo_id: s.repo_id.into(),
                    number: s.number,
                    gh_id: 500 + s.number,
                    title: format!("PR #{}", s.number),
                    url: format!("https://github.com/acme/steve/pull/{}", s.number),
                    state: s.state.into(),
                    draft: true,
                    head_ref: s.branch.into(),
                    head_sha: s.head_sha.into(),
                    base_ref: "main".into(),
                    author_login: "bot".into(),
                    author_account_id: None,
                    opened_by: "steve".into(),
                    body_excerpt: String::new(),
                    checks_state: "success".into(),
                    review_state: "none".into(),
                    mergeable: Some("clean".into()),
                    item_id: s.item_id.map(str::to_string),
                    link_source: Some("steve".into()),
                    created: now,
                    updated: now,
                    merged_at: None,
                    closed_at: None,
                },
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}

#[test]
fn auto_accept_blocks_on_unpushed_commits_without_pr_and_handles_open_pr_and_discard() {
    let k = Kit::new();
    let _ng = k.wire_node_git();
    enable_auto_accept(&k);
    let owner = owner_caller(&k);

    let (_bare, _seed, local) = init_repo_with_origin(k.home(), "origin-flow");
    let proj = k
        .db()
        .project_create(
            WS,
            "Steve",
            "",
            &local.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id, sid, branch, wt) = setup_worktree_item(&k, &local, &proj.id, "unpushed");

    fs::write(wt.join("one.txt"), "hello\n").unwrap();
    g(&wt, &["add", "."]);
    g(&wt, &["commit", "-q", "-m", "feat: first local commit"]);
    fs::write(wt.join("two.txt"), "world\nline2\n").unwrap();
    g(&wt, &["add", "."]);
    g(&wt, &["commit", "-q", "-m", "fix: second local commit"]);
    let head_sha = g(&wt, &["rev-parse", "HEAD"]);

    let sess = k.db().session(&sid).unwrap().unwrap();
    k.core
        .tool_deliver(&sess, "已完成全部改动", &[], &[pass_check()], &[])
        .unwrap();

    // Auto-acceptance must NOT close the item.
    assert_ne!(k.phase(&id), "closed");
    let open_cards: Vec<_> = k
        .db()
        .decisions_of_item(&id)
        .unwrap()
        .into_iter()
        .filter(|d| d.status == DecisionStatus::Open)
        .collect();
    assert_eq!(open_cards.len(), 1, "{open_cards:?}");
    let card = &open_cards[0];
    assert_eq!(card.kind, "ask");
    assert_eq!(card.subject_type, UNPUSHED_COMMITS);
    assert_eq!(card.question, "");
    assert_eq!(card.options, vec!["open_pr", "discard"]);
    match &card.question_template {
        Some(DecisionPrompt::UnpushedCommits {
            branch: tpl_branch,
            head_sha: tpl_sha,
            unpushed_commits,
            files_changed,
            insertions,
            deletions,
        }) => {
            assert_eq!(tpl_branch, &branch);
            assert_eq!(tpl_sha, &head_sha);
            assert_eq!(*unpushed_commits, 2);
            assert_eq!(*files_changed, 2);
            assert_eq!(*insertions, 3);
            assert_eq!(*deletions, 0);
        }
        other => panic!("expected DecisionPrompt::UnpushedCommits, got {other:?}"),
    }
    assert!(card.draft.contains(&branch));
    assert!(card.draft.contains("feat: first local commit"));
    assert!(card.draft.contains("fix: second local commit"));
    assert!(card.draft.contains("one.txt"));
    assert!(card.draft.contains("已完成全部改动"));

    // Owner picks `open_pr` -> resolves card, wakes agent with PR instructions, keeps item open.
    k.core
        .decision_command(
            &owner,
            &card.id,
            Some(card.revision),
            DecisionCommand::Resolve {
                choice: "open_pr".into(),
                text: "请发草稿 PR".into(),
            },
        )
        .unwrap();
    assert_ne!(k.phase(&id), "closed");
    let prompts = k.rt.prompts_of(&sid);
    assert!(
        prompts
            .iter()
            .any(|p| p.contains(&branch) && p.contains("PR") && p.contains("steve_deliver")),
        "expected PR instruction prompt, got {prompts:?}"
    );

    // Re-deliver without pushing, then re-deliver once more while card is open -> previous card expires.
    k.core
        .tool_deliver(&sess, "仍未推送再次交付1", &[], &[pass_check()], &[])
        .unwrap();
    let d1 = k
        .db()
        .decisions_of_item(&id)
        .unwrap()
        .into_iter()
        .find(|d| d.status == DecisionStatus::Open && d.subject_type == UNPUSHED_COMMITS)
        .unwrap();
    k.core
        .tool_deliver(&sess, "仍未推送再次交付2", &[], &[pass_check()], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &sid, "end_turn", None);
    let d1_after = k.db().decision(&d1.id).unwrap().unwrap();
    assert_eq!(d1_after.status, DecisionStatus::Expired);
    let d2 = k
        .db()
        .decisions_of_item(&id)
        .unwrap()
        .into_iter()
        .find(|d| d.status == DecisionStatus::Open && d.subject_type == UNPUSHED_COMMITS)
        .unwrap();

    // Resolving `discard` with empty/whitespace reason must be rejected.
    let err = k
        .core
        .decision_command(
            &owner,
            &d2.id,
            Some(d2.revision),
            DecisionCommand::Resolve {
                choice: "discard".into(),
                text: "   ".into(),
            },
        )
        .unwrap_err();
    assert!(err.to_string().contains("non-empty"), "{err}");
    assert_eq!(
        k.db().decision(&d2.id).unwrap().unwrap().status,
        DecisionStatus::Open
    );

    // Resolving `discard` with a reason closes the item and preserves the branch on disk.
    k.core
        .decision_command(
            &owner,
            &d2.id,
            Some(d2.revision),
            DecisionCommand::Resolve {
                choice: "discard".into(),
                text: "临时实验方案不需要合入".into(),
            },
        )
        .unwrap();
    steve_runtime::testkit::eventually_blocking("discard closes the item", || {
        k.phase(&id) == "closed"
    });
    let item_after = k.db().item(&id).unwrap().unwrap();
    assert_eq!(item_after.phase, steve_types::ItemPhase::Closed);
    assert_eq!(item_after.acceptance.as_deref(), Some("human"));
    let settled = k.db().decision(&d2.id).unwrap().unwrap();
    assert_eq!(settled.result["choice"], "discard");
    assert_eq!(settled.result["head_sha"], head_sha);
    assert_eq!(settled.result["text"], "临时实验方案不需要合入");
    assert!(!g(&local, &["branch", "--list", &branch]).is_empty());
}

#[test]
fn auto_accept_allows_pushed_landed_local_only_and_matching_pr_and_blocks_ahead_of_pr() {
    let k = Kit::new();
    let _ng = k.wire_node_git();
    enable_auto_accept(&k);

    // 1. Pushed branch (`unpushed_commits == 0`) -> auto-accepts.
    let (_bare1, seed1, local1) = init_repo_with_origin(k.home(), "origin-pushed");
    let proj1 = k
        .db()
        .project_create(
            WS,
            "Pushed",
            "",
            &local1.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id1, sid1, br1, wt1) = setup_worktree_item(&k, &local1, &proj1.id, "pushed");
    fs::write(wt1.join("ok.txt"), "ok\n").unwrap();
    g(&wt1, &["add", "."]);
    g(&wt1, &["commit", "-q", "-m", "feat: pushed"]);
    g(&wt1, &["push", "-q", "-u", "origin", &br1]);
    let s1 = k.db().session(&sid1).unwrap().unwrap();
    k.core
        .tool_deliver(&s1, "pushed", &[], &[pass_check()], &[])
        .unwrap();
    steve_runtime::testkit::eventually_blocking("pushed item auto-closes", || {
        k.phase(&id1) == "closed"
    });

    // 2. Rebased branch cherry-picked onto moved `origin/main` -> `landed_on_default = true` -> auto-accepts.
    let (id2, sid2, _br2, wt2) = setup_worktree_item(&k, &local1, &proj1.id, "landed");
    fs::write(wt2.join("rebase.txt"), "landed\n").unwrap();
    g(&wt2, &["add", "."]);
    g(&wt2, &["commit", "-q", "-m", "fix: landed commit"]);
    let landed_sha = g(&wt2, &["rev-parse", "HEAD"]);
    fs::write(seed1.join("up.txt"), "upstream\n").unwrap();
    g(&seed1, &["add", "."]);
    g(&seed1, &["commit", "-q", "-m", "chore: move main"]);
    g(
        &seed1,
        &["fetch", "-q", &local1.to_string_lossy(), &landed_sha],
    );
    g(&seed1, &["cherry-pick", &landed_sha]);
    g(&seed1, &["push", "-q", "origin", "main"]);
    g(&local1, &["fetch", "-q", "origin"]);
    let s2 = k.db().session(&sid2).unwrap().unwrap();
    k.core
        .tool_deliver(&s2, "landed elsewhere", &[], &[pass_check()], &[])
        .unwrap();
    steve_runtime::testkit::eventually_blocking("landed item auto-closes", || {
        k.phase(&id2) == "closed"
    });

    // 3. Local-only repo without remotes -> `has_remotes == false` -> auto-accepts.
    let local_only = repo(k.home());
    let proj_local = k
        .db()
        .project_create(
            WS,
            "LocalOnly",
            "",
            &local_only.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id3, sid3, _br3, wt3) = setup_worktree_item(&k, &local_only, &proj_local.id, "local");
    fs::write(wt3.join("l.txt"), "local\n").unwrap();
    g(&wt3, &["add", "."]);
    g(&wt3, &["commit", "-q", "-m", "feat: local"]);
    let s3 = k.db().session(&sid3).unwrap().unwrap();
    k.core
        .tool_deliver(&s3, "local repo", &[], &[pass_check()], &[])
        .unwrap();
    steve_runtime::testkit::eventually_blocking("local-only item auto-closes", || {
        k.phase(&id3) == "closed"
    });

    // 4. Synced open PR matching `head_sha` -> clears; then new commit beyond PR -> blocks (`UnpushedAheadOfPr`),
    //    then pushing + re-delivering expires card and closes item.
    let (_bare4, _seed4, local4) = init_repo_with_origin(k.home(), "origin-pr");
    let proj4 = k
        .db()
        .project_create(
            WS,
            "PrProj",
            "",
            &local4.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id4, sid4, br4, wt4) = setup_worktree_item(&k, &local4, &proj4.id, "pr-match");
    fs::write(wt4.join("pr1.txt"), "pr1\n").unwrap();
    g(&wt4, &["add", "."]);
    g(&wt4, &["commit", "-q", "-m", "feat: pr head"]);
    let pr_sha = g(&wt4, &["rev-parse", "HEAD"]);
    seed_pr(
        &k,
        SeedPr {
            proj_id: &proj4.id,
            repo_id: "ghr_match",
            pr_id: "ghp_match",
            number: 11,
            branch: &br4,
            head_sha: &pr_sha,
            state: "open",
            updated: crate::util::now(),
            item_id: None,
        },
    );
    let s4 = k.db().session(&sid4).unwrap().unwrap();
    k.core
        .tool_deliver(&s4, "matches synced pr", &[], &[pass_check()], &[])
        .unwrap();
    steve_runtime::testkit::eventually_blocking("PR-matched item auto-closes", || {
        k.phase(&id4) == "closed"
    });

    let (id5, sid5, br5, wt5) = setup_worktree_item(&k, &local4, &proj4.id, "pr-ahead");
    fs::write(wt5.join("c1.txt"), "c1\n").unwrap();
    g(&wt5, &["add", "."]);
    g(&wt5, &["commit", "-q", "-m", "feat: initial pr commit"]);
    let old_sha = g(&wt5, &["rev-parse", "HEAD"]);
    g(&wt5, &["push", "-q", "-u", "origin", &br5]);
    seed_pr(
        &k,
        SeedPr {
            proj_id: &proj4.id,
            repo_id: "ghr_match",
            pr_id: "ghp_ahead",
            number: 12,
            branch: &br5,
            head_sha: &old_sha,
            state: "open",
            updated: crate::util::now(),
            item_id: None,
        },
    );
    fs::write(wt5.join("c2.txt"), "c2\n").unwrap();
    g(&wt5, &["add", "."]);
    g(
        &wt5,
        &["commit", "-q", "-m", "fix: commit ahead of open pr"],
    );
    let s5 = k.db().session(&sid5).unwrap().unwrap();
    k.core
        .tool_deliver(&s5, "added follow-up commit", &[], &[pass_check()], &[])
        .unwrap();
    assert_ne!(k.phase(&id5), "closed");
    let ahead_card = k
        .db()
        .decisions_of_item(&id5)
        .unwrap()
        .into_iter()
        .find(|d| d.status == DecisionStatus::Open && d.subject_type == UNPUSHED_COMMITS)
        .expect("ahead-of-PR unpushed card");
    assert!(ahead_card.draft.contains("#12"), "{}", ahead_card.draft);

    g(&wt5, &["push", "-q", "origin", &br5]);
    k.core
        .tool_deliver(&s5, "pushed follow-up commit", &[], &[pass_check()], &[])
        .unwrap();
    steve_runtime::testkit::eventually_blocking("PR-pushed item auto-closes", || {
        k.phase(&id5) == "closed"
    });
    assert_eq!(
        k.db().decision(&ahead_card.id).unwrap().unwrap().status,
        DecisionStatus::Expired
    );
}

#[test]
fn auto_accept_falls_back_to_manual_accept_on_open_gh_pr_open_or_verification_failure() {
    // Case A: open `gh_pr_open` approval exists -> falls back to manual `accept` card with warning.
    let k = Kit::new();
    let _ng = k.wire_node_git();
    enable_auto_accept(&k);
    let (_bare, _seed, local) = init_repo_with_origin(k.home(), "origin-ghpr");
    let proj = k
        .db()
        .project_create(
            WS,
            "Proj",
            "",
            &local.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id, sid, _br, wt) = setup_worktree_item(&k, &local, &proj.id, "open-ghpr");
    fs::write(wt.join("w.txt"), "w\n").unwrap();
    g(&wt, &["add", "."]);
    g(&wt, &["commit", "-q", "-m", "feat: waiting pr approval"]);
    k.db()
        .decision_create(steve_store::NewDecision {
            workspace_id: WS.into(),
            kind: "approve".into(),
            subject_type: "gh_pr_open".into(),
            subject_id: "pr_req_1".into(),
            item_id: Some(id.clone()),
            session_id: Some(sid.clone()),
            question: "Approve opening PR?".into(),
            question_template: None,
            draft: None,
            options: Some(vec!["yes".into(), "no".into()]),
            requested_by: "bot".into(),
            source: None,
            wait: None,
            card: None,
        })
        .unwrap();

    let sess = k.db().session(&sid).unwrap().unwrap();
    k.core
        .tool_deliver(&sess, "waiting pr", &[], &[pass_check()], &[])
        .unwrap();
    assert_ne!(k.phase(&id), "closed");
    let open: Vec<_> = k
        .db()
        .decisions_of_item(&id)
        .unwrap()
        .into_iter()
        .filter(|d| d.status == DecisionStatus::Open)
        .collect();
    assert!(!open.iter().any(|d| d.subject_type == UNPUSHED_COMMITS));
    let accept_card = open
        .iter()
        .find(|d| d.kind == "accept")
        .expect("fallback manual accept card");
    assert!(
        accept_card.draft.contains("待审批的开 PR 卡片"),
        "{}",
        accept_card.draft
    );

    // Case B: NodeGit verification error -> fails closed to manual `accept` card (never auto-closes).
    struct FailingNodeGit;

    #[async_trait]
    impl NodeGit for FailingNodeGit {
        fn on_node(&self, _item: &str) -> bool {
            false
        }
        async fn facts(&self, _item: &str, _q: Ask) -> na::ApiResult<na::GitFacts> {
            Err(na::Error::new(na::Code::Unavailable, "node offline"))
        }
        async fn project_facts(&self, _project_id: &str, _q: Ask) -> na::ApiResult<na::GitFacts> {
            Err(na::Error::new(na::Code::Unavailable, "node offline"))
        }
        async fn apply(
            &self,
            _item: &str,
            _operation: &str,
            _subject: &str,
            _on: &na::GitFacts,
            _action: na::GitAction,
        ) -> Applied {
            Applied::Failed(na::Error::new(na::Code::Unavailable, "node offline"))
        }
    }

    let k_fail = Kit::new();
    k_fail.core.set_node_git(Arc::new(FailingNodeGit));
    enable_auto_accept(&k_fail);
    let (_b2, _s2, local2) = init_repo_with_origin(k_fail.home(), "origin-fail");
    let proj2 = k_fail
        .db()
        .project_create(
            WS,
            "FailProj",
            "",
            &local2.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id_f, sid_f, _br_f, _wt_f) = setup_worktree_item(&k_fail, &local2, &proj2.id, "offline");
    let sess_f = k_fail.db().session(&sid_f).unwrap().unwrap();
    k_fail
        .core
        .tool_deliver(&sess_f, "node offline", &[], &[pass_check()], &[])
        .unwrap();
    assert_ne!(k_fail.phase(&id_f), "closed");
    let accept_f = k_fail
        .db()
        .decisions_of_item(&id_f)
        .unwrap()
        .into_iter()
        .find(|d| d.status == DecisionStatus::Open && d.kind == "accept")
        .expect("manual accept fallback when node unavailable");
    assert!(
        accept_f.draft.contains("node offline"),
        "{}",
        accept_f.draft
    );
}

#[test]
fn old_node_without_unpushed_feature_blocks_auto_yet_allows_human_and_waived() {
    struct OldNodeGit(Arc<crate::testkit::TestNodeGit>);

    #[async_trait]
    impl NodeGit for OldNodeGit {
        fn on_node(&self, item: &str) -> bool {
            <crate::testkit::TestNodeGit as NodeGit>::on_node(&*self.0, item)
        }
        async fn facts(&self, item: &str, q: Ask) -> na::ApiResult<na::GitFacts> {
            if q.reads
                .iter()
                .any(|r| matches!(r, na::GitRead::BranchUnpushed { .. }))
            {
                return Err(na::Error::new(
                    na::Code::Unsupported,
                    "Node does not advertise FEATURE_GIT_UNPUSHED",
                ));
            }
            <crate::testkit::TestNodeGit as NodeGit>::facts(&*self.0, item, q).await
        }
        async fn project_facts(&self, _project_id: &str, _q: Ask) -> na::ApiResult<na::GitFacts> {
            Err(na::Error::new(
                na::Code::Unsupported,
                "Node does not advertise FEATURE_GIT_UNPUSHED",
            ))
        }
        async fn apply(
            &self,
            item: &str,
            operation: &str,
            subject: &str,
            on: &na::GitFacts,
            action: na::GitAction,
        ) -> Applied {
            <crate::testkit::TestNodeGit as NodeGit>::apply(
                &*self.0, item, operation, subject, on, action,
            )
            .await
        }
    }

    let k = Kit::new();
    let real_ng = crate::testkit::TestNodeGit::new(k.home(), k.core.store().clone());
    k.core.set_node_git(Arc::new(OldNodeGit(real_ng)));
    enable_auto_accept(&k);
    let owner = owner_caller(&k);

    let (_bare, _seed, local) = init_repo_with_origin(k.home(), "origin-old-node");
    let proj = k
        .db()
        .project_create(
            WS,
            "OldNodeProj",
            "",
            &local.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();

    // 1. Auto-accept on old Node fails closed on BranchUnpushed -> opens manual accept card,
    //    then answering `pass` still closes because `Fingerprint` succeeded independently.
    let (id, sid, _br, wt) = setup_worktree_item(&k, &local, &proj.id, "old-auto");
    fs::write(wt.join("f1.txt"), "one\n").unwrap();
    g(&wt, &["add", "."]);
    g(&wt, &["commit", "-q", "-m", "feat: unpushed on old node"]);
    let sess = k.db().session(&sid).unwrap().unwrap();
    k.core
        .tool_deliver(&sess, "old node deliver", &[], &[pass_check()], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &sid, "end_turn", None);
    assert_ne!(k.phase(&id), "closed");
    let accept_card = k
        .db()
        .decisions_of_item(&id)
        .unwrap()
        .into_iter()
        .find(|d| d.status == DecisionStatus::Open && d.kind == "accept")
        .expect("manual accept card opened when old Node lacks BranchUnpushed");
    assert!(
        accept_card.draft.contains("FEATURE_GIT_UNPUSHED"),
        "{}",
        accept_card.draft
    );

    k.core
        .decision_command(
            &owner,
            &accept_card.id,
            Some(accept_card.revision),
            DecisionCommand::Resolve {
                choice: "pass".into(),
                text: String::new(),
            },
        )
        .unwrap();
    steve_runtime::testkit::eventually_blocking("human accept closes on old Node", || {
        k.phase(&id) == "closed"
    });

    // 2. Waived item closes cleanly without deadlocking on old Node.
    let (id_w, sid_w, _br_w, wt_w) = setup_worktree_item(&k, &local, &proj.id, "old-waived");
    k.db()
        .item_patch(&id_w, patch![accept_mode: "waived"])
        .unwrap();
    fs::write(wt_w.join("w1.txt"), "waived\n").unwrap();
    g(&wt_w, &["add", "."]);
    g(&wt_w, &["commit", "-q", "-m", "feat: waived on old node"]);
    let sess_w = k.db().session(&sid_w).unwrap().unwrap();
    k.core
        .tool_deliver(&sess_w, "waived old node", &[], &[pass_check()], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &sid_w, "end_turn", None);
    steve_runtime::testkit::eventually_blocking("waived item closes on old Node", || {
        k.phase(&id_w) == "closed"
    });
}

#[test]
fn delegated_settlement_and_delegated_close_enforce_unpushed_red_line() {
    let k = Kit::new();
    let _ng = k.wire_node_git();
    let now = crate::util::now();
    k.db()
        .store()
        .write(|w| {
            steve_store::UserRows(w).insert("owner", WS, "sub_o", "Owner", "owner", now)?;
            w.members().add(WS, "owner", "owner", 1)?;
            steve_store::delegated_approval::set_policy(
                w,
                WS,
                "owner",
                0,
                true,
                steve_types::DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
                steve_types::DelegatedApprovalCategories::default(),
                now,
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    k.manual_acceptance();

    let (_bare, _seed, local) = init_repo_with_origin(k.home(), "origin-delegated");
    let proj = k
        .db()
        .project_create(
            WS,
            "DelegatedProj",
            "",
            &local.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();

    // 1. Direct `settle_delegated_decision` must return `DelegatedRedLineBlocked` without resolving card or closing item.
    let (id1, sid1, _br1, wt1) = setup_worktree_item(&k, &local, &proj.id, "delegated-settle");
    fs::write(wt1.join("d1.txt"), "d1\n").unwrap();
    g(&wt1, &["add", "."]);
    g(
        &wt1,
        &["commit", "-q", "-m", "feat: unpushed for delegated settle"],
    );
    let sess1 = k.db().session(&sid1).unwrap().unwrap();
    k.core
        .tool_deliver(&sess1, "ready for review", &[], &[pass_check()], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &sid1, "end_turn", None);
    let d_acc = k
        .db()
        .decisions_of_item(&id1)
        .unwrap()
        .into_iter()
        .find(|d| d.status == DecisionStatus::Open && d.kind == "accept")
        .expect("manual accept decision");

    let rec = steve_types::DelegatedApprovalRecord {
        decision_id: d_acc.id.clone(),
        item_id: Some(id1.clone()),
        category: steve_types::DelegatedApprovalCategory::Acceptance,
        outcome: steve_types::DelegatedApprovalOutcome::Approved,
        choice: Some("pass".into()),
        confidence_pct: Some(98),
        reason: "ok".into(),
        rule_code: None,
        model: Some("mock-smart".into()),
        created_at: now,
    };
    let err = k
        .core
        .settle_delegated_decision(
            WS,
            &d_acc.id,
            d_acc.revision,
            steve_types::DelegatedApprovalCategory::Acceptance,
            "pass",
            None,
            &rec,
        )
        .unwrap_err();
    assert!(
        matches!(
            err,
            crate::CoreError::DelegatedRedLineBlocked {
                rule_code: "unpushed_branch_without_pr",
                ..
            }
        ),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        k.db().decision(&d_acc.id).unwrap().unwrap().status,
        DecisionStatus::Open
    );
    assert_ne!(k.phase(&id1), "closed");

    // 2. Direct `ClosePolicy::Delegated` close in `cycle::try_close` also blocks unpushed branch.
    let (id2, sid2, _br2, wt2) = setup_worktree_item(&k, &local, &proj.id, "delegated-cycle");
    fs::write(wt2.join("d2.txt"), "d2\n").unwrap();
    g(&wt2, &["add", "."]);
    g(
        &wt2,
        &["commit", "-q", "-m", "feat: unpushed for cycle delegated"],
    );
    let sess2 = k.db().session(&sid2).unwrap().unwrap();
    k.core
        .tool_deliver(&sess2, "ready", &[], &[pass_check()], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &sid2, "end_turn", None);
    k.core.git_before(&id2);
    k.core
        .tx()
        .accept_delivery_in(
            &id2,
            crate::cycle::ClosePolicy::Delegated,
            Some("delegated direct"),
            |_, _| Ok(()),
        )
        .unwrap();
    assert_ne!(k.phase(&id2), "closed");
    assert!(
        k.db()
            .decisions_of_item(&id2)
            .unwrap()
            .iter()
            .any(|d| d.status == DecisionStatus::Open && d.subject_type == UNPUSHED_COMMITS)
    );
}

#[test]
fn branch_unpushed_seen_rejects_invalidated_stale_or_mismatched_cache() {
    use crate::unpushed_guard::BranchDeliveryGuard;

    // Part A: Direct Node worktree item cache validation (`Slot`).
    let k = Kit::new();
    let _ng = k.wire_node_git();
    let (_bare, _seed, local) = init_repo_with_origin(k.home(), "origin-freshness");
    let proj = k
        .db()
        .project_create(
            WS,
            "FreshProj",
            "",
            &local.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id, _sid, br, wt) = setup_worktree_item(&k, &local, &proj.id, "fresh");
    fs::write(wt.join("f.txt"), "ok\n").unwrap();
    g(&wt, &["add", "."]);
    g(&wt, &["commit", "-q", "-m", "feat: pushed"]);
    g(&wt, &["push", "-q", "-u", "origin", &br]);

    // 1. Fresh in Tx1 -> Clear; consumed in Tx2 without `git_before` -> VerificationUnavailable.
    k.core.git_before(&id);
    {
        let mut t = k.core.tx();
        let item = t.db().item(&id).unwrap().unwrap();
        assert_eq!(
            t.branch_delivery_guard(&item).unwrap(),
            BranchDeliveryGuard::Clear
        );
    }
    {
        let mut t = k.core.tx();
        let item = t.db().item(&id).unwrap().unwrap();
        assert!(matches!(
            t.branch_delivery_guard(&item).unwrap(),
            BranchDeliveryGuard::VerificationUnavailable { .. }
        ));
    }

    // 2. Explicit `git_invalidate` clears freshness even inside the same Tx.
    k.core.git_before(&id);
    {
        let mut t = k.core.tx();
        t.git_invalidate(&id);
        let item = t.db().item(&id).unwrap().unwrap();
        assert!(matches!(
            t.branch_delivery_guard(&item).unwrap(),
            BranchDeliveryGuard::VerificationUnavailable { .. }
        ));
    }

    // 3. Changing `item.cwd` invalidates cached facts because `Want` no longer matches.
    k.core.git_before(&id);
    let other_dir = k.home().join("other-wt");
    fs::create_dir_all(&other_dir).unwrap();
    k.db()
        .item_patch(&id, patch![cwd: other_dir.to_string_lossy().to_string()])
        .unwrap();
    {
        let mut t = k.core.tx();
        let item = t.db().item(&id).unwrap().unwrap();
        assert!(matches!(
            t.branch_delivery_guard(&item).unwrap(),
            BranchDeliveryGuard::VerificationUnavailable { .. }
        ));
    }

    // Part B: Project fallback (`BranchUnpushedSlot` when `on_node == false`).
    struct ProjectFallbackGit;

    #[async_trait]
    impl NodeGit for ProjectFallbackGit {
        fn on_node(&self, _item: &str) -> bool {
            false
        }
        async fn facts(&self, _item: &str, _q: Ask) -> na::ApiResult<na::GitFacts> {
            Err(na::Error::new(na::Code::Invalid, "not on item"))
        }
        async fn project_facts(&self, _project_id: &str, q: Ask) -> na::ApiResult<na::GitFacts> {
            let reads = q
                .reads
                .into_iter()
                .map(|r| na::GitReadFact {
                    read: r,
                    observed: "sha_clean".into(),
                    answer: na::GitAnswer::BranchUnpushed {
                        branch_exists: true,
                        head_sha: Some("sha_clean".into()),
                        has_remotes: true,
                        unpushed_commits: 0,
                        landed_on_default: false,
                        default_branch: Some("origin/main".into()),
                        commits: vec![],
                        files_changed: 0,
                        insertions: 0,
                        deletions: 0,
                        changed_files: vec![],
                    },
                })
                .collect();
            Ok(na::GitFacts {
                revision: na::Revision::new("rev_fallback").unwrap(),
                head: "sha_clean".into(),
                branch: Some("steve/fallback".into()),
                dirty: false,
                refs: vec![],
                ranges: vec![],
                reads,
            })
        }
        async fn apply(
            &self,
            _item: &str,
            _operation: &str,
            _subject: &str,
            _on: &na::GitFacts,
            _action: na::GitAction,
        ) -> Applied {
            Applied::Unknown("unused".into())
        }
    }

    let k_fb = Kit::new();
    k_fb.core.set_node_git(Arc::new(ProjectFallbackGit));
    let proj_fb = k_fb
        .db()
        .project_create(
            WS,
            "FallbackProj",
            "",
            &k_fb.home().join("repo").to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let id_fb = k_fb.item("run", "fallback-freshness", Some(&proj_fb.id));
    k_fb.db()
        .item_patch(&id_fb, patch![branch: "steve/fallback"])
        .unwrap();

    k_fb.core.git_before(&id_fb);
    {
        let mut t = k_fb.core.tx();
        let item = t.db().item(&id_fb).unwrap().unwrap();
        assert_eq!(
            t.branch_delivery_guard(&item).unwrap(),
            BranchDeliveryGuard::Clear
        );
    }
    {
        let mut t = k_fb.core.tx();
        let item = t.db().item(&id_fb).unwrap().unwrap();
        assert!(matches!(
            t.branch_delivery_guard(&item).unwrap(),
            BranchDeliveryGuard::VerificationUnavailable { .. }
        ));
    }
    k_fb.core.git_before(&id_fb);
    k_fb.db()
        .item_patch(&id_fb, patch![branch: "steve/fallback-renamed"])
        .unwrap();
    {
        let mut t = k_fb.core.tx();
        let item = t.db().item(&id_fb).unwrap().unwrap();
        assert!(matches!(
            t.branch_delivery_guard(&item).unwrap(),
            BranchDeliveryGuard::VerificationUnavailable { .. }
        ));
    }
}

#[test]
fn discard_unpushed_commits_refreshes_git_and_rejects_stale_head_sha() {
    assert!(crate::orchestrator::decides_on_result(
        "ask",
        UNPUSHED_COMMITS,
        "discard"
    ));
    assert!(!crate::orchestrator::decides_on_result(
        "ask",
        UNPUSHED_COMMITS,
        "open_pr"
    ));

    let k = Kit::new();
    let _ng = k.wire_node_git();
    enable_auto_accept(&k);
    let owner = owner_caller(&k);

    let (_bare, _seed, local) = init_repo_with_origin(k.home(), "origin-discard-stale");
    let proj = k
        .db()
        .project_create(
            WS,
            "DiscardProj",
            "",
            &local.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id, sid, _br, wt) = setup_worktree_item(&k, &local, &proj.id, "discard-stale");
    fs::write(wt.join("c1.txt"), "c1\n").unwrap();
    g(&wt, &["add", "."]);
    g(&wt, &["commit", "-q", "-m", "feat: commit 1"]);
    let sha1 = g(&wt, &["rev-parse", "HEAD"]);

    let sess = k.db().session(&sid).unwrap().unwrap();
    k.core
        .tool_deliver(&sess, "commit 1 delivered", &[], &[pass_check()], &[])
        .unwrap();
    k.rt.end_turn(&k.core, &sid, "end_turn", None);
    let card = k
        .db()
        .decisions_of_item(&id)
        .unwrap()
        .into_iter()
        .find(|d| d.status == DecisionStatus::Open && d.subject_type == UNPUSHED_COMMITS)
        .expect("unpushed_commits card");
    match &card.question_template {
        Some(DecisionPrompt::UnpushedCommits { head_sha, .. }) => assert_eq!(head_sha, &sha1),
        other => panic!("unexpected template: {other:?}"),
    }

    // Add a new local commit after the card was opened without pushing.
    fs::write(wt.join("c2.txt"), "c2\n").unwrap();
    g(&wt, &["add", "."]);
    g(&wt, &["commit", "-q", "-m", "feat: commit 2 after card"]);

    let err = k
        .core
        .decision_command(
            &owner,
            &card.id,
            Some(card.revision),
            DecisionCommand::Resolve {
                choice: "discard".into(),
                text: "放弃旧快照".into(),
            },
        )
        .unwrap_err();
    assert!(
        matches!(err, crate::CoreError::Status(409, _)),
        "expected 409 Conflict on stale discard, got {err:?}"
    );
    assert_eq!(
        k.db().decision(&card.id).unwrap().unwrap().status,
        DecisionStatus::Open
    );
    assert_ne!(k.phase(&id), "closed");
}

#[test]
fn pr_matching_prefers_exact_head_sha_and_isolates_unbound_projects() {
    use crate::unpushed_guard::BranchDeliveryGuard;

    let k = Kit::new();
    let _ng = k.wire_node_git();
    let (_bare, _seed, local) = init_repo_with_origin(k.home(), "origin-pr-prio");
    let proj_bound = k
        .db()
        .project_create(
            WS,
            "BoundProj",
            "",
            &local.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id1, _sid1, br1, wt1) = setup_worktree_item(&k, &local, &proj_bound.id, "multi-pr");
    fs::write(wt1.join("c1.txt"), "c1\n").unwrap();
    g(&wt1, &["add", "."]);
    g(&wt1, &["commit", "-q", "-m", "feat: old"]);
    let stale_sha = g(&wt1, &["rev-parse", "HEAD"]);
    fs::write(wt1.join("c2.txt"), "c2\n").unwrap();
    g(&wt1, &["add", "."]);
    g(&wt1, &["commit", "-q", "-m", "feat: live"]);
    let live_sha = g(&wt1, &["rev-parse", "HEAD"]);

    // Older updated PR #201 matches `live_sha`, newer updated PR #202 is at `stale_sha`.
    seed_pr(
        &k,
        SeedPr {
            proj_id: &proj_bound.id,
            repo_id: "ghr_prio",
            pr_id: "ghp_201",
            number: 201,
            branch: &br1,
            head_sha: &live_sha,
            state: "open",
            updated: 100,
            item_id: None,
        },
    );
    seed_pr(
        &k,
        SeedPr {
            proj_id: &proj_bound.id,
            repo_id: "ghr_prio",
            pr_id: "ghp_202",
            number: 202,
            branch: &br1,
            head_sha: &stale_sha,
            state: "open",
            updated: 200,
            item_id: None,
        },
    );
    assert_eq!(
        k.core.branch_delivery_guard(&id1).unwrap(),
        BranchDeliveryGuard::Clear
    );

    // Unbound project must NOT match an unlinked PR from another repo by branch+SHA alone;
    // only after explicitly linking `item_id` does it clear.
    let (_bare_u, _seed_u, local_u) = init_repo_with_origin(k.home(), "origin-pr-unbound");
    let proj_unbound = k
        .db()
        .project_create(
            WS,
            "UnboundProj",
            "",
            &local_u.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    let (id_u, _sid_u, br_u, wt_u) = setup_worktree_item(&k, &local_u, &proj_unbound.id, "unbound");
    fs::write(wt_u.join("u1.txt"), "u1\n").unwrap();
    g(&wt_u, &["add", "."]);
    g(&wt_u, &["commit", "-q", "-m", "feat: unbound"]);
    let sha_u = g(&wt_u, &["rev-parse", "HEAD"]);

    // Seed PR in `ghr_prio` (bound to `proj_bound`, NOT `proj_unbound`) with same branch & SHA and `item_id: None`.
    seed_pr(
        &k,
        SeedPr {
            proj_id: &proj_bound.id,
            repo_id: "ghr_prio",
            pr_id: "ghp_other_repo",
            number: 203,
            branch: &br_u,
            head_sha: &sha_u,
            state: "open",
            updated: 300,
            item_id: None,
        },
    );
    assert!(matches!(
        k.core.branch_delivery_guard(&id_u).unwrap(),
        BranchDeliveryGuard::UnpushedWithoutPr(_)
    ));

    seed_pr(
        &k,
        SeedPr {
            proj_id: &proj_bound.id,
            repo_id: "ghr_prio",
            pr_id: "ghp_other_repo",
            number: 203,
            branch: &br_u,
            head_sha: &sha_u,
            state: "open",
            updated: 301,
            item_id: Some(&id_u),
        },
    );
    assert_eq!(
        k.core.branch_delivery_guard(&id_u).unwrap(),
        BranchDeliveryGuard::Clear
    );
}
