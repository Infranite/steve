//! 165: rewrite retired `CiFailureCategory::Timeout` (`"timeout"`) to `"infrastructure"`
//! in persisted `decisions.question_template` payloads so `CiFailureCategory::Timeout` can be removed
//! without keeping legacy deserialization bridges.

use rusqlite::{Connection, params};
use steve_store::{NoPublisher, Store, Views, db};
use steve_types::{
    CiFailureCategory, CiFailureTarget, CiSuggestedAction, DecisionPrompt, DecisionStatus, Said,
};

#[test]
fn migration_165_rewrites_ci_failure_timeout_category_to_infrastructure() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("json_set(question_template, '$.category', 'infrastructure')"))
        .expect("165.sql ci_failure_proposal timeout migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_165.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    let timeout_compact = r#"{"code":"ci_failure_proposal","repo":"acme/widget","target":{"kind":"pull_request","number":42,"title":"Keep \"category\":\"timeout\" literal"},"head_sha":"0123456789abcdef","url":"https://github.com/acme/widget/pull/42","failed":[{"name":"rust-test","conclusion":"timed_out"}],"category":"timeout","suggested_action":"rerun_failed_jobs"}"#;
    let timeout_spaced = r#"{
  "code": "ci_failure_proposal",
  "repo": "acme/widget",
  "target": { "kind": "branch", "name": "main" },
  "failed": [{ "name": "slow-job", "conclusion": "cancelled" }],
  "category": "timeout",
  "suggested_action": "investigate"
}"#;
    let code_failure_json = r#"{"code":"ci_failure_proposal","repo":"acme/widget","target":{"kind":"branch","name":"main"},"failed":[{"name":"unit","conclusion":"failure"}],"category":"code_failure","suggested_action":"fix_code"}"#;
    let infra_json = r#"{"code":"ci_failure_proposal","repo":"acme/widget","target":{"kind":"branch","name":"main"},"failed":[{"name":"runner","conclusion":"cancelled"}],"category":"infrastructure","suggested_action":"rerun_failed_jobs"}"#;
    let unknown_json = r#"{"code":"ci_failure_proposal","repo":"acme/widget","target":{"kind":"branch","name":"main"},"failed":[{"name":"gate","conclusion":"failure"}],"category":"unknown","suggested_action":"fix_code"}"#;
    let other_prompt_json = r#"{"code":"turn_repeated_failure"}"#;

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);")
            .unwrap();
        let insert = "INSERT INTO decisions
            (id,workspace_id,kind,subject_type,subject_id,question,draft,options,status,requested_by,created,question_template)
            VALUES(?1,'default','propose','github_repo','repo_1',?2,'{}','[]',?3,'github',100,?4)";
        c.execute(
            insert,
            params!["d_timeout_compact", "", "open", Some(timeout_compact)],
        )
        .unwrap();
        c.execute(
            insert,
            params!["d_timeout_spaced", "", "resolved", Some(timeout_spaced)],
        )
        .unwrap();
        c.execute(
            insert,
            params!["d_code", "", "open", Some(code_failure_json)],
        )
        .unwrap();
        c.execute(insert, params!["d_infra", "", "open", Some(infra_json)])
            .unwrap();
        c.execute(insert, params!["d_unknown", "", "open", Some(unknown_json)])
            .unwrap();
        c.execute(
            insert,
            params!["d_other_code", "", "open", Some(other_prompt_json)],
        )
        .unwrap();
        c.execute(
            insert,
            params!["d_null", "Plain question", "open", Option::<&str>::None],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
    assert!(
        serde_json::from_str::<CiFailureCategory>("\"timeout\"").is_err(),
        "CiFailureCategory::Timeout must be completely removed with no deserialization shim"
    );

    let d_compact = store
        .decisions()
        .get("d_timeout_compact")
        .unwrap()
        .expect("d_timeout_compact present");
    assert_eq!(d_compact.status, DecisionStatus::Open);
    match d_compact.question_template.as_ref() {
        Some(DecisionPrompt::CiFailureProposal {
            target: CiFailureTarget::PullRequest { number, title, .. },
            category,
            suggested_action,
            ..
        }) => {
            assert_eq!(*number, 42);
            assert_eq!(
                title.as_deref(),
                Some(r#"Keep "category":"timeout" literal"#)
            );
            assert_eq!(*category, CiFailureCategory::Infrastructure);
            assert_eq!(*suggested_action, CiSuggestedAction::RerunFailedJobs);
        }
        other => panic!("unexpected prompt for d_timeout_compact: {other:?}"),
    }

    let d_spaced = store
        .decisions()
        .get("d_timeout_spaced")
        .unwrap()
        .expect("d_timeout_spaced present");
    assert_eq!(d_spaced.status, DecisionStatus::Resolved);
    match d_spaced.question_template.as_ref() {
        Some(DecisionPrompt::CiFailureProposal {
            category,
            suggested_action,
            ..
        }) => {
            assert_eq!(*category, CiFailureCategory::Infrastructure);
            assert_eq!(*suggested_action, CiSuggestedAction::Investigate);
        }
        other => panic!("unexpected prompt for d_timeout_spaced: {other:?}"),
    }

    let views = store
        .read(|r| {
            r.decision_views().of(
                "default",
                &[
                    "d_timeout_compact".to_owned(),
                    "d_timeout_spaced".to_owned(),
                    "d_code".to_owned(),
                    "d_infra".to_owned(),
                    "d_unknown".to_owned(),
                    "d_other_code".to_owned(),
                    "d_null".to_owned(),
                ],
            )
        })
        .unwrap();
    assert_eq!(views.len(), 7);
    let compact_view = views
        .iter()
        .find(|v| v.id.as_str() == "d_timeout_compact")
        .unwrap();
    assert!(matches!(
        &compact_view.question,
        Said::Key {
            template: DecisionPrompt::CiFailureProposal {
                category: CiFailureCategory::Infrastructure,
                ..
            }
        }
    ));

    let c = Connection::open(&path).unwrap();
    let raw = |id: &str| -> Option<String> {
        c.query_row(
            "SELECT question_template FROM decisions WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(raw("d_code").as_deref(), Some(code_failure_json));
    assert_eq!(raw("d_infra").as_deref(), Some(infra_json));
    assert_eq!(raw("d_unknown").as_deref(), Some(unknown_json));
    assert_eq!(raw("d_other_code").as_deref(), Some(other_prompt_json));
    assert_eq!(raw("d_null"), None);
}
