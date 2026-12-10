//! Pairing and the owner's controls.
//!
//! - `POST /api/nodes/pairings` (signed in): a one-time code `stv1-…` (128 random bits), shown once,
//!   valid 10 minutes. Only its sha256 is stored: the code is high-entropy, so no pepper is needed.
//! - `POST /node/pair {code, pubkey, name, sig}`: the Node proves it holds the key it registers
//!   (`sig` over `"steve-pair-v1" ‖ sha256(code) ‖ pubkey`); the claim is one atomic update. Wrong,
//!   used and expired codes all get the same `denied`, and claims are rate-limited per code (see [`Limiter`]).
//!   The Node is `pending` until its owner confirms the fingerprint the CLI printed.
//! - `GET /api/nodes`, `POST /api/nodes/{id}/confirm|pause|resume|rename|revoke|limit|context`: the owner's only.

use std::sync::Arc;
use std::time::Duration;
use steve_runtime::policy::{Limiter as RateLimiter, RateLimit};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use steve_modules::Caller;
use steve_node_api::{FileAccessReport, HostInfo, NodeId};
use steve_node_wire::identity;
use steve_store::StoreError;
use steve_types::devices::{
    AdminNodeAction, AdminNodeLifecycle, AdminNodeOwnerKind, AdminNodePauseReason, AdminNodeView,
    AdminNodesResponse, MaintenanceLogCategory, MaintenanceLogOutcome, NodeMaintenanceLogEntry,
    NodeMaintenanceLogResponse, NodeOffline, NodeOfflineReason, NodeProtocolOlder, NodeReason,
};

use super::{NodeService, Peer, now};
use crate::error::json_response;

pub const CODE_TTL_MS: i64 = 10 * 60 * 1000;

/// Token buckets for `/node/pair`, per code and one for all. Not per address: every remote claim
/// comes through the proxy on the Hub's machine with the same loopback peer, so a per-address
/// bucket would be one bucket that anyone could drain. Codes carry 128 bits, so brute force is no
/// concern; the per-code bucket stops hammering one code, and the global one, generous enough not
/// to starve real claims, only bounds the work garbage claims cost.
pub struct Limiter {
    buckets: RateLimiter<String>,
    global: RateLimiter<()>,
}
const PER_CODE: RateLimit = RateLimit::Gcra {
    units: std::num::NonZeroU32::MIN,
    per: identity::UPGRADE_HTTP_RATE_LIMIT_PER,
    burst: identity::UPGRADE_HTTP_RATE_LIMIT_BURST,
};
const GLOBAL: RateLimit = RateLimit::Gcra {
    units: std::num::NonZeroU32::MIN,
    per: Duration::from_millis(20),
    burst: 200,
};
impl Default for Limiter {
    fn default() -> Self {
        Self {
            buckets: RateLimiter::new(PER_CODE),
            global: RateLimiter::new(GLOBAL),
        }
    }
}
impl Limiter {
    /// Global admission is consumed first, even when this particular code is exhausted.
    pub fn check_wait(&self, code_hash: &str) -> Result<(), Duration> {
        self.global.check(&()).map_err(|w| w.0)?;
        self.buckets.check(&code_hash.to_owned()).map_err(|w| w.0)
    }
    pub fn take(&self, code_hash: &str) -> bool {
        self.check_wait(code_hash).is_ok()
    }
    #[cfg(test)]
    fn with_clock(clock: Arc<dyn steve_runtime::Clock>) -> Self {
        Self {
            buckets: RateLimiter::with_clock(PER_CODE, clock.clone()),
            global: RateLimiter::with_clock(GLOBAL, clock),
        }
    }
}

fn base32(b: &[u8]) -> String {
    const A: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
    let (mut out, mut acc, mut bits) = (String::new(), 0u32, 0);
    for &x in b {
        acc = (acc << 8) | x as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(A[((acc >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(A[((acc << (5 - bits)) & 31) as usize] as char);
    }
    out
}

pub fn code_hash(code: &str) -> String {
    hex::encode(identity::sha256(code.trim().as_bytes()))
}

fn err(status: u16, e: &str) -> Response {
    json_response(status, &json!({ "error": e }))
}

fn denied() -> Response {
    err(403, "denied")
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, Box<Response>> {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            tracing::error!("nodes: {e}");
            Err(Box::new(err(500, "internal")))
        }
        Err(_) => Err(Box::new(err(500, "internal"))),
    }
}

/// A new one-time code made by `me`, and when it expires. `confirmed`: the Node it pairs is active
/// at once (the Hub's own remote install, see `install.rs`).
pub async fn new_code_until(
    store: &steve_store::Store,
    me: &str,
    confirmed: bool,
) -> Result<(String, i64), StoreError> {
    let raw = identity::random::<16>().map_err(|e| StoreError::Conflict(e.to_string()))?;
    let code = format!("stv1-{}", base32(&raw));
    let (hash, me, store) = (code_hash(&code), me.to_string(), store.clone());
    let t = now();
    let expires = t + CODE_TTL_MS;
    let what = if confirmed {
        "install_pairing_created"
    } else {
        "pairing_created"
    };
    tokio::task::spawn_blocking(move || {
        store.write(|tx| {
            steve_store::nodes::create_pairing_as(tx, &hash, &me, t, expires, confirmed)?;
            steve_store::nodes::audit(tx, None, Some(&me), what, None, t)
        })
    })
    .await
    .map_err(|e| StoreError::Conflict(e.to_string()))??;
    Ok((code, expires))
}

pub async fn new_code(
    store: &steve_store::Store,
    me: &str,
    confirmed: bool,
) -> Result<String, StoreError> {
    Ok(new_code_until(store, me, confirmed).await?.0)
}

pub async fn create(State(svc): State<Arc<NodeService>>, caller: Caller) -> Response {
    let (code, expires) = match new_code_until(&svc.store, &caller.me, false).await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("nodes: {e}");
            return err(500, "internal");
        }
    };
    json_response(
        200,
        &json!({ "code": code, "expires": expires, "pin": svc.pin, "hub_id": svc.hub_id }),
    )
}

#[derive(Deserialize)]
pub struct PairBody {
    code: String,
    pubkey: String,
    name: String,
    sig: String,
}

pub async fn claim(
    State(svc): State<Arc<NodeService>>,
    Peer(peer): Peer,
    headers: HeaderMap,
    Json(b): Json<PairBody>,
) -> Response {
    if !svc.ingress.allows(peer, &headers) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    if !svc.limiter.take(&code_hash(&b.code)) {
        return err(429, "slow down");
    }
    let Some(pubkey) = hex::decode(&b.pubkey)
        .ok()
        .and_then(|v| <[u8; 32]>::try_from(v).ok())
    else {
        return denied();
    };
    let Ok(sig) = hex::decode(&b.sig) else {
        return denied();
    };
    let code = b.code.trim().to_string();
    if !identity::verify(&pubkey, &identity::pair_message(&code, &pubkey), &sig) {
        return denied();
    }
    let name: String = b
        .name
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let name = if name.trim().is_empty() {
        "node".to_string()
    } else {
        name
    };
    let Ok(raw) = identity::random::<8>() else {
        return err(500, "internal");
    };
    let node_id = format!("n_{}", hex::encode(raw));
    let fingerprint = identity::fingerprint(&pubkey);
    let (store, hash, id) = (svc.store.clone(), code_hash(&code), node_id.clone());
    let owner = blocking(move || {
        store.write(|tx| {
            let n = steve_store::nodes::NewNode {
                node_id: &id,
                name: &name,
                pubkey: &pubkey,
                fingerprint: &fingerprint,
            };
            // a key that is already paired is refused like a bad code (by the key itself: a
            // fingerprint stored before M4 is shorter)
            if steve_store::node_directory::registered_key(tx, &pubkey, Some(&fingerprint))? {
                return Ok(None);
            }
            let owner = steve_store::nodes::claim_pairing(tx, &hash, &n, now())?;
            if owner.is_some() {
                steve_store::nodes::audit(tx, Some(&id), owner.as_deref(), "paired", None, now())?;
            }
            Ok(owner)
        })
    })
    .await;
    match owner {
        Ok(Some(_)) => json_response(
            200,
            &json!({
                "node_id": node_id,
                "hub_id": svc.hub_id,
                // the Node refuses welcomes this key did not sign (M1)
                "hub_key": svc.identity.get().map(|k| hex::encode(k.public())),
            }),
        ),
        Ok(None) => denied(),
        Err(r) => *r,
    }
}

#[derive(Deserialize)]
pub struct RotateBody {
    node_id: String,
    new_pubkey: String,
    /// [`identity::rotate_message`] signed by the key the Hub knows, and by the new one.
    sig_old: String,
    sig_new: String,
}

/// `POST /node/rotate` (M4): a Node replaces its key. Both keys sign the change (the old one says
/// it is this Node, the new one that the Node holds it), bound to this Hub; the Hub swaps the key
/// where the old one is still current, closes the link of the old key, and audits it. The Node
/// then connects with its new key. A Node that lost its key cannot do this: it is revoked and
/// paired again.
pub async fn rotate(
    State(svc): State<Arc<NodeService>>,
    Peer(peer): Peer,
    headers: HeaderMap,
    Json(b): Json<RotateBody>,
) -> Response {
    if !svc.ingress.allows(peer, &headers) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    if !svc
        .limiter
        .take(&code_hash(&format!("rotate:{}", b.node_id)))
    {
        return err(429, "slow down");
    }
    let key = |h: &str| {
        hex::decode(h)
            .ok()
            .and_then(|v| <[u8; 32]>::try_from(v).ok())
    };
    let (Some(new), Ok(sig_old), Ok(sig_new)) = (
        key(&b.new_pubkey),
        hex::decode(&b.sig_old),
        hex::decode(&b.sig_new),
    ) else {
        return denied();
    };
    let (store, node) = (svc.store.clone(), b.node_id.clone());
    let old =
        blocking(move || store.read(|r| steve_store::node_directory::link_key(r, &node))).await;
    let old = match old {
        Ok(Some(k)) => match <[u8; 32]>::try_from(k.as_slice()) {
            Ok(k) => k,
            Err(_) => return denied(),
        },
        Ok(None) => return denied(),
        Err(r) => return *r,
    };
    let msg = identity::rotate_message(&svc.hub_id, &b.node_id, &old, &new);
    if new == old
        || !identity::verify(&old, &msg, &sig_old)
        || !identity::verify(&new, &msg, &sig_new)
    {
        return denied();
    }
    let fingerprint = identity::fingerprint(&new);
    let (store, node, fp) = (svc.store.clone(), b.node_id.clone(), fingerprint.clone());
    let swapped = blocking(move || {
        store.write(|tx| {
            let swapped = steve_store::node_directory::rotate_key(tx, &node, &old, &new, &fp)?;
            if swapped {
                steve_store::nodes::audit(tx, Some(&node), None, "key_rotated", Some(&fp), now())?;
            }
            Ok(swapped)
        })
    })
    .await;
    match swapped {
        Ok(true) => {
            // the link of the old key goes; the Node dials again with the new one
            let _g = svc.links.lock().await;
            svc.registry.kill(&b.node_id, "key rotated");
            json_response(200, &json!({ "fingerprint": fingerprint }))
        }
        Ok(false) => denied(),
        Err(r) => *r,
    }
}

/// How the Node's latest link reached the Hub (G1), with its latency while it is up.
fn link_view(svc: &NodeService, n: &steve_store::nodes::NodeRow, linked: bool) -> Value {
    let rtt = svc.registry.rtt(&n.node_id).filter(|_| linked);
    match n
        .link
        .as_deref()
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
    {
        Some(mut l) => {
            l["latency_ms"] = json!(rtt.map(|r| r.0));
            l["latency_at"] = json!(rtt.map(|r| r.1));
            l
        }
        None => Value::Null,
    }
}

fn hub_version(up: Option<&super::upgrade::Upgrades>) -> String {
    up.and_then(|u| u.hub())
        .map(|b| b.version.clone())
        .unwrap_or_else(|| {
            option_env!("STEVE_BUILD_VERSION")
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .to_string()
        })
}

/// Writes the Node's protocol and typed link mode (`normal` | `upgrade_only`) from a single
/// [`LinkSnapshot`]; returns whether it is currently upgrade-only.
fn protocol_view(snap: &super::LinkSnapshot, v: &mut Value) -> bool {
    v["link_mode"] = json!(snap.link_mode);
    v["protocol"] = json!(snap.protocol);
    v["protocol_older"] = json!(snap.protocol_older);
    snap.upgrade_only()
}

fn offline(n: &steve_store::nodes::NodeRow, failure: Option<&str>, now: i64) -> NodeOffline {
    use NodeOfflineReason::*;
    let reason = match (n.state.as_str(), failure, n.last_seen) {
        ("pending", _, _) => AwaitingConfirmation,
        ("revoked", _, _) => Revoked,
        (_, Some(why), _) if why.starts_with("incompatible:") => ProtocolMismatch,
        (_, Some(_), _) => HandshakeFailed,
        (_, None, None) => NeverConnected,
        _ => Unreachable,
    };
    // A heartbeat timeout or Hub restart makes this approximate.
    let since = n.revoked_at.or(n.last_seen).unwrap_or(n.created).min(now);
    NodeOffline {
        reason,
        since,
        duration_ms: now.saturating_sub(since),
    }
}

#[derive(Default, Deserialize)]
pub struct ListNodesQuery {
    #[serde(default)]
    pub include_archived: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct MaintenanceLogQuery {
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Lookback window (30 days in ms) for computing recent Node session usage and auto-archiving.
const LIST_THIRTY_DAYS_MS: i64 = 30 * 24 * 60 * 60 * 1000;

fn is_auto_archived(n: &steve_store::nodes::NodeRow, sessions_30d: u32) -> bool {
    !n.local && n.state == "revoked" && n.last_seen.is_none() && sessions_30d == 0
}

pub async fn list(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Query(q): Query<ListNodesQuery>,
) -> Response {
    let store = svc.store.clone();
    let include_archived = q.include_archived.as_deref() == Some("1");
    let now_ms = now();
    let since_ms = now_ms.saturating_sub(LIST_THIRTY_DAYS_MS);
    // each with how many of its turns run and wait, against its `max_sessions`
    let data = match blocking(move || {
        let bots = store.bots().list(Some(&caller.ws))?;
        store.read(|c| {
            let default = steve_store::nodes::upgrade_default(c)?;
            let mut rows = steve_store::nodes::list_for_owner(c, &caller.me)?;
            if !rows.iter().any(|n| n.local)
                && crate::api::is_hub_admin_in_db(c, &caller.me)?
                && let Some(local) =
                    steve_store::nodes::get(c, crate::wire::local_service::NODE_ID)?
                && local.local
            {
                rows.insert(0, local);
            }
            let (sessions_by_node, _) = steve_store::nodes::session_counts_30d(c, since_ms)?;
            let queued_by_node = steve_store::nodes::queued_sessions_by_node(c)?;
            let mut bots_by_node: std::collections::BTreeMap<String, Vec<Value>> =
                std::collections::BTreeMap::new();
            let mut exclusive_counts: std::collections::BTreeMap<String, u32> =
                std::collections::BTreeMap::new();
            for bot in bots.into_iter().filter(|b| b.enabled && !b.main) {
                let bindings = steve_store::bot_dispatch::bindings(c, &caller.ws, &bot.id)?;
                if bindings.len() == 1 {
                    *exclusive_counts.entry(bindings[0].clone()).or_insert(0) += 1;
                }
                for nid in bindings {
                    bots_by_node.entry(nid).or_default().push(json!({
                        "id": bot.id,
                        "name": bot.name,
                        "harness": bot.harness,
                        "model": bot.model,
                    }));
                }
            }
            let mut requester_names = std::collections::HashMap::<String, Option<String>>::new();
            let rows = rows
                .into_iter()
                .map(|n| {
                    let latest = steve_store::nodes::upgrade_latest(c, &n.node_id)?;
                    let attempts = match latest.as_ref() {
                        Some(run) if run.phase == "failed" => {
                            Some(steve_store::nodes::upgrade_attempts_for_build(
                                c,
                                &n.node_id,
                                &run.version,
                                &run.commit_sha,
                            )?)
                        }
                        _ => None,
                    };
                    let removal = steve_store::nodes::removal_latest(c, &n.node_id)?;
                    let requester = if let Some(run) = latest.as_ref()
                        && run.requested_by != steve_types::devices::NODE_UPGRADE_REQUESTER_HUB
                    {
                        let is_self = run.requested_by == caller.me;
                        let name = if let Some(cached) = requester_names.get(&run.requested_by) {
                            cached.clone()
                        } else {
                            let resolved = steve_store::UserRows(c)
                                .display_name(&caller.ws, &run.requested_by)?
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty());
                            requester_names.insert(run.requested_by.clone(), resolved.clone());
                            resolved
                        };
                        Some(super::upgrade::UpgradeRequester { is_self, name })
                    } else {
                        None
                    };
                    Ok((
                        steve_store::runtime::session_room(c, &n.node_id)?,
                        n,
                        latest,
                        attempts,
                        requester,
                        removal,
                    ))
                })
                .collect::<steve_store::Result<Vec<_>>>()?;
            Ok((
                default,
                rows,
                sessions_by_node,
                queued_by_node,
                bots_by_node,
                exclusive_counts,
            ))
        })
    })
    .await
    {
        Ok(r) => r,
        Err(r) => return *r,
    };
    let (default, rows, sessions_by_node, queued_by_node, mut bots_by_node, exclusive_counts) =
        data;
    let up = svc.upgrades.get().cloned();
    let rm = svc.removals.get().cloned();
    let current_hub_version = hub_version(up.as_deref());
    let local_node_version =
        crate::wire::local_service::running_version(&svc.fleet.data_dir().join("node"));
    let mut archived_count: u32 = 0;
    let mut items: Vec<Value> = Vec::with_capacity(rows.len());
    for (room, n, latest, attempts, requester, removal) in rows {
        let sess_30d = sessions_by_node.get(&n.node_id).copied().unwrap_or(0);
        let auto_archived = is_auto_archived(&n, sess_30d);
        if auto_archived {
            archived_count += 1;
            if !include_archived {
                continue;
            }
        }
        let snap = svc.fleet.link_snapshot(&n.node_id);
        let linked = snap.linked();
        let mut v = serde_json::to_value(&n).unwrap_or(Value::Null);
        v["linked"] = json!(linked);
        v["running"] = json!(room.running);
        v["waiting"] = json!(room.waiting);
        // the limit in force: the Hub's own Node keeps it on the Hub's device row
        v["max_sessions"] = json!(room.max);
        v["auto_archived"] = json!(auto_archived);
        v["sessions_30d"] = json!(sess_30d);
        v["queued_sessions"] = json!(queued_by_node.get(&n.node_id).copied().unwrap_or(0));
        v["exclusive_bot_count"] = json!(exclusive_counts.get(&n.node_id).copied().unwrap_or(0));
        v["bound_bots"] = json!(bots_by_node.remove(&n.node_id).unwrap_or_default());
        // how its latest link reached the Hub (G1): kept while it is away (`linked` says
        // whether it is up); its latency only while it is
        v["link"] = link_view(&svc, &n, linked);
        // what its machine is, as it last said (G2)
        v["host"] = json!(n.host.as_deref().and_then(|h| {
            let mut host = serde_json::from_str::<HostInfo>(h).ok()?;
            if let Some(policy) = host.policy.as_mut() {
                let now_ms = now();
                policy.pending_requests.retain(|r| r.expires_at > now_ms);
            }
            Some(host)
        }));
        let failure = snap.link_failure.as_ref();
        v["offline"] =
            json!((!linked).then(|| offline(&n, failure.map(|f| f.reason.as_str()), now())));
        if let Some(failure) = failure {
            let error = super::NodeFleet::link_failure_diagnostic(&failure.reason);
            v["link_error"] = json!({ "at": failure.at, "error": error });
        }
        let upgrade_only = protocol_view(&snap, &mut v);
        let node_version = if n.local {
            local_node_version
                .clone()
                .or_else(|| Some(current_hub_version.clone()))
        } else {
            snap.generation
                .and_then(|g| up.as_ref()?.seen_for_generation(&n.node_id, g))
                .and_then(|s| s.build)
                .map(|b| b.version)
        };
        v["node_version"] = json!(node_version);
        v["hub_version"] = json!(current_hub_version);
        if n.local {
            v["local_updating"] = json!(svc.local_status.get());
        }
        // from the key, at today's length: a Node paired before M4 stored 16 digits
        if let Ok(k) = <[u8; 32]>::try_from(n.pubkey.as_slice()) {
            v["fingerprint"] = json!(identity::fingerprint(&k));
        }
        if let Some(rm) = &rm {
            v["removal"] = rm.view(&n, &snap, removal.as_ref());
            // asked in the background (deduplicated per Node): the next list shows whether it can remove itself
            if let Some(generation) = snap.generation
                && !upgrade_only
                && !n.local
                && rm.seen_for_generation(&n.node_id, generation).is_none()
            {
                rm.spawn_look_if_idle(n.node_id.clone());
            }
        }
        if let Some(up) = &up {
            v["upgrade"] = up.view(
                &n,
                &default,
                latest.as_ref(),
                requester.as_ref(),
                &snap,
                attempts,
            );
            // asked in the background (deduplicated per Node): push a refresh once the Node reports its build
            if let Some(generation) = snap.generation
                && !n.local
                && up.seen_for_generation(&n.node_id, generation).is_none()
            {
                up.spawn_look_if_idle(svc.store.clone(), n.node_id.clone());
            }
        }
        items.push(v);
    }
    json_response(
        200,
        &json!({
            "nodes": items,
            "archived_count": archived_count,
            "upgrade_default": default,
            "hub_build": up.as_ref().and_then(|u| u.hub().cloned()),
            "hub_version": current_hub_version,
        }),
    )
}

/// Owner-only merged maintenance & automation log (`node_maintenance_log` + `node_audit`).
pub async fn maintenance_log(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Query(q): Query<MaintenanceLogQuery>,
) -> Response {
    let store = svc.store.clone();
    let me = caller.me;
    let node_id = q.node_id.filter(|s| !s.trim().is_empty());
    let limit = q
        .limit
        .unwrap_or(steve_store::nodes::DEFAULT_MAINTENANCE_LOG_LIMIT);
    let result = blocking(move || {
        store.read(|c| {
            let is_owner = crate::api::is_hub_admin_in_db(c, &me)?;
            if !is_owner {
                return Ok(None);
            }
            let rows = steve_store::nodes::list_maintenance_log(c, node_id.as_deref(), limit)?;
            let entries: Vec<NodeMaintenanceLogEntry> = rows
                .into_iter()
                .map(|r| NodeMaintenanceLogEntry {
                    id: r.id,
                    at: r.at,
                    node_id: r.node_id,
                    node_name: r.node_name,
                    actor: r.actor,
                    category: MaintenanceLogCategory::parse(&r.category),
                    action: r.action,
                    target: r.target,
                    outcome: MaintenanceLogOutcome::parse(&r.outcome),
                    summary: r.summary,
                    detail: r.detail,
                })
                .collect();
            Ok(Some(NodeMaintenanceLogResponse { entries }))
        })
    })
    .await;
    match result {
        Ok(Some(resp)) => {
            ::metrics::counter!("steve_hub_node_maintenance_log_reads_total", "outcome" => "ok")
                .increment(1);
            Json(resp).into_response()
        }
        Ok(None) => {
            ::metrics::counter!(
                "steve_hub_node_maintenance_log_reads_total",
                "outcome" => "forbidden"
            )
            .increment(1);
            err(403, &steve_i18n::t!("hub.nodes.maintenance_owner_only"))
        }
        Err(r) => {
            ::metrics::counter!(
                "steve_hub_node_maintenance_log_reads_total",
                "outcome" => "error"
            )
            .increment(1);
            *r
        }
    }
}

pub async fn recheck_file_access(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Path(id): Path<String>,
) -> Response {
    let Ok(node) = NodeId::new(id) else {
        return err(404, "Node not found");
    };
    let (store, id, me) = (svc.store.clone(), node.to_string(), caller.me.clone());
    let allowed =
        blocking(move || {
            store.read(|r| {
                let Some(owner) = steve_store::node_directory::owner_if_connectable(r, &id)? else {
                    return Ok(false);
                };
                if owner == me {
                    return Ok(true);
                }
                Ok(id == crate::wire::local_service::NODE_ID
                    && crate::api::is_hub_admin_in_db(r, &me)?)
            })
        })
        .await;
    match allowed {
        Ok(true) => {}
        Ok(false) => return err(404, "Node not found"),
        Err(response) => return *response,
    }
    let Some(conn) = svc
        .registry
        .conn(node.as_str())
        .filter(|c| !c.is_closed() && !c.is_upgrade())
    else {
        return Json(FileAccessReport::unknown()).into_response();
    };
    let report = super::listener::learn_host(svc, node, conn)
        .await
        .and_then(|host| host.file_access)
        .unwrap_or_else(FileAccessReport::unknown);
    Json(report).into_response()
}

#[derive(Deserialize, Default)]
pub struct RenameBody {
    #[serde(default)]
    name: String,
    /// `limit`: how many sessions the Node runs at once (1–256).
    #[serde(default)]
    max_sessions: Option<i64>,
    /// `context`: whether the owner's sessions on the Node load the owner's personal harness
    /// configuration there: `on`, `off`, or `inherit` (the Hub's default, `/api/node-context`).
    #[serde(default)]
    owner_context: Option<String>,
    /// `upgrade_policy`: `auto` | `notify` | `off`, or empty for the Hub's default.
    #[serde(default)]
    policy: Option<String>,
}

pub async fn act(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Path((id, action)): Path<(String, String)>,
    body: Option<Json<RenameBody>>,
) -> Response {
    let (store, me, node) = (svc.store.clone(), caller.me.clone(), id.clone());
    let (name, max_sessions, choice, policy) = body
        .map(|b| (b.0.name, b.0.max_sessions, b.0.owner_context, b.0.policy))
        .unwrap_or_default();
    let policy = policy.filter(|p| !p.is_empty());
    let detail_policy = policy.clone();
    let action2 = action.clone();
    let done = blocking(move || {
        store.write(|tx| {
            use steve_store::nodes::*;
            let ok = match action2.as_str() {
                "confirm" => set_state(tx, &node, &me, "pending", "active")?,
                "pause" => set_state(tx, &node, &me, "active", "paused")?,
                "resume" => set_state(tx, &node, &me, "paused", "active")?,
                "revoke" => revoke(tx, &node, &me, now())?,
                "limit" => match max_sessions {
                    Some(n) => set_max_sessions(tx, &node, &me, n)?,
                    None => false,
                },
                "context" => match choice.as_deref() {
                    Some("on") => set_owner_context(tx, &node, &me, Some(true))?,
                    Some("off") => set_owner_context(tx, &node, &me, Some(false))?,
                    Some("inherit") => set_owner_context(tx, &node, &me, None)?,
                    _ => false,
                },
                "upgrade_policy" => set_upgrade_policy(tx, &node, &me, policy.as_deref())?,
                "rename" => {
                    let n: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
                    !n.trim().is_empty() && rename(tx, &node, &me, &n)?
                }
                _ => return Ok(None),
            };
            if ok {
                let detail = match action2.as_str() {
                    "limit" => max_sessions.map(|n| n.to_string()),
                    "context" => choice.clone(),
                    "upgrade_policy" => {
                        Some(detail_policy.clone().unwrap_or_else(|| "default".into()))
                    }
                    _ => None,
                };
                audit(
                    tx,
                    Some(&node),
                    Some(&me),
                    &action2,
                    detail.as_deref(),
                    now(),
                )?;
            }
            Ok(Some(ok))
        })
    })
    .await;
    match done {
        Err(r) => *r,
        Ok(None) => err(404, "not found"),
        // not the owner's, or not in a state that allows it: one answer
        Ok(Some(false)) => err(409, "not possible"),
        Ok(Some(true)) => {
            // after the commit, under the lock a link is installed with: a link being installed
            // either saw this change in the store or is in the registry by now
            if action == "revoke" {
                svc.revoked(&id).await;
                return json_response(200, &json!({ "ok": true }));
            }
            if matches!(action.as_str(), "pause" | "resume") {
                sync_live_pause_state(&svc, &id).await;
            }
            json_response(200, &json!({ "ok": true }))
        }
    }
}

/// Synchronize the live registry link and runtime hold with the committed DB state under
/// `svc.links`, preventing concurrent pause/resume requests from inverting runtime vs DB order.
async fn sync_live_pause_state(svc: &NodeService, id: &str) {
    let _g = svc.links.lock().await;
    let (store, node_id) = (svc.store.clone(), id.to_string());
    match tokio::task::spawn_blocking(move || store.read(|c| steve_store::nodes::get(c, &node_id)))
        .await
    {
        Ok(Ok(Some(row))) if matches!(row.state.as_str(), "paused" | "active") => {
            let paused = row.state == "paused";
            let conn = svc.registry.conn(id);
            let upgrade_only = conn
                .as_ref()
                .is_some_and(|c| !c.is_closed() && c.is_upgrade());
            if let Some(c) = conn {
                c.notify("paused", json!({ "paused": paused }));
            }
            if let Some(rt) = svc.fleet.runtime_for(id) {
                rt.set_paused(paused || upgrade_only);
            }
        }
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            tracing::warn!(node = %id, "reading committed node state for pause sync: {e}");
        }
        Err(e) => {
            tracing::warn!(node = %id, "joining pause sync read task: {e}");
        }
    }
}

fn is_version_behind(
    node_version: Option<&str>,
    hub_version: &str,
    upgrade_only: bool,
    protocol_older: Option<NodeProtocolOlder>,
) -> bool {
    if let (Some(nv), Ok(hv)) = (
        node_version.and_then(|v| steve_node_api::upgrade_bridge::release_version(v).ok()),
        steve_node_api::upgrade_bridge::release_version(hub_version),
    ) {
        return nv < hv;
    }
    upgrade_only && protocol_older == Some(NodeProtocolOlder::Node)
}

enum AdminNodeOutcome {
    Forbidden,
    ActionNotFound,
    NotFound,
    LocalManagedSeparately,
    AlreadyRevoked,
    StateConflict,
    Applied(AdminNodeAction),
}

fn contract_err(error: steve_types::Error) -> Response {
    crate::error::ApiError::Contract(error).into_response()
}

fn resolve_display_name(
    c: &mut impl steve_store::Read,
    ws: &str,
    cache: &mut std::collections::HashMap<String, Option<String>>,
    user_id: &str,
) -> steve_store::Result<Option<String>> {
    if user_id.is_empty() || user_id == "system" {
        return Ok(None);
    }
    if let Some(cached) = cache.get(user_id) {
        return Ok(cached.clone());
    }
    let resolved = steve_store::UserRows(c)
        .display_name(ws, user_id)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    cache.insert(user_id.to_string(), resolved.clone());
    Ok(resolved)
}

fn resolve_is_hub_admin(
    c: &mut impl steve_store::Read,
    cache: &mut std::collections::HashMap<String, bool>,
    user_id: &str,
) -> steve_store::Result<bool> {
    if user_id.is_empty() || user_id == "system" {
        return Ok(false);
    }
    if let Some(&cached) = cache.get(user_id) {
        return Ok(cached);
    }
    let is_admin = steve_store::UserRows(c).is_hub_admin(user_id)?;
    cache.insert(user_id.to_string(), is_admin);
    Ok(is_admin)
}

pub async fn admin_list(State(svc): State<Arc<NodeService>>, caller: Caller) -> Response {
    let store = svc.store.clone();
    let me = caller.me.clone();
    let ws = caller.ws.clone();
    let rows = match blocking(move || {
        store.read(|c| {
            if !steve_store::UserRows(c).is_hub_admin(&me)? {
                return Ok(None);
            }
            let local_admits = steve_store::node_sessions::planning::local_admits_work(c)?;
            let rows = steve_store::nodes::list_all(c)?;
            let mut name_cache = std::collections::HashMap::<String, Option<String>>::new();
            let mut admin_cache = std::collections::HashMap::<String, bool>::new();
            let mut out = Vec::with_capacity(rows.len());
            for n in rows {
                let state = if n.local {
                    if local_admits {
                        AdminNodeLifecycle::Active
                    } else {
                        AdminNodeLifecycle::Paused
                    }
                } else {
                    AdminNodeLifecycle::parse(&n.state).ok_or_else(|| {
                        StoreError::Conflict(format!("invalid node state in store: {}", n.state))
                    })?
                };
                let pause_reason = if !n.local && state == AdminNodeLifecycle::Paused {
                    let is_takeover = steve_store::nodes::latest_pause_is_takeover(c, &n.node_id)?;
                    Some(if is_takeover {
                        AdminNodePauseReason::TakeoverSuspected
                    } else {
                        AdminNodePauseReason::Manual
                    })
                } else {
                    None
                };
                let is_system_owner = n.local || n.owner == "system";
                let (owner_kind, owner_name, owner_is_hub_admin) = if is_system_owner {
                    (AdminNodeOwnerKind::Hub, None, false)
                } else {
                    (
                        AdminNodeOwnerKind::User,
                        resolve_display_name(c, &ws, &mut name_cache, &n.owner)?,
                        resolve_is_hub_admin(c, &mut admin_cache, &n.owner)?,
                    )
                };
                let revoked_by_name = match n.revoked_by.as_deref() {
                    Some(by) => resolve_display_name(c, &ws, &mut name_cache, by)?,
                    None => None,
                };
                let room = steve_store::runtime::session_room(c, &n.node_id)?;
                out.push((
                    n,
                    state,
                    pause_reason,
                    owner_kind,
                    owner_name,
                    owner_is_hub_admin,
                    revoked_by_name,
                    room,
                ));
            }
            Ok(Some(out))
        })
    })
    .await
    {
        Ok(Some(rows)) => rows,
        Ok(None) => {
            metrics::counter!(
                "steve_hub_admin_node_list_total",
                "outcome" => "forbidden"
            )
            .increment(1);
            return contract_err(NodeReason::admin_only(steve_i18n::t!(
                "hub.nodes.admin_only"
            )));
        }
        Err(r) => {
            metrics::counter!(
                "steve_hub_admin_node_list_total",
                "outcome" => "error"
            )
            .increment(1);
            return *r;
        }
    };

    let up = svc.upgrades.get().cloned();
    let current_hub_version = hub_version(up.as_deref());
    let local_node_version =
        crate::wire::local_service::running_version(&svc.fleet.data_dir().join("node"));
    let now_ms = now();
    let items: Vec<AdminNodeView> = rows
        .into_iter()
        .map(
            |(
                n,
                state,
                pause_reason,
                owner_kind,
                owner_name,
                owner_is_hub_admin,
                revoked_by_name,
                room,
            )| {
                let snap = svc.fleet.link_snapshot(&n.node_id);
                let linked = snap.linked();
                let failure = snap.link_failure.as_ref();
                let offline_view =
                    (!linked).then(|| offline(&n, failure.map(|f| f.reason.as_str()), now_ms));
                let upgrade_only = snap.upgrade_only();
                let protocol_older = snap.protocol_older;
                let node_version = if n.local {
                    local_node_version
                        .clone()
                        .or_else(|| Some(current_hub_version.clone()))
                } else {
                    snap.generation
                        .and_then(|g| up.as_ref()?.seen_for_generation(&n.node_id, g))
                        .and_then(|s| s.build)
                        .map(|b| b.version)
                };
                let version_behind = if n.local {
                    false
                } else {
                    is_version_behind(
                        node_version.as_deref(),
                        &current_hub_version,
                        upgrade_only,
                        protocol_older,
                    )
                };
                AdminNodeView {
                    is_mine: !n.local && n.owner == caller.me,
                    node_id: n.node_id,
                    name: n.name,
                    local: n.local,
                    owner_kind,
                    owner: n.owner,
                    owner_name,
                    owner_is_hub_admin,
                    state,
                    pause_reason,
                    linked,
                    offline: offline_view,
                    node_version,
                    version_behind,
                    last_seen: n.last_seen,
                    revoked_at: n.revoked_at,
                    revoked_by: n.revoked_by,
                    revoked_by_name,
                    max_sessions: room.max,
                    running: room.running,
                    waiting: room.waiting,
                    created: n.created,
                }
            },
        )
        .collect();

    metrics::counter!(
        "steve_hub_admin_node_list_total",
        "outcome" => "ok"
    )
    .increment(1);
    Json(AdminNodesResponse {
        nodes: items,
        off: None,
        hub_version: Some(current_hub_version),
    })
    .into_response()
}

pub async fn admin_act(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    Path((id, action)): Path<(String, String)>,
) -> Response {
    let parsed_action = AdminNodeAction::parse(&action);
    let action_label = parsed_action.map_or("unknown", AdminNodeAction::as_str);
    let (store, me, node) = (svc.store.clone(), caller.me.clone(), id.clone());
    let done = blocking(move || {
        store.write(|tx| {
            use steve_store::nodes::AdminNodeMutation;
            if !steve_store::UserRows(tx).is_hub_admin(&me)? {
                return Ok(AdminNodeOutcome::Forbidden);
            }
            let Some(act) = parsed_action else {
                return Ok(AdminNodeOutcome::ActionNotFound);
            };
            let ts = now();
            let mutation = match act {
                AdminNodeAction::Pause => {
                    steve_store::nodes::set_state_admin(tx, &node, "active", "paused")?
                }
                AdminNodeAction::Resume => {
                    steve_store::nodes::set_state_admin(tx, &node, "paused", "active")?
                }
                AdminNodeAction::Revoke => steve_store::nodes::revoke_admin(tx, &node, &me, ts)?,
            };
            let prev = match mutation {
                AdminNodeMutation::Applied(prev) => prev,
                AdminNodeMutation::NotFound => return Ok(AdminNodeOutcome::NotFound),
                AdminNodeMutation::LocalNotSupported => {
                    return Ok(AdminNodeOutcome::LocalManagedSeparately);
                }
                AdminNodeMutation::AlreadyRevoked => return Ok(AdminNodeOutcome::AlreadyRevoked),
                AdminNodeMutation::InvalidState { .. } => {
                    return Ok(AdminNodeOutcome::StateConflict);
                }
            };
            steve_store::nodes::audit(
                tx,
                Some(&node),
                Some(&me),
                &format!("admin_{}", act.as_str()),
                Some(&prev.owner),
                ts,
            )?;
            // Admin Node actions are Hub-scoped events: write workspace audit under steve_store::WS
            // so every Hub admin sees them regardless of which workspace the caller happened to view.
            tx.audit(
                steve_store::WS,
                &me,
                act.audit_action(),
                &node,
                &json!({
                    "actor": me,
                    "owner": prev.owner,
                    "node_name": prev.name,
                    "local": prev.local,
                    "admin_action": true,
                    "on_behalf_of_other": prev.owner != me,
                }),
            )?;
            Ok(AdminNodeOutcome::Applied(act))
        })
    })
    .await;

    match done {
        Err(r) => {
            metrics::counter!(
                "steve_hub_admin_node_actions_total",
                "action" => action_label,
                "outcome" => "error"
            )
            .increment(1);
            *r
        }
        Ok(AdminNodeOutcome::Forbidden) => {
            metrics::counter!(
                "steve_hub_admin_node_actions_total",
                "action" => action_label,
                "outcome" => "forbidden"
            )
            .increment(1);
            contract_err(NodeReason::admin_only(steve_i18n::t!(
                "hub.nodes.admin_only"
            )))
        }
        Ok(AdminNodeOutcome::ActionNotFound) => {
            metrics::counter!(
                "steve_hub_admin_node_actions_total",
                "action" => "unknown",
                "outcome" => "not_found"
            )
            .increment(1);
            contract_err(NodeReason::admin_action_not_found(steve_i18n::t!(
                "hub.nodes.admin_action_not_found"
            )))
        }
        Ok(AdminNodeOutcome::NotFound) => {
            metrics::counter!(
                "steve_hub_admin_node_actions_total",
                "action" => action_label,
                "outcome" => "not_found"
            )
            .increment(1);
            contract_err(NodeReason::admin_node_not_found(steve_i18n::t!(
                "hub.nodes.admin_node_not_found"
            )))
        }
        Ok(AdminNodeOutcome::LocalManagedSeparately) => {
            metrics::counter!(
                "steve_hub_admin_node_actions_total",
                "action" => action_label,
                "outcome" => "conflict"
            )
            .increment(1);
            contract_err(NodeReason::admin_local_managed_separately(steve_i18n::t!(
                "hub.nodes.admin_local_managed_separately"
            )))
        }
        Ok(AdminNodeOutcome::AlreadyRevoked) => {
            metrics::counter!(
                "steve_hub_admin_node_actions_total",
                "action" => action_label,
                "outcome" => "conflict"
            )
            .increment(1);
            contract_err(NodeReason::admin_already_revoked(steve_i18n::t!(
                "hub.nodes.admin_already_revoked"
            )))
        }
        Ok(AdminNodeOutcome::StateConflict) => {
            metrics::counter!(
                "steve_hub_admin_node_actions_total",
                "action" => action_label,
                "outcome" => "conflict"
            )
            .increment(1);
            contract_err(NodeReason::admin_state_conflict(steve_i18n::t!(
                "hub.nodes.admin_state_conflict"
            )))
        }
        Ok(AdminNodeOutcome::Applied(act)) => {
            metrics::counter!(
                "steve_hub_admin_node_actions_total",
                "action" => act.as_str(),
                "outcome" => "ok"
            )
            .increment(1);
            match act {
                AdminNodeAction::Revoke => {
                    svc.revoked(&id).await;
                }
                AdminNodeAction::Pause | AdminNodeAction::Resume => {
                    sync_live_pause_state(&svc, &id).await;
                }
            }
            json_response(200, &json!({ "ok": true }))
        }
    }
}

pub async fn admin_off_list(axum::Extension(c): axum::Extension<crate::api::Ctx>) -> Response {
    if !crate::api::is_hub_admin(&c) {
        metrics::counter!(
            "steve_hub_admin_node_list_total",
            "outcome" => "forbidden"
        )
        .increment(1);
        return contract_err(NodeReason::admin_only(steve_i18n::t!(
            "hub.nodes.admin_only"
        )));
    }
    metrics::counter!(
        "steve_hub_admin_node_list_total",
        "outcome" => "off"
    )
    .increment(1);
    Json(AdminNodesResponse {
        nodes: Vec::new(),
        off: Some(true),
        hub_version: None,
    })
    .into_response()
}

pub async fn admin_off_act(
    axum::Extension(c): axum::Extension<crate::api::Ctx>,
    Path(rest): Path<String>,
) -> Response {
    let action_label = rest
        .rsplit('/')
        .next()
        .and_then(AdminNodeAction::parse)
        .map_or("unknown", AdminNodeAction::as_str);
    if !crate::api::is_hub_admin(&c) {
        metrics::counter!(
            "steve_hub_admin_node_actions_total",
            "action" => action_label,
            "outcome" => "forbidden"
        )
        .increment(1);
        return contract_err(NodeReason::admin_only(steve_i18n::t!(
            "hub.nodes.admin_only"
        )));
    }
    metrics::counter!(
        "steve_hub_admin_node_actions_total",
        "action" => action_label,
        "outcome" => "conflict"
    )
    .increment(1);
    contract_err(NodeReason::admin_nodes_off(steve_i18n::t!(
        "hub.nodes.admin_nodes_off"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_table_preserves_burst_refill_and_atomic_rejection() {
        for (quota, burst, unit_ms) in [(PER_CODE, 5, 10_000), (GLOBAL, 200, 20)] {
            let clock = Arc::new(steve_runtime::FakeClock::new(0));
            let bucket = RateLimiter::with_clock(quota, clock.clone());
            for _ in 0..burst {
                assert!(bucket.check(&()).is_ok());
            }
            for (ms, allowed) in [
                (0, false),
                (unit_ms - 1, false),
                (unit_ms, true),
                (unit_ms, false),
                (unit_ms * 2, true),
            ] {
                clock.set(ms);
                assert_eq!(bucket.check(&()).is_ok(), allowed, "{quota:?} at {ms}");
            }
            // governor keeps a key for one more replenish interval before it is fresh again
            clock.advance(unit_ms * (burst + 1));
            assert!(bucket.is_empty());
        }
    }
    #[test]
    fn garbage_codes_do_not_reset_a_hammered_one() {
        let clock = Arc::new(steve_runtime::FakeClock::new(0));
        let l = Limiter::with_clock(clock.clone());
        for _ in 0..5 {
            assert!(l.take("target"));
        }
        assert!(!l.take("target"));
        // Inactive keys are evicted, without clearing the still-exhausted target.
        for i in 0..10_001 {
            l.buckets.check(&format!("junk{i}")).unwrap();
        }
        assert!(l.take("junk-new"));
        assert!(!l.take("target"));
        clock.advance(60_000);
        assert!(l.buckets.is_empty());
    }
    #[test]
    fn code_rejection_still_consumes_global_capacity() {
        let clock = Arc::new(steve_runtime::FakeClock::new(0));
        let l = Limiter::with_clock(clock.clone());
        for n in 0..200 {
            assert_eq!(l.take("code"), n < 5);
        }
        assert!(!l.take("fresh"));
        clock.advance(20);
        assert!(l.take("fresh"));
    }

    #[test]
    fn version_behind_compares_semver_and_never_flags_newer_nodes() {
        assert!(is_version_behind(Some("0.4.11"), "0.4.12", false, None));
        assert!(is_version_behind(Some("0.9.9"), "0.10.0", false, None));
        assert!(!is_version_behind(Some("0.4.12"), "0.4.12", false, None));
        assert!(!is_version_behind(Some("0.4.13"), "0.4.12", false, None));
        assert!(!is_version_behind(
            Some("0.4.13"),
            "0.4.12",
            true,
            Some(NodeProtocolOlder::Hub)
        ));
        assert!(is_version_behind(
            None,
            "0.4.12-dev",
            true,
            Some(NodeProtocolOlder::Node)
        ));
        assert!(!is_version_behind(
            None,
            "0.4.12-dev",
            true,
            Some(NodeProtocolOlder::Hub)
        ));
        assert!(!is_version_behind(None, "0.4.12", false, None));
    }
}
