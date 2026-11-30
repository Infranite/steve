//! Live `policy.json` hot-reload, host-confirmed policy/passkey proposal queues, and
//! Node-side policy audit state for [`LocalNode`].
//!
//! Security boundary:
//! - Policy widening requires either local host confirmation (`steve node policy set|approve` or
//!   editing `<STEVE_HOME>/policy.json`) or a Node-verified WebAuthn assertion signed by a
//!   host-approved passkey stored in `<STEVE_HOME>/node/policy/passkeys.json`.
//! - Hub RPCs (`request_policy_change`, `cancel_policy_change`, `start_policy_passkey_register`,
//!   `finish_policy_passkey_register`) NEVER write `policy.json` or activate passkeys without
//!   local host confirmation.
//! - Safe-direction tightening (`tighten_policy`) takes effect immediately without host
//!   confirmation or passkey, and is verified strictly by the Node before applying.
//! - When `policy.json` becomes malformed on disk, [`LocalNode`] retains its previous valid
//!   [`PolicyCeiling`], surfaces `reload_error` in [`NodePolicyState`], and never interrupts
//!   running turns or silently reverts to defaults.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use steve_node_api::*;
use tokio::sync::broadcast;

use crate::policy_passkey::{
    PendingPasskeyReg, PendingRelaxChallenge, append_audit_unlocked, decode_stored_passkey,
    load_audit, load_passkeys, load_pending_passkeys, prune_in_memory_ceremonies, save_passkeys,
    save_pending_passkeys, state_audit_slice,
};
use crate::{Inner, LocalNode, PolicyCeiling, now};

/// Concurrent command (`exec`) slots unlocked when a remote Node's `policy.json` allows `exec`.
pub const REMOTE_EXEC_CAPACITY: u32 = 4;
/// Cadence at which a configurable Node checks `policy.json` for external edits and prunes expired requests.
pub const POLICY_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Maximum length of the sanitized `requested_by` label stored on a pending proposal.
const MAX_REQUESTER_LEN: usize = 64;
/// Capacity of the in-process policy state broadcast channel.
const POLICY_CHANNEL_CAPACITY: usize = 32;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Best-effort local host notification hook invoked when policy requests, passkey enrollments,
/// or passkey-signed relaxations happen on a Node.
/// Implementations must never approve or widen a policy automatically.
pub trait PolicyNotifier: Send + Sync {
    fn notify_request(&self, req: &NodePolicyRequestView);
    fn notify_passkey_enrollment(&self, _req: &NodePolicyPasskeyEnrollmentView) {}
    fn notify_applied(&self, _entry: &NodePolicyAuditEntry) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStamp {
    exists: bool,
    len: u64,
    modified: Option<SystemTime>,
    digest: [u8; 32],
}

impl FileStamp {
    pub(crate) fn missing() -> Self {
        Self {
            exists: false,
            len: 0,
            modified: None,
            digest: [0u8; 32],
        }
    }

    pub(crate) fn from_bytes(modified: Option<SystemTime>, bytes: &[u8]) -> Self {
        Self {
            exists: true,
            len: bytes.len() as u64,
            modified,
            digest: Sha256::digest(bytes).into(),
        }
    }

    pub(crate) fn read(path: &Path) -> std::io::Result<(Self, Option<Vec<u8>>)> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
                Ok((Self::from_bytes(modified, &bytes), Some(bytes)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Self::missing(), None)),
            Err(e) => Err(e),
        }
    }
}

impl From<&PolicyCeiling> for NodePolicyView {
    fn from(c: &PolicyCeiling) -> Self {
        Self {
            max_permissions: c.max_permissions.into(),
            full_network: c.full_network,
            exec: c.exec,
            jobs: c.jobs,
        }
    }
}

impl From<&NodePolicyView> for PolicyCeiling {
    fn from(v: &NodePolicyView) -> Self {
        Self {
            max_permissions: v.max_permissions.into(),
            full_network: v.full_network,
            exec: v.exec,
            jobs: v.jobs,
        }
    }
}

impl From<NodePolicyFile> for PolicyCeiling {
    fn from(f: NodePolicyFile) -> Self {
        Self::from(&NodePolicyView::from(f))
    }
}

impl From<&PolicyCeiling> for NodePolicyFile {
    fn from(c: &PolicyCeiling) -> Self {
        Self::from(NodePolicyView::from(c))
    }
}

pub(crate) struct PolicyInner {
    pub(crate) configurable: bool,
    pub(crate) policy_path: Option<PathBuf>,
    pub(crate) requests_path: Option<PathBuf>,
    pub(crate) passkeys_path: Option<PathBuf>,
    pub(crate) passkey_requests_path: Option<PathBuf>,
    pub(crate) audit_path: Option<PathBuf>,
    pub(crate) pending: Vec<NodePolicyRequestView>,
    pub(crate) passkeys: Vec<StoredNodePolicyPasskey>,
    pub(crate) pending_passkeys: Vec<StoredPendingPasskeyEnrollment>,
    pub(crate) audit: Vec<NodePolicyAuditEntry>,
    pub(crate) pending_reg_ceremonies: HashMap<String, PendingPasskeyReg>,
    pub(crate) pending_relax_challenges: HashMap<String, PendingRelaxChallenge>,
    pub(crate) reload_error: Option<String>,
    pub(crate) last_stamp: Option<FileStamp>,
    pub(crate) passkeys_stamp: Option<FileStamp>,
    pub(crate) passkey_requests_stamp: Option<FileStamp>,
    pub(crate) audit_stamp: Option<FileStamp>,
    pub(crate) notifier: Option<Arc<dyn PolicyNotifier>>,
    pub(crate) clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl PolicyInner {
    pub(crate) fn current_ms(&self) -> i64 {
        (self.clock)()
    }
}

pub(crate) struct PolicyController {
    pub(crate) inner: Mutex<PolicyInner>,
    pub(crate) changes: broadcast::Sender<NodePolicyState>,
}

impl Default for PolicyController {
    fn default() -> Self {
        let (changes, _) = broadcast::channel(POLICY_CHANNEL_CAPACITY);
        Self {
            inner: Mutex::new(PolicyInner {
                configurable: false,
                policy_path: None,
                requests_path: None,
                passkeys_path: None,
                passkey_requests_path: None,
                audit_path: None,
                pending: Vec::new(),
                passkeys: Vec::new(),
                pending_passkeys: Vec::new(),
                audit: Vec::new(),
                pending_reg_ceremonies: HashMap::new(),
                pending_relax_challenges: HashMap::new(),
                reload_error: None,
                last_stamp: None,
                passkeys_stamp: None,
                passkey_requests_stamp: None,
                audit_stamp: None,
                notifier: None,
                clock: Arc::new(now),
            }),
            changes,
        }
    }
}

impl PolicyController {
    pub(crate) fn is_configurable(&self) -> bool {
        self.inner.lock().unwrap().configurable
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<NodePolicyState> {
        self.changes.subscribe()
    }
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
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

fn write_atomic_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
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
    let write_res = (|| -> std::io::Result<()> {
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

pub(crate) fn load_json_or_empty<T: DeserializeOwned>(
    path: &Path,
    label: &str,
) -> (Vec<T>, FileStamp) {
    match FileStamp::read(path) {
        Ok((stamp, Some(bytes))) => match serde_json::from_slice::<Vec<T>>(&bytes) {
            Ok(list) => (list, stamp),
            Err(e) => {
                tracing::warn!(path = %path.display(), "ignoring unreadable {label} file: {e}");
                (Vec::new(), stamp)
            }
        },
        Ok((stamp, None)) => (Vec::new(), stamp),
        Err(e) => {
            tracing::warn!(path = %path.display(), "reading {label} file: {e}");
            (Vec::new(), FileStamp::missing())
        }
    }
}

pub(crate) fn save_json_private<T: Serialize + ?Sized>(
    path: &Path,
    items: &T,
    label: &str,
) -> ApiResult<FileStamp> {
    let mut bytes = serde_json::to_vec_pretty(items)
        .map_err(|e| Error::new(Code::Internal, format!("encoding {label}: {e}")))?;
    bytes.push(b'\n');
    write_atomic_private(path, &bytes)
        .map_err(|e| Error::new(Code::Internal, format!("writing {label}: {e}")))?;
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    Ok(FileStamp::from_bytes(modified, &bytes))
}

fn load_requests(path: &Path, now_ms: i64) -> Vec<NodePolicyRequestView> {
    let (mut list, _) =
        load_json_or_empty::<NodePolicyRequestView>(path, "pending policy requests");
    list.retain(|r| r.status == NodePolicyRequestStatus::Pending && r.expires_at > now_ms);
    list
}

fn save_requests(path: &Path, items: &[NodePolicyRequestView]) -> ApiResult<()> {
    save_json_private(path, items, "policy requests").map(|_| ())
}

pub(crate) fn read_strict_policy(
    path: &Path,
) -> std::result::Result<(NodePolicyView, FileStamp), String> {
    let (stamp, bytes) =
        FileStamp::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let Some(bytes) = bytes else {
        return Ok((NodePolicyView::default(), stamp));
    };
    let file: NodePolicyFile = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{} does not parse: {e}", path.display()))?;
    Ok((NodePolicyView::from(file), stamp))
}

pub(crate) fn write_strict_policy(path: &Path, view: &NodePolicyView) -> ApiResult<FileStamp> {
    let file = NodePolicyFile::from(view.clone());
    save_json_private(path, &file, "policy.json")
}

pub(crate) fn sanitize_requester(raw: Option<&str>) -> Option<String> {
    raw.map(|s| {
        s.chars()
            .filter(|c| !c.is_control())
            .take(MAX_REQUESTER_LEN)
            .collect::<String>()
    })
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty())
}

pub(crate) fn host_actor() -> String {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .ok();
    match sanitize_requester(user.as_deref()) {
        Some(u) => format!("host:{u}"),
        None => "host".to_owned(),
    }
}

pub(crate) fn new_prefixed_id(prefix: &str) -> String {
    let id = uuid::Uuid::new_v4();
    format!("{prefix}_{}", hex::encode(&id.as_bytes()[..4]))
}

fn new_request_id() -> String {
    new_prefixed_id("pol")
}

fn prune_expired(
    pending: &mut Vec<NodePolicyRequestView>,
    now_ms: i64,
) -> Vec<NodePolicyRequestView> {
    let mut expired = Vec::new();
    let mut kept = Vec::with_capacity(pending.len());
    for mut req in pending.drain(..) {
        if req.expires_at <= now_ms {
            req.status = NodePolicyRequestStatus::Expired;
            req.resolved_at = Some(now_ms);
            expired.push(req);
        } else {
            kept.push(req);
        }
    }
    *pending = kept;
    expired
}

pub(crate) fn prune_expired_passkeys(
    pending: &mut Vec<StoredPendingPasskeyEnrollment>,
    now_ms: i64,
) -> Vec<NodePolicyPasskeyEnrollmentView> {
    let mut expired = Vec::new();
    let mut kept = Vec::with_capacity(pending.len());
    for mut req in pending.drain(..) {
        if req.view.expires_at <= now_ms {
            req.view.status = NodePolicyRequestStatus::Expired;
            req.view.resolved_at = Some(now_ms);
            expired.push(req.view);
        } else {
            kept.push(req);
        }
    }
    *pending = kept;
    expired
}

#[derive(Debug, Clone, Copy)]
enum PendingTarget {
    Policy(usize),
    Passkey(usize),
}

fn select_pending_targets(
    policy_pending: &[NodePolicyRequestView],
    passkey_pending: &[StoredPendingPasskeyEnrollment],
    request_id: Option<&str>,
    all: bool,
) -> ApiResult<Vec<PendingTarget>> {
    if request_id.is_some() && all {
        return Err(Error::new(
            Code::Invalid,
            "cannot combine a specific request id with --all",
        ));
    }
    let total = policy_pending.len() + passkey_pending.len();
    if all {
        if total == 0 {
            return Err(Error::new(
                Code::NotFound,
                "no pending policy or passkey requests to process",
            ));
        }
        let mut out = Vec::with_capacity(total);
        out.extend((0..policy_pending.len()).map(PendingTarget::Policy));
        out.extend((0..passkey_pending.len()).map(PendingTarget::Passkey));
        return Ok(out);
    }
    if let Some(id) = request_id {
        if let Some(idx) = policy_pending.iter().position(|r| r.request_id == id) {
            return Ok(vec![PendingTarget::Policy(idx)]);
        }
        if let Some(idx) = passkey_pending.iter().position(|r| r.view.request_id == id) {
            return Ok(vec![PendingTarget::Passkey(idx)]);
        }
        return Err(Error::new(
            Code::NotFound,
            format!("pending policy request {id} not found"),
        ));
    }
    match total {
        0 => Err(Error::new(
            Code::NotFound,
            "no pending policy or passkey requests to process",
        )),
        1 => {
            if !policy_pending.is_empty() {
                Ok(vec![PendingTarget::Policy(0)])
            } else {
                Ok(vec![PendingTarget::Passkey(0)])
            }
        }
        n => Err(Error::new(
            Code::Invalid,
            format!(
                "{n} pending policy/passkey requests exist; specify <request_id> or pass --all"
            ),
        )),
    }
}

impl Inner {
    pub(crate) fn ceiling(&self) -> PolicyCeiling {
        self.ceiling.read().unwrap().clone()
    }

    pub(crate) fn exec_capacity(&self) -> u32 {
        if self.ceiling().exec {
            self.exec_capacity_when_allowed.load(Ordering::Acquire)
        } else {
            0
        }
    }

    pub(crate) fn job_capacity(&self) -> u32 {
        if self.ceiling().jobs {
            self.cfg.capacity.jobs
        } else {
            0
        }
    }

    pub(crate) fn snapshot_unlocked(&self, state: &PolicyInner) -> NodePolicyState {
        NodePolicyState {
            policy: NodePolicyView::from(&self.ceiling()),
            pending_requests: state.pending.clone(),
            configurable: state.configurable,
            reload_error: state.reload_error.clone(),
            passkey_supported: state.configurable,
            passkeys: state.passkeys.iter().map(|k| k.meta.clone()).collect(),
            pending_passkey_enrollments: state
                .pending_passkeys
                .iter()
                .map(|p| p.view.clone())
                .collect(),
            recent_audit: state_audit_slice(&state.audit),
        }
    }

    pub(crate) fn reload_policy(&self, force: bool) -> NodePolicyState {
        let mut emit = None;
        let out = {
            let mut st = self.policy.inner.lock().unwrap();
            let now_ms = st.current_ms();
            prune_in_memory_ceremonies(&mut st, now_ms);

            let expired = prune_expired(&mut st.pending, now_ms);
            let mut requests_dirty = !expired.is_empty();
            let expired_pke = prune_expired_passkeys(&mut st.pending_passkeys, now_ms);
            let mut passkey_requests_dirty = !expired_pke.is_empty();
            let mut changed = !expired.is_empty() || !expired_pke.is_empty();

            if let Some(path) = st.audit_path.clone()
                && let Ok((stamp, _)) = FileStamp::read(&path)
                && (force || st.audit_stamp.as_ref() != Some(&stamp))
            {
                let (loaded, new_stamp) = load_audit(&path);
                if st.audit != loaded {
                    st.audit = loaded;
                    changed = true;
                }
                st.audit_stamp = Some(new_stamp);
            }

            if let Some(path) = st.passkeys_path.clone()
                && let Ok((stamp, _)) = FileStamp::read(&path)
                && (force || st.passkeys_stamp.as_ref() != Some(&stamp))
            {
                let (loaded, new_stamp) = load_passkeys(&path);
                if st.passkeys != loaded {
                    st.passkeys = loaded;
                    changed = true;
                }
                st.passkeys_stamp = Some(new_stamp);
            }

            if let Some(path) = st.passkey_requests_path.clone()
                && let Ok((stamp, _)) = FileStamp::read(&path)
                && (force || st.passkey_requests_stamp.as_ref() != Some(&stamp))
            {
                let (loaded, dirty, new_stamp) = load_pending_passkeys(&path, now_ms);
                if st.pending_passkeys != loaded {
                    st.pending_passkeys = loaded;
                    changed = true;
                }
                if dirty {
                    passkey_requests_dirty = true;
                }
                st.passkey_requests_stamp = Some(new_stamp);
            }

            if let Some(path) = st.policy_path.clone() {
                let had_baseline = st.last_stamp.is_some();
                let current_stamp = FileStamp::read(&path);
                let file_changed = match &current_stamp {
                    Ok((stamp, _)) => force || st.last_stamp.as_ref() != Some(stamp),
                    Err(_) => true,
                };
                if file_changed {
                    match read_strict_policy(&path) {
                        Ok((view, stamp)) => {
                            let new_ceiling = PolicyCeiling::from(&view);
                            let old_ceiling = self.ceiling();
                            let old_view = NodePolicyView::from(&old_ceiling);
                            if old_ceiling != new_ceiling {
                                *self.ceiling.write().unwrap() = new_ceiling;
                                changed = true;
                                if had_baseline {
                                    for key in NodePolicyKey::ALL {
                                        let from_v = old_view.value_str(key);
                                        let to_v = view.value_str(key);
                                        if from_v == to_v {
                                            continue;
                                        }
                                        let already_audited = st.audit.iter().take(8).any(|e| {
                                            e.path == NodePolicyAuditPath::HostCli
                                                && e.key == Some(key)
                                                && e.from_value.as_deref() == Some(from_v)
                                                && e.to_value.as_deref() == Some(to_v)
                                                && (now_ms - e.at).abs() <= 10_000
                                        });
                                        if !already_audited {
                                            let change = match key {
                                                NodePolicyKey::MaxPermissions => {
                                                    NodePolicyChange::MaxPermissions(
                                                        view.max_permissions,
                                                    )
                                                }
                                                NodePolicyKey::FullNetwork => {
                                                    NodePolicyChange::FullNetwork(view.full_network)
                                                }
                                                NodePolicyKey::Exec => {
                                                    NodePolicyChange::Exec(view.exec)
                                                }
                                                NodePolicyKey::Jobs => {
                                                    NodePolicyChange::Jobs(view.jobs)
                                                }
                                            };
                                            let action = match change.direction_from(&old_view) {
                                                NodePolicyChangeDirection::Widen => {
                                                    NodePolicyAuditAction::Relax
                                                }
                                                NodePolicyChangeDirection::Tighten
                                                | NodePolicyChangeDirection::NoOp => {
                                                    NodePolicyAuditAction::Tighten
                                                }
                                            };
                                            let _ = append_audit_unlocked(
                                                &mut st,
                                                NodePolicyAuditEntry {
                                                    id: new_prefixed_id("pa"),
                                                    at: now_ms,
                                                    action,
                                                    path: NodePolicyAuditPath::HostCli,
                                                    actor: Some(host_actor()),
                                                    passkey_id: None,
                                                    passkey_label: None,
                                                    passkey_fingerprint: None,
                                                    key: Some(key),
                                                    from_value: Some(from_v.to_owned()),
                                                    to_value: Some(to_v.to_owned()),
                                                    summary: Some(change.cli_assignment()),
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                            if st.reload_error.take().is_some() {
                                changed = true;
                            }
                            st.last_stamp = Some(stamp);
                            let before_len = st.pending.len();
                            st.pending.retain(|r| !r.change.matches(&view));
                            if st.pending.len() != before_len {
                                requests_dirty = true;
                                changed = true;
                            }
                            if changed {
                                metrics::counter!(
                                    "steve_node_policy_reloads_total",
                                    "outcome" => "applied"
                                )
                                .increment(1);
                                tracing::info!(
                                    exec = view.exec,
                                    max_permissions = view.max_permissions.as_str(),
                                    full_network = view.full_network,
                                    jobs = view.jobs,
                                    "reloaded node policy.json without restart"
                                );
                            }
                        }
                        Err(err) => {
                            // Keep previous valid ceiling; never revert to defaults or drop active turns.
                            if let Ok((stamp, _)) = current_stamp {
                                st.last_stamp = Some(stamp);
                            }
                            if st.reload_error.as_deref() != Some(err.as_str()) {
                                st.reload_error = Some(err.clone());
                                changed = true;
                                metrics::counter!(
                                    "steve_node_policy_reloads_total",
                                    "outcome" => "parse_error"
                                )
                                .increment(1);
                                tracing::warn!(
                                    "keeping previous policy ceiling after reload error: {err}"
                                );
                            }
                        }
                    }
                }
            }
            if requests_dirty && let Some(req_path) = st.requests_path.as_ref() {
                if let Err(e) = save_requests(req_path, &st.pending) {
                    tracing::warn!("persisting pruned policy requests: {e}");
                }
            }
            if passkey_requests_dirty && let Some(req_path) = st.passkey_requests_path.as_ref() {
                match save_pending_passkeys(req_path, &st.pending_passkeys) {
                    Ok(stamp) => st.passkey_requests_stamp = Some(stamp),
                    Err(e) => tracing::warn!("persisting pruned passkey enrollment requests: {e}"),
                }
            }
            let snap = self.snapshot_unlocked(&st);
            if changed {
                emit = Some(snap.clone());
            }
            snap
        };
        if let Some(snap) = emit {
            let _ = self.policy.changes.send(snap);
        }
        out
    }
}

async fn watch_policy_loop(weak: Weak<Inner>) {
    loop {
        let Some(inner) = weak.upgrade() else {
            break;
        };
        if inner.closed.load(Ordering::SeqCst) {
            break;
        }
        inner.reload_policy(false);
        let wake = inner.wake.clone();
        drop(inner);
        tokio::select! {
            biased;
            _ = wake.notified() => {}
            _ = tokio::time::sleep(POLICY_POLL_INTERVAL) => {}
        }
    }
}

impl LocalNode {
    /// Replaces the in-memory ceiling (primarily for tests).
    pub fn set_ceiling(&self, ceiling: PolicyCeiling) {
        *self.0.ceiling.write().unwrap() = ceiling;
        let snap = self.policy_state();
        let _ = self.0.policy.changes.send(snap);
    }

    /// Replaces the policy subsystem clock (primarily for deterministic expiry tests).
    #[doc(hidden)]
    pub fn set_policy_clock_for_test(&self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) {
        self.0.policy.inner.lock().unwrap().clock = clock;
    }

    /// Enables live `policy.json` hot-reload, host-confirmed proposals, and passkey verification.
    pub fn enable_policy_control(
        &self,
        steve_home: PathBuf,
        exec_capacity_when_allowed: u32,
        notifier: Option<Arc<dyn PolicyNotifier>>,
    ) {
        self.0
            .exec_capacity_when_allowed
            .store(exec_capacity_when_allowed, Ordering::Release);
        let policy_path = steve_home.join(NODE_POLICY_FILE);
        let requests_path = steve_home.join(NODE_POLICY_REQUESTS_FILE);
        let passkeys_path = steve_home.join(NODE_POLICY_PASSKEYS_FILE);
        let passkey_requests_path = steve_home.join(NODE_POLICY_PASSKEY_REQUESTS_FILE);
        let audit_path = steve_home.join(NODE_POLICY_AUDIT_FILE);
        {
            let mut st = self.0.policy.inner.lock().unwrap();
            let now_ms = st.current_ms();
            let pending = load_requests(&requests_path, now_ms);
            let (passkeys, passkeys_stamp) = load_passkeys(&passkeys_path);
            let (pending_passkeys, dirty_pke, mut passkey_requests_stamp) =
                load_pending_passkeys(&passkey_requests_path, now_ms);
            if dirty_pke
                && let Ok(stamp) = save_pending_passkeys(&passkey_requests_path, &pending_passkeys)
            {
                passkey_requests_stamp = stamp;
            }
            let (audit, audit_stamp) = load_audit(&audit_path);
            st.configurable = true;
            st.policy_path = Some(policy_path);
            st.requests_path = Some(requests_path);
            st.passkeys_path = Some(passkeys_path);
            st.passkey_requests_path = Some(passkey_requests_path);
            st.audit_path = Some(audit_path);
            st.pending = pending;
            st.passkeys = passkeys;
            st.pending_passkeys = pending_passkeys;
            st.audit = audit;
            st.passkeys_stamp = Some(passkeys_stamp);
            st.passkey_requests_stamp = Some(passkey_requests_stamp);
            st.audit_stamp = Some(audit_stamp);
            st.notifier = notifier;
        }
        self.0.reload_policy(true);
        if tokio::runtime::Handle::try_current().is_ok() {
            self.spawn_owned(watch_policy_loop(Arc::downgrade(&self.0)));
        }
    }

    pub fn subscribe_policy_changes(&self) -> broadcast::Receiver<NodePolicyState> {
        self.0.policy.subscribe()
    }

    /// Current policy ceiling, pending local-confirmation requests, passkeys, and reload status.
    pub fn policy_state(&self) -> NodePolicyState {
        let mut emit = None;
        let out = {
            let mut st = self.0.policy.inner.lock().unwrap();
            let now_ms = st.current_ms();
            prune_in_memory_ceremonies(&mut st, now_ms);
            let expired = prune_expired(&mut st.pending, now_ms);
            let expired_pke = prune_expired_passkeys(&mut st.pending_passkeys, now_ms);
            if !expired.is_empty() || !expired_pke.is_empty() {
                if !expired.is_empty()
                    && let Some(req_path) = st.requests_path.as_ref()
                    && let Err(e) = save_requests(req_path, &st.pending)
                {
                    tracing::warn!("persisting pruned policy requests: {e}");
                }
                if !expired_pke.is_empty()
                    && let Some(req_path) = st.passkey_requests_path.as_ref()
                {
                    match save_pending_passkeys(req_path, &st.pending_passkeys) {
                        Ok(stamp) => st.passkey_requests_stamp = Some(stamp),
                        Err(e) => {
                            tracing::warn!("persisting pruned passkey enrollment requests: {e}");
                        }
                    }
                }
                let snap = self.0.snapshot_unlocked(&st);
                emit = Some(snap.clone());
                snap
            } else {
                self.0.snapshot_unlocked(&st)
            }
        };
        if let Some(snap) = emit {
            let _ = self.0.policy.changes.send(snap);
        }
        out
    }

    /// Forces an immediate re-read of `policy.json` without restarting the Node.
    pub fn reload_policy_now(&self) -> NodePolicyState {
        self.0.reload_policy(true)
    }

    /// Hub-facing proposal RPC implementation: records a pending request for local host approval,
    /// NEVER writes `policy.json` or widens [`Inner::ceiling`].
    pub(crate) async fn request_policy_change_impl(
        &self,
        req: NodePolicyChangeRequest,
    ) -> ApiResult<NodePolicyState> {
        let mut notify_target: Option<(Arc<dyn PolicyNotifier>, NodePolicyRequestView)> = None;
        let snap = {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy change requests are not enabled on this node",
                ));
            }
            let now_ms = st.current_ms();
            let current = NodePolicyView::from(&self.0.ceiling());
            if req.change.matches(&current) {
                return Err(Error::new(
                    Code::Conflict,
                    "this node's policy already matches the requested setting",
                ));
            }
            let expired = prune_expired(&mut st.pending, now_ms);
            let mut dirty = !expired.is_empty();
            if let Some(existing) = st.pending.iter().find(|r| r.change == req.change) {
                let _ = existing;
                if dirty && let Some(path) = st.requests_path.as_ref() {
                    save_requests(path, &st.pending)?;
                }
                return Ok(self.0.snapshot_unlocked(&st));
            }
            let key = req.change.key();
            let prev_len = st.pending.len();
            st.pending.retain(|r| r.change.key() != key);
            if st.pending.len() != prev_len {
                dirty = true;
            }
            if st.pending.len() >= NODE_POLICY_MAX_PENDING_REQUESTS {
                if dirty && let Some(path) = st.requests_path.as_ref() {
                    let _ = save_requests(path, &st.pending);
                }
                return Err(Error::new(
                    Code::Exhausted,
                    "too many pending policy requests on this node",
                ));
            }
            let created = NodePolicyRequestView {
                request_id: new_request_id(),
                change: req.change,
                status: NodePolicyRequestStatus::Pending,
                requested_by: sanitize_requester(req.requested_by.as_deref()),
                created_at: now_ms,
                expires_at: now_ms + NODE_POLICY_REQUEST_TTL_MS,
                resolved_at: None,
            };
            st.pending.push(created.clone());
            if let Some(path) = st.requests_path.as_ref() {
                save_requests(path, &st.pending)?;
            }
            if let Some(notifier) = st.notifier.clone() {
                notify_target = Some((notifier, created));
            }
            self.0.snapshot_unlocked(&st)
        };
        metrics::counter!("steve_node_policy_requests_total", "outcome" => "queued").increment(1);
        if let Some((notifier, created)) = notify_target {
            notifier.notify_request(&created);
        }
        let _ = self.0.policy.changes.send(snap.clone());
        Ok(snap)
    }

    /// Hub-facing cancellation RPC implementation: removes a pending policy (`pol_*`) or passkey
    /// enrollment (`pke_*`) proposal without modifying `policy.json` or `passkeys.json`.
    pub(crate) async fn cancel_policy_change_impl(
        &self,
        request_id: String,
    ) -> ApiResult<NodePolicyState> {
        let snap = {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy change requests are not enabled on this node",
                ));
            }
            let now_ms = st.current_ms();
            let expired = prune_expired(&mut st.pending, now_ms);
            let before_len = st.pending.len();
            st.pending.retain(|r| r.request_id != request_id);
            let removed_pol = st.pending.len() != before_len;
            if (!expired.is_empty() || removed_pol)
                && let Some(path) = st.requests_path.as_ref()
            {
                save_requests(path, &st.pending)?;
            }

            let expired_pke = prune_expired_passkeys(&mut st.pending_passkeys, now_ms);
            let before_pke = st.pending_passkeys.len();
            st.pending_passkeys
                .retain(|r| r.view.request_id != request_id);
            let removed_pke = st.pending_passkeys.len() != before_pke;
            if (!expired_pke.is_empty() || removed_pke)
                && let Some(path) = st.passkey_requests_path.as_ref()
            {
                let stamp = save_pending_passkeys(path, &st.pending_passkeys)?;
                st.passkey_requests_stamp = Some(stamp);
            }

            if !removed_pol && !removed_pke {
                return Err(Error::new(
                    Code::NotFound,
                    format!("pending policy request {request_id} not found"),
                ));
            }
            self.0.snapshot_unlocked(&st)
        };
        metrics::counter!("steve_node_policy_requests_total", "outcome" => "cancelled")
            .increment(1);
        let _ = self.0.policy.changes.send(snap.clone());
        Ok(snap)
    }

    /// Host-local-only decision on pending policy (`pol_*`) and passkey enrollment (`pke_*`)
    /// request(s): shared validation, expiry pruning, and selection before applying (`approve`) or
    /// discarding (`reject`).
    fn resolve_pending_decision(
        &self,
        request_id: Option<&str>,
        all: bool,
        new_status: NodePolicyRequestStatus,
        apply_to_disk: bool,
    ) -> ApiResult<LocalPolicyDecisionOutcome> {
        let mut stale_emit = None;
        let outcome = (|| -> ApiResult<LocalPolicyDecisionOutcome> {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy control is not enabled on this node",
                ));
            }
            let now_ms = st.current_ms();
            let expired = prune_expired(&mut st.pending, now_ms);
            let expired_pke = prune_expired_passkeys(&mut st.pending_passkeys, now_ms);
            if !expired.is_empty() || !expired_pke.is_empty() {
                if !expired.is_empty()
                    && let Some(path) = st.requests_path.as_ref()
                {
                    let _ = save_requests(path, &st.pending);
                }
                if !expired_pke.is_empty()
                    && let Some(path) = st.passkey_requests_path.as_ref()
                    && let Ok(stamp) = save_pending_passkeys(path, &st.pending_passkeys)
                {
                    st.passkey_requests_stamp = Some(stamp);
                }
                stale_emit = Some(self.0.snapshot_unlocked(&st));
            }
            if let Some(id) = request_id
                && (expired.iter().any(|r| r.request_id == id)
                    || expired_pke.iter().any(|r| r.request_id == id))
            {
                return Err(Error::new(
                    Code::Stale,
                    format!("policy request {id} expired; submit a new request from the Hub"),
                ));
            }

            let targets =
                select_pending_targets(&st.pending, &st.pending_passkeys, request_id, all)?;
            let mut pol_indices = Vec::new();
            let mut pke_indices = Vec::new();
            for target in targets {
                match target {
                    PendingTarget::Policy(idx) => pol_indices.push(idx),
                    PendingTarget::Passkey(idx) => pke_indices.push(idx),
                }
            }

            // Validate passkey capacity and credential uniqueness BEFORE mutating either file.
            let mut validated_passkeys = Vec::with_capacity(pke_indices.len());
            if apply_to_disk && !pke_indices.is_empty() {
                if st.passkeys.len() + pke_indices.len() > NODE_POLICY_MAX_PASSKEYS {
                    return Err(Error::new(
                        Code::Exhausted,
                        "too many enrolled policy passkeys on this node",
                    ));
                }
                for &idx in &pke_indices {
                    let pending = &st.pending_passkeys[idx];
                    let pk = decode_stored_passkey(&pending.passkey_json)?;
                    let dup_existing = st
                        .passkeys
                        .iter()
                        .filter(|k| k.meta.rp_id == pending.view.rp_id)
                        .filter_map(|k| decode_stored_passkey(&k.passkey_json).ok())
                        .any(|k| k.cred_id() == pk.cred_id());
                    let dup_batch = validated_passkeys
                        .iter()
                        .any(|(rp, id)| *rp == pending.view.rp_id.as_str() && id == pk.cred_id());
                    if dup_existing || dup_batch {
                        return Err(Error::new(
                            Code::Conflict,
                            "this passkey is already enrolled on this node",
                        ));
                    }
                    validated_passkeys.push((pending.view.rp_id.as_str(), pk.cred_id().clone()));
                }
            }
            drop(validated_passkeys);

            let mut audit_to_append = Vec::new();
            if apply_to_disk && !pol_indices.is_empty() {
                let policy_path = st
                    .policy_path
                    .clone()
                    .ok_or_else(|| Error::new(Code::Internal, "policy path unset"))?;
                let (mut view, _) =
                    read_strict_policy(&policy_path).map_err(|e| Error::new(Code::Invalid, e))?;
                for &idx in &pol_indices {
                    let req = &st.pending[idx];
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
                    audit_to_append.push(NodePolicyAuditEntry {
                        id: new_prefixed_id("pa"),
                        at: now_ms,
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
                let new_stamp = write_strict_policy(&policy_path, &view)?;
                *self.0.ceiling.write().unwrap() = PolicyCeiling::from(&view);
                st.last_stamp = Some(new_stamp);
                st.reload_error = None;
            }

            let mut resolved = Vec::with_capacity(pol_indices.len());
            if !pol_indices.is_empty() {
                let mut remaining = Vec::with_capacity(st.pending.len());
                for (idx, mut req) in st.pending.drain(..).enumerate() {
                    if pol_indices.contains(&idx) {
                        req.status = new_status;
                        req.resolved_at = Some(now_ms);
                        resolved.push(req);
                    } else {
                        remaining.push(req);
                    }
                }
                st.pending = remaining;
                if let Some(path) = st.requests_path.as_ref() {
                    save_requests(path, &st.pending)?;
                }
            }

            let mut resolved_passkeys = Vec::with_capacity(pke_indices.len());
            if !pke_indices.is_empty() {
                let mut remaining_pke = Vec::with_capacity(st.pending_passkeys.len());
                let mut approved_passkeys = Vec::with_capacity(pke_indices.len());
                for (idx, mut pke) in st.pending_passkeys.drain(..).enumerate() {
                    if pke_indices.contains(&idx) {
                        pke.view.status = new_status;
                        pke.view.resolved_at = Some(now_ms);
                        if apply_to_disk {
                            let meta = NodePolicyPasskeyView {
                                id: pke.view.key_id.clone(),
                                label: pke.view.label.clone(),
                                rp_id: pke.view.rp_id.clone(),
                                origin: pke.view.origin.clone(),
                                fingerprint: pke.view.fingerprint.clone(),
                                enrolled_by: pke.view.requested_by.clone(),
                                enrolled_at: now_ms,
                                last_used_at: None,
                            };
                            audit_to_append.push(NodePolicyAuditEntry {
                                id: new_prefixed_id("pa"),
                                at: now_ms,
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
                            approved_passkeys.push(StoredNodePolicyPasskey {
                                meta,
                                passkey_json: pke.passkey_json,
                            });
                        }
                        resolved_passkeys.push(pke.view);
                    } else {
                        remaining_pke.push(pke);
                    }
                }
                st.pending_passkeys = remaining_pke;
                st.passkeys.extend(approved_passkeys);
                if apply_to_disk && let Some(path) = st.passkeys_path.as_ref() {
                    let stamp = save_passkeys(path, &st.passkeys)?;
                    st.passkeys_stamp = Some(stamp);
                }
                if let Some(path) = st.passkey_requests_path.as_ref() {
                    let stamp = save_pending_passkeys(path, &st.pending_passkeys)?;
                    st.passkey_requests_stamp = Some(stamp);
                }
            }

            for entry in audit_to_append {
                append_audit_unlocked(&mut st, entry)?;
            }

            let state = self.0.snapshot_unlocked(&st);
            Ok(LocalPolicyDecisionOutcome {
                state,
                resolved,
                resolved_passkeys,
                revoked_passkeys: Vec::new(),
            })
        })();
        match outcome {
            Ok(done) => {
                let metric_outcome = if apply_to_disk {
                    "approved"
                } else {
                    "rejected"
                };
                if !done.resolved.is_empty() {
                    metrics::counter!(
                        "steve_node_policy_approvals_total",
                        "outcome" => metric_outcome
                    )
                    .increment(done.resolved.len() as u64);
                }
                if !done.resolved_passkeys.is_empty() {
                    metrics::counter!(
                        "steve_node_policy_passkey_enroll_total",
                        "outcome" => metric_outcome
                    )
                    .increment(done.resolved_passkeys.len() as u64);
                }
                let _ = self.0.policy.changes.send(done.state.clone());
                Ok(done)
            }
            Err(err) => {
                if let Some(snap) = stale_emit {
                    let _ = self.0.policy.changes.send(snap);
                }
                Err(err)
            }
        }
    }

    /// Host-local-only approval: mutates `policy.json` or activates pending passkey enrollments
    /// atomically without restart, removes approved request(s), and notifies the Hub listener.
    /// NEVER exposed on [`steve_node_wire::NodeServer`].
    pub fn approve_policy_request_local(
        &self,
        request_id: Option<&str>,
        all: bool,
    ) -> ApiResult<LocalPolicyDecisionOutcome> {
        self.resolve_pending_decision(request_id, all, NodePolicyRequestStatus::Approved, true)
    }

    /// Host-local-only rejection: removes pending proposal(s) without changing `policy.json` or `passkeys.json`.
    /// NEVER exposed on [`steve_node_wire::NodeServer`].
    pub fn reject_policy_request_local(
        &self,
        request_id: Option<&str>,
        all: bool,
    ) -> ApiResult<LocalPolicyDecisionOutcome> {
        self.resolve_pending_decision(request_id, all, NodePolicyRequestStatus::Rejected, false)
    }
}
