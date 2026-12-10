//! Cleaning up what an identity brought in (the 接入 page's “清理记录”): the spaces seen only
//! through one connection (or through a disconnected one, by the account it was on), their
//! messages, and the contacts `identify` made for their members — without breaking anything that
//! points at them.
//!
//! | route | |
//! | --- | --- |
//! | `POST /channels/cleanup/preview` | `{connection_id? \| account_id?, level: "text"\|"all", space_ids?: string[]}` → [`Summary`] (pure read) |
//! | `POST /channels/cleanup` | the same plus `confirm: true` → [`Summary`] with `backup` (DB backup first, one transaction, audit `channel.cleanup`) |
//! | `GET /channels/cleanup/leftovers` | `[{account_id, name, system_id, spaces, messages}]`: disconnected identities that still have spaces |
//!
//! Levels:
//! - `text` (删除消息正文): message text → NULL, attachments → `[]`, `purged = now`; the raw
//!   payload of their `ext_events` → NULL; output-intent content → `{}` (fingerprints and
//!   receipts stay). Rows, summaries and links stay, so items and decisions keep working.
//! - `all` (删除这个接入带来的群、消息和自动识别出的联系人): the spaces and everything that only
//!   exists for them (members, settings, bindings, messages, reply basis, route logs, signals), and
//!   the contacts `identify` created for their people that nobody confirmed, edited or used.
//!
//! Kept, always, with the reason in `kept`: a message an item, decision, thread, memory or link
//! refers to (its text too), except standalone channel decisions removed together in `all`; a space with such a message, or one a memory, knowledge doc, team,
//! 负责人, link or an item's decision refers to (in whole-connection/account mode, its other
//! messages lose their text; when `space_ids` targets specific spaces, kept spaces preserve their
//! messages intact); a contact you
//! confirmed or edited, “我”, one with accounts from elsewhere, seen in other spaces or mail, or
//! referenced by items, memories, knowledge, 负责人, teams, merges or merge proposals.
//!
//! “Only seen through this identity” (one space per chat, seen by one or more identities:
//! `space_identities`, migration 019): a space another live identity still sees is left alone, and
//! deleting one removes its identities, attention and voice (`space_prefs`) with it.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use steve_modules::{ApiError, ApiResult, Body, Caller, Modules};
use steve_store::base::Viewer;
use steve_store::channel_spaces::cleanup as repo;
pub use steve_store::channel_spaces::cleanup::selection::Leftover;
use steve_store::channel_spaces::cleanup::selection::{
    self, Keep, SpaceRejection, SpaceRejectionReason,
};
use steve_store::{Accounts, Read, W};
use steve_types::backup::SnapshotId;

use crate::{ChannelResult, Channels};

/// Upper bound on explicit `space_ids` accepted in a single targeted cleanup request so callers
/// cannot submit unbounded JSON arrays while covering large workspace connections.
pub const MAX_CLEANUP_SPACE_IDS: usize = 1_000;
/// Maximum number of rejected space IDs formatted inline in one validation error response.
const MAX_REPORTED_REJECTED_SPACES: usize = 20;

/// The host must finish a durable backup before cleanup is allowed to mutate data.
/// The returned snapshot ID is opaque to channels and is echoed in the response/audit.
pub trait PreDestructiveBackup: Send + Sync {
    fn backup(&self) -> ChannelResult<SnapshotId>;
}

/// What to clean.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(default)]
    pub connection_id: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    pub level: Level,
    #[serde(default)]
    pub confirm: bool,
    #[serde(default)]
    pub decision_ids: Vec<String>,
    /// When present, restricts cleanup strictly to these target-owned exclusive spaces (never empty).
    #[serde(default)]
    pub space_ids: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// 删除消息正文.
    Text,
    /// 删除这个接入带来的群、消息和自动识别出的联系人.
    All,
}

fn level_label(level: Level) -> &'static str {
    match level {
        Level::Text => "text",
        Level::All => "all",
    }
}

/// One thing that stays, and why (Chinese).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Kept {
    /// `space` | `message` | `contact`.
    pub kind: &'static str,
    pub id: String,
    pub name: String,
    pub reason: String,
}

/// What a cleanup removes (preview) or removed.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub level: Level,
    /// The identity's name (account display name or handle).
    pub name: String,
    /// `all`: spaces deleted; `text`: spaces whose messages lose their text.
    pub spaces: usize,
    /// `all`: messages deleted; `text`: messages whose text is removed.
    pub messages: usize,
    /// `all`: messages of kept spaces whose text is removed (0 for `text`).
    pub messages_purged: usize,
    /// Contacts deleted (`all` only).
    pub contacts: usize,
    /// Accounts deleted with them (`all` only).
    pub accounts: usize,
    /// Standalone decisions removed together with their channel records (`all` only).
    pub decisions: usize,
    /// Echo these IDs on execution; a changed set requires a fresh preview.
    pub decision_ids: Vec<String>,
    /// At most 200 of the kept things; `kept_count` is all of them.
    pub kept: Vec<Kept>,
    pub kept_count: usize,
    /// The snapshot taken before a real cleanup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<SnapshotId>,
}

/// The routes, relative to `/api`, behind the `Caller` layer.
pub fn routes(ch: Channels) -> Router<Modules> {
    Router::new()
        .route("/channels/cleanup/preview", post(preview_route))
        .route("/channels/cleanup", post(run_route))
        .route("/channels/cleanup/leftovers", get(leftovers_route))
        .layer(Extension(ch))
}

async fn preview_route(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Body(r): Body<Request>,
) -> ApiResult<Json<Summary>> {
    let level = r.level;
    let started = Instant::now();
    let res = ch
        .blocking(move |ch| {
            let v = ch.modules().viewer(&who)?;
            let t = target(ch, &who, &r)?;
            let summary = ch
                .store()
                .read(|rdb| plan(rdb, &v, &t, level))?
                .summary(level, &t.name);
            Ok((
                summary,
                t.space_ids.is_some(),
                t.space_ids.as_ref().map_or(0, Vec::len),
            ))
        })
        .await;
    let outcome = if res.is_ok() { "ok" } else { "error" };
    metrics::histogram!(
        "steve_channel_cleanup_preview_seconds",
        "level" => level_label(level),
        "outcome" => outcome
    )
    .record(started.elapsed().as_secs_f64());
    metrics::counter!(
        "steve_channel_cleanup_preview_total",
        "level" => level_label(level),
        "outcome" => outcome
    )
    .increment(1);
    let (summary, targeted, requested_spaces) = res?;
    tracing::debug!(
        level = level_label(level),
        targeted,
        requested_spaces,
        spaces = summary.spaces,
        messages = summary.messages,
        contacts = summary.contacts,
        kept = summary.kept_count,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "channels: cleanup preview computed"
    );
    Ok(Json(summary))
}

async fn run_route(
    Extension(ch): Extension<Channels>,
    backup: Option<Extension<Arc<dyn PreDestructiveBackup>>>,
    who: Caller,
    Body(r): Body<Request>,
) -> ApiResult<Json<Summary>> {
    if !r.confirm {
        return Err(ApiError::rule(steve_i18n::t!(
            "channels.error.cleanup_confirm"
        )));
    }
    let backup = backup.map(|Extension(port)| port);
    let level = r.level;
    let decision_ids = r.decision_ids.clone();
    let ch2 = ch.clone();
    let (v, t) = ch
        .blocking(move |ch| {
            let v = ch.modules().viewer(&who)?;
            let t = target(ch, &who, &r)?;
            Ok((v, t))
        })
        .await?;
    Ok(Json(run(&ch2, &v, &t, level, decision_ids, backup).await?))
}

async fn leftovers_route(
    Extension(ch): Extension<Channels>,
    who: Caller,
) -> ApiResult<Json<Vec<Leftover>>> {
    Ok(Json(
        ch.blocking(move |ch| {
            let v = ch.modules().viewer(&who)?;
            ch.store().read(|r| leftovers(r, &v))
        })
        .await?,
    ))
}

// ---------------------------------------------------------------- target

/// Whose spaces: a live connection, or the account a disconnected one was on.
#[derive(Debug, Clone)]
pub struct Target {
    pub connection_id: Option<String>,
    pub account_id: String,
    pub name: String,
    pub space_ids: Option<Vec<String>>,
}

fn normalize_space_ids(raw: Option<&[String]>) -> ApiResult<Option<Vec<String>>> {
    let Some(ids) = raw else {
        return Ok(None);
    };
    if ids.is_empty() {
        return Err(ApiError::rule(steve_i18n::t!(
            "channels.error.cleanup_space_ids_empty"
        )));
    }
    if ids.len() > MAX_CLEANUP_SPACE_IDS {
        return Err(ApiError::invalid("space_ids"));
    }
    let mut seen = HashSet::with_capacity(ids.len());
    let mut deduped = Vec::with_capacity(ids.len());
    for id in ids {
        if id.trim().is_empty() {
            return Err(ApiError::invalid("space_ids"));
        }
        if seen.insert(id.as_str()) {
            deduped.push(id.clone());
        }
    }
    Ok(Some(deduped))
}

fn target(ch: &Channels, who: &Caller, r: &Request) -> ApiResult<Target> {
    let ws = who.ws.clone();
    let space_ids = normalize_space_ids(r.space_ids.as_deref())?;
    match (r.connection_id.as_deref(), r.account_id.as_deref()) {
        (Some(con), _) if !con.is_empty() => {
            let c = ch
                .connections()
                .get(who, con)
                .map_err(|_| ApiError::not_found("连接"))?;
            let name = ch.store().read(|db| account_name(db, &ws, &c.account_id))?;
            Ok(Target {
                connection_id: Some(c.id),
                account_id: c.account_id,
                name: name.unwrap_or_default(),
                space_ids,
            })
        }
        (_, Some(acc)) if !acc.is_empty() => {
            let name = ch
                .store()
                .read(|db| account_name(db, &ws, acc))?
                .ok_or_else(|| ApiError::not_found("账号"))?;
            Ok(Target {
                connection_id: None,
                account_id: acc.to_string(),
                name,
                space_ids,
            })
        }
        _ => Err(ApiError::invalid("connection_id")),
    }
}

fn account_name(r: &mut impl Read, ws: &str, id: &str) -> ChannelResult<Option<String>> {
    Ok(Accounts(r)
        .get(id)?
        .filter(|a| a.workspace_id == ws)
        .map(|a| {
            if !a.display_name.is_empty() {
                a.display_name
            } else if !a.handle_display.is_empty() {
                a.handle_display
            } else {
                a.handle
            }
        }))
}

// ---------------------------------------------------------------- the plan

#[derive(Debug, Default)]
struct Plan {
    /// Spaces deleted (`all`) or purged (`text`).
    spaces: Vec<String>,
    /// Messages deleted (`all`) or purged (`text`).
    messages: Vec<String>,
    /// `all`: messages of kept spaces whose text goes.
    purge_in_kept: Vec<String>,
    contacts: Vec<String>,
    accounts: Vec<String>,
    decisions: Vec<String>,
    kept: Vec<Kept>,
}

impl Plan {
    fn is_empty(&self) -> bool {
        self.spaces.is_empty()
            && self.messages.is_empty()
            && self.purge_in_kept.is_empty()
            && self.contacts.is_empty()
            && self.accounts.is_empty()
            && self.decisions.is_empty()
    }

    fn summary(&self, level: Level, name: &str) -> Summary {
        Summary {
            level,
            name: name.to_string(),
            spaces: self.spaces.len(),
            messages: self.messages.len(),
            messages_purged: self.purge_in_kept.len(),
            contacts: self.contacts.len(),
            accounts: self.accounts.len(),
            decisions: self.decisions.len(),
            decision_ids: self.decisions.clone(),
            kept: self.kept.iter().take(200).cloned().collect(),
            kept_count: self.kept.len(),
            backup: None,
        }
    }
}

fn reason(kind: &str, why: Keep) -> &'static str {
    match (kind, why) {
        (_, Keep::Item) => "被事项引用",
        (_, Keep::Decision) => "有相关的决定",
        ("message", Keep::Memory) => "记忆引用了它",
        ("contact", Keep::Memory) => "有关于他的记忆",
        (_, Keep::Memory) => "有关于它的记忆",
        (_, Keep::Link) => "被其他对象关联",
        (_, Keep::Conversation) => "有相关的对话记录",
        ("contact", Keep::Knowledge) => "知识库引用了他",
        (_, Keep::Knowledge) => "知识库引用了它",
        (_, Keep::TeamSpace) => "是一个团队的群",
        ("contact", Keep::Steward) => "是负责人或设了负责人",
        (_, Keep::Steward) => "设了负责人",
        (_, Keep::Confirmed) => "你确认过",
        (_, Keep::Inactive) => "已合并或归档",
        (_, Keep::Edited) => "你改过",
        (_, Keep::OtherAccount) => "有别的来源的账号",
        (_, Keep::Merge) => "合并过",
        (_, Keep::MergeProposal) => "有合并建议",
        (_, Keep::TeamMember) => "在团队里",
        (_, Keep::OtherMembership) => "在别的群里",
        (_, Keep::OtherMessage) => "在别的群里说过话",
        (_, Keep::OtherSignal) => "在别处出现过",
        (_, Keep::Mail) => "有邮件往来",
        (_, Keep::Hidden) => "",
    }
}

fn reject_invalid_spaces(rejected: &[SpaceRejection]) -> ApiError {
    let formatted: Vec<String> = rejected
        .iter()
        .take(MAX_REPORTED_REJECTED_SPACES)
        .map(|entry| {
            let reason = match entry.reason {
                SpaceRejectionReason::NotFound => {
                    steve_i18n::t!("channels.error.cleanup_space_not_found")
                }
                SpaceRejectionReason::NotOwned => {
                    steve_i18n::t!("channels.error.cleanup_space_not_owned")
                }
                SpaceRejectionReason::Shared => {
                    steve_i18n::t!("channels.error.cleanup_space_shared")
                }
            };
            format!("{} ({reason})", entry.id)
        })
        .collect();
    let mut details = formatted.join(", ");
    if rejected.len() > MAX_REPORTED_REJECTED_SPACES {
        details.push_str(&format!(
            " (+{})",
            rejected.len() - MAX_REPORTED_REJECTED_SPACES
        ));
    }
    ApiError::rule(steve_i18n::t!(
        "channels.error.cleanup_space_ids_rejected",
        details = details
    ))
}

fn plan(r: &mut impl Read, v: &Viewer, t: &Target, level: Level) -> ChannelResult<Plan> {
    let mut p = Plan::default();
    let target = match &t.connection_id {
        Some(conn) => selection::Target::Connection(conn),
        None => selection::Target::Account(&t.account_id),
    };
    let targeted = t.space_ids.is_some();
    let list = match t.space_ids.as_deref() {
        Some(ids) => {
            let inspected = selection::inspect_target_spaces(r, &v.ws, target, ids)?;
            if !inspected.rejected.is_empty() {
                return Err(reject_invalid_spaces(&inspected.rejected));
            }
            inspected.eligible
        }
        None => selection::spaces(r, &v.ws, target)?,
    };
    if list.is_empty() {
        return Ok(p);
    }
    let space_ids: Vec<String> = list.iter().map(|(sid, _)| sid.clone()).collect();
    match level {
        Level::Text => {
            let mut msgs_by_space = selection::messages_for_spaces(r, &space_ids, true, &[])?;
            for (sid, name) in &list {
                let mut free = Vec::new();
                for m in msgs_by_space.remove(sid).unwrap_or_default() {
                    if let Some(why) = m.keep {
                        p.kept.push(Kept {
                            kind: "message",
                            id: m.id,
                            name: name.clone(),
                            reason: reason("message", why).into(),
                        });
                    } else {
                        free.push(m.id);
                    }
                }
                if !free.is_empty() {
                    p.spaces.push(sid.clone());
                    p.messages.extend(free);
                }
            }
        }
        Level::All => {
            let mut decisions_by_space = selection::removable_decisions(r, &v.ws, &space_ids)?;
            let all_decisions: Vec<String> =
                decisions_by_space.values().flatten().cloned().collect();
            let mut msgs_by_space =
                selection::messages_for_spaces(r, &space_ids, false, &all_decisions)?;
            let space_refs = selection::space_references(r, &space_ids)?;
            let protected_spaces =
                selection::protected_space_decisions(r, &space_ids, &all_decisions)?;

            let mut kept_purge_candidates = Vec::new();
            let mut kept_decisions = Vec::new();
            for (sid, name) in &list {
                let decisions = decisions_by_space.remove(sid).unwrap_or_default();
                let mut has_refd_msg = false;
                let mut free = Vec::new();
                let mut purgeable = Vec::new();
                for m in msgs_by_space.remove(sid).unwrap_or_default() {
                    if let Some(why) = m.keep {
                        has_refd_msg = true;
                        p.kept.push(Kept {
                            kind: "message",
                            id: m.id,
                            name: name.clone(),
                            reason: reason("message", why).into(),
                        });
                    } else {
                        if m.has_text {
                            purgeable.push(m.id.clone());
                        }
                        free.push(m.id);
                    }
                }
                let protected = protected_spaces.contains(sid);
                let why = space_refs
                    .get(sid)
                    .copied()
                    .map(|why| reason("space", why))
                    .or_else(|| protected.then_some("决定仍被其他对象引用"))
                    .or_else(|| has_refd_msg.then_some("里面有被引用的消息"));
                match why {
                    Some(reason_text) => {
                        p.kept.push(Kept {
                            kind: "space",
                            id: sid.clone(),
                            name: name.clone(),
                            reason: reason_text.into(),
                        });
                        if !targeted {
                            kept_purge_candidates.extend(purgeable);
                            kept_decisions.extend(decisions);
                        }
                    }
                    None => {
                        p.spaces.push(sid.clone());
                        p.messages.extend(free);
                        p.decisions.extend(decisions);
                    }
                }
            }
            if !kept_purge_candidates.is_empty() {
                if kept_decisions.is_empty() {
                    p.purge_in_kept = kept_purge_candidates;
                } else {
                    let protected_msgs =
                        selection::decision_protected_messages(r, &kept_decisions)?;
                    p.purge_in_kept.extend(
                        kept_purge_candidates
                            .into_iter()
                            .filter(|id| !protected_msgs.contains(id)),
                    );
                }
            }
        }
    }
    if level == Level::All && !p.spaces.is_empty() {
        let pids = selection::contact_ids(r, &p.spaces)?;
        if !pids.is_empty() {
            for contact in selection::contacts(r, &pids, &p.spaces, &t.account_id)? {
                match contact.reason {
                    Some(Keep::Hidden) => {}
                    Some(why) => p.kept.push(Kept {
                        kind: "contact",
                        id: contact.id,
                        name: contact.name,
                        reason: reason("contact", why).into(),
                    }),
                    None => p.contacts.push(contact.id),
                }
            }
            if !p.contacts.is_empty() {
                p.accounts = selection::account_ids_for_parties(r, &v.ws, &p.contacts)?;
            }
        }
    }
    Ok(p)
}

fn check_decisions(expected: &[String], actual: &[String]) -> ApiResult<()> {
    let mut actual = actual.to_vec();
    actual.sort();
    actual.dedup();
    if expected != actual.as_slice() {
        return Err(ApiError::rule(steve_i18n::t!(
            "channels.error.cleanup_changed"
        )));
    }
    Ok(())
}

fn record_cleanup_audit(
    tx: &mut W<'_>,
    v: &Viewer,
    t: &Target,
    level: Level,
    s: &Summary,
    snapshot: Option<&SnapshotId>,
) -> ChannelResult<()> {
    let mut detail = json!({
        "level": level,
        "account": t.account_id,
        "spaces": s.spaces,
        "messages": s.messages,
        "messages_purged": s.messages_purged,
        "decisions": s.decisions,
        "contacts": s.contacts,
        "accounts": s.accounts,
        "kept": s.kept_count,
        "backup": snapshot,
    });
    if let Some(ids) = &t.space_ids {
        detail["space_ids"] = json!(ids);
    }
    Ok(steve_store::audit_repo::record(
        tx,
        &v.ws,
        &v.user,
        "channel.cleanup",
        t.connection_id.as_deref().unwrap_or(&t.account_id),
        &detail,
    )?)
}

/// Backup, then the cleanup in one transaction, audited.
pub async fn run(
    ch: &Channels,
    v: &Viewer,
    t: &Target,
    level: Level,
    decision_ids: Vec<String>,
    backup: Option<Arc<dyn PreDestructiveBackup>>,
) -> ApiResult<Summary> {
    let started = Instant::now();
    let (v2, t2) = (v.clone(), t.clone());
    let res = ch
        .blocking(move |ch| -> ApiResult<Summary> {
            let (v, t) = (v2, t2);
            let mut expected = decision_ids;
            expected.sort();
            expected.dedup();

            // Check whether there is anything to delete/purge and validate decision_ids BEFORE
            // taking an expensive pre-destructive DB backup.
            let pre = ch.store().read(|r| plan(r, &v, &t, level))?;
            check_decisions(&expected, &pre.decisions)?;
            if pre.is_empty()
                && let Some(s) = ch.store().write(|tx| -> ApiResult<Option<Summary>> {
                    let p = plan(tx, &v, &t, level)?;
                    check_decisions(&expected, &p.decisions)?;
                    if !p.is_empty() {
                        return Ok(None);
                    }
                    let s = p.summary(level, &t.name);
                    record_cleanup_audit(tx, &v, &t, level, &s, None)?;
                    Ok(Some(s))
                })?
            {
                tracing::info!(
                    level = ?level,
                    targeted = t.space_ids.is_some(),
                    requested_spaces = t.space_ids.as_ref().map_or(0, Vec::len),
                    spaces = s.spaces,
                    messages = s.messages,
                    contacts = s.contacts,
                    "channels: cleanup done"
                );
                return Ok(s);
            }

            let now = ch.now();
            let backup = backup.ok_or_else(|| ApiError::Internal("清理前备份能力未配置".into()))?;
            let snapshot = backup.backup()?;
            let mut out = ch.store().write(|tx| -> ApiResult<Summary> {
                let p = plan(tx, &v, &t, level)?;
                check_decisions(&expected, &p.decisions)?;
                match level {
                    Level::Text => repo::purge_text(tx, &p.messages, now)?,
                    Level::All => repo::delete(
                        tx,
                        repo::Deletion {
                            workspace: &v.ws,
                            decisions: &p.decisions,
                            spaces: &p.spaces,
                            messages: &p.messages,
                            parties: &p.contacts,
                            accounts: &p.accounts,
                            messages_to_purge: &p.purge_in_kept,
                        },
                        now,
                    )?,
                }
                let s = p.summary(level, &t.name);
                record_cleanup_audit(tx, &v, &t, level, &s, Some(&snapshot))?;
                let emit_kept = t.space_ids.is_none();
                for id in p.spaces.iter().chain(
                    emit_kept
                        .then(|| p.kept.iter().filter(|k| k.kind == "space").map(|k| &k.id))
                        .into_iter()
                        .flatten(),
                ) {
                    tx.emit(steve_types::ChannelsEvent::Space {
                        ws: v.ws.clone().into(),
                        id: id.as_str().into(),
                        kind: steve_types::SpaceEventKind::Config,
                    });
                }
                tx.emit(steve_types::ChannelsEvent::SpaceCleanup {
                    ws: v.ws.clone().into(),
                    id: t.account_id.as_str().into(),
                });
                Ok(s)
            })?;
            out.backup = Some(snapshot);
            tracing::info!(
                level = ?level,
                targeted = t.space_ids.is_some(),
                requested_spaces = t.space_ids.as_ref().map_or(0, Vec::len),
                spaces = out.spaces,
                messages = out.messages,
                contacts = out.contacts,
                "channels: cleanup done"
            );
            Ok(out)
        })
        .await;
    let outcome = if res.is_ok() { "ok" } else { "error" };
    metrics::histogram!(
        "steve_channel_cleanup_run_seconds",
        "level" => level_label(level),
        "outcome" => outcome
    )
    .record(started.elapsed().as_secs_f64());
    metrics::counter!(
        "steve_channel_cleanup_run_total",
        "level" => level_label(level),
        "outcome" => outcome
    )
    .increment(1);
    res
}

/// Disconnected identities that still have spaces the viewer sees.
pub fn leftovers(r: &mut impl Read, v: &Viewer) -> ChannelResult<Vec<Leftover>> {
    Ok(selection::leftovers(r, &v.ws)?)
}
