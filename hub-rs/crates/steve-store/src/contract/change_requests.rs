//! Persistent pipeline state and timeline for platform-neutral change-request automation.

use std::str::FromStr;

use sea_query::{Expr, ExprTrait, OnConflict, Order, Query};
use serde_json::Value;
use steve_types::{
    ChangeRequestPipelineView, ChangeRequestStage, ChangeRequestTimelineEntry, RawJson,
    ReviewVerdict,
};

use crate::{Read, Result, StoreError, W, uid};

/// Persisted state row for one tracked change request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRequestStateRow {
    pub cr_id: String,
    pub workspace_id: String,
    pub platform: String,
    pub repo_id: String,
    pub number: i64,
    pub stage: ChangeRequestStage,
    pub head_sha: String,
    pub reviewed_head_sha: Option<String>,
    pub in_flight_head_sha: Option<String>,
    pub review_item_id: Option<String>,
    pub reviewer_bot_id: Option<String>,
    pub origin_item_id: Option<String>,
    pub active_rework_item_id: Option<String>,
    pub rework_rounds: u32,
    pub last_verdict: Option<ReviewVerdict>,
    pub last_error: Option<String>,
    pub updated: i64,
}

impl ChangeRequestStateRow {
    pub fn to_pipeline_view(&self, max_rework_rounds: u32) -> ChangeRequestPipelineView {
        ChangeRequestPipelineView {
            cr_id: self.cr_id.clone(),
            platform: self.platform.clone(),
            stage: self.stage,
            head_sha: self.head_sha.clone(),
            reviewed_head_sha: self.reviewed_head_sha.clone(),
            review_item_id: self.review_item_id.clone(),
            reviewer_bot_id: self.reviewer_bot_id.clone(),
            origin_item_id: self.origin_item_id.clone(),
            active_rework_item_id: self.active_rework_item_id.clone(),
            rework_rounds: self.rework_rounds,
            max_rework_rounds,
            last_error: self.last_error.clone(),
            updated: self.updated,
        }
    }
}

/// Atomic head claim result preventing duplicate review runs on the same commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadClaimOutcome {
    Claimed,
    AlreadyReviewed,
    InFlight,
    Terminal,
}

impl HeadClaimOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claimed => "claimed",
            Self::AlreadyReviewed => "already_reviewed",
            Self::InFlight => "in_flight",
            Self::Terminal => "terminal",
        }
    }
}

pub const fn is_terminal_stage(stage: ChangeRequestStage) -> bool {
    matches!(
        stage,
        ChangeRequestStage::Merged | ChangeRequestStage::Closed
    )
}

fn emit_cr_event(w: &mut W<'_>, ws: &str, platform: &str, cr_id: &str) {
    if platform == "github" {
        w.emit(steve_types::DomainEvent::from(
            steve_types::IntegrationsEvent::Gh {
                id: cr_id.to_owned(),
                ws: ws.into(),
            },
        ));
    }
}

pub struct ChangeRequests<'a, C>(pub &'a mut C);

const STATE_COLS: [&str; 17] = [
    "cr_id",
    "workspace_id",
    "platform",
    "repo_id",
    "number",
    "stage",
    "head_sha",
    "reviewed_head_sha",
    "in_flight_head_sha",
    "review_item_id",
    "reviewer_bot_id",
    "origin_item_id",
    "active_rework_item_id",
    "rework_rounds",
    "last_verdict",
    "last_error",
    "updated",
];

fn decode_stage(raw: &str) -> Result<ChangeRequestStage> {
    ChangeRequestStage::from_str(raw)
        .map_err(|_| StoreError::Storage(format!("corrupt change_request stage: {raw}")))
}

fn state_from_row(r: &crate::contract::Row<'_>) -> Result<ChangeRequestStateRow> {
    let raw_stage: String = r.get(5)?;
    let stage = decode_stage(&raw_stage)?;
    let raw_verdict: Option<String> = r.get(14)?;
    let last_verdict = raw_verdict
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(serde_json::from_str::<ReviewVerdict>)
        .transpose()
        .map_err(|e| StoreError::Storage(format!("corrupt change_request verdict JSON: {e}")))?;
    let raw_rounds: i64 = r.get(13)?;
    let rework_rounds = u32::try_from(raw_rounds).map_err(|_| {
        StoreError::Storage(format!(
            "corrupt change_request rework_rounds: {raw_rounds}"
        ))
    })?;
    Ok(ChangeRequestStateRow {
        cr_id: r.get(0)?,
        workspace_id: r.get(1)?,
        platform: r.get(2)?,
        repo_id: r.get(3)?,
        number: r.get(4)?,
        stage,
        head_sha: r.get(6)?,
        reviewed_head_sha: r.get(7)?,
        in_flight_head_sha: r.get(8)?,
        review_item_id: r.get(9)?,
        reviewer_bot_id: r.get(10)?,
        origin_item_id: r.get(11)?,
        active_rework_item_id: r.get(12)?,
        rework_rounds,
        last_verdict,
        last_error: r.get(15)?,
        updated: r.get(16)?,
    })
}

fn timeline_from_row(r: &crate::contract::Row<'_>) -> Result<ChangeRequestTimelineEntry> {
    let raw_stage: String = r.get(3)?;
    let stage = decode_stage(&raw_stage)?;
    let raw_detail: String = r.get(6)?;
    let trimmed = raw_detail.trim();
    let detail = RawJson::from_str(if trimmed.is_empty() { "{}" } else { trimmed })
        .map_err(|e| StoreError::Storage(format!("corrupt change_request timeline detail: {e}")))?;
    Ok(ChangeRequestTimelineEntry {
        id: r.get(0)?,
        cr_id: r.get(1)?,
        stage,
        event_code: r.get(4)?,
        summary: r.get(5)?,
        detail,
        head_sha: r.get(7)?,
        actor: r.get(8)?,
        created: r.get(9)?,
    })
}

impl<C: Read> ChangeRequests<'_, C> {
    pub fn get(&mut self, ws: &str, cr_id: &str) -> Result<Option<ChangeRequestStateRow>> {
        self.0.one(
            Query::select()
                .columns(STATE_COLS)
                .from("change_request_states")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id)),
            state_from_row,
        )
    }

    pub fn is_review_item(&mut self, ws: &str, item_id: &str) -> Result<bool> {
        Ok(self
            .0
            .one(
                Query::select()
                    .column("cr_id")
                    .from("change_request_states")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("review_item_id").eq(item_id))
                    .limit(1),
                |r| r.get::<String>(0),
            )?
            .is_some())
    }

    pub fn list_for_repo(&mut self, ws: &str, repo_id: &str) -> Result<Vec<ChangeRequestStateRow>> {
        self.0.all(
            Query::select()
                .columns(STATE_COLS)
                .from("change_request_states")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("repo_id").eq(repo_id))
                .order_by("updated", Order::Desc),
            state_from_row,
        )
    }

    pub fn list_for_ws(&mut self, ws: &str) -> Result<Vec<ChangeRequestStateRow>> {
        self.0.all(
            Query::select()
                .columns(STATE_COLS)
                .from("change_request_states")
                .and_where(Expr::col("workspace_id").eq(ws))
                .order_by("updated", Order::Desc),
            state_from_row,
        )
    }

    pub fn timeline(&mut self, ws: &str, cr_id: &str) -> Result<Vec<ChangeRequestTimelineEntry>> {
        self.0.all(
            Query::select()
                .columns([
                    "id",
                    "cr_id",
                    "workspace_id",
                    "stage",
                    "event_code",
                    "summary",
                    "detail",
                    "head_sha",
                    "actor",
                    "created",
                ])
                .from("change_request_timeline")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id))
                .order_by("created", Order::Asc)
                .order_by("id", Order::Asc),
            timeline_from_row,
        )
    }
}

impl ChangeRequests<'_, W<'_>> {
    fn record_claim_metric(platform: &str, outcome: HeadClaimOutcome) {
        metrics::counter!(
            "steve_change_request_head_claims_total",
            "platform" => platform.to_string(),
            "outcome" => outcome.as_str()
        )
        .increment(1);
    }

    /// Atomically claims `head_sha` for review on `cr_id`, ensuring at-most-once execution per
    /// `(cr_id, head_sha)`.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_head_for_review(
        &mut self,
        ws: &str,
        platform: &str,
        repo_id: &str,
        cr_id: &str,
        number: i64,
        head_sha: &str,
        origin_item_id: Option<&str>,
        now: i64,
    ) -> Result<HeadClaimOutcome> {
        if self.get(ws, cr_id)?.is_none() {
            let inserted = self.0.exec(
                Query::insert()
                    .into_table("change_request_states")
                    .columns([
                        "cr_id",
                        "workspace_id",
                        "platform",
                        "repo_id",
                        "number",
                        "stage",
                        "head_sha",
                        "in_flight_head_sha",
                        "origin_item_id",
                        "rework_rounds",
                        "updated",
                    ])
                    .values_panic([
                        cr_id.into(),
                        ws.into(),
                        platform.into(),
                        repo_id.into(),
                        number.into(),
                        ChangeRequestStage::Reviewing.as_str().into(),
                        head_sha.into(),
                        head_sha.into(),
                        origin_item_id.map(str::to_string).into(),
                        0_i64.into(),
                        now.into(),
                    ])
                    .on_conflict(
                        OnConflict::columns(["workspace_id", "cr_id"])
                            .do_nothing()
                            .to_owned(),
                    ),
            )?;
            if inserted == 1 {
                emit_cr_event(self.0, ws, platform, cr_id);
                Self::record_claim_metric(platform, HeadClaimOutcome::Claimed);
                return Ok(HeadClaimOutcome::Claimed);
            }
        }

        let Some(cur) = self.get(ws, cr_id)? else {
            return Err(StoreError::NotFound("change_request_state_not_found"));
        };
        if is_terminal_stage(cur.stage) {
            Self::record_claim_metric(platform, HeadClaimOutcome::Terminal);
            return Ok(HeadClaimOutcome::Terminal);
        }
        if cur.reviewed_head_sha.as_deref() == Some(head_sha) {
            Self::record_claim_metric(platform, HeadClaimOutcome::AlreadyReviewed);
            return Ok(HeadClaimOutcome::AlreadyReviewed);
        }
        if cur.in_flight_head_sha.as_deref() == Some(head_sha) {
            Self::record_claim_metric(platform, HeadClaimOutcome::InFlight);
            return Ok(HeadClaimOutcome::InFlight);
        }
        let origin = origin_item_id.map(str::to_string);
        let updated = self.0.exec(
            Query::update()
                .table("change_request_states")
                .value("stage", ChangeRequestStage::Reviewing.as_str())
                .value("head_sha", head_sha)
                .value("in_flight_head_sha", Some(head_sha.to_string()))
                .value("review_item_id", Option::<String>::None)
                .value("reviewer_bot_id", Option::<String>::None)
                .value("active_rework_item_id", Option::<String>::None)
                .value("origin_item_id", origin)
                .value("last_error", Option::<String>::None)
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str()))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Closed.as_str()))
                .and_where(
                    Expr::col("reviewed_head_sha")
                        .is_null()
                        .or(Expr::col("reviewed_head_sha").ne(head_sha)),
                )
                .and_where(
                    Expr::col("in_flight_head_sha")
                        .is_null()
                        .or(Expr::col("in_flight_head_sha").ne(head_sha)),
                ),
        )?;
        if updated == 1 {
            emit_cr_event(self.0, ws, platform, cr_id);
            Self::record_claim_metric(platform, HeadClaimOutcome::Claimed);
            return Ok(HeadClaimOutcome::Claimed);
        }
        let outcome = match self.get(ws, cr_id)? {
            Some(ref after) if is_terminal_stage(after.stage) => HeadClaimOutcome::Terminal,
            Some(ref after) if after.reviewed_head_sha.as_deref() == Some(head_sha) => {
                HeadClaimOutcome::AlreadyReviewed
            }
            _ => HeadClaimOutcome::InFlight,
        };
        Self::record_claim_metric(platform, outcome);
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mark_review_started(
        &mut self,
        ws: &str,
        cr_id: &str,
        expected_head_sha: &str,
        review_item_id: &str,
        reviewer_bot_id: &str,
        origin_item_id: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        let Some(cur) = self.get(ws, cr_id)? else {
            return Err(StoreError::NotFound("change_request_state_not_found"));
        };
        if is_terminal_stage(cur.stage)
            || cur.in_flight_head_sha.as_deref() != Some(expected_head_sha)
        {
            return Ok(false);
        }
        let origin = origin_item_id.map(str::to_string);
        let updated = self.0.exec(
            Query::update()
                .table("change_request_states")
                .value("stage", ChangeRequestStage::Reviewing.as_str())
                .value("review_item_id", Some(review_item_id.to_string()))
                .value("reviewer_bot_id", Some(reviewer_bot_id.to_string()))
                .value("origin_item_id", origin)
                .value("last_error", Option::<String>::None)
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id))
                .and_where(Expr::col("in_flight_head_sha").eq(expected_head_sha))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str()))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Closed.as_str())),
        )?;
        if updated == 1 {
            emit_cr_event(self.0, ws, &cur.platform, cr_id);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn mark_head_reviewed(
        &mut self,
        ws: &str,
        cr_id: &str,
        head_sha: &str,
        verdict: &ReviewVerdict,
        now: i64,
    ) -> Result<bool> {
        let Some(cur) = self.get(ws, cr_id)? else {
            return Ok(false);
        };
        if is_terminal_stage(cur.stage)
            || cur.head_sha != head_sha
            || cur.in_flight_head_sha.as_deref() != Some(head_sha)
        {
            return Ok(false);
        }
        let verdict_json = serde_json::to_string(verdict)?;
        let updated = self.0.exec(
            Query::update()
                .table("change_request_states")
                .value("reviewed_head_sha", Some(head_sha.to_string()))
                .value("in_flight_head_sha", Option::<String>::None)
                .value("last_verdict", Some(verdict_json))
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id))
                .and_where(Expr::col("head_sha").eq(head_sha))
                .and_where(Expr::col("in_flight_head_sha").eq(head_sha))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str()))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Closed.as_str())),
        )?;
        if updated == 1 {
            emit_cr_event(self.0, ws, &cur.platform, cr_id);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn release_in_flight(
        &mut self,
        ws: &str,
        cr_id: &str,
        head_sha: &str,
        stage: ChangeRequestStage,
        last_error: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        let Some(cur) = self.get(ws, cr_id)? else {
            return Ok(false);
        };
        if is_terminal_stage(cur.stage) || cur.in_flight_head_sha.as_deref() != Some(head_sha) {
            return Ok(false);
        }
        let updated = self.0.exec(
            Query::update()
                .table("change_request_states")
                .value("stage", stage.as_str())
                .value("in_flight_head_sha", Option::<String>::None)
                .value("last_error", last_error.map(str::to_string))
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id))
                .and_where(Expr::col("in_flight_head_sha").eq(head_sha))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str()))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Closed.as_str())),
        )?;
        if updated == 1 {
            emit_cr_event(self.0, ws, &cur.platform, cr_id);
            return Ok(true);
        }
        Ok(false)
    }

    /// Resets pipeline stage to [`ChangeRequestStage::WaitingCi`] when a new head commit arrives.
    /// Returns `true` when `new_head_sha` differs from the stored head (or row was newly inserted).
    #[allow(clippy::too_many_arguments)]
    pub fn reset_for_new_head(
        &mut self,
        ws: &str,
        platform: &str,
        repo_id: &str,
        cr_id: &str,
        number: i64,
        new_head_sha: &str,
        origin_item_id: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        if self.get(ws, cr_id)?.is_none() {
            let inserted = self.0.exec(
                Query::insert()
                    .into_table("change_request_states")
                    .columns([
                        "cr_id",
                        "workspace_id",
                        "platform",
                        "repo_id",
                        "number",
                        "stage",
                        "head_sha",
                        "origin_item_id",
                        "rework_rounds",
                        "updated",
                    ])
                    .values_panic([
                        cr_id.into(),
                        ws.into(),
                        platform.into(),
                        repo_id.into(),
                        number.into(),
                        ChangeRequestStage::WaitingCi.as_str().into(),
                        new_head_sha.into(),
                        origin_item_id.map(str::to_string).into(),
                        0_i64.into(),
                        now.into(),
                    ])
                    .on_conflict(
                        OnConflict::columns(["workspace_id", "cr_id"])
                            .do_nothing()
                            .to_owned(),
                    ),
            )?;
            if inserted == 1 {
                emit_cr_event(self.0, ws, platform, cr_id);
                return Ok(true);
            }
        }

        let Some(cur) = self.get(ws, cr_id)? else {
            return Err(StoreError::NotFound("change_request_state_not_found"));
        };
        if cur.head_sha == new_head_sha || is_terminal_stage(cur.stage) {
            return Ok(false);
        }
        let origin = origin_item_id.map(str::to_string);
        let updated = self.0.exec(
            Query::update()
                .table("change_request_states")
                .value("stage", ChangeRequestStage::WaitingCi.as_str())
                .value("head_sha", new_head_sha)
                .value("in_flight_head_sha", Option::<String>::None)
                .value("review_item_id", Option::<String>::None)
                .value("reviewer_bot_id", Option::<String>::None)
                .value("active_rework_item_id", Option::<String>::None)
                .value("origin_item_id", origin)
                .value("last_error", Option::<String>::None)
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id))
                .and_where(Expr::col("head_sha").ne(new_head_sha))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str()))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Closed.as_str())),
        )?;
        if updated == 1 {
            emit_cr_event(self.0, ws, &cur.platform, cr_id);
            return Ok(true);
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn ensure_waiting_ci(
        &mut self,
        ws: &str,
        platform: &str,
        repo_id: &str,
        cr_id: &str,
        number: i64,
        head_sha: &str,
        origin_item_id: Option<&str>,
        now: i64,
    ) -> Result<()> {
        if let Some(cur) = self.get(ws, cr_id)? {
            if is_terminal_stage(cur.stage) {
                return Ok(());
            }
            let origin = origin_item_id.map(str::to_string);
            let updated = self.0.exec(
                Query::update()
                    .table("change_request_states")
                    .value("origin_item_id", origin)
                    .value("updated", now)
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("cr_id").eq(cr_id))
                    .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str()))
                    .and_where(Expr::col("stage").ne(ChangeRequestStage::Closed.as_str())),
            )?;
            if updated == 1 {
                emit_cr_event(self.0, ws, &cur.platform, cr_id);
            }
            return Ok(());
        }
        let _ = self.reset_for_new_head(
            ws,
            platform,
            repo_id,
            cr_id,
            number,
            head_sha,
            origin_item_id,
            now,
        )?;
        Ok(())
    }

    /// Resets an escalated/errored CR back to `waiting_ci` so the next green CI pass (or poll)
    /// can trigger a fresh bounded review cycle.
    pub fn reset_to_waiting_ci(&mut self, ws: &str, cr_id: &str, now: i64) -> Result<()> {
        let Some(cur) = self.get(ws, cr_id)? else {
            return Err(StoreError::NotFound("change_request_state_not_found"));
        };
        if is_terminal_stage(cur.stage) {
            return Err(StoreError::Conflict(
                "change request already merged or closed".into(),
            ));
        }
        let n = self.0.exec(
            Query::update()
                .table("change_request_states")
                .value("stage", ChangeRequestStage::WaitingCi.as_str())
                .value("reviewed_head_sha", Option::<String>::None)
                .value("in_flight_head_sha", Option::<String>::None)
                .value("active_rework_item_id", Option::<String>::None)
                .value("rework_rounds", 0_i64)
                .value("last_error", Option::<String>::None)
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str()))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Closed.as_str())),
        )?;
        if n == 0 {
            return Err(StoreError::Conflict(
                "change request became terminal before reset".into(),
            ));
        }
        emit_cr_event(self.0, ws, &cur.platform, cr_id);
        Ok(())
    }

    pub fn increment_rework_round_if_head(
        &mut self,
        ws: &str,
        cr_id: &str,
        expected_head_sha: &str,
        now: i64,
    ) -> Result<Option<u32>> {
        let Some(cur) = self.get(ws, cr_id)? else {
            return Ok(None);
        };
        if is_terminal_stage(cur.stage) || cur.head_sha != expected_head_sha {
            return Ok(None);
        }
        let next = cur.rework_rounds.saturating_add(1);
        let updated = self.0.exec(
            Query::update()
                .table("change_request_states")
                .value("rework_rounds", i64::from(next))
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id))
                .and_where(Expr::col("head_sha").eq(expected_head_sha))
                .and_where(Expr::col("rework_rounds").eq(i64::from(cur.rework_rounds)))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str()))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Closed.as_str())),
        )?;
        if updated == 1 {
            emit_cr_event(self.0, ws, &cur.platform, cr_id);
            return Ok(Some(next));
        }
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_stage_if_head(
        &mut self,
        ws: &str,
        cr_id: &str,
        expected_head_sha: &str,
        stage: ChangeRequestStage,
        active_rework_item_id: Option<Option<&str>>,
        last_error: Option<Option<&str>>,
        now: i64,
    ) -> Result<bool> {
        let Some(cur) = self.get(ws, cr_id)? else {
            return Ok(false);
        };
        if is_terminal_stage(cur.stage) || cur.head_sha != expected_head_sha {
            return Ok(false);
        }
        let mut q = Query::update();
        q.table("change_request_states")
            .value("stage", stage.as_str())
            .value("updated", now);
        if matches!(
            stage,
            ChangeRequestStage::WaitingCi
                | ChangeRequestStage::UpdatingBranch
                | ChangeRequestStage::Merged
                | ChangeRequestStage::Closed
        ) {
            q.value("in_flight_head_sha", Option::<String>::None);
        }
        if let Some(rework) = active_rework_item_id {
            q.value("active_rework_item_id", rework.map(str::to_string));
        }
        if let Some(err) = last_error {
            q.value("last_error", err.map(str::to_string));
        }
        q.and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("cr_id").eq(cr_id))
            .and_where(Expr::col("head_sha").eq(expected_head_sha))
            .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str()))
            .and_where(Expr::col("stage").ne(ChangeRequestStage::Closed.as_str()));
        let updated = self.0.exec(&q)?;
        if updated == 1 {
            emit_cr_event(self.0, ws, &cur.platform, cr_id);
            return Ok(true);
        }
        Ok(false)
    }

    pub fn mark_terminal(
        &mut self,
        ws: &str,
        cr_id: &str,
        stage: ChangeRequestStage,
        now: i64,
    ) -> Result<bool> {
        if !is_terminal_stage(stage) {
            return Err(StoreError::Conflict(
                "mark_terminal requires Merged or Closed stage".into(),
            ));
        }
        let Some(cur) = self.get(ws, cr_id)? else {
            return Ok(false);
        };
        if cur.stage == ChangeRequestStage::Merged || cur.stage == stage {
            return Ok(false);
        }
        let updated = self.0.exec(
            Query::update()
                .table("change_request_states")
                .value("stage", stage.as_str())
                .value("in_flight_head_sha", Option::<String>::None)
                .value("active_rework_item_id", Option::<String>::None)
                .value("updated", now)
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("cr_id").eq(cr_id))
                .and_where(Expr::col("stage").ne(ChangeRequestStage::Merged.as_str())),
        )?;
        if updated == 1 {
            emit_cr_event(self.0, ws, &cur.platform, cr_id);
            return Ok(true);
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_timeline(
        &mut self,
        ws: &str,
        cr_id: &str,
        stage: ChangeRequestStage,
        event_code: &str,
        summary: &str,
        detail: &Value,
        head_sha: Option<&str>,
        actor: &str,
        now: i64,
    ) -> Result<String> {
        let id = uid("crt");
        let detail_text = serde_json::to_string(detail)?;
        self.0.exec(
            Query::insert()
                .into_table("change_request_timeline")
                .columns([
                    "id",
                    "cr_id",
                    "workspace_id",
                    "stage",
                    "event_code",
                    "summary",
                    "detail",
                    "head_sha",
                    "actor",
                    "created",
                ])
                .values_panic([
                    id.clone().into(),
                    cr_id.into(),
                    ws.into(),
                    stage.as_str().into(),
                    event_code.into(),
                    summary.into(),
                    detail_text.into(),
                    head_sha.map(str::to_string).into(),
                    actor.into(),
                    now.into(),
                ]),
        )?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;
    use serde_json::json;

    #[test]
    fn claim_dedupes_same_head_and_new_head_resets_while_keeping_rework_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("steve.db"), crate::NoPublisher).unwrap();
        s.write(|w| {
            let mut cr = ChangeRequests(w);
            assert_eq!(
                cr.claim_head_for_review(
                    "default",
                    "github",
                    "repo_1",
                    "cr_1",
                    10,
                    "sha_a",
                    Some("ST-1"),
                    100,
                )?,
                HeadClaimOutcome::Claimed
            );
            assert_eq!(
                cr.claim_head_for_review(
                    "default",
                    "github",
                    "repo_1",
                    "cr_1",
                    10,
                    "sha_a",
                    Some("ST-1"),
                    101,
                )?,
                HeadClaimOutcome::InFlight
            );

            assert!(
                cr.mark_review_started("default", "cr_1", "sha_a", "ST-rev", "bot_rev", None, 101)?
            );
            assert_eq!(
                cr.get("default", "cr_1")?.unwrap().origin_item_id,
                None,
                "mark_review_started must overwrite origin_item_id when passed None"
            );
            assert!(!cr.mark_review_started(
                "default",
                "cr_1",
                "sha_stale",
                "ST-rev2",
                "bot_rev",
                None,
                101
            )?);
            assert!(cr.is_review_item("default", "ST-rev")?);
            assert!(!cr.is_review_item("default", "ST-1")?);
            assert!(!cr.is_review_item("other_ws", "ST-rev")?);

            let verdict = ReviewVerdict {
                head_sha: "sha_a".into(),
                summary: "needs rework".into(),
                findings: vec![],
                prior_items: vec![],
                ui_checked: false,
                reproduced_checks: vec![],
            };
            assert!(!cr.mark_head_reviewed("default", "cr_1", "sha_stale", &verdict, 102)?);
            assert!(cr.mark_head_reviewed("default", "cr_1", "sha_a", &verdict, 102)?);
            assert_eq!(
                cr.claim_head_for_review(
                    "default",
                    "github",
                    "repo_1",
                    "cr_1",
                    10,
                    "sha_a",
                    Some("ST-1"),
                    103,
                )?,
                HeadClaimOutcome::AlreadyReviewed
            );

            assert_eq!(
                cr.increment_rework_round_if_head("default", "cr_1", "sha_stale", 104)?,
                None
            );
            let round = cr
                .increment_rework_round_if_head("default", "cr_1", "sha_a", 104)?
                .unwrap();
            assert_eq!(round, 1);

            assert!(cr.reset_for_new_head(
                "default",
                "github",
                "repo_1",
                "cr_1",
                10,
                "sha_b",
                Some("ST-1"),
                105,
            )?);
            let row = cr.get("default", "cr_1")?.unwrap();
            assert_eq!(row.stage, ChangeRequestStage::WaitingCi);
            assert_eq!(row.head_sha, "sha_b");
            assert_eq!(row.rework_rounds, 1);
            assert_eq!(row.in_flight_head_sha, None);
            assert_eq!(row.origin_item_id.as_deref(), Some("ST-1"));

            assert_eq!(
                cr.claim_head_for_review(
                    "default", "github", "repo_1", "cr_1", 10, "sha_b", None, 106,
                )?,
                HeadClaimOutcome::Claimed
            );
            assert_eq!(
                cr.get("default", "cr_1")?.unwrap().origin_item_id,
                None,
                "claim_head_for_review must overwrite origin_item_id when passed None"
            );
            // Stale head release/stage mutation must be rejected without touching state.
            assert!(!cr.release_in_flight(
                "default",
                "cr_1",
                "sha_a",
                ChangeRequestStage::Escalated,
                Some("stale"),
                106,
            )?);
            assert!(!cr.set_stage_if_head(
                "default",
                "cr_1",
                "sha_a",
                ChangeRequestStage::Escalated,
                None,
                Some(Some("stale")),
                106,
            )?);
            let still_reviewing = cr.get("default", "cr_1")?.unwrap();
            assert_eq!(still_reviewing.stage, ChangeRequestStage::Reviewing);
            assert_eq!(still_reviewing.last_error, None);
            assert_eq!(still_reviewing.in_flight_head_sha.as_deref(), Some("sha_b"));

            cr.append_timeline(
                "default",
                "cr_1",
                ChangeRequestStage::Reviewing,
                "review_started",
                "Review started",
                &json!({"bot": "reviewer"}),
                Some("sha_b"),
                "steve",
                107,
            )?;
            let tl = cr.timeline("default", "cr_1")?;
            assert_eq!(tl.len(), 1);
            assert_eq!(tl[0].event_code, "review_started");
            assert_eq!(tl[0].head_sha.as_deref(), Some("sha_b"));

            cr.reset_to_waiting_ci("default", "cr_1", 108)?;
            let reset = cr.get("default", "cr_1")?.unwrap();
            assert_eq!(reset.stage, ChangeRequestStage::WaitingCi);
            assert_eq!(reset.rework_rounds, 0);
            assert_eq!(reset.reviewed_head_sha, None);
            assert_eq!(reset.in_flight_head_sha, None);

            // Terminal PRs refuse non-terminal transitions, duplicate terminal writes,
            // downgrades from Merged -> Closed, and head claims.
            assert!(cr.mark_terminal("default", "cr_1", ChangeRequestStage::Merged, 109)?);
            assert!(!cr.mark_terminal("default", "cr_1", ChangeRequestStage::Merged, 109)?);
            assert!(!cr.mark_terminal("default", "cr_1", ChangeRequestStage::Closed, 109)?);
            assert_eq!(
                cr.get("default", "cr_1")?.unwrap().stage,
                ChangeRequestStage::Merged
            );
            assert_eq!(
                cr.claim_head_for_review(
                    "default", "github", "repo_1", "cr_1", 10, "sha_c", None, 110,
                )?,
                HeadClaimOutcome::Terminal
            );
            assert!(!cr.reset_for_new_head(
                "default", "github", "repo_1", "cr_1", 10, "sha_c", None, 111,
            )?);
            assert!(!cr.set_stage_if_head(
                "default",
                "cr_1",
                "sha_b",
                ChangeRequestStage::WaitingCi,
                None,
                None,
                112,
            )?);
            assert!(cr.reset_to_waiting_ci("default", "cr_1", 113).is_err());
            Ok::<_, StoreError>(())
        })
        .unwrap();
    }

    #[test]
    fn composite_pk_isolates_cr_state_across_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("steve_ws.db"), crate::NoPublisher).unwrap();
        s.write(|w| {
            w.exec(
                Query::insert()
                    .into_table("workspaces")
                    .columns(["id", "name", "created"])
                    .values_panic(["ws_b".into(), "WS B".into(), 1_i64.into()])
                    .on_conflict(OnConflict::columns(["id"]).do_nothing().to_owned()),
            )?;
            let mut cr = ChangeRequests(w);
            assert_eq!(
                cr.claim_head_for_review(
                    "default",
                    "github",
                    "repo_1",
                    "cr_shared",
                    7,
                    "sha_1",
                    None,
                    10,
                )?,
                HeadClaimOutcome::Claimed
            );
            assert_eq!(
                cr.claim_head_for_review(
                    "ws_b",
                    "github",
                    "repo_1",
                    "cr_shared",
                    7,
                    "sha_2",
                    None,
                    11,
                )?,
                HeadClaimOutcome::Claimed
            );
            assert_eq!(cr.get("default", "cr_shared")?.unwrap().head_sha, "sha_1");
            assert_eq!(cr.get("ws_b", "cr_shared")?.unwrap().head_sha, "sha_2");
            Ok::<_, StoreError>(())
        })
        .unwrap();
    }
}
