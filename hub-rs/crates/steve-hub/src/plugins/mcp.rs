//! Agent MCP tool (`steve_plugin_install`) and owner decision handler (`plugin_install`) for
//! installing or upgrading plugins from an already-configured plugin store.
//!
//! When the workspace approval policy enables `preauthorized.plugin_install` (default), installs
//! from an already-configured store run immediately without opening an approval card and leave a
//! visible trace on the item. Turning `preauthorized.plugin_install` off restores the per-action
//! owner approval card. Adding new stores or changing credentials always remains owner-only.

use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_core::Core;
use steve_modules::contacts::mcp::McpCx;
use steve_modules::decisions::{DecisionCx, DecisionHandler, DecisionOutcome, choice_result};
use steve_modules::vault::mcp::ToolOut;
use steve_modules::vault::r#use::END;
use steve_modules::{ApiError, ApiResult, Caller, Registry};
use steve_store::base::DecisionKind;
use steve_store::{Decision, NewDecision, Store, W};
use steve_types::{
    BotActionKind, DecisionPrompt, DecisionStatus, PREAUTHORIZED_APPROVAL_ACTOR,
    PreauthorizationVerdict, PreauthorizedActionClass,
};

use super::index::id_ok;
use super::{Plugins, Refused};

pub const INSTALL: &str = "steve_plugin_install";
pub const SUBJECT_TYPE: &str = "plugin_install";
pub const OPTIONS: [&str; 2] = ["yes", "no"];
/// Maximum pending `plugin_install_effects` rows claimed per drain pass.
const PLUGIN_INSTALL_EFFECT_BATCH: u64 = 32;
/// Maximum total execution attempts across Hub restarts before failing an interrupted install.
const MAX_PLUGIN_INSTALL_ATTEMPTS: i64 = 3;
/// Fallback poll interval for `plugins.decisions` in case a commit wake notification is missed
/// or startup recovery needs retry after a transient SQLite failure.
pub const PLUGIN_INSTALL_FALLBACK_POLL: std::time::Duration = std::time::Duration::from_secs(15);
/// Timeline code recorded when an owner-approved plugin install succeeds.
pub const TIMELINE_APPROVED: &str = "hub.item.timeline.plugin_install.approved";
/// Timeline code recorded when an owner-approved plugin install fails.
pub const TIMELINE_FAILED: &str = "hub.item.timeline.plugin_install.failed";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallDraft {
    pub store: String,
    pub plugin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

fn refused_message(err: &Refused) -> String {
    match err {
        Refused::NotFound(m) | Refused::Rule(_, m) | Refused::Coded(_, _, m) => m.clone(),
        Refused::Connection(e) => e.to_string(),
    }
}

pub fn tools() -> Vec<Value> {
    vec![json!({
        "name": INSTALL,
        "description": "Install or upgrade a plugin from an already-configured plugin store. Runs directly when workspace pre-authorization allows `plugin_install`; otherwise requests owner approval. Cannot add new stores or alter credentials.",
        "inputSchema": {
            "$schema": "http://json-schema.org/draft-07/schema#",
            "type": "object",
            "properties": {
                "store": {"type": "string", "description": "ID of an already-configured plugin store"},
                "plugin": {"type": "string", "description": "ID of a plugin offered by that store"},
                "version": {"type": "string", "description": "Optional specific version to install; defaults to latest compatible"}
            },
            "required": ["store", "plugin"],
            "additionalProperties": false
        }
    })]
}

pub fn handles(name: &str) -> bool {
    name == INSTALL
}

/// Late binding for the `plugin_install` decision handler registered before [`Plugins`] is built.
#[derive(Clone, Default)]
pub struct Slot(Arc<OnceLock<Plugins>>);

impl Slot {
    pub fn bind(&self, plugins: Plugins) {
        if self.0.set(plugins).is_err() {
            tracing::warn!("plugin_install slot already bound");
        }
    }

    fn plugins(&self) -> ApiResult<&Plugins> {
        self.0
            .get()
            .ok_or_else(|| ApiError::Internal("plugin module is not ready".into()))
    }
}

pub fn register(r: &mut Registry) -> Slot {
    let slot = Slot::default();
    r.decision(SUBJECT_TYPE, Box::new(PluginInstallDecisions(slot.clone())));
    slot
}

struct PluginInstallDecisions(Slot);

impl DecisionHandler for PluginInstallDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let plugins = self.0.plugins()?;
        if cx.choice != "yes" && cx.choice != "no" {
            return Err(ApiError::invalid("choice"));
        }
        if !steve_store::approval::release_owner(tx, cx.ws, cx.actor)? {
            return Err(ApiError::forbidden(
                "only the instance owner can answer a plugin install card",
            ));
        }
        if cx.choice == "yes" {
            let draft: InstallDraft = serde_json::from_str(&d.draft)
                .map_err(|_| ApiError::conflict("plugin install draft is corrupted"))?;
            if !steve_store::Workspaces(tx).sole_instance_owner(cx.ws)? {
                return Err(ApiError::forbidden(
                    "only the sole instance owner workspace can install plugins",
                ));
            }
            if let Some(item) = d.item_id.as_deref()
                && steve_store::item_repo::open_cycle(tx, cx.ws, item)?.is_none()
            {
                return Err(ApiError::conflict("item cycle is closed"));
            }
            let configured = plugins
                .stores()
                .map_err(|e| ApiError::Internal(e.to_string()))?
                .into_iter()
                .any(|s| s.id == draft.store);
            if !configured {
                return Err(ApiError::conflict(format!(
                    "plugin store '{}' is no longer configured",
                    draft.store
                )));
            }
        }
        steve_store::plugin_install_effects::enqueue(
            tx,
            &d.id,
            cx.ws,
            cx.choice,
            steve_store::now(),
        )?;
        Ok(choice_result(cx).into())
    }

    fn before_undo(&self, _tx: &mut W<'_>, _d: &Decision) -> ApiResult<()> {
        Err(ApiError::rule("plugin install decision cannot be undone"))
    }
}

fn log_effect_write_result<T>(
    op: &'static str,
    decision_id: &str,
    res: Result<steve_store::Result<T>, tokio::task::JoinError>,
) {
    match res {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            tracing::error!(
                op,
                decision_id,
                error = %err,
                "plugin_install_effects database operation failed"
            );
        }
        Err(err) => {
            tracing::error!(
                op,
                decision_id,
                error = %err,
                "plugin_install_effects blocking task failed"
            );
        }
    }
}

/// Attempts to recover any interrupted `running` `plugin_install_effects` rows. Returns `true`
/// when the database update succeeded (so callers can retry on subsequent ticks on failure).
pub async fn try_recover_interrupted_decisions(store: &Store) -> bool {
    let db = store.clone();
    match tokio::task::spawn_blocking(move || {
        let now = steve_store::now();
        db.write(|tx| steve_store::plugin_install_effects::recover_interrupted_running(tx, now))
    })
    .await
    {
        Ok(Ok(count)) => {
            if count > 0 {
                tracing::info!(
                    recovered = count,
                    "recovered interrupted plugin_install_effects rows"
                );
            }
            true
        }
        Ok(Err(err)) => {
            tracing::error!(
                error = %err,
                "failed recovering interrupted plugin_install_effects rows; will retry on next tick"
            );
            false
        }
        Err(err) => {
            tracing::error!(
                error = %err,
                "plugin_install_effects recovery blocking task failed; will retry on next tick"
            );
            false
        }
    }
}

/// Recovers any interrupted `running` `plugin_install_effects` rows on Hub startup and drains
/// all `pending` rows.
pub async fn recover_and_drain_decisions(plugins: &Plugins, store: &Store, core: &Core) -> usize {
    let _ = try_recover_interrupted_decisions(store).await;
    drain_pending_decisions(plugins, store, core).await
}

/// Drains all `pending` rows from `plugin_install_effects` in FIFO order until none remain.
pub async fn drain_pending_decisions(plugins: &Plugins, store: &Store, core: &Core) -> usize {
    let mut ran = 0usize;
    loop {
        let db = store.clone();
        let ids = match tokio::task::spawn_blocking(move || {
            db.read(|r| {
                steve_store::plugin_install_effects::pending_ids(r, PLUGIN_INSTALL_EFFECT_BATCH)
            })
        })
        .await
        {
            Ok(Ok(ids)) => ids,
            Ok(Err(err)) => {
                tracing::error!(
                    error = %err,
                    "failed listing pending plugin_install_effects rows"
                );
                break;
            }
            Err(err) => {
                tracing::error!(
                    error = %err,
                    "plugin_install_effects pending_ids blocking task failed"
                );
                break;
            }
        };
        if ids.is_empty() {
            break;
        }
        let mut progressed = false;
        for id in ids {
            if run_settled_decision(plugins, store, core, &id).await {
                ran += 1;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    ran
}

/// Atomically claims and executes one settled `plugin_install` decision from the durable
/// `plugin_install_effects` table. Duplicate deliveries or replays return `false` immediately
/// without re-running `plugins.install` or duplicating timeline/session messages.
pub async fn run_settled_decision(plugins: &Plugins, store: &Store, core: &Core, id: &str) -> bool {
    let claimed = {
        let db = store.clone();
        let id_claim = id.to_owned();
        let claim_res = tokio::task::spawn_blocking(move || {
            let now = steve_store::now();
            db.write(|tx| {
                let Some(d) = steve_store::decision_repo::get(tx, &id_claim)? else {
                    let _ = steve_store::plugin_install_effects::mark_failed_if_pending(
                        tx,
                        &id_claim,
                        "decision no longer exists",
                        now,
                    )?;
                    return Ok::<_, steve_store::StoreError>(None);
                };
                if d.subject_type != SUBJECT_TYPE || d.status != DecisionStatus::Resolved {
                    let _ = steve_store::plugin_install_effects::mark_failed_if_pending(
                        tx,
                        &id_claim,
                        "decision is no longer resolved",
                        now,
                    )?;
                    return Ok(None);
                }
                let Some(attempts) =
                    steve_store::plugin_install_effects::claim(tx, &id_claim, now)?
                else {
                    return Ok(None);
                };
                Ok(Some((d, attempts)))
            })
        })
        .await;
        match claim_res {
            Ok(Ok(val)) => val,
            Ok(Err(err)) => {
                tracing::error!(
                    decision_id = id,
                    error = %err,
                    "failed claiming plugin_install_effects row"
                );
                None
            }
            Err(err) => {
                tracing::error!(
                    decision_id = id,
                    error = %err,
                    "plugin_install_effects claim blocking task failed"
                );
                None
            }
        }
    };
    let Some((d, attempts)) = claimed else {
        return false;
    };

    let choice = d.result["choice"].as_str().unwrap_or_default();
    let sink = crate::wire::ports::CoreSessions(core.clone());
    if choice != "yes" {
        let db = store.clone();
        let id_done = d.id.clone();
        let res = tokio::task::spawn_blocking(move || {
            let now = steve_store::now();
            db.write(|tx| steve_store::plugin_install_effects::mark_done(tx, &id_done, now))
        })
        .await;
        log_effect_write_result("mark_done_denied", &d.id, res);
        let denied = steve_i18n::t!("hub.plugins.install_denied");
        use steve_modules::vault::SessionSink as _;
        sink.send(
            &d.workspace_id,
            d.item_id.as_deref(),
            d.session_id.as_deref(),
            &denied,
        )
        .await;
        return true;
    }

    let draft = match serde_json::from_str::<InstallDraft>(&d.draft) {
        Ok(draft) => draft,
        Err(_) => {
            let detail = "corrupted plugin install draft";
            let line = steve_i18n::t!(
                "hub.item.timeline.plugin_install.failed",
                store = "",
                plugin = &d.subject_id,
                detail = detail
            );
            let params = json!({
                "store": "",
                "plugin": d.subject_id,
                "detail": detail,
            });
            let db = store.clone();
            let id_fail = d.id.clone();
            let ws = d.workspace_id.clone();
            let item = d.item_id.clone();
            let session = d.session_id.clone();
            let fallback = line.clone();
            let res = tokio::task::spawn_blocking(move || {
                db.write(|tx| {
                    let now = steve_store::now();
                    steve_store::plugin_install_effects::mark_failed(tx, &id_fail, detail, now)?;
                    if let Some(item_id) = item.as_deref() {
                        steve_store::item_repo::add_sys_timeline_coded(
                            tx,
                            &ws,
                            item_id,
                            session.as_deref(),
                            TIMELINE_FAILED,
                            &params,
                            &fallback,
                            now,
                        )?;
                    }
                    Ok::<_, steve_store::StoreError>(())
                })
            })
            .await;
            log_effect_write_result("mark_failed_corrupted_draft", &d.id, res);
            use steve_modules::vault::SessionSink as _;
            sink.send(
                &d.workspace_id,
                d.item_id.as_deref(),
                d.session_id.as_deref(),
                &line,
            )
            .await;
            return true;
        }
    };
    let install_result = if attempts > MAX_PLUGIN_INSTALL_ATTEMPTS {
        Err("plugin install was interrupted repeatedly across restarts".to_string())
    } else if let Some(actor) = d.resolved_by.clone().filter(|s| !s.trim().is_empty()) {
        let caller = Caller {
            ws: d.workspace_id.clone(),
            me: actor.clone(),
        };
        // Re-verify sole instance owner, owner/hub-admin role, and open item cycle right before executing install.
        let auth_check = {
            let db = store.clone();
            let ws = d.workspace_id.clone();
            let item = d.item_id.clone();
            tokio::task::spawn_blocking(move || {
                db.read(|r| {
                    if !steve_store::approval::release_owner(r, &ws, &actor)? {
                        return Ok::<_, steve_store::StoreError>(Err(
                            "approver is no longer an instance owner".to_string(),
                        ));
                    }
                    if !steve_store::Workspaces(r).sole_instance_owner(&ws)? {
                        return Ok(Err(
                            "workspace is no longer the sole instance owner".to_string()
                        ));
                    }
                    if let Some(item_id) = item.as_deref()
                        && steve_store::item_repo::open_cycle(r, &ws, item_id)?.is_none()
                    {
                        return Ok(Err("item cycle is closed".to_string()));
                    }
                    Ok(Ok(()))
                })
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|res| res.map_err(|e| e.to_string()))
            .and_then(|res| res)
        };
        match auth_check {
            Ok(()) => plugins
                .install(
                    &caller,
                    &draft.store,
                    &draft.plugin,
                    draft.version.as_deref(),
                )
                .await
                .map_err(|err| refused_message(&err)),
            Err(detail) => Err(detail),
        }
    } else {
        Err("plugin install decision has no recorded approver".to_string())
    };
    let msg = match install_result {
        Ok(done) => {
            let version = done.current.version.version.clone();
            let line = steve_i18n::t!(
                "hub.item.timeline.plugin_install.approved",
                store = draft.store,
                plugin = draft.plugin,
                version = version
            );
            let params = json!({
                "store": draft.store,
                "plugin": draft.plugin,
                "version": version,
            });
            let db = store.clone();
            let id_done = d.id.clone();
            let ws = d.workspace_id.clone();
            let item = d.item_id.clone();
            let session = d.session_id.clone();
            let fallback = line.clone();
            let res = tokio::task::spawn_blocking(move || {
                db.write(|tx| {
                    let now = steve_store::now();
                    steve_store::plugin_install_effects::mark_done(tx, &id_done, now)?;
                    if let Some(item_id) = item.as_deref() {
                        steve_store::item_repo::add_sys_timeline_coded(
                            tx,
                            &ws,
                            item_id,
                            session.as_deref(),
                            TIMELINE_APPROVED,
                            &params,
                            &fallback,
                            now,
                        )?;
                    }
                    Ok::<_, steve_store::StoreError>(())
                })
            })
            .await;
            log_effect_write_result("mark_done_approved", &d.id, res);
            line
        }
        Err(detail) => {
            let line = steve_i18n::t!(
                "hub.item.timeline.plugin_install.failed",
                store = draft.store,
                plugin = draft.plugin,
                detail = detail
            );
            let params = json!({
                "store": draft.store,
                "plugin": draft.plugin,
                "detail": detail,
            });
            let db = store.clone();
            let id_fail = d.id.clone();
            let ws = d.workspace_id.clone();
            let item = d.item_id.clone();
            let session = d.session_id.clone();
            let fallback = line.clone();
            let err_text = detail.clone();
            let res = tokio::task::spawn_blocking(move || {
                db.write(|tx| {
                    let now = steve_store::now();
                    steve_store::plugin_install_effects::mark_failed(tx, &id_fail, &err_text, now)?;
                    if let Some(item_id) = item.as_deref() {
                        steve_store::item_repo::add_sys_timeline_coded(
                            tx,
                            &ws,
                            item_id,
                            session.as_deref(),
                            TIMELINE_FAILED,
                            &params,
                            &fallback,
                            now,
                        )?;
                    }
                    Ok::<_, steve_store::StoreError>(())
                })
            })
            .await;
            log_effect_write_result("mark_failed_install", &d.id, res);
            line
        }
    };
    use steve_modules::vault::SessionSink as _;
    sink.send(
        &d.workspace_id,
        d.item_id.as_deref(),
        d.session_id.as_deref(),
        &msg,
    )
    .await;
    true
}

/// Dispatches `steve_plugin_install`.
pub async fn call(
    plugins: &Plugins,
    store: &Store,
    cx: &McpCx,
    name: &str,
    args: &Value,
) -> Result<ToolOut, String> {
    if name != INSTALL {
        return Err(format!("MCP error -32602: Tool {name} not found"));
    }
    let store_id = args
        .get("store")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "MCP error -32602: expected non-empty string at store".to_string())?
        .to_owned();
    let plugin_id = args
        .get("plugin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "MCP error -32602: expected non-empty string at plugin".to_string())?
        .to_owned();
    let version = match args.get("version") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) if !v.trim().is_empty() => Some(v.trim().to_owned()),
        Some(_) => {
            return Err("MCP error -32602: expected non-empty string at version".to_string());
        }
    };
    if !id_ok(&store_id) {
        return Err(format!("Invalid plugin store id: {store_id}"));
    }
    if !id_ok(&plugin_id) {
        return Err(format!("Invalid plugin id: {plugin_id}"));
    }

    // Instance-wide plugin installation is restricted to a sole instance owner workspace.
    let ws = cx.ws.clone();
    let item_for_cycle = cx.item_id.clone();
    let db = store.clone();
    let (sole_owner, policy, item_open) = tokio::task::spawn_blocking(move || {
        db.read(|r| {
            let item_open = match item_for_cycle.as_deref() {
                Some(item) => steve_store::item_repo::open_cycle(r, &ws, item)?.is_some(),
                None => true,
            };
            Ok::<_, steve_store::StoreError>((
                steve_store::Workspaces(r).sole_instance_owner(&ws)?,
                steve_store::approval::policy(r, &ws)?,
                item_open,
            ))
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    if !sole_owner {
        return Err(
            "Only a sole instance owner workspace may install plugins; ask the instance owner in Settings / Plugins."
                .into(),
        );
    }
    if !item_open {
        return Err("The item cycle is already closed.".into());
    }

    // Verify target store is already configured and offers the requested plugin (never adds new
    // stores or accepts URLs/credentials).
    let stores = plugins.stores().map_err(|e| e.to_string())?;
    let Some(store_rec) = stores.into_iter().find(|s| s.id == store_id) else {
        return Err(format!(
            "Plugin store '{store_id}' is not configured. Adding a new plugin store requires the owner in Settings / Plugins."
        ));
    };
    let Some(plugin_entry) = store_rec
        .index
        .as_ref()
        .and_then(|idx| idx.plugins.iter().find(|p| p.id == plugin_id))
    else {
        return Err(format!(
            "Plugin '{plugin_id}' was not found in configured store '{store_id}'."
        ));
    };
    let target_semver = match version.as_deref() {
        Some(ver) => plugin_entry
            .version(ver)
            .map(|v| v.semver())
            .or_else(|| semver::Version::parse(ver).ok()),
        None => plugin_entry
            .compatible_version(plugins.hub_version())
            .map(|v| v.semver()),
    };
    // Routine pre-authorization covers fresh installs, reinstalls, and forward upgrades only.
    // SemVer downgrades (or unresolved target versions on an already-installed plugin) fall back // bridge-guard-exception: security gate blocking silent plugin version downgrade
    // to the per-action owner approval card.
    let requires_owner_for_downgrade = // bridge-guard-exception: security gate blocking silent plugin version downgrade
        plugins
            .installed(&store_id, &plugin_id)
            .is_some_and(|current| {
                target_semver
                    .as_ref()
                    .is_none_or(|target| *target < current.current.version.semver())
            });

    let verdict = policy.preauthorized.evaluate(BotActionKind::InstallPlugin {
        configured_store: true,
    });
    if !requires_owner_for_downgrade // bridge-guard-exception: security gate blocking silent plugin version downgrade
        && verdict
            == PreauthorizationVerdict::Preauthorized(PreauthorizedActionClass::PluginInstall)
    {
        // Re-verify sole owner, workspace owner identity, open item cycle, and pre-authorization
        // switch right before executing the install to close TOCTOU.
        let db = store.clone();
        let ws = cx.ws.clone();
        let item_for_recheck = cx.item_id.clone();
        let verified_owner = tokio::task::spawn_blocking(move || {
            db.read(|r| {
                if !steve_store::Workspaces(r).sole_instance_owner(&ws)? {
                    return Ok::<_, steve_store::StoreError>(Err(
                        "Only a sole instance owner workspace may install plugins.".to_string(),
                    ));
                }
                if !steve_store::approval::policy(r, &ws)?
                    .preauthorized
                    .plugin_install
                {
                    return Ok(Err(
                        "plugin_install pre-authorization was disabled before install".to_string(),
                    ));
                }
                if let Some(item) = item_for_recheck.as_deref()
                    && steve_store::item_repo::open_cycle(r, &ws, item)?.is_none()
                {
                    return Ok(Err("The item cycle is already closed.".to_string()));
                }
                let Some(owner_id) = steve_store::Members::new(r).owner(&ws)? else {
                    return Ok(Err("Workspace has no owner configured.".to_string()));
                };
                Ok(Ok(owner_id))
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())??;
        if let Some(current) = plugins.installed(&store_id, &plugin_id)
            && target_semver
                .as_ref()
                .is_none_or(|target| *target < current.current.version.semver())
        {
            return Err(format!(
                "Downgrading plugin {store_id}/{plugin_id} below {} requires explicit owner approval (or rollback in Settings / Plugins).", // bridge-guard-exception: security gate blocking silent plugin version downgrade
                current.current.version.version
            ));
        }
        let caller = Caller {
            ws: cx.ws.clone(),
            me: verified_owner,
        };
        let done = match plugins
            .install(&caller, &store_id, &plugin_id, version.as_deref())
            .await
        {
            Ok(done) => done,
            Err(err) => {
                metrics::counter!(
                    "steve_preauthorized_actions_total",
                    "class" => PreauthorizedActionClass::PluginInstall.as_str(),
                    "outcome" => "failed",
                )
                .increment(1);
                return Err(format!(
                    "Failed to install plugin {store_id}/{plugin_id}: {}",
                    refused_message(&err)
                ));
            }
        };
        let installed_ver = done.current.version.version.clone();
        let prev_ver = done.previous.as_ref().map(|v| v.version.version.clone());
        let now = steve_store::now();
        let summary = steve_i18n::t!(
            "hub.item.timeline.preauthorized.plugin_install",
            store = store_id,
            plugin = plugin_id,
            version = installed_ver
        );
        let params = json!({
            "class": PreauthorizedActionClass::PluginInstall.as_str(),
            "action": "install_plugin",
            "store": store_id,
            "plugin": plugin_id,
            "version": installed_ver,
            "previous_version": prev_ver,
            "at": now,
        });
        let db = store.clone();
        let ws = cx.ws.clone();
        let item_id = cx.item_id.clone();
        let session_id = cx.session_id.clone();
        let trace_summary = summary.clone();
        let trace_params = params.clone();
        let target_label = format!("{store_id}/{plugin_id}");
        tokio::task::spawn_blocking(move || {
            db.write(|tx| {
                if let Some(item) = item_id.as_deref() {
                    steve_store::item_repo::add_preauthorized_trace(
                        tx,
                        &ws,
                        item,
                        session_id.as_deref(),
                        PreauthorizedActionClass::PluginInstall,
                        &trace_summary,
                        &trace_params,
                        now,
                    )?;
                } else {
                    tx.audit(
                        &ws,
                        PREAUTHORIZED_APPROVAL_ACTOR,
                        PreauthorizedActionClass::PluginInstall.trace_code(),
                        &target_label,
                        &trace_params,
                    )?;
                }
                Ok::<_, steve_store::StoreError>(())
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        metrics::counter!(
            "steve_preauthorized_actions_total",
            "class" => PreauthorizedActionClass::PluginInstall.as_str(),
            "outcome" => "executed",
        )
        .increment(1);
        return Ok(ToolOut {
            text: format!(
                "Pre-authorized (plugin_install): installed {store_id}/{plugin_id}@{installed_ver}"
            ),
            awaiting_approval: false,
        });
    }

    // Switch disabled or target is a SemVer downgrade: restore the per-action owner approval card. // bridge-guard-exception: security gate blocking silent plugin version downgrade
    let draft = InstallDraft {
        store: store_id.clone(),
        plugin: plugin_id.clone(),
        version: version.clone(),
    };
    let draft_json = serde_json::to_string(&draft).map_err(|e| e.to_string())?;
    let subject_id = format!("{store_id}/{plugin_id}");
    let requested_by = if cx.bot_id.is_empty() {
        "bot".to_owned()
    } else {
        cx.bot_id.clone()
    };
    let db = store.clone();
    let ws = cx.ws.clone();
    let item_id = cx.item_id.clone();
    let session_id = cx.session_id.clone();
    let ver_key = version.clone().unwrap_or_else(|| "latest".into());
    let opened = tokio::task::spawn_blocking(move || {
        db.write(|tx| {
            if let Some(item) = item_id.as_deref()
                && steve_store::item_repo::open_cycle(tx, &ws, item)?.is_none()
            {
                return Ok::<_, steve_store::StoreError>(Err(
                    "The item cycle is already closed.".to_string()
                ));
            }
            if steve_store::decision_repo::open_for(tx, &ws, SUBJECT_TYPE, &subject_id)?.is_some() {
                return Ok(Err(
                    "The user has not answered the earlier request to install this plugin yet."
                        .to_string(),
                ));
            }
            let settled = steve_store::decision_repo::settled_count(
                tx,
                &ws,
                SUBJECT_TYPE,
                &subject_id,
                DecisionKind::Approve.code(),
            )?;
            steve_store::DecisionRows(tx).open(&NewDecision {
                workspace_id: ws.clone(),
                kind: DecisionKind::Approve.code().into(),
                subject_type: SUBJECT_TYPE.into(),
                subject_id: subject_id.clone(),
                item_id: item_id.clone(),
                session_id: session_id.clone(),
                question: String::new(),
                draft: Some(draft_json),
                options: Some(OPTIONS.map(String::from).to_vec()),
                requested_by,
                question_template: Some(DecisionPrompt::InstallPlugin {
                    store: store_id,
                    plugin: plugin_id,
                    version,
                }),
                source: Some(steve_store::DecisionSource::Revision {
                    revision: format!("plugin_install:{subject_id}:{ver_key}:{settled}"),
                }),
                wait: None,
                card: None,
            })?;
            Ok(Ok(()))
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    opened?;
    metrics::counter!(
        "steve_preauthorized_actions_total",
        "class" => PreauthorizedActionClass::PluginInstall.as_str(),
        "outcome" => "approval_card",
    )
    .increment(1);
    Ok(ToolOut {
        text: format!("Approval requested. {END}"),
        awaiting_approval: true,
    })
}
