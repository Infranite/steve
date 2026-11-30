//! Workspace and scratch disk housekeeping on this Node.
//!
//! Measures worktrees, scratch directories, rebuildable caches, and orphans; prunes git worktree
//! metadata; reclaims closed worktrees and rebuildable caches via atomic rename into `.trash`
//! followed by background-safe deletion. The Hub supplies item state and disk thresholds; all
//! filesystem inspection, process detection, and git worktree operations stay on the Node.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use steve_node_api::*;
use steve_runtime::process::{BoundedOptions, BoundedStdin, CommandError, run_bounded};
use steve_toolchains::{ITEM_BUILD_DIR, Toolchains};

use crate::disk_cache::{
    ARTIFACT_SCAN_DEPTH, adjust_after_reclaim, invalidate_path, measure_dir_cached,
    measure_workspace_cached, record_scratch_volume, record_worktree_volume,
};
use crate::space;
use crate::workspace::{REVIEW_WORKTREES_SUBDIR, common_git_dir};

/// Where removed caches wait to be deleted, inside the worktrees directory (same volume: a rename).
const TRASH: &str = ".trash";
/// Reserved directory name for deliverables that must never be touched during artifact reclaim.
const OUTPUTS_DIR: &str = "outputs";
/// How long listing processes may take before treating them as unknown.
#[cfg(not(target_os = "linux"))]
const PS_DEADLINE: Duration = Duration::from_secs(10);
/// How long one read-only git command may take.
const GIT_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one mutating housekeeping git command (`worktree remove/prune`, `branch -d`) may take.
const GIT_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long waiting for the common `.git` worktree flock may take.
const WORKTREE_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum cached entries in the `landed` memo table.
const LANDED_MEMO_CAP: usize = 4096;

/// Reason codes reported in [`DiskKept::reason`] (localized by the Hub/Core edge).
pub const REASON_IN_USE: &str = "in_use";
pub const REASON_DIRTY: &str = "dirty";
pub const REASON_UNMERGED: &str = "unmerged";
pub const REASON_REMOVE_FAILED: &str = "remove_failed";
pub const REASON_UNKNOWN_STATE: &str = "unknown_state";

fn toolchains() -> &'static Toolchains {
    static DEFS: OnceLock<Toolchains> = OnceLock::new();
    DEFS.get_or_init(Toolchains::builtin)
}

fn reclaimable_names() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        toolchains()
            .reclaimable_names()
            .into_iter()
            .map(String::from)
            .collect()
    })
}

fn has_cachedir_tag(dir: &Path) -> bool {
    dir.join("CACHEDIR.TAG").is_file()
}

fn enclosing_git_root(dir: &Path, workspace_root: &Path) -> Option<PathBuf> {
    let mut cur = dir.parent();
    while let Some(c) = cur {
        if c.join(".git").exists() {
            return Some(c.to_path_buf());
        }
        if c == workspace_root {
            break;
        }
        cur = c.parent();
    }
    None
}

fn is_reclaimable_candidate(
    dir: &Path,
    workspace_root: &Path,
    item_build_dir: &Path,
    sibling_names: &[String],
) -> bool {
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return false;
    }
    if dir == item_build_dir {
        return false;
    }
    if dir.parent() == Some(item_build_dir) {
        return true;
    }
    let marked = has_cachedir_tag(dir);
    let name = dir.file_name().and_then(|n| n.to_str());
    let known = name.is_some_and(|n| reclaimable_names().iter().any(|k| k == n));
    if !marked && !known {
        return false;
    }
    if let Some(git_root) = enclosing_git_root(dir, workspace_root) {
        rebuildable(&git_root, dir)
    } else if marked {
        true
    } else {
        let refs: Vec<&str> = sibling_names.iter().map(String::as_str).collect();
        name.is_some_and(|n| toolchains().is_non_git_reclaimable(n, &refs))
    }
}

fn resolve_extra_artifact_paths(workspace_root: &Path, extra_paths: &[String]) -> Vec<PathBuf> {
    let Ok(base) = workspace_root.canonicalize() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in extra_paths {
        let trimmed = raw.trim().trim_start_matches("./").trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let rel = Path::new(trimmed);
        if rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            continue;
        }
        if matches!(
            rel.components().next(),
            Some(Component::Normal(first))
                if first == std::ffi::OsStr::new(".git")
                    || first == std::ffi::OsStr::new(OUTPUTS_DIR)
        ) {
            continue;
        }
        let candidate = base.join(rel);
        let Ok(real) = candidate.canonicalize() else {
            continue;
        };
        if real != base && real.starts_with(&base) && real.is_dir() {
            // Preserve mapping under `workspace_root` when symlink-normalized bases differ (e.g. /var vs /private/var).
            out.push(workspace_root.join(rel));
        }
    }
    out
}

/// Discovers reclaimable build artifact directories inside `workspace_root` using `steve-toolchains`
/// definitions, `CACHEDIR.TAG`, `.steve/build/<tool>`, and optional project-configured `extra_paths`.
/// Never descends into `.git`, `.review`, `.trash`, or `outputs`.
pub fn reclaimable_dirs(workspace_root: &Path, extra_paths: &[String]) -> Vec<PathBuf> {
    let item_build_dir = workspace_root.join(ITEM_BUILD_DIR);
    let mut found = BTreeSet::new();
    for p in resolve_extra_artifact_paths(workspace_root, extra_paths) {
        found.insert(p);
    }

    let mut todo = vec![(workspace_root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = todo.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut child_dirs = Vec::new();
        let mut all_names = Vec::new();
        for e in rd.flatten() {
            let name = e.file_name();
            let name_str = name.to_string_lossy().into_owned();
            all_names.push(name_str.clone());
            if e.file_type().is_ok_and(|t| t.is_dir())
                && name_str != ".git"
                && name_str != TRASH
                && name_str != REVIEW_WORKTREES_SUBDIR
                && !(depth == 0 && name_str == OUTPUTS_DIR)
            {
                child_dirs.push(e.path());
            }
        }
        for p in child_dirs {
            if is_reclaimable_candidate(&p, workspace_root, &item_build_dir, &all_names) {
                found.insert(p);
            } else if depth + 1 < ARTIFACT_SCAN_DEPTH {
                todo.push((p, depth + 1));
            }
        }
    }

    // Keep only outermost paths when nested directories are both matched.
    let mut result: Vec<PathBuf> = Vec::with_capacity(found.len());
    for p in found {
        if !result.iter().any(|parent| p.starts_with(parent)) {
            result.push(p);
        }
    }
    result
}

fn rebuildable(git_root: &Path, dir: &Path) -> bool {
    let Ok(rel) = dir.strip_prefix(git_root) else {
        return false;
    };
    let rel = rel.to_string_lossy();
    git_test(git_root, &["check-ignore", "-q", &format!("{rel}/")]).unwrap_or(false)
        && git_read(git_root, &["ls-files", "--", &rel]).is_ok_and(|o| o.is_empty())
}

pub fn cache_dirs(wt: &Path) -> Vec<PathBuf> {
    reclaimable_dirs(wt, &[])
}

pub fn scratch_cache_dirs(dir: &Path) -> Vec<PathBuf> {
    reclaimable_dirs(dir, &[])
}

/// Immediately moves reclaimable build artifacts inside `dir` to `trash` and deletes them,
/// returning freed sizes without deleting user source code or deliverables.
pub fn reclaim_workspace_artifacts(
    trash: &Path,
    item: &str,
    dir: &Path,
    extra_paths: &[String],
) -> Vec<DiskFreed> {
    if !dir.is_dir() {
        return Vec::new();
    }
    let targets = reclaimable_dirs(dir, extra_paths);
    if targets.is_empty() {
        return Vec::new();
    }
    let moved = to_trash(trash, item, dir, &targets);
    invalidate_path(dir);
    if moved.is_empty() {
        return Vec::new();
    }
    let freed = purge(trash);
    invalidate_path(trash);
    freed
}

pub fn space(dir: &Path) -> Option<(u64, u64)> {
    space::measure(dir).map(|s| (s.free, s.total))
}

fn dir_bytes(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut sum = fs::symlink_metadata(dir).map_or(0, |m| m.blocks() * 512);
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else {
                continue;
            };
            sum += m.blocks() * 512;
            if m.is_dir() {
                todo.push(e.path());
            }
        }
    }
    sum
}

pub fn process_dirs() -> Option<Vec<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        let mut out = vec![];
        for e in fs::read_dir("/proc").ok()?.flatten() {
            if e.file_name()
                .to_string_lossy()
                .bytes()
                .all(|b| b.is_ascii_digit())
                && let Ok(p) = fs::read_link(e.path().join("cwd"))
            {
                out.push(p);
            }
        }
        Some(out)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut cmd = Command::new("lsof");
        cmd.args(["-nP", "-w", "-d", "cwd", "-Fn"]);
        let out = run_bounded(
            &mut cmd,
            "lsof",
            BoundedOptions::capture("housekeeping_lsof", PS_DEADLINE),
        )
        .ok()?;
        // `lsof` exits non-zero when inspecting processes owned by other users fails while still
        // writing valid `n<path>` lines for this user's processes on stdout.
        let text = String::from_utf8_lossy(&out.stdout);
        let dirs: Vec<PathBuf> = text
            .lines()
            .filter_map(|l| l.strip_prefix('n'))
            .map(PathBuf::from)
            .collect();
        (!dirs.is_empty()).then_some(dirs)
    }
}

pub fn in_use(dir: &Path, procs: &[PathBuf]) -> bool {
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    procs.iter().any(|p| p.starts_with(&dir))
}

pub fn trash_dir(worktrees: &Path) -> PathBuf {
    worktrees.join(TRASH)
}

pub fn to_trash(trash: &Path, item: &str, wt: &Path, dirs: &[PathBuf]) -> Vec<String> {
    if dirs.is_empty() {
        return vec![];
    }
    let folder = trash.join(format!("{item}@{}", crate::now()));
    if let Err(e) = fs::create_dir_all(&folder) {
        tracing::warn!("trash {}: {e}", folder.display());
        return vec![];
    }
    let mut moved = vec![];
    for (n, d) in dirs.iter().enumerate() {
        let rel = d
            .strip_prefix(wt)
            .unwrap_or(d)
            .to_string_lossy()
            .to_string();
        let to = folder.join(format!("{n}-{}", rel.replace('/', "__")));
        match fs::rename(d, &to) {
            Ok(()) => moved.push(rel),
            Err(e) => tracing::warn!("move {} to trash: {e}", d.display()),
        }
    }
    if moved.is_empty() {
        let _ = fs::remove_dir(&folder);
    }
    moved
}

fn merge_freed(out: &mut Vec<DiskFreed>, added: Vec<DiskFreed>) {
    for f in added {
        match out.iter_mut().find(|x| x.item == f.item) {
            Some(existing) => {
                existing.bytes = existing.bytes.saturating_add(f.bytes);
                existing.caches.extend(f.caches);
            }
            None => out.push(f),
        }
    }
}

pub fn purge(trash: &Path) -> Vec<DiskFreed> {
    let mut out: Vec<DiskFreed> = vec![];
    let mut failed: Vec<PathBuf> = vec![];
    loop {
        let Ok(rd) = fs::read_dir(trash) else {
            break;
        };
        let next: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| !failed.contains(p))
            .collect();
        if next.is_empty() {
            break;
        }
        for folder in next {
            let name = folder
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            let item = name
                .split_once('@')
                .map_or(name.as_str(), |(i, _)| i)
                .to_string();
            let caches = fs::read_dir(&folder)
                .map(|rd| {
                    let mut c: Vec<String> = rd
                        .flatten()
                        .map(|e| {
                            let n = e.file_name().to_string_lossy().to_string();
                            n.split_once('-')
                                .map_or(n.clone(), |(_, r)| r.to_string())
                                .replace("__", "/")
                        })
                        .collect();
                    c.sort();
                    c
                })
                .unwrap_or_default();
            let bytes = dir_bytes(&folder);
            let gone = if folder.is_dir() {
                fs::remove_dir_all(&folder)
            } else {
                fs::remove_file(&folder)
            };
            if let Err(e) = gone {
                tracing::warn!("purge {}: {e}", folder.display());
                failed.push(folder);
                continue;
            }
            match out.iter_mut().find(|f| f.item == item) {
                Some(f) => {
                    f.bytes = f.bytes.saturating_add(bytes);
                    f.caches.extend(caches);
                }
                None => out.push(DiskFreed {
                    item,
                    caches,
                    bytes,
                }),
            }
        }
    }
    out
}

// ── local git helpers for housekeeping ──

fn git_cmd() -> Command {
    let mut c = Command::new("git");
    c.env("GIT_TERMINAL_PROMPT", "0");
    c
}

fn with_worktrees_lock<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    use std::os::fd::AsRawFd;
    let Some(common) = common_git_dir(dir) else {
        return f();
    };
    let Ok(file) = fs::File::open(common) else {
        return f();
    };
    let deadline = Instant::now() + WORKTREE_LOCK_TIMEOUT;
    let locked = loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break true;
        }
        let err = std::io::Error::last_os_error();
        if !matches!(
            err.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
        ) {
            break false;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let out = f();
    if locked {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    }
    out
}

fn run_git(
    dir: Option<&Path>,
    read_only: bool,
    args: &[&str],
    stdin: BoundedStdin<'_>,
    operation: &'static str,
    timeout: Duration,
) -> Result<Output, String> {
    let mut cmd = git_cmd();
    if read_only {
        cmd.env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1");
    }
    if let Some(dir) = dir {
        cmd.arg("-C").arg(dir);
    }
    cmd.args(args);
    run_bounded(
        &mut cmd,
        "git",
        BoundedOptions {
            stdin,
            ..BoundedOptions::capture(operation, timeout)
        },
    )
    .map_err(|err| match err {
        CommandError::TimedOut { .. } => format!("git {} timed out", args.join(" ")),
        other => other.to_string(),
    })
}

fn git_write(dir: &Path, args: &[&str]) -> Result<String, String> {
    let run = || {
        let out = run_git(
            Some(dir),
            false,
            args,
            BoundedStdin::Null,
            "housekeeping_git_write",
            GIT_WRITE_TIMEOUT,
        )?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if err.is_empty() {
                format!("git {} failed", args.join(" "))
            } else {
                err.chars().take(300).collect()
            })
        }
    };
    if matches!(args.first().copied(), Some("worktree" | "branch")) {
        with_worktrees_lock(dir, run)
    } else {
        run()
    }
}

fn git_read(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = run_git(
        Some(dir),
        true,
        args,
        BoundedStdin::Null,
        "housekeeping_git_read",
        GIT_READ_TIMEOUT,
    )?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("git {} failed", args.join(" "))
        } else {
            err.chars().take(300).collect()
        })
    }
}

fn git_test(dir: &Path, args: &[&str]) -> Result<bool, String> {
    let out = run_git(
        Some(dir),
        true,
        args,
        BoundedStdin::Null,
        "housekeeping_git_read",
        GIT_READ_TIMEOUT,
    )?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

fn git_version() -> Option<String> {
    let out = run_git(
        None,
        false,
        &["--version"],
        BoundedStdin::Null,
        "housekeeping_git_read",
        GIT_READ_TIMEOUT,
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let ver = text.split_whitespace().nth(2)?;
    let mut parts = ver.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next()?.parse().ok()?;
    Some(format!("{major}.{minor}"))
}

fn merge_base(dir: &Path, a: &str, b: &str) -> Result<Option<String>, String> {
    let out = run_git(
        Some(dir),
        true,
        &["merge-base", a, b],
        BoundedStdin::Null,
        "housekeeping_git_read",
        GIT_READ_TIMEOUT,
    )?;
    match out.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )),
        Some(1) if out.stderr.is_empty() => Ok(None),
        _ => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

fn patch_ids(dir: &Path, args: &[&str]) -> Result<Vec<(String, String)>, String> {
    let src = run_git(
        Some(dir),
        true,
        args,
        BoundedStdin::Null,
        "housekeeping_git_read",
        GIT_READ_TIMEOUT,
    )?;
    if !src.status.success() {
        return Err(format!("git {} failed", args.first().unwrap_or(&"")));
    }
    let ids = run_git(
        Some(dir),
        true,
        &["patch-id", "--stable"],
        BoundedStdin::Bytes(&src.stdout),
        "housekeeping_git_read",
        GIT_READ_TIMEOUT,
    )?;
    if !ids.status.success() {
        return Err(format!("git {} failed", args.first().unwrap_or(&"")));
    }
    Ok(String::from_utf8_lossy(&ids.stdout)
        .lines()
        .filter_map(|l| {
            let mut p = l.split_whitespace();
            Some((p.next()?.to_string(), p.next()?.to_string()))
        })
        .collect())
}

fn landed_uncached(dir: &Path, head: &str, up: &str) -> Result<bool, String> {
    if git_test(dir, &["merge-base", "--is-ancestor", head, up])? {
        return Ok(true);
    }
    let Some(mb) = merge_base(dir, head, up)? else {
        return Ok(false);
    };
    let range = format!("{mb}..{up}");
    let upstream = patch_ids(dir, &["log", "--no-merges", "-p", "--no-color", &range])?;
    let has = |pid: &str| upstream.iter().any(|(p, _)| p == pid);
    let cherry = git_read(dir, &["cherry", up, head])?;
    if !cherry.is_empty() && cherry.lines().all(|l| l.starts_with('-')) {
        let tip = patch_ids(
            dir,
            &["show", "-p", "--no-color", "--format=commit %H", head],
        )?;
        if tip.first().is_some_and(|(p, _)| has(p)) {
            return Ok(true);
        }
    }
    let all = patch_ids(dir, &["diff-tree", "-p", "--no-color", &mb, head])?;
    Ok(all.first().is_some_and(|(p, _)| has(p)))
}

fn landed(repo: &Path, branch: &str, base: &str) -> bool {
    type Memo = HashMap<(PathBuf, String, String), bool>;
    static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();
    let head = format!("refs/heads/{branch}");
    let (Ok(tip), Ok(at)) = (
        git_read(repo, &["rev-parse", "--verify", "--quiet", &head]),
        git_read(repo, &["rev-parse", "--verify", "--quiet", base]),
    ) else {
        return false;
    };
    let key = (repo.to_path_buf(), tip, at);
    let memo = MEMO.get_or_init(Default::default);
    if let Some(v) = memo.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return *v;
    }
    let Ok(v) = landed_uncached(repo, &head, base) else {
        return false;
    };
    let mut m = memo.lock().unwrap_or_else(|e| e.into_inner());
    if m.len() > LANDED_MEMO_CAP {
        m.clear();
    }
    m.insert(key, v);
    v
}

fn default_base(repo: &Path) -> &'static str {
    if git_read(
        repo,
        &["rev-parse", "--verify", "--quiet", "refs/heads/main"],
    )
    .is_ok()
    {
        "main"
    } else if git_read(
        repo,
        &["rev-parse", "--verify", "--quiet", "refs/heads/master"],
    )
    .is_ok()
    {
        "master"
    } else {
        "HEAD"
    }
}

fn is_git(dir: &Path) -> bool {
    git_read(dir, &["rev-parse", "--is-inside-work-tree"]).is_ok()
}

fn branch_inspect(repo: &Path, branch: &str) -> (Option<bool>, Option<String>) {
    if repo.as_os_str().is_empty() || branch.is_empty() || !is_git(repo) {
        return (None, None);
    }
    let head_ref = format!("refs/heads/{branch}");
    match git_read(repo, &["rev-parse", "--short", &head_ref]) {
        Ok(short_sha) => {
            let base = default_base(repo);
            let merged = git_read(repo, &["merge-base", "--is-ancestor", &head_ref, base]).is_ok();
            (Some(merged), Some(short_sha))
        }
        Err(_) => (Some(false), None),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WorktreeTidy {
    Removed,
    Dirty(String),
    Failed(String),
    Absent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BranchTidy {
    Deleted,
    KeptUnmerged { short_sha: Option<String> },
    KeptDueToWorktree,
    DeleteFailed(String),
    Absent,
}

fn tidy_worktree(
    repo: &Path,
    worktree: &Path,
    branch: Option<&str>,
    base: &str,
) -> (WorktreeTidy, BranchTidy) {
    let branch_info = branch.map(|b| {
        let head_ref = format!("refs/heads/{b}");
        let exists = git_read(repo, &["rev-parse", "--verify", "--quiet", &head_ref]).is_ok();
        let merged =
            exists && git_read(repo, &["merge-base", "--is-ancestor", &head_ref, base]).is_ok();
        let _ = exists && (merged || landed(repo, b, base));
        (b, head_ref, exists, merged)
    });
    let mut wt = WorktreeTidy::Absent;
    if worktree.exists() {
        wt = match git_write(repo, &["worktree", "remove", &worktree.to_string_lossy()]) {
            Ok(_) => WorktreeTidy::Removed,
            Err(err) => {
                let dirty =
                    git_read(worktree, &["status", "--porcelain"]).is_ok_and(|out| !out.is_empty());
                if dirty {
                    WorktreeTidy::Dirty(err)
                } else {
                    WorktreeTidy::Failed(err)
                }
            }
        };
    }
    let br = match branch_info {
        Some((b, head_ref, true, merged)) => {
            if matches!(wt, WorktreeTidy::Dirty(_) | WorktreeTidy::Failed(_)) {
                BranchTidy::KeptDueToWorktree
            } else if merged {
                match git_write(repo, &["branch", "-d", b]) {
                    Ok(_) => BranchTidy::Deleted,
                    Err(err) => BranchTidy::DeleteFailed(err),
                }
            } else {
                let short_sha = git_read(repo, &["rev-parse", "--short", &head_ref]).ok();
                BranchTidy::KeptUnmerged { short_sha }
            }
        }
        _ => BranchTidy::Absent,
    };
    (wt, br)
}

// ── RPC entry points ──

pub fn disk_inspect(req: &DiskInspectRequest) -> DiskInspectResponse {
    let started = Instant::now();
    let mode_label = match req.mode {
        DiskInspectMode::Full => "full",
        DiskInspectMode::BranchOnly => "branch_only",
        DiskInspectMode::ExistenceOnly => "existence_only",
    };

    if req.mode == DiskInspectMode::BranchOnly {
        let entries = req
            .entries
            .iter()
            .map(|target| {
                let (branch_merged, branch_head) =
                    branch_inspect(Path::new(&target.repo), &target.branch);
                DiskEntryMeasure {
                    item: target.item.clone(),
                    branch_merged,
                    branch_head,
                    ..Default::default()
                }
            })
            .collect();
        metrics::histogram!(
            "steve_node_disk_inspect_duration_seconds",
            "mode" => mode_label
        )
        .record(started.elapsed().as_secs_f64());
        return DiskInspectResponse {
            entries,
            ..Default::default()
        };
    }

    let root = PathBuf::from(&req.worktrees_root);
    let procs = if req.entries.is_empty() && req.scratch.is_empty() {
        None
    } else {
        process_dirs()
    };

    if req.mode == DiskInspectMode::ExistenceOnly {
        let map_existence = |target: &DiskInspectTarget, check_branch: bool| -> DiskEntryMeasure {
            let (branch_merged, branch_head) = if check_branch {
                branch_inspect(Path::new(&target.repo), &target.branch)
            } else {
                (None, None)
            };
            let wt = Path::new(&target.path);
            let exists = wt.is_dir();
            DiskEntryMeasure {
                item: target.item.clone(),
                exists,
                in_use: exists
                    .then(|| procs.as_deref().map(|p| in_use(wt, p)))
                    .flatten(),
                branch_merged,
                branch_head,
                ..Default::default()
            }
        };
        let entries = req.entries.iter().map(|t| map_existence(t, true)).collect();
        let scratch = req
            .scratch
            .iter()
            .map(|t| map_existence(t, false))
            .collect();
        let sp = space::measure(&root);
        metrics::histogram!(
            "steve_node_disk_inspect_duration_seconds",
            "mode" => mode_label
        )
        .record(started.elapsed().as_secs_f64());
        return DiskInspectResponse {
            free: sp.as_ref().map(|s| s.free),
            total: sp.as_ref().map(|s| s.total),
            volume_id: sp.as_ref().map(|s| s.volume_id.clone()),
            mount_point: sp.as_ref().map(|s| s.mount_point.clone()),
            volume_name: sp.as_ref().map(|s| s.volume_name.clone()),
            entries,
            scratch,
            ..Default::default()
        };
    }

    let measure_entry = |target: &DiskInspectTarget, in_scratch: bool| -> DiskEntryMeasure {
        let (branch_merged, branch_head) = if !in_scratch {
            branch_inspect(Path::new(&target.repo), &target.branch)
        } else {
            (None, None)
        };
        let wt = Path::new(&target.path);
        if !wt.is_dir() {
            return DiskEntryMeasure {
                item: target.item.clone(),
                branch_merged,
                branch_head,
                ..Default::default()
            };
        }
        let measured =
            measure_workspace_cached(wt, &target.extra_artifact_paths, reclaimable_dirs, true);
        DiskEntryMeasure {
            item: target.item.clone(),
            exists: true,
            bytes: measured.bytes,
            cache_bytes: measured.cache_bytes,
            caches: measured.caches,
            in_use: procs.as_deref().map(|p| in_use(wt, p)),
            branch_merged,
            branch_head,
        }
    };
    let entries: Vec<DiskEntryMeasure> = req
        .entries
        .iter()
        .map(|t| measure_entry(t, false))
        .collect();
    let scratch: Vec<DiskEntryMeasure> =
        req.scratch.iter().map(|t| measure_entry(t, true)).collect();
    let known: BTreeSet<PathBuf> = req.entries.iter().map(|e| PathBuf::from(&e.path)).collect();
    let mut orphans = vec![];
    if let Ok(rd) = fs::read_dir(&root) {
        for d in rd.flatten() {
            let p = d.path();
            let name = d.file_name();
            if name == TRASH || name == REVIEW_WORKTREES_SUBDIR || !p.is_dir() || known.contains(&p)
            {
                continue;
            }
            orphans.push(DiskOrphan {
                path: p.to_string_lossy().into_owned(),
                bytes: measure_dir_cached(&p),
            });
        }
    }
    orphans.sort_by(|a, b| a.path.cmp(&b.path));
    let trash_bytes = measure_dir_cached(&trash_dir(&root));
    let sp = space::measure(&root);
    let wt_bytes: u64 = entries
        .iter()
        .filter(|e| e.exists)
        .map(|e| e.bytes)
        .sum::<u64>()
        + orphans.iter().map(|o| o.bytes).sum::<u64>();
    let wt_cache: u64 = entries
        .iter()
        .filter(|e| e.exists)
        .map(|e| e.cache_bytes)
        .sum();
    let wt_count = entries.iter().filter(|e| e.exists).count() as u32;

    let sc_bytes: u64 = scratch.iter().filter(|e| e.exists).map(|e| e.bytes).sum();
    let sc_cache: u64 = scratch
        .iter()
        .filter(|e| e.exists)
        .map(|e| e.cache_bytes)
        .sum();
    let sc_count = scratch.iter().filter(|e| e.exists).count() as u32;

    let mut volumes_map: BTreeMap<String, VolumeVitals> = BTreeMap::new();
    if let Some(ref s) = sp {
        record_worktree_volume(&s.volume_id, wt_bytes, wt_cache, trash_bytes);
        let mut locations = Vec::new();
        if wt_count > 0 || wt_bytes > 0 {
            locations.push(VolumeLocation {
                kind: RootCategory::Worktrees,
                path: Some(req.worktrees_root.clone()),
                count: wt_count,
                bytes: Some(wt_bytes),
                reclaimable_bytes: Some(wt_cache),
            });
        }
        if trash_bytes > 0 {
            locations.push(VolumeLocation {
                kind: RootCategory::Trash,
                path: Some(trash_dir(&root).to_string_lossy().into_owned()),
                count: 1,
                bytes: Some(trash_bytes),
                reclaimable_bytes: Some(trash_bytes),
            });
        }
        volumes_map.insert(
            s.volume_id.clone(),
            VolumeVitals {
                volume_id: s.volume_id.clone(),
                name: s.volume_name.clone(),
                mount_point: s.mount_point.clone(),
                free: s.free,
                total: s.total,
                inodes_free: s.inodes_free,
                is_primary: true,
                locations,
            },
        );
    }

    let scratch_sp = req
        .scratch_root
        .as_deref()
        .map(Path::new)
        .and_then(space::measure);
    if let Some(ss) = scratch_sp.as_ref().or(sp.as_ref()) {
        record_scratch_volume(&ss.volume_id, sc_bytes, sc_cache);
        let vol = volumes_map
            .entry(ss.volume_id.clone())
            .or_insert_with(|| VolumeVitals {
                volume_id: ss.volume_id.clone(),
                name: ss.volume_name.clone(),
                mount_point: ss.mount_point.clone(),
                free: ss.free,
                total: ss.total,
                inodes_free: ss.inodes_free,
                is_primary: true,
                locations: Vec::new(),
            });
        if sc_count > 0 || sc_bytes > 0 {
            vol.locations.push(VolumeLocation {
                kind: RootCategory::Scratch,
                path: req.scratch_root.clone(),
                count: sc_count,
                bytes: Some(sc_bytes),
                reclaimable_bytes: Some(sc_cache),
            });
        }
    }

    let volumes: Vec<VolumeVitals> = volumes_map.into_values().collect();
    metrics::histogram!(
        "steve_node_disk_inspect_duration_seconds",
        "mode" => mode_label
    )
    .record(started.elapsed().as_secs_f64());

    DiskInspectResponse {
        free: sp.as_ref().map(|s| s.free),
        total: sp.as_ref().map(|s| s.total),
        git: git_version(),
        trash: trash_bytes,
        entries,
        scratch,
        orphans,
        volume_id: sp.as_ref().map(|s| s.volume_id.clone()),
        mount_point: sp.as_ref().map(|s| s.mount_point.clone()),
        volume_name: sp.as_ref().map(|s| s.volume_name.clone()),
        volumes,
    }
}

pub fn disk_reclaim(req: &DiskReclaimRequest) -> DiskReclaimResponse {
    let root = PathBuf::from(&req.worktrees_root);
    let trash = trash_dir(&root);
    let measure_root = || space::measure(&root);
    let free = || measure_root().map(|s| s.free);
    let free_before = free();
    let mut freed = purge(&trash);
    let mut removed = Vec::new();
    let mut kept = Vec::new();
    let mut deleted_branches = Vec::new();
    let mut kept_branches = Vec::new();
    let mut branch_delete_failed = Vec::new();
    let mut absent_deleted_branches = Vec::new();
    let mut absent_branch_delete_failed = Vec::new();
    let procs = process_dirs();

    for path in &req.git_projects {
        let p = Path::new(path);
        if p.is_dir()
            && let Err(e) = git_write(p, &["worktree", "prune"])
        {
            tracing::warn!("worktree prune {}: {e}", p.display());
        }
    }

    for c in &req.closed_worktrees {
        let wt = Path::new(&c.path);
        let wt_exists = wt.exists();
        if wt_exists && procs.as_deref().is_some_and(|p| in_use(wt, p)) {
            kept.push(DiskKept {
                item: c.item.clone(),
                reason: REASON_IN_USE.into(),
                detail: None,
            });
            continue;
        }
        // Reclaim build artifacts first so even dirty/unmerged/kept worktrees shed multi-GB build outputs.
        if wt_exists {
            let _ = to_trash(
                &trash,
                &c.item,
                wt,
                &reclaimable_dirs(wt, &c.extra_artifact_paths),
            );
            merge_freed(&mut freed, purge(&trash));
            invalidate_path(wt);
        }
        if c.repo.is_empty() {
            if wt_exists {
                kept.push(DiskKept {
                    item: c.item.clone(),
                    reason: REASON_REMOVE_FAILED.into(),
                    detail: Some("project not found".into()),
                });
            }
            continue;
        }
        let repo = Path::new(&c.repo);
        if !is_git(repo) {
            if wt_exists {
                kept.push(DiskKept {
                    item: c.item.clone(),
                    reason: REASON_REMOVE_FAILED.into(),
                    detail: Some(format!("project repository is unavailable: {}", c.repo)),
                });
            }
            continue;
        }
        let branch = if !c.branch.is_empty() {
            Some(c.branch.clone())
        } else if wt_exists {
            git_read(wt, &["symbolic-ref", "--short", "HEAD"])
                .ok()
                .filter(|b| b.starts_with("steve/"))
        } else {
            None
        };
        let base = default_base(repo);
        let (wt_res, br_res) = tidy_worktree(repo, wt, branch.as_deref(), base);
        invalidate_path(wt);
        let branch_name = branch.unwrap_or_default();
        match (wt_res, br_res) {
            (WorktreeTidy::Removed, BranchTidy::Deleted) => {
                removed.push(c.item.clone());
                deleted_branches.push((c.item.clone(), branch_name));
            }
            (WorktreeTidy::Removed, BranchTidy::KeptUnmerged { short_sha }) => {
                removed.push(c.item.clone());
                kept_branches.push((
                    c.item.clone(),
                    c.path.clone(),
                    branch_name,
                    short_sha.unwrap_or_default(),
                ));
            }
            (WorktreeTidy::Removed, BranchTidy::DeleteFailed(err)) => {
                removed.push(c.item.clone());
                branch_delete_failed.push((c.item.clone(), branch_name, err));
            }
            (WorktreeTidy::Removed, _) => {
                removed.push(c.item.clone());
            }
            (WorktreeTidy::Dirty(err), _) => {
                kept.push(DiskKept {
                    item: c.item.clone(),
                    reason: REASON_DIRTY.into(),
                    detail: Some(err),
                });
            }
            (WorktreeTidy::Failed(err), _) => {
                kept.push(DiskKept {
                    item: c.item.clone(),
                    reason: REASON_REMOVE_FAILED.into(),
                    detail: Some(err),
                });
            }
            (WorktreeTidy::Absent, BranchTidy::Deleted) => {
                absent_deleted_branches.push((c.item.clone(), branch_name));
            }
            (WorktreeTidy::Absent, BranchTidy::DeleteFailed(err)) => {
                absent_branch_delete_failed.push((c.item.clone(), branch_name, err));
            }
            (WorktreeTidy::Absent, _) => {}
        }
    }
    merge_freed(&mut freed, purge(&trash));

    let mut reclaim_artifacts_for = |targets: &[ReclaimCacheTarget]| {
        for c in targets {
            let dir = Path::new(&c.path);
            if !dir.is_dir() || procs.as_deref().is_some_and(|p| in_use(dir, p)) {
                continue;
            }
            let dirs = reclaimable_dirs(dir, &c.extra_artifact_paths);
            let moved = to_trash(&trash, &c.item, dir, &dirs);
            if !moved.is_empty() {
                merge_freed(&mut freed, purge(&trash));
                invalidate_path(dir);
            }
        }
    };

    // Always reclaim closed items' scratch build artifacts (preserving source & deliveries).
    reclaim_artifacts_for(&req.closed_scratch);
    // Always reclaim explicitly requested item artifact targets (alert card / manual action).
    reclaim_artifacts_for(&req.artifact_targets);

    for c in &req.idle_worktrees {
        if free().is_none_or(|f| f >= req.low_bytes) {
            break;
        }
        let wt = Path::new(&c.path);
        if !wt.is_dir() || procs.as_deref().is_none_or(|p| in_use(wt, p)) {
            continue;
        }
        let moved = to_trash(
            &trash,
            &c.item,
            wt,
            &reclaimable_dirs(wt, &c.extra_artifact_paths),
        );
        if !moved.is_empty() {
            merge_freed(&mut freed, purge(&trash));
            invalidate_path(wt);
        }
    }

    if free().is_some_and(|f| f < req.low_bytes) {
        for c in &req.ended_scratch {
            if free().is_none_or(|f| f >= req.low_bytes) {
                break;
            }
            let dir = Path::new(&c.path);
            if !dir.is_dir() || procs.as_deref().is_none_or(|p| in_use(dir, p)) {
                continue;
            }
            let moved = to_trash(
                &trash,
                &c.item,
                dir,
                &reclaimable_dirs(dir, &c.extra_artifact_paths),
            );
            if !moved.is_empty() {
                merge_freed(&mut freed, purge(&trash));
                invalidate_path(dir);
            }
        }
    }

    invalidate_path(&trash);
    let total_freed: u64 = freed.iter().map(|f| f.bytes).sum();
    let sp_after = measure_root();
    if let Some(ref sp) = sp_after {
        adjust_after_reclaim(&sp.volume_id, total_freed);
    }
    if let Some(sc_sp) = req
        .scratch_root
        .as_deref()
        .map(Path::new)
        .and_then(space::measure)
    {
        adjust_after_reclaim(&sc_sp.volume_id, total_freed);
    }
    if total_freed > 0 {
        metrics::counter!("steve_node_disk_reclaim_bytes_total").increment(total_freed);
    }

    DiskReclaimResponse {
        free_before,
        free_after: sp_after.map(|s| s.free),
        freed,
        removed,
        kept,
        deleted_branches,
        kept_branches,
        branch_delete_failed,
        absent_deleted_branches,
        absent_branch_delete_failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_only_inspect_skips_dir_traversal_and_orphans() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_root = tmp.path().join("worktrees");
        let orphan = wt_root.join("ORPHAN-1");
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("big.bin"), vec![1u8; 65_536]).unwrap();

        let resp = disk_inspect(&DiskInspectRequest {
            worktrees_root: wt_root.to_string_lossy().into_owned(),
            entries: vec![DiskInspectTarget {
                item: "".into(),
                path: "".into(),
                repo: "".into(),
                branch: "".into(),
                extra_artifact_paths: vec![],
            }],
            scratch: vec![],
            mode: DiskInspectMode::BranchOnly,
            scratch_root: None,
        });
        assert!(resp.orphans.is_empty(), "BranchOnly must not scan orphans");
        assert_eq!(resp.trash, 0);
        assert_eq!(resp.entries.len(), 1);
        assert_eq!(resp.entries[0].bytes, 0);
    }

    #[test]
    fn closed_scratch_reclaims_cachedir_and_extra_paths_unconditionally_preserving_outputs() {
        let tmp = tempfile::tempdir().unwrap();
        let wt_root = tmp.path().join("worktrees");
        let sc_root = tmp.path().join("scratch");
        let item_sc = sc_root.join("ST-CLOSED");
        let custom_target = item_sc.join("wt/pr-712/target-717");
        let nested_target = item_sc.join("repo/hub-rs/target");
        let custom_extra = item_sc.join("dist-cache/bundle");
        let src_file = item_sc.join("repo/src/lib.rs");
        let delivery = item_sc.join("outputs/report.md");

        std::fs::create_dir_all(&wt_root).unwrap();
        std::fs::create_dir_all(&custom_target).unwrap();
        std::fs::create_dir_all(&nested_target).unwrap();
        std::fs::create_dir_all(&custom_extra).unwrap();
        std::fs::create_dir_all(src_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(delivery.parent().unwrap()).unwrap();

        std::fs::write(
            custom_target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        std::fs::write(custom_target.join("obj.rlib"), vec![7u8; 16_384]).unwrap();
        std::fs::write(
            nested_target.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        std::fs::write(nested_target.join("debug.bin"), vec![9u8; 16_384]).unwrap();
        std::fs::write(custom_extra.join("chunk.js"), vec![3u8; 8_192]).unwrap();
        std::fs::write(&src_file, "pub fn ok() {}\n").unwrap();
        std::fs::write(&delivery, "# Final Report\n").unwrap();

        // low_bytes = 0 means free space is far above threshold, yet closed_scratch still reclaims.
        let resp = disk_reclaim(&DiskReclaimRequest {
            worktrees_root: wt_root.to_string_lossy().into_owned(),
            scratch_root: Some(sc_root.to_string_lossy().into_owned()),
            closed_scratch: vec![ReclaimCacheTarget {
                item: "ST-CLOSED".into(),
                path: item_sc.to_string_lossy().into_owned(),
                extra_artifact_paths: vec![
                    "dist-cache/bundle".into(),
                    "/etc/passwd".into(),
                    "../escape".into(),
                ],
            }],
            low_bytes: 0,
            ..Default::default()
        });

        let freed: u64 = resp.freed.iter().map(|f| f.bytes).sum();
        assert!(
            freed >= 32_768,
            "expected build artifacts reclaimed, got {freed}"
        );
        assert!(!custom_target.exists());
        assert!(!nested_target.exists());
        assert!(!custom_extra.exists());
        assert!(src_file.is_file(), "source file must be preserved");
        assert!(delivery.is_file(), "outputs delivery must be preserved");
    }
}
