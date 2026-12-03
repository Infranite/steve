//! `steve-hub --check-config`: the checks a real start makes on its environment before it opens the
//! database: the configuration (listen addresses and the `STEVE_ALLOW_ANY_HOST` rule included), the
//! local Node mode, the vault's key store, and that every `STEVE_HOST` is an address of this
//! machine. It neither opens the database nor binds the Hub's port (an address is tried on an
//! ephemeral port), so it can run while the old version still serves.
//!
//! ops/local-release.py (and with it the one-click runner) and the upgrade supervisor run a
//! candidate's binary with it, in the environment the candidate would start with, before they drain
//! anything: a `steve.env` the new Hub would refuse stops the deploy while the old version serves.

use std::sync::Arc;

use serde::Serialize;

use crate::config::Config;

/// Typed harness, Node.js, and tailcat availability summary for `--check-config` and upgrade preflight.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct HarnessCheck {
    pub missing_adapters: Vec<String>,
    pub missing_node: bool,
    pub missing_tailcat: bool,
    pub resolved_adapters: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub verify_enforced: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incompatible_harnesses: Vec<steve_node_api::IncompatibleHarness>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_harnesses: Vec<steve_node_api::VerifiedHarness>,
}

/// What `--check-config` prints (one JSON line); `ok` is false when any error was found.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Report {
    pub ok: bool,
    /// Each names the variable and what to set instead.
    pub errors: Vec<String>,
    /// `http://host:port` for every listen host, when the configuration parsed.
    pub listen: Vec<String>,
    /// Non-blocking setup or migration work, and unavailable optional confinement.
    pub warnings: Vec<String>,
    /// Typed adapter/Node.js availability under the caller's `PATH`.
    pub harnesses: HarnessCheck,
}

/// Environment flag enabling active scratch-session verification of configured core/router
/// harnesses during `--check-config` (set by upgrade preflight so version/session incompatibilities
/// block an upgrade before the serving Hub is drained).
pub const VERIFY_HARNESSES_ENV: &str = "STEVE_CHECK_VERIFY_HARNESSES";

/// Every environment check of a real start, on `get` (the process environment in production).
pub fn check(get: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Report {
    let vars: crate::wire::Vars = Arc::new(get);
    let mut errors = Vec::new();
    let cfg = match Config::from_vars(|k| vars(k)) {
        Ok(cfg) => cfg,
        Err(e) => {
            return Report {
                ok: false,
                errors: vec![e.to_string()],
                listen: Vec::new(),
                warnings: Vec::new(),
                harnesses: HarnessCheck::default(),
            };
        }
    };
    for d in [
        &cfg.data_dir,
        &cfg.worktrees,
        &cfg.scratch,
        &cfg.home.join("updates"),
    ] {
        if let Err(e) = creatable(d) {
            errors.push(format!("STEVE_HOME: {e}"));
        }
    }
    if let Some(crate::metrics::Listen::Unix(path)) = &cfg.metrics {
        let parent = path.parent().expect("absolute socket path");
        if !parent.is_dir() {
            errors.push("STEVE_METRICS_LISTEN: unix socket parent directory must exist".into());
        } else if let Err(e) = creatable(parent) {
            errors.push(format!("STEVE_METRICS_LISTEN: {e}"));
        }
    }
    let verify_core = vars(VERIFY_HARNESSES_ENV).as_deref() == Some("1");
    let mut warnings = Vec::new();
    let mut harnesses = HarnessCheck::default();
    match crate::wire::node_mode(&vars, cfg.diagnostic()) {
        Err(e) => errors.push(e.to_string()),
        Ok(None) => {}
        // the local Node's runs in the OS sandbox (never a reason not to start)
        Ok(_) => {
            let (node_errors, node_warnings, checked) = local_node_checks(&cfg, &vars, verify_core);
            errors.extend(node_errors);
            warnings.extend(node_warnings);
            harnesses = checked;
            if let Err(why) = steve_confine::confinement(
                &cfg.home,
                &cfg.data_dir.join("node"),
                vars("STEVE_CONFINE"),
            ) {
                warnings.push(steve_i18n::t!("hub.check.unconfined", why = why));
            }
        }
    }
    check_tailcat(&cfg, &vars, &mut warnings, &mut harnesses);
    if let Err(e) = crate::nodes::Ingress::from_vars(|k| vars(k)) {
        errors.push(e);
    }
    if let Err(e) = steve_modules::vault::keystore::from_env(&cfg.home, |k| vars(k)) {
        errors.push(format!("vault key store (STEVE_VAULT_KEYSTORE): {e}"));
    }
    if let Err(e) = steve_auth::AuthConfig::from_vars(|k| vars(k)) {
        errors.push(format!(
            "auth config (STEVE_OIDC_CLIENT_SECRET_FILE / STEVE_OIDC_*): {e}"
        ));
    }
    if let Err(e) = steve_mail::MailConfig::from_env(|k| vars(k)) {
        errors.push(format!("mail config: {e}"));
    }
    if let Err(e) = crate::health_watch::HealthWatchConfig::from_vars(|k| vars(k), cfg.disk) {
        errors.push(format!("health watch config: {e}"));
    }
    for h in &cfg.listen.hosts {
        if let Err(e) = std::net::TcpListener::bind((h.as_str(), 0)) {
            errors.push(format!(
                "STEVE_HOST: cannot listen on {h} ({e}); it must be an address of this machine"
            ));
        }
    }
    Report {
        ok: errors.is_empty(),
        errors,
        listen: cfg.listen.urls().split(", ").map(str::to_string).collect(),
        warnings,
        harnesses,
    }
}

/// Setup guidance shared by preflight and a normal boot. No harness is spawned and no login
/// contents are inspected: the operator, not Steve, authenticates each principal's harness.
pub(crate) fn local_node_warnings(cfg: &Config, vars: &crate::wire::Vars) -> Vec<String> {
    local_node_checks(cfg, vars, false).1
}

fn is_executable_file(p: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

fn program_available(program: &str, path: &str) -> bool {
    let p = std::path::Path::new(program);
    if p.components().count() > 1 {
        is_executable_file(p)
    } else {
        std::env::split_paths(path)
            .map(|d| d.join(p))
            .any(|candidate| is_executable_file(&candidate))
    }
}

fn check_tailcat(
    cfg: &Config,
    vars: &crate::wire::Vars,
    warnings: &mut Vec<String>,
    harnesses: &mut HarnessCheck,
) {
    let explicit = vars("STEVE_TAILCAT").filter(|v| !v.trim().is_empty());
    let configured = explicit.is_some() || cfg.home.join("tailcat/hub.private.json").is_file();
    if !configured {
        return;
    }
    let program = explicit.as_deref().unwrap_or("tailcat");
    let path = vars("PATH").unwrap_or_default();
    if !program_available(program, &path) {
        harnesses.missing_tailcat = true;
        warnings.push(steve_i18n::t!(
            "hub.check.tailcat_missing",
            tailcat = program
        ));
    }
}

/// Timeout for invoking the sibling `steve-node harness-probe` binary during offline preflight.
const HARNESS_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Extended timeout when `steve-node harness-probe --verify` runs scratch `session/new` probes.
const HARNESS_VERIFY_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
/// Per-stream output cap for `steve-node harness-probe` (a compact JSON preflight summary; 1 MiB
/// bounds unexpected output without truncating valid reports).
const HARNESS_PROBE_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

fn sibling_steve_node() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.with_file_name("steve-node");
    if is_executable_file(&candidate) {
        return Some(candidate);
    }
    // Under `cargo test`, unit-test binaries live in `target/<profile>/deps/`; check parent dir too.
    if let Some(parent) = exe.parent().and_then(std::path::Path::parent) {
        let sibling = parent.join("steve-node");
        if is_executable_file(&sibling) {
            return Some(sibling);
        }
    }
    None
}

/// Core/router harnesses configured in the database (read-only), always including the primary
/// built-in harness whenever no active main bot is configured (matching `Models::steve()`).
fn core_harnesses_to_verify(cfg: &Config) -> Vec<String> {
    let default = steve_harness_spec::DEFAULT_ADAPTER.0;
    let configured =
        steve_store::db::inspect_core_harnesses(&cfg.db_path(), default).unwrap_or_default();
    if configured.is_empty() {
        vec![default.to_string()]
    } else {
        configured
    }
}

/// Invokes a `steve-node` binary with `harness-probe`, preserving the ambient service environment
/// (proxy, TLS CA bundle, XDG, keychain/auth vars) while applying explicit `vars` overrides for
/// Steve and harness resolution keys.
fn run_harness_probe_command(
    bin: &std::path::Path,
    cfg: &Config,
    vars: &crate::wire::Vars,
    verify: &[String],
) -> Result<steve_node_api::HarnessPreflight, String> {
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("harness-probe")
        .env("STEVE_HOME", &cfg.home)
        .env("STEVE_HARNESS_MANIFEST", &cfg.harness_manifest);
    for id in verify {
        cmd.arg("--verify").arg(id);
    }
    let apply_override = |cmd: &mut std::process::Command, key: &str| match vars(key) {
        Some(v) => {
            cmd.env(key, v);
        }
        None => {
            cmd.env_remove(key);
        }
    };
    for key in ["HOME", "PATH", "STEVE_NODE"] {
        apply_override(&mut cmd, key);
    }
    for (_, env_var) in steve_harness_spec::builtin_command_vars() {
        apply_override(&mut cmd, env_var);
    }
    for b in steve_harness_spec::builtins() {
        if let Some(exec_env) = b.properties.executable_env.as_deref() {
            apply_override(&mut cmd, exec_env);
        }
        if let Some(state) = &b.properties.state {
            apply_override(&mut cmd, &state.env);
        }
    }
    let timeout = if verify.is_empty() {
        HARNESS_PROBE_TIMEOUT
    } else {
        HARNESS_VERIFY_PROBE_TIMEOUT
    };
    let out = steve_runtime::process::run_bounded(
        &mut cmd,
        "steve-node harness-probe",
        steve_runtime::process::BoundedOptions {
            max_output_bytes: HARNESS_PROBE_MAX_OUTPUT_BYTES,
            ..steve_runtime::process::BoundedOptions::capture("harness_probe", timeout)
        },
    )
    .map_err(|e| format!("steve-node harness-probe failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("steve-node harness-probe exited with {}", out.status)
        } else {
            format!(
                "steve-node harness-probe exited with {}: {detail}",
                out.status
            )
        });
    }
    serde_json::from_slice::<steve_node_api::HarnessPreflight>(&out.stdout)
        .map_err(|e| format!("steve-node harness-probe returned invalid JSON: {e}"))
}

/// Delegates harness & Node.js resolution (and optional scratch-session verification of core
/// harnesses) to `steve-node harness-probe` (backed by `steve-acp`) so `steve-hub` never
/// duplicates adapter discovery.
fn probe_harnesses_via_node(
    cfg: &Config,
    vars: &crate::wire::Vars,
    verify: &[String],
) -> Result<steve_node_api::HarnessPreflight, String> {
    #[cfg(not(test))]
    {
        let bin = sibling_steve_node()
            .ok_or_else(|| "sibling steve-node binary not found".to_string())?;
        run_harness_probe_command(&bin, cfg, vars, verify)
    }
    #[cfg(test)]
    {
        let _ = sibling_steve_node;
        let _ = run_harness_probe_command;
        Ok(steve_node_cli::local_node::probe_harnesses_sync(
            |k| {
                if k == "STEVE_HOME" {
                    Some(cfg.home.to_string_lossy().into_owned())
                } else if k == "STEVE_HARNESS_MANIFEST" {
                    Some(cfg.harness_manifest.to_string_lossy().into_owned())
                } else {
                    vars(k)
                }
            },
            verify,
        ))
    }
}

fn verify_status_code(status: steve_node_api::HarnessVerifyStatus) -> &'static str {
    use steve_node_api::HarnessVerifyStatus;
    match status {
        HarnessVerifyStatus::Ready => "ready",
        HarnessVerifyStatus::AdapterMissing => "adapter_missing",
        HarnessVerifyStatus::InitializeFailed => "initialize_failed",
        HarnessVerifyStatus::VersionTooOld => "version_too_old",
        HarnessVerifyStatus::AuthRequired => "auth_required",
        HarnessVerifyStatus::SessionFailed => "session_failed",
    }
}

fn local_node_checks(
    cfg: &Config,
    vars: &crate::wire::Vars,
    verify_core: bool,
) -> (Vec<String>, Vec<String>, HarnessCheck) {
    local_node_checks_with_probe(cfg, vars, verify_core, probe_harnesses_via_node)
}

fn local_node_checks_with_probe(
    cfg: &Config,
    vars: &crate::wire::Vars,
    verify_core: bool,
    probe: impl FnOnce(
        &Config,
        &crate::wire::Vars,
        &[String],
    ) -> Result<steve_node_api::HarnessPreflight, String>,
) -> (Vec<String>, Vec<String>, HarnessCheck) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut harnesses = HarnessCheck {
        verify_enforced: verify_core,
        ..HarnessCheck::default()
    };
    let verify_list = if verify_core {
        core_harnesses_to_verify(cfg)
    } else {
        Vec::new()
    };
    match probe(cfg, vars, &verify_list) {
        Ok(preflight) => {
            for missing in preflight.missing_adapters {
                harnesses.missing_adapters.push(missing.harness.clone());
                warnings.push(steve_i18n::t!(
                    "hub.check.adapter_missing",
                    harness = missing.harness,
                    adapter = missing.adapter
                ));
            }
            for missing in preflight.missing_node {
                harnesses.missing_node = true;
                warnings.push(steve_i18n::t!(
                    "hub.check.node_missing",
                    node = missing.node,
                    harness = missing.harness
                ));
            }
            harnesses.resolved_adapters = preflight.resolved_adapters;
            for incompat in &preflight.incompatible_harnesses {
                warnings.push(steve_i18n::t!(
                    "hub.check.harness_component_too_old",
                    harness = incompat.harness,
                    component = incompat.component,
                    installed = incompat.installed.as_deref().unwrap_or("unknown"),
                    minimum = incompat.minimum
                ));
            }
            harnesses.incompatible_harnesses = preflight.incompatible_harnesses;
            for verified in &preflight.verified_harnesses {
                let status_code = verify_status_code(verified.status);
                metrics::counter!(
                    "steve_hub_check_config_harness_verify_total",
                    "status" => status_code
                )
                .increment(1);
                if verified.status != steve_node_api::HarnessVerifyStatus::Ready {
                    let msg = match verified.status {
                        steve_node_api::HarnessVerifyStatus::VersionTooOld => steve_i18n::t!(
                            "hub.check.harness_too_old",
                            harness = verified.harness,
                            installed = verified.cli_version.as_deref().unwrap_or("unknown"),
                            minimum = verified.minimum_version.as_deref().unwrap_or("unknown")
                        ),
                        steve_node_api::HarnessVerifyStatus::AuthRequired => steve_i18n::t!(
                            "hub.check.harness_auth_required",
                            harness = verified.harness
                        ),
                        _ => steve_i18n::t!(
                            "hub.check.harness_verify_failed",
                            harness = verified.harness,
                            status = status_code,
                            detail = verified.error.as_deref().unwrap_or("probe failed")
                        ),
                    };
                    errors.push(msg);
                }
            }
            if verify_core {
                for requested in &verify_list {
                    let reported = preflight
                        .verified_harnesses
                        .iter()
                        .any(|v| requested == &v.harness);
                    if !reported {
                        metrics::counter!(
                            "steve_hub_check_config_harness_verify_total",
                            "status" => "missing_result"
                        )
                        .increment(1);
                        errors.push(steve_i18n::t!(
                            "hub.check.harness_verify_missing",
                            harness = requested
                        ));
                    }
                }
            }
            harnesses.verified_harnesses = preflight.verified_harnesses;
        }
        Err(why) if verify_core => {
            metrics::counter!(
                "steve_hub_check_config_harness_verify_total",
                "status" => "probe_failed"
            )
            .increment(1);
            errors.push(steve_i18n::t!(
                "hub.check.harness_probe_failed",
                detail = why
            ));
        }
        Err(_) => {}
    }
    harnesses.missing_adapters.sort();
    harnesses.resolved_adapters.sort();
    if crate::wire::principal_state(vars) {
        warnings.push(steve_i18n::t!("hub.check.principal_state"));
    }
    (errors, warnings, harnesses)
}

/// A start makes `d` (`create_dir_all`): it is a directory already, or its nearest existing
/// ancestor is a directory this user can write in.
fn creatable(d: &std::path::Path) -> Result<(), String> {
    if d.exists() {
        return match d.is_dir() {
            true => Ok(()),
            false => Err(format!("{} is not a directory", d.display())),
        };
    }
    let Some(up) = d.ancestors().skip(1).find(|a| a.exists()) else {
        return Ok(());
    };
    if !up.is_dir() {
        return Err(format!(
            "{} cannot be made: {} is not a directory",
            d.display(),
            up.display()
        ));
    }
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(up.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: a NUL-terminated path that lives through the call
    if unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return Err(format!(
            "{} cannot be made: {} is not writable by this user",
            d.display(),
            up.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(kv: &[(&str, &str)]) -> Report {
        let tmp = tempfile::tempdir().expect("tmp");
        let home = tmp.path().to_string_lossy().into_owned();
        let mut kv: Vec<(String, String)> = kv
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        for (k, v) in [
            ("STEVE_HOME", home.as_str()),
            ("HOME", home.as_str()),
            ("STEVE_VAULT_KEYSTORE", "file"),
        ] {
            if !kv.iter().any(|(x, _)| x == k) {
                kv.push((k.into(), v.into()));
            }
        }
        for (id, var) in steve_harness_spec::builtin_command_vars() {
            if steve_harness_spec::is_npm_managed(id) && !kv.iter().any(|(x, _)| x == var) {
                kv.push((var.into(), "/usr/bin/false".into()));
            }
        }
        let r = steve_i18n::with(steve_i18n::EN, || {
            check(move |k| kv.iter().find(|(x, _)| x == k).map(|(_, v)| v.clone()))
        });
        drop(tmp);
        r
    }

    /// What the check warns about is read by whoever started it: `steve setup` shows it in its own
    /// language, so the warnings come in the language the check runs in, the variable names as they are.
    #[test]
    fn warnings_come_in_the_language_of_their_reader() {
        let vars: crate::wire::Vars = Arc::new(|k: &str| match k {
            "PATH" => Some("/usr/bin:/bin".into()),
            _ => None,
        });
        let cfg = Config::from_vars(|k| match k {
            "STEVE_HOME" => Some("/nonexistent/steve-test/home".into()),
            _ => None,
        })
        .expect("config");
        let zh = steve_i18n::with(steve_i18n::ZH_CN, || local_node_warnings(&cfg, &vars));
        let en = steve_i18n::with(steve_i18n::EN, || local_node_warnings(&cfg, &vars));
        assert_eq!(zh.len(), en.len(), "{zh:?} {en:?}");
        assert!(
            zh.iter().any(|w| w.starts_with("STEVE_PRINCIPAL_STATE=on")
                && w.contains("harness-setup")
                && w.contains("登录")),
            "{zh:?}"
        );
        assert!(
            en.iter().any(|w| w.starts_with("STEVE_PRINCIPAL_STATE=on")
                && w.contains("own sign-in")
                && w.contains("never a copy")),
            "{en:?}"
        );
    }

    #[test]
    fn metrics_rejects_unknown_modes_and_non_loopback_addresses() {
        for kv in [
            vec![("STEVE_METRICS", "other")],
            vec![
                ("STEVE_METRICS", "prometheus"),
                ("STEVE_METRICS_LISTEN", "0.0.0.0:9464"),
            ],
        ] {
            let r = run(&kv);
            assert!(
                !r.ok && r.errors.iter().any(|e| e.starts_with("STEVE_METRICS")),
                "{r:?}"
            );
        }
        let r = run(&[
            ("STEVE_METRICS", "prometheus"),
            ("STEVE_METRICS_LISTEN", "[::1]:9464"),
        ]);
        assert!(r.ok, "{r:?}");
        let r = run(&[
            ("STEVE_METRICS", "prometheus"),
            ("STEVE_METRICS_LISTEN", "unix:/nonexistent/metrics/socket"),
        ]);
        assert!(
            !r.ok
                && r.errors
                    .iter()
                    .any(|e| e.starts_with("STEVE_METRICS_LISTEN")),
            "{r:?}"
        );
    }

    #[test]
    fn a_wildcard_host_is_refused_with_both_ways_out() {
        let r = run(&[("STEVE_HOST", "0.0.0.0")]);
        assert!(!r.ok, "{r:?}");
        let e = &r.errors[0];
        assert!(e.starts_with("STEVE_HOST: "), "{e}");
        assert!(e.contains("STEVE_ALLOW_ANY_HOST=1"), "{e}");
        assert!(e.contains("127.0.0.1"), "{e}");

        let r = run(&[("STEVE_HOST", "0.0.0.0"), ("STEVE_ALLOW_ANY_HOST", "1")]);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.listen, vec!["http://0.0.0.0:8440"]);
    }

    #[test]
    fn listed_addresses_pass_and_a_foreign_one_does_not() {
        let r = run(&[("STEVE_HOST", "127.0.0.1,::1"), ("STEVE_PORT", "9001")]);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.listen, vec!["http://127.0.0.1:9001", "http://[::1]:9001"]);
        // TEST-NET-1 (RFC 5737): never an address of this machine
        let r = run(&[("STEVE_HOST", "127.0.0.1,192.0.2.1")]);
        assert!(!r.ok);
        assert!(r.errors.iter().any(|e| e.contains("192.0.2.1")), "{r:?}");
    }

    #[test]
    fn unconfined_runs_are_a_warning_not_a_refusal() {
        let r = run(&[("STEVE_CONFINE", "sometimes")]);
        assert!(r.ok, "{r:?}");
        assert!(
            r.warnings.iter().any(|w| w.starts_with("STEVE_CONFINE: ")),
            "{r:?}"
        );
        let r = run(&[("STEVE_CONFINE", "off"), ("STEVE_NO_RESUME", "1")]);
        assert!(
            r.warnings.is_empty(),
            "no local Node, no runs of its own: {r:?}"
        );
        if steve_confine::seatbelt_works() {
            let r = run(&[]);
            assert!(
                r.warnings.iter().all(|w| !w.starts_with("STEVE_CONFINE:")),
                "this Mac sandboxes the runs: {r:?}"
            );
        }
    }

    #[test]
    fn principal_login_migration_is_an_actionable_warning() {
        let r = run(&[]);
        assert!(r.ok, "the Hub remains available for setup: {r:?}");
        assert!(
            r.warnings
                .iter()
                .any(|w| w.contains("own sign-in") && w.contains("harness-setup"))
        );
        let r = run(&[("STEVE_PRINCIPAL_STATE", "off")]);
        assert!(
            r.warnings
                .iter()
                .all(|w| !w.starts_with("STEVE_PRINCIPAL_STATE"))
        );
        let r = run(&[("STEVE_NO_RESUME", "1")]);
        assert!(r.warnings.is_empty(), "no local execution on a copy: {r:?}");
    }

    #[test]
    fn the_other_startup_refusals_are_found_too() {
        let r = run(&[("STEVE_NODE_PROXY_PEERS", "192.0.2.0/24")]);
        assert!(
            r.errors
                .iter()
                .any(|e| e.contains("STEVE_NODE_PROXY_PEERS"))
        );
        let r = run(&[("STEVE_NODE_PROXY_PEERS", "192.0.2.10")]);
        assert!(r.ok, "{r:?}");
        for bad in ["sometimes", "local"] {
            let r = run(&[("STEVE_NODE_MODE", bad)]);
            assert!(
                r.errors.iter().any(|e| e.contains("STEVE_NODE_MODE")),
                "{bad}: {r:?}"
            );
        }
        let r = run(&[("STEVE_PORT", "nope")]);
        assert!(r.errors[0].starts_with("STEVE_PORT"), "{r:?}");
        let tmp = tempfile::tempdir().expect("tmp");
        let file = tmp.path().join("a-file");
        std::fs::write(&file, "").expect("file");
        let home = file.join("home").to_string_lossy().into_owned();
        let r = run(&[
            ("STEVE_HOME", home.as_str()),
            ("STEVE_VAULT_KEYSTORE", "dir"),
        ]);
        assert!(
            r.errors.iter().any(|e| e.contains("is not a directory")),
            "{r:?}"
        );
        let r = run(&[("STEVE_OIDC_CLIENT_SECRET_FILE", "")]);
        assert!(
            r.errors
                .iter()
                .any(|e| e.contains("STEVE_OIDC_CLIENT_SECRET_FILE")),
            "{r:?}"
        );
        let r = run(&[("STEVE_VAULT_KEYSTORE", "dir")]);
        assert!(
            r.errors.iter().any(|e| e.contains("STEVE_VAULT_KEY_DIR")),
            "{r:?}"
        );
    }

    #[test]
    fn review593_re_4_check_config_detects_missing_tailcat() {
        let tmp = tempfile::tempdir().expect("tmp");
        let home = tmp.path().to_string_lossy().into_owned();
        std::fs::create_dir_all(tmp.path().join("tailcat")).expect("tailcat dir");
        std::fs::write(tmp.path().join("tailcat/hub.private.json"), "{}").expect("key");
        let r = run(&[("STEVE_HOME", home.as_str()), ("PATH", "/nonexistent")]);
        assert!(
            r.harnesses.missing_tailcat && r.warnings.iter().any(|w| w.contains("tailcat")),
            "check_config must detect missing tailcat when <home>/tailcat/hub.private.json exists: {r:?}"
        );
        // Once tailcat is present and executable on PATH, missing_tailcat clears.
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let tc = bin_dir.join("tailcat");
        std::fs::write(&tc, "#!/bin/sh\nexit 0\n").expect("tailcat stub");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tc, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let path = bin_dir.to_string_lossy().into_owned();
        let ok = run(&[("STEVE_HOME", home.as_str()), ("PATH", path.as_str())]);
        assert!(
            !ok.harnesses.missing_tailcat,
            "executable tailcat on PATH must clear missing_tailcat: {ok:?}"
        );
    }

    #[test]
    fn harness_check_reports_missing_adapters_node_and_respects_selection() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tmp");
        let home = tmp.path().to_string_lossy().into_owned();
        let js_adapter = tmp.path().join("adapter.js");
        std::fs::write(&js_adapter, "console.log('ok');\n").expect("js adapter");
        let js_str = js_adapter.to_string_lossy().into_owned();

        // Only claude-code selected; codex left out of selection must not be flagged missing.
        std::fs::create_dir_all(tmp.path().join("adapters")).expect("adapters dir");
        std::fs::write(
            tmp.path().join("adapters/selected.json"),
            r#"["claude-code"]"#,
        )
        .expect("selected.json");

        let r = steve_i18n::with(steve_i18n::EN, || {
            let home_c = home.clone();
            check(move |k| match k {
                "STEVE_HOME" | "HOME" => Some(home_c.clone()),
                "STEVE_VAULT_KEYSTORE" => Some("file".into()),
                "PATH" => Some("/nonexistent".into()),
                _ => None,
            })
        });
        assert!(r.ok, "{r:?}");
        assert_eq!(r.harnesses.missing_adapters, vec!["claude-code"]);
        assert!(!r.harnesses.missing_node);

        // JS adapter present, but node missing from PATH -> missing_node = true.
        let r_missing_node = steve_i18n::with(steve_i18n::EN, || {
            let home_c = home.clone();
            let js_c = js_str.clone();
            check(move |k| match k {
                "STEVE_HOME" | "HOME" => Some(home_c.clone()),
                "STEVE_VAULT_KEYSTORE" => Some("file".into()),
                "STEVE_ADAPTER_CLAUDE" => Some(js_c.clone()),
                "PATH" => Some("/nonexistent".into()),
                _ => None,
            })
        });
        assert!(r_missing_node.harnesses.missing_node, "{r_missing_node:?}");
        assert!(
            r_missing_node.harnesses.missing_adapters.is_empty(),
            "{r_missing_node:?}"
        );

        // Executable node on PATH resolves the JS adapter cleanly.
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let node = bin_dir.join("node");
        std::fs::write(&node, "#!/bin/sh\nexit 0\n").expect("node stub");
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let path_str = bin_dir.to_string_lossy().into_owned();

        let r_ok = steve_i18n::with(steve_i18n::EN, || {
            let home_c = home.clone();
            let js_c = js_str.clone();
            let path_c = path_str.clone();
            check(move |k| match k {
                "STEVE_HOME" | "HOME" => Some(home_c.clone()),
                "STEVE_VAULT_KEYSTORE" => Some("file".into()),
                "STEVE_ADAPTER_CLAUDE" => Some(js_c.clone()),
                "PATH" => Some(path_c.clone()),
                _ => None,
            })
        });
        assert!(!r_ok.harnesses.missing_node, "{r_ok:?}");
        assert!(r_ok.harnesses.missing_adapters.is_empty(), "{r_ok:?}");
        assert_eq!(r_ok.harnesses.resolved_adapters, vec!["claude-code"]);
    }

    #[test]
    fn verify_core_harnesses_blocks_outdated_cli_and_passes_ready_adapter() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tmp");
        let home = tmp.path().to_string_lossy().into_owned();
        let fake_cli = tmp.path().join("fake-claude");
        std::fs::write(
            &fake_cli,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo '2.1.326 (Claude Code)'; exit 0; fi\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o755)).unwrap();

        let bad_adapter = tmp.path().join("bad-acp");
        std::fs::write(
            &bad_adapter,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"claude-agent-acp","version":"0.112.0"}}}\n'
      ;;
    *'"session/new"'*)
      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"Internal error: The Claude Code that CLAUDE_CODE_EXECUTABLE names is too old. Update it to 2.1.328 or newer."}}\n'
      exit 0
      ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bad_adapter, std::fs::Permissions::from_mode(0o755)).unwrap();

        let bad_report = steve_i18n::with(steve_i18n::EN, || {
            let home_c = home.clone();
            let cli_c = fake_cli.to_string_lossy().into_owned();
            let ad_c = bad_adapter.to_string_lossy().into_owned();
            check(move |k| match k {
                "STEVE_HOME" | "HOME" => Some(home_c.clone()),
                "STEVE_VAULT_KEYSTORE" => Some("file".into()),
                "STEVE_ADAPTER_CLAUDE" => Some(ad_c.clone()),
                "CLAUDE_CODE_EXECUTABLE" => Some(cli_c.clone()),
                "STEVE_CHECK_VERIFY_HARNESSES" => Some("1".into()),
                _ => None,
            })
        });
        assert!(
            !bad_report.ok,
            "outdated core harness must fail check_config: {bad_report:?}"
        );
        assert!(
            bad_report
                .errors
                .iter()
                .any(|e| e.contains("2.1.326") && e.contains("2.1.328")),
            "error must name detected and minimum versions: {:?}",
            bad_report.errors
        );
        assert_eq!(bad_report.harnesses.verified_harnesses.len(), 1);
        assert_eq!(
            bad_report.harnesses.verified_harnesses[0].status,
            steve_node_api::HarnessVerifyStatus::VersionTooOld
        );
        assert_eq!(bad_report.harnesses.incompatible_harnesses.len(), 1);
        assert_eq!(
            bad_report.harnesses.incompatible_harnesses[0].minimum,
            "2.1.328"
        );

        let ok_adapter = tmp.path().join("ok-acp");
        std::fs::write(
            &ok_adapter,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"claude-agent-acp","version":"0.112.0"}}}\n'
      ;;
    *'"session/new"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1","modes":{"availableModes":[]}}}\n'
      exit 0
      ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&ok_adapter, std::fs::Permissions::from_mode(0o755)).unwrap();

        let ok_report = steve_i18n::with(steve_i18n::EN, || {
            let home_c = home.clone();
            let cli_c = fake_cli.to_string_lossy().into_owned();
            let ad_c = ok_adapter.to_string_lossy().into_owned();
            check(move |k| match k {
                "STEVE_HOME" | "HOME" => Some(home_c.clone()),
                "STEVE_VAULT_KEYSTORE" => Some("file".into()),
                "STEVE_ADAPTER_CLAUDE" => Some(ad_c.clone()),
                "CLAUDE_CODE_EXECUTABLE" => Some(cli_c.clone()),
                "STEVE_CHECK_VERIFY_HARNESSES" => Some("1".into()),
                _ => None,
            })
        });
        assert!(
            ok_report.ok,
            "ready core harness must pass check_config: {ok_report:?}"
        );
        assert_eq!(ok_report.harnesses.verified_harnesses.len(), 1);
        assert_eq!(
            ok_report.harnesses.verified_harnesses[0].status,
            steve_node_api::HarnessVerifyStatus::Ready
        );
        assert!(ok_report.harnesses.verify_enforced);
    }

    #[test]
    fn verify_core_harnesses_fails_closed_on_probe_error_empty_or_partial_results() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_string_lossy().into_owned();
        let vars: crate::wire::Vars = Arc::new(move |k| match k {
            "STEVE_HOME" | "HOME" => Some(home.clone()),
            "STEVE_VAULT_KEYSTORE" => Some("file".into()),
            _ => None,
        });
        let cfg = Config::from_vars({
            let vars = Arc::clone(&vars);
            move |k| vars(k)
        })
        .unwrap();

        // 1. Probe error (missing steve-node / timeout / invalid JSON) must fail closed.
        let (errors, _, harnesses) = local_node_checks_with_probe(&cfg, &vars, true, |_, _, _| {
            Err("sibling steve-node binary not found".into())
        });
        assert!(harnesses.verify_enforced);
        assert!(
            !errors.is_empty(),
            "probe error must block when verify_core=true"
        );

        // 2. Empty verified_harnesses must fail closed.
        let (errors, _, _) = local_node_checks_with_probe(&cfg, &vars, true, |_, _, _| {
            Ok(steve_node_api::HarnessPreflight::default())
        });
        assert!(
            !errors.is_empty(),
            "empty verified_harnesses must block when verify_core=true"
        );

        // 3. Partial verified_harnesses (missing one requested core harness) must fail closed.
        let db_path = cfg.db_path();
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let store =
            steve_store::Store::open(&db_path, steve_store::NoPublisher).expect("open store");
        store
            .write::<_, steve_store::StoreError>(|tx| {
                steve_store::WorkspaceSettings(tx).set(
                    steve_store::WS,
                    "models.route",
                    r#"{"harness":"codex","models":["gpt-5"]}"#,
                    1,
                )
            })
            .unwrap();
        drop(store);

        let requested = core_harnesses_to_verify(&cfg);
        assert!(
            requested.iter().any(|h| h == "codex")
                && requested
                    .iter()
                    .any(|h| h == steve_harness_spec::DEFAULT_ADAPTER.0),
            "configured route without main bot must include both codex and default adapter: {requested:?}"
        );

        let (errors, _, _) =
            local_node_checks_with_probe(&cfg, &vars, true, |_, _, verify_list| {
                // Report only the first requested harness and omit the second.
                Ok(steve_node_api::HarnessPreflight {
                    verified_harnesses: vec![steve_node_api::VerifiedHarness {
                        harness: verify_list[0].clone(),
                        status: steve_node_api::HarnessVerifyStatus::Ready,
                        cli_version: Some("1.0.0".into()),
                        adapter_version: Some("1.0.0".into()),
                        minimum_version: None,
                        error: None,
                    }],
                    ..Default::default()
                })
            });
        assert!(
            !errors.is_empty(),
            "missing verification for any requested core harness must fail closed"
        );
    }

    #[test]
    fn harness_probe_command_preserves_ambient_service_environment() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_string_lossy().into_owned();
        let captured = tmp.path().join("captured-env");
        let fake_node = tmp.path().join("steve-node");
        std::fs::write(
            &fake_node,
            format!(
                "#!/bin/sh\nprintf '%s|%s' \"${{CARGO_MANIFEST_DIR:-}}\" \"${{STEVE_HOME:-}}\" > '{}'\nprintf '{{\"missing_adapters\":[],\"missing_node\":[],\"resolved_adapters\":[]}}'\n",
                captured.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_node, std::fs::Permissions::from_mode(0o755)).unwrap();

        let vars: crate::wire::Vars = Arc::new({
            let home = home.clone();
            move |k| match k {
                "STEVE_HOME" | "HOME" => Some(home.clone()),
                "PATH" => std::env::var("PATH").ok(),
                _ => None,
            }
        });
        let cfg = Config::from_vars({
            let vars = Arc::clone(&vars);
            move |k| vars(k)
        })
        .unwrap();
        run_harness_probe_command(&fake_node, &cfg, &vars, &[]).expect("probe succeeds");
        let got = std::fs::read_to_string(&captured).unwrap();
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        assert_eq!(got, format!("{manifest_dir}|{}", cfg.home.display()));
    }
}
