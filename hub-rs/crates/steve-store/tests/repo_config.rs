#![allow(clippy::unit_arg, clippy::cloned_ref_to_slice_refs)] // terse assertions in tests
//! Workspaces, users, auth, settings, counters, bots, memories, projects, tags, devices, links.

use steve_store::testkit::SqliteFixtures;
mod common;

use common::*;
use serde_json::{Map, json};
use steve_store::*;

fn steve(s: &Store) {
    let b = NewBot {
        name: "Steve".into(),
        harness: "claude-code".into(),
        role: Some("你的助手".into()),
        avatar: Some(Avatar {
            color: Some("#7aa7c7".into()),
            round: Some(70.into()),
            accessory: None,
        }),
        ..Default::default()
    };
    s.bots().seed("steve", true, &b, WS).unwrap();
}

#[test]
fn reasoning_effort_persists_and_can_be_reset_to_default() {
    let t = fresh();
    let s = &t.store;
    let bot = s
        .bots()
        .create(
            WS,
            &NewBot {
                name: "思考".into(),
                harness: "codex".into(),
                reasoning_effort: steve_types::ReasoningEffort::High,
                ..Default::default()
            },
            "me",
        )
        .unwrap()
        .unwrap();
    assert_eq!(bot.reasoning_effort, steve_types::ReasoningEffort::High);
    let updated = s
        .bots()
        .patch(
            &bot.id,
            &BotPatch {
                reasoning_effort: Some(steve_types::ReasoningEffort::Low),
                ..Default::default()
            },
            "me",
        )
        .unwrap()
        .unwrap();
    assert_eq!(updated.reasoning_effort, steve_types::ReasoningEffort::Low);
    s.bots()
        .patch(
            &bot.id,
            &BotPatch {
                reasoning_effort: Some(steve_types::ReasoningEffort::Default),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    assert_eq!(
        s.bots().get(&bot.id).unwrap().unwrap().reasoning_effort,
        steve_types::ReasoningEffort::Default
    );
}

#[test]
fn helpers() {
    let id = uid("ses");
    assert!(
        id.starts_with("ses_") && id.len() == 20 && id[4..].chars().all(|c| c.is_ascii_hexdigit())
    );
    assert_eq!(
        sha("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert!(now() > 1_700_000_000_000);
}

#[test]
fn ensure_workspace_renames_and_carries_counter() {
    let t = fresh();
    let s = &t.store;
    s.fixture_write(|c| {
        c.execute_batch("UPDATE workspaces SET name = '默认工作空间'; INSERT INTO counters VALUES ('default', 'item', 5), ('*', 'item:ST', 9);")?;
        Ok(())
    })
    .unwrap();
    s.ensure_workspace().unwrap();
    let ws = s.workspaces().get(WS).unwrap().unwrap();
    assert_eq!(
        (
            ws.name.as_str(),
            ws.item_prefix.as_str(),
            ws.description.as_str()
        ),
        ("个人", "ST", "")
    );
    assert_eq!(
        s.peek_counter("item:ST").unwrap(),
        9,
        "carry-over keeps the larger value"
    );
    s.fixture_write(|c| {
        Ok(assert_eq!(
            count(
                c,
                "SELECT count(*) FROM counters WHERE workspace_id = 'default'"
            ),
            0
        ))
    })
    .unwrap();
    s.ensure_workspace().unwrap();
    assert_eq!(s.workspaces().all().unwrap().len(), 1);
}

#[test]
fn workspaces_users_auth() {
    let t = fresh();
    let s = &t.store;
    assert_eq!(s.users().count().unwrap(), 0);
    let me = s
        .users()
        .create("sub-1", "Lee", Some("lee@example.com"), "owner")
        .unwrap();
    assert_eq!(
        t.events.take(),
        vec![
            steve_types::DomainEvent::from(steve_types::ConfigEvent::Workspace {
                id: WS.into(),
                ws: WS.into(),
            })
            .into()
        ],
        "the new owner makes the workspace visible to projections"
    );
    assert_eq!(s.users().by_subject("sub-1").unwrap().unwrap().id, me);
    assert_eq!(s.users().count().unwrap(), 1);

    let w = s
        .workspaces()
        .create(
            &NewWorkspace {
                name: "工作".into(),
                item_prefix: Some("WK".into()),
                ..Default::default()
            },
            &me,
        )
        .unwrap();
    assert_eq!((w.sort, w.item_prefix.as_str()), (1, "WK"));
    assert!(
        s.read(|r| steve_store::MemberSettings(r).notify_seen_at(&w.id, &me))
            .unwrap()
            >= w.created
    );
    assert!(
        s.read(|r| steve_store::MemberSettings(r).notify_seen_at(WS, &me))
            .unwrap()
            > 0
    );
    assert!(!s.settings().all(&w.id).unwrap().contains_key("notifySeen"));
    // a new workspace comes with six item categories and six delivery tags
    let ev = t.events.take();
    assert_eq!(
        ev.last(),
        Some(&steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Config(steve_types::ConfigEvent::Workspace {
                id: {
                    let value: String = w.id.clone();
                    steve_types::WorkspaceId::from(value)
                },
                ws: w.id.clone().into()
            })
        ))
    );
    assert_eq!(
        ev.iter()
            .filter(|e| matches!(
                e,
                steve_types::BusEvent::Domain(steve_types::DomainEvent::Config(
                    steve_types::ConfigEvent::Tag { .. }
                ))
            ))
            .count(),
        12
    );
    let mine = s.workspaces().of_user(&me).unwrap();
    assert_eq!(
        mine.iter()
            .map(|m| (m.workspace.id.as_str(), m.role.as_str()))
            .collect::<Vec<_>>(),
        [(WS, "owner"), (w.id.as_str(), "owner")]
    );
    assert!(s.workspaces().is_member(&w.id, &me).unwrap());
    assert!(!s.workspaces().is_member(&w.id, "usr_x").unwrap());

    let p = s
        .workspaces()
        .patch(
            &w.id,
            &WorkspacePatch {
                description: Some("d".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!((p.name.as_str(), p.description.as_str()), ("工作", "d"));
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Config(steve_types::ConfigEvent::Workspace {
                id: {
                    let value: String = w.id.clone();
                    steve_types::WorkspaceId::from(value)
                },
                ws: w.id.clone().into()
            })
        )]
    );
    let mut ids = s.workspaces().ids().unwrap();
    ids.sort();
    assert_eq!(ids.len(), 2);

    s.auth_sessions().create(&me, "tok", 60_000).unwrap();
    s.auth_sessions().create(&me, "old", -1).unwrap();
    assert_eq!(s.auth_sessions().user("tok").unwrap().unwrap().id, me);
    assert!(s.auth_sessions().user("old").unwrap().is_none(), "expired");
    s.fixture_write(|c| {
        Ok(assert_eq!(
            count(
                c,
                &format!(
                    "SELECT count(*) FROM auth_sessions WHERE token_hash = '{}'",
                    sha("tok")
                )
            ),
            1
        ))
    })
    .unwrap();
    s.auth_sessions().drop("tok").unwrap();
    assert!(s.auth_sessions().user("tok").unwrap().is_none());

    s.audit("me", "user.create", &me, &json!({"role": "owner"}), WS)
        .unwrap();
    s.fixture_write(|c| {
        Ok(assert_eq!(
            count(
                c,
                r#"SELECT count(*) FROM audit WHERE detail = '{"role":"owner"}'"#
            ),
            1
        ))
    })
    .unwrap();
}

#[test]
fn settings() {
    let t = fresh();
    let s = &t.store;
    assert_eq!(
        s.settings().get(WS, "archDays", "30".to_string()).unwrap(),
        "30"
    );
    let mut p = Map::new();
    p.insert("archDays".into(), json!("7"));
    p.insert("handoff".into(), json!({"a": 1}));
    s.settings().set(WS, &p, "me").unwrap();
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Config(steve_types::ConfigEvent::Settings {
                id: {
                    let value: String = WS.into();
                    steve_types::WorkspaceId::from(value)
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    assert_eq!(
        s.settings().get(WS, "archDays", "30".to_string()).unwrap(),
        "7"
    );
    assert_eq!(
        s.settings().get(WS, "archDays", 0i64).unwrap(),
        0,
        "undecodable → default"
    );
    let all = s.settings().all(WS).unwrap();
    assert!(!all.contains_key("notifySeen"));
    assert!(!all.contains_key("awayH"));
    assert_eq!(
        serde_json::to_value(all).unwrap(),
        json!({"archDays": "7", "handoff": {"a": 1}})
    );
    s.fixture_write(|c| {
        c.execute("INSERT INTO settings VALUES ('default', 'bad', 'not json', 0)", [])?;
        Ok(assert_eq!(count(c, r#"SELECT count(*) FROM revisions WHERE object_type = 'settings' AND patch = '{"archDays":"7","handoff":{"a":1}}' AND version = 0"#), 1))
    })
    .unwrap();
    assert_eq!(s.settings().all(WS).unwrap()["bad"], json!(null));
}

#[test]
fn bots_seed_create_patch() {
    let t = fresh();
    let s = &t.store;
    steve(s);
    assert!(t.events.take().is_empty(), "seed publishes nothing");
    // seeding again never overwrites
    s.bots()
        .seed(
            "steve",
            true,
            &NewBot {
                name: "Other".into(),
                harness: "codex".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
    let b = s.bots().get("steve").unwrap().unwrap();
    assert_eq!(
        (
            b.name.as_str(),
            b.main,
            b.accept_mode.as_str(),
            b.proactive,
            b.revision
        ),
        ("Steve", true, "inherit", 1, 1)
    );
    let j = serde_json::to_value(&b).unwrap();
    assert_eq!(j["avatar"], json!({"color": "#7aa7c7", "round": 70}));
    assert_eq!(j["main"], json!(true));
    assert!(
        j.get("deleted").is_none() && j.get("project_dir").is_none() && j.get("worktree").is_none()
    );

    let dev = s
        .bots()
        .create(
            WS,
            &NewBot {
                name: "Dev".into(),
                harness: "codex".into(),
                ..Default::default()
            },
            "me",
        )
        .unwrap()
        .unwrap();
    assert!(!dev.main && dev.enabled && dev.id.starts_with("bot_"));
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Config(steve_types::ConfigEvent::Bot {
                id: {
                    let value: String = dev.id.clone();
                    steve_types::BotId::from(value)
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    s.fixture_write(|c| {
        Ok(assert_eq!(
            count(
                c,
                r#"SELECT count(*) FROM audit WHERE action = 'bot.create' AND detail = '{"name":"Dev"}'"#
            ),
            1
        ))
    })
    .unwrap();
    assert_eq!(
        s.bots()
            .list(Some(WS))
            .unwrap()
            .iter()
            .map(|b| b.name.as_str())
            .collect::<Vec<_>>(),
        ["Steve", "Dev"]
    );
    assert_eq!(s.bots().main().unwrap().unwrap().id, "steve");

    let p = BotPatch {
        name: Some("开发".into()),
        model: Some(None),
        enabled: Some(false),
        ..Default::default()
    };
    let after = s.bots().patch(&dev.id, &p, "me").unwrap().unwrap();
    assert_eq!(
        (after.name.as_str(), after.enabled, after.revision),
        ("开发", false, 2)
    );
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Config(steve_types::ConfigEvent::Bot {
                id: {
                    let value: String = dev.id.clone();
                    steve_types::BotId::from(value)
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    s.fixture_write(|c| {
        let (v, patch): (i64, String) = c.query_row("SELECT version, patch FROM revisions WHERE object_type = 'bot'", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert_eq!(v, 2);
        assert_eq!(patch, r#"{"before":{"name":"Dev","model":null,"enabled":true},"after":{"name":"开发","model":null,"enabled":false}}"#);
        Ok(())
    })
    .unwrap();
    // an empty patch still writes a revision row but does not bump
    assert_eq!(
        s.bots()
            .patch(&dev.id, &BotPatch::default(), "me")
            .unwrap()
            .unwrap()
            .revision,
        2
    );
    match s.bots().patch("nope", &p, "me") {
        Err(e) => assert_eq!(e.to_string(), "没有这个 Bot"),
        Ok(_) => panic!("expected an error"),
    }

    let w2 = s.workspaces().create(
        &NewWorkspace {
            name: "B".into(),
            ..Default::default()
        },
        "usr_none",
    );
    assert!(w2.is_err(), "membership needs a real user (foreign key)");
    s.fixture_write(|c| {
        Ok(c.execute(
            "INSERT INTO workspaces (id, name, created) VALUES ('w2', 'B', 1)",
            [],
        )?)
    })
    .unwrap();
    s.bots().set_workspaces(&dev.id, &["w2".into()]).unwrap();
    assert!(
        s.bots().in_workspace(&dev.id, "w2").unwrap()
            && !s.bots().in_workspace(&dev.id, WS).unwrap()
    );
    s.bots().set_workspaces(&dev.id, &[]).unwrap();
    assert!(s.bots().workspaces(&dev.id).unwrap().is_empty());
    t.events.take();

    s.bots().remove("steve").unwrap();
    assert!(
        s.bots().get("steve").unwrap().is_some(),
        "main bot cannot be removed"
    );
    s.bots().remove(&dev.id).unwrap();
    assert!(s.bots().get(&dev.id).unwrap().is_none());
    s.bots().restore(&dev.id).unwrap();
    assert!(s.bots().get(&dev.id).unwrap().unwrap().enabled);
}

#[test]
fn seed_fixups() {
    let t = fresh();
    let s = &t.store;
    s.bots()
        .seed(
            "steve",
            true,
            &NewBot {
                name: "Steve".into(),
                harness: "claude-code".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
    s.bots()
        .seed(
            "dev",
            false,
            &NewBot {
                name: "Dev".into(),
                harness: "claude-code".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
    s.bots().seed_fixups(Some("prj_1")).unwrap();
    assert_eq!(
        serde_json::to_string(&s.bots().get("steve").unwrap().unwrap().avatar).unwrap(),
        r##"{"color":"#7aa7c7","round":70}"##
    );
    let dev = s.bots().get("dev").unwrap().unwrap();
    assert_eq!(
        s.bots().default_project("dev", WS).unwrap().as_deref(),
        Some("prj_1")
    );
    assert!(dev.owner.is_none());
    assert_eq!(dev.avatar.round, Some(45.into()));
    assert!(
        s.bots()
            .patch(
                "dev",
                &BotPatch {
                    default_project: Some(Some("prj_2".into())),
                    ..Default::default()
                },
                "me",
            )
            .is_err(),
        "un-scoped Bot::patch must reject default_project"
    );
    s.bots()
        .patch_in(
            WS,
            "dev",
            &BotPatch {
                default_project: Some(Some("prj_2".into())),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    assert_eq!(
        s.bots().default_project("dev", WS).unwrap().as_deref(),
        Some("prj_2")
    );
    s.fixture_write(|c| {
        c.execute(
            "INSERT INTO workspaces (id, name, created) VALUES ('w2', 'W2', 1)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    s.bots()
        .set_workspaces("dev", &[WS.into(), "w2".into()])
        .unwrap();
    assert_eq!(s.bots().default_project("dev", "w2").unwrap(), None);
}

#[test]
fn memories() {
    let t = fresh();
    let s = &t.store;
    steve(s);
    let a = s.memories().add("steve", WS, "一", "me").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let b = s.memories().add("steve", WS, "二", "steve").unwrap();
    assert_eq!(s.memories().count("steve", WS).unwrap(), 2);
    assert_eq!(
        s.memories()
            .list("steve", WS)
            .unwrap()
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        [b.as_str(), a.as_str()]
    );
    s.memories().edit(&a, "改").unwrap();
    assert_eq!(s.memories().get(&a).unwrap().unwrap().text, "改");
    s.memories().remove(&b).unwrap();
    s.memories().remove("mem_missing").unwrap();
    s.memories().edit("mem_missing", "x").unwrap();
    let bot = steve_types::BusEvent::from(steve_types::DomainEvent::from(
        steve_types::ConfigEvent::Bot {
            ws: steve_types::WorkspaceId::from(steve_store::WS),
            id: {
                let value: String = "steve".into();
                steve_types::BotId::from(value)
            },
        },
    ));
    assert_eq!(
        t.events.take(),
        vec![bot.clone(), bot.clone(), bot.clone(), bot]
    );
    s.memories().clear(WS).unwrap();
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Config(steve_types::ConfigEvent::Bot {
                id: {
                    let value: String = "*".into();
                    steve_types::BotId::from(value)
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    s.memories().add("steve", WS, "三", "me").unwrap();
    s.memories().remove_of_bot("steve").unwrap();
    assert_eq!(s.memories().count("steve", WS).unwrap(), 0);
}

#[test]
fn projects() {
    let t = fresh();
    let s = &t.store;
    let rel = Release {
        kind: "script".into(),
        cmd: "/x/release.sh".into(),
    };
    let np = NewProject {
        name: "steve".into(),
        path: "/repo".into(),
        kind: "git".into(),
        device_id: "hub".into(),
        worktree: true,
        release: Some(rel.clone()),
        ..Default::default()
    };
    let p = s.projects().create(WS, &np).unwrap();
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Config(steve_types::ConfigEvent::Project {
                id: {
                    let value: String = p.id.clone();
                    steve_types::ProjectId::from(value)
                },
                ws: steve_types::WorkspaceId::from(steve_store::WS)
            })
        )]
    );
    let j = serde_json::to_value(&p).unwrap();
    assert_eq!(
        (
            j["worktree"].clone(),
            j["archived"].clone(),
            j["release"].clone()
        ),
        (
            json!(true),
            json!(false),
            json!({"kind": "script", "cmd": "/x/release.sh"})
        )
    );
    assert_eq!(s.projects().by_path(WS, "/repo").unwrap().unwrap().id, p.id);
    let q = s
        .projects()
        .patch(
            &p.id,
            &ProjectPatch {
                release: Some(None),
                archived: Some(true),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    assert!(q.release.is_none() && q.archived);
    assert!(q.build_artifact_paths.is_empty());
    assert!(s.projects().list(WS, false).unwrap().is_empty());
    assert_eq!(s.projects().list(WS, true).unwrap().len(), 1);
    s.fixture_write(|c| Ok(assert_eq!(count(c, r#"SELECT count(*) FROM revisions WHERE object_type = 'project' AND patch = '{"release":null,"archived":true}'"#), 1))).unwrap();
    let updated = s
        .projects()
        .patch(
            &p.id,
            &ProjectPatch {
                build_artifact_paths: Some(vec!["dist".into(), ".next".into()]),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    assert_eq!(updated.build_artifact_paths, vec!["dist", ".next"]);
    assert_eq!(
        s.projects()
            .patch("prj_x", &ProjectPatch::default(), "me")
            .unwrap_err()
            .to_string(),
        "没有这个项目"
    );
}

#[test]
fn project_node_bindings_and_workspace_node_resolution() {
    let t = fresh();
    let s = &t.store;
    let p = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "Core".into(),
                path: "/repo/core".into(),
                kind: "git".into(),
                device_id: "hub".into(),
                worktree: true,
                remote_url: Some("https://github.com/org/core.git".into()),
                default_branch: Some("main".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        p.remote_url.as_deref(),
        Some("https://github.com/org/core.git")
    );
    assert_eq!(p.default_branch.as_deref(), Some("main"));

    // Projects::create atomically creates an initial active binding on `local`.
    let initial = s
        .read::<_, steve_store::StoreError>(|r| steve_store::projects::bindings(r, WS, &p.id))
        .unwrap();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].node_id.as_str(), "local");
    assert_eq!(initial[0].path.as_deref(), Some("/repo/core"));
    assert_eq!(
        initial[0].status,
        steve_types::ProjectNodeBindingStatus::Active
    );

    // Patching project path keeps the matching directory binding in sync.
    s.projects()
        .patch(
            &p.id,
            &ProjectPatch {
                path: Some("/repo/core-v2".into()),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    let after_patch = s
        .read::<_, steve_store::StoreError>(|r| {
            steve_store::projects::binding(r, WS, &p.id, "local")
        })
        .unwrap()
        .unwrap();
    assert_eq!(after_patch.path.as_deref(), Some("/repo/core-v2"));
    // Workspace-scoped reads never leak bindings across workspaces.
    assert!(
        s.read::<_, steve_store::StoreError>(|r| {
            steve_store::projects::binding(r, "other-ws", &p.id, "local")
        })
        .unwrap()
        .is_none()
    );
    assert!(
        s.read::<_, steve_store::StoreError>(|r| {
            steve_store::projects::active_binding(r, "other-ws", &p.id, "local")
        })
        .unwrap()
        .is_none()
    );
    assert!(
        s.read::<_, steve_store::StoreError>(|r| {
            steve_store::projects::active_binding_nodes(r, "other-ws", &p.id)
        })
        .unwrap()
        .is_empty()
    );
    // local_path_owner detects duplicate paths (ignoring trailing slashes) and respects exclude_project_id.
    assert_eq!(
        s.read::<_, steve_store::StoreError>(|r| {
            steve_store::projects::local_path_owner(r, WS, "/repo/core-v2/", None)
        })
        .unwrap()
        .as_deref(),
        Some(p.id.as_str())
    );
    assert_eq!(
        s.read::<_, steve_store::StoreError>(|r| {
            steve_store::projects::local_path_owner(r, WS, "/repo/core-v2", Some(&p.id))
        })
        .unwrap(),
        None
    );

    // Only `active` bindings count in `active_binding_nodes` and `active_projects_by_node`.
    s.write::<_, steve_store::StoreError>(|w| {
        steve_store::projects::upsert_binding(
            w,
            &steve_store::projects::UpsertProjectNodeBinding {
                project_id: &p.id,
                workspace_id: WS,
                node_id: "mbp",
                status: steve_types::ProjectNodeBindingStatus::Active,
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some("/srv/work/core"),
                access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                access_reason: None,
                access_detail: None,
                verified_at: None,
                next_check_at: None,
                proposed_by: None,
                proposed_reason: None,
                decision_id: None,
            },
        )?;
        steve_store::projects::upsert_binding(
            w,
            &steve_store::projects::UpsertProjectNodeBinding {
                project_id: &p.id,
                workspace_id: WS,
                node_id: "broken",
                status: steve_types::ProjectNodeBindingStatus::Invalid,
                mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                path: None,
                access_status: steve_types::ProjectNodeAccessStatus::Denied,
                access_reason: Some(steve_types::ProjectNodeAccessReason::AuthFailed),
                access_detail: Some("403"),
                verified_at: Some(123),
                next_check_at: None,
                proposed_by: None,
                proposed_reason: None,
                decision_id: None,
            },
        )?;
        steve_store::projects::upsert_binding(
            w,
            &steve_store::projects::UpsertProjectNodeBinding {
                project_id: &p.id,
                workspace_id: WS,
                node_id: "pending",
                status: steve_types::ProjectNodeBindingStatus::Proposed,
                mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                path: None,
                access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                access_reason: None,
                access_detail: None,
                verified_at: None,
                next_check_at: None,
                proposed_by: Some("steve"),
                proposed_reason: Some("idle"),
                decision_id: None,
            },
        )?;
        Ok(())
    })
    .unwrap();
    let (active_nodes, by_node) = s
        .read::<_, steve_store::StoreError>(|r| {
            Ok((
                steve_store::projects::active_binding_nodes(r, WS, &p.id)?,
                steve_store::projects::active_projects_by_node(r, WS)?,
            ))
        })
        .unwrap();
    assert_eq!(active_nodes, vec!["local", "mbp"]);
    assert_eq!(by_node.get("mbp").unwrap().len(), 1);
    assert_eq!(by_node.get("mbp").unwrap()[0].0, p.id);
    assert_eq!(by_node.get("mbp").unwrap()[0].1, "Core");
    assert!(!by_node.contains_key("broken"));
    assert!(!by_node.contains_key("pending"));

    // Prune removes unavailable remote bindings while preserving local and visible nodes.
    let visible: std::collections::HashSet<String> = ["mbp".to_owned()].into_iter().collect();
    let pruned = s
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::projects::prune_unavailable_bindings(w, WS, &p.id, &visible, Some("owner"))
        })
        .unwrap();
    assert_eq!(pruned, vec!["broken", "pending"]);
    assert!(
        s.write::<_, steve_store::StoreError>(|w| {
            steve_store::projects::prune_unavailable_bindings(w, WS, &p.id, &visible, Some("owner"))
        })
        .unwrap()
        .is_empty()
    );

    assert!(
        s.write::<_, steve_store::StoreError>(|w| steve_store::projects::remove_binding(
            w, WS, &p.id, "mbp"
        ))
        .unwrap()
    );
    assert!(
        !s.write::<_, steve_store::StoreError>(|w| steve_store::projects::remove_binding(
            w, WS, &p.id, "mbp"
        ))
        .unwrap()
    );
    assert_eq!(
        s.read::<_, steve_store::StoreError>(|r| steve_store::projects::active_binding_nodes(
            r, WS, &p.id
        ))
        .unwrap(),
        vec!["local"]
    );

    // Workspace Node name resolution handles exact IDs, "Hub" fallback when nodes has no "local"
    // row, unique case-insensitive display names, and rejects ambiguous or nonexistent names.
    steve_store::testkit::hub::mutations::seed_users(s).unwrap();
    s.write::<_, steve_store::StoreError>(|w| {
        for (id, name) in [
            ("nod_mbp", "Studio-Mac"),
            ("nod_dup_1", "SharedName"),
            ("nod_dup_2", "sharedname"),
        ] {
            let code = format!("pair-{id}");
            steve_store::nodes::create_pairing_as(w, &code, "u", 1, 9999, true)?;
            steve_store::nodes::claim_pairing(
                w,
                &code,
                &steve_store::nodes::NewNode {
                    node_id: id,
                    name,
                    pubkey: &[0u8; 32],
                    fingerprint: id,
                },
                2,
            )?;
        }
        Ok(())
    })
    .unwrap();
    s.read::<_, steve_store::StoreError>(|r| {
        assert_eq!(
            steve_store::node_directory::resolve_workspace_node(r, WS, "local")?.as_deref(),
            Some("local")
        );
        assert_eq!(
            steve_store::node_directory::resolve_workspace_node(r, WS, "Hub")?.as_deref(),
            Some("local")
        );
        assert_eq!(
            steve_store::node_directory::resolve_workspace_node(r, WS, "hub")?.as_deref(),
            Some("local")
        );
        assert_eq!(
            steve_store::node_directory::resolve_workspace_node(r, WS, "nod_mbp")?.as_deref(),
            Some("nod_mbp")
        );
        assert_eq!(
            steve_store::node_directory::resolve_workspace_node(r, WS, "studio-mac")?.as_deref(),
            Some("nod_mbp")
        );
        assert_eq!(
            steve_store::node_directory::resolve_workspace_node(r, WS, "SharedName")?,
            None
        );
        assert_eq!(
            steve_store::node_directory::resolve_workspace_node(r, WS, "missing")?,
            None
        );
        Ok(())
    })
    .unwrap();
    // If a remote node is also named "Hub", matching "Hub" becomes ambiguous and returns None.
    s.write::<_, steve_store::StoreError>(|w| {
        steve_store::nodes::create_pairing_as(w, "pair-hub-dup", "u", 1, 9999, true)?;
        steve_store::nodes::claim_pairing(
            w,
            "pair-hub-dup",
            &steve_store::nodes::NewNode {
                node_id: "nod_hub_dup",
                name: "Hub",
                pubkey: &[0u8; 32],
                fingerprint: "nod_hub_dup",
            },
            2,
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.read::<_, steve_store::StoreError>(|r| {
            steve_store::node_directory::resolve_workspace_node(r, WS, "Hub")
        })
        .unwrap(),
        None
    );
}

#[test]
fn tags() {
    let t = fresh();
    let s = &t.store;
    steve(s);
    let item = |title: &str| {
        s.items()
            .create(
                WS,
                &NewItem {
                    tags: common::task_tags(&s, WS),
                    title: title.into(),
                    goal: "g".into(),
                    bot_id: "steve".into(),
                    project_id: None,
                    kind: None,
                    phase: None,
                    source: None,
                    parent: None,
                    requested_by: Some("usr_dev".into()),
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member {
                            id: "usr_dev".into(),
                        },
                    },
                },
            )
            .unwrap()
            .unwrap()
            .id
    };
    let (i1, i2) = (item("a"), item("b"));
    let feat = s.tags().kinds(WS).unwrap()[1].id.clone();
    let nt = |n: &str| NewTag {
        name: n.into(),
        cat: "topic".into(),
        description: "".into(),
    };
    let a = s.tags().create(WS, &nt("前端"), "me").unwrap();
    let again = s.tags().create(WS, &nt("前端"), "steve").unwrap();
    assert_eq!(a.id, again.id);
    let b = s.tags().create(WS, &nt("界面"), "me").unwrap();
    t.events.take();
    s.tags()
        .set_item(&i1, &[a.id.clone(), b.id.clone(), feat.clone()])
        .unwrap();
    s.tags()
        .set_item(&i2, &[b.id.clone(), feat.clone()])
        .unwrap();
    let item_changed = |id: &str| {
        steve_types::BusEvent::from(steve_types::DomainEvent::from(
            steve_types::WorkEvent::Item {
                id: id.into(),
                ws: WS.into(),
            },
        ))
    };
    assert_eq!(t.events.take(), [item_changed(&i1), item_changed(&i2)]);
    assert_eq!(s.tags().uses(WS).unwrap()[&b.id], 2);
    s.tags().merge(&b.id, &a.id).unwrap();
    assert_eq!(
        t.events.take(),
        [
            item_changed(&i1),
            item_changed(&i2),
            steve_types::BusEvent::from(steve_types::DomainEvent::from(
                steve_types::ConfigEvent::Tag {
                    id: a.id.clone().into(),
                    ws: WS.into()
                },
            )),
        ],
    );
    assert!(s.tags().get(&b.id).unwrap().is_none());
    assert_eq!(s.tags().of_item(&i2).unwrap(), [feat.clone(), a.id.clone()]);
    assert_eq!(s.tags().uses(WS).unwrap()[&a.id], 2);
    let renamed = s
        .tags()
        .patch(
            &a.id,
            &TagPatch {
                name: Some("Web".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(renamed.name, "Web");
    s.tags().remove(&a.id).unwrap();
    // the fixed item categories and delivery tags remain after removing a custom tag
    assert_eq!(s.tags().of_item(&i1).unwrap(), [feat.clone()]);
    assert!(
        s.tags()
            .list(WS)
            .unwrap()
            .iter()
            .all(|t| t.cat == "kind" || t.cat == "delivery")
    );
}

#[test]
fn devices_and_links() {
    let t = fresh();
    let s = &t.store;
    let d = DeviceInfo {
        id: "hub".into(),
        name: "Hub".into(),
        roles: vec!["Hub".into(), "执行节点".into()],
        os: "darwin".into(),
        version: "1".into(),
    };
    s.devices().upsert(&d).unwrap();
    s.devices()
        .upsert(&DeviceInfo {
            name: "Renamed?".into(),
            version: "2".into(),
            ..d.clone()
        })
        .unwrap();
    assert!(t.events.take().is_empty(), "upsert publishes nothing");
    let got = &s.devices().list().unwrap()[0];
    assert_eq!(
        (
            got.name.as_str(),
            got.version.as_str(),
            got.status.as_str(),
            got.max_sessions
        ),
        ("Hub", "2", "active", 32)
    );
    assert_eq!(
        serde_json::to_value(got).unwrap()["roles"],
        json!(["Hub", "执行节点"])
    );
    s.devices()
        .patch(
            "hub",
            &DevicePatch {
                max_sessions: Some(8),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        t.events.take(),
        vec![steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Devices(steve_types::DevicesEvent::Device {
                id: {
                    let value: String = "hub".into();
                    steve_types::DeviceId::from(value)
                }
            })
        )]
    );
    assert_eq!(s.devices().list().unwrap()[0].max_sessions, 8);

    assert!(
        s.links()
            .add(
                WS,
                ("item", "ST-1"),
                "about",
                ("project", "p"),
                "steve",
                &json!({"w": 1})
            )
            .unwrap()
    );
    assert!(
        !s.links()
            .add(
                WS,
                ("item", "ST-1"),
                "about",
                ("project", "p"),
                "me",
                &json!({})
            )
            .unwrap()
    );
    let l = &s.links().from(WS, "item", "ST-1").unwrap()[0];
    assert_eq!(
        (l.props.clone(), l.confidence, l.source.as_str()),
        (json!({"w": 1}), 1.0, "steve")
    );
}

#[test]
fn device_configuration_cas_rejects_stale_revision_without_partial_writes() {
    let t = fresh();
    let s = &t.store;
    s.devices()
        .upsert(&DeviceInfo {
            id: "hub".into(),
            name: "Device".into(),
            ..Default::default()
        })
        .unwrap();
    let revision = s.devices().list().unwrap()[0].revision;
    s.devices()
        .patch(
            "hub",
            &DevicePatch {
                revision: Some(revision),
                status: Some("paused".into()),
                max_sessions: Some(2),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(matches!(
        s.devices().patch(
            "hub",
            &DevicePatch {
                revision: Some(revision),
                status: Some("active".into()),
                max_sessions: Some(8),
                ..Default::default()
            }
        ),
        Err(steve_store::StoreError::Conflict(_))
    ));
    let d = &s.devices().list().unwrap()[0];
    assert_eq!(d.revision, revision + 1);
    assert_eq!(d.max_sessions, 2);
    assert_eq!(d.status, "paused");
}

#[test]
fn device_limits_cover_full_contract_without_clamping_or_partial_writes() {
    let t = fresh();
    let s = &t.store;
    s.devices()
        .upsert(&DeviceInfo {
            id: "hub".into(),
            name: "Device".into(),
            ..Default::default()
        })
        .unwrap();
    for limit in [32, 256] {
        s.devices()
            .patch(
                "hub",
                &DevicePatch {
                    max_sessions: Some(limit),
                    ..Default::default()
                },
            )
            .unwrap();
        let d = s.devices().list().unwrap().remove(0);
        assert_eq!(d.max_sessions, limit);
        for status in ["paused", "active"] {
            s.devices()
                .patch(
                    "hub",
                    &DevicePatch {
                        revision: Some(s.devices().list().unwrap()[0].revision),
                        status: Some(status.into()),
                        ..Default::default()
                    },
                )
                .unwrap();
            let d = s.devices().list().unwrap().remove(0);
            assert_eq!(d.max_sessions, limit);
            assert_eq!(d.status, status);
        }
    }
    let before = serde_json::to_value(s.devices().list().unwrap()).unwrap();
    // Even trusted internal callers which omit revision must obey the supported range.
    for limit in [0, 257] {
        assert!(
            s.devices()
                .patch(
                    "hub",
                    &DevicePatch {
                        name: Some("Invalid".into()),
                        status: Some("paused".into()),
                        max_sessions: Some(limit),
                        ..Default::default()
                    }
                )
                .is_err()
        );
        assert_eq!(
            serde_json::to_value(s.devices().list().unwrap()).unwrap(),
            before
        );
    }
    assert!(serde_json::from_value::<DevicePatch>(json!({"max_sessions":1.5})).is_err());
}

#[test]
fn git_projects_includes_hub_and_remote_devices_and_excludes_archived_or_dir() {
    let t = fresh();
    let s = &t.store;
    let hub_git = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "HubGit".into(),
                description: String::new(),
                device_id: "hub".into(),
                path: "/tmp/hub-git".into(),
                kind: "git".into(),
                worktree: true,
                default_bot: None,
                release: None,
                ..Default::default()
            },
        )
        .unwrap();
    let remote_git = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "RemoteGit".into(),
                description: String::new(),
                device_id: "n_remote_1".into(),
                path: "root_1/repo".into(),
                kind: "git".into(),
                worktree: true,
                default_bot: None,
                release: None,
                ..Default::default()
            },
        )
        .unwrap();
    let archived_git = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "ArchivedGit".into(),
                description: String::new(),
                device_id: "hub".into(),
                path: "/tmp/archived-git".into(),
                kind: "git".into(),
                worktree: true,
                default_bot: None,
                release: None,
                ..Default::default()
            },
        )
        .unwrap();
    s.projects()
        .patch(
            &archived_git.id,
            &ProjectPatch {
                archived: Some(true),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    s.projects()
        .create(
            WS,
            &NewProject {
                name: "PlainDir".into(),
                description: String::new(),
                device_id: "hub".into(),
                path: "/tmp/plain-dir".into(),
                kind: "dir".into(),
                worktree: false,
                default_bot: None,
                release: None,
                ..Default::default()
            },
        )
        .unwrap();

    let found = s
        .read(|c| steve_store::projects::git_projects(c, WS))
        .unwrap();
    assert_eq!(
        found,
        vec![
            (hub_git.id, "HubGit".into(), "/tmp/hub-git".into()),
            (
                remote_git.id.clone(),
                "RemoteGit".into(),
                "root_1/repo".into(),
            ),
        ]
    );

    // Projects::patch atomically trims remote_url/default_branch (whitespace -> None).
    let patched = s
        .projects()
        .patch(
            &remote_git.id,
            &ProjectPatch {
                remote_url: Some(Some("  https://git.example.com/org/repo.git  ".into())),
                default_branch: Some(Some("   ".into())),
                ..Default::default()
            },
            "u",
        )
        .unwrap();
    assert_eq!(
        patched.remote_url.as_deref(),
        Some("https://git.example.com/org/repo.git")
    );
    assert_eq!(patched.default_branch, None);
}

#[test]
fn project_node_binding_due_checks_and_decision_tiers() {
    let t = fresh();
    let s = &t.store;

    let active_proj = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "LiveProj".into(),
                description: String::new(),
                device_id: "hub".into(),
                path: "/tmp/live-proj".into(),
                kind: "git".into(),
                worktree: true,
                default_bot: None,
                release: None,
                default_branch: Some("main".into()),
                remote_url: Some("https://github.com/example/live.git".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let archived_proj = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "OldProj".into(),
                description: String::new(),
                device_id: "hub".into(),
                path: "/tmp/old-proj".into(),
                kind: "git".into(),
                worktree: true,
                ..Default::default()
            },
        )
        .unwrap();
    s.projects()
        .patch(
            &archived_proj.id,
            &ProjectPatch {
                archived: Some(true),
                ..Default::default()
            },
            "me",
        )
        .unwrap();

    s.write::<_, steve_store::StoreError>(|w| {
        // Set local binding next_check_at = 2000 (future relative to 1000)
        steve_store::projects::update_binding_access(
            w,
            &steve_store::projects::UpdateProjectNodeBindingAccess {
                workspace_id: WS,
                project_id: &active_proj.id,
                node_id: "local",
                status: steve_types::ProjectNodeBindingStatus::Active,
                path: None,
                access_status: steve_types::ProjectNodeAccessStatus::Verified,
                access_reason: None,
                access_detail: None,
                verified_at: Some(100),
                next_check_at: Some(2_000),
                decision_id: None,
            },
        )?;
        // Add an invalid binding due at 500
        steve_store::projects::upsert_binding(
            w,
            &steve_store::projects::UpsertProjectNodeBinding {
                project_id: &active_proj.id,
                workspace_id: WS,
                node_id: "nod_due",
                status: steve_types::ProjectNodeBindingStatus::Invalid,
                mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                path: None,
                access_status: steve_types::ProjectNodeAccessStatus::Denied,
                access_reason: Some(steve_types::ProjectNodeAccessReason::AuthFailed),
                access_detail: Some("auth failed"),
                verified_at: None,
                next_check_at: Some(500),
                proposed_by: None,
                proposed_reason: None,
                decision_id: Some("dec_alert_1"),
            },
        )?;
        // Proposed binding must never be scheduled for periodic due checks.
        steve_store::projects::upsert_binding(
            w,
            &steve_store::projects::UpsertProjectNodeBinding {
                project_id: &active_proj.id,
                workspace_id: WS,
                node_id: "nod_prop",
                status: steve_types::ProjectNodeBindingStatus::Proposed,
                mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                path: None,
                access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                access_reason: None,
                access_detail: None,
                verified_at: None,
                next_check_at: Some(10),
                proposed_by: Some("bot:steve"),
                proposed_reason: Some("offload"),
                decision_id: Some("dec_prop_1"),
            },
        )?;
        Ok(())
    })
    .unwrap();

    let (earliest, due_at_1000, by_dec, brief) = s
        .read::<_, steve_store::StoreError>(|r| {
            Ok((
                steve_store::projects::next_due_check_at(r)?,
                steve_store::projects::due_bindings_for_check(r, 1_000, 10)?,
                steve_store::projects::binding_by_decision(r, WS, "dec_alert_1")?,
                steve_store::projects::project(r, WS, &active_proj.id)?,
            ))
        })
        .unwrap();
    assert_eq!(earliest, Some(500));
    assert_eq!(due_at_1000.len(), 1);
    assert_eq!(due_at_1000[0].binding.node_id.as_str(), "nod_due");
    assert_eq!(due_at_1000[0].default_branch.as_deref(), Some("main"));
    assert_eq!(
        due_at_1000[0].remote_url.as_deref(),
        Some("https://github.com/example/live.git")
    );
    assert_eq!(by_dec.unwrap().node_id.as_str(), "nod_due");
    assert_eq!(brief.unwrap().default_branch.as_deref(), Some("main"));

    // Alert and proposal decision cards both surface in DecisionTier::Decide (never Folded).
    let (alert_id, proposal_id) = s
        .write::<_, steve_store::StoreError>(|w| {
            let (a, _) = steve_store::DecisionRows(w).open_in(&steve_store::NewDecision {
                workspace_id: WS.into(),
                kind: "fail".into(),
                subject_type: steve_types::PROJECT_NODE_ACCESS_ALERT_SUBJECT.into(),
                subject_id: format!("{}:nod_due", active_proj.id),
                question: String::new(),
                question_template: Some(steve_types::DecisionPrompt::ProjectNodeAccessAlert {
                    project_id: active_proj.id.clone().into(),
                    project_name: "LiveProj".into(),
                    node_id: "nod_due".into(),
                    node_name: "DueNode".into(),
                    mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                    path: None,
                    reason: steve_types::ProjectNodeAccessReason::AuthFailed,
                    detail: None,
                }),
                options: Some(vec!["recheck".into(), "unbind".into()]),
                requested_by: "steve".into(),
                ..Default::default()
            })?;
            let (p, _) = steve_store::DecisionRows(w).open_in(&steve_store::NewDecision {
                workspace_id: WS.into(),
                kind: "propose".into(),
                subject_type: steve_types::PROJECT_NODE_BINDING_PROPOSAL_SUBJECT.into(),
                subject_id: format!("{}:nod_prop", active_proj.id),
                question: String::new(),
                question_template: Some(steve_types::DecisionPrompt::ProjectNodeBindingProposal {
                    project_id: active_proj.id.clone().into(),
                    project_name: "LiveProj".into(),
                    node_id: "nod_prop".into(),
                    node_name: "PropNode".into(),
                    mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                    path: None,
                    proposed_by: Some("bot:steve".into()),
                    reason: Some("offload".into()),
                    last_error: None,
                }),
                options: Some(vec!["confirm".into(), "reject".into()]),
                requested_by: "bot:steve".into(),
                ..Default::default()
            })?;
            Ok((a.id, p.id))
        })
        .unwrap();

    let views = s
        .read(|r| {
            use steve_store::views::Views;
            r.decision_views().open()
        })
        .unwrap();
    for id in [&alert_id, &proposal_id] {
        let v = views
            .iter()
            .find(|d| d.id.as_str() == id.as_str())
            .expect("decision in open views");
        assert_eq!(v.tier, steve_types::DecisionTier::Decide);
    }

    // Archiving via Projects::patch closes both open alert and proposal cards in the same tx.
    s.projects()
        .patch(
            &active_proj.id,
            &steve_store::ProjectPatch {
                archived: Some(true),
                ..Default::default()
            },
            "owner",
        )
        .unwrap();
    for (id, expected_reason) in [
        (&alert_id, "project_archived"),
        (&proposal_id, "project_archived"),
    ] {
        let d = s
            .read(|r| steve_store::decision_repo::get(r, id))
            .unwrap()
            .unwrap();
        assert_eq!(d.status, steve_types::DecisionStatus::Superseded);
        assert_eq!(d.result["reason"], expected_reason);
    }

    // update_binding_access syncs projects.device_id/path across Active <-> Invalid transitions,
    // and prune_unavailable_bindings closes open binding decisions for pruned remote nodes.
    let sync_proj = s
        .projects()
        .create(
            WS,
            &steve_store::NewProject {
                name: "SyncProj".into(),
                description: String::new(),
                device_id: "hub".into(),
                path: "/tmp/sync-proj".into(),
                kind: "git".into(),
                worktree: false,
                default_bot: None,
                release: None,
                remote_url: None,
                default_branch: None,
                ..Default::default()
            },
        )
        .unwrap();
    let remote_alert_id = s
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::projects::upsert_binding(
                w,
                &steve_store::projects::UpsertProjectNodeBinding {
                    project_id: &sync_proj.id,
                    workspace_id: WS,
                    node_id: "nod_keep",
                    status: steve_types::ProjectNodeBindingStatus::Active,
                    mode: steve_types::ProjectNodeBindingMode::Directory,
                    path: Some("/srv/keep"),
                    access_status: steve_types::ProjectNodeAccessStatus::Verified,
                    access_reason: None,
                    access_detail: None,
                    verified_at: Some(100),
                    next_check_at: Some(10_000),
                    proposed_by: None,
                    proposed_reason: None,
                    decision_id: None,
                },
            )?;
            let (remote_alert, _) =
                steve_store::DecisionRows(w).open_in(&steve_store::NewDecision {
                    workspace_id: WS.into(),
                    kind: "fail".into(),
                    subject_type: steve_types::PROJECT_NODE_ACCESS_ALERT_SUBJECT.into(),
                    subject_id: steve_store::projects::binding_subject_id(
                        &sync_proj.id,
                        "nod_gone",
                    ),
                    question: String::new(),
                    question_template: Some(steve_types::DecisionPrompt::ProjectNodeAccessAlert {
                        project_id: sync_proj.id.clone().into(),
                        project_name: "SyncProj".into(),
                        node_id: "nod_gone".into(),
                        node_name: "Gone".into(),
                        mode: steve_types::ProjectNodeBindingMode::Directory,
                        path: Some("/srv/gone".into()),
                        reason: steve_types::ProjectNodeAccessReason::DirMissing,
                        detail: None,
                    }),
                    options: Some(vec!["recheck".into(), "unbind".into()]),
                    requested_by: "steve".into(),
                    ..Default::default()
                })?;
            steve_store::projects::upsert_binding(
                w,
                &steve_store::projects::UpsertProjectNodeBinding {
                    project_id: &sync_proj.id,
                    workspace_id: WS,
                    node_id: "nod_gone",
                    status: steve_types::ProjectNodeBindingStatus::Invalid,
                    mode: steve_types::ProjectNodeBindingMode::Directory,
                    path: Some("/srv/gone"),
                    access_status: steve_types::ProjectNodeAccessStatus::Denied,
                    access_reason: Some(steve_types::ProjectNodeAccessReason::DirMissing),
                    access_detail: None,
                    verified_at: None,
                    next_check_at: Some(500),
                    proposed_by: None,
                    proposed_reason: None,
                    decision_id: Some(&remote_alert.id),
                },
            )?;
            Ok(remote_alert.id)
        })
        .unwrap();

    // Mark local Invalid -> projects.device_id/path must immediately fall over to nod_keep.
    s.write::<_, steve_store::StoreError>(|w| {
        steve_store::projects::update_binding_access(
            w,
            &steve_store::projects::UpdateProjectNodeBindingAccess {
                workspace_id: WS,
                project_id: &sync_proj.id,
                node_id: "local",
                status: steve_types::ProjectNodeBindingStatus::Invalid,
                path: None,
                access_status: steve_types::ProjectNodeAccessStatus::Denied,
                access_reason: Some(steve_types::ProjectNodeAccessReason::DirMissing),
                access_detail: None,
                verified_at: None,
                next_check_at: Some(200),
                decision_id: None,
            },
        )?;
        Ok(())
    })
    .unwrap();
    let after_invalid = s.projects().get(&sync_proj.id).unwrap().unwrap();
    assert_eq!(after_invalid.device_id, "nod_keep");
    assert_eq!(after_invalid.path, "/srv/keep");

    // Mark local Active again -> projects.device_id/path restores hub:/tmp/sync-proj.
    s.write::<_, steve_store::StoreError>(|w| {
        steve_store::projects::update_binding_access(
            w,
            &steve_store::projects::UpdateProjectNodeBindingAccess {
                workspace_id: WS,
                project_id: &sync_proj.id,
                node_id: "local",
                status: steve_types::ProjectNodeBindingStatus::Active,
                path: None,
                access_status: steve_types::ProjectNodeAccessStatus::Verified,
                access_reason: None,
                access_detail: None,
                verified_at: Some(300),
                next_check_at: Some(20_000),
                decision_id: None,
            },
        )?;
        Ok(())
    })
    .unwrap();
    let after_recover = s.projects().get(&sync_proj.id).unwrap().unwrap();
    assert_eq!(after_recover.device_id, "hub");
    assert_eq!(after_recover.path, "/tmp/sync-proj");

    // Prune removes nod_gone and supersedes its open alert card atomically.
    let visible: std::collections::HashSet<String> = ["nod_keep".to_owned()].into_iter().collect();
    let pruned = s
        .write::<_, steve_store::StoreError>(|w| {
            steve_store::projects::prune_unavailable_bindings(
                w,
                WS,
                &sync_proj.id,
                &visible,
                Some("owner"),
            )
        })
        .unwrap();
    assert_eq!(pruned, vec!["nod_gone"]);
    let pruned_alert = s
        .read(|r| steve_store::decision_repo::get(r, &remote_alert_id))
        .unwrap()
        .unwrap();
    assert_eq!(pruned_alert.status, steve_types::DecisionStatus::Superseded);
    assert_eq!(pruned_alert.result["reason"], "node_pruned");

    // Mismatched workspace_id between projects and project_node_bindings must never match due checks.
    s.fixture_write(|c| {
        c.execute(
            "INSERT INTO workspaces (id, name, created) VALUES ('other-ws', 'Other', 1)",
            [],
        )?;
        c.execute(
            "UPDATE project_node_bindings SET workspace_id = 'other-ws', next_check_at = 1 WHERE project_id = ? AND node_id = 'nod_keep'",
            rusqlite::params![&sync_proj.id],
        )?;
        Ok(())
    })
    .unwrap();
    let due = s
        .read(|r| steve_store::projects::due_bindings_for_check(r, 999_999, 50))
        .unwrap();
    assert!(
        due.iter().all(|d| {
            !(d.binding.project_id.as_str() == sync_proj.id
                && d.binding.node_id.as_str() == "nod_keep")
        }),
        "mismatched workspace_id binding must not join project metadata"
    );
}

#[test]
fn remote_project_paths_never_leak_into_hub_local_roots() {
    let t = fresh();
    let s = &t.store;

    let local_proj = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "LocalApp".into(),
                path: "/srv/local/app".into(),
                kind: "git".into(),
                device_id: "hub".into(),
                worktree: true,
                ..Default::default()
            },
        )
        .unwrap();
    let remote_proj = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "RemoteApp".into(),
                path: "/srv/remote/app".into(),
                kind: "git".into(),
                device_id: "nod_remote".into(),
                worktree: true,
                ..Default::default()
            },
        )
        .unwrap();
    let remote_shared = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "RemoteShared".into(),
                path: "/srv/remote/other".into(),
                kind: "git".into(),
                device_id: "nod_remote".into(),
                worktree: true,
                ..Default::default()
            },
        )
        .unwrap();
    let portable_proj = s
        .projects()
        .create(
            WS,
            &NewProject {
                name: "PortableApp".into(),
                path: String::new(),
                kind: "git".into(),
                device_id: String::new(),
                worktree: true,
                remote_url: Some("https://github.com/org/portable.git".into()),
                default_branch: Some("main".into()),
                ..Default::default()
            },
        )
        .unwrap();

    // Seed bindings, dual-bound local+remote on `local_proj`, a remote-project item with a
    // stale cwd, and a remote runtime_session.
    s.write::<_, steve_store::StoreError>(|w| {
        steve_store::projects::upsert_binding(
            w,
            &steve_store::projects::UpsertProjectNodeBinding {
                project_id: &local_proj.id,
                workspace_id: WS,
                node_id: "nod_remote",
                status: steve_types::ProjectNodeBindingStatus::Active,
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some("/srv/dual/remote-copy"),
                access_status: steve_types::ProjectNodeAccessStatus::Verified,
                access_reason: None,
                access_detail: None,
                verified_at: Some(100),
                next_check_at: Some(10_000),
                proposed_by: None,
                proposed_reason: None,
                decision_id: None,
            },
        )?;
        steve_store::projects::upsert_binding(
            w,
            &steve_store::projects::UpsertProjectNodeBinding {
                project_id: &remote_shared.id,
                workspace_id: WS,
                node_id: "nod_remote",
                status: steve_types::ProjectNodeBindingStatus::Active,
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some("/srv/remote/app"),
                access_status: steve_types::ProjectNodeAccessStatus::Verified,
                access_reason: None,
                access_detail: None,
                verified_at: Some(100),
                next_check_at: Some(10_000),
                proposed_by: None,
                proposed_reason: None,
                decision_id: None,
            },
        )?;
        Ok(())
    })
    .unwrap();

    s.fixture_write(|c| {
        c.execute(
            "INSERT INTO items (id, workspace_id, no, title, phase, project_id, cwd, created, updated)
             VALUES ('itm_rem', ?1, 90, 'Remote item', 'active', ?2, '/srv/remote/stale', 1, 1)",
            rusqlite::params![WS, remote_proj.id],
        )?;
        c.execute(
            "INSERT INTO sessions (id, workspace_id, item_id, harness, status, readonly, source, device_id, cwd, created, updated)
             VALUES ('ses_rem', ?1, 'itm_rem', 'claude-code', 'active', 0, 'Steve', 'hub', '/srv/remote/sess', 1, 1)",
            rusqlite::params![WS],
        )?;
        c.execute(
            "INSERT INTO runtime_sessions (session_id, node_id, workspace_ref, node_session_id, config_revision, phase, updated)
             VALUES ('ses_rem', 'nod_remote', '{\"node\":\"nod_remote\",\"id\":\"w_1\"}', 'ns_1', 'r1', 'ready', 1)",
            [],
        )?;
        Ok(())
    })
    .unwrap();

    // 1) Hub local roots MUST contain only `/srv/local/app` and NONE of the remote paths.
    let (rw, _ro) = s
        .read(|r| steve_store::node_sessions::placements::roots(r))
        .unwrap();
    assert!(rw.contains(&"/srv/local/app".to_string()), "rw={rw:?}");
    for leaked in [
        "/srv/remote/app",
        "/srv/remote/other",
        "/srv/remote/stale",
        "/srv/remote/sess",
        "/srv/dual/remote-copy",
    ] {
        assert!(
            !rw.contains(&leaked.to_string()),
            "remote path {leaked} leaked into Hub local roots: {rw:?}"
        );
    }

    // 2) active_local_directory_path returns Some ONLY for active local directory projects.
    let (lp, rp, pp) = s
        .read(|r| {
            Ok::<_, steve_store::StoreError>((
                steve_store::projects::active_local_directory_path(r, &local_proj.id)?,
                steve_store::projects::active_local_directory_path(r, &remote_proj.id)?,
                steve_store::projects::active_local_directory_path(r, &portable_proj.id)?,
            ))
        })
        .unwrap();
    assert_eq!(lp.as_deref(), Some("/srv/local/app"));
    assert_eq!(rp, None);
    assert_eq!(pp, None);

    // 3) node_path_owner detects dual-bound remote directory path and ignores trailing slashes.
    let dual_owner = s
        .read(|r| {
            steve_store::projects::node_path_owner(
                r,
                WS,
                "nod_remote",
                "/srv/dual/remote-copy/",
                None,
            )
        })
        .unwrap();
    assert_eq!(dual_owner.as_deref(), Some(local_proj.id.as_str()));

    // 4) has_active_project_using_dir sees ALL surviving active/invalid bindings across projects and
    //    only returns false once none remain (and ignores mismatched workspace_id).
    assert!(
        s.read(|r| steve_store::projects::has_active_project_using_dir(
            r,
            "nod_remote",
            "/srv/remote/app/"
        ))
        .unwrap()
    );
    s.projects()
        .patch(
            &remote_shared.id,
            &ProjectPatch {
                archived: Some(true),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    // `remote_proj` still has an active binding on `/srv/remote/app` -> still true (Copilot #3)!
    assert!(
        s.read(|r| steve_store::projects::has_active_project_using_dir(
            r,
            "nod_remote",
            "/srv/remote/app"
        ))
        .unwrap()
    );
    // Archived project `remote_shared` short-circuits in `placements::project` without overriding.
    let archived_dir = s
        .read(|r| steve_store::node_sessions::placements::project(r, &remote_shared.id))
        .unwrap()
        .unwrap();
    assert!(archived_dir.archived);

    s.projects()
        .patch(
            &remote_proj.id,
            &ProjectPatch {
                archived: Some(true),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    assert!(
        !s.read(|r| steve_store::projects::has_active_project_using_dir(
            r,
            "nod_remote",
            "/srv/remote/app"
        ))
        .unwrap()
    );

    // 5) active_remote_owner & RemoteGit binding invalidation when remote_url/default_branch changes.
    let found = s
        .read(|r| {
            steve_store::projects::active_remote_owner(
                r,
                WS,
                "https://github.com/org/portable.git",
                None,
            )
        })
        .unwrap();
    assert_eq!(found.as_deref(), Some(portable_proj.id.as_str()));

    s.write::<_, steve_store::StoreError>(|w| {
        steve_store::projects::upsert_binding(
            w,
            &steve_store::projects::UpsertProjectNodeBinding {
                project_id: &portable_proj.id,
                workspace_id: WS,
                node_id: "nod_remote",
                status: steve_types::ProjectNodeBindingStatus::Active,
                mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                path: None,
                access_status: steve_types::ProjectNodeAccessStatus::Verified,
                access_reason: None,
                access_detail: None,
                verified_at: Some(100),
                next_check_at: Some(10_000),
                proposed_by: None,
                proposed_reason: None,
                decision_id: None,
            },
        )?;
        Ok(())
    })
    .unwrap();
    s.projects()
        .patch(
            &portable_proj.id,
            &ProjectPatch {
                remote_url: Some(Some("https://github.com/org/portable-v2.git".into())),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    let invalidated = s
        .read(|r| steve_store::projects::binding(r, WS, &portable_proj.id, "nod_remote"))
        .unwrap()
        .unwrap();
    assert_eq!(
        invalidated.status,
        steve_types::ProjectNodeBindingStatus::Invalid
    );
    assert_eq!(
        invalidated.access_reason,
        Some(steve_types::ProjectNodeAccessReason::InvalidTarget)
    );
    assert_eq!(
        invalidated.next_check_at, None,
        "target change must clear next_check_at so background due loop never auto-reactivates"
    );
    let due_after_target_change = s
        .read(|r| steve_store::projects::due_bindings_for_check(r, i64::MAX, 50))
        .unwrap();
    assert!(
        due_after_target_change.iter().all(|d| {
            !(d.binding.project_id.as_str() == portable_proj.id
                && d.binding.node_id.as_str() == "nod_remote")
        }),
        "unscheduled Invalid RemoteGit binding must not be picked up by due_bindings_for_check"
    );

    // Proposed directory binding must NOT block node_path_owner, while Active/Invalid do.
    s.write::<_, steve_store::StoreError>(|w| {
        steve_store::projects::upsert_binding(
            w,
            &steve_store::projects::UpsertProjectNodeBinding {
                project_id: &portable_proj.id,
                workspace_id: WS,
                node_id: "nod_prop_only",
                status: steve_types::ProjectNodeBindingStatus::Proposed,
                mode: steve_types::ProjectNodeBindingMode::Directory,
                path: Some("/srv/remote/proposed-dir"),
                access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                access_reason: None,
                access_detail: None,
                verified_at: None,
                next_check_at: None,
                proposed_by: Some("bot:steve"),
                proposed_reason: Some("suggest"),
                decision_id: None,
            },
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.read(|r| steve_store::projects::node_path_owner(
            r,
            WS,
            "nod_prop_only",
            "/srv/remote/proposed-dir",
            None
        ))
        .unwrap(),
        None,
        "Proposed binding must not claim directory ownership in node_path_owner"
    );

    // active_local_directory_paths enforces workspace scope and !archived.
    let batch = s
        .read(|r| {
            steve_store::projects::active_local_directory_paths(
                r,
                WS,
                &[local_proj.id.clone(), remote_proj.id.clone()],
            )
        })
        .unwrap();
    assert_eq!(
        batch.get(&local_proj.id).map(String::as_str),
        Some("/srv/local/app")
    );
    assert!(!batch.contains_key(&remote_proj.id));
    assert!(
        s.read(|r| {
            steve_store::projects::active_local_directory_paths(
                r,
                "other-ws",
                &[local_proj.id.clone()],
            )
        })
        .unwrap()
        .is_empty()
    );

    s.projects()
        .patch(
            &portable_proj.id,
            &ProjectPatch {
                archived: Some(true),
                ..Default::default()
            },
            "me",
        )
        .unwrap();
    assert!(
        s.read(|r| steve_store::projects::active_remote_owner(
            r,
            WS,
            "https://github.com/org/portable-v2.git",
            None
        ))
        .unwrap()
        .is_none()
    );

    // 6) Sessions::patch persists `cwd`.
    s.sessions()
        .patch(
            "ses_rem",
            &steve_store::SessionPatch {
                cwd: Some(String::new()),
                ..Default::default()
            },
        )
        .unwrap();
    let sess_dir = s
        .read(|r| steve_store::node_sessions::placements::session(r, "ses_rem"))
        .unwrap()
        .unwrap();
    assert_eq!(sess_dir.path, "");
}
