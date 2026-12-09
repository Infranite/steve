//! Party-scoped memory reconciliation, merge/split hooks, and verified owner `me` collapse.
//!
//! Hard invariants enforced here (permanently active on startup sweep and every contact merge):
//! - No live memory entry (`status != 'deleted'`), pending observation, or rejection tombstone
//!   remains attached to a `merged` party; they move to the merge target (`on_merge` / sweep)
//!   and restore deterministically on `on_split`.
//! - Only a structurally verified primary workspace owner party (`user_id == primary_owner` AND
//!   `rels` contains `"me"` OR `audit` has `party.create` with `detail.me == true`) collapses into
//!   `me.md` (`me:me`), or triggers [`crate::policy::reattribute_on_self_merge`] on confirmed
//!   merges (`merge_tx_confirmed`).
//! - Display-name-linked rows lacking structural proof stay in `people/<id>.md` with a
//!   warning log and never escalate provenance or confidence tiers.
//! - Non-owner workspace members and secondary co-owners keep their own `people/<id>.md` files;
//!   `me.md` represents exclusively the primary workspace owner.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_modules::contacts::{MergeContext, MergeOrigin, PartyHooks, SplitContext};
use steve_modules::{ApiError, ApiResult, Modules};
use steve_store::base::{Level, Visibility};
use steve_store::knowledge::{
    Chunks, ConfidenceTier, DocRow, Documents, EntryStatus, MemoryEntries, MemoryEntryRow,
    MemoryEvidences, MemoryKind, MemoryRevisions, NewDoc, NewMemoryEvidence, NewMemoryRevision,
    Observations, OriginClass, RejectedPatterns, RelocateEntry, RevisionOp, RevisionStatus,
    SourceRole, SourceRow, SourceTrustTier, WriteMode,
};
use steve_store::{
    CANONICAL_PARTY_MAX_HOPS, ContactMerge, ContactMerges, Contacts, MePartyProof, Members, Party,
    Read, W, uid,
};

use crate::memory_file::{
    atomic_write_file, find_duplicate_active_entry, find_parsed_block, heading_for_kind,
    index_memory_entry_chunk, make_diff_preview, parse_memory_file, read_memory_file_at_root,
    read_memory_file_from_disk, reconcile_memory_file, remove_memory_file_if_exists,
    render_append_block, render_remove_entry_block, target_rel_path_for_subject, validate_rel_path,
};
use crate::policy::{
    PROMOTE_MIN_EPISODES, ReattributionCause, compute_confidence, reattribute_on_self_merge,
};
use crate::sources::folder::{self, folder_root};

/// Hook identifier recorded inside `merges.moved.hooks`.
pub const HOOK_NAME: &str = "memory";

/// `memory_revisions.reason` for party-to-party or party-to-`me` merge relocations.
pub const REASON_PARTY_MERGE_MOVE: &str = "party_merge_move";

/// `memory_revisions.reason` for collapsing the verified primary owner's `me` party into `me.md`.
pub const REASON_SELF_PARTY_MOVE: &str = "self_party_move";

/// `memory_evidence.origin_kind` added when reattributing a confirmed merge into `me.md`.
pub const EVIDENCE_ORIGIN_PARTY_MERGE: &str = "party_merge";

/// `memory_evidence.origin_kind` added when collapsing the verified owner `me` party into `me.md`.
pub const EVIDENCE_ORIGIN_SELF_PARTY_SWEEP: &str = "self_party_sweep";

/// Bounded scan window when checking existing `Proposed`/`Dismissed` move proposals so sweeps
/// stay idempotent without loading unbounded revision history.
const PROPOSED_REVISIONS_SCAN_LIMIT: usize = 500;

/// Audit action recorded once when a verified primary owner party's memories collapse into `me.md`.
const AUDIT_SELF_PARTY_REATTRIBUTE: &str = "memory.self_party_reattribute";

/// Structural evidence proving an active `contact` row with `user_id IS NOT NULL` was explicitly
/// created as "我" (re-exported from `steve_store` as the single source of truth).
pub type SelfProof = MePartyProof;

/// Checks whether an active `contact` row carries structural proof that it represents "我".
/// Delegates directly to [`Contacts::verified_me_party_proof`].
pub fn has_structural_self_proof(
    c: &mut impl Read,
    ws: &str,
    party: &Party,
) -> steve_store::Result<Option<SelfProof>> {
    Contacts::new(c).verified_me_party_proof(ws, party)
}

/// Returns the folder root iff `src` is an unpaused `role = memory`, `kind = folder` source owned
/// by `ws` with a valid filesystem path.
fn actionable_memory_folder_root(ws: &str, src: &SourceRow) -> Option<PathBuf> {
    if src.workspace_id != ws
        || src.role != SourceRole::Memory
        || src.kind != "folder"
        || src.paused
    {
        return None;
    }
    folder_root(src)
}

fn load_actionable_memory_sources(
    r: &mut impl Read,
    ws: &str,
) -> ApiResult<HashMap<String, SourceRow>> {
    Ok(Documents(r)
        .memory_folder_sources(ws)?
        .into_iter()
        .filter(|s| actionable_memory_folder_root(ws, s).is_some())
        .map(|s| (s.id.clone(), s))
        .collect())
}

fn matching_unsplit_merge(
    c: &mut impl Read,
    ws: &str,
    from_id: &str,
    next_id: &str,
) -> ApiResult<Option<ContactMerge<steve_modules::contacts::merge::Moved>>> {
    let Some(row) = ContactMerges(c)
        .latest_unsplit_for_from_strict::<steve_modules::contacts::merge::Moved>(ws, from_id)?
    else {
        return Ok(None);
    };
    if row.into_id != next_id {
        tracing::warn!(
            ws,
            from = %from_id,
            expected_into = %next_id,
            merge_id = %row.id,
            merge_into = %row.into_id,
            "kb.sweep: latest unsplit merge row into_id differs from parties.merged_into; ignoring row"
        );
        return Ok(None);
    }
    Ok(Some(row))
}

fn is_confirmed_merge_into_next(
    merge_row: Option<&ContactMerge<steve_modules::contacts::merge::Moved>>,
    next_id: &str,
) -> bool {
    merge_row.is_some_and(|m| m.moved.confirmed && m.into_id == next_id)
}

/// Strictly validates `merges.moved` and any pre-existing `hooks["memory"]` entry, merges
/// `addition` into `hooks["memory"]` while preserving every other JSON key untouched, and updates
/// the row.
fn merge_and_persist_memory_hook(
    tx: &mut W<'_>,
    ws: &str,
    merge_id: &str,
    addition: MovedMemory,
) -> ApiResult<()> {
    let Some(mut raw_row) = ContactMerges(tx).get_strict::<Value>(merge_id)? else {
        return Err(ApiError::conflict(steve_i18n::t!(
            "knowledge.proposal.file_changed"
        )));
    };
    if raw_row.workspace_id != ws || raw_row.split.is_some() {
        return Err(ApiError::conflict(steve_i18n::t!(
            "knowledge.proposal.file_changed"
        )));
    }
    let _validated: steve_modules::contacts::merge::Moved =
        serde_json::from_value(raw_row.moved.clone())?;
    let obj = raw_row
        .moved
        .as_object_mut()
        .ok_or_else(|| ApiError::Internal("merges.moved must be a JSON object".into()))?;
    let hooks_val = obj
        .entry("hooks".to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let hooks_obj = hooks_val
        .as_object_mut()
        .ok_or_else(|| ApiError::Internal("merges.moved.hooks must be a JSON object".into()))?;
    let mut existing = match hooks_obj.get(HOOK_NAME) {
        Some(v) if !v.is_null() => serde_json::from_value::<MovedMemory>(v.clone())?,
        _ => MovedMemory::default(),
    };
    existing.merge_from(addition);
    hooks_obj.insert(HOOK_NAME.to_string(), serde_json::to_value(&existing)?);
    ContactMerges(tx).update_moved(merge_id, &raw_row.moved)?;
    Ok(())
}

/// Classification of active `user_id IS NOT NULL` parties in a workspace for single-`me.md` rules.
#[derive(Debug, Clone, Default)]
pub struct OwnerMeResolution {
    /// Earliest workspace owner (`Members::owners(ws)` ordered `created ASC, user_id ASC`).
    pub primary_owner_user_id: Option<String>,
    /// Oldest active verified `me` party owned by `primary_owner_user_id`.
    pub verified_primary_me: Option<(Party, SelfProof)>,
    /// Active `user_id IS NOT NULL` rows lacking structural self-proof (e.g. `129.sql:5-59`).
    pub unverified_owner_parties: Vec<Party>,
    /// Active verified member/secondary-owner parties excluded from collapsing into `me.md`.
    pub non_primary_member_parties: Vec<Party>,
}

/// Resolves the workspace's canonical owner `me` party and classifies any other `user_id` rows.
pub fn resolve_primary_owner_me(
    c: &mut impl Read,
    ws: &str,
) -> steve_store::Result<OwnerMeResolution> {
    let owners = Members::new(c).owners(ws)?;
    let primary_owner_user_id = owners.first().cloned();
    let user_parties = Contacts::new(c).active_user_parties(ws)?;
    let mut out = OwnerMeResolution {
        primary_owner_user_id: primary_owner_user_id.clone(),
        ..Default::default()
    };
    for party in user_parties {
        let Some(ref user_id) = party.user_id else {
            continue;
        };
        let proof = has_structural_self_proof(c, ws, &party)?;
        let Some(proof) = proof else {
            out.unverified_owner_parties.push(party);
            continue;
        };
        if primary_owner_user_id.as_deref() == Some(user_id.as_str())
            && out.verified_primary_me.is_none()
        {
            out.verified_primary_me = Some((party, proof));
        } else {
            out.non_primary_member_parties.push(party);
        }
    }
    Ok(out)
}

/// Summary returned by [`reconcile_workspace_party_memories`] and
/// [`reconcile_workspace_party_memories_tx`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsistencyReport {
    pub moved_entries: usize,
    pub deduped_entries: usize,
    pub dropped_overviews: usize,
    pub proposed_revisions: usize,
    pub read_only_skipped: usize,
    pub moved_observations: usize,
    pub moved_tombstones: usize,
    pub unverified_me_parties: Vec<String>,
    pub non_primary_member_parties: Vec<String>,
    pub unconfirmed_me_merges: Vec<String>,
    pub self_party_swept: bool,
}

/// Typed per-merge payload stored under `merges.moved.hooks["memory"]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MovedMemory {
    pub sources: Vec<MovedSourceFile>,
    pub observations: Vec<MovedObservationRecord>,
    pub rejected_patterns: Vec<MovedRejectedPatternRecord>,
    pub proposed_revision_ids: Vec<String>,
    pub read_only_skipped: Vec<SkippedReadOnlyEntry>,
}

impl MovedMemory {
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
            && self.observations.is_empty()
            && self.rejected_patterns.is_empty()
            && self.proposed_revision_ids.is_empty()
            && self.read_only_skipped.is_empty()
    }

    /// Appends records produced by a later reconciliation or approved `Propose` apply on the
    /// same merge row so `on_split` restores the full set.
    pub fn merge_from(&mut self, other: MovedMemory) {
        self.sources.extend(other.sources);
        self.observations.extend(other.observations);
        self.rejected_patterns.extend(other.rejected_patterns);
        self.proposed_revision_ids
            .extend(other.proposed_revision_ids);
        self.read_only_skipped.extend(other.read_only_skipped);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MovedSourceFile {
    pub source_id: String,
    pub from_rel_path: String,
    pub into_rel_path: String,
    pub from_raw_before: Option<String>,
    pub into_raw_before: Option<String>,
    pub into_raw_after: Option<String>,
    pub entries: Vec<MovedEntryRecord>,
    pub deduped: Vec<DedupedEntryRecord>,
    pub dropped_overviews: Vec<DroppedOverviewRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MovedEntryRecord {
    pub entry_id: String,
    pub prev_doc_id: Option<String>,
    pub prev_rel_path: String,
    pub prev_block_anchor: String,
    pub prev_obsidian_id: Option<String>,
    pub prev_heading_path: String,
    pub prev_line_start: i64,
    pub prev_line_end: i64,
    pub prev_subject_type: String,
    pub prev_subject_id: String,
    pub prev_source_tier: SourceTrustTier,
    pub prev_origin_class: OriginClass,
    pub prev_confidence_tier: ConfidenceTier,
    pub prev_episode_count: i64,
    pub prev_correction_count: i64,
    pub prev_has_conflict: bool,
    pub prev_level: Level,
    pub prev_visibility: Visibility,
    pub prev_status: EntryStatus,
    pub prev_verified_at: Option<i64>,
    pub reattributed: bool,
    pub added_evidence_episode_key: Option<String>,
    pub block_text: String,
    pub kind: MemoryKind,
}

impl Default for MovedEntryRecord {
    fn default() -> Self {
        Self {
            entry_id: String::new(),
            prev_doc_id: None,
            prev_rel_path: String::new(),
            prev_block_anchor: String::new(),
            prev_obsidian_id: None,
            prev_heading_path: String::new(),
            prev_line_start: 1,
            prev_line_end: 1,
            prev_subject_type: String::new(),
            prev_subject_id: String::new(),
            prev_source_tier: SourceTrustTier::Tier2Indirect,
            prev_origin_class: OriginClass::ImplicitPattern,
            prev_confidence_tier: ConfidenceTier::Provisional,
            prev_episode_count: 1,
            prev_correction_count: 0,
            prev_has_conflict: false,
            prev_level: Level::Reasoning,
            prev_visibility: Visibility::Private,
            prev_status: EntryStatus::Active,
            prev_verified_at: None,
            reattributed: false,
            added_evidence_episode_key: None,
            block_text: String::new(),
            kind: MemoryKind::Fact,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DedupedEntryRecord {
    pub entry: MovedEntryRecord,
    pub target_entry_id: String,
    pub target_prev_episode_count: i64,
    pub target_prev_confidence_tier: ConfidenceTier,
    pub added_target_episode_keys: Vec<String>,
}

impl Default for DedupedEntryRecord {
    fn default() -> Self {
        Self {
            entry: MovedEntryRecord::default(),
            target_entry_id: String::new(),
            target_prev_episode_count: 1,
            target_prev_confidence_tier: ConfidenceTier::Provisional,
            added_target_episode_keys: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DroppedOverviewRecord {
    pub entry: MovedEntryRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MovedObservationRecord {
    pub id: String,
    pub prev_subject_type: String,
    pub prev_subject_id: String,
    pub prev_target_rel_path: String,
    pub prev_source_tier: SourceTrustTier,
    pub prev_origin_class: OriginClass,
}

impl Default for MovedObservationRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            prev_subject_type: String::new(),
            prev_subject_id: String::new(),
            prev_target_rel_path: String::new(),
            prev_source_tier: SourceTrustTier::Tier2Indirect,
            prev_origin_class: OriginClass::ImplicitPattern,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MovedRejectedPatternRecord {
    pub id: String,
    pub prev_subject_type: String,
    pub prev_subject_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkippedReadOnlyEntry {
    pub source_id: String,
    pub rel_path: String,
    pub entry_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ProposedMoveKind {
    Merge,
    SelfPartySweep,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProposedPartyMove {
    version: u8,
    kind: ProposedMoveKind,
    workspace_id: String,
    source_id: String,
    from_party_id: String,
    into_party_id: String,
    target_subject_type: String,
    target_subject_id: String,
    target_rel_path: String,
    merge_id: Option<String>,
    reattribute: bool,
    proof: Option<SelfProof>,
    entry_ids: Vec<String>,
}

fn restore_file_snapshots(originals: Vec<(PathBuf, String, Option<String>)>) {
    if originals.is_empty() {
        return;
    }
    for (root, rel_path, prior) in originals.into_iter().rev() {
        let res = match prior {
            Some(text) => atomic_write_file(&root, &rel_path, &text).map(|_| ()),
            None => remove_memory_file_if_exists(&root, &rel_path),
        };
        if let Err(err) = res {
            tracing::error!(
                root = %root.display(),
                rel_path = %rel_path,
                error = %err,
                "failed to roll back party memory file change"
            );
        }
    }
    metrics::counter!("steve_memory_party_move_rollbacks_total").increment(1);
}

/// Filesystem rollback guard pairing SQLite transaction and savepoint rollbacks with touched files.
///
/// While in local scope, an early `Err` or panic rolls back immediately via [`Drop`]. Call
/// [`Self::defer_to_tx`] when returning cleanly inside an open write transaction so rollback
/// stays armed until the enclosing savepoint merges and the root SQLite `COMMIT` succeeds.
struct FileRollbackGuard {
    originals: Vec<(PathBuf, String, Option<String>)>,
    seen: HashSet<PathBuf>,
    transferred: bool,
}

impl FileRollbackGuard {
    fn new() -> Self {
        Self {
            originals: Vec::new(),
            seen: HashSet::new(),
            transferred: false,
        }
    }

    fn snapshot(&mut self, root: &Path, rel_path: &str) -> ApiResult<()> {
        let rel = validate_rel_path(rel_path)?;
        let key = root.join(rel);
        if !self.seen.insert(key) {
            return Ok(());
        }
        let prior = read_memory_file_at_root(root, rel_path)?;
        self.originals
            .push((root.to_path_buf(), rel_path.to_string(), prior));
        Ok(())
    }

    fn defer_to_tx(mut self, tx: &mut W<'_>) {
        self.transferred = true;
        let originals = std::mem::take(&mut self.originals);
        if !originals.is_empty() {
            tx.on_rollback(move || restore_file_snapshots(originals));
        }
    }
}

impl Drop for FileRollbackGuard {
    fn drop(&mut self) {
        if self.transferred || self.originals.is_empty() {
            return;
        }
        let originals = std::mem::take(&mut self.originals);
        restore_file_snapshots(originals);
    }
}

/// [`PartyHooks`] keeping Markdown memory files, `memory_entries`, `observations`, and
/// `rejected_patterns` consistent across contact merges and splits.
pub struct MemoryFileHooks;

impl PartyHooks for MemoryFileHooks {
    fn name(&self) -> &'static str {
        HOOK_NAME
    }

    fn on_merge(&self, tx: &mut W<'_>, ctx: &MergeContext<'_>) -> ApiResult<Value> {
        let mut guard = FileRollbackGuard::new();
        let outcome = move_party_memories_tx(
            tx,
            &mut guard,
            MoveParams {
                ws: ctx.ws,
                from_party_id: ctx.from,
                into_party_id: ctx.into,
                confirmed: ctx.origin == MergeOrigin::Confirmed,
                merge_id: Some(ctx.merge_id),
                actor: ctx.actor,
                now: ctx.now,
                self_sweep_proof: None,
                source_filter: None,
                entry_id_filter: None,
                force_direct: false,
            },
        )?;
        guard.defer_to_tx(tx);
        Ok(serde_json::to_value(&outcome.moved)?)
    }

    fn on_split(&self, tx: &mut W<'_>, ctx: &SplitContext<'_>, moved: &Value) -> ApiResult<()> {
        if moved.is_null() {
            return Ok(());
        }
        let parsed: MovedMemory = serde_json::from_value(moved.clone())?;
        if parsed.is_empty() {
            return Ok(());
        }
        let mut guard = FileRollbackGuard::new();
        restore_moved_memory_tx(tx, &mut guard, ctx, &parsed)?;
        guard.defer_to_tx(tx);
        metrics::counter!("steve_memory_party_splits_total").increment(1);
        Ok(())
    }
}

struct MoveParams<'a> {
    ws: &'a str,
    from_party_id: &'a str,
    into_party_id: &'a str,
    confirmed: bool,
    merge_id: Option<&'a str>,
    actor: &'a str,
    now: i64,
    self_sweep_proof: Option<SelfProof>,
    source_filter: Option<&'a str>,
    entry_id_filter: Option<&'a HashSet<String>>,
    force_direct: bool,
}

#[derive(Default)]
struct MoveOutcome {
    moved: MovedMemory,
    prior_entries_audit: Vec<Value>,
}

struct TargetPlacement {
    subject_type: String,
    subject_id: String,
    rel_path: String,
    doc_title: String,
    reattribute: bool,
    reattribution_cause: Option<ReattributionCause>,
    warn_unverified_into: bool,
    blocked_unconfirmed_me: bool,
}

fn determine_target_placement(
    tx: &mut W<'_>,
    ws: &str,
    from_party_id: &str,
    into_party_id: &str,
    confirmed: bool,
    self_sweep_proof: Option<SelfProof>,
) -> ApiResult<TargetPlacement> {
    if self_sweep_proof.is_some() && from_party_id == into_party_id {
        return Ok(TargetPlacement {
            subject_type: "me".to_string(),
            subject_id: "me".to_string(),
            rel_path: "me.md".to_string(),
            doc_title: "Personal Context".to_string(),
            reattribute: true,
            reattribution_cause: Some(ReattributionCause::VerifiedSelfPartySweep),
            warn_unverified_into: false,
            blocked_unconfirmed_me: false,
        });
    }

    let owner_res = resolve_primary_owner_me(tx, ws)?;
    let is_verified_primary_me = owner_res
        .verified_primary_me
        .as_ref()
        .is_some_and(|(p, _)| p.id == into_party_id);
    if is_verified_primary_me && confirmed {
        return Ok(TargetPlacement {
            subject_type: "me".to_string(),
            subject_id: "me".to_string(),
            rel_path: "me.md".to_string(),
            doc_title: "Personal Context".to_string(),
            reattribute: true,
            reattribution_cause: Some(ReattributionCause::ConfirmedSelfMerge),
            warn_unverified_into: false,
            blocked_unconfirmed_me: false,
        });
    }
    if is_verified_primary_me {
        return Ok(TargetPlacement {
            subject_type: "party".to_string(),
            subject_id: into_party_id.to_string(),
            rel_path: target_rel_path_for_subject("party", into_party_id, Some("contact")),
            doc_title: String::new(),
            reattribute: false,
            reattribution_cause: None,
            warn_unverified_into: false,
            blocked_unconfirmed_me: true,
        });
    }

    let warn_unverified_into = owner_res
        .unverified_owner_parties
        .iter()
        .any(|p| p.id == into_party_id);
    let into_party = Contacts::new(tx)
        .party(into_party_id)?
        .filter(|p| p.workspace_id == ws);
    let into_rel_path = target_rel_path_for_subject(
        "party",
        into_party_id,
        into_party.as_ref().map(|p| p.kind.as_str()),
    );
    let doc_title = into_party
        .map(|p| p.name)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| folder::default_title(&into_rel_path));
    Ok(TargetPlacement {
        subject_type: "party".to_string(),
        subject_id: into_party_id.to_string(),
        rel_path: into_rel_path,
        doc_title,
        reattribute: false,
        reattribution_cause: None,
        warn_unverified_into,
        blocked_unconfirmed_me: false,
    })
}

fn entry_record_from_row(entry: &MemoryEntryRow, prose: String) -> MovedEntryRecord {
    MovedEntryRecord {
        entry_id: entry.id.clone(),
        prev_doc_id: entry.doc_id.clone(),
        prev_rel_path: entry.rel_path.clone(),
        prev_block_anchor: entry.block_anchor.clone(),
        prev_obsidian_id: entry.obsidian_id.clone(),
        prev_heading_path: entry.heading_path.clone(),
        prev_line_start: entry.line_start,
        prev_line_end: entry.line_end,
        prev_subject_type: entry.subject_type.clone(),
        prev_subject_id: entry.subject_id.clone(),
        prev_source_tier: entry.source_tier,
        prev_origin_class: entry.origin_class,
        prev_confidence_tier: entry.confidence_tier,
        prev_episode_count: entry.episode_count,
        prev_correction_count: entry.correction_count,
        prev_has_conflict: entry.has_conflict,
        prev_level: entry.level,
        prev_visibility: entry.visibility.clone(),
        prev_status: entry.status,
        prev_verified_at: entry.verified_at,
        reattributed: false,
        added_evidence_episode_key: None,
        block_text: prose,
        kind: entry.kind,
    }
}

fn read_entry_prose(
    r: &mut impl Read,
    src: &SourceRow,
    parsed_cache: &mut HashMap<String, Option<crate::memory_file::ParsedMemoryFile>>,
    entry: &MemoryEntryRow,
) -> ApiResult<String> {
    if !parsed_cache.contains_key(&entry.rel_path) {
        let parsed = read_memory_file_from_disk(src, &entry.rel_path)?
            .map(|raw| parse_memory_file(&entry.rel_path, &raw));
        parsed_cache.insert(entry.rel_path.clone(), parsed);
    }
    if let Some(Some(parsed)) = parsed_cache.get(&entry.rel_path)
        && let Some(blk) = find_parsed_block(parsed, entry)
    {
        return Ok(blk.text.clone());
    }
    if let Some((text, _, _)) =
        Chunks(r).disclosure(&entry.workspace_id, "memory_entry", &entry.id, 0)?
        && !text.trim().is_empty()
    {
        return Ok(text);
    }
    Ok(String::new())
}

struct ActiveDocSpec<'a> {
    ws: &'a str,
    src_id: &'a str,
    rel_path: &'a str,
    title: &'a str,
    size: i64,
    mtime: i64,
    actor: &'a str,
    now: i64,
}

fn ensure_active_doc(tx: &mut W<'_>, spec: ActiveDocSpec<'_>) -> ApiResult<DocRow> {
    match Documents(tx).doc_by_ref(spec.src_id, spec.rel_path)? {
        Some(doc) => {
            if doc.status != "active" {
                Documents(tx).reactivate_doc(&doc.id, spec.title, spec.size, spec.now)?;
            }
            Documents(tx).set_doc_seen(&doc.id, spec.size, spec.mtime, spec.now)?;
            Documents(tx)
                .doc(&doc.id)?
                .ok_or_else(|| ApiError::Internal("updated doc missing".into()))
        }
        None => {
            let doc_id = uid("kd");
            Documents(tx).insert_doc(
                spec.ws,
                &NewDoc {
                    id: doc_id.clone(),
                    source_id: spec.src_id.to_string(),
                    r#ref: spec.rel_path.to_string(),
                    title: spec.title.to_string(),
                    mime: "text/markdown".to_string(),
                    size: spec.size,
                    mtime: Some(spec.mtime),
                    created_by: spec.actor.to_string(),
                    ..Default::default()
                },
                spec.now,
            )?;
            Documents(tx)
                .doc(&doc_id)?
                .ok_or_else(|| ApiError::Internal("inserted doc missing".into()))
        }
    }
}

fn move_reason(is_self_sweep: bool) -> &'static str {
    if is_self_sweep {
        REASON_SELF_PARTY_MOVE
    } else {
        REASON_PARTY_MERGE_MOVE
    }
}

fn existing_party_move_proposal_covers(
    tx: &mut W<'_>,
    params: &MoveParams<'_>,
    reason: &str,
    source_id: &str,
    target: &TargetPlacement,
    sorted_entry_ids: &[String],
) -> ApiResult<bool> {
    for status in [RevisionStatus::Proposed, RevisionStatus::Dismissed] {
        for rev in
            MemoryRevisions(tx).list(params.ws, Some(status), PROPOSED_REVISIONS_SCAN_LIMIT)?
        {
            if rev.reason != reason || rev.source_id != source_id {
                continue;
            }
            let Ok(prop) = serde_json::from_str::<ProposedPartyMove>(&rev.after_block) else {
                continue;
            };
            let mut prop_ids = prop.entry_ids;
            prop_ids.sort();
            if prop.from_party_id == params.from_party_id
                && prop.target_subject_type == target.subject_type
                && prop.target_subject_id == target.subject_id
                && prop_ids == sorted_entry_ids
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn has_open_party_move_proposal(
    r: &mut impl Read,
    ws: &str,
    from_party_id: &str,
    target_subject_type: &str,
    target_subject_id: &str,
    reason: &str,
) -> ApiResult<bool> {
    for rev in MemoryRevisions(r).list(
        ws,
        Some(RevisionStatus::Proposed),
        PROPOSED_REVISIONS_SCAN_LIMIT,
    )? {
        if rev.reason != reason {
            continue;
        }
        let Ok(prop) = serde_json::from_str::<ProposedPartyMove>(&rev.after_block) else {
            continue;
        };
        if prop.workspace_id == ws
            && prop.from_party_id == from_party_id
            && prop.target_subject_type == target_subject_type
            && prop.target_subject_id == target_subject_id
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Returns `true` when reattributing `from_party_id`'s pending observations and rejection
/// tombstones into `me.md` must stay deferred because `from_party_id` still has live entries
/// residing in a `Propose` or `ReadOnly` actionable folder memory source, or because every
/// actionable folder memory source in the workspace is `ReadOnly`.
fn me_reattribution_blocked_by_sources(
    r: &mut impl Read,
    ws: &str,
    from_party_id: &str,
    sources: &HashMap<String, SourceRow>,
) -> ApiResult<bool> {
    let entries = MemoryEntries(r).list_non_deleted_by_subject(ws, "party", from_party_id)?;
    let mut parsed_caches: HashMap<
        String,
        HashMap<String, Option<crate::memory_file::ParsedMemoryFile>>,
    > = HashMap::new();
    for e in entries {
        if let Some(src) = sources.get(&e.source_id)
            && matches!(src.write_mode, WriteMode::Propose | WriteMode::ReadOnly)
        {
            let parsed_cache = parsed_caches.entry(src.id.clone()).or_default();
            if !read_entry_prose(r, src, parsed_cache, &e)?
                .trim()
                .is_empty()
            {
                return Ok(true);
            }
        }
    }
    if !sources.is_empty()
        && sources
            .values()
            .all(|src| src.write_mode == WriteMode::ReadOnly)
    {
        return Ok(true);
    }
    Ok(false)
}

fn relocate_observations_and_tombstones_tx(
    tx: &mut W<'_>,
    ws: &str,
    from_party_id: &str,
    target: &TargetPlacement,
    now: i64,
    moved: &mut MovedMemory,
) -> ApiResult<()> {
    for obs in Observations(tx).list_pending_for_subject(ws, "party", from_party_id)? {
        let (new_tier, new_origin) = if target.reattribute {
            (SourceTrustTier::Tier1Owner, OriginClass::OwnerReattributed)
        } else {
            (obs.source_tier, obs.origin_class)
        };
        if Observations(tx).relocate(
            &obs.id,
            &target.subject_type,
            &target.subject_id,
            &target.rel_path,
            new_tier,
            new_origin,
            now,
        )? {
            moved.observations.push(MovedObservationRecord {
                id: obs.id,
                prev_subject_type: obs.subject_type,
                prev_subject_id: obs.subject_id,
                prev_target_rel_path: obs.target_rel_path,
                prev_source_tier: obs.source_tier,
                prev_origin_class: obs.origin_class,
            });
        }
    }

    for rej in RejectedPatterns(tx).list_for_subject(ws, "party", from_party_id)? {
        if RejectedPatterns(tx).relocate(&rej.id, &target.subject_type, &target.subject_id)? {
            moved.rejected_patterns.push(MovedRejectedPatternRecord {
                id: rej.id,
                prev_subject_type: rej.subject_type,
                prev_subject_id: rej.subject_id,
            });
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn apply_relocated_entries_tx(
    tx: &mut W<'_>,
    params: &MoveParams<'_>,
    target: &TargetPlacement,
    into_rel: &str,
    into_doc: &DocRow,
    is_self_sweep: bool,
    reason: &str,
    moved_entries: Vec<(MemoryEntryRow, MovedEntryRecord)>,
    prior_entries_audit: &mut Vec<Value>,
) -> ApiResult<Vec<MovedEntryRecord>> {
    let mut finalized_records = Vec::with_capacity(moved_entries.len());
    for (idx, (entry, mut record)) in moved_entries.into_iter().enumerate() {
        let (new_tier, new_origin, new_conf, new_verified_at) =
            if let Some(cause) = target.reattribution_cause {
                let plan = reattribute_on_self_merge(
                    cause,
                    entry.origin_class,
                    entry.source_tier,
                    entry.has_conflict,
                    entry.episode_count,
                    PROMOTE_MIN_EPISODES,
                );
                prior_entries_audit.push(json!({
                    "entry_id": entry.id,
                    "prev_source_tier": entry.source_tier.as_i64(),
                    "prev_origin_class": entry.origin_class.code(),
                    "prev_confidence_tier": entry.confidence_tier.code(),
                }));
                (
                    plan.source_tier,
                    plan.origin_class,
                    plan.confidence_tier,
                    plan.verified_at,
                )
            } else {
                (
                    entry.source_tier,
                    entry.origin_class,
                    entry.confidence_tier,
                    entry.verified_at,
                )
            };

        // Assign a collision-free staging anchor before calling `reconcile_memory_file`
        // so `UNIQUE(source_id, rel_path, block_anchor)` cannot fail across multi-entry moves.
        let temp_anchor = format!("move_{}_{}", entry.id, idx);
        MemoryEntries(tx).relocate_entry(
            &entry.id,
            &RelocateEntry {
                rel_path: into_rel,
                doc_id: Some(&into_doc.id),
                block_anchor: &temp_anchor,
                obsidian_id: entry.obsidian_id.as_deref(),
                heading_path: &entry.heading_path,
                line_start: entry.line_start,
                line_end: entry.line_end,
                subject_type: &target.subject_type,
                subject_id: &target.subject_id,
                source_tier: new_tier,
                origin_class: new_origin,
                confidence_tier: new_conf,
                episode_count: entry.episode_count,
                correction_count: entry.correction_count,
                has_conflict: entry.has_conflict,
                level: entry.level,
                visibility: &entry.visibility,
                status: entry.status,
                verified_at: new_verified_at,
                now: params.now,
            },
        )?;

        if target.reattribute {
            let origin_kind = if is_self_sweep {
                EVIDENCE_ORIGIN_SELF_PARTY_SWEEP
            } else {
                EVIDENCE_ORIGIN_PARTY_MERGE
            };
            let origin_id = params.merge_id.unwrap_or(params.from_party_id);
            let ep_key = format!("{origin_kind}:{origin_id}:{}", entry.id);
            let added = MemoryEvidences(tx).add(&NewMemoryEvidence {
                workspace_id: params.ws,
                entry_id: &entry.id,
                origin_kind,
                origin_id,
                origin_label: &target.doc_title,
                episode_key: &ep_key,
                quote_hash: &entry.content_sha256,
                rationale: reason,
                source_tier: SourceTrustTier::Tier1Owner,
                now: params.now,
            })?;
            if added {
                record.added_evidence_episode_key = Some(ep_key);
            }
        }
        finalized_records.push(record);
    }
    Ok(finalized_records)
}

fn rewrite_front_matter_subject(
    raw_md: &str,
    expected_type: &str,
    expected_id: &str,
    new_type: &str,
    new_id: &str,
) -> Option<String> {
    let (front, body) = crate::extract_text::split_front_matter(raw_md);
    if front.subject_type.as_deref() != Some(expected_type)
        || front.subject_id.as_deref() != Some(expected_id)
    {
        return None;
    }
    let prefix_len = raw_md.len().checked_sub(body.len())?;
    if prefix_len == 0 {
        return None;
    }
    let prefix = &raw_md[..prefix_len];
    let mut out = String::with_capacity(raw_md.len() + new_type.len() + new_id.len());
    let mut changed = false;
    for line in prefix.split_inclusive('\n') {
        let (content, ending) = if let Some(stripped) = line.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = line.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (line, "")
        };
        if !content.starts_with([' ', '\t'])
            && let Some((key, _)) = content.split_once(':')
        {
            match key.trim_end() {
                "subject_type" => {
                    out.push_str("subject_type: ");
                    out.push_str(new_type);
                    out.push_str(ending);
                    changed = true;
                    continue;
                }
                "subject_id" => {
                    out.push_str("subject_id: ");
                    out.push_str(new_id);
                    out.push_str(ending);
                    changed = true;
                    continue;
                }
                _ => {}
            }
        }
        out.push_str(line);
    }
    if !changed {
        return None;
    }
    out.push_str(body);
    Some(out)
}

fn finalize_source_file_after_removal_tx(
    tx: &mut W<'_>,
    root: &Path,
    src: &SourceRow,
    from_rel: &str,
    from_raw_before: Option<&str>,
    from_md: &str,
    now: i64,
) -> ApiResult<Option<String>> {
    // Remove emptied source file (and detach `status='deleted'` rows BEFORE delete_doc_row
    // so `ON DELETE CASCADE` on `memory_entries.doc_id` preserves deduped/dropped audit history).
    let remaining_from_blocks = !parse_memory_file(from_rel, from_md).blocks.is_empty();
    let remaining_from_live = MemoryEntries(tx)
        .by_source_path(&src.id, from_rel)?
        .into_iter()
        .any(|e| e.status != EntryStatus::Deleted);
    if !remaining_from_blocks && !remaining_from_live {
        remove_memory_file_if_exists(root, from_rel)?;
        if let Some(fd) = Documents(tx).doc_by_ref(&src.id, from_rel)? {
            MemoryEntries(tx).detach_deleted_from_doc(&fd.id)?;
            Documents(tx).delete_doc_row(&fd.id)?;
        }
        return Ok(None);
    }
    if let Some(fd) = Documents(tx).doc_by_ref(&src.id, from_rel)? {
        let (fsize, fmtime) = atomic_write_file(root, from_rel, from_md)?;
        Documents(tx).set_doc_seen(&fd.id, fsize, fmtime, now)?;
        let fd = Documents(tx).doc(&fd.id)?.unwrap_or(fd);
        reconcile_memory_file(tx, &fd, src, from_md, now)?;
        return Ok(Some(from_md.to_string()));
    }
    if from_raw_before != Some(from_md) {
        let _ = atomic_write_file(root, from_rel, from_md)?;
        return Ok(Some(from_md.to_string()));
    }
    Ok(from_raw_before.map(str::to_string))
}

fn move_party_memories_tx(
    tx: &mut W<'_>,
    guard: &mut FileRollbackGuard,
    params: MoveParams<'_>,
) -> ApiResult<MoveOutcome> {
    let target = determine_target_placement(
        tx,
        params.ws,
        params.from_party_id,
        params.into_party_id,
        params.confirmed,
        params.self_sweep_proof,
    )?;
    if target.blocked_unconfirmed_me {
        tracing::warn!(
            ws = params.ws,
            from = params.from_party_id,
            into = params.into_party_id,
            "refusing to relocate party memories on unconfirmed merge targeting verified primary owner me party"
        );
        return Ok(MoveOutcome::default());
    }
    if target.warn_unverified_into {
        tracing::warn!(
            ws = params.ws,
            from = params.from_party_id,
            into = params.into_party_id,
            "merge target has user_id without structural me proof; keeping entries in people/<into>.md without elevating trust"
        );
    }

    let mut outcome = MoveOutcome::default();
    let entries =
        MemoryEntries(tx).list_non_deleted_by_subject(params.ws, "party", params.from_party_id)?;
    let mut by_source: BTreeMap<String, Vec<MemoryEntryRow>> = BTreeMap::new();
    for entry in entries {
        if let Some(sf) = params.source_filter
            && entry.source_id != sf
        {
            continue;
        }
        if let Some(id_filter) = params.entry_id_filter
            && !id_filter.contains(&entry.id)
        {
            continue;
        }
        by_source
            .entry(entry.source_id.clone())
            .or_default()
            .push(entry);
    }

    let is_self_sweep = params.self_sweep_proof.is_some();
    let reason = move_reason(is_self_sweep);

    for (source_id, source_entries) in by_source {
        let Some(src) = Documents(tx).source(&source_id)? else {
            tracing::warn!(
                ws = params.ws,
                source_id = %source_id,
                "skipping party memory entries referencing missing source"
            );
            continue;
        };
        let Some(root) = actionable_memory_folder_root(params.ws, &src) else {
            tracing::warn!(
                ws = params.ws,
                source_id = %src.id,
                source_ws = %src.workspace_id,
                role = ?src.role,
                kind = %src.kind,
                paused = src.paused,
                "skipping non-actionable memory source during party memory relocation"
            );
            continue;
        };
        // `force_direct` only unlocks `WriteMode::Propose` for an explicitly approved proposal;
        // `WriteMode::ReadOnly` is never bypassed.
        if src.write_mode == WriteMode::ReadOnly {
            for e in source_entries {
                outcome.moved.read_only_skipped.push(SkippedReadOnlyEntry {
                    source_id: src.id.clone(),
                    rel_path: e.rel_path,
                    entry_id: e.id,
                });
                metrics::counter!(
                    "steve_memory_party_moves_total",
                    "mode" => "read_only",
                    "result" => "skipped"
                )
                .increment(1);
            }
            continue;
        }

        if src.write_mode == WriteMode::Propose && !params.force_direct {
            let mut parsed_cache = HashMap::new();
            let mut non_empty_entries = Vec::with_capacity(source_entries.len());
            for e in source_entries {
                let prose = read_entry_prose(tx, &src, &mut parsed_cache, &e)?;
                if prose.trim().is_empty() {
                    tracing::warn!(
                        ws = params.ws,
                        source_id = %src.id,
                        rel_path = %e.rel_path,
                        entry_id = %e.id,
                        "skipping party memory entry with empty prose when staging proposal"
                    );
                    continue;
                }
                non_empty_entries.push((e, prose));
            }
            if non_empty_entries.is_empty() {
                continue;
            }
            let mut sorted_ids: Vec<String> = non_empty_entries
                .iter()
                .map(|(e, _)| e.id.clone())
                .collect();
            sorted_ids.sort();
            if existing_party_move_proposal_covers(
                tx,
                &params,
                reason,
                &src.id,
                &target,
                &sorted_ids,
            )? {
                continue;
            }
            let mut before_lines = Vec::new();
            let mut after_lines = Vec::new();
            for (e, prose) in &non_empty_entries {
                before_lines.push(format!("{} :: - {}", e.rel_path, prose.trim()));
                after_lines.push(format!("{} :: - {}", target.rel_path, prose.trim()));
            }
            let before_summary = before_lines.join("\n");
            let diff_preview = make_diff_preview(&before_summary, &after_lines.join("\n"));
            let proposal = ProposedPartyMove {
                version: 1,
                kind: if is_self_sweep {
                    ProposedMoveKind::SelfPartySweep
                } else {
                    ProposedMoveKind::Merge
                },
                workspace_id: params.ws.to_string(),
                source_id: src.id.clone(),
                from_party_id: params.from_party_id.to_string(),
                into_party_id: params.into_party_id.to_string(),
                target_subject_type: target.subject_type.clone(),
                target_subject_id: target.subject_id.clone(),
                target_rel_path: target.rel_path.clone(),
                merge_id: params.merge_id.map(str::to_string),
                reattribute: target.reattribute,
                proof: params.self_sweep_proof,
                entry_ids: sorted_ids,
            };
            let after_payload = serde_json::to_string(&proposal)?;
            let first_heading = non_empty_entries
                .first()
                .map(|(e, _)| e.heading_path.as_str())
                .unwrap_or("");
            let rev = MemoryRevisions(tx).insert(&NewMemoryRevision {
                workspace_id: params.ws,
                source_id: &src.id,
                rel_path: &target.rel_path,
                entry_id: non_empty_entries.first().map(|(e, _)| e.id.as_str()),
                op: RevisionOp::Update,
                write_mode: WriteMode::Propose,
                status: RevisionStatus::Proposed,
                heading_path: first_heading,
                before_block: &before_summary,
                after_block: &after_payload,
                diff_preview: &diff_preview,
                reason,
                origin_class: if target.reattribute {
                    OriginClass::OwnerReattributed.code()
                } else {
                    OriginClass::OwnerExplicit.code()
                },
                actor: params.actor,
                now: params.now,
                applied_at: None,
            })?;
            outcome.moved.proposed_revision_ids.push(rev.id);
            metrics::counter!(
                "steve_memory_party_moves_total",
                "mode" => "propose",
                "result" => "proposed"
            )
            .increment(1);
            continue;
        }

        // DirectWrite (or approved Propose revision execution). Group by each entry's actual
        // `rel_path` so custom non-canonical paths and `from_rel == into_rel` update and restore
        // accurately with one snapshot record per `(source_id, from_rel)`.
        let into_rel = target.rel_path.clone();
        let mut by_rel_path: BTreeMap<String, Vec<MemoryEntryRow>> = BTreeMap::new();
        for entry in source_entries {
            by_rel_path
                .entry(entry.rel_path.clone())
                .or_default()
                .push(entry);
        }

        // Check whether target already has an active Overview in this source.
        let mut target_has_overview = MemoryEntries(tx)
            .list_by_subject(params.ws, &target.subject_type, &target.subject_id)?
            .into_iter()
            .any(|e| e.source_id == src.id && e.kind == MemoryKind::Overview);

        for (from_rel, rel_entries) in by_rel_path {
            let same_file = from_rel == into_rel;
            let mut parsed_cache = HashMap::new();
            let mut prepared = Vec::with_capacity(rel_entries.len());
            for entry in rel_entries {
                let prose = read_entry_prose(tx, &src, &mut parsed_cache, &entry)?;
                if prose.trim().is_empty() {
                    tracing::warn!(
                        ws = params.ws,
                        source_id = %src.id,
                        rel_path = %entry.rel_path,
                        entry_id = %entry.id,
                        "skipping party memory entry with empty prose to avoid writing an empty bullet"
                    );
                    continue;
                }
                let record = entry_record_from_row(&entry, prose.clone());
                prepared.push((entry, prose, record));
            }
            if prepared.is_empty() {
                continue;
            }

            guard.snapshot(&root, &from_rel)?;
            if !same_file {
                guard.snapshot(&root, &into_rel)?;
            }

            let from_raw_before = read_memory_file_from_disk(&src, &from_rel)?;
            let into_raw_before = if same_file {
                from_raw_before.clone()
            } else {
                read_memory_file_from_disk(&src, &into_rel)?
            };
            let mut from_md = from_raw_before.clone().unwrap_or_default();
            let mut into_md = if same_file {
                String::new()
            } else {
                into_raw_before.clone().unwrap_or_default()
            };
            let mut same_file_modified = false;

            let mut moved_entries = Vec::new();
            let mut deduped = Vec::new();
            let mut dropped_overviews = Vec::new();
            let mut before_diff_lines = Vec::new();
            let mut after_diff_lines = Vec::new();

            for (entry, prose, mut record) in prepared {
                before_diff_lines.push(prose.clone());

                if entry.kind == MemoryKind::Overview && target_has_overview {
                    if !from_md.is_empty() {
                        let (next_from, removed) =
                            render_remove_entry_block(&from_rel, &from_md, &entry);
                        from_md = next_from;
                        same_file_modified |= removed;
                    }
                    let archived_anchor = format!("dropped_overview_{}_{}", entry.id, params.now);
                    MemoryEntries(tx).mark_deleted_and_archive_anchor(
                        &entry.id,
                        &archived_anchor,
                        params.now,
                    )?;
                    crate::index::remove(tx, "memory_entry", &entry.id)?;
                    tx.memory_index().remove_all(params.ws, &entry.id)?;
                    dropped_overviews.push(DroppedOverviewRecord { entry: record });
                    continue;
                }

                if entry.kind != MemoryKind::Overview
                    && let Some(dup) = find_duplicate_active_entry(
                        tx,
                        params.ws,
                        &target.subject_type,
                        &target.subject_id,
                        &prose,
                    )?
                    && dup.id != entry.id
                {
                    if !from_md.is_empty() {
                        let (next_from, removed) =
                            render_remove_entry_block(&from_rel, &from_md, &entry);
                        from_md = next_from;
                        same_file_modified |= removed;
                    }
                    let target_prev_episode_count = dup.episode_count;
                    let target_prev_confidence_tier = dup.confidence_tier;
                    let mut added_target_episode_keys = Vec::new();
                    let source_evs = MemoryEvidences(tx).list_for_entry(&entry.id)?;
                    if source_evs.is_empty() {
                        let fallback_ep = format!("dedup:{}:{}", params.from_party_id, entry.id);
                        if MemoryEvidences(tx).add(&NewMemoryEvidence {
                            workspace_id: params.ws,
                            entry_id: &dup.id,
                            origin_kind: if is_self_sweep {
                                EVIDENCE_ORIGIN_SELF_PARTY_SWEEP
                            } else {
                                EVIDENCE_ORIGIN_PARTY_MERGE
                            },
                            origin_id: params.merge_id.unwrap_or(params.from_party_id),
                            origin_label: &target.doc_title,
                            episode_key: &fallback_ep,
                            quote_hash: &entry.content_sha256,
                            rationale: reason,
                            source_tier: entry.source_tier,
                            now: params.now,
                        })? {
                            added_target_episode_keys.push(fallback_ep);
                        }
                    } else {
                        for ev in source_evs {
                            if MemoryEvidences(tx).add(&NewMemoryEvidence {
                                workspace_id: params.ws,
                                entry_id: &dup.id,
                                origin_kind: &ev.origin_kind,
                                origin_id: &ev.origin_id,
                                origin_label: &ev.origin_label,
                                episode_key: &ev.episode_key,
                                quote_hash: &ev.quote_hash,
                                rationale: &ev.rationale,
                                source_tier: ev.source_tier,
                                now: params.now,
                            })? {
                                added_target_episode_keys.push(ev.episode_key);
                            }
                        }
                    }
                    let new_ep_count = MemoryEvidences(tx)
                        .distinct_episode_count(&dup.id)?
                        .max(dup.episode_count);
                    let new_conf = compute_confidence(&crate::policy::ConfidenceInput {
                        origin_class: dup.origin_class,
                        source_tier: dup.source_tier,
                        episode_count: new_ep_count,
                        correction_count: dup.correction_count,
                        has_conflict: dup.has_conflict,
                        is_explicit_rule: dup.origin_class == OriginClass::OwnerExplicit,
                        promote_min_episodes: PROMOTE_MIN_EPISODES,
                    });
                    MemoryEntries(tx).bump_episode(&dup.id, new_ep_count, new_conf, params.now)?;

                    let archived_anchor = format!("dedup_merged_{}_{}", entry.id, params.now);
                    MemoryEntries(tx).mark_deleted_and_archive_anchor(
                        &entry.id,
                        &archived_anchor,
                        params.now,
                    )?;
                    crate::index::remove(tx, "memory_entry", &entry.id)?;
                    tx.memory_index().remove_all(params.ws, &entry.id)?;
                    deduped.push(DedupedEntryRecord {
                        entry: record,
                        target_entry_id: dup.id,
                        target_prev_episode_count,
                        target_prev_confidence_tier,
                        added_target_episode_keys,
                    });
                    continue;
                }

                // Standard relocation keeping `entry.id` unchanged so existing evidence/links survive.
                if entry.kind == MemoryKind::Overview {
                    target_has_overview = true;
                }
                let heading = heading_for_kind(entry.kind);
                if same_file {
                    let already_present = !from_md.is_empty()
                        && find_parsed_block(&parse_memory_file(&into_rel, &from_md), &entry)
                            .is_some();
                    if !already_present {
                        from_md = render_append_block(
                            if from_md.trim().is_empty() {
                                None
                            } else {
                                Some(&from_md)
                            },
                            &target.doc_title,
                            &target.subject_type,
                            &target.subject_id,
                            src.level,
                            &src.visibility,
                            heading,
                            &prose,
                        );
                        same_file_modified = true;
                    }
                } else {
                    if !from_md.is_empty() {
                        let (next_from, _) = render_remove_entry_block(&from_rel, &from_md, &entry);
                        from_md = next_from;
                    }
                    // Always append under the canonical section heading for `entry.kind` so nested
                    // `Heading > Sub` paths do not become literal `## Heading > Sub` headings.
                    into_md = render_append_block(
                        if into_md.trim().is_empty() {
                            None
                        } else {
                            Some(&into_md)
                        },
                        &target.doc_title,
                        &target.subject_type,
                        &target.subject_id,
                        src.level,
                        &src.visibility,
                        heading,
                        &prose,
                    );
                }
                after_diff_lines.push(prose.clone());
                record.reattributed = target.reattribute;
                moved_entries.push((entry, record));
            }

            let mut into_raw_after = into_raw_before.clone();
            let finalized_records = if same_file {
                if !moved_entries.is_empty() {
                    if let Some(updated_fm) = rewrite_front_matter_subject(
                        &from_md,
                        "party",
                        params.from_party_id,
                        &target.subject_type,
                        &target.subject_id,
                    ) {
                        from_md = updated_fm;
                        same_file_modified = true;
                    }
                    let into_doc = if same_file_modified || from_raw_before.is_none() {
                        let (into_size, into_mtime) =
                            atomic_write_file(&root, &into_rel, &from_md)?;
                        ensure_active_doc(
                            tx,
                            ActiveDocSpec {
                                ws: params.ws,
                                src_id: &src.id,
                                rel_path: &into_rel,
                                title: &target.doc_title,
                                size: into_size,
                                mtime: into_mtime,
                                actor: params.actor,
                                now: params.now,
                            },
                        )?
                    } else if let Some(existing_doc) =
                        Documents(tx).doc_by_ref(&src.id, &into_rel)?
                        && existing_doc.status == "active"
                    {
                        existing_doc
                    } else {
                        let (into_size, into_mtime) =
                            atomic_write_file(&root, &into_rel, &from_md)?;
                        ensure_active_doc(
                            tx,
                            ActiveDocSpec {
                                ws: params.ws,
                                src_id: &src.id,
                                rel_path: &into_rel,
                                title: &target.doc_title,
                                size: into_size,
                                mtime: into_mtime,
                                actor: params.actor,
                                now: params.now,
                            },
                        )?
                    };
                    let finalized = apply_relocated_entries_tx(
                        tx,
                        &params,
                        &target,
                        &into_rel,
                        &into_doc,
                        is_self_sweep,
                        reason,
                        moved_entries,
                        &mut outcome.prior_entries_audit,
                    )?;
                    reconcile_memory_file(tx, &into_doc, &src, &from_md, params.now)?;
                    into_raw_after = Some(from_md.clone());
                    finalized
                } else {
                    into_raw_after = finalize_source_file_after_removal_tx(
                        tx,
                        &root,
                        &src,
                        &from_rel,
                        from_raw_before.as_deref(),
                        &from_md,
                        params.now,
                    )?;
                    Vec::new()
                }
            } else {
                let finalized = if !moved_entries.is_empty() {
                    let (into_size, into_mtime) = atomic_write_file(&root, &into_rel, &into_md)?;
                    let into_doc = ensure_active_doc(
                        tx,
                        ActiveDocSpec {
                            ws: params.ws,
                            src_id: &src.id,
                            rel_path: &into_rel,
                            title: &target.doc_title,
                            size: into_size,
                            mtime: into_mtime,
                            actor: params.actor,
                            now: params.now,
                        },
                    )?;
                    let finalized = apply_relocated_entries_tx(
                        tx,
                        &params,
                        &target,
                        &into_rel,
                        &into_doc,
                        is_self_sweep,
                        reason,
                        moved_entries,
                        &mut outcome.prior_entries_audit,
                    )?;
                    // Reconcile into_doc once all relocated rows sit on `into_rel` with matching hashes.
                    reconcile_memory_file(tx, &into_doc, &src, &into_md, params.now)?;
                    into_raw_after = Some(into_md.clone());
                    finalized
                } else {
                    Vec::new()
                };
                let _ = finalize_source_file_after_removal_tx(
                    tx,
                    &root,
                    &src,
                    &from_rel,
                    from_raw_before.as_deref(),
                    &from_md,
                    params.now,
                )?;
                finalized
            };

            if !params.force_direct
                && (!finalized_records.is_empty()
                    || !deduped.is_empty()
                    || !dropped_overviews.is_empty())
            {
                let diff =
                    make_diff_preview(&before_diff_lines.join("\n"), &after_diff_lines.join("\n"));
                let _ = MemoryRevisions(tx).insert(&NewMemoryRevision {
                    workspace_id: params.ws,
                    source_id: &src.id,
                    rel_path: &into_rel,
                    entry_id: finalized_records.first().map(|r| r.entry_id.as_str()),
                    op: RevisionOp::Update,
                    write_mode: src.write_mode,
                    status: RevisionStatus::Applied,
                    heading_path: finalized_records
                        .first()
                        .map(|r| r.prev_heading_path.as_str())
                        .unwrap_or(""),
                    before_block: &from_rel,
                    after_block: &into_rel,
                    diff_preview: &diff,
                    reason,
                    origin_class: if target.reattribute {
                        OriginClass::OwnerReattributed.code()
                    } else {
                        finalized_records
                            .first()
                            .map(|r| r.prev_origin_class.code())
                            .unwrap_or(OriginClass::OwnerExplicit.code())
                    },
                    actor: params.actor,
                    now: params.now,
                    applied_at: Some(params.now),
                })?;
            }

            metrics::counter!(
                "steve_memory_party_moves_total",
                "mode" => "direct_write",
                "result" => "moved"
            )
            .increment(finalized_records.len() as u64);

            outcome.moved.sources.push(MovedSourceFile {
                source_id: src.id.clone(),
                from_rel_path: from_rel,
                into_rel_path: into_rel.clone(),
                from_raw_before,
                into_raw_before,
                into_raw_after,
                entries: finalized_records,
                deduped,
                dropped_overviews,
            });
        }
    }

    // Relocate workspace-wide pending observations and rejection tombstones when moving ALL sources,
    // unless `target.reattribute` is true and live entries remain deferred behind `Propose` or
    // `ReadOnly` sources (or all actionable folder sources in the workspace are `ReadOnly`).
    if params.source_filter.is_none() && params.entry_id_filter.is_none() {
        let defer_reattribution = if target.reattribute {
            if !outcome.moved.proposed_revision_ids.is_empty()
                || !outcome.moved.read_only_skipped.is_empty()
            {
                true
            } else {
                let actionable_sources = load_actionable_memory_sources(tx, params.ws)?;
                me_reattribution_blocked_by_sources(
                    tx,
                    params.ws,
                    params.from_party_id,
                    &actionable_sources,
                )? || has_open_party_move_proposal(
                    tx,
                    params.ws,
                    params.from_party_id,
                    &target.subject_type,
                    &target.subject_id,
                    reason,
                )?
            }
        } else {
            false
        };
        if defer_reattribution {
            tracing::debug!(
                ws = params.ws,
                from = params.from_party_id,
                "deferring observation and tombstone reattribution until memory entries land in me.md"
            );
        } else {
            relocate_observations_and_tombstones_tx(
                tx,
                params.ws,
                params.from_party_id,
                &target,
                params.now,
                &mut outcome.moved,
            )?;
        }
    }

    Ok(outcome)
}

fn append_restored_entry_block(buf: String, doc_title: &str, rec: &MovedEntryRecord) -> String {
    render_append_block(
        if buf.trim().is_empty() {
            None
        } else {
            Some(&buf)
        },
        doc_title,
        &rec.prev_subject_type,
        &rec.prev_subject_id,
        rec.prev_level,
        &rec.prev_visibility,
        heading_for_kind(rec.kind),
        &rec.block_text,
    )
}

fn recompute_dedup_targets_after_split_tx(
    tx: &mut W<'_>,
    affected_targets: &[String],
    now: i64,
) -> ApiResult<()> {
    for target_id in affected_targets {
        let Some(target_row) = MemoryEntries(tx).get(target_id)? else {
            continue;
        };
        if target_row.status == EntryStatus::Deleted {
            continue;
        }
        let ep_count = MemoryEvidences(tx)
            .distinct_episode_count(target_id)?
            .max(1);
        let recomputed = compute_confidence(&crate::policy::ConfidenceInput {
            origin_class: target_row.origin_class,
            source_tier: target_row.source_tier,
            episode_count: ep_count,
            correction_count: target_row.correction_count,
            has_conflict: target_row.has_conflict,
            is_explicit_rule: target_row.origin_class == OriginClass::OwnerExplicit,
            promote_min_episodes: PROMOTE_MIN_EPISODES,
        });
        let final_conf = if !target_row.has_conflict
            && (matches!(
                target_row.origin_class,
                OriginClass::OwnerFile | OriginClass::OwnerEdited
            ) || target_row.confidence_tier == ConfidenceTier::Verified)
        {
            ConfidenceTier::Verified
        } else {
            recomputed
        };
        MemoryEntries(tx).bump_episode(target_id, ep_count, final_conf, now)?;
    }
    Ok(())
}

fn restore_moved_memory_tx(
    tx: &mut W<'_>,
    guard: &mut FileRollbackGuard,
    ctx: &SplitContext<'_>,
    moved: &MovedMemory,
) -> ApiResult<()> {
    // Dismiss any still-pending `Propose`-mode move revisions created for this merge.
    for rev_id in &moved.proposed_revision_ids {
        if let Some(rev) = MemoryRevisions(tx).get(rev_id)?
            && rev.workspace_id == ctx.ws
            && rev.status == RevisionStatus::Proposed
        {
            MemoryRevisions(tx).set_status(
                &rev.id,
                RevisionStatus::Dismissed,
                None,
                Some(ctx.now),
            )?;
            crate::state::emit_change(tx, ctx.ws, &rev.id);
        }
    }

    for src_file in moved.sources.iter().rev() {
        let Some(src) = Documents(tx).source(&src_file.source_id)? else {
            tracing::warn!(
                ws = ctx.ws,
                source_id = %src_file.source_id,
                "skipping split restore for deleted memory source"
            );
            continue;
        };
        if src.workspace_id != ctx.ws || src.role != SourceRole::Memory || src.kind != "folder" {
            return Err(ApiError::conflict(steve_i18n::t!(
                "knowledge.proposal.file_changed"
            )));
        }
        if src.write_mode == WriteMode::ReadOnly || src.paused {
            return Err(ApiError::conflict(steve_i18n::t!(
                "knowledge.proposal.file_changed"
            )));
        }
        let Some(root) = folder_root(&src) else {
            return Err(ApiError::conflict(steve_i18n::t!(
                "knowledge.proposal.file_changed"
            )));
        };

        let same_file = src_file.from_rel_path == src_file.into_rel_path;
        guard.snapshot(&root, &src_file.from_rel_path)?;
        if !same_file {
            guard.snapshot(&root, &src_file.into_rel_path)?;
        }

        let from_doc_title = Contacts::new(tx)
            .party(ctx.from)?
            .map(|p| p.name)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| folder::default_title(&src_file.from_rel_path));

        let cur_into = read_memory_file_from_disk(&src, &src_file.into_rel_path)?;
        let (from_next_raw, into_next_raw) = if same_file {
            let next_same = if cur_into.as_deref() == src_file.into_raw_after.as_deref() {
                src_file.from_raw_before.clone().unwrap_or_default()
            } else {
                match cur_into.as_deref() {
                    None => src_file.from_raw_before.clone().unwrap_or_default(),
                    Some(raw) => {
                        let mut s = raw.to_string();
                        if let (Some(before_raw), Some(after_raw)) = (
                            src_file.from_raw_before.as_deref(),
                            src_file.into_raw_after.as_deref(),
                        ) {
                            let (before_fm, _) =
                                crate::extract_text::split_front_matter(before_raw);
                            let (after_fm, _) = crate::extract_text::split_front_matter(after_raw);
                            if let (Some(bt), Some(bi), Some(at), Some(ai)) = (
                                before_fm.subject_type.as_deref(),
                                before_fm.subject_id.as_deref(),
                                after_fm.subject_type.as_deref(),
                                after_fm.subject_id.as_deref(),
                            ) && let Some(restored_fm) =
                                rewrite_front_matter_subject(&s, at, ai, bt, bi)
                            {
                                s = restored_fm;
                            }
                        }
                        let existing_blocks = parse_memory_file(&src_file.from_rel_path, &s);
                        let mut present_texts: HashSet<String> = existing_blocks
                            .blocks
                            .into_iter()
                            .map(|b| b.text.trim().to_string())
                            .collect();
                        for rec in &src_file.entries {
                            if present_texts.insert(rec.block_text.trim().to_string()) {
                                s = append_restored_entry_block(s, &from_doc_title, rec);
                            }
                        }
                        for d in &src_file.deduped {
                            s = append_restored_entry_block(s, &from_doc_title, &d.entry);
                        }
                        for ov in &src_file.dropped_overviews {
                            s = append_restored_entry_block(s, &from_doc_title, &ov.entry);
                        }
                        s
                    }
                }
            };
            (next_same, None)
        } else {
            // Restore or clean target file (`into_rel_path`).
            let into_next = if cur_into.as_deref() == src_file.into_raw_after.as_deref() {
                // Target file was not edited after merge -> restore exact pre-merge bytes.
                src_file.into_raw_before.clone()
            } else if let Some(ref existing_into) = cur_into {
                // Owner edited target file after merge -> surgically remove live moved blocks still residing here.
                let mut edited = existing_into.clone();
                for rec in &src_file.entries {
                    if let Some(live) = MemoryEntries(tx).get(&rec.entry_id)?
                        && live.status != EntryStatus::Deleted
                        && live.rel_path == src_file.into_rel_path
                    {
                        let (next, _) =
                            render_remove_entry_block(&src_file.into_rel_path, &edited, &live);
                        edited = next;
                    }
                }
                if parse_memory_file(&src_file.into_rel_path, &edited)
                    .blocks
                    .is_empty()
                    && src_file.into_raw_before.is_none()
                {
                    None
                } else {
                    Some(edited)
                }
            } else {
                // Target file was deleted completely after merge; do not recreate a 0-byte file.
                None
            };

            // Restore source file (`from_rel_path`), preferring byte-exact snapshot when unmodified.
            let cur_from = read_memory_file_from_disk(&src, &src_file.from_rel_path)?;
            let from_next = match cur_from {
                None => src_file.from_raw_before.clone().unwrap_or_default(),
                Some(ref s)
                    if parse_memory_file(&src_file.from_rel_path, s)
                        .blocks
                        .is_empty() =>
                {
                    src_file.from_raw_before.clone().unwrap_or_default()
                }
                Some(mut s) => {
                    for rec in &src_file.entries {
                        s = append_restored_entry_block(s, &from_doc_title, rec);
                    }
                    for d in &src_file.deduped {
                        s = append_restored_entry_block(s, &from_doc_title, &d.entry);
                    }
                    for ov in &src_file.dropped_overviews {
                        s = append_restored_entry_block(s, &from_doc_title, &ov.entry);
                    }
                    s
                }
            };
            (from_next, into_next)
        };

        // Ensure `from_doc` is active in `kb_docs` BEFORE calling `relocate_entry`.
        let from_doc = if !from_next_raw.is_empty() {
            let (fsize, fmtime) =
                atomic_write_file(&root, &src_file.from_rel_path, &from_next_raw)?;
            Some(ensure_active_doc(
                tx,
                ActiveDocSpec {
                    ws: ctx.ws,
                    src_id: &src.id,
                    rel_path: &src_file.from_rel_path,
                    title: &from_doc_title,
                    size: fsize,
                    mtime: fmtime,
                    actor: ctx.actor,
                    now: ctx.now,
                },
            )?)
        } else {
            None
        };

        let mut all_restored_ids = Vec::new();
        for (idx, rec) in src_file.entries.iter().enumerate() {
            let temp_anchor = format!("split_{}_{}", rec.entry_id, idx);
            restore_entry_record(
                tx,
                rec,
                from_doc.as_ref().map(|d| d.id.as_str()),
                &temp_anchor,
                ctx.now,
            )?;
            if let Some(ref ep_key) = rec.added_evidence_episode_key {
                MemoryEvidences(tx).delete_by_episode(&rec.entry_id, ep_key)?;
            }
            all_restored_ids.push((rec.entry_id.clone(), rec.block_text.clone()));
        }

        let mut affected_dedup_targets = Vec::new();
        let mut seen_dedup_targets = HashSet::new();
        for (idx, d) in src_file.deduped.iter().enumerate().rev() {
            for ep_key in &d.added_target_episode_keys {
                MemoryEvidences(tx).delete_by_episode(&d.target_entry_id, ep_key)?;
            }
            if seen_dedup_targets.insert(d.target_entry_id.clone()) {
                affected_dedup_targets.push(d.target_entry_id.clone());
            }
            let temp_anchor = format!("split_dedup_{}_{}", d.entry.entry_id, idx);
            restore_entry_record(
                tx,
                &d.entry,
                from_doc.as_ref().map(|doc| doc.id.as_str()),
                &temp_anchor,
                ctx.now,
            )?;
            all_restored_ids.push((d.entry.entry_id.clone(), d.entry.block_text.clone()));
        }
        recompute_dedup_targets_after_split_tx(tx, &affected_dedup_targets, ctx.now)?;

        for (idx, ov) in src_file.dropped_overviews.iter().enumerate() {
            let temp_anchor = format!("split_ov_{}_{}", ov.entry.entry_id, idx);
            restore_entry_record(
                tx,
                &ov.entry,
                from_doc.as_ref().map(|doc| doc.id.as_str()),
                &temp_anchor,
                ctx.now,
            )?;
            all_restored_ids.push((ov.entry.entry_id.clone(), ov.entry.block_text.clone()));
        }

        if let Some(fd) = from_doc {
            reconcile_memory_file(tx, &fd, &src, &from_next_raw, ctx.now)?;
            // Ensure `index_memory_entry_chunk` is up to date even if any restored entry lacked a parsed block.
            for (eid, prose) in &all_restored_ids {
                if let Some(row) = MemoryEntries(tx).get(eid)?
                    && Chunks(tx)
                        .disclosure(ctx.ws, "memory_entry", eid, 0)?
                        .is_none()
                    && !prose.trim().is_empty()
                {
                    index_memory_entry_chunk(tx, &row, &src, &fd.title, &fd.r#ref, prose, ctx.now)?;
                }
            }
        } else if same_file {
            let any_remaining = MemoryEntries(tx)
                .by_source_path(&src.id, &src_file.from_rel_path)?
                .into_iter()
                .any(|e| e.status != EntryStatus::Deleted);
            if !any_remaining {
                remove_memory_file_if_exists(&root, &src_file.from_rel_path)?;
                if let Some(fd) = Documents(tx).doc_by_ref(&src.id, &src_file.from_rel_path)? {
                    MemoryEntries(tx).detach_deleted_from_doc(&fd.id)?;
                    Documents(tx).delete_doc_row(&fd.id)?;
                }
            }
        }

        if !same_file {
            match into_next_raw {
                None => {
                    let any_remaining = MemoryEntries(tx)
                        .by_source_path(&src.id, &src_file.into_rel_path)?
                        .into_iter()
                        .any(|e| e.status != EntryStatus::Deleted);
                    if !any_remaining {
                        remove_memory_file_if_exists(&root, &src_file.into_rel_path)?;
                        if let Some(id_doc) =
                            Documents(tx).doc_by_ref(&src.id, &src_file.into_rel_path)?
                        {
                            MemoryEntries(tx).detach_deleted_from_doc(&id_doc.id)?;
                            Documents(tx).delete_doc_row(&id_doc.id)?;
                        }
                    }
                }
                Some(ref next_md) if cur_into.as_ref() != Some(next_md) => {
                    let (isize, imtime) =
                        atomic_write_file(&root, &src_file.into_rel_path, next_md)?;
                    if let Some(id_doc) =
                        Documents(tx).doc_by_ref(&src.id, &src_file.into_rel_path)?
                    {
                        Documents(tx).set_doc_seen(&id_doc.id, isize, imtime, ctx.now)?;
                        let id_doc = Documents(tx).doc(&id_doc.id)?.unwrap_or(id_doc);
                        reconcile_memory_file(tx, &id_doc, &src, next_md, ctx.now)?;
                    }
                }
                Some(_) => {}
            }
        }
    }

    for obs in moved.observations.iter().rev() {
        let _ = Observations(tx).relocate(
            &obs.id,
            &obs.prev_subject_type,
            &obs.prev_subject_id,
            &obs.prev_target_rel_path,
            obs.prev_source_tier,
            obs.prev_origin_class,
            ctx.now,
        )?;
    }
    for rej in moved.rejected_patterns.iter().rev() {
        let _ =
            RejectedPatterns(tx).relocate(&rej.id, &rej.prev_subject_type, &rej.prev_subject_id)?;
    }

    Ok(())
}

fn restore_entry_record(
    tx: &mut W<'_>,
    rec: &MovedEntryRecord,
    doc_id: Option<&str>,
    temp_anchor: &str,
    now: i64,
) -> ApiResult<()> {
    MemoryEntries(tx).relocate_entry(
        &rec.entry_id,
        &RelocateEntry {
            rel_path: &rec.prev_rel_path,
            doc_id,
            block_anchor: temp_anchor,
            obsidian_id: rec.prev_obsidian_id.as_deref(),
            heading_path: &rec.prev_heading_path,
            line_start: rec.prev_line_start,
            line_end: rec.prev_line_end,
            subject_type: &rec.prev_subject_type,
            subject_id: &rec.prev_subject_id,
            source_tier: rec.prev_source_tier,
            origin_class: rec.prev_origin_class,
            confidence_tier: rec.prev_confidence_tier,
            episode_count: rec.prev_episode_count,
            correction_count: rec.prev_correction_count,
            has_conflict: rec.prev_has_conflict,
            level: rec.prev_level,
            visibility: &rec.prev_visibility,
            status: rec.prev_status,
            verified_at: rec.prev_verified_at,
            now,
        },
    )?;
    Ok(())
}

/// Applies an accepted `Propose`-mode party memory move or verified owner self-party revision.
pub fn apply_proposed_party_move(
    tx: &mut W<'_>,
    ws: &str,
    rev: &steve_store::knowledge::MemoryRevisionRow,
    actor: &str,
    now: i64,
) -> ApiResult<steve_store::knowledge::MemoryRevisionRow> {
    if rev.workspace_id != ws {
        return Err(ApiError::not_found("revision"));
    }
    if rev.status != RevisionStatus::Proposed {
        return Err(ApiError::conflict(steve_i18n::t!(
            "knowledge.proposal.already_handled"
        )));
    }
    let conflict = || ApiError::conflict(steve_i18n::t!("knowledge.proposal.file_changed"));
    let proposal: ProposedPartyMove =
        serde_json::from_str(&rev.after_block).map_err(|_| conflict())?;
    if proposal.workspace_id != ws {
        return Err(ApiError::not_found("revision"));
    }
    if proposal.source_id != rev.source_id {
        return Err(conflict());
    }
    let expected_reason = move_reason(proposal.kind == ProposedMoveKind::SelfPartySweep);
    if rev.reason != expected_reason {
        return Err(conflict());
    }
    let src = Documents(tx)
        .source(&proposal.source_id)?
        .ok_or_else(conflict)?;
    if actionable_memory_folder_root(ws, &src).is_none() || src.write_mode == WriteMode::ReadOnly {
        return Err(conflict());
    }

    let (confirmed, live_self_proof) = match proposal.kind {
        ProposedMoveKind::Merge => {
            let from_party = Contacts::new(tx)
                .party(&proposal.from_party_id)?
                .ok_or_else(conflict)?;
            if from_party.workspace_id != ws
                || from_party.status != "merged"
                || from_party.merged_into.as_deref() != Some(proposal.into_party_id.as_str())
            {
                return Err(conflict());
            }
            let confirmed = if let Some(mid) = proposal.merge_id.as_deref() {
                let merge_row = ContactMerges(tx)
                    .get_strict::<steve_modules::contacts::merge::Moved>(mid)?
                    .ok_or_else(conflict)?;
                if merge_row.workspace_id != ws
                    || merge_row.split.is_some()
                    || merge_row.from_id != proposal.from_party_id
                    || merge_row.into_id != proposal.into_party_id
                {
                    return Err(conflict());
                }
                merge_row.moved.confirmed
            } else {
                // Historical merges lacking a `merges` row may execute from `Propose` mode only
                // for non-`me` targets when the live target is not the verified primary owner `me`.
                if proposal.target_subject_type == "me" {
                    return Err(conflict());
                }
                let owner_res = resolve_primary_owner_me(tx, ws)?;
                if owner_res
                    .verified_primary_me
                    .as_ref()
                    .is_some_and(|(p, _)| p.id == proposal.into_party_id)
                {
                    return Err(conflict());
                }
                false
            };
            if proposal.target_subject_type == "me" {
                let owner_res = resolve_primary_owner_me(tx, ws)?;
                let still_primary_me = owner_res
                    .verified_primary_me
                    .as_ref()
                    .is_some_and(|(p, _)| p.id == proposal.into_party_id);
                if !still_primary_me || !confirmed {
                    return Err(conflict());
                }
            }
            (confirmed, None)
        }
        ProposedMoveKind::SelfPartySweep => {
            if proposal.from_party_id != proposal.into_party_id || proposal.proof.is_none() {
                return Err(conflict());
            }
            let owner_res = resolve_primary_owner_me(tx, ws)?;
            let (me_party, live_proof) = owner_res.verified_primary_me.ok_or_else(conflict)?;
            if me_party.id != proposal.from_party_id {
                return Err(conflict());
            }
            (true, Some(live_proof))
        }
    };

    let target = determine_target_placement(
        tx,
        ws,
        &proposal.from_party_id,
        &proposal.into_party_id,
        confirmed,
        live_self_proof,
    )?;
    if target.blocked_unconfirmed_me
        || target.subject_type != proposal.target_subject_type
        || target.subject_id != proposal.target_subject_id
        || target.rel_path != proposal.target_rel_path
        || target.reattribute != proposal.reattribute
    {
        return Err(conflict());
    }

    let id_filter: HashSet<String> = proposal.entry_ids.into_iter().collect();
    let mut guard = FileRollbackGuard::new();
    let mut outcome = move_party_memories_tx(
        tx,
        &mut guard,
        MoveParams {
            ws,
            from_party_id: &proposal.from_party_id,
            into_party_id: &proposal.into_party_id,
            confirmed,
            merge_id: proposal.merge_id.as_deref(),
            actor,
            now,
            self_sweep_proof: live_self_proof,
            source_filter: Some(&proposal.source_id),
            entry_id_filter: Some(&id_filter),
            force_direct: true,
        },
    )?;
    guard.defer_to_tx(tx);

    MemoryRevisions(tx).set_status(&rev.id, RevisionStatus::Applied, Some(now), None)?;

    // Once the final deferred proposal for this party completes and no live entries with prose
    // remain on `Propose` or `ReadOnly` folder sources, relocate pending observations and tombstones.
    let still_blocked = if target.reattribute {
        let actionable_sources = load_actionable_memory_sources(tx, ws)?;
        me_reattribution_blocked_by_sources(tx, ws, &proposal.from_party_id, &actionable_sources)?
            || has_open_party_move_proposal(
                tx,
                ws,
                &proposal.from_party_id,
                &target.subject_type,
                &target.subject_id,
                expected_reason,
            )?
    } else {
        false
    };
    if !still_blocked {
        relocate_observations_and_tombstones_tx(
            tx,
            ws,
            &proposal.from_party_id,
            &target,
            now,
            &mut outcome.moved,
        )?;
    }

    if proposal.kind == ProposedMoveKind::Merge
        && let Some(ref mid) = proposal.merge_id
        && !outcome.moved.is_empty()
    {
        merge_and_persist_memory_hook(tx, ws, mid, outcome.moved)?;
    }

    if let Some(proof) = live_self_proof
        && !outcome.prior_entries_audit.is_empty()
    {
        tx.audit(
            ws,
            actor,
            AUDIT_SELF_PARTY_REATTRIBUTE,
            &proposal.from_party_id,
            &json!({
                "reason": "self_party_owner",
                "party_id": proposal.from_party_id,
                "proof": proof.code(),
                "entries": outcome.prior_entries_audit,
            }),
        )?;
    }

    tx.audit(
        ws,
        actor,
        "memory_revision.apply_proposed",
        &rev.id,
        &json!({ "rel_path": rev.rel_path, "reason": rev.reason }),
    )?;
    crate::state::emit_change(tx, ws, &rev.id);
    MemoryRevisions(tx)
        .get(&rev.id)?
        .ok_or_else(|| ApiError::not_found("revision"))
}

struct PendingPartyWork {
    merged_hops: Vec<(String, String)>,
    self_sweep: Option<(Party, SelfProof)>,
    unverified_warn_ids: Vec<String>,
    non_primary_member_ids: Vec<String>,
}

fn collect_pending_party_work(r: &mut impl Read, ws: &str) -> ApiResult<PendingPartyWork> {
    let entry_parties = MemoryEntries(r).list_non_deleted_party_subjects(ws)?;
    let obs_parties = Observations(r).list_pending_party_subjects(ws)?;
    let rej_parties = RejectedPatterns(r).list_party_subjects(ws)?;
    let mut party_ids_with_items = HashSet::new();
    party_ids_with_items.extend(entry_parties);
    party_ids_with_items.extend(obs_parties);
    party_ids_with_items.extend(rej_parties);

    let owner_res = resolve_primary_owner_me(r, ws)?;
    let mut unverified_warn_ids = Vec::new();
    for p in &owner_res.unverified_owner_parties {
        if party_ids_with_items.contains(&p.id) {
            unverified_warn_ids.push(p.id.clone());
        }
    }
    let mut non_primary_member_ids = Vec::new();
    for p in &owner_res.non_primary_member_parties {
        if party_ids_with_items.contains(&p.id) {
            non_primary_member_ids.push(p.id.clone());
        }
    }

    // Collect merged parties with items and compute hop distance so leaf hops run first.
    let mut hops_with_depth: Vec<(usize, String, String)> = Vec::new();
    for pid in &party_ids_with_items {
        let Some(p) = Contacts::new(r).party(pid)? else {
            continue;
        };
        if p.workspace_id != ws || p.status != "merged" {
            continue;
        }
        let Some(ref next_id) = p.merged_into else {
            continue;
        };
        if next_id == pid {
            tracing::warn!(
                ws,
                party_id = %pid,
                "kb.sweep: skipping self-loop merged_into reference"
            );
            continue;
        }
        let Some(next) = Contacts::new(r).party(next_id)? else {
            continue;
        };
        if next.workspace_id != ws {
            continue;
        }
        // Depth = hops remaining from `pid` to canonical non-merged root (bounded by
        // `CANONICAL_PARTY_MAX_HOPS` total hops including `pid -> next`).
        let mut depth = 1usize;
        let mut seen = HashSet::from([p.id.clone(), next.id.clone()]);
        let mut cur = next;
        let mut reached_non_merged = false;
        let mut hit_cycle = false;
        for _ in 1..CANONICAL_PARTY_MAX_HOPS {
            if cur.status != "merged" {
                reached_non_merged = true;
                break;
            }
            let Some(ref hop_id) = cur.merged_into else {
                break;
            };
            if !seen.insert(hop_id.clone()) {
                hit_cycle = true;
                break;
            }
            let Some(hop_p) = Contacts::new(r).party(hop_id)? else {
                break;
            };
            if hop_p.workspace_id != ws {
                break;
            }
            depth += 1;
            cur = hop_p;
        }
        if !reached_non_merged && cur.status != "merged" {
            reached_non_merged = true;
        }
        if !reached_non_merged {
            tracing::warn!(
                ws,
                party_id = %pid,
                next_id = %next_id,
                hit_cycle,
                depth,
                "kb.sweep: skipping merged_into chain that does not reach a non-merged target"
            );
            continue;
        }
        hops_with_depth.push((depth, pid.clone(), next_id.clone()));
    }
    // Sort descending by depth (leaf hops first) so multi-hop chains A -> B -> C settle cleanly
    // in topological order, recording each hop on its own `merges` row before continuing.
    hops_with_depth.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let merged_hops: Vec<(String, String)> = hops_with_depth
        .into_iter()
        .map(|(_, from_id, next_id)| (from_id, next_id))
        .collect();

    let self_sweep = owner_res
        .verified_primary_me
        .filter(|(p, _)| party_ids_with_items.contains(&p.id));

    Ok(PendingPartyWork {
        merged_hops,
        self_sweep,
        unverified_warn_ids,
        non_primary_member_ids,
    })
}

fn party_has_actionable_work(
    r: &mut impl Read,
    ws: &str,
    from_id: &str,
    target_subject_type: &str,
    target_subject_id: &str,
    reason: &str,
    sources_cache: &HashMap<String, SourceRow>,
) -> ApiResult<bool> {
    let has_obs_or_rej = !Observations(r)
        .list_pending_for_subject(ws, "party", from_id)?
        .is_empty()
        || !RejectedPatterns(r)
            .list_for_subject(ws, "party", from_id)?
            .is_empty();
    if has_obs_or_rej {
        let obs_deferred = target_subject_type == "me"
            && (me_reattribution_blocked_by_sources(r, ws, from_id, sources_cache)?
                || has_open_party_move_proposal(
                    r,
                    ws,
                    from_id,
                    target_subject_type,
                    target_subject_id,
                    reason,
                )?);
        if !obs_deferred {
            return Ok(true);
        }
    }
    let entries = MemoryEntries(r).list_non_deleted_by_subject(ws, "party", from_id)?;
    if entries.is_empty() {
        return Ok(false);
    }
    let mut by_src: BTreeMap<String, Vec<MemoryEntryRow>> = BTreeMap::new();
    for e in entries {
        by_src.entry(e.source_id.clone()).or_default().push(e);
    }
    let mut proposed_or_dismissed: Option<Vec<ProposedPartyMove>> = None;
    for (src_id, src_entries) in by_src {
        let Some(src) = sources_cache.get(&src_id) else {
            continue;
        };
        if actionable_memory_folder_root(ws, src).is_none() || src.write_mode == WriteMode::ReadOnly
        {
            continue;
        }
        let mut parsed_cache = HashMap::new();
        let mut ids = Vec::with_capacity(src_entries.len());
        for e in src_entries {
            if !read_entry_prose(r, src, &mut parsed_cache, &e)?
                .trim()
                .is_empty()
            {
                if src.write_mode == WriteMode::DirectWrite {
                    return Ok(true);
                }
                ids.push(e.id);
            }
        }
        if ids.is_empty() {
            continue;
        }
        // `WriteMode::Propose`: actionable only if not already proposed or dismissed.
        ids.sort();
        if proposed_or_dismissed.is_none() {
            let mut props = Vec::new();
            for st in [RevisionStatus::Proposed, RevisionStatus::Dismissed] {
                for rev in MemoryRevisions(r).list(ws, Some(st), PROPOSED_REVISIONS_SCAN_LIMIT)? {
                    if rev.reason == reason
                        && let Ok(mut prop) =
                            serde_json::from_str::<ProposedPartyMove>(&rev.after_block)
                    {
                        prop.entry_ids.sort();
                        props.push(prop);
                    }
                }
            }
            proposed_or_dismissed = Some(props);
        }
        let covered = proposed_or_dismissed
            .as_ref()
            .expect("populated above")
            .iter()
            .any(|p| {
                p.source_id == src_id
                    && p.from_party_id == from_id
                    && p.target_subject_type == target_subject_type
                    && p.target_subject_id == target_subject_id
                    && p.entry_ids == ids
            });
        if !covered {
            return Ok(true);
        }
    }
    Ok(false)
}

fn record_party_classification_warnings(
    ws: &str,
    unverified_me_parties: &[String],
    non_primary_count: usize,
) {
    for id in unverified_me_parties {
        tracing::warn!(
            ws,
            party_id = %id,
            "kb.sweep: active party has user_id without structural me proof (rels/audit); keeping entries in people/<id>.md"
        );
        metrics::counter!("steve_memory_unverified_me_parties_total").increment(1);
    }
    if non_primary_count > 0 {
        metrics::counter!("steve_memory_non_primary_member_parties_total")
            .increment(non_primary_count as u64);
    }
}

/// Startup and post-merge consistency reconciliation for one workspace.
///
/// Performs a read-only fast pre-check first so repeated sweeps on a consistent workspace take
/// no SQLite write lock and perform zero disk writes.
pub fn reconcile_workspace_party_memories(
    m: &Modules,
    ws: &str,
    now: i64,
) -> ApiResult<ConsistencyReport> {
    metrics::counter!("steve_memory_party_sweep_runs_total").increment(1);
    let (pre_report, needs_write) = m.store.read(|r| {
        let work = collect_pending_party_work(r, ws)?;
        let sources = load_actionable_memory_sources(r, ws)?;

        let owner_res = resolve_primary_owner_me(r, ws)?;
        let verified_me_id = owner_res
            .verified_primary_me
            .as_ref()
            .map(|(p, _)| p.id.as_str());

        let mut actionable = false;
        let mut unconfirmed_me_merges = Vec::new();
        for (from_id, next_id) in &work.merged_hops {
            let merge_row = matching_unsplit_merge(r, ws, from_id, next_id)?;
            let into_verified_me = verified_me_id == Some(next_id.as_str());
            let confirmed = is_confirmed_merge_into_next(merge_row.as_ref(), next_id);
            if into_verified_me && !confirmed {
                unconfirmed_me_merges.push(from_id.clone());
                continue;
            }
            let (st, si) = if into_verified_me && confirmed {
                ("me", "me")
            } else {
                ("party", next_id.as_str())
            };
            if party_has_actionable_work(r, ws, from_id, st, si, REASON_PARTY_MERGE_MOVE, &sources)?
            {
                actionable = true;
                break;
            }
        }
        if !actionable
            && let Some((ref me_party, _)) = work.self_sweep
            && party_has_actionable_work(
                r,
                ws,
                &me_party.id,
                "me",
                "me",
                REASON_SELF_PARTY_MOVE,
                &sources,
            )?
        {
            actionable = true;
        }

        let report = ConsistencyReport {
            unverified_me_parties: work.unverified_warn_ids,
            non_primary_member_parties: work.non_primary_member_ids,
            unconfirmed_me_merges,
            ..Default::default()
        };
        Ok::<_, ApiError>((report, actionable))
    })?;

    if !needs_write {
        record_party_classification_warnings(
            ws,
            &pre_report.unverified_me_parties,
            pre_report.non_primary_member_parties.len(),
        );
        return Ok(pre_report);
    }

    m.store
        .write(|tx| reconcile_workspace_party_memories_tx(tx, ws, "steve", now))
}

/// Transactional variant of [`reconcile_workspace_party_memories`] callable directly from
/// tests or inside an existing write transaction.
pub fn reconcile_workspace_party_memories_tx(
    tx: &mut W<'_>,
    ws: &str,
    actor: &str,
    now: i64,
) -> ApiResult<ConsistencyReport> {
    let work = collect_pending_party_work(tx, ws)?;
    record_party_classification_warnings(
        ws,
        &work.unverified_warn_ids,
        work.non_primary_member_ids.len(),
    );
    let mut report = ConsistencyReport {
        unverified_me_parties: work.unverified_warn_ids,
        non_primary_member_parties: work.non_primary_member_ids,
        ..Default::default()
    };

    let owner_res = resolve_primary_owner_me(tx, ws)?;
    let verified_me_id = owner_res
        .verified_primary_me
        .as_ref()
        .map(|(p, _)| p.id.clone());

    // Pass A: Follow dangling hops on merged parties leaf-first, repeating across newly populated
    // intermediate hops (`A -> B -> me`) up to `CANONICAL_PARTY_MAX_HOPS`.
    let mut attempted_hops = HashSet::new();
    for _ in 0..CANONICAL_PARTY_MAX_HOPS {
        let round_work = collect_pending_party_work(tx, ws)?;
        let pending: Vec<(String, String)> = round_work
            .merged_hops
            .into_iter()
            .filter(|(from_id, _)| !attempted_hops.contains(from_id))
            .collect();
        if pending.is_empty() {
            break;
        }
        for (from_id, next_id) in pending {
            attempted_hops.insert(from_id.clone());
            let merge_row = matching_unsplit_merge(tx, ws, &from_id, &next_id)?;
            let into_verified_me = verified_me_id.as_deref() == Some(next_id.as_str());
            let confirmed = is_confirmed_merge_into_next(merge_row.as_ref(), &next_id);
            if into_verified_me && !confirmed {
                tracing::warn!(
                    ws,
                    from = %from_id,
                    into = %next_id,
                    has_merge_row = merge_row.is_some(),
                    "kb.sweep: merged party into verified primary me lacks confirmed unsplit merge row; skipping automatic move/reattribution"
                );
                report.unconfirmed_me_merges.push(from_id);
                continue;
            }

            let mut guard = FileRollbackGuard::new();
            let outcome = move_party_memories_tx(
                tx,
                &mut guard,
                MoveParams {
                    ws,
                    from_party_id: &from_id,
                    into_party_id: &next_id,
                    confirmed,
                    merge_id: merge_row.as_ref().map(|m| m.id.as_str()),
                    actor,
                    now,
                    self_sweep_proof: None,
                    source_filter: None,
                    entry_id_filter: None,
                    force_direct: false,
                },
            )?;
            guard.defer_to_tx(tx);

            accumulate_report(&mut report, &outcome.moved);

            if let Some(mrow) = merge_row
                && !outcome.moved.is_empty()
            {
                merge_and_persist_memory_hook(tx, ws, &mrow.id, outcome.moved)?;
            }
        }
    }

    // Pass B: Collapse remaining entries on verified primary owner's `me_party` into `me.md`.
    if let Some((me_party, proof)) = work.self_sweep {
        let mut guard = FileRollbackGuard::new();
        let outcome = move_party_memories_tx(
            tx,
            &mut guard,
            MoveParams {
                ws,
                from_party_id: &me_party.id,
                into_party_id: &me_party.id,
                confirmed: true,
                merge_id: None,
                actor,
                now,
                self_sweep_proof: Some(proof),
                source_filter: None,
                entry_id_filter: None,
                force_direct: false,
            },
        )?;
        guard.defer_to_tx(tx);

        let moved_now: usize = outcome.moved.sources.iter().map(|s| s.entries.len()).sum();
        let obs_now = outcome.moved.observations.len();
        let rej_now = outcome.moved.rejected_patterns.len();
        accumulate_report(&mut report, &outcome.moved);

        if moved_now > 0 || obs_now > 0 || rej_now > 0 {
            report.self_party_swept = true;
            metrics::counter!("steve_memory_party_sweep_entries_total").increment(moved_now as u64);
            tx.audit(
                ws,
                actor,
                AUDIT_SELF_PARTY_REATTRIBUTE,
                &me_party.id,
                &json!({
                    "reason": "self_party_owner",
                    "party_id": me_party.id,
                    "proof": proof.code(),
                    "entries": outcome.prior_entries_audit,
                    "observations_moved": obs_now,
                    "tombstones_moved": rej_now,
                }),
            )?;
        }
    }

    Ok(report)
}

fn accumulate_report(report: &mut ConsistencyReport, moved: &MovedMemory) {
    for src in &moved.sources {
        report.moved_entries += src.entries.len();
        report.deduped_entries += src.deduped.len();
        report.dropped_overviews += src.dropped_overviews.len();
    }
    report.proposed_revisions += moved.proposed_revision_ids.len();
    report.read_only_skipped += moved.read_only_skipped.len();
    report.moved_observations += moved.observations.len();
    report.moved_tombstones += moved.rejected_patterns.len();
}
