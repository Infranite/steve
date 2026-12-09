//! 199: add `'owner_reattributed'` to `memory_entries.origin_class` while preserving existing
//! `memory_entries`, `memory_evidence`, `observations`, and `memory_revisions` rows and foreign keys.

use rusqlite::Connection;
use steve_store::knowledge::{EntryStatus, OriginClass};
use steve_store::testkit::SqliteFixtures;
use steve_store::{Contacts, NewParty, NoPublisher, PartyPatch, Store, UserRows, db};

#[test]
fn migration_199_allows_owner_reattributed_and_preserves_memory_fk_children() {
    let pos = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("'owner_reattributed'"))
        .expect("199.sql registered");
    assert_eq!(pos, 198, "199.sql must immediately follow 198.sql");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_199.sqlite3");
    db::testkit::migrate_to(&path, pos).unwrap();

    let (pre_cols, pre_triggers) = {
        let c = Connection::open(&path).unwrap();
        let cols: Vec<(String, String, i64, Option<String>, i64)> = c
            .prepare("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('memory_entries') ORDER BY cid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let triggers: Vec<(String, String)> = c
            .prepare("SELECT name, sql FROM sqlite_master WHERE type='trigger' AND tbl_name='memory_entries' ORDER BY name")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO users(id,workspace_id,subject,name,role,created)
               VALUES
                 ('usr_1','default','sub_1','Owner One','owner',1),
                 ('usr_2','default','sub_2','Owner Two','member',1),
                 ('usr_3','default','sub_3','User Three','member',1),
                 ('usr_4','default','sub_4','User Four','member',1),
                 ('usr_5','default','sub_5','User Five','member',1),
                 ('usr_6','default','sub_6','User Six','member',1),
                 ('usr_7','default','sub_7','User Seven','member',1),
                 ('usr_8','default','sub_8','User Eight','member',1);
             INSERT INTO kb_sources(id,workspace_id,kind,name,config,visibility,level,role,write_mode,created_by,created,updated)
               VALUES('ks_1','default','folder','Context','{}','private','reasoning','memory','direct_write','usr_1',1,1);
             INSERT INTO kb_docs(id,workspace_id,source_id,ref,title,mime,size,sha256,chunks,status,created_by,created,updated,indexed)
               VALUES('kd_1','default','ks_1','me.md','Personal Context','text/markdown',10,'sha',1,'active','usr_1',1,1,1);
             INSERT INTO memory_entries(id,workspace_id,source_id,doc_id,rel_path,block_anchor,content_sha256,kind,subject_type,subject_id,confidence_tier,origin_class,source_tier,created_by,created_at,updated_at)
               VALUES('me_1','default','ks_1','kd_1','me.md','b1','sha_1','fact','me','me','verified','owner_explicit',1,'usr_1',1,1);
             INSERT INTO memory_evidence(id,workspace_id,entry_id,origin_kind,origin_id,origin_label,episode_key,source_tier,created_at)
               VALUES('mev_1','default','me_1','session','ses_1','Session 1','ep_1',1,1);
             INSERT INTO observations(id,workspace_id,kind,target_rel_path,proposed_text,content_sha256,origin_class,source_tier,promoted_entry_id,created_by,created_at,updated_at,expires_at)
               VALUES('obs_1','default','fact','me.md','Obs text','sha_obs','implicit_pattern',2,'me_1','usr_1',1,1,999);
             INSERT INTO memory_revisions(id,workspace_id,source_id,rel_path,entry_id,op,write_mode,status,created_at)
               VALUES('mrv_1','default','ks_1','me.md','me_1','add','direct_write','applied',1);
             INSERT INTO parties(id,workspace_id,type,name,rels,user_id,source,status,created,updated,created_by)
               VALUES
                 ('pt_me_rel','default','contact','Me Rel','[\"me\"]','usr_1','manual','active',1,1,'usr_1'),
                 ('pt_me_aud','default','contact','Me Aud','[]','usr_2','manual','active',1,1,'usr_2'),
                 ('pt_unver','default','contact','Unverified','[]','usr_3','manual','active',1,1,'usr_3'),
                 ('pt_bad','default','contact','Bad Rels','{bad','usr_4','manual','active',1,1,'usr_4'),
                 ('pt_obj_rels','default','contact','Obj Rels','{\"k\":\"me\"}','usr_5','manual','active',1,1,'usr_5'),
                 ('pt_str_rels','default','contact','Str Rels','\"me\"','usr_6','manual','active',1,1,'usr_6'),
                 ('pt_org','default','org','Org Me','[\"me\"]','usr_7','manual','active',1,1,'usr_7'),
                 ('pt_inactive','default','contact','Merged Me','[\"me\"]','usr_8','manual','merged',1,1,'usr_8'),
                 ('pt_other','default','contact','Other','[]',NULL,'manual','active',1,1,'usr_1');
             INSERT INTO audit(workspace_id,ts,actor,action,target,detail)
               VALUES('default',1,'usr_2','party.create','pt_me_aud','{\"me\":true}');
             INSERT INTO decisions(id,workspace_id,kind,subject_type,subject_id,question,status,result,requested_by,created,resolved)
               VALUES
                 ('dec_rel','default','propose','party_merge','mp_rel','Merge?','resolved','{\"choice\":\"merge\",\"merge_id\":\"mg_rel_approved\"}','usr_1',1,2),
                 ('dec_aud','default','propose','party_merge','mp_aud','Merge?','resolved','{\"choice\":\"merge\",\"merge_id\":\"mg_aud_approved\"}','usr_2',1,2),
                 ('dec_open','default','propose','party_merge','mp_open','Merge?','open','{\"choice\":\"merge\",\"merge_id\":\"mg_rel_open_dec\"}','usr_1',1,NULL),
                 ('dec_rej','default','propose','party_merge','mp_rej','Merge?','resolved','{\"choice\":\"not_same\",\"merge_id\":\"mg_rel_rej_dec\"}','usr_1',1,2),
                 ('dec_obj','default','propose','party_merge','mp_obj','Merge?','resolved','{\"choice\":\"merge\",\"merge_id\":\"mg_obj_rels\"}','usr_5',1,2),
                 ('dec_str','default','propose','party_merge','mp_str','Merge?','resolved','{\"choice\":\"merge\",\"merge_id\":\"mg_str_rels\"}','usr_6',1,2),
                 ('dec_org','default','propose','party_merge','mp_org','Merge?','resolved','{\"choice\":\"merge\",\"merge_id\":\"mg_org_type\"}','usr_7',1,2),
                 ('dec_ina','default','propose','party_merge','mp_ina','Merge?','resolved','{\"choice\":\"merge\",\"merge_id\":\"mg_inactive_tgt\"}','usr_8',1,2),
                 ('dec_unv','default','propose','party_merge','mp_unv','Merge?','resolved','{\"choice\":\"merge\",\"merge_id\":\"mg_unv\"}','usr_3',1,2),
                 ('dec_bad','default','propose','party_merge','mp_bad','Merge?','resolved','{\"choice\":\"merge\",\"merge_id\":\"mg_bad\"}','usr_4',1,2),
                 ('dec_exp','default','propose','party_merge','mp_exp','Merge?','resolved','{\"choice\":\"merge\",\"merge_id\":\"mg_exp_false\"}','usr_1',1,2);
             INSERT INTO merges(id,workspace_id,from_id,into_id,moved,actor,created,split)
               VALUES
                 ('mg_rel_approved','default','pt_src_1','pt_me_rel','{\"attrs\":[]}','usr_1',1,NULL),
                 ('mg_aud_approved','default','pt_src_2','pt_me_aud','{\"attrs\":[]}','usr_2',1,NULL),
                 ('mg_rel_no_dec','default','pt_src_3','pt_me_rel','{\"attrs\":[]}','usr_1',1,NULL),
                 ('mg_rel_open_dec','default','pt_src_4','pt_me_rel','{\"attrs\":[]}','usr_1',1,NULL),
                 ('mg_rel_rej_dec','default','pt_src_5','pt_me_rel','{\"attrs\":[]}','usr_1',1,NULL),
                 ('mg_obj_rels','default','pt_src_6','pt_obj_rels','{\"attrs\":[]}','usr_5',1,NULL),
                 ('mg_str_rels','default','pt_src_7','pt_str_rels','{\"attrs\":[]}','usr_6',1,NULL),
                 ('mg_org_type','default','pt_src_8','pt_org','{\"attrs\":[]}','usr_7',1,NULL),
                 ('mg_inactive_tgt','default','pt_src_9','pt_inactive','{\"attrs\":[]}','usr_8',1,NULL),
                 ('mg_unv','default','pt_src_10','pt_unver','{\"attrs\":[]}','usr_3',1,NULL),
                 ('mg_bad','default','pt_src_11','pt_bad','{\"attrs\":[]}','usr_4',1,NULL),
                 ('mg_oth','default','pt_src_12','pt_other','{\"attrs\":[]}','usr_1',1,NULL),
                 ('mg_num_0','default','pt_src_13','pt_other','{\"attrs\":[],\"confirmed\":0}','usr_1',1,NULL),
                 ('mg_num_1','default','pt_src_14','pt_me_rel','{\"attrs\":[],\"confirmed\":1}','usr_1',1,NULL),
                 ('mg_str_true','default','pt_src_15','pt_me_rel','{\"attrs\":[],\"confirmed\":\"true\"}','usr_1',1,NULL),
                 ('mg_arr_conf','default','pt_src_16','pt_other','{\"attrs\":[],\"confirmed\":[true]}','usr_1',1,NULL),
                 ('mg_null_conf','default','pt_src_17','pt_other','{\"attrs\":[],\"confirmed\":null}','usr_1',1,NULL),
                 ('mg_exp_false','default','pt_src_18','pt_me_rel','{\"attrs\":[],\"confirmed\":false}','usr_1',1,NULL),
                 ('mg_exp_true','default','pt_src_19','pt_other','{\"attrs\":[],\"confirmed\":true}','usr_1',1,NULL),
                 ('mg_malformed','default','pt_src_20','pt_other','not-valid-json','usr_1',1,NULL),
                 ('mg_non_obj','default','pt_src_21','pt_other','[1,2,3]','usr_1',1,NULL);",
        )
        .unwrap();
        (cols, triggers)
    };

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
    assert_eq!(OriginClass::OwnerReattributed.code(), "owner_reattributed");
    assert_eq!(
        OriginClass::parse("owner_reattributed"),
        Some(OriginClass::OwnerReattributed)
    );

    store
        .fixture_write(|c| {
            assert_eq!(
                c.query_row("SELECT count(*) FROM memory_evidence WHERE id='mev_1' AND entry_id='me_1'", [], |r| r.get::<_, i64>(0))?,
                1
            );
            assert_eq!(
                c.query_row("SELECT promoted_entry_id FROM observations WHERE id='obs_1'", [], |r| r.get::<_, Option<String>>(0))?,
                Some("me_1".to_string())
            );
            assert_eq!(
                c.query_row("SELECT entry_id FROM memory_revisions WHERE id='mrv_1'", [], |r| r.get::<_, Option<String>>(0))?,
                Some("me_1".to_string())
            );
            // Accepts 'owner_reattributed' and rejects unknown values.
            c.execute(
                "INSERT INTO memory_entries(id,workspace_id,source_id,doc_id,rel_path,block_anchor,content_sha256,kind,subject_type,subject_id,confidence_tier,origin_class,source_tier,created_by,created_at,updated_at)
                 VALUES('me_2','default','ks_1','kd_1','me.md','b2','sha_2','fact','me','me','provisional','owner_reattributed',1,'usr_1',2,2)",
                [],
            )?;
            let bad = c.execute(
                "INSERT INTO memory_entries(id,workspace_id,source_id,doc_id,rel_path,block_anchor,content_sha256,kind,subject_type,subject_id,confidence_tier,origin_class,source_tier,created_by,created_at,updated_at)
                 VALUES('me_bad','default','ks_1','kd_1','me.md','b3','sha_3','fact','me','me','provisional','invalid_origin',1,'usr_1',3,3)",
                [],
            );
            assert!(bad.is_err());
            let post_cols: Vec<(String, String, i64, Option<String>, i64)> = c
                .prepare("SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('memory_entries') ORDER BY cid")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                .collect::<Result<_, _>>()?;
            assert_eq!(post_cols, pre_cols, "memory_entries columns must match 198.sql exactly");
            let post_triggers: Vec<(String, String)> = c
                .prepare("SELECT name, sql FROM sqlite_master WHERE type='trigger' AND tbl_name='memory_entries' ORDER BY name")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            assert_eq!(post_triggers, pre_triggers, "memory_entries triggers must match 198.sql exactly");
            let fk_issues: i64 =
                c.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(fk_issues, 0, "foreign_key_check must be clean after 199.sql");
            for (mg_id, expected) in [
                ("mg_rel_approved", "true"),
                ("mg_aud_approved", "true"),
                ("mg_rel_no_dec", "false"),
                ("mg_rel_open_dec", "false"),
                ("mg_rel_rej_dec", "false"),
                ("mg_obj_rels", "false"),
                ("mg_str_rels", "false"),
                ("mg_org_type", "false"),
                ("mg_inactive_tgt", "false"),
                ("mg_unv", "false"),
                ("mg_bad", "false"),
                ("mg_oth", "false"),
                ("mg_num_0", "false"),
                ("mg_num_1", "false"),
                ("mg_str_true", "false"),
                ("mg_arr_conf", "false"),
                ("mg_null_conf", "false"),
                ("mg_exp_false", "false"),
                ("mg_exp_true", "true"),
            ] {
                let kind: String = c.query_row(
                    "SELECT json_type(moved, '$.confirmed') FROM merges WHERE id = ?1",
                    [mg_id],
                    |r| r.get(0),
                )?;
                assert_eq!(kind, expected, "merges.moved.confirmed backfill for {mg_id}");
            }
            for (mg_id, raw_expected) in [
                ("mg_malformed", "not-valid-json"),
                ("mg_non_obj", "[1,2,3]"),
            ] {
                let raw: String = c.query_row(
                    "SELECT moved FROM merges WHERE id = ?1",
                    [mg_id],
                    |r| r.get(0),
                )?;
                assert_eq!(raw, raw_expected, "malformed moved must stay untouched for {mg_id}");
            }
            let mut idx_stmt = c.prepare(
                "SELECT name FROM sqlite_master WHERE type='index' AND tbl_name='memory_entries' AND sql IS NOT NULL ORDER BY name",
            )?;
            let indexes: Vec<String> = idx_stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            assert_eq!(
                indexes,
                vec![
                    "memory_entries_sha",
                    "memory_entries_source_path",
                    "memory_entries_subject",
                    "memory_entries_ws_status",
                ]
            );
            let row = store_read_status(c, "me_2")?;
            assert_eq!(row, ("owner_reattributed".into(), EntryStatus::Active.code().into()));
            Ok(())
        })
        .unwrap();
}

fn store_read_status(c: &Connection, id: &str) -> rusqlite::Result<(String, String)> {
    c.query_row(
        "SELECT origin_class, status FROM memory_entries WHERE id = ?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
}

#[test]
fn user_party_and_canonical_party_id_enforce_active_determinism_and_hop_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("steve.sqlite3"), NoPublisher).unwrap();
    store.ensure_workspace().unwrap();
    store
        .write(|tx| {
            steve_store::Workspaces(tx).insert("ws2", "Second", 2)?;
            UserRows(tx).insert("u1", "default", "u1", "Owner", "owner", 1)?;

            // Merged party still carrying `user_id` must NOT be returned by `user_party`.
            let p_merged = Contacts::new(tx).insert(
                "default",
                &NewParty {
                    user_id: Some("u1".into()),
                    rels: vec!["me".into()],
                    ..NewParty::new("contact", "Merged Self", "u1")
                },
            )?;
            Contacts::new(tx).update(
                &p_merged.id,
                &PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            assert_eq!(Contacts::new(tx).user_party("default", "u1")?, None);

            let p_active = Contacts::new(tx).insert(
                "ws2",
                &NewParty {
                    user_id: Some("u1".into()),
                    rels: vec!["me".into()],
                    ..NewParty::new("contact", "Active Owner", "u1")
                },
            )?;
            assert_eq!(
                Contacts::new(tx).user_party("ws2", "u1")?.as_deref(),
                Some(p_active.id.as_str())
            );
            assert!(!Contacts::new(tx).has_me_create_audit("ws2", &p_active.id)?);
            tx.audit(
                "ws2",
                "u1",
                "party.create",
                &p_active.id,
                &serde_json::json!({ "type": "contact", "me": true }),
            )?;
            assert!(Contacts::new(tx).has_me_create_audit("ws2", &p_active.id)?);

            // Cross-workspace intermediate hop A(ws1) -> B(ws2) -> C(ws1) stops at A.
            let a = Contacts::new(tx).insert("default", &NewParty::new("contact", "A", "u1"))?;
            let b = Contacts::new(tx).insert("ws2", &NewParty::new("contact", "B", "u1"))?;
            let c = Contacts::new(tx).insert("default", &NewParty::new("contact", "C", "u1"))?;
            let mut cs = Contacts::new(tx);
            cs.update(
                &a.id,
                &PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            cs.set_merged_into(&a.id, Some(&b.id))?;
            cs.update(
                &b.id,
                &PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            cs.set_merged_into(&b.id, Some(&c.id))?;
            assert_eq!(cs.canonical_party_id("default", &a.id)?, a.id);

            // Cycle A -> B -> A terminates without infinite loop.
            let x = cs.insert("default", &NewParty::new("contact", "X", "u1"))?;
            let y = cs.insert("default", &NewParty::new("contact", "Y", "u1"))?;
            cs.update(
                &x.id,
                &PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            cs.set_merged_into(&x.id, Some(&y.id))?;
            cs.update(
                &y.id,
                &PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            cs.set_merged_into(&y.id, Some(&x.id))?;
            assert_eq!(cs.canonical_party_id("default", &x.id)?, y.id);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}

#[test]
fn upgrade_read_only_checklist_sql_queries_match_four_buckets() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("steve_checklist.sqlite3"), NoPublisher).unwrap();
    store.ensure_workspace().unwrap();
    store
        .fixture_write(|c| {
            c.execute_batch(
                "INSERT INTO workspaces(id,name,created)
                   VALUES ('ws_129','WS 129',15),
                          ('ws_bad','WS Bad',16);
                 INSERT INTO users(id,workspace_id,subject,name,role,created)
                   VALUES ('usr_owner','default','sub_owner','Demo Owner','owner',10),
                          ('usr_co','default','sub_co','Co Owner','owner',20),
                          ('usr_mem','default','sub_mem','Member One','member',30),
                          ('usr_org','default','sub_org','Org User','member',35),
                          ('usr_129','ws_129','sub_129','Backfill Owner','owner',15),
                          ('usr_bad','ws_bad','sub_bad','Corrupt Rels Owner','owner',16),
                          ('usr_obj','ws_bad','sub_obj','Obj Rels User','member',17);
                 INSERT INTO workspace_members(workspace_id,user_id,role,created)
                   VALUES ('default','usr_owner','owner',10),
                          ('default','usr_co','owner',20),
                          ('default','usr_mem','member',30),
                          ('ws_129','usr_129','owner',15),
                          ('ws_bad','usr_bad','owner',16);
                 INSERT INTO parties(id,workspace_id,type,name,rels,user_id,status,merged_into,source,created_by,created,updated)
                   VALUES ('ct_me','default','contact','Demo Owner','[\"me\"]','usr_owner','active',NULL,'manual','usr_owner',10,10),
                          ('ct_129','ws_129','contact','Backfill Owner','[]','usr_129','active',NULL,'directory','migrate_129',15,15),
                          ('ct_bad_json','ws_bad','contact','Corrupt Rels','{bad','usr_bad','active',NULL,'manual','usr_bad',16,16),
                          ('ct_obj_rels','ws_bad','contact','Obj Rels','{\"k\":\"me\"}','usr_obj','active',NULL,'manual','usr_obj',17,17),
                          ('ct_org_me','default','org','Org Not Contact','[\"me\"]','usr_org','active',NULL,'manual','usr_org',18,18),
                          ('ct_co','default','contact','Co Owner','[\"me\"]','usr_co','active',NULL,'manual','usr_co',20,20),
                          ('ct_mem','default','contact','Member One','[\"me\"]','usr_mem','active',NULL,'manual','usr_mem',30,30),
                          ('ct_merged','default','contact','Old Twin','[]',NULL,'merged','ct_me','manual','usr_owner',25,25),
                          ('ct_cyc_a','default','contact','Cycle A','[]',NULL,'merged','ct_cyc_b','manual','usr_owner',28,28),
                          ('ct_cyc_b','default','contact','Cycle B','[]',NULL,'merged','ct_cyc_a','manual','usr_owner',29,29);
                 INSERT INTO merges(id,workspace_id,from_id,into_id,moved,actor,created,split)
                   VALUES ('mg_1','default','ct_merged','ct_me','{\"confirmed\":true}','usr_owner',26,NULL),
                          ('mg_wrong_into','default','ct_merged','ct_co','{\"confirmed\":false}','usr_owner',27,NULL);
                 INSERT INTO kb_sources(id,workspace_id,kind,name,config,visibility,level,role,write_mode,paused,created_by,created,updated)
                   VALUES ('ks_1','default','folder','Context','{\"path\":\"/tmp/context\"}','private','reasoning','memory','direct_write',0,'usr_owner',10,10),
                          ('ks_paused','default','folder','Paused','{\"path\":\"/tmp/paused\"}','private','reasoning','memory','direct_write',1,'usr_owner',11,11),
                          ('ks_non_mem','default','folder','Docs','{\"path\":\"/tmp/docs\"}','private','reasoning','knowledge','direct_write',0,'usr_owner',12,12),
                          ('ks_no_path','default','folder','NoPath','{}','private','reasoning','memory','direct_write',0,'usr_owner',13,13),
                          ('ks_129','ws_129','folder','Context','{\"path\":\"/tmp/context_129\"}','private','reasoning','memory','direct_write',0,'usr_129',15,15);
                 INSERT INTO memory_entries(id,workspace_id,source_id,doc_id,rel_path,block_anchor,content_sha256,kind,subject_type,subject_id,confidence_tier,origin_class,source_tier,created_by,created_at,updated_at)
                   VALUES ('me_m1','default','ks_1',NULL,'people/ct_merged.md','a1','s1','fact','party','ct_merged','provisional','implicit_pattern',2,'usr_owner',1,1),
                          ('me_m1_paused','default','ks_paused',NULL,'people/ct_merged.md','a1p','s1p','fact','party','ct_merged','provisional','implicit_pattern',2,'usr_owner',1,1),
                          ('me_m1_ref','default','ks_non_mem',NULL,'people/ct_merged.md','a1r','s1r','fact','party','ct_merged','provisional','implicit_pattern',2,'usr_owner',1,1),
                          ('me_m1_nopath','default','ks_no_path',NULL,'people/ct_merged.md','a1n','s1n','fact','party','ct_merged','provisional','implicit_pattern',2,'usr_owner',1,1),
                          ('me_cyc','default','ks_1',NULL,'people/ct_cyc_a.md','ac','sc','fact','party','ct_cyc_a','provisional','implicit_pattern',2,'usr_owner',1,1),
                          ('me_m2','default','ks_1',NULL,'people/ct_me.md','a2','s2','fact','party','ct_me','verified','owner_explicit',1,'usr_owner',1,1),
                          ('me_m3','ws_129','ks_129',NULL,'people/ct_129.md','a3','s3','fact','party','ct_129','provisional','external_entity',3,'usr_129',1,1),
                          ('me_m4','default','ks_1',NULL,'people/ct_co.md','a4','s4','fact','party','ct_co','verified','owner_explicit',1,'usr_co',1,1);
                 INSERT INTO observations(id,workspace_id,kind,subject_type,subject_id,target_rel_path,proposed_text,content_sha256,origin_class,source_tier,status,created_by,created_at,updated_at,expires_at)
                   VALUES ('obs_m1','default','fact','party','ct_merged','people/ct_merged.md','Obs merged','o1','implicit_pattern',2,'pending','usr_owner',1,1,999),
                          ('obs_m2','default','fact','party','ct_me','people/ct_me.md','Obs me','o2','implicit_pattern',2,'pending','usr_owner',1,1,999),
                          ('obs_m3','ws_129','fact','party','ct_129','people/ct_129.md','Obs 129','o3','implicit_pattern',2,'pending','usr_129',1,1,999),
                          ('obs_m4','default','fact','party','ct_co','people/ct_co.md','Obs co','o4','implicit_pattern',2,'pending','usr_co',1,1,999);
                 INSERT INTO rejected_patterns(id,workspace_id,subject_type,subject_id,content_sha256,simhash,bigram_fingerprint,reason,created_by,created_at)
                   VALUES ('rej_m1','default','party','ct_merged','r1',1,'','owner_deleted','usr_owner',1),
                          ('rej_m2','default','party','ct_me','r2',2,'','owner_deleted','usr_owner',1),
                          ('rej_m3','ws_129','party','ct_129','r3',3,'','owner_deleted','usr_129',1),
                          ('rej_m4','default','party','ct_co','r4',4,'','owner_deleted','usr_co',1);",
            )?;

            // Bucket 1: merged parties retaining active entries (in unpaused memory folder sources),
            // pending observations, or tombstones, with canonical target resolution and matching merge metadata.
            let q1 = "WITH RECURSIVE primary_owner AS (
                          SELECT workspace_id, user_id
                          FROM (
                              SELECT workspace_id, user_id,
                                     ROW_NUMBER() OVER (PARTITION BY workspace_id ORDER BY created ASC, user_id ASC) AS rn
                              FROM workspace_members WHERE role = 'owner'
                          ) WHERE rn = 1
                      ),
                      verified_primary_me AS (
                          SELECT workspace_id, id AS party_id
                          FROM (
                              SELECT p.workspace_id, p.id,
                                     ROW_NUMBER() OVER (PARTITION BY p.workspace_id ORDER BY p.created ASC, p.id ASC) AS rn
                              FROM parties p
                              JOIN primary_owner po ON po.workspace_id = p.workspace_id AND po.user_id = p.user_id
                              WHERE p.type = 'contact' AND p.status = 'active' AND p.user_id IS NOT NULL
                                AND (
                                    (CASE WHEN json_valid(p.rels) = 1 AND json_type(p.rels) = 'array'
                                          THEN (SELECT EXISTS(SELECT 1 FROM json_each(p.rels) r WHERE r.type = 'text' AND r.value = 'me'))
                                          ELSE 0 END) = 1
                                    OR EXISTS (
                                        SELECT 1 FROM audit a
                                        WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create'
                                          AND a.target = p.id AND json_valid(a.detail) = 1
                                          AND json_type(a.detail) = 'object' AND json_type(a.detail, '$.me') = 'true'
                                    )
                                )
                          ) WHERE rn = 1
                      ),
                      chain(workspace_id, start_id, cur_id, cur_status, next_id, depth, visited) AS (
                          SELECT p.workspace_id, p.id, p.id, p.status, p.merged_into, 0, ',' || p.id || ','
                          FROM parties p
                          WHERE p.status = 'merged' AND p.merged_into IS NOT NULL AND p.merged_into != p.id
                          UNION ALL
                          SELECT c.workspace_id, c.start_id, nxt.id, nxt.status, nxt.merged_into, c.depth + 1, c.visited || nxt.id || ','
                          FROM chain c
                          JOIN parties nxt ON nxt.workspace_id = c.workspace_id AND nxt.id = c.next_id
                          WHERE c.cur_status = 'merged' AND c.next_id IS NOT NULL
                            AND c.depth < 32 AND instr(c.visited, ',' || nxt.id || ',') = 0
                      ),
                      canonical AS (
                          SELECT workspace_id, start_id, cur_id AS canonical_party_id
                          FROM (
                              SELECT workspace_id, start_id, cur_id,
                                     ROW_NUMBER() OVER (PARTITION BY workspace_id, start_id ORDER BY depth DESC) AS rn
                              FROM chain
                              WHERE cur_status != 'merged'
                          ) WHERE rn = 1
                      )
                      SELECT 'memory_entry' AS item_kind, e.workspace_id, e.subject_id AS from_party_id,
                             p.name AS from_name, p.merged_into, tgt.name AS into_name,
                             can.canonical_party_id,
                             CASE WHEN v.party_id IS NOT NULL THEN 1 ELSE 0 END AS resolves_to_me_md,
                             s.write_mode,
                             COALESCE(m.id, '(no unsplit merges row)') AS merge_id,
                             CASE WHEN json_valid(m.moved) = 1 AND json_type(m.moved) = 'object'
                                  THEN json_extract(m.moved, '$.confirmed') END AS merge_confirmed,
                             m.actor AS merge_actor,
                             m.created AS merge_created,
                             COUNT(*) AS item_count
                      FROM memory_entries e
                      JOIN kb_sources s ON s.id = e.source_id AND s.workspace_id = e.workspace_id
                       AND s.role = 'memory' AND s.kind = 'folder' AND s.paused = 0
                       AND json_valid(s.config) = 1 AND json_type(s.config, '$.path') = 'text'
                      JOIN parties p ON p.workspace_id = e.workspace_id AND p.id = e.subject_id
                      JOIN parties tgt ON tgt.workspace_id = p.workspace_id AND tgt.id = p.merged_into
                      INNER JOIN canonical can ON can.workspace_id = p.workspace_id AND can.start_id = p.id
                      LEFT JOIN verified_primary_me v ON v.workspace_id = can.workspace_id AND v.party_id = can.canonical_party_id
                      LEFT JOIN merges m ON m.id = (
                          SELECT m2.id FROM merges m2
                          WHERE m2.workspace_id = e.workspace_id AND m2.from_id = p.id
                            AND m2.into_id = p.merged_into AND m2.split IS NULL
                          ORDER BY m2.created DESC, m2.rowid DESC LIMIT 1
                      )
                      WHERE e.subject_type = 'party' AND e.status != 'deleted'
                        AND p.status = 'merged' AND p.merged_into IS NOT NULL AND tgt.id IS NOT NULL
                      GROUP BY e.workspace_id, e.subject_id, p.name, p.merged_into, tgt.name,
                               can.canonical_party_id, resolves_to_me_md, s.write_mode,
                               m.id, merge_confirmed, m.actor, m.created
                      UNION ALL
                      SELECT 'observation', o.workspace_id, o.subject_id, p.name, p.merged_into, tgt.name,
                             can.canonical_party_id,
                             CASE WHEN v.party_id IS NOT NULL THEN 1 ELSE 0 END,
                             NULL,
                             COALESCE(m.id, '(no unsplit merges row)'),
                             CASE WHEN json_valid(m.moved) = 1 AND json_type(m.moved) = 'object'
                                  THEN json_extract(m.moved, '$.confirmed') END,
                             m.actor,
                             m.created,
                             COUNT(*)
                      FROM observations o
                      JOIN parties p ON p.workspace_id = o.workspace_id AND p.id = o.subject_id
                      JOIN parties tgt ON tgt.workspace_id = p.workspace_id AND tgt.id = p.merged_into
                      INNER JOIN canonical can ON can.workspace_id = p.workspace_id AND can.start_id = p.id
                      LEFT JOIN verified_primary_me v ON v.workspace_id = can.workspace_id AND v.party_id = can.canonical_party_id
                      LEFT JOIN merges m ON m.id = (
                          SELECT m2.id FROM merges m2
                          WHERE m2.workspace_id = o.workspace_id AND m2.from_id = p.id
                            AND m2.into_id = p.merged_into AND m2.split IS NULL
                          ORDER BY m2.created DESC, m2.rowid DESC LIMIT 1
                      )
                      WHERE o.subject_type = 'party' AND o.status = 'pending'
                        AND p.status = 'merged' AND p.merged_into IS NOT NULL AND tgt.id IS NOT NULL
                      GROUP BY o.workspace_id, o.subject_id, p.name, p.merged_into, tgt.name,
                               can.canonical_party_id, v.party_id,
                               m.id, m.moved, m.actor, m.created
                      UNION ALL
                      SELECT 'rejected_pattern', r.workspace_id, r.subject_id, p.name, p.merged_into, tgt.name,
                             can.canonical_party_id,
                             CASE WHEN v.party_id IS NOT NULL THEN 1 ELSE 0 END,
                             NULL,
                             COALESCE(m.id, '(no unsplit merges row)'),
                             CASE WHEN json_valid(m.moved) = 1 AND json_type(m.moved) = 'object'
                                  THEN json_extract(m.moved, '$.confirmed') END,
                             m.actor,
                             m.created,
                             COUNT(*)
                      FROM rejected_patterns r
                      JOIN parties p ON p.workspace_id = r.workspace_id AND p.id = r.subject_id
                      JOIN parties tgt ON tgt.workspace_id = p.workspace_id AND tgt.id = p.merged_into
                      INNER JOIN canonical can ON can.workspace_id = p.workspace_id AND can.start_id = p.id
                      LEFT JOIN verified_primary_me v ON v.workspace_id = can.workspace_id AND v.party_id = can.canonical_party_id
                      LEFT JOIN merges m ON m.id = (
                          SELECT m2.id FROM merges m2
                          WHERE m2.workspace_id = r.workspace_id AND m2.from_id = p.id
                            AND m2.into_id = p.merged_into AND m2.split IS NULL
                          ORDER BY m2.created DESC, m2.rowid DESC LIMIT 1
                      )
                      WHERE r.subject_type = 'party'
                        AND p.status = 'merged' AND p.merged_into IS NOT NULL AND tgt.id IS NOT NULL
                      GROUP BY r.workspace_id, r.subject_id, p.name, p.merged_into, tgt.name,
                               can.canonical_party_id, v.party_id,
                               m.id, m.moved, m.actor, m.created
                      ORDER BY item_kind, from_party_id";
            type Bucket1Row = (String, String, i64, Option<String>, String, Option<i64>, i64);
            let b1: Vec<Bucket1Row> = c
                .prepare(q1)?
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(2)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                        r.get(13)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                b1,
                vec![
                    (
                        "memory_entry".into(),
                        "ct_merged".into(),
                        1,
                        Some("direct_write".into()),
                        "mg_1".into(),
                        Some(1),
                        1,
                    ),
                    (
                        "observation".into(),
                        "ct_merged".into(),
                        1,
                        None,
                        "mg_1".into(),
                        Some(1),
                        1,
                    ),
                    (
                        "rejected_pattern".into(),
                        "ct_merged".into(),
                        1,
                        None,
                        "mg_1".into(),
                        Some(1),
                        1,
                    ),
                ]
            );

            // Bucket 2: verified primary owner `me` party items collapsing into `me.md`.
            let q2 = "WITH primary_owner AS (
                          SELECT workspace_id, user_id
                          FROM (
                              SELECT workspace_id, user_id,
                                     ROW_NUMBER() OVER (PARTITION BY workspace_id ORDER BY created ASC, user_id ASC) AS rn
                              FROM workspace_members WHERE role = 'owner'
                          ) WHERE rn = 1
                      ),
                      verified_primary_me AS (
                          SELECT workspace_id, id AS party_id, name, user_id
                          FROM (
                              SELECT p.workspace_id, p.id, p.name, p.user_id,
                                     ROW_NUMBER() OVER (PARTITION BY p.workspace_id ORDER BY p.created ASC, p.id ASC) AS rn
                              FROM parties p
                              JOIN primary_owner po ON po.workspace_id = p.workspace_id AND po.user_id = p.user_id
                              WHERE p.type = 'contact' AND p.status = 'active' AND p.user_id IS NOT NULL
                                AND (
                                    (CASE WHEN json_valid(p.rels) = 1 AND json_type(p.rels) = 'array'
                                          THEN (SELECT EXISTS(SELECT 1 FROM json_each(p.rels) r WHERE r.type = 'text' AND r.value = 'me'))
                                          ELSE 0 END) = 1
                                    OR EXISTS (
                                        SELECT 1 FROM audit a
                                        WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create'
                                          AND a.target = p.id AND json_valid(a.detail) = 1
                                          AND json_type(a.detail) = 'object' AND json_type(a.detail, '$.me') = 'true'
                                    )
                                )
                          ) WHERE rn = 1
                      )
                      SELECT 'memory_entry' AS item_kind, v.workspace_id, v.party_id, v.name, v.user_id, s.write_mode, COUNT(*) AS item_count
                      FROM memory_entries e
                      JOIN kb_sources s ON s.id = e.source_id AND s.workspace_id = e.workspace_id
                       AND s.role = 'memory' AND s.kind = 'folder' AND s.paused = 0
                       AND json_valid(s.config) = 1 AND json_type(s.config, '$.path') = 'text'
                      JOIN verified_primary_me v ON v.workspace_id = e.workspace_id AND v.party_id = e.subject_id
                      WHERE e.subject_type = 'party' AND e.status != 'deleted'
                      GROUP BY v.workspace_id, v.party_id, v.name, v.user_id, s.write_mode
                      UNION ALL
                      SELECT 'observation', v.workspace_id, v.party_id, v.name, v.user_id, NULL, COUNT(*)
                      FROM observations o
                      JOIN verified_primary_me v ON v.workspace_id = o.workspace_id AND v.party_id = o.subject_id
                      WHERE o.subject_type = 'party' AND o.status = 'pending'
                      GROUP BY v.workspace_id, v.party_id, v.name, v.user_id
                      UNION ALL
                      SELECT 'rejected_pattern', v.workspace_id, v.party_id, v.name, v.user_id, NULL, COUNT(*)
                      FROM rejected_patterns r
                      JOIN verified_primary_me v ON v.workspace_id = r.workspace_id AND v.party_id = r.subject_id
                      WHERE r.subject_type = 'party'
                      GROUP BY v.workspace_id, v.party_id, v.name, v.user_id
                      ORDER BY item_kind, write_mode";
            let b2: Vec<(String, String, Option<String>, i64)> = c
                .prepare(q2)?
                .query_map([], |r| Ok((r.get(0)?, r.get(2)?, r.get(5)?, r.get(6)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                b2,
                vec![
                    (
                        "memory_entry".into(),
                        "ct_me".into(),
                        Some("direct_write".into()),
                        1,
                    ),
                    ("observation".into(), "ct_me".into(), None, 1),
                    ("rejected_pattern".into(), "ct_me".into(), None, 1),
                ]
            );

            // Bucket 3: unverified `user_id` contact rows lacking structural `"me"` proof (warning only).
            let q3 = "SELECT p.workspace_id, p.id AS party_id, p.name, p.user_id,
                             p.source, p.rels, p.created_by,
                             CASE WHEN EXISTS (
                                 SELECT 1 FROM audit a
                                 WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create' AND a.target = p.id
                             ) THEN 1 ELSE 0 END AS has_party_create_audit,
                             (SELECT COUNT(*) FROM memory_entries e
                              JOIN kb_sources s ON s.id = e.source_id AND s.workspace_id = e.workspace_id
                               AND s.role = 'memory' AND s.kind = 'folder' AND s.paused = 0
                               AND json_valid(s.config) = 1 AND json_type(s.config, '$.path') = 'text'
                              WHERE e.workspace_id = p.workspace_id AND e.subject_type = 'party'
                                AND e.subject_id = p.id AND e.status != 'deleted') AS live_entries,
                             (SELECT COUNT(*) FROM observations o
                              WHERE o.workspace_id = p.workspace_id AND o.subject_type = 'party'
                                AND o.subject_id = p.id AND o.status = 'pending') AS pending_observations,
                             (SELECT COUNT(*) FROM rejected_patterns r
                              WHERE r.workspace_id = p.workspace_id AND r.subject_type = 'party'
                                AND r.subject_id = p.id) AS tombstones
                      FROM parties p
                      WHERE p.type = 'contact' AND p.status = 'active' AND p.user_id IS NOT NULL
                        AND (CASE WHEN json_valid(p.rels) = 1 AND json_type(p.rels) = 'array'
                                  THEN (SELECT EXISTS(SELECT 1 FROM json_each(p.rels) r WHERE r.type = 'text' AND r.value = 'me'))
                                  ELSE 0 END) = 0
                        AND NOT EXISTS (
                            SELECT 1 FROM audit a
                            WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create'
                              AND a.target = p.id AND json_valid(a.detail) = 1
                              AND json_type(a.detail) = 'object' AND json_type(a.detail, '$.me') = 'true'
                        )
                      ORDER BY p.workspace_id, p.created, p.id";
            type UnverifiedMeRow = (String, String, String, String, i64, i64, i64, i64);
            let b3: Vec<UnverifiedMeRow> = c
                .prepare(q3)?
                .query_map([], |r| {
                    Ok((
                        r.get(1)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                b3,
                vec![
                    (
                        "ct_129".into(),
                        "directory".into(),
                        "[]".into(),
                        "migrate_129".into(),
                        0,
                        1,
                        1,
                        1,
                    ),
                    (
                        "ct_bad_json".into(),
                        "manual".into(),
                        "{bad".into(),
                        "usr_bad".into(),
                        0,
                        0,
                        0,
                        0,
                    ),
                    (
                        "ct_obj_rels".into(),
                        "manual".into(),
                        "{\"k\":\"me\"}".into(),
                        "usr_obj".into(),
                        0,
                        0,
                        0,
                        0,
                    ),
                ]
            );

            // Bucket 4: verified non-primary member & secondary co-owner rows staying in `people/<id>.md`.
            let q4 = "WITH primary_owner AS (
                          SELECT workspace_id, user_id
                          FROM (
                              SELECT workspace_id, user_id,
                                     ROW_NUMBER() OVER (PARTITION BY workspace_id ORDER BY created ASC, user_id ASC) AS rn
                              FROM workspace_members WHERE role = 'owner'
                          ) WHERE rn = 1
                      ),
                      verified_primary_me AS (
                          SELECT workspace_id, id AS party_id
                          FROM (
                              SELECT p.workspace_id, p.id,
                                     ROW_NUMBER() OVER (PARTITION BY p.workspace_id ORDER BY p.created ASC, p.id ASC) AS rn
                              FROM parties p
                              JOIN primary_owner po ON po.workspace_id = p.workspace_id AND po.user_id = p.user_id
                              WHERE p.type = 'contact' AND p.status = 'active' AND p.user_id IS NOT NULL
                                AND (
                                    (CASE WHEN json_valid(p.rels) = 1 AND json_type(p.rels) = 'array'
                                          THEN (SELECT EXISTS(SELECT 1 FROM json_each(p.rels) r WHERE r.type = 'text' AND r.value = 'me'))
                                          ELSE 0 END) = 1
                                    OR EXISTS (
                                        SELECT 1 FROM audit a
                                        WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create'
                                          AND a.target = p.id AND json_valid(a.detail) = 1
                                          AND json_type(a.detail) = 'object' AND json_type(a.detail, '$.me') = 'true'
                                    )
                                )
                          ) WHERE rn = 1
                      )
                      SELECT p.workspace_id, p.id AS party_id, p.name, p.user_id,
                             COALESCE(wm.role, '(not a workspace_member)') AS member_role,
                             (SELECT COUNT(*) FROM memory_entries e
                              JOIN kb_sources s ON s.id = e.source_id AND s.workspace_id = e.workspace_id
                               AND s.role = 'memory' AND s.kind = 'folder' AND s.paused = 0
                               AND json_valid(s.config) = 1 AND json_type(s.config, '$.path') = 'text'
                              WHERE e.workspace_id = p.workspace_id AND e.subject_type = 'party'
                                AND e.subject_id = p.id AND e.status != 'deleted') AS live_entries,
                             (SELECT COUNT(*) FROM observations o
                              WHERE o.workspace_id = p.workspace_id AND o.subject_type = 'party'
                                AND o.subject_id = p.id AND o.status = 'pending') AS pending_observations,
                             (SELECT COUNT(*) FROM rejected_patterns r
                              WHERE r.workspace_id = p.workspace_id AND r.subject_type = 'party'
                                AND r.subject_id = p.id) AS tombstones
                      FROM parties p
                      LEFT JOIN workspace_members wm ON wm.workspace_id = p.workspace_id AND wm.user_id = p.user_id
                      LEFT JOIN verified_primary_me v ON v.workspace_id = p.workspace_id AND v.party_id = p.id
                      WHERE p.type = 'contact' AND p.status = 'active' AND p.user_id IS NOT NULL
                        AND v.party_id IS NULL
                        AND (
                            (CASE WHEN json_valid(p.rels) = 1 AND json_type(p.rels) = 'array'
                                  THEN (SELECT EXISTS(SELECT 1 FROM json_each(p.rels) r WHERE r.type = 'text' AND r.value = 'me'))
                                  ELSE 0 END) = 1
                            OR EXISTS (
                                SELECT 1 FROM audit a
                                WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create'
                                  AND a.target = p.id AND json_valid(a.detail) = 1
                                  AND json_type(a.detail) = 'object' AND json_type(a.detail, '$.me') = 'true'
                            )
                        )
                      ORDER BY p.workspace_id, p.created, p.id";
            type Bucket4Row = (String, String, String, i64, i64, i64);
            let b4: Vec<Bucket4Row> = c
                .prepare(q4)?
                .query_map([], |r| {
                    Ok((
                        r.get(1)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                b4,
                vec![
                    ("ct_co".into(), "usr_co".into(), "owner".into(), 1, 1, 1),
                    ("ct_mem".into(), "usr_mem".into(), "member".into(), 0, 0, 0),
                ]
            );
            Ok(())
        })
        .unwrap();
}
