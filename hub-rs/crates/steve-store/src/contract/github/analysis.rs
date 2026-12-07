//! Shared structured projection & invalidation helpers for GitHub analysis reports.

use std::collections::{BTreeSet, HashMap};

use sea_query::{Expr, ExprTrait, JoinType, Order, Query, SelectStatement, WindowStatement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_types::{
    AnalysisPublishState, AnalysisReportKind, DecisionStatus, DomainEvent, ItemAnalysisReport,
    WorkEvent,
};

use super::repo::{
    EffectRow, RepoRow, effect_of, effects_of_decisions, enabled_repo_ids, issue_by_number,
    open_issue_numbers, pr_by_number, pr_heads_for_numbers, repo_get,
};
use crate::base::{
    ObjRef,
    links::{Links, NewLink},
};
use crate::contract::Q;
use crate::{Read, Result, W};

pub const ANALYSIS_RESULT_PREDICATE: &str = "github_analysis";
pub const ANALYSIS_TARGET_PREDICATE: &str = "github_analysis_target";
pub const ANALYSIS_REPO_PREDICATE: &str = "github_analysis_repo";
pub const PR_CARRIER_PREDICATE: &str = "github_pr_review_carrier";
pub const PR_TARGET_OBJECT_KIND: &str = "gh_pr_review";
pub const ISSUE_TARGET_OBJECT_KIND: &str = "gh_issue_triage";
pub const REPO_TARGET_OBJECT_KIND: &str = "gh_repo";
pub const ANALYSIS_APPROVAL_ACTOR: &str = "github_analysis";
/// `subject_type` of “may this bot post this comment” (subject = the `ghp_…` or `ghi_…`).
pub const COMMENT_SUBJECT_TYPE: &str = "gh_comment";

/// SQL `EXISTS` predicate matching `items` rows (aliased or named as `item_alias`) that carry a
/// structured `github_analysis` report link in the same workspace.
///
/// Matches the leading primary-key prefix `(workspace_id, subject_type, subject_id, predicate)`
/// of `links`. Uses literal `SELECT 1` (`Expr::cust("1")`) instead of a bound integer parameter
/// so Postgres does not infer `$n` as `text`.
pub(crate) fn has_analysis_report_link(item_alias: &'static str) -> Expr {
    Expr::exists(
        Query::select()
            .expr(Expr::cust("1"))
            .from_as("links", "al")
            .and_where(Expr::col(("al", "workspace_id")).equals((item_alias, "workspace_id")))
            .and_where(Expr::col(("al", "subject_type")).eq("item"))
            .and_where(Expr::col(("al", "subject_id")).equals((item_alias, "id")))
            .and_where(Expr::col(("al", "predicate")).eq(ANALYSIS_RESULT_PREDICATE))
            .take(),
    )
}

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

pub fn target_object_kind(kind: AnalysisReportKind) -> &'static str {
    match kind {
        AnalysisReportKind::PrReview => PR_TARGET_OBJECT_KIND,
        AnalysisReportKind::IssueTriage => ISSUE_TARGET_OBJECT_KIND,
    }
}

pub fn target_object_id(repo_id: &str, number: i64) -> String {
    format!("{repo_id}:{number}")
}

/// Persists a `github_analysis` report link alongside its indexed target and repository lookup
/// links, and emits [`WorkEvent::Item`] when newly inserted.
pub fn add_analysis_link(
    w: &mut W<'_>,
    ws: &str,
    item_id: &str,
    event_id: &str,
    subject: &AnalysisSubject,
    report: &str,
) -> Result<bool> {
    let item = ObjRef::new("item", item_id);
    let mut main = NewLink::new(
        item.clone(),
        ANALYSIS_RESULT_PREDICATE,
        ObjRef::new("event", event_id),
        "github",
    );
    main.props = json!({ "subject": subject, "report": report });
    let inserted = Links(w).add(ws, &main)?;

    Links(w).add(
        ws,
        &NewLink::new(
            item.clone(),
            ANALYSIS_TARGET_PREDICATE,
            ObjRef::new(
                target_object_kind(subject.kind),
                &target_object_id(&subject.repo_id, subject.number),
            ),
            "github",
        ),
    )?;
    Links(w).add(
        ws,
        &NewLink::new(
            item,
            ANALYSIS_REPO_PREDICATE,
            ObjRef::new(REPO_TARGET_OBJECT_KIND, &subject.repo_id),
            "github",
        ),
    )?;
    if inserted {
        w.emit(DomainEvent::from(WorkEvent::Item {
            ws: ws.into(),
            id: item_id.into(),
        }));
    }
    Ok(inserted)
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

fn decision_needs_target_check(d: Option<&crate::Decision>, effect: Option<&EffectRow>) -> bool {
    match d {
        None => true,
        Some(d) => {
            d.result["choice"] != "no" && effect.is_none() && d.status == DecisionStatus::Open
        }
    }
}

fn derive_report_state(
    subject: &AnalysisSubject,
    is_latest: bool,
    decision: Option<&crate::Decision>,
    effect: Option<&EffectRow>,
    target_alive: bool,
) -> ItemAnalysisReport {
    if let Some(d) = decision {
        let state = if d.result["choice"] == "no" {
            AnalysisPublishState::Declined
        } else if let Some(e) = effect {
            effect_publish_state(e.state.as_str())
        } else if matches!(
            d.status,
            DecisionStatus::Superseded | DecisionStatus::Expired
        ) {
            AnalysisPublishState::Stale
        } else if d.status == DecisionStatus::Open {
            if is_latest && target_alive {
                AnalysisPublishState::Approval
            } else {
                AnalysisPublishState::Stale
            }
        } else {
            AnalysisPublishState::Closed
        };
        return ItemAnalysisReport {
            kind: subject.kind,
            state,
            error: effect.and_then(|e| e.last_error.clone()),
            url: effect.and_then(|e| e.result["url"].as_str().map(str::to_owned)),
        };
    }
    let state = if is_latest && target_alive {
        AnalysisPublishState::Available
    } else {
        AnalysisPublishState::Stale
    };
    ItemAnalysisReport {
        kind: subject.kind,
        state,
        error: None,
        url: None,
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
    let matched = decisions
        .into_iter()
        .find(|d| analysis_decision_matches_subject(d, item, &subject));
    let effect = matched
        .as_ref()
        .map(|d| effect_of(c, &d.id))
        .transpose()?
        .flatten();
    let target_alive =
        if is_latest && decision_needs_target_check(matched.as_ref(), effect.as_ref()) {
            analysis_local_target(c, ws, &subject)?.is_some()
        } else {
            false
        };
    Ok(Some(derive_report_state(
        &subject,
        is_latest,
        matched.as_ref(),
        effect.as_ref(),
        target_alive,
    )))
}

struct RawSubjectText(Option<String>);

impl crate::contract::backend::FromCol for RawSubjectText {
    fn from_col(c: crate::contract::backend::Col<'_>) -> Result<Self> {
        match c {
            crate::contract::backend::Col::Text(v) => Ok(Self(Some(v.to_owned()))),
            _ => Ok(Self(None)),
        }
    }
}

fn latest_analysis_subjects_query(
    dialect: crate::contract::backend::Dialect,
    ws: &str,
    item_ids: &[&str],
) -> SelectStatement {
    let tie = dialect.insertion_order(Some("links"));
    let window = WindowStatement::partition_by("subject_id")
        .order_by("created", Order::Desc)
        .order_by_expr(tie.clone(), Order::Desc)
        .take();
    let ranked = Query::select()
        .expr_as(tie, "link_order")
        .expr_window_as(Expr::cust("ROW_NUMBER()"), window, "rn")
        .from("links")
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("subject_type").eq("item"))
        .and_where(Expr::col("subject_id").is_in(item_ids.iter().copied()))
        .and_where(Expr::col("predicate").eq(ANALYSIS_RESULT_PREDICATE))
        .take();
    let props = Expr::col(("l", "props"));
    let subj_expr: Expr = Expr::case(
        dialect.json_valid(props.clone()),
        dialect.json_field(props, "subject"),
    )
    .into();
    Query::select()
        .column(("l", "subject_id"))
        .expr(subj_expr)
        .from_subquery(ranked, "ranked")
        .join_as(
            JoinType::InnerJoin,
            "links",
            "l",
            dialect
                .insertion_order(Some("l"))
                .eq(Expr::col(("ranked", "link_order"))),
        )
        .and_where(Expr::col(("ranked", "rn")).eq(1_i64))
        .take()
}

/// Batch-hydrates latest `ItemAnalysisReport` projections for `(ws, item_id)` pairs in O(1)
/// queries per workspace chunk, selecting only `$.subject` from each item's latest link `props`.
pub fn analysis_report_views_batch(
    c: &mut impl Read,
    ws_items: &[(&str, &str)],
) -> Result<HashMap<(String, String), ItemAnalysisReport>> {
    let mut out = HashMap::new();
    if ws_items.is_empty() {
        return Ok(out);
    }
    let mut by_ws: HashMap<&str, Vec<&str>> = HashMap::new();
    for &(ws, item) in ws_items {
        by_ws.entry(ws).or_default().push(item);
    }
    for (ws, mut items) in by_ws {
        items.sort_unstable();
        items.dedup();
        for chunk in items.chunks(crate::views::CHUNK) {
            let query = latest_analysis_subjects_query(c.db().dialect(), ws, chunk);
            let link_rows: Vec<(String, Option<String>)> =
                c.all(&query, |r| Ok((r.get(0)?, r.get::<RawSubjectText>(1)?.0)))?;
            let mut subjects: HashMap<String, AnalysisSubject> = HashMap::new();
            for (item_id, raw_subj) in link_rows {
                let Some(raw) = raw_subj else {
                    tracing::warn!(
                        item = %item_id,
                        "ignoring github_analysis link with invalid props or non-object $.subject"
                    );
                    continue;
                };
                match serde_json::from_str::<AnalysisSubject>(&raw) {
                    Ok(subject) => {
                        subjects.insert(item_id, subject);
                    }
                    Err(_) => {
                        tracing::warn!(item = %item_id, "ignoring github_analysis link with invalid $.subject");
                    }
                }
            }
            if subjects.is_empty() {
                continue;
            }

            let valid_ids: Vec<&str> = subjects.keys().map(String::as_str).collect();
            let all_decisions = crate::decision_repo::all_for_items_actor(
                c,
                ws,
                &valid_ids,
                COMMENT_SUBJECT_TYPE,
                ANALYSIS_APPROVAL_ACTOR,
            )?;
            let mut matched_decisions: HashMap<String, crate::Decision> = HashMap::new();
            for d in all_decisions {
                let Some(item_id) = d.item_id.as_deref() else {
                    continue;
                };
                if matched_decisions.contains_key(item_id) {
                    continue;
                }
                if let Some(subject) = subjects.get(item_id)
                    && analysis_decision_matches_subject(&d, item_id, subject)
                {
                    matched_decisions.insert(item_id.to_owned(), d);
                }
            }

            let decision_ids: Vec<&str> =
                matched_decisions.values().map(|d| d.id.as_str()).collect();
            let effects_by_dec: HashMap<String, EffectRow> =
                effects_of_decisions(c, &decision_ids)?
                    .into_iter()
                    .map(|e| (e.decision_id.clone(), e))
                    .collect();

            let mut need_repos = BTreeSet::new();
            let mut need_pr_nums = BTreeSet::new();
            let mut need_issue_nums = BTreeSet::new();
            for (item_id, subject) in &subjects {
                let d = matched_decisions.get(item_id);
                let eff = d.and_then(|dec| effects_by_dec.get(&dec.id));
                if decision_needs_target_check(d, eff) {
                    need_repos.insert(subject.repo_id.as_str());
                    match subject.kind {
                        AnalysisReportKind::PrReview => {
                            need_pr_nums.insert(subject.number);
                        }
                        AnalysisReportKind::IssueTriage => {
                            need_issue_nums.insert(subject.number);
                        }
                    }
                }
            }

            let repo_vec: Vec<&str> = need_repos.into_iter().collect();
            let enabled = enabled_repo_ids(c, ws, &repo_vec)?;
            let enabled_vec: Vec<&str> = enabled.iter().map(String::as_str).collect();
            let pr_vec: Vec<i64> = need_pr_nums.into_iter().collect();
            let issue_vec: Vec<i64> = need_issue_nums.into_iter().collect();
            let pr_heads = pr_heads_for_numbers(c, &enabled_vec, &pr_vec)?;
            let open_issues = open_issue_numbers(c, &enabled_vec, &issue_vec)?;

            for (item_id, subject) in subjects {
                let d = matched_decisions.get(&item_id);
                let eff = d.and_then(|dec| effects_by_dec.get(&dec.id));
                let target_alive =
                    if decision_needs_target_check(d, eff) && enabled.contains(&subject.repo_id) {
                        let key = (subject.repo_id.clone(), subject.number);
                        match subject.kind {
                            AnalysisReportKind::PrReview => pr_heads
                                .get(&key)
                                .and_then(|opt| opt.as_deref())
                                .is_some_and(|head| Some(head) == subject.head.as_deref()),
                            AnalysisReportKind::IssueTriage => open_issues.contains(&key),
                        }
                    } else {
                        false
                    };
                let report = derive_report_state(&subject, true, d, eff, target_alive);
                out.insert((ws.to_owned(), item_id), report);
            }
        }
    }
    Ok(out)
}

pub fn emit_analysis_item_if_comment_decision(w: &mut W<'_>, d: &crate::Decision) {
    if d.subject_type == COMMENT_SUBJECT_TYPE
        && d.requested_by == ANALYSIS_APPROVAL_ACTOR
        && let Some(item_id) = d.item_id.as_ref()
    {
        w.emit(DomainEvent::from(WorkEvent::Item {
            ws: d.workspace_id.as_str().into(),
            id: item_id.as_str().into(),
        }));
    }
}

pub fn emit_analysis_item_for_decision(w: &mut W<'_>, decision_id: &str) -> Result<()> {
    let Some(d) = crate::decision_repo::get(w, decision_id)? else {
        return Ok(());
    };
    emit_analysis_item_if_comment_decision(w, &d);
    Ok(())
}

pub fn emit_analysis_items_for_decisions(w: &mut W<'_>, decision_ids: &[String]) -> Result<()> {
    for id in decision_ids {
        emit_analysis_item_for_decision(w, id)?;
    }
    Ok(())
}

fn object_links_query(ws: &str, object_type: &str, object_id: &str) -> SelectStatement {
    // Projecting `created` prevents SQLite from treating `sqlite_autoindex_links_1` as a covering index.
    Query::select()
        .columns(["subject_type", "subject_id", "predicate", "created"])
        .from("links")
        .and_where(Expr::col("workspace_id").eq(ws))
        .and_where(Expr::col("object_type").eq(object_type))
        .and_where(Expr::col("object_id").eq(object_id))
        .take()
}

fn target_links_query(
    ws: &str,
    repo_id: &str,
    kind: AnalysisReportKind,
    number: i64,
) -> SelectStatement {
    object_links_query(
        ws,
        target_object_kind(kind),
        &target_object_id(repo_id, number),
    )
}

fn repo_links_query(ws: &str, repo_id: &str) -> SelectStatement {
    object_links_query(ws, REPO_TARGET_OBJECT_KIND, repo_id)
}

#[cfg(feature = "testkit")]
pub fn analysis_lookup_queries_sql() -> Result<Vec<(&'static str, String)>> {
    let d = crate::contract::backend::Dialect::Sqlite;
    Ok(vec![
        (
            "emit_analysis_items_for_target_pr",
            d.render(&target_links_query(
                "ws",
                "repo",
                AnalysisReportKind::PrReview,
                1,
            ))?
            .0,
        ),
        (
            "emit_analysis_items_for_target_issue",
            d.render(&target_links_query(
                "ws",
                "repo",
                AnalysisReportKind::IssueTriage,
                1,
            ))?
            .0,
        ),
        (
            "emit_analysis_items_for_repo",
            d.render(&repo_links_query("ws", "repo"))?.0,
        ),
    ])
}

#[cfg(feature = "testkit")]
pub fn latest_analysis_subjects_query_sql(item_count: usize) -> Result<String> {
    let ids: Vec<String> = (0..item_count).map(|i| format!("it_{i}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let d = crate::contract::backend::Dialect::Sqlite;
    Ok(d.render(&latest_analysis_subjects_query(d, "ws", &refs))?.0)
}

pub fn emit_analysis_items_for_target(
    w: &mut W<'_>,
    ws: &str,
    repo_id: &str,
    kind: AnalysisReportKind,
    number: i64,
) -> Result<()> {
    let query = target_links_query(ws, repo_id, kind, number);
    let rows: Vec<(String, String, String)> = w.all(&query, |r| {
        let _: i64 = r.get(3)?;
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })?;
    let ids: BTreeSet<String> = rows
        .into_iter()
        .filter(|(stype, _, pred)| stype == "item" && pred == ANALYSIS_TARGET_PREDICATE)
        .map(|(_, id, _)| id)
        .collect();
    for id in ids {
        w.emit(DomainEvent::from(WorkEvent::Item {
            ws: ws.into(),
            id: id.into(),
        }));
    }
    Ok(())
}

pub fn emit_analysis_items_for_repo(w: &mut W<'_>, ws: &str, repo_id: &str) -> Result<()> {
    let query = repo_links_query(ws, repo_id);
    let rows: Vec<(String, String, String)> = w.all(&query, |r| {
        let _: i64 = r.get(3)?;
        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    })?;
    let emitted: BTreeSet<String> = rows
        .into_iter()
        .filter(|(stype, _, pred)| stype == "item" && pred == ANALYSIS_REPO_PREDICATE)
        .map(|(_, id, _)| id)
        .collect();
    for id in emitted {
        w.emit(DomainEvent::from(WorkEvent::Item {
            ws: ws.into(),
            id: id.into(),
        }));
    }
    Ok(())
}
