//! Colocated local Node runner (`steve-node --local-node`): runs the Hub's own Node in a separate
//! process, linking over loopback and surviving Hub restarts/upgrades.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use steve_node::{LocalNode, NodeConfig, PolicyCeiling, Root, Storage};
use steve_node_api::{
    Capacity, HarnessPreflight, LOCAL_SERVICE_LINK_FILE, LOCAL_SERVICE_PID_FILE, LocalServiceLink,
    LocalServicePid, NodeId,
};
use steve_node_wire::Identity;

use crate::config::{Home, Pairing, canonicalize_path};

const NODE_ID: &str = "local";
const KEY: &str = "service-identity.key";
const ROOTS: &str = "host-roots.json";
const INSTALLATION_CHECK: Duration = Duration::from_secs(1);
/// Concurrent command/push slots on the colocated Node.
const LOCAL_EXEC_CAPACITY: u32 = 16;

fn is_no_resume() -> bool {
    std::env::var("STEVE_NO_RESUME").ok().is_some_and(|v| {
        let s = v.trim();
        s == "1" || s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("yes")
    })
}

fn steve_home_from_env() -> Result<PathBuf> {
    if let Ok(h) = std::env::var("STEVE_HOME")
        && !h.is_empty()
    {
        return Ok(canonicalize_path(Path::new(&h)));
    }
    let home = std::env::var("HOME").context("HOME is not set")?;
    let p = Path::new(&home).join(".steve");
    Ok(canonicalize_path(&p))
}

fn data_dir_from_env(steve_home: &Path) -> PathBuf {
    if let Ok(d) = std::env::var("STEVE_DATA_DIR")
        && !d.trim().is_empty()
    {
        return canonicalize_path(Path::new(&d));
    }
    canonicalize_path(&steve_home.join("data"))
}

#[derive(Clone, Debug)]
struct WatchedPath {
    path: PathBuf,
    #[cfg(unix)]
    identity: Option<(u64, u64)>,
}

impl WatchedPath {
    fn capture(path: PathBuf) -> Self {
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&path).ok().map(|m| (m.dev(), m.ino()))
        };
        Self {
            path,
            #[cfg(unix)]
            identity,
        }
    }

    fn intact(&self) -> bool {
        match std::fs::metadata(&self.path) {
            Ok(meta) => {
                #[cfg(unix)]
                if let Some(id) = self.identity {
                    use std::os::unix::fs::MetadataExt;
                    return (meta.dev(), meta.ino()) == id;
                }
                let _ = meta;
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => false,
            Err(_) => true,
        }
    }
}

fn path_missing(path: &Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}

fn retired(home: &WatchedPath, node: &LocalNode, executable: &Path) -> bool {
    if !home.intact() {
        tracing::info!(path = %home.path.display(), "the local Node's home is gone or replaced");
        return true;
    }
    if !node.home_intact() {
        tracing::info!("the local Node's lock file is gone or replaced");
        return true;
    }
    if path_missing(executable) {
        tracing::info!(path = %executable.display(), "the local Node's executable is gone");
        return true;
    }
    false
}

async fn wait_for_retirement(home: WatchedPath, node: LocalNode, executable: &Path) {
    let mut tick = tokio::time::interval(INSTALLATION_CHECK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if retired(&home, &node, executable) {
            return;
        }
    }
}

fn read_pid(home: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(home.join(LOCAL_SERVICE_PID_FILE)).unwrap_or_default();
    LocalServicePid::parse(&text).map(|p| p.pid)
}

fn discovery_config(
    steve_home: &Path,
    acp: &steve_acp::AcpConfig,
) -> steve_node::history::DiscoveryConfig {
    let path_env = std::env::var_os("PATH");
    steve_node::history::DiscoveryConfig {
        homes: steve_node::history::Homes {
            user_home: acp.user_home.clone(),
            steve_home: steve_home.to_path_buf(),
            state_dirs: acp.discovery_state_dirs(),
        },
        binaries: steve_node::history::Binaries {
            bins: acp.discovery_binaries(|k| std::env::var_os(k), path_env.as_deref()),
        },
    }
}

/// Timeout for active ACP `initialize` + scratch `session/new` probe during `harness-probe --verify`.
const HARNESS_VERIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// Timeout for `<cli> --version` during `harness-probe --verify`.
const CLI_VERSION_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// Per-stream output cap for `<cli> --version` (64 KiB leaves ample room for version banners).
const CLI_VERSION_PROBE_MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Inspect installed managed/npm component `package.json` versions against declared `minimum`
/// requirements without spawning any subprocesses.
fn static_incompatible_components(
    acp: &steve_acp::AcpConfig,
) -> Vec<steve_node_api::IncompatibleHarness> {
    let mut out = Vec::new();
    let mut ids: Vec<&String> = acp.adapters.keys().collect();
    ids.sort();
    for id in ids {
        if acp.declared.contains_key(id) {
            continue;
        }
        let Some(root) = acp.component_root(id) else {
            continue;
        };
        for c in steve_harness_spec::components(id) {
            let Some(min) = c.minimum else { continue };
            let path = acp.component_command(id, c);
            let matching_root = path.as_ref().is_some_and(|p| {
                c.id == "adapter"
                    || *p == root.join(c.entry)
                    || p.canonicalize()
                        .is_ok_and(|real| real.starts_with(root.join(c.package)))
            });
            if !matching_root {
                continue;
            }
            let installed = std::fs::read(root.join(c.package).join("package.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|v| v["version"].as_str().map(String::from));
            if steve_node_api::requirement_met(installed.as_deref(), Some(min)) == Some(false) {
                out.push(steve_node_api::IncompatibleHarness {
                    harness: id.clone(),
                    component: c.id.to_string(),
                    installed,
                    minimum: min.to_string(),
                });
            }
        }
    }
    out
}

async fn probe_cli_version(acp: &steve_acp::AcpConfig, id: &str) -> Option<String> {
    let comp = steve_acp::adapters::update_components(acp, id)
        .into_iter()
        .find(|c| c.is_cli)?;
    let path = comp.command?;
    if !path.is_file() {
        return None;
    }
    let mut cmd = if steve_acp::is_node_script(&path) && !steve_acp::is_executable_file(&path) {
        let mut c = std::process::Command::new(&acp.node);
        c.arg(&path);
        c
    } else {
        std::process::Command::new(&path)
    };
    cmd.arg("--version");
    let out = steve_runtime::process::run_bounded_async(
        cmd,
        path.to_string_lossy().into_owned(),
        steve_runtime::process::BoundedOptions {
            max_output_bytes: CLI_VERSION_PROBE_MAX_OUTPUT_BYTES,
            ..steve_runtime::process::BoundedOptions::capture(
                "harness_cli_version_probe",
                CLI_VERSION_PROBE_TIMEOUT,
            )
        },
    )
    .await
    .ok()?;
    if !out.status.success() {
        return None;
    }
    steve_node_api::parse_version_in_text(&String::from_utf8_lossy(&out.stdout))
}

async fn verify_one_harness(
    acp: &steve_acp::AcpConfig,
    id: &str,
    static_incompat: &[steve_node_api::IncompatibleHarness],
    probe_dir: &Path,
) -> (
    steve_node_api::VerifiedHarness,
    Option<steve_node_api::IncompatibleHarness>,
) {
    if let Some(incompat) = static_incompat.iter().find(|i| id == i.harness) {
        let cli_version = if incompat.component == "cli" {
            incompat.installed.clone()
        } else {
            probe_cli_version(acp, id).await
        };
        let adapter_version = (incompat.component == "adapter")
            .then(|| incompat.installed.clone())
            .flatten();
        return (
            steve_node_api::VerifiedHarness {
                harness: id.to_string(),
                status: steve_node_api::HarnessVerifyStatus::VersionTooOld,
                cli_version,
                adapter_version,
                minimum_version: Some(incompat.minimum.clone()),
                error: Some(format!(
                    "{} {} is below minimum {}",
                    incompat.component,
                    incompat.installed.as_deref().unwrap_or("unknown"),
                    incompat.minimum
                )),
            },
            None,
        );
    }
    let (cli_version, probed) = tokio::join!(
        probe_cli_version(acp, id),
        steve_acp::adapters::probe(acp, id, probe_dir, HARNESS_VERIFY_TIMEOUT),
    );
    match probed.status {
        steve_acp::adapters::ProbeStatus::AdapterMissing => (
            steve_node_api::VerifiedHarness {
                harness: id.to_string(),
                status: steve_node_api::HarnessVerifyStatus::AdapterMissing,
                cli_version,
                adapter_version: probed.version,
                minimum_version: None,
                error: probed.error,
            },
            None,
        ),
        steve_acp::adapters::ProbeStatus::InitializeFailed => (
            steve_node_api::VerifiedHarness {
                harness: id.to_string(),
                status: steve_node_api::HarnessVerifyStatus::InitializeFailed,
                cli_version,
                adapter_version: probed.version,
                minimum_version: None,
                error: probed.error,
            },
            None,
        ),
        steve_acp::adapters::ProbeStatus::Ready => {
            if probed.session_auth_required {
                return (
                    steve_node_api::VerifiedHarness {
                        harness: id.to_string(),
                        status: steve_node_api::HarnessVerifyStatus::AuthRequired,
                        cli_version,
                        adapter_version: probed.version,
                        minimum_version: None,
                        error: probed.session_error,
                    },
                    None,
                );
            }
            if let Some(min) = probed.minimum_cli_version {
                let incompat = steve_node_api::IncompatibleHarness {
                    harness: id.to_string(),
                    component: "cli".to_string(),
                    installed: cli_version.clone(),
                    minimum: min.clone(),
                };
                return (
                    steve_node_api::VerifiedHarness {
                        harness: id.to_string(),
                        status: steve_node_api::HarnessVerifyStatus::VersionTooOld,
                        cli_version,
                        adapter_version: probed.version,
                        minimum_version: Some(min),
                        error: probed.session_error,
                    },
                    Some(incompat),
                );
            }
            if probed.session.is_none() && probed.session_error.is_some() {
                return (
                    steve_node_api::VerifiedHarness {
                        harness: id.to_string(),
                        status: steve_node_api::HarnessVerifyStatus::SessionFailed,
                        cli_version,
                        adapter_version: probed.version,
                        minimum_version: None,
                        error: probed.session_error,
                    },
                    None,
                );
            }
            (
                steve_node_api::VerifiedHarness {
                    harness: id.to_string(),
                    status: steve_node_api::HarnessVerifyStatus::Ready,
                    cli_version,
                    adapter_version: probed.version,
                    minimum_version: None,
                    error: None,
                },
                None,
            )
        }
    }
}

/// Offline + optional active scratch-session harness preflight run by `steve-node harness-probe`
/// (invoked by `steve-hub --check-config` and upgrade preflight), delegating all harness rules
/// to `steve-acp`.
pub async fn probe_harnesses_with_verify(
    var: impl Fn(&str) -> Option<String>,
    verify: &[String],
) -> HarnessPreflight {
    let user_home = var("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let steve_home = var("STEVE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".steve"));
    let steve_home = std::path::absolute(&steve_home).unwrap_or(steve_home);
    let manifest_path = var("STEVE_HARNESS_MANIFEST")
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| steve_home.join("harness.json"));
    let mut out = steve_acp::probe_harnesses(&steve_home, &manifest_path, &var);
    let path_str = var("PATH").unwrap_or_default();
    let acp = Home(steve_home.clone())
        .acp_from_vars(
            |k| var(k).filter(|v| !v.is_empty()).map(PathBuf::from),
            Some(std::ffi::OsStr::new(&path_str)),
            user_home,
            || None,
        )
        .ok();
    if let Some(ref acp) = acp {
        out.incompatible_harnesses = static_incompatible_components(acp);
        if !verify.is_empty() {
            let isolated_dir = tempfile::Builder::new()
                .prefix("steve-harness-probe-")
                .tempdir()
                .ok();
            let probe_dir = isolated_dir
                .as_ref()
                .map(|d| d.path().to_path_buf())
                .unwrap_or_else(std::env::temp_dir);
            for id in verify {
                if out.missing_adapters.iter().any(|m| id == &m.harness) {
                    out.verified_harnesses
                        .push(steve_node_api::VerifiedHarness {
                            harness: id.clone(),
                            status: steve_node_api::HarnessVerifyStatus::AdapterMissing,
                            cli_version: None,
                            adapter_version: None,
                            minimum_version: None,
                            error: Some("adapter command is missing".into()),
                        });
                    continue;
                }
                let (verified, extra_incompat) =
                    verify_one_harness(acp, id, &out.incompatible_harnesses, &probe_dir).await;
                if let Some(incompat) = extra_incompat
                    && !out.incompatible_harnesses.iter().any(|i| {
                        i.harness.as_str().eq(&incompat.harness)
                            && i.component == incompat.component
                    })
                {
                    out.incompatible_harnesses.push(incompat);
                }
                out.verified_harnesses.push(verified);
            }
        }
    }
    out
}

/// Synchronous wrapper for offline/in-process callers (`steve-hub` unit tests and non-async checks).
pub fn probe_harnesses_sync(
    var: impl Fn(&str) -> Option<String>,
    verify: &[String],
) -> HarnessPreflight {
    if verify.is_empty() {
        let user_home = var("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let steve_home = var("STEVE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| user_home.join(".steve"));
        let steve_home = std::path::absolute(&steve_home).unwrap_or(steve_home);
        let manifest_path = var("STEVE_HARNESS_MANIFEST")
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| steve_home.join("harness.json"));
        let mut out = steve_acp::probe_harnesses(&steve_home, &manifest_path, &var);
        let path_str = var("PATH").unwrap_or_default();
        if let Ok(acp) = Home(steve_home).acp_from_vars(
            |k| var(k).filter(|v| !v.is_empty()).map(PathBuf::from),
            Some(std::ffi::OsStr::new(&path_str)),
            user_home,
            || None,
        ) {
            out.incompatible_harnesses = static_incompatible_components(&acp);
        }
        return out;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| handle.block_on(probe_harnesses_with_verify(var, verify)))
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread tokio runtime for harness probe")
            .block_on(probe_harnesses_with_verify(var, verify))
    }
}

/// Offline harness/adapter preflight run by `steve-node harness-probe` (invoked by
/// `steve-hub --check-config` and boot warnings), delegating all harness rules to `steve-acp`.
pub fn probe_harnesses(var: impl Fn(&str) -> Option<String>) -> HarnessPreflight {
    probe_harnesses_sync(var, &[])
}

/// Run the Hub's colocated local Node until stopped by signal or installation retirement.
pub async fn run() -> Result<()> {
    ensure!(
        !is_no_resume(),
        "--local-node is disabled on STEVE_NO_RESUME copies"
    );
    let steve_home = steve_home_from_env()?;
    let executable = std::env::current_exe().context("the local Node's executable")?;
    let executable = executable.canonicalize().unwrap_or(executable);
    if path_missing(&steve_home) || path_missing(&executable) {
        tracing::info!("the local Node's installation is gone");
        return Ok(());
    }
    let watched_home = WatchedPath::capture(steve_home.clone());
    let data_dir = data_dir_from_env(&steve_home);
    let node_home = data_dir.join("node");
    let link: LocalServiceLink = serde_json::from_slice(
        &std::fs::read(node_home.join(LOCAL_SERVICE_LINK_FILE))
            .context("the Hub has not set up its local Node yet")?,
    )
    .context("invalid local Node service link")?;
    let id = Identity::load(&node_home.join(KEY)).context("the local Node's key")?;
    let roots_file = node_home.join(ROOTS);
    let roots: Vec<Root> = std::fs::read(&roots_file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let acp = Home(steve_home.clone()).acp()?;
    let version = acp.version.clone();
    let discovery = discovery_config(&steve_home, &acp);
    let worktree_floor = link.disk_floor;
    let node_id = NodeId::new(NODE_ID).expect("constant node id");
    let node = LocalNode::open(NodeConfig {
        ceiling: PolicyCeiling::unlimited(),
        node: node_id,
        home: node_home.clone(),
        acp,
        roots,
        capacity: Capacity {
            sessions: Capacity::SESSIONS_DEFAULT,
            jobs: steve_node::LOCAL_JOB_CAPACITY,
            execs: LOCAL_EXEC_CAPACITY,
        },
        storage: Storage {
            worktree_floor,
            ..Storage::default()
        },
    })
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    node.follow_roots_file(roots_file);
    node.enable_host_ops();
    node.enable_research_in(steve_home.join("scratch").join("research"));
    node.enable_capability_sandbox();
    node.set_discovery(discovery);
    let pairing = Pairing {
        hub_url: link.hub_url,
        node_id: NODE_ID.into(),
        hub_id: link.hub_id,
        pin: None,
        loopback: true,
        hub_key: link.hub_key,
        name: NODE_ID.into(),
    };
    tracing::info!(
        "the local Node, in a process of its own, links to {}",
        pairing.hub_url
    );
    let commit = option_env!("STEVE_BUILD_VERSION")
        .zip(option_env!("STEVE_BUILD_COMMIT"))
        .map(|(_, c)| c.trim())
        .filter(|c| !c.is_empty())
        .map(str::to_owned);
    let pid_record = LocalServicePid {
        pid: std::process::id(),
        version: Some(version),
        commit,
    };
    std::fs::write(node_home.join(LOCAL_SERVICE_PID_FILE), pid_record.format())?;
    let retirement_node = node.clone();
    let r = crate::dial::serve_until_stopped(
        node,
        Some(&node_home),
        &pairing,
        &id,
        &steve_node_wire::tls::Trust::LoopbackPlaintext,
        wait_for_retirement(watched_home, retirement_node, &executable),
    )
    .await;
    if read_pid(&node_home) == Some(std::process::id()) {
        let _ = std::fs::remove_file(node_home.join(LOCAL_SERVICE_PID_FILE));
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_node(steve_home: &Path, node_home: &Path) -> LocalNode {
        LocalNode::open(NodeConfig {
            ceiling: PolicyCeiling::unlimited(),
            node: NodeId::new(NODE_ID).unwrap(),
            home: node_home.to_path_buf(),
            acp: steve_acp::AcpConfig {
                adapters: Default::default(),
                declared: Default::default(),
                node: PathBuf::from("/usr/bin/false"),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: steve_home.to_path_buf(),
                codex_home: steve_home.join("codex"),
                user_home: steve_home.to_path_buf(),
                version: "0.14.0".into(),
            },
            roots: vec![],
            capacity: Capacity {
                sessions: 1,
                jobs: 0,
                execs: 0,
            },
            storage: Storage::default(),
        })
        .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retired_detects_missing_and_recreated_home_lock_and_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let steve_home = tmp.path().join("steve");
        let node_home = steve_home.join("data/node");
        std::fs::create_dir_all(&node_home).unwrap();
        let exe = tmp.path().join("steve-node");
        std::fs::write(&exe, b"bin").unwrap();

        let watched = WatchedPath::capture(steve_home.clone());
        let node = test_node(&steve_home, &node_home);
        assert!(!retired(&watched, &node, &exe));

        // 1. Renaming STEVE_HOME and recreating an empty directory at the old path must retire.
        let moved_home = tmp.path().join("retired-steve");
        std::fs::rename(&steve_home, &moved_home).unwrap();
        assert!(retired(&watched, &node, &exe));
        std::fs::create_dir_all(&steve_home).unwrap();
        assert!(retired(&watched, &node, &exe));

        // Restore original STEVE_HOME inode and verify retirement clears again.
        std::fs::remove_dir_all(&steve_home).unwrap();
        std::fs::rename(&moved_home, &steve_home).unwrap();
        assert!(!retired(&watched, &node, &exe));

        // 2. Replacing node.lock triggers retirement via node.home_intact().
        let moved_lock = node_home.join("node.lock.moved");
        std::fs::rename(node_home.join("node.lock"), &moved_lock).unwrap();
        assert!(retired(&watched, &node, &exe));
        std::fs::write(node_home.join("node.lock"), "").unwrap();
        assert!(retired(&watched, &node, &exe));

        // Restore original lock inode and verify executable removal triggers retirement.
        std::fs::rename(&moved_lock, node_home.join("node.lock")).unwrap();
        assert!(!retired(&watched, &node, &exe));
        std::fs::remove_file(&exe).unwrap();
        assert!(retired(&watched, &node, &exe));

        node.shutdown().await;
    }
}
