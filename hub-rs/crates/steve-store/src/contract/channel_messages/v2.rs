//! Strongly-typed `channel.v2` persistence for `chan_messages` and `chan_message_reactions`:
//! three-layer [`MessageContent`], message kind (`message` vs `system_notice`), [`ActorOrigin`],
//! durable `reply_to_message_id` resolution (supporting both `platform_id` and `source_id`),
//! edit/delete lifecycle mutations, and unified inbound+outbound structured [`EmojiRef`] reactions.

use std::collections::BTreeMap;

use sea_query::{Expr, ExprTrait, OnConflict, Query, Values};
use sha2::{Digest, Sha256};
use steve_channel_api::{ActorOrigin, DeleteReason, EmojiRef, MessageContent, MessageLocator};

const CONTENT_HASH_DOMAIN: &[u8] = b"steve.chan_message.content.v1\0";

use crate::{Read, Result, W};

/// Distinguishes ordinary chat messages from platform-originated system notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRowKind {
    Message,
    SystemNotice,
}

impl MessageRowKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::SystemNotice => "system_notice",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "system_notice" => Self::SystemNotice,
            _ => Self::Message,
        }
    }
}

/// Maps [`ActorOrigin`] to its checked SQL column value.
pub const fn actor_origin_str(origin: &ActorOrigin) -> &'static str {
    match origin {
        ActorOrigin::Peer => "peer",
        ActorOrigin::SelfManual => "self_manual",
        ActorOrigin::SelfViaPlugin { .. } => "self_via_plugin",
        ActorOrigin::System => "system",
        ActorOrigin::Unknown => "unknown",
    }
}

/// Parses a checked SQL `actor_origin` value back into [`ActorOrigin`].
pub fn parse_actor_origin(raw: &str) -> ActorOrigin {
    match raw {
        "peer" => ActorOrigin::Peer,
        "self_manual" => ActorOrigin::SelfManual,
        "self_via_plugin" => ActorOrigin::SelfViaPlugin {
            idempotency_key: None,
        },
        "system" => ActorOrigin::System,
        _ => ActorOrigin::Unknown,
    }
}

/// Maps [`DeleteReason`] to its checked SQL column value.
pub const fn delete_reason_str(reason: DeleteReason) -> &'static str {
    match reason {
        DeleteReason::RecalledBySender => "recalled_by_sender",
        DeleteReason::RemovedByModerator => "removed_by_moderator",
        DeleteReason::Expired => "expired",
        DeleteReason::Unknown => "unknown",
    }
}

/// Parses a checked SQL `delete_reason` value back into [`DeleteReason`].
pub fn parse_delete_reason(raw: &str) -> DeleteReason {
    match raw {
        "recalled_by_sender" => DeleteReason::RecalledBySender,
        "removed_by_moderator" => DeleteReason::RemovedByModerator,
        "expired" => DeleteReason::Expired,
        _ => DeleteReason::Unknown,
    }
}

/// Canonical deduplication key stored in `chan_message_reactions.emoji` for an [`EmojiRef`].
pub fn emoji_storage_key(emoji: &EmojiRef) -> String {
    match emoji {
        EmojiRef::Unicode { glyph } => glyph.clone(),
        EmojiRef::Custom { key, .. } => format!("custom:{key}"),
    }
}

/// Structured v2 metadata attached to an existing `chan_messages` row (inbound or outbound).
pub struct V2MessagePatch<'a> {
    pub content: &'a MessageContent,
    pub kind: MessageRowKind,
    pub actor_origin: ActorOrigin,
    pub reply_to_message_id: Option<&'a str>,
}

/// Outcome of applying a `MessageEdited` event to a stored message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2EditOutcome {
    pub id: String,
    pub space_id: String,
    pub edited_at: i64,
}

/// Pre-serialized `channel.v2` message payload and SHA-256 hash computed outside storage locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedV2Content {
    text: String,
    content_json: String,
    hash: [u8; 32],
}

impl PreparedV2Content {
    /// Serializes `content` once and computes [`content_payload_hash`] outside SQLite locks.
    pub fn new(content: &MessageContent) -> Result<Self> {
        let content_json = serde_json::to_string(content)?;
        let hash = content_payload_hash(&content.plain_fallback, &content_json);
        Ok(Self {
            text: content.plain_fallback.clone(),
            content_json,
            hash,
        })
    }

    pub fn hash(&self) -> &[u8; 32] {
        &self.hash
    }
}

/// Computes the domain-separated SHA-256 digest of stored `(text, content_json)` fields.
pub fn content_payload_hash(text: &str, content_json: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(CONTENT_HASH_DOMAIN);
    hasher.update((text.len() as u64).to_le_bytes());
    hasher.update(text.as_bytes());
    hasher.update((content_json.len() as u64).to_le_bytes());
    hasher.update(content_json.as_bytes());
    hasher.finalize().into()
}

/// Result of a read-only check comparing an incoming `MessageContentUpdated` payload against
/// stored message content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentUpdateCheck {
    NotFound,
    Unchanged { id: String },
    Changed { id: String },
}

/// Outcome of applying a `MessageContentUpdated` event to a stored message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V2ContentUpdateOutcome {
    NotFound,
    Unchanged { id: String, space_id: String },
    Updated { id: String, space_id: String },
}

/// Outcome of applying a `MessageDeleted` event to a stored message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2DeleteOutcome {
    pub id: String,
    pub space_id: String,
    pub deleted_at: i64,
    pub reason: DeleteReason,
}

/// Parameters for storing a v2 reaction (or removal tombstone) with structured [`EmojiRef`].
pub struct UpsertReactionV2<'a> {
    pub ws: &'a str,
    pub conn: &'a str,
    pub space_ext_id: &'a str,
    pub message_ext_id: &'a str,
    pub message_source_id: &'a str,
    pub message_id: Option<&'a str>,
    pub actor_account_id: &'a str,
    pub emoji: &'a EmojiRef,
    pub origin: &'a str,
    pub removed: bool,
    pub at: i64,
    pub time_source: &'a str,
    pub revision: Option<i64>,
}

/// One active visible reaction on a channel message (inbound or outbound), including its
/// structured [`EmojiRef`] when persisted by a `channel.v2` writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredReactionV2 {
    pub actor_account_id: String,
    pub actor_party_id: Option<String>,
    pub actor_name: String,
    pub emoji_key: String,
    pub emoji: Option<EmojiRef>,
    pub origin: String,
    pub at: i64,
    pub time_source: String,
    pub revision: Option<i64>,
}

/// Hydrated v2 projection for one `chan_messages` row (deterministic read-side fallback to
/// [`MessageContent::plain`] when historical `content_json` is `NULL`).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredMessageV2 {
    pub id: String,
    pub content: MessageContent,
    /// True when the row carries a persisted `channel.v2` `content_json` payload (false when
    /// synthesized deterministically from legacy `text`).
    pub has_stored_content: bool,
    pub kind: MessageRowKind,
    pub actor_origin: ActorOrigin,
    pub reply_to_message_id: Option<String>,
    pub edited_at: Option<i64>,
    pub deleted_at: Option<i64>,
    pub delete_reason: Option<DeleteReason>,
    pub reactions: Vec<StoredReactionV2>,
}

/// Resolves a remote [`MessageLocator`] to a Hub `chan_messages.id` within `space_id`, checking
/// canonical `platform_id` first and falling back to per-connection `source_id` (`chan_message_seen`).
pub fn resolve_locator(
    r: &mut impl Read,
    conn: &str,
    space_id: &str,
    locator: &MessageLocator,
) -> Result<Option<String>> {
    if let Some(pid) = locator.platform_id.as_ref()
        && let Some(id) = super::ingress::by_external(r, space_id, pid.as_str())?
    {
        return Ok(Some(id));
    }
    if let Some(sid) = locator.source_id.as_ref() {
        if let Some(found) = super::ingress::by_source(r, conn, sid.as_str())?
            && found.space_id == space_id
        {
            return Ok(Some(found.id));
        }
        if let Some(id) = super::ingress::by_external(r, space_id, sid.as_str())? {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// Structured outbound v2 message written after `ChannelDriver::send_message` returns a receipt.
pub struct SentOutboundV2<'a> {
    pub id: &'a str,
    pub ws: &'a str,
    pub connection_id: &'a str,
    pub space_id: &'a str,
    pub thread_key: Option<&'a str>,
    pub reply_to_external: Option<&'a str>,
    pub reply_to_message_id: Option<&'a str>,
    pub sender_account_id: Option<&'a str>,
    pub on_behalf: &'a str,
    pub content: &'a MessageContent,
    pub platform_id: Option<&'a str>,
    pub source_id: Option<&'a str>,
    pub sent_at: i64,
}

/// Persists a sent `channel.v2` outbound message with full Layer 1 `content_json`, synchronized
/// Layer 2 `text`, `actor_origin = self_via_plugin`, `reply_to_message_id`, `external_id`, and
/// optional per-connection `chan_message_seen` (`source_id`).
pub fn record_sent_v2(w: &mut W<'_>, m: &SentOutboundV2<'_>) -> Result<()> {
    let content_json = serde_json::to_string(m.content)?;
    let seen_by = match m.sender_account_id {
        Some(account) => {
            super::super::channel_spaces::account_identity_mask(w, m.space_id, account)?
        }
        None => 0,
    };
    w.exec(
        Query::insert()
            .into_table("chan_messages")
            .columns([
                "id",
                "workspace_id",
                "space_id",
                "external_id",
                "thread_key",
                "reply_to",
                "reply_to_message_id",
                "direction",
                "sender_account_id",
                "on_behalf",
                "text",
                "content_json",
                "kind",
                "actor_origin",
                "status",
                "created",
                "sent",
                "sent_via",
                "seen_by",
            ])
            .values_panic([
                m.id.into(),
                m.ws.into(),
                m.space_id.into(),
                m.platform_id.into(),
                m.thread_key.into(),
                m.reply_to_external.into(),
                m.reply_to_message_id.into(),
                "out".into(),
                m.sender_account_id.into(),
                m.on_behalf.into(),
                m.content.plain_fallback.as_str().into(),
                content_json.into(),
                MessageRowKind::Message.as_str().into(),
                actor_origin_str(&ActorOrigin::SelfViaPlugin {
                    idempotency_key: None,
                })
                .into(),
                "sent".into(),
                m.sent_at.into(),
                m.sent_at.into(),
                m.connection_id.into(),
                seen_by.into(),
            ]),
    )?;
    if let Some(sid) = m.source_id.filter(|s| !s.trim().is_empty()) {
        w.exec(
            Query::insert()
                .into_table("chan_message_seen")
                .columns(["connection_id", "source_id", "message_id"])
                .values_panic([m.connection_id.into(), sid.into(), m.id.into()])
                .on_conflict(
                    OnConflict::columns(["connection_id", "source_id"])
                        .update_column("message_id")
                        .to_owned(),
                ),
        )?;
    }
    steve_store_sqlite::digest::sync_message(
        w.conn,
        steve_store_sqlite::digest::Source::ChanMessage,
        m.id,
        None,
    )?;
    super::emit(w, m.ws, m.space_id, m.id);
    Ok(())
}

/// Writes `content_json`, keeps plain `text` synchronized with `content.plain_fallback`, and sets
/// `kind`, `actor_origin`, and `reply_to_message_id` on an existing `chan_messages` row.
pub fn record_v2_fields(
    w: &mut W<'_>,
    ws: &str,
    space_id: &str,
    message_id: &str,
    patch: &V2MessagePatch<'_>,
) -> Result<bool> {
    let content_json = serde_json::to_string(patch.content)?;
    let changed = w.exec(
        Query::update()
            .table("chan_messages")
            .value("text", patch.content.plain_fallback.as_str())
            .value("content_json", content_json)
            .value("kind", patch.kind.as_str())
            .value("actor_origin", actor_origin_str(&patch.actor_origin))
            .value("reply_to_message_id", patch.reply_to_message_id)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(message_id)),
    )?;
    if changed == 0 {
        return Ok(false);
    }
    steve_store_sqlite::digest::sync_message(
        w.conn,
        steve_store_sqlite::digest::Source::ChanMessage,
        message_id,
        None,
    )?;
    super::emit(w, ws, space_id, message_id);
    Ok(true)
}

/// Applies an inbound `MessageEdited` event by resolving `locator` (`platform_id` or `source_id`),
/// updating `text`, `content_json`, and `edited_at`, refreshing digest FTS, and emitting a
/// `ChanMessage` bus event.
pub fn apply_edit(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    space_id: &str,
    locator: &MessageLocator,
    content: &MessageContent,
    edited_at: i64,
) -> Result<Option<V2EditOutcome>> {
    let Some(id) = resolve_locator(w, conn, space_id, locator)? else {
        return Ok(None);
    };
    let content_json = serde_json::to_string(content)?;
    let changed = w.exec(
        Query::update()
            .table("chan_messages")
            .value("text", content.plain_fallback.as_str())
            .value("content_json", content_json)
            .value("edited_at", edited_at)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id.as_str()))
            .and_where(Expr::col("purged").is_null()),
    )?;
    if changed == 0 {
        return Ok(None);
    }
    steve_store_sqlite::digest::sync_message(
        w.conn,
        steve_store_sqlite::digest::Source::ChanMessage,
        &id,
        None,
    )?;
    super::emit(w, ws, space_id, &id);
    Ok(Some(V2EditOutcome {
        id,
        space_id: space_id.to_owned(),
        edited_at,
    }))
}

/// Checks whether `locator` resolves to a non-purged `chan_messages` row whose stored `(text,
/// content_json)` differs from `prepared`.
pub fn check_content_update_prepared(
    r: &mut impl Read,
    ws: &str,
    conn: &str,
    space_id: &str,
    locator: &MessageLocator,
    prepared: &PreparedV2Content,
) -> Result<ContentUpdateCheck> {
    let Some(id) = resolve_locator(r, conn, space_id, locator)? else {
        return Ok(ContentUpdateCheck::NotFound);
    };
    let row: Option<(Option<String>, Option<String>, Option<i64>)> = r.one(
        Query::select()
            .columns(["text", "content_json", "purged"])
            .from("chan_messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id.as_str())),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let Some((cur_text, cur_json, purged)) = row else {
        return Ok(ContentUpdateCheck::NotFound);
    };
    if purged.is_some() {
        return Ok(ContentUpdateCheck::NotFound);
    }
    if let (Some(cur_text), Some(cur_json)) = (cur_text, cur_json)
        && content_payload_hash(&cur_text, &cur_json) == prepared.hash
        && cur_text == prepared.text
        && cur_json == prepared.content_json
    {
        return Ok(ContentUpdateCheck::Unchanged { id });
    }
    Ok(ContentUpdateCheck::Changed { id })
}

/// Convenience wrapper computing [`PreparedV2Content`] before [`check_content_update_prepared`].
pub fn check_content_update(
    r: &mut impl Read,
    ws: &str,
    conn: &str,
    space_id: &str,
    locator: &MessageLocator,
    content: &MessageContent,
) -> Result<ContentUpdateCheck> {
    let prepared = PreparedV2Content::new(content)?;
    check_content_update_prepared(r, ws, conn, space_id, locator, &prepared)
}

/// Applies an inbound `MessageContentUpdated` event: re-checks inside the write transaction, skips
/// the write, digest pending sync, and `ChanMessage` bus event when unchanged or purged, and otherwise
/// updates `text` and `content_json` without touching `edited_at`.
pub fn apply_content_update_prepared(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    space_id: &str,
    locator: &MessageLocator,
    prepared: &PreparedV2Content,
) -> Result<V2ContentUpdateOutcome> {
    let id = match check_content_update_prepared(w, ws, conn, space_id, locator, prepared)? {
        ContentUpdateCheck::NotFound => return Ok(V2ContentUpdateOutcome::NotFound),
        ContentUpdateCheck::Unchanged { id } => {
            return Ok(V2ContentUpdateOutcome::Unchanged {
                id,
                space_id: space_id.to_owned(),
            });
        }
        ContentUpdateCheck::Changed { id } => id,
    };
    let changed = w.exec(
        Query::update()
            .table("chan_messages")
            .value("text", prepared.text.as_str())
            .value("content_json", prepared.content_json.as_str())
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id.as_str()))
            .and_where(Expr::col("purged").is_null()),
    )?;
    if changed == 0 {
        return Ok(V2ContentUpdateOutcome::NotFound);
    }
    steve_store_sqlite::digest::sync_message(
        w.conn,
        steve_store_sqlite::digest::Source::ChanMessage,
        &id,
        None,
    )?;
    super::emit(w, ws, space_id, &id);
    Ok(V2ContentUpdateOutcome::Updated {
        id,
        space_id: space_id.to_owned(),
    })
}

/// Convenience wrapper computing [`PreparedV2Content`] before [`apply_content_update_prepared`].
pub fn apply_content_update(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    space_id: &str,
    locator: &MessageLocator,
    content: &MessageContent,
) -> Result<V2ContentUpdateOutcome> {
    let prepared = PreparedV2Content::new(content)?;
    apply_content_update_prepared(w, ws, conn, space_id, locator, &prepared)
}

/// Updates an outbound message row after `ChannelDriver::edit_message` succeeds.
pub fn apply_sent_edit(
    w: &mut W<'_>,
    ws: &str,
    space_id: &str,
    message_id: &str,
    content: &MessageContent,
    edited_at: i64,
) -> Result<bool> {
    let content_json = serde_json::to_string(content)?;
    let changed = w.exec(
        Query::update()
            .table("chan_messages")
            .value("text", content.plain_fallback.as_str())
            .value("content_json", content_json)
            .value("edited_at", edited_at)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(message_id))
            .and_where(Expr::col("direction").eq("out")),
    )?;
    if changed == 0 {
        return Ok(false);
    }
    steve_store_sqlite::digest::sync_message(
        w.conn,
        steve_store_sqlite::digest::Source::ChanMessage,
        message_id,
        None,
    )?;
    super::emit(w, ws, space_id, message_id);
    Ok(true)
}

/// Applies an inbound `MessageDeleted` event by marking `status = 'recalled'` and recording
/// `deleted_at` and `delete_reason` (preserving the row for audit/thread integrity).
pub fn apply_delete(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    space_id: &str,
    locator: &MessageLocator,
    deleted_at: i64,
    reason: DeleteReason,
) -> Result<Option<V2DeleteOutcome>> {
    let Some(id) = resolve_locator(w, conn, space_id, locator)? else {
        return Ok(None);
    };
    let old_scope = steve_store_sqlite::digest::Source::ChanMessage.scope(w.conn, &id)?;
    let changed = w.exec(
        Query::update()
            .table("chan_messages")
            .value("status", "recalled")
            .value("deleted_at", deleted_at)
            .value("delete_reason", delete_reason_str(reason))
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id.as_str())),
    )?;
    if changed == 0 {
        return Ok(None);
    }
    steve_store_sqlite::digest::sync_message(
        w.conn,
        steve_store_sqlite::digest::Source::ChanMessage,
        &id,
        old_scope.as_ref(),
    )?;
    super::outbound::expire_stale_fail_decisions(w, &id, None, "chan_message_left_fail_state")?;
    super::emit(w, ws, space_id, &id);
    Ok(Some(V2DeleteOutcome {
        id,
        space_id: space_id.to_owned(),
        deleted_at,
        reason,
    }))
}

/// Ranks reaction origin deterministically on ties (`automated` > `manual` > `unknown`) so
/// automated bot/echo suppressions never lose to unattributed fallback snapshots.
fn origin_rank(origin: &str) -> u8 {
    match origin {
        "automated" => 2,
        "manual" => 1,
        _ => 0,
    }
}

fn is_potential_history_baseline(time_source: &str, removed: bool, revision: Option<i64>) -> bool {
    revision.is_none() && time_source == "observed" && !removed
}

fn is_history_baseline(
    time_source: &str,
    removed: bool,
    action_at: i64,
    msg_created: Option<i64>,
) -> bool {
    time_source == "observed" && !removed && msg_created.is_some_and(|created| action_at <= created)
}

fn reaction_rank_key(
    revision: Option<i64>,
    time_source: &str,
    removed: bool,
    action_at: i64,
    origin: &str,
    msg_created: Option<i64>,
) -> (bool, i64, bool, i64, bool, u8) {
    if let Some(rev) = revision {
        (true, rev, false, 0, false, 0)
    } else {
        let non_baseline = !is_history_baseline(time_source, removed, action_at, msg_created);
        (
            false,
            i64::MIN,
            non_baseline,
            action_at,
            removed,
            origin_rank(origin),
        )
    }
}

fn pick_canonical_component<'a>(
    incoming: &'a str,
    existing: impl Iterator<Item = &'a str>,
) -> &'a str {
    if !incoming.is_empty() {
        incoming
    } else {
        existing.into_iter().find(|s| !s.is_empty()).unwrap_or("")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExistingReactionRow {
    space_ext_id: String,
    message_ext_id: String,
    message_source_id: String,
    message_id: Option<String>,
    emoji_json: Option<String>,
    origin: String,
    removed: bool,
    action_at: i64,
    time_source: String,
    source_revision: Option<i64>,
}

struct WinningReactionState<'a> {
    origin: &'a str,
    removed: bool,
    action_at: i64,
    time_source: &'a str,
    source_revision: Option<i64>,
    emoji_json: Option<&'a str>,
}

fn load_existing_reaction_siblings(
    w: &mut W<'_>,
    r: &UpsertReactionV2<'_>,
    emoji_key: &str,
) -> Result<Vec<ExistingReactionRow>> {
    let mut rows = Vec::new();
    let decode_row = |row: &crate::contract::Row<'_>| -> Result<ExistingReactionRow> {
        Ok(ExistingReactionRow {
            space_ext_id: row.get(0)?,
            message_ext_id: row.get(1)?,
            message_source_id: row.get(2)?,
            message_id: row.get(3)?,
            emoji_json: row.get(4)?,
            origin: row.get(5)?,
            removed: row.get::<i64>(6)? != 0,
            action_at: row.get(7)?,
            time_source: row.get(8)?,
            source_revision: row.get(9)?,
        })
    };

    if let Some(msg_id) = r.message_id {
        w.db.query(
            "SELECT space_external_id, message_external_id, message_source_id, message_id,
                    emoji_json, origin, removed, action_at, time_source, source_revision
               FROM chan_message_reactions
              WHERE message_id = ?1
                AND actor_account_id = ?2
                AND emoji = ?3
                AND workspace_id = ?4
                AND connection_id = ?5",
            &Values(vec![
                msg_id.into(),
                r.actor_account_id.into(),
                emoji_key.into(),
                r.ws.into(),
                r.conn.into(),
            ]),
            &mut |row| {
                rows.push(decode_row(row)?);
                Ok(())
            },
        )?;
        if !r.message_ext_id.is_empty() || !r.message_source_id.is_empty() {
            w.db.query(
                "SELECT space_external_id, message_external_id, message_source_id, message_id,
                        emoji_json, origin, removed, action_at, time_source, source_revision
                   FROM chan_message_reactions
                  WHERE connection_id = ?1
                    AND message_id IS NULL
                    AND workspace_id = ?2
                    AND actor_account_id = ?3
                    AND emoji = ?4
                    AND (space_external_id = '' OR ?5 = '' OR space_external_id = ?5)
                    AND ((?6 <> '' AND message_external_id = ?6)
                         OR (?7 <> '' AND message_source_id = ?7))
                    AND (?6 = '' OR message_external_id = '' OR message_external_id = ?6)
                    AND (?7 = '' OR message_source_id = '' OR message_source_id = ?7)",
                &Values(vec![
                    r.conn.into(),
                    r.ws.into(),
                    r.actor_account_id.into(),
                    emoji_key.into(),
                    r.space_ext_id.into(),
                    r.message_ext_id.into(),
                    r.message_source_id.into(),
                ]),
                &mut |row| {
                    rows.push(decode_row(row)?);
                    Ok(())
                },
            )?;
        }
    } else if !r.message_ext_id.is_empty() || !r.message_source_id.is_empty() {
        w.db.query(
            "SELECT space_external_id, message_external_id, message_source_id, message_id,
                    emoji_json, origin, removed, action_at, time_source, source_revision
               FROM chan_message_reactions
              WHERE workspace_id = ?1
                AND connection_id = ?2
                AND (space_external_id = '' OR ?3 = '' OR space_external_id = ?3)
                AND actor_account_id = ?4
                AND emoji = ?5
                AND ((?6 <> '' AND message_external_id = ?6)
                     OR (?7 <> '' AND message_source_id = ?7))
                AND (?6 = '' OR message_external_id = '' OR message_external_id = ?6)
                AND (?7 = '' OR message_source_id = '' OR message_source_id = ?7)",
            &Values(vec![
                r.ws.into(),
                r.conn.into(),
                r.space_ext_id.into(),
                r.actor_account_id.into(),
                emoji_key.into(),
                r.message_ext_id.into(),
                r.message_source_id.into(),
            ]),
            &mut |row| {
                rows.push(decode_row(row)?);
                Ok(())
            },
        )?;
    } else {
        w.db.query(
            "SELECT space_external_id, message_external_id, message_source_id, message_id,
                    emoji_json, origin, removed, action_at, time_source, source_revision
               FROM chan_message_reactions
              WHERE workspace_id = ?1
                AND connection_id = ?2
                AND space_external_id = ?3
                AND message_external_id = ''
                AND message_source_id = ''
                AND actor_account_id = ?4
                AND emoji = ?5",
            &Values(vec![
                r.ws.into(),
                r.conn.into(),
                r.space_ext_id.into(),
                r.actor_account_id.into(),
                emoji_key.into(),
            ]),
            &mut |row| {
                rows.push(decode_row(row)?);
                Ok(())
            },
        )?;
    }

    rows.sort_by(|a, b| {
        (
            a.message_ext_id.is_empty(),
            a.message_source_id.is_empty(),
            a.space_ext_id.is_empty(),
            &a.message_ext_id,
            &a.message_source_id,
            &a.space_ext_id,
        )
            .cmp(&(
                b.message_ext_id.is_empty(),
                b.message_source_id.is_empty(),
                b.space_ext_id.is_empty(),
                &b.message_ext_id,
                &b.message_source_id,
                &b.space_ext_id,
            ))
    });
    rows.dedup_by(|a, b| {
        a.space_ext_id == b.space_ext_id
            && a.message_ext_id == b.message_ext_id
            && a.message_source_id == b.message_source_id
    });
    Ok(rows)
}

/// Stores a `channel.v2` reaction (or removal tombstone) with structured `emoji_json` alongside
/// the canonical deduplication `emoji` key, converging mixed locator forms (e.g. history
/// `platform_id + source_id` vs live `source_id`-only) onto a single physical row per
/// `(workspace_id, connection_id, message_id, actor_account_id, emoji)` while keeping
/// monotonic clock-skew-safe ordering.
pub fn upsert_v2_reaction(w: &mut W<'_>, r: &UpsertReactionV2<'_>) -> Result<()> {
    let emoji_key = emoji_storage_key(r.emoji);
    let emoji_json = serde_json::to_string(r.emoji)?;
    let existing = load_existing_reaction_siblings(w, r, &emoji_key)?;

    if existing.is_empty() {
        w.db.exec(
            "INSERT INTO chan_message_reactions (
                workspace_id, connection_id, space_external_id, message_external_id,
                message_source_id, message_id, actor_account_id, emoji, emoji_json,
                origin, removed, action_at, time_source, source_revision
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT (
                workspace_id, connection_id, space_external_id, message_external_id,
                message_source_id, actor_account_id, emoji
             )
             DO UPDATE SET
                message_id = coalesce(excluded.message_id, chan_message_reactions.message_id),
                emoji_json = excluded.emoji_json,
                origin = excluded.origin,
                removed = excluded.removed,
                action_at = excluded.action_at,
                time_source = excluded.time_source,
                source_revision = excluded.source_revision",
            &Values(vec![
                r.ws.into(),
                r.conn.into(),
                r.space_ext_id.into(),
                r.message_ext_id.into(),
                r.message_source_id.into(),
                r.message_id.into(),
                r.actor_account_id.into(),
                emoji_key.into(),
                emoji_json.into(),
                r.origin.into(),
                i64::from(r.removed).into(),
                r.at.into(),
                r.time_source.into(),
                r.revision.into(),
            ]),
        )?;
        return Ok(());
    }

    let resolved_message_id = r
        .message_id
        .map(str::to_owned)
        .or_else(|| existing.iter().find_map(|e| e.message_id.clone()));
    let needs_msg_created = resolved_message_id.is_some()
        && (is_potential_history_baseline(r.time_source, r.removed, r.revision)
            || existing.iter().any(|e| {
                is_potential_history_baseline(&e.time_source, e.removed, e.source_revision)
            }));
    let msg_created = match (needs_msg_created, resolved_message_id.as_deref()) {
        (true, Some(mid)) => {
            let mut created = None;
            w.db.query(
                "SELECT created FROM chan_messages WHERE id = ?1",
                &Values(vec![mid.into()]),
                &mut |row| {
                    created = Some(row.get::<i64>(0)?);
                    Ok(())
                },
            )?;
            created
        }
        _ => None,
    };

    let canon_space = pick_canonical_component(
        r.space_ext_id,
        existing.iter().map(|e| e.space_ext_id.as_str()),
    );
    let canon_ext = pick_canonical_component(
        r.message_ext_id,
        existing.iter().map(|e| e.message_ext_id.as_str()),
    );
    let canon_src = pick_canonical_component(
        r.message_source_id,
        existing.iter().map(|e| e.message_source_id.as_str()),
    );

    let mut winner = WinningReactionState {
        origin: &existing[0].origin,
        removed: existing[0].removed,
        action_at: existing[0].action_at,
        time_source: &existing[0].time_source,
        source_revision: existing[0].source_revision,
        emoji_json: existing[0].emoji_json.as_deref(),
    };
    let mut winner_key = reaction_rank_key(
        winner.source_revision,
        winner.time_source,
        winner.removed,
        winner.action_at,
        winner.origin,
        msg_created,
    );
    for e in &existing[1..] {
        let key = reaction_rank_key(
            e.source_revision,
            &e.time_source,
            e.removed,
            e.action_at,
            &e.origin,
            msg_created,
        );
        if key > winner_key {
            winner = WinningReactionState {
                origin: &e.origin,
                removed: e.removed,
                action_at: e.action_at,
                time_source: &e.time_source,
                source_revision: e.source_revision,
                emoji_json: e.emoji_json.as_deref(),
            };
            winner_key = key;
        }
    }
    let incoming_key = reaction_rank_key(
        r.revision,
        r.time_source,
        r.removed,
        r.at,
        r.origin,
        msg_created,
    );
    if incoming_key > winner_key {
        winner = WinningReactionState {
            origin: r.origin,
            removed: r.removed,
            action_at: r.at,
            time_source: r.time_source,
            source_revision: r.revision,
            emoji_json: Some(emoji_json.as_str()),
        };
    }
    let final_emoji_json = winner
        .emoji_json
        .map(str::to_owned)
        .or_else(|| Some(emoji_json.clone()))
        .or_else(|| existing.iter().find_map(|e| e.emoji_json.clone()));

    if existing.len() == 1
        && (
            existing[0].space_ext_id.as_str(),
            existing[0].message_ext_id.as_str(),
            existing[0].message_source_id.as_str(),
        ) == (canon_space, canon_ext, canon_src)
    {
        if existing[0].message_id == resolved_message_id
            && existing[0].emoji_json == final_emoji_json
            && existing[0].origin == winner.origin
            && existing[0].removed == winner.removed
            && existing[0].action_at == winner.action_at
            && existing[0].time_source == winner.time_source
            && existing[0].source_revision == winner.source_revision
        {
            return Ok(());
        }
        w.db.exec(
            "UPDATE chan_message_reactions
                SET message_id = ?8,
                    emoji_json = ?9,
                    origin = ?10,
                    removed = ?11,
                    action_at = ?12,
                    time_source = ?13,
                    source_revision = ?14
              WHERE workspace_id = ?1
                AND connection_id = ?2
                AND space_external_id = ?3
                AND message_external_id = ?4
                AND message_source_id = ?5
                AND actor_account_id = ?6
                AND emoji = ?7",
            &Values(vec![
                r.ws.into(),
                r.conn.into(),
                canon_space.into(),
                canon_ext.into(),
                canon_src.into(),
                r.actor_account_id.into(),
                emoji_key.into(),
                resolved_message_id.into(),
                final_emoji_json.into(),
                winner.origin.into(),
                i64::from(winner.removed).into(),
                winner.action_at.into(),
                winner.time_source.into(),
                winner.source_revision.into(),
            ]),
        )?;
        return Ok(());
    }

    for row in &existing {
        if (
            row.space_ext_id.as_str(),
            row.message_ext_id.as_str(),
            row.message_source_id.as_str(),
        ) != (canon_space, canon_ext, canon_src)
        {
            w.db.exec(
                "DELETE FROM chan_message_reactions
                  WHERE workspace_id = ?1
                    AND connection_id = ?2
                    AND space_external_id = ?3
                    AND message_external_id = ?4
                    AND message_source_id = ?5
                    AND actor_account_id = ?6
                    AND emoji = ?7",
                &Values(vec![
                    r.ws.into(),
                    r.conn.into(),
                    row.space_ext_id.as_str().into(),
                    row.message_ext_id.as_str().into(),
                    row.message_source_id.as_str().into(),
                    r.actor_account_id.into(),
                    emoji_key.as_str().into(),
                ]),
            )?;
        }
    }

    w.db.exec(
        "INSERT INTO chan_message_reactions (
            workspace_id, connection_id, space_external_id, message_external_id,
            message_source_id, message_id, actor_account_id, emoji, emoji_json,
            origin, removed, action_at, time_source, source_revision
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT (
            workspace_id, connection_id, space_external_id, message_external_id,
            message_source_id, actor_account_id, emoji
         )
         DO UPDATE SET
            message_id = excluded.message_id,
            emoji_json = excluded.emoji_json,
            origin = excluded.origin,
            removed = excluded.removed,
            action_at = excluded.action_at,
            time_source = excluded.time_source,
            source_revision = excluded.source_revision",
        &Values(vec![
            r.ws.into(),
            r.conn.into(),
            canon_space.into(),
            canon_ext.into(),
            canon_src.into(),
            resolved_message_id.into(),
            r.actor_account_id.into(),
            emoji_key.into(),
            final_emoji_json.into(),
            winner.origin.into(),
            i64::from(winner.removed).into(),
            winner.action_at.into(),
            winner.time_source.into(),
            winner.source_revision.into(),
        ]),
    )?;
    Ok(())
}

/// Batch-loads `channel.v2` structured content, lifecycle metadata, and ALL active visible
/// reactions (across BOTH inbound and outbound messages) for `ids`.
///
/// Historical rows with `content_json IS NULL` are deterministically projected as
/// [`MessageContent::plain`] over their stored `text`. Rows already purged by retention
/// (`purged IS NOT NULL`) always project as empty `MessageContent::plain("")` with
/// `has_stored_content = false` even if legacy `content_json` has not been scrubbed yet.
pub fn load_v2_by_ids(
    r: &mut impl Read,
    ids: &[String],
    visibility_mask: i64,
) -> Result<BTreeMap<String, StoredMessageV2>> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }

    let id_subquery = r.db().dialect().text_array(ids)?;
    let mut map: BTreeMap<String, StoredMessageV2> = BTreeMap::new();
    let rows = r.all(
        Query::select()
            .columns([
                "id",
                "text",
                "content_json",
                "kind",
                "actor_origin",
                "reply_to_message_id",
                "edited_at",
                "deleted_at",
                "delete_reason",
                "purged",
            ])
            .from("chan_messages")
            .and_where(Expr::col("id").in_subquery(id_subquery)),
        |row| {
            let id: String = row.get(0)?;
            let text: Option<String> = row.get(1)?;
            let content_json: Option<String> = row.get(2)?;
            let kind_raw: String = row.get(3)?;
            let origin_raw: String = row.get(4)?;
            let reply_to_message_id: Option<String> = row.get(5)?;
            let edited_at: Option<i64> = row.get(6)?;
            let deleted_at: Option<i64> = row.get(7)?;
            let delete_reason_raw: Option<String> = row.get(8)?;
            let purged: Option<i64> = row.get(9)?;
            let (content, has_stored_content) = if purged.is_some() {
                (MessageContent::plain(""), false)
            } else {
                match content_json.as_deref() {
                    Some(raw) if !raw.trim().is_empty() => {
                        match serde_json::from_str::<MessageContent>(raw) {
                            Ok(parsed) => (parsed, true),
                            Err(_) => (MessageContent::plain(text.unwrap_or_default()), false),
                        }
                    }
                    _ => (MessageContent::plain(text.unwrap_or_default()), false),
                }
            };
            Ok(StoredMessageV2 {
                id,
                content,
                has_stored_content,
                kind: MessageRowKind::parse(&kind_raw),
                actor_origin: parse_actor_origin(&origin_raw),
                reply_to_message_id,
                edited_at,
                deleted_at,
                delete_reason: delete_reason_raw.as_deref().map(parse_delete_reason),
                reactions: Vec::new(),
            })
        },
    )?;

    for item in rows {
        map.insert(item.id.clone(), item);
    }

    let json_ids = serde_json::to_string(ids)?;
    r.db().query(
        "WITH target_ids AS (
           SELECT value AS id FROM json_each(?1)
         ),
         scoped AS (
           SELECT r.*, m.created AS msg_created, row_number() OVER (PARTITION BY r.message_id, r.connection_id, r.actor_account_id, r.emoji
              ORDER BY (r.source_revision IS NOT NULL) DESC, r.source_revision DESC,
                       (r.time_source = 'observed' AND r.removed = 0 AND r.action_at <= m.created) ASC,
                       r.action_at DESC, r.removed DESC,
                       CASE r.origin WHEN 'automated' THEN 2 WHEN 'manual' THEN 1 ELSE 0 END DESC,
                       r.message_external_id DESC, r.message_source_id DESC) AS connection_rank
             FROM chan_message_reactions r
             JOIN target_ids t ON t.id = r.message_id
             JOIN chan_messages m ON m.id = r.message_id
             JOIN space_identities i ON i.space_id = m.space_id AND i.connection_id = r.connection_id
            WHERE (?2 = -1 OR (i.ordinal IS NOT NULL AND ((1 << i.ordinal) & ?2) <> 0))),
         ranked AS (
           SELECT r.*, row_number() OVER (PARTITION BY r.message_id, r.actor_account_id, r.emoji
              ORDER BY (r.time_source = 'observed' AND r.removed = 0 AND r.action_at <= r.msg_created) ASC,
                       r.action_at DESC, r.removed DESC,
                       CASE r.origin WHEN 'automated' THEN 2 WHEN 'manual' THEN 1 ELSE 0 END DESC,
                       r.message_external_id DESC, r.message_source_id DESC) AS rank
             FROM scoped r WHERE r.connection_rank = 1)
         SELECT r.message_id, r.actor_account_id, a.party_id,
                coalesce(nullif(a.display_name, ''), p.name, ''),
                r.emoji, r.emoji_json, r.origin, r.action_at, r.time_source, r.source_revision
           FROM ranked r
           JOIN accounts a ON a.id = r.actor_account_id
           LEFT JOIN parties p ON p.id = a.party_id
          WHERE r.rank = 1 AND r.removed = 0
          ORDER BY r.message_id, r.action_at, r.actor_account_id, r.emoji",
        &Values(vec![json_ids.into(), visibility_mask.into()]),
        &mut |row| {
            let msg_id: String = row.get(0)?;
            let emoji_key: String = row.get(4)?;
            let emoji_json: Option<String> = row.get(5)?;
            let emoji = emoji_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<EmojiRef>(s).ok());
            if let Some(entry) = map.get_mut(&msg_id) {
                entry.reactions.push(StoredReactionV2 {
                    actor_account_id: row.get(1)?,
                    actor_party_id: row.get(2)?,
                    actor_name: row.get(3)?,
                    emoji_key,
                    emoji,
                    origin: row.get(6)?,
                    at: row.get(7)?,
                    time_source: row.get(8)?,
                    revision: row.get(9)?,
                });
            }
            Ok(())
        },
    )?;

    Ok(map)
}

#[cfg(test)]
mod tests {
    use steve_channel_api::EmojiRef;

    use super::*;
    use crate::contract::channel_messages::incoming_reactions;
    use crate::{NoPublisher, Store};

    fn seed_reaction_test_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path().join("v2_rx.db"), NoPublisher).expect("open store");
        store
            .write_locked(|conn| {
                let tx = conn.unchecked_transaction()?;
                tx.execute(
                    "INSERT INTO workspaces (id, name, created) VALUES ('w1', 'Default', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO users (id, workspace_id, subject, name, role, created)
                     VALUES ('u1', 'w1', 's1', 'Owner', 'owner', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO parties (id, workspace_id, type, name, user_id, created_by, created, updated)
                     VALUES
                       ('p_me', 'w1', 'person', 'Me', 'u1', 'u1', 1, 1),
                       ('p_bob', 'w1', 'person', 'Bob', NULL, 'u1', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated)
                     VALUES
                       ('a_me', 'w1', 'feishu', 'feishu', 'p_me', 'personal', 'me', 'me', 'manual', 1, 1),
                       ('a_bob', 'w1', 'feishu', 'feishu', 'p_bob', 'personal', 'bob', 'bob', 'manual', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, config, created_by, created, updated)
                     VALUES ('c1', 'w1', 'a_me', 'ext_ws', 'none', '{}', 'u1', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated)
                     VALUES ('sp1', 'w1', 'feishu', 'c1', 'group', 'oc_1', 'Test Group', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO space_identities (space_id, connection_id, workspace_id, platform, joined)
                     VALUES ('sp1', 'c1', 'w1', 'feishu', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, sender_party_id, sender_account_id, text, status, created)
                     VALUES
                       ('m1', 'w1', 'sp1', 'om_mix_1', 'in', 'p_bob', 'a_bob', 'A', 'received', 10000),
                       ('m2', 'w1', 'sp1', 'om_mix_2', 'in', 'p_bob', 'a_bob', 'B', 'received', 20000),
                       ('m3', 'w1', 'sp1', 'om_mix_3', 'in', 'p_bob', 'a_bob', 'C', 'received', 30000),
                       ('m4', 'w1', 'sp1', 'om_mix_4', 'in', 'p_bob', 'a_bob', 'D', 'received', 40000)",
                    [],
                )?;
                tx.commit()?;
                Ok(())
            })
            .expect("seed reaction fixture");
        (dir, store)
    }

    #[derive(Debug)]
    struct RowSnapshot {
        message_ext_id: String,
        message_source_id: String,
        origin: String,
        removed: bool,
    }

    fn row_snapshot(store: &Store, message_id: &str, emoji: &str) -> Vec<RowSnapshot> {
        store
            .read(|r| -> Result<_> {
                let mut rows = Vec::new();
                r.db.query(
                    "SELECT message_external_id, message_source_id, origin, removed
                       FROM chan_message_reactions
                      WHERE message_id = ?1 AND emoji = ?2",
                    &Values(vec![message_id.into(), emoji.into()]),
                    &mut |row| {
                        rows.push(RowSnapshot {
                            message_ext_id: row.get(0)?,
                            message_source_id: row.get(1)?,
                            origin: row.get(2)?,
                            removed: row.get::<i64>(3)? != 0,
                        });
                        Ok(())
                    },
                )?;
                Ok(rows)
            })
            .expect("row snapshot")
    }

    #[test]
    fn upsert_v2_reaction_converges_mixed_locators_handles_clock_skew_and_folds_ties() {
        let (_dir, store) = seed_reaction_test_store();

        // 1. History (`om_mix_1`, `7715...001`) -> live source-only (`""`, `7715...001`) add/remove
        //    converges onto ONE physical row preserving `om_mix_1` + `7715...001`.
        store
            .write(|w| {
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c1",
                        space_ext_id: "oc_1",
                        message_ext_id: "om_mix_1",
                        message_source_id: "7715418368450999001",
                        message_id: Some("m1"),
                        actor_account_id: "a_bob",
                        emoji: &EmojiRef::unicode("👍"),
                        origin: "unknown",
                        removed: false,
                        at: 10000,
                        time_source: "observed",
                        revision: None,
                    },
                )?;
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c1",
                        space_ext_id: "oc_1",
                        message_ext_id: "",
                        message_source_id: "7715418368450999001",
                        message_id: Some("m1"),
                        actor_account_id: "a_bob",
                        emoji: &EmojiRef::unicode("👍"),
                        origin: "manual",
                        removed: true,
                        at: 10200,
                        time_source: "provider",
                        revision: None,
                    },
                )
            })
            .expect("forward convergence");
        let s1 = row_snapshot(&store, "m1", "👍");
        assert_eq!(s1.len(), 1, "expected 1 physical row, got {s1:?}");
        assert_eq!(s1[0].message_ext_id, "om_mix_1");
        assert_eq!(s1[0].message_source_id, "7715418368450999001");
        assert!(s1[0].removed);

        // 2. Reverse order: live source-only (`""`, `7715...002`) BEFORE history (`om_mix_2`, `7715...002`)
        //    AND clock skew (`19500 < 20000`) on removal -> converges to 1 row, removal survives.
        store
            .write(|w| {
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c1",
                        space_ext_id: "oc_1",
                        message_ext_id: "",
                        message_source_id: "7715418368450999002",
                        message_id: Some("m2"),
                        actor_account_id: "a_bob",
                        emoji: &EmojiRef::unicode("👌"),
                        origin: "manual",
                        removed: true,
                        at: 19500,
                        time_source: "provider",
                        revision: None,
                    },
                )?;
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c1",
                        space_ext_id: "oc_1",
                        message_ext_id: "om_mix_2",
                        message_source_id: "7715418368450999002",
                        message_id: Some("m2"),
                        actor_account_id: "a_bob",
                        emoji: &EmojiRef::unicode("👌"),
                        origin: "unknown",
                        removed: false,
                        at: 20000,
                        time_source: "observed",
                        revision: None,
                    },
                )
            })
            .expect("reverse + skew convergence");
        let s2 = row_snapshot(&store, "m2", "👌");
        assert_eq!(s2.len(), 1);
        assert_eq!(s2[0].message_ext_id, "om_mix_2");
        assert_eq!(s2[0].message_source_id, "7715418368450999002");
        assert!(
            s2[0].removed,
            "clock-skewed removal must beat history baseline"
        );

        // 3. History baseline first, then clock-skewed live removal (`29500 < 30000`).
        store
            .write(|w| {
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c1",
                        space_ext_id: "oc_1",
                        message_ext_id: "om_mix_3",
                        message_source_id: "7715418368450999003",
                        message_id: Some("m3"),
                        actor_account_id: "a_bob",
                        emoji: &EmojiRef::unicode("👌"),
                        origin: "unknown",
                        removed: false,
                        at: 30000,
                        time_source: "observed",
                        revision: None,
                    },
                )?;
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c1",
                        space_ext_id: "oc_1",
                        message_ext_id: "",
                        message_source_id: "7715418368450999003",
                        message_id: Some("m3"),
                        actor_account_id: "a_bob",
                        emoji: &EmojiRef::unicode("👌"),
                        origin: "manual",
                        removed: true,
                        at: 29500,
                        time_source: "provider",
                        revision: None,
                    },
                )
            })
            .expect("forward skew removal");
        let s3 = row_snapshot(&store, "m3", "👌");
        assert_eq!(s3.len(), 1);
        assert!(s3[0].removed);

        // 4. Two pre-existing raw rows at equal `action_at`, `removed = 0` (`automated` vs `unknown`):
        //    readers must deterministically pick `automated`, and `upsert_v2_reaction` collapses them
        //    into 1 canonical row.
        let ej = serde_json::to_string(&EmojiRef::unicode("👀")).unwrap();
        store
            .write_locked(|conn| {
                conn.execute(
                    "INSERT INTO chan_message_reactions (
                        workspace_id, connection_id, space_external_id, message_external_id,
                        message_source_id, message_id, actor_account_id, emoji, emoji_json,
                        origin, removed, action_at, time_source, source_revision
                     ) VALUES
                        ('w1', 'c1', 'oc_1', '', '7715418368450999004', 'm4', 'a_bob', '👀', ?1, 'unknown', 0, 40500, 'provider', NULL),
                        ('w1', 'c1', 'oc_1', 'om_mix_4', '', 'm4', 'a_bob', '👀', ?1, 'automated', 0, 40500, 'provider', NULL)",
                    [&ej],
                )?;
                Ok(())
            })
            .expect("seed equal-ts mixed rows");
        let loaded = store
            .read(|r| load_v2_by_ids(r, &[String::from("m4")], -1))
            .expect("load_v2_by_ids");
        assert_eq!(loaded["m4"].reactions.len(), 1);
        assert_eq!(loaded["m4"].reactions[0].origin, "automated");

        let vis = store
            .read(|r| incoming_reactions::list_visible(r, "m4", -1))
            .expect("list_visible");
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].origin, "automated");

        let batch = store
            .read(|r| incoming_reactions::list_for_messages(r, &[String::from("m4")], -1))
            .expect("list_for_messages");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].1.origin, "automated");

        store
            .write(|w| {
                upsert_v2_reaction(
                    w,
                    &UpsertReactionV2 {
                        ws: "w1",
                        conn: "c1",
                        space_ext_id: "oc_1",
                        message_ext_id: "",
                        message_source_id: "7715418368450999004",
                        message_id: Some("m4"),
                        actor_account_id: "a_bob",
                        emoji: &EmojiRef::unicode("👀"),
                        origin: "unknown",
                        removed: false,
                        at: 40500,
                        time_source: "provider",
                        revision: None,
                    },
                )
            })
            .expect("collapse mixed rows");
        let s4 = row_snapshot(&store, "m4", "👀");
        assert_eq!(s4.len(), 1, "must collapse 2 sibling rows to 1: {s4:?}");
        assert_eq!(s4[0].message_ext_id, "om_mix_4");
        assert_eq!(s4[0].message_source_id, "7715418368450999004");
        assert_eq!(s4[0].origin, "automated");
    }
}
