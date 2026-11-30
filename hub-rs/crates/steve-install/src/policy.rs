//! Operator CLI for inspecting, updating, and confirming Node execution policy (`policy.json`).
//!
//! Security boundary:
//! - Runs only on the Node host as the Node user (`steve node policy ...` or `steve-node policy ...`).
//! - Communicates with a running `steve-node` daemon over `<STEVE_HOME>/node/policy/policy.sock`,
//!   which verifies Unix peer UID (`geteuid()`) and the 0600 random token in
//!   `<STEVE_HOME>/node/policy/ipc.token` before dispatching `show`, `reload`, `approve`, or
//!   `reject`.
//! - Writes `policy.json` and `node/policy/requests.json` atomically (`0o600` temp file in `0o700`
//!   dir, `sync_all`, rename) and refuses to silently overwrite malformed JSON.

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use steve_types::devices::{
    LocalPolicyRpc, LocalPolicyRpcEnvelope, LocalPolicyRpcResponse, NODE_POLICY_FILE,
    NODE_POLICY_IPC_TOKEN, NODE_POLICY_REQUESTS_FILE, NODE_POLICY_SOCKET, NodePolicyChange,
    NodePolicyFile, NodePolicyRequestStatus, NodePolicyRequestView, NodePolicyState,
    NodePolicyView,
};

#[cfg(unix)]
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(unix)]
const MAX_IPC_RESPONSE_BYTES: u64 = 64 * 1024;
const MS_PER_SEC: i64 = 1000;
const SECS_PER_MIN: i64 = 60;
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
struct PolicyCliOutput {
    home: String,
    policy_path: String,
    live: bool,
    #[serde(flatten)]
    state: NodePolicyState,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    resolved: Vec<NodePolicyRequestView>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn help_text() -> &'static str {
    "usage: steve node policy <show|set|pending|approve|reject> [--home PATH] [--json]\n\
     \n\
     commands:\n\
       show [--home PATH] [--json]               Show current execution policy and pending requests\n\
       set <key>=<value> [...] [--home PATH] [--json]\n\
                                                 Update one or more fields without touching others\n\
       pending [--home PATH] [--json]            List Hub requests waiting for local confirmation\n\
       approve [<request_id>|--all] [--home PATH] [--json]\n\
                                                 Approve a Hub policy request and activate live\n\
       reject  [<request_id>|--all] [--home PATH] [--json]\n\
                                                 Reject a Hub policy request without changing policy.json\n\
     \n\
     keys:\n\
       max_permissions = plan | ask | accept_edits | auto | full_access\n\
       full_network    = on | off | true | false\n\
       exec            = on | off | true | false\n\
       jobs            = on | off | true | false\n"
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)?;
    Ok(())
}

fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing parent directory",
        ));
    };
    ensure_private_dir(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("policy");
    let tmp = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let mut f = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)?
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp)?
        }
    };
    let write_res = (|| -> io::Result<()> {
        f.write_all(bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        f.sync_all()?;
        Ok(())
    })();
    drop(f);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn policy_path(home: &Path) -> PathBuf {
    home.join(NODE_POLICY_FILE)
}

fn requests_path(home: &Path) -> PathBuf {
    home.join(NODE_POLICY_REQUESTS_FILE)
}

#[cfg(unix)]
fn token_path(home: &Path) -> PathBuf {
    home.join(NODE_POLICY_IPC_TOKEN)
}

fn read_file_bytes(path: &Path) -> io::Result<Vec<u8>> {
    std::fs::read(path)
}

#[cfg(unix)]
fn read_ipc_token(home: &Path) -> Result<String> {
    let path = token_path(home);
    let bytes = read_file_bytes(&path)
        .with_context(|| format!("reading local policy IPC token {}", path.display()))?;
    let token = String::from_utf8(bytes)
        .with_context(|| format!("decoding local policy IPC token {}", path.display()))?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        bail!("local policy IPC token {} is empty", path.display());
    }
    Ok(trimmed.to_owned())
}

fn read_strict_policy_file(path: &Path) -> Result<(NodePolicyView, bool)> {
    match read_file_bytes(path) {
        Ok(bytes) => {
            let parsed: NodePolicyFile = serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "{} is invalid JSON or contains an unknown field; fix the file before modifying it",
                    path.display()
                )
            })?;
            Ok((NodePolicyView::from(parsed), true))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((NodePolicyView::default(), false)),
        Err(e) => Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
    }
}

fn write_strict_policy_file(path: &Path, view: &NodePolicyView) -> Result<()> {
    let file = NodePolicyFile::from(view.clone());
    let mut bytes = serde_json::to_vec_pretty(&file).context("encoding policy.json")?;
    bytes.push(b'\n');
    write_atomic_private(path, &bytes).with_context(|| format!("writing {}", path.display()))
}

fn load_requests_file(path: &Path) -> Result<Vec<NodePolicyRequestView>> {
    match read_file_bytes(path) {
        Ok(bytes) => serde_json::from_slice::<Vec<NodePolicyRequestView>>(&bytes)
            .with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
    }
}

fn save_requests_file(path: &Path, items: &[NodePolicyRequestView]) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(items).context("encoding policy requests")?;
    bytes.push(b'\n');
    write_atomic_private(path, &bytes).with_context(|| format!("writing {}", path.display()))
}

fn try_ipc(
    home: &Path,
    rpc: &LocalPolicyRpc,
) -> Result<Option<(NodePolicyState, Vec<NodePolicyRequestView>)>> {
    #[cfg(not(unix))]
    {
        let _ = (home, rpc);
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;

        let sock = home.join(NODE_POLICY_SOCKET);
        let mut stream = match UnixStream::connect(&sock) {
            Ok(s) => s,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::ConnectionRefused
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                return Ok(None);
            }
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "connecting to local policy socket {}",
                    sock.display()
                )));
            }
        };
        let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));

        let token = read_ipc_token(home)?;
        let envelope = LocalPolicyRpcEnvelope {
            token,
            rpc: rpc.clone(),
        };
        let mut payload = serde_json::to_vec(&envelope).context("encoding local policy RPC")?;
        payload.push(b'\n');
        stream
            .write_all(&payload)
            .context("writing local policy RPC")?;
        stream.flush().ok();

        let mut raw = Vec::new();
        (&mut stream)
            .take(MAX_IPC_RESPONSE_BYTES)
            .read_to_end(&mut raw)
            .context("reading local policy RPC response")?;
        let resp: LocalPolicyRpcResponse =
            serde_json::from_slice(&raw).context("decoding local policy RPC response")?;
        match resp {
            LocalPolicyRpcResponse::Ok { state, resolved } => Ok(Some((state, resolved))),
            LocalPolicyRpcResponse::Error { message, .. } => bail!("{message}"),
        }
    }
}

fn offline_state(home: &Path) -> Result<NodePolicyState> {
    let path = policy_path(home);
    let (policy, reload_error) = match read_strict_policy_file(&path) {
        Ok((view, _)) => (view, None),
        Err(err) => (NodePolicyView::default(), Some(err.to_string())),
    };
    let now = now_ms();
    let pending_requests = match load_requests_file(&requests_path(home)) {
        Ok(list) => list
            .into_iter()
            .filter(|r| r.status == NodePolicyRequestStatus::Pending && r.expires_at > now)
            .collect(),
        Err(_) => Vec::new(),
    };
    Ok(NodePolicyState {
        policy,
        pending_requests,
        configurable: true,
        reload_error,
    })
}

fn select_requests(
    active: &[NodePolicyRequestView],
    request_id: Option<&str>,
    all: bool,
) -> Result<Vec<usize>> {
    if request_id.is_some() && all {
        bail!("cannot combine a specific <request_id> with --all");
    }
    if all {
        if active.is_empty() {
            bail!("no pending policy requests to process");
        }
        return Ok((0..active.len()).collect());
    }
    if let Some(id) = request_id {
        let Some(idx) = active.iter().position(|r| r.request_id == id) else {
            bail!("pending policy request {id} not found");
        };
        return Ok(vec![idx]);
    }
    match active.len() {
        0 => bail!("no pending policy requests to process"),
        1 => Ok(vec![0]),
        n => bail!("{n} pending policy requests exist; specify <request_id> or pass --all"),
    }
}

fn resolve_decision_offline(
    home: &Path,
    request_id: Option<&str>,
    all: bool,
    approve: bool,
) -> Result<(NodePolicyState, Vec<NodePolicyRequestView>)> {
    let now = now_ms();
    let req_path = requests_path(home);
    let loaded = load_requests_file(&req_path)?;
    let mut expired_ids = Vec::new();
    let mut active = Vec::new();
    for r in loaded {
        if r.status == NodePolicyRequestStatus::Pending && r.expires_at <= now {
            expired_ids.push(r.request_id);
        } else if r.status == NodePolicyRequestStatus::Pending {
            active.push(r);
        }
    }
    if !expired_ids.is_empty() {
        save_requests_file(&req_path, &active)?;
    }
    if let Some(id) = request_id
        && expired_ids.iter().any(|e| e == id)
    {
        bail!("policy request {id} expired; submit a new request from the Hub");
    }

    let indices = select_requests(&active, request_id, all)?;
    let pol_path = policy_path(home);
    let (mut view, _) = read_strict_policy_file(&pol_path)?;
    if approve {
        for &idx in &indices {
            active[idx].change.apply(&mut view);
        }
        write_strict_policy_file(&pol_path, &view)?;
    }

    let new_status = if approve {
        NodePolicyRequestStatus::Approved
    } else {
        NodePolicyRequestStatus::Rejected
    };
    let mut resolved = Vec::with_capacity(indices.len());
    let mut remaining = Vec::with_capacity(active.len());
    for (idx, mut req) in active.into_iter().enumerate() {
        if indices.contains(&idx) {
            req.status = new_status;
            req.resolved_at = Some(now);
            resolved.push(req);
        } else {
            remaining.push(req);
        }
    }
    save_requests_file(&req_path, &remaining)?;

    Ok((
        NodePolicyState {
            policy: view,
            pending_requests: remaining,
            configurable: true,
            reload_error: None,
        },
        resolved,
    ))
}

fn parse_decision_args(args: &[String]) -> Result<(Option<String>, bool)> {
    let mut all = false;
    let mut request_id: Option<String> = None;
    for arg in args {
        if arg == "--all" {
            all = true;
        } else if arg.starts_with('-') {
            bail!("unknown option `{arg}` (expected <request_id> or --all)");
        } else if request_id.is_some() {
            bail!("unexpected argument `{arg}` (at most one <request_id> is allowed)");
        } else {
            request_id = Some(arg.clone());
        }
    }
    if request_id.is_some() && all {
        bail!("cannot combine a specific <request_id> with --all");
    }
    Ok((request_id, all))
}

fn on_off(v: bool) -> &'static str {
    if v { "on" } else { "off" }
}

fn format_remaining_secs(now: i64, expires_at: i64) -> String {
    let secs = ((expires_at - now).max(0) + MS_PER_SEC - 1) / MS_PER_SEC;
    if secs >= SECS_PER_MIN {
        format!("{}m{}s", secs / SECS_PER_MIN, secs % SECS_PER_MIN)
    } else {
        format!("{secs}s")
    }
}

fn print_pending(out: &PolicyCliOutput) {
    let now = now_ms();
    if out.state.pending_requests.is_empty() {
        println!("pending_requests = none");
        return;
    }
    println!("pending_requests ({}):", out.state.pending_requests.len());
    for req in &out.state.pending_requests {
        let by = req
            .requested_by
            .as_deref()
            .map(|u| format!(" by {u}"))
            .unwrap_or_default();
        println!(
            "  {}  {}{}  (expires in {})",
            req.request_id,
            req.change.cli_assignment(),
            by,
            format_remaining_secs(now, req.expires_at)
        );
        println!("    approve: steve node policy approve {}", req.request_id);
        println!("    reject:  steve node policy reject {}", req.request_id);
    }
}

fn print_state(out: &PolicyCliOutput) {
    println!(
        "policy file: {} ({})",
        out.policy_path,
        if out.live {
            "live node synced"
        } else {
            "node offline; disk state"
        }
    );
    println!(
        "  max_permissions = {}",
        out.state.policy.max_permissions.as_str()
    );
    println!(
        "  full_network    = {}",
        on_off(out.state.policy.full_network)
    );
    println!("  exec            = {}", on_off(out.state.policy.exec));
    println!("  jobs            = {}", on_off(out.state.policy.jobs));
    if let Some(err) = &out.state.reload_error {
        println!("  reload_error    = {err}");
    }
    print_pending(out);
}

fn execute_command(home: &Path, args: Vec<String>) -> Result<(bool, PolicyCliOutput, bool, i32)> {
    let mut json = false;
    let mut rest = Vec::with_capacity(args.len());
    for arg in args {
        if arg == "--json" {
            json = true;
        } else {
            rest.push(arg);
        }
    }

    if rest.is_empty() {
        return Ok((
            json,
            PolicyCliOutput {
                home: home.display().to_string(),
                policy_path: policy_path(home).display().to_string(),
                live: false,
                state: NodePolicyState::default(),
                resolved: Vec::new(),
            },
            true,
            2,
        ));
    }

    let sub = rest[0].as_str();
    let tail = &rest[1..];
    if matches!(sub, "help" | "-h" | "--help")
        || tail.iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        return Ok((
            json,
            PolicyCliOutput {
                home: home.display().to_string(),
                policy_path: policy_path(home).display().to_string(),
                live: false,
                state: NodePolicyState::default(),
                resolved: Vec::new(),
            },
            true,
            0,
        ));
    }

    let pol_path_str = policy_path(home).display().to_string();
    let home_str = home.display().to_string();

    match sub {
        "show" => {
            if !tail.is_empty() {
                bail!(
                    "unexpected argument `{}` for `steve node policy show`",
                    tail[0]
                );
            }
            let (state, live) = match try_ipc(home, &LocalPolicyRpc::Show)? {
                Some((state, _)) => (state, true),
                None => (offline_state(home)?, false),
            };
            let exit = if state.reload_error.is_some() { 1 } else { 0 };
            Ok((
                json,
                PolicyCliOutput {
                    home: home_str,
                    policy_path: pol_path_str,
                    live,
                    state,
                    resolved: Vec::new(),
                },
                false,
                exit,
            ))
        }
        "pending" => {
            if !tail.is_empty() {
                bail!(
                    "unexpected argument `{}` for `steve node policy pending`",
                    tail[0]
                );
            }
            let (state, live) = match try_ipc(home, &LocalPolicyRpc::Show)? {
                Some((state, _)) => (state, true),
                None => (offline_state(home)?, false),
            };
            Ok((
                json,
                PolicyCliOutput {
                    home: home_str,
                    policy_path: pol_path_str,
                    live,
                    state,
                    resolved: Vec::new(),
                },
                false,
                0,
            ))
        }
        "set" => {
            if tail.is_empty() {
                bail!(
                    "expected at least one <key>=<value> assignment (for example `steve node policy set exec=on`)"
                );
            }
            let mut changes = Vec::with_capacity(tail.len());
            for raw in tail {
                if raw.starts_with('-') {
                    bail!("unknown option `{raw}` for `steve node policy set`");
                }
                changes.push(NodePolicyChange::parse_assignment(raw).map_err(anyhow::Error::msg)?);
            }
            let pol_path = policy_path(home);
            let (mut view, _) = read_strict_policy_file(&pol_path)?;
            for ch in &changes {
                ch.apply(&mut view);
            }
            write_strict_policy_file(&pol_path, &view)?;

            let (state, live) = match try_ipc(home, &LocalPolicyRpc::Reload)? {
                Some((state, _)) => (state, true),
                None => {
                    // Only prune requests.json in the offline fallback; when a live daemon is
                    // running, reload_policy() holds the authoritative in-memory queue and prunes it.
                    let req_path = requests_path(home);
                    if let Ok(mut pending) = load_requests_file(&req_path) {
                        let now = now_ms();
                        let before = pending.len();
                        pending.retain(|r| {
                            r.status == NodePolicyRequestStatus::Pending
                                && r.expires_at > now
                                && !r.change.matches(&view)
                        });
                        if pending.len() != before {
                            save_requests_file(&req_path, &pending)?;
                        }
                    }
                    (offline_state(home)?, false)
                }
            };
            Ok((
                json,
                PolicyCliOutput {
                    home: home_str,
                    policy_path: pol_path_str,
                    live,
                    state,
                    resolved: Vec::new(),
                },
                false,
                0,
            ))
        }
        "approve" | "reject" => {
            let approve = sub == "approve";
            let (request_id, all) = parse_decision_args(tail)?;
            let rpc = if approve {
                LocalPolicyRpc::Approve {
                    request_id: request_id.clone(),
                    all,
                }
            } else {
                LocalPolicyRpc::Reject {
                    request_id: request_id.clone(),
                    all,
                }
            };
            let (state, resolved, live) = match try_ipc(home, &rpc)? {
                Some((state, resolved)) => (state, resolved, true),
                None => {
                    let (state, resolved) =
                        resolve_decision_offline(home, request_id.as_deref(), all, approve)?;
                    (state, resolved, false)
                }
            };
            Ok((
                json,
                PolicyCliOutput {
                    home: home_str,
                    policy_path: pol_path_str,
                    live,
                    state,
                    resolved,
                },
                false,
                0,
            ))
        }
        other => bail!(
            "unknown policy subcommand `{other}`; expected one of: show, set, pending, approve, reject"
        ),
    }
}

/// Entrypoint for `steve node policy ...` and `steve-node policy ...`.
pub fn run_command(home: &Path, args: Vec<String>) -> Result<i32> {
    let is_pending = args
        .iter()
        .find(|a| *a != "--json")
        .is_some_and(|a| a == "pending");
    let (json, out, is_help, code) = execute_command(home, args)?;
    if is_help {
        if code == 2 {
            eprintln!("{}", help_text());
        } else {
            print!("{}", help_text());
        }
        return Ok(code);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(code);
    }
    if !out.resolved.is_empty() {
        let verb = if out
            .resolved
            .first()
            .is_some_and(|r| r.status == NodePolicyRequestStatus::Approved)
        {
            "approved"
        } else {
            "rejected"
        };
        for req in &out.resolved {
            println!(
                "{verb} {} ({})",
                req.request_id,
                req.change.cli_assignment()
            );
        }
    }
    if is_pending {
        print_pending(&out);
    } else {
        print_state(&out);
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_types::devices::NodePolicyPermission;

    #[test]
    fn single_field_set_preserves_other_fields_and_writes_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let initial = NodePolicyFile {
            max_permissions: NodePolicyPermission::Ask,
            full_network: false,
            exec: false,
            jobs: true,
        };
        write_strict_policy_file(&policy_path(dir.path()), &NodePolicyView::from(initial)).unwrap();

        let (json, out, is_help, code) = execute_command(
            dir.path(),
            vec!["set".into(), "exec=on".into(), "--json".into()],
        )
        .unwrap();
        assert!(json);
        assert!(!is_help);
        assert_eq!(code, 0);
        assert_eq!(
            out.state.policy,
            NodePolicyView {
                max_permissions: NodePolicyPermission::Ask,
                full_network: false,
                exec: true,
                jobs: true,
            }
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(policy_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn set_rejects_invalid_assignment_and_malformed_json_without_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let initial = r#"{"max_permissions":"ask","full_network":false,"exec":false,"jobs":false}"#;
        std::fs::write(policy_path(dir.path()), initial).unwrap();

        let err = execute_command(dir.path(), vec!["set".into(), "exec=maybe".into()]).unwrap_err();
        assert!(err.to_string().contains("invalid value `maybe`"));
        assert_eq!(
            std::fs::read_to_string(policy_path(dir.path())).unwrap(),
            initial
        );

        let err = execute_command(dir.path(), vec!["set".into(), "bogus=on".into()]).unwrap_err();
        assert!(err.to_string().contains("unknown policy key"));

        let err = execute_command(
            dir.path(),
            vec!["set".into(), "max_permissions=root".into()],
        )
        .unwrap_err();
        assert!(err.to_string().contains("max_permissions"));

        // Malformed policy.json is surfaced by show and never silently overwritten by set.
        let malformed = r#"{"exec":true,"typo_field":1}"#;
        std::fs::write(policy_path(dir.path()), malformed).unwrap();

        let (_, show_out, _, show_code) = execute_command(dir.path(), vec!["show".into()]).unwrap();
        assert_eq!(show_code, 1);
        assert!(show_out.state.reload_error.is_some());

        let err = execute_command(dir.path(), vec!["set".into(), "exec=off".into()]).unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid JSON or contains an unknown field")
        );
        assert_eq!(
            std::fs::read_to_string(policy_path(dir.path())).unwrap(),
            malformed
        );
    }

    #[test]
    fn offline_approve_reject_and_expired_handling() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let requests = vec![
            NodePolicyRequestView {
                request_id: "pol_exec".into(),
                change: NodePolicyChange::Exec(true),
                status: NodePolicyRequestStatus::Pending,
                requested_by: Some("alice".into()),
                created_at: now - 1000,
                expires_at: now + 60_000,
                resolved_at: None,
            },
            NodePolicyRequestView {
                request_id: "pol_jobs".into(),
                change: NodePolicyChange::Jobs(true),
                status: NodePolicyRequestStatus::Pending,
                requested_by: Some("alice".into()),
                created_at: now - 1000,
                expires_at: now + 60_000,
                resolved_at: None,
            },
            NodePolicyRequestView {
                request_id: "pol_old".into(),
                change: NodePolicyChange::FullNetwork(false),
                status: NodePolicyRequestStatus::Pending,
                requested_by: None,
                created_at: now - 20_000,
                expires_at: now - 1,
                resolved_at: None,
            },
        ];
        save_requests_file(&requests_path(dir.path()), &requests).unwrap();

        let err =
            execute_command(dir.path(), vec!["approve".into(), "pol_old".into()]).unwrap_err();
        assert!(err.to_string().contains("expired"));

        // Approve pol_exec while offline
        let (_, approved, _, code) =
            execute_command(dir.path(), vec!["approve".into(), "pol_exec".into()]).unwrap();
        assert_eq!(code, 0);
        assert!(approved.state.policy.exec);
        assert!(!approved.state.policy.jobs);
        assert_eq!(approved.resolved.len(), 1);
        assert_eq!(
            approved.resolved[0].status,
            NodePolicyRequestStatus::Approved
        );
        assert_eq!(approved.state.pending_requests.len(), 1);

        // Reject remaining single request without needing ID
        let (_, rejected, _, code) = execute_command(dir.path(), vec!["reject".into()]).unwrap();
        assert_eq!(code, 0);
        assert!(!rejected.state.policy.jobs);
        assert!(rejected.state.pending_requests.is_empty());
        assert_eq!(rejected.resolved.len(), 1);
        assert_eq!(
            rejected.resolved[0].status,
            NodePolicyRequestStatus::Rejected
        );
    }
}
