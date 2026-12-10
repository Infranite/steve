//! Durable repositories for platform-neutral multi-turn conversation scopes,
//! replay-dedup mutation rings, serial turns, background scope tasks, and
//! cumulative disclosure knowledge entries.

use std::collections::{HashSet, VecDeque};

use sea_query::{
    Alias, Expr, ExprTrait, Func, OnConflict, Order, Query, SelectStatement, UpdateStatement,
};
use steve_types::{
    CommandBoundary, CommandToolScope, CommandToolTier, ConversationScopeRef, Level,
    MAX_BACKGROUND_TASKS_CEILING, MAX_KNOWLEDGE_RECORDS_PER_GENERATION, MAX_SCOPE_MERGE_HOPS,
    MAX_SCOPE_MUTATION_HASHES, SCOPE_REF_CODE_LEN, ScopeKind, ScopeKnowledgeRecord, ScopeSurface,
    ScopeValidationError, WorkspaceId, validate_sha256_hex, validate_workspace_key,
    validated_scope_part,
};

use crate::contract::Q;
use crate::{Read, Result, StoreError, W};

/// Upper bound enforced on paginated conversation-scope list queries.
pub const MAX_SCOPE_LIST_LIMIT: u64 = 1000;
/// Maximum ancestor rows scanned when validating inbound chain depth during [`merge_into`].
const MAX_MERGE_INBOUND_SCAN: usize = 4096;

fn rejected(msg: impl Into<String>) -> StoreError {
    StoreError::Rejected(msg.into())
}

fn map_val_err(err: ScopeValidationError) -> StoreError {
    StoreError::Rejected(err.to_string())
}

fn checked_add_one_i64(value: i64, label: &str) -> Result<i64> {
    value
        .checked_add(1)
        .ok_or_else(|| rejected(format!("{label} overflow")))
}

fn clamp_list_limit(limit: u64) -> Option<u64> {
    (limit > 0).then(|| std::cmp::min(limit, MAX_SCOPE_LIST_LIMIT))
}

// ── Global MVCC row-lock hierarchy (#1262) ──────────────────────────────────
// To prevent deadlocks under PostgreSQL `READ COMMITTED`, exclusive locks in
// this module are ALWAYS acquired in strictly ascending level order:
//   Level 1: `workspaces(id)`                — `merge_into` (serializes all workspace merges)
//   Level 2: `conversation_scopes(scope_hash)` — `record_mutation`, `reset_generation`,
//                                                `tighten_and_reset_generation`, `enqueue_turn`,
//                                                `claim_next_queued_turn`, `record_turn_send`,
//                                                `create_task`, `record_foreground_knowledge`,
//                                                `set_active_session_if_generation`,
//                                                `expire_scope_if_idle`
//   Level 3: `conversation_scope_tasks(id)`  — `record_task_knowledge` (after locking its
//                                              immutable parent Level-2 scope row first so
//                                              PostgreSQL's implicit `FOR KEY SHARE` FK check on
//                                              `conversation_scope_knowledge.scope_hash` cannot
//                                              deadlock against `record_foreground_knowledge`'s
//                                              Level-2 `FOR NO KEY UPDATE` -> Level-3 task update)
// No helper holding a Level 3 lock may acquire a Level 1 or Level 2 lock, and
// no helper holding a Level 2 lock may acquire a Level 1 lock. SQLite write
// transactions already serialize globally under `BEGIN IMMEDIATE`.

fn lock_workspace_row(w: &mut W<'_>, ws: &str) -> Result<()> {
    if !w.lock_row_exclusive("workspaces", None, "id", ws)? {
        return Err(StoreError::NotFound("workspace not found"));
    }
    Ok(())
}

fn lock_scope_row(w: &mut W<'_>, ws: &str, scope_hash: &str) -> Result<()> {
    if !w.lock_row_exclusive(
        "conversation_scopes",
        Some(("workspace_id", ws)),
        "scope_hash",
        scope_hash,
    )? {
        return Err(StoreError::NotFound("conversation scope not found"));
    }
    Ok(())
}

fn lock_task_row(w: &mut W<'_>, task_id: &str) -> Result<()> {
    if !w.lock_row_exclusive("conversation_scope_tasks", None, "id", task_id)? {
        return Err(StoreError::NotFound("scope task not found"));
    }
    Ok(())
}

/// Returns a workspace's configured item key prefix (e.g. `"ST"`), if the workspace exists.
pub fn workspace_item_prefix(r: &mut impl Read, ws: &str) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("item_prefix")
            .from("workspaces")
            .and_where(Expr::col("id").eq(ws))
            .limit(1),
        |row| row.get(0),
    )
}

/// Looks up `(id, title)` for an item owned by workspace `ws`.
pub fn item_ref_by_id(
    r: &mut impl Read,
    ws: &str,
    item_id: &str,
) -> Result<Option<(String, String)>> {
    r.one(
        Query::select()
            .columns(["id", "title"])
            .from("items")
            .and_where(Expr::col("id").eq(item_id))
            .and_where(Expr::col("workspace_id").eq(ws))
            .limit(1),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

/// Looks up `(id, title)` for an item numbered `no` inside workspace `ws`.
pub fn item_ref_by_no(r: &mut impl Read, ws: &str, no: i64) -> Result<Option<(String, String)>> {
    r.one(
        Query::select()
            .columns(["id", "title"])
            .from("items")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("no").eq(no))
            .limit(1),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

fn ensure_entity_in_workspace(
    r: &mut impl Read,
    table: &'static str,
    id: &str,
    ws: &str,
    not_found_msg: &'static str,
) -> Result<()> {
    let found: Option<String> = r.one(
        Query::select()
            .column("id")
            .from(table)
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("workspace_id").eq(ws)),
        |row| row.get(0),
    )?;
    if found.is_none() {
        return Err(StoreError::NotFound(not_found_msg));
    }
    Ok(())
}

fn scope_in_workspace(r: &mut impl Read, ws: &str, scope_hash: &str) -> Result<bool> {
    let found: Option<String> = r.one(
        Query::select()
            .column("scope_hash")
            .from("conversation_scopes")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
        |row| row.get(0),
    )?;
    Ok(found.is_some())
}

fn scope_in_ws_exists(table: &'static str, ws: &str) -> Expr {
    Expr::exists(
        Query::select()
            .column((Alias::new("conversation_scopes"), Alias::new("scope_hash")))
            .from("conversation_scopes")
            .and_where(
                Expr::col((Alias::new("conversation_scopes"), Alias::new("scope_hash")))
                    .equals((Alias::new(table), Alias::new("scope_hash"))),
            )
            .and_where(
                Expr::col((
                    Alias::new("conversation_scopes"),
                    Alias::new("workspace_id"),
                ))
                .eq(ws),
            )
            .take(),
    )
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

/// Effective union of task knowledge and parent foreground generation knowledge (#1262).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveKnowledgeBundle {
    pub records: Vec<StoredScopeKnowledge>,
    pub truncated: bool,
}

/// Outcome of [`try_record_turn_send`] when recording a foreground turn outbound send under
/// explicit per-turn message and milestone bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordTurnSendOutcome {
    Recorded,
    AlreadyFinal,
    MessageLimitReached,
    MilestoneLimitReached,
    NotRunning,
    StaleGeneration,
}

/// Outcome of [`create_task_bounded`] when inserting a background scope task under concurrency and
/// workspace mutual-exclusion guarantees.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum CreateTaskOutcome {
    Created(ScopeTask),
    CapExceeded,
    /// Another running task holds `workspace_key`. `conflicting_ref` is populated strictly when the
    /// conflicting task resides in the caller's workspace; cross-workspace conflicts always yield `None`.
    WorkspaceBusy {
        conflicting_ref: Option<String>,
    },
    ScopeNotOpen,
    StaleGeneration,
}

/// Generates a random 12-character lowercase hexadecimal reference code for `conversation_scope_tasks.ref_code`.
pub fn new_ref_code() -> String {
    let mut out = uuid::Uuid::new_v4().simple().to_string();
    out.truncate(SCOPE_REF_CODE_LEN);
    out
}

/// Formats `<generation>-<uuid_v4>` aligned with `conversation_scopes`'s `(generation, suffix)` CHECK.
/// Delegates to [`steve_types::format_generation_suffix`], mapping validation failures to [`StoreError::Rejected`].
pub fn format_generation_suffix(generation: i64, tail: &str) -> Result<String> {
    steve_types::format_generation_suffix(generation, tail).map_err(map_val_err)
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
/// Verifies same-workspace ownership for `connection_id`, `tool_scope.ws`, and `parent_scope_hash`.
pub fn open_or_get(w: &mut W<'_>, req: &OpenScope<'_>) -> Result<OpenScopeOutcome> {
    let ws = req.scope_ref.workspace_id.as_str();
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
        ensure_entity_in_workspace(w, "connections", conn, ws, "connection not found")?;
    }
    if let Some(ts) = req.tool_scope
        && ts.ws != ws
    {
        return Err(StoreError::NotFound("tool_scope workspace not found"));
    }
    if let Some(parent) = req.parent_scope_hash {
        validate_sha256_hex("parent_scope_hash", parent).map_err(map_val_err)?;
        if parent == scope_hash {
            return Err(rejected("parent_scope_hash cannot reference self"));
        }
        if get(w, ws, parent)?.is_none() {
            return Err(StoreError::NotFound("parent conversation scope not found"));
        }
    }
    let tool_scope_json = req.tool_scope.map(serde_json::to_string).transpose()?;
    let changed = w.exec(
        Query::insert()
            .into_table("conversation_scopes")
            .columns(SCOPE_COLUMNS)
            .values_panic([
                scope_hash.as_str().into(),
                ws.into(),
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
    let scope = get(w, ws, &scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope missing after open_or_get"))?;
    Ok(OpenScopeOutcome {
        scope,
        created: changed > 0,
    })
}

/// Fetches a [`ConversationScope`] in workspace `ws` by primary key `scope_hash`.
pub fn get(r: &mut impl Read, ws: &str, scope_hash: &str) -> Result<Option<ConversationScope>> {
    r.one(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
        scope_from_row,
    )
}

/// Fetches a [`ConversationScope`] by computing `scope_ref.scope_hash()` scoped to `scope_ref.workspace_id`.
pub fn get_by_ref(
    r: &mut impl Read,
    scope_ref: &ConversationScopeRef,
) -> Result<Option<ConversationScope>> {
    let hash = scope_ref.scope_hash().map_err(map_val_err)?;
    get(r, scope_ref.workspace_id.as_str(), &hash)
}

/// Finds the most recently updated scope in `ws` bound to `active_session_id` via
/// `conversation_scopes_active_session` (deterministic tie-break on `scope_hash ASC`).
pub fn get_by_active_session(
    r: &mut impl Read,
    ws: &str,
    session_id: &str,
) -> Result<Option<ConversationScope>> {
    r.one(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("active_session_id").is_not_null())
            .and_where(Expr::col("active_session_id").eq(session_id))
            .and_where(Expr::col("workspace_id").eq(ws))
            .order_by("updated_at", Order::Desc)
            .order_by("scope_hash", Order::Asc)
            .limit(1),
        scope_from_row,
    )
}

/// Finds the most recently updated scope in `ws` bound to `active_item_id` via
/// `conversation_scopes_active_item` (deterministic tie-break on `scope_hash ASC`).
pub fn get_by_active_item(
    r: &mut impl Read,
    ws: &str,
    item_id: &str,
) -> Result<Option<ConversationScope>> {
    r.one(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("active_item_id").is_not_null())
            .and_where(Expr::col("active_item_id").eq(item_id))
            .and_where(Expr::col("workspace_id").eq(ws))
            .order_by("updated_at", Order::Desc)
            .order_by("scope_hash", Order::Asc)
            .limit(1),
        scope_from_row,
    )
}

/// Outcome of atomically claiming the next queued turn for a scope's live generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimNextTurnOutcome {
    /// Transitioned the earliest queued turn of `scope.generation` to `running`.
    Claimed {
        scope: ConversationScope,
        turn: ScopeTurn,
    },
    /// Another turn for `scope.generation` is already `running`.
    AlreadyRunning {
        scope: ConversationScope,
        turn: ScopeTurn,
    },
    /// No queued turn exists for `scope.generation`.
    Empty { scope: ConversationScope },
    /// The scope is no longer effectively `open`.
    NotOpen { scope: ConversationScope },
}

/// Immutable binding recorded in the initial `system` event of an item-less foreground scope session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeSessionBinding {
    pub scope_hash: String,
    pub generation: i64,
    pub read_only: bool,
    pub tool_scope: Option<CommandToolScope>,
}

/// Classification of a session based on its earliest `system` transcript event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeSessionLookup {
    /// Ordinary (non-scope) session: its earliest `system` event carries no `scope_session` marker.
    NotScope,
    /// Permanently marked as a read-only foreground scope session with well-formed metadata.
    Valid(ScopeSessionBinding),
    /// Permanently marked as a scope session, but its binding metadata is malformed or mismatched.
    Invalid { reason: &'static str },
}

/// Execution role assigned to a validated active persistent conversation scope session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeSessionRole {
    /// Current foreground turn session for `(binding.scope_hash, binding.generation)`.
    Foreground,
    /// Former foreground session auto-promoted to a running background `research` task.
    PromotedResearch {
        task_id: String,
        task_generation: i64,
    },
}

/// Live authorization decision for a session across Hub approval, node binding, and tool dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveScopeSessionState {
    /// Ordinary (non-scope) session.
    NotScope,
    /// Active read-only scope session whose binding matches the open live scope (or a running
    /// promoted background research task originated from that scope).
    Active {
        binding: Box<ScopeSessionBinding>,
        effective_tool_scope: Box<CommandToolScope>,
        role: ScopeSessionRole,
    },
    /// Scope session whose binding is invalid, missing `tool_scope`, non-open, superseded,
    /// audience-widened, or stale-generation.
    /// Callers MUST fail closed (never fall through to unrestricted Bot permissions or tools).
    Denied { reason: &'static str },
}

/// Outcome of atomically promoting the active foreground running turn into a background
/// `ScopeTaskKind::Research` task without advancing `conversation_scopes.generation`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum PromoteTurnOutcome {
    Promoted { task: ScopeTask, session_id: String },
    CapExceeded,
    NotRunning,
    StaleGeneration,
    ScopeNotOpen,
}

fn boundary_breadth_rank(boundary: CommandBoundary) -> u8 {
    match boundary {
        CommandBoundary::Private => 0,
        CommandBoundary::Internal => 1,
        CommandBoundary::External => 2,
        CommandBoundary::Unknown => 3,
    }
}

fn disclosure_strictness_rank(level: Level) -> u8 {
    match level {
        Level::Public => 0,
        Level::Conclusion => 1,
        Level::Reasoning => 2,
        Level::Never => 3,
    }
}

/// Returns `true` when moving from `bound` to `live` drifts scope identity, widens audience
/// visibility, or narrows the command tool tier from `FullReadOnly` to `SpaceOnly`.
///
/// Shared between live scope session authorization (notably promoted background `research` tasks
/// that may outlive foreground turns) and channel scope reset checks.
pub fn scope_audience_widened(bound: &CommandToolScope, live: &CommandToolScope) -> bool {
    bound.ws != live.ws
        || bound.space_id != live.space_id
        || bound.connection_id != live.connection_id
        || bound.user_id != live.user_id
        || boundary_breadth_rank(live.boundary) > boundary_breadth_rank(bound.boundary)
        || (bound.owner_only && !live.owner_only)
        || (!bound.external_or_unknown && live.external_or_unknown)
        || (bound.tier == CommandToolTier::FullReadOnly && live.tier == CommandToolTier::SpaceOnly)
}

/// Intersects the session-creation `CommandToolScope` snapshot with the live scope snapshot,
/// returning `None` if workspace or channel identity fields diverge and taking the stricter setting
/// on every capability and audience field.
pub fn intersect_command_tool_scope(
    binding: &CommandToolScope,
    live: &CommandToolScope,
    ws: &str,
) -> Option<CommandToolScope> {
    if binding.ws != ws
        || live.ws != ws
        || binding.space_id != live.space_id
        || binding.connection_id != live.connection_id
        || binding.user_id != live.user_id
    {
        return None;
    }
    let tier = if matches!(binding.tier, CommandToolTier::SpaceOnly)
        || matches!(live.tier, CommandToolTier::SpaceOnly)
    {
        CommandToolTier::SpaceOnly
    } else {
        CommandToolTier::FullReadOnly
    };
    let boundary =
        if boundary_breadth_rank(binding.boundary) >= boundary_breadth_rank(live.boundary) {
            binding.boundary
        } else {
            live.boundary
        };
    let space_disclosure = if disclosure_strictness_rank(binding.space_disclosure)
        >= disclosure_strictness_rank(live.space_disclosure)
    {
        binding.space_disclosure
    } else {
        live.space_disclosure
    };
    Some(CommandToolScope {
        tier,
        boundary,
        space_disclosure,
        ws: ws.to_string(),
        space_id: binding.space_id.clone(),
        connection_id: binding.connection_id.clone(),
        user_id: binding.user_id.clone(),
        owner_only: binding.owner_only && live.owner_only,
        has_cal_read: binding.has_cal_read && live.has_cal_read,
        external_or_unknown: binding.external_or_unknown
            || live.external_or_unknown
            || boundary.is_external_or_unknown(),
    })
}

/// Inspects a session's earliest `system` event (emitted solely by `Tx::start_scope_session` before
/// node placement or prompting) to decide whether the session is permanently a read-only scope
/// session. Does NOT rely on `conversation_scopes.active_session_id`, so both the opening turn
/// (before pointer CAS) and retired old-generation sessions (after `/new` clears the pointer)
/// remain permanently classified as scope sessions.
pub fn read_scope_session_binding_in(
    r: &mut impl Read,
    ws: &str,
    session_id: &str,
) -> Result<ScopeSessionLookup> {
    let raw_event: Option<String> = r.one(
        Query::select()
            .column("data")
            .from("events")
            .and_where(Expr::col("session_id").eq(session_id))
            .and_where(Expr::col("kind").eq("system"))
            .order_by("seq", Order::Asc)
            .limit(1),
        |row| row.get(0),
    )?;
    let Some(raw) = raw_event else {
        return Ok(ScopeSessionLookup::NotScope);
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => {
            return Ok(if raw.contains("scope_session") {
                ScopeSessionLookup::Invalid {
                    reason: "malformed_scope_session_event",
                }
            } else {
                ScopeSessionLookup::NotScope
            });
        }
    };
    let Some(flag) = parsed.get("scope_session") else {
        return Ok(ScopeSessionLookup::NotScope);
    };
    let session_meta: Option<(String, Option<String>)> = r.one(
        Query::select()
            .columns(["workspace_id", "item_id"])
            .from("sessions")
            .and_where(Expr::col("id").eq(session_id)),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let Some((session_ws, item_id)) = session_meta else {
        return Ok(ScopeSessionLookup::Invalid {
            reason: "scope_session_not_found",
        });
    };
    if session_ws != ws {
        return Ok(ScopeSessionLookup::Invalid {
            reason: "scope_session_workspace_mismatch",
        });
    }
    if item_id.is_some() {
        return Ok(ScopeSessionLookup::Invalid {
            reason: "scope_session_bound_to_item",
        });
    }
    if flag != &serde_json::Value::Bool(true) {
        return Ok(ScopeSessionLookup::Invalid {
            reason: "invalid_scope_session_flag",
        });
    }
    if parsed.get("read_only") != Some(&serde_json::Value::Bool(true)) {
        return Ok(ScopeSessionLookup::Invalid {
            reason: "scope_session_not_read_only",
        });
    }
    let Some(scope_hash) = parsed
        .get("scope_hash")
        .and_then(serde_json::Value::as_str)
        .filter(|h| validate_sha256_hex("scope_hash", h).is_ok())
        .map(str::to_string)
    else {
        return Ok(ScopeSessionLookup::Invalid {
            reason: "invalid_scope_hash",
        });
    };
    let Some(generation) = parsed
        .get("generation")
        .and_then(serde_json::Value::as_i64)
        .filter(|g| *g >= 0)
    else {
        return Ok(ScopeSessionLookup::Invalid {
            reason: "invalid_scope_generation",
        });
    };
    let tool_scope = match parsed.get("tool_scope") {
        None | Some(serde_json::Value::Null) => None,
        Some(raw_ts) => match serde_json::from_value::<CommandToolScope>(raw_ts.clone()) {
            Ok(ts) if ts.ws == ws => Some(ts),
            Ok(_) => {
                return Ok(ScopeSessionLookup::Invalid {
                    reason: "tool_scope_workspace_mismatch",
                });
            }
            Err(_) => {
                return Ok(ScopeSessionLookup::Invalid {
                    reason: "malformed_tool_scope",
                });
            }
        },
    };
    Ok(ScopeSessionLookup::Valid(ScopeSessionBinding {
        scope_hash,
        generation,
        read_only: true,
        tool_scope,
    }))
}

/// Convenience wrapper around [`read_scope_session_binding_in`] executing inside a short read handle.
pub fn read_scope_session_binding(
    store: &crate::Store,
    ws: &str,
    session_id: &str,
) -> Result<ScopeSessionLookup> {
    store.read(|r| read_scope_session_binding_in(r, ws, session_id))
}

/// Validates a session's immutable scope binding against the current `conversation_scopes` row and
/// any linked `conversation_scope_tasks` row. Fails closed if a session is linked via
/// `active_session_id` or `conversation_scope_tasks.session_id` without its initial binding, if
/// multiple task rows reference the same `session_id`, if a foreground session was superseded in
/// the same generation, or if a promoted research task is no longer running or experienced audience
/// widening.
pub fn validate_live_scope_session_in(
    r: &mut impl Read,
    ws: &str,
    session_id: &str,
) -> Result<LiveScopeSessionState> {
    let binding = match read_scope_session_binding_in(r, ws, session_id)? {
        ScopeSessionLookup::NotScope => {
            if get_by_active_session(r, ws, session_id)?.is_some() {
                return Ok(LiveScopeSessionState::Denied {
                    reason: "active_scope_session_missing_binding",
                });
            }
            match get_latest_task_by_session(r, ws, session_id) {
                Ok(Some(_)) => {
                    return Ok(LiveScopeSessionState::Denied {
                        reason: "task_scope_session_missing_binding",
                    });
                }
                Err(StoreError::Conflict(_)) => {
                    return Ok(LiveScopeSessionState::Denied {
                        reason: "scope_task_ambiguous",
                    });
                }
                Err(err) => return Err(err),
                Ok(None) => {}
            }
            return Ok(LiveScopeSessionState::NotScope);
        }
        ScopeSessionLookup::Invalid { reason } => {
            return Ok(LiveScopeSessionState::Denied { reason });
        }
        ScopeSessionLookup::Valid(binding) => binding,
    };
    let Some(binding_ts) = binding.tool_scope.as_ref() else {
        return Ok(LiveScopeSessionState::Denied {
            reason: "missing_binding_tool_scope",
        });
    };
    let Some(scope) = get(r, ws, &binding.scope_hash)? else {
        return Ok(LiveScopeSessionState::Denied {
            reason: "scope_not_found",
        });
    };
    if scope.effective_state() != ScopeState::Open {
        return Ok(LiveScopeSessionState::Denied {
            reason: "scope_not_open",
        });
    }
    let linked_task = match get_latest_task_by_session(r, ws, session_id) {
        Ok(task) => task,
        Err(StoreError::Conflict(_)) => {
            return Ok(LiveScopeSessionState::Denied {
                reason: "scope_task_ambiguous",
            });
        }
        Err(err) => return Err(err),
    };
    let role = if let Some(task) = linked_task {
        if task.task_kind != ScopeTaskKind::Research
            || task.scope_hash != binding.scope_hash
            || task.generation != binding.generation
        {
            return Ok(LiveScopeSessionState::Denied {
                reason: "scope_task_binding_mismatch",
            });
        }
        if scope.generation < binding.generation {
            return Ok(LiveScopeSessionState::Denied {
                reason: "scope_generation_stale",
            });
        }
        if task.status != ScopeTaskStatus::Running {
            return Ok(LiveScopeSessionState::Denied {
                reason: "scope_task_not_running",
            });
        }
        ScopeSessionRole::PromotedResearch {
            task_id: task.id,
            task_generation: task.generation,
        }
    } else {
        if scope.generation != binding.generation {
            return Ok(LiveScopeSessionState::Denied {
                reason: "scope_generation_stale",
            });
        }
        if scope.active_session_id.is_some()
            && scope.active_session_id.as_deref() != Some(session_id)
        {
            return Ok(LiveScopeSessionState::Denied {
                reason: "scope_session_superseded",
            });
        }
        ScopeSessionRole::Foreground
    };
    let Some(live_ts) = scope.tool_scope.as_ref() else {
        return Ok(LiveScopeSessionState::Denied {
            reason: "missing_live_tool_scope",
        });
    };
    let Some(effective_tool_scope) = intersect_command_tool_scope(binding_ts, live_ts, ws) else {
        return Ok(LiveScopeSessionState::Denied {
            reason: "tool_scope_identity_mismatch",
        });
    };
    if scope.container_id != effective_tool_scope.space_id
        || scope.connection_id.as_deref() != Some(effective_tool_scope.connection_id.as_str())
        || scope.owner_user_id != effective_tool_scope.user_id
    {
        return Ok(LiveScopeSessionState::Denied {
            reason: "tool_scope_row_mismatch",
        });
    }
    if matches!(role, ScopeSessionRole::PromotedResearch { .. })
        && scope_audience_widened(binding_ts, live_ts)
    {
        return Ok(LiveScopeSessionState::Denied {
            reason: "scope_audience_widened",
        });
    }
    Ok(LiveScopeSessionState::Active {
        binding: Box::new(binding),
        effective_tool_scope: Box::new(effective_tool_scope),
        role,
    })
}

/// Convenience wrapper around [`validate_live_scope_session_in`] executing inside a short read handle.
pub fn validate_live_scope_session(
    store: &crate::Store,
    ws: &str,
    session_id: &str,
) -> Result<LiveScopeSessionState> {
    store.read(|r| validate_live_scope_session_in(r, ws, session_id))
}

/// Lists open scopes bound to `(ws, surface, container_id)` ordered by `last_activity_at DESC,
/// scope_hash ASC` using `conversation_scopes_idle` (`limit == 0` returns empty; capped at
/// [`MAX_SCOPE_LIST_LIMIT`]). Pass `after = Some((last_activity_at, scope_hash))` for keyset paging.
pub fn list_open_scopes_for_container(
    r: &mut impl Read,
    ws: &str,
    surface: ScopeSurface,
    container_id: &str,
    after: Option<(i64, &str)>,
    limit: u64,
) -> Result<Vec<ConversationScope>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    let mut q = Query::select();
    q.columns(SCOPE_COLUMNS)
        .from("conversation_scopes")
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("state").eq(ScopeState::Open.as_str()))
        .and_where(Expr::col("surface").eq(surface.as_str()))
        .and_where(Expr::col("container_id").eq(container_id));
    if let Some((last_activity_at, last_scope_hash)) = after {
        q.and_where(
            Expr::col("last_activity_at")
                .lt(last_activity_at)
                .or(Expr::col("last_activity_at")
                    .eq(last_activity_at)
                    .and(Expr::col("scope_hash").gt(last_scope_hash))),
        );
    }
    q.order_by("last_activity_at", Order::Desc)
        .order_by("scope_hash", Order::Asc)
        .limit(limit);
    r.all(&q, scope_from_row)
}

/// Lists open scopes in `ws` inactive before `inactive_before_ms`, oldest first
/// (`limit == 0` returns empty; capped at [`MAX_SCOPE_LIST_LIMIT`]).
pub fn list_idle_open(
    r: &mut impl Read,
    ws: &str,
    inactive_before_ms: i64,
    limit: u64,
) -> Result<Vec<ConversationScope>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    r.all(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("state").eq(ScopeState::Open.as_str()))
            .and_where(Expr::col("last_activity_at").lt(inactive_before_ms))
            .order_by("last_activity_at", Order::Asc)
            .order_by("scope_hash", Order::Asc)
            .limit(limit),
        scope_from_row,
    )
}

/// Lists scopes in `ws` directly merged into `target_scope_hash` via `conversation_scopes_merged`
/// (`limit == 0` returns empty; capped at [`MAX_SCOPE_LIST_LIMIT`]).
pub fn list_merged_into(
    r: &mut impl Read,
    ws: &str,
    target_scope_hash: &str,
    limit: u64,
) -> Result<Vec<ConversationScope>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    r.all(
        Query::select()
            .columns(SCOPE_COLUMNS)
            .from("conversation_scopes")
            .and_where(Expr::col("merged_into_scope_hash").is_not_null())
            .and_where(Expr::col("merged_into_scope_hash").eq(target_scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws))
            .order_by("updated_at", Order::Asc)
            .order_by("scope_hash", Order::Asc)
            .limit(limit),
        scope_from_row,
    )
}

/// Follows `merged_into_scope_hash` within `ws` up to [`MAX_SCOPE_MERGE_HOPS`], stopping on cycles
/// or closed fallbacks.
pub fn resolve_merge_target(
    r: &mut impl Read,
    ws: &str,
    start_scope_hash: &str,
) -> Result<MergeResolution> {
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
        let Some(scope) = get(r, ws, &current_hash)? else {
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
        hops = hops
            .checked_add(1)
            .ok_or_else(|| rejected("merge hop count overflow"))?;
        current_hash = next;
    }
}

/// Updates `last_activity_at` and `updated_at` on `scope_hash` in `ws`.
pub fn touch_activity(w: &mut W<'_>, ws: &str, scope_hash: &str, now_ms: i64) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("last_activity_at", now_ms)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    Ok(changed > 0)
}

/// Binds or clears `active_session_id` on `scope_hash` in `ws` under the Level-2 scope row lock
/// only when `generation == expected_generation` (and, when `session_id.is_some()`, when the scope
/// is not actively `merged` and `session_id` belongs to `ws`).
///
/// Returns `Ok(false)` when a concurrent generation reset (or merge, for binding `Some`) raced
/// ahead, so callers can immediately end the freshly created session instead of attaching a stale
/// session to the new generation.
pub fn set_active_session_if_generation(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
    expected_generation: i64,
    session_id: Option<&str>,
    now_ms: i64,
) -> Result<bool> {
    validate_sha256_hex("scope_hash", scope_hash).map_err(map_val_err)?;
    if expected_generation < 0 {
        return Err(rejected("expected generation must be >= 0"));
    }
    lock_scope_row(w, ws, scope_hash)?;
    let scope = get(w, ws, scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if scope.generation != expected_generation {
        return Ok(false);
    }
    if let Some(sid) = session_id {
        if scope.effective_state() != ScopeState::Open {
            return Ok(false);
        }
        let session_row: Option<(String, Option<String>, i64, String)> = w.one(
            Query::select()
                .columns(["workspace_id", "item_id", "readonly", "status"])
                .from("sessions")
                .and_where(Expr::col("id").eq(sid)),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let Some((_, item_id, readonly, status)) = session_row.filter(|(s_ws, ..)| s_ws == ws)
        else {
            return Err(StoreError::NotFound("session not found"));
        };
        if item_id.is_some() {
            return Err(rejected("scope active session must not belong to an item"));
        }
        if readonly != 0 {
            return Err(rejected("scope active session must not be readonly"));
        }
        if status == "ended" {
            return Err(rejected("scope active session is already ended"));
        }
    }
    let mut q = Query::update();
    q.table("conversation_scopes")
        .value("active_session_id", session_id)
        .value("updated_at", now_ms)
        .and_where(Expr::col("scope_hash").eq(scope_hash))
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("generation").eq(expected_generation));
    if session_id.is_some() {
        q.and_where(Expr::col("state").eq(ScopeState::Open.as_str()))
            .and_where(Expr::col("merged_into_scope_hash").is_null());
    }
    let changed = w.exec(&q)?;
    Ok(changed > 0)
}

/// Binds or clears `active_session_id` on `scope_hash` in `ws`, verifying same-workspace ownership.
pub fn set_active_session(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
    session_id: Option<&str>,
    now_ms: i64,
) -> Result<bool> {
    if let Some(sid) = session_id {
        ensure_entity_in_workspace(w, "sessions", sid, ws, "session not found")?;
    }
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("active_session_id", session_id)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    Ok(changed > 0)
}

/// Binds or clears `active_item_id` on `scope_hash` in `ws`, verifying same-workspace ownership.
pub fn set_active_item(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
    item_id: Option<&str>,
    now_ms: i64,
) -> Result<bool> {
    if let Some(iid) = item_id {
        ensure_entity_in_workspace(w, "items", iid, ws, "item not found")?;
    }
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("active_item_id", item_id)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    Ok(changed > 0)
}

/// Updates the serialized [`CommandToolScope`] snapshot on `scope_hash` in `ws`, verifying `tool_scope.ws == ws`.
pub fn set_tool_scope(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
    tool_scope: Option<&CommandToolScope>,
    now_ms: i64,
) -> Result<bool> {
    if let Some(ts) = tool_scope
        && ts.ws != ws
    {
        return Err(StoreError::NotFound("tool_scope workspace not found"));
    }
    let json = tool_scope.map(serde_json::to_string).transpose()?;
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("tool_scope_json", json)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    Ok(changed > 0)
}

/// Transitions `scope_hash` in `ws` from `open` to `expired` and clears `active_session_id` under
/// the Level-2 scope row lock only while `state = 'open'` and `last_activity_at < inactive_before_ms`.
///
/// Never clears `merged_into_scope_hash` and never alters active, closed, or merged scopes.
/// Returns `Ok(Some(previous_session_id))` when the row transitioned to `expired`, or `Ok(None)`
/// when skipped due to concurrent activity, merge, or prior state change.
pub fn expire_scope_if_idle(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
    inactive_before_ms: i64,
    now_ms: i64,
) -> Result<Option<Option<String>>> {
    validate_sha256_hex("scope_hash", scope_hash).map_err(map_val_err)?;
    lock_scope_row(w, ws, scope_hash)?;
    let scope = get(w, ws, scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if scope.effective_state() != ScopeState::Open || scope.last_activity_at >= inactive_before_ms {
        return Ok(None);
    }
    let has_pending: Option<String> = w.one(
        Query::select()
            .column("id")
            .from("conversation_scope_turns")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::cust(SQL_TURN_PENDING_PREDICATE))
            .limit(1),
        |row| row.get(0),
    )?;
    if has_pending.is_some() {
        return Ok(None);
    }
    let pending_exists = Expr::exists(
        Query::select()
            .column((Alias::new("conversation_scope_turns"), Alias::new("id")))
            .from("conversation_scope_turns")
            .and_where(
                Expr::col((
                    Alias::new("conversation_scope_turns"),
                    Alias::new("scope_hash"),
                ))
                .equals((Alias::new("conversation_scopes"), Alias::new("scope_hash"))),
            )
            .and_where(Expr::cust(SQL_TURN_PENDING_PREDICATE))
            .take(),
    );
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("state", ScopeState::Expired.as_str())
            .value("active_session_id", Option::<String>::None)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("state").eq(ScopeState::Open.as_str()))
            .and_where(Expr::col("merged_into_scope_hash").is_null())
            .and_where(Expr::col("last_activity_at").lt(inactive_before_ms))
            .and_where(Expr::not(pending_exists)),
    )?;
    Ok((changed > 0).then_some(scope.active_session_id))
}

/// Sets or clears a scope's non-merged lifecycle `state` in `ws`.
pub fn set_state(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
    state: ScopeState,
    now_ms: i64,
) -> Result<bool> {
    if state == ScopeState::Merged {
        return Err(rejected("use merge_into() to transition a scope to merged"));
    }
    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("state", state.as_str())
            .value("merged_into_scope_hash", Option::<String>::None)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    Ok(changed > 0)
}

fn ensure_inbound_merge_depth_within(
    w: &mut W<'_>,
    ws: &str,
    source_scope_hash: &str,
    max_allowed_inbound: usize,
) -> Result<()> {
    let mut visited = HashSet::new();
    visited.insert(source_scope_hash.to_owned());
    let mut queue = VecDeque::new();
    queue.push_back((source_scope_hash.to_owned(), 0usize));
    let mut scanned = 0usize;

    while let Some((node, depth)) = queue.pop_front() {
        let fetch_limit = if depth >= max_allowed_inbound {
            1_u64
        } else {
            (MAX_MERGE_INBOUND_SCAN - scanned + 1) as u64
        };
        let children: Vec<String> = w.all(
            Query::select()
                .column("scope_hash")
                .from("conversation_scopes")
                .and_where(Expr::col("merged_into_scope_hash").is_not_null())
                .and_where(Expr::col("merged_into_scope_hash").eq(node.as_str()))
                .and_where(Expr::col("workspace_id").eq(ws))
                .order_by("scope_hash", Order::Asc)
                .limit(fetch_limit),
            |row| row.get(0),
        )?;
        for child in children {
            if child == source_scope_hash {
                return Err(rejected("merging scopes would create a cycle"));
            }
            if !visited.insert(child.clone()) {
                continue;
            }
            let next_depth = depth
                .checked_add(1)
                .ok_or_else(|| rejected("merge inbound depth overflow"))?;
            if next_depth > max_allowed_inbound {
                return Err(rejected("merging scopes would exceed MAX_SCOPE_MERGE_HOPS"));
            }
            scanned = scanned
                .checked_add(1)
                .ok_or_else(|| rejected("merge inbound scan overflow"))?;
            if scanned > MAX_MERGE_INBOUND_SCAN {
                return Err(rejected(
                    "merge inbound fan-in exceeds MAX_MERGE_INBOUND_SCAN",
                ));
            }
            queue.push_back((child, next_depth));
        }
    }
    Ok(())
}

/// Marks `source_scope_hash` as `merged` into `target_scope_hash` within `ws` and clears active
/// bindings. Acquires the Level-1 exclusive lock on `workspaces(ws)` under MVCC backends so
/// concurrent merges within the workspace serialize without deadlocks or cycles, and enforces
/// `inbound_depth(source) + 1 + forward_depth(target) <= MAX_SCOPE_MERGE_HOPS`.
pub fn merge_into(
    w: &mut W<'_>,
    ws: &str,
    source_scope_hash: &str,
    target_scope_hash: &str,
    now_ms: i64,
) -> Result<bool> {
    if source_scope_hash == target_scope_hash {
        return Err(rejected("scope cannot merge into itself"));
    }
    lock_workspace_row(w, ws).map_err(|err| match err {
        StoreError::NotFound(_) => StoreError::NotFound("source conversation scope not found"),
        other => other,
    })?;
    let Some(src) = get(w, ws, source_scope_hash)? else {
        return Err(StoreError::NotFound("source conversation scope not found"));
    };
    let Some(tgt) = get(w, ws, target_scope_hash)? else {
        return Err(StoreError::NotFound("target conversation scope not found"));
    };
    if src.surface != tgt.surface {
        return Err(rejected(
            "cannot merge conversation scopes across different surfaces",
        ));
    }

    let mut visited = HashSet::with_capacity(MAX_SCOPE_MERGE_HOPS + 1);
    let mut current = tgt;
    // Count the new incoming edge `source_scope_hash -> target_scope_hash`.
    let mut forward_hops = 1usize;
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
        if forward_hops >= MAX_SCOPE_MERGE_HOPS {
            return Err(rejected(
                "target scope merge chain exceeds MAX_SCOPE_MERGE_HOPS",
            ));
        }
        forward_hops = forward_hops
            .checked_add(1)
            .ok_or_else(|| rejected("merge hop count overflow"))?;
        current = get(w, ws, &next_hash)?
            .ok_or_else(|| StoreError::NotFound("merged target scope not found in chain"))?;
    }

    ensure_inbound_merge_depth_within(
        w,
        ws,
        source_scope_hash,
        MAX_SCOPE_MERGE_HOPS - forward_hops,
    )?;

    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("state", ScopeState::Merged.as_str())
            .value("merged_into_scope_hash", target_scope_hash)
            .value("active_session_id", Option::<String>::None)
            .value("active_item_id", Option::<String>::None)
            .value("updated_at", now_ms)
            .and_where(Expr::col("scope_hash").eq(source_scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    Ok(changed > 0)
}

/// Deletes a scope row in `ws` (cascading to mutations, turns, tasks, and knowledge).
pub fn delete(w: &mut W<'_>, ws: &str, scope_hash: &str) -> Result<bool> {
    let changed = w.exec(
        Query::delete()
            .from_table("conversation_scopes")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    Ok(changed > 0)
}

// ── conversation_scope_mutations ────────────────────────────────────────────

fn has_mutation_unchecked(
    r: &mut impl Read,
    scope_hash: &str,
    mutation_hash: &str,
) -> Result<bool> {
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

/// Returns `true` if `mutation_hash` is recorded in `scope_hash`'s replay ring within `ws`.
pub fn has_mutation(
    r: &mut impl Read,
    ws: &str,
    scope_hash: &str,
    mutation_hash: &str,
) -> Result<bool> {
    if !has_mutation_unchecked(r, scope_hash, mutation_hash)? {
        return Ok(false);
    }
    scope_in_workspace(r, ws, scope_hash)
}

/// Lists retained replay mutations for `scope_hash` in `ws`, ordered oldest-first via FIFO index
/// (bounded to [`MAX_SCOPE_MUTATION_HASHES`]).
pub fn list_mutations(r: &mut impl Read, ws: &str, scope_hash: &str) -> Result<Vec<ScopeMutation>> {
    if !scope_in_workspace(r, ws, scope_hash)? {
        return Ok(Vec::new());
    }
    r.all(
        Query::select()
            .columns(MUTATION_COLUMNS)
            .from("conversation_scope_mutations")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .order_by("seq", Order::Asc)
            .limit(MAX_SCOPE_MUTATION_HASHES as u64),
        mutation_from_row,
    )
}

/// Counts retained replay mutations for `scope_hash` in `ws`.
pub fn count_mutations(r: &mut impl Read, ws: &str, scope_hash: &str) -> Result<i64> {
    if !scope_in_workspace(r, ws, scope_hash)? {
        return Ok(0);
    }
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

fn insert_mutation_if_absent(
    w: &mut W<'_>,
    scope_hash: &str,
    seq: i64,
    mutation_hash: &str,
    now_ms: i64,
) -> Result<bool> {
    let inserted = w.exec(
        Query::insert()
            .into_table("conversation_scope_mutations")
            .columns(MUTATION_COLUMNS)
            .values_panic([
                scope_hash.into(),
                seq.into(),
                mutation_hash.into(),
                now_ms.into(),
            ])
            .on_conflict(
                OnConflict::columns(["scope_hash", "mutation_hash"])
                    .do_nothing()
                    .to_owned(),
            ),
    )?;
    Ok(inserted > 0)
}

fn delete_mutation_row(w: &mut W<'_>, scope_hash: &str, mutation_hash: &str) -> Result<()> {
    w.exec(
        Query::delete()
            .from_table("conversation_scope_mutations")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("mutation_hash").eq(mutation_hash)),
    )?;
    Ok(())
}

/// Records `mutation_hash` for `scope_hash` in `ws` under the Level-2 scope row lock and trims the
/// FIFO ring to [`MAX_SCOPE_MUTATION_HASHES`]. Duplicate hashes return [`RecordMutationOutcome::Duplicate`].
pub fn record_mutation(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
    mutation_hash: &str,
    now_ms: i64,
) -> Result<RecordMutationOutcome> {
    validate_sha256_hex("scope_hash", scope_hash).map_err(map_val_err)?;
    validate_sha256_hex("mutation_hash", mutation_hash).map_err(map_val_err)?;

    lock_scope_row(w, ws, scope_hash)?;
    let current_seq: Option<i64> = w.one(
        Query::select()
            .column("mutation_seq")
            .from("conversation_scopes")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("workspace_id").eq(ws)),
        |row| row.get(0),
    )?;
    let Some(seq) = current_seq else {
        return Err(StoreError::NotFound("conversation scope not found"));
    };
    if has_mutation_unchecked(w, scope_hash, mutation_hash)? {
        return Ok(RecordMutationOutcome::Duplicate);
    }
    let next_seq = checked_add_one_i64(seq, "conversation scope mutation_seq")?;
    if !insert_mutation_if_absent(w, scope_hash, next_seq, mutation_hash, now_ms)? {
        return Ok(RecordMutationOutcome::Duplicate);
    }

    let changed = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("mutation_seq", next_seq)
            .value("updated_at", now_ms)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("mutation_seq").eq(seq)),
    )?;
    if changed == 0 {
        delete_mutation_row(w, scope_hash, mutation_hash)?;
        return Err(StoreError::Conflict(
            "conversation scope mutation_seq changed concurrently".into(),
        ));
    }
    trim_mutation_ring(w, scope_hash)?;
    Ok(RecordMutationOutcome::Inserted { seq: next_seq })
}

/// Atomically bumps `generation`, assigns `<gen>-<uuid_v4>` `suffix`, clears `active_session_id`
/// and `knowledge_truncated`, cancels prior-generation `queued` turns, and records
/// `mutation_hash` for replay dedup under the Level-2 scope row lock plus guarded CAS predicates.
///
/// Rejects scopes whose effective state is [`ScopeState::Merged`] (still pointing to an active
/// merge target); scopes whose merge target was deleted (`effective_state() == Closed`) reset
/// back to [`ScopeState::Open`].
pub fn reset_generation(
    w: &mut W<'_>,
    ws: &str,
    req: &ResetGeneration<'_>,
) -> Result<ResetGenerationOutcome> {
    reset_generation_inner(w, ws, req, None)
}

/// Atomically replaces `tool_scope_json` and resets the scope's generation under the same Level-2
/// scope row lock so a failed reset can never leave a tightened `tool_scope` persisted on the
/// previous generation without cutting over.
pub fn tighten_and_reset_generation(
    w: &mut W<'_>,
    ws: &str,
    req: &ResetGeneration<'_>,
    tool_scope: Option<&CommandToolScope>,
) -> Result<ResetGenerationOutcome> {
    reset_generation_inner(w, ws, req, Some(tool_scope))
}

fn reset_generation_inner(
    w: &mut W<'_>,
    ws: &str,
    req: &ResetGeneration<'_>,
    tool_scope_update: Option<Option<&CommandToolScope>>,
) -> Result<ResetGenerationOutcome> {
    validate_sha256_hex("scope_hash", req.scope_hash).map_err(map_val_err)?;
    validate_sha256_hex("mutation_hash", req.mutation_hash).map_err(map_val_err)?;
    let tool_scope_json = match tool_scope_update {
        None => None,
        Some(ts_opt) => {
            if let Some(ts) = ts_opt
                && ts.ws != ws
            {
                return Err(StoreError::NotFound("tool_scope workspace not found"));
            }
            Some(ts_opt.map(serde_json::to_string).transpose()?)
        }
    };

    lock_scope_row(w, ws, req.scope_hash)?;
    let scope = get(w, ws, req.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if has_mutation_unchecked(w, req.scope_hash, req.mutation_hash)? {
        return Ok(ResetGenerationOutcome::Duplicate { scope });
    }
    if scope.effective_state() == ScopeState::Merged {
        return Err(rejected(
            "cannot reset generation on a merged scope; resolve merge target first",
        ));
    }

    let new_generation = checked_add_one_i64(scope.generation, "conversation scope generation")?;
    let new_suffix = format_generation_suffix(new_generation, req.suffix_tail)?;
    let next_seq = checked_add_one_i64(scope.mutation_seq, "conversation scope mutation_seq")?;

    if !insert_mutation_if_absent(w, req.scope_hash, next_seq, req.mutation_hash, req.now_ms)? {
        let latest = get(w, ws, req.scope_hash)?
            .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
        return Ok(ResetGenerationOutcome::Duplicate { scope: latest });
    }

    let mut update = Query::update();
    update
        .table("conversation_scopes")
        .value("generation", new_generation)
        .value("suffix", new_suffix.as_str())
        .value("active_session_id", Option::<String>::None)
        .value("knowledge_truncated", 0_i64)
        .value("mutation_seq", next_seq)
        .value("state", ScopeState::Open.as_str())
        .value("merged_into_scope_hash", Option::<String>::None)
        .value("last_activity_at", req.now_ms)
        .value("updated_at", req.now_ms);
    if let Some(json) = tool_scope_json {
        update.value("tool_scope_json", json);
    }
    update
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("scope_hash").eq(req.scope_hash))
        .and_where(Expr::col("generation").eq(scope.generation))
        .and_where(Expr::col("mutation_seq").eq(scope.mutation_seq))
        .and_where(
            Expr::col("state")
                .ne(ScopeState::Merged.as_str())
                .or(Expr::col("merged_into_scope_hash").is_null()),
        );
    let changed = w.exec(&update)?;
    if changed == 0 {
        delete_mutation_row(w, req.scope_hash, req.mutation_hash)?;
        return Err(StoreError::Conflict(
            "conversation scope changed concurrently during generation reset".into(),
        ));
    }
    w.exec(
        Query::update()
            .table("conversation_scope_turns")
            .value("status", TurnStatus::Cancelled.as_str())
            .and_where(Expr::col("scope_hash").eq(req.scope_hash))
            .and_where(Expr::col("status").eq(TurnStatus::Queued.as_str()))
            .and_where(Expr::col("generation").lte(scope.generation)),
    )?;
    trim_mutation_ring(w, req.scope_hash)?;

    let updated = get(w, ws, req.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope missing after reset"))?;
    Ok(ResetGenerationOutcome::Reset {
        scope: updated,
        previous_generation: scope.generation,
        previous_session_id: scope.active_session_id,
    })
}

// ── conversation_scope_turns ────────────────────────────────────────────────

fn get_turn_unchecked(r: &mut impl Read, id: &str) -> Result<Option<ScopeTurn>> {
    r.one(
        Query::select()
            .columns(TURN_COLUMNS)
            .from("conversation_scope_turns")
            .and_where(Expr::col("id").eq(id)),
        turn_from_row,
    )
}

fn get_active_turn_by_trigger_unchecked(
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

/// Inserts a queued turn in `(scope_hash, generation)` within `ws` under the Level-2 scope row
/// lock, rejecting merged scopes, stale generations, cross-workspace `target_item_id`, and
/// duplicate active `(scope_hash, trigger_message_id)` entries (`StoreError::Conflict`).
pub fn enqueue_turn(w: &mut W<'_>, ws: &str, req: &NewScopeTurn<'_>) -> Result<ScopeTurn> {
    validate_sha256_hex("scope_hash", req.scope_hash).map_err(map_val_err)?;
    validated_scope_part("trigger_message_id", req.trigger_message_id).map_err(map_val_err)?;
    if req.generation < 0 {
        return Err(rejected("turn generation must be >= 0"));
    }

    lock_scope_row(w, ws, req.scope_hash)?;
    let scope = get(w, ws, req.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if scope.effective_state() == ScopeState::Merged {
        return Err(StoreError::Conflict(
            "cannot enqueue turn on a merged conversation scope".into(),
        ));
    }
    if req.generation != scope.generation {
        return Err(StoreError::Conflict(format!(
            "stale turn generation {}: current scope generation is {}",
            req.generation, scope.generation
        )));
    }
    if let Some(item_id) = req.target_item_id {
        ensure_entity_in_workspace(w, "items", item_id, ws, "target item not found")?;
    }
    if get_active_turn_by_trigger_unchecked(w, req.scope_hash, req.trigger_message_id)?.is_some() {
        return Err(StoreError::Conflict(format!(
            "active turn already exists for trigger_message_id {}",
            req.trigger_message_id
        )));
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
            checked_add_one_i64(max_seq.unwrap_or(0), "turn_seq")?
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
    get_turn_unchecked(w, &id)?
        .ok_or_else(|| StoreError::NotFound("scope turn missing after enqueue"))
}

/// Fetches a [`ScopeTurn`] belonging to workspace `ws` by primary key `id`.
pub fn get_turn(r: &mut impl Read, ws: &str, id: &str) -> Result<Option<ScopeTurn>> {
    let Some(turn) = get_turn_unchecked(r, id)? else {
        return Ok(None);
    };
    if !scope_in_workspace(r, ws, &turn.scope_hash)? {
        return Ok(None);
    }
    Ok(Some(turn))
}

/// Finds the non-reclassified turn in `scope_hash` (within `ws`) matching `trigger_message_id` (#1262).
pub fn get_active_turn_by_trigger(
    r: &mut impl Read,
    ws: &str,
    scope_hash: &str,
    trigger_message_id: &str,
) -> Result<Option<ScopeTurn>> {
    let Some(turn) = get_active_turn_by_trigger_unchecked(r, scope_hash, trigger_message_id)?
    else {
        return Ok(None);
    };
    if !scope_in_workspace(r, ws, scope_hash)? {
        return Ok(None);
    }
    Ok(Some(turn))
}

/// Lists turns for `scope_hash` in `ws` matching `status` (and optional `generation`), ordered by
/// `(generation ASC, turn_seq ASC, id ASC)` so distinct generations never interleave
/// (`limit == 0` returns empty; capped at [`MAX_SCOPE_LIST_LIMIT`]).
pub fn list_turns_by_scope_status(
    r: &mut impl Read,
    ws: &str,
    scope_hash: &str,
    status: TurnStatus,
    generation: Option<i64>,
    limit: u64,
) -> Result<Vec<ScopeTurn>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    if !scope_in_workspace(r, ws, scope_hash)? {
        return Ok(Vec::new());
    }
    let mut q = Query::select();
    q.columns(TURN_COLUMNS)
        .from("conversation_scope_turns")
        .and_where(Expr::col("scope_hash").eq(scope_hash))
        .and_where(Expr::col("status").eq(status.as_str()));
    if let Some(gen_val) = generation {
        q.and_where(Expr::col("generation").eq(gen_val));
    }
    q.order_by("generation", Order::Asc)
        .order_by("turn_seq", Order::Asc)
        .order_by("id", Order::Asc)
        .limit(limit);
    r.all(&q, turn_from_row)
}

/// Builds the workspace-scoped query fetching up to `limit` most recent turns strictly preceding
/// `before_turn_seq` in `(scope_hash, generation)`.
pub(crate) fn list_prior_turns_in_generation_query(
    ws: &str,
    scope_hash: &str,
    generation: i64,
    before_turn_seq: i64,
    limit: u64,
) -> SelectStatement {
    let mut q = Query::select();
    q.columns(TURN_COLUMNS)
        .from("conversation_scope_turns")
        .and_where(Expr::col("scope_hash").eq(scope_hash))
        .and_where(Expr::col("generation").eq(generation))
        .and_where(Expr::col("turn_seq").lt(before_turn_seq))
        .and_where(scope_in_ws_exists("conversation_scope_turns", ws))
        .order_by("turn_seq", Order::Desc)
        .order_by("id", Order::Desc)
        .limit(limit);
    q
}

/// Lists up to `limit` recent turns in `(ws, scope_hash, generation)` with `turn_seq <
/// before_turn_seq`, returned in ascending `(turn_seq, id)` order for bounded checkpoint assembly.
pub fn list_prior_turns_in_generation(
    r: &mut impl Read,
    ws: &str,
    scope_hash: &str,
    generation: i64,
    before_turn_seq: i64,
    limit: u64,
) -> Result<Vec<ScopeTurn>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    let q =
        list_prior_turns_in_generation_query(ws, scope_hash, generation, before_turn_seq, limit);
    let mut rows = r.all(&q, turn_from_row)?;
    rows.reverse();
    Ok(rows)
}

/// Under the Level-2 scope row lock, checks that `scope_hash` is effectively `open` and has no
/// `running` turn in its current generation, then atomically transitions the earliest `queued`
/// turn of `scope.generation` (`turn_seq ASC, created_at ASC, id ASC`) to `running`.
pub fn claim_next_queued_turn(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
) -> Result<ClaimNextTurnOutcome> {
    validate_sha256_hex("scope_hash", scope_hash).map_err(map_val_err)?;
    lock_scope_row(w, ws, scope_hash)?;
    let scope = get(w, ws, scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if scope.effective_state() != ScopeState::Open {
        return Ok(ClaimNextTurnOutcome::NotOpen { scope });
    }
    let running: Option<ScopeTurn> = w.one(
        Query::select()
            .columns(TURN_COLUMNS)
            .from("conversation_scope_turns")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("generation").eq(scope.generation))
            .and_where(Expr::col("status").eq(TurnStatus::Running.as_str()))
            .order_by("turn_seq", Order::Asc)
            .order_by("id", Order::Asc)
            .limit(1),
        turn_from_row,
    )?;
    if let Some(turn) = running {
        return Ok(ClaimNextTurnOutcome::AlreadyRunning { scope, turn });
    }
    let queued: Option<ScopeTurn> = w.one(
        Query::select()
            .columns(TURN_COLUMNS)
            .from("conversation_scope_turns")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("generation").eq(scope.generation))
            .and_where(Expr::col("status").eq(TurnStatus::Queued.as_str()))
            .order_by("turn_seq", Order::Asc)
            .order_by("created_at", Order::Asc)
            .order_by("id", Order::Asc)
            .limit(1),
        turn_from_row,
    )?;
    let Some(mut turn) = queued else {
        return Ok(ClaimNextTurnOutcome::Empty { scope });
    };
    let claimed = transition_turn_status(
        w,
        ws,
        &turn.id,
        TurnStatus::Queued,
        scope.generation,
        TurnStatus::Running,
        None,
        None,
    )?;
    if !claimed {
        return Err(StoreError::Conflict(
            "queued turn changed concurrently while claiming".into(),
        ));
    }
    turn.status = TurnStatus::Running;
    Ok(ClaimNextTurnOutcome::Claimed { scope, turn })
}

/// Lists `queued` and `running` turns belonging to workspace `ws` for the Hub startup recovery
/// sweep ordered by `created_at ASC, id ASC` (`limit == 0` returns empty; capped at
/// [`MAX_SCOPE_LIST_LIMIT`]). Pass `after = Some((created_at, id))` for keyset pagination.
pub fn list_pending_turns_in_workspace(
    r: &mut impl Read,
    ws: &str,
    after: Option<(i64, &str)>,
    limit: u64,
) -> Result<Vec<ScopeTurn>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    let mut q = Query::select();
    q.columns(TURN_COLUMNS)
        .from("conversation_scope_turns")
        .and_where(Expr::cust(SQL_TURN_PENDING_PREDICATE))
        .and_where(scope_in_ws_exists("conversation_scope_turns", ws));
    if let Some((last_created_at, last_id)) = after {
        q.and_where(
            Expr::col("created_at")
                .gt(last_created_at)
                .or(Expr::col("created_at")
                    .eq(last_created_at)
                    .and(Expr::col("id").gt(last_id))),
        );
    }
    q.order_by("created_at", Order::Asc)
        .order_by("id", Order::Asc)
        .limit(limit);
    r.all(&q, turn_from_row)
}

/// Lists turns in `ws` triggered by `trigger_message_id` via `conversation_scope_turns_trigger_msg`
/// (`limit == 0` returns empty; capped at [`MAX_SCOPE_LIST_LIMIT`]).
pub fn list_turns_by_trigger_message(
    r: &mut impl Read,
    ws: &str,
    trigger_message_id: &str,
    limit: u64,
) -> Result<Vec<ScopeTurn>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    r.all(
        Query::select()
            .columns(TURN_COLUMNS)
            .from("conversation_scope_turns")
            .and_where(Expr::col("trigger_message_id").eq(trigger_message_id))
            .and_where(scope_in_ws_exists("conversation_scope_turns", ws))
            .order_by("created_at", Order::Asc)
            .order_by("id", Order::Asc)
            .limit(limit),
        turn_from_row,
    )
}

/// Atomically transitions a turn in `ws` from `expected_status` to `new_status` only when its
/// `generation == expected_generation`, validating `target_item_id` workspace ownership first when
/// supplied. Prevents reviving a `queued` turn concurrently cancelled by generation reset.
#[allow(clippy::too_many_arguments)]
pub fn transition_turn_status(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    expected_status: TurnStatus,
    expected_generation: i64,
    new_status: TurnStatus,
    target_item_id: Option<&str>,
    delivered_at: Option<i64>,
) -> Result<bool> {
    if expected_generation < 0 {
        return Err(rejected("expected turn generation must be >= 0"));
    }
    if let Some(item_id) = target_item_id {
        ensure_entity_in_workspace(w, "items", item_id, ws, "target item not found")?;
    }
    let mut q = Query::update();
    q.table("conversation_scope_turns")
        .value("status", new_status.as_str())
        .and_where(Expr::col("id").eq(id))
        .and_where(Expr::col("status").eq(expected_status.as_str()))
        .and_where(Expr::col("generation").eq(expected_generation))
        .and_where(scope_in_ws_exists("conversation_scope_turns", ws));
    if let Some(item_id) = target_item_id {
        q.value("target_item_id", item_id);
    }
    if let Some(ts) = delivered_at {
        q.value("delivered_at", ts);
    }
    let changed = w.exec(&q)?;
    Ok(changed > 0)
}

/// Updates `route_kind` and `target_item_id` for a currently `running` turn in `ws` matching
/// `expected_generation` under the Level-2 scope row lock.
pub fn update_turn_route(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    expected_generation: i64,
    route_kind: TurnRouteKind,
    target_item_id: Option<&str>,
) -> Result<bool> {
    if expected_generation < 0 {
        return Err(rejected("expected turn generation must be >= 0"));
    }
    let scope_hash: Option<String> = w.one(
        Query::select()
            .column("scope_hash")
            .from("conversation_scope_turns")
            .and_where(Expr::col("id").eq(id))
            .and_where(scope_in_ws_exists("conversation_scope_turns", ws)),
        |row| row.get(0),
    )?;
    let Some(scope_hash) = scope_hash else {
        return Ok(false);
    };
    lock_scope_row(w, ws, &scope_hash)?;
    if let Some(item_id) = target_item_id {
        ensure_entity_in_workspace(w, "items", item_id, ws, "target item not found")?;
    }
    let changed = w.exec(
        Query::update()
            .table("conversation_scope_turns")
            .value("route_kind", route_kind.as_str())
            .value("target_item_id", target_item_id)
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("scope_hash").eq(scope_hash.as_str()))
            .and_where(Expr::col("generation").eq(expected_generation))
            .and_where(Expr::col("status").eq(TurnStatus::Running.as_str()))
            .and_where(scope_in_ws_exists("conversation_scope_turns", ws)),
    )?;
    Ok(changed > 0)
}

/// Atomically transitions a currently `running` foreground turn (with `final_sent == false` and a
/// bound `active_session_id`) into `TurnStatus::Promoted`, inserts a running
/// `ScopeTaskKind::Research` row inheriting `scope.knowledge_truncated`, and clears
/// `conversation_scopes.active_session_id` without advancing `scope.generation`.
#[allow(clippy::too_many_arguments)]
pub fn promote_running_turn_to_research_task(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
    turn_id: &str,
    expected_generation: i64,
    ref_code: &str,
    title: &str,
    max_running: usize,
    now_ms: i64,
) -> Result<PromoteTurnOutcome> {
    validate_sha256_hex("scope_hash", scope_hash).map_err(map_val_err)?;
    if expected_generation < 0 {
        return Err(rejected("expected turn generation must be >= 0"));
    }
    let effective_max = max_running.min(MAX_BACKGROUND_TASKS_CEILING);
    lock_scope_row(w, ws, scope_hash)?;
    let scope = get(w, ws, scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if scope.effective_state() != ScopeState::Open {
        return Ok(PromoteTurnOutcome::ScopeNotOpen);
    }
    if scope.generation != expected_generation {
        return Ok(PromoteTurnOutcome::StaleGeneration);
    }
    let Some(turn) = get_turn(w, ws, turn_id)? else {
        return Ok(PromoteTurnOutcome::NotRunning);
    };
    if turn.scope_hash != scope_hash {
        return Ok(PromoteTurnOutcome::NotRunning);
    }
    if turn.generation != expected_generation {
        return Ok(PromoteTurnOutcome::StaleGeneration);
    }
    if turn.status != TurnStatus::Running || turn.final_sent {
        return Ok(PromoteTurnOutcome::NotRunning);
    }
    let Some(busy_sid) = scope.active_session_id.clone() else {
        return Ok(PromoteTurnOutcome::NotRunning);
    };
    if get_latest_task_by_session(w, ws, &busy_sid)?.is_some() {
        return Ok(PromoteTurnOutcome::NotRunning);
    }
    ensure_entity_in_workspace(w, "sessions", &busy_sid, ws, "task session not found")?;
    let running_count: i64 = w
        .one(
            Query::select()
                .expr(Func::count(Expr::col("id")))
                .from("conversation_scope_tasks")
                .and_where(Expr::col("scope_hash").eq(scope_hash))
                .and_where(Expr::cust(SQL_TASK_RUNNING_PREDICATE)),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    if running_count < 0 || running_count as usize >= effective_max {
        return Ok(PromoteTurnOutcome::CapExceeded);
    }
    let new_task = NewScopeTask {
        scope_hash,
        generation: expected_generation,
        task_kind: ScopeTaskKind::Research,
        item_id: None,
        session_id: Some(busy_sid.as_str()),
        ref_code,
        origin: ScopeTaskOrigin::Promoted,
        title,
        workspace_key: None,
        trigger_message_id: &turn.trigger_message_id,
        trigger_external_id: turn.trigger_external_id.as_deref(),
        now_ms,
    };
    validate_new_scope_task(&new_task)?;
    let promoted = transition_turn_status(
        w,
        ws,
        turn_id,
        TurnStatus::Running,
        expected_generation,
        TurnStatus::Promoted,
        None,
        None,
    )?;
    if !promoted {
        return Ok(PromoteTurnOutcome::NotRunning);
    }
    let id = insert_scope_task_row(w, &new_task, i64::from(scope.knowledge_truncated))?;
    let cleared = w.exec(
        Query::update()
            .table("conversation_scopes")
            .value("active_session_id", Option::<String>::None)
            .value("updated_at", now_ms)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("generation").eq(expected_generation)),
    )?;
    if cleared == 0 {
        return Err(StoreError::Conflict(
            "conversation scope generation changed while promoting turn".into(),
        ));
    }
    let task = get_task_unchecked(w, &id)?
        .ok_or_else(|| StoreError::NotFound("scope task missing after promote"))?;
    Ok(PromoteTurnOutcome::Promoted {
        task,
        session_id: busy_sid,
    })
}

/// Updates a turn's lifecycle `status`, optional `target_item_id` (verified in `ws`), and `delivered_at`.
pub fn update_turn_status(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    status: TurnStatus,
    target_item_id: Option<&str>,
    delivered_at: Option<i64>,
) -> Result<bool> {
    if let Some(item_id) = target_item_id {
        ensure_entity_in_workspace(w, "items", item_id, ws, "target item not found")?;
    }
    let mut q = Query::update();
    q.table("conversation_scope_turns")
        .value("status", status.as_str())
        .and_where(Expr::col("id").eq(id))
        .and_where(scope_in_ws_exists("conversation_scope_turns", ws));
    if let Some(item_id) = target_item_id {
        q.value("target_item_id", item_id);
    }
    if let Some(ts) = delivered_at {
        q.value("delivered_at", ts);
    }
    let changed = w.exec(&q)?;
    Ok(changed > 0)
}

pub(crate) fn record_turn_send_query(
    ws: &str,
    id: &str,
    expected_generation: i64,
    is_milestone: bool,
    is_final: bool,
    delivered_at: Option<i64>,
) -> UpdateStatement {
    let mut q = Query::update();
    q.table("conversation_scope_turns")
        .value(
            "sent_message_count",
            Expr::col("sent_message_count").add(1_i64),
        )
        .and_where(Expr::col("id").eq(id))
        .and_where(Expr::col("status").eq(TurnStatus::Running.as_str()))
        .and_where(Expr::col("generation").eq(expected_generation))
        .and_where(Expr::col("final_sent").eq(0_i64))
        .and_where(scope_in_ws_exists("conversation_scope_turns", ws));
    if is_milestone {
        q.value("milestone_count", Expr::col("milestone_count").add(1_i64));
    }
    // Keep `final_sent` monotonically non-decreasing (only flip to 1 while previously 0).
    if is_final {
        q.value("final_sent", 1_i64);
    }
    if is_final && let Some(ts) = delivered_at {
        q.value("delivered_at", ts);
    }
    q
}

/// Atomically increments a turn's `sent_message_count` and optional `milestone_count` / `final_sent`
/// counters under the Level-2 scope row lock in `ws`, only when the parent scope is effectively
/// `open` at `expected_generation` and the turn satisfies
/// `status = 'running' AND generation = expected_generation AND final_sent = 0`.
pub fn record_turn_send(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    expected_generation: i64,
    is_milestone: bool,
    is_final: bool,
    delivered_at: Option<i64>,
) -> Result<bool> {
    if expected_generation < 0 {
        return Err(rejected("expected turn generation must be >= 0"));
    }
    let scope_hash: Option<String> = w.one(
        Query::select()
            .column("scope_hash")
            .from("conversation_scope_turns")
            .and_where(Expr::col("id").eq(id))
            .and_where(scope_in_ws_exists("conversation_scope_turns", ws)),
        |row| row.get(0),
    )?;
    let Some(scope_hash) = scope_hash else {
        return Ok(false);
    };
    lock_scope_row(w, ws, &scope_hash)?;
    let Some(scope) = get(w, ws, &scope_hash)? else {
        return Ok(false);
    };
    if scope.effective_state() != ScopeState::Open || scope.generation != expected_generation {
        return Ok(false);
    }
    let q = record_turn_send_query(
        ws,
        id,
        expected_generation,
        is_milestone,
        is_final,
        delivered_at,
    );
    let changed = w.exec(&q)?;
    Ok(changed > 0)
}

/// Atomically records an outbound send for a running foreground turn under the Level-2 scope row
/// lock while enforcing `sent_message_count < max_messages` and (when `is_milestone == true`)
/// `milestone_count < max_milestones` both before and inside the SQL `UPDATE ... WHERE` clause.
#[allow(clippy::too_many_arguments)]
pub fn try_record_turn_send(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    expected_generation: i64,
    is_milestone: bool,
    is_final: bool,
    max_messages: i64,
    max_milestones: i64,
    delivered_at: Option<i64>,
) -> Result<RecordTurnSendOutcome> {
    if expected_generation < 0 {
        return Err(rejected("expected turn generation must be >= 0"));
    }
    if max_messages < 0 || max_milestones < 0 {
        return Err(rejected("turn send limits must be >= 0"));
    }
    let scope_hash: Option<String> = w.one(
        Query::select()
            .column("scope_hash")
            .from("conversation_scope_turns")
            .and_where(Expr::col("id").eq(id))
            .and_where(scope_in_ws_exists("conversation_scope_turns", ws)),
        |row| row.get(0),
    )?;
    let Some(scope_hash) = scope_hash else {
        return Ok(RecordTurnSendOutcome::NotRunning);
    };
    lock_scope_row(w, ws, &scope_hash)?;
    let Some(scope) = get(w, ws, &scope_hash)? else {
        return Ok(RecordTurnSendOutcome::StaleGeneration);
    };
    if scope.effective_state() != ScopeState::Open || scope.generation != expected_generation {
        return Ok(RecordTurnSendOutcome::StaleGeneration);
    }
    let Some(turn) = get_turn_unchecked(w, id)? else {
        return Ok(RecordTurnSendOutcome::NotRunning);
    };
    if turn.scope_hash != scope_hash || turn.status != TurnStatus::Running {
        return Ok(RecordTurnSendOutcome::NotRunning);
    }
    if turn.generation != expected_generation {
        return Ok(RecordTurnSendOutcome::StaleGeneration);
    }
    if turn.final_sent {
        return Ok(RecordTurnSendOutcome::AlreadyFinal);
    }
    if turn.sent_message_count >= max_messages {
        return Ok(RecordTurnSendOutcome::MessageLimitReached);
    }
    if is_milestone && turn.milestone_count >= max_milestones {
        return Ok(RecordTurnSendOutcome::MilestoneLimitReached);
    }
    let mut q = record_turn_send_query(
        ws,
        id,
        expected_generation,
        is_milestone,
        is_final,
        delivered_at,
    );
    q.and_where(Expr::col("sent_message_count").lt(max_messages));
    if is_milestone {
        q.and_where(Expr::col("milestone_count").lt(max_milestones));
    }
    let changed = w.exec(&q)?;
    Ok(if changed > 0 {
        RecordTurnSendOutcome::Recorded
    } else {
        RecordTurnSendOutcome::NotRunning
    })
}

/// Records the instant acknowledgment emoji chosen for a turn in `ws`.
pub fn set_turn_reaction(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    reaction_emoji: Option<&str>,
) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("conversation_scope_turns")
            .value("reaction_emoji", reaction_emoji)
            .and_where(Expr::col("id").eq(id))
            .and_where(scope_in_ws_exists("conversation_scope_turns", ws)),
    )?;
    Ok(changed > 0)
}

// ── conversation_scope_tasks ────────────────────────────────────────────────

fn get_task_unchecked(r: &mut impl Read, id: &str) -> Result<Option<ScopeTask>> {
    r.one(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("id").eq(id)),
        task_from_row,
    )
}

fn validate_new_scope_task(req: &NewScopeTask<'_>) -> Result<()> {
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
    Ok(())
}

fn insert_scope_task_row(
    w: &mut W<'_>,
    req: &NewScopeTask<'_>,
    initial_knowledge_truncated: i64,
) -> Result<String> {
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
    Ok(id)
}

fn is_workspace_busy_rejection(msg: &str) -> bool {
    msg.contains("conversation_scope_tasks_workspace_busy")
        || msg.contains("conversation_scope_tasks.workspace_key")
}

/// Inserts a background [`ScopeTask`] in `ws` under the Level-2 scope row lock, rejecting merged
/// scopes and stale generations (`StoreError::Conflict`) and validating `item`/`research`
/// invariants, canonical `workspace_key`, and same-workspace ownership of `item_id` and
/// `session_id` (#1262).
pub fn create_task(w: &mut W<'_>, ws: &str, req: &NewScopeTask<'_>) -> Result<ScopeTask> {
    validate_new_scope_task(req)?;

    lock_scope_row(w, ws, req.scope_hash)?;
    let scope = get(w, ws, req.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if scope.effective_state() == ScopeState::Merged {
        return Err(StoreError::Conflict(
            "cannot create task on a merged conversation scope".into(),
        ));
    }
    if req.generation != scope.generation {
        return Err(StoreError::Conflict(format!(
            "stale task generation {}: current scope generation is {}",
            req.generation, scope.generation
        )));
    }
    if let Some(item_id) = req.item_id {
        ensure_entity_in_workspace(w, "items", item_id, ws, "task item not found")?;
    }
    if let Some(session_id) = req.session_id {
        ensure_entity_in_workspace(w, "sessions", session_id, ws, "task session not found")?;
    }
    let initial_knowledge_truncated = i64::from(scope.knowledge_truncated);
    let id = insert_scope_task_row(w, req, initial_knowledge_truncated)?;
    get_task_unchecked(w, &id)?
        .ok_or_else(|| StoreError::NotFound("scope task missing after create"))
}

/// Inserts a background [`ScopeTask`] in `ws` under the Level-2 scope row lock while enforcing
/// `scope.effective_state() == ScopeState::Open`, `req.generation == scope.generation`, a per-scope
/// running task cap clamped to [`MAX_BACKGROUND_TASKS_CEILING`], and `workspace_key` mutual
/// exclusion mapped to [`CreateTaskOutcome::WorkspaceBusy`] without exposing cross-workspace
/// `ref_code` metadata.
pub fn create_task_bounded(
    w: &mut W<'_>,
    ws: &str,
    req: &NewScopeTask<'_>,
    max_running: usize,
) -> Result<CreateTaskOutcome> {
    validate_new_scope_task(req)?;
    let effective_max = max_running.min(MAX_BACKGROUND_TASKS_CEILING);

    lock_scope_row(w, ws, req.scope_hash)?;
    let scope = get(w, ws, req.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if scope.effective_state() != ScopeState::Open {
        return Ok(CreateTaskOutcome::ScopeNotOpen);
    }
    if req.generation != scope.generation {
        return Ok(CreateTaskOutcome::StaleGeneration);
    }
    let running_count: i64 = w
        .one(
            Query::select()
                .expr(Func::count(Expr::col("id")))
                .from("conversation_scope_tasks")
                .and_where(Expr::col("scope_hash").eq(req.scope_hash))
                .and_where(Expr::cust(SQL_TASK_RUNNING_PREDICATE)),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    if running_count < 0 || running_count as usize >= effective_max {
        return Ok(CreateTaskOutcome::CapExceeded);
    }
    if let Some(item_id) = req.item_id {
        ensure_entity_in_workspace(w, "items", item_id, ws, "task item not found")?;
    }
    if let Some(session_id) = req.session_id {
        ensure_entity_in_workspace(w, "sessions", session_id, ws, "task session not found")?;
    }
    if let Some(wk) = req.workspace_key
        && let Some(existing) = get_running_task_by_workspace_key(w, ws, wk)?
    {
        return Ok(CreateTaskOutcome::WorkspaceBusy {
            conflicting_ref: Some(existing.ref_code),
        });
    }
    let initial_knowledge_truncated = i64::from(scope.knowledge_truncated);
    // Run the INSERT inside a savepoint so a PostgreSQL unique violation on
    // `conversation_scope_tasks_workspace_busy` rolls back only the statement, keeping `w` usable.
    let inserted =
        w.scope::<_, StoreError>(|sw| insert_scope_task_row(sw, req, initial_knowledge_truncated));
    let id = match inserted {
        Ok(id) => id,
        Err(StoreError::Rejected(msg)) => {
            if let Some(wk) = req.workspace_key
                && is_workspace_busy_rejection(&msg)
            {
                let conflicting_ref =
                    get_running_task_by_workspace_key(w, ws, wk)?.map(|task| task.ref_code);
                return Ok(CreateTaskOutcome::WorkspaceBusy { conflicting_ref });
            }
            return Err(StoreError::Rejected(msg));
        }
        Err(err) => return Err(err),
    };
    let task = get_task_unchecked(w, &id)?
        .ok_or_else(|| StoreError::NotFound("scope task missing after create"))?;
    Ok(CreateTaskOutcome::Created(task))
}

/// Fetches a [`ScopeTask`] in workspace `ws` by primary key `id`.
pub fn get_task(r: &mut impl Read, ws: &str, id: &str) -> Result<Option<ScopeTask>> {
    let Some(task) = get_task_unchecked(r, id)? else {
        return Ok(None);
    };
    if !scope_in_workspace(r, ws, &task.scope_hash)? {
        return Ok(None);
    }
    Ok(Some(task))
}

/// Looks up a [`ScopeTask`] in `ws` by `(scope_hash, ref_code)`.
pub fn get_task_by_ref(
    r: &mut impl Read,
    ws: &str,
    scope_hash: &str,
    ref_code: &str,
) -> Result<Option<ScopeTask>> {
    let Some(task) = r.one(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("ref_code").eq(ref_code)),
        task_from_row,
    )?
    else {
        return Ok(None);
    };
    if !scope_in_workspace(r, ws, scope_hash)? {
        return Ok(None);
    }
    Ok(Some(task))
}

/// Looks up a background [`ScopeTask`] in `ws` by unique `item_id`.
pub fn get_task_by_item(r: &mut impl Read, ws: &str, item_id: &str) -> Result<Option<ScopeTask>> {
    let Some(task) = r.one(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("item_id").is_not_null())
            .and_where(Expr::col("item_id").eq(item_id)),
        task_from_row,
    )?
    else {
        return Ok(None);
    };
    if !scope_in_workspace(r, ws, &task.scope_hash)? {
        return Ok(None);
    }
    Ok(Some(task))
}

/// Builds the workspace-scoped lookup query backed by `conversation_scope_tasks_session`.
/// Fetches up to 2 rows so callers detect ambiguous duplicate session bindings and fail closed.
pub(crate) fn get_latest_task_by_session_query(ws: &str, session_id: &str) -> SelectStatement {
    let mut q = Query::select();
    q.columns(TASK_COLUMNS)
        .from("conversation_scope_tasks")
        .and_where(Expr::col("session_id").is_not_null())
        .and_where(Expr::col("session_id").eq(session_id))
        .and_where(scope_in_ws_exists("conversation_scope_tasks", ws))
        .order_by("created_at", Order::Desc)
        .order_by("id", Order::Desc)
        .limit(2);
    q
}

/// Looks up the unique background [`ScopeTask`] in `ws` bound to `session_id` via
/// `conversation_scope_tasks_session`. Fails closed with `StoreError::Conflict` if more than one
/// row references the same `session_id`.
pub fn get_latest_task_by_session(
    r: &mut impl Read,
    ws: &str,
    session_id: &str,
) -> Result<Option<ScopeTask>> {
    let q = get_latest_task_by_session_query(ws, session_id);
    let mut rows = r.all(&q, task_from_row)?;
    if rows.len() > 1 {
        return Err(StoreError::Conflict(
            "multiple conversation scope tasks bound to the same session".into(),
        ));
    }
    Ok(rows.pop())
}

/// Finds the currently running task in `ws` locking `workspace_key` via
/// `conversation_scope_tasks_workspace_busy` (returns `None` when held by another workspace so
/// metadata never leaks across tenants).
pub fn get_running_task_by_workspace_key(
    r: &mut impl Read,
    ws: &str,
    workspace_key: &str,
) -> Result<Option<ScopeTask>> {
    let Some(task) = r.one(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("workspace_key").is_not_null())
            .and_where(Expr::col("workspace_key").eq(workspace_key))
            .and_where(Expr::cust(SQL_TASK_RUNNING_PREDICATE)),
        task_from_row,
    )?
    else {
        return Ok(None);
    };
    if !scope_in_workspace(r, ws, &task.scope_hash)? {
        return Ok(None);
    }
    Ok(Some(task))
}

/// Lists background tasks for `scope_hash` in `ws` matching `status`, ordered by
/// `(created_at ASC, id ASC)` (`limit == 0` returns empty; capped at [`MAX_SCOPE_LIST_LIMIT`]).
pub fn list_tasks_by_scope_status(
    r: &mut impl Read,
    ws: &str,
    scope_hash: &str,
    status: ScopeTaskStatus,
    limit: u64,
) -> Result<Vec<ScopeTask>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    if !scope_in_workspace(r, ws, scope_hash)? {
        return Ok(Vec::new());
    }
    r.all(
        Query::select()
            .columns(TASK_COLUMNS)
            .from("conversation_scope_tasks")
            .and_where(Expr::col("scope_hash").eq(scope_hash))
            .and_where(Expr::col("status").eq(status.as_str()))
            .order_by("created_at", Order::Asc)
            .order_by("id", Order::Asc)
            .limit(limit),
        task_from_row,
    )
}

pub(crate) fn list_recent_tasks_by_scope_query(scope_hash: &str, limit: u64) -> SelectStatement {
    let running_first = Expr::case(
        Expr::col("status").eq(ScopeTaskStatus::Running.as_str()),
        Expr::Constant(0_i64.into()),
    )
    .finally(Expr::Constant(1_i64.into()));
    let mut query = Query::select();
    query
        .columns(TASK_COLUMNS)
        .from("conversation_scope_tasks")
        .and_where(Expr::col("scope_hash").eq(scope_hash))
        .order_by_expr(running_first.into(), Order::Asc)
        .order_by("updated_at", Order::Desc)
        .order_by("id", Order::Desc)
        .limit(limit);
    query
}

/// Lists background tasks for `scope_hash` in `ws`, placing `running` tasks first followed by
/// recent terminal rows ordered deterministically by `(updated_at DESC, id DESC)` (`limit == 0`
/// returns empty; capped at [`MAX_SCOPE_LIST_LIMIT`]).
pub fn list_recent_tasks_by_scope(
    r: &mut impl Read,
    ws: &str,
    scope_hash: &str,
    limit: u64,
) -> Result<Vec<ScopeTask>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    if !scope_in_workspace(r, ws, scope_hash)? {
        return Ok(Vec::new());
    }
    let query = list_recent_tasks_by_scope_query(scope_hash, limit);
    r.all(&query, task_from_row)
}

/// Lists currently running background tasks belonging to workspace `ws` after an optional
/// `(created_at, id)` keyset cursor (`limit == 0` returns empty; capped at [`MAX_SCOPE_LIST_LIMIT`]).
pub fn list_running_tasks_in_workspace_after(
    r: &mut impl Read,
    ws: &str,
    after: Option<(i64, &str)>,
    limit: u64,
) -> Result<Vec<ScopeTask>> {
    let Some(limit) = clamp_list_limit(limit) else {
        return Ok(Vec::new());
    };
    let mut q = Query::select();
    q.columns(TASK_COLUMNS)
        .from("conversation_scope_tasks")
        .and_where(Expr::cust(SQL_TASK_RUNNING_PREDICATE))
        .and_where(scope_in_ws_exists("conversation_scope_tasks", ws))
        .order_by("created_at", Order::Asc)
        .order_by("id", Order::Asc)
        .limit(limit);
    if let Some((after_ts, after_id)) = after {
        q.and_where(
            Expr::col("created_at")
                .gt(after_ts)
                .or(Expr::col("created_at")
                    .eq(after_ts)
                    .and(Expr::col("id").gt(after_id))),
        );
    }
    r.all(&q, task_from_row)
}

/// Lists currently running background tasks belonging to workspace `ws` for the Hub startup
/// recovery sweep (`limit == 0` returns empty; capped at [`MAX_SCOPE_LIST_LIMIT`]).
pub fn list_running_tasks_in_workspace(
    r: &mut impl Read,
    ws: &str,
    limit: u64,
) -> Result<Vec<ScopeTask>> {
    list_running_tasks_in_workspace_after(r, ws, None, limit)
}

/// Atomically updates a task's status, optional `result_delivered_at`, and `updated_at` within `ws`.
///
/// Guards the `Running` transition in SQL with `(task_kind <> 'research' OR session_id IS NOT NULL)`
/// so a concurrent `sessions ON DELETE SET NULL` cannot leave a running `research` task orphaned.
pub fn update_task_status(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    status: ScopeTaskStatus,
    result_delivered_at: Option<i64>,
    now_ms: i64,
) -> Result<bool> {
    let mut q = Query::update();
    q.table("conversation_scope_tasks")
        .value("status", status.as_str())
        .value("updated_at", now_ms)
        .and_where(Expr::col("id").eq(id))
        .and_where(scope_in_ws_exists("conversation_scope_tasks", ws));
    if status == ScopeTaskStatus::Running {
        q.and_where(
            Expr::col("task_kind")
                .ne(ScopeTaskKind::Research.as_str())
                .or(Expr::col("session_id").is_not_null()),
        );
    }
    if let Some(ts) = result_delivered_at {
        q.value("result_delivered_at", ts);
    }
    let changed = w.exec(&q)?;
    if changed > 0 {
        return Ok(true);
    }
    if status == ScopeTaskStatus::Running
        && let Some(task) = get_task(w, ws, id)?
        && task.task_kind == ScopeTaskKind::Research
        && task.session_id.is_none()
    {
        return Err(rejected(
            "cannot set research scope task to running without session_id",
        ));
    }
    Ok(false)
}

/// Atomically compares and swaps a task's status from `expected_status` to `new_status` under the
/// Level-2 scope row lock followed by the Level-3 task row lock within `ws`.
pub fn transition_task_status(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    expected_status: ScopeTaskStatus,
    new_status: ScopeTaskStatus,
    result_delivered_at: Option<i64>,
    now_ms: i64,
) -> Result<bool> {
    let scope_hash: Option<String> = w.one(
        Query::select()
            .column("scope_hash")
            .from("conversation_scope_tasks")
            .and_where(Expr::col("id").eq(id))
            .and_where(scope_in_ws_exists("conversation_scope_tasks", ws)),
        |row| row.get(0),
    )?;
    let Some(scope_hash) = scope_hash else {
        return Ok(false);
    };
    lock_scope_row(w, ws, &scope_hash)?;
    lock_task_row(w, id)?;
    let mut q = Query::update();
    q.table("conversation_scope_tasks")
        .value("status", new_status.as_str())
        .value("updated_at", now_ms)
        .and_where(Expr::col("id").eq(id))
        .and_where(Expr::col("scope_hash").eq(scope_hash.as_str()))
        .and_where(Expr::col("status").eq(expected_status.as_str()))
        .and_where(scope_in_ws_exists("conversation_scope_tasks", ws));
    if new_status == ScopeTaskStatus::Running {
        q.and_where(
            Expr::col("task_kind")
                .ne(ScopeTaskKind::Research.as_str())
                .or(Expr::col("session_id").is_not_null()),
        );
    }
    if let Some(ts) = result_delivered_at {
        q.value("result_delivered_at", ts);
    }
    let changed = w.exec(&q)?;
    if changed > 0 {
        return Ok(true);
    }
    if new_status == ScopeTaskStatus::Running
        && let Some(task) = get_task_unchecked(w, id)?
        && task.scope_hash == scope_hash
        && task.status == expected_status
        && task.task_kind == ScopeTaskKind::Research
        && task.session_id.is_none()
    {
        return Err(rejected(
            "cannot set research scope task to running without session_id",
        ));
    }
    Ok(false)
}

/// Atomically increments a task's delivered `milestone_count` by 1 in a single SQL `UPDATE` scoped to `ws`.
pub fn increment_task_milestone(w: &mut W<'_>, ws: &str, id: &str, now_ms: i64) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("conversation_scope_tasks")
            .value("milestone_count", Expr::col("milestone_count").add(1_i64))
            .value("updated_at", now_ms)
            .and_where(Expr::col("id").eq(id))
            .and_where(scope_in_ws_exists("conversation_scope_tasks", ws)),
    )?;
    Ok(changed > 0)
}

/// Atomically checks `status = 'running' AND result_delivered_at IS NULL AND milestone_count <
/// max_appends` and increments `milestone_count` by 1 under the Level-2 scope lock followed by the
/// Level-3 task lock.
pub fn try_increment_task_milestone(
    w: &mut W<'_>,
    ws: &str,
    task_id: &str,
    max_appends: i64,
    now_ms: i64,
) -> Result<bool> {
    if max_appends <= 0 {
        return Ok(false);
    }
    let scope_hash: Option<String> = w.one(
        Query::select()
            .column("scope_hash")
            .from("conversation_scope_tasks")
            .and_where(Expr::col("id").eq(task_id))
            .and_where(scope_in_ws_exists("conversation_scope_tasks", ws)),
        |row| row.get(0),
    )?;
    let Some(scope_hash) = scope_hash else {
        return Ok(false);
    };
    lock_scope_row(w, ws, &scope_hash)?;
    lock_task_row(w, task_id)?;
    let changed = w.exec(
        Query::update()
            .table("conversation_scope_tasks")
            .value(
                "milestone_count",
                Expr::col("milestone_count").add(Expr::Constant(1_i64.into())),
            )
            .value("updated_at", now_ms)
            .and_where(Expr::col("id").eq(task_id))
            .and_where(Expr::col("scope_hash").eq(scope_hash.as_str()))
            .and_where(Expr::col("status").eq(ScopeTaskStatus::Running.as_str()))
            .and_where(Expr::col("result_delivered_at").is_null())
            .and_where(Expr::col("milestone_count").lt(max_appends))
            .and_where(scope_in_ws_exists("conversation_scope_tasks", ws)),
    )?;
    Ok(changed > 0)
}

/// Atomically records `result_delivered_at = now_ms` when a task in `ws` is still `running` and
/// has not yet recorded final delivery, under the Level-2 scope lock followed by the Level-3 task
/// lock.
pub fn try_mark_task_final_delivered(
    w: &mut W<'_>,
    ws: &str,
    task_id: &str,
    now_ms: i64,
) -> Result<bool> {
    let scope_hash: Option<String> = w.one(
        Query::select()
            .column("scope_hash")
            .from("conversation_scope_tasks")
            .and_where(Expr::col("id").eq(task_id))
            .and_where(scope_in_ws_exists("conversation_scope_tasks", ws)),
        |row| row.get(0),
    )?;
    let Some(scope_hash) = scope_hash else {
        return Ok(false);
    };
    lock_scope_row(w, ws, &scope_hash)?;
    lock_task_row(w, task_id)?;
    let changed = w.exec(
        Query::update()
            .table("conversation_scope_tasks")
            .value("result_delivered_at", now_ms)
            .value("updated_at", now_ms)
            .and_where(Expr::col("id").eq(task_id))
            .and_where(Expr::col("scope_hash").eq(scope_hash.as_str()))
            .and_where(Expr::col("status").eq(ScopeTaskStatus::Running.as_str()))
            .and_where(Expr::col("result_delivered_at").is_null())
            .and_where(scope_in_ws_exists("conversation_scope_tasks", ws)),
    )?;
    Ok(changed > 0)
}

// ── conversation_scope_knowledge ────────────────────────────────────────────

/// Records a deduplicated foreground [`ScopeKnowledgeRecord`] for `(scope_hash, generation)` in
/// `ws` under the Level-2 scope row lock. Fails closed (`StoreError::Conflict`) if `generation`
/// no longer matches the scope's current generation. When [`MAX_KNOWLEDGE_RECORDS_PER_GENERATION`]
/// is reached, sets `knowledge_truncated = 1` on the scope and on all undelivered
/// (`result_delivered_at IS NULL`) tasks of that generation.
pub fn record_foreground_knowledge(
    w: &mut W<'_>,
    ws: &str,
    scope_hash: &str,
    generation: i64,
    record: &ScopeKnowledgeRecord,
    now_ms: i64,
) -> Result<RecordKnowledgeOutcome> {
    validate_sha256_hex("scope_hash", scope_hash).map_err(map_val_err)?;
    if generation < 0 {
        return Err(rejected("knowledge generation must be >= 0"));
    }
    lock_scope_row(w, ws, scope_hash)?;
    let scope = get(w, ws, scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;
    if generation != scope.generation {
        return Err(StoreError::Conflict(format!(
            "stale foreground knowledge generation {generation}: current scope generation is {}",
            scope.generation
        )));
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
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("scope_hash").eq(scope_hash))
                .and_where(Expr::col("generation").eq(generation)),
        )?;
        w.exec(
            Query::update()
                .table("conversation_scope_tasks")
                .value("knowledge_truncated", 1_i64)
                .value("updated_at", now_ms)
                .and_where(Expr::col("scope_hash").eq(scope_hash))
                .and_where(Expr::col("generation").eq(generation))
                .and_where(Expr::col("result_delivered_at").is_null()),
        )?;
        return Ok(RecordKnowledgeOutcome::Truncated);
    }

    let record_json = serde_json::to_string(record)?;
    let inserted = w.exec(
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
            ])
            .on_conflict(OnConflict::new().do_nothing().to_owned()),
    )?;
    if inserted == 0 {
        return Ok(RecordKnowledgeOutcome::Duplicate { entry_hash });
    }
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

/// Records a deduplicated [`ScopeKnowledgeRecord`] bound to `task_id` in `ws` (using
/// `task.generation`, #1262), locking the task's immutable parent Level-2 scope row before the
/// Level-3 task row to avoid lock inversion with PostgreSQL FK `FOR KEY SHARE` checks during
/// concurrent [`record_foreground_knowledge`] truncation propagation.
pub fn record_task_knowledge(
    w: &mut W<'_>,
    ws: &str,
    task_id: &str,
    record: &ScopeKnowledgeRecord,
    now_ms: i64,
) -> Result<RecordKnowledgeOutcome> {
    let initial =
        get_task(w, ws, task_id)?.ok_or_else(|| StoreError::NotFound("scope task not found"))?;
    lock_scope_row(w, ws, &initial.scope_hash)?;
    lock_task_row(w, task_id)?;
    let task =
        get_task(w, ws, task_id)?.ok_or_else(|| StoreError::NotFound("scope task not found"))?;
    if task.scope_hash != initial.scope_hash {
        return Err(StoreError::Conflict(
            "conversation scope task changed scope unexpectedly".into(),
        ));
    }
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
    let inserted = w.exec(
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
            ])
            .on_conflict(OnConflict::new().do_nothing().to_owned()),
    )?;
    if inserted == 0 {
        return Ok(RecordKnowledgeOutcome::Duplicate { entry_hash });
    }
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

fn list_foreground_knowledge_unchecked(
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
            .order_by("id", Order::Asc)
            .limit(MAX_KNOWLEDGE_RECORDS_PER_GENERATION as u64),
        knowledge_from_row,
    )
}

fn list_task_knowledge_unchecked(
    r: &mut impl Read,
    task_id: &str,
) -> Result<Vec<StoredScopeKnowledge>> {
    r.all(
        Query::select()
            .columns(KNOWLEDGE_COLUMNS)
            .from("conversation_scope_knowledge")
            .and_where(Expr::col("task_id").is_not_null())
            .and_where(Expr::col("task_id").eq(task_id))
            .order_by("id", Order::Asc)
            .limit(MAX_KNOWLEDGE_RECORDS_PER_GENERATION as u64),
        knowledge_from_row,
    )
}

/// Lists foreground knowledge records for `(scope_hash, generation)` in `ws` where `task_id IS NULL`
/// (bounded to [`MAX_KNOWLEDGE_RECORDS_PER_GENERATION`]).
pub fn list_foreground_knowledge(
    r: &mut impl Read,
    ws: &str,
    scope_hash: &str,
    generation: i64,
) -> Result<Vec<StoredScopeKnowledge>> {
    if !scope_in_workspace(r, ws, scope_hash)? {
        return Ok(Vec::new());
    }
    list_foreground_knowledge_unchecked(r, scope_hash, generation)
}

/// Lists task-scoped knowledge records for `task_id` in `ws` where `task_id IS NOT NULL`
/// (bounded to [`MAX_KNOWLEDGE_RECORDS_PER_GENERATION`]).
pub fn list_task_knowledge(
    r: &mut impl Read,
    ws: &str,
    task_id: &str,
) -> Result<Vec<StoredScopeKnowledge>> {
    if get_task(r, ws, task_id)?.is_none() {
        return Ok(Vec::new());
    }
    list_task_knowledge_unchecked(r, task_id)
}

/// Loads the union of parent foreground knowledge for `(task.scope_hash, task.generation)` and
/// task knowledge for `task_id` within `ws`, deduplicated by `entry_hash` (#1262).
pub fn list_effective_task_knowledge(
    r: &mut impl Read,
    ws: &str,
    task_id: &str,
) -> Result<EffectiveKnowledgeBundle> {
    let task =
        get_task(r, ws, task_id)?.ok_or_else(|| StoreError::NotFound("scope task not found"))?;
    let scope = get(r, ws, &task.scope_hash)?
        .ok_or_else(|| StoreError::NotFound("conversation scope not found"))?;

    let fg = list_foreground_knowledge_unchecked(r, &task.scope_hash, task.generation)?;
    let own = list_task_knowledge_unchecked(r, task_id)?;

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
