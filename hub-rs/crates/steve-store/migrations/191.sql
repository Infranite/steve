-- 191: Change-request review/merge pipeline state & timeline, project review settings, and item delivery payloads (#728).

CREATE TABLE change_request_states (
    cr_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    platform TEXT NOT NULL,
    repo_id TEXT NOT NULL,
    number INTEGER NOT NULL,
    stage TEXT NOT NULL,
    head_sha TEXT NOT NULL,
    reviewed_head_sha TEXT,
    in_flight_head_sha TEXT,
    review_item_id TEXT,
    reviewer_bot_id TEXT,
    origin_item_id TEXT,
    active_rework_item_id TEXT,
    rework_rounds INTEGER NOT NULL DEFAULT 0,
    last_verdict TEXT,
    last_error TEXT,
    updated INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, cr_id)
);

CREATE INDEX idx_cr_states_ws_repo
    ON change_request_states(workspace_id, repo_id, updated DESC);

CREATE TABLE change_request_timeline (
    id TEXT PRIMARY KEY,
    cr_id TEXT NOT NULL,
    workspace_id TEXT NOT NULL,
    stage TEXT NOT NULL,
    event_code TEXT NOT NULL,
    summary TEXT NOT NULL,
    detail TEXT NOT NULL DEFAULT '{}',
    head_sha TEXT,
    actor TEXT NOT NULL,
    created INTEGER NOT NULL
);

CREATE INDEX idx_cr_timeline_cr
    ON change_request_timeline(cr_id, created ASC);

ALTER TABLE projects ADD COLUMN review_skill_id TEXT;
ALTER TABLE projects ADD COLUMN pre_merge_checks TEXT NOT NULL DEFAULT '[]';

CREATE TABLE item_delivery_payloads (
    item_id TEXT PRIMARY KEY,
    cycle INTEGER NOT NULL,
    summary TEXT NOT NULL,
    result TEXT,
    updated INTEGER NOT NULL
);
