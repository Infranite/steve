//! Platform-neutral `steve-flow` actions implementing the automated PR review, rework, and merge loop.

use std::time::Instant;

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_modules::outbound::quote_untrusted;
use steve_store::base::ObjRef;
use steve_store::base::links::{Links, NewLink};
use steve_store::change_requests::{ChangeRequests, HeadClaimOutcome, is_terminal_stage};
use steve_store::projects::review_settings;
use steve_types::{ChangeRequestStage, PreMergeCheckRule, ReviewVerdict};

use crate::nodes::action::Action;
use crate::nodes::{NodeOutcome, RunCx};
use crate::ports::{EscalationDecisionRequest, ItemRequest};

use super::error::ChangeRequestError;
use super::events::{
    AUTOMATION_SOURCE_FOLLOWUP, AUTOMATION_SOURCE_REVIEW, AUTOMATION_SOURCE_REWORK,
    ChangeRequestEventPayload, ESCALATION_SUBJECT_TYPE, FOLLOWUP_SOURCE_LABEL, MAX_REWORK_ROUNDS,
    REVIEW_SOURCE_LABEL, REWORK_SOURCE_LABEL,
};
use super::host::{
    ChangeRequestHost, LinkedItemInfo, LiveChangeRequest, MergeMethod, MergeRequest,
};
use super::pre_merge::{
    evaluate_pre_merge_checks, matching_review_requirements, merge_pre_merge_checks,
    parse_agents_pre_merge_checks,
};
use super::reviewer::{ReviewerCandidate, select_reviewer_bot};
use super::skill::resolve_review_skill;
use super::verdict::{
    format_followup_goal, format_pr_comment, format_review_goal, format_rework_goal, parse_verdict,
};

fn next_with_branch(output: Value, _branch: &str) -> NodeOutcome {
    // Route downstream Filter nodes using explicit fields in `output` (`decision` / `outcome`),
    // passing along unlabelled `action -> filter` edges cleanly.
    NodeOutcome::next(output)
}

fn action_metric(action: &'static str, outcome: &'static str) {
    metrics::counter!(
        "steve_change_request_actions_total",
        "action" => action,
        "outcome" => outcome
    )
    .increment(1);
}

fn gate_metric(gate: &'static str, outcome: &'static str) {
    metrics::counter!(
        "steve_change_request_merge_gates_total",
        "gate" => gate,
        "outcome" => outcome
    )
    .increment(1);
}

fn find_step_value<'a>(cx: &'a RunCx<'_>, node_id: &str, key: &str) -> Option<&'a Value> {
    if let Some(v) = cx
        .run
        .context
        .get("steps")
        .and_then(|s| s.get(node_id))
        .and_then(|s| s.get(key))
        .filter(|v| !v.is_null())
    {
        return Some(v);
    }
    cx.run
        .context
        .get("steps")
        .and_then(Value::as_object)
        .and_then(|m| {
            m.values()
                .find_map(|step| step.get(key).filter(|v| !v.is_null()))
        })
}

fn step_str<'a>(cx: &'a RunCx<'_>, input: &'a Value, node_id: &str, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            find_step_value(cx, node_id, key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}

async fn load_merged_pre_merge_checks(
    cx: &RunCx<'_>,
    host: &dyn ChangeRequestHost,
    ws: &str,
    repo_id: &str,
    git_ref: &str,
    project_id: Option<&str>,
) -> Result<Vec<PreMergeCheckRule>, ChangeRequestError> {
    let agents_md = host
        .read_repo_file(ws, repo_id, git_ref, "AGENTS.md")
        .await?;
    let agents_rules = parse_agents_pre_merge_checks(agents_md.as_deref())?;
    let proj_rules = if let Some(pid) = project_id.filter(|p| !p.trim().is_empty()) {
        let ws_owned = ws.to_string();
        let pid_owned = pid.to_string();
        cx.flow
            .store()
            .read(|r| review_settings(r, &ws_owned, &pid_owned))
            .map_err(ChangeRequestError::from)?
            .map(|s| s.pre_merge_checks)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok(merge_pre_merge_checks(agents_rules, proj_rules))
}

#[allow(clippy::too_many_arguments)]
fn append_timeline_quiet(
    cx: &RunCx<'_>,
    ws: &str,
    cr_id: &str,
    stage: ChangeRequestStage,
    event_code: &str,
    summary: &str,
    detail: &Value,
    head_sha: Option<&str>,
    now: i64,
) {
    let res = cx.flow.store().write(|w| {
        ChangeRequests(w).append_timeline(
            ws, cr_id, stage, event_code, summary, detail, head_sha, "steve", now,
        )
    });
    if let Err(e) = res {
        tracing::warn!(
            cr_id,
            event_code,
            "change request timeline append failed: {e}"
        );
    }
}

/// Action 1: deterministic admission, switch check, reviewer selection, and atomic head claim.
pub struct AdmitAction;

#[async_trait]
impl Action for AdmitAction {
    fn name(&self) -> &'static str {
        "change_request.admit"
    }

    fn validate(&self, _cfg: &Value) -> Result<(), String> {
        Ok(())
    }

    async fn run(&self, cx: &mut RunCx<'_>, _cfg: &Value, _input: &Value) -> NodeOutcome {
        let t0 = Instant::now();
        let ws = cx.ws().to_string();
        let ev: ChangeRequestEventPayload =
            match serde_json::from_value(cx.event()["payload"].clone()) {
                Ok(v) => v,
                Err(e) => {
                    return NodeOutcome::Fail(format!("invalid change_request event payload: {e}"));
                }
            };
        let host = match cx.flow.change_request_hosts.get(&ev.platform) {
            Ok(h) => h,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };

        let cfg = match host.repo_config(&ws, &ev.repo_id).await {
            Ok(c) => c,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        if !cfg.enabled || !cfg.auto_review_merge {
            cx.effects.skipped = true;
            cx.effects.outcome = Some("ignored".into());
            action_metric("admit", "skip");
            return next_with_branch(
                json!({
                    "decision": "skip",
                    "reason": "switch_off",
                    "platform": ev.platform,
                    "cr_id": ev.cr_id,
                }),
                "skip",
            );
        }

        let live = match host.get_live_cr(&ws, &ev.cr_id).await {
            Ok(v) => v,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        let skip_reason = if live.state != "open" || live.merged {
            Some("not_open")
        } else if live.is_draft {
            Some("draft")
        } else if live.base_branch != live.default_branch {
            Some("non_default_branch")
        } else if live.head_sha != ev.head_sha {
            Some("stale_head")
        } else if live.ci_state != "passed" {
            Some("ci_not_passed")
        } else if live.required_check_detail.is_some() {
            Some("required_checks_not_passed")
        } else {
            None
        };
        if let Some(reason) = skip_reason {
            cx.effects.skipped = true;
            cx.effects.outcome = Some("ignored".into());
            action_metric("admit", "skip");
            return next_with_branch(
                json!({
                    "decision": "skip",
                    "reason": reason,
                    "platform": ev.platform,
                    "cr_id": live.cr_id,
                    "head_sha": live.head_sha,
                }),
                "skip",
            );
        }

        let linked = match host.find_linked_item(&ws, &live.cr_id).await {
            Ok(v) => v,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        let linked = if live.is_fork {
            None
        } else {
            linked.filter(LinkedItemInfo::is_trusted_for_automation)
        };
        let is_steve_pr = linked.is_some();
        if !is_steve_pr {
            let external_skip = if !cfg.allow_external_pr_review {
                Some(if live.is_fork {
                    "untrusted_fork_pr"
                } else {
                    "external_pr_not_allowed"
                })
            } else if !live.author_association.is_maintainer() {
                Some("external_author_not_trusted")
            } else {
                None
            };
            if let Some(reason) = external_skip {
                cx.effects.skipped = true;
                cx.effects.outcome = Some("ignored".into());
                action_metric("admit", "skip");
                return next_with_branch(
                    json!({
                        "decision": "skip",
                        "reason": reason,
                        "platform": ev.platform,
                        "cr_id": live.cr_id,
                        "head_sha": live.head_sha,
                    }),
                    "skip",
                );
            }
        }
        let origin_item_id = linked.as_ref().map(|i| i.item_id.clone());
        let author_bot_id = linked.as_ref().and_then(|i| i.bot_id.clone());
        let mut author_harness = linked.as_ref().and_then(|i| i.harness.clone());
        let project_id = linked
            .as_ref()
            .and_then(|i| i.project_id.clone())
            .or(live.project_id.clone())
            .or(cfg.project_id.clone());

        let bots = match cx.flow.store().bots().list(Some(&ws)) {
            Ok(b) => b,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        if author_harness.is_none()
            && let Some(ref aid) = author_bot_id
            && let Some(ab) = bots.iter().find(|b| b.id == *aid)
        {
            author_harness = Some(ab.harness.clone());
        }
        let candidates: Vec<ReviewerCandidate> = bots
            .into_iter()
            .map(|b| ReviewerCandidate {
                id: b.id,
                name: b.name,
                harness: b.harness,
                enabled: b.enabled,
                specialties: b.specialties,
            })
            .collect();

        let reviewer = match select_reviewer_bot(
            &candidates,
            author_bot_id.as_deref(),
            author_harness.as_deref(),
            cfg.reviewer_bot_id.as_deref(),
        ) {
            Ok(r) => r,
            Err(err) => {
                let now = cx.now();
                let updated = cx
                    .flow
                    .store()
                    .write(|w| {
                        let mut repo = ChangeRequests(w);
                        repo.ensure_waiting_ci(
                            &ws,
                            &ev.platform,
                            &live.repo_id,
                            &live.cr_id,
                            live.number,
                            &live.head_sha,
                            origin_item_id.as_deref(),
                            now,
                        )?;
                        let changed = repo.set_stage_if_head(
                            &ws,
                            &live.cr_id,
                            &live.head_sha,
                            ChangeRequestStage::Escalated,
                            None,
                            Some(Some(&err.to_string())),
                            now,
                        )?;
                        if changed {
                            repo.append_timeline(
                                &ws,
                                &live.cr_id,
                                ChangeRequestStage::Escalated,
                                "reviewer_unavailable",
                                &err.to_string(),
                                &json!({ "author_bot_id": author_bot_id }),
                                Some(&live.head_sha),
                                "steve",
                                now,
                            )?;
                        }
                        Ok::<_, steve_store::StoreError>(changed)
                    })
                    .unwrap_or(false);
                if !updated {
                    cx.effects.skipped = true;
                    cx.effects.outcome = Some("ignored".into());
                    action_metric("admit", "skip");
                    return next_with_branch(
                        json!({
                            "decision": "skip",
                            "reason": "stale_head",
                            "platform": ev.platform,
                            "cr_id": live.cr_id,
                            "head_sha": live.head_sha,
                        }),
                        "skip",
                    );
                }
                action_metric("admit", "escalate");
                return next_with_branch(
                    json!({
                        "decision": "escalate",
                        "reason": err.to_string(),
                        "platform": ev.platform,
                        "cr_id": live.cr_id,
                        "repo_id": live.repo_id,
                        "number": live.number,
                        "title": live.title,
                        "url": live.url,
                        "head_sha": live.head_sha,
                        "origin_item_id": origin_item_id,
                    }),
                    "escalate",
                );
            }
        };

        let now = cx.now();
        let claim = cx.flow.store().write(|w| {
            let mut repo = ChangeRequests(w);
            let outcome = repo.claim_head_for_review(
                &ws,
                &ev.platform,
                &live.repo_id,
                &live.cr_id,
                live.number,
                &live.head_sha,
                origin_item_id.as_deref(),
                now,
            )?;
            if outcome == HeadClaimOutcome::Claimed {
                repo.append_timeline(
                    &ws,
                    &live.cr_id,
                    ChangeRequestStage::Reviewing,
                    "checks_passed_admitted",
                    &format!(
                        "CI passed on head {}; admitted for independent review",
                        live.head_sha.chars().take(8).collect::<String>()
                    ),
                    &json!({
                        "reviewer_bot_id": reviewer.bot_id,
                        "distinct_harness": reviewer.distinct_harness,
                        "is_steve_pr": is_steve_pr,
                    }),
                    Some(&live.head_sha),
                    "steve",
                    now,
                )?;
            }
            Ok::<_, steve_store::StoreError>(outcome)
        });

        let claim = match claim {
            Ok(c) => c,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };

        tracing::info!(
            platform = %ev.platform,
            cr_id = %live.cr_id,
            head_sha = %live.head_sha,
            outcome = ?claim,
            duration_ms = t0.elapsed().as_millis() as u64,
            "change_request.admit"
        );

        match claim {
            HeadClaimOutcome::AlreadyReviewed
            | HeadClaimOutcome::InFlight
            | HeadClaimOutcome::Terminal => {
                let reason = if claim == HeadClaimOutcome::Terminal {
                    "not_open"
                } else {
                    "head_already_reviewed"
                };
                cx.effects.skipped = true;
                cx.effects.outcome = Some("ignored".into());
                action_metric("admit", "skip");
                next_with_branch(
                    json!({
                        "decision": "skip",
                        "reason": reason,
                        "platform": ev.platform,
                        "cr_id": live.cr_id,
                        "head_sha": live.head_sha,
                    }),
                    "skip",
                )
            }
            HeadClaimOutcome::Claimed => {
                action_metric("admit", "proceed");
                next_with_branch(
                    json!({
                        "decision": "proceed",
                        "platform": ev.platform,
                        "cr_id": live.cr_id,
                        "repo_id": live.repo_id,
                        "repo_name": live.repo_name,
                        "number": live.number,
                        "title": live.title,
                        "url": live.url,
                        "head_sha": live.head_sha,
                        "head_branch": live.head_branch,
                        "base_branch": live.base_branch,
                        "default_branch": live.default_branch,
                        "is_steve_pr": is_steve_pr,
                        "origin_item_id": origin_item_id,
                        "author_bot_id": author_bot_id,
                        "project_id": project_id,
                        "reviewer_bot_id": reviewer.bot_id,
                        "reviewer_bot_name": reviewer.bot_name,
                        "reviewer_harness": reviewer.harness,
                        "distinct_harness": reviewer.distinct_harness,
                    }),
                    "proceed",
                )
            }
        }
    }
}

/// Action 2: resolves review skill + pre-merge requirements + comments and dispatches review item.
pub struct StartReviewAction;

#[async_trait]
impl Action for StartReviewAction {
    fn name(&self) -> &'static str {
        "change_request.start_review"
    }

    fn validate(&self, _cfg: &Value) -> Result<(), String> {
        Ok(())
    }

    async fn run(&self, cx: &mut RunCx<'_>, _cfg: &Value, input: &Value) -> NodeOutcome {
        let ws = cx.ws().to_string();
        let platform = step_str(cx, input, "admit", "platform")
            .unwrap_or("")
            .to_string();
        let cr_id = step_str(cx, input, "admit", "cr_id")
            .unwrap_or("")
            .to_string();
        let head_sha = step_str(cx, input, "admit", "head_sha")
            .unwrap_or("")
            .to_string();
        let reviewer_bot_id = step_str(cx, input, "admit", "reviewer_bot_id")
            .unwrap_or("")
            .to_string();
        let project_id = step_str(cx, input, "admit", "project_id").map(str::to_string);
        let origin_item_id = step_str(cx, input, "admit", "origin_item_id").map(str::to_string);
        let is_steve_pr = input
            .get("is_steve_pr")
            .and_then(Value::as_bool)
            .unwrap_or(origin_item_id.is_some());

        let release_on_err = |msg: String| {
            let now = cx.now();
            let _ = cx.flow.store().write(|w| {
                let mut repo = ChangeRequests(w);
                repo.release_in_flight(
                    &ws,
                    &cr_id,
                    &head_sha,
                    ChangeRequestStage::Escalated,
                    Some(&msg),
                    now,
                )?;
                repo.append_timeline(
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Escalated,
                    "review_dispatch_failed",
                    &msg,
                    &json!({}),
                    Some(&head_sha),
                    "steve",
                    now,
                )
            });
            action_metric("start_review", "failed");
            NodeOutcome::Fail(msg)
        };

        let host = match cx.flow.change_request_hosts.get(&platform) {
            Ok(h) => h,
            Err(e) => return release_on_err(e.to_string()),
        };
        let live = match host.get_live_cr(&ws, &cr_id).await {
            Ok(v) => v,
            Err(e) => return release_on_err(e.to_string()),
        };
        if live.state != "open" || live.merged {
            let stage = if live.merged {
                ChangeRequestStage::Merged
            } else {
                ChangeRequestStage::Closed
            };
            let _ = cx
                .flow
                .store()
                .write(|w| ChangeRequests(w).mark_terminal(&ws, &cr_id, stage, cx.now()));
            action_metric("start_review", "done");
            return NodeOutcome::stop(json!({
                "decision": "done",
                "reason": "not_open",
                "platform": platform,
                "cr_id": cr_id,
            }));
        }
        if live.head_sha != head_sha {
            let _ = cx.flow.store().write(|w| {
                ChangeRequests(w).release_in_flight(
                    &ws,
                    &cr_id,
                    &head_sha,
                    ChangeRequestStage::WaitingCi,
                    None,
                    cx.now(),
                )
            });
            action_metric("start_review", "done");
            return NodeOutcome::stop(json!({
                "decision": "done",
                "reason": "stale_head",
                "platform": platform,
                "cr_id": cr_id,
            }));
        }
        let comp = match host
            .compare_with_target(&ws, &live.repo_id, &live.base_branch, &head_sha)
            .await
        {
            Ok(c) => c,
            Err(e) => return release_on_err(e.to_string()),
        };
        let merged_checks = match load_merged_pre_merge_checks(
            cx,
            host.as_ref(),
            &ws,
            &live.repo_id,
            &live.base_branch,
            project_id.as_deref(),
        )
        .await
        {
            Ok(r) => r,
            Err(e) => return release_on_err(e.to_string()),
        };
        let reqs = matching_review_requirements(&comp.changed_files, &merged_checks);
        let comments = match host.list_comments(&ws, &cr_id).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(cr_id, "failed to list prior comments: {e}");
                Vec::new()
            }
        };
        let ws_clone = ws.clone();
        let pid_clone = project_id.clone();
        let skill = match cx
            .flow
            .store()
            .read(|r| resolve_review_skill(r, &ws_clone, pid_clone.as_deref()))
        {
            Ok(s) => s,
            Err(e) => return release_on_err(e.to_string()),
        };

        let goal = format_review_goal(
            &live,
            &skill,
            &comp.changed_files,
            &reqs,
            &comments,
            is_steve_pr,
        );
        let title = format!("Review #{} {}", live.number, live.title)
            .chars()
            .take(80)
            .collect();
        let review_item_id = match cx
            .flow
            .core
            .create_item(ItemRequest {
                requester: None,
                requested_by: steve_types::RequestedBy::Automation {
                    source: AUTOMATION_SOURCE_REVIEW.into(),
                },
                ws: ws.clone(),
                title,
                goal,
                bot: Some(reviewer_bot_id.clone()),
                node_tag: None,
                project: project_id.clone(),
                branch: None,
                tag_ids: Vec::new(),
                source: (
                    REVIEW_SOURCE_LABEL.into(),
                    steve_types::ItemSourceKind::Workflow,
                ),
                propose: false,
                proposal_prompt: None,
                proposal_draft: None,
                accept_auto: true,
                run_id: cx.run.id.clone(),
            })
            .await
        {
            Ok(id) => id,
            Err(e) => return release_on_err(e),
        };

        if let Err(e) = cx.flow.store().write(|w| {
            Links(w).add(
                &ws,
                &NewLink::new(
                    ObjRef::new("item", &review_item_id),
                    "from",
                    ObjRef::new("flow_run", &cx.run.id),
                    "change_request",
                ),
            )
        }) {
            tracing::warn!(
                review_item_id,
                "failed to link review item to flow_run: {e}"
            );
        }
        if let Err(e) = host.link_item(&ws, &cr_id, &review_item_id, "review").await {
            tracing::warn!(cr_id, review_item_id, "host.link_item failed: {e}");
        }

        let now = cx.now();
        match cx.flow.store().write(|w| {
            let mut repo = ChangeRequests(w);
            let started = repo.mark_review_started(
                &ws,
                &cr_id,
                &head_sha,
                &review_item_id,
                &reviewer_bot_id,
                origin_item_id.as_deref(),
                now,
            )?;
            if started {
                repo.append_timeline(
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Reviewing,
                    "review_started",
                    &format!(
                        "Dispatched independent review to {reviewer_bot_id} via {review_item_id}"
                    ),
                    &json!({
                        "review_item_id": review_item_id,
                        "reviewer_bot_id": reviewer_bot_id,
                        "skill_source": skill.source,
                    }),
                    Some(&head_sha),
                    "steve",
                    now,
                )?;
            }
            Ok::<_, steve_store::StoreError>(started)
        }) {
            Ok(true) => {}
            Ok(false) => {
                action_metric("start_review", "done");
                return NodeOutcome::stop(json!({
                    "decision": "done",
                    "reason": "stale_head",
                    "platform": platform,
                    "cr_id": cr_id,
                }));
            }
            Err(e) => tracing::warn!(cr_id, "mark_review_started failed: {e}"),
        }

        cx.effects.item_id = Some(review_item_id.clone());
        cx.effects.label = Some(format!("评审 {review_item_id}"));
        action_metric("start_review", "started");
        NodeOutcome::next(json!({
            "platform": platform,
            "cr_id": cr_id,
            "repo_id": live.repo_id,
            "number": live.number,
            "title": live.title,
            "url": live.url,
            "head_sha": head_sha,
            "head_branch": live.head_branch,
            "base_branch": live.base_branch,
            "project_id": project_id,
            "is_steve_pr": is_steve_pr,
            "origin_item_id": origin_item_id,
            "review_item_id": review_item_id,
            "reviewer_bot_id": reviewer_bot_id,
        }))
    }
}

/// Action 3: reads review delivery, enforces 3-tier severity rule, posts PR comment, and routes.
pub struct CollectVerdictAction;

#[async_trait]
impl Action for CollectVerdictAction {
    fn name(&self) -> &'static str {
        "change_request.collect_verdict"
    }

    fn validate(&self, _cfg: &Value) -> Result<(), String> {
        Ok(())
    }

    async fn run(&self, cx: &mut RunCx<'_>, _cfg: &Value, input: &Value) -> NodeOutcome {
        let ws = cx.ws().to_string();
        let platform = step_str(cx, input, "start_rev", "platform")
            .or_else(|| step_str(cx, input, "admit", "platform"))
            .unwrap_or("")
            .to_string();
        let cr_id = step_str(cx, input, "start_rev", "cr_id")
            .or_else(|| step_str(cx, input, "admit", "cr_id"))
            .unwrap_or("")
            .to_string();
        let head_sha = step_str(cx, input, "start_rev", "head_sha")
            .or_else(|| step_str(cx, input, "admit", "head_sha"))
            .unwrap_or("")
            .to_string();
        let review_item_id = step_str(cx, input, "start_rev", "review_item_id")
            .unwrap_or("")
            .to_string();
        let reviewer_bot_id = step_str(cx, input, "start_rev", "reviewer_bot_id")
            .unwrap_or("reviewer")
            .to_string();

        let release_on_fail = |msg: String| -> NodeOutcome {
            if !cr_id.is_empty() && !head_sha.is_empty() {
                let now = cx.now();
                let _ = cx.flow.store().write(|w| {
                    ChangeRequests(w).release_in_flight(
                        &ws,
                        &cr_id,
                        &head_sha,
                        ChangeRequestStage::WaitingCi,
                        Some(&msg),
                        now,
                    )
                });
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::WaitingCi,
                    "collect_verdict_failed",
                    &msg,
                    &json!({}),
                    Some(&head_sha),
                    now,
                );
            }
            action_metric("collect_verdict", "failed");
            NodeOutcome::Fail(msg)
        };

        let state_row = match cx.flow.store().read(|r| ChangeRequests(r).get(&ws, &cr_id)) {
            Ok(r) => r,
            Err(e) => return release_on_fail(e.to_string()),
        };
        if state_row.as_ref().is_some_and(|s| {
            is_terminal_stage(s.stage) || (!head_sha.is_empty() && s.head_sha != head_sha)
        }) {
            action_metric("collect_verdict", "done");
            return next_with_branch(
                json!({ "decision": "done", "reason": "stale_head", "platform": platform, "cr_id": cr_id }),
                "done",
            );
        }
        let round = state_row.as_ref().map_or(0, |s| s.rework_rounds);

        let host = match cx.flow.change_request_hosts.get(&platform) {
            Ok(h) => h,
            Err(e) => return release_on_fail(e.to_string()),
        };
        let live = match host.get_live_cr(&ws, &cr_id).await {
            Ok(v) => v,
            Err(e) => return release_on_fail(e.to_string()),
        };
        if live.state != "open" || live.merged {
            let stage = if live.merged {
                ChangeRequestStage::Merged
            } else {
                ChangeRequestStage::Closed
            };
            let _ = cx
                .flow
                .store()
                .write(|w| ChangeRequests(w).mark_terminal(&ws, &cr_id, stage, cx.now()));
            action_metric("collect_verdict", "done");
            return next_with_branch(
                json!({ "decision": "done", "platform": platform, "cr_id": cr_id }),
                "done",
            );
        }
        if live.head_sha != head_sha {
            let msg = format!(
                "review completed on stale head {head_sha}, live head moved to {}",
                live.head_sha
            );
            let released = cx
                .flow
                .store()
                .write(|w| {
                    ChangeRequests(w).release_in_flight(
                        &ws,
                        &cr_id,
                        &head_sha,
                        ChangeRequestStage::WaitingCi,
                        None,
                        cx.now(),
                    )
                })
                .unwrap_or(false);
            if released {
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::WaitingCi,
                    "review_stale",
                    &msg,
                    &json!({ "reviewed": head_sha, "live": live.head_sha }),
                    Some(&live.head_sha),
                    cx.now(),
                );
            }
            action_metric("collect_verdict", "done");
            return next_with_branch(
                json!({ "decision": "done", "reason": "stale_head", "platform": platform, "cr_id": cr_id }),
                "done",
            );
        }

        let linked = match host.find_linked_item(&ws, &cr_id).await {
            Ok(v) => v,
            Err(e) => return release_on_fail(e.to_string()),
        };
        let is_steve_pr = !live.is_fork
            && linked
                .as_ref()
                .is_some_and(LinkedItemInfo::is_trusted_for_automation);

        let item = match cx.flow.core.item_info(&ws, &review_item_id).await {
            Ok(Some(i)) => i,
            Ok(None) => {
                let err = format!("review item {review_item_id} missing");
                let updated = cx
                    .flow
                    .store()
                    .write(|w| {
                        ChangeRequests(w).release_in_flight(
                            &ws,
                            &cr_id,
                            &head_sha,
                            ChangeRequestStage::Escalated,
                            Some(&err),
                            cx.now(),
                        )
                    })
                    .unwrap_or(false);
                if !updated {
                    action_metric("collect_verdict", "done");
                    return next_with_branch(
                        json!({ "decision": "done", "reason": "stale_head", "platform": platform, "cr_id": cr_id }),
                        "done",
                    );
                }
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Escalated,
                    "review_failed",
                    &err,
                    &json!({}),
                    Some(&head_sha),
                    cx.now(),
                );
                action_metric("collect_verdict", "escalate");
                return next_with_branch(
                    json!({
                        "decision": "escalate",
                        "reason": err,
                        "platform": platform,
                        "cr_id": cr_id,
                        "head_sha": head_sha,
                    }),
                    "escalate",
                );
            }
            Err(e) => return release_on_fail(e),
        };

        if item.outcome.as_deref() != Some("completed") {
            let err = format!(
                "review item {review_item_id} did not complete successfully (phase={}, outcome={:?})",
                item.phase, item.outcome
            );
            let updated = cx
                .flow
                .store()
                .write(|w| {
                    ChangeRequests(w).release_in_flight(
                        &ws,
                        &cr_id,
                        &head_sha,
                        ChangeRequestStage::Escalated,
                        Some(&err),
                        cx.now(),
                    )
                })
                .unwrap_or(false);
            if !updated {
                action_metric("collect_verdict", "done");
                return next_with_branch(
                    json!({ "decision": "done", "reason": "stale_head", "platform": platform, "cr_id": cr_id }),
                    "done",
                );
            }
            append_timeline_quiet(
                cx,
                &ws,
                &cr_id,
                ChangeRequestStage::Escalated,
                "review_failed",
                &err,
                &json!({ "review_item_id": review_item_id }),
                Some(&head_sha),
                cx.now(),
            );
            action_metric("collect_verdict", "escalate");
            return next_with_branch(
                json!({
                    "decision": "escalate",
                    "reason": err,
                    "platform": platform,
                    "cr_id": cr_id,
                    "head_sha": head_sha,
                }),
                "escalate",
            );
        }

        let verdict: ReviewVerdict = match parse_verdict(
            item.delivery_result.as_ref(),
            item.delivery_summary.as_deref(),
            &head_sha,
        ) {
            Ok(v) => v,
            Err(err) => {
                let msg = err.to_string();
                let updated = cx
                    .flow
                    .store()
                    .write(|w| {
                        ChangeRequests(w).release_in_flight(
                            &ws,
                            &cr_id,
                            &head_sha,
                            ChangeRequestStage::Escalated,
                            Some(&msg),
                            cx.now(),
                        )
                    })
                    .unwrap_or(false);
                if !updated {
                    action_metric("collect_verdict", "done");
                    return next_with_branch(
                        json!({ "decision": "done", "reason": "stale_head", "platform": platform, "cr_id": cr_id }),
                        "done",
                    );
                }
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Escalated,
                    "review_invalid_verdict",
                    &msg,
                    &json!({ "review_item_id": review_item_id }),
                    Some(&head_sha),
                    cx.now(),
                );
                action_metric("collect_verdict", "escalate");
                return next_with_branch(
                    json!({
                        "decision": "escalate",
                        "reason": msg,
                        "platform": platform,
                        "cr_id": cr_id,
                        "head_sha": head_sha,
                    }),
                    "escalate",
                );
            }
        };

        let now = cx.now();
        match cx
            .flow
            .store()
            .write(|w| ChangeRequests(w).mark_head_reviewed(&ws, &cr_id, &head_sha, &verdict, now))
        {
            Ok(true) => {}
            Ok(false) => {
                action_metric("collect_verdict", "done");
                return next_with_branch(
                    json!({ "decision": "done", "reason": "stale_head", "platform": platform, "cr_id": cr_id }),
                    "done",
                );
            }
            Err(e) => return release_on_fail(e.to_string()),
        }

        let comment_body = format_pr_comment(
            live.number,
            &head_sha,
            &reviewer_bot_id,
            round,
            is_steve_pr,
            &verdict,
        );
        let posted = match host.post_comment(&ws, &cr_id, &comment_body).await {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("failed to post review comment: {e}");
                let updated = cx
                    .flow
                    .store()
                    .write(|w| {
                        ChangeRequests(w).set_stage_if_head(
                            &ws,
                            &cr_id,
                            &head_sha,
                            ChangeRequestStage::Escalated,
                            None,
                            Some(Some(&msg)),
                            cx.now(),
                        )
                    })
                    .unwrap_or(false);
                if !updated {
                    action_metric("collect_verdict", "done");
                    return next_with_branch(
                        json!({ "decision": "done", "reason": "stale_head", "platform": platform, "cr_id": cr_id }),
                        "done",
                    );
                }
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Escalated,
                    "comment_post_failed",
                    &msg,
                    &json!({}),
                    Some(&head_sha),
                    cx.now(),
                );
                action_metric("collect_verdict", "escalate");
                return next_with_branch(
                    json!({
                        "decision": "escalate",
                        "reason": msg,
                        "platform": platform,
                        "cr_id": cr_id,
                        "head_sha": head_sha,
                    }),
                    "escalate",
                );
            }
        };

        append_timeline_quiet(
            cx,
            &ws,
            &cr_id,
            ChangeRequestStage::Reviewing,
            "review_comment_posted",
            &format!("Posted review comment ({})", posted.url),
            &json!({
                "comment_id": posted.id,
                "comment_url": posted.url,
                "blocking_count": verdict.blocking_findings().count(),
                "should_fix_count": verdict.should_fix_findings().count(),
                "followup_count": verdict.followup_findings().count(),
            }),
            Some(&head_sha),
            cx.now(),
        );

        let verdict_json = serde_json::to_value(&verdict).unwrap_or(Value::Null);
        if !is_steve_pr {
            let updated = cx
                .flow
                .store()
                .write(|w| {
                    ChangeRequests(w).set_stage_if_head(
                        &ws,
                        &cr_id,
                        &head_sha,
                        ChangeRequestStage::Commented,
                        None,
                        None,
                        cx.now(),
                    )
                })
                .unwrap_or(false);
            if updated {
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Commented,
                    "external_pr_comment_only",
                    "External non-Steve PR reviewed and commented only (never auto-merged or reworked)",
                    &json!({ "comment_url": posted.url }),
                    Some(&head_sha),
                    cx.now(),
                );
            }
            action_metric("collect_verdict", "comment_only");
            return next_with_branch(
                json!({
                    "decision": "comment_only",
                    "platform": platform,
                    "cr_id": cr_id,
                    "head_sha": head_sha,
                    "comment_url": posted.url,
                    "verdict": verdict_json,
                }),
                "done",
            );
        }

        if verdict.has_blocking() {
            action_metric("collect_verdict", "rework");
            next_with_branch(
                json!({
                    "decision": "rework",
                    "platform": platform,
                    "cr_id": cr_id,
                    "head_sha": head_sha,
                    "comment_url": posted.url,
                    "verdict": verdict_json,
                }),
                "rework",
            )
        } else {
            action_metric("collect_verdict", "approve_merge");
            next_with_branch(
                json!({
                    "decision": "approve_merge",
                    "platform": platform,
                    "cr_id": cr_id,
                    "head_sha": head_sha,
                    "comment_url": posted.url,
                    "verdict": verdict_json,
                }),
                "approve_merge",
            )
        }
    }
}

/// Action 4: runs the 4 deterministic merge gates, updates behind branch if needed, merges with
/// head lock (`sha`), and opens follow-up items for `followup` findings.
pub struct MergeAction;

#[async_trait]
impl Action for MergeAction {
    fn name(&self) -> &'static str {
        "change_request.merge"
    }

    fn validate(&self, _cfg: &Value) -> Result<(), String> {
        Ok(())
    }

    async fn run(&self, cx: &mut RunCx<'_>, _cfg: &Value, input: &Value) -> NodeOutcome {
        let t0 = Instant::now();
        let ws = cx.ws().to_string();
        let platform = step_str(cx, input, "collect", "platform")
            .or_else(|| step_str(cx, input, "admit", "platform"))
            .unwrap_or("")
            .to_string();
        let cr_id = step_str(cx, input, "collect", "cr_id")
            .or_else(|| step_str(cx, input, "admit", "cr_id"))
            .unwrap_or("")
            .to_string();
        let reviewed_head = step_str(cx, input, "collect", "head_sha")
            .or_else(|| step_str(cx, input, "start_rev", "head_sha"))
            .unwrap_or("")
            .to_string();

        let state_row = match cx.flow.store().read(|r| ChangeRequests(r).get(&ws, &cr_id)) {
            Ok(Some(row)) => row,
            Ok(None) => {
                return NodeOutcome::Fail(format!("missing change request state for {cr_id}"));
            }
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        if is_terminal_stage(state_row.stage) {
            action_metric("merge", "done");
            return next_with_branch(json!({ "outcome": "done" }), "done");
        }
        if state_row.head_sha != reviewed_head {
            action_metric("merge", "done");
            return next_with_branch(
                json!({ "outcome": "done", "reason": "stale_head", "platform": platform, "cr_id": cr_id }),
                "done",
            );
        }

        let host = match cx.flow.change_request_hosts.get(&platform) {
            Ok(h) => h,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };

        let cfg = match host.repo_config(&ws, &state_row.repo_id).await {
            Ok(c) => c,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        if !cfg.enabled || !cfg.auto_review_merge {
            let msg = "auto_review_merge switch disabled before merge";
            let updated = cx
                .flow
                .store()
                .write(|w| {
                    ChangeRequests(w).set_stage_if_head(
                        &ws,
                        &cr_id,
                        &reviewed_head,
                        ChangeRequestStage::WaitingCi,
                        None,
                        None,
                        cx.now(),
                    )
                })
                .unwrap_or(false);
            if updated {
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::WaitingCi,
                    "paused_by_switch",
                    msg,
                    &json!({}),
                    Some(&reviewed_head),
                    cx.now(),
                );
            }
            action_metric("merge", "done");
            return next_with_branch(
                json!({ "outcome": "done", "reason": msg, "platform": platform, "cr_id": cr_id }),
                "done",
            );
        }

        // Gate 1: Reviewed commit == current live head, open, non-draft, targeting default branch,
        // non-fork trusted Steve PR, with matching non-blocking ReviewVerdict.
        let live = match host.get_live_cr(&ws, &cr_id).await {
            Ok(v) => v,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        if live.state != "open" || live.merged {
            let stage = if live.merged {
                ChangeRequestStage::Merged
            } else {
                ChangeRequestStage::Closed
            };
            let _ = cx
                .flow
                .store()
                .write(|w| ChangeRequests(w).mark_terminal(&ws, &cr_id, stage, cx.now()));
            action_metric("merge", "done");
            return next_with_branch(json!({ "outcome": "done" }), "done");
        }
        if live.head_sha != reviewed_head {
            action_metric("merge", "done");
            return next_with_branch(
                json!({ "outcome": "done", "reason": "stale_head", "platform": platform, "cr_id": cr_id }),
                "done",
            );
        }

        // Verify origin exists & PR is not an untrusted fork / free-text ref link.
        let linked = match host.find_linked_item(&ws, &cr_id).await {
            Ok(v) => v,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        let Some(linked) = (!live.is_fork)
            .then_some(linked)
            .flatten()
            .filter(LinkedItemInfo::is_trusted_for_automation)
        else {
            let msg = "refusing auto-merge on non-Steve, fork, or untrusted-link PR";
            let _ = cx.flow.store().write(|w| {
                ChangeRequests(w).set_stage_if_head(
                    &ws,
                    &cr_id,
                    &reviewed_head,
                    ChangeRequestStage::Commented,
                    None,
                    Some(Some(msg)),
                    cx.now(),
                )
            });
            action_metric("merge", "done");
            return next_with_branch(
                json!({ "outcome": "done", "reason": msg, "platform": platform, "cr_id": cr_id }),
                "done",
            );
        };

        let verdict_ok = state_row
            .last_verdict
            .as_ref()
            .is_some_and(|v| v.head_sha == reviewed_head && !v.has_blocking());
        if live.is_draft
            || live.base_branch != live.default_branch
            || state_row.reviewed_head_sha.as_deref() != Some(reviewed_head.as_str())
            || !verdict_ok
        {
            let detail = format!(
                "gate1(head_match) failed: draft={}, base={} default={}, live_head={}, reviewed_head={:?}, verdict_ok={verdict_ok}",
                live.is_draft,
                live.base_branch,
                live.default_branch,
                live.head_sha,
                state_row.reviewed_head_sha
            );
            append_timeline_quiet(
                cx,
                &ws,
                &cr_id,
                ChangeRequestStage::Escalated,
                "merge_gate_blocked",
                &detail,
                &json!({ "gate": "head_match" }),
                Some(&live.head_sha),
                cx.now(),
            );
            gate_metric("head_match", "blocked");
            action_metric("merge", "escalate");
            return next_with_branch(
                json!({ "outcome": "escalate", "reason": detail, "platform": platform, "cr_id": cr_id, "head_sha": live.head_sha }),
                "escalate",
            );
        }
        gate_metric("head_match", "passed");

        // Gate 2: Current head CI is green (plus optional required_checks).
        if live.ci_state != "passed" || live.required_check_detail.is_some() {
            let detail = live
                .required_check_detail
                .clone()
                .unwrap_or_else(|| format!("head CI state is `{}`", live.ci_state));
            append_timeline_quiet(
                cx,
                &ws,
                &cr_id,
                ChangeRequestStage::Escalated,
                "merge_gate_blocked",
                &format!("gate2(head_ci) failed: {detail}"),
                &json!({ "gate": "head_ci", "ci_state": live.ci_state }),
                Some(&live.head_sha),
                cx.now(),
            );
            gate_metric("head_ci", "blocked");
            action_metric("merge", "escalate");
            return next_with_branch(
                json!({ "outcome": "escalate", "reason": detail, "platform": platform, "cr_id": cr_id, "head_sha": live.head_sha }),
                "escalate",
            );
        }
        gate_metric("head_ci", "passed");

        // Gate 3: Target branch (main) CI is healthy.
        let main_ci = match host
            .get_target_branch_ci(&ws, &live.repo_id, &live.base_branch)
            .await
        {
            Ok(c) => c,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        if !main_ci.healthy {
            let detail = format!(
                "gate3(target_branch_ci) unhealthy on `{}` ({}): {}",
                main_ci.branch, main_ci.state, main_ci.detail
            );
            append_timeline_quiet(
                cx,
                &ws,
                &cr_id,
                ChangeRequestStage::Escalated,
                "merge_gate_blocked",
                &detail,
                &json!({ "gate": "target_branch_ci", "branch": main_ci.branch, "state": main_ci.state }),
                Some(&live.head_sha),
                cx.now(),
            );
            gate_metric("target_branch_ci", "blocked");
            action_metric("merge", "escalate");
            return next_with_branch(
                json!({ "outcome": "escalate", "reason": detail, "platform": platform, "cr_id": cr_id, "head_sha": live.head_sha }),
                "escalate",
            );
        }
        gate_metric("target_branch_ci", "passed");

        // Gate 4 + Behind check.
        let comp = match host
            .compare_with_target(&ws, &live.repo_id, &live.base_branch, &reviewed_head)
            .await
        {
            Ok(c) => c,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };

        let project_id = linked
            .project_id
            .clone()
            .or(live.project_id.clone())
            .or(cfg.project_id.clone());
        let rules = match load_merged_pre_merge_checks(
            cx,
            host.as_ref(),
            &ws,
            &live.repo_id,
            &live.base_branch,
            project_id.as_deref(),
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                let detail = e.to_string();
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Escalated,
                    "merge_gate_blocked",
                    &detail,
                    &json!({ "gate": "pre_merge_checks" }),
                    Some(&live.head_sha),
                    cx.now(),
                );
                gate_metric("pre_merge_checks", "failed");
                action_metric("merge", "escalate");
                return next_with_branch(
                    json!({ "outcome": "escalate", "reason": detail, "platform": platform, "cr_id": cr_id, "head_sha": live.head_sha }),
                    "escalate",
                );
            }
        };
        let check_results = match evaluate_pre_merge_checks(
            host.as_ref(),
            &ws,
            &live.repo_id,
            &live.base_branch,
            &reviewed_head,
            &comp.changed_files,
            &rules,
        )
        .await
        {
            Ok(r) => r,
            Err(e) => {
                let detail = format!("gate4 pre-merge evaluation failed: {e}");
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Escalated,
                    "merge_gate_blocked",
                    &detail,
                    &json!({ "gate": "pre_merge_checks" }),
                    Some(&reviewed_head),
                    cx.now(),
                );
                gate_metric("pre_merge_checks", "failed");
                action_metric("merge", "escalate");
                return next_with_branch(
                    json!({ "outcome": "escalate", "reason": detail, "platform": platform, "cr_id": cr_id, "head_sha": reviewed_head }),
                    "escalate",
                );
            }
        };
        if let Some(failed) = check_results.into_iter().find(|r| !r.passed) {
            append_timeline_quiet(
                cx,
                &ws,
                &cr_id,
                if failed.blocking_rework {
                    ChangeRequestStage::Reworking
                } else {
                    ChangeRequestStage::Escalated
                },
                "merge_gate_blocked",
                &format!("gate4({}) failed: {}", failed.name, failed.detail),
                &json!({ "gate": "pre_merge_checks", "check": failed.name, "blocking_rework": failed.blocking_rework }),
                Some(&reviewed_head),
                cx.now(),
            );
            let branch = if failed.blocking_rework {
                "rework"
            } else {
                "escalate"
            };
            gate_metric("pre_merge_checks", "blocked");
            action_metric("merge", branch);
            return next_with_branch(
                json!({
                    "outcome": branch,
                    "reason": failed.detail,
                    "platform": platform,
                    "cr_id": cr_id,
                    "head_sha": reviewed_head,
                }),
                branch,
            );
        }
        gate_metric("pre_merge_checks", "passed");

        // If PR branch is behind target branch (`main`), update branch first and wait for refreshed CI.
        if comp.behind_by > 0 {
            let upd = match host.update_branch(&ws, &cr_id, &reviewed_head).await {
                Ok(u) => u,
                Err(e) => {
                    let msg = format!("update-branch failed: {e}");
                    append_timeline_quiet(
                        cx,
                        &ws,
                        &cr_id,
                        ChangeRequestStage::Escalated,
                        "branch_update_failed",
                        &msg,
                        &json!({ "behind_by": comp.behind_by }),
                        Some(&reviewed_head),
                        cx.now(),
                    );
                    action_metric("merge", "escalate");
                    return next_with_branch(
                        json!({ "outcome": "escalate", "reason": msg, "platform": platform, "cr_id": cr_id, "head_sha": reviewed_head }),
                        "escalate",
                    );
                }
            };
            if !upd.updated {
                let msg = format!("update-branch did not advance PR: {}", upd.message);
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Escalated,
                    "branch_update_failed",
                    &msg,
                    &json!({ "behind_by": comp.behind_by }),
                    Some(&reviewed_head),
                    cx.now(),
                );
                action_metric("merge", "escalate");
                return next_with_branch(
                    json!({ "outcome": "escalate", "reason": msg, "platform": platform, "cr_id": cr_id, "head_sha": reviewed_head }),
                    "escalate",
                );
            }
            let updated = cx
                .flow
                .store()
                .write(|w| {
                    ChangeRequests(w).set_stage_if_head(
                        &ws,
                        &cr_id,
                        &reviewed_head,
                        ChangeRequestStage::UpdatingBranch,
                        None,
                        None,
                        cx.now(),
                    )
                })
                .unwrap_or(false);
            if updated {
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::UpdatingBranch,
                    "branch_updated_waiting_ci",
                    &format!(
                        "PR is {} commit(s) behind `{}`; updated branch and waiting for refreshed CI ({})",
                        comp.behind_by, live.base_branch, upd.message
                    ),
                    &json!({
                        "behind_by": comp.behind_by,
                        "new_head_sha": upd.new_head_sha,
                    }),
                    upd.new_head_sha.as_deref().or(Some(&reviewed_head)),
                    cx.now(),
                );
            }
            return next_with_branch(
                json!({
                    "outcome": "done",
                    "updating_branch": true,
                    "new_head_sha": upd.new_head_sha,
                    "platform": platform,
                    "cr_id": cr_id,
                }),
                "done",
            );
        }

        // All 4 gates green & up-to-date: head-pinned merge commit.
        let outcome = match host
            .merge(
                &ws,
                &cr_id,
                MergeRequest {
                    expected_head_sha: reviewed_head.clone(),
                    method: MergeMethod::Merge,
                    commit_title: Some(format!("Merge PR #{}: {}", live.number, live.title)),
                    commit_message: None,
                },
            )
            .await
        {
            Ok(o) => o,
            Err(e) => {
                let msg = format!("merge failed: {e}");
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Escalated,
                    "merge_failed",
                    &msg,
                    &json!({}),
                    Some(&reviewed_head),
                    cx.now(),
                );
                gate_metric("merge_commit", "failed");
                action_metric("merge", "escalate");
                return next_with_branch(
                    json!({ "outcome": "escalate", "reason": msg, "platform": platform, "cr_id": cr_id, "head_sha": reviewed_head }),
                    "escalate",
                );
            }
        };

        if !outcome.merged {
            let msg = outcome
                .conflict
                .unwrap_or_else(|| "hosting platform refused merge".into());
            append_timeline_quiet(
                cx,
                &ws,
                &cr_id,
                ChangeRequestStage::Escalated,
                "merge_gate_blocked",
                &msg,
                &json!({}),
                Some(&reviewed_head),
                cx.now(),
            );
            gate_metric("merge_commit", "blocked");
            action_metric("merge", "escalate");
            return next_with_branch(
                json!({ "outcome": "escalate", "reason": msg, "platform": platform, "cr_id": cr_id, "head_sha": reviewed_head }),
                "escalate",
            );
        }

        let _ = cx.flow.store().write(|w| {
            ChangeRequests(w).mark_terminal(&ws, &cr_id, ChangeRequestStage::Merged, cx.now())
        });
        append_timeline_quiet(
            cx,
            &ws,
            &cr_id,
            ChangeRequestStage::Merged,
            "merged",
            &format!("Merged PR #{} at commit {reviewed_head}", live.number),
            &json!({ "merge_sha": outcome.sha, "method": "merge" }),
            Some(&reviewed_head),
            cx.now(),
        );

        let followup_items = dispatch_followup_findings(
            cx,
            &ws,
            &cr_id,
            &live,
            &reviewed_head,
            state_row.last_verdict.as_ref(),
            state_row.origin_item_id.as_deref(),
            project_id.as_deref(),
        )
        .await;

        tracing::info!(
            platform = %platform,
            cr_id = %cr_id,
            head_sha = %reviewed_head,
            followups = followup_items.len(),
            duration_ms = t0.elapsed().as_millis() as u64,
            "change_request.merge"
        );

        gate_metric("merge_commit", "passed");
        action_metric("merge", "merged");
        cx.effects.outcome = Some("merged".into());
        cx.effects.label = Some(format!("已合并 PR #{}", live.number));
        next_with_branch(
            json!({
                "outcome": "merged",
                "merge_sha": outcome.sha,
                "followup_items": followup_items,
                "platform": platform,
                "cr_id": cr_id,
            }),
            "done",
        )
    }
}

/// Standalone follow-up dispatcher kept isolated so owner confirmation can swap to `item_proposal` cleanly.
#[allow(clippy::too_many_arguments)]
async fn dispatch_followup_findings(
    cx: &RunCx<'_>,
    ws: &str,
    cr_id: &str,
    live: &LiveChangeRequest,
    reviewed_head: &str,
    verdict: Option<&ReviewVerdict>,
    origin_item_id: Option<&str>,
    project_id: Option<&str>,
) -> Vec<String> {
    let mut followup_items = Vec::new();
    let Some(verdict) = verdict else {
        return followup_items;
    };
    for f in verdict.followup_findings() {
        let goal = format_followup_goal(live, f, origin_item_id);
        let title = format!("Follow-up PR #{}: {}", live.number, f.title)
            .chars()
            .take(80)
            .collect();
        match cx
            .flow
            .core
            .create_item(ItemRequest {
                requester: None,
                requested_by: steve_types::RequestedBy::Automation {
                    source: AUTOMATION_SOURCE_FOLLOWUP.into(),
                },
                ws: ws.to_string(),
                title,
                goal,
                bot: None,
                node_tag: None,
                project: project_id.map(str::to_string),
                branch: None,
                tag_ids: Vec::new(),
                source: (
                    FOLLOWUP_SOURCE_LABEL.into(),
                    steve_types::ItemSourceKind::Workflow,
                ),
                propose: false,
                proposal_prompt: None,
                proposal_draft: None,
                accept_auto: false,
                run_id: cx.run.id.clone(),
            })
            .await
        {
            Ok(item_id) => followup_items.push(item_id),
            Err(e) => {
                tracing::warn!(cr_id, finding = %f.title, "followup item creation failed: {e}");
            }
        }
    }
    if !followup_items.is_empty() {
        append_timeline_quiet(
            cx,
            ws,
            cr_id,
            ChangeRequestStage::Merged,
            "followup_items_created",
            &format!("Created {} follow-up item(s)", followup_items.len()),
            &json!({ "items": followup_items }),
            Some(reviewed_head),
            cx.now(),
        );
    }
    followup_items
}

/// Action 5: dispatches rework (open original item new round, or new linked item if closed) up to
/// 3 rounds; escalates to an owner decision card when exceeding 3 rounds.
pub struct ReworkAction;

#[async_trait]
impl Action for ReworkAction {
    fn name(&self) -> &'static str {
        "change_request.rework"
    }

    fn validate(&self, _cfg: &Value) -> Result<(), String> {
        Ok(())
    }

    async fn run(&self, cx: &mut RunCx<'_>, _cfg: &Value, input: &Value) -> NodeOutcome {
        let ws = cx.ws().to_string();
        let platform = step_str(cx, input, "collect", "platform")
            .or_else(|| step_str(cx, input, "admit", "platform"))
            .unwrap_or("")
            .to_string();
        let cr_id = step_str(cx, input, "collect", "cr_id")
            .or_else(|| step_str(cx, input, "admit", "cr_id"))
            .unwrap_or("")
            .to_string();
        let head_sha = step_str(cx, input, "collect", "head_sha")
            .or_else(|| step_str(cx, input, "merge", "head_sha"))
            .unwrap_or("")
            .to_string();
        let comment_url = step_str(cx, input, "collect", "comment_url")
            .unwrap_or("")
            .to_string();

        let host = match cx.flow.change_request_hosts.get(&platform) {
            Ok(h) => h,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        let live = match host.get_live_cr(&ws, &cr_id).await {
            Ok(v) => v,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        if live.state != "open" || live.merged {
            let stage = if live.merged {
                ChangeRequestStage::Merged
            } else {
                ChangeRequestStage::Closed
            };
            let _ = cx
                .flow
                .store()
                .write(|w| ChangeRequests(w).mark_terminal(&ws, &cr_id, stage, cx.now()));
            action_metric("rework", "done");
            return NodeOutcome::stop(json!({
                "outcome": "done",
                "reason": "not_open",
                "cr_id": cr_id,
            }));
        }
        if !head_sha.is_empty() && live.head_sha != head_sha {
            action_metric("rework", "done");
            return NodeOutcome::stop(json!({
                "outcome": "done",
                "reason": "stale_head",
                "cr_id": cr_id,
            }));
        }
        let linked = match host.find_linked_item(&ws, &cr_id).await {
            Ok(v) => v,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        let Some(linked) = (!live.is_fork)
            .then_some(linked)
            .flatten()
            .filter(LinkedItemInfo::is_trusted_for_automation)
        else {
            return NodeOutcome::Fail(
                "refusing rework dispatch on external, fork, or untrusted PR".into(),
            );
        };

        let state_row = match cx.flow.store().read(|r| ChangeRequests(r).get(&ws, &cr_id)) {
            Ok(r) => r,
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };
        if state_row.as_ref().is_some_and(|s| {
            is_terminal_stage(s.stage) || (!head_sha.is_empty() && s.head_sha != head_sha)
        }) {
            action_metric("rework", "done");
            return NodeOutcome::stop(json!({
                "outcome": "done",
                "reason": "stale_head",
                "cr_id": cr_id,
            }));
        }
        let effective_head = if head_sha.is_empty() {
            live.head_sha.clone()
        } else {
            head_sha.clone()
        };
        let verdict = state_row.as_ref().and_then(|s| s.last_verdict.clone());
        let current_rounds = state_row.as_ref().map_or(0, |s| s.rework_rounds);

        if current_rounds >= MAX_REWORK_ROUNDS {
            let next_attempt = current_rounds.saturating_add(1);
            let msg = format!(
                "PR #{} exceeded max automatic rework rounds ({}/{}); escalating to owner",
                live.number, current_rounds, MAX_REWORK_ROUNDS
            );
            let draft = if let Some(ref v) = verdict {
                format_rework_goal(&live, next_attempt, &comment_url, v)
            } else {
                format!(
                    "PR #{} failed pre-merge gate after round {}:\n{}\n\nDetail: {}",
                    live.number,
                    current_rounds,
                    quote_untrusted(&live.title),
                    input.get("reason").and_then(Value::as_str).unwrap_or(&msg)
                )
            };
            let decision_id = match cx
                .flow
                .core
                .open_escalation_decision(EscalationDecisionRequest {
                    ws: ws.clone(),
                    subject_type: ESCALATION_SUBJECT_TYPE.into(),
                    subject_id: format!("{cr_id}:rework_limit:{effective_head}"),
                    item_id: Some(linked.item_id.clone()),
                    question: format!(
                        "PR #{} 返工已达到 {} 轮上限，需要你介入决定如何处理。",
                        live.number, MAX_REWORK_ROUNDS
                    ),
                    draft,
                    options: vec!["take_over".into(), "close".into()],
                })
                .await
            {
                Ok(id) => id,
                Err(e) => {
                    action_metric("rework", "failed");
                    return NodeOutcome::Fail(format!(
                        "failed to open rework-limit escalation decision: {e}"
                    ));
                }
            };
            let updated = cx
                .flow
                .store()
                .write(|w| {
                    ChangeRequests(w).set_stage_if_head(
                        &ws,
                        &cr_id,
                        &effective_head,
                        ChangeRequestStage::Escalated,
                        None,
                        Some(Some(&msg)),
                        cx.now(),
                    )
                })
                .unwrap_or(false);
            if !updated {
                action_metric("rework", "done");
                return NodeOutcome::stop(json!({
                    "outcome": "done",
                    "reason": "stale_head",
                    "cr_id": cr_id,
                }));
            }
            append_timeline_quiet(
                cx,
                &ws,
                &cr_id,
                ChangeRequestStage::Escalated,
                "escalated_rework_limit",
                &msg,
                &json!({ "round": current_rounds, "next_attempt": next_attempt, "max": MAX_REWORK_ROUNDS, "decision_id": decision_id }),
                Some(&effective_head),
                cx.now(),
            );
            action_metric("rework", "escalated");
            cx.effects.outcome = Some("escalated".into());
            cx.effects.label = Some(format!("PR #{} 返工超限已出卡", live.number));
            return NodeOutcome::next(json!({
                "outcome": "escalated",
                "round": current_rounds,
                "decision_id": decision_id,
                "cr_id": cr_id,
            }));
        }

        let round = match cx.flow.store().write(|w| {
            ChangeRequests(w).increment_rework_round_if_head(&ws, &cr_id, &effective_head, cx.now())
        }) {
            Ok(Some(r)) => r,
            Ok(None) => {
                action_metric("rework", "done");
                return NodeOutcome::stop(json!({
                    "outcome": "done",
                    "reason": "stale_head",
                    "cr_id": cr_id,
                }));
            }
            Err(e) => return NodeOutcome::Fail(e.to_string()),
        };

        let rework_goal = if let Some(reason) = input
            .get("reason")
            .and_then(Value::as_str)
            .filter(|_| input.get("outcome").and_then(Value::as_str) == Some("rework"))
        {
            format!(
                "PR #{} failed deterministic pre-merge check (rework round {}/{}):\n- Title:\n{}\n- URL: {}\n- Branch:\n{}\n- Blocking gate failure: {}\n\nFix this on the same branch and push to re-run CI.",
                live.number,
                round,
                MAX_REWORK_ROUNDS,
                quote_untrusted(&live.title),
                live.url,
                quote_untrusted(&live.head_branch),
                reason
            )
        } else if let Some(ref v) = verdict {
            format_rework_goal(&live, round, &comment_url, v)
        } else {
            format!(
                "PR #{} needs rework (round {}/{}).\n- Title:\n{}\n- Fix on branch:\n{}\n- URL: {}",
                live.number,
                round,
                MAX_REWORK_ROUNDS,
                quote_untrusted(&live.title),
                quote_untrusted(&live.head_branch),
                live.url
            )
        };

        let existing = match cx.flow.core.item_info(&ws, &linked.item_id).await {
            Ok(i) => i,
            Err(e) => return NodeOutcome::Fail(e),
        };

        let supplemented = match existing {
            Some(ref info) if info.phase != "closed" => {
                match cx
                    .flow
                    .core
                    .supplement(&ws, &info.id, &rework_goal, "new")
                    .await
                {
                    Ok(()) => Some(info.id.clone()),
                    Err(crate::ports::SupplementError::ItemClosed(_)) => None,
                    Err(crate::ports::SupplementError::Other(e)) => {
                        action_metric("rework", "failed");
                        return NodeOutcome::Fail(format!(
                            "failed to start rework round on {}: {e}",
                            info.id
                        ));
                    }
                }
            }
            _ => None,
        };
        let rework_item_id = match supplemented {
            Some(id) => id,
            None => {
                let project_id = linked.project_id.clone().or(live.project_id.clone());
                let title = format!("Rework PR #{} (R{}): {}", live.number, round, live.title)
                    .chars()
                    .take(80)
                    .collect();
                let new_id = match cx
                    .flow
                    .core
                    .create_item(ItemRequest {
                        requester: None,
                        requested_by: steve_types::RequestedBy::Automation {
                            source: AUTOMATION_SOURCE_REWORK.into(),
                        },
                        ws: ws.clone(),
                        title,
                        goal: rework_goal,
                        bot: linked.bot_id.clone(),
                        node_tag: None,
                        project: project_id,
                        branch: Some(live.head_branch.clone()),
                        tag_ids: Vec::new(),
                        source: (
                            REWORK_SOURCE_LABEL.into(),
                            steve_types::ItemSourceKind::Workflow,
                        ),
                        propose: false,
                        proposal_prompt: None,
                        proposal_draft: None,
                        accept_auto: false,
                        run_id: cx.run.id.clone(),
                    })
                    .await
                {
                    Ok(id) => id,
                    Err(e) => {
                        action_metric("rework", "failed");
                        return NodeOutcome::Fail(format!("failed to create rework item: {e}"));
                    }
                };
                if let Err(e) = host.link_item(&ws, &cr_id, &new_id, "rework").await {
                    tracing::warn!(cr_id, new_id, "failed to link rework item: {e}");
                }
                new_id
            }
        };

        let updated = cx
            .flow
            .store()
            .write(|w| {
                ChangeRequests(w).set_stage_if_head(
                    &ws,
                    &cr_id,
                    &effective_head,
                    ChangeRequestStage::Reworking,
                    Some(Some(&rework_item_id)),
                    None,
                    cx.now(),
                )
            })
            .unwrap_or(false);
        if updated {
            append_timeline_quiet(
                cx,
                &ws,
                &cr_id,
                ChangeRequestStage::Reworking,
                "rework_dispatched",
                &format!("Dispatched rework round {round}/{MAX_REWORK_ROUNDS} to {rework_item_id}"),
                &json!({
                    "rework_item_id": rework_item_id,
                    "round": round,
                    "branch": live.head_branch,
                }),
                Some(&effective_head),
                cx.now(),
            );
        }

        action_metric("rework", "dispatched");
        cx.effects.item_id = Some(rework_item_id.clone());
        cx.effects.label = Some(format!("返工 {rework_item_id} (R{round})"));
        NodeOutcome::next(json!({
            "outcome": "reworking",
            "round": round,
            "rework_item_id": rework_item_id,
            "cr_id": cr_id,
        }))
    }
}

/// Action 6: escalates gate failures, timeouts, or missing independent reviewers to owner card.
pub struct EscalateAction;

#[async_trait]
impl Action for EscalateAction {
    fn name(&self) -> &'static str {
        "change_request.escalate"
    }

    fn validate(&self, _cfg: &Value) -> Result<(), String> {
        Ok(())
    }

    async fn run(&self, cx: &mut RunCx<'_>, _cfg: &Value, input: &Value) -> NodeOutcome {
        let ws = cx.ws().to_string();
        let platform = step_str(cx, input, "collect", "platform")
            .or_else(|| step_str(cx, input, "start_rev", "platform"))
            .or_else(|| step_str(cx, input, "admit", "platform"))
            .unwrap_or("")
            .to_string();
        let cr_id = step_str(cx, input, "collect", "cr_id")
            .or_else(|| step_str(cx, input, "start_rev", "cr_id"))
            .or_else(|| step_str(cx, input, "admit", "cr_id"))
            .unwrap_or("")
            .to_string();
        let head_sha = step_str(cx, input, "collect", "head_sha")
            .or_else(|| step_str(cx, input, "start_rev", "head_sha"))
            .or_else(|| step_str(cx, input, "admit", "head_sha"))
            .unwrap_or("")
            .to_string();
        let review_item_id = step_str(cx, input, "start_rev", "review_item_id")
            .unwrap_or("")
            .to_string();
        let reason = input
            .get("reason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if !review_item_id.is_empty() {
                    format!(
                        "Independent review item {review_item_id} timed out waiting for completion"
                    )
                } else {
                    "Automated change-request pipeline requires manual attention.".into()
                }
            });
        let origin_item_id = step_str(cx, input, "admit", "origin_item_id")
            .or_else(|| step_str(cx, input, "start_rev", "origin_item_id"))
            .map(str::to_string);

        if !cr_id.is_empty() {
            if let Ok(Some(row)) = cx.flow.store().read(|r| ChangeRequests(r).get(&ws, &cr_id))
                && (is_terminal_stage(row.stage)
                    || (!head_sha.is_empty() && row.head_sha != head_sha))
            {
                action_metric("escalate", "done");
                return NodeOutcome::stop(json!({
                    "outcome": "done",
                    "reason": "stale_head",
                    "cr_id": cr_id,
                }));
            }
            if !platform.is_empty()
                && let Ok(host) = cx.flow.change_request_hosts.get(&platform)
                && let Ok(live) = host.get_live_cr(&ws, &cr_id).await
            {
                if live.state != "open" || live.merged {
                    let stage = if live.merged {
                        ChangeRequestStage::Merged
                    } else {
                        ChangeRequestStage::Closed
                    };
                    let _ = cx
                        .flow
                        .store()
                        .write(|w| ChangeRequests(w).mark_terminal(&ws, &cr_id, stage, cx.now()));
                    action_metric("escalate", "done");
                    return NodeOutcome::stop(json!({
                        "outcome": "done",
                        "reason": "not_open",
                        "cr_id": cr_id,
                    }));
                }
                if !head_sha.is_empty() && live.head_sha != head_sha {
                    action_metric("escalate", "done");
                    return NodeOutcome::stop(json!({
                        "outcome": "done",
                        "reason": "stale_head",
                        "cr_id": cr_id,
                    }));
                }
            }
        }

        let subject_id = if head_sha.is_empty() {
            cr_id.clone()
        } else {
            format!("{cr_id}:{head_sha}")
        };
        let decision_id = match cx
            .flow
            .core
            .open_escalation_decision(EscalationDecisionRequest {
                ws: ws.clone(),
                subject_type: ESCALATION_SUBJECT_TYPE.into(),
                subject_id,
                item_id: origin_item_id,
                question: format!("变更请求自动流程需要确认：{reason}"),
                draft: reason.clone(),
                options: vec!["retry".into(), "close".into()],
            })
            .await
        {
            Ok(id) => id,
            Err(e) => {
                action_metric("escalate", "failed");
                return NodeOutcome::Fail(format!("failed to open escalation decision: {e}"));
            }
        };

        if !cr_id.is_empty() {
            let now = cx.now();
            let updated = cx
                .flow
                .store()
                .write(|w| {
                    let mut repo = ChangeRequests(w);
                    if !head_sha.is_empty() {
                        if repo.release_in_flight(
                            &ws,
                            &cr_id,
                            &head_sha,
                            ChangeRequestStage::Escalated,
                            Some(&reason),
                            now,
                        )? {
                            return Ok(true);
                        }
                        repo.set_stage_if_head(
                            &ws,
                            &cr_id,
                            &head_sha,
                            ChangeRequestStage::Escalated,
                            None,
                            Some(Some(&reason)),
                            now,
                        )
                    } else if let Some(cur) = repo.get(&ws, &cr_id)?
                        && !is_terminal_stage(cur.stage)
                    {
                        repo.set_stage_if_head(
                            &ws,
                            &cr_id,
                            &cur.head_sha,
                            ChangeRequestStage::Escalated,
                            None,
                            Some(Some(&reason)),
                            now,
                        )
                    } else {
                        Ok(false)
                    }
                })
                .unwrap_or(false);
            if updated {
                append_timeline_quiet(
                    cx,
                    &ws,
                    &cr_id,
                    ChangeRequestStage::Escalated,
                    "escalated",
                    &reason,
                    &json!({ "decision_id": decision_id }),
                    (!head_sha.is_empty()).then_some(head_sha.as_str()),
                    now,
                );
            }
        }

        action_metric("escalate", "escalated");
        cx.effects.outcome = Some("escalated".into());
        cx.effects.label = Some("已升级给主人".into());
        NodeOutcome::next(json!({
            "outcome": "escalated",
            "reason": reason,
            "decision_id": decision_id,
            "cr_id": cr_id,
        }))
    }
}
