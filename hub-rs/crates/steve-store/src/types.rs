//! Row types. Field order follows the `SELECT *` column order (migration 1 columns, then the ones
//! migration 2 appended), so the JSON matches what the TS API returns key for key. Conversions follow
//! the TS row mappers (`rowItem`, `rowBot`, …): 0/1 → bool only where TS converts, JSON columns parsed
//! with the `json(s, default)` fallback. Status-like columns stay `String`: the store passes them
//! through and the TS unions are still growing.

use rusqlite::Row;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Number, Value};

/// `json(s, d)` from db.ts: null, empty or unparsable text gives the default.
pub(crate) fn json_or<T: DeserializeOwned>(s: Option<String>, d: T) -> T {
    match s.as_deref() {
        None | Some("") => d,
        Some(s) => serde_json::from_str(s).unwrap_or(d),
    }
}

fn json_col<T: DeserializeOwned>(r: &Row, col: &str, d: T) -> rusqlite::Result<T> {
    Ok(json_or(r.get::<_, Option<String>>(col)?, d))
}

fn bool_col(r: &Row, col: &str) -> rusqlite::Result<bool> {
    Ok(r.get::<_, Option<i64>>(col)?.unwrap_or(0) != 0)
}

/// For `Option<Option<T>>` fields: a present `null` becomes `Some(None)`, an absent key `None`.
pub(crate) fn double<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

/// JS truthiness, for TS code like `meta ? JSON.stringify(meta) : null`.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanStep {
    pub step: String,
    pub done: bool,
    /// Not done when the item finished: the agent left it open on delivery, or nobody ticked it off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
}

/// An earlier plan, kept when the agent replaced it (`replaced`: its open steps were abandoned) or
/// started a new round after finishing it (`done`). Stored in `revisions` as `item_plan`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanRound {
    pub round: i64,
    pub steps: Vec<PlanStep>,
    pub end: String,
    pub created: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snooze {
    pub label: String,
    pub until: i64,
}

/// Where a forked item came from. Every key is optional and may be null, as in TS.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Parent {
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub item: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub session: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double",
        skip_serializing_if = "Option::is_none"
    )]
    pub at: Option<Option<i64>>,
}

/// Bot avatar. `round` is a JSON number so 70 stays `70`, not `70.0`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Avatar {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessory: Option<steve_types::BotAccessory>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Release {
    pub kind: String,
    pub cmd: String,
}

/// Parses a stored `items.source` JSON tuple `["label", "code"]` strictly into a typed `ItemSourceKind`.
pub fn parse_item_source_json(
    raw: &str,
) -> std::result::Result<(String, steve_types::ItemSourceKind), crate::ItemSourceError> {
    let (label, code): (String, String) =
        serde_json::from_str(raw).map_err(|error| crate::ItemSourceError::InvalidJson {
            message: error.to_string(),
        })?;
    let kind = code
        .parse::<steve_types::ItemSourceKind>()
        .map_err(|_| crate::ItemSourceError::UnknownKind { code })?;
    Ok((label, kind))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub created: i64,
    pub description: String,
    pub item_prefix: String,
    pub sort: i64,
}

impl Workspace {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            name: r.get("name")?,
            created: r.get("created")?,
            description: r.get("description")?,
            item_prefix: r.get("item_prefix")?,
            sort: r.get("sort")?,
        })
    }
}

/// `workspaces.ofUser`: the workspace plus the member's role.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemberWorkspace {
    #[serde(flatten)]
    pub workspace: Workspace,
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct User {
    pub id: String,
    pub workspace_id: String,
    pub subject: String,
    pub name: String,
    pub email: Option<String>,
    pub role: String,
    pub created: i64,
    pub timezone: Option<String>,
}

impl User {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            workspace_id: r.get("workspace_id")?,
            subject: r.get("subject")?,
            name: r.get("name")?,
            email: r.get("email")?,
            role: r.get("role")?,
            created: r.get("created")?,
            timezone: r.get("timezone")?,
        })
    }
}

/// Maximum number of custom reclaimable build artifact paths configurable per project.
pub const MAX_PROJECT_ARTIFACT_PATHS: usize = 32;
/// Maximum byte length of one project-configured relative artifact path.
pub const MAX_ARTIFACT_PATH_LEN: usize = 128;

/// Normalizes and validates per-project custom reclaimable build artifact relative paths.
pub fn validate_build_artifact_paths(
    paths: &[String],
) -> std::result::Result<Vec<String>, &'static str> {
    if paths.len() > MAX_PROJECT_ARTIFACT_PATHS {
        return Err("too many build_artifact_paths (max 32)");
    }
    let mut out: Vec<String> = Vec::with_capacity(paths.len());
    for raw in paths {
        let s = raw.trim().trim_end_matches('/');
        if s.is_empty() || s.len() > MAX_ARTIFACT_PATH_LEN {
            return Err("invalid build_artifact_paths entry length");
        }
        if s.starts_with('/')
            || s.contains('\\')
            || s.chars().any(char::is_control)
            || s.as_bytes().get(1) == Some(&b':')
        {
            return Err("build_artifact_paths entries must be safe relative paths");
        }
        let mut first_seg = None;
        for seg in s.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err("build_artifact_paths cannot contain empty, '.' or '..' segments");
            }
            if seg.eq_ignore_ascii_case(".git") {
                return Err("build_artifact_paths cannot target .git directories");
            }
            if first_seg.is_none() {
                first_seg = Some(seg);
            }
        }
        if first_seg.is_some_and(|seg| {
            seg.eq_ignore_ascii_case("outputs") || seg.eq_ignore_ascii_case(".steve")
        }) {
            return Err(
                "build_artifact_paths cannot target protected directories (.git, outputs, .steve)",
            );
        }
        if !out.iter().any(|existing| existing == s) {
            out.push(s.to_string());
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Project {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    pub description: String,
    pub device_id: String,
    pub path: String,
    /// `git` or `dir`
    pub kind: String,
    pub worktree: bool,
    pub default_bot: Option<String>,
    pub release: Option<Release>,
    pub archived: bool,
    pub created: i64,
    pub updated: i64,
    pub remote_url: Option<String>,
    /// Project-level integration branch (`None` falls back to the linked GitHub repo's `default_branch`).
    pub default_branch: Option<String>,
    pub review_skill_id: Option<String>,
    pub pre_merge_checks: Vec<steve_types::PreMergeCheckRule>,
    #[serde(default)]
    pub build_artifact_paths: Vec<String>,
}

impl Project {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            workspace_id: r.get("workspace_id")?,
            name: r.get("name")?,
            description: r.get("description")?,
            device_id: r.get("device_id")?,
            path: r.get("path")?,
            kind: r.get("kind")?,
            worktree: bool_col(r, "worktree")?,
            default_bot: r.get("default_bot")?,
            release: json_col(r, "release", None)?,
            archived: bool_col(r, "archived")?,
            created: r.get("created")?,
            updated: r.get("updated")?,
            remote_url: r.get("remote_url")?,
            default_branch: r.get("default_branch")?,
            review_skill_id: r.get("review_skill_id")?,
            pre_merge_checks: json_col(r, "pre_merge_checks", Vec::new())?,
            build_artifact_paths: json_col(r, "build_artifact_paths", Vec::new())?,
        })
    }

    /// Execution Node ID corresponding to `projects.device_id` (`"hub"` -> `"local"`, `""` -> `None`).
    pub fn checkout_node(&self) -> Option<&str> {
        project_checkout_node(&self.device_id)
    }
}

/// Normalize a persisted `projects.device_id` into an execution Node ID (`"hub"` -> `"local"`).
pub fn project_checkout_node(device_id: &str) -> Option<&str> {
    match device_id {
        "" => None,
        "hub" => Some("local"),
        other => Some(other),
    }
}

/// One execution surface (`harness + model + reasoning_effort`) a Bot can run on.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExecutionSurface {
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: steve_types::ReasoningEffort,
}

/// `rowBot`: `deleted` is omitted from serialized JSON; `workspace_id` is the legacy owner.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Bot {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    pub role: String,
    pub main: bool,
    pub harness: String,
    pub model: Option<String>,
    pub rules: String,
    pub accept_mode: String,
    pub perm_mode: String,
    pub enabled: bool,
    pub revision: i64,
    pub updated: i64,
    pub persona: String,
    /// stays a number in TS (not converted to bool)
    pub proactive: i64,
    pub avatar: Avatar,
    pub prompt: Option<String>,
    pub device: Option<String>,
    pub owner: Option<String>,
    pub reasoning_effort: steve_types::ReasoningEffort,
    pub specialties: Vec<String>,
}

pub(crate) fn effort_col(r: &Row, col: &str) -> rusqlite::Result<steve_types::ReasoningEffort> {
    let raw: Option<String> = r.get(col)?;
    Ok(raw
        .as_deref()
        .and_then(steve_types::ReasoningEffort::parse)
        .unwrap_or_default())
}

impl Bot {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            workspace_id: r.get("workspace_id")?,
            name: r.get("name")?,
            role: r.get("role")?,
            main: bool_col(r, "main")?,
            harness: r.get("harness")?,
            model: r.get("model")?,
            rules: r.get("rules")?,
            accept_mode: r.get("accept_mode")?,
            perm_mode: r.get("perm_mode")?,
            enabled: bool_col(r, "enabled")?,
            revision: r.get("revision")?,
            updated: r.get("updated")?,
            persona: r.get("persona")?,
            proactive: r.get("proactive")?,
            avatar: json_col(r, "avatar", Avatar::default())?,
            prompt: r.get("prompt")?,
            device: r.get("device")?,
            owner: r.get("owner")?,
            reasoning_effort: effort_col(r, "reasoning_effort")?,
            specialties: json_col(r, "specialties", Vec::new())?,
        })
    }
}

/// A row of `bot_workspaces` as `bots.workspaces` returns it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BotWorkspace {
    pub workspace_id: String,
    pub duty: String,
    pub default_project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Memory {
    pub id: String,
    pub bot_id: String,
    pub workspace_id: String,
    pub text: String,
    pub source: String,
    pub created: i64,
}

impl Memory {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            bot_id: r.get("bot_id")?,
            workspace_id: r.get("workspace_id")?,
            text: r.get("text")?,
            source: r.get("source")?,
            created: r.get("created")?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Tag {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    pub cat: String,
    pub description: String,
    pub created_by: String,
    pub created: i64,
}

impl Tag {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            workspace_id: r.get("workspace_id")?,
            name: r.get("name")?,
            cat: r.get("cat")?,
            description: r.get("description")?,
            created_by: r.get("created_by")?,
            created: r.get("created")?,
        })
    }
}

/// `rowItem`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Item {
    pub id: String,
    pub workspace_id: String,
    pub no: i64,
    /// `task` or `chat`
    pub kind: String,
    pub title: String,
    pub bot_id: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub plan: Vec<PlanStep>,
    pub accept_mode: Option<String>,
    pub priority: String,
    pub archived: bool,
    pub created: i64,
    pub updated: i64,
    pub project_id: Option<String>,
    pub star: bool,
    pub due: Option<String>,
    pub snooze: Option<Snooze>,
    pub source: (String, steve_types::ItemSourceKind),
    pub parent: Option<Parent>,
    /// The design gate (migration 090): a delivery waits for the owner to confirm the design before
    /// any implementation. Off by default; written only by `Items::set_design_gate`.
    pub design_gate: bool,
    pub phase: steve_types::ItemPhase,
    pub cycle: i64,
    /// The result revision within the cycle (0: nothing delivered yet).
    pub delivery_revision: i64,
    pub cas_revision: i64,
    /// `completed` | `failed` | `cancelled` | `superseded` once closed.
    pub outcome: Option<String>,
    /// `human` | `automatic` | `waived` once closed completed (`None` for migrated history).
    pub acceptance: Option<String>,
    /// The closing intent while `phase = closing`.
    pub closing: Option<steve_types::CloseRequest>,
    pub closed_at: Option<i64>,
    pub closed_reason: Option<String>,
    /// True when `title` was produced by deterministic fallback rather than title generation (#671).
    pub title_fallback: bool,
    pub origin: String,
    pub proposal_id: Option<String>,
    pub origin_source_ref: Option<steve_types::SourceRef>,
}

impl Item {
    pub fn is_closed(&self) -> bool {
        self.phase == steve_types::ItemPhase::Closed
    }

    pub fn is_paused(&self) -> bool {
        self.phase == steve_types::ItemPhase::Paused
    }

    pub fn is_completed(&self) -> bool {
        self.is_closed() && self.outcome.as_deref() == Some("completed")
    }

    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            workspace_id: r.get("workspace_id")?,
            no: r.get("no")?,
            kind: r.get("kind")?,
            title: r.get("title")?,
            bot_id: r.get("bot_id")?,
            cwd: r.get("cwd")?,
            branch: r.get("branch")?,
            plan: json_col(r, "plan", Vec::new())?,
            accept_mode: r.get("accept_mode")?,
            priority: r.get("priority")?,
            archived: bool_col(r, "archived")?,
            created: r.get("created")?,
            updated: r.get("updated")?,
            project_id: r.get("project_id")?,
            star: bool_col(r, "star")?,
            due: r.get("due")?,
            snooze: json_col(r, "snooze", None)?,
            source: {
                let raw: String = r.get("source")?;
                parse_item_source_json(&raw).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        r.as_ref().column_index("source").unwrap_or_default(),
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?
            },
            parent: json_col(r, "parent", None)?,
            design_gate: bool_col(r, "design_gate")?,
            phase: r.get::<_, String>("phase")?.parse().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    r.as_ref().column_index("phase").unwrap_or_default(),
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
            cycle: r.get("cycle")?,
            delivery_revision: r.get("revision")?,
            cas_revision: r.get("cas_revision")?,
            outcome: r.get("outcome")?,
            acceptance: r.get("acceptance")?,
            closing: json_col(r, "closing", None)?,
            closed_at: r.get("closed_at")?,
            closed_reason: r.get("closed_reason")?,
            title_fallback: bool_col(r, "title_fallback")?,
            origin: r.get("origin")?,
            proposal_id: r.get("proposal_id")?,
            origin_source_ref: json_col(r, "origin_source_ref", None)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Goal {
    pub version: i64,
    pub text: String,
    pub created: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TimelineEntry {
    pub id: i64,
    pub ts: i64,
    pub actor: String,
    pub kind: String,
    pub text: String,
    pub session_id: Option<String>,
    /// Always an array in the JSON (`json(r.files, [])`).
    pub files: Vec<FileRef>,
    pub code: Option<String>,
    pub params: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Artifact {
    pub id: String,
    pub item_id: String,
    pub kind: String,
    pub title: String,
    pub location: Option<String>,
    pub created: i64,
    /// Hub-registered immutable delivery in this artifact's item/workspace, never a URL guess.
    pub delivery_id: Option<String>,
}

/// Sessions pass through unconverted in TS: `readonly` stays 0/1.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Session {
    pub id: String,
    pub workspace_id: String,
    pub item_id: Option<String>,
    pub no: i64,
    pub bot_id: Option<String>,
    pub harness: String,
    pub model: Option<String>,
    pub cwd: String,
    pub acp_session_id: Option<String>,
    pub status: String,
    pub used: Option<i64>,
    pub size: Option<i64>,
    pub cost: Option<f64>,
    pub token_hash: Option<String>,
    pub title: String,
    pub created: i64,
    pub updated: i64,
    pub device_id: String,
    pub source: String,
    pub readonly: i64,
    pub import_key: Option<String>,
    pub reasoning_effort: steve_types::ReasoningEffort,
    pub effort_mapping: Option<steve_types::EffortMapping>,
    pub cycle: i64,
}

impl Session {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            workspace_id: r.get("workspace_id")?,
            item_id: r.get("item_id")?,
            cycle: r.get("cycle")?,
            no: r.get("no")?,
            bot_id: r.get("bot_id")?,
            harness: r.get("harness")?,
            model: r.get("model")?,
            reasoning_effort: effort_col(r, "reasoning_effort")?,
            effort_mapping: json_col(r, "effort_mapping", None)?,
            cwd: r.get("cwd")?,
            acp_session_id: r.get("acp_session_id")?,
            status: r.get("status")?,
            used: r.get("used")?,
            size: r.get("size")?,
            cost: r.get("cost")?,
            token_hash: r.get("token_hash")?,
            title: r.get("title")?,
            created: r.get("created")?,
            updated: r.get("updated")?,
            device_id: r.get("device_id")?,
            source: r.get("source")?,
            readonly: r.get("readonly")?,
            import_key: r.get("import_key")?,
        })
    }
}

/// One session event; `data` parsed (null if unparsable).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Event {
    pub seq: i64,
    pub ts: i64,
    pub kind: String,
    pub data: Value,
}

/// How a session's last turn ended, and whether you stopped it (`session_stops`, migration 62).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct SessionStop {
    /// The attempt whose end is recorded (none when the backend named none).
    pub attempt: Option<String>,
    /// `None` until a turn ends after the row was made (only a Stop was asked for).
    pub stop_reason: Option<String>,
    pub error: Option<String>,
    /// The recorded end was the turn you stopped.
    pub yours: bool,
    /// The attempt your Stop was asked for (`""`: none named), until a turn ends.
    pub stop_asked: Option<String>,
    /// When the recorded end came.
    pub ended: Option<i64>,
    /// The session's last event then: a message sent after it began another turn.
    pub seq: Option<i64>,
    /// The session's last event when your pending Stop was asked for (migration 63): a message
    /// sent after it began a newer turn than the one you stopped.
    pub asked_seq: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Queued {
    pub id: String,
    pub session_id: String,
    pub text: String,
    pub via: String,
    pub created: i64,
    pub files: Vec<FileRef>,
}

impl Queued {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            session_id: r.get("session_id")?,
            text: r.get("text")?,
            via: r.get("via")?,
            created: r.get("created")?,
            files: json_col(r, "files", Vec::new())?,
        })
    }
}

/// `rowDec`.
/// The inverse operation recorded at settlement. Domain handlers recheck whether it is safe
/// when the owner asks to undo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum DecisionUndo {
    Domain,
    RestorePlan { plan: Vec<PlanStep> },
    Resume { revision: Option<i64> },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Decision {
    pub id: String,
    pub workspace_id: String,
    /// `accept` | `ask` | `approve` | `fail` | `propose`
    pub kind: String,
    pub subject_type: String,
    pub subject_id: String,
    pub item_id: Option<String>,
    pub session_id: Option<String>,
    pub question: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question_template: Option<steve_types::DecisionPrompt>,
    pub draft: String,
    pub options: Vec<String>,
    pub status: steve_types::DecisionStatus,
    pub result: Value,
    pub requested_by: String,
    pub created: i64,
    pub resolved: Option<i64>,
    pub undo: Option<DecisionUndo>,
    pub revision: i64,
    #[serde(skip_serializing)]
    pub source_revision: Option<crate::DecisionSource>,
    pub resolved_by: Option<String>,
    pub card: Option<steve_types::DecisionCard>,
    pub wait: steve_types::WaitContract,
}

impl Decision {
    pub fn undo_until(&self) -> Option<i64> {
        crate::decision_repo::undo_until(self.status, self.resolved, self.undo.as_ref())
    }

    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            workspace_id: r.get("workspace_id")?,
            kind: r.get("kind")?,
            subject_type: r.get("subject_type")?,
            subject_id: r.get("subject_id")?,
            item_id: r.get("item_id")?,
            session_id: r.get("session_id")?,
            question: r.get("question")?,
            question_template: json_col(r, "question_template", None)?,
            draft: r.get("draft")?,
            options: json_col(r, "options", Vec::new())?,
            status: r.get::<_, String>("status")?.parse().map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    r.as_ref().column_index("status").unwrap_or(0),
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })?,
            result: json_col(r, "result", Value::Null)?,
            requested_by: r.get("requested_by")?,
            created: r.get("created")?,
            resolved: r.get("resolved")?,
            undo: json_col(r, "undo", None)?,
            revision: r.get("revision")?,
            source_revision: json_col(r, "source_revision", None)?,
            resolved_by: r.get("resolved_by")?,
            wait: crate::wait_repo::decode_contract_rusqlite(r)?,
            card: json_col(r, "card", None)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Message {
    pub id: String,
    pub workspace_id: String,
    pub space: String,
    /// `me` or `steve`
    pub author: String,
    pub text: String,
    pub item_id: Option<String>,
    pub created: i64,
    pub meta: Value,
}

impl Message {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            workspace_id: r.get("workspace_id")?,
            space: r.get("space")?,
            author: r.get("author")?,
            text: r.get("text")?,
            item_id: r.get("item_id")?,
            created: r.get("created")?,
            meta: json_col(r, "meta", Value::Null)?,
        })
    }
}

/// A semantic link. TS returns `props` as raw text; nothing reads it through the API, so it is parsed here.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Link {
    pub workspace_id: String,
    pub subject_type: String,
    pub subject_id: String,
    pub predicate: String,
    pub object_type: String,
    pub object_id: String,
    pub props: Value,
    pub source: String,
    pub confidence: f64,
    pub created: i64,
}

impl Link {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            workspace_id: r.get("workspace_id")?,
            subject_type: r.get("subject_type")?,
            subject_id: r.get("subject_id")?,
            predicate: r.get("predicate")?,
            object_type: r.get("object_type")?,
            object_id: r.get("object_id")?,
            props: json_col(r, "props", Value::Object(Map::new()))?,
            source: r.get("source")?,
            confidence: r.get("confidence")?,
            created: r.get("created")?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub roles: Vec<String>,
    pub os: String,
    pub version: String,
    pub status: String,
    pub max_sessions: i64,
    pub seen: i64,
    pub created: i64,
    pub revision: i64,
}

impl Device {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            name: r.get("name")?,
            roles: json_col(r, "roles", Vec::new())?,
            os: r.get("os")?,
            version: r.get("version")?,
            status: r.get("status")?,
            max_sessions: r.get("max_sessions")?,
            seen: r.get("seen")?,
            created: r.get("created")?,
            revision: r.get("revision")?,
        })
    }
}

/// What messages, comments, queued prompts and session events carry for each attachment (TS `FileRef`).
/// Copied, not joined, so it stays readable after the file row is gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: i64,
}

/// A `files` row (TS `FileRow`): the descriptor of bytes stored under `data/files/<ws>/<sha[0..2]>/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRow {
    pub id: String,
    pub workspace_id: String,
    pub sha256: String,
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub created_by: String,
    pub created: i64,
}

impl FileRow {
    pub(crate) fn from_row(r: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get("id")?,
            workspace_id: r.get("workspace_id")?,
            sha256: r.get("sha256")?,
            name: r.get("name")?,
            mime: r.get("mime")?,
            size: r.get("size")?,
            created_by: r.get("created_by")?,
            created: r.get("created")?,
        })
    }

    /// `fileRef(f)`.
    pub fn file_ref(&self) -> FileRef {
        FileRef {
            id: self.id.clone(),
            name: self.name.clone(),
            mime: self.mime.clone(),
            size: self.size,
        }
    }
}

#[cfg(test)]
mod artifact_path_tests {
    use super::*;

    #[test]
    fn validate_build_artifact_paths_normalizes_and_rejects_unsafe_entries() {
        let valid = vec![
            " dist/ ".to_string(),
            ".next".to_string(),
            "sub/out/".to_string(),
            "dist".to_string(),
        ];
        assert_eq!(
            validate_build_artifact_paths(&valid).unwrap(),
            vec!["dist", ".next", "sub/out"]
        );

        for bad in [
            vec!["".to_string()],
            vec!["   /  ".to_string()],
            vec!["/abs/path".to_string()],
            vec!["../escape".to_string()],
            vec!["a/../b".to_string()],
            vec![".".to_string()],
            vec!["a\\b".to_string()],
            vec![".git".to_string()],
            vec![".GIT".to_string()],
            vec![".git/objects".to_string()],
            vec!["sub/.git".to_string()],
            vec!["sub/.GIT/hooks".to_string()],
            vec!["outputs".to_string()],
            vec!["OUTPUTS".to_string()],
            vec!["outputs/sub".to_string()],
            vec!["Outputs/deliverable".to_string()],
            vec![".steve".to_string()],
            vec![".STEVE/build".to_string()],
            vec!["a//b".to_string()],
            vec!["C:target".to_string()],
            vec!["bad\0path".to_string()],
            vec!["x".repeat(MAX_ARTIFACT_PATH_LEN + 1)],
        ] {
            assert!(validate_build_artifact_paths(&bad).is_err(), "{bad:?}");
        }

        let too_many: Vec<String> = (0..=MAX_PROJECT_ARTIFACT_PATHS)
            .map(|i| format!("dir_{i}"))
            .collect();
        assert!(validate_build_artifact_paths(&too_many).is_err());
    }

    #[test]
    fn contract_projects_create_and_patch_round_trip_and_revalidate_artifact_paths() {
        use crate::{NewProject, ProjectPatch};

        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::open(dir.path().join("s.sqlite3"), crate::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let bad_create = store.projects().create(
            crate::WS,
            &NewProject {
                name: "Bad".into(),
                path: "/srv/dev/bad".into(),
                kind: "dir".into(),
                device_id: "hub".into(),
                build_artifact_paths: vec![".GIT".into()],
                ..Default::default()
            },
        );
        assert!(matches!(bad_create, Err(crate::StoreError::Rejected(_))));

        let created = store
            .projects()
            .create(
                crate::WS,
                &NewProject {
                    name: "Good".into(),
                    path: "/srv/dev/good".into(),
                    kind: "dir".into(),
                    device_id: "hub".into(),
                    build_artifact_paths: vec![" dist/ ".into(), "sub/out".into(), "dist".into()],
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(created.build_artifact_paths, vec!["dist", "sub/out"]);

        for bad in [".GIT", "OUTPUTS", "sub/.git", ".steve/build", "a//b"] {
            let err = store.projects().patch(
                &created.id,
                &ProjectPatch {
                    build_artifact_paths: Some(vec![bad.into()]),
                    ..Default::default()
                },
                "u",
            );
            assert!(
                matches!(err, Err(crate::StoreError::Rejected(_))),
                "expected Rejected for {bad}, got {err:?}"
            );
        }

        let updated = store
            .projects()
            .patch(
                &created.id,
                &ProjectPatch {
                    build_artifact_paths: Some(vec!["cache/ ".into()]),
                    ..Default::default()
                },
                "u",
            )
            .unwrap();
        assert_eq!(updated.build_artifact_paths, vec!["cache"]);
        let fetched = store
            .read(|r| crate::contract::projects::get(r, &created.id))
            .unwrap()
            .unwrap();
        assert_eq!(fetched.build_artifact_paths, vec!["cache"]);
    }
}
