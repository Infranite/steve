-- 166: detach connected and disconnected github_app bot accounts from the workspace self-org party
-- onto dedicated bot parties and clear any cross-platform org_party_id on github connections (#985).

INSERT OR IGNORE INTO parties (
    id, workspace_id, type, name, aliases, avatar, rels, important, note,
    contact_kind, org_kind, user_id, visibility, status, merged_into,
    source, source_ref, revision, created_by, created, updated
)
SELECT
    'pt_ghbot_' || a.id,
    a.workspace_id,
    'contact',
    SUBSTR(
        COALESCE(
            NULLIF(TRIM(a.display_name), ''),
            NULLIF(TRIM(a.handle_display), ''),
            NULLIF(TRIM(a.handle), ''),
            'github-app[bot]'
        ),
        1,
        80
    ),
    '[]',
    '{}',
    '[]',
    0,
    '',
    'bot',
    NULL,
    NULL,
    'workspace',
    'active',
    NULL,
    'connect',
    NULL,
    1,
    COALESCE(
        (SELECT c.created_by
         FROM connections c
         WHERE c.workspace_id = a.workspace_id
           AND c.account_id = a.id
           AND c.adapter = 'github_app'
         ORDER BY c.created ASC, c.id ASC
         LIMIT 1),
        p.created_by
    ),
    a.created,
    a.updated
FROM accounts a
JOIN parties p
  ON p.id = a.party_id
 AND p.workspace_id = a.workspace_id
WHERE p.type = 'org'
  AND p.org_kind = 'self'
  AND (
      (a.system_id = 'github' AND a.kind = 'app_bot' AND a.source = 'connect')
      OR EXISTS (
          SELECT 1 FROM connections c
          WHERE c.workspace_id = a.workspace_id
            AND c.account_id = a.id
            AND c.adapter = 'github_app'
      )
  )
  AND NOT EXISTS (
      SELECT 1 FROM connections c2
      WHERE c2.workspace_id = a.workspace_id
        AND c2.account_id = a.id
        AND c2.adapter != 'github_app'
  );

INSERT OR IGNORE INTO stewards (
    workspace_id, object_type, object_id, person_id, role,
    source, confidence, status, source_ref, decision_id, created, updated
)
SELECT
    s.workspace_id,
    'party',
    'pt_ghbot_' || a.id,
    s.person_id,
    s.role,
    'connect',
    s.confidence,
    s.status,
    c.id,
    NULL,
    s.created,
    s.updated
FROM accounts a
JOIN parties p
  ON p.id = a.party_id
 AND p.workspace_id = a.workspace_id
JOIN connections c
  ON c.workspace_id = a.workspace_id
 AND c.account_id = a.id
 AND c.adapter = 'github_app'
JOIN stewards s
  ON s.workspace_id = a.workspace_id
 AND s.object_type = 'connection'
 AND s.object_id = c.id
 AND s.role = 'owner'
 AND s.status = 'confirmed'
WHERE p.type = 'org'
  AND p.org_kind = 'self'
  AND EXISTS (
      SELECT 1 FROM parties bp
      WHERE bp.id = 'pt_ghbot_' || a.id
        AND bp.workspace_id = a.workspace_id
        AND bp.type = 'contact'
        AND bp.contact_kind = 'bot'
  );

UPDATE accounts
SET party_id = 'pt_ghbot_' || id,
    revision = revision + 1
WHERE EXISTS (
    SELECT 1 FROM parties p
    WHERE p.id = accounts.party_id
      AND p.workspace_id = accounts.workspace_id
      AND p.type = 'org'
      AND p.org_kind = 'self'
)
  AND (
      (accounts.system_id = 'github' AND accounts.kind = 'app_bot' AND accounts.source = 'connect')
      OR EXISTS (
          SELECT 1 FROM connections c
          WHERE c.workspace_id = accounts.workspace_id
            AND c.account_id = accounts.id
            AND c.adapter = 'github_app'
      )
  )
  AND NOT EXISTS (
      SELECT 1 FROM connections c2
      WHERE c2.workspace_id = accounts.workspace_id
        AND c2.account_id = accounts.id
        AND c2.adapter != 'github_app'
  )
  AND EXISTS (
      SELECT 1 FROM parties bp
      WHERE bp.id = 'pt_ghbot_' || accounts.id
        AND bp.workspace_id = accounts.workspace_id
        AND bp.type = 'contact'
        AND bp.contact_kind = 'bot'
  );

UPDATE connections
SET org_party_id = NULL
WHERE adapter IN ('github_app', 'github_pat')
  AND org_party_id IS NOT NULL;
