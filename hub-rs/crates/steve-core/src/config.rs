//! The configuration the domain layer reads. Built by the Hub from its own configuration, or
//! directly in tests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The default of [`CoreConfig::takeover_same_refusals`]: the second refusal for the same reason is
/// the user's (decided by the user on 2026-11-17).
pub const TAKEOVER_SAME_REFUSALS: u32 = 2;
/// Default consecutive provider/execution failures on the same surface before switching fallback.
pub const PROVIDER_ERROR_HANDOFF_THRESHOLD: u32 = 2;
/// Hard bound for read-only worktree/branch/disk inspect RPCs to the colocated Node.
/// Metadata walks finish in milliseconds–seconds; 15 s tolerates large trees without stalling
/// callers when the Node link wedges.
pub const HOUSEKEEPING_INSPECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Hard bound for destructive worktree/cache reclaim RPCs to the colocated Node.
/// Deleting large build caches can take several seconds; 30 s bounds worst-case dead-link stalls.
pub const HOUSEKEEPING_RECLAIM_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard bound for read-only Node git fact gatherings (`git_before`, `git_gather`).
/// These issue local git reads (no fetch), so 15 s fails closed quickly on a wedged Node link
/// instead of holding delivery/publish/decision handlers for 3 minutes.
pub const GIT_GATHER_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct CoreConfig {
    /// `STEVE_HOME`
    pub home: PathBuf,
    /// `STEVE_HOME/data` (database, attachments)
    pub data_dir: PathBuf,
    /// `STEVE_HOME/worktrees`
    pub worktrees: PathBuf,
    /// `STEVE_HOME/scratch`
    pub scratch: PathBuf,
    /// `STEVE_PORT`, for the MCP URL handed to adapters (always 127.0.0.1).
    pub port: u16,
    /// `STEVE_MODELS_FAST`, tried in order.
    pub models_fast: Vec<String>,
    /// `STEVE_MODELS_SMART`, tried in order.
    pub models_smart: Vec<String>,
    /// `STEVE_MODELS_RESEARCH`, tried in order by inline research.
    pub models_research: Vec<String>,
    /// `STEVE_MODELS_CHECK`: the disclosure check's default; empty = the fast list.
    pub models_check: Vec<String>,
    /// Model for bots that don't pick one, per harness (`STEVE_DEFAULT_MODEL_CLAUDE`).
    pub default_models: HashMap<String, String>,
    /// `STEVE_REPO`: Steve's own repository (seed project, router hint).
    pub steve_repo: PathBuf,
    /// `STEVE_MAINTAINER_WORKFLOW=1`: allow maintainer release-cutting (`ops/cut-release.py`).
    /// Ordinary installations never enable this and receive `CoreError::MaintainerWorkflowRequired`.
    pub maintainer_workflow: bool,
    /// `STEVE_DEBUG_ROUTE`: log the router's raw output.
    pub debug_route: bool,
    /// Delay before resuming interrupted turns after boot (3 s: after the listener is up).
    pub resume_delay: Duration,
    /// `STEVE_NO_RESUME=1`: never run agents at boot (no automatic resume, no flushing of held prompts).
    /// Always set when a Hub opens a copy of the production database.
    pub no_resume: bool,
    /// How many times in a row Steve continues an agent that stopped without delivering or asking
    /// before the user hears of it (`takeover`); anything the user does on the item starts over.
    pub takeover_continues: u32,
    /// How many refusals of `steve_deliver` in a row for the same reason hand the item to the user
    /// instead of another continue (`takeover`); 0: never.
    pub takeover_same_refusals: u32,
    /// Consecutive execution errors on one surface before auto-handoff to a Bot fallback (`0`: disabled).
    pub provider_error_handoff_threshold: u32,
    /// `STEVE_GH`: the GitHub CLI that follows Release builds.
    pub gh: PathBuf,
    /// The version this Hub runs (`dev` when unknown): what an item whose goal asks for its result to
    /// run here is checked against ([`crate::proof`]).
    pub version: String,
    /// The commit this Hub was built from, when the build says.
    pub commit: Option<String>,
    /// Disk thresholds for the worktrees' volume (`workspace`).
    pub disk: crate::workspace::DiskPolicy,
    /// Timeout for Node `disk_inspect` / `inspect_branch` RPCs.
    pub housekeeping_inspect_timeout: Duration,
    /// Timeout for Node `disk_reclaim` RPCs.
    pub housekeeping_reclaim_timeout: Duration,
    /// Timeout for read-only Node git fact gatherings (`git_before` / `git_gather`).
    pub git_gather_timeout: Duration,
    /// Hard wall-clock deadline enforced by the Node when executing a project release step.
    pub release_timeout: Duration,
}

/// The GitHub CLI: `STEVE_GH`, else the first of the usual places that exists, else `gh` on `PATH`.
pub fn gh_cli() -> PathBuf {
    if let Ok(g) = std::env::var("STEVE_GH")
        && !g.is_empty()
    {
        return g.into();
    }
    ["/opt/homebrew/bin/gh", "/usr/local/bin/gh", "/usr/bin/gh"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.exists())
        .unwrap_or_else(|| "gh".into())
}

fn list(s: &str) -> Vec<String> {
    s.split(',')
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

impl CoreConfig {
    /// Rooted at `home` (tests): no repo, port 8440, and model lists as fixtures (an installation names
    /// none by default, see the Hub's configuration).
    pub fn for_home(home: &Path) -> CoreConfig {
        CoreConfig {
            home: home.to_path_buf(),
            data_dir: home.join("data"),
            worktrees: home.join("worktrees"),
            scratch: home.join("scratch"),
            port: 8440,
            models_fast: list("claude-haiku-5-5,claude-sonnet-5-5"),
            models_smart: list("claude-sonnet-5-5,claude-opus-5-5"),
            models_research: list("claude-sonnet-5-5,claude-opus-5-5"),
            models_check: vec![],
            default_models: HashMap::from([(
                steve_harness_spec::DEFAULT_ADAPTER.0.to_string(),
                "claude-opus-5-5".to_string(),
            )]),
            steve_repo: home.join("no-repo"),
            maintainer_workflow: false,
            debug_route: false,
            resume_delay: Duration::from_secs(3),
            no_resume: false,
            takeover_continues: 2,
            takeover_same_refusals: TAKEOVER_SAME_REFUSALS,
            provider_error_handoff_threshold: PROVIDER_ERROR_HANDOFF_THRESHOLD,
            gh: gh_cli(),
            version: "dev".into(),
            commit: None,
            disk: Default::default(),
            housekeeping_inspect_timeout: HOUSEKEEPING_INSPECT_TIMEOUT,
            housekeeping_reclaim_timeout: HOUSEKEEPING_RECLAIM_TIMEOUT,
            git_gather_timeout: GIT_GATHER_TIMEOUT,
            release_timeout: crate::release::RELEASE_EXEC_TIMEOUT,
        }
    }

    pub fn releases_last(&self) -> PathBuf {
        self.home.join("releases/last.json")
    }
}

/// Whether `dir` is a checkout of Steve's own repository (its Hub's manifest is where Steve keeps it).
pub fn is_steve_checkout(dir: &Path) -> bool {
    !dir.as_os_str().is_empty() && dir.join("hub-rs/crates/steve-hub/Cargo.toml").is_file()
}

/// The checkout of Steve's own repository the running program was built in (a source installation,
/// or a development run); `None` for a released bundle. What `STEVE_REPO` means when it is not set:
/// derived from the installation, never a directory assumed on someone's machine.
pub fn steve_checkout_of_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    exe.ancestors()
        .find(|d| is_steve_checkout(d))
        .map(Path::to_path_buf)
}

/// Whether project directory `path` is Steve's own repository: the configured one (`repo`), or, when
/// none is known, any checkout of it.
pub fn is_steve_project(path: &str, repo: &Path) -> bool {
    let canon = |s: &Path| std::fs::canonicalize(s).unwrap_or_else(|_| s.to_path_buf());
    let p = Path::new(path);
    if repo.as_os_str().is_empty() {
        is_steve_checkout(p)
    } else {
        p == repo || canon(p) == canon(repo)
    }
}

#[cfg(test)]
mod steve_repo_tests {
    use super::*;

    #[test]
    fn a_steve_project_is_the_configured_repository_or_any_checkout_of_it() {
        let d = tempfile::tempdir().unwrap();
        let checkout = d.path().join("steve");
        std::fs::create_dir_all(checkout.join("hub-rs/crates/steve-hub")).unwrap();
        std::fs::write(checkout.join("hub-rs/crates/steve-hub/Cargo.toml"), "").unwrap();
        let other = d.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        let path = |p: &Path| p.to_string_lossy().to_string();
        // nothing configured: any checkout of Steve, nothing else
        assert!(is_steve_project(&path(&checkout), Path::new("")));
        assert!(!is_steve_project(&path(&other), Path::new("")));
        assert!(!is_steve_project("", Path::new("")));
        // configured: that one only
        assert!(is_steve_project(&path(&other), &other));
        assert!(!is_steve_project(&path(&checkout), &other));
    }
}
