//! Stored messages a channel decision card shows beside its draft or handoff options.

use sea_query::{Expr, ExprTrait, Order, Query, SelectStatement};

use crate::contract::Row;
use crate::{Read, Result};

/// A stored channel message (inbound handoff subject or outbound draft/failed send).
pub struct Subject {
    pub id: String,
    pub space_id: String,
    pub direction: String,
    pub text: Option<String>,
    pub reply_to: Option<String>,
    pub on_behalf: String,
    pub persona_id: Option<String>,
    pub sender_party_id: Option<String>,
    pub sender_account_id: Option<String>,
    pub created: i64,
    pub external_id: Option<String>,
}

impl Subject {
    pub fn as_message(&self) -> Message {
        Message {
            id: self.id.clone(),
            text: self.text.clone(),
            sender_party_id: self.sender_party_id.clone(),
            sender_account_id: self.sender_account_id.clone(),
            created: self.created,
            out: self.direction == "out",
            external_id: self.external_id.clone(),
        }
    }
}

pub fn subject(r: &mut impl Read, ws: &str, id: &str) -> Result<Option<Subject>> {
    r.one(
        Query::select()
            .columns([
                "id",
                "space_id",
                "direction",
                "text",
                "reply_to",
                "on_behalf",
                "persona_id",
                "sender_party_id",
                "sender_account_id",
                "created",
                "external_id",
            ])
            .from("chan_messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
        |row| {
            Ok(Subject {
                id: row.get(0)?,
                space_id: row.get(1)?,
                direction: row.get(2)?,
                text: row.get(3)?,
                reply_to: row.get(4)?,
                on_behalf: row.get(5)?,
                persona_id: row.get(6)?,
                sender_party_id: row.get(7)?,
                sender_account_id: row.get(8)?,
                created: row.get(9)?,
                external_id: row.get(10)?,
            })
        },
    )
}

pub struct Message {
    pub id: String,
    pub text: Option<String>,
    pub sender_party_id: Option<String>,
    pub sender_account_id: Option<String>,
    pub created: i64,
    pub out: bool,
    pub external_id: Option<String>,
}

pub fn replied_to(r: &mut impl Read, space: &str, reference: &str) -> Result<Option<Message>> {
    r.one(
        messages(space)
            .and_where(
                Expr::col("external_id")
                    .eq(reference)
                    .or(Expr::col("id").eq(reference)),
            )
            .order_by("created", Order::Asc)
            .limit(1),
        message,
    )
}

/// Resolves the inbound source message linked to outbound message `out_id` via `answer_to`,
/// `chan_reply_sources`, or `output_deliveries` when no explicit platform `reply_to` matched.
pub fn source_of(
    r: &mut impl Read,
    ws: &str,
    space: &str,
    out_id: &str,
) -> Result<Option<Message>> {
    let answer = Query::select()
        .column("answer_to")
        .from("chan_messages")
        .and_where(Expr::col("id").eq(out_id))
        .take();
    let reply_src = Query::select()
        .column("source_message_id")
        .from("chan_reply_sources")
        .and_where(Expr::col("out_message_id").eq(out_id))
        .take();
    let delivery = Query::select()
        .column("source_message_id")
        .from("output_deliveries")
        .and_where(Expr::col("message_id").eq(out_id))
        .take();
    r.one(
        messages(space)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("direction").eq("in"))
            .and_where(
                Expr::col("id")
                    .in_subquery(answer)
                    .or(Expr::col("id").in_subquery(reply_src))
                    .or(Expr::col("id").in_subquery(delivery)),
            )
            .order_by_columns([("created", Order::Desc), ("id", Order::Desc)])
            .limit(1),
        message,
    )
}

pub fn preceding(
    r: &mut impl Read,
    space: &str,
    replied: &Message,
    limit: u64,
) -> Result<Vec<Message>> {
    let created = Expr::col("created");
    let id = Expr::col("id");
    r.all(
        messages(space)
            .and_where(
                created
                    .clone()
                    .lt(replied.created)
                    .or(created.eq(replied.created).and(id.lt(replied.id.as_str()))),
            )
            .and_where(Expr::col("text").is_not_null())
            .order_by_columns([("created", Order::Desc), ("id", Order::Desc)])
            .limit(limit),
        message,
    )
}

fn messages(space: &str) -> SelectStatement {
    Query::select()
        .columns([
            "id",
            "text",
            "sender_party_id",
            "sender_account_id",
            "created",
            "direction",
            "external_id",
        ])
        .from("chan_messages")
        .and_where(Expr::col("space_id").eq(space))
        .take()
}

fn message(row: &Row<'_>) -> Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        text: row.get(1)?,
        sender_party_id: row.get(2)?,
        sender_account_id: row.get(3)?,
        created: row.get(4)?,
        out: row.get::<String>(5)? == "out",
        external_id: row.get(6)?,
    })
}
