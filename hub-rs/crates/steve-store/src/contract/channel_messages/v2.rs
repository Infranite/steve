//! Strongly-typed `channel.v2` persistence for `chan_messages` and `chan_message_reactions`:
//! three-layer [`MessageContent`], message kind (`message` vs `system_notice`), [`ActorOrigin`],
//! durable `reply_to_message_id` resolution (supporting both `platform_id` and `source_id`),
//! edit/delete lifecycle mutations, and unified inbound+outbound structured [`EmojiRef`] reactions.

use std::collections::BTreeMap;

use sea_query::{Expr, ExprTrait, OnConflict, Query, Values};
use steve_channel_api::{ActorOrigin, DeleteReason, EmojiRef, MessageContent, MessageLocator};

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
    super::emit(w, ws, space_id, &id);
    Ok(Some(V2DeleteOutcome {
        id,
        space_id: space_id.to_owned(),
        deleted_at,
        reason,
    }))
}

/// Stores a `channel.v2` reaction (or removal tombstone) with structured `emoji_json` alongside
/// the canonical deduplication `emoji` key, preserving monotonic producer ordering matching
/// [`super::incoming_reactions::upsert`].
pub fn upsert_v2_reaction(w: &mut W<'_>, r: &UpsertReactionV2<'_>) -> Result<()> {
    let emoji_key = emoji_storage_key(r.emoji);
    let emoji_json = serde_json::to_string(r.emoji)?;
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
            source_revision = excluded.source_revision
         WHERE (
                excluded.source_revision IS NOT NULL
                AND (
                    chan_message_reactions.source_revision IS NULL
                    OR excluded.source_revision > chan_message_reactions.source_revision
                )
            )
            OR (
                excluded.source_revision IS NULL
                AND chan_message_reactions.source_revision IS NULL
                AND (
                    excluded.action_at > chan_message_reactions.action_at
                    OR (
                        excluded.action_at = chan_message_reactions.action_at
                        AND (
                            excluded.removed > chan_message_reactions.removed
                            OR (
                                excluded.removed = chan_message_reactions.removed
                                AND excluded.origin NOT IN ('manual', 'unknown')
                            )
                        )
                    )
                )
            )",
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
           SELECT r.*, row_number() OVER (PARTITION BY r.message_id, r.connection_id, r.actor_account_id, r.emoji
              ORDER BY (r.source_revision IS NOT NULL) DESC, r.source_revision DESC,
                       r.action_at DESC, r.removed DESC, (r.origin <> 'manual') DESC) AS connection_rank
             FROM chan_message_reactions r
             JOIN target_ids t ON t.id = r.message_id
             JOIN chan_messages m ON m.id = r.message_id
             JOIN space_identities i ON i.space_id = m.space_id AND i.connection_id = r.connection_id
            WHERE (?2 = -1 OR (i.ordinal IS NOT NULL AND ((1 << i.ordinal) & ?2) <> 0))),
         ranked AS (
           SELECT r.*, row_number() OVER (PARTITION BY r.message_id, r.actor_account_id, r.emoji
              ORDER BY r.action_at DESC, r.removed DESC, (r.origin <> 'manual') DESC) AS rank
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
