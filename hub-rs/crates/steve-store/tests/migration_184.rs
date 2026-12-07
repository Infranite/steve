//! 184: remove automatic GitHub PR review and issue triage analysis settings, links,
//! template flows, source type entries, open approvals, and `gh_deliveries.automation` (#1204).

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use steve_store::{NoPublisher, Store, db};
use steve_types::ItemPhase;

#[test]
fn migration_184_removes_github_analysis_state_and_preserves_report_items_as_closed() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("DROP COLUMN automation"))
        .expect("184.sql migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_184.sqlite3");
    db::testkit::migrate_to(&path, idx).unwrap();

    let created = 1_796_000_000_000_i64;
    let resolved = created + 5_000;
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO parties(id,workspace_id,type,name,aliases,rels,visibility,created_by,created,updated,status)
               VALUES('p_bot','default','contact','Bot','[]','[]','workspace','steve',1,1,'active');
             INSERT INTO accounts(id,workspace_id,system_id,family,party_id,kind,handle,handle_display,display_name,source,created,updated)
               VALUES('acc_gh','default','github','github_user','p_bot','personal','octocat','octocat','Octocat','connect',1,1);
             INSERT INTO connections(id,workspace_id,account_id,adapter,auth,created_by,created,updated)
               VALUES('con_gh','default','acc_gh','github','oauth','usr_1',1,1);
             INSERT INTO gh_repos(id,workspace_id,connection_id,gh_id,owner,name,full_name,default_branch,private,settings,created,updated)
               VALUES('ghr_legacy','default','con_gh',101,'acme','app','acme/app','main',0,'{\"merge_method\":\"squash\",\"delete_branch\":true,\"ci_fail\":\"supplement\",\"pr_review\":true,\"pr_review_scope\":\"external\",\"issue_triage\":true,\"required_checks\":[\"ci/test\"]}',1,1),
                     ('ghr_clean','default','con_gh',102,'acme','lib','acme/lib','main',0,'{\"merge_method\":\"rebase\",\"delete_branch\":false,\"ci_fail\":\"signal\"}',1,1),
                     ('ghr_bad_json','default','con_gh',103,'acme','bad','acme/bad','main',0,'not-json',1,1);
             INSERT INTO items(id,workspace_id,no,title,phase,outcome,closed_at,closed_reason,created,updated)
               VALUES('ST-10','default',10,'PR #42 fix auth','closed','completed',100,'GitHub analysis recorded',10,100);
             INSERT INTO links(workspace_id,subject_type,subject_id,predicate,object_type,object_id,props,source,confidence,created)
               VALUES('default','item','ST-10','github_analysis','event','ev_1','{\"report\":\"LGTM\"}','github',1.0,50),
                     ('default','item','ST-10','github_analysis_target','gh_pr_review','ghr_legacy:42','{}','github',1.0,50),
                     ('default','item','ST-10','github_analysis_repo','gh_repo','ghr_legacy','{}','github',1.0,50),
                     ('default','item','ST-10','github_pr_review_carrier','gh_pr_review','ghr_legacy:42','{}','github',1.0,50),
                     ('default','item','ST-10','from','event','ev_keep','{}','github',1.0,50);
             INSERT INTO flows(id,workspace_id,name,enabled,graph,version,origin,created_by,created,updated)
               VALUES('f_pr','default','GitHub PR 评审',1,'{}',1,'template:github-pr-review','steve',1,1),
                     ('f_issue','default','GitHub Issue 初筛',1,'{}',1,'template:github-issue-triage','steve',1,1),
                     ('f_ci','default','PR 检查失败',1,'{}',1,'template:github','steve',1,1);
             INSERT INTO flow_versions(flow_id,workspace_id,version,graph,author,created)
               VALUES('f_pr','default',1,'{}','steve',1),
                     ('f_issue','default',1,'{}','steve',1),
                     ('f_ci','default',1,'{}','steve',1);
             INSERT INTO flow_triggers(id,workspace_id,flow_id,node_id,kind,source,enabled)
               VALUES('t_pr','default','f_pr','n1','event','github',1),
                     ('t_issue','default','f_issue','n1','event','github',1),
                     ('t_ci','default','f_ci','n1','event','github',1);
             INSERT INTO source_settings(connection_id,workspace_id,types,updated)
               VALUES('con_gh','default','{\"github.check_failed\":{\"on\":true},\"github.pr_review\":{\"on\":true},\"github.issue_triage\":{\"on\":true}}',1);",
        )
        .unwrap();

        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,item_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_open_ana','default','approve','gh_comment','ghp_1','ST-10','Post review?','draft','[\"yes\",\"no\"]','open','github_analysis',?1,'owner',?1,?2,'close')",
            params![created, created + 86_400_000],
        )
        .unwrap();
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,item_id,question,draft,options,status,result,requested_by,created,resolved,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_res_ana','default','approve','gh_comment','ghp_2','ST-10','Post triage?','draft','[\"yes\",\"no\"]','resolved','{\"choice\":\"no\"}','github_analysis',?1,?2,'owner',?1,?3,'close')",
            params![created, resolved, created + 86_400_000],
        )
        .unwrap();
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,item_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_open_bot','default','approve','gh_comment','ghp_3','ST-99','Post PR comment?','draft','[\"yes\",\"grant_8h\",\"no\"]','open','dev',?1,'owner',?1,?2,'close')",
            params![created, created + 86_400_000],
        )
        .unwrap();
        c.execute(
            "INSERT INTO decisions
             (id,workspace_id,kind,subject_type,subject_id,item_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
             VALUES('dec_eff_pend','default','approve','gh_comment','ghp_4','ST-10','Post comment?','draft','[\"yes\",\"no\"]','resolved','github_analysis',?1,'owner',?1,?2,'close'),
                   ('dec_eff_unk','default','approve','gh_comment','ghp_5','ST-10','Post comment?','draft','[\"yes\",\"no\"]','resolved','github_analysis',?1,'owner',?1,?2,'close'),
                   ('dec_eff_done','default','approve','gh_comment','ghp_6','ST-10','Post comment?','draft','[\"yes\",\"no\"]','resolved','github_analysis',?1,'owner',?1,?2,'close')",
            params![created, created + 86_400_000],
        )
        .unwrap();
        c.execute(
            "INSERT INTO gh_effects
             (id,workspace_id,decision_id,kind,state,attempts,next_at,last_error,result,created,updated)
             VALUES('ghe_ana_pend','default','dec_eff_pend','comment','pending',0,?1,NULL,'{}',?1,?1),
                   ('ghe_ana_unk','default','dec_eff_unk','comment','unknown',1,?1,'network_timeout','{\"tried\":true}',?1,?1),
                   ('ghe_ana_done','default','dec_eff_done','comment','done',1,NULL,NULL,'{\"comment\":123}',?1,?1),
                   ('ghe_bot_pend','default','dec_open_bot','comment','pending',0,?1,NULL,'{}',?1,?1)",
            params![created],
        )
        .unwrap();
        c.execute_batch(
            "INSERT INTO gh_deliveries(delivery_id,workspace_id,repo_id,event,action,status,received,automation)
               VALUES('del_1','default','ghr_legacy','pull_request','opened','ok',100,'{\"state\":\"matched\",\"event_id\":\"ev_1\",\"key\":\"k1\"}'),
                     ('del_2','default','ghr_legacy','issues','opened','ok',200,NULL);",
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    let c = Connection::open(&path).unwrap();
    db::migrate(&c).unwrap();
    let integrity: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let fk_violations: Vec<String> = c
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        fk_violations.is_empty(),
        "unexpected foreign key violations: {fk_violations:?}"
    );

    // 1. Repository settings: retired analysis keys stripped, remaining keys preserved.
    let legacy_settings: String = c
        .query_row(
            "SELECT settings FROM gh_repos WHERE id = 'ghr_legacy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&legacy_settings).unwrap(),
        json!({
            "merge_method": "squash",
            "delete_branch": true,
            "ci_fail": "supplement",
            "required_checks": ["ci/test"],
        })
    );
    let clean_settings: String = c
        .query_row(
            "SELECT settings FROM gh_repos WHERE id = 'ghr_clean'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&clean_settings).unwrap(),
        json!({
            "merge_method": "rebase",
            "delete_branch": false,
            "ci_fail": "signal",
        })
    );
    let bad_settings: String = c
        .query_row(
            "SELECT settings FROM gh_repos WHERE id = 'ghr_bad_json'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(bad_settings, "not-json");

    // 2. Analysis links removed; ordinary links and historical closed report item preserved.
    let predicates: Vec<String> = c
        .prepare("SELECT predicate FROM links WHERE subject_id = 'ST-10' ORDER BY predicate")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(predicates, ["from"]);
    let item = store
        .items()
        .get("ST-10")
        .unwrap()
        .expect("historical report item must stay in store");
    assert_eq!(item.phase, ItemPhase::Closed);
    assert!(item.is_completed());

    // 3. Retired template flows disabled + soft-deleted with triggers removed; CI template intact.
    for (flow_id, want_enabled, want_deleted) in [("f_pr", 0, 1), ("f_issue", 0, 1), ("f_ci", 1, 0)]
    {
        let row: (i64, i64) = c
            .query_row(
                "SELECT enabled, deleted FROM flows WHERE id = ?1",
                [flow_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, (want_enabled, want_deleted), "flow {flow_id}");
    }
    let trigger_flows: Vec<String> = c
        .prepare("SELECT flow_id FROM flow_triggers ORDER BY flow_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(trigger_flows, ["f_ci"]);

    // 4. source_settings.types keeps remaining GitHub event types and strips retired keys.
    let types_json: String = c
        .query_row(
            "SELECT types FROM source_settings WHERE connection_id = 'con_gh'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&types_json).unwrap(),
        json!({"github.check_failed": {"on": true}})
    );

    // 5. Open github_analysis decision dismissed with {"dismissed":true}; settled history & bot gh_comment decisions intact.
    let open_ana: (String, Option<String>, Option<i64>) = c
        .query_row(
            "SELECT status, result, resolved FROM decisions WHERE id = 'dec_open_ana'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        open_ana,
        (
            "dismissed".to_string(),
            Some("{\"dismissed\":true}".to_string()),
            Some(created)
        )
    );
    let res_ana: (String, Option<String>, Option<i64>) = c
        .query_row(
            "SELECT status, result, resolved FROM decisions WHERE id = 'dec_res_ana'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        res_ana,
        (
            "resolved".to_string(),
            Some("{\"choice\":\"no\"}".to_string()),
            Some(resolved)
        )
    );
    let open_bot: String = c
        .query_row(
            "SELECT status FROM decisions WHERE id = 'dec_open_bot'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(open_bot, "open");

    // 6. Pending github_analysis comment effects fail; unknown keeps state with cleared schedule & retired error.
    let effect_row = |id: &str| -> (String, Option<i64>, Option<String>) {
        c.query_row(
            "SELECT state, next_at, last_error FROM gh_effects WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    };
    assert_eq!(
        effect_row("ghe_ana_pend"),
        (
            "failed".to_string(),
            None,
            Some("github_analysis_retired".to_string())
        )
    );
    assert_eq!(
        effect_row("ghe_ana_unk"),
        (
            "unknown".to_string(),
            None,
            Some("github_analysis_retired".to_string())
        )
    );
    assert_eq!(effect_row("ghe_ana_done"), ("done".to_string(), None, None));
    assert_eq!(
        effect_row("ghe_bot_pend"),
        ("pending".to_string(), Some(created), None)
    );

    // 7. gh_deliveries loses its automation column and expression indexes while preserving receipts.
    let cols: Vec<String> = c
        .prepare("PRAGMA table_info(gh_deliveries)")
        .unwrap()
        .query_map([], |r| r.get(1))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(!cols.iter().any(|col| col == "automation"), "{cols:?}");
    let indexes: Vec<String> = c
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'gh_deliveries'",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        !indexes
            .iter()
            .any(|name| name.contains("gh_deliveries_automation")),
        "{indexes:?}"
    );
    let delivery_count: i64 = c
        .query_row("SELECT COUNT(*) FROM gh_deliveries", [], |r| r.get(0))
        .unwrap();
    assert_eq!(delivery_count, 2);
}

#[test]
fn migration_184_handles_empty_tables_and_json_edge_cases() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("DROP COLUMN automation"))
        .expect("184.sql migration registered");

    // Empty database upgrades cleanly through migration 184 and stays idempotent.
    let empty_dir = tempfile::tempdir().unwrap();
    let empty_path = empty_dir.path().join("steve_184_empty.sqlite3");
    db::testkit::migrate_to(&empty_path, idx).unwrap();
    let store = Store::open(&empty_path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
    let c = Connection::open(&empty_path).unwrap();
    db::migrate(&c).unwrap();
    let integrity: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");

    // JSON edge cases: empty object, explicit null retired keys, and non-object/invalid source_settings.types.
    let edge_dir = tempfile::tempdir().unwrap();
    let edge_path = edge_dir.path().join("steve_184_edges.sqlite3");
    db::testkit::migrate_to(&edge_path, idx).unwrap();
    {
        let c = Connection::open(&edge_path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO parties(id,workspace_id,type,name,aliases,rels,visibility,created_by,created,updated,status)
               VALUES('p_bot','default','contact','Bot','[]','[]','workspace','steve',1,1,'active');
             INSERT INTO accounts(id,workspace_id,system_id,family,party_id,kind,handle,handle_display,display_name,source,created,updated)
               VALUES('acc_1','default','github','github_user','p_bot','personal','octocat1','octocat1','Octocat 1','connect',1,1),
                     ('acc_2','default','github','github_user','p_bot','personal','octocat2','octocat2','Octocat 2','connect',1,1),
                     ('acc_3','default','github','github_user','p_bot','personal','octocat3','octocat3','Octocat 3','connect',1,1);
             INSERT INTO connections(id,workspace_id,account_id,adapter,auth,created_by,created,updated)
               VALUES('con_1','default','acc_1','github','oauth','usr_1',1,1),
                     ('con_2','default','acc_2','github','oauth','usr_1',1,1),
                     ('con_3','default','acc_3','github','oauth','usr_1',1,1);
             INSERT INTO gh_repos(id,workspace_id,connection_id,gh_id,owner,name,full_name,default_branch,private,settings,created,updated)
               VALUES('ghr_empty','default','con_1',201,'acme','empty','acme/empty','main',0,'{}',1,1),
                     ('ghr_nulls','default','con_1',202,'acme','nulls','acme/nulls','main',0,'{\"pr_review\":null,\"issue_triage\":null,\"pr_review_scope\":null,\"ci_fail\":\"signal\"}',1,1);
             INSERT INTO source_settings(connection_id,workspace_id,types,updated)
               VALUES('con_1','default','not-json',1),
                     ('con_2','default','[]',1),
                     ('con_3','default','{}',1);",
        )
        .unwrap();
    }

    let edge_store = Store::open(&edge_path, NoPublisher).unwrap();
    assert_eq!(
        edge_store.schema_compat().unwrap().schema,
        db::SCHEMA_VERSION
    );
    let c = Connection::open(&edge_path).unwrap();
    let empty_settings: String = c
        .query_row(
            "SELECT settings FROM gh_repos WHERE id = 'ghr_empty'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(empty_settings, "{}");

    let nulls_settings: String = c
        .query_row(
            "SELECT settings FROM gh_repos WHERE id = 'ghr_nulls'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&nulls_settings).unwrap(),
        json!({"ci_fail": "signal"})
    );

    for (conn_id, expected) in [("con_1", "not-json"), ("con_2", "[]"), ("con_3", "{}")] {
        let actual: String = c
            .query_row(
                "SELECT types FROM source_settings WHERE connection_id = ?1",
                [conn_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(actual, expected, "{conn_id}");
    }
}
