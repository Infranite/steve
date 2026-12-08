//! Deterministic GitHub attention candidate producers (`#1207`):
//! - `review_requested`: opens when review is requested; closes on submitted review, removal, merge, or close.
//! - `pr_assigned`: opens for assigned workspace members; closes on unassign, merge, or close.
//! - `issue_assigned`: opens for assigned workspace members; closes on unassign or close.
//! - `ci_failed_on_my_pr`: wakes watching Steve goals (`GoalWatchEvent::SourceChanged`); emits an
//!   owner to-do only when the PR is NOT linked to a Steve goal or work item; closes on pass/close/merge.

use std::collections::BTreeSet;

use serde_json::Value;
use steve_modules::ApiError;
use steve_store::github::{IssueRow, PrRow, RepoRow};
use steve_store::{Members, W};
use steve_types::{AttentionCandidate, CandidateKind, SourceRef, UpstreamState};

use crate::ci_triage::{
    issue_assignees_from_poll_state, pr_assignees_from_poll_state,
    pr_requested_reviewers_from_poll_state, update_issue_assignees_in_poll_state,
    update_pr_assignees_in_poll_state, update_pr_requested_reviewers_in_poll_state,
};
use crate::item_source::{
    CANDIDATE_CI_FAILED_ON_MY_PR, CANDIDATE_ISSUE_ASSIGNED, CANDIDATE_PR_ASSIGNED,
    CANDIDATE_REVIEW_REQUESTED,
};

fn gh_source(repo: &RepoRow, event_type: &str) -> SourceRef {
    SourceRef::GithubRepo {
        connection_id: repo.connection_id.clone(),
        repo_id: repo.id.clone(),
        repo_full_name: repo.full_name.clone(),
        event_type: event_type.to_owned(),
    }
}

fn active_member_ids_for_login(
    tx: &mut W<'_>,
    ws: &str,
    login: &str,
) -> Result<Vec<String>, ApiError> {
    let trimmed = login.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let candidates = steve_store::accounts::user_ids_for_github_handle(tx, ws, trimmed)?;
    let mut out = Vec::new();
    for uid in candidates {
        if Members::new(tx).role(ws, &uid)?.is_some() {
            out.push(uid);
        }
    }
    Ok(out)
}

fn login_set(logins: &[String]) -> BTreeSet<String> {
    logins
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn pr_link_label(repo: &RepoRow, number: i64) -> String {
    format!("{}#{number}", repo.full_name)
}

fn opt_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[allow(clippy::too_many_arguments)]
fn push_for_login(
    tx: &mut W<'_>,
    repo: &RepoRow,
    login: &str,
    candidate_type: &str,
    dedupe_key: &str,
    title: &str,
    requester: Option<&str>,
    url: &str,
    link_label: &str,
    upstream: UpstreamState,
    closed_label: Option<&str>,
    out: &mut Vec<AttentionCandidate>,
) -> Result<(), ApiError> {
    let users = active_member_ids_for_login(tx, &repo.workspace_id, login)?;
    if users.is_empty() {
        return Ok(());
    }
    let source = gh_source(repo, candidate_type);
    let link = opt_url(url);
    for owner_user_id in users {
        out.push(AttentionCandidate {
            source: source.clone(),
            dedupe_key: dedupe_key.to_owned(),
            candidate_type: candidate_type.to_owned(),
            kind: CandidateKind::OwnerTodo,
            title: title.to_owned(),
            owner_user_id,
            requester: requester
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            due: None,
            upstream,
            link: link.clone(),
            link_label: Some(link_label.to_owned()),
            closed_label: closed_label.map(str::to_owned),
            inferred_kind: None,
        });
    }
    Ok(())
}

/// Emits `review_requested`, `pr_assigned`, and close/merge `ci_failed_on_my_pr` attention
/// candidates while keeping `pr_assignees` and `pr_requested_reviewers` synchronized in `poll_state`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sync_pr_attention(
    tx: &mut W<'_>,
    repo: &RepoRow,
    pr: &PrRow,
    pr_json: &Value,
    action: &str,
    requested: &[String],
    removed_reviewer: Option<&str>,
    sender_login: Option<&str>,
    poll_state: &mut Value,
    out: &mut Vec<AttentionCandidate>,
) -> Result<bool, ApiError> {
    let is_open = pr.state == "open";
    let link_label = pr_link_label(repo, pr.number);
    let prev_assignees = pr_assignees_from_poll_state(poll_state, &pr.id);
    let prev_reviewers = pr_requested_reviewers_from_poll_state(poll_state, &pr.id);
    let mut dirty = false;

    let assignees_opt: Option<Vec<String>> = pr_json["assignees"].as_array().map(|arr| {
        arr.iter()
            .filter_map(|u| u["login"].as_str().map(String::from))
            .collect()
    });
    let reviewers_opt: Option<Vec<String>> = pr_json["requested_reviewers"].as_array().map(|arr| {
        arr.iter()
            .filter_map(|u| u["login"].as_str().map(String::from))
            .collect()
    });

    let requester = sender_login
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!pr.author_login.trim().is_empty()).then_some(pr.author_login.as_str()));

    if is_open {
        // 1. `pr_assigned`
        if let Some(cur) = assignees_opt.as_deref() {
            dirty |= update_pr_assignees_in_poll_state(poll_state, &pr.id, true, cur);
            let cur_set = login_set(cur);
            let title = format!("PR #{}: {}", pr.number, pr.title);
            for login in cur {
                let dk = format!(
                    "pr:{}:assigned:{}",
                    pr.id,
                    login.trim().to_ascii_lowercase()
                );
                push_for_login(
                    tx,
                    repo,
                    login,
                    CANDIDATE_PR_ASSIGNED,
                    &dk,
                    &title,
                    requester,
                    &pr.url,
                    &link_label,
                    UpstreamState::Open,
                    Some("GitHub"),
                    out,
                )?;
            }
            for old in &prev_assignees {
                let old_low = old.trim().to_ascii_lowercase();
                if !cur_set.contains(&old_low) {
                    let dk = format!("pr:{}:assigned:{old_low}", pr.id);
                    push_for_login(
                        tx,
                        repo,
                        old,
                        CANDIDATE_PR_ASSIGNED,
                        &dk,
                        &title,
                        requester,
                        &pr.url,
                        &link_label,
                        UpstreamState::Cancelled,
                        Some("GitHub"),
                        out,
                    )?;
                }
            }
        }

        // 2. `review_requested`
        let review_title = format!("Review PR #{}: {}", pr.number, pr.title);
        let mut next_reviewers = reviewers_opt
            .clone()
            .unwrap_or_else(|| prev_reviewers.clone());
        if action == "review_requested" {
            for login in requested {
                let low = login.trim().to_ascii_lowercase();
                if !low.is_empty()
                    && !next_reviewers
                        .iter()
                        .any(|r| r.trim().eq_ignore_ascii_case(&low))
                {
                    next_reviewers.push(login.trim().to_owned());
                }
            }
        }
        if action == "review_request_removed"
            && let Some(rem) = removed_reviewer.map(str::trim).filter(|s| !s.is_empty())
        {
            next_reviewers.retain(|r| !r.trim().eq_ignore_ascii_case(rem));
        }
        if reviewers_opt.is_some()
            || (action == "review_requested" && !requested.is_empty())
            || (action == "review_request_removed" && removed_reviewer.is_some())
        {
            dirty |= update_pr_requested_reviewers_in_poll_state(
                poll_state,
                &pr.id,
                true,
                &next_reviewers,
            );
            let next_set = login_set(&next_reviewers);
            for login in &next_reviewers {
                let dk = format!("pr:{}:review:{}", pr.id, login.trim().to_ascii_lowercase());
                push_for_login(
                    tx,
                    repo,
                    login,
                    CANDIDATE_REVIEW_REQUESTED,
                    &dk,
                    &review_title,
                    requester,
                    &pr.url,
                    &link_label,
                    UpstreamState::Open,
                    Some("GitHub"),
                    out,
                )?;
            }
            let mut removed: BTreeSet<String> = prev_reviewers
                .iter()
                .map(|r| r.trim().to_ascii_lowercase())
                .filter(|r| !r.is_empty() && !next_set.contains(r))
                .collect();
            if action == "review_request_removed"
                && let Some(rem) = removed_reviewer.map(str::trim).filter(|s| !s.is_empty())
            {
                removed.insert(rem.to_ascii_lowercase());
            }
            for rem in removed {
                let dk = format!("pr:{}:review:{rem}", pr.id);
                push_for_login(
                    tx,
                    repo,
                    &rem,
                    CANDIDATE_REVIEW_REQUESTED,
                    &dk,
                    &review_title,
                    requester,
                    &pr.url,
                    &link_label,
                    UpstreamState::Cancelled,
                    Some("GitHub"),
                    out,
                )?;
            }
        }
    } else {
        // Closed or merged: close/cancel all tracked review requests, assignments, and CI failure to-dos.
        let (upstream, closed_label) = if pr.state == "merged" {
            (UpstreamState::Done, "merged on GitHub")
        } else {
            (UpstreamState::Cancelled, "GitHub")
        };
        dirty |= update_pr_assignees_in_poll_state(poll_state, &pr.id, false, &[]);
        dirty |= update_pr_requested_reviewers_in_poll_state(poll_state, &pr.id, false, &[]);

        let mut all_reviewers = login_set(&prev_reviewers);
        if let Some(cur) = reviewers_opt.as_deref() {
            all_reviewers.extend(login_set(cur));
        }
        let review_title = format!("Review PR #{}: {}", pr.number, pr.title);
        for login in all_reviewers {
            let dk = format!("pr:{}:review:{login}", pr.id);
            push_for_login(
                tx,
                repo,
                &login,
                CANDIDATE_REVIEW_REQUESTED,
                &dk,
                &review_title,
                requester,
                &pr.url,
                &link_label,
                upstream,
                Some(closed_label),
                out,
            )?;
        }

        let mut all_assignees = login_set(&prev_assignees);
        if let Some(cur) = assignees_opt.as_deref() {
            all_assignees.extend(login_set(cur));
        }
        let assign_title = format!("PR #{}: {}", pr.number, pr.title);
        for login in all_assignees {
            let dk = format!("pr:{}:assigned:{login}", pr.id);
            push_for_login(
                tx,
                repo,
                &login,
                CANDIDATE_PR_ASSIGNED,
                &dk,
                &assign_title,
                requester,
                &pr.url,
                &link_label,
                upstream,
                Some(closed_label),
                out,
            )?;
        }

        if !pr.author_login.trim().is_empty() {
            let ci_title = format!("CI failed on PR #{}: {}", pr.number, pr.title);
            let dk = format!("pr:{}:ci_failed", pr.id);
            push_for_login(
                tx,
                repo,
                &pr.author_login,
                CANDIDATE_CI_FAILED_ON_MY_PR,
                &dk,
                &ci_title,
                None,
                &pr.url,
                &link_label,
                upstream,
                Some(closed_label),
                out,
            )?;
        }

        let ci_src = gh_source(repo, CANDIDATE_CI_FAILED_ON_MY_PR);
        let _ = steve_store::goals::maybe_emit_source_watch(
            tx,
            &repo.workspace_id,
            &ci_src,
            CANDIDATE_CI_FAILED_ON_MY_PR,
            upstream,
        )?;
    }

    Ok(dirty)
}

/// Closes a reviewer's `review_requested` to-do when they submit a review on `pr`.
pub(crate) fn on_review_submitted(
    tx: &mut W<'_>,
    repo: &RepoRow,
    pr: &PrRow,
    reviewer_login: &str,
    out: &mut Vec<AttentionCandidate>,
) -> Result<(), ApiError> {
    let low = reviewer_login.trim().to_ascii_lowercase();
    if low.is_empty() {
        return Ok(());
    }
    let mut repos = steve_store::github::Repositories::new(tx);
    if let Some(mut st) = repos.poll_state(&repo.id)? {
        let mut cur = pr_requested_reviewers_from_poll_state(&st, &pr.id);
        let before = cur.len();
        cur.retain(|r| !r.trim().eq_ignore_ascii_case(&low));
        if cur.len() != before
            && update_pr_requested_reviewers_in_poll_state(
                &mut st,
                &pr.id,
                pr.state == "open",
                &cur,
            )
        {
            repos.set_poll_state(&repo.id, &st)?;
        }
    }
    let link_label = pr_link_label(repo, pr.number);
    let title = format!("Review PR #{}: {}", pr.number, pr.title);
    let dk = format!("pr:{}:review:{low}", pr.id);
    push_for_login(
        tx,
        repo,
        &low,
        CANDIDATE_REVIEW_REQUESTED,
        &dk,
        &title,
        (!pr.author_login.trim().is_empty()).then_some(pr.author_login.as_str()),
        &pr.url,
        &link_label,
        UpstreamState::Done,
        Some("GitHub"),
        out,
    )
}

/// Emits `issue_assigned` candidates on issue open/assign/unassign/close.
pub(crate) fn sync_issue_attention(
    tx: &mut W<'_>,
    repo: &RepoRow,
    issue: &IssueRow,
    issue_json: &Value,
    sender_login: Option<&str>,
    out: &mut Vec<AttentionCandidate>,
) -> Result<(), ApiError> {
    let assignees_opt: Option<Vec<String>> = issue_json["assignees"].as_array().map(|arr| {
        arr.iter()
            .filter_map(|u| u["login"].as_str().map(String::from))
            .collect()
    });
    let is_open = issue.state == "open";
    if assignees_opt.is_none() && is_open {
        return Ok(());
    }

    let mut st = steve_store::github::Repositories::new(tx)
        .poll_state(&repo.id)?
        .unwrap_or_else(|| serde_json::json!({}));
    let prev = issue_assignees_from_poll_state(&st, &issue.id);
    let link_label = pr_link_label(repo, issue.number);
    let title = format!("Issue #{}: {}", issue.number, issue.title);
    let requester = sender_login
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| (!issue.author_login.trim().is_empty()).then_some(issue.author_login.as_str()));

    let dirty = if is_open {
        let cur = assignees_opt.as_deref().unwrap_or(&[]);
        let cur_set = login_set(cur);
        for login in cur {
            let dk = format!(
                "issue:{}:assigned:{}",
                issue.id,
                login.trim().to_ascii_lowercase()
            );
            push_for_login(
                tx,
                repo,
                login,
                CANDIDATE_ISSUE_ASSIGNED,
                &dk,
                &title,
                requester,
                &issue.url,
                &link_label,
                UpstreamState::Open,
                Some("GitHub"),
                out,
            )?;
        }
        for old in &prev {
            let low = old.trim().to_ascii_lowercase();
            if !cur_set.contains(&low) {
                let dk = format!("issue:{}:assigned:{low}", issue.id);
                push_for_login(
                    tx,
                    repo,
                    old,
                    CANDIDATE_ISSUE_ASSIGNED,
                    &dk,
                    &title,
                    requester,
                    &issue.url,
                    &link_label,
                    UpstreamState::Cancelled,
                    Some("GitHub"),
                    out,
                )?;
            }
        }
        update_issue_assignees_in_poll_state(&mut st, &issue.id, true, cur)
    } else {
        let mut all = login_set(&prev);
        if let Some(cur) = assignees_opt.as_deref() {
            all.extend(login_set(cur));
        }
        for login in all {
            let dk = format!("issue:{}:assigned:{login}", issue.id);
            push_for_login(
                tx,
                repo,
                &login,
                CANDIDATE_ISSUE_ASSIGNED,
                &dk,
                &title,
                requester,
                &issue.url,
                &link_label,
                UpstreamState::Done,
                Some("GitHub"),
                out,
            )?;
        }
        update_issue_assignees_in_poll_state(&mut st, &issue.id, false, &[])
    };

    if dirty {
        steve_store::github::Repositories::new(tx).set_poll_state(&repo.id, &st)?;
    }
    Ok(())
}

/// Handles `ci_failed_on_my_pr` on checks passed.
pub(crate) fn on_pr_checks_passed(
    tx: &mut W<'_>,
    repo: &RepoRow,
    pr: &PrRow,
    out: &mut Vec<AttentionCandidate>,
) -> Result<(), ApiError> {
    let src = gh_source(repo, CANDIDATE_CI_FAILED_ON_MY_PR);
    let _ = steve_store::goals::maybe_emit_source_watch(
        tx,
        &repo.workspace_id,
        &src,
        CANDIDATE_CI_FAILED_ON_MY_PR,
        UpstreamState::Done,
    )?;
    if pr.author_login.trim().is_empty() {
        return Ok(());
    }
    let link_label = pr_link_label(repo, pr.number);
    let title = format!("CI failed on PR #{}: {}", pr.number, pr.title);
    let dk = format!("pr:{}:ci_failed", pr.id);
    push_for_login(
        tx,
        repo,
        &pr.author_login,
        CANDIDATE_CI_FAILED_ON_MY_PR,
        &dk,
        &title,
        None,
        &pr.url,
        &link_label,
        UpstreamState::Done,
        Some("GitHub"),
        out,
    )
}

/// Handles `ci_failed_on_my_pr` on live head check failure.
/// If a Steve goal watches this source OR the PR is linked to a Steve work item, emits only the
/// goal watch wake and skips creating an owner to-do.
pub(crate) fn on_pr_checks_failed(
    tx: &mut W<'_>,
    repo: &RepoRow,
    pr: &PrRow,
    linked_item_id: Option<&str>,
    out: &mut Vec<AttentionCandidate>,
) -> Result<(), ApiError> {
    let src = gh_source(repo, CANDIDATE_CI_FAILED_ON_MY_PR);
    let watched_by_goal = steve_store::goals::maybe_emit_source_watch(
        tx,
        &repo.workspace_id,
        &src,
        CANDIDATE_CI_FAILED_ON_MY_PR,
        UpstreamState::Open,
    )?;
    if watched_by_goal || pr.item_id.is_some() || linked_item_id.is_some() {
        return Ok(());
    }
    if pr.author_login.trim().is_empty() {
        return Ok(());
    }
    let link_label = pr_link_label(repo, pr.number);
    let title = format!("CI failed on PR #{}: {}", pr.number, pr.title);
    let dk = format!("pr:{}:ci_failed", pr.id);
    push_for_login(
        tx,
        repo,
        &pr.author_login,
        CANDIDATE_CI_FAILED_ON_MY_PR,
        &dk,
        &title,
        None,
        &pr.url,
        &link_label,
        UpstreamState::Open,
        Some("GitHub"),
        out,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use steve_modules::attention::submit_owner_todo_in_tx;
    use steve_modules::testkit::{ME, TestEnv, WS};
    use steve_store::digest::{TodoFields, TodoInput, Todos};
    use steve_store::github::{IssueRow, PrRow, RepoRow};
    use steve_types::{AttentionSubmitOutcome, StepWait, TodoOrigin};

    fn seed_repo_and_handle(env: &TestEnv, login: &str) -> RepoRow {
        let store = env.store();
        steve_store::testkit::flow::seed_workspace(store).expect("seed ws");
        let conn_id =
            steve_store::testkit::flow::event_connection(store, WS, "github_pat", Some(ME), ME)
                .expect("seed conn");
        let now = 1_760_000_000_000_i64;
        let repo = RepoRow {
            id: "ghr_1".into(),
            workspace_id: WS.into(),
            connection_id: conn_id,
            gh_id: 42_001,
            owner: "acme".into(),
            name: "widget".into(),
            full_name: "acme/widget".into(),
            default_branch: "main".into(),
            private: false,
            project_id: None,
            ingest: "pat".into(),
            hook_id: None,
            last_delivery: None,
            poll_state: json!({}),
            settings: json!({}),
            enabled: true,
            revision: 1,
            created: now,
            updated: now,
        };
        store
            .write::<_, steve_store::StoreError>(|w| {
                steve_store::github::insert_repo(w, &repo)?;
                let party_id = match steve_store::Contacts::new(w).user_party(WS, ME)? {
                    Some(existing) => existing,
                    None => {
                        let mut np = steve_store::NewParty::new("person", "Owner", ME);
                        np.user_id = Some(ME.into());
                        w.contacts().insert(WS, &np)?.id
                    }
                };
                steve_store::Accounts(w).insert(
                    WS,
                    &steve_store::account_rows::NewAccount {
                        system_id: "github".into(),
                        family: "github_user".into(),
                        party_id,
                        kind: "personal".into(),
                        handle: login.into(),
                        handle_display: login.into(),
                        display_name: "Owner".into(),
                        verified: true,
                        confidence: 1.0,
                        source: "connect".into(),
                        source_label: String::new(),
                    },
                )?;
                Ok(())
            })
            .expect("seed repo and github handle");
        repo
    }

    fn sample_pr(repo: &RepoRow, number: i64, state: &str, author: &str) -> PrRow {
        PrRow {
            id: format!("ghp_{number}"),
            workspace_id: repo.workspace_id.clone(),
            repo_id: repo.id.clone(),
            number,
            gh_id: 10_000 + number,
            title: format!("Change #{number}"),
            url: format!("https://github.com/acme/widget/pull/{number}"),
            state: state.into(),
            draft: false,
            head_ref: format!("feat/{number}"),
            head_sha: "abc123def".into(),
            base_ref: "main".into(),
            author_login: author.into(),
            author_account_id: None,
            opened_by: "other".into(),
            body_excerpt: String::new(),
            checks_state: "none".into(),
            review_state: "none".into(),
            mergeable: None,
            item_id: None,
            link_source: None,
            created: 1_760_000_000_000,
            updated: 1_760_000_001_000,
            merged_at: (state == "merged").then_some(1_760_000_002_000),
            closed_at: (state != "open").then_some(1_760_000_002_000),
        }
    }

    #[test]
    fn github_review_requested_and_pr_assigned_sync_and_close_upstream() {
        let env = TestEnv::new(|reg| {
            reg.item_source(Box::new(crate::item_source::GithubItemSourceProvider));
        });
        let repo = seed_repo_and_handle(&env, "alex_owner");
        let now = 1_760_000_010_000_i64;
        let pr = sample_pr(&repo, 42, "open", "teammate");
        let mut poll = json!({});

        // 1. Review requested + assigned opens two separate owner to-dos.
        let mut cands = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| {
                let dirty = sync_pr_attention(
                    w,
                    &repo,
                    &pr,
                    &json!({
                        "assignees": [{"login": "alex_owner"}],
                        "requested_reviewers": [{"login": "alex_owner"}],
                    }),
                    "review_requested",
                    &["alex_owner".into()],
                    None,
                    Some("teammate"),
                    &mut poll,
                    &mut cands,
                )?;
                assert!(dirty);
                steve_store::github::Repositories::new(w).set_poll_state(&repo.id, &poll)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(cands.len(), 2);

        let mut ids = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| {
                for c in &cands {
                    match submit_owner_todo_in_tx(w, &env.modules.registry, WS, c, now)? {
                        AttentionSubmitOutcome::Created { todo_id } => ids.push(todo_id),
                        other => panic!("expected Created, got {other:?}"),
                    }
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(ids.len(), 2);

        // 2. Submitting review closes only the `review_requested` to-do with writer `source:<conn>`.
        let mut rev_cands = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| {
                on_review_submitted(w, &repo, &pr, "alex_owner", &mut rev_cands)
            })
            .unwrap();
        assert_eq!(rev_cands.len(), 1);
        env.store()
            .write::<_, ApiError>(|w| {
                let res =
                    submit_owner_todo_in_tx(w, &env.modules.registry, WS, &rev_cands[0], now + 10)?;
                assert!(
                    matches!(res, AttentionSubmitOutcome::Closed { state, .. } if state == "done")
                );
                Ok(())
            })
            .unwrap();

        let rev_todo = env
            .store()
            .read(|r| {
                Todos(r).find_by_source_dedupe(
                    WS,
                    ME,
                    &repo.connection_id,
                    "pr:ghp_42:review:alex_owner",
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(rev_todo.state, "done");
        assert_eq!(rev_todo.writer, format!("source:{}", repo.connection_id));
        assert_eq!(rev_todo.source_closed_label.as_deref(), Some("GitHub"));

        // 3. Merging PR closes the `pr_assigned` to-do with `merged on GitHub`.
        let merged_pr = sample_pr(&repo, 42, "merged", "teammate");
        let mut merge_cands = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| {
                let mut st = steve_store::github::Repositories::new(w)
                    .poll_state(&repo.id)?
                    .unwrap();
                sync_pr_attention(
                    w,
                    &repo,
                    &merged_pr,
                    &json!({"assignees": [{"login": "alex_owner"}]}),
                    "closed",
                    &[],
                    None,
                    Some("teammate"),
                    &mut st,
                    &mut merge_cands,
                )?;
                Ok(())
            })
            .unwrap();
        env.store()
            .write::<_, ApiError>(|w| {
                for c in &merge_cands {
                    let _ = submit_owner_todo_in_tx(w, &env.modules.registry, WS, c, now + 20)?;
                }
                Ok(())
            })
            .unwrap();
        let assign_todo = env
            .store()
            .read(|r| {
                Todos(r).find_by_source_dedupe(
                    WS,
                    ME,
                    &repo.connection_id,
                    "pr:ghp_42:assigned:alex_owner",
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(assign_todo.state, "done");
        assert_eq!(
            assign_todo.source_closed_label.as_deref(),
            Some("merged on GitHub")
        );
    }

    #[test]
    fn github_issue_assigned_and_ci_failed_respect_goal_and_item_links() {
        let env = TestEnv::new(|reg| {
            reg.item_source(Box::new(crate::item_source::GithubItemSourceProvider));
        });
        let repo = seed_repo_and_handle(&env, "alex_owner");
        let now = 1_760_000_020_000_i64;

        // Issue assigned -> open -> close done.
        let open_issue = IssueRow {
            id: "ghi_7".into(),
            workspace_id: WS.into(),
            repo_id: repo.id.clone(),
            number: 7,
            title: "Fix startup panic".into(),
            url: "https://github.com/acme/widget/issues/7".into(),
            state: "open".into(),
            labels: vec![],
            author_login: "reporter".into(),
            author_account_id: None,
            item_id: None,
            created: now,
            updated: now,
        };
        let mut issue_cands = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| {
                sync_issue_attention(
                    w,
                    &repo,
                    &open_issue,
                    &json!({"assignees": [{"login": "alex_owner"}]}),
                    Some("reporter"),
                    &mut issue_cands,
                )
            })
            .unwrap();
        assert_eq!(issue_cands.len(), 1);
        assert_eq!(issue_cands[0].candidate_type, CANDIDATE_ISSUE_ASSIGNED);
        env.store()
            .write::<_, ApiError>(|w| {
                let res =
                    submit_owner_todo_in_tx(w, &env.modules.registry, WS, &issue_cands[0], now)?;
                assert!(matches!(res, AttentionSubmitOutcome::Created { .. }));
                Ok(())
            })
            .unwrap();
        let mut closed_issue = open_issue;
        closed_issue.state = "closed".into();
        let mut close_cands = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| {
                sync_issue_attention(w, &repo, &closed_issue, &json!({}), None, &mut close_cands)
            })
            .unwrap();
        env.store()
            .write::<_, ApiError>(|w| {
                let res = submit_owner_todo_in_tx(
                    w,
                    &env.modules.registry,
                    WS,
                    &close_cands[0],
                    now + 5,
                )?;
                assert!(
                    matches!(res, AttentionSubmitOutcome::Closed { state, .. } if state == "done")
                );
                Ok(())
            })
            .unwrap();

        // Unlinked PR CI fail -> creates owner to-do -> pass closes it.
        let unlinked_pr = sample_pr(&repo, 10, "open", "alex_owner");
        let mut ci_fail = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| {
                on_pr_checks_failed(w, &repo, &unlinked_pr, None, &mut ci_fail)
            })
            .unwrap();
        assert_eq!(ci_fail.len(), 1);
        env.store()
            .write::<_, ApiError>(|w| {
                let res = submit_owner_todo_in_tx(w, &env.modules.registry, WS, &ci_fail[0], now)?;
                assert!(matches!(res, AttentionSubmitOutcome::Created { .. }));
                Ok(())
            })
            .unwrap();
        let mut ci_pass = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| on_pr_checks_passed(w, &repo, &unlinked_pr, &mut ci_pass))
            .unwrap();
        env.store()
            .write::<_, ApiError>(|w| {
                let res =
                    submit_owner_todo_in_tx(w, &env.modules.registry, WS, &ci_pass[0], now + 10)?;
                assert!(
                    matches!(res, AttentionSubmitOutcome::Closed { state, .. } if state == "done")
                );
                Ok(())
            })
            .unwrap();

        // Linked PR (work item) -> zero owner to-do.
        let mut linked_pr = sample_pr(&repo, 11, "open", "alex_owner");
        linked_pr.item_id = Some("ST-1".into());
        let mut linked_out = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| {
                on_pr_checks_failed(w, &repo, &linked_pr, Some("ST-1"), &mut linked_out)
            })
            .unwrap();
        assert!(linked_out.is_empty());

        // Watched by a Steve goal via StepWait::Source -> wakes goal, zero owner to-do.
        let ci_src = gh_source(&repo, CANDIDATE_CI_FAILED_ON_MY_PR);
        let wait = StepWait::Source(Box::new(ci_src));
        env.store()
            .write::<_, steve_store::StoreError>(|w| {
                let step = Todos(w).insert(TodoInput {
                    ws: WS,
                    owner: ME,
                    fields: &TodoFields {
                        text: "Wait for CI".into(),
                        kind: "todo".into(),
                        assignee: "steve".into(),
                        ..Default::default()
                    },
                    origin: TodoOrigin::requested_agent(),
                    writer: "steve",
                    packet: None,
                    inferred_kind: None,
                    sync: Default::default(),
                    now,
                })?;
                Todos(w).add_wait(&step, wait.kind(), &wait.ref_str(), now)?;
                Ok(())
            })
            .unwrap();
        let mut watched_out = Vec::new();
        env.store()
            .write::<_, ApiError>(|w| {
                on_pr_checks_failed(w, &repo, &unlinked_pr, None, &mut watched_out)
            })
            .unwrap();
        assert!(
            watched_out.is_empty(),
            "goal-watched PR must wake goal instead of opening owner to-do"
        );
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        struct WatchSpy(std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>);
        impl steve_store::outbox::Consumer for WatchSpy {
            fn id(&self) -> &'static str {
                "test.watch_spy"
            }
            fn topic(&self) -> &'static str {
                steve_store::goals::GOAL_WATCH_TOPIC
            }
            fn since(&self) -> steve_store::outbox::Since {
                steve_store::outbox::Since::Start
            }
            fn apply(
                &self,
                _: &mut W<'_>,
                ev: &steve_store::outbox::Event,
            ) -> std::result::Result<steve_store::outbox::Applied, steve_store::outbox::ConsumeError>
            {
                self.0.lock().unwrap().push(ev.payload.clone());
                Ok(steve_store::outbox::Applied::noted("ok"))
            }
        }
        let disp =
            steve_store::outbox::Dispatcher::new(vec![std::sync::Arc::new(WatchSpy(seen.clone()))]);
        disp.register(env.store()).unwrap();
        disp.pump(env.store(), now + 100).unwrap();
        let payloads = seen.lock().unwrap();
        assert!(
            payloads.iter().any(|p| p["kind"] == "source_changed"),
            "expected goal.watch source_changed event, got {payloads:?}"
        );
    }
}
