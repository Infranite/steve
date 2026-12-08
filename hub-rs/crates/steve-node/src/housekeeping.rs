//! Workspace and scratch disk housekeeping on this Node.
//!
//! Measures worktrees, scratch directories, rebuildable caches, and orphans; prunes git worktree
//! metadata; reclaims closed worktrees and rebuildable caches via atomic rename into `.trash`
//! followed by background-safe deletion. The Hub supplies item state and disk thresholds; all
//! filesystem inspection, process detection, and git worktree operations stay on the Node.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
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
    AuditedShadowGitDir, HOST_GIT_STRIP_ENV, HostGitConfine, HostGitOutcome,
    LOCAL_ISOLATED_SAFE_CONFIG, LinkedWorktreeRemoval, ShadowBuildOptions, common_git_dir,
    discover_git_root_within, ensure_protected_node_subdir, record_host_git_metrics,
    record_host_git_security_refusal, run_untrusted_readonly_git_raw, sync_shadow_packed_refs,
    verify_and_remove_linked_worktree, warn_if_host_git_unconfined,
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
/// Maximum diff/patch bytes inspected by housekeeping `git patch-id --stable`.
const HOUSEKEEPING_PATCH_CAP: usize = 32 * 1024 * 1024;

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
/// Maximum cached entries kept in each disk inspect size cache.
const INSPECT_SIZE_CACHE_CAP: usize = 2048;
/// TTL for cached sizes of idle worktrees, disposable cache dirs, and orphan dirs (6 x 10 min ticks).
const INSPECT_IDLE_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
/// TTL for cached sizes of active (`in_use`) worktrees and `.trash`.
const INSPECT_ACTIVE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
/// Record direct child stamps only for directories up to this width so large `node_modules` stay O(1).
const INSPECT_STAMP_MAX_CHILDREN: usize = 32;
/// Cap total extra child/metadata stamps verified per cached worktree entry.
const INSPECT_STAMP_MAX_EXTRAS: usize = 128;
/// Hard filesystem entry budget per `disk_inspect` call to avoid unbounded multi-minute walks.
const INSPECT_MAX_ENTRIES_PER_CALL: u64 = 250_000;
/// Hard wall-clock budget per `disk_inspect` call, kept well below Hub's 15 s inspect timeout.
const INSPECT_MAX_WALL_TIME: Duration = Duration::from_secs(10);
/// Entry interval between wall-clock deadline checks during directory walks.
const BUDGET_CHECK_STRIDE: u64 = 256;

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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct WalkStats {
    dirs: u64,
    files: u64,
    bytes: u64,
    cache_hits: u64,
    cache_misses: u64,
    truncated: bool,
}

impl WalkStats {
    fn visited(&self) -> u64 {
        self.dirs.saturating_add(self.files)
    }
}

#[derive(Debug, Clone, Copy)]
struct WalkBudget {
    max_entries: u64,
    deadline: Instant,
}

impl WalkBudget {
    fn default_inspect() -> Self {
        Self {
            max_entries: INSPECT_MAX_ENTRIES_PER_CALL,
            deadline: Instant::now() + INSPECT_MAX_WALL_TIME,
        }
    }

    fn exhausted(&self, visited: u64) -> bool {
        visited >= self.max_entries
            || (visited.is_multiple_of(BUDGET_CHECK_STRIDE) && Instant::now() >= self.deadline)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
    size: u64,
    blocks: u64,
}

impl DirStamp {
    fn from_meta(m: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: m.dev(),
            ino: m.ino(),
            mtime_sec: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime_sec: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
            size: m.size(),
            blocks: m.blocks(),
        }
    }

    fn of_path(p: &Path) -> Option<Self> {
        fs::symlink_metadata(p).ok().map(|m| Self::from_meta(&m))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeStamp {
    root: DirStamp,
    children: Vec<(OsString, DirStamp)>,
    extras: Vec<(PathBuf, Option<DirStamp>)>,
}

impl TreeStamp {
    fn matches(&self, dir: &Path) -> bool {
        if DirStamp::of_path(dir).as_ref() != Some(&self.root) {
            return false;
        }
        for (name, expected) in &self.children {
            if DirStamp::of_path(&dir.join(name)).as_ref() != Some(expected) {
                return false;
            }
        }
        for (path, expected) in &self.extras {
            if &DirStamp::of_path(path) != expected {
                return false;
            }
        }
        true
    }
}

#[derive(Debug, Clone)]
struct DirSizeCacheEntry {
    stamp: TreeStamp,
    bytes: u64,
    cached_at: Instant,
}

#[derive(Debug, Clone)]
struct WorktreeSizeCacheEntry {
    in_scratch: bool,
    stamp: TreeStamp,
    bytes: u64,
    cache_bytes: u64,
    caches: Vec<String>,
    cached_at: Instant,
}

fn dir_size_cache() -> &'static Mutex<HashMap<PathBuf, DirSizeCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, DirSizeCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn worktree_size_cache() -> &'static Mutex<HashMap<PathBuf, WorktreeSizeCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, WorktreeSizeCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn insert_bounded_cache<V>(
    map: &mut HashMap<PathBuf, V>,
    cap: usize,
    key: PathBuf,
    value: V,
    is_expired: impl Fn(&V) -> bool,
    cached_at: impl Fn(&V) -> Instant,
) {
    if map.len() >= cap && !map.contains_key(&key) {
        map.retain(|_, v| !is_expired(v));
        if map.len() >= cap
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| cached_at(v))
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
    }
    map.insert(key, value);
}

fn invalidate_cache_for_path(path: &Path) {
    if path.as_os_str().is_empty() {
        return;
    }
    let matches = |k: &PathBuf| k.starts_with(path) || path.starts_with(k);
    dir_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|k, _| !matches(k));
    worktree_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|k, _| !matches(k));
}

#[cfg(test)]
pub(crate) fn clear_inspect_cache() {
    dir_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    worktree_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

fn git_index_path(wt: &Path) -> Option<PathBuf> {
    let dot_git = wt.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git.join("index"));
    }
    if meta.is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let line = content.lines().next()?.trim();
        let rel = line.strip_prefix("gitdir:")?.trim();
        let p = Path::new(rel);
        let git_dir = if p.is_absolute() {
            p.to_path_buf()
        } else {
            wt.join(p)
        };
        return Some(git_dir.join("index"));
    }
    None
}

fn is_disposable_dir_with_build_dir(dir: &Path, build_dir: &Path) -> bool {
    dir.parent().is_some_and(|p| p == build_dir)
        || cache_names()
            .iter()
            .any(|n| dir.file_name().is_some_and(|name| name == n.as_str()))
        || dir.join("CACHEDIR.TAG").is_file()
}

fn marked_caches_counted(wt: &Path, stats: &mut WalkStats) -> Vec<PathBuf> {
    let build_dir = wt.join(ITEM_BUILD_DIR);
    let mut found = vec![];
    let mut todo = vec![(wt.to_path_buf(), 0)];
    while let Some((dir, depth)) = todo.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        stats.dirs += 1;
        for e in rd.flatten() {
            if !e.file_type().is_ok_and(|t| t.is_dir()) || e.file_name() == ".git" {
                continue;
            }
            let p = e.path();
            if is_disposable_dir_with_build_dir(&p, &build_dir) {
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

fn cache_dirs_counted(wt: &Path, stats: &mut WalkStats, ctx: HostGitContext<'_>) -> Vec<PathBuf> {
    let mut found = marked_caches_counted(wt, stats);
    found.retain(|p| rebuildable(wt, p, ctx));
    found
}

pub fn cache_dirs_in(wt: &Path, ctx: HostGitContext<'_>) -> Vec<PathBuf> {
    let mut stats = WalkStats::default();
    cache_dirs_counted(wt, &mut stats, ctx)
}

pub fn scratch_cache_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut stats = WalkStats::default();
    marked_caches_counted(dir, &mut stats)
}

pub fn space(dir: &Path) -> Option<(u64, u64)> {
    space::measure(dir).map(|s| (s.free, s.total))
}

fn dir_bytes_unbounded(dir: &Path) -> u64 {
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

fn measure_dir_cached(
    dir: &Path,
    ttl: Duration,
    budget: &WalkBudget,
    stats: &mut WalkStats,
) -> (u64, Option<TreeStamp>, bool) {
    let now = Instant::now();
    let cached = {
        let guard = dir_size_cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.get(dir).map(|entry| {
            let fresh = now.saturating_duration_since(entry.cached_at) < ttl;
            (entry.bytes, fresh.then(|| entry.stamp.clone()))
        })
    };
    let stale_prev = match cached {
        Some((bytes, Some(stamp))) if stamp.matches(dir) => {
            stats.cache_hits += 1;
            return (bytes, Some(stamp), true);
        }
        Some((bytes, _)) => Some(bytes),
        None => None,
    };

    stats.cache_misses += 1;
    use std::os::unix::fs::MetadataExt;
    let Ok(root_meta) = fs::symlink_metadata(dir) else {
        return (0, None, true);
    };
    let root_stamp = DirStamp::from_meta(&root_meta);
    let mut sum = root_meta.blocks() * 512;
    let mut direct_children = Vec::new();
    let mut too_many_children = false;
    let mut todo = vec![(dir.to_path_buf(), true)];
    let mut complete = true;

    while let Some((d, is_root)) = todo.pop() {
        if budget.exhausted(stats.visited()) {
            complete = false;
            break;
        }
        let Ok(rd) = fs::read_dir(&d) else {
            continue;
        };
        stats.dirs += 1;
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else {
                continue;
            };
            sum += m.blocks() * 512;
            let is_dir = m.is_dir();
            if !is_dir {
                stats.files += 1;
            }
            if is_root && !too_many_children {
                if direct_children.len() < INSPECT_STAMP_MAX_CHILDREN {
                    direct_children.push((e.file_name(), DirStamp::from_meta(&m)));
                } else {
                    too_many_children = true;
                    direct_children.clear();
                }
            }
            if is_dir {
                todo.push((e.path(), false));
            }
            if budget.exhausted(stats.visited()) {
                complete = false;
                break;
            }
        }
        if !complete {
            break;
        }
    }

    if !complete {
        stats.truncated = true;
        return (stale_prev.unwrap_or(sum), None, false);
    }

    let stamp = TreeStamp {
        root: root_stamp,
        children: direct_children,
        extras: Vec::new(),
    };
    let finished_at = Instant::now();
    let mut guard = dir_size_cache().lock().unwrap_or_else(|e| e.into_inner());
    insert_bounded_cache(
        &mut guard,
        INSPECT_SIZE_CACHE_CAP,
        dir.to_path_buf(),
        DirSizeCacheEntry {
            stamp: stamp.clone(),
            bytes: sum,
            cached_at: finished_at,
        },
        |v| finished_at.saturating_duration_since(v.cached_at) >= INSPECT_IDLE_CACHE_TTL,
        |v| v.cached_at,
    );
    (sum, Some(stamp), true)
}

fn measure_worktree_cached(
    wt: &Path,
    in_scratch: bool,
    ttl: Duration,
    budget: &WalkBudget,
    stats: &mut WalkStats,
    ctx: HostGitContext<'_>,
) -> (u64, u64, Vec<String>) {
    let now = Instant::now();
    let cached = {
        let guard = worktree_size_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(wt).and_then(|entry| {
            (entry.in_scratch == in_scratch).then(|| {
                let fresh = now.saturating_duration_since(entry.cached_at) < ttl;
                (fresh, entry.clone())
            })
        })
    };
    let stale_prev = match cached {
        Some((true, entry)) if entry.stamp.matches(wt) => {
            stats.cache_hits += 1;
            return (entry.bytes, entry.cache_bytes, entry.caches);
        }
        Some((_, entry)) => Some(entry),
        None => None,
    };

    stats.cache_misses += 1;
    use std::os::unix::fs::MetadataExt;
    let Ok(root_meta) = fs::symlink_metadata(wt) else {
        return (0, 0, vec![]);
    };
    if budget.exhausted(stats.visited()) {
        stats.truncated = true;
        return stale_prev.map_or((0, 0, vec![]), |p| (p.bytes, p.cache_bytes, p.caches));
    }

    let caches = if in_scratch {
        marked_caches_counted(wt, stats)
    } else {
        cache_dirs_counted(wt, stats, ctx)
    };
    let cache_set: HashSet<PathBuf> = caches.iter().cloned().collect();
    let cache_names: Vec<String> = caches
        .iter()
        .filter_map(|c| c.strip_prefix(wt).ok())
        .map(|c| c.to_string_lossy().to_string())
        .collect();

    let root_stamp = DirStamp::from_meta(&root_meta);
    let mut non_cache_bytes = root_meta.blocks() * 512;
    let mut direct_children = Vec::new();
    let mut too_many_children = false;
    let mut todo = vec![(wt.to_path_buf(), true)];
    let mut non_cache_complete = true;

    while let Some((d, is_root)) = todo.pop() {
        if budget.exhausted(stats.visited()) {
            non_cache_complete = false;
            break;
        }
        let Ok(rd) = fs::read_dir(&d) else {
            continue;
        };
        stats.dirs += 1;
        for e in rd.flatten() {
            let Ok(m) = e.metadata() else {
                continue;
            };
            let is_dir = m.is_dir();
            let path = e.path();
            if is_root && !too_many_children {
                if direct_children.len() < INSPECT_STAMP_MAX_CHILDREN {
                    direct_children.push((e.file_name(), DirStamp::from_meta(&m)));
                } else {
                    too_many_children = true;
                    direct_children.clear();
                }
            }
            if is_dir && cache_set.contains(&path) {
                continue;
            }
            non_cache_bytes += m.blocks() * 512;
            if is_dir {
                todo.push((path, false));
            } else {
                stats.files += 1;
            }
            if budget.exhausted(stats.visited()) {
                non_cache_complete = false;
                break;
            }
        }
        if !non_cache_complete {
            break;
        }
    }

    let mut cache_bytes = 0u64;
    let mut caches_complete = true;
    let mut cache_stamps = Vec::new();
    for c in &caches {
        let (c_bytes, c_stamp_opt, c_complete) = measure_dir_cached(c, ttl, budget, stats);
        cache_bytes = cache_bytes.saturating_add(c_bytes);
        if !c_complete {
            caches_complete = false;
        }
        if let Some(c_stamp) = c_stamp_opt {
            cache_stamps.push((c.clone(), c_stamp));
        }
    }

    if !non_cache_complete || !caches_complete {
        stats.truncated = true;
        if let Some(prev) = stale_prev.filter(|p| p.caches == cache_names) {
            return (prev.bytes, prev.cache_bytes, prev.caches);
        }
        return (
            non_cache_bytes.saturating_add(cache_bytes),
            cache_bytes,
            cache_names,
        );
    }

    let total_bytes = non_cache_bytes.saturating_add(cache_bytes);
    let mut extras = Vec::new();
    if !in_scratch {
        let gitignore = wt.join(".gitignore");
        extras.push((gitignore.clone(), DirStamp::of_path(&gitignore)));
        if let Some(idx) = git_index_path(wt) {
            extras.push((idx.clone(), DirStamp::of_path(&idx)));
        }
    }
    'outer: for (c_path, c_stamp) in cache_stamps {
        if extras.len() >= INSPECT_STAMP_MAX_EXTRAS {
            break;
        }
        extras.push((c_path.clone(), Some(c_stamp.root)));
        for (child_name, child_stamp) in c_stamp.children {
            if extras.len() >= INSPECT_STAMP_MAX_EXTRAS {
                break 'outer;
            }
            extras.push((c_path.join(child_name), Some(child_stamp)));
        }
    }

    let stamp = TreeStamp {
        root: root_stamp,
        children: direct_children,
        extras,
    };
    let finished_at = Instant::now();
    let mut guard = worktree_size_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    insert_bounded_cache(
        &mut guard,
        INSPECT_SIZE_CACHE_CAP,
        wt.to_path_buf(),
        WorktreeSizeCacheEntry {
            in_scratch,
            stamp,
            bytes: total_bytes,
            cache_bytes,
            caches: cache_names.clone(),
            cached_at: finished_at,
        },
        |v| finished_at.saturating_duration_since(v.cached_at) >= INSPECT_IDLE_CACHE_TTL,
        |v| v.cached_at,
    );
    (total_bytes, cache_bytes, cache_names)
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
    } else {
        invalidate_cache_for_path(wt);
        invalidate_cache_for_path(trash);
        for d in dirs {
            invalidate_cache_for_path(d);
        }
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
            let bytes = dir_bytes_unbounded(&folder);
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
            invalidate_cache_for_path(&folder);
            invalidate_cache_for_path(trash);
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
    run_git_readonly_capped(dir, args, stdin, HOUSEKEEPING_GIT_OUTPUT_CAP, ctx)
}

fn run_git_readonly_capped(
    dir: &Path,
    args: &[&str],
    stdin: BoundedStdin<'_>,
    max_output_bytes: usize,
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
        max_output_bytes,
    )
    .map_err(|e| e.to_string())
}

/// Run a read-only Git command that needs temporary object storage (`git merge-tree --write-tree`)
/// inside `<shadow_dir>/tmp-objects` so the repository's `.git/objects` remains strictly read-only.
fn run_git_quarantined_objects(
    dir: &Path,
    args: &[&str],
    ctx: HostGitContext<'_>,
) -> Result<Output, String> {
    const OP: &str = "housekeeping_git_read";
    let started = Instant::now();
    let repo_root = match discover_git_root_within(dir, ctx.roots, Some(ctx.homes)) {
        Ok(Some(r)) => r,
        Ok(None) => {
            record_host_git_metrics(OP, HostGitOutcome::Rejected, HostGitConfine::None, started);
            return Err("not a git repository".into());
        }
        Err(e) => {
            record_host_git_metrics(
                OP,
                HostGitOutcome::from_api_error(&e),
                HostGitConfine::None,
                started,
            );
            return Err(e.to_string());
        }
    };
    let shadow = match AuditedShadowGitDir::build_for_repo_with_options(
        &repo_root,
        ctx.homes,
        ctx.user_home,
        ShadowBuildOptions::default(),
    ) {
        Ok(s) => s,
        Err(e) => {
            record_host_git_metrics(
                OP,
                HostGitOutcome::from_api_error(&e),
                HostGitConfine::None,
                started,
            );
            return Err(e.to_string());
        }
    };
    let tmp_objects = shadow.shadow_dir.join("tmp-objects");
    if let Err(e) = fs::create_dir_all(&tmp_objects) {
        record_host_git_metrics(OP, HostGitOutcome::Error, HostGitConfine::None, started);
        return Err(e.to_string());
    }
    let path_env = std::env::var_os("PATH");
    let git_bin = steve_runtime::process::resolve_program(
        std::ffi::OsStr::new("git"),
        path_env.as_deref(),
        None,
    )
    .map_err(|e| {
        record_host_git_metrics(OP, HostGitOutcome::Error, HostGitConfine::None, started);
        format!("resolve git: {e}")
    })?;
    let mut full_args: Vec<OsString> = LOCAL_ISOLATED_SAFE_CONFIG
        .iter()
        .chain(args.iter())
        .map(OsString::from)
        .collect();
    let readable = shadow.readable_paths();
    let wrapped = match ctx.confine.wrap_confined_host_git_write(
        git_bin,
        std::mem::take(&mut full_args),
        &readable,
        &[],
        Some(&shadow.shadow_dir),
        steve_confine::HostGitShadowAccess::ReadWrite,
        Some(&shadow.work_tree),
        ctx.user_home,
    ) {
        Ok(w) => w,
        Err(e) => {
            record_host_git_metrics(
                OP,
                HostGitOutcome::Refused,
                HostGitConfine::Confined,
                started,
            );
            return Err(record_host_git_security_refusal(&e).to_string());
        }
    };
    warn_if_host_git_unconfined(OP, &wrapped);
    let confine_label = wrapped.confine_label();
    let program = steve_runtime::process::resolve_program(
        wrapped.program.as_os_str(),
        path_env.as_deref(),
        None,
    )
    .map_err(|e| {
        record_host_git_metrics(OP, HostGitOutcome::Error, confine_label, started);
        format!("resolve sandbox program: {e}")
    })?;
    let mut cmd = Command::new(&program);
    cmd.args(&wrapped.args).current_dir(&shadow.work_tree);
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
        .env("GIT_OBJECT_DIRECTORY", &tmp_objects)
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            shadow.common_dir.join("objects"),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("LC_ALL", "C");
    let res = run_bounded(
        &mut cmd,
        "git",
        BoundedOptions {
            max_output_bytes: HOUSEKEEPING_GIT_OUTPUT_CAP,
            ..BoundedOptions::capture(OP, GIT_READ_TIMEOUT)
        },
    )
    .map_err(|err| match err {
        CommandError::TimedOut { .. } => format!("git {} timed out", args.join(" ")),
        other => other.to_string(),
    });
    let outcome = match &res {
        Ok(out) => HostGitOutcome::from_exit_status(out.status),
        Err(_) => HostGitOutcome::Error,
    };
    record_host_git_metrics(OP, outcome, confine_label, started);
    res
}

/// Run a local mutating housekeeping Git command (`worktree prune`, `branch -d`) through
/// [`AuditedShadowGitDir`] + [`Confine::wrap_confined_host_git_write`] (no network, no untrusted
/// `.git/config`, hidden control planes & sensitive home dirs, writes restricted strictly to
/// `<shadow_dir>` and verified `<common_dir>` when confinement is active; falls back unconfined with
/// a warning log and metric label when unavailable).
fn run_confined_git_write(
    shadow: &AuditedShadowGitDir,
    args: &[&str],
    ctx: HostGitContext<'_>,
) -> Result<Output, String> {
    const OP: &str = "housekeeping_write";
    let started = std::time::Instant::now();
    let path_env = std::env::var_os("PATH");
    let git_bin = steve_runtime::process::resolve_program(
        std::ffi::OsStr::new("git"),
        path_env.as_deref(),
        None,
    )
    .map_err(|e| {
        record_host_git_metrics(OP, HostGitOutcome::Error, HostGitConfine::None, started);
        format!("resolve git: {e}")
    })?;
    let mut full_args: Vec<std::ffi::OsString> = LOCAL_ISOLATED_SAFE_CONFIG
        .iter()
        .chain(args.iter())
        .map(std::ffi::OsString::from)
        .collect();
    let readable = shadow.readable_paths();
    let writable = vec![shadow.common_dir.clone()];
    let wrapped = match ctx.confine.wrap_confined_host_git_write(
        git_bin,
        std::mem::take(&mut full_args),
        &readable,
        &writable,
        Some(&shadow.shadow_dir),
        steve_confine::HostGitShadowAccess::ReadWrite,
        Some(&shadow.work_tree),
        ctx.user_home,
    ) {
        Ok(w) => w,
        Err(e) => {
            record_host_git_metrics(
                OP,
                HostGitOutcome::Refused,
                HostGitConfine::Confined,
                started,
            );
            return Err(record_host_git_security_refusal(&e).to_string());
        }
    };
    warn_if_host_git_unconfined(OP, &wrapped);
    let confine_label = wrapped.confine_label();
    let program = steve_runtime::process::resolve_program(
        wrapped.program.as_os_str(),
        path_env.as_deref(),
        None,
    )
    .map_err(|e| {
        record_host_git_metrics(OP, HostGitOutcome::Error, confine_label, started);
        format!("resolve sandbox program: {e}")
    })?;
    let mut cmd = Command::new(&program);
    cmd.args(&wrapped.args).current_dir(&shadow.work_tree);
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
    let res = run_bounded(
        &mut cmd,
        "git",
        BoundedOptions::capture("housekeeping_git_write", GIT_WRITE_TIMEOUT),
    )
    .map_err(|err| match err {
        CommandError::TimedOut { .. } => format!("git {} timed out", args.join(" ")),
        other => other.to_string(),
    });
    let outcome = match &res {
        Ok(out) => HostGitOutcome::from_exit_status(out.status),
        Err(_) => HostGitOutcome::Error,
    };
    record_host_git_metrics(OP, outcome, confine_label, started);
    res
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
    if repo.as_os_str().is_empty()
        || !crate::git::is_valid_branch_refname(branch)
        || !is_git(repo, ctx)
    {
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
        (b, head_ref, exists, merged)
    });
    let wt = match verify_and_remove_linked_worktree(repo, worktree, ctx, |_common| {
        git_write(repo, &["worktree", "prune"], ctx).map(|_| ())
    }) {
        LinkedWorktreeRemoval::Absent => WorktreeTidy::Absent,
        LinkedWorktreeRemoval::Removed => {
            invalidate_cache_for_path(worktree);
            WorktreeTidy::Removed
        }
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
    repos: HashMap<(PathBuf, Option<String>), RepoRemoteInfo>,
    upstream_patch_ids: HashMap<(PathBuf, String, String), Option<HashSet<String>>>,
}

fn merge_base_in(repo: &Path, a: &str, b: &str, ctx: HostGitContext<'_>) -> Option<String> {
    git_read(repo, &["merge-base", a, b], ctx)
        .ok()
        .filter(|s| !s.is_empty())
}

fn patch_ids_in(
    repo: &Path,
    args: &[&str],
    ctx: HostGitContext<'_>,
) -> Option<Vec<(String, String)>> {
    let src = run_git_readonly_capped(repo, args, BoundedStdin::Null, HOUSEKEEPING_PATCH_CAP, ctx)
        .ok()?;
    if !src.status.success() {
        return None;
    }
    let ids = run_git_readonly_capped(
        repo,
        &["patch-id", "--stable"],
        BoundedStdin::Bytes(&src.stdout),
        HOUSEKEEPING_PATCH_CAP,
        ctx,
    )
    .ok()?;
    if !ids.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&ids.stdout)
            .lines()
            .filter_map(|l| {
                let mut p = l.split_whitespace();
                Some((p.next()?.to_string(), p.next()?.to_string()))
            })
            .collect(),
    )
}

fn landed_patch_id_in(
    repo: &Path,
    head_sha: &str,
    onto_ref: &str,
    mb: Option<&str>,
    onto_sha: &str,
    cache: &mut UnsubmittedCache,
    ctx: HostGitContext<'_>,
) -> bool {
    let Some(mb) = mb else {
        return false;
    };
    let key = (repo.to_path_buf(), mb.to_string(), onto_sha.to_string());
    let upstream = cache
        .upstream_patch_ids
        .entry(key)
        .or_insert_with(|| {
            let range = format!("{mb}..{onto_ref}");
            patch_ids_in(
                repo,
                &["log", "--no-merges", "-p", "--no-color", &range, "--"],
                ctx,
            )
            .map(|v| v.into_iter().map(|(pid, _)| pid).collect())
        })
        .clone();
    let Some(upstream) = upstream else {
        return false;
    };
    let cherry = git_read(repo, &["cherry", onto_ref, head_sha], ctx).unwrap_or_default();
    if !cherry.is_empty()
        && cherry.lines().all(|l| l.starts_with('-'))
        && let Some(tip) = patch_ids_in(
            repo,
            &[
                "show",
                "-p",
                "--no-color",
                "--format=commit %H",
                head_sha,
                "--",
            ],
            ctx,
        )
        && let Some((pid, _)) = tip.first()
        && upstream.contains(pid)
    {
        return true;
    }
    if let Some(all) = patch_ids_in(
        repo,
        &["diff-tree", "-p", "--no-color", mb, head_sha, "--"],
        ctx,
    ) && let Some((pid, _)) = all.first()
        && upstream.contains(pid)
    {
        return true;
    }
    false
}

fn normalize_preferred_branch_hk(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("refs/remotes/origin/")
        .or_else(|| trimmed.strip_prefix("origin/"))
        .or_else(|| trimmed.strip_prefix("refs/heads/"))
        .unwrap_or(trimmed);
    crate::git::is_valid_branch_refname(stripped).then(|| stripped.to_string())
}

fn read_remote_refs<'a>(
    repo: &Path,
    ctx: HostGitContext<'_>,
    cache: &'a mut Option<Option<String>>,
) -> Option<&'a str> {
    cache
        .get_or_insert_with(|| {
            git_read(
                repo,
                &["for-each-ref", "--format=%(refname)", "refs/remotes/"],
                ctx,
            )
            .ok()
        })
        .as_deref()
}

fn resolve_repo_remote_info(
    repo: &Path,
    preferred_default: Option<&str>,
    cache: &mut UnsubmittedCache,
    ctx: HostGitContext<'_>,
) -> RepoRemoteInfo {
    let normalized_pref = preferred_default.and_then(normalize_preferred_branch_hk);
    let cache_key = (repo.to_path_buf(), normalized_pref.clone());
    if let Some(cached) = cache.repos.get(&cache_key) {
        return cached.clone();
    }
    let has_remotes = git_read(repo, &["remote"], ctx).is_ok_and(|o| !o.is_empty());
    let has_remote_refs = has_remotes
        && git_read(repo, &["for-each-ref", "--count=1", "refs/remotes/"], ctx)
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
            ctx,
        )
        .ok()
        .filter(|s| !s.is_empty())
        .map(|_| spec.to_string())
    };
    let mut default_ref = None;
    if has_remotes {
        let mut remotes_list: Option<Option<String>> = None;
        if let Some(pref) = &normalized_pref {
            default_ref = resolve_ref(&format!("refs/remotes/origin/{pref}"));
            if default_ref.is_none()
                && let Some(list) = read_remote_refs(repo, ctx, &mut remotes_list)
            {
                for full in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if let Some(short) = full.strip_prefix("refs/remotes/")
                        && !short.ends_with("/HEAD")
                        && short.split_once('/').is_some_and(|(_, br)| br == pref)
                        && let Some(found) = resolve_ref(full)
                    {
                        default_ref = Some(found);
                        break;
                    }
                }
            }
        }
        if default_ref.is_none()
            && let Ok(sym) = git_read(
                repo,
                &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"],
                ctx,
            )
        {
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
            && let Some(list) = read_remote_refs(repo, ctx, &mut remotes_list)
        {
            for full in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
                if let Some(remote) = full
                    .strip_prefix("refs/remotes/")
                    .and_then(|r| r.strip_suffix("/HEAD"))
                    && !remote.is_empty()
                    && !remote.contains('/')
                    && let Ok(sym) = git_read(
                        repo,
                        &[
                            "symbolic-ref",
                            "--short",
                            "-q",
                            &format!("refs/remotes/{remote}/HEAD"),
                        ],
                        ctx,
                    )
                    && let Some(found) = resolve_ref(&format!("refs/remotes/{sym}"))
                {
                    default_ref = Some(found);
                    break;
                }
            }
            if default_ref.is_none() {
                for full in list.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if let Some(short) = full.strip_prefix("refs/remotes/")
                        && !short.ends_with("/HEAD")
                        && short
                            .split_once('/')
                            .is_some_and(|(_, br)| matches!(br, "main" | "master"))
                        && let Some(found) = resolve_ref(full)
                    {
                        default_ref = Some(found);
                        break;
                    }
                }
            }
        }
    }
    if default_ref.is_none()
        && let Some(pref) = &normalized_pref
    {
        default_ref = resolve_ref(&format!("refs/heads/{pref}"));
    }
    if default_ref.is_none() {
        let fallback = default_base(repo, ctx);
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
    cache.repos.insert(cache_key, info.clone());
    info
}

fn landed_unsubmitted(
    repo: &Path,
    head_sha: &str,
    onto_ref: &str,
    cache: &mut UnsubmittedCache,
    ctx: HostGitContext<'_>,
) -> bool {
    if git_test(
        repo,
        &["merge-base", "--is-ancestor", head_sha, onto_ref],
        ctx,
    )
    .unwrap_or(false)
    {
        return true;
    }
    let mb = merge_base_in(repo, head_sha, onto_ref, ctx);
    let onto_sha = git_read(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{onto_ref}^{{commit}}"),
        ],
        ctx,
    )
    .unwrap_or_else(|_| onto_ref.to_string());
    if mb.as_deref() == Some(onto_sha.as_str()) {
        let head_tree = git_read(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{head_sha}^{{tree}}"),
            ],
            ctx,
        )
        .ok()
        .filter(|s| !s.is_empty());
        let onto_tree = git_read(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{onto_ref}^{{tree}}"),
            ],
            ctx,
        )
        .ok()
        .filter(|s| !s.is_empty());
        return head_tree.is_some() && head_tree == onto_tree;
    }
    if landed_patch_id_in(
        repo,
        head_sha,
        onto_ref,
        mb.as_deref(),
        &onto_sha,
        cache,
        ctx,
    ) {
        return true;
    }
    let cherry = git_read(repo, &["cherry", onto_ref, head_sha], ctx).unwrap_or_default();
    if !cherry.is_empty() && cherry.lines().all(|l| l.starts_with('-')) {
        return true;
    }
    let onto_count = git_read(
        repo,
        &[
            "rev-list",
            "--count",
            &format!("{onto_ref}..{head_sha}"),
            "--",
        ],
        ctx,
    )
    .ok()
    .and_then(|s| s.trim().parse::<u32>().ok());
    if onto_count.is_some_and(|c| c <= crate::git::MAX_MERGE_TREE_LANDED_COMMITS)
        && let Ok(mt) = run_git_quarantined_objects(
            repo,
            &[
                "merge-tree",
                "--write-tree",
                "--no-messages",
                "-z",
                onto_ref,
                head_sha,
            ],
            ctx,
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
            ctx,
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
    false
}

fn inspect_unsubmitted_branch(
    repo: &Path,
    branch: &str,
    preferred_default: Option<&str>,
    cache: &mut UnsubmittedCache,
    ctx: HostGitContext<'_>,
) -> UnsubmittedBranchInfo {
    if repo.as_os_str().is_empty()
        || !crate::git::is_valid_branch_refname(branch)
        || !is_git(repo, ctx)
    {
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
        ctx,
    ) else {
        return UnsubmittedBranchInfo::default();
    };
    if head_sha.is_empty() {
        return UnsubmittedBranchInfo::default();
    }
    let remote_info = resolve_repo_remote_info(repo, preferred_default, cache, ctx);
    let same_as_default_without_remote_refs = !remote_info.has_remote_refs
        && remote_info
            .default_ref
            .as_deref()
            .and_then(|dref| {
                git_read(
                    repo,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{dref}^{{commit}}"),
                    ],
                    ctx,
                )
                .ok()
            })
            .is_some_and(|dsha| dsha == head_sha);
    let unpushed_commits: Option<u32> = if !remote_info.has_remotes {
        Some(0)
    } else if remote_info.has_remote_refs {
        git_read(
            repo,
            &["rev-list", "--count", &head_ref, "--not", "--remotes", "--"],
            ctx,
        )
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    } else if same_as_default_without_remote_refs {
        git_read(repo, &["rev-list", "--count", &head_sha, "--"], ctx)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    } else if let Some(onto) = &remote_info.default_ref {
        git_read(
            repo,
            &["rev-list", "--count", &format!("{onto}..{head_sha}"), "--"],
            ctx,
        )
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
    } else {
        git_read(repo, &["rev-list", "--count", &head_sha, "--"], ctx)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
    };
    let remote_onto = remote_info
        .default_ref
        .as_deref()
        .filter(|onto| !remote_info.has_remotes || onto.starts_with("refs/remotes/"));
    let branch_landed = match unpushed_commits {
        Some(n) if n > 0 => {
            remote_onto.map(|onto| landed_unsubmitted(repo, &head_sha, onto, cache, ctx))
        }
        Some(0) => remote_onto.map(|onto| {
            git_test(repo, &["merge-base", "--is-ancestor", &head_sha, onto], ctx).unwrap_or(false)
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
                    "--",
                ],
                ctx,
            )
            .unwrap_or_default()
        } else if !same_as_default_without_remote_refs && let Some(onto) = &remote_info.default_ref
        {
            git_read(
                repo,
                &[
                    "log",
                    "--no-color",
                    "-n",
                    &cap,
                    "--format=%s",
                    &format!("{onto}..{head_sha}"),
                    "--",
                ],
                ctx,
            )
            .unwrap_or_default()
        } else {
            git_read(
                repo,
                &[
                    "log",
                    "--no-color",
                    "-n",
                    &cap,
                    "--format=%s",
                    &head_sha,
                    "--",
                ],
                ctx,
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
                ctx,
            )
            && !rsha.is_empty()
            && git_test(
                repo,
                &["merge-base", "--is-ancestor", &rsha, &head_sha],
                ctx,
            )
            .unwrap_or(false)
        {
            Some(rsha)
        } else {
            None
        };
        let diff_base = if let Some(rb) = remote_branch_base {
            Some(rb)
        } else if !same_as_default_without_remote_refs
            && let Some(onto) = &remote_info.default_ref
            && let Some(mb) = merge_base_in(repo, &head_sha, onto, ctx)
        {
            Some(mb)
        } else {
            let rev_args: Vec<&str> = if remote_info.has_remote_refs {
                vec![
                    "rev-list",
                    "--reverse",
                    &head_ref,
                    "--not",
                    "--remotes",
                    "--",
                ]
            } else {
                vec!["rev-list", "--reverse", &head_sha, "--"]
            };
            git_read(repo, &rev_args, ctx)
                .ok()
                .and_then(|s| s.lines().next().map(str::trim).map(str::to_string))
                .filter(|s| !s.is_empty())
                .and_then(|oldest| {
                    git_read(
                        repo,
                        &["rev-parse", "--verify", "--quiet", &format!("{oldest}^")],
                        ctx,
                    )
                    .ok()
                    .filter(|s| !s.is_empty())
                })
        };

        let short_out = if let Some(base) = diff_base {
            run_git_readonly(
                repo,
                &["diff", "--shortstat", &format!("{base}..{head_sha}"), "--"],
                BoundedStdin::Null,
                ctx,
            )
        } else {
            run_git_readonly(
                repo,
                &[
                    "diff-tree",
                    "--root",
                    "--no-commit-id",
                    "-r",
                    "--shortstat",
                    &head_sha,
                    "--",
                ],
                BoundedStdin::Null,
                ctx,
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

fn inspect_worktree_dirty(wt: &Path, ctx: HostGitContext<'_>) -> Option<(u32, u32)> {
    let out = run_git_readonly(
        wt,
        &["status", "--porcelain", "-z", "--ignore-submodules=all"],
        BoundedStdin::Null,
        ctx,
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(crate::git::parse_porcelain_dirty_counts(&out.stdout))
}

// ── RPC entry points ──

fn inspect_target_entry(
    target: &DiskInspectTarget,
    in_scratch: bool,
    skip_sizes: bool,
    inspect_unsubmitted: bool,
    unsub_cache: &mut UnsubmittedCache,
    procs: Option<&[PathBuf]>,
    budget: &WalkBudget,
    stats: &mut WalkStats,
    ctx: HostGitContext<'_>,
) -> DiskEntryMeasure {
    let (branch_merged, branch_head) = if !in_scratch {
        branch_inspect(Path::new(&target.repo), &target.branch, ctx)
    } else {
        (None, None)
    };
    let unsub = if inspect_unsubmitted && !in_scratch {
        inspect_unsubmitted_branch(
            Path::new(&target.repo),
            &target.branch,
            target.default_branch.as_deref(),
            unsub_cache,
            ctx,
        )
    } else {
        UnsubmittedBranchInfo::default()
    };
    let effective_branch_head = unsub.branch_head.or(branch_head);
    if target.path.is_empty() {
        return DiskEntryMeasure {
            item: target.item.clone(),
            exists: false,
            branch_merged,
            branch_head: effective_branch_head,
            unpushed_commits: unsub.unpushed_commits,
            branch_landed: unsub.branch_landed,
            has_remotes: unsub.has_remotes,
            unpushed_subjects: unsub.unpushed_subjects,
            files_changed: unsub.files_changed,
            insertions: unsub.insertions,
            deletions: unsub.deletions,
            ..Default::default()
        };
    }
    let wt = Path::new(&target.path);
    if !wt.is_dir() {
        return DiskEntryMeasure {
            item: target.item.clone(),
            exists: false,
            branch_merged,
            branch_head: effective_branch_head,
            unpushed_commits: unsub.unpushed_commits,
            branch_landed: unsub.branch_landed,
            has_remotes: unsub.has_remotes,
            unpushed_subjects: unsub.unpushed_subjects,
            files_changed: unsub.files_changed,
            insertions: unsub.insertions,
            deletions: unsub.deletions,
            ..Default::default()
        };
    }
    let dirty = if inspect_unsubmitted && !in_scratch {
        inspect_worktree_dirty(wt, ctx)
    } else {
        None
    };
    let wt_in_use = procs.map(|p| in_use(wt, p));
    if skip_sizes {
        return DiskEntryMeasure {
            item: target.item.clone(),
            exists: true,
            in_use: wt_in_use,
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
            ..Default::default()
        };
    }
    let ttl = if wt_in_use == Some(true) {
        INSPECT_ACTIVE_CACHE_TTL
    } else {
        INSPECT_IDLE_CACHE_TTL
    };
    let (bytes, cache_bytes, caches) =
        measure_worktree_cached(wt, in_scratch, ttl, budget, stats, ctx);
    DiskEntryMeasure {
        item: target.item.clone(),
        exists: true,
        bytes,
        cache_bytes,
        caches,
        in_use: wt_in_use,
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
}

fn disk_inspect_with_budget(
    req: &DiskInspectRequest,
    budget: WalkBudget,
    ctx: HostGitContext<'_>,
) -> (DiskInspectResponse, WalkStats) {
    let started = Instant::now();
    let mut stats = WalkStats::default();
    let mut unsub_cache = UnsubmittedCache::default();
    let root = PathBuf::from(&req.worktrees_root);

    let branch_only = req.scratch.is_empty()
        && !req.entries.is_empty()
        && req.entries.iter().all(|t| t.path.is_empty());
    let skip_sizes = req.skip_sizes || branch_only;
    let skip_orphans = req.skip_orphans || req.worktrees_root.is_empty() || branch_only;
    let mode_label = if branch_only {
        "branch"
    } else if skip_sizes {
        "presence"
    } else {
        "full"
    };

    let needs_procs = !branch_only
        && req
            .entries
            .iter()
            .chain(req.scratch.iter())
            .any(|t| !t.path.is_empty() && Path::new(&t.path).is_dir());
    let procs = if needs_procs { process_dirs() } else { None };

    let mut entries = Vec::with_capacity(req.entries.len());
    for target in &req.entries {
        entries.push(inspect_target_entry(
            target,
            false,
            skip_sizes,
            req.inspect_unsubmitted,
            &mut unsub_cache,
            procs.as_deref(),
            &budget,
            &mut stats,
            ctx,
        ));
    }
    let mut scratch = Vec::with_capacity(req.scratch.len());
    for target in &req.scratch {
        scratch.push(inspect_target_entry(
            target,
            true,
            skip_sizes,
            req.inspect_unsubmitted,
            &mut unsub_cache,
            procs.as_deref(),
            &budget,
            &mut stats,
            ctx,
        ));
    }

    let mut orphans = vec![];
    let (free, total, git, trash_bytes) = if !skip_orphans && !root.as_os_str().is_empty() {
        let known: HashSet<PathBuf> = req
            .entries
            .iter()
            .filter(|e| !e.path.is_empty())
            .map(|e| PathBuf::from(&e.path))
            .collect();
        if let Ok(rd) = fs::read_dir(&root) {
            stats.dirs += 1;
            for d in rd.flatten() {
                let p = d.path();
                if d.file_name() == TRASH
                    || !d.file_type().is_ok_and(|t| t.is_dir())
                    || known.contains(&p)
                {
                    continue;
                }
                let (bytes, _, _) =
                    measure_dir_cached(&p, INSPECT_IDLE_CACHE_TTL, &budget, &mut stats);
                orphans.push(DiskOrphan {
                    path: p.to_string_lossy().into_owned(),
                    bytes,
                });
            }
        }
        orphans.sort_by(|a, b| a.path.cmp(&b.path));
        let trash_path = trash_dir(&root);
        let trash_bytes = if fs::symlink_metadata(&trash_path).is_ok() {
            measure_dir_cached(&trash_path, INSPECT_ACTIVE_CACHE_TTL, &budget, &mut stats).0
        } else {
            0
        };
        let sp = space::measure(&root);
        (
            sp.as_ref().map(|s| s.free),
            sp.as_ref().map(|s| s.total),
            git_version(),
            trash_bytes,
        )
    } else {
        (None, None, None, 0)
    };

    stats.bytes = entries
        .iter()
        .chain(scratch.iter())
        .map(|e| e.bytes)
        .chain(orphans.iter().map(|o| o.bytes))
        .fold(trash_bytes, |acc, b| acc.saturating_add(b));

    tracing::info!(
        mode = mode_label,
        dirs = stats.dirs,
        files = stats.files,
        bytes = stats.bytes,
        cache_hits = stats.cache_hits,
        cache_misses = stats.cache_misses,
        truncated = stats.truncated,
        duration_ms = started.elapsed().as_millis() as u64,
        "disk inspect completed"
    );

    (
        DiskInspectResponse {
            free,
            total,
            git,
            trash: trash_bytes,
            entries,
            scratch,
            orphans,
        },
        stats,
    )
}

pub fn disk_inspect_in(req: &DiskInspectRequest, ctx: HostGitContext<'_>) -> DiskInspectResponse {
    disk_inspect_with_budget(req, WalkBudget::default_inspect(), ctx).0
}

fn cached_procs(slot: &mut Option<Option<Vec<PathBuf>>>) -> Option<&[PathBuf]> {
    slot.get_or_insert_with(process_dirs).as_deref()
}

pub fn disk_reclaim_in(req: &DiskReclaimRequest, ctx: HostGitContext<'_>) -> DiskReclaimResponse {
    let started = Instant::now();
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
    let mut procs_slot: Option<Option<Vec<PathBuf>>> = None;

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
        if wt_exists && cached_procs(&mut procs_slot).is_some_and(|p| in_use(wt, p)) {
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
        if !wt.is_dir() || cached_procs(&mut procs_slot).is_none_or(|p| in_use(wt, p)) {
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
            if !dir.is_dir() || cached_procs(&mut procs_slot).is_none_or(|p| in_use(dir, p)) {
                continue;
            }
            let moved = to_trash(&trash, &c.item, dir, &scratch_cache_dirs(dir));
            if !moved.is_empty() {
                merge_freed(&mut freed, purge(&trash));
            }
        }
    }

    let freed_bytes: u64 = freed.iter().map(|f| f.bytes).sum();
    tracing::info!(
        closed = req.closed_worktrees.len(),
        removed = removed.len(),
        kept = kept.len(),
        freed_bytes,
        duration_ms = started.elapsed().as_millis() as u64,
        "disk reclaim completed"
    );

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
    use std::io::Write;
    use std::sync::MutexGuard;

    static TEST_CACHE_LOCK: Mutex<()> = Mutex::new(());

    fn lock_and_clear_cache() -> MutexGuard<'static, ()> {
        let g = TEST_CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_inspect_cache();
        g
    }

    fn run_git_stdout(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} in {} failed: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn run_git_checked(dir: &Path, args: &[&str]) {
        let _ = run_git_stdout(dir, args);
    }

    fn write_blob(path: &Path, byte: u8, len: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = fs::File::create(path).unwrap();
        f.write_all(&vec![byte; len]).unwrap();
        f.sync_all().unwrap();
    }

    /// Mimics the pre-fix recursive `dir_bytes` walk: counts `(bytes, dirs_opened, files_lstat)`.
    fn naive_dir_walk(dir: &Path) -> (u64, u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let Ok(root_m) = fs::symlink_metadata(dir) else {
            return (0, 0, 0);
        };
        let mut sum = root_m.blocks() * 512;
        let mut dirs = 0u64;
        let mut files = 0u64;
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            let Ok(rd) = fs::read_dir(&d) else {
                continue;
            };
            dirs += 1;
            for e in rd.flatten() {
                let Ok(m) = e.metadata() else {
                    continue;
                };
                sum += m.blocks() * 512;
                if m.is_dir() {
                    todo.push(e.path());
                } else {
                    files += 1;
                }
            }
        }
        (sum, dirs, files)
    }

    struct NaiveReport {
        entry_sizes: Vec<(String, u64, u64, Vec<String>)>,
        scratch_sizes: Vec<(String, u64, u64, Vec<String>)>,
        orphans: Vec<(String, u64)>,
        trash: u64,
        total_dirs: u64,
        total_files: u64,
        duration: Duration,
    }

    fn test_housekeeping_ctx(base: &Path) -> HousekeepingContext {
        let steve_home = base.join(".steve-hk-test");
        let node_home = steve_home.join("data/node");
        HousekeepingContext::open(steve_home, node_home, Some(base.to_path_buf()))
            .expect("HousekeepingContext")
    }

    /// Mimics the pre-fix `disk_inspect` full walk (separate `dir_bytes(c)` + `dir_bytes(wt)` double-walk).
    fn naive_full_inspect(
        root: &Path,
        entries: &[DiskInspectTarget],
        scratch: &[DiskInspectTarget],
        ctx: HostGitContext<'_>,
    ) -> NaiveReport {
        let start = Instant::now();
        let mut total_dirs = 0u64;
        let mut total_files = 0u64;
        let mut entry_sizes = Vec::new();
        for t in entries {
            let wt = Path::new(&t.path);
            let mut s = WalkStats::default();
            let caches = cache_dirs_counted(wt, &mut s, ctx);
            total_dirs += s.dirs;
            let mut cache_bytes = 0u64;
            for c in &caches {
                let (b, d, f) = naive_dir_walk(c);
                cache_bytes += b;
                total_dirs += d;
                total_files += f;
            }
            let (bytes, d, f) = naive_dir_walk(wt);
            total_dirs += d;
            total_files += f;
            let cache_names = caches
                .iter()
                .filter_map(|c| c.strip_prefix(wt).ok())
                .map(|c| c.to_string_lossy().to_string())
                .collect();
            entry_sizes.push((t.item.clone(), bytes, cache_bytes, cache_names));
        }
        let mut scratch_sizes = Vec::new();
        for t in scratch {
            let wt = Path::new(&t.path);
            let mut s = WalkStats::default();
            let caches = marked_caches_counted(wt, &mut s);
            total_dirs += s.dirs;
            let mut cache_bytes = 0u64;
            for c in &caches {
                let (b, d, f) = naive_dir_walk(c);
                cache_bytes += b;
                total_dirs += d;
                total_files += f;
            }
            let (bytes, d, f) = naive_dir_walk(wt);
            total_dirs += d;
            total_files += f;
            let cache_names = caches
                .iter()
                .filter_map(|c| c.strip_prefix(wt).ok())
                .map(|c| c.to_string_lossy().to_string())
                .collect();
            scratch_sizes.push((t.item.clone(), bytes, cache_bytes, cache_names));
        }
        let known: Vec<PathBuf> = entries.iter().map(|e| PathBuf::from(&e.path)).collect();
        let mut orphans = Vec::new();
        if let Ok(rd) = fs::read_dir(root) {
            total_dirs += 1;
            for d in rd.flatten() {
                let p = d.path();
                if d.file_name() == TRASH || !p.is_dir() || known.contains(&p) {
                    continue;
                }
                let (b, dirs, f) = naive_dir_walk(&p);
                total_dirs += dirs;
                total_files += f;
                orphans.push((p.to_string_lossy().into_owned(), b));
            }
        }
        orphans.sort_by(|a, b| a.0.cmp(&b.0));
        let (trash, td, tf) = naive_dir_walk(&trash_dir(root));
        total_dirs += td;
        total_files += tf;
        NaiveReport {
            entry_sizes,
            scratch_sizes,
            orphans,
            trash,
            total_dirs,
            total_files,
            duration: start.elapsed(),
        }
    }

    fn populate_synthetic_worktree(wt: &Path, idx: usize) {
        for i in 0..20 {
            write_blob(&wt.join(format!("src/mod_{i}.rs")), b's', 1024);
        }
        for i in 0..400 {
            write_blob(
                &wt.join(format!("hub-rs/target/debug/deps/obj_{i}.o")),
                b't',
                2048,
            );
        }
        write_blob(&wt.join("hub-rs/target/CACHEDIR.TAG"), b'C', 40);
        // 100 direct packages (> INSPECT_STAMP_MAX_CHILDREN = 32) -> 400 files in node_modules.
        for p in 0..100 {
            for f in 0..4 {
                write_blob(
                    &wt.join(format!("web/node_modules/pkg_{p:03}/f_{f}.js")),
                    b'n',
                    1024,
                );
            }
        }
        for i in 0..100 {
            write_blob(&wt.join(format!(".review/chunk_{i:03}.txt")), b'r', 512);
        }
        for i in 0..10 {
            write_blob(
                &wt.join(format!("{ITEM_BUILD_DIR}/custom/out_{i}.bin")),
                b'b',
                2048,
            );
        }
        // Tracked node_modules: must stay non-cache; unignored CACHEDIR.TAG: must stay non-cache.
        write_blob(&wt.join("vendor/node_modules/a.js"), b'v', 512);
        run_git_checked(wt, &["add", "-f", "vendor/node_modules/a.js"]);
        run_git_checked(
            wt,
            &["commit", "-q", "-m", &format!("add tracked vendor {idx}")],
        );
        write_blob(&wt.join("marked/CACHEDIR.TAG"), b'M', 64);
    }

    fn build_synthetic_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, DiskInspectRequest) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        run_git_checked(&repo, &["init", "-b", "main"]);
        fs::write(
            repo.join(".gitignore"),
            format!("target/\nnode_modules/\n{ITEM_BUILD_DIR}/\n"),
        )
        .unwrap();
        fs::write(repo.join("README.md"), "synthetic\n").unwrap();
        run_git_checked(&repo, &["add", "."]);
        run_git_checked(&repo, &["commit", "-q", "-m", "init"]);

        let root = tmp.path().join("worktrees");
        fs::create_dir_all(&root).unwrap();
        let mut entries = Vec::with_capacity(4);
        for i in 0..4 {
            let wt = root.join(format!("it_{i}"));
            let branch = format!("steve/it_{i}");
            run_git_checked(
                &repo,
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
            populate_synthetic_worktree(&wt, i);
            entries.push(DiskInspectTarget {
                item: format!("it_{i}"),
                path: wt.to_string_lossy().into_owned(),
                repo: repo.to_string_lossy().into_owned(),
                branch,
                default_branch: None,
            });
        }

        let sc_dir = tmp.path().join("scratch/it_scratch");
        for i in 0..20 {
            write_blob(&sc_dir.join(format!("notes/n_{i}.txt")), b's', 512);
        }
        for i in 0..100 {
            write_blob(&sc_dir.join(format!("target/debug/s_{i}.o")), b't', 1024);
        }
        for p in 0..40 {
            write_blob(
                &sc_dir.join(format!("node_modules/m_{p:02}/index.js")),
                b'n',
                1024,
            );
        }
        write_blob(&sc_dir.join("marked/CACHEDIR.TAG"), b'M', 64);

        for o in 0..2 {
            let od = root.join(format!("ORPHAN-{o}"));
            for i in 0..150 {
                write_blob(&od.join(format!("leftover/f_{i:03}.dat")), b'o', 1024);
            }
        }
        for i in 0..50 {
            write_blob(
                &trash_dir(&root).join(format!("it_old@1/0-target/blob_{i:02}")),
                b'x',
                1024,
            );
        }

        let req = DiskInspectRequest {
            worktrees_root: root.to_string_lossy().into_owned(),
            entries,
            scratch: vec![DiskInspectTarget {
                item: "it_scratch".into(),
                path: sc_dir.to_string_lossy().into_owned(),
                repo: String::new(),
                branch: String::new(),
                default_branch: None,
            }],
            skip_sizes: false,
            skip_orphans: false,
            inspect_unsubmitted: false,
        };
        (tmp, repo, root, req)
    }

    #[test]
    fn synthetic_tree_matches_naive_caches_second_tick_and_reuses_disposable_cache() {
        let _guard = lock_and_clear_cache();
        let (tmp, _repo, root, req) = build_synthetic_fixture();
        let hk_ctx = test_housekeeping_ctx(tmp.path());
        let ctx = hk_ctx.host_git_context();

        let naive = naive_full_inspect(&root, &req.entries, &req.scratch, ctx);
        assert!(
            naive.total_files > 4000,
            "synthetic fixture should contain thousands of files, got {}",
            naive.total_files
        );

        // Pre-fix closed-item loop: 4 `inspect_branch` calls each scanned all worktrees + orphans.
        let branch_naive_start = Instant::now();
        let mut branch_naive_dirs = 0u64;
        let mut branch_naive_files = 0u64;
        for _ in 0..req.entries.len() {
            if let Ok(rd) = fs::read_dir(&root) {
                branch_naive_dirs += 1;
                for d in rd.flatten() {
                    if d.file_name() == TRASH || !d.path().is_dir() {
                        continue;
                    }
                    let (_, dirs, files) = naive_dir_walk(&d.path());
                    branch_naive_dirs += dirs;
                    branch_naive_files += files;
                }
            }
        }
        let branch_naive_elapsed = branch_naive_start.elapsed();

        // Tick 1: cold full inspect (single-pass walk, no duplicate cache walk).
        let t1_start = Instant::now();
        let (resp1, stats1) = disk_inspect_with_budget(&req, WalkBudget::default_inspect(), ctx);
        let t1_elapsed = t1_start.elapsed();

        assert!(!stats1.truncated);
        assert_eq!(resp1.trash, naive.trash);
        assert_eq!(
            resp1
                .orphans
                .iter()
                .map(|o| (o.path.clone(), o.bytes))
                .collect::<Vec<_>>(),
            naive.orphans
        );
        for (got, (item, n_bytes, n_cache_bytes, n_caches)) in
            resp1.entries.iter().zip(&naive.entry_sizes)
        {
            assert_eq!(&got.item, item);
            assert!(got.exists);
            assert_eq!(got.bytes, *n_bytes, "bytes mismatch for {item}");
            assert_eq!(
                got.cache_bytes, *n_cache_bytes,
                "cache_bytes mismatch for {item}"
            );
            assert_eq!(&got.caches, n_caches, "caches mismatch for {item}");
            assert!(
                !got.caches.iter().any(|c| c.contains("vendor/node_modules")),
                "tracked vendor/node_modules must stay non-cache: {:?}",
                got.caches
            );
            assert!(
                !got.caches.iter().any(|c| c == "marked"),
                "unignored marked/CACHEDIR.TAG must stay non-cache: {:?}",
                got.caches
            );
            assert!(
                got.caches
                    .iter()
                    .any(|c| c == &format!("{ITEM_BUILD_DIR}/custom")),
                "expected item build dir in caches: {:?}",
                got.caches
            );
        }
        for (got, (item, n_bytes, n_cache_bytes, n_caches)) in
            resp1.scratch.iter().zip(&naive.scratch_sizes)
        {
            assert_eq!(&got.item, item);
            assert_eq!(got.bytes, *n_bytes);
            assert_eq!(got.cache_bytes, *n_cache_bytes);
            assert_eq!(&got.caches, n_caches);
            assert!(got.caches.iter().any(|c| c == "marked"));
        }
        assert!(
            stats1.files < naive.total_files,
            "single-pass must visit strictly fewer files than double-walking naive: {} vs {}",
            stats1.files,
            naive.total_files
        );

        // Tick 2: unchanged tree hits mtime-keyed cache completely.
        let t2_start = Instant::now();
        let (resp2, stats2) = disk_inspect_with_budget(&req, WalkBudget::default_inspect(), ctx);
        let t2_elapsed = t2_start.elapsed();
        assert_eq!(resp2.entries, resp1.entries);
        assert_eq!(resp2.scratch, resp1.scratch);
        assert_eq!(resp2.orphans, resp1.orphans);
        assert_eq!(resp2.trash, resp1.trash);
        assert_eq!(stats2.files, 0, "unchanged tick must visit 0 files");
        assert_eq!(
            stats2.dirs, 1,
            "unchanged tick should only read worktrees_root once"
        );
        assert!(stats2.cache_hits >= 8 && stats2.cache_misses == 0);

        // Tick 3: mutate non-cache file inside wt0; wt0 rewalks non-cache while target/node_modules hit DIR_SIZE_CACHE.
        let wt0 = Path::new(&req.entries[0].path);
        let old_wt0 = resp1.entries[0].clone();
        write_blob(&wt0.join("src/added.rs"), b'a', 4096);
        let t3_start = Instant::now();
        let (resp3, stats3) = disk_inspect_with_budget(&req, WalkBudget::default_inspect(), ctx);
        let t3_elapsed = t3_start.elapsed();
        let new_wt0 = &resp3.entries[0];
        assert!(new_wt0.bytes > old_wt0.bytes);
        assert_eq!(new_wt0.cache_bytes, old_wt0.cache_bytes);
        assert!(
            stats3.files < 200,
            "source change in wt0 must reuse disposable dir caches and visit < 200 files, visited {}",
            stats3.files
        );
        assert!(stats3.cache_hits > 0);

        // Tick 4: mutate inside wt0/hub-rs/target/debug/; both cache_bytes and bytes update to match naive.
        write_blob(&wt0.join("hub-rs/target/debug/fresh.bin"), b'f', 8192);
        let (resp4, stats4) = disk_inspect_with_budget(&req, WalkBudget::default_inspect(), ctx);
        let mut s_check = WalkStats::default();
        let wt0_caches = cache_dirs_counted(wt0, &mut s_check, ctx);
        let expected_cache_bytes: u64 = wt0_caches.iter().map(|c| naive_dir_walk(c).0).sum();
        let expected_total_bytes = naive_dir_walk(wt0).0;
        assert_eq!(resp4.entries[0].cache_bytes, expected_cache_bytes);
        assert_eq!(resp4.entries[0].bytes, expected_total_bytes);
        assert!(resp4.entries[0].cache_bytes > new_wt0.cache_bytes);

        eprintln!(
            "MEASURE synthetic_naive_full: dirs={} files={} elapsed_ms={:.2} bytes={}",
            naive.total_dirs,
            naive.total_files,
            naive.duration.as_secs_f64() * 1000.0,
            stats1.bytes
        );
        eprintln!(
            "MEASURE synthetic_naive_branch_4x_loop: dirs={} files={} elapsed_ms={:.2}",
            branch_naive_dirs,
            branch_naive_files,
            branch_naive_elapsed.as_secs_f64() * 1000.0
        );
        eprintln!(
            "MEASURE tick1_cold_full: dirs={} files={} hits={} misses={} elapsed_ms={:.2} bytes={}",
            stats1.dirs,
            stats1.files,
            stats1.cache_hits,
            stats1.cache_misses,
            t1_elapsed.as_secs_f64() * 1000.0,
            stats1.bytes
        );
        eprintln!(
            "MEASURE tick2_warm_unchanged: dirs={} files={} hits={} misses={} elapsed_ms={:.2}",
            stats2.dirs,
            stats2.files,
            stats2.cache_hits,
            stats2.cache_misses,
            t2_elapsed.as_secs_f64() * 1000.0
        );
        eprintln!(
            "MEASURE tick3_wt0_src_added: dirs={} files={} hits={} misses={} elapsed_ms={:.2}",
            stats3.dirs,
            stats3.files,
            stats3.cache_hits,
            stats3.cache_misses,
            t3_elapsed.as_secs_f64() * 1000.0
        );
        eprintln!(
            "MEASURE tick4_wt0_target_updated: dirs={} files={} hits={} misses={}",
            stats4.dirs, stats4.files, stats4.cache_hits, stats4.cache_misses
        );
    }

    #[test]
    fn branch_only_and_presence_only_inspect_skip_orphan_and_size_walks() {
        let _guard = lock_and_clear_cache();
        let (tmp, repo, root, full_req) = build_synthetic_fixture();
        let hk_ctx = test_housekeeping_ctx(tmp.path());
        let ctx = hk_ctx.host_git_context();

        // Fast-forward `main` to `steve/it_0` so `steve/it_0` is merged, and advance `steve/it_1`
        // so it remains unmerged ahead of `main`.
        run_git_checked(&repo, &["merge", "-q", "--ff-only", "steve/it_0"]);
        let wt1 = Path::new(&full_req.entries[1].path);
        write_blob(&wt1.join("unmerged.txt"), b'u', 128);
        run_git_checked(wt1, &["add", "unmerged.txt"]);
        run_git_checked(wt1, &["commit", "-q", "-m", "ahead of main"]);

        // 1. New Hub `branch` request (`worktrees_root = ""`, `skip_sizes = true`, `skip_orphans = true`).
        let branch_req_new = DiskInspectRequest {
            worktrees_root: String::new(),
            entries: vec![DiskInspectTarget {
                item: String::new(),
                path: String::new(),
                repo: repo.to_string_lossy().into_owned(),
                branch: "steve/it_1".into(),
                default_branch: None,
            }],
            scratch: vec![],
            skip_sizes: true,
            skip_orphans: true,
            inspect_unsubmitted: false,
        };
        let (r_new, s_new) =
            disk_inspect_with_budget(&branch_req_new, WalkBudget::default_inspect(), ctx);
        assert_eq!(s_new.dirs, 0);
        assert_eq!(s_new.files, 0);
        assert_eq!(s_new.bytes, 0);
        assert!(r_new.orphans.is_empty());
        assert_eq!(r_new.trash, 0);
        assert_eq!(r_new.entries[0].branch_merged, Some(false));
        assert!(r_new.entries[0].branch_head.is_some());

        // 2. Older Hub simulating legacy `inspect_branch` (`worktrees_root` populated, flags false, path empty).
        let branch_req_legacy = DiskInspectRequest {
            worktrees_root: root.to_string_lossy().into_owned(),
            entries: vec![DiskInspectTarget {
                item: String::new(),
                path: String::new(),
                repo: repo.to_string_lossy().into_owned(),
                branch: "steve/it_0".into(),
                default_branch: None,
            }],
            scratch: vec![],
            skip_sizes: false,
            skip_orphans: false,
            inspect_unsubmitted: false,
        };
        let (r_old, s_old) =
            disk_inspect_with_budget(&branch_req_legacy, WalkBudget::default_inspect(), ctx);
        assert_eq!(s_old.dirs, 0);
        assert_eq!(s_old.files, 0);
        assert_eq!(s_old.bytes, 0);
        assert!(r_old.orphans.is_empty());
        assert_eq!(r_old.entries[0].branch_merged, Some(true));

        // 3. `presence` mode (`skip_sizes = true`, `skip_orphans = true`, non-empty path).
        let presence_req = DiskInspectRequest {
            worktrees_root: String::new(),
            entries: full_req.entries.clone(),
            scratch: vec![],
            skip_sizes: true,
            skip_orphans: true,
            inspect_unsubmitted: false,
        };
        let (r_pres, s_pres) =
            disk_inspect_with_budget(&presence_req, WalkBudget::default_inspect(), ctx);
        assert_eq!(s_pres.dirs, 0);
        assert_eq!(s_pres.files, 0);
        assert_eq!(s_pres.bytes, 0);
        assert!(r_pres.orphans.is_empty());
        assert!(
            r_pres
                .entries
                .iter()
                .all(|e| e.exists && e.bytes == 0 && e.cache_bytes == 0)
        );

        eprintln!(
            "MEASURE branch_and_presence_modes: new_dirs={} legacy_dirs={} presence_dirs={} files=0",
            s_new.dirs, s_old.dirs, s_pres.dirs
        );
    }

    #[test]
    fn bounded_walk_truncates_without_poisoning_cache_and_reclaim_invalidates() {
        let _guard = lock_and_clear_cache();
        let (tmp, repo, root, req) = build_synthetic_fixture();
        let hk_ctx = test_housekeeping_ctx(tmp.path());
        let ctx = hk_ctx.host_git_context();
        let naive = naive_full_inspect(&root, &req.entries, &req.scratch, ctx);

        // 1. Tight entry budget hits truncation without poisoning the cache.
        let tiny_budget = WalkBudget {
            max_entries: 50,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        let (_r_trunc, s_trunc) = disk_inspect_with_budget(&req, tiny_budget, ctx);
        assert!(
            s_trunc.truncated,
            "expected tiny budget to truncate: {s_trunc:?}"
        );

        // 2. Subsequent full-budget call completes cleanly and matches naive baseline.
        let (r_full, s_full) = disk_inspect_with_budget(&req, WalkBudget::default_inspect(), ctx);
        assert!(!s_full.truncated);
        for (got, (item, n_bytes, n_cache_bytes, _)) in
            r_full.entries.iter().zip(&naive.entry_sizes)
        {
            assert_eq!(got.bytes, *n_bytes, "truncated walk poisoned {item}");
            assert_eq!(got.cache_bytes, *n_cache_bytes);
        }

        // 3. Reclaim caches via `disk_reclaim_in` on an idle worktree under low free floor and verify cache invalidation.
        let wt0_caches = cache_dirs_in(Path::new(&req.entries[0].path), ctx);
        assert!(!wt0_caches.is_empty());
        let reclaim_resp = disk_reclaim_in(
            &DiskReclaimRequest {
                worktrees_root: root.to_string_lossy().into_owned(),
                git_projects: vec![repo.to_string_lossy().into_owned()],
                closed_worktrees: vec![],
                idle_worktrees: vec![ReclaimCacheTarget {
                    item: "it_0".into(),
                    path: req.entries[0].path.clone(),
                }],
                ended_scratch: vec![],
                low_bytes: u64::MAX,
            },
            ctx,
        );
        assert!(
            reclaim_resp
                .freed
                .iter()
                .any(|f| f.item == "it_0" && f.bytes > 0),
            "expected idle caches freed: {reclaim_resp:?}"
        );

        let (r_after, s_after) = disk_inspect_with_budget(&req, WalkBudget::default_inspect(), ctx);
        assert_eq!(r_after.entries[0].cache_bytes, 0);
        assert!(r_after.entries[0].caches.is_empty());
        assert!(r_after.entries[0].bytes < r_full.entries[0].bytes);
        assert_eq!(
            r_after.entries[0].bytes,
            naive_dir_walk(Path::new(&req.entries[0].path)).0
        );
        // Trash was purged too: `.trash` itself remains as an empty directory (whose own
        // `st_blocks * 512` is 0 on APFS and 4096 on ext4), and its cached size is invalidated.
        let trash_path = trash_dir(&root);
        assert!(
            fs::read_dir(&trash_path).unwrap().next().is_none(),
            "expected .trash to contain no entries after purge"
        );
        assert!(
            r_after.trash < r_full.trash,
            "expected cached trash bytes to drop after purge: before={}, after={}",
            r_full.trash,
            r_after.trash
        );
        let r_after_trash = r_after.trash;
        assert_eq!(r_after_trash, naive_dir_walk(&trash_path).0);
        // Unchanged it_1..it_3 stayed cached.
        assert!(s_after.cache_hits > 0);
    }

    #[test]
    fn disk_inspect_reports_unpushed_absent_branch_dirty_worktree_and_excludes_landed() {
        let tmp = tempfile::tempdir().unwrap();
        let hk_ctx = test_housekeeping_ctx(tmp.path());
        let ctx = hk_ctx.host_git_context();
        let bare = tmp.path().join("origin.git");
        let seed = tmp.path().join("seed");
        let repo = tmp.path().join("repo");
        let wts = tmp.path().join("worktrees");
        fs::create_dir_all(&bare).unwrap();
        fs::create_dir_all(&seed).unwrap();
        fs::create_dir_all(&wts).unwrap();

        run_git_checked(&bare, &["init", "--bare", "-q"]);
        run_git_checked(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

        run_git_checked(&seed, &["init", "-q", "-b", "main"]);
        run_git_checked(&seed, &["config", "user.name", "Test"]);
        run_git_checked(&seed, &["config", "user.email", "test@example.invalid"]);
        fs::write(seed.join("README.md"), "m0\n").unwrap();
        run_git_checked(&seed, &["add", "."]);
        run_git_checked(&seed, &["commit", "-q", "-m", "m0"]);
        run_git_checked(&seed, &["remote", "add", "origin", &bare.to_string_lossy()]);
        run_git_checked(&seed, &["push", "-q", "-u", "origin", "main"]);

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
        run_git_checked(&repo, &["config", "user.name", "Test"]);
        run_git_checked(&repo, &["config", "user.email", "test@example.invalid"]);

        // 1. Absent worktree, unpushed branch commits.
        let wt_absent = wts.join("ST-1");
        run_git_checked(&repo, &["branch", "steve/st-1", "origin/main"]);
        run_git_checked(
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
        run_git_checked(&wt_absent, &["add", "."]);
        run_git_checked(
            &wt_absent,
            &["commit", "-q", "-m", "feat: absent wt commit"],
        );
        run_git_checked(&repo, &["worktree", "remove", &wt_absent.to_string_lossy()]);

        // 2. Existing dirty worktree (tracked + untracked), branch at origin/main.
        let wt_dirty = wts.join("ST-2");
        run_git_checked(&repo, &["branch", "steve/st-2", "origin/main"]);
        run_git_checked(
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
        run_git_checked(&repo, &["branch", "steve/st-3", "origin/main"]);
        run_git_checked(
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
        run_git_checked(&wt_landed, &["add", "."]);
        run_git_checked(&wt_landed, &["commit", "-q", "-m", "fix: landed elsewhere"]);
        let landed_sha = run_git_stdout(&wt_landed, &["rev-parse", "HEAD"]);
        fs::write(seed.join("upstream.txt"), "upstream move\n").unwrap();
        run_git_checked(&seed, &["add", "."]);
        run_git_checked(&seed, &["commit", "-q", "-m", "chore: upstream move"]);
        run_git_checked(
            &seed,
            &["fetch", "-q", &repo.to_string_lossy(), &landed_sha],
        );
        run_git_checked(&seed, &["cherry-pick", &landed_sha]);
        run_git_checked(&seed, &["push", "-q", "origin", "main"]);
        run_git_checked(&repo, &["fetch", "-q", "origin"]);
        run_git_checked(&repo, &["worktree", "remove", &wt_landed.to_string_lossy()]);

        let resp = disk_inspect_in(
            &DiskInspectRequest {
                worktrees_root: wts.to_string_lossy().into_owned(),
                entries: vec![
                    DiskInspectTarget {
                        item: "ST-1".into(),
                        path: wt_absent.to_string_lossy().into_owned(),
                        repo: repo.to_string_lossy().into_owned(),
                        branch: "steve/st-1".into(),
                        default_branch: None,
                    },
                    DiskInspectTarget {
                        item: "ST-2".into(),
                        path: wt_dirty.to_string_lossy().into_owned(),
                        repo: repo.to_string_lossy().into_owned(),
                        branch: "steve/st-2".into(),
                        default_branch: None,
                    },
                    DiskInspectTarget {
                        item: "ST-3".into(),
                        path: wt_landed.to_string_lossy().into_owned(),
                        repo: repo.to_string_lossy().into_owned(),
                        branch: "steve/st-3".into(),
                        default_branch: None,
                    },
                ],
                scratch: vec![],
                skip_sizes: true,
                skip_orphans: true,
                inspect_unsubmitted: true,
            },
            ctx,
        );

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

        // P1-2 & P2-1: project `default_branch = "pre-online"` overrides `origin/main` landing check,
        // and invalid refnames fail closed without invoking git.
        run_git_checked(&seed, &["checkout", "-q", "-b", "pre-online", "main"]);
        std::fs::write(seed.join("train.txt"), "base\n").unwrap();
        run_git_checked(&seed, &["add", "."]);
        run_git_checked(&seed, &["commit", "-q", "-m", "chore: pre-online base"]);
        run_git_checked(&seed, &["push", "-q", "-u", "origin", "pre-online"]);
        run_git_checked(&repo, &["fetch", "-q", "origin"]);

        let wt_pre = wts.join("ST-4");
        run_git_checked(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "steve/st-4",
                &wt_pre.to_string_lossy(),
                "origin/pre-online",
            ],
        );
        std::fs::write(wt_pre.join("pre_only.txt"), "line\n").unwrap();
        run_git_checked(&wt_pre, &["add", "."]);
        run_git_checked(&wt_pre, &["commit", "-q", "-m", "feat: pre-online commit"]);
        let pre_sha = git_read(&wt_pre, &["rev-parse", "HEAD"], ctx).unwrap();
        std::fs::write(seed.join("train_advance.txt"), "adv\n").unwrap();
        run_git_checked(&seed, &["add", "."]);
        run_git_checked(&seed, &["commit", "-q", "-m", "chore: advance pre-online"]);
        run_git_checked(&seed, &["fetch", "-q", &repo.to_string_lossy(), &pre_sha]);
        run_git_checked(&seed, &["cherry-pick", &pre_sha]);
        run_git_checked(&seed, &["push", "-q", "origin", "pre-online"]);
        run_git_checked(&repo, &["fetch", "-q", "origin"]);
        run_git_checked(&repo, &["worktree", "remove", &wt_pre.to_string_lossy()]);

        let resp_pre = disk_inspect_in(
            &DiskInspectRequest {
                worktrees_root: wts.to_string_lossy().into_owned(),
                entries: vec![
                    DiskInspectTarget {
                        item: "ST-4".into(),
                        path: wt_pre.to_string_lossy().into_owned(),
                        repo: repo.to_string_lossy().into_owned(),
                        branch: "steve/st-4".into(),
                        default_branch: Some("pre-online".into()),
                    },
                    DiskInspectTarget {
                        item: "ST-BAD".into(),
                        path: String::new(),
                        repo: repo.to_string_lossy().into_owned(),
                        branch: "-invalid..ref".into(),
                        default_branch: None,
                    },
                ],
                scratch: vec![],
                skip_sizes: true,
                skip_orphans: true,
                inspect_unsubmitted: true,
            },
            ctx,
        );
        assert_eq!(resp_pre.entries[0].branch_landed, Some(true));
        assert!(resp_pre.entries[0].unpushed_subjects.is_empty());
        assert_eq!(resp_pre.entries[1].unpushed_commits, None);
        assert_eq!(resp_pre.entries[1].branch_head, None);
    }
}
