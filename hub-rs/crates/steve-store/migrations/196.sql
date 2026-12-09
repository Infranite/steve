-- 196: allow `'owner_reattributed'` in `memory_entries.origin_class` for self-merge and owner me-party reattribution (#1261).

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

INSERT INTO memory_entries_new (
    id,
    workspace_id,
    source_id,
    doc_id,
    rel_path,
    block_anchor,
    obsidian_id,
    heading_path,
    line_start,
    line_end,
    content_sha256,
    simhash,
    bigram_fingerprint,
    kind,
    subject_type,
    subject_id,
    scope_hint,
    confidence_tier,
    origin_class,
    source_tier,
    episode_count,
    correction_count,
    has_conflict,
    level,
    visibility,
    pinned,
    status,
    use_count,
    last_used_at,
    verified_at,
    created_by,
    created_at,
    updated_at
)
SELECT
    id,
    workspace_id,
    source_id,
    doc_id,
    rel_path,
    block_anchor,
    obsidian_id,
    heading_path,
    line_start,
    line_end,
    content_sha256,
    simhash,
    bigram_fingerprint,
    kind,
    subject_type,
    subject_id,
    scope_hint,
    confidence_tier,
    origin_class,
    source_tier,
    episode_count,
    correction_count,
    has_conflict,
    level,
    visibility,
    pinned,
    status,
    use_count,
    last_used_at,
    verified_at,
    created_by,
    created_at,
    updated_at
FROM memory_entries;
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

-- Populate `moved.confirmed` on existing `merges` rows so `Moved.confirmed` is a required JSON
-- boolean with no runtime fallback. Historically, background contact enrichment could merge into a
-- `me` party before the `into.is_me()` confirmation guard was enforced (2026-12-03), so this
-- backfill is strictly fail-closed: it writes `true` only when the target is an active `contact`
-- with `user_id IS NOT NULL` carrying structural `me` proof (`rels` is a JSON array containing text
-- `"me"`, or `audit` records `party.create` with object `detail.me = true`) AND `decisions` holds a
-- `resolved` `party_merge` approval (`result.choice = 'merge'` and `result.merge_id = merges.id`).
-- All other object rows whose `$.confirmed` is missing or not a JSON boolean are set to `false`.
-- Malformed (non-JSON or non-object) `moved` payloads are left untouched so strict deserialization
-- surfaces them rather than silently rewriting data.
UPDATE merges
SET moved = json_set(
    moved,
    '$.confirmed',
    CASE
        WHEN EXISTS (
            SELECT 1 FROM parties p
            WHERE p.workspace_id = merges.workspace_id
              AND p.id = merges.into_id
              AND p.type = 'contact'
              AND p.status = 'active'
              AND p.user_id IS NOT NULL
              AND (
                  (
                      CASE
                          WHEN json_valid(p.rels) = 1 AND json_type(p.rels) = 'array'
                          THEN (
                              SELECT EXISTS(
                                  SELECT 1 FROM json_each(p.rels) r
                                  WHERE r.type = 'text' AND r.value = 'me'
                              )
                          )
                          ELSE 0
                      END
                  ) = 1
                  OR EXISTS (
                      SELECT 1 FROM audit a
                      WHERE a.workspace_id = p.workspace_id
                        AND a.action = 'party.create'
                        AND a.target = p.id
                        AND json_valid(a.detail) = 1
                        AND json_type(a.detail) = 'object'
                        AND json_type(a.detail, '$.me') = 'true'
                  )
              )
        )
        AND EXISTS (
            SELECT 1 FROM decisions d
            WHERE d.workspace_id = merges.workspace_id
              AND d.subject_type = 'party_merge'
              AND d.status = 'resolved'
              AND json_valid(d.result) = 1
              AND json_type(d.result) = 'object'
              AND json_type(d.result, '$.choice') = 'text'
              AND json_extract(d.result, '$.choice') = 'merge'
              AND json_type(d.result, '$.merge_id') = 'text'
              AND json_extract(d.result, '$.merge_id') = merges.id
        ) THEN json('true')
        ELSE json('false')
    END
)
WHERE json_valid(moved) = 1
  AND json_type(moved) = 'object'
  AND (
      json_type(moved, '$.confirmed') IS NULL
      OR json_type(moved, '$.confirmed') NOT IN ('true', 'false')
  );
