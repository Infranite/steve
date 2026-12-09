//! Durable repositories for platform-neutral multi-turn conversation scopes,
//! replay-dedup mutation rings, serial turns, background scope tasks, and
//! cumulative disclosure knowledge entries.

use std::collections::HashSet;

use sea_query::{Expr, ExprTrait, OnConflict, Order, Query};
use steve_types::{
    CommandToolScope, ConversationScopeRef, MAX_KNOWLEDGE_RECORDS_PER_GENERATION,
    MAX_SCOPE_MERGE_HOPS, MAX_SCOPE_MUTATION_HASHES, SCOPE_REF_CODE_LEN, ScopeKind,
    ScopeKnowledgeRecord, ScopeSurface, ScopeValidationError, WorkspaceId, validate_sha256_hex,
    validate_workspace_key, validated_scope_part,
};

use crate::contract::Q;
use crate::{Read, Result, StoreError, W};

fn rejected(msg: impl Into<String>) -> StoreError {
    StoreError::Rejected(msg.into())
}

fn map_val_err(err: ScopeValidationError) -> StoreError {
    StoreError::Rejected(err.to_string())
}

/// SQL literal predicates matching the partial-index `WHERE` clauses in the conversation_scopes
/// migration verbatim so SQLite matches the partial indexes without relying on STAT4 parameter peeking.
const SQL_TURN_ACTIVE_PREDICATE: &str = "status <> 'reclassified'";
const SQL_TURN_PENDING_PREDICATE: &str = "status IN ('queued', 'running')";
const SQL_TASK_RUNNING_PREDICATE: &str = "status = 'running'";

/// Lifecycle state of a persisted [`ConversationScope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeState {
    Open,
    Closed,
    Expired,
    Merged,
}

impl ScopeState {
    pub const ALL: [Self; 4] = [Self::Open, Self::Closed, Self::Expired, Self::Merged];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Expired => "expired",
            Self::Merged => "merged",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == raw)
            .ok_or_else(|| rejected(format!("unknown scope state: {raw}")))
    }
}

/// Route classification persisted on a [`ScopeTurn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnRouteKind {
    Answer,
    Research,
    Item,
    Supplement,
    Ask,
    Status,
    Config,
    Reroute,
    Offer,
    Control,
}

impl TurnRouteKind {
    pub const ALL: [Self; 10] = [
        Self::Answer,
        Self::Research,
        Self::Item,
        Self::Supplement,
        Self::Ask,
        Self::Status,
        Self::Config,
        Self::Reroute,
        Self::Offer,
        Self::Control,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Answer => "answer",
            Self::Research => "research",
            Self::Item => "item",
            Self::Supplement => "supplement",
            Self::Ask => "ask",
            Self::Status => "status",
            Self::Config => "config",
            Self::Reroute => "reroute",
            Self::Offer => "offer",
            Self::Control => "control",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == raw)
            .ok_or_else(|| rejected(format!("unknown turn route_kind: {raw}")))
    }
}

/// Durable execution state of a [`ScopeTurn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnStatus {
    Queued,
    Running,
    Promoted,
    Delivered,
    Drafted,
    Failed,
    Cancelled,
    Reclassified,
}

impl TurnStatus {
    pub const ALL: [Self; 8] = [
        Self::Queued,
        Self::Running,
        Self::Promoted,
        Self::Delivered,
        Self::Drafted,
        Self::Failed,
        Self::Cancelled,
        Self::Reclassified,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Promoted => "promoted",
            Self::Delivered => "delivered",
            Self::Drafted => "drafted",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Reclassified => "reclassified",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == raw)
            .ok_or_else(|| rejected(format!("unknown turn status: {raw}")))
    }
}

/// Discriminator for background work rows in `conversation_scope_tasks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeTaskKind {
    Item,
    Research,
}

impl ScopeTaskKind {
    pub const ALL: [Self; 2] = [Self::Item, Self::Research];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Item => "item",
            Self::Research => "research",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == raw)
            .ok_or_else(|| rejected(format!("unknown scope task_kind: {raw}")))
    }
}

/// How a background scope task was spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeTaskOrigin {
    Auto,
    Explicit,
    Promoted,
}

impl ScopeTaskOrigin {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Explicit, Self::Promoted];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Explicit => "explicit",
            Self::Promoted => "promoted",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == raw)
            .ok_or_else(|| rejected(format!("unknown scope task origin: {raw}")))
    }
}

/// Lifecycle state of a background [`ScopeTask`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeTaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Orphaned,
}

impl ScopeTaskStatus {
    pub const ALL: [Self; 5] = [
        Self::Running,
        Self::Completed,
        Self::Failed,
        Self::Cancelled,
        Self::Orphaned,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Orphaned => "orphaned",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|v| v.as_str() == raw)
            .ok_or_else(|| rejected(format!("unknown scope task status: {raw}")))
    }

    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// Persisted conversation scope row (`conversation_scopes`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationScope {
    pub scope_hash: String,
    pub workspace_id: WorkspaceId,
    pub surface: ScopeSurface,
    pub container_id: String,
    pub scope_kind: ScopeKind,
    pub scope_key: String,
    pub title: Option<String>,
    pub connection_id: Option<String>,
    pub owner_user_id: String,
    pub generation: i64,
    pub suffix: Option<String>,
    pub active_session_id: Option<String>,
    pub active_item_id: Option<String>,
    pub parent_scope_hash: Option<String>,
    pub merged_into_scope_hash: Option<String>,
    pub tool_scope: Option<CommandToolScope>,
    pub knowledge_truncated: bool,
    pub mutation_seq: i64,
    pub state: ScopeState,
    pub last_activity_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ConversationScope {
    /// Returns [`ScopeState::Closed`] if `state == Merged` had its target cleared by `ON DELETE SET NULL`.
    pub const fn effective_state(&self) -> ScopeState {
        match (self.state, self.merged_into_scope_hash.as_ref()) {
            (ScopeState::Merged, None) => ScopeState::Closed,
            (state, _) => state,
        }
    }

    /// Reconstructs the typed [`ConversationScopeRef`] corresponding to this row.
    pub fn scope_ref(&self) -> ConversationScopeRef {
        ConversationScopeRef {
            workspace_id: self.workspace_id.clone(),
            surface: self.surface,
            container_id: self.container_id.clone(),
            kind: self.scope_kind,
            key: self.scope_key.clone(),
        }
    }
}

/// Parameters for opening or fetching a [`ConversationScope`].
#[derive(Debug, Clone)]
pub struct OpenScope<'a> {
    pub scope_ref: &'a ConversationScopeRef,
    pub title: Option<&'a str>,
    pub connection_id: Option<&'a str>,
    pub owner_user_id: &'a str,
    pub parent_scope_hash: Option<&'a str>,
    pub tool_scope: Option<&'a CommandToolScope>,
    pub now_ms: i64,
}

/// Outcome returned by [`open_or_get`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenScopeOutcome {
    pub scope: ConversationScope,
    pub created: bool,
}

/// Resolution result for following `conversation_scopes.merged_into_scope_hash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResolution {
    pub terminal: Option<ConversationScope>,
    pub hops: usize,
    pub hop_limit_reached: bool,
    pub cycle_detected: bool,
}

/// Persisted replay-dedup ring entry (`conversation_scope_mutations`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeMutation {
    pub scope_hash: String,
    pub seq: i64,
    pub mutation_hash: String,
    pub created_at: i64,
}

/// Outcome returned by [`record_mutation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordMutationOutcome {
    Inserted { seq: i64 },
    Duplicate,
}

/// Parameters for an atomic generation reset (`/new` or `/clear`) guarded by replay dedup.
#[derive(Debug, Clone, Copy)]
pub struct ResetGeneration<'a> {
    pub scope_hash: &'a str,
    pub mutation_hash: &'a str,
    pub suffix_tail: &'a str,
    pub now_ms: i64,
}

/// Outcome returned by [`reset_generation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResetGenerationOutcome {
    Reset {
        scope: ConversationScope,
        previous_generation: i64,
        previous_session_id: Option<String>,
    },
    Duplicate {
        scope: ConversationScope,
    },
}

/// Persisted serial turn row (`conversation_scope_turns`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeTurn {
    pub id: String,
    pub scope_hash: String,
    pub generation: i64,
    pub turn_seq: i64,
    pub trigger_message_id: String,
    pub trigger_external_id: Option<String>,
    pub route_kind: TurnRouteKind,
    pub target_item_id: Option<String>,
    pub reaction_emoji: Option<String>,
    pub sent_message_count: i64,
    pub milestone_count: i64,
    pub final_sent: bool,
    pub status: TurnStatus,
    pub created_at: i64,
    pub delivered_at: Option<i64>,
}

/// Parameters for enqueueing a new [`ScopeTurn`].
#[derive(Debug, Clone)]
pub struct NewScopeTurn<'a> {
    pub scope_hash: &'a str,
    pub generation: i64,
    pub turn_seq: Option<i64>,
    pub trigger_message_id: &'a str,
    pub trigger_external_id: Option<&'a str>,
    pub route_kind: TurnRouteKind,
    pub target_item_id: Option<&'a str>,
    pub reaction_emoji: Option<&'a str>,
    pub now_ms: i64,
}

/// Persisted background work row (`conversation_scope_tasks`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeTask {
    pub id: String,
    pub scope_hash: String,
    pub generation: i64,
    pub task_kind: ScopeTaskKind,
    pub item_id: Option<String>,
    pub session_id: Option<String>,
    pub ref_code: String,
    pub origin: ScopeTaskOrigin,
    pub title: String,
    pub workspace_key: Option<String>,
    pub trigger_message_id: String,
    pub trigger_external_id: Option<String>,
    pub status: ScopeTaskStatus,
    pub milestone_count: i64,
    pub knowledge_truncated: bool,
    pub result_delivered_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Parameters for creating a new [`ScopeTask`].
#[derive(Debug, Clone)]
pub struct NewScopeTask<'a> {
    pub scope_hash: &'a str,
    pub generation: i64,
    pub task_kind: ScopeTaskKind,
    pub item_id: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub ref_code: &'a str,
    pub origin: ScopeTaskOrigin,
    pub title: &'a str,
    pub workspace_key: Option<&'a str>,
    pub trigger_message_id: &'a str,
    pub trigger_external_id: Option<&'a str>,
    pub now_ms: i64,
}

/// Persisted cumulative disclosure record (`conversation_scope_knowledge`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredScopeKnowledge {
    pub id: i64,
    pub scope_hash: String,
    pub generation: i64,
    pub task_id: Option<String>,
    pub entry_hash: String,
    pub record: ScopeKnowledgeRecord,
    pub created_at: i64,
}

/// Outcome returned when recording a cumulative knowledge entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordKnowledgeOutcome {
    Inserted { id: i64, entry_hash: String },
    Duplicate { entry_hash: String },
    Truncated,
}

/// Effective union of task knowledge and parent foreground generation knowledge (`N4.2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveKnowledgeBundle {
    pub records: Vec<StoredScopeKnowledge>,
    pub truncated: bool,
}

/// Generates a random 12-character lowercase hexadecimal reference code for `conversation_scope_tasks.ref_code`.
pub fn new_ref_code() -> String {
    let mut out = uuid::Uuid::new_v4().simple().to_string();
    out.truncate(SCOPE_REF_CODE_LEN);
    out
}

/// Formats `<generation>-<tail>` aligned with `conversation_scopes`'s `(generation, suffix)` CHECK.
pub fn format_generation_suffix(generation: i64, tail: &str) -> Result<String> {
    if generation < 1 {
        return Err(rejected(
            "generation suffix requires generation >= 1 (generation 0 uses NULL)",
        ));
    }
    validated_scope_part("suffix_tail", tail).map_err(map_val_err)?;
    if tail.trim() != tail {
        return Err(rejected(
            "suffix tail must not have leading or trailing whitespace",
        ));
    }
    Ok(format!("{generation}-{tail}"))
}

const SCOPE_COLUMNS: [&str; 22] = [
    "scope_hash",
    "workspace_id",
    "surface",
    "container_id",
    "scope_kind",
    "scope_key",
    "title",
    "connection_id",
    "owner_user_id",
    "generation",
    "suffix",
    "active_session_id",
    "active_item_id",
    "parent_scope_hash",
    "merged_into_scope_hash",
    "tool_scope_json",
    "knowledge_truncated",
    "mutation_seq",
    "state",
    "last_activity_at",
    "created_at",
    "updated_at",
];

fn scope_from_row(row: &crate::contract::Row<'_>) -> Result<ConversationScope> {
    let ws: String = row.get(1)?;
    let surface_raw: String = row.get(2)?;
    let surface = ScopeSurface::parse(&surface_raw)
        .ok_or_else(|| rejected(format!("unknown scope surface: {surface_raw}")))?;
    let kind_raw: String = row.get(4)?;
    let scope_kind = ScopeKind::parse(&kind_raw)
        .ok_or_else(|| rejected(format!("unknown scope_kind: {kind_raw}")))?;
    let tool_scope_json: Option<String> = row.get(15)?;
    let tool_scope = tool_scope_json
        .as_deref()
        .map(serde_json::from_str::<CommandToolScope>)
        .transpose()?;
    let state_raw: String = row.get(18)?;
    Ok(ConversationScope {
        scope_hash: row.get(0)?,
        workspace_id: WorkspaceId::from(ws),
        surface,
        container_id: row.get(3)?,
        scope_kind,
        scope_key: row.get(5)?,
        title: row.get(6)?,
        connection_id: row.get(7)?,
        owner_user_id: row.get(8)?,
        generation: row.get(9)?,
        suffix: row.get(10)?,
        active_session_id: row.get(11)?,
        active_item_id: row.get(12)?,
        parent_scope_hash: row.get(13)?,
        merged_into_scope_hash: row.get(14)?,
        tool_scope,
        knowledge_truncated: row.get::<i64>(16)? != 0,
        mutation_seq: row.get(17)?,
        state: ScopeState::parse(&state_raw)?,
        last_activity_at: row.get(19)?,
        created_at: row.get(20)?,
        updated_at: row.get(21)?,
    })
}

const MUTATION_COLUMNS: [&str; 4] = ["scope_hash", "seq", "mutation_hash", "created_at"];

fn mutation_from_row(row: &crate::contract::Row<'_>) -> Result<ScopeMutation> {
    Ok(ScopeMutation {
        scope_hash: row.get(0)?,
        seq: row.get(1)?,
        mutation_hash: row.get(2)?,
        created_at: row.get(3)?,
    })
}

const TURN_COLUMNS: [&str; 15] = [
    "id",
    "scope_hash",
    "generation",
    "turn_seq",
    "trigger_message_id",
    "trigger_external_id",
    "route_kind",
    "target_item_id",
    "reaction_emoji",
    "sent_message_count",
    "milestone_count",
    "final_sent",
    "status",
    "created_at",
    "delivered_at",
];

fn turn_from_row(row: &crate::contract::Row<'_>) -> Result<ScopeTurn> {
    let route_raw: String = row.get(6)?;
    let status_raw: String = row.get(12)?;
    Ok(ScopeTurn {
        id: row.get(0)?,
        scope_hash: row.get(1)?,
        generation: row.get(2)?,
        turn_seq: row.get(3)?,
        trigger_message_id: row.get(4)?,
        trigger_external_id: row.get(5)?,
        route_kind: TurnRouteKind::parse(&route_raw)?,
        target_item_id: row.get(7)?,
        reaction_emoji: row.get(8)?,
        sent_message_count: row.get(9)?,
        milestone_count: row.get(10)?,
        final_sent: row.get::<i64>(11)? != 0,
        status: TurnStatus::parse(&status_raw)?,
        created_at: row.get(13)?,
        delivered_at: row.get(14)?,
    })
}

const TASK_COLUMNS: [&str; 18] = [
    "id",
    "scope_hash",
    "generation",
    "task_kind",
    "item_id",
    "session_id",
    "ref_code",
    "origin",
    "title",
    "workspace_key",
    "trigger_message_id",
    "trigger_external_id",
    "status",
    "milestone_count",
    "knowledge_truncated",
    "result_delivered_at",
    "created_at",
    "updated_at",
];

fn task_from_row(row: &crate::contract::Row<'_>) -> Result<ScopeTask> {
    let kind_raw: String = row.get(3)?;
    let origin_raw: String = row.get(7)?;
    let status_raw: String = row.get(12)?;
    Ok(ScopeTask {
        id: row.get(0)?,
        scope_hash: row.get(1)?,
        generation: row.get(2)?,
        task_kind: ScopeTaskKind::parse(&kind_raw)?,
        item_id: row.get(4)?,
        session_id: row.get(5)?,
        ref_code: row.get(6)?,
        origin: ScopeTaskOrigin::parse(&origin_raw)?,
        title: row.get(8)?,
        workspace_key: row.get(9)?,
        trigger_message_id: row.get(10)?,
        trigger_external_id: row.get(11)?,
        status: ScopeTaskStatus::parse(&status_raw)?,
        milestone_count: row.get(13)?,
        knowledge_truncated: row.get::<i64>(14)? != 0,
        result_delivered_at: row.get(15)?,
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
    })
}

const KNOWLEDGE_COLUMNS: [&str; 7] = [
    "id",
    "scope_hash",
    "generation",
    "task_id",
    "entry_hash",
    "record_json",
    "created_at",
];

fn knowledge_from_row(row: &crate::contract::Row<'_>) -> Result<StoredScopeKnowledge> {
    let json_raw: String = row.get(5)?;
    let record: ScopeKnowledgeRecord = serde_json::from_str(&json_raw)?;
    Ok(StoredScopeKnowledge {
        id: row.get(0)?,
        scope_hash: row.get(1)?,
        generation: row.get(2)?,
        task_id: row.get(3)?,
        entry_hash: row.get(4)?,
        record,
        created_at: row.get(6)?,
    })
}

// ── conversation_scopes ─────────────────────────────────────────────────────

/// Opens a new scope if absent, or returns the existing row untouched (`ON CONFLICT DO NOTHING`).
pub fn open_or_get(w: &mut W<'_>, req: &OpenScope<'_>) -> Result<OpenScopeOutcome> {
    let scope_hash = req.scope_ref.scope_hash().map_err(map_val_err)?;
    validated_scope_part("owner_user_id", req.owner_user_id).map_err(map_val_err)?;
    match (req.scope_ref.surface, req.connection_id) {
        (ScopeSurface::Channel, None) => {
            return Err(rejected("channel scope requires connection_id on open"));
        }
        (ScopeSurface::Web, Some(_)) => {
            return Err(rejected("web scope must have connection_id = NULL"));
        }
        _ => {}
    }
    if let Some(conn) = req.connection_id {
        validated_scope_part("connection_id", conn).map_err(map_val_err)?;
    }
    if let Some(parent) = req.parent_scope_hash {
        validate_sha256_hex("parent_scope_hash", parent).map_err(map_val_err)?;
        if parent == scope_hash {
            return Err(rejected("parent_scope_hash cannot reference self"));
        }
        let parent_scope = get(w, parent)?
            .ok_or_else(|| StoreError::NotFound("parent conversation scope not found"))?;
        if parent_scope.workspace_id != req.scope_ref.workspace_id {
            return Err(rejected(
                "parent conversation scope must belong to the same workspace",
            ));
        }
    }
    let tool_scope_json = req.tool_scope.map(serde_json::to_string).transpose()?;
    let changed = w.exec(
        Query::insert()
            .into_table("conversation_scopes")
            .columns(SCOPE_COLUMNS)
            .values_panic([
                scope_hash.as_str().into(),
                req.scope_ref.workspace_id.as_str().into(),
                req.scope_ref.surface.as_str().into(),
                req.scope_ref.container_id.as_str().into(),
                req.scope_ref.kind.as_str().into(),
                req.scope_ref.key.as_str().into(),
                req.title.into(),
                req.connection_id.into(),
                req.owner_user_id.into(),
                0_i64.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                req.parent_scope_hash.into(),
                Option::<String>::None.into(),
                tool_scope_json.into(),
                0_i64.into(),
                0_i64.into(),
                ScopeState::Open.as_str().into(),
                req.now_ms.into(),
                req.now_ms.into(),
                req.now_ms.into(),
            ])
            .on_conflict(OnConflict::column("scope_hash").do_nothing().to_owned()),
    )?;
    let scope = get(w, &scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope missing after open_or_get"))?;
    Ok(OpenScopeOutcome {
        scope,
        created: changed > 0,
    })
}

/// Fetches a [`ConversationScope`] by primary key `scope_hash`.
pub fn get(r: &mut impl Read, scope_hash: &str) -> Result<Option<ConversationScope>> {
    r.one(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
        scope_from_row,
    )
}

/// Fetches a [`ConversationScope`] by computing `scope_ref.scope_hash()`.
pub fn get_by_ref(
    r: &mut impl Read,
    scope_ref: &ConversationScopeRef,
) -> Result<Option<ConversationScope>> {
    let hash = scope_ref.scope_hash().map_err(map_val_err)?;
    get(r, &hash)
}

/// Finds the scope currently bound to `active_session_id` via `conversation_scopes_active_session`.
pub fn get_by_active_session(
    r: &mut impl Read,
    session_id: &str,
) -> Result<Option<ConversationScope>> {
    r.one(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("active_session_id").is_not_null())
            .and_where(Expr::col("active_session_id").eq(session_id)),
        scope_from_row,
    )
}

/// Finds the scope currently bound to `active_item_id` via `conversation_scopes_active_item`.
pub fn get_by_active_item(r: &mut impl Read, item_id: &str) -> Result<Option<ConversationScope>> {
    r.one(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("active_item_id").is_not_null())
            .and_where(Expr::col("active_item_id").eq(item_id)),
        scope_from_row,
    )
}

/// Lists open scopes in `workspace_id` inactive before `inactive_before_ms`, oldest first.
pub fn list_idle_open(
    r: &mut impl Read,
    workspace_id: &str,
    inactive_before_ms: i64,
    limit: u64,
) -> Result<Vec<ConversationScope>> {
    r.all(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("workspace_id").eq(workspace_id))
            .and_where(Expr::col("state").eq(ScopeState::Open.as_str()))
            .and_where(Expr::col("last_activity_at").lt(inactive_before_ms))
            .order_by("last_activity_at", Order::Asc)
            .limit(limit),
        scope_from_row,
    )
}

/// Lists scopes directly merged into `target_scope_hash` via `conversation_scopes_merged`.
pub fn list_merged_into(
    r: &mut impl Read,
    target_scope_hash: &str,
) -> Result<Vec<ConversationScope>> {
    r.all(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("merged_into_scope_hash").is_not_null())
            .and_where(Expr::col("merged_into_scope_hash").eq(target_scope_hash)),
        scope_from_row,
    )
}

/// Follows `merged_into_scope_hash` up to [`MAX_SCOPE_MERGE_HOPS`], stopping on cycles or closed fallbacks.
pub fn resolve_merge_target(r: &mut impl Read, start_scope_hash: &str) -> Result<MergeResolution> {
    let mut visited = HashSet::with_capacity(MAX_SCOPE_MERGE_HOPS + 1);
    let mut current_hash = start_scope_hash.to_owned();
    let mut hops = 0usize;

    loop {
        if !visited.insert(current_hash.clone()) {
            return Ok(MergeResolution {
                terminal: None,
                hops,
                hop_limit_reached: false,
                cycle_detected: true,
            });
        }
        let Some(scope) = get(r, &current_hash)? else {
            return Ok(MergeResolution {
                terminal: None,
                hops,
                hop_limit_reached: false,
                cycle_detected: false,
            });
        };
        let next = match (scope.state, scope.merged_into_scope_hash.as_deref()) {
            (ScopeState::Merged, Some(next)) => next.to_owned(),
            _ => {
                return Ok(MergeResolution {
                    terminal: Some(scope),
                    hops,
                    hop_limit_reached: false,
                    cycle_detected: false,
                });
            }
        };
        if hops >= MAX_SCOPE_MERGE_HOPS {
            return Ok(MergeResolution {
                terminal: None,
                hops,
                hop_limit_reached: true,
                cycle_detected: false,
            });
        }
        hops += 1;
        current_hash = next;
    }
}

/// Updates `last_activity_at` and `updated_at` on `scope_hash`.
pub fn touch_activity(w: &mut W<'_>, scope_hash: &str, now_ms: i64) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("last_activity_at", now_ms)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
    )?;
    Ok(changed > 0)
}

/// Binds or clears `active_session_id` on `scope_hash`.
pub fn set_active_session(
    w: &mut W<'_>,
    scope_hash: &str,
    session_id: Option<&str>,
    now_ms: i64,
) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("active_session_id", session_id)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
    )?;
    Ok(changed > 0)
}

/// Binds or clears `active_item_id` on `scope_hash`.
pub fn set_active_item(
    w: &mut W<'_>,
    scope_hash: &str,
    item_id: Option<&str>,
    now_ms: i64,
) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("active_item_id", item_id)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
    )?;
    Ok(changed > 0)
}

/// Updates the serialized [`CommandToolScope`] snapshot on `scope_hash`.
pub fn set_tool_scope(
    w: &mut W<'_>,
    scope_hash: &str,
    tool_scope: Option<&CommandToolScope>,
    now_ms: i64,
) -> Result<bool> {
    let json = tool_scope.map(serde_json::to_string).transpose()?;
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("tool_scope_json", json)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
    )?;
    Ok(changed > 0)
}

/// Sets or clears a scope's non-merged lifecycle `state`.
pub fn set_state(w: &mut W<'_>, scope_hash: &str, state: ScopeState, now_ms: i64) -> Result<bool> {
    if state == ScopeState::Merged {
        return Err(rejected("use merge_into() to transition a scope to merged"));
    }
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("state", state.as_str())
            .value("merged_into_scope_hash", Option::<String>::None)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
    )?;
    Ok(changed > 0)
}

/// Marks `source_scope_hash` as `merged` into `target_scope_hash` and clears active bindings,
/// verifying both scopes exist, share `workspace_id` and `surface`, and form no merge cycle.
pub fn merge_into(
    w: &mut W<'_>,
    source_scope_hash: &str,
    target_scope_hash: &str,
    now_ms: i64,
) -> Result<bool> {
    if source_scope_hash == target_scope_hash {
        return Err(rejected("scope cannot merge into itself"));
    }
    let Some(src) = get(w, source_scope_hash)? else {
        return Err(StoreError::NotFound("source conversation scope not found"));
    };
    let Some(tgt) = get(w, target_scope_hash)? else {
        return Err(StoreError::NotFound("target conversation scope not found"));
    };
    if src.workspace_id != tgt.workspace_id {
        return Err(rejected(
            "cannot merge conversation scopes across different workspaces",
        ));
    }
    if src.surface != tgt.surface {
        return Err(rejected(
            "cannot merge conversation scopes across different surfaces",
        ));
    }

    let mut visited = HashSet::with_capacity(MAX_SCOPE_MERGE_HOPS + 1);
    let mut current = tgt;
    let mut hops = 0usize;
    loop {
        if current.scope_hash == source_scope_hash {
            return Err(rejected("merging scopes would create a cycle"));
        }
        if !visited.insert(current.scope_hash.clone()) {
            return Err(rejected("target scope merge chain contains a cycle"));
        }
        let Some(next_hash) = (current.effective_state() == ScopeState::Merged)
            .then_some(current.merged_into_scope_hash)
            .flatten()
        else {
            break;
        };
        if hops >= MAX_SCOPE_MERGE_HOPS {
            return Err(rejected(
                "target scope merge chain exceeds MAX_SCOPE_MERGE_HOPS",
            ));
        }
        hops += 1;
        current = get(w, &next_hash)?
            .ok_or_else(|| StoreError::NotFound("merged target scope not found in chain"))?;
    }

    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("state", ScopeState::Merged.as_str())
            .value("merged_into_scope_hash", target_scope_hash)
            .value("active_session_id", Option::<String>::None)
            .value("active_item_id", Option::<String>::None)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(source_scope_hash)),
    )?;
    Ok(changed > 0)
}

/// Deletes a scope row (cascading to mutations, turns, tasks, and knowledge).
pub fn delete(w: &mut W<'_>, scope_hash: &str) -> Result<bool> {
    let changed = w.exec(
        Query::delete()
            .from_table("conversation_scopes")
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
    )?;
    Ok(changed > 0)
}

// ── conversation_scope_mutations ────────────────────────────────────────────

/// Returns `true` if `mutation_hash` is already recorded in `scope_hash`'s replay ring.
pub fn has_mutation(r: &mut impl Read, scope_hash: &str, mutation_hash: &str) -> Result<bool> {
    let found: Option<i64> = r.one(
        Query::select()
            .column("seq")
            .from("conversation_scope_mutations")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("mutation_hash").eq(mutation_hash)),
        |row| row.get(0),
    )?;
    Ok(found.is_some())
}

/// Lists retained replay mutations for `scope_hash` ordered oldest-first via FIFO index.
pub fn list_mutations(r: &mut impl Read, scope_hash: &str) -> Result<Vec<ScopeMutation>> {
    r.all(
        Query::select()
            .columns(MUTATION_COLUMNS)
            .from("conversation_scope_mutations")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .order_by("seq", Order::Asc),
        mutation_from_row,
    )
}

/// Counts retained replay mutations for `scope_hash`.
pub fn count_mutations(r: &mut impl Read, scope_hash: &str) -> Result<i64> {
    let count: Option<i64> = r.one(
        Query::select()
            .expr(Expr::col("seq").count())
            .from("conversation_scope_mutations")
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
        |row| row.get(0),
    )?;
    Ok(count.unwrap_or(0))
}

fn trim_mutation_ring(w: &mut W<'_>, scope_hash: &str) -> Result<()> {
    let cutoff: Option<i64> = w.one(
        Query::select()
            .column("seq")
            .from("conversation_scope_mutations")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .order_by("seq", Order::Desc)
            .offset(MAX_SCOPE_MUTATION_HASHES as u64)
            .limit(1),
        |row| row.get(0),
    )?;
    if let Some(cutoff_seq) = cutoff {
        w.exec(
            Query::delete()
                .from_table("conversation_scope_mutations")
                .and_where(Expr::col("scope_hash").eq(scope_hash))
                .and_where(Expr::col("seq").lte(cutoff_seq)),
        )?;
    }
    Ok(())
}

/// Records `mutation_hash` for `scope_hash` and trims the FIFO ring to [`MAX_SCOPE_MUTATION_HASHES`].
pub fn record_mutation(
    w: &mut W<'_>,
    scope_hash: &str,
    mutation_hash: &str,
    now_ms: i64,
) -> Result<RecordMutationOutcome> {
    validate_sha256_hex("scope_hash", scope_hash).map_err(map_val_err)?;
    validate_sha256_hex("mutation_hash", mutation_hash).map_err(map_val_err)?;

    if has_mutation(w, scope_hash, mutation_hash)? {
        return Ok(RecordMutationOutcome::Duplicate);
    }

    let current_seq: Option<i64> = w.one(
        Query::select()
            .column("mutation_seq")
            .from("conversation_scopes")
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
        |row| row.get(0),
    )?;
    let Some(seq) = current_seq else {
        return Err(StoreError::NotFound("conversation scope not found"));
    };
    let next_seq = seq + 1;

    w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("mutation_seq", next_seq)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash)),
    )?;
    w.exec(
        Query::insert()
            .into_table("conversation_scope_mutations")
            .columns(MUTATION_COLUMNS)
            .values_panic([
                scope_hash.into(),
                next_seq.into(),
                mutation_hash.into(),
                now_ms.into(),
            ]),
    )?;
    trim_mutation_ring(w, scope_hash)?;
    Ok(RecordMutationOutcome::Inserted { seq: next_seq })
}

/// Atomically bumps `generation`, assigns `<gen>-<tail>` `suffix`, clears `active_session_id`
/// and `knowledge_truncated`, cancels prior-generation `queued` turns, and records
/// `mutation_hash` for replay dedup in one transaction.
///
/// Rejects scopes whose effective state is [`ScopeState::Merged`] (still pointing to an active
/// merge target); scopes whose merge target was deleted (`effective_state() == Closed`) reset
/// back to [`ScopeState::Open`].
pub fn reset_generation(
    w: &mut W<'_>,
    req: &ResetGeneration<'_>,
) -> Result<ResetGenerationOutcome> {
    validate_sha256_hex("scope_hash", req.scope_hash).map_err(map_val_err)?;
    validate_sha256_hex("mutation_hash", req.mutation_hash).map_err(map_val_err)?;

    let scope = get(w, req.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if has_mutation(w, req.scope_hash, req.mutation_hash)? {
        return Ok(ResetGenerationOutcome::Duplicate { scope });
    }
    if scope.effective_state() == ScopeState::Merged {
        return Err(rejected(
            "cannot reset generation on a merged scope; resolve merge target first",
        ));
    }

    let new_generation = scope.generation + 1;
    let new_suffix = format_generation_suffix(new_generation, req.suffix_tail)?;
    let next_seq = scope.mutation_seq + 1;

    w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("generation", new_generation)
            .value("suffix", new_suffix.as_str())
            .value("active_session_id", Option::<String>::None)
            .value("knowledge_truncated", 0_i64)
            .value("mutation_seq", next_seq)
            .value("state", ScopeState::Open.as_str())
            .value("merged_into_scope_hash", Option::<String>::None)
            .value("last_activity_at", req.now_ms)
            .value("updated_at", req.now_ms)
            .and_where(Expr::col("scope_hash").eq(req.scope_hash)),
    )?;
    w.exec(
        Query::update()
            .table("conversation_scope_turns")
            .value("status", TurnStatus::Cancelled.as_str())
            .and_where(Expr::col("scope_hash").eq(req.scope_hash))
            .and_where(Expr::col("status").eq(TurnStatus::Queued.as_str()))
            .and_where(Expr::col("generation").lte(scope.generation)),
    )?;
    w.exec(
        Query::insert()
            .into_table("conversation_scope_mutations")
            .columns(MUTATION_COLUMNS)
            .values_panic([
                req.scope_hash.into(),
                next_seq.into(),
                req.mutation_hash.into(),
                req.now_ms.into(),
            ]),
    )?;
    trim_mutation_ring(w, req.scope_hash)?;

    let updated = get(w, req.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope missing after reset"))?;
    Ok(ResetGenerationOutcome::Reset {
        scope: updated,
        previous_generation: scope.generation,
        previous_session_id: scope.active_session_id,
    })
}

// ── conversation_scope_turns ────────────────────────────────────────────────

/// Inserts a queued turn in `(scope_hash, generation)`, assigning `MAX(turn_seq)+1` if omitted.
pub fn enqueue_turn(w: &mut W<'_>, req: &NewScopeTurn<'_>) -> Result<ScopeTurn> {
    validate_sha256_hex("scope_hash", req.scope_hash).map_err(map_val_err)?;
    validated_scope_part("trigger_message_id", req.trigger_message_id).map_err(map_val_err)?;
    if req.generation < 0 {
        return Err(rejected("turn generation must be >= 0"));
    }

    let turn_seq = match req.turn_seq {
        Some(seq) if seq >= 1 => seq,
        Some(_) => return Err(rejected("turn_seq must be >= 1")),
        None => {
            let max_seq: Option<i64> = w.one(
                Query::select()
                    .column("turn_seq")
                    .from("conversation_scope_turns")
                    .and_where(Expr::col("scope_hash").eq(req.scope_hash))
                    .and_where(Expr::col("generation").eq(req.generation))
                    .order_by("turn_seq", Order::Desc)
                    .limit(1),
                |row| row.get(0),
            )?;
            max_seq.unwrap_or(0) + 1
        }
    };

    let id = crate::uid("cst");
    w.exec(
        Query::insert()
            .into_table("conversation_scope_turns")
            .columns(TURN_COLUMNS)
            .values_panic([
                id.as_str().into(),
                req.scope_hash.into(),
                req.generation.into(),
                turn_seq.into(),
                req.trigger_message_id.into(),
                req.trigger_external_id.into(),
                req.route_kind.as_str().into(),
                req.target_item_id.into(),
                req.reaction_emoji.into(),
                0_i64.into(),
                0_i64.into(),
                0_i64.into(),
                TurnStatus::Queued.as_str().into(),
                req.now_ms.into(),
                Option::<i64>::None.into(),
            ]),
    )?;
    get_turn(w, &id)?.ok_or_else(|| StoreError::NotFound("scope turn missing after enqueue"))
}

/// Fetches a [`ScopeTurn`] by primary key `id`.
pub fn get_turn(r: &mut impl Read, id: &str) -> Result<Option<ScopeTurn>> {
    r.one(
        Query::select()
            .columns(TURN_COLUMNS)
            .from("conversation_scope_turns")
            .and_where(Expr::col("id").eq(id)),
        turn_from_row,
    )
}

/// Finds the non-reclassified turn in `scope_hash` matching `trigger_message_id` (`N2.5`).
pub fn get_active_turn_by_trigger(
    r: &mut impl Read,
    scope_hash: &str,
    trigger_message_id: &str,
) -> Result<Option<ScopeTurn>> {
    r.one(
        Query::select()
            .columns(TURN_COLUMNS)
            .from("conversation_scope_turns")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("trigger_message_id").eq(trigger_message_id))
            .and_where(Expr::cust(SQL_TURN_ACTIVE_PREDICATE)),
        turn_from_row,
    )
}

/// Lists turns for `scope_hash` in `status` ordered by `turn_seq ASC`.
pub fn list_turns_by_scope_status(
    r: &mut impl Read,
    scope_hash: &str,
    status: TurnStatus,
) -> Result<Vec<ScopeTurn>> {
    r.all(
        Query::select()
            .columns(TURN_COLUMNS)
            .from("conversation_scope_turns")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("status").eq(status.as_str()))
            .order_by("turn_seq", Order::Asc),
        turn_from_row,
    )
}

/// Lists `queued` and `running` turns across all scopes for startup recovery sweep.
pub fn list_pending_turns(r: &mut impl Read, limit: u64) -> Result<Vec<ScopeTurn>> {
    r.all(
        Query::select()
            .columns(TURN_COLUMNS)
            .from("conversation_scope_turns")
            .and_where(Expr::cust(SQL_TURN_PENDING_PREDICATE))
            .order_by("created_at", Order::Asc)
            .limit(limit),
        turn_from_row,
    )
}

/// Lists turns triggered by `trigger_message_id` across scopes via `conversation_scope_turns_trigger_msg`.
pub fn list_turns_by_trigger_message(
    r: &mut impl Read,
    trigger_message_id: &str,
) -> Result<Vec<ScopeTurn>> {
    r.all(
        Query::select()
            .columns(TURN_COLUMNS)
            .from("conversation_scope_turns")
            .and_where(Expr::col("trigger_message_id").eq(trigger_message_id)),
        turn_from_row,
    )
}

/// Updates a turn's lifecycle `status`, optional `target_item_id`, and `delivered_at`.
pub fn update_turn_status(
    w: &mut W<'_>,
    id: &str,
    status: TurnStatus,
    target_item_id: Option<&str>,
    delivered_at: Option<i64>,
) -> Result<bool> {
    let mut q = Query::update();
    q.table("conversation_scope_turns")
        .value("status", status.as_str())
        .and_where(Expr::col("id").eq(id));
    if let Some(item_id) = target_item_id {
        q.value("target_item_id", item_id);
    }
    if let Some(ts) = delivered_at {
        q.value("delivered_at", ts);
    }
    let changed = w.exec(&q)?;
    Ok(changed > 0)
}

/// Increments a turn's `sent_message_count` and optional `milestone_count` / `final_sent` counters.
pub fn record_turn_send(
    w: &mut W<'_>,
    id: &str,
    is_milestone: bool,
    is_final: bool,
    delivered_at: Option<i64>,
) -> Result<bool> {
    let Some(turn) = get_turn(w, id)? else {
        return Ok(false);
    };
    let sent_count = turn.sent_message_count + 1;
    let milestone_count = turn.milestone_count + i64::from(is_milestone);
    let final_sent = i64::from(turn.final_sent || is_final);
    let mut q = Query::update();
    q.table("conversation_scope_turns")
        .value("sent_message_count", sent_count)
        .value("milestone_count", milestone_count)
        .value("final_sent", final_sent)
        .and_where(Expr::col("id").eq(id));
    if is_final && let Some(ts) = delivered_at {
        q.value("delivered_at", ts);
    }
    let changed = w.exec(&q)?;
    Ok(changed > 0)
}

/// Records the instant acknowledgment emoji chosen for a turn.
pub fn set_turn_reaction(w: &mut W<'_>, id: &str, reaction_emoji: Option<&str>) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("conversation_scope_turns")
            .value("reaction_emoji", reaction_emoji)
            .and_where(Expr::col("id").eq(id)),
    )?;
    Ok(changed > 0)
}

// ── conversation_scope_tasks ────────────────────────────────────────────────

/// Inserts a background [`ScopeTask`], validating `item`/`research` invariants (`N2.1`, `N2.3`, `N2.4`).
pub fn create_task(w: &mut W<'_>, req: &NewScopeTask<'_>) -> Result<ScopeTask> {
    validate_sha256_hex("scope_hash", req.scope_hash).map_err(map_val_err)?;
    validated_scope_part("trigger_message_id", req.trigger_message_id).map_err(map_val_err)?;
    if req.generation < 0 {
        return Err(rejected("task generation must be >= 0"));
    }
    validated_scope_part("ref_code", req.ref_code).map_err(map_val_err)?;
    if req.ref_code.chars().any(char::is_whitespace) {
        return Err(rejected("ref_code must not contain whitespace"));
    }
    if req.ref_code.chars().count() != SCOPE_REF_CODE_LEN {
        return Err(rejected(format!(
            "ref_code must be {SCOPE_REF_CODE_LEN} characters"
        )));
    }
    match req.task_kind {
        ScopeTaskKind::Item => {
            if req.item_id.is_none() {
                return Err(rejected("item scope task requires item_id"));
            }
            if let Some(wk) = req.workspace_key {
                validate_workspace_key(wk).map_err(map_val_err)?;
            }
        }
        ScopeTaskKind::Research => {
            if req.item_id.is_some() {
                return Err(rejected("research scope task must have item_id = NULL"));
            }
            if req.workspace_key.is_some() {
                return Err(rejected(
                    "research scope task must have workspace_key = NULL",
                ));
            }
            if req.session_id.is_none() {
                return Err(rejected("running research scope task requires session_id"));
            }
        }
    }

    let scope = get(w, req.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    let initial_knowledge_truncated =
        i64::from(scope.generation == req.generation && scope.knowledge_truncated);

    let id = crate::uid("csk");
    w.exec(
        Query::insert()
            .into_table("conversation_scope_tasks")
            .columns(TASK_COLUMNS)
            .values_panic([
                id.as_str().into(),
                req.scope_hash.into(),
                req.generation.into(),
                req.task_kind.as_str().into(),
                req.item_id.into(),
                req.session_id.into(),
                req.ref_code.into(),
                req.origin.as_str().into(),
                req.title.into(),
                req.workspace_key.into(),
                req.trigger_message_id.into(),
                req.trigger_external_id.into(),
                ScopeTaskStatus::Running.as_str().into(),
                0_i64.into(),
                initial_knowledge_truncated.into(),
                Option::<i64>::None.into(),
                req.now_ms.into(),
                req.now_ms.into(),
            ]),
    )?;
    get_task(w, &id)?.ok_or_else(|| StoreError::NotFound("scope task missing after create"))
}

/// Fetches a [`ScopeTask`] by primary key `id`.
pub fn get_task(r: &mut impl Read, id: &str) -> Result<Option<ScopeTask>> {
    r.one(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("id").eq(id)),
        task_from_row,
    )
}

/// Looks up a [`ScopeTask`] by `(scope_hash, ref_code)`.
pub fn get_task_by_ref(
    r: &mut impl Read,
    scope_hash: &str,
    ref_code: &str,
) -> Result<Option<ScopeTask>> {
    r.one(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("ref_code").eq(ref_code)),
        task_from_row,
    )
}

/// Looks up a background [`ScopeTask`] by unique `item_id`.
pub fn get_task_by_item(r: &mut impl Read, item_id: &str) -> Result<Option<ScopeTask>> {
    r.one(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("item_id").is_not_null())
            .and_where(Expr::col("item_id").eq(item_id)),
        task_from_row,
    )
}

/// Finds the currently running task locking `workspace_key` via `conversation_scope_tasks_workspace_busy`.
pub fn get_running_task_by_workspace_key(
    r: &mut impl Read,
    workspace_key: &str,
) -> Result<Option<ScopeTask>> {
    r.one(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("workspace_key").is_not_null())
            .and_where(Expr::col("workspace_key").eq(workspace_key))
            .and_where(Expr::cust(SQL_TASK_RUNNING_PREDICATE)),
        task_from_row,
    )
}

/// Lists background tasks for `scope_hash` matching `status`.
pub fn list_tasks_by_scope_status(
    r: &mut impl Read,
    scope_hash: &str,
    status: ScopeTaskStatus,
) -> Result<Vec<ScopeTask>> {
    r.all(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("status").eq(status.as_str())),
        task_from_row,
    )
}

/// Lists all currently running background tasks across scopes for startup recovery sweep.
pub fn list_running_tasks(r: &mut impl Read) -> Result<Vec<ScopeTask>> {
    r.all(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::cust(SQL_TASK_RUNNING_PREDICATE)),
        task_from_row,
    )
}

/// Updates a task's status, optional `result_delivered_at`, and `updated_at`.
///
/// Rejects transitioning a `research` task back to `running` once its `session_id` has been cleared.
pub fn update_task_status(
    w: &mut W<'_>,
    id: &str,
    status: ScopeTaskStatus,
    result_delivered_at: Option<i64>,
    now_ms: i64,
) -> Result<bool> {
    let Some(task) = get_task(w, id)? else {
        return Ok(false);
    };
    if status == ScopeTaskStatus::Running
        && task.task_kind == ScopeTaskKind::Research
        && task.session_id.is_none()
    {
        return Err(rejected(
            "cannot set research scope task to running without session_id",
        ));
    }
    let mut q = Query::update();
    q.table("conversation_scope_tasks")
        .value("status", status.as_str())
        .value("updated_at", now_ms)
        .and_where(Expr::col("id").eq(id));
    if let Some(ts) = result_delivered_at {
        q.value("result_delivered_at", ts);
    }
    let changed = w.exec(&q)?;
    Ok(changed > 0)
}

/// Increments a task's delivered `milestone_count` by 1.
pub fn increment_task_milestone(w: &mut W<'_>, id: &str, now_ms: i64) -> Result<bool> {
    let Some(task) = get_task(w, id)? else {
        return Ok(false);
    };
    let changed = w.exec(
        Query::update()
            .table("conversation_scope_tasks")
            .value("milestone_count", task.milestone_count + 1)
            .value("updated_at", now_ms)
            .and_where(Expr::col("id").eq(id)),
    )?;
    Ok(changed > 0)
}

// ── conversation_scope_knowledge ────────────────────────────────────────────

/// Records a deduplicated foreground [`ScopeKnowledgeRecord`] for `(scope_hash, generation)`,
/// setting `conversation_scopes.knowledge_truncated = 1` if [`MAX_KNOWLEDGE_RECORDS_PER_GENERATION`] is reached.
pub fn record_foreground_knowledge(
    w: &mut W<'_>,
    scope_hash: &str,
    generation: i64,
    record: &ScopeKnowledgeRecord,
    now_ms: i64,
) -> Result<RecordKnowledgeOutcome> {
    validate_sha256_hex("scope_hash", scope_hash).map_err(map_val_err)?;
    if generation < 0 {
        return Err(rejected("knowledge generation must be >= 0"));
    }
    if get(w, scope_hash)?.is_none() {
        return Err(StoreError::NotFound("conversation scope not found"));
    }

    let entry_hash = record.entry_hash();
    let existing: Option<i64> = w.one(
        Query::select()
            .column("id")
            .from("conversation_scope_knowledge")
            .and_where(Expr::col("task_id").is_null())
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("generation").eq(generation))
            .and_where(Expr::col("entry_hash").eq(entry_hash.as_str())),
        |row| row.get(0),
    )?;
    if existing.is_some() {
        return Ok(RecordKnowledgeOutcome::Duplicate { entry_hash });
    }

    let count: i64 = w
        .one(
            Query::select()
                .expr(Expr::col("id").count())
                .from("conversation_scope_knowledge")
                .and_where(Expr::col("task_id").is_null())
                .and_where(Expr::col("scope_hash").eq(scope_hash))
                .and_where(Expr::col("generation").eq(generation)),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    if count >= MAX_KNOWLEDGE_RECORDS_PER_GENERATION as i64 {
        w.exec(
            Query::update()
                .table("conversation_scopes")
                .value("knowledge_truncated", 1_i64)
                .value("updated_at", now_ms)
                .and_where(Expr::col("scope_hash").eq(scope_hash))
                .and_where(Expr::col("generation").eq(generation)),
        )?;
        w.exec(
            Query::update()
                .table("conversation_scope_tasks")
                .value("knowledge_truncated", 1_i64)
                .value("updated_at", now_ms)
                .and_where(Expr::col("scope_hash").eq(scope_hash))
                .and_where(Expr::col("status").eq(ScopeTaskStatus::Running.as_str()))
                .and_where(Expr::col("generation").eq(generation)),
        )?;
        return Ok(RecordKnowledgeOutcome::Truncated);
    }

    let record_json = serde_json::to_string(record)?;
    w.exec(
        Query::insert()
            .into_table("conversation_scope_knowledge")
            .columns([
                "scope_hash",
                "generation",
                "task_id",
                "entry_hash",
                "record_json",
                "created_at",
            ])
            .values_panic([
                scope_hash.into(),
                generation.into(),
                Option::<String>::None.into(),
                entry_hash.as_str().into(),
                record_json.as_str().into(),
                now_ms.into(),
            ]),
    )?;
    let id = w
        .one(
            Query::select()
                .column("id")
                .from("conversation_scope_knowledge")
                .and_where(Expr::col("task_id").is_null())
                .and_where(Expr::col("scope_hash").eq(scope_hash))
                .and_where(Expr::col("generation").eq(generation))
                .and_where(Expr::col("entry_hash").eq(entry_hash.as_str())),
            |row| row.get(0),
        )?
        .ok_or_else(|| StoreError::NotFound("foreground knowledge missing after insert"))?;
    Ok(RecordKnowledgeOutcome::Inserted { id, entry_hash })
}

/// Records a deduplicated [`ScopeKnowledgeRecord`] bound to `task_id` (using `task.generation`, `N4.2`).
pub fn record_task_knowledge(
    w: &mut W<'_>,
    task_id: &str,
    record: &ScopeKnowledgeRecord,
    now_ms: i64,
) -> Result<RecordKnowledgeOutcome> {
    let task = get_task(w, task_id)?.ok_or_else(|| StoreError::NotFound("scope task not found"))?;
    let entry_hash = record.entry_hash();

    let existing: Option<i64> = w.one(
        Query::select()
            .column("id")
            .from("conversation_scope_knowledge")
            .and_where(Expr::col("task_id").is_not_null())
            .and_where(Expr::col("task_id").eq(task_id))
            .and_where(Expr::col("entry_hash").eq(entry_hash.as_str())),
        |row| row.get(0),
    )?;
    if existing.is_some() {
        return Ok(RecordKnowledgeOutcome::Duplicate { entry_hash });
    }

    let count: i64 = w
        .one(
            Query::select()
                .expr(Expr::col("id").count())
                .from("conversation_scope_knowledge")
                .and_where(Expr::col("task_id").is_not_null())
                .and_where(Expr::col("task_id").eq(task_id)),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    if count >= MAX_KNOWLEDGE_RECORDS_PER_GENERATION as i64 {
        w.exec(
            Query::update()
                .table("conversation_scope_tasks")
                .value("knowledge_truncated", 1_i64)
                .value("updated_at", now_ms)
                .and_where(Expr::col("id").eq(task_id)),
        )?;
        return Ok(RecordKnowledgeOutcome::Truncated);
    }

    let record_json = serde_json::to_string(record)?;
    w.exec(
        Query::insert()
            .into_table("conversation_scope_knowledge")
            .columns([
                "scope_hash",
                "generation",
                "task_id",
                "entry_hash",
                "record_json",
                "created_at",
            ])
            .values_panic([
                task.scope_hash.as_str().into(),
                task.generation.into(),
                task_id.into(),
                entry_hash.as_str().into(),
                record_json.as_str().into(),
                now_ms.into(),
            ]),
    )?;
    let id = w
        .one(
            Query::select()
                .column("id")
                .from("conversation_scope_knowledge")
                .and_where(Expr::col("task_id").is_not_null())
                .and_where(Expr::col("task_id").eq(task_id))
                .and_where(Expr::col("entry_hash").eq(entry_hash.as_str())),
            |row| row.get(0),
        )?
        .ok_or_else(|| StoreError::NotFound("task knowledge missing after insert"))?;
    Ok(RecordKnowledgeOutcome::Inserted { id, entry_hash })
}

/// Lists foreground knowledge records for `(scope_hash, generation)` where `task_id IS NULL`.
pub fn list_foreground_knowledge(
    r: &mut impl Read,
    scope_hash: &str,
    generation: i64,
) -> Result<Vec<StoredScopeKnowledge>> {
    r.all(
        Query::select()
            .columns(KNOWLEDGE_COLUMNS)
            .from("conversation_scope_knowledge")
            .and_where(Expr::col("task_id").is_null())
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("generation").eq(generation))
            .order_by("id", Order::Asc),
        knowledge_from_row,
    )
}

/// Lists task-scoped knowledge records for `task_id` where `task_id IS NOT NULL`.
pub fn list_task_knowledge(r: &mut impl Read, task_id: &str) -> Result<Vec<StoredScopeKnowledge>> {
    r.all(
        Query::select()
            .columns(KNOWLEDGE_COLUMNS)
            .from("conversation_scope_knowledge")
            .and_where(Expr::col("task_id").is_not_null())
            .and_where(Expr::col("task_id").eq(task_id))
            .order_by("id", Order::Asc),
        knowledge_from_row,
    )
}

/// Loads the union of parent foreground knowledge for `(task.scope_hash, task.generation)` and
/// task knowledge for `task_id`, deduplicated by `entry_hash` (`N4.2`).
pub fn list_effective_task_knowledge(
    r: &mut impl Read,
    task_id: &str,
) -> Result<EffectiveKnowledgeBundle> {
    let task = get_task(r, task_id)?.ok_or_else(|| StoreError::NotFound("scope task not found"))?;
    let scope = get(r, &task.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;

    let fg = list_foreground_knowledge(r, &task.scope_hash, task.generation)?;
    let own = list_task_knowledge(r, task_id)?;

    let scope_same_gen_truncated = scope.generation == task.generation && scope.knowledge_truncated;
    let truncated = task.knowledge_truncated || scope_same_gen_truncated;

    let mut seen = HashSet::with_capacity(fg.len() + own.len());
    let mut records = Vec::with_capacity(fg.len() + own.len());
    for entry in fg.into_iter().chain(own) {
        if seen.insert(entry.entry_hash.clone()) {
            records.push(entry);
        }
    }
    Ok(EffectiveKnowledgeBundle { records, truncated })
}
