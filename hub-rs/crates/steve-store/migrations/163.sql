-- 163: add `decision` kind to memory_entries and observations, and allow mem_about/mem_ranges to index both `mm_*` and file-backed `me_*` entries.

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

CREATE TABLE observations_new (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id),
    kind TEXT NOT NULL CHECK (kind IN ('rule', 'preference', 'decision', 'fact', 'event')),
    subject_type TEXT NOT NULL DEFAULT 'me',
    subject_id TEXT NOT NULL DEFAULT 'me',
    scope_hint TEXT NOT NULL DEFAULT '',
    target_rel_path TEXT NOT NULL,
    proposed_text TEXT NOT NULL,
    why TEXT NOT NULL DEFAULT '',
    content_sha256 TEXT NOT NULL,
    simhash INTEGER NOT NULL DEFAULT 0,
    bigram_fingerprint TEXT NOT NULL DEFAULT '',
    origin_class TEXT NOT NULL,
    source_tier INTEGER NOT NULL CHECK (source_tier IN (1, 2, 3)),
    episode_keys TEXT NOT NULL DEFAULT '[]',
    episode_count INTEGER NOT NULL DEFAULT 1,
    evidence_refs TEXT NOT NULL DEFAULT '[]',
    level TEXT NOT NULL DEFAULT 'reasoning'
        CHECK (level IN ('public', 'conclusion', 'reasoning', 'never')),
    visibility TEXT NOT NULL DEFAULT 'private',
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'promoted', 'expired', 'rejected')),
    promoted_entry_id TEXT REFERENCES memory_entries(id) ON DELETE SET NULL,
    created_by TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);

INSERT INTO observations_new SELECT * FROM observations;
DROP TABLE observations;
ALTER TABLE observations_new RENAME TO observations;

CREATE INDEX observations_ws_status
    ON observations(workspace_id, status, expires_at);
CREATE INDEX observations_ws_subject
    ON observations(workspace_id, subject_type, subject_id, status);

CREATE TABLE mem_about_new (
    mem_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    object_type TEXT NOT NULL,
    object_id TEXT NOT NULL,
    PRIMARY KEY (mem_id, object_type, object_id)
);

INSERT INTO mem_about_new SELECT * FROM mem_about;
DROP TABLE mem_about;
ALTER TABLE mem_about_new RENAME TO mem_about;

CREATE INDEX mem_about_obj
    ON mem_about(workspace_id, object_type, object_id);

CREATE TABLE mem_ranges_new (
    mem_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    conv TEXT NOT NULL,
    first_id TEXT NOT NULL,
    last_id TEXT NOT NULL,
    first_at INTEGER NOT NULL,
    last_at INTEGER NOT NULL,
    packet_id TEXT,
    PRIMARY KEY (mem_id, conv, first_id)
);

INSERT INTO mem_ranges_new SELECT * FROM mem_ranges;
DROP TABLE mem_ranges;
ALTER TABLE mem_ranges_new RENAME TO mem_ranges;

CREATE INDEX mem_ranges_conv
    ON mem_ranges(workspace_id, conv, first_at);
