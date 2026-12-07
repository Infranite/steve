//! 183: drop open merge proposals, expire open `party_merge` decisions via wait-deadline sweep,
//! clear `undo` on closed `party_merge` decisions, and detach `rule:email_prefix` accounts attached
//! onto `"me"` parties together with their historical records and audit entries.

use rusqlite::{Connection, params};
use steve_store::{Accounts, DecisionRows, MergeProposals, NoPublisher, Store, db, wait_repo};
use steve_types::DecisionStatus;

#[test]
fn migration_183_cleans_open_proposals_and_detaches_me_prefix_accounts_and_records() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("account.detach_from_self"))
        .expect("183.sql migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_183.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    let created = 1_796_000_000_000_i64;
    let future_deadline = created + 604_800_000;
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO users(id,workspace_id,subject,name,email,role,created)
               VALUES('usr_me','default','sub_me','Lee','lee@verified.example','owner',1),
                     ('usr_me_bad','default','sub_me_bad','BadAlias','bad@verified.example','member',1);
             INSERT INTO parties(id,workspace_id,type,name,aliases,rels,user_id,visibility,created_by,created,updated,status)
               VALUES('p_from','default','contact','From','[]','[]',NULL,'workspace','steve',1,1,'active'),
                     ('p_rej','default','contact','Rej','[]','[]',NULL,'workspace','steve',1,1,'active'),
                     ('p_me_bad_alias','default','contact','BadAlias','not-json','[\"me\"]','usr_me_bad','workspace','steve',1,1,'active'),
                     ('p_me','default','contact','Lee','[\"lee.alias@corp.example\"]','[\"me\"]','usr_me','workspace','steve',1,1,'active');",
        )
        .unwrap();

        // 1. Open party_merge decision + receipt (ON DELETE CASCADE).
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

        // 2. Open orphan party_merge decision (proposal row already absent).
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_orphan','default','propose','party_merge','mp_gone','Old orphan','old draft','[\"merge\",\"not_same\"]','open','steve',?1,'owner',?1,?2,'close')",
            params![created, future_deadline],
        )
        .unwrap();

        // 3. Unrelated open decision must not be touched.
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_other','default','ask','item','ST-1','Keep me','','[]','open','steve',?1,'owner',?1,?2,'close')",
            params![created, future_deadline],
        )
        .unwrap();

        // 4. Closed party_merge decision with active undo state: undo must be cleared; rejected proposal kept.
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

        // 5. Accounts for rule:email_prefix deterministic cleanup on `"me"`.
        let insert_acc = "INSERT INTO accounts
             (id,workspace_id,system_id,family,party_id,kind,handle,handle_display,display_name,verified,confidence,source,source_label,status,revision,created,updated)
             VALUES(?1,'default','mail','email',?2,'work_email',?3,?3,?4,?5,0.9,?6,'','active',1,?7,?7)";
        c.execute(
            insert_acc,
            params![
                "acc_detach",
                "p_me",
                "lee@other.example",
                "Lee Impostor",
                1,
                "rule:email_prefix",
                created
            ],
        )
        .unwrap();
        c.execute(
            insert_acc,
            params![
                "acc_detach_bad_alias",
                "p_me_bad_alias",
                "lee.bad@other.example",
                "Lee BadAlias",
                1,
                "rule:email_prefix",
                created
            ],
        )
        .unwrap();
        c.execute(
            insert_acc,
            params![
                "acc_keep_conn",
                "p_me",
                "lee@conn.example",
                "Lee Conn",
                1,
                "rule:email_prefix",
                created
            ],
        )
        .unwrap();
        c.execute(
            "INSERT INTO connections(id,workspace_id,account_id,adapter,auth,status,created_by,created,updated)
             VALUES('con_1','default','acc_keep_conn','gmail','oauth','ok','usr_me',?1,?1)",
            params![created],
        )
        .unwrap();
        c.execute(
            insert_acc,
            params![
                "acc_keep_email",
                "p_me",
                "lee@verified.example",
                "Lee Self",
                1,
                "rule:email_prefix",
                created
            ],
        )
        .unwrap();
        c.execute(
            insert_acc,
            params![
                "acc_keep_alias",
                "p_me",
                "lee.alias@corp.example",
                "Lee Alias",
                1,
                "rule:email_prefix",
                created
            ],
        )
        .unwrap();
        c.execute(
            insert_acc,
            params![
                "acc_keep_other",
                "p_from",
                "from@other.example",
                "From User",
                1,
                "rule:email_prefix",
                created
            ],
        )
        .unwrap();
        c.execute(
            insert_acc,
            params![
                "acc_keep_me_src",
                "p_me",
                "lee.oauth@other.example",
                "Lee Direct",
                1,
                "me",
                created
            ],
        )
        .unwrap();
        c.execute(
            "INSERT INTO connections(id,workspace_id,account_id,adapter,auth,status,created_by,created,updated)
             VALUES('con_mail','default','acc_keep_me_src','gmail','oauth','ok','usr_me',?1,?1)",
            params![created],
        )
        .unwrap();

        // 6. Historical records produced under `"me"` across all 4 attribution tables.
        c.execute(
            "INSERT INTO mail_threads(id,workspace_id,connection_id,thread_key,subject,last_at,created_by,created,updated)
             VALUES('th_1','default','con_mail','tk_1','Thread',?1,'usr_me',?1,?1)",
            params![created],
        )
        .unwrap();
        c.execute(
            "INSERT INTO mail_messages(id,workspace_id,connection_id,thread_id,ext_id,direction,from_addr,date,created,from_account_id,from_party_id)
             VALUES('mm_detach','default','con_mail','th_1','ext_1','in','lee@other.example',?1,?1,'acc_detach','p_me'),
                   ('mm_keep_me','default','con_mail','th_1','ext_2','in','lee.oauth@other.example',?1,?1,'acc_keep_me_src','p_me'),
                   ('mm_keep_conn','default','con_mail','th_1','ext_3','in','lee@conn.example',?1,?1,'acc_keep_conn','p_me')",
            params![created],
        )
        .unwrap();

        c.execute(
            "INSERT INTO ext_events(id,workspace_id,source,type,dedupe_key,actor_account_id,actor_party_id,occurred,received,summary)
             VALUES('ev_detach','default','mail','mail.new','dk_1','acc_detach','p_me',?1,?1,'from impostor'),
                   ('ev_keep_me','default','mail','mail.new','dk_2','acc_keep_me_src','p_me',?1,?1,'from me')",
            params![created],
        )
        .unwrap();

        c.execute(
            "INSERT INTO spaces(id,workspace_id,system_id,connection_id,kind,external_id,name,created,updated)
             VALUES('sp_1','default','mail','con_mail','group','sp_ext_1','Ops',?1,?1)",
            params![created],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chan_messages(id,workspace_id,space_id,direction,sender_account_id,sender_party_id,created)
             VALUES('cm_detach','default','sp_1','in','acc_detach','p_me',?1),
                   ('cm_keep_me','default','sp_1','in','acc_keep_me_src','p_me',?1)",
            params![created],
        )
        .unwrap();
        c.execute(
            "INSERT INTO chan_trigger_receipts(message_id,connection_id,sender_account_id,sender_party_id,from_self)
             VALUES('cm_detach','con_mail','acc_detach','p_me',0),
                   ('cm_keep_me','con_mail','acc_keep_me_src','p_me',1)",
            [],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    // 1. All open proposals dropped; rejected legacy proposal retained without decoding reason.
    let pending = store
        .read(|r| MergeProposals(r).pending("default"))
        .unwrap();
    assert!(
        pending.is_empty(),
        "all open proposals cleared: {pending:?}"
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

    // 2. Expiry wait deadlines applied cleanly, receipts preserved, unrelated decisions untouched.
    let open_dec = store
        .read(|r| DecisionRows(r).get("dec_open"))
        .unwrap()
        .expect("dec_open must NOT be deleted");
    assert_eq!(open_dec.status, DecisionStatus::Open);
    assert_eq!(open_dec.wait.started_at.0, created);
    assert_eq!(open_dec.wait.deadline.0, created);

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
    for expected_due in ["dec_open", "dec_orphan"] {
        assert!(
            due.iter().any(|d| d.id == expected_due),
            "{expected_due} must appear in due_decisions"
        );
    }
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

    // 4. `rule:email_prefix` deterministic cleanup on `"me"` + audit entries.
    store
        .read(|r| {
            let detached = Accounts(r).get("acc_detach")?.expect("acc_detach");
            assert_eq!(detached.party_id, "ct_detach_acc_detach");
            assert!(!detached.verified);
            assert_eq!(detached.source, "rule:email_prefix");
            assert_eq!(detached.revision, 2);
            let detached_bad_alias = Accounts(r)
                .get("acc_detach_bad_alias")?
                .expect("acc_detach_bad_alias");
            assert_eq!(
                detached_bad_alias.party_id,
                "ct_detach_acc_detach_bad_alias"
            );
            assert!(!detached_bad_alias.verified);

            let new_party = r
                .contacts()
                .party("ct_detach_acc_detach")?
                .expect("detached party created");
            assert_eq!(new_party.contact_kind.as_deref(), Some("unconfirmed"));
            assert_eq!(new_party.name, "Lee Impostor");
            assert_eq!(new_party.user_id, None);
            assert_eq!(new_party.source, "identify");
            assert_eq!(new_party.source_ref.as_deref(), Some("acc_detach"));

            for kept_me in [
                "acc_keep_conn",
                "acc_keep_email",
                "acc_keep_alias",
                "acc_keep_me_src",
            ] {
                let acc = Accounts(r).get(kept_me)?.expect(kept_me);
                assert_eq!(acc.party_id, "p_me", "{kept_me} must stay on p_me");
                assert!(acc.verified, "{kept_me} must stay verified");
            }
            let kept_other = Accounts(r).get("acc_keep_other")?.expect("acc_keep_other");
            assert_eq!(kept_other.party_id, "p_from");
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // 5. Historical records across all 4 tables follow the detached contact while `"me"` stays intact.
    let c = Connection::open(&path).unwrap();
    let party_of = |sql: &str| -> String { c.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(
        party_of("SELECT from_party_id FROM mail_messages WHERE id = 'mm_detach'"),
        "ct_detach_acc_detach"
    );
    assert_eq!(
        party_of("SELECT from_party_id FROM mail_messages WHERE id = 'mm_keep_me'"),
        "p_me"
    );
    assert_eq!(
        party_of("SELECT from_party_id FROM mail_messages WHERE id = 'mm_keep_conn'"),
        "p_me"
    );
    assert_eq!(
        party_of("SELECT actor_party_id FROM ext_events WHERE id = 'ev_detach'"),
        "ct_detach_acc_detach"
    );
    assert_eq!(
        party_of("SELECT actor_party_id FROM ext_events WHERE id = 'ev_keep_me'"),
        "p_me"
    );
    assert_eq!(
        party_of("SELECT sender_party_id FROM chan_messages WHERE id = 'cm_detach'"),
        "ct_detach_acc_detach"
    );
    assert_eq!(
        party_of("SELECT sender_party_id FROM chan_messages WHERE id = 'cm_keep_me'"),
        "p_me"
    );
    assert_eq!(
        party_of(
            "SELECT sender_party_id FROM chan_trigger_receipts WHERE message_id = 'cm_detach'"
        ),
        "ct_detach_acc_detach"
    );
    assert_eq!(
        party_of(
            "SELECT sender_party_id FROM chan_trigger_receipts WHERE message_id = 'cm_keep_me'"
        ),
        "p_me"
    );
    let audit_count: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM audit WHERE action = 'account.detach_from_self'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(audit_count, 2);

    // 6. Re-running 183.sql SQL directly is strictly idempotent (zero revision bump or duplicate rows).
    let sql_183 = db::MIGRATIONS[before];
    c.execute_batch(sql_183).unwrap();
    let audit_after: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM audit WHERE action = 'account.detach_from_self'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        audit_after, 2,
        "idempotent rerun must not duplicate audit rows"
    );
    store
        .read(|r| {
            assert!(MergeProposals(r).rejected("default", "p_rej", "p_me")?);
            let detached = Accounts(r).get("acc_detach")?.unwrap();
            assert_eq!(detached.party_id, "ct_detach_acc_detach");
            assert_eq!(
                detached.revision, 2,
                "idempotent rerun must not mutate row again"
            );
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}
