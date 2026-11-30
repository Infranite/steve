//! Non-interactive CLI Device Flow login runner bounded by `PolicyCeiling::exec`.
//!
//! Only safe Device Flow verification URLs (`https://...`) and short dashed user codes are
//! surfaced to the Hub; raw CLI output and tokens are never stored or forwarded.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use steve_node_api::{
    ApiResult, Code, Error, HarnessLoginSession, HarnessLoginState, OperationId, Timestamp,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;

use crate::{Inner, history, now};

/// Maximum wall-clock lifetime of a single interactive Device Flow CLI login (5 minutes).
const LOGIN_FLOW_TIMEOUT: Duration = Duration::from_secs(300);
/// Upper bound on captured stdout/stderr bytes scanned for a verification URL and user code.
const MAX_LOGIN_OUTPUT_BYTES: usize = 64 * 1024;
/// Maximum tracked finished/cancelled login records kept in memory per Node.
const MAX_RETAINED_SESSIONS: usize = 32;

struct Entry {
    session: HarnessLoginSession,
    cancel: Arc<Notify>,
}

#[derive(Default)]
pub(crate) struct LoginFlowManager {
    entries: Mutex<HashMap<OperationId, Entry>>,
}

impl LoginFlowManager {
    pub(crate) fn active_for_harness(&self, tool_id: &str) -> Option<HarnessLoginSession> {
        let map = self.entries.lock().unwrap();
        map.values()
            .find(|e| {
                e.session.harness.as_str() == tool_id
                    && matches!(
                        e.session.state,
                        HarnessLoginState::Starting | HarnessLoginState::AwaitingUser
                    )
            })
            .map(|e| e.session.clone())
    }

    pub(crate) fn status(&self, op: &OperationId) -> ApiResult<HarnessLoginSession> {
        self.entries
            .lock()
            .unwrap()
            .get(op)
            .map(|e| e.session.clone())
            .ok_or_else(|| Error::new(Code::NotFound, "unknown harness login operation"))
    }

    pub(crate) fn cancel(&self, op: &OperationId) -> ApiResult<HarnessLoginSession> {
        let mut map = self.entries.lock().unwrap();
        let entry = map
            .get_mut(op)
            .ok_or_else(|| Error::new(Code::NotFound, "unknown harness login operation"))?;
        if matches!(
            entry.session.state,
            HarnessLoginState::Starting | HarnessLoginState::AwaitingUser
        ) {
            entry.session.state = HarnessLoginState::Cancelled;
            entry.session.message = Some("cancelled".into());
            entry.cancel.notify_waiters();
        }
        Ok(entry.session.clone())
    }
}

pub(crate) fn resolve_cli_binary(
    cfg: &steve_acp::AcpConfig,
    discovery: Option<&history::DiscoveryConfig>,
    tool_id: &str,
) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH");
    if let Some(bin) = cfg
        .discovery_binaries(|k| std::env::var_os(k), path_env.as_deref())
        .get(tool_id)
        && steve_acp::is_executable_file(bin)
    {
        return Some(bin.to_path_buf());
    }
    if let Some(bin) = discovery.and_then(|d| d.binaries.get(tool_id))
        && steve_acp::is_executable_file(bin)
    {
        return Some(bin.to_path_buf());
    }
    let builtin = steve_harness_spec::builtin(tool_id)?;
    for name in builtin
        .detect_bins
        .iter()
        .copied()
        .chain(std::iter::once(builtin.cli_bin))
    {
        if let Some(found) = steve_acp::which_in(name, path_env.as_deref()) {
            return Some(found);
        }
    }
    None
}

pub(crate) async fn start(inner: &Arc<Inner>, harness: &str) -> ApiResult<HarnessLoginSession> {
    inner.cfg.ceiling.check_exec()?;
    if let Some(existing) = inner.harness_logins.active_for_harness(harness) {
        return Ok(existing);
    }
    let spec = inner.cfg.acp.adapter_spec(harness);
    let args = spec
        .properties
        .login_cli
        .filter(|c| !c.device_flow_args.is_empty())
        .map(|c| c.device_flow_args)
        .ok_or_else(|| {
            Error::new(
                Code::Unsupported,
                "this tool does not support device-code sign-in over RPC",
            )
        })?;
    let discovery = inner.discovery.read().ok().and_then(|g| g.clone());
    let bin =
        resolve_cli_binary(&inner.cfg.acp, discovery.as_deref(), harness).ok_or_else(|| {
            Error::new(
                Code::Unavailable,
                "the CLI binary for this tool was not found on this node",
            )
        })?;
    start_command(inner, harness.to_owned(), bin, args)
}

pub(crate) fn start_command(
    inner: &Arc<Inner>,
    harness: String,
    bin: PathBuf,
    args: Vec<String>,
) -> ApiResult<HarnessLoginSession> {
    inner.cfg.ceiling.check_exec()?;
    if let Some(existing) = inner.harness_logins.active_for_harness(&harness) {
        return Ok(existing);
    }
    let n = inner
        .cache_n
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let op = OperationId::new(format!("hlogin_{}_{n}", now()))
        .map_err(|e| Error::new(Code::Internal, format!("login op id: {e}")))?;
    let expires_at = now() + (LOGIN_FLOW_TIMEOUT.as_millis() as i64);
    let initial = HarnessLoginSession {
        operation: op.clone(),
        harness,
        state: HarnessLoginState::Starting,
        verification_url: None,
        user_code: None,
        expires_at: Some(Timestamp(expires_at)),
        message: None,
    };

    let mut cmd = Command::new(&bin);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        Error::new(
            Code::Unavailable,
            format!("failed to start device-code sign-in command: {e}"),
        )
    })?;

    let cancel = Arc::new(Notify::new());
    {
        let mut map = inner.harness_logins.entries.lock().unwrap();
        if map.len() >= MAX_RETAINED_SESSIONS {
            let stale: Vec<OperationId> = map
                .iter()
                .filter(|(_, e)| {
                    !matches!(
                        e.session.state,
                        HarnessLoginState::Starting | HarnessLoginState::AwaitingUser
                    )
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in stale {
                map.remove(&k);
                if map.len() < MAX_RETAINED_SESSIONS {
                    break;
                }
            }
        }
        map.insert(
            op.clone(),
            Entry {
                session: initial.clone(),
                cancel: cancel.clone(),
            },
        );
    }

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mgr_inner = inner.clone();
    let op_task = op.clone();
    tokio::spawn(async move {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(32);
        if let Some(out) = stdout {
            let t = tx.clone();
            tokio::spawn(async move {
                read_stream_lines(out, t).await;
            });
        }
        if let Some(err) = stderr {
            let t = tx.clone();
            tokio::spawn(async move {
                read_stream_lines(err, t).await;
            });
        }
        drop(tx);

        let deadline = tokio::time::sleep(LOGIN_FLOW_TIMEOUT);
        tokio::pin!(deadline);
        let mut child_done = false;
        let mut exit_ok: Option<bool> = None;
        let mut exit_code: Option<i32> = None;

        loop {
            tokio::select! {
                _ = cancel.notified() => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    break;
                }
                _ = &mut deadline => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    let mut map = mgr_inner.harness_logins.entries.lock().unwrap();
                    if let Some(entry) = map.get_mut(&op_task)
                        && matches!(
                            entry.session.state,
                            HarnessLoginState::Starting | HarnessLoginState::AwaitingUser
                        )
                    {
                        entry.session.state = HarnessLoginState::Failed;
                        entry.session.message = Some("device-code sign-in timed out after 300s".into());
                    }
                    break;
                }
                maybe_line = rx.recv() => {
                    match maybe_line {
                        Some(line) => {
                            let (url, code) = parse_device_flow_line(&line);
                            if url.is_some() || code.is_some() {
                                let mut map = mgr_inner.harness_logins.entries.lock().unwrap();
                                if let Some(entry) = map.get_mut(&op_task) {
                                    if let Some(u) = url {
                                        entry.session.verification_url = Some(u);
                                    }
                                    if let Some(c) = code {
                                        entry.session.user_code = Some(c);
                                    }
                                    if entry.session.state == HarnessLoginState::Starting {
                                        entry.session.state = HarnessLoginState::AwaitingUser;
                                    }
                                }
                            }
                        }
                        None if child_done => {
                            finalize_exit(&mgr_inner, &op_task, exit_ok.unwrap_or(false), exit_code).await;
                            break;
                        }
                        None => {
                            if let Ok(status) = child.wait().await {
                                finalize_exit(&mgr_inner, &op_task, status.success(), status.code()).await;
                            }
                            break;
                        }
                    }
                }
                status = child.wait(), if !child_done => {
                    child_done = true;
                    match status {
                        Ok(s) => {
                            exit_ok = Some(s.success());
                            exit_code = s.code();
                        }
                        Err(_) => {
                            exit_ok = Some(false);
                        }
                    }
                }
            }
        }
    });

    Ok(initial)
}

async fn finalize_exit(inner: &Inner, op: &OperationId, success: bool, code: Option<i32>) {
    let was_cancelled = {
        let mut map = inner.harness_logins.entries.lock().unwrap();
        let Some(entry) = map.get_mut(op) else {
            return;
        };
        if entry.session.state == HarnessLoginState::Cancelled {
            true
        } else {
            if success {
                entry.session.state = HarnessLoginState::Succeeded;
                entry.session.message = Some("sign-in completed".into());
            } else {
                entry.session.state = HarnessLoginState::Failed;
                entry.session.message = Some(match code {
                    Some(c) => format!("sign-in command exited with status {c}"),
                    None => "sign-in command failed".into(),
                });
            }
            false
        }
    };
    if !was_cancelled && success {
        inner.adapter_probes.forget().await;
        inner.probes.forget().await;
    }
}

async fn read_stream_lines<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    tx: tokio::sync::mpsc::Sender<String>,
) {
    let mut lines = BufReader::new(reader).lines();
    let mut total_bytes = 0usize;
    while let Ok(Some(line)) = lines.next_line().await {
        total_bytes = total_bytes.saturating_add(line.len());
        if total_bytes > MAX_LOGIN_OUTPUT_BYTES {
            break;
        }
        if tx.send(line).await.is_err() {
            break;
        }
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Extracts a safe `https://` verification URL and dashed user code from a single CLI output line.
pub(crate) fn parse_device_flow_line(line: &str) -> (Option<String>, Option<String>) {
    let clean = strip_ansi(line);
    let mut found_url: Option<String> = None;
    let mut found_code: Option<String> = None;

    for raw in clean.split_whitespace() {
        let token = raw.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | '.'
            )
        });
        if found_url.is_none()
            && token.starts_with("https://")
            && token.len() > "https://".len()
            && !token.contains("token=")
        {
            found_url = Some(token.to_owned());
            continue;
        }
        if found_code.is_none() && is_device_user_code(token) {
            found_code = Some(token.to_owned());
        }
    }
    (found_url, found_code)
}

fn is_device_user_code(token: &str) -> bool {
    let Some((left, right)) = token.split_once('-') else {
        return false;
    };
    if right.contains('-') {
        return false;
    }
    if !(3..=6).contains(&left.len()) || !(3..=6).contains(&right.len()) {
        return false;
    }
    let valid_part = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    };
    if !valid_part(left) || !valid_part(right) {
        return false;
    }
    // Reject bare four-digit year pairs like "2026-1130".
    if left.len() == 4 && left.starts_with("20") && left.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parses_device_flow_url_and_code_ignoring_ansi_and_tokens() {
        let line = "\x1b[32mOpen https://auth.example.test/device and enter code WDJB-MJHT\x1b[0m";
        let (url, code) = parse_device_flow_line(line);
        assert_eq!(url.as_deref(), Some("https://auth.example.test/device"));
        assert_eq!(code.as_deref(), Some("WDJB-MJHT"));

        let noisy = "token=secret_123_abc 2026-1130 ok";
        assert_eq!(parse_device_flow_line(noisy), (None, None));
    }

    #[tokio::test]
    async fn device_flow_respects_exec_ceiling_streams_code_and_supports_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let node_id = steve_node_api::NodeId::new("login-test").unwrap();

        let acp_denied = steve_acp::AcpConfig {
            adapters: HashMap::new(),
            declared: HashMap::new(),
            node: "node".into(),
            claude_executable: "/usr/bin/false".into(),
            claude_config_dir: None,
            steve_home: dir.path().join("steve"),
            codex_home: dir.path().join("codex"),
            user_home: dir.path().to_path_buf(),
            version: "test".into(),
        };
        let denied_node = crate::LocalNode::open(crate::NodeConfig {
            node: node_id.clone(),
            home: dir.path().join("denied-home"),
            acp: acp_denied.clone(),
            roots: vec![],
            capacity: steve_node_api::Capacity {
                sessions: 4,
                jobs: 2,
                execs: 2,
            },
            storage: crate::Storage::default(),
            ceiling: crate::PolicyCeiling {
                exec: false,
                ..crate::PolicyCeiling::default()
            },
        })
        .unwrap();
        let denied_err = start_command(
            &denied_node.0,
            "codex".into(),
            PathBuf::from("/usr/bin/true"),
            vec![],
        )
        .unwrap_err();
        assert_eq!(denied_err.code, Code::Forbidden);

        let script = dir.path().join("fake-login.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'Visit https://auth.example.test/activate'\necho 'Code: 94KF-TQ2M'\nsleep 0.05\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let allowed_node = crate::LocalNode::open(crate::NodeConfig {
            node: node_id,
            home: dir.path().join("allowed-home"),
            acp: acp_denied,
            roots: vec![],
            capacity: steve_node_api::Capacity {
                sessions: 4,
                jobs: 2,
                execs: 2,
            },
            storage: crate::Storage::default(),
            ceiling: crate::PolicyCeiling::unlimited(),
        })
        .unwrap();

        let session = start_command(&allowed_node.0, "codex".into(), script, vec![]).unwrap();
        let mut final_snap = session.clone();
        for _ in 0..40 {
            final_snap = allowed_node
                .0
                .harness_logins
                .status(&session.operation)
                .unwrap();
            if final_snap.state == HarnessLoginState::Succeeded {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(final_snap.state, HarnessLoginState::Succeeded);
        assert_eq!(
            final_snap.verification_url.as_deref(),
            Some("https://auth.example.test/activate")
        );
        assert_eq!(final_snap.user_code.as_deref(), Some("94KF-TQ2M"));

        // Long-running command cancelled before completion
        let sleeper = dir.path().join("sleep-login.sh");
        std::fs::write(&sleeper, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&sleeper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cancel_sess =
            start_command(&allowed_node.0, "kimi-code".into(), sleeper, vec![]).unwrap();
        let cancelled = allowed_node
            .0
            .harness_logins
            .cancel(&cancel_sess.operation)
            .unwrap();
        assert_eq!(cancelled.state, HarnessLoginState::Cancelled);
    }
}
