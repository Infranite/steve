use sea_query::{Expr, ExprTrait, OnConflict, Order, Query};

use crate::{Read, Result, W};

pub struct Settings<'a, C>(&'a mut C);

impl<'a, C: Read> Settings<'a, C> {
    pub fn new(handle: &'a mut C) -> Self {
        Self(handle)
    }

    pub fn quiet_hours(&mut self, ws: &str) -> Result<Option<String>> {
        self.text(ws, "quiet")
    }

    fn text(&mut self, ws: &str, key: &str) -> Result<Option<String>> {
        let value = self
            .0
            .one(
                Query::select()
                    .column("value")
                    .from("settings")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("key").eq(key)),
                |r| r.get::<Option<String>>(0),
            )?
            .flatten();
        Ok(value.and_then(|v| serde_json::from_str(&v).ok()))
    }
}

impl Settings<'_, W<'_>> {
    /// Upserts workspace `settings` keys and appends the `revisions` row inside the caller's
    /// active write transaction. The caller emits `ConfigEvent::Settings` once per commit.
    pub fn set_in_tx(
        &mut self,
        ws: &str,
        values: &serde_json::Map<String, serde_json::Value>,
        author: &str,
        now: i64,
    ) -> Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        for (key, value) in values {
            let encoded = serde_json::to_string(value)?;
            self.0.exec(
                Query::insert()
                    .into_table("settings")
                    .columns(["workspace_id", "key", "value", "updated"])
                    .values_panic([ws.into(), key.as_str().into(), encoded.into(), now.into()])
                    .on_conflict(
                        OnConflict::columns(["workspace_id", "key"])
                            .update_columns(["value", "updated"])
                            .to_owned(),
                    ),
            )?;
        }
        let rev =
            crate::contract::audit::revision_statement(ws, "settings", ws, 0, values, author)?;
        self.0.exec(&rev)?;
        Ok(())
    }
}

/// The workspace's item id prefix (`ST`).
pub fn item_prefix(c: &mut impl Read, ws: &str) -> Result<String> {
    Ok(c.one(
        Query::select()
            .columns(["item_prefix"])
            .from("workspaces")
            .and_where(Expr::col("id").eq(ws)),
        |r| r.get::<String>(0),
    )?
    .unwrap_or_else(|| "ST".into()))
}

pub fn workspace_name(c: &mut impl Read, ws: &str) -> Result<Option<String>> {
    c.one(
        Query::select()
            .columns(["name"])
            .from("workspaces")
            .and_where(Expr::col("id").eq(ws)),
        |r| r.get(0),
    )
}

pub fn workspace_owner(r: &mut impl Read, ws: &str) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("user_id")
            .from("workspace_members")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("role").eq(crate::WORKSPACE_OWNER_ROLE))
            .order_by("created", Order::Asc)
            .limit(1),
        |row| row.get(0),
    )
}

pub fn user_is_member(c: &mut impl Read, ws: &str, user: &str) -> Result<bool> {
    c.one(
        Query::select()
            .expr(Expr::cust("1"))
            .from_as("users", "u")
            .join_as(
                sea_query::JoinType::InnerJoin,
                "workspace_members",
                "wm",
                Expr::col(("wm", "user_id")).eq(Expr::col(("u", "id"))),
            )
            .and_where(Expr::col(("u", "id")).eq(user))
            .and_where(Expr::col(("wm", "workspace_id")).eq(ws))
            .limit(1),
        |_| Ok(()),
    )
    .map(|r| r.is_some())
}

/// Whether the personal connection's send failure has already been reported.
pub fn unsendable_reported(r: &mut impl Read, ws: &str, connection: &str) -> Result<bool> {
    Ok(r.one(
        Query::select()
            .column("key")
            .from("settings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("key").eq(unsendable_key(connection))),
        |_| Ok(()),
    )?
    .is_some())
}

pub fn report_unsendable(
    w: &mut W<'_>,
    ws: &str,
    connection: &str,
    error: &str,
    at: i64,
) -> Result<()> {
    let detail = serde_json::json!({"error": error, "at": at}).to_string();
    w.exec(
        Query::insert()
            .into_table("settings")
            .columns(["workspace_id", "key", "value", "updated"])
            .values_panic([
                ws.into(),
                unsendable_key(connection).into(),
                detail.into(),
                at.into(),
            ])
            .on_conflict(
                sea_query::OnConflict::columns(["workspace_id", "key"])
                    .update_columns(["value", "updated"])
                    .to_owned(),
            ),
    )?;
    Ok(())
}

pub fn clear_unsendable(w: &mut W<'_>, ws: &str, connection: &str) -> Result<()> {
    w.exec(
        Query::delete()
            .from_table("settings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("key").eq(unsendable_key(connection))),
    )?;
    Ok(())
}

fn unsendable_key(connection: &str) -> String {
    format!("trigger.unsendable.{connection}")
}
