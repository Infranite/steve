//! The references that protect channel data from cleanup.

use std::collections::{BTreeMap, HashMap, HashSet};

use sea_query::{CaseStatement, Expr, ExprTrait, Func, JoinType, Order, Query};

use crate::{Read, Result};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    Item,
    Decision,
    Memory,
    Link,
    Conversation,
    Knowledge,
    TeamSpace,
    Steward,
    Hidden,
    Confirmed,
    Inactive,
    Edited,
    OtherAccount,
    Merge,
    MergeProposal,
    TeamMember,
    OtherMembership,
    OtherMessage,
    OtherSignal,
    Mail,
}

fn observed(table: &'static str, alias: &'static str, condition: Expr) -> Expr {
    Expr::exists(
        Query::select()
            .expr(Expr::cust("1"))
            .from_as(table, alias)
            .and_where(condition)
            .take(),
    )
}

fn ref_to(
    table: &'static str,
    type_column: &'static str,
    id_column: &'static str,
    kind: &'static str,
    id: Expr,
    workspace: Option<Expr>,
) -> Expr {
    let mut condition = Expr::col((table, type_column))
        .eq(kind)
        .and(Expr::col((table, id_column)).is_not_null())
        .and(Expr::col((table, id_column)).eq(id));
    if let Some(ws) = workspace {
        condition = condition.and(Expr::col((table, "workspace_id")).eq(ws));
    }
    observed(table, table, condition)
}

fn link_side(
    type_column: &'static str,
    id_column: &'static str,
    id: Expr,
    ws: Expr,
    kind: &'static str,
    no_inferred: bool,
) -> Expr {
    let mut condition = Expr::col(("l", "workspace_id"))
        .eq(ws)
        .and(Expr::col(("l", type_column)).eq(kind))
        .and(Expr::col(("l", id_column)).eq(id));
    if no_inferred {
        condition = condition.and(Expr::col(("l", "source")).ne("infer"));
    }
    observed("links", "l", condition)
}

/// Checks either direction of `links` without an `OR` across subject/object so SQLite uses both
/// the primary key (`subject_type, subject_id`) and `links_object` (`object_type, object_id`).
fn link(id: Expr, ws: Expr, kind: &'static str, no_inferred: bool) -> Expr {
    link_side(
        "subject_type",
        "subject_id",
        id.clone(),
        ws.clone(),
        kind,
        no_inferred,
    )
    .or(link_side(
        "object_type",
        "object_id",
        id,
        ws,
        kind,
        no_inferred,
    ))
}

fn reason(checks: &[(Expr, Keep)]) -> Expr {
    // CASE precedence is the preview's explanation order.
    let mut case = CaseStatement::new();
    for (i, (condition, _)) in checks.iter().enumerate() {
        case = case.case(condition.clone(), Expr::Constant((i as i64).into()));
    }
    case.into()
}

fn decode_reason(
    row: &crate::contract::Row<'_>,
    column: usize,
    checks: &[(Expr, Keep)],
) -> Result<Option<Keep>> {
    row.get::<Option<i64>>(column)?
        .map(|i| {
            checks
                .get(i as usize)
                .map(|(_, reason)| *reason)
                .ok_or_else(|| crate::StoreError::Storage("invalid cleanup reference kind".into()))
        })
        .transpose()
}

pub enum Target<'a> {
    Connection(&'a str),
    Account(&'a str),
}

fn another_live_connection(excluded_conn: Option<&str>) -> Expr {
    let mut q = Query::select();
    q.expr(Expr::cust("1"))
        .from_as("space_identities", "i")
        .join_as(
            JoinType::InnerJoin,
            "connections",
            "c",
            Expr::col(("c", "id")).eq(Expr::col(("i", "connection_id"))),
        )
        .and_where(Expr::col(("i", "space_id")).eq(Expr::col(("s", "id"))))
        .and_where(Expr::col(("i", "left_at")).is_null());
    if let Some(conn) = excluded_conn {
        q.and_where(Expr::col(("i", "connection_id")).ne(conn));
    }
    Expr::exists(q.take())
}

pub fn spaces(r: &mut impl Read, ws: &str, target: Target<'_>) -> Result<Vec<(String, String)>> {
    let mut q = Query::select();
    match target {
        Target::Connection(conn) => {
            // `CROSS JOIN` keeps `space_identities` (`space_identities_conn`) as the outer loop
            // so a 0-space connection finishes on the first index probe without touching `spaces`.
            // `sea_query` drops the `ON` clause for `CROSS JOIN`, so repeat the join predicate in
            // `WHERE` while keeping `CROSS JOIN` to force `space_identities` (`own`) as outer loop.
            q.columns([("s", "id"), ("s", "name")])
                .from_as("space_identities", "own")
                .join_as(JoinType::CrossJoin, "spaces", "s", Expr::cust("1=1"))
                .and_where(Expr::col(("own", "connection_id")).eq(conn))
                .and_where(Expr::col(("s", "id")).eq(Expr::col(("own", "space_id"))))
                .and_where(Expr::col(("s", "workspace_id")).eq(ws))
                .and_where(another_live_connection(Some(conn)).not())
                .order_by(("s", "id"), Order::Asc);
        }
        Target::Account(account) => {
            q.columns([("s", "id"), ("s", "name")])
                .from_as("spaces", "s")
                .and_where(Expr::col(("s", "workspace_id")).eq(ws))
                .and_where(Expr::col(("s", "connection_id")).is_null())
                .and_where(Expr::col(("s", "account_id")).is_not_null())
                .and_where(Expr::col(("s", "account_id")).eq(account))
                .and_where(another_live_connection(None).not())
                .order_by(("s", "id"), Order::Asc);
        }
    }
    r.all(&q, |row| Ok((row.get(0)?, row.get(1)?)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceRejectionReason {
    /// Space does not exist or belongs to another workspace (kept indistinguishable so
    /// cross-workspace IDs cannot be enumerated).
    NotFound,
    /// Space exists in this workspace but is not owned by the requested connection or account.
    NotOwned,
    /// Space is still visible to another active connection in this workspace.
    Shared,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceRejection {
    pub id: String,
    pub reason: SpaceRejectionReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetedSpaces {
    /// Eligible `(space_id, name)` pairs ordered by `id ASC`.
    pub eligible: Vec<(String, String)>,
    /// Requested IDs failing workspace, ownership, or exclusivity checks (in caller order).
    pub rejected: Vec<SpaceRejection>,
}

/// Validates explicit `space_ids` in one batched lookup against workspace membership, target
/// ownership, and single-identity exclusivity so non-eligible spaces are refused uniformly.
pub fn inspect_target_spaces(
    r: &mut impl Read,
    ws: &str,
    target: Target<'_>,
    ids: &[String],
) -> Result<TargetedSpaces> {
    if ids.is_empty() {
        return Ok(TargetedSpaces {
            eligible: Vec::new(),
            rejected: Vec::new(),
        });
    }
    let id_list = r.db().dialect().text_array(ids)?;
    let (owned, excluded_conn) = match target {
        Target::Connection(conn) => (
            observed(
                "space_identities",
                "i",
                Expr::col(("i", "space_id"))
                    .eq(Expr::col(("s", "id")))
                    .and(Expr::col(("i", "connection_id")).eq(conn)),
            ),
            Some(conn),
        ),
        Target::Account(account) => (
            Expr::col(("s", "connection_id"))
                .is_null()
                .and(Expr::col(("s", "account_id")).eq(account)),
            None,
        ),
    };
    let another = another_live_connection(excluded_conn);
    let in_ws_flag: Expr = CaseStatement::new()
        .case(
            Expr::col(("s", "workspace_id")).eq(ws),
            Expr::Constant(1_i64.into()),
        )
        .finally(0_i64)
        .into();
    let owned_flag: Expr = CaseStatement::new()
        .case(owned, Expr::Constant(1_i64.into()))
        .finally(0_i64)
        .into();
    let shared_flag: Expr = CaseStatement::new()
        .case(another, Expr::Constant(1_i64.into()))
        .finally(0_i64)
        .into();

    // Filter `id IN (...)` in SQL without competing `WHERE workspace_id = ?` so SQLite always
    // drives by `spaces` primary key (`sqlite_autoindex_spaces_1`) even before ANALYZE; enforce
    // workspace isolation via `in_ws_flag` so foreign IDs are indistinguishable from missing ones.
    let mut found: HashMap<String, (String, bool, bool)> = HashMap::new();
    for (id, name, in_ws, is_owned, is_shared) in r.all(
        Query::select()
            .columns([("s", "id"), ("s", "name")])
            .expr(in_ws_flag)
            .expr(owned_flag)
            .expr(shared_flag)
            .from_as("spaces", "s")
            .and_where(Expr::col(("s", "id")).in_subquery(id_list)),
        |row| {
            Ok((
                row.get::<String>(0)?,
                row.get::<String>(1)?,
                row.get::<i64>(2)? != 0,
                row.get::<i64>(3)? != 0,
                row.get::<i64>(4)? != 0,
            ))
        },
    )? {
        if in_ws {
            found.insert(id, (name, is_owned, is_shared));
        }
    }

    let mut eligible = Vec::new();
    let mut rejected = Vec::new();
    for id in ids {
        let Some((name, is_owned, is_shared)) = found.get(id) else {
            rejected.push(SpaceRejection {
                id: id.clone(),
                reason: SpaceRejectionReason::NotFound,
            });
            continue;
        };
        if !*is_owned {
            rejected.push(SpaceRejection {
                id: id.clone(),
                reason: SpaceRejectionReason::NotOwned,
            });
        } else if *is_shared {
            rejected.push(SpaceRejection {
                id: id.clone(),
                reason: SpaceRejectionReason::Shared,
            });
        } else {
            eligible.push((id.clone(), name.clone()));
        }
    }
    eligible.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(TargetedSpaces { eligible, rejected })
}

pub struct MessageSelection {
    pub id: String,
    pub has_text: bool,
    pub keep: Option<Keep>,
}

pub fn messages_for_spaces(
    r: &mut impl Read,
    spaces: &[String],
    with_text: bool,
    excluded_decisions: &[String],
) -> Result<HashMap<String, Vec<MessageSelection>>> {
    if spaces.is_empty() {
        return Ok(HashMap::new());
    }
    let dialect = r.db().dialect();
    let space_list = dialect.text_array(spaces)?;
    let excluded = (!excluded_decisions.is_empty())
        .then(|| dialect.text_array(excluded_decisions))
        .transpose()?;
    let msg = || Expr::col(("m", "id"));
    let signal = || {
        Expr::col(("e", "message_id"))
            .is_not_null()
            .and(Expr::col(("e", "message_id")).eq(msg()))
    };
    let decision_not_excluded = |col: Expr| match &excluded {
        Some(exc) => col
            .clone()
            .is_not_null()
            .and(col.not_in_subquery(exc.clone())),
        None => col.is_not_null(),
    };
    let mut ext_decision = signal().and(Expr::col(("e", "decision_id")).is_not_null());
    if let Some(exc) = &excluded {
        ext_decision =
            ext_decision.and(Expr::col(("e", "decision_id")).not_in_subquery(exc.clone()));
    }
    let mut subject_decision = Expr::col(("d", "subject_type"))
        .eq("chan_message")
        .and(Expr::col(("d", "subject_id")).eq(msg()));
    if let Some(exc) = &excluded {
        subject_decision =
            subject_decision.and(Expr::col(("d", "id")).not_in_subquery(exc.clone()));
    }
    let checks = [
        (Expr::col(("m", "work_item_id")).is_not_null(), Keep::Item),
        (
            decision_not_excluded(Expr::col(("m", "decision_id"))),
            Keep::Decision,
        ),
        (
            observed(
                "ext_events",
                "e",
                signal().and(Expr::col(("e", "work_item_id")).is_not_null()),
            ),
            Keep::Item,
        ),
        (observed("ext_events", "e", ext_decision), Keep::Decision),
        (
            observed(
                "thread_dispatch_refs",
                "tdr",
                Expr::col(("tdr", "workspace_id"))
                    .eq(Expr::col(("m", "workspace_id")))
                    .and(Expr::col(("tdr", "origin_message_id")).eq(msg())),
            )
            .or(observed(
                "thread_dispatch_refs",
                "tdr",
                Expr::col(("tdr", "reply_message_id"))
                    .is_not_null()
                    .and(Expr::col(("tdr", "reply_message_id")).eq(msg())),
            )),
            Keep::Item,
        ),
        (observed("decisions", "d", subject_decision), Keep::Decision),
        (
            ref_to(
                "mems",
                "source_type",
                "source_id",
                "chan_message",
                msg(),
                None,
            ),
            Keep::Memory,
        ),
        (
            link(
                msg(),
                Expr::col(("m", "workspace_id")),
                "chan_message",
                false,
            ),
            Keep::Link,
        ),
    ];
    let has_text_expr = || {
        Expr::col(("m", "text"))
            .is_not_null()
            .or(Expr::col(("m", "attachments")).ne("[]"))
    };
    let has_text_col: Expr = CaseStatement::new()
        .case(has_text_expr(), 1_i64)
        .finally(0_i64)
        .into();
    let mut q = Query::select();
    q.from_as("chan_messages", "m")
        .column(("m", "space_id"))
        .column(("m", "id"))
        .expr(has_text_col)
        .expr(reason(&checks))
        .and_where(Expr::col(("m", "space_id")).in_subquery(space_list))
        .order_by_columns([
            (("m", "space_id"), Order::Asc),
            (("m", "created"), Order::Asc),
            (("m", "id"), Order::Asc),
        ]);
    if with_text {
        q.and_where(has_text_expr());
    }
    let mut grouped: HashMap<String, Vec<MessageSelection>> = HashMap::new();
    for (space_id, item) in r.all(&q, |row| {
        Ok((
            row.get::<String>(0)?,
            MessageSelection {
                id: row.get(1)?,
                has_text: row.get::<i64>(2)? != 0,
                keep: decode_reason(row, 3, &checks)?,
            },
        ))
    })? {
        grouped.entry(space_id).or_default().push(item);
    }
    Ok(grouped)
}

pub fn decision_protected_messages(
    r: &mut impl Read,
    decisions: &[String],
) -> Result<HashSet<String>> {
    if decisions.is_empty() {
        return Ok(HashSet::new());
    }
    let ids = r.db().dialect().text_array(decisions)?;
    let via_events = Query::select()
        .column("message_id")
        .from("ext_events")
        .and_where(Expr::col("decision_id").is_not_null())
        .and_where(Expr::col("decision_id").in_subquery(ids.clone()))
        .and_where(Expr::col("message_id").is_not_null())
        .take();
    let via_subjects = Query::select()
        .column("subject_id")
        .from("decisions")
        .and_where(Expr::col("id").in_subquery(ids.clone()))
        .and_where(Expr::col("subject_type").eq("chan_message"))
        .take();
    let mut q = Query::select();
    q.column("id")
        .from("chan_messages")
        .and_where(Expr::col("decision_id").is_not_null())
        .and_where(Expr::col("decision_id").in_subquery(ids))
        .union(sea_query::UnionType::Distinct, via_events)
        .union(sea_query::UnionType::Distinct, via_subjects);
    let rows = r.all(&q, |row| row.get::<String>(0))?;
    Ok(rows.into_iter().collect())
}

pub fn space_references(r: &mut impl Read, spaces: &[String]) -> Result<HashMap<String, Keep>> {
    if spaces.is_empty() {
        return Ok(HashMap::new());
    }
    let dialect = r.db().dialect();
    let space_list = dialect.text_array(spaces)?;
    let id = || Expr::col(("s", "id"));
    let ws = || Expr::col(("s", "workspace_id"));
    let conv_space = dialect.concat(Expr::val("chan:"), id());
    let checks = [
        (
            ref_to(
                "mem_about",
                "object_type",
                "object_id",
                "space",
                id(),
                Some(ws()),
            ),
            Keep::Memory,
        ),
        (
            ref_to("mem_candidates", "origin", "origin_id", "space", id(), None),
            Keep::Memory,
        ),
        (
            ref_to(
                "kb_doc_about",
                "object_type",
                "object_id",
                "space",
                id(),
                Some(ws()),
            ),
            Keep::Knowledge,
        ),
        (
            observed(
                "team_details",
                "team_details",
                Expr::col(("team_details", "space_id"))
                    .is_not_null()
                    .and(Expr::col(("team_details", "space_id")).eq(id())),
            ),
            Keep::TeamSpace,
        ),
        (
            ref_to(
                "stewards",
                "object_type",
                "object_id",
                "space",
                id(),
                Some(ws()),
            ),
            Keep::Steward,
        ),
        (
            observed(
                "decisions",
                "d",
                Expr::col(("d", "subject_type"))
                    .eq("space")
                    .and(Expr::col(("d", "subject_id")).eq(id()))
                    .and(Expr::col(("d", "item_id")).is_not_null()),
            ),
            Keep::Item,
        ),
        (link(id(), ws(), "space", false), Keep::Link),
        (
            observed(
                "messages",
                "msg",
                Expr::col(("msg", "workspace_id"))
                    .eq(ws())
                    .and(Expr::col(("msg", "space")).eq(conv_space)),
            ),
            Keep::Conversation,
        ),
    ];
    let mut out = HashMap::new();
    for (sid, keep) in r.all(
        Query::select()
            .column(("s", "id"))
            .expr(reason(&checks))
            .from_as("spaces", "s")
            .and_where(Expr::col(("s", "id")).in_subquery(space_list)),
        |row| Ok((row.get::<String>(0)?, decode_reason(row, 1, &checks)?)),
    )? {
        if let Some(keep) = keep {
            out.insert(sid, keep);
        }
    }
    Ok(out)
}

pub fn protected_space_decisions(
    r: &mut impl Read,
    spaces: &[String],
    removed: &[String],
) -> Result<HashSet<String>> {
    if spaces.is_empty() {
        return Ok(HashSet::new());
    }
    let dialect = r.db().dialect();
    let space_list = dialect.text_array(spaces)?;
    let mut q = Query::select();
    q.distinct()
        .column("subject_id")
        .from("decisions")
        .and_where(Expr::col("subject_type").eq("space"))
        .and_where(Expr::col("subject_id").in_subquery(space_list));
    if !removed.is_empty() {
        let excluded = dialect.text_array(removed)?;
        q.and_where(Expr::col("id").not_in_subquery(excluded));
    }
    let rows = r.all(&q, |row| row.get::<String>(0))?;
    Ok(rows.into_iter().collect())
}

pub fn removable_decisions(
    r: &mut impl Read,
    ws: &str,
    spaces: &[String],
) -> Result<BTreeMap<String, Vec<String>>> {
    if spaces.is_empty() {
        return Ok(BTreeMap::new());
    }
    let dialect = r.db().dialect();
    let space_list = dialect.text_array(spaces)?;
    let cand_space_id = || Expr::col(("cand", "space_id"));
    let decision = || Expr::col(("d", "id"));
    let decision_ws = || Expr::col(("d", "workspace_id"));

    // Build `(space_id, decision_id)` candidates via `UNION` so each arm uses
    // `decisions_subject` / `decisions_item` instead of scanning the workspace with an `OR`.
    let mut by_space = Query::select();
    by_space
        .expr_as(Expr::col(("d", "subject_id")), "space_id")
        .expr_as(Expr::col(("d", "id")), "decision_id")
        .from_as("decisions", "d")
        .and_where(Expr::col(("d", "workspace_id")).eq(ws))
        .and_where(Expr::col(("d", "subject_type")).eq("space"))
        .and_where(Expr::col(("d", "subject_id")).in_subquery(space_list.clone()))
        .and_where(Expr::col(("d", "item_id")).is_null())
        .and_where(Expr::col(("d", "session_id")).is_null());

    let by_message = Query::select()
        .expr_as(Expr::col(("m", "space_id")), "space_id")
        .expr_as(Expr::col(("d", "id")), "decision_id")
        .from_as("decisions", "d")
        .join_as(
            JoinType::InnerJoin,
            "chan_messages",
            "m",
            Expr::col(("m", "id")).eq(Expr::col(("d", "subject_id"))),
        )
        .and_where(Expr::col(("d", "workspace_id")).eq(ws))
        .and_where(Expr::col(("d", "subject_type")).eq("chan_message"))
        .and_where(Expr::col(("d", "item_id")).is_null())
        .and_where(Expr::col(("d", "session_id")).is_null())
        .and_where(Expr::col(("m", "workspace_id")).eq(ws))
        .and_where(Expr::col(("m", "space_id")).in_subquery(space_list))
        .take();

    by_space.union(sea_query::UnionType::Distinct, by_message);

    let inside = |alias, field: Expr| {
        Expr::col((alias, "id"))
            .eq(field)
            .and(Expr::col((alias, "space_id")).eq(cand_space_id()))
            .and(Expr::col((alias, "workspace_id")).eq(ws))
    };
    let outside = observed(
        "chan_messages",
        "m",
        Expr::col(("m", "decision_id"))
            .is_not_null()
            .and(Expr::col(("m", "decision_id")).eq(decision()))
            .and(
                Expr::col(("m", "space_id"))
                    .ne(cand_space_id())
                    .or(Expr::col(("m", "workspace_id")).ne(ws))
                    .or(Expr::col(("m", "work_item_id")).is_not_null()),
            ),
    );
    let other_signal = observed(
        "ext_events",
        "e",
        Expr::col(("e", "decision_id"))
            .is_not_null()
            .and(Expr::col(("e", "decision_id")).eq(decision()))
            .and(
                dialect
                    .null_safe_eq(Expr::col(("e", "space_id")), cand_space_id())
                    .not()
                    .or(Expr::col(("e", "workspace_id")).ne(ws))
                    .or(Expr::col(("e", "work_item_id")).is_not_null())
                    .or(Expr::col(("e", "message_id")).is_not_null().and(
                        observed(
                            "chan_messages",
                            "m",
                            inside("m", Expr::col(("e", "message_id"))),
                        )
                        .not(),
                    )),
            ),
    );
    let mut q = Query::select();
    q.column(("cand", "space_id"))
        .column(("d", "id"))
        .from_subquery(by_space, "cand")
        .join_as(
            JoinType::InnerJoin,
            "decisions",
            "d",
            Expr::col(("d", "id")).eq(Expr::col(("cand", "decision_id"))),
        )
        .and_where(outside.not())
        .and_where(other_signal.not());
    for table in [
        "flow_waits",
        "grants",
        "secret_uses",
        "mems",
        "attr_values",
        "merge_proposals",
        "stewards",
        "mail_drafts",
    ] {
        q.and_where(
            observed(
                table,
                table,
                Expr::col((table, "decision_id"))
                    .is_not_null()
                    .and(Expr::col((table, "decision_id")).eq(decision())),
            )
            .not(),
        );
    }
    for (table, kind, id, workspace) in [
        ("links", "subject_type", "subject_id", Some(decision_ws())),
        ("links", "object_type", "object_id", Some(decision_ws())),
        ("mem_about", "object_type", "object_id", Some(decision_ws())),
        (
            "kb_doc_about",
            "object_type",
            "object_id",
            Some(decision_ws()),
        ),
        (
            "entity_tags",
            "object_type",
            "object_id",
            Some(decision_ws()),
        ),
        ("mems", "source_type", "source_id", None),
        // Cross-workspace decision references must still block retirement of parent decisions.
        ("decisions", "subject_type", "subject_id", None),
    ] {
        q.and_where(ref_to(table, kind, id, "decision", decision(), workspace).not());
    }
    q.order_by_columns([
        (("cand", "space_id"), Order::Asc),
        (("d", "id"), Order::Asc),
    ]);
    let mut by_space_out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (sid, did) in r.all(&q, |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)))? {
        by_space_out.entry(sid).or_default().push(did);
    }
    Ok(by_space_out)
}

pub fn contact_ids(r: &mut impl Read, spaces: &[String]) -> Result<Vec<String>> {
    if spaces.is_empty() {
        return Ok(Vec::new());
    }
    let spaces = r.db().dialect().text_array(spaces)?;
    let senders = Query::select()
        .column("sender_party_id")
        .from("chan_messages")
        .and_where(Expr::col("space_id").in_subquery(spaces.clone()))
        .and_where(Expr::col("sender_party_id").is_not_null())
        .take();
    r.all(
        Query::select()
            .column(("a", "party_id"))
            .from_as("space_members", "sm")
            .join_as(
                JoinType::InnerJoin,
                "accounts",
                "a",
                Expr::col(("a", "id")).eq(Expr::col(("sm", "account_id"))),
            )
            .and_where(Expr::col(("sm", "space_id")).in_subquery(spaces))
            .union(sea_query::UnionType::Distinct, senders)
            .order_by("party_id", Order::Asc),
        |row| row.get(0),
    )
}

pub struct Contact {
    pub id: String,
    pub name: String,
    pub reason: Option<Keep>,
}

pub fn contacts(
    r: &mut impl Read,
    ids: &[String],
    spaces: &[String],
    account: &str,
) -> Result<Vec<Contact>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let dialect = r.db().dialect();
    let id_list = dialect.text_array(ids)?;
    let space_list = (!spaces.is_empty())
        .then(|| dialect.text_array(spaces))
        .transpose()?;
    let party = || Expr::col(("p", "id"));
    let party_ws = || Expr::col(("p", "workspace_id"));
    let party_kind = || Expr::col(("p", "contact_kind"));
    let source = || Expr::col(("p", "source"));
    let account_of = || {
        Expr::col(("a", "workspace_id"))
            .eq(party_ws())
            .and(Expr::col(("a", "party_id")).eq(party()))
    };
    let matching = |table, id, ws: Option<Expr>| {
        let mut cond = Expr::col((table, id)).eq(party());
        if let Some(ws) = ws {
            cond = cond.and(Expr::col((table, "workspace_id")).eq(ws));
        }
        observed(table, table, cond)
    };
    let merged = |table| {
        observed(table, table, Expr::col((table, "from_id")).eq(party())).or(observed(
            table,
            table,
            Expr::col((table, "into_id")).eq(party()),
        ))
    };
    let shown = Expr::col(("p", "user_id"))
        .is_not_null()
        .or(observed(
            "accounts",
            "a",
            account_of().and(Expr::col(("a", "id")).eq(account)),
        ))
        .or(party_kind().eq("bot").and(source().ne("identify")));
    let confirmed =
        source()
            .ne("identify")
            .or(Expr::from(Func::coalesce([party_kind(), Expr::cust("''")]))
                .is_not_in(["unconfirmed", "bot"]));
    let edited = Expr::col(("p", "revision"))
        .gt(1i64)
        .or(ref_to(
            "revisions",
            "object_type",
            "object_id",
            "party",
            party(),
            None,
        ))
        .or(observed(
            "changesets",
            "changesets",
            Expr::col(("changesets", "target_id"))
                .is_not_null()
                .and(Expr::col(("changesets", "target_id")).eq(party()))
                .and(Expr::col(("changesets", "status")).eq("applied")),
        ))
        .or(observed(
            "audit",
            "audit",
            Expr::col(("audit", "target"))
                .eq(party())
                .and(Expr::col(("audit", "action")).ne("party.create")),
        ))
        .or(matching("attr_values", "party_id", Some(party_ws())));
    // Lock `accounts` (`a`) as outer loop before `space_members` (`sm`) so pre-ANALYZE queries
    // probe `(workspace_id, party_id)` first instead of scanning `space_members(workspace_id)`.
    let mut membership_q = Query::select();
    membership_q
        .expr(Expr::cust("1"))
        .from_as("accounts", "a")
        .join_as(
            JoinType::CrossJoin,
            "space_members",
            "sm",
            Expr::cust("1=1"),
        )
        .and_where(account_of())
        .and_where(Expr::col(("sm", "workspace_id")).eq(party_ws()))
        .and_where(Expr::col(("sm", "account_id")).eq(Expr::col(("a", "id"))));
    if let Some(ref sl) = space_list {
        membership_q.and_where(Expr::col(("sm", "space_id")).not_in_subquery(sl.clone()));
    }
    let other_membership = Expr::exists(membership_q.take());

    let mut other_message_cond = Expr::col(("m", "workspace_id"))
        .eq(party_ws())
        .and(Expr::col(("m", "sender_party_id")).is_not_null())
        .and(Expr::col(("m", "sender_party_id")).eq(party()));
    if let Some(ref sl) = space_list {
        other_message_cond =
            other_message_cond.and(Expr::col(("m", "space_id")).not_in_subquery(sl.clone()));
    }
    let other_signal_space = match &space_list {
        Some(sl) => Expr::col(("e", "space_id"))
            .is_null()
            .or(Expr::col(("e", "space_id")).not_in_subquery(sl.clone())),
        None => Expr::cust("1=1"),
    };
    let other_signal_cond = Expr::col(("e", "actor_party_id"))
        .is_not_null()
        .and(Expr::col(("e", "actor_party_id")).eq(party()))
        .and(other_signal_space);

    let checks = [
        (shown, Keep::Hidden),
        (confirmed, Keep::Confirmed),
        (Expr::col(("p", "status")).ne("active"), Keep::Inactive),
        (edited, Keep::Edited),
        (
            observed(
                "accounts",
                "a",
                account_of().and(Expr::col(("a", "source")).ne("identify")),
            ),
            Keep::OtherAccount,
        ),
        (merged("merges"), Keep::Merge),
        (merged("merge_proposals"), Keep::MergeProposal),
        (
            matching("stewards", "person_id", Some(party_ws())).or(ref_to(
                "stewards",
                "object_type",
                "object_id",
                "party",
                party(),
                Some(party_ws()),
            )),
            Keep::Steward,
        ),
        (
            observed(
                "team_members",
                "team_members",
                Expr::col(("team_members", "workspace_id"))
                    .eq(party_ws())
                    .and(Expr::col(("team_members", "contact_id")).eq(party())),
            )
            .or(observed(
                "team_members",
                "team_members",
                Expr::col(("team_members", "team_id")).eq(party()),
            )),
            Keep::TeamMember,
        ),
        (
            ref_to(
                "mem_about",
                "object_type",
                "object_id",
                "party",
                party(),
                Some(party_ws()),
            ),
            Keep::Memory,
        ),
        (
            ref_to(
                "kb_doc_about",
                "object_type",
                "object_id",
                "party",
                party(),
                Some(party_ws()),
            ),
            Keep::Knowledge,
        ),
        (link(party(), party_ws(), "party", true), Keep::Link),
        (other_membership, Keep::OtherMembership),
        (
            observed("chan_messages", "m", other_message_cond),
            Keep::OtherMessage,
        ),
        (
            observed("ext_events", "e", other_signal_cond),
            Keep::OtherSignal,
        ),
        (
            matching("mail_messages", "from_party_id", Some(party_ws())),
            Keep::Mail,
        ),
    ];
    r.all(
        Query::select()
            .columns([("p", "id"), ("p", "name")])
            .expr(reason(&checks))
            .from_as("parties", "p")
            .and_where(party().in_subquery(id_list))
            .and_where(Expr::col(("p", "type")).eq("contact"))
            .order_by(("p", "id"), Order::Asc),
        |row| {
            Ok(Contact {
                id: row.get(0)?,
                name: row.get(1)?,
                reason: decode_reason(row, 2, &checks)?,
            })
        },
    )
}

pub fn account_ids_for_parties(
    r: &mut impl Read,
    ws: &str,
    parties: &[String],
) -> Result<Vec<String>> {
    if parties.is_empty() {
        return Ok(Vec::new());
    }
    let party_list = r.db().dialect().text_array(parties)?;
    r.all(
        Query::select()
            .column("id")
            .from("accounts")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("party_id").in_subquery(party_list))
            .order_by_columns([("party_id", Order::Asc), ("id", Order::Asc)]),
        |row| row.get(0),
    )
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Leftover {
    pub account_id: String,
    pub name: String,
    pub system_id: String,
    pub spaces: i64,
    pub messages: i64,
}

pub fn leftovers(r: &mut impl Read, ws: &str) -> Result<Vec<Leftover>> {
    let name: sea_query::SubQueryStatement = Query::select()
        .expr(Func::coalesce([
            Func::cust("nullif")
                .args([Expr::col("display_name"), Expr::cust("''")])
                .into(),
            Func::cust("nullif")
                .args([Expr::col("handle_display"), Expr::cust("''")])
                .into(),
            Expr::col("handle"),
        ]))
        .from("accounts")
        .and_where(Expr::col("id").eq(Expr::col(("s", "account_id"))))
        .take()
        .into();
    let messages: sea_query::SubQueryStatement = Query::select()
        .expr(Func::count(Expr::col(("m", "id"))))
        .from_as("chan_messages", "m")
        .join_as(
            JoinType::InnerJoin,
            "spaces",
            "sp_x",
            Expr::col(("sp_x", "id")).eq(Expr::col(("m", "space_id"))),
        )
        .and_where(Expr::col(("sp_x", "workspace_id")).eq(Expr::col(("s", "workspace_id"))))
        .and_where(Expr::col(("sp_x", "account_id")).eq(Expr::col(("s", "account_id"))))
        .and_where(Expr::col(("sp_x", "connection_id")).is_null())
        .and_where(Expr::col(("sp_x", "account_id")).is_not_null())
        .take()
        .into();
    r.all(
        Query::select()
            .column(("s", "account_id"))
            .expr_as(Func::coalesce([Expr::from(name), Expr::cust("''")]), "name")
            .expr(Func::min(Expr::col(("s", "system_id"))))
            .expr(Func::count(Expr::col(("s", "id"))))
            .expr(Expr::from(messages))
            .from_as("spaces", "s")
            .and_where(Expr::col(("s", "workspace_id")).eq(ws))
            .and_where(Expr::col(("s", "connection_id")).is_null())
            .and_where(Expr::col(("s", "account_id")).is_not_null())
            .group_by_columns([("s", "workspace_id"), ("s", "account_id")])
            .order_by("name", Order::Asc)
            .order_by(("s", "account_id"), Order::Asc),
        |row| {
            Ok(Leftover {
                account_id: row.get(0)?,
                name: row.get(1)?,
                system_id: row.get(2)?,
                spaces: row.get(3)?,
                messages: row.get(4)?,
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use rusqlite::Connection;
    use sea_query::Values;

    use super::*;
    use crate::channel_spaces::cleanup::{Deletion, delete, purge_text};
    use crate::contract::backend::{Backend, Dialect};
    use crate::contract::{R, Row, W};
    use crate::{NoPublisher, Store};

    // Scale mirrors the production cleanup-preview regression report (#983).
    const SPACE_COUNT: usize = 380;
    const MESSAGE_COUNT: usize = 65_000;
    const EXT_EVENT_COUNT: usize = 65_000;
    const PARTY_COUNT: usize = 3_000;
    const DECISION_COUNT: usize = 500;
    const MEM_COUNT: usize = 200;
    const LINK_COUNT: usize = 1_000;
    const DISPATCH_REF_COUNT: usize = 200;
    const LEFTOVER_MESSAGE_COUNT: usize = 10;
    const CLEAN_SPACE_MESSAGE_COUNT: usize = 172;
    const CLEAN_SPACE_PARTY_COUNT: usize = 5;

    // Query and SQLite VM-step budgets derived from row counts (zero wall-clock assertions).
    const PROGRESS_QUANTUM_STEPS: i32 = 50;
    const EMPTY_CONN_QUERY_LIMIT: usize = 1;
    const EMPTY_CONN_VM_STEP_BUDGET: u64 = 5_000;
    const FULL_PLAN_QUERY_LIMIT: usize = 9;
    const BASE_VM_STEP_OVERHEAD: u64 = 50_000;
    const VM_STEPS_PER_SPACE: u64 = 2_000;
    const VM_STEPS_PER_MESSAGE: u64 = 500;
    const VM_STEPS_PER_DECISION: u64 = 2_000;
    const VM_STEPS_PER_PARTY: u64 = 2_500;
    const SINGLE_SPACE_DELETE_BASE_STEPS: u64 = 100_000;
    const DELETE_STEPS_PER_MESSAGE: u64 = 4_000;
    const DELETE_STEPS_PER_PARTY: u64 = 4_000;
    // Without write-amplifying delete-only indexes on `ext_events(space_id)` and
    // `chan_messages(sender_account_id)`, a confirmed cleanup scans those tables once linearly O(N).
    const DELETE_STEPS_PER_TOTAL_EVENT: u64 = 300;
    const DELETE_STEPS_PER_TOTAL_MESSAGE: u64 = 300;

    struct HotTableSpec {
        table: &'static str,
        plan_names: &'static [&'static str],
    }

    const HOT_SELECT_TABLES: &[HotTableSpec] = &[
        HotTableSpec {
            table: "chan_messages",
            plan_names: &["chan_messages", "m"],
        },
        HotTableSpec {
            table: "ext_events",
            plan_names: &["ext_events", "e"],
        },
        HotTableSpec {
            table: "spaces",
            plan_names: &["spaces", "s", "sp_x"],
        },
        HotTableSpec {
            table: "space_identities",
            plan_names: &["space_identities", "own", "i"],
        },
        HotTableSpec {
            table: "space_members",
            plan_names: &["space_members", "sm"],
        },
        HotTableSpec {
            table: "accounts",
            plan_names: &["accounts", "a"],
        },
        HotTableSpec {
            table: "parties",
            plan_names: &["parties", "p"],
        },
        HotTableSpec {
            table: "decisions",
            plan_names: &["decisions", "d"],
        },
        HotTableSpec {
            table: "links",
            plan_names: &["links", "l"],
        },
        HotTableSpec {
            table: "messages",
            plan_names: &["messages", "msg"],
        },
        HotTableSpec {
            table: "thread_dispatch_refs",
            plan_names: &["thread_dispatch_refs", "tdr"],
        },
        HotTableSpec {
            table: "mail_messages",
            plan_names: &["mail_messages"],
        },
        HotTableSpec {
            table: "audit",
            plan_names: &["audit"],
        },
        HotTableSpec {
            table: "revisions",
            plan_names: &["revisions"],
        },
    ];

    fn hot_table_for_name(name: &str) -> Option<&'static str> {
        HOT_SELECT_TABLES
            .iter()
            .find(|spec| spec.plan_names.contains(&name))
            .map(|spec| spec.table)
    }

    fn full_plan_vm_step_budget() -> u64 {
        BASE_VM_STEP_OVERHEAD
            + (SPACE_COUNT as u64) * VM_STEPS_PER_SPACE
            + (MESSAGE_COUNT as u64) * VM_STEPS_PER_MESSAGE
            + (DECISION_COUNT as u64) * VM_STEPS_PER_DECISION
            + (PARTY_COUNT as u64) * VM_STEPS_PER_PARTY
    }

    struct ProgressGuard<'c> {
        conn: &'c Connection,
        ticks: Arc<AtomicU64>,
        measuring: Arc<AtomicBool>,
    }

    impl<'c> ProgressGuard<'c> {
        fn attach(conn: &'c Connection) -> Result<Self> {
            let ticks = Arc::new(AtomicU64::new(0));
            let measuring = Arc::new(AtomicBool::new(false));
            let ticks_cb = Arc::clone(&ticks);
            let measuring_cb = Arc::clone(&measuring);
            conn.progress_handler(
                PROGRESS_QUANTUM_STEPS,
                Some(move || {
                    if measuring_cb.load(Ordering::Relaxed) {
                        ticks_cb.fetch_add(1, Ordering::Relaxed);
                    }
                    false
                }),
            )?;
            Ok(Self {
                conn,
                ticks,
                measuring,
            })
        }

        fn vm_steps(&self) -> u64 {
            self.ticks
                .load(Ordering::Relaxed)
                .saturating_mul(PROGRESS_QUANTUM_STEPS as u64)
        }

        fn reset(&self) {
            self.ticks.store(0, Ordering::Relaxed);
        }
    }

    impl Drop for ProgressGuard<'_> {
        fn drop(&mut self) {
            self.measuring.store(false, Ordering::Relaxed);
            let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
        }
    }

    struct ObservingBackend<'c> {
        conn: &'c Connection,
        inner: &'c mut dyn Backend,
        measuring: Arc<AtomicBool>,
        queries: usize,
        execs: usize,
        violations: Vec<String>,
    }

    impl<'c> ObservingBackend<'c> {
        fn new(
            conn: &'c Connection,
            inner: &'c mut dyn Backend,
            guard: &ProgressGuard<'c>,
        ) -> Self {
            Self {
                conn,
                inner,
                measuring: Arc::clone(&guard.measuring),
                queries: 0,
                execs: 0,
                violations: Vec::new(),
            }
        }

        fn check_select_explain(&mut self, sql: &str) -> Result<()> {
            self.measuring.store(false, Ordering::Relaxed);
            let plan_sql = format!("EXPLAIN QUERY PLAN {sql}");
            let mut stmt = self.conn.prepare(&plan_sql)?;
            let param_count = stmt.parameter_count();
            let nulls = vec![rusqlite::types::Value::Null; param_count];
            let mut rows = stmt.query(rusqlite::params_from_iter(nulls))?;
            let mut details = Vec::new();
            while let Some(row) = rows.next()? {
                details.push(row.get::<_, String>(3)?);
            }
            for detail in &details {
                if let Some(rest) = detail.strip_prefix("SCAN ") {
                    if detail.contains("USING INDEX") || detail.contains("USING COVERING INDEX") {
                        continue;
                    }
                    let target = rest.split_whitespace().next().unwrap_or("");
                    if let Some(table) = hot_table_for_name(target) {
                        self.violations.push(format!(
                            "hot table `{table}` (`{target}`) scanned in `{detail}` for SQL: {sql}"
                        ));
                    }
                } else if let Some(rest) = detail.strip_prefix("SEARCH ") {
                    let target = rest.split_whitespace().next().unwrap_or("");
                    if let Some(table) = hot_table_for_name(target)
                        && detail.ends_with("(workspace_id=?)")
                        && !detail.contains("spaces_ws_account_left")
                    {
                        self.violations.push(format!(
                            "hot table `{table}` (`{target}`) used workspace-only scan `{detail}` for SQL: {sql}"
                        ));
                    }
                }
            }
            Ok(())
        }
    }

    impl Backend for ObservingBackend<'_> {
        fn dialect(&self) -> Dialect {
            self.inner.dialect()
        }

        fn lock_instance(&mut self) -> Result<()> {
            self.inner.lock_instance()
        }

        fn begin_write(&mut self) -> Result<()> {
            self.inner.begin_write()
        }

        fn begin_read(&mut self) -> Result<()> {
            self.inner.begin_read()
        }

        fn batch(&mut self, sql: &str) -> Result<()> {
            self.inner.batch(sql)
        }

        fn exec(&mut self, sql: &str, values: &Values) -> Result<u64> {
            self.execs += 1;
            self.measuring.store(true, Ordering::Relaxed);
            let res = self.inner.exec(sql, values);
            self.measuring.store(false, Ordering::Relaxed);
            res
        }

        fn query(
            &mut self,
            sql: &str,
            values: &Values,
            each: &mut dyn FnMut(&Row<'_>) -> Result<()>,
        ) -> Result<()> {
            self.queries += 1;
            self.check_select_explain(sql)?;
            self.measuring.store(true, Ordering::Relaxed);
            let res = self.inner.query(sql, values, each);
            self.measuring.store(false, Ordering::Relaxed);
            res
        }
    }

    fn seed_scale_store(store: &Store) -> Result<()> {
        store.write_locked(|conn| {
            let tx = conn.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO workspaces (id, name, created) VALUES ('w1', 'Default', 1)",
                [],
            )?;

            {
                let mut party_stmt = tx.prepare(
                    "INSERT INTO parties (id, workspace_id, type, name, contact_kind, source, revision, created_by, created, updated) \
                     VALUES (?1, 'w1', 'contact', ?2, 'unconfirmed', 'identify', 1, 'usr_dev', 1, 1)",
                )?;
                let mut acc_stmt = tx.prepare(
                    "INSERT INTO accounts (id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) \
                     VALUES (?1, 'w1', 'feishu', 'feishu', ?2, 'user', ?3, ?4, ?5, 1, 1)",
                )?;

                for (pid, aid, handle) in [
                    ("p_self_im", "acc_im", "im_bot"),
                    ("p_self_cal", "acc_cal", "cal_bot"),
                    ("p_self_left", "acc_left", "left_bot"),
                ] {
                    party_stmt.execute([pid, aid])?;
                    acc_stmt.execute([aid, pid, handle, handle, "manual"])?;
                }

                for i in 0..PARTY_COUNT {
                    let pid = format!("p_{i}");
                    let aid = format!("a_{i}");
                    let name = format!("User {i}");
                    let handle = format!("h_{i}");
                    party_stmt.execute([&pid, &name])?;
                    acc_stmt.execute([&aid, &pid, &handle, &handle, "identify"])?;
                }
            }

            {
                let mut conn_stmt = tx.prepare(
                    "INSERT INTO connections (id, workspace_id, account_id, adapter, auth, created_by, created, updated) \
                     VALUES (?1, 'w1', ?2, 'feishu_app', 'oauth', 'usr_dev', 1, 1)",
                )?;
                conn_stmt.execute(["conn_im", "acc_im"])?;
                conn_stmt.execute(["conn_cal", "acc_cal"])?;
            }

            {
                let mut space_stmt = tx.prepare(
                    "INSERT INTO spaces (id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated, account_id) \
                     VALUES (?1, 'w1', 'feishu', ?2, 'group', ?3, ?4, 1, 1, ?5)",
                )?;
                let mut id_stmt = tx.prepare(
                    "INSERT INTO space_identities (space_id, connection_id, workspace_id, joined, ordinal) \
                     VALUES (?1, 'conn_im', 'w1', 1, 0)",
                )?;
                for s in 0..SPACE_COUNT {
                    let sid = format!("sp_{s}");
                    let ext = format!("oc_{s}");
                    let name = format!("Group {s}");
                    space_stmt.execute(rusqlite::params![
                        &sid,
                        Some("conn_im"),
                        &ext,
                        &name,
                        "acc_im"
                    ])?;
                    id_stmt.execute([&sid])?;
                }
                space_stmt.execute(rusqlite::params![
                    "sp_left",
                    None::<&str>,
                    "oc_left",
                    "Leftover Group",
                    "acc_left"
                ])?;
            }

            {
                let mut mem_stmt = tx.prepare(
                    "INSERT INTO space_members (workspace_id, space_id, account_id, joined) \
                     VALUES ('w1', ?1, ?2, 1)",
                )?;
                for i in 0..PARTY_COUNT {
                    // Keep p_0..p_4 isolated to `sp_0` so deleting `sp_0` also exercises contact/account deletion.
                    let space_idx = if i < CLEAN_SPACE_PARTY_COUNT {
                        0
                    } else {
                        1 + (i % (SPACE_COUNT - 1))
                    };
                    let sid = format!("sp_{space_idx}");
                    let aid = format!("a_{i}");
                    mem_stmt.execute([&sid, &aid])?;
                }
            }

            {
                let mut dec_stmt = tx.prepare(
                    "INSERT INTO decisions (id, workspace_id, kind, subject_type, subject_id, question, status, requested_by, created) \
                     VALUES (?1, 'w1', 'ask', ?2, ?3, 'Confirm?', 'open', 'steve', 1)",
                )?;
                dec_stmt.execute(["dec_sp0", "space", "sp_0"])?;
                dec_stmt.execute(["dec_kept_msg", "chan_message", "m_kept_dec"])?;
                for d in 2..DECISION_COUNT {
                    let did = format!("dec_{d}");
                    if d % 2 == 0 {
                        let space_idx = 2 + (d % (SPACE_COUNT - 2));
                        let sid = format!("sp_{space_idx}");
                        dec_stmt.execute([&did, "space", &sid])?;
                    } else {
                        let span = MESSAGE_COUNT - CLEAN_SPACE_MESSAGE_COUNT - 3;
                        let msg_idx = CLEAN_SPACE_MESSAGE_COUNT + (d % span);
                        let mid = format!("m_{msg_idx}");
                        dec_stmt.execute([&did, "chan_message", &mid])?;
                    }
                }
            }

            {
                let mut msg_stmt = tx.prepare(
                    "INSERT INTO chan_messages (id, workspace_id, space_id, direction, sender_account_id, sender_party_id, text, attachments, work_item_id, decision_id, created) \
                     VALUES (?1, 'w1', ?2, 'in', ?3, ?4, ?5, '[]', ?6, ?7, ?8)",
                )?;
                for i in 0..CLEAN_SPACE_MESSAGE_COUNT {
                    let mid = format!("m_{i}");
                    let party_idx = i % CLEAN_SPACE_PARTY_COUNT;
                    let aid = format!("a_{party_idx}");
                    let pid = format!("p_{party_idx}");
                    msg_stmt.execute(rusqlite::params![
                        &mid,
                        "sp_0",
                        &aid,
                        &pid,
                        "clean msg",
                        None::<&str>,
                        None::<&str>,
                        (i + 1) as i64
                    ])?;
                }
                // `sp_1` is kept via `m_kept_item`; `m_kept_dec` stays protected and `m_kept_purge` gets purged.
                msg_stmt.execute(rusqlite::params![
                    "m_kept_item",
                    "sp_1",
                    "a_5",
                    "p_5",
                    "item body",
                    Some("wi_1"),
                    None::<&str>,
                    1i64
                ])?;
                msg_stmt.execute(rusqlite::params![
                    "m_kept_dec",
                    "sp_1",
                    "a_5",
                    "p_5",
                    "protected by decision",
                    None::<&str>,
                    None::<&str>,
                    2i64
                ])?;
                msg_stmt.execute(rusqlite::params![
                    "m_kept_purge",
                    "sp_1",
                    "a_5",
                    "p_5",
                    "purge me",
                    None::<&str>,
                    None::<&str>,
                    3i64
                ])?;
                let remaining = MESSAGE_COUNT - CLEAN_SPACE_MESSAGE_COUNT - 3;
                for offset in 0..remaining {
                    let i = CLEAN_SPACE_MESSAGE_COUNT + offset;
                    let mid = format!("m_{i}");
                    let space_idx = 2 + (offset % (SPACE_COUNT - 2));
                    let sid = format!("sp_{space_idx}");
                    let party_idx = CLEAN_SPACE_PARTY_COUNT + (offset % (PARTY_COUNT - CLEAN_SPACE_PARTY_COUNT));
                    let aid = format!("a_{party_idx}");
                    let pid = format!("p_{party_idx}");
                    msg_stmt.execute(rusqlite::params![
                        &mid,
                        &sid,
                        &aid,
                        &pid,
                        "bulk body",
                        None::<&str>,
                        None::<&str>,
                        (i + 10) as i64
                    ])?;
                }
                for l in 0..LEFTOVER_MESSAGE_COUNT {
                    let mid = format!("m_left_{l}");
                    msg_stmt.execute(rusqlite::params![
                        &mid,
                        "sp_left",
                        "acc_left",
                        "p_self_left",
                        "leftover",
                        None::<&str>,
                        None::<&str>,
                        (l + 1) as i64
                    ])?;
                }
            }

            {
                let mut ev_stmt = tx.prepare(
                    "INSERT INTO ext_events (id, workspace_id, connection_id, source, type, dedupe_key, space_id, message_id, actor_account_id, actor_party_id, occurred, received, summary, payload) \
                     VALUES (?1, 'w1', 'conn_im', 'im', 'im.message', ?2, ?3, ?4, ?5, ?6, 1, 1, 'summary', '{\"text\":\"payload\"}')",
                )?;
                for i in 0..EXT_EVENT_COUNT {
                    let eid = format!("ev_{i}");
                    let dk = format!("dk_{i}");
                    let mid = if i < CLEAN_SPACE_MESSAGE_COUNT {
                        format!("m_{i}")
                    } else {
                        let offset = i - CLEAN_SPACE_MESSAGE_COUNT;
                        format!("m_{}", CLEAN_SPACE_MESSAGE_COUNT + (offset % (MESSAGE_COUNT - CLEAN_SPACE_MESSAGE_COUNT - 3)))
                    };
                    let sid = if i < CLEAN_SPACE_MESSAGE_COUNT {
                        "sp_0".to_string()
                    } else {
                        let offset = i - CLEAN_SPACE_MESSAGE_COUNT;
                        format!("sp_{}", 2 + (offset % (SPACE_COUNT - 2)))
                    };
                    let party_idx = if i < CLEAN_SPACE_MESSAGE_COUNT {
                        i % CLEAN_SPACE_PARTY_COUNT
                    } else {
                        CLEAN_SPACE_PARTY_COUNT + (i % (PARTY_COUNT - CLEAN_SPACE_PARTY_COUNT))
                    };
                    let aid = format!("a_{party_idx}");
                    let pid = format!("p_{party_idx}");
                    ev_stmt.execute([&eid, &dk, &sid, &mid, &aid, &pid])?;
                }
            }

            {
                let mut mem_ref_stmt = tx.prepare(
                    "INSERT INTO mems (id, workspace_id, kind, text, source_type, source_id, writer, created_by, created, updated) \
                     VALUES (?1, 'w1', 'fact', 'remember', 'chan_message', ?2, 'bot', 'usr_dev', 1, 1)",
                )?;
                for i in 0..MEM_COUNT {
                    let id = format!("mem_{i}");
                    let mid = format!("m_{}", CLEAN_SPACE_MESSAGE_COUNT + i);
                    mem_ref_stmt.execute([&id, &mid])?;
                }
            }

            {
                let mut link_stmt = tx.prepare(
                    "INSERT INTO links (workspace_id, subject_type, subject_id, predicate, object_type, object_id, source, created) \
                     VALUES ('w1', 'work_item', ?1, 'refs', ?2, ?3, 'manual', 1)",
                )?;
                for i in 0..LINK_COUNT {
                    let wi = format!("wi_{i}");
                    if i % 5 == 0 {
                        let sid = format!("sp_{}", 2 + (i % (SPACE_COUNT - 2)));
                        link_stmt.execute([&wi, "space", &sid])?;
                    } else {
                        let mid = format!("m_{}", CLEAN_SPACE_MESSAGE_COUNT + i);
                        link_stmt.execute([&wi, "chan_message", &mid])?;
                    }
                }
            }

            {
                let mut dispatch_stmt = tx.prepare(
                    "INSERT INTO thread_dispatch_refs (id, workspace_id, origin_message_id, effect_kind, state, created, updated) \
                     VALUES (?1, 'w1', ?2, 'create_item', 'applied', 1, 1)",
                )?;
                for i in 0..DISPATCH_REF_COUNT {
                    let id = format!("tdr_{i}");
                    let mid = format!("m_{}", CLEAN_SPACE_MESSAGE_COUNT + 1_000 + i);
                    dispatch_stmt.execute([&id, &mid])?;
                }
            }

            tx.commit()?;
            Ok(())
        })
    }

    #[test]
    fn scale_cleanup_selection_and_delete_stay_indexed_within_vm_step_budgets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path().join("scale.db"), NoPublisher).expect("open store");
        seed_scale_store(&store).expect("seed scale store");

        // Run BEFORE ANALYZE (matching freshly migrated production databases) and again AFTER ANALYZE.
        for analyze in [false, true] {
            if analyze {
                store
                    .write_locked(|c| {
                        c.execute_batch("ANALYZE;")?;
                        Ok(())
                    })
                    .expect("analyze");
            }

            store
                .read(|r| -> Result<()> {
                    let (conn, inner) = r.split_for_test();
                    let guard = ProgressGuard::attach(conn)?;

                    // 1. 0-space connection (e.g. calendar-only) must finish in 1 query and tiny VM steps.
                    {
                        let mut obs = ObservingBackend::new(conn, inner, &guard);
                        guard.reset();
                        let mut ro = R::test_with_backend(conn, &mut obs);
                        let found = spaces(&mut ro, "w1", Target::Connection("conn_cal"))?;
                        assert!(found.is_empty());
                        assert_eq!(obs.queries, EMPTY_CONN_QUERY_LIMIT);
                        assert!(
                            obs.violations.is_empty(),
                            "zero-space plan violations (analyze={analyze}): {:?}",
                            obs.violations
                        );
                        let steps = guard.vm_steps();
                        assert!(
                            steps <= EMPTY_CONN_VM_STEP_BUDGET,
                            "zero-space VM steps {steps} exceeded budget {EMPTY_CONN_VM_STEP_BUDGET} (analyze={analyze})"
                        );
                        eprintln!(
                            "scale empty-conn summary (analyze={analyze}): queries={} vm_steps={steps} budget={EMPTY_CONN_VM_STEP_BUDGET}",
                            obs.queries
                        );
                    }

                    // 2. Full 380-space / 65k-message Level::All selection sequence.
                    let (
                        removable_spaces,
                        removable_decs,
                        sp0_msgs,
                        removable_parties,
                        removable_accounts,
                    ) = {
                        let mut obs = ObservingBackend::new(conn, inner, &guard);
                        guard.reset();
                        let mut ro = R::test_with_backend(conn, &mut obs);
                        let sp_list = spaces(&mut ro, "w1", Target::Connection("conn_im"))?;
                        assert_eq!(sp_list.len(), SPACE_COUNT);
                        let space_ids: Vec<String> = sp_list.into_iter().map(|(id, _)| id).collect();
                        let dec_map = removable_decisions(&mut ro, "w1", &space_ids)?;
                        let all_decs: Vec<String> = dec_map.values().flatten().cloned().collect();
                        let msgs = messages_for_spaces(&mut ro, &space_ids, false, &all_decs)?;
                        let refs = space_references(&mut ro, &space_ids)?;
                        let prot_spaces = protected_space_decisions(&mut ro, &space_ids, &all_decs)?;
                        assert!(prot_spaces.len() <= SPACE_COUNT);
                        let sp1_decs = dec_map.get("sp_1").cloned().unwrap_or_default();
                        let prot_msgs = decision_protected_messages(&mut ro, &sp1_decs)?;
                        assert!(
                            !prot_msgs.contains("m_kept_purge"),
                            "unprotected message must remain purgeable"
                        );
                        let pids = contact_ids(&mut ro, &space_ids)?;
                        let evaluated_contacts = contacts(&mut ro, &pids, &space_ids, "acc_im")?;
                        let free_parties: Vec<String> = evaluated_contacts
                            .into_iter()
                            .filter(|c| c.reason.is_none())
                            .map(|c| c.id)
                            .collect();
                        let acc_ids = account_ids_for_parties(&mut ro, "w1", &free_parties)?;

                        assert!(
                            obs.queries <= FULL_PLAN_QUERY_LIMIT,
                            "full plan issued {} queries > {FULL_PLAN_QUERY_LIMIT}",
                            obs.queries
                        );
                        assert!(
                            obs.violations.is_empty(),
                            "full Level::All violations (analyze={analyze}): {:?}",
                            obs.violations
                        );
                        let steps = guard.vm_steps();
                        let budget = full_plan_vm_step_budget();
                        assert!(
                            steps <= budget,
                            "full Level::All VM steps {steps} exceeded data-derived budget {budget} (analyze={analyze})"
                        );
                        eprintln!(
                            "scale plan summary (analyze={analyze}): queries={} vm_steps={steps} budget={budget}",
                            obs.queries
                        );
                        let removable_set: HashSet<String> = space_ids
                            .into_iter()
                            .filter(|sid| !refs.contains_key(sid) && !prot_spaces.contains(sid))
                            .collect();
                        let sp0_decs = if !analyze {
                            dec_map.get("sp_0").cloned().unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        let sp0_msgs: Vec<String> = if !analyze {
                            msgs.get("sp_0")
                                .into_iter()
                                .flatten()
                                .filter(|m| m.keep.is_none())
                                .map(|m| m.id.clone())
                                .collect()
                        } else {
                            Vec::new()
                        };
                        (removable_set, sp0_decs, sp0_msgs, free_parties, acc_ids.len())
                    };
                    assert!(removable_spaces.contains("sp_0"));
                    assert!(removable_accounts >= CLEAN_SPACE_PARTY_COUNT || analyze);
                    assert!(removable_parties.len() >= CLEAN_SPACE_PARTY_COUNT || analyze);
                    assert!(!analyze || sp0_msgs.is_empty());
                    assert!(analyze || sp0_msgs.len() == CLEAN_SPACE_MESSAGE_COUNT);
                    let _ = removable_decs;

                    // 2b. Targeted 20-space `space_ids` subset stays indexed via #988 indexes + `messages_space`.
                    {
                        let subset: Vec<String> = (0..20).map(|i| format!("sp_{i}")).collect();
                        let mut obs = ObservingBackend::new(conn, inner, &guard);
                        guard.reset();
                        let mut ro = R::test_with_backend(conn, &mut obs);
                        let targeted = inspect_target_spaces(
                            &mut ro,
                            "w1",
                            Target::Connection("conn_im"),
                            &subset,
                        )?;
                        assert_eq!(targeted.eligible.len(), subset.len());
                        assert!(targeted.rejected.is_empty());
                        let dec_map = removable_decisions(&mut ro, "w1", &subset)?;
                        let all_decs: Vec<String> = dec_map.values().flatten().cloned().collect();
                        let _ = messages_for_spaces(&mut ro, &subset, false, &all_decs)?;
                        let _ = space_references(&mut ro, &subset)?;
                        let _ = protected_space_decisions(&mut ro, &subset, &all_decs)?;
                        let pids = contact_ids(&mut ro, &subset)?;
                        let evaluated = contacts(&mut ro, &pids, &subset, "acc_im")?;
                        let free_parties: Vec<String> = evaluated
                            .into_iter()
                            .filter(|c| c.reason.is_none())
                            .map(|c| c.id)
                            .collect();
                        let _ = account_ids_for_parties(&mut ro, "w1", &free_parties)?;
                        assert!(
                            obs.queries <= FULL_PLAN_QUERY_LIMIT,
                            "targeted plan issued {} queries > {FULL_PLAN_QUERY_LIMIT}",
                            obs.queries
                        );
                        assert!(
                            obs.violations.is_empty(),
                            "targeted Level::All violations (analyze={analyze}): {:?}",
                            obs.violations
                        );
                        let steps = guard.vm_steps();
                        let budget = full_plan_vm_step_budget();
                        assert!(
                            steps <= budget,
                            "targeted Level::All VM steps {steps} exceeded budget {budget} (analyze={analyze})"
                        );
                    }

                    // 3. Full 65k-message Level::Text selection.
                    {
                        let mut obs = ObservingBackend::new(conn, inner, &guard);
                        guard.reset();
                        let mut ro = R::test_with_backend(conn, &mut obs);
                        let sp_list = spaces(&mut ro, "w1", Target::Connection("conn_im"))?;
                        let space_ids: Vec<String> = sp_list.into_iter().map(|(id, _)| id).collect();
                        let msgs = messages_for_spaces(&mut ro, &space_ids, true, &[])?;
                        assert!(!msgs.is_empty());
                        assert!(
                            obs.violations.is_empty(),
                            "Level::Text violations (analyze={analyze}): {:?}",
                            obs.violations
                        );
                        let steps = guard.vm_steps();
                        let budget = full_plan_vm_step_budget();
                        assert!(
                            steps <= budget,
                            "Level::Text VM steps {steps} exceeded budget {budget} (analyze={analyze})"
                        );
                    }

                    // 4. Target::Account and leftovers queries.
                    {
                        let mut obs = ObservingBackend::new(conn, inner, &guard);
                        guard.reset();
                        let mut ro = R::test_with_backend(conn, &mut obs);
                        let acc_spaces = spaces(&mut ro, "w1", Target::Account("acc_left"))?;
                        assert_eq!(acc_spaces, vec![("sp_left".into(), "Leftover Group".into())]);
                        let left = leftovers(&mut ro, "w1")?;
                        assert_eq!(left.len(), 1);
                        assert_eq!(left[0].account_id, "acc_left");
                        assert_eq!(left[0].messages, LEFTOVER_MESSAGE_COUNT as i64);
                        assert!(
                            obs.violations.is_empty(),
                            "account/leftover violations (analyze={analyze}): {:?}",
                            obs.violations
                        );
                    }
                    Ok(())
                })
                .expect("read checks");
        }

        // 5. Empty Deletion and empty purge_text execute 0 SQL statements and 0 VM steps.
        store
            .write(|w| -> Result<()> {
                let (st, conn, inner) = w.split_for_test();
                let guard = ProgressGuard::attach(conn)?;
                let mut obs = ObservingBackend::new(conn, inner, &guard);
                guard.reset();
                let mut wo = W::test_with_backend(st, conn, &mut obs);
                delete(
                    &mut wo,
                    Deletion {
                        workspace: "w1",
                        decisions: &[],
                        spaces: &[],
                        messages: &[],
                        parties: &[],
                        accounts: &[],
                        messages_to_purge: &[],
                    },
                    100,
                )?;
                purge_text(&mut wo, &[], 100)?;
                assert_eq!(obs.queries, 0);
                assert_eq!(obs.execs, 0);
                assert_eq!(guard.vm_steps(), 0);
                assert!(obs.violations.is_empty());
                Ok(())
            })
            .expect("empty write checks");

        // 6. Real single-space delete + kept-space text purge stays linear O(N) within VM-step budget.
        store
            .write(|w| -> Result<()> {
                let (st, conn, inner) = w.split_for_test();
                let guard = ProgressGuard::attach(conn)?;
                let mut obs = ObservingBackend::new(conn, inner, &guard);
                guard.reset();
                let mut wo = W::test_with_backend(st, conn, &mut obs);
                let sp0 = vec!["sp_0".to_string()];
                let sp0_decs = vec!["dec_sp0".to_string()];
                let sp0_msgs: Vec<String> = (0..CLEAN_SPACE_MESSAGE_COUNT)
                    .map(|i| format!("m_{i}"))
                    .collect();
                let sp0_parties: Vec<String> = (0..CLEAN_SPACE_PARTY_COUNT)
                    .map(|i| format!("p_{i}"))
                    .collect();
                let sp0_accounts: Vec<String> = (0..CLEAN_SPACE_PARTY_COUNT)
                    .map(|i| format!("a_{i}"))
                    .collect();
                let purge_msgs = vec!["m_kept_purge".to_string()];
                delete(
                    &mut wo,
                    Deletion {
                        workspace: "w1",
                        decisions: &sp0_decs,
                        spaces: &sp0,
                        messages: &sp0_msgs,
                        parties: &sp0_parties,
                        accounts: &sp0_accounts,
                        messages_to_purge: &purge_msgs,
                    },
                    200,
                )?;
                let budget = SINGLE_SPACE_DELETE_BASE_STEPS
                    + (CLEAN_SPACE_MESSAGE_COUNT as u64) * DELETE_STEPS_PER_MESSAGE
                    + (CLEAN_SPACE_PARTY_COUNT as u64) * DELETE_STEPS_PER_PARTY
                    + (EXT_EVENT_COUNT as u64) * DELETE_STEPS_PER_TOTAL_EVENT
                    + (MESSAGE_COUNT as u64) * DELETE_STEPS_PER_TOTAL_MESSAGE;
                let steps = guard.vm_steps();
                assert!(
                    steps <= budget,
                    "single-space delete VM steps {steps} exceeded linear budget {budget}"
                );
                eprintln!(
                    "scale delete summary: execs={} queries={} vm_steps={steps} budget={budget}",
                    obs.execs, obs.queries
                );
                Ok(())
            })
            .expect("delete write check");
    }
}
