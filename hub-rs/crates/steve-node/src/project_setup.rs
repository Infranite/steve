//! Project directory browsing, inspection, and owner-initiated creation/clone on a Node.
//! Remote Nodes enforce [`DirBoundary`] so every browse/describe/setup stays inside operator-configured
//! roots and never touches sensitive host or Steve control directories.

use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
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

    /// Most specific configured root covering `canon` and its access level (`ReadOnly` wins on tie).
    pub fn configured_root_covering(&self, canon: &Path) -> Option<(PathBuf, RootAccess)> {
        let mut best: Option<(usize, PathBuf, RootAccess)> = None;
        for root in &self.configured_roots {
            let Ok(r_canon) = root.path.canonicalize() else {
                continue;
            };
            if !canon.starts_with(&r_canon) {
                continue;
            }
            let depth = r_canon.components().count();
            match &best {
                None => best = Some((depth, r_canon, root.access)),
                Some((prev_depth, _, _)) if depth > *prev_depth => {
                    best = Some((depth, r_canon, root.access));
                }
                Some((prev_depth, _, prev_access))
                    if depth == *prev_depth
                        && *prev_access == RootAccess::ReadWrite
                        && root.access == RootAccess::ReadOnly =>
                {
                    best = Some((depth, r_canon, RootAccess::ReadOnly));
                }
                _ => {}
            }
        }
        best.map(|(_, path, access)| (path, access))
    }

    /// Most specific access level granted by operator-configured `roots.json` covering `canon`.
    /// When two roots map to the exact same canonical path, `ReadOnly` wins (fail-closed).
    pub fn configured_access(&self, canon: &Path) -> Option<RootAccess> {
        self.configured_root_covering(canon)
            .map(|(_, access)| access)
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

    pub(crate) fn nearest_existing_canonical_with_tail(path: &Path) -> Option<(PathBuf, PathBuf)> {
        let mut cur = path;
        let mut tail = Vec::new();
        loop {
            if let Ok(canon) = cur.canonicalize() {
                let mut effective = canon.clone();
                for seg in tail.iter().rev() {
                    effective.push(seg);
                }
                return Some((canon, effective));
            }
            tail.push(cur.file_name()?.to_os_string());
            cur = cur.parent()?;
        }
    }

    pub(crate) fn nearest_existing_canonical(path: &Path) -> Option<PathBuf> {
        Self::nearest_existing_canonical_with_tail(path).map(|(anc, _)| anc)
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
        entries.sort_by_key(|a| a.0.to_lowercase());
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
    let dir_fd = match open_dir_confined(&canon, boundary, false, false) {
        Ok(fd) => fd,
        Err(e) if e.code == Code::Invalid => {
            out.exists = false;
            return Ok(out);
        }
        Err(e) if e.code == Code::Internal => {
            out.denied = true;
            return Ok(out);
        }
        Err(e) => return Err(e),
    };
    out.git = is_real_git_entry_at(&dir_fd);
    let Ok(names) = read_dir_names_at(&dir_fd) else {
        out.denied = true;
        return Ok(out);
    };
    let base_for_display = if boundary.host_ops {
        path.clone()
    } else {
        canon.to_string_lossy().into_owned()
    };
    let mut entries: Vec<(String, String, bool)> = Vec::new();
    for name in names {
        if name.starts_with('.') {
            continue;
        }
        let child_fd = match open_dir_step_nofollow(dir_fd.as_raw_fd(), OsStr::new(&name)) {
            Ok(fd) => fd,
            Err(_) if boundary.host_ops => {
                // Colocated owner browse may traverse intentional directory symlinks.
                let Ok(child_canon) = std::fs::canonicalize(canon.join(&name)) else {
                    continue;
                };
                if !child_canon.is_dir() {
                    continue;
                }
                let Ok(fd) = open_dir_confined(&child_canon, boundary, false, false) else {
                    continue;
                };
                entries.push((
                    name.clone(),
                    join_path(&base_for_display, &name),
                    is_real_git_entry_at(&fd),
                ));
                continue;
            }
            Err(_) => continue,
        };
        if !boundary.host_ops {
            let Ok(child_canon) = canon.join(&name).canonicalize() else {
                continue;
            };
            if boundary.check_read(&child_canon).is_err() {
                continue;
            }
        }
        entries.push((
            name.clone(),
            join_path(&base_for_display, &name),
            is_real_git_entry_at(&child_fd),
        ));
    }
    entries.sort_by_key(|a| a.0.to_lowercase());
    out.more = entries.len() > BROWSE_MAX;
    out.dirs = entries
        .into_iter()
        .take(BROWSE_MAX)
        .map(|(n, display_p, git)| BrowseDirEntry {
            name: n,
            path: shown(&display_p, &home),
            git,
        })
        .collect();
    Ok(out)
}

fn open_dir_step_nofollow(parent_fd: libc::c_int, name: &OsStr) -> io::Result<OwnedFd> {
    let c =
        CString::new(name.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let fd = unsafe {
        libc::openat(
            parent_fd,
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn open_canonical_dir_nofollow(canon: &Path) -> io::Result<OwnedFd> {
    let root_c = CString::new("/").expect("static cstr");
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut cur = unsafe { OwnedFd::from_raw_fd(root_fd) };
    for comp in canon.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(seg) => {
                cur = open_dir_step_nofollow(cur.as_raw_fd(), seg)?;
            }
            _ => return Err(io::Error::from_raw_os_error(libc::EINVAL)),
        }
    }
    Ok(cur)
}

/// Safely open canonical directory `canon` by walking from `/` through the trusted configured root
/// using `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` at every component. The returned
/// descriptor is pinned to the verified directory inode so subsequent reads, `mkdirat`, and
/// `renameat` calls cannot race with parent-directory symlink swaps (Copilot #4761169945/#4761169991).
fn open_dir_confined(
    canon: &Path,
    boundary: &DirBoundary,
    check_write: bool,
    check_sensitive: bool,
) -> ApiResult<OwnedFd> {
    if !canon.is_absolute() {
        return Err(Error::new(Code::Forbidden, "path must be absolute"));
    }
    if check_write {
        boundary.check_write(canon)?;
    } else {
        boundary.check_read(canon)?;
        if check_sensitive && boundary.is_sensitive_path(canon) {
            return Err(Error::new(
                Code::Forbidden,
                "path is inside a protected or sensitive directory",
            ));
        }
    }
    let map_open_err = |e: io::Error, path: &Path| -> Error {
        match e.raw_os_error() {
            Some(libc::ELOOP) => Error::new(
                Code::Forbidden,
                "symlink encountered along checked directory path",
            ),
            Some(libc::ENOTDIR) => Error::new(
                Code::Invalid,
                format!("ENOTDIR: not a directory, scandir '{}'", path.display()),
            ),
            _ => Error::new(
                Code::Internal,
                fs_error_detail(&e, "open", &path.to_string_lossy()),
            ),
        }
    };
    if boundary.host_ops {
        return open_canonical_dir_nofollow(canon).map_err(|e| map_open_err(e, canon));
    }
    let (root_canon, access) = boundary.configured_root_covering(canon).ok_or_else(|| {
        Error::new(
            Code::Forbidden,
            "path is outside configured roots on this node",
        )
    })?;
    if check_write && access != RootAccess::ReadWrite {
        return Err(Error::new(
            Code::Forbidden,
            "path is inside a read-only root on this node",
        ));
    }
    let mut cur_fd =
        open_canonical_dir_nofollow(&root_canon).map_err(|e| map_open_err(e, &root_canon))?;
    let rel = canon.strip_prefix(&root_canon).map_err(|_| {
        Error::new(
            Code::Forbidden,
            "path is outside configured roots on this node",
        )
    })?;
    let mut cur_path = root_canon;
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(Error::new(Code::Forbidden, "invalid path component"));
        };
        cur_path.push(seg);
        if boundary.is_sensitive_path(&cur_path) {
            return Err(Error::new(
                Code::Forbidden,
                "path is inside a protected or sensitive directory",
            ));
        }
        cur_fd = open_dir_step_nofollow(cur_fd.as_raw_fd(), seg)
            .map_err(|e| map_open_err(e, &cur_path))?;
    }
    Ok(cur_fd)
}

fn is_real_git_entry_at(dir_fd: &OwnedFd) -> bool {
    let name = CString::new(".git").expect("static cstr");
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return false;
    }
    let mode = st.st_mode & libc::S_IFMT;
    mode == libc::S_IFDIR || mode == libc::S_IFREG
}

fn read_dir_names_at(dir_fd: &OwnedFd) -> io::Result<Vec<String>> {
    let dup_fd = unsafe { libc::dup(dir_fd.as_raw_fd()) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let dirp = unsafe { libc::fdopendir(dup_fd) };
    if dirp.is_null() {
        let err = io::Error::last_os_error();
        unsafe { libc::close(dup_fd) };
        return Err(err);
    }
    unsafe { libc::rewinddir(dirp) };
    let mut names = Vec::new();
    loop {
        let ent = unsafe { libc::readdir(dirp) };
        if ent.is_null() {
            break;
        }
        let raw = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = raw.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        names.push(String::from_utf8_lossy(bytes).into_owned());
    }
    unsafe { libc::closedir(dirp) };
    Ok(names)
}

fn open_regular_file_at(dir_fd: &OwnedFd, name: &str) -> io::Result<Option<std::fs::File>> {
    let c =
        CString::new(name.as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let fd = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(libc::ENOENT | libc::ELOOP | libc::EISDIR | libc::ENOTDIR)
        ) {
            return Ok(None);
        }
        return Err(err);
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(owned.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Ok(None);
    }
    Ok(Some(std::fs::File::from(owned)))
}

fn entry_exists_at(dir_fd: &OwnedFd, name: &str) -> Result<bool, SetupError> {
    let c = CString::new(name.as_bytes()).map_err(|_| SetupError::DirectoryName)?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        Ok(true)
    } else {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(SetupError::Filesystem)
        }
    }
}

/// Inspect a host directory for project registration or AI description drafting, enforcing `boundary`.
/// Traverses from the trusted root via `O_NOFOLLOW` directory descriptors so parent swaps cannot
/// escape the root; symlinked README files are skipped, reads are capped at [`README_READ_MAX_BYTES`],
/// and `.git` is inspected via `fstatat(..., AT_SYMLINK_NOFOLLOW)`.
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
    let out_path = canon.to_string_lossy().into_owned();
    let is_dir = canon.is_dir();
    if !is_dir {
        if !with_readme {
            return Ok(DescribeDirResponse {
                resolved_path: out_path,
                exists: true,
                is_dir: false,
                git: false,
                files: vec![],
                readmes: vec![],
            });
        }
        return Err(Error::new(
            Code::Invalid,
            format!("ENOTDIR: not a directory, scandir '{out_path}'"),
        ));
    }
    let dir_fd = open_dir_confined(&canon, boundary, false, with_readme)?;
    let git = is_real_git_entry_at(&dir_fd);
    if !with_readme {
        return Ok(DescribeDirResponse {
            resolved_path: out_path,
            exists: true,
            is_dir: true,
            git,
            files: vec![],
            readmes: vec![],
        });
    }
    let mut names = read_dir_names_at(&dir_fd)
        .map_err(|e| Error::new(Code::Internal, fs_error_detail(&e, "scandir", &out_path)))?;
    names.sort();
    let files: Vec<String> = names
        .into_iter()
        .filter(|f| !f.starts_with('.'))
        .take(DESCRIBE_FILES_MAX)
        .collect();
    let mut readmes = vec![];
    for f in README_FILES {
        let Some(file) = open_regular_file_at(&dir_fd, f).map_err(|e| {
            Error::new(
                Code::Internal,
                fs_error_detail(&e, "open", &canon.join(f).to_string_lossy()),
            )
        })?
        else {
            continue;
        };
        let mut text = Vec::new();
        file.take(README_READ_MAX_BYTES as u64)
            .read_to_end(&mut text)
            .map_err(|e| {
                Error::new(
                    Code::Internal,
                    fs_error_detail(&e, "read", &canon.join(f).to_string_lossy()),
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
        let dir_for_dest = directory.clone();
        let boundary_for_dest = boundary.clone();
        let resolved = tokio::task::spawn_blocking(
            move || -> ApiResult<Result<(PathBuf, Arc<OwnedFd>), SetupError>> {
                match destination(Path::new(&parent_expanded), &dir_for_dest) {
                    Ok(target) => {
                        let parent = target.parent().ok_or_else(|| {
                            Error::new(Code::Forbidden, "invalid project setup parent")
                        })?;
                        if !boundary_for_dest.host_ops {
                            boundary_for_dest.check_write(parent)?;
                        }
                        boundary_for_dest.check_write(&target)?;
                        // Open and retain a directory descriptor to `parent` via O_NOFOLLOW
                        // traversal so directory creation and post-clone publication operate
                        // strictly relative to this verified inode (no symlink TOCTOU).
                        // On the colocated local Node (`host_ops == true`), `parent` may be
                        // `$HOME` or an ancestor of `steve_home` (e.g. creating `~/fresh` beside
                        // `~/.steve`); `target` itself has already passed `check_write(&target)`
                        // above, which blocks targets inside `steve_home`, `node_home`, OS system
                        // subtrees, or sensitive home directories.
                        let enforce_parent_write = !boundary_for_dest.host_ops;
                        let parent_fd = open_dir_confined(
                            parent,
                            &boundary_for_dest,
                            enforce_parent_write,
                            enforce_parent_write,
                        )?;
                        match entry_exists_at(&parent_fd, &dir_for_dest) {
                            Ok(true) => return Ok(Err(SetupError::Conflict)),
                            Ok(false) => {}
                            Err(e) => return Ok(Err(e)),
                        }
                        Ok(Ok((target, Arc::new(parent_fd))))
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
            },
        )
        .await
        .map_err(|e| Error::new(Code::Internal, e.to_string()))??;
        let (target, parent_fd) = match resolved {
            Ok(pair) => pair,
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
                let parent_for_create = parent_fd.clone();
                let dir_name = directory.clone();
                let res = tokio::task::spawn_blocking(move || {
                    create_empty_in(&parent_for_create, &dir_name)
                })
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
                let node_home_for_stage = boundary.node_home.clone();
                let staging = tokio::task::spawn_blocking(move || {
                    Staging::new_in_node_staging(&node_home_for_stage)
                })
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
                            let parent_pub = parent_fd.clone();
                            let dir_pub = directory.clone();
                            tokio::task::spawn_blocking(move || {
                                staging.publish_into(&parent_pub, &dir_pub)
                            })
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

pub fn create_empty_in(parent_fd: &OwnedFd, dir_name: &str) -> Result<(), SetupError> {
    let name_c = CString::new(dir_name.as_bytes()).map_err(|_| SetupError::DirectoryName)?;
    let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), name_c.as_ptr(), 0o777) };
    if rc == 0 {
        Ok(())
    } else {
        Err(fs_error(io::Error::last_os_error()))
    }
}

fn exclusive_rename_at(
    src_dir_fd: libc::c_int,
    src_path: &OsStr,
    dst_dir_fd: libc::c_int,
    dst_name: &OsStr,
) -> io::Result<()> {
    let src = CString::new(src_path.as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let dst = CString::new(dst_name.as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            src_dir_fd,
            src.as_ptr(),
            dst_dir_fd,
            dst.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            src_dir_fd,
            src.as_ptr(),
            dst_dir_fd,
            dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let result = -1;
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn remove_tree_at(parent_fd: &OwnedFd, name: &OsStr) {
    let Ok(name_c) = CString::new(name.as_bytes()) else {
        return;
    };
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            parent_fd.as_raw_fd(),
            name_c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return;
    }
    if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
        if let Ok(dir_fd) = open_dir_step_nofollow(parent_fd.as_raw_fd(), name)
            && let Ok(entries) = read_dir_names_at(&dir_fd)
        {
            for child in entries {
                remove_tree_at(&dir_fd, OsStr::new(&child));
            }
        }
        unsafe { libc::unlinkat(parent_fd.as_raw_fd(), name_c.as_ptr(), libc::AT_REMOVEDIR) };
    } else {
        unsafe { libc::unlinkat(parent_fd.as_raw_fd(), name_c.as_ptr(), 0) };
    }
}

/// Recursively copy a completed checkout from protected `<node_home>/staging/` into a pinned
/// destination directory descriptor using strictly `*at` / `O_NOFOLLOW` syscalls, preserving file
/// permissions and symlinks without following them.
fn copy_dir_tree_into(src_dir: &Path, dst_dir_fd: &OwnedFd) -> io::Result<()> {
    for entry in std::fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_c = CString::new(name.as_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        let src_path = entry.path();
        let meta = std::fs::symlink_metadata(&src_path)?;
        let ft = meta.file_type();
        if ft.is_dir() {
            let mode = (meta.permissions().mode() & 0o777) | 0o700;
            if unsafe {
                libc::mkdirat(
                    dst_dir_fd.as_raw_fd(),
                    name_c.as_ptr(),
                    mode as libc::mode_t,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            let child_fd = open_dir_step_nofollow(dst_dir_fd.as_raw_fd(), &name)?;
            copy_dir_tree_into(&src_path, &child_fd)?;
        } else if ft.is_symlink() {
            let link_target = std::fs::read_link(&src_path)?;
            let target_c = CString::new(link_target.as_os_str().as_bytes())
                .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
            if unsafe {
                libc::symlinkat(target_c.as_ptr(), dst_dir_fd.as_raw_fd(), name_c.as_ptr())
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
        } else if ft.is_file() {
            let mode = (meta.permissions().mode() & 0o777) as libc::c_uint;
            let fd = unsafe {
                libc::openat(
                    dst_dir_fd.as_raw_fd(),
                    name_c.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    mode,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut dst_file = unsafe { std::fs::File::from_raw_fd(fd) };
            use std::os::unix::fs::OpenOptionsExt as _;
            let mut src_file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&src_path)?;
            if !src_file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "source entry must be a regular file",
                ));
            }
            io::copy(&mut src_file, &mut dst_file)?;
            dst_file.flush()?;
            // Ensure executable/permission bits survive process umask cleanly.
            let _ = unsafe { libc::fchmod(dst_file.as_raw_fd(), (mode as libc::mode_t) & 0o777) };
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported special file in staged checkout",
            ));
        }
    }
    Ok(())
}

/// Cross-filesystem safe publication relative to pinned `parent_fd`: copies the finished checkout
/// into an exclusive temporary sibling inside `parent_fd` and atomically publishes via
/// `RENAME_EXCL` / `RENAME_NOREPLACE`, cleaning up the temporary sibling on any error.
fn publish_copy_into(
    src_repo: &Path,
    parent_fd: &OwnedFd,
    dir_name: &str,
) -> Result<(), SetupError> {
    let tmp_name = format!(".steve-publish-{}", uuid::Uuid::new_v4().simple());
    let tmp_c = CString::new(tmp_name.as_bytes()).map_err(|_| SetupError::Filesystem)?;
    if unsafe { libc::mkdirat(parent_fd.as_raw_fd(), tmp_c.as_ptr(), 0o700) } != 0 {
        return Err(fs_error(io::Error::last_os_error()));
    }
    let publish_res = (|| -> io::Result<()> {
        let tmp_fd = open_dir_step_nofollow(parent_fd.as_raw_fd(), OsStr::new(&tmp_name))?;
        copy_dir_tree_into(src_repo, &tmp_fd)?;
        let _ = unsafe { libc::fchmod(tmp_fd.as_raw_fd(), 0o755) };
        drop(tmp_fd);
        exclusive_rename_at(
            parent_fd.as_raw_fd(),
            OsStr::new(&tmp_name),
            parent_fd.as_raw_fd(),
            OsStr::new(dir_name),
        )
    })();
    if let Err(e) = publish_res {
        remove_tree_at(parent_fd, OsStr::new(&tmp_name));
        return Err(fs_error(e));
    }
    Ok(())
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
        let validated = steve_node_api::validate_git_remote(&raw)?;
        if steve_node_api::is_relative_local_git_remote(&validated) {
            return Err(SetupError::Remote);
        }
        Ok(Self(validated))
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
    /// Allocate a clone staging tree strictly inside `NODE_PROTECTED` `<node_home>/staging/` so
    /// concurrent sandboxed sessions sharing the Node's OS UID can never observe or tamper with an
    /// in-flight checkout or `.git/config` (Copilot #4761170057).
    pub fn new_in_node_staging(node_home: &Path) -> Result<Self, SetupError> {
        if node_home.as_os_str().is_empty() {
            return Err(SetupError::Filesystem);
        }
        let staging_root = crate::workspace::ensure_protected_node_subdir(
            node_home,
            crate::workspace::NODE_STAGING_DIR,
        )
        .map_err(|_| SetupError::Filesystem)?;
        Self::new_in(&staging_root)
    }

    pub fn new_in(staging_root: &Path) -> Result<Self, SetupError> {
        let tmp = tempfile::Builder::new()
            .prefix(".steve-clone-")
            .tempdir_in(staging_root)
            .map_err(|_| SetupError::Filesystem)?;
        let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700));
        let repo = tmp.path().join("repo");
        Ok(Self { tmp, repo })
    }

    /// Publish a complete checkout relative to the pinned `parent_fd` inode using exclusive rename
    /// (`RENAME_EXCL` / `RENAME_NOREPLACE`), falling back to FD-pinned copy + exclusive rename
    /// when `<node_home>/staging/` resides on a different filesystem (`EXDEV`).
    pub fn publish_into(self, parent_fd: &OwnedFd, dir_name: &str) -> Result<(), SetupError> {
        match exclusive_rename_at(
            libc::AT_FDCWD,
            self.repo.as_os_str(),
            parent_fd.as_raw_fd(),
            OsStr::new(dir_name),
        ) {
            Ok(()) => Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                publish_copy_into(&self.repo, parent_fd, dir_name)
            }
            Err(e) => Err(fs_error(e)),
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
        let started = std::time::Instant::now();
        let res = self.clone_repo_inner(remote, branch, progress).await;
        crate::workspace::record_host_git_metrics(
            "project_clone",
            if res.is_ok() {
                crate::workspace::HostGitOutcome::Ok
            } else {
                crate::workspace::HostGitOutcome::Error
            },
            crate::workspace::HostGitConfine::None,
            started,
        );
        res
    }

    async fn clone_repo_inner(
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
        let root = d.path().canonicalize().unwrap();
        let node_home = root.join("node");
        let work = root.join("work");
        std::fs::create_dir_all(&node_home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let target = destination(&work, "project").unwrap();
        let parent_fd = open_canonical_dir_nofollow(&work).unwrap();

        let staged = Staging::new_in_node_staging(&node_home).unwrap();
        let tmp = staged.tmp.path().to_path_buf();
        // Staging tree must live inside protected `<node_home>/staging/`, never beside `target`.
        assert!(
            tmp.starts_with(node_home.join("staging")),
            "staging must be under node_home/staging: {tmp:?}"
        );
        std::fs::create_dir(&staged.repo).unwrap();
        std::fs::write(staged.repo.join("README"), "clone").unwrap();
        assert!(!target.exists());
        std::fs::create_dir(&target).unwrap();
        let inode = target.metadata().unwrap().ino();
        assert_eq!(
            staged.publish_into(&parent_fd, "project"),
            Err(SetupError::Conflict)
        );
        assert!(!tmp.exists());
        assert_eq!(
            create_empty_in(&parent_fd, "project"),
            Err(SetupError::Conflict)
        );
        assert_eq!(target.metadata().unwrap().ino(), inode);
        assert_eq!(target.read_dir().unwrap().count(), 0);

        std::fs::remove_dir(&target).unwrap();
        let staged = Staging::new_in_node_staging(&node_home).unwrap();
        let tmp = staged.tmp.path().to_path_buf();
        std::fs::create_dir(&staged.repo).unwrap();
        std::fs::write(staged.repo.join("README"), "clone").unwrap();
        staged.publish_into(&parent_fd, "project").unwrap();
        assert!(!tmp.exists());
        assert_eq!(
            std::fs::read_to_string(target.join("README")).unwrap(),
            "clone"
        );
    }

    #[test]
    fn parent_fd_pins_publication_and_creation_against_parent_symlink_swap() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let node_home = root.join("node");
        let allowed_root = root.join("allowed");
        let real_parent = allowed_root.join("sub");
        let moved_parent = allowed_root.join("sub-moved");
        let outside_victim = root.join("outside-victim");
        for dir in [&node_home, &real_parent, &outside_victim] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let boundary = DirBoundary {
            host_ops: false,
            configured_roots: vec![crate::workspace::Root {
                id: RootId::new("r1").unwrap(),
                display: "allowed".into(),
                path: allowed_root.clone(),
                access: RootAccess::ReadWrite,
            }],
            steve_home: root.join("steve"),
            node_home: node_home.clone(),
            user_home: root.join("user"),
        };
        let parent_fd = open_dir_confined(&real_parent, &boundary, true, true).unwrap();

        // Attacker swaps `allowed/sub` with a symlink to `outside_victim` after authorization.
        std::fs::rename(&real_parent, &moved_parent).unwrap();
        symlink(&outside_victim, &real_parent).unwrap();

        // Both empty creation and staged clone publication MUST land inside the originally opened
        // inode (`moved_parent`), NEVER following the swapped symlink into `outside_victim`.
        create_empty_in(&parent_fd, "empty-proj").unwrap();
        assert!(moved_parent.join("empty-proj").is_dir());
        assert!(!outside_victim.join("empty-proj").exists());

        let staged = Staging::new_in_node_staging(&node_home).unwrap();
        std::fs::create_dir(&staged.repo).unwrap();
        std::fs::write(staged.repo.join("hello.txt"), "pinned").unwrap();
        staged.publish_into(&parent_fd, "cloned-proj").unwrap();
        assert_eq!(
            std::fs::read_to_string(moved_parent.join("cloned-proj/hello.txt")).unwrap(),
            "pinned"
        );
        assert!(!outside_victim.join("cloned-proj").exists());
    }

    #[test]
    fn cross_filesystem_publish_copy_into_preserves_tree_and_refuses_conflict() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let src = root.join("staged-repo");
        let dst_parent = root.join("dst-parent");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::create_dir_all(&dst_parent).unwrap();
        std::fs::write(src.join("README.md"), "hello").unwrap();
        std::fs::write(src.join("bin/tool"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(src.join("bin/tool"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        symlink("README.md", src.join("LINK")).unwrap();

        let parent_fd = open_canonical_dir_nofollow(&dst_parent).unwrap();
        publish_copy_into(&src, &parent_fd, "proj").unwrap();
        assert_eq!(
            std::fs::read_to_string(dst_parent.join("proj/README.md")).unwrap(),
            "hello"
        );
        assert_eq!(
            std::fs::symlink_metadata(dst_parent.join("proj/bin/tool"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::read_link(dst_parent.join("proj/LINK")).unwrap(),
            PathBuf::from("README.md")
        );

        // Second publish to same name fails with Conflict and cleans up `.steve-publish-*`.
        assert_eq!(
            publish_copy_into(&src, &parent_fd, "proj"),
            Err(SetupError::Conflict)
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dst_parent)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".steve-publish-")
            })
            .collect();
        assert!(leftovers.is_empty(), "leftover temp dirs: {leftovers:?}");
    }

    #[test]
    fn remote_validation_and_literal_branches() {
        for url in [
            "https://example.org/team/repo.git",
            "http://example.org/repo.git",
            "ssh://git@example.org:2222/team/repo.git",
            "ssh://git@[::1]/repo.git",
            "git@ssh-alias:repo.git",
            "file:///repo",
            "/tmp/repo.git",
        ] {
            assert!(Remote::new(url.into()).is_ok(), "{url}");
        }
        for url in [
            "",
            "   ",
            "--help",
            "ext::command",
            "  EXT::sh -c id  ",
            "ext://helper",
            "https://example.org/\nrepo",
            "../repo",
            "./repo",
            "relative/repo.git",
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

    #[tokio::test]
    async fn local_host_ops_setup_allows_sibling_under_user_home_while_blocking_sensitive_targets()
    {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let steve_home = home.join("steve");
        let node_home = steve_home.join("data/node");
        std::fs::create_dir_all(&node_home).unwrap();
        let boundary = DirBoundary {
            host_ops: true,
            configured_roots: Vec::new(),
            steve_home: steve_home.clone(),
            node_home,
            user_home: home.clone(),
        };
        let mgr = Arc::new(SetupManager::new());

        let preview = mgr
            .preview(
                &ProjectSetupPreviewRequest {
                    parent: home.to_string_lossy().into_owned(),
                    directory: "fresh".into(),
                },
                &boundary,
            )
            .unwrap();
        let ProjectSetupPreview::Ready { path: preview_path } = preview else {
            panic!("expected Ready preview, got {preview:?}");
        };
        let target = home.join("fresh");
        assert_eq!(preview_path, target.to_string_lossy());

        let status = mgr
            .start(
                OperationId::new("op-local-home-sibling").unwrap(),
                ProjectSetupRequest {
                    parent: home.to_string_lossy().into_owned(),
                    directory: "fresh".into(),
                    preview: preview_path,
                    mode: ProjectSetupMode::Empty,
                },
                boundary.clone(),
            )
            .await
            .unwrap();
        assert_eq!(status.phase, "done");
        assert!(target.is_dir());

        let err_ssh = mgr
            .start(
                OperationId::new("op-local-ssh").unwrap(),
                ProjectSetupRequest {
                    parent: home.to_string_lossy().into_owned(),
                    directory: ".ssh".into(),
                    preview: home.join(".ssh").to_string_lossy().into_owned(),
                    mode: ProjectSetupMode::Empty,
                },
                boundary.clone(),
            )
            .await
            .unwrap_err();
        assert_eq!(err_ssh.code, Code::Forbidden);

        let err_steve = mgr
            .start(
                OperationId::new("op-local-steve").unwrap(),
                ProjectSetupRequest {
                    parent: steve_home.to_string_lossy().into_owned(),
                    directory: "escape".into(),
                    preview: steve_home.join("escape").to_string_lossy().into_owned(),
                    mode: ProjectSetupMode::Empty,
                },
                boundary,
            )
            .await
            .unwrap_err();
        assert_eq!(err_steve.code, Code::Forbidden);
    }
}
