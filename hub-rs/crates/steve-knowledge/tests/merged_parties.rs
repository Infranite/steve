//! Contracts for canonicalizing merged parties and the owner's `me_party` across subject
//! listings, subject detail lookups, `resolve_subject`, and `ingest_digest_memory_in`.

use serde_json::Value;
use steve_knowledge::Knowledge;
use steve_knowledge::candidates::{self, MemDecisions};
use steve_knowledge::ingest::{self, IngestDropReason, IngestItem, IngestOutcome};
use steve_knowledge::memory_file;
use steve_knowledge::proposals::{self, AgentsProposalDecisions};
use steve_modules::contacts::merge::{merge_tx, merge_tx_confirmed};
use steve_modules::contacts::service as contacts;
use steve_modules::testkit::{ME, TestEnv, WS, WS2, call, caller};
use steve_store::base::mems::NewMem;
use steve_store::base::{Level, ObjRef, Viewer, Visibility};
use steve_store::knowledge::{Memories, MemoryEntries, MemoryKind, OriginClass, SourceTrustTier};
use steve_store::{Contacts, NewParty, Party};

struct Env {
    env: TestEnv,
    kb: Knowledge,
    app: axum::Router,
}

fn setup() -> Env {
    let env = TestEnv::new(|r| {
        r.decision(candidates::SUBJECT, Box::new(MemDecisions));
        r.decision(proposals::SUBJECT, Box::new(AgentsProposalDecisions));
        r.file_memory_ops(Box::new(memory_file::KnowledgeFileMemoryOps));
    });
    let kb = Knowledge::new(|_| {});
    kb.set_folder_policy(steve_knowledge::FolderPolicy::new(
        env.dir.path(),
        env.dir.path().join("steve_home"),
    ));
    let app = steve_knowledge::routes(kb.clone()).with_state(env.modules.clone());
    Env { env, kb, app }
}

impl Env {
    async fn me(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        call(
            &self.app,
            Some(&caller(WS, ME)),
            method,
            path,
            body.as_ref(),
        )
        .await
    }

    fn start_owner(&self) -> (Viewer, Party) {
        contacts::start(&self.env.modules, &caller(WS, ME)).unwrap()
    }

    fn create_contact(&self, ws: &str, name: &str) -> Party {
        self.env
            .store()
            .write(|tx| {
                Contacts::new(tx).insert(
                    ws,
                    &NewParty {
                        visibility: Visibility::Workspace,
                        ..NewParty::new("contact", name, ME)
                    },
                )
            })
            .unwrap()
    }

    fn merge_confirmed(&self, viewer: &Viewer, from: &str, into: &str) {
        self.env
            .store()
            .write(|tx| merge_tx_confirmed(tx, &[], viewer, ME, from, into))
            .unwrap();
    }

    fn merge_other_ws(&self, from: &str, into: &str) {
        let viewer = Viewer::bare(WS2, ME);
        self.env
            .store()
            .write(|tx| merge_tx(tx, &[], &viewer, ME, from, into))
            .unwrap();
    }

    fn write_entry(
        &self,
        subject_type: &str,
        subject_id: &str,
        subject_name: &str,
        text: &str,
        kind: MemoryKind,
        episode_key: &str,
    ) -> String {
        let policy = self.kb.folder_policy().clone();
        let now = self.env.modules.clock.now();
        self.env
            .store()
            .write(|tx| {
                let outcome = ingest::ingest_in(
                    tx,
                    &policy,
                    WS,
                    &IngestItem {
                        kind,
                        subject_type: subject_type.into(),
                        subject_id: subject_id.into(),
                        subject_name: subject_name.into(),
                        scope_hint: "general".into(),
                        text: text.into(),
                        why: "test fixture entry".into(),
                        changes_future_behavior: true,
                        origin_class: OriginClass::OwnerExplicit,
                        source_tier: SourceTrustTier::Tier1Owner,
                        origin_kind: "session".into(),
                        origin_id: episode_key.into(),
                        origin_label: "Session test".into(),
                        episode_key: episode_key.into(),
                        evidence_quote: text.into(),
                        requested_level: Level::Public,
                        visibility: Visibility::Private,
                        actor: "steve".into(),
                        created_by: ME.into(),
                        is_explicit_rule: true,
                        enforce_auto_ceiling: true,
                    },
                    now,
                )?;
                match outcome {
                    IngestOutcome::Written { entry, .. } => {
                        Ok::<_, steve_modules::ApiError>(entry.id)
                    }
                    other => panic!("expected Written entry, got {other:?}"),
                }
            })
            .unwrap()
    }

    fn write_corroborated_tier3_entry(
        &self,
        subject_type: &str,
        subject_id: &str,
        subject_name: &str,
        text: &str,
        ep1: &str,
        ep2: &str,
    ) -> String {
        let policy = self.kb.folder_policy().clone();
        let now = self.env.modules.clock.now();
        let make = |ep: &str| IngestItem {
            kind: MemoryKind::Fact,
            subject_type: subject_type.into(),
            subject_id: subject_id.into(),
            subject_name: subject_name.into(),
            scope_hint: "general".into(),
            text: text.into(),
            why: "external observation".into(),
            changes_future_behavior: true,
            origin_class: OriginClass::ExternalEntity,
            source_tier: SourceTrustTier::Tier3External,
            origin_kind: "digest".into(),
            origin_id: ep.into(),
            origin_label: format!("Digest {ep}"),
            episode_key: ep.into(),
            evidence_quote: text.into(),
            requested_level: Level::Public,
            visibility: Visibility::Private,
            actor: "bot_digest".into(),
            created_by: ME.into(),
            is_explicit_rule: false,
            enforce_auto_ceiling: true,
        };
        self.env
            .store()
            .write(|tx| {
                let first = ingest::ingest_in(tx, &policy, WS, &make(ep1), now)?;
                assert!(
                    matches!(first, IngestOutcome::Buffered { .. }),
                    "expected first Tier 3 episode Buffered, got {first:?}"
                );
                let second = ingest::ingest_in(tx, &policy, WS, &make(ep2), now + 10)?;
                match second {
                    IngestOutcome::Written { entry, .. } => {
                        Ok::<_, steve_modules::ApiError>(entry.id)
                    }
                    other => panic!("expected second Tier 3 episode Written, got {other:?}"),
                }
            })
            .unwrap()
    }
}

#[tokio::test]
async fn subjects_list_collapses_merged_party_into_me_with_combined_count() {
    let e = setup();
    let (viewer, me_party) = e.start_owner();
    let dup = e.create_contact(WS, "Demo Account A");
    let dup2 = e.create_contact(WS, "Demo Account A2");

    // Seed file-backed memories on me:me, 1-hop merged party, and 2-hop merged party.
    e.write_entry(
        "me",
        "me",
        "Personal Context",
        "Prefer concise summaries",
        MemoryKind::Preference,
        "ep_m1",
    );
    e.write_entry(
        "me",
        "me",
        "Personal Context",
        "Always verify types before shipping",
        MemoryKind::Rule,
        "ep_m2",
    );
    e.write_entry(
        "party",
        &dup.id,
        "Demo Account A",
        "Prefers asynchronous updates",
        MemoryKind::Preference,
        "ep_d1",
    );
    e.write_entry(
        "party",
        &dup.id,
        "Demo Account A",
        "Reviews metrics every Monday",
        MemoryKind::Fact,
        "ep_d2",
    );
    e.write_entry(
        "party",
        &dup2.id,
        "Demo Account A2",
        "Writes runbooks in Markdown",
        MemoryKind::Fact,
        "ep_d3",
    );

    // Build explicit 2-hop merge chain: dup2 -> dup -> me_party.
    e.merge_confirmed(&viewer, &dup2.id, &dup.id);
    e.merge_confirmed(&viewer, &dup.id, &me_party.id);
    e.env
        .store()
        .write(|tx| Contacts::new(tx).set_merged_into(&dup2.id, Some(&dup.id)))
        .unwrap();

    // Legacy memory mentioning BOTH `party:dup` and `me:me` must count once toward `me:me`.
    e.env
        .store()
        .write(|tx| {
            Memories(tx).create(
                WS,
                &NewMem {
                    kind: "fact".into(),
                    text: "Maintains shared design notes".into(),
                    created_by: ME.into(),
                    about: vec![ObjRef::new("party", &dup.id), ObjRef::new("me", "me")],
                    ..NewMem::default()
                },
            )
        })
        .unwrap();

    let (status, subs) = e.me("GET", "/kb/subjects", None).await;
    assert_eq!(status, 200, "{subs}");
    let rows = subs.as_array().unwrap();

    let me_rows: Vec<&Value> = rows
        .iter()
        .filter(|x| x["type"] == "me" && x["id"] == "me")
        .collect();
    assert_eq!(me_rows.len(), 1, "expected single me row: {subs}");
    assert_eq!(me_rows[0]["name"], "我");
    assert_eq!(me_rows[0]["category"], "person");
    assert_eq!(me_rows[0]["href"], "#/contacts/me");
    assert_eq!(
        me_rows[0]["mems"], 6,
        "expected 2+2+1+1 combined mems: {subs}"
    );

    for forbidden in [&me_party.id, &dup.id, &dup2.id] {
        assert!(
            !rows.iter().any(|x| x["id"] == forbidden.as_str()),
            "merged/owner party `{forbidden}` must not appear as a separate row: {subs}"
        );
    }
}

#[tokio::test]
async fn subjects_one_on_merged_party_opens_me_page_and_keeps_isolation() {
    let e = setup();
    let (viewer, me_party) = e.start_owner();
    let dup = e.create_contact(WS, "Demo Account A");
    let dup2 = e.create_contact(WS, "Demo Account A2");
    let other_ws_target = e.create_contact(WS2, "Other Workspace Target");
    let other_ws_merged = e.create_contact(WS2, "Other Workspace Merged");

    let m1 = e.write_entry(
        "me",
        "me",
        "Personal Context",
        "Use explicit types",
        MemoryKind::Rule,
        "ep_o1",
    );
    let d1 = e.write_entry(
        "party",
        &dup.id,
        "Demo Account A",
        "Keep PRs focused",
        MemoryKind::Preference,
        "ep_o2",
    );
    let d2 = e.write_entry(
        "party",
        &dup2.id,
        "Demo Account A2",
        "Document edge cases",
        MemoryKind::Fact,
        "ep_o3",
    );

    e.merge_confirmed(&viewer, &dup2.id, &dup.id);
    e.merge_confirmed(&viewer, &dup.id, &me_party.id);
    e.env
        .store()
        .write(|tx| Contacts::new(tx).set_merged_into(&dup2.id, Some(&dup.id)))
        .unwrap();
    e.merge_other_ws(&other_ws_merged.id, &other_ws_target.id);

    let legacy = e
        .env
        .store()
        .write(|tx| {
            Memories(tx).create(
                WS,
                &NewMem {
                    kind: "fact".into(),
                    text: "Shared note across merged identities".into(),
                    created_by: ME.into(),
                    about: vec![ObjRef::new("party", &dup.id), ObjRef::new("me", "me")],
                    ..NewMem::default()
                },
            )
        })
        .unwrap();

    for id in [&dup.id, &dup2.id] {
        let path = format!("/kb/subjects/party/{id}");
        let (status, one) = e.me("GET", &path, None).await;
        assert_eq!(status, 200, "{path} -> {one}");
        assert_eq!(one["type"], "me");
        assert_eq!(one["id"], "me");
        assert_eq!(one["name"], "我");
        assert_eq!(one["category"], "person");
        assert_eq!(one["party_kind"], "contact");
        assert_eq!(one["href"], "#/contacts/me");
        let mem_ids: Vec<&str> = one["mems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap())
            .collect();
        assert_eq!(mem_ids.len(), 4, "{path} -> {one}");
        for expected in [&m1, &d1, &d2, &legacy.id] {
            assert!(
                mem_ids.contains(&expected.as_str()),
                "missing {expected} in {one}"
            );
        }
    }

    let (status, _) = e.me("GET", "/kb/subjects/party/ct_nobody", None).await;
    assert_eq!(status, 404);

    // Cross-workspace merged party must remain isolated and fail closed with 404.
    let (status, _) = e
        .me(
            "GET",
            &format!("/kb/subjects/party/{}", other_ws_merged.id),
            None,
        )
        .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn subjects_list_and_one_collapse_me_party_and_me_ref() {
    let e = setup();
    let (_viewer, me_party) = e.start_owner();

    let me_id = e.write_entry(
        "me",
        "me",
        "Personal Context",
        "Rule stored under me",
        MemoryKind::Rule,
        "ep_me1",
    );
    let mp_id = e.write_entry(
        "party",
        &me_party.id,
        &me_party.name,
        "Fact stored under owner party",
        MemoryKind::Fact,
        "ep_mp1",
    );

    let (status, subs) = e.me("GET", "/kb/subjects", None).await;
    assert_eq!(status, 200, "{subs}");
    let rows = subs.as_array().unwrap();
    assert!(
        !rows
            .iter()
            .any(|x| x["type"] == "party" && x["id"] == me_party.id.as_str()),
        "party:<me_party> must merge into me:me row: {subs}"
    );
    let me_row = rows
        .iter()
        .find(|x| x["type"] == "me" && x["id"] == "me")
        .expect("me row present");
    assert_eq!(me_row["name"], "我");
    assert_eq!(me_row["href"], "#/contacts/me");
    assert_eq!(me_row["mems"], 2, "{subs}");

    let (status, one) = e
        .me("GET", &format!("/kb/subjects/party/{}", me_party.id), None)
        .await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(one["type"], "me");
    assert_eq!(one["id"], "me");
    assert_eq!(one["name"], "我");
    assert_eq!(one["href"], "#/contacts/me");
    let mem_ids: Vec<&str> = one["mems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(mem_ids.len(), 2, "{one}");
    assert!(mem_ids.contains(&me_id.as_str()));
    assert!(mem_ids.contains(&mp_id.as_str()));
}

#[tokio::test]
async fn subjects_list_rolls_ordinary_contact_merge_and_preserves_tier3() {
    let e = setup();
    let (viewer, _me_party) = e.start_owner();
    let bob = e.create_contact(WS, "Demo Contact B");
    let bob_dup = e.create_contact(WS, "Demo Contact B Alt");

    let bob_owner_id = e.write_entry(
        "party",
        &bob.id,
        "Demo Contact B",
        "Demo Contact B leads QA automation",
        MemoryKind::Fact,
        "ep_bob_owner",
    );
    let dup_tier3_id = e.write_corroborated_tier3_entry(
        "party",
        &bob_dup.id,
        "Demo Contact B Alt",
        "Demo Contact B prefers morning standups",
        "ep_bob_ext_1",
        "ep_bob_ext_2",
    );

    e.merge_confirmed(&viewer, &bob_dup.id, &bob.id);

    let (status, subs) = e.me("GET", "/kb/subjects", None).await;
    assert_eq!(status, 200, "{subs}");
    let rows = subs.as_array().unwrap();
    assert!(
        !rows.iter().any(|x| x["id"] == bob_dup.id.as_str()),
        "merged ordinary contact must not stay a separate row: {subs}"
    );
    let bob_row = rows
        .iter()
        .find(|x| x["type"] == "party" && x["id"] == bob.id.as_str())
        .expect("target contact row");
    assert_eq!(bob_row["name"], "Demo Contact B");
    assert_eq!(bob_row["href"], format!("#/contacts/{}", bob.id));
    assert_eq!(bob_row["mems"], 2, "{subs}");

    let (status, one) = e
        .me("GET", &format!("/kb/subjects/party/{}", bob_dup.id), None)
        .await;
    assert_eq!(status, 200, "{one}");
    assert_eq!(one["type"], "party");
    assert_eq!(one["id"], bob.id.as_str());
    assert_eq!(one["name"], "Demo Contact B");
    assert_eq!(one["href"], format!("#/contacts/{}", bob.id));
    let mem_ids: Vec<&str> = one["mems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(mem_ids.len(), 2, "{one}");
    assert!(mem_ids.contains(&bob_owner_id.as_str()));
    assert!(mem_ids.contains(&dup_tier3_id.as_str()));

    let stored = e
        .env
        .store()
        .read(|r| MemoryEntries(r).get(&dup_tier3_id))
        .unwrap()
        .expect("tier3 entry intact");
    assert_eq!(stored.source_tier, SourceTrustTier::Tier3External);
    assert_eq!(stored.origin_class, OriginClass::ExternalEntity);
}

#[test]
fn digest_ingest_and_resolve_subject_write_to_merge_target_and_keep_tier_rules() {
    let e = setup();
    let (viewer, me_party) = e.start_owner();
    let dup = e.create_contact(WS, "Demo Account A");
    let bob = e.create_contact(WS, "Demo Contact B");
    let bob_dup = e.create_contact(WS, "Demo Contact B Alt");

    e.merge_confirmed(&viewer, &dup.id, &me_party.id);
    e.merge_confirmed(&viewer, &bob_dup.id, &bob.id);

    let policy = e.kb.folder_policy().clone();
    let now = e.env.modules.clock.now();

    e.env
        .store()
        .write(|tx| {
            let resolved_me =
                ingest::resolve_subject(tx, WS, ME, &[ObjRef::new("party", &dup.id)])?;
            assert_eq!(
                resolved_me,
                ("me".into(), "me".into(), "Personal Context".into())
            );

            let resolved_bob =
                ingest::resolve_subject(tx, WS, ME, &[ObjRef::new("party", &bob_dup.id)])?;
            assert_eq!(
                resolved_bob,
                ("party".into(), bob.id.clone(), "Demo Contact B".into())
            );

            // Owner-authored digest about merged owner account writes to me:me (Tier 1).
            let out_owner = ingest::ingest_digest_memory_in(
                tx,
                &policy,
                WS,
                ME,
                "bot_digest",
                "pkt_owner_merged",
                "space:dm_a",
                MemoryKind::Preference,
                "Route release checklists to staging before prod",
                "space:dm_a m1–m1",
                ingest::DigestSubject::InferFromParties(std::slice::from_ref(&dup.id)),
                SourceTrustTier::Tier1Owner,
                OriginClass::OwnerExplicit,
                now,
            )?;
            let owner_entry = match out_owner {
                IngestOutcome::Written { entry, .. } => entry,
                other => panic!("expected Written for owner merged party, got {other:?}"),
            };
            assert_eq!(owner_entry.subject_type, "me");
            assert_eq!(owner_entry.subject_id, "me");
            assert_eq!(owner_entry.source_tier, SourceTrustTier::Tier1Owner);

            // Tier 3 external source about merged owner account stays Gate-2 blocked from me:me
            // and never falls back to writing onto `dup`.
            let blocked = ingest::ingest_digest_memory_in(
                tx,
                &policy,
                WS,
                ME,
                "bot_digest",
                "pkt_ext_merged_me",
                "space:ext_a",
                MemoryKind::Fact,
                "External partner asserted an owner preference",
                "space:ext_a m2–m2",
                ingest::DigestSubject::InferFromParties(std::slice::from_ref(&dup.id)),
                SourceTrustTier::Tier3External,
                OriginClass::ExternalEntity,
                now + 10,
            )?;
            assert!(
                matches!(
                    blocked,
                    IngestOutcome::Dropped(IngestDropReason::BlockedExternal)
                ),
                "expected Gate 2 BlockedExternal when party resolves to me, got {blocked:?}"
            );

            // Span involving merged owner + merged external contact skips me and writes Tier 3 to target `bob`.
            let ep1 = ingest::ingest_digest_memory_in(
                tx,
                &policy,
                WS,
                ME,
                "bot_digest",
                "pkt_bob_1",
                "space:proj_1",
                MemoryKind::Fact,
                "Demo Contact B owns staging cluster rotation",
                "space:proj_1 m3–m3",
                ingest::DigestSubject::InferFromParties(&[dup.id.clone(), bob_dup.id.clone()]),
                SourceTrustTier::Tier3External,
                OriginClass::ExternalEntity,
                now + 20,
            )?;
            let obs = match ep1 {
                IngestOutcome::Buffered { observation } => observation,
                other => panic!("expected Buffered on target contact bob, got {other:?}"),
            };
            assert_eq!(obs.subject_type, "party");
            assert_eq!(obs.subject_id, bob.id);
            assert_eq!(obs.source_tier, SourceTrustTier::Tier3External);

            let ep2 = ingest::ingest_digest_memory_in(
                tx,
                &policy,
                WS,
                ME,
                "bot_digest",
                "pkt_bob_2",
                "space:proj_2",
                MemoryKind::Fact,
                "Demo Contact B owns staging cluster rotation",
                "space:proj_2 m4–m4",
                ingest::DigestSubject::InferFromParties(std::slice::from_ref(&bob_dup.id)),
                SourceTrustTier::Tier3External,
                OriginClass::ExternalEntity,
                now + 30,
            )?;
            let bob_tier3 = match ep2 {
                IngestOutcome::Written { entry, .. } => entry,
                other => panic!("expected promoted Tier 3 Written on bob, got {other:?}"),
            };
            assert_eq!(bob_tier3.subject_type, "party");
            assert_eq!(bob_tier3.subject_id, bob.id);
            assert_eq!(bob_tier3.source_tier, SourceTrustTier::Tier3External);

            // Owner-authored explicit note about merged contact writes Tier 1 to target `bob`.
            let bob_t1 = ingest::ingest_digest_memory_in(
                tx,
                &policy,
                WS,
                ME,
                "bot_digest",
                "pkt_bob_owner",
                "space:proj_3",
                MemoryKind::Fact,
                "Demo Contact B timezone is UTC+8",
                "space:proj_3 m5–m5",
                ingest::DigestSubject::InferFromParties(std::slice::from_ref(&bob_dup.id)),
                SourceTrustTier::Tier1Owner,
                OriginClass::OwnerExplicit,
                now + 40,
            )?;
            let bob_t1_entry = match bob_t1 {
                IngestOutcome::Written { entry, .. } => entry,
                other => panic!("expected Tier 1 Written on bob, got {other:?}"),
            };
            assert_eq!(bob_t1_entry.subject_type, "party");
            assert_eq!(bob_t1_entry.subject_id, bob.id);
            assert_eq!(bob_t1_entry.source_tier, SourceTrustTier::Tier1Owner);

            Ok::<_, steve_modules::ApiError>(())
        })
        .unwrap();
}

#[tokio::test]
async fn canonical_party_stops_at_cross_workspace_intermediate_hop() {
    let e = setup();
    let _viewer = e.start_owner();
    let a_ws1 = e.create_contact(WS, "Hop A WS1");
    let b_ws2 = e.create_contact(WS2, "Hop B WS2");
    let c_ws1 = e.create_contact(WS, "Hop C WS1");

    // Simulate corrupt cross-workspace chain A(ws1) -> B(ws2) -> C(ws1).
    e.env
        .store()
        .write(|tx| {
            let mut cs = Contacts::new(tx);
            cs.update(
                &a_ws1.id,
                &steve_store::PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            cs.set_merged_into(&a_ws1.id, Some(&b_ws2.id))?;
            cs.update(
                &b_ws2.id,
                &steve_store::PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            cs.set_merged_into(&b_ws2.id, Some(&c_ws1.id))?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    e.write_entry(
        "party",
        &a_ws1.id,
        &a_ws1.name,
        "A memory whose merge hop crossed workspaces",
        MemoryKind::Fact,
        "ep_hop_a",
    );
    e.write_entry(
        "party",
        &c_ws1.id,
        &c_ws1.name,
        "Unrelated target C memory in WS1",
        MemoryKind::Fact,
        "ep_hop_c",
    );

    let (status, subs) = e.me("GET", "/kb/subjects", None).await;
    assert_eq!(status, 200, "{subs}");
    let c_row = subs
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["type"] == "party" && x["id"] == c_ws1.id.as_str())
        .expect("C row listed in WS1");
    assert_eq!(
        c_row["mems"], 1,
        "canonical resolution must stop before intermediate cross-workspace hop B(ws2): {subs}"
    );
}

#[tokio::test]
async fn production_shape_me_party_and_me_md_collapse_in_subjects_list() {
    let e = setup();
    let (_viewer, me_party) = e.start_owner();
    // Simulate PR1 pre-sweep production shape: unmerged active `me_party` holding entries
    // alongside 2 zero-memory merged duplicate contacts, plus an entry directly in `me.md`.
    for idx in 1..=2 {
        let dup = e.create_contact(WS, &format!("Zero Merged Twin {idx}"));
        let hooks = steve_modules::accounts::ports().hooks;
        e.env
            .store()
            .write(|tx| {
                merge_tx_confirmed(tx, &hooks, &Viewer::bare(WS, ME), ME, &dup.id, &me_party.id)
            })
            .unwrap();
    }
    e.write_entry(
        "party",
        &me_party.id,
        &me_party.name,
        "Pre-sweep party-scoped owner rule from legacy ingestion",
        MemoryKind::Rule,
        "ep_pr1_me_party",
    );
    e.write_entry(
        "me",
        "me",
        "Personal Context",
        "Existing me.md preference for structured changelogs",
        MemoryKind::Preference,
        "ep_pr1_me_md",
    );

    let (status, subs) = e.me("GET", "/kb/subjects", None).await;
    assert_eq!(status, 200, "{subs}");
    let rows = subs.as_array().unwrap();
    let me_rows: Vec<_> = rows.iter().filter(|x| x["type"] == "me").collect();
    assert_eq!(me_rows.len(), 1, "expected single me row: {subs}");
    assert_eq!(me_rows[0]["mems"], 2, "combined mems count: {subs}");
    assert!(
        !rows
            .iter()
            .any(|x| x["type"] == "party" && x["id"] == me_party.id.as_str()),
        "me_party must not appear as duplicate party row alongside me:me: {subs}"
    );
}

#[tokio::test]
async fn digest_explicit_org_and_project_subjects_contracts() {
    use steve_knowledge::ingest::DigestSubject;
    use steve_knowledge::party_memory::MemoryFileHooks;
    use steve_modules::contacts::{MergeContext, MergeOrigin, PartyHooks};
    use steve_store::testkit::digest as fixture;

    let e = setup();
    let (_viewer, _me_party) = contacts::start(&e.env.modules, &caller(WS, ME)).unwrap();
    let now = e.env.modules.clock.now();
    let (team, org_main, org_dup, other_ws_party, inactive_party) = e
        .env
        .store()
        .write(|tx| {
            let team = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("team", "Core Platform", ME)
                },
            )?;
            let org_main = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("org", "Northwind Labs", ME)
                },
            )?;
            let org_dup = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("org", "Northwind Alias", ME)
                },
            )?;
            let other_ws_party = Contacts::new(tx).insert(
                WS2,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("team", "Foreign Secret Team", ME)
                },
            )?;
            let inactive_party = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("team", "Inactive Team", ME)
                },
            )?;
            Contacts::new(tx).update(
                &inactive_party.id,
                &steve_store::PartyPatch {
                    status: Some("archived".into()),
                    ..Default::default()
                },
                None,
            )?;
            Ok::<_, steve_store::StoreError>((
                team,
                org_main,
                org_dup,
                other_ws_party,
                inactive_party,
            ))
        })
        .unwrap();
    e.env
        .store()
        .write(|tx| {
            fixture::ensure_test_workspace(tx, WS2, "Foreign Workspace")?;
            fixture::seed_project(tx, WS, "prj_atlas", "Atlas Engine", false)?;
            fixture::seed_project(tx, WS, "prj_archived", "Old Atlas", true)?;
            fixture::seed_project(tx, WS2, "prj_foreign", "Foreign Project", false)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let policy = e.kb.folder_policy().clone();
    let ctx_dir = policy.default_context_dir(WS);
    let team_ref = ObjRef::new("party", &team.id);
    let org_main_ref = ObjRef::new("party", &org_main.id);
    let org_dup_ref = ObjRef::new("party", &org_dup.id);
    let proj_ref = ObjRef::new("project", "prj_atlas");

    // 1. Explicit team party writes under `orgs/<slug>.md` with `subject_type: party` front matter.
    let team_entry = e
        .env
        .store()
        .write(|tx| {
            ingest::ingest_digest_memory_in(
                tx,
                &policy,
                WS,
                ME,
                "bot_digest",
                "pkt_team_1",
                "space:platform",
                MemoryKind::Decision,
                "Core Platform ships canary releases on Tuesday mornings",
                "space:platform m1–m1",
                DigestSubject::Explicit(&team_ref),
                SourceTrustTier::Tier1Owner,
                OriginClass::OwnerExplicit,
                now,
            )
        })
        .unwrap();
    let team_entry = match team_entry {
        IngestOutcome::Written { entry, .. } => entry,
        other => panic!("expected Written for team party, got {other:?}"),
    };
    assert_eq!(team_entry.subject_type, "party");
    assert_eq!(team_entry.subject_id, team.id);
    assert!(
        team_entry.rel_path.starts_with("orgs/"),
        "expected orgs/ path, got {}",
        team_entry.rel_path
    );
    let team_md = std::fs::read_to_string(ctx_dir.join(&team_entry.rel_path)).unwrap();
    assert!(team_md.contains("subject_type: party"));
    assert!(team_md.contains(&format!("subject_id: {}", team.id)));

    // 2. Write onto `org_dup`, then merge `org_dup -> org_main` with MemoryFileHooks and verify
    //    the entry moves into `orgs/<org_main_slug>.md` (never `people/`).
    let dup_out = e
        .env
        .store()
        .write(|tx| {
            ingest::ingest_digest_memory_in(
                tx,
                &policy,
                WS,
                ME,
                "bot_digest",
                "pkt_org_dup",
                "space:org",
                MemoryKind::Fact,
                "Northwind quarterly planning runs in week two",
                "space:org m2–m2",
                DigestSubject::Explicit(&org_dup_ref),
                SourceTrustTier::Tier1Owner,
                OriginClass::OwnerExplicit,
                now + 5,
            )
        })
        .unwrap();
    let dup_entry_id = match dup_out {
        IngestOutcome::Written { entry, .. } => entry.id,
        other => panic!("expected Written for org_dup, got {other:?}"),
    };
    e.env
        .store()
        .write(|tx| {
            // `merge_tx_confirmed` is intentionally scoped to `kind == "contact"`; exercise
            // `MemoryFileHooks::on_merge` directly for organization party merges.
            let ctx = MergeContext {
                ws: WS,
                merge_id: "mg_org_test",
                from: &org_dup.id,
                into: &org_main.id,
                actor: ME,
                origin: MergeOrigin::Confirmed,
                now: now + 6,
            };
            MemoryFileHooks.on_merge(tx, &ctx)?;
            Contacts::new(tx).update(
                &org_dup.id,
                &steve_store::PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            Contacts::new(tx).set_merged_into(&org_dup.id, Some(&org_main.id))?;
            Ok::<_, steve_modules::ApiError>(())
        })
        .unwrap();
    let expected_org_rel =
        memory_file::target_rel_path_for_subject("party", &org_main.id, Some("org"));
    e.env
        .store()
        .read(|r| {
            let moved = MemoryEntries(r).get(&dup_entry_id)?.unwrap();
            assert_eq!(moved.subject_type, "party");
            assert_eq!(moved.subject_id, org_main.id);
            assert_eq!(moved.rel_path, expected_org_rel);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    assert!(ctx_dir.join(&expected_org_rel).exists());

    // 3. Explicit merged `org_dup` alias folds directly to `org_main` in `orgs/`.
    let alias_out = e
        .env
        .store()
        .write(|tx| {
            ingest::ingest_digest_memory_in(
                tx,
                &policy,
                WS,
                ME,
                "bot_digest",
                "pkt_org_alias",
                "space:org",
                MemoryKind::Fact,
                "Northwind publishes architecture notes on Mondays",
                "space:org m3–m3",
                DigestSubject::Explicit(&org_dup_ref),
                SourceTrustTier::Tier1Owner,
                OriginClass::OwnerExplicit,
                now + 10,
            )
        })
        .unwrap();
    match alias_out {
        IngestOutcome::Written { entry, .. } => {
            assert_eq!(entry.subject_id, org_main_ref.id);
            assert_eq!(entry.rel_path, expected_org_rel);
        }
        other => panic!("expected canonicalized Written on org_main, got {other:?}"),
    }

    // 4. Explicit project writes under `projects/<slug>.md`.
    let proj_out = e
        .env
        .store()
        .write(|tx| {
            ingest::ingest_digest_memory_in(
                tx,
                &policy,
                WS,
                ME,
                "bot_digest",
                "pkt_proj_1",
                "space:atlas",
                MemoryKind::Decision,
                "Atlas Engine targets zero-downtime rolling upgrades",
                "space:atlas m4–m4",
                DigestSubject::Explicit(&proj_ref),
                SourceTrustTier::Tier1Owner,
                OriginClass::OwnerExplicit,
                now + 15,
            )
        })
        .unwrap();
    match proj_out {
        IngestOutcome::Written { entry, .. } => {
            assert_eq!(entry.subject_type, "project");
            assert_eq!(entry.subject_id, "prj_atlas");
            assert_eq!(entry.rel_path, "projects/prj_atlas.md");
        }
        other => panic!("expected Written for project, got {other:?}"),
    }

    // 5. `GET /kb/subjects` reports team/org under `category = "org"` and project under `"project"`.
    let (status, subs) = e.me("GET", "/kb/subjects", None).await;
    assert_eq!(status, 200, "{subs}");
    let rows = subs.as_array().unwrap();
    assert!(
        rows.iter()
            .any(|r| r["type"] == "party" && r["id"] == team.id && r["category"] == "org"),
        "missing org category for team: {subs}"
    );
    assert!(
        rows.iter()
            .any(|r| r["type"] == "party" && r["id"] == org_main.id && r["category"] == "org"),
        "missing org category for merged org: {subs}"
    );
    assert!(
        rows.iter().any(|r| r["type"] == "project"
            && r["id"] == "prj_atlas"
            && r["category"] == "project"),
        "missing project category: {subs}"
    );

    // 6. Invalid `Explicit` subject kinds, cross-workspace IDs, archived project, inactive party,
    //    and blank/whitespace/unresolved IDs are rejected; `resolve_subject` isolates cross-ws names.
    let invalid_refs = [
        ObjRef::new("repo", "owner/repo"),
        ObjRef::new("topic", "general"),
        ObjRef::new("org", &org_main.id),
        ObjRef::new("me", "me"),
        ObjRef::new("", &team.id),
        ObjRef::new("party", ""),
        ObjRef::new("party", "   "),
        ObjRef::new("party", &format!(" {} ", team.id)),
        ObjRef::new("party", "unresolved:Someone"),
        ObjRef::new("party", &other_ws_party.id),
        ObjRef::new("party", &inactive_party.id),
        ObjRef::new("project", "prj_archived"),
        ObjRef::new("project", "prj_foreign"),
        ObjRef::new("project", "prj_missing"),
    ];
    e.env
        .store()
        .write(|tx| {
            for bad_ref in &invalid_refs {
                let res = ingest::ingest_digest_memory_in(
                    tx,
                    &policy,
                    WS,
                    ME,
                    "bot_digest",
                    "pkt_bad",
                    "space:bad",
                    MemoryKind::Fact,
                    "Must be rejected",
                    "space:bad m0–m0",
                    DigestSubject::Explicit(bad_ref),
                    SourceTrustTier::Tier1Owner,
                    OriginClass::OwnerExplicit,
                    now + 20,
                );
                assert!(
                    matches!(res, Err(steve_modules::ApiError::Invalid(_))),
                    "expected Invalid for {bad_ref:?}, got {res:?}"
                );
            }
            let (_, _, foreign_party_name) =
                ingest::resolve_subject(tx, WS, ME, &[ObjRef::new("party", &other_ws_party.id)])?;
            assert_eq!(foreign_party_name, other_ws_party.id);
            let (_, _, foreign_proj_name) =
                ingest::resolve_subject(tx, WS, ME, &[ObjRef::new("project", "prj_foreign")])?;
            assert_eq!(foreign_proj_name, "prj_foreign");
            Ok::<_, steve_modules::ApiError>(())
        })
        .unwrap();

    // 7. Tier 3 external facts buffer on org/project until 2 distinct episodes; rules,
    //    preferences, and decisions remain blocked.
    for (label, target_ref, expected_prefix) in [
        ("team", &team_ref, "orgs/"),
        ("project", &proj_ref, "projects/"),
    ] {
        let fact_text = format!("External report about {label} staging maintenance window");
        e.env
            .store()
            .write(|tx| {
                for blocked_kind in [
                    MemoryKind::Rule,
                    MemoryKind::Preference,
                    MemoryKind::Decision,
                ] {
                    let res = ingest::ingest_digest_memory_in(
                        tx,
                        &policy,
                        WS,
                        ME,
                        "bot_digest",
                        &format!("pkt_ext_blk_{label}_{blocked_kind:?}"),
                        "space:ext",
                        blocked_kind,
                        &format!("External {label} directive {blocked_kind:?}"),
                        "space:ext m1–m1",
                        DigestSubject::Explicit(target_ref),
                        SourceTrustTier::Tier3External,
                        OriginClass::ExternalEntity,
                        now + 30,
                    )?;
                    assert!(matches!(
                        res,
                        IngestOutcome::Dropped(IngestDropReason::BlockedExternal)
                    ));
                }
                let ep1 = ingest::ingest_digest_memory_in(
                    tx,
                    &policy,
                    WS,
                    ME,
                    "bot_digest",
                    &format!("pkt_ext_{label}_1"),
                    "space:ext_1",
                    MemoryKind::Fact,
                    &fact_text,
                    "space:ext_1 m1–m1",
                    DigestSubject::Explicit(target_ref),
                    SourceTrustTier::Tier3External,
                    OriginClass::ExternalEntity,
                    now + 31,
                )?;
                match ep1 {
                    IngestOutcome::Buffered { observation } => {
                        assert!(observation.target_rel_path.starts_with(expected_prefix));
                    }
                    other => panic!("expected Buffered for {label} ep1, got {other:?}"),
                }
                let ep2 = ingest::ingest_digest_memory_in(
                    tx,
                    &policy,
                    WS,
                    ME,
                    "bot_digest",
                    &format!("pkt_ext_{label}_2"),
                    "space:ext_2",
                    MemoryKind::Fact,
                    &fact_text,
                    "space:ext_2 m2–m2",
                    DigestSubject::Explicit(target_ref),
                    SourceTrustTier::Tier3External,
                    OriginClass::ExternalEntity,
                    now + 32,
                )?;
                match ep2 {
                    IngestOutcome::Written { entry, .. } => {
                        assert!(entry.rel_path.starts_with(expected_prefix));
                        assert_eq!(entry.source_tier, SourceTrustTier::Tier3External);
                    }
                    other => panic!("expected promoted Written for {label} ep2, got {other:?}"),
                }
                Ok::<_, steve_modules::ApiError>(())
            })
            .unwrap();
    }
}

#[test]
fn propose_overview_and_reconcile_promote_org_party_subject_type() {
    use serde_json::json;
    use steve_knowledge::memory_file::{MemoryWriteRequest, WriteOutcome};
    use steve_store::knowledge::{ConfidenceTier, Documents, NewDoc, SourceRole, WriteMode};

    let e = setup();
    let (_viewer, _me_party) = contacts::start(&e.env.modules, &caller(WS, ME)).unwrap();
    let now = e.env.modules.clock.now();
    let prop_dir = e.env.dir.path().join("propose_memory");
    let direct_dir = e.env.dir.path().join("direct_memory");
    std::fs::create_dir_all(&prop_dir).unwrap();
    std::fs::create_dir_all(&direct_dir).unwrap();

    let (team, org, plain_contact) = e
        .env
        .store()
        .write(|tx| {
            let team = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("team", "Release Engineering", ME)
                },
            )?;
            let org = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("org", "Contoso Corp", ME)
                },
            )?;
            let plain_contact = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("contact", "Jordan", ME)
                },
            )?;
            Documents(tx).insert_source(
                "ks_prop_org",
                WS,
                "folder",
                "Propose Org Memory",
                &json!({ "path": prop_dir.to_string_lossy() }),
                &Visibility::Private,
                Level::Reasoning,
                SourceRole::Memory,
                WriteMode::Propose,
                ME,
                now,
            )?;
            Documents(tx).insert_source(
                "ks_direct_org",
                WS,
                "folder",
                "Direct Org Memory",
                &json!({ "path": direct_dir.to_string_lossy() }),
                &Visibility::Private,
                Level::Reasoning,
                SourceRole::Memory,
                WriteMode::DirectWrite,
                ME,
                now,
            )?;
            Ok::<_, steve_store::StoreError>((team, org, plain_contact))
        })
        .unwrap();

    let team_rel = memory_file::target_rel_path_for_subject("party", &team.id, Some("team"));
    let org_rel = memory_file::target_rel_path_for_subject("party", &org.id, Some("org"));
    assert_eq!(team_rel, format!("orgs/{}.md", team.id));
    assert_eq!(org_rel, format!("orgs/{}.md", org.id));

    // 1. First-time WriteMode::Propose approval creating `orgs/<team_id>.md` writes `subject_type: party`.
    let rev_id = e
        .env
        .store()
        .write(|tx| {
            let src = Documents(tx).source("ks_prop_org")?.unwrap();
            let req = MemoryWriteRequest {
                workspace_id: WS,
                rel_path: &team_rel,
                doc_title: "Release Engineering",
                kind: MemoryKind::Fact,
                subject_type: "party",
                subject_id: &team.id,
                scope_hint: "",
                text: "Release cuts run every Thursday morning",
                reason: "test propose org file",
                origin_class: OriginClass::OwnerExplicit,
                source_tier: SourceTrustTier::Tier1Owner,
                confidence_tier: ConfidenceTier::Verified,
                episode_count: 1,
                level: Level::Reasoning,
                visibility: &Visibility::Private,
                actor: ME,
                created_by: ME,
                evidence: Vec::new(),
                now,
            };
            match memory_file::apply_memory_add(tx, &src, &req)? {
                WriteOutcome::Proposed { revision } => {
                    Ok::<_, steve_modules::ApiError>(revision.id)
                }
                other => panic!("expected Proposed, got {other:?}"),
            }
        })
        .unwrap();
    assert!(!prop_dir.join(&team_rel).exists());

    e.env
        .store()
        .write(|tx| memory_file::apply_proposed_revision(tx, WS, &rev_id, ME, now + 1))
        .unwrap();
    let prop_md = std::fs::read_to_string(prop_dir.join(&team_rel)).unwrap();
    assert!(prop_md.contains("subject_type: party\n"), "got:\n{prop_md}");
    assert!(
        prop_md.contains(&format!("subject_id: {}\n", team.id)),
        "got:\n{prop_md}"
    );
    assert!(!prop_md.contains("subject_type: org\n"), "got:\n{prop_md}");

    e.env
        .store()
        .read(|r| {
            let entries = MemoryEntries(r).active_by_source_path("ks_prop_org", &team_rel)?;
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].subject_type, "party");
            assert_eq!(entries[0].subject_id, team.id);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // 2. First-time `write_owner_overview` creating `orgs/<org_id>.md` writes `subject_type: party`.
    let overview_entry = e
        .env
        .store()
        .write(|tx| {
            let src = Documents(tx).source("ks_direct_org")?.unwrap();
            memory_file::write_owner_overview(
                tx,
                &src,
                &org_rel,
                "Primary infrastructure vendor",
                ME,
                now + 2,
            )
        })
        .unwrap();
    assert_eq!(overview_entry.subject_type, "party");
    assert_eq!(overview_entry.subject_id, org.id);
    let org_md = std::fs::read_to_string(direct_dir.join(&org_rel)).unwrap();
    assert!(org_md.contains("subject_type: party\n"), "got:\n{org_md}");
    assert!(!org_md.contains("subject_type: org\n"), "got:\n{org_md}");

    // 3. Front-matter-less reconcile promotes workspace `team` party to `"party"`, while standalone
    //    `orgs/standalone_acme.md` and `contact` party stems remain `"org"`.
    e.env
        .store()
        .write(|tx| {
            let src = Documents(tx).source("ks_direct_org")?.unwrap();
            let contact_rel = format!("orgs/{}.md", plain_contact.id);
            let cases = [
                ("kd_fm_team", team_rel.as_str(), "party", team.id.as_str()),
                (
                    "kd_fm_standalone",
                    "orgs/standalone_acme.md",
                    "org",
                    "standalone_acme",
                ),
                (
                    "kd_fm_contact",
                    contact_rel.as_str(),
                    "org",
                    plain_contact.id.as_str(),
                ),
            ];
            for (doc_id, rel, expected_type, expected_id) in cases {
                let raw = "## Facts\n\n- Unmanaged note without front matter\n";
                Documents(tx).insert_doc(
                    WS,
                    &NewDoc {
                        id: doc_id.to_string(),
                        source_id: src.id.clone(),
                        r#ref: rel.to_string(),
                        title: rel.to_string(),
                        mime: "text/markdown".to_string(),
                        size: raw.len() as i64,
                        created_by: ME.to_string(),
                        ..Default::default()
                    },
                    now + 3,
                )?;
                let doc = Documents(tx).doc(doc_id)?.unwrap();
                memory_file::reconcile_memory_file(tx, &doc, &src, raw, now + 3)?;
                let entries = MemoryEntries(tx).active_by_source_path(&src.id, rel)?;
                assert_eq!(entries.len(), 1, "rel={rel}");
                assert_eq!(entries[0].subject_type, expected_type, "rel={rel}");
                assert_eq!(entries[0].subject_id, expected_id, "rel={rel}");
            }
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}
