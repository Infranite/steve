//! Working directories on this machine. Paths never leave the Node: the Hub names a root (a logical
//! id the Node allows) and a relative path, and gets back a workspace reference and a display text.

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::Digest as _;
use steve_node_api::*;

/// A directory the Node lets the Hub use, by logical id.
pub use steve_node_api::HostRoot as Root;
pub(crate) use steve_node_api::REVIEW_WORKTREES_SUBDIR;

pub(crate) fn repo_hash(repo: &Path) -> String {
    let real = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let h = hex::encode(sha2::Sha256::digest(real.to_string_lossy().as_bytes()));
    h[..16].to_string()
}

pub(crate) fn review_checkout_dir(worktrees_root: &Path, repo: &Path) -> PathBuf {
    worktrees_root
        .join(REVIEW_WORKTREES_SUBDIR)
        .join(repo_hash(repo))
        .join("checkout")
}

/// Returns the shared build directory sibling (`<worktrees>/.review/<bucket>/build`) only when
/// `checkout` is a real (non-symlink) shared review working copy inside one of `worktrees_roots`'s
/// `.review` directories.
pub(crate) fn review_build_dir(checkout: &Path, worktrees_roots: &[PathBuf]) -> Option<PathBuf> {
    if checkout.file_name().and_then(|n| n.to_str()) != Some("checkout") {
        return None;
    }
    if std::fs::symlink_metadata(checkout).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    let bucket = checkout.parent()?;
    if std::fs::symlink_metadata(bucket).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    let review_root = bucket.parent()?;
    if review_root.file_name().and_then(|n| n.to_str()) != Some(REVIEW_WORKTREES_SUBDIR) {
        return None;
    }
    if std::fs::symlink_metadata(review_root).is_ok_and(|m| m.file_type().is_symlink()) {
        return None;
    }
    let review_canon = review_root.canonicalize().ok();
    let under_known_root = worktrees_roots.iter().any(|root| {
        let expected = root.join(REVIEW_WORKTREES_SUBDIR);
        if review_root == expected {
            return true;
        }
        if let (Some(actual), Ok(exp_canon)) = (review_canon.as_ref(), expected.canonicalize()) {
            return actual == &exp_canon;
        }
        false
    });
    under_known_root.then(|| bucket.join("build"))
}

/// Where a review checkout directory goes under `at`: allows missing intermediate directories
/// (such as `.review/<bucket>/`) to be validated and created safely inside `at.root`.
pub(crate) fn target_with_parents(roots: &[Root], at: &RootPath) -> ApiResult<PathBuf> {
    let root_path = RootPath {
        root: at.root.clone(),
        rel: RelPath::new("").expect("empty rel path"),
    };
    let base = resolve(roots, &root_path, true)?;
    let rel = Path::new(at.rel.as_str());
    if rel
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(Error::new(Code::Invalid, "a relative path inside the root"));
    }
    let Some(name) = rel.file_name() else {
        return Err(Error::new(
            Code::Invalid,
            "a directory inside the root, not the root",
        ));
    };
    let mut cur = base.clone();
    if let Some(parent_rel) = rel.parent() {
        for comp in parent_rel.components() {
            let Component::Normal(seg) = comp else {
                continue;
            };
            cur = cur.join(seg);
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(Error::new(Code::Forbidden, "outside the root"));
                    }
                    let real = cur
                        .canonicalize()
                        .map_err(|e| Error::new(Code::Invalid, e.to_string()))?;
                    if real != cur || !real.starts_with(&base) {
                        return Err(Error::new(Code::Forbidden, "outside the root"));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::new(Code::Invalid, e.to_string())),
            }
        }
    }
    let p = cur.join(name);
    match std::fs::symlink_metadata(&p) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Error::new(Code::Forbidden, "outside the root"));
            }
            let real = p
                .canonicalize()
                .map_err(|e| Error::new(Code::Invalid, e.to_string()))?;
            if real != p || !real.starts_with(&base) {
                return Err(Error::new(Code::Forbidden, "outside the root"));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::new(Code::Invalid, e.to_string())),
    }
    Ok(p)
}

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

impl Failed {
    pub(crate) fn into_api_error(self) -> Error {
        match self {
            Failed::Forbidden(m) => Error::new(Code::Forbidden, m),
            Failed::Git(m) | Failed::Pipe(m) => Error::new(Code::Internal, m),
        }
    }
}

impl From<Failed> for String {
    fn from(failed: Failed) -> Self {
        match failed {
            Failed::Git(m) | Failed::Forbidden(m) | Failed::Pipe(m) => m,
        }
    }
}

pub(crate) fn record_host_git_security_refusal(err: &steve_confine::HostGitConfineError) -> Error {
    let reason = match err {
        steve_confine::HostGitConfineError::InvalidShadowDir => "invalid_shadow_dir",
    };
    metrics::counter!(
        "steve_security_refusals_total",
        "boundary" => "node_host_git",
        "reason" => reason,
    )
    .increment(1);
    Error::new(Code::Forbidden, err.to_string())
}

static HOST_GIT_UNCONFINED_WARNED: std::sync::Once = std::sync::Once::new();

pub(crate) fn warn_if_host_git_unconfined(
    op: &'static str,
    wrapped: &steve_confine::WrappedHostGit,
) {
    if let Some(reason) = wrapped.unconfined_reason.as_ref() {
        HOST_GIT_UNCONFINED_WARNED.call_once(|| {
            tracing::warn!(
                first_op = op,
                reason = %reason,
                "host-side git sandbox unavailable; running local host git unconfined (subsequent operations are counted by steve_node_host_git_total)"
            );
        });
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct ShadowBuildOptions {
    pub require_standalone: bool,
    pub allow_host_ssh: bool,
    pub ensure_worktrees_dir: bool,
    pub include_user_identity: bool,
}

enum GitLaunch<'a> {
    /// Read-only audited host-side Git: runs against an AuditedShadowGitDir under
    /// `<node_home>/staging/` inside `Confine::wrap_readonly_host_git` (no network, no writes).
    ReadOnlyAudited(&'a AuditedShadowGitDir),
    /// Confined audited write (`fingerprint_tree`, `worktree`, `rebase`, `config`): runs against
    /// an AuditedShadowGitDir with writes restricted strictly to the shadow dir + `writable` and
    /// no network.
    WriteAudited {
        shadow: &'a AuditedShadowGitDir,
        writable: Vec<PathBuf>,
    },
    /// Networked remote Git lookup/fetch (`ls-remote`, `fetch`) using either an empty isolated
    /// staging `GIT_DIR` or an audited shadow `GIT_DIR`, never parsing untrusted repository config.
    IsolatedRemote { git_dir: &'a Path, op: &'static str },
}

impl GitLaunch<'_> {
    fn op_name(&self) -> &'static str {
        match self {
            Self::ReadOnlyAudited(_) => "workspace_read",
            Self::WriteAudited { .. } => "workspace_write",
            Self::IsolatedRemote { op, .. } => op,
        }
    }
}

pub(crate) struct Commands {
    pub inner: std::sync::Arc<crate::Inner>,
    pub op: OperationId,
}
fn is_real_dir_no_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

fn is_real_file_no_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
}

pub(crate) fn common_git_dir(dir: &Path) -> Option<PathBuf> {
    for cur in dir.ancestors() {
        let dot = cur.join(".git");
        if let Ok(meta) = std::fs::symlink_metadata(&dot) {
            if meta.file_type().is_symlink() {
                return None;
            }
            if meta.is_dir() {
                if is_real_file_no_symlink(&dot.join("HEAD"))
                    && is_real_dir_no_symlink(&dot.join("objects"))
                {
                    return std::fs::canonicalize(&dot).ok();
                }
                return None;
            }
            if meta.is_file() {
                return steve_confine::resolve_verified_linked_worktree(cur)
                    .ok()
                    .map(|v| v.common_dir);
            }
            return None;
        }
        if is_real_file_no_symlink(&cur.join("HEAD"))
            && is_real_dir_no_symlink(&cur.join("objects"))
            && std::fs::symlink_metadata(cur.join("commondir")).is_err()
        {
            return std::fs::canonicalize(cur).ok();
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
    pub(crate) fn host_git_homes(&self) -> (&Path, &Path) {
        (&self.inner.cfg.acp.steve_home, &self.inner.cfg.home)
    }

    pub(crate) fn user_home(&self) -> Option<&Path> {
        Some(self.inner.cfg.acp.user_home.as_path())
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

    /// Trimmed UTF-8 output from [`Commands::read`] bounded by [`HOST_GIT_SMALL_OUTPUT_CAP`].
    pub(crate) fn read_text(&self, dir: &Path, args: &[&str]) -> Result<String, String> {
        match self.read(dir, args, HOST_GIT_SMALL_OUTPUT_CAP)? {
            (_, true) => Err("git output limit".into()),
            (out, false) => Ok(String::from_utf8_lossy(&out).trim().to_string()),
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
        match AuditedShadowGitDir::build_for_repo(&repo_root, homes, self.user_home()) {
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
            std::time::Instant::now(),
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
            std::time::Instant::now(),
        )
    }

    /// Compute the working-tree fingerprint SHA (`git read-tree` / `diff-files` / `ls-files` /
    /// `update-index` / `write-tree` on a throwaway index inside `<node_home>/staging/`) using
    /// [`AuditedShadowGitDir`] + confined write sandbox (no network, no untrusted `.git/config`
    /// filters, no submodule/nested-repo traversal, writes restricted strictly to the shadow dir
    /// and `<common_dir>/objects`).
    pub(crate) fn fingerprint_tree(
        &self,
        dir: &Path,
        deadline: std::time::Duration,
    ) -> ApiResult<String> {
        let homes = self.host_git_homes();
        let roots = self.inner.roots();
        let repo_root = discover_git_root_within(dir, Some(&roots), Some(homes))?
            .ok_or_else(|| Error::new(Code::Invalid, "not a git repository"))?;
        let shadow = AuditedShadowGitDir::build_for_repo(&repo_root, homes, self.user_home())?;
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
        let run_step = |args: &[&str], input: &[u8], cap: usize| -> ApiResult<Vec<u8>> {
            let r = self
                .run_full_with_launch(
                    &shadow.work_tree,
                    args,
                    &[("GIT_INDEX_FILE", ix.as_str())],
                    input,
                    cap,
                    deadline,
                    false,
                    GitLaunch::WriteAudited {
                        shadow: &shadow,
                        writable: vec![objects_dir.clone()],
                    },
                    std::time::Instant::now(),
                )
                .map_err(Failed::into_api_error)?;
            if r.truncated {
                return Err(Error::new(
                    Code::Invalid,
                    "working tree path list exceeds fingerprint limit",
                ));
            }
            match r.code {
                Some(0) => Ok(r.stdout),
                Some(_) => Err(Error::new(Code::Invalid, r.stderr)),
                None => Err(Error::new(Code::Internal, "git cancelled or timed out")),
            }
        };
        if !tmp_index.exists() {
            run_step(&["read-tree", "HEAD"], &[], HOST_GIT_SMALL_OUTPUT_CAP)?;
        }
        // Enumerate changed tracked files (excluding submodule gitlinks) and untracked non-ignored
        // files explicitly instead of running `git add --all`, which spawns child `git status`
        // inside dirty submodules and evaluates their un-audited `.git/config` filters.
        let diff_raw = run_step(
            &[
                "diff-files",
                "--raw",
                "-z",
                "--no-renames",
                "--ignore-submodules=all",
            ],
            &[],
            FINGERPRINT_LIST_CAP,
        )?;
        let others_raw = run_step(
            &["ls-files", "--others", "--exclude-standard", "-z"],
            &[],
            FINGERPRINT_LIST_CAP,
        )?;
        let payload = collect_fingerprint_index_payload(&diff_raw, &others_raw);
        if !payload.is_empty() {
            run_step(
                &[
                    "update-index",
                    "--add",
                    "--remove",
                    "--replace",
                    "-z",
                    "--stdin",
                ],
                &payload,
                HOST_GIT_SMALL_OUTPUT_CAP,
            )?;
        }
        let tree_bytes = run_step(&["write-tree"], &[], HOST_GIT_SMALL_OUTPUT_CAP)?;
        Ok(String::from_utf8_lossy(&tree_bytes).trim().to_string())
    }

    /// Execute a confined write command on an already-constructed [`AuditedShadowGitDir`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_audited_on_shadow(
        &self,
        dir: &Path,
        shadow: &AuditedShadowGitDir,
        writable: Vec<PathBuf>,
        args: &[&str],
        env: &[(&str, &str)],
        cap: usize,
        deadline: std::time::Duration,
    ) -> ApiResult<Ran> {
        let mut all: Vec<(&str, &str)> = vec![("GIT_TERMINAL_PROMPT", "0"), ("GIT_EDITOR", "true")];
        all.extend_from_slice(env);
        self.run_full_with_launch(
            dir,
            args,
            &all,
            &[],
            cap,
            deadline,
            git_touches_worktrees(args),
            GitLaunch::WriteAudited { shadow, writable },
            std::time::Instant::now(),
        )
        .map_err(Failed::into_api_error)
    }

    fn create_staging_tempdir(&self, prefix: &str) -> ApiResult<tempfile::TempDir> {
        create_staging_tempdir_in_home(&self.inner.cfg.home, prefix)
    }

    /// Validate a Git remote name against `git-check-ref-format(1)` and refspec/glob metacharacters
    /// before formatting `remote.<remote>.url` or `+refs/heads/*:refs/remotes/<remote>/*`.
    fn validate_git_remote_name(remote: &str) -> ApiResult<()> {
        if remote.is_empty()
            || remote.len() > MAX_AUDITED_REF_VALUE_LEN
            || remote.starts_with('-')
            || remote.ends_with('.')
            || remote.contains("..")
            || remote.contains("@{")
            || remote.contains("//")
            || remote
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || ":*?[~^\\".contains(c))
            || remote
                .split('/')
                .any(|seg| seg.is_empty() || seg.starts_with('.') || seg.ends_with(".lock"))
        {
            return Err(Error::new(
                Code::Invalid,
                format!("invalid remote name: {remote}"),
            ));
        }
        Ok(())
    }

    /// Read `remote.<remote>.url` through the read-only audited sandbox and validate it with
    /// [`steve_node_api::validate_git_remote`].
    pub(crate) fn audited_remote_url(
        &self,
        dir: &Path,
        remote: &str,
        deadline: std::time::Duration,
    ) -> ApiResult<String> {
        Self::validate_git_remote_name(remote)?;
        let key = format!("remote.{remote}.url");
        let url_ran = self
            .read_with(
                dir,
                &["config", "--get", &key],
                &[],
                &[],
                HOST_GIT_SMALL_OUTPUT_CAP,
                deadline,
            )
            .map_err(Failed::into_api_error)?;
        let target = match url_ran.code {
            Some(0) => {
                let raw = String::from_utf8_lossy(&url_ran.stdout).trim().to_string();
                if raw.is_empty() {
                    return Err(Error::new(
                        Code::Invalid,
                        format!("unknown remote: {remote}"),
                    ));
                }
                raw
            }
            Some(_) => {
                return Err(Error::new(
                    Code::Invalid,
                    if url_ran.stderr.is_empty() {
                        format!("unknown remote: {remote}")
                    } else {
                        url_ran.stderr
                    },
                ));
            }
            None => return Err(Error::new(Code::Internal, "git cancelled or timed out")),
        };
        let target = validate_git_remote(&target)
            .map_err(|e| Error::new(Code::Invalid, format!("disallowed git remote URL: {e:?}")))?;
        if steve_node_api::is_relative_local_git_remote(&target) {
            let homes = self.host_git_homes();
            let roots = self.inner.roots();
            let repo_root = discover_git_root_within(dir, Some(&roots), Some(homes))
                .ok()
                .flatten()
                .unwrap_or_else(|| dir.to_path_buf());
            return Ok(repo_root.join(&target).to_string_lossy().into_owned());
        }
        Ok(target)
    }

    /// Run `git ls-remote --tags -- <url>` for a named remote without ever parsing the untrusted
    /// repository's `.git/config` and rejecting disallowed protocols (`ext::`).
    pub(crate) fn ls_remote_tags(
        &self,
        dir: &Path,
        remote: &str,
        cap: usize,
        deadline: std::time::Duration,
    ) -> ApiResult<Ran> {
        const OP: &str = "ls_remote_tags";
        let started = std::time::Instant::now();
        let target = match self.audited_remote_url(dir, remote, deadline) {
            Ok(t) => t,
            Err(e) => {
                record_host_git_metrics(
                    OP,
                    HostGitOutcome::from_api_error(&e),
                    HostGitConfine::None,
                    started,
                );
                return Err(e);
            }
        };
        let empty_tmp = match self.create_staging_tempdir(".steve-ls-remote-") {
            Ok(d) => d,
            Err(e) => {
                record_host_git_metrics(OP, HostGitOutcome::Error, HostGitConfine::None, started);
                return Err(e);
            }
        };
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
                    git_dir: &unused_git_dir,
                    op: OP,
                },
                started,
            )
            .map_err(Failed::into_api_error)?;
        if r.code.is_none() {
            return Err(Error::new(Code::Internal, "git cancelled or timed out"));
        }
        Ok(r)
    }

    /// Fetch remote branches (and optionally tags) using a validated remote URL and an audited
    /// shadow `GIT_DIR` (isolating untrusted `.git/config`, hooks, fsmonitor, attributes, and
    /// `ext::` external transport helpers).
    pub(crate) fn fetch_remote(
        &self,
        dir: &Path,
        remote: &str,
        tags: bool,
        deadline: std::time::Duration,
    ) -> ApiResult<Ran> {
        const OP: &str = "fetch_remote";
        let started = std::time::Instant::now();
        let target = match self.audited_remote_url(dir, remote, deadline) {
            Ok(t) => t,
            Err(e) => {
                record_host_git_metrics(
                    OP,
                    HostGitOutcome::from_api_error(&e),
                    HostGitConfine::None,
                    started,
                );
                return Err(e);
            }
        };
        let homes = self.host_git_homes();
        let roots = self.inner.roots();
        let repo_root = match discover_git_root_within(dir, Some(&roots), Some(homes)) {
            Ok(Some(r)) => r,
            Ok(None) => {
                record_host_git_metrics(
                    OP,
                    HostGitOutcome::Rejected,
                    HostGitConfine::None,
                    started,
                );
                return Err(Error::new(Code::Invalid, "not a git repository"));
            }
            Err(e) => {
                record_host_git_metrics(
                    OP,
                    HostGitOutcome::from_api_error(&e),
                    HostGitConfine::None,
                    started,
                );
                return Err(e);
            }
        };
        let shadow = match AuditedShadowGitDir::build_for_repo_with_options(
            &repo_root,
            homes,
            self.user_home(),
            ShadowBuildOptions {
                allow_host_ssh: true,
                ..Default::default()
            },
        ) {
            Ok(s) => s,
            Err(e) => {
                record_host_git_metrics(
                    OP,
                    HostGitOutcome::from_api_error(&e),
                    HostGitConfine::None,
                    started,
                );
                return Err(e);
            }
        };
        let empty_cwd = match self.create_staging_tempdir(".steve-fetch-cwd-") {
            Ok(d) => d,
            Err(e) => {
                record_host_git_metrics(OP, HostGitOutcome::Error, HostGitConfine::None, started);
                return Err(e);
            }
        };
        let refspec = format!("+refs/heads/*:refs/remotes/{remote}/*");
        let mut args = vec!["fetch", "--quiet"];
        if tags {
            args.push("--tags");
        }
        args.extend([
            "--no-recurse-submodules",
            "--",
            target.as_str(),
            refspec.as_str(),
        ]);
        let r = self
            .run_full_with_launch(
                empty_cwd.path(),
                &args,
                &[("GIT_TERMINAL_PROMPT", "0")],
                &[],
                HOST_GIT_SMALL_OUTPUT_CAP,
                deadline,
                false,
                GitLaunch::IsolatedRemote {
                    git_dir: &shadow.shadow_dir,
                    op: OP,
                },
                started,
            )
            .map_err(Failed::into_api_error)?;
        if r.code == Some(0) {
            sync_shadow_packed_refs(&shadow).map_err(|e| Error::new(Code::Internal, e))?;
        }
        Ok(r)
    }

    /// Resolve a remote's `HEAD` symbolic ref via `ls-remote --symref -- <url> HEAD` without
    /// mutating `.git/config` or exposing untrusted repo config to networked git.
    pub(crate) fn resolve_remote_default_branch(
        &self,
        dir: &Path,
        remote: &str,
        deadline: std::time::Duration,
    ) -> ApiResult<Option<String>> {
        const OP: &str = "resolve_remote_default_branch";
        let started = std::time::Instant::now();
        let target = match self.audited_remote_url(dir, remote, deadline) {
            Ok(t) => t,
            Err(e) => {
                record_host_git_metrics(
                    OP,
                    HostGitOutcome::from_api_error(&e),
                    HostGitConfine::None,
                    started,
                );
                return Err(e);
            }
        };
        let empty_tmp = match self.create_staging_tempdir(".steve-symref-") {
            Ok(d) => d,
            Err(e) => {
                record_host_git_metrics(OP, HostGitOutcome::Error, HostGitConfine::None, started);
                return Err(e);
            }
        };
        let unused_git_dir = empty_tmp.path().join("unused-git-dir");
        let r = self
            .run_full_with_launch(
                empty_tmp.path(),
                &["ls-remote", "--symref", "--", &target, "HEAD"],
                &[("GIT_TERMINAL_PROMPT", "0")],
                &[],
                HOST_GIT_SMALL_OUTPUT_CAP,
                deadline,
                false,
                GitLaunch::IsolatedRemote {
                    git_dir: &unused_git_dir,
                    op: OP,
                },
                started,
            )
            .map_err(Failed::into_api_error)?;
        if r.code != Some(0) {
            if let Some(err) = crate::git::authentication_error(&r.stderr) {
                return Err(err);
            }
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&r.stdout);
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("ref: refs/heads/")
                && let Some(branch) = rest.strip_suffix("\tHEAD")
                && is_safe_single_line_config_value(branch, MAX_AUDITED_REF_VALUE_LEN)
            {
                return Ok(Some(branch.to_string()));
            }
        }
        Ok(None)
    }

    /// Write `branch.<branch>.steveBase = <sha>` strictly via an isolated shadow staging dir under
    /// `WriteAudited` confinement targeting `<common_dir>/config`.
    pub(crate) fn set_branch_base_config(
        &self,
        repo: &Path,
        branch: &str,
        sha: &str,
    ) -> Result<(), String> {
        if !is_safe_single_line_config_value(branch, MAX_AUDITED_REF_VALUE_LEN)
            || branch.chars().any(char::is_whitespace)
        {
            return Err("invalid branch name for config".into());
        }
        let is_valid_sha = matches!(sha.len(), GIT_SHA1_HEX_LEN | GIT_SHA256_HEX_LEN)
            && sha.bytes().all(|b| b.is_ascii_hexdigit());
        if !is_valid_sha {
            return Err("invalid commit SHA for branch base config".into());
        }
        let homes = self.host_git_homes();
        let (_, _, common_dir) =
            resolve_audited_repo_dirs(repo, homes, self.user_home()).map_err(|e| e.to_string())?;
        let shadow = AuditedShadowGitDir::build_for_repo(repo, homes, self.user_home())
            .map_err(|e| e.to_string())?;
        let cfg_file = common_dir.join("config");
        let cfg_str = cfg_file.to_string_lossy().to_string();
        let key = format!("branch.{branch}.{BRANCH_BASE_CONFIG_SUFFIX}");
        let r = self
            .write_audited_on_shadow(
                &shadow.work_tree,
                &shadow,
                vec![common_dir],
                &["config", "--file", &cfg_str, "--", &key, sha],
                &[],
                HOST_GIT_SMALL_OUTPUT_CAP,
                DEADLINE,
            )
            .map_err(|e| e.to_string())?;
        match r.code {
            Some(0) => Ok(()),
            Some(_) => Err(r.stderr),
            None => Err("git cancelled or timed out".into()),
        }
    }

    /// Run `git worktree prune` inside [`AuditedShadowGitDir`] + `WriteAudited` confinement.
    pub(crate) fn worktree_prune(&self, repo: &Path) -> Result<(), String> {
        let homes = self.host_git_homes();
        let shadow = AuditedShadowGitDir::build_for_repo_with_options(
            repo,
            homes,
            self.user_home(),
            ShadowBuildOptions {
                ensure_worktrees_dir: true,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
        let r = self
            .write_audited_on_shadow(
                &shadow.work_tree,
                &shadow,
                vec![shadow.common_dir.clone()],
                &["worktree", "prune"],
                &[],
                HOST_GIT_SMALL_OUTPUT_CAP,
                DEADLINE,
            )
            .map_err(|e| e.to_string())?;
        match r.code {
            Some(0) => Ok(()),
            Some(_) => Err(r.stderr),
            None => Err("git cancelled or timed out".into()),
        }
    }

    /// Run `git branch -d <branch>` inside [`AuditedShadowGitDir`] + `WriteAudited` confinement
    /// and sync `packed-refs` atomically on success.
    pub(crate) fn branch_delete(&self, repo: &Path, branch: &str) -> Result<(), String> {
        let homes = self.host_git_homes();
        let shadow = AuditedShadowGitDir::build_for_repo(repo, homes, self.user_home())
            .map_err(|e| e.to_string())?;
        let r = self
            .write_audited_on_shadow(
                &shadow.work_tree,
                &shadow,
                vec![shadow.common_dir.clone()],
                &["branch", "-d", "--", branch],
                &[],
                HOST_GIT_SMALL_OUTPUT_CAP,
                DEADLINE,
            )
            .map_err(|e| e.to_string())?;
        match r.code {
            Some(0) => {
                sync_shadow_packed_refs(&shadow)?;
                Ok(())
            }
            Some(_) => Err(r.stderr),
            None => Err("git cancelled or timed out".into()),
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
        wall_started: std::time::Instant,
    ) -> Result<Ran, Failed> {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::Ordering;
        let session = control_session(&self.op);
        if self.inner.closed.load(Ordering::SeqCst) {
            record_host_git_metrics(
                launch.op_name(),
                HostGitOutcome::Error,
                HostGitConfine::None,
                wall_started,
            );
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
                    record_host_git_metrics(
                        launch.op_name(),
                        HostGitOutcome::Error,
                        HostGitConfine::None,
                        wall_started,
                    );
                    return Err(Failed::Pipe("node shutting down".into()));
                }
                if std::time::Instant::now() >= deadline {
                    record_host_git_metrics(
                        launch.op_name(),
                        HostGitOutcome::Error,
                        HostGitConfine::None,
                        wall_started,
                    );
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
            metric,
            wall_started,
        } = self.open_git_pipes(dir, args, env, input, &session, launch, wall_started)?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut truncated = false;
        let mut out_eof = false;
        let mut err_eof = false;
        const ERR_CAP: usize = HOST_GIT_SMALL_OUTPUT_CAP;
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
            record_host_git_metrics(metric.0, HostGitOutcome::Error, metric.1, wall_started);
            return Err(Failed::Pipe("git group stop uncertain".into()));
        }
        if let Err(e) = self.inner.j.tx(|t| t.drop_proc(&session, pid)) {
            record_host_git_metrics(metric.0, HostGitOutcome::Error, metric.1, wall_started);
            return Err(Failed::Pipe(e.to_string()));
        }
        if let Some(f) = feeding {
            let _ = f.join();
        }
        let outcome = status.map_or(HostGitOutcome::Error, HostGitOutcome::from_exit_status);
        let code = status.map(|s| s.code().unwrap_or(-1));
        record_host_git_metrics(metric.0, outcome, metric.1, wall_started);
        Ok(Ran {
            code,
            stdout,
            truncated,
            stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        })
    }

    /// Register the child before releasing its go pipe, then make both output pipes bounded.
    #[allow(clippy::too_many_arguments)]
    fn open_git_pipes(
        &self,
        dir: &Path,
        args: &[&str],
        env: &[(&str, &str)],
        input: &[u8],
        session: &SessionId,
        launch: GitLaunch<'_>,
        wall_started: std::time::Instant,
    ) -> Result<GitPipes, Failed> {
        use std::ffi::OsString;
        use std::io::Write;
        use std::os::{fd::AsRawFd, unix::process::CommandExt};
        use std::process::Stdio;
        let launch_op = launch.op_name();
        let path_env = std::env::var_os("PATH");
        let git_bin = steve_runtime::process::resolve_program(
            std::ffi::OsStr::new("git"),
            path_env.as_deref(),
            None,
        )
        .map_err(|e| {
            record_host_git_metrics(
                launch_op,
                HostGitOutcome::Error,
                HostGitConfine::None,
                wall_started,
            );
            Failed::Pipe(e.to_string())
        })?;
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

        let (mut cmd, confine_label) = match launch {
            GitLaunch::ReadOnlyAudited(shadow) => {
                let sh_args = build_sh_args(LOCAL_ISOLATED_SAFE_CONFIG);
                let mut readable = shadow.readable_paths();
                if work_dir != shadow.work_tree {
                    readable.push(work_dir.clone());
                }
                let wrapped = self
                    .inner
                    .confine
                    .wrap_readonly_host_git(
                        PathBuf::from("/bin/sh"),
                        sh_args,
                        &readable,
                        Some(&shadow.shadow_dir),
                        Some(&work_dir),
                        user_home,
                    )
                    .map_err(|e| {
                        record_host_git_metrics(
                            launch_op,
                            HostGitOutcome::Refused,
                            HostGitConfine::Confined,
                            wall_started,
                        );
                        Failed::Forbidden(record_host_git_security_refusal(&e).safe_detail)
                    })?;
                warn_if_host_git_unconfined(launch_op, &wrapped);
                let confine_label = wrapped.confine_label();
                let prog = steve_runtime::process::resolve_program(
                    wrapped.program.as_os_str(),
                    path_env.as_deref(),
                    None,
                )
                .map_err(|e| {
                    record_host_git_metrics(
                        launch_op,
                        HostGitOutcome::Error,
                        confine_label,
                        wall_started,
                    );
                    Failed::Pipe(e.to_string())
                })?;
                let mut c = Command::new(&prog);
                c.args(&wrapped.args).current_dir(&work_dir);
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
                (c, confine_label)
            }
            GitLaunch::WriteAudited { shadow, writable } => {
                let sh_args = build_sh_args(LOCAL_ISOLATED_SAFE_CONFIG);
                let mut readable = shadow.readable_paths();
                if work_dir != shadow.work_tree {
                    readable.push(work_dir.clone());
                }
                let wrapped = self
                    .inner
                    .confine
                    .wrap_confined_host_git_write(
                        PathBuf::from("/bin/sh"),
                        sh_args,
                        &readable,
                        &writable,
                        Some(&shadow.shadow_dir),
                        steve_confine::HostGitShadowAccess::ReadWrite,
                        Some(&work_dir),
                        user_home,
                    )
                    .map_err(|e| {
                        record_host_git_metrics(
                            launch_op,
                            HostGitOutcome::Refused,
                            HostGitConfine::Confined,
                            wall_started,
                        );
                        Failed::Forbidden(record_host_git_security_refusal(&e).safe_detail)
                    })?;
                warn_if_host_git_unconfined(launch_op, &wrapped);
                let confine_label = wrapped.confine_label();
                let prog = steve_runtime::process::resolve_program(
                    wrapped.program.as_os_str(),
                    path_env.as_deref(),
                    None,
                )
                .map_err(|e| {
                    record_host_git_metrics(
                        launch_op,
                        HostGitOutcome::Error,
                        confine_label,
                        wall_started,
                    );
                    Failed::Pipe(e.to_string())
                })?;
                let mut c = Command::new(&prog);
                c.args(&wrapped.args).current_dir(&work_dir);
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
                (c, confine_label)
            }
            GitLaunch::IsolatedRemote { git_dir, .. } => {
                let sh_args = build_sh_args(HOST_GIT_SAFE_CONFIG);
                let mut c = Command::new("/bin/sh");
                c.args(&sh_args).current_dir(&work_dir);
                for key in HOST_GIT_STRIP_ENV {
                    c.env_remove(key);
                }
                c.env("GIT_DIR", git_dir)
                    .env("GIT_TERMINAL_PROMPT", "0")
                    .env("GIT_ASKPASS", "")
                    .env("SSH_ASKPASS_REQUIRE", "never")
                    .env("GIT_ATTR_NOSYSTEM", "1")
                    .env("GIT_LFS_SKIP_SMUDGE", "1")
                    .env("LC_ALL", "C");
                (c, HostGitConfine::None)
            }
        };
        for (name, _) in std::env::vars_os() {
            let key = name.to_string_lossy();
            if key.starts_with("GIT_TRACE") || key == "GIT_CURL_VERBOSE" {
                cmd.env_remove(name);
            }
        }
        let mut child = match cmd
            .envs(env.iter().copied())
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                record_host_git_metrics(
                    launch_op,
                    HostGitOutcome::Error,
                    confine_label,
                    wall_started,
                );
                return Err(Failed::Pipe(e.to_string()));
            }
        };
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
            record_host_git_metrics(
                launch_op,
                HostGitOutcome::Error,
                confine_label,
                wall_started,
            );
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
                record_host_git_metrics(
                    launch_op,
                    HostGitOutcome::Error,
                    confine_label,
                    wall_started,
                );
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
            metric: (launch_op, confine_label),
            wall_started,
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
    metric: (&'static str, HostGitConfine),
    wall_started: std::time::Instant,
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
/// Resolves the starting ref for a new item worktree, fetching the tracked remote first.
///
/// When `preferred_base` is provided (e.g. a project integration branch), prefers
/// `refs/remotes/<remote>/<preferred_base>`, then local `refs/heads/<preferred_base>`, and
/// finally the literal string; otherwise falls back to the remote's `HEAD`, default branch,
/// `main`, `master`, or `HEAD`. An explicit authentication failure or confinement refusal is
/// surfaced instead of silently creating a branch at a stale local HEAD.
pub(crate) fn fresh_base_for(
    commands: &Commands,
    repo: &Path,
    preferred_base: Option<&str>,
) -> ApiResult<String> {
    let remotes = match commands.read(repo, &["remote"], HOST_GIT_SMALL_OUTPUT_CAP) {
        Ok((out, false)) => String::from_utf8_lossy(&out).trim().to_string(),
        Err(Failed::Forbidden(m)) => return Err(Error::new(Code::Forbidden, m)),
        Ok((_, true)) | Err(Failed::Git(_) | Failed::Pipe(_)) => String::new(),
    };
    let names: Vec<&str> = remotes
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .collect();
    let resolved_remote = match names.as_slice() {
        [] => None,
        [one] => Some(*one),
        many if many.contains(&"origin") => Some("origin"),
        _ => None,
    };
    let fetched_remote = if let Some(remote) = resolved_remote {
        match commands.fetch_remote(repo, remote, false, FETCH_DEADLINE) {
            Ok(r) if r.code == Some(0) => Some(remote),
            Ok(r) => {
                if let Some(error) = crate::git::authentication_error(&r.stderr) {
                    return Err(error);
                }
                None
            }
            Err(e) if e.code == Code::Forbidden => return Err(e),
            Err(e) => {
                tracing::debug!(remote = %remote, error = %e.safe_detail, "fresh_base skipped fetch; falling back to local/HEAD");
                None
            }
        }
    } else {
        None
    };
    let has = |r: &str| {
        commands
            .read_text(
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
    if let Some(pref) = preferred_base.map(str::trim).filter(|b| !b.is_empty()) {
        // Check fetched remote tracking ref first; even if fetch failed offline, prefer an already
        // cached remote tracking ref before a potentially older local branch.
        if let Some(remote) = fetched_remote.or(resolved_remote) {
            let remote_ref = format!("refs/remotes/{remote}/{pref}");
            if has(&remote_ref) {
                return Ok(remote_ref);
            }
        }
        let local_ref = format!("refs/heads/{pref}");
        if has(&local_ref) {
            return Ok(local_ref);
        }
        return Ok(pref.to_string());
    }
    let Some(remote) = fetched_remote else {
        return Ok("HEAD".into());
    };
    let head = format!("refs/remotes/{remote}/HEAD");
    let mut candidates = vec![head.clone()];
    if !has(&head)
        && let Some(default_branch) =
            commands.resolve_remote_default_branch(repo, remote, FETCH_DEADLINE)?
    {
        candidates.push(format!("refs/remotes/{remote}/{default_branch}"));
    }
    candidates.push(format!("refs/remotes/{remote}/main"));
    candidates.push(format!("refs/remotes/{remote}/master"));
    Ok(candidates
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
        .read_text(repo, &["worktree", "list", "--porcelain"])
        .unwrap_or_default();
    let occupied = listing
        .lines()
        .any(|l| l.strip_prefix("branch refs/heads/") == Some(requested));
    let homes = commands.host_git_homes();
    let same_worktree = occupied
        && target.exists()
        && resolve_audited_repo_dirs(target, homes, commands.user_home())
            .is_ok_and(|(wt, _, _)| same_dir(&wt, target))
        && commands
            .read_text(target, &["symbolic-ref", "--short", "HEAD"])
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

fn rewrite_worktree_gitdir(path_canon: &Path, shadow: &AuditedShadowGitDir) -> Result<(), String> {
    let dot_git = path_canon.join(".git");
    let bytes = read_regular_file_capped(&dot_git, MAX_AUDIT_GIT_CONFIG_BYTES)?;
    let text = String::from_utf8_lossy(&bytes);
    let raw = text
        .lines()
        .next()
        .and_then(|l| l.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "worktree add wrote invalid .git pointer".to_string())?;
    let shadow_wt_root = shadow.shadow_dir.join("worktrees");
    let common_wt_root = shadow.common_dir.join("worktrees");
    let raw_path = Path::new(raw);
    let rel = raw_path
        .strip_prefix(&shadow_wt_root)
        .or_else(|_| raw_path.strip_prefix(&common_wt_root))
        .map_err(|_| "unexpected worktree gitdir path".to_string())?;
    let mut comps = rel.components();
    let id = match (comps.next(), comps.next()) {
        (Some(Component::Normal(id)), None) => id,
        _ => return Err("invalid worktree id path".into()),
    };
    let real_wt_gitdir = common_wt_root.join(id);
    let meta = std::fs::symlink_metadata(&real_wt_gitdir)
        .map_err(|e| format!("stat {}: {e}", real_wt_gitdir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("worktree metadata path must be a real directory".into());
    }
    let content = format!("gitdir: {}\n", real_wt_gitdir.display());
    let parent = dot_git
        .parent()
        .ok_or_else(|| "missing worktree parent dir".to_string())?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".steve-gitfile-")
        .tempfile_in(parent)
        .map_err(|e| format!("create .git temp file: {e}"))?;
    use std::io::Write;
    tmp.write_all(content.as_bytes())
        .map_err(|e| format!("write .git temp file: {e}"))?;
    tmp.persist(&dot_git)
        .map_err(|e| format!("persist {}: {}", dot_git.display(), e.error))?;
    Ok(())
}

/// A worktree of `repo` at `path` on `branch` (resolved via [`fresh_base_for`], when
/// new). One that is there already is adopted only if it is a worktree of that very repository on
/// that branch. If `branch` is already checked out in a different worktree, a namespaced branch is
/// chosen automatically and returned. Executed strictly under [`AuditedShadowGitDir`] +
/// `WriteAudited` confinement so untrusted `.git/config` or hooks/filters can never execute.
pub(crate) fn add_worktree(
    commands: &Commands,
    repo: &Path,
    path: &Path,
    branch: &str,
    base: Option<&str>,
) -> ApiResult<String> {
    let invalid = |e: String| Error::new(Code::Invalid, format!("git worktree: {e}"));
    let actual_branch = choose_worktree_branch(commands, repo, path, branch);
    if path.exists() {
        check_worktree(commands, repo, path, &actual_branch).map_err(invalid)?;
        return Ok(actual_branch);
    }
    let existing_branch = commands
        .read_text(repo, &["rev-parse", "--verify", &actual_branch])
        .is_ok();
    let base_ref = if existing_branch {
        None
    } else {
        Some(fresh_base_for(commands, repo, base)?)
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| invalid(e.to_string()))?;
    }
    std::fs::create_dir_all(path).map_err(|e| invalid(e.to_string()))?;
    let cleanup = || {
        let _ = std::fs::remove_dir_all(path);
        let _ = commands.worktree_prune(repo);
    };
    let path_canon = match path.canonicalize() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir_all(path);
            return Err(invalid(e.to_string()));
        }
    };
    let homes = commands.host_git_homes();
    let shadow = match AuditedShadowGitDir::build_for_repo_with_options(
        repo,
        homes,
        commands.user_home(),
        ShadowBuildOptions {
            ensure_worktrees_dir: true,
            ..Default::default()
        },
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_dir_all(path);
            return Err(e);
        }
    };
    let p = path_canon.to_string_lossy().into_owned();
    let add_ran = {
        let add_args: Vec<&str> = match base_ref.as_deref() {
            None => vec!["worktree", "add", "--no-checkout", &p, &actual_branch],
            Some(b) => vec![
                "worktree",
                "add",
                "--no-checkout",
                "--no-track",
                "-b",
                &actual_branch,
                &p,
                b,
            ],
        };
        match commands.write_audited_on_shadow(
            &shadow.work_tree,
            &shadow,
            vec![shadow.common_dir.clone(), path_canon.clone()],
            &add_args,
            &[],
            HOST_GIT_SMALL_OUTPUT_CAP,
            DEADLINE,
        ) {
            Ok(r) => r,
            Err(e) => {
                cleanup();
                return Err(e);
            }
        }
    };
    match add_ran.code {
        Some(0) => {}
        Some(_) => {
            cleanup();
            return Err(invalid(add_ran.stderr));
        }
        None => {
            cleanup();
            return Err(Error::new(Code::Internal, "git cancelled or timed out"));
        }
    }
    if let Err(e) = rewrite_worktree_gitdir(&path_canon, &shadow) {
        cleanup();
        return Err(invalid(e));
    }
    let wt_shadow =
        match AuditedShadowGitDir::build_for_repo(&path_canon, homes, commands.user_home()) {
            Ok(s) => s,
            Err(e) => {
                cleanup();
                return Err(e);
            }
        };
    let reset_ran = match commands.write_audited_on_shadow(
        &path_canon,
        &wt_shadow,
        vec![path_canon.clone(), wt_shadow.common_dir.clone()],
        &["reset", "--hard", "HEAD"],
        &[],
        HOST_GIT_SMALL_OUTPUT_CAP,
        DEADLINE,
    ) {
        Ok(r) => r,
        Err(e) => {
            cleanup();
            return Err(e);
        }
    };
    match reset_ran.code {
        Some(0) => {}
        Some(_) => {
            cleanup();
            return Err(invalid(reset_ran.stderr));
        }
        None => {
            cleanup();
            return Err(Error::new(Code::Internal, "git cancelled or timed out"));
        }
    }
    if let Err(e) = sync_regular_file_atomic(
        &wt_shadow.shadow_dir.join("HEAD"),
        &wt_shadow.real_gitdir.join("HEAD"),
    ) {
        cleanup();
        return Err(invalid(e));
    }
    let wt_shadow_index = wt_shadow.shadow_dir.join("index");
    if let Ok(m) = std::fs::symlink_metadata(&wt_shadow_index)
        && !m.file_type().is_symlink()
        && m.is_file()
        && let Err(e) =
            sync_regular_file_atomic(&wt_shadow_index, &wt_shadow.real_gitdir.join("index"))
    {
        cleanup();
        return Err(invalid(e));
    }
    if base_ref.is_some()
        && let Ok(base_sha) =
            commands.read_text(&path_canon, &["rev-parse", "--verify", "HEAD^{commit}"])
        && let Err(err) = commands.set_branch_base_config(repo, &actual_branch, &base_sha)
    {
        tracing::warn!(branch = %actual_branch, error = %err, "failed to record branch cut-off base");
    }
    Ok(actual_branch)
}

/// How many bytes are free where a worktree goes (`None`: it cannot be told).
pub(crate) type FreeBytes = Box<dyn Fn() -> Option<u64> + Send>;

/// Counts active (non-main, non-prunable) git worktrees attached to `repo`.
pub(crate) fn count_repo_worktrees(
    commands: &Commands,
    repo: &Path,
    exclude: Option<&Path>,
) -> usize {
    let Ok(listing) = commands.read_text(repo, &["worktree", "list", "--porcelain"]) else {
        return 0;
    };
    let mut count = 0usize;
    let mut cur_path: Option<PathBuf> = None;
    let mut prunable = false;
    let mut flush = |cur_path: &mut Option<PathBuf>, prunable: &mut bool| {
        if let Some(wt) = cur_path.take()
            && !*prunable
            && !same_dir(&wt, repo)
            && !exclude.is_some_and(|ex| same_dir(&wt, ex))
        {
            count += 1;
        }
        *prunable = false;
    };
    for line in listing.lines() {
        if line.is_empty() {
            flush(&mut cur_path, &mut prunable);
            continue;
        }
        if let Some(p) = line.strip_prefix("worktree ") {
            cur_path = Some(PathBuf::from(p));
        } else if line == "prunable" || line.starts_with("prunable ") {
            prunable = true;
        }
    }
    flush(&mut cur_path, &mut prunable);
    count
}

fn checkout_on_shadow(commands: &Commands, worktree: &Path, args: &[&str]) -> ApiResult<()> {
    let path_canon = worktree
        .canonicalize()
        .map_err(|e| Error::new(Code::Invalid, format!("git worktree: {e}")))?;
    let homes = commands.host_git_homes();
    let wt_shadow = AuditedShadowGitDir::build_for_repo(&path_canon, homes, commands.user_home())?;
    let ran = commands.write_audited_on_shadow(
        &path_canon,
        &wt_shadow,
        vec![
            path_canon.clone(),
            wt_shadow.common_dir.clone(),
            wt_shadow.real_gitdir.clone(),
        ],
        args,
        &[],
        HOST_GIT_SMALL_OUTPUT_CAP,
        DEADLINE,
    )?;
    match ran.code {
        Some(0) => {}
        Some(_) => {
            return Err(Error::new(
                Code::Invalid,
                format!("git checkout: {}", ran.stderr),
            ));
        }
        None => return Err(Error::new(Code::Internal, "git cancelled or timed out")),
    }
    sync_regular_file_atomic(
        &wt_shadow.shadow_dir.join("HEAD"),
        &wt_shadow.real_gitdir.join("HEAD"),
    )
    .map_err(|e| Error::new(Code::Invalid, format!("git checkout: {e}")))?;
    let wt_shadow_index = wt_shadow.shadow_dir.join("index");
    if let Ok(m) = std::fs::symlink_metadata(&wt_shadow_index)
        && !m.file_type().is_symlink()
        && m.is_file()
    {
        sync_regular_file_atomic(&wt_shadow_index, &wt_shadow.real_gitdir.join("index"))
            .map_err(|e| Error::new(Code::Invalid, format!("git checkout: {e}")))?;
    }
    sync_shadow_packed_refs(&wt_shadow)
        .map_err(|e| Error::new(Code::Invalid, format!("git checkout: {e}")))?;
    Ok(())
}

/// [`add_worktree`], refused (`exhausted`) if either the repository's concurrent worktree limit is
/// reached or a new branch worktree would be created below the disk floor.
pub(crate) fn add_worktree_above(
    commands: &Commands,
    repo: &Path,
    path: &Path,
    branch: &str,
    base: Option<&str>,
    floor: Option<(u64, FreeBytes)>,
    max_worktrees: usize,
) -> ApiResult<String> {
    if !path.exists() {
        let existing = count_repo_worktrees(commands, repo, None);
        if existing >= max_worktrees {
            return Err(Error::new(
                Code::Exhausted,
                format!(
                    "worktree limit reached ({existing}/{max_worktrees}) for {}; close or tidy finished items first",
                    display(repo)
                ),
            ));
        }
    }
    let actual_branch = choose_worktree_branch(commands, repo, path, branch);
    if let Some((floor, free)) = floor
        && !path.exists()
        && commands
            .read_text(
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

/// Non-blocking exclusive lock guard held on `<bucket>/.review.lock` while switching a shared
/// review checkout so concurrent cross-process prepare calls fail closed with [`Code::Busy`].
struct ReviewBucketLock(std::fs::File);

impl ReviewBucketLock {
    fn try_acquire(checkout: &Path) -> ApiResult<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;

        let Some(bucket) = checkout.parent() else {
            return Err(Error::new(Code::Invalid, "review checkout missing parent"));
        };
        if std::fs::symlink_metadata(bucket).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(Error::new(Code::Forbidden, "review bucket is a symlink"));
        }
        std::fs::create_dir_all(bucket)
            .map_err(|e| Error::new(Code::Invalid, format!("git worktree: {e}")))?;
        let lock_path = bucket.join(".review.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lock_path)
            .map_err(|e| Error::new(Code::Invalid, format!("review lock: {e}")))?;
        // SAFETY: `file` holds a valid open file descriptor until `Self` drops.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(libc::EWOULDBLOCK)
            {
                return Err(Error::new(
                    Code::Busy,
                    format!(
                        "shared review worktree {} is locked by another prepare operation",
                        display(checkout)
                    ),
                ));
            }
            return Err(Error::new(Code::Invalid, format!("review lock: {err}")));
        }
        Ok(Self(file))
    }
}

impl Drop for ReviewBucketLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: `self.0` is an open locked descriptor.
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Prepares or reuses the single shared review working copy (`<worktrees>/.review/<bucket>/checkout`)
/// so base and PR reviews switch branches in-place and share incremental build artifacts under full
/// [`AuditedShadowGitDir`] confinement.
pub(crate) fn prepare_review_worktree(
    commands: &Commands,
    repo: &Path,
    path: &Path,
    branch: &str,
    base: Option<&str>,
    floor: Option<(u64, FreeBytes)>,
    max_worktrees: usize,
) -> ApiResult<String> {
    let _bucket_lock = ReviewBucketLock::try_acquire(path)?;
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return add_worktree_above(commands, repo, path, branch, base, floor, max_worktrees);
        }
        Err(e) => return Err(Error::new(Code::Invalid, format!("git worktree: {e}"))),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(Error::new(
                Code::Forbidden,
                format!("{} is not a real directory", display(path)),
            ));
        }
        Ok(_) => {}
    }

    let path_canon = path
        .canonicalize()
        .map_err(|e| Error::new(Code::Invalid, format!("git worktree: {e}")))?;
    let homes = commands.host_git_homes();
    let user_home = commands.user_home();
    let (wt_root, wt_gitdir, wt_common) = resolve_audited_repo_dirs(&path_canon, homes, user_home)?;
    let (_, _, repo_common) = resolve_audited_repo_dirs(repo, homes, user_home)?;
    if wt_common != repo_common || wt_root != path_canon {
        return Err(Error::new(
            Code::Conflict,
            format!(
                "{} is not a review worktree of {}",
                display(path),
                display(repo)
            ),
        ));
    }
    if is_worktree_locked(&path_canon)
        || std::fs::symlink_metadata(wt_gitdir.join("index.lock")).is_ok()
    {
        return Err(Error::new(
            Code::Busy,
            format!("shared review worktree {} is locked", display(path)),
        ));
    }
    if crate::housekeeping::process_dirs()
        .is_none_or(|procs| crate::housekeeping::in_use(&path_canon, &procs))
    {
        return Err(Error::new(
            Code::Busy,
            format!(
                "shared review worktree {} is currently in use",
                display(path)
            ),
        ));
    }
    let dirty = commands
        .read_text(&path_canon, &["status", "--porcelain"])
        .map_err(|e| Error::new(Code::Invalid, e))?;
    if !dirty.is_empty() {
        return Err(Error::new(
            Code::Busy,
            format!(
                "shared review worktree {} has uncommitted changes; clean or commit before switching",
                display(path)
            ),
        ));
    }

    let actual_branch = choose_worktree_branch(commands, repo, &path_canon, branch);
    let head_ref = format!("refs/heads/{actual_branch}");
    if commands
        .read_text(repo, &["rev-parse", "--verify", "--quiet", &head_ref])
        .is_ok()
    {
        checkout_on_shadow(
            commands,
            &path_canon,
            &["checkout", "--quiet", &actual_branch],
        )?;
        Ok(actual_branch)
    } else {
        let start_point = fresh_base_for(commands, repo, base)?;
        checkout_on_shadow(
            commands,
            &path_canon,
            &[
                "checkout",
                "--quiet",
                "--no-track",
                "-b",
                &actual_branch,
                &start_point,
            ],
        )?;
        if base.is_some()
            && let Ok(base_sha) =
                commands.read_text(&path_canon, &["rev-parse", "--verify", "HEAD^{commit}"])
            && let Err(err) = commands.set_branch_base_config(repo, &actual_branch, &base_sha)
        {
            tracing::warn!(branch = %actual_branch, error = %err, "failed to record branch cut-off base");
        }
        Ok(actual_branch)
    }
}

/// `path` is a worktree of `repo` with `branch` checked out.
pub(crate) fn check_worktree(
    commands: &Commands,
    repo: &Path,
    path: &Path,
    branch: &str,
) -> Result<(), String> {
    let homes = commands.host_git_homes();
    let user_home = commands.user_home();
    let (wt_root, _, wt_common) =
        resolve_audited_repo_dirs(path, homes, user_home).map_err(|e| e.to_string())?;
    let (_, _, repo_common) =
        resolve_audited_repo_dirs(repo, homes, user_home).map_err(|e| e.to_string())?;
    if wt_common != repo_common {
        return Err(format!(
            "{} is not a worktree of {}",
            path.display(),
            repo.display()
        ));
    }
    if wt_root != path.canonicalize().map_err(|e| e.to_string())? {
        return Err(format!("{} is inside another worktree", path.display()));
    }
    let head = commands.read_text(path, &["rev-parse", "--abbrev-ref", "HEAD"])?;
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
/// delete), never swallowing it. Shared review checkouts (`review: true`) keep their working copy
/// and build artifacts across reviews and only detach/prune the review branch.
pub(crate) fn remove(
    commands: &Commands,
    kind: &PrepareKind,
    path: &Path,
    repo: Option<&Path>,
    branch: Option<&str>,
    keep_branch: bool,
) -> Result<Option<String>, String> {
    let out = match kind {
        PrepareKind::Existing { .. } => Ok(None),
        PrepareKind::Scratch => {
            if path.exists() {
                std::fs::remove_dir_all(path).map_err(|e| e.to_string())?;
            }
            Ok(None)
        }
        PrepareKind::Worktree { review: true, .. } => {
            let repo = repo.ok_or("no repository")?;
            let is_real_dir = std::fs::symlink_metadata(path)
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
            if let (false, Some(target_branch)) = (keep_branch, branch)
                && is_real_dir
            {
                let on_target_branch = commands
                    .read_text(path, &["rev-parse", "--abbrev-ref", "HEAD"])
                    .is_ok_and(|head| head.trim() == target_branch);
                if on_target_branch {
                    let idle = crate::housekeeping::process_dirs()
                        .is_some_and(|procs| !crate::housekeeping::in_use(path, &procs));
                    if idle
                        && commands
                            .read_text(path, &["status", "--porcelain"])
                            .is_ok_and(|s| s.is_empty())
                    {
                        let _ = checkout_on_shadow(
                            commands,
                            path,
                            &["checkout", "--quiet", "--detach", "HEAD"],
                        );
                    }
                }
            }
            match (keep_branch, branch) {
                (false, Some(b)) => Ok(commands
                    .branch_delete(repo, b)
                    .err()
                    .map(|e| format!("branch {b} kept: {e}"))),
                _ => Ok(None),
            }
        }
        PrepareKind::Worktree { review: false, .. } => {
            let repo = repo.ok_or("no repository")?;
            let homes = commands.host_git_homes();
            let user_home = commands.user_home();
            let ctx = HostGitContext {
                confine: &commands.inner.confine,
                homes,
                user_home,
                roots: None,
            };
            // Verify non-symlink, unlocked linked-worktree identity belonging to `repo` BEFORE
            // touching any build artifact directory.
            match verify_linked_worktree_identity(repo, path, ctx) {
                Ok((wt_canon, repo_common)) => {
                    let trash = path
                        .parent()
                        .map(crate::housekeeping::trash_dir)
                        .unwrap_or_else(|| {
                            crate::housekeeping::trash_dir(&commands.inner.cfg.home)
                        });
                    let item = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("worktree");
                    let _ = crate::housekeeping::reclaim_workspace_artifacts_in(
                        &trash,
                        item,
                        &wt_canon,
                        &[],
                        ctx,
                    );
                    match remove_verified_linked_worktree(&wt_canon, repo_common, ctx, |_common| {
                        commands.worktree_prune(repo)
                    }) {
                        LinkedWorktreeRemoval::Absent | LinkedWorktreeRemoval::Removed => {}
                        LinkedWorktreeRemoval::Dirty(msg) | LinkedWorktreeRemoval::Failed(msg) => {
                            return Err(msg);
                        }
                    }
                }
                Err(LinkedWorktreeRemoval::Absent | LinkedWorktreeRemoval::Removed) => {}
                Err(LinkedWorktreeRemoval::Dirty(msg) | LinkedWorktreeRemoval::Failed(msg)) => {
                    return Err(msg);
                }
            }
            match (keep_branch, branch) {
                (false, Some(b)) => Ok(commands
                    .branch_delete(repo, b)
                    .err()
                    .map(|e| format!("branch {b} kept: {e}"))),
                _ => Ok(None),
            }
        }
        PrepareKind::RemoteGit { .. } => {
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    return Err("workspace path is not a real directory".into());
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.to_string()),
            }
            // Refuse symlinked `.git` and inspect dirtiness/unpushed commits solely via
            // AuditedShadowGitDir + read-only no-network OS sandbox so untrusted `.git/config`
            // filter/diff/fsmonitor directives can never execute on the host.
            let homes = commands.host_git_homes();
            let user_home = commands.user_home();
            let dirty = untrusted_dirty_check(path, &commands.inner.confine, homes, user_home)
                .map_err(|e| e.safe_detail)?;
            if dirty {
                return Err("workspace has uncommitted or untracked changes".into());
            }
            if keep_branch {
                let unpushed =
                    untrusted_has_unpushed_commits(path, &commands.inner.confine, homes, user_home)
                        .map_err(|e| e.safe_detail)?;
                if unpushed {
                    return Err(
                        "workspace has unpushed local commits; keeping standalone checkout to preserve branch"
                            .into(),
                    );
                }
            }
            std::fs::remove_dir_all(path).map_err(|e| e.to_string())?;
            Ok(None)
        }
    };
    crate::housekeeping::invalidate_cache_for_path(path);
    out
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

/// Whether `path` is an existing non-symlink directory that this process can open, search, and
/// write into, checked without creating temporary probe files inside the directory.
///
/// On Unix, opening a pinned descriptor with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
/// (after trimming trailing slashes while preserving `"/"`) and checking `fstatvfs` (`ST_RDONLY`)
/// plus `faccessat(fd, ".", W_OK | X_OK, ...)` avoids mutating bound Git working trees, linked
/// worktrees, `.git` metadata directories, or plain directories, leaving directory `mtime`
/// untouched and never traversing untrusted `.git` symlinks or `gitdir:` pointers.
///
/// Kernel access checks cover POSIX mode bits, supplementary groups, POSIX/Darwin ACLs, read-only
/// mounts/bind mounts, immutable flags (`uchg` / `chattr +i`), LSMs, and macOS Seatbelt. Matching
/// `open(O_CREAT)`, a root process (`euid == 0`) still sees `0555` directories as writable unless
/// the filesystem is mounted read-only or marked immutable. Unlike creating a probe file, this
/// check does not detect `ENOSPC`/`EDQUOT` (tracked separately by `space.rs`) or FUSE mounts that
/// omit both `access` callbacks and `default_permissions`.
pub(crate) fn usable(path: &Path) -> bool {
    usable_impl(path)
}

#[cfg(unix)]
fn usable_impl(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() {
        return false;
    }
    // Strip trailing slashes (preserving `"/"`) so `O_NOFOLLOW` rejects `"/path/to/symlink/"`
    // rather than resolving it as `symlink/.`.
    let trimmed = match raw.iter().rposition(|&b| b != b'/') {
        Some(last) => &raw[..=last],
        None => b"/",
    };
    let Ok(c_path) = CString::new(trimmed) else {
        return false;
    };
    let fd = loop {
        // SAFETY: `c_path` is a NUL-terminated path slice valid for the duration of `open`.
        let raw_fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw_fd >= 0 {
            // SAFETY: `raw_fd` is a newly opened descriptor owned exclusively here.
            break unsafe { OwnedFd::from_raw_fd(raw_fd) };
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return false;
        }
    };
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `fd` is an open directory descriptor and `fstatvfs` initializes `st` when returning 0.
    if unsafe { libc::fstatvfs(fd.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: `fstatvfs` returned 0, so `st` is initialized.
    let st = unsafe { st.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    // `f_flag` and `ST_RDONLY` integer widths vary across Unix targets.
    if (st.f_flag as u64) & (libc::ST_RDONLY as u64) != 0 {
        return false;
    }
    // Pass `AT_EACCESS` only when effective credentials differ from real ones so ordinary
    // non-setuid processes use the standard `faccessat` syscall without triggering `faccessat2`
    // under strict container seccomp profiles.
    // SAFETY: `getuid`/`geteuid`/`getgid`/`getegid` are thread-safe, side-effect-free queries.
    let flags = unsafe {
        if libc::geteuid() != libc::getuid() || libc::getegid() != libc::getgid() {
            libc::AT_EACCESS
        } else {
            0
        }
    };
    // SAFETY: `fd` is an open directory descriptor and `c"."` is a static NUL-terminated string.
    unsafe {
        libc::faccessat(
            fd.as_raw_fd(),
            c".".as_ptr(),
            libc::W_OK | libc::X_OK,
            flags,
        ) == 0
    }
}

#[cfg(not(unix))]
fn usable_impl(path: &Path) -> bool {
    // Non-Unix targets check `symlink_metadata` without writing probe files (Steve Node targets
    // Unix hosts; Windows NTFS directory ACLs are not reflected by `Permissions::readonly()`).
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        !meta.file_type().is_symlink() && meta.is_dir() && !meta.permissions().readonly()
    })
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

/// Protected control-plane subdirectory under `node_home` holding `project-roots.json`.
pub const NODE_CONTROL_DIR: &str = "control";
/// Protected subdirectory under `node_home` holding shared bare Git mirrors.
pub const NODE_MIRRORS_DIR: &str = "mirrors";
/// Protected subdirectory under `node_home` holding transient worktree staging trees.
pub const NODE_STAGING_DIR: &str = "staging";

/// Output cap for small structured host-side Git commands (`read-tree`, `update-index`, `write-tree`,
/// `config --get`, `ls-remote`, stderr capture).
pub(crate) const HOST_GIT_SMALL_OUTPUT_CAP: usize = 64 * 1024;
/// Minimum allowed value for Git `core.abbrev` in audited repository configuration.
const GIT_ABBREV_MIN_LEN: u8 = 4;
/// Maximum allowed value for Git `core.abbrev` in audited repository configuration.
const GIT_ABBREV_MAX_LEN: u8 = 64;
/// Hex digest length for SHA-1 Git object/sharedindex hashes.
const GIT_SHA1_HEX_LEN: usize = 40;
/// Hex digest length for SHA-256 Git object/sharedindex hashes.
const GIT_SHA256_HEX_LEN: usize = 64;

/// Maximum bytes read from an untrusted repository's `.git/config` or `info/exclude` during
/// audited shadow `GIT_DIR` construction.
const MAX_AUDIT_GIT_CONFIG_BYTES: usize = 1024 * 1024;
/// Output cap for host-side dirty-tree checks (`git status --porcelain`).
const UNTRUSTED_DIRTY_OUTPUT_CAP: usize = HOST_GIT_SMALL_OUTPUT_CAP;
/// Maximum metadata file size copied during atomic host-side shadow Git sync (`HEAD`, `index`, `packed-refs`).
const MAX_SYNC_GIT_METADATA_BYTES: usize = 256 * 1024 * 1024;
/// Maximum exclusive temp-file creation retries inside an `O_NOFOLLOW`-pinned destination directory.
#[cfg(unix)]
const SYNC_ATOMIC_TMP_ATTEMPTS: u32 = 32;
/// Maximum stdout bytes accepted from `git diff-files` / `git ls-files` when building a
/// throwaway working-tree fingerprint index (matches `git::OUT_CAP`).
const FINGERPRINT_LIST_CAP: usize = 8 << 20;

/// Build the NUL-terminated path list fed to `git update-index --add --remove --replace -z --stdin`
/// for [`Commands::fingerprint_tree`], skipping `160000` gitlinks and untracked nested git
/// directories (`trailing '/'`).
fn collect_fingerprint_index_payload(diff_raw: &[u8], others_raw: &[u8]) -> Vec<u8> {
    let mut seen: std::collections::HashSet<&[u8]> = std::collections::HashSet::new();
    let mut payload: Vec<u8> = Vec::new();
    let parts: Vec<&[u8]> = diff_raw.split(|b| *b == 0).collect();
    let mut i = 0;
    while i + 1 < parts.len() {
        let meta = parts[i];
        let path = parts[i + 1];
        i += 2;
        if meta.is_empty() || path.is_empty() {
            continue;
        }
        let mut fields = meta
            .strip_prefix(b":")
            .unwrap_or(meta)
            .split(|b| *b == b' ');
        let old_mode = fields.next().unwrap_or_default();
        let new_mode = fields.next().unwrap_or_default();
        if old_mode == b"160000" || new_mode == b"160000" {
            continue;
        }
        if seen.insert(path) {
            payload.extend_from_slice(path);
            payload.push(0);
        }
    }
    for raw in others_raw.split(|b| *b == 0) {
        if raw.is_empty() || raw.ends_with(b"/") {
            continue;
        }
        if seen.insert(raw) {
            payload.extend_from_slice(raw);
            payload.push(0);
        }
    }
    payload
}
/// Timeout for host-side dirty-tree checks (`git status --porcelain`).
const UNTRUSTED_DIRTY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Inherited Git config/repo/extension environment variables stripped before running network-capable
/// remote Git operations (`clone`, remote `ls-remote` access checks) while preserving the Node
/// owner's OS SSH and proxy configuration (`GIT_SSH`, `GIT_SSH_COMMAND`, `GIT_PROXY_COMMAND`).
pub(crate) const REMOTE_GIT_STRIP_ENV: &[&str] = &[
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
    "GIT_EXEC_PATH",
];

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

/// Minimal audited bare repository config written atomically to every host-managed mirror.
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
/// so concurrent sandboxed sessions can never observe or tamper with in-flight clones.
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
/// entry so a bare mirror can never harbor attacker-injected config or hooks.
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

fn read_regular_file_capped(path: &Path, max_bytes: usize) -> std::result::Result<Vec<u8>, String> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("invalid path NUL in {}", path.display()))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("open {}: {err}", path.display()));
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file
        .metadata()
        .map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} must be a regular file", path.display()));
    }
    if meta.len() as usize > max_bytes {
        return Err(format!("{} exceeds {max_bytes} byte limit", path.display()));
    }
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
fn build_audited_git_config_with(raw: &str, opts: ShadowBuildOptions) -> String {
    enum AuditedSection {
        None,
        Core,
        Extensions,
        Init,
        User,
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
    let mut user_name: Option<String> = None;
    let mut user_email: Option<String> = None;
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
                        "user" => section = AuditedSection::User,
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
                        && (GIT_ABBREV_MIN_LEN..=GIT_ABBREV_MAX_LEN).contains(&n)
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
            AuditedSection::User if opts.include_user_identity => match key.as_str() {
                "name"
                    if is_safe_single_line_config_value(val_exact, MAX_AUDITED_REF_VALUE_LEN) =>
                {
                    user_name = Some(val_exact.to_string());
                }
                "email"
                    if is_safe_single_line_config_value(val_exact, MAX_AUDITED_REF_VALUE_LEN) =>
                {
                    user_email = Some(val_exact.to_string());
                }
                _ => {}
            },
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
    let ssh_line = if opts.allow_host_ssh {
        ""
    } else {
        "\tsshCommand = false\n"
    };
    let mut out = format!(
        "[core]\n\trepositoryformatversion = {fmt_ver}\n\tbare = false\n\thooksPath = /dev/null\n\tfsmonitor = false\n{ssh_line}\tattributesFile = /dev/null\n\tpager = cat\n\teditor = true\n\taskPass =\n\talternateRefsCommand =\n\tuntrackedCache = false\n"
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
        "[gc]\n\tauto = 0\n[status]\n\tsubmoduleSummary = false\n[diff]\n\tignoreSubmodules = all\n[submodule]\n\trecurse = false\n",
    );
    if opts.include_user_identity {
        let name = user_name.as_deref().unwrap_or("Steve");
        let email = user_email.as_deref().unwrap_or("steve@localhost");
        out.push_str(&format!("[user]\n\tname = {name}\n\temail = {email}\n"));
    }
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
    matches!(hex.len(), GIT_SHA1_HEX_LEN | GIT_SHA256_HEX_LEN)
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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
        && steve_canon.as_deref().is_none_or(|s| !start.starts_with(s))
        && node_canon.as_deref().is_none_or(|n| !start.starts_with(n));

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

/// Checks whether a linked worktree has a `<common>/worktrees/<id>/locked` marker via
/// [`steve_confine::resolve_verified_linked_worktree`] without invoking untrusted Git config.
pub(crate) fn is_worktree_locked(worktree: &Path) -> bool {
    steve_confine::resolve_verified_linked_worktree(worktree)
        .is_ok_and(|v| std::fs::symlink_metadata(v.real_gitdir.join("locked")).is_ok())
}

/// Safely resolve `(real_gitdir, common_dir)` for a linked worktree `.git` pointer file via
/// [`steve_confine::resolve_verified_linked_worktree`], enforcing `<common>/worktrees/<id>`,
/// `<common>/{HEAD,objects}`, consistent non-symlink `commondir`, and matching `gitdir` backlink.
fn parse_linked_gitdir(work_tree: &Path) -> Result<(PathBuf, PathBuf), Error> {
    steve_confine::resolve_verified_linked_worktree(work_tree)
        .map(|v| (v.real_gitdir, v.common_dir))
        .map_err(|err| match err {
            steve_confine::LinkedGitdirError::Unavailable(msg)
            | steve_confine::LinkedGitdirError::Invalid(msg) => Error::new(Code::Invalid, msg),
            steve_confine::LinkedGitdirError::Forbidden(msg) => Error::new(Code::Forbidden, msg),
        })
}

/// Result of verifying and removing an untrusted linked worktree directory.
pub(crate) enum LinkedWorktreeRemoval {
    Absent,
    Removed,
    Dirty(String),
    Failed(String),
}

/// Verifies that `worktree` is an existing, non-symlink, unlocked linked worktree belonging to
/// `repo` (never the main repository checkout, another repo, or a protected directory), returning
/// `(wt_canon, repo_common)`. Callers run this BEFORE reclaiming artifacts so invalid targets are
/// never modified.
pub(crate) fn verify_linked_worktree_identity(
    repo: &Path,
    worktree: &Path,
    ctx: HostGitContext<'_>,
) -> std::result::Result<(PathBuf, PathBuf), LinkedWorktreeRemoval> {
    match std::fs::symlink_metadata(worktree) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(LinkedWorktreeRemoval::Absent);
        }
        Err(e) => return Err(LinkedWorktreeRemoval::Failed(e.to_string())),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(LinkedWorktreeRemoval::Failed(
                "worktree path is not a real directory".into(),
            ));
        }
        Ok(_) => {}
    }
    if is_worktree_locked(worktree) {
        return Err(LinkedWorktreeRemoval::Failed("worktree is locked".into()));
    }
    let Ok(repo_canon) = repo.canonicalize() else {
        return Err(LinkedWorktreeRemoval::Failed(
            "repository directory unavailable".into(),
        ));
    };
    let Ok(wt_canon) = worktree.canonicalize() else {
        return Err(LinkedWorktreeRemoval::Failed(
            "worktree directory unavailable".into(),
        ));
    };
    if wt_canon == repo_canon {
        return Err(LinkedWorktreeRemoval::Failed(
            "cannot remove main repository worktree".into(),
        ));
    }
    let Some(repo_common) = common_git_dir(repo) else {
        return Err(LinkedWorktreeRemoval::Failed(
            "repository git directory unavailable".into(),
        ));
    };
    if !steve_confine::is_safe_linked_worktree_metadata_dir(&repo_common, ctx.homes, ctx.user_home)
        || !steve_confine::is_safe_host_git_metadata_dir(&wt_canon, ctx.homes, ctx.user_home)
    {
        return Err(LinkedWorktreeRemoval::Failed(
            "worktree or repository points into a protected, sensitive, or workspace-managed directory"
                .into(),
        ));
    }
    let dot_git = wt_canon.join(".git");
    match std::fs::symlink_metadata(&dot_git) {
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => {}
        _ => {
            return Err(LinkedWorktreeRemoval::Failed(
                "worktree .git must be a regular gitdir pointer file".into(),
            ));
        }
    }
    let (real_gitdir, wt_common) = match parse_linked_gitdir(&wt_canon) {
        Ok(pair) => pair,
        Err(err) => return Err(LinkedWorktreeRemoval::Failed(err.to_string())),
    };
    if !steve_confine::is_safe_linked_worktree_metadata_dir(&real_gitdir, ctx.homes, ctx.user_home)
        || !steve_confine::is_safe_linked_worktree_metadata_dir(
            &wt_common,
            ctx.homes,
            ctx.user_home,
        )
    {
        return Err(LinkedWorktreeRemoval::Failed(
            "git metadata points into a protected, sensitive, or workspace-managed directory"
                .into(),
        ));
    }
    if wt_common != repo_common
        || real_gitdir.parent() != Some(repo_common.join("worktrees").as_path())
    {
        return Err(LinkedWorktreeRemoval::Failed(
            "path is not a linked worktree of repository".into(),
        ));
    }
    Ok((wt_canon, repo_common))
}

fn remove_verified_linked_worktree(
    wt_canon: &Path,
    repo_common: PathBuf,
    ctx: HostGitContext<'_>,
    prune: impl FnOnce(PathBuf) -> Result<(), String>,
) -> LinkedWorktreeRemoval {
    match untrusted_dirty_check_mode(wt_canon, false, ctx.confine, ctx.homes, ctx.user_home) {
        Ok(true) => {
            return LinkedWorktreeRemoval::Dirty("worktree has modified or untracked files".into());
        }
        Err(err) => return LinkedWorktreeRemoval::Failed(err.to_string()),
        Ok(false) => {}
    }
    if let Err(err) = std::fs::remove_dir_all(wt_canon) {
        return LinkedWorktreeRemoval::Failed(err.to_string());
    }
    match prune(repo_common) {
        Ok(()) => LinkedWorktreeRemoval::Removed,
        Err(err) => LinkedWorktreeRemoval::Failed(err),
    }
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
    match verify_linked_worktree_identity(repo, worktree, ctx) {
        Ok((wt_canon, repo_common)) => {
            remove_verified_linked_worktree(&wt_canon, repo_common, ctx, prune)
        }
        Err(outcome) => outcome,
    }
}

/// Safely resolve `(work_tree, real_gitdir, common_dir)` for `dir` without invoking Git and
/// without following symlinked `.git`, `gitdir`, or `commondir`, refusing any path overlapping
/// protected/sealed Steve directories or sensitive `user_home` targets (plus
/// `<steve_home>/{worktrees,scratch}` and `<node_home>/{worktrees,scratch}` for linked pointers).
pub(crate) fn resolve_audited_repo_dirs_mode(
    dir: &Path,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
    require_standalone: bool,
) -> std::result::Result<(PathBuf, PathBuf, PathBuf), Error> {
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
        if !is_real_file_no_symlink(&dot_git.join("HEAD"))
            || !is_real_dir_no_symlink(&dot_git.join("objects"))
        {
            return Err(Error::new(
                Code::Forbidden,
                "repository .git directory must contain non-symlink HEAD file and objects directory",
            ));
        }
        if !steve_confine::is_safe_host_git_metadata_dir(&dot_git, homes, user_home) {
            return Err(Error::new(
                Code::Forbidden,
                "git metadata points into a protected or sensitive directory",
            ));
        }
        (dot_git.clone(), dot_git)
    } else if dot_meta.is_file() {
        if require_standalone {
            return Err(Error::new(
                Code::Invalid,
                "expected a standalone git repository",
            ));
        }
        let (real_gitdir, common_dir) = parse_linked_gitdir(&work_tree)?;
        if !steve_confine::is_safe_linked_worktree_metadata_dir(&real_gitdir, homes, user_home)
            || !steve_confine::is_safe_linked_worktree_metadata_dir(&common_dir, homes, user_home)
        {
            return Err(Error::new(
                Code::Forbidden,
                "linked worktree git metadata points into a protected, sensitive, or workspace-managed directory",
            ));
        }
        (real_gitdir, common_dir)
    } else {
        return Err(Error::new(Code::Invalid, "invalid .git entry"));
    };
    Ok((work_tree, real_gitdir, common_dir))
}

pub(crate) fn resolve_audited_repo_dirs(
    dir: &Path,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
) -> std::result::Result<(PathBuf, PathBuf, PathBuf), Error> {
    resolve_audited_repo_dirs_mode(dir, homes, user_home, false)
}

#[cfg(unix)]
fn sync_regular_file_in_parent_atomic(
    parent: &Path,
    dst: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    use std::ffi::CString;
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SYNC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct UnlinkAtGuard<'a> {
        dir_fd: &'a OwnedFd,
        name: CString,
        armed: bool,
    }

    impl Drop for UnlinkAtGuard<'_> {
        fn drop(&mut self) {
            if self.armed {
                unsafe { libc::unlinkat(self.dir_fd.as_raw_fd(), self.name.as_ptr(), 0) };
            }
        }
    }

    let parent_c = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| format!("invalid NUL in parent path {}", parent.display()))?;
    let parent_raw = unsafe {
        libc::open(
            parent_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if parent_raw < 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("open {}: {err}", parent.display()));
    }
    let parent_fd = unsafe { OwnedFd::from_raw_fd(parent_raw) };

    let file_name = dst
        .file_name()
        .ok_or_else(|| format!("missing file name for {}", dst.display()))?;
    let name_c = CString::new(file_name.as_bytes())
        .map_err(|_| format!("invalid NUL in destination {}", dst.display()))?;

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let stat_rc = unsafe {
        libc::fstatat(
            parent_fd.as_raw_fd(),
            name_c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    let mode: libc::mode_t = if stat_rc == 0 {
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(format!(
                "refusing to overwrite non-regular file {}",
                dst.display()
            ));
        }
        (st.st_mode & 0o777) as libc::mode_t
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(format!("stat {}: {err}", dst.display()));
        }
        0o644
    };

    let (tmp_c, mut tmp_file) = (|| -> Result<(CString, std::fs::File), String> {
        for _ in 0..SYNC_ATOMIC_TMP_ATTEMPTS {
            let seq = SYNC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp_name = format!(".steve-git-sync-{}-{seq}", std::process::id());
            let c = CString::new(tmp_name.as_bytes())
                .map_err(|_| "invalid NUL in sync temp name".to_string())?;
            let fd = unsafe {
                libc::openat(
                    parent_fd.as_raw_fd(),
                    c.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    mode as libc::c_uint,
                )
            };
            if fd >= 0 {
                return Ok((c, unsafe { std::fs::File::from_raw_fd(fd) }));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(format!(
                    "create sync temp file in {}: {err}",
                    parent.display()
                ));
            }
        }
        Err(format!(
            "exhausted unique sync temp file names in {}",
            parent.display()
        ))
    })()?;

    let mut guard = UnlinkAtGuard {
        dir_fd: &parent_fd,
        name: tmp_c.clone(),
        armed: true,
    };
    tmp_file
        .write_all(bytes)
        .map_err(|e| format!("write sync temp file: {e}"))?;
    tmp_file
        .sync_all()
        .map_err(|e| format!("sync temp file: {e}"))?;
    if unsafe { libc::fchmod(tmp_file.as_raw_fd(), mode) } != 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("chmod sync temp file: {err}"));
    }
    drop(tmp_file);
    if unsafe {
        libc::renameat(
            parent_fd.as_raw_fd(),
            tmp_c.as_ptr(),
            parent_fd.as_raw_fd(),
            name_c.as_ptr(),
        )
    } != 0
    {
        let err = std::io::Error::last_os_error();
        return Err(format!("atomically persist {}: {err}", dst.display()));
    }
    guard.armed = false;
    Ok(())
}

#[cfg(not(unix))]
fn sync_regular_file_in_parent_atomic(
    parent: &Path,
    dst: &Path,
    bytes: &[u8],
) -> Result<(), String> {
    use std::io::Write;
    match std::fs::symlink_metadata(dst) {
        Ok(dst_meta) => {
            if dst_meta.file_type().is_symlink() || !dst_meta.is_file() {
                return Err(format!(
                    "refusing to overwrite non-regular file {}",
                    dst.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("stat {}: {e}", dst.display())),
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".steve-git-sync-")
        .tempfile_in(parent)
        .map_err(|e| format!("create sync temp file in {}: {e}", parent.display()))?;
    tmp.write_all(bytes)
        .map_err(|e| format!("write sync temp file: {e}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|e| format!("sync temp file: {e}"))?;
    tmp.persist(dst)
        .map_err(|e| format!("atomically persist {}: {}", dst.display(), e.error))?;
    Ok(())
}

/// Atomically copy a non-symlink regular file `src` to `dst` while pinning the non-symlink parent
/// directory via `O_DIRECTORY | O_NOFOLLOW` and `openat`/`renameat` (Unix) so post-sandbox
/// metadata syncs (`HEAD`, `index`, `packed-refs`) never follow symlinks or parent swaps.
///
/// Split-index boundary: `AuditedShadowGitDir` symlinks pre-existing validated `sharedindex.<hash>`
/// regular files so Git can read split-index checkouts, omits `core.splitIndex` from the audited
/// config, and syncs back only `HEAD`, `index`, and `packed-refs` (never creating or promoting
/// newly minted `sharedindex.<hash>` companions).
pub(crate) fn sync_regular_file_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let src_meta =
        std::fs::symlink_metadata(src).map_err(|e| format!("stat {}: {e}", src.display()))?;
    if src_meta.file_type().is_symlink() || !src_meta.is_file() {
        return Err(format!("{} must be a regular file", src.display()));
    }
    let parent = dst
        .parent()
        .ok_or_else(|| format!("missing parent directory for {}", dst.display()))?;
    let parent_meta =
        std::fs::symlink_metadata(parent).map_err(|e| format!("stat {}: {e}", parent.display()))?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err(format!(
            "refusing to sync into symlinked or non-directory parent {}",
            parent.display()
        ));
    }
    let bytes = read_regular_file_capped(src, MAX_SYNC_GIT_METADATA_BYTES)?;
    sync_regular_file_in_parent_atomic(parent, dst, &bytes)
}

/// Sync `<shadow>/packed-refs` back to `<common_dir>/packed-refs` when Git wrote or unlinked
/// `packed-refs` inside the shadow directory (no-op when the symlink remained untouched).
pub(crate) fn sync_shadow_packed_refs(shadow: &AuditedShadowGitDir) -> Result<(), String> {
    let shadow_pr = shadow.shadow_dir.join("packed-refs");
    let common_pr = shadow.common_dir.join("packed-refs");
    match std::fs::symlink_metadata(&shadow_pr) {
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => {
            sync_regular_file_atomic(&shadow_pr, &common_pr)
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(m) = std::fs::symlink_metadata(&common_pr)
                && !m.file_type().is_symlink()
                && m.is_file()
            {
                std::fs::remove_file(&common_pr)
                    .map_err(|err| format!("remove {}: {err}", common_pr.display()))?;
            }
            Ok(())
        }
        Err(e) => Err(format!("stat {}: {e}", shadow_pr.display())),
    }
}

/// Temporary self-contained `GIT_DIR` stored exclusively under protected `<node_home>/staging/`
/// and populated solely with an audited config and links to verified non-symlink Git metadata
/// (`objects`, `refs`, `logs`, `worktrees`, `packed-refs`, `HEAD`, `index`, companion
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
    pub(crate) fn dir(&self) -> &Path {
        &self.shadow_dir
    }

    pub(crate) fn build_for_repo(
        dir: &Path,
        homes: (&Path, &Path),
        user_home: Option<&Path>,
    ) -> std::result::Result<Self, Error> {
        Self::build_for_repo_with_options(dir, homes, user_home, ShadowBuildOptions::default())
    }

    pub(crate) fn build_for_repo_with_options(
        dir: &Path,
        homes: (&Path, &Path),
        user_home: Option<&Path>,
        opts: ShadowBuildOptions,
    ) -> std::result::Result<Self, Error> {
        let (work_tree, real_gitdir, common_dir) =
            resolve_audited_repo_dirs_mode(dir, homes, user_home, opts.require_standalone)?;
        let node_home = homes.1;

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
        let safe_config =
            build_audited_git_config_with(&String::from_utf8_lossy(&config_bytes), opts);
        let head_bytes =
            read_regular_file_capped(&real_gitdir.join("HEAD"), MAX_AUDIT_GIT_CONFIG_BYTES)
                .map_err(|e| Error::new(Code::Forbidden, e))?;

        // Store the audited shadow dir strictly inside `NODE_PROTECTED` `<node_home>/staging/` so
        // same-UID sandboxed sessions can never race or replace `shadow_dir/config`.
        let staging_root = ensure_protected_node_subdir(node_home, NODE_STAGING_DIR)?;
        let tmp = tempfile::Builder::new()
            .prefix(".steve-git-audit-")
            .tempdir_in(&staging_root)
            .map_err(|e| Error::new(Code::Internal, format!("create shadow git dir: {e}")))?;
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

        if opts.ensure_worktrees_dir {
            let wt_meta_dir = common_dir.join("worktrees");
            if let Ok(m) = std::fs::symlink_metadata(&wt_meta_dir) {
                if m.file_type().is_symlink() || !m.is_dir() {
                    return Err(Error::new(
                        Code::Forbidden,
                        "worktrees metadata path must be a real directory",
                    ));
                }
            } else {
                std::fs::create_dir_all(&wt_meta_dir).map_err(|e| {
                    Error::new(Code::Internal, format!("create worktrees dir: {e}"))
                })?;
            }
        }
        link_dir(&common_dir.join("objects"), &shadow_dir.join("objects"))?;
        link_dir(&common_dir.join("refs"), &shadow_dir.join("refs"))?;
        link_optional_dir(&common_dir.join("logs"), &shadow_dir.join("logs"))?;
        link_optional_dir(&common_dir.join("worktrees"), &shadow_dir.join("worktrees"))?;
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
#[derive(Clone, Copy)]
pub struct HostGitContext<'a> {
    pub confine: &'a steve_confine::Confine,
    pub homes: (&'a Path, &'a Path),
    pub user_home: Option<&'a Path>,
    pub roots: Option<&'a [Root]>,
}

pub(crate) use steve_confine::HostGitConfine;

/// Closed-set outcome label for `steve_node_host_git_total{outcome=...}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostGitOutcome {
    /// Git exited normally with status `0`.
    Ok,
    /// Git exited normally with a non-zero exit code (e.g. `merge-base --is-ancestor`,
    /// `rev-parse --verify --quiet`, `config --get`, or a rebase conflict).
    NonZero,
    /// Rejected before spawning Git due to invalid input, untrusted repository layout, or
    /// disallowed remote policy (`Code::Invalid` or `Code::Forbidden`).
    Rejected,
    /// Refused by the host-side Git confinement wrapper (`HostGitConfineError`).
    Refused,
    /// Steve-side or process execution failure (resolve/spawn/pipe/journal IO error, Node
    /// shutdown, lock wait timeout, command timeout/cancellation, or signal termination).
    Error,
}

impl HostGitOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NonZero => "nonzero",
            Self::Rejected => "rejected",
            Self::Refused => "refused",
            Self::Error => "error",
        }
    }

    pub(crate) fn from_exit_status(status: std::process::ExitStatus) -> Self {
        match status.code() {
            Some(0) => Self::Ok,
            Some(_) => Self::NonZero,
            None => Self::Error,
        }
    }

    pub(crate) fn from_api_error(err: &Error) -> Self {
        match err.code {
            Code::Invalid | Code::Forbidden => Self::Rejected,
            _ => Self::Error,
        }
    }
}

pub(crate) fn record_host_git_metrics(
    op: &'static str,
    outcome: HostGitOutcome,
    confine: HostGitConfine,
    started: std::time::Instant,
) {
    metrics::counter!(
        "steve_node_host_git_total",
        "op" => op,
        "outcome" => outcome.as_str(),
        "confine" => confine.as_str(),
    )
    .increment(1);
    metrics::histogram!("steve_node_host_git_seconds", "op" => op)
        .record(started.elapsed().as_secs_f64());
}

/// Run a fixed read-only Git probe against an Agent-writable working tree using both:
/// 1. [`AuditedShadowGitDir`] (inside `<node_home>/staging/`, strict allowlisted config, no
///    untrusted `.git/config`, no `info/attributes`, no `hooks/`, symlinked `.git` refused), and
/// 2. [`steve_confine::Confine::wrap_readonly_host_git`] (read-only, no-network OS sandbox when
///    available, hiding Steve/Node control planes and sensitive user-home directories; runs
///    unconfined with a warning log and metric label when unavailable).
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
        match discover_git_root_within(dir, ctx.roots, Some(ctx.homes)) {
            Ok(Some(r)) => r,
            Ok(None) => {
                record_host_git_metrics(
                    op,
                    HostGitOutcome::Rejected,
                    HostGitConfine::None,
                    started,
                );
                return Err(Error::new(Code::Invalid, "not a git repository"));
            }
            Err(e) => {
                record_host_git_metrics(
                    op,
                    HostGitOutcome::from_api_error(&e),
                    HostGitConfine::None,
                    started,
                );
                return Err(e);
            }
        }
    };
    let shadow = match AuditedShadowGitDir::build_for_repo_with_options(
        &repo_root,
        ctx.homes,
        ctx.user_home,
        ShadowBuildOptions {
            require_standalone,
            ..Default::default()
        },
    ) {
        Ok(s) => s,
        Err(e) => {
            record_host_git_metrics(
                op,
                HostGitOutcome::from_api_error(&e),
                HostGitConfine::None,
                started,
            );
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
        record_host_git_metrics(op, HostGitOutcome::Error, HostGitConfine::None, started);
        Error::new(Code::Internal, format!("{op}: {e}"))
    })?;
    let wrapped = match ctx.confine.wrap_readonly_host_git(
        git_bin,
        std::mem::take(&mut full_args),
        &readable,
        Some(&shadow.shadow_dir),
        Some(&shadow.work_tree),
        ctx.user_home,
    ) {
        Ok(w) => w,
        Err(e) => {
            record_host_git_metrics(
                op,
                HostGitOutcome::Refused,
                HostGitConfine::Confined,
                started,
            );
            return Err(record_host_git_security_refusal(&e));
        }
    };
    warn_if_host_git_unconfined(op, &wrapped);
    let confine_label = wrapped.confine_label();
    let program = steve_runtime::process::resolve_program(
        wrapped.program.as_os_str(),
        path_env.as_deref(),
        None,
    )
    .map_err(|e| {
        record_host_git_metrics(op, HostGitOutcome::Error, confine_label, started);
        Error::new(Code::Internal, format!("{op}: {e}"))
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
        Err(
            e @ (steve_runtime::process::CommandError::TimedOut { .. }
            | steve_runtime::process::CommandError::PipeDrainTimedOut { .. }),
        ) => {
            record_host_git_metrics(op, HostGitOutcome::Error, confine_label, started);
            return Err(Error::new(Code::Timeout, format!("{op}: {e}")));
        }
        Err(e) => {
            record_host_git_metrics(op, HostGitOutcome::Error, confine_label, started);
            return Err(Error::new(Code::Internal, format!("{op}: {e}")));
        }
    };
    record_host_git_metrics(
        op,
        HostGitOutcome::from_exit_status(out.status),
        confine_label,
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
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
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
/// --ignore-submodules=all`), isolating repository config inside an audited shadow `GIT_DIR` and
/// wrapping execution inside a read-only no-network OS sandbox when available (running unconfined
/// when unavailable).
pub(crate) fn untrusted_dirty_check_mode(
    dir: &Path,
    require_standalone: bool,
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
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
/// sandbox when available (running unconfined when unavailable).
pub fn untrusted_dirty_check(
    dir: &Path,
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
) -> ApiResult<bool> {
    untrusted_dirty_check_mode(dir, true, confine, homes, user_home)
}

/// Safely check whether an untrusted standalone Git checkout at `dir` has local commits not yet
/// reachable from any remote-tracking ref under `refs/remotes/origin`, using
/// [`AuditedShadowGitDir`] + read-only no-network OS sandbox when available (running unconfined
/// when unavailable). Refuses symlinked `.git` and linked worktrees (`require_standalone = true`).
pub fn untrusted_has_unpushed_commits(
    dir: &Path,
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
) -> ApiResult<bool> {
    let branches_out = run_untrusted_readonly_git(
        "untrusted_unpushed_check",
        dir,
        &[
            "rev-list",
            "--max-count=1",
            "--branches",
            "--not",
            "--remotes=origin",
        ],
        true,
        confine,
        homes,
        user_home,
        None,
        UNTRUSTED_DIRTY_TIMEOUT,
        REPO_ACCESS_LOCAL_GIT_OUTPUT_CAP,
    )?;
    if !branches_out.iter().all(u8::is_ascii_whitespace) {
        return Ok(true);
    }
    let head_out = run_untrusted_readonly_git_raw(
        "untrusted_unpushed_head",
        dir,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        true,
        steve_runtime::process::BoundedStdin::Null,
        HostGitContext {
            confine,
            homes,
            user_home,
            roots: None,
        },
        UNTRUSTED_DIRTY_TIMEOUT,
        REPO_ACCESS_LOCAL_GIT_OUTPUT_CAP,
    )?;
    if !head_out.status.success() {
        return Ok(false);
    }
    let detached_out = run_untrusted_readonly_git(
        "untrusted_unpushed_detached",
        dir,
        &[
            "rev-list",
            "--max-count=1",
            "HEAD",
            "--not",
            "--remotes=origin",
        ],
        true,
        confine,
        homes,
        user_home,
        None,
        UNTRUSTED_DIRTY_TIMEOUT,
        REPO_ACCESS_LOCAL_GIT_OUTPUT_CAP,
    )?;
    Ok(!detached_out.iter().all(u8::is_ascii_whitespace))
}

/// Safely read `HEAD` (`git rev-parse HEAD`) for an untrusted workspace directory (including
/// repository subdirectories within allowed `roots`) using [`AuditedShadowGitDir`] and a
/// read-only no-network OS sandbox when available (running unconfined when unavailable). Returns
/// `Ok(None)` when no repository exists within bounds; refuses symlinked `.git` with `Forbidden`.
#[allow(clippy::too_many_arguments)]
pub fn untrusted_head_of_within(
    dir: &Path,
    roots: Option<&[Root]>,
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
    timeout: std::time::Duration,
    max_output_bytes: usize,
) -> ApiResult<Option<String>> {
    let Some(repo_root) = discover_git_root_within(dir, roots, Some(homes))? else {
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
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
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

/// Bounded timeout and output cap for local untrusted Git verification probes.
const REPO_ACCESS_LOCAL_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const REPO_ACCESS_LOCAL_GIT_OUTPUT_CAP: usize = 4 * 1024;
/// Bounded timeout and output cap for read-only remote `git ls-remote` access checks.
const REMOTE_GIT_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const REMOTE_GIT_CHECK_OUTPUT_CAP: usize = 64 * 1024;
const REMOTE_GIT_CHECK_READ_BUF_BYTES: usize = 4096;
const GIT_LS_REMOTE_EXIT_NO_MATCH: i32 = 2;
const HTTP_UNAUTHORIZED: u16 = 401;
const HTTP_FORBIDDEN: u16 = 403;
const HTTP_NOT_FOUND: u16 = 404;

/// Length of hex SHA-256 prefix used for protected bare mirror directory names under `mirrors/`.
pub const MIRROR_KEY_HEX_LEN: usize = 24;
/// Bounded timeouts and output cap for protected bare mirror clone/fetch and standalone checkouts.
const REMOTE_MIRROR_CLONE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const REMOTE_MIRROR_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
const LOCAL_MIRROR_CHECKOUT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const REMOTE_MIRROR_OUTPUT_CAP: usize = 128 * 1024;

/// Deterministic protected bare mirror path `<node_home>/mirrors/<sha256[..24]>.git` for a trimmed
/// remote URL so lock keys and mirror directories always align.
pub fn remote_mirror_path(node_home: &Path, remote_url: &str) -> PathBuf {
    let hash = hex::encode(sha2::Sha256::digest(remote_url.trim().as_bytes()));
    node_home
        .join(NODE_MIRRORS_DIR)
        .join(format!("{}.git", &hash[..MIRROR_KEY_HEX_LEN]))
}

/// Validate `PrepareKind::RemoteGit` arguments (remote URL / absolute local path, branch,
/// optional base, and `STEVE_FORBID_REAL_HOSTS` guard), aligned with `check_repo_access`.
/// Returns `(validated_url, validated_branch, validated_base)`.
pub fn validate_remote_git_prepare(
    remote_url: &str,
    branch: &str,
    base: Option<&str>,
) -> ApiResult<(String, String, Option<String>)> {
    let forbid_real_hosts = std::env::var("STEVE_FORBID_REAL_HOSTS").as_deref() == Ok("1");
    let remote = crate::project_setup::Remote::new(remote_url.to_owned()).map_err(|_| {
        Error::new(
            Code::Invalid,
            "invalid git remote url or non-absolute local path",
        )
    })?;
    if !crate::git::target_allowed(forbid_real_hosts, remote.as_str()) {
        return Err(Error::new(
            Code::Unavailable,
            "remote git host is blocked when real hosts are forbidden",
        ));
    }
    let branch = steve_node_api::validate_git_branch(branch)
        .map_err(|_| Error::new(Code::Invalid, "invalid git branch name"))?;
    let base = match base {
        Some(b) => Some(
            steve_node_api::validate_git_branch(b)
                .map_err(|_| Error::new(Code::Invalid, "invalid git base branch name"))?,
        ),
        None => None,
    };
    Ok((remote.as_str().to_owned(), branch, base))
}

/// Prepare a standalone Git checkout for `PrepareKind::RemoteGit` inside `<node_home>/worktrees/`.
///
/// Security invariants:
/// - Bare mirror operations (`clone`, `fetch`, `ls-remote`) run inside `<node_home>/mirrors/` and
///   `<node_home>/staging/` with audited minimal mirror config, no hooks, [`HOST_GIT_SAFE_CONFIG`]
///   (`protocol.ext.allow=never`, no prompts or HTTP redirects), and errors mapped through
///   [`classify_remote_git_stderr`].
/// - The checkout is staged inside `NODE_PROTECTED` `<node_home>/staging/.wt-stage-*` via
///   `git clone --no-hardlinks --no-checkout` (standalone `.git`, zero shared commondir to
///   `mirrors/`), switches `origin` to `remote_url`, checks out `branch` with safe isolated config,
///   and atomically publishes to `worktrees/<name>`.
#[allow(clippy::too_many_arguments)]
pub fn prepare_remote_git_workspace(
    node_home: &Path,
    op: &OperationId,
    name: &str,
    remote_url: &str,
    branch: &str,
    base: Option<&str>,
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
) -> ApiResult<(PathBuf, String)> {
    let started = std::time::Instant::now();
    let (url, branch, base) = match validate_remote_git_prepare(remote_url, branch, base) {
        Ok(v) => v,
        Err(e) => {
            record_host_git_metrics(
                "remote_mirror",
                HostGitOutcome::from_api_error(&e),
                HostGitConfine::None,
                started,
            );
            return Err(e);
        }
    };

    let target = node_home.join("worktrees").join(name);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            record_host_git_metrics(
                "remote_mirror",
                HostGitOutcome::Rejected,
                HostGitConfine::None,
                started,
            );
            return Err(Error::new(
                Code::Forbidden,
                "workspace target cannot be a symlink",
            ));
        }
        // Idempotent adopt: require standalone `.git` directory (reject symlinked `.git` or linked worktree).
        match run_untrusted_readonly_git(
            "remote_git_adopt_verify",
            &target,
            &["rev-parse", "--is-inside-work-tree"],
            true,
            confine,
            homes,
            user_home,
            None,
            REPO_ACCESS_LOCAL_GIT_TIMEOUT,
            REPO_ACCESS_LOCAL_GIT_OUTPUT_CAP,
        ) {
            Ok(stdout) if String::from_utf8_lossy(&stdout).trim() == "true" => {
                record_host_git_metrics(
                    "remote_mirror",
                    HostGitOutcome::Ok,
                    HostGitConfine::None,
                    started,
                );
                return Ok((target, branch));
            }
            Ok(_) => {
                record_host_git_metrics(
                    "remote_mirror",
                    HostGitOutcome::Rejected,
                    HostGitConfine::None,
                    started,
                );
                return Err(Error::new(
                    Code::Conflict,
                    "existing workspace directory is not a standalone git checkout",
                ));
            }
            Err(e) => {
                record_host_git_metrics(
                    "remote_mirror",
                    HostGitOutcome::from_api_error(&e),
                    HostGitConfine::None,
                    started,
                );
                return Err(e);
            }
        }
    }

    let mirror = match ensure_remote_mirror(node_home, op, &url) {
        Ok(m) => m,
        Err(e) => {
            record_host_git_metrics(
                "remote_mirror",
                HostGitOutcome::from_api_error(&e),
                HostGitConfine::None,
                started,
            );
            return Err(e);
        }
    };

    match checkout_standalone_from_mirror(
        node_home,
        op,
        &mirror,
        &url,
        &target,
        &branch,
        base.as_deref(),
    ) {
        Ok(actual_branch) => {
            record_host_git_metrics(
                "remote_mirror",
                HostGitOutcome::Ok,
                HostGitConfine::None,
                started,
            );
            Ok((target, actual_branch))
        }
        Err(e) => {
            record_host_git_metrics(
                "remote_mirror",
                HostGitOutcome::from_api_error(&e),
                HostGitConfine::None,
                started,
            );
            Err(e)
        }
    }
}

fn classify_remote_git_api_error(stderr: &str) -> Error {
    let classified = classify_remote_git_stderr(stderr);
    let msg = classified
        .detail
        .unwrap_or_else(|| "remote git operation failed".to_owned());
    let code = match classified.reason {
        Some(RepoAccessFailureCode::AuthFailed) => Code::Forbidden,
        Some(RepoAccessFailureCode::RepoNotFound) => Code::Invalid,
        Some(RepoAccessFailureCode::Timeout) => Code::Timeout,
        Some(RepoAccessFailureCode::NetworkError) => Code::Unavailable,
        _ => Code::Internal,
    };
    Error::new(code, msg)
}

fn run_hardened_remote_git(
    cwd: &Path,
    git_dir: Option<&Path>,
    args: &[&str],
    timeout: std::time::Duration,
    op_label: &'static str,
) -> ApiResult<Vec<u8>> {
    let started = std::time::Instant::now();
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .env("GIT_CONFIG_PARAMETERS", "")
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("LC_ALL", "C")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_TRACE2", "0")
        .env("GIT_TRACE2_EVENT", "0")
        .env("GIT_TRACE2_PERF", "0");
    for key in REMOTE_GIT_STRIP_ENV {
        cmd.env_remove(key);
    }
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy();
        if key.starts_with("GIT_TRACE") || key == "GIT_CURL_VERBOSE" {
            cmd.env_remove(name);
        }
    }
    if let Some(dir) = git_dir {
        cmd.env("GIT_DIR", dir);
    } else {
        cmd.env("GIT_DIR", cwd.join(".unused-steve-git-dir"));
    }
    cmd.args(HOST_GIT_SAFE_CONFIG);
    cmd.args(args);
    let out = match steve_runtime::process::run_bounded(
        &mut cmd,
        op_label,
        steve_runtime::process::BoundedOptions {
            max_output_bytes: REMOTE_MIRROR_OUTPUT_CAP,
            ..steve_runtime::process::BoundedOptions::capture(op_label, timeout)
        },
    ) {
        Ok(o) => o,
        Err(
            e @ (steve_runtime::process::CommandError::TimedOut { .. }
            | steve_runtime::process::CommandError::PipeDrainTimedOut { .. }),
        ) => {
            record_host_git_metrics(
                op_label,
                HostGitOutcome::Error,
                HostGitConfine::None,
                started,
            );
            return Err(Error::new(Code::Timeout, format!("{op_label}: {e}")));
        }
        Err(e) => {
            record_host_git_metrics(
                op_label,
                HostGitOutcome::Error,
                HostGitConfine::None,
                started,
            );
            return Err(Error::new(Code::Internal, format!("{op_label}: {e}")));
        }
    };
    record_host_git_metrics(
        op_label,
        HostGitOutcome::from_exit_status(out.status),
        HostGitConfine::None,
        started,
    );
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(classify_remote_git_api_error(&stderr));
    }
    Ok(out.stdout)
}

fn run_isolated_local_git_raw(
    cwd: &Path,
    args: &[&str],
    allow_file_protocol: bool,
    op_label: &'static str,
) -> ApiResult<std::process::Output> {
    let started = std::time::Instant::now();
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_CONFIG_PARAMETERS", "")
        .env("GIT_CONFIG_COUNT", "0")
        .env(
            "GIT_ALLOW_PROTOCOL",
            if allow_file_protocol { "file" } else { "" },
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("LC_ALL", "C");
    for key in HOST_GIT_STRIP_ENV {
        cmd.env_remove(key);
    }
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy();
        if key.starts_with("GIT_TRACE") || key == "GIT_CURL_VERBOSE" {
            cmd.env_remove(name);
        }
    }
    cmd.args(LOCAL_ISOLATED_SAFE_CONFIG);
    cmd.args(args);
    let out = match steve_runtime::process::run_bounded(
        &mut cmd,
        op_label,
        steve_runtime::process::BoundedOptions {
            max_output_bytes: REMOTE_MIRROR_OUTPUT_CAP,
            ..steve_runtime::process::BoundedOptions::capture(
                op_label,
                LOCAL_MIRROR_CHECKOUT_TIMEOUT,
            )
        },
    ) {
        Ok(o) => o,
        Err(
            e @ (steve_runtime::process::CommandError::TimedOut { .. }
            | steve_runtime::process::CommandError::PipeDrainTimedOut { .. }),
        ) => {
            record_host_git_metrics(
                op_label,
                HostGitOutcome::Error,
                HostGitConfine::None,
                started,
            );
            return Err(Error::new(Code::Timeout, format!("{op_label}: {e}")));
        }
        Err(e) => {
            record_host_git_metrics(
                op_label,
                HostGitOutcome::Error,
                HostGitConfine::None,
                started,
            );
            return Err(Error::new(Code::Internal, format!("{op_label}: {e}")));
        }
    };
    record_host_git_metrics(
        op_label,
        HostGitOutcome::from_exit_status(out.status),
        HostGitConfine::None,
        started,
    );
    Ok(out)
}

fn run_isolated_local_git(
    cwd: &Path,
    args: &[&str],
    allow_file_protocol: bool,
    op_label: &'static str,
) -> ApiResult<Vec<u8>> {
    let out = run_isolated_local_git_raw(cwd, args, allow_file_protocol, op_label)?;
    if !out.status.success() {
        return Err(Error::new(
            Code::Internal,
            format!("{op_label} failed with exit status {:?}", out.status.code()),
        ));
    }
    Ok(out.stdout)
}

fn ensure_remote_mirror(
    node_home: &Path,
    op: &OperationId,
    remote_url: &str,
) -> ApiResult<PathBuf> {
    let _mirrors_dir = ensure_protected_node_subdir(node_home, NODE_MIRRORS_DIR)?;
    let mirror = remote_mirror_path(node_home, remote_url);
    let staging_root = ensure_protected_node_subdir(node_home, NODE_STAGING_DIR)?;

    if let Ok(meta) = std::fs::symlink_metadata(&mirror) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(Error::new(
                Code::Forbidden,
                "protected mirror entry cannot be a symlink or file",
            ));
        }
        sanitize_mirror_config(&mirror)?;
        run_hardened_remote_git(
            &staging_root,
            Some(&mirror),
            &[
                "fetch",
                "--prune",
                "--",
                remote_url,
                "+refs/heads/*:refs/heads/*",
            ],
            REMOTE_MIRROR_FETCH_TIMEOUT,
            "remote_mirror_fetch",
        )?;
        // Refresh bare mirror HEAD when remote default branch changed.
        if let Ok(symref_out) = run_hardened_remote_git(
            &staging_root,
            None,
            &["ls-remote", "--symref", "--", remote_url, "HEAD"],
            REMOTE_GIT_CHECK_TIMEOUT,
            "remote_mirror_head",
        ) && let Some(default_branch) = parse_ls_remote_head_branch(&symref_out)
        {
            let target_ref = format!("refs/heads/{default_branch}");
            let _ = run_isolated_local_git(
                &mirror,
                &[
                    "--git-dir",
                    mirror.to_str().unwrap_or("."),
                    "symbolic-ref",
                    "HEAD",
                    &target_ref,
                ],
                false,
                "remote_mirror_set_head",
            );
        }
        return Ok(mirror);
    }

    let stage = prepare_staging_path(node_home, op)?;
    let stage_str = stage
        .to_str()
        .ok_or_else(|| Error::new(Code::Internal, "non-UTF-8 staging path"))?;
    let clone_res = run_hardened_remote_git(
        &staging_root,
        None,
        &[
            "-c",
            "init.defaultRefFormat=files",
            "clone",
            "--bare",
            "--no-tags",
            "--template=",
            "--",
            remote_url,
            stage_str,
        ],
        REMOTE_MIRROR_CLONE_TIMEOUT,
        "remote_mirror_clone",
    );
    if let Err(e) = clone_res {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e);
    }
    if let Err(e) = sanitize_mirror_config(&stage) {
        let _ = std::fs::remove_dir_all(&stage);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&stage, &mirror) {
        let _ = std::fs::remove_dir_all(&stage);
        if std::fs::symlink_metadata(&mirror)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
        {
            sanitize_mirror_config(&mirror)?;
            return Ok(mirror);
        }
        return Err(Error::new(
            Code::Internal,
            format!("publish bare mirror: {e}"),
        ));
    }
    Ok(mirror)
}

/// Clone a standalone working tree from an already-sanitized bare `mirror` inside
/// `<node_home>/staging/.wt-stage-*`, switch `origin` to `remote_url`, checkout `branch` from
/// `base` (or default branch), and atomically rename into `target`.
///
/// The resulting working tree has its own standalone `.git` directory and NEVER shares `commondir`
/// with `mirror`, preventing sandboxed agents from modifying mirror config.
pub fn checkout_standalone_from_mirror(
    node_home: &Path,
    op: &OperationId,
    mirror: &Path,
    remote_url: &str,
    target: &Path,
    branch: &str,
    base: Option<&str>,
) -> ApiResult<String> {
    sanitize_mirror_config(mirror)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| Error::new(Code::Internal, format!("create worktrees dir: {e}")))?;
    }
    let stage = prepare_staging_path(node_home, op)?;
    let staging_root = stage
        .parent()
        .ok_or_else(|| Error::new(Code::Internal, "missing staging parent"))?;
    let mirror_str = mirror
        .to_str()
        .ok_or_else(|| Error::new(Code::Internal, "non-UTF-8 mirror path"))?;
    let stage_str = stage
        .to_str()
        .ok_or_else(|| Error::new(Code::Internal, "non-UTF-8 staging path"))?;

    let res = (|| -> ApiResult<String> {
        run_isolated_local_git(
            staging_root,
            &[
                "clone",
                "--no-hardlinks",
                "--no-checkout",
                "--template=",
                "--",
                mirror_str,
                stage_str,
            ],
            true,
            "remote_checkout_clone",
        )?;
        // Never leave the protected mirror filesystem path inside the Agent-visible checkout's origin.
        run_isolated_local_git(
            &stage,
            &["remote", "set-url", "--", "origin", remote_url],
            false,
            "remote_checkout_set_url",
        )?;
        let start_ref = resolve_standalone_start_ref(&stage, branch, base)?;
        match start_ref {
            Some(ref r) => {
                run_isolated_local_git(
                    &stage,
                    &["checkout", "-B", branch, r, "--"],
                    false,
                    "remote_checkout_branch",
                )?;
            }
            None => {
                // Empty remote repository with no commits yet.
                run_isolated_local_git(
                    &stage,
                    &["checkout", "--orphan", branch],
                    false,
                    "remote_checkout_orphan",
                )?;
            }
        }
        std::fs::rename(&stage, target)
            .map_err(|e| Error::new(Code::Internal, format!("publish checkout: {e}")))?;
        Ok(branch.to_owned())
    })();

    if res.is_err() {
        let _ = std::fs::remove_dir_all(&stage);
    }
    res
}

fn resolve_standalone_start_ref(
    stage: &Path,
    branch: &str,
    base: Option<&str>,
) -> ApiResult<Option<String>> {
    let ref_exists = |r: &str| {
        run_isolated_local_git_raw(
            stage,
            &["rev-parse", "--verify", "--quiet", r],
            false,
            "remote_checkout_ref_check",
        )
        .is_ok_and(|out| out.status.success())
    };
    let branch_remote = format!("refs/remotes/origin/{branch}");
    if ref_exists(&branch_remote) {
        return Ok(Some(branch_remote));
    }
    if let Some(b) = base {
        let base_remote = format!("refs/remotes/origin/{b}");
        if ref_exists(&base_remote) {
            return Ok(Some(base_remote));
        }
        return Err(Error::new(
            Code::Invalid,
            "requested base branch does not exist on remote repository",
        ));
    }
    for candidate in [
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ] {
        if ref_exists(candidate) {
            return Ok(Some(candidate.to_owned()));
        }
    }
    let refs = run_isolated_local_git(
        stage,
        &["for-each-ref", "--format=%(refname)", "refs/remotes/origin"],
        false,
        "remote_checkout_list_refs",
    )?;
    let first = String::from_utf8_lossy(&refs)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.ends_with("/HEAD"))
        .map(str::to_owned);
    Ok(first)
}

/// Safely verify whether `dir` is a readable Git working tree without parsing untrusted
/// `.git/config`, hooks, or attributes and while refusing symlinked `.git`.
/// Returns `Ok(false)` when `.git` is absent, `Ok(true)` when verified, and `Err(Forbidden)` on
/// symlink or escape attempts.
pub fn verify_untrusted_git_repo(
    dir: &Path,
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
) -> ApiResult<bool> {
    match std::fs::symlink_metadata(dir.join(".git")) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Error::new(
                Code::Forbidden,
                "symlinked .git directory is forbidden",
            ));
        }
        Ok(meta) if meta.is_dir() || meta.is_file() => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(Error::new(
                Code::Internal,
                format!("cannot inspect .git: {e}"),
            ));
        }
    }
    let stdout = run_untrusted_readonly_git(
        "repo_access_git_verify",
        dir,
        &["rev-parse", "--is-inside-work-tree"],
        false,
        confine,
        homes,
        user_home,
        None,
        REPO_ACCESS_LOCAL_GIT_TIMEOUT,
        REPO_ACCESS_LOCAL_GIT_OUTPUT_CAP,
    )?;
    Ok(String::from_utf8_lossy(&stdout).trim() == "true")
}

/// Read-only, non-interactive `git ls-remote` check using the Node's own OS authentication context
/// (keychain, credential helper, SSH agent) without touching or trusting any project repository
/// config. Raw git stderr is classified into typed codes and never returned verbatim.
pub async fn check_remote_git_access(
    node_home: &Path,
    remote_url: &str,
    branch: Option<&str>,
) -> CheckRepoAccessResponse {
    let started = std::time::Instant::now();
    let (outcome, resp) = check_remote_git_access_inner(node_home, remote_url, branch).await;
    record_host_git_metrics(
        "repo_access_remote_check",
        outcome,
        HostGitConfine::None,
        started,
    );
    resp
}

pub(crate) fn sanitize_remote_git_command(cmd: &mut tokio::process::Command) {
    for key in REMOTE_GIT_STRIP_ENV {
        cmd.env_remove(key);
    }
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy();
        if key.starts_with("GIT_TRACE") || key == "GIT_CURL_VERBOSE" {
            cmd.env_remove(name);
        }
    }
    cmd.env("GIT_CONFIG_PARAMETERS", "")
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("LC_ALL", "C")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_TRACE2", "0")
        .env("GIT_TRACE2_EVENT", "0")
        .env("GIT_TRACE2_PERF", "0");
}

pub(crate) fn create_staging_tempdir_in_home(
    node_home: &Path,
    prefix: &str,
) -> ApiResult<tempfile::TempDir> {
    let staging_root = ensure_protected_node_subdir(node_home, NODE_STAGING_DIR)?;
    let tmp = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&staging_root)
        .map_err(|e| Error::new(Code::Internal, format!("create staging dir: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700));
    }
    Ok(tmp)
}

async fn check_remote_git_access_inner(
    node_home: &Path,
    remote_url: &str,
    branch: Option<&str>,
) -> (HostGitOutcome, CheckRepoAccessResponse) {
    let forbid_real_hosts = std::env::var("STEVE_FORBID_REAL_HOSTS").as_deref() == Ok("1");
    let Ok(remote) = crate::project_setup::Remote::new(remote_url.to_owned()) else {
        return (
            HostGitOutcome::Rejected,
            CheckRepoAccessResponse::denied(
                RepoAccessFailureCode::InvalidTarget,
                "invalid git remote url or non-absolute local path",
            ),
        );
    };
    if !crate::git::target_allowed(forbid_real_hosts, remote.as_str()) {
        return (
            HostGitOutcome::Rejected,
            CheckRepoAccessResponse::error(
                RepoAccessFailureCode::NetworkError,
                "remote git host is blocked when real hosts are forbidden",
            ),
        );
    }
    let branch = match branch.filter(|b| !b.trim().is_empty()) {
        Some(raw) => match crate::project_setup::Branch::new(raw.to_owned()) {
            Ok(b) => Some(b),
            Err(_) => {
                return (
                    HostGitOutcome::Rejected,
                    CheckRepoAccessResponse::denied(
                        RepoAccessFailureCode::InvalidTarget,
                        "invalid git branch name",
                    ),
                );
            }
        },
        None => None,
    };

    let tmp = match create_staging_tempdir_in_home(node_home, ".steve-git-check-") {
        Ok(t) => t,
        Err(e) if e.code == Code::Forbidden => {
            return (
                HostGitOutcome::from_api_error(&e),
                CheckRepoAccessResponse::error(
                    RepoAccessFailureCode::OutsideRoots,
                    "protected node staging directory is invalid",
                ),
            );
        }
        Err(e) => {
            return (
                HostGitOutcome::from_api_error(&e),
                CheckRepoAccessResponse::error(
                    RepoAccessFailureCode::Unknown,
                    "cannot prepare temporary check directory",
                ),
            );
        }
    };

    let mut cmd = tokio::process::Command::new("git");
    sanitize_remote_git_command(&mut cmd);
    cmd.current_dir(tmp.path())
        .env("GIT_DIR", tmp.path().join("unused-git-dir"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    cmd.args(HOST_GIT_SAFE_CONFIG)
        .args(["ls-remote", "--symref"]);
    let branch_name = branch.as_ref().map(|b| b.as_str().to_owned());
    if let Some(ref b) = branch_name {
        cmd.arg("--exit-code")
            .arg("--")
            .arg(remote.as_str())
            .arg(format!("refs/heads/{b}"));
    } else {
        cmd.arg("--").arg(remote.as_str()).arg("HEAD");
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                HostGitOutcome::Error,
                CheckRepoAccessResponse::error(
                    RepoAccessFailureCode::GitUnavailable,
                    "git executable not available on node",
                ),
            );
        }
        Err(_) => {
            return (
                HostGitOutcome::Error,
                CheckRepoAccessResponse::error(
                    RepoAccessFailureCode::GitUnavailable,
                    "failed to launch git for remote check",
                ),
            );
        }
    };
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let run = async {
        let out_fut = async move {
            match stdout {
                Some(pipe) => read_capped_async(pipe, REMOTE_GIT_CHECK_OUTPUT_CAP).await,
                None => Vec::new(),
            }
        };
        let err_fut = async move {
            match stderr {
                Some(pipe) => read_capped_async(pipe, REMOTE_GIT_CHECK_OUTPUT_CAP).await,
                None => Vec::new(),
            }
        };
        let (out_bytes, err_bytes) = tokio::join!(out_fut, err_fut);
        let status = child.wait().await;
        (out_bytes, err_bytes, status)
    };

    let (out_bytes, err_bytes, status) =
        match tokio::time::timeout(REMOTE_GIT_CHECK_TIMEOUT, run).await {
            Ok(res) => res,
            Err(_) => {
                if let Some(p) = pid.filter(|p| *p > 1) {
                    unsafe { libc::kill(-(p as libc::pid_t), libc::SIGKILL) };
                }
                return (
                    HostGitOutcome::Error,
                    CheckRepoAccessResponse::error(
                        RepoAccessFailureCode::Timeout,
                        "remote git access check timed out",
                    ),
                );
            }
        };

    let Ok(status) = status else {
        return (
            HostGitOutcome::Error,
            CheckRepoAccessResponse::error(
                RepoAccessFailureCode::Unknown,
                "failed waiting for remote git check",
            ),
        );
    };
    let outcome = HostGitOutcome::from_exit_status(status);
    if status.success() {
        let default_branch = branch_name.or_else(|| parse_ls_remote_head_branch(&out_bytes));
        return (
            outcome,
            CheckRepoAccessResponse::verified_remote(default_branch),
        );
    }
    let stderr_text = String::from_utf8_lossy(&err_bytes);
    if branch_name.is_some()
        && status.code() == Some(GIT_LS_REMOTE_EXIT_NO_MATCH)
        && stderr_text.trim().is_empty()
    {
        return (
            outcome,
            CheckRepoAccessResponse::denied(
                RepoAccessFailureCode::RepoNotFound,
                "requested branch not found on remote repository",
            ),
        );
    }
    (outcome, classify_remote_git_stderr(&stderr_text))
}

async fn read_capped_async<R: tokio::io::AsyncRead + Unpin>(mut reader: R, cap: usize) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    let mut buf = [0u8; REMOTE_GIT_CHECK_READ_BUF_BYTES];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < cap {
                    let take = n.min(cap - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
    out
}

pub(crate) fn parse_ls_remote_head_branch(stdout: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(stdout).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("ref: refs/heads/")
            && let Some((branch, target)) = rest.split_once('\t')
            && target.trim() == "HEAD"
            && let Ok(valid) = steve_node_api::validate_git_branch(branch)
        {
            return Some(valid);
        }
    }
    None
}

fn parse_leading_ascii_u16(raw: &str) -> Option<u16> {
    let trimmed = raw.trim_start();
    let digit_bytes = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_bytes == 0 {
        return None;
    }
    if trimmed
        .as_bytes()
        .get(digit_bytes)
        .is_some_and(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    trimmed[..digit_bytes].parse::<u16>().ok()
}

fn classify_http_status_prefix(rest: &str) -> Option<RepoAccessFailureCode> {
    match parse_leading_ascii_u16(rest)? {
        HTTP_UNAUTHORIZED | HTTP_FORBIDDEN => Some(RepoAccessFailureCode::AuthFailed),
        HTTP_NOT_FOUND => Some(RepoAccessFailureCode::RepoNotFound),
        _ => None,
    }
}

fn failure_precedence(code: RepoAccessFailureCode) -> u8 {
    match code {
        RepoAccessFailureCode::AuthFailed => 4,
        RepoAccessFailureCode::RepoNotFound => 3,
        RepoAccessFailureCode::Timeout => 2,
        RepoAccessFailureCode::NetworkError => 1,
        _ => 0,
    }
}

pub(crate) fn classify_remote_git_stderr_line(line: &str) -> Option<RepoAccessFailureCode> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("fatal: ") {
        if let Some(after) = rest.strip_prefix("unable to access '") {
            let (_, curl_reason) = after.split_once("': ")?;
            if let Some(http_rest) = curl_reason.strip_prefix("the requested url returned error: ")
            {
                return classify_http_status_prefix(http_rest);
            }
            if curl_reason.contains("operation timed out")
                || curl_reason.contains("connection timed out")
                || curl_reason.starts_with("ssl connection timeout")
                || curl_reason.starts_with("connection time-out")
                || curl_reason.contains("timed out after ")
            {
                return Some(RepoAccessFailureCode::Timeout);
            }
            if curl_reason.starts_with("could not resolve host:")
                || curl_reason.starts_with("could not resolve proxy:")
                || curl_reason.starts_with("failed to connect to ")
                || curl_reason.starts_with("couldn't connect to server")
                || curl_reason.starts_with("ssl certificate problem:")
                || curl_reason.starts_with("openssl ssl_")
                || curl_reason.starts_with("libressl ssl_")
                || curl_reason.starts_with("gnutls_handshake()")
                || curl_reason.starts_with("schannel:")
                || curl_reason.starts_with("empty reply from server")
                || curl_reason.starts_with("recv failure:")
                || curl_reason.ends_with(": connection refused")
                || curl_reason.ends_with(": connection reset by peer")
                || curl_reason.ends_with(": network is unreachable")
                || curl_reason.ends_with(": no route to host")
            {
                return Some(RepoAccessFailureCode::NetworkError);
            }
            return None;
        }
        if rest.starts_with("authentication failed for '")
            || rest.starts_with("could not read username for '")
            || rest.starts_with("could not read password for '")
            || rest.starts_with("terminal prompts disabled")
        {
            return Some(RepoAccessFailureCode::AuthFailed);
        }
        if let Some(http_rest) = rest.strip_prefix("the requested url returned error: ")
            && let Some(code) = classify_http_status_prefix(http_rest)
        {
            return Some(code);
        }
        if (rest.starts_with("repository '")
            && (rest.ends_with("' not found") || rest.ends_with("' does not exist")))
            || (rest.starts_with('\'')
                && rest.ends_with("' does not appear to be a git repository"))
            || matches!(
                rest,
                "could not read from remote repository." | "could not read from remote repository"
            )
        {
            return Some(RepoAccessFailureCode::RepoNotFound);
        }
        if rest == "early eof" || rest.starts_with("the remote end hung up unexpectedly") {
            return Some(RepoAccessFailureCode::NetworkError);
        }
        return None;
    }
    if let Some(rest) = lower.strip_prefix("error: ") {
        let target = rest
            .strip_prefix("the requested url returned error: ")
            .unwrap_or(rest);
        if let Some(code) = classify_http_status_prefix(target) {
            return Some(code);
        }
    }
    if let Some(rest) = lower.strip_prefix("remote: ") {
        let r = rest.trim();
        if matches!(
            r,
            "repository not found"
                | "repository not found."
                | "not found"
                | "project not found"
                | "the project you were looking for could not be found."
        ) {
            return Some(RepoAccessFailureCode::RepoNotFound);
        }
        if r.starts_with("invalid username or token")
            || r.starts_with("invalid username or password")
            || r.starts_with("http basic: access denied")
            || matches!(r, "access denied" | "access denied.")
            || (r.starts_with("permission to ") && r.contains(" denied to "))
        {
            return Some(RepoAccessFailureCode::AuthFailed);
        }
    }
    if matches!(
        lower.as_str(),
        "host key verification failed." | "host key verification failed"
    ) || lower.starts_with("permission denied (")
        || lower
            .split_once(": ")
            .is_some_and(|(lhs, rhs)| !lhs.contains(' ') && rhs.starts_with("permission denied ("))
    {
        return Some(RepoAccessFailureCode::AuthFailed);
    }
    if let Some(rest) = lower.strip_prefix("ssh: ") {
        if rest.starts_with("could not resolve hostname ") {
            return Some(RepoAccessFailureCode::NetworkError);
        }
        if rest.starts_with("connect to host ") {
            if rest.ends_with(": operation timed out") || rest.ends_with(": connection timed out") {
                return Some(RepoAccessFailureCode::Timeout);
            }
            if rest.ends_with(": connection refused")
                || rest.ends_with(": network is unreachable")
                || rest.ends_with(": no route to host")
                || rest.ends_with(": connection reset by peer")
            {
                return Some(RepoAccessFailureCode::NetworkError);
            }
        }
    }
    if lower.starts_with("kex_exchange_identification:")
        || matches!(
            lower.as_str(),
            "connection closed by remote host" | "connection reset by peer"
        )
    {
        return Some(RepoAccessFailureCode::NetworkError);
    }
    None
}

/// Classify raw `git ls-remote` stderr into a typed failure code + static safe message
/// (never echoing raw stderr, hostnames, tokens, or credentials).
pub(crate) fn classify_remote_git_stderr(stderr: &str) -> CheckRepoAccessResponse {
    if crate::git::authentication_error(stderr).is_some() {
        return CheckRepoAccessResponse::denied(
            RepoAccessFailureCode::AuthFailed,
            "remote repository authentication failed",
        );
    }
    let best = stderr
        .lines()
        .filter_map(classify_remote_git_stderr_line)
        .max_by_key(|c| failure_precedence(*c));
    match best {
        Some(RepoAccessFailureCode::AuthFailed) => CheckRepoAccessResponse::denied(
            RepoAccessFailureCode::AuthFailed,
            "remote repository authentication failed",
        ),
        Some(RepoAccessFailureCode::RepoNotFound) => CheckRepoAccessResponse::denied(
            RepoAccessFailureCode::RepoNotFound,
            "remote repository not found or inaccessible",
        ),
        Some(RepoAccessFailureCode::Timeout) => CheckRepoAccessResponse::error(
            RepoAccessFailureCode::Timeout,
            "remote git connection timed out",
        ),
        Some(RepoAccessFailureCode::NetworkError) => CheckRepoAccessResponse::error(
            RepoAccessFailureCode::NetworkError,
            "unable to reach remote git host",
        ),
        Some(other) => {
            CheckRepoAccessResponse::error(other, "remote git access verification failed")
        }
        None => CheckRepoAccessResponse::error(
            RepoAccessFailureCode::Unknown,
            "remote git access verification failed",
        ),
    }
}

/// Lightweight, deterministic fingerprint of the workspace's current state (HEAD, tracked/untracked
/// changes, and dirty file metadata in git repos; bounded directory stat walk otherwise).
/// Returns `None` if the workspace cannot be probed within its timeout or output cap.
#[cfg(test)]
pub(crate) fn fingerprint(dir: &Path) -> Option<Revision> {
    let td = tempfile::tempdir().ok()?;
    let steve_home = td.path().join("steve");
    let node_home = steve_home.join("data/node");
    let _ = std::fs::create_dir_all(&steve_home);
    let _ = ensure_protected_node_subdir(&node_home, NODE_STAGING_DIR);
    let confine = steve_confine::Confine::open(&steve_home, &node_home);
    let user_home = std::env::var_os("HOME").map(PathBuf::from);
    fingerprint_in(
        dir,
        &confine,
        (&steve_home, &node_home),
        user_home.as_deref(),
    )
}

/// [`fingerprint`] using the Node's active [`steve_confine::Confine`] handle and homes so host-side
/// `git status` on Agent-writable directories never parses untrusted `.git/config` and runs inside
/// the read-only no-network sandbox when available (running unconfined when unavailable).
pub fn fingerprint_in(
    dir: &Path,
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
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
    confine: &steve_confine::Confine,
    homes: (&Path, &Path),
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
            category: None,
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

        // Shared review worktrees reuse the same checkout across branches and share a build dir.
        let review_wt = review_checkout_dir(&tmp.path().join("worktrees"), &repo);
        let review_branch_a = prepare_review_worktree(
            &commands,
            &repo,
            &review_wt,
            "steve/rev-a",
            Some("main"),
            None,
            MAX_CONCURRENT_WORKTREES_PER_REPO,
        )
        .unwrap();
        assert_eq!(review_branch_a, "steve/rev-a");
        let review_branch_b = prepare_review_worktree(
            &commands,
            &repo,
            &review_wt,
            "steve/rev-b",
            Some("main"),
            None,
            MAX_CONCURRENT_WORKTREES_PER_REPO,
        )
        .unwrap();
        assert_eq!(review_branch_b, "steve/rev-b");
        assert!(review_wt.exists());
        assert_eq!(
            review_build_dir(&review_wt, &[tmp.path().join("worktrees")]).unwrap(),
            review_wt.parent().unwrap().join("build")
        );
        assert!(
            review_build_dir(&review_wt, &[tmp.path().join("other-worktrees")]).is_none(),
            "review_build_dir must reject checkouts outside configured worktrees roots"
        );

        // Concurrent worktree cap rejects creating a new worktree beyond max_worktrees.
        let active_count = count_repo_worktrees(&commands, &repo, None);
        let overflow_wt = first_parent.join("ST-OVERFLOW");
        let cap_err = add_worktree_above(
            &commands,
            &repo,
            &overflow_wt,
            "steve/overflow",
            Some("main"),
            None,
            active_count,
        )
        .unwrap_err();
        assert_eq!(cap_err.code, Code::Exhausted);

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
    fn add_worktree_fetches_and_branches_from_remote_integration_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let seed = tmp.path().join("seed");
        init_repo(&seed);
        let main_sha = {
            let out = StdCommand::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&seed)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        git_ok(&seed, &["checkout", "-b", "staging"]);
        std::fs::write(seed.join("STAGING.md"), "staging\n").unwrap();
        git_ok(&seed, &["add", "STAGING.md"]);
        git_ok(&seed, &["commit", "-m", "staging ahead"]);
        let staging_sha = {
            let out = StdCommand::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&seed)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_ne!(main_sha, staging_sha);

        let origin = tmp.path().join("origin.git");
        git_ok(
            tmp.path(),
            &[
                "clone",
                "--bare",
                seed.to_str().unwrap(),
                origin.to_str().unwrap(),
            ],
        );

        let repo = tmp.path().join("working");
        git_ok(
            tmp.path(),
            &[
                "clone",
                "-b",
                "main",
                origin.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        );

        let node_cfg = crate::NodeConfig {
            node: NodeId::new("n1").unwrap(),
            ceiling: crate::PolicyCeiling::unlimited(),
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
            op: OperationId::new("op_wt_base").unwrap(),
        };

        let wt = tmp.path().join("wt-staging");
        let branch = add_worktree(&commands, &repo, &wt, "steve/st-99", Some("staging")).unwrap();
        assert_eq!(branch, "steve/st-99");

        let wt_head = {
            let out = StdCommand::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&wt)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(
            wt_head, staging_sha,
            "worktree must start from origin/staging rather than main"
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

    #[test]
    fn remote_git_stderr_classification_is_typed_and_never_echoes_secrets() {
        let auth = classify_remote_git_stderr(
            "fatal: Authentication failed for 'https://ghp_supersecret123@github.com/org/private.git/'",
        );
        assert_eq!(auth.outcome, RepoAccessOutcome::Denied);
        assert_eq!(auth.reason, Some(RepoAccessFailureCode::AuthFailed));
        assert!(
            !auth
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("ghp_supersecret123"),
            "detail must never echo raw credentials"
        );

        let ssh_auth = classify_remote_git_stderr(
            "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.",
        );
        assert_eq!(ssh_auth.outcome, RepoAccessOutcome::Denied);
        assert_eq!(ssh_auth.reason, Some(RepoAccessFailureCode::AuthFailed));

        let missing = classify_remote_git_stderr(
            "remote: Repository not found.\nfatal: repository 'https://github.com/org/missing.git/' not found",
        );
        assert_eq!(missing.outcome, RepoAccessOutcome::Denied);
        assert_eq!(missing.reason, Some(RepoAccessFailureCode::RepoNotFound));

        let timeout = classify_remote_git_stderr(
            "fatal: unable to access 'https://github.com/org/repo.git/': Failed to connect to github.com port 443: Operation timed out",
        );
        assert_eq!(timeout.outcome, RepoAccessOutcome::Error);
        assert_eq!(timeout.reason, Some(RepoAccessFailureCode::Timeout));

        let net = classify_remote_git_stderr(
            "fatal: unable to access 'https://github.com/org/repo.git/': Could not resolve host: github.com",
        );
        assert_eq!(net.outcome, RepoAccessOutcome::Error);
        assert_eq!(net.reason, Some(RepoAccessFailureCode::NetworkError));

        // Generic `command not found` must never misclassify as RepoNotFound.
        let ssh_missing = classify_remote_git_stderr("sh: 1: ssh: command not found");
        assert_ne!(
            ssh_missing.reason,
            Some(RepoAccessFailureCode::RepoNotFound)
        );
        let repo_fatal = classify_remote_git_stderr(
            "fatal: repository 'https://example.com/org/missing.git/' not found",
        );
        assert_eq!(repo_fatal.reason, Some(RepoAccessFailureCode::RepoNotFound));

        // URLs containing keyword substrings (`openssl`, `devtools`, `timeout`, `404`, `not-found`)
        // must never influence classification; only structured diagnostic messages count.
        let url_keywords = classify_remote_git_stderr(
            "fatal: unable to access 'https://github.com/openssl/devtools-timeout-404-not-found.git/': unrecognized server condition",
        );
        assert_eq!(url_keywords.outcome, RepoAccessOutcome::Error);
        assert_eq!(url_keywords.reason, Some(RepoAccessFailureCode::Unknown));

        let ssl_cert = classify_remote_git_stderr(
            "fatal: unable to access 'https://github.com/org/repo.git/': SSL certificate problem: unable to get local issuer certificate",
        );
        assert_eq!(ssl_cert.outcome, RepoAccessOutcome::Error);
        assert_eq!(ssl_cert.reason, Some(RepoAccessFailureCode::NetworkError));

        let http_403 = classify_remote_git_stderr(
            "fatal: unable to access 'https://github.com/org/repo.git/': The requested URL returned error: 403",
        );
        assert_eq!(http_403.outcome, RepoAccessOutcome::Denied);
        assert_eq!(http_403.reason, Some(RepoAccessFailureCode::AuthFailed));

        let http_404 = classify_remote_git_stderr(
            "fatal: unable to access 'https://github.com/org/repo.git/': The requested URL returned error: 404",
        );
        assert_eq!(http_404.outcome, RepoAccessOutcome::Denied);
        assert_eq!(http_404.reason, Some(RepoAccessFailureCode::RepoNotFound));

        let ssh_timeout = classify_remote_git_stderr(
            "ssh: connect to host github.com port 22: Operation timed out",
        );
        assert_eq!(ssh_timeout.outcome, RepoAccessOutcome::Error);
        assert_eq!(ssh_timeout.reason, Some(RepoAccessFailureCode::Timeout));

        assert_eq!(
            parse_ls_remote_head_branch(
                b"ref: refs/heads/main\tHEAD\n0123456789abcdef0123456789abcdef01234567\tHEAD\n"
            ),
            Some("main".to_string())
        );
        assert_eq!(
            parse_ls_remote_head_branch(b"ref: refs/heads/-bad\tHEAD\n"),
            None
        );
        assert_eq!(
            parse_ls_remote_head_branch(b"ref: refs/heads/a..b\tHEAD\n"),
            None
        );
        assert_eq!(parse_ls_remote_head_branch(b""), None);
    }

    #[test]
    fn linked_gitdir_isolation_remote_name_and_atomic_sync_regressions() {
        #[cfg(unix)]
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let steve_home = root.join("steve");
        let node_home = steve_home.join("data/node");
        let user_home = root.join("user");
        let victim = root.join("victim");
        let victim_wt = root.join("victim-wt");
        for d in [&steve_home, &node_home, &user_home] {
            std::fs::create_dir_all(d).unwrap();
        }
        init_repo(&victim);
        git_ok(&victim, &["branch", "merged-victim"]);
        git_ok(
            &victim,
            &[
                "worktree",
                "add",
                "-b",
                "wt-branch",
                &victim_wt.to_string_lossy(),
                "main",
            ],
        );
        std::fs::write(victim.join("extra.txt"), "v2\n").unwrap();
        git_ok(&victim, &["add", "extra.txt"]);
        git_ok(&victim, &["commit", "-q", "-m", "v2"]);

        let victim_head_before = std::fs::read(victim.join(".git/HEAD")).unwrap();
        let victim_cfg_before = std::fs::read(victim.join(".git/config")).unwrap();
        let victim_ref_before =
            std::fs::read(victim.join(".git/refs/heads/merged-victim")).unwrap();

        let node_cfg = crate::NodeConfig {
            ceiling: crate::PolicyCeiling::unlimited(),
            node: NodeId::new("n_r3").unwrap(),
            home: node_home.clone(),
            acp: steve_acp::AcpConfig {
                declared: Default::default(),
                adapters: Default::default(),
                node: "node".into(),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: steve_home.clone(),
                codex_home: user_home.join(".codex"),
                user_home: user_home.clone(),
                version: "0.0.0".into(),
            },
            roots: vec![Root {
                id: RootId::new("r1").unwrap(),
                path: root.clone(),
                display: "root".into(),
                access: RootAccess::ReadWrite,
                category: None,
            }],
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
            op: OperationId::new("op_r3_test").unwrap(),
        };
        let homes = (steve_home.as_path(), node_home.as_path());

        // 1. Standalone `.git` directory must ignore any attacker-planted `commondir` inside `.git`.
        let fake_standalone = root.join("standalone-with-commondir");
        init_repo(&fake_standalone);
        std::fs::write(
            fake_standalone.join(".git/commondir"),
            format!("{}\n", victim.join(".git").display()),
        )
        .unwrap();
        assert_eq!(
            common_git_dir(&fake_standalone),
            Some(fake_standalone.join(".git"))
        );

        // 2. Cross-repo and <steve_home>/<node_home> linked `.git` pointers are refused by
        //    `common_git_dir`, `resolve_audited_repo_dirs`, `is_worktree_locked`, `read_text`,
        //    `set_branch_base_config`, `branch_delete`, and `git::rebase`.
        std::fs::write(victim.join(".git/worktrees/victim-wt/locked"), "test\n").unwrap();
        let attacker_wrong_backlink = root.join("atk-wrong-backlink");
        std::fs::create_dir_all(&attacker_wrong_backlink).unwrap();
        std::fs::write(
            attacker_wrong_backlink.join(".git"),
            format!(
                "gitdir: {}\n",
                victim.join(".git/worktrees/victim-wt").display()
            ),
        )
        .unwrap();

        let attacker_direct = root.join("atk-direct");
        std::fs::create_dir_all(&attacker_direct).unwrap();
        std::fs::write(
            attacker_direct.join(".git"),
            format!("gitdir: {}\n", victim.join(".git").display()),
        )
        .unwrap();

        let scratch_common = steve_home.join("scratch/other/.git");
        let scratch_wt_meta = scratch_common.join("worktrees/x");
        std::fs::create_dir_all(scratch_common.join("objects")).unwrap();
        std::fs::create_dir_all(&scratch_wt_meta).unwrap();
        std::fs::write(scratch_common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let attacker_scratch = root.join("atk-scratch");
        std::fs::create_dir_all(&attacker_scratch).unwrap();
        std::fs::write(
            attacker_scratch.join(".git"),
            format!("gitdir: {}\n", scratch_wt_meta.display()),
        )
        .unwrap();
        std::fs::write(scratch_wt_meta.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            scratch_wt_meta.join("gitdir"),
            format!("{}/.git\n", attacker_scratch.display()),
        )
        .unwrap();

        assert_eq!(common_git_dir(&attacker_wrong_backlink), None);
        assert_eq!(common_git_dir(&attacker_direct), None);
        assert!(!is_worktree_locked(&attacker_wrong_backlink));
        assert!(is_worktree_locked(&victim_wt));

        for atk in [
            &attacker_wrong_backlink,
            &attacker_direct,
            &attacker_scratch,
        ] {
            assert_eq!(
                resolve_audited_repo_dirs(atk, homes, Some(&user_home))
                    .unwrap_err()
                    .code,
                Code::Forbidden
            );
            assert!(commands.read_text(atk, &["rev-parse", "HEAD"]).is_err());
            assert!(
                commands
                    .set_branch_base_config(atk, "main", &"a".repeat(40))
                    .is_err()
            );
            assert!(commands.branch_delete(atk, "merged-victim").is_err());
            assert_eq!(
                crate::git::rebase(
                    &commands,
                    atk,
                    "main",
                    &Revision::new("h0000000").unwrap(),
                    "HEAD",
                )
                .unwrap_err()
                .code,
                Code::Forbidden
            );
        }
        assert_eq!(
            std::fs::read(victim.join(".git/HEAD")).unwrap(),
            victim_head_before
        );
        assert_eq!(
            std::fs::read(victim.join(".git/config")).unwrap(),
            victim_cfg_before
        );
        assert_eq!(
            std::fs::read(victim.join(".git/refs/heads/merged-victim")).unwrap(),
            victim_ref_before
        );

        // Legitimate linked worktree passes `resolve_audited_repo_dirs` and `common_git_dir`.
        let (_, wt_real, wt_common) =
            resolve_audited_repo_dirs(&victim_wt, homes, Some(&user_home)).unwrap();
        assert_eq!(wt_common, victim.join(".git"));
        assert_eq!(wt_real, victim.join(".git/worktrees/victim-wt"));
        assert_eq!(common_git_dir(&victim_wt), Some(victim.join(".git")));

        // 3. `validate_git_remote_name` rejects refspec/glob metacharacters.
        for ok in ["origin", "upstream", "team/origin-1"] {
            assert!(Commands::validate_git_remote_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "-u", "a:b", "a*b", "a?b", "a[0]", "a..b", "a\\b", "a@{0}", "a//b", "a/.b",
            "a.lock", "a b", "a\nb", "a.", "/a", "a/",
        ] {
            assert!(Commands::validate_git_remote_name(bad).is_err(), "{bad:?}");
        }

        // 4. `sync_regular_file_atomic` refuses symlinked src/dst/parent and preserves mode on valid copy.
        let sync_dir = root.join("sync-dir");
        std::fs::create_dir_all(&sync_dir).unwrap();
        let src = sync_dir.join("src");
        let dst = sync_dir.join("dst");
        let outside = root.join("outside-target");
        std::fs::write(&src, b"new-head").unwrap();
        std::fs::write(&dst, b"old-head").unwrap();
        std::fs::write(&outside, b"keep-me").unwrap();
        #[cfg(unix)]
        {
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        sync_regular_file_atomic(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new-head");
        #[cfg(unix)]
        {
            let mode = std::fs::symlink_metadata(&dst)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o640);
        }

        #[cfg(unix)]
        {
            let sym_src = sync_dir.join("sym-src");
            symlink(&src, &sym_src).unwrap();
            assert!(sync_regular_file_atomic(&sym_src, &dst).is_err());

            let sym_dst = sync_dir.join("sym-dst");
            symlink(&outside, &sym_dst).unwrap();
            assert!(sync_regular_file_atomic(&src, &sym_dst).is_err());

            let real_sub = root.join("real-sub");
            std::fs::create_dir_all(&real_sub).unwrap();
            let sym_parent = root.join("sym-parent");
            symlink(&real_sub, &sym_parent).unwrap();
            assert!(sync_regular_file_atomic(&src, &sym_parent.join("dst")).is_err());
            assert_eq!(std::fs::read(&outside).unwrap(), b"keep-me");
        }
    }

    #[derive(Default)]
    struct CounterMap(std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>);

    struct Inc(
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, u64>>>,
        String,
    );

    impl metrics::CounterFn for Inc {
        fn increment(&self, value: u64) {
            *self.0.lock().unwrap().entry(self.1.clone()).or_default() += value;
        }
        fn absolute(&self, value: u64) {
            self.0.lock().unwrap().insert(self.1.clone(), value);
        }
    }

    impl metrics::Recorder for CounterMap {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let mut labels: Vec<String> = key
                .labels()
                .map(|l| format!("{}={}", l.key(), l.value()))
                .collect();
            labels.sort();
            let id = format!("{}[{}]", key.name(), labels.join(","));
            metrics::Counter::from_arc(std::sync::Arc::new(Inc(self.0.clone(), id)))
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    #[test]
    fn host_git_metrics_classify_remote_ops_nonzero_exits_and_pre_spawn_errors() {
        // Pure helper unit assertions.
        assert_eq!(
            HostGitOutcome::from_api_error(&Error::new(Code::Invalid, "bad")),
            HostGitOutcome::Rejected
        );
        assert_eq!(
            HostGitOutcome::from_api_error(&Error::new(Code::Forbidden, "denied")),
            HostGitOutcome::Rejected
        );
        assert_eq!(
            HostGitOutcome::from_api_error(&Error::new(Code::Internal, "io")),
            HostGitOutcome::Error
        );
        assert_eq!(
            HostGitOutcome::from_api_error(&Error::new(Code::Unavailable, "off")),
            HostGitOutcome::Error
        );
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            let ok_status = std::process::ExitStatus::from_raw(0);
            assert_eq!(ok_status.code(), Some(0));
            assert_eq!(
                HostGitOutcome::from_exit_status(ok_status),
                HostGitOutcome::Ok
            );
            let nonzero_status = std::process::ExitStatus::from_raw(1 << 8);
            assert_eq!(nonzero_status.code(), Some(1));
            assert_eq!(
                HostGitOutcome::from_exit_status(nonzero_status),
                HostGitOutcome::NonZero
            );
            let signal_status = std::process::ExitStatus::from_raw(9);
            assert_eq!(signal_status.code(), None);
            assert_eq!(
                HostGitOutcome::from_exit_status(signal_status),
                HostGitOutcome::Error
            );
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let upstream = root.join("upstream");
        init_repo(&upstream);
        git_ok(&upstream, &["tag", "v1.0.0"]);

        let repo = root.join("repo");
        init_repo(&repo);
        git_ok(
            &repo,
            &["remote", "add", "origin", upstream.to_str().unwrap()],
        );
        git_ok(&repo, &["remote", "add", "evil", "ext::sh -c true"]);

        let node_cfg = crate::NodeConfig {
            ceiling: crate::PolicyCeiling::unlimited(),
            node: NodeId::new("n_metrics").unwrap(),
            home: root.join("node-home"),
            acp: steve_acp::AcpConfig {
                declared: Default::default(),
                adapters: Default::default(),
                node: "node".into(),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: root.join("steve"),
                codex_home: root.join("codex"),
                user_home: root.clone(),
                version: "0.0.0".into(),
            },
            roots: vec![Root {
                id: RootId::new("r1").unwrap(),
                display: "r1".into(),
                path: root.clone(),
                access: RootAccess::ReadWrite,
                category: None,
            }],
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
            op: OperationId::new("op_metrics_test").unwrap(),
        };

        let recorder = CounterMap::default();
        let counts = recorder.0.clone();

        metrics::with_local_recorder(&recorder, || {
            let tags = commands
                .ls_remote_tags(&repo, "origin", HOST_GIT_SMALL_OUTPUT_CAP, DEADLINE)
                .expect("ls_remote_tags ok");
            assert_eq!(tags.code, Some(0));
            assert!(String::from_utf8_lossy(&tags.stdout).contains("v1.0.0"));

            let fetched = commands
                .fetch_remote(&repo, "origin", true, DEADLINE)
                .expect("fetch_remote ok");
            assert_eq!(fetched.code, Some(0));

            let default_branch = commands
                .resolve_remote_default_branch(&repo, "origin", DEADLINE)
                .expect("resolve_remote_default_branch ok");
            assert_eq!(default_branch.as_deref(), Some("main"));

            // Normal non-zero Git exits record `nonzero`, not `error`.
            let probe = commands
                .read_with(
                    &repo,
                    &["rev-parse", "--verify", "--quiet", "refs/heads/missing"],
                    &[],
                    &[],
                    HOST_GIT_SMALL_OUTPUT_CAP,
                    DEADLINE,
                )
                .expect("rev-parse returns Ran");
            assert_eq!(probe.code, Some(1));

            assert!(
                commands
                    .ls_remote_tags(&repo, "missing", HOST_GIT_SMALL_OUTPUT_CAP, DEADLINE)
                    .is_err()
            );
            assert!(
                commands
                    .ls_remote_tags(&repo, "evil", HOST_GIT_SMALL_OUTPUT_CAP, DEADLINE)
                    .is_err()
            );
            assert!(
                commands
                    .fetch_remote(&repo, "evil", false, DEADLINE)
                    .is_err()
            );

            // Pre-spawn shutdown exit records `outcome=error` with `confine=none`.
            node.0
                .closed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let Err(shutdown_err) = commands.read_with(
                &repo,
                &["rev-parse", "HEAD"],
                &[],
                &[],
                HOST_GIT_SMALL_OUTPUT_CAP,
                DEADLINE,
            ) else {
                panic!("expected pre-spawn shutdown error");
            };
            assert!(matches!(shutdown_err, Failed::Pipe(_)));
        });

        let recorded = counts.lock().unwrap();
        let sum_op = |op: &str| -> u64 {
            let needle = format!("op={op},");
            recorded
                .iter()
                .filter(|(k, _)| k.starts_with("steve_node_host_git_total[") && k.contains(&needle))
                .map(|(_, v)| *v)
                .sum()
        };

        // 1 success ("origin") + 2 rejected ("missing", "evil") = 3 ls_remote_tags calls.
        assert_eq!(
            recorded
                .get("steve_node_host_git_total[confine=none,op=ls_remote_tags,outcome=ok]")
                .copied()
                .unwrap_or(0),
            1,
            "ls_remote_tags ok count: {recorded:?}"
        );
        assert_eq!(
            recorded
                .get("steve_node_host_git_total[confine=none,op=ls_remote_tags,outcome=rejected]")
                .copied()
                .unwrap_or(0),
            2,
            "ls_remote_tags rejected count: {recorded:?}"
        );
        assert_eq!(
            sum_op("ls_remote_tags"),
            3,
            "ls_remote_tags total: {recorded:?}"
        );

        // 1 success ("origin") + 1 rejected ("evil") = 2 fetch_remote calls.
        assert_eq!(
            recorded
                .get("steve_node_host_git_total[confine=none,op=fetch_remote,outcome=ok]")
                .copied()
                .unwrap_or(0),
            1,
            "fetch_remote ok count: {recorded:?}"
        );
        assert_eq!(
            recorded
                .get("steve_node_host_git_total[confine=none,op=fetch_remote,outcome=rejected]")
                .copied()
                .unwrap_or(0),
            1,
            "fetch_remote rejected count: {recorded:?}"
        );
        assert_eq!(
            sum_op("fetch_remote"),
            2,
            "fetch_remote total: {recorded:?}"
        );

        // 1 success ("origin") for resolve_remote_default_branch.
        assert_eq!(
            recorded
                .get(
                    "steve_node_host_git_total[confine=none,op=resolve_remote_default_branch,outcome=ok]"
                )
                .copied()
                .unwrap_or(0),
            1,
            "resolve_remote_default_branch ok count: {recorded:?}"
        );
        assert_eq!(
            sum_op("resolve_remote_default_branch"),
            1,
            "resolve_remote_default_branch total: {recorded:?}"
        );

        // Non-zero exits inside `workspace_read` record `nonzero` (rev-parse + missing remote config),
        // never `error`; only the pre-spawn shutdown path records `confine=none, outcome=error`.
        let ws_nonzero: u64 = recorded
            .iter()
            .filter(|(k, _)| {
                k.starts_with("steve_node_host_git_total[")
                    && k.contains("op=workspace_read,outcome=nonzero")
            })
            .map(|(_, v)| *v)
            .sum();
        assert_eq!(ws_nonzero, 2, "workspace_read nonzero count: {recorded:?}");
        assert_eq!(
            recorded
                .get("steve_node_host_git_total[confine=none,op=workspace_read,outcome=error]")
                .copied()
                .unwrap_or(0),
            1,
            "workspace_read pre-spawn error count: {recorded:?}"
        );
    }

    #[test]
    fn check_remote_git_access_records_typed_host_git_metrics_and_rejects_relative_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let node_home = root.join("node-home");
        std::fs::create_dir_all(&node_home).unwrap();
        let src = root.join("src");
        init_repo(&src);
        let bare = root.join("bare.git");
        git_ok(
            &root,
            &[
                "clone",
                "-q",
                "--bare",
                src.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        let bare_str = bare.to_string_lossy().into_owned();

        let recorder = CounterMap::default();
        let counts = recorder.0.clone();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let ok_resp = check_remote_git_access(&node_home, &bare_str, Some("main")).await;
                assert_eq!(ok_resp.outcome, RepoAccessOutcome::Verified, "{ok_resp:?}");

                let missing_branch =
                    check_remote_git_access(&node_home, &bare_str, Some("no-such-branch")).await;
                assert_eq!(missing_branch.outcome, RepoAccessOutcome::Denied);
                assert_eq!(
                    missing_branch.reason,
                    Some(RepoAccessFailureCode::RepoNotFound)
                );

                for bad_remote in ["ext::sh -c id", "./relative.git"] {
                    let rejected =
                        check_remote_git_access(&node_home, bad_remote, Some("main")).await;
                    assert_eq!(
                        rejected.outcome,
                        RepoAccessOutcome::Denied,
                        "bad_remote={bad_remote}: {rejected:?}"
                    );
                    assert_eq!(
                        rejected.reason,
                        Some(RepoAccessFailureCode::InvalidTarget),
                        "bad_remote={bad_remote}: {rejected:?}"
                    );
                }
            });
        });

        let recorded = counts.lock().unwrap();
        assert_eq!(
            recorded
                .get(
                    "steve_node_host_git_total[confine=none,op=repo_access_remote_check,outcome=ok]"
                )
                .copied()
                .unwrap_or(0),
            1,
            "repo_access_remote_check ok count: {recorded:?}"
        );
        assert_eq!(
            recorded
                .get(
                    "steve_node_host_git_total[confine=none,op=repo_access_remote_check,outcome=nonzero]"
                )
                .copied()
                .unwrap_or(0),
            1,
            "repo_access_remote_check nonzero count: {recorded:?}"
        );
        assert_eq!(
            recorded
                .get(
                    "steve_node_host_git_total[confine=none,op=repo_access_remote_check,outcome=rejected]"
                )
                .copied()
                .unwrap_or(0),
            2,
            "repo_access_remote_check rejected count: {recorded:?}"
        );
        assert_eq!(
            recorded
                .get(
                    "steve_node_host_git_total[confine=none,op=repo_access_remote_check,outcome=error]"
                )
                .copied()
                .unwrap_or(0),
            0,
            "repo_access_remote_check error count: {recorded:?}"
        );
        let total: u64 = recorded
            .iter()
            .filter(|(k, _)| {
                k.starts_with("steve_node_host_git_total[")
                    && k.contains("op=repo_access_remote_check,")
            })
            .map(|(_, v)| *v)
            .sum();
        assert_eq!(total, 4, "repo_access_remote_check total: {recorded:?}");
    }

    #[test]
    fn remote_git_env_preserves_ssh_command_and_strips_repo_overrides() {
        assert!(!REMOTE_GIT_STRIP_ENV.contains(&"GIT_SSH_COMMAND"));
        assert!(!REMOTE_GIT_STRIP_ENV.contains(&"GIT_SSH"));
        assert!(!REMOTE_GIT_STRIP_ENV.contains(&"GIT_PROXY_COMMAND"));
        assert!(REMOTE_GIT_STRIP_ENV.contains(&"GIT_DIR"));
        assert!(REMOTE_GIT_STRIP_ENV.contains(&"GIT_CONFIG"));
        let mut cmd = tokio::process::Command::new("git");
        cmd.env("GIT_SSH_COMMAND", "ssh -i /tmp/key");
        sanitize_remote_git_command(&mut cmd);
        let kept = cmd
            .as_std()
            .get_envs()
            .find(|(k, _)| *k == "GIT_SSH_COMMAND");
        assert_eq!(
            kept.and_then(|(_, v)| v),
            Some(std::ffi::OsStr::new("ssh -i /tmp/key"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn usable_checks_git_worktree_plain_dir_and_symlinks_without_creating_files() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        struct ModeGuard(PathBuf, u32);
        impl Drop for ModeGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
            }
        }

        let pinned = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let pin_mtime = |dir: &Path| {
            std::fs::File::open(dir)
                .unwrap()
                .set_modified(pinned)
                .unwrap();
        };
        let mtime =
            |dir: &Path| -> SystemTime { std::fs::metadata(dir).unwrap().modified().unwrap() };
        let sorted_entries = |dir: &Path| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        // SAFETY: `geteuid` is thread-safe and side-effect-free.
        let is_root = unsafe { libc::geteuid() == 0 };

        // 1) Plain non-git directory: writable, zero probe files, mtime preserved.
        let plain = base.join("plain");
        std::fs::create_dir(&plain).unwrap();
        pin_mtime(&plain);
        assert!(usable(&plain));
        assert!(sorted_entries(&plain).is_empty());
        assert_eq!(mtime(&plain), pinned);

        // 2) Normal git repository (`.git` directory): neither worktree nor `.git` is mutated.
        let repo = base.join("repo");
        let repo_git = repo.join(".git");
        std::fs::create_dir_all(&repo_git).unwrap();
        std::fs::write(repo_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        pin_mtime(&repo_git);
        pin_mtime(&repo);
        assert!(usable(&repo));
        assert_eq!(sorted_entries(&repo), vec![".git"]);
        assert_eq!(sorted_entries(&repo_git), vec!["HEAD"]);
        assert_eq!(mtime(&repo), pinned);
        assert_eq!(mtime(&repo_git), pinned);

        // 3) Read-only git working tree (`0555`) with writable `.git` (`0755`): must return false
        //    for non-root processes (must not be masked by writable `.git`).
        if !is_root {
            let _guard = ModeGuard(repo.clone(), 0o755);
            std::fs::set_permissions(&repo, std::fs::Permissions::from_mode(0o555)).unwrap();
            assert!(!usable(&repo));
            assert_eq!(mtime(&repo), pinned);
            assert_eq!(mtime(&repo_git), pinned);
        }

        // 4) Git linked worktrees (absolute and relative `gitdir:`): neither worktree nor target
        //    gitdir is mutated, and a `0555` linked worktree returns false even with writable gitdir.
        let main_wt_gitdir = base.join("main-git/worktrees/wt");
        std::fs::create_dir_all(&main_wt_gitdir).unwrap();
        let wt_abs = base.join("wt-abs");
        std::fs::create_dir(&wt_abs).unwrap();
        std::fs::write(
            wt_abs.join(".git"),
            format!("gitdir: {}\n", main_wt_gitdir.display()),
        )
        .unwrap();
        let wt_rel = base.join("wt-rel");
        std::fs::create_dir(&wt_rel).unwrap();
        std::fs::write(wt_rel.join(".git"), "gitdir: ../main-git/worktrees/wt\n").unwrap();
        pin_mtime(&main_wt_gitdir);
        pin_mtime(&wt_abs);
        pin_mtime(&wt_rel);
        assert!(usable(&wt_abs));
        assert!(usable(&wt_rel));
        assert_eq!(sorted_entries(&wt_abs), vec![".git"]);
        assert_eq!(sorted_entries(&wt_rel), vec![".git"]);
        assert!(sorted_entries(&main_wt_gitdir).is_empty());
        assert_eq!(mtime(&wt_abs), pinned);
        assert_eq!(mtime(&wt_rel), pinned);
        assert_eq!(mtime(&main_wt_gitdir), pinned);
        if !is_root {
            let _guard = ModeGuard(wt_abs.clone(), 0o755);
            std::fs::set_permissions(&wt_abs, std::fs::Permissions::from_mode(0o555)).unwrap();
            assert!(!usable(&wt_abs));
            assert_eq!(mtime(&main_wt_gitdir), pinned);
        }

        // 5) Malicious `.git` symlink or escaping `gitdir:` never writes outside the repo.
        let outside = base.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let sym_git_repo = base.join("sym-git-repo");
        std::fs::create_dir(&sym_git_repo).unwrap();
        symlink(&outside, sym_git_repo.join(".git")).unwrap();
        let escape_gitdir_repo = base.join("escape-gitdir-repo");
        std::fs::create_dir(&escape_gitdir_repo).unwrap();
        std::fs::write(
            escape_gitdir_repo.join(".git"),
            format!("gitdir: {}\n", outside.display()),
        )
        .unwrap();
        pin_mtime(&outside);
        pin_mtime(&sym_git_repo);
        pin_mtime(&escape_gitdir_repo);
        assert!(usable(&sym_git_repo));
        assert!(usable(&escape_gitdir_repo));
        assert!(sorted_entries(&outside).is_empty());
        assert_eq!(mtime(&outside), pinned);
        assert_eq!(mtime(&sym_git_repo), pinned);
        assert_eq!(mtime(&escape_gitdir_repo), pinned);

        // 6) Permission bits: 0555, 0600 (no +x), 0300 (no +r) denied; 0555 parent + 0755 child ok.
        if !is_root {
            for mode in [0o555, 0o600, 0o300] {
                let restricted = base.join(format!("mode-{mode:o}"));
                std::fs::create_dir(&restricted).unwrap();
                let _guard = ModeGuard(restricted.clone(), 0o755);
                std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(mode))
                    .unwrap();
                assert!(!usable(&restricted), "mode {mode:o} must not be usable");
            }
            let ro_parent = base.join("ro-parent");
            let rw_child = ro_parent.join("rw-child");
            std::fs::create_dir_all(&rw_child).unwrap();
            let _parent_guard = ModeGuard(ro_parent.clone(), 0o755);
            std::fs::set_permissions(&ro_parent, std::fs::Permissions::from_mode(0o555)).unwrap();
            pin_mtime(&rw_child);
            assert!(usable(&rw_child));
            assert_eq!(mtime(&rw_child), pinned);
        }

        // 7) Leaf symlink (with and without trailing slash), regular file, missing, empty, NUL.
        let dir_link = base.join("dir-link");
        symlink(&plain, &dir_link).unwrap();
        let dir_link_slash = PathBuf::from(format!("{}/", dir_link.display()));
        assert!(!usable(&dir_link));
        assert!(!usable(&dir_link_slash));
        assert_eq!(mtime(&plain), pinned);

        let reg_file = base.join("file.txt");
        std::fs::write(&reg_file, "x").unwrap();
        assert!(!usable(&reg_file));
        assert!(!usable(&base.join("does-not-exist")));
        assert!(!usable(Path::new("")));
        assert!(!usable(Path::new(OsStr::from_bytes(b"/tmp/bad\0path"))));

        // 8) Trailing slash on a real writable directory still succeeds.
        let plain_slash = PathBuf::from(format!("{}/", plain.display()));
        assert!(usable(&plain_slash));
        assert_eq!(mtime(&plain), pinned);

        // 9) macOS immutable flag (`chflags uchg`) is reported non-usable without mutating dir.
        #[cfg(target_os = "macos")]
        {
            struct ImmutableGuard(PathBuf);
            impl Drop for ImmutableGuard {
                fn drop(&mut self) {
                    let _ = std::process::Command::new("chflags")
                        .args(["nouchg"])
                        .arg(&self.0)
                        .status();
                }
            }
            let imm = base.join("immutable");
            std::fs::create_dir(&imm).unwrap();
            let status = std::process::Command::new("chflags")
                .args(["uchg"])
                .arg(&imm)
                .status()
                .unwrap();
            assert!(status.success());
            let _imm_guard = ImmutableGuard(imm.clone());
            assert!(!usable(&imm));
        }
    }

    #[test]
    fn target_with_parents_rejects_dangling_symlinks_and_remove_validates_before_reclaim() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root_dir = tmp.path().join("wts");
        std::fs::create_dir_all(&root_dir).unwrap();
        let root_id = host_root_id(root_dir.to_str().unwrap()).unwrap();
        let roots = vec![Root {
            id: root_id.clone(),
            path: root_dir.clone(),
            display: "wts".into(),
            access: RootAccess::ReadWrite,
            category: Some(RootCategory::Worktrees),
        }];
        // Dangling intermediate symlink `.review -> /nonexistent` must fail Forbidden.
        symlink(tmp.path().join("missing-parent"), root_dir.join(".review")).unwrap();
        let err = target_with_parents(
            &roots,
            &RootPath {
                root: root_id.clone(),
                rel: RelPath::new(".review/bucket/checkout").unwrap(),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, Code::Forbidden, "{err:?}");
        std::fs::remove_file(root_dir.join(".review")).unwrap();

        // Dangling leaf symlink `.review/bucket/checkout -> /nonexistent` must fail Forbidden.
        std::fs::create_dir_all(root_dir.join(".review/bucket")).unwrap();
        symlink(
            tmp.path().join("missing-leaf"),
            root_dir.join(".review/bucket/checkout"),
        )
        .unwrap();
        let err = target_with_parents(
            &roots,
            &RootPath {
                root: root_id.clone(),
                rel: RelPath::new(".review/bucket/checkout").unwrap(),
            },
        )
        .unwrap_err();
        assert_eq!(err.code, Code::Forbidden, "{err:?}");

        // `remove(review: false)` on main repo must fail BEFORE deleting its build artifacts.
        let repo = tmp.path().join("repo");
        init_repo(&repo);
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
            op: OperationId::new("op_wt_sec").unwrap(),
        };
        std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        for args in [
            &["add", ".gitignore"][..],
            &["commit", "-q", "-m", "ignore target"][..],
        ] {
            let st = std::process::Command::new("git")
                .current_dir(&repo)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        }
        std::fs::create_dir_all(repo.join("target/debug")).unwrap();
        std::fs::write(repo.join("target/debug/main.bin"), vec![7u8; 4096]).unwrap();
        let kind = PrepareKind::Worktree {
            repository: RootPath {
                root: root_id.clone(),
                rel: RelPath::new("").unwrap(),
            },
            branch: "steve/main-attack".into(),
            base: Some("main".into()),
            at: None,
            review: false,
        };
        assert!(remove(&commands, &kind, &repo, Some(&repo), None, true).is_err());
        assert!(
            repo.join("target/debug/main.bin").exists(),
            "main repo build artifacts must survive rejected remove"
        );

        // `prepare_review_worktree` rejects busy bucket lock, and `remove(review: true)` only
        // detaches HEAD when checked out on the target branch.
        let rev_wt = review_checkout_dir(&tmp.path().join("worktrees"), &repo);
        prepare_review_worktree(
            &commands,
            &repo,
            &rev_wt,
            "steve/rev-1",
            Some("main"),
            None,
            8,
        )
        .unwrap();
        prepare_review_worktree(
            &commands,
            &repo,
            &rev_wt,
            "steve/rev-2",
            Some("main"),
            None,
            8,
        )
        .unwrap();
        {
            let _held = ReviewBucketLock::try_acquire(&rev_wt).unwrap();
            let busy = prepare_review_worktree(
                &commands,
                &repo,
                &rev_wt,
                "steve/rev-3",
                Some("main"),
                None,
                8,
            )
            .unwrap_err();
            assert_eq!(busy.code, Code::Busy, "{busy:?}");
        }
        let rev_kind = PrepareKind::Worktree {
            repository: RootPath {
                root: root_id,
                rel: RelPath::new("").unwrap(),
            },
            branch: "steve/rev-1".into(),
            base: Some("main".into()),
            at: None,
            review: true,
        };
        let res = remove(
            &commands,
            &rev_kind,
            &rev_wt,
            Some(&repo),
            Some("steve/rev-1"),
            false,
        );
        assert_eq!(res.unwrap(), None);
        // Active review branch `steve/rev-2` must remain checked out (NOT detached).
        let head = commands
            .read_text(&rev_wt, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap();
        assert_eq!(head.trim(), "steve/rev-2");
        assert!(
            commands
                .read_text(
                    &repo,
                    &["rev-parse", "--verify", "--quiet", "refs/heads/steve/rev-1"]
                )
                .is_err(),
            "merged inactive review branch steve/rev-1 should be deleted"
        );
    }
}
