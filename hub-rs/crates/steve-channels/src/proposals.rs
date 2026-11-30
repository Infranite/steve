//! Optional Feishu Task / channel sync adapter for the Proposal Pool (ST-270).
//!
//! No-ops cleanly when no Feishu proposal tracker integration is configured, keeping Steve core
//! independent of channel plugins.

use std::sync::Arc;

use async_trait::async_trait;
use steve_modules::proposals::ProposalExternalSync;
use steve_store::{Store, proposals as proposal_repo};
use steve_types::{
    ProposalExternalProvider, ProposalExternalRemoteState, ProposalExternalSyncStatus, ProposalView,
};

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
        let ws_owned = ws.to_owned();
        let pid = proposal.id.as_str().to_owned();
        let existing = store
            .read(move |r| proposal_repo::list_external_links(r, &ws_owned, &pid))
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
        let ws_owned = ws.to_owned();
        let pid = proposal.id.as_str().to_owned();
        let existing = store
            .read(move |r| proposal_repo::list_external_links(r, &ws_owned, &pid))
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|l| l.provider == ProposalExternalProvider::FeishuTask);
        let Some(link) = existing else {
            return Ok(());
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let ws_w = ws.to_owned();
        let pid_w = proposal.id.as_str().to_owned();
        store
            .write(move |w| {
                proposal_repo::upsert_external_link(
                    w,
                    &ws_w,
                    &pid_w,
                    ProposalExternalProvider::FeishuTask,
                    &link.external_id,
                    &link.external_url,
                    ProposalExternalRemoteState::Closed,
                    ProposalExternalSyncStatus::Synced,
                    "",
                    now,
                )
            })
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}
