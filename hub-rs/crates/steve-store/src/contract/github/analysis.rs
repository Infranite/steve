//! Shared structured projection & invalidation helpers for GitHub analysis reports.

use std::collections::BTreeSet;

use sea_query::{Expr, ExprTrait, Query};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use steve_types::{
    AnalysisPublishState, AnalysisReportKind, DecisionStatus, DomainEvent, ItemAnalysisReport,
    WorkEvent,
};

use super::repo::{RepoRow, effect_of, issue_by_number, pr_by_number, repo_get};
use crate::contract::Q;
use crate::{Read, Result, W};

pub const ANALYSIS_RESULT_PREDICATE: &str = "github_analysis";
pub const ANALYSIS_APPROVAL_ACTOR: &str = "github_analysis";
pub const COMMENT_SUBJECT_TYPE: &str = "gh_comment";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisSubject {
    pub kind: AnalysisReportKind,
    pub repo_id: String,
    pub number: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
}

pub fn decode_analysis_result_props(
    props: Value,
) -> std::result::Result<(AnalysisSubject, String), serde_json::Error> {
    let subject = serde_json::from_value(props["subject"].clone())?;
    let report = props["report"].as_str().unwrap_or("").to_owned();
    Ok((subject, report))
}

pub fn analysis_decision_subject_prefix(item: &str, subject: &AnalysisSubject) -> String {
    match subject.kind {
        AnalysisReportKind::PrReview => format!(
            "automation:{item}:{}:{}:",
            subject.head.as_deref().unwrap_or(""),
            subject.base.as_deref().unwrap_or("")
        ),
        AnalysisReportKind::IssueTriage => format!("automation:{item}:issue:"),
    }
}

pub fn analysis_decision_matches_subject(
    d: &crate::Decision,
    item: &str,
    subject: &AnalysisSubject,
) -> bool {
    let prefix = analysis_decision_subject_prefix(item, subject);
    matches!(
        &d.source_revision,
        Some(crate::DecisionSource::Revision { revision }) if revision.starts_with(&prefix)
    )
}

pub fn analysis_local_target(
    c: &mut impl Read,
    ws: &str,
    subject: &AnalysisSubject,
) -> Result<Option<(RepoRow, String)>> {
    let Some(repo) = repo_get(c, &subject.repo_id)?.filter(|r| r.workspace_id == ws && r.enabled)
    else {
        return Ok(None);
    };
    let id = match subject.kind {
        AnalysisReportKind::PrReview => pr_by_number(c, &repo.id, subject.number)?
            .filter(|pr| {
                pr.state == "open"
                    && !pr.draft
                    && Some(pr.head_sha.as_str()) == subject.head.as_deref()
            })
            .map(|p| p.id),
        AnalysisReportKind::IssueTriage => issue_by_number(c, &repo.id, subject.number)?
            .filter(|i| i.state == "open")
            .map(|i| i.id),
    };
    Ok(id.map(|id| (repo, id)))
}

fn effect_publish_state(raw: &str) -> AnalysisPublishState {
    match raw {
        "pending" => AnalysisPublishState::Pending,
        "running" => AnalysisPublishState::Running,
        "done" => AnalysisPublishState::Done,
        "failed" => AnalysisPublishState::Failed,
        "unknown" => AnalysisPublishState::Unknown,
        other => {
            tracing::warn!(state = %other, "unexpected gh_effects state on github_analysis decision");
            AnalysisPublishState::Unknown
        }
    }
}

pub fn analysis_report_view(
    c: &mut impl Read,
    ws: &str,
    item: &str,
    event_id: Option<&str>,
) -> Result<Option<ItemAnalysisReport>> {
    let latest_raw = crate::link_repo::item_props_latest(c, ws, item, ANALYSIS_RESULT_PREDICATE)?;
    let latest = match latest_raw {
        Some(v) => Some(decode_analysis_result_props(v)?),
        None => None,
    };
    let result = match event_id {
        Some(ev) => match crate::link_repo::item_props_for_object(
            c,
            ws,
            item,
            ANALYSIS_RESULT_PREDICATE,
            "event",
            ev,
        )? {
            Some(v) => Some(decode_analysis_result_props(v)?),
            None => None,
        },
        None => latest.clone(),
    };
    let Some((subject, _)) = result else {
        return Ok(None);
    };
    let is_latest = latest.as_ref().is_some_and(|(l, _)| *l == subject);
    let decisions = crate::decision_repo::all_for_item_actor(
        c,
        ws,
        item,
        COMMENT_SUBJECT_TYPE,
        ANALYSIS_APPROVAL_ACTOR,
    )?;
    if let Some(d) = decisions
        .into_iter()
        .find(|d| analysis_decision_matches_subject(d, item, &subject))
    {
        let effect = effect_of(c, &d.id)?;
        let state = if d.result["choice"] == "no" {
            AnalysisPublishState::Declined
        } else if let Some(e) = &effect {
            effect_publish_state(e.state.as_str())
        } else if matches!(
            d.status,
            DecisionStatus::Superseded | DecisionStatus::Expired
        ) {
            AnalysisPublishState::Stale
        } else if d.status == DecisionStatus::Open {
            if is_latest && analysis_local_target(c, ws, &subject)?.is_some() {
                AnalysisPublishState::Approval
            } else {
                AnalysisPublishState::Stale
            }
        } else {
            AnalysisPublishState::Closed
        };
        return Ok(Some(ItemAnalysisReport {
            kind: subject.kind,
            state,
            error: effect.as_ref().and_then(|e| e.last_error.clone()),
            url: effect
                .as_ref()
                .and_then(|e| e.result["url"].as_str().map(str::to_owned)),
        }));
    }
    let state = if is_latest && analysis_local_target(c, ws, &subject)?.is_some() {
        AnalysisPublishState::Available
    } else {
        AnalysisPublishState::Stale
    };
    Ok(Some(ItemAnalysisReport {
        kind: subject.kind,
        state,
        error: None,
        url: None,
    }))
}

pub fn emit_analysis_item_for_decision(w: &mut W<'_>, decision_id: &str) -> Result<()> {
    let Some(d) = crate::decision_repo::get(w, decision_id)? else {
        return Ok(());
    };
    if d.subject_type == COMMENT_SUBJECT_TYPE
        && d.requested_by == ANALYSIS_APPROVAL_ACTOR
        && let Some(item_id) = d.item_id
    {
        w.emit(DomainEvent::from(WorkEvent::Item {
            ws: d.workspace_id.into(),
            id: item_id.into(),
        }));
    }
    Ok(())
}

pub fn emit_analysis_items_for_decisions(w: &mut W<'_>, decision_ids: &[String]) -> Result<()> {
    for id in decision_ids {
        emit_analysis_item_for_decision(w, id)?;
    }
    Ok(())
}

fn emit_matching_analysis_items(
    w: &mut W<'_>,
    ws: &str,
    mut matches: impl FnMut(&AnalysisSubject) -> bool,
) -> Result<()> {
    let rows: Vec<(String, Value)> = w.all(
        Query::select()
            .columns(["subject_id", "props"])
            .from("links")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("subject_type").eq("item"))
            .and_where(Expr::col("predicate").eq(ANALYSIS_RESULT_PREDICATE)),
        |r| Ok((r.get(0)?, r.get::<crate::contract::Json<Value>>(1)?.0)),
    )?;
    let mut emitted = BTreeSet::new();
    for (item_id, props) in rows {
        if emitted.contains(&item_id) {
            continue;
        }
        let Ok((subject, _)) = decode_analysis_result_props(props) else {
            continue;
        };
        if matches(&subject) {
            emitted.insert(item_id);
        }
    }
    for id in emitted {
        w.emit(DomainEvent::from(WorkEvent::Item {
            ws: ws.into(),
            id: id.into(),
        }));
    }
    Ok(())
}

pub fn emit_analysis_items_for_target(
    w: &mut W<'_>,
    ws: &str,
    repo_id: &str,
    kind: AnalysisReportKind,
    number: i64,
) -> Result<()> {
    emit_matching_analysis_items(w, ws, |subject| {
        subject.repo_id == repo_id && subject.kind == kind && subject.number == number
    })
}

pub fn emit_analysis_items_for_repo(w: &mut W<'_>, ws: &str, repo_id: &str) -> Result<()> {
    emit_matching_analysis_items(w, ws, |subject| subject.repo_id == repo_id)
}
