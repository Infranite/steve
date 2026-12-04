//! The calendar routes, relative to `/api`. Everything is the caller's own: their calendar sources
//! (connections they made), their calendars and what is cached of them.
//!
//! - `GET /calendar/sources`, `GET /calendar/sources/{conn}`: the caller's connections that are
//!   calendar sources, each with its features and calendars (sync state, person, detail).
//! - `POST /calendar/sources/{conn}/sync`: sync now (right after another sync, the cache answers).
//! - `PUT /calendar/sources/{conn}/ics {name, text}`: the `.ics` file of an ICS connection without
//!   a subscription address; synced at once.
//! - `PATCH /calendar/calendars/{id} {enabled?, ownership?, detail?, color?}`: ownership (`mine`,
//!   `subscribed`, or another contact `person`), how much is kept (`full` | `busy`), custom color
//!   (hex string or `null` to restore source color), on or off.
//! - `GET /calendar/events?from&to`, `GET /calendar/events/{id}`, `GET /calendar/search?q&from&to`,
//!   `GET /calendar/freebusy?party&from&to`, `POST /calendar/find-time {people, duration_min, from?,
//!   to?}`: [`crate::query`].

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use steve_modules::{ApiError, ApiResult, Body, Caller, Modules};

use crate::profile::{Features, SourceSyncError};
use crate::query::{self, Range};
use crate::sources::IcsSource;
use crate::sync::{SourceAccess, SyncReport, api};
use crate::{Calendar, CalendarDetail, CalendarScope, ics, normalize_hex_color};
use steve_store::calendar::{CalRow, CalendarRepo, CalendarSettings};
use steve_store::{Read, connections::Connections, parties::Parties};

pub fn routes(cal: Calendar) -> Router<Modules> {
    Router::new()
        .route("/calendar/sources", get(sources))
        .route("/calendar/sources/{conn}", get(source))
        .route("/calendar/sources/{conn}/sync", post(sync_now))
        .route(
            "/calendar/sources/{conn}/ics",
            put(upload).layer(DefaultBodyLimit::max(ics::MAX_BYTES + 64 * 1024)),
        )
        .route("/calendar/calendars", get(calendars))
        .route("/calendar/calendars/{id}", patch(edit))
        .route("/calendar/events", get(events))
        .route("/calendar/events/{id}", get(one))
        .route("/calendar/search", get(search))
        .route("/calendar/freebusy", get(freebusy))
        .route("/calendar/find-time", post(find_time))
        .with_state(cal)
}

/// Strongly typed calendar view emitted by `/calendar/sources`, `/calendar/calendars`,
/// and `PATCH /calendar/calendars/{id}`.
#[derive(Debug, Clone, Serialize)]
pub struct CalendarView {
    #[serde(flatten)]
    pub row: CalRow,
    pub party_name: Option<String>,
    pub mine: bool,
    pub scope: CalendarScope,
}

/// A calendar with its resolved scope and contact name.
fn cal_view(c: &mut impl Read, me: Option<&str>, x: &CalRow) -> ApiResult<CalendarView> {
    let party_name: Option<String> = match &x.party_id {
        Some(p) => Parties::new(c).name(p)?,
        None => None,
    };
    let scope = CalendarScope::classify(x.party_id.as_deref(), me, &x.role);
    Ok(CalendarView {
        row: x.clone(),
        party_name,
        mine: scope == CalendarScope::Mine,
        scope,
    })
}

#[derive(Debug, Clone, Serialize)]
struct IcsView {
    subscribed: bool,
    file: Option<String>,
}

/// Strongly typed calendar source view emitted by `/calendar/sources*`.
#[derive(Debug, Clone, Serialize)]
struct SourceView {
    connection_id: String,
    adapter: String,
    status: String,
    read_only: bool,
    last_synced_at: Option<i64>,
    features: Features,
    calendars: Vec<CalendarView>,
    ics: Option<IcsView>,
    last_error: Option<SourceSyncError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<SyncReport>,
}

fn paused_error() -> ApiError {
    ApiError::typed(steve_types::CalendarReason::paused(
        "This connection is paused; its calendars are read-only until you resume it",
    ))
}

impl Calendar {
    /// The caller's connection `conn` as a calendar source, or 404.
    async fn source_view(
        &self,
        who: &Caller,
        conn: &str,
        features: Features,
        report: Option<SyncReport>,
    ) -> ApiResult<SourceView> {
        let out = self.connections().get(who, conn).map_err(api)?;
        let ics = if out.adapter == IcsSource::ID {
            let file: Option<String> = self.modules().store.read(|c| {
                Ok::<_, ApiError>(CalendarRepo::new(c).ics_file(conn)?.map(|(n, _)| n))
            })?;
            let cx = self.connections().cx(&who.ws, conn).map_err(api)?;
            let subscribed = IcsSource::subscribed_cx(&cx).await;
            Some(IcsView { subscribed, file })
        } else {
            None
        };
        let (ws, me) = (who.ws.clone(), who.me.clone());
        let conn = conn.to_string();
        let calendars = self.modules().store.read(move |c| {
            let mep = Parties::new(c).active_user(&ws, &me)?;
            CalendarRepo::new(c)
                .of_connection(&conn)?
                .iter()
                .filter(|x| x.owner_user == me)
                .map(|x| cal_view(c, mep.as_deref(), x))
                .collect::<ApiResult<Vec<_>>>()
        })?;
        let last_synced_at = calendars
            .iter()
            .filter(|c| !c.row.gone)
            .filter_map(|c| c.row.synced_at)
            .max();
        let last_error = self.last_source_error(&out.id);
        let read_only = out.status == "paused";
        Ok(SourceView {
            connection_id: out.id,
            adapter: out.adapter,
            status: out.status,
            read_only,
            last_synced_at,
            features,
            calendars,
            ics,
            last_error,
            report,
        })
    }

    async fn own_source(&self, who: &Caller, conn: &str) -> ApiResult<SourceAccess> {
        // visible to the caller and theirs
        let out = self.connections().get(who, conn).map_err(api)?;
        let mine = self.modules().store.read(|r| {
            Ok::<_, ApiError>(
                Connections::new(r)
                    .source(&who.ws, conn)?
                    .is_some_and(|c| c.created_by == who.me),
            )
        })?;
        if !mine {
            return Err(ApiError::not_found("日历来源"));
        }
        match self.visible_source(&who.ws, &out.id, &who.me).await? {
            Some(access) => Ok(access),
            None => Err(ApiError::not_found("日历来源")),
        }
    }

    async fn own_live_source(&self, who: &Caller, conn: &str) -> ApiResult<Features> {
        match self.own_source(who, conn).await? {
            SourceAccess::Live(f) => Ok(f),
            SourceAccess::Paused(_) => {
                tracing::debug!(
                    connection = conn,
                    "rejected calendar sync/edit on paused connection"
                );
                Err(paused_error())
            }
        }
    }
}

async fn sources(State(cal): State<Calendar>, who: Caller) -> ApiResult<Json<Vec<SourceView>>> {
    let conns = cal.connections().list(&who).map_err(api)?;
    let mut out = Vec::new();
    for c in conns.iter().filter(|c| cal.source(&c.adapter).is_some()) {
        if let Ok(access) = cal.own_source(&who, &c.id).await {
            out.push(
                cal.source_view(&who, &c.id, access.features(), None)
                    .await?,
            );
        }
    }
    Ok(Json(out))
}

async fn source(
    State(cal): State<Calendar>,
    who: Caller,
    Path(conn): Path<String>,
) -> ApiResult<Json<SourceView>> {
    let access = cal.own_source(&who, &conn).await?;
    Ok(Json(
        cal.source_view(&who, &conn, access.features(), None)
            .await?,
    ))
}

async fn sync_now(
    State(cal): State<Calendar>,
    who: Caller,
    Path(conn): Path<String>,
) -> ApiResult<Json<SourceView>> {
    let f = cal.own_live_source(&who, &conn).await?;
    let report = cal.sync_connection(&who.ws, &conn, true).await?;
    Ok(Json(cal.source_view(&who, &conn, f, Some(report)).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upload {
    #[serde(default)]
    name: Option<String>,
    text: String,
}

async fn upload(
    State(cal): State<Calendar>,
    who: Caller,
    Path(conn): Path<String>,
    Body(b): Body<Upload>,
) -> ApiResult<Json<SourceView>> {
    let f = cal.own_live_source(&who, &conn).await?;
    let out = cal.connections().get(&who, &conn).map_err(api)?;
    if out.adapter != IcsSource::ID {
        return Err(ApiError::typed(steve_types::CalendarReason::not_ics(
            "Only an ICS calendar takes an .ics file",
        )));
    }
    let cx = cal.connections().cx(&who.ws, &conn).map_err(api)?;
    if IcsSource::subscribed_cx(&cx).await {
        return Err(ApiError::typed(steve_types::CalendarReason::subscribed(
            "This ICS calendar reads a subscription address; to use a file instead, disconnect it and connect again",
        )));
    }
    let parsed = ics::Calendar::parse(&b.text).map_err(ApiError::Rule)?;
    let name = b
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(|n| n.chars().take(200).collect::<String>())
        .or(parsed.name.clone())
        .unwrap_or_else(|| "calendar.ics".into());
    let now = cal.modules().clock.now();
    cal.modules().store.write(|tx| {
        match Connections::new(tx).source(&who.ws, &conn)? {
            Some(c) if c.status == "paused" => return Err(paused_error()),
            Some(c) if matches!(c.status.as_str(), "ok" | "error") => {}
            _ => return Err(ApiError::not_found("日历来源")),
        }
        CalendarRepo::new(tx).put_ics_file(&who.ws, &conn, &name, &b.text, now)?;
        Ok::<_, ApiError>(())
    })?;
    let report = cal.sync_connection(&who.ws, &conn, false).await?;
    Ok(Json(cal.source_view(&who, &conn, f, Some(report)).await?))
}

async fn calendars(State(cal): State<Calendar>, who: Caller) -> ApiResult<Json<Vec<CalendarView>>> {
    cal.modules()
        .blocking(move |m| {
            m.store.read(|c| {
                let me = Parties::new(c).active_user(&who.ws, &who.me)?;
                let xs = CalendarRepo::new(c)
                    .of_user(&who.ws, &who.me)?
                    .iter()
                    .map(|x| cal_view(c, me.as_deref(), x))
                    .collect::<ApiResult<Vec<_>>>()?;
                Ok(Json(xs))
            })
        })
        .await
}

/// Target ownership of a calendar for `PATCH /calendar/calendars/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OwnershipPatch {
    /// The caller's own managed calendar (`party_id = me`, default `detail = full`).
    Mine,
    /// A subscribed calendar belonging to no person (`party_id = None`, default `detail = full`).
    Subscribed,
    /// Another person's personal calendar (`party_id = Some(party_id)`, default `detail = busy`).
    Person { party_id: String },
}

/// Tri-state color patch: omitted = unchanged, `null` = reset to source color, string = custom hex.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ColorPatch {
    #[default]
    Unchanged,
    Reset,
    Set(String),
}

fn deserialize_color_patch<'de, D>(deserializer: D) -> Result<ColorPatch, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Option::<String>::deserialize(deserializer)? {
        None => ColorPatch::Reset,
        Some(raw) => ColorPatch::Set(raw),
    })
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub ownership: Option<OwnershipPatch>,
    #[serde(default)]
    pub detail: Option<CalendarDetail>,
    #[serde(default, deserialize_with = "deserialize_color_patch")]
    pub color: ColorPatch,
}

impl Calendar {
    /// The owner changes a calendar's settings. Another person's calendar keeps only times unless
    /// `detail: "full"` is asked for; turning details off drops them from the cache at once.
    pub async fn edit(&self, who: &Caller, id: &str, e: Edit) -> ApiResult<CalendarView> {
        let now = self.now();
        let (who2, id2) = (who.clone(), id.to_string());
        let (cal, resync) = self
            .modules()
            .blocking(move |m| {
                m.store.write(|tx| {
                    let cur = CalendarRepo::new(tx)
                        .calendar(&id2)?
                        .filter(|c| c.workspace_id == who2.ws && c.owner_user == who2.me)
                        .ok_or_else(|| ApiError::not_found("日历"))?;
                    if Connections::new(tx)
                        .source(&who2.ws, &cur.connection_id)?
                        .is_some_and(|c| c.status == "paused")
                    {
                        return Err(paused_error());
                    }
                    let me = Parties::new(tx).active_user(&who2.ws, &who2.me)?;
                    let cur_scope =
                        CalendarScope::classify(cur.party_id.as_deref(), me.as_deref(), &cur.role);
                    let (party, party_set) = match &e.ownership {
                        None => (cur.party_id.clone(), cur.party_set),
                        Some(OwnershipPatch::Mine) => (me.clone(), true),
                        Some(OwnershipPatch::Subscribed) => {
                            if cur.role == "free_busy" {
                                return Err(ApiError::typed(
                                    steve_types::CalendarReason::free_busy_only(
                                        "The source shows only free/busy for this calendar; it cannot be shown as a subscribed calendar",
                                    ),
                                ));
                            }
                            (None, true)
                        }
                        Some(OwnershipPatch::Person { party_id }) => {
                            if !Parties::new(tx).is_active(&who2.ws, party_id)? {
                                return Err(ApiError::invalid("party_id"));
                            }
                            (Some(party_id.clone()), true)
                        }
                    };
                    let new_scope =
                        CalendarScope::classify(party.as_deref(), me.as_deref(), &cur.role);
                    let detail = match e.detail {
                        Some(d) => d.as_str().to_string(),
                        None if e.ownership.is_some()
                            && (party != cur.party_id || new_scope != cur_scope) =>
                        {
                            new_scope.default_detail(&cur.role).as_str().to_string()
                        }
                        None => cur.detail.clone(),
                    };
                    if detail == "full" && cur.role == "free_busy" {
                        return Err(ApiError::typed(steve_types::CalendarReason::free_busy_only(
                            "The source shows only free/busy for this calendar; its details cannot be kept",
                        )));
                    }
                    let (color, color_set, color_reset) = match &e.color {
                        ColorPatch::Unchanged => (cur.color.clone(), cur.color_set, false),
                        ColorPatch::Reset => (None, false, cur.color_set || cur.color.is_some()),
                        ColorPatch::Set(raw) => {
                            let hex = normalize_hex_color(raw)
                                .ok_or_else(|| ApiError::invalid("color"))?;
                            (Some(hex), true, false)
                        }
                    };
                    let enabled = e.enabled.unwrap_or(cur.enabled);
                    CalendarRepo::new(tx).set_settings(
                        &cur.id,
                        CalendarSettings {
                            enabled,
                            party: party.as_deref(),
                            party_set,
                            detail: &detail,
                            color: color.as_deref(),
                            color_set,
                        },
                        now,
                    )?;
                    if detail == "busy" && cur.detail != "busy" {
                        CalendarRepo::new(tx).strip_details(&cur.id, now)?;
                    }
                    tx.emit(steve_types::AutomationEvent::Calendar {
                        id: cur.id.clone().into(),
                        ws: who2.ws.clone().into(),
                    });
                    let resync = (detail == "full" && cur.detail != "full")
                        || (enabled && !cur.enabled)
                        || color_reset;
                    Ok((
                        CalendarRepo::new(tx)
                            .calendar(&cur.id)?
                            .expect("just updated"),
                        resync,
                    ))
                })
            })
            .await?;
        self.rematch(&who.ws, &who.me)?;
        if resync {
            let (me, ws, conn) = (self.clone(), who.ws.clone(), cal.connection_id.clone());
            tokio::spawn(async move {
                if let Err(e) = me.sync_connection(&ws, &conn, false).await {
                    tracing::warn!(connection = %conn, "calendar sync after a settings change failed: {e}");
                }
            });
        }
        let (ws, user) = (who.ws.clone(), who.me.clone());
        self.modules().store.read(|r| {
            let me = Parties::new(r).active_user(&ws, &user)?;
            cal_view(r, me.as_deref(), &cal)
        })
    }
}

async fn edit(
    State(cal): State<Calendar>,
    who: Caller,
    Path(id): Path<String>,
    Body(e): Body<Edit>,
) -> ApiResult<Json<CalendarView>> {
    Ok(Json(cal.edit(&who, &id, e).await?))
}

#[derive(Deserialize)]
struct RangeQ {
    from: Option<String>,
    to: Option<String>,
    q: Option<String>,
    party: Option<String>,
}

fn resolve(
    c: &mut impl Read,
    who: &Caller,
    q: &RangeQ,
    now: i64,
) -> ApiResult<(chrono_tz::Tz, Range)> {
    let tz = query::user_tz(c, &who.ws, &who.me)?;
    let r = query::range(q.from.as_deref(), q.to.as_deref(), tz, now).map_err(ApiError::Rule)?;
    Ok((tz, r))
}

async fn events(
    State(cal): State<Calendar>,
    who: Caller,
    Query(q): Query<RangeQ>,
) -> ApiResult<Json<Value>> {
    cal.modules()
        .blocking(move |m| {
            m.store.read(|c| {
                let (tz, r) = resolve(c, &who, &q, m.clock.now())?;
                Ok(Json(query::agenda(c, &who.ws, &who.me, &r, tz)?))
            })
        })
        .await
}

async fn one(
    State(cal): State<Calendar>,
    who: Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    cal.modules()
        .blocking(move |m| {
            m.store.read(|c| {
                let tz = query::user_tz(c, &who.ws, &who.me)?;
                Ok(Json(query::event(c, &who.ws, &who.me, &id, tz)?.1))
            })
        })
        .await
}

async fn search(
    State(cal): State<Calendar>,
    who: Caller,
    Query(q): Query<RangeQ>,
) -> ApiResult<Json<Value>> {
    let past = cal.settings().past_days;
    let ahead = cal.settings().future_days;
    cal.modules()
        .blocking(move |m| {
            m.store.read(|c| {
                let now = m.clock.now();
                let tz = query::user_tz(c, &who.ws, &who.me)?;
                let r =
                    query::range(
                        Some(q.from.as_deref().unwrap_or(
                            &query::local(now - past * 86_400_000, tz).replace(' ', "T"),
                        )),
                        Some(q.to.as_deref().unwrap_or(
                            &query::local(now + ahead * 86_400_000, tz).replace(' ', "T"),
                        )),
                        tz,
                        now,
                    )
                    .map_err(ApiError::Rule)?;
                Ok(Json(query::search(
                    c,
                    &who.ws,
                    &who.me,
                    q.q.as_deref().unwrap_or(""),
                    &r,
                    tz,
                    50,
                )?))
            })
        })
        .await
}

async fn freebusy(
    State(cal): State<Calendar>,
    who: Caller,
    Query(q): Query<RangeQ>,
) -> ApiResult<Json<Value>> {
    cal.modules()
        .blocking(move |m| {
            m.store.read(|c| {
                let (tz, r) = resolve(c, &who, &q, m.clock.now())?;
                let party = query::person(c, &who.ws, q.party.as_deref().unwrap_or("me"))?;
                Ok(Json(query::freebusy(
                    c,
                    &who.ws,
                    &who.me,
                    party.as_deref(),
                    &r,
                    tz,
                )?))
            })
        })
        .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FindTime {
    #[serde(default)]
    people: Vec<String>,
    duration_min: i64,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
}

async fn find_time(
    State(cal): State<Calendar>,
    who: Caller,
    Body(b): Body<FindTime>,
) -> ApiResult<Json<Value>> {
    let s = cal.settings().clone();
    cal.modules()
        .blocking(move |m| {
            m.store.read(|c| {
                let now = m.clock.now();
                let tz = query::user_tz(c, &who.ws, &who.me)?;
                let r = query::range(
                    Some(b.from.as_deref().unwrap_or("now")),
                    Some(
                        b.to.as_deref()
                            .unwrap_or(&query::local(now + 7 * 86_400_000, tz).replace(' ', "T")),
                    ),
                    tz,
                    now,
                )
                .map_err(ApiError::Rule)?;
                let people = b
                    .people
                    .iter()
                    .take(20)
                    .map(|p| query::person(c, &who.ws, p))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Json(query::find_time(
                    c,
                    &who.ws,
                    &who.me,
                    &people,
                    b.duration_min,
                    &r,
                    tz,
                    now,
                    &s,
                )?))
            })
        })
        .await
}
