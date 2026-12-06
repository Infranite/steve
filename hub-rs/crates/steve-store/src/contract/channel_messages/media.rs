//! Source records used to present and retrieve a message's attachments.

use sea_query::{Expr, ExprTrait, Query};
use serde_json::{Value, json};

use crate::{Read, Result};

pub struct Source {
    pub id: String,
    pub ws: String,
    pub space_id: String,
    pub external_id: Option<String>,
    pub sender_account_id: Option<String>,
    pub sender_party_id: Option<String>,
    pub direction: String,
    pub status: String,
    pub event_id: Option<String>,
    pub text: Option<String>,
    pub attachments: Value,
    pub purged: Option<i64>,
}

pub fn get(r: &mut impl Read, id: &str) -> Result<Option<Source>> {
    r.one(
        Query::select()
            .columns([
                "id",
                "workspace_id",
                "space_id",
                "external_id",
                "sender_account_id",
                "sender_party_id",
                "direction",
                "status",
                "event_id",
                "text",
                "attachments",
                "purged",
            ])
            .from("chan_messages")
            .and_where(Expr::col("id").eq(id)),
        |row| {
            let raw: Option<String> = row.get(10)?;
            Ok(Source {
                id: row.get(0)?,
                ws: row.get(1)?,
                space_id: row.get(2)?,
                external_id: row.get(3)?,
                sender_account_id: row.get(4)?,
                sender_party_id: row.get(5)?,
                direction: row.get(6)?,
                status: row.get(7)?,
                event_id: row.get(8)?,
                text: row.get(9)?,
                attachments: raw
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_else(|| json!([])),
                purged: row.get(11)?,
            })
        },
    )
}
