//! 196: add `'owner_reattributed'` to `memory_entries.origin_class` while preserving existing
//! `memory_entries`, `memory_evidence`, `observations`, and `memory_revisions` rows and foreign keys.

use rusqlite::Connection;
use steve_store::knowledge::{EntryStatus, OriginClass};
use steve_store::testkit::SqliteFixtures;
use steve_store::{Contacts, NewParty, NoPublisher, PartyPatch, Store, UserRows, db};

#[test]
fn migration_196_allows_owner_reattributed_and_preserves_memory_fk_children() {
    let pos = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("'owner_reattributed'"))
        .expect("196.sql registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_196.sqlite3");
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
                 ('usr_4','default','sub_4','User Four','member',1);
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
                 ('pt_other','default','contact','Other','[]',NULL,'manual','active',1,1,'usr_1');
             INSERT INTO audit(workspace_id,ts,actor,action,target,detail)
               VALUES('default',1,'usr_2','party.create','pt_me_aud','{\"me\":true}');
             INSERT INTO merges(id,workspace_id,from_id,into_id,moved,actor,created,split)
               VALUES
                 ('mg_rel','default','pt_src_1','pt_me_rel','{\"attrs\":[]}','usr_1',1,NULL),
                 ('mg_aud','default','pt_src_2','pt_me_aud','{\"attrs\":[]}','usr_2',1,NULL),
                 ('mg_unv','default','pt_src_3','pt_unver','{\"attrs\":[]}','usr_3',1,NULL),
                 ('mg_bad','default','pt_src_6','pt_bad','{\"attrs\":[]}','usr_4',1,NULL),
                 ('mg_oth','default','pt_src_4','pt_other','{\"attrs\":[]}','usr_1',1,NULL),
                 ('mg_exp','default','pt_src_5','pt_me_rel','{\"attrs\":[],\"confirmed\":false}','usr_1',1,NULL);",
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
            assert_eq!(post_cols, pre_cols, "memory_entries columns must match 195.sql exactly");
            let post_triggers: Vec<(String, String)> = c
                .prepare("SELECT name, sql FROM sqlite_master WHERE type='trigger' AND tbl_name='memory_entries' ORDER BY name")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            assert_eq!(post_triggers, pre_triggers, "memory_entries triggers must match 195.sql exactly");
            let fk_issues: i64 =
                c.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(fk_issues, 0, "foreign_key_check must be clean after 196.sql");
            for (mg_id, expected) in [
                ("mg_rel", "true"),
                ("mg_aud", "true"),
                ("mg_unv", "false"),
                ("mg_bad", "false"),
                ("mg_oth", "false"),
                ("mg_exp", "false"),
            ] {
                let kind: String = c.query_row(
                    "SELECT json_type(moved, '$.confirmed') FROM merges WHERE id = ?1",
                    [mg_id],
                    |r| r.get(0),
                )?;
                assert_eq!(kind, expected, "merges.moved.confirmed backfill for {mg_id}");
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
                          ('usr_129','ws_129','sub_129','Backfill Owner','owner',15),
                          ('usr_bad','ws_bad','sub_bad','Corrupt Rels Owner','owner',16);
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
                          ('ct_co','default','contact','Co Owner','[\"me\"]','usr_co','active',NULL,'manual','usr_co',20,20),
                          ('ct_mem','default','contact','Member One','[\"me\"]','usr_mem','active',NULL,'manual','usr_mem',30,30),
                          ('ct_merged','default','contact','Old Twin','[]',NULL,'merged','ct_me','manual','usr_owner',25,25);
                 INSERT INTO merges(id,workspace_id,from_id,into_id,moved,actor,created,split)
                   VALUES ('mg_1','default','ct_merged','ct_me','{}','usr_owner',26,NULL);
                 INSERT INTO kb_sources(id,workspace_id,kind,name,config,visibility,level,role,write_mode,created_by,created,updated)
                   VALUES ('ks_1','default','folder','Context','{}','private','reasoning','memory','direct_write','usr_owner',10,10),
                          ('ks_129','ws_129','folder','Context','{}','private','reasoning','memory','direct_write','usr_129',15,15);
                 INSERT INTO memory_entries(id,workspace_id,source_id,doc_id,rel_path,block_anchor,content_sha256,kind,subject_type,subject_id,confidence_tier,origin_class,source_tier,created_by,created_at,updated_at)
                   VALUES ('me_m1','default','ks_1',NULL,'people/ct_merged.md','a1','s1','fact','party','ct_merged','provisional','implicit_pattern',2,'usr_owner',1,1),
                          ('me_m2','default','ks_1',NULL,'people/ct_me.md','a2','s2','fact','party','ct_me','verified','owner_explicit',1,'usr_owner',1,1),
                          ('me_m3','ws_129','ks_129',NULL,'people/ct_129.md','a3','s3','fact','party','ct_129','provisional','external_entity',3,'usr_129',1,1),
                          ('me_m4','default','ks_1',NULL,'people/ct_co.md','a4','s4','fact','party','ct_co','verified','owner_explicit',1,'usr_co',1,1);
                 INSERT INTO observations(id,workspace_id,kind,subject_type,subject_id,target_rel_path,proposed_text,content_sha256,origin_class,source_tier,status,created_by,created_at,updated_at,expires_at)
                   VALUES ('obs_m1','default','fact','party','ct_merged','people/ct_merged.md','Obs merged','o1','implicit_pattern',2,'pending','usr_owner',1,1,999),
                          ('obs_m2','default','fact','party','ct_me','people/ct_me.md','Obs me','o2','implicit_pattern',2,'pending','usr_owner',1,1,999),
                          ('obs_m3','ws_129','fact','party','ct_129','people/ct_129.md','Obs 129','o3','implicit_pattern',2,'pending','usr_129',1,1,999);
                 INSERT INTO rejected_patterns(id,workspace_id,subject_type,subject_id,content_sha256,simhash,bigram_fingerprint,reason,created_by,created_at)
                   VALUES ('rej_m1','default','party','ct_merged','r1',1,'','owner_deleted','usr_owner',1),
                          ('rej_m2','default','party','ct_me','r2',2,'','owner_deleted','usr_owner',1),
                          ('rej_m3','ws_129','party','ct_129','r3',3,'','owner_deleted','usr_129',1);",
            )?;

            // Bucket 1: merged parties retaining active entries, pending observations, or tombstones.
            let q1 = "SELECT 'memory_entry' AS item_kind, e.workspace_id, e.subject_id AS from_party_id,
                             p.name AS from_name, p.merged_into, tgt.name AS into_name,
                             COALESCE(m.id, '(no unsplit merges row)') AS merge_id, COUNT(*) AS item_count
                      FROM memory_entries e
                      JOIN parties p ON p.id = e.subject_id
                      LEFT JOIN parties tgt ON tgt.id = p.merged_into
                      LEFT JOIN merges m ON m.id = (
                          SELECT m2.id FROM merges m2
                          WHERE m2.workspace_id = e.workspace_id AND m2.from_id = p.id AND m2.split IS NULL
                          ORDER BY m2.created DESC, m2.rowid DESC LIMIT 1
                      )
                      WHERE e.subject_type = 'party' AND e.status != 'deleted' AND p.status = 'merged'
                      GROUP BY e.workspace_id, e.subject_id, p.name, p.merged_into, tgt.name, m.id
                      UNION ALL
                      SELECT 'observation', o.workspace_id, o.subject_id, p.name, p.merged_into, tgt.name,
                             COALESCE(m.id, '(no unsplit merges row)'), COUNT(*)
                      FROM observations o
                      JOIN parties p ON p.id = o.subject_id
                      LEFT JOIN parties tgt ON tgt.id = p.merged_into
                      LEFT JOIN merges m ON m.id = (
                          SELECT m2.id FROM merges m2
                          WHERE m2.workspace_id = o.workspace_id AND m2.from_id = p.id AND m2.split IS NULL
                          ORDER BY m2.created DESC, m2.rowid DESC LIMIT 1
                      )
                      WHERE o.subject_type = 'party' AND o.status = 'pending' AND p.status = 'merged'
                      GROUP BY o.workspace_id, o.subject_id, p.name, p.merged_into, tgt.name, m.id
                      UNION ALL
                      SELECT 'rejected_pattern', r.workspace_id, r.subject_id, p.name, p.merged_into, tgt.name,
                             COALESCE(m.id, '(no unsplit merges row)'), COUNT(*)
                      FROM rejected_patterns r
                      JOIN parties p ON p.id = r.subject_id
                      LEFT JOIN parties tgt ON tgt.id = p.merged_into
                      LEFT JOIN merges m ON m.id = (
                          SELECT m2.id FROM merges m2
                          WHERE m2.workspace_id = r.workspace_id AND m2.from_id = p.id AND m2.split IS NULL
                          ORDER BY m2.created DESC, m2.rowid DESC LIMIT 1
                      )
                      WHERE r.subject_type = 'party' AND p.status = 'merged'
                      GROUP BY r.workspace_id, r.subject_id, p.name, p.merged_into, tgt.name, m.id
                      ORDER BY item_kind, from_party_id";
            let b1: Vec<(String, String, String, i64)> = c
                .prepare(q1)?
                .query_map([], |r| Ok((r.get(0)?, r.get(2)?, r.get(6)?, r.get(7)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                b1,
                vec![
                    ("memory_entry".into(), "ct_merged".into(), "mg_1".into(), 1),
                    ("observation".into(), "ct_merged".into(), "mg_1".into(), 1),
                    ("rejected_pattern".into(), "ct_merged".into(), "mg_1".into(), 1),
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
                              WHERE p.status = 'active' AND p.user_id IS NOT NULL
                                AND (
                                    (CASE WHEN json_valid(p.rels) = 1 THEN (SELECT EXISTS(SELECT 1 FROM json_each(p.rels) r WHERE r.value = 'me')) ELSE 0 END) = 1
                                    OR EXISTS (
                                        SELECT 1 FROM audit a
                                        WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create'
                                          AND a.target = p.id AND json_valid(a.detail) = 1 AND json_type(a.detail, '$.me') = 'true'
                                    )
                                )
                          ) WHERE rn = 1
                      )
                      SELECT 'memory_entry' AS item_kind, v.workspace_id, v.party_id, v.name, v.user_id, COUNT(*) AS item_count
                      FROM memory_entries e
                      JOIN verified_primary_me v ON v.workspace_id = e.workspace_id AND v.party_id = e.subject_id
                      WHERE e.subject_type = 'party' AND e.status != 'deleted'
                      GROUP BY v.workspace_id, v.party_id, v.name, v.user_id
                      UNION ALL
                      SELECT 'observation', v.workspace_id, v.party_id, v.name, v.user_id, COUNT(*)
                      FROM observations o
                      JOIN verified_primary_me v ON v.workspace_id = o.workspace_id AND v.party_id = o.subject_id
                      WHERE o.subject_type = 'party' AND o.status = 'pending'
                      GROUP BY v.workspace_id, v.party_id, v.name, v.user_id
                      UNION ALL
                      SELECT 'rejected_pattern', v.workspace_id, v.party_id, v.name, v.user_id, COUNT(*)
                      FROM rejected_patterns r
                      JOIN verified_primary_me v ON v.workspace_id = r.workspace_id AND v.party_id = r.subject_id
                      WHERE r.subject_type = 'party'
                      GROUP BY v.workspace_id, v.party_id, v.name, v.user_id
                      ORDER BY item_kind";
            let b2: Vec<(String, String, i64)> = c
                .prepare(q2)?
                .query_map([], |r| Ok((r.get(0)?, r.get(2)?, r.get(5)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                b2,
                vec![
                    ("memory_entry".into(), "ct_me".into(), 1),
                    ("observation".into(), "ct_me".into(), 1),
                    ("rejected_pattern".into(), "ct_me".into(), 1),
                ]
            );

            // Bucket 3: unverified `user_id` rows (e.g. 129.sql display-name backfill) left untouched with warning.
            let q3 = "SELECT p.workspace_id, p.id AS party_id, p.name, p.user_id,
                             p.source, p.rels, p.created_by,
                             CASE WHEN EXISTS (
                                 SELECT 1 FROM audit a
                                 WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create' AND a.target = p.id
                             ) THEN 1 ELSE 0 END AS has_party_create_audit,
                             (SELECT COUNT(*) FROM memory_entries e
                              WHERE e.workspace_id = p.workspace_id AND e.subject_type = 'party'
                                AND e.subject_id = p.id AND e.status != 'deleted') AS live_entries,
                             (SELECT COUNT(*) FROM observations o
                              WHERE o.workspace_id = p.workspace_id AND o.subject_type = 'party'
                                AND o.subject_id = p.id AND o.status = 'pending') AS pending_observations,
                             (SELECT COUNT(*) FROM rejected_patterns r
                              WHERE r.workspace_id = p.workspace_id AND r.subject_type = 'party'
                                AND r.subject_id = p.id) AS tombstones
                      FROM parties p
                      WHERE p.status = 'active' AND p.user_id IS NOT NULL
                        AND (CASE WHEN json_valid(p.rels) = 1 THEN (SELECT EXISTS(SELECT 1 FROM json_each(p.rels) r WHERE r.value = 'me')) ELSE 0 END) = 0
                        AND NOT EXISTS (
                            SELECT 1 FROM audit a
                            WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create'
                              AND a.target = p.id AND json_valid(a.detail) = 1 AND json_type(a.detail, '$.me') = 'true'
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
                              WHERE p.status = 'active' AND p.user_id IS NOT NULL
                                AND (
                                    (CASE WHEN json_valid(p.rels) = 1 THEN (SELECT EXISTS(SELECT 1 FROM json_each(p.rels) r WHERE r.value = 'me')) ELSE 0 END) = 1
                                    OR EXISTS (
                                        SELECT 1 FROM audit a
                                        WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create'
                                          AND a.target = p.id AND json_valid(a.detail) = 1 AND json_type(a.detail, '$.me') = 'true'
                                    )
                                )
                          ) WHERE rn = 1
                      )
                      SELECT p.workspace_id, p.id AS party_id, p.name, p.user_id,
                             COALESCE(wm.role, '(not a workspace_member)') AS member_role,
                             (SELECT COUNT(*) FROM memory_entries e
                              WHERE e.workspace_id = p.workspace_id AND e.subject_type = 'party'
                                AND e.subject_id = p.id AND e.status != 'deleted') AS live_entries
                      FROM parties p
                      LEFT JOIN workspace_members wm ON wm.workspace_id = p.workspace_id AND wm.user_id = p.user_id
                      LEFT JOIN verified_primary_me v ON v.workspace_id = p.workspace_id AND v.party_id = p.id
                      WHERE p.status = 'active' AND p.user_id IS NOT NULL
                        AND (v.party_id IS NULL OR p.id != v.party_id)
                        AND (
                            (CASE WHEN json_valid(p.rels) = 1 THEN (SELECT EXISTS(SELECT 1 FROM json_each(p.rels) r WHERE r.value = 'me')) ELSE 0 END) = 1
                            OR EXISTS (
                                SELECT 1 FROM audit a
                                WHERE a.workspace_id = p.workspace_id AND a.action = 'party.create'
                                  AND a.target = p.id AND json_valid(a.detail) = 1 AND json_type(a.detail, '$.me') = 'true'
                            )
                        )
                      ORDER BY p.workspace_id, p.created, p.id";
            let b4: Vec<(String, String, String, i64)> = c
                .prepare(q4)?
                .query_map([], |r| Ok((r.get(1)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                b4,
                vec![
                    ("ct_co".into(), "usr_co".into(), "owner".into(), 1),
                    ("ct_mem".into(), "usr_mem".into(), "member".into(), 0),
                ]
            );
            Ok(())
        })
        .unwrap();
}
