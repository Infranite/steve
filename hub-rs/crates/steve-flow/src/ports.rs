//! What the flow module needs from steve-core, as a small trait the integrator implements:
//! [`Core`] = `createItem`, `itemAction(pause|resume)`, `post_steve_message`, `digestText` and
//! `supplement` (the `item.link` action). Async
//! so the integrator can wrap the synchronous orchestrator in `spawn_blocking`; never called while a
//! store transaction is open. Time and the model gateway come from B1 (`Modules::clock`,
//! `Modules::gateway`).

use async_trait::async_trait;
use serde_json::Value;

/// An item a schedule creates (steve-core `CreateItem`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ItemRequest {
    /// Explicit requester of a personal schedule; None retains workspace service semantics.
    pub requester: Option<String>,
    pub ws: String,
    pub title: String,
    pub goal: String,
    /// An explicit Bot assignment. None asks the dispatch selector to choose.
    pub bot: Option<String>,
    pub node_tag: Option<String>,
    /// `None` = the bot's default project.
    pub project: Option<String>,
    /// Optional git branch for the item's worktree (reuses an existing PR branch for rework).
    pub branch: Option<String>,
    pub tag_ids: Vec<String>,
    /// `["定时", "sched"]`.
    pub source: (String, String),
    /// `mode: "propose"`: start with a 方案 decision instead of a session.
    pub propose: bool,
    /// Set the new item's `accept_mode` to `auto` (mode `item_auto`).
    pub accept_auto: bool,
    /// The flow run that asked for it (for logs; the `from` link is written by this module).
    pub run_id: String,
}

/// Snapshot of an existing Steve item for flow inspection (review/rework coordination).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ItemSummary {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub phase: String,
    pub outcome: Option<String>,
    pub bot_id: Option<String>,
    pub project_id: Option<String>,
    pub branch: Option<String>,
    pub source_code: String,
    pub latest_session_harness: Option<String>,
    pub delivery_summary: Option<String>,
    pub delivery_result: Option<Value>,
}

/// Request to raise an owner decision card when automated automation must escalate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationDecisionRequest {
    pub ws: String,
    pub subject_type: String,
    pub subject_id: String,
    pub item_id: Option<String>,
    pub question: String,
    pub draft: String,
    pub options: Vec<String>,
}

/// steve-core, as far as schedules need it. Errors are messages for the run's `error` column.
#[async_trait]
pub trait Core: Send + Sync {
    /// `createItem(...)` (+ `accept_mode=auto` when asked); returns the item id (`ST-12`).
    async fn create_item(&self, req: ItemRequest) -> Result<String, String>;
    /// `itemAction(id, "pause", "steve")`.
    async fn pause_item(&self, ws: &str, item_id: &str) -> Result<(), String>;
    /// `itemAction(id, "resume", "steve")`.
    async fn resume_item(&self, ws: &str, item_id: &str) -> Result<(), String>;
    /// Steve posts `text` in the main thread with `meta` (`post_steve_message`).
    async fn post_steve_message(&self, ws: &str, text: &str, meta: Value) -> Result<(), String>;
    /// The `/汇报` text (`digestText`).
    async fn digest_text(&self, ws: &str) -> Result<String, String>;
    /// Whether a schedule's item could run at all: its principal (`requester` while a member,
    /// else the workspace's service principal) with `bot` (its harness installed, ready and
    /// signed in on a Node). Synchronous, in the caller's read or write scope, and
    /// deterministic: it reads the database and what the Nodes last said, nothing else. `Err` is
    /// the reason, saying where it is fixed. The default lets everything run.
    fn can_run(
        &self,
        store: &steve_store::Store,
        ws: &str,
        requester: Option<&str>,
        bot: &str,
    ) -> Result<(), String> {
        let _ = (store, ws, requester, bot);
        Ok(())
    }
    /// `supplement(item, text, mode)` (`mode`: `auto`), for `item.link`. The default refuses, so an
    /// unwired Hub reports the step as failed instead of dropping the supplement silently.
    async fn supplement(
        &self,
        ws: &str,
        item_id: &str,
        text: &str,
        mode: &str,
    ) -> Result<(), String> {
        let _ = (ws, item_id, text, mode);
        Err("补充事项还没有接上".into())
    }
    /// Reads item status, assignment, and latest delivered payload for automation coordination.
    async fn item_info(&self, _ws: &str, _item_id: &str) -> Result<Option<ItemSummary>, String> {
        Ok(None)
    }
    /// Opens an owner decision card when automated workflows hit a manual gate or retry limit.
    async fn open_escalation_decision(
        &self,
        _req: EscalationDecisionRequest,
    ) -> Result<String, String> {
        Err("升级决策卡还没有接上".into())
    }
}

/// Decision of a [`ScheduleGuard`] when a scheduled or manual run is about to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleGate {
    /// Proceed with starting the run.
    Run,
    /// Skip this run and record a `skipped` `flow_runs` row with `label` and `reason`.
    Skip { label: String, reason: &'static str },
}

/// Deterministic pre-start guard for schedules (e.g. the knowledge steward trigger threshold).
/// Runs inside the scheduler's transaction before inserting a `running` row.
pub trait ScheduleGuard: Send + Sync {
    fn check(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        flow_id: &str,
        trigger: crate::policy::TriggerKind,
        now: i64,
    ) -> crate::FlowResult<ScheduleGate>;
}
