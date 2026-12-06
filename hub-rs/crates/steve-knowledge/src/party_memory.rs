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
//! - Legacy display-name-linked rows lacking structural proof stay in `people/<id>.md` with a
//!   warning log and never escalate provenance or confidence tiers.
//! - Non-owner workspace members and secondary co-owners keep their own `people/<id>.md` files;
//!   `me.md` represents exclusively the primary workspace owner.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steve_modules::contacts::{MergeContext, PartyHooks, SplitContext};
use steve_modules::{ApiError, ApiResult, Modules};
use steve_store::base::{Level, Visibility};
use steve_store::knowledge::{
    Chunks, ConfidenceTier, DocRow, Documents, EntryStatus, MemoryEntries, MemoryEntryRow,
    MemoryEvidences, MemoryKind, MemoryRevisions, NewDoc, NewMemoryEvidence, NewMemoryRevision,
    Observations, OriginClass, RejectedPatterns, RelocateEntry, RevisionOp, RevisionStatus,
    SourceRole, SourceRow, SourceTrustTier, WriteMode,
};
use steve_store::{
    CANONICAL_PARTY_MAX_HOPS, ContactMerges, Contacts, Members, Party, Read, W, uid,
};

use crate::memory_file::{
    atomic_write_file, find_duplicate_active_entry, find_parsed_block, heading_for_kind,
    index_memory_entry_chunk, make_diff_preview, parse_memory_file, read_memory_file_at_root,
    read_memory_file_from_disk, reconcile_memory_file, remove_memory_file_if_exists,
    render_append_block, render_remove_entry_block, target_rel_path, validate_rel_path,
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

/// Structural evidence proving a `user_id`-linked party row was explicitly created as "我".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SelfProof {
    RelsMe,
    PartyCreateAudit,
}

impl SelfProof {
    pub fn code(self) -> &'static str {
        match self {
            Self::RelsMe => "rels_me",
            Self::PartyCreateAudit => "party_create_audit",
        }
    }
}

/// Checks whether an active `parties` row carries structural proof that it represents "我"
/// (`user_id IS NOT NULL` plus `rels` containing `"me"` OR `party.create` audit `me:true`).
pub fn has_structural_self_proof(
    c: &mut impl Read,
    ws: &str,
    party: &Party,
) -> steve_store::Result<Option<SelfProof>> {
    if party.workspace_id != ws || party.user_id.is_none() || party.status != "active" {
        return Ok(None);
    }
    if party.rels.iter().any(|r| r == "me") {
        return Ok(Some(SelfProof::RelsMe));
    }
    if Contacts::new(c).has_me_create_audit(ws, &party.id)? {
        return Ok(Some(SelfProof::PartyCreateAudit));
    }
    Ok(None)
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

/// Best-effort filesystem rollback guard pairing SQLite transaction rollbacks with touched files.
struct FileRollbackGuard {
    originals: Vec<(PathBuf, String, Option<String>)>,
    seen: HashSet<PathBuf>,
    committed: bool,
}

impl FileRollbackGuard {
    fn new() -> Self {
        Self {
            originals: Vec::new(),
            seen: HashSet::new(),
            committed: false,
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

    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for FileRollbackGuard {
    fn drop(&mut self) {
        if self.committed || self.originals.is_empty() {
            return;
        }
        for (root, rel_path, prior) in self.originals.iter().rev() {
            match prior {
                Some(text) => {
                    let _ = atomic_write_file(root, rel_path, text);
                }
                None => {
                    let _ = remove_memory_file_if_exists(root, rel_path);
                }
            }
        }
        metrics::counter!("steve_memory_party_move_rollbacks_total").increment(1);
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
                confirmed: ctx.confirmed,
                merge_id: Some(ctx.merge_id),
                actor: ctx.actor,
                now: ctx.now,
                self_sweep_proof: None,
                source_filter: None,
                entry_id_filter: None,
                force_direct: false,
            },
        )?;
        guard.commit();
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
        guard.commit();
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
        });
    }

    let warn_unverified_into = owner_res
        .unverified_owner_parties
        .iter()
        .any(|p| p.id == into_party_id);
    let doc_title = Contacts::new(tx)
        .party(into_party_id)?
        .map(|p| p.name)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| folder::default_title(&target_rel_path("party", into_party_id)));
    Ok(TargetPlacement {
        subject_type: "party".to_string(),
        subject_id: into_party_id.to_string(),
        rel_path: target_rel_path("party", into_party_id),
        doc_title,
        reattribute: false,
        reattribution_cause: None,
        warn_unverified_into,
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
    tx: &mut W<'_>,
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
        Chunks(tx).disclosure(&entry.workspace_id, "memory_entry", &entry.id, 0)?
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
            continue;
        };
        if src.role != SourceRole::Memory {
            continue;
        }
        if src.write_mode == WriteMode::ReadOnly && !params.force_direct {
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
            let mut sorted_ids: Vec<String> = source_entries.iter().map(|e| e.id.clone()).collect();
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
            let mut parsed_cache = HashMap::new();
            let mut before_lines = Vec::new();
            let mut after_lines = Vec::new();
            for e in &source_entries {
                let prose = read_entry_prose(tx, &src, &mut parsed_cache, e)?;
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
            let first_heading = source_entries
                .first()
                .map(|e| e.heading_path.as_str())
                .unwrap_or("");
            let rev = MemoryRevisions(tx).insert(&NewMemoryRevision {
                workspace_id: params.ws,
                source_id: &src.id,
                rel_path: &target.rel_path,
                entry_id: source_entries.first().map(|e| e.id.as_str()),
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

        // DirectWrite (or approved Propose revision execution).
        let root = folder_root(&src)
            .ok_or_else(|| ApiError::Internal("memory source missing path".into()))?;
        let from_rel = target_rel_path("party", params.from_party_id);
        let into_rel = target.rel_path.clone();
        guard.snapshot(&root, &into_rel)?;
        guard.snapshot(&root, &from_rel)?;

        let from_raw_before = read_memory_file_from_disk(&src, &from_rel)?;
        let into_raw_before = read_memory_file_from_disk(&src, &into_rel)?;
        let mut from_md = from_raw_before.clone().unwrap_or_default();
        let mut into_md = into_raw_before.clone().unwrap_or_default();
        let mut parsed_cache = HashMap::new();

        // Check whether target already has an active Overview in this source.
        let mut target_has_overview = MemoryEntries(tx)
            .list_by_subject(params.ws, &target.subject_type, &target.subject_id)?
            .into_iter()
            .any(|e| e.source_id == src.id && e.kind == MemoryKind::Overview);

        // Pre-pass: extract prose and snapshot pre-move records before modifying files.
        let mut prepared = Vec::with_capacity(source_entries.len());
        for entry in source_entries {
            let prose = read_entry_prose(tx, &src, &mut parsed_cache, &entry)?;
            let record = entry_record_from_row(&entry, prose.clone());
            prepared.push((entry, prose, record));
        }

        let mut moved_entries = Vec::new();
        let mut deduped = Vec::new();
        let mut dropped_overviews = Vec::new();
        let mut before_diff_lines = Vec::new();
        let mut after_diff_lines = Vec::new();

        for (entry, prose, mut record) in prepared {
            let entry_rel = entry.rel_path.clone();
            if entry_rel != from_rel {
                guard.snapshot(&root, &entry_rel)?;
            }
            if !from_md.is_empty() && entry_rel == from_rel {
                let (next_from, _) = render_remove_entry_block(&from_rel, &from_md, &entry);
                from_md = next_from;
            } else if entry_rel != from_rel
                && let Some(other_raw) = read_memory_file_from_disk(&src, &entry_rel)?
            {
                let (next_other, _) = render_remove_entry_block(&entry_rel, &other_raw, &entry);
                let _ = atomic_write_file(&root, &entry_rel, &next_other)?;
            }

            before_diff_lines.push(prose.clone());

            if entry.kind == MemoryKind::Overview && target_has_overview {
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
                && !prose.trim().is_empty()
                && let Some(dup) = find_duplicate_active_entry(
                    tx,
                    params.ws,
                    &target.subject_type,
                    &target.subject_id,
                    &prose,
                )?
                && dup.id != entry.id
            {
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
            // Always append under the canonical section heading for `entry.kind` so nested
            // `Heading > Sub` paths do not become literal `## Heading > Sub` headings.
            let heading = heading_for_kind(entry.kind);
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
            after_diff_lines.push(prose.clone());
            record.reattributed = target.reattribute;
            moved_entries.push((entry, record));
        }

        let mut into_raw_after = into_raw_before.clone();
        let mut finalized_records = Vec::with_capacity(moved_entries.len());
        if !moved_entries.is_empty() {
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
                        outcome.prior_entries_audit.push(json!({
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
                        rel_path: &into_rel,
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

            // Reconcile into_doc once all relocated rows sit on `into_rel` with matching hashes.
            reconcile_memory_file(tx, &into_doc, &src, &into_md, params.now)?;
            into_raw_after = Some(into_md.clone());
        }

        // Remove emptied `people/<from>.md` (and detach `status='deleted'` rows BEFORE delete_doc_row
        // so `ON DELETE CASCADE` on `memory_entries.doc_id` preserves deduped/dropped audit history).
        let remaining_from_blocks = !parse_memory_file(&from_rel, &from_md).blocks.is_empty();
        let remaining_from_live = MemoryEntries(tx)
            .by_source_path(&src.id, &from_rel)?
            .into_iter()
            .any(|e| e.status != EntryStatus::Deleted);
        if !remaining_from_blocks && !remaining_from_live {
            remove_memory_file_if_exists(&root, &from_rel)?;
            if let Some(fd) = Documents(tx).doc_by_ref(&src.id, &from_rel)? {
                MemoryEntries(tx).detach_deleted_from_doc(&fd.id)?;
                Documents(tx).delete_doc_row(&fd.id)?;
            }
        } else if let Some(fd) = Documents(tx).doc_by_ref(&src.id, &from_rel)? {
            let (fsize, fmtime) = atomic_write_file(&root, &from_rel, &from_md)?;
            Documents(tx).set_doc_seen(&fd.id, fsize, fmtime, params.now)?;
            let fd = Documents(tx).doc(&fd.id)?.unwrap_or(fd);
            reconcile_memory_file(tx, &fd, &src, &from_md, params.now)?;
        }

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
            source_id: src.id,
            from_rel_path: from_rel,
            into_rel_path: into_rel,
            from_raw_before,
            into_raw_before,
            into_raw_after,
            entries: finalized_records,
            deduped,
            dropped_overviews,
        });
    }

    // Relocate workspace-wide pending observations and rejection tombstones when moving ALL sources.
    if params.source_filter.is_none() && params.entry_id_filter.is_none() {
        for obs in
            Observations(tx).list_pending_for_subject(params.ws, "party", params.from_party_id)?
        {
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
                params.now,
            )? {
                outcome.moved.observations.push(MovedObservationRecord {
                    id: obs.id,
                    prev_subject_type: obs.subject_type,
                    prev_subject_id: obs.subject_id,
                    prev_target_rel_path: obs.target_rel_path,
                    prev_source_tier: obs.source_tier,
                    prev_origin_class: obs.origin_class,
                });
            }
        }

        for rej in
            RejectedPatterns(tx).list_for_subject(params.ws, "party", params.from_party_id)?
        {
            if RejectedPatterns(tx).relocate(&rej.id, &target.subject_type, &target.subject_id)? {
                outcome
                    .moved
                    .rejected_patterns
                    .push(MovedRejectedPatternRecord {
                        id: rej.id,
                        prev_subject_type: rej.subject_type,
                        prev_subject_id: rej.subject_id,
                    });
            }
        }
    }

    Ok(outcome)
}

fn restore_moved_memory_tx(
    tx: &mut W<'_>,
    guard: &mut FileRollbackGuard,
    ctx: &SplitContext<'_>,
    moved: &MovedMemory,
) -> ApiResult<()> {
    for src_file in moved.sources.iter().rev() {
        let Some(src) = Documents(tx).source(&src_file.source_id)? else {
            continue;
        };
        let root = folder_root(&src)
            .ok_or_else(|| ApiError::Internal("memory source missing path".into()))?;
        guard.snapshot(&root, &src_file.into_rel_path)?;
        guard.snapshot(&root, &src_file.from_rel_path)?;

        // Restore or clean target file (`into_rel_path`).
        let cur_into = read_memory_file_from_disk(&src, &src_file.into_rel_path)?;
        let into_next_raw: Option<String> =
            if cur_into.as_deref() == src_file.into_raw_after.as_deref() {
                // Target file was not edited after merge -> restore exact pre-merge bytes.
                src_file.into_raw_before.clone()
            } else {
                // Owner edited target file after merge -> surgically remove moved blocks only.
                let mut edited = cur_into.clone().unwrap_or_default();
                for rec in &src_file.entries {
                    if let Some(live) = MemoryEntries(tx).get(&rec.entry_id)? {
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
            };

        // Restore source file (`from_rel_path`), preferring byte-exact snapshot when unmodified.
        let cur_from = read_memory_file_from_disk(&src, &src_file.from_rel_path)?;
        let from_doc_title = Contacts::new(tx)
            .party(ctx.from)?
            .map(|p| p.name)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| folder::default_title(&src_file.from_rel_path));
        let from_next_raw = match cur_from {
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
                    s = render_append_block(
                        Some(&s),
                        &from_doc_title,
                        &rec.prev_subject_type,
                        &rec.prev_subject_id,
                        rec.prev_level,
                        &rec.prev_visibility,
                        heading_for_kind(rec.kind),
                        &rec.block_text,
                    );
                }
                for d in &src_file.deduped {
                    s = render_append_block(
                        Some(&s),
                        &from_doc_title,
                        &d.entry.prev_subject_type,
                        &d.entry.prev_subject_id,
                        d.entry.prev_level,
                        &d.entry.prev_visibility,
                        heading_for_kind(d.entry.kind),
                        &d.entry.block_text,
                    );
                }
                for ov in &src_file.dropped_overviews {
                    s = render_append_block(
                        Some(&s),
                        &from_doc_title,
                        &ov.entry.prev_subject_type,
                        &ov.entry.prev_subject_id,
                        ov.entry.prev_level,
                        &ov.entry.prev_visibility,
                        heading_for_kind(ov.entry.kind),
                        &ov.entry.block_text,
                    );
                }
                s
            }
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

        for (idx, d) in src_file.deduped.iter().enumerate() {
            for ep_key in &d.added_target_episode_keys {
                MemoryEvidences(tx).delete_by_episode(&d.target_entry_id, ep_key)?;
            }
            MemoryEntries(tx).bump_episode(
                &d.target_entry_id,
                d.target_prev_episode_count,
                d.target_prev_confidence_tier,
                ctx.now,
            )?;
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
        }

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
                let (isize, imtime) = atomic_write_file(&root, &src_file.into_rel_path, next_md)?;
                if let Some(id_doc) = Documents(tx).doc_by_ref(&src.id, &src_file.into_rel_path)? {
                    Documents(tx).set_doc_seen(&id_doc.id, isize, imtime, ctx.now)?;
                    let id_doc = Documents(tx).doc(&id_doc.id)?.unwrap_or(id_doc);
                    reconcile_memory_file(tx, &id_doc, &src, next_md, ctx.now)?;
                }
            }
            Some(_) => {}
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
    let proposal: ProposedPartyMove = serde_json::from_str(&rev.after_block)
        .map_err(|_| ApiError::conflict(steve_i18n::t!("knowledge.proposal.file_changed")))?;
    if proposal.workspace_id != ws {
        return Err(ApiError::not_found("revision"));
    }
    let id_filter: HashSet<String> = proposal.entry_ids.into_iter().collect();
    let mut guard = FileRollbackGuard::new();
    let outcome = move_party_memories_tx(
        tx,
        &mut guard,
        MoveParams {
            ws,
            from_party_id: &proposal.from_party_id,
            into_party_id: &proposal.into_party_id,
            confirmed: proposal.reattribute,
            merge_id: proposal.merge_id.as_deref(),
            actor,
            now,
            self_sweep_proof: if proposal.kind == ProposedMoveKind::SelfPartySweep {
                Some(proposal.proof.unwrap_or(SelfProof::RelsMe))
            } else {
                None
            },
            source_filter: Some(&proposal.source_id),
            entry_id_filter: Some(&id_filter),
            force_direct: true,
        },
    )?;
    guard.commit();

    if let Some(ref mid) = proposal.merge_id
        && let Some(mut merge_row) =
            ContactMerges(tx).get::<steve_modules::contacts::merge::Moved>(mid)?
        && merge_row.workspace_id == ws
        && merge_row.split.is_none()
        && !outcome.moved.sources.is_empty()
    {
        let mut existing: MovedMemory = merge_row
            .moved
            .hooks
            .get(HOOK_NAME)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        existing.merge_from(outcome.moved);
        merge_row
            .moved
            .hooks
            .insert(HOOK_NAME.to_string(), serde_json::to_value(&existing)?);
        ContactMerges(tx).update_moved(mid, &merge_row.moved)?;
    }

    if proposal.kind == ProposedMoveKind::SelfPartySweep && !outcome.prior_entries_audit.is_empty()
    {
        tx.audit(
            ws,
            actor,
            AUDIT_SELF_PARTY_REATTRIBUTE,
            &proposal.from_party_id,
            &json!({
                "reason": "self_party_owner",
                "party_id": proposal.from_party_id,
                "proof": proposal.proof.map(|p| p.code()).unwrap_or("unknown"),
                "entries": outcome.prior_entries_audit,
            }),
        )?;
    }

    MemoryRevisions(tx).set_status(&rev.id, RevisionStatus::Applied, Some(now), None)?;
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
        let Some(next) = Contacts::new(r).party(next_id)? else {
            continue;
        };
        if next.workspace_id != ws {
            continue;
        }
        // Depth = hops remaining from `pid` to canonical active root.
        let mut depth = 1usize;
        let mut seen = HashSet::from([p.id.clone(), next.id.clone()]);
        let mut cur = next;
        for _ in 0..CANONICAL_PARTY_MAX_HOPS {
            if cur.status != "merged" {
                break;
            }
            let Some(ref hop_id) = cur.merged_into else {
                break;
            };
            if !seen.insert(hop_id.clone()) {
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
    if !Observations(r)
        .list_pending_for_subject(ws, "party", from_id)?
        .is_empty()
        || !RejectedPatterns(r)
            .list_for_subject(ws, "party", from_id)?
            .is_empty()
    {
        return Ok(true);
    }
    let entries = MemoryEntries(r).list_non_deleted_by_subject(ws, "party", from_id)?;
    if entries.is_empty() {
        return Ok(false);
    }
    let mut by_src: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for e in entries {
        by_src.entry(e.source_id).or_default().push(e.id);
    }
    let mut proposed_or_dismissed: Option<Vec<ProposedPartyMove>> = None;
    for (src_id, mut ids) in by_src {
        let Some(src) = sources_cache.get(&src_id) else {
            continue;
        };
        if src.role != SourceRole::Memory || src.write_mode == WriteMode::ReadOnly {
            continue;
        }
        if src.write_mode == WriteMode::DirectWrite {
            return Ok(true);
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
        let sources: HashMap<String, SourceRow> = Documents(r)
            .memory_folder_sources(ws)?
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();

        let owner_res = resolve_primary_owner_me(r, ws)?;
        let verified_me_id = owner_res
            .verified_primary_me
            .as_ref()
            .map(|(p, _)| p.id.as_str());

        let mut actionable = false;
        let mut unconfirmed_me_merges = Vec::new();
        for (from_id, next_id) in &work.merged_hops {
            let merge_row = ContactMerges(r)
                .latest_unsplit_for_from::<steve_modules::contacts::merge::Moved>(ws, from_id)?;
            let into_verified_me = verified_me_id == Some(next_id.as_str());
            if merge_row.is_none() && into_verified_me {
                unconfirmed_me_merges.push(from_id.clone());
                continue;
            }
            let confirmed = merge_row
                .as_ref()
                .and_then(|m| m.moved.confirmed)
                .unwrap_or(into_verified_me);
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
            let merge_row = ContactMerges(tx)
                .latest_unsplit_for_from::<steve_modules::contacts::merge::Moved>(ws, &from_id)?;
            let into_verified_me = verified_me_id.as_deref() == Some(next_id.as_str());
            if merge_row.is_none() && into_verified_me {
                tracing::warn!(
                    ws,
                    from = %from_id,
                    into = %next_id,
                    "kb.sweep: merged party into verified me lacks unsplit merges proof row; skipping automatic move/reattribution"
                );
                report.unconfirmed_me_merges.push(from_id);
                continue;
            }
            let confirmed = merge_row
                .as_ref()
                .and_then(|m| m.moved.confirmed)
                .unwrap_or(into_verified_me);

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
            guard.commit();

            accumulate_report(&mut report, &outcome.moved);

            if let Some(mut mrow) = merge_row
                && !outcome.moved.is_empty()
            {
                let mut existing: MovedMemory = mrow
                    .moved
                    .hooks
                    .get(HOOK_NAME)
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                existing.merge_from(outcome.moved);
                mrow.moved
                    .hooks
                    .insert(HOOK_NAME.to_string(), serde_json::to_value(&existing)?);
                ContactMerges(tx).update_moved(&mrow.id, &mrow.moved)?;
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
        guard.commit();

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
