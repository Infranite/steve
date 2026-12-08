//! Private owner profile deterministic engine, `<= 300`-char prompt header assembler, and
//! read-only profile view builder (#1208).
//!
//! Hard invariants:
//! - Read paths (`build_prompt_header`, `load_private_profile_view`) strictly borrow `&mut R<'_>`
//!   and NEVER write to SQLite.
//! - Computation reads activity outside any write transaction, then persists via
//!   `upsert_if_not_owner_explicit` so owner overrides can never be overwritten.
//! - Online hours require `>= ONLINE_HOURS_MIN_ACTIVE_DAYS` (10) active days over
//!   `ONLINE_HOURS_WINDOW_DAYS` (28); note `steve-calendar` currently exposes only a global
//!   in-memory default (`09:00–18:00`) with no persisted per-user working hours, so owner override
//!   handles explicit schedules until `calendar.v1` gains per-user working hours.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Instant;

use chrono::{Datelike, NaiveDate, Timelike, Weekday};
use steve_modules::zone::{Zone, ZoneFrom};
use steve_modules::{ApiError, ApiResult};
use steve_store::knowledge::{
    Chunks, Documents, MemoryEntries, MemoryEvidences, MemoryKind, MemoryRevisionRow,
    MemoryRevisions, RevisionOp, RevisionStatus, SourceRole, SourceRow,
};
use steve_store::profile::{
    DirectoryIdentityRow, ProfileActivityEvent, ProfileFactKey, ProfileFactRow, ProfileFacts,
    ProfileSourceExclusions, activity_events_since, chan_message_space_id, digest_packet_conv,
    list_profile_data_sources, mail_draft_connection_id, mail_thread_connection_id,
    query_current_focus, query_directory_identity, query_recent_results,
};
use steve_store::{R, Read, Store};
use steve_types::{
    DayWindow, LangShare, MINUTES_PER_DAY, ONLINE_HOURS_MIN_ACTIVE_DAYS,
    ONLINE_HOURS_MIN_BUCKET_ACTIVE_DAYS, ONLINE_HOURS_PERCENTILES, ONLINE_HOURS_WINDOW_DAYS,
    PROFILE_CURRENT_FOCUS_MAX, PROFILE_FACTS_REFRESH_INTERVAL_DAYS,
    PROFILE_HEADER_FIELD_CLIP_CHARS, PROFILE_HEADER_FOCUS_ITEM_MAX_CHARS, PROFILE_HEADER_FOCUS_MAX,
    PROFILE_HEADER_MAX_CHARS, PROFILE_LANGUAGE_MAX_ENTRIES, PROFILE_LANGUAGE_MIN_ALPHA_CHARS,
    PROFILE_LANGUAGE_MIN_SHARE_PCT, PROFILE_RECENT_RESULTS_MAX, PROFILE_RECENT_RESULTS_WINDOW_DAYS,
    PrivateProfileView, ProfileDataSourceView, ProfileDeptChainField, ProfileEvidenceItem,
    ProfileFactOrigin, ProfileFieldClass, ProfileFieldWriter, ProfileFocusItem,
    ProfileLanguagesView, ProfileLineSection, ProfileLocationField, ProfileOnlineHoursStatus,
    ProfileOnlineHoursView, ProfileRecentResultItem, ProfileRecentResultsView, ProfileRevisionItem,
    ProfileSourceKind, ProfileSynthesizedLine, ProfileTextField, ProfileTimezoneField,
    ProfileWorkLocation, RECENT_FOCUS_WINDOW_DAYS, WeeklyWindows,
};

use crate::memory_file;

const DAY_MS: i64 = 86_400_000;
const ME_SUBJECT_TYPE: &str = "me";
const ME_SUBJECT_ID: &str = "me";
const RECENT_REVISIONS_PER_LINE: usize = 10;

// ---------------------------------------------------------------------------------------------
// Deterministic activity computations

fn day_window_from_histogram(hist: &[u32; MINUTES_PER_DAY as usize]) -> Option<DayWindow> {
    let total: u64 = hist.iter().map(|&c| u64::from(c)).sum();
    if total == 0 {
        return None;
    }
    let (low_pct, high_pct) = ONLINE_HOURS_PERCENTILES;
    let low_rank = (total * u64::from(low_pct)).div_ceil(100).max(1);
    let high_rank = (total * u64::from(high_pct)).div_ceil(100).max(low_rank);

    let mut acc: u64 = 0;
    let mut start_min = None;
    let mut end_min = 0u16;
    for (minute, &count) in hist.iter().enumerate() {
        if count == 0 {
            continue;
        }
        acc += u64::from(count);
        let min_u16 = minute as u16;
        if start_min.is_none() && acc >= low_rank {
            start_min = Some(min_u16);
        }
        if acc >= high_rank {
            end_min = min_u16;
            break;
        }
    }
    let start_minute = start_min?;
    let end_minute = end_min.max(start_minute);
    Some(DayWindow {
        start_minute,
        end_minute,
    })
}

/// Computes deterministic `(10, 90)` percentile weekday and weekend online windows in `zone`.
/// Deduplicates multiple events on the same `(local_date, minute_of_day)` and returns `None` windows
/// whenever fewer than [`ONLINE_HOURS_MIN_ACTIVE_DAYS`] distinct days have activity.
pub fn compute_online_hours(events: &[ProfileActivityEvent], zone: Zone) -> WeeklyWindows {
    let mut weekday_days: BTreeSet<NaiveDate> = BTreeSet::new();
    let mut weekend_days: BTreeSet<NaiveDate> = BTreeSet::new();
    let mut seen_weekday: HashSet<(NaiveDate, u16)> = HashSet::new();
    let mut seen_weekend: HashSet<(NaiveDate, u16)> = HashSet::new();
    let mut weekday_hist = [0u32; MINUTES_PER_DAY as usize];
    let mut weekend_hist = [0u32; MINUTES_PER_DAY as usize];

    for ev in events {
        let Some(local) = zone.local(ev.timestamp_ms) else {
            continue;
        };
        let date = local.date();
        let minute = (local.hour() * 60 + local.minute()) as u16;
        if usize::from(minute) >= MINUTES_PER_DAY as usize {
            continue;
        }
        let is_weekend = matches!(date.weekday(), Weekday::Sat | Weekday::Sun);
        if is_weekend {
            weekend_days.insert(date);
            if seen_weekend.insert((date, minute)) {
                weekend_hist[usize::from(minute)] += 1;
            }
        } else {
            weekday_days.insert(date);
            if seen_weekday.insert((date, minute)) {
                weekday_hist[usize::from(minute)] += 1;
            }
        }
    }

    let total_days = weekday_days.union(&weekend_days).count() as u32;
    let weekday_active_days = weekday_days.len() as u32;
    let weekend_active_days = weekend_days.len() as u32;
    if (total_days as usize) < ONLINE_HOURS_MIN_ACTIVE_DAYS {
        return WeeklyWindows {
            weekdays: None,
            weekends: None,
            weekday_active_days,
            weekend_active_days,
            total_active_days: total_days,
        };
    }

    let weekdays = if (weekday_active_days as usize) >= ONLINE_HOURS_MIN_BUCKET_ACTIVE_DAYS {
        day_window_from_histogram(&weekday_hist)
    } else {
        None
    };
    let weekends = if (weekend_active_days as usize) >= ONLINE_HOURS_MIN_BUCKET_ACTIVE_DAYS {
        day_window_from_histogram(&weekend_hist)
    } else {
        None
    };

    WeeklyWindows {
        weekdays,
        weekends,
        weekday_active_days,
        weekend_active_days,
        total_active_days: total_days,
    }
}

fn strip_noise_for_language(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_fence = false;
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut in_inline = false;
        let mut line_clean = String::with_capacity(line.len());
        for ch in line.chars() {
            if ch == '`' {
                in_inline = !in_inline;
                line_clean.push(' ');
            } else if !in_inline {
                line_clean.push(ch);
            }
        }
        for tok in line_clean.split_whitespace() {
            if tok.starts_with("http://")
                || tok.starts_with("https://")
                || tok.starts_with("mailto:")
                || tok.starts_with('@')
            {
                continue;
            }
            out.push_str(tok);
            out.push(' ');
        }
    }
    out
}

fn classify_message_language(text: &str) -> Option<&'static str> {
    let cleaned = strip_noise_for_language(text);
    let mut kana = 0usize;
    let mut han = 0usize;
    let mut hangul = 0usize;
    let mut cyrillic = 0usize;
    let mut arabic = 0usize;
    let mut devanagari = 0usize;
    let mut thai = 0usize;
    let mut hebrew = 0usize;
    let mut greek = 0usize;
    let mut latin = 0usize;

    for ch in cleaned.chars() {
        match ch as u32 {
            0x3040..=0x309F | 0x30A0..=0x30FF | 0x31F0..=0x31FF => kana += 1,
            0xAC00..=0xD7AF | 0x1100..=0x11FF | 0x3130..=0x318F => hangul += 1,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF => han += 1,
            0x0400..=0x04FF => cyrillic += 1,
            0x0600..=0x06FF => arabic += 1,
            0x0900..=0x097F => devanagari += 1,
            0x0E00..=0x0E7F => thai += 1,
            0x0590..=0x05FF => hebrew += 1,
            0x0370..=0x03FF => greek += 1,
            _ if ch.is_ascii_alphabetic() || (0x00C0..=0x024F).contains(&(ch as u32)) => latin += 1,
            _ => {}
        }
    }

    let total_script =
        kana + han + hangul + cyrillic + arabic + devanagari + thai + hebrew + greek + latin;
    if total_script < PROFILE_LANGUAGE_MIN_ALPHA_CHARS {
        return None;
    }
    let ja_score = if kana > 0 { kana + han } else { 0 };
    let zh_score = if kana == 0 { han } else { 0 };
    let candidates = [
        ("zh", zh_score),
        ("ja", ja_score),
        ("ko", hangul),
        ("en", latin),
        ("ru", cyrillic),
        ("ar", arabic),
        ("hi", devanagari),
        ("th", thai),
        ("he", hebrew),
        ("el", greek),
    ];
    candidates
        .into_iter()
        .filter(|(_, count)| *count > 0)
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(code, _)| code)
}

/// Computes dominant per-message language shares from owner messages using Unicode script
/// classification, returning `(shares, distinct_sample_days)`.
pub fn compute_languages(events: &[ProfileActivityEvent], zone: Zone) -> (Vec<LangShare>, u32) {
    let mut counts: BTreeMap<&'static str, u32> = BTreeMap::new();
    let mut total: u64 = 0;
    let mut days: BTreeSet<NaiveDate> = BTreeSet::new();

    for ev in events {
        let Some(ref text) = ev.text else {
            continue;
        };
        let Some(code) = classify_message_language(text) else {
            continue;
        };
        *counts.entry(code).or_insert(0) += 1;
        total += 1;
        if let Some(local) = zone.local(ev.timestamp_ms) {
            days.insert(local.date());
        }
    }

    if total == 0 {
        return (Vec::new(), 0);
    }

    let mut shares: Vec<LangShare> = counts
        .into_iter()
        .filter_map(|(code, message_count)| {
            let pct = ((u64::from(message_count) * 100) + total / 2) / total;
            let share_pct = pct.min(100) as u8;
            (share_pct >= PROFILE_LANGUAGE_MIN_SHARE_PCT).then(|| LangShare {
                code: code.to_owned(),
                share_pct,
                message_count,
            })
        })
        .collect();
    shares.sort_by(|a, b| {
        b.message_count
            .cmp(&a.message_count)
            .then_with(|| a.code.cmp(&b.code))
    });
    shares.truncate(PROFILE_LANGUAGE_MAX_ENTRIES);
    (shares, days.len() as u32)
}

// ---------------------------------------------------------------------------------------------
// Prompt header builder (`<= PROFILE_HEADER_MAX_CHARS`)

#[derive(Clone, Debug, Default)]
pub struct ProfileHeaderInput {
    pub name: Option<String>,
    pub title: Option<String>,
    pub department_chain: Vec<String>,
    pub city: Option<String>,
    pub time_zone: Option<String>,
    pub local_time_hhmm: Option<String>,
    pub online_hours: Option<WeeklyWindows>,
    pub current_focus: Vec<String>,
    pub languages: Vec<LangShare>,
}

/// Replaces control characters (newlines, tabs, C0/DEL) with spaces and collapses whitespace.
pub fn sanitize_header_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.chars() {
        if ch.is_control() || ch.is_whitespace() {
            in_ws = true;
        } else {
            if in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = false;
            out.push(ch);
        }
    }
    out
}

fn clip_chars_ellipsis(s: &str, max_chars: usize) -> String {
    let clean = sanitize_header_text(s);
    if max_chars == 0 {
        return String::new();
    }
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = clean.chars().take(keep).collect();
    out.push('\u{2026}');
    out
}

fn render_header_candidate(
    input: &ProfileHeaderInput,
    dept_leaf_only: bool,
    clip_identity: Option<usize>,
    include_weekend_hours: bool,
    focus_count: usize,
    focus_clip: Option<usize>,
    lang_mode: u8, // 2 = with %, 1 = codes only, 0 = omitted
) -> String {
    let fmt_field = |s: &str| match clip_identity {
        Some(n) => clip_chars_ellipsis(s, n),
        None => sanitize_header_text(s),
    };

    let mut head_parts: Vec<String> = Vec::new();
    if let Some(ref name) = input.name {
        let n = fmt_field(name);
        if !n.is_empty() {
            head_parts.push(n);
        }
    }

    let dept_str = if dept_leaf_only {
        input
            .department_chain
            .last()
            .map(|d| fmt_field(d))
            .filter(|d| !d.is_empty())
    } else {
        let joined: Vec<String> = input
            .department_chain
            .iter()
            .map(|d| fmt_field(d))
            .filter(|d| !d.is_empty())
            .collect();
        (!joined.is_empty()).then(|| joined.join(" / "))
    };
    let title_str = input
        .title
        .as_deref()
        .map(fmt_field)
        .filter(|s| !s.is_empty());
    match (title_str, dept_str) {
        (Some(t), Some(d)) => head_parts.push(format!("{t} \u{00b7} {d}")),
        (Some(t), None) => head_parts.push(t),
        (None, Some(d)) => head_parts.push(d),
        (None, None) => {}
    }

    if let Some(ref city) = input.city {
        let c = fmt_field(city);
        if !c.is_empty() {
            head_parts.push(c);
        }
    }
    if let Some(ref tz) = input.time_zone {
        let z = sanitize_header_text(tz);
        if !z.is_empty() {
            head_parts.push(z);
        }
    }
    if let Some(ref hhmm) = input.local_time_hhmm {
        let h = sanitize_header_text(hhmm);
        if !h.is_empty() {
            head_parts.push(format!("local time {h}"));
        }
    }

    let mut clauses: Vec<String> = Vec::new();
    if !head_parts.is_empty() {
        clauses.push(format!("Owner: {}", head_parts.join(", ")));
    }

    if let Some(ref oh) = input.online_hours {
        let mut win_parts = Vec::new();
        if let Some(wd) = oh.weekdays {
            win_parts.push(format!("weekdays {}", wd.format_hhmm_range()));
        }
        if include_weekend_hours && let Some(we) = oh.weekends {
            win_parts.push(format!("weekends {}", we.format_hhmm_range()));
        }
        if !win_parts.is_empty() {
            clauses.push(format!("usually online: {}", win_parts.join(", ")));
        }
    }

    if focus_count > 0 && !input.current_focus.is_empty() {
        let items: Vec<String> = input
            .current_focus
            .iter()
            .take(focus_count)
            .map(|f| match focus_clip {
                Some(n) => clip_chars_ellipsis(f, n),
                None => sanitize_header_text(f),
            })
            .filter(|s| !s.is_empty())
            .collect();
        if !items.is_empty() {
            clauses.push(format!("current focus: {}", items.join(", ")));
        }
    }

    if lang_mode > 0 && !input.languages.is_empty() {
        let items: Vec<String> = input
            .languages
            .iter()
            .filter_map(|l| {
                let code = sanitize_header_text(&l.code);
                if code.is_empty() {
                    return None;
                }
                if lang_mode >= 2 {
                    Some(format!("{code} {}%", l.share_pct))
                } else {
                    Some(code)
                }
            })
            .collect();
        if !items.is_empty() {
            clauses.push(format!("languages: {}", items.join(", ")));
        }
    }

    if clauses.is_empty() {
        return String::new();
    }
    format!("{}.", clauses.join("; "))
}

/// Assembles the deterministic Bot prompt header cleanly within [`PROFILE_HEADER_MAX_CHARS`],
/// returning `None` when nothing meaningful is populated yet.
pub fn assemble_profile_header(input: &ProfileHeaderInput) -> Option<String> {
    let has_content = input
        .name
        .as_deref()
        .is_some_and(|s| !sanitize_header_text(s).is_empty())
        || input
            .title
            .as_deref()
            .is_some_and(|s| !sanitize_header_text(s).is_empty())
        || !input.department_chain.is_empty()
        || input
            .city
            .as_deref()
            .is_some_and(|s| !sanitize_header_text(s).is_empty())
        || input
            .online_hours
            .as_ref()
            .is_some_and(|o| o.weekdays.is_some() || o.weekends.is_some())
        || !input.current_focus.is_empty()
        || !input.languages.is_empty()
        || input.time_zone.is_some();
    if !has_content {
        return None;
    }

    let max_focus = input.current_focus.len().min(PROFILE_HEADER_FOCUS_MAX);
    // Ordered shrink ladder: keep core identity + tz + weekday online hours intact as long as possible.
    let mut candidates: Vec<String> = Vec::new();
    candidates.push(render_header_candidate(
        input, false, None, true, max_focus, None, 2,
    ));
    candidates.push(render_header_candidate(
        input,
        false,
        None,
        true,
        max_focus,
        Some(PROFILE_HEADER_FOCUS_ITEM_MAX_CHARS),
        1,
    ));
    candidates.push(render_header_candidate(
        input,
        false,
        None,
        true,
        max_focus,
        Some(PROFILE_HEADER_FOCUS_ITEM_MAX_CHARS),
        0,
    ));
    for fc in (1..=max_focus).rev() {
        candidates.push(render_header_candidate(
            input,
            false,
            None,
            true,
            fc,
            Some(PROFILE_HEADER_FOCUS_ITEM_MAX_CHARS),
            0,
        ));
    }
    candidates.push(render_header_candidate(
        input, false, None, true, 0, None, 0,
    ));
    candidates.push(render_header_candidate(input, true, None, true, 0, None, 0));
    candidates.push(render_header_candidate(
        input, true, None, false, 0, None, 0,
    ));
    candidates.push(render_header_candidate(
        input,
        true,
        Some(PROFILE_HEADER_FIELD_CLIP_CHARS),
        false,
        0,
        None,
        0,
    ));

    for cand in candidates {
        if !cand.is_empty() && cand.chars().count() <= PROFILE_HEADER_MAX_CHARS {
            return Some(cand);
        }
    }

    let fallback = render_header_candidate(
        input,
        true,
        Some(PROFILE_HEADER_FIELD_CLIP_CHARS),
        false,
        0,
        None,
        0,
    );
    if fallback.is_empty() {
        return None;
    }
    let mut clipped: String = fallback
        .chars()
        .take(PROFILE_HEADER_MAX_CHARS.saturating_sub(1))
        .collect();
    clipped.push('.');
    Some(clipped)
}

// ---------------------------------------------------------------------------------------------
// Fact resolution & profile loading

struct ResolvedFields {
    identity: DirectoryIdentityRow,
    has_any_owner_data: bool,
    name: ProfileTextField,
    title: ProfileTextField,
    department: ProfileDeptChainField,
    manager: ProfileTextField,
    work_location: ProfileLocationField,
    online_hours: ProfileOnlineHoursView,
    languages: ProfileLanguagesView,
    recent_results: ProfileRecentResultsView,
    help_with: Vec<String>,
    interests: Vec<String>,
}

fn is_digest_conv_excluded(
    r: &mut impl Read,
    ws: &str,
    exclusions: &HashSet<(ProfileSourceKind, String)>,
    conv: &str,
) -> ApiResult<bool> {
    let conv = conv.trim();
    if let Some(space_id) = conv.strip_prefix("space:") {
        let space_id = space_id.trim();
        return Ok(!space_id.is_empty()
            && exclusions.contains(&(ProfileSourceKind::ChannelSpace, space_id.to_owned())));
    }
    if let Some(thread_id) = conv.strip_prefix("mail_thread:") {
        let thread_id = thread_id.trim();
        if thread_id.is_empty() {
            return Ok(false);
        }
        if exclusions.contains(&(ProfileSourceKind::MailConnection, thread_id.to_owned())) {
            return Ok(true);
        }
        if let Some(conn_id) = mail_thread_connection_id(r, ws, thread_id)? {
            return Ok(exclusions.contains(&(ProfileSourceKind::MailConnection, conn_id)));
        }
        return Ok(false);
    }
    if conv == "steve" || conv.starts_with("steve:") {
        return Ok(exclusions.contains(&(
            ProfileSourceKind::SteveChat,
            steve_store::profile::STEVE_CHAT_SOURCE_ID.to_owned(),
        )));
    }
    Ok(false)
}

pub(crate) fn is_origin_excluded(
    r: &mut impl Read,
    ws: &str,
    exclusions: &HashSet<(ProfileSourceKind, String)>,
    origin_kind: &str,
    origin_id: &str,
    origin_label: Option<&str>,
) -> ApiResult<bool> {
    if exclusions.is_empty() {
        return Ok(false);
    }
    match origin_kind {
        "space" | "channel_space" => {
            Ok(exclusions.contains(&(ProfileSourceKind::ChannelSpace, origin_id.to_owned())))
        }
        "chat" | "steve_chat" => Ok(exclusions.contains(&(
            ProfileSourceKind::SteveChat,
            steve_store::profile::STEVE_CHAT_SOURCE_ID.to_owned(),
        ))),
        "mail" | "mail_connection" | "mail_thread" => {
            if exclusions.contains(&(ProfileSourceKind::MailConnection, origin_id.to_owned())) {
                return Ok(true);
            }
            if let Some(conn_id) = mail_thread_connection_id(r, ws, origin_id)? {
                return Ok(exclusions.contains(&(ProfileSourceKind::MailConnection, conn_id)));
            }
            Ok(false)
        }
        "channel_draft" => {
            if let Some(space_id) = chan_message_space_id(r, ws, origin_id)? {
                return Ok(exclusions.contains(&(ProfileSourceKind::ChannelSpace, space_id)));
            }
            Ok(false)
        }
        "mail_draft" => {
            if let Some(conn_id) = mail_draft_connection_id(r, ws, origin_id)? {
                return Ok(exclusions.contains(&(ProfileSourceKind::MailConnection, conn_id)));
            }
            Ok(false)
        }
        "digest" => {
            if let Some(label) = origin_label.map(str::trim).filter(|l| !l.is_empty())
                && (label.starts_with("space:")
                    || label.starts_with("mail_thread:")
                    || label == "steve"
                    || label.starts_with("steve:"))
            {
                return is_digest_conv_excluded(r, ws, exclusions, label);
            }
            if let Some(conv) = digest_packet_conv(r, ws, origin_id)? {
                return is_digest_conv_excluded(r, ws, exclusions, &conv);
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

pub(crate) fn is_origin_excluded_for_user(
    r: &mut impl Read,
    ws: &str,
    user_id: &str,
    origin_kind: &str,
    origin_id: &str,
    origin_label: Option<&str>,
) -> ApiResult<bool> {
    let rows = ProfileSourceExclusions(r).list_for_user(ws, user_id)?;
    if rows.is_empty() {
        return Ok(false);
    }
    let exclusions: HashSet<(ProfileSourceKind, String)> = rows.into_iter().collect();
    is_origin_excluded(r, ws, &exclusions, origin_kind, origin_id, origin_label)
}

fn parse_fact_json<T: serde::de::DeserializeOwned>(row: &ProfileFactRow) -> Option<T> {
    serde_json::from_str::<T>(&row.value_json).ok()
}

fn parse_dept_chain_str(raw: &str) -> Vec<String> {
    raw.split(['/', '>', '|'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn resolve_fields(
    r: &mut impl Read,
    ws: &str,
    user_id: &str,
) -> ApiResult<(ResolvedFields, Zone, Vec<ProfileFocusItem>)> {
    let identity = query_directory_identity(r, ws, user_id)?;
    let zone = Zone::for_user(r, ws, Some(user_id))?;
    let rows = ProfileFacts(r).list_for_user(ws, user_id)?;
    let mut by_key: HashMap<ProfileFactKey, ProfileFactRow> = HashMap::new();
    for row in rows {
        by_key.insert(row.field, row);
    }

    let dir_name = identity
        .party_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            (!identity.user_name.trim().is_empty()).then(|| identity.user_name.trim().to_owned())
        });
    let ov_name = by_key.get(&ProfileFactKey::OverrideName);
    let name_ov = ov_name.and_then(parse_fact_json::<String>);
    let name = ProfileTextField {
        value: name_ov.clone().or_else(|| dir_name.clone()),
        directory_value: dir_name,
        origin: ov_name.map(|row| row.origin_class).or_else(|| {
            identity
                .directory_source_label
                .as_ref()
                .map(|_| ProfileFactOrigin::DirectorySync)
        }),
        overridden: name_ov.is_some(),
        source_label: identity.directory_source_label.clone(),
        updated_at: ov_name.map(|row| row.updated_at),
    };

    let ov_title = by_key.get(&ProfileFactKey::OverrideTitle);
    let title_ov = ov_title.and_then(parse_fact_json::<String>);
    let title = ProfileTextField {
        value: title_ov.clone().or_else(|| identity.title.clone()),
        directory_value: identity.title.clone(),
        origin: ov_title.map(|row| row.origin_class).or_else(|| {
            identity
                .title
                .as_ref()
                .map(|_| ProfileFactOrigin::DirectorySync)
        }),
        overridden: title_ov.is_some(),
        source_label: identity.directory_source_label.clone(),
        updated_at: ov_title.map(|row| row.updated_at),
    };

    let dir_dept_row = by_key.get(&ProfileFactKey::DirectoryDepartmentChain);
    let dir_chain = dir_dept_row
        .and_then(parse_fact_json::<Vec<String>>)
        .filter(|c| !c.is_empty())
        .or_else(|| {
            identity
                .works_at_dept
                .as_deref()
                .map(parse_dept_chain_str)
                .filter(|c| !c.is_empty())
        })
        .unwrap_or_default();
    let ov_dept = by_key.get(&ProfileFactKey::OverrideDepartmentChain);
    let dept_ov = ov_dept.and_then(parse_fact_json::<Vec<String>>);
    let department = ProfileDeptChainField {
        chain: dept_ov.clone().unwrap_or_else(|| dir_chain.clone()),
        directory_chain: dir_chain.clone(),
        origin: ov_dept
            .map(|row| row.origin_class)
            .or_else(|| (!dir_chain.is_empty()).then_some(ProfileFactOrigin::DirectorySync)),
        overridden: dept_ov.is_some(),
        source_label: identity.directory_source_label.clone(),
        updated_at: ov_dept.or(dir_dept_row).map(|row| row.updated_at),
    };

    let dir_mgr_row = by_key.get(&ProfileFactKey::DirectoryManager);
    let dir_mgr = dir_mgr_row
        .and_then(parse_fact_json::<String>)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| identity.reports_to_name.clone());
    let ov_mgr = by_key.get(&ProfileFactKey::OverrideManager);
    let mgr_ov = ov_mgr.and_then(parse_fact_json::<String>);
    let manager = ProfileTextField {
        value: mgr_ov.clone().or_else(|| dir_mgr.clone()),
        directory_value: dir_mgr.clone(),
        origin: ov_mgr
            .map(|row| row.origin_class)
            .or_else(|| dir_mgr.as_ref().map(|_| ProfileFactOrigin::DirectorySync)),
        overridden: mgr_ov.is_some(),
        source_label: identity.directory_source_label.clone(),
        updated_at: ov_mgr.or(dir_mgr_row).map(|row| row.updated_at),
    };

    let dir_loc_row = by_key.get(&ProfileFactKey::DirectoryWorkLocation);
    let dir_loc = dir_loc_row
        .and_then(parse_fact_json::<ProfileWorkLocation>)
        .filter(|l| !l.is_empty());
    let ov_loc = by_key.get(&ProfileFactKey::OverrideWorkLocation);
    let loc_ov = ov_loc
        .and_then(parse_fact_json::<ProfileWorkLocation>)
        .filter(|l| !l.is_empty());
    let work_location = ProfileLocationField {
        value: loc_ov.clone().or_else(|| dir_loc.clone()),
        directory_value: dir_loc.clone(),
        origin: ov_loc
            .map(|row| row.origin_class)
            .or_else(|| dir_loc.as_ref().map(|_| ProfileFactOrigin::DirectorySync)),
        overridden: loc_ov.is_some(),
        directory_provides_location: identity.directory_provides_work_location,
        source_label: identity.directory_source_label.clone(),
        updated_at: ov_loc.or(dir_loc_row).map(|row| row.updated_at),
    };

    let oh_row = by_key.get(&ProfileFactKey::OnlineHours);
    let oh_windows = oh_row.and_then(parse_fact_json::<WeeklyWindows>);
    let oh_overridden =
        oh_row.is_some_and(|row| row.origin_class == ProfileFactOrigin::OwnerExplicit);
    let oh_sample_days = oh_row
        .map(|row| {
            row.sample_days
                .max(oh_windows.as_ref().map_or(0, |w| w.total_active_days))
        })
        .unwrap_or(0);
    let oh_status = if oh_overridden {
        ProfileOnlineHoursStatus::OwnerOverride
    } else if oh_windows
        .as_ref()
        .is_some_and(|w| w.weekdays.is_some() || w.weekends.is_some())
    {
        ProfileOnlineHoursStatus::Available
    } else {
        ProfileOnlineHoursStatus::NotEnoughData
    };
    let online_hours = ProfileOnlineHoursView {
        status: oh_status,
        windows: oh_windows,
        origin: oh_row.map(|row| row.origin_class),
        overridden: oh_overridden,
        sample_days: oh_sample_days,
        min_active_days: ONLINE_HOURS_MIN_ACTIVE_DAYS as u32,
        window_days: ONLINE_HOURS_WINDOW_DAYS as u32,
        computed_at: oh_row.map(|row| row.computed_at),
    };

    let lang_row = by_key.get(&ProfileFactKey::Languages);
    let lang_shares = lang_row
        .and_then(parse_fact_json::<Vec<LangShare>>)
        .unwrap_or_default();
    let languages = ProfileLanguagesView {
        shares: lang_shares,
        origin: lang_row.map(|row| row.origin_class),
        overridden: lang_row
            .is_some_and(|row| row.origin_class == ProfileFactOrigin::OwnerExplicit),
        sample_days: lang_row.map_or(0, |row| row.sample_days),
        computed_at: lang_row.map(|row| row.computed_at),
    };

    let res_row = by_key.get(&ProfileFactKey::RecentResults);
    let res_items = res_row
        .and_then(parse_fact_json::<Vec<ProfileRecentResultItem>>)
        .unwrap_or_default();
    let recent_results = ProfileRecentResultsView {
        items: res_items,
        computed_at: res_row.map(|row| row.computed_at),
        window_days: PROFILE_RECENT_RESULTS_WINDOW_DAYS as u32,
    };

    let help_with = by_key
        .get(&ProfileFactKey::OwnerHelpWith)
        .and_then(parse_fact_json::<Vec<String>>)
        .unwrap_or_default();
    let interests = by_key
        .get(&ProfileFactKey::OwnerInterests)
        .and_then(parse_fact_json::<Vec<String>>)
        .unwrap_or_default();

    let has_any_owner_data = identity.title.is_some()
        || identity.works_at_dept.is_some()
        || identity.reports_to_name.is_some()
        || name.overridden
        || title.value.is_some()
        || !department.chain.is_empty()
        || manager.value.is_some()
        || work_location.value.as_ref().is_some_and(|l| !l.is_empty())
        || online_hours.status != ProfileOnlineHoursStatus::NotEnoughData
        || !languages.shares.is_empty()
        || !recent_results.items.is_empty()
        || !help_with.is_empty()
        || !interests.is_empty();

    Ok((
        ResolvedFields {
            identity,
            has_any_owner_data,
            name,
            title,
            department,
            manager,
            work_location,
            online_hours,
            languages,
            recent_results,
            help_with,
            interests,
        },
        zone,
        Vec::new(),
    ))
}

fn build_header_input(
    fields: &ResolvedFields,
    zone: Zone,
    focus: &[ProfileFocusItem],
    now_ms: i64,
    only_when_populated: bool,
) -> ProfileHeaderInput {
    let tz_configured = zone.from == ZoneFrom::User;
    let has_specific_profile = fields.has_any_owner_data
        || fields.title.value.is_some()
        || !fields.department.chain.is_empty()
        || fields
            .work_location
            .value
            .as_ref()
            .and_then(ProfileWorkLocation::display_city)
            .is_some()
        || fields.online_hours.status != ProfileOnlineHoursStatus::NotEnoughData
        || !fields.languages.shares.is_empty()
        || !focus.is_empty();

    if only_when_populated && !has_specific_profile && !tz_configured {
        return ProfileHeaderInput::default();
    }

    let online_hours = if fields.online_hours.status == ProfileOnlineHoursStatus::NotEnoughData {
        None
    } else {
        fields.online_hours.windows.clone()
    };
    let local_time_hhmm = zone
        .local(now_ms)
        .map(|dt| format!("{:02}:{:02}", dt.hour(), dt.minute()));

    ProfileHeaderInput {
        name: fields.name.value.clone(),
        title: fields.title.value.clone(),
        department_chain: fields.department.chain.clone(),
        city: fields
            .work_location
            .value
            .as_ref()
            .and_then(ProfileWorkLocation::display_city)
            .map(str::to_owned),
        time_zone: Some(zone.name().to_owned()),
        local_time_hhmm,
        online_hours,
        current_focus: focus
            .iter()
            .take(PROFILE_HEADER_FOCUS_MAX)
            .map(|f| f.title.clone())
            .collect(),
        languages: fields.languages.shares.clone(),
    }
}

/// Strictly read-only prompt header builder used on Bot prompt paths (`owner_personal_mems` and
/// `chat_context`). Records `steve_profile_header_chars` whenever a header is emitted.
pub fn build_prompt_header(
    r: &mut R<'_>,
    ws: &str,
    user_id: &str,
    now_ms: i64,
) -> ApiResult<Option<String>> {
    let (fields, zone, _) = resolve_fields(r, ws, user_id)?;
    let focus = query_current_focus(
        r,
        ws,
        user_id,
        now_ms - RECENT_FOCUS_WINDOW_DAYS * DAY_MS,
        PROFILE_HEADER_FOCUS_MAX,
    )?;
    let header_input = build_header_input(&fields, zone, &focus, now_ms, true);
    let header = assemble_profile_header(&header_input);
    if let Some(ref h) = header {
        metrics::histogram!("steve_profile_header_chars").record(h.chars().count() as f64);
    }
    Ok(header)
}

/// Locates the workspace's active memory folder source holding `me.md` (or the default unpaused
/// `role = memory` folder source if `me.md` has not been created yet).
pub fn find_me_memory_source(r: &mut impl Read, ws: &str) -> ApiResult<Option<SourceRow>> {
    let rel_path = memory_file::target_rel_path(ME_SUBJECT_TYPE, ME_SUBJECT_ID);
    let sources: Vec<SourceRow> = Documents(r)
        .memory_folder_sources(ws)?
        .into_iter()
        .filter(|s| !s.paused && s.role == SourceRole::Memory)
        .collect();
    for src in &sources {
        if Documents(r).doc_by_ref(&src.id, &rel_path)?.is_some()
            || !MemoryEntries(r)
                .active_by_source_path(&src.id, &rel_path)?
                .is_empty()
        {
            return Ok(Some(src.clone()));
        }
    }
    Ok(sources.into_iter().next())
}

fn rev_to_profile_item(rev: &MemoryRevisionRow) -> ProfileRevisionItem {
    ProfileRevisionItem {
        id: rev.id.clone(),
        entry_id: rev.entry_id.clone(),
        op: rev.op.code().to_owned(),
        status: rev.status.code().to_owned(),
        actor: rev.actor.clone(),
        before_block: (!rev.before_block.is_empty()).then(|| rev.before_block.clone()),
        after_block: (!rev.after_block.is_empty()).then(|| rev.after_block.clone()),
        reason: (!rev.reason.is_empty()).then(|| rev.reason.clone()),
        created_at: rev.created_at,
    }
}

fn load_me_profile_lines(
    r: &mut impl Read,
    ws: &str,
) -> ApiResult<(
    Vec<ProfileSynthesizedLine>,
    Vec<ProfileSynthesizedLine>,
    Vec<ProfileSynthesizedLine>,
)> {
    let Some(src) = find_me_memory_source(r, ws)? else {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    };
    let rel_path = memory_file::target_rel_path(ME_SUBJECT_TYPE, ME_SUBJECT_ID);
    let entries = MemoryEntries(r).active_by_source_path(&src.id, &rel_path)?;
    let entry_ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    let evidences = MemoryEvidences(r).list_for_entries(&entry_ids)?;
    let revisions = MemoryRevisions(r).list_for_file(&src.id, &rel_path, 200)?;

    let mut ev_by_entry: HashMap<&str, Vec<ProfileEvidenceItem>> = HashMap::new();
    for ev in &evidences {
        let label = if !ev.origin_label.trim().is_empty() {
            ev.origin_label.clone()
        } else {
            ev.origin_id.clone()
        };
        ev_by_entry
            .entry(ev.entry_id.as_str())
            .or_default()
            .push(ProfileEvidenceItem {
                id: ev.id.clone(),
                source_kind: ev.origin_kind.clone(),
                source_ref: label,
                excerpt: (!ev.rationale.trim().is_empty()).then(|| ev.rationale.clone()),
                observed_at: ev.created_at,
            });
    }

    let mut who_i_am = Vec::new();
    let mut how_i_communicate = Vec::new();
    let mut rules = Vec::new();

    for entry in entries {
        let section = match entry.kind {
            MemoryKind::Overview => ProfileLineSection::Overview,
            MemoryKind::Preference => ProfileLineSection::Preference,
            MemoryKind::Rule => ProfileLineSection::Rule,
            _ => continue,
        };
        let text = match Chunks(r).disclosure(ws, "memory_entry", &entry.id, 0)? {
            Some((t, _, _)) if !t.trim().is_empty() => t,
            _ => memory_file::read_entry_text_from_disk(r, &entry)?.unwrap_or_default(),
        };
        if text.trim().is_empty() {
            continue;
        }
        let line_ev = ev_by_entry.remove(entry.id.as_str()).unwrap_or_default();
        let last_evidence_at = line_ev.iter().map(|e| e.observed_at).max();
        let evidence_count = (line_ev.len() as u32).max(entry.episode_count.max(0) as u32);
        let status = if entry.confidence_tier == steve_store::knowledge::ConfidenceTier::Provisional
        {
            "provisional".to_owned()
        } else {
            entry.status.code().to_owned()
        };

        let mut pending_proposals = Vec::new();
        let mut recent_revisions = Vec::new();
        for rev in &revisions {
            let matches_entry = rev.entry_id.as_deref() == Some(entry.id.as_str())
                || (section == ProfileLineSection::Overview
                    && rev.entry_id.is_none()
                    && rev.op == RevisionOp::OverviewRefresh);
            if !matches_entry {
                continue;
            }
            let item = rev_to_profile_item(rev);
            if rev.status == RevisionStatus::Proposed {
                pending_proposals.push(item);
            } else if recent_revisions.len() < RECENT_REVISIONS_PER_LINE {
                recent_revisions.push(item);
            }
        }

        let line = ProfileSynthesizedLine {
            id: entry.id,
            section,
            text,
            status,
            origin_class: entry.origin_class.code().to_owned(),
            pinned: entry.pinned,
            evidence_count,
            last_evidence_at,
            evidence: line_ev,
            pending_proposals,
            recent_revisions,
            updated_at: entry.updated_at,
        };
        match section {
            ProfileLineSection::Overview => who_i_am.push(line),
            ProfileLineSection::Preference => how_i_communicate.push(line),
            ProfileLineSection::Rule => rules.push(line),
        }
    }

    Ok((who_i_am, how_i_communicate, rules))
}

/// Strictly read-only profile loader backing `GET /api/me/profile`.
pub fn load_private_profile_view(
    r: &mut R<'_>,
    ws: &str,
    user_id: &str,
    can_edit_memory: bool,
    now_ms: i64,
) -> ApiResult<PrivateProfileView> {
    let (fields, zone, _) = resolve_fields(r, ws, user_id)?;
    let exclusions: HashSet<(ProfileSourceKind, String)> = ProfileSourceExclusions(r)
        .list_for_user(ws, user_id)?
        .into_iter()
        .collect();
    let data_sources: Vec<ProfileDataSourceView> = list_profile_data_sources(
        r,
        ws,
        user_id,
        now_ms - ONLINE_HOURS_WINDOW_DAYS * DAY_MS,
        now_ms,
        &exclusions,
    )?;
    let current_focus = query_current_focus(
        r,
        ws,
        user_id,
        now_ms - RECENT_FOCUS_WINDOW_DAYS * DAY_MS,
        PROFILE_CURRENT_FOCUS_MAX,
    )?;

    let (who_i_am, how_i_communicate, rules) = if can_edit_memory {
        load_me_profile_lines(r, ws)?
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };

    let header_input = build_header_input(&fields, zone, &current_focus, now_ms, true);
    let prompt_header_preview = assemble_profile_header(&header_input);
    let prompt_header_chars = prompt_header_preview
        .as_ref()
        .map_or(0, |h| h.chars().count() as u32);
    let local_time = zone
        .local(now_ms)
        .map(|dt| format!("{:02}:{:02}", dt.hour(), dt.minute()))
        .unwrap_or_default();

    Ok(PrivateProfileView {
        user_id: user_id.to_owned(),
        has_directory_plugin: fields.identity.has_directory_plugin,
        name: fields.name,
        title: fields.title,
        department: fields.department,
        manager: fields.manager,
        work_location: fields.work_location,
        timezone: ProfileTimezoneField {
            iana: zone.name().to_owned(),
            configured: zone.from == ZoneFrom::User,
            local_time,
        },
        online_hours: fields.online_hours,
        languages: fields.languages,
        who_i_am,
        how_i_communicate,
        rules,
        can_edit_memory,
        current_focus,
        recent_results: fields.recent_results,
        help_with: fields.help_with,
        interests: fields.interests,
        data_sources,
        prompt_header_preview,
        prompt_header_chars,
        prompt_header_max_chars: PROFILE_HEADER_MAX_CHARS as u32,
    })
}

/// Refreshes deterministic computed facts (`online_hours`, `languages`, `recent_results`) for one
/// member: reads activity outside any write transaction, computes in memory, then persists with
/// `upsert_if_not_owner_explicit` so owner overrides stay intact. Returns the number of rows written
/// or updated.
pub fn refresh_member_profile_facts(
    store: &Store,
    ws: &str,
    user_id: &str,
    now_ms: i64,
) -> ApiResult<u32> {
    let started = Instant::now();
    let activity_since = now_ms - ONLINE_HOURS_WINDOW_DAYS * DAY_MS;
    let results_since = now_ms - PROFILE_RECENT_RESULTS_WINDOW_DAYS * DAY_MS;

    let (zone, events, recent_results) = store.read(|r| {
        let exclusions: HashSet<(ProfileSourceKind, String)> = ProfileSourceExclusions(r)
            .list_for_user(ws, user_id)?
            .into_iter()
            .collect();
        let zone = Zone::for_user(r, ws, Some(user_id))?;
        let events = activity_events_since(r, ws, user_id, activity_since, now_ms, &exclusions)?;
        let recent_results =
            query_recent_results(r, ws, user_id, results_since, PROFILE_RECENT_RESULTS_MAX)?;
        Ok::<_, ApiError>((zone, events, recent_results))
    })?;

    let online_hours = compute_online_hours(&events, zone);
    let (languages, lang_days) = compute_languages(&events, zone);

    let oh_json = serde_json::to_string(&online_hours)
        .map_err(|e| ApiError::Internal(format!("serialize online_hours: {e}")))?;
    let lang_json = serde_json::to_string(&languages)
        .map_err(|e| ApiError::Internal(format!("serialize languages: {e}")))?;
    let results_json = serde_json::to_string(&recent_results)
        .map_err(|e| ApiError::Internal(format!("serialize recent_results: {e}")))?;

    let updated = store.write(|w| {
        let mut count = 0u32;
        if ProfileFacts(w).upsert_if_not_owner_explicit(&ProfileFactRow {
            workspace_id: ws.to_owned(),
            user_id: user_id.to_owned(),
            field: ProfileFactKey::OnlineHours,
            origin_class: ProfileFactOrigin::Computed,
            value_json: oh_json,
            computed_at: now_ms,
            sample_days: online_hours.total_active_days,
            updated_at: now_ms,
        })? {
            count += 1;
            metrics::counter!(
                "steve_profile_field_updates_total",
                "class" => ProfileFieldClass::Computed.as_str(),
                "writer" => ProfileFieldWriter::ComputeJob.as_str(),
            )
            .increment(1);
        }

        if ProfileFacts(w).upsert_if_not_owner_explicit(&ProfileFactRow {
            workspace_id: ws.to_owned(),
            user_id: user_id.to_owned(),
            field: ProfileFactKey::Languages,
            origin_class: ProfileFactOrigin::Computed,
            value_json: lang_json,
            computed_at: now_ms,
            sample_days: lang_days,
            updated_at: now_ms,
        })? {
            count += 1;
            metrics::counter!(
                "steve_profile_field_updates_total",
                "class" => ProfileFieldClass::Computed.as_str(),
                "writer" => ProfileFieldWriter::ComputeJob.as_str(),
            )
            .increment(1);
        }

        if ProfileFacts(w).upsert_if_not_owner_explicit(&ProfileFactRow {
            workspace_id: ws.to_owned(),
            user_id: user_id.to_owned(),
            field: ProfileFactKey::RecentResults,
            origin_class: ProfileFactOrigin::Computed,
            value_json: results_json,
            computed_at: now_ms,
            sample_days: recent_results.len() as u32,
            updated_at: now_ms,
        })? {
            count += 1;
            metrics::counter!(
                "steve_profile_field_updates_total",
                "class" => ProfileFieldClass::Derived.as_str(),
                "writer" => ProfileFieldWriter::ComputeJob.as_str(),
            )
            .increment(1);
        }

        Ok::<_, ApiError>(count)
    })?;

    metrics::histogram!("steve_profile_facts_compute_seconds")
        .record(started.elapsed().as_secs_f64());
    Ok(updated)
}

/// Returns the oldest-computed threshold epoch ms beyond which periodic profile facts should be
/// refreshed (7 days).
pub const fn profile_facts_stale_before(now_ms: i64) -> i64 {
    now_ms - PROFILE_FACTS_REFRESH_INTERVAL_DAYS * DAY_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> i64 {
        let dt = chrono::NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, min, 0)
            .unwrap();
        dt.and_utc().timestamp_millis()
    }

    fn utc_zone() -> Zone {
        Zone::new("UTC".parse().expect("UTC zone"))
    }

    fn mk_event(ts: i64, text: Option<&str>) -> ProfileActivityEvent {
        ProfileActivityEvent {
            timestamp_ms: ts,
            text: text.map(str::to_owned),
            source_kind: ProfileSourceKind::SteveChat,
            source_id: "steve_chat".to_owned(),
        }
    }

    #[test]
    fn online_hours_requires_min_ten_active_days_and_trims_stray_outliers() {
        let zone = utc_zone();

        // 9 active weekdays -> must report None ("not enough data").
        let mut nine_days = Vec::new();
        for d in 2..=6 {
            nine_days.push(mk_event(utc_ms(2026, 11, d, 10, 0), None));
        }
        for d in 9..=12 {
            nine_days.push(mk_event(utc_ms(2026, 11, d, 10, 0), None));
        }
        let w9 = compute_online_hours(&nine_days, zone);
        assert_eq!(w9.total_active_days, 9);
        assert_eq!(w9.weekdays, None);
        assert_eq!(w9.weekends, None);

        // 20 weekdays: 10 distinct active minutes per day (09:30..=18:30 hourly = 10 marks/day),
        // plus one stray early 04:00 and one stray late 23:50 on a single day, plus a 100-message
        // burst inside minute 09:30 on day 1 (deduped to 1 mark!).
        let mut twenty_days = Vec::new();
        for week in 0..4 {
            let mon = 2 + week * 7;
            for offset in 0..5u32 {
                let day = mon + offset;
                for hr in 9..=18u32 {
                    let min = if hr == 9 { 30 } else { 0 };
                    twenty_days.push(mk_event(utc_ms(2026, 11, day, hr, min), None));
                }
            }
        }
        // Duplicate burst at exact same local (date, minute).
        for _ in 0..100 {
            twenty_days.push(mk_event(utc_ms(2026, 11, 2, 9, 30), None));
        }
        // Stray 04:00 and 23:50 on one day.
        twenty_days.push(mk_event(utc_ms(2026, 11, 3, 4, 0), None));
        twenty_days.push(mk_event(utc_ms(2026, 11, 3, 23, 50), None));

        // Add 2 active weekend days so weekends window also populates separately.
        twenty_days.push(mk_event(utc_ms(2026, 11, 7, 11, 0), None));
        twenty_days.push(mk_event(utc_ms(2026, 11, 8, 15, 30), None));

        let w20 = compute_online_hours(&twenty_days, zone);
        assert_eq!(w20.weekday_active_days, 20);
        assert_eq!(w20.weekend_active_days, 2);
        assert_eq!(w20.total_active_days, 22);
        let wd = w20.weekdays.expect("weekday window");
        // Total weekday marks = 200 (09:30..18:00) + 2 outliers = 202.
        // p10 rank = ceil(202 * 0.10) = 21 -> first minute >= 21 is 10:00 (excluding 04:00 outlier + 20 of 09:30 -> wait 1+20 = 21 is 09:30!).
        // p90 rank = ceil(202 * 0.90) = 182 -> excludes 18:00 and 23:50!
        assert!(wd.start_minute >= 9 * 60 + 30 && wd.start_minute <= 10 * 60);
        assert!(wd.end_minute >= 17 * 60 && wd.end_minute <= 18 * 60);
        assert_eq!(
            w20.weekends,
            Some(DayWindow {
                start_minute: 11 * 60,
                end_minute: 15 * 60 + 30,
            })
        );
    }

    #[test]
    fn compute_languages_strips_urls_code_and_filters_small_shares() {
        let zone = utc_zone();
        let ts = utc_ms(2026, 11, 2, 10, 0);
        let events = vec![
            mk_event(ts, Some("请帮我看下这个版本计划")),
            mk_event(ts, Some("今天先确认发布边界和回归测试")),
            mk_event(ts, Some("好的，明天同步接口契约")),
            mk_event(ts, Some("Please review the pull request when free")),
            mk_event(
                ts,
                Some("```rust\nfn main() {}\n``` https://example.com/path @alice"),
            ),
            mk_event(ts, Some("ok")), // < 4 alpha chars -> ignored
        ];
        let (shares, days) = compute_languages(&events, zone);
        assert_eq!(days, 1);
        assert_eq!(shares.len(), 2);
        assert_eq!(shares[0].code, "zh");
        assert_eq!(shares[0].share_pct, 75);
        assert_eq!(shares[1].code, "en");
        assert_eq!(shares[1].share_pct, 25);
    }

    #[test]
    fn header_builder_formats_sanitizes_and_bounds_to_300_chars() {
        let standard = assemble_profile_header(&ProfileHeaderInput {
            name: Some("Alex Rivera".to_owned()),
            title: Some("Staff Engineer".to_owned()),
            department_chain: vec!["Engineering".to_owned(), "Platform".to_owned()],
            city: Some("Zurich".to_owned()),
            time_zone: Some("Europe/Zurich".to_owned()),
            local_time_hhmm: Some("14:30".to_owned()),
            online_hours: Some(WeeklyWindows {
                weekdays: Some(DayWindow {
                    start_minute: 9 * 60 + 30,
                    end_minute: 19 * 60 + 30,
                }),
                weekends: None,
                weekday_active_days: 20,
                weekend_active_days: 0,
                total_active_days: 20,
            }),
            current_focus: vec![
                "Ship v2 directory".to_owned(),
                "Review PR #42".to_owned(),
                "Write RFC".to_owned(),
            ],
            languages: vec![
                LangShare {
                    code: "en".to_owned(),
                    share_pct: 70,
                    message_count: 70,
                },
                LangShare {
                    code: "de".to_owned(),
                    share_pct: 30,
                    message_count: 30,
                },
            ],
        })
        .expect("standard header");
        assert!(standard.chars().count() <= PROFILE_HEADER_MAX_CHARS);
        assert!(standard.starts_with(
            "Owner: Alex Rivera, Staff Engineer \u{00b7} Engineering / Platform, Zurich, Europe/Zurich, local time 14:30; usually online: weekdays 09:30\u{2013}19:30;"
        ));

        // Adversarial 500-char CJK + newline injection must still be <= 300 chars and newline-free,
        // dropping focus/languages first while retaining title, city, time zone, and online hours.
        let long_header = assemble_profile_header(&ProfileHeaderInput {
            name: Some("张\n三\t（平台组负责人）".to_owned()),
            title: Some("资深架构师与平台技术负责人".to_owned()),
            department_chain: vec![
                "研发中心".to_owned(),
                "基础平台与核心基础设施研发部".to_owned(),
                "内核组".to_owned(),
            ],
            city: Some("Shanghai".to_owned()),
            time_zone: Some("Asia/Shanghai".to_owned()),
            local_time_hhmm: Some("19:45".to_owned()),
            online_hours: Some(WeeklyWindows {
                weekdays: Some(DayWindow {
                    start_minute: 9 * 60,
                    end_minute: 19 * 60,
                }),
                weekends: Some(DayWindow {
                    start_minute: 14 * 60,
                    end_minute: 17 * 60,
                }),
                weekday_active_days: 20,
                weekend_active_days: 4,
                total_active_days: 24,
            }),
            current_focus: vec!["一".repeat(120), "二".repeat(120), "三".repeat(120)],
            languages: vec![LangShare {
                code: "zh".to_owned(),
                share_pct: 95,
                message_count: 95,
            }],
        })
        .expect("long header");
        assert!(long_header.chars().count() <= PROFILE_HEADER_MAX_CHARS);
        assert!(!long_header.contains('\n') && !long_header.contains('\r'));
        assert!(long_header.contains("Asia/Shanghai"));
        assert!(long_header.contains("local time 19:45"));
        assert!(long_header.contains("09:00\u{2013}19:00"));
    }

    #[test]
    fn zero_activity_member_keeps_header_empty_after_facts_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("store.sqlite3"), steve_store::NoPublisher).unwrap();
        let now = utc_ms(2026, 12, 1, 10, 0);
        store
            .write(|tx| {
                steve_store::Workspaces(tx).insert("ws1", "WS", now)?;
                steve_store::UserRows(tx).insert(
                    "usr_zero",
                    "ws1",
                    "zero",
                    "Zero User",
                    "owner",
                    now,
                )?;
                steve_store::Members::new(tx).add("ws1", "usr_zero", "owner", now)?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();

        let written = refresh_member_profile_facts(&store, "ws1", "usr_zero", now).unwrap();
        assert_eq!(written, 3);
        let header = store
            .read(|r| build_prompt_header(r, "ws1", "usr_zero", now))
            .unwrap();
        assert_eq!(header, None);
    }
}
