//! 174: mark already-invalidated open decision cards due via `wait_deadline` so the startup
//! `decisions.expire` sweep closes them through the normal expiry path without deleting rows.

use rusqlite::{Connection, params};
use steve_store::{NoPublisher, Store, db};
use steve_types::{BOT_NOTICE_PROPOSAL_WAIT_MS, GH_CI_RERUN};

const START: i64 = 1_700_000_000_000;
const SEVEN_DAYS_MS: i64 = 7 * 86_400_000;

#[test]
fn migration_174_marks_stale_open_cards_due_and_is_idempotent() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("bot_notice_proposal") && sql.contains("ci_failure_proposal"))
        .expect("174.sql registered in MIGRATIONS");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_174.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    let dead_long = START + SEVEN_DAYS_MS;
    let dead_short = START + 3_600_000;

    let bot_auto = serde_json::json!({
        "code": "bot_notice_proposal",
        "space_id": "sp_1",
        "space_name": "Ops Alerts",
        "sender_id": "bot_1",
        "sender_name": "AlertBot",
        "kind_key": "alarm",
        "bot_notices": "auto",
        "total_count": 3,
        "first_at": START,
        "last_at": START + 1000,
        "recent": []
    })
    .to_string();
    let bot_auto_short = bot_auto.clone();
    let bot_item_long = serde_json::json!({
        "code": "bot_notice_proposal",
        "space_id": "sp_2",
        "space_name": "Release Bot",
        "sender_id": "bot_2",
        "sender_name": "Rel",
        "kind_key": "alarm",
        "bot_notices": "item",
        "total_count": 1,
        "first_at": START,
        "last_at": START,
        "recent": []
    })
    .to_string();
    let bot_item_short = bot_item_long.clone();

    let pr_prompt = |number: i64, sha: &str| {
        serde_json::json!({
            "code": "ci_failure_proposal",
            "repo": "Acme/Widget",
            "target": { "kind": "pull_request", "number": number, "title": "Fix", "branch": "feat" },
            "head_sha": sha,
            "failed": [{ "name": "rust-test", "conclusion": "failure" }],
            "category": "infrastructure",
            "suggested_action": "rerun_failed_jobs"
        })
        .to_string()
    };
    let branch_prompt = |sha: &str| {
        serde_json::json!({
            "code": "ci_failure_proposal",
            "repo": "acme/widget",
            "target": { "kind": "branch", "name": "main" },
            "head_sha": sha,
            "failed": [{ "name": "ci-gate", "conclusion": "failure" }],
            "category": "code_failure",
            "suggested_action": "fix_code"
        })
        .to_string()
    };

    let expected_row_count;
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);
             INSERT INTO parties(id,workspace_id,type,name,created_by,created,updated)
               VALUES('pty_1','default','org','Org','usr_1',1,1);
             INSERT INTO accounts(id,workspace_id,system_id,family,party_id,kind,handle,handle_display,display_name,verified,confidence,source,source_label,created,updated)
               VALUES('acc_1','default','github','github','pty_1','app_bot','bot','bot','bot',1,1.0,'connect','',1,1);
             INSERT INTO connections(id,workspace_id,account_id,adapter,auth,granted_scopes,caps,disabled_caps,status,health,config,created_by,revision,created,updated)
               VALUES('con_1','default','acc_1','github_app','none','[]','[]','[]','ok','{}','{}','usr_1',1,1,1);
             INSERT INTO spaces(id,workspace_id,system_id,kind,external_id,name,created,updated)
               VALUES('sp_msg','default','feishu','group','oc_1','Team',1,1);
             INSERT INTO gh_repos(id,workspace_id,connection_id,gh_id,owner,name,full_name,default_branch,private,ingest,poll_state,settings,enabled,revision,created,updated)
               VALUES
                 ('ghr_1','default','con_1',1,'acme','widget','acme/widget','main',0,'poll','{\"default_branch_head_sha\":\"sha_main_live\"}','{}',1,1,1,1),
                 ('ghr_2','default','con_1',2,'acme','failing-branch','acme/failing-branch','main',0,'poll','{\"default_branch_head_sha\":\"sha_main_still_bad\"}','{}',1,1,1,1);",
        )
        .unwrap();

        // Channel messages for fail/chan_message cases.
        for (id, status, dec_id) in [
            ("cm_sent", "sent", Some("d_fail_sent")),
            ("cm_discarded", "discarded", Some("d_fail_discarded")),
            ("cm_draft", "draft", Some("d_fail_draft")),
            ("cm_relinked", "failed", Some("d_fail_current")),
            ("cm_active", "unknown", Some("d_fail_active")),
        ] {
            c.execute(
                "INSERT INTO chan_messages(id,workspace_id,space_id,direction,text,status,decision_id,created,seen_by)
                 VALUES(?1,'default','sp_msg','out','hi',?2,?3,1,0)",
                params![id, status, dec_id],
            )
            .unwrap();
        }

        // PRs and checks for CI cases.
        c.execute_batch(
            "INSERT INTO gh_prs(id,workspace_id,repo_id,number,gh_id,title,url,state,draft,head_ref,head_sha,base_ref,author_login,checks_state,review_state,created,updated) VALUES
               ('pr_1','default','ghr_1',1,101,'Merged','','merged',0,'f1','sha_1','main','me','failure','none',1,1),
               ('pr_2','default','ghr_1',2,102,'Closed','','closed',0,'f2','sha_2','main','me','failure','none',1,1),
               ('pr_3','default','ghr_1',3,103,'Superseded','','open',0,'f3','sha_3_new','main','me','failure','none',1,1),
               ('pr_4','default','ghr_1',4,104,'Passed','','open',0,'f4','sha_4','main','me','success','none',1,1),
               ('pr_5','default','ghr_1',5,105,'StillFailing','','open',0,'f5','sha_5','main','me','failure','none',1,1);
             INSERT INTO gh_checks(repo_id,workspace_id,head_sha,kind,ext_id,name,status,conclusion,url,updated,completed) VALUES
               ('ghr_1','default','sha_main_live','check_run','chk_1','ci-gate','completed','failure','',10,10),
               ('ghr_1','default','sha_main_live','check_run','chk_2','ci-gate','completed','success','',20,20),
               ('ghr_2','default','sha_main_still_bad','check_run','chk_3','ci-gate','completed','failure','',10,10);",
        )
        .unwrap();

        let insert_dec = |id: &str,
                          kind: &str,
                          subj_ty: &str,
                          subj_id: &str,
                          item_id: Option<&str>,
                          q: &str,
                          tpl: Option<&str>,
                          deadline: i64| {
            c.execute(
                "INSERT INTO decisions
                 (id,workspace_id,kind,subject_type,subject_id,item_id,question,draft,options,status,requested_by,created,wait_owner,wait_started_at,wait_deadline,wait_on_timeout)
                 VALUES(?1,'default',?2,?3,?4,?5,?6,'{}','[]','open','steve',1,'owner',?7,?8,'close')",
                params![id, kind, subj_ty, subj_id, item_id, q, START, deadline],
            )
            .unwrap();
            if let Some(tpl_json) = tpl {
                c.execute(
                    "UPDATE decisions SET question_template = ?2 WHERE id = ?1",
                    params![id, tpl_json],
                )
                .unwrap();
            }
        };

        insert_dec(
            "d_bot_auto",
            "propose",
            "item",
            "ST-A",
            Some("ST-A"),
            "",
            Some(&bot_auto),
            dead_long,
        );
        insert_dec(
            "d_bot_auto_short",
            "propose",
            "item",
            "ST-A2",
            Some("ST-A2"),
            "",
            Some(&bot_auto_short),
            dead_short,
        );
        insert_dec(
            "d_bot_item_long",
            "propose",
            "item",
            "ST-B",
            Some("ST-B"),
            "",
            Some(&bot_item_long),
            dead_long,
        );
        insert_dec(
            "d_bot_item_short",
            "propose",
            "item",
            "ST-C",
            Some("ST-C"),
            "",
            Some(&bot_item_short),
            dead_short,
        );

        insert_dec(
            "d_fail_sent",
            "fail",
            "chan_message",
            "cm_sent",
            None,
            "failed",
            None,
            dead_long,
        );
        insert_dec(
            "d_fail_discarded",
            "fail",
            "chan_message",
            "cm_discarded",
            None,
            "failed",
            None,
            dead_long,
        );
        insert_dec(
            "d_fail_draft",
            "fail",
            "chan_message",
            "cm_draft",
            None,
            "failed",
            None,
            dead_long,
        );
        insert_dec(
            "d_fail_missing",
            "fail",
            "chan_message",
            "cm_missing",
            None,
            "failed",
            None,
            dead_long,
        );
        insert_dec(
            "d_fail_old_link",
            "fail",
            "chan_message",
            "cm_relinked",
            None,
            "failed",
            None,
            dead_long,
        );
        insert_dec(
            "d_fail_current",
            "fail",
            "chan_message",
            "cm_relinked",
            None,
            "failed",
            None,
            dead_long,
        );
        insert_dec(
            "d_fail_active",
            "fail",
            "chan_message",
            "cm_active",
            None,
            "failed",
            None,
            dead_long,
        );

        let p1 = pr_prompt(1, "sha_1");
        let p2 = pr_prompt(2, "sha_2");
        let p3 = pr_prompt(3, "sha_3_old");
        let p4 = pr_prompt(4, "sha_4");
        let p5 = pr_prompt(5, "sha_5");
        let bm_sup = branch_prompt("sha_main_old");
        let bm_passed = branch_prompt("sha_main_live");
        let bm_bad_repo = serde_json::json!({
            "code": "ci_failure_proposal",
            "repo": "acme/failing-branch",
            "target": { "kind": "branch", "name": "main" },
            "head_sha": "sha_main_still_bad",
            "failed": [{ "name": "ci-gate", "conclusion": "failure" }],
            "category": "code_failure",
            "suggested_action": "fix_code"
        })
        .to_string();

        insert_dec(
            "d_ci_pr_merged",
            "propose",
            GH_CI_RERUN,
            "k1",
            None,
            "",
            Some(&p1),
            dead_long,
        );
        insert_dec(
            "d_ci_pr_closed",
            "propose",
            "item",
            "ST-P2",
            Some("ST-P2"),
            "",
            Some(&p2),
            dead_long,
        );
        insert_dec(
            "d_ci_pr_superseded",
            "propose",
            GH_CI_RERUN,
            "k3",
            None,
            "",
            Some(&p3),
            dead_long,
        );
        insert_dec(
            "d_ci_pr_passed",
            "propose",
            "item",
            "ST-P4",
            Some("ST-P4"),
            "",
            Some(&p4),
            dead_long,
        );
        insert_dec(
            "d_ci_pr_failing",
            "propose",
            GH_CI_RERUN,
            "k5",
            None,
            "",
            Some(&p5),
            dead_long,
        );
        insert_dec(
            "d_ci_br_superseded",
            "propose",
            GH_CI_RERUN,
            "kb1",
            None,
            "",
            Some(&bm_sup),
            dead_long,
        );
        insert_dec(
            "d_ci_br_passed",
            "propose",
            "item",
            "ST-B2",
            Some("ST-B2"),
            "",
            Some(&bm_passed),
            dead_long,
        );
        insert_dec(
            "d_ci_br_failing",
            "propose",
            GH_CI_RERUN,
            "kb_bad",
            None,
            "",
            Some(&bm_bad_repo),
            dead_long,
        );
        // Bypass `decisions.question_template`'s `json_valid` CHECK constraint from 124.sql solely to
        // seed a corrupt legacy row and verify 174.sql's `json_valid(...)` guard skips it safely.
        c.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        insert_dec(
            "d_ci_bad_json",
            "propose",
            GH_CI_RERUN,
            "k_bad",
            None,
            "",
            Some("{not-json"),
            dead_long,
        );
        c.pragma_update(None, "ignore_check_constraints", false)
            .unwrap();

        expected_row_count = c
            .query_row("SELECT count(*) FROM decisions", [], |r| r.get::<_, i64>(0))
            .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
    drop(store);

    let check_state = |db_path: &std::path::Path| {
        let c = Connection::open(db_path).unwrap();
        let total: i64 = c
            .query_row("SELECT count(*) FROM decisions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            total, expected_row_count,
            "174.sql must never delete decisions"
        );

        let bad_order: i64 = c
            .query_row(
                "SELECT count(*) FROM decisions WHERE wait_deadline < wait_started_at",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bad_order, 0, "wait_deadline >= wait_started_at must hold");

        let deadline_of = |id: &str| -> i64 {
            c.query_row(
                "SELECT wait_deadline FROM decisions WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };

        assert_eq!(
            deadline_of("d_bot_auto"),
            START + BOT_NOTICE_PROPOSAL_WAIT_MS
        );
        assert_eq!(deadline_of("d_bot_auto_short"), dead_short);
        assert_eq!(
            deadline_of("d_bot_item_long"),
            START + BOT_NOTICE_PROPOSAL_WAIT_MS
        );
        assert_eq!(deadline_of("d_bot_item_short"), dead_short);

        assert_eq!(deadline_of("d_fail_sent"), START);
        assert_eq!(deadline_of("d_fail_discarded"), START);
        assert_eq!(deadline_of("d_fail_draft"), START);
        assert_eq!(deadline_of("d_fail_missing"), START);
        assert_eq!(deadline_of("d_fail_old_link"), START);
        assert_eq!(deadline_of("d_fail_current"), dead_long);
        assert_eq!(deadline_of("d_fail_active"), dead_long);

        assert_eq!(deadline_of("d_ci_pr_merged"), START);
        assert_eq!(deadline_of("d_ci_pr_closed"), START);
        assert_eq!(deadline_of("d_ci_pr_superseded"), START);
        assert_eq!(deadline_of("d_ci_pr_passed"), START);
        assert_eq!(deadline_of("d_ci_pr_failing"), dead_long);
        assert_eq!(deadline_of("d_ci_br_superseded"), START);
        assert_eq!(deadline_of("d_ci_br_passed"), START);
        assert_eq!(deadline_of("d_ci_br_failing"), dead_long);
        assert_eq!(deadline_of("d_ci_bad_json"), dead_long);
    };

    check_state(&path);

    // Idempotency: re-running 174.sql directly changes zero rows and preserves state.
    {
        let c = Connection::open(&path).unwrap();
        let before_total = c.total_changes();
        c.execute_batch(db::MIGRATIONS[before]).unwrap();
        assert_eq!(c.total_changes() - before_total, 0);
    }
    let store_again = Store::open(&path, NoPublisher).unwrap();
    drop(store_again);
    check_state(&path);
}
