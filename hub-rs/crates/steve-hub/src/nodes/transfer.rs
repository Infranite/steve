//! In-memory transfer progress and stall accounting for Node installs and Node upgrades.
//! Held strictly in memory: interrupted transfers after a Hub restart are settled, not resumed.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use steve_types::devices::NodeUpgradeTransferPath;
use tokio::sync::watch;
use tokio::time::Instant;

use super::now;

/// Maximum silence without any transfer progress or unpack completion before staging fails.
pub const STAGE_STALL: Duration = steve_node_wire::identity::UPGRADE_STAGE_STALL;
/// Window after the last progress instant during which a measured throughput rate stays fresh.
pub const RATE_FRESH: Duration = Duration::from_secs(3);
/// Extended rate freshness window when throughput is driven by periodic Node progress reports.
pub const NODE_RATE_FRESH: Duration = steve_node_wire::identity::UPGRADE_NODE_RATE_FRESH;
/// Minimum duration before a throughput estimate is published.
pub const RATE_MIN_ELAPSED: Duration = Duration::from_secs(1);
/// Minimum Hub read buffer size when per-Node download bandwidth pacing is active (4 KiB bounds
/// syscall overhead while keeping chunks well below the Node's 60 s per-read timeout even at the
/// 64 KiB/s rate floor).
pub const PACED_MIN_CHUNK_BYTES: usize = 4 * 1024;
/// Target slice cadence (~250 ms, ~4 chunks/sec) so progress displays, speed readouts, and cancel
/// wakeups stay smooth under low rate limits without starving connections.
pub const PACED_TARGET_SLICE_MS: u64 = 250;

/// Exact virtual-clock byte pacer using `u128` nanosecond remainders so arbitrary rates sustain
/// zero cumulative rounding drift and idle periods never accumulate burst debt credit.
#[derive(Debug)]
pub struct BytePacer {
    rate_bps: NonZeroU64,
    next_ready: Instant,
    rem_ns: u128,
}

impl BytePacer {
    pub fn new(rate_bps: NonZeroU64, now: Instant) -> Self {
        Self {
            rate_bps,
            next_ready: now,
            rem_ns: 0,
        }
    }

    pub fn rate_bps(&self) -> NonZeroU64 {
        self.rate_bps
    }

    pub fn set_rate(&mut self, rate_bps: NonZeroU64, now: Instant) {
        if self.rate_bps != rate_bps {
            self.rate_bps = rate_bps;
            self.rem_ns = 0;
            let max_pending = Duration::from_millis(PACED_TARGET_SLICE_MS);
            if self.next_ready > now + max_pending {
                self.next_ready = now + max_pending;
            }
        }
    }

    pub fn max_chunk_bytes_for_rate(rate_bps: NonZeroU64, default_max: usize) -> usize {
        let ceiling = default_max.max(1);
        let floor = PACED_MIN_CHUNK_BYTES.min(ceiling);
        let target = (rate_bps.get().saturating_mul(PACED_TARGET_SLICE_MS) / 1000) as usize;
        target.clamp(floor, ceiling)
    }

    pub fn max_chunk_bytes(&self, default_max: usize) -> usize {
        Self::max_chunk_bytes_for_rate(self.rate_bps, default_max)
    }

    pub fn reserve_wait(&mut self, bytes: u64, now: Instant) -> Duration {
        if bytes == 0 {
            return Duration::ZERO;
        }
        let base = self.next_ready.max(now);
        let total_ns = u128::from(bytes) * 1_000_000_000u128 + self.rem_ns;
        let rate = u128::from(self.rate_bps.get());
        let step_ns = total_ns / rate;
        self.rem_ns = total_ns % rate;
        let step = Duration::from_nanos(u64::try_from(step_ns).unwrap_or(u64::MAX));
        let target = base + step;
        self.next_ready = target;
        target.saturating_duration_since(now)
    }
}

struct NodeRateLimit {
    bps: NonZeroU64,
    pacer: Option<BytePacer>,
}

/// How far a remote install step or transfer is.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Progress {
    /// fetch: download, cached (a copy fetched before) or verify; send: send or unpack; setup: one of
    /// `SETUP_PHASES`
    pub phase: &'static str,
    /// Bytes so far.
    pub done: u64,
    pub total: Option<u64>,
    /// Bytes per second since the phase began.
    pub rate: Option<u64>,
}

/// Computes bytes/sec once at least [`RATE_MIN_ELAPSED`] has elapsed and bytes have moved.
pub fn compute_rate(bytes: u64, elapsed: Duration) -> Option<u64> {
    (elapsed >= RATE_MIN_ELAPSED && bytes > 0)
        .then(|| (bytes as f64 / elapsed.as_secs_f64()) as u64)
}

fn transfer_bytes_counter(path: NodeUpgradeTransferPath) -> &'static metrics::Counter {
    static HTTP: OnceLock<metrics::Counter> = OnceLock::new();
    static LINK: OnceLock<metrics::Counter> = OnceLock::new();
    static UNKNOWN: OnceLock<metrics::Counter> = OnceLock::new();
    match path {
        NodeUpgradeTransferPath::Http => HTTP.get_or_init(
            || metrics::counter!("steve_hub_node_upgrade_transfer_bytes_total", "path" => "http"),
        ),
        NodeUpgradeTransferPath::Link => LINK.get_or_init(
            || metrics::counter!("steve_hub_node_upgrade_transfer_bytes_total", "path" => "link"),
        ),
        NodeUpgradeTransferPath::Unknown => UNKNOWN.get_or_init(
            || metrics::counter!("steve_hub_node_upgrade_transfer_bytes_total", "path" => "unknown"),
        ),
    }
}

/// Public Devices snapshot of an active upgrade download during `staging`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TransferSnapshot {
    pub done: u64,
    pub total: u64,
    pub rate: Option<u64>,
    pub last_byte_at: Option<i64>,
    pub path: Option<NodeUpgradeTransferPath>,
    pub restarts: u32,
}

/// Monotonic stall-watchdog state observed by `Upgrades::wait_staging`.
#[derive(Clone, Debug)]
pub struct StagingState {
    pub started_at: Instant,
    pub last_byte_instant: Option<Instant>,
    pub completed_at: Option<Instant>,
    pub done: u64,
    pub session_high: u64,
    pub node_received: Option<u64>,
    pub total: u64,
    pub path: Option<NodeUpgradeTransferPath>,
    pub restarts: u32,
}

struct Entry {
    total: u64,
    done: u64,
    node_received: Option<u64>,
    highest_resume_start: u64,
    http_requests: u32,
    reconnects_since_new_bytes: u32,
    restarts: u32,
    path: Option<NodeUpgradeTransferPath>,
    started_at: Instant,
    node_received_started: Option<Instant>,
    last_byte_instant: Option<Instant>,
    last_byte_at: Option<i64>,
    session_started: Option<Instant>,
    session_served: u64,
    session_high: u64,
    completed_at: Option<Instant>,
    cancel_tx: watch::Sender<bool>,
}

impl Entry {
    fn new(total: u64) -> Self {
        let now_i = Instant::now();
        let (cancel_tx, _) = watch::channel(false);
        Self {
            total,
            done: 0,
            node_received: None,
            highest_resume_start: 0,
            http_requests: 0,
            reconnects_since_new_bytes: 0,
            restarts: 0,
            path: None,
            started_at: now_i,
            node_received_started: None,
            last_byte_instant: None,
            last_byte_at: None,
            session_started: None,
            session_served: 0,
            session_high: 0,
            completed_at: (total == 0).then_some(now_i),
            cancel_tx,
        }
    }
}

/// Per-operation in-memory transfer progress, active HTTP stream cancellation, and per-Node
/// download bandwidth pacing board.
/// Operation entries are created solely by [`TransferBoard::begin`] and retired solely by
/// [`TransferBoard::finish_staging`].
#[derive(Default)]
pub struct TransferBoard {
    ops: Mutex<HashMap<String, Entry>>,
    rate_limits: Mutex<HashMap<String, NodeRateLimit>>,
}

impl TransferBoard {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.ops.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_rates(&self) -> std::sync::MutexGuard<'_, HashMap<String, NodeRateLimit>> {
        self.rate_limits.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Updates or clears (`None`) the Hub-enforced download rate limit for `node_id` across both
    /// active and future transfers without granting burst credit when raised.
    pub fn sync_node_rate_limit(&self, node_id: &str, rate_bps: Option<NonZeroU64>) {
        let mut rates = self.lock_rates();
        match rate_bps {
            None => {
                rates.remove(node_id);
            }
            Some(bps) => {
                let now_i = Instant::now();
                match rates.get_mut(node_id) {
                    Some(state) => {
                        state.bps = bps;
                        if let Some(pacer) = state.pacer.as_mut() {
                            pacer.set_rate(bps, now_i);
                        }
                    }
                    None => {
                        rates.insert(node_id.to_string(), NodeRateLimit { bps, pacer: None });
                    }
                }
            }
        }
    }

    /// Returns the currently synced bandwidth cap for `node_id` (`None` = unlimited).
    pub fn node_rate_limit(&self, node_id: &str) -> Option<NonZeroU64> {
        self.lock_rates().get(node_id).map(|s| s.bps)
    }

    /// Chooses an adaptive read buffer size for `node_id` so low rate limits stream smooth slices.
    pub fn max_chunk_bytes_for(&self, node_id: &str, default_max: usize) -> usize {
        self.node_rate_limit(node_id)
            .map_or(default_max.max(1), |bps| {
                BytePacer::max_chunk_bytes_for_rate(bps, default_max)
            })
    }

    /// Reserves pacing delay against `node_id`'s shared byte budget and records throttling metrics
    /// when a rate limit is configured; returns `None` when unlimited.
    pub fn pace_chunk(
        &self,
        node_id: &str,
        path: NodeUpgradeTransferPath,
        bytes: u64,
        now: Instant,
    ) -> Option<Duration> {
        let wait = self.reserve_pace_wait(node_id, bytes, now)?;
        let path_label = path.metric_label();
        metrics::counter!(
            "steve_hub_node_upgrade_throttled_bytes_total",
            "path" => path_label,
        )
        .increment(bytes);
        metrics::histogram!(
            "steve_hub_node_upgrade_throttle_wait_seconds",
            "path" => path_label,
        )
        .record(wait.as_secs_f64());
        Some(wait)
    }

    /// Reserves pacing delay against `node_id`'s shared byte budget; returns `None` when unlimited.
    pub fn reserve_pace_wait(&self, node_id: &str, bytes: u64, now: Instant) -> Option<Duration> {
        let mut rates = self.lock_rates();
        let entry = rates.get_mut(node_id)?;
        let pacer = entry
            .pacer
            .get_or_insert_with(|| BytePacer::new(entry.bps, now));
        Some(pacer.reserve_wait(bytes, now))
    }

    /// Registers a `staging` transfer with known archive `total` bytes.
    pub fn begin(&self, op: &str, total: u64) {
        self.lock().insert(op.to_string(), Entry::new(total));
    }

    /// Returns whether `op` is currently registered as active in `staging`.
    pub fn is_active(&self, op: &str) -> bool {
        self.lock().contains_key(op)
    }

    /// Records a Node HTTP `GET /node/upgrades/{op}` stream opening at `start` and returns its
    /// cancel receiver (`None` if `op` has not begun or already left `staging`).
    /// Only refreshes the stall watchdog on reconnect when `start` strictly advances past the
    /// Node's previously confirmed offset, capping reconnect-only loops with zero newly received
    /// bytes to [`STAGE_STALL`].
    pub fn open_http(&self, op: &str, start: u64) -> Option<watch::Receiver<bool>> {
        let mut map = self.lock();
        let entry = map.get_mut(op)?;
        let now_i = Instant::now();
        let clamped = start.min(entry.total);
        entry.path = Some(NodeUpgradeTransferPath::Http);
        entry.http_requests = entry.http_requests.saturating_add(1);
        if entry.http_requests > 1 {
            entry.restarts = entry.restarts.saturating_add(1);
        }
        entry.session_started = Some(now_i);
        entry.session_served = 0;
        entry.session_high = clamped;
        if start < entry.done && entry.node_received.is_none_or(|r| r < entry.total) {
            entry.completed_at = None;
        }
        if entry.http_requests > 1 {
            let advanced = match entry.node_received {
                Some(prev) => {
                    if clamped > prev {
                        entry.node_received = Some(clamped);
                        entry.node_received_started.get_or_insert(entry.started_at);
                        true
                    } else {
                        false
                    }
                }
                None => start < entry.done && clamped > entry.highest_resume_start,
            };
            if advanced {
                entry.highest_resume_start = entry.highest_resume_start.max(clamped);
                entry.reconnects_since_new_bytes = 0;
                entry.last_byte_instant = Some(now_i);
                entry.last_byte_at = Some(now());
            } else {
                entry.reconnects_since_new_bytes =
                    entry.reconnects_since_new_bytes.saturating_add(1);
            }
        }
        Some(entry.cancel_tx.subscribe())
    }

    /// Records `len` served bytes at `offset` over `path` and refreshes the stall watchdog when
    /// progress advances. Ignored if `op` is no longer active on the board.
    pub fn record_chunk(
        &self,
        op: &str,
        path: NodeUpgradeTransferPath,
        offset: u64,
        len: u64,
        total: u64,
    ) {
        if len == 0 {
            return;
        }
        let now_i = Instant::now();
        let mut map = self.lock();
        let Some(entry) = map.get_mut(op) else {
            return;
        };
        if entry.total == 0 && total > 0 {
            entry.total = total;
            entry.completed_at = None;
        }
        if path == NodeUpgradeTransferPath::Link && offset == 0 && entry.done > 0 {
            entry.restarts = entry.restarts.saturating_add(1);
            entry.session_started = Some(now_i);
            entry.session_served = 0;
        }
        entry.path = Some(path);
        let end = offset.saturating_add(len).min(entry.total);
        let advanced_total = end > entry.done;
        let advanced_http_resume =
            path == NodeUpgradeTransferPath::Http && end > entry.session_high;
        if path == NodeUpgradeTransferPath::Http && end > entry.session_high {
            entry.session_high = end;
        }
        if advanced_total {
            entry.done = entry.done.max(end);
            entry.reconnects_since_new_bytes = 0;
            entry.last_byte_instant = Some(now_i);
            entry.last_byte_at = Some(now());
        } else if (advanced_http_resume
            && entry.node_received.is_none()
            && entry.reconnects_since_new_bytes == 0)
            || entry.last_byte_instant.is_none()
        {
            entry.last_byte_instant = Some(now_i);
            entry.last_byte_at = Some(now());
        }
        entry.session_started.get_or_insert(now_i);
        entry.session_served = entry.session_served.saturating_add(len);
        if end >= entry.total {
            entry.completed_at.get_or_insert(now_i);
        }
        transfer_bytes_counter(path).increment(len);
    }

    /// Records the Node's own monotonically advancing received byte count during `staging`,
    /// refreshing the stall watchdog even when the Hub already flushed through a proxy buffer.
    pub fn record_node_received(&self, op: &str, received: u64) {
        let mut map = self.lock();
        let Some(entry) = map.get_mut(op) else {
            return;
        };
        let clamped = received.min(entry.total);
        if entry.node_received.is_none_or(|prev| clamped > prev) {
            let now_i = Instant::now();
            entry.node_received = Some(clamped);
            entry.node_received_started.get_or_insert(entry.started_at);
            entry.highest_resume_start = entry.highest_resume_start.max(clamped);
            entry.reconnects_since_new_bytes = 0;
            entry.last_byte_instant = Some(now_i);
            entry.last_byte_at = Some(now());
            if clamped >= entry.total {
                entry.completed_at.get_or_insert(now_i);
            }
        }
    }

    pub fn staging_state(&self, op: &str) -> Option<StagingState> {
        self.lock().get(op).map(|e| StagingState {
            started_at: e.started_at,
            last_byte_instant: e.last_byte_instant,
            completed_at: e.completed_at,
            done: e.done,
            session_high: e.session_high,
            node_received: e.node_received,
            total: e.total,
            path: e.path,
            restarts: e.restarts,
        })
    }

    pub fn snapshot(&self, op: &str) -> Option<TransferSnapshot> {
        self.lock().get(op).map(|e| {
            let (done, rate) = match e.node_received {
                Some(received) => {
                    let rate = if received < e.total
                        && e.last_byte_instant
                            .is_some_and(|t| t.elapsed() <= NODE_RATE_FRESH)
                    {
                        e.node_received_started
                            .and_then(|s| compute_rate(received, s.elapsed()))
                    } else {
                        None
                    };
                    (received, rate)
                }
                None => {
                    let rate = if e.done < e.total
                        && e.last_byte_instant
                            .is_some_and(|t| t.elapsed() <= RATE_FRESH)
                    {
                        e.session_started
                            .and_then(|s| compute_rate(e.session_served, s.elapsed()))
                    } else {
                        None
                    };
                    (e.done, rate)
                }
            };
            TransferSnapshot {
                done,
                total: e.total,
                rate,
                last_byte_at: e.last_byte_at,
                path: e.path,
                restarts: e.restarts,
            }
        })
    }

    /// Ends tracking for `op` and wakes all active HTTP streams so they close immediately.
    pub fn finish_staging(&self, op: &str) {
        if let Some(entry) = self.lock().remove(op) {
            let _ = entry.cancel_tx.send(true);
        }
    }

    #[cfg(test)]
    fn pacer_rate(&self, node_id: &str) -> Option<NonZeroU64> {
        self.lock_rates()
            .get(node_id)
            .and_then(|s| s.pacer.as_ref().map(BytePacer::rate_bps))
    }
}

/// Human-readable byte count matching `web/src/devices-install.ts` (`formatBytes`).
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut idx = 0usize;
    while v >= 1024.0 && idx < UNITS.len() - 1 {
        v /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else if v >= 100.0 {
        format!("{:.0} {}", v, UNITS[idx])
    } else {
        format!("{:.1} {}", v, UNITS[idx])
    }
}

pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else if secs >= 60 {
        format!("{} min {} s", secs / 60, secs % 60)
    } else if secs >= 1 && d.subsec_millis() == 0 {
        format!("{secs} s")
    } else {
        format!("{} ms", d.as_millis())
    }
}

pub fn format_stall_error(
    done: u64,
    total: u64,
    path: Option<NodeUpgradeTransferPath>,
    stall: Duration,
) -> String {
    match path {
        Some(p) => format!(
            "served {} of {} via {}; no new progress for {}",
            format_bytes(done),
            format_bytes(total),
            p.display_label(),
            format_duration(stall),
        ),
        None => format!(
            "served {} of {}; no new progress for {}",
            format_bytes(done),
            format_bytes(total),
            format_duration(stall),
        ),
    }
}

pub fn format_unpack_timeout(
    done: u64,
    total: u64,
    path: Option<NodeUpgradeTransferPath>,
    limit: Duration,
) -> String {
    let via = path
        .map(|p| format!(" via {}", p.display_label()))
        .unwrap_or_default();
    format!(
        "served {} of {}{}; no progress or unpack confirmation from the node for {}",
        format_bytes(done),
        format_bytes(total),
        via,
        format_duration(limit),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn unknown_or_finished_ops_never_create_or_resurrect_entries() {
        let board = TransferBoard::default();
        assert!(board.open_http("missing", 0).is_none());
        board.record_chunk("missing", NodeUpgradeTransferPath::Http, 0, 64, 1000);
        board.record_node_received("missing", 64);
        assert!(board.snapshot("missing").is_none());

        board.begin("op_1", 1000);
        assert!(board.is_active("op_1"));
        let mut rx = board.open_http("op_1", 0).expect("active op returns watch");
        board.finish_staging("op_1");
        assert!(!board.is_active("op_1"));
        assert!(*rx.borrow_and_update());
        assert!(board.open_http("op_1", 0).is_none());
        board.record_chunk("op_1", NodeUpgradeTransferPath::Http, 0, 128, 1000);
        board.record_chunk("op_1", NodeUpgradeTransferPath::Link, 0, 128, 1000);
        assert!(board.snapshot("op_1").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn link_high_water_mark_and_restart_accounting() {
        let board = TransferBoard::default();
        board.begin("op_link", 1000);
        board.record_chunk("op_link", NodeUpgradeTransferPath::Link, 0, 400, 1000);
        let t1 = board
            .staging_state("op_link")
            .unwrap()
            .last_byte_instant
            .unwrap();

        tokio::time::advance(Duration::from_secs(5)).await;
        // Re-reading an already-sent prefix must NOT extend the watchdog deadline.
        board.record_chunk("op_link", NodeUpgradeTransferPath::Link, 0, 400, 1000);
        let st = board.staging_state("op_link").unwrap();
        assert_eq!(st.last_byte_instant, Some(t1));
        assert_eq!(st.done, 400);
        assert_eq!(st.restarts, 1);

        // Advancing past `done` refreshes the watchdog timestamp.
        board.record_chunk("op_link", NodeUpgradeTransferPath::Link, 400, 200, 1000);
        let st2 = board.staging_state("op_link").unwrap();
        assert_eq!(st2.done, 600);
        assert!(st2.last_byte_instant.unwrap() > t1);
    }

    #[tokio::test(start_paused = true)]
    async fn http_resume_clears_completed_at_and_tracks_restarts_and_rate_freshness() {
        let board = TransferBoard::default();
        board.begin("op_http", 1000);
        assert!(board.open_http("op_http", 0).is_some());
        tokio::time::advance(Duration::from_secs(2)).await;
        board.record_chunk("op_http", NodeUpgradeTransferPath::Http, 0, 1000, 1000);

        let st_done = board.staging_state("op_http").unwrap();
        assert!(st_done.completed_at.is_some());
        assert_eq!(st_done.session_high, 1000);
        let snap_done = board.snapshot("op_http").unwrap();
        assert_eq!(snap_done.rate, None, "no rate once Hub reached total");

        // Proxy buffered the whole response; Node reconnects from byte 400 after 50 s.
        tokio::time::advance(Duration::from_secs(50)).await;
        assert!(board.open_http("op_http", 400).is_some());
        let st_resumed = board.staging_state("op_http").unwrap();
        assert_eq!(st_resumed.restarts, 1);
        assert_eq!(st_resumed.session_high, 400);
        assert!(
            st_resumed.completed_at.is_none(),
            "resuming below done clears completed_at"
        );
        let t_resume = st_resumed.last_byte_instant.unwrap();

        tokio::time::advance(Duration::from_secs(10)).await;
        // Resumed chunks below global `done` (400..700 <= 1000) still count as live progress!
        board.record_chunk("op_http", NodeUpgradeTransferPath::Http, 400, 300, 1000);
        let st_mid = board.staging_state("op_http").unwrap();
        assert_eq!(st_mid.session_high, 700);
        assert!(st_mid.completed_at.is_none());
        assert!(st_mid.last_byte_instant.unwrap() > t_resume);

        // Final chunk sets `completed_at` once more.
        board.record_chunk("op_http", NodeUpgradeTransferPath::Http, 700, 300, 1000);
        assert!(
            board
                .staging_state("op_http")
                .unwrap()
                .completed_at
                .is_some()
        );

        // Rate freshness window test on an in-flight download.
        board.begin("op_rate", 10_000);
        assert!(board.open_http("op_rate", 0).is_some());
        tokio::time::advance(Duration::from_secs(2)).await;
        board.record_chunk("op_rate", NodeUpgradeTransferPath::Http, 0, 2_000, 10_000);
        assert_eq!(board.snapshot("op_rate").unwrap().rate, Some(1_000));
        tokio::time::advance(RATE_FRESH + Duration::from_millis(1)).await;
        assert_eq!(board.snapshot("op_rate").unwrap().rate, None);
        assert_eq!(compute_rate(500, Duration::from_millis(500)), None);
        assert_eq!(compute_rate(0, Duration::from_secs(5)), None);
    }

    #[tokio::test(start_paused = true)]
    async fn node_received_drives_snapshot_and_refreshes_watchdog_monotonically() {
        let board = TransferBoard::default();
        board.begin("op_node", 1000);
        assert!(board.open_http("op_node", 0).is_some());
        board.record_chunk("op_node", NodeUpgradeTransferPath::Http, 0, 1000, 1000);

        tokio::time::advance(Duration::from_secs(30)).await;
        board.record_node_received("op_node", 250);
        let t1 = board
            .staging_state("op_node")
            .unwrap()
            .last_byte_instant
            .unwrap();
        assert_eq!(board.snapshot("op_node").unwrap().done, 250);

        // Duplicate or regressing Node reports do not advance or refresh the clock.
        tokio::time::advance(Duration::from_secs(20)).await;
        board.record_node_received("op_node", 200);
        board.record_node_received("op_node", 250);
        assert_eq!(
            board.staging_state("op_node").unwrap().last_byte_instant,
            Some(t1)
        );
        assert_eq!(board.snapshot("op_node").unwrap().done, 250);

        // Once the Node already reported all bytes received, a late Range reconnect keeps completed_at.
        board.record_node_received("op_node", 1000);
        assert!(board.open_http("op_node", 900).is_some());
        assert!(
            board
                .staging_state("op_node")
                .unwrap()
                .completed_at
                .is_some()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn empty_http_reconnects_without_new_bytes_never_refresh_watchdog() {
        let board = TransferBoard::default();
        board.begin("op_reconn", 1000);
        assert!(board.open_http("op_reconn", 0).is_some());
        board.record_chunk("op_reconn", NodeUpgradeTransferPath::Http, 0, 1000, 1000);

        tokio::time::advance(Duration::from_secs(60)).await;
        // First resume at 400 advances past initial offset 0 and refreshes once.
        assert!(board.open_http("op_reconn", 400).is_some());
        let t_first = board
            .staging_state("op_reconn")
            .unwrap()
            .last_byte_instant
            .unwrap();

        // Repeated reconnects at the same (or lower) offset — even if a buffering proxy absorbs
        // replayed bytes — never advance the stall watchdog.
        for start in [400, 300, 0, 400] {
            tokio::time::advance(Duration::from_secs(120)).await;
            assert!(board.open_http("op_reconn", start).is_some());
            board.record_chunk(
                "op_reconn",
                NodeUpgradeTransferPath::Http,
                start,
                1000 - start,
                1000,
            );
            assert_eq!(
                board.staging_state("op_reconn").unwrap().last_byte_instant,
                Some(t_first)
            );
        }

        // Reporting node_received locks out unadvanced proxy drains too; only strictly higher
        // offsets or higher node_received advance the deadline.
        board.begin("op_reported", 1000);
        assert!(board.open_http("op_reported", 0).is_some());
        board.record_chunk("op_reported", NodeUpgradeTransferPath::Http, 0, 1000, 1000);
        board.record_node_received("op_reported", 250);
        let t_rep = board
            .staging_state("op_reported")
            .unwrap()
            .last_byte_instant
            .unwrap();
        tokio::time::advance(Duration::from_secs(180)).await;
        assert!(board.open_http("op_reported", 250).is_some());
        board.record_chunk("op_reported", NodeUpgradeTransferPath::Http, 250, 750, 1000);
        assert_eq!(
            board
                .staging_state("op_reported")
                .unwrap()
                .last_byte_instant,
            Some(t_rep)
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(board.open_http("op_reported", 400).is_some());
        let st_adv = board.staging_state("op_reported").unwrap();
        assert_eq!(st_adv.node_received, Some(400));
        assert!(st_adv.last_byte_instant.unwrap() > t_rep);
    }

    #[tokio::test(start_paused = true)]
    async fn byte_pacer_and_transfer_board_enforce_rates_without_drift_or_burst_credit() {
        let board = TransferBoard::default();
        assert_eq!(
            board.reserve_pace_wait("n_fast", 65_536, Instant::now()),
            None,
            "unlimited node is never throttled"
        );

        // 1. 1 MiB at 256 KiB/s finishes in exact 4.000 s.
        let cap_256k = NonZeroU64::new(256 * 1024).unwrap();
        board.sync_node_rate_limit("n_a", Some(cap_256k));
        let start = Instant::now();
        let chunk = board.max_chunk_bytes_for("n_a", 64 * 1024);
        assert_eq!(chunk, 64 * 1024);
        let mut sent = 0u64;
        while sent < 1024 * 1024 {
            let step = chunk as u64;
            if let Some(wait) = board.reserve_pace_wait("n_a", step, Instant::now())
                && !wait.is_zero()
            {
                tokio::time::sleep(wait).await;
            }
            sent += step;
        }
        assert_eq!(start.elapsed(), Duration::from_secs(4));

        // 2. Idle pause does NOT accumulate burst debt credit.
        tokio::time::advance(Duration::from_secs(10)).await;
        let t_after_idle = Instant::now();
        let after_pause_wait = board
            .reserve_pace_wait("n_a", 128 * 1024, t_after_idle)
            .unwrap();
        assert_eq!(after_pause_wait, Duration::from_millis(500));

        // 3. Prime rate across uneven chunk sizes has zero cumulative drift (within 1%).
        let prime_rate = NonZeroU64::new(100_003).unwrap();
        let mut pacer = BytePacer::new(prime_rate, Instant::now());
        let prime_start = Instant::now();
        let mut prime_sent = 0u64;
        for sz in [1_111u64, 7_919, 13_007, 4_099, 25_001, 48_866] {
            let wait = pacer.reserve_wait(sz, Instant::now());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
            prime_sent += sz;
        }
        assert_eq!(prime_sent, 100_003);
        let elapsed = prime_start.elapsed();
        assert!(
            elapsed.abs_diff(Duration::from_secs(1)) <= Duration::from_millis(10),
            "prime rate total duration drifted: {elapsed:?}"
        );

        // 4. Two concurrent streams on the same Node share one budget and live rate updates work.
        let cap_128k = NonZeroU64::new(128 * 1024).unwrap();
        board.sync_node_rate_limit("n_shared", Some(cap_128k));
        let shared_start = Instant::now();
        let w1 = board
            .reserve_pace_wait("n_shared", 64 * 1024, shared_start)
            .unwrap();
        let w2 = board
            .reserve_pace_wait("n_shared", 64 * 1024, shared_start)
            .unwrap();
        assert_eq!(w1, Duration::from_millis(500));
        assert_eq!(w2, Duration::from_millis(1000));
        let cap_512k = NonZeroU64::new(512 * 1024).unwrap();
        board.sync_node_rate_limit("n_shared", Some(cap_512k));
        assert_eq!(board.pacer_rate("n_shared"), Some(cap_512k));
        board.sync_node_rate_limit("n_shared", None);
        assert_eq!(
            board.reserve_pace_wait("n_shared", 64 * 1024, Instant::now()),
            None
        );
    }
}
