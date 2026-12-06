//! 173: drop pre-typed open merge proposals and expire linked open `party_merge`
//! decisions via normal wait-deadline sweep, while retaining rejected proposals and
//! clearing `undo` on closed `party_merge` decisions.

use rusqlite::{Connection, params};
use steve_store::{DecisionRows, MergeProposals, NoPublisher, Store, db, wait_repo};
use steve_types::DecisionStatus;

#[test]
fn migration_173_drops_open_proposals_and_schedules_decision_expiry_without_cascading_receipts() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("DELETE FROM merge_proposals"))
        .expect("173.sql migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_173.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    let created = 1_796_000_000_000_i64;
    let future_deadline = created + 604_800_000;
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO parties(id,workspace_id,type,name,aliases,rels,visibility,created_by,created,updated,status)
               VALUES('p_from','default','contact','From','[]','[]','workspace','steve',1,1,'active'),
                     ('p_rej','default','contact','Rej','[]','[]','workspace','steve',1,1,'active'),
                     ('p_me','default','contact','Owner','[]','[\"me\"]','workspace','steve',1,1,'active');",
        )
        .unwrap();

        // Open party_merge decision linked by decision_id / subject_id + receipt row (ON DELETE CASCADE).
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_open','default','propose','party_merge','mp_open','Plain question','Legacy draft','[\"merge\",\"not_same\"]','open','steve',?1,'owner',?1,?2,'close')",
            params![created, future_deadline],
        )
        .unwrap();
        c.execute(
            "INSERT INTO decision_choice_receipts(decision_id,revision,actor,action,answer,recorded_at)
             VALUES('dec_open',1,'steve','propose','{}',?1)",
            params![created],
        )
        .unwrap();

        // Open pre-typed orphan party_merge decision (`question_template IS NULL`, proposal row already
        // absent from `merge_proposals`): must also be scheduled for expiry.
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_orphan','default','propose','party_merge','mp_gone','Old orphan','old draft','[\"merge\",\"not_same\"]','open','steve',?1,'owner',?1,?2,'close')",
            params![created, future_deadline],
        )
        .unwrap();

        // Open typed party_merge decision (`question_template IS NOT NULL`) must keep its deadline.
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,question_template,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_typed','default','propose','party_merge','mp_typed','','{\"code\":\"party_merge\",\"handle\":\"a@example.com\",\"into_name\":\"A\",\"reason\":{\"code\":\"external_handle_match\",\"name\":\"A\"}}','','[\"merge\",\"not_same\"]','open','steve',?1,'owner',?1,?2,'close')",
            params![created, future_deadline],
        )
        .unwrap();

        // Unrelated open decision must not be touched.
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_other','default','ask','item','ST-1','Keep me','','[]','open','steve',?1,'owner',?1,?2,'close')",
            params![created, future_deadline],
        )
        .unwrap();

        // Closed party_merge decision with active undo state: undo must be cleared.
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created,resolved,undo,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_closed_rej','default','propose','party_merge','mp_rej','Old question','old text','[\"merge\",\"not_same\"]','resolved','steve',?1,?1,'{\"actor\":\"u1\"}','owner',?1,?2,'close')",
            params![created, future_deadline],
        )
        .unwrap();

        c.execute(
            "INSERT INTO merge_proposals
             (id,workspace_id,from_id,into_id,account_id,reason,confidence,decision_id,status,created)
             VALUES('mp_open','default','p_from','p_me','acc_1','Plain legacy reason',0.6,'dec_open','open',?1)",
            params![created],
        )
        .unwrap();
        c.execute(
            "INSERT INTO merge_proposals
             (id,workspace_id,from_id,into_id,account_id,reason,confidence,decision_id,status,created,resolved)
             VALUES('mp_rej','default','p_rej','p_me','acc_2','Plain rejected reason',0.6,'dec_closed_rej','rejected',?1,?1)",
            params![created],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    // 1. Open legacy proposal deleted; rejected legacy proposal preserved without decoding reason.
    assert!(
        store
            .read(|r| MergeProposals(r).pending("default"))
            .unwrap()
            .is_empty(),
        "open legacy proposals must be deleted"
    );
    assert!(
        store
            .read(|r| MergeProposals(r).rejected("default", "p_rej", "p_me"))
            .unwrap(),
        "rejected proposal must be retained so pair is not reproposed"
    );
    let rej_meta = store
        .read(|r| MergeProposals(r).get_meta("mp_rej"))
        .unwrap()
        .expect("get_meta must read retained rejected row without decoding reason");
    assert_eq!(rej_meta.status, "rejected");

    // 2. Open party_merge decisions remain in `decisions`, receipts survive, and due_decisions picks up
    //    both the linked pre-typed card and orphan pre-typed card while leaving typed/unrelated cards alone.
    let open_dec = store
        .read(|r| DecisionRows(r).get("dec_open"))
        .unwrap()
        .expect("dec_open must NOT be deleted");
    assert_eq!(open_dec.status, DecisionStatus::Open);
    assert_eq!(open_dec.wait.started_at.0, created);
    assert_eq!(open_dec.wait.deadline.0, created);

    let typed_dec = store
        .read(|r| DecisionRows(r).get("dec_typed"))
        .unwrap()
        .expect("dec_typed must remain");
    assert_eq!(typed_dec.wait.deadline.0, future_deadline);

    let receipt_count: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM decision_choice_receipts WHERE decision_id = 'dec_open'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(receipt_count, 1, "receipts must survive migration");

    let due = store
        .read(|r| wait_repo::due_decisions(r, created + 1, 20))
        .unwrap();
    assert!(
        due.iter().any(|d| d.id == "dec_open"),
        "dec_open must appear in due_decisions for expiry sweep"
    );
    assert!(
        due.iter().any(|d| d.id == "dec_orphan"),
        "dec_orphan with NULL question_template must also appear in due_decisions"
    );
    assert!(
        !due.iter().any(|d| d.id == "dec_typed"),
        "typed party_merge decision must keep its future deadline"
    );
    assert!(
        !due.iter().any(|d| d.id == "dec_other"),
        "unrelated open decision must keep its future deadline"
    );

    // 3. Closed party_merge decision has `undo` cleared so `undo_until` is None.
    let closed_dec = store
        .read(|r| DecisionRows(r).get("dec_closed_rej"))
        .unwrap()
        .expect("dec_closed_rej preserved");
    assert!(closed_dec.undo.is_none(), "undo must be cleared");
    assert!(closed_dec.undo_until().is_none());

    // 4. Re-running 173.sql SQL directly is idempotent.
    let sql_173 = db::MIGRATIONS[before];
    let c = Connection::open(&path).unwrap();
    c.execute_batch(sql_173).unwrap();
    assert!(
        store
            .read(|r| MergeProposals(r).rejected("default", "p_rej", "p_me"))
            .unwrap()
    );
}
