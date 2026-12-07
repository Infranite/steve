//! What the flow module needs from steve-core, as a small trait the integrator implements:
//! [`Core`] = `createItem`, `itemAction(pause|resume)`, `digestText` and `supplement` (the
//! `item.link` action). Async
//! so the integrator can wrap the synchronous orchestrator in `spawn_blocking`; never called while a
//! store transaction is open. Time and the model gateway come from B1 (`Modules::clock`,
//! `Modules::gateway`).

use async_trait::async_trait;

/// An item a schedule creates (steve-core `CreateItem`).
#[derive(Debug, Clone, PartialEq)]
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
    pub tag_ids: Vec<String>,
    /// `["定时", ItemSourceKind::Sched]`.
    pub source: (String, steve_types::ItemSourceKind),
    /// `mode: "propose"`: start with a 方案 decision instead of a session.
    pub propose: bool,
    /// Structured prompt for a `mode: "propose"` decision card (replaces generic fallback question).
    pub proposal_prompt: Option<steve_types::DecisionPrompt>,
    /// Human-facing card draft for `mode: "propose"` (never carries model-only untrusted fences).
    pub proposal_draft: Option<String>,
    /// Set the new item's `accept_mode` to `auto` (mode `item_auto`).
    pub accept_auto: bool,
    /// The flow run that asked for it (for logs; the `from` link is written by this module).
    pub run_id: String,
    /// Optional parent item id when creating child batch items under a daily parent.
    pub parent_item_id: Option<String>,
    /// Container-only parent item (active container, no Bot session launched).
    pub container_only: bool,
}

impl Default for ItemRequest {
    fn default() -> Self {
        Self {
            requester: None,
            ws: String::new(),
            title: String::new(),
            goal: String::new(),
            bot: None,
            node_tag: None,
            project: None,
            tag_ids: Vec::new(),
            source: (String::new(), steve_types::ItemSourceKind::Sched),
            propose: false,
            proposal_prompt: None,
            proposal_draft: None,
            accept_auto: false,
            run_id: String::new(),
            parent_item_id: None,
            container_only: false,
        }
    }
}

/// Typed failure returned by [`Core::supplement`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SupplementError {
    /// The target item is already in [`steve_types::ItemPhase::Closed`]. Callers must apply their
    /// domain policy for closed items (ignore, propose, or open a new cycle explicitly) rather
    /// than reporting an automation crash.
    #[error("{0}")]
    ItemClosed(String),
    /// Any other failure (missing item, store error, unwired runtime, etc.).
    #[error("{0}")]
    Other(String),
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
    /// The `/汇报` text (`digestText`).
    async fn digest_text(&self, ws: &str) -> Result<String, String>;
    /// Reopen a closed container-only parent item so a new child batch can attach safely.
    async fn reopen_parent(&self, _ws: &str, _item_id: &str) -> Result<(), String> {
        Ok(())
    }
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
    ) -> Result<(), SupplementError> {
        let _ = (ws, item_id, text, mode);
        Err(SupplementError::Other("补充事项还没有接上".into()))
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
