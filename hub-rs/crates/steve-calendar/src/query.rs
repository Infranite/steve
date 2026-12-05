//! Reading the cache: the agenda, search, one event, free/busy and free time. The API and the tools
//! call the same functions, in the reader's time zone (their notification setting, else the
//! workspace's).

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime};
use chrono_tz::Tz;
use serde::Serialize;
use serde_json::{Value, json};
use steve_modules::{ApiError, ApiResult};

use crate::{CalendarScope, Settings, ics};
use steve_store::calendar::{CalRow, CalendarRepo, EventRow};
use steve_store::{Read, parties::Parties};

/// The reader's resolved time zone (`users.timezone` > Hub machine time zone).
pub fn user_tz(c: &mut impl Read, ws: &str, user: &str) -> steve_store::Result<Tz> {
    Ok(steve_modules::zone::Zone::for_user(c, ws, Some(user))?.tz)
}

/// `ms` as local `YYYY-MM-DD HH:MM` in `tz`.
pub fn local(ms: i64, tz: Tz) -> String {
    steve_runtime::tz::Zone::parse(tz.name())
        .ok()
        .and_then(|z| z.local(ms).ok())
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn local_date(ms: i64, tz: Tz) -> NaiveDate {
    steve_runtime::tz::Zone::parse(tz.name())
        .ok()
        .and_then(|z| z.local(ms).ok())
        .map(|d| d.date())
        .unwrap_or_default()
}

fn midnight(d: NaiveDate, tz: Tz) -> i64 {
    ics::local_ms(tz, d.and_time(NaiveTime::MIN))
}

/// A time an agent or a page gives: RFC 3339, a local `YYYY-MM-DDTHH:MM`, a date (its start), or
/// `now` / `today` / `tomorrow`. `end`: a date means the end of that day.
pub fn parse_time(s: &str, tz: Tz, now: i64, end: bool) -> Result<i64, String> {
    let s = s.trim();
    let today = local_date(now, tz);
    let day = |d: NaiveDate| midnight(if end { d + Duration::days(1) } else { d }, tz);
    match s.to_ascii_lowercase().as_str() {
        "now" => return Ok(now),
        "today" => return Ok(day(today)),
        "tomorrow" => return Ok(day(today + Duration::days(1))),
        _ => {}
    }
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.timestamp_millis());
    }
    for f in [
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(t) = NaiveDateTime::parse_from_str(s, f) {
            return Ok(ics::local_ms(tz, t));
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(day(d));
    }
    if let Ok(n) = s.parse::<i64>()
        && n > 1_000_000_000_000
    {
        return Ok(n);
    }
    Err(format!(
        "看不懂的时间「{s}」：用 2026-11-18、2026-11-18T14:00（{}）或带时区的 RFC 3339",
        tz.name()
    ))
}

/// A range as resolved, echoed back so the caller can check it.
#[derive(Debug, Clone, Serialize)]
pub struct Range {
    pub from: String,
    pub to: String,
    pub tz: String,
    pub from_ms: i64,
    pub to_ms: i64,
}

impl Range {
    pub fn new(from_ms: i64, to_ms: i64, tz: Tz) -> Self {
        Self {
            from: local(from_ms, tz),
            to: local(to_ms, tz),
            tz: tz.name().into(),
            from_ms,
            to_ms,
        }
    }
    fn dates(&self, tz: Tz) -> (String, String) {
        let f = local_date(self.from_ms, tz);
        // the last day touched, exclusive
        let t = local_date(self.to_ms - 1, tz) + Duration::days(1);
        (
            f.format("%Y-%m-%d").to_string(),
            t.format("%Y-%m-%d").to_string(),
        )
    }
}

/// `from`/`to` as given (either may be missing): by default the day of `from` (today).
pub fn range(from: Option<&str>, to: Option<&str>, tz: Tz, now: i64) -> Result<Range, String> {
    let f = match from {
        Some(s) => parse_time(s, tz, now, false)?,
        None => midnight(local_date(now, tz), tz),
    };
    let t = match to {
        Some(s) => parse_time(s, tz, now, true)?,
        None => midnight(local_date(f, tz) + Duration::days(1), tz),
    };
    if t <= f {
        return Err("结束时间要晚于开始时间".into());
    }
    if t - f > 400 * 86_400_000 {
        return Err("一次最多查 400 天".into());
    }
    Ok(Range::new(f, t, tz))
}

/// Read restriction applied to calendar queries and MCP tools.
/// `Default` allows all of `user`'s calendars and bound contacts (standard item-session behavior).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarReadScope {
    /// When `Some`, only calendars whose `connection_id` is in this set are visible.
    pub allowed_connections: Option<HashSet<String>>,
    /// When `false`, only `Mine` and `Subscribed` calendars may be read and other people's
    /// free/busy lookups are rejected.
    pub allow_other_people: bool,
}

impl Default for CalendarReadScope {
    fn default() -> Self {
        Self {
            allowed_connections: None,
            allow_other_people: true,
        }
    }
}

/// The owner's calendars that are theirs (the agenda), and all of them by id (names).
pub struct Mine {
    pub me: Option<String>,
    pub all: Vec<CalRow>,
}

impl Mine {
    pub fn load(c: &mut impl Read, ws: &str, user: &str) -> ApiResult<Self> {
        Self::load_scoped(c, ws, user, None)
    }

    pub fn load_scoped(
        c: &mut impl Read,
        ws: &str,
        user: &str,
        allowed_connections: Option<&HashSet<String>>,
    ) -> ApiResult<Self> {
        let mut all = CalendarRepo::new(c).of_user(ws, user)?;
        if let Some(allowed) = allowed_connections {
            all.retain(|cal| allowed.contains(&cal.connection_id));
        }
        Ok(Self {
            me: Parties::new(c).active_user(ws, user)?,
            all,
        })
    }
    /// Scope of `c` for this viewer.
    pub fn scope(&self, c: &CalRow) -> CalendarScope {
        CalendarScope::classify(c.party_id.as_deref(), self.me.as_deref(), &c.role)
    }
    /// Enabled calendars bound to `party` (`None`: the viewer's own managed calendars).
    /// Used for busy/free and `find_time`.
    pub fn of(&self, party: Option<&str>) -> Vec<String> {
        let want = party.or(self.me.as_deref());
        self.all
            .iter()
            .filter(|c| c.enabled && !c.gone && want.is_some() && c.party_id.as_deref() == want)
            .map(|c| c.id.clone())
            .collect()
    }
    /// Enabled calendars displayed in the viewer's agenda and search: own managed + subscribed.
    pub fn visible(&self) -> Vec<String> {
        self.all
            .iter()
            .filter(|c| c.enabled && !c.gone && self.scope(c).visible_in_agenda())
            .map(|c| c.id.clone())
            .collect()
    }
    fn mine_ids(&self) -> HashSet<&str> {
        self.all
            .iter()
            .filter(|c| c.enabled && !c.gone && self.scope(c) == CalendarScope::Mine)
            .map(|c| c.id.as_str())
            .collect()
    }
    fn name(&self, id: &str) -> String {
        self.all
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.clone())
            .unwrap_or_default()
    }
    fn cal(&self, id: &str) -> Option<&CalRow> {
        self.all.iter().find(|c| c.id == id)
    }
}

#[derive(Debug, Clone, Serialize)]
struct EventCalendarRef<'a> {
    id: &'a str,
    name: String,
    color: Option<&'a str>,
    scope: CalendarScope,
}

/// An event as the API and the tools show it.
pub fn view(e: &EventRow, mine: &Mine, tz: Tz) -> Value {
    let cal = mine.cal(&e.calendar_id);
    let cal_ref = EventCalendarRef {
        id: &e.calendar_id,
        name: mine.name(&e.calendar_id),
        color: cal.and_then(|c| c.color.as_deref()),
        scope: cal
            .map(|c| mine.scope(c))
            .unwrap_or(CalendarScope::Subscribed),
    };
    let mut v = json!({
        "id": e.id, "meeting_id": e.meeting_id,
        "calendar": cal_ref,
        "title": e.title, "all_day": e.all_day,
        "start_ms": e.start_ms, "end_ms": e.end_ms,
        "status": e.status, "busy_only": e.busy_only, "version": e.version,
    });
    if e.all_day {
        v["start"] = json!(e.start_date);
        // the last day, inclusive
        v["end"] = json!(
            e.end_date
                .as_deref()
                .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
                .map(|d| (d - Duration::days(1)).format("%Y-%m-%d").to_string())
        );
    } else {
        v["start"] = json!(local(e.start_ms, tz));
        v["end"] = json!(local(e.end_ms, tz));
    }
    for (k, x) in [
        ("location", &e.location),
        ("meeting_url", &e.meeting_url),
        ("my_rsvp", &e.my_rsvp),
        ("excerpt", &e.excerpt),
    ] {
        if let Some(x) = x {
            v[k] = json!(x);
        }
    }
    if e.organizer_email.is_some() || e.organizer_name.is_some() || e.i_am_organizer {
        v["organizer"] = json!({"name": e.organizer_name, "email": e.organizer_email,
            "party_id": e.organizer_party, "me": e.i_am_organizer});
    }
    v
}

fn is_busy_event(e: &EventRow) -> bool {
    !e.all_day && e.status != "cancelled" && e.my_rsvp.as_deref() != Some("declined")
}

fn busy_for_me(e: &EventRow, mine_ids: &HashSet<&str>) -> bool {
    mine_ids.contains(e.calendar_id.as_str()) && is_busy_event(e)
}

/// The owner's agenda over `r`: one row per meeting across own managed and subscribed calendars
/// (the shown occurrence, `also_in` the other calendars), cancelled ones left out, and overlapping
/// personal timed events marked in `conflicts_with`.
pub fn agenda(c: &mut impl Read, ws: &str, user: &str, r: &Range, tz: Tz) -> ApiResult<Value> {
    agenda_scoped(c, ws, user, r, tz, &CalendarReadScope::default())
}

pub fn agenda_scoped(
    c: &mut impl Read,
    ws: &str,
    user: &str,
    r: &Range,
    tz: Tz,
    scope: &CalendarReadScope,
) -> ApiResult<Value> {
    let mine = Mine::load_scoped(c, ws, user, scope.allowed_connections.as_ref())?;
    let cals = mine.visible();
    let mine_ids = mine.mine_ids();
    let (fd, td) = r.dates(tz);
    let events = CalendarRepo::new(c).in_range(&cals, r.from_ms, r.to_ms, &fd, &td)?;
    let primaries: HashMap<_, _> = CalendarRepo::new(c)
        .meeting_primaries(ws, user)?
        .into_iter()
        .collect();
    let present: HashSet<&str> = events.iter().map(|e| e.id.as_str()).collect();
    let mut also: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut shown: Vec<&EventRow> = Vec::new();
    let mut fallback_primary: HashMap<&str, String> = HashMap::new();
    for e in events.iter().filter(|e| e.status != "cancelled") {
        let Some(m) = e.meeting_id.as_deref() else {
            shown.push(e);
            continue;
        };
        match primaries.get(m) {
            Some(p) if p != &e.id && present.contains(p.as_str()) => {
                also.entry(p.clone())
                    .or_default()
                    .push(mine.name(&e.calendar_id));
            }
            Some(p) if p == &e.id => shown.push(e),
            _ => {
                if let Some(p) = fallback_primary.get(m) {
                    also.entry(p.clone())
                        .or_default()
                        .push(mine.name(&e.calendar_id));
                } else {
                    fallback_primary.insert(m, e.id.clone());
                    shown.push(e);
                }
            }
        }
    }
    let mut out = Vec::new();
    for e in &shown {
        let mut v = view(e, &mine, tz);
        if let Some(a) = also.get(&e.id) {
            v["also_in"] = json!(a);
        }
        let n = CalendarRepo::new(c).attendee_count(&e.id)?;
        if n > 0 {
            v["attendees"] = json!(n);
        }
        if busy_for_me(e, &mine_ids) {
            let clash: Vec<&str> = shown
                .iter()
                .filter(|o| {
                    o.id != e.id
                        && busy_for_me(o, &mine_ids)
                        && o.start_ms < e.end_ms
                        && o.end_ms > e.start_ms
                })
                .map(|o| o.id.as_str())
                .collect();
            if !clash.is_empty() {
                v["conflicts_with"] = json!(clash);
            }
        }
        out.push(v);
    }
    Ok(json!({"range": r, "events": out, "calendars": status(&mine, &cals, tz)}))
}

#[derive(Debug, Clone, Serialize)]
struct AgendaCalendarStatus<'a> {
    id: &'a str,
    name: &'a str,
    scope: CalendarScope,
    color: Option<&'a str>,
    state: &'a str,
    as_of: Option<String>,
    error: Option<&'a str>,
}

/// Which calendars the answer came from and how fresh each is.
fn status<'a>(mine: &'a Mine, ids: &[String], tz: Tz) -> Vec<AgendaCalendarStatus<'a>> {
    ids.iter()
        .filter_map(|id| mine.cal(id))
        .map(|c| AgendaCalendarStatus {
            id: &c.id,
            name: &c.name,
            scope: mine.scope(c),
            color: c.color.as_deref(),
            state: &c.sync_state,
            as_of: c.synced_at.map(|t| local(t, tz)),
            error: c.sync_error.as_deref(),
        })
        .collect()
}

pub fn search(
    c: &mut impl Read,
    ws: &str,
    user: &str,
    q: &str,
    r: &Range,
    tz: Tz,
    limit: usize,
) -> ApiResult<Value> {
    search_scoped(c, ws, user, q, r, tz, limit, &CalendarReadScope::default())
}

#[allow(clippy::too_many_arguments)]
pub fn search_scoped(
    c: &mut impl Read,
    ws: &str,
    user: &str,
    q: &str,
    r: &Range,
    tz: Tz,
    limit: usize,
    scope: &CalendarReadScope,
) -> ApiResult<Value> {
    let q = q.trim();
    if q.is_empty() || q.chars().count() > 200 {
        return Err(ApiError::invalid("query"));
    }
    let mine = Mine::load_scoped(c, ws, user, scope.allowed_connections.as_ref())?;
    let cals = mine.visible();
    let found = CalendarRepo::new(c).search(&cals, q, r.from_ms, r.to_ms, limit)?;
    Ok(
        json!({"range": r, "query": q, "events": found.iter().map(|e| view(e, &mine, tz)).collect::<Vec<_>>()}),
    )
}

/// One event of the owner's, by event or meeting id, with its attendees.
pub fn event(
    c: &mut impl Read,
    ws: &str,
    user: &str,
    id: &str,
    tz: Tz,
) -> ApiResult<(EventRow, Value)> {
    event_scoped(c, ws, user, id, tz, &CalendarReadScope::default())
}

/// One event of the owner's within `scope`, by event or meeting id, with its attendees.
pub fn event_scoped(
    c: &mut impl Read,
    ws: &str,
    user: &str,
    id: &str,
    tz: Tz,
    scope: &CalendarReadScope,
) -> ApiResult<(EventRow, Value)> {
    let id = if id.starts_with("mtg_") {
        CalendarRepo::new(c)
            .meeting_primary(ws, user, id)?
            .ok_or_else(|| ApiError::not_found("日程"))?
    } else {
        id.to_string()
    };
    let e = CalendarRepo::new(c)
        .event(&id)?
        .filter(|e| e.workspace_id == ws && e.owner_user == user)
        .ok_or_else(|| ApiError::not_found("日程"))?;
    let mine = Mine::load_scoped(c, ws, user, scope.allowed_connections.as_ref())?;
    if scope.allowed_connections.is_some() || !scope.allow_other_people {
        let Some(cal) = mine.cal(&e.calendar_id) else {
            return Err(ApiError::not_found("日程"));
        };
        if !scope.allow_other_people && !mine.scope(cal).visible_in_agenda() {
            return Err(ApiError::not_found("日程"));
        }
    }
    let mut v = view(&e, &mine, tz);
    if e.deleted_ms.is_some() {
        v["deleted"] = json!(true);
    }
    v["attendees"] = json!(CalendarRepo::new(c).attendees(&e.id)?);
    if let Some(m) = &e.meeting_id {
        let others: Vec<String> = CalendarRepo::new(c)
            .other_occurrence_calendars(m, &e.id)?
            .iter()
            .filter(|cal_id| {
                if scope.allowed_connections.is_none() && scope.allow_other_people {
                    return true;
                }
                mine.cal(cal_id).is_some_and(|cal| {
                    scope.allow_other_people || mine.scope(cal).visible_in_agenda()
                })
            })
            .map(|x| mine.name(x))
            .collect();
        if !others.is_empty() {
            v["also_in"] = json!(others);
        }
    }
    if let Some(cal) = mine.cal(&e.calendar_id) {
        v["as_of"] = json!(cal.synced_at.map(|t| local(t, tz)));
    }
    Ok((e, v))
}

/// Busy times of a person (`None`: the owner) from the owner's calendars bound to them, merged.
pub fn busy(
    c: &mut impl Read,
    mine: &Mine,
    party: Option<&str>,
    from: i64,
    to: i64,
) -> ApiResult<Option<Vec<(i64, i64)>>> {
    let cals = mine.of(party);
    if cals.is_empty() {
        return Ok(None);
    }
    // all-day events do not make anyone busy: an empty date range leaves them out
    let mut xs: Vec<(i64, i64)> = CalendarRepo::new(c)
        .in_range(&cals, from, to, "9999", "0000")?
        .iter()
        .filter(|e| is_busy_event(e))
        .map(|e| (e.start_ms.max(from), e.end_ms.min(to)))
        .filter(|(s, e)| e > s)
        .collect();
    xs.sort();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (s, e) in xs {
        match out.last_mut() {
            Some(l) if s <= l.1 => l.1 = l.1.max(e),
            _ => out.push((s, e)),
        }
    }
    Ok(Some(out))
}

/// The name of a contact.
fn party_name(c: &mut impl Read, id: &str) -> ApiResult<String> {
    Ok(Parties::new(c).name(id)?.unwrap_or_else(|| id.to_string()))
}

/// A person as an agent names them: a contact id, `me`, or a name exactly one contact has.
pub fn person(c: &mut impl Read, ws: &str, who: &str) -> ApiResult<Option<String>> {
    let who = who.trim();
    if who.is_empty() || who.eq_ignore_ascii_case("me") {
        return Ok(None);
    }
    let mut parties = Parties::new(c);
    if parties.is_present(ws, who)? {
        return Ok(Some(parties.current(who.to_string())?));
    }
    let ids = parties.active_by_name(ws, who)?;
    match ids.as_slice() {
        [one] => Ok(Some(one.clone())),
        [] => Err(ApiError::rule(format!(
            "找不到联系人「{who}」：先用 steve_contacts_find 查到 id"
        ))),
        _ => Err(ApiError::rule(format!(
            "「{who}」有重名的联系人：用 steve_contacts_find 查到 id 再传"
        ))),
    }
}

/// Free/busy of one person over `r`.
pub fn freebusy(
    c: &mut impl Read,
    ws: &str,
    user: &str,
    party: Option<&str>,
    r: &Range,
    tz: Tz,
) -> ApiResult<Value> {
    let mine = Mine::load(c, ws, user)?;
    let name = match party {
        Some(p) => party_name(c, p)?,
        None => "me".into(),
    };
    let Some(b) = busy(c, &mine, party, r.from_ms, r.to_ms)? else {
        return Ok(json!({"range": r, "person": {"id": party, "name": name}, "known": false}));
    };
    Ok(
        json!({"range": r, "person": {"id": party, "name": name}, "known": true,
        "busy": b.iter().map(|(s, e)| json!({"start": local(*s, tz), "end": local(*e, tz), "start_ms": s, "end_ms": e})).collect::<Vec<_>>(),
        "calendars": status(&mine, &mine.of(party), tz)}),
    )
}

/// Free times of `duration` minutes for the owner and `people`, inside `r`, in working hours on
/// working days, on the [`Settings::slot_step_min`] grid, not before now: the earliest
/// [`Settings::slots`] that do not overlap each other, each with why it was chosen. People without
/// a calendar are named in `unknown` and not counted.
pub fn find_time(
    c: &mut impl Read,
    ws: &str,
    user: &str,
    people: &[Option<String>],
    minutes: i64,
    r: &Range,
    tz: Tz,
    now: i64,
    s: &Settings,
) -> ApiResult<Value> {
    find_time_scoped(
        c,
        ws,
        user,
        people,
        minutes,
        r,
        tz,
        now,
        s,
        &CalendarReadScope::default(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn find_time_scoped(
    c: &mut impl Read,
    ws: &str,
    user: &str,
    people: &[Option<String>],
    minutes: i64,
    r: &Range,
    tz: Tz,
    now: i64,
    s: &Settings,
    scope: &CalendarReadScope,
) -> ApiResult<Value> {
    if !(5..=24 * 60).contains(&minutes) {
        return Err(ApiError::invalid("duration_min"));
    }
    let mine = Mine::load_scoped(c, ws, user, scope.allowed_connections.as_ref())?;
    let mut all: Vec<(i64, i64)> = Vec::new();
    let (mut known, mut unknown) = (Vec::new(), Vec::new());
    let mut seen = HashSet::new();
    for p in std::iter::once(None).chain(people.iter().cloned()) {
        let p = p.filter(|p| Some(p) != mine.me.as_ref());
        if !scope.allow_other_people && p.is_some() {
            return Err(ApiError::rule(
                "当前对话只能查看你本人的日程空闲时间，不能查询其他人的日历",
            ));
        }
        if !seen.insert(p.clone()) {
            continue;
        }
        let name = match &p {
            Some(id) => party_name(c, id)?,
            None => "me".into(),
        };
        match busy(c, &mine, p.as_deref(), r.from_ms, r.to_ms)? {
            Some(b) => {
                all.extend(b);
                known.push(json!({"id": p, "name": name}));
            }
            None => unknown.push(json!({"id": p, "name": name})),
        }
    }
    all.sort();
    let len = minutes * 60_000;
    let step = s.slot_step_min.max(5) * 60_000;
    let mut slots: Vec<(i64, i64)> = Vec::new();
    let mut d = local_date(r.from_ms.max(now), tz);
    let last = local_date(r.to_ms - 1, tz);
    while d <= last && slots.len() < s.slots {
        if s.work_days.contains(&d.weekday().number_from_monday()) {
            let day_start = ics::local_ms(tz, d.and_time(s.work_start));
            let day_end = ics::local_ms(tz, d.and_time(s.work_end));
            // the first grid point at or after the later of the range start, now and 09:00
            let from = day_start.max(r.from_ms).max(now);
            let mut at = day_start + ((from - day_start + step - 1).max(0) / step) * step;
            while at + len <= day_end.min(r.to_ms) && slots.len() < s.slots {
                let end = at + len;
                let clash = all.iter().find(|(bs, be)| *bs < end && *be > at);
                match clash {
                    Some((_, be)) => {
                        // jump past the busy time, back onto the grid
                        at = day_start + ((be - day_start + step - 1) / step) * step;
                    }
                    None => {
                        slots.push((at, end));
                        at = end + ((step - (end - day_start) % step) % step);
                    }
                }
            }
        }
        d += Duration::days(1);
    }
    let hours = format!(
        "{}–{}",
        s.work_start.format("%H:%M"),
        s.work_end.format("%H:%M")
    );
    let out: Vec<Value> = slots
        .iter()
        .enumerate()
        .map(|(i, (a, b))| {
            let mut why = vec![
                format!("工作日的工作时间内（{hours}，{}）", tz.name()),
                if known.len() > 1 { "参与的人这段时间都没有日程".to_string() } else { "你这段时间没有日程".to_string() },
            ];
            if i == 0 {
                why.push("范围内最早的空档".into());
            }
            json!({"start": local(*a, tz), "end": local(*b, tz), "start_ms": a, "end_ms": b, "why": why})
        })
        .collect();
    Ok(
        json!({"range": r, "duration_min": minutes, "slots": out, "checked": known, "unknown": unknown,
        "note": if unknown.is_empty() { Value::Null } else { json!("unknown 里的人没有接入日历，没有算他们的忙闲") }}),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn runtime_dst_table() {
        for (name, text) in [
            ("America/New_York", "2026-03-08 02:15"),
            ("Europe/London", "2026-10-25 01:30"),
        ] {
            let z = steve_runtime::tz::Zone::parse(name).unwrap();
            let wall = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
            let ms = z.instant(wall).unwrap();
            assert_eq!(
                parse_time(text, name.parse().unwrap(), ms, false).unwrap(),
                ms
            );
            assert_eq!(
                local(ms, name.parse().unwrap()),
                z.local(ms).unwrap().format("%Y-%m-%d %H:%M").to_string()
            );
        }
    }

    use super::*;

    const TZ: Tz = chrono_tz::Asia::Shanghai;

    #[test]
    fn times_parse_in_the_readers_zone() {
        let now = DateTime::parse_from_rfc3339("2026-11-17T10:00:00+08:00")
            .unwrap()
            .timestamp_millis();
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis();
        assert_eq!(
            parse_time("2026-11-18T14:00", TZ, now, false),
            Ok(at("2026-11-18T14:00:00+08:00"))
        );
        assert_eq!(
            parse_time("2026-11-18", TZ, now, false),
            Ok(at("2026-11-18T00:00:00+08:00"))
        );
        assert_eq!(
            parse_time("2026-11-18", TZ, now, true),
            Ok(at("2026-11-19T00:00:00+08:00"))
        );
        assert_eq!(
            parse_time("tomorrow", TZ, now, false),
            Ok(at("2026-11-18T00:00:00+08:00"))
        );
        assert_eq!(
            parse_time("2026-11-18T06:00:00Z", TZ, now, false),
            Ok(at("2026-11-18T14:00:00+08:00"))
        );
        assert!(parse_time("next friday", TZ, now, false).is_err());
        let r = range(None, None, TZ, now).unwrap();
        assert_eq!(
            (r.from.as_str(), r.to.as_str()),
            ("2026-11-17 00:00", "2026-11-18 00:00")
        );
        assert!(range(Some("2026-11-18"), Some("2026-11-17T00:00"), TZ, now).is_err());
    }
}
