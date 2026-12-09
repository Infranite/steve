//! Optional Feishu Task / channel sync adapter for the Proposal Pool (ST-270).
//!
//! No-ops cleanly while outbound Feishu proposal-tracker API sync is not configured/implemented,
//! never fabricating `Closed` / `Synced` remote state without a real remote API call.

use std::sync::Arc;

use async_trait::async_trait;
use steve_modules::proposals::ProposalExternalSync;
use steve_store::{Store, proposals as proposal_repo};
use steve_types::{ProposalExternalProvider, ProposalView};

pub struct FeishuProposalSync;

pub fn register(r: &mut steve_modules::Registry) {
    r.proposal_sync(Arc::new(FeishuProposalSync));
}

#[async_trait]
impl ProposalExternalSync for FeishuProposalSync {
    fn provider(&self) -> ProposalExternalProvider {
        ProposalExternalProvider::FeishuTask
    }

    async fn sync_started(
        &self,
        store: &Store,
        ws: &str,
        proposal: &ProposalView,
        _item_id: Option<&str>,
    ) -> Result<Option<(String, String)>, String> {
        let store_r = store.clone();
        let ws_owned = ws.to_owned();
        let pid = proposal.id.as_str().to_owned();
        let existing = tokio::task::spawn_blocking(move || {
            store_r.read(|r| proposal_repo::list_external_links(r, &ws_owned, &pid))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|l| l.provider == ProposalExternalProvider::FeishuTask);
        Ok(existing.map(|l| (l.external_id, l.external_url)))
    }

    async fn sync_closed(
        &self,
        store: &Store,
        ws: &str,
        proposal: &ProposalView,
        _done: bool,
    ) -> Result<(), String> {
        let store_r = store.clone();
        let ws_owned = ws.to_owned();
        let pid = proposal.id.as_str().to_owned();
        let existing = tokio::task::spawn_blocking(move || {
            store_r.read(|r| proposal_repo::list_external_links(r, &ws_owned, &pid))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|l| l.provider == ProposalExternalProvider::FeishuTask);
        if let Some(link) = existing {
            tracing::debug!(
                proposal = %proposal.id,
                external_id = %link.external_id,
                "skipping Feishu external close sync: remote close API not implemented; preserving existing sync state"
            );
        }
        Ok(())
    }
}
