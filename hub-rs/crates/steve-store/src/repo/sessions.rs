//! Sessions, their event log and queued messages.

use super::Cached;
use std::collections::HashSet;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Sets, all, exists, must, one};
use crate::types::{double, json_or};
use crate::{Event, FileRef, Queued, Result, Session, SessionStop, Store, now, sha, uid};
use steve_types::{EffortMapping, ReasoningEffort};

fn effort_patch<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<ReasoningEffort>, D::Error> {
    Ok(Some(
        Option::<ReasoningEffort>::deserialize(d)?.unwrap_or_default(),
    ))
}

impl Store {
    pub fn sessions(&self) -> Sessions<'_> {
        Sessions(self)
    }
    pub fn events(&self) -> Events<'_> {
        Events(self)
    }
    pub fn queued(&self) -> QueuedRepo<'_> {
        QueuedRepo(self)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewSession {
    pub workspace_id: String,
    pub item_id: Option<String>,
    #[serde(default)]
    pub cycle: i64,
    pub bot_id: Option<String>,
    pub harness: String,
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    pub cwd: String,
    pub title: String,
    /// The MCP bearer token; only its hash is stored.
    pub token: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SessionPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub acp_session_id: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub used: Option<Option<i64>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub size: Option<Option<i64>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub cost: Option<Option<f64>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub model: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "effort_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub effort_mapping: Option<Option<EffortMapping>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub item_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// A local Claude Code / Codex session copied in read-only (system.ts `importLocal`).
#[derive(Debug, Clone, Default)]
pub struct ImportedSession {
    pub workspace_id: String,
    pub harness: String,
    pub cwd: String,
    pub title: String,
    /// e.g. `本机 Claude Code`
    pub source: String,
    pub import_key: String,
    /// when the local session happened (becomes `created`)
    pub created: i64,
}

pub struct Sessions<'a>(&'a Store);

const SESSION: &str = "SELECT * FROM sessions WHERE id = ?";

impl Sessions<'_> {
    /// The newest logical turn, even if its current attempt already settled.
    pub fn latest_turn(&self, session: &str) -> Result<Option<String>> {
        self.0.read_conn(|c| one(
            c,
            "SELECT turn_id FROM runtime_turns WHERE session_id=? ORDER BY created DESC,rowid DESC LIMIT 1",
            [session],
            |r| r.get(0),
        ))
    }

    pub fn turn_of_attempt(&self, attempt: &str) -> Result<Option<String>> {
        self.0.read_conn(|c| {
            one(
                c,
                "SELECT turn_id FROM runtime_attempts WHERE attempt_id=?",
                [attempt],
                |r| r.get(0),
            )
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<Session>> {
        self.0
            .read_conn(|c| one(c, SESSION, [id], Session::from_row))
    }

    /// The session whose MCP token this is.
    pub fn by_token(&self, token: &str) -> Result<Option<Session>> {
        self.0.read_conn(|c| {
            one(
                c,
                // an ended session's token opens nothing: whatever still holds it is a leftover
                "SELECT * FROM sessions WHERE token_hash = ? AND status <> 'ended'",
                [sha(token)],
                Session::from_row,
            )
        })
    }

    pub fn of_item(&self, item_id: &str) -> Result<Vec<Session>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT * FROM sessions WHERE item_id = ? ORDER BY no",
                [item_id],
                Session::from_row,
            )
        })
    }

    /// Most recently updated first: 300 per workspace, or 1000 across all.
    pub fn list(&self, ws: Option<&str>) -> Result<Vec<Session>> {
        self.0.read_conn(|c| match ws {
            Some(ws) => all(
                c,
                "SELECT * FROM sessions WHERE workspace_id = ? ORDER BY updated DESC LIMIT 300",
                [ws],
                Session::from_row,
            ),
            None => all(
                c,
                "SELECT * FROM sessions ORDER BY updated DESC LIMIT 1000",
                [],
                Session::from_row,
            ),
        })
    }

    /// Status `starting`; `no` is the next number among the item's sessions (1 without an item).
    pub fn create(&self, p: &NewSession) -> Result<Session> {
        self.0.write_conn(|w| {
            let (id, t) = (uid("ses"), now());
            let (no, cycle) = match &p.item_id {
                Some(item) => {
                    let n: i64 = w.c.row(
                        "SELECT count(*) FROM sessions WHERE item_id = ?",
                        [item],
                        |r| r.get(0),
                    )?;
                    let c = if p.cycle > 0 {
                        p.cycle
                    } else {
                        one(w.c, "SELECT cycle FROM items WHERE id = ?", [item], |r| {
                            r.get::<_, i64>(0)
                        })?
                        .unwrap_or(1)
                    };
                    (n + 1, c)
                }
                None => (1, p.cycle.max(1)),
            };
            w.c.run(
                "INSERT INTO sessions (id, workspace_id, item_id, cycle, no, bot_id, harness, model, reasoning_effort, cwd, status, token_hash, title, created, updated) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'starting', ?, ?, ?, ?)",
                params![id, p.workspace_id, p.item_id, cycle, no, p.bot_id, p.harness, p.model, p.reasoning_effort.as_str(), p.cwd, sha(&p.token), p.title, t, t],
            )?;
            w.publish(steve_types::DomainEvent::from(
                steve_types::WorkEvent::Session {
                    ws: p.workspace_id.clone().into(),
                    id: id.clone().into(),
                    item_id: {
                        let value: Option<Option<String>> = Some(p.item_id.clone());
                        value.map(|value| value.map(Into::into))
                    },
                },
            ));
            must(one(w.c, SESSION, [&id], Session::from_row)?)
        })
    }

    /// Sets the given fields and `updated`; an empty patch does nothing.
    pub fn patch(&self, id: &str, p: &SessionPatch) -> Result<()> {
        self.0.write(|_| {
            self.0.write_conn(|w| {
                let mut s = Sets::default();
                s.val("status", p.status.clone())
                    .null("acp_session_id", p.acp_session_id.clone())
                    .null("used", p.used)
                    .null("size", p.size)
                    .null("cost", p.cost)
                    .null("model", p.model.clone())
                    .val(
                        "reasoning_effort",
                        p.reasoning_effort.map(|e| e.as_str().to_owned()),
                    )
                    .null(
                        "effort_mapping",
                        p.effort_mapping
                            .as_ref()
                            .map(|m| m.as_ref().map(serde_json::to_string).transpose())
                            .transpose()?,
                    )
                    .val("title", p.title.clone())
                    .null("item_id", p.item_id.clone())
                    .val("no", p.no)
                    .val("cycle", p.cycle)
                    .val("cwd", p.cwd.clone());
                if s.is_empty() {
                    return Ok(());
                }
                w.c.prepare_cached(&format!(
                    "UPDATE sessions SET {}, updated = ? WHERE id = ?",
                    s.sql()
                ))?
                .execute(rusqlite::params_from_iter(
                    s.params([now().into(), id.to_string().into()]),
                ))?;
                if p.status.as_deref() == Some("ended") {
                    self.retire_queue(id)?;
                }
                let item_id = one(
                    w.c,
                    "SELECT item_id FROM sessions WHERE id = ?",
                    [id],
                    |r| r.get::<_, Option<String>>(0),
                )?;
                if let Some(ws) = crate::repo::one(
                    w.c,
                    "SELECT workspace_id FROM sessions WHERE id = ?",
                    [id],
                    |r| r.get::<_, String>(0),
                )? {
                    w.publish(steve_types::DomainEvent::from(
                        steve_types::WorkEvent::Session {
                            ws: ws.into(),
                            id: id.into(),
                            item_id: {
                                let value: Option<Option<String>> = item_id;
                                value.map(|value| value.map(Into::into))
                            },
                        },
                    ));
                }
                Ok(())
            })
        })
    }

    /// End/handoff discards unsent input, including the initial protocol. A successor receives
    /// a fresh protocol; replaying this queue would give it obsolete Bot/session instructions.
    /// Also used to repair queues left on ended sessions by earlier builds.
    pub fn retire_queue(&self, id: &str) -> Result<()> {
        self.0.write(|w| {
            if self.get(id)?.is_none_or(|s| s.status != "ended") {
                return Err(crate::StoreError::Conflict("只能清理已结束会话的旧队列。".into()));
            }
            let n = discard_queue_in(w, id)?;
            if n > 0 {
                self.0.events().add(id, "system", serde_json::json!({
                    "text": format!("会话已结束，已丢弃 {n} 条未发送消息；新会话使用新的任务说明。"),
                    "discarded_queued": n
                }))?;
            }
            let cards = self.0.read_conn(|c| all(c, "SELECT * FROM decisions WHERE session_id=?", [id], crate::Decision::from_row))?;
            for d in cards.into_iter().filter(|d| d.status == steve_types::DecisionStatus::Open && d.subject_type == crate::SESSION_START_FAILURE) {
                self.0.decisions().resolve(&d.id, &serde_json::json!({"superseded":"会话已结束"}), crate::decision_repo::DecisionChange::Expire, None)?;
            }
            Ok(())
        })
    }

    /// Sessions in `ws` with an event whose JSON contains `q` (unescaped LIKE, as in TS), at most 200.
    pub fn search(&self, ws: &str, q: &str) -> Result<Vec<String>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT s.id FROM sessions s WHERE s.workspace_id = ?1 AND (EXISTS (SELECT 1 FROM events e WHERE e.session_id = s.id AND e.data LIKE ?2) OR EXISTS (SELECT 1 FROM event_payloads p WHERE p.session_id = s.id AND p.data LIKE ?2)) LIMIT 200",
                [ws.to_string(), format!("%{q}%")],
                |r| r.get(0),
            )
        })
    }

    /// Replaces the MCP token hash (orchestrator `rotateToken`). No event.
    pub fn rotate_token(&self, id: &str, token: &str) -> Result<()> {
        self.0.write_conn(|w| {
            w.c.run(
                "UPDATE sessions SET token_hash = ? WHERE id = ?",
                [sha(token), id.to_string()],
            )?;
            Ok(())
        })
    }
}

/// Sentinel cycle assigned to sessions of an undone reopen so they never match any live
/// item cycle (`items.cycle >= 1`) even if the item later reopens to the same cycle number.
pub const UNDONE_SESSION_CYCLE: i64 = 0;

/// Permanently isolates every session of `item_id` at or above `min_cycle` by setting
/// `cycle = UNDONE_SESSION_CYCLE` (`0`) and discarding queued messages inside `w`.
/// Returns `(session_id, was_not_ended)` so the caller can stop/end/release active runtimes.
pub fn retire_undone_cycle_sessions_in(
    w: &mut crate::W<'_>,
    item_id: &str,
    min_cycle: i64,
) -> Result<Vec<(String, bool)>> {
    use crate::contract::Q;
    use sea_query::{Expr, ExprTrait, Order, Query};

    let rows: Vec<(String, String, String)> = w.all(
        Query::select()
            .columns(["id", "workspace_id", "status"])
            .from("sessions")
            .and_where(Expr::col("item_id").eq(item_id))
            .and_where(Expr::col("cycle").gte(min_cycle))
            .order_by("no", Order::Asc),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let at = now();
    w.exec(
        Query::update()
            .table("sessions")
            .value("cycle", UNDONE_SESSION_CYCLE)
            .value("updated", at)
            .and_where(Expr::col("item_id").eq(item_id))
            .and_where(Expr::col("cycle").gte(min_cycle)),
    )?;
    let mut out = Vec::with_capacity(rows.len());
    for (sid, ws, status) in rows {
        let _ = discard_queue_in(w, &sid)?;
        w.emit(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Session {
                ws: ws.into(),
                id: sid.clone().into(),
                item_id: Some(Some(item_id.into())),
            },
        ));
        out.push((sid, status != "ended"));
    }
    Ok(out)
}

/// Typed refusal reasons for [`link_session_to_item_in`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLinkRefusal {
    SessionNotFound,
    ItemNotFound,
    AlreadyBound,
    Ended,
    Readonly,
    ItemNotTask,
    ItemClosed,
    ItemClosing,
}

/// Atomically verifies session & target item preconditions and links an unbound, live, writable
/// session to an open `task` item's current cycle inside `w`.
pub fn link_session_to_item_in(
    w: &mut crate::W<'_>,
    ws: &str,
    session_id: &str,
    item_id: &str,
) -> Result<std::result::Result<String, SessionLinkRefusal>> {
    use crate::contract::Q;
    use sea_query::{Expr, ExprTrait, Func, Query};

    let session: Option<(String, Option<String>, String, i64)> = w.one(
        Query::select()
            .columns(["workspace_id", "item_id", "status", "readonly"])
            .from("sessions")
            .and_where(Expr::col("id").eq(session_id)),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let Some((s_ws, s_item, s_status, s_readonly)) = session.filter(|(s_ws, ..)| s_ws == ws) else {
        return Ok(Err(SessionLinkRefusal::SessionNotFound));
    };
    if s_item.as_deref().is_some_and(|v| !v.is_empty()) {
        return Ok(Err(SessionLinkRefusal::AlreadyBound));
    }
    if s_status == "ended" {
        return Ok(Err(SessionLinkRefusal::Ended));
    }
    if s_readonly != 0 {
        return Ok(Err(SessionLinkRefusal::Readonly));
    }

    let item: Option<(String, String, String, String, i64)> = w.one(
        Query::select()
            .columns(["id", "workspace_id", "kind", "phase", "cycle"])
            .from("items")
            .and_where(Expr::col("id").eq(item_id)),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let Some((iid, _, kind, phase, cycle)) = item.filter(|(_, i_ws, ..)| i_ws == ws) else {
        return Ok(Err(SessionLinkRefusal::ItemNotFound));
    };
    if kind != "task" {
        return Ok(Err(SessionLinkRefusal::ItemNotTask));
    }
    if phase == "closed" {
        return Ok(Err(SessionLinkRefusal::ItemClosed));
    }
    if phase == "closing" {
        return Ok(Err(SessionLinkRefusal::ItemClosing));
    }

    let count: i64 = w
        .one(
            Query::select()
                .expr(Func::count(Expr::col("id")))
                .from("sessions")
                .and_where(Expr::col("item_id").eq(&iid)),
            |r| r.get(0),
        )?
        .unwrap_or(0);
    w.exec(
        Query::update()
            .table("sessions")
            .value("item_id", iid.as_str())
            .value("cycle", cycle)
            .value("no", count + 1)
            .value("updated", now())
            .and_where(Expr::col("id").eq(session_id)),
    )?;
    w.emit(steve_types::DomainEvent::from(
        steve_types::WorkEvent::Session {
            ws: s_ws.into(),
            id: session_id.into(),
            item_id: Some(Some(iid.clone().into())),
        },
    ));
    Ok(Ok(iid))
}

impl Sessions<'_> {
    /// How the session's last turn ended and whether you stopped it (`session_stops`).
    pub fn stop(&self, id: &str) -> Result<Option<SessionStop>> {
        self.0.read_conn(|c| {
            Ok(c.query_row(
                "SELECT attempt, stop_reason, error, yours, stop_asked, ended, seq, asked_seq FROM session_stops WHERE session_id = ?",
                [id],
                |r| {
                    Ok(SessionStop {
                        attempt: r.get(0)?,
                        stop_reason: r.get(1)?,
                        error: r.get(2)?,
                        yours: r.get::<_, i64>(3)? != 0,
                        stop_asked: r.get(4)?,
                        ended: r.get(5)?,
                        seq: r.get(6)?,
                        asked_seq: r.get(7)?,
                    })
                },
            )
            .optional()?)
        })
    }

    /// You asked to stop the session's turn `attempt` (`""`: none named; `None`: nothing was
    /// stopped after all). Kept until a turn ends, with the session's last event then.
    pub fn stop_asked(&self, id: &str, attempt: Option<&str>) -> Result<()> {
        self.0.write_conn(|w| {
            w.c.run(
                "INSERT INTO session_stops (session_id, stop_asked, asked_seq, updated) VALUES (?1, ?2, (SELECT COALESCE(MAX(seq), 0) FROM events WHERE session_id = ?1), ?3) ON CONFLICT(session_id) DO UPDATE SET stop_asked = ?2, asked_seq = excluded.asked_seq, updated = ?3",
                params![id, attempt, now()],
            )?;
            Ok(())
        })
    }

    /// A turn of the session ended: how, and whether it was the one you stopped (a Stop asked for
    /// it is used up either way).
    pub fn stop_ended(
        &self,
        id: &str,
        attempt: Option<&str>,
        stop_reason: &str,
        error: Option<&str>,
        yours: bool,
    ) -> Result<()> {
        let at = now();
        self.0.write_conn(|w| {
            w.c.run(
                "INSERT INTO session_stops (session_id, attempt, stop_reason, error, yours, stop_asked, ended, seq, updated) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, (SELECT MAX(seq) FROM events WHERE session_id = ?1), ?6) ON CONFLICT(session_id) DO UPDATE SET attempt = ?2, stop_reason = ?3, error = ?4, yours = ?5, stop_asked = NULL, asked_seq = NULL, ended = ?6, seq = excluded.seq, updated = ?6 WHERE session_stops.stop_reason IS NOT 'session_start' OR ?3='session_start'",
                params![id, attempt, stop_reason, error, yours as i64, at],
            )?;
            Ok(())
        })
    }

    /// The end of the session's turn `attempt` came (`session_turns`): `true` the first time,
    /// `false` when it was recorded already (the same end told again, also after a restart).
    pub fn turn_ended(&self, id: &str, attempt: &str, stop_reason: &str) -> Result<bool> {
        let at = now();
        self.0.write_conn(|w| {
            let n = w.c.execute(
                "INSERT INTO session_turns (session_id, attempt, stop_reason, ended, updated) VALUES (?1, ?2, ?3, ?4, ?4) ON CONFLICT(session_id, attempt) DO UPDATE SET stop_reason = ?3, ended = ?4, updated = ?4 WHERE ended IS NULL",
                params![id, attempt, stop_reason, at],
            )?;
            Ok(n > 0)
        })
    }

    /// The graph stopped the session's turn `attempt` (a pause): kept until that turn's end comes.
    pub fn turn_paused(&self, id: &str, attempt: &str) -> Result<()> {
        self.0.write_conn(|w| {
            w.c.execute(
                "INSERT INTO session_turns (session_id, attempt, paused, updated) VALUES (?1, ?2, 1, ?3) ON CONFLICT(session_id, attempt) DO UPDATE SET paused = 1, updated = ?3",
                params![id, attempt, now()],
            )?;
            Ok(())
        })
    }

    /// The session's turns a pause stopped whose mark still stands.
    pub fn turns_paused(&self, id: &str) -> Result<Vec<String>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT attempt FROM session_turns WHERE session_id = ? AND paused = 1 ORDER BY updated, attempt",
                [id],
                |r| r.get(0),
            )
        })
    }

    /// A pause's mark of the session's turn `attempt` goes (`None`: every turn's).
    pub fn turn_unpaused(&self, id: &str, attempt: Option<&str>) -> Result<()> {
        self.0.write_conn(|w| {
            w.c.execute(
                "UPDATE session_turns SET paused = 0, updated = ?3 WHERE session_id = ?1 AND paused = 1 AND (?2 IS NULL OR attempt = ?2)",
                params![id, attempt, now()],
            )?;
            Ok(())
        })
    }

    /// Import keys already used (system.ts `localSessions`).
    pub fn import_keys(&self) -> Result<HashSet<String>> {
        self.0.read_conn(|c| {
            let v: Vec<String> = all(
                c,
                "SELECT import_key FROM sessions WHERE import_key IS NOT NULL",
                [],
                |r| r.get(0),
            )?;
            Ok(v.into_iter().collect())
        })
    }

    pub fn is_imported(&self, key: &str) -> Result<bool> {
        self.0
            .read_conn(|c| exists(c, "SELECT 1 FROM sessions WHERE import_key = ?", [key]))
    }

    /// Inserts an ended, read-only, unlinked session and returns its id. No event: the caller adds the
    /// events and then publishes `session` (without `item_id`), as system.ts does.
    pub fn insert_imported(&self, p: &ImportedSession) -> Result<String> {
        self.0.write_conn(|w| {
            let id = uid("ses");
            w.c.run(
                "INSERT INTO sessions (id, workspace_id, item_id, no, bot_id, harness, model, cwd, status, token_hash, title, source, readonly, import_key, created, updated) VALUES (?, ?, NULL, 0, NULL, ?, NULL, ?, 'ended', ?, ?, ?, 1, ?, ?, ?)",
                params![id, p.workspace_id, p.harness, p.cwd, sha(&uid("ro")), p.title, p.source, p.import_key, p.created, now()],
            )?;
            Ok(id)
        })
    }

    /// Deletes a session with its events and queue (system.ts `removeImported`, after its readonly check).
    pub fn remove(&self, id: &str) -> Result<()> {
        self.0.write_conn(|w| {
            let transaction = w.tx()?;
            let tx = transaction.connection();
            tx.run("DELETE FROM events WHERE session_id = ?", [id])?;
            tx.run("DELETE FROM queued WHERE session_id = ?", [id])?;
            // its view in shadow names other directories of the machine: it goes with it
            tx.run("DELETE FROM view_shadow WHERE session_id = ?", [id])?;
            let ws = one(
                tx,
                "SELECT workspace_id FROM sessions WHERE id = ?",
                [id],
                |r| r.get::<_, String>(0),
            )?;
            tx.run("DELETE FROM sessions WHERE id = ?", [id])?;
            transaction.commit()?;
            if let Some(ws) = ws {
                w.publish(steve_types::DomainEvent::from(
                    steve_types::WorkEvent::Session {
                        ws: ws.into(),
                        id: id.into(),
                        item_id: {
                            let value: Option<Option<String>> = None;
                            value.map(|value| value.map(Into::into))
                        },
                    },
                ));
            }

            Ok(())
        })
    }
}

fn ensure_open(c: &rusqlite::Connection, session: &str) -> Result<()> {
    let ended: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND status='ended')",
        [session],
        |r| r.get(0),
    )?;
    if ended {
        return Err(crate::StoreError::Conflict(
            "已结束的会话不能接收新消息，请使用当前会话。".into(),
        ));
    }
    Ok(())
}

pub struct Events<'a>(&'a Store);

/// Events [`Events::compact`] reads and rewrites per transaction.
const COMPACT_PAGE: i64 = 200;

fn event_row(r: &rusqlite::Row) -> rusqlite::Result<Event> {
    Ok(Event {
        seq: r.get(0)?,
        ts: r.get(1)?,
        kind: r.get(2)?,
        data: json_or(r.get(3)?, Value::Null),
    })
}

fn hydrate_event(c: &rusqlite::Connection, session: &str, e: &mut Event) -> Result<()> {
    // Only `steve.v1` tool events are normalized; high-frequency small text chunks
    // do not incur a second SQL statement just to discover they have no payload.
    if e.kind == crate::TOOL_CALL_EVENT {
        crate::event_payload::hydrate(c, session, e.seq, &mut e.data)?;
    }
    Ok(())
}

impl Events<'_> {
    /// Appends an event and returns its `seq`. The published event carries `data` as stored.
    ///
    /// The one place session events are written (transcript entries, Steve tools, core), always in
    /// Steve's own terms (`steve.v1`).
    pub fn add(&self, session_id: &str, kind: &str, data: Value) -> Result<i64> {
        use crate::Ingest;
        self.0
            .write(|w| w.events().add_local(session_id, kind, data, now()))
    }

    /// Events with `seq > after`, at most `limit` (TS defaults: 0 and 5000).
    pub fn after(&self, session_id: &str, after: i64, limit: i64) -> Result<Vec<Event>> {
        self.0.read_conn(|c| {
            // Keep inline rows and their payload refs in the same read snapshot.
            crate::read_snapshot(c, |tx| {
                let mut events: Vec<Event> = all(
                    tx,
                    "SELECT seq, ts, kind, data FROM events WHERE session_id = ? AND seq > ? ORDER BY seq LIMIT ?",
                    params![session_id, after, limit],
                    event_row,
                )?;
                for e in &mut events { hydrate_event(tx, session_id, e)?; }
                Ok(events)
            })
        })
    }

    /// Compacts the event log of session `session_id` ([`crate::compact`]: images to placeholders, a
    /// tool's big outputs to head and tail) from where the last compaction stopped up to `upto` (the
    /// last seq when the session was found due; events appended later are left whole), in pages of
    /// [`COMPACT_PAGE`] events, each its own transaction, and records `upto`. Lossy, and only for
    /// archived items whose workspace asked for it. Every page is written, and `upto` recorded, while
    /// holding what `still_due` returns: `None` (the item was taken back up meanwhile) stops the pass
    /// before it writes anything more, and the pass returns `None`. Otherwise it returns the events
    /// changed.
    pub fn compact<G>(
        &self,
        session_id: &str,
        upto: i64,
        mut still_due: impl FnMut() -> Option<G>,
    ) -> Result<Option<usize>> {
        use steve_store_sqlite::retention::Budget;
        let mut after = Some(self.compacted_upto(session_id)?);
        let mut changed = 0;
        loop {
            let Some(report) = self.0.retention_payload_slice(
                session_id,
                upto,
                now(),
                Budget {
                    rows: COMPACT_PAGE as u32,
                    target_ms: steve_store_sqlite::retention::SLICE_TARGET_MS,
                },
                after,
                &mut still_due,
            )?
            else {
                return Ok(None);
            };
            if report.failures > 0 {
                return Err(crate::StoreError::Conflict(
                    "session compaction row failed".into(),
                ));
            }
            changed += report.affected as usize;
            after = report.next;
            if after.is_none() {
                break;
            }
        }
        let Some(_due) = still_due() else {
            return Ok(None);
        };
        self.0.write_locked(|c| {
            c.execute(
                "INSERT INTO session_compactions(session_id,upto,events,at) VALUES(?,?,?,?)
                 ON CONFLICT(session_id) DO UPDATE SET upto=max(upto,excluded.upto),
                    events=events+excluded.events,at=excluded.at",
                params![session_id, upto, changed as i64, now()],
            )?;
            Ok(())
        })?;
        Ok(Some(changed))
    }

    /// The last seq of session `session_id` compacted already (0: never compacted).
    pub fn compacted_upto(&self, session_id: &str) -> Result<i64> {
        self.0.read_conn(|c| {
            Ok(c.query_row(
                "SELECT COALESCE(MAX(upto), 0) FROM session_compactions WHERE session_id = ?",
                [session_id],
                |r| r.get(0),
            )?)
        })
    }

    /// The seq of session `session_id`'s last event (0: none).
    pub fn last_seq(&self, session_id: &str) -> Result<i64> {
        self.0.read_conn(|c| {
            Ok(c.query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE session_id = ?",
                [session_id],
                |r| r.get(0),
            )?)
        })
    }

    /// Up to `limit` events with `seq < before`, newest first (`before <= 0`: from the last one):
    /// a reader of the latest words pages back with it however long the session is.
    pub fn before(&self, session_id: &str, before: i64, limit: i64) -> Result<Vec<Event>> {
        let before = if before <= 0 { i64::MAX } else { before };
        self.0.read_conn(|c| {
            crate::read_snapshot(c, |tx| {
                let mut events: Vec<Event> = all(
                    tx,
                    "SELECT seq, ts, kind, data FROM events WHERE session_id = ? AND seq < ? ORDER BY seq DESC LIMIT ?",
                    params![session_id, before, limit],
                    event_row,
                )?;
                for e in &mut events { hydrate_event(tx, session_id, e)?; }
                Ok(events)
            })
        })
    }

    /// Events with `seq <= seq` (the history a fork starts from).
    pub fn up_to(&self, session_id: &str, seq: i64) -> Result<Vec<Event>> {
        self.0.read_conn(|c| {
            crate::read_snapshot(c, |tx| {
                let mut events: Vec<Event> = all(tx, "SELECT seq, ts, kind, data FROM events WHERE session_id = ? AND seq <= ? ORDER BY seq", params![session_id, seq], event_row)?;
                for e in &mut events { hydrate_event(tx, session_id, e)?; }
                Ok(events)
            })
        })
    }
}

/// Messages waiting for the session's current turn to end.
/// Publish the session facts affected by a write in this transaction.
pub(crate) fn session_changed_in(w: &mut crate::W<'_>, session: &str) -> Result<()> {
    if let Some((ws, item)) = one(
        w.conn,
        "SELECT workspace_id,item_id FROM sessions WHERE id=?",
        [session],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
    )? {
        w.emit(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Session {
                ws: ws.into(),
                id: session.into(),
                item_id: Some(item.map(Into::into)),
            },
        ));
    }
    Ok(())
}

pub fn discard_queue_in(w: &mut crate::W<'_>, session: &str) -> Result<usize> {
    let changed = w
        .conn
        .execute("DELETE FROM queued WHERE session_id=?", [session])?;
    if changed > 0 {
        session_changed_in(w, session)?;
    }
    Ok(changed)
}

fn publish_session_changed(w: &crate::WriteConn<'_>, session_id: &str) -> Result<()> {
    if let Some((ws, item_id)) = crate::repo::one(
        w.c,
        "SELECT workspace_id, item_id FROM sessions WHERE id = ?",
        [session_id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
    )? {
        w.publish(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Session {
                ws: ws.into(),
                id: session_id.into(),
                item_id: Some(item_id.map(Into::into)),
            },
        ));
    }
    Ok(())
}

pub struct QueuedRepo<'a>(&'a Store);

impl QueuedRepo<'_> {
    pub fn get(&self, id: &str) -> Result<Option<Queued>> {
        self.0.read_conn(|c| {
            one(
                c,
                "SELECT * FROM queued WHERE id = ?",
                [id],
                Queued::from_row,
            )
        })
    }

    pub fn add(&self, session_id: &str, text: &str, via: &str, files: &[FileRef]) -> Result<()> {
        self.0.write_conn(|w| {
            ensure_open(w.c, session_id)?;
            w.c.run(
                "INSERT INTO queued (id, session_id, text, via, created, files) VALUES (?, ?, ?, ?, ?, ?)",
                params![uid("q"), session_id, text, via, now(), super::file_refs(files)?],
            )?;
            publish_session_changed(w, session_id)?;
            Ok(())
        })
    }

    /// [`Self::add`] unless the same message (text and attachments) is already waiting in this
    /// session's queue: a second copy would only be merged away when the turn starts, after showing up
    /// twice. False when nothing was added.
    pub fn add_unless_waiting(
        &self,
        session_id: &str,
        text: &str,
        via: &str,
        files: &[FileRef],
    ) -> Result<bool> {
        let refs = super::file_refs(files)?;
        self.0.write_conn(|w| {
            ensure_open(w.c, session_id)?;
            let waiting: Option<i64> = one(
                w.c,
                "SELECT 1 FROM queued WHERE session_id = ? AND text = ? AND coalesce(files, '') = coalesce(?, '')",
                params![session_id, text, refs],
                |r| r.get(0),
            )?;
            if waiting.is_some() {
                return Ok(false);
            }
            w.c.run(
                "INSERT INTO queued (id, session_id, text, via, created, files) VALUES (?, ?, ?, ?, ?, ?)",
                params![uid("q"), session_id, text, via, now(), refs],
            )?;
            publish_session_changed(w, session_id)?;
            Ok(true)
        })
    }

    pub fn list(&self, session_id: &str) -> Result<Vec<Queued>> {
        self.0.read_conn(|c| {
            all(
                c,
                "SELECT * FROM queued WHERE session_id = ? ORDER BY created, rowid",
                [session_id],
                Queued::from_row,
            )
        })
    }

    /// Returns and deletes the whole queue.
    pub fn take(&self, session_id: &str) -> Result<Vec<Queued>> {
        self.0.write(|w| {
            let xs = all(
                w.conn,
                "SELECT * FROM queued WHERE session_id = ? ORDER BY created, rowid",
                [session_id],
                Queued::from_row,
            )?;
            discard_queue_in(w, session_id)?;
            Ok(xs)
        })
    }

    /// Sets the text of a row still waiting in `session_id`'s queue; returns `(before, after)`, or
    /// `None` when a turn already took it (or it never was there). Runs in one write, so it is either
    /// before the take (the turn sends the new text) or after it (nothing changes).
    pub fn edit(&self, session_id: &str, id: &str, text: &str) -> Result<Option<(Queued, Queued)>> {
        self.0.write_conn(|w| {
            let Some(before) = one(
                w.c,
                "SELECT * FROM queued WHERE id = ? AND session_id = ?",
                [id, session_id],
                Queued::from_row,
            )?
            else {
                return Ok(None);
            };
            w.c.run("UPDATE queued SET text = ? WHERE id = ?", params![text, id])?;
            let after = Queued {
                text: text.to_owned(),
                ..before.clone()
            };
            publish_session_changed(w, session_id)?;
            Ok(Some((before, after)))
        })
    }

    /// Deletes one row of `session_id`'s queue and returns it; `None` when a turn already took it.
    pub fn remove(&self, session_id: &str, id: &str) -> Result<Option<Queued>> {
        self.0.write_conn(|w| {
            let q = one(
                w.c,
                "DELETE FROM queued WHERE id = ? AND session_id = ? RETURNING *",
                [id, session_id],
                Queued::from_row,
            )?;
            if q.is_some() {
                publish_session_changed(w, session_id)?;
            }
            Ok(q)
        })
    }

    /// Moves a row to the head of `session_id`'s queue (the rest keep their order) and returns it;
    /// `None` when a turn already took it.
    pub fn to_front(&self, session_id: &str, id: &str) -> Result<Option<Queued>> {
        self.0.write_conn(|w| {
            let q = one(
                w.c,
                "UPDATE queued SET created = (SELECT min(created) - 1 FROM queued WHERE session_id = ?1 AND id != ?2)
                 WHERE id = ?2 AND session_id = ?1 AND EXISTS (SELECT 1 FROM queued WHERE session_id = ?1 AND id != ?2 AND created <= (SELECT created FROM queued WHERE id = ?2))
                 RETURNING *",
                [session_id, id],
                Queued::from_row,
            )?;
            if q.is_some() {
                publish_session_changed(w, session_id)?;
                return Ok(q);
            }
            // already first (or alone), or gone
            one(
                w.c,
                "SELECT * FROM queued WHERE id = ? AND session_id = ?",
                [id, session_id],
                Queued::from_row,
            )
        })
    }

    pub fn drop(&self, id: &str) -> Result<()> {
        self.0.write_conn(|w| {
            let s: Option<String> = one(
                w.c,
                "DELETE FROM queued WHERE id = ? RETURNING session_id",
                [id],
                |r| r.get(0),
            )?;
            if let Some(s) = s {
                publish_session_changed(w, &s)?;
            }
            Ok(())
        })
    }
}

pub(crate) struct RetentionEvent {
    session: String,
    seq: i64,
    data: String,
    payloads: crate::event_payload::Payloads,
    changed: bool,
}
impl Store {
    pub(crate) fn prepare_retention_event(
        &self,
        c: &rusqlite::Connection,
        row: &steve_store_sqlite::retention::Row,
    ) -> Result<RetentionEvent> {
        use steve_store_sqlite::retention::policies::{integer, text};
        let session = text(row, "session_id")?.to_owned();
        let mut event = Event {
            seq: integer(row, "rowid")?,
            ts: integer(row, "at")?,
            kind: text(row, "kind")?.into(),
            data: serde_json::from_str(text(row, "data")?)?,
        };
        hydrate_event(c, &session, &mut event)?;
        let changed = crate::compact::compact(&event.kind, &mut event.data);
        let (stored, payloads) = crate::event_payload::split(&event.kind, &event.data)?;
        Ok(RetentionEvent {
            session,
            seq: event.seq,
            data: serde_json::to_string(&stored)?,
            payloads,
            changed,
        })
    }
    pub(crate) fn apply_retention_event(
        &self,
        c: &rusqlite::Connection,
        event: &RetentionEvent,
    ) -> Result<u64> {
        if !event.changed {
            return Ok(0);
        }
        c.execute(
            "DELETE FROM event_payload_refs WHERE event_seq=?",
            [event.seq],
        )?;
        c.execute(
            "UPDATE events SET data=? WHERE seq=? AND session_id=?",
            params![event.data, event.seq, event.session],
        )?;
        crate::event_payload::save(
            &mut crate::contract::Sqlite(c),
            &event.session,
            event.seq,
            &event.payloads,
        )?;
        Ok(1)
    }
}

/// The id at the end of a transcript file name: `<id>.jsonl` (Claude Code) or `rollout-<time>-<id>.jsonl`
/// (Codex, a UUID of 36 characters).
fn id_of_file(kind: &str, file: &str) -> Option<String> {
    let stem = std::path::Path::new(file).file_stem()?.to_str()?;
    let id = match kind {
        "cc" => stem,
        "cx" => stem.get(stem.len().checked_sub(36)?..)?,
        _ => return None,
    };
    (!id.is_empty()).then(|| id.to_owned())
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.starts_with('-') && !id.chars().any(char::is_control)
}

/// The harness's session id of a session row (before `import_key` is dropped from the output).
pub fn native_id(native: Option<&str>, imported: Option<&str>) -> Option<String> {
    if let Some(id) = native.filter(|id| !id.is_empty()) {
        return valid_id(id).then(|| id.to_owned());
    }
    let (kind, file) = imported?.split_once(':')?;
    id_of_file(kind, file).filter(|id| valid_id(id))
}
