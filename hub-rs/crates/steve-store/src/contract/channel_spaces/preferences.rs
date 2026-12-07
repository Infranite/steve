//! Workspace choices for a channel space's behavior.

use sea_query::{Expr, ExprTrait, JoinType, OnConflict, Query};
use serde_json::{Value, json};

use crate::contract::Json;

use crate::{Read, Result, W};

pub fn chosen_voice(r: &mut impl Read, space: &str) -> Result<Option<String>> {
    Ok(r.one(
        Query::select()
            .column("voice")
            .from("space_prefs")
            .and_where(Expr::col("space_id").eq(space)),
        |row| row.get(0),
    )?
    .flatten())
}

pub fn bot_notices(r: &mut impl Read, space: &str) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("bot_notices")
            .from("space_prefs")
            .and_where(Expr::col("space_id").eq(space)),
        |row| row.get(0),
    )
}

pub struct SpaceSettings {
    pub duty: String,
    pub rules: Option<Value>,
    pub flow_id: Option<String>,
    pub participation_mode: steve_types::ParticipationMode,
    pub item_intake: steve_types::ItemIntakeMode,
    pub item_intake_set_by: Option<String>,
    pub collab: bool,
    pub memory_scope: String,
    pub disclosure: String,
    pub item_defaults: Value,
    pub configured: bool,
    pub revision: i64,
    pub attention: Option<String>,
    pub bot_notices: Option<String>,
    pub ai_mark: Option<bool>,
}

pub fn settings(r: &mut impl Read, space: &str) -> Result<Option<SpaceSettings>> {
    r.one(
        Query::select()
            .columns([
                ("s", "duty"),
                ("s", "rules"),
                ("s", "flow_id"),
                ("s", "participation_mode"),
                ("s", "item_intake"),
                ("s", "item_intake_set_by"),
                ("s", "collab"),
                ("s", "memory_scope"),
                ("s", "disclosure"),
                ("s", "item_defaults"),
                ("s", "configured"),
                ("s", "revision"),
                ("p", "attention"),
                ("p", "bot_notices"),
                ("p", "ai_mark"),
            ])
            .from_as("space_settings", "s")
            .join_as(
                JoinType::LeftJoin,
                "space_prefs",
                "p",
                Expr::col(("p", "space_id")).eq(Expr::col(("s", "space_id"))),
            )
            .and_where(Expr::col(("s", "space_id")).eq(space)),
        |row| {
            let pm_raw: String = row.get(3)?;
            let participation_mode =
                steve_types::ParticipationMode::parse(&pm_raw).ok_or_else(|| {
                    rusqlite::Error::FromSqlConversionFailure(
                        3,
                        rusqlite::types::Type::Text,
                        Box::new(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("invalid participation_mode: {pm_raw}"),
                        )),
                    )
                })?;
            let ii_raw: String = row.get(4)?;
            let item_intake = steve_types::ItemIntakeMode::parse(&ii_raw).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    4,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("invalid item_intake: {ii_raw}"),
                    )),
                )
            })?;
            Ok(SpaceSettings {
                duty: row.get(0)?,
                rules: row.get::<Option<Json<Value>>>(1)?.map(|j| j.0),
                flow_id: row.get(2)?,
                participation_mode,
                item_intake,
                item_intake_set_by: row.get(5)?,
                collab: row.get::<i64>(6)? != 0,
                memory_scope: row.get(7)?,
                disclosure: row.get(8)?,
                item_defaults: row
                    .get::<Option<Json<Value>>>(9)?
                    .map_or_else(|| json!({}), |j| j.0),
                configured: row.get::<i64>(10)? != 0,
                revision: row.get(11)?,
                attention: row.get(12)?,
                bot_notices: row.get(13)?,
                ai_mark: row.get::<Option<i64>>(14)?.map(|v| v != 0),
            })
        },
    )
}

pub struct Visibility {
    pub disclosure: String,
    pub attention: Option<String>,
}

pub fn visibility(r: &mut impl Read, space: &str) -> Result<Option<Visibility>> {
    r.one(
        Query::select()
            .columns([("s", "disclosure"), ("p", "attention")])
            .from_as("space_settings", "s")
            .join_as(
                JoinType::LeftJoin,
                "space_prefs",
                "p",
                Expr::col(("p", "space_id")).eq(Expr::col(("s", "space_id"))),
            )
            .and_where(Expr::col(("s", "space_id")).eq(space)),
        |row| {
            Ok(Visibility {
                disclosure: row.get(0)?,
                attention: row.get(1)?,
            })
        },
    )
}

pub enum Preference<'a> {
    Attention(&'a str),
    BotNotices(&'a str),
    Voice(Option<&'a str>),
    AiMark(Option<bool>),
}

pub fn set(w: &mut W<'_>, ws: &str, space: &str, change: Preference<'_>, now: i64) -> Result<()> {
    let (column, value): (&str, Expr) = match change {
        Preference::Attention(value) => ("attention", value.into()),
        Preference::BotNotices(value) => ("bot_notices", value.into()),
        Preference::Voice(value) => ("voice", value.into()),
        Preference::AiMark(value) => ("ai_mark", value.map(i64::from).into()),
    };
    w.exec(
        Query::insert()
            .into_table("space_prefs")
            .columns(["space_id", "workspace_id", column, "updated"])
            .values_panic([space.into(), ws.into(), value, now.into()])
            .on_conflict(
                OnConflict::column("space_id")
                    .update_columns([column, "updated"])
                    .to_owned(),
            ),
    )?;
    Ok(())
}

pub struct Settings<'a> {
    pub duty: &'a str,
    pub rules: Option<&'a Value>,
    pub participation_mode: steve_types::ParticipationMode,
    pub item_intake: Option<steve_types::ItemIntakeMode>,
    pub item_intake_set_by: Option<&'a str>,
    pub collab: bool,
    pub memory_scope: &'a str,
    pub disclosure: &'a str,
    pub item_defaults: &'a Value,
    pub revision: i64,
}

pub fn configure(w: &mut W<'_>, space: &str, settings: &Settings<'_>, now: i64) -> Result<()> {
    let mut update = Query::update();
    update
        .table("space_settings")
        .value("duty", settings.duty)
        .value("rules", settings.rules.map(Value::to_string))
        .value("participation_mode", settings.participation_mode.code())
        .value("collab", i64::from(settings.collab))
        .value("memory_scope", settings.memory_scope)
        .value("disclosure", settings.disclosure)
        .value("item_defaults", settings.item_defaults.to_string())
        .value("configured", 1i64)
        .value("revision", settings.revision)
        .value("updated", now)
        .and_where(Expr::col("space_id").eq(space));
    if let Some(intake) = settings.item_intake {
        update
            .value("item_intake", intake.code())
            .value("item_intake_set_by", settings.item_intake_set_by);
    }
    w.exec(&update)?;
    Ok(())
}

pub fn set_participation_mode(
    w: &mut W<'_>,
    space: &str,
    mode: steve_types::ParticipationMode,
    configured: bool,
    revision: i64,
    now: i64,
) -> Result<()> {
    w.exec(
        Query::update()
            .table("space_settings")
            .value("participation_mode", mode.code())
            .value("configured", i64::from(configured))
            .value("revision", revision)
            .value("updated", now)
            .and_where(Expr::col("space_id").eq(space)),
    )?;
    Ok(())
}

pub fn set_item_intake(
    w: &mut W<'_>,
    space: &str,
    mode: steve_types::ItemIntakeMode,
    set_by: Option<&str>,
    configured: bool,
    revision: i64,
    now: i64,
) -> Result<()> {
    w.exec(
        Query::update()
            .table("space_settings")
            .value("item_intake", mode.code())
            .value("item_intake_set_by", set_by)
            .value("configured", i64::from(configured))
            .value("revision", revision)
            .value("updated", now)
            .and_where(Expr::col("space_id").eq(space)),
    )?;
    Ok(())
}

pub fn clear_configured(w: &mut W<'_>, id: &str, now: i64) -> Result<()> {
    w.exec(
        Query::update()
            .table("space_settings")
            .value("configured", 0_i64)
            .value("updated", now)
            .and_where(Expr::col("space_id").eq(id)),
    )?;
    Ok(())
}

pub fn set_flow(
    w: &mut W<'_>,
    space: &str,
    flow: Option<&str>,
    revision: i64,
    now: i64,
) -> Result<()> {
    w.exec(
        Query::update()
            .table("space_settings")
            .value("flow_id", flow)
            .value("revision", revision)
            .value("updated", now)
            .and_where(Expr::col("space_id").eq(space)),
    )?;
    Ok(())
}

pub fn attention(r: &mut impl Read, space: &str) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("attention")
            .from("space_prefs")
            .and_where(Expr::col("space_id").eq(space)),
        |row| row.get(0),
    )
}
