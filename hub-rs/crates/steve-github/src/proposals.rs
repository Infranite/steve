//! Optional GitHub Issue mirror for the Proposal Pool (ST-270).
//!
//! Disabled by default so Steve never silently posts internal proposal text to external GitHub
//! repositories without explicit workspace opt-in (`proposals.github_issue_sync_enabled = "true"`).
//! Core Steve proposals never depend on GitHub.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use steve_modules::proposals::ProposalExternalSync;
use steve_store::{Store, WorkspaceSettings, proposals as proposal_repo};
use steve_types::{
    ProposalExternalProvider, ProposalExternalRemoteState, ProposalExternalSyncStatus, ProposalView,
};

use crate::accept::Slot;

/// Workspace setting key controlling automatic GitHub issue creation/closing for proposals.
/// Defaults to `false` (off) unless explicitly set to `"true"`.
pub const GITHUB_ISSUE_SYNC_OPT_IN_KEY: &str = "proposals.github_issue_sync_enabled";

pub struct GithubProposalSync(pub Slot);

pub fn register(r: &mut steve_modules::Registry, slot: Slot) {
    r.proposal_sync(Arc::new(GithubProposalSync(slot)));
}

fn is_opted_in(r: &mut impl steve_store::Read, ws: &str) -> steve_store::Result<bool> {
    Ok(WorkspaceSettings(r)
        .get(ws, GITHUB_ISSUE_SYNC_OPT_IN_KEY)?
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true")))
}

/// Validates an external link identifier of the form `<owner>/<name>#<positive_u64>` against the
/// currently bound repository's `full_name` before issuing a GitHub API request.
fn parse_repo_issue_number(external_id: &str, expected_repo_full_name: &str) -> Option<u64> {
    let (prefix, num_str) = external_id.rsplit_once('#')?;
    if prefix != expected_repo_full_name
        || num_str.is_empty()
        || !num_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    num_str.parse::<u64>().ok().filter(|&n| n > 0)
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
        let store_r = store.clone();
        let pid = project_id.as_str().to_owned();
        let proposal_id = proposal.id.as_str().to_owned();
        let ws_owned = ws.to_owned();

        let (opted_in, existing, repo) = tokio::task::spawn_blocking(move || {
            store_r.read(|r| {
                let links = proposal_repo::list_external_links(r, &ws_owned, &proposal_id)?;
                let existing = links
                    .into_iter()
                    .find(|l| l.provider == ProposalExternalProvider::GithubIssue);
                let opted_in = is_opted_in(r, &ws_owned)?;
                let repo = if opted_in && existing.is_none() {
                    steve_store::github::repo_of_project(r, &ws_owned, &pid)?
                } else {
                    None
                };
                Ok::<_, steve_store::StoreError>((opted_in, existing, repo))
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

        if let Some(link) = existing {
            return Ok(Some((link.external_id, link.external_url)));
        }
        if !opted_in {
            return Ok(None);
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
            .filter(|&n| n > 0)
            .ok_or_else(|| "GitHub issue response missing positive number".to_owned())?;
        let url = resp["html_url"].as_str().unwrap_or("").to_owned();
        let ext_id = format!("{}#{number}", repo.full_name);
        let now = gh.now();
        let store_w = store.clone();
        let ws_w = ws.to_owned();
        let pid_w = proposal.id.as_str().to_owned();
        let ext_clone = ext_id.clone();
        let url_clone = url.clone();
        tokio::task::spawn_blocking(move || {
            store_w.write(|w| {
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
        })
        .await
        .map_err(|e| e.to_string())?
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
        let store_r = store.clone();
        let ws_owned = ws.to_owned();
        let proposal_id = proposal.id.as_str().to_owned();
        let project_id = proposal.project_id.as_ref().map(|p| p.as_str().to_owned());
        let (opted_in, links, repo) = tokio::task::spawn_blocking(move || {
            store_r.read(|r| {
                let opted_in = is_opted_in(r, &ws_owned)?;
                if !opted_in {
                    return Ok::<_, steve_store::StoreError>((false, Vec::new(), None));
                }
                let links = proposal_repo::list_external_links(r, &ws_owned, &proposal_id)?;
                let repo = match project_id.as_deref() {
                    Some(pid) => steve_store::github::repo_of_project(r, &ws_owned, pid)?,
                    None => None,
                };
                Ok((true, links, repo))
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

        if !opted_in {
            return Ok(());
        }
        let Some(link) = links
            .into_iter()
            .find(|l| l.provider == ProposalExternalProvider::GithubIssue)
        else {
            return Ok(());
        };
        let Some(repo) = repo.filter(|r| r.enabled) else {
            return Ok(());
        };
        let Some(issue_num) = parse_repo_issue_number(&link.external_id, &repo.full_name) else {
            tracing::warn!(
                proposal = %proposal.id,
                external_id = %link.external_id,
                repo = %repo.full_name,
                "skipping GitHub issue close: external_id does not match bound repository or positive numeric issue"
            );
            return Ok(());
        };
        let Ok(conn) = gh.conn_for_write(ws, &repo.connection_id) else {
            return Ok(());
        };
        let path = format!("/repos/{}/{}/issues/{issue_num}", repo.owner, repo.name);
        conn.patch(&path, &json!({ "state": "closed" }))
            .await
            .map_err(|e| e.to_string())?;
        let now = gh.now();
        let store_w = store.clone();
        let ws_w = ws.to_owned();
        let pid_w = proposal.id.as_str().to_owned();
        tokio::task::spawn_blocking(move || {
            store_w.write(|w| {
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
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_repo_issue_number;

    #[test]
    fn issue_ref_validation_requires_matching_repo_and_positive_digits() {
        assert_eq!(parse_repo_issue_number("acme/app#42", "acme/app"), Some(42));
        assert_eq!(parse_repo_issue_number("other/app#42", "acme/app"), None);
        assert_eq!(parse_repo_issue_number("acme/app#0", "acme/app"), None);
        assert_eq!(parse_repo_issue_number("acme/app#-1", "acme/app"), None);
        assert_eq!(
            parse_repo_issue_number("acme/app#42/comments", "acme/app"),
            None
        );
        assert_eq!(parse_repo_issue_number("acme/app#abc", "acme/app"), None);
        assert_eq!(parse_repo_issue_number("acme/app#", "acme/app"), None);
        assert_eq!(parse_repo_issue_number("42", "acme/app"), None);
        assert_eq!(
            parse_repo_issue_number("acme/app#42?state=closed", "acme/app"),
            None
        );
    }
}
