//! Conversation list projections and per-user read state.

use std::collections::HashMap;

use sea_query::{Expr, ExprTrait, Func, JoinType, OnConflict, Order, Query, Values};
use serde::Serialize;

use crate::contract::Row;
use crate::{Read, Result, W};

/// Non-search conversation list CTEs (`filter.search.is_empty()`).
///
/// Materializes per-space message aggregates and candidate active spaces once, uses `count(*)
/// OVER()` for total count, and defers `preview_id` / `msg_preview_id` lookups until after
/// `LIMIT`/`OFFSET` paging. The `m.status IN ('sent', 'draft')` predicate lets SQLite choose the
/// `chan_messages_space_out_replied` partial index for `state=replied`.
const LIST_NOSEARCH_CTE: &str = "WITH grouped AS MATERIALIZED (
       SELECT space, count(*) AS n, max(created) AS last
       FROM messages
       WHERE workspace_id = ?1 AND space >= 'chan:' AND space < 'chan;'
       GROUP BY space
     ), candidates AS MATERIALIZED (
       SELECT s.id, g.space AS conv, coalesce(g.n, 0) AS n, g.last AS conv_last,
         (SELECT m.created FROM chan_messages m WHERE m.space_id = s.id
           ORDER BY m.created DESC, m.id DESC LIMIT 1) AS chan_last,
         coalesce(p.closed, 0) AS closed, p.read_up_to
       FROM spaces s
       LEFT JOIN grouped g ON g.space = 'chan:' || s.id
       LEFT JOIN conversation_preferences p
         ON p.workspace_id = ?1 AND p.user_id = ?2 AND p.space_id = s.id
       WHERE s.workspace_id = ?1
         AND (?3 = -1 OR coalesce(p.closed, 0) = ?3)
         AND (?6 = '' OR EXISTS (SELECT 1 FROM space_identities li
           WHERE li.space_id = s.id AND li.connection_id = ?6 AND li.left_at IS NULL))
         AND (?7 = 0 OR EXISTS (SELECT 1 FROM chan_messages m
           WHERE m.workspace_id = ?1 AND m.space_id = s.id
             AND m.direction = 'out' AND m.status IN ('sent', 'draft')
             AND (m.status = 'sent' OR (m.status = 'draft' AND EXISTS (
               SELECT 1 FROM decisions d
               WHERE d.id = m.decision_id AND d.workspace_id = ?1
                 AND d.kind = 'approve' AND d.status = 'open'
                 AND d.subject_type = 'chan_message' AND d.subject_id = m.id)))))
     ), active AS MATERIALIZED (
       SELECT id, conv, n,
         max(coalesce(conv_last, 0), coalesce(chan_last, 0)) AS last,
         CASE WHEN chan_last IS NOT NULL THEN 1 ELSE 0 END AS has_chan,
         closed, read_up_to
       FROM candidates
       WHERE conv IS NOT NULL OR chan_last IS NOT NULL
     )";

const LIST_NOSEARCH_PAGE: &str =
    ", paged AS MATERIALIZED (
       SELECT id, conv, n, last, has_chan, closed, read_up_to,
         count(*) OVER() AS total_rows
       FROM active
       ORDER BY last DESC, ('chan:' || id) ASC
       LIMIT ?4 OFFSET ?5
     ), with_preview AS MATERIALIZED (
       SELECT pg.*,
         CASE WHEN pg.has_chan = 1 THEN (
           SELECT m.id FROM chan_messages m
           WHERE m.space_id = pg.id AND (m.direction = 'in' OR m.status = 'sent') AND m.purged IS NULL
           ORDER BY m.created DESC, m.id DESC LIMIT 1
         ) END AS preview_id,
         CASE WHEN pg.conv IS NOT NULL AND pg.has_chan = 0 THEN (
           SELECT m.id FROM messages m
           WHERE m.workspace_id = ?1 AND m.space = pg.conv
             AND (m.author = 'me' OR (json_valid(m.meta) AND json_extract(m.meta, '$.chan_out.status') = 'sent'))
           ORDER BY m.created DESC, m.id DESC LIMIT 1
         ) END AS msg_preview_id
       FROM paged pg
     )
     SELECT wp.id, wp.n, wp.last, wp.closed,
       CASE WHEN wp.preview_id IS NOT NULL THEN coalesce(pm.text, '')
         WHEN wp.has_chan = 1 THEN ''
         WHEN wp.msg_preview_id IS NOT NULL THEN coalesce(mm.text, '')
         ELSE '' END AS last_text,
       wp.read_up_to,
       CASE WHEN wp.preview_id IS NOT NULL THEN 'chan'
         WHEN wp.has_chan = 1 THEN 'none'
         WHEN wp.msg_preview_id IS NOT NULL THEN 'msg'
         ELSE 'none' END AS preview_kind,
       pm.direction AS preview_dir,
       pm.sender_party_id AS preview_party_id,
       pm.sender_account_id AS preview_account_id,
       coalesce(pm.on_behalf, 'none') AS preview_on_behalf,
       pm.persona_id AS preview_persona_id,
       mm.author AS msg_author,
       CASE WHEN json_valid(mm.meta) AND json_type(mm.meta, '$.chan.party') = 'text'
         THEN nullif(json_extract(mm.meta, '$.chan.party'), '') END AS msg_chan_party,
       CASE WHEN json_valid(mm.meta) AND json_type(mm.meta, '$.chan') = 'object'
         THEN 1 ELSE 0 END AS msg_has_chan,
       wp.total_rows,
       coalesce(pm.kind, 'message') AS preview_msg_kind,
       coalesce(pm.actor_origin, 'unknown') AS preview_actor_origin,
       pm.content_json AS preview_content_json
     FROM with_preview wp
     LEFT JOIN chan_messages pm ON pm.id = wp.preview_id
     LEFT JOIN messages mm ON mm.id = wp.msg_preview_id
     ORDER BY wp.last DESC, ('chan:' || wp.id) ASC";

/// Search conversation list CTEs (`!filter.search.is_empty()`).
///
/// Pre-computes active previews once per active space and deduplicates connection platform
/// lookups via `conn_platform` (eliminating repeated `space_identities` probes per space).
const LIST_SEARCH_CTE: &str =
    "WITH grouped AS MATERIALIZED (
       SELECT space, count(*) AS n, max(created) AS last
       FROM messages
       WHERE workspace_id = ?1 AND space >= 'chan:' AND space < 'chan;'
       GROUP BY space
     ), base AS MATERIALIZED (
       SELECT s.id, s.name, s.system_id, s.connection_id,
         g.space AS conv, coalesce(g.n, 0) AS n, g.last AS conv_last,
         (SELECT m.created FROM chan_messages m WHERE m.space_id = s.id
           ORDER BY m.created DESC, m.id DESC LIMIT 1) AS chan_last,
         coalesce(p.closed, 0) AS closed, p.read_up_to
       FROM spaces s
       LEFT JOIN grouped g ON g.space = 'chan:' || s.id
       LEFT JOIN conversation_preferences p
         ON p.workspace_id = ?1 AND p.user_id = ?2 AND p.space_id = s.id
       WHERE s.workspace_id = ?1
         AND (?3 = -1 OR coalesce(p.closed, 0) = ?3)
         AND (?7 = '' OR EXISTS (SELECT 1 FROM space_identities li
           WHERE li.space_id = s.id AND li.connection_id = ?7 AND li.left_at IS NULL))
         AND (?8 = 0 OR EXISTS (SELECT 1 FROM chan_messages m
           WHERE m.workspace_id = ?1 AND m.space_id = s.id
             AND m.direction = 'out' AND m.status IN ('sent', 'draft')
             AND (m.status = 'sent' OR (m.status = 'draft' AND EXISTS (
               SELECT 1 FROM decisions d
               WHERE d.id = m.decision_id AND d.workspace_id = ?1
                 AND d.kind = 'approve' AND d.status = 'open'
                 AND d.subject_type = 'chan_message' AND d.subject_id = m.id)))))
     ), active AS MATERIALIZED (
       SELECT b.id, b.name, b.system_id, b.connection_id, b.conv, b.n,
         max(coalesce(b.conv_last, 0), coalesce(b.chan_last, 0)) AS last,
         CASE WHEN b.chan_last IS NOT NULL THEN 1 ELSE 0 END AS has_chan,
         b.closed, b.read_up_to,
         CASE WHEN b.chan_last IS NOT NULL THEN (
           SELECT m.id FROM chan_messages m
           WHERE m.space_id = b.id AND (m.direction = 'in' OR m.status = 'sent') AND m.purged IS NULL
           ORDER BY m.created DESC, m.id DESC LIMIT 1
         ) END AS preview_id,
         CASE WHEN b.conv IS NOT NULL AND b.chan_last IS NULL THEN (
           SELECT m.id FROM messages m
           WHERE m.workspace_id = ?1 AND m.space = b.conv
             AND (m.author = 'me' OR (json_valid(m.meta) AND json_extract(m.meta, '$.chan_out.status') = 'sent'))
           ORDER BY m.created DESC, m.id DESC LIMIT 1
         ) END AS msg_preview_id
       FROM base b
       WHERE b.conv IS NOT NULL OR b.chan_last IS NOT NULL
     ), conn_platform AS MATERIALIZED (
       SELECT dc.connection_id,
         coalesce(
           CASE WHEN json_valid(cn.config) AND json_type(cn.config, '$.platform') = 'text'
             THEN nullif(json_extract(cn.config, '$.platform'), '') END,
           (SELECT si.platform FROM space_identities si
             WHERE si.connection_id = dc.connection_id AND si.platform IS NOT NULL LIMIT 1)
         ) AS known_platform
       FROM (SELECT DISTINCT connection_id FROM active WHERE connection_id <> '') dc
       LEFT JOIN connections cn ON cn.id = dc.connection_id AND cn.workspace_id = ?1
     ), resolved AS (
       SELECT a.id, 'chan:' || a.id AS space, a.n, a.last, a.closed, a.read_up_to, a.name,
         CASE WHEN cp.known_platform IS NOT NULL AND EXISTS (
           SELECT 1 FROM json_each(?9) ks WHERE ks.value = cp.known_platform
         ) THEN cp.known_platform ELSE a.system_id END AS eff_system,
         CASE WHEN a.preview_id IS NOT NULL THEN coalesce(pm.text, '')
           WHEN a.has_chan = 1 THEN ''
           WHEN a.msg_preview_id IS NOT NULL THEN coalesce(mm.text, '')
           ELSE '' END AS last_text,
         CASE WHEN a.preview_id IS NOT NULL THEN 'chan'
           WHEN a.has_chan = 1 THEN 'none'
           WHEN a.msg_preview_id IS NOT NULL THEN 'msg'
           ELSE 'none' END AS preview_kind,
         pm.direction AS preview_dir,
         pm.sender_party_id AS preview_party_id,
         pm.sender_account_id AS preview_account_id,
         coalesce(pm.on_behalf, 'none') AS preview_on_behalf,
         pm.persona_id AS preview_persona_id,
         mm.author AS msg_author,
         CASE WHEN json_valid(mm.meta) AND json_type(mm.meta, '$.chan.party') = 'text'
           THEN nullif(json_extract(mm.meta, '$.chan.party'), '') END AS msg_chan_party,
         CASE WHEN json_valid(mm.meta) AND json_type(mm.meta, '$.chan') = 'object'
           THEN 1 ELSE 0 END AS msg_has_chan,
         coalesce(pm.kind, 'message') AS preview_msg_kind,
         coalesce(pm.actor_origin, 'unknown') AS preview_actor_origin,
         pm.content_json AS preview_content_json
       FROM active a
       LEFT JOIN chan_messages pm ON pm.id = a.preview_id
       LEFT JOIN messages mm ON mm.id = a.msg_preview_id
       LEFT JOIN conn_platform cp ON cp.connection_id = a.connection_id
     ), filtered AS MATERIALIZED (
       SELECT id, space, n, last, closed, last_text, read_up_to,
         preview_kind, preview_dir, preview_party_id, preview_account_id,
         preview_on_behalf, preview_persona_id, msg_author, msg_chan_party, msg_has_chan,
         preview_msg_kind, preview_actor_origin, preview_content_json
       FROM resolved
       WHERE (
         ?4 = ''
         OR instr(lower(coalesce(name, '') || ' ' || coalesce(last_text, '')), lower(?4)) > 0
         OR EXISTS (SELECT 1 FROM json_each(?10) ps WHERE ps.value = eff_system)
         OR (
           NOT EXISTS (SELECT 1 FROM json_each(?9) ks WHERE ks.value = eff_system)
           AND instr(lower(eff_system), lower(?4)) > 0
         )
       )
     )";

const ATTENTION: &str =
        "SELECT s.id,s.kind,p.read_up_to FROM spaces s
         LEFT JOIN conversation_preferences p ON p.workspace_id=s.workspace_id AND p.user_id=?2 AND p.space_id=s.id
         LEFT JOIN space_prefs pref ON pref.space_id=s.id AND pref.workspace_id=s.workspace_id
         WHERE s.workspace_id=?1 AND s.status='active' AND coalesce(p.closed,0)=0
           AND coalesce(pref.attention,'realtime')<>'blocked'
           AND EXISTS (SELECT 1 FROM space_identities si JOIN connections cn ON cn.id=si.connection_id
             WHERE si.space_id=s.id AND si.left_at IS NULL AND cn.workspace_id=?1
               AND cn.status IN ('ok','error') AND EXISTS(SELECT 1 FROM json_each(cn.caps) cap WHERE cap.value='msg.receive')
               AND (si.owner_user IS NULL OR si.owner_user=?2))";

pub struct Filter<'a> {
    pub workspace: &'a str,
    pub user: &'a str,
    pub closed: Option<bool>,
    pub replied: bool,
    pub search: &'a str,
    pub connection: &'a str,
    pub known_systems: &'a [String],
    pub provider_systems: &'a [String],
    pub limit: Option<i64>,
    pub offset: i64,
}

/// Source of the conversation row's latest visible preview message, carrying the stored sender
/// identifiers so the channel service can resolve platform-agnostic authorship (`me` / `steve` /
/// `other`) and display name without assuming inbound messages belong to the viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewSource {
    /// No visible non-purged preview exists (e.g. purged history or unsent drafts only).
    None,
    /// Latest visible `chan_messages` row (`direction = 'in'` or `status = 'sent'`).
    Channel {
        direction: String,
        sender_party_id: Option<String>,
        sender_account_id: Option<String>,
        on_behalf: String,
        persona_id: Option<String>,
        msg_kind: String,
        actor_origin: String,
        content_json: Option<String>,
    },
    /// Fallback when a conversation has rows only in `messages` and none in `chan_messages`.
    ThreadMessage {
        author: String,
        has_chan_meta: bool,
        chan_party_id: Option<String>,
    },
}

pub struct Conversation {
    pub id: String,
    pub count: i64,
    pub last: i64,
    pub closed: bool,
    pub text: String,
    pub preview: PreviewSource,
    pub read_up_to: Option<i64>,
}

pub struct Page {
    pub total: i64,
    pub rows: Vec<Conversation>,
}

#[derive(Serialize)]
struct UnseenTarget<'a> {
    id: &'a str,
    since: i64,
}

fn decode_conversation_row(row: &Row<'_>) -> Result<(Conversation, i64)> {
    let preview_kind: String = row.get(6)?;
    let preview = match preview_kind.as_str() {
        "chan" => PreviewSource::Channel {
            direction: row.get::<Option<String>>(7)?.unwrap_or_default(),
            sender_party_id: row.get(8)?,
            sender_account_id: row.get(9)?,
            on_behalf: row
                .get::<Option<String>>(10)?
                .unwrap_or_else(|| "none".into()),
            persona_id: row.get(11)?,
            msg_kind: row
                .get::<Option<String>>(16)?
                .unwrap_or_else(|| "message".into()),
            actor_origin: row
                .get::<Option<String>>(17)?
                .unwrap_or_else(|| "unknown".into()),
            content_json: row.get(18)?,
        },
        "msg" => PreviewSource::ThreadMessage {
            author: row.get::<Option<String>>(12)?.unwrap_or_default(),
            has_chan_meta: row.get::<Option<i64>>(14)?.unwrap_or(0) != 0,
            chan_party_id: row.get(13)?,
        },
        _ => PreviewSource::None,
    };
    let total: i64 = row.get(15)?;
    Ok((
        Conversation {
            id: row.get(0)?,
            count: row.get(1)?,
            last: row.get(2)?,
            closed: row.get::<i64>(3)? != 0,
            text: row.get(4)?,
            preview,
            read_up_to: row.get(5)?,
        },
        total,
    ))
}

pub fn list(r: &mut impl Read, filter: &Filter<'_>) -> Result<Page> {
    let closed_arg = filter.closed.map_or(-1, i64::from);
    let limit_arg = filter.limit.unwrap_or(-1);
    let replied_arg = i64::from(filter.replied);

    let (page_sql, count_sql, args) = if filter.search.is_empty() {
        (
            format!("{LIST_NOSEARCH_CTE} {LIST_NOSEARCH_PAGE}"),
            format!("{LIST_NOSEARCH_CTE} SELECT count(*) FROM active"),
            vec![
                filter.workspace.into(),
                filter.user.into(),
                closed_arg.into(),
                limit_arg.into(),
                filter.offset.into(),
                filter.connection.into(),
                replied_arg.into(),
            ],
        )
    } else {
        let known = serde_json::to_string(filter.known_systems).unwrap_or_else(|_| "[]".into());
        let providers =
            serde_json::to_string(filter.provider_systems).unwrap_or_else(|_| "[]".into());
        (
            format!(
                "{LIST_SEARCH_CTE}
                 SELECT id, n, last, closed, coalesce(last_text, ''), read_up_to,
                   preview_kind, preview_dir, preview_party_id, preview_account_id,
                   preview_on_behalf, preview_persona_id, msg_author, msg_chan_party,
                   msg_has_chan, count(*) OVER() AS total_rows,
                   preview_msg_kind, preview_actor_origin, preview_content_json
                 FROM filtered
                 ORDER BY last DESC, space ASC
                 LIMIT ?5 OFFSET ?6"
            ),
            format!("{LIST_SEARCH_CTE} SELECT count(*) FROM filtered"),
            vec![
                filter.workspace.into(),
                filter.user.into(),
                closed_arg.into(),
                filter.search.into(),
                limit_arg.into(),
                filter.offset.into(),
                filter.connection.into(),
                replied_arg.into(),
                known.into(),
                providers.into(),
            ],
        )
    };

    let mut total = 0;
    let mut rows = Vec::new();
    r.db().query(&page_sql, &Values(args.clone()), &mut |row| {
        let (conv, row_total) = decode_conversation_row(row)?;
        total = row_total;
        rows.push(conv);
        Ok(())
    })?;

    // `count(*) OVER()` yields zero rows when `OFFSET` reaches past the end or `LIMIT 0` is used.
    if rows.is_empty() && (filter.offset > 0 || filter.limit == Some(0)) {
        r.db().query(&count_sql, &Values(args), &mut |row| {
            total = row.get(0)?;
            Ok(())
        })?;
    }

    Ok(Page { total, rows })
}

/// Whether `account_id` belongs to a personal connection owned by `user` observing `space_id`.
pub fn is_viewer_space_account(
    r: &mut impl Read,
    ws: &str,
    space_id: &str,
    user: &str,
    account_id: &str,
) -> Result<bool> {
    Ok(r.one(
        Query::select()
            .expr(Expr::cust("1"))
            .from_as("space_identities", "si")
            .join_as(
                JoinType::InnerJoin,
                "connections",
                "cn",
                Expr::col(("cn", "id")).equals(("si", "connection_id")),
            )
            .and_where(Expr::col(("si", "workspace_id")).eq(ws))
            .and_where(Expr::col(("si", "space_id")).eq(space_id))
            .and_where(Expr::col(("si", "owner_user")).eq(user))
            .and_where(Expr::col(("cn", "workspace_id")).eq(ws))
            .and_where(Expr::col(("cn", "account_id")).eq(account_id))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}

pub struct OpenSpace {
    pub id: String,
    pub kind: String,
    pub read_up_to: Option<i64>,
}

pub fn attention_spaces(r: &mut impl Read, ws: &str, user: &str) -> Result<Vec<OpenSpace>> {
    let mut rows = Vec::new();
    r.db().query(
        ATTENTION,
        &Values(vec![ws.into(), user.into()]),
        &mut |row| {
            rows.push(OpenSpace {
                id: row.get(0)?,
                kind: row.get(1)?,
                read_up_to: row.get(2)?,
            });
            Ok(())
        },
    )?;
    Ok(rows)
}

pub fn channel_spaces(
    r: &mut impl Read,
    ws: &str,
    user: &str,
    connection: &str,
) -> Result<Vec<(String, Option<i64>)>> {
    let mut rows = Vec::new();
    r.db().query(
        "SELECT s.id, p.read_up_to FROM spaces s
           LEFT JOIN conversation_preferences p ON p.workspace_id = s.workspace_id
               AND p.user_id = ?2 AND p.space_id = s.id
          WHERE s.workspace_id = ?1 AND coalesce(p.closed, 0) = 0
            AND EXISTS (SELECT 1 FROM space_identities li
              WHERE li.space_id = s.id AND li.connection_id = ?3 AND li.left_at IS NULL)
            AND (EXISTS (SELECT 1 FROM messages x WHERE x.workspace_id = ?1 AND x.space = 'chan:' || s.id)
              OR EXISTS (SELECT 1 FROM chan_messages m WHERE m.space_id = s.id))",
        &Values(vec![ws.into(), user.into(), connection.into()]),
        &mut |row| {
            rows.push((row.get(0)?, row.get(1)?));
            Ok(())
        },
    )?;
    Ok(rows)
}

pub fn has_history(r: &mut impl Read, ws: &str, space: &str, conversation: &str) -> Result<bool> {
    if r.one(
        Query::select()
            .column("id")
            .from("messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("space").eq(conversation))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some()
    {
        return Ok(true);
    }
    Ok(r.one(
        Query::select()
            .column("id")
            .from("chan_messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("space_id").eq(space))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}

pub fn set_closed(w: &mut W<'_>, ws: &str, user: &str, space: &str, closed: bool) -> Result<()> {
    w.exec(
        Query::insert()
            .into_table("conversation_preferences")
            .columns(["workspace_id", "user_id", "space_id", "closed"])
            .values_panic([
                ws.into(),
                user.into(),
                space.into(),
                i64::from(closed).into(),
            ])
            .on_conflict(
                OnConflict::columns(["workspace_id", "user_id", "space_id"])
                    .update_column("closed")
                    .to_owned(),
            ),
    )?;
    Ok(())
}

pub fn advance_read(w: &mut W<'_>, ws: &str, user: &str, space: &str, at: i64) -> Result<()> {
    let current = Expr::col(("conversation_preferences", "read_up_to"));
    let existing: Expr = Func::coalesce([current, Expr::Constant(0_i64.into())]).into();
    w.exec(
        Query::insert()
            .into_table("conversation_preferences")
            .columns(["workspace_id", "user_id", "space_id", "read_up_to"])
            .values_panic([ws.into(), user.into(), space.into(), at.into()])
            .on_conflict(
                OnConflict::columns(["workspace_id", "user_id", "space_id"])
                    .value(
                        "read_up_to",
                        Expr::case(existing.clone().gte(at), existing).finally(at),
                    )
                    .to_owned(),
            ),
    )?;
    Ok(())
}

/// Shared SQL literal predicate defining which `chan_messages` rows (aliased `m`) count as
/// unseen/unread: live inbound (`history IS NULL`), gap-repair backfill (`'backfill'`), and
/// delayed delivery (`'late'`). Pre-watermark `'before'` imports and unknown non-live markers
/// stay excluded.
///
/// Emitted as SQL literals (never bound `?` parameters) with the exact value order of migration
/// 168's partial covering index `chan_messages_space_in_unseen` so SQLite's planner matches the
/// partial index `WHERE` clause across `count_unseen`, `latest_unseen`, and `count_unseen_batch`.
macro_rules! unseen_predicate_m {
    () => {
        "m.direction = 'in' AND (m.history IS NULL OR m.history IN ('backfill', 'late'))"
    };
}

/// Shared literal predicate exposed under `testkit` so index tests can verify `sqlite_master` DDL
/// matches production unseen queries without drift.
#[cfg(feature = "testkit")]
pub const UNSEEN_PREDICATE_M_SQL: &str = unseen_predicate_m!();

fn unseen(space: &str, user: &str, since: i64) -> sea_query::SelectStatement {
    let own = Query::select()
        .column("id")
        .from("parties")
        .and_where(Expr::col("id").equals(("m", "sender_party_id")))
        .and_where(Expr::col("user_id").eq(user))
        .take();
    Query::select()
        .from_as("chan_messages", "m")
        .and_where(Expr::col(("m", "space_id")).eq(space))
        .and_where(Expr::cust(unseen_predicate_m!()))
        .and_where(Expr::col(("m", "created")).gt(since))
        .and_where(Expr::exists(own).not())
        .take()
}

fn count_unseen_stmt(space: &str, user: &str, since: i64, cap: u64) -> sea_query::SelectStatement {
    let limited = unseen(space, user, since)
        .column(("m", "id"))
        .limit(cap)
        .take();
    Query::select()
        .expr(Func::count(Expr::col(("limited", "id"))))
        .from_subquery(limited, "limited")
        .take()
}

pub fn count_unseen(
    r: &mut impl Read,
    space: &str,
    user: &str,
    since: i64,
    cap: u64,
) -> Result<i64> {
    Ok(r.one(&count_unseen_stmt(space, user, since, cap), |row| {
        row.get(0)
    })?
    .unwrap_or_default())
}

const COUNT_UNSEEN_BATCH_SQL: &str = concat!(
    "WITH own_parties AS MATERIALIZED (
           SELECT id FROM parties
           WHERE workspace_id = ?2 AND user_id = ?3
         ), targets AS (
           SELECT json_extract(value, '$.id') AS space_id,
                  json_extract(value, '$.since') AS since
           FROM json_each(?1)
         )
         SELECT t.space_id,
           (SELECT count(*) FROM (
             SELECT 1 FROM chan_messages m
             WHERE m.space_id = t.space_id
               AND ",
    unseen_predicate_m!(),
    "
               AND m.created > t.since
               AND (m.sender_party_id IS NULL
                    OR NOT EXISTS (SELECT 1 FROM own_parties op WHERE op.id = m.sender_party_id))
             LIMIT ?4
           )) AS unread
         FROM targets t"
);

/// Counts eligible incoming unseen messages (live `history IS NULL`, gap-repair `'backfill'`, and
/// `'late'` arrivals, excluding pre-watermark `'before'` imports) from other senders newer than
/// each target space's `since` watermark, capped independently at `cap` per space, in a single
/// batched query.
///
/// NOTE: Uses SQLite `json_each`; keep aligned with the raw SQLite query pattern in [`list`].
pub fn count_unseen_batch(
    r: &mut impl Read,
    ws: &str,
    user: &str,
    targets: &[(&str, i64)],
    cap: u64,
) -> Result<HashMap<String, i64>> {
    if targets.is_empty() {
        return Ok(HashMap::new());
    }
    let payload: Vec<UnseenTarget<'_>> = targets
        .iter()
        .map(|&(id, since)| UnseenTarget { id, since })
        .collect();
    let encoded = serde_json::to_string(&payload).unwrap_or_else(|_| "[]".into());
    let cap_i64 = i64::try_from(cap).unwrap_or(i64::MAX);
    let mut out = HashMap::with_capacity(targets.len());
    r.db().query(
        COUNT_UNSEEN_BATCH_SQL,
        &Values(vec![encoded.into(), ws.into(), user.into(), cap_i64.into()]),
        &mut |row| {
            let space_id: String = row.get(0)?;
            let unread: i64 = row.get(1)?;
            out.insert(space_id, unread);
            Ok(())
        },
    )?;
    Ok(out)
}

fn latest_unseen_stmt(space: &str, user: &str, since: i64) -> sea_query::SelectStatement {
    unseen(space, user, since)
        .columns([("m", "id"), ("m", "created")])
        .order_by_columns([(("m", "created"), Order::Desc), (("m", "id"), Order::Desc)])
        .limit(1)
        .take()
}

pub fn latest_unseen(
    r: &mut impl Read,
    space: &str,
    user: &str,
    since: i64,
) -> Result<Option<(String, i64)>> {
    r.one(&latest_unseen_stmt(space, user, since), |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
}

/// Returns `(count_unseen_sql, latest_unseen_sql, count_unseen_batch_sql)` exactly as rendered
/// for SQLite by [`count_unseen`], [`latest_unseen`], and [`count_unseen_batch`].
#[cfg(feature = "testkit")]
pub fn unseen_queries_sql_for_test() -> (String, String, &'static str) {
    use crate::contract::backend::Dialect;

    let (count_sql, _) = Dialect::Sqlite
        .render(&count_unseen_stmt("sp", "usr", 0, 100))
        .expect("render count_unseen");
    let (latest_sql, _) = Dialect::Sqlite
        .render(&latest_unseen_stmt("sp", "usr", 0))
        .expect("render latest_unseen");
    (count_sql, latest_sql, COUNT_UNSEEN_BATCH_SQL)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use rusqlite::Connection;
    use sea_query::Values;

    use super::*;
    use crate::contract::backend::{Backend, Dialect};
    use crate::contract::{R, Row};
    use crate::{NoPublisher, Store};

    // Scale mirrors the production conversation-list regression report (#994): ~380 spaces,
    // ~250 active on the primary connection, and ~65k channel messages.
    const SPACE_COUNT: usize = 380;
    const PRIMARY_CONN_SPACES: usize = 253;
    const CHAN_MESSAGE_COUNT: usize = 65_000;
    const THREAD_MESSAGE_COUNT: usize = 400;
    const NOISE_MAIN_MESSAGES: usize = 1_500;
    const PAGE_SIZE: i64 = 50;
    const UNREAD_CAP: u64 = 100;
    const REPLIED_SENT_SPACES: usize = 4;
    const REPLIED_DRAFT_OPEN_SPACES: usize = 2;

    // Query-count and SQLite VM-step budgets derived from structural row counts rather than
    // wall-clock timing or total `chan_messages` count (except per-page capped unseen scans).
    const PROGRESS_QUANTUM_STEPS: i32 = 50;
    const LIST_NONEMPTY_QUERY_LIMIT: usize = 1;
    const LIST_PAST_END_QUERY_LIMIT: usize = 2;
    const UNSEEN_BATCH_QUERY_LIMIT: usize = 1;
    const LIST_BASE_VM_STEPS: u64 = 20_000;
    const LIST_STEPS_PER_SPACE: u64 = 450;
    const LIST_STEPS_PER_THREAD_MSG: u64 = 50;
    const LIST_SEARCH_BASE_VM_STEPS: u64 = 30_000;
    const LIST_SEARCH_STEPS_PER_SPACE: u64 = 380;
    const LIST_REPLIED_BASE_VM_STEPS: u64 = 15_000;
    const LIST_REPLIED_STEPS_PER_SPACE: u64 = 200;
    const UNSEEN_BASE_VM_STEPS: u64 = 10_000;
    const UNSEEN_STEPS_PER_PAGE_UNIT: u64 = 35;

    fn list_nosearch_budget() -> u64 {
        LIST_BASE_VM_STEPS
            + (SPACE_COUNT as u64) * LIST_STEPS_PER_SPACE
            + (THREAD_MESSAGE_COUNT as u64) * LIST_STEPS_PER_THREAD_MSG
    }

    fn list_search_budget() -> u64 {
        LIST_SEARCH_BASE_VM_STEPS
            + (SPACE_COUNT as u64) * LIST_SEARCH_STEPS_PER_SPACE
            + (THREAD_MESSAGE_COUNT as u64) * LIST_STEPS_PER_THREAD_MSG
    }

    fn list_replied_budget() -> u64 {
        LIST_REPLIED_BASE_VM_STEPS
            + (SPACE_COUNT as u64) * LIST_REPLIED_STEPS_PER_SPACE
            + (THREAD_MESSAGE_COUNT as u64) * LIST_STEPS_PER_THREAD_MSG
    }

    fn unseen_batch_budget(page_rows: usize) -> u64 {
        UNSEEN_BASE_VM_STEPS + (page_rows as u64) * UNREAD_CAP * UNSEEN_STEPS_PER_PAGE_UNIT
    }

    struct HotTableSpec {
        table: &'static str,
        plan_names: &'static [&'static str],
        allow_ws_only_search: bool,
    }

    const HOT_TABLES: &[HotTableSpec] = &[
        HotTableSpec {
            table: "chan_messages",
            plan_names: &["chan_messages", "m", "pm"],
            allow_ws_only_search: false,
        },
        HotTableSpec {
            table: "messages",
            plan_names: &["messages", "mm"],
            allow_ws_only_search: false,
        },
        HotTableSpec {
            table: "decisions",
            plan_names: &["decisions", "d"],
            allow_ws_only_search: false,
        },
        HotTableSpec {
            table: "parties",
            plan_names: &["parties"],
            allow_ws_only_search: false,
        },
        HotTableSpec {
            table: "space_identities",
            plan_names: &["space_identities", "si", "li"],
            allow_ws_only_search: false,
        },
        HotTableSpec {
            table: "connections",
            plan_names: &["connections", "cn"],
            allow_ws_only_search: false,
        },
        HotTableSpec {
            table: "conversation_preferences",
            plan_names: &["conversation_preferences", "p"],
            allow_ws_only_search: false,
        },
    ];

    fn hot_table_for_name(name: &str) -> Option<&'static HotTableSpec> {
        HOT_TABLES
            .iter()
            .find(|spec| spec.plan_names.contains(&name))
    }

    struct ProgressGuard<'c> {
        conn: &'c Connection,
        ticks: Arc<AtomicU64>,
        measuring: Arc<AtomicBool>,
    }

    impl<'c> ProgressGuard<'c> {
        fn attach(conn: &'c Connection) -> Result<Self> {
            let ticks = Arc::new(AtomicU64::new(0));
            let measuring = Arc::new(AtomicBool::new(false));
            let ticks_cb = Arc::clone(&ticks);
            let measuring_cb = Arc::clone(&measuring);
            conn.progress_handler(
                PROGRESS_QUANTUM_STEPS,
                Some(move || {
                    if measuring_cb.load(Ordering::Relaxed) {
                        ticks_cb.fetch_add(1, Ordering::Relaxed);
                    }
                    false
                }),
            )?;
            Ok(Self {
                conn,
                ticks,
                measuring,
            })
        }

        fn vm_steps(&self) -> u64 {
            self.ticks
                .load(Ordering::Relaxed)
                .saturating_mul(PROGRESS_QUANTUM_STEPS as u64)
        }

        fn reset(&self) {
            self.ticks.store(0, Ordering::Relaxed);
        }
    }

    impl Drop for ProgressGuard<'_> {
        fn drop(&mut self) {
            self.measuring.store(false, Ordering::Relaxed);
            let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
        }
    }

    struct ObservingBackend<'c> {
        conn: &'c Connection,
        inner: &'c mut dyn Backend,
        measuring: Arc<AtomicBool>,
        queries: usize,
        plans: Vec<Vec<String>>,
        violations: Vec<String>,
    }

    impl<'c> ObservingBackend<'c> {
        fn new(
            conn: &'c Connection,
            inner: &'c mut dyn Backend,
            guard: &ProgressGuard<'c>,
        ) -> Self {
            Self {
                conn,
                inner,
                measuring: Arc::clone(&guard.measuring),
                queries: 0,
                plans: Vec::new(),
                violations: Vec::new(),
            }
        }

        fn check_select_explain(&mut self, sql: &str) -> Result<()> {
            self.measuring.store(false, Ordering::Relaxed);
            let plan_sql = format!("EXPLAIN QUERY PLAN {sql}");
            let mut stmt = self.conn.prepare(&plan_sql)?;
            let param_count = stmt.parameter_count();
            let nulls = vec![rusqlite::types::Value::Null; param_count];
            let mut rows = stmt.query(rusqlite::params_from_iter(nulls))?;
            let mut details = Vec::new();
            while let Some(row) = rows.next()? {
                details.push(row.get::<_, String>(3)?);
            }
            for detail in &details {
                if let Some(rest) = detail.strip_prefix("SCAN ") {
                    if detail.contains("USING INDEX") || detail.contains("USING COVERING INDEX") {
                        continue;
                    }
                    let target = rest.split_whitespace().next().unwrap_or("");
                    if let Some(spec) = hot_table_for_name(target) {
                        self.violations.push(format!(
                            "hot table `{}` (`{target}`) scanned in `{detail}` for SQL: {sql}",
                            spec.table
                        ));
                    }
                } else if let Some(rest) = detail.strip_prefix("SEARCH ") {
                    let target = rest.split_whitespace().next().unwrap_or("");
                    if let Some(spec) = hot_table_for_name(target)
                        && !spec.allow_ws_only_search
                        && detail.ends_with("(workspace_id=?)")
                    {
                        self.violations.push(format!(
                            "hot table `{}` (`{target}`) used workspace-only scan `{detail}` for SQL: {sql}",
                            spec.table
                        ));
                    }
                }
            }
            self.plans.push(details);
            Ok(())
        }
    }

    impl Backend for ObservingBackend<'_> {
        fn dialect(&self) -> Dialect {
            self.inner.dialect()
        }

        fn lock_instance(&mut self) -> Result<()> {
            self.inner.lock_instance()
        }

        fn begin_write(&mut self) -> Result<()> {
            self.inner.begin_write()
        }

        fn begin_read(&mut self) -> Result<()> {
            self.inner.begin_read()
        }

        fn batch(&mut self, sql: &str) -> Result<()> {
            self.inner.batch(sql)
        }

        fn exec(&mut self, sql: &str, values: &Values) -> Result<u64> {
            self.inner.exec(sql, values)
        }

        fn query(
            &mut self,
            sql: &str,
            values: &Values,
            each: &mut dyn FnMut(&Row<'_>) -> Result<()>,
        ) -> Result<()> {
            self.queries += 1;
            self.check_select_explain(sql)?;
            self.measuring.store(true, Ordering::Relaxed);
            let res = self.inner.query(sql, values, each);
            self.measuring.store(false, Ordering::Relaxed);
            res
        }
    }

    #[test]
    fn count_unseen_batch_and_list_contract_edge_cases() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path().join("edge.db"), NoPublisher).expect("open store");
        store
            .write_locked(|conn| {
                let tx = conn.unchecked_transaction()?;
                tx.execute(
                    "INSERT INTO workspaces (id, name, created) VALUES ('w1', 'Default', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO users (id, workspace_id, subject, name, role, created) VALUES ('u_me', 'w1', 's_me', 'Me', 'owner', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO users (id, workspace_id, subject, name, role, created) VALUES ('u_other', 'w1', 's_other', 'Other', 'member', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO parties (id, workspace_id, type, name, user_id, created_by, created, updated) VALUES ('p_me', 'w1', 'person', 'Me', 'u_me', 'u_me', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO parties (id, workspace_id, type, name, user_id, created_by, created, updated) VALUES ('p_other', 'w1', 'person', 'Other', NULL, 'u_me', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES ('a_me', 'w1', 'feishu', 'feishu', 'p_me', 'personal', 'me', 'me', 'manual', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES ('a_si', 'w1', 'feishu', 'feishu', 'p_me', 'personal', 'si', 'si', 'manual', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, config, created_by, created, updated) VALUES ('c_cfg', 'w1', 'a_me', 'ext_ws', 'none', '{\"platform\":\"lark_cfg\"}', 'u_me', 1, 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, config, created_by, created, updated) VALUES ('c_si', 'w1', 'a_si', 'ext_ws', 'none', '{}', 'u_me', 1, 1)",
                    [],
                )?;

                for (sid, sys, cid, name) in [
                    ("sp_unseen", "feishu", "c_cfg", "Unseen Mix"),
                    ("sp_cap", "feishu", "c_cfg", "Busy Cap"),
                    ("sp_replied_sent", "slack_custom", "c_si", "Sent Space"),
                    ("sp_replied_draft", "feishu", "c_cfg", "Open Draft Space"),
                    ("sp_replied_closed_dec", "feishu", "c_cfg", "Resolved Draft"),
                    ("sp_purged_with_msg", "feishu", "c_cfg", "Purged Chan Msg"),
                    ("sp_msg_only", "feishu", "c_cfg", "Msg Only Space"),
                    ("sp_tie_a", "feishu", "c_cfg", "Tie A"),
                    ("sp_tie_b", "feishu", "c_cfg", "Tie B"),
                ] {
                    tx.execute(
                        "INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated) VALUES (?1, 'w1', ?2, ?3, 'group', ?1, ?4, 1, 1)",
                        [sid, sys, cid, name],
                    )?;
                }
                tx.execute(
                    "INSERT INTO space_identities (space_id, connection_id, workspace_id, platform, joined) VALUES ('sp_unseen', 'c_cfg', 'w1', 'lark_cfg', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO space_identities (space_id, connection_id, workspace_id, platform, joined) VALUES ('sp_replied_sent', 'c_si', 'w1', 'slack_si', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, left_at) VALUES ('sp_msg_only', 'c_cfg', 'w1', 1, 99)",
                    [],
                )?;

                // sp_unseen: 1 before watermark, 1 equal watermark, 1 own NULL, 1 backfill, 1 out,
                // 1 NULL-party, 2 other-party NULL, 1 late, 1 pre-watermark before (excluded),
                // 1 unknown marker (excluded), plus 2 own backfill/late (excluded)
                // => 5 unseen (`m4`, `m6`, `m7`, `m8`, `m9`) with `latest_unseen == m9`.
                for (id, dir, party, history, created) in [
                    ("m1", "in", Some("p_other"), None, 900_i64),
                    ("m2", "in", Some("p_other"), None, 1000),
                    ("m3", "in", Some("p_me"), None, 1100),
                    ("m4", "in", Some("p_other"), Some("backfill"), 1200),
                    ("m5", "out", Some("p_other"), None, 1300),
                    ("m6", "in", None, None, 1400),
                    ("m7", "in", Some("p_other"), None, 1500),
                    ("m8", "in", Some("p_other"), None, 1600),
                    ("m9", "in", Some("p_other"), Some("late"), 1700),
                    ("m10", "in", Some("p_other"), Some("before"), 1800),
                    ("m11", "in", Some("p_other"), Some("sync"), 1900),
                    ("m12", "in", Some("p_me"), Some("backfill"), 2000),
                    ("m13", "in", Some("p_me"), Some("late"), 2100),
                ] {
                    tx.execute(
                        "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, sender_party_id, history, text, status, created) VALUES (?1, 'w1', 'sp_unseen', ?1, ?2, ?3, ?4, ?1, CASE WHEN ?2='in' THEN 'received' ELSE 'discarded' END, ?5)",
                        rusqlite::params![id, dir, party, history, created],
                    )?;
                }

                // sp_cap: 250 eligible unseen messages so cap=100 clamps accurately.
                for i in 0..250_i64 {
                    tx.execute(
                        "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, sender_party_id, text, status, created) VALUES (?1, 'w1', 'sp_cap', ?1, 'in', 'p_other', 'hi', 'received', ?2)",
                        rusqlite::params![format!("cap_{i}"), 5000 + i],
                    )?;
                }

                // Replied variations.
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, direction, on_behalf, text, status, created) VALUES ('rs_1', 'w1', 'sp_replied_sent', 'out', 'none', 'reply sent', 'sent', 4000)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO decisions (id, workspace_id, kind, subject_type, subject_id, question, status, requested_by, created) VALUES ('d_open', 'w1', 'approve', 'chan_message', 'rd_1', 'send?', 'open', 'steve', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, direction, on_behalf, text, status, decision_id, created) VALUES ('rd_1', 'w1', 'sp_replied_draft', 'out', 'none', 'draft open', 'draft', 'd_open', 3900)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO decisions (id, workspace_id, kind, subject_type, subject_id, question, status, requested_by, created) VALUES ('d_done', 'w1', 'approve', 'chan_message', 'rc_1', 'send?', 'resolved', 'steve', 1)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, direction, on_behalf, text, status, decision_id, created) VALUES ('rc_1', 'w1', 'sp_replied_closed_dec', 'out', 'none', 'draft done', 'draft', 'd_done', 3800)",
                    [],
                )?;

                // Purged chan_message with a messages fallback row must stay PreviewSource::None.
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, text, status, purged, created) VALUES ('pm_1', 'w1', 'sp_purged_with_msg', 'pm_1', 'in', NULL, 'received', 1, 3000)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO messages (id, workspace_id, space, author, text, created) VALUES ('msg_purged', 'w1', 'chan:sp_purged_with_msg', 'me', 'hidden msg text', 2900)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO messages (id, workspace_id, space, author, text, created, meta) VALUES ('msg_only_1', 'w1', 'chan:sp_msg_only', 'other', 'thread text', 3500, '{\"chan\":{\"party\":\"p_other\"},\"chan_out\":{\"status\":\"sent\"}}')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, text, status, created) VALUES ('tie_a', 'w1', 'sp_tie_a', 'ta', 'in', 'a', 'received', 2000)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, text, status, created) VALUES ('tie_b', 'w1', 'sp_tie_b', 'tb', 'in', 'b', 'received', 2000)",
                    [],
                )?;
                tx.commit()?;
                Ok(())
            })
            .expect("seed edge cases");

        store
            .read(|r| -> Result<()> {
                let (conn, inner) = r.split_for_test();
                let guard = ProgressGuard::attach(conn)?;

                // Empty targets slice executes 0 SQL queries.
                {
                    let mut obs = ObservingBackend::new(conn, inner, &guard);
                    let mut ro = R::test_with_backend(conn, &mut obs);
                    let empty = count_unseen_batch(&mut ro, "w1", "u_me", &[], UNREAD_CAP)?;
                    assert!(empty.is_empty());
                    assert_eq!(obs.queries, 0);
                }

                // Equivalence against `count_unseen` across boundary timestamps & caps.
                let batch_targets = [
                    ("sp_unseen", 1000_i64),
                    ("sp_cap", i64::MIN),
                    ("sp_msg_only", -604_800_000_i64),
                    ("sp_tie_a", i64::MAX),
                ];
                let batched = {
                    let mut obs = ObservingBackend::new(conn, inner, &guard);
                    let mut ro = R::test_with_backend(conn, &mut obs);
                    let batched =
                        count_unseen_batch(&mut ro, "w1", "u_me", &batch_targets, UNREAD_CAP)?;
                    drop(ro);
                    assert_eq!(obs.queries, 1);
                    assert!(obs.violations.is_empty(), "{:?}", obs.violations);
                    assert!(
                        obs.plans
                            .iter()
                            .flatten()
                            .any(|line| line.contains("COVERING INDEX chan_messages_space_in_unseen")),
                        "count_unseen_batch missing covering index: {:?}",
                        obs.plans
                    );
                    eprintln!("AFTER count_unseen_batch plans={:?}", obs.plans);
                    batched
                };
                {
                    let mut obs = ObservingBackend::new(conn, inner, &guard);
                    let mut ro = R::test_with_backend(conn, &mut obs);
                    let single_cnt = count_unseen(&mut ro, "sp_unseen", "u_me", 1000, UNREAD_CAP)?;
                    let single_latest = latest_unseen(&mut ro, "sp_unseen", "u_me", 1000)?;
                    drop(ro);
                    assert_eq!(obs.queries, 2);
                    assert!(obs.violations.is_empty(), "{:?}", obs.violations);
                    assert_eq!(single_cnt, 5);
                    assert_eq!(single_latest, Some(("m9".to_string(), 1700)));
                    for (idx, label) in [(0, "count_unseen"), (1, "latest_unseen")] {
                        assert!(
                            obs.plans[idx]
                                .iter()
                                .any(|line| line.contains("COVERING INDEX chan_messages_space_in_unseen")),
                            "{label} missing covering index: {:?}",
                            obs.plans[idx]
                        );
                    }
                    assert!(
                        !obs.plans[1].iter().any(|line| line.contains("TEMP B-TREE")),
                        "latest_unseen should use index order without temp B-tree: {:?}",
                        obs.plans[1]
                    );
                    eprintln!("AFTER count_unseen plan={:?}", obs.plans[0]);
                    eprintln!("AFTER latest_unseen plan={:?}", obs.plans[1]);
                }
                let mut ro = R::test_with_backend(conn, inner);
                assert_eq!(batched["sp_unseen"], 5);
                assert_eq!(batched["sp_cap"], 100);
                assert_eq!(batched["sp_msg_only"], 0);
                assert_eq!(batched["sp_tie_a"], 0);
                for &(sid, since) in &batch_targets {
                    let single = count_unseen(&mut ro, sid, "u_me", since, UNREAD_CAP)?;
                    assert_eq!(batched[sid], single, "space={sid} since={since}");
                }
                let zero_cap =
                    count_unseen_batch(&mut ro, "w1", "u_me", &[("sp_unseen", 0)], 0)?;
                assert_eq!(zero_cap["sp_unseen"], 0);

                // Past-end offset & limit=0 keep exact non-zero total.
                let base_filter = Filter {
                    workspace: "w1",
                    user: "u_me",
                    closed: None,
                    replied: false,
                    search: "",
                    connection: "",
                    known_systems: &[],
                    provider_systems: &[],
                    limit: Some(50),
                    offset: 0,
                };
                let all_page = list(&mut ro, &base_filter)?;
                assert_eq!(all_page.total, 9);
                let tie_pos_a = all_page.rows.iter().position(|c| c.id == "sp_tie_a").unwrap();
                let tie_pos_b = all_page.rows.iter().position(|c| c.id == "sp_tie_b").unwrap();
                assert!(tie_pos_a < tie_pos_b);

                let purged_row = all_page
                    .rows
                    .iter()
                    .find(|c| c.id == "sp_purged_with_msg")
                    .unwrap();
                assert_eq!(purged_row.text, "");
                assert_eq!(purged_row.preview, PreviewSource::None);

                let msg_row = all_page
                    .rows
                    .iter()
                    .find(|c| c.id == "sp_msg_only")
                    .unwrap();
                assert_eq!(msg_row.text, "thread text");
                assert!(matches!(msg_row.preview, PreviewSource::ThreadMessage { .. }));

                let past_end = list(
                    &mut ro,
                    &Filter {
                        offset: 99,
                        ..base_filter
                    },
                )?;
                assert!(past_end.rows.is_empty());
                assert_eq!(past_end.total, 9);

                let zero_limit = list(
                    &mut ro,
                    &Filter {
                        limit: Some(0),
                        ..base_filter
                    },
                )?;
                assert!(zero_limit.rows.is_empty());
                assert_eq!(zero_limit.total, 9);

                // `replied` includes `sent` + `draft` with open `approve`, excludes resolved draft.
                let replied_page = list(
                    &mut ro,
                    &Filter {
                        replied: true,
                        ..base_filter
                    },
                )?;
                let replied_ids: HashSet<&str> =
                    replied_page.rows.iter().map(|c| c.id.as_str()).collect();
                assert_eq!(replied_page.total, 2);
                assert!(replied_ids.contains("sp_replied_sent"));
                assert!(replied_ids.contains("sp_replied_draft"));

                // Connection filter includes live `left_at IS NULL` and excludes `left_at IS NOT NULL`.
                let conn_page = list(
                    &mut ro,
                    &Filter {
                        connection: "c_cfg",
                        ..base_filter
                    },
                )?;
                assert!(conn_page.rows.iter().any(|c| c.id == "sp_unseen"));
                assert!(!conn_page.rows.iter().any(|c| c.id == "sp_msg_only"));

                // Search covers unknown system_id fallback (`slack_custom`) via `space_identities.platform`
                // and `provider_systems` matching `lark_cfg` from `connections.config`.
                let known = vec!["feishu".to_string()];
                let providers = vec!["lark_cfg".to_string()];
                let search_si = list(
                    &mut ro,
                    &Filter {
                        search: "SLACK_SI",
                        known_systems: &known,
                        provider_systems: &[],
                        ..base_filter
                    },
                )?;
                assert_eq!(
                    search_si.rows.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
                    Vec::<&str>::new(),
                    "unknown platform slack_si only applies if in known_systems; eff_system falls back to slack_custom"
                );
                let search_eff = list(
                    &mut ro,
                    &Filter {
                        search: "slack_custom",
                        known_systems: &known,
                        provider_systems: &[],
                        ..base_filter
                    },
                )?;
                assert_eq!(search_eff.rows.len(), 1);
                assert_eq!(search_eff.rows[0].id, "sp_replied_sent");

                let search_provider = list(
                    &mut ro,
                    &Filter {
                        search: "ignored_text",
                        known_systems: &[String::from("lark_cfg")],
                        provider_systems: &providers,
                        ..base_filter
                    },
                )?;
                assert_eq!(search_provider.total, 8);

                let search_si_known = list(
                    &mut ro,
                    &Filter {
                        search: "ignored_text",
                        known_systems: &[String::from("slack_si")],
                        provider_systems: &[String::from("slack_si")],
                        ..base_filter
                    },
                )?;
                assert_eq!(search_si_known.total, 1);
                assert_eq!(search_si_known.rows[0].id, "sp_replied_sent");
                Ok(())
            })
            .expect("read edge checks");

        // Isolated per-`history` parity and cap=2 checks across NULL / backfill / late / before / unknown.
        store
            .write_locked(|conn| {
                let tx = conn.unchecked_transaction()?;
                for (sid, hist, expected) in [
                    ("sp_hist_null", None, 1_i64),
                    ("sp_hist_backfill", Some("backfill"), 1),
                    ("sp_hist_late", Some("late"), 1),
                    ("sp_hist_before", Some("before"), 0),
                    ("sp_hist_unknown", Some("sync"), 0),
                ] {
                    tx.execute(
                        "INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated) VALUES (?1, 'w1', 'feishu', 'c_cfg', 'group', ?1, ?1, 1, 1)",
                        [sid],
                    )?;
                    tx.execute(
                        "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, sender_party_id, history, text, status, created) VALUES (?1, 'w1', ?2, ?1, 'in', 'p_other', ?3, 'h', 'received', 2000)",
                        rusqlite::params![format!("hm_{sid}_{expected}"), sid, hist],
                    )?;
                }
                tx.execute(
                    "INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated) VALUES ('sp_hist_cap', 'w1', 'feishu', 'c_cfg', 'group', 'sp_hist_cap', 'Cap Mix', 1, 1)",
                    [],
                )?;
                for (id, hist, created) in [
                    ("hc_1", Some("backfill"), 2100_i64),
                    ("hc_2", None, 2200),
                    ("hc_3", Some("late"), 2300),
                    ("hc_4", Some("before"), 2400),
                ] {
                    tx.execute(
                        "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, sender_party_id, history, text, status, created) VALUES (?1, 'w1', 'sp_hist_cap', ?1, 'in', 'p_other', ?2, ?1, 'received', ?3)",
                        rusqlite::params![id, hist, created],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .expect("seed history matrix");

        store
            .read(|r| -> Result<()> {
                let (conn, inner) = r.split_for_test();
                let mut ro = R::test_with_backend(conn, inner);
                let targets = [
                    ("sp_hist_null", 1000_i64),
                    ("sp_hist_backfill", 1000),
                    ("sp_hist_late", 1000),
                    ("sp_hist_before", 1000),
                    ("sp_hist_unknown", 1000),
                ];
                let batch = count_unseen_batch(&mut ro, "w1", "u_me", &targets, UNREAD_CAP)?;
                for (sid, expect_cnt, expect_latest) in [
                    (
                        "sp_hist_null",
                        1_i64,
                        Some(("hm_sp_hist_null_1".to_string(), 2000)),
                    ),
                    (
                        "sp_hist_backfill",
                        1,
                        Some(("hm_sp_hist_backfill_1".to_string(), 2000)),
                    ),
                    (
                        "sp_hist_late",
                        1,
                        Some(("hm_sp_hist_late_1".to_string(), 2000)),
                    ),
                    ("sp_hist_before", 0, None),
                    ("sp_hist_unknown", 0, None),
                ] {
                    let single = count_unseen(&mut ro, sid, "u_me", 1000, UNREAD_CAP)?;
                    assert_eq!(batch[sid], expect_cnt, "batch count for {sid}");
                    assert_eq!(single, expect_cnt, "single count for {sid}");
                    assert_eq!(batch[sid], single, "parity for {sid}");
                    assert_eq!(
                        latest_unseen(&mut ro, sid, "u_me", 1000)?,
                        expect_latest,
                        "latest_unseen for {sid}"
                    );
                }
                let cap_batch =
                    count_unseen_batch(&mut ro, "w1", "u_me", &[("sp_hist_cap", 1000)], 2)?;
                let cap_single = count_unseen(&mut ro, "sp_hist_cap", "u_me", 1000, 2)?;
                assert_eq!(cap_batch["sp_hist_cap"], 2);
                assert_eq!(cap_single, 2);
                assert_eq!(
                    latest_unseen(&mut ro, "sp_hist_cap", "u_me", 1000)?,
                    Some(("hc_3".to_string(), 2300))
                );
                Ok(())
            })
            .expect("read history matrix");
    }

    fn seed_scale_store(store: &Store) -> Result<()> {
        store.write_locked(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO workspaces (id, name, created) VALUES ('w1', 'Default', 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO users (id, workspace_id, subject, name, role, created) VALUES ('u_me', 'w1', 's_me', 'Owner', 'owner', 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO parties (id, workspace_id, type, name, user_id, created_by, created, updated) VALUES ('p_me', 'w1', 'person', 'Owner', 'u_me', 'u_me', 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO parties (id, workspace_id, type, name, created_by, created, updated) VALUES ('p_other', 'w1', 'person', 'Peer', 'u_me', 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES ('a_me', 'w1', 'feishu', 'feishu', 'p_me', 'personal', 'owner', 'owner', 'manual', 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES ('a_alt', 'w1', 'feishu', 'feishu', 'p_me', 'personal', 'alt', 'alt', 'manual', 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, config, created_by, created, updated) VALUES ('c_main', 'w1', 'a_me', 'ext_ws', 'none', '{\"platform\":\"feishu\"}', 'u_me', 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, config, created_by, created, updated) VALUES ('c_alt', 'w1', 'a_alt', 'ext_ws', 'none', '{}', 'u_me', 1, 1)",
                [],
            )?;

            {
                let mut sp_stmt = tx.prepare(
                    "INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated) \
                     VALUES (?1, 'w1', 'feishu', ?2, ?3, ?1, ?4, 1, 1)",
                )?;
                let mut si_stmt = tx.prepare(
                    "INSERT INTO space_identities (space_id, connection_id, workspace_id, platform, joined) \
                     VALUES (?1, ?2, 'w1', 'feishu', 1)",
                )?;
                let mut pref_stmt = tx.prepare(
                    "INSERT INTO conversation_preferences (workspace_id, user_id, space_id, closed, read_up_to) \
                     VALUES ('w1', 'u_me', ?1, ?2, ?3)",
                )?;
                for i in 0..SPACE_COUNT {
                    let sid = format!("spc_{i:03}");
                    let cid = if i < PRIMARY_CONN_SPACES {
                        "c_main"
                    } else {
                        "c_alt"
                    };
                    let kind = match i % 5 {
                        0 => "dm",
                        1 => "channel",
                        _ => "group",
                    };
                    let name = if i % 60 == 0 {
                        format!("Pico Focus {i}")
                    } else {
                        format!("Channel {i}")
                    };
                    sp_stmt.execute([&sid, cid, kind, &name])?;
                    si_stmt.execute([&sid, cid])?;
                    if i % 9 == 0 {
                        pref_stmt.execute(rusqlite::params![&sid, 1, 50_000_i64])?;
                    } else if i % 3 == 0 {
                        pref_stmt.execute(rusqlite::params![&sid, 0, 50_000_i64])?;
                    }
                }
            }

            // Busy top-3 spaces get 1,000 recent inbound messages each (testing UNREAD_CAP=100),
            // and the rest of the 65,000 messages are spread across all spaces with realistic
            // `history` distributions so ANALYZE reflects partial-index selectivity accurately.
            {
                let mut cm_stmt = tx.prepare(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, external_id, direction, history, sender_party_id, text, status, created) \
                     VALUES (?1, 'w1', ?2, ?1, 'in', ?3, ?4, ?5, 'received', ?6)",
                )?;
                for i in 0..CHAN_MESSAGE_COUNT {
                    let sp_idx = if i < 3_000 {
                        i % 3
                    } else {
                        i % SPACE_COUNT
                    };
                    let sid = format!("spc_{sp_idx:03}");
                    let history = match i % 10 {
                        0 => Some("backfill"),
                        1 => Some("late"),
                        2 => Some("before"),
                        _ => None,
                    };
                    let party = if i % 11 == 0 { "p_me" } else { "p_other" };
                    let created = 10_000_i64 + i as i64;
                    let text = if i % 10_000 == 77 {
                        "pico milestone"
                    } else {
                        "regular chat turn"
                    };
                    cm_stmt.execute(rusqlite::params![
                        format!("cm_{i}"),
                        sid,
                        history,
                        party,
                        text,
                        created
                    ])?;
                }
            }

            // Add realistic outbound status distribution: many discarded/failed (must not fool
            // SQLite away from the partial index) + small set of `sent` and open `draft`.
            for i in 0..70_usize {
                let sp_idx = 10 + i;
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, direction, on_behalf, text, status, created) VALUES (?1, 'w1', ?2, 'out', 'none', 'discarded', ?3, ?4)",
                    rusqlite::params![
                        format!("out_noise_{i}"),
                        format!("spc_{sp_idx:03}"),
                        if i % 6 == 0 { "failed" } else { "discarded" },
                        80_000 + i as i64
                    ],
                )?;
            }
            for i in 0..REPLIED_SENT_SPACES {
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, direction, on_behalf, text, status, created) VALUES (?1, 'w1', ?2, 'out', 'none', 'sent reply', 'sent', ?3)",
                    rusqlite::params![
                        format!("out_sent_{i}"),
                        format!("spc_{:03}", i * 17 + 1),
                        90_000 + i as i64
                    ],
                )?;
            }
            for i in 0..REPLIED_DRAFT_OPEN_SPACES {
                let sid = format!("spc_{:03}", i * 29 + 5);
                let cm_id = format!("out_draft_{i}");
                let dec_id = format!("dec_draft_{i}");
                tx.execute(
                    "INSERT INTO decisions (id, workspace_id, kind, subject_type, subject_id, question, status, requested_by, created) VALUES (?1, 'w1', 'approve', 'chan_message', ?2, 'approve?', 'open', 'steve', 1)",
                    rusqlite::params![dec_id, cm_id],
                )?;
                tx.execute(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, direction, on_behalf, text, status, decision_id, created) VALUES (?1, 'w1', ?2, 'out', 'none', 'draft reply', 'draft', ?3, ?4)",
                    rusqlite::params![cm_id, sid, dec_id, 91_000 + i as i64],
                )?;
            }

            // Channel thread messages + non-channel web messages (`main`) that `grouped` should skip.
            {
                let mut msg_stmt = tx.prepare(
                    "INSERT INTO messages (id, workspace_id, space, author, text, created) VALUES (?1, 'w1', ?2, 'me', 'thread', ?3)",
                )?;
                for i in 0..THREAD_MESSAGE_COUNT {
                    let conv = format!("chan:spc_{:03}", i % SPACE_COUNT);
                    msg_stmt.execute(rusqlite::params![
                        format!("m_chan_{i}"),
                        conv,
                        50_000 + i as i64
                    ])?;
                }
                for i in 0..NOISE_MAIN_MESSAGES {
                    msg_stmt.execute(rusqlite::params![
                        format!("m_main_{i}"),
                        "main",
                        50_000 + i as i64
                    ])?;
                }
            }

            tx.commit()?;
            Ok(())
        })
    }

    #[test]
    fn scale_list_and_unseen_stay_indexed_within_vm_step_budgets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path().join("scale_conv.db"), NoPublisher).expect("open store");
        seed_scale_store(&store).expect("seed scale store");

        let known_systems = vec!["feishu".to_string()];

        for analyze in [false, true] {
            if analyze {
                store
                    .write_locked(|c| {
                        c.execute_batch("ANALYZE;")?;
                        Ok(())
                    })
                    .expect("analyze");
            }

            store
                .read(|r| -> Result<()> {
                    let (conn, inner) = r.split_for_test();
                    let guard = ProgressGuard::attach(conn)?;

                    let mut run_case = |label: &str,
                                    filter: &Filter<'_>,
                                    expected_queries: usize,
                                    budget: u64,
                                    required_index: Option<&str>|
                     -> Result<Page> {
                        let mut obs = ObservingBackend::new(conn, inner, &guard);
                        guard.reset();
                        let mut ro = R::test_with_backend(conn, &mut obs);
                        let page = list(&mut ro, filter)?;
                        assert_eq!(
                            obs.queries, expected_queries,
                            "{label} (analyze={analyze}) queries mismatch"
                        );
                        assert!(
                            obs.violations.is_empty(),
                            "{label} (analyze={analyze}) plan violations: {:?}",
                            obs.violations
                        );
                        if let Some(idx) = required_index {
                            assert!(
                                obs.plans
                                    .iter()
                                    .flatten()
                                    .any(|line| line.contains(idx)),
                                "{label} (analyze={analyze}) missing `{idx}` in {:?}",
                                obs.plans
                            );
                        }
                        let steps = guard.vm_steps();
                        assert!(
                            steps <= budget,
                            "{label} (analyze={analyze}) VM steps {steps} exceeded budget {budget}"
                        );
                        eprintln!(
                            "conv scale {label} (analyze={analyze}): queries={} vm_steps={steps} budget={budget} total={}",
                            obs.queries, page.total
                        );
                        Ok(page)
                    };

                    let base = Filter {
                        workspace: "w1",
                        user: "u_me",
                        closed: None,
                        replied: false,
                        search: "",
                        connection: "",
                        known_systems: &[],
                        provider_systems: &[],
                        limit: Some(PAGE_SIZE),
                        offset: 0,
                    };

                    let all_page = run_case(
                        "all",
                        &base,
                        LIST_NONEMPTY_QUERY_LIMIT,
                        list_nosearch_budget(),
                        None,
                    )?;
                    assert_eq!(all_page.total, SPACE_COUNT as i64);
                    assert_eq!(all_page.rows.len(), PAGE_SIZE as usize);

                    let open_page = run_case(
                        "open",
                        &Filter {
                            closed: Some(false),
                            ..base
                        },
                        LIST_NONEMPTY_QUERY_LIMIT,
                        list_nosearch_budget(),
                        None,
                    )?;
                    assert!(open_page.total > 0);

                    let conn_page = run_case(
                        "connection",
                        &Filter {
                            connection: "c_main",
                            ..base
                        },
                        LIST_NONEMPTY_QUERY_LIMIT,
                        list_nosearch_budget(),
                        None,
                    )?;
                    assert_eq!(conn_page.total, PRIMARY_CONN_SPACES as i64);

                    let replied_page = run_case(
                        "replied",
                        &Filter {
                            replied: true,
                            ..base
                        },
                        LIST_NONEMPTY_QUERY_LIMIT,
                        list_replied_budget(),
                        Some("chan_messages_space_out_replied"),
                    )?;
                    assert_eq!(
                        replied_page.total,
                        (REPLIED_SENT_SPACES + REPLIED_DRAFT_OPEN_SPACES) as i64
                    );

                    let search_page = run_case(
                        "search",
                        &Filter {
                            search: "pico",
                            known_systems: &known_systems,
                            ..base
                        },
                        LIST_NONEMPTY_QUERY_LIMIT,
                        list_search_budget(),
                        Some("space_identities_conn"),
                    )?;
                    assert!(!search_page.rows.is_empty());

                    let past_end = run_case(
                        "past_end",
                        &Filter {
                            offset: 10_000,
                            ..base
                        },
                        LIST_PAST_END_QUERY_LIMIT,
                        2 * list_nosearch_budget(),
                        None,
                    )?;
                    assert!(past_end.rows.is_empty());
                    assert_eq!(past_end.total, SPACE_COUNT as i64);

                    // Batched unseen count for the 50-row page in 1 covering-index query, matching
                    // `count_unseen` per row.
                    let unseen_targets: Vec<(&str, i64)> = all_page
                        .rows
                        .iter()
                        .map(|row| (row.id.as_str(), row.read_up_to.unwrap_or(0)))
                        .collect();
                    let batched = {
                        let mut obs = ObservingBackend::new(conn, inner, &guard);
                        guard.reset();
                        let mut ro = R::test_with_backend(conn, &mut obs);
                        let map = count_unseen_batch(
                            &mut ro,
                            "w1",
                            "u_me",
                            &unseen_targets,
                            UNREAD_CAP,
                        )?;
                        assert_eq!(obs.queries, UNSEEN_BATCH_QUERY_LIMIT);
                        assert!(
                            obs.violations.is_empty(),
                            "unseen_batch (analyze={analyze}) violations: {:?}",
                            obs.violations
                        );
                        assert!(
                            obs.plans
                                .iter()
                                .flatten()
                                .any(|line| line.contains("COVERING INDEX chan_messages_space_in_unseen")),
                            "unseen_batch (analyze={analyze}) missing covering index: {:?}",
                            obs.plans
                        );
                        let steps = guard.vm_steps();
                        let budget = unseen_batch_budget(unseen_targets.len());
                        assert!(
                            steps <= budget,
                            "unseen_batch (analyze={analyze}) VM steps {steps} exceeded budget {budget}"
                        );
                        eprintln!(
                            "conv scale unseen_batch (analyze={analyze}): queries={} vm_steps={steps} budget={budget} plans={:?}",
                            obs.queries,
                            obs.plans
                        );
                        map
                    };

                    {
                        let mut obs = ObservingBackend::new(conn, inner, &guard);
                        guard.reset();
                        let mut ro = R::test_with_backend(conn, &mut obs);
                        let (sid, since) = unseen_targets[0];
                        let single_cnt = count_unseen(&mut ro, sid, "u_me", since, UNREAD_CAP)?;
                        let latest = latest_unseen(&mut ro, sid, "u_me", since)?;
                        assert_eq!(obs.queries, 2);
                        assert!(
                            obs.violations.is_empty(),
                            "single unseen (analyze={analyze}) violations: {:?}",
                            obs.violations
                        );
                        assert_eq!(batched[sid], single_cnt, "unseen parity for {sid}");
                        assert!(latest.is_some(), "expected latest_unseen for {sid}");
                        for (idx, label) in [(0, "count_unseen"), (1, "latest_unseen")] {
                            assert!(
                                obs.plans[idx]
                                    .iter()
                                    .any(|line| line.contains("COVERING INDEX chan_messages_space_in_unseen")),
                                "{label} (analyze={analyze}) missing covering index: {:?}",
                                obs.plans[idx]
                            );
                        }
                        assert!(
                            !obs.plans[1].iter().any(|line| line.contains("TEMP B-TREE")),
                            "latest_unseen (analyze={analyze}) should avoid temp B-tree: {:?}",
                            obs.plans[1]
                        );
                        eprintln!(
                            "conv scale single unseen (analyze={analyze}): count_plan={:?} latest_plan={:?}",
                            obs.plans[0],
                            obs.plans[1]
                        );
                    }

                    let mut ro = R::test_with_backend(conn, inner);
                    for &(sid, since) in &unseen_targets {
                        let expected = count_unseen(&mut ro, sid, "u_me", since, UNREAD_CAP)?;
                        assert_eq!(
                            batched.get(sid).copied().unwrap_or(-1),
                            expected,
                            "unseen mismatch for {sid}"
                        );
                    }
                    Ok(())
                })
                .expect("scale read checks");
        }
    }
}
