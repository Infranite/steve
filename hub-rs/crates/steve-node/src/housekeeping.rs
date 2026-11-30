//! Workspace and scratch disk housekeeping on this Node.
//!
//! Measures worktrees, scratch directories, rebuildable caches, and orphans; prunes git worktree
//! metadata; reclaims closed worktrees and rebuildable caches via atomic rename into `.trash`
//! followed by background-safe deletion. The Hub supplies item state and disk thresholds; all
//! filesystem inspection, process detection, and git worktree operations stay on the Node.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use steve_node_api::*;
use steve_runtime::process::{BoundedOptions, BoundedStdin, CommandError, run_bounded};
use steve_toolchains::ITEM_BUILD_DIR;

use crate::space;
use crate::workspace::common_git_dir;

/// Where removed caches wait to be deleted, inside the worktrees directory (same volume: a rename).
const TRASH: &str = ".trash";
/// How deep caches are looked for (`hub-rs/target`, `web/node_modules`).
const CACHE_DEPTH: usize = 4;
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

fn cache_names() -> &'static [String] {
    static NAMES: OnceLock<Vec<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        steve_toolchains::Toolchains::builtin()
            .disposable_names()
            .into_iter()
            .map(String::from)
            .collect()
    })
}

fn is_disposable_dir(dir: &Path, workspace_root: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
        && (dir
            .parent()
            .is_some_and(|p| p == workspace_root.join(ITEM_BUILD_DIR))
            || cache_names()
                .iter()
                .any(|n| dir.file_name().is_some_and(|name| name == n.as_str()))
            || dir.join("CACHEDIR.TAG").is_file())
}

fn marked_caches(wt: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    let mut todo = vec![(wt.to_path_buf(), 0)];
    while let Some((dir, depth)) = todo.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            if !e.file_type().is_ok_and(|t| t.is_dir()) || e.file_name() == ".git" {
                continue;
            }
            let p = e.path();
            if is_disposable_dir(&p, wt) {
                found.push(p);
            } else if depth + 1 < CACHE_DEPTH {
                todo.push((p, depth + 1));
            }
        }
    }
    found.sort();
    found
}

fn rebuildable(wt: &Path, dir: &Path) -> bool {
    let Ok(rel) = dir.strip_prefix(wt) else {
        return false;
    };
    let rel = rel.to_string_lossy();
    git_test(wt, &["check-ignore", "-q", &format!("{rel}/")]).unwrap_or(false)
        && git_read(wt, &["ls-files", "--", &rel]).is_ok_and(|o| o.is_empty())
}

pub fn cache_dirs(wt: &Path) -> Vec<PathBuf> {
    let mut found = marked_caches(wt);
    found.retain(|p| rebuildable(wt, p));
    found
}

pub fn scratch_cache_dirs(dir: &Path) -> Vec<PathBuf> {
    marked_caches(dir)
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

fn run_git_env(
    dir: Option<&Path>,
    read_only: bool,
    args: &[&str],
    env: &[(&str, &str)],
    stdin: BoundedStdin<'_>,
    operation: &'static str,
    timeout: Duration,
) -> Result<Output, String> {
    let mut cmd = git_cmd();
    if read_only {
        cmd.env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1");
    }
    for (k, v) in env {
        cmd.env(k, v);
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

fn run_git(
    dir: Option<&Path>,
    read_only: bool,
    args: &[&str],
    stdin: BoundedStdin<'_>,
    operation: &'static str,
    timeout: Duration,
) -> Result<Output, String> {
    run_git_env(dir, read_only, args, &[], stdin, operation, timeout)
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

#[derive(Debug, Default)]
struct UnsubmittedBranchInfo {
    branch_head: Option<String>,
    unpushed_commits: Option<u32>,
    branch_landed: Option<bool>,
    has_remotes: Option<bool>,
    unpushed_subjects: Vec<String>,
    files_changed: Option<u32>,
    insertions: Option<u64>,
    deletions: Option<u64>,
}

#[derive(Debug, Clone)]
struct RepoRemoteInfo {
    has_remotes: bool,
    has_remote_refs: bool,
    default_ref: Option<String>,
}

#[derive(Default)]
struct UnsubmittedCache {
    repos: HashMap<PathBuf, RepoRemoteInfo>,
    upstream_logs: HashMap<(PathBuf, String, String), (HashSet<String>, Vec<String>)>,
}

fn resolve_repo_remote_info(repo: &Path, cache: &mut UnsubmittedCache) -> RepoRemoteInfo {
    if let Some(cached) = cache.repos.get(repo) {
        return cached.clone();
    }
    let has_remotes = git_read(repo, &["remote"]).is_ok_and(|o| !o.is_empty());
    let has_remote_refs = has_remotes
        && git_read(repo, &["for-each-ref", "--count=1", "refs/remotes/"])
            .is_ok_and(|o| !o.is_empty());
    let resolve_ref = |spec: &str| -> Option<String> {
        git_read(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{spec}^{{commit}}"),
            ],
        )
        .ok()
        .filter(|s| !s.is_empty())
        .map(|_| spec.to_string())
    };
    let mut default_ref = None;
    if has_remotes {
        if let Ok(sym) = git_read(
            repo,
            &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
        ) {
            let short = sym.strip_prefix("origin/").unwrap_or(&sym);
            default_ref = resolve_ref(&format!("refs/remotes/origin/{short}"));
        }
        if default_ref.is_none() {
            for cand in ["refs/remotes/origin/main", "refs/remotes/origin/master"] {
                if let Some(found) = resolve_ref(cand) {
                    default_ref = Some(found);
                    break;
                }
            }
        }
        if default_ref.is_none()
            && let Ok(list) = git_read(
                repo,
                &["for-each-ref", "--format=%(refname:short)", "refs/remotes/"],
            )
        {
            for line in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if let Some(remote) = line.strip_suffix("/HEAD")
                    && let Ok(sym) = git_read(
                        repo,
                        &[
                            "symbolic-ref",
                            "--short",
                            "-q",
                            &format!("refs/remotes/{remote}/HEAD"),
                        ],
                    )
                    && let Some(found) = resolve_ref(&format!("refs/remotes/{sym}"))
                {
                    default_ref = Some(found);
                    break;
                }
            }
            if default_ref.is_none() {
                for line in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if (line.ends_with("/main") || line.ends_with("/master"))
                        && !line.ends_with("/HEAD")
                        && let Some(found) = resolve_ref(&format!("refs/remotes/{line}"))
                    {
                        default_ref = Some(found);
                        break;
                    }
                }
            }
        }
    }
    if default_ref.is_none() {
        let fallback = default_base(repo);
        let spec = if fallback == "HEAD" {
            "HEAD".to_string()
        } else {
            format!("refs/heads/{fallback}")
        };
        default_ref = resolve_ref(&spec);
    }
    let info = RepoRemoteInfo {
        has_remotes,
        has_remote_refs,
        default_ref,
    };
    cache.repos.insert(repo.to_path_buf(), info.clone());
    info
}

fn landed_unsubmitted(
    repo: &Path,
    branch: &str,
    head_sha: &str,
    onto_ref: &str,
    cache: &mut UnsubmittedCache,
) -> bool {
    if git_test(repo, &["merge-base", "--is-ancestor", head_sha, onto_ref]).unwrap_or(false) {
        return true;
    }
    let mb = merge_base(repo, head_sha, onto_ref).ok().flatten();
    if mb.is_some()
        && git_read(
            repo,
            &[
                "rev-list",
                "--count",
                "--no-merges",
                &format!("{onto_ref}..{head_sha}"),
            ],
        )
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
            == Some(0)
    {
        return true;
    }
    if landed_uncached(repo, head_sha, onto_ref).unwrap_or(false) {
        return true;
    }
    let cherry = git_read(repo, &["cherry", onto_ref, head_sha]).unwrap_or_default();
    if !cherry.is_empty() && cherry.lines().all(|l| l.starts_with('-')) {
        return true;
    }
    let onto_count = git_read(
        repo,
        &["rev-list", "--count", &format!("{onto_ref}..{head_sha}")],
    )
    .ok()
    .and_then(|s| s.trim().parse::<u32>().ok());
    if onto_count.is_some_and(|c| c <= crate::git::MAX_MERGE_TREE_LANDED_COMMITS)
        && let Ok(mt) = run_git(
            Some(repo),
            true,
            &[
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "-z",
                onto_ref,
                head_sha,
            ],
            BoundedStdin::Null,
            "housekeeping_git_read",
            GIT_READ_TIMEOUT,
        )
        && mt.status.code() == Some(0)
        && let Ok(onto_tree) = git_read(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{onto_ref}^{{tree}}"),
            ],
        )
    {
        let merged_tree = mt
            .stdout
            .split(|b| *b == 0)
            .next()
            .map(|b| String::from_utf8_lossy(b).trim().to_string())
            .unwrap_or_default();
        if !merged_tree.is_empty() && merged_tree == onto_tree {
            return true;
        }
    }
    if let Some(mb) = mb
        && let Ok(branch_subjs_raw) = git_read(
            repo,
            &[
                "log",
                "--no-merges",
                "--format=%s",
                &format!("{onto_ref}..{head_sha}"),
            ],
        )
    {
        let branch_subjs: Vec<&str> = branch_subjs_raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if !branch_subjs.is_empty() {
            let onto_sha = git_read(
                repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{onto_ref}^{{commit}}"),
                ],
            )
            .unwrap_or_else(|_| onto_ref.to_string());
            let key = (repo.to_path_buf(), mb.clone(), onto_sha);
            let (up_subjs, merge_subjs) = cache.upstream_logs.entry(key).or_insert_with(|| {
                let limit = crate::git::MAX_LANDED_SUBJECT_SCAN_COMMITS.to_string();
                let up_span = format!("{mb}..{onto_ref}");
                let up_subjs: HashSet<String> =
                    git_read(repo, &["log", "-n", &limit, "--format=%s", &up_span])
                        .unwrap_or_default()
                        .lines()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                let merge_subjs: Vec<String> = git_read(
                    repo,
                    &["log", "--merges", "-n", &limit, "--format=%s", &up_span],
                )
                .unwrap_or_default()
                .lines()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
                (up_subjs, merge_subjs)
            });
            if branch_subjs.iter().all(|s| up_subjs.contains(*s)) {
                let has_cherry_match = cherry.lines().any(|l| l.starts_with('-'));
                if has_cherry_match
                    || merge_subjs
                        .iter()
                        .any(|s| crate::git::merge_commit_mentions_branch(s, branch))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn inspect_unsubmitted_branch(
    repo: &Path,
    branch: &str,
    cache: &mut UnsubmittedCache,
) -> UnsubmittedBranchInfo {
    if repo.as_os_str().is_empty() || branch.is_empty() || !is_git(repo) {
        return UnsubmittedBranchInfo::default();
    }
    let head_ref = format!("refs/heads/{branch}");
    let Ok(head_sha) = git_read(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{head_ref}^{{commit}}"),
        ],
    ) else {
        return UnsubmittedBranchInfo::default();
    };
    if head_sha.is_empty() {
        return UnsubmittedBranchInfo::default();
    }
    let remote_info = resolve_repo_remote_info(repo, cache);
    let unpushed_commits: Option<u32> = if !remote_info.has_remotes {
        Some(0)
    } else if remote_info.has_remote_refs {
        git_read(
            repo,
            &["rev-list", "--count", &head_ref, "--not", "--remotes"],
        )
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    } else if let Some(onto) = &remote_info.default_ref {
        git_read(
            repo,
            &["rev-list", "--count", &format!("{onto}..{head_sha}")],
        )
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    } else {
        git_read(repo, &["rev-list", "--count", &head_sha])
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    };
    let branch_landed = match unpushed_commits {
        Some(n) if n > 0 => remote_info
            .default_ref
            .as_deref()
            .map(|onto| landed_unsubmitted(repo, branch, &head_sha, onto, cache)),
        Some(0) => remote_info.default_ref.as_deref().map(|onto| {
            git_test(repo, &["merge-base", "--is-ancestor", &head_sha, onto]).unwrap_or(false)
        }),
        _ => None,
    };

    let mut info = UnsubmittedBranchInfo {
        branch_head: Some(head_sha.clone()),
        unpushed_commits,
        branch_landed,
        has_remotes: Some(remote_info.has_remotes),
        unpushed_subjects: vec![],
        files_changed: None,
        insertions: None,
        deletions: None,
    };

    if unpushed_commits.unwrap_or(0) > 0 && branch_landed != Some(true) {
        let cap = crate::git::INSPECT_UNPUSHED_SUBJECTS_CAP.to_string();
        let subjects_raw = if remote_info.has_remote_refs {
            git_read(
                repo,
                &[
                    "log",
                    "--no-color",
                    "-n",
                    &cap,
                    "--format=%s",
                    &head_ref,
                    "--not",
                    "--remotes",
                ],
            )
            .unwrap_or_default()
        } else if let Some(onto) = &remote_info.default_ref {
            git_read(
                repo,
                &[
                    "log",
                    "--no-color",
                    "-n",
                    &cap,
                    "--format=%s",
                    &format!("{onto}..{head_sha}"),
                ],
            )
            .unwrap_or_default()
        } else {
            git_read(
                repo,
                &["log", "--no-color", "-n", &cap, "--format=%s", &head_sha],
            )
            .unwrap_or_default()
        };
        info.unpushed_subjects = subjects_raw
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let remote_branch_ref = format!("refs/remotes/origin/{branch}");
        let remote_branch_base = if remote_info.has_remote_refs
            && let Ok(rsha) = git_read(
                repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{remote_branch_ref}^{{commit}}"),
                ],
            )
            && !rsha.is_empty()
            && git_test(repo, &["merge-base", "--is-ancestor", &rsha, &head_sha]).unwrap_or(false)
        {
            Some(rsha)
        } else {
            None
        };
        let diff_base = if let Some(rb) = remote_branch_base {
            Some(rb)
        } else if let Some(onto) = &remote_info.default_ref
            && let Ok(Some(mb)) = merge_base(repo, &head_sha, onto)
        {
            Some(mb)
        } else {
            let rev_args: Vec<&str> = if remote_info.has_remote_refs {
                vec!["rev-list", "--reverse", &head_ref, "--not", "--remotes"]
            } else {
                vec!["rev-list", "--reverse", &head_sha]
            };
            git_read(repo, &rev_args)
                .ok()
                .and_then(|s| s.lines().next().map(str::trim).map(str::to_string))
                .filter(|s| !s.is_empty())
                .and_then(|oldest| {
                    git_read(
                        repo,
                        &["rev-parse", "--verify", "--quiet", &format!("{oldest}^")],
                    )
                    .ok()
                    .filter(|s| !s.is_empty())
                })
        };

        let short_out = if let Some(base) = diff_base {
            run_git_env(
                Some(repo),
                true,
                &["diff", "--shortstat", &format!("{base}..{head_sha}")],
                &[("LC_ALL", "C")],
                BoundedStdin::Null,
                "housekeeping_git_read",
                GIT_READ_TIMEOUT,
            )
        } else {
            run_git_env(
                Some(repo),
                true,
                &[
                    "diff-tree",
                    "--root",
                    "--no-commit-id",
                    "-r",
                    "--shortstat",
                    &head_sha,
                ],
                &[("LC_ALL", "C")],
                BoundedStdin::Null,
                "housekeeping_git_read",
                GIT_READ_TIMEOUT,
            )
        };
        if let Ok(out) = short_out
            && out.status.success()
            && let Some((f, a, d)) =
                crate::git::parse_shortstat(&String::from_utf8_lossy(&out.stdout))
        {
            info.files_changed = Some(f);
            info.insertions = Some(a);
            info.deletions = Some(d);
        }
    }

    info
}

fn inspect_worktree_dirty(wt: &Path) -> Option<(u32, u32)> {
    let out = run_git(
        Some(wt),
        true,
        &["status", "--porcelain", "-z"],
        BoundedStdin::Null,
        "housekeeping_git_read",
        GIT_READ_TIMEOUT,
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(crate::git::parse_porcelain_dirty_counts(&out.stdout))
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
    let root = PathBuf::from(&req.worktrees_root);
    let procs = process_dirs();
    let mut unsub_cache = UnsubmittedCache::default();
    let mut measure_entry = |target: &DiskInspectTarget, in_scratch: bool| -> DiskEntryMeasure {
        let (branch_merged, branch_head) = if !in_scratch {
            branch_inspect(Path::new(&target.repo), &target.branch)
        } else {
            (None, None)
        };
        let unsub = if req.inspect_unsubmitted && !in_scratch {
            inspect_unsubmitted_branch(Path::new(&target.repo), &target.branch, &mut unsub_cache)
        } else {
            UnsubmittedBranchInfo::default()
        };
        let wt = Path::new(&target.path);
        let effective_branch_head = unsub.branch_head.or(branch_head);
        if !wt.is_dir() {
            return DiskEntryMeasure {
                item: target.item.clone(),
                exists: false,
                bytes: 0,
                cache_bytes: 0,
                caches: vec![],
                in_use: None,
                branch_merged,
                branch_head: effective_branch_head,
                unpushed_commits: unsub.unpushed_commits,
                branch_landed: unsub.branch_landed,
                has_remotes: unsub.has_remotes,
                worktree_dirty: None,
                dirty_tracked: None,
                dirty_untracked: None,
                unpushed_subjects: unsub.unpushed_subjects,
                files_changed: unsub.files_changed,
                insertions: unsub.insertions,
                deletions: unsub.deletions,
            };
        }
        let dirty = if req.inspect_unsubmitted && !in_scratch {
            inspect_worktree_dirty(wt)
        } else {
            None
        };
        let caches = if in_scratch {
            scratch_cache_dirs(wt)
        } else {
            cache_dirs(wt)
        };
        let cache_bytes = caches.iter().map(|c| dir_bytes(c)).sum();
        let cache_names = caches
            .iter()
            .filter_map(|c| c.strip_prefix(wt).ok())
            .map(|c| c.to_string_lossy().to_string())
            .collect();
        DiskEntryMeasure {
            item: target.item.clone(),
            exists: true,
            bytes: dir_bytes(wt),
            cache_bytes,
            caches: cache_names,
            in_use: procs.as_deref().map(|p| in_use(wt, p)),
            branch_merged,
            branch_head: effective_branch_head,
            unpushed_commits: unsub.unpushed_commits,
            branch_landed: unsub.branch_landed,
            has_remotes: unsub.has_remotes,
            worktree_dirty: dirty.map(|(t, u)| t > 0 || u > 0),
            dirty_tracked: dirty.map(|(t, _)| t),
            dirty_untracked: dirty.map(|(_, u)| u),
            unpushed_subjects: unsub.unpushed_subjects,
            files_changed: unsub.files_changed,
            insertions: unsub.insertions,
            deletions: unsub.deletions,
        }
    };
    let entries: Vec<DiskEntryMeasure> = req
        .entries
        .iter()
        .map(|t| measure_entry(t, false))
        .collect();
    let scratch: Vec<DiskEntryMeasure> =
        req.scratch.iter().map(|t| measure_entry(t, true)).collect();
    let known: Vec<PathBuf> = req.entries.iter().map(|e| PathBuf::from(&e.path)).collect();
    let mut orphans = vec![];
    if let Ok(rd) = fs::read_dir(&root) {
        for d in rd.flatten() {
            let p = d.path();
            if d.file_name() == TRASH || !p.is_dir() || known.contains(&p) {
                continue;
            }
            orphans.push(DiskOrphan {
                path: p.to_string_lossy().into_owned(),
                bytes: dir_bytes(&p),
            });
        }
    }
    orphans.sort_by(|a, b| a.path.cmp(&b.path));
    let sp = space::measure(&root);
    DiskInspectResponse {
        free: sp.as_ref().map(|s| s.free),
        total: sp.as_ref().map(|s| s.total),
        git: git_version(),
        trash: dir_bytes(&trash_dir(&root)),
        entries,
        scratch,
        orphans,
    }
}

pub fn disk_reclaim(req: &DiskReclaimRequest) -> DiskReclaimResponse {
    let root = PathBuf::from(&req.worktrees_root);
    let trash = trash_dir(&root);
    let free = || space::free_bytes(&root);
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
        if wt_exists {
            let _ = to_trash(&trash, &c.item, wt, &cache_dirs(wt));
        }
        let base = default_base(repo);
        let (wt_res, br_res) = tidy_worktree(repo, wt, branch.as_deref(), base);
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

    for c in &req.idle_worktrees {
        if free().is_none_or(|f| f >= req.low_bytes) {
            break;
        }
        let wt = Path::new(&c.path);
        if !wt.is_dir() || procs.as_deref().is_none_or(|p| in_use(wt, p)) {
            continue;
        }
        let moved = to_trash(&trash, &c.item, wt, &cache_dirs(wt));
        if !moved.is_empty() {
            merge_freed(&mut freed, purge(&trash));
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
            let moved = to_trash(&trash, &c.item, dir, &scratch_cache_dirs(dir));
            if !moved.is_empty() {
                merge_freed(&mut freed, purge(&trash));
            }
        }
    }

    DiskReclaimResponse {
        free_before,
        free_after: free(),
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

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn disk_inspect_reports_unpushed_absent_branch_dirty_worktree_and_excludes_landed() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let repo = tmp.path().join("repo");
        let wts = tmp.path().join("worktrees");
        fs::create_dir_all(&bare).unwrap();
        fs::create_dir_all(&seed).unwrap();
        fs::create_dir_all(&wts).unwrap();

        git(&bare, &["init", "--bare", "-q"]);
        git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        git(&seed, &["init", "-q", "-b", "main"]);
        git(&seed, &["config", "user.name", "Test"]);
        git(&seed, &["config", "user.email", "test@example.invalid"]);
        fs::write(seed.join("README.md"), "m0\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "m0"]);
        git(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]);
        git(&seed, &["push", "-q", "-u", "origin", "main"]);

        let clone = std::process::Command::new("git")
            .args([
                "clone",
                "-q",
                &bare.to_string_lossy(),
                &repo.to_string_lossy(),
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("clone");
        assert!(clone.status.success());
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);

        // 1. Absent worktree, unpushed branch commits.
        let wt_absent = wts.join("ST-1");
        git(&repo, &["branch", "steve/st-1", "origin/main"]);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                &wt_absent.to_string_lossy(),
                "steve/st-1",
            ],
        );
        fs::write(wt_absent.join("feat.txt"), "hello\nworld\n").unwrap();
        git(&wt_absent, &["add", "."]);
        git(
            &wt_absent,
            &["commit", "-q", "-m", "feat: absent wt commit"],
        );
        git(&repo, &["worktree", "remove", &wt_absent.to_string_lossy()]);

        // 2. Existing dirty worktree (tracked + untracked), branch at origin/main.
        let wt_dirty = wts.join("ST-2");
        git(&repo, &["branch", "steve/st-2", "origin/main"]);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                &wt_dirty.to_string_lossy(),
                "steve/st-2",
            ],
        );
        fs::write(wt_dirty.join("README.md"), "edited\n").unwrap();
        fs::write(wt_dirty.join("scratch.txt"), "untracked\n").unwrap();

        // 3. Rebased branch already landed in moved origin/main.
        let wt_landed = wts.join("ST-3");
        git(&repo, &["branch", "steve/st-3", "origin/main"]);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                &wt_landed.to_string_lossy(),
                "steve/st-3",
            ],
        );
        fs::write(wt_landed.join("landed.txt"), "landed\n").unwrap();
        git(&wt_landed, &["add", "."]);
        git(&wt_landed, &["commit", "-q", "-m", "fix: landed elsewhere"]);
        let landed_sha = git(&wt_landed, &["rev-parse", "HEAD"]);
        fs::write(seed.join("upstream.txt"), "upstream move\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "chore: upstream move"]);
        git(
            &seed,
            &["fetch", "-q", &repo.to_string_lossy(), &landed_sha],
        );
        git(&seed, &["cherry-pick", &landed_sha]);
        git(&seed, &["push", "-q", "origin", "main"]);
        git(&repo, &["fetch", "-q", "origin"]);
        git(&repo, &["worktree", "remove", &wt_landed.to_string_lossy()]);

        let resp = disk_inspect(&DiskInspectRequest {
            worktrees_root: wts.to_string_lossy().into_owned(),
            entries: vec![
                DiskInspectTarget {
                    item: "ST-1".into(),
                    path: wt_absent.to_string_lossy().into_owned(),
                    repo: repo.to_string_lossy().into_owned(),
                    branch: "steve/st-1".into(),
                },
                DiskInspectTarget {
                    item: "ST-2".into(),
                    path: wt_dirty.to_string_lossy().into_owned(),
                    repo: repo.to_string_lossy().into_owned(),
                    branch: "steve/st-2".into(),
                },
                DiskInspectTarget {
                    item: "ST-3".into(),
                    path: wt_landed.to_string_lossy().into_owned(),
                    repo: repo.to_string_lossy().into_owned(),
                    branch: "steve/st-3".into(),
                },
            ],
            scratch: vec![],
            inspect_unsubmitted: true,
        });

        assert_eq!(resp.entries.len(), 3);
        let e1 = &resp.entries[0];
        assert!(!e1.exists);
        assert_eq!(e1.unpushed_commits, Some(1));
        assert_eq!(e1.branch_landed, Some(false));
        assert_eq!(e1.has_remotes, Some(true));
        assert_eq!(e1.unpushed_subjects, vec!["feat: absent wt commit"]);
        assert_eq!(e1.files_changed, Some(1));
        assert_eq!(e1.insertions, Some(2));
        assert_eq!(e1.worktree_dirty, None);

        let e2 = &resp.entries[1];
        assert!(e2.exists);
        assert_eq!(e2.unpushed_commits, Some(0));
        assert_eq!(e2.worktree_dirty, Some(true));
        assert_eq!(e2.dirty_tracked, Some(1));
        assert_eq!(e2.dirty_untracked, Some(1));

        let e3 = &resp.entries[2];
        assert!(!e3.exists);
        assert_eq!(e3.unpushed_commits, Some(1));
        assert_eq!(e3.branch_landed, Some(true));
        assert!(e3.unpushed_subjects.is_empty());
    }
}
