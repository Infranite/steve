use rusqlite::{Connection, params};
use steve_store::digest::{TodoFields, TodoInput, Todos};
use steve_store::goals::{GoalPendingTicks, GoalProposals, NewGoalProposal};
use steve_store::{NoPublisher, Store, StoreError, db, thread};

const WS: &str = steve_store::WS;
const ME: &str = "usr_1";

#[test]
fn migration_192_adds_goal_tables_constraints_and_alarm_triggers() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE todo_waits"))
        .expect("192.sql migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");

    {
        db::testkit::migrate_to(&path, idx).unwrap();
        let c = Connection::open(&path).unwrap();
        c.execute(
            "INSERT INTO workspaces(id, name, created) VALUES (?1, 'W', 1)",
            [WS],
        )
        .unwrap();
        c.execute(
            "INSERT INTO users(id, workspace_id, subject, name, email, role, created) VALUES (?1, ?2, 'sub_1', 'U', 'u@x.test', 'owner', 1)",
            [ME, WS],
        )
        .unwrap();
        c.execute(
            "INSERT INTO workspace_members(workspace_id, user_id, role, created) VALUES (?1, ?2, 'owner', 1)",
            [WS, ME],
        )
        .unwrap();
        c.execute(
            "INSERT INTO todos(id, workspace_id, owner, text, kind, state, source, writer, created, updated)
             VALUES ('td_legacy', ?1, ?2, 'legacy task', 'todo', 'open', 'you', ?2, 100, 100)",
            [WS, ME],
        )
        .unwrap();
        c.execute(
            "INSERT INTO time_alarms(id, workspace_id, owner_user, kind, subject, planned_for, fire_at, state, created, updated)
             VALUES ('alm_old', ?1, ?2, 'todo', 'todo:td_legacy', 500, 500, 'planned', 100, 100)",
            [WS, ME],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    let (goal_id, step_id) = store
        .write(|w| {
            let goal_id = Todos(w).insert(TodoInput {
                ws: WS,
                owner: ME,
                fields: &TodoFields {
                    text: "Ship release".into(),
                    kind: "goal".into(),
                    assignee: "steve".into(),
                    ..Default::default()
                },
                origin: steve_types::TodoOrigin::requested_owner(),
                writer: ME,
                packet: None,
                inferred_kind: None,
                sync: Default::default(),
                now: 200,
            })?;
            let step_id = Todos(w).insert(TodoInput {
                ws: WS,
                owner: ME,
                fields: &TodoFields {
                    text: "Wait CI".into(),
                    kind: "todo".into(),
                    assignee: "steve".into(),
                    parent: Some(goal_id.clone()),
                    ..Default::default()
                },
                origin: steve_types::TodoOrigin::requested_agent(),
                writer: "steve",
                packet: None,
                inferred_kind: None,
                sync: Default::default(),
                now: 201,
            })?;
            assert!(Todos(w).add_wait(&step_id, "time", "999999", 202)?);

            // Coalesced goal_pending_ticks + trigger on time_alarm_dirty.
            let coalesced1 =
                GoalPendingTicks(w).upsert_coalesced(WS, &goal_id, ME, "step_done", 210, 60_000)?;
            assert!(!coalesced1);

            // Proposal ledger + thread_reply_tasks.turn_cause.
            let gp_id = GoalProposals(w).insert(&NewGoalProposal {
                ws: WS,
                owner: ME,
                text: "Keep staging healthy",
                target_date: None,
                matter_id: None,
                reason: Some("Detected repeat deploy failures"),
                now: 220,
            })?;
            assert!(GoalProposals(w).get(&gp_id)?.is_some());

            let task =
                thread::enqueue_goal_tick_task(w, WS, ME, &goal_id, "{\"goal\":\"g\"}", 230)?;
            assert_eq!(task.turn_cause, "goal_tick");

            Ok::<_, StoreError>((goal_id, step_id))
        })
        .unwrap();

    drop(store);
    let c = Connection::open(&path).unwrap();
    // Existing todos row retains default assignee = 'owner'.
    let assignee: String = c
        .query_row(
            "SELECT assignee FROM todos WHERE id = 'td_legacy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(assignee, "owner");

    // Invalid assignee / wait kind / alarm kind are rejected by CHECK.
    assert!(
        c.execute(
            "UPDATE todos SET assignee = 'bot' WHERE id = 'td_legacy'",
            [],
        )
        .is_err()
    );
    assert!(
        c.execute(
            "INSERT INTO todo_waits(todo_id, kind, ref, since) VALUES (?1, 'bogus', 'x', 202)",
            [&step_id],
        )
        .is_err()
    );

    // Triggers inserted goal_step:<step_id> and goal_tick:<goal_id> into time_alarm_dirty.
    let dirty: String = c
        .query_row(
            "SELECT subject FROM time_alarm_dirty WHERE workspace_id = ?1 AND subject = ?2",
            params![WS, format!("goal_step:{step_id}")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dirty, format!("goal_step:{step_id}"));

    let tick_dirty: String = c
        .query_row(
            "SELECT subject FROM time_alarm_dirty WHERE workspace_id = ?1 AND subject = ?2",
            params![WS, format!("goal_tick:{goal_id}")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tick_dirty, format!("goal_tick:{goal_id}"));

    // time_alarms rebuild preserved old row and allows new goal kinds.
    let kept: i64 = c
        .query_row(
            "SELECT count(*) FROM time_alarms WHERE id = 'alm_old' AND kind = 'todo'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1);
    assert!(
        c.execute(
            "INSERT INTO time_alarms(id, workspace_id, owner_user, kind, subject, planned_for, fire_at, state, created, updated)
             VALUES ('alm_tick', ?1, ?2, 'goal_tick', 'goal_tick:x', 300, 300, 'planned', 200, 200)",
            [WS, ME],
        )
        .is_ok()
    );
}
