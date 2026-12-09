//! Project-level `AGENTS.md` proposals: codebase engineering lessons stay with their project
//! instead of entering personal memories. Each proposal opens a `confirm` decision (`subject_type =
//! "agents_proposal"`) and appears on the project page; confirming records acceptance for a later
//! `AGENTS.md` PR without directly modifying the repository.

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use steve_modules::decisions::{self, DecisionCx, DecisionHandler, DecisionOutcome};
use steve_modules::{ApiError, ApiResult, Body, Caller, Check, Modules};
use steve_store::base::ObjRef;
use steve_store::knowledge::{NewProjectProposal, ProjectProposal, ProjectProposals};
use steve_store::{Decision, DecisionRows, Read, References, W};
use steve_types::{
    CARD_IMPACT_MAX_CHARS, CardOption, CardSource, CardSourceKind, CardTerm, DecisionCard,
    TemplateCardInput, ValidationProfile, attach_missing_terms, build_template_card,
    clip_display_chars, validate_card,
};

use crate::candidates::{EVIDENCE_MAX, Origin, OriginKind};

/// `subject_type` of project `AGENTS.md` / `SKILL.md` proposal decisions.
pub const SUBJECT: &str = "agents_proposal";
/// `project_proposals.kind` for `AGENTS.md` update suggestions.
pub const KIND_AGENTS_MD: &str = "agents_md";
/// `project_proposals.kind` for cross-repo reusable `SKILL.md` methodology suggestions.
pub const KIND_SKILL_MD: &str = "skill_md";
const NOUN: &str = "提议";

/// A proposal ready to be persisted by extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProposal {
    pub project_id: Option<String>,
    pub kind: String,
    pub target_path: String,
    pub text: String,
    pub reason: String,
    pub evidence: String,
    /// Optional structured owner card authored and validated before opening the decision.
    pub card: Option<DecisionCard>,
}

/// Public REST shape for one `AGENTS.md` or `SKILL.md` proposal (`GET /kb/proposals`).
#[derive(Debug, Clone, Serialize)]
pub struct ProposalOut {
    pub id: String,
    pub project_id: Option<String>,
    pub project_name: String,
    pub kind: String,
    pub target_path: String,
    pub text: String,
    pub reason: String,
    pub evidence: String,
    pub origin_kind: String,
    pub origin_id: Option<String>,
    pub origin_label: String,
    pub origin_href: String,
    pub status: String,
    pub decision_id: Option<String>,
    pub writer: String,
    pub created: i64,
    pub updated: i64,
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn origin_href(kind: &str, id: Option<&str>) -> String {
    let Some(id) = id.filter(|s| !s.is_empty()) else {
        return String::new();
    };
    match kind {
        "item" => format!("#/items/{id}"),
        "mail" => steve_types::routes::mail_thread_href(id),
        "space" => format!("#/channels/space/{id}"),
        _ => String::new(),
    }
}

pub(crate) fn proposal_out(c: &mut impl Read, p: &ProjectProposal) -> ApiResult<ProposalOut> {
    let project_name = match p.project_id.as_deref() {
        Some(pid) => References(c)
            .name(&ObjRef::new("project", pid))?
            .unwrap_or_default(),
        None => steve_i18n::t!("knowledge.proposal.skill_target"),
    };
    Ok(ProposalOut {
        id: p.id.clone(),
        project_id: p.project_id.clone(),
        project_name,
        kind: p.kind.clone(),
        target_path: p.target_path.clone(),
        text: p.text.clone(),
        reason: p.reason.clone(),
        evidence: p.evidence.clone(),
        origin_kind: p.origin_kind.clone(),
        origin_id: p.origin_id.clone(),
        origin_label: crate::sources::label_shown(&p.origin_label),
        origin_href: origin_href(&p.origin_kind, p.origin_id.as_deref()),
        status: p.status.clone(),
        decision_id: p.decision_id.clone(),
        writer: p.writer.clone(),
        created: p.created,
        updated: p.updated,
    })
}

/// Clickable origin links for a project/skill proposal card (no raw verbatim quote dumps).
pub fn proposal_sources(
    o: &Origin,
    project_id: Option<&str>,
    target_label: &str,
) -> Vec<CardSource> {
    let mut sources = Vec::new();
    let label = o.label.trim();
    if !label.is_empty() {
        let (kind, href) = match o.kind {
            OriginKind::Item => (
                CardSourceKind::Item,
                (!o.id.trim().is_empty()).then(|| format!("#/items/{}", o.id.trim())),
            ),
            OriginKind::Mail => (
                CardSourceKind::Mail,
                (!o.id.trim().is_empty())
                    .then(|| steve_types::routes::mail_thread_href(o.id.trim())),
            ),
            OriginKind::Space => (
                CardSourceKind::Chat,
                (!o.id.trim().is_empty()).then(|| format!("#/channels/space/{}", o.id.trim())),
            ),
            OriginKind::Chat => (CardSourceKind::Chat, Some("#/".into())),
            OriginKind::Tool => (CardSourceKind::Session, None),
        };
        sources.push(CardSource {
            kind,
            label: label.to_owned(),
            href,
        });
    }
    if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        sources.push(CardSource {
            kind: CardSourceKind::Project,
            label: format!("项目：{target_label}"),
            href: Some(format!("#/projects/{pid}")),
        });
    }
    sources
}

/// Deterministic structured card template for `SKILL.md` / `AGENTS.md` proposals.
pub fn fallback_template_for_proposal(
    o: &Origin,
    p: &NewProposal,
    target_label: &str,
    fallback_used: bool,
) -> TemplateCardInput {
    let topic = clip_display_chars(p.text.trim().trim_end_matches(['。', '.']), 9);
    let target_path = if p.target_path.is_empty() {
        if p.kind == KIND_SKILL_MD {
            "SKILL.md"
        } else {
            "AGENTS.md"
        }
    } else {
        p.target_path.as_str()
    };
    let why = p.reason.trim();
    let sources = proposal_sources(o, p.project_id.as_deref(), target_label);
    if p.kind == KIND_SKILL_MD {
        let title = format!("把「{topic}」存成通用技能？");
        let impact = "同意后，以后遇到同类任务的助手都会按这套步骤处理".to_owned();
        let mut body = format!(
            "- **拟定做法**：{}\n- **适用范围**：跨项目同类任务",
            p.text.trim()
        );
        if !why.is_empty() {
            body.push_str(&format!("\n- **为什么保留**：{why}"));
        }
        body.push_str(&format!("\n- **写入位置**：`{target_path}`（跨项目共享）"));
        TemplateCardInput {
            title,
            impact,
            body,
            sources,
            options: vec![
                CardOption {
                    id: "yes".into(),
                    label: "存成技能".into(),
                    effect: "写入通用技能手册，后续同类任务直接复用".into(),
                    recommended: true,
                },
                CardOption {
                    id: "no".into(),
                    label: "不用".into(),
                    effect: "放弃这条建议，不改动通用技能手册".into(),
                    recommended: false,
                },
            ],
            terms: vec![CardTerm {
                term: "SKILL.md".into(),
                plain: "跨项目通用技能手册：记住后以后同类任务都会先参考这里".into(),
            }],
            allow_free_text: false,
            fallback_used,
        }
    } else {
        let title = format!("把「{topic}」写入项目规范？");
        let impact = clip_display_chars(
            &format!("同意后，以后在「{target_label}」工作的助手都会遵守"),
            CARD_IMPACT_MAX_CHARS,
        );
        let mut body = format!(
            "- **拟定规范**：{}\n- **目标项目**：{target_label}",
            p.text.trim()
        );
        if !why.is_empty() {
            body.push_str(&format!("\n- **为什么保留**：{why}"));
        }
        body.push_str(&format!("\n- **写入位置**：`{target_path}`"));
        TemplateCardInput {
            title,
            impact,
            body,
            sources,
            options: vec![
                CardOption {
                    id: "yes".into(),
                    label: "写入项目规范".into(),
                    effect: "记录到该项目的协作规范待合入清单里".into(),
                    recommended: true,
                },
                CardOption {
                    id: "no".into(),
                    label: "不用".into(),
                    effect: "放弃这条建议，不修改项目规范文件".into(),
                    recommended: false,
                },
            ],
            terms: vec![CardTerm {
                term: "AGENTS.md".into(),
                plain: "项目协作规范：记录这个代码库的开发、构建与测试约束".into(),
            }],
            allow_free_text: false,
            fallback_used,
        }
    }
}

fn has_exact_proposal_option_ids(options: &[CardOption]) -> bool {
    options.len() == 2
        && options.iter().any(|opt| opt.id == "yes")
        && options.iter().any(|opt| opt.id == "no")
}

/// Persists a project `AGENTS.md` or cross-repo `SKILL.md` proposal and opens its `confirm` decision.
pub fn propose_in(tx: &mut W<'_>, o: &Origin, p: &NewProposal) -> ApiResult<ProjectProposal> {
    let evidence = cut(&p.evidence, EVIDENCE_MAX);
    let origin_id = (!o.id.is_empty()).then_some(o.id.as_str());
    let target_path = if p.target_path.is_empty() {
        if p.kind == KIND_SKILL_MD {
            "SKILL.md"
        } else {
            "AGENTS.md"
        }
    } else {
        p.target_path.as_str()
    };
    let mut row = ProjectProposals(tx).create(
        &o.ws,
        &NewProjectProposal {
            project_id: p.project_id.as_deref(),
            kind: &p.kind,
            target_path,
            text: &p.text,
            reason: &p.reason,
            evidence: &evidence,
            origin_kind: o.kind.code(),
            origin_id,
            origin_label: &o.label,
            writer: &o.writer,
            created_by: &o.user,
        },
    )?;
    let target_label = match p.project_id.as_deref() {
        Some(pid) => References(tx)
            .name(&ObjRef::new("project", pid))?
            .unwrap_or_else(|| pid.to_string()),
        None => steve_i18n::t!("knowledge.proposal.skill_target"),
    };
    let fallback = fallback_template_for_proposal(o, p, &target_label, false);
    let card = match p.card.as_ref() {
        Some(authored) => {
            let mut c = authored.clone();
            if c.sources.is_empty() {
                c.sources = fallback.sources.clone();
            }
            if !has_exact_proposal_option_ids(&c.options) {
                c.options = fallback.options.clone();
                c.fallback_used = true;
            }
            attach_missing_terms(&mut c);
            if validate_card(&c, ValidationProfile::SystemBuilt).is_ok() {
                c
            } else {
                build_template_card(&TemplateCardInput {
                    fallback_used: true,
                    ..fallback
                })
            }
        }
        None => build_template_card(&fallback),
    };
    let mut nd = decisions::confirm(&o.ws, SUBJECT, &row.id, &card.title, &o.writer);
    nd.draft = (!card.body.is_empty()).then(|| card.body.clone());
    nd.options = Some(card.options.iter().map(|opt| opt.id.clone()).collect());
    nd.session_id = o.session_id.clone();
    nd.source = Some(steve_store::DecisionSource::Record);
    nd.card = Some(card);
    let d = DecisionRows(tx).open(&nd)?;
    ProjectProposals(tx).set_decision_id(&row.id, Some(&d.id))?;
    row.decision_id = Some(d.id);
    tx.audit(
        &o.ws,
        &o.writer,
        "project_proposal.create",
        &row.id,
        &json!({
            "project_id": p.project_id,
            "kind": p.kind,
            "origin": o.kind.code(),
            "origin_id": o.id,
        }),
    )?;
    crate::state::emit_change(tx, &o.ws, &row.id);
    metrics::counter!("steve_knowledge_proposals_total", "action" => "created").increment(1);
    Ok(row)
}

fn pending_proposal(c: &mut impl Read, ws: &str, id: &str) -> ApiResult<ProjectProposal> {
    match ProjectProposals(c).get(id)? {
        Some(p) if p.workspace_id == ws && p.status == "pending" => Ok(p),
        Some(p) if p.workspace_id == ws => Err(ApiError::conflict(steve_i18n::t!(
            "knowledge.proposal.already_handled"
        ))),
        _ => Err(ApiError::not_found(NOUN)),
    }
}

/// Applies `yes` (`accepted`) or `no` (`dismissed`) to a pending proposal.
pub fn answer(
    tx: &mut W<'_>,
    ws: &str,
    actor: &str,
    id: &str,
    choice: &str,
) -> ApiResult<ProjectProposal> {
    let row = pending_proposal(tx, ws, id)?;
    let (status, action) = match choice {
        "yes" => ("accepted", "accepted"),
        "no" => ("dismissed", "dismissed"),
        _ => return Err(ApiError::invalid("choice")),
    };
    ProjectProposals(tx).set_status(&row.id, status)?;
    tx.audit(
        ws,
        actor,
        &format!("project_proposal.{action}"),
        &row.id,
        &json!({ "project_id": row.project_id, "kind": row.kind }),
    )?;
    crate::state::emit_change(tx, ws, &row.id);
    metrics::counter!("steve_knowledge_proposals_total", "action" => action).increment(1);
    ProjectProposals(tx)
        .get(&row.id)?
        .ok_or_else(|| ApiError::not_found(NOUN))
}

/// Decision handler for `subject_type = "agents_proposal"`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AgentsProposalDecisions;

impl DecisionHandler for AgentsProposalDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        answer(tx, cx.ws, cx.actor, &d.subject_id, cx.choice)?;
        Ok(decisions::choice_result(cx).into())
    }

    fn before_undo(&self, tx: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        let Some(p) = ProjectProposals(tx).get(&d.subject_id)? else {
            return Err(ApiError::not_found(NOUN));
        };
        if p.workspace_id != d.workspace_id {
            return Err(ApiError::not_found(NOUN));
        }
        ProjectProposals(tx).set_status(&p.id, "pending")?;
        crate::state::emit_change(tx, &d.workspace_id, &p.id);
        Ok(())
    }

    fn expire(&self, tx: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        if let Some(p) = ProjectProposals(tx).get(&d.subject_id)?
            && p.workspace_id == d.workspace_id
            && p.status == "pending"
        {
            ProjectProposals(tx).set_status(&p.id, "dismissed")?;
            crate::state::emit_change(tx, &d.workspace_id, &p.id);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- REST

pub fn routes() -> Router<Modules> {
    Router::new()
        .route("/kb/proposals", get(list_route))
        .route("/kb/proposals/{id}/resolve", post(resolve_route))
}

#[derive(Debug, Default, Deserialize)]
pub struct ProposalsParams {
    pub project_id: Option<String>,
    pub status: Option<String>,
}

async fn list_route(
    State(m): State<Modules>,
    who: Caller,
    Query(p): Query<ProposalsParams>,
) -> ApiResult<Json<Vec<ProposalOut>>> {
    m.blocking(move |m| list(m, &who, &p).map(Json)).await
}

#[derive(Debug, Deserialize)]
pub struct ResolveProposalBody {
    pub choice: String,
}

async fn resolve_route(
    State(m): State<Modules>,
    who: Caller,
    Path(id): Path<String>,
    Body(b): Body<ResolveProposalBody>,
) -> ApiResult<Json<ProposalOut>> {
    m.blocking(move |m| resolve_one(m, &who, &id, &b.choice).map(Json))
        .await
}

pub fn list(m: &Modules, who: &Caller, p: &ProposalsParams) -> ApiResult<Vec<ProposalOut>> {
    if let Some(st) = p.status.as_deref().filter(|s| !s.is_empty()) {
        Check::new()
            .one_of("status", st, &["pending", "accepted", "dismissed"])
            .done()?;
    }
    crate::read_api(&m.store, |c| {
        let rows =
            ProjectProposals(c).list(&who.ws, p.project_id.as_deref(), p.status.as_deref())?;
        rows.iter().map(|r| proposal_out(c, r)).collect()
    })
}

pub fn resolve_one(m: &Modules, who: &Caller, id: &str, choice: &str) -> ApiResult<ProposalOut> {
    Check::new()
        .one_of("choice", choice, &["yes", "no"])
        .done()?;
    let existing = crate::read_api(&m.store, |c| pending_proposal(c, &who.ws, id))?;
    if let Some(dec_id) = existing.decision_id.as_deref() {
        let dec = crate::read_api(&m.store, |c| {
            Ok::<_, ApiError>(DecisionRows(c).get(dec_id)?)
        })?;
        if let Some(d) = dec
            && d.status == steve_types::DecisionStatus::Open
        {
            decisions::resolve(m, who, dec_id, d.revision, choice, "")?;
        } else {
            m.store
                .write(|tx| answer(tx, &who.ws, &who.me, id, choice))?;
        }
    } else {
        m.store
            .write(|tx| answer(tx, &who.ws, &who.me, id, choice))?;
    }
    crate::read_api(&m.store, |c| {
        let row = ProjectProposals(c)
            .get(id)?
            .ok_or_else(|| ApiError::not_found(NOUN))?;
        proposal_out(c, &row)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proposal_option_id_guard_requires_exact_yes_and_no_set() {
        let opt = |id: &str| CardOption {
            id: id.into(),
            label: "存成技能".into(),
            effect: "写入通用技能目录".into(),
            recommended: false,
        };
        assert!(has_exact_proposal_option_ids(&[opt("yes"), opt("no")]));
        assert!(has_exact_proposal_option_ids(&[opt("no"), opt("yes")]));
        assert!(!has_exact_proposal_option_ids(&[
            opt("save_skill"),
            opt("skip")
        ]));
        assert!(!has_exact_proposal_option_ids(&[opt("yes"), opt("yes")]));
        assert!(!has_exact_proposal_option_ids(&[
            opt("yes"),
            opt("no"),
            opt("later")
        ]));
    }

    #[test]
    fn propose_in_replaces_drifted_option_ids_with_answerable_yes_no() {
        let dir = tempfile::tempdir().unwrap();
        let store = steve_store::Store::open(
            dir.path().join("proposals.sqlite3"),
            steve_store::NoPublisher,
        )
        .unwrap();
        let origin = Origin {
            ws: "default".into(),
            kind: OriginKind::Item,
            id: "ST-746".into(),
            label: "ST-746 提议测试".into(),
            writer: "steve".into(),
            user: "owner".into(),
            default_level: steve_store::base::Level::Reasoning,
            item_id: Some("ST-746".into()),
            session_id: None,
            origin_class: steve_store::knowledge::OriginClass::OwnerExplicit,
            source_tier: steve_store::knowledge::SourceTrustTier::Tier1Owner,
        };
        let drifted_card = DecisionCard {
            title: "把这条方法存成技能？".into(),
            impact: "同意后，以后同类任务都复用这套排查流程。".into(),
            body: "- **步骤**：先复现再修根因".into(),
            sources: vec![],
            options: vec![
                CardOption {
                    id: "skip".into(),
                    label: "暂不保存".into(),
                    effect: "放弃这次技能建议".into(),
                    recommended: false,
                },
                CardOption {
                    id: "save_skill".into(),
                    label: "存成通用技能".into(),
                    effect: "写入 SKILL.md 供后续复用".into(),
                    recommended: true,
                },
            ],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        };
        let proposal = NewProposal {
            project_id: None,
            kind: KIND_SKILL_MD.into(),
            target_path: "SKILL.md".into(),
            text: "先复现再修根因".into(),
            reason: "减少误改".into(),
            evidence: "复现后一次修通".into(),
            card: Some(drifted_card),
        };
        let (row, decision) = store
            .write(|tx| {
                if steve_store::Workspaces(tx).name("default")?.is_none() {
                    steve_store::Workspaces(tx).insert("default", "Default", 1)?;
                }
                let row = propose_in(tx, &origin, &proposal)?;
                let dec = DecisionRows(tx)
                    .get(row.decision_id.as_deref().unwrap())?
                    .unwrap();
                Ok::<_, ApiError>((row, dec))
            })
            .unwrap();
        assert_eq!(decision.options, vec!["yes", "no"]);
        let card = decision.card.expect("stored card");
        assert!(card.fallback_used);
        let ids: Vec<&str> = card.options.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, vec!["yes", "no"]);
        // Verify option labels were reset from fallback (never inverted from reversed model output).
        assert_ne!(card.options[0].label, "暂不保存");
        assert!(
            store
                .write(|tx| answer(tx, "default", "owner", &row.id, "yes"))
                .is_ok()
        );
    }
}
