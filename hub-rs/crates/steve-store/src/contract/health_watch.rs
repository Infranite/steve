//! Store queries and transactional reconciliation for B-24 unified health watch.

use std::collections::{BTreeMap, BTreeSet};

use sea_query::{Expr, ExprTrait, JoinType, Order, Query};
use serde_json::{Value, json};
use steve_types::{
    DecisionPrompt, HEALTH_ALERT, HealthAlertDetail, HealthAlertPrompt, HealthFaultClass,
    HealthReclaimOutcome, HealthReclaimReason, HealthReclaimRecord, HealthSeverity,
};

use crate::contract::connection_rows::HealthState;
use crate::contract::decisions::{DecisionChange, DecisionRows, settled_count};
use crate::contract::thread::{
    close_legacy_disk_notices, close_open_notices_by_causal_key, post_notice_with_causal_key,
};
use crate::repo::{DecisionSource, NewDecision};
use crate::{Decision, Read, Result, W};

const DISMISSED_STATE_SCOPE: &str = "*";
const DISMISSED_STATE_KEY: &str = "health_watch.dismissed";
const RECLAIM_LOG_KEY: &str = "health_watch.reclaim_log";
/// Bounded durable audit log size for automatic Steve process-group reclaims.
pub const MAX_RECLAIM_AUDIT_ENTRIES: usize = 100;
const HEALTH_NOTICE_CAUSAL_PREFIX: &str = "health_alert:";
const OUTBOUND_SCAN_FLOOR: u64 = 16;
const BYTES_PER_GIB_F64: f64 = (1024_u64 * 1024 * 1024) as f64;

/// Isolated Steve worktree or scratch directory owned strictly by a closed/archived item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedItemDir {
    pub item_id: String,
    pub dir_path: String,
}

/// Active connection with its latest live (non-history) inbound message timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelInboundRow {
    pub conn_id: String,
    pub account_id: String,
    pub display_name: String,
    pub adapter: String,
    pub status: String,
    pub health: HealthState,
    pub caps: Vec<String>,
    pub disabled_caps: Vec<String>,
    pub enabled_at: i64,
    pub last_inbound_at: Option<i64>,
}

/// Active connection with its trailing consecutive outbound failure streak.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelOutboundRow {
    pub conn_id: String,
    pub display_name: String,
    pub adapter: String,
    pub caps: Vec<String>,
    pub consecutive_failures: u32,
    pub last_failed_at: Option<i64>,
    pub last_error: Option<String>,
}

/// Active connection credential metadata (never contains secret values).
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionCredentialRow {
    pub conn_id: String,
    pub account_id: String,
    pub display_name: String,
    pub adapter: String,
    pub auth: String,
    pub status: String,
    pub credential_item: Option<String>,
    pub last_sync: Option<i64>,
    pub enabled_repo_count: i64,
}

/// Summary of one workspace reconciliation transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HealthReconcileSummary {
    pub opened: Vec<HealthFaultClass>,
    pub updated: u32,
    pub recovered: Vec<HealthFaultClass>,
    pub suppressed: u32,
    pub notices_closed: u64,
}

/// Returns all workspace IDs in deterministic order.
pub fn workspace_ids(r: &mut impl Read) -> Result<Vec<String>> {
    r.all(
        Query::select()
            .column("id")
            .from("workspaces")
            .order_by("id", Order::Asc),
        |row| row.get(0),
    )
}

/// Active non-paused, non-revoked connections in `ws` with their latest live inbound timestamp.
pub fn channel_inbound_watermarks(r: &mut impl Read, ws: &str) -> Result<Vec<ChannelInboundRow>> {
    let raw: Vec<(
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        i64,
    )> = r.all(
        Query::select()
            .columns([
                ("c", "id"),
                ("c", "account_id"),
                ("c", "adapter"),
                ("c", "status"),
                ("c", "health"),
                ("c", "caps"),
                ("c", "disabled_caps"),
            ])
            .expr(Expr::cust(
                "COALESCE(NULLIF(a.display_name, ''), NULLIF(a.handle_display, ''), NULLIF(a.handle, ''), c.adapter)",
            ))
            .expr(Expr::cust("COALESCE(c.enabled_at, c.created)"))
            .from_as("connections", "c")
            .join_as(
                JoinType::LeftJoin,
                "accounts",
                "a",
                Expr::col(("a", "id")).eq(Expr::col(("c", "account_id"))),
            )
            .and_where(Expr::col(("c", "workspace_id")).eq(ws))
            .and_where(Expr::col(("c", "status")).is_not_in(["paused", "revoked"]))
            .order_by(("c", "id"), Order::Asc),
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
                row.get(8)?,
            ))
        },
    )?;

    let mut out = Vec::with_capacity(raw.len());
    for (
        conn_id,
        account_id,
        adapter,
        status,
        health_json,
        caps_json,
        disabled_json,
        name,
        enabled_at,
    ) in raw
    {
        let last_inbound_at = latest_live_inbound_for_connection(r, ws, &conn_id)?;
        out.push(ChannelInboundRow {
            conn_id,
            account_id,
            display_name: name,
            adapter,
            status,
            health: serde_json::from_str(&health_json).unwrap_or_default(),
            caps: serde_json::from_str(&caps_json).unwrap_or_default(),
            disabled_caps: serde_json::from_str(&disabled_json).unwrap_or_default(),
            enabled_at,
            last_inbound_at,
        });
    }
    Ok(out)
}

fn latest_live_inbound_for_connection(
    r: &mut impl Read,
    ws: &str,
    conn_id: &str,
) -> Result<Option<i64>> {
    // 1. Explicit per-connection delivery attribution in chan_message_seen.
    let via_seen: Option<i64> = r
        .one(
            Query::select()
                .expr(Expr::col(("m", "created")).max())
                .from_as("chan_messages", "m")
                .join_as(
                    JoinType::InnerJoin,
                    "chan_message_seen",
                    "cms",
                    Expr::col(("cms", "message_id")).eq(Expr::col(("m", "id"))),
                )
                .and_where(Expr::col(("m", "workspace_id")).eq(ws))
                .and_where(Expr::col(("m", "direction")).eq("in"))
                .and_where(Expr::col(("m", "history")).is_null())
                .and_where(Expr::col(("cms", "connection_id")).eq(conn_id)),
            |row| row.get(0),
        )?
        .flatten();

    // 2. Fallback attribution when provider has no remote message ID.
    let via_fallback: Option<i64> = r
        .one(
            Query::select()
                .expr(Expr::col("created").max())
                .from("chan_messages")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("direction").eq("in"))
                .and_where(Expr::col("history").is_null())
                .and_where(Expr::col("fallback_from").eq(conn_id)),
            |row| row.get(0),
        )?
        .flatten();

    // 3. Space-identity seen_by bitmask (or space-wide seen_by = 0 on spaces belonging to conn).
    let via_space_identity: Option<i64> = r
        .one(
            Query::select()
                .expr(Expr::col(("m", "created")).max())
                .from_as("chan_messages", "m")
                .join_as(
                    JoinType::InnerJoin,
                    "space_identities",
                    "si",
                    Expr::col(("si", "space_id")).eq(Expr::col(("m", "space_id"))),
                )
                .and_where(Expr::col(("m", "workspace_id")).eq(ws))
                .and_where(Expr::col(("m", "direction")).eq("in"))
                .and_where(Expr::col(("m", "history")).is_null())
                .and_where(Expr::col(("si", "connection_id")).eq(conn_id))
                .and_where(
                    Expr::col(("m", "seen_by"))
                        .eq(0_i64)
                        .or(Expr::cust_with_exprs(
                            "si.ordinal IS NOT NULL AND ((? >> ?) & 1) = 1",
                            [Expr::col(("m", "seen_by")), Expr::col(("si", "ordinal"))],
                        )),
                ),
            |row| row.get(0),
        )?
        .flatten();

    // 4. Single-connection spaces with space-wide seen_by = 0 and no space_identities entry.
    let via_space_default: Option<i64> = r
        .one(
            Query::select()
                .expr(Expr::col(("m", "created")).max())
                .from_as("chan_messages", "m")
                .join_as(
                    JoinType::InnerJoin,
                    "spaces",
                    "s",
                    Expr::col(("s", "id")).eq(Expr::col(("m", "space_id"))),
                )
                .and_where(Expr::col(("m", "workspace_id")).eq(ws))
                .and_where(Expr::col(("m", "direction")).eq("in"))
                .and_where(Expr::col(("m", "history")).is_null())
                .and_where(Expr::col(("m", "seen_by")).eq(0_i64))
                .and_where(Expr::col(("s", "connection_id")).eq(conn_id)),
            |row| row.get(0),
        )?
        .flatten();

    Ok([
        via_seen,
        via_fallback,
        via_space_identity,
        via_space_default,
    ]
    .into_iter()
    .flatten()
    .max())
}

/// Counts trailing consecutive outbound failures (`failed` / `unknown`) per active connection
/// prior to the most recent `sent` message.
pub fn channel_outbound_streaks(
    r: &mut impl Read,
    ws: &str,
    max_scan: u64,
) -> Result<Vec<ChannelOutboundRow>> {
    let limit = std::cmp::max(max_scan, OUTBOUND_SCAN_FLOOR);
    let conns: Vec<(String, String, String, String)> = r.all(
        Query::select()
            .columns([("c", "id"), ("c", "adapter"), ("c", "caps")])
            .expr(Expr::cust(
                "COALESCE(NULLIF(a.display_name, ''), NULLIF(a.handle_display, ''), NULLIF(a.handle, ''), c.adapter)",
            ))
            .from_as("connections", "c")
            .join_as(
                JoinType::LeftJoin,
                "accounts",
                "a",
                Expr::col(("a", "id")).eq(Expr::col(("c", "account_id"))),
            )
            .and_where(Expr::col(("c", "workspace_id")).eq(ws))
            .and_where(Expr::col(("c", "status")).is_not_in(["paused", "revoked"]))
            .order_by(("c", "id"), Order::Asc),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;

    let mut out = Vec::with_capacity(conns.len());
    for (conn_id, adapter, caps_json, display_name) in conns {
        let rows: Vec<(String, i64, Option<String>)> = r.all(
            Query::select()
                .column(("m", "status"))
                .expr(Expr::cust("COALESCE(m.sent, m.created)"))
                .expr(Expr::cust("COALESCE(od.last_error, cs.last_error)"))
                .from_as("chan_messages", "m")
                .join_as(
                    JoinType::InnerJoin,
                    "spaces",
                    "s",
                    Expr::col(("s", "id")).eq(Expr::col(("m", "space_id"))),
                )
                .join_as(
                    JoinType::LeftJoin,
                    "output_deliveries",
                    "od",
                    Expr::col(("od", "message_id")).eq(Expr::col(("m", "id"))),
                )
                .join_as(
                    JoinType::LeftJoin,
                    "chan_send_state",
                    "cs",
                    Expr::col(("cs", "message_id")).eq(Expr::col(("m", "id"))),
                )
                .and_where(Expr::col(("m", "workspace_id")).eq(ws))
                .and_where(Expr::col(("m", "direction")).eq("out"))
                .and_where(Expr::col(("m", "status")).is_in(["sent", "failed", "unknown"]))
                .and_where(
                    Expr::col(("m", "sent_via"))
                        .eq(conn_id.as_str())
                        .or(Expr::col(("od", "connection_id")).eq(conn_id.as_str()))
                        .or(Expr::col(("m", "sent_via"))
                            .is_null()
                            .and(Expr::col(("od", "connection_id")).is_null())
                            .and(Expr::col(("s", "connection_id")).eq(conn_id.as_str()))),
                )
                .order_by_expr(Expr::cust("COALESCE(m.sent, m.created)"), Order::Desc)
                .order_by(("m", "created"), Order::Desc)
                .limit(limit),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;

        let mut streak: u32 = 0;
        let mut last_failed_at: Option<i64> = None;
        let mut last_error: Option<String> = None;
        for (status, ts, err) in rows {
            if status == "sent" {
                break;
            }
            streak = streak.saturating_add(1);
            if last_failed_at.is_none() {
                last_failed_at = Some(ts);
            }
            if last_error.is_none()
                && let Some(e) = err.filter(|s| !s.trim().is_empty())
            {
                last_error = Some(e);
            }
        }
        out.push(ChannelOutboundRow {
            conn_id,
            display_name,
            adapter,
            caps: serde_json::from_str(&caps_json).unwrap_or_default(),
            consecutive_failures: streak,
            last_failed_at,
            last_error,
        });
    }
    Ok(out)
}

/// Active non-paused, non-revoked connections in `ws` with credential pointer and GitHub repo count.
pub fn connection_credential_rows(
    r: &mut impl Read,
    ws: &str,
) -> Result<Vec<ConnectionCredentialRow>> {
    r.all(
        Query::select()
            .columns([
                ("c", "id"),
                ("c", "account_id"),
                ("c", "adapter"),
                ("c", "auth"),
                ("c", "status"),
                ("c", "credential_item"),
                ("c", "last_sync"),
            ])
            .expr(Expr::cust(
                "COALESCE(NULLIF(a.display_name, ''), NULLIF(a.handle_display, ''), NULLIF(a.handle, ''), c.adapter)",
            ))
            .expr(Expr::cust(
                "(SELECT COUNT(*) FROM gh_repos gr WHERE gr.workspace_id = c.workspace_id AND gr.connection_id = c.id AND gr.enabled = 1)",
            ))
            .from_as("connections", "c")
            .join_as(
                JoinType::LeftJoin,
                "accounts",
                "a",
                Expr::col(("a", "id")).eq(Expr::col(("c", "account_id"))),
            )
            .and_where(Expr::col(("c", "workspace_id")).eq(ws))
            .and_where(Expr::col(("c", "status")).is_not_in(["paused", "revoked"]))
            .order_by(("c", "id"), Order::Asc),
        |row| {
            Ok(ConnectionCredentialRow {
                conn_id: row.get(0)?,
                account_id: row.get(1)?,
                adapter: row.get(2)?,
                auth: row.get(3)?,
                status: row.get(4)?,
                credential_item: row.get(5)?,
                last_sync: row.get(6)?,
                display_name: row.get(7)?,
                enabled_repo_count: row.get(8)?,
            })
        },
    )
}

/// Lists all open `health_alert` decisions in a workspace, oldest first.
pub fn open_health_alerts(r: &mut impl Read, ws: &str) -> Result<Vec<Decision>> {
    let ids: Vec<String> = r.all(
        Query::select()
            .column("id")
            .from("decisions")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("subject_type").eq(HEALTH_ALERT))
            .and_where(Expr::col("status").eq("open"))
            .order_by("created", Order::Asc),
        |row| row.get(0),
    )?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(d) = DecisionRows(r).get(&id)? {
            out.push(d);
        }
    }
    Ok(out)
}

/// Deterministically checks whether an open Hub `health_alert` card in `ws` already covers
/// `key_or_class` (exact decision ID, exact `fault_key`, or matching `HealthFaultClass` code).
pub fn find_open_health_alert_matching(
    r: &mut impl Read,
    ws: &str,
    key_or_class: &str,
) -> Result<Option<Decision>> {
    let needle = key_or_class.trim();
    if needle.is_empty() {
        return Ok(None);
    }
    let open = open_health_alerts(r, ws)?;
    if let Some(exact) = open
        .iter()
        .find(|d| d.id == needle || d.subject_id == needle)
    {
        return Ok(Some(exact.clone()));
    }
    let Some(target_class) = HealthFaultClass::from_code_or_key(needle) else {
        return Ok(None);
    };
    Ok(open.into_iter().find(|d| {
        if let Some(DecisionPrompt::HealthAlert(p)) = d.question_template.as_ref() {
            return p.class == target_class;
        }
        HealthFaultClass::from_code_or_key(&d.subject_id) == Some(target_class)
    }))
}

/// Loads persisted dismiss suppression fingerprints (`(ws, fault_key) -> fingerprint`).
pub fn load_dismissed_state(r: &mut impl Read) -> Result<BTreeMap<String, String>> {
    let raw: Option<String> = r.one(
        Query::select()
            .column("value")
            .from("settings")
            .and_where(Expr::col("workspace_id").eq(DISMISSED_STATE_SCOPE))
            .and_where(Expr::col("key").eq(DISMISSED_STATE_KEY)),
        |row| row.get(0),
    )?;
    Ok(raw
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

/// Persists dismiss suppression fingerprints (only call when the map actually changed).
pub fn save_dismissed_state(
    w: &mut W<'_>,
    dismissed: &BTreeMap<String, String>,
    at: i64,
) -> Result<()> {
    let encoded = serde_json::to_string(dismissed)?;
    let updated = w.exec(
        Query::update()
            .table("settings")
            .value("value", encoded.as_str())
            .value("updated", at)
            .and_where(Expr::col("workspace_id").eq(DISMISSED_STATE_SCOPE))
            .and_where(Expr::col("key").eq(DISMISSED_STATE_KEY)),
    )?;
    if updated == 0 {
        w.exec(
            Query::insert()
                .into_table("settings")
                .columns(["workspace_id", "key", "value", "updated"])
                .values_panic([
                    DISMISSED_STATE_SCOPE.into(),
                    DISMISSED_STATE_KEY.into(),
                    encoded.into(),
                    at.into(),
                ]),
        )?;
    }
    Ok(())
}

/// Key in the installation-wide dismissed map for `(ws, fault_key)`.
pub fn dismiss_entry_key(ws: &str, fault_key: &str) -> String {
    format!("{ws}::{fault_key}")
}

/// Records an explicit owner dismissal for a `health_alert` fault so the next sweep does not
/// re-open an identical card until the fault worsens or recovers & recurs.
pub fn record_dismissed_fault(
    w: &mut W<'_>,
    ws: &str,
    fault_key: &str,
    fingerprint: &str,
    at: i64,
) -> Result<()> {
    let mut map = load_dismissed_state(w)?;
    map.insert(dismiss_entry_key(ws, fault_key), fingerprint.to_owned());
    save_dismissed_state(w, &map, at)?;
    let causal_key = health_notice_causal_key(fault_key);
    close_open_notices_by_causal_key(w, ws, &causal_key, "dismissed", at)?;
    Ok(())
}

/// Reconciles active faults for one workspace against open `health_alert` decisions and
/// synced `thread_notices` inside a single atomic write transaction.
///
/// Only classes present in `evaluated_classes` are eligible for auto-recovery so skipped
/// periodic scanners (e.g. orphan scan every 5th sweep) never prematurely close live cards.
pub fn reconcile_workspace_alerts(
    w: &mut W<'_>,
    ws: &str,
    evaluated_classes: &[HealthFaultClass],
    active: &[HealthAlertPrompt],
    dismissed: &mut BTreeMap<String, String>,
    at: i64,
) -> Result<HealthReconcileSummary> {
    let evaluated: BTreeSet<HealthFaultClass> = evaluated_classes.iter().copied().collect();
    let active_keys: BTreeSet<&str> = active.iter().map(|f| f.fault_key.as_str()).collect();
    let open = open_health_alerts(w, ws)?;
    let mut open_by_key: BTreeMap<String, Decision> = open
        .into_iter()
        .map(|d| (d.subject_id.clone(), d))
        .collect();

    let mut summary = HealthReconcileSummary::default();

    // 1. Open or update active faults.
    for fault in active {
        let prompt = DecisionPrompt::HealthAlert(Box::new(fault.clone()));
        let options = fault.options();
        let fp = fault.fingerprint();
        let entry_key = dismiss_entry_key(ws, &fault.fault_key);

        if let Some(existing) = open_by_key.remove(&fault.fault_key) {
            if existing.question_template.as_ref() != Some(&prompt) || existing.options != options {
                DecisionRows(w).update_template(&existing.id, &prompt, &options)?;
                summary.updated += 1;
            }
            continue;
        }

        if dismissed.get(&entry_key).map(String::as_str) == Some(fp.as_str()) {
            summary.suppressed += 1;
            continue;
        }
        dismissed.remove(&entry_key);

        let epoch = settled_count(w, ws, HEALTH_ALERT, &fault.fault_key, "fail")?;
        let (_, inserted) = DecisionRows(w).open_in(&NewDecision {
            workspace_id: ws.into(),
            kind: "fail".into(),
            subject_type: HEALTH_ALERT.into(),
            subject_id: fault.fault_key.clone(),
            item_id: None,
            session_id: None,
            question: String::new(),
            question_template: Some(prompt),
            draft: None,
            options: Some(options),
            requested_by: "steve".into(),
            source: Some(DecisionSource::Revision {
                revision: format!("health_alert:{ws}:{}:{epoch}", fault.fault_key),
            }),
            wait: None,
        })?;
        if inserted {
            summary.opened.push(fault.class);
            post_synced_notice(w, ws, fault, at)?;
        }
    }

    // 2. Auto-recover open cards whose class was evaluated and are no longer active.
    for (fault_key, open_card) in open_by_key {
        let class = alert_class_of(&open_card);
        if !class.is_some_and(|c| evaluated.contains(&c)) {
            continue;
        }
        let closed = DecisionRows(w).apply(
            &open_card,
            DecisionChange::Supersede,
            &json!({ "reason": "recovered" }),
            None,
        )?;
        let causal_key = health_notice_causal_key(&fault_key);
        summary.notices_closed +=
            close_open_notices_by_causal_key(w, ws, &causal_key, "recovered", at)?;
        if closed && let Some(c) = class {
            summary.recovered.push(c);
        }
    }

    // 3. Clear dismissed entries for recovered faults in evaluated classes so a future
    // recurrence opens a fresh card.
    let ws_prefix = format!("{ws}::");
    let to_clear: Vec<String> = dismissed
        .keys()
        .filter(|k| {
            let Some(fk) = k.strip_prefix(&ws_prefix) else {
                return false;
            };
            !active_keys.contains(fk)
                && HealthFaultClass::from_code_or_key(fk).is_some_and(|c| evaluated.contains(&c))
        })
        .cloned()
        .collect();
    for k in to_clear {
        dismissed.remove(&k);
    }

    // 4. When disk was evaluated and no disk faults remain, close any pre-B-24 legacy disk notices.
    if evaluated.contains(&HealthFaultClass::DiskLow)
        && !active.iter().any(|f| f.class == HealthFaultClass::DiskLow)
    {
        summary.notices_closed += close_legacy_disk_notices(w, ws, at)?;
    }

    Ok(summary)
}

pub fn health_notice_causal_key(fault_key: &str) -> String {
    format!("{HEALTH_NOTICE_CAUSAL_PREFIX}{fault_key}")
}

fn alert_class_of(d: &Decision) -> Option<HealthFaultClass> {
    if let Some(DecisionPrompt::HealthAlert(p)) = d.question_template.as_ref() {
        return Some(p.class);
    }
    HealthFaultClass::from_code_or_key(&d.subject_id)
}

fn notice_kind_for(class: HealthFaultClass) -> &'static str {
    match class {
        HealthFaultClass::ChannelInbound | HealthFaultClass::ChannelOutbound => "channel",
        HealthFaultClass::DiskLow => "disk",
        HealthFaultClass::NodeHealth
        | HealthFaultClass::OrphanResources
        | HealthFaultClass::PluginCredential => "system",
    }
}

fn notice_code_and_params(fault: &HealthAlertPrompt) -> (&'static str, Value) {
    match &fault.detail {
        HealthAlertDetail::ChannelInboundSilent {
            name,
            silent_hours,
            threshold_hours,
            ..
        } => (
            "hub.health.channel_inbound_silent",
            json!({
                "name": name,
                "hours": silent_hours,
                "threshold": threshold_hours,
            }),
        ),
        HealthAlertDetail::ChannelDisconnected { name, status, .. } => (
            "hub.health.channel_disconnected",
            json!({ "name": name, "status": status }),
        ),
        HealthAlertDetail::ChannelOutboundFailures {
            name,
            consecutive_failures,
            ..
        } => (
            "hub.health.channel_outbound_failures",
            json!({ "name": name, "count": consecutive_failures }),
        ),
        HealthAlertDetail::DiskLow {
            node_name,
            mount_display,
            free_bytes,
            below_floor,
            ..
        } => (
            if *below_floor {
                "hub.health.disk_floor"
            } else {
                "hub.health.disk_low"
            },
            json!({
                "node": node_name,
                "volume": mount_display,
                "free_gb": format!("{:.1}", *free_bytes as f64 / BYTES_PER_GIB_F64),
            }),
        ),
        HealthAlertDetail::NodeOutdated {
            node_name,
            node_version,
            hub_version,
            ..
        } => (
            "hub.health.node_outdated",
            json!({
                "node": node_name,
                "node_version": node_version,
                "hub_version": hub_version,
            }),
        ),
        HealthAlertDetail::NodeOffline {
            node_name,
            offline_mins,
            ..
        } => (
            "hub.health.node_offline",
            json!({ "node": node_name, "minutes": offline_mins }),
        ),
        HealthAlertDetail::OrphanResources {
            process_count,
            launch_agent_count,
            ..
        } => (
            "hub.health.orphan_resources",
            json!({
                "processes": process_count,
                "agents": launch_agent_count,
            }),
        ),
        HealthAlertDetail::PluginCredential { name, .. } => {
            ("hub.health.plugin_credential", json!({ "name": name }))
        }
    }
}

fn post_synced_notice(w: &mut W<'_>, ws: &str, fault: &HealthAlertPrompt, at: i64) -> Result<()> {
    let causal_key = health_notice_causal_key(&fault.fault_key);
    let kind = notice_kind_for(fault.class);
    let level = match fault.severity {
        HealthSeverity::Critical => "warn",
        HealthSeverity::Warning => "info",
    };
    let (code, params) = notice_code_and_params(fault);
    post_notice_with_causal_key(
        w,
        ws,
        kind,
        level,
        code,
        Some(code),
        Some(&params),
        None,
        Some(&causal_key),
        false,
        at,
    )?;
    Ok(())
}

/// Returns isolated worktree/scratch directories strictly owned by closed/archived items
/// and NOT referenced by any active item or non-ended session.
pub fn closed_item_isolated_dirs(
    r: &mut impl Read,
    worktrees_root: &str,
    scratch_root: &str,
) -> Result<Vec<ClosedItemDir>> {
    let wt_root = worktrees_root.trim_end_matches('/');
    let sc_root = scratch_root.trim_end_matches('/');
    if wt_root.is_empty() && sc_root.is_empty() {
        return Ok(Vec::new());
    }

    let mut active_cwds: BTreeSet<String> = BTreeSet::new();
    let active_item_cwds: Vec<String> = r.all(
        Query::select()
            .distinct()
            .column("cwd")
            .from("items")
            .and_where(Expr::col("phase").ne("closed"))
            .and_where(Expr::col("archived").eq(0_i64))
            .and_where(Expr::col("cwd").is_not_null())
            .and_where(Expr::col("cwd").ne("")),
        |row| row.get(0),
    )?;
    active_cwds.extend(
        active_item_cwds
            .into_iter()
            .map(|c| c.trim_end_matches('/').to_owned()),
    );

    let active_session_cwds: Vec<String> = r.all(
        Query::select()
            .distinct()
            .column("cwd")
            .from("sessions")
            .and_where(Expr::col("status").ne("ended"))
            .and_where(Expr::col("cwd").is_not_null())
            .and_where(Expr::col("cwd").ne("")),
        |row| row.get(0),
    )?;
    active_cwds.extend(
        active_session_cwds
            .into_iter()
            .map(|c| c.trim_end_matches('/').to_owned()),
    );

    let mut by_dir: BTreeMap<String, String> = BTreeMap::new();
    let closed_items: Vec<(String, String)> = r.all(
        Query::select()
            .columns(["id", "cwd"])
            .from("items")
            .and_where(
                Expr::col("phase")
                    .eq("closed")
                    .or(Expr::col("archived").eq(1_i64)),
            )
            .and_where(Expr::col("cwd").is_not_null())
            .and_where(Expr::col("cwd").ne("")),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let closed_sessions: Vec<(String, String)> = r.all(
        Query::select()
            .columns([("i", "id"), ("s", "cwd")])
            .from_as("sessions", "s")
            .join_as(
                JoinType::InnerJoin,
                "items",
                "i",
                Expr::col(("i", "id")).eq(Expr::col(("s", "item_id"))),
            )
            .and_where(
                Expr::col(("i", "phase"))
                    .eq("closed")
                    .or(Expr::col(("i", "archived")).eq(1_i64)),
            )
            .and_where(Expr::col(("s", "status")).eq("ended"))
            .and_where(Expr::col(("s", "cwd")).is_not_null())
            .and_where(Expr::col(("s", "cwd")).ne("")),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;

    for (item_id, raw_cwd) in closed_items.into_iter().chain(closed_sessions) {
        let dir = raw_cwd.trim_end_matches('/');
        if dir.is_empty()
            || active_cwds.contains(dir)
            || !is_proper_isolated_descendant(dir, wt_root, sc_root)
        {
            continue;
        }
        by_dir.entry(dir.to_owned()).or_insert(item_id);
    }

    Ok(by_dir
        .into_iter()
        .map(|(dir_path, item_id)| ClosedItemDir { item_id, dir_path })
        .collect())
}

fn is_proper_isolated_descendant(path: &str, worktrees_root: &str, scratch_root: &str) -> bool {
    if path.split('/').any(|seg| seg == "..") {
        return false;
    }
    for root in [worktrees_root, scratch_root] {
        if root.is_empty() {
            continue;
        }
        if let Some(rest) = path.strip_prefix(root)
            && let Some(rel) = rest.strip_prefix('/')
            && !rel.is_empty()
        {
            return true;
        }
    }
    false
}

/// Loads the persisted bounded audit log of automatic Steve process-group reclaims (newest first).
pub fn load_reclaim_log(r: &mut impl Read) -> Result<Vec<HealthReclaimRecord>> {
    let raw: Option<String> = r.one(
        Query::select()
            .column("value")
            .from("settings")
            .and_where(Expr::col("workspace_id").eq(DISMISSED_STATE_SCOPE))
            .and_where(Expr::col("key").eq(RECLAIM_LOG_KEY)),
        |row| row.get(0),
    )?;
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_str(&raw).unwrap_or_default())
}

fn save_reclaim_log(w: &mut W<'_>, records: &[HealthReclaimRecord], now: i64) -> Result<()> {
    let payload = serde_json::to_string(records).unwrap_or_else(|_| "[]".to_owned());
    let mut insert = Query::insert();
    insert
        .into_table("settings")
        .columns(["workspace_id", "key", "value", "updated"])
        .values_panic([
            DISMISSED_STATE_SCOPE.into(),
            RECLAIM_LOG_KEY.into(),
            payload.clone().into(),
            now.into(),
        ])
        .on_conflict(
            sea_query::OnConflict::columns(["workspace_id", "key"])
                .update_columns(["value", "updated"])
                .to_owned(),
        );
    w.exec(&insert)?;
    Ok(())
}

fn reclaim_notice_code_and_params(rec: &HealthReclaimRecord) -> (&'static str, Value) {
    let pgid = rec
        .pgid
        .map(|g| g.to_string())
        .or_else(|| rec.pid.map(|p| p.to_string()))
        .unwrap_or_default();
    if rec.outcome == HealthReclaimOutcome::Failed {
        return (
            "hub.health.reclaim_failed",
            json!({
                "actor": rec.actor,
                "target": rec.target,
                "pgid": pgid,
                "error": rec.error.as_deref().unwrap_or(""),
            }),
        );
    }
    match rec.reason {
        HealthReclaimReason::ClosedItemProcess => (
            "hub.health.reclaimed_closed_item",
            json!({
                "actor": rec.actor,
                "target": rec.target,
                "pgid": pgid,
                "item_id": rec.item_id.as_deref().unwrap_or(""),
            }),
        ),
        HealthReclaimReason::RehearsalProcess => (
            "hub.health.reclaimed_rehearsal_process",
            json!({
                "actor": rec.actor,
                "target": rec.target,
                "pgid": pgid,
            }),
        ),
        HealthReclaimReason::RehearsalLaunchAgent => (
            "hub.health.reclaimed_rehearsal_agent",
            json!({
                "actor": rec.actor,
                "target": rec.target,
            }),
        ),
        HealthReclaimReason::OrphanedSteveProcess | HealthReclaimReason::ForeignProcess => (
            "hub.health.reclaimed_orphan_process",
            json!({
                "actor": rec.actor,
                "target": rec.target,
                "pgid": pgid,
            }),
        ),
    }
}

/// Persists automatic reclaim audit records and posts durable UI notices (never auto-closed)
/// recording who reclaimed what and why.
pub fn record_reclaim_events(
    w: &mut W<'_>,
    ws: &str,
    new_records: &[HealthReclaimRecord],
    now: i64,
) -> Result<Vec<HealthReclaimRecord>> {
    if new_records.is_empty() {
        return load_reclaim_log(w);
    }
    let mut existing = load_reclaim_log(w)?;
    let mut merged =
        Vec::with_capacity((new_records.len() + existing.len()).min(MAX_RECLAIM_AUDIT_ENTRIES));
    for rec in new_records {
        merged.push(rec.clone());
        let (code, params) = reclaim_notice_code_and_params(rec);
        let level = match rec.outcome {
            HealthReclaimOutcome::Reclaimed => "info",
            HealthReclaimOutcome::Failed => "warn",
        };
        post_notice_with_causal_key(
            w,
            ws,
            "health_reclaim",
            level,
            code,
            Some(code),
            Some(&params),
            rec.item_id.as_deref(),
            None,
            false,
            now,
        )?;
    }
    for old in existing.drain(..) {
        if merged.len() >= MAX_RECLAIM_AUDIT_ENTRIES {
            break;
        }
        merged.push(old);
    }
    save_reclaim_log(w, &merged, now)?;
    Ok(merged)
}
