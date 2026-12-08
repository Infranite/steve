//! The item panel “PR 与检查” (embedding point `item.sidebar`): one panel per PR
//! linked to the item, open ones first. Actions: `rerun_failed` (only while a failed check comes
//! from GitHub Actions; your click, so it runs directly) and `open` (a link).

use std::collections::BTreeSet;

use async_trait::async_trait;
use serde_json::json;
use steve_modules::panels::{
    ActionOutcome, ItemPanel, Panel, PanelAction, PanelHead, PanelRow, RowState,
};
use steve_modules::{ApiError, ApiResult, Caller, Modules};

use crate::accept::{PR_MERGE, Slot};
use crate::repos::check_state;
use crate::sync::latest_checks;
use steve_store::github::CheckRow;
use steve_store::github::PrRow;
use steve_store::github::RepoRow;

/// Provider id and panel id prefix.
pub const PLUGIN: &str = "github";
/// The zh-CN title (`github.panel.title`).
pub const TITLE: &str = "PR 与检查";
pub const RERUN: &str = "rerun_failed";
pub const OPEN: &str = "open";

/// `github.pr:<ghp>`.
pub fn panel_id(pr: &str) -> String {
    format!("{PLUGIN}.pr:{pr}")
}

/// “2 分钟前”.
pub fn ago(now: i64, at: i64) -> String {
    let mins = (now - at).max(0) / 60_000;
    match mins {
        0 => steve_i18n::t!("github.panel.ago_now"),
        m if m < 60 => steve_i18n::t!("github.panel.ago_minutes", n = m),
        m if m < 24 * 60 => steve_i18n::t!("github.panel.ago_hours", n = m / 60),
        m => steve_i18n::t!("github.panel.ago_days", n = m / (24 * 60)),
    }
}

fn row_state(k: &CheckRow) -> RowState {
    match check_state(k) {
        "ok" => RowState::Ok,
        "fail" => RowState::Fail,
        "skipped" => RowState::Skipped,
        _ => RowState::Pending,
    }
}

/// Workflow runs with a failed job: what `rerun_failed` reruns.
pub fn failed_runs(checks: &[&CheckRow]) -> BTreeSet<i64> {
    checks
        .iter()
        .filter(|k| check_state(k) == "fail")
        .filter_map(|k| k.run_id)
        .collect()
}

fn badges(pr: &PrRow) -> Vec<String> {
    let mut b = Vec::new();
    if pr.draft && pr.state == "open" {
        b.push(steve_i18n::t!("github.panel.badge_draft"));
    }
    match pr.state.as_str() {
        "merged" => b.push(steve_i18n::t!("github.panel.badge_merged")),
        "closed" => b.push(steve_i18n::t!("github.panel.badge_closed")),
        _ => {}
    }
    if pr.state == "open" && pr.mergeable.as_deref() == Some("dirty") {
        b.push(steve_i18n::t!("github.panel.badge_conflict"));
    }
    if pr.review_state == "changes_requested" {
        b.push(steve_i18n::t!("github.panel.badge_changes_requested"));
    }
    b
}

/// Check and pull-request status.
fn foot(c: &mut impl steve_store::Read, pr: &PrRow, checks: &[&CheckRow]) -> ApiResult<String> {
    let n = |s: &str| checks.iter().filter(|k| check_state(k) == s).count();
    let (fail, pending) = (n("fail"), n("pending"));
    let passing = checks
        .iter()
        .filter(|k| {
            k.status == "completed"
                && crate::sync::CheckConclusion::parse(k.conclusion.as_deref())
                    .is_some_and(crate::sync::CheckConclusion::is_passing)
        })
        .count();
    let all_passing = !checks.is_empty() && passing == checks.len();
    let mut parts = Vec::new();
    if checks.is_empty() || (fail == 0 && pending == 0 && !all_passing) {
        parts.push(steve_i18n::t!("github.panel.checks_none"));
    } else if fail > 0 {
        parts.push(steve_i18n::t!("github.panel.checks_failed", n = fail));
    } else if pending > 0 {
        parts.push(steve_i18n::t!("github.panel.checks_pending", n = pending));
    } else {
        parts.push(steve_i18n::t!("github.panel.checks_passed", n = passing));
    }
    let green = all_passing && fail == 0 && pending == 0;
    match pr.state.as_str() {
        "merged" => parts.push(steve_i18n::t!("github.panel.badge_merged")),
        "closed" => parts.push(steve_i18n::t!("github.panel.badge_closed")),
        _ if green
            && steve_store::decision_repo::open_for(c, &pr.workspace_id, PR_MERGE, &pr.id)?
                .is_some() =>
        {
            parts.push(steve_i18n::t!("github.panel.wait_merge"))
        }
        _ => {}
    }
    if let Some(st) =
        steve_store::change_requests::ChangeRequests(c).get(&pr.workspace_id, &pr.id)?
    {
        use steve_types::ChangeRequestStage as Stage;
        let max = steve_flow::change_request::MAX_REWORK_ROUNDS;
        let label = match st.stage {
            Stage::WaitingCi => Some(steve_i18n::t!("github.panel.stage_waiting_ci")),
            Stage::Reviewing => Some(steve_i18n::t!("github.panel.stage_reviewing")),
            Stage::UpdatingBranch => Some(steve_i18n::t!("github.panel.stage_updating_branch")),
            Stage::Reworking => Some(steve_i18n::t!(
                "github.panel.stage_reworking",
                round = st.rework_rounds,
                max = max
            )),
            Stage::Escalated => Some(steve_i18n::t!("github.panel.stage_escalated")),
            Stage::Commented => Some(steve_i18n::t!("github.panel.stage_commented")),
            Stage::Merged | Stage::Closed => None,
        };
        if let Some(l) = label {
            parts.push(l);
        }
    }
    Ok(parts.join(" · "))
}

/// The panel of one PR.
pub fn pr_panel(
    c: &mut impl steve_store::Read,
    repo: &RepoRow,
    pr: &PrRow,
    now: i64,
) -> ApiResult<Panel> {
    let rows = steve_store::github::checks_for_sha(c, &repo.id, &pr.head_sha)?;
    let checks = latest_checks(&rows);
    let mut updated = pr.updated;
    let rows_out = checks
        .iter()
        .map(|k| {
            updated = updated.max(k.updated);
            let sub = match k.status.as_str() {
                "completed" => k.completed.map(|t| ago(now, t)),
                "queued" => Some(steve_i18n::t!("github.panel.check_queued")),
                _ => Some(steve_i18n::t!("github.panel.check_running")),
            };
            PanelRow {
                state: row_state(k),
                text: k.name.clone(),
                sub,
                href: Some(k.url.clone()).filter(|u| !u.is_empty()),
            }
        })
        .collect();
    let mut actions = Vec::new();
    if pr.state == "open" && !failed_runs(&checks).is_empty() {
        actions.push(PanelAction {
            id: RERUN.into(),
            label: steve_i18n::t!("github.panel.rerun"),
            href: None,
        });
    }
    actions.push(PanelAction {
        id: OPEN.into(),
        label: steve_i18n::t!("github.panel.open"),
        href: Some(pr.url.clone()),
    });
    Ok(Panel {
        id: panel_id(&pr.id),
        plugin: PLUGIN.into(),
        title: steve_i18n::t!("github.panel.title"),
        head: Some(PanelHead {
            text: format!("#{} {}", pr.number, pr.title),
            href: Some(pr.url.clone()),
            badges: badges(pr),
        }),
        rows: rows_out,
        foot: Some(foot(c, pr, &checks)?),
        actions,
        updated,
    })
}

/// The panels of an item: its PRs, open first, then the newest.
pub fn item_panels(
    c: &mut impl steve_store::Read,
    ws: &str,
    item: &str,
    now: i64,
) -> ApiResult<Vec<Panel>> {
    let prs = crate::link::prs_for_item(c, ws, item)?;
    let mut out = Vec::new();
    for pr in prs {
        if let Some(r) = steve_store::github::repo_get(c, &pr.repo_id)? {
            out.push(pr_panel(c, &r, &pr, now)?);
        }
    }
    Ok(out)
}

/// [`ItemPanel`] of this module (registered by [`crate::accept::register`]).
pub(crate) struct GhPanels(pub(crate) Slot);

#[async_trait]
impl ItemPanel for GhPanels {
    fn id(&self) -> &'static str {
        PLUGIN
    }

    fn panels(
        &self,
        store: &steve_store::Store,
        ws: &str,
        _me: &str,
        item_id: &str,
    ) -> ApiResult<Vec<Panel>> {
        let now = self.0.get().map_or_else(steve_store::now, |g| g.now());
        store.read(|r| item_panels(r, ws, item_id, now))
    }

    async fn action(
        &self,
        m: &Modules,
        caller: &Caller,
        item_id: &str,
        panel: &str,
        action: &str,
    ) -> ApiResult<ActionOutcome> {
        let gh = self.0.need()?;
        let pr_id = panel
            .strip_prefix(&format!("{PLUGIN}.pr:"))
            .ok_or_else(|| ApiError::not_found("面板"))?;
        let ws = caller.ws.clone();
        let (pr, r) = m
            .store
            .read(|c| {
                let pr = match steve_store::github::pr_get(c, pr_id)? {
                    Some(p) if crate::link::item_has_pr(c, &ws, item_id, &p)? => Some(p),
                    _ => None,
                };
                let r = match &pr {
                    Some(p) => steve_store::github::repo_get(c, &p.repo_id)?,
                    None => None,
                };
                Ok::<_, ApiError>(pr.zip(r))
            })?
            .ok_or_else(|| ApiError::not_found("面板"))?;
        if action != RERUN {
            return Err(ApiError::not_found("操作"));
        }
        let runs = m.store.read(|c| {
            let rows = steve_store::github::checks_for_sha(c, &r.id, &pr.head_sha)?;
            Ok::<_, ApiError>(failed_runs(&latest_checks(&rows)))
        })?;
        if pr.state != "open" || runs.is_empty() {
            return Err(ApiError::conflict(steve_i18n::t!(
                "github.panel.nothing_to_rerun"
            )));
        }
        let conn = gh
            .conn_for_write(&ws, &r.connection_id)
            .map_err(|e| match e {
                steve_modules::vault::VaultError::Api(a) => a,
                e => ApiError::rule(e.to_string()),
            })?;
        let mut done = 0;
        for run in &runs {
            let path = format!(
                "/repos/{}/actions/runs/{run}/rerun-failed-jobs",
                r.full_name
            );
            match conn.post(&path, &json!({})).await {
                Ok(_) => done += 1,
                Err(e) => {
                    tracing::warn!(repo = %r.full_name, run, error = %e, "github rerun failed");
                    if done == 0 {
                        return Err(ApiError::rule(steve_i18n::t!(
                            "github.panel.rerun_failed",
                            error = e
                        )));
                    }
                }
            }
        }
        m.store.write(|tx| {
            tx.audit(
                &ws,
                &caller.me,
                "github.rerun",
                &pr.id,
                &json!({"repo": r.full_name, "number": pr.number, "runs": runs}),
            )
            .map_err(ApiError::from)
        })?;
        Ok(ActionOutcome {
            message: Some(steve_i18n::t!("github.panel.rerun_done", n = done)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ago_reads_like_the_prototype() {
        let now = 10 * 86_400_000;
        assert_eq!(ago(now, now - 30_000), "刚刚");
        assert_eq!(ago(now, now - 2 * 60_000), "2 分钟前");
        assert_eq!(ago(now, now - 3 * 3_600_000), "3 小时前");
        assert_eq!(ago(now, now - 2 * 86_400_000), "2 天前");
    }

    #[tokio::test]
    async fn ago_in_english() {
        let now = 10 * 86_400_000;
        let en = steve_i18n::scope(steve_i18n::EN, async {
            (ago(now, now - 30_000), ago(now, now - 3 * 3_600_000))
        })
        .await;
        assert_eq!(en, ("just now".to_string(), "3 h ago".to_string()));
    }

    #[test]
    fn cancelled_checks_are_neither_failed_nor_passed_in_panel() {
        let mk = |name: &str, conclusion: &str, run_id: Option<i64>| CheckRow {
            repo_id: "ghr_1".into(),
            workspace_id: "default".into(),
            head_sha: "abc".into(),
            kind: "check_run".into(),
            ext_id: name.into(),
            name: name.into(),
            status: "completed".into(),
            conclusion: Some(conclusion.into()),
            url: String::new(),
            run_id,
            job_id: run_id,
            summary: String::new(),
            started: None,
            completed: None,
            updated: 0,
        };
        let cancelled = mk("plugins (macos-15)", "cancelled", Some(101));
        let ok = mk("library", "success", Some(102));
        let checks = [&cancelled, &ok];
        assert!(failed_runs(&checks).is_empty());
        assert_eq!(row_state(&cancelled), RowState::Skipped);

        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            steve_store::Store::open(dir.path().join("panel.sqlite"), steve_store::NoPublisher)
                .expect("store");
        let pr = PrRow {
            id: "ghp_1".into(),
            workspace_id: "default".into(),
            repo_id: "ghr_1".into(),
            number: 1,
            gh_id: 1,
            title: "t".into(),
            url: "https://github.com/o/r/pull/1".into(),
            state: "open".into(),
            draft: false,
            head_ref: "b".into(),
            head_sha: "abc".into(),
            base_ref: "main".into(),
            author_login: "u".into(),
            author_account_id: None,
            opened_by: "other".into(),
            body_excerpt: String::new(),
            checks_state: "none".into(),
            review_state: "none".into(),
            mergeable: None,
            item_id: None,
            link_source: None,
            created: 0,
            updated: 0,
            merged_at: None,
            closed_at: None,
        };
        let footer = store.read(|r| foot(r, &pr, &checks)).expect("foot");
        assert_eq!(footer, steve_i18n::t!("github.panel.checks_none"));

        let sf = mk("workflow", "startup_failure", Some(103));
        assert_eq!(row_state(&sf), RowState::Fail);
        assert_eq!(failed_runs(&[&sf, &ok]), BTreeSet::from([103]));
        let sf_footer = store.read(|r| foot(r, &pr, &[&sf, &ok])).expect("foot");
        assert_eq!(
            sf_footer,
            steve_i18n::t!("github.panel.checks_failed", n = 1)
        );
    }
}
