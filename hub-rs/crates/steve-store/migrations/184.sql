-- 184: private owner profile derived cache (`profile_facts`) and per-source exclusion switches (`profile_source_exclusions`) (#1208).

CREATE TABLE profile_facts (
    workspace_id TEXT NOT NULL,
    user_id      TEXT NOT NULL,
    field        TEXT NOT NULL CHECK (field IN (
        'online_hours',
        'languages',
        'recent_results',
        'directory_work_location',
        'directory_manager',
        'directory_department_chain',
        'override_name',
        'override_title',
        'override_department_chain',
        'override_manager',
        'override_work_location',
        'owner_help_with',
        'owner_interests'
    )),
    origin_class TEXT NOT NULL CHECK (origin_class IN (
        'computed',
        'directory_sync',
        'owner_explicit'
    )),
    value_json   TEXT NOT NULL,
    computed_at  INTEGER NOT NULL,
    sample_days  INTEGER NOT NULL DEFAULT 0 CHECK (sample_days >= 0),
    updated_at   INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, user_id, field)
);

CREATE INDEX profile_facts_ws_computed
    ON profile_facts (workspace_id, field, computed_at);

CREATE TABLE profile_source_exclusions (
    workspace_id TEXT NOT NULL,
    user_id      TEXT NOT NULL,
    source_kind  TEXT NOT NULL CHECK (source_kind IN (
        'channel_space',
        'mail_connection',
        'steve_chat'
    )),
    source_id    TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, user_id, source_kind, source_id)
);
