-- 171: allow `'owner_reattributed'` in `memory_entries.origin_class` for PR 2 self-merge / owner me-party reattribution.

CREATE TABLE memory_entries_new (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    source_id TEXT NOT NULL REFERENCES kb_sources(id) ON DELETE CASCADE,
    doc_id TEXT REFERENCES kb_docs(id) ON DELETE CASCADE,
    rel_path TEXT NOT NULL,
    block_anchor TEXT NOT NULL,
    obsidian_id TEXT,
    heading_path TEXT NOT NULL DEFAULT '',
    line_start INTEGER NOT NULL DEFAULT 1,
    line_end INTEGER NOT NULL DEFAULT 1,
    content_sha256 TEXT NOT NULL,
    simhash INTEGER NOT NULL DEFAULT 0,
    bigram_fingerprint TEXT NOT NULL DEFAULT '',
    kind TEXT NOT NULL DEFAULT 'fact'
        CHECK (kind IN ('rule', 'preference', 'decision', 'fact', 'event', 'overview')),
    subject_type TEXT NOT NULL DEFAULT 'me',
    subject_id TEXT NOT NULL DEFAULT 'me',
    scope_hint TEXT NOT NULL DEFAULT '',
    confidence_tier TEXT NOT NULL DEFAULT 'verified'
        CHECK (confidence_tier IN ('verified', 'corroborated', 'provisional', 'contested')),
    origin_class TEXT NOT NULL DEFAULT 'owner_file'
        CHECK (origin_class IN (
            'owner_file',
            'owner_explicit',
            'owner_rework',
            'owner_draft_diff',
            'owner_edited',
            'owner_reattributed',
            'implicit_pattern',
            'external_entity'
        )),
    source_tier INTEGER NOT NULL DEFAULT 1 CHECK (source_tier IN (1, 2, 3)),
    episode_count INTEGER NOT NULL DEFAULT 1,
    correction_count INTEGER NOT NULL DEFAULT 0,
    has_conflict INTEGER NOT NULL DEFAULT 0 CHECK (has_conflict IN (0, 1)),
    level TEXT NOT NULL DEFAULT 'reasoning'
        CHECK (level IN ('public', 'conclusion', 'reasoning', 'never')),
    visibility TEXT NOT NULL DEFAULT 'private',
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    status TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'stale', 'deleted')),
    use_count INTEGER NOT NULL DEFAULT 0,
    last_used_at INTEGER,
    verified_at INTEGER,
    created_by TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (source_id, rel_path, block_anchor)
);

INSERT INTO memory_entries_new SELECT * FROM memory_entries;
DROP TABLE memory_entries;
ALTER TABLE memory_entries_new RENAME TO memory_entries;

CREATE INDEX memory_entries_ws_status
    ON memory_entries(workspace_id, status, updated_at);
CREATE INDEX memory_entries_source_path
    ON memory_entries(source_id, rel_path, status);
CREATE INDEX memory_entries_subject
    ON memory_entries(workspace_id, subject_type, subject_id, status);
CREATE INDEX memory_entries_sha
    ON memory_entries(workspace_id, content_sha256);
