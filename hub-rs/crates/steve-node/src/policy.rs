//! Live `policy.json` hot-reload and host-confirmed policy change proposal state for [`LocalNode`].
//!
//! Security boundary:
//! - Only the Node host (`steve node policy set|approve` or editing `<STEVE_HOME>/policy.json`)
//!   may write `policy.json` or widen [`PolicyCeiling`].
//! - Hub RPCs (`request_policy_change`, `cancel_policy_change`) only manage pending proposals in
//!   `<STEVE_HOME>/node/policy/requests.json` and NEVER mutate `policy.json` or `Inner::ceiling`.
//! - When `policy.json` becomes malformed on disk, [`LocalNode`] retains its previous valid
//!   [`PolicyCeiling`], surfaces `reload_error` in [`NodePolicyState`], and never interrupts
//!   running turns or silently reverts to defaults.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use sha2::{Digest as _, Sha256};
use steve_node_api::*;
use tokio::sync::broadcast;

use crate::{Inner, LocalNode, PolicyCeiling, now};

/// Concurrent command (`exec`) slots unlocked when a remote Node's `policy.json` allows `exec`.
pub const REMOTE_EXEC_CAPACITY: u32 = 4;
/// Concurrent think/research job slots unlocked when a remote Node's `policy.json` allows `jobs`.
pub const REMOTE_JOB_CAPACITY: u32 = 4;
/// Cadence at which a configurable Node checks `policy.json` for external edits and prunes expired requests.
pub const POLICY_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Maximum length of the sanitized `requested_by` label stored on a pending proposal.
const MAX_REQUESTER_LEN: usize = 64;
/// Capacity of the in-process policy state broadcast channel.
const POLICY_CHANNEL_CAPACITY: usize = 32;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Best-effort local host notification hook invoked when a Hub submits a new policy proposal.
/// Implementations must never approve or apply a change automatically.
pub trait PolicyNotifier: Send + Sync {
    fn notify_request(&self, req: &NodePolicyRequestView);
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    exists: bool,
    len: u64,
    modified: Option<SystemTime>,
    digest: [u8; 32],
}

impl FileStamp {
    fn missing() -> Self {
        Self {
            exists: false,
            len: 0,
            modified: None,
            digest: [0u8; 32],
        }
    }

    fn from_bytes(modified: Option<SystemTime>, bytes: &[u8]) -> Self {
        Self {
            exists: true,
            len: bytes.len() as u64,
            modified,
            digest: Sha256::digest(bytes).into(),
        }
    }

    fn read(path: &Path) -> std::io::Result<(Self, Option<Vec<u8>>)> {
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

struct PolicyInner {
    configurable: bool,
    policy_path: Option<PathBuf>,
    requests_path: Option<PathBuf>,
    pending: Vec<NodePolicyRequestView>,
    reload_error: Option<String>,
    last_stamp: Option<FileStamp>,
    notifier: Option<Arc<dyn PolicyNotifier>>,
}

pub(crate) struct PolicyController {
    inner: Mutex<PolicyInner>,
    changes: broadcast::Sender<NodePolicyState>,
}

impl Default for PolicyController {
    fn default() -> Self {
        let (changes, _) = broadcast::channel(POLICY_CHANNEL_CAPACITY);
        Self {
            inner: Mutex::new(PolicyInner {
                configurable: false,
                policy_path: None,
                requests_path: None,
                pending: Vec::new(),
                reload_error: None,
                last_stamp: None,
                notifier: None,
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

fn load_requests(path: &Path, now_ms: i64) -> Vec<NodePolicyRequestView> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(mut list) = serde_json::from_slice::<Vec<NodePolicyRequestView>>(&bytes) else {
        tracing::warn!(path = %path.display(), "ignoring unreadable pending policy requests file");
        return Vec::new();
    };
    list.retain(|r| r.status == NodePolicyRequestStatus::Pending && r.expires_at > now_ms);
    let mut by_key: std::collections::BTreeMap<NodePolicyKey, NodePolicyRequestView> =
        std::collections::BTreeMap::new();
    for req in list {
        let key = req.change.key();
        let replace = by_key
            .get(&key)
            .is_none_or(|prev| req.created_at >= prev.created_at);
        if replace {
            by_key.insert(key, req);
        }
    }
    let mut deduped: Vec<NodePolicyRequestView> = by_key.into_values().collect();
    deduped.sort_by_key(|r| (r.created_at, r.request_id.clone()));
    deduped.truncate(NODE_POLICY_MAX_PENDING_REQUESTS);
    deduped
}

fn save_requests(path: &Path, items: &[NodePolicyRequestView]) -> ApiResult<()> {
    let mut bytes = serde_json::to_vec_pretty(items)
        .map_err(|e| Error::new(Code::Internal, format!("encoding policy requests: {e}")))?;
    bytes.push(b'\n');
    write_atomic_private(path, &bytes)
        .map_err(|e| Error::new(Code::Internal, format!("writing policy requests: {e}")))
}

fn read_strict_policy(path: &Path) -> std::result::Result<(NodePolicyView, FileStamp), String> {
    let (stamp, bytes) =
        FileStamp::read(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let Some(bytes) = bytes else {
        return Ok((NodePolicyView::default(), stamp));
    };
    let file: NodePolicyFile = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{} does not parse: {e}", path.display()))?;
    Ok((NodePolicyView::from(file), stamp))
}

fn write_strict_policy(path: &Path, view: &NodePolicyView) -> ApiResult<FileStamp> {
    let file = NodePolicyFile::from(view.clone());
    let mut bytes = serde_json::to_vec_pretty(&file)
        .map_err(|e| Error::new(Code::Internal, format!("encoding policy.json: {e}")))?;
    bytes.push(b'\n');
    write_atomic_private(path, &bytes)
        .map_err(|e| Error::new(Code::Internal, format!("writing {}: {e}", path.display())))?;
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    Ok(FileStamp::from_bytes(modified, &bytes))
}

fn sanitize_requester(raw: Option<&str>) -> Option<String> {
    raw.map(|s| {
        s.chars()
            .filter(|c| !c.is_control())
            .take(MAX_REQUESTER_LEN)
            .collect::<String>()
    })
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty())
}

fn new_request_id() -> String {
    let id = uuid::Uuid::new_v4();
    format!("pol_{}", hex::encode(&id.as_bytes()[..4]))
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

fn select_requests(
    active: &[NodePolicyRequestView],
    request_id: Option<&str>,
    all: bool,
) -> ApiResult<Vec<usize>> {
    if request_id.is_some() && all {
        return Err(Error::new(
            Code::Invalid,
            "cannot combine a specific request id with --all",
        ));
    }
    if all {
        if active.is_empty() {
            return Err(Error::new(
                Code::NotFound,
                "no pending policy requests to process",
            ));
        }
        return Ok((0..active.len()).collect());
    }
    if let Some(id) = request_id {
        let idx = active
            .iter()
            .position(|r| r.request_id == id)
            .ok_or_else(|| {
                Error::new(
                    Code::NotFound,
                    format!("pending policy request {id} not found"),
                )
            })?;
        return Ok(vec![idx]);
    }
    match active.len() {
        0 => Err(Error::new(
            Code::NotFound,
            "no pending policy requests to process",
        )),
        1 => Ok(vec![0]),
        n => Err(Error::new(
            Code::Invalid,
            format!("{n} pending policy requests exist; specify <request_id> or pass --all"),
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
            self.job_capacity_when_allowed.load(Ordering::Acquire)
        } else {
            0
        }
    }

    fn snapshot_unlocked(&self, state: &PolicyInner) -> NodePolicyState {
        NodePolicyState {
            policy: NodePolicyView::from(&self.ceiling()),
            pending_requests: state.pending.clone(),
            configurable: state.configurable,
            reload_error: state.reload_error.clone(),
        }
    }

    pub(crate) fn reload_policy(&self, force: bool) -> NodePolicyState {
        let now_ms = now();
        let mut emit = None;
        let out = {
            let mut st = self.policy.inner.lock().unwrap();
            let expired = prune_expired(&mut st.pending, now_ms);
            let mut requests_dirty = !expired.is_empty();
            let mut changed = !expired.is_empty();

            if let Some(path) = st.policy_path.clone() {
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
                            if old_ceiling != new_ceiling {
                                *self.ceiling.write().unwrap() = new_ceiling;
                                changed = true;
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

    /// Enables live `policy.json` hot-reload and host-confirmed policy proposals for this Node.
    pub fn enable_policy_control(
        &self,
        steve_home: PathBuf,
        exec_capacity_when_allowed: u32,
        job_capacity_when_allowed: u32,
        notifier: Option<Arc<dyn PolicyNotifier>>,
    ) {
        self.0
            .exec_capacity_when_allowed
            .store(exec_capacity_when_allowed, Ordering::Release);
        self.0
            .job_capacity_when_allowed
            .store(job_capacity_when_allowed, Ordering::Release);
        let policy_path = steve_home.join(NODE_POLICY_FILE);
        let requests_path = steve_home.join(NODE_POLICY_REQUESTS_FILE);
        let now_ms = now();
        let pending = load_requests(&requests_path, now_ms);
        {
            let mut st = self.0.policy.inner.lock().unwrap();
            st.configurable = true;
            st.policy_path = Some(policy_path);
            st.requests_path = Some(requests_path);
            st.pending = pending;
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

    /// Current policy ceiling, pending local-confirmation requests, and reload status.
    pub fn policy_state(&self) -> NodePolicyState {
        let now_ms = now();
        let mut emit = None;
        let out = {
            let mut st = self.0.policy.inner.lock().unwrap();
            let expired = prune_expired(&mut st.pending, now_ms);
            if !expired.is_empty() {
                if let Some(req_path) = st.requests_path.as_ref()
                    && let Err(e) = save_requests(req_path, &st.pending)
                {
                    tracing::warn!("persisting pruned policy requests: {e}");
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
        let now_ms = now();
        let mut notify_target: Option<(Arc<dyn PolicyNotifier>, NodePolicyRequestView)> = None;
        let snap = {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy change requests are not enabled on this node",
                ));
            }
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
        // Hub-initiated RPCs return the updated NodePolicyState directly; `policy.changes` is
        // reserved for host-local changes (reload, local approve/reject, expiry pruning) so Hub
        // proposals do not trigger a redundant `node.host` RPC and SSE refresh.
        Ok(snap)
    }

    /// Hub-facing cancellation RPC implementation: removes a pending proposal without modifying `policy.json`.
    pub(crate) async fn cancel_policy_change_impl(
        &self,
        request_id: String,
    ) -> ApiResult<NodePolicyState> {
        let now_ms = now();
        let snap = {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy change requests are not enabled on this node",
                ));
            }
            let expired = prune_expired(&mut st.pending, now_ms);
            let before_len = st.pending.len();
            st.pending.retain(|r| r.request_id != request_id);
            let removed = st.pending.len() != before_len;
            if (!expired.is_empty() || removed)
                && let Some(path) = st.requests_path.as_ref()
            {
                save_requests(path, &st.pending)?;
            }
            if !removed {
                return Err(Error::new(
                    Code::NotFound,
                    format!("pending policy request {request_id} not found"),
                ));
            }
            self.0.snapshot_unlocked(&st)
        };
        metrics::counter!("steve_node_policy_requests_total", "outcome" => "cancelled")
            .increment(1);
        Ok(snap)
    }

    /// Host-local-only decision on pending request(s): shared validation, expiry pruning, and
    /// request selection before either applying (`approve`) or discarding (`reject`).
    fn resolve_pending_decision(
        &self,
        request_id: Option<&str>,
        all: bool,
        new_status: NodePolicyRequestStatus,
        apply_to_disk: bool,
    ) -> ApiResult<LocalPolicyDecisionOutcome> {
        let now_ms = now();
        let mut stale_emit = None;
        let outcome = (|| -> ApiResult<LocalPolicyDecisionOutcome> {
            let mut st = self.0.policy.inner.lock().unwrap();
            if !st.configurable {
                return Err(Error::new(
                    Code::Forbidden,
                    "policy control is not enabled on this node",
                ));
            }
            let expired = prune_expired(&mut st.pending, now_ms);
            let expired_dirty = !expired.is_empty();
            if expired_dirty {
                if let Some(path) = st.requests_path.as_ref() {
                    let _ = save_requests(path, &st.pending);
                }
                stale_emit = Some(self.0.snapshot_unlocked(&st));
            }
            if let Some(id) = request_id
                && expired.iter().any(|r| r.request_id == id)
            {
                return Err(Error::new(
                    Code::Stale,
                    format!("policy request {id} expired; submit a new request from the Hub"),
                ));
            }
            let indices = select_requests(&st.pending, request_id, all)?;
            if apply_to_disk {
                let policy_path = st
                    .policy_path
                    .clone()
                    .ok_or_else(|| Error::new(Code::Internal, "policy path unset"))?;
                let (mut view, _) =
                    read_strict_policy(&policy_path).map_err(|e| Error::new(Code::Invalid, e))?;
                for &idx in &indices {
                    st.pending[idx].change.apply(&mut view);
                }
                let new_stamp = write_strict_policy(&policy_path, &view)?;
                *self.0.ceiling.write().unwrap() = PolicyCeiling::from(&view);
                st.last_stamp = Some(new_stamp);
                st.reload_error = None;
            }
            let mut resolved = Vec::with_capacity(indices.len());
            let mut remaining = Vec::with_capacity(st.pending.len());
            for (idx, mut req) in st.pending.drain(..).enumerate() {
                if indices.contains(&idx) {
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
            let state = self.0.snapshot_unlocked(&st);
            Ok(LocalPolicyDecisionOutcome { state, resolved })
        })();
        match outcome {
            Ok(done) => {
                let metric_outcome = if apply_to_disk {
                    "approved"
                } else {
                    "rejected"
                };
                metrics::counter!("steve_node_policy_approvals_total", "outcome" => metric_outcome)
                    .increment(done.resolved.len() as u64);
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

    /// Host-local-only approval: mutates `policy.json` atomically, updates [`Inner::ceiling`]
    /// without restart, removes approved request(s), and notifies the Hub listener.
    /// NEVER exposed on [`steve_node_wire::NodeServer`].
    pub fn approve_policy_request_local(
        &self,
        request_id: Option<&str>,
        all: bool,
    ) -> ApiResult<LocalPolicyDecisionOutcome> {
        self.resolve_pending_decision(request_id, all, NodePolicyRequestStatus::Approved, true)
    }

    /// Host-local-only rejection: removes pending proposal(s) without changing `policy.json`.
    /// NEVER exposed on [`steve_node_wire::NodeServer`].
    pub fn reject_policy_request_local(
        &self,
        request_id: Option<&str>,
        all: bool,
    ) -> ApiResult<LocalPolicyDecisionOutcome> {
        self.resolve_pending_decision(request_id, all, NodePolicyRequestStatus::Rejected, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_requests_deduplicates_per_key_and_enforces_key_cap() {
        let dir = tempfile::tempdir().unwrap();
        let req_path = dir.path().join("requests.json");
        let now_ms = 1_000_000;
        let items = vec![
            NodePolicyRequestView {
                request_id: "pol_old_exec".into(),
                change: NodePolicyChange::Exec(true),
                status: NodePolicyRequestStatus::Pending,
                requested_by: None,
                created_at: now_ms - 5_000,
                expires_at: now_ms + 60_000,
                resolved_at: None,
            },
            NodePolicyRequestView {
                request_id: "pol_new_exec".into(),
                change: NodePolicyChange::Exec(false),
                status: NodePolicyRequestStatus::Pending,
                requested_by: None,
                created_at: now_ms - 1_000,
                expires_at: now_ms + 60_000,
                resolved_at: None,
            },
            NodePolicyRequestView {
                request_id: "pol_jobs".into(),
                change: NodePolicyChange::Jobs(true),
                status: NodePolicyRequestStatus::Pending,
                requested_by: None,
                created_at: now_ms - 4_000,
                expires_at: now_ms + 60_000,
                resolved_at: None,
            },
            NodePolicyRequestView {
                request_id: "pol_net".into(),
                change: NodePolicyChange::FullNetwork(false),
                status: NodePolicyRequestStatus::Pending,
                requested_by: None,
                created_at: now_ms - 3_000,
                expires_at: now_ms + 60_000,
                resolved_at: None,
            },
            NodePolicyRequestView {
                request_id: "pol_perm".into(),
                change: NodePolicyChange::MaxPermissions(NodePolicyPermission::FullAccess),
                status: NodePolicyRequestStatus::Pending,
                requested_by: None,
                created_at: now_ms - 2_000,
                expires_at: now_ms + 60_000,
                resolved_at: None,
            },
            NodePolicyRequestView {
                request_id: "pol_expired".into(),
                change: NodePolicyChange::Jobs(false),
                status: NodePolicyRequestStatus::Pending,
                requested_by: None,
                created_at: now_ms - 10_000,
                expires_at: now_ms - 1,
                resolved_at: None,
            },
        ];
        save_requests(&req_path, &items).unwrap();

        let loaded = load_requests(&req_path, now_ms);
        assert_eq!(loaded.len(), NODE_POLICY_MAX_PENDING_REQUESTS);
        assert_eq!(loaded.len(), 4);
        assert!(loaded.iter().any(|r| r.request_id == "pol_new_exec"));
        assert!(!loaded.iter().any(|r| r.request_id == "pol_old_exec"));
        assert!(!loaded.iter().any(|r| r.request_id == "pol_expired"));
    }
}
