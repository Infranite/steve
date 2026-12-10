use std::collections::{BTreeSet, HashMap, HashSet};

use sea_query::{Expr, ExprTrait, Iden, Order, Query};

use super::party_rows::{CANONICAL_PARTY_MAX_HOPS, Party, parties, party};
use crate::{R, Read, Result, W};

#[derive(Iden, Clone, Copy)]
enum Parties {
    Table,
    Id,
    Name,
    WorkspaceId,
}

pub struct Contacts<'a, C>(pub(crate) &'a mut C);

impl R<'_> {
    pub fn contacts(&mut self) -> Contacts<'_, Self> {
        Contacts(self)
    }
}

impl W<'_> {
    pub fn contacts(&mut self) -> Contacts<'_, Self> {
        Contacts(self)
    }
}

impl<C: Read> Contacts<'_, C> {
    pub fn account_owners<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashMap<String, (String, Option<String>)>> {
        use sea_query::JoinType;
        let ids: Vec<_> = ids.into_iter().collect();
        let mut owners = HashMap::new();
        for batch in ids.chunks(500) {
            owners.extend(
                self.0.all(
                    Query::select()
                        .columns([
                            ("a", "id"),
                            ("a", "handle"),
                            ("a", "handle_display"),
                            ("p", "user_id"),
                        ])
                        .from_as("accounts", "a")
                        .join_as(
                            JoinType::LeftJoin,
                            "parties",
                            "p",
                            Expr::col(("p", "id")).equals(("a", "party_id")),
                        )
                        .and_where(Expr::col(("a", "id")).is_in(batch.iter().copied())),
                    |r| {
                        let handle: String = r.get(1)?;
                        let display = r
                            .get::<Option<String>>(2)?
                            .filter(|v| !v.is_empty())
                            .unwrap_or(handle);
                        Ok((r.get::<String>(0)?, (display, r.get::<Option<String>>(3)?)))
                    },
                )?,
            );
        }
        Ok(owners)
    }

    pub fn name_and_relationships(
        &mut self,
        ws: &str,
        id: &str,
    ) -> Result<Option<(String, Vec<String>)>> {
        self.0.one(
            Query::select()
                .columns(["name", "rels"])
                .from("parties")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(id)),
            |row| Ok((row.get(0)?, row.get::<super::Json<_>>(1)?.0)),
        )
    }

    pub fn contains(&mut self, ws: &str, id: &str) -> Result<bool> {
        Ok(self
            .0
            .one(
                Query::select()
                    .column(Parties::Id)
                    .from(Parties::Table)
                    .and_where(Expr::col(Parties::WorkspaceId).eq(ws))
                    .and_where(Expr::col(Parties::Id).eq(id)),
                |_| Ok(()),
            )?
            .is_some())
    }

    /// Names for already resolved party ids. Parties are global identifiers.
    pub fn party_names<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashMap<String, String>> {
        let ids = ids
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut names = HashMap::new();
        for ids in ids.chunks(500) {
            names.extend(
                self.0.all(
                    Query::select()
                        .columns([Parties::Id, Parties::Name])
                        .from(Parties::Table)
                        .and_where(Expr::col(Parties::Id).is_in(ids.iter().copied())),
                    |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
                )?,
            );
        }
        Ok(names)
    }
}

/// Structural evidence proving an active `contact` row with `user_id IS NOT NULL` was created
/// explicitly as `"me"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MePartyProof {
    RelsMe,
    PartyCreateAudit,
}

impl MePartyProof {
    pub fn code(self) -> &'static str {
        match self {
            Self::RelsMe => "rels_me",
            Self::PartyCreateAudit => "party_create_audit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountIdentity {
    pub party: String,
    pub name: String,
    pub bot: bool,
}

impl<C: Read> Contacts<'_, C> {
    pub fn new(handle: &mut C) -> Contacts<'_, C> {
        Contacts(handle)
    }

    /// Returns the active party linked to `(ws, user)` with deterministic oldest-first ordering.
    pub fn user_party(&mut self, ws: &str, user: &str) -> Result<Option<String>> {
        self.0.one(
            Query::select()
                .column("id")
                .from("parties")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("user_id").eq(user))
                .and_where(Expr::col("status").eq("active"))
                .order_by("created", Order::Asc)
                .order_by("id", Order::Asc)
                .limit(1),
            |row| row.get(0),
        )
    }

    /// Resolves `id` along active `merged_into` links inside `ws` within [`CANONICAL_PARTY_MAX_HOPS`],
    /// validating `workspace_id == ws` and cycle freedom at every hop.
    pub fn canonical_party_id(&mut self, ws: &str, id: &str) -> Result<String> {
        let Some(mut cur) = self.party(id)? else {
            return Ok(id.to_owned());
        };
        if cur.workspace_id != ws {
            return Ok(id.to_owned());
        }
        let mut seen = HashSet::new();
        seen.insert(cur.id.clone());
        for _ in 0..CANONICAL_PARTY_MAX_HOPS {
            if cur.status != "merged" {
                break;
            }
            let Some(next_id) = cur.merged_into.as_deref() else {
                break;
            };
            if !seen.insert(next_id.to_owned()) {
                break;
            }
            let Some(next) = self.party(next_id)? else {
                break;
            };
            if next.workspace_id != ws {
                break;
            }
            cur = next;
        }
        Ok(cur.id)
    }

    /// Lists all active `contact` rows in `ws` with `user_id IS NOT NULL`, ordered deterministically.
    pub fn active_user_parties(&mut self, ws: &str) -> Result<Vec<Party>> {
        self.0.all(
            parties()
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("type").eq("contact"))
                .and_where(Expr::col("user_id").is_not_null())
                .and_where(Expr::col("status").eq("active"))
                .order_by("created", Order::Asc)
                .order_by("id", Order::Asc),
            party,
        )
    }

    pub fn account_identities<'a>(
        &mut self,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashMap<String, AccountIdentity>> {
        type Account = (String, String, String, String, String);
        let ids: Vec<_> = ids
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut rows: Vec<Account> = Vec::new();
        for batch in ids.chunks(500) {
            rows.extend(
                self.0.all(
                    Query::select()
                        .columns(["id", "party_id", "display_name", "handle_display", "kind"])
                        .from("accounts")
                        .and_where(Expr::col("id").is_in(batch.iter().copied())),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?,
            );
        }
        let parties = self.party_names(
            rows.iter()
                .filter(|row| row.2.is_empty())
                .map(|row| row.1.as_str()),
        )?;
        Ok(rows
            .into_iter()
            .map(|(id, party, display, handle, kind)| {
                let name = if display.is_empty() {
                    parties
                        .get(&party)
                        .filter(|name| !name.is_empty())
                        .cloned()
                        .unwrap_or(handle)
                } else {
                    display
                };
                (
                    id,
                    AccountIdentity {
                        party,
                        name,
                        bot: matches!(kind.as_str(), "app_bot" | "bot"),
                    },
                )
            })
            .collect())
    }
}

pub struct PartyName {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub user_id: Option<String>,
}

impl<C: Read> Contacts<'_, C> {
    pub fn names(
        &mut self,
        viewer: &crate::base::Viewer,
        kinds: &[&str],
    ) -> Result<Vec<PartyName>> {
        let mut q = Query::select();
        q.columns(["id", "type", "name", "aliases", "user_id"])
            .from("parties")
            .and_where(Expr::col("workspace_id").eq(viewer.ws.as_str()))
            .and_where(Expr::col("status").eq("active"))
            .and_where(Expr::col("type").is_in(kinds.iter().copied()))
            .order_by("important", sea_query::Order::Desc)
            .order_by("updated", sea_query::Order::Desc)
            .order_by("id", sea_query::Order::Asc);
        if viewer.is_service() {
            q.and_where(Expr::col("visibility").eq("workspace"));
        }
        self.0.all(&q, |row| {
            Ok(PartyName {
                id: row.get(0)?,
                kind: row.get(1)?,
                name: row.get(2)?,
                aliases: row.get::<crate::contract::Json<_>>(3)?.0,
                user_id: row.get(4)?,
            })
        })
    }
}

impl<C: Read> Contacts<'_, C> {
    pub fn internal_address(&mut self, ws: &str, user: &str) -> Result<Option<String>> {
        let Some((id, name)) = self.0.one(
            Query::select()
                .columns(["id", "name"])
                .from("parties")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("user_id").eq(user))
                .limit(1),
            |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
        )?
        else {
            return Ok(None);
        };
        let values = self.0.all(
            Query::select()
                .column("value")
                .from("attr_values")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("party_id").eq(id))
                .and_where(Expr::col("key").eq("call"))
                .and_where(Expr::col("status").eq("confirmed"))
                .and_where(Expr::col("level").ne("never"))
                .order_by("updated", sea_query::Order::Desc)
                .order_by("created", sea_query::Order::Desc)
                .order_by("rowid", sea_query::Order::Desc),
            |row| row.get::<String>(0),
        )?;
        Ok(Some(
            values
                .into_iter()
                .find(|value| !value.trim().is_empty())
                .unwrap_or(name),
        ))
    }
}

impl<C: Read> Contacts<'_, C> {
    pub fn visible_parties<'a>(
        &mut self,
        viewer: &crate::base::Viewer,
        ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<std::collections::HashSet<String>> {
        let ids: Vec<_> = ids.into_iter().collect();
        let mut visible = std::collections::HashSet::new();
        for batch in ids.chunks(500) {
            let mut q = Query::select();
            q.from("parties")
                .column("id")
                .and_where(Expr::col("workspace_id").eq(viewer.ws.as_str()))
                .and_where(Expr::col("status").ne("deleted"))
                .and_where(Expr::col("id").is_in(batch.iter().copied()));
            if viewer.is_service() {
                q.and_where(Expr::col("visibility").eq("workspace"));
            }
            visible.extend(self.0.all(&q, |row| row.get::<String>(0))?);
        }
        Ok(visible)
    }

    /// Whether `party_id` in `ws` has a `party.create` audit entry carrying `detail.me == true`.
    pub fn has_me_create_audit(&mut self, ws: &str, party_id: &str) -> Result<bool> {
        let details: Vec<String> = self.0.all(
            Query::select()
                .column("detail")
                .from("audit")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("action").eq("party.create"))
                .and_where(Expr::col("target").eq(party_id)),
            |row| row.get(0),
        )?;
        Ok(details.iter().any(|raw| {
            serde_json::from_str::<serde_json::Value>(raw)
                .ok()
                .and_then(|v| v.get("me").and_then(serde_json::Value::as_bool))
                == Some(true)
        }))
    }

    /// Single source of truth returning the structural proof that `party` is a verified `"me"`
    /// contact in `ws`: requires workspace ownership, `kind == "contact"`, `status == "active"`,
    /// non-null `user_id`, and either `rels` containing `"me"` or a `party.create` audit with
    /// `detail.me == true`.
    pub fn verified_me_party_proof(
        &mut self,
        ws: &str,
        party: &crate::Party,
    ) -> Result<Option<MePartyProof>> {
        if party.workspace_id != ws
            || party.kind != "contact"
            || party.status != "active"
            || party.user_id.is_none()
        {
            return Ok(None);
        }
        if party.rels.iter().any(|r| r == "me") {
            return Ok(Some(MePartyProof::RelsMe));
        }
        if self.has_me_create_audit(ws, &party.id)? {
            return Ok(Some(MePartyProof::PartyCreateAudit));
        }
        Ok(None)
    }

    /// Single source of truth for whether `party` is a structurally verified `"me"` contact in
    /// `ws`. Delegates to [`Self::verified_me_party_proof`].
    pub fn is_verified_me_party(&mut self, ws: &str, party: &crate::Party) -> Result<bool> {
        Ok(self.verified_me_party_proof(ws, party)?.is_some())
    }

    /// Whether the `"me"` relation on `party` is locked and must be preserved across edits: true
    /// only when `party` already carries `"me"` in `rels` AND satisfies [`Self::is_verified_me_party`].
    pub fn me_rel_locked(&mut self, ws: &str, party: &crate::Party) -> Result<bool> {
        Ok(party.rels.iter().any(|r| r == "me") && self.is_verified_me_party(ws, party)?)
    }
}

#[cfg(test)]
mod tests {
    use sea_query::Query;
    use serde_json::json;

    use crate::{NewParty, NoPublisher, Store, UserRows, WS};

    fn test_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .write(|w| {
                for id in [
                    "usr_owner",
                    "usr_owner_2",
                    "usr_legacy",
                    "usr_org",
                    "usr_bad",
                ] {
                    UserRows(w).insert(id, WS, id, id, "member", 1)?;
                }
                Ok::<_, crate::StoreError>(())
            })
            .unwrap();
        (dir, store)
    }

    #[test]
    fn verified_me_party_requires_contact_active_ws_user_id_and_me_rel_or_create_audit() {
        let (_dir, store) = test_store();

        let mut proven_rel = NewParty::new("contact", "Owner Rel", "usr_owner");
        proven_rel.user_id = Some("usr_owner".into());
        proven_rel.rels = vec!["me".into()];
        let p_rel = store
            .write(|w| w.contacts().insert(WS, &proven_rel))
            .unwrap();

        let mut proven_audit = NewParty::new("contact", "Owner Audit", "usr_owner_2");
        proven_audit.user_id = Some("usr_owner_2".into());
        let p_audit = store
            .write(|w| {
                let p = w.contacts().insert(WS, &proven_audit)?;
                w.audit(
                    WS,
                    "usr_owner_2",
                    "party.create",
                    &p.id,
                    &json!({ "type": "contact", "me": true }),
                )?;
                Ok::<_, crate::StoreError>(p)
            })
            .unwrap();

        // Legacy 129.sql name-matched user_id backfill shape: neither `"me"` rel nor `party.create {me:true}` audit.
        let mut legacy = NewParty::new("contact", "Owner Legacy", "usr_legacy");
        legacy.user_id = Some("usr_legacy".into());
        let p_legacy = store.write(|w| w.contacts().insert(WS, &legacy)).unwrap();

        // Org row carrying user_id + rels:["me"] must be rejected by kind == "contact".
        let mut org = NewParty::new("org", "Owner Org", "usr_org");
        org.user_id = Some("usr_org".into());
        org.rels = vec!["me".into()];
        let p_org = store
            .write(|w| {
                let p = w.contacts().insert(WS, &org)?;
                w.audit(
                    WS,
                    "usr_org",
                    "party.create",
                    &p.id,
                    &json!({ "type": "org", "me": true }),
                )?;
                Ok::<_, crate::StoreError>(p)
            })
            .unwrap();

        // Audit edge cases (`me: false`, string `"true"`, wrong action, malformed JSON, wrong ws).
        let mut bad_audit = NewParty::new("contact", "Bad Audit", "usr_bad");
        bad_audit.user_id = Some("usr_bad".into());
        let p_bad_audit = store
            .write(|w| {
                crate::Workspaces(w).insert("other_ws", "Other", 1)?;
                let p = w.contacts().insert(WS, &bad_audit)?;
                w.audit(
                    WS,
                    "usr_bad",
                    "party.create",
                    &p.id,
                    &json!({ "me": false }),
                )?;
                w.audit(
                    WS,
                    "usr_bad",
                    "party.create",
                    &p.id,
                    &json!({ "me": "true" }),
                )?;
                w.audit(
                    WS,
                    "usr_bad",
                    "party.create",
                    &p.id,
                    &json!({ "type": "contact" }),
                )?;
                w.audit(WS, "usr_bad", "party.update", &p.id, &json!({ "me": true }))?;
                w.audit(
                    WS,
                    "usr_bad",
                    "party.create",
                    "ct_other_target",
                    &json!({ "me": true }),
                )?;
                w.audit(
                    "other_ws",
                    "usr_bad",
                    "party.create",
                    &p.id,
                    &json!({ "me": true }),
                )?;
                w.exec(
                    Query::insert()
                        .into_table("audit")
                        .columns(["workspace_id", "ts", "actor", "action", "target", "detail"])
                        .values_panic([
                            WS.into(),
                            1_i64.into(),
                            "usr_bad".into(),
                            "party.create".into(),
                            p.id.as_str().into(),
                            "{not-json".into(),
                        ]),
                )?;
                Ok::<_, crate::StoreError>(p)
            })
            .unwrap();

        store
            .read(|r| {
                assert!(r.contacts().is_verified_me_party(WS, &p_rel)?);
                assert!(r.contacts().has_me_create_audit(WS, &p_audit.id)?);
                assert!(r.contacts().is_verified_me_party(WS, &p_audit)?);

                assert!(!r.contacts().has_me_create_audit(WS, &p_legacy.id)?);
                assert!(!r.contacts().is_verified_me_party(WS, &p_legacy)?);

                assert!(!r.contacts().is_verified_me_party(WS, &p_org)?);
                assert!(!r.contacts().has_me_create_audit(WS, &p_bad_audit.id)?);
                assert!(!r.contacts().is_verified_me_party(WS, &p_bad_audit)?);

                // Wrong workspace, non-active status, and missing user_id must all fail closed.
                assert!(!r.contacts().is_verified_me_party("other_ws", &p_rel)?);

                let mut inactive = p_rel.clone();
                inactive.status = "merged".into();
                assert!(!r.contacts().is_verified_me_party(WS, &inactive)?);

                let mut no_user = p_audit.clone();
                no_user.user_id = None;
                no_user.rels = vec!["me".into()];
                assert!(!r.contacts().is_verified_me_party(WS, &no_user)?);
                Ok::<_, crate::StoreError>(())
            })
            .unwrap();
    }

    #[test]
    fn me_rel_locked_matches_rels_me_and_verified_proof() {
        let (_dir, store) = test_store();

        let mut proven_rel = NewParty::new("contact", "Owner Rel", "usr_owner");
        proven_rel.user_id = Some("usr_owner".into());
        proven_rel.rels = vec!["me".into()];
        let p_rel = store
            .write(|w| w.contacts().insert(WS, &proven_rel))
            .unwrap();

        let mut proven_audit_only = NewParty::new("contact", "Owner Audit Only", "usr_owner_2");
        proven_audit_only.user_id = Some("usr_owner_2".into());
        let p_audit_only = store
            .write(|w| {
                let p = w.contacts().insert(WS, &proven_audit_only)?;
                w.audit(
                    WS,
                    "usr_owner_2",
                    "party.create",
                    &p.id,
                    &json!({ "type": "contact", "me": true }),
                )?;
                Ok::<_, crate::StoreError>(p)
            })
            .unwrap();

        let mut legacy = NewParty::new("contact", "Owner Legacy", "usr_legacy");
        legacy.user_id = Some("usr_legacy".into());
        let p_legacy = store.write(|w| w.contacts().insert(WS, &legacy)).unwrap();

        store
            .read(|r| {
                assert!(r.contacts().me_rel_locked(WS, &p_rel)?);
                assert!(!r.contacts().me_rel_locked(WS, &p_audit_only)?);
                assert!(!r.contacts().me_rel_locked(WS, &p_legacy)?);
                Ok::<_, crate::StoreError>(())
            })
            .unwrap();
    }
}
