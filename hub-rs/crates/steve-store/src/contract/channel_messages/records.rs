//! Stored conversation turns that explain how a channel message was handled.

use crate::contract::Q;
use sea_query::{Expr, ExprTrait, Func, JoinType, Order, Query};

use crate::contract::Row;
use crate::{Read, Result, W};
use serde_json::Value;

pub struct Turn {
    pub id: String,
    pub author: String,
    pub text: String,
    pub item: Option<String>,
    pub chan: Option<String>,
    pub out: Option<String>,
    pub origin: Option<String>,
    pub error: bool,
    pub chan_out: Option<Value>,
}

/// A Steve turn whose channel delivery was skipped (`meta.chan_out.status = "skipped"`),
/// joined to its originating inbound channel message.
pub struct SkippedTurn {
    pub answer_id: String,
    pub origin_id: String,
    pub source_message_id: String,
    pub created: i64,
    pub chan_out: Value,
}

fn decode(row: &Row<'_>) -> Result<Turn> {
    let chan_out = row
        .get::<Option<String>>(8)?
        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
    Ok(Turn {
        id: row.get(0)?,
        author: row.get(1)?,
        text: row.get(2)?,
        item: row.get(3)?,
        chan: row.get(4)?,
        out: row.get(5)?,
        origin: row.get(6)?,
        error: row.get::<Option<i64>>(7)?.unwrap_or_default() != 0,
        chan_out,
    })
}

fn turns(r: &mut impl Read, ws: &str, conv: &str) -> sea_query::SelectStatement {
    let dialect = r.db().dialect();
    let meta = Expr::col("meta");
    Query::select()
        .columns(["id", "author", "text", "item_id"])
        .expr(dialect.json_path(meta.clone(), "$.chan.message"))
        .expr(dialect.json_path(meta.clone(), "$.chan_out.message"))
        .expr(dialect.json_path(meta.clone(), "$.origin"))
        .expr(dialect.json_path(meta.clone(), "$.error"))
        .expr(dialect.json_path(meta, "$.chan_out"))
        .from("messages")
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("space").eq(conv))
        .order_by("created", Order::Asc)
        .order_by_expr(dialect.insertion_order(None), Order::Asc)
        .take()
}

pub fn channel_turns(r: &mut impl Read, ws: &str, conv: &str) -> Result<Vec<Turn>> {
    let query = turns(r, ws, conv);
    r.all(&query, decode)
}

pub fn web_turns(r: &mut impl Read, ws: &str, main: &str, space: &str) -> Result<Vec<Turn>> {
    let dialect = r.db().dialect();
    let channel = dialect
        .json_path(Expr::col("meta"), "$.chan.space")
        .eq(space);
    let origin = dialect.json_path(Expr::col("meta"), "$.origin");
    let source = Query::select()
        .column("id")
        .from("messages")
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("space").eq(main))
        .and_where(Expr::col("author").eq("me"))
        .and_where(channel.clone())
        .take();
    let mut query = turns(r, ws, main);
    r.all(
        query.and_where(
            Expr::col("author")
                .eq("me")
                .and(channel)
                .or(Expr::col("author")
                    .eq("steve")
                    .and(origin.in_subquery(source))),
        ),
        decode,
    )
}

pub enum Content<'a> {
    Generated(&'a Value),
    Outcome(&'a Value),
    FirstOutcome(&'a Value),
    ToolUses(&'a Value),
}

pub fn message_meta(r: &mut impl Read, ws: &str, id: &str) -> Result<Option<Value>> {
    let raw: Option<String> = r
        .one(
            Query::select()
                .column("meta")
                .from("messages")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(id)),
            |row| row.get(0),
        )?
        .flatten();
    Ok(raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()))
}

pub fn set_channel_content(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    content: Content<'_>,
) -> Result<bool> {
    let (path, value, claim) = match content {
        Content::Generated(value) => ("$.chan_gen", value, false),
        Content::Outcome(value) => ("$.chan_out", value, false),
        Content::FirstOutcome(value) => ("$.chan_out", value, true),
        Content::ToolUses(value) => ("$.chan_tool_uses", value, false),
    };
    let meta = Expr::col("meta");
    let meta: Expr = Expr::case(w.dialect().json_valid(meta.clone()), meta)
        .finally(Expr::cust("'{}'"))
        .into();
    let mut update = Query::update();
    update
        .table("messages")
        .value(
            "meta",
            Func::cust("json_set").args([
                meta.clone(),
                Expr::Constant(path.into()),
                Func::cust("json").arg(value.to_string()).into(),
            ]),
        )
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("id").eq(id));
    if claim {
        update.and_where(w.dialect().json_type(meta, path).is_null());
    }
    let Some(space) = w.one(update.returning_col("space"), |row| row.get::<String>(0))? else {
        return Ok(false);
    };
    if path == "$.chan_out" {
        w.emit(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Message {
                space: space.into(),
                ws: ws.into(),
                id: id.into(),
            },
        ));
    }
    Ok(true)
}

/// Outcome of upserting one step entry into `messages.meta.steps.tools`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpsert {
    /// Target message did not exist or had a non-object `meta` column.
    Missing,
    /// A semantically identical step with the same `name` was already present (ignoring `ms`).
    Unchanged,
    /// An existing step with the same `name` was updated in place.
    Updated,
    /// A new step entry was appended.
    Inserted,
}

/// Typed status for a persisted step tool entry in `messages.meta.steps.tools`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepToolStatus {
    Ok,
    Failed,
}

/// Canonical delivery outcome recorded inside [`DisclosureStepResult`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisclosureDelivery {
    Sent,
    Draft,
    Pending,
    Failed,
    Blocked,
    Discarded,
    Unknown,
    Skipped,
}

impl DisclosureDelivery {
    /// Maps a persisted `chan_messages.status` or `chan_out.status` value to its canonical variant.
    pub fn from_status(status: &str) -> Self {
        match status {
            "sent" => Self::Sent,
            "draft" | "drafted" => Self::Draft,
            "pending" | "queued" => Self::Pending,
            "failed" => Self::Failed,
            "blocked" => Self::Blocked,
            "discarded" => Self::Discarded,
            "unknown" => Self::Unknown,
            _ => Self::Skipped,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Draft => "draft",
            Self::Pending => "pending",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Discarded => "discarded",
            Self::Unknown => "unknown",
            Self::Skipped => "skipped",
        }
    }
}

/// Structured channel-compose summary persisted inside `messages.meta.steps.tools`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ChannelComposeStepResult {
    pub outcome: String,
    pub model: Option<String>,
    pub hits: usize,
    pub anchors: usize,
}

/// Secret-free disclosure-check summary persisted inside `messages.meta.steps.tools`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DisclosureStepResult {
    pub verdict: String,
    pub delivery: DisclosureDelivery,
    pub check_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    pub spans: usize,
    pub rewrites: usize,
    pub entries: usize,
}

/// Typed structured result payload attached to a [`PersistedStepTool`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum PersistedStepResult {
    ChannelCompose(ChannelComposeStepResult),
    Disclosure(DisclosureStepResult),
}

/// Strongly typed tool/check step persisted into `messages.meta.steps.tools`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedStepTool {
    pub name: String,
    pub kind: String,
    pub description: String,
    pub brief: String,
    pub status: StepToolStatus,
    pub error: Option<String>,
    pub ms: i64,
    pub result: Option<PersistedStepResult>,
}

impl PersistedStepTool {
    pub fn to_json(&self) -> Result<Value> {
        let mut entry = serde_json::json!({
            "name": self.name,
            "args": { "brief": self.brief },
            "status": self.status,
            "ms": std::cmp::max(self.ms, 0),
        });
        if !self.kind.is_empty() {
            entry["kind"] = Value::String(self.kind.clone());
        }
        if !self.description.is_empty() {
            entry["description"] = Value::String(self.description.clone());
        }
        if let Some(ref error) = self.error {
            entry["error"] = Value::String(error.clone());
        }
        if let Some(ref result) = self.result {
            entry["result"] = serde_json::to_value(result)?;
        }
        Ok(entry)
    }
}

fn step_semantically_equal(existing: &Value, candidate: &Value) -> bool {
    let (Some(a), Some(b)) = (existing.as_object(), candidate.as_object()) else {
        return existing == candidate;
    };
    let same_key_count = a.keys().filter(|k| k.as_str() != "ms").count()
        == b.keys().filter(|k| k.as_str() != "ms").count();
    same_key_count
        && a.iter()
            .filter(|(k, _)| k.as_str() != "ms")
            .all(|(k, v)| b.get(k) == Some(v))
}

/// Upserts one strongly typed step entry by `name` into `messages.meta.steps.tools` for message
/// `id` in workspace `ws`. Replays with identical semantic fields (differing only in wall-clock
/// `ms`) are no-ops; state transitions (such as an async disclosure check settling) update the
/// entry in place. When `emit` is true, emits one `WorkEvent::Message` scoped strictly to the
/// message's own `space` (never cross-posting to `MAIN`).
pub fn upsert_step_tool(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    step: &PersistedStepTool,
    emit: bool,
) -> Result<StepUpsert> {
    let Some((space, raw_meta)) = w.one(
        Query::select()
            .columns(["space", "meta"])
            .from("messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
        |row| Ok((row.get::<String>(0)?, row.get::<Option<String>>(1)?)),
    )?
    else {
        return Ok(StepUpsert::Missing);
    };
    let mut meta: Value = raw_meta
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_else(|| Value::Object(Default::default()));
    if !meta.is_object() {
        meta = Value::Object(Default::default());
    }
    let meta_obj = meta.as_object_mut().expect("object above");
    let steps = meta_obj
        .entry("steps")
        .or_insert_with(|| serde_json::json!({ "tools": [] }));
    if !steps.is_object() {
        *steps = serde_json::json!({ "tools": [] });
    }
    let tools = steps
        .as_object_mut()
        .expect("object above")
        .entry("tools")
        .or_insert_with(|| Value::Array(Vec::new()));
    if !tools.is_array() {
        *tools = Value::Array(Vec::new());
    }
    let candidate = step.to_json()?;
    let arr = tools.as_array_mut().expect("array above");
    let outcome = if let Some(slot) = arr
        .iter_mut()
        .find(|existing| existing.get("name").and_then(Value::as_str) == Some(step.name.as_str()))
    {
        if step_semantically_equal(slot, &candidate) {
            return Ok(StepUpsert::Unchanged);
        }
        *slot = candidate;
        StepUpsert::Updated
    } else {
        arr.push(candidate);
        StepUpsert::Inserted
    };
    let serialized = serde_json::to_string(&meta)?;
    w.exec(
        Query::update()
            .table("messages")
            .value("meta", serialized)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
    )?;
    if emit {
        w.emit(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Message {
                space: space.into(),
                ws: ws.into(),
                id: id.into(),
            },
        ));
    }
    Ok(outcome)
}

/// Finds the latest Steve message in conversation `space` linked to outbound `chan_messages.id`
/// via `meta.chan_out.message`.
pub fn message_id_for_outbound(
    r: &mut impl Read,
    ws: &str,
    space: &str,
    outbound_id: &str,
) -> Result<Option<String>> {
    let dialect = r.db().dialect();
    r.one(
        Query::select()
            .column("id")
            .from("messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("space").eq(space))
            .and_where(Expr::col("author").eq("steve"))
            .and_where(
                dialect
                    .json_path(Expr::col("meta"), "$.chan_out.message")
                    .eq(outbound_id),
            )
            .order_by("created", Order::Desc)
            .order_by_expr(dialect.insertion_order(None), Order::Desc)
            .limit(1),
        |row| row.get(0),
    )
}

pub fn first_turn_for_message(
    r: &mut impl Read,
    ws: &str,
    message: &str,
) -> Result<Option<(String, String)>> {
    let dialect = r.db().dialect();
    r.one(
        Query::select()
            .columns(["id", "space"])
            .from("messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("author").eq("me"))
            .and_where(
                dialect
                    .json_path(Expr::col("meta"), "$.chan.message")
                    .eq(message),
            )
            .order_by("created", Order::Asc)
            .order_by_expr(dialect.insertion_order(None), Order::Asc)
            .limit(1),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

pub fn route_matches(
    r: &mut impl Read,
    ws: &str,
    origin: &str,
    reply: &str,
    kind: &str,
) -> Result<bool> {
    Ok(r.one(
        Query::select()
            .column("origin_message_id")
            .from("thread_reply_receipts")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("origin_message_id").eq(origin))
            .and_where(Expr::col("reply_message_id").eq(reply))
            .and_where(Expr::col("route_kind").eq(kind))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}

/// Returns `Some(source_chan_message_id)` when `turn` is an origin (`author='me'`) message in
/// `(ws, space)`, or `None` if no such turn exists in that space.
pub fn turn_source_message(
    r: &mut impl Read,
    ws: &str,
    space: &str,
    turn: &str,
) -> Result<Option<Option<String>>> {
    let channel = r
        .db()
        .dialect()
        .json_path(Expr::col("meta"), "$.chan.message");
    r.one(
        Query::select()
            .expr(channel)
            .from("messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("space").eq(space))
            .and_where(Expr::col("id").eq(turn))
            .and_where(Expr::col("author").eq("me"))
            .limit(1),
        |row| row.get::<Option<String>>(0),
    )
}

pub fn has_turn(r: &mut impl Read, ws: &str, space: &str, message: &str) -> Result<bool> {
    let channel = r
        .db()
        .dialect()
        .json_path(Expr::col("meta"), "$.chan.message");
    Ok(r.one(
        Query::select()
            .column("id")
            .from("messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("space").eq(space))
            .and_where(Expr::col("author").eq("me"))
            .and_where(channel.eq(message))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}

fn skipped_turn_query(r: &mut impl Read, ws: &str, conv: &str) -> sea_query::SelectStatement {
    let dialect = r.db().dialect();
    let s_meta = Expr::col(("s", "meta"));
    let o_meta = Expr::col(("o", "meta"));
    Query::select()
        .columns([("s", "id"), ("o", "id")])
        .expr(dialect.json_path(o_meta.clone(), "$.chan.message"))
        .column(("s", "created"))
        .expr(dialect.json_path(s_meta.clone(), "$.chan_out"))
        .from_as("messages", "s")
        .join_as(
            JoinType::InnerJoin,
            "messages",
            "o",
            Expr::col(("o", "id"))
                .eq(dialect.json_path(s_meta.clone(), "$.origin"))
                .and(Expr::col(("o", "workspace_id")).eq(Expr::col(("s", "workspace_id"))))
                .and(Expr::col(("o", "space")).eq(Expr::col(("s", "space")))),
        )
        .and_where(Expr::col(("s", "workspace_id")).eq(ws))
        .and_where(Expr::col(("s", "space")).eq(conv))
        .and_where(Expr::col(("s", "author")).eq("steve"))
        .and_where(Expr::col(("o", "author")).eq("me"))
        .and_where(dialect.json_path(s_meta, "$.chan_out.status").eq("skipped"))
        .and_where(dialect.json_path(o_meta, "$.chan.message").is_not_null())
        .order_by(("s", "created"), Order::Desc)
        .order_by(("s", "id"), Order::Desc)
        .take()
}

fn decode_skipped(row: &Row<'_>) -> Result<Option<SkippedTurn>> {
    let Some(raw) = row.get::<Option<String>>(4)? else {
        return Ok(None);
    };
    let Ok(chan_out) = serde_json::from_str::<Value>(&raw) else {
        return Ok(None);
    };
    let source_message_id: String = row.get(2)?;
    if source_message_id.is_empty() {
        return Ok(None);
    }
    Ok(Some(SkippedTurn {
        answer_id: row.get(0)?,
        origin_id: row.get(1)?,
        source_message_id,
        created: row.get(3)?,
        chan_out,
    }))
}

/// Recent skipped turns of channel conversation `conv`, newest first (up to `limit`).
pub fn recent_skipped_turns(
    r: &mut impl Read,
    ws: &str,
    conv: &str,
    limit: u64,
) -> Result<Vec<SkippedTurn>> {
    let mut query = skipped_turn_query(r, ws, conv);
    query.limit(limit);
    Ok(r.all(&query, decode_skipped)?
        .into_iter()
        .flatten()
        .collect())
}

/// Latest skipped turn answering inbound channel message `source_message_id` in `conv`.
pub fn latest_skipped_for_source(
    r: &mut impl Read,
    ws: &str,
    conv: &str,
    source_message_id: &str,
) -> Result<Option<SkippedTurn>> {
    let dialect = r.db().dialect();
    let mut query = skipped_turn_query(r, ws, conv);
    query
        .and_where(
            dialect
                .json_path(Expr::col(("o", "meta")), "$.chan.message")
                .eq(source_message_id),
        )
        .limit(1);
    Ok(r.one(&query, decode_skipped)?.flatten())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BusEvent, Store, WS};
    use serde_json::json;

    fn disclosure(verdict: &str, status: StepToolStatus, ms: i64) -> PersistedStepTool {
        PersistedStepTool {
            name: "disclosure_check".into(),
            kind: "think".into(),
            description: format!("verdict={verdict}"),
            brief: format!("verdict={verdict}"),
            status,
            error: None,
            ms,
            result: Some(PersistedStepResult::Disclosure(DisclosureStepResult {
                verdict: verdict.into(),
                delivery: DisclosureDelivery::Draft,
                check_model: Some("checker-1".into()),
                skipped: None,
                spans: usize::from(verdict == "drafted"),
                rewrites: 0,
                entries: 2,
            })),
        }
    }

    #[test]
    fn upsert_step_tool_is_idempotent_across_ms_and_updates_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::broadcast::channel::<BusEvent>(32);
        let store = Store::open(dir.path().join("steve.db"), tx).unwrap();
        store.ensure_workspace().unwrap();
        let space = "chan:spc_test";
        let msg_id = store
            .messages()
            .add(
                WS,
                "steve",
                "reply",
                None,
                &json!({"steps": {"tools": [{"name": "channel_compose", "status": "ok", "ms": 5}]}}),
                space,
            )
            .unwrap();
        while rx.try_recv().is_ok() {}

        let first = store
            .write(|w| -> Result<StepUpsert> {
                let outcome = upsert_step_tool(
                    w,
                    WS,
                    &msg_id,
                    &disclosure("checking", StepToolStatus::Ok, 12),
                    false,
                )?;
                set_channel_content(
                    w,
                    WS,
                    &msg_id,
                    Content::Outcome(&json!({"message": "cm_out_1", "status": "draft"})),
                )?;
                Ok(outcome)
            })
            .unwrap();
        assert_eq!(first, StepUpsert::Inserted);

        // Single atomic transaction emitted exactly one WorkEvent::Message for the guest space.
        let mut emitted = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            emitted.push(ev);
        }
        assert_eq!(emitted.len(), 1, "{emitted:?}");
        assert!(matches!(
            &emitted[0],
            BusEvent::Domain(steve_types::DomainEvent::Work(
                steve_types::WorkEvent::Message { space: s, id, .. }
            )) if s.as_str() == space && id.as_str() == msg_id
        ));

        // Replaying with identical semantics and different wall-clock `ms` is a no-op.
        let replay = store
            .write(|w| {
                upsert_step_tool(
                    w,
                    WS,
                    &msg_id,
                    &disclosure("checking", StepToolStatus::Ok, 99),
                    true,
                )
            })
            .unwrap();
        assert_eq!(replay, StepUpsert::Unchanged);
        assert!(rx.try_recv().is_err());

        // Settling the async disclosure check updates the existing entry in place without duplicating.
        let settled = store
            .write(|w| {
                upsert_step_tool(
                    w,
                    WS,
                    &msg_id,
                    &disclosure("drafted", StepToolStatus::Failed, 45),
                    true,
                )
            })
            .unwrap();
        assert_eq!(settled, StepUpsert::Updated);
        assert!(matches!(
            rx.try_recv().ok(),
            Some(BusEvent::Domain(steve_types::DomainEvent::Work(
                steve_types::WorkEvent::Message { space: s, .. }
            ))) if s.as_str() == space
        ));

        let stored = store.messages().get(&msg_id).unwrap().unwrap();
        let tools = stored.meta["steps"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 2, "{tools:?}");
        assert_eq!(tools[1]["name"], "disclosure_check");
        assert_eq!(tools[1]["status"], "failed");
        assert_eq!(tools[1]["result"]["verdict"], "drafted");
        assert_eq!(tools[1]["ms"], 45);

        // Lookup by outbound chan_message id resolves the Steve conversation message.
        let found = store
            .read(|r| message_id_for_outbound(r, WS, space, "cm_out_1"))
            .unwrap();
        assert_eq!(found.as_deref(), Some(msg_id.as_str()));
        assert_eq!(
            store
                .read(|r| message_id_for_outbound(r, WS, space, "cm_other"))
                .unwrap(),
            None
        );
    }

    #[test]
    fn upsert_step_tool_handles_sql_null_meta() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), crate::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let space = "chan:spc_null";
        let msg_id = store
            .messages()
            .add(WS, "steve", "reply", None, &json!({}), space)
            .unwrap();
        store
            .write(|w| -> Result<()> {
                w.exec(
                    Query::update()
                        .table("messages")
                        .value("meta", Option::<String>::None)
                        .and_where(Expr::col("workspace_id").eq(WS))
                        .and_where(Expr::col("id").eq(&msg_id)),
                )?;
                Ok(())
            })
            .unwrap();
        let outcome = store
            .write(|w| {
                upsert_step_tool(
                    w,
                    WS,
                    &msg_id,
                    &disclosure("unchecked", StepToolStatus::Failed, 7),
                    false,
                )
            })
            .unwrap();
        assert_eq!(outcome, StepUpsert::Inserted);
        let stored = store.messages().get(&msg_id).unwrap().unwrap();
        let tools = stored.meta["steps"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "disclosure_check");
        assert_eq!(tools[0]["status"], "failed");
        assert_eq!(tools[0]["result"]["verdict"], "unchecked");
        assert_eq!(tools[0]["result"]["delivery"], "draft");
    }
}
