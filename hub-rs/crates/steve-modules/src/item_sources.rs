//! Source-owned intake settings and proposal quick-action capability contract (#1191).
//!
//! Each domain plugin (`steve-channels`, `steve-mail`, `steve-github`, ...) owns its own settings
//! schema and composes any card options directly from its capabilities; `steve-core` calls this trait
//! without importing channel, mail, or GitHub storage tables or hardcoding per-source policies.

use steve_types::{SourceDecisionOption, SourceRef};

use crate::ApiResult;

/// Source-resolved intake policy for a specific [`SourceRef`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceIntakeState {
    /// Suppress inferred item creation (and proposals) completely.
    RecordOnly,
    /// Require explicit owner approval via an `item_proposal` decision card (default).
    Propose,
    /// Create inferred items immediately under the authorizing owner's delegation.
    Direct { authorized_by: String },
}

/// Result of executing a plugin-declared quick action on an `item_proposal` decision card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceOptionResult {
    /// Whether persistent source configuration changed.
    pub changed: bool,
    /// Optional `SourceRef::scope_key()` whose other open proposals should be superseded atomically.
    pub supersede_scope: Option<String>,
}

/// Plugin capability interface registered with `steve_modules::Registry` for each source domain.
pub trait ItemSourceProvider: Send + Sync {
    /// Stable provider identifier; registering the same id twice panics at startup.
    fn id(&self) -> &'static str;

    /// Returns `true` when this provider owns `source`.
    fn supports(&self, source: &SourceRef) -> bool;

    /// Resolves the current source intake state inside the intake write transaction.
    fn intake_mode(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
    ) -> ApiResult<SourceIntakeState>;

    /// Returns zero or more plugin-composed quick actions currently valid for `source`.
    fn proposal_options(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        source: &SourceRef,
    ) -> ApiResult<Vec<SourceDecisionOption>>;

    /// Applies one of this provider's declared quick actions atomically inside the intake transaction.
    fn apply_option(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        actor: &str,
        source: &SourceRef,
        option_id: &str,
        now: i64,
    ) -> ApiResult<SourceOptionResult>;

    /// Optional post-materialization domain hook invoked inside the intake write transaction right
    /// after the new work item and its pending links are written.
    fn on_item_materialized(
        &self,
        _w: &mut steve_store::W<'_>,
        _ws: &str,
        _source: &SourceRef,
        _links: &[steve_store::PendingLinkSpec],
        _item_id: &str,
    ) -> ApiResult<()> {
        Ok(())
    }
}
