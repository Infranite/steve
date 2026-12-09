//! Every metric the Hub exports, in one sorted table: name, kind (with histogram bucket profile),
//! unit, and what it measures (including bounded labels). Names are `steve_<layer>_<object>_<unit>`.
//!
//! Adding a metric:
//! 1. Insert one [`MetricSpec`] into [`METRICS`] in strict lexicographical order by `name`
//!    (enforced by `metrics::tests::catalog_table_is_strictly_sorted_unique_and_well_formed`).
//!    Keeping entries sorted disperses insertions across the table instead of colliding at EOF
//!    across parallel pull requests.
//! 2. No per-metric `*_are_described_and_recorded` boilerplate test is needed in `metrics.rs`:
//!    `metrics::tests::every_catalog_metric_is_described_and_recordable` automatically checks
//!    description, Prometheus type, sample recording, and custom histogram buckets for every entry
//!    in [`METRICS`]. Add targeted tests in `metrics.rs` only for custom recording helpers, label
//!    removal, or runtime endpoint behavior.

use metrics::Unit::{self, Bytes, Count, Seconds};
use metrics::{describe_counter, describe_gauge, describe_histogram};

/// Bucket profile for a histogram metric.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Buckets {
    /// Short latency durations (`DEFAULT_BUCKETS`).
    Default,
    /// Counts per operation rather than durations (`COUNT_BUCKETS`).
    Count,
    /// Long-running durations up to days (`LONG_BUCKETS`).
    Long,
    /// Token counts across a turn's context window (`TOKEN_BUCKETS`).
    Tokens,
    /// Wire payload sizes in bytes up to `MAX_FRAME` (`BYTE_BUCKETS`).
    Bytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MetricKind {
    Counter,
    Gauge,
    Histogram(Buckets),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MetricSpec {
    pub(super) name: &'static str,
    pub(super) kind: MetricKind,
    pub(super) unit: Option<Unit>,
    pub(super) description: &'static str,
}

impl MetricSpec {
    pub(super) const fn counter(name: &'static str, unit: Unit, description: &'static str) -> Self {
        Self {
            name,
            kind: MetricKind::Counter,
            unit: Some(unit),
            description,
        }
    }

    pub(super) const fn gauge(name: &'static str, unit: Unit, description: &'static str) -> Self {
        Self {
            name,
            kind: MetricKind::Gauge,
            unit: Some(unit),
            description,
        }
    }

    pub(super) const fn unitless_gauge(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            kind: MetricKind::Gauge,
            unit: None,
            description,
        }
    }

    pub(super) const fn histogram(
        name: &'static str,
        unit: Unit,
        buckets: Buckets,
        description: &'static str,
    ) -> Self {
        Self {
            name,
            kind: MetricKind::Histogram(buckets),
            unit: Some(unit),
            description,
        }
    }
}

/// Complete, strictly lexicographically sorted Hub metric catalog.
pub(super) const METRICS: &[MetricSpec] = &[
    MetricSpec::counter(
        "steve_acp_classifier_unavailable_total",
        Count,
        "Tool calls denied or turns stopped because a harness auto-mode classifier returned no safety verdict. Labels: harness, kind (denied, stopped).",
    ),
    MetricSpec::counter(
        "steve_acp_permission_check_status_total",
        Count,
        "Harness permission_check_status signals observed by ACP adapters. Labels: harness, status (checking, done), source (acp, stderr).",
    ),
    MetricSpec::counter(
        "steve_approval_questions_total",
        Count,
        "Agent question cards created for the owner.",
    ),
    MetricSpec::counter(
        "steve_approval_requests_total",
        Count,
        "Session ACP permission requests received by Steve, by resolver and ingress outcome.",
    ),
    MetricSpec::counter(
        "steve_attention_candidates_total",
        Count,
        "Attention candidates processed through the shared intake gate. Labels: connection, type, kind (owner_todo, item_candidate, fyi), outcome (created, deduped, capped, recorded).",
    ),
    MetricSpec::gauge(
        "steve_attention_rows",
        Count,
        "Visible and total attention rows placed on the first screen by web client. Labels: slot.",
    ),
    MetricSpec::histogram(
        "steve_attention_since_seconds",
        Seconds,
        Buckets::Default,
        "Latency of GET /api/me/attention/since.",
    ),
    MetricSpec::counter(
        "steve_attention_upstream_sync_total",
        Count,
        "Upstream completion/cancellation sync updates applied to inferred owner to-dos. Labels: state (done, cancelled, detached).",
    ),
    MetricSpec::counter(
        "steve_auto_accept_blocked_total",
        Count,
        "Automatic acceptances blocked or converted to manual review by deterministic branch/PR verification. Labels: reason (unpushed_without_pr, unpushed_ahead_of_pr, verification_unavailable).",
    ),
    MetricSpec::counter(
        "steve_auto_output_acted_total",
        Count,
        "Automated producer outputs acted on by the owner. Labels: producer (digest, schedule, flow, module).",
    ),
    MetricSpec::counter(
        "steve_auto_output_total",
        Count,
        "Typed automated outputs persisted into auto_outputs. Labels: producer, audience, ask, severity.",
    ),
    MetricSpec::gauge(
        "steve_backup_destination_available_bytes",
        Bytes,
        "Available bytes at the backup destination.",
    ),
    MetricSpec::gauge(
        "steve_backup_destination_required_bytes",
        Bytes,
        "Estimated space for staging and writing a full database backup, based on the SQLite database and WAL sizes.",
    ),
    MetricSpec::histogram(
        "steve_backup_engine_command_seconds",
        Seconds,
        Buckets::Long,
        "Backup engine subprocess duration. Labels: command.",
    ),
    MetricSpec::counter(
        "steve_backup_engine_commands_total",
        Count,
        "Backup engine subprocess invocations. Labels: command, result.",
    ),
    MetricSpec::counter(
        "steve_backup_failures_total",
        Count,
        "Failed backup operations. Labels: operation, purpose, code.",
    ),
    MetricSpec::histogram(
        "steve_backup_operation_seconds",
        Seconds,
        Buckets::Long,
        "Backup operation time. Labels: operation, purpose.",
    ),
    MetricSpec::histogram(
        "steve_backup_phase_seconds",
        Seconds,
        Buckets::Long,
        "Backup phase duration across SQLite, staging and repository boundaries. Labels: phase, purpose.",
    ),
    MetricSpec::counter(
        "steve_backup_reclaimed_bytes_total",
        Bytes,
        "Repository bytes reclaimed by backup pruning.",
    ),
    MetricSpec::gauge(
        "steve_backup_repository_bytes",
        Bytes,
        "Total bytes in the backup repository.",
    ),
    MetricSpec::counter(
        "steve_backup_skipped_caches_total",
        Count,
        "Disposable workspace cache directories excluded during backup staging. Labels: purpose.",
    ),
    MetricSpec::counter(
        "steve_backup_snapshots_deleted_total",
        Count,
        "Expired or incomplete backup snapshots forgotten during retention. Labels: purpose.",
    ),
    MetricSpec::counter(
        "steve_backup_staged_bytes_total",
        Bytes,
        "Bytes copied while staging allowlisted installation files for backup. Labels: purpose.",
    ),
    MetricSpec::counter(
        "steve_backup_staged_files_total",
        Count,
        "Allowlisted installation files staged for backup. Labels: purpose.",
    ),
    MetricSpec::counter(
        "steve_backup_written_bytes_total",
        Bytes,
        "Bytes written by repository initialization, completed backups or restores. Labels: operation, purpose.",
    ),
    MetricSpec::counter(
        "steve_bot_selection_blocked_total",
        Count,
        "Requests with no eligible placement. Counted once for each distinct reason. Label: reason.",
    ),
    MetricSpec::histogram(
        "steve_bot_selection_seconds",
        Seconds,
        Buckets::Default,
        "Time to validate one Bot placement request.",
    ),
    MetricSpec::counter(
        "steve_bot_selection_total",
        Count,
        "Completed Bot placement validations by reason. Label: reason.",
    ),
    MetricSpec::counter(
        "steve_bus_published_total",
        Count,
        "Events published. Labels: type.",
    ),
    MetricSpec::gauge(
        "steve_bus_subscriber_lag",
        Count,
        "Frames the slowest stream subscriber has not read yet.",
    ),
    MetricSpec::counter(
        "steve_bus_tap_evicted_total",
        Count,
        "Events an internal subscriber lost to its full overflow.",
    ),
    MetricSpec::gauge("steve_cache_bytes", Bytes, "Bytes held. Labels: space."),
    MetricSpec::gauge("steve_cache_entries", Count, "Entries held. Labels: space."),
    MetricSpec::counter(
        "steve_cache_invalidations_total",
        Count,
        "Tag invalidations. Labels: kind.",
    ),
    MetricSpec::histogram(
        "steve_cache_load_seconds",
        Seconds,
        Buckets::Default,
        "Loading a missed entry. Labels: space.",
    ),
    MetricSpec::counter(
        "steve_cache_requests_total",
        Count,
        "Cache lookups. Labels: space, result (hit, miss, off).",
    ),
    MetricSpec::counter(
        "steve_calendar_events_synced_total",
        Count,
        "Calendar events written by syncs. Labels: source, op (changed, deleted).",
    ),
    MetricSpec::histogram(
        "steve_calendar_sync_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one calendar connection sync. Labels: source.",
    ),
    MetricSpec::counter(
        "steve_calendar_sync_total",
        Count,
        "Calendar connection sync runs finished. Labels: source, result (ok, err).",
    ),
    MetricSpec::counter(
        "steve_calendar_sync_wake_reset_total",
        Count,
        "Calendar sync per-connection backoff fences reset due to recovery, reauth, or cal.read enablement. Labels: reason (recovery, reauth, cap_enabled).",
    ),
    MetricSpec::counter(
        "steve_change_request_actions_total",
        Count,
        "Automated change-request flow action outcomes. Labels: action (admit, start_review, collect_verdict, merge, rework, escalate, decision), outcome.",
    ),
    MetricSpec::counter(
        "steve_change_request_head_claims_total",
        Count,
        "Atomic head commit claims for change-request review. Labels: outcome (claimed, in_flight, already_reviewed).",
    ),
    MetricSpec::counter(
        "steve_change_request_merge_gates_total",
        Count,
        "Deterministic pre-merge gate evaluations before merging a change request. Labels: gate (head_match, head_ci, target_branch_ci, pre_merge_checks, merge_commit), outcome (passed, blocked, failed).",
    ),
    MetricSpec::counter(
        "steve_channel_audience_evaluation_total",
        Count,
        "Deterministic channel space audience evaluations. Labels: scope (private, workspace, space_only), reason (owner_only, workspace_complete, has_external, foreign_bot_present, bot_count_unknown, membership_unverified, member_count_unknown, members_incomplete, no_recorded_members, non_workspace_member).",
    ),
    MetricSpec::histogram(
        "steve_channel_avatar_fetch_seconds",
        Seconds,
        Buckets::Default,
        "Duration of proxied channel space avatar downloads. Labels: outcome.",
    ),
    MetricSpec::counter(
        "steve_channel_avatar_fetch_total",
        Count,
        "Proxied channel space avatar downloads at the Hub HTTP boundary. Labels: outcome (ok, not_found, disconnected, unsupported, too_large, timeout, busy, invalid_image, no_permission, rate_limited, provider).",
    ),
    MetricSpec::counter(
        "steve_channel_burst_coalesced_total",
        Count,
        "Inbound messages coalesced into a later message within the burst settle window.",
    ),
    MetricSpec::histogram(
        "steve_channel_burst_messages",
        Count,
        Buckets::Default,
        "Number of inbound messages grouped into one reply burst.",
    ),
    MetricSpec::histogram(
        "steve_channel_cleanup_preview_seconds",
        Seconds,
        Buckets::Default,
        "Duration of channel disconnect cleanup preview planning. Labels: level (text, all), outcome (ok, error).",
    ),
    MetricSpec::counter(
        "steve_channel_cleanup_preview_total",
        Count,
        "Channel disconnect cleanup preview requests. Labels: level (text, all), outcome (ok, error).",
    ),
    MetricSpec::histogram(
        "steve_channel_cleanup_run_seconds",
        Seconds,
        Buckets::Long,
        "Duration of confirmed channel disconnect cleanup runs including backup. Labels: level (text, all), outcome (ok, error).",
    ),
    MetricSpec::counter(
        "steve_channel_cleanup_run_total",
        Count,
        "Confirmed channel disconnect cleanup runs. Labels: level (text, all), outcome (ok, error).",
    ),
    MetricSpec::counter(
        "steve_channel_command_tool_calls_total",
        Count,
        "Read-only MCP tool invocations served to owner /a command research runs. Labels: tool, boundary (private, internal, external, unknown).",
    ),
    MetricSpec::histogram(
        "steve_channel_context_assembly_seconds",
        Seconds,
        Buckets::Default,
        "Time spent assembling deterministic conversation context for a channel reply.",
    ),
    MetricSpec::histogram(
        "steve_channel_conversations_list_rows",
        Count,
        Buckets::Count,
        "Conversation rows returned per GET /api/conversations page. Labels: state (all, open, closed, replied).",
    ),
    MetricSpec::histogram(
        "steve_channel_conversations_list_seconds",
        Seconds,
        Buckets::Default,
        "End-to-end duration of GET /api/conversations page reads. Labels: state (all, open, closed, replied), has_search (true, false).",
    ),
    MetricSpec::counter(
        "steve_channel_cross_context_hits_total",
        Count,
        "Cross-context entries assembled for owner-voice replies. Labels: source (me_mem, other_chat, main_thread, item).",
    ),
    MetricSpec::histogram(
        "steve_channel_cross_context_seconds",
        Seconds,
        Buckets::Default,
        "Time spent assembling owner-voice cross-context.",
    ),
    MetricSpec::counter(
        "steve_channel_delivery_skipped_total",
        Count,
        "Channel outbound replies skipped or intercepted before sending. Label: reason (disclosure_nothing_left, research_ineligible, unverified_reply, write_blocked, composer_skip, ask_owner, not_as_you, handoff_ack_suppressed, owner_stopped).",
    ),
    MetricSpec::counter(
        "steve_channel_draft_escalated_total",
        Count,
        "Unhandled @-mention or DM drafts escalated to Inbox after working-hour timeout. Labels: kind (dm, mention).",
    ),
    MetricSpec::counter(
        "steve_channel_ext_ws_dead_letters_total",
        Count,
        "External channel feed messages retained as dead letters instead of closing the session. Labels: reason.",
    ),
    MetricSpec::counter(
        "steve_channel_fail_dismiss_total",
        Count,
        "Channel fail-card dismissals routed by lifecycle state. Labels: path (discard, stale_dismiss).",
    ),
    MetricSpec::counter(
        "steve_channel_group_gate_total",
        Count,
        "Group chat addressee gate decisions before invoking the composer. Labels: result (addressed_to_others, pass).",
    ),
    MetricSpec::histogram(
        "steve_channel_history_sync_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of single-space channel.v2 history backfill loops. Labels: source (on_demand, manual_backfill, cursor_reset, stream_gap).",
    ),
    MetricSpec::counter(
        "steve_channel_history_sync_errors_total",
        Count,
        "Per-message inbound ingest failures encountered during channel.v2 history backfill. Labels: source.",
    ),
    MetricSpec::counter(
        "steve_channel_history_sync_messages_total",
        Count,
        "Messages processed during channel.v2 history backfill. Labels: source, kind (recovered, duplicate, canonical_alias, dropped_unexpected_space).",
    ),
    MetricSpec::counter(
        "steve_channel_history_sync_total",
        Count,
        "Channel.v2 history sync attempts and early exits. Labels: source, outcome.",
    ),
    MetricSpec::counter(
        "steve_channel_ignore_rule_suggestion_total",
        Count,
        "Record-only rule suggestions opened after repeated ignores of similar messages. Labels: category (dm, bot, mention, group).",
    ),
    MetricSpec::counter(
        "steve_channel_im_history_calls_total",
        Count,
        "Backward-paged steve_im_history MCP calls inside research runs. Labels: source (stored, remote_backfill), outcome (ok, refused, error).",
    ),
    MetricSpec::counter(
        "steve_channel_incoming_reactions_total",
        Count,
        "Incoming channel reaction events processed. Labels: change (created, removed), origin (manual, automated, unknown), matched (yes, pending), superseded (yes, no).",
    ),
    MetricSpec::histogram(
        "steve_channel_interaction_ack_seconds",
        Seconds,
        Buckets::Default,
        "Latency from receiving a channel.v2 InteractionTriggered callback to sending InteractionAck.",
    ),
    MetricSpec::counter(
        "steve_channel_interaction_total",
        Count,
        "Inbound channel.v2 live-turn interactive callbacks processed fail-closed. Labels: action, result.",
    ),
    MetricSpec::counter(
        "steve_channel_live_turn_closed_total",
        Count,
        "Bot live turns closed over channel.v2. Labels: status, degraded.",
    ),
    MetricSpec::histogram(
        "steve_channel_live_turn_duration_seconds",
        Seconds,
        Buckets::Default,
        "Wall-clock lifetime of a Bot live turn from turns.open to turns.close.",
    ),
    MetricSpec::counter(
        "steve_channel_live_turn_events_coalesced_total",
        Count,
        "No-op or empty live turn runtime updates coalesced at the Hub boundary.",
    ),
    MetricSpec::counter(
        "steve_channel_live_turn_events_total",
        Count,
        "Incremental channel.v2 live turn events pushed to plugins. Labels: kind, result.",
    ),
    MetricSpec::counter(
        "steve_channel_live_turn_opened_total",
        Count,
        "Bot live turns opened over channel.v2. Labels: degraded (true, false).",
    ),
    MetricSpec::counter(
        "steve_channel_manual_backfill_runs_total",
        Count,
        "Owner-initiated manual channel connection backfill API runs completed.",
    ),
    MetricSpec::histogram(
        "steve_channel_media_prepare_seconds",
        Seconds,
        Buckets::Default,
        "Time spent fetching and extracting media attachments for a channel reply.",
    ),
    MetricSpec::counter(
        "steve_channel_media_prepare_total",
        Count,
        "Channel media preparation outcomes. Labels: outcome (ok, cached, unsupported, failed, timeout).",
    ),
    MetricSpec::counter(
        "steve_channel_message_context_requests_total",
        Count,
        "Decision-card context reads for inbound and outbound channel messages. Labels: direction (in, out, unknown), outcome (ok, error).",
    ),
    MetricSpec::histogram(
        "steve_channel_message_context_seconds",
        Seconds,
        Buckets::Default,
        "Latency of assembling channel decision-card message context.",
    ),
    MetricSpec::counter(
        "steve_channel_new_group_silent_total",
        Count,
        "Newly discovered bot groups initialized in default silent-record mode instead of opening an inbox ask card.",
    ),
    MetricSpec::counter(
        "steve_channel_proactive_notify_total",
        Count,
        "Durable proactive completion/attention outbox admissions, recoveries, and deliveries. Labels: stage, outcome.",
    ),
    MetricSpec::counter(
        "steve_channel_record_around_total",
        Count,
        "Conversation record jumps anchored to a target message. Labels: outcome (hit, miss, purged).",
    ),
    MetricSpec::histogram(
        "steve_channel_record_older_remote_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of backward remote list_history paging requests for older conversation records.",
    ),
    MetricSpec::counter(
        "steve_channel_record_older_remote_total",
        Count,
        "Backward remote conversation record paging outcomes. Labels: outcome (fetched, coalesced, exhausted, unsupported, unavailable, error, timeout).",
    ),
    MetricSpec::counter(
        "steve_channel_reply_splits_total",
        Count,
        "Burst reply deliveries split vs single. Labels: split (single, multi).",
    ),
    MetricSpec::counter(
        "steve_channel_skip_recovery_total",
        Count,
        "Deterministic owner recovery actions invoked on skipped channel replies. Labels: action (draft_for_approval), result (ok, reused, forbidden, error).",
    ),
    MetricSpec::histogram(
        "steve_channel_supersession_seconds",
        Seconds,
        Buckets::Default,
        "Duration of channel presence supersession checks and updates. Labels: caller (owner_message, peer_follow_up, reaction, later_turn, setting), outcome (skipped_history, empty, applied, error).",
    ),
    MetricSpec::counter(
        "steve_channel_supersession_total",
        Count,
        "Channel presence supersession passes by caller and outcome. Labels: caller (owner_message, peer_follow_up, reaction, later_turn, setting), outcome (skipped_history, empty, applied, error).",
    ),
    MetricSpec::histogram(
        "steve_channel_supersession_write_lock_seconds",
        Seconds,
        Buckets::Default,
        "Time spent holding the SQLite write lock while applying channel presence supersession. Labels: caller (owner_message, peer_follow_up, reaction, later_turn, setting).",
    ),
    MetricSpec::counter(
        "steve_channel_task_bind_total",
        Count,
        "Channel task binding attempts and suppressions for created items. Labels: outcome (bound, skipped), mode (live_turn, thread_append), reason (bot_requester, non_human_requester, no_ack, propose).",
    ),
    MetricSpec::counter(
        "steve_channel_thread_append_chunks_total",
        Count,
        "Total deterministic plain/code-fence chunks sent by delegated-user thread appends.",
    ),
    MetricSpec::counter(
        "steve_channel_thread_append_disclosure_total",
        Count,
        "Cumulative outbound disclosure check outcomes for persistent conversation scopes. Labels: stage, verdict.",
    ),
    MetricSpec::counter(
        "steve_channel_thread_append_total",
        Count,
        "Delegated-user same-thread key-node appends (started/milestone/blocked/terminal). Labels: stage, outcome.",
    ),
    MetricSpec::histogram(
        "steve_channel_v2_cursor_reset_lookback_seconds",
        Seconds,
        Buckets::Long,
        "Dynamic lookback window computed from persisted cursor baseline during channel.v2 cursor_reset recovery.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_decision_sync_total",
        Count,
        "Bidirectional channel.v2 Hub <-> IM approval and human-input decision synchronizations. Labels: direction, kind, result.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_directory_sync_total",
        Count,
        "Bounded enterprise directory.self_context sync attempts on channel.v2 sessions. Labels: result.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_gap_backfill_messages_total",
        Count,
        "Historical messages recovered during bounded channel.v2 StreamGap backfills.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_inbound_events_total",
        Count,
        "channel.v2 inbound envelopes dispatched by the Hub runtime. Labels: kind, outcome, mode (live, backfill).",
    ),
    MetricSpec::histogram(
        "steve_channel_v2_inbound_handle_seconds",
        Seconds,
        Buckets::Default,
        "Wall-clock duration spent handling one channel.v2 inbound envelope in the Hub. Labels: kind.",
    ),
    MetricSpec::histogram(
        "steve_channel_v2_inbound_lag_seconds",
        Seconds,
        Buckets::Long,
        "Per-hop live channel.v2 inbound lag clamped at zero for negative clock skew (backfill and zero timestamps excluded). Labels: hop (source, delivery).",
    ),
    MetricSpec::counter(
        "steve_channel_v2_member_sync_failures_total",
        Count,
        "Failed or incomplete channel.v2 space membership sync attempts. Labels: source (member_sync, message_created, space_joined, space_updated), reason (space_id_mismatch, get_space_timeout, get_space_unsupported, get_space_error, list_members_error, list_members_timeout, truncated, describe_unavailable, incomplete, error).",
    ),
    MetricSpec::counter(
        "steve_channel_v2_member_sync_total",
        Count,
        "channel.v2 space membership and external-boundary completeness sync attempts. Labels: result.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_outbound_chunks_total",
        Count,
        "Total deterministic chunks sent by the channel v2 outbound pipeline. Labels: mode.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_outbound_total",
        Count,
        "Channel v2 outbound message and edit operations. Labels: mode, tier, result.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_reaction_total",
        Count,
        "Channel v2 outbound reaction add and remove operations. Labels: op, result.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_session_reconnects_total",
        Count,
        "channel.v2 driver session reconnects and cursor resets. Labels: reason.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_space_metadata_fetch_total",
        Count,
        "Bounded channel.v2 get_space metadata fetch attempts and CAS writeback outcomes. Labels: source (message_created, system_notice, member_sync, space_joined, space_updated, on_demand), result (ok, unavailable, unsupported, mismatch, timeout, error, stale, cooldown, coalesced, circuit_open).",
    ),
    MetricSpec::counter(
        "steve_channel_v2_turn_router_events_total",
        Count,
        "Space-scoped WorkLiveEvents routed to active channel.v2 Bot live turns. Labels: kind, outcome.",
    ),
    MetricSpec::counter(
        "steve_channel_v2_write_gate_total",
        Count,
        "Unified fail-closed channel.v2 outbound write gate evaluations. Labels: path, result.",
    ),
    MetricSpec::counter(
        "steve_closed_unsubmitted_scan_items_total",
        Count,
        "Closed items flagged by unsubmitted inventory scans. Labels: kind (unpushed_branch, dirty_worktree, both).",
    ),
    MetricSpec::histogram(
        "steve_closed_unsubmitted_scan_seconds",
        Seconds,
        Buckets::Default,
        "Duration of closed-item unpushed/dirty workspace inventory scans.",
    ),
    MetricSpec::counter(
        "steve_connection_upstream_revoke_total",
        Count,
        "Upstream credential revocation outcomes on connection disconnect. Labels: status (skipped, revoked, unsupported, failed).",
    ),
    MetricSpec::counter(
        "steve_connections_caps_converged_total",
        Count,
        "Connection capability adjustments applied during read/write convergence. Labels: path (read, update_config, reconnect, patch, refresh), action (pruned, default_enabled, both).",
    ),
    MetricSpec::histogram(
        "steve_connections_integrations_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of building the connections integration overview with linked domain summaries.",
    ),
    MetricSpec::counter(
        "steve_connections_integrations_queries_total",
        Count,
        "Connections integration overview queries handled. Labels: result (ok, error).",
    ),
    MetricSpec::counter(
        "steve_connections_stale_live_health_skipped_total",
        Count,
        "Stale background live-connection health reports skipped because the connection left ok/error. Labels: status (reauth, other).",
    ),
    MetricSpec::counter(
        "steve_connections_transport_keys_cleared_total",
        Count,
        "Stale provider-declared transport config keys removed during connection reconnect. Labels: adapter.",
    ),
    MetricSpec::counter(
        "steve_coordinator_self_executions_total",
        Count,
        "Items taken over by the coordinator (Steve) when no executor Bot was eligible. Label: source (card, setting).",
    ),
    MetricSpec::counter(
        "steve_decision_card_authoring_total",
        Count,
        "Final authoring outcomes for structured owner decision cards (valid, rewritten, or template_fallback). Labels: producer, outcome.",
    ),
    MetricSpec::counter(
        "steve_decision_card_rewrites_total",
        Count,
        "Model rewrite attempts triggered by structured owner decision card validation failures. Labels: producer, attempt.",
    ),
    MetricSpec::counter(
        "steve_decision_card_validation_failures_total",
        Count,
        "Structured owner decision card validation failures before rewrite or template fallback. Labels: producer, reason.",
    ),
    MetricSpec::counter(
        "steve_decision_duplicate_prompts_total",
        Count,
        "Repeated permission requests suppressed by their existing attempt and request identity.",
    ),
    MetricSpec::counter(
        "steve_decision_fact_expired_total",
        Count,
        "Decisions expired or scheduled for immediate expiry because their underlying domain fact became false. Labels: subject_type, reason.",
    ),
    MetricSpec::gauge(
        "steve_decision_open",
        Count,
        "Open decisions in the Hub projection. Label: tier (decide, draft, or folded).",
    ),
    MetricSpec::counter(
        "steve_decision_propose_settled_total",
        Count,
        "Propose item decisions settled by dismissal or expiry. Labels: change (dismiss, expire), outcome (cancelled, card_only).",
    ),
    MetricSpec::histogram(
        "steve_decision_transition_seconds",
        Seconds,
        Buckets::Default,
        "Time spent applying a decision transition in the store. Label: operation.",
    ),
    MetricSpec::counter(
        "steve_delegated_approval_breaker_trips_total",
        Count,
        "Number of times the delegated approval consecutive-error circuit breaker tripped.",
    ),
    MetricSpec::counter(
        "steve_delegated_approval_evaluations_total",
        Count,
        "Layer 2 delegated approval evaluations by category and outcome. Labels: category, outcome (approved, rejected, escalated, blocked_red_line, error).",
    ),
    MetricSpec::histogram(
        "steve_delegated_approval_latency_seconds",
        Seconds,
        Buckets::Default,
        "Latency of Layer 2 delegated approval model evaluations. Labels: category.",
    ),
    MetricSpec::counter(
        "steve_delegated_approval_policy_updates_total",
        Count,
        "Owner updates to workspace delegated approval policy. Labels: enabled (true, false).",
    ),
    MetricSpec::counter(
        "steve_delegated_approval_storage_errors_total",
        Count,
        "Number of delegated approval local store write failures triggering per-workspace backoff pause.",
    ),
    MetricSpec::histogram(
        "steve_delivery_offer_duration_seconds",
        Seconds,
        Buckets::Default,
        "Latency of delivery flow-back follow-up OFFER extraction calls. Label: outcome (generated, empty, stale, already, failed).",
    ),
    MetricSpec::counter(
        "steve_delivery_offer_total",
        Count,
        "Delivery flow-back follow-up OFFER extraction outcomes. Label: outcome (generated, empty, duplicate, stale, already, failed).",
    ),
    MetricSpec::histogram(
        "steve_digest_batch_packets_per_run",
        Count,
        Buckets::Count,
        "Packets claimed per scheduled digest batch run.",
    ),
    MetricSpec::counter(
        "steve_digest_batch_packets_total",
        Count,
        "Packets claimed or finalized inside digest batch runs. Label: kind (leased, done, failed).",
    ),
    MetricSpec::counter(
        "steve_digest_batches_total",
        Count,
        "Digest batch lifecycle transitions. Label: outcome (started, completed, failed, cancelled, other).",
    ),
    MetricSpec::counter(
        "steve_digest_bind_rejected_total",
        Count,
        "Digest Bot binding rejections. Label: reason (outside_team).",
    ),
    MetricSpec::counter(
        "steve_digest_memory_subject_rejected_total",
        Count,
        "Digest memory entries rejected during explicit subject validation. Label: reason (existing_memory, empty_id, not_in_candidates, invalid_target).",
    ),
    MetricSpec::counter(
        "steve_digest_memory_subject_total",
        Count,
        "Digest memory entries accepted into ingestion by resolved subject attribution (covers both explicit about targets and inferred span attribution). Labels: subject_type (me, party, project), via (participant, space_team, connection_org, item_project, matter_project, matter_item_project, inferred).",
    ),
    MetricSpec::counter(
        "steve_digest_parent_summary_updates_total",
        Count,
        "Recomputations of daily digest parent summary progress. Label: trigger (batch_started, batch_lease, batch_closed, packet_finish, packet_failed, chunk).",
    ),
    MetricSpec::counter(
        "steve_disk_backfill_freed_bytes_total",
        Bytes,
        "Bytes of closed-item build artifacts freed by the one-time closed-artifacts backfill maintenance pass.",
    ),
    MetricSpec::counter(
        "steve_dispatch_invalid_choice_total",
        Count,
        "Bot choices proposed by Steve that failed hard validation. Labels: source (offer, job), reason.",
    ),
    MetricSpec::histogram(
        "steve_dispatch_job_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one async Steve Bot-selection Think job. Label: outcome (selected, invalid_choice, failed, cancelled).",
    ),
    MetricSpec::counter(
        "steve_dispatch_job_total",
        Count,
        "Completed async Steve Bot-selection Think jobs. Label: outcome (selected, invalid_choice, failed, cancelled).",
    ),
    MetricSpec::counter(
        "steve_dispatch_no_executor_total",
        Count,
        "Automatic dispatch requests where no eligible non-main Bot could execute. Labels: policy (ask, steve), reason.",
    ),
    MetricSpec::counter(
        "steve_due_errors_total",
        Count,
        "Due loop failures. Labels: loop, stage (next_due, run_due).",
    ),
    MetricSpec::histogram(
        "steve_due_lag_seconds",
        Seconds,
        Buckets::Default,
        "How late a due loop woke. Labels: loop.",
    ),
    MetricSpec::histogram(
        "steve_due_run_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one due loop cycle. Labels: loop.",
    ),
    MetricSpec::counter(
        "steve_due_runs_total",
        Count,
        "Due loop cycles completed. Labels: loop, result (ok, err).",
    ),
    MetricSpec::histogram(
        "steve_feishu_api_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one Feishu open-platform API call. Labels: endpoint.",
    ),
    MetricSpec::counter(
        "steve_feishu_api_requests_total",
        Count,
        "Feishu open-platform API calls. Labels: endpoint, result.",
    ),
    MetricSpec::histogram(
        "steve_feishu_inbound_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of handling one Feishu inbound event. Labels: kind.",
    ),
    MetricSpec::counter(
        "steve_feishu_inbound_events_total",
        Count,
        "Feishu inbound events handled. Labels: kind.",
    ),
    MetricSpec::counter(
        "steve_feishu_quiet_setting_invalid_total",
        Count,
        "Unrecognized workspace quiet-hours setting values that fell back to the default window.",
    ),
    MetricSpec::histogram(
        "steve_feishu_send_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one Feishu outbound message send.",
    ),
    MetricSpec::counter(
        "steve_feishu_sends_total",
        Count,
        "Feishu outbound message sends. Labels: result (ok, err).",
    ),
    MetricSpec::counter(
        "steve_feishu_ws_connections_total",
        Count,
        "Feishu long-connection lifecycle transitions. Labels: result (connected, reconnected, disconnected, failed).",
    ),
    MetricSpec::counter(
        "steve_gateway_handoffs_total",
        Count,
        "Controlled gateway handoffs that created a work item.",
    ),
    MetricSpec::counter(
        "steve_gateway_multimodal_reroute_total",
        Count,
        "Image-bearing gateway calls rerouted to a multimodal-capable harness. Labels: from, to.",
    ),
    MetricSpec::counter(
        "steve_gateway_preflight_rejections_total",
        Count,
        "Gateway calls stopped before dispatch. Labels: reason (missing_capability, tool_denied).",
    ),
    MetricSpec::counter(
        "steve_gateway_requests_total",
        Count,
        "Think prompts confirmed submitted by a Node's adapter transport.",
    ),
    MetricSpec::counter(
        "steve_gateway_timeout_total",
        Count,
        "Gateway calls that timed out. Labels: phase (queue, first_byte, execution, unknown).",
    ),
    MetricSpec::counter(
        "steve_github_app_manifest_total",
        Count,
        "GitHub App manifest flow transitions. Labels: stage (start, callback, installed), outcome (ok, error).",
    ),
    MetricSpec::counter(
        "steve_github_check_signal_total",
        Count,
        "GitHub CI check settlement decisions across PRs and default branches. Labels: scope (pr, branch), outcome (failed, passed, superseded, non_failing).",
    ),
    MetricSpec::counter(
        "steve_github_ci_auto_rerun_state_parse_errors_total",
        Count,
        "Decode failures encountered when reading persisted owner_pr_auto_reruns JSON state from gh_repos.poll_state.",
    ),
    MetricSpec::counter(
        "steve_github_ci_auto_rerun_total",
        Count,
        "Automatic infrastructure CI re-run outcomes on workspace-user pull requests. Terminal outcomes (done, reconciled, partial, failed, skipped_stale) increment once when claimed; unknown increments per transient attempt (including give-up); budget_exhausted increments when triage opens a manual card past budget.",
    ),
    MetricSpec::counter(
        "steve_github_ci_dedupe_total",
        Count,
        "GitHub CI proposal dedupe outcomes. Labels: subject, outcome.",
    ),
    MetricSpec::counter(
        "steve_github_ci_owner_notice_total",
        Count,
        "GitHub owned-PR CI-failure chat notice suppression outcomes. Labels: outcome (suppressed_owned, suppressed_assigned, suppressed_draft).",
    ),
    MetricSpec::counter(
        "steve_github_cr_host_ops_total",
        Count,
        "GitHub hosting adapter operations behind ChangeRequestHost. Labels: op, outcome.",
    ),
    MetricSpec::counter(
        "steve_github_delivery_outcome_total",
        Count,
        "Processed GitHub delivery outcomes across webhooks and polling. Labels: source (app, conn, poll), status (ok, ignored, failed).",
    ),
    MetricSpec::counter(
        "steve_github_notices_total",
        Count,
        "Typed GitHub thread notice lifecycle events. Labels: code (github.ci.consecutive_infra_alert, github.ci.rerun_done, github.pr.comment_not_delivered), action (emitted, closed, write_failed), reason (none, recovered, reset, repo_disabled, repo_unlinked, storage_error).",
    ),
    MetricSpec::counter(
        "steve_github_pr_link_total",
        Count,
        "GitHub PR item.link flow outcomes. Labels: outcome (linked, not_found, ignored_pr_merged, ignored_pr_closed, ignored_pr_missing, ignored_head_superseded, ignored_item_closed, ignored_recorded, proposed_item_closed, deduped_closed_proposal, deduped_closed_proposal_handled, failed).",
    ),
    MetricSpec::counter(
        "steve_github_pr_open_errors_total",
        Count,
        "GitHub PR open and approval-request errors. Labels: error_kind (invalid_base, unknown_base, remote_check_failed, snapshot_invalid, push_failed, api_error).",
    ),
    MetricSpec::counter(
        "steve_github_pr_open_total",
        Count,
        "GitHub pull requests opened through steve_github_open_pr / accept. Labels: base_source (explicit, project, repo_default).",
    ),
    MetricSpec::counter(
        "steve_github_repo_resolve_total",
        Count,
        "GitHub repository resolution attempts for project/item workflows. Label: outcome (direct, repo_suggested, no_item_context, item_not_found, no_project, project_not_found, project_archived, not_git_project, repo_disabled, repo_connection_revoked, repo_bound_elsewhere, no_github_connection, origin_unavailable, repo_not_linked_visible, repo_not_accessible, storage_error).",
    ),
    MetricSpec::counter(
        "steve_github_webhook_total",
        Count,
        "Incoming GitHub webhook requests at the HTTP boundary. Labels: kind (app, connection), outcome (accepted, duplicate, unauthorized, bad_request, payload_too_large, rate_limited, unavailable, error).",
    ),
    MetricSpec::counter(
        "steve_github_workflow_yaml_fetch_total",
        Count,
        "GitHub Actions workflow YAML fetches via the Contents API used for structured DAG and timeout triage. Labels: outcome (ok, not_found, invalid_path, too_large, decode_error, error).",
    ),
    MetricSpec::histogram(
        "steve_goal_plan_turn_seconds",
        Seconds,
        Buckets::Default,
        "Wall-clock duration of one silent GoalTick planning turn.",
    ),
    MetricSpec::counter(
        "steve_goal_step_stale_total",
        Count,
        "Goal steps transitioned to stuck by the deterministic stale alarm or check.",
    ),
    MetricSpec::counter(
        "steve_goal_step_state_total",
        Count,
        "Derived step states observed when goal watches recompute steps. Labels: state (not_started, running, waiting, needs_owner, stuck, waiting_until, waiting_on, done, cancelled).",
    ),
    MetricSpec::counter(
        "steve_goal_tick_coalesced_total",
        Count,
        "Goal wake-ups coalesced into an existing pending planning tick within GOAL_TICK_COALESCE_MS.",
    ),
    MetricSpec::counter(
        "steve_goal_tick_total",
        Count,
        "Silent GoalTick planning turns dispatched after coalescing. Labels: trigger (step_done, step_cancelled, step_stuck, time_due, party_replied, goal_ready, other).",
    ),
    MetricSpec::counter(
        "steve_handoff_outcomes_total",
        Count,
        "First-turn outcomes of sessions created via handoff. Labels: reason, outcome.",
    ),
    MetricSpec::histogram(
        "steve_handoff_package_bytes",
        Bytes,
        Buckets::Default,
        "Serialized size of the working-memory opening prompt sent on session handoff. Labels: reason.",
    ),
    MetricSpec::counter(
        "steve_handoffs_total",
        Count,
        "Session handoffs executed. Labels: reason (quota_exhausted, provider_error, owner_request), from_harness, to_harness, switched_bot.",
    ),
    MetricSpec::gauge(
        "steve_health_watch_active_faults",
        Count,
        "Currently active silent-failure health alerts tracked by Hub health watch. Labels: class.",
    ),
    MetricSpec::counter(
        "steve_health_watch_alerts_opened_total",
        Count,
        "Health-watch alert decision cards opened. Labels: class.",
    ),
    MetricSpec::counter(
        "steve_health_watch_alerts_recovered_total",
        Count,
        "Health-watch alert decision cards automatically superseded on recovery. Labels: class.",
    ),
    MetricSpec::counter(
        "steve_health_watch_bot_duplicates_suppressed_total",
        Count,
        "Bot steve_ask / steve_request_approval calls suppressed because Hub health watch already tracks the active fault. Labels: class.",
    ),
    MetricSpec::counter(
        "steve_health_watch_reclaims_total",
        Count,
        "Automatic reclaims of Steve-owned residual process groups and rehearsal LaunchAgents. Labels: reason, outcome (reclaimed, failed).",
    ),
    MetricSpec::histogram(
        "steve_health_watch_sweep_duration_seconds",
        Seconds,
        Buckets::Default,
        "Wall-clock duration of one unified deterministic health-watch sweep.",
    ),
    MetricSpec::counter(
        "steve_health_watch_sweeps_total",
        Count,
        "Unified deterministic health-watch sweeps completed. Labels: outcome (ok, error).",
    ),
    MetricSpec::histogram(
        "steve_http_request_duration_seconds",
        Seconds,
        Buckets::Default,
        "Time to response headers. Labels: route, method, status.",
    ),
    MetricSpec::counter(
        "steve_http_requests_total",
        Count,
        "Requests answered. Labels: route (template), method, status (class).",
    ),
    MetricSpec::counter(
        "steve_http_response_bytes_total",
        Bytes,
        "Response body bytes sent. Labels: route, method, status.",
    ),
    MetricSpec::counter(
        "steve_http_sse_connections_total",
        Count,
        "Event streams opened. Labels: route.",
    ),
    MetricSpec::histogram(
        "steve_http_store_calls_per_request",
        Count,
        Buckets::Count,
        "Store connections one request took. Labels: route.",
    ),
    MetricSpec::counter(
        "steve_hub_admin_node_actions_total",
        Count,
        "Hub-admin Node lifecycle actions via /api/admin/nodes/{id}/{action}. Labels: action (pause, resume, revoke, unknown), outcome (ok, forbidden, conflict, not_found, error).",
    ),
    MetricSpec::counter(
        "steve_hub_admin_node_list_total",
        Count,
        "Hub-admin inventory reads via GET /api/admin/nodes. Label: outcome (ok, off, forbidden, error).",
    ),
    MetricSpec::counter(
        "steve_hub_check_config_harness_verify_total",
        Count,
        "Core harness verification outcomes during `steve-hub --check-config` upgrade preflight. Labels: status (ready, adapter_missing, initialize_failed, version_too_old, auth_required, session_failed, probe_failed, missing_result).",
    ),
    MetricSpec::counter(
        "steve_hub_harness_auto_upgrade_policy_changes_total",
        Count,
        "Owner updates to per-Node or per-harness automatic upgrade policy.",
    ),
    MetricSpec::counter(
        "steve_hub_harness_installs_total",
        Count,
        "Owner-initiated harness adapter installations routed to Nodes. Label: outcome (accepted, rejected).",
    ),
    MetricSpec::counter(
        "steve_hub_harness_state_changes_total",
        Count,
        "Owner updates to per-Node harness takeover overrides. Label: state (enabled, disabled, auto).",
    ),
    MetricSpec::counter(
        "steve_hub_harness_upgrades_total",
        Count,
        "Harness upgrades finished on Nodes. Labels: trigger (manual, auto), outcome (succeeded, failed).",
    ),
    MetricSpec::counter(
        "steve_hub_node_cancel_requested_total",
        Count,
        "Turn cancellations recorded by the Hub NodeRuntime and item close. Label: mode (after_prompt, immediate).",
    ),
    MetricSpec::counter(
        "steve_hub_node_cancel_upgrade_dispatched_total",
        Count,
        "Follow-up immediate cancel commands queued after an in-flight after_prompt cancel settled.",
    ),
    MetricSpec::counter(
        "steve_hub_node_dispatch_bindings_total",
        Count,
        "Per-Node Bot dispatch binding toggles. Label: outcome (bound, unbound).",
    ),
    MetricSpec::counter(
        "steve_hub_node_maintenance_log_reads_total",
        Count,
        "Owner reads of the merged Node maintenance log. Label: outcome (ok, forbidden, error).",
    ),
    MetricSpec::histogram(
        "steve_hub_node_ops_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of direct Node-channel coordinator and HTTP operations. Label: op.",
    ),
    MetricSpec::counter(
        "steve_hub_node_ops_total",
        Count,
        "Direct Node-channel coordinator and HTTP operations by op and outcome. Labels: op, outcome.",
    ),
    MetricSpec::counter(
        "steve_hub_node_policy_requests_total",
        Count,
        "Hub HTTP policy-request RPCs forwarded to paired remote Nodes. Labels: action (create, cancel), outcome (ok, error, timeout).",
    ),
    MetricSpec::counter(
        "steve_hub_node_policy_sync_total",
        Count,
        "Hub policy cache and host-info refreshes triggered after a Node policy change. Label: learned (true, false).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_abandon_reconcile_total",
        Count,
        "Bounded sweep reconciliations sending abandon to Nodes whose latest settled Hub upgrade may still be staged. Label: outcome (already_clear, abandoned, store_error, status_error, status_timeout, abandon_error, abandon_timeout).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_abandon_rpc_total",
        Count,
        "Best-effort abandon switch RPCs sent to Nodes across upgrade termination paths. Labels: site (cancel, drain_timeout, switch_refused, settle, phase_write), outcome (ok, error, timeout).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_auto_retries_total",
        Count,
        "Automatic Node upgrade retries evaluated after staging transfer failures. Label: outcome (started, start_failed, exhausted).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_bundle_cleanup_errors_total",
        Count,
        "Filesystem errors encountered while removing unreferenced Node upgrade bundles.",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_bundle_cleanup_reclaimed_bytes_total",
        Bytes,
        "Bytes reclaimed by removing unreferenced Node upgrade bundles.",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_bundle_cleanup_removed_total",
        Count,
        "Unreferenced Node upgrade bundles removed by cleanup trigger. Label: trigger (startup, upgrade_finished, upgrade_cancelled, sweep).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_bundle_cleanup_runs_total",
        Count,
        "Executions of unreferenced Node upgrade bundle cleanup. Label: trigger (startup, upgrade_finished, upgrade_cancelled, sweep).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_cancel_total",
        Count,
        "Owner requests handled by POST /api/nodes/{id}/upgrade/cancel. Label: outcome (ok, forbidden, not_upgrading, switching, not_cancellable, off, error).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_http_phase_check_errors_total",
        Count,
        "Failed periodic database phase rechecks during active Node upgrade HTTP archive streams (kept open until the next check).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_http_rate_limited_total",
        Count,
        "Node upgrade HTTP requests rejected by pre-verification inactive-operation filtering (409) or post-verification per-Node rate limiting (429). Labels: endpoint (archive, progress), stage (inactive_operation, verified_node).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_http_requests_total",
        Count,
        "Requests handled by GET /node/upgrades/{operation}. Labels: status (200, 206, 403, 409, 416, 429), reason.",
    ),
    MetricSpec::histogram(
        "steve_hub_node_upgrade_http_stream_duration_seconds",
        Seconds,
        Buckets::Long,
        "Wall-clock duration of Node upgrade HTTP archive response streams. Label: outcome (ok, cancelled, io_error, truncated).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_progress_reports_total",
        Count,
        "Requests handled by POST /node/upgrades/{operation}/progress. Labels: status (204, 400, 403, 409, 429), reason.",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_stage_failures_total",
        Count,
        "Node upgrade staging failures triggered by the inactivity stall watchdog. Labels: reason (stall, unpack_timeout), path (http, link, none).",
    ),
    MetricSpec::histogram(
        "steve_hub_node_upgrade_throttle_wait_seconds",
        Seconds,
        Buckets::Default,
        "Per-chunk pacing delay applied when a Node has a Hub upgrade download rate limit configured. Label: path (http, link).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_throttled_bytes_total",
        Bytes,
        "Archive bytes paced under a per-Node Hub upgrade download rate limit. Label: path (http, link).",
    ),
    MetricSpec::counter(
        "steve_hub_node_upgrade_transfer_bytes_total",
        Bytes,
        "Node upgrade archive bytes served by the Hub during staging. Label: path (http, link, unknown).",
    ),
    MetricSpec::counter(
        "steve_item_automatic_delivery_total",
        Count,
        "Automatic delivery checks. Label: result (verified or unverified).",
    ),
    MetricSpec::counter(
        "steve_item_create_total",
        Count,
        "Created work items by typed origin. Label: origin.",
    ),
    MetricSpec::counter(
        "steve_item_intake_total",
        Count,
        "Inferred item intake gate outcomes. Labels: path, outcome.",
    ),
    MetricSpec::histogram(
        "steve_item_owner_finish_seconds",
        Seconds,
        Buckets::Default,
        "Time to commit an owner's explicit item finish.",
    ),
    MetricSpec::histogram(
        "steve_item_proposal_age_seconds",
        Seconds,
        Buckets::Default,
        "Age of item_proposal cards when settled.",
    ),
    MetricSpec::counter(
        "steve_item_proposal_settled_total",
        Count,
        "Settled item_proposal cards by intake path and choice. Labels: path, choice.",
    ),
    MetricSpec::gauge(
        "steve_item_proposals_open",
        Count,
        "Currently open item_proposal decisions in the workspace.",
    ),
    MetricSpec::counter(
        "steve_item_relation_total",
        Count,
        "Typed item relationship mutations. Labels: action (add, remove, retype), kind (blocks, relates, from), source (structured, model, manual).",
    ),
    MetricSpec::counter(
        "steve_item_session_subtasks_queries_total",
        Count,
        "Item-page session-layer subtask batch lookups by outcome (ok, empty).",
    ),
    MetricSpec::histogram(
        "steve_item_session_subtasks_read_seconds",
        Seconds,
        Buckets::Default,
        "Latency of batch reading persisted session-layer subtasks for an item view. Labels: outcome (ok, empty).",
    ),
    MetricSpec::counter(
        "steve_item_stale_delivery_total",
        Count,
        "Delivery verification rejected because its item cycle or scope changed.",
    ),
    MetricSpec::histogram(
        "steve_item_workbench_read_seconds",
        Seconds,
        Buckets::Default,
        "Latency of item workbench read endpoints (workflow snapshot, bounded git summary, and single-file diff). Labels: kind (workflow, git, git_diff), outcome (ok, empty, degraded, error), status.",
    ),
    MetricSpec::histogram(
        "steve_job_duration_seconds",
        Seconds,
        Buckets::Default,
        "One background job run. Labels: job.",
    ),
    MetricSpec::counter(
        "steve_job_panics_total",
        Count,
        "Background job panics (restarted with bounded backoff). Labels: job.",
    ),
    MetricSpec::counter(
        "steve_job_restarts_total",
        Count,
        "Background job restarts after a panic. Labels: job.",
    ),
    MetricSpec::counter(
        "steve_job_runs_total",
        Count,
        "Background job runs. Labels: job.",
    ),
    MetricSpec::gauge(
        "steve_job_up",
        Count,
        "Whether a background job is running (1) or stopped after consecutive panics (0). Labels: job.",
    ),
    MetricSpec::counter(
        "steve_knowledge_extract_dropped_total",
        Count,
        "Extraction outputs dropped by deterministic validation. Labels: reason (duplicate, shape, invalid_scope, no_evidence, noop, agent_summary_not_owner, blocked_external, restates_goal, missing_about, unresolved_about, cap_reached).",
    ),
    MetricSpec::counter(
        "steve_knowledge_extract_produced_total",
        Count,
        "Knowledge items produced by extraction. Labels: kind (fact, decision, preference, rule, event, agents_proposal, skill_proposal).",
    ),
    MetricSpec::counter(
        "steve_knowledge_proposals_total",
        Count,
        "Project AGENTS.md proposals lifecycle events. Labels: action (created, accepted, dismissed).",
    ),
    MetricSpec::counter(
        "steve_knowledge_steward_runs_total",
        Count,
        "Knowledge steward schedule trigger evaluations. Labels: outcome (triggered, skipped), reason (threshold, manual, nothing_to_tidy, below_threshold).",
    ),
    MetricSpec::gauge(
        "steve_local_node_draining",
        Count,
        "Whether the colocated local service Node drain hold is active (1 = draining new turns, 0 = accepting turns).",
    ),
    MetricSpec::counter(
        "steve_local_node_switch_total",
        Count,
        "Colocated local service Node replacement signals sent to match the Hub. Label: trigger (drained, forced).",
    ),
    MetricSpec::gauge(
        "steve_local_node_updating",
        Count,
        "Whether the colocated local service Node is currently draining or switching to match the Hub (1 = updating, 0 = idle).",
    ),
    MetricSpec::counter(
        "steve_lock_acquisitions_total",
        Count,
        "Lock acquisitions. Labels: lock, caller.",
    ),
    MetricSpec::histogram(
        "steve_lock_hold_seconds",
        Seconds,
        Buckets::Default,
        "Holding a lock. Labels: lock, caller.",
    ),
    MetricSpec::histogram(
        "steve_lock_wait_seconds",
        Seconds,
        Buckets::Default,
        "Waiting for a lock. Labels: lock (store = the write connection, core), caller (source line).",
    ),
    MetricSpec::counter(
        "steve_mail_messages_synced_total",
        Count,
        "Messages fetched by mailbox syncs. Labels: adapter.",
    ),
    MetricSpec::histogram(
        "steve_mail_send_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one mail send attempt. Labels: adapter.",
    ),
    MetricSpec::counter(
        "steve_mail_sends_total",
        Count,
        "Approved mail sends attempted. Labels: adapter, result (sent, blocked, failed, unknown, error).",
    ),
    MetricSpec::histogram(
        "steve_mail_sync_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one mailbox sync. Labels: adapter.",
    ),
    MetricSpec::counter(
        "steve_mail_sync_total",
        Count,
        "Mailbox sync runs finished. Labels: adapter, result (ok, auth, transient, error).",
    ),
    MetricSpec::counter(
        "steve_member_settings_updates_total",
        Count,
        "Per-member workspace setting updates. Labels: setting (away_hours, notify_seen), source (api, draft, undo).",
    ),
    MetricSpec::counter(
        "steve_memory_non_primary_member_parties_total",
        Count,
        "Verified non-primary member or secondary co-owner parties retained in per-party memory files.",
    ),
    MetricSpec::gauge(
        "steve_memory_observations_pending",
        Count,
        "Pending memory observations awaiting corroboration across workspaces.",
    ),
    MetricSpec::counter(
        "steve_memory_party_move_rollbacks_total",
        Count,
        "Filesystem rollbacks triggered when a transactional party-memory move failed to commit.",
    ),
    MetricSpec::counter(
        "steve_memory_party_moves_total",
        Count,
        "Party memory entries handled across contact merges or self-reattribution. Labels: mode (read_only, propose, direct_write), result (skipped, proposed, moved).",
    ),
    MetricSpec::counter(
        "steve_memory_party_splits_total",
        Count,
        "Contact split operations that restored previously moved party memory records.",
    ),
    MetricSpec::counter(
        "steve_memory_party_sweep_entries_total",
        Count,
        "Party memory entries reconciled during background workspace party-memory sweeps.",
    ),
    MetricSpec::counter(
        "steve_memory_party_sweep_runs_total",
        Count,
        "Workspace party-memory consistency reconciliation sweeps started.",
    ),
    MetricSpec::counter(
        "steve_memory_reconcile_total",
        Count,
        "File-as-truth memory anchor reconciliations executed. Labels: result.",
    ),
    MetricSpec::counter(
        "steve_memory_refresh_skipped_total",
        Count,
        "Memory overview synthesis evaluations skipped without calling a model. Labels: kind, reason (no_change, below_threshold).",
    ),
    MetricSpec::counter(
        "steve_memory_repeat_corrections_total",
        Count,
        "Repeated owner corrections to the same memory rule or anchor.",
    ),
    MetricSpec::counter(
        "steve_memory_reverted_total",
        Count,
        "Silent memory writes deleted or reverted by the owner, plus revert-rate health alerts. Labels: reason.",
    ),
    MetricSpec::counter(
        "steve_memory_synthesis_tokens_total",
        Count,
        "Model tokens consumed by event-driven memory overview synthesis. Labels: kind, direction (input, output).",
    ),
    MetricSpec::counter(
        "steve_memory_unverified_me_parties_total",
        Count,
        "Active parties with user_id set but no structural me proof flagged during workspace reconciliation.",
    ),
    MetricSpec::counter(
        "steve_memory_uses_total",
        Count,
        "Memory hits injected into or cited by a consumer. Labels: consumer (session, chat, draft, reply, search, flow, other), stage (injected, cited).",
    ),
    MetricSpec::counter(
        "steve_memory_writes_total",
        Count,
        "Unified memory ingestion and file write outcomes. Labels: mode (ingest, buffer, read_only, propose, direct_write, non_memory), result.",
    ),
    MetricSpec::counter(
        "steve_metrics_collection_errors_total",
        Count,
        "Figures that could not be collected. Labels: source.",
    ),
    MetricSpec::histogram(
        "steve_model_call_seconds",
        Seconds,
        Buckets::Long,
        "One turn or call. Labels: source, harness.",
    ),
    MetricSpec::counter(
        "steve_model_calls_avoided_total",
        Count,
        "Model calls avoided by deterministic gating, batching, deduplication, or caching. Labels: purpose, reason (no_change, queue_driven, batched, cached, deduplicated, deterministic).",
    ),
    MetricSpec::counter(
        "steve_model_calls_total",
        Count,
        "Agent turns and gateway calls finished. Labels: source (agent, gateway), harness, model, result (ok or reason code).",
    ),
    MetricSpec::counter(
        "steve_model_cost_micro_usd_total",
        Count,
        "Reported cost in millionths of a dollar. Labels: source, harness, model.",
    ),
    MetricSpec::counter(
        "steve_model_tokens_total",
        Count,
        "Tokens. Labels: source, harness, model, kind (input, output, cache_read, cache_write).",
    ),
    MetricSpec::counter(
        "steve_no_executor_decisions_opened_total",
        Count,
        "Workspace-scoped no-executor AskOwner decision cards opened.",
    ),
    MetricSpec::counter(
        "steve_no_executor_decisions_settled_total",
        Count,
        "Workspace-scoped no-executor decision cards settled. Label: choice (assign_bot, join_bot, confirm_proposal, retry_dispatch, later, dismiss, supersede).",
    ),
    MetricSpec::gauge(
        "steve_node_adapter_cpu_seconds",
        Seconds,
        "CPU time of their live processes. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_adapter_disk_written_bytes",
        Bytes,
        "Bytes written to disk across all live harness adapter process groups on the Node. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_adapter_resident_bytes",
        Bytes,
        "Resident memory of their live processes. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_adapters",
        Count,
        "Harness process groups running. Labels: node.",
    ),
    MetricSpec::counter(
        "steve_node_command_retries_total",
        Count,
        "Commands to send again later. Labels: node, method.",
    ),
    MetricSpec::histogram(
        "steve_node_command_seconds",
        Seconds,
        Buckets::Default,
        "From sending a command to its receipt. Labels: node, method.",
    ),
    MetricSpec::counter(
        "steve_node_commands_total",
        Count,
        "Commands sent. Labels: node, method, result (ok or error code).",
    ),
    MetricSpec::gauge(
        "steve_node_confined",
        Count,
        "Whether the local Node has an active OS sandbox confinement backend (1 = confined, 0 = unconfined).",
    ),
    MetricSpec::unitless_gauge(
        "steve_node_cpu_load_ratio",
        "One-minute machine load per logical CPU. Label: node.",
    ),
    MetricSpec::counter(
        "steve_node_disk_cache_requests_total",
        Count,
        "Incremental Node disk size cache lookups. Label: result (hit, miss).",
    ),
    MetricSpec::histogram(
        "steve_node_disk_inspect_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of a Node workspace disk inspection pass. Label: mode (full, branch, presence).",
    ),
    MetricSpec::counter(
        "steve_node_disk_reclaim_bytes_total",
        Bytes,
        "Bytes of rebuildable build artifacts and trash reclaimed by the Node.",
    ),
    MetricSpec::gauge(
        "steve_node_disk_written_bytes",
        Bytes,
        "Total bytes written to disk by the Node process and its live harness adapters. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_event_backlog",
        Count,
        "Events the Hub has not acknowledged. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_event_backlog_bytes",
        Bytes,
        "Their bytes. Labels: node.",
    ),
    MetricSpec::counter(
        "steve_node_file_access_probes_total",
        Count,
        "macOS TCC file-access probes performed by a Node. Label: outcome (granted, missing, unknown, not_applicable, timeout, busy).",
    ),
    MetricSpec::counter(
        "steve_node_git_wire_truncations_total",
        Count,
        "Git facts responses trimmed by a Node to fit within MAX_FRAME before wire serialization.",
    ),
    MetricSpec::histogram(
        "steve_node_host_git_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one host-side Git operation. Label: op.",
    ),
    MetricSpec::counter(
        "steve_node_host_git_total",
        Count,
        "Host-side Git operations (local audited probes/writes and remote fetch, ls-remote, and clone). Labels: op, outcome (ok, nonzero, rejected, refused, error), confine (confined, unavailable, none).",
    ),
    MetricSpec::counter(
        "steve_node_ingest_commits_total",
        Count,
        "Event batches committed. Labels: node.",
    ),
    MetricSpec::histogram(
        "steve_node_ingest_events",
        Count,
        Buckets::Count,
        "Events per committed batch. Labels: node.",
    ),
    MetricSpec::histogram(
        "steve_node_ingest_seconds",
        Seconds,
        Buckets::Default,
        "Applying and committing one batch. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_journal_bytes",
        Bytes,
        "Live journal bytes. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_journal_commits",
        Count,
        "Journal commits since the Node started (one fsync each). Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_journal_file_bytes",
        Bytes,
        "Journal file size. Labels: node.",
    ),
    MetricSpec::counter(
        "steve_node_ledger_read_errors_total",
        Count,
        "Node ledger JSON decode errors surfaced when reading persisted receipts or refusals. Label: kind (receipt, refusal).",
    ),
    MetricSpec::counter(
        "steve_node_link_connects_total",
        Count,
        "Links established. Labels: node.",
    ),
    MetricSpec::counter(
        "steve_node_link_disconnects_total",
        Count,
        "Links lost or replaced. Labels: node.",
    ),
    MetricSpec::counter(
        "steve_node_link_failure_reports_total",
        Count,
        "Node handshake failure reports processed by outcome. Labels: node, outcome (recorded, live_link, stale_attempt).",
    ),
    MetricSpec::gauge(
        "steve_node_link_mode",
        Count,
        "Current link mode of a Node (1 for active mode, 0 otherwise). Labels: node, mode (normal, upgrade_only).",
    ),
    MetricSpec::gauge(
        "steve_node_link_protocol_delta",
        Count,
        "Protocol version difference between Hub and linked Node (hub_proto - node_proto; 0 when matching or offline). Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_link_up",
        Count,
        "Whether a remote Node's link is up (1) or not (0). Labels: node.",
    ),
    MetricSpec::histogram(
        "steve_node_link_uptime_seconds",
        Seconds,
        Buckets::Long,
        "How long a link lasted. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_memory_available_bytes",
        Bytes,
        "Memory available without swapping. Label: node.",
    ),
    MetricSpec::gauge(
        "steve_node_memory_total_bytes",
        Bytes,
        "Total memory on the Node. Label: node.",
    ),
    MetricSpec::unitless_gauge(
        "steve_node_memory_used_ratio",
        "Fraction of memory in use on the Node. Label: node.",
    ),
    MetricSpec::histogram(
        "steve_node_mode_state_seconds",
        Seconds,
        Buckets::Default,
        "Reading a session's permission mode state. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_network_received_bytes",
        Bytes,
        "Bytes received by the host's non-loopback interfaces. Labels: node.",
    ),
    MetricSpec::unitless_gauge(
        "steve_node_network_received_bytes_per_second",
        "Receive rate across non-loopback interfaces. Label: node.",
    ),
    MetricSpec::gauge(
        "steve_node_network_sent_bytes",
        Bytes,
        "Bytes sent by the host's non-loopback interfaces. Labels: node.",
    ),
    MetricSpec::unitless_gauge(
        "steve_node_network_sent_bytes_per_second",
        "Send rate across non-loopback interfaces. Label: node.",
    ),
    MetricSpec::counter(
        "steve_node_policy_approvals_total",
        Count,
        "Host-local policy proposal decisions executed on a Node. Label: outcome (approved, rejected).",
    ),
    MetricSpec::counter(
        "steve_node_policy_reloads_total",
        Count,
        "Live policy.json hot-reload evaluations performed by a configurable Node. Label: outcome (applied, parse_error).",
    ),
    MetricSpec::counter(
        "steve_node_policy_requests_total",
        Count,
        "Hub-submitted policy change proposals processed by a Node. Label: outcome (queued, cancelled).",
    ),
    MetricSpec::histogram(
        "steve_node_probe_seconds",
        Seconds,
        Buckets::Default,
        "Duration of a Hub-to-Node discovery probe. Labels: node, kind (build, harness, removal, runtime), outcome (ok, timeout, error, stale_generation).",
    ),
    MetricSpec::counter(
        "steve_node_probes_total",
        Count,
        "Hub-to-Node discovery probes completed by kind and outcome. Labels: node, kind (build, harness, removal, runtime), outcome (ok, timeout, error, stale_generation).",
    ),
    MetricSpec::gauge(
        "steve_node_process_cpu_seconds",
        Seconds,
        "The Node process's CPU time since it started. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_process_disk_read_bytes",
        Bytes,
        "Bytes the Node process read from disk since it started. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_process_disk_written_bytes",
        Bytes,
        "Bytes the Node process wrote to disk since it started. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_process_open_fds",
        Count,
        "The Node process's open descriptors. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_process_resident_bytes",
        Bytes,
        "The Node process's resident memory. Labels: node.",
    ),
    MetricSpec::gauge(
        "steve_node_process_threads",
        Count,
        "The Node process's threads. Labels: node.",
    ),
    MetricSpec::histogram(
        "steve_node_project_op_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one Node-side project directory or setup operation. Label: op.",
    ),
    MetricSpec::counter(
        "steve_node_project_op_total",
        Count,
        "Node-side project directory and setup operations (browse, describe, register/unregister root, setup). Labels: op, outcome (ok, forbidden, error).",
    ),
    MetricSpec::histogram(
        "steve_node_repo_access_check_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one Node-side repository/directory access verification check. Label: mode.",
    ),
    MetricSpec::counter(
        "steve_node_repo_access_check_total",
        Count,
        "Node-side repository/directory access verification checks. Labels: mode (directory, remote_git), outcome (verified, denied, error), reason.",
    ),
    MetricSpec::counter(
        "steve_node_research_probe_errors_total",
        Count,
        "Node capability probe failures surfaced when starting a research run.",
    ),
    MetricSpec::counter(
        "steve_node_research_root_errors_total",
        Count,
        "Local Node root configuration read failures surfaced when starting a research run.",
    ),
    MetricSpec::gauge(
        "steve_node_rtt_seconds",
        Seconds,
        "Round trip to a remote Node. Label: node.",
    ),
    MetricSpec::gauge(
        "steve_node_sample_timestamp_seconds",
        Seconds,
        "Hub receipt time of the latest observation. Label: node.",
    ),
    MetricSpec::counter(
        "steve_node_selection_total",
        Count,
        "Eligible execution Node chosen during placement or binding. Labels: stage (placement, bind), mode (balanced, tagged, pinned), eligible_nodes (single, multi).",
    ),
    MetricSpec::counter(
        "steve_node_session_cancel_sent_total",
        Count,
        "ACP session/cancel notifications emitted by a Node session actor. Label: phase (after_prompt, prompting).",
    ),
    MetricSpec::counter(
        "steve_node_snapshot_limit_halvings_total",
        Count,
        "Times the Hub halved a snapshot page limit after a non-retryable Code::Exhausted response. Labels: node.",
    ),
    MetricSpec::histogram(
        "steve_node_snapshot_page_bytes",
        Bytes,
        Buckets::Bytes,
        "Serialized JSON size in bytes of each snapshot page received by the Hub. Labels: node.",
    ),
    MetricSpec::counter(
        "steve_node_snapshot_pages_total",
        Count,
        "Snapshot pages received by the Hub during reconciliation or catch-up. Labels: node.",
    ),
    MetricSpec::histogram(
        "steve_node_snapshot_served_page_bytes",
        Bytes,
        Buckets::Bytes,
        "Serialized JSON size in bytes of each snapshot page served by a Node.",
    ),
    MetricSpec::counter(
        "steve_node_snapshot_served_pages_total",
        Count,
        "Snapshot pages served by a Node.",
    ),
    MetricSpec::counter(
        "steve_offer_action_total",
        Count,
        "OFFER card user actions handled. Labels: action (take, dismiss, already), bot_override (explicit, auto).",
    ),
    MetricSpec::counter(
        "steve_offer_bot_override_total",
        Count,
        "Owner Bot overrides on OFFER cards. Label: from (valid, invalid, none).",
    ),
    MetricSpec::counter(
        "steve_offer_dep_invalid_total",
        Count,
        "Invalid or broken intra-batch OFFER dependency references or cycles sanitized during offer parsing. Label: reason.",
    ),
    MetricSpec::counter(
        "steve_offer_exclusive_pick_total",
        Count,
        "Mutually exclusive OFFER options started by the user. Label: source (card, chat).",
    ),
    MetricSpec::counter(
        "steve_orchestration_rework_total",
        Count,
        "Accepted changes to a work graph due to rework evidence. Labels: cause.",
    ),
    MetricSpec::counter(
        "steve_orchestration_stall_evaluations_total",
        Count,
        "Turn stall progress evaluation outcomes by outcome (advanced, deduplicated, deferred, stalled) and reason.",
    ),
    MetricSpec::histogram(
        "steve_orchestration_stall_seconds",
        Seconds,
        Buckets::Default,
        "Time from the first observed stall evidence to the hold. Labels: reason.",
    ),
    MetricSpec::histogram(
        "steve_orchestration_stall_stop_seconds",
        Seconds,
        Buckets::Default,
        "Time from a stall hold to the observed end of the attempt. Labels: reason.",
    ),
    MetricSpec::counter(
        "steve_orchestration_stall_tokens_total",
        Count,
        "Positive accounting increments reported after a stall hold. Labels: reason, kind.",
    ),
    MetricSpec::counter(
        "steve_orchestration_stalls_total",
        Count,
        "Logical turns held by a repeated failure or lack of progress. Labels: reason.",
    ),
    MetricSpec::counter(
        "steve_periodic_task_evaluations_total",
        Count,
        "Periodic task gate evaluations. Labels: task, outcome (triggered, skipped), reason (changed, no_change, queue_driven, disabled, not_due, overlap).",
    ),
    MetricSpec::counter(
        "steve_periodic_task_tokens_total",
        Count,
        "Model tokens spent by periodic tasks. Labels: task, kind (input, output, cache_read, cache_write).",
    ),
    MetricSpec::counter(
        "steve_permission_full_access_confirmations_total",
        Count,
        "Owner risk confirmations completed when switching workspace permissions to full_access.",
    ),
    MetricSpec::counter(
        "steve_permission_oneshot_allowed_total",
        Count,
        "One-shot ACP permission requests allowed for explicitly allowlisted read-only Steve MCP tools. Labels: harness, tool.",
    ),
    MetricSpec::counter(
        "steve_permission_refused_total",
        Count,
        "One-shot ACP permission requests refused without interactive approval and auto-approved session/update tool-call aborts under tools_off. Labels: surface, harness, category.",
    ),
    MetricSpec::gauge(
        "steve_permission_sessions",
        Count,
        "Active sessions by applied permission level, sampled every minute. Label: mode (ask, auto, full_access).",
    ),
    MetricSpec::counter(
        "steve_permission_turns_total",
        Count,
        "Logical session turns started by applied permission level. Label: mode (ask, auto, full_access).",
    ),
    MetricSpec::counter(
        "steve_plugin_audit_total",
        Count,
        "Plugin lifecycle audit entries recorded. Labels: action, result (ok, error).",
    ),
    MetricSpec::histogram(
        "steve_plugin_call_seconds",
        Seconds,
        Buckets::Default,
        "One request to its answer. Labels: plugin, method.",
    ),
    MetricSpec::counter(
        "steve_plugin_calls_total",
        Count,
        "Requests to a channel service. Labels: plugin, method, result (ok or reason).",
    ),
    MetricSpec::histogram(
        "steve_plugin_companion_health_seconds",
        Seconds,
        Buckets::Default,
        "Time until a bundled companion daemon passed its readiness probe. Labels: plugin, companion.",
    ),
    MetricSpec::counter(
        "steve_plugin_companion_lifecycle_total",
        Count,
        "Bundled companion daemon lifecycle transitions. Labels: plugin, companion, op (start, configure, upgrade, rollback, stop), result (ok, error, auto_rollback).",
    ),
    MetricSpec::counter(
        "steve_plugin_companion_restarts_total",
        Count,
        "Bundled companion daemon processes that exited and are started again. Labels: plugin, companion.",
    ),
    MetricSpec::gauge(
        "steve_plugin_inbound_backlog",
        Count,
        "Notifications received and not taken yet. Labels: plugin.",
    ),
    MetricSpec::counter(
        "steve_plugin_inbound_events_total",
        Count,
        "Inbound events reported by a plugin via metrics.report. Labels: plugin.",
    ),
    MetricSpec::counter(
        "steve_plugin_leftover_removals_total",
        Count,
        "Unsupported non-v2 plugin leftover removal executions after input and state validation. Labels: kind (install, instance), result (ok, error).",
    ),
    MetricSpec::gauge(
        "steve_plugin_leftovers",
        Count,
        "Unsupported non-v2 plugin installs and instances currently detected on disk.",
    ),
    MetricSpec::counter(
        "steve_plugin_lifecycle_total",
        Count,
        "Plugin package lifecycle operations. Labels: plugin, op (install, upgrade, rollback, restore, uninstall), result (ok, error, auto_rollback).",
    ),
    MetricSpec::counter(
        "steve_plugin_outbound_events_total",
        Count,
        "Outbound events reported by a plugin via metrics.report. Labels: plugin.",
    ),
    MetricSpec::gauge(
        "steve_plugin_process_cpu_seconds",
        Seconds,
        "CPU time of running plugin child processes. Labels: plugin.",
    ),
    MetricSpec::gauge(
        "steve_plugin_process_disk_read_bytes",
        Bytes,
        "Disk bytes read by running plugin child processes. Labels: plugin.",
    ),
    MetricSpec::gauge(
        "steve_plugin_process_disk_written_bytes",
        Bytes,
        "Disk bytes written by running plugin child processes. Labels: plugin.",
    ),
    MetricSpec::gauge(
        "steve_plugin_process_open_fds",
        Count,
        "Open file descriptors of running plugin child processes. Labels: plugin.",
    ),
    MetricSpec::gauge(
        "steve_plugin_process_resident_bytes",
        Bytes,
        "Resident memory of running plugin child processes. Labels: plugin.",
    ),
    MetricSpec::gauge(
        "steve_plugin_process_threads",
        Count,
        "Threads of running plugin child processes. Labels: plugin.",
    ),
    MetricSpec::gauge(
        "steve_plugin_processes",
        Count,
        "Running child processes of a plugin. Labels: plugin.",
    ),
    MetricSpec::gauge(
        "steve_plugin_queue_depth",
        Count,
        "Plugin internal queue depth reported via metrics.report. Labels: plugin.",
    ),
    MetricSpec::counter(
        "steve_plugin_restarts_total",
        Count,
        "Plugin processes that exited and are started again. Labels: plugin.",
    ),
    MetricSpec::counter(
        "steve_plugin_secret_inject_total",
        Count,
        "In-memory Vault secret preparations for plugin process starts. Labels: plugin, outcome (ok, error).",
    ),
    MetricSpec::counter(
        "steve_plugin_store_cache_discarded_total",
        Count,
        "Disposable cached plugin library indexes discarded while reading stores.json. Labels: reason (stale_index_cache).",
    ),
    MetricSpec::counter(
        "steve_plugin_store_list_invalid_total",
        Count,
        "Strict plugin library list parse failures when reading stores.json.",
    ),
    MetricSpec::histogram(
        "steve_plugin_store_sync_seconds",
        Seconds,
        Buckets::Default,
        "Duration of a plugin library index sync. Labels: store.",
    ),
    MetricSpec::counter(
        "steve_plugin_store_sync_total",
        Count,
        "Plugin library index sync attempts. Labels: store, result (ok, not_modified, error).",
    ),
    MetricSpec::gauge(
        "steve_plugin_upstream_connected",
        Count,
        "Whether a plugin's upstream link is connected (1) or not (0). Labels: plugin.",
    ),
    MetricSpec::counter(
        "steve_plugin_upstream_errors_total",
        Count,
        "Upstream request errors reported by a plugin via metrics.report. Labels: plugin.",
    ),
    MetricSpec::histogram(
        "steve_plugin_upstream_latency_seconds",
        Seconds,
        Buckets::Default,
        "Upstream request latency reported by a plugin via metrics.report. Labels: plugin.",
    ),
    MetricSpec::counter(
        "steve_plugin_upstream_reconnects_total",
        Count,
        "Plugin upstream reconnects reported via metrics.report. Labels: plugin.",
    ),
    MetricSpec::counter(
        "steve_plugin_upstream_requests_total",
        Count,
        "Upstream requests reported by a plugin via metrics.report. Labels: plugin.",
    ),
    MetricSpec::counter(
        "steve_preauthorized_actions_total",
        Count,
        "Routine Bot actions evaluated against workspace pre-authorizations. Labels: class (public_repo_push, plugin_repo_merge, plugin_install), outcome (executed, failed, approval_card, partial_push_pr_failed).",
    ),
    MetricSpec::counter(
        "steve_preauthorized_policy_updates_total",
        Count,
        "Owner updates to workspace routine Bot pre-authorization switches.",
    ),
    MetricSpec::gauge(
        "steve_process_cpu_seconds",
        Seconds,
        "CPU time since the Hub started.",
    ),
    MetricSpec::gauge(
        "steve_process_disk_read_bytes",
        Bytes,
        "Bytes read from disk since the Hub started.",
    ),
    MetricSpec::gauge(
        "steve_process_disk_written_bytes",
        Bytes,
        "Bytes written to disk since the Hub started.",
    ),
    MetricSpec::histogram(
        "steve_process_duration_seconds",
        Seconds,
        Buckets::Long,
        "Wall-clock duration of one bounded subprocess invocation. Labels: operation.",
    ),
    MetricSpec::counter(
        "steve_process_group_kills_total",
        Count,
        "Subprocess process-group SIGKILLs issued before reaping. Labels: operation, reason (timeout, pipe_drain, post_exit, output_limit, cancelled, error).",
    ),
    MetricSpec::gauge("steve_process_open_fds", Count, "Open descriptors."),
    MetricSpec::counter(
        "steve_process_program_resolve_failures_total",
        Count,
        "Subprocess executable path resolutions that failed before spawn. Labels: reason (empty_program, empty_path, not_found, permission_denied, not_absolute, cwd_error).",
    ),
    MetricSpec::gauge("steve_process_resident_bytes", Bytes, "Resident memory."),
    MetricSpec::counter(
        "steve_process_runs_total",
        Count,
        "Bounded subprocess invocations. Labels: operation, result (ok, nonzero, timeout, pipe_drain_timeout, output_limit, cancelled, error).",
    ),
    MetricSpec::gauge("steve_process_threads", Count, "Threads."),
    MetricSpec::histogram(
        "steve_profile_facts_compute_seconds",
        Seconds,
        Buckets::Default,
        "Duration of deterministic per-member private profile fact computation.",
    ),
    MetricSpec::counter(
        "steve_profile_field_updates_total",
        Count,
        "Private profile field updates across sync, compute, synthesis, and owner edits. Labels: class (deterministic, computed, synthesized, derived, owner_written), writer (directory_sync, compute_job, synthesis, owner).",
    ),
    MetricSpec::histogram(
        "steve_profile_header_chars",
        Count,
        Buckets::Count,
        "Character length of the deterministic owner profile header injected into Bot prompts.",
    ),
    MetricSpec::counter(
        "steve_profile_owner_overrides_total",
        Count,
        "Owner-explicit overrides written over deterministic or computed private profile fields.",
    ),
    MetricSpec::histogram(
        "steve_project_access_check_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one Hub-initiated per-Node repository/directory access check. Labels: trigger, mode.",
    ),
    MetricSpec::counter(
        "steve_project_access_check_total",
        Count,
        "Hub-initiated per-Node repository/directory access checks. Labels: trigger (bind, manual, periodic, proposal_confirm), mode (directory, remote_git), outcome (verified, denied, error), reason.",
    ),
    MetricSpec::counter(
        "steve_project_binding_alerts_total",
        Count,
        "Project <-> Node access alert card lifecycle actions. Label: action (opened, updated, auto_closed, recovered_manual, unbound).",
    ),
    MetricSpec::counter(
        "steve_project_binding_proposals_total",
        Count,
        "Project <-> Node binding proposal lifecycle actions. Label: action (proposed, confirmed, confirm_failed, rejected).",
    ),
    MetricSpec::counter(
        "steve_project_node_binding_total",
        Count,
        "Project <-> Node binding API mutations and remote root cleanups. Labels: op (bind, unbind, prune, verify, unregister), outcome (ok, error, skipped_offline, skipped_unsupported).",
    ),
    MetricSpec::counter(
        "steve_project_register_total",
        Count,
        "Project registration and setup requests by target scope and outcome. Labels: scope (local, remote, portable), outcome (ok, error).",
    ),
    MetricSpec::gauge(
        "steve_projection_bytes",
        Bytes,
        "Encoded bytes of the hot views held. Labels: kind.",
    ),
    MetricSpec::histogram(
        "steve_projection_delay_seconds",
        Seconds,
        Buckets::Default,
        "From the first commit a patch carries to the patch’s publish. Labels: kind.",
    ),
    MetricSpec::gauge(
        "steve_projection_entities",
        Count,
        "Hot views held. Labels: kind.",
    ),
    MetricSpec::histogram(
        "steve_projection_flush_entities",
        Count,
        Buckets::Count,
        "Views one flush read again. Labels: kind.",
    ),
    MetricSpec::histogram(
        "steve_projection_flush_seconds",
        Seconds,
        Buckets::Default,
        "One flush: reading dirty views again and sending what changed. Labels: kind.",
    ),
    MetricSpec::histogram(
        "steve_projection_load_seconds",
        Seconds,
        Buckets::Default,
        "Time to load every hot view at boot. Labels: kind.",
    ),
    MetricSpec::counter(
        "steve_projection_patch_ops_total",
        Count,
        "Changes sent in patches. Labels: kind, op (upsert, remove).",
    ),
    MetricSpec::counter(
        "steve_projection_rebuilds_total",
        Count,
        "Hot views read again as a whole. Labels: reason (start, tap_lost, reconcile).",
    ),
    MetricSpec::counter(
        "steve_projection_reconcile_diff_total",
        Count,
        "Views that differed from the store with no change on its way (a write that published no event; must stay 0). Labels: kind.",
    ),
    MetricSpec::histogram(
        "steve_projection_reconcile_seconds",
        Seconds,
        Buckets::Default,
        "One reconciliation of every workspace's hot views.",
    ),
    MetricSpec::counter(
        "steve_projection_skipped_rows_total",
        Count,
        "Rows skipped while reading projection views instead of stalling the workspace. Labels: kind, reason.",
    ),
    MetricSpec::histogram(
        "steve_projection_snapshot_store_calls",
        Count,
        Buckets::Count,
        "Store connections the snapshot handler took after authorization.",
    ),
    MetricSpec::counter(
        "steve_proposals_action_total",
        Count,
        "Owner or workflow actions applied to Proposal Pool entries. Labels: action.",
    ),
    MetricSpec::histogram(
        "steve_proposals_api_seconds",
        Seconds,
        Buckets::Default,
        "Latency of Proposal Pool API handlers. Labels: endpoint, outcome.",
    ),
    MetricSpec::counter(
        "steve_proposals_ingest_total",
        Count,
        "Proposals ingested into the Proposal Pool by source and outcome. Labels: source_kind, outcome.",
    ),
    MetricSpec::counter(
        "steve_release_config_mutations_total",
        Count,
        "Project release step configuration mutations at the API boundary. Labels: action (update, clear), outcome (ok, forbidden, invalid).",
    ),
    MetricSpec::histogram(
        "steve_release_execution_duration_seconds",
        Seconds,
        Buckets::Default,
        "Wall-clock duration of a Node-executed project release step. Labels: outcome (exited, failed, timed_out, not_started, unknown).",
    ),
    MetricSpec::counter(
        "steve_release_executions_total",
        Count,
        "Project release step executions through the Node execution contract. Labels: outcome (started, exited, failed, timed_out, not_started, unknown).",
    ),
    MetricSpec::counter(
        "steve_research_calendar_calls_total",
        Count,
        "Read-only calendar MCP tool calls served to owner /a command research runs. Labels: outcome (ok, error, refused).",
    ),
    MetricSpec::counter(
        "steve_research_registry_calls_total",
        Count,
        "Tier B/C read-only registry and cross-source MCP calls inside /a command research runs. Labels: tier (space_only, full_read_only), source (search, steve, connector, calendar, registry, other), outcome (ok, error, refused).",
    ),
    MetricSpec::counter(
        "steve_retention_affected_total",
        Count,
        "Rows retention removed. Labels: entity.",
    ),
    MetricSpec::counter(
        "steve_retention_overruns_total",
        Count,
        "Retention slices over their budget. Labels: entity.",
    ),
    MetricSpec::histogram(
        "steve_retention_slice_seconds",
        Seconds,
        Buckets::Default,
        "One retention slice. Labels: entity.",
    ),
    MetricSpec::counter(
        "steve_router_failures_total",
        Count,
        "Thread router calls that failed without producing a valid route. Label: reason (model_call, local_node_updating, needs_tools, unusable_output).",
    ),
    MetricSpec::counter(
        "steve_router_retries_total",
        Count,
        "Thread router calls retried after unusable output or tool refusal under tools_off. Label: reason (unusable_output, needs_tools).",
    ),
    MetricSpec::counter(
        "steve_router_tool_refused_total",
        Count,
        "Thread router calls aborted because the model attempted tool use with tools_off. Labels: harness, model.",
    ),
    MetricSpec::counter(
        "steve_scope_lifecycle_total",
        Count,
        "Persistent conversation scope lifecycle transitions and skips. Labels: surface, scope_kind, action.",
    ),
    MetricSpec::counter(
        "steve_scope_reaction_total",
        Count,
        "Deterministic instant acknowledgment and append-only terminal channel reactions. Labels: surface (channel, web), intent (inspect, action, questioning, approve, thanks, greeting, done, failed, cleared), outcome (sent, appended_done, appended_failed, fallback_ack, skipped, silent_guard).",
    ),
    MetricSpec::counter(
        "steve_scope_route_total",
        Count,
        "Owner persistent conversation scope routing outcomes. Labels: surface (channel), kind (answer, research, item, supplement, ask, status), origin (auto, explicit, promoted).",
    ),
    MetricSpec::histogram(
        "steve_scope_turn_duration_seconds",
        Seconds,
        Buckets::Long,
        "End-to-end duration from turn creation to terminal outcome for persistent conversation scope turns. Labels: surface, outcome.",
    ),
    MetricSpec::counter(
        "steve_scope_turn_total",
        Count,
        "Persistent conversation scope turn outcomes. Labels: surface, outcome.",
    ),
    MetricSpec::counter(
        "steve_security_refusals_total",
        Count,
        "Actions refused at a security or tenant boundary. Labels: boundary, reason.",
    ),
    MetricSpec::counter(
        "steve_session_auto_mode_unavailable_total",
        Count,
        "Session diagnostics reporting that a harness auto-mode classifier returned no safety verdict. Labels: severity (warning, error).",
    ),
    MetricSpec::counter(
        "steve_session_stale_cycle_total",
        Count,
        "Session message/wake attempts targeting an earlier cycle's ended session. Labels: path (session_message, queued_send_now, send_to_session), action (rerouted, refused).",
    ),
    MetricSpec::counter(
        "steve_session_steve_tools_missing_total",
        Count,
        "Attempts whose harness never listed Steve's tools (a Node diagnostic).",
    ),
    MetricSpec::gauge(
        "steve_sse_active_connections",
        Count,
        "Currently open SSE event stream connections.",
    ),
    MetricSpec::counter(
        "steve_sse_bytes_total",
        Bytes,
        "Bytes written to event streams (frames, replays, pings).",
    ),
    MetricSpec::counter(
        "steve_sse_coalesced_frames_total",
        Count,
        "Frames that joined a chunk already being written.",
    ),
    MetricSpec::histogram(
        "steve_sse_delivery_seconds",
        Seconds,
        Buckets::Default,
        "From the publish after commit to the frame's write.",
    ),
    MetricSpec::counter(
        "steve_sse_frames_total",
        Count,
        "Frames written to event streams. Labels: type (patch, live, event, control).",
    ),
    MetricSpec::counter(
        "steve_sse_lagged_total",
        Count,
        "Times a stream fell behind the bus and replayed or reset.",
    ),
    MetricSpec::counter(
        "steve_stats_timezone_updates_total",
        Count,
        "Workspace statistics day-cut time zone updates via PUT /api/stats/timezone. Labels: source (workspace, hub), rebuild (true, false).",
    ),
    MetricSpec::counter(
        "steve_store_queries_total",
        Count,
        "Storage backend operations. Labels: op (query, exec, batch), family, result (ok, err).",
    ),
    MetricSpec::histogram(
        "steve_store_query_duration_seconds",
        Seconds,
        Buckets::Default,
        "Storage backend operation duration. Labels: op (query, exec, batch), family.",
    ),
    MetricSpec::counter(
        "steve_store_read_pool_acquisitions_total",
        Count,
        "Read pool acquisitions. Labels: result (ok, err).",
    ),
    MetricSpec::gauge(
        "steve_store_read_pool_active",
        Count,
        "Read connections currently checked out from the pool.",
    ),
    MetricSpec::histogram(
        "steve_store_read_pool_wait_seconds",
        Seconds,
        Buckets::Default,
        "Time waiting to borrow a read connection from the pool.",
    ),
    MetricSpec::histogram(
        "steve_store_transaction_duration_seconds",
        Seconds,
        Buckets::Default,
        "Write transaction duration. Labels: kind (root, savepoint), outcome (commit, rollback).",
    ),
    MetricSpec::counter(
        "steve_store_transaction_outcomes_total",
        Count,
        "Write transactions finished. Labels: kind (root, savepoint), outcome (commit, rollback).",
    ),
    MetricSpec::counter(
        "steve_store_transactions_total",
        Count,
        "Write transactions begun.",
    ),
    MetricSpec::counter(
        "steve_store_untyped_message_rejections_total",
        Count,
        "Untyped main-thread Steve message writes rejected by the storage guard. Labels: op (insert, patch).",
    ),
    MetricSpec::counter(
        "steve_subtask_cancels_total",
        Count,
        "Subtask cancel requests sent to Nodes. Labels: node, outcome (cancelled, noop, error).",
    ),
    MetricSpec::counter(
        "steve_subtask_updates_total",
        Count,
        "Subtask state updates observed from Nodes. Labels: origin (subagent, background_task, native_workflow), status.",
    ),
    MetricSpec::histogram(
        "steve_supervisor_step_seconds",
        Seconds,
        Buckets::Long,
        "Wall-clock duration of one upgrade supervisor boundary step. Labels: step.",
    ),
    MetricSpec::counter(
        "steve_supervisor_step_total",
        Count,
        "Upgrade supervisor boundary step outcomes (persisted offline when --supervise has no live recorder). Labels: step (build_info, check_config, drain, stop, startup_gate, vault_probe), result (ok, timeout, pipe_drain_timeout, error).",
    ),
    MetricSpec::counter(
        "steve_thread_live_hydrations_total",
        Count,
        "GET /api/summary responses that hydrated an active main-thread live snapshot.",
    ),
    MetricSpec::counter(
        "steve_thread_notices_total",
        Count,
        "Thread notice lifecycle events at the store boundary. Labels: code (structured notice code or uncoded), outcome (posted, closed_recovered).",
    ),
    MetricSpec::counter(
        "steve_thread_persisted_steps_total",
        Count,
        "Research and channel turn steps persisted to message metadata. Labels: space_kind (main, guest), kind (thought, plan, tool, subtask, disclosure).",
    ),
    MetricSpec::counter(
        "steve_thread_progress_events_total",
        Count,
        "Main-thread progress events emitted to live clients. Labels: kind (stage, thought, plan, subtask, tool_running, tool_done).",
    ),
    MetricSpec::counter(
        "steve_thread_progress_throttled_total",
        Count,
        "Main-thread progress updates suppressed by emission throttling. Labels: kind (thought).",
    ),
    MetricSpec::counter(
        "steve_thread_project_infer_total",
        Count,
        "Deterministic project inference outcomes before thread item creation. Labels: outcome (matched, ambiguous, none), reason.",
    ),
    MetricSpec::counter(
        "steve_thread_research_unavailable_total",
        Count,
        "Inline research routes that failed explicitly because no researcher runtime was mounted.",
    ),
    MetricSpec::counter(
        "steve_thread_route_override_total",
        Count,
        "Owner overrides/actions on routed replies and cards. Label: action (undo_reopen, cancelled_reopen, cancelled_create_new, reroute_inline, reroute_item, reroute_supplement, offer_dismiss).",
    ),
    MetricSpec::counter(
        "steve_thread_route_ref_rejected_total",
        Count,
        "Candidate item references rejected after workspace existence/ownership check. Labels: source (structured, model).",
    ),
    MetricSpec::histogram(
        "steve_thread_route_split_tasks",
        Count,
        Buckets::Count,
        "Number of distinct tasks produced when routing an item-creation message.",
    ),
    MetricSpec::counter(
        "steve_thread_route_total",
        Count,
        "Thread routing decisions by reference source and deterministic delivery mode. Labels: ref_source (structured, model, none), delivery (inline, item_single, item_multi_offer, supplement_active, supplement_new_cycle, cancelled_prompt, status, config, ask, reroute).",
    ),
    MetricSpec::counter(
        "steve_thread_stop_requests_total",
        Count,
        "User stop requests for main and guest channel conversations. Labels: space_kind (main, guest), outcome (cancelling_active, stopped_queued, cleared_reaction, idle).",
    ),
    MetricSpec::counter(
        "steve_thread_submit_inflight_dedup_total",
        Count,
        "Thread message submissions deduplicated against an identical in-flight (queued or claimed) task.",
    ),
    MetricSpec::counter(
        "steve_thread_tag_guards_total",
        Count,
        "Conservative category tag guard strips on thread item creation. Labels: action (stripped_low_confidence, stripped_bug_on_design).",
    ),
    MetricSpec::counter(
        "steve_thread_title_generations_total",
        Count,
        "Direct thread item title generation outcomes. Labels: outcome (generated, fallback_invalid, fallback_error, fallback_cancelled).",
    ),
    MetricSpec::counter(
        "steve_todo_closed_total",
        Count,
        "Personal todos transitioned to done or dropped. Labels: by (you, agent, source), state (done, dropped).",
    ),
    MetricSpec::counter(
        "steve_todo_created_total",
        Count,
        "Todos and goals created. Labels: assignee (owner, steve), origin (requested, inferred, derived), source_kind (owner, agent, derived, chat, mail, github, flow).",
    ),
    MetricSpec::counter(
        "steve_todo_inferred_removed_total",
        Count,
        "Inferred todos dropped or removed before completion. Labels: source_kind (chat, mail, github, flow).",
    ),
    MetricSpec::counter(
        "steve_tool_journal_resets_total",
        Count,
        "Host tool journals dropped and recreated because their on-disk user_version was incompatible.",
    ),
    MetricSpec::histogram(
        "steve_transcript_page_events",
        Count,
        Buckets::Count,
        "Events delivered in a session transcript page.",
    ),
    MetricSpec::histogram(
        "steve_turn_context_peak_tokens",
        Count,
        Buckets::Tokens,
        "Peak prompt context tokens observed during an agent turn. Labels: harness.",
    ),
    MetricSpec::counter(
        "steve_update_check_total",
        Count,
        "GitHub release update checks finished. Label: result (available, up_to_date, ahead, unknown_current, no_release, unsupported_platform, unavailable, error).",
    ),
    MetricSpec::counter(
        "steve_upgrade_stale_maintenance_cleared_total",
        Count,
        "Leftover upgrade.maintenance flags automatically cleared at Hub startup when no upgrade controller holds a lock.",
    ),
    MetricSpec::counter(
        "steve_user_timezone_updates_total",
        Count,
        "User time zone updates via PUT /api/me/timezone. Label: source (user, hub).",
    ),
    MetricSpec::histogram(
        "steve_wait_sweep_duration_seconds",
        Seconds,
        Buckets::Default,
        "Duration of one unified WaitContract due sweep.",
    ),
    MetricSpec::counter(
        "steve_wait_timeouts_total",
        Count,
        "Durable waits settled by the unified WaitContract due sweep. Labels: kind, action.",
    ),
    MetricSpec::gauge(
        "steve_web_dom_nodes",
        Count,
        "DOM element count sampled by the web client. Labels: page.",
    ),
    MetricSpec::counter(
        "steve_web_errors_total",
        Count,
        "Uncaught JS errors and unhandled promise rejections reported by the web client. Labels: page, kind.",
    ),
    MetricSpec::histogram(
        "steve_web_first_action_seconds",
        Seconds,
        Buckets::Default,
        "Time from opening the first screen to the owner's first attention action. Labels: page.",
    ),
    MetricSpec::histogram(
        "steve_web_interaction_seconds",
        Seconds,
        Buckets::Default,
        "Interaction latency, input to next paint (the samples of INP). Labels: page.",
    ),
    MetricSpec::histogram(
        "steve_web_long_task_seconds",
        Seconds,
        Buckets::Default,
        "Main-thread tasks over 50 ms. Labels: page (bounded nav destination or detail route).",
    ),
    MetricSpec::counter(
        "steve_web_nav_opens_total",
        Count,
        "Menu item opens reported by the web client. Labels: item.",
    ),
    MetricSpec::histogram(
        "steve_web_patch_apply_seconds",
        Seconds,
        Buckets::Default,
        "Merging one patch frame into the web client's views. Labels: page.",
    ),
    MetricSpec::counter(
        "steve_web_reports_total",
        Count,
        "Performance reports the web client sent.",
    ),
    MetricSpec::histogram(
        "steve_web_snapshot_seconds",
        Seconds,
        Buckets::Default,
        "Applying a full view snapshot in the web client. Labels: page.",
    ),
    MetricSpec::counter(
        "steve_web_sse_reconnects_total",
        Count,
        "SSE stream reconnect attempts reported by the web client. Labels: reason (error, stale, wake).",
    ),
    MetricSpec::histogram(
        "steve_web_transcript_open_seconds",
        Seconds,
        Buckets::Default,
        "Time from mounting a session transcript to rendering its latest turns. Labels: page.",
    ),
    MetricSpec::gauge(
        "steve_wf_active_runs",
        Count,
        "Currently non-terminal (running or paused) script workflow runs.",
    ),
    MetricSpec::counter(
        "steve_wf_calls_total",
        Count,
        "Workflow calls by outcome, review flag, and cross-version hydration. Labels: outcome, review, hydrated.",
    ),
    MetricSpec::counter(
        "steve_wf_deliver_schema_reject_total",
        Count,
        "Workflow child steve_deliver calls rejected before file reception. Label: reason.",
    ),
    MetricSpec::counter(
        "steve_wf_parent_wakeup_total",
        Count,
        "Workflow parent session wake-up attempts by outcome and reason. Labels: outcome, reason.",
    ),
    MetricSpec::counter(
        "steve_wf_review_gate_total",
        Count,
        "Hub-authoritative independent final review gate evaluations. Label: result.",
    ),
    MetricSpec::histogram(
        "steve_wf_step_duration_seconds",
        Seconds,
        Buckets::Default,
        "Wall-clock duration of one sandboxed workflow JS step. Label: outcome.",
    ),
    MetricSpec::counter(
        "steve_wf_step_error_total",
        Count,
        "Failed background workflow step advances before auto-pause threshold.",
    ),
    MetricSpec::gauge(
        "steve_window_cache_entries",
        Count,
        "Current entries in each bounded in-process window cache. Labels: cache (attention, feed).",
    ),
    MetricSpec::counter(
        "steve_window_cache_evictions_total",
        Count,
        "Entries evicted by LRU capacity from in-process window caches. Labels: cache (attention, feed).",
    ),
    MetricSpec::counter(
        "steve_window_cache_requests_total",
        Count,
        "In-process read-projection window cache lookups and issuances. Labels: cache (attention, feed), result (hit, reuse, issue, miss, expired).",
    ),
    MetricSpec::counter(
        "steve_worktree_backfill_items_total",
        Count,
        "Items processed by the one-time closed-worktree backfill maintenance pass. Label: result (cleaned, enqueued, failed).",
    ),
    MetricSpec::histogram(
        "steve_worktree_cleanup_duration_seconds",
        Seconds,
        Buckets::Default,
        "Time spent cleaning or dispatching cleanup for one closed item's worktree. Label: backend (core, node).",
    ),
    MetricSpec::counter(
        "steve_worktree_cleanup_total",
        Count,
        "Closed-item worktree cleanup outcomes. Labels: backend (core, node), outcome (removed, dispatched, partial, dirty, deferred, failed), branch (deleted, preserved, delete_failed, kept, none).",
    ),
];

/// Look up the histogram bucket profile for a metric name in `O(log N)` using the sorted catalog.
pub(super) fn bucket_profile(name: &str) -> Buckets {
    METRICS
        .binary_search_by_key(&name, |spec| spec.name)
        .ok()
        .and_then(|idx| match METRICS[idx].kind {
            MetricKind::Histogram(buckets) => Some(buckets),
            MetricKind::Counter | MetricKind::Gauge => None,
        })
        .unwrap_or(Buckets::Default)
}

pub(super) fn describe() {
    for spec in METRICS {
        match (spec.kind, spec.unit) {
            (MetricKind::Counter, Some(unit)) => {
                describe_counter!(spec.name, unit, spec.description);
            }
            (MetricKind::Counter, None) => {
                describe_counter!(spec.name, spec.description);
            }
            (MetricKind::Gauge, Some(unit)) => {
                describe_gauge!(spec.name, unit, spec.description);
            }
            (MetricKind::Gauge, None) => {
                describe_gauge!(spec.name, spec.description);
            }
            (MetricKind::Histogram(_), Some(unit)) => {
                describe_histogram!(spec.name, unit, spec.description);
            }
            (MetricKind::Histogram(_), None) => {
                describe_histogram!(spec.name, spec.description);
            }
        }
    }
}

#[cfg(test)]
mod count_tests {
    #[test]
    fn metrics_catalog_count_matches_pr4b_addition() {
        assert_eq!(super::METRICS.len(), 530);
    }
}
