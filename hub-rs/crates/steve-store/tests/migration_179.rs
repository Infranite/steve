//! 179: drop pre-typed / removed / card-less open merge proposals, expire their linked open
//! `party_merge` decisions via normal wait-deadline sweep, clear `undo` on closed `party_merge`
//! decisions, and detach unverified `rule:email_prefix` accounts attached onto `"me"` parties.

use rusqlite::{Connection, params};
use steve_store::{Accounts, DecisionRows, MergeProposals, NoPublisher, Store, db, wait_repo};
use steve_types::DecisionStatus;

#[test]
fn migration_179_cleans_legacy_proposals_and_detaches_unverified_me_prefix_accounts() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("DELETE FROM merge_proposals"))
        .expect("179.sql migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_179.sqlite3");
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
                     ('p_from_me_domain','default','contact','FromMeDom','[]','[]',NULL,'workspace','steve',1,1,'active'),
                     ('p_from_same_name','default','contact','FromSameName','[]','[]',NULL,'workspace','steve',1,1,'active'),
                     ('p_from_no_cards','default','contact','FromNoCards','[]','[]',NULL,'workspace','steve',1,1,'active'),
                     ('p_from_typed','default','contact','Lee','[]','[]',NULL,'workspace','steve',1,1,'active'),
                     ('p_rej','default','contact','Rej','[]','[]',NULL,'workspace','steve',1,1,'active'),
                     ('p_me_bad_alias','default','contact','BadAlias','not-json','[\"me\"]','usr_me_bad','workspace','steve',1,1,'active'),
                     ('p_me','default','contact','Lee','[\"lee.alias@corp.example\"]','[\"me\"]','usr_me','workspace','steve',1,1,'active');",
        )
        .unwrap();

        // 1. Pre-typed open party_merge decision (`question_template IS NULL`) + receipt (ON DELETE CASCADE).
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

        // 2. Open pre-typed orphan party_merge decision (proposal row already absent).
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_orphan','default','propose','party_merge','mp_gone','Old orphan','old draft','[\"merge\",\"not_same\"]','open','steve',?1,'owner',?1,?2,'close')",
            params![created, future_deadline],
        )
        .unwrap();

        // 3. Removed `me_name_and_domain`, ambiguous `same_name_same_org`, and card-less open decisions.
        let expired_templates = [
            (
                "dec_me_domain",
                "mp_me_domain",
                "p_from_me_domain",
                r#"{"code":"party_merge","handle":"x@corp.example","into_name":"Lee","reason":{"code":"me_name_and_domain","name":"Lee","domain":"corp.example","me_name":"Lee"}}"#,
                r#"{"code":"me_name_and_domain","name":"Lee","domain":"corp.example","me_name":"Lee"}"#,
            ),
            (
                "dec_same_name",
                "mp_same_name",
                "p_from_same_name",
                r#"{"code":"party_merge","handle":"s@acme.example","into_name":"Sam","reason":{"code":"same_name_same_org","display_name":"Sam","org_name":"Acme","contact_name":"Sam"},"from":{"party_id":"p_from_same_name","name":"Sam"},"into":{"party_id":"p_me","name":"Sam"}}"#,
                r#"{"code":"same_name_same_org","display_name":"Sam","org_name":"Acme","contact_name":"Sam"}"#,
            ),
            (
                "dec_no_cards",
                "mp_no_cards",
                "p_from_no_cards",
                r#"{"code":"party_merge","handle":"a@example.com","into_name":"A","reason":{"code":"external_handle_match","name":"A"}}"#,
                r#"{"code":"external_handle_match","name":"A"}"#,
            ),
        ];
        for (did, mid, from_id, tmpl, reason) in expired_templates {
            c.execute(
                "INSERT INTO decisions
                 (id,workspace_id,kind,subject_type,subject_id,question,question_template,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
                 VALUES(?1,'default','propose','party_merge',?2,'',?3,'','[\"merge\",\"not_same\"]','open','steve',?4,'owner',?4,?5,'close')",
                params![did, mid, tmpl, created, future_deadline],
            )
            .unwrap();
            c.execute(
                "INSERT INTO merge_proposals
                 (id,workspace_id,from_id,into_id,account_id,reason,confidence,decision_id,status,created)
                 VALUES(?1,'default',?2,'p_me','acc_1',?3,0.6,?4,'open',?5)",
                params![mid, from_id, reason, did, created],
            )
            .unwrap();
        }

        // 4. Valid open typed unique-ID `party_merge` decision + proposal WITH `from`/`into` cards: must survive.
        let valid_tmpl = r#"{"code":"party_merge","handle":"lee@verified.example","into_name":"Lee","reason":{"code":"me_email","email":"lee@verified.example","me_name":"Lee"},"from":{"party_id":"p_from_typed","name":"Lee"},"into":{"party_id":"p_me","name":"Lee"}}"#;
        let valid_reason = r#"{"code":"me_email","email":"lee@verified.example","me_name":"Lee"}"#;
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,question_template,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_typed','default','propose','party_merge','mp_typed','',?1,'','[\"merge\",\"not_same\"]','open','steve',?2,'owner',?2,?3,'close')",
            params![valid_tmpl, created, future_deadline],
        )
        .unwrap();
        c.execute(
            "INSERT INTO merge_proposals
             (id,workspace_id,from_id,into_id,account_id,reason,confidence,decision_id,status,created)
             VALUES('mp_typed','default','p_from_typed','p_me','acc_1',?1,0.6,'dec_typed','open',?2)",
            params![valid_reason, created],
        )
        .unwrap();

        // 5. Unrelated open decision must not be touched.
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_other','default','ask','item','ST-1','Keep me','','[]','open','steve',?1,'owner',?1,?2,'close')",
            params![created, future_deadline],
        )
        .unwrap();

        // 6. Closed party_merge decision with active undo state: undo must be cleared; rejected proposal kept.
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

        // 7. Accounts for rule:email_prefix deterministic cleanup on `"me"`.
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
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    // 1. Legacy/removed/card-less open proposals dropped; valid unique-ID carded proposal preserved;
    //    rejected legacy proposal retained without decoding reason.
    let pending = store
        .read(|r| MergeProposals(r).pending("default"))
        .unwrap();
    assert_eq!(pending.len(), 1, "only mp_typed must survive: {pending:?}");
    assert_eq!(pending[0].id, "mp_typed");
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

    // 2. Expiry wait deadlines applied cleanly, receipts preserved, valid carded & other decisions untouched.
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
    for expected_due in [
        "dec_open",
        "dec_orphan",
        "dec_me_domain",
        "dec_same_name",
        "dec_no_cards",
    ] {
        assert!(
            due.iter().any(|d| d.id == expected_due),
            "{expected_due} must appear in due_decisions"
        );
    }
    assert!(
        !due.iter().any(|d| d.id == "dec_typed"),
        "valid carded party_merge decision must keep its future deadline"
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

    // 4. `rule:email_prefix` deterministic cleanup on `"me"`.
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

    // 5. Re-running 179.sql SQL directly is strictly idempotent (zero revision bump or duplicate rows).
    let sql_179 = db::MIGRATIONS[before];
    let c = Connection::open(&path).unwrap();
    c.execute_batch(sql_179).unwrap();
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
