//! Conversation list projections and per-user read state.

use sea_query::{Expr, ExprTrait, Func, JoinType, OnConflict, Order, Query, Values};

use crate::{Read, Result, W};

const LIST: &str =
        "WITH grouped AS (
          SELECT space, count(*) AS n, max(created) AS last FROM messages
          WHERE workspace_id = ?1 AND space LIKE 'chan:%' GROUP BY space
        ), base AS (
          SELECT s.id, s.name, s.system_id, s.connection_id, g.space AS conv, g.n, g.last AS conv_last,
            (SELECT m.id FROM chan_messages m WHERE m.space_id = s.id
              ORDER BY m.created DESC, m.id DESC LIMIT 1) AS chan_id,
            (SELECT m.id FROM chan_messages m
              WHERE m.space_id = s.id AND (m.direction = 'in' OR m.status = 'sent') AND m.purged IS NULL
              ORDER BY m.created DESC, m.id DESC LIMIT 1) AS preview_id,
            (SELECT m.id FROM messages m
              WHERE g.space IS NOT NULL AND m.workspace_id = ?1 AND m.space = g.space
                AND (m.author = 'me' OR (json_valid(m.meta) AND json_extract(m.meta, '$.chan_out.status') = 'sent'))
              ORDER BY m.created DESC, m.id DESC LIMIT 1) AS msg_preview_id
          FROM spaces s LEFT JOIN grouped g ON g.space = 'chan:' || s.id
          WHERE s.workspace_id = ?1
            AND (?7 = '' OR EXISTS (SELECT 1 FROM space_identities li
              WHERE li.space_id = s.id AND li.connection_id = ?7 AND li.left_at IS NULL))
            AND (?8 = 0 OR EXISTS (SELECT 1 FROM chan_messages m
              WHERE m.workspace_id = ?1 AND m.space_id = s.id AND m.direction = 'out'
                AND (m.status = 'sent' OR (m.status = 'draft' AND EXISTS (
                  SELECT 1 FROM decisions d WHERE d.id = m.decision_id AND d.workspace_id = ?1
                    AND d.kind = 'approve' AND d.status = 'open'
                    AND d.subject_type = 'chan_message' AND d.subject_id = m.id)))))
        ), joined AS (
          SELECT b.*, cm.created AS chan_last,
            coalesce(pm.text, '') AS preview_text,
            pm.direction AS preview_dir,
            pm.sender_party_id AS preview_party_id,
            pm.sender_account_id AS preview_account_id,
            coalesce(pm.on_behalf, 'none') AS preview_on_behalf,
            pm.persona_id AS preview_persona_id,
            coalesce(pm.kind, 'message') AS preview_msg_kind,
            coalesce(pm.actor_origin, 'unknown') AS preview_actor_origin,
            pm.content_json AS preview_content_json,
            coalesce(mm.text, '') AS msg_text,
            mm.author AS msg_author,
            CASE WHEN json_valid(mm.meta) AND json_type(mm.meta, '$.chan') = 'object'
              THEN 1 ELSE 0 END AS msg_has_chan,
            CASE WHEN json_valid(mm.meta) AND json_type(mm.meta, '$.chan.party') = 'text'
              THEN nullif(json_extract(mm.meta, '$.chan.party'), '') END AS msg_chan_party
          FROM base b
          LEFT JOIN chan_messages cm ON cm.id = b.chan_id
          LEFT JOIN chan_messages pm ON pm.id = b.preview_id
          LEFT JOIN messages mm ON mm.id = b.msg_preview_id
          WHERE b.conv IS NOT NULL OR b.chan_id IS NOT NULL
        ), resolved AS (
          SELECT j.*,
            CASE WHEN j.connection_id <> '' THEN coalesce(
              CASE WHEN json_valid(cn.config) AND json_type(cn.config, '$.platform') = 'text'
                THEN nullif(json_extract(cn.config, '$.platform'), '') END,
              (SELECT si.platform FROM space_identities si
                WHERE si.connection_id = j.connection_id AND si.platform IS NOT NULL LIMIT 1)
            ) END AS known_platform
          FROM joined j
          LEFT JOIN connections cn ON cn.id = j.connection_id AND cn.workspace_id = ?1
        ), visible AS (
          SELECT j.id, 'chan:' || j.id AS space, coalesce(j.n, 0) AS n,
            max(coalesce(j.conv_last, 0), coalesce(j.chan_last, 0)) AS last,
            coalesce(p.closed, 0) AS closed, p.read_up_to AS read_up_to, j.name,
            CASE WHEN j.known_platform IS NOT NULL AND EXISTS (
              SELECT 1 FROM json_each(?9) ks WHERE ks.value = j.known_platform
            ) THEN j.known_platform ELSE j.system_id END AS eff_system,
            CASE WHEN j.preview_id IS NOT NULL THEN j.preview_text
              WHEN j.chan_id IS NOT NULL THEN ''
              WHEN j.msg_preview_id IS NOT NULL THEN j.msg_text
              ELSE '' END AS last_text,
            CASE WHEN j.preview_id IS NOT NULL THEN 'chan'
              WHEN j.chan_id IS NOT NULL THEN 'none'
              WHEN j.msg_preview_id IS NOT NULL THEN 'msg'
              ELSE 'none' END AS preview_kind,
            j.preview_dir,
            j.preview_party_id,
            j.preview_account_id,
            j.preview_on_behalf,
            j.preview_persona_id,
            j.preview_msg_kind,
            j.preview_actor_origin,
            j.preview_content_json,
            j.msg_author,
            j.msg_has_chan,
            j.msg_chan_party
          FROM resolved j
          LEFT JOIN conversation_preferences p ON p.workspace_id = ?1 AND p.user_id = ?2 AND p.space_id = j.id
        ), filtered AS (
          SELECT * FROM visible WHERE (?3 = -1 OR closed = ?3)
          AND (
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

pub fn list(r: &mut impl Read, filter: &Filter<'_>) -> Result<Page> {
    let known = serde_json::to_string(filter.known_systems).unwrap_or_else(|_| "[]".into());
    let providers = serde_json::to_string(filter.provider_systems).unwrap_or_else(|_| "[]".into());
    let args = [
        filter.workspace.into(),
        filter.user.into(),
        filter.closed.map_or(-1, i64::from).into(),
        filter.search.into(),
        filter.limit.unwrap_or(-1).into(),
        filter.offset.into(),
        filter.connection.into(),
        i64::from(filter.replied).into(),
        known.into(),
        providers.into(),
    ];
    let mut total = 0;
    r.db().query(
        &format!("{LIST} SELECT count(*) FROM filtered"),
        &Values(args.to_vec()),
        &mut |row| {
            total = row.get(0)?;
            Ok(())
        },
    )?;
    let mut rows = Vec::new();
    r.db().query(
        &format!(
            "{LIST} SELECT id,n,last,closed,coalesce(last_text,''),read_up_to,
                    preview_kind,preview_dir,preview_party_id,preview_account_id,
                    preview_on_behalf,preview_persona_id,msg_author,msg_chan_party,msg_has_chan,
                    preview_msg_kind,preview_actor_origin,preview_content_json
                    FROM filtered ORDER BY last DESC,space ASC LIMIT ?5 OFFSET ?6"
        ),
        &Values(args.to_vec()),
        &mut |row| {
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
                        .get::<Option<String>>(15)?
                        .unwrap_or_else(|| "message".into()),
                    actor_origin: row
                        .get::<Option<String>>(16)?
                        .unwrap_or_else(|| "unknown".into()),
                    content_json: row.get(17)?,
                },
                "msg" => PreviewSource::ThreadMessage {
                    author: row.get::<Option<String>>(12)?.unwrap_or_default(),
                    has_chan_meta: row.get::<Option<i64>>(14)?.unwrap_or(0) != 0,
                    chan_party_id: row.get(13)?,
                },
                _ => PreviewSource::None,
            };
            rows.push(Conversation {
                id: row.get(0)?,
                count: row.get(1)?,
                last: row.get(2)?,
                closed: row.get::<i64>(3)? != 0,
                text: row.get(4)?,
                preview,
                read_up_to: row.get(5)?,
            });
            Ok(())
        },
    )?;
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
        .and_where(Expr::col(("m", "direction")).eq("in"))
        .and_where(Expr::col(("m", "history")).is_null())
        .and_where(Expr::col(("m", "created")).gt(since))
        .and_where(Expr::exists(own).not())
        .take()
}

pub fn count_unseen(
    r: &mut impl Read,
    space: &str,
    user: &str,
    since: i64,
    cap: u64,
) -> Result<i64> {
    let limited = unseen(space, user, since)
        .column(("m", "id"))
        .limit(cap)
        .take();
    Ok(r.one(
        Query::select()
            .expr(Func::count(Expr::col(("limited", "id"))))
            .from_subquery(limited, "limited"),
        |row| row.get(0),
    )?
    .unwrap_or_default())
}

pub fn latest_unseen(
    r: &mut impl Read,
    space: &str,
    user: &str,
    since: i64,
) -> Result<Option<(String, i64)>> {
    r.one(
        unseen(space, user, since)
            .columns([("m", "id"), ("m", "created")])
            .order_by_columns([(("m", "created"), Order::Desc), (("m", "id"), Order::Desc)])
            .limit(1),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}
