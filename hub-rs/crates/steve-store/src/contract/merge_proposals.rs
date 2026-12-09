use sea_query::{Expr, ExprTrait, Func, JoinType, OnConflict, Order, Query, SelectStatement};
use steve_types::MergeProposalReason;

use crate::{Read, Result, W, now};

pub struct MergeProposals<'a, C>(pub &'a mut C);

pub struct NewMergeProposal<'a> {
    pub id: &'a str,
    pub workspace: &'a str,
    pub from: &'a str,
    pub into: &'a str,
    pub account: &'a str,
    pub reason: &'a MergeProposalReason,
    pub confidence: f64,
}

#[derive(Debug)]
pub struct Proposal {
    pub id: String,
    pub ws: String,
    pub from: String,
    pub into: String,
    pub account: Option<String>,
    pub reason: MergeProposalReason,
    pub decision: Option<String>,
    pub status: String,
}

/// Lightweight structural header containing only the indexed/status columns; never decodes
/// `reason`, so decision resolution does not depend on the reason payload.
#[derive(Debug)]
pub struct ProposalMeta {
    pub id: String,
    pub ws: String,
    pub from: String,
    pub into: String,
    pub status: String,
}

fn proposals() -> SelectStatement {
    Query::select()
        .from("merge_proposals")
        .columns([
            "id",
            "workspace_id",
            "from_id",
            "into_id",
            "account_id",
            "reason",
            "decision_id",
            "status",
        ])
        .take()
}

fn proposal(row: &super::Row<'_>) -> Result<Proposal> {
    let raw_reason: String = row.get(5)?;
    let reason: MergeProposalReason = serde_json::from_str(&raw_reason)?;
    Ok(Proposal {
        id: row.get(0)?,
        ws: row.get(1)?,
        from: row.get(2)?,
        into: row.get(3)?,
        account: row.get(4)?,
        reason,
        decision: row.get(6)?,
        status: row.get(7)?,
    })
}

impl<C: Read> MergeProposals<'_, C> {
    pub fn get_meta(&mut self, id: &str) -> Result<Option<ProposalMeta>> {
        self.0.one(
            Query::select()
                .from("merge_proposals")
                .columns(["id", "workspace_id", "from_id", "into_id", "status"])
                .and_where(Expr::col("id").eq(id)),
            |row| {
                Ok(ProposalMeta {
                    id: row.get(0)?,
                    ws: row.get(1)?,
                    from: row.get(2)?,
                    into: row.get(3)?,
                    status: row.get(4)?,
                })
            },
        )
    }

    pub fn get_one(&mut self, id: &str) -> Result<Option<Proposal>> {
        self.0
            .one(proposals().and_where(Expr::col("id").eq(id)), proposal)
    }

    pub fn pending(&mut self, ws: &str) -> Result<Vec<Proposal>> {
        let order = self.0.db().dialect().insertion_order(None);
        self.0.all(
            proposals()
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("status").eq("open"))
                .order_by("created", Order::Desc)
                .order_by_expr(order, Order::Desc),
            proposal,
        )
    }

    pub fn involving(&mut self, ws: &str, id: &str) -> Result<Vec<Proposal>> {
        self.0.all(
            proposals()
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("status").eq("open"))
                .and_where(Expr::col("from_id").eq(id).or(Expr::col("into_id").eq(id))),
            proposal,
        )
    }

    pub fn rejected(&mut self, ws: &str, from: &str, into: &str) -> Result<bool> {
        Ok(self
            .0
            .one(
                Query::select()
                    .from("merge_proposals")
                    .column("id")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("from_id").eq(from))
                    .and_where(Expr::col("into_id").eq(into))
                    .and_where(Expr::col("status").eq("rejected"))
                    .limit(1),
                |_| Ok(()),
            )?
            .is_some())
    }
}

impl MergeProposals<'_, W<'_>> {
    pub fn insert(&mut self, p: &NewMergeProposal<'_>) -> Result<bool> {
        let reason = serde_json::to_string(p.reason)?;
        Ok(self.0.exec(
            Query::insert()
                .into_table("merge_proposals")
                .columns([
                    "id",
                    "workspace_id",
                    "from_id",
                    "into_id",
                    "account_id",
                    "reason",
                    "confidence",
                    "status",
                    "created",
                ])
                .values_panic([
                    p.id.into(),
                    p.workspace.into(),
                    p.from.into(),
                    p.into.into(),
                    p.account.into(),
                    reason.into(),
                    p.confidence.into(),
                    "open".into(),
                    now().into(),
                ])
                .on_conflict(OnConflict::new().do_nothing().to_owned()),
        )? != 0)
    }

    pub fn set_status(&mut self, id: &str, status: &str) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("merge_proposals")
                .value("status", status)
                .value("resolved", (status != "open").then(now))
                .and_where(Expr::col("id").eq(id)),
        )?;
        Ok(())
    }

    pub fn set_decision(&mut self, id: &str, decision: &str) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("merge_proposals")
                .value("decision_id", decision)
                .and_where(Expr::col("id").eq(id)),
        )?;
        Ok(())
    }
}

pub struct ContactMerges<'a, C>(pub &'a mut C);

#[derive(Debug, Clone, PartialEq)]
pub struct ContactMerge<T> {
    pub id: String,
    pub workspace_id: String,
    pub from_id: String,
    pub into_id: String,
    pub moved: T,
    pub actor: String,
    pub created: i64,
    pub split: Option<i64>,
}

pub fn merge_cols() -> [&'static str; 8] {
    [
        "id",
        "workspace_id",
        "from_id",
        "into_id",
        "moved",
        "actor",
        "created",
        "split",
    ]
}

fn merge_from_row_strict<T: serde::de::DeserializeOwned>(
    row: &crate::contract::Row<'_>,
) -> Result<ContactMerge<T>> {
    let moved: String = row.get(4)?;
    Ok(ContactMerge {
        id: row.get(0)?,
        workspace_id: row.get(1)?,
        from_id: row.get(2)?,
        into_id: row.get(3)?,
        moved: serde_json::from_str(&moved)?,
        actor: row.get(5)?,
        created: row.get(6)?,
        split: row.get(7)?,
    })
}

impl<C: Read> ContactMerges<'_, C> {
    /// Fetches a merge row by `id`, returning [`crate::StoreError::Json`] if `merges.moved` cannot
    /// be decoded as `T`.
    pub fn get_strict<T: serde::de::DeserializeOwned>(
        &mut self,
        id: &str,
    ) -> Result<Option<ContactMerge<T>>> {
        self.0.one(
            Query::select()
                .from("merges")
                .columns(merge_cols())
                .and_where(Expr::col("id").eq(id)),
            merge_from_row_strict,
        )
    }

    /// Alias of [`Self::get_strict`].
    pub fn get<T: serde::de::DeserializeOwned>(
        &mut self,
        id: &str,
    ) -> Result<Option<ContactMerge<T>>> {
        self.get_strict(id)
    }

    /// Returns the most recent unsplit merge row where `from_id` was merged inside `ws`, returning
    /// [`crate::StoreError::Json`] if `merges.moved` fails strict deserialization.
    pub fn latest_unsplit_for_from_strict<T: serde::de::DeserializeOwned>(
        &mut self,
        ws: &str,
        from_id: &str,
    ) -> Result<Option<ContactMerge<T>>> {
        let order = self.0.db().dialect().insertion_order(None);
        self.0.one(
            Query::select()
                .from("merges")
                .columns(merge_cols())
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("from_id").eq(from_id))
                .and_where(Expr::col("split").is_null())
                .order_by("created", Order::Desc)
                .order_by_expr(order, Order::Desc)
                .limit(1),
            merge_from_row_strict,
        )
    }

    pub fn has_later<T>(&mut self, merge: &ContactMerge<T>) -> Result<bool> {
        let order = self.0.db().dialect().insertion_order(None);
        let before = Query::select()
            .from("merges")
            .expr(order.clone())
            .and_where(Expr::col("id").eq(&merge.id))
            .take();
        let newer = Expr::col("created")
            .gt(merge.created)
            .or(Expr::col("created").eq(merge.created).and(order.gt(before)));
        Ok(self
            .0
            .one(
                Query::select()
                    .from("merges")
                    .column("id")
                    .and_where(Expr::col("workspace_id").eq(&merge.workspace_id))
                    .and_where(Expr::col("into_id").eq(&merge.into_id))
                    .and_where(Expr::col("split").is_null())
                    .and_where(Expr::col("id").ne(&merge.id))
                    .and_where(newer)
                    .limit(1),
                |_| Ok(()),
            )?
            .is_some())
    }

    pub fn of_contact(
        &mut self,
        ws: &str,
        id: &str,
    ) -> Result<Vec<(String, String, i64, Option<i64>)>> {
        let order = self.0.db().dialect().insertion_order(Some("m"));
        self.0.all(
            Query::select()
                .from_as("merges", "m")
                .column(("m", "id"))
                .expr(Func::coalesce([
                    Expr::col(("p", "name")),
                    Expr::Constant("".into()),
                ]))
                .columns([("m", "created"), ("m", "split")])
                .join_as(
                    JoinType::LeftJoin,
                    "parties",
                    "p",
                    Expr::col(("p", "id")).equals(("m", "from_id")),
                )
                .and_where(Expr::col(("m", "workspace_id")).eq(ws))
                .and_where(Expr::col(("m", "into_id")).eq(id))
                .order_by(("m", "created"), Order::Desc)
                .order_by_expr(order, Order::Desc),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
    }

    /// Whether `a` and `b` in `ws` share any previously split merge record (`split IS NOT NULL`),
    /// checked symmetrically in either merge direction.
    pub fn was_split(&mut self, ws: &str, a: &str, b: &str) -> Result<bool> {
        let pair = Expr::col("from_id")
            .eq(a)
            .and(Expr::col("into_id").eq(b))
            .or(Expr::col("from_id").eq(b).and(Expr::col("into_id").eq(a)));
        Ok(self
            .0
            .one(
                Query::select()
                    .from("merges")
                    .column("id")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("split").is_not_null())
                    .and_where(pair)
                    .limit(1),
                |_| Ok(()),
            )?
            .is_some())
    }
}

impl ContactMerges<'_, W<'_>> {
    pub fn insert<T: serde::Serialize>(&mut self, merge: &ContactMerge<T>) -> Result<()> {
        self.0.exec(
            Query::insert()
                .into_table("merges")
                .columns([
                    "id",
                    "workspace_id",
                    "from_id",
                    "into_id",
                    "moved",
                    "actor",
                    "created",
                ])
                .values_panic([
                    merge.id.as_str().into(),
                    merge.workspace_id.as_str().into(),
                    merge.from_id.as_str().into(),
                    merge.into_id.as_str().into(),
                    serde_json::to_string(&merge.moved)?.into(),
                    merge.actor.as_str().into(),
                    merge.created.into(),
                ]),
        )?;
        Ok(())
    }

    pub fn split(&mut self, id: &str) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("merges")
                .value("split", now())
                .and_where(Expr::col("id").eq(id)),
        )?;
        Ok(())
    }

    pub fn update_moved<T: serde::Serialize>(&mut self, id: &str, moved: &T) -> Result<()> {
        self.0.exec(
            Query::update()
                .table("merges")
                .value("moved", serde_json::to_string(moved)?)
                .and_where(Expr::col("id").eq(id)),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ContactMerge, ContactMerges, MergeProposals, NewMergeProposal};
    use crate::{NewParty, NoPublisher, Store, StoreError, WS};
    use sea_query::Query;
    use steve_types::MergeProposalReason;

    #[test]
    fn insert_is_idempotent_while_open_and_allows_repropose_after_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();

        let (from_id, into_id) = store
            .write(|w| {
                let from = w
                    .contacts()
                    .insert(WS, &NewParty::new("contact", "Claimable", "actor"))?;
                let into = w
                    .contacts()
                    .insert(WS, &NewParty::new("contact", "Me", "actor"))?;
                Ok::<_, crate::StoreError>((from.id, into.id))
            })
            .unwrap();

        let r1 = MergeProposalReason::MeEmail {
            email: "a@example.test".into(),
            me_name: "Me".into(),
        };
        let first = store
            .write(|w| {
                MergeProposals(w).insert(&NewMergeProposal {
                    id: "mp_1",
                    workspace: WS,
                    from: &from_id,
                    into: &into_id,
                    account: "acc_1",
                    reason: &r1,
                    confidence: 0.9,
                })
            })
            .unwrap();
        assert!(first, "first open proposal must insert");

        // Second insert for the same open (workspace_id, from_id, into_id) under a distinct id
        // hits the `merge_open` partial unique index and returns `Ok(false)` via ON CONFLICT DO NOTHING.
        let r2 = MergeProposalReason::ExternalHandleMatch { name: "Me".into() };
        let dup = store
            .write(|w| {
                MergeProposals(w).insert(&NewMergeProposal {
                    id: "mp_2",
                    workspace: WS,
                    from: &from_id,
                    into: &into_id,
                    account: "acc_1",
                    reason: &r2,
                    confidence: 0.95,
                })
            })
            .unwrap();
        assert!(
            !dup,
            "duplicate open proposal must be ignored without error"
        );

        let open_rows = store
            .read(|r| MergeProposals(r).involving(WS, &from_id))
            .unwrap();
        assert_eq!(open_rows.len(), 1);
        assert_eq!(open_rows[0].id, "mp_1");
        assert_eq!(open_rows[0].reason, r1);

        // Resolving/rejecting the open proposal frees the partial unique index (`WHERE status = 'open'`).
        store
            .write(|w| MergeProposals(w).set_status("mp_1", "rejected"))
            .unwrap();
        assert_eq!(
            store
                .read(|r| MergeProposals(r).involving(WS, &from_id))
                .unwrap()
                .len(),
            0
        );

        let r3 = MergeProposalReason::VerifiedSelfHandle {
            handle: "self@example.test".into(),
        };
        let reproposed = store
            .write(|w| {
                MergeProposals(w).insert(&NewMergeProposal {
                    id: "mp_3",
                    workspace: WS,
                    from: &from_id,
                    into: &into_id,
                    account: "acc_1",
                    reason: &r3,
                    confidence: 0.9,
                })
            })
            .unwrap();
        assert!(reproposed, "new proposal must insert after prior resolved");
        let open_after = store
            .read(|r| MergeProposals(r).involving(WS, &from_id))
            .unwrap();
        assert_eq!(open_after.len(), 1);
        assert_eq!(open_after[0].id, "mp_3");
        assert_eq!(open_after[0].reason, r3);
    }

    #[test]
    fn corrupt_reason_returns_typed_error_while_meta_and_rejected_ignore_reason() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();

        let (from_id, into_id) = store
            .write(|w| {
                let from = w
                    .contacts()
                    .insert(WS, &NewParty::new("contact", "Legacy", "actor"))?;
                let into = w
                    .contacts()
                    .insert(WS, &NewParty::new("contact", "Owner", "actor"))?;
                Ok::<_, StoreError>((from.id, into.id))
            })
            .unwrap();

        store
            .write(|w| {
                w.exec(
                    Query::insert()
                        .into_table("merge_proposals")
                        .columns([
                            "id",
                            "workspace_id",
                            "from_id",
                            "into_id",
                            "account_id",
                            "reason",
                            "confidence",
                            "status",
                            "created",
                        ])
                        .values_panic([
                            "mp_legacy_rejected".into(),
                            WS.into(),
                            from_id.clone().into(),
                            into_id.clone().into(),
                            "acc_legacy".into(),
                            "legacy plain-text reason".into(),
                            0.6_f64.into(),
                            "rejected".into(),
                            100_i64.into(),
                        ]),
                )?;
                w.exec(
                    Query::insert()
                        .into_table("merge_proposals")
                        .columns([
                            "id",
                            "workspace_id",
                            "from_id",
                            "into_id",
                            "account_id",
                            "reason",
                            "confidence",
                            "status",
                            "created",
                        ])
                        .values_panic([
                            "mp_corrupt_open".into(),
                            WS.into(),
                            from_id.clone().into(),
                            into_id.clone().into(),
                            "acc_corrupt".into(),
                            "{not json".into(),
                            0.6_f64.into(),
                            "open".into(),
                            200_i64.into(),
                        ]),
                )?;
                Ok::<_, StoreError>(())
            })
            .unwrap();

        let pending_err = store.read(|r| MergeProposals(r).pending(WS));
        assert!(
            matches!(pending_err, Err(StoreError::Json(_))),
            "decoding corrupt open reason must return StoreError::Json, got: {pending_err:?}"
        );
        let meta = store
            .read(|r| MergeProposals(r).get_meta("mp_legacy_rejected"))
            .unwrap()
            .expect("get_meta must ignore reason");
        assert_eq!(meta.status, "rejected");
        assert!(
            store
                .read(|r| MergeProposals(r).rejected(WS, &from_id, &into_id))
                .unwrap(),
            "rejected check must ignore legacy reason text"
        );
    }

    #[test]
    fn was_split_tracks_split_merges_symmetrically_and_scoped_by_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();

        let (from_id, into_id, third_id) = store
            .write(|w| {
                crate::Workspaces(w).insert("other_ws", "Other", 1)?;
                let from = w
                    .contacts()
                    .insert(WS, &NewParty::new("contact", "Split Contact", "actor"))?;
                let into = w
                    .contacts()
                    .insert(WS, &NewParty::new("contact", "Owner", "actor"))?;
                let third = w
                    .contacts()
                    .insert(WS, &NewParty::new("contact", "Third", "actor"))?;
                Ok::<_, crate::StoreError>((from.id, into.id, third.id))
            })
            .unwrap();

        assert!(
            !store
                .read(|r| ContactMerges(r).was_split(WS, &from_id, &into_id))
                .unwrap()
        );

        store
            .write(|w| {
                ContactMerges(w).insert(&ContactMerge {
                    id: "mg_split_1".into(),
                    workspace_id: WS.into(),
                    from_id: from_id.clone(),
                    into_id: into_id.clone(),
                    moved: serde_json::json!({}),
                    actor: "actor".into(),
                    created: 1,
                    split: None,
                })
            })
            .unwrap();

        assert!(
            !store
                .read(|r| ContactMerges(r).was_split(WS, &from_id, &into_id))
                .unwrap(),
            "active unsplit merge must not count as split"
        );

        store
            .write(|w| ContactMerges(w).split("mg_split_1"))
            .unwrap();

        store
            .read(|r| {
                assert!(ContactMerges(r).was_split(WS, &from_id, &into_id)?);
                assert!(ContactMerges(r).was_split(WS, &into_id, &from_id)?);
                assert!(!ContactMerges(r).was_split("other_ws", &from_id, &into_id)?);
                assert!(!ContactMerges(r).was_split(WS, &from_id, &third_id)?);
                Ok::<_, crate::StoreError>(())
            })
            .unwrap();
    }

    #[test]
    fn strict_merge_reads_reject_malformed_moved_json() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::open(dir.path().join("merge_strict.sqlite3"), crate::NoPublisher)
            .unwrap();
        store.ensure_workspace().unwrap();
        store
            .write(|w| {
                let conn = crate::contract::Q::connection(w);
                conn.execute(
                    "INSERT INTO merges(id, workspace_id, from_id, into_id, moved, actor, created, split)
                     VALUES ('mg_bad', ?1, 'pt_a', 'pt_b', '{not-json', 'actor', 1, NULL)",
                    [WS],
                )?;
                Ok::<_, crate::StoreError>(())
            })
            .unwrap();
        let by_id = store.read(|r| ContactMerges(r).get_strict::<serde_json::Value>("mg_bad"));
        assert!(matches!(by_id, Err(crate::StoreError::Json(_))));
        let latest = store.read(|r| {
            ContactMerges(r).latest_unsplit_for_from_strict::<serde_json::Value>(WS, "pt_a")
        });
        assert!(matches!(latest, Err(crate::StoreError::Json(_))));
    }
}
