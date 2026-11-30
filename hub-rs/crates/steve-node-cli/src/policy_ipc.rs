//! Host-local policy IPC socket (`<STEVE_HOME>/node/policy/policy.sock`) and optional
//! best-effort macOS notification when a Hub submits a policy change proposal.
//!
//! Security boundary:
//! - Only the Unix user matching `geteuid()` may connect to `policy.sock`.
//! - `MacOsPolicyNotifier` only surfaces a notification banner telling the user to run
//!   `steve node policy approve <id>`; it never approves or modifies `policy.json`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use steve_node::{LocalNode, PolicyNotifier};
use steve_node_api::{
    Code, LocalPolicyRpc, LocalPolicyRpcResponse, NODE_POLICY_SOCKET, NodePolicyAuditAction,
    NodePolicyAuditEntry, NodePolicyAuditPath, NodePolicyPasskeyEnrollmentView,
    NodePolicyRequestView,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

const MAX_IPC_REQUEST_BYTES: usize = 16 * 1024;
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(target_os = "macos")]
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(3);

/// Guard holding the background policy IPC listener task; removes the socket on drop.
pub struct PolicySocket {
    path: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl PolicySocket {
    pub fn start(steve_home: &Path, node: LocalNode) -> Result<Self> {
        #[cfg(not(unix))]
        {
            let _ = (steve_home, node);
            anyhow::bail!("local policy IPC socket is only supported on unix platforms");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};

            let path = steve_home.join(NODE_POLICY_SOCKET);
            if let Some(parent) = path.parent() {
                if !parent.exists() {
                    std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)
                        .context("create local policy IPC directory")?;
                }
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                    .context("secure local policy IPC directory")?;
            }
            if let Ok(meta) = path.symlink_metadata() {
                ensure!(
                    meta.file_type().is_socket() && meta.uid() == unsafe { libc::getuid() },
                    "policy endpoint is not an owned socket"
                );
                std::fs::remove_file(&path)?;
            }
            let listener = UnixListener::bind(&path).context("bind local policy IPC socket")?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .context("secure local policy IPC socket")?;
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let node = node.clone();
                    tokio::spawn(async move {
                        handle_client(stream, node).await;
                    });
                }
            });
            Ok(Self { path, task })
        }
    }
}

impl Drop for PolicySocket {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(unix)]
async fn handle_client(mut stream: UnixStream, node: LocalNode) {
    let Ok(cred) = stream.peer_cred() else {
        metrics::counter!(
            "steve_security_refusals_total",
            "boundary" => "policy_ipc",
            "reason" => "peer_cred_unavailable"
        )
        .increment(1);
        return;
    };
    let euid = unsafe { libc::geteuid() };
    if cred.uid() != euid {
        metrics::counter!(
            "steve_security_refusals_total",
            "boundary" => "policy_ipc",
            "reason" => "uid_mismatch"
        )
        .increment(1);
        return;
    }

    let mut buf = Vec::with_capacity(512);
    let read_res = tokio::time::timeout(IPC_IO_TIMEOUT, async {
        let mut chunk = [0u8; 1024];
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            if buf.len() + n > MAX_IPC_REQUEST_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "policy IPC request too large",
                ));
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.contains(&b'\n') {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await;

    let response = match read_res {
        Ok(Ok(())) => match serde_json::from_slice::<LocalPolicyRpc>(&buf) {
            Ok(req) => dispatch(&node, req),
            Err(e) => LocalPolicyRpcResponse::Error {
                code: Code::Invalid,
                message: format!("invalid policy IPC request: {e}"),
            },
        },
        Ok(Err(e)) => LocalPolicyRpcResponse::Error {
            code: Code::Invalid,
            message: format!("reading policy IPC request: {e}"),
        },
        Err(_) => LocalPolicyRpcResponse::Error {
            code: Code::Timeout,
            message: "timed out reading policy IPC request".into(),
        },
    };

    if let Ok(mut bytes) = serde_json::to_vec(&response) {
        bytes.push(b'\n');
        let _ = tokio::time::timeout(IPC_IO_TIMEOUT, stream.write_all(&bytes)).await;
    }
}

fn dispatch(node: &LocalNode, req: LocalPolicyRpc) -> LocalPolicyRpcResponse {
    let from_done = |done: steve_node_api::LocalPolicyDecisionOutcome| LocalPolicyRpcResponse::Ok {
        state: done.state,
        resolved: done.resolved,
        resolved_passkeys: done.resolved_passkeys,
        revoked_passkeys: done.revoked_passkeys,
    };
    let from_err = |e: steve_node_api::Error| LocalPolicyRpcResponse::Error {
        code: e.code,
        message: e.safe_detail,
    };
    match req {
        LocalPolicyRpc::Show => LocalPolicyRpcResponse::Ok {
            state: node.policy_state(),
            resolved: Vec::new(),
            resolved_passkeys: Vec::new(),
            revoked_passkeys: Vec::new(),
        },
        LocalPolicyRpc::Reload => LocalPolicyRpcResponse::Ok {
            state: node.reload_policy_now(),
            resolved: Vec::new(),
            resolved_passkeys: Vec::new(),
            revoked_passkeys: Vec::new(),
        },
        LocalPolicyRpc::Approve { request_id, all } => node
            .approve_policy_request_local(request_id.as_deref(), all)
            .map(from_done)
            .unwrap_or_else(from_err),
        LocalPolicyRpc::Reject { request_id, all } => node
            .reject_policy_request_local(request_id.as_deref(), all)
            .map(from_done)
            .unwrap_or_else(from_err),
        LocalPolicyRpc::RevokePasskey { key_id, all } => node
            .revoke_policy_passkey_local(key_id.as_deref(), all)
            .map(from_done)
            .unwrap_or_else(from_err),
    }
}

/// Returns the platform default policy notifier for `steve-node run`.
pub fn default_notifier() -> Option<Arc<dyn PolicyNotifier>> {
    #[cfg(target_os = "macos")]
    {
        Some(Arc::new(MacOsPolicyNotifier))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(Arc::new(LogPolicyNotifier))
    }
}

fn log_applied_change(entry: &NodePolicyAuditEntry) {
    if entry.action == NodePolicyAuditAction::Relax && entry.path == NodePolicyAuditPath::WebPasskey
    {
        let key = entry.key.map(|k| k.as_str()).unwrap_or("unknown");
        let from_v = entry.from_value.as_deref().unwrap_or("?");
        let to_v = entry.to_value.as_deref().unwrap_or("?");
        let passkey = entry.passkey_label.as_deref().unwrap_or("unknown");
        let fp = entry.passkey_fingerprint.as_deref().unwrap_or("-");
        let actor = entry.actor.as_deref().unwrap_or("-");
        tracing::warn!(
            actor,
            key,
            from = from_v,
            to = to_v,
            passkey,
            fingerprint = fp,
            revert = %format!("steve node policy set {key}={from_v}"),
            "execution policy relaxed via WebAuthn passkey"
        );
    }
}

#[cfg(not(target_os = "macos"))]
pub struct LogPolicyNotifier;

#[cfg(not(target_os = "macos"))]
impl PolicyNotifier for LogPolicyNotifier {
    fn notify_request(&self, _req: &NodePolicyRequestView) {}

    fn notify_applied(&self, entry: &NodePolicyAuditEntry) {
        log_applied_change(entry);
    }
}

#[cfg(target_os = "macos")]
pub struct MacOsPolicyNotifier;

#[cfg(target_os = "macos")]
fn sanitize_notification_text(s: &str, max_chars: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

#[cfg(target_os = "macos")]
fn console_owned_by_current_user() -> bool {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata("/dev/console") {
        Ok(meta) => meta.uid() == unsafe { libc::getuid() },
        Err(_) => false,
    }
}

#[cfg(target_os = "macos")]
fn send_macos_notification(title: &str, subtitle: &str, body: &str) {
    if std::env::var("STEVE_NODE_NOTIFY").as_deref() == Ok("0") || !console_owned_by_current_user()
    {
        return;
    }
    let title = sanitize_notification_text(title, 80);
    let subtitle = sanitize_notification_text(subtitle, 100);
    let body = sanitize_notification_text(body, 160);
    let run = move || {
        let mut cmd = std::process::Command::new("/usr/bin/osascript");
        cmd.args([
            "-e",
            "on run argv\n  display notification (item 2 of argv) with title (item 1 of argv) subtitle (item 3 of argv)\nend run",
            "--",
            &title,
            &body,
            &subtitle,
        ]);
        let _ = steve_runtime::process::run_bounded(
            &mut cmd,
            "osascript",
            steve_runtime::process::BoundedOptions::capture("policy_notify", NOTIFY_TIMEOUT),
        );
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(run);
    } else {
        run();
    }
}

#[cfg(target_os = "macos")]
impl PolicyNotifier for MacOsPolicyNotifier {
    fn notify_request(&self, req: &NodePolicyRequestView) {
        send_macos_notification(
            "Steve Node 执行策略变更申请",
            &format!("申请变更: {}", req.change.cli_assignment()),
            &format!(
                "请在宿主机运行: steve node policy approve {}",
                req.request_id
            ),
        );
    }

    fn notify_passkey_enrollment(&self, req: &NodePolicyPasskeyEnrollmentView) {
        send_macos_notification(
            "Steve Node 通行密钥登记申请",
            &format!("密钥: {} ({})", req.label, req.fingerprint),
            &format!(
                "请在宿主机运行: steve node policy approve {}",
                req.request_id
            ),
        );
    }

    fn notify_applied(&self, entry: &NodePolicyAuditEntry) {
        log_applied_change(entry);
        if entry.action == NodePolicyAuditAction::Relax
            && entry.path == NodePolicyAuditPath::WebPasskey
            && let (Some(key), Some(from_v), Some(to_v)) = (
                entry.key,
                entry.from_value.as_deref(),
                entry.to_value.as_deref(),
            )
        {
            let passkey = entry.passkey_label.as_deref().unwrap_or("通行密钥");
            send_macos_notification(
                "Steve Node 执行策略已放开",
                &format!("实际改动: {} {} -> {}", key.as_str(), from_v, to_v),
                &format!(
                    "验证密钥: {} · 如非本人操作请执行: steve node policy set {}={}",
                    passkey,
                    key.as_str(),
                    from_v
                ),
            );
        }
    }
}
