//! N0e-E11a: an item's worktree made and given back by its session's backend (the local Node). The
//! core only names where it goes and decides whether it may go; it never runs `git worktree add` or
//! `remove` for such a session, and applies what the backend tells it only to the item's current
//! session.

use std::path::{Path, PathBuf};

use crate::CreateItem;
use crate::git::tests::{branch_with, g, git_test, repo};
use crate::patch;
use crate::repo::WS;
use crate::testkit::Kit;
use crate::workspace::DiskPolicy;

fn project(k: &Kit) -> (PathBuf, String) {
    let r = repo(k.home());
    let p = k
        .db()
        .project_create(
            WS,
            "G",
            "",
            &r.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();
    (r, p.id)
}

/// A kit whose backend makes worktrees, binding every new session there when `binds`.
fn kit(binds: bool) -> Kit {
    let k = Kit::new();
    {
        let mut st = k.rt.st();
        st.makes_worktrees = true;
        st.binds_worktrees = binds;
    }
    k
}

fn create(k: &Kit, p: &str) -> crate::repo::Item {
    k.core
        .create_item(CreateItem {
            ws: WS.into(),
            goal: "g".into(),
            title: "新事项".into(),
            bot: Some("dev".into()),
            project: Some(Some(p.into())),
            ..crate::CreateItem::test_me("", "", "")
        })
        .unwrap()
}

/// The Node making the worktree (as `git worktree add` does where the core named it).
fn node_makes(r: &Path, wt: &Path, branch: &str) {
    g(
        r,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            &wt.to_string_lossy(),
            "main",
        ],
    );
}

#[test]
fn a_worktree_its_backend_makes_is_only_named_under_the_lock() {
    let k = kit(true);
    let (r, p) = project(&k);
    let i = create(&k, &p);
    let wt = k.core.config().worktrees.join(&i.id);
    let branch = format!("steve/{}", i.id.to_lowercase());
    // named, not made: the session starts there, the agent is told where it works
    assert!(!wt.exists(), "the core made no worktree");
    let i = k.db().item(&i.id).unwrap().unwrap();
    assert_eq!(i.cwd.as_deref(), Some(wt.to_string_lossy().as_ref()));
    assert_eq!(i.branch.as_deref(), Some(branch.as_str()));
    let s = k.db().sessions_of_item(&i.id).unwrap().pop().unwrap();
    assert_eq!(s.cwd, wt.to_string_lossy());
    assert!(k.rt.prompts_of(&s.id)[0].contains(&format!("Working directory: {}", wt.display())));
    assert!(
        git_test(&r, &["rev-parse", "--verify", "--quiet", &branch]) != Ok(true),
        "no branch made either"
    );
    // the backend made it: where it is is applied, the same place (no change)
    node_makes(&r, &wt, &branch);
    k.core
        .workspace_ready(&s.id, &wt.to_string_lossy(), Some(&branch))
        .unwrap();
    assert_eq!(
        k.db().item(&i.id).unwrap().unwrap().cwd.as_deref(),
        Some(wt.to_string_lossy().as_ref())
    );
}

#[test]
fn a_late_answer_for_an_older_session_changes_nothing() {
    let k = kit(true);
    let (_, p) = project(&k);
    let i = create(&k, &p);
    let old = k.db().sessions_of_item(&i.id).unwrap().pop().unwrap();
    k.db()
        .session_patch(&old.id, patch![status: "ended"])
        .unwrap();
    let new = k
        .core
        .tx()
        .start_session(&i.id, Some("继续"), None)
        .unwrap();
    k.core
        .workspace_ready(&old.id, "/elsewhere/ST-x", Some("steve/x"))
        .unwrap();
    let after = k.db().item(&i.id).unwrap().unwrap();
    assert_eq!(after.cwd.as_deref(), Some(new.cwd.as_str()));
    assert_ne!(after.branch.as_deref(), Some("steve/x"));
    // nor does a prepare failure of it raise a card
    k.core
        .workspace_failed(&old.id, crate::WorkspaceFailure::Other("boom"))
        .unwrap();
    assert!(!k.open_kinds(&i.id).contains(&"fail".to_string()));
    // the current one's does, in the start's words
    k.core
        .workspace_failed(
            &new.id,
            crate::WorkspaceFailure::Other("git worktree: not a worktree"),
        )
        .unwrap();
    let cards = k.db().decisions_of_item(&i.id).unwrap();
    assert!(
        cards
            .iter()
            .any(|d| d.kind == "fail" && d.question == "开不了会话：git worktree: not a worktree"),
        "{:?}",
        cards.iter().map(|d| &d.question).collect::<Vec<_>>()
    );
}

#[test]
fn below_the_floor_the_backends_refusal_reads_as_steves() {
    let k = Kit::with(|c| {
        c.disk = DiskPolicy {
            floor: u64::MAX,
            low: u64::MAX,
            idle_ms: i64::MAX,
            alert_bytes: Some(0),
            item_warn_bytes: u64::MAX,
        }
    });
    {
        let mut st = k.rt.st();
        st.makes_worktrees = true;
        st.binds_worktrees = true;
    }
    let (_, p) = project(&k);
    // the floor is the Node's to check now: the item starts, its session waits for the worktree
    let i = create(&k, &p);
    let s = k.db().sessions_of_item(&i.id).unwrap().pop().unwrap();
    assert!(k.open_kinds(&i.id).is_empty());
    k.core
        .workspace_failed(&s.id, crate::WorkspaceFailure::DiskLow)
        .unwrap();
    let cards = k.db().decisions_of_item(&i.id).unwrap();
    assert!(
        cards.iter().any(|d| d.kind == "fail"
            && d.question.starts_with("开不了会话：")
            && d.question.contains("磁盘空间不足")),
        "{:?}",
        cards.iter().map(|d| &d.question).collect::<Vec<_>>()
    );
}

#[test]
fn a_finished_items_worktree_goes_back_through_its_backend_preserving_unmerged_branches_and_reporting_failures()
 {
    let k = kit(true);
    let (r, p) = project(&k);
    // done, its work merged: dispatched to session backend with keep_branch=false
    let done = k.item("done", "收尾", Some(&p));
    let (branch, wt) = branch_with(&r, &k.core.config().worktrees, &done, "x.txt", "x\n");
    k.db()
        .item_patch(
            &done,
            patch![cwd: wt.to_string_lossy().to_string(), branch: branch.as_str()],
        )
        .unwrap();
    g(&r, &["merge", "-q", "--ff-only", &branch]);
    let s = k.session(&done, "ended");
    k.rt.st().node_made.insert(s.clone());
    assert!(k.core.tidy_branch_now(&done).unwrap());
    assert_eq!(k.rt.st().tidies, vec![(s.clone(), false)]);
    assert!(wt.exists(), "the core removed nothing itself");
    // what the backend did is written when it says so
    g(&r, &["worktree", "remove", &wt.to_string_lossy()]);
    g(&r, &["branch", "-d", &branch]);
    k.core.workspace_tidied(&done, true, None).unwrap();
    let tl = k.timeline_texts(&done);
    assert!(
        tl.iter()
            .any(|t| t == &format!("删除了工作区 {}；删除了已合并的分支 {branch}", wt.display())),
        "{tl:?}"
    );

    // done, not merged: worktree is still cleaned right away while its unmerged branch stays
    let open = k.item("done", "收尾", Some(&p));
    let (b2, wt2) = branch_with(&r, &k.core.config().worktrees, &open, "y.txt", "y\n");
    k.db()
        .item_patch(
            &open,
            patch![cwd: wt2.to_string_lossy().to_string(), branch: b2.as_str()],
        )
        .unwrap();
    let s2 = k.session(&open, "ended");
    k.rt.st().node_made.insert(s2.clone());
    assert!(k.core.tidy_branch_now(&open).unwrap());
    assert!(k.rt.st().tidies.contains(&(s2.clone(), true)));
    g(&r, &["worktree", "remove", &wt2.to_string_lossy()]);
    k.core.workspace_tidied(&open, true, None).unwrap();
    let tl = k.timeline_texts(&open);
    assert!(
        tl.iter()
            .any(|t| t.contains(&format!("删除了工作区 {}", wt2.display()))
                && t.contains(&format!("未合并分支 {b2} 已保留"))),
        "{tl:?}"
    );
    // a refused or failed tidy is displayed on the item (never swallowed) and deduplicated
    k.core
        .workspace_tidied(
            &done,
            false,
            Some("worktree contains modified or untracked files"),
        )
        .unwrap();
    k.core
        .workspace_tidied(
            &done,
            false,
            Some("worktree contains modified or untracked files"),
        )
        .unwrap();
    let failed_notes: Vec<_> = k
        .timeline_texts(&done)
        .into_iter()
        .filter(|t| t.contains("工作区清理失败") && t.contains("modified or untracked"))
        .collect();
    assert_eq!(failed_notes.len(), 1, "{failed_notes:?}");
}

#[test]
fn a_busy_session_keeps_the_worktree_and_nothing_is_asked() {
    let k = kit(true);
    let (r, p) = project(&k);
    let done = k.item("done", "收尾", Some(&p));
    let (branch, wt) = branch_with(&r, &k.core.config().worktrees, &done, "x.txt", "x\n");
    k.db()
        .item_patch(
            &done,
            patch![cwd: wt.to_string_lossy().to_string(), branch: branch.as_str()],
        )
        .unwrap();
    g(&r, &["merge", "-q", "--ff-only", &branch]);
    let s = k.session(&done, "running");
    k.rt.st().node_made.insert(s.clone());
    k.rt.st().turning.insert(s);
    assert!(!k.core.tidy_branch_now(&done).unwrap());
    assert!(k.rt.st().tidies.is_empty());
    assert!(wt.exists());
}

#[test]
fn a_workspace_binding_conflict_retires_the_session_before_continue() {
    let k = kit(true);
    let (_, p) = project(&k);
    let i = create(&k, &p);
    let old = k.db().sessions_of_item(&i.id).unwrap().pop().unwrap();
    k.core
        .workspace_binding_failed(&old.id, "workspace changed; continue in a new session")
        .unwrap();
    assert_eq!(k.db().session(&old.id).unwrap().unwrap().status, "ended");
    let d = k
        .db()
        .decisions_of_item(&i.id)
        .unwrap()
        .into_iter()
        .find(|d| d.kind == "fail" && d.status == steve_types::DecisionStatus::Open)
        .unwrap();
    k.core.resolve(&d.id, "continue", "", "me").unwrap();
    let sessions = k.db().sessions_of_item(&i.id).unwrap();
    assert_eq!(sessions.len(), 2);
    assert_ne!(sessions.last().unwrap().id, old.id);
    k.core
        .workspace_binding_failed(&old.id, "late conflict")
        .unwrap();
    assert!(!k.open_kinds(&i.id).contains(&"fail".into()));
}

#[test]
fn a_worktree_in_a_unicode_directory_keeps_its_own_branch() {
    let k = kit(true);
    let (r, p) = project(&k);
    let i = create(&k, &p);
    let target = k.home().join("workspaces with spaces/任务").join(&i.id);
    let branch = i.branch.clone().unwrap();
    node_makes(&r, &target, &branch);
    assert_eq!(crate::worktrees::worktree_branch(&i), branch);
}

fn attach_merged_worktree(
    k: &Kit,
    r: &Path,
    project_id: &str,
    item_id: &str,
    file: &str,
) -> (String, PathBuf) {
    let (branch, wt) = branch_with(r, &k.core.config().worktrees, item_id, file, "ok\n");
    g(r, &["merge", "-q", "--ff-only", &branch]);
    k.db()
        .item_patch(
            item_id,
            patch![
                project_id: project_id,
                cwd: wt.to_string_lossy().to_string(),
                branch: branch.as_str()
            ],
        )
        .unwrap();
    (branch, wt)
}

#[test]
fn every_close_path_stops_sessions_and_cleans_worktree_and_merged_branch() {
    let k = Kit::new();
    let (r, p) = project(&k);

    // 1. Owner finish (with an active idle session whose release starts pending)
    let owner_id = k.item("run", "执行", Some(&p));
    let (owner_br, owner_wt) = attach_merged_worktree(&k, &r, &p, &owner_id, "owner.txt");
    let owner_sess = k.session(&owner_id, "idle");
    k.rt.st().release_answers.insert(
        owner_sess.clone(),
        crate::Released::Pending("op_rel_owner".into()),
    );
    k.finish(&owner_id).unwrap();
    assert_eq!(k.phase(&owner_id), "closed");
    assert_eq!(
        k.pump_outbox().retried,
        1,
        "waits until session is released"
    );
    assert!(owner_wt.exists());
    assert!(k.rt.st().released.contains(&owner_sess));
    k.rt.st().release_answers.remove(&owner_sess);
    assert!(k.pump_outbox_at(steve_store::now() + 60_000).done >= 1);
    assert!(!owner_wt.exists(), "owner finish cleaned worktree");
    assert!(g(&r, &["branch", "--list", &owner_br]).is_empty());

    // 2. Cancel / Drop
    let drop_id = k.item("run", "执行", Some(&p));
    let (drop_br, drop_wt) = attach_merged_worktree(&k, &r, &p, &drop_id, "drop.txt");
    let drop_sess = k.session(&drop_id, "idle");
    k.core
        .item_action(&drop_id, crate::ItemAction::Drop, "me")
        .unwrap();
    assert_eq!(k.phase(&drop_id), "closed");
    assert!(k.pump_outbox().done >= 1);
    assert!(!drop_wt.exists(), "drop cleaned worktree");
    assert!(g(&r, &["branch", "--list", &drop_br]).is_empty());
    assert!(k.rt.st().released.contains(&drop_sess));

    // 3. Fail
    let fail_id = k.item("run", "执行", Some(&p));
    let (fail_br, fail_wt) = attach_merged_worktree(&k, &r, &p, &fail_id, "fail.txt");
    let _fail_sess = k.session(&fail_id, "idle");
    let expected = k.db().item(&fail_id).unwrap().unwrap().cas_revision;
    k.core
        .lifecycle_command(
            &fail_id,
            "fail",
            1,
            expected,
            Some("out of scope"),
            None,
            None,
            "me",
        )
        .unwrap();
    assert_eq!(k.phase(&fail_id), "closed");
    assert!(k.pump_outbox().done >= 1);
    assert!(!fail_wt.exists(), "fail cleaned worktree");
    assert!(g(&r, &["branch", "--list", &fail_br]).is_empty());

    // 4. Automatic completion
    let auto_id = k.item("run", "执行", Some(&p));
    let (auto_br, auto_wt) = attach_merged_worktree(&k, &r, &p, &auto_id, "auto.txt");
    let auto_sess = k.session(&auto_id, "idle");
    k.core
        .tx()
        .request_delivery_close(
            &auto_id,
            "steve",
            crate::cycle::ClosePolicy::Automatic,
            true,
            "automatic",
            None,
            vec![],
        )
        .unwrap();
    assert_eq!(k.phase(&auto_id), "closed");
    assert!(k.pump_outbox().done >= 1);
    assert!(!auto_wt.exists(), "automatic completion cleaned worktree");
    assert!(g(&r, &["branch", "--list", &auto_br]).is_empty());
    assert!(k.rt.st().released.contains(&auto_sess));
}

#[test]
fn closed_item_removes_clean_worktree_and_preserves_and_marks_unmerged_branch() {
    let k = Kit::new();
    let (r, p) = project(&k);
    let id = k.item("run", "执行", Some(&p));
    let (branch, wt) = branch_with(
        &r,
        &k.core.config().worktrees,
        &id,
        "unmerged.txt",
        "work\n",
    );
    let sha = g(
        &r,
        &["rev-parse", "--short", &format!("refs/heads/{branch}")],
    );
    k.db()
        .item_patch(
            &id,
            patch![cwd: wt.to_string_lossy().to_string(), branch: branch.as_str()],
        )
        .unwrap();
    k.finish(&id).unwrap();
    assert!(k.pump_outbox().done >= 1);
    assert!(!wt.exists(), "clean worktree is removed even when unmerged");
    assert_eq!(
        g(
            &r,
            &["rev-parse", "--short", &format!("refs/heads/{branch}")]
        ),
        sha,
        "unmerged branch stays intact"
    );
    let tl = k.timeline_texts(&id);
    assert!(
        tl.iter()
            .any(|t| t.contains("未合并分支") && t.contains(&branch) && t.contains(&sha)),
        "preserved unmerged branch must be noted on item: {tl:?}"
    );
    // Reopening via a new cycle keeps the preserved branch and worktree path for the Node to
    // recreate when the session opens (core never spawns local git).
    let rev = k.db().item(&id).unwrap().unwrap().cas_revision;
    k.core
        .lifecycle_command(&id, "new_cycle", 1, rev, None, Some("继续"), None, "me")
        .unwrap();
    let reopened = k.db().item(&id).unwrap().unwrap();
    assert_eq!(reopened.phase.as_str(), "active");
    assert_eq!(reopened.branch.as_deref(), Some(branch.as_str()));
    assert_eq!(reopened.cwd.as_deref(), Some(wt.to_string_lossy().as_ref()));
}

#[test]
fn worktree_cleanup_failure_is_displayed_on_item_and_not_swallowed() {
    let k = Kit::new();
    let (r, p) = project(&k);
    let id = k.item("run", "执行", Some(&p));
    let (branch, wt) = branch_with(&r, &k.core.config().worktrees, &id, "dirty.txt", "a\n");
    std::fs::write(wt.join("uncommitted.txt"), "keep me").unwrap();
    k.db()
        .item_patch(
            &id,
            patch![cwd: wt.to_string_lossy().to_string(), branch: branch.as_str()],
        )
        .unwrap();
    k.finish(&id).unwrap();
    assert!(k.pump_outbox().done >= 1);
    assert!(wt.join("uncommitted.txt").exists(), "dirty worktree stays");
    let tl = k.timeline_texts(&id);
    assert!(
        tl.iter().any(|t| t.contains("工作区清理失败")),
        "cleanup failure must be shown on item: {tl:?}"
    );
    // Running tidy again does not spam duplicate identical failure lines.
    assert!(k.core.tidy_branch_now(&id).unwrap());
    let fail_count = k
        .timeline_texts(&id)
        .iter()
        .filter(|t| t.contains("工作区清理失败"))
        .count();
    assert_eq!(fail_count, 1);
}

#[test]
fn backfill_closed_worktrees_cleans_leftovers_enqueues_busy_and_is_idempotent() {
    let k = Kit::new();
    let (r, p) = project(&k);

    // 1. Closed + merged leftover
    let merged = k.item("done", "收尾", Some(&p));
    let (m_br, m_wt) = attach_merged_worktree(&k, &r, &p, &merged, "m.txt");

    // 2. Closed (dropped) + unmerged leftover
    let unmerged = k.item("drop", "收尾", Some(&p));
    let (u_br, u_wt) = branch_with(&r, &k.core.config().worktrees, &unmerged, "u.txt", "u\n");
    k.db()
        .item_patch(
            &unmerged,
            patch![cwd: u_wt.to_string_lossy().to_string(), branch: u_br.as_str()],
        )
        .unwrap();

    // 3. Closed + dirty leftover
    let dirty = k.item("done", "收尾", Some(&p));
    let (d_br, d_wt) = branch_with(&r, &k.core.config().worktrees, &dirty, "d.txt", "d\n");
    std::fs::write(d_wt.join("scratch.tmp"), "uncommitted").unwrap();
    k.db()
        .item_patch(
            &dirty,
            patch![cwd: d_wt.to_string_lossy().to_string(), branch: d_br.as_str()],
        )
        .unwrap();

    // 4. Closed + pending-release session (must be enqueued to WorkTidy outbox)
    let pending = k.item("done", "收尾", Some(&p));
    let (p_br, p_wt) = attach_merged_worktree(&k, &r, &p, &pending, "p.txt");
    let p_sess = k.session(&pending, "idle");
    k.rt.st()
        .release_answers
        .insert(p_sess.clone(), crate::Released::Pending("op_rel_bf".into()));

    // 5. Open item must NOT be touched by backfill
    let open = k.item("run", "执行", Some(&p));
    let (_, open_wt) = branch_with(&r, &k.core.config().worktrees, &open, "open.txt", "open\n");
    k.db()
        .item_patch(&open, patch![cwd: open_wt.to_string_lossy().to_string()])
        .unwrap();

    let first = k.core.backfill_closed_worktrees().unwrap();
    assert!(!first.skipped);
    assert_eq!(first.scanned, 4, "{first:?}");
    assert_eq!(first.cleaned, 2, "{first:?}");
    assert_eq!(first.enqueued, 1, "{first:?}");
    assert_eq!(first.failed, 1, "{first:?}");

    assert!(!m_wt.exists());
    assert!(g(&r, &["branch", "--list", &m_br]).is_empty());
    assert!(!u_wt.exists());
    g(&r, &["rev-parse", "--verify", &u_br]);
    assert!(
        k.timeline_texts(&unmerged)
            .iter()
            .any(|t| t.contains("未合并分支") && t.contains(&u_br))
    );
    assert!(d_wt.exists());
    assert!(
        k.timeline_texts(&dirty)
            .iter()
            .any(|t| t.contains("工作区清理失败"))
    );
    assert!(open_wt.exists());
    assert!(p_wt.exists());

    // Once the pending session releases, WorkTidy completes the enqueued backfill item.
    k.rt.st().release_answers.remove(&p_sess);
    assert!(k.pump_outbox().done >= 1);
    assert!(!p_wt.exists());
    assert!(g(&r, &["branch", "--list", &p_br]).is_empty());

    // Second invocation is a strict no-op (does not rescan even if a new closed leftover is seeded).
    let later = k.item("done", "收尾", Some(&p));
    let (_, later_wt) = attach_merged_worktree(&k, &r, &p, &later, "later.txt");
    let second = k.core.backfill_closed_worktrees().unwrap();
    assert!(second.skipped, "marker makes backfill strictly one-time");
    assert_eq!(second.scanned, 0);
    assert!(later_wt.exists(), "no rescan occurred on second boot");
}

#[test]
fn worktree_cleanup_timeline_deduplicates_across_locales_and_renders_per_request_language() {
    let k = kit(true);
    let (_, p) = project(&k);
    let item = k.item("done", "收尾", Some(&p));
    let wt = k.core.config().worktrees.join(&item);
    k.db()
        .item_patch(&item, patch![cwd: wt.to_string_lossy().to_string()])
        .unwrap();

    steve_i18n::with(steve_i18n::ZH_CN, || {
        k.core
            .workspace_tidied(&item, false, Some("worktree locked"))
            .unwrap();
    });
    steve_i18n::with(steve_i18n::EN, || {
        k.core
            .workspace_tidied(&item, false, Some("worktree locked"))
            .unwrap();
    });

    let rows = k.db().timeline(&item).unwrap();
    let failed: Vec<_> = rows
        .iter()
        .filter(|e| e.code.as_deref() == Some("core.worktree.cleanup_failed"))
        .collect();
    assert_eq!(failed.len(), 1, "{rows:?}");
    let row = failed[0];
    assert!(row.text.contains("工作区清理失败"), "{}", row.text);
    let params = row.params.as_ref().unwrap();
    assert_eq!(params["cwd"], wt.to_string_lossy().as_ref());
    assert_eq!(params["error"], "worktree locked");

    let zh = steve_i18n::with(steve_i18n::ZH_CN, || {
        crate::render_worktree_timeline("core.worktree.cleanup_failed", params).unwrap()
    });
    let en = steve_i18n::with(steve_i18n::EN, || {
        crate::render_worktree_timeline("core.worktree.cleanup_failed", params).unwrap()
    });
    assert!(zh.contains("工作区清理失败"), "{zh}");
    assert!(zh.contains("worktree locked"), "{zh}");
    assert!(en.contains("Workspace cleanup failed"), "{en}");
    assert!(en.contains("worktree locked"), "{en}");
}

struct PauseGate {
    entered: tokio::sync::watch::Sender<u64>,
    released: tokio::sync::watch::Sender<u64>,
}

struct PauseWatch {
    rx: tokio::sync::watch::Receiver<u64>,
    seen: u64,
}

impl PauseWatch {
    async fn wait_or_early_exit<T: std::fmt::Debug>(
        mut self,
        task: &mut tokio::task::JoinHandle<T>,
        label: &str,
    ) {
        tokio::select! {
            biased;
            res = self.rx.wait_for(|&n| n > self.seen) => {
                res.expect("pause gate watch channel stays open");
            }
            early = task => {
                panic!("{label}: task completed before entering pause gate: {early:?}");
            }
        }
    }
}

impl PauseGate {
    fn new() -> Self {
        let (entered, _) = tokio::sync::watch::channel(0);
        let (released, _) = tokio::sync::watch::channel(0);
        Self { entered, released }
    }

    fn watch(&self) -> PauseWatch {
        let rx = self.entered.subscribe();
        let seen = *rx.borrow();
        PauseWatch { rx, seen }
    }

    async fn pause(&self) {
        let mut release_rx = self.released.subscribe();
        let released_before = *release_rx.borrow();
        self.entered.send_modify(|n| *n += 1);
        let _ = release_rx.wait_for(|&n| n > released_before).await;
    }

    fn release(&self) {
        self.released.send_modify(|n| *n += 1);
    }
}

struct HangingHousekeeping {
    inspect: PauseGate,
    reclaim: PauseGate,
    inspect_calls: std::sync::atomic::AtomicUsize,
    reclaim_calls: std::sync::atomic::AtomicUsize,
}

impl HangingHousekeeping {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            inspect: PauseGate::new(),
            reclaim: PauseGate::new(),
            inspect_calls: std::sync::atomic::AtomicUsize::new(0),
            reclaim_calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

#[async_trait::async_trait]
impl crate::workspace::NodeHousekeeping for HangingHousekeeping {
    async fn disk_inspect(
        &self,
        _req: steve_node_api::DiskInspectRequest,
    ) -> steve_node_api::ApiResult<steve_node_api::DiskInspectResponse> {
        self.inspect_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inspect.pause().await;
        Ok(steve_node_api::DiskInspectResponse {
            free: None,
            total: None,
            git: None,
            trash: 0,
            entries: vec![],
            scratch: vec![],
            orphans: vec![],
            volume_id: None,
            mount_point: None,
            volume_name: None,
            volumes: vec![],
        })
    }

    async fn disk_reclaim(
        &self,
        _req: steve_node_api::DiskReclaimRequest,
    ) -> steve_node_api::ApiResult<steve_node_api::DiskReclaimResponse> {
        self.reclaim_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.reclaim.pause().await;
        Ok(steve_node_api::DiskReclaimResponse {
            free_before: None,
            free_after: None,
            freed: vec![],
            removed: vec![],
            kept: vec![],
            deleted_branches: vec![],
            kept_branches: vec![],
            branch_delete_failed: vec![],
            absent_deleted_branches: vec![],
            absent_branch_delete_failed: vec![],
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_tidy_branch_reclaim_does_not_hold_core_lock_and_times_out() {
    use std::time::{Duration, Instant};

    let hk = HangingHousekeeping::new();
    let k = Kit::with_housekeeping(hk.clone(), |_| {});
    let timeout = Duration::from_millis(200);
    k.core.set_rpc_timeouts(timeout, timeout, timeout);

    let (_, p) = project(&k);
    let done = k.item("done", "收尾", Some(&p));
    let wt = k.core.config().worktrees.join(&done);
    k.db()
        .item_patch(
            &done,
            patch![cwd: wt.to_string_lossy().to_string(), branch: "steve/done"],
        )
        .unwrap();

    let entered = hk.reclaim.watch();
    let core = k.core.clone();
    let done_id = done.clone();
    let started = Instant::now();
    let mut task = tokio::spawn(async move { core.tidy_branch_outcome_async(&done_id).await });

    entered
        .wait_or_early_exit(&mut task, "tidy_branch_outcome_async entered disk_reclaim")
        .await;

    // Core::lock must remain immediately acquirable while disk_reclaim is hung on the Node.
    let lock_start = Instant::now();
    let item = {
        let tx = k.core.tx();
        tx.db().item(&done).unwrap()
    };
    assert!(item.is_some());
    assert!(
        lock_start.elapsed() < Duration::from_millis(100),
        "Core::lock stalled for {:?} during hung disk_reclaim",
        lock_start.elapsed()
    );

    // Without releasing the hung Node RPC, tidy_branch_outcome_async must time out cleanly.
    let err = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("tidy_branch_outcome_async must not hang past timeout")
        .expect("task did not panic")
        .expect_err("hung disk_reclaim must surface timeout error");
    assert!(
        matches!(err, crate::error::CoreError::NoNodeAvailable(_)),
        "expected NoNodeAvailable on timeout, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "timeout took {:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_tidy_branch_backend_inspect_and_workspace_tidied_do_not_hold_core_lock() {
    use std::time::{Duration, Instant};

    let hk = HangingHousekeeping::new();
    let k = Kit::with_housekeeping(hk.clone(), |_| {});
    {
        let mut st = k.rt.st();
        st.makes_worktrees = true;
        st.binds_worktrees = true;
    }
    k.core.set_rpc_timeouts(
        Duration::from_millis(250),
        Duration::from_millis(250),
        Duration::from_millis(250),
    );

    let (_, p) = project(&k);
    let done = k.item("done", "收尾", Some(&p));
    let wt = k.core.config().worktrees.join(&done);
    k.db()
        .item_patch(
            &done,
            patch![cwd: wt.to_string_lossy().to_string(), branch: "steve/backend"],
        )
        .unwrap();
    let s = k.session(&done, "ended");
    k.rt.st().node_made.insert(s.clone());

    // 1. tidy_branch_outcome_async (backend-owned path): inspect_branch runs off Core::lock, and
    //    re-validation after re-acquiring Core::lock aborts dispatch if the session becomes busy.
    let entered = hk.inspect.watch();
    let core = k.core.clone();
    let done_id = done.clone();
    let mut tidy_task = tokio::spawn(async move { core.tidy_branch_outcome_async(&done_id).await });
    entered
        .wait_or_early_exit(&mut tidy_task, "tidy_branch entered inspect_branch")
        .await;

    let lock_start = Instant::now();
    {
        let tx = k.core.tx();
        assert!(tx.db().item(&done).unwrap().is_some());
    }
    assert!(
        lock_start.elapsed() < Duration::from_millis(100),
        "Core::lock stalled during hung backend inspect_branch"
    );
    // Mark session busy while inspect_branch is in flight, then release inspect_branch.
    k.rt.st().turning.insert(s.clone());
    hk.inspect.release();

    let outcome = tokio::time::timeout(Duration::from_secs(2), tidy_task)
        .await
        .expect("tidy task finished")
        .expect("tidy task ok")
        .expect("tidy result ok");
    assert_eq!(
        outcome,
        crate::worktrees::TidyOutcome::Busy,
        "re-validation under Core::lock must abort backend dispatch when session became busy"
    );
    assert!(
        k.rt.st().tidies.is_empty(),
        "must not dispatch tidy after session became busy"
    );

    // 2. workspace_tidied_async: inspect_branch runs off Core::lock and times out gracefully.
    let entered = hk.inspect.watch();
    let core = k.core.clone();
    let done_id = done.clone();
    let mut tidied_task =
        tokio::spawn(async move { core.workspace_tidied_async(&done_id, true, None).await });
    entered
        .wait_or_early_exit(&mut tidied_task, "workspace_tidied entered inspect_branch")
        .await;

    let lock_start = Instant::now();
    {
        let tx = k.core.tx();
        assert!(tx.db().item(&done).unwrap().is_some());
    }
    assert!(
        lock_start.elapsed() < Duration::from_millis(100),
        "Core::lock stalled during hung workspace_tidied inspect_branch"
    );

    // Do not release inspect_branch: it must time out cleanly and record fallback timeline note.
    tokio::time::timeout(Duration::from_secs(2), tidied_task)
        .await
        .expect("workspace_tidied must not hang past timeout")
        .expect("task ok")
        .expect("workspace_tidied records unavailable branch status on timeout");
    let rows = k.db().timeline(&done).unwrap();
    assert!(
        rows.iter()
            .any(|e| e.code.as_deref() == Some("core.worktree.removed_unmerged_no_sha")),
        "expected fallback unmerged_no_sha note after inspect_branch timeout, got {rows:?}"
    );
}

struct RecordingHousekeeping {
    inspect: PauseGate,
    reclaim: PauseGate,
    pause_inspect: std::sync::atomic::AtomicBool,
    pause_reclaim: std::sync::atomic::AtomicBool,
    inspect_merged: std::sync::atomic::AtomicBool,
    reclaim_requests: std::sync::Mutex<Vec<steve_node_api::DiskReclaimRequest>>,
    reclaim_response: std::sync::Mutex<Option<steve_node_api::DiskReclaimResponse>>,
}

impl RecordingHousekeeping {
    fn new(pause_inspect: bool, pause_reclaim: bool, inspect_merged: bool) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            inspect: PauseGate::new(),
            reclaim: PauseGate::new(),
            pause_inspect: std::sync::atomic::AtomicBool::new(pause_inspect),
            pause_reclaim: std::sync::atomic::AtomicBool::new(pause_reclaim),
            inspect_merged: std::sync::atomic::AtomicBool::new(inspect_merged),
            reclaim_requests: std::sync::Mutex::new(Vec::new()),
            reclaim_response: std::sync::Mutex::new(None),
        })
    }
}

#[async_trait::async_trait]
impl crate::workspace::NodeHousekeeping for RecordingHousekeeping {
    async fn disk_inspect(
        &self,
        req: steve_node_api::DiskInspectRequest,
    ) -> steve_node_api::ApiResult<steve_node_api::DiskInspectResponse> {
        if self.pause_inspect.load(std::sync::atomic::Ordering::SeqCst) {
            self.inspect.pause().await;
        }
        let merged = self
            .inspect_merged
            .load(std::sync::atomic::Ordering::SeqCst);
        let entries = req
            .entries
            .into_iter()
            .map(|e| steve_node_api::DiskEntryMeasure {
                item: e.item,
                exists: true,
                bytes: 0,
                cache_bytes: 0,
                caches: vec![],
                in_use: Some(false),
                branch_merged: Some(merged),
                branch_head: if merged {
                    None
                } else {
                    Some("deadbeef".into())
                },
                ..Default::default()
            })
            .collect();
        Ok(steve_node_api::DiskInspectResponse {
            free: None,
            total: None,
            git: None,
            trash: 0,
            entries,
            scratch: vec![],
            orphans: vec![],
            volume_id: None,
            mount_point: None,
            volume_name: None,
            volumes: vec![],
        })
    }

    async fn disk_reclaim(
        &self,
        req: steve_node_api::DiskReclaimRequest,
    ) -> steve_node_api::ApiResult<steve_node_api::DiskReclaimResponse> {
        self.reclaim_requests.lock().unwrap().push(req);
        if self.pause_reclaim.load(std::sync::atomic::Ordering::SeqCst) {
            self.reclaim.pause().await;
        }
        let resp = self.reclaim_response.lock().unwrap().clone().unwrap_or(
            steve_node_api::DiskReclaimResponse {
                free_before: None,
                free_after: None,
                freed: vec![],
                removed: vec![],
                kept: vec![],
                deleted_branches: vec![],
                kept_branches: vec![],
                branch_delete_failed: vec![],
                absent_deleted_branches: vec![],
                absent_branch_delete_failed: vec![],
            },
        );
        Ok(resp)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reclaim_revalidates_before_disk_reclaim_dropping_reopened_and_busy_items() {
    use std::time::Duration;

    let hk = RecordingHousekeeping::new(true, false, true);
    let k = Kit::with_housekeeping(hk.clone(), |c| {
        c.disk = DiskPolicy {
            low: 1 << 30,
            floor: 1 << 20,
            idle_ms: 0,
            alert_bytes: Some(0),
            item_warn_bytes: u64::MAX,
        };
    });
    {
        let mut st = k.rt.st();
        st.makes_worktrees = true;
        st.binds_worktrees = true;
    }

    let (_, p) = project(&k);

    // item_a: backend-owned closed worktree -> pauses reclaim in off-lock inspect_branch.
    let item_a = k.item("done", "收尾", Some(&p));
    let wt_a = k.core.config().worktrees.join(&item_a);
    k.db()
        .item_patch(
            &item_a,
            patch![cwd: wt_a.to_string_lossy().to_string(), branch: "steve/item-a"],
        )
        .unwrap();
    let s_a = k.session(&item_a, "ended");
    k.rt.st().node_made.insert(s_a);

    // item_b: non-backend closed worktree -> queued into closed_worktrees during Lock 1.
    let item_b = k.item("done", "收尾", Some(&p));
    let wt_b = k.core.config().worktrees.join(&item_b);
    k.db()
        .item_patch(
            &item_b,
            patch![cwd: wt_b.to_string_lossy().to_string(), branch: "steve/item-b"],
        )
        .unwrap();

    // item_idle: open idle worktree -> queued into idle_worktrees during Lock 1.
    let item_idle = k.item("run", "执行", Some(&p));
    let wt_idle = k.core.config().worktrees.join(&item_idle);
    k.db()
        .item_patch(
            &item_idle,
            patch![cwd: wt_idle.to_string_lossy().to_string(), branch: "steve/item-idle"],
        )
        .unwrap();
    let s_idle = k.session(&item_idle, "idle");

    let entered = hk.inspect.watch();
    let core = k.core.clone();
    let mut reclaim_task = tokio::spawn(async move { core.reclaim_workspaces_async().await });
    entered
        .wait_or_early_exit(
            &mut reclaim_task,
            "reclaim entered inspect_branch for item_a",
        )
        .await;

    // While reclaim is paused off lock:
    // 1. Reopen item_b into active cycle 2.
    let b_row = k.db().item(&item_b).unwrap().unwrap();
    let reopened = k
        .core
        .lifecycle_command(
            &item_b,
            "new_cycle",
            b_row.cycle,
            b_row.cas_revision,
            None,
            Some("reopen during reclaim"),
            None,
            "me",
        )
        .expect("reopen item_b");
    assert_eq!(reopened.cycle, 2);
    assert!(!reopened.is_closed());
    // 2. Mark item_idle's session busy.
    k.rt.st().turning.insert(s_idle);

    // Release inspect_branch and let reclaim finish.
    hk.inspect.release();
    tokio::time::timeout(Duration::from_secs(2), reclaim_task)
        .await
        .expect("reclaim joined")
        .expect("task ok")
        .expect("reclaim ok");

    let reqs = hk.reclaim_requests.lock().unwrap();
    assert_eq!(reqs.len(), 1, "expected one disk_reclaim call");
    assert!(
        !reqs[0].closed_worktrees.iter().any(|t| t.item == item_b),
        "reopened active item_b must NEVER be sent in closed_worktrees: {:?}",
        reqs[0].closed_worktrees
    );
    assert!(
        !reqs[0].idle_worktrees.iter().any(|t| t.item == item_idle),
        "now-busy item_idle must NEVER be sent in idle_worktrees: {:?}",
        reqs[0].idle_worktrees
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tidy_branch_and_reclaim_abort_backend_dispatch_when_branch_cwd_or_repo_changes() {
    use std::time::Duration;

    // 1. tidy_branch_outcome_async: branch changes from merged -> unmerged while off lock.
    let hk = RecordingHousekeeping::new(true, false, true);
    let k = Kit::with_housekeeping(hk.clone(), |_| {});
    {
        let mut st = k.rt.st();
        st.makes_worktrees = true;
        st.binds_worktrees = true;
    }
    let (_, p) = project(&k);
    let item_c = k.item("done", "收尾", Some(&p));
    let wt_c = k.core.config().worktrees.join(&item_c);
    k.db()
        .item_patch(
            &item_c,
            patch![cwd: wt_c.to_string_lossy().to_string(), branch: "steve/merged"],
        )
        .unwrap();
    let s_c = k.session(&item_c, "ended");
    k.rt.st().node_made.insert(s_c);

    let entered = hk.inspect.watch();
    let core = k.core.clone();
    let item_c_id = item_c.clone();
    let mut tidy_task =
        tokio::spawn(async move { core.tidy_branch_outcome_async(&item_c_id).await });
    entered
        .wait_or_early_exit(&mut tidy_task, "tidy_branch entered inspect_branch")
        .await;

    // Mutate branch to unmerged while inspect_branch (which will return merged=true) is in flight.
    k.db()
        .item_patch(&item_c, patch![branch: "steve/unmerged"])
        .unwrap();
    hk.inspect.release();

    let outcome = tokio::time::timeout(Duration::from_secs(2), tidy_task)
        .await
        .expect("tidy task joined")
        .expect("task ok")
        .expect("tidy ok");
    assert_eq!(
        outcome,
        crate::worktrees::TidyOutcome::Noop,
        "stale branch identity must abort tidy_branch cleanly as Noop"
    );
    assert!(
        k.rt.st().tidies.is_empty(),
        "must NEVER dispatch keep_branch=false after branch changed: {:?}",
        k.rt.st().tidies
    );
    assert!(
        hk.reclaim_requests.lock().unwrap().is_empty(),
        "must NOT fall through to disk_reclaim with stale plan"
    );

    // 2. reclaim_workspaces_async: repo changes while backend candidate is in inspect_branch.
    let p2 = k
        .db()
        .project_create(
            WS,
            "G2",
            "",
            &k.home().join("repo-alt").to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap()
        .id;
    let entered = hk.inspect.watch();
    let core = k.core.clone();
    let mut reclaim_task = tokio::spawn(async move { core.reclaim_workspaces_async().await });
    entered
        .wait_or_early_exit(&mut reclaim_task, "reclaim entered inspect_branch")
        .await;

    // Change project binding (repo path) while inspect_branch is paused.
    k.db()
        .item_patch(&item_c, patch![project_id: p2.as_str()])
        .unwrap();
    hk.inspect.release();

    tokio::time::timeout(Duration::from_secs(2), reclaim_task)
        .await
        .expect("reclaim joined")
        .expect("task ok")
        .expect("reclaim ok");
    assert!(
        k.rt.st().tidies.is_empty(),
        "must NOT dispatch tidy after repo changed"
    );
    let reqs = hk.reclaim_requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert!(
        !reqs[0].closed_worktrees.iter().any(|t| t.item == item_c),
        "changed backend candidate must NOT fall back into closed_worktrees"
    );
    drop(reqs);

    // 3. tidy_branch_outcome_async: cwd changes while backend candidate is in inspect_branch.
    let entered = hk.inspect.watch();
    let core = k.core.clone();
    let item_c_id = item_c.clone();
    let mut tidy_task =
        tokio::spawn(async move { core.tidy_branch_outcome_async(&item_c_id).await });
    entered
        .wait_or_early_exit(
            &mut tidy_task,
            "tidy_branch entered inspect_branch for cwd test",
        )
        .await;

    let alt_wt = k.core.config().worktrees.join(format!("{item_c}-alt"));
    k.db()
        .item_patch(&item_c, patch![cwd: alt_wt.to_string_lossy().to_string()])
        .unwrap();
    hk.inspect.release();

    let outcome = tokio::time::timeout(Duration::from_secs(2), tidy_task)
        .await
        .expect("tidy_branch cwd task joined")
        .expect("task ok")
        .expect("tidy ok");
    assert_eq!(
        outcome,
        crate::worktrees::TidyOutcome::Noop,
        "stale cwd identity must abort tidy_branch cleanly as Noop"
    );
    assert!(
        k.rt.st().tidies.is_empty(),
        "must NOT dispatch tidy after cwd changed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_tidied_and_reclaim_ignore_stale_cycle_notes_after_reopen() {
    use std::time::Duration;

    // 1. workspace_tidied_async: item reopened to cycle 2 while inspect_branch is paused.
    let hk = RecordingHousekeeping::new(true, true, true);
    let k = Kit::with_housekeeping(hk.clone(), |_| {});
    let (_, p) = project(&k);

    let item_d = k.item("done", "收尾", Some(&p));
    let wt_d = k.core.config().worktrees.join(&item_d);
    k.db()
        .item_patch(
            &item_d,
            patch![cwd: wt_d.to_string_lossy().to_string(), branch: "steve/item-d"],
        )
        .unwrap();

    let entered = hk.inspect.watch();
    let core = k.core.clone();
    let item_d_id = item_d.clone();
    let mut tidied_task =
        tokio::spawn(async move { core.workspace_tidied_async(&item_d_id, true, None).await });
    entered
        .wait_or_early_exit(&mut tidied_task, "workspace_tidied entered inspect_branch")
        .await;

    let d_row = k.db().item(&item_d).unwrap().unwrap();
    let d_reopened = k
        .core
        .lifecycle_command(
            &item_d,
            "new_cycle",
            d_row.cycle,
            d_row.cas_revision,
            None,
            Some("reopen during workspace_tidied"),
            None,
            "me",
        )
        .expect("reopen item_d");
    assert_eq!(d_reopened.cycle, 2);

    hk.inspect.release();
    tokio::time::timeout(Duration::from_secs(2), tidied_task)
        .await
        .expect("workspace_tidied joined")
        .expect("task ok")
        .expect("workspace_tidied ok");

    let tl_d = k.db().timeline(&item_d).unwrap();
    assert!(
        !tl_d.iter().any(|e| e
            .code
            .as_deref()
            .is_some_and(|c| c.starts_with("core.worktree."))),
        "stale cycle-1 workspace_tidied must not pollute cycle-2 timeline: {tl_d:?}"
    );

    // 2. tidy_branch_outcome_async: item reopened to cycle 2 while disk_reclaim is paused.
    let item_e = k.item("done", "收尾", Some(&p));
    let wt_e = k.core.config().worktrees.join(&item_e);
    k.db()
        .item_patch(
            &item_e,
            patch![cwd: wt_e.to_string_lossy().to_string(), branch: "steve/item-e"],
        )
        .unwrap();
    *hk.reclaim_response.lock().unwrap() = Some(steve_node_api::DiskReclaimResponse {
        free_before: None,
        free_after: None,
        freed: vec![steve_node_api::DiskFreed {
            item: item_e.clone(),
            caches: vec!["target".into()],
            bytes: 1024,
        }],
        removed: vec![item_e.clone()],
        kept: vec![],
        deleted_branches: vec![(item_e.clone(), "steve/item-e".into())],
        kept_branches: vec![],
        branch_delete_failed: vec![],
        absent_deleted_branches: vec![],
        absent_branch_delete_failed: vec![],
    });

    let entered = hk.reclaim.watch();
    let core = k.core.clone();
    let item_e_id = item_e.clone();
    let mut tidy_task =
        tokio::spawn(async move { core.tidy_branch_outcome_async(&item_e_id).await });
    entered
        .wait_or_early_exit(&mut tidy_task, "tidy_branch entered disk_reclaim")
        .await;

    let e_row = k.db().item(&item_e).unwrap().unwrap();
    let e_reopened = k
        .core
        .lifecycle_command(
            &item_e,
            "new_cycle",
            e_row.cycle,
            e_row.cas_revision,
            None,
            Some("reopen during disk_reclaim"),
            None,
            "me",
        )
        .expect("reopen item_e");
    assert_eq!(e_reopened.cycle, 2);

    hk.reclaim.release();
    tokio::time::timeout(Duration::from_secs(2), tidy_task)
        .await
        .expect("tidy_branch joined")
        .expect("task ok")
        .expect("tidy_branch ok");

    let tl_e = k.db().timeline(&item_e).unwrap();
    assert!(
        !tl_e.iter().any(|e| e
            .code
            .as_deref()
            .is_some_and(|c| c.starts_with("core.worktree."))),
        "stale cycle-1 tidy_branch reclaim must not pollute cycle-2 timeline: {tl_e:?}"
    );
    assert!(
        !tl_e.iter().any(|e| e.text.contains("回收了可重建的缓存")),
        "stale cycle-1 cache freed note must not pollute cycle-2 timeline: {tl_e:?}"
    );

    // 3. reclaim_workspaces_async: item reopened to cycle 2 while final disk_reclaim is paused.
    let item_f = k.item("done", "收尾", Some(&p));
    let wt_f = k.core.config().worktrees.join(&item_f);
    k.db()
        .item_patch(
            &item_f,
            patch![cwd: wt_f.to_string_lossy().to_string(), branch: "steve/item-f"],
        )
        .unwrap();
    *hk.reclaim_response.lock().unwrap() = Some(steve_node_api::DiskReclaimResponse {
        free_before: None,
        free_after: None,
        freed: vec![steve_node_api::DiskFreed {
            item: item_f.clone(),
            caches: vec!["target".into()],
            bytes: 2048,
        }],
        removed: vec![item_f.clone()],
        kept: vec![],
        deleted_branches: vec![(item_f.clone(), "steve/item-f".into())],
        kept_branches: vec![],
        branch_delete_failed: vec![],
        absent_deleted_branches: vec![],
        absent_branch_delete_failed: vec![],
    });

    let entered = hk.reclaim.watch();
    let core = k.core.clone();
    let mut reclaim_task = tokio::spawn(async move { core.reclaim_workspaces_async().await });
    entered
        .wait_or_early_exit(&mut reclaim_task, "reclaim_workspaces entered disk_reclaim")
        .await;

    let f_row = k.db().item(&item_f).unwrap().unwrap();
    let f_reopened = k
        .core
        .lifecycle_command(
            &item_f,
            "new_cycle",
            f_row.cycle,
            f_row.cas_revision,
            None,
            Some("reopen during reclaim_workspaces disk_reclaim"),
            None,
            "me",
        )
        .expect("reopen item_f");
    assert_eq!(f_reopened.cycle, 2);

    hk.reclaim.release();
    tokio::time::timeout(Duration::from_secs(2), reclaim_task)
        .await
        .expect("reclaim_workspaces joined")
        .expect("task ok")
        .expect("reclaim_workspaces ok");

    let tl_f = k.db().timeline(&item_f).unwrap();
    assert!(
        !tl_f.iter().any(|e| e
            .code
            .as_deref()
            .is_some_and(|c| c.starts_with("core.worktree."))),
        "stale cycle-1 reclaim_workspaces outcome must not pollute cycle-2 timeline: {tl_f:?}"
    );
    assert!(
        !tl_f.iter().any(|e| e.text.contains("回收了可重建的缓存")),
        "stale cycle-1 reclaim_workspaces cache note must not pollute cycle-2 timeline: {tl_f:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cycle_change_while_closed_aborts_stale_cleanup_and_skips_notes() {
    use std::time::Duration;

    fn advance_closed_cycle(k: &Kit, id: &str) {
        let row = k.db().item(id).unwrap().unwrap();
        assert!(row.is_closed(), "item {id} must start closed");
        let old_cwd = row.cwd.clone();
        let old_branch = row.branch.clone();
        let old_project_id = row.project_id.clone();
        let reopened = k
            .core
            .lifecycle_command(
                id,
                "new_cycle",
                row.cycle,
                row.cas_revision,
                None,
                None,
                None,
                "me",
            )
            .expect("new_cycle without goal");
        assert_eq!(reopened.cycle, row.cycle + 1);
        assert!(!reopened.is_closed());
        let closed2 = k
            .core
            .lifecycle_command(
                id,
                "cancel",
                reopened.cycle,
                reopened.cas_revision,
                Some("close cycle 2"),
                None,
                None,
                "me",
            )
            .expect("close cycle 2");
        assert!(closed2.is_closed());
        assert_eq!(closed2.cycle, row.cycle + 1);
        assert_eq!(closed2.cwd, old_cwd);
        assert_eq!(closed2.branch, old_branch);
        assert_eq!(closed2.project_id, old_project_id);
    }

    // 1. tidy_branch_outcome_async paused in inspect_branch: cycle 1 -> closed cycle 2 with identical cwd/repo/branch.
    {
        let hk = RecordingHousekeeping::new(true, false, true);
        let k = Kit::with_housekeeping(hk.clone(), |_| {});
        {
            let mut st = k.rt.st();
            st.makes_worktrees = true;
            st.binds_worktrees = true;
        }
        let (_, p) = project(&k);
        let item_c2 = k.item("done", "收尾", Some(&p));
        let wt_c2 = k.core.config().worktrees.join(&item_c2);
        k.db()
            .item_patch(
                &item_c2,
                patch![cwd: wt_c2.to_string_lossy().to_string(), branch: "steve/closed-cycle"],
            )
            .unwrap();
        let s_c2 = k.session(&item_c2, "ended");
        k.rt.st().node_made.insert(s_c2);

        let entered = hk.inspect.watch();
        let core = k.core.clone();
        let item_c2_id = item_c2.clone();
        let mut tidy_task =
            tokio::spawn(async move { core.tidy_branch_outcome_async(&item_c2_id).await });
        entered
            .wait_or_early_exit(&mut tidy_task, "tidy_branch entered inspect_branch")
            .await;

        advance_closed_cycle(&k, &item_c2);
        hk.inspect.release();

        let outcome = tokio::time::timeout(Duration::from_secs(2), tidy_task)
            .await
            .expect("tidy task joined")
            .expect("task ok")
            .expect("tidy ok");
        assert_eq!(outcome, crate::worktrees::TidyOutcome::Noop);
        assert!(k.rt.st().tidies.is_empty());
        assert!(hk.reclaim_requests.lock().unwrap().is_empty());
    }

    // 2. reclaim_workspaces_async paused in inspect_branch: non-backend item advances to closed cycle 2.
    {
        let hk = RecordingHousekeeping::new(true, false, true);
        let k = Kit::with_housekeeping(hk.clone(), |_| {});
        {
            let mut st = k.rt.st();
            st.makes_worktrees = true;
            st.binds_worktrees = true;
        }
        let (_, p) = project(&k);
        let item_x = k.item("done", "收尾", Some(&p));
        let wt_x = k.core.config().worktrees.join(&item_x);
        k.db()
            .item_patch(
                &item_x,
                patch![cwd: wt_x.to_string_lossy().to_string(), branch: "steve/closed-x"],
            )
            .unwrap();
        let s_x = k.session(&item_x, "ended");
        k.rt.st().node_made.insert(s_x);

        let item_y = k.item("done", "收尾", Some(&p));
        let wt_y = k.core.config().worktrees.join(&item_y);
        k.db()
            .item_patch(
                &item_y,
                patch![cwd: wt_y.to_string_lossy().to_string(), branch: "steve/closed-y"],
            )
            .unwrap();

        let entered = hk.inspect.watch();
        let core = k.core.clone();
        let mut reclaim_task = tokio::spawn(async move { core.reclaim_workspaces_async().await });
        entered
            .wait_or_early_exit(&mut reclaim_task, "reclaim entered inspect_branch")
            .await;

        advance_closed_cycle(&k, &item_y);
        hk.inspect.release();

        tokio::time::timeout(Duration::from_secs(2), reclaim_task)
            .await
            .expect("reclaim joined")
            .expect("task ok")
            .expect("reclaim ok");
        let reqs = hk.reclaim_requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(
            !reqs[0].closed_worktrees.iter().any(|t| t.item == item_y),
            "closed cycle-2 item_y must not enter disk_reclaim: {:?}",
            reqs[0].closed_worktrees
        );
    }

    // 3. workspace_tidied_async paused in inspect_branch: closed cycle 2 ignores stale cycle-1 notes.
    {
        let hk = RecordingHousekeeping::new(true, false, true);
        let k = Kit::with_housekeeping(hk.clone(), |_| {});
        let (_, p) = project(&k);
        let item_z = k.item("done", "收尾", Some(&p));
        let wt_z = k.core.config().worktrees.join(&item_z);
        k.db()
            .item_patch(
                &item_z,
                patch![cwd: wt_z.to_string_lossy().to_string(), branch: "steve/closed-z"],
            )
            .unwrap();

        let entered = hk.inspect.watch();
        let core = k.core.clone();
        let item_z_id = item_z.clone();
        let mut tidied_task =
            tokio::spawn(async move { core.workspace_tidied_async(&item_z_id, true, None).await });
        entered
            .wait_or_early_exit(&mut tidied_task, "workspace_tidied entered inspect_branch")
            .await;

        advance_closed_cycle(&k, &item_z);
        hk.inspect.release();

        tokio::time::timeout(Duration::from_secs(2), tidied_task)
            .await
            .expect("workspace_tidied joined")
            .expect("task ok")
            .expect("workspace_tidied ok");
        let tl = k.db().timeline(&item_z).unwrap();
        assert!(
            !tl.iter().any(|e| e
                .code
                .as_deref()
                .is_some_and(|c| c.starts_with("core.worktree."))),
            "stale cycle-1 workspace_tidied must not pollute closed cycle-2 timeline: {tl:?}"
        );
    }

    // 4. tidy_branch_outcome_async paused in disk_reclaim: closed cycle 2 skips outcome & freed notes.
    {
        let hk = RecordingHousekeeping::new(false, true, true);
        let k = Kit::with_housekeeping(hk.clone(), |_| {});
        let (_, p) = project(&k);
        let item_e2 = k.item("done", "收尾", Some(&p));
        let wt_e2 = k.core.config().worktrees.join(&item_e2);
        k.db()
            .item_patch(
                &item_e2,
                patch![cwd: wt_e2.to_string_lossy().to_string(), branch: "steve/closed-e2"],
            )
            .unwrap();
        *hk.reclaim_response.lock().unwrap() = Some(steve_node_api::DiskReclaimResponse {
            free_before: None,
            free_after: None,
            freed: vec![steve_node_api::DiskFreed {
                item: item_e2.clone(),
                caches: vec!["target".into()],
                bytes: 1024,
            }],
            removed: vec![item_e2.clone()],
            kept: vec![],
            deleted_branches: vec![(item_e2.clone(), "steve/closed-e2".into())],
            kept_branches: vec![],
            branch_delete_failed: vec![],
            absent_deleted_branches: vec![],
            absent_branch_delete_failed: vec![],
        });

        let entered = hk.reclaim.watch();
        let core = k.core.clone();
        let item_e2_id = item_e2.clone();
        let mut tidy_task =
            tokio::spawn(async move { core.tidy_branch_outcome_async(&item_e2_id).await });
        entered
            .wait_or_early_exit(&mut tidy_task, "tidy_branch entered disk_reclaim")
            .await;

        advance_closed_cycle(&k, &item_e2);
        hk.reclaim.release();

        tokio::time::timeout(Duration::from_secs(2), tidy_task)
            .await
            .expect("tidy_branch joined")
            .expect("task ok")
            .expect("tidy_branch ok");
        let tl = k.db().timeline(&item_e2).unwrap();
        assert!(
            !tl.iter().any(|e| e
                .code
                .as_deref()
                .is_some_and(|c| c.starts_with("core.worktree."))),
            "stale cycle-1 tidy_branch reclaim must not pollute closed cycle-2 timeline: {tl:?}"
        );
        assert!(
            !tl.iter().any(|e| e.text.contains("回收了可重建的缓存")),
            "stale cycle-1 cache freed note must not pollute closed cycle-2 timeline: {tl:?}"
        );
    }

    // 5. reclaim_workspaces_async paused in disk_reclaim: closed cycle 2 skips outcome & freed notes.
    {
        let hk = RecordingHousekeeping::new(false, true, true);
        let k = Kit::with_housekeeping(hk.clone(), |_| {});
        let (_, p) = project(&k);
        let item_f2 = k.item("done", "收尾", Some(&p));
        let wt_f2 = k.core.config().worktrees.join(&item_f2);
        k.db()
            .item_patch(
                &item_f2,
                patch![cwd: wt_f2.to_string_lossy().to_string(), branch: "steve/closed-f2"],
            )
            .unwrap();
        *hk.reclaim_response.lock().unwrap() = Some(steve_node_api::DiskReclaimResponse {
            free_before: None,
            free_after: None,
            freed: vec![steve_node_api::DiskFreed {
                item: item_f2.clone(),
                caches: vec!["target".into()],
                bytes: 2048,
            }],
            removed: vec![item_f2.clone()],
            kept: vec![],
            deleted_branches: vec![(item_f2.clone(), "steve/closed-f2".into())],
            kept_branches: vec![],
            branch_delete_failed: vec![],
            absent_deleted_branches: vec![],
            absent_branch_delete_failed: vec![],
        });

        let entered = hk.reclaim.watch();
        let core = k.core.clone();
        let mut reclaim_task = tokio::spawn(async move { core.reclaim_workspaces_async().await });
        entered
            .wait_or_early_exit(&mut reclaim_task, "reclaim_workspaces entered disk_reclaim")
            .await;

        advance_closed_cycle(&k, &item_f2);
        hk.reclaim.release();

        tokio::time::timeout(Duration::from_secs(2), reclaim_task)
            .await
            .expect("reclaim_workspaces joined")
            .expect("task ok")
            .expect("reclaim_workspaces ok");
        let tl = k.db().timeline(&item_f2).unwrap();
        assert!(
            !tl.iter().any(|e| e
                .code
                .as_deref()
                .is_some_and(|c| c.starts_with("core.worktree."))),
            "stale cycle-1 reclaim_workspaces outcome must not pollute closed cycle-2 timeline: {tl:?}"
        );
        assert!(
            !tl.iter().any(|e| e.text.contains("回收了可重建的缓存")),
            "stale cycle-1 reclaim_workspaces cache note must not pollute closed cycle-2 timeline: {tl:?}"
        );
    }
}

#[test]
fn backfill_closed_artifacts_reclaims_once_keeps_outputs_and_retries_when_node_unavailable() {
    let k = Kit::new();
    steve_store::testkit::hub::mutations::seed_users(k.db().store()).unwrap();
    let p = k
        .db()
        .project_create(
            crate::repo::WS,
            "CustomApp",
            "",
            k.dir.path().to_str().unwrap(),
            "dir",
            false,
            None,
            None,
        )
        .unwrap();
    k.db()
        .store()
        .projects()
        .patch(
            &p.id,
            &steve_store::ProjectPatch {
                build_artifact_paths: Some(vec!["custom-dist".into()]),
                ..Default::default()
            },
            "test",
        )
        .unwrap();

    let closed_id = k.item("done", "收尾", Some(&p.id));
    let closed_sc = k.core.config().scratch.join(&closed_id);
    std::fs::create_dir_all(closed_sc.join("target/debug")).unwrap();
    std::fs::write(closed_sc.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    std::fs::write(closed_sc.join("target/debug/bin"), vec![9u8; 512 * 1024]).unwrap();
    std::fs::create_dir_all(closed_sc.join("custom-dist")).unwrap();
    std::fs::write(
        closed_sc.join("custom-dist/bundle.js"),
        vec![7u8; 64 * 1024],
    )
    .unwrap();
    std::fs::create_dir_all(closed_sc.join("src")).unwrap();
    std::fs::write(closed_sc.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::create_dir_all(closed_sc.join("outputs")).unwrap();
    std::fs::write(closed_sc.join("outputs/deliverable.txt"), "ok\n").unwrap();

    let open_id = k.item("run", "执行", None);
    let open_sc = k.core.config().scratch.join(&open_id);
    std::fs::create_dir_all(open_sc.join("target/debug")).unwrap();
    std::fs::write(open_sc.join("target/debug/open.bin"), vec![5u8; 64 * 1024]).unwrap();

    // Without a Node housekeeping port, backfill must fail and leave the marker unset for retry.
    let no_node = crate::Core::new(
        k.db().clone(),
        k.rt.clone(),
        k.gw.clone(),
        k.core.config().clone(),
    );
    let err = no_node.backfill_closed_artifacts().unwrap_err();
    assert!(matches!(err, crate::error::CoreError::NoNodeAvailable(_)));
    assert!(
        !k.db()
            .store()
            .settings()
            .maintenance_done(crate::CLOSED_ARTIFACTS_BACKFILL_KEY)
            .unwrap()
    );

    let rep = k.core.backfill_closed_artifacts().unwrap();
    assert!(!rep.skipped);
    assert!(rep.scanned >= 1);
    assert!(rep.cleaned_items >= 1);
    assert!(rep.freed_bytes > 0, "{rep:?}");
    assert!(!closed_sc.join("target").exists());
    assert!(!closed_sc.join("custom-dist").exists());
    assert!(closed_sc.join("src/main.rs").exists(), "source stays");
    assert!(
        closed_sc.join("outputs/deliverable.txt").exists(),
        "deliveries stay"
    );
    assert!(
        open_sc.join("target/debug/open.bin").exists(),
        "open item caches untouched by backfill"
    );

    let audits = k
        .db()
        .store()
        .audit_page(crate::repo::WS, "u", None, 20)
        .unwrap()
        .entries;
    assert!(
        audits
            .iter()
            .any(|a| a.action == "disk.backfill" && a.target == "disk"),
        "{audits:?}"
    );

    let second = k.reopened().backfill_closed_artifacts().unwrap();
    assert!(second.skipped, "marker makes backfill strictly one-time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_and_remote_git_worktrees_tidy_reclaim_tidied_and_backfill_without_local_paths() {
    use std::sync::{Arc, Mutex};
    use steve_store::node_write::{bind_session_in, runtime::SessionBinding};
    use steve_store::projects::{UpsertProjectNodeBinding, upsert_binding};
    use steve_types::{ProjectNodeAccessStatus, ProjectNodeBindingMode, ProjectNodeBindingStatus};

    #[derive(Default)]
    struct SpyHousekeeping {
        inspect_reqs: Mutex<Vec<steve_node_api::DiskInspectRequest>>,
        reclaim_reqs: Mutex<Vec<steve_node_api::DiskReclaimRequest>>,
    }

    #[async_trait::async_trait]
    impl crate::workspace::NodeHousekeeping for SpyHousekeeping {
        async fn disk_inspect(
            &self,
            req: steve_node_api::DiskInspectRequest,
        ) -> steve_node_api::ApiResult<steve_node_api::DiskInspectResponse> {
            self.inspect_reqs.lock().unwrap().push(req);
            Ok(steve_node_api::DiskInspectResponse {
                free: None,
                total: None,
                git: None,
                trash: 0,
                entries: vec![],
                scratch: vec![],
                orphans: vec![],
                volume_id: None,
                mount_point: None,
                volume_name: None,
                volumes: vec![],
            })
        }

        async fn disk_reclaim(
            &self,
            req: steve_node_api::DiskReclaimRequest,
        ) -> steve_node_api::ApiResult<steve_node_api::DiskReclaimResponse> {
            self.reclaim_reqs.lock().unwrap().push(req);
            Ok(steve_node_api::DiskReclaimResponse {
                free_before: None,
                free_after: None,
                freed: vec![],
                removed: vec![],
                kept: vec![],
                deleted_branches: vec![],
                kept_branches: vec![],
                branch_delete_failed: vec![],
                absent_deleted_branches: vec![],
                absent_branch_delete_failed: vec![],
            })
        }
    }

    let hk = Arc::new(SpyHousekeeping::default());
    let k = Kit::with_housekeeping(hk.clone(), |_| {});
    {
        let mut st = k.rt.st();
        st.makes_worktrees = true;
        st.binds_worktrees = false;
    }

    // 1. Remote-only directory project + empty-cwd closed item with backend workspace.
    let remote_proj = k
        .db()
        .store()
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "RemoteProj".into(),
                description: "".into(),
                device_id: "nod_remote".into(),
                path: "/srv/remote/remote-repo".into(),
                kind: "git".into(),
                worktree: true,
                default_bot: Some("dev".into()),
                release: None,
                remote_url: None,
                default_branch: None,
                review_skill_id: None,
                pre_merge_checks: Vec::new(),
                build_artifact_paths: Vec::new(),
            },
        )
        .unwrap();
    // 2. Portable RemoteGit project (empty device_id & path).
    let remote_git_proj = k
        .db()
        .store()
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "PortableGit".into(),
                description: "".into(),
                device_id: "".into(),
                path: "".into(),
                kind: "git".into(),
                worktree: true,
                default_bot: Some("dev".into()),
                release: None,
                remote_url: Some("https://github.com/org/repo.git".into()),
                default_branch: Some("main".into()),
                review_skill_id: None,
                pre_merge_checks: Vec::new(),
                build_artifact_paths: Vec::new(),
            },
        )
        .unwrap();
    // 3. Dual-bound project executed on remote Node.
    let (_, dual_proj_id) = project(&k);
    k.db()
        .store()
        .write(|w| {
            upsert_binding(
                w,
                &UpsertProjectNodeBinding {
                    project_id: &dual_proj_id,
                    workspace_id: WS,
                    node_id: "nod_remote",
                    status: ProjectNodeBindingStatus::Active,
                    mode: ProjectNodeBindingMode::Directory,
                    path: Some("/srv/remote/dual-repo"),
                    access_status: ProjectNodeAccessStatus::Verified,
                    access_reason: None,
                    access_detail: None,
                    verified_at: Some(crate::util::now()),
                    next_check_at: Some(crate::util::now() + 60_000),
                    proposed_by: None,
                    proposed_reason: None,
                    decision_id: None,
                },
            )
            .map_err(crate::CoreError::from)
        })
        .unwrap();

    let it_remote = k.item("done", "收尾", Some(&remote_proj.id));
    k.db()
        .item_patch(&it_remote, patch![branch: "steve/remote-1"])
        .unwrap();
    let s_remote = k.session(&it_remote, "ended");

    let it_rgit = k.item("done", "收尾", Some(&remote_git_proj.id));
    k.db()
        .item_patch(&it_rgit, patch![branch: "steve/rgit-1"])
        .unwrap();
    let s_rgit = k.session(&it_rgit, "ended");

    let it_dual_remote = k.item("done", "收尾", Some(&dual_proj_id));
    k.db()
        .item_patch(&it_dual_remote, patch![branch: "steve/dual-remote"])
        .unwrap();
    let s_dual_remote = k.session(&it_dual_remote, "ended");

    k.db()
        .store()
        .write(|w| {
            for (sid, ns) in [
                (&s_remote, "ns_1"),
                (&s_rgit, "ns_2"),
                (&s_dual_remote, "ns_3"),
            ] {
                bind_session_in(
                    w,
                    &SessionBinding {
                        session: sid,
                        node: "nod_remote",
                        workspace: &serde_json::json!({"root": "r", "rel": ""}),
                        node_session: ns,
                        config_revision: "1",
                    },
                    crate::util::now(),
                )
                .map_err(crate::CoreError::from)?;
            }
            Ok::<(), crate::CoreError>(())
        })
        .unwrap();
    {
        let mut st = k.rt.st();
        st.node_made.insert(s_remote.clone());
        st.node_made.insert(s_rgit.clone());
        st.node_made.insert(s_dual_remote.clone());
    }

    // Close-time tidy_branch_outcome_async dispatches backend tidy with keep_branch=true without calling inspect_branch on Hub.
    assert_eq!(
        k.core.tidy_branch_outcome_async(&it_remote).await.unwrap(),
        crate::worktrees::TidyOutcome::Dispatched
    );
    assert_eq!(
        k.core.tidy_branch_outcome_async(&it_rgit).await.unwrap(),
        crate::worktrees::TidyOutcome::Dispatched
    );
    assert_eq!(
        k.core
            .tidy_branch_outcome_async(&it_dual_remote)
            .await
            .unwrap(),
        crate::worktrees::TidyOutcome::Dispatched
    );
    assert_eq!(
        k.rt.st().tidies,
        vec![
            (s_remote.clone(), true),
            (s_rgit.clone(), true),
            (s_dual_remote.clone(), true),
        ]
    );
    assert!(
        hk.inspect_reqs.lock().unwrap().is_empty(),
        "remote / RemoteGit / dual-bound remote tidy must NOT invoke Hub-local inspect_branch"
    );
    assert!(
        hk.reclaim_reqs.lock().unwrap().is_empty(),
        "must NOT invoke Hub-local reclaim_single_closed"
    );

    // Periodic reclaim_workspaces_async dispatches backend tidy again for still-owned remote/RemoteGit items,
    // never queues them into local closed_worktrees, and excludes remote-only/RemoteGit projects from git_projects.
    k.rt.st().tidies.clear();
    k.core.reclaim_workspaces_async().await.unwrap();
    let reclaim_tidies = k.rt.st().tidies.clone();
    assert_eq!(reclaim_tidies.len(), 3);
    assert!(reclaim_tidies.iter().all(|(_, keep)| *keep));
    let reqs = hk.reclaim_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].closed_worktrees.is_empty());
    assert!(
        !reqs[0]
            .git_projects
            .iter()
            .any(|p| p == "/srv/remote/remote-repo" || p.is_empty()),
        "remote/RemoteGit projects must never leak into local disk_reclaim.git_projects: {:?}",
        reqs[0].git_projects
    );
    drop(reqs);
    assert!(
        hk.inspect_reqs.lock().unwrap().is_empty(),
        "periodic reclaim must NOT call local inspect_branch for remote/RemoteGit sessions"
    );

    // When backend returns false (already tidied), tidy_branch_outcome_async returns Noop without hitting local disk_reclaim.
    hk.reclaim_reqs.lock().unwrap().clear();
    k.rt.st().node_made.remove(&s_rgit);
    // Keep node_made empty -> has_backend_workspace is false -> immediate Noop without local reclaim_single_closed.
    assert_eq!(
        k.core.tidy_branch_outcome_async(&it_rgit).await.unwrap(),
        crate::worktrees::TidyOutcome::Noop
    );
    assert!(hk.reclaim_reqs.lock().unwrap().is_empty());

    // workspace_tidied_async on remote-only item records RemovedOnly without local inspect_branch or fabricated <worktrees>/<item_id>.
    k.core
        .workspace_tidied_async(&it_remote, true, None)
        .await
        .unwrap();
    assert!(hk.inspect_reqs.lock().unwrap().is_empty());
    let tl = k.db().timeline(&it_remote).unwrap();
    assert!(
        tl.iter()
            .any(|e| e.code.as_deref() == Some("core.worktree.removed_only")),
        "expected RemovedOnly timeline entry: {tl:?}"
    );
    let hub_fake_wt = k.core.config().worktrees.join(&it_remote);
    assert!(
        !tl.iter()
            .any(|e| e.text.contains(&hub_fake_wt.to_string_lossy().to_string())),
        "must not fabricate Hub worktree path in timeline note: {tl:?}"
    );

    // backfill_closed_worktrees skips remote-only and RemoteGit closed items without sending them to disk_inspect.
    let _report = k.core.backfill_closed_worktrees().unwrap();
    let inspected_entries: Vec<String> = hk
        .inspect_reqs
        .lock()
        .unwrap()
        .iter()
        .flat_map(|r| r.entries.iter().map(|e| e.item.clone()))
        .collect();
    assert!(
        !inspected_entries.contains(&it_remote) && !inspected_entries.contains(&it_rgit),
        "backfill must skip remote-only and RemoteGit closed items: {inspected_entries:?}"
    );
}
