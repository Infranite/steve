//! Decision views. Hot: `status = 'open'`.
use sea_query::{
    Alias, Expr, ExprTrait, Func, IntoColumnRef, JoinType, Order, Query, SelectStatement,
};
use steve_types::{
    DecisionPrompt, DecisionStatus, DecisionTier, DecisionView, FoldReason, Millis, RawJson, Said,
};

use super::{CHUNK, decision_chat};
use crate::contract::{Json, Row};
use crate::{Read, Result};

mod schema {
    use sea_query::Iden;

    #[derive(Iden, Clone, Copy)]
    pub enum Decisions {
        Table,
        Id,
        WorkspaceId,
        Kind,
        SubjectType,
        SubjectId,
        ItemId,
        SessionId,
        Question,
        Draft,
        Options,
        Status,
        Result,
        RequestedBy,
        Created,
        Resolved,
        Undo,
        Revision,
        QuestionTemplate,
        WaitOwner,
        WaitStartedAt,
        WaitDeadline,
        WaitOnTimeout,
        ResolvedBy,
        Card,
    }

    #[derive(Iden, Clone, Copy)]
    pub enum ChanMessages {
        Table,
        Id,
        SpaceId,
    }

    #[derive(Iden, Clone, Copy)]
    pub enum Spaces {
        Table,
        Id,
        WorkspaceId,
    }
}
use schema::ChanMessages as M;
use schema::Decisions as D;
use schema::Spaces as S;

/// The `subject_type` of a decision about a chat message (steve-channels `respond::SUBJECT_MESSAGE`).
pub const ABOUT_CHAT_MESSAGE: &str = "chan_message";

/// High-stakes or irreversible decision kinds that justify interrupting the owner in "待我决定".
/// Low-risk / informational kinds (`signal`, `party_merge`, `steward`, `attr_value`, `attr_def`,
/// `mem`, etc.) fall outside this whitelist and fold into passive review (`DecisionTier::Folded`).
fn is_decide_kind(d: &DecisionView) -> bool {
    if d.kind == "fail" {
        return true;
    }
    match d.subject_type.as_str() {
        // Permission approvals
        "tool_call"
        | "secret_use"
        | "connection"
        | "plugin_install"
        | steve_types::NODE_ACTION_SUBJECT => true,
        // Outbound approvals & channel handoff asks
        ABOUT_CHAT_MESSAGE => d.kind == "ask",
        "mail_draft"
        | "gh_pr_open"
        | "gh_issue_open"
        | "gh_pr_merge"
        | "gh_comment"
        | steve_types::GH_CI_RERUN
        | "release" => true,
        // Delivery acceptance, design gate, blocking item questions & effectful actions
        "design_implementation" | "question" | "action" | steve_types::UNPUSHED_COMMITS => true,
        "item" => matches!(d.kind.as_str(), "accept" | "ask" | "approve" | "propose"),
        steve_types::ITEM_PROPOSAL_SUBJECT_TYPE => {
            d.kind == "propose"
                && matches!(
                    &d.question,
                    Said::Key {
                        template: DecisionPrompt::ItemProposal(p),
                    } if p.tier_decide
                )
        }
        // Bot creation / placement decisions & Project <-> Node binding gates
        "no_executor"
        | "handoff_unavailable"
        | "agents_proposal"
        | steve_types::PROJECT_NODE_ACCESS_ALERT_SUBJECT
        | steve_types::PROJECT_NODE_BINDING_PROPOSAL_SUBJECT => true,
        steve_types::GOAL_PROPOSAL_SUBJECT_TYPE
        | steve_types::ATTENTION_TYPE_REVIEW_SUBJECT_TYPE => d.kind == "propose",
        // Failures & stalls
        "stall" | "turn_stall" | "session_start" | steve_types::HEALTH_ALERT => true,
        // High-risk flow approvals & run budget/recovery gates
        "flow_step" | "flow_run" => true,
        // Low-disk cleanup alerts requiring owner action
        steve_types::DISK_LOW => true,
        _ => false,
    }
}

fn tier(
    d: &DecisionView,
    starred: bool,
    replied: bool,
    unsendable: bool,
    recovery: bool,
    escalated: bool,
) -> (DecisionTier, Option<FoldReason>) {
    let chat = d.subject_type == ABOUT_CHAT_MESSAGE;
    let draft = chat && d.kind == "approve";
    if matches!(
        d.status,
        DecisionStatus::Expired | DecisionStatus::Superseded
    ) {
        (DecisionTier::Folded, Some(FoldReason::Expired))
    } else if chat && (d.kind == "fail" || starred || recovery) {
        (DecisionTier::Decide, None)
    } else if replied {
        (DecisionTier::Folded, Some(FoldReason::Replied))
    } else if draft && unsendable {
        (DecisionTier::Folded, Some(FoldReason::Unsendable))
    } else if draft && d.status == DecisionStatus::Open {
        if escalated {
            (DecisionTier::Decide, None)
        } else {
            (DecisionTier::Draft, None)
        }
    } else if is_decide_kind(d) {
        (DecisionTier::Decide, None)
    } else {
        (DecisionTier::Folded, Some(FoldReason::LowPriority))
    }
}

fn d(c: D) -> Expr {
    Expr::col((D::Table, c).into_column_ref())
}

pub struct DecisionViews<'a, C>(pub(super) &'a mut C);

/// A position in the settled decisions, newest first: `<resolved>:<id>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettledCursor {
    pub resolved: i64,
    pub id: String,
}

impl SettledCursor {
    pub fn parse(s: &str) -> Option<Self> {
        let (at, id) = s.split_once(':')?;
        Some(Self {
            resolved: at.parse().ok()?,
            id: id.to_owned(),
        })
    }
}

impl std::fmt::Display for SettledCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.resolved, self.id)
    }
}

/// One page of a workspace's settled decisions (resolved or expired), newest first.
#[derive(Debug, Clone)]
pub struct DecisionPage {
    /// Only those settled after this (ms).
    pub since: i64,
    pub before: Option<SettledCursor>,
    pub limit: u32,
}

fn select() -> SelectStatement {
    let mut q = Query::select();
    q.columns(
        [
            D::Id,
            D::WorkspaceId,
            D::Kind,
            D::SubjectType,
            D::SubjectId,
            D::ItemId,
            D::SessionId,
            D::Question,
            D::Draft,
            D::Options,
            D::Status,
            D::Result,
            D::RequestedBy,
            D::Created,
            D::Resolved,
            D::Undo,
        ]
        .map(|c| (D::Table, c)),
    )
    .expr(decision_chat::conversation())
    .expr(decision_chat::starred())
    .expr(Expr::cust(
        "c.id IS NULL OR c.status = 'revoked' OR s.status = 'left'
         OR m.direction <> 'out' OR m.status <> 'draft' OR m.decision_id IS NULL
         OR m.decision_id <> decisions.id",
    ))
    .column((D::Table, D::Revision))
    .column((D::Table, D::QuestionTemplate))
    .column((D::Table, D::WaitOwner))
    .column((D::Table, D::WaitStartedAt))
    .column((D::Table, D::WaitDeadline))
    .column((D::Table, D::WaitOnTimeout))
    .column((D::Table, D::ResolvedBy))
    .column((D::Table, D::Card))
    .expr(Func::coalesce([
        Expr::col((Alias::new("gp"), Alias::new("owner"))),
        Expr::col((Alias::new("atr"), Alias::new("owner"))),
    ]))
    .from(D::Table)
    .join_as(
        JoinType::LeftJoin,
        M::Table,
        Alias::new("m"),
        Expr::cust("m.id = decisions.subject_id AND m.workspace_id = decisions.workspace_id")
            .and(d(D::SubjectType).eq(ABOUT_CHAT_MESSAGE)),
    )
    .join_as(
        JoinType::LeftJoin,
        S::Table,
        Alias::new("s"),
        Expr::cust("s.id = m.space_id AND s.workspace_id = decisions.workspace_id"),
    )
    .join_as(
        JoinType::LeftJoin,
        Alias::new("connections"),
        Alias::new("c"),
        Expr::cust("c.id = s.connection_id"),
    )
    .join_as(
        JoinType::LeftJoin,
        Alias::new("goal_proposals"),
        Alias::new("gp"),
        Expr::cust("gp.id = decisions.subject_id AND gp.workspace_id = decisions.workspace_id")
            .and(d(D::SubjectType).eq(steve_types::GOAL_PROPOSAL_SUBJECT_TYPE)),
    )
    .join_as(
        JoinType::LeftJoin,
        Alias::new("attention_type_reviews"),
        Alias::new("atr"),
        Expr::cust("atr.id = decisions.subject_id AND atr.workspace_id = decisions.workspace_id")
            .and(d(D::SubjectType).eq(steve_types::ATTENTION_TYPE_REVIEW_SUBJECT_TYPE)),
    );
    decision_chat::join_source(&mut q);
    q
}

struct Candidate {
    view: DecisionView,
    recovery: bool,
    escalated: bool,
    starred: bool,
    unsendable: bool,
}

fn candidate(r: &Row<'_>) -> Result<Candidate> {
    let status = crate::decision_repo::decode_status(r, 10)?;
    let resolved: Option<i64> = r.get(14)?;
    // JSON written by the store; a value that is not JSON reads as nothing rather than failing
    // every view of the workspace
    let result: Option<String> = r.get(11)?;
    let undo = r
        .get::<Option<Json<crate::DecisionUndo>>>(15)?
        .map(|undo| undo.0);
    let undo_until = crate::decision_repo::undo_until(status, resolved, undo.as_ref());
    let options: Option<Json<Vec<String>>> = r.get(9).ok();
    let id: String = r.get(0)?;
    let (kind, subject_type): (String, String) = (r.get(2)?, r.get(3)?);
    let parsed_result = ((subject_type == ABOUT_CHAT_MESSAGE || subject_type == "release")
        && kind == "approve")
        .then(|| {
            result
                .as_deref()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        })
        .flatten();
    let recovery = parsed_result.as_ref().and_then(|r| {
        r.get("recovery_review")
            .and_then(serde_json::Value::as_bool)
    }) == Some(true);
    let escalated = parsed_result
        .as_ref()
        .and_then(|r| r.get("escalated").and_then(serde_json::Value::as_bool))
        == Some(true);
    let release_status = (subject_type == "release" && kind == "approve")
        .then(|| super::items::decode_release_status(&id, status.as_str(), parsed_result.as_ref()))
        .flatten();
    let wait =
        crate::wait_repo::decode_contract(r.get(21)?, r.get(22)?, r.get(23)?, r.get(24)?).ok();
    let subject_id: String = r.get(4)?;
    let item_id_raw: Option<String> = r.get(5)?;
    let session_id_raw: Option<String> = r.get(6)?;
    let raw_question: String = r.get(7)?;
    let draft: String = r.get(8)?;
    let options_vec = options.map(|o| o.0).unwrap_or_default();
    let template_opt = r.get::<Option<Json<DecisionPrompt>>>(20)?.map(|v| v.0);
    let stored_card = r
        .get::<Option<Json<steve_types::DecisionCard>>>(26)
        .ok()
        .flatten()
        .map(|v| v.0);
    let card = crate::card_fallback::card_for_view(
        stored_card,
        &kind,
        &subject_type,
        &subject_id,
        item_id_raw.as_deref(),
        session_id_raw.as_deref(),
        &raw_question,
        template_opt.as_ref(),
        &draft,
        &options_vec,
    );
    let view = DecisionView {
        id: id.into(),
        revision: r.get(19)?,
        ws: r.get::<String>(1)?.into(),
        kind,
        subject_type,
        subject_id,
        item_id: item_id_raw.map(Into::into),
        session_id: session_id_raw.map(Into::into),
        question: match template_opt {
            Some(template) => Said::Key { template },
            None => Said::Raw { text: raw_question },
        },
        draft,
        options: options_vec,
        result: result.and_then(|s| RawJson::from_str(&s).ok()),
        requested_by: r.get(12)?,
        resolved_by: r.get(25)?,
        created: Millis(r.get(13)?),
        resolved: resolved.map(Millis),
        undo_until: undo_until.map(Millis),
        status,
        space_id: r.get::<Option<String>>(16)?.map(Into::into),
        tier: DecisionTier::Decide,
        folded: None,
        wait,
        release_status,
        card,
        owner_user: r.get(27)?,
    };
    Ok(Candidate {
        view,
        recovery,
        escalated,
        starred: r.get(17)?,
        unsendable: r.get::<Option<bool>>(18)?.unwrap_or(false),
    })
}

impl<C: Read> DecisionViews<'_, C> {
    fn read(&mut self, q: &SelectStatement) -> Result<Vec<DecisionView>> {
        let rows = self.0.all(q, candidate)?;
        let ids = rows
            .iter()
            .filter(|r| {
                let d = &r.view;
                d.status == DecisionStatus::Open
                    && d.subject_type == ABOUT_CHAT_MESSAGE
                    && d.kind != "fail"
                    && !r.starred
                    && !r.recovery
            })
            .map(|r| r.view.id.as_str())
            .collect::<Vec<_>>();
        let replied = decision_chat::replied(self.0, &ids)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let mut view = r.view;
                (view.tier, view.folded) = tier(
                    &view,
                    r.starred,
                    replied.contains(view.id.as_str()),
                    r.unsendable,
                    r.recovery,
                    r.escalated,
                );
                view
            })
            .collect())
    }

    /// Every workspace's open decisions, oldest first (loading and rebuilding the projection).
    pub fn open(&mut self) -> Result<Vec<DecisionView>> {
        self.read(
            select()
                .and_where(d(D::Status).eq("open"))
                .order_by((D::Table, D::Created), Order::Asc)
                .order_by((D::Table, D::Id), Order::Asc),
        )
    }

    /// Open decisions in `ws` created strictly after `since`, oldest first.
    pub fn open_in_workspace_since(&mut self, ws: &str, since: i64) -> Result<Vec<DecisionView>> {
        self.read(
            select()
                .and_where(d(D::WorkspaceId).eq(ws))
                .and_where(d(D::Status).eq("open"))
                .and_where(d(D::Created).gt(since))
                .order_by((D::Table, D::Created), Order::Asc)
                .order_by((D::Table, D::Id), Order::Asc),
        )
    }

    /// The decisions `ids` of workspace `ws` that exist, in any status.
    pub fn of(&mut self, ws: &str, ids: &[String]) -> Result<Vec<DecisionView>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(CHUNK) {
            out.extend(
                self.read(
                    select()
                        .and_where(d(D::WorkspaceId).eq(ws))
                        .and_where(d(D::Id).is_in(chunk.iter().map(String::as_str))),
                )?,
            );
        }
        Ok(out)
    }

    /// An item's decisions, oldest first.
    pub fn of_item(&mut self, ws: &str, item: &str) -> Result<Vec<DecisionView>> {
        self.read(
            select()
                .and_where(d(D::WorkspaceId).eq(ws))
                .and_where(d(D::ItemId).eq(item))
                .order_by((D::Table, D::Created), Order::Asc)
                .order_by((D::Table, D::Id), Order::Asc),
        )
    }

    /// The open decisions about a message in the conversation of space `space` (every space of
    /// the same chat: your own account and a bot see one chat as two spaces).
    pub fn open_about_chat(&mut self, ws: &str, space: &str) -> Result<Vec<String>> {
        let chat = Query::select()
            .column((S::Table, S::Id))
            .from(S::Table)
            .and_where(Expr::col((S::Table, S::WorkspaceId)).eq(ws))
            .and_where(
                Expr::col((S::Table, S::Id)).eq(space).or(
                    Expr::cust_with_expr(
                        "EXISTS (SELECT 1 FROM spaces changed WHERE changed.id = ? AND
                          changed.workspace_id = spaces.workspace_id AND changed.system_id = spaces.system_id AND
                          changed.external_id = spaces.external_id)",
                        Expr::val(space),
                    ),
                ),
            )
            .to_owned();
        self.0.all(
            Query::select()
                .column((D::Table, D::Id))
                .from(D::Table)
                .inner_join(
                    M::Table,
                    Expr::col((M::Table, M::Id)).equals((D::Table, D::SubjectId)),
                )
                .and_where(d(D::WorkspaceId).eq(ws))
                .and_where(d(D::Status).eq("open"))
                .and_where(d(D::SubjectType).eq(ABOUT_CHAT_MESSAGE))
                .and_where(Expr::col((M::Table, M::SpaceId)).in_subquery(chat)),
            |r| r.get(0),
        )
    }

    /// Every open decision about a chat message in `ws`.
    pub fn open_about_chats(&mut self, ws: &str) -> Result<Vec<String>> {
        self.0.all(
            Query::select()
                .column(D::Id)
                .from(D::Table)
                .and_where(Expr::col(D::WorkspaceId).eq(ws))
                .and_where(Expr::col(D::Status).eq("open"))
                .and_where(Expr::col(D::SubjectType).eq(ABOUT_CHAT_MESSAGE)),
            |r| r.get(0),
        )
    }

    /// One page of the settled decisions, and where the next one starts.
    pub fn settled(
        &mut self,
        ws: &str,
        p: &DecisionPage,
    ) -> Result<(Vec<DecisionView>, Option<SettledCursor>)> {
        // Apply the cursor and limit before reading channel facts for the selected decisions.
        let mut ids = Query::select();
        ids.column(D::Id)
            .from(D::Table)
            .and_where(d(D::WorkspaceId).eq(ws))
            .and_where(d(D::Status).ne("open"))
            .and_where(d(D::Resolved).gt(p.since))
            .order_by((D::Table, D::Resolved), Order::Desc)
            .order_by((D::Table, D::Id), Order::Desc)
            .limit(u64::from(p.limit) + 1);
        if let Some(b) = &p.before {
            ids.and_where(
                d(D::Resolved).lt(b.resolved).or(d(D::Resolved)
                    .eq(b.resolved)
                    .and(d(D::Id).lt(b.id.as_str()))),
            );
        }
        let mut query = select();
        query
            .and_where(d(D::Id).in_subquery(ids))
            .order_by((D::Table, D::Resolved), Order::Desc)
            .order_by((D::Table, D::Id), Order::Desc);
        let mut views = self.read(&query)?;
        let next = (views.len() > p.limit as usize).then(|| {
            views.truncate(p.limit as usize);
            let last = views.last().expect("a full page");
            SettledCursor {
                resolved: last.resolved.map_or(0, |m| m.0),
                id: last.id.to_string(),
            }
        });
        Ok((views, next))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(kind: &str, subject_type: &str) -> DecisionView {
        DecisionView {
            id: "dec_1".into(),
            revision: 0,
            ws: "default".into(),
            kind: kind.into(),
            subject_type: subject_type.into(),
            subject_id: "sub_1".into(),
            item_id: None,
            session_id: None,
            question: Said::Raw { text: "q".into() },
            draft: String::new(),
            options: vec![],
            result: None,
            requested_by: "steve".into(),
            resolved_by: None,
            created: Millis(1),
            resolved: None,
            undo_until: None,
            status: DecisionStatus::Open,
            space_id: None,
            tier: DecisionTier::Decide,
            folded: None,
            wait: None,
            release_status: None,
            card: crate::card_fallback::synthesize_card(
                kind,
                subject_type,
                "sub_1",
                None,
                None,
                "q",
                None,
                "",
                &[],
                false,
            ),
            owner_user: None,
        }
    }

    #[test]
    fn goal_proposal_visibility_fails_closed_for_non_owners_and_orphans() {
        let shared = sample("ask", "item");
        assert!(!shared.is_member_scoped());
        assert!(shared.is_visible_to(Some("u1")));
        assert!(shared.is_visible_to(None));

        let mut scoped_other = sample("ask", "item");
        scoped_other.owner_user = Some("u1".into());
        assert!(scoped_other.is_member_scoped());
        assert!(scoped_other.is_visible_to(Some("u1")));
        assert!(!scoped_other.is_visible_to(Some("u2")));
        assert!(!scoped_other.is_visible_to(None));

        let mut owned_gp = sample("propose", steve_types::GOAL_PROPOSAL_SUBJECT_TYPE);
        owned_gp.owner_user = Some("u1".into());
        assert!(owned_gp.is_member_scoped());
        assert!(owned_gp.is_visible_to(Some("u1")));
        assert!(!owned_gp.is_visible_to(Some("u2")));
        assert!(!owned_gp.is_visible_to(None));

        let orphan_gp = sample("propose", steve_types::GOAL_PROPOSAL_SUBJECT_TYPE);
        assert!(orphan_gp.is_member_scoped());
        assert!(!orphan_gp.is_visible_to(Some("u1")));
        assert!(!orphan_gp.is_visible_to(None));
    }

    #[test]
    fn high_stakes_whitelist_decides_and_low_risk_kinds_fold() {
        for (kind, subject) in [
            ("approve", "tool_call"),
            ("approve", "secret_use"),
            ("approve", "connection"),
            ("approve", "plugin_install"),
            ("approve", "mail_draft"),
            ("approve", "gh_pr_open"),
            ("approve", "gh_issue_open"),
            ("approve", "gh_pr_merge"),
            ("approve", "gh_comment"),
            ("propose", steve_types::GH_CI_RERUN),
            ("approve", "release"),
            ("accept", "item"),
            ("ask", "design_implementation"),
            ("ask", steve_types::UNPUSHED_COMMITS),
            ("ask", "question"),
            ("approve", "action"),
            ("propose", "item"),
            ("ask", "no_executor"),
            ("ask", "handoff_unavailable"),
            ("propose", "agents_proposal"),
            ("propose", steve_types::GOAL_PROPOSAL_SUBJECT_TYPE),
            ("ask", "stall"),
            ("ask", "turn_stall"),
            ("fail", "session_start"),
            ("fail", "anything"),
            ("approve", "flow_step"),
            ("ask", "flow_run"),
            ("ask", steve_types::DISK_LOW),
            ("ask", ABOUT_CHAT_MESSAGE),
        ] {
            let view = sample(kind, subject);
            assert_eq!(
                tier(&view, false, false, false, false, false),
                (DecisionTier::Decide, None),
                "{kind}/{subject} should be Decide"
            );
        }

        for (kind, subject) in [
            ("ask", "signal"),
            ("propose", "party_merge"),
            ("confirm", "steward"),
            ("confirm", "attr_value"),
            ("confirm", "attr_def"),
            ("confirm", "mem"),
            ("ask", "space"),
        ] {
            let view = sample(kind, subject);
            assert_eq!(
                tier(&view, false, false, false, false, false),
                (DecisionTier::Folded, Some(FoldReason::LowPriority)),
                "{kind}/{subject} should fold as LowPriority"
            );
        }
    }

    #[test]
    fn escalated_chat_draft_surfaces_as_decide_until_folded() {
        let open_draft = sample("approve", ABOUT_CHAT_MESSAGE);
        assert_eq!(
            tier(&open_draft, false, false, false, false, false),
            (DecisionTier::Draft, None),
        );
        assert_eq!(
            tier(&open_draft, false, false, false, false, true),
            (DecisionTier::Decide, None),
        );
        // Replying, becoming unsendable, or expiring still folds an escalated draft.
        assert_eq!(
            tier(&open_draft, false, true, false, false, true),
            (DecisionTier::Folded, Some(FoldReason::Replied)),
        );
        assert_eq!(
            tier(&open_draft, false, false, true, false, true),
            (DecisionTier::Folded, Some(FoldReason::Unsendable)),
        );
        let mut expired = open_draft;
        expired.status = DecisionStatus::Expired;
        assert_eq!(
            tier(&expired, false, false, false, false, true),
            (DecisionTier::Folded, Some(FoldReason::Expired)),
        );

        let mut expired_chat_fail = sample("fail", ABOUT_CHAT_MESSAGE);
        expired_chat_fail.status = DecisionStatus::Expired;
        assert_eq!(
            tier(&expired_chat_fail, false, false, false, false, false),
            (DecisionTier::Folded, Some(FoldReason::Expired)),
        );
    }

    #[test]
    fn item_proposal_tiers_only_decide_flag_as_decide() {
        let prompt = |tier_decide: bool| {
            DecisionPrompt::ItemProposal(Box::new(steve_types::ItemProposalPrompt {
                path: steve_types::ItemIntakePath::BotNotice,
                source_ref: steve_types::SourceRef::ChannelSpace {
                    connection_id: "con_1".into(),
                    adapter: "feishu_user".into(),
                    space_id: "sp_1".into(),
                    thread_id: None,
                    sender_id: Some("bot_1".into()),
                },
                source_label: "Ops".into(),
                sender_name: Some("DeployBot".into()),
                space_id: Some("sp_1".into()),
                title: "Alert".into(),
                summary: "CPU high".into(),
                link_host: None,
                recent: vec![],
                total_count: 1,
                first_at: 10,
                last_at: 10,
                tier_decide,
                extra_options: vec![],
                ci_failure: None,
            }))
        };

        let mut folded_card = sample("propose", steve_types::ITEM_PROPOSAL_SUBJECT_TYPE);
        folded_card.question = Said::Key {
            template: prompt(false),
        };
        assert_eq!(
            tier(&folded_card, false, false, false, false, false),
            (DecisionTier::Folded, Some(FoldReason::LowPriority)),
        );

        let mut decide_card = sample("propose", steve_types::ITEM_PROPOSAL_SUBJECT_TYPE);
        decide_card.question = Said::Key {
            template: prompt(true),
        };
        assert_eq!(
            tier(&decide_card, false, false, false, false, false),
            (DecisionTier::Decide, None),
        );
    }
}
