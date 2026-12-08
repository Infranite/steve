-- 191: Steve's goals (#1206): todos.assignee, todo_waits, goal_proposals, goal_pending_ticks,
-- thread_reply_tasks.turn_cause, goal time_alarms kinds, and dirty-subject alarm triggers.

ALTER TABLE todos
    ADD COLUMN assignee TEXT NOT NULL DEFAULT 'owner' CHECK (assignee IN ('owner', 'steve'));
CREATE INDEX todos_owner_assignee_state
    ON todos(workspace_id, owner, assignee, kind, state);

CREATE TABLE todo_waits (
    todo_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('item', 'decision', 'time', 'party')),
    ref TEXT NOT NULL,
    since INTEGER NOT NULL,
    PRIMARY KEY (todo_id, kind, ref)
);
CREATE INDEX todo_waits_lookup ON todo_waits(kind, ref);

CREATE TABLE goal_proposals (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    owner TEXT NOT NULL,
    text TEXT NOT NULL,
    target_date TEXT,
    matter_id TEXT,
    reason TEXT,
    decision_id TEXT UNIQUE,
    goal_id TEXT,
    state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'accepted', 'rejected')),
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL
);
CREATE INDEX goal_proposals_ws_owner ON goal_proposals(workspace_id, owner, state);

CREATE TABLE goal_pending_ticks (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    goal_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
    owner TEXT NOT NULL,
    fire_at INTEGER NOT NULL,
    triggers_json TEXT NOT NULL DEFAULT '[]',
    first_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, goal_id)
);
CREATE INDEX goal_pending_ticks_due ON goal_pending_ticks(fire_at);

ALTER TABLE thread_reply_tasks
    ADD COLUMN turn_cause TEXT NOT NULL DEFAULT 'user_message'
    CHECK (turn_cause IN ('user_message', 'goal_tick'));

CREATE TABLE time_alarms_new (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    owner_user TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(kind IN ('brief','prep','remind','todo','snooze','goal_stale','goal_time','goal_tick')),
    subject TEXT NOT NULL,
    planned_for INTEGER NOT NULL,
    fire_at INTEGER NOT NULL,
    stale_at INTEGER,
    hold_until INTEGER,
    state TEXT NOT NULL DEFAULT 'planned' CHECK(state IN ('planned','fired','stale','cancelled')),
    run_ref TEXT,
    fired_at INTEGER,
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    UNIQUE(workspace_id, owner_user, kind, subject, planned_for)
);
INSERT INTO time_alarms_new (
    id, workspace_id, owner_user, kind, subject, planned_for, fire_at,
    stale_at, hold_until, state, run_ref, fired_at, created, updated
)
SELECT
    id, workspace_id, owner_user, kind, subject, planned_for, fire_at,
    stale_at, hold_until, state, run_ref, fired_at, created, updated
FROM time_alarms;
DROP TABLE time_alarms;
PRAGMA legacy_alter_table=ON;
ALTER TABLE time_alarms_new RENAME TO time_alarms;
PRAGMA legacy_alter_table=OFF;
CREATE INDEX time_alarms_due ON time_alarms(fire_at) WHERE state = 'planned';
CREATE INDEX time_alarms_subject ON time_alarms(workspace_id, subject);

CREATE TRIGGER goal_step_alarms_insert AFTER INSERT ON todos
WHEN NEW.assignee = 'steve' AND NEW.parent_id IS NOT NULL BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    VALUES (NEW.workspace_id, 'goal_step:' || NEW.id)
    ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER goal_step_alarms_update AFTER UPDATE OF state, assignee, parent_id, item_id, owner, updated, workspace_id ON todos
WHEN NEW.assignee = 'steve' OR OLD.assignee = 'steve' BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    SELECT NEW.workspace_id, 'goal_step:' || NEW.id
    WHERE NEW.parent_id IS NOT NULL
    ON CONFLICT DO NOTHING;
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    SELECT OLD.workspace_id, 'goal_step:' || OLD.id
    WHERE OLD.parent_id IS NOT NULL
    ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER goal_step_alarms_delete AFTER DELETE ON todos
WHEN OLD.assignee = 'steve' AND OLD.parent_id IS NOT NULL BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    SELECT OLD.workspace_id, 'goal_step:' || OLD.id
    WHERE EXISTS(
        SELECT 1 FROM time_alarms
        WHERE workspace_id = OLD.workspace_id AND subject = 'goal_step:' || OLD.id
    )
    ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER goal_wait_alarms_insert AFTER INSERT ON todo_waits BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    SELECT t.workspace_id, 'goal_step:' || NEW.todo_id
    FROM todos t WHERE t.id = NEW.todo_id
    ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER goal_wait_alarms_delete AFTER DELETE ON todo_waits BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    SELECT t.workspace_id, 'goal_step:' || OLD.todo_id
    FROM todos t WHERE t.id = OLD.todo_id
    ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER goal_tick_alarms_insert AFTER INSERT ON goal_pending_ticks BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    VALUES (NEW.workspace_id, 'goal_tick:' || NEW.goal_id)
    ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER goal_tick_alarms_update AFTER UPDATE OF fire_at, owner ON goal_pending_ticks BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    VALUES (NEW.workspace_id, 'goal_tick:' || NEW.goal_id)
    ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER goal_tick_alarms_delete AFTER DELETE ON goal_pending_ticks BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    SELECT OLD.workspace_id, 'goal_tick:' || OLD.goal_id
    WHERE EXISTS(
        SELECT 1 FROM time_alarms
        WHERE workspace_id = OLD.workspace_id AND subject = 'goal_tick:' || OLD.goal_id
    )
    ON CONFLICT DO NOTHING;
END;
