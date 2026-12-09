-- 196: Platform-neutral conversation scopes, serial turn log, background scope tasks,
--      bounded mutation replay ring, cumulative generation knowledge, and chan_messages.root_id.
--      All timestamp columns store Unix epoch milliseconds.

-- 1. Persist reply-tree root message ID separately from native thread_key and parent reply_to.
ALTER TABLE chan_messages ADD COLUMN root_id TEXT;
CREATE INDEX IF NOT EXISTS chan_messages_space_root
    ON chan_messages(space_id, root_id, created)
    WHERE root_id IS NOT NULL;

-- 2. Platform-neutral persistent scope binding (shared by IM channels and Web main topics).
CREATE TABLE IF NOT EXISTS conversation_scopes (
    scope_hash TEXT PRIMARY KEY CHECK (length(scope_hash) = 64),
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    surface TEXT NOT NULL CHECK (surface IN ('channel', 'web')),
    container_id TEXT NOT NULL CHECK (length(container_id) > 0),
    scope_kind TEXT NOT NULL CHECK (scope_kind IN ('container', 'topic', 'reply_tree')),
    scope_key TEXT NOT NULL CHECK (length(scope_key) > 0),
    title TEXT,
    connection_id TEXT REFERENCES connections(id) ON DELETE SET NULL,
    owner_user_id TEXT NOT NULL,
    generation INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0),
    suffix TEXT,
    active_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    active_item_id TEXT REFERENCES items(id) ON DELETE SET NULL,
    parent_scope_hash TEXT REFERENCES conversation_scopes(scope_hash) ON DELETE SET NULL,
    merged_into_scope_hash TEXT REFERENCES conversation_scopes(scope_hash) ON DELETE SET NULL,
    tool_scope_json TEXT CHECK (tool_scope_json IS NULL OR json_valid(tool_scope_json)),
    knowledge_truncated INTEGER NOT NULL DEFAULT 0 CHECK (knowledge_truncated IN (0, 1)),
    mutation_seq INTEGER NOT NULL DEFAULT 0 CHECK (mutation_seq >= 0),
    state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'closed', 'expired', 'merged')),
    last_activity_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (workspace_id, surface, container_id, scope_kind, scope_key),
    -- Safe with ON DELETE SET NULL when a channel connection is deleted (Rust requires Some on open).
    CHECK ((surface = 'web' AND connection_id IS NULL) OR surface = 'channel'),
    -- Requires generation=0/suffix=NULL, generation>=1/suffix="<gen>-<non-blank-tail>" (typically UUIDv4; ASCII space/tab/LF/CR trimmed, matching format_generation_suffix).
    CHECK (
        (generation = 0 AND suffix IS NULL)
        OR (
            generation >= 1
            AND suffix IS NOT NULL
            AND instr(suffix, '-') > 1
            AND length(suffix) > instr(suffix, '-')
            AND length(trim(substr(suffix, instr(suffix, '-') + 1), ' ' || char(9) || char(10) || char(13))) > 0
            AND substr(suffix, 1, instr(suffix, '-') - 1) = CAST(generation AS TEXT)
        )
    ),
    -- Safe with ON DELETE SET NULL on workspace cascade; Rust treats state='merged' + NULL as closed.
    CHECK (merged_into_scope_hash IS NULL OR (state = 'merged' AND merged_into_scope_hash <> scope_hash)),
    CHECK (parent_scope_hash IS NULL OR parent_scope_hash <> scope_hash)
);

CREATE INDEX IF NOT EXISTS conversation_scopes_idle
    ON conversation_scopes(workspace_id, state, last_activity_at);
CREATE INDEX IF NOT EXISTS conversation_scopes_active_session
    ON conversation_scopes(active_session_id)
    WHERE active_session_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS conversation_scopes_active_item
    ON conversation_scopes(active_item_id)
    WHERE active_item_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS conversation_scopes_merged
    ON conversation_scopes(merged_into_scope_hash)
    WHERE merged_into_scope_hash IS NOT NULL;
CREATE INDEX IF NOT EXISTS conversation_scopes_connection
    ON conversation_scopes(connection_id);
CREATE INDEX IF NOT EXISTS conversation_scopes_parent
    ON conversation_scopes(parent_scope_hash);

-- 3. Bounded FIFO replay ring for control commands (/new, /clear, /task), trimmed to 1024/scope.
--    Replaces ~69 KB inline JSON column rewrites.
CREATE TABLE IF NOT EXISTS conversation_scope_mutations (
    scope_hash TEXT NOT NULL REFERENCES conversation_scopes(scope_hash) ON DELETE CASCADE,
    seq INTEGER NOT NULL CHECK (seq >= 1),
    mutation_hash TEXT NOT NULL CHECK (length(mutation_hash) = 64),
    created_at INTEGER NOT NULL,
    PRIMARY KEY (scope_hash, mutation_hash)
);

CREATE UNIQUE INDEX IF NOT EXISTS conversation_scope_mutations_fifo
    ON conversation_scope_mutations(scope_hash, seq);

-- 4. Restart-safe serial turn queue, reply locators, and message/milestone counters.
CREATE TABLE IF NOT EXISTS conversation_scope_turns (
    id TEXT PRIMARY KEY,
    scope_hash TEXT NOT NULL REFERENCES conversation_scopes(scope_hash) ON DELETE CASCADE,
    generation INTEGER NOT NULL CHECK (generation >= 0),
    turn_seq INTEGER NOT NULL CHECK (turn_seq >= 1),
    trigger_message_id TEXT NOT NULL,
    trigger_external_id TEXT,
    route_kind TEXT NOT NULL CHECK (
        route_kind IN (
            'answer', 'research', 'item', 'supplement', 'ask',
            'status', 'config', 'reroute', 'offer', 'control'
        )
    ),
    target_item_id TEXT REFERENCES items(id) ON DELETE SET NULL,
    reaction_emoji TEXT,
    sent_message_count INTEGER NOT NULL DEFAULT 0 CHECK (sent_message_count >= 0),
    milestone_count INTEGER NOT NULL DEFAULT 0 CHECK (milestone_count >= 0),
    final_sent INTEGER NOT NULL DEFAULT 0 CHECK (final_sent IN (0, 1)),
    status TEXT NOT NULL DEFAULT 'queued' CHECK (
        status IN ('queued', 'running', 'promoted', 'delivered', 'drafted', 'failed', 'cancelled', 'reclassified')
    ),
    created_at INTEGER NOT NULL,
    delivered_at INTEGER,
    UNIQUE (scope_hash, generation, turn_seq)
);

CREATE UNIQUE INDEX IF NOT EXISTS conversation_scope_turns_scope_trigger_uniq
    ON conversation_scope_turns(scope_hash, trigger_message_id)
    WHERE status <> 'reclassified';

CREATE INDEX IF NOT EXISTS conversation_scope_turns_scope_status
    ON conversation_scope_turns(scope_hash, status, turn_seq);
CREATE INDEX IF NOT EXISTS conversation_scope_turns_pending
    ON conversation_scope_turns(status, created_at)
    WHERE status IN ('queued', 'running');
CREATE INDEX IF NOT EXISTS conversation_scope_turns_trigger_msg
    ON conversation_scope_turns(trigger_message_id);
CREATE INDEX IF NOT EXISTS conversation_scope_turns_target_item
    ON conversation_scope_turns(target_item_id);

-- 5. 1:N background work bound to a scope (real items AND auto-backgrounded read-only research).
CREATE TABLE IF NOT EXISTS conversation_scope_tasks (
    id TEXT PRIMARY KEY,
    scope_hash TEXT NOT NULL REFERENCES conversation_scopes(scope_hash) ON DELETE CASCADE,
    generation INTEGER NOT NULL CHECK (generation >= 0),
    task_kind TEXT NOT NULL CHECK (task_kind IN ('item', 'research')),
    item_id TEXT UNIQUE REFERENCES items(id) ON DELETE CASCADE,
    session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    ref_code TEXT NOT NULL CHECK (length(ref_code) = 12),
    origin TEXT NOT NULL CHECK (origin IN ('auto', 'explicit', 'promoted')),
    title TEXT NOT NULL DEFAULT '',
    workspace_key TEXT,
    trigger_message_id TEXT NOT NULL,
    trigger_external_id TEXT,
    status TEXT NOT NULL DEFAULT 'running' CHECK (
        status IN ('running', 'completed', 'failed', 'cancelled', 'orphaned')
    ),
    milestone_count INTEGER NOT NULL DEFAULT 0 CHECK (milestone_count >= 0),
    knowledge_truncated INTEGER NOT NULL DEFAULT 0 CHECK (knowledge_truncated IN (0, 1)),
    result_delivered_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (scope_hash, ref_code),
    -- Rust enforces session_id IS NOT NULL on open/running research creation; ON DELETE SET NULL
    -- remains valid when the underlying session row is deleted.
    CHECK (
        (task_kind = 'item' AND item_id IS NOT NULL)
        OR (task_kind = 'research' AND item_id IS NULL AND workspace_key IS NULL)
    ),
    -- Enforce non-blank '<node_id>:<canonical_cwd>' lock key format (#1262).
    CHECK (
        workspace_key IS NULL
        OR (
            instr(workspace_key, ':') > 1
            AND length(trim(substr(workspace_key, 1, instr(workspace_key, ':') - 1), ' ' || char(9) || char(10) || char(13))) > 0
            AND length(workspace_key) > instr(workspace_key, ':')
            AND length(trim(substr(workspace_key, instr(workspace_key, ':') + 1), ' ' || char(9) || char(10) || char(13))) > 0
        )
    )
);

CREATE INDEX IF NOT EXISTS conversation_scope_tasks_scope_status
    ON conversation_scope_tasks(scope_hash, status);
CREATE INDEX IF NOT EXISTS conversation_scope_tasks_running
    ON conversation_scope_tasks(status)
    WHERE status = 'running';
CREATE UNIQUE INDEX IF NOT EXISTS conversation_scope_tasks_workspace_busy
    ON conversation_scope_tasks(workspace_key)
    WHERE status = 'running' AND workspace_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS conversation_scope_tasks_session
    ON conversation_scope_tasks(session_id);

-- 6. Cumulative disclosure KnowledgeUse records per (scope_hash, generation) and per background task.
--    Split partial unique indexes avoid SQLite's NULL != NULL uniqueness pitfall.
CREATE TABLE IF NOT EXISTS conversation_scope_knowledge (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_hash TEXT NOT NULL REFERENCES conversation_scopes(scope_hash) ON DELETE CASCADE,
    generation INTEGER NOT NULL CHECK (generation >= 0),
    task_id TEXT REFERENCES conversation_scope_tasks(id) ON DELETE CASCADE,
    entry_hash TEXT NOT NULL CHECK (length(entry_hash) = 64),
    record_json TEXT NOT NULL CHECK (json_valid(record_json)),
    created_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS conversation_scope_knowledge_fg_uniq
    ON conversation_scope_knowledge(scope_hash, generation, entry_hash)
    WHERE task_id IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS conversation_scope_knowledge_task_uniq
    ON conversation_scope_knowledge(task_id, entry_hash)
    WHERE task_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS conversation_scope_knowledge_scope
    ON conversation_scope_knowledge(scope_hash, generation, task_id);
