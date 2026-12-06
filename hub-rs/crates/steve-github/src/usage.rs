//! What disconnecting a GitHub connection removes (`ConnectionUsage::on_disconnect`):
//! closes open consecutive-infra-failure alerts on its linked repositories and unlinks
//! those repositories (including their PRs, checks, and issues, while keeping item links
//! and artifacts) before the connection row is deleted.

use steve_modules::accounts::connections::{ConnectionUsage, Usage, UsageRef};
use steve_modules::vault::VaultResult;
use steve_store::{Store, W};

pub struct GitHubUsage;

impl ConnectionUsage for GitHubUsage {
    fn usage(&self, store: &Store, ws: &str, connection_id: &str) -> VaultResult<Usage> {
        let repos = store.read(|c| steve_store::github::repos_of_connection(c, connection_id))?;
        let sources = repos
            .into_iter()
            .filter(|r| r.workspace_id == ws)
            .map(|r| UsageRef {
                id: r.id,
                name: r.full_name,
            })
            .collect();
        Ok(Usage {
            sources,
            ..Usage::default()
        })
    }

    fn on_disconnect(&self, tx: &mut W<'_>, _ws: &str, connection_id: &str) -> VaultResult<()> {
        let now = chrono::Utc::now().timestamp_millis();
        // `gh_repos.connection_id` references `connections(id)` without `ON DELETE CASCADE`,
        // so every attached repo must be unlinked before deleting the connection row.
        for repo in steve_store::github::repos_of_connection(tx, connection_id)? {
            crate::ci_triage::close_repo_infra_streak_notices(
                tx,
                &repo.workspace_id,
                &repo.id,
                "connection_disconnected",
                now,
            )?;
            steve_store::github::delete_repo(tx, &repo.id)?;
        }
        Ok(())
    }
}
