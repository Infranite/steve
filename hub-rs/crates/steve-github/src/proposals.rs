//! Optional GitHub Issue mirror for the Proposal Pool (ST-270).
//!
//! Only activates when the proposal's project is bound to an enabled GitHub repository with write
//! capability. Core Steve proposals never depend on GitHub.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use steve_modules::proposals::ProposalExternalSync;
use steve_store::{Store, proposals as proposal_repo};
use steve_types::{
    ProposalExternalProvider, ProposalExternalRemoteState, ProposalExternalSyncStatus, ProposalView,
};

use crate::accept::Slot;

pub struct GithubProposalSync(pub Slot);

pub fn register(r: &mut steve_modules::Registry, slot: Slot) {
    r.proposal_sync(Arc::new(GithubProposalSync(slot)));
}

#[async_trait]
impl ProposalExternalSync for GithubProposalSync {
    fn provider(&self) -> ProposalExternalProvider {
        ProposalExternalProvider::GithubIssue
    }

    async fn sync_started(
        &self,
        store: &Store,
        ws: &str,
        proposal: &ProposalView,
        item_id: Option<&str>,
    ) -> Result<Option<(String, String)>, String> {
        let Some(ref project_id) = proposal.project_id else {
            return Ok(None);
        };
        let pid = project_id.as_str().to_owned();
        let proposal_id = proposal.id.as_str().to_owned();
        let ws_owned = ws.to_owned();

        let (existing, repo) = store
            .read(move |r| {
                let links = proposal_repo::list_external_links(r, &ws_owned, &proposal_id)?;
                let existing = links
                    .into_iter()
                    .find(|l| l.provider == ProposalExternalProvider::GithubIssue);
                let repo = steve_store::github::repo_of_project(r, &ws_owned, &pid)?;
                Ok::<_, steve_store::StoreError>((existing, repo))
            })
            .map_err(|e| e.to_string())?;

        if let Some(link) = existing {
            return Ok(Some((link.external_id, link.external_url)));
        }
        let Some(repo) = repo.filter(|r| r.enabled) else {
            return Ok(None);
        };
        let Some(gh) = self.0.get() else {
            return Ok(None);
        };
        let Ok(conn) = gh.conn_for_write(ws, &repo.connection_id) else {
            return Ok(None);
        };

        let mut body_parts = Vec::new();
        if !proposal.conclusion.trim().is_empty() {
            body_parts.push(proposal.conclusion.trim().to_owned());
        }
        if !proposal.source_quote.trim().is_empty() {
            body_parts.push(format!("> {}", proposal.source_quote.trim()));
        }
        if let Some(iid) = item_id {
            body_parts.push(format!("Steve Item: `{iid}`"));
        }
        let path = format!("/repos/{}/{}/issues", repo.owner, repo.name);
        let resp = conn
            .post(
                &path,
                &json!({
                    "title": proposal.title,
                    "body": body_parts.join("\n\n"),
                }),
            )
            .await
            .map_err(|e| e.to_string())?;

        let number = resp["number"]
            .as_i64()
            .ok_or_else(|| "GitHub issue response missing number".to_owned())?;
        let url = resp["html_url"].as_str().unwrap_or("").to_owned();
        let ext_id = format!("{}#{number}", repo.full_name);
        let now = gh.now();
        let ws_w = ws.to_owned();
        let pid_w = proposal.id.as_str().to_owned();
        let ext_clone = ext_id.clone();
        let url_clone = url.clone();
        store
            .write(move |w| {
                proposal_repo::upsert_external_link(
                    w,
                    &ws_w,
                    &pid_w,
                    ProposalExternalProvider::GithubIssue,
                    &ext_clone,
                    &url_clone,
                    ProposalExternalRemoteState::Open,
                    ProposalExternalSyncStatus::Synced,
                    "",
                    now,
                )
            })
            .map_err(|e| e.to_string())?;

        Ok(Some((ext_id, url)))
    }

    async fn sync_closed(
        &self,
        store: &Store,
        ws: &str,
        proposal: &ProposalView,
        _done: bool,
    ) -> Result<(), String> {
        let Some(gh) = self.0.get() else {
            return Ok(());
        };
        let ws_owned = ws.to_owned();
        let proposal_id = proposal.id.as_str().to_owned();
        let (links, repo) = store
            .read(move |r| {
                let links = proposal_repo::list_external_links(r, &ws_owned, &proposal_id)?;
                let repo = match proposal.project_id.as_ref() {
                    Some(pid) => steve_store::github::repo_of_project(r, &ws_owned, pid.as_str())?,
                    None => None,
                };
                Ok::<_, steve_store::StoreError>((links, repo))
            })
            .map_err(|e| e.to_string())?;

        let Some(link) = links
            .into_iter()
            .find(|l| l.provider == ProposalExternalProvider::GithubIssue)
        else {
            return Ok(());
        };
        let Some(repo) = repo else {
            return Ok(());
        };
        let Some((_, num_str)) = link.external_id.rsplit_once('#') else {
            return Ok(());
        };
        let Ok(conn) = gh.conn_for_write(ws, &repo.connection_id) else {
            return Ok(());
        };
        let path = format!("/repos/{}/{}/issues/{num_str}", repo.owner, repo.name);
        conn.patch(&path, &json!({ "state": "closed" }))
            .await
            .map_err(|e| e.to_string())?;
        let now = gh.now();
        let ws_w = ws.to_owned();
        let pid_w = proposal.id.as_str().to_owned();
        store
            .write(move |w| {
                proposal_repo::upsert_external_link(
                    w,
                    &ws_w,
                    &pid_w,
                    ProposalExternalProvider::GithubIssue,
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
