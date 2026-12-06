//! Claiming your own identity into “我”: a connection that proves who signed in (an OAuth user
//! token or verified self `channel.v2` session with [`super::connections::ConnectionProvider::claims_self`])
//! reconciles each verified structured key (`primary`, `extra_handles`, `aliases`) against existing
//! contacts on initial connect, re-authorization, and live reconnect:
//!
//! 1. unclaimed structured keys attach to your account / “我”;
//! 2. [`claimable`] contacts (never confirmed by hand) merge into “我” (normal, splittable merge);
//! 3. manually confirmed/edited active non-bot/non-`me` contacts (`!claimable`) open a
//!    `party_merge` proposal via [`identify::propose_merge_into_me`] instead of silently failing or
//!    silently merging.
//!
//! Every target “我” row must satisfy [`is_proven_me_party`] (`rels` contains `"me"`, guarding
//! against legacy display-name `user_id` backfills from `129.sql:5-59`).

use std::sync::Arc;

use steve_store::base::Viewer;
use steve_store::{Accounts, Systems, W};

use super::connections::AccountInfo;
use super::identify::{self, Attach};
use super::repo::System;
use super::service as asvc;
use crate::ApiResult;
use crate::contacts::PartyHooks;
use crate::contacts::merge::merge_tx_confirmed;
use crate::contacts::profile;
use crate::contacts::repo::Party;

/// Whether `p` has structural owner identity proof (`rels` contains `"me"`), as written by every
/// legitimate owner creation path (`ensure_member_party`, `ensure_base`, and `129.sql:61-93`) and
/// absent on legacy name-matched rows backfilled by `129.sql:5-59`.
pub fn is_proven_me_party(p: &Party) -> bool {
    p.kind == "contact"
        && p.status == "active"
        && p.user_id.is_some()
        && p.rels.iter().any(|r| r == "me")
}

/// May an account on `p` be claimed for “我” without asking: an active contact nobody confirmed by
/// hand — `unconfirmed` (made by `identify`), or made `real` only by a run on the provider's name
/// (`source` chat / sync, no kind or name a person set): the names run promotes the contact a bot
/// made for you some 20 s after your first message, long before you authorize.
pub fn claimable(tx: &mut W<'_>, ws: &str, p: &Party) -> ApiResult<bool> {
    if p.kind != "contact" || p.status != "active" || p.is_me() {
        return Ok(false);
    }
    Ok(match p.contact_kind.as_deref() {
        Some("unconfirmed") => true,
        Some("real") if matches!(p.source.as_str(), "chat" | "sync") => {
            !profile::kind_edited(tx, ws, &p.id)? && !profile::name_edited(tx, ws, &p.id)?
        }
        _ => false,
    })
}

/// Target account metadata used to attach newly discovered unclaimed structured keys during
/// reconnect self-reclaim.
pub struct ReclaimAttach<'a> {
    pub account_id: &'a str,
    pub connection_id: Option<&'a str>,
    pub kind: &'a str,
    pub display_name: &'a str,
}

/// Summary of a structured-key [`reclaim_self_keys`] pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReclaimReport {
    pub merged: Vec<String>,
    pub proposed: Vec<String>,
    pub attached: usize,
    pub skipped_unproven_me: bool,
}

#[derive(Clone, Copy)]
enum KeySlot {
    Primary,
    Extra,
    Alias,
}

fn record_outcome(outcome: &'static str) {
    metrics::counter!("steve_accounts_reclaim_self_total", "outcome" => outcome).increment(1);
}

/// Attaches a raw handle onto an existing account in `system` (writing `account_handles`).
pub(crate) fn attach_account_handle(
    tx: &mut W<'_>,
    ws: &str,
    system: &System,
    account_id: &str,
    connection_id: Option<&str>,
    raw_handle: &str,
) -> ApiResult<bool> {
    let Some(h) = asvc::normalize(system, raw_handle) else {
        return Ok(false);
    };
    Ok(Accounts(tx).add_handle(ws, &system.family, &h.handle, account_id, connection_id)?)
}

/// Attaches an alias handle onto `party_id` in `sys_id` when nobody else holds it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn attach_alias_handle(
    tx: &mut W<'_>,
    ws: &str,
    actor: &str,
    party_id: &str,
    sys_id: &str,
    raw_handle: &str,
    kind: &str,
    display_name: &str,
) -> ApiResult<bool> {
    Ok(identify::attach_handle(
        tx,
        ws,
        actor,
        party_id,
        sys_id,
        raw_handle,
        &[],
        &Attach {
            kind,
            display_name,
            source: "connect",
            source_label: asvc::default_label("connect"),
        },
    )?
    .is_some())
}

/// Reconciles every structured key asserted by `info` (`handle`, `extra_handles`, and `aliases`)
/// for `me` (“我” of `actor`):
///
/// - unclaimed keys attach onto `attach` / `me` when `attach` is `Some`;
/// - [`claimable`] contacts holding a key merge into `me` via `merge_tx_confirmed`;
/// - active non-bot/non-`me` contacts that are `!claimable` (confirmed/edited by hand) open a
///   `party_merge` proposal via [`identify::propose_merge_into_me`].
#[allow(clippy::too_many_arguments)]
pub fn reclaim_self_keys(
    tx: &mut W<'_>,
    hooks: &[Arc<dyn PartyHooks>],
    viewer: &Viewer,
    actor: &str,
    me: &Party,
    primary_system_id: &str,
    info: &AccountInfo,
    attach: Option<&ReclaimAttach<'_>>,
) -> ApiResult<ReclaimReport> {
    if !is_proven_me_party(me) {
        tracing::warn!(
            party = %me.id,
            actor = %actor,
            source = %me.source,
            "accounts: refusing self reclaim into unproven me party without rels:[\"me\"]"
        );
        record_outcome("unproven_me");
        return Ok(ReclaimReport {
            skipped_unproven_me: true,
            ..Default::default()
        });
    }

    let ws = viewer.ws.as_str();
    let mut keys: Vec<(KeySlot, &str, &str)> =
        Vec::with_capacity(1 + info.extra_handles.len() + info.aliases.len());
    keys.push((KeySlot::Primary, primary_system_id, info.handle.as_str()));
    for extra in &info.extra_handles {
        keys.push((KeySlot::Extra, primary_system_id, extra.as_str()));
    }
    for (sys, handle) in &info.aliases {
        keys.push((KeySlot::Alias, sys.as_str(), handle.as_str()));
    }

    let mut report = ReclaimReport::default();
    for (slot, sys_id, raw_handle) in keys {
        let Some(key_sys) = Systems(tx).get(ws, sys_id)? else {
            continue;
        };
        let Some(h) = asvc::normalize(&key_sys, raw_handle) else {
            continue;
        };
        let Some(acc_id) = Accounts(tx).by_handle(ws, &key_sys.family, &h.handle)? else {
            if let Some(att) = attach {
                let inserted = match slot {
                    KeySlot::Primary => {
                        attach_account_handle(tx, ws, &key_sys, att.account_id, None, raw_handle)?
                    }
                    KeySlot::Extra => attach_account_handle(
                        tx,
                        ws,
                        &key_sys,
                        att.account_id,
                        att.connection_id,
                        raw_handle,
                    )?,
                    KeySlot::Alias => attach_alias_handle(
                        tx,
                        ws,
                        actor,
                        &me.id,
                        sys_id,
                        raw_handle,
                        att.kind,
                        att.display_name,
                    )?,
                };
                if inserted {
                    report.attached += 1;
                    record_outcome("attached");
                }
            } else {
                record_outcome("unclaimed_deferred");
            }
            continue;
        };

        let Some(acc) = Accounts(tx).get(&acc_id)? else {
            continue;
        };
        let Some(holder) = tx.contacts().current_party(&acc.party_id)? else {
            continue;
        };
        if holder.id == me.id {
            record_outcome("already_me");
            continue;
        }
        if holder.is_me() {
            if !is_proven_me_party(&holder) {
                tracing::warn!(
                    holder = %holder.id,
                    source = %holder.source,
                    "accounts: colliding party has user_id without rels:[\"me\"]"
                );
            }
            record_outcome("skipped_other_me");
            continue;
        }
        if holder.contact_kind.as_deref() == Some("bot") {
            record_outcome("skipped_bot");
            continue;
        }
        if holder.kind != "contact" || holder.status != "active" {
            record_outcome("skipped_non_contact");
            continue;
        }
        if !viewer.sees(&holder.visibility, &holder.created_by) {
            record_outcome("skipped_hidden");
            continue;
        }

        if claimable(tx, ws, &holder)? {
            let outcome =
                tx.scope(|tx| merge_tx_confirmed(tx, hooks, viewer, actor, &holder.id, &me.id));
            match outcome {
                Ok(merge_id) => {
                    tracing::info!(
                        merge = %merge_id,
                        holder = %holder.id,
                        "accounts: your unconfirmed contact merged into 我"
                    );
                    report.merged.push(merge_id);
                    record_outcome("merged");
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        holder = %holder.id,
                        "accounts: could not merge your contact into 我"
                    );
                    record_outcome("merge_failed");
                }
            }
        } else {
            let reason = format!(
                "连接验证的本人账号标识（{}）与该联系人相同，需确认是否为同一人",
                h.display
            );
            match identify::propose_merge_into_me(tx, ws, &holder.id, &me.id, &acc.id, &reason)? {
                Some(prop_id) => {
                    tracing::info!(
                        proposal = %prop_id,
                        holder = %holder.id,
                        "accounts: opened party_merge proposal for confirmed contact"
                    );
                    report.proposed.push(prop_id);
                    record_outcome("proposed");
                }
                None => {
                    record_outcome("already_proposed_or_rejected");
                }
            }
        }
    }

    Ok(report)
}
