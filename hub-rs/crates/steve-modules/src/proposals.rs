//! Optional external tracker sync seam for the Proposal Pool (ST-270).
//!
//! Core Proposal Pool workflows work standalone inside Steve with zero external dependencies.
//! Optional plugins (such as GitHub Issue or Feishu Task sync) register an adapter here.

use async_trait::async_trait;
use steve_store::Store;
use steve_types::{ProposalExternalProvider, ProposalView};

/// Adapter bridging started/closed Steve proposals to an optional external system.
#[async_trait]
pub trait ProposalExternalSync: Send + Sync {
    fn provider(&self) -> ProposalExternalProvider;

    /// Mirror a started (or manually synced) proposal externally if this workspace/project is
    /// configured for this plugin. Returns `Ok(Some((external_id, external_url)))` when synced,
    /// or `Ok(None)` when the plugin is inactive or unconfigured for this target.
    async fn sync_started(
        &self,
        store: &Store,
        ws: &str,
        proposal: &ProposalView,
        item_id: Option<&str>,
    ) -> Result<Option<(String, String)>, String>;

    /// Mirror proposal closure (`done` = completed item, `false` = dismissed) if an external link
    /// already exists.
    async fn sync_closed(
        &self,
        store: &Store,
        ws: &str,
        proposal: &ProposalView,
        done: bool,
    ) -> Result<(), String>;
}
