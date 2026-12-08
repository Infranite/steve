//! Shared strongly-typed contracts and named constants for the private owner profile (#1208).
//!
//! No untyped JSON trees appear here: every computed fact, override, evidence item,
//! revision, source toggle, and prompt header is typed end-to-end.

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------------------------
// Named constants and hard bounds (zero bare magic numbers).

/// Maximum character length of the deterministic owner profile header placed first in always-loaded
/// personal context. It is an index inside the `L1_ME_MAX_CHARS = 1500` budget and must leave
/// at least 80% of that budget for rules and communication preferences.
pub const PROFILE_HEADER_MAX_CHARS: usize = 300;

/// Rolling observation window in days used when building online-hour histograms and language mix
/// (`4` weeks smooths out single-week spikes or trips).
pub const ONLINE_HOURS_WINDOW_DAYS: i64 = 28;

/// Minimum number of distinct active days within [`ONLINE_HOURS_WINDOW_DAYS`] required before
/// emitting usual online hours. Below this threshold the window is guesswork, so the profile
/// reports "not enough data" and Bots receive no online-hours clause.
pub const ONLINE_HOURS_MIN_ACTIVE_DAYS: usize = 10;

/// Minimum active days required within an individual weekday/weekend bucket (given
/// `total_active_days >= ONLINE_HOURS_MIN_ACTIVE_DAYS`) before publishing that bucket's window,
/// preventing a single weekend ping in four weeks from synthesizing a full weekend schedule.
pub const ONLINE_HOURS_MIN_BUCKET_ACTIVE_DAYS: usize = 2;

/// Inclusive `(low, high)` percentiles extracted from the per-minute online-activity histogram to
/// drop stray very-early or very-late messages.
pub const ONLINE_HOURS_PERCENTILES: (u8, u8) = (10, 90);

/// Rolling window in days for live "current focus" matters (~1 iteration, matching the morning
/// brief's "this week's goals").
pub const RECENT_FOCUS_WINDOW_DAYS: i64 = 14;

/// Rolling window in days for cached "recent results" highlights.
pub const PROFILE_RECENT_RESULTS_WINDOW_DAYS: i64 = 28;

/// Maximum cached "recent results" items stored and returned in the profile view.
pub const PROFILE_RECENT_RESULTS_MAX: usize = 20;

/// Maximum live "current focus" entries returned in the profile view.
pub const PROFILE_CURRENT_FOCUS_MAX: usize = 12;

/// Maximum "current focus" items listed in the compact Bot prompt header (`<A>, <B>, <C>`).
pub const PROFILE_HEADER_FOCUS_MAX: usize = 3;

/// Maximum character length of each focus title in the Bot prompt header before ellipsis clipping.
pub const PROFILE_HEADER_FOCUS_ITEM_MAX_CHARS: usize = 32;

/// Fallback per-field character ceiling applied during header shrinking when the full header
/// still exceeds [`PROFILE_HEADER_MAX_CHARS`].
pub const PROFILE_HEADER_FIELD_CLIP_CHARS: usize = 24;

/// Minimum alphabetic/script characters required in a message after stripping URLs and code
/// snippets before counting it toward the owner's language mix (skips emoji-only acks).
pub const PROFILE_LANGUAGE_MIN_ALPHA_CHARS: usize = 4;

/// Minimum rounded percentage share required for a language to remain in `Languages`.
pub const PROFILE_LANGUAGE_MIN_SHARE_PCT: u8 = 5;

/// Maximum number of languages retained in `Languages`.
pub const PROFILE_LANGUAGE_MAX_ENTRIES: usize = 5;

/// Weekly cadence in days between background deterministic profile fact recomputations.
pub const PROFILE_FACTS_REFRESH_INTERVAL_DAYS: i64 = 7;

/// Background scheduler sweep interval in seconds for finding members whose profile facts are stale.
pub const PROFILE_FACTS_CHECK_INTERVAL_SECS: u64 = 6 * 3600;

/// Maximum byte length for owner-entered profile text fields (`name`, `title`, `department`,
/// `manager`, `work_location.{city,region,site}`), matching `channel.v2` `MAX_TENANT_NAME_BYTES`.
pub const PROFILE_FIELD_MAX_BYTES: usize = 128;

/// Maximum byte length for [`ProfileWorkLocation::country_code`], matching `channel.v2`.
pub const PROFILE_COUNTRY_CODE_MAX_BYTES: usize = 8;

/// Maximum depth for owner-overridden department chains.
pub const PROFILE_DEPT_CHAIN_MAX_DEPTH: usize = 8;

/// Maximum number of owner-written entries in `help_with` or `interests`.
pub const PROFILE_OWNER_LINES_MAX: usize = 20;

/// Maximum character length per entry in `help_with` or `interests`.
pub const PROFILE_OWNER_LINE_MAX_CHARS: usize = 200;

/// Maximum character length of a single owner-edited/written line inside `me.md`.
pub const PROFILE_SYNTHESIZED_LINE_MAX_CHARS: usize = 1_000;

/// Total minutes in a local civil day (`24 * 60`).
pub const MINUTES_PER_DAY: u16 = 1_440;

// ---------------------------------------------------------------------------------------------
// Metric label enums (typed label contracts — zero ad-hoc string literals).

/// Semantic class recorded on `steve_profile_field_updates_total{class, writer}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileFieldClass {
    Deterministic,
    Computed,
    Synthesized,
    Derived,
    OwnerWritten,
}

impl ProfileFieldClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::Computed => "computed",
            Self::Synthesized => "synthesized",
            Self::Derived => "derived",
            Self::OwnerWritten => "owner_written",
        }
    }
}

/// Writer identity recorded on `steve_profile_field_updates_total{class, writer}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileFieldWriter {
    DirectorySync,
    ComputeJob,
    Synthesis,
    Owner,
}

impl ProfileFieldWriter {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectorySync => "directory_sync",
            Self::ComputeJob => "compute_job",
            Self::Synthesis => "synthesis",
            Self::Owner => "owner",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Cached fact payloads (`profile_facts`) and deterministic value types.

/// Provenance recorded in `profile_facts.origin_class`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileFactOrigin {
    Computed,
    DirectorySync,
    OwnerExplicit,
}

impl ProfileFactOrigin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Computed => "computed",
            Self::DirectorySync => "directory_sync",
            Self::OwnerExplicit => "owner_explicit",
        }
    }

    pub fn from_db(s: &str) -> Option<Self> {
        match s {
            "computed" => Some(Self::Computed),
            "directory_sync" => Some(Self::DirectorySync),
            "owner_explicit" => Some(Self::OwnerExplicit),
            _ => None,
        }
    }
}

/// Half-closed local-time window in minutes since local midnight (`0..=1439`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DayWindow {
    pub start_minute: u16,
    pub end_minute: u16,
}

impl DayWindow {
    /// Returns true when both bounds lie inside a civil day and `start_minute <= end_minute`.
    pub const fn is_valid(self) -> bool {
        self.start_minute < MINUTES_PER_DAY
            && self.end_minute < MINUTES_PER_DAY
            && self.start_minute <= self.end_minute
    }

    /// Formats the window as `HH:MM–HH:MM` using an en-dash (`\u{2013}`).
    pub fn format_hhmm_range(self) -> String {
        format!(
            "{:02}:{:02}\u{2013}{:02}:{:02}",
            self.start_minute / 60,
            self.start_minute % 60,
            self.end_minute / 60,
            self.end_minute % 60,
        )
    }
}

/// Deterministic weekday / weekend active windows computed from owner activity histograms.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct WeeklyWindows {
    pub weekdays: Option<DayWindow>,
    pub weekends: Option<DayWindow>,
    pub weekday_active_days: u32,
    pub weekend_active_days: u32,
    pub total_active_days: u32,
}

/// Language share in the owner's recent outbound messages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct LangShare {
    pub code: String,
    pub share_pct: u8,
    pub message_count: u32,
}

/// Typed `profile_facts` cache payload for computed profile fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "field", content = "value", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileFact {
    OnlineHours(WeeklyWindows),
    Languages(Vec<LangShare>),
}

/// Hub-side representation of work location (sourced from `channel.v2` or owner override).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileWorkLocation {
    #[serde(default)]
    pub city: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub country_code: Option<String>,
    #[serde(default)]
    pub site: Option<String>,
}

impl ProfileWorkLocation {
    pub fn is_empty(&self) -> bool {
        [&self.city, &self.region, &self.country_code, &self.site]
            .into_iter()
            .all(|v| v.as_deref().map(str::trim).is_none_or(str::is_empty))
    }

    pub fn display_city(&self) -> Option<&str> {
        [&self.city, &self.region, &self.site, &self.country_code]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .map(str::trim)
            .find(|s| !s.is_empty())
    }
}

/// Category of an activity data source used in online-hours and language computations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileSourceKind {
    ChannelSpace,
    MailConnection,
    SteveChat,
}

impl ProfileSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChannelSpace => "channel_space",
            Self::MailConnection => "mail_connection",
            Self::SteveChat => "steve_chat",
        }
    }

    pub fn from_db(s: &str) -> Option<Self> {
        match s {
            "channel_space" => Some(Self::ChannelSpace),
            "mail_connection" => Some(Self::MailConnection),
            "steve_chat" => Some(Self::SteveChat),
            _ => None,
        }
    }
}

/// Target `me.md` section exposed in the private profile editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileLineSection {
    Overview,
    Preference,
    Rule,
}

/// Readiness state of the owner's online-hours calculation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileOnlineHoursStatus {
    Available,
    NotEnoughData,
    OwnerOverride,
}

/// Kind of live current-focus item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileFocusKind {
    Goal,
    Matter,
}

/// Kind of cached recent-result item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileResultKind {
    Goal,
    Item,
    Matter,
}

/// Outcome of an explicit `"update now"` synthesis pass on `me.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProfileSynthesisRefreshStatus {
    Skipped,
    Updated,
    Proposed,
    Unchanged,
    Tombstoned,
    Unavailable,
}

// ---------------------------------------------------------------------------------------------
// Read view DTOs returned by `/api/me/profile`.

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileTextField {
    pub value: Option<String>,
    pub directory_value: Option<String>,
    pub origin: Option<ProfileFactOrigin>,
    pub overridden: bool,
    pub source_label: Option<String>,
    pub updated_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileDeptChainField {
    pub chain: Vec<String>,
    pub directory_chain: Vec<String>,
    pub origin: Option<ProfileFactOrigin>,
    pub overridden: bool,
    pub source_label: Option<String>,
    pub updated_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileLocationField {
    pub value: Option<ProfileWorkLocation>,
    pub directory_value: Option<ProfileWorkLocation>,
    pub origin: Option<ProfileFactOrigin>,
    pub overridden: bool,
    pub directory_provides_location: bool,
    pub source_label: Option<String>,
    pub updated_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileTimezoneField {
    pub iana: String,
    pub configured: bool,
    pub local_time: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileOnlineHoursView {
    pub status: ProfileOnlineHoursStatus,
    pub windows: Option<WeeklyWindows>,
    pub origin: Option<ProfileFactOrigin>,
    pub overridden: bool,
    pub sample_days: u32,
    pub min_active_days: u32,
    pub window_days: u32,
    pub computed_at: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileLanguagesView {
    pub shares: Vec<LangShare>,
    pub origin: Option<ProfileFactOrigin>,
    pub overridden: bool,
    pub sample_days: u32,
    pub computed_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileEvidenceItem {
    pub id: String,
    pub source_kind: String,
    pub source_ref: String,
    pub excerpt: Option<String>,
    pub observed_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileRevisionItem {
    pub id: String,
    pub entry_id: Option<String>,
    pub op: String,
    pub status: String,
    pub actor: String,
    pub before_block: Option<String>,
    pub after_block: Option<String>,
    pub reason: Option<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileSynthesizedLine {
    pub id: String,
    pub section: ProfileLineSection,
    pub text: String,
    pub status: String,
    pub origin_class: String,
    pub pinned: bool,
    pub evidence_count: u32,
    pub last_evidence_at: Option<i64>,
    pub evidence: Vec<ProfileEvidenceItem>,
    pub pending_proposals: Vec<ProfileRevisionItem>,
    pub recent_revisions: Vec<ProfileRevisionItem>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileFocusItem {
    pub kind: ProfileFocusKind,
    pub id: String,
    pub title: String,
    pub updated_at: i64,
    pub target_date: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileArtifactRef {
    pub id: String,
    pub title: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileRecentResultItem {
    pub kind: ProfileResultKind,
    pub id: String,
    pub title: String,
    pub completed_at: i64,
    pub artifacts: Vec<ProfileArtifactRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileRecentResultsView {
    pub items: Vec<ProfileRecentResultItem>,
    pub computed_at: Option<i64>,
    pub window_days: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileDataSourceView {
    pub kind: ProfileSourceKind,
    pub source_id: String,
    pub label: String,
    pub message_count: u32,
    pub excluded: bool,
}

/// Complete derived, strictly private view of a workspace member's own profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PrivateProfileView {
    pub user_id: String,
    pub has_directory_plugin: bool,
    pub name: ProfileTextField,
    pub title: ProfileTextField,
    pub department: ProfileDeptChainField,
    pub manager: ProfileTextField,
    pub work_location: ProfileLocationField,
    pub timezone: ProfileTimezoneField,
    pub online_hours: ProfileOnlineHoursView,
    pub languages: ProfileLanguagesView,
    pub who_i_am: Vec<ProfileSynthesizedLine>,
    pub how_i_communicate: Vec<ProfileSynthesizedLine>,
    pub rules: Vec<ProfileSynthesizedLine>,
    pub can_edit_memory: bool,
    pub current_focus: Vec<ProfileFocusItem>,
    pub recent_results: ProfileRecentResultsView,
    pub help_with: Vec<String>,
    pub interests: Vec<String>,
    pub data_sources: Vec<ProfileDataSourceView>,
    pub prompt_header_preview: Option<String>,
    pub prompt_header_chars: u32,
    pub prompt_header_max_chars: u32,
}

// ---------------------------------------------------------------------------------------------
// Strict write request / response DTOs (`deny_unknown_fields`).

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileTextPatch {
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub clear_override: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileDeptChainPatch {
    #[serde(default)]
    pub chain: Option<Vec<String>>,
    #[serde(default)]
    pub clear_override: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileLocationPatch {
    #[serde(default)]
    pub value: Option<ProfileWorkLocation>,
    #[serde(default)]
    pub clear_override: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileOnlineHoursPatch {
    #[serde(default)]
    pub weekdays: Option<DayWindow>,
    #[serde(default)]
    pub weekends: Option<DayWindow>,
    #[serde(default)]
    pub clear_override: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProfileLanguagesPatch {
    #[serde(default)]
    pub shares: Option<Vec<LangShare>>,
    #[serde(default)]
    pub clear_override: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PatchProfileFieldsRequest {
    #[serde(default)]
    pub name: Option<ProfileTextPatch>,
    #[serde(default)]
    pub title: Option<ProfileTextPatch>,
    #[serde(default)]
    pub department: Option<ProfileDeptChainPatch>,
    #[serde(default)]
    pub manager: Option<ProfileTextPatch>,
    #[serde(default)]
    pub work_location: Option<ProfileLocationPatch>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub online_hours: Option<ProfileOnlineHoursPatch>,
    #[serde(default)]
    pub languages: Option<ProfileLanguagesPatch>,
    #[serde(default)]
    pub help_with: Option<Vec<String>>,
    #[serde(default)]
    pub interests: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CreateProfileLineRequest {
    pub section: ProfileLineSection,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PatchProfileLineRequest {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub pinned: Option<bool>,
    #[serde(default)]
    pub confirm: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UpdateProfileSourceExclusionRequest {
    pub kind: ProfileSourceKind,
    pub source_id: String,
    pub excluded: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RefreshProfileRequest {
    #[serde(default)]
    pub include_synthesis: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct RefreshProfileResponse {
    pub profile: PrivateProfileView,
    pub facts_updated: u32,
    pub synthesis_status: ProfileSynthesisRefreshStatus,
}
