-- 194: Proposal Pool (ST-270) — independent proposals ledger, links, mentions, settings, audit logs, filter rules, and external sync links.

CREATE TABLE proposals (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    no INTEGER NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'resting'
        CHECK (status IN ('observing', 'resting', 'started', 'done', 'dismissed', 'merged', 'archived')),
    source_kind TEXT NOT NULL
        CHECK (source_kind IN ('chat_offer', 'item_delivery', 'channel_msg', 'mail', 'feedback', 'review', 'flow', 'steve_found', 'manual', 'import')),
    source_quote TEXT NOT NULL DEFAULT '',
    source_link TEXT NOT NULL DEFAULT '',
    source_thread_key TEXT,
    source_external_ref TEXT,
    project_id TEXT,
    project_assign_mode TEXT NOT NULL DEFAULT 'unassigned'
        CHECK (project_assign_mode IN ('deterministic', 'model', 'manual', 'unassigned')),
    tags_json TEXT NOT NULL DEFAULT '[]',
    suggested_tag TEXT,
    proposer_party_id TEXT,
    proposer_name TEXT NOT NULL DEFAULT '',
    beneficiary_party_id TEXT,
    beneficiary_name TEXT NOT NULL DEFAULT '',
    owner_party_id TEXT,
    owner_name TEXT NOT NULL DEFAULT '',
    conclusion TEXT NOT NULL DEFAULT '',
    known_context TEXT NOT NULL DEFAULT '',
    options_json TEXT NOT NULL DEFAULT '[]',
    recommendation TEXT NOT NULL DEFAULT '',
    why_parked TEXT NOT NULL DEFAULT '',
    capability_kind TEXT NOT NULL DEFAULT 'can_do'
        CHECK (capability_kind IN ('can_do', 'need_connect', 'owner_only')),
    capability_hint TEXT NOT NULL DEFAULT '',
    capability_connect_target TEXT,
    wake_kind TEXT NOT NULL DEFAULT 'none'
        CHECK (wake_kind IN ('none', 'date', 'calendar_day', 'person_reply', 'doc_change', 'item_done', 'mention_again')),
    wake_at INTEGER,
    wake_lead_ms INTEGER NOT NULL DEFAULT 0,
    wake_condition_label TEXT NOT NULL DEFAULT '',
    wake_target_ref TEXT,
    wake_triggered_at INTEGER,
    wake_trigger_note TEXT NOT NULL DEFAULT '',
    snooze_until INTEGER,
    occurrences INTEGER NOT NULL DEFAULT 1,
    first_seen_at INTEGER NOT NULL,
    last_mentioned_at INTEGER NOT NULL,
    started_item_id TEXT,
    started_mode TEXT
        CHECK (started_mode IS NULL OR started_mode IN ('single', 'parent_synthesis', 'owner_todo')),
    started_at INTEGER,
    done_at INTEGER,
    dismissed_at INTEGER,
    dismiss_reason TEXT,
    archived_at INTEGER,
    merged_into_id TEXT,
    parent_synthesis_reason TEXT,
    link_reason TEXT NOT NULL DEFAULT '',
    origin_offer_message_id TEXT,
    origin_offer_id TEXT,
    created_by TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (workspace_id, no)
);

CREATE INDEX idx_proposals_ws_status
    ON proposals(workspace_id, status, updated_at DESC);
CREATE INDEX idx_proposals_ws_project
    ON proposals(workspace_id, project_id, status);
CREATE INDEX idx_proposals_thread_key
    ON proposals(workspace_id, source_thread_key)
    WHERE source_thread_key IS NOT NULL;
CREATE INDEX idx_proposals_ext_ref
    ON proposals(workspace_id, source_external_ref)
    WHERE source_external_ref IS NOT NULL;
CREATE INDEX idx_proposals_started_item
    ON proposals(started_item_id)
    WHERE started_item_id IS NOT NULL;
CREATE INDEX idx_proposals_wake
    ON proposals(workspace_id, status, wake_at)
    WHERE wake_at IS NOT NULL;
CREATE INDEX idx_proposals_proposer
    ON proposals(workspace_id, proposer_party_id)
    WHERE proposer_party_id IS NOT NULL;

CREATE TABLE proposal_links (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    proposal_id TEXT NOT NULL REFERENCES proposals(id) ON DELETE CASCADE,
    target_kind TEXT NOT NULL
        CHECK (target_kind IN ('proposal', 'item', 'party', 'project', 'deliverable', 'review', 'external')),
    target_id TEXT NOT NULL,
    target_label TEXT NOT NULL DEFAULT '',
    link_role TEXT NOT NULL
        CHECK (link_role IN ('related', 'merged_from', 'parent_item', 'returned_from', 'mention_source', 'follows')),
    match_mode TEXT NOT NULL
        CHECK (match_mode IN ('deterministic', 'model', 'manual')),
    reason TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    UNIQUE (proposal_id, target_kind, target_id, link_role)
);

CREATE INDEX idx_proposal_links_target
    ON proposal_links(workspace_id, target_kind, target_id);

CREATE TABLE proposal_mentions (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    proposal_id TEXT NOT NULL REFERENCES proposals(id) ON DELETE CASCADE,
    source_kind TEXT NOT NULL,
    source_quote TEXT NOT NULL DEFAULT '',
    source_link TEXT NOT NULL DEFAULT '',
    source_external_ref TEXT,
    actor_party_id TEXT,
    actor_name TEXT NOT NULL DEFAULT '',
    note TEXT NOT NULL DEFAULT '',
    mentioned_at INTEGER NOT NULL
);

CREATE INDEX idx_proposal_mentions_proposal
    ON proposal_mentions(proposal_id, mentioned_at DESC);

CREATE TABLE proposal_settings (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    weekly_cap_mode TEXT NOT NULL DEFAULT 'limit'
        CHECK (weekly_cap_mode IN ('unlimited', 'limit')),
    weekly_cap_limit INTEGER NOT NULL DEFAULT 35
        CHECK (weekly_cap_limit BETWEEN 5 AND 200),
    weekly_digest_enabled INTEGER NOT NULL DEFAULT 1
        CHECK (weekly_digest_enabled IN (0, 1)),
    auto_archive_days INTEGER NOT NULL DEFAULT 90
        CHECK (auto_archive_days BETWEEN 7 AND 365),
    repetition_wake_threshold INTEGER NOT NULL DEFAULT 3
        CHECK (repetition_wake_threshold BETWEEN 2 AND 20),
    last_digest_sent_at INTEGER,
    next_no INTEGER NOT NULL DEFAULT 1,
    revision INTEGER NOT NULL DEFAULT 1,
    updated_by TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL
);

CREATE TABLE proposal_audit_logs (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    proposal_id TEXT,
    item_id TEXT,
    action TEXT NOT NULL
        CHECK (action IN (
            'auto_ingested',
            'recorded',
            'skipped_maintenance',
            'overflow_observing',
            'promoted_from_observing',
            'auto_archived',
            'merged_occurrence',
            'woken',
            'started',
            'parent_synthesized',
            'returned_from_parent',
            'dismissed',
            'restored',
            'batch_cleanup',
            'settings_updated',
            'external_synced'
        )),
    title TEXT NOT NULL DEFAULT '',
    summary TEXT NOT NULL DEFAULT '',
    reason TEXT NOT NULL DEFAULT '',
    source_kind TEXT NOT NULL DEFAULT '',
    source_link TEXT NOT NULL DEFAULT '',
    actor TEXT NOT NULL DEFAULT '',
    undo_kind TEXT,
    undo_payload_json TEXT,
    undone_at INTEGER,
    created_at INTEGER NOT NULL
);

CREATE INDEX idx_proposal_audit_ws_created
    ON proposal_audit_logs(workspace_id, created_at DESC);

CREATE TABLE proposal_filter_rules (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    rule_kind TEXT NOT NULL
        CHECK (rule_kind IN (
            'exclude_source_kind',
            'exclude_project',
            'exclude_proposer',
            'exclude_maintenance_review',
            'auto_archive_tag'
        )),
    target_value TEXT NOT NULL DEFAULT '',
    reason TEXT NOT NULL DEFAULT '',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at INTEGER NOT NULL,
    UNIQUE (workspace_id, rule_kind, target_value)
);

CREATE TABLE proposal_external_links (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    proposal_id TEXT NOT NULL REFERENCES proposals(id) ON DELETE CASCADE,
    provider TEXT NOT NULL
        CHECK (provider IN ('github_issue', 'feishu_task', 'feishu_bitable', 'custom')),
    external_id TEXT NOT NULL,
    external_url TEXT NOT NULL DEFAULT '',
    remote_state TEXT NOT NULL DEFAULT 'open'
        CHECK (remote_state IN ('open', 'closed', 'unknown')),
    sync_status TEXT NOT NULL DEFAULT 'synced'
        CHECK (sync_status IN ('synced', 'pending', 'error')),
    last_error TEXT NOT NULL DEFAULT '',
    last_synced_at INTEGER NOT NULL,
    UNIQUE (proposal_id, provider, external_id)
);

CREATE INDEX idx_proposal_ext_lookup
    ON proposal_external_links(workspace_id, provider, external_id);
