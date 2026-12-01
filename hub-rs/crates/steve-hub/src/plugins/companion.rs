//! Bundled companion upstream daemon contract helpers: state representation, endpoint & health
//! probe derivation, runner id formatting, and companion telemetry hooks.
//!
//! All filesystem access stays in [`super`] and [`super::run`] so host-filesystem boundaries
//! remain centralized.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

use super::index::{CompanionHealth, CompanionScope};
use super::run::{self, ReadinessProbe};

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
pub(crate) const COMPANION_READY_WITHIN: Duration = Duration::from_secs(20);
/// State file persisted inside each companion daemon directory (`daemon.json`).
pub(crate) const COMPANION_STATE_FILE: &str = "daemon.json";

/// Persisted non-secret metadata for one Hub-managed companion daemon (`daemon.json`).
/// Secret settings (`Field.secret == true`) and [`VAULT_COMPANION_TOKEN_KEY`] live only in the
/// system Vault referenced by `secret_item`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanionState {
    pub id: String,
    pub store: String,
    pub plugin: String,
    pub companion: String,
    pub scope: CompanionScope,
    pub ws: String,
    pub me: String,
    /// Value passed to `STEVE_COMPANION_LISTEN` (socket path or `127.0.0.1:<port>`).
    pub listen: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<String>,
    /// Non-secret settings only (`Field.secret == false`).
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// System Vault item holding `VAULT_COMPANION_TOKEN_KEY` and secret settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_item: Option<String>,
    pub created: u64,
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

/// Endpoint string passed to dependent plugin instances via `STEVE_PLUGIN_COMPANION_ENDPOINT`.
pub(crate) fn endpoint(state: &CompanionState) -> String {
    if state.socket.is_some() {
        format!("unix://{}", state.listen)
    } else {
        format!("http://{}", state.listen)
    }
}

/// Allocates (or reuses) the listen target matching `health` inside `dir`.
pub(crate) fn allocate_listen(
    dir: &Path,
    health: &CompanionHealth,
    existing: Option<&CompanionState>,
) -> std::io::Result<(String, Option<u16>, Option<String>)> {
    match health {
        CompanionHealth::UnixSocket { socket } => {
            let listen = dir.join(socket).display().to_string();
            Ok((listen, None, Some(socket.clone())))
        }
        CompanionHealth::Http { .. } => {
            let port = match existing.and_then(|s| s.port) {
                Some(p) => p,
                None => run::free_port()?,
            };
            Ok((format!("127.0.0.1:{port}"), Some(port), None))
        }
    }
}

/// Builds the [`ReadinessProbe`] matching `state` and the installed version's `health` declaration.
pub(crate) fn readiness_probe(
    state: &CompanionState,
    health: &CompanionHealth,
) -> Result<ReadinessProbe> {
    match health {
        CompanionHealth::UnixSocket { .. } => {
            #[cfg(unix)]
            {
                Ok(ReadinessProbe::UnixSocket(std::path::PathBuf::from(
                    &state.listen,
                )))
            }
            #[cfg(not(unix))]
            {
                let _ = state;
                Err(anyhow!("unix_socket companion health requires Unix"))
            }
        }
        CompanionHealth::Http { path } => {
            let port = state
                .port
                .ok_or_else(|| anyhow!("http companion {} has no allocated port", state.id))?;
            Ok(ReadinessProbe::Http {
                port,
                path: path.clone(),
            })
        }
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
