//! Typed audit trail records for plugin library and lifecycle operations.
//!
//! Action codes and detail payloads carry language-neutral code values only; human-facing
//! copy belongs in the web UI i18n layer (`manage:audit.action.*`).

use serde::Serialize;
use serde_json::Value;
use steve_store::Store;

/// Actor identifier for Hub-initiated background plugin lifecycle events (such as crash alerts
/// and instance cleanup after disconnect).
pub(crate) const HUB_ACTOR: &str = "hub";

/// Maximum UTF-8 byte length stored for an error summary inside a plugin audit detail payload.
const MAX_AUDIT_ERROR_BYTES: usize = 512;

/// Typed audit action codes emitted for plugin library and lifecycle operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginAuditAction {
    StoreAdd,
    StoreRemove,
    StoreRefresh,
    StoreReset,
    Install,
    Upgrade,
    Rollback,
    Uninstall,
    LeftoverRemove,
    InstanceStart,
    InstanceStop,
    InstanceCrash,
    CompanionStart,
    CompanionStop,
    CompanionCrash,
}

impl PluginAuditAction {
    /// Wire action code written into `audit.action` and mapped to `manage:audit.action.*`
    /// after replacing `.` with `_`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StoreAdd => "plugin.store.add",
            Self::StoreRemove => "plugin.store.remove",
            Self::StoreRefresh => "plugin.store.refresh",
            Self::StoreReset => "plugin.store.reset",
            Self::Install => "plugin.install",
            Self::Upgrade => "plugin.upgrade",
            Self::Rollback => "plugin.rollback",
            Self::Uninstall => "plugin.uninstall",
            Self::LeftoverRemove => "plugin.leftover.remove",
            Self::InstanceStart => "plugin.instance.start",
            Self::InstanceStop => "plugin.instance.stop",
            Self::InstanceCrash => "plugin.instance.crash",
            Self::CompanionStart => "plugin.companion.start",
            Self::CompanionStop => "plugin.companion.stop",
            Self::CompanionCrash => "plugin.companion.crash",
        }
    }
}

/// Why a plugin instance or companion daemon was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Disconnected,
    Orphan,
    Replaced,
    Uninstalled,
    Removed,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreAddDetail {
    pub store: String,
    pub address: String,
    pub plugins: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreRemoveDetail {
    pub store: String,
    pub address: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreRefreshDetail {
    pub store: String,
    pub ok: bool,
    pub plugins: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StoreResetDetail {
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LeftoverRemoveDetail {
    pub kind: super::LeftoverKind,
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
    pub reason: super::LeftoverReason,
    pub revoked_vault_items: usize,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallDetail {
    pub plugin: String,
    pub store: String,
    pub version: String,
    pub sha256: String,
    pub kind: String,
    #[serde(skip_serializing_if = "is_false")]
    pub reinstalled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpgradeDetail {
    pub plugin: String,
    pub store: String,
    pub from: String,
    pub to: String,
    pub sha256: String,
    pub auto_rollback: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RollbackDetail {
    pub plugin: String,
    pub store: String,
    pub from: String,
    pub to: String,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct UninstallDetail {
    pub plugin: String,
    pub store: String,
    pub version: String,
    pub disconnected_connections: usize,
    pub purged_data: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstanceStartDetail {
    pub plugin: String,
    pub store: String,
    pub version: String,
    pub instance: String,
    pub connection: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstanceStopDetail {
    pub plugin: String,
    pub store: String,
    pub instance: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    pub reason: StopReason,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstanceCrashDetail {
    pub plugin: String,
    pub store: String,
    pub instance: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    pub consecutive_failures: u32,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompanionStartDetail {
    pub plugin: String,
    pub store: String,
    pub companion: String,
    pub scope: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompanionStopDetail {
    pub plugin: String,
    pub store: String,
    pub companion: String,
    pub scope: String,
    pub reason: StopReason,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompanionCrashDetail {
    pub plugin: String,
    pub store: String,
    pub companion: String,
    pub scope: String,
    pub consecutive_failures: u32,
    pub error: String,
}

/// Typed plugin audit event pairing an action code, target identifier, and structured payload.
#[derive(Debug, Clone)]
pub enum PluginAuditEvent {
    StoreAdd(StoreAddDetail),
    StoreRemove(StoreRemoveDetail),
    StoreRefresh(StoreRefreshDetail),
    StoreReset(StoreResetDetail),
    Install(InstallDetail),
    Upgrade(UpgradeDetail),
    Rollback(RollbackDetail),
    Uninstall(UninstallDetail),
    LeftoverRemove(LeftoverRemoveDetail),
    InstanceStart(InstanceStartDetail),
    InstanceStop(InstanceStopDetail),
    InstanceCrash(InstanceCrashDetail),
    CompanionStart(CompanionStartDetail),
    CompanionStop(CompanionStopDetail),
    CompanionCrash(CompanionCrashDetail),
}

impl PluginAuditEvent {
    pub fn action(&self) -> PluginAuditAction {
        match self {
            Self::StoreAdd(_) => PluginAuditAction::StoreAdd,
            Self::StoreRemove(_) => PluginAuditAction::StoreRemove,
            Self::StoreRefresh(_) => PluginAuditAction::StoreRefresh,
            Self::StoreReset(_) => PluginAuditAction::StoreReset,
            Self::Install(_) => PluginAuditAction::Install,
            Self::Upgrade(_) => PluginAuditAction::Upgrade,
            Self::Rollback(_) => PluginAuditAction::Rollback,
            Self::Uninstall(_) => PluginAuditAction::Uninstall,
            Self::LeftoverRemove(_) => PluginAuditAction::LeftoverRemove,
            Self::InstanceStart(_) => PluginAuditAction::InstanceStart,
            Self::InstanceStop(_) => PluginAuditAction::InstanceStop,
            Self::InstanceCrash(_) => PluginAuditAction::InstanceCrash,
            Self::CompanionStart(_) => PluginAuditAction::CompanionStart,
            Self::CompanionStop(_) => PluginAuditAction::CompanionStop,
            Self::CompanionCrash(_) => PluginAuditAction::CompanionCrash,
        }
    }

    pub fn target(&self) -> String {
        match self {
            Self::StoreAdd(d) => d.store.clone(),
            Self::StoreRemove(d) => d.store.clone(),
            Self::StoreRefresh(d) => d.store.clone(),
            Self::StoreReset(_) => "stores".to_owned(),
            Self::Install(d) => format!("{}/{}", d.store, d.plugin),
            Self::Upgrade(d) => format!("{}/{}", d.store, d.plugin),
            Self::Rollback(d) => format!("{}/{}", d.store, d.plugin),
            Self::Uninstall(d) => format!("{}/{}", d.store, d.plugin),
            Self::LeftoverRemove(d) => d.key.clone(),
            Self::InstanceStart(d) => d.instance.clone(),
            Self::InstanceStop(d) => d.instance.clone(),
            Self::InstanceCrash(d) => d.instance.clone(),
            Self::CompanionStart(d) => format!("{}/{}/{}", d.store, d.plugin, d.companion),
            Self::CompanionStop(d) => format!("{}/{}/{}", d.store, d.plugin, d.companion),
            Self::CompanionCrash(d) => format!("{}/{}/{}", d.store, d.plugin, d.companion),
        }
    }

    fn detail_json(&self) -> Result<Value, serde_json::Error> {
        match self {
            Self::StoreAdd(d) => serde_json::to_value(d),
            Self::StoreRemove(d) => serde_json::to_value(d),
            Self::StoreRefresh(d) => serde_json::to_value(d),
            Self::StoreReset(d) => serde_json::to_value(d),
            Self::Install(d) => serde_json::to_value(d),
            Self::Upgrade(d) => serde_json::to_value(d),
            Self::Rollback(d) => serde_json::to_value(d),
            Self::Uninstall(d) => serde_json::to_value(d),
            Self::LeftoverRemove(d) => serde_json::to_value(d),
            Self::InstanceStart(d) => serde_json::to_value(d),
            Self::InstanceStop(d) => serde_json::to_value(d),
            Self::InstanceCrash(d) => serde_json::to_value(d),
            Self::CompanionStart(d) => serde_json::to_value(d),
            Self::CompanionStop(d) => serde_json::to_value(d),
            Self::CompanionCrash(d) => serde_json::to_value(d),
        }
    }
}

/// Bounds an error string for audit storage on a UTF-8 character boundary.
pub(crate) fn bound_error(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() <= MAX_AUDIT_ERROR_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_AUDIT_ERROR_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

/// Writes one typed plugin audit entry off the async executor and increments the boundary metric.
pub(crate) async fn record(store: &Store, ws: &str, actor: &str, event: PluginAuditEvent) {
    let store = store.clone();
    let ws = ws.to_owned();
    let actor = actor.to_owned();
    let action = event.action();
    let target = event.target();
    let detail = match event.detail_json() {
        Ok(v) => v,
        Err(e) => {
            metrics::counter!(
                "steve_plugin_audit_total",
                "action" => action.as_str(),
                "result" => "error"
            )
            .increment(1);
            tracing::error!(
                action = action.as_str(),
                target = %target,
                error = %e,
                "plugin audit detail encode failed"
            );
            return;
        }
    };
    let target_for_log = target.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.write(|w| {
            steve_store::audit_repo::record(w, &ws, &actor, action.as_str(), &target, &detail)
        })
    })
    .await;
    match res {
        Ok(Ok(())) => {
            metrics::counter!(
                "steve_plugin_audit_total",
                "action" => action.as_str(),
                "result" => "ok"
            )
            .increment(1);
        }
        Ok(Err(e)) => {
            metrics::counter!(
                "steve_plugin_audit_total",
                "action" => action.as_str(),
                "result" => "error"
            )
            .increment(1);
            tracing::error!(
                action = action.as_str(),
                target = %target_for_log,
                error = %e,
                "plugin audit write failed"
            );
        }
        Err(e) => {
            metrics::counter!(
                "steve_plugin_audit_total",
                "action" => action.as_str(),
                "result" => "error"
            )
            .increment(1);
            tracing::error!(
                action = action.as_str(),
                target = %target_for_log,
                error = %e,
                "plugin audit task failed"
            );
        }
    }
}
