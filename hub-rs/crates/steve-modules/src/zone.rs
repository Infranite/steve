//! Whose clock a local date or time is read on: one rule for every module.
//!
//! A person's time zone comes from the single user-timezone source (`users.timezone`), resolved
//! through [`steve_runtime::tz::resolve_user_zone`]: explicit IANA preference > Hub machine time
//! zone (never defaulting to UTC). Workspace-scoped jobs with no specific user resolve through
//! the workspace owner's time zone. Calendar, quiet hours, morning briefs, todos, stats day cuts,
//! automations, and `/汇报` all read this one rule so every module shares one clock.
//!
//! Local times become instants by one rule ([`Zone::instant`]): a time in a daylight-saving gap moves to the
//! same minute after the gap (RFC 5545), a repeated time is its first pass. Quiet hours ([`Quiet`]) are
//! minutes of the local day, `[start, end)`, crossing midnight when `start > end`.

use chrono::{Duration, NaiveDateTime, TimeZone, Timelike};
use chrono_tz::Tz;
use serde::Serialize;

/// Where a [`Zone`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ZoneFrom {
    /// Explicitly chosen by the user (`users.timezone`).
    User,
    /// Inherited from the Hub host machine.
    Hub,
}

/// A time zone and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Zone {
    pub tz: Tz,
    pub from: ZoneFrom,
}

impl Zone {
    /// A zone given outright (tests, a schedule's own `tz`).
    pub fn new(tz: Tz) -> Self {
        Self {
            tz,
            from: ZoneFrom::User,
        }
    }

    /// Resolves the user's clock inside a storage snapshot (`users.timezone` > Hub machine zone).
    /// When `user` is `None` (workspace-level background work), resolves for the workspace owner.
    pub fn for_user(
        r: &mut impl steve_store::Read,
        ws: &str,
        user: Option<&str>,
    ) -> steve_store::Result<Self> {
        let explicit = steve_store::TimezoneSettings(r).for_user_or_owner(ws, user)?;
        let resolved = steve_runtime::tz::resolve_user_zone(explicit.as_deref());
        let tz = resolved.name().parse().expect("runtime IANA zone");
        let from = match resolved.source {
            steve_runtime::tz::ZoneSource::User => ZoneFrom::User,
            steve_runtime::tz::ZoneSource::Hub => ZoneFrom::Hub,
        };
        Ok(Self { tz, from })
    }

    pub fn for_owner(r: &mut impl steve_store::Read, ws: &str) -> steve_store::Result<Self> {
        Self::for_user(r, ws, None)
    }

    pub fn name(&self) -> &'static str {
        self.tz.name()
    }

    /// The local wall-clock time of Unix ms.
    pub fn local(&self, ms: i64) -> Option<NaiveDateTime> {
        steve_runtime::tz::Zone::parse(self.name())
            .ok()?
            .local(ms)
            .ok()
    }

    /// Unix ms of a local time ([`Zone::instant`]).
    pub fn instant(&self, at: NaiveDateTime) -> Option<i64> {
        steve_runtime::tz::Zone::parse(self.name())
            .ok()?
            .instant(at)
            .ok()
    }

    /// RFC 3339 with this zone's offset.
    pub fn show(&self, ms: i64) -> Option<String> {
        self.tz
            .timestamp_millis_opt(ms)
            .single()
            .map(|d| d.to_rfc3339())
    }

    /// `fmt` (strftime) of Unix ms in this zone; empty when out of range.
    pub fn format(&self, ms: i64, fmt: &str) -> String {
        self.tz
            .timestamp_millis_opt(ms)
            .single()
            .map(|d| d.format(fmt).to_string())
            .unwrap_or_default()
    }

    /// The local day `YYYY-MM-DD` of Unix ms.
    pub fn day(&self, ms: i64) -> String {
        self.format(ms, "%Y-%m-%d")
    }

    /// Unix ms of the local midnight that starts the day of `ms`.
    pub fn day_start(&self, ms: i64) -> Option<i64> {
        steve_runtime::tz::Zone::parse(self.name())
            .ok()?
            .day(ms)
            .ok()
            .map(|d| d.0)
    }
}

/// The Hub host machine's detected IANA time zone.
pub fn default_tz() -> Tz {
    steve_runtime::tz::Zone::system()
        .name()
        .parse()
        .expect("runtime IANA zone")
}

/// Quiet hours: minutes since local midnight, `[start, end)`; `start > end` crosses midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quiet {
    pub start: u16,
    pub end: u16,
}

impl Quiet {
    /// Quiet hours from the two stored columns; `None` when unset or unusable.
    pub fn from_parts(start: Option<u16>, end: Option<u16>) -> Option<Self> {
        match (start, end) {
            (Some(s), Some(e)) if s < 1440 && e < 1440 && s != e => Some(Self { start: s, end: e }),
            _ => None,
        }
    }

    /// Whether `now` falls in the quiet hours, on `tz`'s clock.
    pub fn contains(&self, tz: Tz, now: i64) -> bool {
        let Some(at) = tz.timestamp_millis_opt(now).single() else {
            return false;
        };
        let minute = (at.hour() * 60 + at.minute()) as u16;
        if self.start > self.end {
            minute >= self.start || minute < self.end
        } else {
            minute >= self.start && minute < self.end
        }
    }

    /// When the quiet hours `now` is in end (`None` when `now` is not in them): the next local
    /// `end` minute after `now`, by [`Zone::instant`].
    pub fn ends(&self, tz: Tz, now: i64) -> Option<i64> {
        if !self.contains(tz, now) {
            return None;
        }
        let local = tz.timestamp_millis_opt(now).single()?.naive_local();
        let end =
            chrono::NaiveTime::from_hms_opt(u32::from(self.end / 60), u32::from(self.end % 60), 0)?;
        let today = local.date().and_time(end);
        let at = if today > local {
            today
        } else {
            today + Duration::days(1)
        };
        Zone::new(tz).instant(at).filter(|&t| t > now)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_empty_and_system_settings_use_injected_hub_zone() {
        let london = steve_runtime::tz::Zone::parse("Europe/London").unwrap();
        for value in [None, Some(""), Some("system")] {
            let resolved = steve_runtime::tz::resolve_user_zone_with(value, || london);
            assert_eq!(resolved.name(), "Europe/London");
            assert_eq!(resolved.source, steve_runtime::tz::ZoneSource::Hub);
        }
    }

    #[test]
    fn runtime_dst_table() {
        for (name, text) in [
            ("America/New_York", "2026-03-08 02:15"),
            ("Europe/London", "2026-10-25 01:30"),
        ] {
            let z = steve_runtime::tz::Zone::parse(name).unwrap();
            let wall = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
            let ms = z.instant(wall).unwrap();
            let zone = Zone::new(name.parse().unwrap());
            assert_eq!(zone.instant(wall), Some(ms));
            assert_eq!(zone.local(ms), z.local(ms).ok());
            assert_eq!(zone.day_start(ms), Some(z.day(ms).unwrap().0));
        }
    }

    use super::*;
    use chrono::{NaiveDate, Utc};

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .unwrap()
            .timestamp_millis()
    }

    #[test]
    fn a_gap_moves_past_it_and_a_repeat_is_the_first_pass() {
        let ny: Tz = "America/New_York".parse().unwrap();
        let gap = NaiveDate::from_ymd_opt(2026, 3, 8)
            .unwrap()
            .and_hms_opt(2, 30, 0)
            .unwrap();
        // 02:30 does not exist that night: 03:30 EDT = 07:30 UTC
        assert_eq!(Zone::new(ny).instant(gap), Some(utc(2026, 3, 8, 7, 30)));
        let fold = NaiveDate::from_ymd_opt(2026, 11, 1)
            .unwrap()
            .and_hms_opt(1, 30, 0)
            .unwrap();
        // 01:30 happens twice: the first is EDT, 05:30 UTC
        assert_eq!(Zone::new(ny).instant(fold), Some(utc(2026, 11, 1, 5, 30)));
    }

    #[test]
    fn quiet_hours_cross_midnight_and_end_on_the_local_clock() {
        let tz: Tz = "Asia/Shanghai".parse().unwrap();
        let q = Quiet::from_parts(Some(23 * 60), Some(8 * 60)).unwrap();
        // 23:30 local = 15:30 UTC
        let late = utc(2026, 11, 18, 15, 30);
        assert!(q.contains(tz, late));
        assert_eq!(q.ends(tz, late), Some(utc(2026, 11, 19, 0, 0)));
        // 07:59 local
        let early = utc(2026, 11, 18, 23, 59);
        assert!(q.contains(tz, early));
        assert_eq!(q.ends(tz, early), Some(utc(2026, 11, 19, 0, 0)));
        // 08:00 local is no longer quiet
        assert!(!q.contains(tz, utc(2026, 11, 19, 0, 0)));
        assert_eq!(q.ends(tz, utc(2026, 11, 19, 0, 0)), None);
        let day = Quiet::from_parts(Some(12 * 60), Some(13 * 60)).unwrap();
        assert!(day.contains(tz, utc(2026, 11, 18, 4, 30)));
        assert!(!day.contains(tz, utc(2026, 11, 18, 5, 0)));
        assert_eq!(Quiet::from_parts(Some(60), Some(60)), None);
        assert_eq!(Quiet::from_parts(None, Some(60)), None);
    }

    #[test]
    fn explicit_user_timezone_overrides_hub_clock_and_unset_follows_hub() {
        let e = crate::testkit::TestEnv::new(|_| {});
        use crate::testkit::{ME, OTHER, WS};
        let store = e.store();
        let zone = |user| store.read(|r| Zone::for_user(r, WS, Some(user))).unwrap();
        steve_store::testkit::modules::set_user_timezone(store, OTHER, Some("Europe/London"))
            .unwrap();
        assert_eq!(
            (zone(OTHER).name(), zone(OTHER).from),
            ("Europe/London", ZoneFrom::User)
        );
        // New user with no explicit timezone follows Hub machine clock, never hardcoded UTC.
        assert_eq!(
            (zone(ME).name(), zone(ME).from),
            (default_tz().name(), ZoneFrom::Hub)
        );
        // Setting owner's timezone applies to both for_user(ME) and for_owner(WS).
        steve_store::testkit::modules::set_user_timezone(store, ME, Some("America/New_York"))
            .unwrap();
        assert_eq!(
            (zone(ME).name(), zone(ME).from),
            ("America/New_York", ZoneFrom::User)
        );
        assert_eq!(
            store.read(|r| Zone::for_owner(r, WS)).unwrap().name(),
            "America/New_York"
        );
        // Explicit UTC is honored as user-selected.
        steve_store::testkit::modules::set_user_timezone(store, ME, Some("UTC")).unwrap();
        assert_eq!((zone(ME).name(), zone(ME).from), ("UTC", ZoneFrom::User));
        let z = zone(OTHER);
        assert_eq!(z.day(utc(2026, 11, 18, 23, 30)), "2026-11-18");
        assert_eq!(
            z.day_start(utc(2026, 11, 18, 23, 30)),
            Some(utc(2026, 11, 18, 0, 0))
        );
    }
}
