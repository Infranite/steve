//! Personal read metadata and live projections, not another notification/event queue.
//! Page capabilities pin the full projection digest: a changing source explicitly invalidates a
//! traversal. Clients consume every page before replacing their baseline, and restart on conflict.
use crate::repo::window_cache::AttentionWindow;
pub use crate::repo::window_cache::{ATTENTION_WINDOW_CACHE_MAX, ATTENTION_WINDOW_TTL_SECS};
use crate::{Result, StoreError, W, feed, sha};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub const KINDS: [&str; 4] = ["replies", "pending", "feed", "channels"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub route: String,
    pub entity_id: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub event_id: String,
    pub created: i64,
    pub target: Target,
    pub source_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<i64>,
    /// Safe server default for a banner; a native explicit personal conversation opt-in may
    /// promote a generic channel indicator. Never inferred from Steve's role/quiet setting.
    pub notify: bool,
}
impl Entry {
    pub fn new(id: String, created: i64, route: &str, entity: String) -> Self {
        Self {
            event_id: id.clone(),
            source_id: id.clone(),
            id,
            created,
            target: Target {
                route: route.into(),
                entity_id: entity,
            },
            group_key: None,
            order: None,
            notify: true,
        }
    }
}
#[derive(Debug, Serialize)]
pub struct Category {
    pub kind: String,
    pub count: usize,
    pub unit: &'static str,
    pub available: bool,
    pub entries: Vec<Entry>,
    pub next_cursor: Option<String>,
    /// Only a completed traversal can issue an unchanged/read capability.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    pub revision: String,
    pub unchanged: bool,
}
pub(crate) fn epoch_on(c: &Connection) -> Result<String> {
    Ok(
        c.query_row("SELECT epoch FROM attention_meta WHERE id=1", [], |r| {
            r.get(0)
        })?,
    )
}

/// Only committed terminal final receipts for this caller's own main-conversation run.
/// Sequence is assigned at the run's final commit, not messages.rowid or a wall clock.
pub(crate) fn replies_on(c: &Connection, ws: &str, user: &str) -> Result<(Vec<Entry>, i64)> {
    feed::member_on(c, ws, user)?;
    let upper = c.query_row(
        "SELECT coalesce(max(seq),0) FROM thread_reply_commits WHERE workspace_id=? AND user_id=?",
        params![ws, user],
        |r| r.get(0),
    )?;
    let mut st = c.prepare_cached("SELECT q.message_id,q.seq,m.created FROM thread_reply_commits q
      JOIN messages m ON m.id=q.message_id JOIN thread_reply_receipts r ON r.id=q.receipt_id
      WHERE q.workspace_id=?1 AND q.user_id=?2 AND r.workspace_id=?1 AND r.user_id=?2
        AND r.outcome IN ('answered','handed_off','stopped','failed','unknown') AND m.workspace_id=?1 AND m.space='steve' AND m.author='steve'
        AND q.seq>coalesce((SELECT through_seq FROM thread_reply_reads WHERE workspace_id=?1 AND user_id=?2 AND space='steve'),0)
      ORDER BY q.seq DESC")?;
    let entries = st
        .query_map(params![ws, user], |r| {
            let id: String = r.get(0)?;
            let mut e = Entry::new(id.clone(), r.get(2)?, "", id);
            e.order = Some(r.get(1)?);
            Ok(e)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((entries, upper))
}

/// Resolve a retained reply navigation identity even after it was read. This is not a general
/// message lookup: unknown, foreign, channel and uncommitted/draft IDs all fail closed.
pub(crate) fn reply_on(c: &Connection, ws: &str, user: &str, id: &str) -> Result<(String, i64)> {
    feed::member_on(c, ws, user)?;
    c.query_row(
        "SELECT m.id,m.created FROM thread_reply_commits q
      JOIN messages m ON m.id=q.message_id JOIN thread_reply_receipts r ON r.id=q.receipt_id
      WHERE q.message_id=?1 AND q.workspace_id=?2 AND q.user_id=?3
        AND r.workspace_id=?2 AND r.user_id=?3 AND r.outcome IN ('answered','handed_off','stopped','failed','unknown')
        AND m.workspace_id=?2 AND m.space='steve' AND m.author='steve'",
        params![id, ws, user],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?
    .ok_or(StoreError::NotFound("attention reply"))
}

/// Exact pendingCards semantics: every open wait on an unsnoozed/unarchived item, plus
/// orphan waits, excluding confirm/mem and other members' (or orphaned) `goal_proposal` waits.
/// This follows web/src/store.ts pending()/allCards()/pendingCards(), not openDecisions count.
pub(crate) fn pending_on(c: &Connection, ws: &str, user: &str, now: i64) -> Result<Vec<Entry>> {
    feed::member_on(c, ws, user)?;
    let mut st = c.prepare_cached(
        "SELECT d.id,d.created FROM decisions d
       LEFT JOIN items i ON i.id=d.item_id AND i.workspace_id=d.workspace_id
       LEFT JOIN goal_proposals gp
         ON gp.id=d.subject_id AND gp.workspace_id=d.workspace_id AND d.subject_type=?4
       LEFT JOIN attention_type_reviews atr
         ON atr.id=d.subject_id AND atr.workspace_id=d.workspace_id AND d.subject_type=?5
       WHERE d.workspace_id=?1 AND d.status='open' AND NOT(d.kind='confirm' AND d.subject_type='mem')
         AND (d.subject_type<>?4 OR gp.owner=?3)
         AND (d.subject_type<>?5 OR atr.owner=?3)
         AND (i.id IS NULL OR (i.archived=0 AND NOT(
           json_valid(i.snooze) AND coalesce(json_extract(i.snooze,'$.until'),0)>?2
           AND coalesce(json_extract(i.snooze,'$.label'),'')<>'')))
       ORDER BY d.created DESC,d.id DESC",
    )?;
    Ok(st
        .query_map(
            params![
                ws,
                now,
                user,
                steve_types::GOAL_PROPOSAL_SUBJECT_TYPE,
                steve_types::ATTENTION_TYPE_REVIEW_SUBJECT_TYPE,
            ],
            |r| {
                let id: String = r.get(0)?;
                Ok(Entry::new(id.clone(), r.get(1)?, "inbox", id))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Indexed unread metadata maintained by Feed/read/membership triggers. No content is copied.
/// Scope revision/count are O(1); each keyset page loads at most limit candidates, irrespective
/// of historical/read row count. Runs purely on a read snapshot; snapshot/cursor tokens live in
/// the Store's bounded in-process LRU cache and never touch the SQLite writer connection.
#[allow(clippy::too_many_arguments)]
pub fn feed_page(
    r: &mut impl crate::Read,
    ws: &str,
    user: &str,
    cursor: Option<&str>,
    if_snapshot: Option<&str>,
    limit: usize,
    now: i64,
) -> Result<Category> {
    let conn = r.connection();
    feed::member_on(conn, ws, user)?;
    if !(1..=100).contains(&limit) || (cursor.is_some() && if_snapshot.is_some()) {
        return Err(StoreError::Conflict("Invalid Feed attention page".into()));
    }
    let (revision, count): (String, i64) = conn.query_row(
        "SELECT revision,unread_count FROM attention_feed_scopes WHERE workspace_id=? AND user_id=?",
        params![ws, user],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let before = if let Some(token) = cursor {
        let w = resolve(r, ws, user, "feed", token, now)?;
        if w.position <= 0 || w.revision != revision {
            return Err(StoreError::Conflict(
                "Attention snapshot changed; restart this category".into(),
            ));
        }
        Some(w.position)
    } else {
        None
    };
    let unchanged = if let Some(token) = if_snapshot {
        let w = resolve(r, ws, user, "feed", token, now)?;
        if w.position != 0 {
            return Err(StoreError::Conflict("Expected completed snapshot".into()));
        }
        w.revision == revision
    } else {
        false
    };
    let mut entries = vec![];
    if !unchanged {
        // Two query shapes avoid an optional-bound OR that defeats SQLite's keyset range seek.
        let bound = if before.is_some() {
            " AND u.seq<?3"
        } else {
            ""
        };
        let sql = format!(
            "SELECT e.id,e.seq,e.published_at,e.source_id,CASE WHEN e.source_type='notification' THEN json_extract(e.source_key,'$[1]') END
            FROM attention_feed_unread u JOIN feed_entries e ON e.id=u.entry_id
            WHERE u.workspace_id=?1 AND u.user_id=?2{bound} ORDER BY u.seq DESC LIMIT ?4"
        );
        let mut st = conn.prepare_cached(&sql)?;
        entries = st
            .query_map(params![ws, user, before, limit as i64], |row| {
                let id: String = row.get(0)?;
                let mut e = Entry::new(id.clone(), row.get(2)?, "feed", id);
                e.order = Some(row.get(1)?);
                e.source_id = row.get(3)?;
                e.group_key = row.get(4)?;
                Ok(e)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    // Probe the indexed next key, not count/offset over earlier pages.
    let more = if let Some(last) = entries.last() {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM attention_feed_unread WHERE workspace_id=? AND user_id=? AND seq<?)",
            params![ws, user, last.order],
            |row| row.get::<_, bool>(0),
        )?
    } else {
        false
    };
    let next_cursor = if more {
        Some(window(
            r,
            ws,
            user,
            "feed",
            &revision,
            0,
            entries.last().unwrap().order.unwrap(),
            now,
        )?)
    } else {
        None
    };
    let snapshot = if more {
        None
    } else {
        Some(window(r, ws, user, "feed", &revision, 0, 0, now)?)
    };
    Ok(Category {
        kind: "feed".into(),
        count: count as usize,
        unit: "entries",
        available: true,
        entries,
        next_cursor,
        snapshot,
        revision,
        unchanged,
    })
}

struct Window {
    revision: String,
    upper: i64,
    position: i64,
}
fn resolve(
    r: &impl crate::Read,
    ws: &str,
    user: &str,
    kind: &str,
    token: &str,
    now: i64,
) -> Result<Window> {
    let caches = r
        .window_caches()
        .ok_or_else(|| StoreError::Storage("attention window cache unavailable".into()))?;
    match caches.attention.resolve(token, now) {
        Some((w, _version)) if w.ws == ws && w.user == user && w.kind == kind => Ok(Window {
            revision: w.revision,
            upper: w.upper,
            position: w.position,
        }),
        _ => Err(StoreError::Conflict(
            "Invalid or expired attention capability for this scope/category".into(),
        )),
    }
}
#[allow(clippy::too_many_arguments)]
fn window(
    r: &impl crate::Read,
    ws: &str,
    user: &str,
    kind: &str,
    revision: &str,
    upper: i64,
    position: i64,
    now: i64,
) -> Result<String> {
    let caches = r
        .window_caches()
        .ok_or_else(|| StoreError::Storage("attention window cache unavailable".into()))?;
    Ok(caches.attention.issue(
        "aw",
        AttentionWindow {
            ws: ws.to_owned(),
            user: user.to_owned(),
            kind: kind.to_owned(),
            revision: revision.to_owned(),
            upper,
            position,
        },
        now,
    ))
}
#[allow(clippy::too_many_arguments)]
pub fn page(
    r: &mut impl crate::Read,
    ws: &str,
    user: &str,
    kind: &str,
    entries: Vec<Entry>,
    upper: i64,
    cursor: Option<&str>,
    if_snapshot: Option<&str>,
    limit: usize,
    now: i64,
) -> Result<Category> {
    feed::member_on(r.connection(), ws, user)?;
    if !KINDS.contains(&kind)
        || !(1..=100).contains(&limit)
        || (cursor.is_some() && if_snapshot.is_some())
    {
        return Err(StoreError::Conflict(
            "Invalid attention category, limit, or cursor combination".into(),
        ));
    }
    let revision = sha(&serde_json::to_string(&(ws, user, kind, upper, &entries))?);
    let position = if let Some(token) = cursor {
        let w = resolve(r, ws, user, kind, token, now)?;
        if w.position == 0 || w.revision != revision || w.upper != upper {
            return Err(StoreError::Conflict(
                "Attention snapshot changed; restart this category".into(),
            ));
        }
        usize::try_from(w.position)
            .map_err(|_| StoreError::Conflict("Invalid page position".into()))?
    } else {
        0
    };
    let unchanged = if let Some(token) = if_snapshot {
        let w = resolve(r, ws, user, kind, token, now)?;
        if w.position != 0 {
            return Err(StoreError::Conflict(
                "Expected an attention snapshot, not page cursor".into(),
            ));
        }
        w.revision == revision && w.upper == upper
    } else {
        false
    };
    let count = entries.len();
    let end = position.saturating_add(limit).min(count);
    if position > count {
        return Err(StoreError::Conflict(
            "Invalid attention page position".into(),
        ));
    }
    let snapshot = if unchanged || end == count {
        Some(window(r, ws, user, kind, &revision, upper, 0, now)?)
    } else {
        None
    };
    let next_cursor = if !unchanged && end < count {
        Some(window(
            r, ws, user, kind, &revision, upper, end as i64, now,
        )?)
    } else {
        None
    };
    Ok(Category {
        kind: kind.into(),
        count,
        unit: match kind {
            "replies" => "messages",
            "pending" => "cards",
            "feed" => "entries",
            _ => "conversations",
        },
        available: true,
        entries: if unchanged {
            vec![]
        } else {
            entries[position..end].to_vec()
        },
        next_cursor,
        snapshot,
        revision,
        unchanged,
    })
}

/// The client must supply the last reply actually shown, not merely the current head while a
/// conversation is focused. This acknowledges the visible prefix only; it never approves a card.
pub fn read_replies(
    tx: &mut W<'_>,
    ws: &str,
    user: &str,
    snapshot: &str,
    through_id: &str,
    now: i64,
) -> Result<bool> {
    feed::member_on(tx.conn, ws, user)?;
    let w = resolve(tx, ws, user, "replies", snapshot, now)?;
    if w.position != 0 {
        return Err(StoreError::Conflict("Expected replies snapshot".into()));
    }
    let seq: Option<i64> = tx.conn.query_row("SELECT q.seq FROM thread_reply_commits q
        JOIN thread_reply_receipts r ON r.id=q.receipt_id JOIN messages m ON m.id=q.message_id
        WHERE q.message_id=?1 AND q.workspace_id=?2 AND q.user_id=?3 AND q.seq<=?4
          AND r.workspace_id=?2 AND r.user_id=?3 AND r.outcome IN ('answered','handed_off','stopped','failed','unknown') AND m.space='steve' AND m.author='steve'",
        params![through_id,ws,user,w.upper], |r| r.get(0)).optional()?;
    let seq =
        seq.ok_or_else(|| StoreError::Conflict("Reply is not in this caller's snapshot".into()))?;
    let changed = tx.conn.execute("INSERT INTO thread_reply_reads(workspace_id,user_id,space,through_seq) VALUES(?,?,'steve',?)
        ON CONFLICT(workspace_id,user_id,space) DO UPDATE SET through_seq=excluded.through_seq
        WHERE excluded.through_seq>thread_reply_reads.through_seq",params![ws,user,seq])?;
    Ok(changed > 0)
}

pub fn epoch(r: &mut impl crate::Read) -> Result<String> {
    epoch_on(r.connection())
}

pub fn replies(r: &mut impl crate::Read, ws: &str, user: &str) -> Result<(Vec<Entry>, i64)> {
    replies_on(r.connection(), ws, user)
}

pub fn reply(r: &mut impl crate::Read, ws: &str, user: &str, id: &str) -> Result<(String, i64)> {
    reply_on(r.connection(), ws, user, id)
}

pub fn pending(r: &mut impl crate::Read, ws: &str, user: &str, now: i64) -> Result<Vec<Entry>> {
    pending_on(r.connection(), ws, user, now)
}

/// Typed counts of changes that happened since `(ws, user)`'s last-seen timestamp.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AttentionSinceCounts {
    pub done_count: u64,
    pub new_todos_count: u64,
    pub inferred_todos_count: u64,
    pub new_decisions_count: u64,
}

/// Computes typed away-summary counts strictly after `since` for workspace member `user`.
pub fn since_counts(
    r: &mut (impl crate::Read + crate::views::Views),
    ws: &str,
    user: &str,
    since: i64,
    now: i64,
) -> Result<AttentionSinceCounts> {
    use std::collections::HashSet;

    use steve_types::{DecisionStatus, DecisionTier};

    let (done_todos, done_items, new_todos, inferred_todos, hidden_items) = {
        let conn = r.connection();
        feed::member_on(conn, ws, user)?;

        let done_todos: i64 = conn.query_row(
            "SELECT count(*) FROM todos
             WHERE workspace_id = ?1 AND owner = ?2 AND kind = 'todo'
               AND state = 'done' AND COALESCE(closed, updated) > ?3",
            params![ws, user, since],
            |row| row.get(0),
        )?;
        let done_items: i64 = conn.query_row(
            "SELECT count(*) FROM items
             WHERE workspace_id = ?1 AND kind = 'task'
               AND phase = 'closed' AND outcome = 'completed'
               AND archived = 0 AND updated > ?2",
            params![ws, since],
            |row| row.get(0),
        )?;
        let new_todos: i64 = conn.query_row(
            "SELECT count(*) FROM todos
             WHERE workspace_id = ?1 AND owner = ?2 AND kind = 'todo'
               AND state = 'open' AND created > ?3
               AND (snooze_until IS NULL OR snooze_until <= ?4)",
            params![ws, user, since, now],
            |row| row.get(0),
        )?;
        let inferred_todos: i64 = conn.query_row(
            "SELECT count(*) FROM todos
             WHERE workspace_id = ?1 AND owner = ?2 AND kind = 'todo'
               AND state = 'open' AND origin_kind = 'inferred' AND created > ?3
               AND (snooze_until IS NULL OR snooze_until <= ?4)",
            params![ws, user, since, now],
            |row| row.get(0),
        )?;

        let mut hidden_items_st = conn.prepare_cached(
            "SELECT id FROM items
             WHERE workspace_id = ?1
               AND (archived <> 0 OR (
                 json_valid(snooze) AND coalesce(json_extract(snooze, '$.until'), 0) > ?2
                 AND coalesce(json_extract(snooze, '$.label'), '') <> ''
               ))",
        )?;
        let hidden_items: HashSet<String> = hidden_items_st
            .query_map(params![ws, now], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        (
            done_todos,
            done_items,
            new_todos,
            inferred_todos,
            hidden_items,
        )
    };

    let decisions = r.decision_views().open_in_workspace_since(ws, since)?;
    let new_decisions_count = decisions
        .into_iter()
        .filter(|d| {
            d.status == DecisionStatus::Open
                && d.tier == DecisionTier::Decide
                && !(d.kind == "confirm" && d.subject_type == "mem")
                && d.is_visible_to(Some(user))
                && d.item_id
                    .as_ref()
                    .is_none_or(|id| !hidden_items.contains(id.as_str()))
        })
        .count() as u64;

    Ok(AttentionSinceCounts {
        done_count: done_todos.max(0) as u64 + done_items.max(0) as u64,
        new_todos_count: new_todos.max(0) as u64,
        inferred_todos_count: inferred_todos.max(0) as u64,
        new_decisions_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest::{TodoFields, TodoInput, Todos};
    use crate::{NoPublisher, Store, UserRows};

    #[test]
    fn since_counts_filters_by_member_timestamp_and_decision_tier() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("steve.sqlite3");
        let store = Store::open(&db, NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let since = 10_000_i64;
        let now = since + 3_600_000;
        store
            .write(|w| {
                UserRows(w).insert("u1", "default", "sub1", "Alice", "owner", 1)?;
                UserRows(w).insert("u2", "default", "sub2", "Bob", "member", 1)?;
                w.members().add("default", "u1", "owner", 1)?;
                w.members().add("default", "u2", "member", 1)?;

                let sample_src = || steve_types::SourceRef::FlowSource {
                    connection_id: Some("digest".into()),
                    source: "digest".into(),
                    scope_ext_id: Some("sp_test".into()),
                };
                // Todos for u1: 1 completed after `since`, 2 open after `since` (1 inferred), 1 before `since`.
                let td_old = Todos(w).insert(TodoInput {
                    ws: "default",
                    owner: "u1",
                    fields: &TodoFields {
                        text: "old".into(),
                        kind: "todo".into(),
                        ..Default::default()
                    },
                    origin: steve_types::TodoOrigin::requested_owner(),
                    writer: "u1",
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
                    now: since - 100,
                })?;
                let _ = td_old;
                let td_done = Todos(w).insert(TodoInput {
                    ws: "default",
                    owner: "u1",
                    fields: &TodoFields {
                        text: "done".into(),
                        kind: "todo".into(),
                        ..Default::default()
                    },
                    origin: steve_types::TodoOrigin::requested_owner(),
                    writer: "u1",
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
                    now: since + 50,
                })?;
                Todos(w).set_state("default", &td_done, "done", None, since + 200)?;
                Todos(w).insert(TodoInput {
                    ws: "default",
                    owner: "u1",
                    fields: &TodoFields {
                        text: "mine".into(),
                        kind: "todo".into(),
                        ..Default::default()
                    },
                    origin: steve_types::TodoOrigin::requested_owner(),
                    writer: "u1",
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
                    now: since + 300,
                })?;
                Todos(w).insert(TodoInput {
                    ws: "default",
                    owner: "u1",
                    fields: &TodoFields {
                        text: "inferred".into(),
                        kind: "todo".into(),
                        ..Default::default()
                    },
                    origin: steve_types::TodoOrigin::inferred(sample_src()),
                    writer: "bot_digest",
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
                    now: since + 400,
                })?;
                // Snoozed todo past `now` must be excluded from new & inferred away counts.
                Todos(w).insert(TodoInput {
                    ws: "default",
                    owner: "u1",
                    fields: &TodoFields {
                        text: "snoozed inferred".into(),
                        kind: "todo".into(),
                        snooze_until: Some(now + 60_000),
                        ..Default::default()
                    },
                    origin: steve_types::TodoOrigin::inferred(sample_src()),
                    writer: "bot_digest",
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
                    now: since + 420,
                })?;
                // Another user's todo must not leak into u1's counts.
                Todos(w).insert(TodoInput {
                    ws: "default",
                    owner: "u2",
                    fields: &TodoFields {
                        text: "other".into(),
                        kind: "todo".into(),
                        ..Default::default()
                    },
                    origin: steve_types::TodoOrigin::inferred(sample_src()),
                    writer: "bot_digest",
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
                    now: since + 450,
                })?;

                // Items: 1 finished after `since`, 1 archived finished (excluded), 1 snoozed active (excluded for decisions).
                let snooze_json = format!(r#"{{"until":{},"label":"tomorrow"}}"#, now + 60_000);
                w.conn.execute(
                    "INSERT INTO items(id,workspace_id,no,kind,title,outcome,phase,archived,snooze,created,updated)
                     VALUES('ST-1','default',1,'task','Done task','completed','closed',0,NULL,?1,?2),
                           ('ST-2','default',2,'task','Arch task','completed','closed',1,NULL,?1,?2),
                           ('ST-3','default',3,'task','Snoozed task',NULL,'active',0,?3,?1,?2)",
                    params![since - 50, since + 500, snooze_json],
                )?;

                // Decisions: 1 open Decide on active/done ST-1 after `since`, 1 on archived ST-2 (excluded),
                // 1 on snoozed ST-3 (excluded), 1 confirm/mem (excluded), 1 before `since`.
                w.conn.execute(
                    "INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,item_id,question,options,status,requested_by,created)
                     VALUES('dec_new','default','ask','item','ST-1','ST-1','Ship?','[\"yes\"]','open','steve',?1),
                           ('dec_arch','default','ask','item','ST-2','ST-2','Arch?','[\"yes\"]','open','steve',?1),
                           ('dec_snoozed','default','ask','item','ST-3','ST-3','Wait?','[\"yes\"]','open','steve',?1),
                           ('dec_mem','default','confirm','mem','m1',NULL,'Remember?','[\"yes\"]','open','steve',?1),
                           ('dec_old','default','ask','item','ST-1','ST-1','Old?','[\"yes\"]','open','steve',?2)",
                    params![since + 600, since - 10],
                )?;

                // Goal proposal owned by u1 counts in u1's away decisions; u2's proposal must not leak to u1.
                let gp_u1 = crate::goals::GoalProposals(w).insert(&crate::goals::NewGoalProposal {
                    ws: "default",
                    owner: "u1",
                    text: "Alice goal",
                    target_date: None,
                    matter_id: None,
                    reason: None,
                    now: since + 650,
                })?;
                let gp_u2 = crate::goals::GoalProposals(w).insert(&crate::goals::NewGoalProposal {
                    ws: "default",
                    owner: "u2",
                    text: "Bob goal",
                    target_date: None,
                    matter_id: None,
                    reason: None,
                    now: since + 650,
                })?;
                w.conn.execute(
                    "INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,item_id,question,options,status,requested_by,created)
                     VALUES('dec_gp_u1','default','propose','goal_proposal',?1,NULL,'Goal u1?','[\"accept\",\"dismiss\"]','open','steve',?3),
                           ('dec_gp_u2','default','propose','goal_proposal',?2,NULL,'Goal u2?','[\"accept\",\"dismiss\"]','open','steve',?3)",
                    params![gp_u1, gp_u2, since + 660],
                )?;
                Ok::<(), crate::StoreError>(())
            })
            .unwrap();

        let counts = store
            .read(|r| since_counts(r, "default", "u1", since, now))
            .unwrap();
        assert_eq!(
            counts,
            AttentionSinceCounts {
                done_count: 2, // td_done + ST-1
                new_todos_count: 2,
                inferred_todos_count: 1,
                new_decisions_count: 2, // dec_new + dec_gp_u1 (dec_gp_u2 isolated)
            }
        );
    }

    #[test]
    fn pending_and_pending_count_isolate_goal_proposals_and_fail_closed_on_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("steve.sqlite3");
        let store = Store::open(&db, NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let since = 10_000_i64;
        let now = since + 60_000;
        store
            .write(|w| {
                w.conn.execute(
                    "INSERT INTO workspaces(id, name, created) VALUES ('ws_other', 'Other', 1)",
                    [],
                )?;
                UserRows(w).insert("u1", "default", "sub1", "Alice", "owner", 1)?;
                UserRows(w).insert("u2", "default", "sub2", "Bob", "member", 1)?;
                w.members().add("default", "u1", "owner", 1)?;
                w.members().add("default", "u2", "member", 1)?;
                w.members().add("ws_other", "u1", "owner", 1)?;

                let gp_u1 = crate::goals::GoalProposals(w).insert(&crate::goals::NewGoalProposal {
                    ws: "default",
                    owner: "u1",
                    text: "Alice goal",
                    target_date: None,
                    matter_id: None,
                    reason: None,
                    now: since + 100,
                })?;
                let gp_u2 = crate::goals::GoalProposals(w).insert(&crate::goals::NewGoalProposal {
                    ws: "default",
                    owner: "u2",
                    text: "Bob goal",
                    target_date: None,
                    matter_id: None,
                    reason: None,
                    now: since + 100,
                })?;
                let gp_foreign_ws =
                    crate::goals::GoalProposals(w).insert(&crate::goals::NewGoalProposal {
                        ws: "ws_other",
                        owner: "u1",
                        text: "Other workspace goal",
                        target_date: None,
                        matter_id: None,
                        reason: None,
                        now: since + 100,
                    })?;

                w.conn.execute(
                    "INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,item_id,question,options,status,requested_by,created)
                     VALUES('dec_shared','default','ask','item','ST-shared',NULL,'Shared?','[\"yes\"]','open','steve',?4),
                           ('dec_gp_u1','default','propose','goal_proposal',?1,NULL,'Goal u1?','[\"accept\",\"dismiss\"]','open','steve',?4),
                           ('dec_gp_u2','default','propose','goal_proposal',?2,NULL,'Goal u2?','[\"accept\",\"dismiss\"]','open','steve',?4),
                           ('dec_gp_orphan','default','propose','goal_proposal','gp_missing',NULL,'Orphan?','[\"accept\",\"dismiss\"]','open','steve',?4),
                           ('dec_gp_cross_ws','default','propose','goal_proposal',?3,NULL,'Cross ws?','[\"accept\",\"dismiss\"]','open','steve',?4)",
                    params![gp_u1, gp_u2, gp_foreign_ws, since + 200],
                )?;
                Ok::<(), crate::StoreError>(())
            })
            .unwrap();

        let (mut u1_ids, u1_count, u1_since) = store
            .read(|r| {
                let ids = pending(r, "default", "u1", now)?
                    .into_iter()
                    .map(|e| e.id)
                    .collect::<Vec<_>>();
                let count = crate::AttentionReads(r).pending_count("default", "u1", now)?;
                let away = since_counts(r, "default", "u1", since, now)?;
                Ok::<_, crate::StoreError>((ids, count, away.new_decisions_count))
            })
            .unwrap();
        u1_ids.sort();
        assert_eq!(u1_ids, vec!["dec_gp_u1", "dec_shared"]);
        assert_eq!(u1_count, 2);
        assert_eq!(u1_since, 2);

        let (mut u2_ids, u2_count, u2_since) = store
            .read(|r| {
                let ids = pending(r, "default", "u2", now)?
                    .into_iter()
                    .map(|e| e.id)
                    .collect::<Vec<_>>();
                let count = crate::AttentionReads(r).pending_count("default", "u2", now)?;
                let away = since_counts(r, "default", "u2", since, now)?;
                Ok::<_, crate::StoreError>((ids, count, away.new_decisions_count))
            })
            .unwrap();
        u2_ids.sort();
        assert_eq!(u2_ids, vec!["dec_gp_u2", "dec_shared"]);
        assert_eq!(u2_count, 2);
        assert_eq!(u2_since, 2);
    }
}
