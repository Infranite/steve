//! Workspace and scratch disk housekeeping on this Node.
//!
//! Measures worktrees, scratch directories, rebuildable caches, and orphans; prunes git worktree
//! metadata; reclaims closed worktrees and rebuildable caches via atomic rename into `.trash`
//! followed by background-safe deletion. The Hub supplies item state and disk thresholds; all
//! filesystem inspection, process detection, and git worktree operations stay on the Node.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use steve_node_api::*;
use steve_runtime::process::{BoundedOptions, BoundedStdin, CommandError, run_bounded};
use steve_toolchains::ITEM_BUILD_DIR;

use crate::space;
pub use crate::workspace::HostGitContext;
use crate::workspace::{
    AuditedShadowGitDir, HOST_GIT_STRIP_ENV, LOCAL_ISOLATED_SAFE_CONFIG, LinkedWorktreeRemoval,
    ShadowBuildOptions, common_git_dir, ensure_protected_node_subdir,
    record_host_git_security_refusal, run_untrusted_readonly_git_raw, sync_shadow_packed_refs,
    verify_and_remove_linked_worktree,
};

/// Confined host context for standalone/test callers of [`cache_dirs_in`],
/// [`disk_inspect_in`], and [`disk_reclaim_in`].
pub struct HousekeepingContext {
    confine: steve_confine::Confine,
    steve_home: PathBuf,
    node_home: PathBuf,
    user_home: Option<PathBuf>,
}

impl HousekeepingContext {
    pub fn open(
        steve_home: PathBuf,
        node_home: PathBuf,
        user_home: Option<PathBuf>,
    ) -> Result<Self, String> {
        fs::create_dir_all(&steve_home).map_err(|e| format!("steve home: {e}"))?;
        ensure_protected_node_subdir(&node_home, crate::workspace::NODE_STAGING_DIR)
            .map_err(|e| e.to_string())?;
        let confine = steve_confine::Confine::open(&steve_home, &node_home);
        Ok(Self {
            confine,
            steve_home,
            node_home,
            user_home,
        })
    }

    pub fn host_git_context(&self) -> HostGitContext<'_> {
        HostGitContext {
            confine: &self.confine,
            homes: (&self.steve_home, &self.node_home),
            user_home: self.user_home.as_deref(),
            roots: None,
        }
    }
}

/// Maximum output bytes captured from a single read-only housekeeping Git command.
const HOUSEKEEPING_GIT_OUTPUT_CAP: usize = 4 * 1024 * 1024;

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

fn rebuildable(wt: &Path, dir: &Path, ctx: HostGitContext<'_>) -> bool {
    let Ok(rel) = dir.strip_prefix(wt) else {
        return false;
    };
    let rel = rel.to_string_lossy();
    git_test(wt, &["check-ignore", "-q", &format!("{rel}/")], ctx).unwrap_or(false)
        && git_read(wt, &["ls-files", "--", &rel], ctx).is_ok_and(|o| o.is_empty())
}

pub fn cache_dirs_in(wt: &Path, ctx: HostGitContext<'_>) -> Vec<PathBuf> {
    let mut found = marked_caches(wt);
    found.retain(|p| rebuildable(wt, p, ctx));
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

fn run_git_version() -> Result<Output, String> {
    let mut cmd = git_cmd();
    cmd.arg("--version");
    run_bounded(
        &mut cmd,
        "git",
        BoundedOptions::capture("housekeeping_git_version", GIT_READ_TIMEOUT),
    )
    .map_err(|err| match err {
        CommandError::TimedOut { .. } => "git --version timed out".into(),
        other => other.to_string(),
    })
}

/// Run a read-only housekeeping Git inspection strictly through [`AuditedShadowGitDir`] (under
/// `<node_home>/staging/`) and `wrap_readonly_host_git` (no network, no writes, no untrusted
/// repository `.git/config`).
fn run_git_readonly(
    dir: &Path,
    args: &[&str],
    stdin: BoundedStdin<'_>,
    ctx: HostGitContext<'_>,
) -> Result<Output, String> {
    run_untrusted_readonly_git_raw(
        "housekeeping_git_read",
        dir,
        args,
        false,
        stdin,
        ctx,
        GIT_READ_TIMEOUT,
        HOUSEKEEPING_GIT_OUTPUT_CAP,
    )
    .map_err(|e| e.to_string())
}

/// Run a local mutating housekeeping Git command (`worktree prune`, `branch -d`) strictly inside
/// an [`AuditedShadowGitDir`] + fail-closed [`Confine::wrap_confined_host_git_write`] sandbox
/// (no network, no untrusted `.git/config`, hidden control planes & sensitive home dirs, writes
/// restricted strictly to `<shadow_dir>` and verified `<common_dir>`).
fn run_confined_git_write(
    shadow: &AuditedShadowGitDir,
    args: &[&str],
    ctx: HostGitContext<'_>,
) -> Result<Output, String> {
    let path_env = std::env::var_os("PATH");
    let git_bin = steve_runtime::process::resolve_program(
        std::ffi::OsStr::new("git"),
        path_env.as_deref(),
        None,
    )
    .map_err(|e| format!("resolve git: {e}"))?;
    let mut full_args: Vec<std::ffi::OsString> = LOCAL_ISOLATED_SAFE_CONFIG
        .iter()
        .chain(args.iter())
        .map(std::ffi::OsString::from)
        .collect();
    let readable = shadow.readable_paths();
    let writable = vec![shadow.common_dir.clone()];
    let (program, wrapped_args) = ctx
        .confine
        .wrap_confined_host_git_write(
            git_bin,
            std::mem::take(&mut full_args),
            &readable,
            &writable,
            Some(&shadow.shadow_dir),
            steve_confine::HostGitShadowAccess::ReadWrite,
            Some(&shadow.work_tree),
            ctx.user_home,
        )
        .map_err(|e| record_host_git_security_refusal(&e).to_string())?;
    let program =
        steve_runtime::process::resolve_program(program.as_os_str(), path_env.as_deref(), None)
            .map_err(|e| format!("resolve sandbox program: {e}"))?;
    let mut cmd = Command::new(&program);
    cmd.args(&wrapped_args).current_dir(&shadow.work_tree);
    for key in HOST_GIT_STRIP_ENV {
        cmd.env_remove(key);
    }
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy();
        if key.starts_with("GIT_TRACE") || key == "GIT_CURL_VERBOSE" {
            cmd.env_remove(name);
        }
    }
    cmd.env("GIT_DIR", &shadow.shadow_dir)
        .env("GIT_WORK_TREE", &shadow.work_tree)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("LC_ALL", "C");
    run_bounded(
        &mut cmd,
        "git",
        BoundedOptions::capture("housekeeping_git_write", GIT_WRITE_TIMEOUT),
    )
    .map_err(|err| match err {
        CommandError::TimedOut { .. } => format!("git {} timed out", args.join(" ")),
        other => other.to_string(),
    })
}

fn git_write(dir: &Path, args: &[&str], ctx: HostGitContext<'_>) -> Result<String, String> {
    let shadow = AuditedShadowGitDir::build_for_repo_with_options(
        dir,
        ctx.homes,
        ctx.user_home,
        ShadowBuildOptions {
            ensure_worktrees_dir: true,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let run = || {
        let out = run_confined_git_write(&shadow, args, ctx)?;
        if out.status.success() {
            sync_shadow_packed_refs(&shadow)?;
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

fn git_read(dir: &Path, args: &[&str], ctx: HostGitContext<'_>) -> Result<String, String> {
    let out = run_git_readonly(dir, args, BoundedStdin::Null, ctx)?;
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

fn git_test(dir: &Path, args: &[&str], ctx: HostGitContext<'_>) -> Result<bool, String> {
    let out = run_git_readonly(dir, args, BoundedStdin::Null, ctx)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

fn git_version() -> Option<String> {
    let out = run_git_version().ok()?;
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

fn merge_base(
    dir: &Path,
    a: &str,
    b: &str,
    ctx: HostGitContext<'_>,
) -> Result<Option<String>, String> {
    let out = run_git_readonly(dir, &["merge-base", a, b], BoundedStdin::Null, ctx)?;
    match out.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )),
        Some(1) if out.stderr.is_empty() => Ok(None),
        _ => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

fn patch_ids(
    dir: &Path,
    args: &[&str],
    ctx: HostGitContext<'_>,
) -> Result<Vec<(String, String)>, String> {
    let src = run_git_readonly(dir, args, BoundedStdin::Null, ctx)?;
    if !src.status.success() {
        return Err(format!("git {} failed", args.first().unwrap_or(&"")));
    }
    let ids = run_git_readonly(
        dir,
        &["patch-id", "--stable"],
        BoundedStdin::Bytes(&src.stdout),
        ctx,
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

fn landed_uncached(
    dir: &Path,
    head: &str,
    up: &str,
    ctx: HostGitContext<'_>,
) -> Result<bool, String> {
    if git_test(dir, &["merge-base", "--is-ancestor", head, up], ctx)? {
        return Ok(true);
    }
    let Some(mb) = merge_base(dir, head, up, ctx)? else {
        return Ok(false);
    };
    let range = format!("{mb}..{up}");
    let upstream = patch_ids(
        dir,
        &["log", "--no-merges", "-p", "--no-color", &range],
        ctx,
    )?;
    let has = |pid: &str| upstream.iter().any(|(p, _)| p == pid);
    let cherry = git_read(dir, &["cherry", up, head], ctx)?;
    if !cherry.is_empty() && cherry.lines().all(|l| l.starts_with('-')) {
        let tip = patch_ids(
            dir,
            &["show", "-p", "--no-color", "--format=commit %H", head],
            ctx,
        )?;
        if tip.first().is_some_and(|(p, _)| has(p)) {
            return Ok(true);
        }
    }
    let all = patch_ids(dir, &["diff-tree", "-p", "--no-color", &mb, head], ctx)?;
    Ok(all.first().is_some_and(|(p, _)| has(p)))
}

fn landed(repo: &Path, branch: &str, base: &str, ctx: HostGitContext<'_>) -> bool {
    type Memo = HashMap<(PathBuf, String, String), bool>;
    static MEMO: OnceLock<Mutex<Memo>> = OnceLock::new();
    let head = format!("refs/heads/{branch}");
    let (Ok(tip), Ok(at)) = (
        git_read(repo, &["rev-parse", "--verify", "--quiet", &head], ctx),
        git_read(repo, &["rev-parse", "--verify", "--quiet", base], ctx),
    ) else {
        return false;
    };
    let key = (repo.to_path_buf(), tip, at);
    let memo = MEMO.get_or_init(Default::default);
    if let Some(v) = memo.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return *v;
    }
    let Ok(v) = landed_uncached(repo, &head, base, ctx) else {
        return false;
    };
    let mut m = memo.lock().unwrap_or_else(|e| e.into_inner());
    if m.len() > LANDED_MEMO_CAP {
        m.clear();
    }
    m.insert(key, v);
    v
}

fn default_base(repo: &Path, ctx: HostGitContext<'_>) -> &'static str {
    if git_read(
        repo,
        &["rev-parse", "--verify", "--quiet", "refs/heads/main"],
        ctx,
    )
    .is_ok()
    {
        "main"
    } else if git_read(
        repo,
        &["rev-parse", "--verify", "--quiet", "refs/heads/master"],
        ctx,
    )
    .is_ok()
    {
        "master"
    } else {
        "HEAD"
    }
}

fn is_git(dir: &Path, ctx: HostGitContext<'_>) -> bool {
    git_read(dir, &["rev-parse", "--is-inside-work-tree"], ctx).is_ok()
}

fn branch_inspect(
    repo: &Path,
    branch: &str,
    ctx: HostGitContext<'_>,
) -> (Option<bool>, Option<String>) {
    if repo.as_os_str().is_empty() || branch.is_empty() || !is_git(repo, ctx) {
        return (None, None);
    }
    let head_ref = format!("refs/heads/{branch}");
    match git_read(repo, &["rev-parse", "--short", &head_ref], ctx) {
        Ok(short_sha) => {
            let base = default_base(repo, ctx);
            let merged =
                git_read(repo, &["merge-base", "--is-ancestor", &head_ref, base], ctx).is_ok();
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
    ctx: HostGitContext<'_>,
) -> (WorktreeTidy, BranchTidy) {
    let branch_info = branch.map(|b| {
        let head_ref = format!("refs/heads/{b}");
        let exists = git_read(repo, &["rev-parse", "--verify", "--quiet", &head_ref], ctx).is_ok();
        let merged = exists
            && git_read(repo, &["merge-base", "--is-ancestor", &head_ref, base], ctx).is_ok();
        let _ = exists && (merged || landed(repo, b, base, ctx));
        (b, head_ref, exists, merged)
    });
    let wt = match verify_and_remove_linked_worktree(repo, worktree, ctx, |_common| {
        git_write(repo, &["worktree", "prune"], ctx).map(|_| ())
    }) {
        LinkedWorktreeRemoval::Absent => WorktreeTidy::Absent,
        LinkedWorktreeRemoval::Removed => WorktreeTidy::Removed,
        LinkedWorktreeRemoval::Dirty(err) => WorktreeTidy::Dirty(err),
        LinkedWorktreeRemoval::Failed(err) => WorktreeTidy::Failed(err),
    };
    let br = match branch_info {
        Some((b, head_ref, true, merged)) => {
            if matches!(wt, WorktreeTidy::Dirty(_) | WorktreeTidy::Failed(_)) {
                BranchTidy::KeptDueToWorktree
            } else if merged {
                match git_write(repo, &["branch", "-d", "--", b], ctx) {
                    Ok(_) => BranchTidy::Deleted,
                    Err(err) => BranchTidy::DeleteFailed(err),
                }
            } else {
                let short_sha = git_read(repo, &["rev-parse", "--short", &head_ref], ctx).ok();
                BranchTidy::KeptUnmerged { short_sha }
            }
        }
        _ => BranchTidy::Absent,
    };
    (wt, br)
}

// ── RPC entry points ──

pub fn disk_inspect_in(req: &DiskInspectRequest, ctx: HostGitContext<'_>) -> DiskInspectResponse {
    let root = PathBuf::from(&req.worktrees_root);
    let procs = process_dirs();
    let measure_entry = |target: &DiskInspectTarget, in_scratch: bool| -> DiskEntryMeasure {
        let (branch_merged, branch_head) = if !in_scratch {
            branch_inspect(Path::new(&target.repo), &target.branch, ctx)
        } else {
            (None, None)
        };
        let wt = Path::new(&target.path);
        if !wt.is_dir() {
            return DiskEntryMeasure {
                item: target.item.clone(),
                exists: false,
                bytes: 0,
                cache_bytes: 0,
                caches: vec![],
                in_use: None,
                branch_merged,
                branch_head,
            };
        }
        let caches = if in_scratch {
            scratch_cache_dirs(wt)
        } else {
            cache_dirs_in(wt, ctx)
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

pub fn disk_reclaim_in(req: &DiskReclaimRequest, ctx: HostGitContext<'_>) -> DiskReclaimResponse {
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
            && let Err(e) = git_write(p, &["worktree", "prune"], ctx)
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
        if !is_git(repo, ctx) {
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
            git_read(wt, &["symbolic-ref", "--short", "HEAD"], ctx)
                .ok()
                .filter(|b| b.starts_with("steve/"))
        } else {
            None
        };
        if wt_exists {
            let _ = to_trash(&trash, &c.item, wt, &cache_dirs_in(wt, ctx));
        }
        let base = default_base(repo, ctx);
        let (wt_res, br_res) = tidy_worktree(repo, wt, branch.as_deref(), base, ctx);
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
        let moved = to_trash(&trash, &c.item, wt, &cache_dirs_in(wt, ctx));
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
