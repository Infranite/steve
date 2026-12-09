//! HTTP route contracts for deterministic repository-to-project subject categorization and
//! unfiltered retention of `bot` and `other` subjects on `GET /kb/subjects` and
//! `GET /kb/subjects/{type}/{id}`.

use serde_json::{Value, json};
use steve_knowledge::Knowledge;
use steve_knowledge::memory_file;
use steve_modules::contacts::service as contacts;
use steve_modules::testkit::{ME, TestEnv, WS, call, caller};
use steve_store::base::{Level, Visibility};
use steve_store::knowledge::{Documents, NewDoc, SourceRole, WriteMode};
use steve_store::testkit::knowledge as fixture;

fn find_subject<'a>(items: &'a [Value], kind: &str, id: &str) -> &'a Value {
    items
        .iter()
        .find(|row| row["type"] == kind && row["id"] == id)
        .unwrap_or_else(|| panic!("missing subject ({kind}, {id}) in {items:?}"))
}

fn assert_null_project_id(row: &Value) {
    assert!(
        row.get("project_id").is_some_and(Value::is_null),
        "expected explicit `project_id: null`, got {row}"
    );
}

#[tokio::test]
async fn repo_subjects_map_to_linked_projects_and_retain_bot_and_other_entries() {
    let env = TestEnv::new(|_| {});
    let kb = Knowledge::new(|_| {});
    let mem_dir = env.dir.path().join("repo_subjects_memory");
    std::fs::create_dir_all(&mem_dir).unwrap();
    kb.set_folder_policy(steve_knowledge::FolderPolicy::new(
        env.dir.path(),
        env.dir.path().join("steve_home"),
    ));
    let app = steve_knowledge::routes(kb).with_state(env.modules.clone());
    let who = caller(WS, ME);
    let _ = contacts::start(&env.modules, &who).unwrap();
    fixture::seed_repo_subject_fixtures(env.store()).unwrap();

    let now = env.modules.clock.now();
    let files: &[(&str, &str, &str)] = &[
        (
            "kd_repo_linked",
            "repos/ghr_linked.md",
            "## Facts\n\n- Uses workspace release tags for builds\n",
        ),
        (
            "kd_repo_fullname",
            "repos/widget_alias.md",
            "---\nsubject_type: repo\nsubject_id: Acme/Widget\n---\n\n## Facts\n\n- Requires signed release commits\n",
        ),
        (
            "kd_project_atlas",
            "projects/prj_atlas.md",
            "## Facts\n\n- Core platform service roadmap\n",
        ),
        (
            "kd_repo_unbound",
            "repos/ghr_unbound.md",
            "## Facts\n\n- Experimental repository without a linked project\n",
        ),
        (
            "kd_repo_bare",
            "repos/widget.md",
            "## Facts\n\n- Bare filename must never match acme/widget\n",
        ),
        (
            "kd_repo_dup_name",
            "repos/dup_by_name.md",
            "---\nsubject_type: repo\nsubject_id: acme/dup\n---\n\n## Facts\n\n- Ambiguous full_name stays unclassified\n",
        ),
        (
            "kd_repo_dup_id",
            "repos/ghr_dup_a.md",
            "## Facts\n\n- Primary repository id stays unambiguous\n",
        ),
        (
            "kd_repo_cross_prj",
            "repos/ghr_cross_prj.md",
            "## Facts\n\n- Cross-workspace project link must be ignored\n",
        ),
        (
            "kd_repo_foreign",
            "repos/ghr_foreign.md",
            "## Facts\n\n- Manual reference to foreign repository id\n",
        ),
        (
            "kd_bot",
            "bots/bot_helper.md",
            "---\nsubject_type: bot\nsubject_id: bot_helper\n---\n\n## Facts\n\n- Summarizes weekly triage notes\n",
        ),
        (
            "kd_topic",
            "topics/release_cadence.md",
            "## Facts\n\n- Releases cut on Thursdays\n",
        ),
        (
            "kd_space",
            "spaces/sp_ops.md",
            "---\nsubject_type: space\nsubject_id: sp_ops\n---\n\n## Facts\n\n- On-call handoff room\n",
        ),
        (
            "kd_matter",
            "matters/mat_q4.md",
            "---\nsubject_type: matter\nsubject_id: mat_q4\n---\n\n## Facts\n\n- Launch readiness review\n",
        ),
        (
            "kd_item",
            "items/ST-42.md",
            "---\nsubject_type: item\nsubject_id: ST-42\n---\n\n## Facts\n\n- Tracking repository subject metadata\n",
        ),
    ];

    env.store()
        .write(|tx| {
            Documents(tx).insert_source(
                "ks_repo_subjects",
                WS,
                "folder",
                "Repo Subjects Memory",
                &json!({ "path": mem_dir.to_string_lossy() }),
                &Visibility::Private,
                Level::Reasoning,
                SourceRole::Memory,
                WriteMode::DirectWrite,
                ME,
                now,
            )?;
            let src = Documents(tx).source("ks_repo_subjects")?.unwrap();
            for (doc_id, rel, raw) in files {
                Documents(tx).insert_doc(
                    WS,
                    &NewDoc {
                        id: (*doc_id).to_string(),
                        source_id: src.id.clone(),
                        r#ref: (*rel).to_string(),
                        title: (*rel).to_string(),
                        mime: "text/markdown".to_string(),
                        size: raw.len() as i64,
                        created_by: ME.to_string(),
                        ..Default::default()
                    },
                    now,
                )?;
                let doc = Documents(tx).doc(doc_id)?.unwrap();
                memory_file::reconcile_memory_file(tx, &doc, &src, raw, now)?;
            }
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let (status, list_val) = call(&app, Some(&who), "GET", "/kb/subjects", None).await;
    assert_eq!(status, 200, "{list_val}");
    let items = list_val.as_array().expect("subjects array");

    // Linked repo by gh_repos.id.
    let linked = find_subject(items, "repo", "ghr_linked");
    assert_eq!(linked["name"], "acme/widget");
    assert_eq!(linked["category"], "project");
    assert_eq!(linked["project_id"], "prj_atlas");

    let (s, linked_one) = call(
        &app,
        Some(&who),
        "GET",
        "/kb/subjects/repo/ghr_linked",
        None,
    )
    .await;
    assert_eq!(s, 200, "{linked_one}");
    assert_eq!(linked_one["type"], "repo");
    assert_eq!(linked_one["id"], "ghr_linked");
    assert_eq!(linked_one["name"], "acme/widget");
    assert_eq!(linked_one["category"], "project");
    assert_eq!(linked_one["project_id"], "prj_atlas");

    // Linked repo by mixed-case front-matter owner/name.
    let by_name = find_subject(items, "repo", "Acme/Widget");
    assert_eq!(by_name["name"], "acme/widget");
    assert_eq!(by_name["category"], "project");
    assert_eq!(by_name["project_id"], "prj_atlas");

    let (s, by_name_one) = call(
        &app,
        Some(&who),
        "GET",
        "/kb/subjects/repo/Acme%2FWidget",
        None,
    )
    .await;
    assert_eq!(s, 200, "{by_name_one}");
    assert_eq!(by_name_one["type"], "repo");
    assert_eq!(by_name_one["id"], "Acme/Widget");
    assert_eq!(by_name_one["name"], "acme/widget");
    assert_eq!(by_name_one["category"], "project");
    assert_eq!(by_name_one["project_id"], "prj_atlas");

    // Linked repo entries do not collapse or erase the separate `project:prj_atlas` subject.
    let atlas = find_subject(items, "project", "prj_atlas");
    assert_eq!(atlas["name"], "Atlas");
    assert_eq!(atlas["category"], "project");
    assert_null_project_id(atlas);

    // Unbound repo resolves display full_name but stays in `other`.
    let unbound = find_subject(items, "repo", "ghr_unbound");
    assert_eq!(unbound["name"], "acme/sandbox");
    assert_eq!(unbound["category"], "other");
    assert_null_project_id(unbound);

    let (s, unbound_one) = call(
        &app,
        Some(&who),
        "GET",
        "/kb/subjects/repo/ghr_unbound",
        None,
    )
    .await;
    assert_eq!(s, 200, "{unbound_one}");
    assert_eq!(unbound_one["name"], "acme/sandbox");
    assert_eq!(unbound_one["category"], "other");
    assert_null_project_id(&unbound_one);

    // Bare repository name without owner/ never matches `acme/widget`.
    let bare = find_subject(items, "repo", "widget");
    assert_eq!(bare["category"], "other");
    assert_null_project_id(bare);
    assert_ne!(bare["name"], "acme/widget");

    // Duplicate case-insensitive full_name fails closed; exact id still resolves.
    let dup_name = find_subject(items, "repo", "acme/dup");
    assert_eq!(dup_name["category"], "other");
    assert_null_project_id(dup_name);
    let dup_id = find_subject(items, "repo", "ghr_dup_a");
    assert_eq!(dup_id["name"], "acme/dup");
    assert_eq!(dup_id["category"], "project");
    assert_eq!(dup_id["project_id"], "prj_dup");

    // Cross-workspace project_id is stripped while keeping the same-workspace full_name.
    let cross_prj = find_subject(items, "repo", "ghr_cross_prj");
    assert_eq!(cross_prj["name"], "acme/cross");
    assert_eq!(cross_prj["category"], "other");
    assert_null_project_id(cross_prj);

    // Manual reference to a foreign workspace repository never leaks foreign full_name or project.
    let foreign = find_subject(items, "repo", "ghr_foreign");
    assert_eq!(foreign["category"], "other");
    assert_null_project_id(foreign);
    assert!(!foreign.to_string().contains("otherorg/secret"));
    assert!(!foreign.to_string().contains("prj_foreign"));

    let (s, foreign_one) = call(
        &app,
        Some(&who),
        "GET",
        "/kb/subjects/repo/ghr_foreign",
        None,
    )
    .await;
    assert_eq!(s, 200, "{foreign_one}");
    assert_eq!(foreign_one["category"], "other");
    assert_null_project_id(&foreign_one);
    assert!(!foreign_one.to_string().contains("otherorg/secret"));
    assert!(!foreign_one.to_string().contains("prj_foreign"));

    // Foreign workspace repository without local memories returns 404.
    for path in [
        "/kb/subjects/repo/ghr_foreign_nomem",
        "/kb/subjects/repo/otherorg%2Fhidden",
    ] {
        let (s, body) = call(&app, Some(&who), "GET", path, None).await;
        assert_eq!(s, 404, "path={path} body={body}");
    }

    // `bot` and all `other` subject kinds remain present verbatim with explicit `project_id: null`.
    for (kind, id, expected_cat, expected_name) in [
        ("bot", "bot_helper", "bot", Some("Helper Bot")),
        ("topic", "release_cadence", "other", None),
        ("space", "sp_ops", "other", Some("Ops Room")),
        ("matter", "mat_q4", "other", Some("Q4 Launch")),
        ("item", "ST-42", "other", Some("Wire repo subjects")),
        ("repo", "ghr_unbound", "other", Some("acme/sandbox")),
    ] {
        let row = find_subject(items, kind, id);
        assert_eq!(row["category"], expected_cat, "row={row}");
        assert_null_project_id(row);
        if let Some(name) = expected_name {
            assert_eq!(row["name"], name, "row={row}");
        }
    }
}
