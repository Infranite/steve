//! Node-side headless Device Flow CLI login (`Discovery::{start,status,cancel}_harness_login`).
//! Spawns only the adapter's declared `[adapters.properties.auth_flow]` binary+args directly
//! (no shell, never hardcoding harness names), streams bounded stdout/stderr to parse the
//! verification URL and one-time user code, refreshes harness probes upon exit 0, and never logs
//! or returns tokens/raw secrets.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use steve_harness_spec::parse_device_code_output;
use steve_node_api::{
    ApiResult, Code, Error, HarnessLoginPhase, HarnessLoginState, OperationId, StartHarnessLogin,
    Timestamp,
};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify, oneshot};

use crate::{Inner, adapter_setup, now};

const MAX_ACTIVE_FLOWS: usize = 4;
const INITIAL_PROMPT_WAIT_MS: u64 = 2_500;
const FLOW_TIMEOUT_SECS: u64 = 300;
const MAX_CAPTURE_BYTES: usize = 32 * 1024;
const TERMINAL_RETENTION_SECS: i64 = 600;
const CANCEL_GRACE_MS: u64 = 250;

const HUB_ONLY_ENV: [&str; 3] = [
    "STEVE_UPGRADE_CONTROL_TOKEN",
    "STEVE_SUPERVISOR_PID",
    "STEVE_UPGRADE_ID",
];

fn is_terminal(phase: HarnessLoginPhase) -> bool {
    matches!(
        phase,
        HarnessLoginPhase::Succeeded | HarnessLoginPhase::Failed | HarnessLoginPhase::Cancelled
    )
}

struct Entry {
    state: HarnessLoginState,
    notify: Arc<Notify>,
    pgid: Option<u32>,
    cancel_tx: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct FlowTable {
    entries: HashMap<OperationId, Entry>,
    active_harnesses: HashSet<String>,
}

#[derive(Default)]
pub(crate) struct LoginFlows {
    table: Mutex<FlowTable>,
}

impl LoginFlows {
    pub(crate) async fn status(&self, operation: &OperationId) -> ApiResult<HarnessLoginState> {
        let guard = self.table.lock().await;
        guard
            .entries
            .get(operation)
            .map(|e| e.state.clone())
            .ok_or_else(|| Error::new(Code::Invalid, "no such harness login"))
    }

    pub(crate) async fn cancel(&self, operation: &OperationId) -> ApiResult<HarnessLoginState> {
        let mut guard = self.table.lock().await;
        let out = {
            let Some(entry) = guard.entries.get_mut(operation) else {
                return Err(Error::new(Code::Invalid, "no such harness login"));
            };
            if !is_terminal(entry.state.phase) {
                entry.state.phase = HarnessLoginPhase::Cancelled;
                entry.state.message = Some("cancelled".into());
                entry.state.updated = Timestamp(now());
                if let Some(pgid) = entry.pgid {
                    signal_group(pgid, libc::SIGTERM);
                }
                if let Some(tx) = entry.cancel_tx.take() {
                    let _ = tx.send(());
                }
                entry.notify.notify_waiters();
            }
            entry.state.clone()
        };
        guard.active_harnesses.remove(&out.harness);
        Ok(out)
    }
}

pub(crate) async fn start(
    inner: &Arc<Inner>,
    req: StartHarnessLogin,
) -> ApiResult<HarnessLoginState> {
    inner.cfg.ceiling.check_exec()?;

    let props = inner.cfg.acp.adapter_properties(&req.harness);
    let auth_flow = props.auth_flow.clone().ok_or_else(|| {
        Error::new(
            Code::Unsupported,
            "harness declares no interactive login flow",
        )
    })?;
    if !auth_flow.supports_device_flow() {
        return Err(Error::new(
            Code::Unsupported,
            "harness does not support headless device authentication",
        ));
    }

    let exe = resolve_cli_bin(inner, &auth_flow.cli_bin).ok_or_else(|| {
        Error::new(
            Code::Unavailable,
            format!(
                "harness CLI binary '{}' not found on node PATH",
                auth_flow.cli_bin
            ),
        )
    })?;

    let notify;
    let cancel_rx;
    {
        let mut guard = inner.login_flows.table.lock().await;
        if let Some(existing) = guard.entries.get(&req.operation) {
            return Ok(existing.state.clone());
        }
        let current = now();
        let retention_ms = TERMINAL_RETENTION_SECS * 1_000;
        guard.entries.retain(|_, e| {
            !is_terminal(e.state.phase) || current - e.state.updated.0 <= retention_ms
        });
        let active_count = guard
            .entries
            .values()
            .filter(|e| !is_terminal(e.state.phase))
            .count();
        if active_count >= MAX_ACTIVE_FLOWS {
            return Err(Error::new(Code::Busy, "too many active harness logins"));
        }
        if guard.active_harnesses.contains(&req.harness) {
            return Err(Error::new(
                Code::Busy,
                "a login flow is already running for this harness",
            ));
        }

        notify = Arc::new(Notify::new());
        let (tx, rx) = oneshot::channel();
        cancel_rx = rx;
        let state = HarnessLoginState {
            operation: req.operation.clone(),
            harness: req.harness.clone(),
            phase: HarnessLoginPhase::Pending,
            verification_url: None,
            user_code: None,
            message: None,
            updated: Timestamp(current),
        };
        guard.active_harnesses.insert(req.harness.clone());
        guard.entries.insert(
            req.operation.clone(),
            Entry {
                state,
                notify: notify.clone(),
                pgid: None,
                cancel_tx: Some(tx),
            },
        );
    }

    let device_args: Vec<OsString> = auth_flow.device_args.iter().map(OsString::from).collect();
    let (program, args) = inner.confine.wrap(exe, device_args, &[]);
    let mut cmd = Command::new(program);
    if let Some(fresh) = inner.confine.fresh_env() {
        cmd.env_clear();
        cmd.envs(fresh.iter().map(|(k, v)| (k, v)));
    }
    for (k, v) in inner.cfg.acp.adapter_env(&req.harness) {
        cmd.env(k, v);
    }
    for k in HUB_ONLY_ENV {
        cmd.env_remove(k);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let mut guard = inner.login_flows.table.lock().await;
            guard.entries.remove(&req.operation);
            guard.active_harnesses.remove(&req.harness);
            return Err(Error::new(
                Code::Unavailable,
                format!("failed to start device login command: {e}"),
            ));
        }
    };

    let pgid = child.id();
    {
        let mut guard = inner.login_flows.table.lock().await;
        if let Some(entry) = guard.entries.get_mut(&req.operation) {
            entry.pgid = pgid;
        }
    }

    let bg_inner = inner.clone();
    let bg_op = req.operation.clone();
    let bg_notify = notify.clone();
    tokio::spawn(async move {
        run_flow(bg_inner, bg_op, child, pgid, bg_notify, cancel_rx).await;
    });

    let wait_until = Instant::now() + Duration::from_millis(INITIAL_PROMPT_WAIT_MS);
    loop {
        let notified = notify.notified();
        let state = {
            let guard = inner.login_flows.table.lock().await;
            guard
                .entries
                .get(&req.operation)
                .map(|e| e.state.clone())
                .ok_or_else(|| Error::new(Code::Internal, "login state disappeared"))?
        };
        let prompt_ready = state.verification_url.is_some() && state.user_code.is_some();
        if is_terminal(state.phase) || prompt_ready {
            return Ok(state);
        }
        let now_inst = Instant::now();
        if now_inst >= wait_until {
            return Ok(state);
        }
        let _ = tokio::time::timeout(wait_until - now_inst, notified).await;
    }
}

async fn run_flow(
    inner: Arc<Inner>,
    op: OperationId,
    mut child: Child,
    pgid: Option<u32>,
    notify: Arc<Notify>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let mut out_buf = [0u8; 4096];
    let mut err_buf = [0u8; 4096];
    let mut captured = Vec::<u8>::new();
    let deadline = tokio::time::sleep(Duration::from_secs(FLOW_TIMEOUT_SECS));
    tokio::pin!(deadline);

    enum StopReason {
        TimedOut,
        Cancelled,
        Shutdown,
    }

    let mut stop_reason: Option<StopReason> = None;

    while stdout.is_some() || stderr.is_some() {
        if inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
            stop_reason = Some(StopReason::Shutdown);
            break;
        }
        tokio::select! {
            _ = &mut deadline => {
                stop_reason = Some(StopReason::TimedOut);
                break;
            }
            _ = &mut cancel_rx => {
                stop_reason = Some(StopReason::Cancelled);
                break;
            }
            res = read_opt(&mut stdout, &mut out_buf), if stdout.is_some() => {
                match res {
                    Ok(0) | Err(_) => { stdout = None; }
                    Ok(n) => {
                        append_capped(&mut captured, &out_buf[..n], MAX_CAPTURE_BYTES);
                        update_hint(&inner, &op, &captured, &notify).await;
                    }
                }
            }
            res = read_opt(&mut stderr, &mut err_buf), if stderr.is_some() => {
                match res {
                    Ok(0) | Err(_) => { stderr = None; }
                    Ok(n) => {
                        append_capped(&mut captured, &err_buf[..n], MAX_CAPTURE_BYTES);
                        update_hint(&inner, &op, &captured, &notify).await;
                    }
                }
            }
        }
    }

    if let Some(reason) = stop_reason {
        if let Some(pid) = pgid {
            signal_group(pid, libc::SIGTERM);
        }
        let _ = child.start_kill();
        tokio::time::sleep(Duration::from_millis(CANCEL_GRACE_MS)).await;
        if let Some(pid) = pgid {
            signal_group(pid, libc::SIGKILL);
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
        let (phase, msg) = match reason {
            StopReason::TimedOut => (
                HarnessLoginPhase::Failed,
                "timed out waiting for device sign-in completion",
            ),
            StopReason::Cancelled => (HarnessLoginPhase::Cancelled, "cancelled"),
            StopReason::Shutdown => (HarnessLoginPhase::Cancelled, "node shutting down"),
        };
        finish_flow(&inner, &op, phase, Some(msg.into()), &notify).await;
        return;
    }

    let status = tokio::select! {
        res = child.wait() => res,
        _ = &mut deadline => {
            if let Some(pid) = pgid { signal_group(pid, libc::SIGKILL); }
            let _ = child.kill().await;
            let _ = child.wait().await;
            finish_flow(
                &inner,
                &op,
                HarnessLoginPhase::Failed,
                Some("timed out waiting for device sign-in completion".into()),
                &notify,
            ).await;
            return;
        }
        _ = &mut cancel_rx => {
            if let Some(pid) = pgid { signal_group(pid, libc::SIGTERM); }
            tokio::time::sleep(Duration::from_millis(CANCEL_GRACE_MS)).await;
            if let Some(pid) = pgid { signal_group(pid, libc::SIGKILL); }
            let _ = child.kill().await;
            let _ = child.wait().await;
            finish_flow(
                &inner,
                &op,
                HarnessLoginPhase::Cancelled,
                Some("cancelled".into()),
                &notify,
            ).await;
            return;
        }
    };

    match status {
        Ok(s) if s.success() => {
            inner.adapter_probes.forget().await;
            finish_flow(
                &inner,
                &op,
                HarnessLoginPhase::Succeeded,
                Some("completed".into()),
                &notify,
            )
            .await;
            let refresh_inner = inner.clone();
            tokio::spawn(async move {
                let _ = refresh_inner
                    .adapter_probes
                    .get_snapshot(&refresh_inner.cfg.acp, &refresh_inner.cfg.home, true)
                    .await;
            });
        }
        Ok(s) => {
            let msg = match s.code() {
                Some(code) => format!("device login exited with status {code}"),
                None => "device login terminated by signal".into(),
            };
            finish_flow(&inner, &op, HarnessLoginPhase::Failed, Some(msg), &notify).await;
        }
        Err(e) => {
            finish_flow(
                &inner,
                &op,
                HarnessLoginPhase::Failed,
                Some(format!("device login wait failed: {e}")),
                &notify,
            )
            .await;
        }
    }
}

async fn read_opt(
    stream: &mut Option<impl tokio::io::AsyncRead + Unpin>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match stream.as_mut() {
        Some(s) => s.read(buf).await,
        None => Ok(0),
    }
}

fn append_capped(dst: &mut Vec<u8>, chunk: &[u8], cap: usize) {
    let room = cap.saturating_sub(dst.len());
    if room > 0 {
        dst.extend_from_slice(&chunk[..chunk.len().min(room)]);
    }
}

async fn update_hint(inner: &Inner, op: &OperationId, captured: &[u8], notify: &Notify) {
    let text = String::from_utf8_lossy(captured);
    let hint = parse_device_code_output(&text);
    if hint.verification_url.is_none() && hint.user_code.is_none() {
        return;
    }
    let mut changed = false;
    {
        let mut guard = inner.login_flows.table.lock().await;
        if let Some(entry) = guard.entries.get_mut(op)
            && !is_terminal(entry.state.phase)
        {
            if let Some(url) = hint.verification_url
                && entry.state.verification_url.as_ref() != Some(&url)
            {
                entry.state.verification_url = Some(url);
                changed = true;
            }
            if let Some(code) = hint.user_code
                && entry.state.user_code.as_ref() != Some(&code)
            {
                entry.state.user_code = Some(code);
                changed = true;
            }
            if entry.state.phase == HarnessLoginPhase::Pending
                && (entry.state.verification_url.is_some() || entry.state.user_code.is_some())
            {
                entry.state.phase = HarnessLoginPhase::WaitingUser;
                changed = true;
            }
            if changed {
                entry.state.updated = Timestamp(now());
            }
        }
    }
    if changed {
        notify.notify_waiters();
    }
}

async fn finish_flow(
    inner: &Inner,
    op: &OperationId,
    phase: HarnessLoginPhase,
    message: Option<String>,
    notify: &Notify,
) {
    {
        let mut guard = inner.login_flows.table.lock().await;
        let finished_harness = if let Some(entry) = guard.entries.get_mut(op)
            && !is_terminal(entry.state.phase)
        {
            entry.state.phase = phase;
            entry.state.message = message;
            entry.cancel_tx = None;
            entry.state.updated = Timestamp(now());
            Some(entry.state.harness.clone())
        } else {
            None
        };
        if let Some(h) = finished_harness {
            guard.active_harnesses.remove(&h);
        }
    }
    notify.notify_waiters();
}

fn resolve_cli_bin(inner: &Inner, bin: &str) -> Option<PathBuf> {
    if let Some(found) = adapter_setup::executable(Path::new(bin)) {
        return Some(found);
    }
    if let Some(fresh) = inner.confine.fresh_env()
        && let Some((_, path_val)) = fresh.iter().find(|(k, _)| k == "PATH")
        && let Some(found) = steve_acp::which_in(bin, Some(path_val))
    {
        return Some(found);
    }
    if let Some(node_dir) = inner.cfg.acp.node.parent() {
        let candidate = node_dir.join(bin);
        if let Some(found) = adapter_setup::executable(&candidate) {
            return Some(found);
        }
    }
    None
}

fn signal_group(pgid: u32, sig: libc::c_int) {
    #[cfg(unix)]
    if pgid > 1 {
        unsafe {
            libc::kill(-(pgid as libc::pid_t), sig);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalNode, NodeConfig, PolicyCeiling, Storage};
    use std::os::unix::fs::PermissionsExt;
    use steve_acp::AcpConfig;
    use steve_harness_spec::{AuthFlowSpec, Declaration, PropertiesPatch};
    use steve_node_api::{Capacity, Discovery, NodeId};

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    }

    fn test_node(
        home: &Path,
        adapter_id: &str,
        flow: Option<AuthFlowSpec>,
        exec: bool,
    ) -> LocalNode {
        let mut declared = HashMap::new();
        declared.insert(
            adapter_id.to_string(),
            Declaration {
                name: Some("Mock CLI".into()),
                properties: PropertiesPatch {
                    auth_flow: flow,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let mut adapters = HashMap::new();
        adapters.insert(adapter_id.to_string(), PathBuf::from("/usr/bin/false"));
        LocalNode::open(NodeConfig {
            node: NodeId::new("n_login").unwrap(),
            home: home.to_path_buf(),
            acp: AcpConfig {
                adapters,
                declared,
                node: PathBuf::from("/usr/bin/false"),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: home.to_path_buf(),
                codex_home: home.to_path_buf(),
                user_home: home.to_path_buf(),
                version: "0.11.1".into(),
            },
            roots: vec![],
            capacity: Capacity {
                sessions: 1,
                jobs: 0,
                execs: usize::from(exec) as u32,
            },
            storage: Storage::default(),
            ceiling: PolicyCeiling {
                exec,
                ..PolicyCeiling::unlimited()
            },
        })
        .unwrap()
    }

    #[tokio::test]
    async fn harness_login_refuses_when_exec_disabled_or_device_flow_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = test_node(
            dir.path(),
            "custom-device",
            Some(AuthFlowSpec {
                cli_bin: "/usr/bin/true".into(),
                device_args: vec!["--device".into()],
                cli_command: "custom --device".into(),
                ..Default::default()
            }),
            false,
        );
        let err = blocked
            .start_harness_login(StartHarnessLogin {
                harness: "custom-device".into(),
                operation: OperationId::new("op_denied").unwrap(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::Forbidden);

        let dir2 = tempfile::tempdir().unwrap();
        let unsupported = test_node(
            dir2.path(),
            "custom-cli-only",
            Some(AuthFlowSpec {
                cli_bin: "/usr/bin/true".into(),
                cli_command: "custom auth login".into(),
                ..Default::default()
            }),
            true,
        );
        let err = unsupported
            .start_harness_login(StartHarnessLogin {
                harness: "custom-cli-only".into(),
                operation: OperationId::new("op_unsup").unwrap(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::Unsupported);
    }

    #[tokio::test]
    async fn harness_login_parses_device_code_completes_and_supports_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("complete");
        let script = write_script(
            dir.path(),
            "mock-cli.sh",
            &format!(
                "#!/bin/sh\nprintf '\\033[36mVisit https://auth.example.com/device\\033[0m\\nEnter code: \\033[1mWD9K-4M2P\\033[0m\\n'\nwhile [ ! -f '{}' ]; do sleep 0.05; done\nexit 0\n",
                marker.display()
            ),
        );
        let node = test_node(
            dir.path(),
            "custom-device",
            Some(AuthFlowSpec {
                cli_bin: script.display().to_string(),
                device_args: vec!["login".into(), "--device-auth".into()],
                cli_command: "custom login --device-auth".into(),
                ..Default::default()
            }),
            true,
        );

        let op = OperationId::new("op_flow_ok").unwrap();
        let started = node
            .start_harness_login(StartHarnessLogin {
                harness: "custom-device".into(),
                operation: op.clone(),
            })
            .await
            .unwrap();
        assert_eq!(started.phase, HarnessLoginPhase::WaitingUser);
        assert_eq!(
            started.verification_url.as_deref(),
            Some("https://auth.example.com/device")
        );
        assert_eq!(started.user_code.as_deref(), Some("WD9K-4M2P"));

        // Completing the mock flow transitions to Succeeded and forgets probe cache.
        std::fs::write(&marker, "done").unwrap();
        let mut final_state = None;
        for _ in 0..40 {
            let st = node.harness_login_status(op.clone()).await.unwrap();
            if st.phase == HarnessLoginPhase::Succeeded {
                final_state = Some(st);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            final_state.map(|s| s.phase),
            Some(HarnessLoginPhase::Succeeded)
        );

        // Second flow can be cancelled cleanly.
        let marker2 = dir.path().join("never-exists");
        let script2 = write_script(
            dir.path(),
            "mock-cli-2.sh",
            &format!(
                "#!/bin/sh\necho 'Open https://auth.example.com/device code ABCD-EFGH'\nwhile [ ! -f '{}' ]; do sleep 0.1; done\n",
                marker2.display()
            ),
        );
        let dir2 = tempfile::tempdir().unwrap();
        let node2 = test_node(
            dir2.path(),
            "custom-device",
            Some(AuthFlowSpec {
                cli_bin: script2.display().to_string(),
                device_args: vec!["login".into()],
                cli_command: "custom login".into(),
                ..Default::default()
            }),
            true,
        );
        let op2 = OperationId::new("op_flow_cancel").unwrap();
        let s2 = node2
            .start_harness_login(StartHarnessLogin {
                harness: "custom-device".into(),
                operation: op2.clone(),
            })
            .await
            .unwrap();
        assert_eq!(s2.phase, HarnessLoginPhase::WaitingUser);
        let cancelled = node2.cancel_harness_login(op2.clone()).await.unwrap();
        assert_eq!(cancelled.phase, HarnessLoginPhase::Cancelled);
        let polled = node2.harness_login_status(op2).await.unwrap();
        assert_eq!(polled.phase, HarnessLoginPhase::Cancelled);
    }
}
