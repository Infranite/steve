//! 191: Change-request review/merge pipeline state & timeline, project review settings,
//! and item delivery payloads (#728).

use rusqlite::Connection;
use serde_json::json;
use steve_store::{
    NoPublisher, Store, StoreError, change_requests::ChangeRequests, db, item_delivery, projects,
};
use steve_types::{ChangeRequestStage, PreMergeCheckRule};

#[test]
fn migration_191_adds_change_request_tables_project_cols_and_delivery_payloads() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE change_request_states"))
        .expect("191.sql migration registered");
    assert_eq!(idx + 1, 191, "migration 191 must live at index 190 (v191)");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_191.sqlite3");
    db::testkit::migrate_to(&path, idx).unwrap();

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1),('ws2','Second',1);
             INSERT INTO projects(id,workspace_id,name,description,device_id,path,kind,worktree,created,updated)
               VALUES('prj_old','default','App','','hub','/tmp/app','git',1,1,1);",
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

    let proj = store.projects().get("prj_old").unwrap().unwrap();
    assert_eq!(proj.review_skill_id, None);
    assert!(proj.pre_merge_checks.is_empty());

    let updated = store
        .projects()
        .patch(
            "prj_old",
            &steve_store::ProjectPatch {
                review_skill_id: Some(Some("sk_custom".into())),
                pre_merge_checks: Some(vec![PreMergeCheckRule::ReviewRequirement {
                    name: "ui".into(),
                    path_globs: vec!["web/src/**".into()],
                    instruction: "Check quiet UI".into(),
                }]),
                ..Default::default()
            },
            "usr_1",
        )
        .unwrap();
    assert_eq!(updated.review_skill_id.as_deref(), Some("sk_custom"));
    assert_eq!(updated.pre_merge_checks.len(), 1);

    store
        .write(|w| {
            item_delivery::record_payload(w, "ST-1", 1, "shipped", Some(&json!({"ok": true})), 50)?;
            ChangeRequests(w).claim_head_for_review(
                "default",
                "github",
                "ghr_1",
                "github:ghr_1:7",
                7,
                "sha_1",
                None,
                54,
            )?;
            ChangeRequests(w).claim_head_for_review(
                "ws2",
                "github",
                "ghr_1",
                "github:ghr_1:7",
                7,
                "sha_2",
                None,
                55,
            )?;
            ChangeRequests(w).append_timeline(
                "default",
                "github:ghr_1:7",
                ChangeRequestStage::WaitingCi,
                "queued",
                "Waiting for CI",
                &json!({}),
                Some("abc123"),
                "steve",
                55,
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    store
        .read(|r| {
            let rev = projects::review_settings(r, "default", "prj_old")?.unwrap();
            assert_eq!(rev.review_skill_id.as_deref(), Some("sk_custom"));
            assert_eq!(rev.pre_merge_checks.len(), 1);
            let p = item_delivery::payload(r, "ST-1")?.unwrap();
            assert_eq!(p.summary, "shipped");
            assert_eq!(p.result, Some(json!({"ok": true})));
            assert_eq!(
                ChangeRequests(r)
                    .get("default", "github:ghr_1:7")?
                    .unwrap()
                    .head_sha,
                "sha_1"
            );
            assert_eq!(
                ChangeRequests(r)
                    .get("ws2", "github:ghr_1:7")?
                    .unwrap()
                    .head_sha,
                "sha_2"
            );
            let tl = ChangeRequests(r).timeline("default", "github:ghr_1:7")?;
            assert_eq!(tl.len(), 1);
            assert_eq!(tl[0].stage, ChangeRequestStage::WaitingCi);
            Ok::<_, StoreError>(())
        })
        .unwrap();
}
