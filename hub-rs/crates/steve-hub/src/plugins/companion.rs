//! Bundled companion upstream daemon contract helpers: state representation, short AF_UNIX
//! runtime socket layout, dynamic ephemeral HTTP endpoints (never persisted across restarts),
//! readiness probe derivation, member status sanitization, and companion telemetry hooks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::index::{CompanionHealth, CompanionScope};
use super::run::{self, ReadinessProbe, Status};

/// Reserved system-vault field label storing the Hub-generated internal bearer token shared
/// between a companion daemon (`/dev/fd/4`) and its plugin instances (`/dev/fd/5`).
pub(crate) const VAULT_COMPANION_TOKEN_KEY: &str = "__companion_token";
/// Prefix for system-vault credential items holding companion daemon secrets.
pub(crate) const DAEMON_VAULT_TITLE_PREFIX: &str = "plugin-daemon:";
/// Purpose recorded in the Vault secret-use log when starting a companion daemon.
pub(crate) const COMPANION_START_SECRET_PURPOSE: &str = "plugin.companion.start";
/// Purpose recorded in the Vault secret-use log when injecting the companion token into a plugin.
pub(crate) const PLUGIN_COMPANION_SECRET_PURPOSE: &str = "plugin.companion.connect";
/// How long a companion daemon gets to pass its readiness probe on start or reconfigure.
/// Matches `READY_WITHIN` / `UPGRADE_READY_WITHIN` (20 s): gives compiled companions ample margin
/// on slower disks to read `/dev/fd/3..4` secret pipes and bind their local listener, while still
/// bounding synchronous owner-initiated HTTP configure/connect calls well inside client timeouts.
pub(crate) const COMPANION_READY_WITHIN: Duration = Duration::from_secs(20);
/// State file persisted inside each companion daemon directory (`daemon.json`).
pub(crate) const COMPANION_STATE_FILE: &str = "daemon.json";

fn is_false(v: &bool) -> bool {
    !*v
}

/// Persisted non-secret metadata for one Hub-managed companion daemon (`daemon.json`).
/// Secret settings (`Field.secret == true`) and [`VAULT_COMPANION_TOKEN_KEY`] live only in the
/// system Vault referenced by `secret_item`. Ephemeral HTTP ports are NEVER persisted here — they
/// are allocated fresh at each process launch so restarts never probe or send tokens to a port
/// claimed by another local service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionState {
    pub id: String,
    pub store: String,
    pub plugin: String,
    pub companion: String,
    pub scope: CompanionScope,
    pub ws: String,
    pub me: String,
    /// Socket path when using `UnixSocket`; empty for `Http` (port is allocated dynamically).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub listen: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
    /// Non-secret settings only (`Field.secret == false`).
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// System Vault item holding `VAULT_COMPANION_TOKEN_KEY` and secret settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_item: Option<String>,
    /// Whether this companion's private `data/` directory is included in unified backups
    /// (propagated from [`super::index::CompanionSpec::backup_data`]; defaults to `false`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub backup_data: bool,
    pub created: u64,
}

/// Active runtime endpoint for a running companion daemon (in memory only for ephemeral HTTP ports).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RuntimeEndpoint {
    #[cfg(unix)]
    UnixSocket(PathBuf),
    Http {
        port: u16,
        path: String,
    },
}

impl RuntimeEndpoint {
    pub(crate) fn listen_string(&self) -> String {
        match self {
            #[cfg(unix)]
            Self::UnixSocket(p) => p.display().to_string(),
            Self::Http { port, .. } => format!("127.0.0.1:{port}"),
        }
    }

    pub(crate) fn endpoint_url(&self) -> String {
        match self {
            #[cfg(unix)]
            Self::UnixSocket(p) => format!("unix://{}", p.display()),
            Self::Http { port, .. } => format!("http://127.0.0.1:{port}"),
        }
    }

    pub(crate) fn readiness_probe(&self) -> ReadinessProbe {
        match self {
            #[cfg(unix)]
            Self::UnixSocket(p) => ReadinessProbe::UnixSocket(p.clone()),
            Self::Http { port, path } => ReadinessProbe::Http {
                port: *port,
                path: path.clone(),
            },
        }
    }
}

pub(crate) fn shared_runner_id(store: &str, plugin: &str) -> String {
    format!("daemon:{store}:{plugin}")
}

pub(crate) fn instance_runner_id(instance_id: &str) -> String {
    format!("daemon:inst:{instance_id}")
}

pub(crate) const fn scope_code(scope: CompanionScope) -> &'static str {
    match scope {
        CompanionScope::Shared => "shared",
        CompanionScope::PerInstance => "per_instance",
    }
}

/// Exact platform `AF_UNIX` `sun_path` usable byte ceiling (excluding NUL terminator: 103 bytes
/// on macOS, 107 bytes on Linux).
#[cfg(unix)]
pub(crate) fn max_unix_socket_bytes() -> usize {
    // SAFETY: zero-initialized `sockaddr_un` is valid; only reading `sun_path` array length.
    let sample: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    sample.sun_path.len().saturating_sub(1)
}

#[cfg(unix)]
fn short_hex(input: &str, hex_chars: usize) -> String {
    let digest = hex::encode(Sha256::digest(input.as_bytes()));
    digest[..hex_chars.min(digest.len())].to_owned()
}

/// Returns the ordered list of allowed private directories that may host companion Unix sockets
/// for `steve_home`:
/// 1. `<steve_home>/run` (primary);
/// 2. `$XDG_RUNTIME_DIR/stv` (user-private runtime dir on Linux when set and absolute);
/// 3. `<std::env::temp_dir()>/stv-<euid>` (user-private `$TMPDIR` on macOS when within `sun_path`);
/// 4. `/tmp/stv-<euid>` (last-resort short fallback).
#[cfg(unix)]
fn allowed_socket_dirs(steve_home: &Path) -> Vec<PathBuf> {
    // SAFETY: `geteuid` has no side effects.
    let euid = unsafe { libc::geteuid() };
    let mut dirs = vec![steve_home.join("run")];
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            dirs.push(p.join("stv"));
        }
    }
    let tmp_dir = std::env::temp_dir().join(format!("stv-{euid}"));
    if !dirs.contains(&tmp_dir) {
        dirs.push(tmp_dir);
    }
    let short_tmp = PathBuf::from(format!("/tmp/stv-{euid}"));
    if !dirs.contains(&short_tmp) {
        dirs.push(short_tmp);
    }
    dirs
}

#[cfg(unix)]
fn is_allowed_socket_path(steve_home: &Path, path: &Path) -> bool {
    use std::path::Component;
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    allowed_socket_dirs(steve_home)
        .iter()
        .any(|dir| dir == parent)
}

#[cfg(unix)]
fn allocate_prefixed_unix_socket_path(
    steve_home: &Path,
    prefix: char,
    hash_input: &str,
) -> std::io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let limit = max_unix_socket_bytes();
    let key_hash = short_hex(hash_input, 12);
    let home_hash = short_hex(&steve_home.to_string_lossy(), 6);
    let primary_dir = steve_home.join("run");

    let mut last_err: Option<std::io::Error> = None;
    for dir in allowed_socket_dirs(steve_home) {
        let file = if dir == primary_dir {
            format!("{prefix}-{key_hash}.sock")
        } else {
            format!("{prefix}-{home_hash}-{key_hash}.sock")
        };
        let candidate = dir.join(file);
        if candidate.as_os_str().as_bytes().len() > limit {
            continue;
        }
        match run::ensure_private_dir(&dir) {
            Ok(()) => return Ok(candidate),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("no unix socket directory fits platform AF_UNIX limit ({limit} bytes)"),
        )
    }))
}

/// Derives and prepares a short, `0700`-protected Unix socket path guaranteed to fit within the
/// platform's `AF_UNIX` `sun_path` ceiling (103 usable bytes on macOS).
///
/// Prefers `<steve_home>/run/c-<12hex>.sock`. If `<steve_home>` itself is too deep to fit under
/// `sun_path`, falls back in order to user-private `$XDG_RUNTIME_DIR/stv`, `<TMPDIR>/stv-<euid>`,
/// and finally `/tmp/stv-<euid>`, creating and verifying each directory via TOCTOU-free
/// `O_DIRECTORY | O_NOFOLLOW` + `fstat` + `fchmod(0o700)`.
#[cfg(unix)]
pub(crate) fn allocate_unix_socket_path(
    steve_home: &Path,
    runner_id: &str,
    socket_name: &str,
) -> std::io::Result<PathBuf> {
    allocate_prefixed_unix_socket_path(steve_home, 'c', &format!("{runner_id}\0{socket_name}"))
}

/// Derives and prepares a short, `0700`-protected Unix socket path for a `channel.v2` provider
/// plugin instance (`<steve_home>/run/p-<12hex>.sock`, with short user-private fallback).
#[cfg(unix)]
pub(crate) fn allocate_plugin_socket_path(
    steve_home: &Path,
    instance_id: &str,
) -> std::io::Result<PathBuf> {
    allocate_prefixed_unix_socket_path(steve_home, 'p', instance_id)
}

/// Validates a persisted plugin instance socket path, ensures its `0700` parent directory exists,
/// and unlinks any stale leftover owned socket file before launching the plugin process.
#[cfg(unix)]
pub(crate) fn prepare_plugin_socket(
    steve_home: &Path,
    instance_id: &str,
    persisted_socket: &str,
) -> std::io::Result<PathBuf> {
    let persisted = Path::new(persisted_socket);
    let path = if !persisted_socket.is_empty()
        && persisted_socket.len() <= max_unix_socket_bytes()
        && is_allowed_socket_path(steve_home, persisted)
        && persisted
            .parent()
            .is_some_and(|p| run::ensure_private_dir(p).is_ok())
    {
        persisted.to_path_buf()
    } else {
        allocate_plugin_socket_path(steve_home, instance_id)?
    };
    unlink_stale_socket(&path);
    Ok(path)
}

/// Removes a stale socket file at `path` only if it is a real Unix socket owned by the current
/// effective user (never following symlinks or deleting regular files/directories).
#[cfg(unix)]
pub(crate) fn unlink_stale_socket(path: &Path) {
    crate::admin::unlink_owned_socket(path);
}

/// Computes the non-ephemeral listen fields persisted in `daemon.json`:
/// - `UnixSocket`: allocates a short `0700`-parent socket path guaranteed `<= sun_path` limit;
/// - `Http`: leaves `listen` empty (`""`) and `socket = None` so ephemeral ports are NEVER
///   persisted across Hub restarts.
pub(crate) fn allocate_persisted_listen(
    steve_home: &Path,
    runner_id: &str,
    health: &CompanionHealth,
) -> std::io::Result<(String, Option<String>)> {
    match health {
        CompanionHealth::UnixSocket { socket } => {
            #[cfg(unix)]
            {
                let path = allocate_unix_socket_path(steve_home, runner_id, socket)?;
                Ok((path.display().to_string(), Some(socket.clone())))
            }
            #[cfg(not(unix))]
            {
                let _ = (steve_home, runner_id, socket);
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "unix_socket companion health requires Unix",
                ))
            }
        }
        CompanionHealth::Http { .. } => Ok((String::new(), None)),
    }
}

/// Allocates a fresh live [`RuntimeEndpoint`] right before spawning a companion daemon:
/// - `UnixSocket`: validates persisted path stays within allowed runtime socket dirs, ensures
///   parent `0700` dir, unlinks any stale leftover owned socket file, returns path;
/// - `Http`: allocates a fresh ephemeral `127.0.0.1:<free_port>` every time (never reusing a stale
///   persisted port).
pub(crate) fn prepare_runtime_endpoint(
    steve_home: &Path,
    state: &CompanionState,
    health: &CompanionHealth,
) -> std::io::Result<RuntimeEndpoint> {
    match health {
        CompanionHealth::UnixSocket { socket } => {
            #[cfg(unix)]
            {
                let persisted = Path::new(&state.listen);
                let path = if !state.listen.is_empty()
                    && state.listen.len() <= max_unix_socket_bytes()
                    && is_allowed_socket_path(steve_home, persisted)
                    && persisted
                        .parent()
                        .is_some_and(|p| run::ensure_private_dir(p).is_ok())
                {
                    persisted.to_path_buf()
                } else {
                    allocate_unix_socket_path(steve_home, &state.id, socket)?
                };
                unlink_stale_socket(&path);
                Ok(RuntimeEndpoint::UnixSocket(path))
            }
            #[cfg(not(unix))]
            {
                let _ = (steve_home, state, socket);
                Err(std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "unix_socket companion health requires Unix",
                ))
            }
        }
        CompanionHealth::Http { path } => {
            let port = run::free_port()?;
            Ok(RuntimeEndpoint::Http {
                port,
                path: path.clone(),
            })
        }
    }
}

/// Serializes a shared companion's [`Status`] for `GET /api/plugins`, stripping internal error
/// text and PID for non-owner members so private paths, Vault errors, or upstream diagnostics
/// never leak across privilege boundaries.
pub(crate) fn status_json(status: &Status, include_internal_details: bool) -> Value {
    if include_internal_details {
        return json!(status);
    }
    match status {
        Status::Starting => json!({ "state": "starting" }),
        Status::Running { .. } => json!({ "state": "running" }),
        Status::Waiting { .. } => json!({ "state": "waiting" }),
        Status::Stopped => json!({ "state": "stopped" }),
    }
}

pub(crate) fn record_lifecycle_metric(
    plugin: &str,
    companion: &str,
    op: &'static str,
    result: &'static str,
) {
    metrics::counter!(
        "steve_plugin_companion_lifecycle_total",
        "plugin" => plugin.to_owned(),
        "companion" => companion.to_owned(),
        "op" => op,
        "result" => result
    )
    .increment(1);
}

pub(crate) fn record_health_seconds(plugin: &str, companion: &str, elapsed: Duration) {
    metrics::histogram!(
        "steve_plugin_companion_health_seconds",
        "plugin" => plugin.to_owned(),
        "companion" => companion.to_owned()
    )
    .record(elapsed.as_secs_f64());
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn short_unix_socket_path_stays_under_platform_sun_path_even_for_deep_homes() {
        let deep = tempfile::tempdir().unwrap();
        let nested = deep
            .path()
            .join("very-long-user-home-directory-name-exceeding-macos-limits")
            .join("nested-steve-home-directory")
            .join("dot-steve");
        std::fs::create_dir_all(&nested).unwrap();
        let sock = allocate_unix_socket_path(
            &nested,
            "daemon:inst:0123456789abcdef0123456789abcdef",
            "example-gateway-companion.sock",
        )
        .unwrap();
        assert!(
            sock.as_os_str().as_bytes().len() <= max_unix_socket_bytes(),
            "socket path {} ({}B) exceeded limit {}B",
            sock.display(),
            sock.as_os_str().as_bytes().len(),
            max_unix_socket_bytes()
        );
        let parent_mode = std::fs::metadata(sock.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, 0o700, "socket parent dir must be 0700");
        // Verify we can actually bind a real AF_UNIX listener at this path!
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        unlink_stale_socket(&sock);
        assert!(!sock.exists());
    }

    #[test]
    fn status_json_strips_error_and_pid_for_non_owners() {
        let waiting = Status::Waiting {
            error: "internal companion diagnostic detail".into(),
        };
        let member_val = status_json(&waiting, false);
        assert_eq!(member_val, json!({ "state": "waiting" }));
        assert!(member_val.get("error").is_none());

        let owner_val = status_json(&waiting, true);
        assert_eq!(owner_val["state"], "waiting");
        assert!(
            owner_val["error"]
                .as_str()
                .unwrap()
                .contains("internal companion diagnostic")
        );
    }

    #[test]
    fn http_companion_never_persists_ephemeral_port_and_allocates_fresh_at_runtime() {
        let tmp = tempfile::tempdir().unwrap();
        let health = CompanionHealth::Http {
            path: "/healthz".into(),
        };
        let (listen, socket) =
            allocate_persisted_listen(tmp.path(), "daemon:lib:p", &health).unwrap();
        assert!(listen.is_empty());
        assert!(socket.is_none());
        let state = CompanionState {
            id: "daemon:lib:p".into(),
            store: "lib".into(),
            plugin: "p".into(),
            companion: "gw".into(),
            scope: CompanionScope::Shared,
            ws: "w".into(),
            me: "u".into(),
            listen,
            socket,
            config: BTreeMap::new(),
            secret_item: Some("sec_1".into()),
            backup_data: false,
            created: 1,
        };
        let serialized = serde_json::to_string(&state).unwrap();
        assert!(
            !serialized.contains("127.0.0.1") && !serialized.contains("port"),
            "ephemeral HTTP port must not be serialized to daemon.json: {serialized}"
        );
        let ep = prepare_runtime_endpoint(tmp.path(), &state, &health).unwrap();
        match ep {
            RuntimeEndpoint::Http { port, path } => {
                assert!(port > 0);
                assert_eq!(path, "/healthz");
            }
            _ => panic!("expected Http runtime endpoint"),
        }
    }

    #[test]
    fn ensure_private_dir_refuses_symlinks_and_unlink_refuses_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("real_target");
        std::fs::create_dir(&target_dir).unwrap();
        let link_dir = tmp.path().join("symlink_dir");
        std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();
        let err = run::ensure_private_dir(&link_dir)
            .expect_err("ensure_private_dir must refuse symlinked directories");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        let reg_file = tmp.path().join("important.txt");
        std::fs::write(&reg_file, b"keep-me").unwrap();
        unlink_stale_socket(&reg_file);
        assert!(
            reg_file.exists(),
            "unlink_stale_socket must never delete regular files"
        );

        let sock_path = tmp.path().join("real.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        let link_sock = tmp.path().join("link.sock");
        std::os::unix::fs::symlink(&sock_path, &link_sock).unwrap();
        unlink_stale_socket(&link_sock);
        assert!(
            link_sock.symlink_metadata().is_ok() && sock_path.exists(),
            "unlink_stale_socket must never follow or remove symlinks"
        );
        unlink_stale_socket(&sock_path);
        assert!(!sock_path.exists());
    }

    #[test]
    fn prepare_runtime_endpoint_rejects_out_of_tree_persisted_listen_path() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("steve");
        std::fs::create_dir_all(&home).unwrap();
        let outside_dir = tmp.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("victim.sock");
        let _victim = std::os::unix::net::UnixListener::bind(&outside_file).unwrap();

        let state = CompanionState {
            id: "daemon:lib:p".into(),
            store: "lib".into(),
            plugin: "p".into(),
            companion: "gw".into(),
            scope: CompanionScope::Shared,
            ws: "w".into(),
            me: "u".into(),
            listen: outside_file.display().to_string(),
            socket: Some("gw.sock".into()),
            config: BTreeMap::new(),
            secret_item: Some("sec_1".into()),
            backup_data: false,
            created: 1,
        };
        let health = CompanionHealth::UnixSocket {
            socket: "gw.sock".into(),
        };
        let ep = prepare_runtime_endpoint(&home, &state, &health).unwrap();
        let RuntimeEndpoint::UnixSocket(actual) = ep else {
            panic!("expected UnixSocket endpoint");
        };
        assert_ne!(
            actual, outside_file,
            "out-of-tree persisted listen path must be ignored and reallocated"
        );
        assert!(
            outside_file.exists(),
            "out-of-tree socket must never be unlinked"
        );
        assert!(is_allowed_socket_path(&home, &actual));
    }
}
