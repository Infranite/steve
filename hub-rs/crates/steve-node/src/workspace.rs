//! Working directories on this machine. Paths never leave the Node: the Hub names a root (a logical
//! id the Node allows) and a relative path, and gets back a workspace reference and a display text.

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use sha2::Digest as _;
use steve_node_api::*;

/// A directory the Node lets the Hub use, by logical id.
pub use steve_node_api::HostRoot as Root;

/// The directory name for a resource: readable when it is simple, always unique (a hash suffix).
pub(crate) fn dir_name(resource: &str) -> String {
    let readable: String = resource
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let h = hex::encode(sha2::Sha256::digest(resource.as_bytes()));
    format!("{readable}-{}", &h[..12])
}

/// `root` joined with `rel`, resolved, and still inside `root` (symlinks included). `write`: the
/// root must allow workspaces (a read-only root is `denied`).
pub fn resolve(roots: &[Root], at: &RootPath, write: bool) -> ApiResult<PathBuf> {
    let root = roots
        .iter()
        .find(|r| r.id == at.root)
        .ok_or_else(|| Error::new(Code::Forbidden, "not a root this node allows"))?;
    if write && root.access == RootAccess::ReadOnly {
        return Err(Error::new(
            Code::Forbidden,
            "a read-only root: no workspace there",
        ));
    }
    let rel = Path::new(at.rel.as_str());
    if rel
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(Error::new(Code::Invalid, "a relative path inside the root"));
    }
    let base = root
        .path
        .canonicalize()
        .map_err(|e| Error::new(Code::Invalid, format!("root unavailable: {e}")))?;
    if base == Path::new("/") {
        return Err(Error::new(
            Code::Forbidden,
            "filesystem root cannot be used as a workspace root",
        ));
    }
    let p = base.join(rel);
    let real = p.canonicalize().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::from(NodeReason::directory_missing(p.to_string_lossy()))
        } else {
            Error::new(Code::Invalid, format!("directory unavailable: {e}"))
        }
    })?;
    if !real.starts_with(&base) {
        return Err(Error::new(Code::Forbidden, "outside the root"));
    }
    Ok(real)
}

/// Where a directory that may not exist yet goes: `at` names a read-write root and a relative
/// path of plain names (at least one) inside it. Its parent must exist and resolve inside the root
/// (symlinks included); the directory itself, when it is there, must resolve to the same place.
pub(crate) fn target(roots: &[Root], at: &RootPath) -> ApiResult<PathBuf> {
    let rel = Path::new(at.rel.as_str());
    let name = rel
        .file_name()
        .ok_or_else(|| Error::new(Code::Invalid, "a directory inside the root, not the root"))?;
    let parent = RootPath {
        root: at.root.clone(),
        rel: RelPath::new(
            rel.parent()
                .and_then(Path::to_str)
                .unwrap_or_default()
                .to_string(),
        )
        .map_err(|e| Error::new(Code::Invalid, e.to_string()))?,
    };
    let p = resolve(roots, &parent, true)?.join(name);
    if p.exists() {
        let real = p
            .canonicalize()
            .map_err(|e| Error::new(Code::Invalid, e.to_string()))?;
        if real != p {
            return Err(Error::new(Code::Forbidden, "outside the root"));
        }
    }
    Ok(p)
}

pub(crate) fn control_session(op: &OperationId) -> SessionId {
    SessionId::new(derived_id("workspace-control", op.as_str())).expect("derived id")
}

/// The directory `rel` below `base` (a workspace's own directory), resolved and still inside it.
pub(crate) fn below(base: &Path, rel: &RelPath) -> ApiResult<PathBuf> {
    let r = Path::new(rel.as_str());
    if r.components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(Error::new(
            Code::Invalid,
            "a relative path inside the workspace",
        ));
    }
    let real = base
        .join(r)
        .canonicalize()
        .map_err(|_| Error::new(Code::Invalid, "no such directory"))?;
    if !real.starts_with(base) {
        return Err(Error::new(Code::Forbidden, "outside the workspace"));
    }
    if !real.is_dir() {
        return Err(Error::new(Code::Invalid, "not a directory"));
    }
    Ok(real)
}

/// Every git process waits on a pipe until its identity is durable. A Node crash before recording
/// closes the pipe: the shell exits without executing git. After recording, recovery can stop it.
/// Why a git under the pipe gave no output.
#[derive(Debug)]
pub(crate) enum Failed {
    /// Git ran and refused (its stderr): no such revision, not a repository.
    Git(String),
    /// Repository metadata failed security validation (symlinked `.git`, protected target).
    Forbidden(String),
    /// Git did not finish under the pipe: cancelled, past its deadline, not started or not reaped.
    Pipe(String),
}

impl From<Failed> for String {
    fn from(f: Failed) -> String {
        match f {
            Failed::Git(s) | Failed::Forbidden(s) | Failed::Pipe(s) => s,
        }
    }
}

enum GitLaunch<'a> {
    /// Read-only audited host-side Git: runs against an AuditedShadowGitDir under
    /// `<node_home>/staging/` inside `Confine::wrap_readonly_host_git` (no network, no writes).
    ReadOnlyAudited(&'a AuditedShadowGitDir),
    /// Confined audited write (`fingerprint_tree`): runs against an AuditedShadowGitDir with
    /// writes restricted strictly to the shadow dir + `writable` and no network.
    WriteAudited {
        shadow: &'a AuditedShadowGitDir,
        writable: Vec<PathBuf>,
    },
    /// Confined local mutating Git (`worktree remove`, `branch -d`, `worktree prune`): no
    /// network, hidden control planes and sensitive home dirs, writes restricted to `writable`.
    ConfinedMutating { writable: Vec<PathBuf> },
    /// Remote tag lookup (`ls-remote --tags -- <url>`) with an empty isolated `GIT_DIR` under
    /// `<node_home>/staging/` so untrusted repository `.git/config` is never parsed.
    IsolatedRemote { empty_git_dir: &'a Path },
    /// Mutating repository Git (`worktree add`, `rebase`, `fetch`, `config --local`) with
    /// hardened `-c` overrides and stripped `GIT_*` environment.
    Mutating,
}

pub(crate) struct Commands {
    pub inner: std::sync::Arc<crate::Inner>,
    pub op: OperationId,
}
pub(crate) fn common_git_dir(dir: &Path) -> Option<PathBuf> {
    let resolve_common = |gitdir: &Path| -> PathBuf {
        let common = match std::fs::read_to_string(gitdir.join("commondir")) {
            Ok(rel) => {
                let rel = Path::new(rel.trim());
                if rel.is_absolute() {
                    rel.to_path_buf()
                } else {
                    gitdir.join(rel)
                }
            }
            Err(_) => gitdir.to_path_buf(),
        };
        std::fs::canonicalize(&common).unwrap_or(common)
    };
    for cur in dir.ancestors() {
        let dot = cur.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot) {
            if meta.file_type().is_symlink() {
                return None;
            }
            if meta.is_dir() {
                return Some(resolve_common(&dot));
            }
            if meta.is_file() {
                let text = std::fs::read_to_string(&dot).ok()?;
                let raw = text.lines().next()?.strip_prefix("gitdir:")?.trim();
                let gitdir = if Path::new(raw).is_absolute() {
                    PathBuf::from(raw)
                } else {
                    cur.join(raw)
                };
                return Some(resolve_common(&gitdir));
            }
        }
        if cur.join("HEAD").is_file()
            && (cur.join("commondir").is_file()
                || cur.join("objects").is_dir()
                || cur.join("refs").is_dir())
        {
            return Some(resolve_common(cur));
        }
    }
    None
}

/// Whether `git args…` mutates `.git/worktrees` metadata (`git worktree` subcommands other than
/// `list`: `add`, `remove`, `prune`, `move`, `repair`, `lock`, `unlock`) or is a `git branch`, which
/// walks that metadata and dies when an entry goes away under it. Kept in lockstep with
/// `steve-core/src/git.rs` so only these take the common `.git` `flock`, while `fetch` / `push` /
/// `rebase` / `commit` rely on Git's own locks without blocking worktrees.
fn git_touches_worktrees(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        if matches!(
            a,
            "-c" | "-C"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--super-prefix"
                | "--config-env"
        ) {
            i += 2;
            continue;
        }
        if a == "--" {
            i += 1;
            break;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    match args.get(i).copied() {
        Some("worktree") => matches!(
            args[i + 1..].iter().copied().find(|a| !a.starts_with('-')),
            Some(sub) if sub != "list"
        ),
        Some("branch") => true,
        _ => false,
    }
}

impl Commands {
    fn host_git_homes(&self) -> (&Path, &Path) {
        (&self.inner.cfg.acp.steve_home, &self.inner.cfg.home)
    }

    pub(crate) fn git(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        match self.run(dir, args, &[], 1 << 20, git_touches_worktrees(args))? {
            (_, true) => Err("git output limit".into()),
            (out, false) => Ok(String::from_utf8_lossy(&out).trim().to_string()),
        }
    }

    /// Confined mutating local Git command (no network, hidden control planes and user secrets,
    /// writes restricted to `writable`), used for worktree cleanup and branch deletion.
    pub(crate) fn git_confined_write(
        &self,
        dir: &Path,
        args: &[&str],
        writable: Vec<PathBuf>,
    ) -> Result<String, String> {
        let r = self.run_full_with_launch(
            dir,
            args,
            &[("GIT_TERMINAL_PROMPT", "0"), ("GIT_EDITOR", "true")],
            &[],
            1 << 20,
            DEADLINE,
            git_touches_worktrees(args),
            GitLaunch::ConfinedMutating { writable },
        )?;
        match r.code {
            Some(0) if !r.truncated => Ok(String::from_utf8_lossy(&r.stdout).trim().to_string()),
            Some(0) => Err("git output limit".into()),
            Some(_) => Err(r.stderr),
            None => Err("git cancelled or timed out".into()),
        }
    }

    /// A git that only reads: routes strictly through [`AuditedShadowGitDir`] (stored under
    /// `<node_home>/staging/`) and [`steve_confine::Confine::wrap_readonly_host_git`] (read-only,
    /// no-network OS sandbox) so untrusted repository `.git/config` filters/hooks can never run.
    pub(crate) fn read(
        &self,
        dir: &Path,
        args: &[&str],
        cap: usize,
    ) -> Result<(Vec<u8>, bool), Failed> {
        let r = self.read_with(dir, args, &[], &[], cap, DEADLINE)?;
        match r.code {
            Some(0) => Ok((r.stdout, r.truncated)),
            Some(_) => Err(Failed::Git(r.stderr)),
            None => Err(Failed::Pipe("git cancelled or timed out".into())),
        }
    }

    fn prepare_shadow_ran(&self, dir: &Path) -> Result<Result<AuditedShadowGitDir, Ran>, Failed> {
        let homes = self.host_git_homes();
        let roots = self.inner.roots();
        let repo_root = match discover_git_root_within(dir, Some(&roots), Some(homes)) {
            Ok(Some(r)) => r,
            Ok(None) => {
                return Ok(Err(Ran {
                    code: Some(128),
                    stdout: Vec::new(),
                    truncated: false,
                    stderr: "not a git repository".into(),
                }));
            }
            Err(e) if e.code == Code::Forbidden => return Err(Failed::Forbidden(e.to_string())),
            Err(e) => {
                return Ok(Err(Ran {
                    code: Some(128),
                    stdout: Vec::new(),
                    truncated: false,
                    stderr: e.to_string(),
                }));
            }
        };
        match AuditedShadowGitDir::build_for_repo(&repo_root, Some(homes), false) {
            Ok(s) => Ok(Ok(s)),
            Err(e) if e.code == Code::Forbidden => Err(Failed::Forbidden(e.to_string())),
            Err(e) if e.code == Code::Invalid => Ok(Err(Ran {
                code: Some(128),
                stdout: Vec::new(),
                truncated: false,
                stderr: e.to_string(),
            })),
            Err(e) => Err(Failed::Pipe(e.to_string())),
        }
    }

    /// A git that only reads, as [`Commands::read`], with optional extra environment, `input` on
    /// its stdin, and its own deadline. Runs strictly inside [`AuditedShadowGitDir`] plus the
    /// read-only no-network OS sandbox.
    pub(crate) fn read_with(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        input: &[u8],
        cap: usize,
        deadline: std::time::Duration,
    ) -> Result<Ran, Failed> {
        let shadow = match self.prepare_shadow_ran(dir)? {
            Ok(s) => s,
            Err(early) => return Ok(early),
        };
        self.run_full_with_launch(
            dir,
            args,
            env,
            input,
            cap,
            deadline,
            false,
            GitLaunch::ReadOnlyAudited(&shadow),
        )
    }

    /// Like [`Commands::read_with`], except temporary Git objects are written into an isolated
    /// `tmp-objects` directory inside `<shadow_dir>` (leaving the repository's `.git/objects`
    /// strictly read-only) so read-only commands that materialize temporary trees (`git merge-tree
    /// --write-tree`) succeed under confinement without mutating the workspace repository.
    pub(crate) fn read_quarantined_objects(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        input: &[u8],
        cap: usize,
        deadline: std::time::Duration,
    ) -> Result<Ran, Failed> {
        let shadow = match self.prepare_shadow_ran(dir)? {
            Ok(s) => s,
            Err(early) => return Ok(early),
        };
        let tmp_objects = shadow.shadow_dir.join("tmp-objects");
        std::fs::create_dir_all(&tmp_objects).map_err(|e| Failed::Pipe(e.to_string()))?;
        let tmp_objects_str = tmp_objects.to_string_lossy().into_owned();
        let alt_objects_str = shadow
            .common_dir
            .join("objects")
            .to_string_lossy()
            .into_owned();
        let mut all_env = Vec::with_capacity(env.len() + 2);
        all_env.extend_from_slice(env);
        all_env.push(("GIT_OBJECT_DIRECTORY", tmp_objects_str.as_str()));
        all_env.push(("GIT_ALTERNATE_OBJECT_DIRECTORIES", alt_objects_str.as_str()));
        self.run_full_with_launch(
            dir,
            args,
            &all_env,
            input,
            cap,
            deadline,
            false,
            GitLaunch::WriteAudited {
                shadow: &shadow,
                writable: Vec::new(),
            },
        )
    }

    /// Compute the working-tree fingerprint SHA (`git add --all` + `git write-tree` on a throwaway
    /// index inside `<node_home>/staging/`) using [`AuditedShadowGitDir`] + confined write sandbox
    /// (no network, no untrusted `.git/config` filters, writes restricted strictly to the shadow
    /// dir and `<common_dir>/objects`).
    pub(crate) fn fingerprint_tree(
        &self,
        dir: &Path,
        deadline: std::time::Duration,
    ) -> ApiResult<String> {
        let homes = self.host_git_homes();
        let roots = self.inner.roots();
        let repo_root = discover_git_root_within(dir, Some(&roots), Some(homes))?
            .ok_or_else(|| Error::new(Code::Invalid, "not a git repository"))?;
        let shadow = AuditedShadowGitDir::build_for_repo(&repo_root, Some(homes), false)?;
        let tmp_index = shadow.shadow_dir.join("tmp-index");
        let real_index = shadow.real_gitdir.join("index");
        if let Ok(meta) = std::fs::symlink_metadata(&real_index)
            && !meta.file_type().is_symlink()
            && meta.is_file()
        {
            std::fs::copy(&real_index, &tmp_index)
                .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
        }
        let ix = tmp_index.to_string_lossy().to_string();
        let objects_dir = shadow.common_dir.join("objects");
        let run_step = |args: &[&str]| -> ApiResult<String> {
            let r = self
                .run_full_with_launch(
                    &shadow.work_tree,
                    args,
                    &[("GIT_INDEX_FILE", ix.as_str())],
                    &[],
                    64 * 1024,
                    deadline,
                    false,
                    GitLaunch::WriteAudited {
                        shadow: &shadow,
                        writable: vec![objects_dir.clone()],
                    },
                )
                .map_err(|f| match f {
                    Failed::Forbidden(m) => Error::new(Code::Forbidden, m),
                    other => Error::new(Code::Internal, String::from(other)),
                })?;
            match r.code {
                Some(0) => Ok(String::from_utf8_lossy(&r.stdout).trim().to_string()),
                Some(_) => Err(Error::new(Code::Invalid, r.stderr)),
                None => Err(Error::new(Code::Internal, "git cancelled or timed out")),
            }
        };
        if !tmp_index.exists() {
            run_step(&["read-tree", "HEAD"])?;
        }
        run_step(&["add", "--all"])?;
        run_step(&["write-tree"])
    }

    /// Run `git ls-remote --tags -- <url>` for a named remote without ever parsing the untrusted
    /// repository's `.git/config`: first reads `remote.<remote>.url` via the audited read-only
    /// sandbox, then executes `ls-remote` against an empty isolated `GIT_DIR` under
    /// `<node_home>/staging/`.
    pub(crate) fn ls_remote_tags(
        &self,
        dir: &Path,
        remote: &str,
        cap: usize,
        deadline: std::time::Duration,
    ) -> ApiResult<Ran> {
        let key = format!("remote.{remote}.url");
        let url_ran = self
            .read_with(
                dir,
                &["config", "--get", &key],
                &[],
                &[],
                64 * 1024,
                deadline,
            )
            .map_err(|f| match f {
                Failed::Forbidden(m) => Error::new(Code::Forbidden, m),
                other => Error::new(Code::Internal, String::from(other)),
            })?;
        let target = if url_ran.code == Some(0) {
            let raw = String::from_utf8_lossy(&url_ran.stdout).trim().to_string();
            if raw.is_empty() {
                return Err(Error::new(
                    Code::Invalid,
                    format!("unknown remote: {remote}"),
                ));
            }
            raw
        } else {
            return Err(Error::new(
                Code::Invalid,
                if url_ran.stderr.is_empty() {
                    format!("unknown remote: {remote}")
                } else {
                    url_ran.stderr
                },
            ));
        };
        let staging_root = ensure_protected_node_subdir(&self.inner.cfg.home, NODE_STAGING_DIR)?;
        let empty_tmp = tempfile::Builder::new()
            .prefix(".steve-ls-remote-")
            .tempdir_in(&staging_root)
            .map_err(|e| Error::new(Code::Internal, format!("create ls-remote staging: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(empty_tmp.path(), std::fs::Permissions::from_mode(0o700));
        }
        let unused_git_dir = empty_tmp.path().join("unused-git-dir");
        let r = self
            .run_full_with_launch(
                empty_tmp.path(),
                &["ls-remote", "--tags", "--", &target],
                &[("GIT_TERMINAL_PROMPT", "0")],
                &[],
                cap,
                deadline,
                false,
                GitLaunch::IsolatedRemote {
                    empty_git_dir: &unused_git_dir,
                },
            )
            .map_err(|f| Error::new(Code::Internal, String::from(f)))?;
        if r.code.is_none() {
            return Err(Error::new(Code::Internal, "git cancelled or timed out"));
        }
        Ok(r)
    }

    /// A git that changes the repository (a rebase, its abort, a fetch), under the pipe with the
    /// deadline given: as [`Commands::read_with`] without the read-only environment.
    pub(crate) fn write_with(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        deadline: std::time::Duration,
    ) -> Result<Ran, Failed> {
        let mut all: Vec<(&str, &str)> = vec![("GIT_TERMINAL_PROMPT", "0"), ("GIT_EDITOR", "true")];
        all.extend_from_slice(env);
        self.run_full_with_launch(
            dir,
            args,
            &all,
            &[],
            1 << 20,
            deadline,
            git_touches_worktrees(args),
            GitLaunch::Mutating,
        )
    }

    /// `git args` in `dir` under the pipe: stdout (the first `cap` bytes, the rest drained and
    /// dropped) and whether it was cut; a failure is its stderr.
    fn run(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        cap: usize,
        lock_worktrees: bool,
    ) -> Result<(Vec<u8>, bool), Failed> {
        let r = self.run_full_with_launch(
            dir,
            args,
            env,
            &[],
            cap,
            DEADLINE,
            lock_worktrees,
            GitLaunch::Mutating,
        )?;
        match r.code {
            Some(0) => Ok((r.stdout, r.truncated)),
            Some(_) => Err(Failed::Git(r.stderr)),
            None => Err(Failed::Pipe("git cancelled or timed out".into())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_full_with_launch(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        input: &[u8],
        cap: usize,
        limit: std::time::Duration,
        lock_worktrees: bool,
        launch: GitLaunch<'_>,
    ) -> Result<Ran, Failed> {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::Ordering;
        let session = control_session(&self.op);
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(Failed::Pipe("node shutting down".into()));
        }
        let started_at = std::time::Instant::now();
        let deadline = started_at + limit;
        // Advisory `flock` on the repository's common `.git` directory (`O_RDONLY | O_CLOEXEC`)
        // serializes `git worktree` changes (`.git/worktrees` directory creation/removal) with
        // `steve-core` (`prune_worktrees`, `lane`, `tidy`) and sibling processes while honoring
        // `limit` and Node shutdown; non-worktree commands (`fetch`, `rebase`, `push`) do not lock.
        let _worktrees_lock = if lock_worktrees
            && let Some(common) = common_git_dir(dir)
            && let Ok(f_dir) = std::fs::File::open(common)
        {
            loop {
                if unsafe { libc::flock(f_dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                    break Some(f_dir);
                }
                let err = std::io::Error::last_os_error();
                if !matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) {
                    break None;
                }
                if self.inner.closed.load(Ordering::SeqCst) {
                    return Err(Failed::Pipe("node shutting down".into()));
                }
                if std::time::Instant::now() >= deadline {
                    return Ok(Ran {
                        code: None,
                        stdout: Vec::new(),
                        truncated: false,
                        stderr: String::new(),
                    });
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        } else {
            None
        };
        let GitPipes {
            mut child,
            pid,
            started,
            sent,
            feeding,
            mut out,
            mut err,
        } = self.open_git_pipes(dir, args, env, input, &session, launch)?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut truncated = false;
        let mut out_eof = false;
        let mut err_eof = false;
        const ERR_CAP: usize = 64 * 1024;
        let status = loop {
            if !out_eof {
                let (t, eof) = drain_git_pipe(&mut out, &mut stdout, cap);
                truncated |= t;
                out_eof = eof;
            }
            if !err_eof {
                let (_, eof) = drain_git_pipe(&mut err, &mut stderr, ERR_CAP);
                err_eof = eof;
            }
            if let Ok(Some(status)) = child.try_wait() {
                break Some(status);
            }
            let now = std::time::Instant::now();
            if sent.is_err() || self.inner.closed.load(Ordering::SeqCst) || now >= deadline {
                // Child is unreaped, so its pid cannot have been recycled. Descendants are killed
                // only while the group identity still matches; uncertainty retains the procs row.
                if crate::procs::state(pid, started) == crate::procs::Stopped::Alive {
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            wait_git_pipes(
                (!out_eof).then(|| out.as_raw_fd()),
                (!err_eof).then(|| err.as_raw_fd()),
                deadline.saturating_duration_since(now),
            );
        };
        if !out_eof {
            truncated |= drain_git_pipe(&mut out, &mut stdout, cap).0;
        }
        if !err_eof {
            let _ = drain_git_pipe(&mut err, &mut stderr, ERR_CAP);
        }
        if !crate::procs::wait_gone(pid, started).gone() {
            return Err(Failed::Pipe("git group stop uncertain".into()));
        }
        self.inner
            .j
            .tx(|t| t.drop_proc(&session, pid))
            .map_err(|e| Failed::Pipe(e.to_string()))?;
        if let Some(f) = feeding {
            let _ = f.join();
        }
        Ok(Ran {
            code: status.map(|s| s.code().unwrap_or(-1)),
            stdout,
            truncated,
            stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        })
    }

    /// Register the child before releasing its go pipe, then make both output pipes bounded.
    fn open_git_pipes(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        input: &[u8],
        session: &SessionId,
        launch: GitLaunch<'_>,
    ) -> Result<GitPipes, Failed> {
        use std::ffi::OsString;
        use std::io::Write;
        use std::os::{fd::AsRawFd, unix::process::CommandExt};
        use std::process::Stdio;
        let path_env = std::env::var_os("PATH");
        let git_bin = steve_runtime::process::resolve_program(
            std::ffi::OsStr::new("git"),
            path_env.as_deref(),
            None,
        )
        .map_err(|e| Failed::Pipe(e.to_string()))?;
        let work_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let user_home = Some(self.inner.cfg.acp.user_home.as_path());

        let build_sh_args = |prefix: &[&str]| -> Vec<OsString> {
            let mut sh_args: Vec<OsString> = vec![
                "-c".into(),
                "IFS= read -r go || exit 125; exec \"$@\"".into(),
                "steve-git".into(),
                git_bin.clone().into_os_string(),
            ];
            sh_args.extend(prefix.iter().map(OsString::from));
            sh_args.extend(args.iter().map(OsString::from));
            sh_args
        };

        let mut cmd = match launch {
            GitLaunch::ReadOnlyAudited(shadow) => {
                let sh_args = build_sh_args(LOCAL_ISOLATED_SAFE_CONFIG);
                let mut readable = shadow.readable_paths();
                if work_dir != shadow.work_tree {
                    readable.push(work_dir.clone());
                }
                let (prog, wrapped) = self.inner.confine.wrap_readonly_host_git(
                    PathBuf::from("/bin/sh"),
                    sh_args,
                    &readable,
                    Some(&shadow.shadow_dir),
                    Some(&work_dir),
                    user_home,
                );
                let prog = steve_runtime::process::resolve_program(
                    prog.as_os_str(),
                    path_env.as_deref(),
                    None,
                )
                .map_err(|e| Failed::Pipe(e.to_string()))?;
                let mut c = Command::new(&prog);
                c.args(&wrapped).current_dir(&work_dir);
                for key in HOST_GIT_STRIP_ENV {
                    c.env_remove(key);
                }
                c.env("GIT_DIR", &shadow.shadow_dir)
                    .env("GIT_WORK_TREE", &shadow.work_tree)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_ATTR_NOSYSTEM", "1")
                    .env("GIT_OPTIONAL_LOCKS", "0")
                    .env("GIT_NO_LAZY_FETCH", "1")
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("GIT_LFS_SKIP_SMUDGE", "1")
                    .env("LC_ALL", "C");
                c
            }
            GitLaunch::WriteAudited { shadow, writable } => {
                let sh_args = build_sh_args(LOCAL_ISOLATED_SAFE_CONFIG);
                let mut readable = shadow.readable_paths();
                if work_dir != shadow.work_tree {
                    readable.push(work_dir.clone());
                }
                let (prog, wrapped) = self.inner.confine.wrap_confined_host_git_write(
                    PathBuf::from("/bin/sh"),
                    sh_args,
                    &readable,
                    &writable,
                    Some(&shadow.shadow_dir),
                    steve_confine::HostGitShadowAccess::ReadWrite,
                    Some(&work_dir),
                    user_home,
                );
                let prog = steve_runtime::process::resolve_program(
                    prog.as_os_str(),
                    path_env.as_deref(),
                    None,
                )
                .map_err(|e| Failed::Pipe(e.to_string()))?;
                let mut c = Command::new(&prog);
                c.args(&wrapped).current_dir(&work_dir);
                for key in HOST_GIT_STRIP_ENV {
                    c.env_remove(key);
                }
                c.env("GIT_DIR", &shadow.shadow_dir)
                    .env("GIT_WORK_TREE", &shadow.work_tree)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_ATTR_NOSYSTEM", "1")
                    .env("GIT_OPTIONAL_LOCKS", "0")
                    .env("GIT_NO_LAZY_FETCH", "1")
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("GIT_LFS_SKIP_SMUDGE", "1")
                    .env("LC_ALL", "C");
                c
            }
            GitLaunch::ConfinedMutating { writable } => {
                let sh_args = build_sh_args(LOCAL_ISOLATED_SAFE_CONFIG);
                let readable = vec![work_dir.clone()];
                let (prog, wrapped) = self.inner.confine.wrap_confined_host_git_write(
                    PathBuf::from("/bin/sh"),
                    sh_args,
                    &readable,
                    &writable,
                    None,
                    steve_confine::HostGitShadowAccess::ReadOnly,
                    Some(&work_dir),
                    user_home,
                );
                let prog = steve_runtime::process::resolve_program(
                    prog.as_os_str(),
                    path_env.as_deref(),
                    None,
                )
                .map_err(|e| Failed::Pipe(e.to_string()))?;
                let mut c = Command::new(&prog);
                c.args(&wrapped).current_dir(&work_dir);
                for key in HOST_GIT_STRIP_ENV {
                    c.env_remove(key);
                }
                c.env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_ATTR_NOSYSTEM", "1")
                    .env("GIT_LFS_SKIP_SMUDGE", "1")
                    .env("LC_ALL", "C");
                c
            }
            GitLaunch::IsolatedRemote { empty_git_dir } => {
                const ISOLATED_REMOTE_CONFIG: &[&str] = &[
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
                    "-c",
                    "submodule.recurse=false",
                ];
                let sh_args = build_sh_args(ISOLATED_REMOTE_CONFIG);
                let mut c = Command::new("/bin/sh");
                c.args(&sh_args).current_dir(&work_dir);
                for key in HOST_GIT_STRIP_ENV {
                    c.env_remove(key);
                }
                c.env("GIT_DIR", empty_git_dir)
                    .env("GIT_ATTR_NOSYSTEM", "1")
                    .env("GIT_LFS_SKIP_SMUDGE", "1")
                    .env("LC_ALL", "C");
                c
            }
            GitLaunch::Mutating => {
                const MUTATING_SAFE_CONFIG: &[&str] = &[
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "core.attributesFile=/dev/null",
                    "-c",
                    "protocol.ext.allow=never",
                    "-c",
                    "submodule.recurse=false",
                    "-c",
                    "status.submoduleSummary=false",
                    "-c",
                    "diff.ignoreSubmodules=all",
                ];
                let sh_args = build_sh_args(MUTATING_SAFE_CONFIG);
                let mut c = Command::new("/bin/sh");
                c.args(&sh_args).current_dir(dir);
                for key in [
                    "GIT_DIR",
                    "GIT_WORK_TREE",
                    "GIT_COMMON_DIR",
                    "GIT_CONFIG_PARAMETERS",
                    "GIT_CONFIG_COUNT",
                ] {
                    c.env_remove(key);
                }
                c.env("GIT_ATTR_NOSYSTEM", "1")
                    .env("GIT_LFS_SKIP_SMUDGE", "1");
                c
            }
        };
        for (name, _) in std::env::vars_os() {
            let key = name.to_string_lossy();
            if key.starts_with("GIT_TRACE") || key == "GIT_CURL_VERBOSE" {
                cmd.env_remove(name);
            }
        }
        let mut child = cmd
            .envs(env.iter().copied())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Failed::Pipe(e.to_string()))?;
        let pid = child.id() as i64;
        let started = crate::procs::start_time(pid);
        if let Err(e) = self.inner.j.tx(|t| {
            t.put_proc(
                session,
                pid,
                0,
                self.inner.incarnation,
                "workspace",
                started,
            )
        }) {
            drop(child.stdin.take());
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failed::Pipe(e.to_string()));
        }
        let mut pipe = child.stdin.take().expect("pipe");
        let sent = pipe.write_all(b"go\n");
        // what git reads comes after the go line, written on a thread of its own so a git that
        // writes as it reads never waits on this one
        let feeding = (sent.is_ok() && !input.is_empty()).then(|| {
            let data = input.to_vec();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&data);
            })
        });
        let out = child.stdout.take().expect("pipe");
        let err = child.stderr.take().expect("pipe");
        for fd in [out.as_raw_fd(), err.as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
            {
                if crate::procs::state(pid, started) == crate::procs::Stopped::Alive {
                    unsafe {
                        libc::kill(-(pid as i32), libc::SIGKILL);
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failed::Pipe(
                    "cannot bound git pipes; process evidence retained".into(),
                ));
            }
        }
        Ok(GitPipes {
            child,
            pid,
            started,
            sent,
            feeding,
            out,
            err,
        })
    }
}

/// The running Git process and its pipes, with the journal's original process identity.
struct GitPipes {
    child: std::process::Child,
    pid: i64,
    started: Option<u64>,
    sent: std::io::Result<()>,
    feeding: Option<std::thread::JoinHandle<()>>,
    out: std::process::ChildStdout,
    err: std::process::ChildStderr,
}

/// Minimum `poll(2)` timeout (ms) when draining git pipes so we never busy-spin on sub-millisecond remainders.
const GIT_PIPE_POLL_MIN_MS: u128 = 1;
/// Maximum `poll(2)` wait slice (ms) so timeout and shutdown checks stay responsive.
const GIT_PIPE_POLL_MAX_MS: u128 = 10;
/// Brief sleep step after both stdout and stderr reach EOF while waiting for the child process to exit.
const GIT_PIPE_EOF_WAIT_STEP: std::time::Duration = std::time::Duration::from_millis(1);
/// Single non-blocking `read(2)` buffer size when draining git stdout/stderr pipes.
const GIT_PIPE_READ_BUF_BYTES: usize = 4096;
/// Maximum read iterations per tick so a continuously writable pipe never starves deadline checks.
const GIT_PIPE_DRAIN_ITERS_PER_TICK: usize = 64;

/// Wait until any open git output pipe is readable (or closed), bounded to [`GIT_PIPE_POLL_MAX_MS`]
/// so timeout and shutdown checks stay responsive without sleeping on every EAGAIN.
fn wait_git_pipes(out_fd: Option<i32>, err_fd: Option<i32>, remaining: std::time::Duration) {
    let mut fds = [
        libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let mut nfds = 0usize;
    for fd in [out_fd, err_fd].into_iter().flatten() {
        fds[nfds].fd = fd;
        nfds += 1;
    }
    if nfds == 0 {
        std::thread::sleep(remaining.min(GIT_PIPE_EOF_WAIT_STEP));
        return;
    }
    let timeout_ms = remaining
        .as_millis()
        .clamp(GIT_PIPE_POLL_MIN_MS, GIT_PIPE_POLL_MAX_MS) as libc::c_int;
    let _ = unsafe { libc::poll(fds.as_mut_ptr(), nfds as libc::nfds_t, timeout_ms) };
}

/// Drain a bounded per-tick batch; excess bytes are discarded so the child can finish.
/// Returns `(truncated, eof)`.
fn drain_git_pipe(reader: &mut dyn std::io::Read, dest: &mut Vec<u8>, cap: usize) -> (bool, bool) {
    let mut cut = false;
    let mut eof = false;
    let mut buf = [0; GIT_PIPE_READ_BUF_BYTES];
    // Per tick budget; a continuously writable pipe must not starve timeout checks.
    for _ in 0..GIT_PIPE_DRAIN_ITERS_PER_TICK {
        match reader.read(&mut buf) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => {
                // past the cap the rest is read and dropped, so git can finish
                let keep = n.min(cap.saturating_sub(dest.len()));
                dest.extend_from_slice(&buf[..keep]);
                cut |= keep < n;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                eof = true;
                break;
            }
        }
    }
    (cut, eof)
}

/// How long a git under the pipe may take, unless its caller says otherwise.
const DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// What one git under the pipe did.
pub(crate) struct Ran {
    /// `None`: it did not finish (cancelled, past its deadline).
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub truncated: bool,
    pub stderr: String,
}

/// How long fetching the remote a new branch starts from may take.
const FETCH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// Where a new branch starts when the caller names no base: the remote's default branch as it is
/// now, fetched right before (a local checkout may be far behind it, and work branched from there
/// collides with what the remote already has). The remote is `origin`, else the only one there is.
/// `HEAD` when the repository has no remote, it cannot be reached, or its default branch is not
/// known: the work starts where it always did. An explicit authentication failure is surfaced
/// instead of silently creating a branch at a potentially stale local HEAD.
pub(crate) fn fresh_base(commands: &Commands, repo: &Path) -> ApiResult<String> {
    let remotes = commands.git(repo, &["remote"]).unwrap_or_default();
    let names: Vec<&str> = remotes
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect();
    let remote = match names.as_slice() {
        [] => return Ok("HEAD".into()),
        [one] => *one,
        many if many.contains(&"origin") => "origin",
        _ => return Ok("HEAD".into()),
    };
    let fetch = |args: &[&str]| {
        let Ok(r) = commands.write_with(repo, args, &[], FETCH_DEADLINE) else {
            return Ok(false);
        };
        if r.code == Some(0) {
            return Ok(true);
        }
        if let Some(error) = crate::git::authentication_error(&r.stderr) {
            return Err(error);
        }
        Ok(false)
    };
    if !fetch(&["fetch", "--quiet", remote])? {
        return Ok("HEAD".into());
    }
    let has = |r: &str| {
        commands
            .git(
                repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{r}^{{commit}}"),
                ],
            )
            .is_ok()
    };
    let head = format!("refs/remotes/{remote}/HEAD");
    /* a clone knows its remote's default branch; a remote added by hand learns it once */
    if !has(&head) {
        fetch(&["remote", "set-head", remote, "--auto"])?;
    }
    Ok([
        head,
        format!("refs/remotes/{remote}/main"),
        format!("refs/remotes/{remote}/master"),
    ]
    .into_iter()
    .find(|r| has(r))
    .unwrap_or_else(|| "HEAD".into()))
}

/// Two spellings of the same directory (a symlinked temp dir, say).
fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (a.canonicalize(), b.canonicalize()),
            (Ok(x), Ok(y)) if x == y
        )
}

/// Preserve the requested branch unless another worktree already owns it. Separate installations
/// sharing a repository and item numbers must never steal each other's branch; when occupied by
/// another worktree, namespace the branch under `steve/<sha12(parent)>-<suffix>`.
pub(crate) fn choose_worktree_branch(
    commands: &Commands,
    repo: &Path,
    target: &Path,
    requested: &str,
) -> String {
    // Branch names cannot contain newlines. Avoid parsing porcelain paths: older Git lacks -z,
    // and its C quoting of Unicode/control characters does not name the literal directory.
    let listing = commands
        .git(repo, &["worktree", "list", "--porcelain"])
        .unwrap_or_default();
    let occupied = listing
        .lines()
        .any(|l| l.strip_prefix("branch refs/heads/") == Some(requested));
    let same_worktree = occupied
        && target.exists()
        && commands
            .git(target, &["rev-parse", "--show-toplevel"])
            .is_ok_and(|root| same_dir(Path::new(&root), target))
        && commands
            .git(target, &["symbolic-ref", "--short", "HEAD"])
            .is_ok_and(|head| head == requested);
    if !occupied || same_worktree {
        return requested.to_string();
    }
    let parent = target.parent().unwrap_or(target);
    let namespace = hex::encode(sha2::Sha256::digest(parent.to_string_lossy().as_bytes()));
    let suffix = requested.strip_prefix("steve/").unwrap_or(requested);
    format!("steve/{}-{suffix}", &namespace[..12])
}

/// Local git config key suffix recording the exact commit SHA an item branch was cut from.
pub(crate) const BRANCH_BASE_CONFIG_SUFFIX: &str = "steveBase";

/// A worktree of `repo` at `path` on `branch` (created from `base`, else from [`fresh_base`], when
/// new). One that is there already is adopted only if it is a worktree of that very repository on
/// that branch. If `branch` is already checked out in a different worktree, a namespaced branch is
/// chosen automatically and returned.
pub(crate) fn add_worktree(
    commands: &Commands,
    repo: &Path,
    path: &Path,
    branch: &str,
    base: Option<&str>,
) -> ApiResult<String> {
    let invalid = |e| Error::new(Code::Invalid, format!("git worktree: {e}"));
    let actual_branch = choose_worktree_branch(commands, repo, path, branch);
    if path.exists() {
        check_worktree(commands, repo, path, &actual_branch).map_err(invalid)?;
        return Ok(actual_branch);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| invalid(e.to_string()))?;
    }
    let p = path.to_string_lossy();
    if commands
        .git(repo, &["rev-parse", "--verify", &actual_branch])
        .is_ok()
    {
        commands
            .git(repo, &["worktree", "add", &p, &actual_branch])
            .map(|_| actual_branch)
            .map_err(invalid)
    } else {
        let base = match base {
            Some(b) => b.to_string(),
            None => fresh_base(commands, repo)?,
        };
        /* `--no-track`: the item's branch is its own, not a copy of the remote's default one */
        commands
            .git(
                repo,
                &[
                    "worktree",
                    "add",
                    "--no-track",
                    "-b",
                    &actual_branch,
                    &p,
                    &base,
                ],
            )
            .map_err(invalid)?;
        if let Ok(base_sha) = commands.git(path, &["rev-parse", "--verify", "HEAD^{commit}"]) {
            let key = format!("branch.{actual_branch}.{BRANCH_BASE_CONFIG_SUFFIX}");
            if let Err(err) = commands.git(repo, &["config", "--local", &key, &base_sha]) {
                tracing::warn!(branch = %actual_branch, error = %err, "failed to record branch cut-off base");
            }
        }
        Ok(actual_branch)
    }
}

/// How many bytes are free where a worktree goes (`None`: it cannot be told).
pub(crate) type FreeBytes = Box<dyn Fn() -> Option<u64> + Send>;

/// [`add_worktree`], refused (`exhausted`, "disk low") when the worktree would be new on a new
/// branch while fewer than the floor's bytes are free there: a new item waits for disk space, one
/// whose branch is there gets its sources back (megabytes).
pub(crate) fn add_worktree_above(
    commands: &Commands,
    repo: &Path,
    path: &Path,
    branch: &str,
    base: Option<&str>,
    floor: Option<(u64, FreeBytes)>,
) -> ApiResult<String> {
    let actual_branch = choose_worktree_branch(commands, repo, path, branch);
    if let Some((floor, free)) = floor
        && !path.exists()
        && commands
            .git(
                repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{actual_branch}"),
                ],
            )
            .is_err()
        && let Some(free) = free()
        && free < floor
    {
        return Err(Error::new(
            Code::Exhausted,
            format!("disk low: {free} bytes free, the floor is {floor}"),
        ));
    }
    add_worktree(commands, repo, path, &actual_branch, base)
}

/// `path` is a worktree of `repo` with `branch` checked out.
pub(crate) fn check_worktree(
    commands: &Commands,
    repo: &Path,
    path: &Path,
    branch: &str,
) -> Result<(), String> {
    let common = |d: &Path| -> Result<PathBuf, String> {
        let c = commands.git(
            d,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        PathBuf::from(c).canonicalize().map_err(|e| e.to_string())
    };
    if common(path)? != common(repo)? {
        return Err(format!(
            "{} is not a worktree of {}",
            path.display(),
            repo.display()
        ));
    }
    let top = PathBuf::from(commands.git(path, &["rev-parse", "--show-toplevel"])?)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if top != path.canonicalize().map_err(|e| e.to_string())? {
        return Err(format!("{} is inside another worktree", path.display()));
    }
    let head = commands.git(path, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if head != branch {
        return Err(format!(
            "{} has {head} checked out, not {branch}",
            path.display()
        ));
    }
    Ok(())
}

/// Removes a worktree or a scratch directory; a directory the workspace only adopted (an existing
/// project directory) is never removed. Returns what could not be done (a branch git would not
/// delete), never swallowing it.
pub(crate) fn remove(
    commands: &Commands,
    kind: &PrepareKind,
    path: &Path,
    repo: Option<&Path>,
    branch: Option<&str>,
    keep_branch: bool,
) -> Result<Option<String>, String> {
    match kind {
        PrepareKind::Existing { .. } => Ok(None),
        PrepareKind::Scratch => {
            if path.exists() {
                std::fs::remove_dir_all(path).map_err(|e| e.to_string())?;
            }
            Ok(None)
        }
        PrepareKind::Worktree { .. } => {
            let repo = repo.ok_or("no repository")?;
            let homes = commands.host_git_homes();
            let user_home = Some(commands.inner.cfg.acp.user_home.as_path());
            let ctx = HostGitContext {
                confine: Some(&commands.inner.confine),
                homes: Some(homes),
                user_home,
                roots: None,
            };
            match verify_and_remove_linked_worktree(repo, path, ctx, |common| {
                commands
                    .git_confined_write(repo, &["worktree", "prune"], vec![common])
                    .map(|_| ())
            }) {
                LinkedWorktreeRemoval::Absent | LinkedWorktreeRemoval::Removed => {}
                LinkedWorktreeRemoval::Dirty(msg) | LinkedWorktreeRemoval::Failed(msg) => {
                    return Err(msg);
                }
            }
            let mut writable = Vec::new();
            if let Some(common) = common_git_dir(repo) {
                writable.push(common);
            }
            match (keep_branch, branch) {
                (false, Some(b)) => Ok(commands
                    .git_confined_write(repo, &["branch", "-d", b], writable)
                    .err()
                    .map(|e| format!("branch {b} kept: {e}"))),
                _ => Ok(None),
            }
        }
    }
}

/// A recorded workspace path is still a directory, and (for one under a root) still inside a root
/// that allows workspaces.
pub fn still_valid(path: &Path, roots: &[Root], under_root: bool) -> ApiResult<PathBuf> {
    let real = path
        .canonicalize()
        .map_err(|_| Error::new(Code::Invalid, "the workspace directory is gone"))?;
    if !real.is_dir() {
        return Err(Error::new(
            Code::Invalid,
            "the workspace is not a directory",
        ));
    }
    if under_root
        && !roots
            .iter()
            .filter(|r| r.access == RootAccess::ReadWrite)
            .filter_map(|r| r.path.canonicalize().ok())
            .any(|r| real.starts_with(r))
    {
        return Err(Error::new(Code::Forbidden, "the workspace left its root"));
    }
    Ok(real)
}

/// Writable: a file of a fresh random name can be created and removed in it. Nothing that was there
/// is touched (create-new, never following an existing name).
pub(crate) fn usable(path: &Path) -> bool {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let name = format!(
        ".steve-node-probe-{}",
        &hex::encode(sha2::Sha256::digest(format!(
            "{n}{:?}",
            std::thread::current().id()
        )))[..16]
    );
    let probe = path.join(name);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// How a path is shown: with `~` for the home directory.
pub(crate) fn display(path: &Path) -> String {
    let s = path.to_string_lossy().to_string();
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => {
            let h = h.to_string_lossy().to_string();
            match s.strip_prefix(&h) {
                Some(rest) => format!("~{rest}"),
                None => s,
            }
        }
        _ => s,
    }
}

/// Bounded timeout for one lightweight workspace fingerprint probe.
const WORKSPACE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// Output cap for `git status --porcelain=v2 --branch -z` during progress observation.
const WORKSPACE_PROBE_OUTPUT_CAP: usize = 256 * 1024;
/// Maximum dirty/untracked paths stat'd to detect repeated edits on the same dirty file.
const WORKSPACE_STAT_PATHS_MAX: usize = 256;
/// Maximum directory entries visited when fingerprinting a non-git workspace.
const WORKSPACE_WALK_ENTRIES_MAX: usize = 1024;

/// Directories the progress fingerprint never walks: every toolchain's in-tree build and cache
/// directories, named in the toolchain data rather than here.
static WALK_SKIPPED_DIRS: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
    steve_toolchains::Toolchains::builtin()
        .in_tree_names()
        .into_iter()
        .map(str::to_owned)
        .collect()
});
/// Maximum recursion depth when fingerprinting a non-git workspace.
const WORKSPACE_WALK_DEPTH_MAX: usize = 4;

/// Protected control-plane subdirectory under `node_home` holding `project-roots.json` (#744-B4, gate8-B2).
pub const NODE_CONTROL_DIR: &str = "control";
/// Protected subdirectory under `node_home` holding shared bare Git mirrors (#744-B3).
pub const NODE_MIRRORS_DIR: &str = "mirrors";
/// Protected subdirectory under `node_home` holding transient worktree staging trees (gate8-B2).
pub const NODE_STAGING_DIR: &str = "staging";

/// Maximum bytes read from an untrusted repository's `.git/config` or `info/exclude` during
/// audited shadow `GIT_DIR` construction.
const MAX_AUDIT_GIT_CONFIG_BYTES: usize = 1024 * 1024;
/// Output cap for host-side dirty-tree checks (`git status --porcelain`).
const UNTRUSTED_DIRTY_OUTPUT_CAP: usize = 64 * 1024;
/// Timeout for host-side dirty-tree checks (`git status --porcelain`).
const UNTRUSTED_DIRTY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Inherited Git/transport environment variables stripped before running hardened host-side Git.
pub const HOST_GIT_STRIP_ENV: &[&str] = &[
    "GIT_DIR",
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
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_PREFIX",
    "GIT_PROTOCOL_FROM_USER",
    "GIT_TEMPLATE_DIR",
    "GIT_EXTERNAL_DIFF",
    "GIT_PROXY_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
];

/// Host-side `-c` overrides prepended to network-capable mirror `clone`/`fetch`/`ls-remote` calls
/// while keeping the owner's OS credential helpers and SSH agent intact.
pub const HOST_GIT_SAFE_CONFIG: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "http.followRedirects=false",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "protocol.file.allow=never",
    "-c",
    "core.pager=cat",
    "-c",
    "core.editor=true",
    "-c",
    "core.askPass=",
    "-c",
    "core.alternateRefsCommand=",
    "-c",
    "submodule.recurse=false",
    "-c",
    "status.submoduleSummary=false",
    "-c",
    "diff.ignoreSubmodules=all",
];

/// Host-side `-c` overrides for strictly local/isolated operations (also disables SSH,
/// submodules, and untracked cache alongside `GIT_CONFIG_GLOBAL=/dev/null` and
/// `GIT_CONFIG_NOSYSTEM=1`).
pub const LOCAL_ISOLATED_SAFE_CONFIG: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.sshCommand=false",
    "-c",
    "core.attributesFile=/dev/null",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "protocol.file.allow=never",
    "-c",
    "core.pager=cat",
    "-c",
    "core.editor=true",
    "-c",
    "core.askPass=",
    "-c",
    "core.alternateRefsCommand=",
    "-c",
    "submodule.recurse=false",
    "-c",
    "status.submoduleSummary=false",
    "-c",
    "diff.ignoreSubmodules=all",
];

/// Minimal audited bare repository config written atomically to every host-managed mirror (#744-B3).
pub const MIRROR_MINIMAL_CONFIG: &[u8] = b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n";

/// Ensure a protected `0o700` subdirectory directly under `node_home` exists and is not a symlink.
pub fn ensure_protected_node_subdir(node_home: &Path, name: &str) -> ApiResult<PathBuf> {
    let dir = node_home.join(name);
    if let Ok(meta) = std::fs::symlink_metadata(&dir) {
        if meta.file_type().is_symlink() {
            return Err(Error::new(
                Code::Forbidden,
                format!("protected node directory {name} cannot be a symlink"),
            ));
        }
        if !meta.is_dir() {
            return Err(Error::new(
                Code::Internal,
                format!("protected node path {name} is not a directory"),
            ));
        }
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .map_err(|e| Error::new(Code::Internal, format!("create {name} dir: {e}")))?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir_all(&dir)
            .map_err(|e| Error::new(Code::Internal, format!("create {name} dir: {e}")))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| Error::new(Code::Internal, format!("chmod {name} dir: {e}")))?;
    }
    Ok(dir)
}

/// Allocate an isolated transient staging path inside `<node_home>/staging/` (`NODE_PROTECTED`)
/// so concurrent sandboxed sessions can never observe or tamper with in-flight clones (gate8-B2).
pub fn prepare_staging_path(node_home: &Path, op: &OperationId) -> ApiResult<PathBuf> {
    let staging_root = ensure_protected_node_subdir(node_home, NODE_STAGING_DIR)?;
    let stage = staging_root.join(format!(
        ".wt-stage-{}-{}",
        dir_name(op.as_str()),
        uuid::Uuid::new_v4().simple()
    ));
    Ok(stage)
}

/// Replace `<mirror>/config` atomically with [`MIRROR_MINIMAL_CONFIG`] and remove any `hooks`
/// entry so a bare mirror can never harbor attacker-injected config or hooks (#744-B3).
pub fn sanitize_mirror_config(mirror: &Path) -> ApiResult<()> {
    use std::io::Write;
    let cfg_path = mirror.join("config");
    if let Ok(meta) = std::fs::symlink_metadata(&cfg_path)
        && meta.file_type().is_symlink()
    {
        return Err(Error::new(
            Code::Forbidden,
            "mirror config cannot be a symlink",
        ));
    }
    let hooks_path = mirror.join("hooks");
    if let Ok(meta) = std::fs::symlink_metadata(&hooks_path) {
        if meta.file_type().is_symlink() || meta.is_file() {
            let _ = std::fs::remove_file(&hooks_path);
        } else if meta.is_dir() {
            let _ = std::fs::remove_dir_all(&hooks_path);
        }
    }
    let tmp_cfg = mirror.join(format!("config.tmp.{}", uuid::Uuid::new_v4().simple()));
    let mut file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&tmp_cfg)
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp_cfg)
        }
    }
    .map_err(|e| Error::new(Code::Internal, format!("prepare mirror config: {e}")))?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(MIRROR_MINIMAL_CONFIG)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_cfg);
        return Err(Error::new(
            Code::Internal,
            format!("write mirror config: {e}"),
        ));
    }
    if let Err(e) = std::fs::rename(&tmp_cfg, &cfg_path) {
        let _ = std::fs::remove_file(&tmp_cfg);
        return Err(Error::new(
            Code::Internal,
            format!("publish mirror config: {e}"),
        ));
    }
    Ok(())
}

/// Classify raw Git remote stderr into a safe, typed Node error without ever leaking credentials,
/// host paths, or raw command output to the Hub or timeline (#744 should-fix #4).
pub fn classify_remote_git_error(stderr: &str) -> Error {
    let text = stderr.to_ascii_lowercase();
    if [
        "authentication failed",
        "could not read username",
        "could not read password",
        "permission denied",
        "error: 401",
        "error: 403",
        "host key verification failed",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Error::new(Code::Forbidden, "git remote authentication failed")
    } else if [
        "repository not found",
        "error: 404",
        "does not appear to be a git repository",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Error::new(Code::Invalid, "git remote repository not found")
    } else if [
        "couldn't find remote ref",
        "fatal: remote branch",
        "remote branch ",
        "not found in upstream",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Error::new(Code::Invalid, "git remote branch not found")
    } else if [
        "could not resolve",
        "failed to connect",
        "connection refused",
        "connection timed out",
        "connection reset",
        "connection closed",
        "network is unreachable",
        "unable to access",
        "ssl",
        "tls",
        "early eof",
        "remote end hung up",
        "timed out",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        Error::new(Code::Unavailable, "git remote unreachable")
    } else {
        Error::new(Code::Invalid, "git remote operation failed")
    }
}

fn read_regular_file_capped(path: &Path, max_bytes: usize) -> std::result::Result<Vec<u8>, String> {
    use std::io::Read;
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    if meta.len() as usize > max_bytes {
        return Err(format!("{} exceeds {max_bytes} byte limit", path.display()));
    }
    let file = std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!("{} exceeds {max_bytes} byte limit", path.display()));
    }
    Ok(buf)
}

/// Maximum length of an allowlisted branch or remote name/value in an audited Git config.
const MAX_AUDITED_REF_VALUE_LEN: usize = 255;
/// Maximum length of an allowlisted `remote.<name>.url` value in an audited Git config.
const MAX_AUDITED_REMOTE_URL_LEN: usize = 2048;

fn is_safe_single_line_config_value(val: &str, max_len: usize) -> bool {
    !val.is_empty()
        && val.len() <= max_len
        && !val
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\\'))
}

fn strip_unquoted_comment(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return &rest[..end];
        }
        return "";
    }
    trimmed.split(['#', ';']).next().unwrap_or("").trim()
}

/// Parse an untrusted `.git/config` using a strict structural allowlist and emit a synthetic safe
/// config file. Drops ALL executable or redirective sections (`filter.*`, `diff.*`, `include*`,
/// `core.fsmonitor`, `core.hooksPath`, `core.sshCommand`, `core.attributesFile`,
/// `remote.*.uploadpack`, `credential.*`, `extensions.worktreeConfig`, `alias.*`) while retaining
/// strictly passive repository metadata (`core.{filemode,ignorecase,precomposeunicode,symlinks,quotepath}`,
/// `extensions.objectformat`, `init.defaultBranch`, `branch.<name>.steve-base`, and
/// `remote.<name>.url`) so host-side read-only Git inspections never invoke untrusted commands.
fn build_audited_git_config(raw: &str) -> String {
    enum AuditedSection {
        None,
        Core,
        Extensions,
        Init,
        Branch(String),
        Remote(String),
    }

    let mut filemode: Option<bool> = None;
    let mut ignorecase: Option<bool> = None;
    let mut precomposeunicode: Option<bool> = None;
    let mut symlinks: Option<bool> = None;
    let mut quotepath: Option<bool> = None;
    let mut abbrev: Option<String> = None;
    let mut objectformat: Option<&'static str> = None;
    let mut default_branch: Option<String> = None;
    let mut branch_bases: Vec<(String, String)> = Vec::new();
    let mut remote_urls: Vec<(String, String)> = Vec::new();
    let mut section = AuditedSection::None;

    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            section = AuditedSection::None;
            if let Some(end) = rest.find(']') {
                let header = rest[..end].trim();
                if let Some((sec_raw, sub_raw)) = header.split_once(char::is_whitespace) {
                    let sec = sec_raw.trim().to_ascii_lowercase();
                    let sub_trimmed = sub_raw.trim();
                    if let Some(inner) = sub_trimmed
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        && is_safe_single_line_config_value(inner, MAX_AUDITED_REF_VALUE_LEN)
                    {
                        match sec.as_str() {
                            "branch" => section = AuditedSection::Branch(inner.to_string()),
                            "remote" => section = AuditedSection::Remote(inner.to_string()),
                            _ => {}
                        }
                    }
                } else {
                    match header.to_ascii_lowercase().as_str() {
                        "core" => section = AuditedSection::Core,
                        "extensions" => section = AuditedSection::Extensions,
                        "init" => section = AuditedSection::Init,
                        _ => {}
                    }
                }
            }
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val_exact = strip_unquoted_comment(v);
        let val_lower = val_exact.to_ascii_lowercase();
        let parse_bool = |s: &str| match s {
            "true" | "yes" | "on" | "1" => Some(true),
            "false" | "no" | "off" | "0" => Some(false),
            _ => None,
        };
        match &section {
            AuditedSection::Core => match key.as_str() {
                "filemode" => filemode = parse_bool(&val_lower),
                "ignorecase" => ignorecase = parse_bool(&val_lower),
                "precomposeunicode" => precomposeunicode = parse_bool(&val_lower),
                "symlinks" => symlinks = parse_bool(&val_lower),
                "quotepath" => quotepath = parse_bool(&val_lower),
                "abbrev" => {
                    if val_lower == "auto" || val_lower == "no" {
                        abbrev = Some(val_lower);
                    } else if let Ok(n) = val_lower.parse::<u8>()
                        && (4..=64).contains(&n)
                    {
                        abbrev = Some(n.to_string());
                    }
                }
                _ => {}
            },
            AuditedSection::Extensions if key == "objectformat" => match val_lower.as_str() {
                "sha1" => objectformat = Some("sha1"),
                "sha256" => objectformat = Some("sha256"),
                _ => {}
            },
            AuditedSection::Init if key == "defaultbranch" => {
                if is_safe_single_line_config_value(val_exact, MAX_AUDITED_REF_VALUE_LEN) {
                    default_branch = Some(val_exact.to_string());
                }
            }
            AuditedSection::Branch(name) if key.eq_ignore_ascii_case(BRANCH_BASE_CONFIG_SUFFIX) => {
                if is_safe_single_line_config_value(val_exact, MAX_AUDITED_REF_VALUE_LEN) {
                    if let Some(slot) = branch_bases.iter_mut().find(|(n, _)| n == name) {
                        slot.1 = val_exact.to_string();
                    } else {
                        branch_bases.push((name.clone(), val_exact.to_string()));
                    }
                }
            }
            AuditedSection::Remote(name)
                if key == "url"
                    && is_safe_single_line_config_value(val_exact, MAX_AUDITED_REMOTE_URL_LEN) =>
            {
                if let Some(slot) = remote_urls.iter_mut().find(|(n, _)| n == name) {
                    slot.1 = val_exact.to_string();
                } else {
                    remote_urls.push((name.clone(), val_exact.to_string()));
                }
            }
            _ => {}
        }
    }

    let fmt_ver = if objectformat == Some("sha256") { 1 } else { 0 };
    let mut out = format!(
        "[core]\n\trepositoryformatversion = {fmt_ver}\n\tbare = false\n\thooksPath = /dev/null\n\tfsmonitor = false\n\tsshCommand = false\n\tattributesFile = /dev/null\n\tpager = cat\n\teditor = true\n\taskPass =\n\talternateRefsCommand =\n\tuntrackedCache = false\n"
    );
    for (name, val) in [
        ("filemode", filemode),
        ("ignorecase", ignorecase),
        ("precomposeunicode", precomposeunicode),
        ("symlinks", symlinks),
        ("quotepath", quotepath),
    ] {
        if let Some(b) = val {
            out.push_str(&format!(
                "\t{name} = {}\n",
                if b { "true" } else { "false" }
            ));
        }
    }
    if let Some(a) = abbrev {
        out.push_str(&format!("\tabbrev = {a}\n"));
    }
    out.push_str(
        "[status]\n\tsubmoduleSummary = false\n[diff]\n\tignoreSubmodules = all\n[submodule]\n\trecurse = false\n",
    );
    if let Some(fmt) = objectformat
        && fmt == "sha256"
    {
        out.push_str("[extensions]\n\tobjectformat = sha256\n");
    }
    if let Some(branch) = default_branch {
        out.push_str(&format!("[init]\n\tdefaultBranch = {branch}\n"));
    }
    for (branch, base) in branch_bases {
        out.push_str(&format!(
            "[branch \"{branch}\"]\n\t{BRANCH_BASE_CONFIG_SUFFIX} = {base}\n"
        ));
    }
    for (remote, url) in remote_urls {
        out.push_str(&format!("[remote \"{remote}\"]\n\turl = {url}\n"));
    }
    out
}

/// Validates a Git split-index companion filename (`sharedindex.<40-or-64-lowercase-hex>`).
fn is_valid_shared_index_name(name: &str) -> bool {
    let Some(hex) = name.strip_prefix("sharedindex.") else {
        return false;
    };
    matches!(hex.len(), 40 | 64) && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Discover the containing Git repository root for `dir`, walking upward within the deepest
/// matching allowed root (if `roots` is given) and never climbing into or above protected
/// Steve/Node directories. Refuses any symlinked `.git` encountered along the search path.
pub(crate) fn discover_git_root_within(
    dir: &Path,
    roots: Option<&[Root]>,
    homes: Option<(&Path, &Path)>,
) -> ApiResult<Option<PathBuf>> {
    let start = dir
        .canonicalize()
        .map_err(|e| Error::new(Code::Invalid, format!("workspace unavailable: {e}")))?;
    let (steve, node) = match homes {
        Some((s, n)) => (Some(s), Some(n)),
        None => (None, None),
    };
    let steve_canon = steve.map(steve_confine::canonical_path);
    let node_canon = node.map(steve_confine::canonical_path);
    let ceiling = roots.and_then(|rs| {
        rs.iter()
            .filter_map(|r| r.path.canonicalize().ok())
            .filter(|rc| start.starts_with(rc))
            .max_by_key(|rc| rc.components().count())
    });

    let stop_after_start = roots.is_some()
        && ceiling.is_none()
        && steve_canon.as_deref().is_none_or(|s| !start.starts_with(s));

    for cur in start.ancestors() {
        if steve_confine::is_protected_path(cur, steve, node) {
            return Err(Error::new(
                Code::Forbidden,
                "git discovery cannot enter a protected node directory",
            ));
        }
        let dot_git = cur.join(".git");
        match std::fs::symlink_metadata(&dot_git) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Error::new(
                    Code::Forbidden,
                    "symlinked .git directory is forbidden",
                ));
            }
            Ok(meta) if meta.is_dir() || meta.is_file() => {
                return Ok(Some(cur.to_path_buf()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(Error::new(
                    Code::Internal,
                    format!("cannot inspect .git: {e}"),
                ));
            }
        }
        if stop_after_start
            || ceiling.as_deref() == Some(cur)
            || steve_canon.as_deref() == Some(cur)
            || node_canon.as_deref() == Some(cur)
            || cur == Path::new("/")
        {
            break;
        }
    }
    Ok(None)
}

/// Checks whether a linked worktree has a `.git/worktrees/<id>/locked` marker without invoking
/// untrusted Git configuration.
pub(crate) fn is_worktree_locked(worktree: &Path) -> bool {
    let dot_git = worktree.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&dot_git) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok(bytes) = read_regular_file_capped(&dot_git, MAX_AUDIT_GIT_CONFIG_BYTES) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    let Some(raw) = text
        .lines()
        .next()
        .and_then(|l| l.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let gitdir = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        worktree.join(raw)
    };
    std::fs::symlink_metadata(gitdir.join("locked")).is_ok()
}

/// Safely resolve `(real_gitdir, common_dir)` for a linked worktree `.git` pointer file without
/// following symlinked `.git`, `gitdir`, or `commondir` targets.
fn parse_linked_gitdir(work_tree: &Path) -> Result<(PathBuf, PathBuf), Error> {
    let dot_git = work_tree.join(".git");
    let bytes = read_regular_file_capped(&dot_git, MAX_AUDIT_GIT_CONFIG_BYTES)
        .map_err(|e| Error::new(Code::Forbidden, e))?;
    let text = String::from_utf8_lossy(&bytes);
    let raw = text
        .lines()
        .next()
        .and_then(|l| l.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::new(Code::Invalid, "invalid .git pointer"))?;
    let gitdir_raw = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        work_tree.join(raw)
    };
    let gitdir_meta = std::fs::symlink_metadata(&gitdir_raw)
        .map_err(|_| Error::new(Code::Invalid, "gitdir unavailable"))?;
    if gitdir_meta.file_type().is_symlink() || !gitdir_meta.is_dir() {
        return Err(Error::new(
            Code::Forbidden,
            "symlinked or non-directory gitdir is forbidden",
        ));
    }
    let real_gitdir = gitdir_raw
        .canonicalize()
        .map_err(|e| Error::new(Code::Invalid, format!("gitdir unavailable: {e}")))?;
    let commondir_path = real_gitdir.join("commondir");
    let common_dir = match std::fs::symlink_metadata(&commondir_path) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(Error::new(
                Code::Forbidden,
                "symlinked commondir is forbidden",
            ));
        }
        Ok(m) if m.is_file() => {
            let cbytes = read_regular_file_capped(&commondir_path, MAX_AUDIT_GIT_CONFIG_BYTES)
                .map_err(|e| Error::new(Code::Forbidden, e))?;
            let rel = String::from_utf8_lossy(&cbytes).trim().to_owned();
            let raw_common = if Path::new(&rel).is_absolute() {
                PathBuf::from(rel)
            } else {
                real_gitdir.join(rel)
            };
            raw_common
                .canonicalize()
                .map_err(|e| Error::new(Code::Invalid, format!("commondir unavailable: {e}")))?
        }
        _ => real_gitdir.clone(),
    };
    Ok((real_gitdir, common_dir))
}

/// Result of verifying and removing an untrusted linked worktree directory.
pub(crate) enum LinkedWorktreeRemoval {
    Absent,
    Removed,
    Dirty(String),
    Failed(String),
}

/// Inspects cleanliness inside [`AuditedShadowGitDir`] + read-only OS sandbox, validates that
/// `worktree` is genuinely a non-symlink linked worktree belonging to `repo` (and never the main
/// checkout or any protected path), removes `worktree` directly without mounting it inside
/// Bubblewrap (preventing Linux `EBUSY`/`EROFS` on `rmdir`), and runs `prune(repo_common)`.
pub(crate) fn verify_and_remove_linked_worktree(
    repo: &Path,
    worktree: &Path,
    ctx: HostGitContext<'_>,
    prune: impl FnOnce(PathBuf) -> Result<(), String>,
) -> LinkedWorktreeRemoval {
    match std::fs::symlink_metadata(worktree) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return LinkedWorktreeRemoval::Absent;
        }
        Err(e) => return LinkedWorktreeRemoval::Failed(e.to_string()),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return LinkedWorktreeRemoval::Failed("worktree path is not a real directory".into());
        }
        Ok(_) => {}
    }
    if is_worktree_locked(worktree) {
        return LinkedWorktreeRemoval::Failed("worktree is locked".into());
    }
    match untrusted_dirty_check_mode(worktree, false, ctx.confine, ctx.homes, ctx.user_home) {
        Ok(true) => {
            return LinkedWorktreeRemoval::Dirty("worktree has modified or untracked files".into());
        }
        Err(err) => return LinkedWorktreeRemoval::Failed(err.to_string()),
        Ok(false) => {}
    }
    let Ok(repo_canon) = repo.canonicalize() else {
        return LinkedWorktreeRemoval::Failed("repository directory unavailable".into());
    };
    let Ok(wt_canon) = worktree.canonicalize() else {
        return LinkedWorktreeRemoval::Failed("worktree directory unavailable".into());
    };
    if wt_canon == repo_canon {
        return LinkedWorktreeRemoval::Failed("cannot remove main repository worktree".into());
    }
    let Some(repo_common) = common_git_dir(repo) else {
        return LinkedWorktreeRemoval::Failed("repository git directory unavailable".into());
    };
    let (steve, node) = match ctx.homes {
        Some((s, n)) => (Some(s), Some(n)),
        None => (None, None),
    };
    if steve_confine::is_protected_path(&repo_common, steve, node)
        || steve_confine::is_protected_path(&wt_canon, steve, node)
    {
        return LinkedWorktreeRemoval::Failed(
            "worktree or repository points into a protected node directory".into(),
        );
    }
    let dot_git = wt_canon.join(".git");
    match std::fs::symlink_metadata(&dot_git) {
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => {}
        _ => {
            return LinkedWorktreeRemoval::Failed(
                "worktree .git must be a regular gitdir pointer file".into(),
            );
        }
    }
    let (real_gitdir, wt_common) = match parse_linked_gitdir(&wt_canon) {
        Ok(pair) => pair,
        Err(err) => return LinkedWorktreeRemoval::Failed(err.to_string()),
    };
    if steve_confine::is_protected_path(&real_gitdir, steve, node)
        || steve_confine::is_protected_path(&wt_common, steve, node)
    {
        return LinkedWorktreeRemoval::Failed(
            "git metadata points into a protected node directory".into(),
        );
    }
    if wt_common != repo_common
        || real_gitdir.parent() != Some(repo_common.join("worktrees").as_path())
    {
        return LinkedWorktreeRemoval::Failed("path is not a linked worktree of repository".into());
    }
    if let Err(err) = std::fs::remove_dir_all(&wt_canon) {
        return LinkedWorktreeRemoval::Failed(err.to_string());
    }
    match prune(repo_common) {
        Ok(()) => LinkedWorktreeRemoval::Removed,
        Err(err) => LinkedWorktreeRemoval::Failed(err),
    }
}

/// Temporary self-contained `GIT_DIR` stored under protected `<node_home>/staging/` (when a Node
/// home is attached) and populated solely with an audited config and read-only links to verified
/// non-symlink Git metadata (`objects`, `refs`, `packed-refs`, `HEAD`, `index`, companion
/// `sharedindex.<hash>`), omitting `commondir`, `hooks/`, `info/attributes`, and the untrusted
/// repository `config`.
pub(crate) struct AuditedShadowGitDir {
    _tmp: tempfile::TempDir,
    pub(crate) shadow_dir: PathBuf,
    pub(crate) work_tree: PathBuf,
    pub(crate) real_gitdir: PathBuf,
    pub(crate) common_dir: PathBuf,
}

impl AuditedShadowGitDir {
    pub(crate) fn build_for_repo(
        dir: &Path,
        homes: Option<(&Path, &Path)>,
        require_standalone: bool,
    ) -> std::result::Result<Self, Error> {
        let work_tree = dir
            .canonicalize()
            .map_err(|e| Error::new(Code::Invalid, format!("workspace unavailable: {e}")))?;
        let dot_git = work_tree.join(".git");
        let dot_meta = std::fs::symlink_metadata(&dot_git)
            .map_err(|_| Error::new(Code::Invalid, "not a git repository"))?;
        if dot_meta.file_type().is_symlink() {
            return Err(Error::new(
                Code::Forbidden,
                "symlinked .git directory is forbidden",
            ));
        }
        let (real_gitdir, common_dir) = if dot_meta.is_dir() {
            (dot_git.clone(), dot_git)
        } else if dot_meta.is_file() {
            if require_standalone {
                return Err(Error::new(
                    Code::Invalid,
                    "expected a standalone git repository",
                ));
            }
            parse_linked_gitdir(&work_tree)?
        } else {
            return Err(Error::new(Code::Invalid, "invalid .git entry"));
        };

        let (steve, node) = match homes {
            Some((s, n)) => (Some(s), Some(n)),
            None => (None, None),
        };
        if steve_confine::is_protected_path(&real_gitdir, steve, node)
            || steve_confine::is_protected_path(&common_dir, steve, node)
        {
            return Err(Error::new(
                Code::Forbidden,
                "git metadata points into a protected node directory",
            ));
        }

        let config_bytes = match std::fs::symlink_metadata(common_dir.join("config")) {
            Ok(_) => {
                read_regular_file_capped(&common_dir.join("config"), MAX_AUDIT_GIT_CONFIG_BYTES)
                    .map_err(|e| Error::new(Code::Forbidden, e))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                return Err(Error::new(
                    Code::Invalid,
                    format!("unreadable git config: {e}"),
                ));
            }
        };
        let safe_config = build_audited_git_config(&String::from_utf8_lossy(&config_bytes));
        let head_bytes =
            read_regular_file_capped(&real_gitdir.join("HEAD"), MAX_AUDIT_GIT_CONFIG_BYTES)
                .map_err(|e| Error::new(Code::Forbidden, e))?;

        // Store the audited shadow dir inside `NODE_PROTECTED` `<node_home>/staging/` whenever a
        // Node home is attached so same-UID sandboxed sessions (which can write `/tmp`) can never
        // race or replace `shadow_dir/config`.
        let tmp = if let Some(node_home) = node {
            let staging_root = ensure_protected_node_subdir(node_home, NODE_STAGING_DIR)?;
            tempfile::Builder::new()
                .prefix(".steve-git-audit-")
                .tempdir_in(&staging_root)
                .map_err(|e| Error::new(Code::Internal, format!("create shadow git dir: {e}")))?
        } else {
            tempfile::Builder::new()
                .prefix(".steve-git-audit-")
                .tempdir()
                .map_err(|e| Error::new(Code::Internal, format!("create shadow git dir: {e}")))?
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700));
        }
        let shadow_dir = tmp
            .path()
            .canonicalize()
            .unwrap_or_else(|_| tmp.path().to_path_buf());
        std::fs::write(shadow_dir.join("config"), safe_config)
            .map_err(|e| Error::new(Code::Internal, format!("write shadow config: {e}")))?;
        std::fs::write(shadow_dir.join("HEAD"), head_bytes)
            .map_err(|e| Error::new(Code::Internal, format!("write shadow HEAD: {e}")))?;

        let link_dir = |src: &Path, dst: &Path| -> std::result::Result<(), Error> {
            let meta = std::fs::symlink_metadata(src).map_err(|e| {
                Error::new(Code::Invalid, format!("missing {}: {e}", src.display()))
            })?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Error::new(
                    Code::Forbidden,
                    format!("{} must be a real directory", src.display()),
                ));
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(src, dst)
                .map_err(|e| Error::new(Code::Internal, format!("link {}: {e}", dst.display())))?;
            Ok(())
        };
        let link_optional_file = |src: &Path, dst: &Path| -> std::result::Result<(), Error> {
            match std::fs::symlink_metadata(src) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(Error::new(
                            Code::Forbidden,
                            format!("{} must be a regular file", src.display()),
                        ));
                    }
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(src, dst).map_err(|e| {
                        Error::new(Code::Internal, format!("link {}: {e}", dst.display()))
                    })?;
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(Error::new(
                    Code::Invalid,
                    format!("stat {}: {e}", src.display()),
                )),
            }
        };

        let link_optional_dir = |src: &Path, dst: &Path| -> std::result::Result<(), Error> {
            match std::fs::symlink_metadata(src) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(Error::new(
                            Code::Forbidden,
                            format!("{} must be a real directory", src.display()),
                        ));
                    }
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(src, dst).map_err(|e| {
                        Error::new(Code::Internal, format!("link {}: {e}", dst.display()))
                    })?;
                    Ok(())
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(Error::new(
                    Code::Invalid,
                    format!("stat {}: {e}", src.display()),
                )),
            }
        };

        link_dir(&common_dir.join("objects"), &shadow_dir.join("objects"))?;
        link_dir(&common_dir.join("refs"), &shadow_dir.join("refs"))?;
        link_optional_dir(&common_dir.join("logs"), &shadow_dir.join("logs"))?;
        link_optional_file(&real_gitdir.join("index"), &shadow_dir.join("index"))?;
        // Support Git split-index checkouts: link validated `sharedindex.<hash>` regular files
        // alongside `index` (refusing symlinks or unexpected filenames).
        if let Ok(entries) = std::fs::read_dir(&real_gitdir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if is_valid_shared_index_name(&name_str) {
                    link_optional_file(&entry.path(), &shadow_dir.join(&name))?;
                }
            }
        }
        link_optional_file(
            &common_dir.join("packed-refs"),
            &shadow_dir.join("packed-refs"),
        )?;
        link_optional_file(&common_dir.join("shallow"), &shadow_dir.join("shallow"))?;

        // Copy `info/exclude` if present as a regular file; NEVER copy `info/attributes` or `hooks/`.
        let exclude_src = common_dir.join("info/exclude");
        if let Ok(meta) = std::fs::symlink_metadata(&exclude_src)
            && !meta.file_type().is_symlink()
            && meta.is_file()
            && let Ok(bytes) = read_regular_file_capped(&exclude_src, MAX_AUDIT_GIT_CONFIG_BYTES)
        {
            let info_dir = shadow_dir.join("info");
            std::fs::create_dir_all(&info_dir)
                .map_err(|e| Error::new(Code::Internal, format!("create shadow info dir: {e}")))?;
            std::fs::write(info_dir.join("exclude"), bytes)
                .map_err(|e| Error::new(Code::Internal, format!("write shadow exclude: {e}")))?;
        }

        Ok(Self {
            _tmp: tmp,
            shadow_dir,
            work_tree,
            real_gitdir,
            common_dir,
        })
    }

    /// Readable paths excluding `shadow_dir` itself (which is passed separately as
    /// `shadow_git_dir` to `steve-confine` so it opens narrowly after control-plane masks).
    pub(crate) fn readable_paths(&self) -> Vec<PathBuf> {
        vec![
            self.work_tree.clone(),
            self.real_gitdir.clone(),
            self.common_dir.clone(),
        ]
    }
}

/// Shared host-side Git confinement context passed from `LocalNode` to `housekeeping` and probes.
#[derive(Clone, Copy, Default)]
pub(crate) struct HostGitContext<'a> {
    pub confine: Option<&'a steve_confine::Confine>,
    pub homes: Option<(&'a Path, &'a Path)>,
    pub user_home: Option<&'a Path>,
    pub roots: Option<&'a [Root]>,
}

fn record_host_git_metrics(op: &'static str, outcome: &'static str, started: std::time::Instant) {
    metrics::counter!("steve_node_host_git_total", "op" => op, "outcome" => outcome).increment(1);
    metrics::histogram!("steve_node_host_git_seconds", "op" => op)
        .record(started.elapsed().as_secs_f64());
}

/// Run a fixed read-only Git probe against an Agent-writable working tree using both:
/// 1. [`AuditedShadowGitDir`] (inside `<node_home>/staging/`, strict allowlisted config, no
///    untrusted `.git/config`, no `info/attributes`, no `hooks/`, symlinked `.git` refused), and
/// 2. [`steve_confine::Confine::wrap_readonly_host_git`] (read-only, no-network OS sandbox hiding
///    Steve/Node control planes and sensitive user-home directories, exposing only this probe's
///    shadow directory read-only).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_untrusted_readonly_git_raw(
    op: &'static str,
    dir: &Path,
    git_args: &[&str],
    require_standalone: bool,
    stdin: steve_runtime::process::BoundedStdin<'_>,
    ctx: HostGitContext<'_>,
    timeout: std::time::Duration,
    max_output_bytes: usize,
) -> ApiResult<std::process::Output> {
    let started = std::time::Instant::now();
    let repo_root = if require_standalone {
        dir.to_path_buf()
    } else {
        match discover_git_root_within(dir, ctx.roots, ctx.homes) {
            Ok(Some(r)) => r,
            Ok(None) => {
                record_host_git_metrics(op, "rejected", started);
                return Err(Error::new(Code::Invalid, "not a git repository"));
            }
            Err(e) => {
                record_host_git_metrics(op, "rejected", started);
                return Err(e);
            }
        }
    };
    let shadow =
        match AuditedShadowGitDir::build_for_repo(&repo_root, ctx.homes, require_standalone) {
            Ok(s) => s,
            Err(e) => {
                record_host_git_metrics(op, "rejected", started);
                return Err(e);
            }
        };
    let mut full_args: Vec<std::ffi::OsString> = LOCAL_ISOLATED_SAFE_CONFIG
        .iter()
        .chain(git_args.iter())
        .map(std::ffi::OsString::from)
        .collect();
    let readable = shadow.readable_paths();
    let path_env = std::env::var_os("PATH");
    let git_bin = steve_runtime::process::resolve_program(
        std::ffi::OsStr::new("git"),
        path_env.as_deref(),
        None,
    )
    .map_err(|e| {
        record_host_git_metrics(op, "error", started);
        Error::new(Code::Internal, format!("{op}: {e}"))
    })?;
    let (program, wrapped_args) = match ctx.confine {
        Some(c) => c.wrap_readonly_host_git(
            git_bin,
            std::mem::take(&mut full_args),
            &readable,
            Some(&shadow.shadow_dir),
            Some(&shadow.work_tree),
            ctx.user_home,
        ),
        None => steve_confine::wrap_readonly_host_git_standalone(
            git_bin,
            std::mem::take(&mut full_args),
            &readable,
            Some(&shadow.shadow_dir),
            Some(&shadow.work_tree),
            ctx.user_home,
        ),
    };
    let program =
        steve_runtime::process::resolve_program(program.as_os_str(), path_env.as_deref(), None)
            .map_err(|e| {
                record_host_git_metrics(op, "error", started);
                Error::new(Code::Internal, format!("{op}: {e}"))
            })?;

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

    let out = match steve_runtime::process::run_bounded(
        &mut cmd,
        op,
        steve_runtime::process::BoundedOptions {
            stdin,
            max_output_bytes,
            ..steve_runtime::process::BoundedOptions::capture(op, timeout)
        },
    ) {
        Ok(o) => o,
        Err(e) => {
            record_host_git_metrics(op, "error", started);
            return Err(Error::new(Code::Internal, format!("{op}: {e}")));
        }
    };
    record_host_git_metrics(
        op,
        if out.status.success() { "ok" } else { "error" },
        started,
    );
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn run_untrusted_readonly_git(
    op: &'static str,
    dir: &Path,
    git_args: &[&str],
    require_standalone: bool,
    confine: Option<&steve_confine::Confine>,
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
    roots: Option<&[Root]>,
    timeout: std::time::Duration,
    max_output_bytes: usize,
) -> ApiResult<Vec<u8>> {
    let out = run_untrusted_readonly_git_raw(
        op,
        dir,
        git_args,
        require_standalone,
        steve_runtime::process::BoundedStdin::Null,
        HostGitContext {
            confine,
            homes,
            user_home,
            roots,
        },
        timeout,
        max_output_bytes,
    )?;
    if !out.status.success() {
        return Err(Error::new(Code::Invalid, format!("{op} failed")));
    }
    Ok(out.stdout)
}

/// Safely check whether an untrusted Git checkout (standalone or linked worktree when
/// `require_standalone == false`) has uncommitted or untracked changes (`git status --porcelain
/// --ignore-submodules=all`), isolating repository config inside an audited shadow `GIT_DIR` +
/// read-only no-network OS sandbox.
pub(crate) fn untrusted_dirty_check_mode(
    dir: &Path,
    require_standalone: bool,
    confine: Option<&steve_confine::Confine>,
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
) -> ApiResult<bool> {
    let stdout = run_untrusted_readonly_git(
        "untrusted_dirty_check",
        dir,
        &["status", "--porcelain", "--ignore-submodules=all"],
        require_standalone,
        confine,
        homes,
        user_home,
        None,
        UNTRUSTED_DIRTY_TIMEOUT,
        UNTRUSTED_DIRTY_OUTPUT_CAP,
    )?;
    Ok(!stdout.iter().all(u8::is_ascii_whitespace))
}

/// Safely check whether an untrusted standalone Git checkout at `dir` has uncommitted or untracked
/// changes (`git status --porcelain --ignore-submodules=all`), refusing symlinked `.git` and
/// isolating repository config inside an audited shadow `GIT_DIR` + read-only no-network OS
/// sandbox (gate8-B1).
pub fn untrusted_dirty_check(
    dir: &Path,
    confine: Option<&steve_confine::Confine>,
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
) -> ApiResult<bool> {
    untrusted_dirty_check_mode(dir, true, confine, homes, user_home)
}

/// Safely read `HEAD` (`git rev-parse HEAD`) for an untrusted workspace directory (including
/// repository subdirectories within allowed `roots`) using [`AuditedShadowGitDir`] + read-only
/// no-network OS sandbox. Returns `Ok(None)` when no repository exists within bounds; refuses
/// symlinked `.git` with `Forbidden`.
#[allow(clippy::too_many_arguments)]
pub fn untrusted_head_of_within(
    dir: &Path,
    roots: Option<&[Root]>,
    confine: Option<&steve_confine::Confine>,
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
    timeout: std::time::Duration,
    max_output_bytes: usize,
) -> ApiResult<Option<String>> {
    let Some(repo_root) = discover_git_root_within(dir, roots, homes)? else {
        return Ok(None);
    };
    let stdout = run_untrusted_readonly_git(
        "head_probe",
        &repo_root,
        &["rev-parse", "HEAD"],
        false,
        confine,
        homes,
        user_home,
        roots,
        timeout,
        max_output_bytes,
    )?;
    let head = String::from_utf8_lossy(&stdout).trim().to_string();
    if head.is_empty() {
        return Err(Error::new(Code::Internal, "cannot read HEAD"));
    }
    Ok(Some(head))
}

/// Convenience wrapper for [`untrusted_head_of_within`] without explicit root bounds.
pub fn untrusted_head_of(
    dir: &Path,
    confine: Option<&steve_confine::Confine>,
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
    timeout: std::time::Duration,
    max_output_bytes: usize,
) -> ApiResult<Option<String>> {
    untrusted_head_of_within(
        dir,
        None,
        confine,
        homes,
        user_home,
        timeout,
        max_output_bytes,
    )
}

/// Lightweight, deterministic fingerprint of the workspace's current state (HEAD, tracked/untracked
/// changes, and dirty file metadata in git repos; bounded directory stat walk otherwise).
/// Returns `None` if the workspace cannot be probed within its timeout or output cap.
#[cfg(test)]
pub(crate) fn fingerprint(dir: &Path) -> Option<Revision> {
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    fingerprint_in(dir, None, None, user_home.as_deref())
}

/// [`fingerprint`] using the Node's active [`steve_confine::Confine`] handle and homes so host-side
/// `git status` on Agent-writable directories never parses untrusted `.git/config` or escapes the
/// read-only no-network sandbox (gate8 follow-up #1).
pub fn fingerprint_in(
    dir: &Path,
    confine: Option<&steve_confine::Confine>,
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
) -> Option<Revision> {
    match std::fs::symlink_metadata(dir.join(".git")) {
        Ok(meta) if !meta.file_type().is_symlink() && (meta.is_dir() || meta.is_file()) => {
            git_fingerprint(dir, confine, homes, user_home)
        }
        _ => dir_fingerprint(dir),
    }
}

fn git_fingerprint(
    dir: &Path,
    confine: Option<&steve_confine::Confine>,
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
) -> Option<Revision> {
    let output = run_untrusted_readonly_git(
        "workspace_fingerprint",
        dir,
        &[
            "status",
            "--porcelain=v2",
            "--branch",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=all",
        ],
        false,
        confine,
        homes,
        user_home,
        None,
        WORKSPACE_PROBE_TIMEOUT,
        WORKSPACE_PROBE_OUTPUT_CAP,
    )
    .ok()?;

    let mut hasher = sha2::Sha256::new();
    hasher.update(b"git-v2\0");
    hasher.update(&output);
    let mut stat_count = 0usize;
    let mut records = output.split(|b| *b == 0);
    while let Some(raw) = records.next() {
        if raw.is_empty() {
            continue;
        }
        let Ok(entry) = std::str::from_utf8(raw) else {
            continue;
        };
        let path = if entry.starts_with("1 ") {
            entry.splitn(9, ' ').nth(8)
        } else if entry.starts_with("2 ") {
            let _orig = records.next();
            entry.splitn(10, ' ').nth(9)
        } else if entry.starts_with("u ") {
            entry.splitn(11, ' ').nth(10)
        } else if let Some(p) = entry.strip_prefix("? ") {
            Some(p)
        } else {
            None
        };
        if let Some(rel) = path {
            stat_count += 1;
            if stat_count > WORKSPACE_STAT_PATHS_MAX {
                break;
            }
            hasher.update(b"\0stat\0");
            hasher.update(rel.as_bytes());
            update_meta_hash(&mut hasher, &dir.join(rel));
        }
    }
    let hex = hex::encode(hasher.finalize());
    Revision::new(format!("ws_{}", &hex[..32])).ok()
}

fn dir_fingerprint(dir: &Path) -> Option<Revision> {
    let mut entries = Vec::new();
    collect_dir_entries(dir, Path::new(""), 0, &mut entries);
    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"dir-v1\0");
    for (rel, tag, len, mtime) in entries {
        hasher.update(rel.as_bytes());
        hasher.update([0, tag]);
        hasher.update(len.to_le_bytes());
        hasher.update(mtime.to_le_bytes());
    }
    let hex = hex::encode(hasher.finalize());
    Revision::new(format!("ws_{}", &hex[..32])).ok()
}

fn collect_dir_entries(
    base: &Path,
    rel: &Path,
    depth: usize,
    out: &mut Vec<(String, u8, u64, u128)>,
) {
    if depth > WORKSPACE_WALK_DEPTH_MAX || out.len() >= WORKSPACE_WALK_ENTRIES_MAX {
        return;
    }
    let Ok(rd) = std::fs::read_dir(base.join(rel)) else {
        return;
    };
    let mut names: Vec<std::ffi::OsString> = rd.flatten().map(|e| e.file_name()).collect();
    names.sort_unstable();
    for name in names {
        if out.len() >= WORKSPACE_WALK_ENTRIES_MAX {
            break;
        }
        let s = name.to_string_lossy();
        if s == ".git" || WALK_SKIPPED_DIRS.iter().any(|d| *d == s.as_ref()) {
            continue;
        }
        let child_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        let full = base.join(&child_rel);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        let tag = if meta.is_dir() {
            1
        } else if meta.file_type().is_symlink() {
            2
        } else {
            0
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        out.push((
            child_rel.to_string_lossy().into_owned(),
            tag,
            meta.len(),
            mtime,
        ));
        if meta.is_dir() && !meta.file_type().is_symlink() {
            collect_dir_entries(base, &child_rel, depth + 1, out);
        }
    }
}

fn update_meta_hash(hasher: &mut sha2::Sha256, path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            hasher.update([1u8]);
            hasher.update(meta.len().to_le_bytes());
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            hasher.update(mtime.to_le_bytes());
        }
        Err(_) => hasher.update([0u8]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git_ok(dir, &["init", "-b", "main"]);
        git_ok(dir, &["config", "user.email", "test@example.com"]);
        git_ok(dir, &["config", "user.name", "Test"]);
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        git_ok(dir, &["add", "README.md"]);
        git_ok(dir, &["commit", "-m", "init"]);
    }

    #[test]
    fn resolve_returns_directory_missing_reason_when_path_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let root = Root {
            id: RootId::new("r1").unwrap(),
            display: "r1".into(),
            path: dir.path().to_path_buf(),
            access: RootAccess::ReadWrite,
        };
        let err = resolve(
            &[root],
            &RootPath {
                root: RootId::new("r1").unwrap(),
                rel: RelPath::new("no-such-folder").unwrap(),
            },
            true,
        )
        .unwrap_err();
        assert!(
            err.reason
                .as_ref()
                .is_some_and(|r| r.is(NodeReason::DirectoryMissing)),
            "expected DirectoryMissing reason, got: {err:?}"
        );
        assert!(err.safe_detail.contains("no-such-folder"));
    }

    #[test]
    fn occupied_worktree_branch_is_namespaced_and_unicode_worktree_reuses_its_own_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let first_parent = tmp.path().join("安装一");
        let second_parent = tmp.path().join("安装二");
        std::fs::create_dir_all(&first_parent).unwrap();
        std::fs::create_dir_all(&second_parent).unwrap();

        let node_cfg = crate::NodeConfig {
            ceiling: crate::PolicyCeiling::unlimited(),
            node: NodeId::new("n1").unwrap(),
            home: tmp.path().join("node-home"),
            acp: steve_acp::AcpConfig {
                declared: Default::default(),
                adapters: Default::default(),
                node: "node".into(),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: tmp.path().join("steve"),
                codex_home: tmp.path().join("codex"),
                user_home: tmp.path().to_path_buf(),
                version: "0.0.0".into(),
            },
            roots: vec![],
            capacity: Capacity {
                sessions: Capacity::SESSIONS_DEFAULT,
                jobs: 0,
                execs: 4,
            },
            storage: crate::Storage::default(),
        };
        let node = crate::LocalNode::open(node_cfg).unwrap();
        let commands = Commands {
            inner: node.0.clone(),
            op: OperationId::new("op_wt_test").unwrap(),
        };

        let first_wt = first_parent.join("ST-1");
        let first_branch =
            add_worktree(&commands, &repo, &first_wt, "steve/st-1", Some("main")).unwrap();
        assert_eq!(first_branch, "steve/st-1");

        // Re-running on the same Unicode worktree directory preserves `steve/st-1`.
        let reused = add_worktree(&commands, &repo, &first_wt, "steve/st-1", Some("main")).unwrap();
        assert_eq!(reused, "steve/st-1");

        // A second installation's worktree requesting the same branch gets a namespaced branch
        // instead of failing or stealing the first installation's branch.
        let second_wt = second_parent.join("ST-1");
        let second_branch =
            add_worktree(&commands, &repo, &second_wt, "steve/st-1", Some("main")).unwrap();
        assert_ne!(second_branch, "steve/st-1");
        assert!(
            second_branch.starts_with("steve/") && second_branch.ends_with("-st-1"),
            "unexpected namespaced branch: {second_branch}"
        );
    }

    #[test]
    fn workspace_fingerprint_detects_git_and_non_git_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("scratch");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("a.txt"), "hello").unwrap();
        let f0 = fingerprint(&plain).expect("non-git fingerprint");
        assert_eq!(fingerprint(&plain), Some(f0.clone()));
        std::fs::write(plain.join("a.txt"), "hello world").unwrap();
        let f1 = fingerprint(&plain).expect("non-git fingerprint after edit");
        assert_ne!(f0, f1);

        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        std::fs::write(repo.join("src.rs"), "fn main() {}\n").unwrap();
        run_git(&["add", "src.rs"]);
        run_git(&["commit", "-q", "-m", "init"]);
        let g0 = fingerprint(&repo).expect("clean git fingerprint");
        assert_eq!(fingerprint(&repo), Some(g0.clone()));

        // Untracked file changes fingerprint
        std::fs::write(repo.join("note.md"), "draft 1\n").unwrap();
        let g1 = fingerprint(&repo).expect("untracked file fingerprint");
        assert_ne!(g0, g1);

        // Editing an already-dirty tracked file (same porcelain status) changes fingerprint
        std::fs::write(repo.join("src.rs"), "fn main() { println!(\"1\"); }\n").unwrap();
        let g2 = fingerprint(&repo).expect("dirty tracked fingerprint");
        assert_ne!(g1, g2);
        std::fs::write(repo.join("src.rs"), "fn main() { println!(\"12345\"); }\n").unwrap();
        let g3 = fingerprint(&repo).expect("re-edited tracked fingerprint");
        assert_ne!(g2, g3);

        // Committing changes HEAD -> new fingerprint
        run_git(&["add", "src.rs"]);
        run_git(&["commit", "-q", "-m", "update"]);
        let g4 = fingerprint(&repo).expect("post-commit fingerprint");
        assert_ne!(g3, g4);
    }

    #[test]
    fn git_touches_worktrees_matches_branch_and_non_list_worktree_subcommands() {
        for locked in [
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "steve/st-1",
                "/tmp/wt",
                "main",
            ][..],
            &["worktree", "remove", "--force", "/tmp/wt"],
            &["worktree", "prune"],
            &["worktree", "move", "/tmp/wt", "/tmp/wt2"],
            &["worktree", "repair"],
            &["worktree", "lock", "/tmp/wt"],
            &["worktree", "unlock", "/tmp/wt"],
            &[
                "-c",
                "protocol.version=2",
                "worktree",
                "add",
                "/tmp/wt",
                "main",
            ],
            &[
                "-C",
                "/tmp/repo",
                "-c",
                "gc.auto=0",
                "worktree",
                "add",
                "/tmp/wt",
            ],
            &["branch", "-d", "steve/st-1"],
            &["-C", "/tmp/repo", "branch", "-D", "steve/st-1"],
        ] {
            assert!(
                git_touches_worktrees(locked),
                "expected locked for {locked:?}"
            );
        }
        for unlocked in [
            &["worktree", "list"][..],
            &["worktree", "list", "--porcelain"],
            &["-C", "/tmp/repo", "worktree", "list"],
            &["fetch", "origin"],
            &["push", "origin", "HEAD"],
            &["rebase", "main"],
            &["commit", "-m", "worktree"],
            &["clone", "https://example.com/r.git", "/tmp/r"],
            &["-c"],
            &[],
        ] {
            assert!(
                !git_touches_worktrees(unlocked),
                "expected unlocked for {unlocked:?}"
            );
        }
    }
}
