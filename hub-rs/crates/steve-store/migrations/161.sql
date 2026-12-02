-- 161: channel.v2 structured content, lifecycle, space metadata, capabilities, task bindings, and proactive outbox.

-- 1. chan_messages: three-layer MessageContent, system notice kind, echo origin, reply link, edit/delete lifecycle.
ALTER TABLE chan_messages ADD COLUMN content_json TEXT;
ALTER TABLE chan_messages ADD COLUMN kind TEXT NOT NULL DEFAULT 'message'
    CHECK (kind IN ('message', 'system_notice'));
ALTER TABLE chan_messages ADD COLUMN actor_origin TEXT NOT NULL DEFAULT 'unknown'
    CHECK (actor_origin IN ('peer', 'self_manual', 'self_via_plugin', 'system', 'unknown'));
ALTER TABLE chan_messages ADD COLUMN reply_to_message_id TEXT
    REFERENCES chan_messages(id) ON DELETE SET NULL;
ALTER TABLE chan_messages ADD COLUMN edited_at INTEGER;
ALTER TABLE chan_messages ADD COLUMN deleted_at INTEGER;
ALTER TABLE chan_messages ADD COLUMN delete_reason TEXT
    CHECK (delete_reason IS NULL OR delete_reason IN ('recalled_by_sender', 'removed_by_moderator', 'expired', 'unknown'));

CREATE INDEX IF NOT EXISTS chan_messages_reply_to
    ON chan_messages(reply_to_message_id)
    WHERE reply_to_message_id IS NOT NULL;

-- 2. spaces: avatar (proxied asset id + legacy nullable url), native deep link, fail-closed external boundary,
--    member completeness, and human split count (reusing `spaces.bot_count`, `membership_verified_conn`,
--    and `membership_verified_at` from migration 160 so all adapters share one fail-closed audience schema).
ALTER TABLE spaces ADD COLUMN avatar_url TEXT;
ALTER TABLE spaces ADD COLUMN avatar_asset_id TEXT;
ALTER TABLE spaces ADD COLUMN native_url TEXT;
ALTER TABLE spaces ADD COLUMN external_boundary TEXT NOT NULL DEFAULT 'unknown'
    CHECK (external_boundary IN ('internal_only', 'has_external', 'unknown'));
ALTER TABLE spaces ADD COLUMN members_complete INTEGER NOT NULL DEFAULT 0
    CHECK (members_complete IN (0, 1));
ALTER TABLE spaces ADD COLUMN human_member_count INTEGER;

-- Backfill external_boundary from legacy has_external where known (1 -> has_external;
-- 0 stays 'unknown' with members_complete = 0 until v2 sync proves completeness).
UPDATE spaces SET external_boundary = 'has_external' WHERE has_external = 1;

-- 3. connections: locked account_mode, tenant classification/org binding, and persisted runtime ChannelCapabilities snapshot.
ALTER TABLE connections ADD COLUMN account_mode TEXT
    CHECK (account_mode IS NULL OR account_mode IN ('bot', 'delegated_user'));
ALTER TABLE connections ADD COLUMN tenant_kind TEXT
    CHECK (tenant_kind IS NULL OR tenant_kind IN ('enterprise', 'personal', 'community', 'unknown'));
ALTER TABLE connections ADD COLUMN tenant_name TEXT;
ALTER TABLE connections ADD COLUMN org_party_id TEXT
    REFERENCES parties(id) ON DELETE SET NULL;
ALTER TABLE connections ADD COLUMN capabilities_json TEXT;
ALTER TABLE connections ADD COLUMN capabilities_updated_at INTEGER;

-- 4. chan_message_reactions: structured EmojiRef payload alongside canonical emoji key.
ALTER TABLE chan_message_reactions ADD COLUMN emoji_json TEXT;

-- 5. task_channel_bindings: explicit long-running task <-> channel thread / live-turn binding.
CREATE TABLE IF NOT EXISTS task_channel_bindings (
    task_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    connection_id TEXT NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
    space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    thread_key TEXT,
    root_message_id TEXT REFERENCES chan_messages(id) ON DELETE SET NULL,
    status_message_id TEXT REFERENCES chan_messages(id) ON DELETE SET NULL,
    reporting_mode TEXT NOT NULL DEFAULT 'thread_append'
        CHECK (reporting_mode IN ('live_turn', 'thread_append')),
    requester_principal_id TEXT,
    requester_name TEXT,
    active_turn_id TEXT,
    last_stage TEXT
        CHECK (last_stage IS NULL OR last_stage IN ('started', 'progress', 'milestone', 'blocked', 'completed', 'failed', 'cancelled')),
    last_summary_hash TEXT,
    last_report_at INTEGER,
    last_error_hash TEXT,
    last_error_at INTEGER,
    last_diag_seq INTEGER NOT NULL DEFAULT 0,
    terminal_delivered INTEGER NOT NULL DEFAULT 0 CHECK (terminal_delivered IN (0, 1)),
    active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS task_channel_bindings_space_thread
    ON task_channel_bindings(workspace_id, space_id, thread_key)
    WHERE active = 1;

-- 6. channel_proactive_outbox: durable, bounded, TTL/rate-limited proactive completion/attention delivery queue.
CREATE TABLE IF NOT EXISTS channel_proactive_outbox (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    connection_id TEXT NOT NULL REFERENCES connections(id) ON DELETE CASCADE,
    space_id TEXT NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    task_id TEXT,
    thread_key TEXT,
    reply_to_message_id TEXT REFERENCES chan_messages(id) ON DELETE SET NULL,
    requester_principal_id TEXT,
    requester_name TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('completion', 'attention')),
    summary TEXT NOT NULL,
    mention_requester INTEGER NOT NULL DEFAULT 0 CHECK (mention_requester IN (0, 1)),
    idempotency_key TEXT NOT NULL UNIQUE,
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'inflight', 'delivered', 'failed', 'expired')),
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    last_error TEXT,
    delivered_message_id TEXT REFERENCES chan_messages(id) ON DELETE SET NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS channel_proactive_outbox_due
    ON channel_proactive_outbox(status, next_attempt_at)
    WHERE status IN ('pending', 'inflight');

CREATE INDEX IF NOT EXISTS channel_proactive_outbox_space_rate
    ON channel_proactive_outbox(workspace_id, space_id, created_at);
