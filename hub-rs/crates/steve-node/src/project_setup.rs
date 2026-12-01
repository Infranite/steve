//! Project directory browsing, inspection, and owner-initiated creation/clone on a Node.
//! Remote Nodes enforce [`DirBoundary`] so every browse/describe/setup stays inside operator-configured
//! roots and never touches sensitive host or Steve control directories.

use std::collections::HashMap;
use std::ffi::CString;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use steve_node_api::*;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Semaphore;

pub use steve_node_api::ProjectSetupError as SetupError;

/// Maximum directories returned by [`browse_dir_in`].
const BROWSE_MAX: usize = 500;
/// Maximum top-level filenames returned by [`describe_dir_in`] when `with_readme` is true.
const DESCRIBE_FILES_MAX: usize = 60;
/// README files inspected by [`describe_dir_in`] in order.
const README_FILES: [&str; 4] = ["README.md", "readme.md", "AGENTS.md", "package.json"];
/// Prefix of each README returned to the Hub (in UTF-16 code units, matching JS `slice`).
const README_CHARS: usize = 2500;
/// Hard byte cap read from any single README file before UTF-16 slicing (guards against huge files).
const README_READ_MAX_BYTES: usize = 64 * 1024;
/// Maximum directory basename length accepted by [`destination`].
const MAX_DIR_NAME_LEN: usize = 255;
/// Maximum concurrent project clone operations on one host.
const MAX_CONCURRENT_CLONES: usize = 4;
/// Maximum retained finished project-setup operations in memory.
const MAX_SETUP_STATUSES: usize = 128;
/// Wall-clock timeout for a single `git clone` project setup operation.
const CLONE_TIMEOUT: Duration = Duration::from_secs(600);
/// Chunk buffer size while observing `git clone --progress` stderr.
const OBSERVE_CHUNK_BYTES: usize = 4096;
/// Maximum bytes retained per stderr line while parsing `git clone --progress`.
const MAX_OBSERVE_LINE_BYTES: usize = 1024;

/// Top-level container directories that must never be registered as project roots or browsed as
/// standalone remote targets (exact match only, so subdirectories like `/tmp/foo/work` remain usable
/// when explicitly listed in `roots.json`).
const EXACT_CONTAINER_DIRS: &[&str] = &[
    "/",
    "/Users",
    "/home",
    "/Volumes",
    "/mnt",
    "/media",
    "/var",
    "/private",
    "/private/var",
    "/tmp",
    "/private/tmp",
];

/// OS system subtrees forbidden for project registration and remote project operations.
const SYSTEM_FORBIDDEN_SUBTREES: &[&str] = &[
    "/etc",
    "/private/etc",
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/root",
    "/sbin",
    "/usr",
    "/bin",
    "/lib",
    "/lib64",
    "/run",
    "/System",
    "/Library",
    "/var/run",
    "/private/var/run",
    "/var/db",
    "/private/var/db",
    "/var/root",
    "/private/var/root",
];

/// Additional user-home-relative sensitive paths beyond [`steve_confine::SENSITIVE_HOME_DIRS`].
const EXTRA_SENSITIVE_HOME_DIRS: &[&str] = &[
    ".gnupg",
    ".kube",
    ".docker",
    ".npmrc",
    ".netrc",
    ".pypirc",
    ".git-credentials",
    ".config/gcloud",
    ".config/op",
    ".config/1Password",
    ".claude",
    ".codex",
    ".gemini",
];

/// Host filesystem boundary enforced on directory browse/describe, project setup, and root registration.
#[derive(Debug, Clone)]
pub struct DirBoundary {
    /// True only for the Hub's colocated local Node (`--local-node`). Remote Nodes are always false.
    pub host_ops: bool,
    /// Operator-configured roots (`roots.json` / `NodeConfig::roots`), NEVER including dynamically
    /// registered `control/project-roots.json` entries.
    pub configured_roots: Vec<crate::workspace::Root>,
    pub steve_home: PathBuf,
    pub node_home: PathBuf,
    pub user_home: PathBuf,
}

impl DirBoundary {
    /// True when `canon` (an already-canonicalized or lexically normalized absolute path) hits a
    /// sensitive host directory, OS subtree, Steve/Node home (or ancestor), or user-home secret dir.
    pub fn is_sensitive_path(&self, canon: &Path) -> bool {
        if !canon.is_absolute() {
            return true;
        }
        if EXACT_CONTAINER_DIRS.iter().any(|d| canon == Path::new(d)) {
            return true;
        }
        if SYSTEM_FORBIDDEN_SUBTREES
            .iter()
            .any(|sub| canon.starts_with(Path::new(sub)))
        {
            return true;
        }
        for home in [&self.steve_home, &self.node_home] {
            if home.as_os_str().is_empty() {
                continue;
            }
            let h = steve_confine::canonical_path(home);
            if canon == h || canon.starts_with(&h) || h.starts_with(canon) {
                return true;
            }
        }
        if !self.user_home.as_os_str().is_empty() {
            let uh = steve_confine::canonical_path(&self.user_home);
            if canon == uh || uh.starts_with(canon) {
                return true;
            }
            for rel in steve_confine::SENSITIVE_HOME_DIRS
                .iter()
                .chain(EXTRA_SENSITIVE_HOME_DIRS.iter())
            {
                let secret = uh.join(rel);
                if canon == secret || canon.starts_with(&secret) || secret.starts_with(canon) {
                    return true;
                }
            }
        }
        false
    }

    /// Most specific access level granted by operator-configured `roots.json` covering `canon`.
    /// When two roots map to the exact same canonical path, `ReadOnly` wins (fail-closed).
    pub fn configured_access(&self, canon: &Path) -> Option<RootAccess> {
        let mut best: Option<(usize, RootAccess)> = None;
        for root in &self.configured_roots {
            let Ok(r_canon) = root.path.canonicalize() else {
                continue;
            };
            if !canon.starts_with(&r_canon) {
                continue;
            }
            let depth = r_canon.components().count();
            match best {
                None => best = Some((depth, root.access)),
                Some((prev_depth, _)) if depth > prev_depth => {
                    best = Some((depth, root.access));
                }
                Some((prev_depth, prev_access)) if depth == prev_depth => {
                    if prev_access == RootAccess::ReadWrite && root.access == RootAccess::ReadOnly {
                        best = Some((depth, RootAccess::ReadOnly));
                    }
                }
                _ => {}
            }
        }
        best.map(|(_, access)| access)
    }

    /// Enforce read boundary for a canonical directory/file path.
    pub fn check_read(&self, canon: &Path) -> ApiResult<()> {
        if self.host_ops {
            return Ok(());
        }
        if self.is_sensitive_path(canon) {
            return Err(Error::new(
                Code::Forbidden,
                "path is inside a protected or sensitive directory",
            ));
        }
        if self.configured_access(canon).is_none() {
            return Err(Error::new(
                Code::Forbidden,
                "path is outside configured roots on this node",
            ));
        }
        Ok(())
    }

    /// Enforce write / project-registration boundary for a canonical directory path.
    /// Sensitive paths are ALWAYS forbidden (even on the colocated local Node).
    /// Remote Nodes additionally require an operator-configured `ReadWrite` root (never `ReadOnly`).
    pub fn check_write(&self, canon: &Path) -> ApiResult<()> {
        if self.is_sensitive_path(canon) {
            return Err(Error::new(
                Code::Forbidden,
                "path is inside a protected or sensitive directory",
            ));
        }
        if self.host_ops {
            return Ok(());
        }
        match self.configured_access(canon) {
            Some(RootAccess::ReadWrite) => Ok(()),
            Some(RootAccess::ReadOnly) => Err(Error::new(
                Code::Forbidden,
                "path is inside a read-only root on this node",
            )),
            None => Err(Error::new(
                Code::Forbidden,
                "path is outside configured read-write roots on this node",
            )),
        }
    }

    pub(crate) fn nearest_existing_canonical(path: &Path) -> Option<PathBuf> {
        let mut cur = path;
        loop {
            if let Ok(canon) = cur.canonicalize() {
                return Some(canon);
            }
            cur = cur.parent()?;
        }
    }
}

fn is_real_git_entry(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".git"))
        .is_ok_and(|m| !m.file_type().is_symlink() && (m.is_dir() || m.is_file()))
}

fn user_home_dir() -> String {
    std::env::var("HOME").unwrap_or_default()
}

/// Folds `.`/`..` and repeated slashes while preserving a leading/trailing slash.
pub fn normalize(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let abs = p.starts_with('/');
    let trailing = p.ends_with('/');
    let mut parts: Vec<&str> = vec![];
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !abs {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let mut out = parts.join("/");
    if abs {
        out.insert(0, '/');
    }
    if out.is_empty() {
        return if abs { "/".into() } else { ".".into() };
    }
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

fn join_path(a: &str, b: &str) -> String {
    let joined = [a, b]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    normalize(&joined)
}

/// `~` and `~/x` → `$HOME` and `$HOME/x`; anything else unchanged.
pub fn expand(p: &str) -> String {
    let home = user_home_dir();
    match p.strip_prefix("~/") {
        Some(rest) if !home.is_empty() => join_path(&home, rest),
        None if p == "~" && !home.is_empty() => home,
        _ => p.to_string(),
    }
}

fn shown(path: &str, home: &str) -> String {
    if home.is_empty() {
        return path.to_string();
    }
    match path.strip_prefix(home) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

fn utf16_slice(s: &str, max_units: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (i, ch) in s.char_indices() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        units += len;
        end = i + ch.len_utf8();
    }
    s[..end].to_string()
}

fn fs_error_detail(e: &io::Error, syscall: &str, path: &str) -> String {
    let (code, what) = match e.raw_os_error() {
        Some(20) => ("ENOTDIR", "not a directory"),
        Some(13) => ("EACCES", "permission denied"),
        Some(2) => ("ENOENT", "no such file or directory"),
        Some(21) => ("EISDIR", "illegal operation on a directory"),
        Some(1) => ("EPERM", "operation not permitted"),
        _ => return format!("{e}, {syscall} '{path}'"),
    };
    format!("{code}: {what}, {syscall} '{path}'")
}

/// Browse a directory on this machine for owner-initiated project creation, enforcing `boundary`.
pub fn browse_dir_in(raw: &str, boundary: &DirBoundary) -> ApiResult<BrowseDirResponse> {
    let home = user_home_dir();
    if !boundary.host_ops && raw.trim().is_empty() {
        let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for root in &boundary.configured_roots {
            let Ok(canon) = root.path.canonicalize() else {
                continue;
            };
            if !canon.is_dir() || boundary.is_sensitive_path(&canon) || !seen.insert(canon.clone())
            {
                continue;
            }
            let name = if !root.display.trim().is_empty() {
                root.display.clone()
            } else {
                canon
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| canon.to_string_lossy().into_owned())
            };
            let git = is_real_git_entry(&canon);
            entries.push((name, canon, git));
        }
        entries.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
        let more = entries.len() > BROWSE_MAX;
        let dirs = entries
            .into_iter()
            .take(BROWSE_MAX)
            .map(|(name, canon, git)| BrowseDirEntry {
                name,
                path: shown(&canon.to_string_lossy(), &home),
                git,
            })
            .collect();
        return Ok(BrowseDirResponse {
            path: String::new(),
            parent: None,
            exists: true,
            denied: false,
            git: false,
            dirs,
            more,
        });
    }

    let asked = match raw.trim() {
        "" => home.clone(),
        p => expand(p),
    };
    let mut path = normalize(&asked);
    if path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    if !path.starts_with('/') {
        if !boundary.host_ops {
            return Err(Error::new(
                Code::Forbidden,
                "path must be absolute on a remote node",
            ));
        }
        return Ok(BrowseDirResponse {
            path: shown(&path, &home),
            parent: None,
            exists: false,
            denied: false,
            git: false,
            dirs: vec![],
            more: false,
        });
    }

    let canon = match std::fs::canonicalize(&path) {
        Ok(c) => {
            boundary.check_read(&c)?;
            c
        }
        Err(_) => {
            if !boundary.host_ops {
                match DirBoundary::nearest_existing_canonical(Path::new(&path)) {
                    Some(anc) => boundary.check_read(&anc)?,
                    None => {
                        return Err(Error::new(
                            Code::Forbidden,
                            "path is outside configured roots on this node",
                        ));
                    }
                }
            }
            let parent = if boundary.host_ops {
                Path::new(&path)
                    .parent()
                    .map(|p| shown(&p.to_string_lossy(), &home))
            } else {
                Some(String::new())
            };
            return Ok(BrowseDirResponse {
                path: shown(&path, &home),
                parent,
                exists: false,
                denied: false,
                git: false,
                dirs: vec![],
                more: false,
            });
        }
    };

    let parent = if boundary.host_ops {
        Path::new(&path)
            .parent()
            .map(|p| shown(&p.to_string_lossy(), &home))
    } else {
        match canon
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .filter(|pc| boundary.check_read(pc).is_ok())
        {
            Some(pc) => Some(shown(&pc.to_string_lossy(), &home)),
            None => Some(String::new()),
        }
    };
    let shown_path = if boundary.host_ops {
        shown(&path, &home)
    } else {
        shown(&canon.to_string_lossy(), &home)
    };
    let mut out = BrowseDirResponse {
        path: shown_path,
        parent,
        exists: false,
        denied: false,
        git: false,
        dirs: vec![],
        more: false,
    };
    if !canon.is_dir() {
        return Ok(out);
    }
    out.exists = true;
    out.git = is_real_git_entry(&canon);
    let Ok(read) = std::fs::read_dir(&canon) else {
        out.denied = true;
        return Ok(out);
    };
    let base_for_display = if boundary.host_ops {
        path.clone()
    } else {
        canon.to_string_lossy().into_owned()
    };
    let mut entries: Vec<(String, PathBuf)> = read
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let entry_path = e.path();
            if !entry_path.is_dir() {
                return None;
            }
            if !boundary.host_ops {
                let child_canon = entry_path.canonicalize().ok()?;
                if boundary.check_read(&child_canon).is_err() {
                    return None;
                }
                Some((name, child_canon))
            } else {
                Some((name, entry_path))
            }
        })
        .collect();
    entries.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    out.more = entries.len() > BROWSE_MAX;
    out.dirs = entries
        .into_iter()
        .take(BROWSE_MAX)
        .map(|(n, entry_path)| {
            let display_p = join_path(&base_for_display, &n);
            BrowseDirEntry {
                name: n,
                path: shown(&display_p, &home),
                git: is_real_git_entry(&entry_path),
            }
        })
        .collect();
    Ok(out)
}

/// Inspect a host directory for project registration or AI description drafting, enforcing `boundary`.
/// Symlinked README files are skipped (opened with `O_NOFOLLOW`), reads are capped at
/// [`README_READ_MAX_BYTES`], and `.git` is inspected via `symlink_metadata`.
pub fn describe_dir_in(
    raw: &str,
    with_readme: bool,
    boundary: &DirBoundary,
) -> ApiResult<DescribeDirResponse> {
    let resolved = normalize(&expand(raw));
    let p = Path::new(&resolved);
    let canon = match std::fs::canonicalize(p) {
        Ok(c) => c,
        Err(_) => {
            if !boundary.host_ops {
                match DirBoundary::nearest_existing_canonical(p) {
                    Some(anc) => boundary.check_read(&anc)?,
                    None => {
                        return Err(Error::new(
                            Code::Forbidden,
                            "path is outside configured roots on this node",
                        ));
                    }
                }
            }
            return Ok(DescribeDirResponse {
                resolved_path: resolved,
                exists: false,
                is_dir: false,
                git: false,
                files: vec![],
                readmes: vec![],
            });
        }
    };
    boundary.check_read(&canon)?;
    if with_readme && boundary.is_sensitive_path(&canon) {
        return Err(Error::new(
            Code::Forbidden,
            "path is inside a protected or sensitive directory",
        ));
    }
    let is_dir = canon.is_dir();
    let out_path = canon.to_string_lossy().into_owned();
    let git = is_dir && is_real_git_entry(&canon);
    if !with_readme {
        return Ok(DescribeDirResponse {
            resolved_path: out_path,
            exists: true,
            is_dir,
            git,
            files: vec![],
            readmes: vec![],
        });
    }
    if !is_dir {
        return Err(Error::new(
            Code::Invalid,
            format!("ENOTDIR: not a directory, scandir '{out_path}'"),
        ));
    }
    let mut names: Vec<String> = std::fs::read_dir(&canon)
        .map_err(|e| Error::new(Code::Internal, fs_error_detail(&e, "scandir", &out_path)))?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let files: Vec<String> = names
        .into_iter()
        .filter(|f| !f.starts_with('.'))
        .take(DESCRIBE_FILES_MAX)
        .collect();
    let mut readmes = vec![];
    for f in README_FILES {
        let fp = canon.join(f);
        let Ok(meta) = std::fs::symlink_metadata(&fp) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&fp)
        {
            Ok(file) => file,
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => continue,
            Err(e) => {
                return Err(Error::new(
                    Code::Internal,
                    fs_error_detail(&e, "open", &fp.to_string_lossy()),
                ));
            }
        };
        let mut text = Vec::new();
        file.take(README_READ_MAX_BYTES as u64)
            .read_to_end(&mut text)
            .map_err(|e| {
                Error::new(
                    Code::Internal,
                    fs_error_detail(&e, "read", &fp.to_string_lossy()),
                )
            })?;
        readmes.push((
            f.to_string(),
            utf16_slice(&String::from_utf8_lossy(&text), README_CHARS),
        ));
    }
    Ok(DescribeDirResponse {
        resolved_path: out_path,
        exists: true,
        is_dir: true,
        git,
        files,
        readmes,
    })
}

/// Check whether `raw` exists and is a directory on this machine, returning its canonical path.
pub fn path_check(raw: &str) -> PathCheckResponse {
    let p = PathBuf::from(expand(raw));
    match std::fs::canonicalize(&p) {
        Ok(canon) => {
            let is_dir = canon.is_dir();
            let writable = is_dir && crate::workspace::usable(&canon);
            PathCheckResponse {
                exists: true,
                is_dir,
                canonical: Some(canon.to_string_lossy().into_owned()),
                writable,
            }
        }
        Err(_) => PathCheckResponse {
            exists: p.exists(),
            is_dir: p.is_dir(),
            canonical: None,
            writable: false,
        },
    }
}

/// Tracks owner-initiated project creation and git clone operations on the colocated Node.
pub struct SetupManager {
    statuses: Mutex<HashMap<OperationId, ProjectSetupStatus>>,
    clones: Arc<Semaphore>,
}

impl Default for SetupManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SetupManager {
    pub fn new() -> Self {
        Self {
            statuses: Mutex::new(HashMap::new()),
            clones: Arc::new(Semaphore::new(MAX_CONCURRENT_CLONES)),
        }
    }

    pub fn preview(
        &self,
        req: &ProjectSetupPreviewRequest,
        boundary: &DirBoundary,
    ) -> ApiResult<ProjectSetupPreview> {
        let expanded = expand(&req.parent);
        let target = match destination(Path::new(&expanded), &req.directory) {
            Ok(path) => path,
            Err(error) => {
                if !boundary.host_ops {
                    match DirBoundary::nearest_existing_canonical(Path::new(&expanded)) {
                        Some(anc) => boundary.check_write(&anc)?,
                        None => {
                            return Err(Error::new(
                                Code::Forbidden,
                                "path is outside configured read-write roots on this node",
                            ));
                        }
                    }
                }
                return Ok(ProjectSetupPreview::Failed { error });
            }
        };
        if !boundary.host_ops {
            let parent = target
                .parent()
                .ok_or_else(|| Error::new(Code::Forbidden, "invalid project setup parent"))?;
            boundary.check_write(parent)?;
        }
        boundary.check_write(&target)?;
        Ok(ProjectSetupPreview::Ready {
            path: target
                .into_os_string()
                .into_string()
                .expect("UTF-8 destination"),
        })
    }

    fn record(&self, status: ProjectSetupStatus) {
        let mut map = self.statuses.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_SETUP_STATUSES {
            map.retain(|_, s| !s.is_terminal());
        }
        map.insert(status.operation.clone(), status);
    }

    pub fn status(&self, op: &OperationId) -> ApiResult<ProjectSetupStatus> {
        self.statuses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(op)
            .cloned()
            .ok_or_else(|| Error::new(Code::Invalid, "no such project setup operation"))
    }

    pub async fn start(
        self: &Arc<Self>,
        op: OperationId,
        req: ProjectSetupRequest,
        boundary: DirBoundary,
    ) -> ApiResult<ProjectSetupStatus> {
        if let Some(existing) = self
            .statuses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&op)
            .cloned()
        {
            return Ok(existing);
        }
        let parent_expanded = expand(&req.parent);
        let directory = req.directory.clone();
        let boundary_for_dest = boundary.clone();
        let target =
            tokio::task::spawn_blocking(move || -> ApiResult<Result<PathBuf, SetupError>> {
                match destination(Path::new(&parent_expanded), &directory) {
                    Ok(target) => {
                        if !boundary_for_dest.host_ops {
                            let parent = target.parent().ok_or_else(|| {
                                Error::new(Code::Forbidden, "invalid project setup parent")
                            })?;
                            boundary_for_dest.check_write(parent)?;
                        }
                        boundary_for_dest.check_write(&target)?;
                        Ok(Ok(target))
                    }
                    Err(error) => {
                        if !boundary_for_dest.host_ops {
                            match DirBoundary::nearest_existing_canonical(Path::new(
                                &parent_expanded,
                            )) {
                                Some(anc) => boundary_for_dest.check_write(&anc)?,
                                None => {
                                    return Err(Error::new(
                                        Code::Forbidden,
                                        "path is outside configured read-write roots on this node",
                                    ));
                                }
                            }
                        }
                        Ok(Err(error))
                    }
                }
            })
            .await
            .map_err(|e| Error::new(Code::Internal, e.to_string()))??;
        let target = match target {
            Ok(p) => p,
            Err(error) => {
                let st = ProjectSetupStatus {
                    operation: op,
                    phase: "failed".into(),
                    percent: None,
                    path: None,
                    error: Some(error),
                };
                self.record(st.clone());
                return Ok(st);
            }
        };
        let target_str = target
            .clone()
            .into_os_string()
            .into_string()
            .expect("UTF-8 destination");
        if target_str != req.preview {
            return Err(Error::new(
                Code::Conflict,
                "project setup preview no longer matches destination",
            ));
        }

        match req.mode {
            ProjectSetupMode::Empty => {
                let target_for_create = target.clone();
                let res = tokio::task::spawn_blocking(move || create_empty(&target_for_create))
                    .await
                    .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
                let st = match res {
                    Ok(()) => ProjectSetupStatus {
                        operation: op,
                        phase: "done".into(),
                        percent: Some(100),
                        path: Some(target_str),
                        error: None,
                    },
                    Err(error) => ProjectSetupStatus {
                        operation: op,
                        phase: "failed".into(),
                        percent: None,
                        path: None,
                        error: Some(error),
                    },
                };
                self.record(st.clone());
                Ok(st)
            }
            ProjectSetupMode::Clone { remote, branch } => {
                let remote = match Remote::new(remote) {
                    Ok(r) => r,
                    Err(error) => {
                        let st = ProjectSetupStatus {
                            operation: op,
                            phase: "failed".into(),
                            percent: None,
                            path: None,
                            error: Some(error),
                        };
                        self.record(st.clone());
                        return Ok(st);
                    }
                };
                let branch = match branch
                    .filter(|b| !b.is_empty())
                    .map(Branch::new)
                    .transpose()
                {
                    Ok(b) => b,
                    Err(error) => {
                        let st = ProjectSetupStatus {
                            operation: op,
                            phase: "failed".into(),
                            percent: None,
                            path: None,
                            error: Some(error),
                        };
                        self.record(st.clone());
                        return Ok(st);
                    }
                };
                let permit = self
                    .clones
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| Error::later(Code::Busy, "too many concurrent clones"))?;
                let target_for_stage = target.clone();
                let staging = tokio::task::spawn_blocking(move || Staging::new(&target_for_stage))
                    .await
                    .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
                let staging = match staging {
                    Ok(s) => s,
                    Err(error) => {
                        let st = ProjectSetupStatus {
                            operation: op,
                            phase: "failed".into(),
                            percent: None,
                            path: None,
                            error: Some(error),
                        };
                        self.record(st.clone());
                        return Ok(st);
                    }
                };
                let initial = ProjectSetupStatus {
                    operation: op.clone(),
                    phase: "connecting".into(),
                    percent: None,
                    path: None,
                    error: None,
                };
                self.record(initial.clone());
                let mgr = self.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let clone_res = staging
                        .clone_repo(remote, branch, |phase, percent| {
                            mgr.record(ProjectSetupStatus {
                                operation: op.clone(),
                                phase: phase.into(),
                                percent: Some(percent),
                                path: None,
                                error: None,
                            });
                        })
                        .await;
                    let final_res = match clone_res {
                        Ok(()) => {
                            let target_pub = target.clone();
                            tokio::task::spawn_blocking(move || staging.publish(&target_pub))
                                .await
                                .map_err(|_| SetupError::Filesystem)
                                .and_then(|r| r)
                        }
                        Err(e) => Err(e),
                    };
                    let terminal = match final_res {
                        Ok(()) => ProjectSetupStatus {
                            operation: op,
                            phase: "done".into(),
                            percent: Some(100),
                            path: Some(target_str),
                            error: None,
                        },
                        Err(error) => ProjectSetupStatus {
                            operation: op,
                            phase: "failed".into(),
                            percent: None,
                            path: None,
                            error: Some(error),
                        },
                    };
                    mgr.record(terminal);
                });
                Ok(initial)
            }
        }
    }
}

pub fn destination(parent: &Path, name: &str) -> Result<PathBuf, SetupError> {
    if name.is_empty()
        || matches!(name, "." | "..")
        || name.eq_ignore_ascii_case(".git")
        || name.len() > MAX_DIR_NAME_LEN
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err(SetupError::DirectoryName);
    }
    if !parent.is_absolute() {
        return Err(SetupError::Parent);
    }
    let parent = parent.canonicalize().map_err(|_| SetupError::Parent)?;
    if !parent.is_dir() {
        return Err(SetupError::Parent);
    }
    let path = parent.join(name);
    if path.to_str().is_none() {
        return Err(SetupError::Parent);
    }
    match path.symlink_metadata() {
        Ok(_) => Err(SetupError::Conflict), // includes files and dangling symlinks
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(_) => Err(SetupError::Filesystem),
    }
}

pub fn create_empty(path: &Path) -> Result<(), SetupError> {
    std::fs::create_dir(path).map_err(fs_error)
}

fn fs_error(e: io::Error) -> SetupError {
    if e.kind() == io::ErrorKind::AlreadyExists || e.raw_os_error() == Some(libc::ENOTEMPTY) {
        SetupError::Conflict
    } else {
        SetupError::Filesystem
    }
}

pub struct Remote(String);

impl Remote {
    pub fn new(raw: String) -> Result<Self, SetupError> {
        steve_node_api::validate_git_remote(&raw, false).map(Self)
    }
}

pub struct Branch(String);

impl Branch {
    pub fn new(raw: String) -> Result<Self, SetupError> {
        steve_node_api::validate_git_branch(&raw).map(Self)
    }
}

pub struct Staging {
    tmp: TempDir,
    repo: PathBuf,
}

impl Staging {
    pub fn new(target: &Path) -> Result<Self, SetupError> {
        let tmp = tempfile::Builder::new()
            .prefix(".steve-clone-")
            .tempdir_in(target.parent().ok_or(SetupError::Filesystem)?)
            .map_err(|_| SetupError::Filesystem)?;
        let repo = tmp.path().join("repo");
        Ok(Self { tmp, repo })
    }

    /// Publish a complete checkout. Ordinary rename can replace an empty directory on Unix;
    /// never fall back to it, even on a filesystem that does not support exclusive rename.
    pub fn publish(self, target: &Path) -> Result<(), SetupError> {
        let src =
            CString::new(self.repo.as_os_str().as_bytes()).map_err(|_| SetupError::Filesystem)?;
        let dst =
            CString::new(target.as_os_str().as_bytes()).map_err(|_| SetupError::Filesystem)?;
        #[cfg(target_os = "macos")]
        let result = unsafe {
            libc::renameatx_np(
                libc::AT_FDCWD,
                src.as_ptr(),
                libc::AT_FDCWD,
                dst.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                src.as_ptr(),
                libc::AT_FDCWD,
                dst.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        let result = -1;
        if result == 0 {
            Ok(())
        } else {
            Err(fs_error(io::Error::last_os_error()))
        }
    }

    /// Keep system/user Git config, helper programs, keychain and SSH agent in the Node's OS
    /// context. Do not run hooks, repository-local config, recursive submodule clones, or external
    /// transport helpers. No command output is returned or logged, even on failure.
    pub async fn clone_repo(
        &self,
        remote: Remote,
        branch: Option<Branch>,
        progress: impl FnMut(&'static str, u8),
    ) -> Result<(), SetupError> {
        let mut cmd = self.clone_command(&remote, branch.as_ref());
        let mut child = cmd.spawn().map_err(|_| SetupError::Git)?;
        let mut group = CloneGroup(child.id());
        let stderr = child.stderr.take().ok_or(SetupError::Git)?;
        let run = async {
            // Read before wait so the leader cannot be reaped while we may still need to
            // kill its process group (e.g. a hung credential helper or SSH subprocess).
            let observed = observe(stderr, progress).await?;
            let status = child.wait().await.map_err(|_| SetupError::Git)?;
            group.0 = None;
            if status.success() {
                if observed.broken_head && branch.is_none() {
                    Err(SetupError::DefaultBranch)
                } else {
                    Ok(())
                }
            } else {
                Err(observed.failure)
            }
        };
        match tokio::time::timeout(CLONE_TIMEOUT, run).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if group.0.is_some() {
                    drop(group);
                    let _ = child.wait().await;
                }
                return Err(e);
            }
            Err(_) => {
                drop(group);
                let _ = child.wait().await;
                return Err(SetupError::Timeout);
            }
        }
        if let Some(b) = branch {
            // Git's --branch also takes a tag. Detached HEAD is not a requested branch.
            let head = tokio::fs::read(self.repo.join(".git/HEAD"))
                .await
                .map_err(|_| SetupError::Git)?;
            if head != format!("ref: refs/heads/{}\n", b.0).as_bytes() {
                return Err(SetupError::Branch);
            }
        }
        Ok(())
    }

    /// Assemble the trusted clone command while retaining owner authentication context.
    fn clone_command(&self, remote: &Remote, branch: Option<&Branch>) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(self.tmp.path())
            // An explicit, nonexistent GIT_DIR prevents discovery of a repository above
            // the staging directory. Clone still creates the new checkout's own .git.
            .env("GIT_DIR", self.tmp.path().join("unused-git-dir"))
            .env("GIT_CONFIG_PARAMETERS", "")
            .env("GIT_CONFIG_COUNT", "0")
            .env("GIT_ALLOW_PROTOCOL", "https:ssh")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("LC_ALL", "C")
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        for (name, _) in std::env::vars_os() {
            let key = name.to_string_lossy();
            if key.starts_with("GIT_TRACE") || key == "GIT_CURL_VERBOSE" {
                cmd.env_remove(name);
            }
        }
        for key in ["GIT_TRACE2", "GIT_TRACE2_EVENT", "GIT_TRACE2_PERF"] {
            cmd.env(key, "0");
        }
        for key in [
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_IMPLICIT_WORK_TREE",
            "GIT_GRAFT_FILE",
            "GIT_SHALLOW_FILE",
            "GIT_REPLACE_REF_BASE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
            "GIT_QUARANTINE_PATH",
            "GIT_CONFIG",
            "GIT_PREFIX",
            "GIT_PROTOCOL_FROM_USER",
            "GIT_TEMPLATE_DIR",
        ] {
            cmd.env_remove(key);
        }
        cmd.args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "protocol.file.allow=never",
            "-c",
            "http.followRedirects=false",
            "clone",
            "--progress",
            "--no-recurse-submodules",
            "--template=",
        ]);
        if let Some(b) = branch {
            cmd.args(["--branch", &b.0]);
        }
        cmd.arg("--").arg(&remote.0).arg(&self.repo);
        cmd
    }
}

struct CloneGroup(Option<u32>);

impl Drop for CloneGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0.filter(|p| *p > 1) {
            // This child is in a fresh process group and has not been waited on.
            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
        }
    }
}

fn line_status(line: &str) -> Option<SetupError> {
    if !line.starts_with("fatal: ") && !line.starts_with("error: ") && !line.starts_with("ssh: ") {
        return None;
    }
    let text = line.to_ascii_lowercase();
    if text.contains("remote branch") && text.contains("not found") {
        Some(SetupError::Branch)
    } else if [
        "authentication failed",
        "could not read username",
        "could not read password",
        "permission denied",
        "error: 401",
        "error: 403",
        "error: 404",
        "repository not found",
        "host key verification failed",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Some(SetupError::Authentication)
    } else if [
        "could not resolve",
        "failed to connect",
        "connection refused",
        "connection timed out",
        "connection reset",
        "connection closed",
        "network is unreachable",
        "ssl",
        "tls",
        "early eof",
        "remote end hung up",
        "timed out",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Some(SetupError::Network)
    } else {
        None
    }
}

struct Observed {
    failure: SetupError,
    broken_head: bool,
}

async fn observe(
    mut input: impl tokio::io::AsyncRead + Unpin,
    mut emit: impl FnMut(&'static str, u8),
) -> Result<Observed, SetupError> {
    let mut chunk = [0; OBSERVE_CHUNK_BYTES];
    let mut line = Vec::with_capacity(MAX_OBSERVE_LINE_BYTES);
    let mut last = None;
    let mut observed = Observed {
        failure: SetupError::Clone,
        broken_head: false,
    };
    loop {
        let n = input.read(&mut chunk).await.map_err(|_| SetupError::Git)?;
        if n == 0 {
            return Ok(observed);
        }
        for &b in &chunk[..n] {
            if b == b'\r' || b == b'\n' {
                if let Ok(s) = std::str::from_utf8(&line) {
                    if let Some(e) = line_status(s) {
                        observed.failure = e;
                    }
                    if s.starts_with("warning: remote HEAD refers to nonexistent ref") {
                        observed.broken_head = true;
                    }
                    for (prefix, phase) in [
                        ("Receiving objects:", "receiving"),
                        ("Resolving deltas:", "resolving"),
                        ("Updating files:", "checkout"),
                    ] {
                        if let Some((percent, _)) = s
                            .strip_prefix(prefix)
                            .and_then(|s| s.trim_start().split_once('%'))
                            && let Ok(p) = percent.parse::<u8>()
                            && p <= 100
                            && last != Some((phase, p))
                        {
                            emit(phase, p);
                            last = Some((phase, p));
                        }
                    }
                }
                line.clear();
            } else if line.len() < MAX_OBSERVE_LINE_BYTES {
                line.push(b);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    #[test]
    fn destination_canonicalizes_only_the_parent_and_refuses_any_existing_entry() {
        let d = tempfile::tempdir().unwrap();
        let alias = d.path().join("parent");
        symlink(d.path(), &alias).unwrap();
        assert_eq!(
            destination(&alias, "a b").unwrap(),
            d.path().canonicalize().unwrap().join("a b")
        );
        for name in ["", ".", "..", "child/path", "child\\path", ".GIT", "bad\n"] {
            assert_eq!(destination(d.path(), name), Err(SetupError::DirectoryName));
        }
        assert_eq!(
            destination(Path::new("relative"), "ok"),
            Err(SetupError::Parent)
        );
        std::fs::write(d.path().join("file"), "do not touch").unwrap();
        symlink("no-such-target", d.path().join("dangling")).unwrap();
        for name in ["file", "dangling", "parent"] {
            assert_eq!(destination(d.path(), name), Err(SetupError::Conflict));
        }
    }

    #[test]
    fn publication_and_empty_creation_do_not_replace_a_late_directory() {
        let d = tempfile::tempdir().unwrap();
        let target = destination(d.path(), "project").unwrap();
        let staged = Staging::new(&target).unwrap();
        let tmp = staged.tmp.path().to_path_buf();
        std::fs::create_dir(&staged.repo).unwrap();
        std::fs::write(staged.repo.join("README"), "clone").unwrap();
        assert!(!target.exists());
        std::fs::create_dir(&target).unwrap();
        let inode = target.metadata().unwrap().ino();
        assert_eq!(staged.publish(&target), Err(SetupError::Conflict));
        assert!(!tmp.exists());
        assert_eq!(create_empty(&target), Err(SetupError::Conflict));
        assert_eq!(target.metadata().unwrap().ino(), inode);
        assert_eq!(target.read_dir().unwrap().count(), 0);

        std::fs::remove_dir(&target).unwrap();
        let staged = Staging::new(&target).unwrap();
        let tmp = staged.tmp.path().to_path_buf();
        std::fs::create_dir(&staged.repo).unwrap();
        std::fs::write(staged.repo.join("README"), "clone").unwrap();
        staged.publish(&target).unwrap();
        assert!(!tmp.exists());
        assert_eq!(
            std::fs::read_to_string(target.join("README")).unwrap(),
            "clone"
        );
    }

    #[test]
    fn only_credential_free_network_urls_and_literal_branches() {
        for url in [
            "https://example.org/team/repo.git",
            "ssh://git@example.org:2222/team/repo.git",
            "ssh://git@[::1]/repo.git",
            "git@ssh-alias:repo.git",
        ] {
            assert!(Remote::new(url.into()).is_ok(), "{url}");
        }
        for url in [
            "--help",
            "ext::command",
            "../repo",
            "file:///repo",
            "http://example.org/repo.git",
            "https:///repo",
            "https://:password@example.org/repo.git",
            "https://user@example.org/repo.git",
            "https://@example.org/repo.git",
            "ssh://git:password@example.org/repo.git",
            "git:password@host:repo",
            "https://example.org/repo.git?token=secret",
            "https://example.org/repo.git#fragment",
        ] {
            assert!(
                matches!(Remote::new(url.into()), Err(SetupError::Remote)),
                "{url}"
            );
        }
        assert!(Branch::new("release/v1".into()).is_ok());
        for name in [
            "HEAD", "--mirror", "@{-1}", "a..b", "a/b.lock", "foo//bar", "x^", "a b",
        ] {
            assert!(
                matches!(Branch::new(name.into()), Err(SetupError::Branch)),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn only_known_git_progress_is_emitted_and_stderr_is_classified_not_forwarded() {
        let input = b"Cloning into 'folder'...\nremote: Receiving objects: 7% secret\rReceiving objects: 32% (32/100)\rReceiving objects: 32% (32/100)\rResolving deltas: 100%\nfatal: Authentication failed for 'https://private.example/secret'\n";
        let mut progress = Vec::new();
        let result = observe(&input[..], |phase, pct| progress.push((phase, pct)))
            .await
            .unwrap();
        assert_eq!(progress, [("receiving", 32), ("resolving", 100)]);
        assert_eq!(result.failure, SetupError::Authentication);
    }
}
