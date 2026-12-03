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
            ..Default::default()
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

struct HangingHousekeeping {
    inspect_entered: tokio::sync::Notify,
    inspect_release: tokio::sync::Notify,
    reclaim_entered: tokio::sync::Notify,
    reclaim_release: tokio::sync::Notify,
    inspect_calls: std::sync::atomic::AtomicUsize,
    reclaim_calls: std::sync::atomic::AtomicUsize,
}

impl HangingHousekeeping {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            inspect_entered: tokio::sync::Notify::new(),
            inspect_release: tokio::sync::Notify::new(),
            reclaim_entered: tokio::sync::Notify::new(),
            reclaim_release: tokio::sync::Notify::new(),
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
        self.inspect_entered.notify_waiters();
        self.inspect_release.notified().await;
        Ok(steve_node_api::DiskInspectResponse {
            free: None,
            total: None,
            git: None,
            trash: 0,
            entries: vec![],
            scratch: vec![],
            orphans: vec![],
        })
    }

    async fn disk_reclaim(
        &self,
        _req: steve_node_api::DiskReclaimRequest,
    ) -> steve_node_api::ApiResult<steve_node_api::DiskReclaimResponse> {
        self.reclaim_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.reclaim_entered.notify_waiters();
        self.reclaim_release.notified().await;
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

    let entered = hk.reclaim_entered.notified();
    let core = k.core.clone();
    let done_id = done.clone();
    let started = Instant::now();
    let task = tokio::spawn(async move { core.tidy_branch_outcome_async(&done_id).await });

    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("tidy_branch_outcome_async entered disk_reclaim");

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
    let entered = hk.inspect_entered.notified();
    let core = k.core.clone();
    let done_id = done.clone();
    let tidy_task = tokio::spawn(async move { core.tidy_branch_outcome_async(&done_id).await });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("tidy_branch entered inspect_branch");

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
    hk.inspect_release.notify_waiters();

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
    let entered = hk.inspect_entered.notified();
    let core = k.core.clone();
    let done_id = done.clone();
    let tidied_task =
        tokio::spawn(async move { core.workspace_tidied_async(&done_id, true, None).await });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("workspace_tidied entered inspect_branch");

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
