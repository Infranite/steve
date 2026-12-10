//! Unified inferred-item intake gate and origin proof types (#1191).
//!
//! Every item created from inferred external or non-owner inputs enters through
//! [`Core::submit_item_candidate`], which consults the domain's registered
//! [`steve_modules::item_sources::ItemSourceProvider`], folds duplicates, rate-limits bursts with
//! a bounded causal notice, and opens item-less `item_proposal` decision cards until the owner
//! approves (or explicitly authorizes direct creation on that source).

use serde_json::json;
use steve_modules::attention as attention_gate;
use steve_modules::item_sources::{AttentionSubmitter, SourceIntakeState};
use steve_modules::outbound::{strip_decision_prompt_fences, strip_untrusted_fences};
use steve_store::base::ObjRef;
use steve_store::base::links::{Links, NewLink};
use steve_store::decision_repo::DecisionChange;
use steve_store::{
    DecisionRows, DispatchClaim, FileRef, NewDecision, NewItemProposal, PendingChatOrigin,
    PendingLinkSpec, ProposalStatus, StoredProposalCandidate, item_proposal_repo,
};
use steve_types::{
    AttentionCandidate, AttentionRecordReason, AttentionSubmitOutcome, CandidateKind,
    CiFailureIdentity, CiFailureProposalData, DecisionPrompt, InferredApproval, IntakeOutcome,
    ItemIntakePath, ItemOrigin, ItemProposalPrompt, ItemProposalSample, PlacementReason,
    RequestedBy, SourceDecisionOption, SourceRef, WaitContract, WaitOwner, WaitTimeoutAction,
};

use crate::error::Result;
use crate::orchestrator::{CI_PROPOSAL_DEDUPE_SCAN_LIMIT, MaterializeItemSpec};
use crate::{Core, CoreError, Tx};

/// Opaque proof token that can only be constructed inside `steve-core` when an open
/// `item_proposals` row is approved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedProposalToken {
    proposal_id: String,
}

impl ApprovedProposalToken {
    pub(crate) fn new(proposal_id: String) -> Self {
        Self { proposal_id }
    }
}

/// Opaque proof token that can only be constructed inside `intake::submit_item_candidate` when the
/// domain's registered [`steve_modules::item_sources::ItemSourceProvider`] reports [`SourceIntakeState::Direct`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDirectToken {
    source_ref: SourceRef,
    authorized_by: String,
}

impl SourceDirectToken {
    pub(crate) fn new(source_ref: SourceRef, authorized_by: String) -> Self {
        Self {
            source_ref,
            authorized_by,
        }
    }
}

/// Required origin proof for creating a task/chat item in [`crate::CreateItem`].
///
/// Deliberately has no `Default` implementation so callers must declare whether the item was
/// explicitly requested by a workspace principal, derived from a parent item, or approved/authorized
/// through the intake gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreItemOrigin {
    Requested(RequestedBy),
    Derived {
        parent: String,
    },
    #[doc(hidden)]
    ApprovedProposal(ApprovedProposalToken),
    #[doc(hidden)]
    SourceDirect(SourceDirectToken),
}

impl CoreItemOrigin {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Requested(_) => "requested",
            Self::Derived { .. } => "derived",
            Self::ApprovedProposal(_) | Self::SourceDirect(_) => "inferred",
        }
    }

    pub fn into_store_origin(self) -> ItemOrigin {
        match self {
            Self::Requested(by) => ItemOrigin::Requested { by },
            Self::Derived { parent } => ItemOrigin::Derived { parent },
            Self::ApprovedProposal(token) => ItemOrigin::Inferred {
                approval: InferredApproval::Proposal {
                    proposal_id: token.proposal_id,
                },
            },
            Self::SourceDirect(token) => ItemOrigin::Inferred {
                approval: InferredApproval::SourceDirect {
                    source_ref: Box::new(token.source_ref),
                    authorized_by: token.authorized_by,
                },
            },
        }
    }
}

/// Inferred item candidate submitted to [`Core::submit_item_candidate`].
#[derive(Debug, Clone)]
pub struct ItemCandidate {
    pub ws: String,
    pub title: String,
    pub goal: String,
    pub bot: Option<String>,
    pub node: Option<String>,
    pub node_tags: Vec<String>,
    pub required_specialties: Vec<String>,
    pub excluded_bots: Vec<String>,
    pub project: Option<Option<String>>,
    pub tag_ids: Vec<String>,
    pub deps: Vec<String>,
    pub source: (String, steve_types::ItemSourceKind),
    pub accept_auto: bool,
    pub opening: Option<String>,
    pub files: Vec<FileRef>,
    pub requester: Option<String>,
    pub placement_reason: Option<PlacementReason>,
    pub placement_why: Option<String>,
    pub title_fallback: bool,
    pub path: ItemIntakePath,
    pub source_ref: SourceRef,
    pub source_label: String,
    pub sender_name: Option<String>,
    pub space_id: Option<String>,
    pub summary: String,
    pub link_host: Option<String>,
    pub sample: Option<ItemProposalSample>,
    pub fold_key_override: Option<String>,
    pub ci_failure: Option<CiFailureProposalData>,
    pub links: Vec<PendingLinkSpec>,
    pub tier_decide: Option<bool>,
    pub chat_origin: Option<PendingChatOrigin>,
}

pub(crate) fn encode_project_opt(project: &Option<Option<String>>) -> (Option<String>, bool) {
    match project {
        Some(None) => (None, true),
        Some(Some(id)) => (Some(id.clone()), false),
        None => (None, false),
    }
}

pub(crate) fn decode_project_opt(
    project_id: Option<String>,
    explicit_no_project: bool,
) -> Option<Option<String>> {
    if explicit_no_project {
        Some(None)
    } else {
        project_id.map(Some)
    }
}

pub(crate) fn default_tier_decide(path: ItemIntakePath) -> bool {
    matches!(path, ItemIntakePath::ChatProposal)
}

pub(crate) fn dedupe_links(links: Vec<PendingLinkSpec>) -> Vec<PendingLinkSpec> {
    let mut out: Vec<PendingLinkSpec> = Vec::with_capacity(links.len());
    for link in links {
        if !out.iter().any(|existing| {
            existing.predicate == link.predicate
                && existing.object_kind == link.object_kind
                && existing.object_id == link.object_id
        }) {
            out.push(link);
        }
    }
    out
}

fn merge_links(existing: &mut Vec<PendingLinkSpec>, incoming: Vec<PendingLinkSpec>) {
    for link in incoming {
        if !existing.iter().any(|cur| {
            cur.predicate == link.predicate
                && cur.object_kind == link.object_kind
                && cur.object_id == link.object_id
        }) {
            existing.push(link);
        }
    }
}

pub(crate) fn attach_links_in_tx(
    w: &mut steve_store::W<'_>,
    ws: &str,
    item_id: &str,
    links: &[PendingLinkSpec],
) -> Result<()> {
    for spec in links {
        let mut link = NewLink::new(
            ObjRef::new("item", item_id),
            &spec.predicate,
            ObjRef::new(&spec.object_kind, &spec.object_id),
            &spec.source,
        );
        link.props = spec.props.clone();
        link.confidence = spec.confidence;
        Links(w).add(ws, &link)?;
    }
    Ok(())
}

fn sanitize_prompt(
    prompt: ItemProposalPrompt,
) -> (DecisionPrompt, ItemProposalPrompt, String, Vec<String>) {
    let mut wrapped = DecisionPrompt::ItemProposal(Box::new(prompt));
    strip_decision_prompt_fences(&mut wrapped);
    let inner = wrapped
        .item_proposal()
        .cloned()
        .expect("DecisionPrompt::ItemProposal remains ItemProposal after fence stripping");
    let draft = inner.render_draft();
    let options = inner.decision_options();
    (wrapped, inner, draft, options)
}

fn build_incoming_prompt(
    candidate: &ItemCandidate,
    now: i64,
    extra_options: Vec<SourceDecisionOption>,
) -> ItemProposalPrompt {
    ItemProposalPrompt {
        path: candidate.path,
        source_ref: candidate.source_ref.clone(),
        source_label: candidate.source_label.clone(),
        sender_name: candidate.sender_name.clone(),
        space_id: candidate.space_id.clone(),
        title: candidate.title.clone(),
        summary: candidate.summary.clone(),
        link_host: candidate.link_host.clone(),
        recent: candidate.sample.clone().into_iter().collect(),
        total_count: 1,
        first_at: now,
        last_at: now,
        tier_decide: candidate
            .tier_decide
            .unwrap_or_else(|| default_tier_decide(candidate.path)),
        extra_options,
        ci_failure: candidate.ci_failure.clone(),
    }
}

fn ci_timeline_summary(ci: Option<&CiFailureProposalData>) -> Option<String> {
    let ci = ci?;
    let names: Vec<&str> = ci.failed.iter().map(|c| c.name.as_str()).collect();
    if names.is_empty() {
        return None;
    }
    Some(format!("CI 失败检查更新：{}", names.join("、")))
}

impl Core {
    /// Submits an inferred item candidate through the single domain intake gate.
    pub fn submit_item_candidate(&self, candidate: ItemCandidate) -> Result<IntakeOutcome> {
        self.tx().submit_item_candidate(candidate)
    }

    /// Submits a plugin/source [`AttentionCandidate`] through the single unified intake gate
    /// shared with [`Core::submit_item_candidate`] (`#1207` + `#1191`).
    ///
    /// - `RecordOnly` sources record EVERY `CandidateKind` (`OwnerTodo`, `ItemCandidate`, `Fyi`).
    /// - `Fyi` records without creating a to-do or proposal card.
    /// - `ItemCandidate` delegates straight to [`Core::submit_item_candidate`] (or records as
    ///   `RecordOnlySource` when suppressed).
    /// - `OwnerTodo` executes `steve_modules::attention::submit_owner_todo_in_tx`.
    pub fn submit_attention_candidate(
        &self,
        ws: &str,
        candidate: AttentionCandidate,
        item_candidate: Option<ItemCandidate>,
    ) -> Result<AttentionSubmitOutcome> {
        let now = crate::util::now();
        let fallback_registry = steve_modules::Registry::new();
        let registry = self
            .modules()
            .map(|m| &m.registry)
            .unwrap_or(&fallback_registry);

        match candidate.kind {
            CandidateKind::OwnerTodo | CandidateKind::Fyi => {
                let db = self.store().clone();
                db.store().write::<_, CoreError>(|w| {
                    attention_gate::submit_owner_todo_in_tx(w, registry, ws, &candidate, now)
                        .map_err(CoreError::from)
                })
            }
            CandidateKind::ItemCandidate => {
                let is_record_only = self.store().store().write::<_, CoreError>(|w| {
                    if attention_gate::resolve_intake_state(w, registry, ws, &candidate.source)?
                        == SourceIntakeState::RecordOnly
                    {
                        attention_gate::record_candidate_in_tx(
                            w,
                            registry,
                            ws,
                            &candidate,
                            AttentionRecordReason::RecordOnlySource,
                            now,
                        )?;
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                })?;
                if is_record_only {
                    return Ok(AttentionSubmitOutcome::Recorded {
                        reason: AttentionRecordReason::RecordOnlySource,
                    });
                }
                let Some(item_cand) = item_candidate else {
                    return Err(CoreError::from(steve_modules::ApiError::Invalid(vec![
                        "item_candidate".to_owned(),
                    ])));
                };
                let conn = candidate.source.connection_key().to_owned();
                let ctype = candidate.candidate_type.clone();
                let intake_outcome = self.submit_item_candidate(item_cand)?;
                let mapped = match intake_outcome {
                    IntakeOutcome::Created { item_id } => {
                        AttentionSubmitOutcome::ItemCreated { item_id }
                    }
                    IntakeOutcome::Proposed { decision_id } => {
                        AttentionSubmitOutcome::Proposed { decision_id }
                    }
                    IntakeOutcome::Folded { decision_id } => {
                        AttentionSubmitOutcome::Folded { decision_id }
                    }
                    IntakeOutcome::Muted => AttentionSubmitOutcome::Recorded {
                        reason: AttentionRecordReason::RecordOnlySource,
                    },
                    IntakeOutcome::RateLimited => AttentionSubmitOutcome::Capped {
                        source_key: conn.clone(),
                        count: 1,
                    },
                };
                metrics::counter!(
                    "steve_attention_candidates_total",
                    "connection" => conn,
                    "type" => ctype,
                    "kind" => CandidateKind::ItemCandidate.as_str(),
                    "outcome" => mapped.metric_outcome(),
                )
                .increment(1);
                Ok(mapped)
            }
        }
    }

    /// Evaluates 14-day inferred owner to-do act rates for `owner` and opens at most one
    /// `attention_type_review` decision card per type below `AUTO_OUTPUT_MIN_ACT_RATE`.
    pub fn evaluate_attention_act_rates(&self, ws: &str, owner: &str) -> Result<Vec<String>> {
        let Some(modules) = self.modules() else {
            return Ok(Vec::new());
        };
        let now = crate::util::now();
        self.store().store().write::<_, CoreError>(|w| {
            attention_gate::evaluate_attention_act_rates(w, &modules.registry, ws, owner, now)
                .map_err(CoreError::from)
        })
    }
}

impl AttentionSubmitter for Core {
    fn submit_attention(
        &self,
        ws: &str,
        candidate: AttentionCandidate,
    ) -> steve_modules::ApiResult<AttentionSubmitOutcome> {
        self.submit_attention_candidate(ws, candidate, None)
            .map_err(|err| match err {
                CoreError::Module(api) => api,
                CoreError::Status(400, msg) => steve_modules::ApiError::Rule(msg),
                CoreError::Status(403, msg) => steve_modules::ApiError::Forbidden(msg),
                CoreError::Status(404, msg) => steve_modules::ApiError::NotFound(msg),
                CoreError::Status(409, msg) => steve_modules::ApiError::Conflict(msg),
                other => steve_modules::ApiError::Internal(other.to_string()),
            })
    }
}

impl<'a> Tx<'a> {
    pub(crate) fn submit_item_candidate(
        &mut self,
        mut candidate: ItemCandidate,
    ) -> Result<IntakeOutcome> {
        candidate.links = dedupe_links(std::mem::take(&mut candidate.links));
        let ws = candidate.ws.clone();
        let now = crate::util::now();
        let scope_key = candidate.source_ref.scope_key();
        let fold_key = candidate
            .fold_key_override
            .clone()
            .unwrap_or_else(|| candidate.source_ref.fold_key());
        let ci_identity: Option<CiFailureIdentity> = candidate
            .ci_failure
            .as_ref()
            .and_then(CiFailureProposalData::identity);
        let path_label = candidate.path.as_str();
        let provider = self
            .c
            .modules()
            .and_then(|m| m.registry.item_source_for(&candidate.source_ref));

        enum TxOutcome {
            Return(IntakeOutcome),
            Created {
                outcome: IntakeOutcome,
                mat: Box<crate::orchestrator::MaterializedItem>,
                spec: Box<MaterializeItemSpec>,
                origin: ItemOrigin,
            },
        }

        let db = self.db().clone();
        let tx_outcome = db.store().write::<_, CoreError>(|w| {
            let intake_state = match provider {
                Some(p) => p.intake_mode(w, &ws, &candidate.source_ref)?,
                None => SourceIntakeState::Propose,
            };

            match intake_state {
                SourceIntakeState::RecordOnly => {
                    metrics::counter!(
                        "steve_item_intake_total",
                        "path" => path_label,
                        "outcome" => "muted"
                    )
                    .increment(1);
                    Ok(TxOutcome::Return(IntakeOutcome::Muted))
                }
                SourceIntakeState::Direct { authorized_by } => {
                    let mut claimed_disp_id: Option<String> = None;
                    if let Some(ref co) = candidate.chat_origin {
                        match steve_store::thread::claim_dispatch_slot(
                            w,
                            &ws,
                            &co.origin_message_id,
                            "create_item",
                            &co.dispatch_slot,
                            co.from_question,
                            now,
                        )? {
                            DispatchClaim::Existing(existing) => {
                                if existing.state == "applied"
                                    && let Some(item_id) = existing.target_item_id
                                {
                                    return Ok(TxOutcome::Return(IntakeOutcome::Created {
                                        item_id,
                                    }));
                                }
                                return Err(CoreError::Status(
                                    409,
                                    steve_i18n::t!("core.thread.not_promotable"),
                                ));
                            }
                            DispatchClaim::Claimed(disp) => {
                                claimed_disp_id = Some(disp.id);
                            }
                        }
                    }

                    let origin = CoreItemOrigin::SourceDirect(SourceDirectToken::new(
                        candidate.source_ref.clone(),
                        authorized_by,
                    ))
                    .into_store_origin();
                    let spec = MaterializeItemSpec {
                        ws: ws.clone(),
                        title: candidate.title.clone(),
                        goal: candidate.goal.clone(),
                        bot: candidate.bot.clone(),
                        team: None,
                        node: candidate.node.clone(),
                        node_tags: candidate.node_tags.clone(),
                        required_specialties: candidate.required_specialties.clone(),
                        excluded_bots: candidate.excluded_bots.clone(),
                        project: candidate.project.clone(),
                        branch: None,
                        source: Some(candidate.source.clone()),
                        parent: None,
                        tag_ids: candidate.tag_ids.clone(),
                        deps: candidate.deps.clone(),
                        propose: false,
                        accept_auto: candidate.accept_auto,
                        opening: candidate.opening.clone(),
                        files: candidate.files.clone(),
                        actor: Some("steve".into()),
                        requester: candidate.requester.clone(),
                        placement_reason: candidate.placement_reason,
                        placement_why: candidate.placement_why.clone(),
                        title_fallback: candidate.title_fallback,
                        container_only: false,
                        origin: origin.clone(),
                    };
                    let mat = self.materialize_item_in_tx(w, &spec)?;
                    attach_links_in_tx(w, &ws, &mat.item.id, &candidate.links)?;
                    if let Some(p) = provider {
                        p.on_item_materialized(
                            w,
                            &ws,
                            &candidate.source_ref,
                            &candidate.links,
                            &mat.item.id,
                        )?;
                    }
                    if let Some(disp_id) = claimed_disp_id {
                        steve_store::thread::settle_dispatch(
                            w,
                            &disp_id,
                            "applied",
                            Some(&mat.item.id),
                            None,
                            now,
                        )?;
                    }
                    metrics::counter!(
                        "steve_item_intake_total",
                        "path" => path_label,
                        "outcome" => "created"
                    )
                    .increment(1);
                    let item_id = mat.item.id.clone();
                    Ok(TxOutcome::Created {
                        outcome: IntakeOutcome::Created { item_id },
                        mat: Box::new(mat),
                        spec: Box::new(spec),
                        origin,
                    })
                }
                SourceIntakeState::Propose => {
                    let fresh_extra_options = match provider {
                        Some(p) => p.proposal_options(w, &ws, &candidate.source_ref)?,
                        None => Vec::new(),
                    };
                    let mut incoming_prompt =
                        build_incoming_prompt(&candidate, now, fresh_extra_options.clone());

                    if let Some(ref identity) = ci_identity {
                        let existing_reruns =
                            steve_store::decision_repo::recent_templated_proposals(
                                w,
                                &ws,
                                steve_types::GH_CI_RERUN,
                                CI_PROPOSAL_DEDUPE_SCAN_LIMIT,
                            )?;
                        for rerun in existing_reruns {
                            let matches_key = rerun.subject_id == fold_key
                                || rerun
                                    .question_template
                                    .as_ref()
                                    .and_then(DecisionPrompt::ci_failure_identity)
                                    .as_ref()
                                    == Some(identity);
                            if matches_key
                                && rerun.status == steve_types::DecisionStatus::Open
                                && rerun.result.get("expire_reason").is_none()
                            {
                                if let Some(prev_ci) = rerun
                                    .question_template
                                    .as_ref()
                                    .and_then(DecisionPrompt::ci_failure_data)
                                    && let Some(ref cur_ci) = incoming_prompt.ci_failure
                                    && let Some(merged_ci) = prev_ci.merge_with(cur_ci)
                                {
                                    incoming_prompt.ci_failure = Some(merged_ci);
                                }
                                DecisionRows(w).apply(
                                    &rerun,
                                    DecisionChange::Supersede,
                                    &json!({"reason": "ci_failure_escalated_to_code_fix"}),
                                    None,
                                )?;
                                metrics::counter!(
                                    "steve_github_ci_dedupe_total",
                                    "subject" => steve_types::GH_CI_RERUN,
                                    "outcome" => "escalated"
                                )
                                .increment(1);
                            }
                        }
                    }

                    let fold_since =
                        now.saturating_sub(steve_types::ITEM_PROPOSAL_FOLD_WINDOW_MS);
                    if let Some(mut open_row) =
                        item_proposal_repo::find_open_by_fold_key(w, &ws, &fold_key, fold_since)?
                        && let Some(open_dec) = DecisionRows(w).get(&open_row.decision_id)?
                        && open_dec.status == steve_types::DecisionStatus::Open
                    {
                        let incoming_wrapped =
                            DecisionPrompt::ItemProposal(Box::new(incoming_prompt.clone()));
                        let merged_prompt = if ci_identity.is_some()
                            && let Some(prev_dec_prompt) = open_dec.question_template.as_ref()
                            && let Some(DecisionPrompt::ItemProposal(merged)) =
                                prev_dec_prompt.merge_ci_failure(&incoming_wrapped)
                        {
                            *merged
                        } else if let Some(prev) = open_dec
                            .question_template
                            .as_ref()
                            .and_then(DecisionPrompt::item_proposal)
                        {
                            prev.merge_incoming(
                                &incoming_prompt,
                                steve_types::ITEM_PROPOSAL_RECENT_MAX,
                            )
                        } else {
                            incoming_prompt.clone()
                        };

                        let mut inner_prompt = merged_prompt;
                        // Unconditionally refresh capability-driven options so removed capabilities
                        // are pruned when later events fold into this card.
                        inner_prompt.extra_options = fresh_extra_options.clone();
                        let (clean_wrapped, clean_inner, merged_draft, merged_options) =
                            sanitize_prompt(inner_prompt);

                        let updated = DecisionRows(w).update_template_and_draft(
                            &open_row.decision_id,
                            &clean_wrapped,
                            &merged_draft,
                            &merged_options,
                        )?;
                        if updated {
                            merge_links(&mut open_row.candidate.links, candidate.links.clone());
                            if ci_identity.is_some() {
                                open_row.candidate.goal = candidate.goal.clone();
                            } else {
                                if !candidate.title.is_empty() {
                                    open_row.candidate.title = candidate.title.clone();
                                    open_row.candidate.title_fallback = candidate.title_fallback;
                                }
                                if !candidate.goal.is_empty() {
                                    open_row.candidate.goal = candidate.goal.clone();
                                }
                            }
                            item_proposal_repo::fold_update(
                                w,
                                &ws,
                                &open_row.id,
                                &open_row.candidate,
                                now,
                                clean_inner.total_count as i64,
                            )?;
                            if ci_identity.is_some() {
                                metrics::counter!(
                                    "steve_github_ci_dedupe_total",
                                    "subject" => steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
                                    "outcome" => "merged"
                                )
                                .increment(1);
                            }
                            metrics::counter!(
                                "steve_item_intake_total",
                                "path" => path_label,
                                "outcome" => "folded"
                            )
                            .increment(1);
                            return Ok(TxOutcome::Return(IntakeOutcome::Folded {
                                decision_id: open_row.decision_id,
                            }));
                        }
                    }

                    if ci_identity.is_some()
                        && let Some(settled) =
                            item_proposal_repo::find_latest_settled_by_fold_key(w, &ws, &fold_key)?
                    {
                        if settled.status == ProposalStatus::Created
                            && let Some(ref iid) = settled.item_id
                            && db
                                .item(iid)?
                                .is_some_and(|i| i.phase != steve_types::ItemPhase::Closed)
                            && let Some(line) =
                                ci_timeline_summary(incoming_prompt.ci_failure.as_ref())
                        {
                            steve_store::timeline_add_in(w, iid, "steve", "sys", &line, None)?;
                        }
                        metrics::counter!(
                            "steve_github_ci_dedupe_total",
                            "subject" => steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
                            "outcome" => "suppressed"
                        )
                        .increment(1);
                        metrics::counter!(
                            "steve_item_intake_total",
                            "path" => path_label,
                            "outcome" => "muted"
                        )
                        .increment(1);
                        return Ok(TxOutcome::Return(IntakeOutcome::Muted));
                    }

                    let rate_since =
                        now.saturating_sub(steve_types::ITEM_PROPOSAL_RATE_WINDOW_MS);
                    let recent_count = item_proposal_repo::count_recent_by_scope_key(
                        w, &ws, &scope_key, rate_since,
                    )?;
                    if recent_count >= steve_types::ITEM_PROPOSAL_MAX_PER_SOURCE_PER_HOUR as u64 {
                        let bucket = now.div_euclid(steve_types::ITEM_PROPOSAL_RATE_WINDOW_MS);
                        let causal_key = format!("item_intake_rate_limit:{scope_key}:{bucket}");
                        if steve_store::thread::open_notice_params_by_causal_key(
                            w,
                            &ws,
                            &causal_key,
                        )?
                        .is_none()
                        {
                            let clean_source = strip_untrusted_fences(&candidate.source_label);
                            let clean_summary = strip_untrusted_fences(&candidate.summary);
                            let limit = steve_types::ITEM_PROPOSAL_MAX_PER_SOURCE_PER_HOUR;
                            let params = json!({
                                "scope_key": scope_key,
                                "source_label": clean_source,
                                "limit": limit,
                                "latest": clean_summary,
                                "space_id": candidate.space_id,
                            });
                            let text = format!(
                                "「{clean_source}」最近 1 小时已达待决定上限（{limit} 条），后续推断事项已暂仅记录。"
                            );
                            steve_store::thread::post_notice_with_causal_key(
                                w,
                                &ws,
                                "intake",
                                "info",
                                &text,
                                Some("hub.notice.item_intake_rate_limited"),
                                Some(&params),
                                None,
                                Some(&causal_key),
                                false,
                                now,
                            )?;
                        }
                        metrics::counter!(
                            "steve_item_intake_total",
                            "path" => path_label,
                            "outcome" => "rate_limited"
                        )
                        .increment(1);
                        return Ok(TxOutcome::Return(IntakeOutcome::RateLimited));
                    }

                    let (clean_wrapped, _clean_inner, draft, options) =
                        sanitize_prompt(incoming_prompt);
                    let proposal_id = steve_store::uid("prp");
                    let wait = WaitContract::bounded(
                        WaitOwner::Owner,
                        now,
                        steve_types::ITEM_PROPOSAL_WAIT_MS,
                        WaitTimeoutAction::Close,
                    )
                    .map_err(|err| steve_store::StoreError::Rejected(err.into()))?;
                    let dec = DecisionRows(w).open(&NewDecision {
                        workspace_id: ws.clone(),
                        kind: "propose".into(),
                        subject_type: steve_types::ITEM_PROPOSAL_SUBJECT_TYPE.into(),
                        subject_id: proposal_id.clone(),
                        item_id: None,
                        question: String::new(),
                        question_template: Some(clean_wrapped),
                        draft: Some(draft),
                        options: Some(options),
                        requested_by: "steve".into(),
                        wait: Some(wait),
                        ..Default::default()
                    })?;

                    let (project_id, explicit_no_project) = encode_project_opt(&candidate.project);
                    let stored_candidate = StoredProposalCandidate {
                        title: candidate.title,
                        goal: candidate.goal,
                        bot_id: candidate.bot,
                        project_id,
                        explicit_no_project,
                        node: candidate.node,
                        node_tags: candidate.node_tags,
                        placement_reason: candidate.placement_reason,
                        placement_why: candidate.placement_why,
                        accept_auto: candidate.accept_auto,
                        requester: candidate.requester,
                        deps: candidate.deps,
                        opening: candidate.opening,
                        files: candidate.files,
                        chat_origin: candidate.chat_origin,
                        kind: None,
                        tags: candidate.tag_ids,
                        source: candidate.source,
                        title_fallback: candidate.title_fallback,
                        links: candidate.links,
                    };
                    item_proposal_repo::insert(
                        w,
                        &NewItemProposal {
                            id: &proposal_id,
                            workspace_id: &ws,
                            fold_key: &fold_key,
                            scope_key: &scope_key,
                            source_ref: &candidate.source_ref,
                            path: candidate.path,
                            decision_id: &dec.id,
                            candidate: &stored_candidate,
                            at: now,
                        },
                    )?;
                    let open_count = item_proposal_repo::count_open(w, &ws)?;
                    if ci_identity.is_some() {
                        metrics::counter!(
                            "steve_github_ci_dedupe_total",
                            "subject" => steve_types::ITEM_PROPOSAL_SUBJECT_TYPE,
                            "outcome" => "created"
                        )
                        .increment(1);
                    }
                    metrics::counter!(
                        "steve_item_intake_total",
                        "path" => path_label,
                        "outcome" => "proposed"
                    )
                    .increment(1);
                    metrics::gauge!("steve_item_proposals_open").set(open_count as f64);
                    Ok(TxOutcome::Return(IntakeOutcome::Proposed {
                        decision_id: dec.id,
                    }))
                }
            }
        })?;

        match tx_outcome {
            TxOutcome::Return(outcome) => Ok(outcome),
            TxOutcome::Created {
                outcome,
                mat,
                spec,
                origin,
            } => {
                self.post_commit_created_item(*mat, &spec, &origin)?;
                Ok(outcome)
            }
        }
    }
}
