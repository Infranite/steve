//! Storage contracts for the private owner profile (#1208):
//! - `profile_facts` (`ProfileFacts`)
//! - `profile_source_exclusions` (`ProfileSourceExclusions`)
//! - Read-only cross-source activity, directory identity, current focus, and recent results queries.

use std::collections::{BTreeMap, HashMap, HashSet};

use sea_query::{Condition, Expr, ExprTrait, Func, JoinType, Order, Query};
use steve_channel_api::{ChannelCapabilities, TenantKind};
use steve_types::{
    ProfileArtifactRef, ProfileDataSourceView, ProfileFactOrigin, ProfileFocusItem,
    ProfileFocusKind, ProfileRecentResultItem, ProfileResultKind, ProfileSourceKind,
};

use crate::{R, Read, Result, StoreError, W};

/// Synthetic `source_id` used for Steve chat/usage in `profile_source_exclusions` and data-source lists.
pub const STEVE_CHAT_SOURCE_ID: &str = "steve_chat";
/// Chunk size for SQLite/Postgres `IN (...)` bound-parameter lists.
const SQL_IN_BATCH_SIZE: usize = 500;

const FACT_COLS: [&str; 8] = [
    "workspace_id",
    "user_id",
    "field",
    "origin_class",
    "value_json",
    "computed_at",
    "sample_days",
    "updated_at",
];

/// Closed key set enforced by `profile_facts.field` CHECK constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProfileFactKey {
    OnlineHours,
    Languages,
    RecentResults,
    DirectoryWorkLocation,
    DirectoryManager,
    DirectoryDepartmentChain,
    OverrideName,
    OverrideTitle,
    OverrideDepartmentChain,
    OverrideManager,
    OverrideWorkLocation,
    OwnerHelpWith,
    OwnerInterests,
}

impl ProfileFactKey {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnlineHours => "online_hours",
            Self::Languages => "languages",
            Self::RecentResults => "recent_results",
            Self::DirectoryWorkLocation => "directory_work_location",
            Self::DirectoryManager => "directory_manager",
            Self::DirectoryDepartmentChain => "directory_department_chain",
            Self::OverrideName => "override_name",
            Self::OverrideTitle => "override_title",
            Self::OverrideDepartmentChain => "override_department_chain",
            Self::OverrideManager => "override_manager",
            Self::OverrideWorkLocation => "override_work_location",
            Self::OwnerHelpWith => "owner_help_with",
            Self::OwnerInterests => "owner_interests",
        }
    }

    pub fn from_db(s: &str) -> Option<Self> {
        match s {
            "online_hours" => Some(Self::OnlineHours),
            "languages" => Some(Self::Languages),
            "recent_results" => Some(Self::RecentResults),
            "directory_work_location" => Some(Self::DirectoryWorkLocation),
            "directory_manager" => Some(Self::DirectoryManager),
            "directory_department_chain" => Some(Self::DirectoryDepartmentChain),
            "override_name" => Some(Self::OverrideName),
            "override_title" => Some(Self::OverrideTitle),
            "override_department_chain" => Some(Self::OverrideDepartmentChain),
            "override_manager" => Some(Self::OverrideManager),
            "override_work_location" => Some(Self::OverrideWorkLocation),
            "owner_help_with" => Some(Self::OwnerHelpWith),
            "owner_interests" => Some(Self::OwnerInterests),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileFactRow {
    pub workspace_id: String,
    pub user_id: String,
    pub field: ProfileFactKey,
    pub origin_class: ProfileFactOrigin,
    pub value_json: String,
    pub computed_at: i64,
    pub sample_days: u32,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileActivityEvent {
    pub timestamp_ms: i64,
    pub text: Option<String>,
    pub source_kind: ProfileSourceKind,
    pub source_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirectoryIdentityRow {
    pub user_name: String,
    pub party_id: Option<String>,
    pub party_name: Option<String>,
    pub title: Option<String>,
    pub works_at_dept: Option<String>,
    pub reports_to_name: Option<String>,
    pub directory_source_label: Option<String>,
    pub has_directory_plugin: bool,
    pub directory_provides_work_location: bool,
}

pub struct ProfileFacts<'a, C>(pub &'a mut C);

impl R<'_> {
    pub fn profile_facts(&mut self) -> ProfileFacts<'_, Self> {
        ProfileFacts(self)
    }
}

impl W<'_> {
    pub fn profile_facts(&mut self) -> ProfileFacts<'_, Self> {
        ProfileFacts(self)
    }
}

fn fact_from_row(r: &crate::contract::Row<'_>) -> Result<ProfileFactRow> {
    let field_raw: String = r.get(2)?;
    let origin_raw: String = r.get(3)?;
    let sample_days_raw: i64 = r.get(6)?;
    let field = ProfileFactKey::from_db(&field_raw)
        .ok_or_else(|| StoreError::Rejected(format!("unknown profile_facts.field: {field_raw}")))?;
    let origin_class = ProfileFactOrigin::from_db(&origin_raw).ok_or_else(|| {
        StoreError::Rejected(format!("unknown profile_facts.origin_class: {origin_raw}"))
    })?;
    Ok(ProfileFactRow {
        workspace_id: r.get(0)?,
        user_id: r.get(1)?,
        field,
        origin_class,
        value_json: r.get(4)?,
        computed_at: r.get(5)?,
        sample_days: u32::try_from(std::cmp::Ord::max(sample_days_raw, 0)).unwrap_or(u32::MAX),
        updated_at: r.get(7)?,
    })
}

impl<C: Read> ProfileFacts<'_, C> {
    pub fn get(
        &mut self,
        ws: &str,
        user: &str,
        field: ProfileFactKey,
    ) -> Result<Option<ProfileFactRow>> {
        self.0.one(
            Query::select()
                .columns(FACT_COLS)
                .from("profile_facts")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("user_id").eq(user))
                .and_where(Expr::col("field").eq(field.as_str())),
            fact_from_row,
        )
    }

    pub fn list_for_user(&mut self, ws: &str, user: &str) -> Result<Vec<ProfileFactRow>> {
        self.0.all(
            Query::select()
                .columns(FACT_COLS)
                .from("profile_facts")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("user_id").eq(user))
                .order_by("field", Order::Asc),
            fact_from_row,
        )
    }

    /// Lists `(workspace_id, user_id)` pairs that lack one of the periodic computed/derived facts
    /// or hold a non-overridden row older than `stale_before_ms`.
    pub fn list_stale_members(
        &mut self,
        stale_before_ms: i64,
        limit: usize,
    ) -> Result<Vec<(String, String)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let members: Vec<(String, String)> = self.0.all(
            Query::select()
                .columns(["workspace_id", "user_id"])
                .from("workspace_members")
                .order_by("created", Order::Asc)
                .order_by("workspace_id", Order::Asc)
                .order_by("user_id", Order::Asc),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let facts: Vec<(String, String, String, String, i64)> = self.0.all(
            Query::select()
                .columns([
                    "workspace_id",
                    "user_id",
                    "field",
                    "origin_class",
                    "computed_at",
                ])
                .from("profile_facts")
                .and_where(Expr::col("field").is_in([
                    ProfileFactKey::OnlineHours.as_str(),
                    ProfileFactKey::Languages.as_str(),
                    ProfileFactKey::RecentResults.as_str(),
                ])),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        let mut by_member_field: HashMap<(&str, &str, &str), (&str, i64)> = HashMap::new();
        for (ws, user, field, origin, computed_at) in &facts {
            by_member_field.insert(
                (ws.as_str(), user.as_str(), field.as_str()),
                (origin.as_str(), *computed_at),
            );
        }

        let required = [
            ProfileFactKey::OnlineHours.as_str(),
            ProfileFactKey::Languages.as_str(),
            ProfileFactKey::RecentResults.as_str(),
        ];
        let mut out = Vec::new();
        for (ws, user) in members {
            let is_stale = required.iter().any(|field| {
                match by_member_field.get(&(ws.as_str(), user.as_str(), *field)) {
                    None => true,
                    Some((origin, computed_at)) => {
                        *origin != ProfileFactOrigin::OwnerExplicit.as_str()
                            && *computed_at < stale_before_ms
                    }
                }
            });
            if is_stale {
                out.push((ws, user));
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }
}

impl ProfileFacts<'_, W<'_>> {
    pub fn upsert(&mut self, row: &ProfileFactRow) -> Result<()> {
        self.0.exec(
            Query::insert()
                .into_table("profile_facts")
                .columns(FACT_COLS)
                .values_panic([
                    row.workspace_id.as_str().into(),
                    row.user_id.as_str().into(),
                    row.field.as_str().into(),
                    row.origin_class.as_str().into(),
                    row.value_json.as_str().into(),
                    row.computed_at.into(),
                    i64::from(row.sample_days).into(),
                    row.updated_at.into(),
                ])
                .on_conflict(
                    sea_query::OnConflict::columns(["workspace_id", "user_id", "field"])
                        .update_columns([
                            "origin_class",
                            "value_json",
                            "computed_at",
                            "sample_days",
                            "updated_at",
                        ])
                        .to_owned(),
                ),
        )?;
        Ok(())
    }

    /// Writes `row` unless the existing row in the same write transaction is marked
    /// `owner_explicit`, and returns `true` when the row was inserted or its stored payload changed.
    pub fn upsert_if_not_owner_explicit(&mut self, row: &ProfileFactRow) -> Result<bool> {
        let existing = self.get(&row.workspace_id, &row.user_id, row.field)?;
        if let Some(ref prev) = existing {
            if prev.origin_class == ProfileFactOrigin::OwnerExplicit
                && row.origin_class != ProfileFactOrigin::OwnerExplicit
            {
                return Ok(false);
            }
            if prev.origin_class == row.origin_class
                && prev.value_json == row.value_json
                && prev.sample_days == row.sample_days
                && prev.computed_at == row.computed_at
            {
                return Ok(false);
            }
        }
        let semantic_change = existing.as_ref().is_none_or(|prev| {
            prev.origin_class != row.origin_class
                || prev.value_json != row.value_json
                || prev.sample_days != row.sample_days
        });
        self.upsert(row)?;
        Ok(semantic_change || existing.is_none())
    }

    pub fn delete(&mut self, ws: &str, user: &str, field: ProfileFactKey) -> Result<bool> {
        let n = self.0.exec(
            Query::delete()
                .from_table("profile_facts")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("user_id").eq(user))
                .and_where(Expr::col("field").eq(field.as_str())),
        )?;
        Ok(n > 0)
    }

    pub fn delete_if_not_owner_explicit(
        &mut self,
        ws: &str,
        user: &str,
        field: ProfileFactKey,
    ) -> Result<bool> {
        let Some(prev) = self.get(ws, user, field)? else {
            return Ok(false);
        };
        if prev.origin_class == ProfileFactOrigin::OwnerExplicit {
            return Ok(false);
        }
        self.delete(ws, user, field)
    }
}

pub struct ProfileSourceExclusions<'a, C>(pub &'a mut C);

impl R<'_> {
    pub fn profile_source_exclusions(&mut self) -> ProfileSourceExclusions<'_, Self> {
        ProfileSourceExclusions(self)
    }
}

impl W<'_> {
    pub fn profile_source_exclusions(&mut self) -> ProfileSourceExclusions<'_, Self> {
        ProfileSourceExclusions(self)
    }
}

impl<C: Read> ProfileSourceExclusions<'_, C> {
    pub fn list_for_user(
        &mut self,
        ws: &str,
        user: &str,
    ) -> Result<Vec<(ProfileSourceKind, String)>> {
        let rows: Vec<(String, String)> = self.0.all(
            Query::select()
                .columns(["source_kind", "source_id"])
                .from("profile_source_exclusions")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("user_id").eq(user))
                .order_by("source_kind", Order::Asc)
                .order_by("source_id", Order::Asc),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for (kind_raw, source_id) in rows {
            if let Some(kind) = ProfileSourceKind::from_db(&kind_raw) {
                out.push((kind, source_id));
            }
        }
        Ok(out)
    }
}

impl ProfileSourceExclusions<'_, W<'_>> {
    pub fn set_excluded(
        &mut self,
        ws: &str,
        user: &str,
        kind: ProfileSourceKind,
        source_id: &str,
        excluded: bool,
        now_ms: i64,
    ) -> Result<()> {
        if excluded {
            self.0.exec(
                Query::insert()
                    .into_table("profile_source_exclusions")
                    .columns([
                        "workspace_id",
                        "user_id",
                        "source_kind",
                        "source_id",
                        "created_at",
                    ])
                    .values_panic([
                        ws.into(),
                        user.into(),
                        kind.as_str().into(),
                        source_id.into(),
                        now_ms.into(),
                    ])
                    .on_conflict(
                        sea_query::OnConflict::columns([
                            "workspace_id",
                            "user_id",
                            "source_kind",
                            "source_id",
                        ])
                        .do_nothing()
                        .to_owned(),
                    ),
            )?;
        } else {
            self.0.exec(
                Query::delete()
                    .from_table("profile_source_exclusions")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("user_id").eq(user))
                    .and_where(Expr::col("source_kind").eq(kind.as_str()))
                    .and_where(Expr::col("source_id").eq(source_id)),
            )?;
        }
        Ok(())
    }
}

struct OwnerIdentityClosure {
    party_ids: HashSet<String>,
    party_account_ids: HashSet<String>,
    user_conn_ids: HashSet<String>,
    member_count: i64,
}

fn load_owner_closure(r: &mut impl Read, ws: &str, user_id: &str) -> Result<OwnerIdentityClosure> {
    let member_count = crate::Members::new(r).count(ws)?;
    let parties: Vec<String> = r.all(
        Query::select()
            .column("id")
            .from("parties")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("user_id").eq(user_id))
            .and_where(Expr::col("status").eq("active")),
        |row| row.get(0),
    )?;
    let party_ids: HashSet<String> = parties.iter().cloned().collect();
    let mut party_account_ids = HashSet::new();
    if !parties.is_empty() {
        for batch in parties.chunks(SQL_IN_BATCH_SIZE) {
            let acct_ids: Vec<String> = r.all(
                Query::select()
                    .column("id")
                    .from("accounts")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("party_id").is_in(batch.iter().map(String::as_str)))
                    .and_where(Expr::col("status").eq("active")),
                |row| row.get(0),
            )?;
            party_account_ids.extend(acct_ids);
        }
    }
    let user_conn_ids: HashSet<String> = r
        .all(
            Query::select()
                .column("id")
                .from("connections")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("created_by").eq(user_id)),
            |row| row.get(0),
        )?
        .into_iter()
        .collect();
    Ok(OwnerIdentityClosure {
        party_ids,
        party_account_ids,
        user_conn_ids,
        member_count,
    })
}

pub fn workspace_member_count(r: &mut impl Read, ws: &str) -> Result<i64> {
    crate::Members::new(r).count(ws)
}

fn collect_activity_events_all(
    r: &mut impl Read,
    ws: &str,
    user_id: &str,
    since_ms: i64,
    now_ms: i64,
) -> Result<Vec<ProfileActivityEvent>> {
    let closure = load_owner_closure(r, ws, user_id)?;
    let mut out = Vec::new();

    struct ChanActivityRow {
        space_id: String,
        system_id: String,
        space_ext: String,
        msg_ext: Option<String>,
        ts: i64,
        direction: String,
        sender_acct: Option<String>,
        sender_party: Option<String>,
        on_behalf: String,
        actor_origin: Option<String>,
        purged: Option<i64>,
        text: Option<String>,
        space_conn: Option<String>,
    }

    // 1. Channel IM messages: owner manual inbound or owner/proxy outbound, excluding bot-authored
    // `on_behalf IN ('none', 'persona')`, deduplicated across multiple connections sharing a space.
    let chan_ts = Expr::cust(
        "COALESCE(cm.ext_created, CASE WHEN cm.direction = 'out' THEN COALESCE(cm.sent, cm.created) ELSE cm.created END)",
    );
    let chan_rows: Vec<ChanActivityRow> = r.all(
        Query::select()
            .column(("cm", "id"))
            .column(("cm", "space_id"))
            .column(("s", "system_id"))
            .column(("s", "external_id"))
            .column(("cm", "external_id"))
            .expr(chan_ts.clone())
            .column(("cm", "direction"))
            .column(("cm", "sender_account_id"))
            .column(("cm", "sender_party_id"))
            .column(("cm", "on_behalf"))
            .column(("cm", "actor_origin"))
            .column(("cm", "purged"))
            .column(("cm", "text"))
            .column(("s", "connection_id"))
            .from_as("chan_messages", "cm")
            .join_as(
                JoinType::InnerJoin,
                "spaces",
                "s",
                Expr::col(("s", "id")).equals(("cm", "space_id")),
            )
            .and_where(Expr::col(("cm", "workspace_id")).eq(ws))
            .and_where(Expr::col(("cm", "kind")).eq("message"))
            .and_where(Expr::col(("cm", "deleted_at")).is_null())
            .and_where(Expr::col(("cm", "status")).is_in(["received", "sent"]))
            .and_where(chan_ts.clone().gte(since_ms))
            .and_where(chan_ts.clone().lte(now_ms))
            .order_by_expr(chan_ts, Order::Asc)
            .order_by(("cm", "id"), Order::Asc),
        |row| {
            Ok(ChanActivityRow {
                space_id: row.get(1)?,
                system_id: row.get(2)?,
                space_ext: row.get(3)?,
                msg_ext: row.get(4)?,
                ts: row.get(5)?,
                direction: row.get(6)?,
                sender_acct: row.get(7)?,
                sender_party: row.get(8)?,
                on_behalf: row.get(9)?,
                actor_origin: row.get(10)?,
                purged: row.get(11)?,
                text: row.get(12)?,
                space_conn: row.get(13)?,
            })
        },
    )?;
    let mut seen_chan: HashSet<(String, String, String)> = HashSet::new();
    for cr in chan_rows {
        let sender_matches = cr
            .sender_party
            .as_deref()
            .is_some_and(|p| closure.party_ids.contains(p))
            || cr
                .sender_acct
                .as_deref()
                .is_some_and(|a| closure.party_account_ids.contains(a));
        let owner_authored = if cr.direction == "in" {
            cr.actor_origin.as_deref() == Some("self_manual")
                && (sender_matches
                    || (closure.member_count <= 1
                        && cr
                            .space_conn
                            .as_deref()
                            .is_some_and(|c| closure.user_conn_ids.contains(c))))
        } else if cr.direction == "out" {
            !matches!(cr.on_behalf.as_str(), "none" | "persona")
                && (sender_matches
                    || (closure.member_count <= 1
                        && cr
                            .space_conn
                            .as_deref()
                            .is_some_and(|c| closure.user_conn_ids.contains(c))))
        } else {
            false
        };
        if !owner_authored {
            continue;
        }
        if let Some(ext_id) = cr.msg_ext
            && !seen_chan.insert((cr.system_id, cr.space_ext, ext_id))
        {
            continue;
        }
        let body = if cr.purged.is_some() {
            None
        } else {
            cr.text.filter(|t| !t.trim().is_empty())
        };
        out.push(ProfileActivityEvent {
            timestamp_ms: cr.ts,
            text: body,
            source_kind: ProfileSourceKind::ChannelSpace,
            source_id: cr.space_id,
        });
    }

    struct MailActivityRow {
        conn_id: String,
        ts: i64,
        from_acct: Option<String>,
        from_party: Option<String>,
        thread_created_by: String,
        purged: Option<i64>,
        body_new: Option<String>,
        body_text: Option<String>,
        snippet: String,
    }

    // 2. Sent Mail: synced Sent-folder mail (`direction = 'out', status = 'received'`) as well as
    // Hub-sent mail (`status = 'sent'`), excluding `bulk = 1`.
    let mail_rows: Vec<MailActivityRow> = r.all(
        Query::select()
            .column(("m", "connection_id"))
            .column(("m", "date"))
            .column(("m", "from_account_id"))
            .column(("m", "from_party_id"))
            .column(("mt", "created_by"))
            .column(("m", "purged"))
            .column(("m", "body_new"))
            .column(("m", "body_text"))
            .column(("m", "snippet"))
            .from_as("mail_messages", "m")
            .join_as(
                JoinType::InnerJoin,
                "mail_threads",
                "mt",
                Expr::col(("mt", "id")).equals(("m", "thread_id")),
            )
            .and_where(Expr::col(("m", "workspace_id")).eq(ws))
            .and_where(Expr::col(("m", "direction")).eq("out"))
            .and_where(Expr::col(("m", "status")).is_in(["received", "sent"]))
            .and_where(Expr::col(("m", "bulk")).eq(0_i64))
            .and_where(Expr::col(("m", "date")).gte(since_ms))
            .and_where(Expr::col(("m", "date")).lte(now_ms))
            .order_by(("m", "date"), Order::Asc),
        |row| {
            Ok(MailActivityRow {
                conn_id: row.get(0)?,
                ts: row.get(1)?,
                from_acct: row.get(2)?,
                from_party: row.get(3)?,
                thread_created_by: row.get(4)?,
                purged: row.get(5)?,
                body_new: row.get(6)?,
                body_text: row.get(7)?,
                snippet: row.get(8)?,
            })
        },
    )?;
    for mr in mail_rows {
        let has_explicit_from = mr
            .from_party
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || mr
                .from_acct
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        let from_matches = mr
            .from_party
            .as_deref()
            .is_some_and(|p| closure.party_ids.contains(p))
            || mr
                .from_acct
                .as_deref()
                .is_some_and(|a| closure.party_account_ids.contains(a));
        let owned = if has_explicit_from {
            from_matches
        } else {
            mr.thread_created_by == user_id
                || (closure.member_count <= 1 && closure.user_conn_ids.contains(&mr.conn_id))
        };
        if !owned {
            continue;
        }
        let body = if mr.purged.is_some() {
            None
        } else {
            [
                mr.body_new.as_deref(),
                mr.body_text.as_deref(),
                Some(mr.snippet.as_str()),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(str::to_owned)
        };
        out.push(ProfileActivityEvent {
            timestamp_ms: mr.ts,
            text: body,
            source_kind: ProfileSourceKind::MailConnection,
            source_id: mr.conn_id,
        });
    }

    // 3. Steve chat / usage: in multi-member workspaces, strictly join `messages` through
    // `thread_reply_tasks.user_id` so member B never reads member A's messages.
    if closure.member_count <= 1 {
        let msg_rows: Vec<(i64, String)> = r.all(
            Query::select()
                .columns(["created", "text"])
                .from("messages")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("author").eq("me"))
                .and_where(Expr::col("created").gte(since_ms))
                .and_where(Expr::col("created").lte(now_ms)),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        for (ts, text) in msg_rows {
            out.push(ProfileActivityEvent {
                timestamp_ms: ts,
                text: Some(text).filter(|s| !s.trim().is_empty()),
                source_kind: ProfileSourceKind::SteveChat,
                source_id: STEVE_CHAT_SOURCE_ID.to_owned(),
            });
        }
    } else {
        let msg_rows: Vec<(i64, String)> = r.all(
            Query::select()
                .distinct()
                .column(("m", "created"))
                .column(("m", "text"))
                .from_as("messages", "m")
                .join_as(
                    JoinType::InnerJoin,
                    "thread_reply_tasks",
                    "t",
                    Expr::col(("t", "origin_message_id")).equals(("m", "id")),
                )
                .and_where(Expr::col(("t", "workspace_id")).eq(ws))
                .and_where(Expr::col(("t", "user_id")).eq(user_id))
                .and_where(Expr::col(("m", "workspace_id")).eq(ws))
                .and_where(Expr::col(("m", "author")).eq("me"))
                .and_where(Expr::col(("m", "created")).gte(since_ms))
                .and_where(Expr::col(("m", "created")).lte(now_ms)),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        for (ts, text) in msg_rows {
            out.push(ProfileActivityEvent {
                timestamp_ms: ts,
                text: Some(text).filter(|s| !s.trim().is_empty()),
                source_kind: ProfileSourceKind::SteveChat,
                source_id: STEVE_CHAT_SOURCE_ID.to_owned(),
            });
        }
    }

    let mut timeline_q = Query::select();
    timeline_q
        .column(("t", "ts"))
        .from_as("timeline", "t")
        .join_as(
            JoinType::InnerJoin,
            "items",
            "i",
            Expr::col(("i", "id")).equals(("t", "item_id")),
        )
        .and_where(Expr::col(("i", "workspace_id")).eq(ws))
        .and_where(Expr::col(("t", "kind")).eq("me"))
        .and_where(Expr::col(("t", "ts")).gte(since_ms))
        .and_where(Expr::col(("t", "ts")).lte(now_ms));
    if closure.member_count <= 1 {
        timeline_q.and_where(Expr::col(("t", "actor")).is_in(["me", user_id]));
    } else {
        timeline_q.and_where(Expr::col(("t", "actor")).eq(user_id));
    }
    let tl_rows: Vec<i64> = r.all(&timeline_q, |row| row.get(0))?;
    for ts in tl_rows {
        out.push(ProfileActivityEvent {
            timestamp_ms: ts,
            text: None,
            source_kind: ProfileSourceKind::SteveChat,
            source_id: STEVE_CHAT_SOURCE_ID.to_owned(),
        });
    }

    let audit_rows: Vec<i64> = r.all(
        Query::select()
            .column("ts")
            .from("audit")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("actor").eq(user_id))
            .and_where(Expr::col("ts").gte(since_ms))
            .and_where(Expr::col("ts").lte(now_ms)),
        |row| row.get(0),
    )?;
    for ts in audit_rows {
        out.push(ProfileActivityEvent {
            timestamp_ms: ts,
            text: None,
            source_kind: ProfileSourceKind::SteveChat,
            source_id: STEVE_CHAT_SOURCE_ID.to_owned(),
        });
    }

    Ok(out)
}

pub fn activity_events_since(
    r: &mut impl Read,
    ws: &str,
    user_id: &str,
    since_ms: i64,
    now_ms: i64,
    exclusions: &HashSet<(ProfileSourceKind, String)>,
) -> Result<Vec<ProfileActivityEvent>> {
    let mut events = collect_activity_events_all(r, ws, user_id, since_ms, now_ms)?;
    events.retain(|ev| !exclusions.contains(&(ev.source_kind, ev.source_id.clone())));
    Ok(events)
}

pub fn list_profile_data_sources(
    r: &mut impl Read,
    ws: &str,
    user_id: &str,
    since_ms: i64,
    now_ms: i64,
    exclusions: &HashSet<(ProfileSourceKind, String)>,
) -> Result<Vec<ProfileDataSourceView>> {
    let events = collect_activity_events_all(r, ws, user_id, since_ms, now_ms)?;
    let mut counts: BTreeMap<(ProfileSourceKind, String), u32> = BTreeMap::new();
    for ev in &events {
        let entry = counts
            .entry((ev.source_kind, ev.source_id.clone()))
            .or_insert(0);
        *entry = entry.saturating_add(1);
    }
    for (kind, source_id) in exclusions {
        counts.entry((*kind, source_id.clone())).or_insert(0);
    }

    let space_ids: Vec<String> = counts
        .keys()
        .filter(|(k, _)| *k == ProfileSourceKind::ChannelSpace)
        .map(|(_, id)| id.clone())
        .collect();
    let mut space_names: HashMap<String, String> = HashMap::new();
    for batch in space_ids.chunks(SQL_IN_BATCH_SIZE) {
        for (id, name) in r.all(
            Query::select()
                .columns(["id", "name"])
                .from("spaces")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").is_in(batch.iter().map(String::as_str))),
            |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
        )? {
            space_names.insert(id, name);
        }
    }

    let conn_ids: Vec<String> = counts
        .keys()
        .filter(|(k, _)| *k == ProfileSourceKind::MailConnection)
        .map(|(_, id)| id.clone())
        .collect();
    let mut conn_labels: HashMap<String, String> = HashMap::new();
    for batch in conn_ids.chunks(SQL_IN_BATCH_SIZE) {
        for (id, adapter, handle) in r.all(
            Query::select()
                .column(("c", "id"))
                .column(("c", "adapter"))
                .column(("a", "handle_display"))
                .from_as("connections", "c")
                .join_as(
                    JoinType::LeftJoin,
                    "accounts",
                    "a",
                    Expr::col(("a", "id")).equals(("c", "account_id")),
                )
                .and_where(Expr::col(("c", "workspace_id")).eq(ws))
                .and_where(Expr::col(("c", "id")).is_in(batch.iter().map(String::as_str))),
            |row| {
                Ok((
                    row.get::<String>(0)?,
                    row.get::<String>(1)?,
                    row.get::<Option<String>>(2)?,
                ))
            },
        )? {
            let label = handle
                .filter(|h| !h.trim().is_empty())
                .unwrap_or_else(|| format!("mail:{adapter}"));
            conn_labels.insert(id, label);
        }
    }

    let mut out = Vec::with_capacity(counts.len());
    for ((kind, source_id), message_count) in counts {
        let excluded = exclusions.contains(&(kind, source_id.clone()));
        let label = match kind {
            ProfileSourceKind::ChannelSpace => space_names
                .get(&source_id)
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| source_id.clone()),
            ProfileSourceKind::MailConnection => conn_labels
                .get(&source_id)
                .cloned()
                .unwrap_or_else(|| source_id.clone()),
            ProfileSourceKind::SteveChat => "Steve".to_owned(),
        };
        out.push(ProfileDataSourceView {
            kind,
            source_id,
            label,
            message_count,
            excluded,
        });
    }
    out.sort_by(|a, b| {
        b.message_count
            .cmp(&a.message_count)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.source_id.cmp(&b.source_id))
    });
    Ok(out)
}

pub fn query_directory_identity(
    r: &mut impl Read,
    ws: &str,
    user_id: &str,
) -> Result<DirectoryIdentityRow> {
    let user_name: String = r
        .one(
            Query::select()
                .column("name")
                .from("users")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(user_id)),
            |row| row.get(0),
        )?
        .unwrap_or_default();

    let party_row: Option<(String, String)> = r.one(
        Query::select()
            .columns(["id", "name"])
            .from("parties")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("user_id").eq(user_id))
            .and_where(Expr::col("status").eq("active"))
            .order_by("created", Order::Asc)
            .limit(1),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;

    let mut title = None;
    let mut works_at_dept = None;
    let mut directory_source_label = None;
    let mut reports_to_name = None;

    if let Some((ref pid, _)) = party_row {
        let dialect = r.db().dialect();
        if let Some((t, d, src)) = r.one(
            Query::select()
                .expr(dialect.json_field(Expr::col(("l", "props")), "title"))
                .expr(dialect.json_field(Expr::col(("l", "props")), "dept"))
                .column(("l", "source"))
                .from_as("links", "l")
                .join_as(
                    JoinType::InnerJoin,
                    "parties",
                    "o",
                    Expr::col(("o", "id")).equals(("l", "object_id")),
                )
                .and_where(Expr::col(("l", "workspace_id")).eq(ws))
                .and_where(Expr::col(("l", "subject_type")).eq("party"))
                .and_where(Expr::col(("l", "subject_id")).eq(pid.as_str()))
                .and_where(Expr::col(("l", "predicate")).eq("works_at"))
                .and_where(Expr::col(("l", "object_type")).eq("party"))
                .and_where(
                    dialect
                        .json_field(Expr::col(("l", "props")), "to")
                        .is_null(),
                )
                .and_where(Expr::col(("o", "status")).eq("active"))
                .order_by(("l", "created"), Order::Desc)
                .limit(1),
            |row| {
                Ok((
                    row.get::<Option<String>>(0)?,
                    row.get::<Option<String>>(1)?,
                    row.get::<String>(2)?,
                ))
            },
        )? {
            title = t.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
            works_at_dept = d.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
            if !src.trim().is_empty() && src != "manual" {
                directory_source_label = Some(src);
            }
        }

        reports_to_name = r
            .one(
                Query::select()
                    .column(("m", "name"))
                    .from_as("links", "l")
                    .join_as(
                        JoinType::InnerJoin,
                        "parties",
                        "m",
                        Expr::col(("m", "id")).equals(("l", "object_id")),
                    )
                    .and_where(Expr::col(("l", "workspace_id")).eq(ws))
                    .and_where(Expr::col(("l", "subject_type")).eq("party"))
                    .and_where(Expr::col(("l", "subject_id")).eq(pid.as_str()))
                    .and_where(Expr::col(("l", "predicate")).eq("reports_to"))
                    .and_where(Expr::col(("l", "object_type")).eq("party"))
                    .and_where(Expr::col(("m", "status")).eq("active"))
                    .order_by(("l", "created"), Order::Desc)
                    .limit(1),
                |row| row.get::<String>(0),
            )?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }

    let member_count = workspace_member_count(r, ws)?;
    let conn_rows: Vec<(String, Option<String>, Option<String>)> = r.all(
        Query::select()
            .columns(["created_by", "tenant_kind", "capabilities_json"])
            .from("connections")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("status").eq("ok")),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let mut has_directory_plugin = false;
    let mut directory_provides_work_location = false;
    for (created_by, tenant_kind, caps_raw) in conn_rows {
        let relevant = created_by == user_id
            || member_count <= 1
            || tenant_kind.as_deref() == Some(TenantKind::Enterprise.code_str());
        if !relevant {
            continue;
        }
        let Some(caps_json) = caps_raw else {
            continue;
        };
        let Ok(caps) = serde_json::from_str::<ChannelCapabilities>(&caps_json) else {
            continue;
        };
        if caps.directory.is_usable() {
            has_directory_plugin = true;
            if caps
                .directory
                .spec()
                .is_some_and(|spec| spec.provides_work_location)
            {
                directory_provides_work_location = true;
            }
        }
    }

    Ok(DirectoryIdentityRow {
        user_name,
        party_id: party_row.as_ref().map(|(id, _)| id.clone()),
        party_name: party_row.map(|(_, name)| name),
        title,
        works_at_dept,
        reports_to_name,
        directory_source_label,
        has_directory_plugin,
        directory_provides_work_location,
    })
}

trait TenantKindCode {
    fn code_str(self) -> &'static str;
}

impl TenantKindCode for TenantKind {
    fn code_str(self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Enterprise => "enterprise",
            Self::Community => "community",
            Self::Unknown => "unknown",
        }
    }
}

fn matter_belongs_to_user_expr(ws: &str, user_id: &str) -> Expr {
    Expr::exists(
        Query::select()
            .expr(Expr::cust("1"))
            .from_as("matter_parties", "mp")
            .join_as(
                JoinType::InnerJoin,
                "parties",
                "p",
                Expr::col(("p", "id")).equals(("mp", "party_id")),
            )
            .and_where(Expr::col(("mp", "matter_id")).equals(("m", "id")))
            .and_where(Expr::col(("p", "workspace_id")).eq(ws))
            .and_where(Expr::col(("p", "user_id")).eq(user_id))
            .and_where(Expr::col(("p", "status")).eq("active"))
            .take(),
    )
}

fn apply_multi_member_matter_scope(
    q: &mut sea_query::SelectStatement,
    ws: &str,
    user_id: &str,
    is_owner: bool,
) {
    let mine = matter_belongs_to_user_expr(ws, user_id);
    if !is_owner {
        q.and_where(mine);
        return;
    }
    let other_party = Expr::exists(
        Query::select()
            .expr(Expr::cust("1"))
            .from_as("matter_parties", "mp")
            .join_as(
                JoinType::InnerJoin,
                "parties",
                "p",
                Expr::col(("p", "id")).equals(("mp", "party_id")),
            )
            .and_where(Expr::col(("mp", "matter_id")).equals(("m", "id")))
            .and_where(Expr::col(("p", "workspace_id")).eq(ws))
            .and_where(Expr::col(("p", "user_id")).is_not_null())
            .and_where(Expr::col(("p", "user_id")).ne(""))
            .and_where(Expr::col(("p", "user_id")).ne(user_id))
            .and_where(Expr::col(("p", "status")).eq("active"))
            .take(),
    );
    let other_item = Expr::exists(
        Query::select()
            .expr(Expr::cust("1"))
            .from_as("links", "l")
            .join_as(
                JoinType::InnerJoin,
                "items",
                "i",
                Expr::col(("i", "id")).equals(("l", "object_id")),
            )
            .and_where(Expr::col(("l", "workspace_id")).eq(ws))
            .and_where(Expr::col(("l", "subject_type")).eq("matter"))
            .and_where(Expr::col(("l", "subject_id")).equals(("m", "id")))
            .and_where(Expr::col(("l", "predicate")).eq("about"))
            .and_where(Expr::col(("l", "object_type")).eq("item"))
            .and_where(Expr::col(("i", "requested_by")).is_not_null())
            .and_where(Expr::col(("i", "requested_by")).ne(""))
            .and_where(Expr::col(("i", "requested_by")).ne(user_id))
            .take(),
    );
    let other_todo = Expr::exists(
        Query::select()
            .expr(Expr::cust("1"))
            .from_as("todos", "t")
            .and_where(Expr::col(("t", "workspace_id")).eq(ws))
            .and_where(Expr::col(("t", "matter_id")).equals(("m", "id")))
            .and_where(Expr::col(("t", "owner")).ne(""))
            .and_where(Expr::col(("t", "owner")).ne(user_id))
            .take(),
    );
    let other_creator = Expr::exists(
        Query::select()
            .expr(Expr::cust("1"))
            .from_as("workspace_members", "wm")
            .and_where(Expr::col(("wm", "workspace_id")).eq(ws))
            .and_where(Expr::col(("wm", "user_id")).equals(("m", "created_by")))
            .and_where(Expr::col(("wm", "user_id")).ne(user_id))
            .take(),
    );
    q.and_where(
        Condition::any()
            .add(mine)
            .add(
                Condition::all()
                    .add(other_party.not())
                    .add(other_item.not())
                    .add(other_todo.not())
                    .add(other_creator.not()),
            )
            .into(),
    );
}

pub fn mail_thread_connection_id(
    r: &mut impl Read,
    ws: &str,
    thread_id: &str,
) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("connection_id")
            .from("mail_threads")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(thread_id)),
        |row| row.get(0),
    )
}

pub fn chan_message_space_id(
    r: &mut impl Read,
    ws: &str,
    message_id: &str,
) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("space_id")
            .from("chan_messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(message_id)),
        |row| row.get(0),
    )
}

pub fn mail_draft_connection_id(
    r: &mut impl Read,
    ws: &str,
    draft_id: &str,
) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("connection_id")
            .from("mail_drafts")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(draft_id)),
        |row| row.get(0),
    )
}

pub fn digest_packet_conv(r: &mut impl Read, ws: &str, packet_id: &str) -> Result<Option<String>> {
    r.one(
        Query::select()
            .column("conv")
            .from("digest_packets")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(packet_id)),
        |row| row.get(0),
    )
}

pub fn query_current_focus(
    r: &mut impl Read,
    ws: &str,
    user_id: &str,
    since_ms: i64,
    limit: usize,
) -> Result<Vec<ProfileFocusItem>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let member_count = workspace_member_count(r, ws)?;
    let is_owner = crate::Members::new(r).is_owner(ws, user_id)?;

    let mut out = Vec::new();
    let goals: Vec<(String, String, i64, Option<String>)> = r.all(
        Query::select()
            .columns(["id", "text"])
            .expr(Func::coalesce([Expr::col("updated"), Expr::col("created")]))
            .column("target_date")
            .from("todos")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(user_id))
            .and_where(Expr::col("kind").eq("goal"))
            .and_where(Expr::col("state").eq("open"))
            .order_by("updated", Order::Desc)
            .limit(limit as u64),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    for (id, title, updated_at, target_date) in goals {
        if title.trim().is_empty() {
            continue;
        }
        out.push(ProfileFocusItem {
            kind: ProfileFocusKind::Goal,
            id,
            title,
            updated_at,
            target_date,
        });
    }

    let matter_ts = Func::coalesce([Expr::col(("m", "last_at")), Expr::col(("m", "updated"))]);
    let mut matter_q = Query::select();
    matter_q
        .column(("m", "id"))
        .column(("m", "title"))
        .expr(matter_ts.clone())
        .from_as("matters", "m")
        .and_where(Expr::col(("m", "workspace_id")).eq(ws))
        .and_where(Expr::col(("m", "state")).eq("open"))
        .and_where(Expr::from(matter_ts.clone()).gte(since_ms))
        .order_by_expr(Expr::from(matter_ts), Order::Desc)
        .limit(limit as u64);
    if member_count > 1 {
        apply_multi_member_matter_scope(&mut matter_q, ws, user_id, is_owner);
    }
    let matters: Vec<(String, String, i64)> =
        r.all(&matter_q, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    for (id, title, updated_at) in matters {
        if title.trim().is_empty() {
            continue;
        }
        out.push(ProfileFocusItem {
            kind: ProfileFocusKind::Matter,
            id,
            title,
            updated_at,
            target_date: None,
        });
    }

    out.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out.truncate(limit);
    Ok(out)
}

pub fn query_recent_results(
    r: &mut impl Read,
    ws: &str,
    user_id: &str,
    since_ms: i64,
    limit: usize,
) -> Result<Vec<ProfileRecentResultItem>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let member_count = workspace_member_count(r, ws)?;
    let is_owner = crate::Members::new(r).is_owner(ws, user_id)?;
    let multi_member = member_count > 1;

    let goal_ts = Func::coalesce([Expr::col("closed"), Expr::col("updated")]);
    let goals: Vec<(String, String, i64, Option<String>)> = r.all(
        Query::select()
            .columns(["id", "text"])
            .expr(goal_ts.clone())
            .column("item_id")
            .from("todos")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("owner").eq(user_id))
            .and_where(Expr::col("kind").eq("goal"))
            .and_where(Expr::col("state").eq("done"))
            .and_where(Expr::from(goal_ts.clone()).gte(since_ms))
            .order_by_expr(Expr::from(goal_ts), Order::Desc)
            .limit(limit as u64),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;

    let item_ts = Func::coalesce([Expr::col(("i", "closed_at")), Expr::col(("i", "updated"))]);
    let mut items_q = Query::select();
    items_q
        .column(("i", "id"))
        .column(("i", "title"))
        .expr(item_ts.clone())
        .from_as("items", "i")
        .and_where(Expr::col(("i", "workspace_id")).eq(ws))
        .and_where(Expr::col(("i", "phase")).eq("closed"))
        .and_where(Expr::col(("i", "outcome")).eq("completed"))
        .and_where(Expr::from(item_ts.clone()).gte(since_ms))
        .order_by_expr(Expr::from(item_ts), Order::Desc)
        .limit(limit as u64);
    if multi_member {
        if is_owner {
            items_q.and_where(
                Condition::any()
                    .add(Expr::col(("i", "requested_by")).is_null())
                    .add(Expr::col(("i", "requested_by")).eq(""))
                    .add(Expr::col(("i", "requested_by")).eq(user_id))
                    .into(),
            );
        } else {
            items_q.and_where(Expr::col(("i", "requested_by")).eq(user_id));
        }
    }
    let items: Vec<(String, String, i64)> =
        r.all(&items_q, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;

    let mut matters_q = Query::select();
    matters_q
        .column(("m", "id"))
        .column(("m", "title"))
        .column(("m", "updated"))
        .from_as("matters", "m")
        .and_where(Expr::col(("m", "workspace_id")).eq(ws))
        .and_where(Expr::col(("m", "state")).eq("done"))
        .and_where(Expr::col(("m", "updated")).gte(since_ms))
        .order_by(("m", "updated"), Order::Desc)
        .limit(limit as u64);
    if multi_member {
        apply_multi_member_matter_scope(&mut matters_q, ws, user_id, is_owner);
    }
    let matters: Vec<(String, String, i64)> = r.all(&matters_q, |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;

    // Map each matter id to related item ids (via `links(about)` or `todos.matter_id -> item_id`).
    let matter_ids: Vec<&str> = matters.iter().map(|(id, _, _)| id.as_str()).collect();
    let mut matter_item_ids: HashMap<String, Vec<String>> = HashMap::new();
    let mut all_item_ids: HashSet<String> = HashSet::new();
    for (id, _, _) in &items {
        all_item_ids.insert(id.clone());
    }
    for (_, _, _, item_id) in &goals {
        if let Some(iid) = item_id {
            all_item_ids.insert(iid.clone());
        }
    }
    for batch in matter_ids.chunks(SQL_IN_BATCH_SIZE) {
        let mut links_q = Query::select();
        links_q
            .columns([("l", "subject_id"), ("l", "object_id")])
            .from_as("links", "l")
            .and_where(Expr::col(("l", "workspace_id")).eq(ws))
            .and_where(Expr::col(("l", "subject_type")).eq("matter"))
            .and_where(Expr::col(("l", "subject_id")).is_in(batch.iter().copied()))
            .and_where(Expr::col(("l", "predicate")).eq("about"))
            .and_where(Expr::col(("l", "object_type")).eq("item"));
        if multi_member {
            links_q.join_as(
                JoinType::InnerJoin,
                "items",
                "i",
                Expr::col(("i", "id")).equals(("l", "object_id")),
            );
            if is_owner {
                links_q.and_where(
                    Condition::any()
                        .add(Expr::col(("i", "requested_by")).is_null())
                        .add(Expr::col(("i", "requested_by")).eq(""))
                        .add(Expr::col(("i", "requested_by")).eq(user_id))
                        .into(),
                );
            } else {
                links_q.and_where(Expr::col(("i", "requested_by")).eq(user_id));
            }
        }
        for (mid, iid) in r.all(&links_q, |row| {
            Ok((row.get::<String>(0)?, row.get::<String>(1)?))
        })? {
            all_item_ids.insert(iid.clone());
            matter_item_ids.entry(mid).or_default().push(iid);
        }

        let mut todos_q = Query::select();
        todos_q
            .columns(["matter_id", "item_id"])
            .from("todos")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("matter_id").is_in(batch.iter().copied()))
            .and_where(Expr::col("item_id").is_not_null());
        if multi_member {
            if is_owner {
                todos_q.and_where(
                    Condition::any()
                        .add(Expr::col("owner").eq(""))
                        .add(Expr::col("owner").eq(user_id))
                        .into(),
                );
            } else {
                todos_q.and_where(Expr::col("owner").eq(user_id));
            }
        }
        for (mid_opt, iid_opt) in r.all(&todos_q, |row| {
            Ok((row.get::<Option<String>>(0)?, row.get::<Option<String>>(1)?))
        })? {
            if let (Some(mid), Some(iid)) = (mid_opt, iid_opt) {
                all_item_ids.insert(iid.clone());
                matter_item_ids.entry(mid).or_default().push(iid);
            }
        }
    }

    let mut artifacts_by_item: HashMap<String, Vec<ProfileArtifactRef>> = HashMap::new();
    if !all_item_ids.is_empty() {
        let item_vec: Vec<String> = all_item_ids.into_iter().collect();
        for batch in item_vec.chunks(SQL_IN_BATCH_SIZE) {
            for (aid, iid, title, kind) in r.all(
                Query::select()
                    .columns(["id", "item_id", "title", "kind"])
                    .from("artifacts")
                    .and_where(Expr::col("item_id").is_in(batch.iter().map(String::as_str)))
                    .order_by("created", Order::Desc)
                    .order_by("id", Order::Asc),
                |row| {
                    Ok((
                        row.get::<String>(0)?,
                        row.get::<String>(1)?,
                        row.get::<String>(2)?,
                        row.get::<String>(3)?,
                    ))
                },
            )? {
                artifacts_by_item
                    .entry(iid)
                    .or_default()
                    .push(ProfileArtifactRef {
                        id: aid,
                        title,
                        kind,
                    });
            }
        }
    }

    let mut out = Vec::new();
    for (id, title, completed_at, item_id) in goals {
        if title.trim().is_empty() {
            continue;
        }
        let artifacts = item_id
            .as_deref()
            .and_then(|iid| artifacts_by_item.get(iid))
            .cloned()
            .unwrap_or_default();
        out.push(ProfileRecentResultItem {
            kind: ProfileResultKind::Goal,
            id,
            title,
            completed_at,
            artifacts,
        });
    }
    for (id, title, completed_at) in items {
        if title.trim().is_empty() {
            continue;
        }
        let artifacts = artifacts_by_item.get(&id).cloned().unwrap_or_default();
        out.push(ProfileRecentResultItem {
            kind: ProfileResultKind::Item,
            id,
            title,
            completed_at,
            artifacts,
        });
    }
    for (id, title, completed_at) in matters {
        if title.trim().is_empty() {
            continue;
        }
        let mut artifacts = Vec::new();
        let mut seen = HashSet::new();
        if let Some(iids) = matter_item_ids.get(&id) {
            for iid in iids {
                if let Some(list) = artifacts_by_item.get(iid) {
                    for art in list {
                        if seen.insert(art.id.clone()) {
                            artifacts.push(art.clone());
                        }
                    }
                }
            }
        }
        out.push(ProfileRecentResultItem {
            kind: ProfileResultKind::Matter,
            id,
            title,
            completed_at,
            artifacts,
        });
    }

    out.sort_by(|a, b| {
        b.completed_at
            .cmp(&a.completed_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out.truncate(limit);
    Ok(out)
}
