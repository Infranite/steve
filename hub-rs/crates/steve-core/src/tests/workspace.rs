//! Task workspaces: closed items give their caches and safe worktrees back, open and busy ones are
//! left alone, a worktree with a process inside stays, an interrupted pass is finished by the next, and no
//! new worktree is made below the disk floor.

use std::fs;
use std::path::{Path, PathBuf};

use crate::git::tests::{branch_with, g, git_read, git_test, repo};
use crate::patch;
use crate::repo::WS;
use crate::testkit::Kit;
use crate::workspace::{self, DiskPolicy};
use steve_node::housekeeping::{
    HousekeepingContext, cache_dirs_in, in_use, process_dirs, purge, scratch_cache_dirs, space,
    to_trash, trash_dir,
};

fn test_cache_dirs(k: &Kit, wt: &Path) -> Vec<PathBuf> {
    let steve_home = k.home().join(".steve-hk-test");
    let node_home = steve_home.join("data/node");
    let ctx = HousekeepingContext::open(steve_home, node_home, Some(k.home().to_path_buf()))
        .expect("HousekeepingContext");
    cache_dirs_in(wt, ctx.host_git_context())
}

/// Steve's repo in miniature: `target/` and `node_modules/` ignored, on main.
fn project(k: &Kit) -> (PathBuf, String) {
    let r = repo(k.home());
    fs::write(r.join(".gitignore"), "target/\nnode_modules/\n").unwrap();
    g(&r, &["add", "."]);
    g(&r, &["commit", "-q", "-m", "ignore caches"]);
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

/// An item of `status` on its own worktree with one commit, and a Rust and a node cache in it (1 MB each).
fn item_with_caches(k: &Kit, r: &Path, project: &str, status: &str) -> (String, String, PathBuf) {
    let stage = if status == "run" { "执行" } else { "收尾" };
    let id = k.item(status, stage, Some(project));
    let (branch, wt) = branch_with(r, &k.core.config().worktrees, &id, "x.txt", "x\n");
    k.db()
        .item_patch(
            &id,
            patch![cwd: wt.to_string_lossy().to_string(), branch: branch.as_str()],
        )
        .unwrap();
    caches(&wt);
    (id, branch, wt)
}

fn caches(wt: &Path) {
    let t = wt.join("target/debug");
    fs::create_dir_all(&t).unwrap();
    fs::write(
        wt.join("target/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55",
    )
    .unwrap();
    fs::write(t.join("big"), vec![7u8; 1 << 20]).unwrap();
    fs::create_dir_all(wt.join("node_modules/x")).unwrap();
    fs::write(wt.join("node_modules/x/index.js"), vec![1u8; 1 << 20]).unwrap();
}

fn freed_of(r: &workspace::Reclaimed, item: &str) -> u64 {
    r.freed
        .iter()
        .filter(|f| f.item == item)
        .map(|f| f.bytes)
        .sum()
}

#[test]
fn cache_dirs_are_ignored_untracked_and_marked_or_known() {
    let k = Kit::new();
    let (r, _) = project(&k);
    let wt = k.core.config().worktrees.join("T");
    g(
        &r,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "t",
            &wt.to_string_lossy(),
            "main",
        ],
    );
    caches(&wt);
    /* a nested cache, a tagged folder git does not ignore, a tracked node_modules */
    fs::create_dir_all(wt.join("web/node_modules/y")).unwrap();
    fs::create_dir_all(wt.join("keep")).unwrap();
    fs::write(wt.join("keep/CACHEDIR.TAG"), "x").unwrap();
    fs::create_dir_all(wt.join("vendor/node_modules")).unwrap();
    fs::write(wt.join("vendor/node_modules/a.js"), "a").unwrap();
    g(&wt, &["add", "-f", "vendor/node_modules/a.js"]);
    let found: Vec<String> = test_cache_dirs(&k, &wt)
        .iter()
        .map(|p| p.strip_prefix(&wt).unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(found, vec!["node_modules", "target", "web/node_modules"]);
}

#[test]
fn a_closed_item_gives_back_its_caches_and_a_landed_worktree_keeps_its_branch() {
    let k = Kit::new();
    let (r, p) = project(&k);
    let (done, branch, wt) = item_with_caches(&k, &r, &p, "done");
    let (open, _, open_wt) = item_with_caches(&k, &r, &p, "run");
    /* landed by a rebase merge: same change, new commit id (not an ancestor of main) */
    fs::write(r.join("m.txt"), "m\n").unwrap();
    g(&r, &["add", "m.txt"]);
    g(&r, &["commit", "-q", "-m", "main moved on"]);
    g(&r, &["cherry-pick", &branch]);
    assert!(git_test(&r, &["merge-base", "--is-ancestor", &branch, "main"]) == Ok(false));

    let res = k.core.reclaim_workspaces().unwrap();
    assert!(freed_of(&res, &done) >= 2 << 20, "{res:?}");
    assert!(!wt.exists(), "the landed item's worktree is given back");
    assert_eq!(res.removed, vec![done.clone()]);
    g(&r, &["rev-parse", "--verify", &branch]);
    assert!(
        open_wt.join("target/debug/big").exists(),
        "an open item keeps its caches"
    );
    assert_eq!(freed_of(&res, &open), 0);
    assert!(
        fs::read_dir(trash_dir(&k.core.config().worktrees))
            .unwrap()
            .next()
            .is_none()
    );
    let tl = k.timeline_texts(&done);
    assert!(
        tl.iter().any(|t| t.starts_with("删除了工作区")
            && t.contains("未合并分支")
            && t.contains("已保留")),
        "{tl:?}"
    );
    assert!(
        tl.iter()
            .any(|t| t.contains("回收了可重建的缓存 node_modules、target")),
        "{tl:?}"
    );
}

/// #180: a toolchain's output moved into the item's `.steve/build` (cargo's `target` through
/// `CARGO_TARGET_DIR`) has neither a known cache name nor a `CACHEDIR.TAG`. A closed item gives it
/// back even while its worktree stays (unmerged work); its sources, its commit and the build
/// directory's own `.gitignore` stay. An open item keeps it.
#[test]
fn a_closed_item_gives_back_its_toolchain_outputs_even_when_its_worktree_stays() {
    let k = Kit::new();
    let (r, p) = project(&k);
    let build = |wt: &Path| {
        let target = wt
            .join(steve_toolchains::ITEM_BUILD_DIR)
            .join("cargo/target/debug");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("big"), vec![7u8; 1 << 20]).unwrap();
        fs::write(
            wt.join(steve_toolchains::ITEM_BUILD_DIR).join(".gitignore"),
            "*\n",
        )
        .unwrap();
    };
    let (done, branch, wt) = item_with_caches(&k, &r, &p, "done");
    let (open, _, open_wt) = item_with_caches(&k, &r, &p, "run");
    // Uncommitted work keeps the worktree in place while rebuildable toolchain outputs still go.
    fs::write(wt.join("notes.txt"), "uncommitted").unwrap();
    build(&wt);
    build(&open_wt);
    let built = |wt: &Path| {
        wt.join(steve_toolchains::ITEM_BUILD_DIR)
            .join("cargo/target/debug/big")
            .exists()
    };

    let res = k.core.reclaim_workspaces().unwrap();
    assert!(freed_of(&res, &done) >= 3 << 20, "{res:?}");
    assert!(wt.join("x.txt").exists(), "dirty work keeps its worktree");
    assert!(!built(&wt), "{res:?}");
    assert!(
        wt.join(steve_toolchains::ITEM_BUILD_DIR)
            .join(".gitignore")
            .is_file()
    );
    g(&r, &["rev-parse", "--verify", &branch]);
    assert!(built(&open_wt), "an open item keeps its build");
    assert_eq!(freed_of(&res, &open), 0);
    let tl = k.timeline_texts(&done);
    assert!(
        tl.iter().any(|t| t.contains(".steve/build/cargo")),
        "{tl:?}"
    );
}

#[test]
fn clean_unmerged_closed_worktree_is_removed_keeping_branch_and_dirty_work_stays() {
    let k = Kit::new();
    let (r, p) = project(&k);
    let (done, branch, wt) = item_with_caches(&k, &r, &p, "done");
    let (dirty, _, dirty_wt) = item_with_caches(&k, &r, &p, "drop");
    fs::write(dirty_wt.join("notes.txt"), "not committed").unwrap();

    // Only inspect the environment after an assertion fails: these Git calls and the process
    // sample must not change the timing of the reclaim pass we are trying to diagnose.
    let diagnose = |res: &workspace::Reclaimed| {
        let root = &k.core.config().worktrees;
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        let procs = process_dirs().map(|dirs| {
            dirs.into_iter()
                .filter(|path| path.starts_with(&root))
                .collect::<Vec<_>>()
        });
        let describe = |label: &str, path: &Path| {
            format!(
                "{label}: path={path:?}, exists={}, notes={:?}, x_exists={}, \
                 node_modules_exists={}, target_exists={}, sampled_in_use={:?}, \
                 git_status={:?}, git_check_ignore={:?}, git_ls_files={:?}",
                path.exists(),
                fs::read_to_string(path.join("notes.txt")),
                path.join("x.txt").exists(),
                path.join("node_modules").exists(),
                path.join("target").exists(),
                procs.as_deref().map(|p| in_use(path, p)),
                git_read(
                    path,
                    &[
                        "status",
                        "--porcelain",
                        "--untracked-files=all",
                        "--ignored"
                    ],
                ),
                git_read(
                    path,
                    &[
                        "check-ignore",
                        "-v",
                        "--",
                        "notes.txt",
                        "node_modules/",
                        "target/"
                    ],
                ),
                git_read(
                    path,
                    &["ls-files", "--", "notes.txt", "node_modules", "target"],
                ),
            )
        };
        format!(
            "reclaim result={res:#?}\n{}\n{}\n\
             process_dirs under {root:?}, sampled AFTER failure \
             (not the reclaim pass's snapshot)={procs:#?}",
            describe("unmerged", &wt),
            describe("dirty", &dirty_wt),
        )
    };

    let res = k.core.reclaim_workspaces().unwrap();
    assert_eq!(res.removed, vec![done.clone()], "{}", diagnose(&res));
    assert!(!wt.exists(), "{}", diagnose(&res));
    assert_eq!(
        g(&r, &["rev-list", "--count", &format!("main..{branch}")]),
        "1",
        "the unmerged commit stays on its branch"
    );
    assert!(dirty_wt.join("notes.txt").exists(), "{}", diagnose(&res));
    assert!(
        !dirty_wt.join("node_modules").exists(),
        "{}",
        diagnose(&res)
    );
    let reason = |id: &str| {
        res.kept
            .iter()
            .find(|x| x.item == id)
            .map(|x| x.reason.clone())
    };
    assert!(
        reason(&dirty).is_some_and(|r| r.contains("未提交")),
        "{}",
        diagnose(&res)
    );
    assert!(
        k.timeline_texts(&dirty)
            .iter()
            .any(|t| t.contains("工作区清理失败")),
        "dirty cleanup failure must be shown on the item: {:?}",
        k.timeline_texts(&dirty)
    );
}

#[test]
fn busy_sessions_and_running_processes_keep_everything() {
    let k = Kit::new();
    let (r, p) = project(&k);
    let (busy, _, busy_wt) = item_with_caches(&k, &r, &p, "done");
    let s = k.session(&busy, "running");
    k.rt.st().turning.insert(s);
    let (served, _, served_wt) = item_with_caches(&k, &r, &p, "done");
    let mut child = steve_runtime::testkit::process::Command::new("sleep")
        .arg("30")
        .current_dir(&served_wt)
        .spawn()
        .unwrap();
    let res = k.core.reclaim_workspaces();
    let _ = child.kill();
    let _ = child.wait();
    let res = res.unwrap();
    assert!(busy_wt.join("target/debug/big").exists());
    assert!(served_wt.join("node_modules/x/index.js").exists());
    if process_dirs().is_some() {
        assert!(
            res.kept
                .iter()
                .any(|x| x.item == served && x.reason.contains("进程"))
        );
    }
    assert!(res.freed.is_empty() && res.removed.is_empty(), "{res:?}");
}

/// B4: a session whose harness is still being let go (a Node's release on its way) keeps the
/// worktree: the tidy says it cannot decide yet (WorkTidy asks again), and tidies once it is gone.
#[test]
fn a_release_on_its_way_keeps_the_worktree_until_it_is_done() {
    let k = Kit::new();
    let (r, p) = project(&k);
    let (done, branch, wt) = item_with_caches(&k, &r, &p, "done");
    g(&r, &["merge", "-q", "--ff-only", &branch]);
    let s = k.session(&done, "ended");
    k.rt.st()
        .release_answers
        .insert(s.clone(), crate::Released::Pending("op_release_1".into()));
    assert!(!k.core.tidy_branch_now(&done).unwrap(), "asked again later");
    assert!(wt.join("x.txt").exists(), "the worktree is kept");
    k.rt.st().release_answers.remove(&s);
    assert!(k.core.tidy_branch_now(&done).unwrap());
    steve_runtime::testkit::eventually_blocking(
        "The released worktree is reclaimed by Node housekeeping.",
        || !wt.exists(),
    );
}

#[test]
fn an_interrupted_pass_is_finished_by_the_next() {
    let k = Kit::new();
    let (r, p) = project(&k);
    let (id, _, wt) = item_with_caches(&k, &r, &p, "done");
    let trash = trash_dir(&k.core.config().worktrees);
    /* the pass got as far as moving the caches, then the Hub stopped */
    let moved = to_trash(&trash, &id, &wt, &test_cache_dirs(&k, &wt));
    assert_eq!(moved, vec!["node_modules", "target"]);
    assert!(!wt.join("target").exists() && trash.read_dir().unwrap().count() == 1);
    /* and a worktree folder deleted halfway through a removal */
    fs::remove_dir_all(&wt).unwrap();

    let res = k.core.reclaim_workspaces().unwrap();
    assert!(freed_of(&res, &id) >= 2 << 20, "{res:?}");
    assert!(trash.read_dir().unwrap().next().is_none());
    assert!(
        !g(&r, &["worktree", "list"]).contains(&wt.to_string_lossy().to_string()),
        "git forgets the half-removed worktree"
    );
    assert!(
        purge(&trash).is_empty(),
        "nothing left: purging again does nothing"
    );
}

#[test]
fn under_pressure_idle_open_items_give_back_their_caches_oldest_first() {
    let k = Kit::with(|c| {
        c.disk = DiskPolicy {
            floor: 0,
            low: u64::MAX,
            idle_ms: 3_600_000,
            alert_bytes: Some(0),
            item_warn_bytes: u64::MAX,
        }
    });
    let (r, p) = project(&k);
    let (idle, _, idle_wt) = item_with_caches(&k, &r, &p, "run");
    let (fresh, _, fresh_wt) = item_with_caches(&k, &r, &p, "run");
    steve_store::core_fixture::item(
        k.db().store(),
        &idle,
        steve_store::core_fixture::ItemState::ShiftUpdated(-7_200_000),
    );
    let res = k.core.reclaim_workspaces().unwrap();
    if process_dirs().is_some() {
        assert!(freed_of(&res, &idle) >= 2 << 20, "{res:?}");
        assert!(!idle_wt.join("target").exists() && idle_wt.join("x.txt").exists());
    }
    assert_eq!(freed_of(&res, &fresh), 0);
    assert!(fresh_wt.join("target/debug/big").exists());
    assert!(res.removed.is_empty(), "open items keep their worktree");
}

#[test]
fn the_report_counts_worktrees_caches_and_orphans() {
    let k = Kit::new();
    let (r, p) = project(&k);
    let (id, _, _) = item_with_caches(&k, &r, &p, "run");
    fs::create_dir_all(k.core.config().worktrees.join("OLD-1")).unwrap();
    fs::write(k.core.config().worktrees.join("OLD-1/f"), vec![0u8; 4096]).unwrap();
    let rep = k.core.disk_report().unwrap();
    let e = rep.entries.iter().find(|e| e.item == id).unwrap();
    assert!(
        e.exists && e.cache_bytes >= 2 << 20 && e.bytes >= e.cache_bytes,
        "{e:?}"
    );
    assert_eq!(e.caches, vec!["node_modules", "target"]);
    assert_eq!(rep.orphans.len(), 1);
    assert!(rep.orphans[0].path.ends_with("OLD-1"));
    assert!(rep.free.is_some() && rep.git.is_some());
}

/// The space really comes back: 2 GiB written into a closed item's `target/` show up as free space on the
/// volume after one pass. Run by hand (`--ignored`): other builds writing to the same disk make it noisy.
#[test]
#[ignore]
fn reclaiming_frees_the_disk_space() {
    use std::io::Write;
    let k = Kit::new();
    let (r, p) = project(&k);
    let (id, _, wt) = item_with_caches(&k, &r, &p, "done");
    let chunk: Vec<u8> = (0..1u32 << 20).map(|i| (i % 251) as u8).collect();
    for n in 0..2 {
        let mut f = fs::File::create(wt.join(format!("target/debug/blob{n}"))).unwrap();
        for _ in 0..1024 {
            f.write_all(&chunk).unwrap();
        }
        f.sync_all().unwrap();
    }
    let root = k.core.config().worktrees.clone();
    let before = space(&root).unwrap().0;
    let res = k.core.reclaim_workspaces().unwrap();
    let after = space(&root).unwrap().0;
    let gained = after.saturating_sub(before);
    println!(
        "freed (counted) {} · free before {} · after {} · gained {}",
        workspace::human(freed_of(&res, &id)),
        workspace::human(before),
        workspace::human(after),
        workspace::human(gained)
    );
    assert!(freed_of(&res, &id) >= 2 << 30);
    assert!(gained >= 3 << 29, "at least 1.5 GiB of the 2 GiB came back");
}

#[test]
fn one_pass_at_a_time() {
    use std::sync::atomic::Ordering;

    let k = Kit::new();
    // Trash is already eligible for deletion. A live worktree may legitimately be kept by the
    // process or Git guards, which say nothing about whether the reclaim gate was acquired.
    let trash = trash_dir(&k.core.config().worktrees);
    let cache = trash.join("closed-item@1/0-target");
    fs::create_dir_all(&cache).unwrap();
    let payload = cache.join("rebuildable");
    fs::write(&payload, vec![7u8; 4096]).unwrap();

    k.core.0.reclaiming.store(true, Ordering::SeqCst);
    let skipped = k.core.reclaim_workspaces().unwrap();
    assert!(skipped.skipped && skipped.freed.is_empty(), "{skipped:?}");
    assert!(skipped.removed.is_empty(), "{skipped:?}");
    assert!(
        k.core.0.reclaiming.load(Ordering::SeqCst),
        "a skipped caller must not release the current owner's gate: {skipped:?}"
    );
    assert!(
        payload.exists(),
        "a skipped caller must not purge the trash: {skipped:?}"
    );

    k.core.0.reclaiming.store(false, Ordering::SeqCst);
    let reclaimed = k.core.reclaim_workspaces().unwrap();
    assert!(!reclaimed.skipped, "{reclaimed:?}");
    assert!(
        !k.core.0.reclaiming.load(Ordering::SeqCst),
        "a completed pass must release its gate: {reclaimed:?}"
    );
    assert!(
        !cache.exists() && trash.read_dir().unwrap().next().is_none(),
        "the admitted pass must actually purge eligible trash: {reclaimed:?}"
    );
    assert!(
        reclaimed
            .freed
            .iter()
            .any(|f| { f.item == "closed-item" && f.caches == ["target"] && f.bytes > 0 }),
        "the purge must report the cache it deleted: {reclaimed:?}"
    );
}

/// An item without a project in its scratch directory, with a node and a Rust cache (1 MB each), its own
/// files, and a plain `build/` nothing marks as a cache.
fn scratch_item(k: &Kit, status: &str) -> (String, PathBuf) {
    let stage = if status == "run" { "执行" } else { "收尾" };
    let id = k.item(status, stage, None);
    let dir = k.core.config().scratch.join(&id);
    fs::create_dir_all(&dir).unwrap();
    k.db()
        .item_patch(&id, patch![cwd: dir.to_string_lossy().to_string()])
        .unwrap();
    caches(&dir);
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(dir.join("report.md"), "结论\n").unwrap();
    fs::create_dir_all(dir.join("build")).unwrap();
    fs::write(dir.join("build/out.bin"), vec![3u8; 4096]).unwrap();
    (id, dir)
}

fn pressure(low: u64) -> Kit {
    Kit::with(move |c| {
        c.disk = DiskPolicy {
            floor: 0,
            low,
            idle_ms: i64::MAX,
            alert_bytes: Some(0),
            item_warn_bytes: u64::MAX,
        }
    })
}

#[test]
fn under_pressure_an_ended_scratch_item_gives_back_only_its_marked_caches() {
    let k = pressure(u64::MAX);
    let (ended, dir) = scratch_item(&k, "done");
    let (open, open_dir) = scratch_item(&k, "run");
    let res = k.core.reclaim_workspaces().unwrap();
    if process_dirs().is_some() {
        assert!(freed_of(&res, &ended) >= 2 << 20, "{res:?}");
        assert!(!dir.join("target").exists() && !dir.join("node_modules").exists());
    }
    assert!(dir.join("report.md").exists(), "its own files stay");
    assert!(
        dir.join("build/out.bin").exists(),
        "an unmarked directory stays"
    );
    assert_eq!(
        freed_of(&res, &open),
        0,
        "an open item keeps its scratch caches"
    );
    assert!(open_dir.join("target/debug/big").exists());
}

#[test]
fn without_pressure_closed_scratch_reclaims_artifacts_while_open_keeps_caches() {
    let k = pressure(0);
    let (ended, ended_dir) = scratch_item(&k, "done");
    let (open, open_dir) = scratch_item(&k, "run");
    fs::create_dir_all(ended_dir.join("outputs")).unwrap();
    fs::write(ended_dir.join("outputs/deliverable.txt"), "ok\n").unwrap();
    let res = k.core.reclaim_workspaces().unwrap();
    if process_dirs().is_some() {
        assert!(freed_of(&res, &ended) >= 2 << 20, "{res:?}");
        assert!(!ended_dir.join("target").exists() && !ended_dir.join("node_modules").exists());
    }
    assert!(ended_dir.join("report.md").exists());
    assert!(ended_dir.join("outputs/deliverable.txt").exists());
    assert!(ended_dir.join("build/out.bin").exists());
    assert_eq!(freed_of(&res, &open), 0, "{res:?}");
    assert!(
        open_dir.join("target/debug/big").exists()
            && open_dir.join("node_modules/x/index.js").exists()
    );
}

#[test]
fn the_report_lists_scratch_directories_with_their_caches() {
    let k = pressure(0);
    let (id, _) = scratch_item(&k, "done");
    let rep = k.core.disk_report().unwrap();
    assert!(rep.entries.iter().all(|e| e.item != id), "not a worktree");
    let e = rep.scratch.iter().find(|e| e.item == id).unwrap();
    assert!(
        e.exists && e.cache_bytes >= 2 << 20 && e.bytes > e.cache_bytes,
        "{e:?}"
    );
    assert_eq!(e.caches, vec!["node_modules", "target"]);
}

#[test]
fn shared_disposable_predicate_preserves_reclaimer_depth_and_never_follows_links() {
    use steve_toolchains::{ITEM_BUILD_DIR, Toolchains};
    let root = tempfile::tempdir().unwrap();
    let name = Toolchains::builtin().disposable_names()[0].to_owned();
    let named = root.path().join(&name);
    let marked = root.path().join("marked");
    let tool_output = root.path().join(ITEM_BUILD_DIR).join("custom-tool");
    let nested_output = root
        .path()
        .join("nested")
        .join(ITEM_BUILD_DIR)
        .join("custom-tool");
    let deep = root.path().join("a/b/c/d/e/marked");
    let user = root.path().join("user-output");
    for path in [&named, &marked, &tool_output, &nested_output, &deep, &user] {
        fs::create_dir_all(path).unwrap();
    }
    for path in [&marked, &deep] {
        fs::write(path.join("CACHEDIR.TAG"), "marker").unwrap();
    }
    let link = root.path().join("cache-link");
    std::os::unix::fs::symlink(&marked, &link).unwrap();
    for path in [&named, &marked, &tool_output, &deep] {
        assert!(
            workspace::is_disposable_dir(path, None),
            "{}",
            path.display()
        );
    }
    assert!(workspace::is_disposable_dir(&nested_output, None));
    assert!(!workspace::is_disposable_dir(
        &nested_output,
        Some(root.path())
    ));
    assert!(!workspace::is_disposable_dir(&user, None));
    assert!(!workspace::is_disposable_dir(&link, None));
    let found = scratch_cache_dirs(root.path());
    for path in [&named, &marked, &tool_output] {
        assert!(found.contains(path));
    }
    assert!(
        !found.contains(&deep),
        "reclamation retains its depth limit"
    );
    assert!(!found.contains(&link));
    assert!(
        !found.contains(&nested_output),
        "only the workspace root's build namespace is reclaimed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_reclaim_and_disk_report_stay_off_core_lock_time_out_and_reset_guard() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    struct HungHk {
        inspect_entered: tokio::sync::Notify,
        reclaim_entered: tokio::sync::Notify,
        reclaim_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl workspace::NodeHousekeeping for HungHk {
        async fn disk_inspect(
            &self,
            _req: steve_node_api::DiskInspectRequest,
        ) -> steve_node_api::ApiResult<steve_node_api::DiskInspectResponse> {
            self.inspect_entered.notify_waiters();
            std::future::pending().await
        }

        async fn disk_reclaim(
            &self,
            _req: steve_node_api::DiskReclaimRequest,
        ) -> steve_node_api::ApiResult<steve_node_api::DiskReclaimResponse> {
            self.reclaim_calls.fetch_add(1, Ordering::SeqCst);
            self.reclaim_entered.notify_waiters();
            std::future::pending().await
        }
    }

    let hk = Arc::new(HungHk {
        inspect_entered: tokio::sync::Notify::new(),
        reclaim_entered: tokio::sync::Notify::new(),
        reclaim_calls: AtomicUsize::new(0),
    });
    let k = Kit::with_housekeeping(hk.clone(), |_| {});
    let timeout = Duration::from_millis(180);
    k.core.set_rpc_timeouts(timeout, timeout, timeout);

    // 1. disk_report_async stays off Core::lock and times out with NoNodeAvailable.
    let entered = hk.inspect_entered.notified();
    let core = k.core.clone();
    let report_task = tokio::spawn(async move { core.disk_report_async().await });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("disk_report entered disk_inspect");
    let lock_start = Instant::now();
    {
        let _tx = k.core.tx();
    }
    assert!(
        lock_start.elapsed() < Duration::from_millis(100),
        "Core::lock stalled during hung disk_report"
    );
    let err = tokio::time::timeout(Duration::from_secs(2), report_task)
        .await
        .expect("disk_report timed out")
        .expect("task ok")
        .expect_err("hung disk_report must fail");
    assert!(matches!(err, crate::error::CoreError::NoNodeAvailable(_)));

    // 2. reclaim_workspaces_async stays off Core::lock, deduplicates concurrent pass, times out,
    //    and releases its single-flight guard so subsequent passes run.
    let entered = hk.reclaim_entered.notified();
    let core = k.core.clone();
    let reclaim_task = tokio::spawn(async move { core.reclaim_workspaces_async().await });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("reclaim_workspaces entered disk_reclaim");
    let lock_start = Instant::now();
    {
        let _tx = k.core.tx();
    }
    assert!(
        lock_start.elapsed() < Duration::from_millis(100),
        "Core::lock stalled during hung reclaim_workspaces"
    );
    let skipped = k.core.reclaim_workspaces_async().await.unwrap();
    assert!(skipped.skipped, "second concurrent pass skips");

    let err = tokio::time::timeout(Duration::from_secs(2), reclaim_task)
        .await
        .expect("reclaim timed out")
        .expect("task ok")
        .expect_err("hung reclaim must fail");
    assert!(matches!(err, crate::error::CoreError::NoNodeAvailable(_)));

    // 3. Cancellation / drop guard: aborting a hung reclaim pass still clears the flag.
    let entered = hk.reclaim_entered.notified();
    let core = k.core.clone();
    let aborted_task = tokio::spawn(async move { core.reclaim_workspaces_async().await });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("second reclaim pass entered after timeout cleared guard");
    aborted_task.abort();
    let _ = aborted_task.await;

    let entered = hk.reclaim_entered.notified();
    let core = k.core.clone();
    let third_task = tokio::spawn(async move { core.reclaim_workspaces_async().await });
    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("third reclaim pass entered after aborted pass dropped ReclaimGuard");
    assert!(hk.reclaim_calls.load(Ordering::SeqCst) >= 3);
    let _ = tokio::time::timeout(Duration::from_secs(2), third_task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scoped_inspect_requests_skip_sizes_and_reclaim_invalidates_disk_report_cache() {
    use std::sync::{Arc, Mutex};

    struct InspectRecorder {
        inspect_reqs: Mutex<Vec<steve_node_api::DiskInspectRequest>>,
    }

    #[async_trait::async_trait]
    impl workspace::NodeHousekeeping for InspectRecorder {
        async fn disk_inspect(
            &self,
            req: steve_node_api::DiskInspectRequest,
        ) -> steve_node_api::ApiResult<steve_node_api::DiskInspectResponse> {
            self.inspect_reqs.lock().unwrap().push(req);
            Ok(steve_node_api::DiskInspectResponse {
                free: Some(100 * workspace::GB),
                total: Some(500 * workspace::GB),
                git: Some("2.45".into()),
                trash: 0,
                entries: vec![steve_node_api::DiskEntryMeasure {
                    item: String::new(),
                    exists: false,
                    bytes: 0,
                    cache_bytes: 0,
                    caches: vec![],
                    in_use: None,
                    branch_merged: Some(false),
                    branch_head: Some("deadbeef".into()),
                    ..Default::default()
                }],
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

    let rec = Arc::new(InspectRecorder {
        inspect_reqs: Mutex::new(Vec::new()),
    });
    let k_rec = Kit::with_housekeeping(rec.clone(), |_| {});

    let branch = k_rec
        .core
        .inspect_branch_async("/tmp/repo", "steve/b")
        .await;
    assert_eq!(branch, Some((false, Some("deadbeef".into()))));

    let _ = k_rec
        .core
        .inspect_worktrees_async(vec![steve_node_api::DiskInspectTarget {
            item: "it_1".into(),
            path: "/tmp/wt_1".into(),
            repo: String::new(),
            branch: String::new(),
            extra_artifact_paths: vec![],
            default_branch: None,
        }])
        .await
        .unwrap();

    let _ = k_rec.core.disk_report_async().await.unwrap();

    let reqs = rec.inspect_reqs.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);
    // 1. inspect_branch_async sets worktrees_root = "", skip_sizes = true, skip_orphans = true.
    assert!(reqs[0].worktrees_root.is_empty());
    assert!(reqs[0].skip_sizes && reqs[0].skip_orphans);
    assert_eq!(reqs[0].entries[0].path, "");
    // 2. inspect_worktrees_async (backfill) sets worktrees_root = "", skip_sizes = true, skip_orphans = true.
    assert!(reqs[1].worktrees_root.is_empty());
    assert!(reqs[1].skip_sizes && reqs[1].skip_orphans);
    assert_eq!(reqs[1].entries[0].path, "/tmp/wt_1");
    // 3. disk_report_async sends full inspect with worktrees_root populated and flags false.
    assert!(!reqs[2].worktrees_root.is_empty());
    assert!(!reqs[2].skip_sizes && !reqs[2].skip_orphans);

    // Real Node testkit: warm disk_report -> reclaim_workspaces -> disk_report observes reclaim immediately.
    let k = Kit::new();
    let (r, p) = project(&k);
    let (done, _, _) = item_with_caches(&k, &r, &p, "done");
    let (open, _, _) = item_with_caches(&k, &r, &p, "run");

    let rep1 = k.core.disk_report().unwrap();
    let rep1_warm = k.core.disk_report().unwrap();
    for rep in [&rep1, &rep1_warm] {
        let d = rep.entries.iter().find(|e| e.item == done).unwrap();
        let o = rep.entries.iter().find(|e| e.item == open).unwrap();
        assert!(d.exists && d.cache_bytes >= 2 << 20);
        assert!(o.exists && o.cache_bytes >= 2 << 20);
    }

    let reclaimed = k.core.reclaim_workspaces().unwrap();
    assert!(freed_of(&reclaimed, &done) >= 2 << 20);
    assert!(reclaimed.removed.contains(&done));

    let rep2 = k.core.disk_report().unwrap();
    let d2 = rep2.entries.iter().find(|e| e.item == done).unwrap();
    let o2 = rep2.entries.iter().find(|e| e.item == open).unwrap();
    assert!(!d2.exists && d2.bytes == 0 && d2.cache_bytes == 0 && d2.caches.is_empty());
    assert!(o2.exists && o2.cache_bytes >= 2 << 20);
}

#[test]
fn disk_report_populates_volumes_and_caches_item_disk_usage_with_warn_threshold() {
    let k = Kit::with(|c| {
        c.disk = DiskPolicy {
            floor: 0,
            low: 0,
            idle_ms: i64::MAX,
            alert_bytes: Some(0),
            item_warn_bytes: 512 * 1024,
        };
    });
    steve_store::testkit::hub::mutations::seed_users(k.db().store()).unwrap();
    let (id, dir) = scratch_item(&k, "run");
    fs::create_dir_all(dir.join("outputs")).unwrap();
    fs::write(dir.join("outputs/summary.md"), "summary\n").unwrap();

    let rep = k.core.disk_report().unwrap();
    assert!(!rep.volumes.is_empty(), "volume grouping populated");
    assert!(rep.alert_threshold == Some(0));
    let usage = k.core.item_disk_usage(&id).unwrap();
    assert!(usage.exceeds_warn, "{usage:?}");
    assert_eq!(usage.warn_bytes, 512 * 1024);
    assert!(usage.bytes >= 2 << 20, "{usage:?}");
    assert!(usage.caches.iter().any(|c| c == "target"), "{usage:?}");

    let rec = k.core.reclaim_item_artifacts(&id, "u").unwrap();
    assert!(rec.freed_bytes() >= 2 << 20, "{rec:?}");
    assert!(!dir.join("target").exists());
    assert!(dir.join("report.md").exists());
    assert!(dir.join("outputs/summary.md").exists());

    let updated = k.core.item_disk_usage(&id).unwrap();
    assert_eq!(updated.cache_bytes, 0);
    let audits = k
        .db()
        .store()
        .audit_page(crate::repo::WS, "u", None, 20)
        .unwrap()
        .entries;
    assert!(
        audits
            .iter()
            .any(|a| a.action == "disk.reclaim" && a.detail["trigger"] == "item_action"),
        "{audits:?}"
    );
}

#[test]
fn disk_low_alert_opens_updates_handles_error_reclaims_defers_and_expires() {
    let k = Kit::with(|c| {
        c.disk = DiskPolicy {
            floor: 0,
            low: 0,
            idle_ms: i64::MAX,
            alert_bytes: Some(u64::MAX),
            item_warn_bytes: u64::MAX,
        };
    });
    steve_store::testkit::hub::mutations::seed_users(k.db().store()).unwrap();
    let owner = steve_modules::Caller {
        ws: crate::repo::WS.into(),
        me: "u".into(),
    };
    let (id1, dir1) = scratch_item(&k, "run");
    fs::create_dir_all(dir1.join("outputs")).unwrap();
    fs::write(dir1.join("outputs/keep.txt"), "keep\n").unwrap();

    // `disk_report()` is strictly read-only and must NOT open a `disk_low` card.
    let _ro_rep = k.core.disk_report().unwrap();
    assert!(
        k.db()
            .store()
            .decisions()
            .open(crate::repo::WS)
            .unwrap()
            .into_iter()
            .all(|d| d.subject_type != steve_types::DISK_LOW),
        "disk_report must remain strictly read-only"
    );

    k.core.sync_disk_alert_decision().unwrap();
    let open1 = k.db().store().decisions().open(crate::repo::WS).unwrap();
    let disk_cards: Vec<_> = open1
        .into_iter()
        .filter(|d| d.subject_type == steve_types::DISK_LOW)
        .collect();
    assert_eq!(disk_cards.len(), 1, "one low-disk card opens");
    let card = &disk_cards[0];
    assert_eq!(card.options, vec!["reclaim_all", "later"]);
    match card.question_template.as_ref() {
        Some(steve_types::DecisionPrompt::DiskLow { items, .. }) => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].item_id, steve_types::ItemId::from(id1.as_str()));
        }
        other => panic!("unexpected template: {other:?}"),
    }

    // Adding a second item updates the open card in place without creating duplicates.
    let (id2, dir2) = scratch_item(&k, "run");
    k.core.sync_disk_alert_decision().unwrap();
    let open2 = k.db().store().decisions().open(crate::repo::WS).unwrap();
    let disk_cards2: Vec<_> = open2
        .into_iter()
        .filter(|d| d.subject_type == steve_types::DISK_LOW)
        .collect();
    assert_eq!(disk_cards2.len(), 1);
    assert_eq!(disk_cards2[0].id, card.id);
    match disk_cards2[0].question_template.as_ref() {
        Some(steve_types::DecisionPrompt::DiskLow { items, .. }) => {
            assert_eq!(items.len(), 2);
            let ids: Vec<&str> = items.iter().map(|i| i.item_id.as_str()).collect();
            assert!(ids.contains(&id1.as_str()) && ids.contains(&id2.as_str()));
        }
        other => panic!("unexpected updated template: {other:?}"),
    }

    // Non-owner members must be rejected (403) before settling DISK_LOW.
    let member_err = k
        .core
        .decision_command(
            &steve_modules::Caller {
                ws: crate::repo::WS.into(),
                me: "member".into(),
            },
            &disk_cards2[0].id,
            Some(disk_cards2[0].revision),
            crate::DecisionCommand::Resolve {
                choice: "reclaim_all".into(),
                text: String::new(),
            },
        )
        .unwrap_err();
    assert!(matches!(
        member_err,
        crate::error::CoreError::Status(403, _)
    ));

    // If the colocated Node is unavailable, "reclaim_all" surfaces an error and leaves the card open.
    let no_node = crate::Core::new(
        k.db().clone(),
        k.rt.clone(),
        k.gw.clone(),
        k.core.config().clone(),
    );
    let err = no_node
        .decision_command(
            &owner,
            &disk_cards2[0].id,
            Some(disk_cards2[0].revision),
            crate::DecisionCommand::Resolve {
                choice: "reclaim_all".into(),
                text: String::new(),
            },
        )
        .unwrap_err();
    assert!(matches!(err, crate::error::CoreError::NoNodeAvailable(_)));
    assert_eq!(
        k.db().decision(&disk_cards2[0].id).unwrap().unwrap().status,
        steve_types::DecisionStatus::Open
    );

    // Resolving via "reclaim_all" cleans caches, preserves source/outputs, records audit, and settles card.
    let settled = k
        .core
        .decision_command(
            &owner,
            &disk_cards2[0].id,
            Some(disk_cards2[0].revision),
            crate::DecisionCommand::Resolve {
                choice: "reclaim_all".into(),
                text: String::new(),
            },
        )
        .unwrap();
    assert_eq!(settled.status, steve_types::DecisionStatus::Resolved);
    assert!(!dir1.join("target").exists() && !dir2.join("target").exists());
    assert!(dir1.join("report.md").exists() && dir1.join("outputs/keep.txt").exists());
    let audits = k
        .db()
        .store()
        .audit_page(crate::repo::WS, "u", None, 20)
        .unwrap()
        .entries;
    assert!(
        audits
            .iter()
            .any(|a| a.action == "disk.reclaim" && a.detail["trigger"] == "alert_card"),
        "{audits:?}"
    );

    // Selecting "later" defers re-opening during cooldown.
    let (_id3, dir3) = scratch_item(&k, "run");
    k.core.sync_disk_alert_decision().unwrap();
    let deferred_card = k
        .db()
        .store()
        .decisions()
        .open(crate::repo::WS)
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == steve_types::DISK_LOW)
        .unwrap();
    k.core
        .decision_command(
            &owner,
            &deferred_card.id,
            Some(deferred_card.revision),
            crate::DecisionCommand::Resolve {
                choice: "later".into(),
                text: String::new(),
            },
        )
        .unwrap();
    k.core.sync_disk_alert_decision().unwrap();
    assert!(
        k.db()
            .store()
            .decisions()
            .open(crate::repo::WS)
            .unwrap()
            .into_iter()
            .all(|d| d.subject_type != steve_types::DISK_LOW),
        "later deferral suppresses immediate re-alerting during cooldown"
    );
    assert!(dir3.join("target").exists());
}

#[test]
fn disk_low_alert_auto_expires_when_pressure_drops() {
    let k = Kit::with(|c| {
        c.disk = DiskPolicy {
            floor: 0,
            low: 0,
            idle_ms: i64::MAX,
            alert_bytes: Some(u64::MAX),
            item_warn_bytes: u64::MAX,
        };
    });
    let (_id, _dir) = scratch_item(&k, "run");
    let mut rep = k.core.disk_report().unwrap();
    k.core.sync_disk_alert_from_report(&rep).unwrap();
    assert!(
        k.db()
            .store()
            .decisions()
            .open(crate::repo::WS)
            .unwrap()
            .iter()
            .any(|d| d.subject_type == steve_types::DISK_LOW)
    );

    rep.alert_threshold = Some(0);
    k.core.sync_disk_alert_from_report(&rep).unwrap();
    assert!(
        k.db()
            .store()
            .decisions()
            .open(crate::repo::WS)
            .unwrap()
            .iter()
            .all(|d| d.subject_type != steve_types::DISK_LOW)
    );
}

#[test]
fn item_close_reclaims_scratch_artifacts_without_worktree_and_preserves_review_checkout() {
    let k = Kit::new();
    steve_store::testkit::hub::mutations::seed_users(k.db().store()).unwrap();
    let (sc_id, sc_dir) = scratch_item(&k, "done");
    fs::create_dir_all(sc_dir.join("outputs")).unwrap();
    fs::write(sc_dir.join("outputs/final.md"), "final\n").unwrap();
    let outcome = k.core.tidy_branch_outcome(&sc_id).unwrap();
    assert_eq!(outcome, crate::worktrees::TidyOutcome::Cleaned);
    assert!(!sc_dir.join("target").exists());
    assert!(sc_dir.join("report.md").exists());
    assert!(sc_dir.join("outputs/final.md").exists());

    // Review item sharing `.review/<hash>/checkout` must keep the shared checkout & target intact on close.
    let review_id = k.item("done", "收尾", None);
    let shared_co = k
        .core
        .config()
        .worktrees
        .join(steve_node_api::REVIEW_WORKTREES_SUBDIR)
        .join("abc123")
        .join("checkout");
    fs::create_dir_all(shared_co.join(".git")).unwrap();
    fs::create_dir_all(shared_co.join("target/debug")).unwrap();
    fs::write(shared_co.join("target/debug/shared.bin"), vec![1u8; 4096]).unwrap();
    let review_sc = k.core.config().scratch.join(&review_id);
    fs::create_dir_all(review_sc.join("target/debug")).unwrap();
    fs::write(review_sc.join("Cargo.toml"), "[package]\nname = \"rev\"\n").unwrap();
    fs::write(review_sc.join("target/debug/sc.bin"), vec![2u8; 4096]).unwrap();
    k.db()
        .item_patch(
            &review_id,
            patch![cwd: shared_co.to_string_lossy().to_string()],
        )
        .unwrap();

    let review_outcome = k.core.tidy_branch_outcome(&review_id).unwrap();
    assert_eq!(review_outcome, crate::worktrees::TidyOutcome::Cleaned);
    assert!(
        shared_co.join("target/debug/shared.bin").exists(),
        "shared review build stays"
    );
    assert!(
        !review_sc.join("target").exists(),
        "review item's scratch build cleaned"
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
            .any(|a| a.action == "disk.reclaim" && a.detail["trigger"] == "item_close"),
        "{audits:?}"
    );
}

#[test]
fn closed_unsubmitted_report_lists_unpushed_and_dirty_and_excludes_landed_and_waived() {
    let k = Kit::new();
    let _ng = k.wire_node_git();
    steve_store::testkit::hub::mutations::seed_users(k.db().store()).unwrap();
    let owner = steve_modules::Caller {
        ws: WS.into(),
        me: "u".into(),
    };
    k.db()
        .settings_set(
            WS,
            serde_json::json!({"accDefault": "auto"})
                .as_object()
                .unwrap(),
            "owner",
        )
        .unwrap();

    let base = k.home().join("unsubmitted-origin");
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

    let proj = k
        .db()
        .project_create(
            WS,
            "Inv",
            "",
            &local.to_string_lossy(),
            "git",
            true,
            Some("dev"),
            None,
        )
        .unwrap();

    let mk = |status: &str, tag: &str| {
        let id = k.item(
            status,
            if status == "run" { "执行" } else { "收尾" },
            Some(&proj.id),
        );
        let branch = format!("steve/{}-{}", id.to_lowercase(), tag);
        let wt = k.core.config().worktrees.join(&id);
        g(
            &local,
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
                patch![cwd: wt.to_string_lossy().to_string(), branch: branch.as_str()],
            )
            .unwrap();
        (id, branch, wt)
    };

    // 1. Closed item with an unpushed commit and no PR -> must be reported.
    let (id_unpushed, br_unpushed, wt_unpushed) = mk("done", "unpushed");
    fs::write(wt_unpushed.join("a.txt"), "a\n").unwrap();
    g(&wt_unpushed, &["add", "."]);
    g(&wt_unpushed, &["commit", "-q", "-m", "feat: keep me"]);

    // 2. Closed item whose branch is pushed, but worktree has uncommitted edits -> reported as DirtyWorktree.
    let (id_dirty, br_dirty, wt_dirty) = mk("done", "dirty");
    fs::write(wt_dirty.join("d.txt"), "d\n").unwrap();
    g(&wt_dirty, &["add", "."]);
    g(&wt_dirty, &["commit", "-q", "-m", "chore: pushed base"]);
    g(&wt_dirty, &["push", "-q", "-u", "origin", &br_dirty]);
    fs::write(wt_dirty.join("scratch.txt"), "dirty\n").unwrap();

    // 3. Closed item whose commit landed on moved origin/main -> excluded_landed.
    let (_id_landed, _br_landed, wt_landed) = mk("done", "landed");
    fs::write(wt_landed.join("l.txt"), "l\n").unwrap();
    g(&wt_landed, &["add", "."]);
    g(&wt_landed, &["commit", "-q", "-m", "fix: landed upstream"]);
    let landed_sha = g(&wt_landed, &["rev-parse", "HEAD"]);
    fs::write(seed.join("advance.txt"), "adv\n").unwrap();
    g(&seed, &["add", "."]);
    g(&seed, &["commit", "-q", "-m", "chore: advance main"]);
    g(
        &seed,
        &["fetch", "-q", &local.to_string_lossy(), &landed_sha],
    );
    g(&seed, &["cherry-pick", &landed_sha]);
    g(&seed, &["push", "-q", "origin", "main"]);
    g(&local, &["fetch", "-q", "origin"]);

    // 4. Item waived via owner `"discard"` on the exact head SHA -> excluded_waived.
    let (id_waived, _br_waived, wt_waived) = mk("run", "waived");
    let sid_waived = k.session(&id_waived, "idle");
    fs::write(wt_waived.join("w.txt"), "w\n").unwrap();
    g(&wt_waived, &["add", "."]);
    g(&wt_waived, &["commit", "-q", "-m", "wip: discard"]);
    let sess_waived = k.db().session(&sid_waived).unwrap().unwrap();
    let check = crate::runtime::Check {
        name: "unit".into(),
        passed: true,
        operated: false,
        scope: None,
    };
    k.core
        .tool_deliver(&sess_waived, "waived item", &[], &[check], &[])
        .unwrap();
    let card = k
        .db()
        .decisions_of_item(&id_waived)
        .unwrap()
        .into_iter()
        .find(|d| {
            d.status == steve_types::DecisionStatus::Open
                && d.subject_type == steve_types::UNPUSHED_COMMITS
        })
        .expect("unpushed decision card");
    k.core
        .decision_command(
            &owner,
            &card.id,
            Some(card.revision),
            crate::DecisionCommand::Resolve {
                choice: "discard".into(),
                text: "已废弃方案".into(),
            },
        )
        .unwrap();
    steve_runtime::testkit::eventually_blocking("discard closes waived item", || {
        k.phase(&id_waived) == "closed"
    });
    assert_eq!(k.phase(&id_waived), "closed");

    // 5. Active item with unpushed commit -> must NOT be in closed scan.
    let (id_active, _br_active, wt_active) = mk("run", "active");
    fs::write(wt_active.join("act.txt"), "act\n").unwrap();
    g(&wt_active, &["add", "."]);
    g(&wt_active, &["commit", "-q", "-m", "wip: still working"]);

    let rep = k.core.closed_unsubmitted_report().unwrap();
    assert_eq!(rep.scanned_items, 4, "{rep:?}");
    assert_eq!(rep.excluded_landed, 1, "{rep:?}");
    assert_eq!(rep.excluded_waived, 1, "{rep:?}");
    assert_eq!(rep.entries.len(), 2, "{rep:?}");

    let e_unpushed = rep
        .entries
        .iter()
        .find(|e| e.item == id_unpushed)
        .expect("unpushed entry");
    assert_eq!(
        e_unpushed.reason,
        workspace::ClosedUnsubmittedReason::UnpushedBranch
    );
    assert_eq!(e_unpushed.branch.as_deref(), Some(br_unpushed.as_str()));
    assert_eq!(e_unpushed.unpushed_commits, 1);

    let e_dirty = rep
        .entries
        .iter()
        .find(|e| e.item == id_dirty)
        .expect("dirty entry");
    assert_eq!(
        e_dirty.reason,
        workspace::ClosedUnsubmittedReason::DirtyWorktree
    );
    assert_eq!(e_dirty.dirty_untracked, 1);
    assert!(rep.entries.iter().all(|e| e.item != id_active));
}

#[test]
fn disk_low_isolates_workspaces_handles_empty_items_skipped_409_dismiss_cooldown_and_truncation() {
    use steve_store::decision_repo::DecisionChange;
    use steve_store::{DecisionRows, DecisionSource, NewDecision, NewWorkspace};
    use steve_types::{DecisionPrompt, DecisionStatus, DiskReclaimCandidate};

    let k = Kit::with(|c| {
        c.disk = DiskPolicy {
            floor: 0,
            low: 0,
            idle_ms: i64::MAX,
            alert_bytes: Some(u64::MAX),
            item_warn_bytes: 0, // P2-1: 0 disables item disk warnings.
        };
    });
    steve_store::testkit::hub::mutations::seed_users(k.db().store()).unwrap();
    let ws_b = k
        .db()
        .store()
        .workspaces()
        .create(
            &NewWorkspace {
                name: "Other".into(),
                description: None,
                item_prefix: Some("OB".into()),
            },
            "u",
        )
        .unwrap()
        .id;
    let owner_a = steve_modules::Caller {
        ws: WS.into(),
        me: "u".into(),
    };

    let (id_a, dir_a) = scratch_item(&k, "run");
    let id_b = k
        .db()
        .store()
        .items()
        .create(
            &ws_b,
            &steve_store::NewItem {
                title: "OtherWS".into(),
                goal: "OtherWS".into(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
                requested_by: None,
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member { id: "u".into() },
                },
            },
        )
        .unwrap()
        .unwrap()
        .id;
    let dir_b = k.core.config().scratch.join(&id_b);
    fs::create_dir_all(dir_b.join("target/debug")).unwrap();
    fs::write(dir_b.join("Cargo.toml"), "[package]\nname = \"b\"\n").unwrap();
    fs::write(dir_b.join("target/debug/b.bin"), vec![5u8; 64 * 1024]).unwrap();

    // P2-1: item_warn_bytes == 0 must never flag `exceeds_warn`.
    let _rep = k.core.disk_report().unwrap();
    assert!(!k.core.item_disk_usage(&id_a).unwrap().exceeds_warn);

    // P0-3a: Empty `items` must return 0 freed without touching any workspace's items.
    let (empty_card, _) = k
        .db()
        .store()
        .write(|w| {
            DecisionRows(w).open_in(&NewDecision {
                workspace_id: WS.into(),
                kind: "ask".into(),
                subject_type: steve_types::DISK_LOW.into(),
                subject_id: "dev:empty".into(),
                question: String::new(),
                question_template: Some(DecisionPrompt::DiskLow {
                    volume: "/".into(),
                    mount_point: "/".into(),
                    free_bytes: 1,
                    total_bytes: 100,
                    threshold_bytes: 50,
                    reclaimable_total_bytes: 0,
                    items: vec![],
                }),
                options: Some(vec!["reclaim_all".into(), "later".into()]),
                requested_by: "steve".into(),
                source: Some(DecisionSource::Revision {
                    revision: "disk_low:empty".into(),
                }),
                ..Default::default()
            })
        })
        .unwrap();
    let settled_empty = k
        .core
        .decision_command(
            &owner_a,
            &empty_card.id,
            Some(empty_card.revision),
            crate::DecisionCommand::Resolve {
                choice: "reclaim_all".into(),
                text: String::new(),
            },
        )
        .unwrap();
    assert_eq!(settled_empty.result["freed_bytes"], 0);
    assert!(
        dir_a.join("target").exists(),
        "empty disk_low must not reclaim ws_a"
    );
    assert!(
        dir_b.join("target").exists(),
        "empty disk_low must not reclaim ws_b"
    );

    // P0-3b: Cross-workspace item id embedded in ws_a's card must NOT reclaim ws_b's artifacts.
    let (xws_card, _) = k
        .db()
        .store()
        .write(|w| {
            DecisionRows(w).open_in(&NewDecision {
                workspace_id: WS.into(),
                kind: "ask".into(),
                subject_type: steve_types::DISK_LOW.into(),
                subject_id: "dev:xws".into(),
                question: String::new(),
                question_template: Some(DecisionPrompt::DiskLow {
                    volume: "/".into(),
                    mount_point: "/".into(),
                    free_bytes: 1,
                    total_bytes: 100,
                    threshold_bytes: 50,
                    reclaimable_total_bytes: 64 * 1024,
                    items: vec![DiskReclaimCandidate {
                        item_id: id_b.clone().into(),
                        title: "OtherWS".into(),
                        phase: "run".into(),
                        location: "scratch".into(),
                        reclaimable_bytes: 64 * 1024,
                        paths: vec!["target".into()],
                    }],
                }),
                options: Some(vec!["reclaim_all".into(), "later".into()]),
                requested_by: "steve".into(),
                source: Some(DecisionSource::Revision {
                    revision: "disk_low:xws".into(),
                }),
                ..Default::default()
            })
        })
        .unwrap();

    // P1-5: When `reclaiming == true` (skipped pass), return 409 and keep decision `Open`.
    k.core
        .0
        .reclaiming
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let busy_err = k
        .core
        .decision_command(
            &owner_a,
            &xws_card.id,
            Some(xws_card.revision),
            crate::DecisionCommand::Resolve {
                choice: "reclaim_all".into(),
                text: String::new(),
            },
        )
        .unwrap_err();
    k.core
        .0
        .reclaiming
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(busy_err, crate::error::CoreError::Status(409, _)));
    assert_eq!(
        k.db().decision(&xws_card.id).unwrap().unwrap().status,
        DecisionStatus::Open
    );

    let settled_xws = k
        .core
        .decision_command(
            &owner_a,
            &xws_card.id,
            Some(xws_card.revision),
            crate::DecisionCommand::Resolve {
                choice: "reclaim_all".into(),
                text: String::new(),
            },
        )
        .unwrap();
    assert_eq!(settled_xws.status, DecisionStatus::Resolved);
    assert_eq!(settled_xws.result["freed_bytes"], 0);
    assert!(
        dir_b.join("target/debug/b.bin").exists(),
        "ws_b item must stay untouched"
    );

    // P1-5: Dismiss enters 6h cooldown so next sync does not immediately reopen the alert.
    k.core.sync_disk_alert_decision().unwrap();
    let opened = k
        .db()
        .store()
        .decisions()
        .open(WS)
        .unwrap()
        .into_iter()
        .find(|d| d.subject_type == steve_types::DISK_LOW)
        .expect("disk_low opened");
    k.db()
        .store()
        .write(|w| {
            DecisionRows(w).apply(
                &opened,
                DecisionChange::Dismiss,
                &serde_json::json!({ "reason": "operator_dismissed" }),
                None,
            )
        })
        .unwrap();
    k.core.sync_disk_alert_decision().unwrap();
    assert!(
        k.db()
            .store()
            .decisions()
            .open(WS)
            .unwrap()
            .into_iter()
            .all(|d| d.subject_type != steve_types::DISK_LOW),
        "dismissed disk_low card must stay suppressed during cooldown"
    );

    // P1-5: >20 candidates truncate BEFORE summing `reclaimable_total_bytes`, and multi-volume
    // primary volumes do not mix worktree and scratch bytes across distinct volumes.
    let make_entry = |idx: usize, cache_bytes: u64| workspace::Entry {
        item: format!("IT-{idx:02}"),
        title: format!("Item {idx}"),
        workspace: WS.into(),
        phase: "执行".into(),
        archived: false,
        path: format!("/srv/wt/IT-{idx:02}"),
        branch: None,
        exists: true,
        busy: false,
        in_use: Some(false),
        bytes: cache_bytes,
        cache_bytes,
        caches: vec!["target".into()],
        updated: 0,
    };
    let wt_entries: Vec<_> = (0..25)
        .map(|i| make_entry(i, (i as u64 + 1) * 1000))
        .collect();
    let sc_entry = make_entry(99, 777_000);
    let synth = workspace::DiskReport {
        root: "/srv/wt".into(),
        free: Some(100),
        total: Some(100_000),
        pressure: Some(workspace::Pressure::Low),
        policy: DiskPolicy {
            floor: 0,
            low: 0,
            idle_ms: i64::MAX,
            alert_bytes: Some(500),
            item_warn_bytes: u64::MAX,
        },
        git: None,
        trash: 0,
        entries: wt_entries,
        scratch: vec![sc_entry],
        orphans: vec![],
        measured_at: 0,
        volume_id: Some("dev:wt".into()),
        mount_point: Some("/mnt/wt".into()),
        volume_name: Some("wt".into()),
        volumes: vec![
            steve_node_api::VolumeVitals {
                volume_id: "dev:wt".into(),
                name: "wt".into(),
                mount_point: "/mnt/wt".into(),
                free: 100,
                total: 100_000,
                inodes_free: None,
                is_primary: true,
                locations: vec![steve_node_api::VolumeLocation {
                    kind: steve_node_api::RootCategory::Worktrees,
                    path: Some("/srv/wt".into()),
                    count: 25,
                    bytes: Some(325_000),
                    reclaimable_bytes: Some(325_000),
                }],
            },
            steve_node_api::VolumeVitals {
                volume_id: "dev:sc".into(),
                name: "sc".into(),
                mount_point: "/mnt/sc".into(),
                free: 200,
                total: 100_000,
                inodes_free: None,
                is_primary: true,
                locations: vec![steve_node_api::VolumeLocation {
                    kind: steve_node_api::RootCategory::Scratch,
                    path: Some("/srv/sc".into()),
                    count: 1,
                    bytes: Some(777_000),
                    reclaimable_bytes: Some(777_000),
                }],
            },
        ],
        alert_threshold: Some(500),
    };
    k.core.sync_disk_alert_from_report(&synth).unwrap();
    let cards: Vec<_> = k
        .db()
        .store()
        .decisions()
        .open(WS)
        .unwrap()
        .into_iter()
        .filter(|d| d.subject_type == steve_types::DISK_LOW)
        .collect();
    let wt_card = cards
        .iter()
        .find(|d| d.subject_id == "dev:wt")
        .expect("dev:wt card");
    let sc_card = cards
        .iter()
        .find(|d| d.subject_id == "dev:sc")
        .expect("dev:sc card");
    match wt_card.question_template.as_ref() {
        Some(DecisionPrompt::DiskLow {
            reclaimable_total_bytes,
            items,
            ..
        }) => {
            assert_eq!(items.len(), 20);
            let sum: u64 = items.iter().map(|c| c.reclaimable_bytes).sum();
            assert_eq!(
                *reclaimable_total_bytes, sum,
                "total must match truncated top-20 sum"
            );
            assert!(
                items.iter().all(|c| c.item_id.as_str() != "IT-99"),
                "scratch volume must not mix into wt volume"
            );
        }
        other => panic!("unexpected wt card: {other:?}"),
    }
    match sc_card.question_template.as_ref() {
        Some(DecisionPrompt::DiskLow {
            reclaimable_total_bytes,
            items,
            ..
        }) => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].item_id.as_str(), "IT-99");
            assert_eq!(*reclaimable_total_bytes, 777_000);
        }
        other => panic!("unexpected sc card: {other:?}"),
    }
}

#[test]
fn review_checkout_close_dispatches_backend_branch_tidy_and_reclaim_item_uses_single_rpc() {
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct CountingHk {
        inspects: Mutex<usize>,
        reclaims: Mutex<usize>,
    }
    #[async_trait::async_trait]
    impl crate::workspace::NodeHousekeeping for CountingHk {
        async fn disk_inspect(
            &self,
            _req: steve_node_api::DiskInspectRequest,
        ) -> steve_node_api::ApiResult<steve_node_api::DiskInspectResponse> {
            *self.inspects.lock().unwrap() += 1;
            Ok(steve_node_api::DiskInspectResponse {
                free: Some(100),
                total: Some(1000),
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
            *self.reclaims.lock().unwrap() += 1;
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

    let hk = Arc::new(CountingHk::default());
    let k = Kit::with_housekeeping(hk.clone(), |_| {});
    let (id, _dir) = scratch_item(&k, "run");

    // P1-3: reclaim_item_artifacts must run a single disk_reclaim RPC with zero disk_inspect follow-up.
    let _ = k.core.reclaim_item_artifacts(&id, "u").unwrap();
    assert_eq!(*hk.reclaims.lock().unwrap(), 1);
    assert_eq!(*hk.inspects.lock().unwrap(), 0);

    // P1-1: closed review checkout with backend workspace dispatches tidy_workspace for branch cleanup.
    {
        let mut st = k.rt.st();
        st.makes_worktrees = true;
    }
    let repo_dir = k.dir.path().join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let proj = k
        .db()
        .project_create(
            WS,
            "RevProj",
            "",
            repo_dir.to_str().unwrap(),
            "git",
            true,
            None,
            None,
        )
        .unwrap();
    let rev_item = k.item("done", "收尾", Some(&proj.id));
    let shared_co = k
        .core
        .config()
        .worktrees
        .join(steve_node_api::REVIEW_WORKTREES_SUBDIR)
        .join("bucket123")
        .join("checkout");
    k.db()
        .item_patch(
            &rev_item,
            patch![cwd: shared_co.to_string_lossy().to_string(), branch: "steve/rev-branch"],
        )
        .unwrap();
    let sid = k.session(&rev_item, "ended");
    k.rt.st().node_made.insert(sid.clone());
    let outcome = k.core.tidy_branch_outcome(&rev_item).unwrap();
    assert_eq!(outcome, crate::worktrees::TidyOutcome::Dispatched);
    assert!(
        k.rt.st().tidies.iter().any(|(s, _)| s == &sid),
        "backend tidy must be dispatched for review checkout branch cleanup"
    );
}
