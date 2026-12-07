//! Membership of a channel space.

use sea_query::{Cond, Expr, ExprTrait, Func, JoinType, OnConflict, Order, Query, SelectStatement};

use crate::{Read, Result, W};

pub struct Member {
    pub account_id: String,
    pub name: String,
    pub handle: String,
    pub role: String,
    pub joined: i64,
    pub party_id: String,
}

pub fn count(r: &mut impl Read, space: &str) -> Result<i64> {
    Ok(r.one(
        Query::select()
            .expr(Expr::cust("count(*)"))
            .from("space_members")
            .and_where(Expr::col("space_id").eq(space)),
        |row| row.get(0),
    )?
    .unwrap_or_default())
}

pub(crate) fn bots(r: &mut impl Read, space: &str, ids: &[&str]) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let ids = r.db().dialect().text_array(ids)?;
    r.all(
        Query::select()
            .column("account_id")
            .from("space_members")
            .and_where(Expr::col("space_id").eq(space))
            .and_where(Expr::col("account_id").in_subquery(ids))
            .and_where(Expr::col("role").eq("bot")),
        |row| row.get(0),
    )
}

pub fn page(r: &mut impl Read, space: &str, offset: u64, limit: u64) -> Result<Vec<Member>> {
    let account_name: Expr = Func::coalesce([
        Expr::cust_with_expr("NULLIF(?, '')", Expr::col(("a", "display_name"))),
        Expr::col(("a", "handle_display")),
    ])
    .into();
    let role = Expr::col(("m", "role"));
    let precedence = Expr::case(role.clone().eq("owner"), 0i64)
        .case(role.clone().eq("admin"), 1i64)
        .case(role.eq("bot"), 3i64)
        .finally(2i64);
    r.all(
        Query::select()
            .column(("m", "account_id"))
            .expr(account_name.clone())
            .columns([
                ("a", "handle_display"),
                ("m", "role"),
                ("m", "joined"),
                ("a", "party_id"),
            ])
            .from_as("space_members", "m")
            .join_as(
                JoinType::InnerJoin,
                "accounts",
                "a",
                Expr::col(("a", "id")).eq(Expr::col(("m", "account_id"))),
            )
            .and_where(Expr::col(("m", "space_id")).eq(space))
            .order_by_expr(precedence.into(), Order::Asc)
            .order_by_expr(account_name, Order::Asc)
            .order_by(("m", "account_id"), Order::Asc)
            .limit(limit)
            .offset(offset),
        |row| {
            Ok(Member {
                account_id: row.get(0)?,
                name: row.get(1)?,
                handle: row.get(2)?,
                role: row.get(3)?,
                joined: row.get(4)?,
                party_id: row.get(5)?,
            })
        },
    )
}

/// Keep any existing member unchanged, including the role and first join time.
pub fn add(
    w: &mut W<'_>,
    ws: &str,
    space: &str,
    account: &str,
    role: &str,
    now: i64,
) -> Result<bool> {
    Ok(w.exec(
        Query::insert()
            .into_table("space_members")
            .columns(["workspace_id", "space_id", "account_id", "role", "joined"])
            .values_panic([
                ws.into(),
                space.into(),
                account.into(),
                role.into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::columns(["space_id", "account_id"])
                    .do_nothing()
                    .to_owned(),
            ),
    )? == 1)
}

pub fn remove(w: &mut W<'_>, space: &str, account: &str) -> Result<bool> {
    Ok(w.exec(
        Query::delete()
            .from_table("space_members")
            .and_where(Expr::col("space_id").eq(space))
            .and_where(Expr::col("account_id").eq(account)),
    )? == 1)
}

pub(in crate::contract) fn bot_accounts(space: &str) -> sea_query::SelectStatement {
    Query::select()
        .column("account_id")
        .from("space_members")
        .and_where(Expr::col("space_id").eq(space))
        .and_where(Expr::col("role").eq("bot"))
        .take()
}

fn member_accounts(space: &str) -> SelectStatement {
    Query::select()
        .from_as("space_members", "m")
        .join_as(
            JoinType::InnerJoin,
            "accounts",
            "a",
            Expr::col(("a", "id")).equals(("m", "account_id")),
        )
        .and_where(Expr::col(("m", "space_id")).eq(space))
        .take()
}

pub fn has_party(r: &mut impl Read, ws: &str, space: &str, party: &str) -> Result<bool> {
    if !crate::parties::Parties::new(r).is_active(ws, party)? {
        return Ok(false);
    }
    Ok(r.one(
        member_accounts(space)
            .column(("a", "id"))
            .and_where(Expr::col(("m", "workspace_id")).eq(ws))
            .and_where(Expr::col(("a", "party_id")).eq(party))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}

pub fn direct_chats(r: &mut impl Read, ws: &str, party: &str) -> Result<Vec<String>> {
    r.all(
        Query::select()
            .distinct()
            .column(("s", "id"))
            .from_as("spaces", "s")
            .join_as(
                JoinType::InnerJoin,
                "space_members",
                "m",
                Expr::col(("m", "space_id")).equals(("s", "id")),
            )
            .join_as(
                JoinType::InnerJoin,
                "accounts",
                "a",
                Expr::col(("a", "id")).equals(("m", "account_id")),
            )
            .and_where(Expr::col(("a", "party_id")).eq(party))
            .and_where(Expr::col(("s", "workspace_id")).eq(ws))
            .and_where(Expr::col(("s", "kind")).eq("dm"))
            .order_by(("s", "id"), Order::Asc),
        |row| row.get(0),
    )
}

pub struct AudienceMember {
    pub account: String,
    pub party: Option<String>,
    /// Active `workspace_members.user_id` for the space's workspace (`None` if party is inactive,
    /// belongs to another workspace, or is not a member of `workspace_members`).
    pub user: Option<String>,
    /// Active `workspace_members.role` when `user` is `Some`.
    pub role: Option<String>,
    pub name: String,
}

fn is_bot_cond() -> Cond {
    Cond::any()
        .add(Expr::col(("a", "kind")).is_in(["app_bot", "bot"]))
        .add(Expr::col(("p", "contact_kind")).eq("bot"))
        .add(Expr::col(("p", "type")).eq("bot"))
}

/// All non-bot members recorded in `space` (including the sending account if it is a human account).
/// Excludes bot accounts by `accounts.kind`, `parties.contact_kind = 'bot'`, and `parties.type = 'bot'`.
/// Populates `user`/`role` only when the linked party is `active` in the space's workspace AND
/// currently listed in `workspace_members`.
pub fn people(r: &mut impl Read, space: &str) -> Result<Vec<AudienceMember>> {
    let active_party = Expr::col(("p", "status"))
        .eq("active")
        .and(Expr::col(("p", "workspace_id")).equals(("m", "workspace_id")));
    let verified_user: Expr = Expr::case(active_party.clone(), Expr::col(("wm", "user_id")))
        .finally(Option::<String>::None)
        .into();
    let verified_role: Expr = Expr::case(active_party, Expr::col(("wm", "role")))
        .finally(Option::<String>::None)
        .into();
    let mut query = Query::select();
    query
        .columns([("m", "account_id"), ("a", "party_id")])
        .expr(verified_user)
        .expr(verified_role)
        .expr(Func::coalesce([
            Expr::cust_with_expr("NULLIF(?, '')", Expr::col(("a", "display_name"))),
            Expr::col(("p", "name")),
            Expr::col(("a", "handle_display")),
        ]))
        .from_as("space_members", "m")
        .join_as(
            JoinType::InnerJoin,
            "accounts",
            "a",
            Expr::col(("a", "id")).equals(("m", "account_id")),
        )
        .join_as(
            JoinType::LeftJoin,
            "parties",
            "p",
            Expr::col(("p", "id")).equals(("a", "party_id")),
        )
        .join_as(
            JoinType::LeftJoin,
            "workspace_members",
            "wm",
            Expr::col(("wm", "workspace_id"))
                .equals(("m", "workspace_id"))
                .and(Expr::col(("wm", "user_id")).equals(("p", "user_id"))),
        )
        .and_where(Expr::col(("m", "space_id")).eq(space))
        .and_where(Expr::col(("a", "kind")).is_not_in(["app_bot", "bot"]))
        .cond_where(
            Cond::any()
                .add(Expr::col(("p", "contact_kind")).is_null())
                .add(Expr::col(("p", "contact_kind")).ne("bot")),
        )
        .cond_where(
            Cond::any()
                .add(Expr::col(("p", "type")).is_null())
                .add(Expr::col(("p", "type")).ne("bot")),
        )
        .order_by(("m", "joined"), Order::Asc);
    r.all(&query, |row| {
        Ok(AudienceMember {
            account: row.get(0)?,
            party: row.get(1)?,
            user: row.get(2)?,
            role: row.get(3)?,
            name: row.get(4)?,
        })
    })
}

pub(crate) fn has_foreign_bot_query(
    ws: &str,
    space: &str,
    sender_account: &str,
) -> SelectStatement {
    let own_conn = Query::select()
        // Literal `1` avoids an untyped bound `$n` parameter in PostgreSQL EXISTS subqueries.
        .expr(Expr::cust("1"))
        .from_as("connections", "c")
        .and_where(Expr::col(("c", "workspace_id")).eq(ws))
        .and_where(Expr::col(("c", "account_id")).equals(("m", "account_id")))
        .and_where(Expr::col(("c", "status")).eq("ok"))
        .take();
    member_accounts(space)
        .join_as(
            JoinType::LeftJoin,
            "parties",
            "p",
            Expr::col(("p", "id")).equals(("a", "party_id")),
        )
        .column(("a", "id"))
        .cond_where(is_bot_cond())
        .and_where(Expr::col(("m", "account_id")).ne(sender_account))
        .and_where(Expr::exists(own_conn).not())
        .limit(1)
        .take()
}

/// Whether `space` records any bot account/party that is neither `sender_account` nor one of this
/// workspace's own healthy (`"ok"`) connections (e.g. an external or third-party bot that reads the chat).
pub fn has_foreign_bot(
    r: &mut impl Read,
    ws: &str,
    space: &str,
    sender_account: &str,
) -> Result<bool> {
    Ok(r.one(
        &has_foreign_bot_query(ws, space, sender_account),
        |_| Ok(()),
    )?
    .is_some())
}

/// Number of this workspace's own healthy (`"ok"`) bot connections currently active in `space`.
pub fn own_active_bot_count(r: &mut impl Read, ws: &str, space: &str) -> Result<i64> {
    Ok(r.one(
        Query::select()
            .expr(Expr::cust("COUNT(DISTINCT c.account_id)"))
            .from_as("space_identities", "i")
            .join_as(
                JoinType::InnerJoin,
                "connections",
                "c",
                Expr::col(("c", "id"))
                    .equals(("i", "connection_id"))
                    .and(Expr::col(("c", "workspace_id")).eq(ws))
                    .and(Expr::col(("c", "status")).eq("ok")),
            )
            .join_as(
                JoinType::InnerJoin,
                "accounts",
                "a",
                Expr::col(("a", "id")).equals(("c", "account_id")),
            )
            .join_as(
                JoinType::LeftJoin,
                "parties",
                "p",
                Expr::col(("p", "id")).equals(("a", "party_id")),
            )
            .and_where(Expr::col(("i", "space_id")).eq(space))
            .and_where(Expr::col(("i", "left_at")).is_null())
            .cond_where(is_bot_cond()),
        |row| row.get(0),
    )?
    .unwrap_or(0))
}

pub fn recorded_party(r: &mut impl Read, space: &str, party: &str) -> Result<bool> {
    Ok(r.one(
        member_accounts(space)
            .column(("a", "id"))
            .and_where(Expr::col(("a", "party_id")).eq(party))
            .limit(1),
        |_| Ok(()),
    )?
    .is_some())
}
