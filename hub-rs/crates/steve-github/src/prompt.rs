//! Session prompt context for Git projects in GitHub-connected workspaces.

use std::collections::HashSet;

use steve_modules::context::{PromptContext, SessionPrompt};
use steve_store::{Item, Store};

use crate::adapters::{github_app, github_pat};

/// Injects workspace/project GitHub workflow guidance into item session briefs so agents use
/// `steve_github_read` and `steve_github_open_pr` consistently and never bypass them with shell
/// `git push` / `gh pr create`.
pub struct GhPromptContext;

impl PromptContext for GhPromptContext {
    fn session(&self, store: &Store, ws: &str, item: &Item) -> Option<SessionPrompt> {
        let project_id = item.project_id.as_deref()?;
        let task_context = store
            .read(|c| {
                let Some(project) = steve_store::projects::project(c, ws, project_id)? else {
                    return Ok::<_, steve_store::StoreError>(None);
                };
                if project.archived || project.kind != "git" {
                    return Ok(None);
                }
                let active_conn_ids: HashSet<String> =
                    steve_store::connections::Connections::new(c)
                        .sources_in_workspace_for_adapters(ws, &[github_app::ID, github_pat::ID])?
                        .into_iter()
                        .map(|conn| conn.id)
                        .collect();
                if active_conn_ids.is_empty() {
                    return Ok(None);
                }
                if let Some(repo) = steve_store::github::repo_of_project(c, ws, project_id)? {
                    if !active_conn_ids.contains(&repo.connection_id) {
                        return Ok(Some(format!(
                            "GitHub workflow for project '{}' ({}): the GitHub connection for linked repository {} (#/github/{}) has been revoked. Do not bypass this workflow by pushing branches or opening PRs via shell `git push` or `gh pr create`; ask the owner to reconnect GitHub in #/github and update the binding in #/github/{}.",
                            project.name, project_id, repo.full_name, repo.id, repo.id
                        )));
                    }
                    if repo.enabled {
                        return Ok(Some(format!(
                            "GitHub workflow for project '{}' ({}): linked repository is {} (default branch: {}). Use `steve_github_read` to inspect PR/CI status and `steve_github_open_pr` when delivering code changes; never bypass this workflow by pushing branches or creating PRs/issues via shell `git push`, `gh pr create`, or `gh issue create`.",
                            project.name, project_id, repo.full_name, repo.default_branch
                        )));
                    }
                    return Ok(Some(format!(
                        "GitHub workflow for project '{}' ({}): linked repository {} is currently disabled (#/github/{}). Do not bypass this by pushing branches or opening PRs via shell `git push` or `gh pr create`; report the disabled repository link or ask the owner to re-enable it in #/github/{}.",
                        project.name, project_id, repo.full_name, repo.id, repo.id
                    )));
                }

                Ok(Some(format!(
                    "GitHub workflow for Git project '{}' ({}): no repository is directly bound yet, though GitHub is configured in this workspace. Call `steve_github_read` (`action: \"status\"`) to inspect `#/github` binding suggestions or diagnostics, and have the owner confirm the repository binding in `#/github` before opening a PR; never bypass managed PR creation with shell `git push` or `gh pr create`.",
                    project.name, project_id
                )))
            })
            .map_err(|e| tracing::warn!(item = %item.id, "github prompt context: {e}"))
            .ok()
            .flatten()?;

        Some(SessionPrompt {
            user_context: String::new(),
            task_context,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_store::{NewItem, NewProject};

    fn test_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        (dir, store)
    }

    fn seed_item(store: &Store, project_id: Option<String>) -> Item {
        store
            .items()
            .create(
                "default",
                &NewItem {
                    title: "test item".into(),
                    project_id,
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap()
    }

    #[test]
    fn none_when_no_project_non_git_or_unconnected_git_project() {
        let (_dir, store) = test_store();
        let no_prj = seed_item(&store, None);
        assert!(
            GhPromptContext
                .session(&store, "default", &no_prj)
                .is_none()
        );

        let dir_prj = store
            .projects()
            .create(
                "default",
                &NewProject {
                    name: "docs".into(),
                    device_id: "hub".into(),
                    path: "/tmp/docs".into(),
                    kind: "dir".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let dir_item = seed_item(&store, Some(dir_prj.id));
        assert!(
            GhPromptContext
                .session(&store, "default", &dir_item)
                .is_none()
        );

        let git_prj = store
            .projects()
            .create(
                "default",
                &NewProject {
                    name: "local-only".into(),
                    device_id: "node_1".into(),
                    path: "/tmp/local-only".into(),
                    kind: "git".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let git_item = seed_item(&store, Some(git_prj.id));
        assert!(
            GhPromptContext
                .session(&store, "default", &git_item)
                .is_none()
        );
    }
}
