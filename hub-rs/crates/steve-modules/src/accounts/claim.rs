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
//! Every target “我” row must satisfy [`steve_store::Contacts::is_verified_me_party`] (`rels`
//! contains `"me"` or a `party.create` audit entry carries `detail.me == true`, guarding against
//! legacy display-name `user_id` backfills from `129.sql:5-59`).

use std::sync::Arc;

use steve_store::base::Viewer;
use steve_store::{Accounts, ContactMerges, Systems, W};

use super::connections::AccountInfo;
use super::identify::{self, Attach, MergeProposalReason};
use super::repo::System;
use super::service as asvc;
use crate::ApiResult;
use crate::contacts::PartyHooks;
use crate::contacts::merge::merge_tx_confirmed;
use crate::contacts::profile;
use crate::contacts::repo::Party;

fn claimable_profile(tx: &mut W<'_>, ws: &str, p: &Party) -> ApiResult<bool> {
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

/// May an account on `p` be claimed into `into_id` without asking: never when `p` and `into_id`
/// were previously merged and split back; otherwise an active contact nobody confirmed by hand —
/// `unconfirmed` (made by `identify`), or made `real` only by a run on the provider's name
/// (`source` chat / sync, no kind or name a person set).
pub fn claimable(tx: &mut W<'_>, ws: &str, p: &Party, into_id: &str) -> ApiResult<bool> {
    if ContactMerges(tx).was_split(ws, &p.id, into_id)? {
        return Ok(false);
    }
    claimable_profile(tx, ws, p)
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
    /// Part of the `reclaim_self` return contract: `true` when reclaim was refused because target
    /// `"me"` lacked structural self proof (`rels: ["me"]` or `party.create` `detail.me == true`).
    pub skipped_unproven_me: bool,
}

#[derive(Clone, Copy)]
enum KeySlot {
    Primary,
    Extra,
    Alias,
}

/// Typed outcome labels for `steve_accounts_reclaim_self_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReclaimOutcome {
    Attached,
    UnclaimedDeferred,
    AlreadyMe,
    SkippedOtherMe,
    SkippedBot,
    SkippedNonContact,
    SkippedHidden,
    SkippedSplit,
    Merged,
    MergeFailed,
    Proposed,
    AlreadyProposedOrRejected,
    UnprovenMe,
    UnprovenMeAttachSkipped,
    SystemMissing,
    SkippedNotOwnerMe,
    SkippedConnMissing,
    SkippedConnInactive,
    SkippedNoProvider,
    SkippedNoClaimsSelf,
    SkippedBadPrimary,
    SkippedPrimaryMismatch,
    SkippedAccountMissing,
    SkippedNoMe,
    SkippedAccountNotMe,
    Error,
}

impl ReclaimOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Attached => "attached",
            Self::UnclaimedDeferred => "unclaimed_deferred",
            Self::AlreadyMe => "already_me",
            Self::SkippedOtherMe => "skipped_other_me",
            Self::SkippedBot => "skipped_bot",
            Self::SkippedNonContact => "skipped_non_contact",
            Self::SkippedHidden => "skipped_hidden",
            Self::SkippedSplit => "skipped_split",
            Self::Merged => "merged",
            Self::MergeFailed => "merge_failed",
            Self::Proposed => "proposed",
            Self::AlreadyProposedOrRejected => "already_proposed_or_rejected",
            Self::UnprovenMe => "unproven_me",
            Self::UnprovenMeAttachSkipped => "unproven_me_attach_skipped",
            Self::SystemMissing => "system_missing",
            Self::SkippedNotOwnerMe => "skipped_not_owner_me",
            Self::SkippedConnMissing => "skipped_conn_missing",
            Self::SkippedConnInactive => "skipped_conn_inactive",
            Self::SkippedNoProvider => "skipped_no_provider",
            Self::SkippedNoClaimsSelf => "skipped_no_claims_self",
            Self::SkippedBadPrimary => "skipped_bad_primary",
            Self::SkippedPrimaryMismatch => "skipped_primary_mismatch",
            Self::SkippedAccountMissing => "skipped_account_missing",
            Self::SkippedNoMe => "skipped_no_me",
            Self::SkippedAccountNotMe => "skipped_account_not_me",
            Self::Error => "error",
        }
    }
}

pub(crate) fn record_outcome(outcome: ReclaimOutcome) {
    metrics::counter!("steve_accounts_reclaim_self_total", "outcome" => outcome.as_str())
        .increment(1);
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
    let ws = viewer.ws.as_str();
    if !tx.contacts().is_verified_me_party(ws, me)? {
        tracing::warn!(
            party = %me.id,
            actor = %actor,
            source = %me.source,
            "accounts: refusing self reclaim into unproven me party without rels:[\"me\"] or party.create me audit"
        );
        record_outcome(ReclaimOutcome::UnprovenMe);
        return Ok(ReclaimReport {
            skipped_unproven_me: true,
            ..Default::default()
        });
    }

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
                    record_outcome(ReclaimOutcome::Attached);
                }
            } else {
                record_outcome(ReclaimOutcome::UnclaimedDeferred);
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
            record_outcome(ReclaimOutcome::AlreadyMe);
            continue;
        }
        if holder.is_me() {
            if !tx.contacts().is_verified_me_party(ws, &holder)? {
                tracing::warn!(
                    holder = %holder.id,
                    source = %holder.source,
                    "accounts: colliding party has user_id without rels:[\"me\"] or party.create me audit"
                );
            }
            record_outcome(ReclaimOutcome::SkippedOtherMe);
            continue;
        }
        if holder.contact_kind.as_deref() == Some("bot") {
            record_outcome(ReclaimOutcome::SkippedBot);
            continue;
        }
        if holder.kind != "contact" || holder.status != "active" {
            record_outcome(ReclaimOutcome::SkippedNonContact);
            continue;
        }
        if !viewer.sees(&holder.visibility, &holder.created_by) {
            record_outcome(ReclaimOutcome::SkippedHidden);
            continue;
        }
        if ContactMerges(tx).was_split(ws, &holder.id, &me.id)? {
            record_outcome(ReclaimOutcome::SkippedSplit);
            continue;
        }

        if claimable_profile(tx, ws, &holder)? {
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
                    record_outcome(ReclaimOutcome::Merged);
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        holder = %holder.id,
                        "accounts: could not merge your contact into 我"
                    );
                    record_outcome(ReclaimOutcome::MergeFailed);
                }
            }
        } else {
            let reason = MergeProposalReason::VerifiedSelfHandle {
                handle: h.display.clone(),
            };
            match identify::propose_merge_into_me(tx, ws, &holder.id, &me.id, &acc.id, &reason)? {
                Some(prop_id) => {
                    tracing::info!(
                        proposal = %prop_id,
                        holder = %holder.id,
                        "accounts: opened party_merge proposal for confirmed contact"
                    );
                    report.proposed.push(prop_id);
                    record_outcome(ReclaimOutcome::Proposed);
                }
                None => {
                    record_outcome(ReclaimOutcome::AlreadyProposedOrRejected);
                }
            }
        }
    }

    Ok(report)
}
