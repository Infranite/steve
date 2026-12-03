//! Pure deterministic evaluation rules for all six B-24 silent-failure fault classes.

use std::collections::{BTreeMap, BTreeSet};

use steve_store::health_watch::{ChannelInboundRow, ChannelOutboundRow};
use steve_types::{
    HealthAlertDetail, HealthAlertPrompt, HealthCredentialProblem, HealthCredentialScope,
    HealthFaultClass, HealthOrphanItem, HealthOrphanKind, HealthSeverity,
};

use super::config::HealthWatchConfig;
use super::inspect::HostVolumeSample;

const MS_PER_HOUR: i64 = 3_600_000;
const MS_PER_MIN: i64 = 60_000;

/// Evaluated channel connection input (store watermark + live runtime status).
#[derive(Debug, Clone)]
pub struct ChannelInboundInput {
    pub row: ChannelInboundRow,
    /// True if `ConnectionRuntime` currently has a live supervisor task for this connection,
    /// or `None` when the adapter does not use `ConnectionRuntime`.
    pub runtime_running: Option<bool>,
    /// True if Class ⑥ already reported a credential fault for this connection (avoids double cards).
    pub has_credential_fault: bool,
}

/// Normalized volume input (Hub host volumes + local/remote Node roots).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeInput {
    pub node_id: String,
    pub node_name: String,
    pub local: bool,
    pub volume_id: String,
    pub mount_display: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// Normalized live Node status input for Class ④.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeHealthInput {
    pub node_id: String,
    pub node_name: String,
    pub local: bool,
    pub linked: bool,
    pub upgrade_only: bool,
    pub last_seen: Option<i64>,
    pub created: i64,
    /// Reported Node version when known.
    pub reported_version: Option<String>,
    /// True when the Node build lags behind or mismatches Hub's build.
    pub version_outdated: bool,
    /// First-observed timestamp for the current `(node_id, reported_version)` mismatch.
    pub outdated_since: Option<i64>,
}

/// Normalized credential audit finding for Class ⑥.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialFinding {
    pub scope: HealthCredentialScope,
    pub target_id: String,
    pub name: String,
    pub adapter: String,
    pub problem: HealthCredentialProblem,
    pub field_labels: Vec<String>,
}

/// Class ①: Channel inbound health (distinguishing connected-but-silent vs disconnected).
pub fn evaluate_channel_inbound(
    inputs: &[ChannelInboundInput],
    cfg: &HealthWatchConfig,
    now: i64,
) -> Vec<HealthAlertPrompt> {
    let silence_ms = cfg.channel_silence_ms();
    let grace_ms = cfg.channel_grace_ms();
    let mut out = Vec::new();

    for input in inputs {
        let row = &input.row;
        if row.disabled_caps.iter().any(|c| c == "msg.receive") {
            continue;
        }
        let fault_key = format!("channel_inbound:{}", row.conn_id);
        let runtime_down = input.runtime_running == Some(false);
        let status_broken = row.status == "error" || row.status == "reauth";

        if status_broken || runtime_down {
            // Avoid double-carding a `reauth` connection already covered by Class ⑥.
            if input.has_credential_fault && row.status == "reauth" {
                continue;
            }
            let status_code = if runtime_down && row.status == "ok" {
                "supervisor_stopped".to_owned()
            } else {
                row.status.clone()
            };
            let last_error =
                (!row.health.last_error.trim().is_empty()).then(|| row.health.last_error.clone());
            out.push(HealthAlertPrompt {
                fault_key,
                class: HealthFaultClass::ChannelInbound,
                severity: HealthSeverity::Critical,
                detail: HealthAlertDetail::ChannelDisconnected {
                    connection_id: row.conn_id.clone(),
                    name: row.display_name.clone(),
                    adapter: row.adapter.clone(),
                    status: status_code,
                    last_error,
                },
            });
            continue;
        }

        // Connection status is `ok` and supervisor (if applicable) is running: check last live inbound.
        let (since, threshold_ms) = match row.last_inbound_at {
            Some(ts) => (ts, silence_ms),
            None => (row.enabled_at, silence_ms.max(grace_ms)),
        };
        let elapsed_ms = now.saturating_sub(since);
        if elapsed_ms >= threshold_ms {
            let silent_hours = (elapsed_ms / MS_PER_HOUR).max(1) as u64;
            let threshold_hours = (threshold_ms / MS_PER_HOUR).max(1) as u64;
            out.push(HealthAlertPrompt {
                fault_key,
                class: HealthFaultClass::ChannelInbound,
                severity: HealthSeverity::Warning,
                detail: HealthAlertDetail::ChannelInboundSilent {
                    connection_id: row.conn_id.clone(),
                    name: row.display_name.clone(),
                    adapter: row.adapter.clone(),
                    silent_hours,
                    threshold_hours,
                    last_inbound_at: row.last_inbound_at,
                },
            });
        }
    }
    out
}

/// Class ②: Channel outbound consecutive failures.
pub fn evaluate_channel_outbound(
    rows: &[ChannelOutboundRow],
    cfg: &HealthWatchConfig,
    now: i64,
) -> Vec<HealthAlertPrompt> {
    let window_ms = cfg.outbound_window_ms();
    let mut out = Vec::new();
    for row in rows {
        if row.consecutive_failures < cfg.outbound_consecutive_fails {
            continue;
        }
        let Some(last_failed_at) = row.last_failed_at else {
            continue;
        };
        if now.saturating_sub(last_failed_at) > window_ms {
            continue;
        }
        out.push(HealthAlertPrompt {
            fault_key: format!("channel_outbound:{}", row.conn_id),
            class: HealthFaultClass::ChannelOutbound,
            severity: HealthSeverity::Critical,
            detail: HealthAlertDetail::ChannelOutboundFailures {
                connection_id: row.conn_id.clone(),
                name: row.display_name.clone(),
                adapter: row.adapter.clone(),
                consecutive_failures: row.consecutive_failures,
                threshold: cfg.outbound_consecutive_fails,
                last_failed_at: Some(last_failed_at),
                last_error: row.last_error.clone(),
            },
        });
    }
    out
}

/// Class ③: Per-volume disk low watermark with hysteresis against boundary flapping.
pub fn evaluate_disks(
    volumes: &[VolumeInput],
    currently_open_keys: &BTreeSet<String>,
    cfg: &HealthWatchConfig,
) -> Vec<HealthAlertPrompt> {
    // Deduplicate identical `(node_id, volume_id)` keeping the lowest free_bytes reading.
    let mut deduped: BTreeMap<(String, String), VolumeInput> = BTreeMap::new();
    for v in volumes {
        let key = (v.node_id.clone(), v.volume_id.clone());
        deduped
            .entry(key)
            .and_modify(|cur| {
                if v.free_bytes < cur.free_bytes {
                    *cur = v.clone();
                }
            })
            .or_insert_with(|| v.clone());
    }

    let recover_at = cfg.disk_recovery_bytes();
    let mut out = Vec::new();
    for v in deduped.into_values() {
        let fault_key = format!("disk_low:{}:{}", v.node_id, v.volume_id);
        let was_open = currently_open_keys.contains(&fault_key);
        let triggered = if was_open {
            v.free_bytes < recover_at
        } else {
            v.free_bytes < cfg.disk_low_bytes
        };
        if !triggered {
            continue;
        }
        let below_floor = v.free_bytes < cfg.disk_floor_bytes;
        out.push(HealthAlertPrompt {
            fault_key,
            class: HealthFaultClass::DiskLow,
            severity: if below_floor {
                HealthSeverity::Critical
            } else {
                HealthSeverity::Warning
            },
            detail: HealthAlertDetail::DiskLow {
                node_id: v.node_id,
                node_name: v.node_name,
                local: v.local,
                volume_id: v.volume_id,
                mount_display: v.mount_display,
                free_bytes: v.free_bytes,
                total_bytes: v.total_bytes,
                low_bytes: cfg.disk_low_bytes,
                floor_bytes: cfg.disk_floor_bytes,
                below_floor,
            },
        });
    }
    out
}

/// Merges Hub host volumes (`local`) with Node-reported root volumes.
pub fn merge_local_and_node_volumes(
    host_volumes: Vec<HostVolumeSample>,
    mut node_volumes: Vec<VolumeInput>,
) -> Vec<VolumeInput> {
    let mut out = Vec::with_capacity(host_volumes.len() + node_volumes.len());
    for h in host_volumes {
        out.push(VolumeInput {
            node_id: "local".to_owned(),
            node_name: "local".to_owned(),
            local: true,
            volume_id: h.volume_id,
            mount_display: h.mount_display,
            free_bytes: h.free_bytes,
            total_bytes: h.total_bytes,
        });
    }
    out.append(&mut node_volumes);
    out
}

/// Class ④: Node offline and Node version behind Hub.
pub fn evaluate_nodes(
    nodes: &[NodeHealthInput],
    hub_version: &str,
    hub_started_at: i64,
    cfg: &HealthWatchConfig,
    now: i64,
) -> Vec<HealthAlertPrompt> {
    let offline_ms = cfg.node_offline_ms();
    let version_grace_ms = cfg.node_version_grace_ms();
    let mut out = Vec::new();

    for n in nodes {
        if !n.linked {
            let reference = n.last_seen.unwrap_or(n.created).max(hub_started_at);
            let elapsed_ms = now.saturating_sub(reference);
            if elapsed_ms >= offline_ms {
                let offline_mins = (elapsed_ms / MS_PER_MIN).max(1) as u64;
                out.push(HealthAlertPrompt {
                    fault_key: format!("node_offline:{}", n.node_id),
                    class: HealthFaultClass::NodeHealth,
                    severity: HealthSeverity::Critical,
                    detail: HealthAlertDetail::NodeOffline {
                        node_id: n.node_id.clone(),
                        node_name: n.node_name.clone(),
                        local: n.local,
                        offline_mins,
                        threshold_mins: cfg.node_offline_mins,
                        last_seen: n.last_seen,
                    },
                });
            }
            continue;
        }

        if n.version_outdated {
            let Some(ref node_ver) = n.reported_version else {
                continue;
            };
            let behind_ms = n
                .outdated_since
                .map(|since| now.saturating_sub(since))
                .unwrap_or(0);
            if n.upgrade_only || behind_ms >= version_grace_ms {
                out.push(HealthAlertPrompt {
                    fault_key: format!("node_outdated:{}", n.node_id),
                    class: HealthFaultClass::NodeHealth,
                    severity: if n.upgrade_only {
                        HealthSeverity::Critical
                    } else {
                        HealthSeverity::Warning
                    },
                    detail: HealthAlertDetail::NodeOutdated {
                        node_id: n.node_id.clone(),
                        node_name: n.node_name.clone(),
                        local: n.local,
                        node_version: node_ver.clone(),
                        hub_version: hub_version.to_owned(),
                        upgrade_only: n.upgrade_only,
                        behind_mins: (behind_ms / MS_PER_MIN) as u64,
                    },
                });
            }
        }
    }
    out
}

/// Class ⑤: Untouched non-Steve residual processes or failed Steve auto-reclaims (notify-only).
pub fn evaluate_orphans(items: &[HealthOrphanItem]) -> Vec<HealthAlertPrompt> {
    if items.is_empty() {
        return Vec::new();
    }
    let mut process_count = 0u32;
    let mut launch_agent_count = 0u32;
    for item in items {
        match item.kind {
            HealthOrphanKind::Process => process_count = process_count.saturating_add(1),
            HealthOrphanKind::LaunchAgent => {
                launch_agent_count = launch_agent_count.saturating_add(1)
            }
        }
    }
    vec![HealthAlertPrompt {
        fault_key: "orphan_resources:local".to_owned(),
        class: HealthFaultClass::OrphanResources,
        severity: HealthSeverity::Warning,
        detail: HealthAlertDetail::OrphanResources {
            process_count,
            launch_agent_count,
            items: items.to_vec(),
        },
    }]
}

/// Class ⑥: Invalid, missing, or empty credentials on connections, plugins, and private stores.
pub fn evaluate_credentials(findings: &[CredentialFinding]) -> Vec<HealthAlertPrompt> {
    findings
        .iter()
        .map(|f| {
            let scope_tag = match f.scope {
                HealthCredentialScope::Connection => "conn",
                HealthCredentialScope::PluginInstance => "plugin",
                HealthCredentialScope::PluginStore => "store",
            };
            let severity = match f.problem {
                HealthCredentialProblem::EmptyRepoBinding => HealthSeverity::Warning,
                _ => HealthSeverity::Critical,
            };
            HealthAlertPrompt {
                fault_key: format!("plugin_credential:{scope_tag}:{}", f.target_id),
                class: HealthFaultClass::PluginCredential,
                severity,
                detail: HealthAlertDetail::PluginCredential {
                    scope: f.scope,
                    target_id: f.target_id.clone(),
                    name: f.name.clone(),
                    adapter: f.adapter.clone(),
                    problem: f.problem,
                    field_labels: f.field_labels.clone(),
                },
            }
        })
        .collect()
}
