//! The sync engine: one connection at a time, its calendars, then each enabled calendar's events.
//!
//! - With feature `changes` the source is asked for what changed since the stored cursor (none: the
//!   whole window); `full: true` replaces the window. A cursor never brings what only moved into
//!   the window, so once the last whole-window pull is [`crate::Settings::full_every_ms`] old the window
//!   is pulled again without one. Without it the window is listed and replaces
//!   what the cache had there.
//! - Someone else's calendar keeps only times (`detail = busy`) unless its owner chose details:
//!   with feature `freebusy` only busy times are asked for, otherwise what comes is stripped before
//!   it is written.
//! - A failure marks only that calendar (`sync_state = error`, `sync_error`); its cache stays and
//!   says when it was last right (`synced_at`).
//! - Event ids are a hash of (calendar, provider id, original start), so a resync keeps them.
//! - `version` goes up only for what matters to the people in a meeting: time, place, attendees,
//!   status, my reply.
//!
//! Nothing here starts a flow yet: calendar triggers come with the calendar automations.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{NaiveDate, NaiveTime, Timelike};
use regex::Regex;
use serde::Serialize;
use steve_modules::accounts::connections::{ConnCx, Health};
use steve_modules::vault::VaultError;
use steve_modules::{ApiError, ApiResult};
use steve_runtime::tz::Zone;

use crate::profile::{
    Busy, Changes, RemoteCalendar, RemoteEvent, SourceError, SourceSyncError, When, Window, feature,
};
use crate::{Calendar, CalendarDetail, CalendarScope, hash, ics, lock, merge, normalize_hex_color};
use steve_store::calendar::{AttRow, CalRow, CalendarRepo, EventRow, Meeting, Written};
use steve_store::{
    ConnRow, Read, StoreError,
    accounts::Accounts,
    connections::{ConnectionSource, Connections},
    parties::Parties,
};

/// Snapshot of connection fields whose change should lift backoff and wake calendar sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConnSig {
    status: String,
    cal_read: bool,
    revision: i64,
}

impl ConnSig {
    fn from_source(row: &ConnectionSource) -> Self {
        Self {
            status: row.status.clone(),
            cal_read: row.caps.iter().any(|c| c == "cal.read"),
            revision: row.revision,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeResetReason {
    Recovery,
    Reauth,
    CapEnabled,
}

impl WakeResetReason {
    fn as_label(self) -> &'static str {
        match self {
            Self::Recovery => "recovery",
            Self::Reauth => "reauth",
            Self::CapEnabled => "cap_enabled",
        }
    }
}

fn reset_reason(prev: &ConnSig, next: &ConnSig) -> Option<WakeResetReason> {
    if !prev.cal_read && next.cal_read {
        Some(WakeResetReason::CapEnabled)
    } else if (prev.cal_read && !next.cal_read) || next.status != "ok" {
        None
    } else if prev.revision != next.revision {
        Some(WakeResetReason::Reauth)
    } else if prev.status == "error" {
        Some(WakeResetReason::Recovery)
    } else {
        None
    }
}

fn record_wake_reset(reason: WakeResetReason) {
    metrics::counter!(
        "steve_calendar_sync_wake_reset_total",
        "reason" => reason.as_label()
    )
    .increment(1);
}

/// Bounded calendar source label for metrics.
fn calendar_source_label(adapter: &str) -> &'static str {
    match adapter {
        "ics" => "ics",
        "demo" => "demo",
        "ext_ws" => "ext_ws",
        "ext_ws.bot" => "ext_ws.bot",
        _ => "other",
    }
}

fn record_calendar_sync(
    source: &'static str,
    result: &'static str,
    elapsed_secs: f64,
    changed: usize,
    deleted: usize,
) {
    thread_local! {
        static SYNC_TOTAL: std::cell::RefCell<HashMap<(&'static str, &'static str), metrics::Counter>> =
            std::cell::RefCell::new(HashMap::new());
        static SYNC_DURATION: std::cell::RefCell<HashMap<&'static str, metrics::Histogram>> =
            std::cell::RefCell::new(HashMap::new());
        static EVENTS_SYNCED: std::cell::RefCell<HashMap<(&'static str, &'static str), metrics::Counter>> =
            std::cell::RefCell::new(HashMap::new());
    }
    SYNC_TOTAL.with(|c| {
        c.borrow_mut()
            .entry((source, result))
            .or_insert_with(|| {
                metrics::counter!(
                    "steve_calendar_sync_total",
                    "source" => source,
                    "result" => result
                )
            })
            .increment(1);
    });
    SYNC_DURATION.with(|c| {
        c.borrow_mut()
            .entry(source)
            .or_insert_with(
                || metrics::histogram!("steve_calendar_sync_duration_seconds", "source" => source),
            )
            .record(elapsed_secs);
    });
    if changed > 0 || deleted > 0 {
        EVENTS_SYNCED.with(|c| {
            let mut c = c.borrow_mut();
            if changed > 0 {
                c.entry((source, "changed"))
                    .or_insert_with(|| {
                        metrics::counter!(
                            "steve_calendar_events_synced_total",
                            "source" => source,
                            "op" => "changed"
                        )
                    })
                    .increment(changed as u64);
            }
            if deleted > 0 {
                c.entry((source, "deleted"))
                    .or_insert_with(|| {
                        metrics::counter!(
                            "steve_calendar_events_synced_total",
                            "source" => source,
                            "op" => "deleted"
                        )
                    })
                    .increment(deleted as u64);
            }
        });
    }
}

/// Maximum per-connection calendar sync error records retained in memory.
/// Oldest entries by `(at_ms, connection_id)` are evicted once exceeded so repeated
/// connect/disconnect churn cannot accumulate unbounded state.
pub const MAX_LAST_ERRORS: usize = 256;

fn insert_bounded_error(
    map: &mut HashMap<String, SourceSyncError>,
    conn: String,
    err: SourceSyncError,
    cap: usize,
) {
    map.insert(conn.clone(), err);
    while map.len() > cap {
        let victim = map
            .iter()
            .filter(|(k, _)| *k != &conn)
            .min_by(|(ka, va), (kb, vb)| va.at_ms.cmp(&vb.at_ms).then_with(|| ka.cmp(kb)))
            .map(|(k, _)| k.clone());
        let Some(victim) = victim else { break };
        map.remove(&victim);
    }
}

struct FailedCalSnapshot {
    id: String,
    prev_state: String,
    prev_error: Option<String>,
    written_error: String,
}

#[cfg(test)]
type TestAsyncHook =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

#[cfg(test)]
static BEFORE_FAIL_REPORT_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, TestAsyncHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
static AFTER_FAIL_REPORT_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, TestAsyncHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
static AFTER_SYNC_CONNECTION_HOOKS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, TestAsyncHook>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(test)]
async fn maybe_run_hook(
    hooks: &std::sync::LazyLock<std::sync::Mutex<HashMap<String, TestAsyncHook>>>,
    conn: &str,
) {
    let hook = lock(hooks).remove(conn);
    if let Some(f) = hook {
        f().await;
    }
}

/// Text kept of an event: title and place, the description's start.
const TITLE_MAX: usize = 500;
const EXCERPT_MAX: usize = 500;
const URL_MAX: usize = 2048;
/// Attendees kept per event.
const ATTENDEES_MAX: usize = 200;

pub(crate) fn api(e: VaultError) -> ApiError {
    match e {
        VaultError::Api(a) => a,
        e => ApiError::Rule(e.to_string()),
    }
}

/// Outcome shape passed to `record_post_health_sig` after reporting connection health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostHealthMode {
    CleanOk,
    NonAuthFailure,
    AuthFailure,
}

/// What one sync did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SyncReport {
    /// The connection is a calendar source.
    pub source: bool,
    pub calendars: usize,
    /// Events written new or changed in a way that matters.
    pub changed: usize,
    pub deleted: usize,
    /// Per calendar that failed: its name and why.
    pub errors: Vec<(String, String)>,
    /// A sync asked for by hand right after another: nothing was pulled.
    pub skipped: bool,
    /// Internal flag: this sync reported `Health::Auth` (expecting `status = "reauth"`).
    #[serde(skip)]
    pub(crate) reported_auth: bool,
}

/// A meeting link in text: the hosts of the common video meeting services, https only.
pub fn meeting_link(text: &str) -> Option<String> {
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"https://(?:[a-z0-9-]+\.)*(?:zoom\.us|zoom\.com\.cn|meet\.google\.com|teams\.microsoft\.com|teams\.live\.com|webex\.com|meeting\.tencent\.com|vc\.feishu\.cn|meetings\.feishu\.cn|vc\.larksuite\.com|meetings\.larksuite\.com|meeting\.dingtalk\.com|whereby\.com|meet\.jit\.si)(?:/[^\s<>\x22')\]]*)?")
            .expect("meeting link pattern")
    });
    RE.find(text)
        .map(|m| m.as_str().to_string())
        .filter(|u| u.len() <= URL_MAX)
}

fn cut(s: Option<&str>, n: usize) -> Option<String> {
    let s = s?.trim();
    if s.is_empty() {
        return None;
    }
    let mut out: String = s
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(n)
        .collect();
    if s.chars().count() > n {
        out.push('…');
    }
    Some(out)
}

/// `s` cut to `n` characters (with `…`).
pub(crate) fn cut_text(s: &str, n: usize) -> String {
    cut(Some(s), n).unwrap_or_default()
}

fn excerpt(s: Option<&str>) -> Option<String> {
    let flat = s?.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(Some(&flat), EXCERPT_MAX)
}

/// The contact an email belongs to, following a merge when necessary.
fn party_of_email(c: &mut impl Read, ws: &str, email: &str) -> steve_store::Result<Option<String>> {
    let party = Accounts::new(c).party_by_email(ws, &email.trim().to_ascii_lowercase())?;
    party.map(|id| Parties::new(c).current(id)).transpose()
}

/// A source's zone when supplied, otherwise the owner's.
fn tz_of(c: &mut impl Read, ws: &str, user: &str, name: Option<&str>) -> steve_store::Result<Zone> {
    if let Some(zone) = name.and_then(|n| Zone::parse(n).ok()) {
        return Ok(zone);
    }
    let policy = crate::query::user_tz(c, ws, user)?;
    Ok(Zone::parse(policy.name()).expect("policy IANA zone"))
}

fn day(d: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(d.trim(), "%Y-%m-%d").ok()
}

/// Local hour/minute representing a provider's end-of-day boundary (`23:59[:ss]`) for whole-day events.
const END_OF_DAY_HOUR: u32 = 23;
const END_OF_DAY_MINUTE: u32 = 59;

struct EventTimes {
    all_day: bool,
    start_ms: i64,
    end_ms: i64,
    start_date: Option<String>,
    end_date: Option<String>,
}

fn all_day_times(start: NaiveDate, end: NaiveDate, zone: &Zone) -> Result<EventTimes, String> {
    let at = |d: NaiveDate| {
        zone.instant(d.and_time(NaiveTime::MIN))
            .map_err(|e| e.to_string())
    };
    Ok(EventTimes {
        all_day: true,
        start_ms: at(start)?,
        end_ms: at(end)?,
        start_date: Some(start.format("%Y-%m-%d").to_string()),
        end_date: Some(end.format("%Y-%m-%d").to_string()),
    })
}

/// Detects whole-day spans sent as timestamps in `zone`:
/// - Midnight to later midnight (`00:00:00` -> `00:00:00`, DST-safe for 23h/25h days).
/// - Midnight to end-of-day (`00:00:00` -> `23:59[:ss]`), normalized to exclusive next-day midnight.
fn whole_day_span(start_ms: i64, end_ms: i64, zone: &Zone) -> Option<(NaiveDate, NaiveDate)> {
    if end_ms <= start_ms {
        return None;
    }
    let ls = zone.local(start_ms).ok()?;
    if ls.time() != NaiveTime::MIN {
        return None;
    }
    let le = zone.local(end_ms).ok()?;
    if le.time() == NaiveTime::MIN && le.date() > ls.date() {
        return Some((ls.date(), le.date()));
    }
    if le.hour() == END_OF_DAY_HOUR && le.minute() == END_OF_DAY_MINUTE && le.date() >= ls.date() {
        return Some((ls.date(), le.date().succ_opt()?));
    }
    None
}

fn is_utc_zone(zone: &Zone) -> bool {
    matches!(zone.name(), "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT")
}

/// Resolve timed/all-day boundaries in the event or calendar zone, normalizing whole-day
/// `00:00–24:00` and `00:00–23:59[:ss]` timed spans into canonical `all_day` date intervals.
fn event_times(e: &RemoteEvent, zone: &Zone) -> Result<EventTimes, String> {
    let ev_zone = e.start.tz.as_deref().and_then(|z| Zone::parse(z).ok());
    match (&e.start, &e.end) {
        (When { ms: Some(s), .. }, end) => {
            if end.ms.is_none()
                && let Some(start_day) = e.start.date.as_deref().and_then(day)
            {
                let end_day = end
                    .date
                    .as_deref()
                    .and_then(day)
                    .filter(|d| *d > start_day)
                    .unwrap_or(start_day + chrono::Duration::days(1));
                let z = ev_zone.as_ref().unwrap_or(zone);
                return all_day_times(start_day, end_day, z);
            }
            let end_ms = end.ms.unwrap_or(*s).max(*s);
            let matched = match ev_zone.as_ref() {
                Some(ez) => whole_day_span(*s, end_ms, ez)
                    .map(|span| (span, ez))
                    .or_else(|| {
                        (is_utc_zone(ez) && !is_utc_zone(zone))
                            .then(|| whole_day_span(*s, end_ms, zone).map(|span| (span, zone)))
                            .flatten()
                    }),
                None => whole_day_span(*s, end_ms, zone).map(|span| (span, zone)),
            };
            if let Some(((start_day, end_day), mz)) = matched {
                return all_day_times(start_day, end_day, mz);
            }
            Ok(EventTimes {
                all_day: false,
                start_ms: *s,
                end_ms,
                start_date: None,
                end_date: None,
            })
        }
        (When { date: Some(s), .. }, end) => {
            let start_day = day(s).ok_or("bad start date")?;
            let end_day = end
                .date
                .as_deref()
                .and_then(day)
                .filter(|d| *d > start_day)
                .unwrap_or(start_day + chrono::Duration::days(1));
            let z = ev_zone.as_ref().unwrap_or(zone);
            all_day_times(start_day, end_day, z)
        }
        _ => Err("event without a start".into()),
    }
}

/// Who the people in an event are.
pub(crate) struct People<'a, C> {
    pub(crate) c: &'a mut C,
    pub(crate) ws: &'a str,
    pub(crate) me: Option<&'a str>,
    pub(crate) cache: HashMap<String, Option<String>>,
}

impl<C: Read> People<'_, C> {
    fn of(&mut self, email: Option<&str>) -> steve_store::Result<Option<String>> {
        let Some(email) = email else { return Ok(None) };
        let key = email.trim().to_ascii_lowercase();
        if let Some(p) = self.cache.get(&key) {
            return Ok(p.clone());
        }
        let party = party_of_email(self.c, self.ws, &key)?;
        self.cache.insert(key, party.clone());
        Ok(party)
    }
}

pub(crate) enum NormalizeError {
    Invalid(String),
    Store(StoreError),
}

impl From<StoreError> for NormalizeError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// `e` as the cache keeps it, or why it is refused. `busy`: only its time.
pub(crate) fn normalize(
    cal: &CalRow,
    e: &RemoteEvent,
    busy: bool,
    people: &mut People<'_, impl Read>,
) -> Result<(EventRow, Vec<AttRow>), NormalizeError> {
    let id = e.id.trim();
    if id.is_empty() || id.len() > 1024 {
        return Err(NormalizeError::Invalid("event without a valid id".into()));
    }
    let zone = tz_of(
        people.c,
        &cal.workspace_id,
        &cal.owner_user,
        cal.tz.as_deref(),
    )?;
    let EventTimes {
        all_day,
        start_ms,
        end_ms,
        start_date,
        end_date,
    } = event_times(e, &zone).map_err(NormalizeError::Invalid)?;
    let status = match e.status.as_deref() {
        Some(s @ ("confirmed" | "tentative" | "cancelled")) => s.to_string(),
        _ => "confirmed".into(),
    };
    let rsvp_ok = |r: Option<&str>| {
        r.filter(|r| matches!(*r, "accepted" | "declined" | "tentative" | "needs_action"))
            .map(str::to_string)
    };
    let mut atts: Vec<AttRow> = Vec::new();
    let (mut org_party, mut org_email, mut org_name, mut i_org) = (None, None, None, false);
    let mut my_rsvp = rsvp_ok(e.my_rsvp.as_deref());
    let (mut title, mut location, mut link, mut text) = (None, None, None, None);
    if !busy {
        if let Some(o) = &e.organizer {
            org_email = o.email.as_deref().map(|x| x.trim().to_ascii_lowercase());
            org_party = people.of(org_email.as_deref())?;
            org_name = cut(o.name.as_deref(), 200);
            i_org = o.me || (org_party.is_some() && org_party.as_deref() == people.me);
        }
        for a in e.attendees.iter().take(ATTENDEES_MAX) {
            let email = a
                .who
                .email
                .as_deref()
                .map(|x| x.trim().to_ascii_lowercase());
            let party = people.of(email.as_deref())?;
            let is_self = a.who.me || (party.is_some() && party.as_deref() == people.me);
            let rsvp = rsvp_ok(a.rsvp.as_deref());
            if is_self && my_rsvp.is_none() {
                my_rsvp = rsvp.clone();
            }
            atts.push(AttRow {
                party_id: party,
                email,
                name: cut(a.who.name.as_deref(), 200),
                ext_ref: cut(a.who.ext_ref.as_deref(), 512),
                rsvp,
                organizer: a.organizer,
                optional: a.optional,
                is_self,
            });
        }
        title = cut(e.title.as_deref(), TITLE_MAX);
        location = cut(e.location.as_deref(), TITLE_MAX);
        link = e
            .meeting_url
            .as_deref()
            .filter(|u| u.starts_with("https://") && u.len() <= URL_MAX)
            .map(str::to_string)
            .or_else(|| e.location.as_deref().and_then(meeting_link))
            .or_else(|| e.description.as_deref().and_then(meeting_link));
        text = excerpt(e.description.as_deref());
    } else {
        my_rsvp = None;
    }
    let mut who: Vec<String> = atts
        .iter()
        .map(|a| {
            format!(
                "{}={}",
                a.email.clone().or(a.ext_ref.clone()).unwrap_or_default(),
                a.rsvp.clone().unwrap_or_default()
            )
        })
        .collect();
    who.sort();
    let fingerprint = hash(&[
        &start_ms.to_string(),
        &end_ms.to_string(),
        &all_day.to_string(),
        start_date.as_deref().unwrap_or(""),
        end_date.as_deref().unwrap_or(""),
        location.as_deref().unwrap_or(""),
        &status,
        my_rsvp.as_deref().unwrap_or(""),
        &who.join(","),
    ]);
    let original = e
        .original_start
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    Ok((
        EventRow {
            id: format!("ev_{}", hash(&[&cal.id, id, original.unwrap_or("")])),
            calendar_id: cal.id.clone(),
            workspace_id: cal.workspace_id.clone(),
            owner_user: cal.owner_user.clone(),
            meeting_id: None,
            ext_id: id.to_string(),
            series_ext_id: cut(e.series_id.as_deref(), 1024),
            original_start: original.map(str::to_string),
            ical_uid: if busy {
                None
            } else {
                cut(e.ical_uid.as_deref(), 1024)
            },
            sequence: e.sequence,
            etag: cut(e.etag.as_deref(), 512),
            version: 1,
            fingerprint,
            title,
            location,
            meeting_url: link,
            excerpt: text,
            start_ms,
            end_ms,
            tz: e.start.tz.clone().filter(|z| ics::zone(z).is_some()),
            all_day,
            start_date,
            end_date,
            status,
            my_rsvp,
            organizer_party: org_party,
            organizer_email: org_email,
            organizer_name: org_name,
            i_am_organizer: i_org,
            can_modify: !busy && e.can_modify && matches!(cal.role.as_str(), "writer" | "owner"),
            busy_only: busy,
            deleted_ms: None,
        },
        atts,
    ))
}

fn busy_event(b: &Busy) -> RemoteEvent {
    RemoteEvent {
        id: format!("busy:{}:{}", b.start_ms, b.end_ms),
        start: When::at(b.start_ms),
        end: When::at(b.end_ms.max(b.start_ms)),
        ..Default::default()
    }
}

fn source_text(e: &SourceError) -> String {
    let s = e.to_string();
    s.chars().take(300).collect()
}

/// What a calendar's events came back as.
enum Pulled {
    /// The whole window.
    Full(Vec<RemoteEvent>, Option<String>),
    /// Changes since the cursor.
    Delta(Changes),
}

/// How a calendar source may be accessed by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SourceAccess {
    /// Connection is `ok` or `error` and eligible for live sync and edits.
    Live(crate::Features),
    /// Connection is `paused`; cached calendars stay visible read-only with zero external I/O.
    Paused(crate::Features),
}

impl SourceAccess {
    pub(crate) fn features(self) -> crate::Features {
        match self {
            Self::Live(f) | Self::Paused(f) => f,
        }
    }
}

impl Calendar {
    fn window(&self) -> Window {
        let now = self.now();
        let s = self.settings();
        Window {
            from_ms: now - s.past_days * 86_400_000,
            to_ms: now + s.future_days * 86_400_000,
        }
    }

    fn running(&self, conn: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.0.running)
            .entry(conn.to_string())
            .or_default()
            .clone()
    }

    fn cal_read_enabled(&self, row: &ConnRow) -> bool {
        let (caps, available) = self.connections().effective_caps_and_available(row);
        !available.iter().any(|c| c == "cal.read") || caps.iter().any(|c| c == "cal.read")
    }

    /// Whether `conn` is a calendar source now: its adapter has a source, it is up, and it reads
    /// calendars (built-in sources: `cal.read` is on; a connector: it declares the profile).
    pub async fn is_source(
        &self,
        ws: &str,
        conn: &str,
    ) -> ApiResult<Option<(ConnCx, crate::Features)>> {
        let row = self
            .0
            .m
            .store
            .read(|r| steve_store::Connections(r).get(conn))?
            .filter(|r| r.workspace_id == ws);
        let Some(row) = row else { return Ok(None) };
        let Some(src) = self.source(&row.adapter) else {
            return Ok(None);
        };
        if !matches!(row.status.as_str(), "ok" | "error") {
            return Ok(None);
        }
        if !self.cal_read_enabled(&row) {
            return Ok(None);
        }
        let cx = self.connections().cx(ws, conn).map_err(api)?;
        match src.features(&cx).await {
            Ok(Some(f)) => Ok(Some((cx, f))),
            Ok(None) => Ok(None),
            Err(e) => {
                tracing::debug!(connection = conn, "calendar features unavailable: {e}");
                Ok(None)
            }
        }
    }

    /// Resolves whether `conn` is visible on `/calendar/sources*` for `owner_user`, distinguishing
    /// live syncable connections (`ok`/`error`) from paused ones (`paused`) without performing any
    /// external I/O when paused.
    pub(crate) async fn visible_source(
        &self,
        ws: &str,
        conn: &str,
        owner_user: &str,
    ) -> ApiResult<Option<SourceAccess>> {
        let row = self
            .0
            .m
            .store
            .read(|r| steve_store::Connections(r).get(conn))?
            .filter(|r| r.workspace_id == ws);
        let Some(row) = row else { return Ok(None) };
        let Some(src) = self.source(&row.adapter) else {
            return Ok(None);
        };
        if !self.cal_read_enabled(&row) {
            return Ok(None);
        }
        let cx = self.connections().cx(ws, conn).map_err(api)?;
        match row.status.as_str() {
            "ok" | "error" => match src.features(&cx).await {
                Ok(Some(f)) => Ok(Some(SourceAccess::Live(f))),
                Ok(None) => Ok(None),
                Err(e) => {
                    tracing::debug!(connection = conn, "calendar features unavailable: {e}");
                    Ok(None)
                }
            },
            "paused" => {
                // Never call `src.features` on a paused connection so zero external I/O can occur.
                let cached = src.cached_features(&cx);
                let has_cached = self.0.m.store.read(|r| {
                    Ok::<_, StoreError>(
                        CalendarRepo::new(r)
                            .of_connection(conn)?
                            .iter()
                            .any(|c| c.owner_user == owner_user && !c.gone),
                    )
                })?;
                if cached.is_some() || has_cached {
                    Ok(Some(SourceAccess::Paused(cached.unwrap_or_default())))
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    /// Syncs one connection now. `manual`: asked for by hand, skipped right after another sync.
    pub async fn sync_connection(
        &self,
        ws: &str,
        conn: &str,
        manual: bool,
    ) -> ApiResult<SyncReport> {
        let guard = self.running(conn);
        let _held = guard.lock().await;
        let now = self.now();
        if !manual && self.0.deadlines.not_before(conn).unwrap_or(0) > now {
            return Ok(SyncReport {
                source: true,
                skipped: true,
                ..Default::default()
            });
        }
        if manual {
            let last = self
                .0
                .m
                .store
                .read(|r| CalendarRepo::new(r).last_synced(conn))?;
            if last.is_some_and(|t| now - t < self.settings().manual_min_ms) {
                return Ok(SyncReport {
                    source: true,
                    skipped: true,
                    ..Default::default()
                });
            }
        }
        let Some((cx, features)) = self.is_source(ws, conn).await? else {
            return Ok(SyncReport::default());
        };
        let src = self
            .source(cx.adapter())
            .expect("is_source checked the adapter");
        let source_label = calendar_source_label(cx.adapter());
        let started = std::time::Instant::now();
        let mut report = SyncReport {
            source: true,
            ..Default::default()
        };
        let pre_sig = self.read_conn_sig(ws, conn)?;
        let pre_epoch = self.recovery_epoch(conn);
        let remotes = match src.calendars(&cx).await {
            Ok(r) => r,
            Err(e) => {
                if self.conn_recovered_since(ws, conn, pre_sig.as_ref(), pre_epoch)? {
                    tracing::info!(
                        connection = conn,
                        adapter = cx.adapter(),
                        "calendar source recovered while discovery call was in flight; discarding stale failure"
                    );
                    report.skipped = true;
                    return Ok(report);
                }
                let msg = source_text(&e);
                tracing::warn!(
                    connection = conn,
                    adapter = cx.adapter(),
                    error_kind = ?e.kind(),
                    scope = e.scope(),
                    error = %msg,
                    "calendar source discovery failed"
                );
                let failed_snaps = self.0.m.store.write(|tx| {
                    let cals = CalendarRepo::new(tx).of_connection(conn)?;
                    let mut snaps = Vec::with_capacity(cals.len());
                    for c in cals {
                        snaps.push(FailedCalSnapshot {
                            id: c.id.clone(),
                            prev_state: c.sync_state.clone(),
                            prev_error: c.sync_error.clone(),
                            written_error: msg.clone(),
                        });
                        CalendarRepo::new(tx).set_failed(&c.id, &msg, now)?;
                        tx.emit(steve_types::AutomationEvent::Calendar {
                            id: c.id.into(),
                            ws: ws.into(),
                        });
                    }
                    Ok::<_, ApiError>(snaps)
                })?;
                if failed_snaps.is_empty() {
                    tracing::warn!(
                        connection = conn,
                        adapter = cx.adapter(),
                        error_kind = ?e.kind(),
                        "calendar source has zero cached calendars and discovery failed: {msg}"
                    );
                }
                #[cfg(test)]
                maybe_run_hook(&BEFORE_FAIL_REPORT_HOOKS, conn).await;
                let reported_auth = matches!(e, SourceError::Auth(_));
                let mode = if reported_auth {
                    PostHealthMode::AuthFailure
                } else {
                    PostHealthMode::NonAuthFailure
                };
                self.record_source_error(conn, &e, now);
                cx.report(health(&e)).await;
                #[cfg(test)]
                maybe_run_hook(&AFTER_FAIL_REPORT_HOOKS, conn).await;
                if self.record_post_health_sig(ws, conn, pre_sig.as_ref(), pre_epoch, mode)? {
                    tracing::info!(
                        connection = conn,
                        adapter = cx.adapter(),
                        "calendar source recovered while recording discovery failure; discarding stale error"
                    );
                    self.restore_failed_calendars(ws, &failed_snaps)?;
                    report.skipped = true;
                    return Ok(report);
                }
                report.reported_auth = reported_auth;
                report.errors.push((String::new(), msg));
                record_calendar_sync(source_label, "error", started.elapsed().as_secs_f64(), 0, 0);
                return Ok(report);
            }
        };
        let calendars = self.upsert_calendars(ws, conn, &remotes)?;
        report.calendars = calendars.len();
        let w = self.window();
        let mut worst: Option<SourceError> = None;
        let mut touched = Vec::new();
        let mut failed_snaps: Vec<FailedCalSnapshot> = Vec::new();
        let mut recovered_mid_loop = false;
        for cal in calendars.iter().filter(|c| c.enabled && !c.gone) {
            let busy = cal.detail == "busy" || cal.role == "free_busy";
            let pulled = if busy && features.has(feature::FREEBUSY) {
                src.freebusy(&cx, &cal.ext_id, w)
                    .await
                    .map(|b| Pulled::Full(b.iter().map(busy_event).collect(), None))
            } else if features.has(feature::CHANGES) {
                // a cursor only brings what changed, so what newly enters the window never comes
                // by it: the whole window is pulled again once it is a day old
                let cursor = cal.sync_cursor.as_deref().filter(|_| {
                    cal.full_at
                        .is_some_and(|t| now - t < self.settings().full_every_ms)
                });
                src.changes(&cx, &cal.ext_id, cursor, w).await.map(|c| {
                    if c.full || cursor.is_none() {
                        Pulled::Full(c.events, c.cursor)
                    } else {
                        Pulled::Delta(c)
                    }
                })
            } else {
                src.list(&cx, &cal.ext_id, w)
                    .await
                    .map(|e| Pulled::Full(e, None))
            };
            match pulled {
                Ok(p) => {
                    let (changed, deleted) = self.apply(cal, busy, p, w)?;
                    report.changed += changed;
                    report.deleted += deleted;
                    touched.push(cal.id.clone());
                }
                Err(e) => {
                    if self.conn_recovered_since(ws, conn, pre_sig.as_ref(), pre_epoch)? {
                        tracing::info!(
                            connection = conn,
                            adapter = cx.adapter(),
                            calendar = %cal.id,
                            "calendar source recovered while event sync was in flight; discarding stale error"
                        );
                        self.restore_failed_calendars(ws, &failed_snaps)?;
                        report.errors.clear();
                        report.skipped = true;
                        recovered_mid_loop = true;
                        break;
                    }
                    let msg = source_text(&e);
                    failed_snaps.push(FailedCalSnapshot {
                        id: cal.id.clone(),
                        prev_state: cal.sync_state.clone(),
                        prev_error: cal.sync_error.clone(),
                        written_error: msg.clone(),
                    });
                    self.0.m.store.write(|tx| {
                        CalendarRepo::new(tx).set_failed(&cal.id, &msg, self.now())?;
                        tx.emit(steve_types::AutomationEvent::Calendar {
                            id: cal.id.clone().into(),
                            ws: ws.into(),
                        });
                        Ok::<_, ApiError>(())
                    })?;
                    report.errors.push((cal.name.clone(), msg));
                    worst = Some(match (worst, e) {
                        (Some(SourceError::Auth(a)), _) | (_, SourceError::Auth(a)) => {
                            SourceError::Auth(a)
                        }
                        (Some(SourceError::MissingPermission { scope, message }), _)
                        | (_, SourceError::MissingPermission { scope, message }) => {
                            SourceError::MissingPermission { scope, message }
                        }
                        (_, e) => e,
                    });
                }
            }
        }
        if let Some(owner) = calendars.first().map(|c| c.owner_user.clone()) {
            self.rematch(ws, &owner)?;
        }
        if recovered_mid_loop {
            return Ok(report);
        }
        if let Some(err) = worst.as_ref() {
            if self.conn_recovered_since(ws, conn, pre_sig.as_ref(), pre_epoch)? {
                tracing::info!(
                    connection = conn,
                    adapter = cx.adapter(),
                    "calendar source recovered while event sync was in flight; discarding stale error"
                );
                self.restore_failed_calendars(ws, &failed_snaps)?;
                report.errors.clear();
                report.skipped = true;
                return Ok(report);
            } else {
                #[cfg(test)]
                maybe_run_hook(&BEFORE_FAIL_REPORT_HOOKS, conn).await;
                let reported_auth = matches!(err, SourceError::Auth(_));
                let mode = if reported_auth {
                    PostHealthMode::AuthFailure
                } else {
                    PostHealthMode::NonAuthFailure
                };
                self.record_source_error(conn, err, self.now());
                cx.report(health(err)).await;
                #[cfg(test)]
                maybe_run_hook(&AFTER_FAIL_REPORT_HOOKS, conn).await;
                if self.record_post_health_sig(ws, conn, pre_sig.as_ref(), pre_epoch, mode)? {
                    tracing::info!(
                        connection = conn,
                        adapter = cx.adapter(),
                        "calendar source recovered while recording event sync failure; discarding stale error"
                    );
                    self.restore_failed_calendars(ws, &failed_snaps)?;
                    report.errors.clear();
                    report.skipped = true;
                    return Ok(report);
                }
                report.reported_auth = reported_auth;
            }
        } else {
            self.clear_source_error(conn);
            cx.report(Health::Ok).await;
            let _ = self.record_post_health_sig(
                ws,
                conn,
                pre_sig.as_ref(),
                pre_epoch,
                PostHealthMode::CleanOk,
            )?;
            if manual {
                lock(&self.0.failures).remove(conn);
                self.0
                    .deadlines
                    .defer(conn.to_string(), self.now() + self.settings().poll_ms);
            }
        }
        if let Err(e) = self.connections().touch_sync(ws, conn) {
            tracing::debug!(connection = conn, "last sync not recorded: {e}");
        }
        let result = if report.errors.is_empty() {
            "ok"
        } else {
            "partial"
        };
        record_calendar_sync(
            source_label,
            result,
            started.elapsed().as_secs_f64(),
            report.changed,
            report.deleted,
        );
        Ok(report)
    }

    /// Writes the calendars a source lists; those it no longer lists are marked gone (their events go).
    fn upsert_calendars(
        &self,
        ws: &str,
        conn: &str,
        remotes: &[RemoteCalendar],
    ) -> ApiResult<Vec<CalRow>> {
        let now = self.now();
        self.0.m.store.write(|tx| {
            let row = Connections::new(tx)
                .source(ws, conn)?
                .ok_or_else(|| ApiError::not_found("连接"))?;
            let owner = row.created_by;
            let me = Parties::new(tx).active_user(ws, &owner)?;
            let account_party = Accounts::new(tx)
                .party(&row.account_id)?
                .map(|p| Parties::new(tx).current(p))
                .transpose()?;
            let have = CalendarRepo::new(tx).of_connection(conn)?;
            let mut seen = HashSet::new();
            for r in remotes.iter().take(crate::profile::MAX_CALENDARS) {
                let ext = r.id.trim();
                if ext.is_empty() || ext.len() > 1024 || !seen.insert(ext.to_string()) {
                    continue;
                }
                let pick = |v: Option<&str>, ok: &[&str], def: &str| {
                    v.filter(|v| ok.contains(v)).unwrap_or(def).to_string()
                };
                let role = pick(
                    r.role.as_deref(),
                    &["free_busy", "reader", "writer", "owner"],
                    "reader",
                );
                let party = match &r.owner {
                    Some(o) if o.me => account_party.clone().or(me.clone()),
                    Some(o) => o
                        .email
                        .as_deref()
                        .map(|e| party_of_email(tx, ws, e))
                        .transpose()?
                        .flatten(),
                    None if r.kind.as_deref() == Some("subscribed") => None,
                    None => account_party.clone().or(me.clone()),
                };
                let scope = CalendarScope::classify(party.as_deref(), me.as_deref(), &role);
                let default_kind = match scope {
                    CalendarScope::Mine => "primary",
                    CalendarScope::Subscribed => "subscribed",
                    CalendarScope::Person | CalendarScope::Unassigned => "shared",
                };
                let mut cal = CalRow {
                    id: format!("cal_{}", hash(&[conn, ext])),
                    workspace_id: ws.into(),
                    connection_id: conn.into(),
                    owner_user: owner.clone(),
                    ext_id: ext.into(),
                    name: cut(Some(&r.name), 200)
                        .unwrap_or_else(|| ext.chars().take(200).collect()),
                    color: r.color.as_deref().and_then(normalize_hex_color),
                    color_set: false,
                    kind: pick(
                        r.kind.as_deref(),
                        &["primary", "shared", "team", "subscribed"],
                        default_kind,
                    ),
                    share: pick(
                        r.share.as_deref(),
                        &["private", "busy", "details"],
                        "private",
                    ),
                    detail: scope.default_detail(&role).as_str().into(),
                    role,
                    party_id: party,
                    party_set: false,
                    enabled: true,
                    tz: Some(tz_of(tx, ws, &owner, r.tz.as_deref())?.name().to_string()),
                    sync_cursor: None,
                    synced_at: None,
                    full_at: None,
                    sync_state: "new".into(),
                    sync_error: None,
                    gone: false,
                };
                let differs = match have.iter().find(|h| h.id == cal.id) {
                    None => {
                        CalendarRepo::new(tx).insert_calendar(&cal, now)?;
                        true
                    }
                    Some(h) => {
                        // Preserve explicit user overrides: ownership binding, detail level, custom color.
                        if h.party_set {
                            cal.party_id = h.party_id.clone();
                        }
                        let effective_scope = CalendarScope::classify(
                            cal.party_id.as_deref(),
                            me.as_deref(),
                            &cal.role,
                        );
                        let role_became_readable = h.role == "free_busy" && cal.role != "free_busy";
                        cal.detail = if cal.role == "free_busy" {
                            CalendarDetail::Busy.as_str().into()
                        } else if role_became_readable && !h.party_set {
                            effective_scope.default_detail(&cal.role).as_str().into()
                        } else {
                            h.detail.clone()
                        };
                        if h.color_set {
                            cal.color = h.color.clone();
                        }
                        cal.color_set = h.color_set;
                        if cal.detail == "busy" && h.detail != "busy" {
                            CalendarRepo::new(tx).strip_details(&cal.id, now)?;
                        }
                        let detail_widened = cal.detail == "full" && h.detail != "full";
                        let differs = (
                            &h.name,
                            &h.color,
                            &h.kind,
                            &h.role,
                            &h.share,
                            &h.tz,
                            &h.party_id,
                            &h.detail,
                            h.gone,
                        ) != (
                            &cal.name,
                            &cal.color,
                            &cal.kind,
                            &cal.role,
                            &cal.share,
                            &cal.tz,
                            &cal.party_id,
                            &cal.detail,
                            false,
                        );
                        if differs {
                            CalendarRepo::new(tx).refresh_calendar(
                                &cal,
                                h.tz != cal.tz || detail_widened,
                                now,
                            )?;
                        }
                        differs
                    }
                };
                // pages hear of a calendar only when something about it changed
                if differs {
                    tx.emit(steve_types::AutomationEvent::Calendar {
                        id: cal.id.clone().into(),
                        ws: ws.into(),
                    });
                }
            }
            for h in have.iter().filter(|h| !h.gone && !seen.contains(&h.ext_id)) {
                CalendarRepo::new(tx).set_gone(&h.id, now)?;
                tx.emit(steve_types::AutomationEvent::Calendar {
                    id: h.id.clone().into(),
                    ws: ws.into(),
                });
            }
            Ok(CalendarRepo::new(tx).of_connection(conn)?)
        })
    }

    /// Writes what a calendar's pull brought: (changed, deleted).
    fn apply(&self, cal: &CalRow, busy: bool, p: Pulled, w: Window) -> ApiResult<(usize, usize)> {
        let now = self.now();
        let ws = cal.workspace_id.clone();
        self.0.m.store.write(|tx| {
            let me = Parties::new(tx).active_user(&ws, &cal.owner_user)?;
            let mut people = People {
                c: tx,
                ws: &ws,
                me: me.as_deref(),
                cache: HashMap::new(),
            };
            let (mut changed, mut deleted) = (0, 0);
            let (events, gone, cursor, full) = match p {
                Pulled::Full(e, cursor) => (e, Vec::new(), cursor, true),
                Pulled::Delta(c) => (c.events, c.deleted, c.cursor, false),
            };
            let mut kept = HashSet::new();
            for e in events.iter().take(crate::profile::MAX_EVENTS) {
                let (row, atts) = match normalize(cal, e, busy, &mut people) {
                    Ok(x) => x,
                    Err(NormalizeError::Invalid(why)) => {
                        tracing::debug!(calendar = %cal.id, "event skipped: {why}");
                        continue;
                    }
                    Err(NormalizeError::Store(error)) => return Err(error.into()),
                };
                kept.insert(row.id.clone());
                if matches!(
                    CalendarRepo::new(people.c).write_event(&row, &atts, now)?,
                    Written::New | Written::Changed
                ) {
                    changed += 1;
                }
            }
            if full {
                for old in CalendarRepo::new(tx).events_of(&cal.id)? {
                    if !kept.contains(&old.id)
                        && old.start_ms < w.to_ms
                        && old.end_ms > w.from_ms
                        && CalendarRepo::new(tx).delete_event(&old.id, now)?
                    {
                        deleted += 1;
                    }
                }
            } else {
                for ext in &gone {
                    deleted +=
                        CalendarRepo::new(tx).delete_occurrences(&cal.id, ext, now)? as usize;
                }
            }
            CalendarRepo::new(tx).prune(&cal.id, w.from_ms)?;
            CalendarRepo::new(tx).set_synced(&cal.id, cursor.as_deref(), full, now)?;
            // a sync that found nothing new is not news, unless the calendar was failing or never synced
            if changed + deleted > 0 || cal.sync_state != "ok" {
                tx.emit(steve_types::AutomationEvent::Calendar {
                    id: cal.id.clone().into(),
                    ws: ws.clone().into(),
                });
            }
            Ok((changed, deleted))
        })
    }

    /// Recomputes which occurrences of `owner`'s calendars are one meeting ([`merge`]).
    /// Own managed (`Mine`) and subscribed (`Subscribed`) calendars share the viewer's agenda
    /// deduplication bucket so the same meeting shown across them appears once (always preferring
    /// `Mine` as primary to preserve personal RSVP, busy status, and conflicts), while other
    /// people's calendars stay partitioned by their own `party_id`.
    pub(crate) fn rematch(&self, ws: &str, owner: &str) -> ApiResult<()> {
        let now = self.now();
        self.0.m.store.write(|tx| {
            let me = Parties::new(tx).active_user(ws, owner)?;
            let viewer_bucket = me.clone().unwrap_or_else(|| "viewer:agenda".into());
            let cals = CalendarRepo::new(tx).of_user(ws, owner)?;
            let mut items = Vec::new();
            for c in cals.iter().filter(|c| !c.gone) {
                let scope = CalendarScope::classify(c.party_id.as_deref(), me.as_deref(), &c.role);
                let (party_bucket, is_mine) = match scope {
                    CalendarScope::Mine => (viewer_bucket.clone(), true),
                    CalendarScope::Subscribed => (viewer_bucket.clone(), false),
                    CalendarScope::Person => (
                        c.party_id
                            .clone()
                            .unwrap_or_else(|| format!("cal:{}", c.id)),
                        false,
                    ),
                    CalendarScope::Unassigned => (format!("cal:{}", c.id), false),
                };
                for e in CalendarRepo::new(tx).events_of(&c.id)? {
                    items.push(merge::Item {
                        party: party_bucket.clone(),
                        calendar: c.id.clone(),
                        ical_uid: e.ical_uid.clone(),
                        original_start: e.original_start.clone(),
                        organizer: e.organizer_party.clone().or(e.organizer_email.clone()),
                        start_ms: e.start_ms,
                        title: e.title.clone(),
                        is_mine,
                        can_modify: e.can_modify,
                        has_link: e.meeting_url.is_some(),
                        busy_only: e.busy_only,
                        meeting: e.meeting_id.clone(),
                        id: e.id,
                    });
                }
            }
            let mut repo = CalendarRepo::new(tx);
            let not_same = repo.different_occurrences(ws, owner)?.into_iter().collect();
            let ms = merge::meetings(&items, &not_same);
            let ids: Vec<&str> = ms.iter().map(|m| m.id.as_str()).collect();
            repo.prune_meetings(ws, owner, &ids)?;
            for m in &ms {
                repo.put_meeting(
                    ws,
                    owner,
                    Meeting {
                        id: &m.id,
                        primary: &m.primary,
                        key: &m.key,
                    },
                    now,
                )?;
                for e in &m.events {
                    repo.set_meeting(e, &m.id)?;
                }
            }
            Ok::<_, ApiError>(())
        })
    }

    /// The background job: every connection of a source adapter, each when it is due; failures
    /// wait longer each time, up to [`crate::Settings::backoff_max_ms`].
    pub async fn run(self) {
        self.task().await;
    }

    /// The background job as a supervised [`steve_runtime::Task`] driven by [`steve_runtime::due::due_loop`].
    pub fn task(self) -> steve_runtime::Task {
        let clock = self.0.m.clock.clone();
        let wake = self.0.m.store.commit_wake(&["connections"]);
        let source = Arc::new(CalendarDueSource(self));
        let backoff = steve_runtime::policy::Backoff {
            base: std::time::Duration::from_secs(5),
            max: std::time::Duration::from_secs(60),
            factor: 2,
            jitter: steve_runtime::policy::Jitter::Equal,
            attempts: None,
            reset_after: None,
        };
        steve_runtime::spawn(
            "calendar.sync",
            steve_runtime::due::due_loop(source, clock, wake, backoff),
        )
    }

    /// One round of [`Calendar::run`]: syncs the connections that are due.
    pub async fn tick(&self) {
        let now = self.now();
        if let Err(e) = self.run_due_connections(now).await {
            tracing::warn!("calendar sync: {e}");
        }
    }

    /// Current in-memory backoff/poll fence for `conn` (for deterministic tests).
    #[doc(hidden)]
    pub fn sync_deadline(&self, conn: &str) -> Option<i64> {
        self.0.deadlines.not_before(conn)
    }

    fn live_calendar_sources(&self) -> Result<Vec<ConnectionSource>, steve_runtime::due::DueError> {
        let rows = self
            .0
            .m
            .store
            .read(|r| Connections::new(r).live_sources())
            .map_err(|e| steve_runtime::due::DueError(format!("connections not read: {e}")))?;
        Ok(rows
            .into_iter()
            .filter(|r| self.0.sources.contains_key(&r.adapter))
            .collect())
    }

    fn read_conn_sig(&self, ws: &str, conn: &str) -> ApiResult<Option<ConnSig>> {
        let row = self
            .0
            .m
            .store
            .read(|r| Connections::new(r).source(ws, conn))?;
        Ok(row.map(|r| ConnSig::from_source(&r)))
    }

    fn recovery_epoch(&self, conn: &str) -> u64 {
        lock(&self.0.recovery_epoch).get(conn).copied().unwrap_or(0)
    }

    fn clear_backoff(&self, conn: &str, reason: WakeResetReason) {
        lock(&self.0.failures).remove(conn);
        self.0.deadlines.remove(conn);
        let mut epochs = lock(&self.0.recovery_epoch);
        let entry = epochs.entry(conn.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        record_wake_reset(reason);
    }

    fn reconcile_live_connections(&self, live: &[ConnectionSource]) {
        self.prune_last_errors();
        self.0
            .deadlines
            .retain_live(live.iter().map(|r| r.id.as_str()));
        let live_ids: HashSet<&str> = live.iter().map(|r| r.id.as_str()).collect();
        lock(&self.0.failures).retain(|id, _| live_ids.contains(id.as_str()));
        lock(&self.0.observed).retain(|id, _| live_ids.contains(id.as_str()));
        lock(&self.0.recovery_epoch).retain(|id, _| live_ids.contains(id.as_str()));

        for row in live {
            let next = ConnSig::from_source(row);
            let reason = {
                let mut obs = lock(&self.0.observed);
                match obs.get(&row.id) {
                    Some(prev) => {
                        let reason = reset_reason(prev, &next);
                        obs.insert(row.id.clone(), next);
                        reason
                    }
                    None => {
                        obs.insert(row.id.clone(), next);
                        None
                    }
                }
            };
            if let Some(reason) = reason {
                self.clear_backoff(&row.id, reason);
            }
        }
    }

    fn conn_recovered_since(
        &self,
        ws: &str,
        conn: &str,
        pre_sig: Option<&ConnSig>,
        pre_epoch: u64,
    ) -> ApiResult<bool> {
        if self.recovery_epoch(conn) != pre_epoch {
            return Ok(true);
        }
        let Some(pre) = pre_sig else {
            return Ok(false);
        };
        let Some(cur) = self.read_conn_sig(ws, conn)? else {
            return Ok(false);
        };
        Ok(reset_reason(pre, &cur).is_some())
    }

    /// Updates `observed[conn]` after reporting health.
    ///
    /// When `mode` is a failure and the connection recovered concurrently (`recovery_epoch`
    /// advanced, `reset_reason(pre, &post).is_some()`, or `AuthFailure` sees `post.status == "ok"`
    /// after an `ok -> reauth -> ok` edge), clears `last_errors` for `conn` and returns `Ok(true)`.
    fn record_post_health_sig(
        &self,
        ws: &str,
        conn: &str,
        pre_sig: Option<&ConnSig>,
        pre_epoch: u64,
        mode: PostHealthMode,
    ) -> ApiResult<bool> {
        let Some(pre) = pre_sig else {
            return Ok(false);
        };
        let is_failure = !matches!(mode, PostHealthMode::CleanOk);
        if self.recovery_epoch(conn) != pre_epoch {
            if is_failure {
                self.clear_source_error(conn);
                return Ok(true);
            }
            return Ok(false);
        }
        let Some(post) = self.read_conn_sig(ws, conn)? else {
            return Ok(false);
        };
        if is_failure && reset_reason(pre, &post).is_some() {
            self.clear_source_error(conn);
            return Ok(true);
        }
        if mode == PostHealthMode::AuthFailure && post.status == "ok" {
            // `Health::Auth` should have left status="reauth"; seeing "ok" here means a
            // concurrent recovery flipped `ok -> reauth -> ok` before `observed` saw `reauth`.
            self.clear_source_error(conn);
            self.clear_backoff(conn, WakeResetReason::Recovery);
            return Ok(true);
        }
        if pre.revision == post.revision && pre.cal_read == post.cal_read {
            if matches!(post.status.as_str(), "ok" | "error") {
                lock(&self.0.observed).insert(conn.to_string(), post);
            } else {
                lock(&self.0.observed).remove(conn);
            }
        }
        Ok(false)
    }

    fn restore_failed_calendars(&self, ws: &str, snapshots: &[FailedCalSnapshot]) -> ApiResult<()> {
        if snapshots.is_empty() {
            return Ok(());
        }
        let now = self.now();
        self.0.m.store.write(|tx| {
            for s in snapshots {
                if CalendarRepo::new(tx).restore_sync_state(
                    &s.id,
                    &s.written_error,
                    &s.prev_state,
                    s.prev_error.as_deref(),
                    now,
                )? {
                    tx.emit(steve_types::AutomationEvent::Calendar {
                        id: s.id.clone().into(),
                        ws: ws.into(),
                    });
                }
            }
            Ok::<_, ApiError>(())
        })
    }

    fn prune_last_errors(&self) {
        let keys: Vec<String> = {
            let map = lock(&self.0.last_errors);
            if map.is_empty() {
                return;
            }
            map.keys().cloned().collect()
        };
        let stale: HashSet<String> = match self.0.m.store.read(|r| {
            let mut dead = HashSet::new();
            for id in &keys {
                if steve_store::Connections(r)
                    .get(id)?
                    .is_none_or(|row| row.status == "revoked")
                {
                    dead.insert(id.clone());
                }
            }
            Ok::<_, steve_store::StoreError>(dead)
        }) {
            Ok(dead) => dead,
            Err(e) => {
                tracing::debug!("failed to prune stale calendar source errors: {e}");
                return;
            }
        };
        if !stale.is_empty() {
            lock(&self.0.last_errors).retain(|id, _| !stale.contains(id));
        }
    }

    fn record_source_error(&self, conn: &str, err: &SourceError, at_ms: i64) {
        let mut map = lock(&self.0.last_errors);
        insert_bounded_error(
            &mut map,
            conn.to_string(),
            SourceSyncError {
                kind: err.kind(),
                message: source_text(err),
                scope: err.scope().map(str::to_string),
                at_ms,
            },
            MAX_LAST_ERRORS,
        );
    }

    fn clear_source_error(&self, conn: &str) {
        lock(&self.0.last_errors).remove(conn);
    }

    fn next_due_connection(&self) -> Result<Option<i64>, steve_runtime::due::DueError> {
        let live = self.live_calendar_sources()?;
        self.reconcile_live_connections(&live);
        let earliest = live
            .iter()
            .map(|r| self.0.deadlines.not_before(&r.id).unwrap_or(0))
            .min();
        Ok(earliest)
    }

    async fn run_due_connections(&self, now: i64) -> Result<(), steve_runtime::due::DueError> {
        let live = self.live_calendar_sources()?;
        self.reconcile_live_connections(&live);
        let mut due: Vec<_> = live
            .into_iter()
            .filter_map(|r| {
                let at = self.0.deadlines.not_before(&r.id).unwrap_or(0);
                (at <= now).then_some((at, r))
            })
            .collect();
        due.sort_by_key(|(at, _)| *at);
        for (_, r) in due {
            if self.0.deadlines.not_before(&r.id).unwrap_or(0) > self.now() {
                continue;
            }
            let start_epoch = self.recovery_epoch(&r.id);
            let s = self.settings();
            let res = self.sync_connection(&r.workspace_id, &r.id, false).await;
            #[cfg(test)]
            maybe_run_hook(&AFTER_SYNC_CONNECTION_HOOKS, &r.id).await;
            if matches!(&res, Ok(rep) if rep.skipped) {
                let post_live = self.live_calendar_sources()?;
                self.reconcile_live_connections(&post_live);
                continue;
            }
            let ok = matches!(&res, Ok(rep) if rep.errors.is_empty());
            let reported_auth = matches!(&res, Ok(rep) if rep.reported_auth);
            if !ok {
                let post_live = self.live_calendar_sources()?;
                self.reconcile_live_connections(&post_live);
                let Some(live_row) = post_live.iter().find(|row| row.id == r.id) else {
                    // Connection is no longer live (e.g. `reauth`, `paused`, `revoked`): never
                    // record a stale failure count or deferred deadline.
                    continue;
                };
                if self.recovery_epoch(&r.id) != start_epoch {
                    tracing::info!(
                        connection = %r.id,
                        "skipping calendar sync backoff deferral after connection recovery"
                    );
                    continue;
                }
                if reported_auth {
                    // Auth failure should have moved the connection to `reauth` (non-live); seeing
                    // it live here means it recovered between `record_post_health_sig` and `post_live`.
                    let reason = if live_row.revision != r.revision {
                        WakeResetReason::Reauth
                    } else {
                        WakeResetReason::Recovery
                    };
                    self.clear_source_error(&r.id);
                    self.clear_backoff(&r.id, reason);
                    tracing::info!(
                        connection = %r.id,
                        "skipping calendar sync backoff deferral after auth recovery"
                    );
                    continue;
                }
            } else if !self
                .read_conn_sig(&r.workspace_id, &r.id)
                .map_err(|e| {
                    steve_runtime::due::DueError(format!("connection signature not read: {e}"))
                })?
                .is_some_and(|sig| matches!(sig.status.as_str(), "ok" | "error"))
            {
                let post_live = self.live_calendar_sources()?;
                self.reconcile_live_connections(&post_live);
                continue;
            }
            let fails = {
                let mut map = lock(&self.0.failures);
                if ok {
                    map.remove(&r.id);
                    0
                } else {
                    let next = map.get(&r.id).copied().unwrap_or(0).saturating_add(1);
                    map.insert(r.id.clone(), next);
                    next
                }
            };
            let wait = if ok {
                s.poll_ms
            } else {
                (s.poll_ms.saturating_mul(1i64 << fails.min(16))).min(s.backoff_max_ms)
            };
            if let Err(e) = &res {
                tracing::warn!(connection = %r.id, "calendar sync failed: {e}");
            }
            self.0.deadlines.defer(r.id.clone(), self.now() + wait);
        }
        Ok(())
    }
}

struct CalendarDueSource(Calendar);

impl steve_runtime::due::DueSource for CalendarDueSource {
    fn name(&self) -> &'static str {
        "calendar.sync"
    }

    async fn next_due(&self) -> Result<Option<i64>, steve_runtime::due::DueError> {
        self.0.next_due_connection()
    }

    async fn run_due(&self, now: i64) -> Result<(), steve_runtime::due::DueError> {
        self.0.run_due_connections(now).await
    }
}

fn health(e: &SourceError) -> Health {
    match e {
        SourceError::Auth(m) => Health::Auth(m.clone()),
        e => Health::Failed(source_text(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use steve_modules::Clock;

    #[test]
    fn event_time_normalization_preserves_existing_boundaries() {
        let zone = Zone::parse("UTC").unwrap();
        let timed = |end| Ok((false, 20, end, None, None));
        let all_day = Ok((
            true,
            86_400_000,
            172_800_000,
            Some("1970-01-02"),
            Some("1970-01-03"),
        ));
        let cases = [
            ("timed", When::at(20), When::at(30), timed(30)),
            ("missing end", When::at(20), When::default(), timed(20)),
            ("earlier end", When::at(20), When::at(10), timed(20)),
            (
                "date end ignored for timed",
                When::at(20),
                When::day("1970-01-03"),
                timed(20),
            ),
            (
                "timestamp wins",
                When {
                    ms: Some(20),
                    date: Some("bad".into()),
                    tz: None,
                },
                When::at(30),
                timed(30),
            ),
            (
                "all day",
                When::day("1970-01-02"),
                When::day("1970-01-03"),
                all_day,
            ),
            (
                "missing date end",
                When::day("1970-01-02"),
                When::default(),
                all_day,
            ),
            (
                "bad date end",
                When::day("1970-01-02"),
                When::day("bad"),
                all_day,
            ),
            (
                "equal date end",
                When::day("1970-01-02"),
                When::day("1970-01-02"),
                all_day,
            ),
            (
                "earlier date end",
                When::day("1970-01-02"),
                When::day("1970-01-01"),
                all_day,
            ),
            (
                "timestamp end ignored for date",
                When::day("1970-01-02"),
                When::at(30),
                all_day,
            ),
            (
                "bad start",
                When::day("bad"),
                When::default(),
                Err("bad start date"),
            ),
            (
                "missing start",
                When::default(),
                When::at(30),
                Err("event without a start"),
            ),
        ];
        for (name, start, end, expected) in cases {
            let event = RemoteEvent {
                id: "event".into(),
                start,
                end,
                ..Default::default()
            };
            let actual = event_times(&event, &zone);
            match expected {
                Ok(expected) => {
                    let row = actual.unwrap_or_else(|e| panic!("{name}: {e}"));
                    assert_eq!(
                        (
                            row.all_day,
                            row.start_ms,
                            row.end_ms,
                            row.start_date.as_deref(),
                            row.end_date.as_deref()
                        ),
                        expected,
                        "{name}"
                    );
                }
                Err(expected) => assert_eq!(actual.err().as_deref(), Some(expected), "{name}"),
            }
        }
    }

    #[test]
    fn whole_day_timed_spans_normalize_to_all_day_and_keep_regular_timed_events() {
        let shanghai = Zone::parse("Asia/Shanghai").unwrap();
        let ny = Zone::parse("America/New_York").unwrap();
        let ms = |s: &str| {
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .timestamp_millis()
        };
        let run = |zone: &Zone, start: When, end: When| {
            let ev = RemoteEvent {
                id: "ev".into(),
                start,
                end,
                ..Default::default()
            };
            event_times(&ev, zone).unwrap()
        };

        // Single-day 00:00 -> 24:00 in Asia/Shanghai
        let r = run(
            &shanghai,
            When::at(ms("2026-12-04T00:00:00+08:00")),
            When::at(ms("2026-12-05T00:00:00+08:00")),
        );
        assert!(r.all_day);
        assert_eq!(r.start_date.as_deref(), Some("2026-12-04"));
        assert_eq!(r.end_date.as_deref(), Some("2026-12-05"));
        assert_eq!(r.start_ms, ms("2026-12-04T00:00:00+08:00"));
        assert_eq!(r.end_ms, ms("2026-12-05T00:00:00+08:00"));

        // Multi-day 00:00 -> 24:00
        let r = run(
            &shanghai,
            When::at(ms("2026-11-30T00:00:00+08:00")),
            When::at(ms("2026-12-02T00:00:00+08:00")),
        );
        assert!(r.all_day);
        assert_eq!(r.start_date.as_deref(), Some("2026-11-30"));
        assert_eq!(r.end_date.as_deref(), Some("2026-12-02"));

        // Single-day and multi-day 00:00 -> 23:59[:59]
        for (end_iso, want_end_date, want_end_iso) in [
            (
                "2026-12-04T23:59:00+08:00",
                "2026-12-05",
                "2026-12-05T00:00:00+08:00",
            ),
            (
                "2026-12-04T23:59:59+08:00",
                "2026-12-05",
                "2026-12-05T00:00:00+08:00",
            ),
            (
                "2026-12-06T23:59:59+08:00",
                "2026-12-07",
                "2026-12-07T00:00:00+08:00",
            ),
        ] {
            let r = run(
                &shanghai,
                When::at(ms("2026-12-04T00:00:00+08:00")),
                When::at(ms(end_iso)),
            );
            assert!(r.all_day, "{end_iso}");
            assert_eq!(r.start_date.as_deref(), Some("2026-12-04"), "{end_iso}");
            assert_eq!(r.end_date.as_deref(), Some(want_end_date), "{end_iso}");
            assert_eq!(r.end_ms, ms(want_end_iso), "{end_iso}");
        }

        // Provider stamps UTC as transport tz on local midnight timestamps
        let r = run(
            &shanghai,
            When {
                ms: Some(ms("2026-12-03T16:00:00Z")),
                date: None,
                tz: Some("UTC".into()),
            },
            When {
                ms: Some(ms("2026-12-04T16:00:00Z")),
                date: None,
                tz: Some("UTC".into()),
            },
        );
        assert!(r.all_day);
        assert_eq!(r.start_date.as_deref(), Some("2026-12-04"));
        assert_eq!(r.end_date.as_deref(), Some("2026-12-05"));

        // DST 23-hour spring-forward and 25-hour fall-back days in America/New_York
        let spring = run(
            &ny,
            When::at(ms("2026-03-08T00:00:00-05:00")),
            When::at(ms("2026-03-09T00:00:00-04:00")),
        );
        assert!(spring.all_day);
        assert_eq!(spring.start_date.as_deref(), Some("2026-03-08"));
        assert_eq!(spring.end_date.as_deref(), Some("2026-03-09"));
        assert_eq!(spring.end_ms - spring.start_ms, 23 * 3_600_000);

        let fall = run(
            &ny,
            When::at(ms("2026-11-01T00:00:00-04:00")),
            When::at(ms("2026-11-02T00:00:00-05:00")),
        );
        assert!(fall.all_day);
        assert_eq!(fall.start_date.as_deref(), Some("2026-11-01"));
        assert_eq!(fall.end_date.as_deref(), Some("2026-11-02"));
        assert_eq!(fall.end_ms - fall.start_ms, 25 * 3_600_000);

        // Both date and ms on start when end carries only date -> date-only all-day
        let dual = run(
            &shanghai,
            When {
                ms: Some(ms("2026-12-04T00:00:00+08:00")),
                date: Some("2026-12-04".into()),
                tz: None,
            },
            When::day("2026-12-06"),
        );
        assert!(dual.all_day);
        assert_eq!(dual.start_date.as_deref(), Some("2026-12-04"));
        assert_eq!(dual.end_date.as_deref(), Some("2026-12-06"));

        // Non-whole-day timed spans MUST stay timed (all_day = false)
        for (label, s, e) in [
            (
                "zero duration at midnight",
                "2026-12-04T00:00:00+08:00",
                "2026-12-04T00:00:00+08:00",
            ),
            (
                "midnight maintenance 1h",
                "2026-12-04T00:00:00+08:00",
                "2026-12-04T01:00:00+08:00",
            ),
            (
                "ends at 23:00",
                "2026-12-04T00:00:00+08:00",
                "2026-12-04T23:00:00+08:00",
            ),
            (
                "starts at 00:01",
                "2026-12-04T00:01:00+08:00",
                "2026-12-04T23:59:00+08:00",
            ),
            (
                "normal workday",
                "2026-12-04T09:00:00+08:00",
                "2026-12-04T18:00:00+08:00",
            ),
            (
                "overnight shift 4h",
                "2026-12-04T22:00:00+08:00",
                "2026-12-05T02:00:00+08:00",
            ),
            (
                "36h timed window",
                "2026-12-04T00:00:00+08:00",
                "2026-12-05T12:00:00+08:00",
            ),
            (
                "08:00-08:00 local (UTC midnight)",
                "2026-12-04T08:00:00+08:00",
                "2026-12-05T08:00:00+08:00",
            ),
        ] {
            let r = run(&shanghai, When::at(ms(s)), When::at(ms(e)));
            assert!(!r.all_day, "{label} should remain timed");
            assert!(r.start_date.is_none() && r.end_date.is_none(), "{label}");
        }
    }

    #[test]
    fn finds_meeting_links_in_text() {
        assert_eq!(
            meeting_link("Join: https://acme.zoom.us/j/123?pwd=x (passcode 1)").as_deref(),
            Some("https://acme.zoom.us/j/123?pwd=x")
        );
        assert_eq!(
            meeting_link("<https://meet.google.com/abc-defg-hij>").as_deref(),
            Some("https://meet.google.com/abc-defg-hij")
        );
        assert!(meeting_link("http://zoom.us/j/1").is_none(), "https only");
        assert!(meeting_link("https://example.com/zoom.us").is_none());
    }

    #[derive(Default)]
    struct RaceState {
        calendars: Mutex<Vec<RemoteCalendar>>,
        events: Mutex<Vec<RemoteEvent>>,
        cal_fail: Mutex<Option<SourceError>>,
        chg_fail: Mutex<Option<SourceError>>,
    }

    struct RaceSource(Arc<RaceState>);

    #[async_trait::async_trait]
    impl steve_modules::accounts::connections::ConnectionProvider for RaceSource {
        fn id(&self) -> &str {
            "cal_race"
        }
        fn system(&self) -> &str {
            "cal_race"
        }
        fn name(&self) -> &str {
            "RaceSource"
        }
        fn caps(&self) -> &[&'static str] {
            &["cal.read"]
        }
        fn auth(&self) -> steve_modules::accounts::connections::AuthKind {
            steve_modules::accounts::connections::AuthKind::Credential
        }
        fn fields(&self) -> &[steve_modules::accounts::connections::FieldDef] {
            &[]
        }
        async fn verify(
            &self,
            cx: &ConnCx,
        ) -> Result<
            steve_modules::accounts::connections::AccountInfo,
            steve_modules::accounts::connections::ProviderError,
        > {
            Ok(steve_modules::accounts::connections::AccountInfo::new(
                format!("r:{}", cx.id()),
                "RaceSource",
            ))
        }
    }

    #[async_trait::async_trait]
    impl crate::profile::CalendarSource for RaceSource {
        fn adapter(&self) -> &str {
            "cal_race"
        }
        fn cached_features(&self, _: &ConnCx) -> Option<crate::Features> {
            Some(crate::Features::of(&["changes"]))
        }
        async fn features(&self, cx: &ConnCx) -> Result<Option<crate::Features>, SourceError> {
            Ok(self.cached_features(cx))
        }
        async fn calendars(&self, _: &ConnCx) -> Result<Vec<RemoteCalendar>, SourceError> {
            if let Some(e) = self.0.cal_fail.lock().unwrap().clone() {
                return Err(e);
            }
            Ok(self.0.calendars.lock().unwrap().clone())
        }
        async fn changes(
            &self,
            _: &ConnCx,
            _: &str,
            _: Option<&str>,
            _: Window,
        ) -> Result<Changes, SourceError> {
            if let Some(e) = self.0.chg_fail.lock().unwrap().clone() {
                return Err(e);
            }
            let events = self.0.events.lock().unwrap().clone();
            Ok(Changes {
                events,
                cursor: Some("c1".into()),
                full: true,
                deleted: Vec::new(),
            })
        }
        async fn list(
            &self,
            _: &ConnCx,
            _: &str,
            _: Window,
        ) -> Result<Vec<RemoteEvent>, SourceError> {
            Err(SourceError::Unsupported)
        }
        async fn get(
            &self,
            _: &ConnCx,
            _: &str,
            _: &str,
        ) -> Result<Option<RemoteEvent>, SourceError> {
            Ok(None)
        }
    }

    async fn race_harness(
        t0: i64,
    ) -> (
        steve_modules::testkit::TestEnv,
        tempfile::TempDir,
        steve_modules::accounts::connections::Connections,
        Calendar,
        Arc<RaceState>,
        String,
    ) {
        use steve_modules::accounts::connections::{Connections, ConnectionsConfig};
        use steve_modules::testkit::{ME, TestEnv, WS, caller};
        use steve_modules::vault::{Vault, keystore::FileKeyStore};

        let env = TestEnv::new(steve_modules::accounts::connections::register);
        env.clock.set(t0);
        env.store()
            .write(|w| {
                steve_store::Systems(w).upsert_declared("cal_race", "RaceSource", "calendar", t0)
            })
            .unwrap();
        let keys = tempfile::tempdir().unwrap();
        let vault = Vault::new(
            env.store().clone(),
            Arc::new(FileKeyStore::open(keys.path()).unwrap()),
        );
        vault.init(WS, ME).unwrap();
        let state = Arc::new(RaceState::default());
        *state.calendars.lock().unwrap() = vec![RemoteCalendar {
            id: "primary".into(),
            name: "Primary".into(),
            role: Some("owner".into()),
            ..Default::default()
        }];
        let src = Arc::new(RaceSource(state.clone()));
        let conns = Connections::builder(
            env.modules.clone(),
            vault,
            ConnectionsConfig::new(vec!["http://127.0.0.1:8441".into()], true, |_| None),
        )
        .provider(src.clone())
        .build();
        let cal = Calendar::builder(env.modules.clone(), conns.clone())
            .source(src)
            .build();
        let conn = conns
            .create(
                &caller(WS, ME),
                "cal_race",
                &Default::default(),
                serde_json::Value::Object(Default::default()),
            )
            .await
            .unwrap()
            .id;
        (env, keys, conns, cal, state, conn)
    }

    struct HookGuard {
        conn: String,
        hooks: &'static std::sync::LazyLock<std::sync::Mutex<HashMap<String, TestAsyncHook>>>,
    }
    impl Drop for HookGuard {
        fn drop(&mut self) {
            lock(self.hooks).remove(&self.conn);
        }
    }

    fn set_sync_hook<Fut>(
        hooks: &'static std::sync::LazyLock<std::sync::Mutex<HashMap<String, TestAsyncHook>>>,
        conn: &str,
        f: impl FnOnce() -> Fut + Send + 'static,
    ) -> HookGuard
    where
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        lock(hooks).insert(conn.to_string(), Box::new(move || Box::pin(f())));
        HookGuard {
            conn: conn.to_string(),
            hooks,
        }
    }

    fn set_before_fail_hook<Fut>(conn: &str, f: impl FnOnce() -> Fut + Send + 'static) -> HookGuard
    where
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        set_sync_hook(&BEFORE_FAIL_REPORT_HOOKS, conn, f)
    }

    fn set_after_fail_report_hook<Fut>(
        conn: &str,
        f: impl FnOnce() -> Fut + Send + 'static,
    ) -> HookGuard
    where
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        set_sync_hook(&AFTER_FAIL_REPORT_HOOKS, conn, f)
    }

    fn set_after_sync_connection_hook<Fut>(
        conn: &str,
        f: impl FnOnce() -> Fut + Send + 'static,
    ) -> HookGuard
    where
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        set_sync_hook(&AFTER_SYNC_CONNECTION_HOOKS, conn, f)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn discovery_failure_does_not_swallow_concurrent_health_ok_recovery() {
        use steve_modules::testkit::WS;

        let t0 = 1_763_431_200_000_i64;
        let (env, _keys, conns, cal, state, conn) = race_harness(t0).await;

        // Initial clean sync seeds cached calendar with sync_state="ok".
        cal.tick().await;
        assert_eq!(
            env.store()
                .read(|r| CalendarRepo::new(r).of_connection(&conn))
                .unwrap()[0]
                .sync_state,
            "ok"
        );

        // 3 discovery failures transition connection to status="error" with 40m backoff.
        *state.cal_fail.lock().unwrap() = Some(SourceError::Transient("earlier err".into()));
        for wait_ms in [5 * 60_000, 10 * 60_000, 20 * 60_000] {
            env.clock.advance(wait_ms);
            cal.tick().await;
        }
        assert_eq!(
            env.store()
                .read(|r| Connections::new(r).source(WS, &conn))
                .unwrap()
                .unwrap()
                .status,
            "error"
        );
        assert_eq!(
            lock(&cal.0.observed).get(&conn).map(|s| s.status.as_str()),
            Some("error")
        );
        let t_backoff = env.clock.now();
        assert_eq!(cal.sync_deadline(&conn), Some(t_backoff + 40 * 60_000));

        // 4th discovery failure encounters concurrent Health::Ok between set_failed and report.
        *state.cal_fail.lock().unwrap() = Some(SourceError::Transient("round4 stale err".into()));
        env.clock.advance(40 * 60_000);
        let t_race = env.clock.now();
        let conns_cb = conns.clone();
        let conn_cb = conn.clone();
        let state_cb = state.clone();
        let _guard = set_before_fail_hook(&conn, move || async move {
            conns_cb.cx(WS, &conn_cb).unwrap().report(Health::Ok).await;
            *state_cb.cal_fail.lock().unwrap() = None;
            *state_cb.events.lock().unwrap() = vec![RemoteEvent {
                id: "ev_recovered".into(),
                title: Some("Recovered".into()),
                start: When::at(t_race + 3_600_000),
                end: When::at(t_race + 7_200_000),
                ..Default::default()
            }];
        });

        cal.tick().await;

        // Recovery must NOT be swallowed into observed="ok" without lifting backoff, nor keep round4 error.
        assert!(cal.last_source_error(&conn).is_none());
        let cal_after_race = env
            .store()
            .read(|r| CalendarRepo::new(r).of_connection(&conn))
            .unwrap()
            .remove(0);
        assert!(
            cal_after_race
                .sync_error
                .as_deref()
                .is_some_and(|m| m.contains("earlier err") && !m.contains("round4 stale err")),
            "unexpected sync_error: {:?}",
            cal_after_race.sync_error
        );
        assert_eq!(cal.sync_deadline(&conn), None);
        assert_eq!(cal.recovery_epoch(&conn), 1);
        assert_eq!(
            lock(&cal.0.observed).get(&conn).map(|s| s.status.as_str()),
            Some("ok")
        );

        // Next sync runs immediately at the exact same timestamp (0ms clock advance).
        cal.tick().await;
        assert_eq!(env.clock.now(), t_race);
        let cals = env
            .store()
            .read(|r| CalendarRepo::new(r).of_connection(&conn))
            .unwrap();
        assert_eq!(cals[0].sync_state, "ok");
        assert!(cals[0].sync_error.is_none());
        let evs = env
            .store()
            .read(|r| CalendarRepo::new(r).events_of(&cals[0].id))
            .unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].title.as_deref(), Some("Recovered"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn manual_discovery_failure_does_not_erase_observed_error_on_concurrent_recovery() {
        use steve_modules::testkit::WS;

        let t0 = 1_763_431_200_000_i64;
        let (env, _keys, conns, cal, state, conn) = race_harness(t0).await;

        *state.cal_fail.lock().unwrap() = Some(SourceError::Transient("down".into()));
        for wait_ms in [0, 10 * 60_000, 20 * 60_000] {
            env.clock.advance(wait_ms);
            cal.tick().await;
        }
        assert_eq!(
            lock(&cal.0.observed).get(&conn).map(|s| s.status.as_str()),
            Some("error")
        );

        let conns_cb = conns.clone();
        let conn_cb = conn.clone();
        let _guard = set_before_fail_hook(&conn, move || async move {
            conns_cb.cx(WS, &conn_cb).unwrap().report(Health::Ok).await;
        });

        let report = cal.sync_connection(WS, &conn, true).await.unwrap();
        assert!(report.skipped);
        assert!(cal.last_source_error(&conn).is_none());
        // observed[conn] must remain "error" until reconcile_live_connections lifts backoff!
        assert_eq!(
            lock(&cal.0.observed).get(&conn).map(|s| s.status.as_str()),
            Some("error")
        );

        let live = cal.live_calendar_sources().unwrap();
        cal.reconcile_live_connections(&live);
        assert_eq!(cal.sync_deadline(&conn), None);
        assert_eq!(cal.recovery_epoch(&conn), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn event_failure_does_not_swallow_concurrent_health_ok_recovery() {
        use steve_modules::testkit::WS;

        let t0 = 1_763_431_200_000_i64;
        let (env, _keys, conns, cal, state, conn) = race_harness(t0).await;

        cal.tick().await;
        // Connection enters status="error" from transport health while calendar still has sync_state="ok".
        for _ in 0..3 {
            conns
                .cx(WS, &conn)
                .unwrap()
                .report(Health::Failed("transport down".into()))
                .await;
        }
        let live = cal.live_calendar_sources().unwrap();
        cal.reconcile_live_connections(&live);
        assert_eq!(
            env.store()
                .read(|r| Connections::new(r).source(WS, &conn))
                .unwrap()
                .unwrap()
                .status,
            "error"
        );
        assert_eq!(
            lock(&cal.0.observed).get(&conn).map(|s| s.status.as_str()),
            Some("error")
        );

        *state.chg_fail.lock().unwrap() = Some(SourceError::Transient("event fetch down".into()));
        env.clock.advance(5 * 60_000);
        let conns_cb = conns.clone();
        let conn_cb = conn.clone();
        let _guard = set_before_fail_hook(&conn, move || async move {
            conns_cb.cx(WS, &conn_cb).unwrap().report(Health::Ok).await;
        });

        cal.tick().await;

        assert!(cal.last_source_error(&conn).is_none());
        let cals = env
            .store()
            .read(|r| CalendarRepo::new(r).of_connection(&conn))
            .unwrap();
        assert_eq!(cals[0].sync_state, "ok");
        assert!(cals[0].sync_error.is_none());
        assert_eq!(cal.sync_deadline(&conn), None);
        assert_eq!(cal.recovery_epoch(&conn), 1);
        assert_eq!(
            lock(&cal.0.observed).get(&conn).map(|s| s.status.as_str()),
            Some("ok")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clean_sync_updates_observed_without_spurious_reset() {
        use steve_modules::testkit::WS;

        let t0 = 1_763_431_200_000_i64;
        let (env, _keys, _conns, cal, state, conn) = race_harness(t0).await;

        *state.cal_fail.lock().unwrap() = Some(SourceError::Transient("down".into()));
        for wait_ms in [0, 10 * 60_000, 20 * 60_000] {
            env.clock.advance(wait_ms);
            cal.tick().await;
        }
        assert_eq!(
            env.store()
                .read(|r| Connections::new(r).source(WS, &conn))
                .unwrap()
                .unwrap()
                .status,
            "error"
        );

        *state.cal_fail.lock().unwrap() = None;
        env.clock.advance(40 * 60_000);
        cal.tick().await;

        assert_eq!(
            lock(&cal.0.observed).get(&conn).map(|s| s.status.as_str()),
            Some("ok")
        );
        assert_eq!(cal.recovery_epoch(&conn), 0);
        let live = cal.live_calendar_sources().unwrap();
        cal.reconcile_live_connections(&live);
        assert_eq!(
            cal.recovery_epoch(&conn),
            0,
            "clean self-healing sync must not trigger redundant recovery reset"
        );
    }

    #[test]
    fn insert_bounded_error_evicts_oldest_deterministically() {
        use crate::profile::SourceErrorKind;

        let mk = |at_ms| SourceSyncError {
            kind: SourceErrorKind::Transient,
            message: format!("err@{at_ms}"),
            scope: None,
            at_ms,
        };
        let mut map = HashMap::new();
        insert_bounded_error(&mut map, "c2".into(), mk(200), 3);
        insert_bounded_error(&mut map, "c1".into(), mk(100), 3);
        insert_bounded_error(&mut map, "c3".into(), mk(300), 3);
        insert_bounded_error(&mut map, "c4".into(), mk(50), 3);
        assert_eq!(map.len(), 3);
        assert!(!map.contains_key("c1"), "oldest existing entry evicted");
        assert!(map.contains_key("c4"), "newly inserted entry preserved");

        let mut large = HashMap::new();
        for i in 0..=MAX_LAST_ERRORS {
            insert_bounded_error(
                &mut large,
                format!("conn_{i:03}"),
                mk(i as i64),
                MAX_LAST_ERRORS,
            );
        }
        assert_eq!(large.len(), MAX_LAST_ERRORS);
        assert!(!large.contains_key("conn_000"));
        assert!(large.contains_key(&format!("conn_{MAX_LAST_ERRORS:03}")));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auth_failure_leaves_no_stale_backoff_deadline_for_fast_recovery() {
        use steve_modules::testkit::WS;

        let t0 = 1_763_431_200_000_i64;
        let (env, _keys, conns, cal, state, conn) = race_harness(t0).await;

        cal.tick().await;
        assert_eq!(
            env.store()
                .read(|r| CalendarRepo::new(r).of_connection(&conn))
                .unwrap()[0]
                .sync_state,
            "ok"
        );

        // Discovery Auth failure moves connection to `reauth` (non-live); Window 2a must NOT leave
        // behind a failure count or 10-minute deadline after removing it from `post_live`.
        *state.cal_fail.lock().unwrap() = Some(SourceError::Auth("token revoked".into()));
        env.clock.advance(5 * 60_000);
        cal.tick().await;

        assert_eq!(
            env.store()
                .read(|r| steve_store::Connections(r).get(&conn))
                .unwrap()
                .unwrap()
                .status,
            "reauth"
        );
        assert_eq!(
            cal.last_source_error(&conn).map(|e| e.kind),
            Some(crate::SourceErrorKind::Auth)
        );
        assert_eq!(cal.sync_deadline(&conn), None);
        assert!(!lock(&cal.0.failures).contains_key(&conn));

        // Fast recovery (`reauth -> ok`) wakes immediately on next due check (0ms advance).
        *state.cal_fail.lock().unwrap() = None;
        conns.cx(WS, &conn).unwrap().report(Health::Ok).await;
        assert_eq!(cal.next_due_connection().unwrap(), Some(0));

        cal.tick().await;
        assert!(cal.last_source_error(&conn).is_none());
        assert_eq!(
            env.store()
                .read(|r| CalendarRepo::new(r).of_connection(&conn))
                .unwrap()[0]
                .sync_state,
            "ok"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auth_failure_with_concurrent_health_ok_before_post_sig_retries_immediately() {
        use steve_modules::testkit::WS;

        let t0 = 1_763_431_200_000_i64;
        let (env, _keys, conns, cal, state, conn) = race_harness(t0).await;

        cal.tick().await;
        assert_eq!(
            env.store()
                .read(|r| CalendarRepo::new(r).of_connection(&conn))
                .unwrap()[0]
                .sync_state,
            "ok"
        );

        // Window 2b: stale `Health::Ok` flips `reauth -> ok` between `cx.report(Health::Auth)`
        // and `record_post_health_sig`.
        *state.cal_fail.lock().unwrap() = Some(SourceError::Auth("revoked".into()));
        env.clock.advance(5 * 60_000);
        let conns_cb = conns.clone();
        let conn_cb = conn.clone();
        let _guard = set_after_fail_report_hook(&conn, move || async move {
            conns_cb.cx(WS, &conn_cb).unwrap().report(Health::Ok).await;
        });

        cal.tick().await;

        assert_eq!(
            env.store()
                .read(|r| Connections::new(r).source(WS, &conn))
                .unwrap()
                .unwrap()
                .status,
            "ok"
        );
        assert!(cal.last_source_error(&conn).is_none());
        assert_eq!(
            env.store()
                .read(|r| CalendarRepo::new(r).of_connection(&conn))
                .unwrap()[0]
                .sync_state,
            "ok"
        );
        assert_eq!(cal.sync_deadline(&conn), None);
        assert_eq!(cal.recovery_epoch(&conn), 1);
        assert_eq!(cal.next_due_connection().unwrap(), Some(0));

        // Second tick at exact same timestamp retries immediately and persists `reauth`.
        cal.tick().await;
        assert_eq!(
            env.store()
                .read(|r| steve_store::Connections(r).get(&conn))
                .unwrap()
                .unwrap()
                .status,
            "reauth"
        );
        assert_eq!(
            cal.last_source_error(&conn).map(|e| e.kind),
            Some(crate::SourceErrorKind::Auth)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn event_auth_failure_with_concurrent_health_ok_before_post_sig_retries_immediately() {
        use steve_modules::testkit::WS;

        let t0 = 1_763_431_200_000_i64;
        let (env, _keys, conns, cal, state, conn) = race_harness(t0).await;

        cal.tick().await;
        *state.chg_fail.lock().unwrap() = Some(SourceError::Auth("revoked".into()));
        env.clock.advance(5 * 60_000);
        let conns_cb = conns.clone();
        let conn_cb = conn.clone();
        let _guard = set_after_fail_report_hook(&conn, move || async move {
            conns_cb.cx(WS, &conn_cb).unwrap().report(Health::Ok).await;
        });

        cal.tick().await;

        assert!(cal.last_source_error(&conn).is_none());
        let cals = env
            .store()
            .read(|r| CalendarRepo::new(r).of_connection(&conn))
            .unwrap();
        assert_eq!(cals[0].sync_state, "ok");
        assert!(cals[0].sync_error.is_none());
        assert_eq!(cal.sync_deadline(&conn), None);
        assert_eq!(cal.recovery_epoch(&conn), 1);
        assert_eq!(cal.next_due_connection().unwrap(), Some(0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn auth_failure_with_concurrent_health_ok_before_post_live_retries_immediately() {
        use steve_modules::testkit::WS;

        let t0 = 1_763_431_200_000_i64;
        let (env, _keys, conns, cal, state, conn) = race_harness(t0).await;

        // Window 2c: stale `Health::Ok` flips `reauth -> ok` after `sync_connection` returned
        // `record_post_health_sig(reauth)` and before `run_due_connections` reads `post_live`.
        *state.cal_fail.lock().unwrap() = Some(SourceError::Auth("revoked".into()));
        let conns_cb = conns.clone();
        let conn_cb = conn.clone();
        let _guard = set_after_sync_connection_hook(&conn, move || async move {
            conns_cb.cx(WS, &conn_cb).unwrap().report(Health::Ok).await;
        });

        cal.tick().await;

        assert_eq!(
            env.store()
                .read(|r| Connections::new(r).source(WS, &conn))
                .unwrap()
                .unwrap()
                .status,
            "ok"
        );
        assert!(cal.last_source_error(&conn).is_none());
        assert_eq!(cal.sync_deadline(&conn), None);
        assert_eq!(cal.recovery_epoch(&conn), 1);
        assert_eq!(cal.next_due_connection().unwrap(), Some(0));

        cal.tick().await;
        assert_eq!(
            env.store()
                .read(|r| steve_store::Connections(r).get(&conn))
                .unwrap()
                .unwrap()
                .status,
            "reauth"
        );
        assert_eq!(
            cal.last_source_error(&conn).map(|e| e.kind),
            Some(crate::SourceErrorKind::Auth)
        );
    }
}
