//! The changeset engine with a toy `contact` target (rename + create an org and link to it).

use serde_json::{Value, json};
use steve_modules::changes::{
    self, ChangeOp, DraftTarget, FieldSpec, OpCx, OpSpec, Origin, Plan, Prepared,
};
use steve_modules::testkit::{ME, OTHER, TestEnv, WS, WS2, caller};
use steve_modules::{ApiError, ApiResult, Registry};
use steve_store::base::changesets::{ChangeSets, UNDO_WINDOW_MS};
use steve_store::base::links::{self, NewLink};
use steve_store::base::{Change, ObjRef, Viewer};
use steve_store::now;
use steve_store::testkit::modules::changes as fixture;
use steve_store::{Contacts, NewParty, PartyPatch, W};

struct Contact;

impl DraftTarget for Contact {
    fn prepare(
        &self,
        _store: &steve_store::Store,
        r: &mut steve_store::R<'_>,
        viewer: &Viewer,
        id: Option<&str>,
    ) -> ApiResult<Prepared> {
        let id = id.ok_or_else(|| ApiError::invalid("target.id"))?;
        let party = Contacts::new(r)
            .party(id)?
            .filter(|p| p.workspace_id == viewer.ws)
            .ok_or_else(|| ApiError::not_found("联系人"))?;
        let (name, rev) = (party.name, party.revision);
        Ok(Prepared {
            target_id: Some(id.into()),
            revision: Some(rev),
            title: format!("{name} 的资料"),
            href: format!("#/contacts/{id}"),
            subject: format!("the contact \"{name}\""),
            fields: vec![
                FieldSpec::new("name", "名字", "text", json!(name)),
                FieldSpec::new("important", "重要", "enum", json!("否")).values(&["是", "否"]),
            ],
            ops: vec![OpSpec::new("job.open", "{\"org\": <organization name>}")],
            free_text: Some("note".into()),
            context: json!({ "name": name }),
        })
    }

    fn plan(
        &self,
        _store: &steve_store::Store,
        _: &mut steve_store::R<'_>,
        _: &Viewer,
        p: &Prepared,
        raw: Vec<Value>,
    ) -> ApiResult<Plan> {
        let id = p.target_id.clone().unwrap();
        let mut plan = Plan::default();
        for op in raw {
            match op["op"].as_str() {
                Some("set") if op["key"] == "name" => {
                    let to = op["value"].as_str().unwrap_or("").to_string();
                    plan.changes.push(Change::new(
                        "名字",
                        p.context["name"].as_str().unwrap(),
                        to.clone(),
                    ));
                    plan.ops
                        .push(json!({"op": "party.rename", "id": id, "name": to}));
                }
                Some("job.open") => {
                    let org = op["org"].as_str().unwrap_or("").to_string();
                    plan.changes
                        .push(Change::new("任职（新建组织）", "—", org.clone()));
                    plan.ops
                        .push(json!({"op": "org.create", "name": org, "as": "org"}));
                    plan.ops
                        .push(json!({"op": "job.open", "contact": id, "org": "$org"}));
                }
                _ => plan
                    .changes
                    .push(Change::new("（没认出）", "—", op.to_string())),
            }
        }
        Ok(plan)
    }

    fn revision(
        &self,
        _store: &steve_store::Store,
        w: &mut steve_store::W<'_>,
        ws: &str,
        id: &str,
    ) -> ApiResult<Option<i64>> {
        Ok(Contacts::new(w)
            .party(id)?
            .filter(|p| p.workspace_id == ws)
            .map(|p| p.revision))
    }

    fn candidates(
        &self,
        _store: &steve_store::Store,
        _: &mut steve_store::R<'_>,
        _: &Viewer,
    ) -> ApiResult<Vec<changes::Candidate>> {
        Ok(vec![changes::Candidate {
            code: "contact:ct_s".into(),
            label: "Sarah（Acme）".into(),
        }])
    }
}

struct Rename;
impl ChangeOp for Rename {
    fn validate(&self, w: &mut steve_store::W<'_>, _: &OpCx, op: &Value) -> ApiResult<()> {
        if op["name"].as_str().unwrap_or("").is_empty() {
            return Err(ApiError::invalid("name"));
        }
        Contacts::new(w)
            .party(op["id"].as_str().unwrap())?
            .map(|_| ())
            .ok_or_else(|| ApiError::not_found("联系人"))
    }
    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let id = op["id"].as_str().unwrap();
        let old = Contacts::new(w).party(id)?.unwrap().name;
        rename(w, id, op["name"].as_str().unwrap())?;
        w.emit(steve_types::BusEvent::from(steve_types::DomainEvent::from(
            steve_types::PeopleEvent::Party {
                id: {
                    let value: String = id.into();
                    steve_types::PartyId::from(value)
                },
                ws: {
                    let value: String = cx.ws.into();
                    steve_types::WorkspaceId::from(value)
                },
            },
        )));
        Ok(json!({ "name": old }))
    }
    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        _: &OpCx,
        op: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        rename(
            w,
            op["id"].as_str().unwrap(),
            before["name"].as_str().unwrap(),
        )?;
        Ok(())
    }
}

fn rename(w: &mut W<'_>, id: &str, name: &str) -> ApiResult<()> {
    let mut contacts = Contacts::new(w);
    let revision = contacts.party(id)?.unwrap().revision + 1;
    contacts.update(
        id,
        &PartyPatch {
            name: Some(name.into()),
            ..Default::default()
        },
        Some(revision),
    )?;
    Ok(())
}

struct OrgCreate;
impl ChangeOp for OrgCreate {
    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let id = Contacts::new(w)
            .insert(
                cx.ws,
                &NewParty::new("org", op["name"].as_str().unwrap(), cx.actor),
            )?
            .id;
        cx.bind("org", json!(id));
        Ok(json!({ "id": id }))
    }
    fn undo(
        &self,
        w: &mut steve_store::W<'_>,
        _: &OpCx,
        _: &Value,
        before: &Value,
    ) -> ApiResult<()> {
        fixture::delete_party(w, before["id"].as_str().unwrap())?;
        Ok(())
    }
}

struct JobOpen;
impl ChangeOp for JobOpen {
    fn apply(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value) -> ApiResult<Value> {
        let org = op["org"].as_str().unwrap();
        if org.starts_with('$') {
            return Err(ApiError::Internal("unbound".into()));
        }
        if org == "org_fail" {
            return Err(ApiError::rule("组织不对"));
        }
        links::Links(w).add(
            cx.ws,
            &NewLink::new(
                ObjRef::new("party", op["contact"].as_str().unwrap()),
                "works_at",
                ObjRef::new("party", org),
                "chat",
            ),
        )?;
        Ok(Value::Null)
    }
    fn undo(&self, w: &mut steve_store::W<'_>, cx: &OpCx, op: &Value, _: &Value) -> ApiResult<()> {
        links::Links(w).remove(
            cx.ws,
            &links::LinkKey {
                subject: ObjRef::new("party", op["contact"].as_str().unwrap()),
                predicate: "works_at".into(),
                object: ObjRef::new("party", op["org"].as_str().unwrap()),
            },
        )?;
        Ok(())
    }
}

fn env() -> TestEnv {
    let t = TestEnv::new(|r: &mut Registry| {
        r.target("contact", Box::new(Contact))
            .op("party.rename", Box::new(Rename))
            .op("org.create", Box::new(OrgCreate))
            .op("job.open", Box::new(JobOpen));
    });
    fixture::seed_contact(t.store()).unwrap();
    t
}

fn state(t: &TestEnv) -> (String, i64, i64, i64) {
    fixture::state(t.store()).unwrap()
}

const REPLY: &str = r#"好的：{"ops":[{"op":"set","key":"name","value":"Sarah Chen"},{"op":"job.open","org":"Globex"}]}"#;

#[tokio::test]
async fn draft_apply_undo_round_trip() {
    let t = env();
    let me = caller(WS, ME);
    t.gateway.reply(REPLY);
    let p = changes::draft(
        &t.modules,
        &me,
        "contact",
        Some("ct_s"),
        "Sarah 全名 Sarah Chen，换到 Globex 了",
        Origin::default(),
    )
    .await
    .unwrap();
    let prompt = t.gateway.last_prompt().unwrap();
    assert!(prompt.contains("the contact \"Sarah\""));
    assert!(prompt.contains("name · 名字 · text · \"Sarah\""));
    assert!(prompt.contains("important · 重要 · enum · 是|否 · \"否\""));
    assert!(prompt.contains("job.open · {\"org\": <organization name>}"));
    assert!(prompt.contains("append it to \"note\""));
    assert_eq!(p.title, "Sarah 的资料");
    assert_eq!(p.target, json!({"kind": "contact", "id": "ct_s"}));
    assert_eq!(
        serde_json::to_value(&p.changes).unwrap(),
        json!([
            {"label": "名字", "from": "Sarah", "to": "Sarah Chen"},
            {"label": "任职（新建组织）", "from": "—", "to": "Globex"},
        ])
    );
    assert_eq!(
        state(&t),
        ("Sarah".into(), 1, 0, 0),
        "a draft changes nothing"
    );
    let ev = t.take_events();
    assert_eq!(
        ev,
        [steve_types::BusEvent::Domain(
            steve_types::DomainEvent::Config(steve_types::ConfigEvent::Changeset {
                id: {
                    let value: String = p.id.clone();
                    steve_types::ChangesetId::from(value)
                },
                ws: {
                    let value: String = WS.into();
                    steve_types::WorkspaceId::from(value)
                }
            })
        )]
    );

    assert_eq!(
        changes::apply(&t.modules, &me, &p.id).unwrap(),
        json!({"ok": true, "undo": p.id})
    );
    assert_eq!(state(&t), ("Sarah Chen".into(), 2, 1, 1));
    let ev = t.take_events();
    assert!(ev.contains(&steve_types::BusEvent::Domain(
        steve_types::DomainEvent::People(steve_types::PeopleEvent::Party {
            id: {
                let value: String = "ct_s".into();
                steve_types::PartyId::from(value)
            },
            ws: {
                let value: String = WS.into();
                steve_types::WorkspaceId::from(value)
            }
        })
    )));
    // the bound org id reached job.open and is what undo will see
    let cs = t
        .store()
        .read(|r| ChangeSets(r).get(&p.id))
        .unwrap()
        .unwrap();
    let before = cs.before.unwrap();
    assert_eq!(before.len(), 3);
    assert!(before[2]["op"]["org"].as_str().unwrap().starts_with("org_"));
    assert_eq!(before[0]["before"], json!({"name": "Sarah"}));

    assert_eq!(
        changes::apply(&t.modules, &me, &p.id),
        Err(ApiError::conflict(changes::STALE)),
        "second apply"
    );
    assert_eq!(
        changes::undo(&t.modules, &me, &p.id).unwrap(),
        json!({"ok": true})
    );
    assert_eq!(state(&t).0, "Sarah");
    assert_eq!((state(&t).2, state(&t).3), (0, 0), "org and job gone");
    assert_eq!(
        changes::undo(&t.modules, &me, &p.id),
        Err(ApiError::conflict(changes::NOT_UNDOABLE)),
        "second undo"
    );
    assert_eq!(fixture::audit_count(t.store(), &p.id).unwrap(), 2);
}

#[tokio::test]
async fn target_revision_change_makes_the_draft_stale() {
    let t = env();
    let me = caller(WS, ME);
    t.gateway.reply(REPLY);
    let p = changes::draft(
        &t.modules,
        &me,
        "contact",
        Some("ct_s"),
        "x",
        Origin::default(),
    )
    .await
    .unwrap();
    fixture::edit_contact(t.store()).unwrap();
    let r = changes::apply(&t.modules, &me, &p.id);
    assert_eq!(r, Err(ApiError::conflict("这份草稿已经失效，请重新说一次")));
    assert_eq!(r.unwrap_err().status(), 409);
    assert_eq!(state(&t), ("Sarah".into(), 2, 0, 0));
    let cs = t
        .store()
        .read(|r| ChangeSets(r).get(&p.id))
        .unwrap()
        .unwrap();
    assert_eq!(cs.status, "stale");
}

#[tokio::test]
async fn undo_after_24_hours_is_refused() {
    let t = env();
    let me = caller(WS, ME);
    t.gateway.reply(REPLY);
    let p = changes::draft(
        &t.modules,
        &me,
        "contact",
        Some("ct_s"),
        "x",
        Origin::default(),
    )
    .await
    .unwrap();
    changes::apply(&t.modules, &me, &p.id).unwrap();
    let applied = t
        .store()
        .read(|r| ChangeSets(r).get(&p.id))
        .unwrap()
        .unwrap()
        .applied
        .unwrap();
    let late = changes::undo_at(&t.modules, &me, &p.id, applied + UNDO_WINDOW_MS + 1);
    assert_eq!(late, Err(ApiError::conflict("这次改动已经不能撤销了")));
    assert_eq!(state(&t).0, "Sarah Chen");
    assert!(
        changes::undo_at(&t.modules, &me, &p.id, applied + UNDO_WINDOW_MS).is_ok(),
        "exactly 24 h is still fine"
    );
    assert!(now() >= applied);
}

#[tokio::test]
async fn failing_op_rolls_back_everything_and_keeps_the_draft() {
    let t = env();
    let me = caller(WS, ME);
    let prepared = t
        .store()
        .read::<_, steve_store::StoreError>(|r| {
            Ok(Contact.prepare(t.store(), r, &Viewer::bare(WS, ME), Some("ct_s")))
        })
        .unwrap()
        .unwrap();
    let plan = Plan {
        ops: vec![
            json!({"op": "party.rename", "id": "ct_s", "name": "X"}),
            json!({"op": "job.open", "contact": "ct_s", "org": "org_fail"}),
        ],
        changes: vec![],
    };
    let p = changes::store_plan(
        &t.modules,
        &me,
        "contact",
        &prepared,
        plan,
        Origin {
            origin: "signal".into(),
            basis: "evt_1".into(),
        },
    )
    .unwrap();
    assert_eq!(
        changes::apply(&t.modules, &me, &p.id),
        Err(ApiError::rule("组织不对"))
    );
    assert_eq!(state(&t), ("Sarah".into(), 1, 0, 0));
    let cs = t
        .store()
        .read(|r| ChangeSets(r).get(&p.id))
        .unwrap()
        .unwrap();
    assert_eq!(
        (cs.status.as_str(), cs.origin.as_str(), cs.basis.as_str()),
        ("draft", "signal", "evt_1")
    );
    // validation failures too
    let plan = Plan {
        ops: vec![json!({"op": "party.rename", "id": "ct_s", "name": ""})],
        changes: vec![],
    };
    let p2 = changes::store_plan(
        &t.modules,
        &me,
        "contact",
        &prepared,
        plan,
        Origin::default(),
    )
    .unwrap();
    assert_eq!(
        changes::apply(&t.modules, &me, &p2.id),
        Err(ApiError::invalid("name"))
    );
    assert_eq!(
        changes::drop_draft(&t.modules, &me, &p2.id),
        Ok(json!({"ok": true}))
    );
    assert!(changes::drop_draft(&t.modules, &me, &p2.id).is_err());
}

#[tokio::test]
async fn unknown_ids_and_other_workspaces_are_refused() {
    let t = env();
    let me = caller(WS, ME);
    assert_eq!(
        changes::apply(&t.modules, &me, "chg_missing"),
        Err(ApiError::conflict(changes::STALE)),
        "unknown id fails closed on the single persisted engine"
    );
    assert_eq!(
        changes::undo(&t.modules, &me, "chg_missing"),
        Err(ApiError::conflict(changes::NOT_UNDOABLE))
    );
    t.gateway.reply(REPLY);
    let p = changes::draft(
        &t.modules,
        &me,
        "contact",
        Some("ct_s"),
        "x",
        Origin::default(),
    )
    .await
    .unwrap();
    let there = caller(WS2, ME);
    assert_eq!(
        changes::apply(&t.modules, &there, &p.id),
        Err(ApiError::conflict(changes::STALE))
    );
    // drafting a target in another workspace is a 404 from the target's own check
    assert_eq!(
        changes::draft(
            &t.modules,
            &there,
            "contact",
            Some("ct_s"),
            "x",
            Origin::default()
        )
        .await
        .unwrap_err(),
        ApiError::not_found("联系人")
    );
    assert_eq!(
        changes::draft(&t.modules, &me, "nope", None, "x", Origin::default())
            .await
            .unwrap_err(),
        ApiError::invalid("target.kind")
    );
    assert_eq!(
        changes::candidates(&t.modules, &me).unwrap()[0].line(),
        "contact:ct_s — Sarah（Acme）"
    );
}

#[tokio::test]
async fn unusable_model_reply_gives_an_empty_draft() {
    let t = env();
    let me = caller(WS, ME);
    t.gateway.reply("抱歉，我不明白");
    let p = changes::draft(
        &t.modules,
        &me,
        "contact",
        Some("ct_s"),
        "x",
        Origin::default(),
    )
    .await
    .unwrap();
    assert!(p.changes.is_empty());
    t.gateway.fail("timeout");
    assert_eq!(
        changes::draft(
            &t.modules,
            &me,
            "contact",
            Some("ct_s"),
            "x",
            Origin::default()
        )
        .await
        .unwrap_err()
        .status(),
        500
    );
    assert_eq!(
        steve_runtime::json::first_json_opt("x {\"a\":1} y"),
        Some(json!({"a": 1}))
    );
    assert_eq!(steve_runtime::json::first_json_opt("none"), None);
}

#[tokio::test]
async fn drop_draft_requires_drafter_or_workspace_owner() {
    let t = env();
    t.store()
        .write(|w| {
            steve_store::UserRows(w).insert(
                "usr_drafter",
                WS,
                "drafter",
                "Drafter",
                "member",
                2,
            )?;
            w.members().add(WS, "usr_drafter", "member", 2)?;
            steve_store::UserRows(w).insert(
                "usr_admin_member",
                WS,
                "admin_member",
                "AdminMember",
                "owner",
                3,
            )?;
            w.members().add(WS, "usr_admin_member", "member", 3)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let drafter = caller(WS, "usr_drafter");
    let other = caller(WS, OTHER);
    let admin_member = caller(WS, "usr_admin_member");
    let ws_owner = caller(WS, ME);

    let prepared = Prepared {
        target_id: Some("ct_s".into()),
        revision: Some(1),
        title: "Sarah".into(),
        href: "#/contacts/ct_s".into(),
        subject: "Sarah".into(),
        fields: vec![],
        ops: vec![],
        free_text: None,
        context: Value::Null,
    };
    let plan = Plan {
        ops: vec![json!({"op": "party.rename", "id": "ct_s", "name": "NewSarah"})],
        changes: vec![Change::new("name", "Sarah", "NewSarah")],
    };

    let p1 = changes::store_plan(
        &t.modules,
        &drafter,
        "contact",
        &prepared,
        plan.clone(),
        Origin::default(),
    )
    .unwrap();
    let p2 = changes::store_plan(
        &t.modules,
        &drafter,
        "contact",
        &prepared,
        plan.clone(),
        Origin::default(),
    )
    .unwrap();
    assert_eq!(p1.created_by.as_deref(), Some(drafter.me.as_str()));
    assert_eq!(
        serde_json::to_value(&p1).unwrap()["created_by"],
        json!(drafter.me)
    );

    // 1. Another member and an instance-admin-who-is-ws-member cannot drop drafter's draft.
    for actor in [&other, &admin_member] {
        let err = changes::drop_draft(&t.modules, actor, &p1.id).unwrap_err();
        assert_eq!(
            err.status(),
            403,
            "non-drafter non-ws-owner must get 403: {err:?}"
        );
        assert_eq!(
            t.store()
                .read(|r| ChangeSets(r).get(&p1.id))
                .unwrap()
                .unwrap()
                .status,
            "draft"
        );
    }

    // 2. Drafter can drop own draft, and second drop is 409 conflict.
    assert_eq!(
        changes::drop_draft(&t.modules, &drafter, &p1.id).unwrap(),
        json!({ "ok": true })
    );
    assert_eq!(
        changes::drop_draft(&t.modules, &drafter, &p1.id)
            .unwrap_err()
            .status(),
        409
    );

    // 3. Workspace owner can drop drafter's draft.
    assert_eq!(
        changes::drop_draft(&t.modules, &ws_owner, &p2.id).unwrap(),
        json!({ "ok": true })
    );
    assert_eq!(
        t.store()
            .read(|r| ChangeSets(r).get(&p2.id))
            .unwrap()
            .unwrap()
            .status,
        "dropped"
    );

    // 4. Legacy/system sentinel creators fail closed and require workspace owner.
    for sentinel in ["", "me", "steve", "Steve"] {
        let sentinel_caller = caller(WS, sentinel);
        let ps = changes::store_plan(
            &t.modules,
            &sentinel_caller,
            "contact",
            &prepared,
            plan.clone(),
            Origin::default(),
        )
        .unwrap();
        if sentinel.is_empty() {
            assert_eq!(ps.created_by, None);
            assert!(
                serde_json::to_value(&ps)
                    .unwrap()
                    .get("created_by")
                    .is_none()
            );
        } else {
            assert_eq!(ps.created_by.as_deref(), Some(sentinel));
        }
        for non_owner in [&other, &admin_member, &sentinel_caller] {
            let err = changes::drop_draft(&t.modules, non_owner, &ps.id).unwrap_err();
            assert_eq!(
                err.status(),
                403,
                "sentinel creator={sentinel:?} must refuse {}: {err:?}",
                non_owner.me
            );
        }
        assert_eq!(
            changes::drop_draft(&t.modules, &ws_owner, &ps.id).unwrap(),
            json!({ "ok": true })
        );
    }

    // 5. Wrong workspace or unknown id fails closed with 409.
    let p3 = changes::store_plan(
        &t.modules,
        &drafter,
        "contact",
        &prepared,
        plan,
        Origin::default(),
    )
    .unwrap();
    assert_eq!(
        changes::drop_draft(&t.modules, &caller(WS2, ME), &p3.id)
            .unwrap_err()
            .status(),
        409
    );
    assert_eq!(
        changes::drop_draft(&t.modules, &ws_owner, "chg_missing_a4")
            .unwrap_err()
            .status(),
        409
    );
}
