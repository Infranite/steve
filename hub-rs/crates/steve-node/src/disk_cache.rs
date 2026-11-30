//! Incremental, mtime-validated disk usage cache and per-volume bucket summary.
//!
//! Avoids repeated full-tree walks across multi-GB target/dependency directories:
//! - Workspace entries (`entries` / `scratch`) cache `(total_bytes, cache_bytes, caches)` keyed by
//!   canonical path and a fast metadata fingerprint over the workspace root, immediate children,
//!   and discovered artifact roots.
//! - On a cache miss, a single recursive walk computes both total bytes and reclaimable artifact
//!   bytes at once (never traversing trees twice), reusing cached child-directory subtree sizes
//!   when child `(mtime_ns, ctime_ns)` is unchanged.
//! - Per-volume bucket summaries updated during `disk_inspect` and adjusted on `disk_reclaim` let
//!   `vitals::measure` report volume location sizes in O(1) with zero directory traversal.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Cached workspace occupancy lifetime while an item or directory is active/mutable.
pub const DISK_CACHE_ACTIVE_TTL: Duration = Duration::from_secs(120);
/// Cached workspace occupancy lifetime for closed/cold directories.
pub const DISK_CACHE_COLD_TTL: Duration = Duration::from_secs(1800);
/// Child directory subtree cache lifetime for incremental re-measurement when siblings edit.
pub const DISK_CACHE_SUBDIR_TTL: Duration = Duration::from_secs(300);
/// Minimum spacing between full re-walks of the same directory when compilation churns mtimes.
pub const DISK_CACHE_MIN_REVALIDATE: Duration = Duration::from_secs(15);
/// Maximum cached workspace entries retained in memory.
pub const DISK_CACHE_MAX_ENTRIES: usize = 512;
/// Maximum cached child-directory subtrees retained in memory.
pub const DISK_CACHE_SUBDIR_MAX_ENTRIES: usize = 4096;
/// Maximum subdirectory depth searched for toolchain build artifact directories
/// (deep enough for nested worktrees like `<item>/wt/<pr>/<sub>/target`).
pub const ARTIFACT_SCAN_DEPTH: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MeasuredWorkspace {
    pub bytes: u64,
    pub cache_bytes: u64,
    pub caches: Vec<String>,
}

#[derive(Debug, Clone)]
struct WorkspaceCacheEntry {
    fingerprint: u64,
    extra_paths: Vec<String>,
    artifact_abs: Vec<PathBuf>,
    measured_at: Instant,
    measurement: MeasuredWorkspace,
}

#[derive(Debug, Clone, Copy)]
struct SubdirCacheEntry {
    mtime_ns: i128,
    ctime_ns: i128,
    bytes: u64,
    measured_at: Instant,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct VolumeBucketMetrics {
    pub worktree_bytes: u64,
    pub worktree_reclaimable: u64,
    pub scratch_bytes: u64,
    pub scratch_reclaimable: u64,
    pub trash_bytes: u64,
    pub has_worktrees: bool,
    pub has_scratch: bool,
    pub has_trash: bool,
    pub updated_at: Option<Instant>,
}

#[derive(Default)]
struct CacheState {
    workspaces: HashMap<PathBuf, WorkspaceCacheEntry>,
    subdirs: HashMap<PathBuf, SubdirCacheEntry>,
    volume_buckets: HashMap<String, VolumeBucketMetrics>,
}

fn state() -> &'static Mutex<CacheState> {
    static STATE: OnceLock<Mutex<CacheState>> = OnceLock::new();
    STATE.get_or_init(Default::default)
}

fn key_path(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

fn stamps(meta: &fs::Metadata) -> (i128, i128) {
    let m = (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128);
    let c = (meta.ctime() as i128) * 1_000_000_000 + (meta.ctime_nsec() as i128);
    (m, c)
}

fn workspace_fingerprint(root: &Path, artifact_abs: &[PathBuf]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Ok(meta) = fs::symlink_metadata(root) {
        let (m, c) = stamps(&meta);
        m.hash(&mut h);
        c.hash(&mut h);
    }
    if let Ok(rd) = fs::read_dir(root) {
        let mut children: Vec<(String, i128, i128, u64)> = rd
            .flatten()
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                let (m, c) = stamps(&meta);
                Some((
                    e.file_name().to_string_lossy().into_owned(),
                    m,
                    c,
                    meta.len(),
                ))
            })
            .collect();
        children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        children.hash(&mut h);
    }
    for art in artifact_abs {
        art.hash(&mut h);
        if let Ok(meta) = fs::symlink_metadata(art) {
            let (m, c) = stamps(&meta);
            m.hash(&mut h);
            c.hash(&mut h);
        } else {
            0u8.hash(&mut h);
        }
    }
    h.finish()
}

fn raw_dir_bytes(dir: &Path) -> u64 {
    let mut sum = fs::symlink_metadata(dir).map_or(0, |m| m.blocks() * 512);
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(rd) = fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(meta) = fs::symlink_metadata(e.path()) else {
                continue;
            };
            sum = sum.saturating_add(meta.blocks() * 512);
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                todo.push(e.path());
            }
        }
    }
    sum
}

/// Measure a workspace directory once with incremental subtree caching, returning both total bytes
/// and reclaimable artifact bytes from a single traversal.
pub(crate) fn measure_workspace_cached(
    root: &Path,
    extra_paths: &[String],
    discover_artifacts: impl FnOnce(&Path, &[String]) -> Vec<PathBuf>,
    active: bool,
) -> MeasuredWorkspace {
    let key = key_path(root);
    let ttl = if active {
        DISK_CACHE_ACTIVE_TTL
    } else {
        DISK_CACHE_COLD_TTL
    };
    let now = Instant::now();
    {
        let guard = state().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.workspaces.get(&key)
            && entry.extra_paths == extra_paths
        {
            let age = now.saturating_duration_since(entry.measured_at);
            if age < DISK_CACHE_MIN_REVALIDATE
                || (age < ttl
                    && workspace_fingerprint(&key, &entry.artifact_abs) == entry.fingerprint)
            {
                metrics::counter!("steve_node_disk_cache_requests_total", "result" => "hit")
                    .increment(1);
                return entry.measurement.clone();
            }
        }
    }

    metrics::counter!("steve_node_disk_cache_requests_total", "result" => "miss").increment(1);
    let artifact_abs = discover_artifacts(root, extra_paths);
    let art_set: BTreeSet<PathBuf> = artifact_abs.iter().map(|p| key_path(p)).collect();
    let caches: Vec<String> = artifact_abs
        .iter()
        .filter_map(|p| p.strip_prefix(root).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    // Pre-snapshot existing subdir cache so we do not hold the mutex while doing disk IO.
    let subdir_snapshot: HashMap<PathBuf, SubdirCacheEntry> = {
        let guard = state().lock().unwrap_or_else(|e| e.into_inner());
        guard.subdirs.clone()
    };
    let mut new_subdirs: Vec<(PathBuf, SubdirCacheEntry)> = Vec::new();

    let (total_bytes, cache_bytes) = walk_single_pass(
        root,
        &key,
        &art_set,
        &subdir_snapshot,
        &mut new_subdirs,
        now,
    );

    let fp = workspace_fingerprint(&key, &artifact_abs);
    let measurement = MeasuredWorkspace {
        bytes: total_bytes,
        cache_bytes,
        caches,
    };

    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if guard.workspaces.len() >= DISK_CACHE_MAX_ENTRIES {
        guard.workspaces.clear();
    }
    guard.workspaces.insert(
        key,
        WorkspaceCacheEntry {
            fingerprint: fp,
            extra_paths: extra_paths.to_vec(),
            artifact_abs,
            measured_at: now,
            measurement: measurement.clone(),
        },
    );
    if guard.subdirs.len() + new_subdirs.len() >= DISK_CACHE_SUBDIR_MAX_ENTRIES {
        guard.subdirs.clear();
    }
    for (p, s) in new_subdirs {
        guard.subdirs.insert(p, s);
    }

    measurement
}

/// Measure a standalone directory (e.g., an orphan dir or trash dir) with mtime caching.
pub(crate) fn measure_dir_cached(dir: &Path) -> u64 {
    let key = key_path(dir);
    let Ok(meta) = fs::symlink_metadata(&key) else {
        return 0;
    };
    if !meta.file_type().is_dir() {
        return meta.blocks() * 512;
    }
    let (m, c) = stamps(&meta);
    let now = Instant::now();
    {
        let guard = state().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.subdirs.get(&key)
            && entry.mtime_ns == m
            && entry.ctime_ns == c
            && now.saturating_duration_since(entry.measured_at) < DISK_CACHE_SUBDIR_TTL
        {
            metrics::counter!("steve_node_disk_cache_requests_total", "result" => "hit")
                .increment(1);
            return entry.bytes;
        }
    }
    metrics::counter!("steve_node_disk_cache_requests_total", "result" => "miss").increment(1);
    let bytes = raw_dir_bytes(&key);
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if guard.subdirs.len() >= DISK_CACHE_SUBDIR_MAX_ENTRIES {
        guard.subdirs.clear();
    }
    guard.subdirs.insert(
        key,
        SubdirCacheEntry {
            mtime_ns: m,
            ctime_ns: c,
            bytes,
            measured_at: now,
        },
    );
    bytes
}

fn has_nested_artifact(dir_key: &Path, art_set: &BTreeSet<PathBuf>) -> bool {
    art_set
        .iter()
        .any(|a| a != dir_key && a.starts_with(dir_key))
}

fn walk_single_pass(
    root: &Path,
    root_key: &Path,
    art_set: &BTreeSet<PathBuf>,
    subdir_snapshot: &HashMap<PathBuf, SubdirCacheEntry>,
    new_subdirs: &mut Vec<(PathBuf, SubdirCacheEntry)>,
    now: Instant,
) -> (u64, u64) {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return (0, 0);
    };
    let mut total_bytes = root_meta.blocks() * 512;
    let mut cache_bytes = 0u64;
    let mut stack: Vec<(PathBuf, PathBuf, bool)> =
        vec![(root.to_path_buf(), root_key.to_path_buf(), false)];

    while let Some((dir, dir_key, in_artifact)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            let entry_bytes = meta.blocks() * 512;
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let p_key = dir_key.join(entry.file_name());
                let is_art = in_artifact || art_set.contains(&p_key);
                let nested = !is_art && has_nested_artifact(&p_key, art_set);
                let (m, c) = stamps(&meta);

                // Reuse cached child subtree size when the directory has no deeper split artifact
                // paths inside it and its `(mtime_ns, ctime_ns)` hasn't changed within TTL.
                if !nested
                    && let Some(cached) = subdir_snapshot.get(&p_key)
                    && cached.mtime_ns == m
                    && cached.ctime_ns == c
                    && now.saturating_duration_since(cached.measured_at) < DISK_CACHE_SUBDIR_TTL
                {
                    total_bytes = total_bytes.saturating_add(cached.bytes);
                    if is_art {
                        cache_bytes = cache_bytes.saturating_add(cached.bytes);
                    }
                    continue;
                }

                // Compute whole child subtree directly when inside an artifact or leaf subtree so
                // we can cache the child directory size accurately too.
                if is_art || !nested {
                    let sub_bytes = raw_dir_bytes(&p);
                    total_bytes = total_bytes.saturating_add(sub_bytes);
                    if is_art {
                        cache_bytes = cache_bytes.saturating_add(sub_bytes);
                    }
                    new_subdirs.push((
                        p_key,
                        SubdirCacheEntry {
                            mtime_ns: m,
                            ctime_ns: c,
                            bytes: sub_bytes,
                            measured_at: now,
                        },
                    ));
                } else {
                    total_bytes = total_bytes.saturating_add(entry_bytes);
                    stack.push((p, p_key, false));
                }
            } else {
                total_bytes = total_bytes.saturating_add(entry_bytes);
                if in_artifact {
                    cache_bytes = cache_bytes.saturating_add(entry_bytes);
                }
            }
        }
    }
    (total_bytes, cache_bytes)
}

/// Drop cached measurements for `path` and any child subtrees underneath it after mutation/reclaim.
pub(crate) fn invalidate_path(path: &Path) {
    let key = key_path(path);
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .workspaces
        .retain(|k, _| k != &key && !k.starts_with(&key) && !key.starts_with(k));
    guard
        .subdirs
        .retain(|k, _| k != &key && !k.starts_with(&key) && !key.starts_with(k));
}

pub(crate) fn record_worktree_volume(volume_id: &str, bytes: u64, reclaimable: u64, trash: u64) {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let entry = guard
        .volume_buckets
        .entry(volume_id.to_string())
        .or_default();
    entry.worktree_bytes = bytes;
    entry.worktree_reclaimable = reclaimable;
    entry.trash_bytes = trash;
    entry.has_worktrees = true;
    entry.has_trash = trash > 0;
    entry.updated_at = Some(Instant::now());
}

pub(crate) fn record_scratch_volume(volume_id: &str, bytes: u64, reclaimable: u64) {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let entry = guard
        .volume_buckets
        .entry(volume_id.to_string())
        .or_default();
    entry.scratch_bytes = bytes;
    entry.scratch_reclaimable = reclaimable;
    entry.has_scratch = true;
    entry.updated_at = Some(Instant::now());
}

pub(crate) fn adjust_after_reclaim(volume_id: &str, freed_bytes: u64) {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.volume_buckets.get_mut(volume_id) {
        // Conservatively shed from reclaimable estimates without inventing unmeasured splits; next
        // full inspect will refresh exact totals.
        entry.worktree_reclaimable = entry.worktree_reclaimable.saturating_sub(freed_bytes);
        entry.scratch_reclaimable = entry.scratch_reclaimable.saturating_sub(freed_bytes);
        entry.trash_bytes = 0;
        entry.has_trash = false;
    }
}

pub(crate) fn volume_bucket(volume_id: &str) -> Option<VolumeBucketMetrics> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.volume_buckets.get(volume_id).cloned()
}

#[cfg(test)]
pub(crate) fn clear_for_tests() {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.workspaces.clear();
    guard.subdirs.clear();
    guard.volume_buckets.clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn incremental_cache_hits_on_unchanged_tree_and_invalidates_on_reclaim() {
        clear_for_tests();
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("item-1");
        let art = ws.join("hub-rs/target");
        std::fs::create_dir_all(&art).unwrap();
        std::fs::write(ws.join("README.md"), vec![b'x'; 4096]).unwrap();
        std::fs::write(art.join("bin.o"), vec![b'a'; 16384]).unwrap();

        let discoveries = AtomicUsize::new(0);
        let discover = |_: &Path, _: &[String]| {
            discoveries.fetch_add(1, Ordering::SeqCst);
            vec![art.clone()]
        };

        let m1 = measure_workspace_cached(&ws, &[], discover, true);
        assert!(m1.bytes >= 16384 + 4096);
        assert!(m1.cache_bytes >= 16384 && m1.cache_bytes < m1.bytes);
        assert_eq!(m1.caches, vec!["hub-rs/target"]);
        assert_eq!(discoveries.load(Ordering::SeqCst), 1);

        // Second call within TTL hits cache without re-running discovery or full walk.
        let m2 = measure_workspace_cached(&ws, &[], discover, true);
        assert_eq!(m2, m1);
        assert_eq!(discoveries.load(Ordering::SeqCst), 1);

        // Invalidation after reclaim clears both workspace & subdir cache.
        invalidate_path(&ws);
        std::fs::remove_dir_all(&art).unwrap();
        let m3 = measure_workspace_cached(&ws, &[], discover, false);
        assert_eq!(discoveries.load(Ordering::SeqCst), 2);
        assert!(m3.bytes < m1.bytes);
    }
}
