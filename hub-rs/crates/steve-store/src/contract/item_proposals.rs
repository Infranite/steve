//! Inferred item proposal rows (`item_proposals`) and decision synchronization helpers (#1191).

use sea_query::{Expr, ExprTrait, Func, JoinType, Order, Query};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_types::{ItemIntakePath, SourceRef};

use super::{DecisionRows, Json, Row};
use crate::decision_repo::DecisionChange;
use crate::{Read, Result, StoreError, W};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalStatus {
    Open,
    Created,
    Dismissed,
    Expired,
    Superseded,
}

impl ProposalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Created => "created",
            Self::Dismissed => "dismissed",
            Self::Expired => "expired",
            Self::Superseded => "superseded",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "created" => Some(Self::Created),
            "dismissed" => Some(Self::Dismissed),
            "expired" => Some(Self::Expired),
            "superseded" => Some(Self::Superseded),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingLinkSpec {
    pub predicate: String,
    pub object_kind: String,
    pub object_id: String,
    pub props: Value,
    pub source: String,
    pub confidence: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingChatOrigin {
    pub origin_message_id: String,
    pub space: String,
    pub dispatch_slot: String,
    pub from_question: bool,
    pub announce_text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredProposalCandidate {
    pub title: String,
    pub goal: String,
    pub bot_id: Option<String>,
    pub project_id: Option<String>,
    #[serde(default)]
    pub explicit_no_project: bool,
    #[serde(default)]
    pub node: Option<String>,
    #[serde(default)]
    pub node_tags: Vec<String>,
    #[serde(default)]
    pub placement_reason: Option<steve_types::PlacementReason>,
    #[serde(default)]
    pub placement_why: Option<String>,
    #[serde(default)]
    pub accept_auto: bool,
    #[serde(default)]
    pub requester: Option<String>,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub opening: Option<String>,
    #[serde(default)]
    pub files: Vec<crate::FileRef>,
    #[serde(default)]
    pub chat_origin: Option<PendingChatOrigin>,
    pub kind: Option<String>,
    pub tags: Vec<String>,
    pub source: (String, steve_types::ItemSourceKind),
    pub title_fallback: bool,
    #[serde(default)]
    pub links: Vec<PendingLinkSpec>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ItemProposalRow {
    pub id: String,
    pub workspace_id: String,
    pub fold_key: String,
    pub scope_key: String,
    pub source_ref: SourceRef,
    pub path: ItemIntakePath,
    pub status: ProposalStatus,
    pub decision_id: String,
    pub item_id: Option<String>,
    pub candidate: StoredProposalCandidate,
    pub first_at: i64,
    pub last_at: i64,
    pub total_count: i64,
}

pub struct NewItemProposal<'a> {
    pub id: &'a str,
    pub workspace_id: &'a str,
    pub fold_key: &'a str,
    pub scope_key: &'a str,
    pub source_ref: &'a SourceRef,
    pub path: ItemIntakePath,
    pub decision_id: &'a str,
    pub candidate: &'a StoredProposalCandidate,
    pub at: i64,
}

const COLUMNS: [&str; 13] = [
    "id",
    "workspace_id",
    "fold_key",
    "scope_key",
    "source_ref",
    "path",
    "status",
    "decision_id",
    "item_id",
    "candidate",
    "first_at",
    "last_at",
    "total_count",
];

fn pcol(col: &'static str) -> (&'static str, &'static str) {
    ("p", col)
}

fn decode_row(r: &Row<'_>) -> Result<ItemProposalRow> {
    let path_str = r.get::<String>(5)?;
    let path = ItemIntakePath::parse(&path_str)
        .ok_or_else(|| StoreError::Storage(format!("invalid item_proposal path: {path_str}")))?;
    let status_str = r.get::<String>(6)?;
    let status = ProposalStatus::parse(&status_str).ok_or_else(|| {
        StoreError::Storage(format!("invalid item_proposal status: {status_str}"))
    })?;
    Ok(ItemProposalRow {
        id: r.get(0)?,
        workspace_id: r.get(1)?,
        fold_key: r.get(2)?,
        scope_key: r.get(3)?,
        source_ref: r.get::<Json<SourceRef>>(4)?.0,
        path,
        status,
        decision_id: r.get(7)?,
        item_id: r.get(8)?,
        candidate: r.get::<Json<StoredProposalCandidate>>(9)?.0,
        first_at: r.get(10)?,
        last_at: r.get(11)?,
        total_count: r.get(12)?,
    })
}

pub fn insert(w: &mut W<'_>, p: &NewItemProposal<'_>) -> Result<ItemProposalRow> {
    let source_ref = serde_json::to_string(p.source_ref)?;
    let candidate = serde_json::to_string(p.candidate)?;
    w.exec(
        Query::insert()
            .into_table("item_proposals")
            .columns(COLUMNS)
            .values_panic([
                p.id.into(),
                p.workspace_id.into(),
                p.fold_key.into(),
                p.scope_key.into(),
                source_ref.into(),
                p.path.as_str().into(),
                ProposalStatus::Open.as_str().into(),
                p.decision_id.into(),
                Option::<String>::None.into(),
                candidate.into(),
                p.at.into(),
                p.at.into(),
                1_i64.into(),
            ]),
    )?;
    crate::repo::must(get(w, p.workspace_id, p.id)?)
}

pub fn get(r: &mut impl Read, ws: &str, id: &str) -> Result<Option<ItemProposalRow>> {
    r.one(
        Query::select()
            .columns(COLUMNS)
            .from("item_proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
        decode_row,
    )
}

pub fn by_decision(
    r: &mut impl Read,
    ws: &str,
    decision_id: &str,
) -> Result<Option<ItemProposalRow>> {
    r.one(
        Query::select()
            .columns(COLUMNS)
            .from("item_proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("decision_id").eq(decision_id))
            .limit(1),
        decode_row,
    )
}

pub fn find_open_by_fold_key(
    r: &mut impl Read,
    ws: &str,
    fold_key: &str,
    since_at: i64,
) -> Result<Option<ItemProposalRow>> {
    r.one(
        Query::select()
            .columns(COLUMNS.map(pcol))
            .from_as("item_proposals", "p")
            .join_as(
                JoinType::InnerJoin,
                "decisions",
                "d",
                Expr::col(("d", "id")).equals(("p", "decision_id")),
            )
            .and_where(Expr::col(("p", "workspace_id")).eq(ws))
            .and_where(Expr::col(("p", "fold_key")).eq(fold_key))
            .and_where(Expr::col(("p", "status")).eq("open"))
            .and_where(Expr::col(("p", "last_at")).gte(since_at))
            .and_where(Expr::col(("d", "status")).eq("open"))
            .order_by(("p", "last_at"), Order::Desc)
            .limit(1),
        decode_row,
    )
}

pub fn find_latest_settled_by_fold_key(
    r: &mut impl Read,
    ws: &str,
    fold_key: &str,
) -> Result<Option<ItemProposalRow>> {
    r.one(
        Query::select()
            .columns(COLUMNS.map(pcol))
            .from_as("item_proposals", "p")
            .and_where(Expr::col(("p", "workspace_id")).eq(ws))
            .and_where(Expr::col(("p", "fold_key")).eq(fold_key))
            .and_where(Expr::col(("p", "status")).is_in([
                ProposalStatus::Created.as_str(),
                ProposalStatus::Dismissed.as_str(),
            ]))
            .order_by(("p", "last_at"), Order::Desc)
            .limit(1),
        decode_row,
    )
}

pub fn count_recent_by_scope_key(
    r: &mut impl Read,
    ws: &str,
    scope_key: &str,
    since_at: i64,
) -> Result<u64> {
    let count: i64 = r
        .one(
            Query::select()
                .expr(Func::count(Expr::col("id")))
                .from("item_proposals")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("scope_key").eq(scope_key))
                .and_where(Expr::col("first_at").gte(since_at)),
            |row| row.get(0),
        )?
        .unwrap_or(0);
    Ok(u64::try_from(count).unwrap_or(0))
}

pub fn find_open_for_scope(
    r: &mut impl Read,
    ws: &str,
    scope_key: &str,
) -> Result<Vec<ItemProposalRow>> {
    r.all(
        Query::select()
            .columns(COLUMNS)
            .from("item_proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("scope_key").eq(scope_key))
            .and_where(Expr::col("status").eq("open"))
            .order_by("first_at", Order::Asc),
        decode_row,
    )
}

pub fn fold_update(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    candidate: &StoredProposalCandidate,
    last_at: i64,
    total_count: i64,
) -> Result<bool> {
    let candidate = serde_json::to_string(candidate)?;
    Ok(w.exec(
        Query::update()
            .table("item_proposals")
            .value("candidate", candidate)
            .value("last_at", last_at)
            .value("total_count", total_count)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("status").eq("open")),
    )? > 0)
}

pub fn mark_created(w: &mut W<'_>, ws: &str, id: &str, item_id: &str) -> Result<bool> {
    Ok(w.exec(
        Query::update()
            .table("item_proposals")
            .value("status", ProposalStatus::Created.as_str())
            .value("item_id", item_id)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("status").eq("open")),
    )? > 0)
}

pub fn mark_status(w: &mut W<'_>, ws: &str, id: &str, status: ProposalStatus) -> Result<bool> {
    if matches!(status, ProposalStatus::Open | ProposalStatus::Created) {
        return Err(StoreError::Rejected(format!(
            "use insert/mark_created rather than mark_status({:?})",
            status
        )));
    }
    Ok(w.exec(
        Query::update()
            .table("item_proposals")
            .value("status", status.as_str())
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("status").eq("open")),
    )? > 0)
}

pub fn count_open(r: &mut impl Read, ws: &str) -> Result<i64> {
    Ok(r.one(
        Query::select()
            .expr(Func::count(Expr::col("id")))
            .from("item_proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("status").eq("open")),
        |row| row.get(0),
    )?
    .unwrap_or(0))
}

/// Supersedes all open `item_proposals` rows and their open `decisions` rows matching `scope_key`,
/// returning the decision IDs that transitioned from `open` to `superseded`.
pub fn supersede_open_by_scope(
    w: &mut W<'_>,
    ws: &str,
    scope_key: &str,
    reason: &str,
) -> Result<Vec<String>> {
    let open = find_open_for_scope(w, ws, scope_key)?;
    let mut superseded = Vec::new();
    let result = json!({ "reason": reason });
    for row in open {
        if let Some(decision) = super::decisions::get(w, &row.decision_id)?
            && DecisionRows(w).apply(&decision, DecisionChange::Supersede, &result, None)?
        {
            superseded.push(decision.id);
        }
        mark_status(w, ws, &row.id, ProposalStatus::Superseded)?;
    }
    Ok(superseded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NoPublisher, Store, WS};

    fn test_candidate() -> StoredProposalCandidate {
        StoredProposalCandidate {
            title: "t".into(),
            goal: "g".into(),
            bot_id: None,
            project_id: None,
            explicit_no_project: false,
            node: None,
            node_tags: Vec::new(),
            placement_reason: None,
            placement_why: None,
            accept_auto: false,
            requester: None,
            deps: Vec::new(),
            opening: None,
            files: Vec::new(),
            chat_origin: None,
            kind: None,
            tags: Vec::new(),
            source: ("消息".into(), steve_types::ItemSourceKind::Chan),
            title_fallback: false,
            links: Vec::new(),
        }
    }

    #[test]
    fn count_recent_by_scope_key_counts_distinct_fold_keys_within_window() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let cand = test_candidate();
        let src = SourceRef::ChannelSpace {
            connection_id: "con_1".into(),
            adapter: "feishu".into(),
            space_id: "sp_1".into(),
            thread_id: None,
            sender_id: None,
        };
        let other_src = SourceRef::ChannelSpace {
            connection_id: "con_1".into(),
            adapter: "feishu".into(),
            space_id: "sp_other".into(),
            thread_id: None,
            sender_id: None,
        };

        store
            .write(|w| {
                crate::Workspaces(w).insert("other_ws", "Other", 1)?;
                for i in 0..3 {
                    insert(
                        w,
                        &NewItemProposal {
                            id: &format!("prp_recent_{i}"),
                            workspace_id: WS,
                            fold_key: &format!("bot_notice:sp_1:kind_{i}"),
                            scope_key: "space:sp_1",
                            source_ref: &src,
                            path: ItemIntakePath::BotNotice,
                            decision_id: &format!("dec_recent_{i}"),
                            candidate: &cand,
                            at: 1_000 + i,
                        },
                    )?;
                }
                // Outside [900..] window -> excluded.
                insert(
                    w,
                    &NewItemProposal {
                        id: "prp_old",
                        workspace_id: WS,
                        fold_key: "bot_notice:sp_1:kind_old",
                        scope_key: "space:sp_1",
                        source_ref: &src,
                        path: ItemIntakePath::BotNotice,
                        decision_id: "dec_old",
                        candidate: &cand,
                        at: 500,
                    },
                )?;
                // Different scope_key -> excluded.
                insert(
                    w,
                    &NewItemProposal {
                        id: "prp_other_scope",
                        workspace_id: WS,
                        fold_key: "bot_notice:sp_other:kind_0",
                        scope_key: "space:sp_other",
                        source_ref: &other_src,
                        path: ItemIntakePath::BotNotice,
                        decision_id: "dec_other_scope",
                        candidate: &cand,
                        at: 1_010,
                    },
                )?;
                // Different workspace -> excluded.
                insert(
                    w,
                    &NewItemProposal {
                        id: "prp_other_ws",
                        workspace_id: "other_ws",
                        fold_key: "bot_notice:sp_1:kind_ws",
                        scope_key: "space:sp_1",
                        source_ref: &src,
                        path: ItemIntakePath::BotNotice,
                        decision_id: "dec_other_ws",
                        candidate: &cand,
                        at: 1_020,
                    },
                )?;
                Ok::<_, StoreError>(())
            })
            .unwrap();

        let count = store
            .read(|r| count_recent_by_scope_key(r, WS, "space:sp_1", 900))
            .unwrap();
        assert_eq!(count, 3);
    }
}
