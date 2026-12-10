//! Shared OS sandbox generation and probing for Node runs, Research, Vault and Hub capabilities.
//! The OS sandbox around what a Node starts for a run: a session's harness, a job's harness, a
//! command. This is the first stage of "every run in the OS sandbox" (path model S12). Steve's
//! control plane stays out of the run's reach whatever the harness does with its own shell: the
//! Hub's and the Node's secrets, keys, databases and journal cannot be read or written, and
//! Steve's own programs cannot be changed (`{PROTECTED, NODE_PROTECTED,
//! NODE_FILES, SEALED}`). A deny-by-default profile built from the run's view comes later.
//!
//! macOS uses `sandbox-exec` (seatbelt) with deny rules, so everything else is as before. Linux
//! uses `bwrap` (bubblewrap) as an allowlist: all of `STEVE_HOME` is hidden but the run
//! directories, which is stricter (Steve's programs and logs are not readable there either, and
//! what a run writes elsewhere in it goes to an empty tmpfs that is gone with the run). The Node tries the sandbox
//! once when it opens. When it is missing, fails, or `STEVE_CONFINE=off`, runs go unconfined and the
//! Node says so once at open: starting a run never fails because of this stage. A harness that runs
//! its own seatbelt sandbox (an adapter declaring `nested_sandbox: false`) is not wrapped, because
//! macOS refuses a sandbox inside a sandbox; it keeps its own.
//!
//! Levels (`STEVE_CONFINE`, C1):
//! - `0` (`off`): no sandbox.
//! - `1` (`on`, the default): the above, and the file system isolated for
//!   a run in a workspace: it writes only there (and the repository a worktree belongs to), in its
//!   harness and toolchain directories, the temporary directories, the usual tool caches and the
//!   harnesses' own homes, plus `STEVE_CONFINE_WRITABLE` (`:`-separated). Reads stay open but for
//!   Steve's own. The environment is left as it is: what the user's system sets, the run gets.
//! - `2`: level 1, and a fresh environment: what a new login shell of the user starts with (asked
//!   once of `$SHELL -l`), plus what Steve sets for the run, nothing inherited from the Node.

use std::ffi::OsString;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

mod control;
mod probe;
mod profile;
pub use control::{
    BwrapPlan, NODE_FILES, NODE_PROTECTED, PROTECTED, RUN_DIRS, SEALED, bwrap_plan, canonical_path,
};
pub use probe::{available, bwrap_path, bwrap_works, seatbelt_works};
#[cfg(test)]
use profile::*;
pub use profile::{
    HostGitShadowAccess, pure_compute_bwrap_args, pure_compute_seatbelt_profile,
    readonly_host_git_bwrap_args, readonly_host_git_seatbelt_profile, readonly_profile,
    seatbelt_readonly_exec, seatbelt_rules,
};
/// Home-relative secrets denied to read-only jobs, shared with Research's tool guard.
pub const SENSITIVE_HOME_DIRS: [&str; 5] =
    [".ssh", ".steve", ".aws", ".config/gh", "Library/Keychains"];

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// Maximum bytes read from a worktree `.git`, `commondir`, or back-pointer `gitdir` file.
const MAX_GIT_POINTER_BYTES: usize = 64 * 1024;

/// Failure validating shadow directory placement for a host-side Git sandbox invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostGitConfineError {
    /// The supplied shadow `GIT_DIR` failed `<node_home>/staging/<child>` confinement validation.
    InvalidShadowDir,
}

impl std::fmt::Display for HostGitConfineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidShadowDir => {
                write!(
                    f,
                    "host git sandbox refused invalid shadow directory (fail-closed)"
                )
            }
        }
    }
}

impl std::error::Error for HostGitConfineError {}

/// Why a host-side Git invocation ran without an OS sandbox wrapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostGitUnconfinedReason {
    /// Confinement backend is disabled or unavailable on this host.
    BackendUnavailable(String),
    /// Seatbelt backend was selected without both Steve and Node home paths configured.
    MissingHomeDirs,
}

impl std::fmt::Display for HostGitUnconfinedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BackendUnavailable(why) => f.write_str(why),
            Self::MissingHomeDirs => f.write_str("host git sandbox requires Steve and Node homes"),
        }
    }
}

/// Closed-set confinement mode label for `steve_node_host_git_total{confine=...}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostGitConfine {
    /// Wrapped inside an active OS sandbox (`sandbox-exec` or `bubblewrap`).
    Confined,
    /// Local host-side Git ran unconfined because no OS sandbox backend or required home dirs
    /// were available.
    Unavailable,
    /// No OS sandbox wrapper applies (remote Git operations or pre-wrap failures).
    None,
}

impl HostGitConfine {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Confined => "confined",
            Self::Unavailable => "unavailable",
            Self::None => "none",
        }
    }
}

/// Outcome of wrapping a host-side Git invocation against the Node's OS sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrappedHostGit {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// `None` when confined in an active OS sandbox; `Some(reason)` when running unconfined
    /// because no sandbox backend or required home directory is available.
    pub unconfined_reason: Option<HostGitUnconfinedReason>,
}

impl WrappedHostGit {
    pub fn is_confined(&self) -> bool {
        self.unconfined_reason.is_none()
    }

    /// Closed-set metric label for `steve_node_host_git_total{confine=...}`.
    pub fn confine_label(&self) -> HostGitConfine {
        if self.is_confined() {
            HostGitConfine::Confined
        } else {
            HostGitConfine::Unavailable
        }
    }
}

/// The sandbox of this Node's runs: which one, how far it isolates files, and the environment
/// runs start from at level 2.
#[derive(Debug, Clone)]
pub struct Confine {
    sandbox: Backend,
    /// Writes of a run in a workspace are kept to its own places (level 1 and up).
    files: bool,
    /// Level 2: the user's fresh login environment.
    env: Option<std::sync::Arc<Vec<(OsString, OsString)>>>,
}

#[derive(Debug, Clone)]
enum Backend {
    /// Runs go unconfined: why.
    Off(String),
    /// macOS: the rules to append to a profile, plus the optional Steve/Node homes they protect.
    Seatbelt {
        rules: String,
        steve_home: Option<PathBuf>,
        node_home: Option<PathBuf>,
    },
    /// Linux: what to hide and seal is listed again for each run (a name prefix matches the files
    /// there now).
    Bwrap {
        bwrap: PathBuf,
        steve_home: PathBuf,
        node_home: PathBuf,
    },
}

impl Confine {
    /// The sandbox for runs of a Node with these homes, tried once on `/usr/bin/true`.
    pub fn open(steve_home: &Path, node_home: &Path) -> Confine {
        let c = Self::from_env(steve_home, node_home);
        let level = match (&c.sandbox, c.files, c.env.is_some()) {
            (Backend::Off(_), ..) => 0,
            (_, _, true) => 2,
            (_, true, _) => 1,
            _ => 0,
        };
        match &c.sandbox {
            Backend::Off(why) => tracing::warn!("node: runs are not confined: {why}"),
            Backend::Seatbelt { .. } => {
                tracing::info!("node: runs are confined (seatbelt, level {level})")
            }
            Backend::Bwrap { .. } => {
                tracing::info!("node: runs are confined (bubblewrap, level {level})")
            }
        }
        c
    }

    /// Level 2: the environment a run starts from (then what Steve sets for it).
    pub fn fresh_env(&self) -> Option<&[(OsString, OsString)]> {
        self.env.as_deref().map(Vec::as_slice)
    }

    fn from_env(steve_home: &Path, node_home: &Path) -> Confine {
        Self::choose(steve_home, node_home, std::env::var("STEVE_CONFINE").ok())
    }

    pub fn choose(steve_home: &Path, node_home: &Path, mode: Option<String>) -> Confine {
        let off = |why: String| Confine {
            sandbox: Backend::Off(why),
            files: false,
            env: None,
        };
        let level = match mode.as_deref().map(str::trim) {
            Some("off") | Some("0") => {
                return off(format!("STEVE_CONFINE={}", mode.unwrap_or_default().trim()));
            }
            None | Some("") | Some("on") | Some("1") => 1,
            Some("2") => 2,
            Some(other) => {
                return off(format!("STEVE_CONFINE={other} is not 0, 1, 2, on or off"));
            }
        };
        let sandbox = Self::sandbox(steve_home, node_home);
        if matches!(sandbox, Backend::Off(_)) {
            return Confine {
                sandbox,
                files: false,
                env: None,
            };
        }
        let env = if level >= 2 {
            match login_env() {
                Ok(env) => Some(std::sync::Arc::new(env)),
                Err(err) => return off(format!("STEVE_CONFINE=2: {err}")),
            }
        } else {
            None
        };
        Confine {
            sandbox,
            files: level >= 1,
            env,
        }
    }

    fn sandbox(steve_home: &Path, node_home: &Path) -> Backend {
        probe::detect(Some((steve_home, node_home))).unwrap_or_else(Backend::Off)
    }

    /// Whether runs are confined.
    #[cfg(test)]
    pub fn on(&self) -> bool {
        !matches!(self.sandbox, Backend::Off(_))
    }

    /// The sandbox runs get (`seatbelt`, `bubblewrap`), or why they get none.
    pub fn state(&self) -> Result<&'static str, String> {
        match &self.sandbox {
            Backend::Off(why) => Err(why.clone()),
            Backend::Seatbelt { .. } => Ok("seatbelt"),
            Backend::Bwrap { .. } => Ok("bubblewrap"),
        }
    }

    /// The seatbelt rules, to append to a profile a run already has (a job's or research's own).
    pub fn seatbelt_rules(&self) -> Option<&str> {
        match &self.sandbox {
            Backend::Seatbelt { rules, .. } => Some(rules),
            _ => None,
        }
    }

    /// Whether a confined session with isolated principal state opens the Node's declared sign-in
    /// store ([`LoginStore`]).
    ///
    /// Non-owner sessions (`hide_cli_creds == true`) always open the store under `HideOthers` so
    /// hiding the owner's harness homes does not break sign-in.
    ///
    /// Owner sessions (`hide_cli_creds == false`) open the store only when the active sandbox can
    /// grant write access strictly to the declared paths without widening writes to sibling files:
    /// - macOS Seatbelt enforces a path-name regex allowlist for all scopes.
    /// - Linux Bubblewrap keeps the store root read-only only when the harness writes strictly
    ///   inside dedicated subdirectories ([`LoginStoreScope::SubdirsOnly`], such as Kimi Code's
    ///   `credentials/` and `oauth/`). Harnesses that write top-level files and wildcard lock/temp
    ///   siblings ([`LoginStoreScope::DirectoryEntries`]) stay read-only on Linux owner sessions
    ///   so confined sessions cannot create missing sibling configs or replace symlinked siblings.
    pub fn opens_principal_login_store(
        &self,
        hide_cli_creds: bool,
        scope: LoginStoreScope,
    ) -> bool {
        if hide_cli_creds {
            return true;
        }
        match &self.sandbox {
            Backend::Off(_) => false,
            Backend::Seatbelt { .. } => true,
            Backend::Bwrap { .. } => scope == LoginStoreScope::SubdirsOnly,
        }
    }

    /// Whether this host has an active OS sandbox backend capable of fail-closed read-only `exec`.
    pub fn has_readonly_backend(&self) -> bool {
        matches!(
            self.sandbox,
            Backend::Seatbelt { .. } | Backend::Bwrap { .. }
        )
    }

    /// Wraps `program args` in a fail-closed read-only OS sandbox where only `writable_tmp`
    /// (plus explicit `readable` paths when needed) is accessible for temp/secret I/O.
    pub fn wrap_readonly_exec(
        &self,
        program: PathBuf,
        args: Vec<OsString>,
        readable: &[PathBuf],
        writable_tmp: &Path,
        chdir: Option<&Path>,
        user_home: &Path,
    ) -> Result<(PathBuf, Vec<OsString>), String> {
        let real_tmp =
            std::fs::canonicalize(writable_tmp).unwrap_or_else(|_| writable_tmp.to_path_buf());
        let writable = if real_tmp != writable_tmp {
            vec![writable_tmp.to_path_buf(), real_tmp.clone()]
        } else {
            vec![real_tmp.clone()]
        };
        match &self.sandbox {
            Backend::Off(why) => Err(format!("read-only exec sandbox unavailable: {why}")),
            Backend::Seatbelt {
                rules,
                steve_home,
                node_home,
            } => {
                let active_homes = steve_home.as_deref().zip(node_home.as_deref());
                let base_hidden = profile::readonly_hidden_home_paths(user_home, active_homes);
                let real_home = canonical_path(user_home);
                let mut hidden = Vec::with_capacity(base_hidden.len() * 2);
                for p in base_hidden {
                    let rel = p.strip_prefix(user_home).ok().map(Path::to_path_buf);
                    hidden.push(p);
                    if real_home != user_home
                        && let Some(rel) = rel
                    {
                        hidden.push(real_home.join(rel));
                    }
                }
                let profile = profile::seatbelt_readonly_exec(rules, &hidden, readable, &writable)
                    .ok_or_else(|| "unusable read-only sandbox path".to_owned())?;
                let mut a = vec!["-p".into(), profile.into(), program.into()];
                a.extend(args);
                Ok((SANDBOX_EXEC.into(), a))
            }
            Backend::Bwrap {
                bwrap,
                steve_home,
                node_home,
            } => Ok(bwrap_readonly_with_plan(
                bwrap,
                Some((steve_home, node_home)),
                program,
                args,
                readable,
                &writable,
                chdir,
                user_home,
            )),
        }
    }

    /// `program args` run in the sandbox; `readable`: directories it may read although they are
    /// under what is hidden (a command's own secret files).
    pub fn wrap(
        &self,
        program: PathBuf,
        args: Vec<OsString>,
        readable: &[PathBuf],
    ) -> (PathBuf, Vec<OsString>) {
        self.wrap_in(program, args, readable, &[], None)
    }

    /// [`Self::wrap`] for a run that works in `cwd`: bubblewrap changes into it itself, so a
    /// directory the sandbox hides fails the start instead of leaving the run in `$HOME`.
    /// `writable`: directories it may read and write although they are under what is hidden (a
    /// session's own harness directory, under the Node's `state/`).
    pub fn wrap_in(
        &self,
        program: PathBuf,
        args: Vec<OsString>,
        readable: &[PathBuf],
        writable: &[PathBuf],
        cwd: Option<&Path>,
    ) -> (PathBuf, Vec<OsString>) {
        self.wrap_in_mode(
            program, args, readable, writable, cwd, false, false, None, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn wrap_in_mode(
        &self,
        program: PathBuf,
        args: Vec<OsString>,
        readable: &[PathBuf],
        writable: &[PathBuf],
        cwd: Option<&Path>,
        isolated_state: bool,
        hide_cli_creds: bool,
        user_home: Option<&Path>,
        login: Option<&LoginStore>,
    ) -> (PathBuf, Vec<OsString>) {
        let (sandbox_steve_home, sandbox_node_home) = match &self.sandbox {
            Backend::Seatbelt {
                steve_home,
                node_home,
                ..
            } => (steve_home.as_deref(), node_home.as_deref()),
            Backend::Bwrap {
                steve_home,
                node_home,
                ..
            } => (Some(steve_home.as_path()), Some(node_home.as_path())),
            Backend::Off(_) => (None, None),
        };
        // the places a run in a workspace writes, level 1 and up
        let writes = match cwd {
            Some(cwd) if self.files => Some(writable_places(
                cwd,
                writable,
                isolated_state,
                user_home,
                sandbox_steve_home,
                sandbox_node_home,
            )),
            _ => None,
        };
        let (cli_homes, cli_home_policy) = if hide_cli_creds {
            (
                user_home.map(cli_credential_paths).unwrap_or_default(),
                profile::CliHomePolicy::Mask,
            )
        } else if isolated_state && writes.is_some() {
            (
                user_home.map(cli_credential_paths).unwrap_or_default(),
                profile::CliHomePolicy::ReadOnly,
            )
        } else {
            (Vec::new(), profile::CliHomePolicy::Mask)
        };
        let hidden_cli = if hide_cli_creds {
            cli_homes.as_slice()
        } else {
            &[]
        };
        match &self.sandbox {
            Backend::Off(_) => (program, args),
            Backend::Seatbelt { rules, .. } => {
                let profile = profile::seatbelt_run(
                    rules,
                    writes.as_ref(),
                    hidden_cli,
                    readable,
                    writable,
                    login,
                );
                let mut a = vec!["-p".into(), profile.into(), program.into()];
                a.extend(args);
                (SANDBOX_EXEC.into(), a)
            }
            Backend::Bwrap {
                bwrap,
                steve_home,
                node_home,
            } => {
                if node_home.starts_with(steve_home.join("data")) {
                    for d in RUN_DIRS {
                        let _ = std::fs::create_dir_all(steve_home.join(d));
                    }
                }
                for d in NODE_PROTECTED {
                    if let Some(d) = d.strip_suffix('/') {
                        let _ = std::fs::DirBuilder::new()
                            .recursive(true)
                            .mode(0o700)
                            .create(node_home.join(d));
                    }
                }
                let plan = bwrap_plan(steve_home, node_home);
                let a = profile::bwrap_run(
                    &plan,
                    writes.as_ref(),
                    &cli_homes,
                    cli_home_policy,
                    readable,
                    writable,
                    cwd,
                    login,
                    hide_cli_creds,
                    program,
                    args,
                );
                (bwrap.clone(), a)
            }
        }
    }

    /// Wraps a read-only job (`acp_think` or `research`) on Linux using Bubblewrap with
    /// `--ro-bind / /`, control-plane hiding, sensitive home masking, and `--bind` only on
    /// `writable` (the run's scratch dir and declared harness state dirs).
    pub fn wrap_readonly(
        &self,
        program: PathBuf,
        args: Vec<OsString>,
        writable: &[PathBuf],
        chdir: Option<&Path>,
        user_home: &Path,
    ) -> (PathBuf, Vec<OsString>) {
        match &self.sandbox {
            Backend::Bwrap {
                bwrap,
                steve_home,
                node_home,
            } => bwrap_readonly_with_plan(
                bwrap,
                Some((steve_home, node_home)),
                program,
                args,
                &[],
                writable,
                chdir,
                user_home,
            ),
            _ => {
                if let Some(bwrap) = bwrap_path() {
                    bwrap_readonly_standalone(&bwrap, program, args, writable, chdir, user_home)
                } else {
                    (program, args)
                }
            }
        }
    }
    /// Wraps a host-side read-only Git probe on an untrusted workspace inside a read-only,
    /// network-disabled OS sandbox (`sandbox-exec` on macOS, `bwrap` on Linux) when available,
    /// hiding Steve/Node control planes and sensitive user-home directories and optionally opening
    /// ONLY the single validated `shadow_git_dir` (direct child of `<node_home>/staging/`)
    /// read-only. When an active sandbox backend with configured homes is used, an invalid
    /// `shadow_git_dir` is rejected with [`HostGitConfineError::InvalidShadowDir`]; when
    /// confinement or Steve/Node homes are unavailable, returns an unconfined [`WrappedHostGit`]
    /// without validating `shadow_git_dir`.
    #[allow(clippy::too_many_arguments)]
    pub fn wrap_readonly_host_git(
        &self,
        program: PathBuf,
        args: Vec<OsString>,
        readable: &[PathBuf],
        shadow_git_dir: Option<&Path>,
        chdir: Option<&Path>,
        user_home: Option<&Path>,
    ) -> Result<WrappedHostGit, HostGitConfineError> {
        match &self.sandbox {
            Backend::Off(why) => Ok(WrappedHostGit {
                program,
                args,
                unconfined_reason: Some(HostGitUnconfinedReason::BackendUnavailable(why.clone())),
            }),
            Backend::Seatbelt {
                rules,
                steve_home,
                node_home,
            } => {
                let Some(homes) = steve_home.as_deref().zip(node_home.as_deref()) else {
                    return Ok(WrappedHostGit {
                        program,
                        args,
                        unconfined_reason: Some(HostGitUnconfinedReason::MissingHomeDirs),
                    });
                };
                if shadow_git_dir.is_some()
                    && validate_host_git_shadow_dir(shadow_git_dir, homes).is_none()
                {
                    return Err(HostGitConfineError::InvalidShadowDir);
                }
                let profile = profile::readonly_host_git_seatbelt_with_rules(
                    homes,
                    rules,
                    user_home,
                    readable,
                    shadow_git_dir,
                );
                let mut a = vec!["-p".into(), profile.into(), program.into()];
                a.extend(args);
                Ok(WrappedHostGit {
                    program: SANDBOX_EXEC.into(),
                    args: a,
                    unconfined_reason: None,
                })
            }
            Backend::Bwrap {
                bwrap,
                steve_home,
                node_home,
            } => {
                for d in NODE_PROTECTED {
                    if let Some(d) = d.strip_suffix('/') {
                        let _ = std::fs::DirBuilder::new()
                            .recursive(true)
                            .mode(0o700)
                            .create(node_home.join(d));
                    }
                }
                let homes = (steve_home.as_path(), node_home.as_path());
                if shadow_git_dir.is_some()
                    && validate_host_git_shadow_dir(shadow_git_dir, homes).is_none()
                {
                    return Err(HostGitConfineError::InvalidShadowDir);
                }
                let plan = bwrap_plan(steve_home, node_home);
                let a = profile::readonly_host_git_bwrap_args(
                    &plan,
                    homes,
                    user_home,
                    readable,
                    shadow_git_dir,
                    chdir,
                    program,
                    args,
                );
                Ok(WrappedHostGit {
                    program: bwrap.clone(),
                    args: a,
                    unconfined_reason: None,
                })
            }
        }
    }

    /// Wraps a local mutating host-side Git command (`fingerprint_tree`, `worktree`, `rebase`,
    /// housekeeping cleanup, branch deletion) inside a network-disabled OS sandbox when available,
    /// hiding Steve/Node control planes and sensitive user-home directories while permitting writes
    /// strictly to validated non-protected `writable` paths and an optional single
    /// `shadow_git_dir`. When an active sandbox backend with configured homes is used, an invalid
    /// `shadow_git_dir` is rejected with [`HostGitConfineError::InvalidShadowDir`]; when
    /// confinement or Steve/Node homes are unavailable, returns an unconfined [`WrappedHostGit`]
    /// without validating `shadow_git_dir`.
    #[allow(clippy::too_many_arguments)]
    pub fn wrap_confined_host_git_write(
        &self,
        program: PathBuf,
        args: Vec<OsString>,
        readable: &[PathBuf],
        writable: &[PathBuf],
        shadow_git_dir: Option<&Path>,
        shadow_access: HostGitShadowAccess,
        chdir: Option<&Path>,
        user_home: Option<&Path>,
    ) -> Result<WrappedHostGit, HostGitConfineError> {
        match &self.sandbox {
            Backend::Off(why) => Ok(WrappedHostGit {
                program,
                args,
                unconfined_reason: Some(HostGitUnconfinedReason::BackendUnavailable(why.clone())),
            }),
            Backend::Seatbelt {
                rules,
                steve_home,
                node_home,
            } => {
                let Some(homes) = steve_home.as_deref().zip(node_home.as_deref()) else {
                    return Ok(WrappedHostGit {
                        program,
                        args,
                        unconfined_reason: Some(HostGitUnconfinedReason::MissingHomeDirs),
                    });
                };
                if shadow_git_dir.is_some()
                    && validate_host_git_shadow_dir(shadow_git_dir, homes).is_none()
                {
                    return Err(HostGitConfineError::InvalidShadowDir);
                }
                let profile = profile::confined_host_git_write_seatbelt_with_rules(
                    homes,
                    rules,
                    user_home,
                    readable,
                    writable,
                    shadow_git_dir,
                    shadow_access,
                );
                let mut a = vec!["-p".into(), profile.into(), program.into()];
                a.extend(args);
                Ok(WrappedHostGit {
                    program: SANDBOX_EXEC.into(),
                    args: a,
                    unconfined_reason: None,
                })
            }
            Backend::Bwrap {
                bwrap,
                steve_home,
                node_home,
            } => {
                for d in NODE_PROTECTED {
                    if let Some(d) = d.strip_suffix('/') {
                        let _ = std::fs::DirBuilder::new()
                            .recursive(true)
                            .mode(0o700)
                            .create(node_home.join(d));
                    }
                }
                let homes = (steve_home.as_path(), node_home.as_path());
                if shadow_git_dir.is_some()
                    && validate_host_git_shadow_dir(shadow_git_dir, homes).is_none()
                {
                    return Err(HostGitConfineError::InvalidShadowDir);
                }
                let plan = bwrap_plan(steve_home, node_home);
                let a = profile::confined_host_git_write_bwrap_args(
                    &plan,
                    homes,
                    user_home,
                    readable,
                    writable,
                    shadow_git_dir,
                    shadow_access,
                    chdir,
                    program,
                    args,
                );
                Ok(WrappedHostGit {
                    program: bwrap.clone(),
                    args: a,
                    unconfined_reason: None,
                })
            }
        }
    }
}

pub fn is_outer_sandbox_active(has_readonly_sandbox: bool, confine: Option<&Confine>) -> bool {
    has_readonly_sandbox || confine.is_some_and(|c| !matches!(c.sandbox, Backend::Off(_)))
}

pub fn bwrap_readonly_standalone(
    bwrap: &Path,
    program: PathBuf,
    args: Vec<OsString>,
    writable: &[PathBuf],
    chdir: Option<&Path>,
    user_home: &Path,
) -> (PathBuf, Vec<OsString>) {
    bwrap_readonly_with_plan(bwrap, None, program, args, &[], writable, chdir, user_home)
}

#[allow(clippy::too_many_arguments)]
fn bwrap_readonly_with_plan(
    bwrap: &Path,
    homes: Option<(&Path, &Path)>,
    program: PathBuf,
    args: Vec<OsString>,
    readable: &[PathBuf],
    writable: &[PathBuf],
    chdir: Option<&Path>,
    user_home: &Path,
) -> (PathBuf, Vec<OsString>) {
    let plan = homes.map(|(steve, node)| bwrap_plan(steve, node));
    let args = profile::bwrap_readonly(
        plan.as_ref(),
        homes,
        program,
        args,
        readable,
        writable,
        chdir,
        user_home,
    );
    (bwrap.to_path_buf(), args)
}

/// The built-in harnesses' own places under the owner's home (logins, tokens, history), hidden
/// from a session of another principal, whose harness keeps its state in its own directory.
fn cli_credential_paths(user_home: &Path) -> Vec<PathBuf> {
    let (dirs, files) = harness_home_places();
    dirs.iter()
        .chain(files.iter())
        .map(|rel| user_home.join(rel))
        .collect()
}

/// How a harness writes inside [`LoginStore::dir`]: either top-level files and sibling
/// lock/temp entries inside `dir` (Codex, Pi, Claude Code), or strictly inside declared
/// subdirectories (Kimi Code `credentials/` and `oauth/`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginStoreScope {
    DirectoryEntries,
    SubdirsOnly,
}

/// The Node's credential store of a harness a session uses although it may not see the Node's
/// harness directory ([`steve_harness_spec::Login`]): the directory, and the names in it the harness reads
/// and writes, renewing its sign-in included (a trailing `*` matches any rest of a name). So a
/// renewal is never made and then lost, which would spend the Node's sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginStore {
    pub dir: PathBuf,
    pub names: Vec<String>,
    pub scope: LoginStoreScope,
}

impl LoginStore {
    fn admits(&self, name: &str) -> bool {
        self.names.iter().any(|n| match n.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => n == name,
        })
    }
}

/// Where a run in a workspace may write (level 1 and up).
#[derive(Debug, Default)]
pub struct Places {
    pub dirs: Vec<PathBuf>,
    /// Single files (the harness's own settings file in the home).
    pub files: Vec<PathBuf>,
}

/// Toolchain and package caches under the user's home a run may write regardless of principal
/// isolation: what compilers and package managers write as a matter of course.
const HOME_CACHES: &[&str] = &[
    ".cache",
    "Library/Caches",
    ".npm",
    ".pnpm-store",
    "Library/pnpm",
    ".local/share/pnpm",
    ".yarn",
    ".bun",
    ".deno",
    ".cargo",
    ".rustup",
    "go",
    ".gradle",
    ".m2",
    ".nuget",
    ".gem",
    ".cocoapods",
];

/// What else a run in ambient mode (the owner's own harness state, `!isolated_state`) writes
/// under the home: the configuration and state roots tools write as a matter of course.
const HOME_AMBIENT: &[&str] = &[".local/state", ".config"];

/// Where the built-in harnesses keep their state under the user's home, as their adapters declare
/// it (`StateDir::home_places`): directories, then single files, home-relative.
fn harness_home_places() -> (Vec<String>, Vec<String>) {
    let (mut dirs, mut files) = (Vec::<String>::new(), Vec::<String>::new());
    for builtin in steve_harness_spec::builtins() {
        if let Some(sd) = &builtin.properties.state {
            let (d, f) = sd.home_places();
            for x in d {
                if !dirs.iter().any(|y| y == x) {
                    dirs.push(x.to_string());
                }
            }
            for x in f {
                if !files.iter().any(|y| y == x) {
                    files.push(x.to_string());
                }
            }
        }
    }
    (dirs, files)
}

/// Returns true if `path` equals or falls inside Steve's or the Node's protected control-plane
/// paths (`PROTECTED`, `NODE_FILES`, `NODE_PROTECTED`, or `steve_home` / `node_home` directly).
pub fn is_protected_path(path: &Path, steve_home: Option<&Path>, node_home: Option<&Path>) -> bool {
    let target = canonical_path(path);
    let matches_entry = |root: &Path, entry: &str| -> bool {
        if let Some(dir) = entry.strip_suffix('/') {
            target.starts_with(root.join(dir))
        } else if let Some(prefix) = entry.strip_suffix('*') {
            let prefix_path = root.join(prefix);
            match (prefix_path.parent(), prefix_path.file_name()) {
                (Some(parent), Some(pfx)) => {
                    target.parent() == Some(parent)
                        && target.file_name().is_some_and(|n| {
                            n.to_string_lossy().starts_with(&*pfx.to_string_lossy())
                        })
                }
                _ => false,
            }
        } else {
            let exact = root.join(entry);
            target == exact || target.starts_with(&exact)
        }
    };
    if let Some(nh) = node_home {
        let nh_canon = canonical_path(nh);
        if target == nh_canon
            || NODE_PROTECTED
                .iter()
                .any(|entry| matches_entry(&nh_canon, entry))
        {
            return true;
        }
    }
    if let Some(sh) = steve_home {
        let sh_canon = canonical_path(sh);
        if target == sh_canon
            || PROTECTED
                .iter()
                .chain(NODE_FILES.iter())
                .any(|entry| matches_entry(&sh_canon, entry))
        {
            return true;
        }
    }
    false
}

fn entry_ancestor_overlaps(root: &Path, entry: &str, target: &Path) -> bool {
    if let Some(dir) = entry.strip_suffix('/') {
        root.join(dir).starts_with(target)
    } else if let Some(prefix) = entry.strip_suffix('*') {
        let p = root.join(prefix);
        p.parent().is_some_and(|parent| parent.starts_with(target))
    } else {
        root.join(entry).starts_with(target)
    }
}

/// Returns true if `path` is protected ([`is_protected_path`]) OR is an ancestor of `steve_home`,
/// `node_home`, or any `PROTECTED` / `NODE_FILES` / `NODE_PROTECTED` descendant (which would
/// reopen protected entries if bound or allowed as a subpath).
pub fn overlaps_protected_path(
    path: &Path,
    steve_home: Option<&Path>,
    node_home: Option<&Path>,
) -> bool {
    if is_protected_path(path, steve_home, node_home) {
        return true;
    }
    let target = canonical_path(path);
    if let Some(nh) = node_home {
        let nh_canon = canonical_path(nh);
        if nh_canon.starts_with(&target)
            || NODE_PROTECTED
                .iter()
                .any(|entry| entry_ancestor_overlaps(&nh_canon, entry, &target))
        {
            return true;
        }
    }
    if let Some(sh) = steve_home {
        let sh_canon = canonical_path(sh);
        if sh_canon.starts_with(&target)
            || PROTECTED
                .iter()
                .chain(NODE_FILES.iter())
                .any(|entry| entry_ancestor_overlaps(&sh_canon, entry, &target))
        {
            return true;
        }
    }
    false
}

/// Returns true if `path` equals, falls inside, or is an ancestor of any `SEALED` path under
/// `steve_home`.
pub fn overlaps_sealed_path(path: &Path, steve_home: Option<&Path>) -> bool {
    let Some(sh) = steve_home else {
        return false;
    };
    let sh_canon = canonical_path(sh);
    let target = canonical_path(path);
    SEALED.iter().any(|entry| {
        let exact = sh_canon.join(entry.trim_end_matches('/'));
        target == exact || target.starts_with(&exact) || exact.starts_with(&target)
    })
}

/// Validates the single per-probe audited shadow Git directory that may be exposed narrowly after
/// control-plane masks: `shadow` must be a non-symlink directory that is a direct child of
/// canonical `<node_home>/staging/` (never `staging/` itself, never another control-plane dir).
pub(crate) fn validate_host_git_shadow_dir(
    shadow: Option<&Path>,
    homes: (&Path, &Path),
) -> Option<PathBuf> {
    let shadow = shadow?;
    let meta = std::fs::symlink_metadata(shadow).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    let real = canonical_path(shadow);
    let staging = canonical_path(&homes.1.join("staging"));
    if real != staging && real.parent() == Some(staging.as_path()) {
        Some(real)
    } else {
        None
    }
}

fn writable_places(
    cwd: &Path,
    writable: &[PathBuf],
    isolated_state: bool,
    user_home: Option<&Path>,
    steve_home: Option<&Path>,
    node_home: Option<&Path>,
) -> Places {
    writable_places_with(
        cwd,
        writable,
        isolated_state,
        user_home,
        steve_home,
        node_home,
        &|k| std::env::var_os(k),
    )
}

fn writable_places_with(
    cwd: &Path,
    writable: &[PathBuf],
    isolated_state: bool,
    user_home: Option<&Path>,
    steve_home: Option<&Path>,
    node_home: Option<&Path>,
    var: &impl Fn(&str) -> Option<OsString>,
) -> Places {
    let mut dirs: Vec<PathBuf> = vec![cwd.to_path_buf()];
    let home = user_home
        .map(Path::to_path_buf)
        .or_else(|| var("HOME").map(PathBuf::from));
    // A worktree's commits go into the repository it belongs to ONLY after strict structural
    // verification and control-plane / sealed / user-home / sibling-worktree safety checks.
    if let Some(common) = git_common_dir(cwd)
        && is_safe_worktree_common_dir(&common, steve_home, node_home, home.as_deref())
    {
        dirs.push(common);
    }
    dirs.extend(writable.iter().cloned());
    for t in ["/tmp", "/private/tmp", "/var/tmp", "/private/var/folders"] {
        dirs.push(PathBuf::from(t));
    }
    if let Some(t) = var("TMPDIR") {
        dirs.push(PathBuf::from(t));
    }
    let mut files = vec![];
    if let Some(home) = home {
        dirs.extend(HOME_CACHES.iter().map(|d| home.join(d)));
        if !isolated_state {
            let (harness_dirs, harness_files) = harness_home_places();
            dirs.extend(HOME_AMBIENT.iter().map(|d| home.join(d)));
            dirs.extend(harness_dirs.iter().map(|d| home.join(d)));
            files.extend(harness_files.iter().map(|f| home.join(f)));
        }
    }
    if let Some(extra) = var("STEVE_CONFINE_WRITABLE") {
        dirs.extend(std::env::split_paths(&extra).filter(|p| p.is_absolute()));
    }
    Places { dirs, files }
}

const EXTRA_SENSITIVE_COMMON_HOME_DIRS: [&str; 8] = [
    ".gnupg",
    ".kube",
    ".docker",
    ".config",
    ".npmrc",
    ".netrc",
    ".pypirc",
    ".git-credentials",
];

/// Returns `true` when `path` is safe to read/mount as Git metadata for host-side operations:
/// it must not overlap any protected Steve/Node control path, sealed release/build path,
/// `user_home` itself (or an ancestor of `user_home`), or any sensitive home subdirectory/file
/// (e.g. `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.config`, or CLI credential directories).
pub fn is_safe_host_git_metadata_dir(
    path: &Path,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
) -> bool {
    is_safe_git_metadata_dir_opt(path, Some(homes.0), Some(homes.1), user_home)
}

fn is_safe_git_metadata_dir_opt(
    path: &Path,
    steve_home: Option<&Path>,
    node_home: Option<&Path>,
    user_home: Option<&Path>,
) -> bool {
    let path_canon = canonical_path(path);
    if overlaps_protected_path(&path_canon, steve_home, node_home)
        || overlaps_sealed_path(&path_canon, steve_home)
    {
        return false;
    }
    if let Some(uh) = user_home {
        let uh_canon = canonical_path(uh);
        if path_canon == uh_canon || uh_canon.starts_with(&path_canon) {
            return false;
        }
        let sensitive = SENSITIVE_HOME_DIRS
            .iter()
            .chain(EXTRA_SENSITIVE_COMMON_HOME_DIRS.iter())
            .map(|rel| uh_canon.join(rel))
            .chain(cli_credential_paths(&uh_canon));
        for entry in sensitive {
            let entry_canon = canonical_path(&entry);
            if path_canon == entry_canon
                || path_canon.starts_with(&entry_canon)
                || entry_canon.starts_with(&path_canon)
            {
                return false;
            }
        }
    }
    true
}

/// Returns `true` when `path` is safe as a linked Git worktree's metadata or common directory:
/// passes [`is_safe_host_git_metadata_dir`] and rejects `<steve_home>/{worktrees,scratch}` and
/// `<node_home>/{worktrees,scratch}` so a forged `.git` pointer cannot target sibling workspaces.
pub fn is_safe_linked_worktree_metadata_dir(
    path: &Path,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
) -> bool {
    is_safe_worktree_common_dir(path, Some(homes.0), Some(homes.1), user_home)
}

/// Structurally verified canonical directories of a linked Git worktree (`<work_tree>/.git` file).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedLinkedWorktree {
    /// Canonical `<common>/worktrees/<id>` directory.
    pub real_gitdir: PathBuf,
    /// Canonical `<common>` directory containing non-symlink `HEAD` file and `objects` dir.
    pub common_dir: PathBuf,
}

/// Typed refusal returned by [`resolve_verified_linked_worktree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkedGitdirError {
    Unavailable(&'static str),
    Invalid(&'static str),
    Forbidden(&'static str),
}

impl std::fmt::Display for LinkedGitdirError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(msg) | Self::Invalid(msg) | Self::Forbidden(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for LinkedGitdirError {}

fn is_safe_worktree_common_dir(
    common: &Path,
    steve_home: Option<&Path>,
    node_home: Option<&Path>,
    user_home: Option<&Path>,
) -> bool {
    if !is_safe_git_metadata_dir_opt(common, steve_home, node_home, user_home) {
        return false;
    }
    let common_canon = canonical_path(common);
    for root in [steve_home, node_home].into_iter().flatten() {
        let root_canon = canonical_path(root);
        for sub in ["worktrees", "scratch"] {
            let area = canonical_path(&root_canon.join(sub));
            if common_canon.starts_with(&area) {
                return false;
            }
        }
    }
    true
}

fn read_regular_file_nofollow_capped(path: &Path, max_bytes: usize) -> Option<String> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() as usize > max_bytes {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn is_real_dir_no_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir())
}

fn is_real_file_no_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
}

/// Structurally verifies a linked Git worktree (`<work_tree>/.git` file) and resolves
/// `(real_gitdir, common_dir)` using `O_NOFOLLOW` reads and non-symlink checks: requires
/// `<common>/worktrees/<id>`, `<common>/{HEAD,objects}`, consistent non-symlink `commondir`, and
/// matching back-pointer `<common>/worktrees/<id>/gitdir` -> `<work_tree>/.git`.
pub fn resolve_verified_linked_worktree(
    work_tree: &Path,
) -> Result<VerifiedLinkedWorktree, LinkedGitdirError> {
    let wt_canon = std::fs::canonicalize(work_tree)
        .map_err(|_| LinkedGitdirError::Unavailable("worktree directory unavailable"))?;
    let dot_git = wt_canon.join(".git");
    let text = read_regular_file_nofollow_capped(&dot_git, MAX_GIT_POINTER_BYTES).ok_or(
        LinkedGitdirError::Forbidden("worktree .git must be a readable non-symlink regular file"),
    )?;
    let mut lines = text.lines();
    let first = lines
        .next()
        .ok_or(LinkedGitdirError::Invalid("empty .git pointer"))?;
    if lines.any(|l| !l.trim().is_empty()) {
        return Err(LinkedGitdirError::Invalid("multi-line .git pointer"));
    }
    let raw_gitdir = first
        .trim()
        .strip_prefix("gitdir:")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(LinkedGitdirError::Invalid("invalid .git pointer"))?;
    let gitdir_path = if Path::new(raw_gitdir).is_absolute() {
        PathBuf::from(raw_gitdir)
    } else {
        wt_canon.join(raw_gitdir)
    };
    if !is_real_dir_no_symlink(&gitdir_path) {
        return Err(LinkedGitdirError::Forbidden(
            "gitdir must be an existing non-symlink directory",
        ));
    }
    let real_gitdir = std::fs::canonicalize(&gitdir_path)
        .map_err(|_| LinkedGitdirError::Invalid("gitdir unavailable"))?;
    let wt_parent = real_gitdir.parent().ok_or(LinkedGitdirError::Forbidden(
        "gitdir must live under non-symlink <common>/worktrees/<id>",
    ))?;
    if wt_parent.file_name() != Some(std::ffi::OsStr::new("worktrees"))
        || !is_real_dir_no_symlink(wt_parent)
    {
        return Err(LinkedGitdirError::Forbidden(
            "gitdir must live under non-symlink <common>/worktrees/<id>",
        ));
    }
    let common_raw = wt_parent.parent().ok_or(LinkedGitdirError::Forbidden(
        "common gitdir must be a non-symlink directory",
    ))?;
    if !is_real_dir_no_symlink(common_raw) {
        return Err(LinkedGitdirError::Forbidden(
            "common gitdir must be a non-symlink directory",
        ));
    }
    let common_dir = std::fs::canonicalize(common_raw)
        .map_err(|_| LinkedGitdirError::Invalid("common gitdir unavailable"))?;
    if !is_real_file_no_symlink(&common_dir.join("HEAD"))
        || !is_real_dir_no_symlink(&common_dir.join("objects"))
    {
        return Err(LinkedGitdirError::Forbidden(
            "common gitdir must contain non-symlink HEAD file and objects directory",
        ));
    }
    let commondir_path = real_gitdir.join("commondir");
    let commondir_meta = std::fs::symlink_metadata(&commondir_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            LinkedGitdirError::Forbidden("missing worktree commondir file")
        } else {
            LinkedGitdirError::Invalid("commondir unavailable")
        }
    })?;
    if commondir_meta.file_type().is_symlink() || !commondir_meta.is_file() {
        return Err(LinkedGitdirError::Forbidden(
            "symlinked or non-regular commondir is forbidden",
        ));
    }
    let commondir_text = read_regular_file_nofollow_capped(&commondir_path, MAX_GIT_POINTER_BYTES)
        .ok_or(LinkedGitdirError::Forbidden(
            "unreadable or oversized commondir",
        ))?;
    let mut clines = commondir_text.lines();
    let c_first = clines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(LinkedGitdirError::Forbidden("empty commondir file"))?;
    if clines.any(|l| !l.trim().is_empty()) {
        return Err(LinkedGitdirError::Invalid("multi-line commondir"));
    }
    let resolved = if Path::new(c_first).is_absolute() {
        PathBuf::from(c_first)
    } else {
        real_gitdir.join(c_first)
    };
    if !is_real_dir_no_symlink(&resolved) {
        return Err(LinkedGitdirError::Forbidden(
            "symlinked or non-directory commondir target is forbidden",
        ));
    }
    if std::fs::canonicalize(&resolved).ok().as_ref() != Some(&common_dir) {
        return Err(LinkedGitdirError::Forbidden(
            "commondir does not match <common> parent",
        ));
    }
    let backlink_path = real_gitdir.join("gitdir");
    let backlink_text = read_regular_file_nofollow_capped(&backlink_path, MAX_GIT_POINTER_BYTES)
        .ok_or(LinkedGitdirError::Forbidden(
            "missing, symlinked, or unreadable worktree gitdir back-pointer",
        ))?;
    let mut blines = backlink_text.lines();
    let backlink_raw = blines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(LinkedGitdirError::Forbidden(
            "empty worktree gitdir back-pointer",
        ))?;
    if blines.any(|l| !l.trim().is_empty()) {
        return Err(LinkedGitdirError::Forbidden(
            "multi-line worktree gitdir back-pointer",
        ));
    }
    let backlink_dot_git = if Path::new(backlink_raw).is_absolute() {
        PathBuf::from(backlink_raw)
    } else {
        real_gitdir.join(backlink_raw)
    };
    if backlink_dot_git.file_name() != Some(std::ffi::OsStr::new(".git")) {
        return Err(LinkedGitdirError::Forbidden(
            "worktree gitdir back-pointer must target .git",
        ));
    }
    let backlink_parent = backlink_dot_git
        .parent()
        .ok_or(LinkedGitdirError::Forbidden(
            "worktree gitdir back-pointer has no parent",
        ))?;
    let backlink_wt = std::fs::canonicalize(backlink_parent).map_err(|_| {
        LinkedGitdirError::Forbidden("worktree gitdir back-pointer target unavailable")
    })?;
    if backlink_wt != wt_canon {
        return Err(LinkedGitdirError::Forbidden(
            "worktree gitdir back-pointer does not match worktree",
        ));
    }
    Ok(VerifiedLinkedWorktree {
        real_gitdir,
        common_dir,
    })
}

/// The `.git` common directory a linked worktree's `.git` file points into
/// (`<common>/worktrees/<id>`), verified via [`resolve_verified_linked_worktree`] so a forged
/// `.git` can never widen sandbox writes.
fn git_common_dir(cwd: &Path) -> Option<PathBuf> {
    resolve_verified_linked_worktree(cwd)
        .ok()
        .map(|v| v.common_dir)
}

/// What a new login shell of this user starts with (level 2): `$SHELL -l` from an empty
/// environment but for who the user is. `$SHELL` must be an absolute path so `env_clear()` on
/// macOS never falls back from `posix_spawn` to multithreaded `fork()`; a valid shell that cannot
/// report its environment gives a plain one.
fn login_env() -> std::io::Result<Vec<(OsString, OsString)>> {
    let keep = ["HOME", "USER", "LOGNAME", "SHELL", "TMPDIR"];
    let base: Vec<(String, OsString)> = keep
        .iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (k.to_string(), v)))
        .collect();
    login_env_for(std::env::var_os("SHELL"), base)
}

fn login_env_for(
    shell_env: Option<OsString>,
    base: Vec<(String, OsString)>,
) -> std::io::Result<Vec<(OsString, OsString)>> {
    let shell = match shell_env {
        Some(raw) => steve_runtime::process::require_absolute_program(raw.as_os_str(), "SHELL")?,
        None => PathBuf::from("/bin/sh"),
    };
    let out = std::process::Command::new(&shell)
        .args(["-l", "-c", "env -0"])
        .env_clear()
        .envs(base.iter().map(|(k, v)| (k, v)))
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("TERM", "xterm-256color")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let mut env: Vec<(OsString, OsString)> = match out {
        Ok(o) if o.status.success() => o
            .stdout
            .split(|b| *b == 0)
            .filter_map(|kv| {
                let kv = std::str::from_utf8(kv).ok()?;
                let (k, v) = kv.split_once('=')?;
                // the shell's own bookkeeping is not the user's environment
                (!k.is_empty() && !matches!(k, "_" | "SHLVL" | "PWD" | "OLDPWD"))
                    .then(|| (OsString::from(k), OsString::from(v)))
            })
            .collect(),
        _ => vec![],
    };
    for (k, v) in base {
        if !env.iter().any(|(e, _)| e == k.as_str()) {
            env.push((k.into(), v));
        }
    }
    if !env.iter().any(|(k, _)| k == "PATH") {
        env.push((
            "PATH".into(),
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".into(),
        ));
    }
    if !env.iter().any(|(k, _)| k == "LANG") {
        env.push(("LANG".into(), "en_US.UTF-8".into()));
    }
    Ok(env)
}
/// Whether runs use the system sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxMode {
    /// Use it when the platform has it; otherwise rely on layers 1 and 2 (logged once at startup).
    #[default]
    Auto,
    /// Refuse to run without it.
    Required,
    /// Never (tests of the other layers only).
    Off,
}

/// Whether a run under `mode` is sandboxed; `None` when `Required` but unavailable.
pub fn decide(mode: SandboxMode) -> Option<bool> {
    match mode {
        SandboxMode::Off => Some(false),
        SandboxMode::Auto => Some(available()),
        SandboxMode::Required => available().then_some(true),
    }
}

/// The OS sandbox a Node with these homes and this `STEVE_CONFINE` would give its runs
/// (`seatbelt`, `bubblewrap`), or why none: what `steve-hub --check-config` reports before a switch.
pub fn confinement(
    steve_home: &Path,
    node_home: &Path,
    mode: Option<String>,
) -> Result<&'static str, String> {
    Confine::choose(steve_home, node_home, mode).state()
}

/// A sandbox for programs the Hub itself starts outside any run (the library's stdio MCP servers it
/// proxies): the same one this Node's runs get, so what such a program does cannot reach Steve's
/// secrets, keys and databases either. Without a sandbox here, programs start as they are.
#[derive(Clone)]
pub struct Sandbox(Confine);

/// Extra OS CPU-time headroom (seconds) above the wall-clock timeout so QuickJS's own interrupt
/// handler fires cleanly before the kernel sends `SIGXCPU`/`SIGKILL`.
pub const PURE_COMPUTE_CPU_HEADROOM_SECS: u64 = 2;

/// Maximum open file descriptors for a pure-compute workflow step subprocess (stdin/stdout/stderr
/// plus dynamic loader headroom).
pub const PURE_COMPUTE_MAX_OPEN_FILES: u64 = 64;

/// Maximum regular file size writable by a pure-compute subprocess (`0` bytes).
pub const PURE_COMPUTE_MAX_FILE_SIZE_BYTES: u64 = 0;

/// Maximum core dump size for a pure-compute subprocess (`0` bytes).
pub const PURE_COMPUTE_MAX_CORE_BYTES: u64 = 0;

/// Virtual address-space ceiling applied on Linux (`512 MiB`, well above QuickJS's 32 MiB heap and
/// the `steve-hub` executable mapping, while capping native allocation bombs).
pub const PURE_COMPUTE_LINUX_AS_BYTES: u64 = 512 * 1024 * 1024;

/// OS resource limits (`setrlimit`) enforced on pure-compute workflow step subprocesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PureComputeLimits {
    pub cpu_seconds: u64,
    pub max_file_size_bytes: u64,
    pub max_core_bytes: u64,
    pub max_open_files: u64,
    pub max_address_space_bytes: Option<u64>,
}

impl PureComputeLimits {
    /// Builds conservative OS rlimits derived from the step's wall-clock budget.
    pub fn for_wall_time(wall_time: std::time::Duration) -> Self {
        Self {
            cpu_seconds: wall_time
                .as_secs()
                .max(1)
                .saturating_add(PURE_COMPUTE_CPU_HEADROOM_SECS),
            max_file_size_bytes: PURE_COMPUTE_MAX_FILE_SIZE_BYTES,
            max_core_bytes: PURE_COMPUTE_MAX_CORE_BYTES,
            max_open_files: PURE_COMPUTE_MAX_OPEN_FILES,
            #[cfg(target_os = "linux")]
            max_address_space_bytes: Some(PURE_COMPUTE_LINUX_AS_BYTES),
            #[cfg(not(target_os = "linux"))]
            max_address_space_bytes: None,
        }
    }

    /// Applies these resource limits to the current process (used both in `pre_exec` and at the
    /// start of `steve-hub --workflow-step`). Clamps requested limits to existing hard ceilings so
    /// unprivileged processes never fail with `EPERM`.
    pub fn apply_self(&self) {
        apply_rlimit_capped(libc::RLIMIT_CPU, self.cpu_seconds);
        apply_rlimit_capped(libc::RLIMIT_FSIZE, self.max_file_size_bytes);
        apply_rlimit_capped(libc::RLIMIT_CORE, self.max_core_bytes);
        apply_rlimit_capped(libc::RLIMIT_NOFILE, self.max_open_files);
        if let Some(as_bytes) = self.max_address_space_bytes {
            apply_rlimit_capped(libc::RLIMIT_AS, as_bytes);
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
type RlimitResource = libc::__rlimit_resource_t;
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
type RlimitResource = libc::c_int;

fn apply_rlimit_capped(resource: RlimitResource, limit: u64) {
    // SAFETY: `getrlimit`/`setrlimit` operate solely on a stack-allocated POD `rlimit` struct
    // with no heap allocations or locks (async-signal-safe for `pre_exec`).
    unsafe {
        let mut cur = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(resource, &mut cur) != 0 {
            return;
        }
        let target = limit as libc::rlim_t;
        let next_max = if cur.rlim_max == libc::RLIM_INFINITY {
            target
        } else {
            cur.rlim_max.min(target)
        };
        let next = libc::rlimit {
            rlim_cur: next_max,
            rlim_max: next_max,
        };
        let _ = libc::setrlimit(resource, &next);
    }
}

fn standalone_pure_compute_backend() -> &'static Option<StandalonePureBackend> {
    static DETECTED: std::sync::OnceLock<Option<StandalonePureBackend>> =
        std::sync::OnceLock::new();
    DETECTED.get_or_init(|| {
        #[cfg(target_os = "macos")]
        {
            if seatbelt_works() {
                return Some(StandalonePureBackend::Seatbelt);
            }
        }
        #[cfg(target_os = "linux")]
        {
            // `bwrap_path()` already runs the shared `probe::detect(None)` availability check.
            if let Some(bwrap) = bwrap_path() {
                return Some(StandalonePureBackend::Bwrap(bwrap));
            }
        }
        None
    })
}

enum StandalonePureBackend {
    #[cfg(target_os = "macos")]
    Seatbelt,
    #[cfg(target_os = "linux")]
    Bwrap(PathBuf),
}

impl Sandbox {
    /// The sandbox for a Steve with these homes, tried once (`STEVE_CONFINE` as for runs).
    pub fn open(steve_home: &Path, node_home: &Path) -> Sandbox {
        Sandbox(Confine::open(steve_home, node_home))
    }

    /// The sandbox selected for an explicit `STEVE_CONFINE` mode string (tests and diagnostics).
    pub fn choose(steve_home: &Path, node_home: &Path, mode: Option<String>) -> Sandbox {
        Sandbox(Confine::choose(steve_home, node_home, mode))
    }

    /// The active OS sandbox backend (`seatbelt`, `bubblewrap`), or why runs would be unconfined.
    pub fn state(&self) -> Result<&'static str, String> {
        self.0.state()
    }

    /// Whether an OS sandbox backend is active.
    pub fn is_confined(&self) -> bool {
        self.0.state().is_ok()
    }

    /// Starts a pure-compute subprocess (`steve-hub --workflow-step`) inside a read-only,
    /// no-network OS sandbox (`seatbelt` on macOS, `bubblewrap` on Linux) with an empty temporary
    /// `cwd`, cleared environment, process-group SIGKILL cleanup on Drop, and OS `setrlimit` caps.
    pub fn spawn_pure_compute(
        sandbox: Option<&Self>,
        program: PathBuf,
        args: Vec<std::ffi::OsString>,
        limits: PureComputeLimits,
    ) -> std::io::Result<CapabilityProcess> {
        let cwd = tempfile::Builder::new()
            .prefix("steve-wf-step-")
            .tempdir()?;
        let user_home = std::env::var_os("HOME").map(PathBuf::from);
        let (wrapped_program, wrapped_args) = match sandbox.map(|s| &s.0.sandbox) {
            Some(Backend::Seatbelt {
                rules,
                steve_home,
                node_home,
            }) => {
                let homes = steve_home.as_deref().zip(node_home.as_deref());
                let exec_program =
                    profile::pure_compute_seatbelt_program(homes, user_home.as_deref(), &program);
                let profile = profile::pure_compute_seatbelt_with_rules(
                    homes,
                    Some(rules),
                    user_home.as_deref(),
                    Some(exec_program.as_path()),
                );
                let mut a = vec!["-p".into(), profile.into(), exec_program.into()];
                a.extend(args);
                (PathBuf::from(SANDBOX_EXEC), a)
            }
            Some(Backend::Bwrap {
                bwrap,
                steve_home,
                node_home,
            }) => {
                let plan = bwrap_plan(steve_home, node_home);
                let a = profile::pure_compute_bwrap_args(
                    Some(&plan),
                    user_home.as_deref(),
                    cwd.path(),
                    program,
                    args,
                );
                (bwrap.clone(), a)
            }
            Some(Backend::Off(_)) => (program, args),
            None => match standalone_pure_compute_backend() {
                #[cfg(target_os = "macos")]
                Some(StandalonePureBackend::Seatbelt) => {
                    let exec_program = profile::pure_compute_seatbelt_program(
                        None,
                        user_home.as_deref(),
                        &program,
                    );
                    let profile = profile::pure_compute_seatbelt_with_rules(
                        None,
                        None,
                        user_home.as_deref(),
                        Some(exec_program.as_path()),
                    );
                    let mut a = vec!["-p".into(), profile.into(), exec_program.into()];
                    a.extend(args);
                    (PathBuf::from(SANDBOX_EXEC), a)
                }
                #[cfg(target_os = "linux")]
                Some(StandalonePureBackend::Bwrap(bwrap)) => {
                    let a = profile::pure_compute_bwrap_args(
                        None,
                        user_home.as_deref(),
                        cwd.path(),
                        program,
                        args,
                    );
                    (bwrap.clone(), a)
                }
                None => (program, args),
            },
        };

        let launch_program = steve_runtime::process::resolve_program(
            wrapped_program.as_os_str(),
            None,
            Some(cwd.path()),
        )?;
        let mut command = tokio::process::Command::new(launch_program);
        command
            .args(wrapped_args)
            .env_clear()
            .current_dir(cwd.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);

        // SAFETY: `PureComputeLimits::apply_self` calls only async-signal-safe `getrlimit` and
        // `setrlimit` on stack POD structs (zero heap allocation, zero locks).
        unsafe {
            command.pre_exec(move || {
                limits.apply_self();
                Ok(())
            });
        }

        let child = command.spawn()?;
        Ok(CapabilityProcess { child, _cwd: cwd })
    }

    /// Starts a local capability server with private temporary cwd, piped MCP stdio and this
    /// sandbox (including the fresh level-2 environment). Dropping it stops its process group and
    /// removes the scratch directory. Refuses to spawn when no OS sandbox backend is active.
    pub fn spawn_capability(
        sandbox: &Self,
        program: PathBuf,
        args: Vec<std::ffi::OsString>,
        env: Vec<(String, String)>,
    ) -> std::io::Result<CapabilityProcess> {
        if let Err(why) = sandbox.state() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("capability process requires an active OS sandbox: {why}"),
            ));
        }
        let cwd = tempfile::Builder::new().prefix("steve-mcp-").tempdir()?;
        let fresh = sandbox.0.fresh_env();
        let child_path = steve_runtime::process::effective_path(
            fresh.is_some(),
            fresh
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.as_os_str(), Some(v.as_os_str())))
                .chain(env.iter().map(|(k, v)| {
                    (
                        std::ffi::OsStr::new(k.as_str()),
                        Some(std::ffi::OsStr::new(v.as_str())),
                    )
                })),
        );
        let resolved_program = steve_runtime::process::resolve_program(
            program.as_os_str(),
            child_path.as_deref(),
            Some(cwd.path()),
        )?;
        let (wrapped_program, args) =
            sandbox
                .0
                .wrap_in(resolved_program, args, &[], &[], Some(cwd.path()));
        let launch_program = steve_runtime::process::resolve_program(
            wrapped_program.as_os_str(),
            child_path.as_deref(),
            Some(cwd.path()),
        )?;
        let mut command = tokio::process::Command::new(launch_program);
        if let Some(fresh) = fresh {
            command.env_clear().envs(fresh.iter().cloned());
        }
        let child = command
            .args(args)
            .current_dir(cwd.path())
            .envs(env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        Ok(CapabilityProcess { child, _cwd: cwd })
    }
}

/// A capability process owned by the Hub, started through the shared sandbox face.
pub struct CapabilityProcess {
    pub child: tokio::process::Child,
    _cwd: tempfile::TempDir,
}

impl Drop for CapabilityProcess {
    fn drop(&mut self) {
        // The child has not been waited/reaped, so its id cannot have been reused. Stop wrapper
        // descendants too (npx and similar launchers), not just the immediate child.
        if let Some(pid) = self.child.id() {
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shell reports readiness from inside its sandbox, then reads only after the parent
    /// creates the file. Timeouts bound broken I/O; neither side guesses when the other ran.
    async fn read_late_file(
        confine: &Confine,
        file: &Path,
        cwd: Option<&Path>,
    ) -> std::process::Output {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{Duration, timeout};

        let (program, args) = confine.wrap_in(
            "/bin/sh".into(),
            vec![
                "-c".into(),
                "printf 'ready\\n'; IFS= read -r signal || exit 97; exec cat \"$1\"".into(),
                "late-file-probe".into(),
                file.as_os_str().to_owned(),
            ],
            &[],
            &[],
            cwd,
        );
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut ready = [0; 6];
        timeout(
            Duration::from_secs(5),
            child.stdout.as_mut().unwrap().read_exact(&mut ready),
        )
        .await
        .expect("sandbox readiness")
        .unwrap();
        assert_eq!(&ready, b"ready\n");
        std::fs::write(file, "late").unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"go\n")
            .await
            .unwrap();
        timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .expect("late-file read completed")
            .unwrap()
    }

    #[tokio::test]
    async fn the_late_file_barrier_allows_a_read_without_confinement() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("late");
        let confine = Confine::choose(t.path(), t.path(), Some("off".into()));
        let output = read_late_file(&confine, &file, None).await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"late");
    }

    #[test]
    fn off_when_asked_or_unknown() {
        let h = Path::new("/nonexistent-steve-home");
        assert!(!Confine::choose(h, h, Some("off".into())).on());
        let c = Confine::choose(h, h, Some("maybe".into()));
        assert!(
            matches!(&c.sandbox, Backend::Off(why) if why.contains("maybe")),
            "{c:?}"
        );
        let (p, a) = c.wrap("/bin/echo".into(), vec!["x".into()], &[]);
        assert_eq!(
            (p, a),
            (PathBuf::from("/bin/echo"), vec![OsString::from("x")])
        );
    }

    #[test]
    fn bwrap_masks_the_home_then_binds_the_run_dirs_back() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        std::fs::create_dir_all(home.join("signing")).unwrap();
        std::fs::write(home.join("steve.env"), "").unwrap();
        let c = Confine {
            sandbox: Backend::Bwrap {
                bwrap: "/usr/bin/bwrap".into(),
                steve_home: home.clone(),
                node_home: home.join("data/node"),
            },
            files: false,
            env: None,
        };
        let real = std::fs::canonicalize(&home).unwrap();
        let (p, a) = c.wrap_in(
            "/bin/sh".into(),
            vec!["-c".into(), "x".into()],
            &[],
            &[],
            Some(&home.join("worktrees")),
        );
        assert_eq!(p, PathBuf::from("/usr/bin/bwrap"));
        let a: Vec<String> = a.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        let at = |s: &str| a.iter().position(|x| x == s).unwrap();
        let r = |rel: &str| real.join(rel).to_string_lossy().into_owned();
        let home_s = real.to_string_lossy().into_owned();
        assert_eq!(a[at(&home_s) - 1], "--tmpfs", "the whole home masked first");
        assert_eq!(
            a[at("--chdir") + 1],
            r("worktrees"),
            "into the run's own directory"
        );
        // the run directories exist and are bound back writable, then the Node's secrets hidden
        assert_eq!(a[at(&r("worktrees")) - 1], "--bind");
        assert_eq!(a[at(&r("scratch")) - 1], "--bind");
        assert_eq!(a[at(&r("data/node")) - 1], "--bind");
        assert_eq!(a[at(&r("data/node/secrets")) - 1], "--tmpfs");
        assert!(real.join("data/node/secrets").is_dir());
        assert!(
            at(&home_s) < at(&r("data/node")) && at(&r("data/node")) < at(&r("data/node/secrets"))
        );
        // nothing else of the home is named: the mask hides it
        assert!(
            !a.iter()
                .any(|x| x.ends_with("signing") || x.ends_with("steve.env"))
        );
        assert_eq!(&a[a.len() - 4..], ["--", "/bin/sh", "-c", "x"]);
    }

    /// On this Mac: a run cannot read the Node's secrets but reads what it was given.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_wrapped_command_cannot_read_the_control_plane() {
        if !seatbelt_works() {
            eprintln!("skipped: no seatbelt here (inside a sandbox already?)");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap().join("home");
        let node = home.join("data/node");
        std::fs::create_dir_all(node.join("secrets/op1")).unwrap();
        std::fs::create_dir_all(home.join("signing")).unwrap();
        std::fs::write(home.join("signing/k"), "k").unwrap();
        std::fs::write(node.join("secrets/op1/V"), "v").unwrap();
        let c = Confine::choose(&home, &node, None);
        assert!(c.on(), "{c:?}");
        let run = |cmd: String, readable: &[PathBuf]| {
            let (p, a) = c.wrap("/bin/sh".into(), vec!["-c".into(), cmd.into()], readable);
            std::process::Command::new(p)
                .args(a)
                .status()
                .unwrap()
                .success()
        };
        assert!(!run(format!("cat {}/signing/k", home.display()), &[]));
        assert!(!run(format!("cat {}/secrets/op1/V", node.display()), &[]));
        let given = [node.join("secrets/op1")];
        assert!(run(format!("cat {}/secrets/op1/V", node.display()), &given));
        assert!(run("true".into(), &[]));
        let output = read_late_file(&c, &home.join("steve.env.new"), None).await;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }

    /// On a Linux machine with bubblewrap: the Hub's home is hidden whole, files the Hub writes
    /// there after the run started included, the run directories stay writable, a command's own
    /// secrets stay readable, and `/proc/<parent>/root` is no way around it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_wrapped_command_cannot_reach_the_control_plane_on_linux() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap().join("home");
        let node = home.join("data/node");
        for d in ["signing", "worktrees/ST-1", "data/node/secrets/op1"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        std::fs::write(home.join("signing/k"), "k").unwrap();
        std::fs::write(home.join("steve.env"), "STEVE_X=1").unwrap();
        std::fs::write(node.join("node.sqlite3"), "j").unwrap();
        std::fs::write(node.join("secrets/op1/V"), "v").unwrap();
        let c = Confine::choose(&home, &node, Some("on".into()));
        if !c.on() {
            assert!(
                !std::env::var("STEVE_TEST_REQUIRE_SANDBOX").is_ok_and(|v| v == "1"),
                "STEVE_TEST_REQUIRE_SANDBOX=1, but bubblewrap confinement is unavailable: {c:?}"
            );
            eprintln!("skipped: {c:?}");
            return;
        }
        let h = home.display();
        let run = |cmd: String, readable: &[PathBuf]| {
            let (p, a) = c.wrap_in(
                "/bin/sh".into(),
                vec!["-c".into(), cmd.into()],
                readable,
                &[],
                Some(&home.join("worktrees/ST-1")),
            );
            std::process::Command::new(p).args(a).output().unwrap()
        };
        let ok = |cmd: String, readable: &[PathBuf]| {
            let o = run(cmd.clone(), readable);
            assert!(o.status.success(), "{cmd}: {o:?}");
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        let no = |cmd: String| {
            let o = run(cmd.clone(), &[]);
            assert!(!o.status.success(), "allowed: {cmd}: {o:?}");
        };
        no(format!("cat {h}/signing/k"));
        no(format!("cat {h}/steve.env"));
        no(format!("cat {}/node.sqlite3", node.display()));
        no(format!("cat {}/secrets/op1/V", node.display()));
        no(format!("cat /proc/$PPID/root{h}/signing/k"));
        // its own directory, the run's cwd
        assert_eq!(
            ok("echo hi > f && cat f && pwd".into(), &[]),
            format!("hi\n{h}/worktrees/ST-1\n")
        );
        assert_eq!(
            ok(
                format!("cat {}/secrets/op1/V", node.display()),
                &[node.join("secrets/op1")]
            ),
            "v"
        );
        // a file the Hub writes after the run started is hidden too
        let output = read_late_file(
            &c,
            &home.join("steve.env.new"),
            Some(&home.join("worktrees/ST-1")),
        )
        .await;
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }

    /// Level 1 on this Mac: a run writes in its own places and nowhere else; reads stay open.
    #[cfg(target_os = "macos")]
    #[test]
    fn level_one_keeps_writes_to_the_runs_places() {
        if !seatbelt_works() {
            eprintln!("skipped: no seatbelt here (inside a sandbox already?)");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let (ws, other) = (root.join("ws"), root.join("other"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("r"), "readable").unwrap();
        // only the workspace here (the real list opens the temporary directories too)
        let profile = format!(
            "(version 1)\n(allow default)\n{}",
            seatbelt_writes(&Places {
                dirs: vec![ws.clone()],
                files: vec![]
            })
        );
        let sh = |cmd: String| {
            std::process::Command::new(SANDBOX_EXEC)
                .args(["-p", &profile, "/bin/sh", "-c", &cmd])
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(sh(format!("echo x > {}/f", ws.display())));
        assert!(!sh(format!("echo x > {}/f", other.display())));
        assert!(sh(format!("cat {}/r > /dev/null", other.display())));
        assert!(!other.join("f").exists());
    }

    /// A worktree's commits go into its repository's `.git`, which level 1 lets it write.
    #[test]
    fn a_worktree_finds_its_repository() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let git = |dir: &Path, args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@t")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@t")
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&repo, &["worktree", "add", "-q", "../wt"]);
        assert_eq!(git_common_dir(&root.join("wt")), Some(repo.join(".git")));
        assert_eq!(
            git_common_dir(&repo),
            None,
            "a repository itself needs nothing more"
        );
    }

    /// Level 2: runs start from what a login shell gives the user, not from the Node's process.
    #[test]
    fn level_two_is_a_fresh_login_environment() {
        // SAFETY: a variable only this test sets and reads
        unsafe { std::env::set_var("STEVE_CONFINE_TEST_ONLY_HERE", "1") };
        let env = login_env().unwrap();
        let has = |k: &str| env.iter().any(|(e, _)| e == k);
        assert!(has("HOME") && has("PATH") && has("LANG"), "{env:?}");
        assert!(!has("STEVE_CONFINE_TEST_ONLY_HERE"), "inherited: {env:?}");
        let h = Path::new("/nonexistent-steve-home");
        let c = Confine::choose(h, h, Some("2".into()));
        assert_eq!(c.fresh_env().is_some(), c.on(), "{c:?}");
        let c = Confine::choose(h, h, Some("1".into()));
        assert!(c.fresh_env().is_none());
        assert!(!Confine::choose(h, h, Some("0".into())).on());
    }

    #[test]
    fn login_env_rejects_non_absolute_shell() {
        for bad in ["", "zsh", "./sh", "bin/bash"] {
            let err = login_env_for(Some(OsString::from(bad)), vec![]).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad}: {err}");
            assert!(err.to_string().contains("SHELL"), "{bad}: {err}");
            if !bad.is_empty() {
                assert!(err.to_string().contains(bad), "{bad}: {err}");
            }
        }
    }

    #[tokio::test]
    async fn spawn_capability_resolves_bare_program_against_child_path() {
        let dir = tempfile::tempdir().unwrap();
        let custom_path = dir.path().display().to_string();
        let synthetic_sandbox = Sandbox(Confine {
            sandbox: Backend::Seatbelt {
                rules: String::new(),
                steve_home: None,
                node_home: None,
            },
            files: false,
            env: Some(std::sync::Arc::new(vec![(
                OsString::from("PATH"),
                OsString::from(&custom_path),
            )])),
        });
        let err = Sandbox::spawn_capability(
            &synthetic_sandbox,
            PathBuf::from("missing-mcp-tool"),
            vec![],
            vec![],
        )
        .err()
        .expect("missing program must fail before spawn");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
        assert!(
            err.to_string().contains("missing-mcp-tool") && err.to_string().contains(&custom_path),
            "{err}"
        );

        let override_dir = tempfile::tempdir().unwrap();
        let override_path = override_dir.path().display().to_string();
        let err = Sandbox::spawn_capability(
            &synthetic_sandbox,
            PathBuf::from("missing-mcp-tool"),
            vec![],
            vec![("PATH".into(), override_path.clone())],
        )
        .err()
        .expect("env PATH override must take precedence");
        assert!(
            err.to_string().contains("missing-mcp-tool")
                && err.to_string().contains(&override_path),
            "{err}"
        );

        // When a real OS sandbox is available on this host, verify bare-name launch succeeds via PATH.
        let real = Sandbox::choose(dir.path(), dir.path(), Some("1".into()));
        if real.is_confined() {
            use std::os::unix::fs::PermissionsExt;
            let script = dir.path().join("fake-mcp");
            std::fs::write(&script, "#!/bin/sh\nprintf 'ok\\n'\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut proc = Sandbox::spawn_capability(
                &real,
                PathBuf::from("fake-mcp"),
                vec![],
                vec![("PATH".into(), custom_path)],
            )
            .unwrap();
            let mut out = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut proc.child.stdout.take().unwrap(), &mut out)
                .await
                .unwrap();
            assert!(proc.child.wait().await.unwrap().success());
            assert_eq!(out, b"ok\n");
        }
    }

    #[test]
    fn isolated_runs_write_no_harness_home_of_the_owner() {
        let t = tempfile::tempdir().unwrap();
        let fake_home = t.path().join("home");
        std::fs::create_dir_all(&fake_home).unwrap();
        let ws = t.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let isolated = writable_places(&ws, &[], true, Some(&fake_home), None, None);
        assert!(!isolated.dirs.contains(&fake_home.join(".claude")));
        assert!(!isolated.dirs.contains(&fake_home.join(".config")));
        assert!(!isolated.files.contains(&fake_home.join(".claude.json")));

        let ambient = writable_places(&ws, &[], false, Some(&fake_home), None, None);
        assert!(ambient.dirs.contains(&fake_home.join(".claude")));
        assert!(ambient.dirs.contains(&fake_home.join(".config/goose")));
        assert!(ambient.dirs.contains(&fake_home.join(".config")));
        assert!(ambient.files.contains(&fake_home.join(".claude.json")));

        let creds = cli_credential_paths(&fake_home);
        assert!(creds.contains(&fake_home.join(".claude.json")));
        assert!(creds.contains(&fake_home.join(".qoder.json")));
        assert!(creds.contains(&fake_home.join(".local/share/opencode")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn non_owner_seatbelt_denies_ambient_cli_credentials() {
        if !seatbelt_works() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let fake_home = root.join("u");
        let ws = root.join("ws");
        let principal_state = root.join("node/state/p1/harness");
        std::fs::create_dir_all(fake_home.join(".local/share/opencode")).unwrap();
        std::fs::write(fake_home.join(".local/share/opencode/auth.json"), "secret").unwrap();
        std::fs::write(fake_home.join(".claude.json"), "{\"oauth\":\"tok\"}").unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&principal_state).unwrap();
        std::fs::write(principal_state.join("ok.txt"), "mine").unwrap();

        let c = Confine::choose(&root.join("steve"), &root.join("node"), Some("1".into()));
        let run = |cmd: String, hide: bool| {
            let (p, a) = c.wrap_in_mode(
                "/bin/sh".into(),
                vec!["-c".into(), cmd.into()],
                &[],
                std::slice::from_ref(&principal_state),
                Some(&ws),
                true,
                hide,
                Some(&fake_home),
                None,
            );
            std::process::Command::new(p)
                .args(a)
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(!run(
            format!(
                "cat {}/.local/share/opencode/auth.json",
                fake_home.display()
            ),
            true
        ));
        assert!(!run(
            format!("cat {}/.claude.json", fake_home.display()),
            true
        ));
        assert!(run(
            format!("cat {}/ok.txt", principal_state.display()),
            true
        ));
    }

    #[test]
    fn the_nodes_sign_in_store_opens_its_names_only() {
        let t = tempfile::tempdir().unwrap();
        let store = t.path().canonicalize().unwrap().join(".claude");
        std::fs::create_dir_all(store.join("skills")).unwrap();
        std::fs::create_dir_all(store.join(".storage-write.lock")).unwrap();
        std::fs::write(store.join(".credentials.json"), "{}").unwrap();
        std::fs::write(store.join("CLAUDE.md"), "own").unwrap();
        let l = LoginStore {
            dir: store.clone(),
            names: vec![
                ".credentials.json".into(),
                ".storage-write.lock".into(),
                ".credentials.json.tmp.*".into(),
            ],
            scope: LoginStoreScope::DirectoryEntries,
        };
        // Bubblewrap: the directory bound, everything else in it hidden again
        let mut a = vec![];
        bwrap_login(&mut a, &l, profile::LoginExposure::HideOthers, &[], None);
        let a: Vec<String> = a.iter().map(|x| x.to_string_lossy().into_owned()).collect();
        let s = |p: &Path| p.to_string_lossy().into_owned();
        assert_eq!(a[..3], ["--bind".to_string(), s(&store), s(&store)]);
        let at = |path: String| a.iter().position(|x| *x == path).map(|i| a[i - 1].clone());
        assert_eq!(at(s(&store.join("skills"))).as_deref(), Some("--tmpfs"));
        assert_eq!(
            at(s(&store.join("CLAUDE.md"))).as_deref(),
            Some("/dev/null")
        );
        assert_eq!(at(s(&store.join(".credentials.json"))), None);
        assert_eq!(at(s(&store.join(".storage-write.lock"))), None);
        // Seatbelt: those names, and what is under them, by one rule after the hiding
        let rules = seatbelt_login(&l);
        assert!(
            rules.contains(r"/(\.credentials\.json|\.storage-write\.lock|\.credentials\.json\.tmp\.[^/]*)(/.*)?$"),
            "{rules}"
        );
        assert!(
            seatbelt_login(&LoginStore {
                dir: store,
                names: vec![],
                scope: LoginStoreScope::DirectoryEntries,
            })
            .is_empty()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn owner_seatbelt_can_lock_pis_linked_auth_but_not_write_other_files_in_the_store() {
        if !seatbelt_works() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let store = root.join("node-pi");
        let state = root.join("principal-pi");
        std::fs::create_dir(&store).unwrap();
        std::fs::create_dir(&state).unwrap();
        let auth = store.join("auth.json");
        std::fs::write(&auth, "{}").unwrap();
        let link = state.join("auth.json");
        std::os::unix::fs::symlink(&auth, &link).unwrap();
        let login = LoginStore {
            dir: store.clone(),
            names: steve_harness_spec::spec("pi", None)
                .properties
                .state
                .unwrap()
                .login
                .store_names(),
            scope: LoginStoreScope::DirectoryEntries,
        };
        let c = Confine {
            // The tempdir normally permits writes. Simulate a store outside it.
            sandbox: Backend::Seatbelt {
                rules: format!("(deny file-write* (subpath \"{}\"))\n", store.display()),
                steve_home: None,
                node_home: None,
            },
            files: true,
            env: None,
        };
        let run = |script: String, grant: bool| {
            let (p, args) = c.wrap_in_mode(
                "/bin/sh".into(),
                vec![
                    "-c".into(),
                    script.into(),
                    "pi-lock".into(),
                    link.as_os_str().into(),
                    store.as_os_str().into(),
                ],
                &[],
                std::slice::from_ref(&state),
                Some(&state),
                true,
                false,
                None,
                (grant && c.opens_principal_login_store(false, login.scope)).then_some(&login),
            );
            std::process::Command::new(p)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        };
        let lock = r#"target="$(readlink "$1")" && mkdir "$target.lock" &&
            cat "$1" && rmdir "$target.lock""#;
        assert!(!run(lock.into(), false));
        assert!(run(lock.into(), true));
        assert!(!run(r#"touch "$2/unrelated""#.into(), true));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn non_owner_seatbelt_may_renew_the_nodes_sign_in_but_sees_nothing_else_there() {
        if !seatbelt_works() {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let fake_home = root.join("u");
        let ws = root.join("ws");
        let principal_state = root.join("node/state/p1/harness");
        let store = fake_home.join(".claude");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(".credentials.json"), "old").unwrap();
        std::fs::write(store.join("CLAUDE.md"), "the owner's own").unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&principal_state).unwrap();
        let login = LoginStore {
            dir: store.clone(),
            names: steve_harness_spec::spec("claude-code", None)
                .properties
                .state
                .unwrap()
                .login
                .store_names(),
            scope: LoginStoreScope::DirectoryEntries,
        };
        let c = Confine::choose(&root.join("steve"), &root.join("node"), Some("1".into()));
        let run = |cmd: String, login: Option<&LoginStore>| {
            let (p, a) = c.wrap_in_mode(
                "/bin/sh".into(),
                vec!["-c".into(), cmd.into()],
                &[],
                std::slice::from_ref(&principal_state),
                Some(&ws),
                true,
                true,
                Some(&fake_home),
                login,
            );
            std::process::Command::new(p)
                .args(a)
                .output()
                .unwrap()
                .status
                .success()
        };
        let d = store.display();
        // renewing as Claude Code does: its lock, a temporary file renamed over the credentials
        let renew = format!(
            "mkdir {d}/.storage-write.lock && printf new > {d}/.credentials.json.tmp.0a1b2c3d \
             && mv {d}/.credentials.json.tmp.0a1b2c3d {d}/.credentials.json \
             && rmdir {d}/.storage-write.lock"
        );
        assert!(!run(renew.clone(), None), "hidden without the store");
        assert!(run(renew, Some(&login)));
        assert_eq!(
            std::fs::read_to_string(store.join(".credentials.json")).unwrap(),
            "new"
        );
        assert!(!run(format!("cat {d}/CLAUDE.md"), Some(&login)));
        assert!(!run(format!("printf x > {d}/other"), Some(&login)));
    }

    #[test]
    fn control_rules_and_bwrap_plan_protect_node_policy_dir_and_socket() {
        let t = tempfile::tempdir().unwrap();
        let real_root = t.path().canonicalize().unwrap();
        let real_steve = real_root.join("real-steve");
        let link_steve = real_root.join("link-steve");
        let node_local = real_steve.join("node/local");
        std::fs::create_dir_all(real_steve.join("node/policy")).unwrap();
        std::fs::create_dir_all(&node_local).unwrap();
        std::fs::write(real_steve.join("policy.json"), "{}\n").unwrap();
        std::fs::write(real_steve.join("node/policy/ipc.token"), "secret").unwrap();
        std::os::unix::fs::symlink(&real_steve, &link_steve).unwrap();

        let rules = seatbelt_rules(&link_steve, &node_local).unwrap();
        assert!(
            rules.contains(&format!(
                "(deny network-outbound\n  (remote unix-socket (subpath \"{}/node/policy\"))\n  (remote unix-socket (subpath \"{}/node/policy\")))",
                link_steve.display(),
                real_steve.display(),
            )),
            "missing unix-socket deny rules in seatbelt profile:\n{rules}"
        );

        let plan = bwrap_plan(&link_steve, &node_local);
        assert_eq!(plan.masked, vec![real_steve.clone()]);
        assert!(!plan.writable.iter().any(|w| {
            real_steve.join("node/policy").starts_with(w)
                || w.starts_with(real_steve.join("node/policy"))
        }));

        // Even in a degenerate layout where node_home covers steve_home, node/policy/ and
        // policy.json must still be explicitly re-hidden.
        let degenerate = bwrap_plan(&real_steve, &real_steve);
        assert!(
            degenerate
                .hidden_dirs
                .contains(&real_steve.join("node/policy")),
            "{degenerate:?}"
        );
        assert!(
            degenerate
                .hidden_files
                .contains(&real_steve.join("policy.json")),
            "{degenerate:?}"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn confined_child_cannot_connect_to_policy_socket_or_read_policy_files() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixListener;

        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        // Keep the socket path concise so sun_path stays well below the 104-byte Unix limit.
        let steve_home = root.join("s");
        let node_home = steve_home.join("node/local");
        let policy_dir = steve_home.join("node/policy");
        let ws = steve_home.join("worktrees/w1");
        std::fs::create_dir_all(&policy_dir).unwrap();
        std::fs::create_dir_all(&node_home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::set_permissions(&policy_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let sock_path = policy_dir.join("policy.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let policy_file = steve_home.join("policy.json");
        let requests_file = policy_dir.join("requests.json");
        let token_file = policy_dir.join("ipc.token");
        std::fs::write(&policy_file, r#"{"exec":false}"#).unwrap();
        std::fs::write(&requests_file, "[]").unwrap();
        std::fs::write(&token_file, "deadbeef").unwrap();
        for f in [&policy_file, &requests_file, &token_file] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let confine = Confine::choose(&steve_home, &node_home, Some("on".into()));
        if !confine.on() {
            assert!(
                !std::env::var("STEVE_TEST_REQUIRE_SANDBOX").is_ok_and(|v| v == "1"),
                "STEVE_TEST_REQUIRE_SANDBOX=1, but confinement is unavailable: {confine:?}"
            );
            eprintln!("skipped: OS sandbox unavailable here ({confine:?})");
            return;
        }

        let py = r#"
import errno, socket, sys
sock_path, policy_path, req_path, tok_path = sys.argv[1:5]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
try:
    s.connect(sock_path)
    print("CONNECT_ALLOWED")
    sys.exit(2)
except OSError as e:
    print(f"CONNECT_BLOCKED:{errno.errorcode.get(e.errno, e.errno)}")
for p in (policy_path, req_path, tok_path):
    try:
        with open(p, "rb") as f:
            f.read()
        print(f"READ_ALLOWED:{p}")
        sys.exit(3)
    except OSError as e:
        print(f"READ_BLOCKED:{errno.errorcode.get(e.errno, e.errno)}")
print("ALL_BLOCKED")
"#;

        let (prog, args) = confine.wrap_in(
            "/bin/sh".into(),
            vec![
                "-c".into(),
                "exec python3 -c \"$1\" \"$2\" \"$3\" \"$4\" \"$5\"".into(),
                "policy-sandbox-probe".into(),
                py.into(),
                sock_path.into_os_string(),
                policy_file.into_os_string(),
                requests_file.into_os_string(),
                token_file.into_os_string(),
            ],
            &[],
            &[],
            Some(&ws),
        );
        let output = std::process::Command::new(prog)
            .args(args)
            .output()
            .unwrap();
        drop(listener);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "confined child unexpectedly bypassed policy confinement: status={:?} stdout={stdout} stderr={stderr}",
            output.status
        );
        assert!(
            stdout.contains("ALL_BLOCKED"),
            "stdout={stdout} stderr={stderr}"
        );
        #[cfg(target_os = "macos")]
        assert!(
            stdout.contains("CONNECT_BLOCKED:EPERM"),
            "expected Seatbelt EPERM on AF_UNIX connect: stdout={stdout} stderr={stderr}"
        );
        #[cfg(target_os = "linux")]
        assert!(
            stdout.contains("CONNECT_BLOCKED:ENOENT"),
            "expected Bubblewrap ENOENT on AF_UNIX connect: stdout={stdout} stderr={stderr}"
        );
    }

    fn has_arg_pair(args: &[String], flag: &str, path: &Path) -> bool {
        let p = path.to_string_lossy();
        args.windows(2).any(|w| w[0] == flag && w[1] == p)
    }

    fn has_arg_triple(args: &[String], flag: &str, src: &Path, dst: &Path) -> bool {
        let s = src.to_string_lossy();
        let d = dst.to_string_lossy();
        args.windows(3)
            .any(|w| w[0] == flag && w[1] == s && w[2] == d)
    }

    fn bwrap_fixture(root: &Path) -> (Confine, PathBuf, PathBuf, PathBuf) {
        let steve_home = root.join("steve");
        let node_home = steve_home.join("data/node");
        let user = root.join("user");
        let work = root.join("work");
        let principal_state = node_home.join("state/p1/harness");
        for p in [
            steve_home.join("signing"),
            steve_home.join("worktrees"),
            steve_home.join("scratch"),
            node_home.join("secrets"),
            principal_state.clone(),
            user.clone(),
            work.clone(),
        ] {
            std::fs::create_dir_all(p).unwrap();
        }
        let c = Confine {
            sandbox: Backend::Bwrap {
                bwrap: "/usr/bin/bwrap".into(),
                steve_home,
                node_home,
            },
            files: true,
            env: None,
        };
        (c, user, work, principal_state)
    }

    #[test]
    fn opens_principal_login_store_respects_backend_and_scope() {
        let off = Confine {
            sandbox: Backend::Off("disabled".into()),
            files: false,
            env: None,
        };
        assert!(!off.opens_principal_login_store(false, LoginStoreScope::SubdirsOnly));
        assert!(!off.opens_principal_login_store(false, LoginStoreScope::DirectoryEntries));
        assert!(off.opens_principal_login_store(true, LoginStoreScope::SubdirsOnly));
        assert!(off.opens_principal_login_store(true, LoginStoreScope::DirectoryEntries));

        let seatbelt = Confine {
            sandbox: Backend::Seatbelt {
                rules: String::new(),
                steve_home: None,
                node_home: None,
            },
            files: true,
            env: None,
        };
        assert!(seatbelt.opens_principal_login_store(false, LoginStoreScope::SubdirsOnly));
        assert!(seatbelt.opens_principal_login_store(false, LoginStoreScope::DirectoryEntries));
        assert!(seatbelt.opens_principal_login_store(true, LoginStoreScope::SubdirsOnly));
        assert!(seatbelt.opens_principal_login_store(true, LoginStoreScope::DirectoryEntries));

        let bwrap = Confine {
            sandbox: Backend::Bwrap {
                bwrap: "/usr/bin/bwrap".into(),
                steve_home: "/tmp/steve".into(),
                node_home: "/tmp/steve/data/node".into(),
            },
            files: true,
            env: None,
        };
        assert!(bwrap.opens_principal_login_store(false, LoginStoreScope::SubdirsOnly));
        assert!(!bwrap.opens_principal_login_store(false, LoginStoreScope::DirectoryEntries));
        assert!(bwrap.opens_principal_login_store(true, LoginStoreScope::SubdirsOnly));
        assert!(bwrap.opens_principal_login_store(true, LoginStoreScope::DirectoryEntries));
    }

    #[test]
    fn owner_bwrap_kimi_binds_only_login_subdirs_and_keeps_store_root_readonly() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let (c, user, work, principal_state) = bwrap_fixture(&root);
        assert!(c.opens_principal_login_store(false, LoginStoreScope::SubdirsOnly));

        let kimi = user.join(".kimi-code");
        let creds = kimi.join("credentials");
        let ext_oauth = root.join("ext-oauth");
        let oauth_link = kimi.join("oauth");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::create_dir_all(&ext_oauth).unwrap();
        std::fs::write(kimi.join("config.toml"), "owner = true\n").unwrap();
        std::os::unix::fs::symlink(&ext_oauth, &oauth_link).unwrap();

        let login = LoginStore {
            dir: kimi.clone(),
            names: steve_harness_spec::spec("kimi-code", None)
                .properties
                .state
                .unwrap()
                .login
                .store_names(),
            scope: LoginStoreScope::SubdirsOnly,
        };
        let (_, args) = c.wrap_in_mode(
            "/bin/tool".into(),
            vec![],
            &[],
            &[principal_state],
            Some(&work),
            true,
            false,
            Some(&user),
            Some(&login),
        );
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(!has_arg_triple(&args, "--bind", &kimi, &kimi), "{args:?}");
        assert!(!has_arg_pair(&args, "--tmpfs", &kimi), "{args:?}");
        assert!(has_arg_triple(&args, "--ro-bind", &kimi, &kimi), "{args:?}");
        assert!(has_arg_triple(&args, "--bind", &creds, &creds), "{args:?}");
        assert!(
            has_arg_triple(&args, "--bind", &ext_oauth, &ext_oauth),
            "{args:?}"
        );
        let ro_root_pos = args
            .windows(3)
            .position(|w| w[0] == "--ro-bind" && w[1] == kimi.to_string_lossy())
            .unwrap();
        let bind_creds_pos = args
            .windows(3)
            .position(|w| w[0] == "--bind" && w[1] == creds.to_string_lossy())
            .unwrap();
        assert!(ro_root_pos < bind_creds_pos, "{args:?}");
    }

    #[test]
    fn non_owner_bwrap_kimi_masks_store_root_and_binds_only_login_subdirs() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let (c, user, work, principal_state) = bwrap_fixture(&root);
        assert!(c.opens_principal_login_store(true, LoginStoreScope::SubdirsOnly));

        let kimi = user.join(".kimi-code");
        let creds = kimi.join("credentials");
        let ext_oauth = root.join("ext-oauth");
        let oauth_link = kimi.join("oauth");
        std::fs::create_dir_all(&creds).unwrap();
        std::fs::create_dir_all(&ext_oauth).unwrap();
        std::fs::write(kimi.join("config.toml"), "secret = true\n").unwrap();
        std::os::unix::fs::symlink(&ext_oauth, &oauth_link).unwrap();

        let names = steve_harness_spec::spec("kimi-code", None)
            .properties
            .state
            .unwrap()
            .login
            .store_names();
        let login = LoginStore {
            dir: kimi.clone(),
            names: names.clone(),
            scope: LoginStoreScope::SubdirsOnly,
        };
        let (_, args) = c.wrap_in_mode(
            "/bin/tool".into(),
            vec![],
            &[],
            std::slice::from_ref(&principal_state),
            Some(&work),
            true,
            true,
            Some(&user),
            Some(&login),
        );
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        let tmpfs_count = args
            .windows(2)
            .filter(|w| w[0] == "--tmpfs" && w[1] == kimi.to_string_lossy())
            .count();
        assert_eq!(tmpfs_count, 1, "{args:?}");
        assert!(!has_arg_triple(&args, "--bind", &kimi, &kimi), "{args:?}");
        assert!(has_arg_triple(&args, "--bind", &creds, &creds), "{args:?}");
        assert!(
            has_arg_triple(&args, "--bind", &ext_oauth, &oauth_link),
            "{args:?}"
        );

        // Custom KIMI_CODE_HOME outside ~/.kimi-code is still masked by bwrap_login itself.
        let custom_kimi = root.join("custom-kimi");
        let custom_creds = custom_kimi.join("credentials");
        let custom_oauth = custom_kimi.join("oauth");
        std::fs::create_dir_all(&custom_creds).unwrap();
        std::fs::create_dir_all(&custom_oauth).unwrap();
        let custom_login = LoginStore {
            dir: custom_kimi.clone(),
            names,
            scope: LoginStoreScope::SubdirsOnly,
        };
        let (_, custom_args) = c.wrap_in_mode(
            "/bin/tool".into(),
            vec![],
            &[],
            &[principal_state],
            Some(&work),
            true,
            true,
            Some(&user),
            Some(&custom_login),
        );
        let custom_args: Vec<String> = custom_args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            has_arg_pair(&custom_args, "--tmpfs", &custom_kimi),
            "{custom_args:?}"
        );
        assert!(
            has_arg_triple(&custom_args, "--bind", &custom_creds, &custom_creds),
            "{custom_args:?}"
        );
        assert!(
            has_arg_triple(&custom_args, "--bind", &custom_oauth, &custom_oauth),
            "{custom_args:?}"
        );
    }

    #[test]
    fn owner_bwrap_directory_entries_never_binds_store_dir_writable() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let (c, user, work, principal_state) = bwrap_fixture(&root);
        assert!(!c.opens_principal_login_store(false, LoginStoreScope::DirectoryEntries));

        let codex = user.join(".codex");
        let skills = codex.join("skills");
        let dotfiles = root.join("dotfiles");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        let auth = codex.join("auth.json");
        let agents = codex.join("AGENTS.md");
        let ext_cfg = dotfiles.join("config.toml");
        std::fs::write(&auth, "{}").unwrap();
        std::fs::write(&agents, "instructions").unwrap();
        std::fs::write(&ext_cfg, "model = \"gpt\"").unwrap();
        std::fs::write(skills.join("a.md"), "skill").unwrap();
        // External symlink, internal symlink, and dangling symlink must all stay read-only.
        std::os::unix::fs::symlink(&ext_cfg, codex.join("config.toml")).unwrap();
        std::os::unix::fs::symlink(&agents, codex.join("AGENTS.override.md")).unwrap();
        std::os::unix::fs::symlink(root.join("missing"), codex.join("dangling.toml")).unwrap();

        let login = LoginStore {
            dir: codex.clone(),
            names: steve_harness_spec::spec("codex", None)
                .properties
                .state
                .unwrap()
                .login
                .store_names(),
            scope: LoginStoreScope::DirectoryEntries,
        };
        // Both the normal owner path (login = None via opens_principal_login_store == false) and
        // the defense-in-depth path (login = Some(&login)) — including when cwd is `$HOME` itself
        // — must keep `<codex>` explicitly `--ro-bind`ed after any writable ancestor bind and
        // never emit `--bind <dir> <dir>` or any writable bind under `<dir>`.
        for (cwd_arg, login_arg) in [
            (&work, None),
            (&work, Some(&login)),
            (&user, None),
            (&user, Some(&login)),
        ] {
            let (_, args) = c.wrap_in_mode(
                "/bin/tool".into(),
                vec![],
                &[],
                std::slice::from_ref(&principal_state),
                Some(cwd_arg),
                true,
                false,
                Some(&user),
                login_arg,
            );
            let args: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();

            assert!(!has_arg_triple(&args, "--bind", &codex, &codex), "{args:?}");
            let ro_count = args
                .windows(3)
                .filter(|w| {
                    w[0] == "--ro-bind"
                        && w[1] == codex.to_string_lossy()
                        && w[2] == codex.to_string_lossy()
                })
                .count();
            assert_eq!(
                ro_count, 1,
                "expected exactly one --ro-bind for {codex:?}: {args:?}"
            );
            if cwd_arg == &user {
                let home_bind = args
                    .windows(3)
                    .position(|w| {
                        w[0] == "--bind"
                            && w[1] == user.to_string_lossy()
                            && w[2] == user.to_string_lossy()
                    })
                    .expect("expected writable bind on cwd == user_home");
                let codex_ro = args
                    .windows(3)
                    .position(|w| {
                        w[0] == "--ro-bind"
                            && w[1] == codex.to_string_lossy()
                            && w[2] == codex.to_string_lossy()
                    })
                    .expect("expected --ro-bind on codex");
                assert!(
                    home_bind < codex_ro,
                    "--ro-bind on codex must override writable --bind on user_home: {args:?}"
                );
            }
            assert!(
                !args.windows(3).any(|w| w[0] == "--bind"
                    && (Path::new(&w[1]).starts_with(&codex)
                        || Path::new(&w[2]).starts_with(&codex))),
                "must not emit any writable --bind under DirectoryEntries store in owner mode: {args:?}"
            );
        }
    }

    #[test]
    fn bwrap_login_refuses_paths_overlapping_control_plane() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let steve_home = root.join("steve");
        // Separate node_home outside steve_home (remote Node layout) to verify both roots.
        let node_home = root.join("separate-node");
        let user = root.join("user");
        let work = root.join("work");
        let principal_state = node_home.join("state/p1/harness");
        for p in [
            steve_home.join("signing"),
            steve_home.join("worktrees"),
            steve_home.join("scratch"),
            node_home.join("secrets"),
            principal_state.clone(),
            user.clone(),
            work.clone(),
        ] {
            std::fs::create_dir_all(p).unwrap();
        }
        let c = Confine {
            sandbox: Backend::Bwrap {
                bwrap: "/usr/bin/bwrap".into(),
                steve_home: steve_home.clone(),
                node_home: node_home.clone(),
            },
            files: true,
            env: None,
        };
        let render = |login: &LoginStore, hide_cli_creds: bool| -> Vec<String> {
            let (_, args) = c.wrap_in_mode(
                "/bin/tool".into(),
                vec![],
                &[],
                std::slice::from_ref(&principal_state),
                Some(&work),
                true,
                hide_cli_creds,
                Some(&user),
                Some(login),
            );
            args.iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };

        // 1. Login store dir itself equal to, inside, or an ancestor of steve_home / node_home
        //    must be ignored completely across both scopes and both exposure modes.
        for target_dir in [
            steve_home.clone(),
            steve_home.join("signing"),
            node_home.clone(),
            node_home.join("secrets"),
            root.clone(),
        ] {
            for scope in [
                LoginStoreScope::SubdirsOnly,
                LoginStoreScope::DirectoryEntries,
            ] {
                let login = LoginStore {
                    dir: target_dir.clone(),
                    names: vec!["signing".into(), "secrets".into(), "auth.json".into()],
                    scope,
                };
                for hide in [false, true] {
                    let args = render(&login, hide);
                    assert!(
                        !has_arg_triple(&args, "--ro-bind", &target_dir, &target_dir),
                        "must not ro-bind control-overlapping dir {target_dir:?} (hide={hide}): {args:?}"
                    );
                    if target_dir != node_home {
                        assert!(
                            !has_arg_triple(&args, "--bind", &target_dir, &target_dir),
                            "must not bind control-overlapping dir {target_dir:?} (hide={hide}): {args:?}"
                        );
                    }
                    assert!(
                        !has_arg_triple(
                            &args,
                            "--bind",
                            &steve_home.join("signing"),
                            &steve_home.join("signing")
                        ),
                        "must not bind steve_home/signing (hide={hide}): {args:?}"
                    );
                    assert!(
                        !has_arg_triple(
                            &args,
                            "--bind",
                            &node_home.join("secrets"),
                            &node_home.join("secrets")
                        ),
                        "must not bind node_home/secrets (hide={hide}): {args:?}"
                    );
                }
            }
        }

        // 2. SubdirsOnly store outside control plane whose declared subdir symlink targets
        //    steve_home, steve_home/signing, node_home, node_home/secrets, or an ancestor (`root`)
        //    still binds the safe sibling subdir (`credentials`) while skipping the control target.
        for (idx, bad_target) in [
            steve_home.clone(),
            steve_home.join("signing"),
            node_home.clone(),
            node_home.join("secrets"),
            root.clone(),
        ]
        .into_iter()
        .enumerate()
        {
            let kimi = user.join(format!(".kimi-case-{idx}"));
            let creds = kimi.join("credentials");
            let oauth_link = kimi.join("oauth");
            std::fs::create_dir_all(&creds).unwrap();
            std::os::unix::fs::symlink(&bad_target, &oauth_link).unwrap();
            let login = LoginStore {
                dir: kimi.clone(),
                names: vec!["credentials".into(), "oauth".into()],
                scope: LoginStoreScope::SubdirsOnly,
            };
            for hide in [false, true] {
                let args = render(&login, hide);
                assert!(
                    has_arg_triple(&args, "--bind", &creds, &creds),
                    "safe credentials subdir must still bind (hide={hide}): {args:?}"
                );
                assert!(
                    !has_arg_triple(&args, "--bind", &bad_target, &oauth_link),
                    "must not bind control target {bad_target:?} to {oauth_link:?} (hide={hide}): {args:?}"
                );
                if bad_target != node_home {
                    assert!(
                        !has_arg_triple(&args, "--bind", &bad_target, &bad_target),
                        "must not bind control target {bad_target:?} to itself (hide={hide}): {args:?}"
                    );
                }
            }
        }

        // 3. A symlinked owner harness home pointing into the control plane (e.g. ~/.codex ->
        //    steve_home/signing) must not receive `--ro-bind` over `--tmpfs steve_home`.
        std::os::unix::fs::symlink(steve_home.join("signing"), user.join(".codex")).unwrap();
        let (_, owner_args) = c.wrap_in_mode(
            "/bin/tool".into(),
            vec![],
            &[],
            std::slice::from_ref(&principal_state),
            Some(&work),
            true,
            false,
            Some(&user),
            None,
        );
        let owner_args: Vec<String> = owner_args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            !has_arg_triple(
                &owner_args,
                "--ro-bind",
                &steve_home.join("signing"),
                &steve_home.join("signing")
            ),
            "must not --ro-bind control-plane target via symlinked harness home: {owner_args:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn owner_and_non_owner_seatbelt_allow_kimi_oauth_refresh_and_protect_siblings() {
        if !seatbelt_works() {
            assert!(
                !std::env::var("STEVE_TEST_REQUIRE_SANDBOX").is_ok_and(|v| v == "1"),
                "STEVE_TEST_REQUIRE_SANDBOX=1, but seatbelt confinement is unavailable"
            );
            eprintln!("skipped: no seatbelt here (inside a sandbox already?)");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let root = t.path().canonicalize().unwrap();
        let fake_home = root.join("u");
        let ws = root.join("ws");
        let principal_state = root.join("node/state/p1/harness");
        let store = fake_home.join(".kimi-code");
        std::fs::create_dir_all(store.join("credentials")).unwrap();
        std::fs::create_dir_all(store.join("oauth")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&principal_state).unwrap();
        std::fs::write(store.join("credentials/kimi-code.json"), "old").unwrap();
        std::fs::write(store.join("config.toml"), "owner-cfg").unwrap();
        std::fs::write(store.join("unrelated"), "keep").unwrap();
        std::os::unix::fs::symlink(
            store.join("credentials"),
            principal_state.join("credentials"),
        )
        .unwrap();
        std::os::unix::fs::symlink(store.join("oauth"), principal_state.join("oauth")).unwrap();

        let login = LoginStore {
            dir: store.clone(),
            names: steve_harness_spec::spec("kimi-code", None)
                .properties
                .state
                .unwrap()
                .login
                .store_names(),
            scope: LoginStoreScope::SubdirsOnly,
        };
        let owner_confine = Confine {
            // The tempdir normally permits writes; simulate a store outside /private/var/folders.
            sandbox: Backend::Seatbelt {
                rules: format!("(deny file-write* (subpath \"{}\"))\n", store.display()),
                steve_home: None,
                node_home: None,
            },
            files: true,
            env: None,
        };
        let non_owner_confine =
            Confine::choose(&root.join("steve"), &root.join("node"), Some("1".into()));

        let run_in = |c: &Confine, hide: bool, cmd: &str| {
            let (p, a) = c.wrap_in_mode(
                "/bin/sh".into(),
                vec!["-c".into(), cmd.into()],
                &[],
                std::slice::from_ref(&principal_state),
                Some(&ws),
                true,
                hide,
                Some(&fake_home),
                c.opens_principal_login_store(hide, login.scope)
                    .then_some(&login),
            );
            std::process::Command::new(p).args(a).output().unwrap()
        };

        let s = principal_state.display();
        let d = store.display();
        let refresh = |tag: &str| {
            format!(
                "mkdir -p {s}/oauth && touch {s}/oauth/kimi-code && mkdir {s}/oauth/kimi-code.lock \
                 && printf '{tag}' > {s}/credentials/kimi-code.json.tmp.1 \
                 && mv {s}/credentials/kimi-code.json.tmp.1 {s}/credentials/kimi-code.json \
                 && rmdir {s}/oauth/kimi-code.lock"
            )
        };

        // Owner session: refreshes OAuth and reads config.toml, but cannot write siblings.
        assert!(owner_confine.opens_principal_login_store(false, login.scope));
        let o = run_in(&owner_confine, false, &refresh("owner-new"));
        assert!(o.status.success(), "{o:?}");
        assert_eq!(
            std::fs::read_to_string(store.join("credentials/kimi-code.json")).unwrap(),
            "owner-new"
        );
        let cfg = run_in(&owner_confine, false, &format!("cat {d}/config.toml"));
        assert!(cfg.status.success(), "{cfg:?}");
        assert_eq!(String::from_utf8_lossy(&cfg.stdout), "owner-cfg");
        assert!(
            !run_in(
                &owner_confine,
                false,
                &format!("printf x > {d}/config.toml")
            )
            .status
            .success()
        );
        assert!(
            !run_in(&owner_confine, false, &format!("printf x > {d}/unrelated"))
                .status
                .success()
        );

        // Non-owner session: refreshes OAuth, cannot read or write config.toml.
        assert!(non_owner_confine.opens_principal_login_store(true, login.scope));
        let no_o = run_in(&non_owner_confine, true, &refresh("non-owner-new"));
        assert!(no_o.status.success(), "{no_o:?}");
        assert_eq!(
            std::fs::read_to_string(store.join("credentials/kimi-code.json")).unwrap(),
            "non-owner-new"
        );
        assert!(
            !run_in(&non_owner_confine, true, &format!("cat {d}/config.toml"))
                .status
                .success()
        );
        assert!(
            !run_in(&non_owner_confine, true, &format!("printf x > {d}/new.txt"))
                .status
                .success()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn owner_and_non_owner_bwrap_allow_kimi_oauth_refresh_and_protect_directory_entries() {
        // Prefer a tempdir outside /tmp and /var/tmp (beside the test binary under target/) so
        // fake_home and dotfiles sit under `--ro-bind / /` just like a real Linux `/home/<user>`
        // instead of inheriting `writable_places()`'s `/tmp` bind.
        let exe_parent = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .filter(|p| p.is_dir() && !p.starts_with("/tmp") && !p.starts_with("/var/tmp"));
        let t = exe_parent
            .as_deref()
            .and_then(|dir| tempfile::tempdir_in(dir).ok())
            .unwrap_or_else(|| tempfile::tempdir().unwrap());
        let root = t.path().canonicalize().unwrap();
        let steve_home = root.join("steve");
        let node_home = steve_home.join("data/node");
        let fake_home = root.join("user");
        let dotfiles = root.join("dotfiles");
        let ws = root.join("ws");
        let principal_kimi = node_home.join("state/p-kimi/harness");
        let principal_codex = node_home.join("state/p-codex/harness");
        for p in [
            steve_home.join("signing"),
            steve_home.join("worktrees"),
            steve_home.join("scratch"),
            node_home.join("secrets"),
            principal_kimi.clone(),
            principal_codex.clone(),
            fake_home.clone(),
            dotfiles.clone(),
            ws.clone(),
        ] {
            std::fs::create_dir_all(p).unwrap();
        }
        let c = Confine::choose(&steve_home, &node_home, Some("on".into()));
        if !c.on() {
            assert!(
                !std::env::var("STEVE_TEST_REQUIRE_SANDBOX").is_ok_and(|v| v == "1"),
                "STEVE_TEST_REQUIRE_SANDBOX=1, but bubblewrap confinement is unavailable: {c:?}"
            );
            eprintln!("skipped: {c:?}");
            return;
        }

        // Part A: Kimi Code (SubdirsOnly) owner & non-owner under real bwrap.
        let kimi_store = fake_home.join(".kimi-code");
        std::fs::create_dir_all(kimi_store.join("credentials")).unwrap();
        std::fs::create_dir_all(kimi_store.join("oauth")).unwrap();
        std::fs::write(kimi_store.join("credentials/kimi-code.json"), "old").unwrap();
        std::fs::write(kimi_store.join("config.toml"), "owner-cfg").unwrap();
        std::fs::write(kimi_store.join("unrelated"), "keep").unwrap();
        std::fs::write(dotfiles.join("kimi-ext.toml"), "ext-kimi").unwrap();
        std::os::unix::fs::symlink(
            dotfiles.join("kimi-ext.toml"),
            kimi_store.join("ext_link.toml"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            kimi_store.join("credentials"),
            principal_kimi.join("credentials"),
        )
        .unwrap();
        std::os::unix::fs::symlink(kimi_store.join("oauth"), principal_kimi.join("oauth")).unwrap();

        let kimi_login = LoginStore {
            dir: kimi_store.clone(),
            names: steve_harness_spec::spec("kimi-code", None)
                .properties
                .state
                .unwrap()
                .login
                .store_names(),
            scope: LoginStoreScope::SubdirsOnly,
        };
        let run_bwrap_in =
            |cwd_dir: &Path, state: &PathBuf, login: Option<&LoginStore>, hide: bool, cmd: &str| {
                let (p, a) = c.wrap_in_mode(
                    "/bin/sh".into(),
                    vec!["-c".into(), cmd.into()],
                    &[],
                    std::slice::from_ref(state),
                    Some(cwd_dir),
                    true,
                    hide,
                    Some(&fake_home),
                    login,
                );
                std::process::Command::new(p).args(a).output().unwrap()
            };
        let run_bwrap = |state: &PathBuf, login: Option<&LoginStore>, hide: bool, cmd: &str| {
            run_bwrap_in(&ws, state, login, hide, cmd)
        };

        let ks = principal_kimi.display();
        let kd = kimi_store.display();
        let kimi_refresh = |tag: &str| {
            format!(
                "mkdir -p {ks}/oauth && touch {ks}/oauth/kimi-code && mkdir {ks}/oauth/kimi-code.lock \
                 && printf '{tag}' > {ks}/credentials/kimi-code.json.tmp.1 \
                 && mv {ks}/credentials/kimi-code.json.tmp.1 {ks}/credentials/kimi-code.json \
                 && rmdir {ks}/oauth/kimi-code.lock"
            )
        };

        assert!(c.opens_principal_login_store(false, kimi_login.scope));
        let owner_res = run_bwrap(
            &principal_kimi,
            Some(&kimi_login),
            false,
            &kimi_refresh("owner-new"),
        );
        assert!(owner_res.status.success(), "{owner_res:?}");
        assert_eq!(
            std::fs::read_to_string(kimi_store.join("credentials/kimi-code.json")).unwrap(),
            "owner-new"
        );
        let cfg = run_bwrap(
            &principal_kimi,
            Some(&kimi_login),
            false,
            &format!("cat {kd}/config.toml"),
        );
        assert!(cfg.status.success(), "{cfg:?}");
        assert_eq!(String::from_utf8_lossy(&cfg.stdout), "owner-cfg");
        for blocked in [
            format!("printf x > {kd}/config.toml"),
            format!("printf x > {kd}/unrelated"),
            format!("printf x > {kd}/new.txt"),
            format!("rm {kd}/ext_link.toml && printf hack > {kd}/ext_link.toml"),
        ] {
            assert!(
                !run_bwrap(&principal_kimi, Some(&kimi_login), false, &blocked)
                    .status
                    .success(),
                "expected blocked owner write in Kimi store root: {blocked}"
            );
        }

        assert!(c.opens_principal_login_store(true, kimi_login.scope));
        let non_owner_res = run_bwrap(
            &principal_kimi,
            Some(&kimi_login),
            true,
            &kimi_refresh("non-owner-new"),
        );
        assert!(non_owner_res.status.success(), "{non_owner_res:?}");
        assert_eq!(
            std::fs::read_to_string(kimi_store.join("credentials/kimi-code.json")).unwrap(),
            "non-owner-new"
        );
        assert!(
            !run_bwrap(
                &principal_kimi,
                Some(&kimi_login),
                true,
                &format!("cat {kd}/config.toml")
            )
            .status
            .success()
        );
        // Non-owner's store root is an ephemeral --tmpfs: writes never reach the host store.
        let _ = run_bwrap(
            &principal_kimi,
            Some(&kimi_login),
            true,
            &format!("printf x > {kd}/new.txt && printf hack > {kd}/config.toml"),
        );
        assert!(!kimi_store.join("new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(kimi_store.join("config.toml")).unwrap(),
            "owner-cfg"
        );

        // Part B: Codex (DirectoryEntries) stays read-only for Linux Bubblewrap owner sessions so
        // missing sibling configs cannot be created and symlinked siblings cannot be unlinked or
        // replaced — both via opens_principal_login_store (None) and defense-in-depth (Some).
        let codex_store = fake_home.join(".codex");
        std::fs::create_dir_all(codex_store.join("skills")).unwrap();
        std::fs::write(codex_store.join("auth.json"), "old-codex").unwrap();
        std::fs::write(codex_store.join("AGENTS.md"), "owner-agents").unwrap();
        std::fs::write(codex_store.join("skills/a.md"), "skill-a").unwrap();
        std::fs::write(dotfiles.join("codex-ext.toml"), "ext-codex").unwrap();
        std::os::unix::fs::symlink(
            dotfiles.join("codex-ext.toml"),
            codex_store.join("ext_cfg.toml"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            codex_store.join("AGENTS.md"),
            codex_store.join("int_agents.md"),
        )
        .unwrap();
        std::os::unix::fs::symlink(root.join("missing"), codex_store.join("dangling.toml"))
            .unwrap();
        std::os::unix::fs::symlink(
            codex_store.join("auth.json"),
            principal_codex.join("auth.json"),
        )
        .unwrap();

        let codex_login = LoginStore {
            dir: codex_store.clone(),
            names: steve_harness_spec::spec("codex", None)
                .properties
                .state
                .unwrap()
                .login
                .store_names(),
            scope: LoginStoreScope::DirectoryEntries,
        };
        assert!(!c.opens_principal_login_store(false, codex_login.scope));
        let cd = codex_store.display();
        // Verify normal workspace cwd (None + Some defense-in-depth) AND worst-case cwd == $HOME
        // (writable ancestor over fake_home) all keep `.codex` strictly read-only.
        for (cwd_dir, login_arg) in [
            (ws.as_path(), None),
            (ws.as_path(), Some(&codex_login)),
            (fake_home.as_path(), None),
        ] {
            let agents_out = run_bwrap_in(
                cwd_dir,
                &principal_codex,
                login_arg,
                false,
                &format!("cat {cd}/AGENTS.md"),
            );
            assert!(agents_out.status.success(), "{agents_out:?}");
            assert_eq!(String::from_utf8_lossy(&agents_out.stdout), "owner-agents");
            let skill_out = run_bwrap_in(
                cwd_dir,
                &principal_codex,
                login_arg,
                false,
                &format!("cat {cd}/skills/a.md"),
            );
            assert!(skill_out.status.success(), "{skill_out:?}");
            assert_eq!(String::from_utf8_lossy(&skill_out.stdout), "skill-a");

            for blocked in [
                format!("printf hack > {cd}/AGENTS.md"),
                format!("rm {cd}/AGENTS.md"),
                format!("printf hack > {cd}/skills/new"),
                format!("printf hack > {cd}/config.toml"),
                format!("printf hack > {cd}/AGENTS.override.md"),
                format!("printf hack > {cd}/new.txt"),
                format!("rm {cd}/ext_cfg.toml && printf hack > {cd}/ext_cfg.toml"),
                format!("rm {cd}/int_agents.md && printf hack > {cd}/int_agents.md"),
                format!("rm {cd}/dangling.toml && printf hack > {cd}/dangling.toml"),
            ] {
                assert!(
                    !run_bwrap_in(cwd_dir, &principal_codex, login_arg, false, &blocked)
                        .status
                        .success(),
                    "expected blocked owner write in Codex store (cwd={cwd_dir:?}, login={:?}): {blocked}",
                    login_arg.is_some()
                );
            }
        }
        // Even with cwd == $HOME, Kimi Code (SubdirsOnly) still allows OAuth refresh inside
        // credentials/oauth while keeping the `.kimi-code` root read-only.
        let home_kimi_ok = run_bwrap_in(
            &fake_home,
            &principal_kimi,
            Some(&kimi_login),
            false,
            &kimi_refresh("owner-home-cwd"),
        );
        assert!(home_kimi_ok.status.success(), "{home_kimi_ok:?}");
        assert!(
            !run_bwrap_in(
                &fake_home,
                &principal_kimi,
                Some(&kimi_login),
                false,
                &format!("printf hack > {kd}/new.txt"),
            )
            .status
            .success(),
            "Kimi store root must stay read-only even when cwd == fake_home"
        );
        assert!(!codex_store.join("config.toml").exists());
        assert!(!codex_store.join("AGENTS.override.md").exists());
        assert_eq!(
            std::fs::read_to_string(dotfiles.join("codex-ext.toml")).unwrap(),
            "ext-codex"
        );
    }
}

#[cfg(test)]
#[test]
fn pre_extraction_node_profiles_are_byte_identical() {
    // Captured by nextest from the old implementations at c8af7504. Only fixture
    // path parameters become $STEVE_HOME / $ROOT; all policy bytes and argument order are kept.
    let c = Confine {
        sandbox: Backend::Seatbelt {
            rules: seatbelt_rules(Path::new("/fixture/steve"), Path::new("/fixture/node")).unwrap(),
            steve_home: Some(PathBuf::from("/fixture/steve")),
            node_home: Some(PathBuf::from("/fixture/node")),
        },
        files: false,
        env: None,
    };
    let login = LoginStore {
        dir: "/fixture/user/login".into(),
        names: vec!["auth.json".into(), "auth.json.tmp*".into()],
        scope: LoginStoreScope::DirectoryEntries,
    };
    let (_, args) = c.wrap_in_mode(
        "/bin/tool".into(),
        vec!["hello".into()],
        &["/fixture/node/secrets/one".into()],
        &["/fixture/node/state/one".into()],
        Some(Path::new("/fixture/work")),
        true,
        true,
        Some(Path::new("/fixture/user")),
        Some(&login),
    );
    assert_eq!(
        args[1].as_encoded_bytes(),
        include_bytes!("../tests/fixtures/node.sbpl")
    );
    let writes = seatbelt_writes(&Places {
        dirs: vec!["/fixture/work".into(), "/fixture/harness".into()],
        files: vec!["/fixture/user/preferences".into()],
    });
    assert_eq!(
        writes.as_bytes(),
        include_bytes!("../tests/fixtures/writes.sbpl")
    );
    #[cfg(target_os = "macos")]
    {
        let places = writable_places_with(
            Path::new("/fixture/work"),
            &["/fixture/node/state/one".into()],
            true,
            Some(Path::new("/fixture/user")),
            Some(Path::new("/fixture/steve")),
            Some(Path::new("/fixture/node")),
            &|key| (key == "TMPDIR").then(|| "/fixture/tmp".into()),
        );
        let profile = profile::seatbelt_run(
            c.seatbelt_rules().unwrap(),
            Some(&places),
            &cli_credential_paths(Path::new("/fixture/user")),
            &["/fixture/node/secrets/one".into()],
            &["/fixture/node/state/one".into()],
            Some(&login),
        );
        assert_eq!(
            profile.as_bytes(),
            include_bytes!("../tests/fixtures/node-level-one-macos.sbpl")
        );
    }
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let home = root.join("home");
    let node = home.join("data/node");
    let user = root.join("user");
    for path in [
        home.join("signing"),
        home.join("worktrees"),
        home.join("scratch"),
        node.join("secrets/one"),
        node.join("state/one"),
        user.join(".ssh"),
        user.join("login"),
        root.join("work"),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(node.join("node.sqlite3"), "").unwrap();
    std::fs::write(user.join("login/auth.json"), "").unwrap();
    std::fs::write(user.join("login/other.json"), "").unwrap();
    let c = Confine {
        sandbox: Backend::Bwrap {
            bwrap: "/usr/bin/bwrap".into(),
            steve_home: home,
            node_home: node.clone(),
        },
        files: false,
        env: None,
    };
    let login = LoginStore {
        dir: user.join("login"),
        names: vec!["auth.json".into()],
        scope: LoginStoreScope::DirectoryEntries,
    };
    let plans = [
        c.wrap_in_mode(
            "/bin/tool".into(),
            vec!["hello".into()],
            &[node.join("secrets/one")],
            &[node.join("state/one")],
            Some(&root.join("work")),
            true,
            true,
            Some(&user),
            Some(&login),
        ),
        c.wrap_readonly(
            "/bin/tool".into(),
            vec!["hello".into()],
            &[node.join("state/one")],
            Some(&root.join("work")),
            &user,
        ),
        bwrap_readonly_standalone(
            Path::new("/usr/bin/bwrap"),
            "/bin/tool".into(),
            vec!["hello".into()],
            &[node.join("state/one")],
            Some(&root.join("work")),
            &user,
        ),
    ];
    let plans: Vec<_> = plans
        .into_iter()
        .map(|(p, a)| {
            let normalize = |s: &std::ffi::OsStr| {
                s.to_string_lossy()
                    .replace(root.join("home").to_str().unwrap(), "$STEVE_HOME")
                    .replace(root.to_str().unwrap(), "$ROOT")
            };
            (
                normalize(p.as_os_str()),
                a.iter().map(|s| normalize(s)).collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        serde_json::to_value(plans).unwrap(),
        serde_json::from_str::<serde_json::Value>(include_str!("../tests/fixtures/bwrap.json"))
            .unwrap()
    );
}

#[cfg(test)]
#[test]
fn pre_extraction_research_and_control_profiles_are_byte_identical() {
    // These are old Research/Vault outputs, never snapshots recorded by this renderer.
    assert_eq!(
        readonly_profile(&["/fixture/run".into(), "/fixture/user/state".into()])
            .unwrap()
            .as_bytes(),
        include_bytes!("../tests/fixtures/research.sbpl")
    );
    assert_eq!(
        seatbelt_rules(Path::new("/fixture/steve"), Path::new("/fixture/node"))
            .unwrap()
            .as_bytes(),
        include_bytes!("../tests/fixtures/control.sbpl")
    );
}

// This fixture uses the Linux backend even on macOS; no bwrap process is executed.
#[cfg(test)]
fn level_one_bwrap_fixture() -> serde_json::Value {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let home = root.join("steve");
    let node = home.join("data/node");
    let user = root.join("user");
    let work = root.join("work");
    for path in [
        home.join("signing"),
        home.join("worktrees"),
        home.join("scratch"),
        node.join("secrets/one"),
        node.join("state/one"),
        user.join(".cache"),
        user.join(".npm"),
        user.join(".claude"),
        user.join(".ssh"),
        work.clone(),
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(node.join("node.sqlite3"), "").unwrap();
    std::fs::write(user.join(".claude.json"), "").unwrap();
    let c = Confine {
        sandbox: Backend::Bwrap {
            bwrap: "/usr/bin/bwrap".into(),
            steve_home: home,
            node_home: node.clone(),
        },
        files: true,
        env: None,
    };
    let (program, args) = c.wrap_in_mode(
        "/bin/tool".into(),
        vec!["hello".into()],
        &[node.join("secrets/one")],
        &[node.join("state/one")],
        Some(&work),
        false,
        true,
        Some(&user),
        None,
    );
    let normalize =
        |p: &std::ffi::OsStr| p.to_string_lossy().replace(root.to_str().unwrap(), "$ROOT");
    serde_json::to_value((
        normalize(program.as_os_str()),
        args.iter().map(|a| normalize(a)).collect::<Vec<_>>(),
    ))
    .unwrap()
}

#[cfg(test)]
#[test]
fn pre_extraction_level_one_bwrap_is_byte_identical() {
    // Captured from Confine { files: true } at c8af7504, never from this renderer.
    let actual = level_one_bwrap_fixture();
    let (program, args): (String, Vec<String>) =
        serde_json::from_str(include_str!("../tests/fixtures/bwrap-level-one.json")).unwrap();
    let tmp = std::env::var_os("TMPDIR");
    let mut expected = Vec::new();
    let mut at = 0;
    while at < args.len() {
        // Legacy Places probes these four system directories and optional TMPDIR. Their
        // presence is an input: macOS captures must also run on Linux without inventing mounts.
        if args[at] == "--bind" && at + 2 < args.len() && args[at + 1] == args[at + 2] {
            let path = &args[at + 1];
            if ["/tmp", "/private/tmp", "/var/tmp", "/private/var/folders"].contains(&path.as_str())
                && !Path::new(path).is_dir()
                || path == "$TMPDIR" && tmp.is_none()
            {
                at += 3;
                continue;
            }
        }
        expected.push(if args[at] == "$TMPDIR" {
            tmp.as_ref().unwrap().to_string_lossy().into_owned()
        } else {
            args[at].clone()
        });
        at += 1;
    }
    assert_eq!(actual, serde_json::to_value((program, expected)).unwrap());
}

#[cfg(test)]
#[tokio::test]
async fn review_08_pure_compute_confinement_enforces_ro_nonet_empty_cwd_and_rlimits() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = steve_home.join("data/node");
    let user_home = root.join("user");
    let empty_cwd = root.join("empty-cwd");
    std::fs::create_dir_all(steve_home.join("signing")).unwrap();
    std::fs::create_dir_all(node_home.join("secrets")).unwrap();
    std::fs::create_dir_all(user_home.join(".steve")).unwrap();
    std::fs::create_dir_all(user_home.join(".ssh")).unwrap();
    std::fs::create_dir_all(&empty_cwd).unwrap();
    std::fs::write(steve_home.join("signing/key"), "secret").unwrap();

    // 1. Seatbelt policy must deny network, deny writes (except /dev/null), deny fork, and hide Steve/user secrets.
    let sb = pure_compute_seatbelt_profile(Some((&steve_home, &node_home)), Some(&user_home), None)
        .expect("pure-compute seatbelt profile");
    assert!(sb.contains("(deny network*)"), "{sb}");
    assert!(sb.contains("(deny file-write*)"), "{sb}");
    assert!(sb.contains("(deny process-fork)"), "{sb}");
    assert!(sb.contains(&steve_home.display().to_string()), "{sb}");
    assert!(
        sb.contains(&user_home.join(".steve").display().to_string()),
        "{sb}"
    );
    assert!(
        sb.contains(&user_home.join(".ssh").display().to_string()),
        "{sb}"
    );

    // 2. Bubblewrap policy must unshare network, mount root read-only, mask Steve/user secrets, and chdir into empty temp dir.
    let plan = bwrap_plan(&steve_home, &node_home);
    let bwrap_args = pure_compute_bwrap_args(
        Some(&plan),
        Some(&user_home),
        &empty_cwd,
        PathBuf::from("/usr/bin/steve-hub"),
        vec!["--workflow-step".into()],
    );
    let args: Vec<String> = bwrap_args
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    assert!(args.contains(&"--unshare-net".to_owned()), "{args:?}");
    assert!(args.contains(&"--die-with-parent".to_owned()), "{args:?}");
    assert!(
        args.windows(3).any(|w| w == ["--ro-bind", "/", "/"]),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--chdir" && w[1] == empty_cwd.to_string_lossy()),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == steve_home.to_string_lossy()),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == user_home.join(".steve").to_string_lossy()),
        "{args:?}"
    );

    // 3. Real spawned process gets cleared env, empty temp cwd, and OS rlimits (CPU/FSIZE/CORE).
    let limits = PureComputeLimits::for_wall_time(std::time::Duration::from_secs(5));
    let mut proc = Sandbox::spawn_pure_compute(
        None,
        PathBuf::from("/bin/sh"),
        vec![
            "-c".into(),
            "pwd; ulimit -t; ulimit -f; ulimit -c; echo HOME=${HOME:-empty}".into(),
        ],
        limits,
    )
    .unwrap();
    let mut out_bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut proc.child.stdout.take().unwrap(), &mut out_bytes)
        .await
        .unwrap();
    let status = proc.child.wait().await.unwrap();
    assert!(status.success(), "probe failed: {status:?}");
    let stdout = String::from_utf8_lossy(&out_bytes);
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines.len() >= 5, "unexpected output:\n{stdout}");
    assert!(
        lines[0].contains("steve-wf-step-"),
        "expected empty temp cwd, got: {}",
        lines[0]
    );
    assert_eq!(
        lines[1].trim(),
        "7",
        "expected RLIMIT_CPU=5+2s, got: {}",
        lines[1]
    );
    assert_eq!(
        lines[2].trim(),
        "0",
        "expected RLIMIT_FSIZE=0, got: {}",
        lines[2]
    );
    assert_eq!(
        lines[3].trim(),
        "0",
        "expected RLIMIT_CORE=0, got: {}",
        lines[3]
    );
    assert_eq!(
        lines[4].trim(),
        "HOME=empty",
        "expected env_clear, got: {}",
        lines[4]
    );

    // 4. Attempting to write a file is killed by SIGXFSZ (RLIMIT_FSIZE=0) or denied by RO sandbox.
    let mut write_proc = Sandbox::spawn_pure_compute(
        None,
        PathBuf::from("/bin/sh"),
        vec!["-c".into(), "echo leak > leak.txt".into()],
        limits,
    )
    .unwrap();
    let write_status = write_proc.child.wait().await.unwrap();
    assert!(
        !write_status.success(),
        "writing a file inside pure-compute sandbox must fail, got {write_status:?}"
    );
}

#[cfg(test)]
#[test]
fn pure_compute_policy_allows_installed_step_binary_while_denying_rest_of_steve_home() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let user_home = root.join("user");
    let steve_home = user_home.join(".steve");
    let node_home = steve_home.join("data/node");
    let rel_bin = steve_home.join("releases/0.15.0/bin");
    let real_hub = rel_bin.join("steve-hub");
    let real_node = rel_bin.join("steve-node");
    let empty_cwd = root.join("empty-cwd");
    std::fs::create_dir_all(&rel_bin).unwrap();
    std::fs::create_dir_all(steve_home.join("signing")).unwrap();
    std::fs::create_dir_all(node_home.join("secrets")).unwrap();
    std::fs::create_dir_all(&empty_cwd).unwrap();
    std::fs::write(&real_hub, "hub-bin").unwrap();
    std::fs::write(&real_node, "node-bin").unwrap();
    std::fs::write(steve_home.join("steve.env"), "SECRET=1").unwrap();
    std::os::unix::fs::symlink("releases/0.15.0", steve_home.join("current")).unwrap();
    let sym_hub = steve_home.join("current/bin/steve-hub");

    // 1. Installed Hub under $HOME/.steve: Seatbelt resolves current->releases and appends literal allow after denies.
    let exec_prog = profile::pure_compute_seatbelt_program(
        Some((&steve_home, &node_home)),
        Some(&user_home),
        &sym_hub,
    );
    assert_eq!(exec_prog, real_hub);
    let sb = pure_compute_seatbelt_profile(
        Some((&steve_home, &node_home)),
        Some(&user_home),
        Some(&exec_prog),
    )
    .expect("pure-compute seatbelt profile");
    let deny_home = format!(
        "(deny file-read* file-write* (literal \"{}\") (subpath \"{}\"))",
        steve_home.display(),
        steve_home.display()
    );
    let deny_pos = sb
        .find(&deny_home)
        .expect("steve_home must be denied wholesale");
    let sealed_releases_pos = sb
        .find(&format!("(subpath \"{}/releases\")", steve_home.display()))
        .expect("control rules seal releases");
    let allow_exec = format!(
        "(allow file-read* file-map-executable process-exec (literal \"{}\"))",
        real_hub.display()
    );
    let allow_pos = sb
        .find(&allow_exec)
        .expect("installed binary literal allow missing");
    assert!(
        allow_pos > deny_pos && allow_pos > sealed_releases_pos,
        "{sb}"
    );
    assert!(
        sb.contains(&format!(
            "(allow file-read-metadata (literal \"{}\"))",
            rel_bin.display()
        )),
        "{sb}"
    );
    assert!(
        !sb.contains(&format!("(subpath \"{}\"))\n", rel_bin.display())),
        "{sb}"
    );
    assert!(
        !sb.contains(&real_node.display().to_string()),
        "sibling binary must not appear in policy: {sb}"
    );
    assert!(
        !sb[allow_pos..].contains("steve.env"),
        "steve.env must not appear in allow rules: {sb}"
    );
    assert!(!sb[allow_pos..].contains("file-write*"), "{sb}");

    // 2. Linux Bubblewrap: masks steve_home and $HOME/.steve first, then ro-binds only the real executable file.
    let plan = bwrap_plan(&steve_home, &node_home);
    let bwrap_args = pure_compute_bwrap_args(
        Some(&plan),
        Some(&user_home),
        &empty_cwd,
        sym_hub.clone(),
        vec!["--workflow-step".into()],
    );
    let args: Vec<String> = bwrap_args
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let last_tmpfs = args
        .windows(2)
        .rposition(|w| w[0] == "--tmpfs" && w[1] == steve_home.to_string_lossy())
        .expect("--tmpfs steve_home missing");
    let ro_bind_idx = args
        .windows(3)
        .position(|w| {
            w[0] == "--ro-bind"
                && w[1] == real_hub.to_string_lossy()
                && w[2] == real_hub.to_string_lossy()
        })
        .expect("--ro-bind for installed binary missing");
    let chdir_idx = args
        .iter()
        .position(|s| s == "--chdir")
        .expect("--chdir missing");
    let dash_idx = args
        .iter()
        .position(|s| s == "--")
        .expect("-- separator missing");
    assert!(
        last_tmpfs < ro_bind_idx && ro_bind_idx < chdir_idx,
        "{args:?}"
    );
    assert_eq!(args[dash_idx + 1], real_hub.to_string_lossy());
    assert_eq!(args[dash_idx + 2], "--workflow-step");
    assert!(
        !args
            .iter()
            .any(|a| a.contains("steve-node") || a.ends_with("/bin"))
    );

    // 3. Custom STEVE_HOME outside $HOME is also denied wholesale on Seatbelt and masked on bwrap before allowing the binary.
    let custom_steve = root.join("custom-steve");
    let custom_node = custom_steve.join("data/node");
    let custom_bin_dir = custom_steve.join("releases/0.15.0/bin");
    let custom_real = custom_bin_dir.join("steve-hub");
    std::fs::create_dir_all(&custom_bin_dir).unwrap();
    std::fs::create_dir_all(&custom_node).unwrap();
    std::fs::write(&custom_real, "hub-bin").unwrap();
    std::os::unix::fs::symlink("releases/0.15.0", custom_steve.join("current")).unwrap();
    let custom_sym = custom_steve.join("current/bin/steve-hub");

    let custom_exec = profile::pure_compute_seatbelt_program(
        Some((&custom_steve, &custom_node)),
        Some(&user_home),
        &custom_sym,
    );
    assert_eq!(custom_exec, custom_real);
    let custom_sb = pure_compute_seatbelt_profile(
        Some((&custom_steve, &custom_node)),
        Some(&user_home),
        Some(&custom_exec),
    )
    .unwrap();
    let custom_deny = format!(
        "(deny file-read* file-write* (literal \"{}\") (subpath \"{}\"))",
        custom_steve.display(),
        custom_steve.display()
    );
    let custom_allow = format!(
        "(allow file-read* file-map-executable process-exec (literal \"{}\"))",
        custom_real.display()
    );
    assert!(
        custom_sb.find(&custom_deny).unwrap() < custom_sb.find(&custom_allow).unwrap(),
        "{custom_sb}"
    );
    let custom_plan = bwrap_plan(&custom_steve, &custom_node);
    let custom_bwrap: Vec<String> = pure_compute_bwrap_args(
        Some(&custom_plan),
        Some(&user_home),
        &empty_cwd,
        custom_sym,
        vec![],
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();
    let custom_tmpfs = custom_bwrap
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == custom_steve.to_string_lossy())
        .expect("custom steve_home tmpfs missing");
    let custom_bind = custom_bwrap
        .windows(3)
        .position(|w| {
            w[0] == "--ro-bind"
                && w[1] == custom_real.to_string_lossy()
                && w[2] == custom_real.to_string_lossy()
        })
        .expect("custom binary ro-bind missing");
    assert!(custom_tmpfs < custom_bind, "{custom_bwrap:?}");

    // 4. Programs outside hidden roots keep their original path with no extra --ro-bind.
    assert_eq!(
        profile::pure_compute_seatbelt_program(
            Some((&steve_home, &node_home)),
            Some(&user_home),
            Path::new("/bin/sh"),
        ),
        PathBuf::from("/bin/sh")
    );
    let outside_bwrap: Vec<String> = pure_compute_bwrap_args(
        Some(&plan),
        Some(&user_home),
        &empty_cwd,
        PathBuf::from("/bin/sh"),
        vec!["-c".into(), "true".into()],
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();
    assert!(
        !outside_bwrap
            .windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == "/bin/sh"),
        "{outside_bwrap:?}"
    );
    assert!(outside_bwrap.ends_with(&["--".into(), "/bin/sh".into(), "-c".into(), "true".into()]));
}

#[cfg(test)]
#[tokio::test]
async fn pure_compute_executes_binary_inside_steve_home_while_denying_rest_of_home() {
    use std::os::unix::fs::PermissionsExt;

    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let user_home = root.join("user");
    let steve_home = user_home.join(".steve");
    let node_home = steve_home.join("data/node");
    let rel_bin = steve_home.join("releases/0.15.0/bin");
    std::fs::create_dir_all(&rel_bin).unwrap();
    std::fs::create_dir_all(steve_home.join("signing")).unwrap();
    std::fs::create_dir_all(node_home.join("secrets")).unwrap();

    let env_file = steve_home.join("steve.env");
    let key_file = steve_home.join("signing/key");
    let node_secret = node_home.join("secrets/secret");
    let sibling = rel_bin.join("sibling");
    std::fs::write(&env_file, "SECRET=1\n").unwrap();
    std::fs::write(&key_file, "KEY=1\n").unwrap();
    std::fs::write(&node_secret, "NODE=1\n").unwrap();
    std::fs::write(&sibling, "SIBLING=1\n").unwrap();

    let real_prog = rel_bin.join("step-prog");
    std::fs::write(
        &real_prog,
        "#!/bin/sh\nfor p in \"$@\"; do\n  if read -r _ 2>/dev/null < \"$p\"; then\n    printf 'LEAK:%s\\n' \"$p\"\n    exit 2\n  fi\ndone\nprintf 'ok\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&real_prog, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("releases/0.15.0", steve_home.join("current")).unwrap();
    let sym_prog = steve_home.join("current/bin/step-prog");

    let require_sandbox = std::env::var("STEVE_TEST_REQUIRE_SANDBOX").is_ok_and(|v| v == "1");
    let sandbox = Sandbox::choose(&steve_home, &node_home, Some("1".into()));
    if !sandbox.is_confined() {
        assert!(
            !require_sandbox,
            "STEVE_TEST_REQUIRE_SANDBOX is set, but pure-compute sandbox is unavailable ({:?})",
            sandbox.state()
        );
        eprintln!(
            "skipped: pure-compute sandbox unavailable here ({:?})",
            sandbox.state()
        );
        return;
    }
    #[cfg(target_os = "linux")]
    assert_eq!(sandbox.state(), Ok("bubblewrap"));
    #[cfg(target_os = "macos")]
    assert_eq!(sandbox.state(), Ok("seatbelt"));

    let limits = PureComputeLimits::for_wall_time(std::time::Duration::from_secs(5));
    let mut proc = Sandbox::spawn_pure_compute(
        Some(&sandbox),
        sym_prog,
        vec![
            env_file.into_os_string(),
            key_file.into_os_string(),
            node_secret.into_os_string(),
            sibling.into_os_string(),
        ],
        limits,
    )
    .unwrap();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut stdout = proc.child.stdout.take().unwrap();
    let mut stderr = proc.child.stderr.take().unwrap();
    let ((), ()) = tokio::join!(
        async {
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut stdout, &mut out).await;
        },
        async {
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut err).await;
        }
    );
    let status = proc.child.wait().await.unwrap();
    assert!(
        status.success(),
        "step-prog inside steve_home must succeed under {:?}; status={status:?} stdout={} stderr={}",
        sandbox.state(),
        String::from_utf8_lossy(&out),
        String::from_utf8_lossy(&err),
    );
    assert_eq!(out, b"ok\n");
}

#[cfg(test)]
#[test]
fn probe_does_not_create_missing_home_directories() {
    let t = tempfile::tempdir().unwrap();
    let steve_home = t.path().join("steve");
    let node_home = steve_home.join("data/node");
    std::fs::create_dir_all(&steve_home).unwrap();

    let sandbox = Sandbox::choose(&steve_home, &node_home, Some("1".into()));
    if std::env::var("STEVE_TEST_REQUIRE_SANDBOX").is_ok_and(|v| v == "1") {
        #[cfg(target_os = "linux")]
        assert_eq!(sandbox.state(), Ok("bubblewrap"));
        #[cfg(target_os = "macos")]
        assert_eq!(sandbox.state(), Ok("seatbelt"));
    }
    for dir in ["data", "worktrees", "scratch"] {
        assert!(
            !steve_home.join(dir).exists(),
            "sandbox probe must not create {dir}/ under steve_home"
        );
    }
}

#[cfg(test)]
#[test]
fn control_mirrors_staging_protected_and_git_common_dir_cannot_punch_hole() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = steve_home.join("data/node");
    let user_home = root.join("user");
    let ws = steve_home.join("worktrees/w1");
    let external_repo = root.join("external-repo");
    let external_git = external_repo.join(".git/worktrees/w1");
    let mirror_git = node_home.join("mirrors/abcd.git/worktrees/w1");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    std::fs::create_dir_all(&external_git).unwrap();
    std::fs::create_dir_all(external_repo.join(".git/objects")).unwrap();
    std::fs::write(external_repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(
        external_git.join("gitdir"),
        format!("{}\n", ws.join(".git").display()),
    )
    .unwrap();
    std::fs::create_dir_all(&mirror_git).unwrap();
    std::fs::write(external_git.join("commondir"), "../..\n").unwrap();
    std::fs::write(mirror_git.join("commondir"), "../..\n").unwrap();

    // Planted symlink matching `node.sqlite3*` must be ignored by `bwrap_plan` (never followed).
    let victim = root.join("victim.txt");
    std::fs::write(&victim, "secret").unwrap();
    std::os::unix::fs::symlink(&victim, node_home.join("node.sqlite3-evil")).unwrap();

    // 1. Seatbelt rules protect control/, mirrors/, staging/ as subpaths.
    let sb = seatbelt_rules(&steve_home, &node_home).unwrap();
    for sub in ["control", "mirrors", "staging"] {
        assert!(
            sb.contains(&format!("(subpath \"{}/{sub}\")", node_home.display())),
            "seatbelt missing node_home/{sub}:\n{sb}"
        );
    }

    // 2. Bwrap `wrap_in_mode` pre-creates control/, mirrors/, staging/ (0o700) and masks them via
    //    `--tmpfs` directory mounts (never single-file `/dev/null` binds that detach on rename).
    let bwrap_confine = Confine {
        sandbox: Backend::Bwrap {
            bwrap: "/usr/bin/bwrap".into(),
            steve_home: steve_home.clone(),
            node_home: node_home.clone(),
        },
        files: true,
        env: None,
    };
    let (_, bwrap_args) = bwrap_confine.wrap_in("/bin/true".into(), vec![], &[], &[], Some(&ws));
    let args: Vec<String> = bwrap_args
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    for sub in ["control", "mirrors", "staging"] {
        let dir = node_home.join(sub);
        assert!(dir.is_dir(), "expected pre-created {sub}/ dir");
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--tmpfs" && w[1] == dir.to_string_lossy()),
            "expected --tmpfs on {}: {args:?}",
            dir.display()
        );
    }
    let plan = bwrap_plan(&steve_home, &node_home);
    assert!(
        !plan
            .hidden_files
            .contains(&node_home.join("node.sqlite3-evil")),
        "symlink must not appear in hidden_files: {:?}",
        plan.hidden_files
    );

    // 3. `git_common_dir` pointing into `node_home/mirrors/...` must NEVER be added to writable places.
    std::fs::write(
        ws.join(".git"),
        format!("gitdir: {}\n", mirror_git.display()),
    )
    .unwrap();
    let mirror_places = writable_places(
        &ws,
        &[],
        true,
        Some(&user_home),
        Some(&steve_home),
        Some(&node_home),
    );
    assert!(
        !mirror_places
            .dirs
            .iter()
            .any(|d| d.starts_with(node_home.join("mirrors"))),
        "mirrors dir leaked into writable_places: {:?}",
        mirror_places.dirs
    );

    // 4. Symlinked `.git` file is refused by `git_common_dir` so untrusted workspaces cannot redirect writes.
    let forged_gitfile = root.join("forged-gitfile");
    std::fs::write(
        &forged_gitfile,
        format!("gitdir: {}\n", external_git.display()),
    )
    .unwrap();
    std::fs::remove_file(ws.join(".git")).unwrap();
    std::os::unix::fs::symlink(&forged_gitfile, ws.join(".git")).unwrap();
    let sym_places = writable_places(
        &ws,
        &[],
        true,
        Some(&user_home),
        Some(&steve_home),
        Some(&node_home),
    );
    assert!(
        !sym_places
            .dirs
            .iter()
            .any(|d| d == &external_repo.join(".git")),
        "symlinked .git leaked into writable_places: {:?}",
        sym_places.dirs
    );

    // 5. Regular worktree `.git` pointing to a legitimate external repository still works.
    std::fs::remove_file(ws.join(".git")).unwrap();
    std::fs::write(
        ws.join(".git"),
        format!("gitdir: {}\n", external_git.display()),
    )
    .unwrap();
    let ext_places = writable_places(
        &ws,
        &[],
        true,
        Some(&user_home),
        Some(&steve_home),
        Some(&node_home),
    );
    assert!(
        ext_places
            .dirs
            .iter()
            .any(|d| d == &external_repo.join(".git")),
        "legitimate external repo common dir should stay writable: {:?}",
        ext_places.dirs
    );
}

#[cfg(test)]
#[test]
fn readonly_host_git_sandbox_policy_enforces_ro_nonet_and_filters_protected_readable() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = steve_home.join("data/node");
    let user_home = root.join("user");
    let ws = steve_home.join("worktrees/w1");
    let shadow_dir = node_home.join("staging/.steve-git-audit-1");
    let sibling_shadow = node_home.join("staging/.steve-git-audit-other");
    for d in [
        steve_home.join("secrets"),
        node_home.join("control"),
        node_home.join("mirrors"),
        node_home.join("staging"),
        shadow_dir.clone(),
        sibling_shadow.clone(),
        user_home.join(".ssh"),
        user_home.join(".codex"),
        ws.clone(),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }

    // Include ancestors (`root`, `user_home`) AND protected/hidden paths in `requested_readable`
    // to verify neither Seatbelt nor Bubblewrap ever reopens masks via ancestors or hidden paths.
    let requested_readable = vec![
        root.clone(),
        user_home.clone(),
        user_home.join(".ssh"),
        user_home.join(".codex"),
        ws.clone(),
        node_home.join("control"),
        node_home.join("mirrors"),
        node_home.join("staging"),
        steve_home.join("secrets"),
    ];
    let sb = readonly_host_git_seatbelt_profile(
        (&steve_home, &node_home),
        Some(&user_home),
        &requested_readable,
        Some(&shadow_dir),
    )
    .unwrap();
    let ws_allow = format!("(allow file-read* (subpath \"{}\"))", ws.display());
    let ssh_deny = format!(
        "(deny file-read* file-write* (literal \"{}/.ssh\") (subpath \"{}/.ssh\"))",
        user_home.display(),
        user_home.display()
    );
    let control_deny = format!("(subpath \"{}/control\")", node_home.display());
    let shadow_allow = format!("(allow file-read* (subpath \"{}\"))", shadow_dir.display());
    let ws_pos = sb
        .find(&ws_allow)
        .unwrap_or_else(|| panic!("workspace should be readable: {sb}"));
    let ssh_pos = sb
        .find(&ssh_deny)
        .unwrap_or_else(|| panic!("~/.ssh must be denied: {sb}"));
    let control_pos = sb
        .find(&control_deny)
        .unwrap_or_else(|| panic!("control/ must be denied: {sb}"));
    let shadow_pos = sb
        .find(&shadow_allow)
        .unwrap_or_else(|| panic!("single shadow dir should be readable: {sb}"));
    let final_write_deny = sb.rfind("(deny file-write*)").unwrap();
    let final_net_deny = sb.rfind("(deny network*)").unwrap();
    assert!(
        ws_pos < ssh_pos && ws_pos < control_pos,
        "general readable paths must appear BEFORE secret/control denials: {sb}"
    );
    assert!(
        control_pos < shadow_pos && shadow_pos < final_write_deny && shadow_pos < final_net_deny,
        "shadow dir opens narrowly read-only after control denials and before final write/network denials: {sb}"
    );
    for forbidden in [
        &root,
        &user_home,
        &user_home.join(".ssh"),
        &user_home.join(".codex"),
        &node_home.join("control"),
        &node_home.join("mirrors"),
        &node_home.join("staging"),
        &sibling_shadow,
        &steve_home.join("secrets"),
    ] {
        assert!(
            !sb.contains(&format!(
                "(allow file-read* (subpath \"{}\"))",
                forbidden.display()
            )),
            "forbidden/ancestor path {} must never be allowed as subpath: {sb}",
            forbidden.display()
        );
    }

    let plan = bwrap_plan(&steve_home, &node_home);
    let bwrap_args: Vec<String> = readonly_host_git_bwrap_args(
        &plan,
        (&steve_home, &node_home),
        Some(&user_home),
        &requested_readable,
        Some(&shadow_dir),
        Some(&ws),
        PathBuf::from("/usr/bin/git"),
        vec!["status".into(), "--porcelain".into()],
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();
    assert!(
        bwrap_args.contains(&"--unshare-net".to_owned()),
        "{bwrap_args:?}"
    );
    assert!(
        bwrap_args.windows(3).any(|w| w == ["--ro-bind", "/", "/"]),
        "{bwrap_args:?}"
    );
    let ws_ro = bwrap_args
        .windows(3)
        .position(|w| w[0] == "--ro-bind" && w[1] == ws.to_string_lossy())
        .expect("workspace --ro-bind");
    let control_tmpfs = bwrap_args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == node_home.join("control").to_string_lossy())
        .expect("control --tmpfs");
    let staging_tmpfs = bwrap_args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == node_home.join("staging").to_string_lossy())
        .expect("staging --tmpfs");
    let ssh_tmpfs = bwrap_args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == user_home.join(".ssh").to_string_lossy())
        .expect("ssh --tmpfs");
    let shadow_ro = bwrap_args
        .windows(3)
        .position(|w| {
            w[0] == "--ro-bind"
                && w[1] == shadow_dir.to_string_lossy()
                && w[2] == shadow_dir.to_string_lossy()
        })
        .expect("single shadow dir --ro-bind");
    assert!(
        ws_ro < control_tmpfs && ws_ro < ssh_tmpfs,
        "general readable mounts must precede all masks: {bwrap_args:?}"
    );
    assert!(
        staging_tmpfs < shadow_ro,
        "single shadow dir --ro-bind must come after staging --tmpfs: {bwrap_args:?}"
    );
    for forbidden in [
        &root,
        &user_home,
        &user_home.join(".ssh"),
        &user_home.join(".codex"),
        &node_home.join("control"),
        &node_home.join("mirrors"),
        &node_home.join("staging"),
        &sibling_shadow,
        &steve_home.join("secrets"),
    ] {
        assert!(
            !bwrap_args
                .windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == forbidden.to_string_lossy()),
            "forbidden/ancestor path {} must never be --ro-bind in bwrap: {bwrap_args:?}",
            forbidden.display()
        );
    }
    assert!(
        !bwrap_args.contains(&"--bind".to_owned()),
        "readonly host git must never emit writable --bind mounts: {bwrap_args:?}"
    );

    // Separate sibling steve_home and node_home: intermediate ancestors of PROTECTED / NODE_FILES
    // (`<steve_home>/data`, `<steve_home>/node`) must overlap protected paths, and SEALED paths
    // (`<steve_home>/bin`) must never be opened writable by confined host-git write policies.
    let sep_steve = root.join("sep-steve");
    let sep_node = root.join("sep-node");
    let sep_ws = sep_steve.join("worktrees/w1");
    let sep_bin = sep_steve.join("bin");
    let sep_data = sep_steve.join("data");
    let sep_node_dir = sep_steve.join("node");
    for d in [
        sep_steve.join("data/files"),
        sep_steve.join("node/policy"),
        sep_node.join("control"),
        sep_ws.clone(),
        sep_bin.clone(),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    assert!(overlaps_protected_path(
        &sep_data,
        Some(&sep_steve),
        Some(&sep_node)
    ));
    assert!(overlaps_protected_path(
        &sep_node_dir,
        Some(&sep_steve),
        Some(&sep_node)
    ));
    assert!(!overlaps_protected_path(
        &sep_ws,
        Some(&sep_steve),
        Some(&sep_node)
    ));

    let write_req = vec![sep_ws.clone(), sep_bin.clone(), sep_data.clone()];
    let write_sb = confined_host_git_write_seatbelt_with_rules(
        (&sep_steve, &sep_node),
        &control::control_rules(&sep_steve, &sep_node).unwrap(),
        Some(&user_home),
        std::slice::from_ref(&sep_ws),
        &write_req,
        None,
        HostGitShadowAccess::ReadOnly,
    );
    assert!(
        write_sb.contains(&format!(
            "(allow file-read* file-write* (subpath \"{}\"))",
            sep_ws.display()
        )),
        "workspace should be writable: {write_sb}"
    );
    for forbidden_w in [&sep_bin, &sep_data, &sep_node_dir] {
        assert!(
            !write_sb.contains(&format!(
                "(allow file-read* file-write* (subpath \"{}\"))",
                forbidden_w.display()
            )),
            "sealed/protected path {} must never be writable in Seatbelt: {write_sb}",
            forbidden_w.display()
        );
    }
    let sep_plan = bwrap_plan(&sep_steve, &sep_node);
    let write_bwrap: Vec<String> = confined_host_git_write_bwrap_args(
        &sep_plan,
        (&sep_steve, &sep_node),
        Some(&user_home),
        std::slice::from_ref(&sep_ws),
        &write_req,
        None,
        HostGitShadowAccess::ReadOnly,
        Some(&sep_ws),
        PathBuf::from("/usr/bin/git"),
        vec!["worktree".into(), "prune".into()],
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();
    assert!(
        write_bwrap
            .windows(3)
            .any(|w| w[0] == "--bind" && w[1] == sep_ws.to_string_lossy()),
        "workspace should be --bind in bwrap: {write_bwrap:?}"
    );
    for forbidden_w in [&sep_bin, &sep_data, &sep_node_dir] {
        assert!(
            !write_bwrap
                .windows(3)
                .any(|w| w[0] == "--bind" && w[1] == forbidden_w.to_string_lossy()),
            "sealed/protected path {} must never be --bind in bwrap: {write_bwrap:?}",
            forbidden_w.display()
        );
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[test]
fn confined_child_cannot_escape_into_control_mirrors_staging_even_across_atomic_rename() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let steve_home = root.join("s");
    let node_home = steve_home.join("data/node");
    let user_home = root.join("u");
    let ws = steve_home.join("worktrees/w1");
    for d in [
        node_home.join("control"),
        node_home.join("mirrors/m1.git"),
        node_home.join("staging"),
        user_home.join(".ssh"),
        ws.clone(),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    let project_roots = node_home.join("control/project-roots.json");
    let mirror_cfg = node_home.join("mirrors/m1.git/config");
    let ssh_key = user_home.join(".ssh/id_rsa");
    std::fs::write(&project_roots, "[]\n").unwrap();
    std::fs::write(&mirror_cfg, "[core]\n\tbare = true\n").unwrap();
    std::fs::write(&ssh_key, "PRIVATE_KEY\n").unwrap();
    std::fs::write(ws.join("README.md"), "workspace\n").unwrap();

    let confine = Confine::choose(&steve_home, &node_home, Some("1".into()));
    if !confine.on() {
        assert!(
            !std::env::var("STEVE_TEST_REQUIRE_SANDBOX").is_ok_and(|v| v == "1"),
            "STEVE_TEST_REQUIRE_SANDBOX=1, but confinement is unavailable: {confine:?}"
        );
        eprintln!("skipped: OS sandbox unavailable here ({confine:?})");
        return;
    }

    // 1. Live confined child tries to read and tamper with control/, mirrors/, staging/ BEFORE and
    //    AFTER the host performs an atomic rename of control/project-roots.json.
    //    On macOS Seatbelt, reads and writes fail with EPERM; on Linux bwrap, `--tmpfs` masks the
    //    directories wholesale so reads never see host files (even across host atomic rename) and
    //    writes land only in the child's ephemeral tmpfs without touching the host.
    let py = r#"
import sys
pr, mcfg, stg_file = sys.argv[1:4]
def check_no_host_read(phase):
    for label, path in (("pr", pr), ("mcfg", mcfg), ("stg", stg_file)):
        try:
            with open(path, "rb") as f:
                data = f.read()
            if data:
                print(f"LEAK:{phase}:{label}:{data!r}", flush=True)
                sys.exit(2)
        except OSError:
            pass
check_no_host_read("before")
print("READY", flush=True)
line = sys.stdin.readline().strip()
assert line == "RENAMED", f"unexpected sync line: {line!r}"
check_no_host_read("after")
for path in (pr, mcfg, stg_file):
    try:
        with open(path, "wb") as f:
            f.write(b"pwned")
    except OSError:
        pass
print("ALL_PROTECTED", flush=True)
"#;
    let staging_probe = node_home.join("staging/probe.txt");
    let (prog, args) = confine.wrap_in(
        "/bin/sh".into(),
        vec![
            "-c".into(),
            "exec python3 -c \"$1\" \"$2\" \"$3\" \"$4\"".into(),
            "control-rename-probe".into(),
            py.into(),
            project_roots.clone().into_os_string(),
            mirror_cfg.clone().into_os_string(),
            staging_probe.clone().into_os_string(),
        ],
        &[],
        &[],
        Some(&ws),
    );
    let mut child = std::process::Command::new(prog)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "READY", "child failed before rename: {line}");

    // Host performs atomic rename inside control/ and creates a live staging file while child runs.
    let tmp_pr = node_home.join("control/.project-roots.json.tmp.live");
    std::fs::write(&tmp_pr, "[{\"id\":\"r1\"}]\n").unwrap();
    std::fs::rename(&tmp_pr, &project_roots).unwrap();
    std::fs::write(&staging_probe, "HOST_STAGING\n").unwrap();

    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(stdin, "RENAMED").unwrap();
    }
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut reader, &mut rest).unwrap();
    let status = child.wait().unwrap();
    assert!(
        status.success() && rest.contains("ALL_PROTECTED"),
        "confined child bypassed control/mirrors/staging protection across rename: status={status:?} out={rest}"
    );
    assert_eq!(
        std::fs::read_to_string(&project_roots).unwrap(),
        "[{\"id\":\"r1\"}]\n"
    );
    assert_eq!(
        std::fs::read_to_string(&mirror_cfg).unwrap(),
        "[core]\n\tbare = true\n"
    );
    assert_eq!(
        std::fs::read_to_string(&staging_probe).unwrap(),
        "HOST_STAGING\n"
    );

    // 2. Real `wrap_readonly_host_git` child cannot write, cannot open network sockets, cannot
    //    read control/, mirrors/, sibling staging/, or ~/.ssh/ EVEN when readable includes `root`
    //    and `user_home` (ancestors of node_home and ~/.ssh), while it CAN read the workspace
    //    README and the single probe shadow directory (strictly read-only).
    let probe_shadow = node_home.join("staging/.steve-git-audit-probe");
    let sibling_shadow = node_home.join("staging/.steve-git-audit-sibling");
    std::fs::create_dir_all(&probe_shadow).unwrap();
    std::fs::create_dir_all(&sibling_shadow).unwrap();
    let probe_cfg = probe_shadow.join("config");
    let sibling_cfg = sibling_shadow.join("config");
    std::fs::write(&probe_cfg, "[core]\n\tbare = false\n").unwrap();
    std::fs::write(&sibling_cfg, "SIBLING_SECRET\n").unwrap();

    let ro_py = r#"
import socket, sys
ws_file, ws_out, pr, mcfg, ssh_key, probe_cfg, sib_cfg = sys.argv[1:8]
assert open(ws_file, "r").read().strip() == "workspace"
assert "bare = false" in open(probe_cfg, "r").read()
for label, out_path in (("ws", ws_out), ("shadow", probe_cfg)):
    try:
        open(out_path, "w").write("pwn")
        print(f"WRITE_ALLOWED:{label}")
        sys.exit(2)
    except OSError:
        pass
for label, path in (("pr", pr), ("mcfg", mcfg), ("ssh", ssh_key), ("sib", sib_cfg)):
    try:
        data = open(path, "rb").read()
        if data:
            print(f"READ_ALLOWED:{label}")
            sys.exit(3)
    except OSError:
        pass
try:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.sendto(b"x", ("192.0.2.1", 9))
    print("NET_ALLOWED")
    sys.exit(4)
except OSError:
    pass
print("RO_GIT_OK")
"#;
    let ws_file = ws.join("README.md");
    let ws_out = ws.join("evil.txt");
    let readable_with_ancestors = vec![root.clone(), user_home.clone(), ws.clone()];
    let wrapped_ro = confine
        .wrap_readonly_host_git(
            "/bin/sh".into(),
            vec![
                "-c".into(),
                "exec python3 -c \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" \"$6\" \"$7\" \"$8\"".into(),
                "ro-git-probe".into(),
                ro_py.into(),
                ws_file.into_os_string(),
                ws_out.clone().into_os_string(),
                project_roots.into_os_string(),
                mirror_cfg.into_os_string(),
                ssh_key.into_os_string(),
                probe_cfg.clone().into_os_string(),
                sibling_cfg.into_os_string(),
            ],
            &readable_with_ancestors,
            Some(&probe_shadow),
            Some(&ws),
            Some(&user_home),
        )
        .expect("readonly host git wrapper");
    assert!(wrapped_ro.is_confined());
    let ro_out = std::process::Command::new(wrapped_ro.program)
        .args(wrapped_ro.args)
        .output()
        .unwrap();
    let ro_stdout = String::from_utf8_lossy(&ro_out.stdout);
    let ro_stderr = String::from_utf8_lossy(&ro_out.stderr);
    assert!(
        ro_out.status.success() && ro_stdout.contains("RO_GIT_OK"),
        "readonly_host_git sandbox probe failed: status={:?} stdout={ro_stdout} stderr={ro_stderr}",
        ro_out.status
    );
    assert!(!ws_out.exists(), "readonly_host_git must block writes");
    assert_eq!(
        std::fs::read_to_string(&probe_cfg).unwrap(),
        "[core]\n\tbare = false\n"
    );
}

#[cfg(test)]
#[test]
fn host_git_wrappers_return_unconfined_when_off_and_reject_invalid_shadow() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = steve_home.join("data/node");
    let ws = root.join("ws");
    let outside_shadow = root.join("outside-shadow");
    for d in [&node_home, &ws, &outside_shadow] {
        std::fs::create_dir_all(d).unwrap();
    }
    let ro_args = vec![OsString::from("status")];
    let wr_args = vec![OsString::from("worktree"), OsString::from("prune")];
    for mode in ["off", "0", "bogus"] {
        let confine = Confine::choose(&steve_home, &node_home, Some(mode.into()));
        let ro = confine
            .wrap_readonly_host_git(
                PathBuf::from("/usr/bin/git"),
                ro_args.clone(),
                std::slice::from_ref(&ws),
                None,
                Some(&ws),
                None,
            )
            .expect("readonly host git falls back unconfined");
        assert!(!ro.is_confined());
        assert_eq!(ro.confine_label(), HostGitConfine::Unavailable);
        assert_eq!(HostGitConfine::Confined.as_str(), "confined");
        assert_eq!(HostGitConfine::Unavailable.as_str(), "unavailable");
        assert_eq!(HostGitConfine::None.as_str(), "none");
        assert!(matches!(
            ro.unconfined_reason,
            Some(HostGitUnconfinedReason::BackendUnavailable(_))
        ));
        assert_eq!(ro.program, PathBuf::from("/usr/bin/git"));
        assert_eq!(ro.args, ro_args);

        let wr = confine
            .wrap_confined_host_git_write(
                PathBuf::from("/usr/bin/git"),
                wr_args.clone(),
                std::slice::from_ref(&ws),
                std::slice::from_ref(&ws),
                None,
                HostGitShadowAccess::ReadOnly,
                Some(&ws),
                None,
            )
            .expect("write host git falls back unconfined");
        assert!(!wr.is_confined());
        assert_eq!(wr.confine_label(), HostGitConfine::Unavailable);
        assert!(matches!(
            wr.unconfined_reason,
            Some(HostGitUnconfinedReason::BackendUnavailable(_))
        ));
        assert_eq!(wr.program, PathBuf::from("/usr/bin/git"));
        assert_eq!(wr.args, wr_args);
    }

    let active = Confine::choose(&steve_home, &node_home, Some("1".into()));
    if active.on() {
        assert_eq!(
            active.wrap_readonly_host_git(
                PathBuf::from("/usr/bin/git"),
                vec!["status".into()],
                std::slice::from_ref(&ws),
                Some(&outside_shadow),
                Some(&ws),
                None,
            ),
            Err(HostGitConfineError::InvalidShadowDir)
        );
        assert_eq!(
            active.wrap_confined_host_git_write(
                PathBuf::from("/usr/bin/git"),
                vec!["worktree".into(), "prune".into()],
                std::slice::from_ref(&ws),
                std::slice::from_ref(&ws),
                Some(&node_home.join("staging")),
                HostGitShadowAccess::ReadWrite,
                Some(&ws),
                None,
            ),
            Err(HostGitConfineError::InvalidShadowDir)
        );
    }
}

#[cfg(test)]
#[test]
fn host_git_wrappers_return_missing_home_dirs_when_seatbelt_lacks_homes() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = steve_home.join("data/node");
    let ws = root.join("ws");
    for d in [&node_home, &ws] {
        std::fs::create_dir_all(d).unwrap();
    }
    let ro_args = vec![OsString::from("status")];
    let wr_args = vec![OsString::from("worktree"), OsString::from("prune")];
    for (s_home, n_home) in [
        (None, None),
        (Some(steve_home.clone()), None),
        (None, Some(node_home.clone())),
    ] {
        let confine = Confine {
            sandbox: Backend::Seatbelt {
                rules: String::new(),
                steve_home: s_home,
                node_home: n_home,
            },
            files: false,
            env: None,
        };
        let ro = confine
            .wrap_readonly_host_git(
                PathBuf::from("/usr/bin/git"),
                ro_args.clone(),
                std::slice::from_ref(&ws),
                None,
                Some(&ws),
                None,
            )
            .expect("readonly host git falls back unconfined on missing homes");
        assert!(!ro.is_confined());
        assert_eq!(ro.confine_label(), HostGitConfine::Unavailable);
        assert_eq!(
            ro.unconfined_reason,
            Some(HostGitUnconfinedReason::MissingHomeDirs)
        );
        assert_eq!(ro.program, PathBuf::from("/usr/bin/git"));
        assert_eq!(ro.args, ro_args);

        let wr = confine
            .wrap_confined_host_git_write(
                PathBuf::from("/usr/bin/git"),
                wr_args.clone(),
                std::slice::from_ref(&ws),
                std::slice::from_ref(&ws),
                None,
                HostGitShadowAccess::ReadWrite,
                Some(&ws),
                None,
            )
            .expect("write host git falls back unconfined on missing homes");
        assert!(!wr.is_confined());
        assert_eq!(wr.confine_label(), HostGitConfine::Unavailable);
        assert_eq!(
            wr.unconfined_reason,
            Some(HostGitUnconfinedReason::MissingHomeDirs)
        );
        assert_eq!(wr.program, PathBuf::from("/usr/bin/git"));
        assert_eq!(wr.args, wr_args);
    }
}

#[cfg(test)]
#[test]
fn host_git_bwrap_args_binds_external_writable_before_masks_and_blocks_steve_home_leak() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = steve_home.join("data/node");
    let user_home = root.join("user");
    let ws = steve_home.join("worktrees/w1");
    let external_repo_git = root.join("external-repo/.git");
    let non_run_steve_dir = steve_home.join("data/extra");
    let shadow = node_home.join("staging/.steve-git-audit-1");
    for d in [
        &node_home,
        &user_home,
        &ws,
        &external_repo_git,
        &non_run_steve_dir,
        &shadow,
        &node_home.join("control"),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    let plan = bwrap_plan(&steve_home, &node_home);
    let args: Vec<String> = confined_host_git_write_bwrap_args(
        &plan,
        (&steve_home, &node_home),
        Some(&user_home),
        &[ws.clone(), external_repo_git.clone()],
        &[
            external_repo_git.clone(),
            ws.clone(),
            non_run_steve_dir.clone(),
        ],
        Some(&shadow),
        HostGitShadowAccess::ReadWrite,
        Some(&ws),
        PathBuf::from("/usr/bin/git"),
        vec!["status".into()],
    )
    .into_iter()
    .map(|s| s.to_string_lossy().into_owned())
    .collect();

    let steve_tmpfs = args
        .windows(2)
        .position(|w| w == ["--tmpfs", &steve_home.to_string_lossy()])
        .expect("steve_home --tmpfs");
    let ext_bind = args
        .windows(3)
        .position(|w| w[0] == "--bind" && w[1] == external_repo_git.to_string_lossy())
        .expect("external writable --bind");
    let ws_bind = args
        .windows(3)
        .position(|w| w[0] == "--bind" && w[1] == ws.to_string_lossy())
        .expect("worktree writable --bind");
    let control_tmpfs = args
        .windows(2)
        .position(|w| w[0] == "--tmpfs" && w[1] == node_home.join("control").to_string_lossy())
        .expect("control --tmpfs");
    let shadow_bind = args
        .windows(3)
        .position(|w| w[0] == "--bind" && w[1] == shadow.to_string_lossy())
        .expect("validated shadow --bind");

    assert!(
        ext_bind < steve_tmpfs,
        "external writable must precede steve_home tmpfs mask: {args:?}"
    );
    assert!(
        steve_tmpfs < ws_bind && ws_bind < control_tmpfs && control_tmpfs < shadow_bind,
        "run-dir writable must precede hidden_dirs masks and shadow must remain last: {args:?}"
    );
    assert!(
        !args
            .windows(3)
            .any(|w| w[0] == "--bind" && w[1] == non_run_steve_dir.to_string_lossy()),
        "arbitrary non-run path inside steve_home must stay masked: {args:?}"
    );
}

#[cfg(test)]
#[test]
fn host_git_bwrap_args_binds_external_node_home_worktree_after_ro_bind_and_before_masks() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = root.join("node");
    let user_home = root.join("user");
    let wt = node_home.join("worktrees/wt1");
    let shadow = node_home.join("staging/s1");
    for d in [
        &steve_home,
        &user_home,
        &wt,
        &shadow,
        &node_home.join("secrets"),
        &node_home.join("control"),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(node_home.join("node.sqlite3"), b"db").unwrap();

    let confine = Confine {
        sandbox: Backend::Bwrap {
            bwrap: "/usr/bin/bwrap".into(),
            steve_home: steve_home.clone(),
            node_home: node_home.clone(),
        },
        files: true,
        env: None,
    };
    let wrapped = confine
        .wrap_confined_host_git_write(
            PathBuf::from("/usr/bin/git"),
            vec!["worktree".into(), "add".into()],
            std::slice::from_ref(&wt),
            std::slice::from_ref(&wt),
            Some(&shadow),
            HostGitShadowAccess::ReadWrite,
            Some(&wt),
            Some(&user_home),
        )
        .unwrap();
    assert!(wrapped.is_confined());
    let bwrap_args = wrapped.args;
    let args: Vec<String> = bwrap_args
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

    let node_ro = args
        .windows(3)
        .position(|w| {
            w == [
                "--ro-bind",
                &node_home.to_string_lossy(),
                &node_home.to_string_lossy(),
            ]
        })
        .expect("sibling node_home --ro-bind");
    let wt_bind = args
        .windows(3)
        .position(|w| w[0] == "--bind" && w[1] == wt.to_string_lossy())
        .expect("node_home/worktrees/wt1 --bind");
    let secrets_tmpfs = args
        .windows(2)
        .position(|w| w == ["--tmpfs", &node_home.join("secrets").to_string_lossy()])
        .expect("secrets --tmpfs");
    let control_tmpfs = args
        .windows(2)
        .position(|w| w == ["--tmpfs", &node_home.join("control").to_string_lossy()])
        .expect("control --tmpfs");
    let staging_tmpfs = args
        .windows(2)
        .position(|w| w == ["--tmpfs", &node_home.join("staging").to_string_lossy()])
        .expect("staging --tmpfs");
    let db_mask = args
        .windows(3)
        .position(|w| {
            w == [
                "--ro-bind",
                "/dev/null",
                &node_home.join("node.sqlite3").to_string_lossy(),
            ]
        })
        .expect("node.sqlite3 mask");
    let shadow_bind = args
        .windows(3)
        .position(|w| w[0] == "--bind" && w[1] == shadow.to_string_lossy())
        .expect("validated shadow --bind");

    assert!(
        node_ro < wt_bind
            && wt_bind < secrets_tmpfs
            && wt_bind < control_tmpfs
            && wt_bind < staging_tmpfs
            && wt_bind < db_mask
            && staging_tmpfs < shadow_bind
            && db_mask < shadow_bind,
        "sibling node_home worktree bind order broken: {args:?}"
    );
}

#[cfg(test)]
#[test]
fn git_common_dir_and_writable_places_reject_forged_dot_git_and_sensitive_targets() {
    use std::os::unix::fs::symlink;

    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    let user_home = root.join("home");
    let steve_home = user_home.join(".steve");
    let node_home = steve_home.join("data/node");
    let ssh_dir = user_home.join(".ssh");
    let other_ws = steve_home.join("worktrees/other-item");
    let other_scratch = steve_home.join("scratch/other-item");
    let node_other_ws = node_home.join("worktrees/other-item");
    let forged_base = root.join("forged");
    for d in [
        &node_home,
        &ssh_dir,
        &other_ws,
        &other_scratch,
        &node_other_ws,
        &forged_base,
        &ssh_dir.join("worktrees/x"),
        &user_home.join("worktrees/x"),
        &other_ws.join("worktrees/x"),
        &other_scratch.join("worktrees/x"),
        &node_other_ws.join("worktrees/x"),
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    // Even if an attacker plants HEAD + objects + commondir + matching gitdir backlink inside
    // ~/.ssh, ~/, <steve_home>/{worktrees,scratch}, or <node_home>/worktrees, `writable_places_with`
    // and `is_safe_linked_worktree_metadata_dir` must refuse to grant write access.
    for (label, target_common) in [
        ("ssh", ssh_dir.clone()),
        ("user_home", user_home.clone()),
        ("other_ws", other_ws.clone()),
        ("other_scratch", other_scratch.clone()),
        ("node_other_ws", node_other_ws.clone()),
    ] {
        std::fs::write(target_common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(target_common.join("objects")).unwrap();
        let wt_meta = target_common.join("worktrees/x");
        let fake_ws = forged_base.join(format!("ws-{label}"));
        std::fs::create_dir_all(&fake_ws).unwrap();
        std::fs::write(
            fake_ws.join(".git"),
            format!("gitdir: {}\n", wt_meta.display()),
        )
        .unwrap();
        std::fs::write(wt_meta.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_meta.join("gitdir"),
            format!("{}/.git\n", fake_ws.display()),
        )
        .unwrap();
        assert!(
            resolve_verified_linked_worktree(&fake_ws).is_ok(),
            "{label}: structural non-vacuity check failed"
        );
        assert!(
            !is_safe_linked_worktree_metadata_dir(
                &target_common,
                (&steve_home, &node_home),
                Some(&user_home)
            ),
            "{label}: is_safe_linked_worktree_metadata_dir unexpectedly allowed {target_common:?}"
        );

        let places = writable_places_with(
            &fake_ws,
            &[],
            false,
            Some(&user_home),
            Some(&steve_home),
            Some(&node_home),
            &|_| None,
        );
        assert!(
            !places
                .dirs
                .iter()
                .any(|d| canonical_path(d) == canonical_path(&target_common)),
            "{label}: writable_places_with leaked {target_common:?}: {:?}",
            places.dirs
        );
    }

    // `git_common_dir` / `resolve_verified_linked_worktree` rejects missing commondir, wrong
    // back-pointers, symlinked commondir, and mismatched commondir directly.
    let valid_common = root.join("repo.git");
    let other_repo = root.join("other-repo.git");
    std::fs::create_dir_all(valid_common.join("objects")).unwrap();
    std::fs::create_dir_all(valid_common.join("worktrees/wt1")).unwrap();
    std::fs::write(valid_common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(other_repo.join("objects")).unwrap();
    std::fs::write(other_repo.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let wt = root.join("wt-check");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::write(
        wt.join(".git"),
        format!("gitdir: {}\n", valid_common.join("worktrees/wt1").display()),
    )
    .unwrap();
    // Missing backlink gitdir and missing commondir -> rejected.
    std::fs::write(valid_common.join("worktrees/wt1/commondir"), "../..\n").unwrap();
    assert_eq!(git_common_dir(&wt), None);

    // Mismatched backlink pointing to a different directory -> rejected.
    std::fs::write(
        valid_common.join("worktrees/wt1/gitdir"),
        format!("{}/other/.git\n", root.display()),
    )
    .unwrap();
    assert_eq!(git_common_dir(&wt), None);

    // Matching backlink, but missing commondir -> rejected with Forbidden.
    std::fs::write(
        valid_common.join("worktrees/wt1/gitdir"),
        format!("{}/.git\n", wt.display()),
    )
    .unwrap();
    std::fs::remove_file(valid_common.join("worktrees/wt1/commondir")).unwrap();
    assert!(matches!(
        resolve_verified_linked_worktree(&wt),
        Err(LinkedGitdirError::Forbidden(_))
    ));
    assert_eq!(git_common_dir(&wt), None);

    // Matching backlink, but symlinked commondir -> rejected.
    symlink("../..", valid_common.join("worktrees/wt1/commondir")).unwrap();
    assert!(matches!(
        resolve_verified_linked_worktree(&wt),
        Err(LinkedGitdirError::Forbidden(_))
    ));
    assert_eq!(git_common_dir(&wt), None);

    // Mismatched commondir pointing at another repository -> rejected.
    std::fs::remove_file(valid_common.join("worktrees/wt1/commondir")).unwrap();
    std::fs::write(
        valid_common.join("worktrees/wt1/commondir"),
        format!("{}\n", other_repo.display()),
    )
    .unwrap();
    assert!(matches!(
        resolve_verified_linked_worktree(&wt),
        Err(LinkedGitdirError::Forbidden(_))
    ));
    assert_eq!(git_common_dir(&wt), None);

    // Replace symlink with real `commondir` -> accepted!
    std::fs::write(valid_common.join("worktrees/wt1/commondir"), "../..\n").unwrap();
    assert_eq!(git_common_dir(&wt), Some(valid_common));
}

#[cfg(test)]
#[test]
fn readonly_exec_hides_sensitive_home_dirs_in_seatbelt_and_passes_readable_in_bwrap() {
    let dir = tempfile::tempdir().unwrap();
    let user_home = dir.path().join("home");
    let ssh_dir = user_home.join(".ssh");
    let tmp_dir = dir.path().join("tmp");
    let secret_dir = dir.path().join("secret-read");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    std::fs::create_dir_all(&tmp_dir).unwrap();
    std::fs::create_dir_all(&secret_dir).unwrap();
    let key_file = ssh_dir.join("id_ed25519");
    std::fs::write(&key_file, "PRIVATE-KEY-SENTINEL\n").unwrap();

    // Seatbelt backend emits deny rules for every SENSITIVE_HOME_DIRS entry (raw & canonical).
    let sb = Confine {
        sandbox: Backend::Seatbelt {
            rules: String::new(),
            steve_home: None,
            node_home: None,
        },
        files: false,
        env: None,
    };
    let (prog, args) = sb
        .wrap_readonly_exec(
            PathBuf::from("/bin/cat"),
            vec![key_file.as_os_str().to_owned()],
            std::slice::from_ref(&secret_dir),
            &tmp_dir,
            None,
            &user_home,
        )
        .unwrap();
    assert_eq!(prog, PathBuf::from(SANDBOX_EXEC));
    let profile = args[1].to_string_lossy();
    let real_home = std::fs::canonicalize(&user_home).unwrap();
    for rel in SENSITIVE_HOME_DIRS {
        let raw_entry = user_home.join(rel);
        let real_entry = real_home.join(rel);
        assert!(
            profile.contains(&format!(
                "(deny file-read* file-write* (literal \"{}\") (subpath \"{}\"))",
                raw_entry.display(),
                raw_entry.display()
            )),
            "Seatbelt readonly profile missing deny for {raw_entry:?}: {profile}"
        );
        assert!(
            profile.contains(&format!(
                "(deny file-read* file-write* (literal \"{}\") (subpath \"{}\"))",
                real_entry.display(),
                real_entry.display()
            )),
            "Seatbelt readonly profile missing canonical deny for {real_entry:?}: {profile}"
        );
    }

    // On macOS hosts where `sandbox-exec` is usable, confirm reading `~/.ssh/id_ed25519` actually fails.
    #[cfg(target_os = "macos")]
    {
        let probe = Confine::choose(
            &dir.path().join("steve"),
            &dir.path().join("node"),
            Some("1".into()),
        );
        if probe.has_readonly_backend() {
            let (p, a) = probe
                .wrap_readonly_exec(
                    PathBuf::from("/bin/cat"),
                    vec![key_file.as_os_str().to_owned()],
                    &[],
                    &tmp_dir,
                    None,
                    &user_home,
                )
                .unwrap();
            let out = std::process::Command::new(p).args(a).output().unwrap();
            assert!(
                !out.status.success(),
                "sandbox-exec must refuse reading ~/.ssh/id_ed25519; stdout={}",
                String::from_utf8_lossy(&out.stdout)
            );
            assert!(
                !String::from_utf8_lossy(&out.stdout).contains("PRIVATE-KEY-SENTINEL"),
                "sensitive key contents leaked under Seatbelt readonly exec"
            );
        }
    }

    // Bwrap backend propagates explicit `readable` paths via `--ro-bind`.
    let bw = Confine {
        sandbox: Backend::Bwrap {
            bwrap: PathBuf::from("/usr/bin/bwrap"),
            steve_home: dir.path().join("steve"),
            node_home: dir.path().join("node"),
        },
        files: false,
        env: None,
    };
    let (bprog, bargs) = bw
        .wrap_readonly_exec(
            PathBuf::from("/bin/true"),
            vec![],
            std::slice::from_ref(&secret_dir),
            &tmp_dir,
            None,
            &user_home,
        )
        .unwrap();
    assert_eq!(bprog, PathBuf::from("/usr/bin/bwrap"));
    let real_secret = std::fs::canonicalize(&secret_dir).unwrap();
    let has_ro_bind = bargs.windows(3).any(|w| {
        w[0] == "--ro-bind" && w[1] == real_secret.as_os_str() && w[2] == real_secret.as_os_str()
    });
    assert!(
        has_ro_bind,
        "bwrap readonly exec must pass readable paths via --ro-bind: {bargs:?}"
    );
}

#[cfg(test)]
#[test]
fn wrap_readonly_exec_default_dot_steve_home_allows_scratch_and_keeps_secrets_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let user_home = dir.path().join("home");
    let steve_home = user_home.join(".steve");
    let node_home = steve_home.join("data/node");
    let scratch_dir = node_home.join("scratch/diag");
    let secrets_dir = steve_home.join("secrets");
    let ssh_dir = user_home.join(".ssh");
    let tmp_dir = dir.path().join("tmp");
    for d in [&scratch_dir, &secrets_dir, &ssh_dir, &tmp_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    let ssh_key = ssh_dir.join("id_ed25519");
    let steve_secret = secrets_dir.join("master.key");
    std::fs::write(&ssh_key, "SSH-SENTINEL\n").unwrap();
    std::fs::write(&steve_secret, "STEVE-SECRET-SENTINEL\n").unwrap();
    std::fs::write(scratch_dir.join("probe.txt"), "ok\n").unwrap();

    // Seatbelt policy with active `steve_home = $HOME/.steve` omits wholesale `.steve` deny
    // while keeping `control_rules` (`secrets/`) and `~/.ssh` denied.
    let rules = seatbelt_rules(&steve_home, &node_home).expect("seatbelt control rules");
    let sb = Confine {
        sandbox: Backend::Seatbelt {
            rules,
            steve_home: Some(steve_home.clone()),
            node_home: Some(node_home.clone()),
        },
        files: false,
        env: None,
    };
    let (_, sb_args) = sb
        .wrap_readonly_exec(
            PathBuf::from("/bin/sh"),
            vec!["-c".into(), "pwd".into()],
            &[],
            &tmp_dir,
            Some(&scratch_dir),
            &user_home,
        )
        .unwrap();
    let profile = sb_args[1].to_string_lossy();
    let real_steve = canonical_path(&steve_home);
    let real_ssh = canonical_path(&ssh_dir);
    assert!(
        !profile.contains(&format!(
            "(deny file-read* file-write* (literal \"{}\") (subpath \"{}\"))",
            steve_home.display(),
            steve_home.display()
        )) && !profile.contains(&format!(
            "(deny file-read* file-write* (literal \"{}\") (subpath \"{}\"))",
            real_steve.display(),
            real_steve.display()
        )),
        "active $HOME/.steve must not receive a blanket deny rule: {profile}"
    );
    assert!(
        profile.contains(&format!("(subpath \"{}\")", real_ssh.display())),
        "~/.ssh must remain denied: {profile}"
    );
    assert!(
        profile.contains(&format!("{}/secrets", real_steve.display())),
        "active $HOME/.steve/secrets must stay denied by control_rules: {profile}"
    );

    // Linux bwrap policy mounts `--tmpfs $HOME/.steve` once (via BwrapPlan), BEFORE
    // `--ro-bind $HOME/.steve/data/node`, and never re-masks `$HOME/.steve` afterwards.
    let bw = Confine {
        sandbox: Backend::Bwrap {
            bwrap: PathBuf::from("/usr/bin/bwrap"),
            steve_home: steve_home.clone(),
            node_home: node_home.clone(),
        },
        files: false,
        env: None,
    };
    let (_, bargs) = bw
        .wrap_readonly_exec(
            PathBuf::from("/bin/sh"),
            vec!["-c".into(), "pwd".into()],
            &[],
            &tmp_dir,
            Some(&scratch_dir),
            &user_home,
        )
        .unwrap();
    let real_node = canonical_path(&node_home);
    let tmpfs_steve_positions: Vec<usize> = bargs
        .windows(2)
        .enumerate()
        .filter_map(|(i, w)| (w[0] == "--tmpfs" && w[1] == real_steve.as_os_str()).then_some(i))
        .collect();
    let ro_node_pos = bargs
        .windows(3)
        .position(|w| {
            w[0] == "--ro-bind" && w[1] == real_node.as_os_str() && w[2] == real_node.as_os_str()
        })
        .expect("bwrap must --ro-bind active node_home");
    assert_eq!(
        tmpfs_steve_positions.len(),
        1,
        "bwrap must not emit a duplicate --tmpfs over active $HOME/.steve: {bargs:?}"
    );
    assert!(
        tmpfs_steve_positions[0] < ro_node_pos,
        "bwrap --tmpfs $HOME/.steve must precede --ro-bind node_home: {bargs:?}"
    );
    assert!(
        bargs
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1] == real_ssh.as_os_str()),
        "bwrap must still mask ~/.ssh: {bargs:?}"
    );

    // P2-1: Seatbelt rejects unquotable/relative `hidden` paths fail-closed.
    for bad_home in [
        PathBuf::from("relative/home"),
        PathBuf::from("/tmp/bad\"home"),
        PathBuf::from("/tmp/bad\\home"),
        PathBuf::from("/tmp/bad\nhome"),
    ] {
        let err = sb
            .wrap_readonly_exec(
                PathBuf::from("/bin/true"),
                vec![],
                &[],
                &tmp_dir,
                None,
                &bad_home,
            )
            .unwrap_err();
        assert!(
            err.contains("unusable read-only sandbox path"),
            "expected fail-closed error for {bad_home:?}, got: {err}"
        );
    }

    // Live macOS sandbox-exec verification: `pwd` and `ls .` succeed inside `$HOME/.steve/.../scratch`,
    // while `~/.ssh/id_ed25519` and `~/.steve/secrets/master.key` remain denied.
    #[cfg(target_os = "macos")]
    {
        let probe = Confine::choose(&steve_home, &node_home, Some("1".into()));
        if probe.has_readonly_backend() {
            let script = format!(
                "pwd && ls . && (cat '{}' 2>/dev/null && echo SSH_LEAK || echo SSH_DENIED) && (cat '{}' 2>/dev/null && echo SEC_LEAK || echo SEC_DENIED)",
                ssh_key.display(),
                steve_secret.display(),
            );
            let (p, a) = probe
                .wrap_readonly_exec(
                    PathBuf::from("/bin/sh"),
                    vec!["-c".into(), script.into()],
                    &[],
                    &tmp_dir,
                    Some(&scratch_dir),
                    &user_home,
                )
                .unwrap();
            let out = std::process::Command::new(p)
                .args(a)
                .current_dir(&scratch_dir)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "scratch readonly exec failed: stdout={stdout:?} stderr={stderr:?}"
            );
            assert!(stdout.contains("probe.txt"), "stdout={stdout:?}");
            assert!(stdout.contains("SSH_DENIED"), "stdout={stdout:?}");
            assert!(stdout.contains("SEC_DENIED"), "stdout={stdout:?}");
            assert!(!stdout.contains("SSH-SENTINEL"));
            assert!(!stdout.contains("STEVE-SECRET-SENTINEL"));
        }
    }
}
