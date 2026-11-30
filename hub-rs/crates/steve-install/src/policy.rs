//! Operator CLI for inspecting, updating, and confirming Node execution policy (`policy.json`),
//! host-confirmed policy/passkey enrollment requests, and enrolled policy passkeys.
//!
//! Security boundary:
//! - Runs only on the Node host as the Node user (`steve node policy ...` or `steve-node policy ...`).
//! - Communicates with a running `steve-node` daemon over `<STEVE_HOME>/node/policy/policy.sock`,
//!   which verifies Unix peer UID (`geteuid()`) before dispatching `show`, `reload`, `approve`,
//!   `reject`, or `revoke_passkey`.
//! - Writes `policy.json` and `node/policy/*.json` atomically (`0o600` temp file in `0o700` dir,
//!   `sync_all`, rename) and refuses to silently overwrite malformed JSON.

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use steve_types::devices::{
    LocalPolicyDecisionOutcome, LocalPolicyRpc, LocalPolicyRpcResponse, NODE_POLICY_AUDIT_FILE,
    NODE_POLICY_AUDIT_MAX_ENTRIES, NODE_POLICY_FILE, NODE_POLICY_MAX_PASSKEYS,
    NODE_POLICY_PASSKEY_REQUESTS_FILE, NODE_POLICY_PASSKEYS_FILE, NODE_POLICY_REQUESTS_FILE,
    NODE_POLICY_SOCKET, NodePolicyAuditAction, NodePolicyAuditEntry, NodePolicyAuditPath,
    NodePolicyChange, NodePolicyChangeDirection, NodePolicyFile, NodePolicyPasskeyEnrollmentView,
    NodePolicyPasskeyView, NodePolicyRequestStatus, NodePolicyRequestView, NodePolicyState,
    NodePolicyView, StoredNodePolicyPasskey, StoredPendingPasskeyEnrollment,
};

#[cfg(unix)]
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_STATE_AUDIT_ENTRIES: usize = 50;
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    resolved_passkeys: Vec<NodePolicyPasskeyEnrollmentView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    revoked_passkeys: Vec<NodePolicyPasskeyView>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn new_audit_id() -> String {
    let id = uuid::Uuid::new_v4();
    format!("pa_{}", hex::encode(&id.as_bytes()[..4]))
}

fn host_actor() -> String {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok()
        .map(|s| {
            s.chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect::<String>()
        })
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    match user {
        Some(u) => format!("host:{u}"),
        None => "host".to_owned(),
    }
}

pub fn help_text() -> &'static str {
    "usage: steve node policy <show|set|pending|approve|reject|passkeys> [options]\n\
     \n\
     commands:\n\
       show [--json]                           Show current execution policy, passkeys, and pending requests\n\
       set <key>=<value> [...] [--json]        Update one or more fields without touching others\n\
       pending [--json]                        List policy & passkey requests waiting for local confirmation\n\
       approve [<request_id>|--all]            Approve a pending policy or passkey request and activate live\n\
       reject  [<request_id>|--all]            Reject a pending policy or passkey request\n\
       passkeys list [--json]                  List enrolled policy passkeys and pending enrollments\n\
       passkeys revoke [<key_id>|--all]        Revoke enrolled passkey(s) immediately\n\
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

fn passkeys_path(home: &Path) -> PathBuf {
    home.join(NODE_POLICY_PASSKEYS_FILE)
}

fn passkey_requests_path(home: &Path) -> PathBuf {
    home.join(NODE_POLICY_PASSKEY_REQUESTS_FILE)
}

fn audit_path(home: &Path) -> PathBuf {
    home.join(NODE_POLICY_AUDIT_FILE)
}

fn read_strict_policy_file(path: &Path) -> Result<(NodePolicyView, bool)> {
    match std::fs::read(path) {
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

fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
    }
}

fn load_json_list<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>> {
    match read_optional_bytes(path)? {
        Some(bytes) => serde_json::from_slice::<Vec<T>>(&bytes)
            .with_context(|| format!("parsing {}", path.display())),
        None => Ok(Vec::new()),
    }
}

fn save_json_list<T: Serialize>(path: &Path, items: &[T], label: &str) -> Result<()> {
    let mut bytes =
        serde_json::to_vec_pretty(items).with_context(|| format!("encoding {label}"))?;
    bytes.push(b'\n');
    write_atomic_private(path, &bytes).with_context(|| format!("writing {}", path.display()))
}

fn append_audit_offline(home: &Path, entries: Vec<NodePolicyAuditEntry>) -> Result<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let path = audit_path(home);
    let mut existing = load_json_list::<NodePolicyAuditEntry>(&path).unwrap_or_default();
    for entry in entries {
        existing.insert(0, entry);
    }
    if existing.len() > NODE_POLICY_AUDIT_MAX_ENTRIES {
        existing.truncate(NODE_POLICY_AUDIT_MAX_ENTRIES);
    }
    save_json_list(&path, &existing, "policy audit")
}

fn try_ipc(home: &Path, rpc: &LocalPolicyRpc) -> Result<Option<LocalPolicyDecisionOutcome>> {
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

        let mut payload = serde_json::to_vec(rpc).context("encoding local policy RPC")?;
        payload.push(b'\n');
        stream
            .write_all(&payload)
            .context("writing local policy RPC")?;
        stream.flush().ok();

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .context("reading local policy RPC response")?;
        let resp: LocalPolicyRpcResponse =
            serde_json::from_slice(&raw).context("decoding local policy RPC response")?;
        match resp {
            LocalPolicyRpcResponse::Ok {
                state,
                resolved,
                resolved_passkeys,
                revoked_passkeys,
            } => Ok(Some(LocalPolicyDecisionOutcome {
                state,
                resolved,
                resolved_passkeys,
                revoked_passkeys,
            })),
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
    let pending_requests = match load_json_list::<NodePolicyRequestView>(&requests_path(home)) {
        Ok(list) => list
            .into_iter()
            .filter(|r| r.status == NodePolicyRequestStatus::Pending && r.expires_at > now)
            .collect(),
        Err(_) => Vec::new(),
    };
    let passkeys = match load_json_list::<StoredNodePolicyPasskey>(&passkeys_path(home)) {
        Ok(list) => list.into_iter().map(|k| k.meta).collect(),
        Err(_) => Vec::new(),
    };
    let pending_passkey_enrollments =
        match load_json_list::<StoredPendingPasskeyEnrollment>(&passkey_requests_path(home)) {
            Ok(list) => list
                .into_iter()
                .filter(|r| {
                    r.view.status == NodePolicyRequestStatus::Pending && r.view.expires_at > now
                })
                .map(|r| r.view)
                .collect(),
            Err(_) => Vec::new(),
        };
    let recent_audit = match load_json_list::<NodePolicyAuditEntry>(&audit_path(home)) {
        Ok(mut list) => {
            list.truncate(MAX_STATE_AUDIT_ENTRIES);
            list
        }
        Err(_) => Vec::new(),
    };
    Ok(NodePolicyState {
        policy,
        pending_requests,
        configurable: true,
        reload_error,
        passkey_supported: true,
        passkeys,
        pending_passkey_enrollments,
        recent_audit,
    })
}

#[derive(Debug, Clone, Copy)]
enum PendingTarget {
    Policy(usize),
    Passkey(usize),
}

fn select_pending_targets(
    active_pol: &[NodePolicyRequestView],
    active_pke: &[StoredPendingPasskeyEnrollment],
    request_id: Option<&str>,
    all: bool,
) -> Result<Vec<PendingTarget>> {
    if request_id.is_some() && all {
        bail!("cannot combine a specific <request_id> with --all");
    }
    let total = active_pol.len() + active_pke.len();
    if all {
        if total == 0 {
            bail!("no pending policy or passkey requests to process");
        }
        let mut out = Vec::with_capacity(total);
        out.extend((0..active_pol.len()).map(PendingTarget::Policy));
        out.extend((0..active_pke.len()).map(PendingTarget::Passkey));
        return Ok(out);
    }
    if let Some(id) = request_id {
        if let Some(idx) = active_pol.iter().position(|r| r.request_id == id) {
            return Ok(vec![PendingTarget::Policy(idx)]);
        }
        if let Some(idx) = active_pke.iter().position(|r| r.view.request_id == id) {
            return Ok(vec![PendingTarget::Passkey(idx)]);
        }
        bail!("pending policy request {id} not found");
    }
    match total {
        0 => bail!("no pending policy or passkey requests to process"),
        1 => {
            if !active_pol.is_empty() {
                Ok(vec![PendingTarget::Policy(0)])
            } else {
                Ok(vec![PendingTarget::Passkey(0)])
            }
        }
        n => bail!("{n} pending policy/passkey requests exist; specify <request_id> or pass --all"),
    }
}

fn resolve_decision_offline(
    home: &Path,
    request_id: Option<&str>,
    all: bool,
    approve: bool,
) -> Result<LocalPolicyDecisionOutcome> {
    let now = now_ms();
    let req_path = requests_path(home);
    let pke_path = passkey_requests_path(home);
    let loaded_pol = load_json_list::<NodePolicyRequestView>(&req_path)?;
    let loaded_pke = load_json_list::<StoredPendingPasskeyEnrollment>(&pke_path)?;

    let mut expired_ids = Vec::new();
    let mut active_pol = Vec::new();
    for r in loaded_pol {
        if r.status == NodePolicyRequestStatus::Pending && r.expires_at <= now {
            expired_ids.push(r.request_id);
        } else if r.status == NodePolicyRequestStatus::Pending {
            active_pol.push(r);
        }
    }
    let mut expired_pke_ids = Vec::new();
    let mut active_pke = Vec::new();
    for r in loaded_pke {
        if r.view.status == NodePolicyRequestStatus::Pending && r.view.expires_at <= now {
            expired_pke_ids.push(r.view.request_id);
        } else if r.view.status == NodePolicyRequestStatus::Pending {
            active_pke.push(r);
        }
    }
    if !expired_ids.is_empty() {
        save_json_list(&req_path, &active_pol, "policy requests")?;
    }
    if !expired_pke_ids.is_empty() {
        save_json_list(&pke_path, &active_pke, "pending policy passkey requests")?;
    }
    if let Some(id) = request_id
        && (expired_ids.iter().any(|e| e == id) || expired_pke_ids.iter().any(|e| e == id))
    {
        bail!("policy request {id} expired; submit a new request from the Hub");
    }

    let targets = select_pending_targets(&active_pol, &active_pke, request_id, all)?;
    let mut pol_indices = Vec::new();
    let mut pke_indices = Vec::new();
    for t in targets {
        match t {
            PendingTarget::Policy(idx) => pol_indices.push(idx),
            PendingTarget::Passkey(idx) => pke_indices.push(idx),
        }
    }

    let pk_path = passkeys_path(home);
    let mut enrolled = load_json_list::<StoredNodePolicyPasskey>(&pk_path)?;
    if approve && !pke_indices.is_empty() {
        if enrolled.len() + pke_indices.len() > NODE_POLICY_MAX_PASSKEYS {
            bail!("too many enrolled policy passkeys on this node");
        }
        for &idx in &pke_indices {
            let pending = &active_pke[idx];
            if enrolled.iter().any(|k| k.meta.id == pending.view.key_id) {
                bail!(
                    "passkey {} is already enrolled on this node",
                    pending.view.key_id
                );
            }
        }
    }

    let mut audit_entries = Vec::new();
    if approve && !pol_indices.is_empty() {
        let pol_path = policy_path(home);
        let (mut view, _) = read_strict_policy_file(&pol_path)?;
        for &idx in &pol_indices {
            let req = &active_pol[idx];
            let key = req.change.key();
            let from_v = view.value_str(key).to_owned();
            let dir = req.change.direction_from(&view);
            req.change.apply(&mut view);
            let to_v = view.value_str(key).to_owned();
            let action = match dir {
                NodePolicyChangeDirection::Widen => NodePolicyAuditAction::Relax,
                NodePolicyChangeDirection::Tighten | NodePolicyChangeDirection::NoOp => {
                    NodePolicyAuditAction::Tighten
                }
            };
            audit_entries.push(NodePolicyAuditEntry {
                id: new_audit_id(),
                at: now,
                action,
                path: NodePolicyAuditPath::HostApprove,
                actor: req.requested_by.clone().or_else(|| Some(host_actor())),
                passkey_id: None,
                passkey_label: None,
                passkey_fingerprint: None,
                key: Some(key),
                from_value: Some(from_v),
                to_value: Some(to_v),
                summary: Some(req.change.cli_assignment()),
            });
        }
        write_strict_policy_file(&pol_path, &view)?;
    }

    let new_status = if approve {
        NodePolicyRequestStatus::Approved
    } else {
        NodePolicyRequestStatus::Rejected
    };

    let mut resolved = Vec::with_capacity(pol_indices.len());
    if !pol_indices.is_empty() {
        let mut remaining = Vec::with_capacity(active_pol.len());
        for (idx, mut req) in active_pol.into_iter().enumerate() {
            if pol_indices.contains(&idx) {
                req.status = new_status;
                req.resolved_at = Some(now);
                resolved.push(req);
            } else {
                remaining.push(req);
            }
        }
        save_json_list(&req_path, &remaining, "policy requests")?;
    }

    let mut resolved_passkeys = Vec::with_capacity(pke_indices.len());
    if !pke_indices.is_empty() {
        let mut remaining_pke = Vec::with_capacity(active_pke.len());
        for (idx, mut pke) in active_pke.into_iter().enumerate() {
            if pke_indices.contains(&idx) {
                pke.view.status = new_status;
                pke.view.resolved_at = Some(now);
                if approve {
                    let meta = NodePolicyPasskeyView {
                        id: pke.view.key_id.clone(),
                        label: pke.view.label.clone(),
                        rp_id: pke.view.rp_id.clone(),
                        origin: pke.view.origin.clone(),
                        fingerprint: pke.view.fingerprint.clone(),
                        enrolled_by: pke.view.requested_by.clone(),
                        enrolled_at: now,
                        last_used_at: None,
                    };
                    audit_entries.push(NodePolicyAuditEntry {
                        id: new_audit_id(),
                        at: now,
                        action: NodePolicyAuditAction::PasskeyEnroll,
                        path: NodePolicyAuditPath::HostApprove,
                        actor: pke.view.requested_by.clone().or_else(|| Some(host_actor())),
                        passkey_id: Some(meta.id.clone()),
                        passkey_label: Some(meta.label.clone()),
                        passkey_fingerprint: Some(meta.fingerprint.clone()),
                        key: None,
                        from_value: None,
                        to_value: None,
                        summary: Some(format!("{} ({})", meta.label, meta.rp_id)),
                    });
                    enrolled.push(StoredNodePolicyPasskey {
                        meta,
                        passkey_json: pke.passkey_json,
                    });
                }
                resolved_passkeys.push(pke.view);
            } else {
                remaining_pke.push(pke);
            }
        }
        if approve {
            save_json_list(&pk_path, &enrolled, "policy passkeys")?;
        }
        save_json_list(&pke_path, &remaining_pke, "pending policy passkey requests")?;
    }

    append_audit_offline(home, audit_entries)?;

    Ok(LocalPolicyDecisionOutcome {
        state: offline_state(home)?,
        resolved,
        resolved_passkeys,
        revoked_passkeys: Vec::new(),
    })
}

fn revoke_passkeys_offline(
    home: &Path,
    key_id: Option<&str>,
    all: bool,
) -> Result<LocalPolicyDecisionOutcome> {
    if key_id.is_some() && all {
        bail!("cannot combine a specific <key_id> with --all");
    }
    let pk_path = passkeys_path(home);
    let mut enrolled = load_json_list::<StoredNodePolicyPasskey>(&pk_path)?;
    let indices: Vec<usize> = if all {
        if enrolled.is_empty() {
            bail!("no enrolled passkeys on this node");
        }
        (0..enrolled.len()).collect()
    } else if let Some(id) = key_id {
        let Some(idx) = enrolled.iter().position(|k| k.meta.id == id) else {
            bail!("enrolled passkey {id} not found");
        };
        vec![idx]
    } else {
        bail!("specify <key_id> or pass --all to revoke a passkey");
    };

    let now = now_ms();
    let actor = host_actor();
    let mut revoked = Vec::with_capacity(indices.len());
    let mut remaining = Vec::with_capacity(enrolled.len());
    for (idx, item) in enrolled.drain(..).enumerate() {
        if indices.contains(&idx) {
            revoked.push(item.meta);
        } else {
            remaining.push(item);
        }
    }
    save_json_list(&pk_path, &remaining, "policy passkeys")?;
    let audits = revoked
        .iter()
        .map(|meta| NodePolicyAuditEntry {
            id: new_audit_id(),
            at: now,
            action: NodePolicyAuditAction::PasskeyRevoke,
            path: NodePolicyAuditPath::HostCli,
            actor: Some(actor.clone()),
            passkey_id: Some(meta.id.clone()),
            passkey_label: Some(meta.label.clone()),
            passkey_fingerprint: Some(meta.fingerprint.clone()),
            key: None,
            from_value: None,
            to_value: None,
            summary: Some(format!("{} ({})", meta.label, meta.rp_id)),
        })
        .collect();
    append_audit_offline(home, audits)?;

    Ok(LocalPolicyDecisionOutcome {
        state: offline_state(home)?,
        resolved: Vec::new(),
        resolved_passkeys: Vec::new(),
        revoked_passkeys: revoked,
    })
}

fn parse_decision_args(args: &[String]) -> Result<(Option<String>, bool)> {
    let mut all = false;
    let mut request_id: Option<String> = None;
    for arg in args {
        if arg == "--all" {
            all = true;
        } else if arg.starts_with('-') {
            bail!("unknown option `{arg}` (expected <id> or --all)");
        } else if request_id.is_some() {
            bail!("unexpected argument `{arg}` (at most one <id> is allowed)");
        } else {
            request_id = Some(arg.clone());
        }
    }
    if request_id.is_some() && all {
        bail!("cannot combine a specific <id> with --all");
    }
    Ok((request_id, all))
}

fn on_off(v: bool) -> &'static str {
    if v { "on" } else { "off" }
}

fn format_remaining_secs(now: i64, expires_at: i64) -> String {
    let secs = ((expires_at - now).max(0) + 999) / 1000;
    if secs >= 60 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn print_passkeys(out: &PolicyCliOutput) {
    if out.state.passkeys.is_empty() {
        println!("passkeys = none");
        return;
    }
    println!("passkeys ({}):", out.state.passkeys.len());
    for pk in &out.state.passkeys {
        println!(
            "  {}  \"{}\"  {}  {}",
            pk.id, pk.label, pk.rp_id, pk.fingerprint
        );
        println!("    revoke: steve node policy passkeys revoke {}", pk.id);
    }
}

fn print_pending(out: &PolicyCliOutput) {
    let now = now_ms();
    if out.state.pending_requests.is_empty() && out.state.pending_passkey_enrollments.is_empty() {
        println!("pending_requests = none");
        return;
    }
    if !out.state.pending_requests.is_empty() {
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
    if !out.state.pending_passkey_enrollments.is_empty() {
        println!(
            "pending_passkey_enrollments ({}):",
            out.state.pending_passkey_enrollments.len()
        );
        for req in &out.state.pending_passkey_enrollments {
            let by = req
                .requested_by
                .as_deref()
                .map(|u| format!(" by {u}"))
                .unwrap_or_default();
            println!(
                "  {}  \"{}\"  {}  {}{}  (expires in {})",
                req.request_id,
                req.label,
                req.rp_id,
                req.fingerprint,
                by,
                format_remaining_secs(now, req.expires_at)
            );
            println!("    approve: steve node policy approve {}", req.request_id);
            println!("    reject:  steve node policy reject {}", req.request_id);
        }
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
    print_passkeys(out);
    print_pending(out);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputView {
    State,
    Pending,
    Passkeys,
}

fn empty_output(home: &Path) -> PolicyCliOutput {
    PolicyCliOutput {
        home: home.display().to_string(),
        policy_path: policy_path(home).display().to_string(),
        live: false,
        state: NodePolicyState::default(),
        resolved: Vec::new(),
        resolved_passkeys: Vec::new(),
        revoked_passkeys: Vec::new(),
    }
}

fn execute_command(
    home: &Path,
    args: Vec<String>,
) -> Result<(bool, PolicyCliOutput, bool, OutputView, i32)> {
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
        return Ok((json, empty_output(home), true, OutputView::State, 2));
    }

    let sub = rest[0].as_str();
    let tail = &rest[1..];
    if matches!(sub, "help" | "-h" | "--help")
        || tail.iter().any(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        return Ok((json, empty_output(home), true, OutputView::State, 0));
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
                Some(done) => (done.state, true),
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
                    resolved_passkeys: Vec::new(),
                    revoked_passkeys: Vec::new(),
                },
                false,
                OutputView::State,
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
                Some(done) => (done.state, true),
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
                    resolved_passkeys: Vec::new(),
                    revoked_passkeys: Vec::new(),
                },
                false,
                OutputView::Pending,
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
            let now = now_ms();
            let actor = host_actor();
            let mut audits = Vec::new();
            for ch in &changes {
                let key = ch.key();
                let from_v = view.value_str(key).to_owned();
                let dir = ch.direction_from(&view);
                ch.apply(&mut view);
                let to_v = view.value_str(key).to_owned();
                if dir != NodePolicyChangeDirection::NoOp {
                    let action = match dir {
                        NodePolicyChangeDirection::Widen => NodePolicyAuditAction::Relax,
                        NodePolicyChangeDirection::Tighten | NodePolicyChangeDirection::NoOp => {
                            NodePolicyAuditAction::Tighten
                        }
                    };
                    audits.push(NodePolicyAuditEntry {
                        id: new_audit_id(),
                        at: now,
                        action,
                        path: NodePolicyAuditPath::HostCli,
                        actor: Some(actor.clone()),
                        passkey_id: None,
                        passkey_label: None,
                        passkey_fingerprint: None,
                        key: Some(key),
                        from_value: Some(from_v),
                        to_value: Some(to_v),
                        summary: Some(ch.cli_assignment()),
                    });
                }
            }
            write_strict_policy_file(&pol_path, &view)?;
            append_audit_offline(home, audits)?;

            // Prune matching pending proposals when offline too so disk state stays consistent.
            let req_path = requests_path(home);
            if let Ok(mut pending) = load_json_list::<NodePolicyRequestView>(&req_path) {
                let before = pending.len();
                pending.retain(|r| {
                    r.status == NodePolicyRequestStatus::Pending
                        && r.expires_at > now
                        && !r.change.matches(&view)
                });
                if pending.len() != before {
                    save_json_list(&req_path, &pending, "policy requests")?;
                }
            }

            let (state, live) = match try_ipc(home, &LocalPolicyRpc::Reload)? {
                Some(done) => (done.state, true),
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
                    resolved_passkeys: Vec::new(),
                    revoked_passkeys: Vec::new(),
                },
                false,
                OutputView::State,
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
            let (done, live) = match try_ipc(home, &rpc)? {
                Some(done) => (done, true),
                None => (
                    resolve_decision_offline(home, request_id.as_deref(), all, approve)?,
                    false,
                ),
            };
            Ok((
                json,
                PolicyCliOutput {
                    home: home_str,
                    policy_path: pol_path_str,
                    live,
                    state: done.state,
                    resolved: done.resolved,
                    resolved_passkeys: done.resolved_passkeys,
                    revoked_passkeys: done.revoked_passkeys,
                },
                false,
                OutputView::State,
                0,
            ))
        }
        "passkeys" => {
            let action = tail.first().map(String::as_str).unwrap_or("list");
            match action {
                "list" => {
                    if tail.len() > 1 {
                        bail!("unexpected argument `{}` for `passkeys list`", tail[1]);
                    }
                    let (state, live) = match try_ipc(home, &LocalPolicyRpc::Show)? {
                        Some(done) => (done.state, true),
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
                            resolved_passkeys: Vec::new(),
                            revoked_passkeys: Vec::new(),
                        },
                        false,
                        OutputView::Passkeys,
                        0,
                    ))
                }
                "revoke" => {
                    let (key_id, all) = parse_decision_args(&tail[1..])?;
                    if key_id.is_none() && !all {
                        bail!(
                            "specify <key_id> or --all (for example `steve node policy passkeys revoke --all`)"
                        );
                    }
                    let rpc = LocalPolicyRpc::RevokePasskey {
                        key_id: key_id.clone(),
                        all,
                    };
                    let (done, live) = match try_ipc(home, &rpc)? {
                        Some(done) => (done, true),
                        None => (
                            revoke_passkeys_offline(home, key_id.as_deref(), all)?,
                            false,
                        ),
                    };
                    Ok((
                        json,
                        PolicyCliOutput {
                            home: home_str,
                            policy_path: pol_path_str,
                            live,
                            state: done.state,
                            resolved: Vec::new(),
                            resolved_passkeys: Vec::new(),
                            revoked_passkeys: done.revoked_passkeys,
                        },
                        false,
                        OutputView::Passkeys,
                        0,
                    ))
                }
                other => bail!("unknown passkeys subcommand `{other}`; expected list or revoke"),
            }
        }
        other => bail!(
            "unknown policy subcommand `{other}`; expected one of: show, set, pending, approve, reject, passkeys"
        ),
    }
}

/// Entrypoint for `steve node policy ...` and `steve-node policy ...`.
pub fn run_command(home: &Path, args: Vec<String>) -> Result<i32> {
    let (json, out, is_help, view, code) = execute_command(home, args)?;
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
    if !out.resolved_passkeys.is_empty() {
        let verb = if out
            .resolved_passkeys
            .first()
            .is_some_and(|r| r.status == NodePolicyRequestStatus::Approved)
        {
            "approved"
        } else {
            "rejected"
        };
        for req in &out.resolved_passkeys {
            println!(
                "{verb} {} (passkey {} · {} · {})",
                req.request_id, req.label, req.rp_id, req.fingerprint
            );
        }
    }
    for pk in &out.revoked_passkeys {
        println!("revoked {} (passkey {} · {})", pk.id, pk.label, pk.rp_id);
    }
    match view {
        OutputView::Pending => print_pending(&out),
        OutputView::Passkeys => {
            print_passkeys(&out);
            if !out.state.pending_passkey_enrollments.is_empty() {
                print_pending(&out);
            }
        }
        OutputView::State => print_state(&out),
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

        let (json, out, is_help, _, code) = execute_command(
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
        assert_eq!(out.state.recent_audit.len(), 1);
        assert_eq!(
            out.state.recent_audit[0].action,
            NodePolicyAuditAction::Relax
        );
        assert_eq!(out.state.recent_audit[0].path, NodePolicyAuditPath::HostCli);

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

        let (_, show_out, _, _, show_code) =
            execute_command(dir.path(), vec!["show".into()]).unwrap();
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
        save_json_list(&requests_path(dir.path()), &requests, "policy requests").unwrap();

        let err =
            execute_command(dir.path(), vec!["approve".into(), "pol_old".into()]).unwrap_err();
        assert!(err.to_string().contains("expired"));

        // Approve pol_exec while offline
        let (_, approved, _, _, code) =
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
        let (_, rejected, _, _, code) = execute_command(dir.path(), vec!["reject".into()]).unwrap();
        assert_eq!(code, 0);
        assert!(!rejected.state.policy.jobs);
        assert!(rejected.state.pending_requests.is_empty());
        assert_eq!(rejected.resolved.len(), 1);
        assert_eq!(
            rejected.resolved[0].status,
            NodePolicyRequestStatus::Rejected
        );
    }

    #[test]
    fn offline_passkey_enrollment_approve_reject_and_revoke() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_ms();
        let pending = vec![
            StoredPendingPasskeyEnrollment {
                view: NodePolicyPasskeyEnrollmentView {
                    request_id: "pke_one".into(),
                    key_id: "npk_one".into(),
                    label: "MacBook Touch ID".into(),
                    rp_id: "steve.example.dev".into(),
                    origin: "https://steve.example.dev".into(),
                    fingerprint: "sha256:0123456789abcdef".into(),
                    status: NodePolicyRequestStatus::Pending,
                    requested_by: Some("usr_1".into()),
                    created_at: now - 1000,
                    expires_at: now + 60_000,
                    resolved_at: None,
                },
                passkey_json: "{}".into(),
            },
            StoredPendingPasskeyEnrollment {
                view: NodePolicyPasskeyEnrollmentView {
                    request_id: "pke_two".into(),
                    key_id: "npk_two".into(),
                    label: "iPhone".into(),
                    rp_id: "steve.example.dev".into(),
                    origin: "https://steve.example.dev".into(),
                    fingerprint: "sha256:fedcba9876543210".into(),
                    status: NodePolicyRequestStatus::Pending,
                    requested_by: Some("usr_1".into()),
                    created_at: now - 1000,
                    expires_at: now + 60_000,
                    resolved_at: None,
                },
                passkey_json: "{}".into(),
            },
        ];
        save_json_list(
            &passkey_requests_path(dir.path()),
            &pending,
            "pending policy passkey requests",
        )
        .unwrap();

        let (_, pending_out, _, _, code) =
            execute_command(dir.path(), vec!["pending".into()]).unwrap();
        assert_eq!(code, 0);
        assert_eq!(pending_out.state.pending_passkey_enrollments.len(), 2);

        let (_, approved, _, _, code) =
            execute_command(dir.path(), vec!["approve".into(), "pke_one".into()]).unwrap();
        assert_eq!(code, 0);
        assert_eq!(approved.resolved_passkeys.len(), 1);
        assert_eq!(
            approved.resolved_passkeys[0].status,
            NodePolicyRequestStatus::Approved
        );
        assert_eq!(approved.state.passkeys.len(), 1);
        assert_eq!(approved.state.passkeys[0].id, "npk_one");
        assert_eq!(approved.state.pending_passkey_enrollments.len(), 1);
        assert_eq!(
            approved.state.recent_audit[0].action,
            NodePolicyAuditAction::PasskeyEnroll
        );

        let (_, rejected, _, _, code) =
            execute_command(dir.path(), vec!["reject".into(), "pke_two".into()]).unwrap();
        assert_eq!(code, 0);
        assert_eq!(rejected.resolved_passkeys.len(), 1);
        assert_eq!(
            rejected.resolved_passkeys[0].status,
            NodePolicyRequestStatus::Rejected
        );
        assert!(rejected.state.pending_passkey_enrollments.is_empty());

        let (_, listed, _, _, code) =
            execute_command(dir.path(), vec!["passkeys".into(), "list".into()]).unwrap();
        assert_eq!(code, 0);
        assert_eq!(listed.state.passkeys.len(), 1);

        let (_, revoked, _, _, code) = execute_command(
            dir.path(),
            vec!["passkeys".into(), "revoke".into(), "npk_one".into()],
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(revoked.revoked_passkeys.len(), 1);
        assert!(revoked.state.passkeys.is_empty());
        assert_eq!(
            revoked.state.recent_audit[0].action,
            NodePolicyAuditAction::PasskeyRevoke
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [
                passkeys_path(dir.path()),
                passkey_requests_path(dir.path()),
                audit_path(dir.path()),
            ] {
                let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "file mode for {}", p.display());
            }
        }
    }
}
