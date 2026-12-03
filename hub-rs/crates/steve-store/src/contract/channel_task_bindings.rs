//! Durable repository for `task_channel_bindings`: explicit binding between a long-running
//! task/item and an IM channel thread or Bot live turn (`channel.v2`).

use sea_query::{Expr, ExprTrait, OnConflict, Order, Query};

use crate::{Read, Result, W};

/// How updates for a bound task are delivered to its channel space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskReportingMode {
    /// Bot mode (`CapabilityKey::LiveTurn`): native streaming execution card + proactive cards.
    LiveTurn,
    /// Delegated-user mode (`Mode::Own`) or plugins without `LiveTurn`: append concise updates in
    /// the bound thread at key lifecycle nodes.
    ThreadAppend,
}

impl TaskReportingMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LiveTurn => "live_turn",
            Self::ThreadAppend => "thread_append",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "live_turn" => Self::LiveTurn,
            _ => Self::ThreadAppend,
        }
    }
}

/// Lifecycle stage of a reported task update.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskStage {
    Started,
    Progress,
    Milestone,
    Blocked,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Progress => "progress",
            Self::Milestone => "milestone",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "started" => Some(Self::Started),
            "progress" => Some(Self::Progress),
            "milestone" => Some(Self::Milestone),
            "blocked" => Some(Self::Blocked),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// One durable binding between a task (`task_id`) and a channel thread / live turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskChannelBinding {
    pub task_id: String,
    pub workspace_id: String,
    pub connection_id: String,
    pub space_id: String,
    pub thread_key: Option<String>,
    pub root_message_id: Option<String>,
    pub status_message_id: Option<String>,
    pub reporting_mode: TaskReportingMode,
    pub requester_principal_id: Option<String>,
    pub requester_name: Option<String>,
    pub active_turn_id: Option<String>,
    pub last_stage: Option<TaskStage>,
    pub last_summary_hash: Option<String>,
    pub last_report_at: Option<i64>,
    pub last_error_hash: Option<String>,
    pub last_error_at: Option<i64>,
    pub last_diag_seq: i64,
    pub terminal_delivered: bool,
    pub active: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Input parameters for creating or updating a [`TaskChannelBinding`].
pub struct BindTaskChannel<'a> {
    pub task_id: &'a str,
    pub workspace_id: &'a str,
    pub connection_id: &'a str,
    pub space_id: &'a str,
    pub thread_key: Option<&'a str>,
    pub root_message_id: Option<&'a str>,
    pub status_message_id: Option<&'a str>,
    pub reporting_mode: TaskReportingMode,
    pub requester_principal_id: Option<&'a str>,
    pub requester_name: Option<&'a str>,
    pub now_ms: i64,
}

/// Durable progress-report state recorded after sending a stage update or proactive notification.
pub struct RecordTaskReport<'a> {
    pub thread_key: Option<&'a str>,
    pub status_message_id: Option<&'a str>,
    pub stage: TaskStage,
    pub summary_hash: &'a str,
    pub error_hash: Option<&'a str>,
    pub diag_seq: Option<i64>,
    pub terminal_delivered: bool,
    pub now_ms: i64,
}

const COLUMNS: [&str; 21] = [
    "task_id",
    "workspace_id",
    "connection_id",
    "space_id",
    "thread_key",
    "root_message_id",
    "status_message_id",
    "reporting_mode",
    "requester_principal_id",
    "requester_name",
    "active_turn_id",
    "last_stage",
    "last_summary_hash",
    "last_report_at",
    "last_error_hash",
    "last_error_at",
    "last_diag_seq",
    "terminal_delivered",
    "active",
    "created_at",
    "updated_at",
];

fn from_row(row: &crate::contract::Row<'_>) -> Result<TaskChannelBinding> {
    let mode_raw: String = row.get(7)?;
    let stage_raw: Option<String> = row.get(11)?;
    Ok(TaskChannelBinding {
        task_id: row.get(0)?,
        workspace_id: row.get(1)?,
        connection_id: row.get(2)?,
        space_id: row.get(3)?,
        thread_key: row.get(4)?,
        root_message_id: row.get(5)?,
        status_message_id: row.get(6)?,
        reporting_mode: TaskReportingMode::parse(&mode_raw),
        requester_principal_id: row.get(8)?,
        requester_name: row.get(9)?,
        active_turn_id: row.get(10)?,
        last_stage: stage_raw.as_deref().and_then(TaskStage::parse),
        last_summary_hash: row.get(12)?,
        last_report_at: row.get(13)?,
        last_error_hash: row.get(14)?,
        last_error_at: row.get(15)?,
        last_diag_seq: row.get(16)?,
        terminal_delivered: row.get::<i64>(17)? != 0,
        active: row.get::<i64>(18)? != 0,
        created_at: row.get(19)?,
        updated_at: row.get(20)?,
    })
}

/// Upserts an active task-to-channel binding for `b.task_id`.
pub fn bind(w: &mut W<'_>, b: &BindTaskChannel<'_>) -> Result<()> {
    w.exec(
        Query::insert()
            .into_table("task_channel_bindings")
            .columns(COLUMNS)
            .values_panic([
                b.task_id.into(),
                b.workspace_id.into(),
                b.connection_id.into(),
                b.space_id.into(),
                b.thread_key.into(),
                b.root_message_id.into(),
                b.status_message_id.into(),
                b.reporting_mode.as_str().into(),
                b.requester_principal_id.into(),
                b.requester_name.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                Option::<i64>::None.into(),
                Option::<String>::None.into(),
                Option::<i64>::None.into(),
                0i64.into(),
                0i64.into(),
                1i64.into(),
                b.now_ms.into(),
                b.now_ms.into(),
            ])
            .on_conflict(
                OnConflict::column("task_id")
                    .update_columns([
                        "connection_id",
                        "space_id",
                        "thread_key",
                        "root_message_id",
                        "status_message_id",
                        "reporting_mode",
                        "requester_principal_id",
                        "requester_name",
                        "active",
                        "updated_at",
                    ])
                    .to_owned(),
            ),
    )?;
    Ok(())
}

/// Fetches the binding for `task_id` within `ws`.
pub fn get(r: &mut impl Read, ws: &str, task_id: &str) -> Result<Option<TaskChannelBinding>> {
    r.one(
        Query::select()
            .columns(COLUMNS)
            .from("task_channel_bindings")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("task_id").eq(task_id)),
        from_row,
    )
}

/// Lists all currently active bindings (used for restart reconciliation and live-turn lookup).
pub fn list_active(r: &mut impl Read) -> Result<Vec<TaskChannelBinding>> {
    r.all(
        Query::select()
            .columns(COLUMNS)
            .from("task_channel_bindings")
            .and_where(Expr::col("active").eq(1i64))
            .order_by("created_at", Order::Asc),
        from_row,
    )
}

/// Finds all active bindings anchored to `(ws, space_id, thread_key)`.
pub fn find_active_by_space_thread(
    r: &mut impl Read,
    ws: &str,
    space_id: &str,
    thread_key: Option<&str>,
) -> Result<Vec<TaskChannelBinding>> {
    let mut q = Query::select();
    q.columns(COLUMNS)
        .from("task_channel_bindings")
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("space_id").eq(space_id))
        .and_where(Expr::col("active").eq(1i64))
        .order_by("created_at", Order::Asc);
    match thread_key {
        Some(t) => {
            q.and_where(Expr::col("thread_key").eq(t));
        }
        None => {
            q.and_where(Expr::col("thread_key").is_null());
        }
    }
    r.all(&q, from_row)
}

/// Records or clears the active Bot live-turn ID associated with `task_id`.
pub fn set_active_turn(
    w: &mut W<'_>,
    ws: &str,
    task_id: &str,
    active_turn_id: Option<&str>,
    thread_key: Option<&str>,
    status_message_id: Option<&str>,
    now_ms: i64,
) -> Result<bool> {
    let mut q = Query::update();
    q.table("task_channel_bindings")
        .value("active_turn_id", active_turn_id)
        .value("updated_at", now_ms)
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("task_id").eq(task_id));
    if let Some(tk) = thread_key {
        q.value("thread_key", tk);
    }
    if let Some(mid) = status_message_id {
        q.value("status_message_id", mid);
    }
    Ok(w.exec(&q)? > 0)
}

/// Updates the latest status message anchor for `task_id`.
pub fn update_status_message(
    w: &mut W<'_>,
    ws: &str,
    task_id: &str,
    status_message_id: &str,
    updated_at: i64,
) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("task_channel_bindings")
            .value("status_message_id", status_message_id)
            .value("updated_at", updated_at)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("task_id").eq(task_id)),
    )?;
    Ok(changed > 0)
}

/// Records delivery of one task update (locks thread anchor, advances dedup/cooldown watermarks,
/// and deactivates the binding once a terminal update is delivered).
pub fn record_report(
    w: &mut W<'_>,
    ws: &str,
    task_id: &str,
    report: &RecordTaskReport<'_>,
) -> Result<bool> {
    let Some(current) = get(w, ws, task_id)? else {
        return Ok(false);
    };
    let next_diag = match report.diag_seq {
        Some(seq) => std::cmp::max(current.last_diag_seq, seq),
        None => current.last_diag_seq,
    };
    let terminal_done = current.terminal_delivered || report.terminal_delivered;
    let mut q = Query::update();
    q.table("task_channel_bindings")
        .value("last_stage", report.stage.as_str())
        .value("last_summary_hash", report.summary_hash)
        .value("last_report_at", report.now_ms)
        .value("last_diag_seq", next_diag)
        .value(
            "terminal_delivered",
            if terminal_done { 1i64 } else { 0i64 },
        )
        .value("updated_at", report.now_ms)
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("task_id").eq(task_id));

    if let Some(tk) = report.thread_key {
        q.value("thread_key", tk);
    }
    if let Some(mid) = report.status_message_id {
        q.value("status_message_id", mid);
    }
    if let Some(err_hash) = report.error_hash {
        q.value("last_error_hash", err_hash);
        q.value("last_error_at", report.now_ms);
    }
    if report.stage.is_terminal() {
        q.value("active", 0i64);
        q.value("active_turn_id", Option::<String>::None);
    }
    Ok(w.exec(&q)? > 0)
}

/// Atomically claims single-delivery terminal reporting for `task_id`.
///
/// Uses a single conditional `UPDATE ... WHERE terminal_delivered = 0` so concurrent workers or
/// replayed `WorkEvent::Item` deliveries can never double-send a terminal notification.
pub fn claim_terminal_delivery(
    w: &mut W<'_>,
    ws: &str,
    task_id: &str,
    stage: TaskStage,
    summary_hash: &str,
    diag_seq: Option<i64>,
    now_ms: i64,
) -> Result<bool> {
    let mut q = Query::update();
    q.table("task_channel_bindings")
        .value("active", 0i64)
        .value("terminal_delivered", 1i64)
        .value("active_turn_id", Option::<String>::None)
        .value("last_stage", stage.as_str())
        .value("last_summary_hash", summary_hash)
        .value("last_report_at", now_ms)
        .value("updated_at", now_ms)
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("task_id").eq(task_id))
        .and_where(Expr::col("terminal_delivered").eq(0i64));
    if let Some(seq) = diag_seq {
        q.value("last_diag_seq", seq);
    }
    Ok(w.exec(&q)? > 0)
}

/// Releases an atomic terminal delivery claim when delivery failed transiently and must be retried.
pub fn release_terminal_claim(w: &mut W<'_>, ws: &str, task_id: &str, now_ms: i64) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("task_channel_bindings")
            .value("active", 1i64)
            .value("terminal_delivered", 0i64)
            .value("updated_at", now_ms)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("task_id").eq(task_id))
            .and_where(Expr::col("terminal_delivered").eq(1i64)),
    )?;
    Ok(changed > 0)
}

/// Clears `active_turn_id` only if it currently matches `turn_id`.
pub fn clear_active_turn(
    w: &mut W<'_>,
    ws: &str,
    task_id: &str,
    turn_id: &str,
    now_ms: i64,
) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("task_channel_bindings")
            .value("active_turn_id", Option::<String>::None)
            .value("updated_at", now_ms)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("task_id").eq(task_id))
            .and_where(Expr::col("active_turn_id").eq(turn_id)),
    )?;
    Ok(changed > 0)
}

/// Lists active task bindings that have not yet delivered a terminal summary (bounded by `limit`).
pub fn list_active_pending_terminal(
    r: &mut impl Read,
    limit: u64,
) -> Result<Vec<TaskChannelBinding>> {
    r.all(
        Query::select()
            .columns(COLUMNS)
            .from("task_channel_bindings")
            .and_where(Expr::col("active").eq(1i64))
            .and_where(Expr::col("terminal_delivered").eq(0i64))
            .order_by("updated_at", Order::Asc)
            .limit(limit),
        from_row,
    )
}

/// Lists all `live_turn` bindings that still reference an `active_turn_id` in durable storage
/// (used at startup to close and clear orphaned live turns left behind by an unclean crash).
pub fn list_orphaned_live_turns(r: &mut impl Read) -> Result<Vec<TaskChannelBinding>> {
    r.all(
        Query::select()
            .columns(COLUMNS)
            .from("task_channel_bindings")
            .and_where(Expr::col("reporting_mode").eq(TaskReportingMode::LiveTurn.as_str()))
            .and_where(Expr::col("active_turn_id").is_not_null()),
        from_row,
    )
}

/// Marks a task-channel binding inactive once the task completes, is cancelled, or its upstream
/// thread root has been withdrawn.
pub fn deactivate(w: &mut W<'_>, ws: &str, task_id: &str, updated_at: i64) -> Result<bool> {
    let changed = w.exec(
        Query::update()
            .table("task_channel_bindings")
            .value("active", 0i64)
            .value("active_turn_id", Option::<String>::None)
            .value("updated_at", updated_at)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("task_id").eq(task_id))
            .and_where(Expr::col("active").eq(1i64)),
    )?;
    Ok(changed > 0)
}
