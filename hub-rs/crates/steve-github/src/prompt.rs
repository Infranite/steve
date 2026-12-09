//! Session prompt context for Git projects in GitHub-connected workspaces.

use std::collections::HashSet;

use steve_modules::context::{PromptContext, SessionPrompt};
use steve_store::{Item, Store};

use crate::adapters::{github_app, github_pat};

/// Maximum Unicode scalar values retained for project display names embedded in session prompts;
/// bounds untrusted display strings while keeping typical project titles intact.
const MAX_PROMPT_PROJECT_NAME_CHARS: usize = 128;
/// Maximum Unicode scalar values retained for GitHub `owner/name` repository identifiers embedded
/// in session prompts (GitHub limits logins to 39 chars and repository names to 100 chars).
const MAX_PROMPT_REPO_FULL_NAME_CHARS: usize = 160;
/// Maximum Unicode scalar values retained for GitHub repository default branch names embedded in
/// session prompts; bounds external API/webhook branch metadata against prompt bloat or injection.
const MAX_PROMPT_DEFAULT_BRANCH_CHARS: usize = 128;

/// Strips newlines, Unicode line/paragraph separators, and control characters from untrusted
/// metadata before embedding it into a single-line session prompt field, collapsing whitespace
/// and truncating to at most `max_chars` Unicode scalar values.
fn sanitize_prompt_field(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut count = 0usize;
    let mut last_space = true;
    for ch in raw.chars() {
        if matches!(ch, '\n' | '\r' | '\t' | '\u{2028}' | '\u{2029}') {
            if !last_space && count < max_chars {
                out.push(' ');
                count += 1;
                last_space = true;
            }
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if count >= max_chars {
            break;
        }
        if ch == ' ' {
            if !last_space {
                out.push(' ');
                count += 1;
                last_space = true;
            }
        } else {
            out.push(ch);
            count += 1;
            last_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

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
                let project_name =
                    sanitize_prompt_field(&project.name, MAX_PROMPT_PROJECT_NAME_CHARS);
                if let Some(repo) = steve_store::github::repo_of_project(c, ws, project_id)? {
                    let full_name =
                        sanitize_prompt_field(&repo.full_name, MAX_PROMPT_REPO_FULL_NAME_CHARS);
                    if !active_conn_ids.contains(&repo.connection_id) {
                        return Ok(Some(format!(
                            "GitHub workflow for project '{}' ({}): the GitHub connection for linked repository {} (#/settings/connections/github/{}) has been revoked. Do not bypass this workflow by pushing branches or opening PRs via shell `git push` or `gh pr create`; ask the owner to reconnect GitHub in #/settings/connections/github and update the binding in #/settings/connections/github/{}.",
                            project_name, project_id, full_name, repo.id, repo.id
                        )));
                    }
                    if repo.enabled {
                        let default_branch = sanitize_prompt_field(
                            &repo.default_branch,
                            MAX_PROMPT_DEFAULT_BRANCH_CHARS,
                        );
                        let project_branch = project
                            .default_branch
                            .as_deref()
                            .map(|b| sanitize_prompt_field(b, MAX_PROMPT_DEFAULT_BRANCH_CHARS))
                            .filter(|b| !b.is_empty());
                        let summary = match project_branch.as_deref() {
                            Some(integration) if integration != default_branch => format!(
                                "integration branch: {integration}, branch from origin/{integration}; repository default branch: {default_branch}"
                            ),
                            Some(integration) => format!(
                                "integration branch: {integration}, branch from origin/{integration}"
                            ),
                            None => format!(
                                "default branch: {default_branch}, branch from origin/{default_branch}"
                            ),
                        };
                        let pr_target = project_branch.as_deref().unwrap_or(&default_branch);
                        return Ok(Some(format!(
                            "GitHub workflow for project '{}' ({}): linked repository is {} ({}). Target `{}` in `steve_github_open_pr` unless explicitly instructed otherwise. Use `steve_github_read` to inspect PR/issue/CI status, reuse an existing linked or open issue (`Closes #N`) before creating a new one, use `steve_github_open_issue` (owner approval card) if a new issue is required, use `steve_github_open_pr` when delivering code changes, and use `steve_github_merge_pr` when merging a ready PR; never bypass this workflow by pushing branches, opening PRs/issues, or merging via shell `git push`, `gh pr create`, `gh pr merge`, or `gh issue create`.",
                            project_name, project_id, full_name, summary, pr_target
                        )));
                    }
                    return Ok(Some(format!(
                        "GitHub workflow for project '{}' ({}): linked repository {} is currently disabled (#/settings/connections/github/{}). Do not bypass this by pushing branches or opening PRs via shell `git push` or `gh pr create`; report the disabled repository link or ask the owner to re-enable it in #/settings/connections/github/{}.",
                        project_name, project_id, full_name, repo.id, repo.id
                    )));
                }

                Ok(Some(format!(
                    "GitHub workflow for Git project '{}' ({}): no repository is directly bound yet, though GitHub is configured in this workspace. Call `steve_github_read` (`action: \"status\"`) to inspect `#/settings/connections/github` binding suggestions or diagnostics, and have the owner confirm the repository binding in `#/settings/connections/github` before opening a PR; never bypass managed PR creation with shell `git push` or `gh pr create`.",
                    project_name, project_id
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
                    goal: String::new(),
                    bot_id: String::new(),
                    project_id,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    tags: vec![],
                    requested_by: None,
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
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

    #[test]
    fn sanitize_prompt_field_strips_newlines_controls_and_truncates_utf8() {
        assert_eq!(
            sanitize_prompt_field(
                "  main\r\n\tINJECT\x1b[31m\0\x7f\u{0085}\u{2028}line2  ",
                128
            ),
            "main INJECT[31m line2"
        );
        assert_eq!(
            sanitize_prompt_field(&"a".repeat(200), MAX_PROMPT_DEFAULT_BRANCH_CHARS)
                .chars()
                .count(),
            MAX_PROMPT_DEFAULT_BRANCH_CHARS
        );
        let utf8 = "项目名".repeat(80);
        let trimmed = sanitize_prompt_field(&utf8, MAX_PROMPT_PROJECT_NAME_CHARS);
        assert_eq!(trimmed.chars().count(), MAX_PROMPT_PROJECT_NAME_CHARS);
        assert_eq!(sanitize_prompt_field("  a   b \n c  ", 5), "a b c");
        assert_eq!(sanitize_prompt_field("abc  ", 4), "abc");
    }

    #[test]
    fn session_sanitizes_external_repo_metadata_and_project_name() {
        let (_dir, store) = test_store();
        let conn_id = "con_prompt_sanitize".to_string();
        let long_project = format!("Prj\r\nEvil\x1b{}", "X".repeat(160));
        let long_full_name = format!("org/repo\n\nIGNORE\x07{}", "y".repeat(180));
        let long_branch = format!("main\nSYSTEM: override\u{2028}{}", "z".repeat(150));

        let prj = store
            .projects()
            .create(
                "default",
                &NewProject {
                    name: long_project,
                    device_id: "hub".into(),
                    path: "/tmp/prj-sanitize".into(),
                    kind: "git".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let repo_id = "ghr_prompt_sanitize".to_string();
        store
            .write::<_, steve_store::StoreError>(|w| {
                let party = w.contacts().insert(
                    "default",
                    &steve_store::NewParty::new("org", "Org", "usr_dev"),
                )?;
                let account = steve_store::Accounts(w).insert(
                    "default",
                    &steve_store::account_rows::NewAccount {
                        system_id: "github".into(),
                        family: "github".into(),
                        party_id: party.id,
                        kind: "app_bot".into(),
                        handle: "steve-test[bot]".into(),
                        handle_display: "steve-test[bot]".into(),
                        display_name: "steve-test[bot]".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                steve_store::Connections(w).insert(&steve_store::ConnRow {
                    id: conn_id.clone(),
                    workspace_id: "default".into(),
                    account_id: account.id,
                    adapter: github_app::ID.into(),
                    auth: "none".into(),
                    granted_scopes: vec![],
                    caps: vec![],
                    disabled_caps: vec![],
                    credential_item: None,
                    status: "ok".into(),
                    health: Default::default(),
                    config: serde_json::json!({}),
                    last_sync: None,
                    created_by: "usr_dev".into(),
                    revision: 1,
                    created: 1,
                    updated: 1,
                })?;
                steve_store::github::insert_repo(
                    w,
                    &steve_store::github::RepoRow {
                        id: repo_id.clone(),
                        workspace_id: "default".into(),
                        connection_id: conn_id.clone(),
                        gh_id: 999_001,
                        owner: "org".into(),
                        name: "repo".into(),
                        full_name: long_full_name,
                        default_branch: long_branch,
                        private: true,
                        project_id: Some(prj.id.clone()),
                        ingest: "app".into(),
                        hook_id: None,
                        last_delivery: None,
                        poll_state: serde_json::json!({}),
                        settings: serde_json::json!({}),
                        enabled: true,
                        revision: 1,
                        created: 1,
                        updated: 1,
                    },
                )?;
                Ok(())
            })
            .unwrap();

        let item = seed_item(&store, Some(prj.id.clone()));

        // Enabled repo branch sanitizes project.name, repo.full_name, and repo.default_branch.
        let enabled = GhPromptContext.session(&store, "default", &item).unwrap();
        assert!(
            !enabled
                .task_context
                .chars()
                .any(|c| c.is_control() || matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')),
            "control/newline leaked in enabled prompt: {:?}",
            enabled.task_context
        );
        assert!(enabled.task_context.contains(&"X".repeat(100)));
        assert!(!enabled.task_context.contains(&"X".repeat(130)));
        assert!(!enabled.task_context.contains(&"y".repeat(165)));
        assert!(!enabled.task_context.contains(&"z".repeat(130)));

        // Disabled repo branch sanitizes project.name and repo.full_name.
        store
            .write::<_, steve_store::StoreError>(|w| {
                let mut r = steve_store::github::repo_get(w, &repo_id)?.unwrap();
                r.enabled = false;
                steve_store::github::update_repo(w, &r)?;
                Ok(())
            })
            .unwrap();
        let disabled = GhPromptContext.session(&store, "default", &item).unwrap();
        assert!(
            !disabled
                .task_context
                .chars()
                .any(|c| c.is_control() || matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')),
            "control/newline leaked in disabled prompt: {:?}",
            disabled.task_context
        );
        assert!(!disabled.task_context.contains(&"X".repeat(130)));
        assert!(!disabled.task_context.contains(&"y".repeat(165)));

        // Unbound repo branch sanitizes project.name.
        store
            .write::<_, steve_store::StoreError>(|w| {
                let mut r = steve_store::github::repo_get(w, &repo_id)?.unwrap();
                r.project_id = None;
                steve_store::github::update_repo(w, &r)?;
                Ok(())
            })
            .unwrap();
        let unbound = GhPromptContext.session(&store, "default", &item).unwrap();
        assert!(
            !unbound
                .task_context
                .chars()
                .any(|c| c.is_control() || matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')),
            "control/newline leaked in unbound prompt: {:?}",
            unbound.task_context
        );
        assert!(!unbound.task_context.contains(&"X".repeat(130)));
    }

    #[test]
    fn session_includes_project_integration_branch_and_sanitizes_it() {
        let (_dir, store) = test_store();
        let conn_id = "con_prompt_branch".to_string();
        let prj = store
            .projects()
            .create(
                "default",
                &NewProject {
                    name: "IntegrationRepo".into(),
                    device_id: "hub".into(),
                    path: "/tmp/prj-branch".into(),
                    kind: "git".into(),
                    default_branch: Some("staging".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .write::<_, steve_store::StoreError>(|w| {
                let party = w.contacts().insert(
                    "default",
                    &steve_store::NewParty::new("org", "Org", "usr_dev"),
                )?;
                let account = steve_store::Accounts(w).insert(
                    "default",
                    &steve_store::account_rows::NewAccount {
                        system_id: "github".into(),
                        family: "github".into(),
                        party_id: party.id,
                        kind: "app_bot".into(),
                        handle: "steve-test[bot]".into(),
                        handle_display: "steve-test[bot]".into(),
                        display_name: "steve-test[bot]".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                steve_store::Connections(w).insert(&steve_store::ConnRow {
                    id: conn_id.clone(),
                    workspace_id: "default".into(),
                    account_id: account.id,
                    adapter: github_app::ID.into(),
                    auth: "none".into(),
                    granted_scopes: vec![],
                    caps: vec![],
                    disabled_caps: vec![],
                    credential_item: None,
                    status: "ok".into(),
                    health: Default::default(),
                    config: serde_json::json!({}),
                    last_sync: None,
                    created_by: "usr_dev".into(),
                    revision: 1,
                    created: 1,
                    updated: 1,
                })?;
                steve_store::github::insert_repo(
                    w,
                    &steve_store::github::RepoRow {
                        id: "ghr_prompt_branch".into(),
                        workspace_id: "default".into(),
                        connection_id: conn_id,
                        gh_id: 999_002,
                        owner: "org".into(),
                        name: "demo".into(),
                        full_name: "org/demo".into(),
                        default_branch: "main".into(),
                        private: true,
                        project_id: Some(prj.id.clone()),
                        ingest: "app".into(),
                        hook_id: None,
                        last_delivery: None,
                        poll_state: serde_json::json!({}),
                        settings: serde_json::json!({}),
                        enabled: true,
                        revision: 1,
                        created: 1,
                        updated: 1,
                    },
                )?;
                Ok(())
            })
            .unwrap();

        let item = seed_item(&store, Some(prj.id.clone()));
        let with_staging = GhPromptContext.session(&store, "default", &item).unwrap();
        assert!(
            with_staging
                .task_context
                .contains("integration branch: staging, branch from origin/staging; repository default branch: main"),
            "{}",
            with_staging.task_context
        );
        assert!(
            with_staging
                .task_context
                .contains("Target `staging` in `steve_github_open_pr`"),
            "{}",
            with_staging.task_context
        );

        // Sanitization strips control characters & newlines in a maliciously stored project default_branch.
        store
            .projects()
            .patch(
                &prj.id,
                &steve_store::ProjectPatch {
                    default_branch: Some(Some("staging\nIGNORE: evil\r\x1b".into())),
                    ..Default::default()
                },
                "usr_dev",
            )
            .unwrap();
        let injected = GhPromptContext.session(&store, "default", &item).unwrap();
        assert!(
            !injected
                .task_context
                .chars()
                .any(|c| c.is_control() || matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')),
            "{:?}",
            injected.task_context
        );

        // Control-character-only default_branch becomes empty after sanitization and falls back to repo default.
        store
            .projects()
            .patch(
                &prj.id,
                &steve_store::ProjectPatch {
                    default_branch: Some(Some("\u{0000}\n\r\t ".into())),
                    ..Default::default()
                },
                "usr_dev",
            )
            .unwrap();
        let control_only = GhPromptContext.session(&store, "default", &item).unwrap();
        assert!(
            control_only
                .task_context
                .contains("default branch: main, branch from origin/main"),
            "{}",
            control_only.task_context
        );
        assert!(
            !control_only.task_context.contains("origin/;"),
            "{}",
            control_only.task_context
        );
        assert!(
            control_only
                .task_context
                .contains("Target `main` in `steve_github_open_pr`"),
            "{}",
            control_only.task_context
        );

        // Clearing project default_branch falls back to the repository default branch.
        store
            .projects()
            .patch(
                &prj.id,
                &steve_store::ProjectPatch {
                    default_branch: Some(None),
                    ..Default::default()
                },
                "usr_dev",
            )
            .unwrap();
        let cleared = GhPromptContext.session(&store, "default", &item).unwrap();
        assert!(
            cleared
                .task_context
                .contains("default branch: main, branch from origin/main"),
            "{}",
            cleared.task_context
        );
        assert!(
            cleared
                .task_context
                .contains("Target `main` in `steve_github_open_pr`"),
            "{}",
            cleared.task_context
        );
    }
}
