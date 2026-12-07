//! Durable signals and PR supplements produced by GitHub synchronization.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use steve_modules::ApiError;
use steve_store::outbox::{self, Applied, ConsumeError, Consumer, Event, Since};

use crate::GitHub;
use crate::events::SignalEvent;
use crate::sync::Effects;

pub const TOPIC: &str = "github.after";
pub const VERSION: i64 = 1;
/// Maximum characters retained in `github.ci_auto_rerun` signal summaries.
const AUTO_RERUN_SUMMARY_MAX_CHARS: usize = 200;

/// Typed outcome labels recorded for `steve_github_ci_auto_rerun_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AutoRerunOutcome {
    Done,
    Reconciled,
    Partial,
    Failed,
    Unknown,
    SkippedStale,
    BudgetExhausted,
}

impl AutoRerunOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Reconciled => "reconciled",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::SkippedStale => "skipped_stale",
            Self::BudgetExhausted => "budget_exhausted",
        }
    }

    pub(crate) fn record_metric(self) {
        metrics::counter!("steve_github_ci_auto_rerun_total", "outcome" => self.as_str())
            .increment(1);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct After {
    connection: String,
    signals: Vec<SignalEvent>,
    /// After the signals: comments and reviews for the items of their PRs (absent before 2026-11-09).
    #[serde(default)]
    supplements: Vec<PrSupplement>,
    /// Automatic infrastructure CI workflow reruns queued for the owner's own pull requests.
    #[serde(default)]
    auto_reruns: Vec<AutoRerun>,
}

/// An automatic `rerun-failed-jobs` execution queued for an owner-opened PR on an infra failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRerun {
    pub external_id: String,
    pub repo_id: String,
    pub repo_full_name: String,
    pub pr_id: String,
    pub pr_number: i64,
    pub pr_url: String,
    pub head_sha: String,
    pub run_ids: Vec<i64>,
    pub budget_used: u64,
    pub budget_limit: u64,
}

/// A comment or review on a PR linked to an item, for that item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrSupplement {
    pub item: String,
    /// The signal's `external_id` (`comment:<id>`): a repeated delivery passes it on once.
    pub external_id: String,
    pub text: String,
}

/// Moves signals and supplements into the outbox, in `tx` (the transaction that changed
/// what they follow). Nothing when there are none.
pub(crate) fn emit(
    tx: &mut steve_store::W<'_>,
    ws: &str,
    connection: &str,
    fx: &mut Effects,
) -> Result<(), ApiError> {
    for id in &fx.gh {
        crate::events::emit(tx, ws, id);
    }
    if fx.signals.is_empty() && fx.supplements.is_empty() && fx.auto_reruns.is_empty() {
        return Ok(());
    }
    let a = After {
        connection: connection.into(),
        signals: std::mem::take(&mut fx.signals),
        supplements: std::mem::take(&mut fx.supplements),
        auto_reruns: std::mem::take(&mut fx.auto_reruns),
    };
    let payload = serde_json::to_value(&a).map_err(|e| ApiError::Internal(e.to_string()))?;
    outbox::append(tx, ws, TOPIC, VERSION, &payload)?;
    Ok(())
}

/// The consumer of [`TOPIC`].
pub struct GitHubAfter {
    gh: GitHub,
}

impl GitHubAfter {
    pub const ID: &'static str = "github.after";
}

fn after(ev: &Event) -> Result<After, ConsumeError> {
    if ev.version != VERSION {
        return Err(ConsumeError::Reject(format!(
            "{} version {}",
            ev.topic, ev.version
        )));
    }
    serde_json::from_value(ev.payload.clone())
        .map_err(|e| ConsumeError::Reject(format!("{}: {e}", ev.topic)))
}

impl Consumer for GitHubAfter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn topic(&self) -> &'static str {
        TOPIC
    }

    fn since(&self) -> Since {
        Since::Start
    }

    /// Delivers signals before supplements. The dispatcher
    /// runs consumers on a blocking thread of the Hub's runtime.
    fn effect(&self, ev: &Event) -> Result<(), ConsumeError> {
        let a = after(ev)?;
        let rt = tokio::runtime::Handle::try_current()
            .map_err(|_| ConsumeError::Retry("没有运行时".into()))?;
        rt.block_on(async {
            let ws = ev.workspace_id.as_str();
            let sink = self.gh.sink();
            for s in a.signals {
                sink.ingest(ws, &a.connection, s).await?;
            }
            for s in &a.supplements {
                self.gh.pass_on(ws, &a.connection, s).await?;
            }
            for r in &a.auto_reruns {
                self.gh.run_auto_rerun(ws, &a.connection, r).await?;
            }
            Ok::<(), String>(())
        })
        .map_err(ConsumeError::Retry)
    }

    fn apply(&self, _w: &mut steve_store::W<'_>, ev: &Event) -> Result<Applied, ConsumeError> {
        let a = after(ev)?;
        Ok(Applied::noted(format!("{} 个信号", a.signals.len())))
    }
}

impl GitHub {
    /// Passes a PR comment on to its item, once: done when the item already has it (a link from
    /// `gh_signal:<connection>:<external_id>`). A closed item does not take it; record an item-scoped
    /// typed warning notice atomically with the dedupe link instead of writing to the main thread.
    async fn pass_on(&self, ws: &str, connection: &str, s: &PrSupplement) -> Result<(), String> {
        let Some(flow) = self.flow() else {
            return Ok(());
        };
        let key = format!("{connection}:{}", s.external_id);
        let store = flow.store().clone();
        let (ws2, item, key2) = (ws.to_string(), s.item.clone(), key.clone());
        let done = store
            .read(|r| steve_store::link_repo::item_event_exists(r, &ws2, &item, "gh_signal", &key2))
            .map_err(|e| e.to_string())?;
        if done {
            return Ok(());
        }
        let undelivered = match flow.core.supplement(ws, &s.item, &s.text, "auto").await {
            Ok(()) => None,
            Err(e) => {
                tracing::info!(item = %s.item, "PR comment not passed on: {e}");
                Some(e.to_string())
            }
        };
        let (ws2, item, external_id, text) = (
            ws.to_string(),
            s.item.clone(),
            s.external_id.clone(),
            s.text.clone(),
        );
        let had_undelivered = undelivered.is_some();
        match store.write(move |tx| {
            if let Some(reason) = undelivered.as_deref() {
                let note = steve_i18n::t!(
                    "github.pr.comment_not_delivered",
                    item = item,
                    reason = reason,
                    text = text
                );
                let params = serde_json::json!({
                    "item": item,
                    "external_id": external_id,
                    "reason": reason,
                });
                steve_store::notify::post_coded_in(
                    tx,
                    &ws2,
                    "system",
                    steve_store::notify::NoticeClass::warn(Some(&item)),
                    &note,
                    crate::ci_triage::PR_COMMENT_NOT_DELIVERED_NOTICE_CODE,
                    &params,
                )?;
            }
            steve_store::base::links::Links(tx).add(
                &ws2,
                &steve_store::base::links::NewLink::new(
                    steve_store::base::ObjRef::new("item", &item),
                    "from",
                    steve_store::base::ObjRef::new("gh_signal", &key),
                    "github",
                ),
            )?;
            Ok::<_, steve_store::StoreError>(())
        }) {
            Ok(()) => {
                if had_undelivered {
                    crate::ci_triage::NoticeMetric::emitted(
                        crate::ci_triage::GithubNoticeCode::PrCommentNotDelivered,
                    )
                    .record();
                }
                Ok(())
            }
            Err(e) => {
                if had_undelivered {
                    crate::ci_triage::NoticeMetric::write_failed(
                        crate::ci_triage::GithubNoticeCode::PrCommentNotDelivered,
                    )
                    .record();
                }
                Err(e.to_string())
            }
        }
    }

    async fn run_auto_rerun(
        &self,
        ws: &str,
        connection: &str,
        r: &AutoRerun,
    ) -> Result<(), String> {
        let link_key = format!("{connection}:{}", r.external_id);
        let (already_recorded, repo_opt, pr_opt, exec_opt) = self
            .store()
            .read(|c| {
                let recorded = steve_store::link_repo::subject_for_object(
                    c,
                    ws,
                    "workspace",
                    "from",
                    "gh_auto_rerun",
                    &link_key,
                )?
                .is_some();
                let repo = steve_store::github::repo_get(c, &r.repo_id)?;
                let pr = steve_store::github::pr_get(c, &r.pr_id)?;
                let exec = repo.as_ref().and_then(|repo_row| {
                    crate::ci_triage::read_owner_pr_auto_rerun_exec(
                        &repo_row.poll_state,
                        &r.pr_id,
                        &r.external_id,
                    )
                });
                Ok::<_, steve_store::StoreError>((recorded, repo, pr, exec))
            })
            .map_err(|e| e.to_string())?;

        if already_recorded || exec_opt.as_ref().is_some_and(|e| e.finished) {
            return Ok(());
        }
        if let Some(ref repo_row) = repo_opt
            && repo_row.workspace_id != ws
        {
            return Ok(());
        }

        let now = self.now();
        let stale = match (repo_opt.as_ref(), pr_opt.as_ref()) {
            (Some(repo_row), Some(pr_row)) => {
                !repo_row.enabled
                    || pr_row.workspace_id != ws
                    || pr_row.state != "open"
                    || pr_row.head_sha != r.head_sha
                    || pr_row.opened_by != "me"
            }
            _ => true,
        };
        if stale {
            let summary = steve_i18n::t!(
                "github.ci.auto_rerun_skipped_stale",
                number = r.pr_number,
                repo = r.repo_full_name
            );
            self.finalize_auto_rerun(
                ws,
                connection,
                r,
                pr_opt.as_ref(),
                AutoRerunOutcome::SkippedStale,
                &summary,
                Vec::new(),
                None,
                now,
            )
            .await?;
            return Ok(());
        }
        let repo = repo_opt.expect("checked non-stale repo");

        if r.run_ids.is_empty() {
            let err = steve_i18n::t!("github.ci.rerun_no_runs");
            let summary = steve_i18n::t!(
                "github.ci.auto_rerun_failed",
                number = r.pr_number,
                repo = r.repo_full_name,
                error = err,
                used = r.budget_used,
                limit = r.budget_limit
            );
            self.finalize_auto_rerun(
                ws,
                connection,
                r,
                pr_opt.as_ref(),
                AutoRerunOutcome::Failed,
                &summary,
                Vec::new(),
                Some(&err),
                now,
            )
            .await?;
            return Ok(());
        }

        let conn = match self.effect_conn(ws, &repo.connection_id) {
            Ok(c) => c,
            Err(f) => match f.why {
                crate::effects::Why::Wait => return Err(f.message),
                crate::effects::Why::Unknown => {
                    AutoRerunOutcome::Unknown.record_metric();
                    return Err(f.message);
                }
                crate::effects::Why::Refused | crate::effects::Why::Stuck => {
                    let summary = steve_i18n::t!(
                        "github.ci.auto_rerun_failed",
                        number = r.pr_number,
                        repo = r.repo_full_name,
                        error = f.message,
                        used = r.budget_used,
                        limit = r.budget_limit
                    );
                    self.finalize_auto_rerun(
                        ws,
                        connection,
                        r,
                        pr_opt.as_ref(),
                        AutoRerunOutcome::Failed,
                        &summary,
                        Vec::new(),
                        Some(&f.message),
                        now,
                    )
                    .await?;
                    return Ok(());
                }
            },
        };

        let reconcile = exec_opt.as_ref().is_some_and(|e| e.tried);
        let mut completed: std::collections::BTreeSet<i64> = exec_opt
            .map(|e| e.done.into_iter().collect())
            .unwrap_or_default();

        let update_exec = |f: &dyn Fn(&mut crate::ci_triage::OwnerPrAutoRerunExec)| {
            let ts = self.now();
            if let Err(err) = self.store().write(|tx| {
                let mut repos = steve_store::github::Repositories::new(tx);
                if let Some(mut st) = repos.poll_state(&r.repo_id)?
                    && crate::ci_triage::update_owner_pr_auto_rerun_exec(
                        &mut st,
                        &r.pr_id,
                        &r.head_sha,
                        &r.external_id,
                        ts,
                        f,
                    )
                {
                    repos.set_poll_state(&r.repo_id, &st)?;
                }
                Ok::<_, steve_store::StoreError>(())
            }) {
                tracing::warn!(
                    repo = %r.repo_full_name,
                    pr = r.pr_number,
                    external_id = %r.external_id,
                    error = %err,
                    "failed to persist auto-rerun execution checkpoint"
                );
            }
        };

        match crate::accept::execute_rerun_failed_jobs(
            &conn,
            &r.repo_full_name,
            &r.run_ids,
            reconcile,
            &mut completed,
            || {
                update_exec(&|e| {
                    e.tried = true;
                });
            },
            |done_list| {
                update_exec(&|e| {
                    e.tried = true;
                    e.done = done_list.to_vec();
                });
            },
        )
        .await
        {
            crate::accept::RerunExecOutcome::Unknown { error } => {
                update_exec(&|e| {
                    e.error = Some(error.clone());
                });
                AutoRerunOutcome::Unknown.record_metric();
                Err(error)
            }
            crate::accept::RerunExecOutcome::Failed { error } => {
                let summary = steve_i18n::t!(
                    "github.ci.auto_rerun_failed",
                    number = r.pr_number,
                    repo = r.repo_full_name,
                    error = error,
                    used = r.budget_used,
                    limit = r.budget_limit
                );
                self.finalize_auto_rerun(
                    ws,
                    connection,
                    r,
                    pr_opt.as_ref(),
                    AutoRerunOutcome::Failed,
                    &summary,
                    Vec::new(),
                    Some(&error),
                    now,
                )
                .await?;
                Ok(())
            }
            crate::accept::RerunExecOutcome::Done {
                done,
                reconciled,
                partial_error,
            } => {
                let (outcome, summary) = if let Some(ref err) = partial_error {
                    (
                        AutoRerunOutcome::Partial,
                        steve_i18n::t!(
                            "github.ci.auto_rerun_partial",
                            number = r.pr_number,
                            repo = r.repo_full_name,
                            n = done.len(),
                            error = err,
                            used = r.budget_used,
                            limit = r.budget_limit
                        ),
                    )
                } else {
                    (
                        if reconciled {
                            AutoRerunOutcome::Reconciled
                        } else {
                            AutoRerunOutcome::Done
                        },
                        steve_i18n::t!(
                            "github.ci.auto_rerun_done",
                            number = r.pr_number,
                            repo = r.repo_full_name,
                            n = done.len(),
                            used = r.budget_used,
                            limit = r.budget_limit
                        ),
                    )
                };
                self.finalize_auto_rerun(
                    ws,
                    connection,
                    r,
                    pr_opt.as_ref(),
                    outcome,
                    &summary,
                    done,
                    partial_error.as_deref(),
                    now,
                )
                .await?;
                Ok(())
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    async fn finalize_auto_rerun(
        &self,
        ws: &str,
        connection: &str,
        r: &AutoRerun,
        pr: Option<&steve_store::github::PrRow>,
        outcome: AutoRerunOutcome,
        summary: &str,
        done: Vec<i64>,
        error: Option<&str>,
        now: i64,
    ) -> Result<(), String> {
        let link_key = format!("{connection}:{}", r.external_id);
        let outcome_str = outcome.as_str();
        let detail = serde_json::json!({
            "repo": r.repo_full_name,
            "pr_number": r.pr_number,
            "head_sha": r.head_sha,
            "runs": r.run_ids,
            "rerun_done": done,
            "outcome": outcome_str,
            "budget_used": r.budget_used,
            "budget_limit": r.budget_limit,
            "summary": summary,
            "error": error,
        });
        let claimed = self
            .store()
            .write(|tx| {
                if steve_store::link_repo::subject_for_object(
                    tx,
                    ws,
                    "workspace",
                    "from",
                    "gh_auto_rerun",
                    &link_key,
                )?
                .is_some()
                {
                    return Ok::<_, steve_store::StoreError>(false);
                }
                steve_store::base::links::Links(tx).add(
                    ws,
                    &steve_store::base::links::NewLink::new(
                        steve_store::base::ObjRef::new("workspace", ws),
                        "from",
                        steve_store::base::ObjRef::new("gh_auto_rerun", &link_key),
                        "github",
                    ),
                )?;
                tx.audit(ws, "steve", "github.ci_auto_rerun", &r.pr_id, &detail)?;
                if let Some(item_id) = pr
                    .and_then(|p| p.item_id.as_deref())
                    .filter(|s| !s.trim().is_empty())
                {
                    steve_store::item_repo::add_timeline(tx, item_id, summary, now)?;
                }
                let mut repos = steve_store::github::Repositories::new(tx);
                if let Some(mut st) = repos.poll_state(&r.repo_id)?
                    && crate::ci_triage::update_owner_pr_auto_rerun_exec(
                        &mut st,
                        &r.pr_id,
                        &r.head_sha,
                        &r.external_id,
                        now,
                        |exec| {
                            exec.audit_written = true;
                            exec.outcome = Some(outcome_str.to_owned());
                            exec.summary = Some(summary.to_owned());
                            exec.error = error.map(ToOwned::to_owned);
                            exec.finished = true;
                        },
                    )
                {
                    repos.set_poll_state(&r.repo_id, &st)?;
                }
                Ok(true)
            })
            .map_err(|e| e.to_string())?;
        if !claimed {
            return Ok(());
        }
        outcome.record_metric();
        let ev = SignalEvent {
            type_key: "github.ci_auto_rerun".into(),
            external_id: format!("auto_rerun:{}", r.external_id),
            occurred: now,
            thread_key: Some(format!("pr:{}", r.pr_id)),
            group_key: Some(format!("repo:{}", r.repo_id)),
            scope_ext_id: Some(r.repo_full_name.clone()),
            actor: None,
            summary: truncate_summary(summary),
            payload: serde_json::json!({
                "repo": r.repo_full_name,
                "number": r.pr_number,
                "url": r.pr_url,
                "head_sha": r.head_sha,
                "runs": r.run_ids,
                "rerun_done": detail["rerun_done"],
                "outcome": outcome_str,
                "budget_used": r.budget_used,
                "budget_limit": r.budget_limit,
                "error": error,
            }),
            record_only: true,
        };
        if let Err(err) = self.sink().ingest(ws, connection, ev).await {
            tracing::warn!(
                repo = %r.repo_full_name,
                pr = r.pr_number,
                error = %err,
                "failed to record github.ci_auto_rerun signal event"
            );
        }
        Ok(())
    }

    /// The outbox consumer of this module (registered by the Hub with its dispatcher).
    pub fn outbox_consumer(&self) -> Arc<dyn Consumer> {
        Arc::new(GitHubAfter { gh: self.clone() })
    }
}

fn truncate_summary(s: &str) -> String {
    if s.chars().count() <= AUTO_RERUN_SUMMARY_MAX_CHARS {
        return s.to_owned();
    }
    let mut out: String = s
        .chars()
        .take(AUTO_RERUN_SUMMARY_MAX_CHARS.saturating_sub(1))
        .collect();
    out.push('…');
    out
}
