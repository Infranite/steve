//! Strongly typed contracts for B-24 unified deterministic health watch & alerting.
//!
//! Core/Hub emits structured codes and parameters only; human-readable copy lives in
//! the UI i18n layer.

use serde::{Deserialize, Serialize};

/// Decision `subject_type` for all unified Hub health-watch alert cards.
pub const HEALTH_ALERT: &str = "health_alert";

/// Bounded fault class label shared across decision payloads, Bot dedupe guards, and metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HealthFaultClass {
    ChannelInbound,
    ChannelOutbound,
    DiskLow,
    NodeHealth,
    OrphanResources,
    PluginCredential,
}

impl HealthFaultClass {
    pub const ALL: [Self; 6] = [
        Self::ChannelInbound,
        Self::ChannelOutbound,
        Self::DiskLow,
        Self::NodeHealth,
        Self::OrphanResources,
        Self::PluginCredential,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChannelInbound => "channel_inbound",
            Self::ChannelOutbound => "channel_outbound",
            Self::DiskLow => "disk_low",
            Self::NodeHealth => "node_health",
            Self::OrphanResources => "orphan_resources",
            Self::PluginCredential => "plugin_credential",
        }
    }

    /// Parses either a class code or a fault key prefix (`<class>:...` or sub-kind alias).
    pub fn from_code_or_key(value: &str) -> Option<Self> {
        let head = value
            .trim()
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        match head.as_str() {
            "channel_inbound" | "channel_inbound_silent" | "channel_disconnected" => {
                Some(Self::ChannelInbound)
            }
            "channel_outbound" | "channel_outbound_failures" => Some(Self::ChannelOutbound),
            "disk_low" | "disk_floor" => Some(Self::DiskLow),
            "node_health" | "node_outdated" | "node_offline" => Some(Self::NodeHealth),
            "orphan_resources" => Some(Self::OrphanResources),
            "plugin_credential" => Some(Self::PluginCredential),
            _ => None,
        }
    }
}

/// Severity of a detected silent failure. Ordering increases with urgency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HealthSeverity {
    Warning,
    Critical,
}

impl HealthSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }
}

/// Where an invalid or empty credential lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HealthCredentialScope {
    Connection,
    PluginInstance,
    PluginStore,
}

/// Specific deterministic credential failure cause (never carries secret values).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HealthCredentialProblem {
    ReauthRequired,
    MissingCredential,
    EmptySecretField,
    VaultUnavailable,
    DecryptFailed,
    EmptyRepoBinding,
}

/// Kind of residual host resource observed or reclaimed by health watch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HealthOrphanKind {
    Process,
    LaunchAgent,
}

/// Deterministic reason explaining why a residual process group or LaunchAgent was reclaimed
/// (or flagged as untouched non-Steve).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HealthReclaimReason {
    ClosedItemProcess,
    RehearsalProcess,
    RehearsalLaunchAgent,
    OrphanedSteveProcess,
    ForeignProcess,
}

impl HealthReclaimReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClosedItemProcess => "closed_item_process",
            Self::RehearsalProcess => "rehearsal_process",
            Self::RehearsalLaunchAgent => "rehearsal_launch_agent",
            Self::OrphanedSteveProcess => "orphaned_steve_process",
            Self::ForeignProcess => "foreign_process",
        }
    }
}

/// Outcome of an automatic reclaim attempt on a verified Steve-owned process group or LaunchAgent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HealthReclaimOutcome {
    Reclaimed,
    Failed,
}

impl HealthReclaimOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reclaimed => "reclaimed",
            Self::Failed => "failed",
        }
    }
}

/// Why an orphan item appears on a notify-only alert card (Steve never auto-kills non-Steve items).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HealthOrphanDisposition {
    /// Not a Steve-owned process group; Steve did not touch it.
    NonSteveUntouched,
    /// Verified Steve-owned resource whose automatic reclaim failed and needs manual attention.
    ReclaimFailed,
}

/// One untouched non-Steve residual process or failed-reclaim item shown on a notify-only alert card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HealthOrphanItem {
    pub kind: HealthOrphanKind,
    pub disposition: HealthOrphanDisposition,
    pub reason: HealthReclaimReason,
    pub label: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pgid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub age_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
}

/// Durable UI audit record for every automatic reclaim of a Steve-owned process group or LaunchAgent.
/// Captures who acted, what was reclaimed, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HealthReclaimRecord {
    pub id: String,
    pub reclaimed_at: i64,
    /// Who performed the reclaim (e.g. `"hub.health_watch"`).
    pub actor: String,
    pub kind: HealthOrphanKind,
    /// What was reclaimed (human-visible label / command summary).
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pgid: Option<u32>,
    /// Why it was reclaimed.
    pub reason: HealthReclaimReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub item_id: Option<String>,
    pub outcome: HealthReclaimOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
}

/// Typed per-fault payload carried inside `DecisionPrompt::HealthAlert`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum HealthAlertDetail {
    ChannelInboundSilent {
        connection_id: String,
        name: String,
        adapter: String,
        silent_hours: u64,
        threshold_hours: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        last_inbound_at: Option<i64>,
    },
    ChannelDisconnected {
        connection_id: String,
        name: String,
        adapter: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        last_error: Option<String>,
    },
    ChannelOutboundFailures {
        connection_id: String,
        name: String,
        adapter: String,
        consecutive_failures: u32,
        threshold: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        last_failed_at: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        last_error: Option<String>,
    },
    DiskLow {
        node_id: String,
        node_name: String,
        local: bool,
        volume_id: String,
        mount_display: String,
        free_bytes: u64,
        total_bytes: u64,
        low_bytes: u64,
        floor_bytes: u64,
        below_floor: bool,
    },
    NodeOutdated {
        node_id: String,
        node_name: String,
        local: bool,
        node_version: String,
        hub_version: String,
        upgrade_only: bool,
        behind_mins: u64,
    },
    NodeOffline {
        node_id: String,
        node_name: String,
        local: bool,
        offline_mins: u64,
        threshold_mins: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        last_seen: Option<i64>,
    },
    OrphanResources {
        process_count: u32,
        launch_agent_count: u32,
        #[serde(default)]
        items: Vec<HealthOrphanItem>,
    },
    PluginCredential {
        scope: HealthCredentialScope,
        target_id: String,
        name: String,
        adapter: String,
        problem: HealthCredentialProblem,
        #[serde(default)]
        field_labels: Vec<String>,
    },
}

/// Structured machine-authored payload for `DecisionPrompt::HealthAlert`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HealthAlertPrompt {
    pub fault_key: String,
    pub class: HealthFaultClass,
    pub severity: HealthSeverity,
    pub detail: HealthAlertDetail,
}

impl HealthAlertPrompt {
    /// Stable state fingerprint used to prevent re-spamming after an explicit dismiss
    /// unless the fault worsens (e.g. warning -> critical, silent -> disconnected, new orphans).
    pub fn fingerprint(&self) -> String {
        let state = match &self.detail {
            HealthAlertDetail::ChannelInboundSilent { .. } => "silent".to_owned(),
            HealthAlertDetail::ChannelDisconnected { status, .. } => format!("disc:{status}"),
            HealthAlertDetail::ChannelOutboundFailures { .. } => "outbound_fail".to_owned(),
            HealthAlertDetail::DiskLow { below_floor, .. } => {
                if *below_floor {
                    "floor".to_owned()
                } else {
                    "low".to_owned()
                }
            }
            HealthAlertDetail::NodeOutdated {
                node_version,
                hub_version,
                upgrade_only,
                ..
            } => format!("outdated:{node_version}:{hub_version}:{upgrade_only}"),
            HealthAlertDetail::NodeOffline { .. } => "offline".to_owned(),
            HealthAlertDetail::OrphanResources { items, .. } => {
                let mut labels: Vec<String> = items
                    .iter()
                    .map(|it| format!("{:?}:{:?}:{}", it.kind, it.disposition, it.label))
                    .collect();
                labels.sort();
                format!("orphans:{}", labels.join(","))
            }
            HealthAlertDetail::PluginCredential {
                problem,
                field_labels,
                ..
            } => {
                let mut fields = field_labels.clone();
                fields.sort();
                format!("cred:{problem:?}:{}", fields.join(","))
            }
        };
        format!("{}:{}:{state}", self.fault_key, self.severity.as_str())
    }

    /// Standard option IDs offered on the card for this fault.
    pub fn options(&self) -> Vec<String> {
        let mut out = Vec::new();
        if matches!(self.detail, HealthAlertDetail::DiskLow { local: true, .. }) {
            out.push("reclaim_disk".to_owned());
        }
        out.push("recheck".to_owned());
        out.push("dismiss".to_owned());
        out
    }
}

/// Effective named thresholds exposed by `GET /api/system/health-watch`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HealthWatchThresholds {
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

/// Read-only status snapshot returned by `GET /api/system/health-watch` and
/// `POST /api/system/health-watch/check`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HealthWatchSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub swept_at: Option<i64>,
    #[serde(default)]
    pub active: Vec<HealthAlertPrompt>,
    #[serde(default)]
    pub recent_reclaims: Vec<HealthReclaimRecord>,
    pub thresholds: HealthWatchThresholds,
}
