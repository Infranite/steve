//! Portable storage repository for the Proposal Pool (ST-270).
//!
//! All queries are written once via `sea_query` over [`Read`] and [`W`] so both SQLite and the
//! PostgreSQL contract test suite execute the exact same statements.

use std::collections::{BTreeSet, HashMap, HashSet};

use sea_query::{Cond, Expr, ExprTrait, Order, Query};
use steve_types::{
    CreateProposalFilterRuleRequest, CreateProposalRequest, DEFAULT_ATTENTION_DISPLAY_CAP,
    DEFAULT_AUTO_ARCHIVE_DAYS, DEFAULT_REPETITION_WAKE_THRESHOLD, DEFAULT_WEEKLY_AUTO_CAP,
    DomainEvent, IngestProposalResponse, ItemId, ItemProposalRef, ItemProposalsResponse,
    MAX_AUTO_ARCHIVE_DAYS, MAX_PROPOSAL_BATCH_SIZE, MAX_REPETITION_WAKE_THRESHOLD,
    MAX_WEEKLY_AUTO_CAP, MIN_AUTO_ARCHIVE_DAYS, MIN_REPETITION_WAKE_THRESHOLD, MIN_WEEKLY_AUTO_CAP,
    ProjectId, ProposalAttentionReason, ProposalAuditAction, ProposalAuditView,
    ProposalCapabilityKind, ProposalCleanupHint, ProposalDetailResponse, ProposalExternalLinkView,
    ProposalExternalProvider, ProposalExternalRemoteState, ProposalExternalSyncStatus,
    ProposalFilterRuleKind, ProposalFilterRuleView, ProposalId, ProposalIngestOutcome,
    ProposalLinkRole, ProposalLinkTargetKind, ProposalLinkView, ProposalListResponse,
    ProposalMatchMode, ProposalMentionView, ProposalOption, ProposalProjectAssignMode,
    ProposalProjectOption, ProposalSettingsView, ProposalSourceKind, ProposalStartedMode,
    ProposalStatus, ProposalUndoKind, ProposalView, ProposalWakeKind, ProposalWeeklyCapMode,
    ProposalWeeklyDigestView, STALE_CLEANUP_MIN_COUNT, STALE_CLEANUP_PROMPT_DAYS,
    UpdateProposalRequest, UpdateProposalSettingsRequest, WEEKLY_CAP_WINDOW_MS, WorkEvent,
    WorkspaceId,
};

use super::{Q, Row};
use crate::{Read, Result, StoreError, W};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const DEFAULT_SNOOZE_MS: i64 = 3 * DAY_MS;
const RECENT_DIGEST_LIMIT: u64 = 12;
const AUTO_ARCHIVE_BATCH_LIMIT: u64 = 200;
const SEARCH_SCAN_LIMIT: u64 = 500;
const SQL_IN_CHUNK_SIZE: usize = 200;

fn new_prefixed_id(prefix: &str) -> String {
    let hex = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}_{}", &hex[..16])
}

fn format_proposal_code(no: i64) -> String {
    format!("P-{no:03}")
}

fn normalize_title(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn truncate_line(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let prefix: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}...")
}

fn parse_status(raw: &str) -> Result<ProposalStatus> {
    match raw {
        "observing" => Ok(ProposalStatus::Observing),
        "resting" => Ok(ProposalStatus::Resting),
        "started" => Ok(ProposalStatus::Started),
        "done" => Ok(ProposalStatus::Done),
        "dismissed" => Ok(ProposalStatus::Dismissed),
        "merged" => Ok(ProposalStatus::Merged),
        "archived" => Ok(ProposalStatus::Archived),
        other => Err(StoreError::Conflict(format!(
            "unknown proposal status: {other}"
        ))),
    }
}

fn parse_source_kind(raw: &str) -> Result<ProposalSourceKind> {
    match raw {
        "chat_offer" => Ok(ProposalSourceKind::ChatOffer),
        "item_delivery" => Ok(ProposalSourceKind::ItemDelivery),
        "channel_msg" => Ok(ProposalSourceKind::ChannelMsg),
        "mail" => Ok(ProposalSourceKind::Mail),
        "feedback" => Ok(ProposalSourceKind::Feedback),
        "review" => Ok(ProposalSourceKind::Review),
        "flow" => Ok(ProposalSourceKind::Flow),
        "steve_found" => Ok(ProposalSourceKind::SteveFound),
        "manual" => Ok(ProposalSourceKind::Manual),
        "import" => Ok(ProposalSourceKind::Import),
        other => Err(StoreError::Conflict(format!(
            "unknown proposal source_kind: {other}"
        ))),
    }
}

fn parse_project_assign_mode(raw: &str) -> Result<ProposalProjectAssignMode> {
    match raw {
        "deterministic" => Ok(ProposalProjectAssignMode::Deterministic),
        "model" => Ok(ProposalProjectAssignMode::Model),
        "manual" => Ok(ProposalProjectAssignMode::Manual),
        "unassigned" => Ok(ProposalProjectAssignMode::Unassigned),
        other => Err(StoreError::Conflict(format!(
            "unknown project_assign_mode: {other}"
        ))),
    }
}

fn parse_capability_kind(raw: &str) -> Result<ProposalCapabilityKind> {
    match raw {
        "can_do" => Ok(ProposalCapabilityKind::CanDo),
        "need_connect" => Ok(ProposalCapabilityKind::NeedConnect),
        "owner_only" => Ok(ProposalCapabilityKind::OwnerOnly),
        other => Err(StoreError::Conflict(format!(
            "unknown capability_kind: {other}"
        ))),
    }
}

fn parse_wake_kind(raw: &str) -> Result<ProposalWakeKind> {
    match raw {
        "none" => Ok(ProposalWakeKind::None),
        "date" => Ok(ProposalWakeKind::Date),
        "calendar_day" => Ok(ProposalWakeKind::CalendarDay),
        "person_reply" => Ok(ProposalWakeKind::PersonReply),
        "doc_change" => Ok(ProposalWakeKind::DocChange),
        "item_done" => Ok(ProposalWakeKind::ItemDone),
        "mention_again" => Ok(ProposalWakeKind::MentionAgain),
        other => Err(StoreError::Conflict(format!("unknown wake_kind: {other}"))),
    }
}

fn parse_started_mode(raw: &str) -> Result<ProposalStartedMode> {
    match raw {
        "single" => Ok(ProposalStartedMode::Single),
        "parent_synthesis" => Ok(ProposalStartedMode::ParentSynthesis),
        "owner_todo" => Ok(ProposalStartedMode::OwnerTodo),
        other => Err(StoreError::Conflict(format!(
            "unknown started_mode: {other}"
        ))),
    }
}

fn parse_link_target_kind(raw: &str) -> Result<ProposalLinkTargetKind> {
    match raw {
        "proposal" => Ok(ProposalLinkTargetKind::Proposal),
        "item" => Ok(ProposalLinkTargetKind::Item),
        "party" => Ok(ProposalLinkTargetKind::Party),
        "project" => Ok(ProposalLinkTargetKind::Project),
        "deliverable" => Ok(ProposalLinkTargetKind::Deliverable),
        "review" => Ok(ProposalLinkTargetKind::Review),
        "external" => Ok(ProposalLinkTargetKind::External),
        other => Err(StoreError::Conflict(format!(
            "unknown link target_kind: {other}"
        ))),
    }
}

fn parse_link_role(raw: &str) -> Result<ProposalLinkRole> {
    match raw {
        "related" => Ok(ProposalLinkRole::Related),
        "merged_from" => Ok(ProposalLinkRole::MergedFrom),
        "parent_item" => Ok(ProposalLinkRole::ParentItem),
        "returned_from" => Ok(ProposalLinkRole::ReturnedFrom),
        "mention_source" => Ok(ProposalLinkRole::MentionSource),
        "follows" => Ok(ProposalLinkRole::Follows),
        other => Err(StoreError::Conflict(format!("unknown link_role: {other}"))),
    }
}

fn parse_match_mode(raw: &str) -> Result<ProposalMatchMode> {
    match raw {
        "deterministic" => Ok(ProposalMatchMode::Deterministic),
        "model" => Ok(ProposalMatchMode::Model),
        "manual" => Ok(ProposalMatchMode::Manual),
        other => Err(StoreError::Conflict(format!("unknown match_mode: {other}"))),
    }
}

fn parse_weekly_cap_mode(raw: &str) -> Result<ProposalWeeklyCapMode> {
    match raw {
        "unlimited" => Ok(ProposalWeeklyCapMode::Unlimited),
        "limit" => Ok(ProposalWeeklyCapMode::Limit),
        other => Err(StoreError::Conflict(format!(
            "unknown weekly_cap_mode: {other}"
        ))),
    }
}

fn parse_audit_action(raw: &str) -> Result<ProposalAuditAction> {
    match raw {
        "auto_ingested" => Ok(ProposalAuditAction::AutoIngested),
        "recorded" => Ok(ProposalAuditAction::Recorded),
        "skipped_maintenance" => Ok(ProposalAuditAction::SkippedMaintenance),
        "overflow_observing" => Ok(ProposalAuditAction::OverflowObserving),
        "promoted_from_observing" => Ok(ProposalAuditAction::PromotedFromObserving),
        "auto_archived" => Ok(ProposalAuditAction::AutoArchived),
        "merged_occurrence" => Ok(ProposalAuditAction::MergedOccurrence),
        "woken" => Ok(ProposalAuditAction::Woken),
        "started" => Ok(ProposalAuditAction::Started),
        "parent_synthesized" => Ok(ProposalAuditAction::ParentSynthesized),
        "returned_from_parent" => Ok(ProposalAuditAction::ReturnedFromParent),
        "dismissed" => Ok(ProposalAuditAction::Dismissed),
        "restored" => Ok(ProposalAuditAction::Restored),
        "batch_cleanup" => Ok(ProposalAuditAction::BatchCleanup),
        "settings_updated" => Ok(ProposalAuditAction::SettingsUpdated),
        "external_synced" => Ok(ProposalAuditAction::ExternalSynced),
        other => Err(StoreError::Conflict(format!(
            "unknown audit action: {other}"
        ))),
    }
}

fn parse_undo_kind(raw: &str) -> Result<ProposalUndoKind> {
    match raw {
        "restore_archived" => Ok(ProposalUndoKind::RestoreArchived),
        "restore_dismissed" => Ok(ProposalUndoKind::RestoreDismissed),
        "restore_settings" => Ok(ProposalUndoKind::RestoreSettings),
        "pull_observing" => Ok(ProposalUndoKind::PullObserving),
        other => Err(StoreError::Conflict(format!("unknown undo_kind: {other}"))),
    }
}

fn parse_filter_rule_kind(raw: &str) -> Result<ProposalFilterRuleKind> {
    match raw {
        "exclude_source_kind" => Ok(ProposalFilterRuleKind::ExcludeSourceKind),
        "exclude_project" => Ok(ProposalFilterRuleKind::ExcludeProject),
        "exclude_proposer" => Ok(ProposalFilterRuleKind::ExcludeProposer),
        "exclude_maintenance_review" => Ok(ProposalFilterRuleKind::ExcludeMaintenanceReview),
        "auto_archive_tag" => Ok(ProposalFilterRuleKind::AutoArchiveTag),
        other => Err(StoreError::Conflict(format!("unknown rule_kind: {other}"))),
    }
}

fn parse_ext_provider(raw: &str) -> Result<ProposalExternalProvider> {
    match raw {
        "github_issue" => Ok(ProposalExternalProvider::GithubIssue),
        "feishu_task" => Ok(ProposalExternalProvider::FeishuTask),
        "feishu_bitable" => Ok(ProposalExternalProvider::FeishuBitable),
        "custom" => Ok(ProposalExternalProvider::Custom),
        other => Err(StoreError::Conflict(format!(
            "unknown external provider: {other}"
        ))),
    }
}

fn parse_ext_state(raw: &str) -> Result<ProposalExternalRemoteState> {
    match raw {
        "open" => Ok(ProposalExternalRemoteState::Open),
        "closed" => Ok(ProposalExternalRemoteState::Closed),
        "unknown" => Ok(ProposalExternalRemoteState::Unknown),
        other => Err(StoreError::Conflict(format!(
            "unknown external remote state: {other}"
        ))),
    }
}

fn parse_ext_sync_status(raw: &str) -> Result<ProposalExternalSyncStatus> {
    match raw {
        "synced" => Ok(ProposalExternalSyncStatus::Synced),
        "pending" => Ok(ProposalExternalSyncStatus::Pending),
        "error" => Ok(ProposalExternalSyncStatus::Error),
        other => Err(StoreError::Conflict(format!(
            "unknown external sync_status: {other}"
        ))),
    }
}

const PROPOSAL_COLUMNS: [&str; 43] = [
    "id",
    "workspace_id",
    "no",
    "title",
    "status",
    "source_kind",
    "source_quote",
    "source_link",
    "source_thread_key",
    "source_external_ref",
    "project_id",
    "project_assign_mode",
    "tags_json",
    "suggested_tag",
    "proposer_party_id",
    "proposer_name",
    "beneficiary_party_id",
    "beneficiary_name",
    "owner_party_id",
    "owner_name",
    "conclusion",
    "known_context",
    "options_json",
    "recommendation",
    "why_parked",
    "capability_kind",
    "capability_hint",
    "capability_connect_target",
    "wake_kind",
    "wake_at",
    "wake_lead_ms",
    "wake_condition_label",
    "wake_target_ref",
    "wake_triggered_at",
    "wake_trigger_note",
    "snooze_until",
    "occurrences",
    "first_seen_at",
    "last_mentioned_at",
    "started_item_id",
    "started_mode",
    "started_at",
    "done_at",
];

const PROPOSAL_COLUMNS_TAIL: [&str; 10] = [
    "dismissed_at",
    "dismiss_reason",
    "archived_at",
    "merged_into_id",
    "parent_synthesis_reason",
    "link_reason",
    "origin_offer_message_id",
    "origin_offer_id",
    "created_by",
    "created_at",
];

fn all_proposal_columns() -> Vec<&'static str> {
    let mut cols = Vec::with_capacity(PROPOSAL_COLUMNS.len() + PROPOSAL_COLUMNS_TAIL.len() + 1);
    cols.extend_from_slice(&PROPOSAL_COLUMNS);
    cols.extend_from_slice(&PROPOSAL_COLUMNS_TAIL);
    cols.push("updated_at");
    cols
}

struct RawProposal {
    id: String,
    workspace_id: String,
    no: i64,
    title: String,
    status: ProposalStatus,
    source_kind: ProposalSourceKind,
    source_quote: String,
    source_link: String,
    source_thread_key: Option<String>,
    source_external_ref: Option<String>,
    project_id: Option<String>,
    project_assign_mode: ProposalProjectAssignMode,
    tags: Vec<String>,
    suggested_tag: Option<String>,
    proposer_party_id: Option<String>,
    proposer_name: String,
    beneficiary_party_id: Option<String>,
    beneficiary_name: String,
    owner_party_id: Option<String>,
    owner_name: String,
    conclusion: String,
    known_context: String,
    options: Vec<ProposalOption>,
    recommendation: String,
    why_parked: String,
    capability_kind: ProposalCapabilityKind,
    capability_hint: String,
    capability_connect_target: Option<String>,
    wake_kind: ProposalWakeKind,
    wake_at: Option<i64>,
    wake_lead_ms: i64,
    wake_condition_label: String,
    wake_target_ref: Option<String>,
    wake_triggered_at: Option<i64>,
    wake_trigger_note: String,
    snooze_until: Option<i64>,
    occurrences: i64,
    first_seen_at: i64,
    last_mentioned_at: i64,
    started_item_id: Option<String>,
    started_mode: Option<ProposalStartedMode>,
    started_at: Option<i64>,
    done_at: Option<i64>,
    dismissed_at: Option<i64>,
    dismiss_reason: Option<String>,
    archived_at: Option<i64>,
    merged_into_id: Option<String>,
    parent_synthesis_reason: Option<String>,
    link_reason: String,
    origin_offer_message_id: Option<String>,
    origin_offer_id: Option<String>,
    created_by: String,
    created_at: i64,
    updated_at: i64,
}

fn read_raw_proposal(r: &Row<'_>) -> Result<RawProposal> {
    let tags_raw: String = r.get(12)?;
    let tags: Vec<String> = serde_json::from_str(&tags_raw)
        .map_err(|e| StoreError::Conflict(format!("invalid proposal tags_json: {e}")))?;
    let opts_raw: String = r.get(22)?;
    let options: Vec<ProposalOption> = serde_json::from_str(&opts_raw)
        .map_err(|e| StoreError::Conflict(format!("invalid proposal options_json: {e}")))?;
    let started_mode_raw: Option<String> = r.get(40)?;
    Ok(RawProposal {
        id: r.get(0)?,
        workspace_id: r.get(1)?,
        no: r.get(2)?,
        title: r.get(3)?,
        status: parse_status(&r.get::<String>(4)?)?,
        source_kind: parse_source_kind(&r.get::<String>(5)?)?,
        source_quote: r.get(6)?,
        source_link: r.get(7)?,
        source_thread_key: r.get(8)?,
        source_external_ref: r.get(9)?,
        project_id: r.get(10)?,
        project_assign_mode: parse_project_assign_mode(&r.get::<String>(11)?)?,
        tags,
        suggested_tag: r.get(13)?,
        proposer_party_id: r.get(14)?,
        proposer_name: r.get(15)?,
        beneficiary_party_id: r.get(16)?,
        beneficiary_name: r.get(17)?,
        owner_party_id: r.get(18)?,
        owner_name: r.get(19)?,
        conclusion: r.get(20)?,
        known_context: r.get(21)?,
        options,
        recommendation: r.get(23)?,
        why_parked: r.get(24)?,
        capability_kind: parse_capability_kind(&r.get::<String>(25)?)?,
        capability_hint: r.get(26)?,
        capability_connect_target: r.get(27)?,
        wake_kind: parse_wake_kind(&r.get::<String>(28)?)?,
        wake_at: r.get(29)?,
        wake_lead_ms: r.get(30)?,
        wake_condition_label: r.get(31)?,
        wake_target_ref: r.get(32)?,
        wake_triggered_at: r.get(33)?,
        wake_trigger_note: r.get(34)?,
        snooze_until: r.get(35)?,
        occurrences: r.get(36)?,
        first_seen_at: r.get(37)?,
        last_mentioned_at: r.get(38)?,
        started_item_id: r.get(39)?,
        started_mode: started_mode_raw
            .as_deref()
            .map(parse_started_mode)
            .transpose()?,
        started_at: r.get(41)?,
        done_at: r.get(42)?,
        dismissed_at: r.get(43)?,
        dismiss_reason: r.get(44)?,
        archived_at: r.get(45)?,
        merged_into_id: r.get(46)?,
        parent_synthesis_reason: r.get(47)?,
        link_reason: r.get(48)?,
        origin_offer_message_id: r.get(49)?,
        origin_offer_id: r.get(50)?,
        created_by: r.get(51)?,
        created_at: r.get(52)?,
        updated_at: r.get(53)?,
    })
}

fn compute_attention(
    raw: &RawProposal,
    repetition_threshold: i64,
    now: i64,
) -> (bool, Option<ProposalAttentionReason>) {
    if raw.status != ProposalStatus::Resting {
        return (false, None);
    }
    if let Some(snooze_until) = raw.snooze_until
        && snooze_until > now
    {
        return (false, None);
    }
    if raw.wake_triggered_at.is_some() {
        return (true, Some(ProposalAttentionReason::EventTriggered));
    }
    if raw.snooze_until.is_some_and(|until| until <= now) {
        return (true, Some(ProposalAttentionReason::SnoozeExpired));
    }
    if raw.wake_kind != ProposalWakeKind::None
        && let Some(wake_at) = raw.wake_at
    {
        if wake_at <= now {
            return (true, Some(ProposalAttentionReason::WakeDue));
        }
        if wake_at.saturating_sub(std::cmp::max(raw.wake_lead_ms, 0)) <= now {
            return (true, Some(ProposalAttentionReason::DateSoon));
        }
    }
    if raw.occurrences >= repetition_threshold {
        return (true, Some(ProposalAttentionReason::Repeated));
    }
    (false, None)
}

fn into_view(
    raw: RawProposal,
    project_names: &HashMap<String, String>,
    item_titles: &HashMap<String, String>,
    repetition_threshold: i64,
    now: i64,
) -> ProposalView {
    let (attention_due, attention_reason) = compute_attention(&raw, repetition_threshold, now);
    let project_name = raw
        .project_id
        .as_ref()
        .and_then(|pid| project_names.get(pid).cloned());
    let started_item_title = raw
        .started_item_id
        .as_ref()
        .and_then(|iid| item_titles.get(iid).cloned());
    ProposalView {
        id: ProposalId::from(raw.id),
        workspace_id: WorkspaceId::from(raw.workspace_id),
        no: raw.no,
        code: format_proposal_code(raw.no),
        title: raw.title,
        status: raw.status,
        source_kind: raw.source_kind,
        source_quote: raw.source_quote,
        source_link: raw.source_link,
        source_thread_key: raw.source_thread_key,
        source_external_ref: raw.source_external_ref,
        project_id: raw.project_id.map(ProjectId::from),
        project_name,
        project_assign_mode: raw.project_assign_mode,
        tags: raw.tags,
        suggested_tag: raw.suggested_tag,
        proposer_party_id: raw.proposer_party_id.map(steve_types::PartyId::from),
        proposer_name: raw.proposer_name,
        beneficiary_party_id: raw.beneficiary_party_id.map(steve_types::PartyId::from),
        beneficiary_name: raw.beneficiary_name,
        owner_party_id: raw.owner_party_id.map(steve_types::PartyId::from),
        owner_name: raw.owner_name,
        conclusion: raw.conclusion,
        known_context: raw.known_context,
        options: raw.options,
        recommendation: raw.recommendation,
        why_parked: raw.why_parked,
        capability_kind: raw.capability_kind,
        capability_hint: raw.capability_hint,
        capability_connect_target: raw.capability_connect_target,
        wake_kind: raw.wake_kind,
        wake_at: raw.wake_at,
        wake_lead_ms: raw.wake_lead_ms,
        wake_condition_label: raw.wake_condition_label,
        wake_target_ref: raw.wake_target_ref,
        wake_triggered_at: raw.wake_triggered_at,
        wake_trigger_note: raw.wake_trigger_note,
        snooze_until: raw.snooze_until,
        occurrences: raw.occurrences,
        first_seen_at: raw.first_seen_at,
        last_mentioned_at: raw.last_mentioned_at,
        started_item_id: raw.started_item_id.map(ItemId::from),
        started_item_title,
        started_mode: raw.started_mode,
        started_at: raw.started_at,
        done_at: raw.done_at,
        dismissed_at: raw.dismissed_at,
        dismiss_reason: raw.dismiss_reason,
        archived_at: raw.archived_at,
        merged_into_id: raw.merged_into_id.map(ProposalId::from),
        parent_synthesis_reason: raw.parent_synthesis_reason,
        link_reason: raw.link_reason,
        origin_offer_message_id: raw
            .origin_offer_message_id
            .map(steve_types::MessageId::from),
        origin_offer_id: raw.origin_offer_id,
        attention_due,
        attention_reason,
        created_by: raw.created_by,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    }
}

fn load_project_names(r: &mut impl Read, ws: &str) -> Result<Vec<ProposalProjectOption>> {
    let rows = r.all(
        Query::select()
            .columns(["id", "name"])
            .from("projects")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("archived").eq(0_i64))
            .order_by("name", Order::Asc),
        |row| {
            Ok(ProposalProjectOption {
                id: ProjectId::from(row.get::<String>(0)?),
                name: row.get(1)?,
            })
        },
    )?;
    Ok(rows)
}

fn load_item_titles_for_ids(
    r: &mut impl Read,
    ws: &str,
    ids: &[&str],
) -> Result<HashMap<String, String>> {
    let mut unique: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for &id in ids {
        if !id.is_empty() && seen.insert(id) {
            unique.push(id);
        }
    }
    if unique.is_empty() {
        return Ok(HashMap::new());
    }
    let mut out = HashMap::with_capacity(unique.len());
    for chunk in unique.chunks(SQL_IN_CHUNK_SIZE) {
        let rows = r.all(
            Query::select()
                .columns(["id", "title"])
                .from("items")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").is_in(chunk.iter().copied())),
            |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
        )?;
        out.extend(rows);
    }
    Ok(out)
}

fn load_item_titles_for_raws(
    r: &mut impl Read,
    ws: &str,
    raws: &[RawProposal],
) -> Result<HashMap<String, String>> {
    let ids: Vec<&str> = raws
        .iter()
        .filter_map(|raw| raw.started_item_id.as_deref())
        .collect();
    load_item_titles_for_ids(r, ws, &ids)
}

fn load_project_names_for_ids(
    r: &mut impl Read,
    ws: &str,
    ids: &[&str],
) -> Result<HashMap<String, String>> {
    let mut unique: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for &id in ids {
        if !id.is_empty() && seen.insert(id) {
            unique.push(id);
        }
    }
    if unique.is_empty() {
        return Ok(HashMap::new());
    }
    let mut out = HashMap::with_capacity(unique.len());
    for chunk in unique.chunks(SQL_IN_CHUNK_SIZE) {
        let rows = r.all(
            Query::select()
                .columns(["id", "name"])
                .from("projects")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").is_in(chunk.iter().copied())),
            |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
        )?;
        out.extend(rows);
    }
    Ok(out)
}

pub fn verify_project_in_workspace(r: &mut impl Read, ws: &str, project_id: &str) -> Result<()> {
    verify_ws_row_exists(r, "projects", ws, project_id, "project_not_found")
}

pub fn verify_party_in_workspace(r: &mut impl Read, ws: &str, party_id: &str) -> Result<()> {
    verify_ws_row_exists(r, "parties", ws, party_id, "party_not_found")
}

fn verify_ws_row_exists(
    r: &mut impl Read,
    table: &'static str,
    ws: &str,
    id: &str,
    not_found_msg: &'static str,
) -> Result<()> {
    let found: Option<String> = r.one(
        Query::select()
            .column("id")
            .from(table)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id))
            .limit(1),
        |row| row.get(0),
    )?;
    if found.is_none() {
        return Err(StoreError::NotFound(not_found_msg));
    }
    Ok(())
}

/// Remove draft annotations for an item inside the caller's write transaction and emit `WorkEvent::Item`.
pub fn remove_draft_annotations(
    w: &mut W<'_>,
    ws: &str,
    item_id: &str,
    ids: &[String],
) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    let mut removed = 0_u64;
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        if chunk.is_empty() {
            continue;
        }
        let id_refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
        removed += w.exec(
            Query::delete()
                .from_table("annotations")
                .and_where(Expr::col("item_id").eq(item_id))
                .and_where(Expr::col("status").eq("draft"))
                .and_where(Expr::col("id").is_in(id_refs)),
        )?;
    }
    if removed > 0 {
        w.emit(DomainEvent::from(WorkEvent::Item {
            ws: WorkspaceId::from(ws),
            id: ItemId::from(item_id),
        }));
    }
    Ok(removed)
}

fn emit_proposal(w: &mut W<'_>, ws: &str, id: &str) {
    w.emit(DomainEvent::from(WorkEvent::Proposal {
        id: ProposalId::from(id),
        ws: WorkspaceId::from(ws),
    }));
}

fn hydrate_many(
    r: &mut impl Read,
    ws: &str,
    raws: Vec<RawProposal>,
    repetition_threshold: i64,
    now: i64,
) -> Result<Vec<ProposalView>> {
    if raws.is_empty() {
        return Ok(Vec::new());
    }
    let project_ids: Vec<&str> = raws
        .iter()
        .filter_map(|raw| raw.project_id.as_deref())
        .collect();
    let projects = load_project_names_for_ids(r, ws, &project_ids)?;
    let item_titles = load_item_titles_for_raws(r, ws, &raws)?;
    Ok(raws
        .into_iter()
        .map(|raw| into_view(raw, &projects, &item_titles, repetition_threshold, now))
        .collect())
}

fn hydrate_one(
    r: &mut impl Read,
    ws: &str,
    raw: RawProposal,
    repetition_threshold: i64,
    now: i64,
) -> Result<ProposalView> {
    let projects = match raw.project_id.as_deref() {
        Some(pid) => load_project_names_for_ids(r, ws, &[pid])?,
        None => HashMap::new(),
    };
    let item_titles = match raw.started_item_id.as_deref() {
        Some(iid) => load_item_titles_for_ids(r, ws, &[iid])?,
        None => HashMap::new(),
    };
    Ok(into_view(
        raw,
        &projects,
        &item_titles,
        repetition_threshold,
        now,
    ))
}

fn get_raw_proposal(r: &mut impl Read, ws: &str, id: &str) -> Result<RawProposal> {
    r.one(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
        read_raw_proposal,
    )?
    .ok_or(StoreError::NotFound("proposal_not_found"))
}

#[allow(clippy::too_many_arguments)]
fn record_audit(
    w: &mut W<'_>,
    ws: &str,
    proposal_id: Option<&str>,
    item_id: Option<&str>,
    action: ProposalAuditAction,
    title: &str,
    summary: &str,
    reason: &str,
    source_kind: &str,
    source_link: &str,
    actor: &str,
    undo_kind: Option<ProposalUndoKind>,
    undo_payload_json: Option<String>,
    now: i64,
) -> Result<ProposalAuditView> {
    let id = new_prefixed_id("paud");
    let undo_kind_str = undo_kind.map(ProposalUndoKind::as_str);
    w.exec(
        Query::insert()
            .into_table("proposal_audit_logs")
            .columns([
                "id",
                "workspace_id",
                "proposal_id",
                "item_id",
                "action",
                "title",
                "summary",
                "reason",
                "source_kind",
                "source_link",
                "actor",
                "undo_kind",
                "undo_payload_json",
                "undone_at",
                "created_at",
            ])
            .values_panic([
                id.as_str().into(),
                ws.into(),
                proposal_id.into(),
                item_id.into(),
                action.as_str().into(),
                title.into(),
                summary.into(),
                reason.into(),
                source_kind.into(),
                source_link.into(),
                actor.into(),
                undo_kind_str.into(),
                undo_payload_json.into(),
                Option::<i64>::None.into(),
                now.into(),
            ]),
    )?;
    Ok(ProposalAuditView {
        id,
        workspace_id: WorkspaceId::from(ws),
        proposal_id: proposal_id.map(ProposalId::from),
        item_id: item_id.map(ItemId::from),
        action,
        title: title.to_owned(),
        summary: summary.to_owned(),
        reason: reason.to_owned(),
        source_kind: source_kind.to_owned(),
        source_link: source_link.to_owned(),
        actor: actor.to_owned(),
        undo_kind,
        undoable: undo_kind.is_some(),
        undone_at: None,
        created_at: now,
    })
}

#[allow(clippy::too_many_arguments)]
fn upsert_link(
    w: &mut W<'_>,
    ws: &str,
    proposal_id: &str,
    target_kind: ProposalLinkTargetKind,
    target_id: &str,
    target_label: &str,
    link_role: ProposalLinkRole,
    match_mode: ProposalMatchMode,
    reason: &str,
    now: i64,
) -> Result<()> {
    if target_id.trim().is_empty() {
        return Ok(());
    }
    let id = new_prefixed_id("plnk");
    w.exec(
        Query::insert()
            .into_table("proposal_links")
            .columns([
                "id",
                "workspace_id",
                "proposal_id",
                "target_kind",
                "target_id",
                "target_label",
                "link_role",
                "match_mode",
                "reason",
                "created_at",
            ])
            .values_panic([
                id.as_str().into(),
                ws.into(),
                proposal_id.into(),
                target_kind.as_str().into(),
                target_id.into(),
                target_label.into(),
                link_role.as_str().into(),
                match_mode.as_str().into(),
                reason.into(),
                now.into(),
            ])
            .on_conflict(
                sea_query::OnConflict::columns([
                    "proposal_id",
                    "target_kind",
                    "target_id",
                    "link_role",
                ])
                .update_columns(["target_label", "match_mode", "reason"])
                .to_owned(),
            ),
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_mention(
    w: &mut W<'_>,
    ws: &str,
    proposal_id: &str,
    source_kind: ProposalSourceKind,
    source_quote: &str,
    source_link: &str,
    source_external_ref: Option<&str>,
    actor_party_id: Option<&str>,
    actor_name: &str,
    note: &str,
    now: i64,
) -> Result<()> {
    let id = new_prefixed_id("pmnt");
    w.exec(
        Query::insert()
            .into_table("proposal_mentions")
            .columns([
                "id",
                "workspace_id",
                "proposal_id",
                "source_kind",
                "source_quote",
                "source_link",
                "source_external_ref",
                "actor_party_id",
                "actor_name",
                "note",
                "mentioned_at",
            ])
            .values_panic([
                id.as_str().into(),
                ws.into(),
                proposal_id.into(),
                source_kind.as_str().into(),
                source_quote.into(),
                source_link.into(),
                source_external_ref.into(),
                actor_party_id.into(),
                actor_name.into(),
                note.into(),
                now.into(),
            ]),
    )?;
    Ok(())
}

/// Workspace Proposal Pool settings (defaulting safely when no row exists yet).
pub fn get_settings(r: &mut impl Read, ws: &str) -> Result<ProposalSettingsView> {
    Ok(r.one(
        Query::select()
            .columns([
                "workspace_id",
                "weekly_cap_mode",
                "weekly_cap_limit",
                "weekly_digest_enabled",
                "auto_archive_days",
                "repetition_wake_threshold",
                "last_digest_sent_at",
                "revision",
                "updated_by",
                "updated_at",
            ])
            .from("proposal_settings")
            .and_where(Expr::col("workspace_id").eq(ws)),
        |row| {
            Ok(ProposalSettingsView {
                workspace_id: WorkspaceId::from(row.get::<String>(0)?),
                weekly_cap_mode: parse_weekly_cap_mode(&row.get::<String>(1)?)?,
                weekly_cap_limit: row.get(2)?,
                weekly_digest_enabled: row.get::<i64>(3)? != 0,
                auto_archive_days: row.get(4)?,
                repetition_wake_threshold: row.get(5)?,
                last_digest_sent_at: row.get(6)?,
                revision: row.get(7)?,
                updated_by: row.get(8)?,
                updated_at: row.get(9)?,
            })
        },
    )?
    .unwrap_or(ProposalSettingsView {
        workspace_id: WorkspaceId::from(ws),
        weekly_cap_mode: ProposalWeeklyCapMode::Limit,
        weekly_cap_limit: DEFAULT_WEEKLY_AUTO_CAP,
        weekly_digest_enabled: true,
        auto_archive_days: DEFAULT_AUTO_ARCHIVE_DAYS,
        repetition_wake_threshold: DEFAULT_REPETITION_WAKE_THRESHOLD,
        last_digest_sent_at: None,
        revision: 0,
        updated_by: String::new(),
        updated_at: 0,
    }))
}

fn save_settings_row(
    w: &mut W<'_>,
    ws: &str,
    expected_revision: i64,
    settings: &ProposalSettingsView,
    now: i64,
) -> Result<()> {
    ensure_settings_row(w, ws, now)?;
    let updated = w.exec(
        Query::update()
            .table("proposal_settings")
            .values([
                ("weekly_cap_mode", settings.weekly_cap_mode.as_str().into()),
                ("weekly_cap_limit", settings.weekly_cap_limit.into()),
                (
                    "weekly_digest_enabled",
                    i64::from(settings.weekly_digest_enabled).into(),
                ),
                ("auto_archive_days", settings.auto_archive_days.into()),
                (
                    "repetition_wake_threshold",
                    settings.repetition_wake_threshold.into(),
                ),
                ("revision", settings.revision.into()),
                ("updated_by", settings.updated_by.as_str().into()),
                ("updated_at", settings.updated_at.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("revision").eq(expected_revision)),
    )?;
    if updated == 0 {
        return Err(StoreError::Conflict(
            "proposal_settings_changed_reload_first".into(),
        ));
    }
    Ok(())
}

/// Update workspace Proposal Pool settings with range bounds, optimistic revision check, and
/// undoable audit log.
pub fn update_settings(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    req: &UpdateProposalSettingsRequest,
    now: i64,
) -> Result<(ProposalSettingsView, Option<ProposalAuditView>)> {
    if !(MIN_WEEKLY_AUTO_CAP..=MAX_WEEKLY_AUTO_CAP).contains(&req.weekly_cap_limit) {
        return Err(StoreError::Rejected(format!(
            "weekly_cap_limit must be between {MIN_WEEKLY_AUTO_CAP} and {MAX_WEEKLY_AUTO_CAP}"
        )));
    }
    let before = get_settings(w, ws)?;
    if let Some(expected) = req.expected_revision
        && before.revision != expected
    {
        return Err(StoreError::Conflict(
            "proposal_settings_changed_reload_first".into(),
        ));
    }
    let auto_archive_days = req.auto_archive_days.unwrap_or(before.auto_archive_days);
    if !(MIN_AUTO_ARCHIVE_DAYS..=MAX_AUTO_ARCHIVE_DAYS).contains(&auto_archive_days) {
        return Err(StoreError::Rejected(format!(
            "auto_archive_days must be between {MIN_AUTO_ARCHIVE_DAYS} and {MAX_AUTO_ARCHIVE_DAYS}"
        )));
    }
    let repetition_wake_threshold = req
        .repetition_wake_threshold
        .unwrap_or(before.repetition_wake_threshold);
    if !(MIN_REPETITION_WAKE_THRESHOLD..=MAX_REPETITION_WAKE_THRESHOLD)
        .contains(&repetition_wake_threshold)
    {
        return Err(StoreError::Rejected(format!(
            "repetition_wake_threshold must be between {MIN_REPETITION_WAKE_THRESHOLD} and {MAX_REPETITION_WAKE_THRESHOLD}"
        )));
    }
    if before.revision > 0
        && before.weekly_cap_mode == req.weekly_cap_mode
        && before.weekly_cap_limit == req.weekly_cap_limit
        && before.weekly_digest_enabled == req.weekly_digest_enabled
        && before.auto_archive_days == auto_archive_days
        && before.repetition_wake_threshold == repetition_wake_threshold
    {
        return Ok((before, None));
    }

    let next = ProposalSettingsView {
        workspace_id: WorkspaceId::from(ws),
        weekly_cap_mode: req.weekly_cap_mode,
        weekly_cap_limit: req.weekly_cap_limit,
        weekly_digest_enabled: req.weekly_digest_enabled,
        auto_archive_days,
        repetition_wake_threshold,
        last_digest_sent_at: before.last_digest_sent_at,
        revision: before.revision + 1,
        updated_by: actor.to_owned(),
        updated_at: now,
    };
    save_settings_row(w, ws, before.revision, &next, now)?;
    let before_json = serde_json::to_string(&before)
        .map_err(|e| StoreError::Storage(format!("serialize proposal settings snapshot: {e}")))?;
    let summary = format!(
        "{}:{}->{}:{}",
        before.weekly_cap_mode.as_str(),
        before.weekly_cap_limit,
        next.weekly_cap_mode.as_str(),
        next.weekly_cap_limit
    );
    let audit = record_audit(
        w,
        ws,
        None,
        None,
        ProposalAuditAction::SettingsUpdated,
        "settings",
        &summary,
        "owner_updated_settings",
        "settings",
        "#/settings/proposals",
        actor,
        Some(ProposalUndoKind::RestoreSettings),
        Some(before_json),
        now,
    )?;
    emit_proposal(w, ws, "*");
    Ok((next, Some(audit)))
}

pub fn list_filter_rules(r: &mut impl Read, ws: &str) -> Result<Vec<ProposalFilterRuleView>> {
    r.all(
        Query::select()
            .columns([
                "id",
                "workspace_id",
                "rule_kind",
                "target_value",
                "reason",
                "enabled",
                "created_at",
            ])
            .from("proposal_filter_rules")
            .and_where(Expr::col("workspace_id").eq(ws))
            .order_by("created_at", Order::Desc),
        |row| {
            Ok(ProposalFilterRuleView {
                id: row.get(0)?,
                workspace_id: WorkspaceId::from(row.get::<String>(1)?),
                rule_kind: parse_filter_rule_kind(&row.get::<String>(2)?)?,
                target_value: row.get(3)?,
                reason: row.get(4)?,
                enabled: row.get::<i64>(5)? != 0,
                created_at: row.get(6)?,
            })
        },
    )
}

pub fn upsert_filter_rule(
    w: &mut W<'_>,
    ws: &str,
    req: &CreateProposalFilterRuleRequest,
    now: i64,
) -> Result<ProposalFilterRuleView> {
    let value = req.target_value.trim();
    if value.is_empty() && req.rule_kind != ProposalFilterRuleKind::ExcludeMaintenanceReview {
        return Err(StoreError::Rejected(
            "filter rule target_value required".into(),
        ));
    }
    let id = new_prefixed_id("pfr");
    w.exec(
        Query::insert()
            .into_table("proposal_filter_rules")
            .columns([
                "id",
                "workspace_id",
                "rule_kind",
                "target_value",
                "reason",
                "enabled",
                "created_at",
            ])
            .values_panic([
                id.as_str().into(),
                ws.into(),
                req.rule_kind.as_str().into(),
                value.into(),
                req.reason.trim().into(),
                1_i64.into(),
                now.into(),
            ])
            .on_conflict(
                sea_query::OnConflict::columns(["workspace_id", "rule_kind", "target_value"])
                    .update_columns(["reason", "enabled"])
                    .to_owned(),
            ),
    )?;
    let stored = find_rule(w, ws, req.rule_kind, value)?;
    emit_proposal(w, ws, "*");
    Ok(stored)
}

fn find_rule(
    r: &mut impl Read,
    ws: &str,
    kind: ProposalFilterRuleKind,
    target_value: &str,
) -> Result<ProposalFilterRuleView> {
    r.one(
        Query::select()
            .columns([
                "id",
                "workspace_id",
                "rule_kind",
                "target_value",
                "reason",
                "enabled",
                "created_at",
            ])
            .from("proposal_filter_rules")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("rule_kind").eq(kind.as_str()))
            .and_where(Expr::col("target_value").eq(target_value)),
        |row| {
            Ok(ProposalFilterRuleView {
                id: row.get(0)?,
                workspace_id: WorkspaceId::from(row.get::<String>(1)?),
                rule_kind: parse_filter_rule_kind(&row.get::<String>(2)?)?,
                target_value: row.get(3)?,
                reason: row.get(4)?,
                enabled: row.get::<i64>(5)? != 0,
                created_at: row.get(6)?,
            })
        },
    )?
    .ok_or_else(|| StoreError::NotFound("filter rule not found"))
}

pub fn delete_filter_rule(w: &mut W<'_>, ws: &str, id: &str) -> Result<bool> {
    let n = w.exec(
        Query::delete()
            .from_table("proposal_filter_rules")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
    )?;
    if n > 0 {
        emit_proposal(w, ws, "*");
    }
    Ok(n > 0)
}

fn check_filter_rules<'a>(
    rules: &'a [ProposalFilterRuleView],
    req: &CreateProposalRequest,
) -> Option<&'a ProposalFilterRuleView> {
    for rule in rules {
        if !rule.enabled {
            continue;
        }
        let matched = match rule.rule_kind {
            ProposalFilterRuleKind::ExcludeSourceKind => {
                rule.target_value == req.source_kind.as_str()
            }
            ProposalFilterRuleKind::ExcludeProject => req
                .project_id
                .as_ref()
                .is_some_and(|p| p.as_str() == rule.target_value),
            ProposalFilterRuleKind::ExcludeProposer => req
                .proposer_party_id
                .as_ref()
                .is_some_and(|p| p.as_str() == rule.target_value),
            ProposalFilterRuleKind::ExcludeMaintenanceReview => req.is_maintenance,
            ProposalFilterRuleKind::AutoArchiveTag => {
                req.tags.iter().any(|t| t == &rule.target_value)
            }
        };
        if matched {
            return Some(rule);
        }
    }
    None
}

fn find_deterministic_merge_target(
    r: &mut impl Read,
    ws: &str,
    req: &CreateProposalRequest,
) -> Result<Option<RawProposal>> {
    let candidates = r.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(
                Expr::col("status")
                    .eq(ProposalStatus::Resting.as_str())
                    .or(Expr::col("status").eq(ProposalStatus::Observing.as_str())),
            )
            .order_by("updated_at", Order::Desc),
        read_raw_proposal,
    )?;

    if let Some(ref ext) = req.source_external_ref
        && !ext.trim().is_empty()
        && let Some(hit) = candidates
            .iter()
            .find(|p| p.source_external_ref.as_deref() == Some(ext.as_str()))
    {
        return Ok(Some(clone_raw(hit)));
    }
    if let Some(ref target_id) = req.related_proposal_id
        && let Some(hit) = candidates.iter().find(|p| p.id == target_id.as_str())
    {
        return Ok(Some(clone_raw(hit)));
    }
    let norm_title = normalize_title(&req.title);
    if !norm_title.is_empty() {
        if let Some(ref thread_key) = req.source_thread_key
            && !thread_key.trim().is_empty()
            && let Some(hit) = candidates.iter().find(|p| {
                p.source_thread_key.as_deref() == Some(thread_key.as_str())
                    && normalize_title(&p.title) == norm_title
            })
        {
            return Ok(Some(clone_raw(hit)));
        }
        if let Some(ref party) = req.proposer_party_id
            && let Some(hit) = candidates.iter().find(|p| {
                p.proposer_party_id.as_deref() == Some(party.as_str())
                    && normalize_title(&p.title) == norm_title
            })
        {
            return Ok(Some(clone_raw(hit)));
        }
        if !req.proposer_name.trim().is_empty() {
            let pname = req.proposer_name.trim();
            if let Some(hit) = candidates.iter().find(|p| {
                p.proposer_party_id.is_none()
                    && p.proposer_name.trim() == pname
                    && normalize_title(&p.title) == norm_title
            }) {
                return Ok(Some(clone_raw(hit)));
            }
        }
    }
    Ok(None)
}

fn clone_raw(p: &RawProposal) -> RawProposal {
    RawProposal {
        id: p.id.clone(),
        workspace_id: p.workspace_id.clone(),
        no: p.no,
        title: p.title.clone(),
        status: p.status,
        source_kind: p.source_kind,
        source_quote: p.source_quote.clone(),
        source_link: p.source_link.clone(),
        source_thread_key: p.source_thread_key.clone(),
        source_external_ref: p.source_external_ref.clone(),
        project_id: p.project_id.clone(),
        project_assign_mode: p.project_assign_mode,
        tags: p.tags.clone(),
        suggested_tag: p.suggested_tag.clone(),
        proposer_party_id: p.proposer_party_id.clone(),
        proposer_name: p.proposer_name.clone(),
        beneficiary_party_id: p.beneficiary_party_id.clone(),
        beneficiary_name: p.beneficiary_name.clone(),
        owner_party_id: p.owner_party_id.clone(),
        owner_name: p.owner_name.clone(),
        conclusion: p.conclusion.clone(),
        known_context: p.known_context.clone(),
        options: p.options.clone(),
        recommendation: p.recommendation.clone(),
        why_parked: p.why_parked.clone(),
        capability_kind: p.capability_kind,
        capability_hint: p.capability_hint.clone(),
        capability_connect_target: p.capability_connect_target.clone(),
        wake_kind: p.wake_kind,
        wake_at: p.wake_at,
        wake_lead_ms: p.wake_lead_ms,
        wake_condition_label: p.wake_condition_label.clone(),
        wake_target_ref: p.wake_target_ref.clone(),
        wake_triggered_at: p.wake_triggered_at,
        wake_trigger_note: p.wake_trigger_note.clone(),
        snooze_until: p.snooze_until,
        occurrences: p.occurrences,
        first_seen_at: p.first_seen_at,
        last_mentioned_at: p.last_mentioned_at,
        started_item_id: p.started_item_id.clone(),
        started_mode: p.started_mode,
        started_at: p.started_at,
        done_at: p.done_at,
        dismissed_at: p.dismissed_at,
        dismiss_reason: p.dismiss_reason.clone(),
        archived_at: p.archived_at,
        merged_into_id: p.merged_into_id.clone(),
        parent_synthesis_reason: p.parent_synthesis_reason.clone(),
        link_reason: p.link_reason.clone(),
        origin_offer_message_id: p.origin_offer_message_id.clone(),
        origin_offer_id: p.origin_offer_id.clone(),
        created_by: p.created_by.clone(),
        created_at: p.created_at,
        updated_at: p.updated_at,
    }
}

fn count_weekly_auto_used(r: &mut impl Read, ws: &str, now: i64) -> Result<i64> {
    let cutoff = now - WEEKLY_CAP_WINDOW_MS;
    r.one(
        Query::select()
            .expr(Expr::col("id").count())
            .from("proposal_audit_logs")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("action").eq(ProposalAuditAction::AutoIngested.as_str()))
            .and_where(Expr::col("created_at").gte(cutoff)),
        |row| row.get(0),
    )
    .map(|v| v.unwrap_or(0))
}

fn ensure_settings_row(w: &mut W<'_>, ws: &str, now: i64) -> Result<()> {
    w.exec(
        Query::insert()
            .into_table("proposal_settings")
            .columns([
                "workspace_id",
                "weekly_cap_mode",
                "weekly_cap_limit",
                "weekly_digest_enabled",
                "auto_archive_days",
                "repetition_wake_threshold",
                "last_digest_sent_at",
                "next_no",
                "revision",
                "updated_by",
                "updated_at",
            ])
            .values_panic([
                ws.into(),
                ProposalWeeklyCapMode::Limit.as_str().into(),
                DEFAULT_WEEKLY_AUTO_CAP.into(),
                1_i64.into(),
                DEFAULT_AUTO_ARCHIVE_DAYS.into(),
                DEFAULT_REPETITION_WAKE_THRESHOLD.into(),
                Option::<i64>::None.into(),
                1_i64.into(),
                0_i64.into(),
                "".into(),
                now.into(),
            ])
            .on_conflict(
                sea_query::OnConflict::column("workspace_id")
                    .do_nothing()
                    .to_owned(),
            ),
    )?;
    Ok(())
}

fn next_proposal_no(w: &mut W<'_>, ws: &str, now: i64) -> Result<i64> {
    ensure_settings_row(w, ws, now)?;
    let allocated_after: i64 = w
        .one(
            Query::update()
                .table("proposal_settings")
                .value("next_no", Expr::col("next_no").add(1_i64))
                .and_where(Expr::col("workspace_id").eq(ws))
                .returning_col("next_no"),
            |row| row.get(0),
        )?
        .ok_or_else(|| {
            StoreError::Storage("proposal_settings missing during next_no allocation".into())
        })?;
    Ok(allocated_after - 1)
}

/// Ingest a proposal from any supported exit (offer park, item delivery, channel message, mail,
/// feedback, review, flow, Steve discovery, manual entry, or migration import).
pub fn ingest_proposal(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    req: &CreateProposalRequest,
    now: i64,
) -> Result<IngestProposalResponse> {
    let title = req.title.trim();
    if title.is_empty() {
        return Err(StoreError::Rejected(
            "proposal title must not be empty".into(),
        ));
    }
    if let Some(ref pid) = req.project_id {
        verify_project_in_workspace(w, ws, pid.as_str())?;
    }
    if let Some(ref pid) = req.proposer_party_id {
        verify_party_in_workspace(w, ws, pid.as_str())?;
    }
    if let Some(ref pid) = req.beneficiary_party_id {
        verify_party_in_workspace(w, ws, pid.as_str())?;
    }
    if let Some(ref pid) = req.owner_party_id {
        verify_party_in_workspace(w, ws, pid.as_str())?;
    }
    if let Some(ref iid) = req.related_item_id {
        verify_ws_row_exists(w, "items", ws, iid.as_str(), "item_not_found")?;
    }
    if let Some(ref pid) = req.related_proposal_id {
        verify_ws_row_exists(w, "proposals", ws, pid.as_str(), "proposal_not_found")?;
    }
    let settings = get_settings(w, ws)?;

    if req.is_maintenance {
        let reason = if req.maintenance_reason.trim().is_empty() {
            "maintenance_change".to_owned()
        } else {
            req.maintenance_reason.trim().to_owned()
        };
        let audit = record_audit(
            w,
            ws,
            None,
            req.related_item_id.as_ref().map(|i| i.as_str()),
            ProposalAuditAction::SkippedMaintenance,
            title,
            req.source_quote.trim(),
            &reason,
            req.source_kind.as_str(),
            req.source_link.trim(),
            actor,
            None,
            None,
            now,
        )?;
        return Ok(IngestProposalResponse {
            outcome: ProposalIngestOutcome::SkippedMaintenance,
            proposal: None,
            audit,
        });
    }

    if req.is_auto {
        let rules = list_filter_rules(w, ws)?;
        if let Some(matched_rule) = check_filter_rules(&rules, req) {
            let reason = if matched_rule.reason.trim().is_empty() {
                matched_rule.rule_kind.as_str().to_owned()
            } else {
                matched_rule.reason.clone()
            };
            let audit = record_audit(
                w,
                ws,
                None,
                req.related_item_id.as_ref().map(|i| i.as_str()),
                ProposalAuditAction::SkippedMaintenance,
                title,
                req.source_quote.trim(),
                &reason,
                req.source_kind.as_str(),
                req.source_link.trim(),
                actor,
                None,
                None,
                now,
            )?;
            return Ok(IngestProposalResponse {
                outcome: ProposalIngestOutcome::SkippedFilterRule,
                proposal: None,
                audit,
            });
        }
    }

    if let Some(existing) = find_deterministic_merge_target(w, ws, req)? {
        // Idempotent guard only when the exact same origin offer card is clicked twice.
        if req.origin_offer_message_id.is_some()
            && req.origin_offer_message_id.as_ref().map(|m| m.as_str())
                == existing.origin_offer_message_id.as_deref()
            && req.origin_offer_id == existing.origin_offer_id
        {
            let view = hydrate_one(w, ws, existing, settings.repetition_wake_threshold, now)?;
            let audits = list_audit_logs(w, ws, 1)?;
            let audit = audits.into_iter().next().unwrap_or(ProposalAuditView {
                id: String::new(),
                workspace_id: WorkspaceId::from(ws),
                proposal_id: Some(view.id.clone()),
                item_id: None,
                action: ProposalAuditAction::MergedOccurrence,
                title: view.title.clone(),
                summary: String::new(),
                reason: "idempotent_offer_park".into(),
                source_kind: req.source_kind.as_str().into(),
                source_link: req.source_link.clone(),
                actor: actor.to_owned(),
                undo_kind: None,
                undoable: false,
                undone_at: None,
                created_at: now,
            });
            return Ok(IngestProposalResponse {
                outcome: ProposalIngestOutcome::MergedExisting,
                proposal: Some(view),
                audit,
            });
        }

        let new_occurrences = existing.occurrences + 1;
        let crossed_repetition = existing.occurrences < settings.repetition_wake_threshold
            && new_occurrences >= settings.repetition_wake_threshold;
        let next_status = if existing.status == ProposalStatus::Observing {
            ProposalStatus::Resting
        } else {
            existing.status
        };
        let snooze_until = if crossed_repetition {
            None
        } else {
            existing.snooze_until
        };

        let mut merged_tags = existing.tags.clone();
        for tag in &req.tags {
            let trimmed = tag.trim();
            if !trimmed.is_empty() && !merged_tags.iter().any(|t| t == trimmed) {
                merged_tags.push(trimmed.to_owned());
            }
        }
        let tags_json = serde_json::to_string(&merged_tags)
            .map_err(|e| StoreError::Storage(format!("serialize proposal tags: {e}")))?;
        let merged_context = if req.known_context.trim().is_empty() {
            existing.known_context.clone()
        } else if existing.known_context.trim().is_empty() {
            req.known_context.trim().to_owned()
        } else if !existing.known_context.contains(req.known_context.trim()) {
            format!("{}\n\n{}", existing.known_context, req.known_context.trim())
        } else {
            existing.known_context.clone()
        };

        w.exec(
            Query::update()
                .table("proposals")
                .values([
                    ("status", next_status.as_str().into()),
                    ("occurrences", new_occurrences.into()),
                    ("last_mentioned_at", now.into()),
                    ("tags_json", tags_json.into()),
                    ("known_context", merged_context.into()),
                    ("snooze_until", snooze_until.into()),
                    ("updated_at", now.into()),
                ])
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(&existing.id)),
        )?;

        insert_mention(
            w,
            ws,
            &existing.id,
            req.source_kind,
            req.source_quote.trim(),
            req.source_link.trim(),
            req.source_external_ref.as_deref(),
            req.proposer_party_id.as_ref().map(|p| p.as_str()),
            req.proposer_name.trim(),
            &req.why_parked,
            now,
        )?;
        if let Some(ref item_id) = req.related_item_id {
            upsert_link(
                w,
                ws,
                &existing.id,
                ProposalLinkTargetKind::Item,
                item_id.as_str(),
                item_id.as_str(),
                ProposalLinkRole::Related,
                ProposalMatchMode::Deterministic,
                &req.link_reason,
                now,
            )?;
        }
        let merge_audit = record_audit(
            w,
            ws,
            Some(&existing.id),
            req.related_item_id.as_ref().map(|i| i.as_str()),
            ProposalAuditAction::MergedOccurrence,
            &existing.title,
            req.source_quote.trim(),
            &format!("occurrences={new_occurrences}"),
            req.source_kind.as_str(),
            req.source_link.trim(),
            actor,
            None,
            None,
            now,
        )?;
        if crossed_repetition {
            record_audit(
                w,
                ws,
                Some(&existing.id),
                None,
                ProposalAuditAction::Woken,
                &existing.title,
                &format!("occurrences={new_occurrences}"),
                "repetition_threshold_reached",
                req.source_kind.as_str(),
                req.source_link.trim(),
                "steve",
                None,
                None,
                now,
            )?;
        }
        emit_proposal(w, ws, &existing.id);
        let refreshed = get_raw_proposal(w, ws, &existing.id)?;
        let view = hydrate_one(w, ws, refreshed, settings.repetition_wake_threshold, now)?;
        return Ok(IngestProposalResponse {
            outcome: ProposalIngestOutcome::MergedExisting,
            proposal: Some(view),
            audit: merge_audit,
        });
    }

    let overflowed = req.is_auto
        && settings.weekly_cap_mode == ProposalWeeklyCapMode::Limit
        && count_weekly_auto_used(w, ws, now)? >= settings.weekly_cap_limit;
    let initial_status = if overflowed {
        ProposalStatus::Observing
    } else {
        ProposalStatus::Resting
    };
    let no = next_proposal_no(w, ws, now)?;
    let id = new_prefixed_id("prop");
    let project_assign_mode = req.project_assign_mode.unwrap_or_else(|| {
        if req.project_id.is_some() {
            ProposalProjectAssignMode::Deterministic
        } else {
            ProposalProjectAssignMode::Unassigned
        }
    });
    let tags: Vec<String> = req
        .tags
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    let tags_json = serde_json::to_string(&tags)
        .map_err(|e| StoreError::Storage(format!("serialize tags: {e}")))?;
    let options_json = serde_json::to_string(&req.options)
        .map_err(|e| StoreError::Storage(format!("serialize options: {e}")))?;
    let capability_kind = req.capability_kind.unwrap_or(ProposalCapabilityKind::CanDo);
    let wake_kind = req.wake_kind.unwrap_or(ProposalWakeKind::None);
    let default_wake_lead_ms = if matches!(
        wake_kind,
        ProposalWakeKind::Date | ProposalWakeKind::CalendarDay
    ) {
        steve_types::DEFAULT_CALENDAR_WAKE_LEAD_MS
    } else {
        0
    };
    let wake_lead_ms = req.wake_lead_ms.unwrap_or(default_wake_lead_ms);
    let conclusion = if req.conclusion.trim().is_empty() {
        req.recommendation.trim().to_owned()
    } else {
        req.conclusion.trim().to_owned()
    };

    w.exec(
        Query::insert()
            .into_table("proposals")
            .columns(all_proposal_columns())
            .values_panic([
                id.as_str().into(),
                ws.into(),
                no.into(),
                title.into(),
                initial_status.as_str().into(),
                req.source_kind.as_str().into(),
                req.source_quote.trim().into(),
                req.source_link.trim().into(),
                req.source_thread_key.as_deref().into(),
                req.source_external_ref.as_deref().into(),
                req.project_id.as_ref().map(|p| p.as_str()).into(),
                project_assign_mode.as_str().into(),
                tags_json.into(),
                req.suggested_tag
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .into(),
                req.proposer_party_id.as_ref().map(|p| p.as_str()).into(),
                req.proposer_name.trim().into(),
                req.beneficiary_party_id.as_ref().map(|p| p.as_str()).into(),
                req.beneficiary_name.trim().into(),
                req.owner_party_id.as_ref().map(|p| p.as_str()).into(),
                req.owner_name.trim().into(),
                conclusion.into(),
                req.known_context.trim().into(),
                options_json.into(),
                req.recommendation.trim().into(),
                req.why_parked.trim().into(),
                capability_kind.as_str().into(),
                req.capability_hint.trim().into(),
                req.capability_connect_target.as_deref().into(),
                wake_kind.as_str().into(),
                req.wake_at.into(),
                wake_lead_ms.into(),
                req.wake_condition_label.trim().into(),
                req.wake_target_ref.as_deref().into(),
                Option::<i64>::None.into(),
                "".into(),
                Option::<i64>::None.into(),
                1_i64.into(),
                now.into(),
                now.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                Option::<i64>::None.into(),
                Option::<i64>::None.into(),
                Option::<i64>::None.into(),
                Option::<String>::None.into(),
                Option::<i64>::None.into(),
                Option::<String>::None.into(),
                Option::<String>::None.into(),
                req.link_reason.trim().into(),
                req.origin_offer_message_id
                    .as_ref()
                    .map(|m| m.as_str())
                    .into(),
                req.origin_offer_id.as_deref().into(),
                actor.into(),
                now.into(),
                now.into(),
            ]),
    )?;

    insert_mention(
        w,
        ws,
        &id,
        req.source_kind,
        req.source_quote.trim(),
        req.source_link.trim(),
        req.source_external_ref.as_deref(),
        req.proposer_party_id.as_ref().map(|p| p.as_str()),
        req.proposer_name.trim(),
        req.why_parked.trim(),
        now,
    )?;

    if let Some(ref item_id) = req.related_item_id {
        upsert_link(
            w,
            ws,
            &id,
            ProposalLinkTargetKind::Item,
            item_id.as_str(),
            item_id.as_str(),
            ProposalLinkRole::Related,
            ProposalMatchMode::Deterministic,
            &req.link_reason,
            now,
        )?;
    }
    if let Some(ref pid) = req.related_proposal_id {
        let mode = if req.link_reason.trim().is_empty() {
            ProposalMatchMode::Deterministic
        } else {
            ProposalMatchMode::Model
        };
        upsert_link(
            w,
            ws,
            &id,
            ProposalLinkTargetKind::Proposal,
            pid.as_str(),
            pid.as_str(),
            ProposalLinkRole::Related,
            mode,
            &req.link_reason,
            now,
        )?;
    }

    let (outcome, audit_action, undo_kind, audit_reason) = if overflowed {
        (
            ProposalIngestOutcome::CreatedObserving,
            ProposalAuditAction::OverflowObserving,
            Some(ProposalUndoKind::PullObserving),
            "weekly_cap_exceeded",
        )
    } else if req.is_auto {
        (
            ProposalIngestOutcome::CreatedResting,
            ProposalAuditAction::AutoIngested,
            None,
            "auto_ingested",
        )
    } else {
        (
            ProposalIngestOutcome::CreatedResting,
            ProposalAuditAction::Recorded,
            None,
            "recorded_in_pool",
        )
    };

    let audit = record_audit(
        w,
        ws,
        Some(&id),
        req.related_item_id.as_ref().map(|i| i.as_str()),
        audit_action,
        title,
        req.why_parked.trim(),
        audit_reason,
        req.source_kind.as_str(),
        req.source_link.trim(),
        actor,
        undo_kind,
        None,
        now,
    )?;
    emit_proposal(w, ws, &id);
    let raw = get_raw_proposal(w, ws, &id)?;
    let view = hydrate_one(w, ws, raw, settings.repetition_wake_threshold, now)?;
    Ok(IngestProposalResponse {
        outcome,
        proposal: Some(view),
        audit,
    })
}

/// Read the workspace's Proposal Pool split into attention, resting, observing, started/closed, and cleanup hint.
pub fn list_proposals(r: &mut impl Read, ws: &str, now: i64) -> Result<ProposalListResponse> {
    let settings = get_settings(r, ws)?;
    let project_options = load_project_names(r, ws)?;
    let project_names: HashMap<String, String> = project_options
        .iter()
        .map(|p| (p.id.as_str().to_owned(), p.name.clone()))
        .collect();
    let weekly_auto_used = count_weekly_auto_used(r, ws, now)?;

    let raws = r.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .order_by("updated_at", Order::Desc),
        read_raw_proposal,
    )?;
    let item_titles = load_item_titles_for_raws(r, ws, &raws)?;

    let mut attention = Vec::new();
    let mut resting = Vec::new();
    let mut observing = Vec::new();
    let mut started_or_closed = Vec::new();
    let mut unassigned_count: u32 = 0;
    let stale_cutoff = now - STALE_CLEANUP_PROMPT_DAYS * DAY_MS;
    let mut stale_count: u32 = 0;

    for raw in raws {
        let view = into_view(
            raw,
            &project_names,
            &item_titles,
            settings.repetition_wake_threshold,
            now,
        );
        match view.status {
            ProposalStatus::Resting => {
                if view.project_id.is_none() {
                    unassigned_count += 1;
                }
                if view.last_mentioned_at <= stale_cutoff {
                    stale_count += 1;
                }
                if view.attention_due {
                    attention.push(view);
                } else {
                    resting.push(view);
                }
            }
            ProposalStatus::Observing => {
                observing.push(view);
            }
            ProposalStatus::Started
            | ProposalStatus::Done
            | ProposalStatus::Dismissed
            | ProposalStatus::Archived => {
                started_or_closed.push(view);
            }
            ProposalStatus::Merged => {}
        }
    }

    attention.sort_by(|a, b| {
        b.occurrences
            .cmp(&a.occurrences)
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
    let attention_total = attention.len() as u32;

    let stale_cleanup_hint = if stale_count as usize >= STALE_CLEANUP_MIN_COUNT {
        Some(ProposalCleanupHint {
            stale_count,
            threshold_days: STALE_CLEANUP_PROMPT_DAYS as u32,
        })
    } else {
        None
    };

    Ok(ProposalListResponse {
        attention,
        attention_total,
        resting,
        observing,
        started_or_closed,
        projects: project_options,
        unassigned_count,
        stale_cleanup_hint,
        weekly_auto_used: weekly_auto_used as u32,
        settings,
    })
}

pub fn get_detail(
    r: &mut impl Read,
    ws: &str,
    id: &str,
    now: i64,
) -> Result<ProposalDetailResponse> {
    let settings = get_settings(r, ws)?;
    let raw = get_raw_proposal(r, ws, id)?;
    let proposal = hydrate_one(r, ws, raw, settings.repetition_wake_threshold, now)?;

    let links = r.all(
        Query::select()
            .columns([
                "id",
                "proposal_id",
                "target_kind",
                "target_id",
                "target_label",
                "link_role",
                "match_mode",
                "reason",
                "created_at",
            ])
            .from("proposal_links")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("proposal_id").eq(id))
            .order_by("created_at", Order::Desc),
        |row| {
            Ok(ProposalLinkView {
                id: row.get(0)?,
                proposal_id: ProposalId::from(row.get::<String>(1)?),
                target_kind: parse_link_target_kind(&row.get::<String>(2)?)?,
                target_id: row.get(3)?,
                target_label: row.get(4)?,
                link_role: parse_link_role(&row.get::<String>(5)?)?,
                match_mode: parse_match_mode(&row.get::<String>(6)?)?,
                reason: row.get(7)?,
                created_at: row.get(8)?,
            })
        },
    )?;

    let mentions = r.all(
        Query::select()
            .columns([
                "id",
                "proposal_id",
                "source_kind",
                "source_quote",
                "source_link",
                "source_external_ref",
                "actor_party_id",
                "actor_name",
                "note",
                "mentioned_at",
            ])
            .from("proposal_mentions")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("proposal_id").eq(id))
            .order_by("mentioned_at", Order::Desc),
        |row| {
            Ok(ProposalMentionView {
                id: row.get(0)?,
                proposal_id: ProposalId::from(row.get::<String>(1)?),
                source_kind: parse_source_kind(&row.get::<String>(2)?)?,
                source_quote: row.get(3)?,
                source_link: row.get(4)?,
                source_external_ref: row.get(5)?,
                actor_party_id: row
                    .get::<Option<String>>(6)?
                    .map(steve_types::PartyId::from),
                actor_name: row.get(7)?,
                note: row.get(8)?,
                mentioned_at: row.get(9)?,
            })
        },
    )?;

    let external_links = list_external_links(r, ws, id)?;

    let mut related_ids: HashSet<String> = links
        .iter()
        .filter(|l| l.target_kind == ProposalLinkTargetKind::Proposal)
        .map(|l| l.target_id.clone())
        .collect();
    if let Some(ref pid) = proposal.merged_into_id {
        related_ids.insert(pid.as_str().to_owned());
    }
    let mut related_raws = Vec::new();
    for rid in related_ids {
        if let Ok(r_raw) = get_raw_proposal(r, ws, &rid) {
            related_raws.push(r_raw);
        }
    }
    let related_proposals =
        hydrate_many(r, ws, related_raws, settings.repetition_wake_threshold, now)?;

    Ok(ProposalDetailResponse {
        proposal,
        links,
        mentions,
        external_links,
        related_proposals,
    })
}

pub fn list_external_links(
    r: &mut impl Read,
    ws: &str,
    proposal_id: &str,
) -> Result<Vec<ProposalExternalLinkView>> {
    r.all(
        Query::select()
            .columns([
                "id",
                "proposal_id",
                "provider",
                "external_id",
                "external_url",
                "remote_state",
                "sync_status",
                "last_error",
                "last_synced_at",
            ])
            .from("proposal_external_links")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("proposal_id").eq(proposal_id))
            .order_by("last_synced_at", Order::Desc),
        |row| {
            Ok(ProposalExternalLinkView {
                id: row.get(0)?,
                proposal_id: ProposalId::from(row.get::<String>(1)?),
                provider: parse_ext_provider(&row.get::<String>(2)?)?,
                external_id: row.get(3)?,
                external_url: row.get(4)?,
                remote_state: parse_ext_state(&row.get::<String>(5)?)?,
                sync_status: parse_ext_sync_status(&row.get::<String>(6)?)?,
                last_error: row.get(7)?,
                last_synced_at: row.get(8)?,
            })
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_external_link(
    w: &mut W<'_>,
    ws: &str,
    proposal_id: &str,
    provider: ProposalExternalProvider,
    external_id: &str,
    external_url: &str,
    remote_state: ProposalExternalRemoteState,
    sync_status: ProposalExternalSyncStatus,
    last_error: &str,
    now: i64,
) -> Result<ProposalExternalLinkView> {
    let id = new_prefixed_id("pext");
    w.exec(
        Query::insert()
            .into_table("proposal_external_links")
            .columns([
                "id",
                "workspace_id",
                "proposal_id",
                "provider",
                "external_id",
                "external_url",
                "remote_state",
                "sync_status",
                "last_error",
                "last_synced_at",
            ])
            .values_panic([
                id.as_str().into(),
                ws.into(),
                proposal_id.into(),
                provider.as_str().into(),
                external_id.into(),
                external_url.into(),
                remote_state.as_str().into(),
                sync_status.as_str().into(),
                last_error.into(),
                now.into(),
            ])
            .on_conflict(
                sea_query::OnConflict::columns(["proposal_id", "provider", "external_id"])
                    .update_columns([
                        "external_url",
                        "remote_state",
                        "sync_status",
                        "last_error",
                        "last_synced_at",
                    ])
                    .to_owned(),
            ),
    )?;
    record_audit(
        w,
        ws,
        Some(proposal_id),
        None,
        ProposalAuditAction::ExternalSynced,
        external_id,
        external_url,
        provider.as_str(),
        provider.as_str(),
        external_url,
        "plugin",
        None,
        None,
        now,
    )?;
    emit_proposal(w, ws, proposal_id);
    let links = list_external_links(w, ws, proposal_id)?;
    links
        .into_iter()
        .find(|l| l.provider == provider && l.external_id == external_id)
        .ok_or_else(|| StoreError::NotFound("external link missing after upsert"))
}

pub fn find_by_external_id(
    r: &mut impl Read,
    ws: &str,
    provider: ProposalExternalProvider,
    external_id: &str,
    now: i64,
) -> Result<Option<ProposalView>> {
    let pid: Option<String> = r.one(
        Query::select()
            .column("proposal_id")
            .from("proposal_external_links")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("provider").eq(provider.as_str()))
            .and_where(Expr::col("external_id").eq(external_id)),
        |row| row.get(0),
    )?;
    let Some(pid) = pid else {
        return Ok(None);
    };
    let settings = get_settings(r, ws)?;
    let raw = get_raw_proposal(r, ws, &pid)?;
    Ok(Some(hydrate_one(
        r,
        ws,
        raw,
        settings.repetition_wake_threshold,
        now,
    )?))
}

pub fn update_proposal(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    req: &UpdateProposalRequest,
    now: i64,
) -> Result<ProposalView> {
    let settings = get_settings(w, ws)?;
    let mut raw = get_raw_proposal(w, ws, id)?;
    if let Some(ref title) = req.title {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(StoreError::Rejected(
                "proposal title must not be empty".into(),
            ));
        }
        raw.title = trimmed.to_owned();
    }
    if let Some(ref proj) = req.project_id {
        if let Some(pid) = proj {
            verify_project_in_workspace(w, ws, pid.as_str())?;
        }
        raw.project_id = proj.as_ref().map(|p| p.as_str().to_owned());
        raw.project_assign_mode = if raw.project_id.is_some() {
            ProposalProjectAssignMode::Manual
        } else {
            ProposalProjectAssignMode::Unassigned
        };
    }
    if let Some(ref next_tags) = req.tags {
        raw.tags = next_tags
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    if req.accept_suggested_tag {
        if let Some(sug) = raw.suggested_tag.take()
            && !sug.trim().is_empty()
            && !raw.tags.iter().any(|t| t == sug.trim())
        {
            raw.tags.push(sug.trim().to_owned());
        }
    } else if req.clear_suggested_tag {
        raw.suggested_tag = None;
    }
    if let Some(wake_kind) = req.wake_kind {
        raw.wake_kind = wake_kind;
    }
    if let Some(wake_at) = req.wake_at {
        raw.wake_at = wake_at;
    }
    if let Some(lead) = req.wake_lead_ms {
        raw.wake_lead_ms = std::cmp::max(lead, 0);
    }
    if let Some(ref label) = req.wake_condition_label {
        raw.wake_condition_label = label.as_deref().map(str::trim).unwrap_or("").to_owned();
    }
    if let Some(ref target_ref) = req.wake_target_ref {
        raw.wake_target_ref = target_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
    }
    if let Some(ref owner_id) = req.owner_party_id {
        if let Some(pid) = owner_id {
            verify_party_in_workspace(w, ws, pid.as_str())?;
        }
        raw.owner_party_id = owner_id.as_ref().map(|p| p.as_str().to_owned());
    }
    if let Some(ref owner_name) = req.owner_name {
        raw.owner_name = owner_name.trim().to_owned();
    }
    if let Some(ref why) = req.why_parked {
        raw.why_parked = why.trim().to_owned();
    }

    let tags_json = serde_json::to_string(&raw.tags)
        .map_err(|e| StoreError::Storage(format!("serialize tags: {e}")))?;
    w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("title", raw.title.as_str().into()),
                ("project_id", raw.project_id.as_deref().into()),
                (
                    "project_assign_mode",
                    raw.project_assign_mode.as_str().into(),
                ),
                ("tags_json", tags_json.into()),
                ("suggested_tag", raw.suggested_tag.as_deref().into()),
                ("wake_kind", raw.wake_kind.as_str().into()),
                ("wake_at", raw.wake_at.into()),
                ("wake_lead_ms", raw.wake_lead_ms.into()),
                (
                    "wake_condition_label",
                    raw.wake_condition_label.as_str().into(),
                ),
                ("wake_target_ref", raw.wake_target_ref.as_deref().into()),
                ("owner_party_id", raw.owner_party_id.as_deref().into()),
                ("owner_name", raw.owner_name.as_str().into()),
                ("why_parked", raw.why_parked.as_str().into()),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
    )?;
    emit_proposal(w, ws, id);
    let updated = get_raw_proposal(w, ws, id)?;
    hydrate_one(w, ws, updated, settings.repetition_wake_threshold, now)
}

pub fn choose_option(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    option_id: &str,
    now: i64,
) -> Result<ProposalView> {
    let settings = get_settings(w, ws)?;
    let mut raw = get_raw_proposal(w, ws, id)?;
    if !raw.options.iter().any(|o| o.id == option_id) {
        return Err(StoreError::NotFound("proposal_option_not_found"));
    }
    for opt in &mut raw.options {
        opt.chosen = opt.id == option_id;
    }
    let options_json = serde_json::to_string(&raw.options)
        .map_err(|e| StoreError::Storage(format!("serialize options: {e}")))?;
    w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("options_json", options_json.into()),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id)),
    )?;
    emit_proposal(w, ws, id);
    let updated = get_raw_proposal(w, ws, id)?;
    hydrate_one(w, ws, updated, settings.repetition_wake_threshold, now)
}

pub fn snooze_proposal(
    w: &mut W<'_>,
    ws: &str,
    id: &str,
    until_ms: Option<i64>,
    now: i64,
) -> Result<ProposalView> {
    let settings = get_settings(w, ws)?;
    let raw = get_raw_proposal(w, ws, id)?;
    if !matches!(
        raw.status,
        ProposalStatus::Resting | ProposalStatus::Observing
    ) {
        return Err(StoreError::Conflict(format!(
            "proposal {id} cannot be snoozed from status {}",
            raw.status.as_str()
        )));
    }
    let next_until = until_ms.unwrap_or(now + DEFAULT_SNOOZE_MS);
    let updated_rows = w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("snooze_until", Some(next_until).into()),
                ("wake_triggered_at", Option::<i64>::None.into()),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("status").is_in([
                ProposalStatus::Resting.as_str(),
                ProposalStatus::Observing.as_str(),
            ])),
    )?;
    if updated_rows == 0 {
        return Err(StoreError::Conflict(format!(
            "proposal {id} cannot be snoozed concurrently"
        )));
    }
    emit_proposal(w, ws, id);
    let updated = get_raw_proposal(w, ws, id)?;
    hydrate_one(w, ws, updated, settings.repetition_wake_threshold, now)
}

pub fn dismiss_proposal(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    id: &str,
    reason: &str,
    now: i64,
) -> Result<ProposalView> {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Err(StoreError::Rejected("dismiss_reason_required".into()));
    }
    let settings = get_settings(w, ws)?;
    let raw = get_raw_proposal(w, ws, id)?;
    if !matches!(
        raw.status,
        ProposalStatus::Resting | ProposalStatus::Observing | ProposalStatus::Archived
    ) {
        return Err(StoreError::Conflict(format!(
            "proposal {id} cannot be dismissed from status {}",
            raw.status.as_str()
        )));
    }
    let updated_rows = w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("status", ProposalStatus::Dismissed.as_str().into()),
                ("dismissed_at", Some(now).into()),
                ("dismiss_reason", Some(trimmed).into()),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("status").is_in([
                ProposalStatus::Resting.as_str(),
                ProposalStatus::Observing.as_str(),
                ProposalStatus::Archived.as_str(),
            ])),
    )?;
    if updated_rows == 0 {
        return Err(StoreError::Conflict(format!(
            "proposal {id} cannot be dismissed concurrently"
        )));
    }
    record_audit(
        w,
        ws,
        Some(id),
        None,
        ProposalAuditAction::Dismissed,
        &raw.title,
        trimmed,
        trimmed,
        raw.source_kind.as_str(),
        &raw.source_link,
        actor,
        Some(ProposalUndoKind::RestoreDismissed),
        None,
        now,
    )?;
    emit_proposal(w, ws, id);
    let updated = get_raw_proposal(w, ws, id)?;
    hydrate_one(w, ws, updated, settings.repetition_wake_threshold, now)
}

pub fn restore_proposal(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    id: &str,
    now: i64,
) -> Result<ProposalView> {
    let settings = get_settings(w, ws)?;
    let raw = get_raw_proposal(w, ws, id)?;
    if !matches!(
        raw.status,
        ProposalStatus::Dismissed | ProposalStatus::Archived
    ) {
        return Err(StoreError::Conflict(format!(
            "proposal {id} cannot be restored from status {}",
            raw.status.as_str()
        )));
    }
    let updated_rows = w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("status", ProposalStatus::Resting.as_str().into()),
                ("archived_at", Option::<i64>::None.into()),
                ("dismissed_at", Option::<i64>::None.into()),
                ("dismiss_reason", Option::<String>::None.into()),
                ("started_item_id", Option::<String>::None.into()),
                ("started_mode", Option::<String>::None.into()),
                ("snooze_until", Option::<i64>::None.into()),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("status").is_in([
                ProposalStatus::Dismissed.as_str(),
                ProposalStatus::Archived.as_str(),
            ])),
    )?;
    if updated_rows == 0 {
        return Err(StoreError::Conflict(format!(
            "proposal {id} cannot be restored concurrently"
        )));
    }
    record_audit(
        w,
        ws,
        Some(id),
        None,
        ProposalAuditAction::Restored,
        &raw.title,
        "",
        "restored_to_pool",
        raw.source_kind.as_str(),
        &raw.source_link,
        actor,
        None,
        None,
        now,
    )?;
    emit_proposal(w, ws, id);
    let updated = get_raw_proposal(w, ws, id)?;
    hydrate_one(w, ws, updated, settings.repetition_wake_threshold, now)
}

/// Promote an `observing` proposal into `resting`, returning `Conflict` if it is no longer observing.
pub fn pull_from_observing(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    id: &str,
    now: i64,
) -> Result<ProposalView> {
    let settings = get_settings(w, ws)?;
    let raw = get_raw_proposal(w, ws, id)?;
    if raw.status != ProposalStatus::Observing {
        return Err(StoreError::Conflict(format!(
            "proposal {id} is no longer observing (status {})",
            raw.status.as_str()
        )));
    }
    let updated_rows = w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("status", ProposalStatus::Resting.as_str().into()),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(id))
            .and_where(Expr::col("status").eq(ProposalStatus::Observing.as_str())),
    )?;
    if updated_rows == 0 {
        return Err(StoreError::Conflict(format!(
            "proposal {id} is no longer observing"
        )));
    }
    record_audit(
        w,
        ws,
        Some(id),
        None,
        ProposalAuditAction::PromotedFromObserving,
        &raw.title,
        "",
        "owner_pulled_into_pool",
        raw.source_kind.as_str(),
        &raw.source_link,
        actor,
        None,
        None,
        now,
    )?;
    emit_proposal(w, ws, id);
    let updated = get_raw_proposal(w, ws, id)?;
    hydrate_one(w, ws, updated, settings.repetition_wake_threshold, now)
}

/// Merge `source_id` into `target_id` explicitly, transferring occurrences and mentions.
pub fn merge_into(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    source_id: &str,
    target_id: &str,
    reason: &str,
    now: i64,
) -> Result<ProposalView> {
    if source_id == target_id {
        return Err(StoreError::Rejected(
            "cannot merge proposal into itself".into(),
        ));
    }
    let settings = get_settings(w, ws)?;
    let src = get_raw_proposal(w, ws, source_id)?;
    let dst = get_raw_proposal(w, ws, target_id)?;
    if !matches!(
        src.status,
        ProposalStatus::Resting | ProposalStatus::Observing
    ) {
        return Err(StoreError::Conflict(format!(
            "source proposal {source_id} cannot be merged from status {}",
            src.status.as_str()
        )));
    }
    if !matches!(
        dst.status,
        ProposalStatus::Resting | ProposalStatus::Observing
    ) {
        return Err(StoreError::Conflict(format!(
            "target proposal {target_id} cannot accept merge in status {}",
            dst.status.as_str()
        )));
    }
    let mut tags = dst.tags.clone();
    for t in &src.tags {
        if !tags.iter().any(|x| x == t) {
            tags.push(t.clone());
        }
    }
    let tags_json = serde_json::to_string(&tags)
        .map_err(|e| StoreError::Storage(format!("serialize tags: {e}")))?;

    let src_rows = w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("status", ProposalStatus::Merged.as_str().into()),
                ("merged_into_id", Some(target_id).into()),
                ("link_reason", reason.trim().into()),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(source_id))
            .and_where(Expr::col("status").is_in([
                ProposalStatus::Resting.as_str(),
                ProposalStatus::Observing.as_str(),
            ])),
    )?;
    if src_rows == 0 {
        return Err(StoreError::Conflict(format!(
            "source proposal {source_id} cannot be merged concurrently"
        )));
    }
    let dst_rows = w.exec(
        Query::update()
            .table("proposals")
            .value("status", ProposalStatus::Resting.as_str())
            .value("occurrences", Expr::col("occurrences").add(src.occurrences))
            .value("tags_json", tags_json)
            .value(
                "last_mentioned_at",
                std::cmp::max(dst.last_mentioned_at, src.last_mentioned_at),
            )
            .value("updated_at", now)
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(target_id))
            .and_where(Expr::col("status").is_in([
                ProposalStatus::Resting.as_str(),
                ProposalStatus::Observing.as_str(),
            ])),
    )?;
    if dst_rows == 0 {
        return Err(StoreError::Conflict(format!(
            "target proposal {target_id} cannot accept merge concurrently"
        )));
    }
    insert_mention(
        w,
        ws,
        target_id,
        src.source_kind,
        &src.source_quote,
        &src.source_link,
        src.source_external_ref.as_deref(),
        src.proposer_party_id.as_deref(),
        &src.proposer_name,
        reason.trim(),
        src.last_mentioned_at,
    )?;
    upsert_link(
        w,
        ws,
        target_id,
        ProposalLinkTargetKind::Proposal,
        source_id,
        &src.title,
        ProposalLinkRole::MergedFrom,
        ProposalMatchMode::Manual,
        reason.trim(),
        now,
    )?;
    record_audit(
        w,
        ws,
        Some(target_id),
        None,
        ProposalAuditAction::MergedOccurrence,
        &dst.title,
        &src.title,
        if reason.trim().is_empty() {
            "manual_merge"
        } else {
            reason.trim()
        },
        src.source_kind.as_str(),
        &src.source_link,
        actor,
        None,
        None,
        now,
    )?;
    emit_proposal(w, ws, source_id);
    emit_proposal(w, ws, target_id);
    let updated = get_raw_proposal(w, ws, target_id)?;
    hydrate_one(w, ws, updated, settings.repetition_wake_threshold, now)
}

pub fn batch_assign_project(
    w: &mut W<'_>,
    ws: &str,
    ids: &[ProposalId],
    project_id: &str,
    now: i64,
) -> Result<u64> {
    if ids.is_empty() {
        return Ok(0);
    }
    if ids.len() > MAX_PROPOSAL_BATCH_SIZE {
        return Err(StoreError::Rejected(format!(
            "batch size exceeds limit of {MAX_PROPOSAL_BATCH_SIZE}"
        )));
    }
    verify_project_in_workspace(w, ws, project_id)?;
    let mut unique: Vec<&str> = Vec::with_capacity(ids.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(ids.len());
    for id in ids {
        let s = id.as_str().trim();
        if !s.is_empty() && seen.insert(s) {
            unique.push(s);
        }
    }
    if unique.is_empty() {
        return Ok(0);
    }
    let matching_ids: Vec<String> = w.all(
        Query::select()
            .column("id")
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").is_in(unique.iter().copied())),
        |row| row.get(0),
    )?;
    if matching_ids.is_empty() {
        return Ok(0);
    }
    let updated = w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("project_id", Some(project_id).into()),
                (
                    "project_assign_mode",
                    ProposalProjectAssignMode::Manual.as_str().into(),
                ),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").is_in(matching_ids.iter().map(String::as_str))),
    )?;
    for id in &matching_ids {
        emit_proposal(w, ws, id);
    }
    Ok(updated)
}

/// Auto-archive resting proposals untouched past `auto_archive_days` with no active future condition.
pub fn auto_archive_stale(w: &mut W<'_>, ws: &str, now: i64) -> Result<Vec<ProposalView>> {
    let settings = get_settings(w, ws)?;
    let cutoff = now - settings.auto_archive_days * DAY_MS;
    let candidates = w.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("status").eq(ProposalStatus::Resting.as_str()))
            .and_where(Expr::col("last_mentioned_at").lt(cutoff))
            .and_where(Expr::col("updated_at").lt(cutoff))
            .and_where(Expr::col("wake_kind").eq(ProposalWakeKind::None.as_str()))
            .and_where(
                Cond::any()
                    .add(Expr::col("snooze_until").is_null())
                    .add(Expr::col("snooze_until").lt(now))
                    .into(),
            )
            .order_by("last_mentioned_at", Order::Asc)
            .limit(AUTO_ARCHIVE_BATCH_LIMIT),
        read_raw_proposal,
    )?;

    let mut archived_raws = Vec::with_capacity(candidates.len());
    for mut raw in candidates {
        let changed = w.exec(
            Query::update()
                .table("proposals")
                .values([
                    ("status", ProposalStatus::Archived.as_str().into()),
                    ("archived_at", Some(now).into()),
                    ("updated_at", now.into()),
                ])
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(&raw.id))
                .and_where(Expr::col("status").eq(ProposalStatus::Resting.as_str())),
        )?;
        if changed == 0 {
            continue;
        }
        record_audit(
            w,
            ws,
            Some(&raw.id),
            None,
            ProposalAuditAction::AutoArchived,
            &raw.title,
            "",
            &format!("inactive_days_{}", settings.auto_archive_days),
            raw.source_kind.as_str(),
            &raw.source_link,
            "steve",
            Some(ProposalUndoKind::RestoreArchived),
            None,
            now,
        )?;
        emit_proposal(w, ws, &raw.id);
        raw.status = ProposalStatus::Archived;
        raw.archived_at = Some(now);
        raw.updated_at = now;
        archived_raws.push(raw);
    }
    hydrate_many(
        w,
        ws,
        archived_raws,
        settings.repetition_wake_threshold,
        now,
    )
}

/// Deterministic structured assembly for starting one proposal into an Item.
pub fn compose_single_item_goal(p: &ProposalView) -> String {
    let mut lines = Vec::new();
    lines.push(format!("{} [{}]", p.title, p.code));
    if !p.conclusion.trim().is_empty() {
        lines.push(format!("\nConclusion: {}", p.conclusion.trim()));
    }
    if !p.known_context.trim().is_empty() {
        lines.push(format!("\nContext:\n{}", p.known_context.trim()));
    }
    if !p.options.is_empty() {
        lines.push("\nOptions:".to_owned());
        for opt in &p.options {
            let mark = if opt.chosen {
                "[chosen]"
            } else if opt.recommended {
                "[recommended]"
            } else {
                "-"
            };
            lines.push(format!("  {mark} {}: {}", opt.title, opt.summary));
        }
    }
    if !p.recommendation.trim().is_empty() {
        lines.push(format!("\nRecommendation: {}", p.recommendation.trim()));
    }
    if !p.why_parked.trim().is_empty() {
        lines.push(format!("Why parked: {}", p.why_parked.trim()));
    }
    if !p.source_quote.trim().is_empty() || !p.source_link.trim().is_empty() {
        lines.push(format!(
            "\nSource ({}): \"{}\" {}",
            p.source_kind.as_str(),
            p.source_quote.trim(),
            p.source_link.trim()
        ));
    }
    if !p.proposer_name.trim().is_empty() || !p.owner_name.trim().is_empty() {
        lines.push(format!(
            "People: proposer={}, beneficiary={}, owner={}",
            p.proposer_name.trim(),
            p.beneficiary_name.trim(),
            p.owner_name.trim()
        ));
    }
    lines.join("\n")
}

/// Deterministic structured assembly for synthesizing multiple same-project proposals into one
/// parent Item: preserves each proposal's title, source quote/link, options/recommendation, and
/// associated people, and returns `(goal, project_id, union_tags)`.
pub fn compose_parent_item_goal(
    proposals: &[ProposalView],
) -> (String, Option<ProjectId>, Vec<String>) {
    let mut lines = Vec::new();
    let project_id = proposals.first().and_then(|p| p.project_id.clone());
    let mut tag_set = BTreeSet::new();

    for (idx, p) in proposals.iter().enumerate() {
        for tag in &p.tags {
            let trimmed = tag.trim();
            if !trimmed.is_empty() {
                tag_set.insert(trimmed.to_owned());
            }
        }
        lines.push(format!("{}. [{}] {}", idx + 1, p.code, p.title));
        let quote = p.source_quote.trim();
        let link = p.source_link.trim();
        if !quote.is_empty() && !link.is_empty() {
            lines.push(format!("   > {quote} ({link})"));
        } else if !quote.is_empty() {
            lines.push(format!("   > {quote}"));
        } else if !link.is_empty() {
            lines.push(format!("   - {link}"));
        }
        if let Some(chosen) = p.options.iter().find(|o| o.chosen) {
            lines.push(format!("   - Option (chosen): {}", chosen.title));
        } else if !p.recommendation.trim().is_empty() {
            lines.push(format!("   - Recommendation: {}", p.recommendation.trim()));
        }
        if !p.proposer_name.trim().is_empty() || !p.owner_name.trim().is_empty() {
            lines.push(format!(
                "   - People: proposer={}, owner={}",
                p.proposer_name.trim(),
                p.owner_name.trim()
            ));
        }
    }

    (lines.join("\n"), project_id, tag_set.into_iter().collect())
}

pub fn mark_started_single(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    proposal_id: &str,
    item_id: &str,
    mode: ProposalStartedMode,
    now: i64,
) -> Result<ProposalView> {
    let settings = get_settings(w, ws)?;
    let raw = get_raw_proposal(w, ws, proposal_id)?;
    if !matches!(
        raw.status,
        ProposalStatus::Resting | ProposalStatus::Observing
    ) {
        return Err(StoreError::Conflict(format!(
            "proposal {proposal_id} is not startable from status {}",
            raw.status.as_str()
        )));
    }
    let updated_rows = w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("status", ProposalStatus::Started.as_str().into()),
                ("started_item_id", Some(item_id).into()),
                ("started_mode", Some(mode.as_str()).into()),
                ("started_at", Some(now).into()),
                ("snooze_until", Option::<i64>::None.into()),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(proposal_id))
            .and_where(Expr::col("status").is_in([
                ProposalStatus::Resting.as_str(),
                ProposalStatus::Observing.as_str(),
            ])),
    )?;
    if updated_rows == 0 {
        return Err(StoreError::Conflict(format!(
            "proposal {proposal_id} is no longer startable"
        )));
    }
    upsert_link(
        w,
        ws,
        proposal_id,
        ProposalLinkTargetKind::Item,
        item_id,
        item_id,
        ProposalLinkRole::ParentItem,
        ProposalMatchMode::Manual,
        mode.as_str(),
        now,
    )?;
    record_audit(
        w,
        ws,
        Some(proposal_id),
        Some(item_id),
        ProposalAuditAction::Started,
        &raw.title,
        item_id,
        mode.as_str(),
        raw.source_kind.as_str(),
        &raw.source_link,
        actor,
        None,
        None,
        now,
    )?;
    emit_proposal(w, ws, proposal_id);
    let updated = get_raw_proposal(w, ws, proposal_id)?;
    hydrate_one(w, ws, updated, settings.repetition_wake_threshold, now)
}

/// Validate same-project invariant and bind multiple proposals to one synthesized parent Item.
pub fn validate_same_project_proposals(
    r: &mut impl Read,
    ws: &str,
    ids: &[ProposalId],
    now: i64,
) -> Result<Vec<ProposalView>> {
    if ids.is_empty() {
        return Err(StoreError::Rejected("proposal_ids_required".into()));
    }
    if ids.len() > MAX_PROPOSAL_BATCH_SIZE {
        return Err(StoreError::Rejected(format!(
            "batch size exceeds limit of {MAX_PROPOSAL_BATCH_SIZE}"
        )));
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(ids.len());
    for id in ids {
        let s = id.as_str().trim();
        if s.is_empty() {
            return Err(StoreError::Rejected("proposal_id_required".into()));
        }
        if !seen.insert(s) {
            return Err(StoreError::Rejected("duplicate_proposal_id".into()));
        }
    }
    let settings = get_settings(r, ws)?;
    let mut raws = Vec::with_capacity(ids.len());
    for id in ids {
        let raw = get_raw_proposal(r, ws, id.as_str())?;
        if !matches!(
            raw.status,
            ProposalStatus::Resting | ProposalStatus::Observing
        ) {
            return Err(StoreError::Conflict(format!(
                "proposal {} cannot be synthesized from status {}",
                id.as_str(),
                raw.status.as_str()
            )));
        }
        raws.push(raw);
    }
    let first_project = raws[0].project_id.clone();
    if raws.iter().any(|v| v.project_id != first_project) {
        return Err(StoreError::Rejected(
            "cross_project_synthesis_not_allowed".into(),
        ));
    }
    hydrate_many(r, ws, raws, settings.repetition_wake_threshold, now)
}

pub fn mark_started_parent_synthesis(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    ids: &[ProposalId],
    parent_item_id: &str,
    now: i64,
) -> Result<Vec<ProposalView>> {
    let validated = validate_same_project_proposals(w, ws, ids, now)?;
    let codes: Vec<String> = validated.iter().map(|p| p.code.clone()).collect();
    for id in ids {
        let updated_rows = w.exec(
            Query::update()
                .table("proposals")
                .values([
                    ("status", ProposalStatus::Started.as_str().into()),
                    ("started_item_id", Some(parent_item_id).into()),
                    (
                        "started_mode",
                        Some(ProposalStartedMode::ParentSynthesis.as_str()).into(),
                    ),
                    ("started_at", Some(now).into()),
                    ("parent_synthesis_reason", Option::<String>::None.into()),
                    ("snooze_until", Option::<i64>::None.into()),
                    ("updated_at", now.into()),
                ])
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(id.as_str()))
                .and_where(Expr::col("status").is_in([
                    ProposalStatus::Resting.as_str(),
                    ProposalStatus::Observing.as_str(),
                ])),
        )?;
        if updated_rows == 0 {
            return Err(StoreError::Conflict(format!(
                "proposal {} is no longer startable",
                id.as_str()
            )));
        }
        upsert_link(
            w,
            ws,
            id.as_str(),
            ProposalLinkTargetKind::Item,
            parent_item_id,
            parent_item_id,
            ProposalLinkRole::ParentItem,
            ProposalMatchMode::Manual,
            "parent_synthesis",
            now,
        )?;
        emit_proposal(w, ws, id.as_str());
    }
    record_audit(
        w,
        ws,
        None,
        Some(parent_item_id),
        ProposalAuditAction::ParentSynthesized,
        parent_item_id,
        &codes.join(","),
        "structured_parent_synthesis",
        "synthesis",
        &format!("#/items/{parent_item_id}"),
        actor,
        None,
        None,
        now,
    )?;

    let settings = get_settings(w, ws)?;
    let mut refreshed = Vec::with_capacity(ids.len());
    for id in ids {
        refreshed.push(get_raw_proposal(w, ws, id.as_str())?);
    }
    hydrate_many(w, ws, refreshed, settings.repetition_wake_threshold, now)
}

/// Return one proposal from parent synthesis (or active item) back to the pool with reason.
pub fn return_from_parent(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    proposal_id: &str,
    parent_item_id: Option<&str>,
    reason: &str,
    now: i64,
) -> Result<ProposalView> {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Err(StoreError::Rejected("return_reason_required".into()));
    }
    let settings = get_settings(w, ws)?;
    let raw = get_raw_proposal(w, ws, proposal_id)?;
    if raw.status != ProposalStatus::Started {
        return Err(StoreError::Conflict(format!(
            "proposal {proposal_id} cannot be returned from status {}",
            raw.status.as_str()
        )));
    }
    let started_iid = raw.started_item_id.clone().ok_or_else(|| {
        StoreError::Conflict(format!(
            "proposal {proposal_id} has no active started_item_id"
        ))
    })?;
    if let Some(expected_parent) = parent_item_id {
        let expected = expected_parent.trim();
        if !expected.is_empty() && started_iid != expected {
            return Err(StoreError::Conflict(
                "proposal_not_linked_to_parent_item".into(),
            ));
        }
    }
    let prev_item = Some(started_iid.clone());

    let updated_rows = w.exec(
        Query::update()
            .table("proposals")
            .values([
                ("status", ProposalStatus::Resting.as_str().into()),
                ("started_item_id", Option::<String>::None.into()),
                ("started_mode", Option::<String>::None.into()),
                ("started_at", Option::<i64>::None.into()),
                ("parent_synthesis_reason", Some(trimmed).into()),
                ("updated_at", now.into()),
            ])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(proposal_id))
            .and_where(Expr::col("status").eq(ProposalStatus::Started.as_str()))
            .and_where(Expr::col("started_item_id").eq(started_iid.as_str())),
    )?;
    if updated_rows == 0 {
        return Err(StoreError::Conflict(format!(
            "proposal {proposal_id} changed concurrently during return"
        )));
    }

    if let Some(ref iid) = prev_item {
        upsert_link(
            w,
            ws,
            proposal_id,
            ProposalLinkTargetKind::Item,
            iid,
            iid,
            ProposalLinkRole::ReturnedFrom,
            ProposalMatchMode::Manual,
            trimmed,
            now,
        )?;
    }

    record_audit(
        w,
        ws,
        Some(proposal_id),
        prev_item.as_deref(),
        ProposalAuditAction::ReturnedFromParent,
        &raw.title,
        prev_item.as_deref().unwrap_or(""),
        trimmed,
        raw.source_kind.as_str(),
        &raw.source_link,
        actor,
        None,
        None,
        now,
    )?;
    emit_proposal(w, ws, proposal_id);
    let updated = get_raw_proposal(w, ws, proposal_id)?;
    hydrate_one(w, ws, updated, settings.repetition_wake_threshold, now)
}

/// Lifecycle hook when an item finishes: transition linked started proposals to `Done`.
pub fn on_item_finished(
    w: &mut W<'_>,
    ws: &str,
    item_id: &str,
    now: i64,
) -> Result<Vec<ProposalView>> {
    let settings = get_settings(w, ws)?;
    let raws = w.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("started_item_id").eq(item_id))
            .and_where(Expr::col("status").eq(ProposalStatus::Started.as_str())),
        read_raw_proposal,
    )?;
    let mut done_raws = Vec::with_capacity(raws.len());
    for mut raw in raws {
        let changed = w.exec(
            Query::update()
                .table("proposals")
                .values([
                    ("status", ProposalStatus::Done.as_str().into()),
                    ("done_at", Some(now).into()),
                    ("updated_at", now.into()),
                ])
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(&raw.id))
                .and_where(Expr::col("status").eq(ProposalStatus::Started.as_str())),
        )?;
        if changed == 0 {
            continue;
        }
        emit_proposal(w, ws, &raw.id);
        raw.status = ProposalStatus::Done;
        raw.done_at = Some(now);
        raw.updated_at = now;
        done_raws.push(raw);
    }
    hydrate_many(w, ws, done_raws, settings.repetition_wake_threshold, now)
}

/// Lifecycle hook when an item is dropped/cancelled: return linked started proposals to `Resting`.
pub fn on_item_dropped(
    w: &mut W<'_>,
    ws: &str,
    item_id: &str,
    now: i64,
) -> Result<Vec<ProposalView>> {
    let settings = get_settings(w, ws)?;
    let raws = w.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("started_item_id").eq(item_id))
            .and_where(Expr::col("status").eq(ProposalStatus::Started.as_str())),
        read_raw_proposal,
    )?;
    let mut returned_raws = Vec::with_capacity(raws.len());
    for mut raw in raws {
        let changed = w.exec(
            Query::update()
                .table("proposals")
                .values([
                    ("status", ProposalStatus::Resting.as_str().into()),
                    ("started_item_id", Option::<String>::None.into()),
                    ("started_mode", Option::<String>::None.into()),
                    ("started_at", Option::<i64>::None.into()),
                    ("updated_at", now.into()),
                ])
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(&raw.id))
                .and_where(Expr::col("status").eq(ProposalStatus::Started.as_str())),
        )?;
        if changed == 0 {
            continue;
        }
        record_audit(
            w,
            ws,
            Some(&raw.id),
            Some(item_id),
            ProposalAuditAction::Restored,
            &raw.title,
            item_id,
            "parent_or_linked_item_dropped",
            raw.source_kind.as_str(),
            &raw.source_link,
            "steve",
            None,
            None,
            now,
        )?;
        emit_proposal(w, ws, &raw.id);
        raw.status = ProposalStatus::Resting;
        raw.started_item_id = None;
        raw.started_mode = None;
        raw.started_at = None;
        raw.updated_at = now;
        returned_raws.push(raw);
    }
    hydrate_many(
        w,
        ws,
        returned_raws,
        settings.repetition_wake_threshold,
        now,
    )
}

/// Trigger event-based wakeups on matching resting proposals (`PersonReply`, `DocChange`, `ItemDone`).
pub fn trigger_event_wakeups(
    w: &mut W<'_>,
    ws: &str,
    wake_kind: ProposalWakeKind,
    target_ref: &str,
    note: &str,
    now: i64,
) -> Result<Vec<ProposalView>> {
    if target_ref.trim().is_empty() {
        return Ok(Vec::new());
    }
    let settings = get_settings(w, ws)?;
    let candidates = w.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("status").eq(ProposalStatus::Resting.as_str()))
            .and_where(Expr::col("wake_kind").eq(wake_kind.as_str()))
            .and_where(Expr::col("wake_target_ref").eq(target_ref.trim()))
            .and_where(Expr::col("wake_triggered_at").is_null()),
        read_raw_proposal,
    )?;

    let mut woken_raws = Vec::with_capacity(candidates.len());
    for mut raw in candidates {
        let changed = w.exec(
            Query::update()
                .table("proposals")
                .values([
                    ("wake_triggered_at", Some(now).into()),
                    ("wake_trigger_note", note.trim().into()),
                    ("snooze_until", Option::<i64>::None.into()),
                    ("updated_at", now.into()),
                ])
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(&raw.id))
                .and_where(Expr::col("wake_triggered_at").is_null()),
        )?;
        if changed == 0 {
            continue;
        }
        record_audit(
            w,
            ws,
            Some(&raw.id),
            None,
            ProposalAuditAction::Woken,
            &raw.title,
            note.trim(),
            wake_kind.as_str(),
            raw.source_kind.as_str(),
            &raw.source_link,
            "steve",
            None,
            None,
            now,
        )?;
        emit_proposal(w, ws, &raw.id);
        raw.wake_triggered_at = Some(now);
        raw.wake_trigger_note = note.trim().to_owned();
        raw.snooze_until = None;
        raw.updated_at = now;
        woken_raws.push(raw);
    }
    hydrate_many(w, ws, woken_raws, settings.repetition_wake_threshold, now)
}

/// Bind a workflow child item / call to a specific source proposal for parent item Scene 5 clarity.
pub fn link_child_item_to_proposal(
    w: &mut W<'_>,
    ws: &str,
    proposal_id: &str,
    child_item_id: &str,
    call_id: &str,
    now: i64,
) -> Result<()> {
    upsert_link(
        w,
        ws,
        proposal_id,
        ProposalLinkTargetKind::Item,
        child_item_id,
        call_id,
        ProposalLinkRole::Related,
        ProposalMatchMode::Deterministic,
        call_id,
        now,
    )
}

/// Fetch source/returned proposals attached to an item (parent synthesis or single start).
pub fn proposals_for_item(
    r: &mut impl Read,
    ws: &str,
    item_id: &str,
) -> Result<ItemProposalsResponse> {
    let linked_ids: Vec<(String, String)> = r.all(
        Query::select()
            .columns(["proposal_id", "link_role"])
            .from("proposal_links")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("target_kind").eq(ProposalLinkTargetKind::Item.as_str()))
            .and_where(Expr::col("target_id").eq(item_id)),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let started_raws = r.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("started_item_id").eq(item_id))
            .order_by("no", Order::Asc),
        read_raw_proposal,
    )?;

    let mut seen: HashSet<String> = started_raws.iter().map(|p| p.id.clone()).collect();
    let mut all_raws = started_raws;
    for (pid, role) in linked_ids {
        if role == ProposalLinkRole::ReturnedFrom.as_str()
            && seen.insert(pid.clone())
            && let Ok(raw) = get_raw_proposal(r, ws, &pid)
            && raw.started_item_id.is_none()
        {
            all_raws.push(raw);
        }
    }

    // Load workflow calls and latest child_item_id per call for Scene 5 row matching.
    let latest_run_id: Option<String> = r.one(
        Query::select()
            .column("id")
            .from("wf_runs")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("parent_item_id").eq(item_id))
            .order_by("run_revision", Order::Desc)
            .limit(1),
        |row| row.get(0),
    )?;

    let mut wf_calls: Vec<(String, String, String, Option<String>)> = Vec::new();
    if let Some(ref run_id) = latest_run_id {
        let calls = r.all(
            Query::select()
                .columns(["id", "title", "prompt"])
                .from("wf_calls")
                .and_where(Expr::col("run_id").eq(run_id.as_str()))
                .and_where(Expr::col("is_review").eq(0_i64))
                .order_by("created_at", Order::Asc),
            |row| {
                Ok((
                    row.get::<String>(0)?,
                    row.get::<Option<String>>(1)?.unwrap_or_default(),
                    row.get::<String>(2)?,
                ))
            },
        )?;
        let attempts = r.all(
            Query::select()
                .columns(["call_id", "child_item_id"])
                .from("wf_call_attempts")
                .and_where(Expr::col("run_id").eq(run_id.as_str()))
                .order_by("attempt_no", Order::Asc),
            |row| Ok((row.get::<String>(0)?, row.get::<Option<String>>(1)?)),
        )?;
        let mut child_by_call: HashMap<String, String> = HashMap::new();
        for (cid, child_id) in attempts {
            if let Some(chid) = child_id {
                child_by_call.insert(cid, chid);
            }
        }
        for (cid, title, prompt) in calls {
            let child_id = child_by_call.get(&cid).cloned();
            wf_calls.push((cid, title, prompt, child_id));
        }
    }

    // Also inspect explicit related links from each proposal to any child_item_id.
    let mut explicit_child_match: HashMap<String, (String, String)> = HashMap::new();
    if !wf_calls.is_empty() {
        let call_by_child: HashMap<&str, &str> = wf_calls
            .iter()
            .filter_map(|(cid, _, _, chid)| chid.as_deref().map(|c| (c, cid.as_str())))
            .collect();
        for p in &all_raws {
            let rels = r.all(
                Query::select()
                    .columns(["target_id", "target_label"])
                    .from("proposal_links")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("proposal_id").eq(&p.id))
                    .and_where(Expr::col("target_kind").eq(ProposalLinkTargetKind::Item.as_str()))
                    .and_where(Expr::col("link_role").eq(ProposalLinkRole::Related.as_str())),
                |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
            )?;
            for (tid, tlabel) in rels {
                if let Some(&cid) = call_by_child.get(tid.as_str()) {
                    explicit_child_match.insert(p.id.clone(), (cid.to_owned(), tid));
                    break;
                }
                if wf_calls.iter().any(|(cid, _, _, _)| cid == &tlabel) {
                    explicit_child_match.insert(p.id.clone(), (tlabel, tid));
                    break;
                }
            }
        }
    }

    let mut active_count: u32 = 0;
    let mut returned_count: u32 = 0;
    let mut is_parent_synthesis = false;
    let mut refs = Vec::with_capacity(all_raws.len());

    for raw in all_raws {
        let code = format_proposal_code(raw.no);
        let returned = raw.status == ProposalStatus::Resting && raw.started_item_id.is_none();
        if returned {
            returned_count += 1;
            is_parent_synthesis = true;
        } else if matches!(raw.status, ProposalStatus::Started | ProposalStatus::Done) {
            active_count += 1;
            if raw.started_mode == Some(ProposalStartedMode::ParentSynthesis) {
                is_parent_synthesis = true;
            }
        }
        let chosen_option_title = raw
            .options
            .iter()
            .find(|o| o.chosen)
            .or_else(|| raw.options.iter().find(|o| o.recommended))
            .map(|o| o.title.clone());

        let (matched_call_id, matched_child_item_id) = if returned {
            (None, None)
        } else if let Some((cid, chid)) = explicit_child_match.get(&raw.id) {
            (Some(cid.clone()), Some(ItemId::from(chid.clone())))
        } else {
            let norm_title = normalize_title(&raw.title);
            wf_calls
                .iter()
                .find(|(_, ctitle, cprompt, _)| {
                    ctitle.contains(&code)
                        || cprompt.contains(&code)
                        || cprompt.contains(&raw.id)
                        || (!norm_title.is_empty()
                            && (normalize_title(ctitle).contains(&norm_title)
                                || normalize_title(cprompt).contains(&norm_title)))
                })
                .map(|(cid, _, _, chid)| (Some(cid.clone()), chid.clone().map(ItemId::from)))
                .unwrap_or((None, None))
        };

        refs.push(ItemProposalRef {
            id: ProposalId::from(raw.id),
            code,
            title: raw.title,
            status: raw.status,
            source_kind: raw.source_kind,
            source_quote: raw.source_quote,
            source_link: raw.source_link,
            chosen_option_title,
            recommendation: raw.recommendation,
            proposer_party_id: raw.proposer_party_id.map(steve_types::PartyId::from),
            proposer_name: raw.proposer_name,
            owner_party_id: raw.owner_party_id.map(steve_types::PartyId::from),
            owner_name: raw.owner_name,
            started_mode: raw.started_mode,
            parent_synthesis_reason: raw.parent_synthesis_reason,
            matched_call_id,
            matched_child_item_id,
        });
    }

    if refs.len() > 1 {
        is_parent_synthesis = true;
    }

    Ok(ItemProposalsResponse {
        item_id: ItemId::from(item_id),
        is_parent_synthesis,
        proposals: refs,
        active_count,
        returned_count,
    })
}

pub fn proposals_for_party(
    r: &mut impl Read,
    ws: &str,
    party_id: &str,
    now: i64,
) -> Result<Vec<ProposalView>> {
    let settings = get_settings(r, ws)?;
    let raws = r.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(
                Cond::any()
                    .add(Expr::col("proposer_party_id").eq(party_id))
                    .add(Expr::col("beneficiary_party_id").eq(party_id))
                    .add(Expr::col("owner_party_id").eq(party_id))
                    .into(),
            )
            .and_where(Expr::col("status").ne(ProposalStatus::Merged.as_str()))
            .order_by("updated_at", Order::Desc),
        read_raw_proposal,
    )?;
    hydrate_many(r, ws, raws, settings.repetition_wake_threshold, now)
}

/// Search proposals strictly as operational "records" (never inserted into or conflated with KB).
pub fn search_records(
    r: &mut impl Read,
    ws: &str,
    query: &str,
    limit: usize,
    now: i64,
) -> Result<Vec<ProposalView>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let q = query.trim().to_lowercase();
    let settings = get_settings(r, ws)?;
    let raws = r.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("status").ne(ProposalStatus::Merged.as_str()))
            .order_by("last_mentioned_at", Order::Desc)
            .limit(SEARCH_SCAN_LIMIT),
        read_raw_proposal,
    )?;
    if raws.is_empty() {
        return Ok(Vec::new());
    }

    let mut mention_text: HashMap<String, Vec<String>> = HashMap::new();
    if !q.is_empty() {
        let pids: Vec<&str> = raws.iter().map(|raw| raw.id.as_str()).collect();
        for chunk in pids.chunks(SQL_IN_CHUNK_SIZE) {
            let mentions = r.all(
                Query::select()
                    .columns(["proposal_id", "source_quote"])
                    .from("proposal_mentions")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("proposal_id").is_in(chunk.iter().copied())),
                |row| Ok((row.get::<String>(0)?, row.get::<String>(1)?)),
            )?;
            for (pid, quote) in mentions {
                mention_text.entry(pid).or_default().push(quote);
            }
        }
    }

    let mut matched = Vec::with_capacity(limit.min(raws.len()));
    for raw in raws {
        if q.is_empty()
            || raw.title.to_lowercase().contains(&q)
            || raw.conclusion.to_lowercase().contains(&q)
            || raw.known_context.to_lowercase().contains(&q)
            || raw.source_quote.to_lowercase().contains(&q)
            || raw.proposer_name.to_lowercase().contains(&q)
            || raw.recommendation.to_lowercase().contains(&q)
            || raw.tags.iter().any(|t| t.to_lowercase().contains(&q))
            || mention_text
                .get(&raw.id)
                .is_some_and(|list| list.iter().any(|m| m.to_lowercase().contains(&q)))
        {
            matched.push(raw);
            if matched.len() >= limit {
                break;
            }
        }
    }
    hydrate_many(r, ws, matched, settings.repetition_wake_threshold, now)
}

const AUDIT_LOG_COLUMNS: [&str; 14] = [
    "id",
    "workspace_id",
    "proposal_id",
    "item_id",
    "action",
    "title",
    "summary",
    "reason",
    "source_kind",
    "source_link",
    "actor",
    "undo_kind",
    "undone_at",
    "created_at",
];

fn read_audit_log_row(row: &Row<'_>) -> Result<ProposalAuditView> {
    let undo_raw: Option<String> = row.get(11)?;
    let undo_kind = undo_raw.as_deref().map(parse_undo_kind).transpose()?;
    let undone_at: Option<i64> = row.get(12)?;
    Ok(ProposalAuditView {
        id: row.get(0)?,
        workspace_id: WorkspaceId::from(row.get::<String>(1)?),
        proposal_id: row.get::<Option<String>>(2)?.map(ProposalId::from),
        item_id: row.get::<Option<String>>(3)?.map(ItemId::from),
        action: parse_audit_action(&row.get::<String>(4)?)?,
        title: row.get(5)?,
        summary: row.get(6)?,
        reason: row.get(7)?,
        source_kind: row.get(8)?,
        source_link: row.get(9)?,
        actor: row.get(10)?,
        undo_kind,
        undoable: undo_kind.is_some() && undone_at.is_none(),
        undone_at,
        created_at: row.get(13)?,
    })
}

pub fn list_audit_logs(r: &mut impl Read, ws: &str, limit: u64) -> Result<Vec<ProposalAuditView>> {
    r.all(
        Query::select()
            .columns(AUDIT_LOG_COLUMNS)
            .from("proposal_audit_logs")
            .and_where(Expr::col("workspace_id").eq(ws))
            .order_by("created_at", Order::Desc)
            .limit(limit),
        read_audit_log_row,
    )
}

fn get_audit_log_by_id(
    r: &mut impl Read,
    ws: &str,
    audit_id: &str,
) -> Result<Option<ProposalAuditView>> {
    r.one(
        Query::select()
            .columns(AUDIT_LOG_COLUMNS)
            .from("proposal_audit_logs")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(audit_id))
            .limit(1),
        read_audit_log_row,
    )
}

/// Undo a reversible audit entry (archived/dismissed/observing pull/settings update).
/// Reads the `undo_kind` of a single workspace-scoped audit entry without mutating it.
pub fn audit_entry_undo_kind(
    r: &mut impl Read,
    ws: &str,
    audit_id: &str,
) -> Result<Option<ProposalUndoKind>> {
    let raw = r
        .one(
            Query::select()
                .column("undo_kind")
                .from("proposal_audit_logs")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(audit_id)),
            |row| row.get::<Option<String>>(0),
        )?
        .flatten();
    raw.as_deref().map(parse_undo_kind).transpose()
}

pub fn undo_audit(
    w: &mut W<'_>,
    ws: &str,
    actor: &str,
    audit_id: &str,
    now: i64,
) -> Result<ProposalAuditView> {
    let row = w
        .one(
            Query::select()
                .columns([
                    "proposal_id",
                    "undo_kind",
                    "undo_payload_json",
                    "undone_at",
                    "title",
                    "source_kind",
                    "source_link",
                ])
                .from("proposal_audit_logs")
                .and_where(Expr::col("workspace_id").eq(ws))
                .and_where(Expr::col("id").eq(audit_id)),
            |r| {
                Ok((
                    r.get::<Option<String>>(0)?,
                    r.get::<Option<String>>(1)?,
                    r.get::<Option<String>>(2)?,
                    r.get::<Option<i64>>(3)?,
                    r.get::<String>(4)?,
                    r.get::<String>(5)?,
                    r.get::<String>(6)?,
                ))
            },
        )?
        .ok_or(StoreError::NotFound("proposal_audit_not_found"))?;

    let (proposal_id, undo_raw, undo_payload_json, undone_at, _title, source_kind, source_link) =
        row;
    if undone_at.is_some() {
        return Err(StoreError::Conflict("audit_entry_already_undone".into()));
    }
    let undo_kind = undo_raw
        .as_deref()
        .map(parse_undo_kind)
        .transpose()?
        .ok_or_else(|| StoreError::Rejected("audit_entry_not_undoable".into()))?;

    let claimed = w.exec(
        Query::update()
            .table("proposal_audit_logs")
            .values([("undone_at", Some(now).into())])
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(audit_id))
            .and_where(Expr::col("undone_at").is_null()),
    )?;
    if claimed == 0 {
        return Err(StoreError::Conflict("audit_entry_already_undone".into()));
    }

    match undo_kind {
        ProposalUndoKind::RestoreArchived => {
            let pid = proposal_id
                .as_deref()
                .ok_or_else(|| StoreError::Rejected("missing proposal_id on audit".into()))?;
            let cur = get_raw_proposal(w, ws, pid)?;
            if cur.status != ProposalStatus::Archived {
                return Err(StoreError::Conflict(format!(
                    "proposal {pid} is no longer archived (status {})",
                    cur.status.as_str()
                )));
            }
            let _ = restore_proposal(w, ws, actor, pid, now)?;
        }
        ProposalUndoKind::RestoreDismissed => {
            let pid = proposal_id
                .as_deref()
                .ok_or_else(|| StoreError::Rejected("missing proposal_id on audit".into()))?;
            let cur = get_raw_proposal(w, ws, pid)?;
            if cur.status != ProposalStatus::Dismissed {
                return Err(StoreError::Conflict(format!(
                    "proposal {pid} is no longer dismissed (status {})",
                    cur.status.as_str()
                )));
            }
            let _ = restore_proposal(w, ws, actor, pid, now)?;
        }
        ProposalUndoKind::PullObserving => {
            let pid = proposal_id
                .as_deref()
                .ok_or_else(|| StoreError::Rejected("missing proposal_id on audit".into()))?;
            let cur = get_raw_proposal(w, ws, pid)?;
            if cur.status != ProposalStatus::Observing {
                return Err(StoreError::Conflict(format!(
                    "proposal {pid} is no longer observing (status {})",
                    cur.status.as_str()
                )));
            }
            let _ = pull_from_observing(w, ws, actor, pid, now)?;
        }
        ProposalUndoKind::RestoreSettings => {
            let payload = undo_payload_json
                .as_deref()
                .ok_or_else(|| StoreError::Rejected("missing settings snapshot".into()))?;
            let prev: ProposalSettingsView = serde_json::from_str(payload)
                .map_err(|e| StoreError::Conflict(format!("invalid settings undo payload: {e}")))?;
            let cur = get_settings(w, ws)?;
            let restored = ProposalSettingsView {
                last_digest_sent_at: cur.last_digest_sent_at,
                revision: cur.revision + 1,
                updated_by: actor.to_owned(),
                updated_at: now,
                ..prev
            };
            save_settings_row(w, ws, cur.revision, &restored, now)?;
            record_audit(
                w,
                ws,
                None,
                None,
                ProposalAuditAction::SettingsUpdated,
                "settings",
                &format!(
                    "{}:{}->{}:{}",
                    cur.weekly_cap_mode.as_str(),
                    cur.weekly_cap_limit,
                    restored.weekly_cap_mode.as_str(),
                    restored.weekly_cap_limit
                ),
                "undo_settings_update",
                &source_kind,
                &source_link,
                actor,
                None,
                None,
                now,
            )?;
            emit_proposal(w, ws, "*");
        }
    }

    get_audit_log_by_id(w, ws, audit_id)?
        .ok_or_else(|| StoreError::NotFound("audit missing after undo"))
}

pub fn weekly_digest(r: &mut impl Read, ws: &str, now: i64) -> Result<ProposalWeeklyDigestView> {
    let settings = get_settings(r, ws)?;
    let window_start = now - WEEKLY_CAP_WINDOW_MS;
    let stale_cutoff = now - STALE_CLEANUP_PROMPT_DAYS * DAY_MS;

    let newly_added_raw = r.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("created_at").gte(window_start))
            .and_where(Expr::col("status").ne(ProposalStatus::Merged.as_str()))
            .order_by("created_at", Order::Desc)
            .limit(RECENT_DIGEST_LIMIT),
        read_raw_proposal,
    )?;
    let trending_raw = r.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("status").eq(ProposalStatus::Resting.as_str()))
            .and_where(Expr::col("occurrences").gte(2_i64))
            .order_by("occurrences", Order::Desc)
            .limit(RECENT_DIGEST_LIMIT),
        read_raw_proposal,
    )?;
    let stale_raw = r.all(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("status").eq(ProposalStatus::Resting.as_str()))
            .and_where(Expr::col("last_mentioned_at").lte(stale_cutoff))
            .order_by("last_mentioned_at", Order::Asc)
            .limit(RECENT_DIGEST_LIMIT),
        read_raw_proposal,
    )?;

    let newly_added = hydrate_many(
        r,
        ws,
        newly_added_raw,
        settings.repetition_wake_threshold,
        now,
    )?;
    let trending_repeated =
        hydrate_many(r, ws, trending_raw, settings.repetition_wake_threshold, now)?;
    let stale_for_cleanup =
        hydrate_many(r, ws, stale_raw, settings.repetition_wake_threshold, now)?;

    Ok(ProposalWeeklyDigestView {
        workspace_id: WorkspaceId::from(ws),
        window_start,
        window_end: now,
        newly_added,
        trending_repeated,
        stale_for_cleanup,
    })
}

pub fn mark_digest_sent(w: &mut W<'_>, ws: &str, now: i64) -> Result<()> {
    ensure_settings_row(w, ws, now)?;
    w.exec(
        Query::update()
            .table("proposal_settings")
            .value("last_digest_sent_at", Some(now))
            .and_where(Expr::col("workspace_id").eq(ws)),
    )?;
    Ok(())
}

/// Helper for brief rendering: returns top `limit` attention-due proposals without overflowing.
pub fn brief_attention_proposals(
    r: &mut impl Read,
    ws: &str,
    now: i64,
    limit: usize,
) -> Result<Vec<ProposalView>> {
    let mut list = list_proposals(r, ws, now)?;
    if list.attention.len() > limit {
        list.attention.truncate(limit);
    }
    Ok(list.attention)
}

/// Check if an inline thread offer message has already been parked as a proposal.
pub fn find_by_origin_offer(
    r: &mut impl Read,
    ws: &str,
    message_id: &str,
    offer_id: &str,
    now: i64,
) -> Result<Option<ProposalView>> {
    let raw = r.one(
        Query::select()
            .columns(all_proposal_columns())
            .from("proposals")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("origin_offer_message_id").eq(message_id))
            .and_where(Expr::col("origin_offer_id").eq(offer_id)),
        read_raw_proposal,
    )?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let settings = get_settings(r, ws)?;
    Ok(Some(hydrate_one(
        r,
        ws,
        raw,
        settings.repetition_wake_threshold,
        now,
    )?))
}

/// Resolve all distinct wake target identifiers (party id, sender account id, space id) associated
/// with an incoming channel message so `person_reply` proposal wakeups can fire reliably.
pub fn chan_message_wake_targets(
    r: &mut impl Read,
    ws: &str,
    message_id: &str,
) -> Result<Vec<String>> {
    let row = r.one(
        Query::select()
            .columns(["sender_party_id", "sender_account_id", "space_id"])
            .from("chan_messages")
            .and_where(Expr::col("workspace_id").eq(ws))
            .and_where(Expr::col("id").eq(message_id)),
        |row| {
            Ok((
                row.get::<Option<String>>(0)?,
                row.get::<Option<String>>(1)?,
                row.get::<Option<String>>(2)?,
            ))
        },
    )?;
    let Some((sender_party_id, sender_account_id, space_id)) = row else {
        return Ok(Vec::new());
    };
    let mut targets = Vec::new();
    let mut push_unique = |val: Option<String>| {
        if let Some(v) = val {
            let trimmed = v.trim().to_owned();
            if !trimmed.is_empty() && !targets.contains(&trimmed) {
                targets.push(trimmed);
            }
        }
    };
    let need_account_party = sender_party_id.is_none();
    push_unique(sender_party_id);
    if need_account_party && let Some(ref account_id) = sender_account_id {
        let acct_party = r
            .one(
                Query::select()
                    .column("party_id")
                    .from("accounts")
                    .and_where(Expr::col("workspace_id").eq(ws))
                    .and_where(Expr::col("id").eq(account_id)),
                |row| row.get::<Option<String>>(0),
            )?
            .flatten();
        push_unique(acct_party);
    }
    push_unique(sender_account_id);
    push_unique(space_id);
    Ok(targets)
}

/// Bounded default display preview helper used in digest/summary notes.
pub fn brief_preview_title(p: &ProposalView) -> String {
    truncate_line(&p.title, 72)
}

/// Bound constant sanity check re-exported for callers.
pub const DEFAULT_UI_ATTENTION_LIMIT: usize = DEFAULT_ATTENTION_DISPLAY_CAP;
