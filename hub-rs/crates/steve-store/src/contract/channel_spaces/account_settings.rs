//! Channel behavior and history counters scoped to a connection.

use sea_query::{Cond, Expr, ExprTrait, JoinType, OnConflict, Order, Query};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::base::Viewer;
use crate::contract::Json;

use crate::{Read, Result, W};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// You (`你本人`): an account of your “我”.
    #[serde(rename = "self")]
    Own,
    /// An app bot of the own organization.
    Bot,
}

impl Mode {
    pub fn code(self) -> &'static str {
        match self {
            Self::Own => "self",
            Self::Bot => "bot",
        }
    }

    pub fn parse(s: &str) -> Self {
        if s == Self::Own.code() {
            Self::Own
        } else {
            Self::Bot
        }
    }
}

/// Resolves a connection's effective channel mode consistently across SQL and runtime reads.
pub fn resolve_mode(stored_mode: Option<&str>, has_personal_user: bool) -> Mode {
    match stored_mode {
        Some(mode) => Mode::parse(mode),
        None if has_personal_user => Mode::Own,
        None => Mode::Bot,
    }
}

fn is_bot_mode_cond() -> sea_query::Condition {
    Cond::any()
        .add(
            Expr::col(("cs", "mode"))
                .is_not_null()
                .and(Expr::col(("cs", "mode")).ne(Mode::Own.code())),
        )
        .add(
            Expr::col(("cs", "mode"))
                .is_null()
                .and(Expr::col(("p", "user_id")).is_null()),
        )
}

/// One `channel_settings` row.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelSettings {
    pub connection_id: String,
    pub mode: Mode,
    pub duty: String,
    pub rules: Value,
    pub trigger: Value,
    pub revision: i64,
    /// The undo window after approval, in seconds. None uses the sender's default delay.
    pub send_delay_s: Option<i64>,
    /// On a personal account, hours before an unanswered card expires.
    pub card_ttl_h: Option<i64>,
    pub late_ms: Option<i64>,
    pub before: i64,
    pub late: i64,
    pub history_at: Option<i64>,
    /// Whether personal-account replies carry the `[AI]` prefix by default.
    pub ai_mark: bool,
}

pub fn get(r: &mut impl Read, ws: &str, conn: &str) -> Result<Option<ChannelSettings>> {
    r.one(
        Query::select()
            .columns([
                "connection_id",
                "mode",
                "duty",
                "rules",
                "trigger",
                "revision",
                "send_delay_s",
                "card_ttl_h",
                "late_ms",
                "history_before",
                "history_late",
                "history_at",
                "ai_mark",
            ])
            .from("channel_settings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("connection_id").eq(conn)),
        |row| {
            Ok(ChannelSettings {
                connection_id: row.get(0)?,
                mode: Mode::parse(&row.get::<String>(1)?),
                duty: row.get(2)?,
                rules: row
                    .get::<Option<Json<Value>>>(3)?
                    .map_or_else(|| json!([]), |j| j.0),
                trigger: row
                    .get::<Option<Json<Value>>>(4)?
                    .map_or(Value::Null, |j| j.0),
                revision: row.get(5)?,
                send_delay_s: row.get(6)?,
                card_ttl_h: row.get(7)?,
                late_ms: row.get(8)?,
                before: row.get(9)?,
                late: row.get(10)?,
                history_at: row.get(11)?,
                ai_mark: row.get::<i64>(12)? != 0,
            })
        },
    )
}

pub fn channel_mode(r: &mut impl Read, ws: &str, connection: &str) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("mode")
            .from("channel_settings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("connection_id").eq(connection)),
        |row| row.get(0),
    )
}

/// Connections whose configured identity is a Bot.
pub fn bot_connections(r: &mut impl Read, ws: &str) -> Result<Vec<String>> {
    r.all(
        Query::select()
            .column("connection_id")
            .from("channel_settings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("mode").eq(Mode::Bot.code())),
        |row| row.get(0),
    )
}

/// Live bot connection joined to its visible owner party and account metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotConnectionAccount {
    pub connection_id: String,
    pub account_id: String,
    pub display_name: String,
    pub handle_display: String,
}

/// Returns true when the workspace has any connection that can back `used_by`:
/// either a live configured `Mode::Bot` connection, or a non-personal (`resolve_mode == Mode::Bot`)
/// connection participating in or owning an active space. Uses `LIMIT 1` + indexed `EXISTS`
/// so personal-only workspaces (even with non-channel integrations) skip scanning spaces on `GET /personas`.
pub fn has_any_bot_connection(r: &mut impl Read, ws: &str) -> Result<bool> {
    let active_identity = Query::select()
        .column(("i", "space_id"))
        .from_as("space_identities", "i")
        .join_as(
            JoinType::InnerJoin,
            "spaces",
            "s",
            Expr::col(("s", "id"))
                .eq(Expr::col(("i", "space_id")))
                .and(Expr::col(("s", "workspace_id")).eq(ws))
                .and(Expr::col(("s", "status")).eq("active")),
        )
        .and_where(Expr::col(("i", "connection_id")).eq(Expr::col(("c", "id"))))
        .and_where(Expr::col(("i", "left_at")).is_null())
        .take();
    let active_space_owner = Query::select()
        .column(("s", "id"))
        .from_as("spaces", "s")
        .and_where(Expr::col(("s", "workspace_id")).eq(ws))
        .and_where(Expr::col(("s", "connection_id")).eq(Expr::col(("c", "id"))))
        .and_where(Expr::col(("s", "status")).eq("active"))
        .take();
    let row = r.one(
        Query::select()
            .column(("c", "id"))
            .from_as("connections", "c")
            .join_as(
                JoinType::LeftJoin,
                "channel_settings",
                "cs",
                Expr::col(("cs", "connection_id"))
                    .eq(Expr::col(("c", "id")))
                    .and(Expr::col(("cs", "workspace_id")).eq(ws)),
            )
            .join_as(
                JoinType::LeftJoin,
                "accounts",
                "a",
                Expr::col(("a", "id"))
                    .eq(Expr::col(("c", "account_id")))
                    .and(Expr::col(("a", "workspace_id")).eq(ws)),
            )
            .join_as(
                JoinType::LeftJoin,
                "parties",
                "p",
                Expr::col(("p", "id"))
                    .eq(Expr::col(("a", "party_id")))
                    .and(Expr::col(("p", "workspace_id")).eq(ws)),
            )
            .and_where(Expr::col(("c", "workspace_id")).eq(ws))
            .cond_where(is_bot_mode_cond())
            .cond_where(
                Cond::any()
                    .add(
                        Expr::col(("cs", "mode"))
                            .eq(Mode::Bot.code())
                            .and(Expr::col(("c", "status")).ne("revoked")),
                    )
                    .add(Expr::exists(active_identity))
                    .add(Expr::exists(active_space_owner)),
            )
            .limit(1),
        |row| row.get::<String>(0),
    )?;
    Ok(row.is_some())
}

/// Lists non-revoked bot connections and their visible accounts without scanning workspace contacts.
pub fn visible_bot_accounts(
    r: &mut impl Read,
    ws: &str,
    viewer: &Viewer,
) -> Result<Vec<BotConnectionAccount>> {
    let mut query = Query::select();
    query
        .columns([
            ("cs", "connection_id"),
            ("a", "id"),
            ("a", "display_name"),
            ("a", "handle_display"),
        ])
        .from_as("channel_settings", "cs")
        .join_as(
            JoinType::InnerJoin,
            "connections",
            "c",
            Expr::col(("c", "id"))
                .eq(Expr::col(("cs", "connection_id")))
                .and(Expr::col(("c", "workspace_id")).eq(ws))
                .and(Expr::col(("c", "status")).ne("revoked")),
        )
        .join_as(
            JoinType::InnerJoin,
            "accounts",
            "a",
            Expr::col(("a", "id"))
                .eq(Expr::col(("c", "account_id")))
                .and(Expr::col(("a", "workspace_id")).eq(viewer.ws.as_str())),
        )
        .join_as(
            JoinType::InnerJoin,
            "parties",
            "p",
            Expr::col(("p", "id"))
                .eq(Expr::col(("a", "party_id")))
                .and(Expr::col(("p", "workspace_id")).eq(viewer.ws.as_str()))
                .and(Expr::col(("p", "status")).ne("deleted")),
        )
        .and_where(Expr::col(("cs", "workspace_id")).eq(ws))
        .and_where(Expr::col(("cs", "mode")).eq(Mode::Bot.code()))
        .order_by_columns([
            (("a", "display_name"), Order::Asc),
            (("a", "id"), Order::Asc),
            (("cs", "connection_id"), Order::Asc),
        ]);
    if viewer.is_service() {
        query.and_where(Expr::col(("p", "visibility")).eq("workspace"));
    }
    r.all(&query, |row| {
        Ok(BotConnectionAccount {
            connection_id: row.get(0)?,
            account_id: row.get(1)?,
            display_name: row.get(2)?,
            handle_display: row.get(3)?,
        })
    })
}

pub fn initialize(
    w: &mut W<'_>,
    ws: &str,
    conn: &str,
    mode: &str,
    rules: &Value,
    now: i64,
) -> Result<()> {
    w.exec(
        Query::insert()
            .into_table("channel_settings")
            .columns(["connection_id", "workspace_id", "mode", "rules", "updated"])
            .values_panic([
                conn.into(),
                ws.into(),
                mode.into(),
                rules.to_string().into(),
                now.into(),
            ])
            .on_conflict(OnConflict::column("connection_id").do_nothing().to_owned()),
    )?;
    Ok(())
}

#[derive(Default)]
pub struct SettingsPatch<'a> {
    pub duty: Option<&'a str>,
    pub rules: Option<&'a Value>,
    pub trigger: Option<&'a Value>,
    pub send_delay_s: Option<Option<i64>>,
    pub card_ttl_h: Option<Option<i64>>,
    pub late_ms: Option<i64>,
    pub ai_mark: Option<bool>,
    pub revision: i64,
}

pub fn patch(w: &mut W<'_>, conn: &str, patch: &SettingsPatch<'_>, now: i64) -> Result<()> {
    let mut update = Query::update();
    update
        .table("channel_settings")
        .value("revision", patch.revision)
        .value("updated", now)
        .and_where(Expr::col("connection_id").eq(conn));
    if let Some(value) = patch.duty {
        update.value("duty", value);
    }
    if let Some(value) = patch.rules {
        update.value("rules", value.to_string());
    }
    if let Some(value) = patch.trigger {
        update.value("trigger", value.to_string());
    }
    if let Some(value) = patch.send_delay_s {
        update.value("send_delay_s", value);
    }
    if let Some(value) = patch.card_ttl_h {
        update.value("card_ttl_h", value);
    }
    if let Some(value) = patch.late_ms {
        update.value("late_ms", value);
    }
    if let Some(value) = patch.ai_mark {
        update.value("ai_mark", i64::from(value));
    }
    w.exec(&update)?;
    Ok(())
}

pub enum HistoryArrival {
    Before,
    Late,
}

pub fn count_history(w: &mut W<'_>, conn: &str, arrival: HistoryArrival, at: i64) -> Result<()> {
    let column = match arrival {
        HistoryArrival::Before => "history_before",
        HistoryArrival::Late => "history_late",
    };
    w.exec(
        Query::update()
            .table("channel_settings")
            .value(column, Expr::col(column).add(1i64))
            .value("history_at", at)
            .and_where(Expr::col("connection_id").eq(conn)),
    )?;
    Ok(())
}

/// Connected accounts configured to act as the user's own identity.
pub fn personal_accounts(r: &mut impl Read, ws: &str) -> Result<Vec<String>> {
    r.all(
        Query::select()
            .column(("c", "account_id"))
            .from_as("channel_settings", "s")
            .join_as(
                JoinType::InnerJoin,
                "connections",
                "c",
                Expr::col(("c", "id")).equals(("s", "connection_id")),
            )
            .and_where(Expr::col(("s", "workspace_id")).eq(ws))
            .and_where(Expr::col(("s", "mode")).eq("self"))
            .and_where(Expr::col(("c", "status")).ne("disconnected")),
        |row| row.get(0),
    )
}

fn configurable(
    dialect: crate::contract::Dialect,
    viewer: &crate::base::Viewer,
) -> sea_query::SelectStatement {
    let settings = Query::select()
        .column("connection_id")
        .from("channel_settings")
        .and_where(Expr::col("connection_id").equals(("c", "id")))
        .take();
    let cap = dialect
        .json_rows(Expr::col(("c", "caps")), "cap")
        .and_where(Expr::col(("cap", "value")).eq("msg.receive"))
        .take();
    Query::select()
        .column(("c", "id"))
        .from_as("connections", "c")
        .join_as(
            JoinType::InnerJoin,
            "accounts",
            "a",
            Expr::col(("a", "id")).equals(("c", "account_id")),
        )
        .join_as(
            JoinType::LeftJoin,
            "parties",
            "p",
            Expr::col(("p", "id")).equals(("a", "party_id")),
        )
        .and_where(Expr::col(("c", "workspace_id")).eq(&viewer.ws))
        .and_where(Expr::col(("c", "status")).ne("revoked"))
        .and_where(
            Expr::col(("p", "user_id"))
                .is_null()
                .or(Expr::col(("p", "user_id")).eq(&viewer.user)),
        )
        .and_where(Expr::exists(settings).or(Expr::exists(cap)))
        .take()
}

pub fn can_configure(r: &mut impl Read, viewer: &crate::base::Viewer, id: &str) -> Result<bool> {
    let query = configurable(r.db().dialect(), viewer)
        .and_where(Expr::col(("c", "id")).eq(id))
        .take();
    Ok(r.one(&query, |_| Ok(()))?.is_some())
}

pub fn configurable_ids(r: &mut impl Read, viewer: &crate::base::Viewer) -> Result<Vec<String>> {
    let query = configurable(r.db().dialect(), viewer)
        .order_by_columns([
            (("c", "created"), sea_query::Order::Asc),
            (("c", "id"), sea_query::Order::Asc),
        ])
        .take();
    r.all(&query, |row| row.get(0))
}
