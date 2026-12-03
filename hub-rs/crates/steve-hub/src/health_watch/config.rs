//! Named configurable thresholds for B-24 unified deterministic health watch.

use std::time::Duration;

use steve_core::workspace::DiskPolicy;
use steve_types::HealthWatchThresholds;

use crate::config::ConfigError;

/// Default periodic sweep cadence (aligns with `nodes.vitals` and `nodes.handover`).
pub const DEFAULT_SWEEP_INTERVAL_SECS: u64 = 60;
/// Delay after Hub boot before the first automatic sweep so local services finish linking.
pub const INITIAL_SWEEP_DELAY_SECS: u64 = 30;
/// Default inbound silence window for active IM channels (catches multi-day silent push death on day 1).
pub const DEFAULT_CHANNEL_INBOUND_SILENCE_HOURS: u64 = 24;
/// Default startup grace period for newly enabled channels before alerting on zero inbound traffic.
pub const DEFAULT_CHANNEL_STARTUP_GRACE_HOURS: u64 = 24;
/// Default consecutive failed/unknown outbound messages before raising an outbound alert.
pub const DEFAULT_OUTBOUND_CONSECUTIVE_FAILS: u32 = 3;
/// Default trailing window for consecutive outbound failures so ancient dormant failures don't re-alert.
pub const DEFAULT_OUTBOUND_FAILURE_WINDOW_HOURS: u64 = 24;
/// Default recovery hysteresis above `disk.low` to prevent flapping around the watermark boundary.
pub const DEFAULT_DISK_HYSTERESIS_GB: u64 = 2;
/// Default unlinked duration before alerting that a live Node is offline.
pub const DEFAULT_NODE_OFFLINE_MINS: u64 = 15;
/// Default grace period for rolling Node upgrades before alerting that a live Node lags behind Hub.
pub const DEFAULT_NODE_VERSION_GRACE_MINS: u64 = 30;
/// Default minimum lifetime before an unmanaged Steve process or rehearsal LaunchAgent is flagged.
pub const DEFAULT_ORPHAN_MIN_AGE_SECS: u64 = 120;
/// Default cadence multiplier for host process/LaunchAgent inspection (every 5th sweep = 5 min).
pub const DEFAULT_ORPHAN_SCAN_EVERY_SWEEPS: u32 = 5;

const GIB: u64 = 1024 * 1024 * 1024;
const MS_PER_SEC: i64 = 1_000;
const MS_PER_MIN: i64 = 60 * MS_PER_SEC;
const MS_PER_HOUR: i64 = 60 * MS_PER_MIN;
/// Caps disk recovery hysteresis to at most 1/4 of the low watermark so small test floors stay valid.
const MAX_HYSTERESIS_RATIO_DIVISOR: u64 = 4;

// Named environment-variable validation bounds (zero bare magic numbers).
const MIN_SWEEP_INTERVAL_SECS: u64 = 10;
const MAX_SWEEP_INTERVAL_SECS: u64 = 24 * 3600;
const MIN_CHANNEL_SILENCE_HOURS: u64 = 1;
const MAX_CHANNEL_SILENCE_HOURS: u64 = 24 * 90;
const MIN_CHANNEL_GRACE_HOURS: u64 = 0;
const MAX_CHANNEL_GRACE_HOURS: u64 = 24 * 90;
const MIN_OUTBOUND_FAILS: u64 = 1;
const MAX_OUTBOUND_FAILS: u64 = 100;
const MIN_OUTBOUND_WINDOW_HOURS: u64 = 1;
const MAX_OUTBOUND_WINDOW_HOURS: u64 = 24 * 30;
const MIN_DISK_HYSTERESIS_GB: u64 = 0;
const MAX_DISK_HYSTERESIS_GB: u64 = 1024;
const MIN_NODE_OFFLINE_MINS: u64 = 1;
const MAX_NODE_OFFLINE_MINS: u64 = 24 * 60 * 30;
const MIN_NODE_VERSION_GRACE_MINS: u64 = 0;
const MAX_NODE_VERSION_GRACE_MINS: u64 = 24 * 60 * 30;
const MIN_ORPHAN_AGE_SECS: u64 = 10;
const MAX_ORPHAN_AGE_SECS: u64 = 24 * 3600;
const MIN_ORPHAN_SCAN_SWEEPS: u64 = 1;
const MAX_ORPHAN_SCAN_SWEEPS: u64 = 1440;

/// Effective runtime thresholds for the unified Hub health watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthWatchConfig {
    pub sweep_interval_secs: u64,
    pub channel_inbound_silence_hours: u64,
    pub channel_startup_grace_hours: u64,
    pub outbound_consecutive_fails: u32,
    pub outbound_failure_window_hours: u64,
    pub disk_low_bytes: u64,
    pub disk_floor_bytes: u64,
    pub disk_hysteresis_bytes: u64,
    pub node_offline_mins: u64,
    pub node_version_grace_mins: u64,
    pub orphan_min_age_secs: u64,
    pub orphan_scan_every_sweeps: u32,
}

impl HealthWatchConfig {
    pub fn with_disk(disk: DiskPolicy) -> Self {
        Self {
            sweep_interval_secs: DEFAULT_SWEEP_INTERVAL_SECS,
            channel_inbound_silence_hours: DEFAULT_CHANNEL_INBOUND_SILENCE_HOURS,
            channel_startup_grace_hours: DEFAULT_CHANNEL_STARTUP_GRACE_HOURS,
            outbound_consecutive_fails: DEFAULT_OUTBOUND_CONSECUTIVE_FAILS,
            outbound_failure_window_hours: DEFAULT_OUTBOUND_FAILURE_WINDOW_HOURS,
            disk_low_bytes: disk.low,
            disk_floor_bytes: disk.floor,
            disk_hysteresis_bytes: DEFAULT_DISK_HYSTERESIS_GB * GIB,
            node_offline_mins: DEFAULT_NODE_OFFLINE_MINS,
            node_version_grace_mins: DEFAULT_NODE_VERSION_GRACE_MINS,
            orphan_min_age_secs: DEFAULT_ORPHAN_MIN_AGE_SECS,
            orphan_scan_every_sweeps: DEFAULT_ORPHAN_SCAN_EVERY_SWEEPS,
        }
    }

    pub fn from_vars(
        get: impl Fn(&str) -> Option<String>,
        disk: DiskPolicy,
    ) -> Result<Self, ConfigError> {
        let mut cfg = Self::with_disk(disk);
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_WATCH_INTERVAL_SECS",
            MIN_SWEEP_INTERVAL_SECS,
            MAX_SWEEP_INTERVAL_SECS,
        )? {
            cfg.sweep_interval_secs = v;
        }
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_CHANNEL_SILENCE_HOURS",
            MIN_CHANNEL_SILENCE_HOURS,
            MAX_CHANNEL_SILENCE_HOURS,
        )? {
            cfg.channel_inbound_silence_hours = v;
        }
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_CHANNEL_GRACE_HOURS",
            MIN_CHANNEL_GRACE_HOURS,
            MAX_CHANNEL_GRACE_HOURS,
        )? {
            cfg.channel_startup_grace_hours = v;
        }
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_CHANNEL_OUTBOUND_FAILS",
            MIN_OUTBOUND_FAILS,
            MAX_OUTBOUND_FAILS,
        )? {
            cfg.outbound_consecutive_fails = v as u32;
        }
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_CHANNEL_OUTBOUND_WINDOW_HOURS",
            MIN_OUTBOUND_WINDOW_HOURS,
            MAX_OUTBOUND_WINDOW_HOURS,
        )? {
            cfg.outbound_failure_window_hours = v;
        }
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_DISK_HYSTERESIS_GB",
            MIN_DISK_HYSTERESIS_GB,
            MAX_DISK_HYSTERESIS_GB,
        )? {
            cfg.disk_hysteresis_bytes = v.saturating_mul(GIB);
        }
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_NODE_OFFLINE_MINS",
            MIN_NODE_OFFLINE_MINS,
            MAX_NODE_OFFLINE_MINS,
        )? {
            cfg.node_offline_mins = v;
        }
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_NODE_VERSION_GRACE_MINS",
            MIN_NODE_VERSION_GRACE_MINS,
            MAX_NODE_VERSION_GRACE_MINS,
        )? {
            cfg.node_version_grace_mins = v;
        }
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_ORPHAN_MIN_AGE_SECS",
            MIN_ORPHAN_AGE_SECS,
            MAX_ORPHAN_AGE_SECS,
        )? {
            cfg.orphan_min_age_secs = v;
        }
        if let Some(v) = parse_u64(
            &get,
            "STEVE_HEALTH_ORPHAN_SCAN_EVERY_SWEEPS",
            MIN_ORPHAN_SCAN_SWEEPS,
            MAX_ORPHAN_SCAN_SWEEPS,
        )? {
            cfg.orphan_scan_every_sweeps = v as u32;
        }
        Ok(cfg)
    }

    pub fn sweep_interval(&self) -> Duration {
        Duration::from_secs(self.sweep_interval_secs)
    }

    pub fn channel_silence_ms(&self) -> i64 {
        (self.channel_inbound_silence_hours as i64).saturating_mul(MS_PER_HOUR)
    }

    pub fn channel_grace_ms(&self) -> i64 {
        (self.channel_startup_grace_hours as i64).saturating_mul(MS_PER_HOUR)
    }

    pub fn outbound_window_ms(&self) -> i64 {
        (self.outbound_failure_window_hours as i64).saturating_mul(MS_PER_HOUR)
    }

    pub fn node_offline_ms(&self) -> i64 {
        (self.node_offline_mins as i64).saturating_mul(MS_PER_MIN)
    }

    pub fn node_version_grace_ms(&self) -> i64 {
        (self.node_version_grace_mins as i64).saturating_mul(MS_PER_MIN)
    }

    /// Recovery threshold for a disk volume that already triggered a low-disk alert.
    pub fn disk_recovery_bytes(&self) -> u64 {
        let bounded_hysteresis = self
            .disk_hysteresis_bytes
            .min(self.disk_low_bytes / MAX_HYSTERESIS_RATIO_DIVISOR);
        self.disk_low_bytes.saturating_add(bounded_hysteresis)
    }

    pub fn thresholds(&self) -> HealthWatchThresholds {
        HealthWatchThresholds {
            sweep_interval_secs: self.sweep_interval_secs,
            channel_inbound_silence_hours: self.channel_inbound_silence_hours,
            channel_startup_grace_hours: self.channel_startup_grace_hours,
            outbound_consecutive_fails: self.outbound_consecutive_fails,
            outbound_failure_window_hours: self.outbound_failure_window_hours,
            disk_low_bytes: self.disk_low_bytes,
            disk_floor_bytes: self.disk_floor_bytes,
            disk_hysteresis_bytes: self.disk_hysteresis_bytes,
            node_offline_mins: self.node_offline_mins,
            node_version_grace_mins: self.node_version_grace_mins,
            orphan_min_age_secs: self.orphan_min_age_secs,
            orphan_scan_every_sweeps: self.orphan_scan_every_sweeps,
        }
    }
}

impl Default for HealthWatchConfig {
    fn default() -> Self {
        Self::with_disk(DiskPolicy::default())
    }
}

fn parse_u64(
    get: &impl Fn(&str) -> Option<String>,
    var: &'static str,
    min: u64,
    max: u64,
) -> Result<Option<u64>, ConfigError> {
    let Some(raw) = get(var) else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed: u64 = trimmed.parse().map_err(|_| ConfigError::Invalid {
        var,
        msg: format!("must be an integer between {min} and {max}"),
    })?;
    if parsed < min || parsed > max {
        return Err(ConfigError::Invalid {
            var,
            msg: format!("must be between {min} and {max}"),
        });
    }
    Ok(Some(parsed))
}
