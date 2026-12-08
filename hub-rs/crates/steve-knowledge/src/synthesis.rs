//! Event-driven `## Overview` synthesis, quiet weekly Feed summary, and observation buffer expiry.
//!
//! Hard invariants:
//! - Zero-change days make **0 model calls** (`steve_memory_refresh_skipped_total`).
//! - Overview synthesis reads ONLY active atomic blocks (never old overview prose) to prevent
//!   recursive summary drift.
//! - Replaces the legacy 03:40 `kept_notice` interruption with a single quiet weekly Feed digest
//!   plus a revert-rate health alert (`MEMORY_REVERT_ALERT_RATIO`).

use std::collections::HashSet;

use steve_modules::{ApiError, ApiResult, Modules, Tier};
use steve_store::knowledge::{
    Documents, MemoryEntries, MemoryEvidences, MemoryKind, MemoryRevisions, Observations,
    OriginClass, RevisionStatus, SourceRole, SourceRow,
};
use steve_store::profile::ProfileSourceExclusions;
use steve_store::{Members, Read, W};
use steve_types::{ProfileSourceKind, ProfileSynthesisRefreshStatus};

use crate::memory_file::{self, parse_memory_file, read_memory_file_from_disk};
use crate::policy::{DAY_MS, MemorySettings};

/// Deterministic decision returned by [`evaluate_overview_trigger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverviewTrigger {
    SkipNoChange,
    SkipBelowThreshold,
    RefreshDirtyCount,
    RefreshStaleAge,
}

impl OverviewTrigger {
    pub fn should_refresh(self) -> bool {
        matches!(self, Self::RefreshDirtyCount | Self::RefreshStaleAge)
    }

    pub fn skip_reason(self) -> Option<&'static str> {
        match self {
            Self::SkipNoChange => Some("no_change"),
            Self::SkipBelowThreshold => Some("below_threshold"),
            _ => None,
        }
    }
}

/// Pure deterministic gate for event-driven overview refresh:
/// - `dirty_count == 0` -> `SkipNoChange` (0 model calls)
/// - `dirty_count >= settings.synthesis_min_new_facts` -> `RefreshDirtyCount`
/// - `dirty_count >= 1` and oldest dirty age >= `settings.synthesis_max_stale_days` -> `RefreshStaleAge`
/// - else -> `SkipBelowThreshold` (0 model calls)
pub fn evaluate_overview_trigger(
    dirty_count: i64,
    oldest_dirty_at: Option<i64>,
    now: i64,
    settings: &MemorySettings,
) -> OverviewTrigger {
    if dirty_count <= 0 {
        return OverviewTrigger::SkipNoChange;
    }
    if dirty_count >= settings.synthesis_min_new_facts {
        return OverviewTrigger::RefreshDirtyCount;
    }
    if let Some(oldest) = oldest_dirty_at
        && now.saturating_sub(oldest) >= settings.synthesis_max_stale_days * DAY_MS
    {
        return OverviewTrigger::RefreshStaleAge;
    }
    OverviewTrigger::SkipBelowThreshold
}

/// Summary of one overview refresh check/execution (for telemetry and tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewRefreshResult {
    pub trigger: OverviewTrigger,
    pub model_called: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub updated: bool,
}

/// Evaluates and, if triggered, refreshes `## Overview` for one memory Markdown file.
/// Feeds ONLY active atomic blocks (never old overview text) to avoid recursive summary drift.
pub async fn maybe_refresh_overview(
    m: &Modules,
    source: &SourceRow,
    rel_path: &str,
    now: i64,
) -> ApiResult<OverviewRefreshResult> {
    if source.role != SourceRole::Memory {
        return Ok(OverviewRefreshResult {
            trigger: OverviewTrigger::SkipNoChange,
            model_called: false,
            input_tokens: 0,
            output_tokens: 0,
            updated: false,
        });
    }
    let src_id = source.id.clone();
    let ws = source.workspace_id.clone();
    let rel = rel_path.to_string();
    let (trigger, _settings) = m
        .blocking(move |m| {
            crate::read_api(&m.store, |c| {
                let settings = MemorySettings::load(c, &ws);
                let last_refresh = MemoryRevisions(c)
                    .last_overview_refresh(&src_id, &rel)?
                    .unwrap_or(0);
                let (dirty_count, oldest_dirty) =
                    MemoryEntries(c).count_dirty_atomic_since(&src_id, &rel, last_refresh)?;
                let trig = evaluate_overview_trigger(dirty_count, oldest_dirty, now, &settings);
                Ok::<_, ApiError>((trig, settings))
            })
        })
        .await?;

    if let Some(reason) = trigger.skip_reason() {
        metrics::counter!(
            "steve_memory_refresh_skipped_total",
            "kind" => "overview",
            "reason" => reason
        )
        .increment(1);
        return Ok(OverviewRefreshResult {
            trigger,
            model_called: false,
            input_tokens: 0,
            output_tokens: 0,
            updated: false,
        });
    }

    let outcome = run_overview_synthesis(m, source, rel_path, None, now, true).await?;
    Ok(OverviewRefreshResult {
        trigger,
        model_called: outcome.model_called,
        input_tokens: outcome.input_tokens,
        output_tokens: outcome.output_tokens,
        updated: outcome.updated,
    })
}

/// Explicit `"update now"` overview synthesis trigger (#1208): bypasses the dirty-count and
/// stale-age thresholds, feeds only active atomic blocks, and enforces owner-protection/tombstone
/// rules without failing if the model backend is unavailable.
pub async fn refresh_overview_now(
    m: &Modules,
    source: &SourceRow,
    rel_path: &str,
    user_id: Option<&str>,
    now: i64,
) -> ApiResult<ProfileSynthesisRefreshStatus> {
    if source.role != SourceRole::Memory || source.paused {
        return Ok(ProfileSynthesisRefreshStatus::Skipped);
    }
    let outcome = run_overview_synthesis(m, source, rel_path, user_id, now, false).await?;
    Ok(outcome.status)
}

struct SynthesisRunOutcome {
    model_called: bool,
    input_tokens: u64,
    output_tokens: u64,
    updated: bool,
    status: ProfileSynthesisRefreshStatus,
}

#[derive(Default)]
struct ExcludedBlocks {
    anchors: HashSet<String>,
    obsidian_ids: HashSet<String>,
    shas: HashSet<String>,
}

impl ExcludedBlocks {
    fn contains(&self, b: &memory_file::ParsedBlock) -> bool {
        self.anchors.contains(&b.block_anchor)
            || b.obsidian_id
                .as_deref()
                .is_some_and(|oid| self.obsidian_ids.contains(oid))
            || self.shas.contains(&b.content_sha256)
    }
}

async fn run_overview_synthesis(
    m: &Modules,
    source: &SourceRow,
    rel_path: &str,
    user_id: Option<&str>,
    now: i64,
    propagate_gateway_err: bool,
) -> ApiResult<SynthesisRunOutcome> {
    // Read ONLY active atomic blocks from disk (never old `## Overview` prose).
    let Some(raw_md) = read_memory_file_from_disk(source, rel_path)? else {
        return Ok(SynthesisRunOutcome {
            model_called: false,
            input_tokens: 0,
            output_tokens: 0,
            updated: false,
            status: ProfileSynthesisRefreshStatus::Unchanged,
        });
    };
    let excluded = if rel_path == memory_file::target_rel_path("me", "me") {
        let ws = source.workspace_id.clone();
        let src_id = source.id.clone();
        let created_by = source.created_by.clone();
        let rel = rel_path.to_owned();
        let uid_override = user_id.map(str::to_owned);
        m.blocking(move |m| {
            crate::read_api(&m.store, |c| {
                let target_user = if let Some(u) = uid_override.filter(|u| !u.trim().is_empty()) {
                    Some(u)
                } else if !created_by.trim().is_empty() {
                    Some(created_by)
                } else {
                    Members::new(c).first(&ws)?
                };
                let Some(uid) = target_user else {
                    return Ok::<_, ApiError>(ExcludedBlocks::default());
                };
                let exclusions: HashSet<(ProfileSourceKind, String)> = ProfileSourceExclusions(c)
                    .list_for_user(&ws, &uid)?
                    .into_iter()
                    .collect();
                if exclusions.is_empty() {
                    return Ok(ExcludedBlocks::default());
                }
                let entries = MemoryEntries(c).active_by_source_path(&src_id, &rel)?;
                let entry_ids: Vec<&str> = entries.iter().map(|e| e.id.as_str()).collect();
                let evs = MemoryEvidences(c).list_for_entries(&entry_ids)?;
                let mut ev_by_entry: std::collections::HashMap<
                    &str,
                    Vec<&steve_store::knowledge::MemoryEvidenceRow>,
                > = std::collections::HashMap::new();
                for ev in &evs {
                    ev_by_entry
                        .entry(ev.entry_id.as_str())
                        .or_default()
                        .push(ev);
                }
                let mut out = ExcludedBlocks::default();
                for entry in &entries {
                    // Only human edits/file-owned entries bypass source exclusion; extracted `OwnerExplicit`
                    // signals (from digest, drafts, or chat) stay governed by their evidence origins, while
                    // UI-created `profile_ui` lines are spared in `is_origin_excluded`.
                    if matches!(
                        entry.origin_class,
                        OriginClass::OwnerEdited | OriginClass::OwnerFile
                    ) {
                        continue;
                    }
                    let Some(list) = ev_by_entry.get(entry.id.as_str()) else {
                        continue;
                    };
                    if list.is_empty() {
                        continue;
                    }
                    let mut all_excluded = true;
                    for ev in list {
                        if !crate::profile::is_origin_excluded(
                            c,
                            &ws,
                            &exclusions,
                            &ev.origin_kind,
                            &ev.origin_id,
                            Some(&ev.origin_label),
                        )? {
                            all_excluded = false;
                            break;
                        }
                    }
                    if all_excluded {
                        out.anchors.insert(entry.block_anchor.clone());
                        if let Some(ref oid) = entry.obsidian_id {
                            out.obsidian_ids.insert(oid.clone());
                        }
                        out.shas.insert(entry.content_sha256.clone());
                    }
                }
                Ok(out)
            })
        })
        .await?
    } else {
        ExcludedBlocks::default()
    };
    let parsed = parse_memory_file(rel_path, &raw_md);
    let atomic_bullets: Vec<String> = parsed
        .blocks
        .iter()
        .filter(|b| b.kind != MemoryKind::Overview && !excluded.contains(b))
        .map(|b| format!("- [{}] {}", b.kind.code(), b.text))
        .collect();
    if atomic_bullets.is_empty() {
        metrics::counter!(
            "steve_memory_refresh_skipped_total",
            "kind" => "overview",
            "reason" => "no_change"
        )
        .increment(1);
        return Ok(SynthesisRunOutcome {
            model_called: false,
            input_tokens: 0,
            output_tokens: 0,
            updated: false,
            status: ProfileSynthesisRefreshStatus::Unchanged,
        });
    }

    let prompt = format!(
        "Write a concise 2-4 sentence overview for `{rel_path}` strictly summarizing ONLY the atomic facts/rules below. Do not invent anything not listed.\n\n{}",
        atomic_bullets.join("\n")
    );
    let answer = match steve_modules::gateway::tagged(
        "memory_overview",
        &source.workspace_id,
        m.gateway.run(Tier::Fast, &prompt, crate::extract::TIMEOUT),
    )
    .await
    {
        Ok(ans) => ans,
        Err(e) if !propagate_gateway_err => {
            tracing::warn!("profile overview synthesis unavailable: {e}");
            return Ok(SynthesisRunOutcome {
                model_called: false,
                input_tokens: 0,
                output_tokens: 0,
                updated: false,
                status: ProfileSynthesisRefreshStatus::Unavailable,
            });
        }
        Err(e) => return Err(ApiError::Internal(format!("gateway: {e}"))),
    };

    let input_tokens: u64 = answer
        .usage
        .iter()
        .map(|u| {
            u.tokens.input.unwrap_or(0).max(0) as u64
                + u.tokens.cache_read.unwrap_or(0).max(0) as u64
        })
        .sum();
    let output_tokens: u64 = answer
        .usage
        .iter()
        .map(|u| u.tokens.output.unwrap_or(0).max(0) as u64)
        .sum();
    metrics::counter!(
        "steve_memory_synthesis_tokens_total",
        "kind" => "overview",
        "direction" => "input"
    )
    .increment(input_tokens);
    metrics::counter!(
        "steve_memory_synthesis_tokens_total",
        "kind" => "overview",
        "direction" => "output"
    )
    .increment(output_tokens);

    let overview = answer.text.trim().to_string();
    if overview.is_empty() {
        return Ok(SynthesisRunOutcome {
            model_called: true,
            input_tokens,
            output_tokens,
            updated: false,
            status: ProfileSynthesisRefreshStatus::Unchanged,
        });
    }

    let src = source.clone();
    let rel = rel_path.to_string();
    let subj_type = parsed.subject_type.clone();
    let subj_id = parsed.subject_id.clone();
    let (updated, status) = m
        .blocking(move |m| {
            m.store.write(|tx| {
                if memory_file::matches_tombstone(
                    tx,
                    &src.workspace_id,
                    &subj_type,
                    &subj_id,
                    &overview,
                )? {
                    return Ok::<_, ApiError>((false, ProfileSynthesisRefreshStatus::Tombstoned));
                }
                let rev =
                    memory_file::apply_overview_refresh(tx, &src, &rel, &overview, "steve", now)?;
                let status = match rev.as_ref() {
                    Some(r) if r.status == RevisionStatus::Proposed => {
                        ProfileSynthesisRefreshStatus::Proposed
                    }
                    Some(_) => ProfileSynthesisRefreshStatus::Updated,
                    None => ProfileSynthesisRefreshStatus::Unchanged,
                };
                Ok((rev.is_some(), status))
            })
        })
        .await?;

    Ok(SynthesisRunOutcome {
        model_called: true,
        input_tokens,
        output_tokens,
        updated,
        status,
    })
}

/// Checks every active file in every unpaused `role = memory` folder source of `ws` and refreshes
/// overviews only for files that pass [`evaluate_overview_trigger`]. Zero-change days make 0 calls.
pub async fn maybe_refresh_ws_overviews(
    m: &Modules,
    ws: &str,
    now: i64,
) -> ApiResult<Vec<OverviewRefreshResult>> {
    let ws_owned = ws.to_string();
    let targets: Vec<(SourceRow, String)> = m
        .blocking(move |m| {
            crate::read_api(&m.store, |c| {
                let mut out = Vec::new();
                for src in Documents(c).memory_folder_sources(&ws_owned)? {
                    if src.paused {
                        continue;
                    }
                    for doc in Documents(c).docs_of_source(&src.id)? {
                        if doc.status == "active" {
                            out.push((src.clone(), doc.r#ref));
                        }
                    }
                }
                Ok::<_, ApiError>(out)
            })
        })
        .await?;

    let mut results = Vec::with_capacity(targets.len());
    for (src, rel) in targets {
        results.push(maybe_refresh_overview(m, &src, &rel, now).await?);
    }
    Ok(results)
}

/// Emits at most one quiet weekly Feed summary of silent memory writes (replaces legacy 03:40
/// `kept_notice` interruptions) and evaluates the rolling revert-rate health alert.
pub fn maybe_emit_weekly_feed_summary(tx: &mut W<'_>, ws: &str, now: i64) -> ApiResult<bool> {
    const MARK_FEED: &str = "memory:feed_summary_last";
    const MARK_ALERT: &str = "memory:revert_alert_last";

    let settings = MemorySettings::load(tx, ws);
    let interval_ms = settings.feed_summary_interval_days * DAY_MS;
    let last_feed: i64 = Documents(tx)
        .mark(ws, MARK_FEED)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut emitted = false;
    if last_feed == 0 || now.saturating_sub(last_feed) >= interval_ms {
        let since = if last_feed == 0 {
            now.saturating_sub(interval_ms)
        } else {
            last_feed
        };
        let applied = MemoryRevisions(tx).list_applied_since(ws, since)?;
        if !applied.is_empty() {
            let files: HashSet<&str> = applied.iter().map(|r| r.rel_path.as_str()).collect();
            let text = steve_i18n::t!(
                "knowledge.feed.weekly_summary",
                count = applied.len(),
                files = files.len()
            );
            steve_store::notify::post_in(
                tx,
                ws,
                "memory_digest",
                steve_store::notify::NoticeClass::info(None),
                &text,
            )?;
            emitted = true;
        }
        Documents(tx).set_mark(ws, MARK_FEED, &now.to_string(), now)?;
    }

    // Rolling revert-rate health alert.
    let window_ms = settings.revert_alert_window_days * DAY_MS;
    let last_alert: i64 = Documents(tx)
        .mark(ws, MARK_ALERT)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if now.saturating_sub(last_alert) >= window_ms {
        let (total, reverted) =
            MemoryRevisions(tx).revert_window_counts(ws, now.saturating_sub(window_ms))?;
        if total >= settings.revert_alert_min_writes
            && (reverted as f64 / total as f64) > settings.revert_alert_ratio
        {
            metrics::counter!(
                "steve_memory_reverted_total",
                "reason" => "alert_threshold_exceeded"
            )
            .increment(1);
            let text = steve_i18n::t!(
                "knowledge.feed.revert_alert",
                days = settings.revert_alert_window_days,
                reverted = reverted,
                total = total
            );
            steve_store::notify::post_in(
                tx,
                ws,
                "memory_health",
                steve_store::notify::NoticeClass::warn(None),
                &text,
            )?;
            Documents(tx).set_mark(ws, MARK_ALERT, &now.to_string(), now)?;
        }
    }

    Ok(emitted)
}

/// Expires buffered observations whose `expires_at <= now` (90-day TTL by default).
pub fn expire_observations_in(tx: &mut W<'_>, ws: &str, now: i64) -> steve_store::Result<usize> {
    Observations(tx).expire_due(ws, now)
}

/// Counts active vs pending observations in a workspace (used by diagnostics/tests).
pub fn pending_observation_count(c: &mut impl Read, ws: &str) -> steve_store::Result<usize> {
    Ok(Observations(c).list_pending(ws)?.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_overview_trigger_skips_zero_change_and_fires_on_threshold_or_age() {
        let settings = MemorySettings::default();
        let now = 1_800_000_000_000i64;
        assert_eq!(
            evaluate_overview_trigger(0, None, now, &settings),
            OverviewTrigger::SkipNoChange
        );
        assert_eq!(
            evaluate_overview_trigger(2, Some(now - DAY_MS), now, &settings),
            OverviewTrigger::SkipBelowThreshold
        );
        assert_eq!(
            evaluate_overview_trigger(3, Some(now - DAY_MS), now, &settings),
            OverviewTrigger::RefreshDirtyCount
        );
        assert_eq!(
            evaluate_overview_trigger(1, Some(now - 8 * DAY_MS), now, &settings),
            OverviewTrigger::RefreshStaleAge
        );
    }

    #[tokio::test]
    async fn excluded_sources_drop_me_ingest_and_omit_non_owner_blocks_from_me_overview_synthesis()
    {
        use steve_modules::Clock;
        use steve_modules::testkit::{ME, TestEnv, WS};
        use steve_store::base::{Level, Visibility};
        use steve_store::knowledge::{ConfidenceTier, OriginClass, SourceTrustTier};
        use steve_store::profile::{ProfileSourceExclusions, STEVE_CHAT_SOURCE_ID};
        use steve_types::ProfileSourceKind;

        use crate::ingest::{IngestDropReason, IngestItem, IngestOutcome, ingest_in};
        use crate::memory_file::{MemoryWriteEvidence, MemoryWriteRequest, apply_memory_add};
        use crate::sources::folder::FolderPolicy;

        let env = TestEnv::new(|r| {
            r.decision(
                crate::candidates::SUBJECT,
                Box::new(crate::candidates::MemDecisions),
            );
        });
        let policy = FolderPolicy::new(env.dir.path(), env.dir.path().join(".steve"));
        let now = env.clock.now();

        steve_store::testkit::knowledge::seed_mail_threads(env.store())
            .expect("seed mail threads 1");
        steve_store::testkit::knowledge::seed_scoped_mail_threads(env.store())
            .expect("seed mail threads 2");
        steve_store::testkit::knowledge::seed_profile_exclusion_origins(env.store())
            .expect("seed profile exclusion origins");

        env.store()
            .write(|tx| {
                ProfileSourceExclusions(tx).set_excluded(
                    WS,
                    ME,
                    ProfileSourceKind::ChannelSpace,
                    "sp_excl",
                    true,
                    now,
                )?;
                ProfileSourceExclusions(tx).set_excluded(
                    WS,
                    ME,
                    ProfileSourceKind::MailConnection,
                    "mail_conn",
                    true,
                    now,
                )?;
                ProfileSourceExclusions(tx).set_excluded(
                    WS,
                    ME,
                    ProfileSourceKind::SteveChat,
                    STEVE_CHAT_SOURCE_ID,
                    true,
                    now,
                )?;
                Ok::<_, steve_store::StoreError>(())
            })
            .expect("seed exclusions");

        // 1. `ingest_in` drops personal (`me`) items across direct, digest, mail_thread, and draft
        //    origins from excluded sources, while allowing explicit `profile_ui` writes.
        for (idx, (origin_kind, origin_id, origin_label)) in [
            ("space", "sp_excl", "Test"),
            ("mail", "private_mail", "Test"),
            ("mail_thread", "private_mail", "Test"),
            ("chat", "chat_conv_1", "Test"),
            ("digest", "dp_space_excl", "space:sp_excl"),
            ("digest", "dp_space_excl", ""),
            ("digest", "dp_mail_excl", "mail_thread:private_mail"),
            ("channel_draft", "cm_excl", "Channel draft sp_excl"),
            ("mail_draft", "md_excl", "Mail draft: Draft 1"),
        ]
        .into_iter()
        .enumerate()
        {
            let outcome = env
                .store()
                .write(|tx| {
                    let res = ingest_in(
                        tx,
                        &policy,
                        WS,
                        &IngestItem {
                            kind: MemoryKind::Preference,
                            subject_type: "me".into(),
                            subject_id: "me".into(),
                            subject_name: String::new(),
                            scope_hint: String::new(),
                            text: format!(
                                "Excluded preference #{idx} from {origin_kind}:{origin_id}"
                            ),
                            why: "test exclusion".into(),
                            changes_future_behavior: true,
                            origin_class: OriginClass::OwnerExplicit,
                            source_tier: SourceTrustTier::Tier1Owner,
                            origin_kind: origin_kind.into(),
                            origin_id: origin_id.into(),
                            origin_label: origin_label.into(),
                            episode_key: format!("ep_{origin_kind}_{idx}"),
                            evidence_quote: String::new(),
                            requested_level: Level::Reasoning,
                            visibility: Visibility::Private,
                            actor: ME.into(),
                            created_by: ME.into(),
                            is_explicit_rule: true,
                            enforce_auto_ceiling: false,
                        },
                        now,
                    )
                    .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))?;
                    Ok::<_, steve_store::StoreError>(res)
                })
                .expect("ingest excluded check");
            assert!(
                matches!(
                    outcome,
                    IngestOutcome::Dropped(IngestDropReason::ExcludedSource)
                ),
                "expected ExcludedSource for {origin_kind}:{origin_id} ({origin_label}), got {outcome:?}"
            );
        }

        let ui_outcome = env
            .store()
            .write(|tx| {
                ingest_in(
                    tx,
                    &policy,
                    WS,
                    &IngestItem {
                        kind: MemoryKind::Rule,
                        subject_type: "me".into(),
                        subject_id: "me".into(),
                        subject_name: String::new(),
                        scope_hint: "profile".into(),
                        text: "Manual UI rule bypasses channel exclusion.".into(),
                        why: "owner_profile_write".into(),
                        changes_future_behavior: true,
                        origin_class: OriginClass::OwnerExplicit,
                        source_tier: SourceTrustTier::Tier1Owner,
                        origin_kind: "profile_ui".into(),
                        origin_id: ME.into(),
                        origin_label: "Profile".into(),
                        episode_key: "ep_profile_ui_allowed".into(),
                        evidence_quote: String::new(),
                        requested_level: Level::Reasoning,
                        visibility: Visibility::Private,
                        actor: ME.into(),
                        created_by: ME.into(),
                        is_explicit_rule: true,
                        enforce_auto_ceiling: false,
                    },
                    now,
                )
                .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))
            })
            .expect("ingest profile_ui check");
        assert!(
            !matches!(
                ui_outcome,
                IngestOutcome::Dropped(IngestDropReason::ExcludedSource)
            ),
            "profile_ui write must not be dropped as excluded source: {ui_outcome:?}"
        );

        // 2. Seed existing entries before excluding `sp_excl2` and `scoped_mail_conn`, then
        // verify `refresh_overview_now` omits blocks whose evidences are all excluded (including
        // `OwnerExplicit` digest/draft entries) while keeping `profile_ui` and `OwnerEdited` blocks.
        let source = env
            .store()
            .write(|tx| {
                let source = memory_file::ensure_default_memory_source(tx, &policy, WS, ME, now)
                    .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))?;
                let seeds = [
                    (
                        "Extracted fact from excluded space secret",
                        OriginClass::ImplicitPattern,
                        SourceTrustTier::Tier2Indirect,
                        "space",
                        "sp_excl2",
                        "Seed",
                    ),
                    (
                        "Extracted fact from excluded mail thread secret",
                        OriginClass::ImplicitPattern,
                        SourceTrustTier::Tier2Indirect,
                        "mail",
                        "team_mail",
                        "Seed",
                    ),
                    (
                        "Extracted fact from kept active space",
                        OriginClass::ImplicitPattern,
                        SourceTrustTier::Tier2Indirect,
                        "space",
                        "sp_kept",
                        "Seed",
                    ),
                    (
                        "Owner explicit digest space secret",
                        OriginClass::OwnerExplicit,
                        SourceTrustTier::Tier1Owner,
                        "digest",
                        "dp_space_excl2",
                        "space:sp_excl2",
                    ),
                    (
                        "Owner explicit digest mail secret",
                        OriginClass::OwnerExplicit,
                        SourceTrustTier::Tier1Owner,
                        "digest",
                        "dp_mail_excl2",
                        "mail_thread:team_mail",
                    ),
                    (
                        "Owner explicit channel draft secret",
                        OriginClass::OwnerExplicit,
                        SourceTrustTier::Tier1Owner,
                        "channel_draft",
                        "cm_excl2",
                        "Channel draft sp_excl2",
                    ),
                    (
                        "Owner explicit mail draft secret",
                        OriginClass::OwnerExplicit,
                        SourceTrustTier::Tier1Owner,
                        "mail_draft",
                        "md_excl2",
                        "Mail draft: Draft 2",
                    ),
                    (
                        "Manual profile UI rule survives source exclusion",
                        OriginClass::OwnerExplicit,
                        SourceTrustTier::Tier1Owner,
                        "profile_ui",
                        ME,
                        "Profile",
                    ),
                    (
                        "Owner edited block survives source exclusion",
                        OriginClass::OwnerEdited,
                        SourceTrustTier::Tier1Owner,
                        "digest",
                        "dp_space_excl2",
                        "space:sp_excl2",
                    ),
                ];
                for (
                    idx,
                    (text, origin_class, source_tier, origin_kind, origin_id, origin_label),
                ) in seeds.into_iter().enumerate()
                {
                    apply_memory_add(
                        tx,
                        &source,
                        &MemoryWriteRequest {
                            workspace_id: WS,
                            rel_path: "me.md",
                            doc_title: "Personal Context",
                            kind: if origin_class == OriginClass::OwnerExplicit {
                                MemoryKind::Rule
                            } else {
                                MemoryKind::Preference
                            },
                            subject_type: "me",
                            subject_id: "me",
                            scope_hint: "",
                            text,
                            reason: "seed",
                            origin_class,
                            source_tier,
                            confidence_tier: ConfidenceTier::Corroborated,
                            episode_count: 1,
                            level: Level::Reasoning,
                            visibility: &Visibility::Private,
                            actor: ME,
                            created_by: ME,
                            evidence: vec![MemoryWriteEvidence {
                                origin_kind: origin_kind.into(),
                                origin_id: origin_id.into(),
                                origin_label: origin_label.into(),
                                episode_key: format!("ep_seed_{idx}"),
                                quote_hash: String::new(),
                                rationale: "seed".into(),
                                source_tier,
                            }],
                            now,
                        },
                    )
                    .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))?;
                }
                ProfileSourceExclusions(tx).set_excluded(
                    WS,
                    ME,
                    ProfileSourceKind::ChannelSpace,
                    "sp_excl2",
                    true,
                    now,
                )?;
                ProfileSourceExclusions(tx).set_excluded(
                    WS,
                    ME,
                    ProfileSourceKind::MailConnection,
                    "scoped_mail_conn",
                    true,
                    now,
                )?;
                Ok::<_, steve_store::StoreError>(source)
            })
            .expect("seed entries and exclude");

        env.gateway
            .reply("Focused on kept active workspace signals.");
        let status = refresh_overview_now(&env.modules, &source, "me.md", Some(ME), now)
            .await
            .expect("refresh_overview_now");
        assert_eq!(status, ProfileSynthesisRefreshStatus::Updated);

        let prompt = env.gateway.last_prompt().expect("synthesis prompt");
        assert!(
            prompt.contains("Extracted fact from kept active space"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Manual profile UI rule survives source exclusion"),
            "{prompt}"
        );
        assert!(
            prompt.contains("Owner edited block survives source exclusion"),
            "{prompt}"
        );
        for omitted in [
            "Extracted fact from excluded space secret",
            "Extracted fact from excluded mail thread secret",
            "Owner explicit digest space secret",
            "Owner explicit digest mail secret",
            "Owner explicit channel draft secret",
            "Owner explicit mail draft secret",
        ] {
            assert!(
                !prompt.contains(omitted),
                "excluded entry leaked into synthesis prompt ({omitted}): {prompt}"
            );
        }
    }
}
