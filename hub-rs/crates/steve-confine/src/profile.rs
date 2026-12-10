//! One policy renderer for seatbelt, and one for bubblewrap. Differences between a regular
//! run, a read-only run and a control-plane fragment are inputs, not separate implementations.
use super::{BwrapPlan, LoginStore, LoginStoreScope, Places};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Default)]
enum Header {
    #[default]
    Expanded,
    Compact,
    None,
}
#[derive(Default)]
enum Writes<'a> {
    #[default]
    Ambient,
    Places(&'a Places),
    ReadOnly(&'a [PathBuf]),
}
#[derive(Default)]
enum Control<'a> {
    #[default]
    None,
    Homes(&'a Path, &'a Path),
    Fragment(&'a str),
}
#[derive(Default)]
struct SeatbeltPolicy<'a> {
    header: Header,
    writes: Writes<'a>,
    hidden: &'a [PathBuf],
    control: Control<'a>,
    readable: &'a [PathBuf],
    writable: &'a [PathBuf],
    login: Option<&'a LoginStore>,
}
fn render_seatbelt(policy: SeatbeltPolicy<'_>) -> Option<String> {
    let mut s = match policy.header {
        Header::Expanded => "(version 1)\n(allow default)\n".to_owned(),
        Header::Compact => "(version 1)(allow default)".to_owned(),
        Header::None => String::new(),
    };
    match policy.writes {
        Writes::Ambient => {}
        Writes::Places(places) => s.push_str(&seatbelt_writes(places)),
        Writes::ReadOnly(paths) => {
            s.push_str("(deny file-write*)\n(allow file-write*");
            for p in paths {
                let path = p.to_str()?;
                if path.contains(['"', '\\'])
                    || path.chars().any(char::is_control)
                    || !p.is_absolute()
                {
                    return None;
                }
                s.push_str(&format!(" (subpath \"{path}\")"));
            }
            s.push_str(" (literal \"/dev/null\") (literal \"/dev/tty\"))\n");
        }
    }
    s.push_str(&seatbelt_hide_cli(policy.hidden));
    match policy.control {
        Control::None => {}
        Control::Homes(steve, node) => s.push_str(&super::control::control_rules(steve, node)?),
        Control::Fragment(rules) => s.push_str(rules),
    }
    open_paths(&mut s, policy.readable, policy.writable);
    if let Some(login) = policy.login {
        s.push_str(&seatbelt_login(login));
    }
    Some(s)
}
fn open_paths(profile: &mut String, readable: &[PathBuf], writable: &[PathBuf]) {
    let opened = readable
        .iter()
        .map(|p| (p, "file-read*"))
        .chain(writable.iter().map(|p| (p, "file-read* file-write*")));
    for (r, ops) in opened {
        let real = std::fs::canonicalize(r).unwrap_or_else(|_| r.clone());
        // Keep both spellings and their original ordering, including duplicate named/real
        // entries: this preserves the previously generated policy byte for byte.
        for r in [r, &real] {
            for parent in r.ancestors().skip(1) {
                let parent = parent.to_string_lossy();
                if !parent.is_empty() && !parent.contains(['"', '\\']) {
                    profile.push_str(&format!(
                        "(allow file-read-metadata (literal \"{parent}\"))\n"
                    ));
                }
            }
            let r = r.to_string_lossy();
            if !r.contains(['"', '\\']) {
                profile.push_str(&format!("(allow {ops} (subpath \"{r}\"))\n"));
            }
        }
    }
}
pub(super) fn seatbelt_run(
    rules: &str,
    writes: Option<&Places>,
    hidden: &[PathBuf],
    readable: &[PathBuf],
    writable: &[PathBuf],
    login: Option<&LoginStore>,
) -> String {
    render_seatbelt(SeatbeltPolicy {
        writes: writes.map(Writes::Places).unwrap_or_default(),
        hidden,
        control: Control::Fragment(rules),
        readable,
        writable,
        login,
        ..Default::default()
    })
    .expect("validated run policy")
}
pub fn readonly_profile(writable: &[PathBuf]) -> Option<String> {
    render_seatbelt(SeatbeltPolicy {
        writes: Writes::ReadOnly(writable),
        ..Default::default()
    })
}
fn seatbelt_quotable_path(p: &Path) -> Option<&str> {
    let path = p.to_str()?;
    if !p.is_absolute() || path.contains(['"', '\\']) || path.chars().any(char::is_control) {
        return None;
    }
    Some(path)
}

/// `SENSITIVE_HOME_DIRS` under `user_home`, omitting entries whose canonical path matches the
/// active `steve_home` or `node_home` already protected by control-plane rules (`control_rules` /
/// `bwrap_plan`), so default `$HOME/.steve` installs keep scratch/run directories reachable while
/// `PROTECTED`, `NODE_FILES`, and `NODE_PROTECTED` stay masked.
pub(super) fn readonly_hidden_home_paths(
    user_home: &Path,
    active_homes: Option<(&Path, &Path)>,
) -> Vec<PathBuf> {
    let excluded = active_homes.map(|(s, n)| (super::canonical_path(s), super::canonical_path(n)));
    let mut paths = Vec::with_capacity(super::SENSITIVE_HOME_DIRS.len());
    for rel in super::SENSITIVE_HOME_DIRS {
        let p = user_home.join(rel);
        if let Some((sh, nh)) = &excluded {
            let c = super::canonical_path(&p);
            if c == *sh || c == *nh {
                continue;
            }
        }
        paths.push(p);
    }
    paths
}

pub fn seatbelt_readonly_exec(
    rules: &str,
    hidden: &[PathBuf],
    readable: &[PathBuf],
    writable: &[PathBuf],
) -> Option<String> {
    for p in hidden {
        seatbelt_quotable_path(p)?;
        let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        seatbelt_quotable_path(&real)?;
    }
    render_seatbelt(SeatbeltPolicy {
        writes: Writes::ReadOnly(writable),
        hidden,
        control: Control::Fragment(rules),
        readable,
        ..Default::default()
    })
}
pub fn seatbelt_rules(steve: &Path, node: &Path) -> Option<String> {
    render_seatbelt(SeatbeltPolicy {
        header: Header::None,
        control: Control::Homes(steve, node),
        ..Default::default()
    })
}
pub(super) fn minimal_profile() -> String {
    render_seatbelt(SeatbeltPolicy {
        header: Header::Compact,
        ..Default::default()
    })
    .expect("fixed probe policy")
}

#[derive(Default, Clone, Copy)]
enum RootAccess<'a> {
    #[default]
    ReadOnly,
    Writable,
    Places(&'a Places),
}
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoginExposure {
    #[default]
    HideOthers,
    ReadOnlyOthers,
}
#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum CliHomePolicy {
    #[default]
    Mask,
    ReadOnly,
}
#[derive(Default)]
struct BwrapPolicy<'a> {
    root: RootAccess<'a>,
    control: Option<&'a BwrapPlan>,
    readonly_runs: bool,
    hidden: &'a [PathBuf],
    cli_home_policy: CliHomePolicy,
    login: Option<&'a LoginStore>,
    login_exposure: LoginExposure,
    readable: &'a [PathBuf],
    writable: &'a [PathBuf],
    cwd: Option<&'a Path>,
    require_paths: bool,
}
fn render_bwrap(policy: BwrapPolicy<'_>, program: PathBuf, args: Vec<OsString>) -> Vec<OsString> {
    let mut a: Vec<OsString> = match policy.root {
        RootAccess::Writable => vec!["--dev-bind".into(), "/".into(), "/".into()],
        _ => vec![
            "--ro-bind".into(),
            "/".into(),
            "/".into(),
            "--dev".into(),
            "/dev".into(),
            "--proc".into(),
            "/proc".into(),
        ],
    };
    if let RootAccess::Places(places) = policy.root {
        for path in places
            .dirs
            .iter()
            .filter(|p| p.is_dir())
            .chain(places.files.iter().filter(|p| p.is_file()))
        {
            a.extend(["--bind".into(), path.into(), path.into()]);
        }
    }
    if let Some(p) = policy.control {
        for path in &p.masked {
            a.extend(["--tmpfs".into(), path.into()]);
        }
        let access = if policy.readonly_runs {
            "--ro-bind"
        } else {
            "--bind"
        };
        for path in &p.writable {
            a.extend([access.into(), path.into(), path.into()]);
        }
        for path in p.hidden_dirs.iter().filter(|p| p.is_dir()) {
            a.extend(["--tmpfs".into(), path.into()]);
        }
        for path in &p.hidden_files {
            a.extend(["--ro-bind".into(), "/dev/null".into(), path.into()]);
        }
    }
    let protected = bwrap_protect_cli(
        &mut a,
        policy.hidden,
        policy.cli_home_policy,
        policy.control,
    );
    if let Some(login) = policy.login
        && (policy.login_exposure == LoginExposure::HideOthers
            || !matches!(policy.root, RootAccess::Writable))
    {
        bwrap_login(
            &mut a,
            login,
            policy.login_exposure,
            &protected,
            policy.control,
        );
    }
    for path in policy.readable {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        a.extend(["--ro-bind".into(), path.clone().into(), path.into()]);
    }
    for path in policy.writable {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if !policy.require_paths || path.is_dir() || path.is_file() {
            a.extend(["--bind".into(), path.clone().into(), path.into()]);
        }
    }
    if let Some(cwd) = policy.cwd {
        let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        if !policy.require_paths || cwd.is_dir() {
            a.extend(["--chdir".into(), cwd.into()]);
        }
    }
    a.push("--".into());
    a.push(program.into());
    a.extend(args);
    a
}
#[allow(clippy::too_many_arguments)]
pub(super) fn bwrap_run(
    plan: &BwrapPlan,
    writes: Option<&Places>,
    cli_homes: &[PathBuf],
    cli_home_policy: CliHomePolicy,
    readable: &[PathBuf],
    writable: &[PathBuf],
    cwd: Option<&Path>,
    login: Option<&LoginStore>,
    hide_cli_creds: bool,
    program: PathBuf,
    args: Vec<OsString>,
) -> Vec<OsString> {
    render_bwrap(
        BwrapPolicy {
            root: writes
                .map(RootAccess::Places)
                .unwrap_or(RootAccess::Writable),
            control: Some(plan),
            hidden: cli_homes,
            cli_home_policy,
            readable,
            writable,
            cwd,
            login,
            login_exposure: if hide_cli_creds {
                LoginExposure::HideOthers
            } else {
                LoginExposure::ReadOnlyOthers
            },
            ..Default::default()
        },
        program,
        args,
    )
}
#[allow(clippy::too_many_arguments)]
pub(super) fn bwrap_readonly(
    plan: Option<&BwrapPlan>,
    active_homes: Option<(&Path, &Path)>,
    program: PathBuf,
    args: Vec<OsString>,
    readable: &[PathBuf],
    writable: &[PathBuf],
    cwd: Option<&Path>,
    user_home: &Path,
) -> Vec<OsString> {
    let hidden = readonly_hidden_home_paths(user_home, active_homes.filter(|_| plan.is_some()));
    render_bwrap(
        BwrapPolicy {
            control: plan,
            readonly_runs: true,
            hidden: &hidden,
            readable,
            writable,
            cwd,
            require_paths: true,
            ..Default::default()
        },
        program,
        args,
    )
}
pub(super) fn minimal_bwrap_probe() -> Vec<OsString> {
    render_bwrap(BwrapPolicy::default(), "/usr/bin/true".into(), vec![])
}

/// Sensitive home-relative directories hidden from pure-compute subprocesses (including Steve's
/// default home variants alongside `SENSITIVE_HOME_DIRS`).
const PURE_COMPUTE_EXTRA_HOME_DIRS: [&str; 2] = [".steve-dev", ".steve-node"];

fn pure_compute_hidden_home_paths(user_home: Option<&Path>) -> Vec<PathBuf> {
    let Some(home) = user_home else {
        return Vec::new();
    };
    super::SENSITIVE_HOME_DIRS
        .iter()
        .chain(PURE_COMPUTE_EXTRA_HOME_DIRS.iter())
        .map(|rel| home.join(rel))
        .collect()
}

fn pure_compute_hidden_paths(
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = pure_compute_hidden_home_paths(user_home);
    if let Some((steve_home, node_home)) = homes {
        paths.push(steve_home.to_path_buf());
        paths.push(node_home.to_path_buf());
    }
    paths
}

/// Resolves the step executable to its canonical target when it lives inside a hidden Steve or
/// sensitive user home directory so Seatbelt never needs `readlink` on a hidden symlink such as
/// `<STEVE_HOME>/current`, and rolling upgrades cannot change which binary runs.
pub(super) fn pure_compute_seatbelt_program(
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
    program: &Path,
) -> PathBuf {
    let real = super::canonical_path(program);
    let hidden = pure_compute_hidden_paths(homes, user_home);
    let mut roots = Vec::with_capacity(hidden.len() * 2);
    for h in hidden {
        let canonical = super::canonical_path(&h);
        roots.push(h);
        roots.push(canonical);
    }
    if roots
        .iter()
        .any(|r| program.starts_with(r) || real.starts_with(r))
    {
        real
    } else {
        program.to_path_buf()
    }
}

fn seatbelt_allow_executable(program: &Path) -> String {
    let real = super::canonical_path(program);
    let mut s = String::new();
    let mut seen_meta = std::collections::HashSet::new();
    let mut seen_exec = std::collections::HashSet::new();
    for cand in [program, real.as_path()] {
        let cs = cand.to_string_lossy();
        if cs.is_empty() || cs.contains(['"', '\\']) || cs.chars().any(char::is_control) {
            continue;
        }
        for parent in cand.ancestors().skip(1) {
            let ps = parent.to_string_lossy();
            if ps.is_empty() || ps.contains(['"', '\\']) || ps.chars().any(char::is_control) {
                continue;
            }
            if seen_meta.insert(ps.clone().into_owned()) {
                s.push_str(&format!("(allow file-read-metadata (literal \"{ps}\"))\n"));
            }
        }
        if seen_exec.insert(cs.clone().into_owned()) {
            s.push_str(&format!(
                "(allow file-read* file-map-executable process-exec (literal \"{cs}\"))\n"
            ));
        }
    }
    s
}

/// macOS Seatbelt profile for pure-compute subprocesses (`--workflow-step`):
/// denies all network access, denies all filesystem writes (except `/dev/null`), denies
/// `process-fork`, hides Steve's control plane (when provided) and sensitive home dirs, and
/// optionally allows reading, mapping, and executing the exact step `program` literal.
pub fn pure_compute_seatbelt_profile(
    homes: Option<(&Path, &Path)>,
    user_home: Option<&Path>,
    program: Option<&Path>,
) -> Option<String> {
    let control = match homes {
        Some((steve, node)) => Some(super::control::control_rules(steve, node)?),
        None => None,
    };
    Some(pure_compute_seatbelt_with_rules(
        homes,
        control.as_deref(),
        user_home,
        program,
    ))
}

pub(super) fn pure_compute_seatbelt_with_rules(
    homes: Option<(&Path, &Path)>,
    control_rules: Option<&str>,
    user_home: Option<&Path>,
    program: Option<&Path>,
) -> String {
    let mut s = String::from(
        "(version 1)\n(allow default)\n(deny network*)\n(deny file-write*)\n(allow file-write* (literal \"/dev/null\"))\n(deny process-fork)\n",
    );
    let hidden = pure_compute_hidden_paths(homes, user_home);
    s.push_str(&seatbelt_hide_cli(&hidden));
    if let Some(rules) = control_rules {
        s.push_str(rules);
    }
    if let Some(prog) = program {
        s.push_str(&seatbelt_allow_executable(prog));
    }
    s
}

/// Linux Bubblewrap arguments for pure-compute subprocesses (`--workflow-step`):
/// unshares network/IPC/PID/UTS namespaces, mounts `/` strictly read-only, masks Steve's control
/// plane and sensitive user home directories with empty `tmpfs`, bind-mounts only the launched step
/// executable read-only if it resides inside a masked directory, and chdirs into an empty read-only
/// temporary directory.
pub fn pure_compute_bwrap_args(
    plan: Option<&BwrapPlan>,
    user_home: Option<&Path>,
    cwd: &Path,
    program: PathBuf,
    args: Vec<OsString>,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec![
        "--unshare-net".into(),
        "--unshare-ipc".into(),
        "--unshare-pid".into(),
        "--unshare-uts".into(),
        "--die-with-parent".into(),
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
    ];
    let mut masked_roots = Vec::new();
    if let Some(p) = plan {
        for path in &p.masked {
            a.extend(["--tmpfs".into(), path.into()]);
            masked_roots.push(path.clone());
        }
        for path in p.hidden_dirs.iter().filter(|d| d.is_dir()) {
            a.extend(["--tmpfs".into(), path.into()]);
            masked_roots.push(path.clone());
        }
        for path in &p.hidden_files {
            a.extend(["--ro-bind".into(), "/dev/null".into(), path.into()]);
            masked_roots.push(path.clone());
        }
    }
    let hidden = pure_compute_hidden_home_paths(user_home);
    masked_roots.extend(bwrap_protect_cli(
        &mut a,
        &hidden,
        CliHomePolicy::Mask,
        None,
    ));
    let real_program = super::canonical_path(&program);
    let is_masked = |p: &Path| {
        let canon = super::canonical_path(p);
        masked_roots
            .iter()
            .any(|m| p.starts_with(m) || canon.starts_with(m))
    };
    let exec_program = if is_masked(&real_program) {
        a.extend([
            "--ro-bind".into(),
            real_program.clone().into(),
            real_program.clone().into(),
        ]);
        real_program
    } else if is_masked(&program) {
        real_program
    } else {
        program
    };
    let cwd_real = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    a.extend([
        "--ro-bind".into(),
        cwd_real.clone().into(),
        cwd_real.clone().into(),
        "--chdir".into(),
        cwd_real.into(),
        "--".into(),
        exec_program.into(),
    ]);
    a.extend(args);
    a
}

/// Access granted to the single validated per-probe audited shadow Git directory inside
/// `<node_home>/staging/` during host-side Git confinement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostGitShadowAccess {
    /// Read-only access for read-only host-side Git inspection (`status`, `diff`, `rev-parse`, etc.).
    ReadOnly,
    /// Read-write access restricted to the single probe shadow directory (for throwaway `GIT_INDEX_FILE`).
    ReadWrite,
}

/// Sensitive user-home paths hidden from host-side Git processes (`SENSITIVE_HOME_DIRS`,
/// `PURE_COMPUTE_EXTRA_HOME_DIRS`, and harness CLI credential homes), skipping the active
/// `steve_home` / `node_home` when a control-plane policy already protects them surgically
/// (so worktrees inside `<steve_home>/worktrees/` remain reachable while `PROTECTED` and
/// `NODE_PROTECTED` stay masked).
fn host_git_hidden_home_paths(homes: (&Path, &Path), user_home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = pure_compute_hidden_home_paths(user_home);
    if let Some(home) = user_home {
        paths.extend(super::cli_credential_paths(home));
    }
    let (steve, node) = homes;
    let sh = super::canonical_path(steve);
    let nh = super::canonical_path(node);
    paths.retain(|p| {
        let c = super::canonical_path(p);
        c != sh && c != nh
    });
    paths
}

/// Filter host-git `readable` / `writable` paths to strictly reject Steve/Node protected
/// directories, any ancestor of `steve_home` / `node_home` / protected descendants, any hidden
/// user-home directory (or its ancestors/descendants), and (when `reject_sealed` is true) any
/// `SEALED` Steve binary/build path.
fn filter_host_git_paths(
    paths: &[PathBuf],
    homes: (&Path, &Path),
    hidden: &[PathBuf],
    reject_sealed: bool,
) -> Vec<PathBuf> {
    let (steve, node) = homes;
    let hidden_canon: Vec<PathBuf> = hidden.iter().map(|h| super::canonical_path(h)).collect();
    paths
        .iter()
        .filter(|p| {
            let target = super::canonical_path(p);
            if super::overlaps_protected_path(&target, Some(steve), Some(node)) {
                return false;
            }
            if reject_sealed && super::overlaps_sealed_path(&target, Some(steve)) {
                return false;
            }
            !hidden_canon
                .iter()
                .any(|h| target == *h || target.starts_with(h) || h.starts_with(&target))
        })
        .cloned()
        .collect()
}

/// macOS Seatbelt profile for host-side read-only Git inspection of untrusted workspaces:
/// applies safe readable paths BEFORE all secret/control denials (so no ancestor can ever reopen a
/// mask), hides sensitive user-home directories and Steve/Node control planes, optionally reopens
/// ONLY the single validated probe `shadow_git_dir` inside `<node_home>/staging/` read-only, and
/// denies all filesystem writes (except `/dev/null`) and all network access last.
pub fn readonly_host_git_seatbelt_profile(
    homes: (&Path, &Path),
    user_home: Option<&Path>,
    readable: &[PathBuf],
    shadow_git_dir: Option<&Path>,
) -> Option<String> {
    let control = super::control::control_rules(homes.0, homes.1)?;
    Some(readonly_host_git_seatbelt_with_rules(
        homes,
        &control,
        user_home,
        readable,
        shadow_git_dir,
    ))
}

pub(super) fn readonly_host_git_seatbelt_with_rules(
    homes: (&Path, &Path),
    control_rules: &str,
    user_home: Option<&Path>,
    readable: &[PathBuf],
    shadow_git_dir: Option<&Path>,
) -> String {
    host_git_seatbelt_with_rules(
        homes,
        control_rules,
        user_home,
        readable,
        &[],
        shadow_git_dir,
        HostGitShadowAccess::ReadOnly,
    )
}

pub(super) fn confined_host_git_write_seatbelt_with_rules(
    homes: (&Path, &Path),
    control_rules: &str,
    user_home: Option<&Path>,
    readable: &[PathBuf],
    writable: &[PathBuf],
    shadow_git_dir: Option<&Path>,
    shadow_access: HostGitShadowAccess,
) -> String {
    host_git_seatbelt_with_rules(
        homes,
        control_rules,
        user_home,
        readable,
        writable,
        shadow_git_dir,
        shadow_access,
    )
}

fn host_git_seatbelt_with_rules(
    homes: (&Path, &Path),
    control_rules: &str,
    user_home: Option<&Path>,
    readable: &[PathBuf],
    writable: &[PathBuf],
    shadow_git_dir: Option<&Path>,
    shadow_access: HostGitShadowAccess,
) -> String {
    let hidden = host_git_hidden_home_paths(homes, user_home);
    let safe_readable = filter_host_git_paths(readable, homes, &hidden, false);
    let safe_writable = filter_host_git_paths(writable, homes, &hidden, true);
    let validated_shadow = super::validate_host_git_shadow_dir(shadow_git_dir, homes);
    let read_only = writable.is_empty() && shadow_access == HostGitShadowAccess::ReadOnly;

    let mut s = String::from("(version 1)\n(allow default)\n");
    // Open safe readable paths BEFORE secret/control denials so Seatbelt's last-rule-wins semantics
    // guarantees no ancestor path can ever reopen a masked directory.
    open_paths(&mut s, &safe_readable, &[]);
    s.push_str("(deny file-write*)\n(allow file-write* (literal \"/dev/null\"))\n");
    if !safe_writable.is_empty() {
        open_paths(&mut s, &[], &safe_writable);
    }
    s.push_str(&seatbelt_hide_cli(&hidden));
    s.push_str(control_rules);
    if let Some(shadow) = validated_shadow {
        let shadow_slice = [shadow];
        match shadow_access {
            HostGitShadowAccess::ReadOnly => open_paths(&mut s, &shadow_slice, &[]),
            HostGitShadowAccess::ReadWrite => open_paths(&mut s, &[], &shadow_slice),
        }
    }
    if read_only {
        s.push_str("(deny file-write*)\n(allow file-write* (literal \"/dev/null\"))\n");
    }
    s.push_str("(deny network*)\n");
    s
}

/// Linux Bubblewrap arguments for host-side read-only Git inspection of untrusted workspaces:
/// unshares network/IPC/PID/UTS namespaces, mounts `/` strictly read-only, binds any safe
/// `readable` paths BEFORE masks, applies the Node control-plane plan in read-only mode (masking
/// `control/`, `mirrors/`, `staging/`, `secrets/`, etc. with `tmpfs`), hides sensitive user-home
/// directories, and optionally binds ONLY the single validated `shadow_git_dir` inside
/// `<node_home>/staging/` strictly read-only.
#[allow(clippy::too_many_arguments)]
pub fn readonly_host_git_bwrap_args(
    plan: &BwrapPlan,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
    readable: &[PathBuf],
    shadow_git_dir: Option<&Path>,
    chdir: Option<&Path>,
    program: PathBuf,
    args: Vec<OsString>,
) -> Vec<OsString> {
    host_git_bwrap_args(
        plan,
        homes,
        user_home,
        readable,
        &[],
        shadow_git_dir,
        HostGitShadowAccess::ReadOnly,
        chdir,
        program,
        args,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn confined_host_git_write_bwrap_args(
    plan: &BwrapPlan,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
    readable: &[PathBuf],
    writable: &[PathBuf],
    shadow_git_dir: Option<&Path>,
    shadow_access: HostGitShadowAccess,
    chdir: Option<&Path>,
    program: PathBuf,
    args: Vec<OsString>,
) -> Vec<OsString> {
    host_git_bwrap_args(
        plan,
        homes,
        user_home,
        readable,
        writable,
        shadow_git_dir,
        shadow_access,
        chdir,
        program,
        args,
    )
}

#[allow(clippy::too_many_arguments)]
fn host_git_bwrap_args(
    plan: &BwrapPlan,
    homes: (&Path, &Path),
    user_home: Option<&Path>,
    readable: &[PathBuf],
    writable: &[PathBuf],
    shadow_git_dir: Option<&Path>,
    shadow_access: HostGitShadowAccess,
    chdir: Option<&Path>,
    program: PathBuf,
    args: Vec<OsString>,
) -> Vec<OsString> {
    let hidden = host_git_hidden_home_paths(homes, user_home);
    let safe_readable = filter_host_git_paths(readable, homes, &hidden, false);
    let safe_writable = filter_host_git_paths(writable, homes, &hidden, true);
    let validated_shadow = super::validate_host_git_shadow_dir(shadow_git_dir, homes);

    let mut a: Vec<OsString> = vec![
        "--unshare-net".into(),
        "--unshare-ipc".into(),
        "--unshare-pid".into(),
        "--unshare-uts".into(),
        "--die-with-parent".into(),
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
    ];
    // Bind safe readable/writable paths AFTER `plan.writable` read-only mounts when they live inside
    // `plan.masked` or `plan.writable` (e.g. a sibling `node_home/worktrees/<item>`), while keeping
    // arbitrary external paths BEFORE masks and strictly BEFORE `hidden_dirs` / `hidden_files` /
    // `bwrap_protect_cli` (matching Seatbelt last-rule-wins order).
    let mut run_dir_readable = Vec::new();
    for path in safe_readable {
        let real = super::canonical_path(&path);
        if !(real.is_dir() || real.is_file()) {
            continue;
        }
        if plan.masked.iter().any(|m| real.starts_with(m)) {
            if plan.writable.iter().any(|w| real.starts_with(w)) {
                run_dir_readable.push(real);
            }
        } else if plan.writable.iter().any(|w| real.starts_with(w)) {
            run_dir_readable.push(real);
        } else {
            a.extend(["--ro-bind".into(), real.clone().into(), real.into()]);
        }
    }
    let mut run_dir_writable = Vec::new();
    for path in safe_writable {
        let real = super::canonical_path(&path);
        if !(real.is_dir() || real.is_file()) {
            continue;
        }
        if plan.masked.iter().any(|m| real.starts_with(m)) {
            if plan.writable.iter().any(|w| real.starts_with(w)) {
                run_dir_writable.push(real);
            }
        } else if plan.writable.iter().any(|w| real.starts_with(w)) {
            run_dir_writable.push(real);
        } else {
            a.extend(["--bind".into(), real.clone().into(), real.into()]);
        }
    }
    for path in &plan.masked {
        a.extend(["--tmpfs".into(), path.into()]);
    }
    for path in &plan.writable {
        a.extend(["--ro-bind".into(), path.into(), path.into()]);
    }
    // Safe readable/writable paths under run directories (e.g. `<steve_home>/worktrees/<item>`)
    // must be mounted after `plan.writable` (`--ro-bind`) and strictly BEFORE `hidden_dirs` /
    // `hidden_files` / `bwrap_protect_cli`, keeping arbitrary non-run subtrees under `steve_home`
    // tmpfs-masked.
    for real in run_dir_readable {
        a.extend(["--ro-bind".into(), real.clone().into(), real.into()]);
    }
    for real in run_dir_writable {
        a.extend(["--bind".into(), real.clone().into(), real.into()]);
    }
    for path in plan.hidden_dirs.iter().filter(|d| d.is_dir()) {
        a.extend(["--tmpfs".into(), path.into()]);
    }
    for path in &plan.hidden_files {
        a.extend(["--ro-bind".into(), "/dev/null".into(), path.into()]);
    }
    let _ = bwrap_protect_cli(&mut a, &hidden, CliHomePolicy::Mask, Some(plan));
    if let Some(shadow) = validated_shadow {
        let flag = match shadow_access {
            HostGitShadowAccess::ReadOnly => "--ro-bind",
            HostGitShadowAccess::ReadWrite => "--bind",
        };
        a.extend([flag.into(), shadow.clone().into(), shadow.into()]);
    }
    if let Some(cwd) = chdir {
        let cwd_real = super::canonical_path(cwd);
        if cwd_real.is_dir() {
            a.extend(["--chdir".into(), cwd_real.into()]);
        }
    }
    a.push("--".into());
    a.push(program.into());
    a.extend(args);
    a
}
/// Seatbelt: those names in the store, and whatever is under them (a lock directory), readable
/// and writable after everything that hides the directory; the way to it may be looked at.
pub(super) fn seatbelt_login(l: &LoginStore) -> String {
    let mut s = String::new();
    let names: Vec<String> = l
        .names
        .iter()
        .map(|n| match n.strip_suffix('*') {
            Some(prefix) => format!("{}[^/]*", regex_escape(prefix)),
            None => regex_escape(n),
        })
        .collect();
    if names.is_empty() {
        return s;
    }
    let real = std::fs::canonicalize(&l.dir).unwrap_or_else(|_| l.dir.clone());
    let mut seen = std::collections::HashSet::new();
    for d in [&l.dir, &real] {
        let ds = d.to_string_lossy().into_owned();
        if ds.contains(['"', '\\']) || ds.chars().any(char::is_control) || !seen.insert(ds.clone())
        {
            continue;
        }
        for p in d.ancestors() {
            let p = p.to_string_lossy();
            if !p.is_empty() && !p.contains(['"', '\\']) {
                s.push_str(&format!("(allow file-read-metadata (literal \"{p}\"))\n"));
            }
        }
        s.push_str(&format!(
            "(allow file-read* file-write* (regex #\"^{}/({})(/.*)?$\"))\n",
            regex_escape(&ds),
            names.join("|")
        ));
    }
    s
}

/// Returns true if `path` equals, lies inside, or is an ancestor of any control-plane path in
/// `control` (`steve_home`, `node_home`, and their protected/hidden entries). Both sides are
/// canonicalized paths (see [`crate::control::bwrap_plan`]).
fn overlaps_control(path: &Path, control: Option<&BwrapPlan>) -> bool {
    let Some(p) = control else {
        return false;
    };
    p.masked
        .iter()
        .chain(p.writable.iter())
        .chain(p.hidden_dirs.iter())
        .chain(p.hidden_files.iter())
        .any(|c| path == c || path.starts_with(c) || c.starts_with(path))
}

/// Bubblewrap: opens the Node's sign-in store to a confined session.
///
/// For `SubdirsOnly` (such as Kimi Code's `credentials` and `oauth`), only the declared
/// subdirectories are bound read-write; under `HideOthers`, the store root is masked with an
/// empty `tmpfs` (if not already masked by `bwrap_hide_cli`) so siblings cannot be read, whereas
/// under `ReadOnlyOthers`, the store root is bound read-only before opening those subdirectories.
///
/// For `DirectoryEntries` (such as Codex, Pi, and Claude Code):
/// - Under `HideOthers` (non-owner sessions), the store directory is bound read-write so locks and
///   temporary rename siblings can be created, while every other entry inside it is masked.
/// - Under `ReadOnlyOthers` (owner sessions), the store directory is never bound read-write
///   (binding the parent directory writable would let the session create missing sibling configs
///   or unlink/replace symlinked siblings); it stays bound read-only (`--ro-bind`).
///
/// Any store directory or resolved subdirectory overlapping the control plane (`steve_home` /
/// `node_home` in `control`) is skipped so login mounts can never undo control-plane masking.
pub(super) fn bwrap_login(
    a: &mut Vec<OsString>,
    l: &LoginStore,
    exposure: LoginExposure,
    masked: &[PathBuf],
    control: Option<&BwrapPlan>,
) {
    let Ok(dir) = std::fs::canonicalize(&l.dir) else {
        return;
    };
    if !dir.is_dir() || l.names.is_empty() || overlaps_control(&dir, control) {
        return;
    }
    if l.scope == LoginStoreScope::SubdirsOnly {
        match exposure {
            LoginExposure::HideOthers => {
                if !masked.iter().any(|m| dir == *m || dir.starts_with(m)) {
                    a.extend(["--tmpfs".into(), dir.clone().into()]);
                }
            }
            LoginExposure::ReadOnlyOthers => {
                if !masked.contains(&dir) {
                    a.extend(["--ro-bind".into(), dir.clone().into(), dir.clone().into()]);
                }
            }
        }
        for name in &l.names {
            if name.contains(['*', '/']) {
                continue;
            }
            let sub = dir.join(name);
            let Ok(real) = std::fs::canonicalize(&sub) else {
                continue;
            };
            if !real.is_dir() || overlaps_control(&sub, control) || overlaps_control(&real, control)
            {
                continue;
            }
            let mount_dst = match exposure {
                LoginExposure::HideOthers => sub,
                LoginExposure::ReadOnlyOthers => real.clone(),
            };
            a.extend(["--bind".into(), real.into(), mount_dst.into()]);
        }
        return;
    }

    if exposure == LoginExposure::ReadOnlyOthers {
        if !masked.contains(&dir) {
            a.extend(["--ro-bind".into(), dir.clone().into(), dir.into()]);
        }
        return;
    }

    a.extend(["--bind".into(), dir.clone().into(), dir.clone().into()]);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut seen_real = std::collections::HashSet::new();
    for e in entries {
        if l.admits(&e.file_name().to_string_lossy()) {
            continue;
        }
        // what a link in it leads to is hidden only when it is in the directory too
        let Ok(real) = std::fs::canonicalize(e.path()) else {
            continue;
        };
        if !real.starts_with(&dir) {
            continue;
        }
        if let Ok(rel) = real.strip_prefix(&dir)
            && let Some(first) = rel.components().next()
            && l.admits(&first.as_os_str().to_string_lossy())
        {
            continue;
        }
        if !seen_real.insert(real.clone()) {
            continue;
        }
        let is_dir = real.is_dir();
        if !is_dir && !real.is_file() {
            continue;
        }
        if is_dir {
            a.extend(["--tmpfs".into(), real.into()]);
        } else {
            a.extend(["--ro-bind".into(), "/dev/null".into(), real.into()]);
        }
    }
}

pub(super) fn seatbelt_hide_cli(paths: &[PathBuf]) -> String {
    let mut s = String::new();
    let mut seen = std::collections::HashSet::new();
    for p in paths {
        let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        for cand in [p, &real] {
            let cs = cand.to_string_lossy();
            if cs.contains(['"', '\\']) || cs.chars().any(char::is_control) {
                continue;
            }
            if seen.insert(cs.clone().into_owned()) {
                s.push_str(&format!(
                    "(deny file-read* file-write* (literal \"{cs}\") (subpath \"{cs}\"))\n"
                ));
            }
        }
    }
    s
}

pub(super) fn bwrap_protect_cli(
    a: &mut Vec<OsString>,
    paths: &[PathBuf],
    mode: CliHomePolicy,
    control: Option<&BwrapPlan>,
) -> Vec<PathBuf> {
    let mut protected = Vec::new();
    for p in paths {
        let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        if mode == CliHomePolicy::ReadOnly
            && (overlaps_control(&real, control) || protected.contains(&real))
        {
            continue;
        }
        if real.is_dir() {
            match mode {
                CliHomePolicy::Mask => a.extend(["--tmpfs".into(), real.clone().into()]),
                CliHomePolicy::ReadOnly => {
                    a.extend(["--ro-bind".into(), real.clone().into(), real.clone().into()])
                }
            }
            protected.push(real);
        } else if real.is_file() {
            match mode {
                CliHomePolicy::Mask => {
                    a.extend(["--ro-bind".into(), "/dev/null".into(), real.clone().into()])
                }
                CliHomePolicy::ReadOnly => {
                    a.extend(["--ro-bind".into(), real.clone().into(), real.clone().into()])
                }
            }
            protected.push(real);
        }
    }
    protected
}

/// Seatbelt rules for [`Places`]: no write anywhere, then each place again (both as named and
/// resolved, `/tmp` being `/private/tmp`). Rules that come after (Steve's own denials, a run's
/// own openings) still apply over these.
pub(super) fn seatbelt_writes(places: &Places) -> String {
    let mut s = String::from(
        "(deny file-write*)\n(allow file-write* (literal \"/dev/null\") (subpath \"/dev\"))\n",
    );
    let mut seen = std::collections::HashSet::new();
    for (p, kind) in places
        .dirs
        .iter()
        .map(|d| (d, "subpath"))
        .chain(places.files.iter().map(|f| (f, "file")))
    {
        let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        for p in [p.clone(), real] {
            let p = p.to_string_lossy().into_owned();
            if p.contains(['"', '\\']) || !seen.insert((p.clone(), kind)) {
                continue;
            }
            if kind == "subpath" {
                s.push_str(&format!("(allow file-write* (subpath \"{p}\"))\n"));
            } else {
                // the file, and the temporary siblings it is written through
                s.push_str(&format!(
                    "(allow file-write* (regex #\"^{}\"))\n",
                    regex_escape(&p)
                ));
            }
        }
    }
    s
}

pub(super) fn regex_escape(s: &str) -> String {
    s.chars()
        .flat_map(|c| {
            let special = ".^$*+?()[]{}|\\/".contains(c);
            special
                .then_some('\\')
                .into_iter()
                .chain(std::iter::once(c))
        })
        .collect()
}
