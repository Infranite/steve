//! Contracts for PR 2: memories, observations, and tombstones follow party merges and splits,
//! and verified owner `me_party` memories reconcile into `me.md`.

use std::sync::Arc;

use serde_json::json;
use steve_knowledge::ingest::{self, IngestDropReason, IngestItem, IngestOutcome};
use steve_knowledge::memory_file;
use steve_knowledge::party_memory::{
    MemoryFileHooks, reconcile_workspace_party_memories, reconcile_workspace_party_memories_tx,
};
use steve_knowledge::{FolderPolicy, Knowledge, sync};
use steve_modules::contacts::PartyHooks;
use steve_modules::contacts::merge::{Moved, merge_tx, merge_tx_confirmed, split_tx};
use steve_modules::contacts::service as contacts;
use steve_modules::testkit::{ME, TestEnv, WS, caller};
use steve_store::base::{Level, Viewer, Visibility};
use steve_store::knowledge::{
    ConfidenceTier, Documents, EntryStatus, MemoryEntries, MemoryEvidences, MemoryKind,
    MemoryRevisions, NewRejectedPattern, Observations, OriginClass, RejectedPatterns,
    RejectionReason, RevisionStatus, SourceRow, SourceTrustTier, WriteMode,
};
use steve_store::{
    ContactMerge, ContactMerges, Contacts, NewParty, Party, PartyPatch, Store, UserRows,
};

fn setup() -> (TestEnv, Knowledge) {
    let env = TestEnv::new(|_| {});
    let kb = Knowledge::new(|_| {});
    kb.set_folder_policy(FolderPolicy::new(
        env.dir.path(),
        env.dir.path().join("steve_home"),
    ));
    (env, kb)
}

fn create_contact(store: &Store, name: &str) -> Party {
    store
        .write(|tx| {
            Contacts::new(tx).insert(
                WS,
                &NewParty {
                    visibility: Visibility::Workspace,
                    ..NewParty::new("contact", name, ME)
                },
            )
        })
        .unwrap()
}

struct ProvenanceFixture<'a> {
    subject_type: &'a str,
    subject_id: &'a str,
    subject_name: &'a str,
    text: &'a str,
    origin_class: OriginClass,
    source_tier: SourceTrustTier,
    episode_key: &'a str,
}

fn write_with_provenance(env: &TestEnv, kb: &Knowledge, fixture: ProvenanceFixture<'_>) -> String {
    let policy = kb.folder_policy().clone();
    let now = env.modules.clock.now();
    env.store()
        .write(|tx| {
            let outcome = ingest::ingest_in(
                tx,
                &policy,
                WS,
                &IngestItem {
                    kind: MemoryKind::Fact,
                    subject_type: fixture.subject_type.into(),
                    subject_id: fixture.subject_id.into(),
                    subject_name: fixture.subject_name.into(),
                    scope_hint: "general".into(),
                    text: fixture.text.into(),
                    why: "fixture signal".into(),
                    changes_future_behavior: true,
                    origin_class: fixture.origin_class,
                    source_tier: fixture.source_tier,
                    origin_kind: "session".into(),
                    origin_id: fixture.episode_key.into(),
                    origin_label: "Session fixture".into(),
                    episode_key: fixture.episode_key.into(),
                    evidence_quote: fixture.text.into(),
                    requested_level: Level::Public,
                    visibility: Visibility::Private,
                    actor: "steve".into(),
                    created_by: ME.into(),
                    is_explicit_rule: fixture.origin_class == OriginClass::OwnerExplicit,
                    enforce_auto_ceiling: true,
                },
                now,
            )?;
            match outcome {
                IngestOutcome::Written { entry, .. } => Ok::<_, steve_modules::ApiError>(entry.id),
                other => panic!("expected Written entry, got {other:?}"),
            }
        })
        .unwrap()
}

fn write_fact(
    env: &TestEnv,
    kb: &Knowledge,
    subject_type: &str,
    subject_id: &str,
    subject_name: &str,
    text: &str,
    episode_key: &str,
) -> String {
    write_with_provenance(
        env,
        kb,
        ProvenanceFixture {
            subject_type,
            subject_id,
            subject_name,
            text,
            origin_class: OriginClass::OwnerExplicit,
            source_tier: SourceTrustTier::Tier1Owner,
            episode_key,
        },
    )
}

fn hooks_with_memory() -> Vec<Arc<dyn PartyHooks>> {
    let mut hooks = steve_modules::accounts::ports().hooks;
    hooks.push(Arc::new(MemoryFileHooks));
    hooks
}

fn promote_external_two_episodes(
    env: &TestEnv,
    kb: &Knowledge,
    party: &Party,
    text: &str,
    prefix: &str,
) -> String {
    let policy = kb.folder_policy().clone();
    let now = env.modules.clock.now();
    env.store()
        .write(|tx| {
            let mut item = IngestItem {
                kind: MemoryKind::Fact,
                subject_type: "party".into(),
                subject_id: party.id.clone(),
                subject_name: party.name.clone(),
                scope_hint: "general".into(),
                text: text.into(),
                why: "external observation".into(),
                changes_future_behavior: true,
                origin_class: OriginClass::ExternalEntity,
                source_tier: SourceTrustTier::Tier3External,
                origin_kind: "channel".into(),
                origin_id: format!("{prefix}_1"),
                origin_label: "Group chat 1".into(),
                episode_key: format!("{prefix}_1"),
                evidence_quote: text.into(),
                requested_level: Level::Public,
                visibility: Visibility::Private,
                actor: "steve".into(),
                created_by: "bot".into(),
                is_explicit_rule: false,
                enforce_auto_ceiling: true,
            };
            let first = ingest::ingest_in(tx, &policy, WS, &item, now)?;
            assert!(matches!(first, IngestOutcome::Buffered { .. }));
            item.origin_id = format!("{prefix}_2");
            item.origin_label = "Group chat 2".into();
            item.episode_key = format!("{prefix}_2");
            let second = ingest::ingest_in(tx, &policy, WS, &item, now + 5)?;
            match second {
                IngestOutcome::Written { entry, .. } => Ok::<_, steve_modules::ApiError>(entry.id),
                other => panic!("expected promoted Written entry, got {other:?}"),
            }
        })
        .unwrap()
}

fn set_default_source_write_mode(env: &TestEnv, kb: &Knowledge, mode: WriteMode) -> SourceRow {
    let policy = kb.folder_policy().clone();
    let now = env.modules.clock.now();
    env.store()
        .write(|tx| {
            let mut src = memory_file::ensure_default_memory_source(tx, &policy, WS, ME, now)?;
            src.write_mode = mode;
            Documents(tx).update_source(&src, now)?;
            Ok::<_, steve_modules::ApiError>(src)
        })
        .unwrap()
}

#[test]
fn confirmed_merge_into_me_moves_entries_and_deletes_old_file() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Demo External Twin");
    let entry_id = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        "Prefers plain diffs before screenshots",
        "ep_merge_me_1",
    );

    let hooks = hooks_with_memory();
    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();

    env.store()
        .read(|r| {
            let moved = MemoryEntries(r)
                .get(&entry_id)?
                .expect("entry still exists with same id");
            assert_eq!(moved.subject_type, "me");
            assert_eq!(moved.subject_id, "me");
            assert_eq!(moved.rel_path, "me.md");
            assert_eq!(moved.source_tier, SourceTrustTier::Tier1Owner);
            assert_eq!(moved.origin_class, OriginClass::OwnerReattributed);
            assert_eq!(moved.confidence_tier, ConfidenceTier::Provisional);
            assert_ne!(moved.confidence_tier, ConfidenceTier::Verified);
            assert_eq!(moved.episode_count, 1);

            let evs = MemoryEvidences(r).list_for_entry(&entry_id)?;
            assert!(
                evs.iter()
                    .any(|e| e.origin_kind == "party_merge" && e.origin_id == mg_id),
                "expected party_merge evidence row: {evs:?}"
            );
            let src = Documents(r)
                .memory_folder_sources(WS)?
                .into_iter()
                .next()
                .unwrap();
            assert!(
                Documents(r)
                    .doc_by_ref(&src.id, &format!("people/{}.md", dup.id))?
                    .is_none()
            );
            assert!(Documents(r).doc_by_ref(&src.id, "me.md")?.is_some());
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    assert!(!ctx_dir.join(format!("people/{}.md", dup.id)).exists());
    assert!(ctx_dir.join("me.md").exists());
}

#[test]
fn startup_sweep_moves_verified_me_party_22_entries_to_me_md() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    assert!(me_party.rels.iter().any(|r| r == "me"));
    for idx in 1..=2 {
        let zero = create_contact(env.store(), &format!("Zero Twin {idx}"));
        let hooks = hooks_with_memory();
        env.store()
            .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &zero.id, &me_party.id))
            .unwrap();
    }

    let sample_texts = [
        "Morning standup starts promptly at 09:30 Asia/Shanghai",
        "Keep PostgreSQL migration rollbacks in separate recovery scripts",
        "Always check CI green status before tagging release candidates",
        "Use UTC timestamps in server telemetry and audit payloads",
        "Archive completed sprint notes into docs folder every Friday",
        "Never store API bearer tokens in repository plaintext fixtures",
        "Review SQLite foreign key pragmas whenever rebuilding tables",
        "Prefer unified diff hunks instead of full file screenshots",
        "Escalate billing quota warnings directly to the platform channel",
        "Keep mobile layouts readable at 390px viewport width",
        "Run deterministic unit checks before launching Playwright suites",
        "Document breaking wire schema changes inside commit trailers",
        "Separate draft proposals from applied disk revisions cleanly",
        "Avoid automatic merges for manually edited contact profiles",
        "Verify OAuth callback domain alignment during installation",
        "Compress diagnostic bundle logs prior to bug report upload",
        "Track token cost estimates separately from exact vendor bills",
        "Cache repeated database lookups within single HTTP handlers",
        "Enforce explicit workspace scoping along every pointer hop",
        "Write neutral imperative English headlines on every commit",
        "Retain owner rejection tombstones across contact identity merges",
        "Isolate untrusted third-party inputs from personal context files",
    ];
    let mut ids = Vec::new();
    for (i, text) in sample_texts.iter().enumerate() {
        ids.push(write_fact(
            &env,
            &kb,
            "party",
            &me_party.id,
            &me_party.name,
            text,
            &format!("ep_prod_22_{i}"),
        ));
    }

    sync::sweep(&env.modules).unwrap();

    for id in &ids {
        let row = env
            .store()
            .read(|r| MemoryEntries(r).get(id))
            .unwrap()
            .unwrap();
        assert_eq!(row.subject_type, "me");
        assert_eq!(row.subject_id, "me");
        assert_eq!(row.rel_path, "me.md");
        assert_eq!(row.source_tier, SourceTrustTier::Tier1Owner);
        assert_eq!(row.origin_class, OriginClass::OwnerReattributed);
        assert_ne!(row.confidence_tier, ConfidenceTier::Verified);
    }

    let me_path = kb.folder_policy().default_context_dir(WS).join("me.md");
    assert!(
        !kb.folder_policy()
            .default_context_dir(WS)
            .join(format!("people/{}.md", me_party.id))
            .exists()
    );
    let me_bytes_1 = std::fs::read(&me_path).unwrap();
    let revs_1 = env
        .store()
        .read(|r| {
            let remaining = MemoryEntries(r).list_by_subject(WS, "party", &me_party.id)?;
            assert!(remaining.is_empty());
            MemoryRevisions(r).list(WS, None, 100)
        })
        .unwrap()
        .len();
    let audits_1 = steve_store::testkit::vault::audit_count(
        env.store(),
        "memory.self_party_reattribute",
        &me_party.id,
    )
    .unwrap();
    assert_eq!(audits_1, 1);
    let raw_detail = steve_store::testkit::vault::audit_detail(
        env.store(),
        "memory.self_party_reattribute",
        Some(&me_party.id),
    )
    .unwrap();
    let detail: serde_json::Value = serde_json::from_str(&raw_detail).unwrap();
    assert_eq!(detail["reason"], "self_party_owner");
    assert_eq!(detail["proof"], "rels_me");
    assert_eq!(detail["entries"].as_array().unwrap().len(), 22);

    // 2nd sweep must perform 0 file writes, 0 new revisions, and 0 new audits.
    let report2 =
        reconcile_workspace_party_memories(&env.modules, WS, env.modules.clock.now() + 100)
            .unwrap();
    assert_eq!(report2.moved_entries, 0);
    assert!(!report2.self_party_swept);
    sync::sweep(&env.modules).unwrap();
    let me_bytes_2 = std::fs::read(&me_path).unwrap();
    assert_eq!(me_bytes_1, me_bytes_2);
    env.store()
        .read(|r| {
            assert_eq!(MemoryRevisions(r).list(WS, None, 100)?.len(), revs_1);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    assert_eq!(
        steve_store::testkit::vault::audit_count(
            env.store(),
            "memory.self_party_reattribute",
            &me_party.id
        )
        .unwrap(),
        audits_1
    );
}

#[test]
fn self_proof_via_party_create_audit_only_moves_to_me_md() {
    let (env, kb) = setup();
    let audit_me = env
        .store()
        .write(|tx| {
            let p = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    user_id: Some(ME.into()),
                    rels: vec![],
                    visibility: Visibility::Workspace,
                    ..NewParty::new("contact", "Audit Proven Me", ME)
                },
            )?;
            tx.audit(
                WS,
                ME,
                "party.create",
                &p.id,
                &json!({ "type": "contact", "me": true }),
            )?;
            Ok::<_, steve_store::StoreError>(p)
        })
        .unwrap();

    let entry_id = write_fact(
        &env,
        &kb,
        "party",
        &audit_me.id,
        &audit_me.name,
        "Prefers strict migration hash verification before commit",
        "ep_audit_proof",
    );

    let report =
        reconcile_workspace_party_memories(&env.modules, WS, env.modules.clock.now()).unwrap();
    assert_eq!(report.moved_entries, 1);
    assert!(report.self_party_swept);
    assert!(report.unverified_me_parties.is_empty());

    let row = env
        .store()
        .read(|r| MemoryEntries(r).get(&entry_id))
        .unwrap()
        .unwrap();
    assert_eq!(row.subject_type, "me");
    assert_eq!(row.subject_id, "me");
    assert_eq!(row.rel_path, "me.md");
    assert_eq!(row.source_tier, SourceTrustTier::Tier1Owner);
    assert_eq!(row.origin_class, OriginClass::OwnerReattributed);
}

#[test]
fn unverified_name_backfill_129_stays_put_and_warns() {
    let (env, kb) = setup();
    let backfill_129 = env
        .store()
        .write(|tx| {
            Contacts::new(tx).insert(
                WS,
                &NewParty {
                    user_id: Some(ME.into()),
                    rels: vec![],
                    visibility: Visibility::Workspace,
                    ..NewParty::new("contact", "Name Backfill 129", "migrate_129")
                },
            )
        })
        .unwrap();
    let own_entry = write_fact(
        &env,
        &kb,
        "party",
        &backfill_129.id,
        &backfill_129.name,
        "Name-matched 129 contact must remain untouched in people dir",
        "ep_129_own",
    );

    let twin = create_contact(env.store(), "Twin Merging Into Unverified");
    let twin_entry = promote_external_two_episodes(
        &env,
        &kb,
        &twin,
        "Twin observed from external chat prefers morning syncs",
        "ep_twin_129",
    );

    let report =
        reconcile_workspace_party_memories(&env.modules, WS, env.modules.clock.now()).unwrap();
    assert_eq!(report.moved_entries, 0);
    assert!(!report.self_party_swept);
    assert_eq!(report.unverified_me_parties, vec![backfill_129.id.clone()]);

    let own_row = env
        .store()
        .read(|r| MemoryEntries(r).get(&own_entry))
        .unwrap()
        .unwrap();
    assert_eq!(own_row.subject_type, "party");
    assert_eq!(own_row.subject_id, backfill_129.id);
    assert_eq!(own_row.rel_path, format!("people/{}.md", backfill_129.id));
    assert_eq!(own_row.origin_class, OriginClass::OwnerExplicit);

    // Even when merging another twin into this unverified user_id party, entries stay in
    // `people/<into>.md` with their original trust tier and origin class (never auto-elevated).
    let hooks = hooks_with_memory();
    env.store()
        .write(|tx| {
            merge_tx_confirmed(
                tx,
                &hooks,
                &Viewer::bare(WS, ME),
                ME,
                &twin.id,
                &backfill_129.id,
            )
        })
        .unwrap();

    let twin_row = env
        .store()
        .read(|r| MemoryEntries(r).get(&twin_entry))
        .unwrap()
        .unwrap();
    assert_eq!(twin_row.subject_type, "party");
    assert_eq!(twin_row.subject_id, backfill_129.id);
    assert_eq!(twin_row.rel_path, format!("people/{}.md", backfill_129.id));
    assert_eq!(twin_row.source_tier, SourceTrustTier::Tier3External);
    assert_eq!(twin_row.origin_class, OriginClass::ExternalEntity);
    assert!(
        !kb.folder_policy()
            .default_context_dir(WS)
            .join("me.md")
            .exists()
    );
}

#[test]
fn multi_member_workspace_only_collapses_primary_owner_me() {
    let (env, kb) = setup();
    let (_viewer, primary_me) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let now = env.modules.clock.now();
    let (member_party, coowner_party) = env
        .store()
        .write(|tx| {
            UserRows(tx).insert(
                "usr_member",
                WS,
                "sub_member",
                "Workspace Member",
                "member",
                now + 5_000,
            )?;
            UserRows(tx).insert(
                "usr_coowner",
                WS,
                "sub_coowner",
                "Secondary CoOwner",
                "owner",
                now + 10_000,
            )?;
            let mp = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    user_id: Some("usr_member".into()),
                    rels: vec!["me".into()],
                    visibility: Visibility::Workspace,
                    ..NewParty::new("contact", "Workspace Member", "usr_member")
                },
            )?;
            let cp = Contacts::new(tx).insert(
                WS,
                &NewParty {
                    user_id: Some("usr_coowner".into()),
                    rels: vec!["me".into()],
                    visibility: Visibility::Workspace,
                    ..NewParty::new("contact", "Secondary CoOwner", "usr_coowner")
                },
            )?;
            Ok::<_, steve_store::StoreError>((mp, cp))
        })
        .unwrap();

    let primary_entry = write_fact(
        &env,
        &kb,
        "party",
        &primary_me.id,
        &primary_me.name,
        "Primary owner reviews pull requests every afternoon",
        "ep_mm_primary",
    );
    let member_entry = write_fact(
        &env,
        &kb,
        "party",
        &member_party.id,
        &member_party.name,
        "Workspace member works in Europe/Berlin timezone",
        "ep_mm_member",
    );
    let coowner_entry = write_fact(
        &env,
        &kb,
        "party",
        &coowner_party.id,
        &coowner_party.name,
        "Secondary co-owner tracks quarterly hardware budgets",
        "ep_mm_coowner",
    );

    let report = reconcile_workspace_party_memories(&env.modules, WS, now + 20_000).unwrap();
    assert_eq!(report.moved_entries, 1);
    assert!(report.self_party_swept);
    let mut non_primary = report.non_primary_member_parties.clone();
    non_primary.sort();
    let mut expected_non_primary = vec![member_party.id.clone(), coowner_party.id.clone()];
    expected_non_primary.sort();
    assert_eq!(non_primary, expected_non_primary);

    env.store()
        .read(|r| {
            let p = MemoryEntries(r).get(&primary_entry)?.unwrap();
            assert_eq!(
                (p.subject_type.as_str(), p.subject_id.as_str()),
                ("me", "me")
            );
            let m = MemoryEntries(r).get(&member_entry)?.unwrap();
            assert_eq!(
                (m.subject_type.as_str(), m.subject_id.as_str()),
                ("party", member_party.id.as_str())
            );
            let c = MemoryEntries(r).get(&coowner_entry)?.unwrap();
            assert_eq!(
                (c.subject_type.as_str(), c.subject_id.as_str()),
                ("party", coowner_party.id.as_str())
            );
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}

#[test]
fn merge_into_ordinary_contact_keeps_original_tier_and_origin() {
    let (env, kb) = setup();
    let (viewer, _me) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let a = create_contact(env.store(), "Contact Alpha");
    let b = create_contact(env.store(), "Contact Beta");
    let e_id = promote_external_two_episodes(
        &env,
        &kb,
        &a,
        "Alpha prefers detailed meeting agendas before syncs",
        "ep_ord",
    );

    let before = env
        .store()
        .read(|r| MemoryEntries(r).get(&e_id))
        .unwrap()
        .unwrap();
    assert_eq!(before.source_tier, SourceTrustTier::Tier3External);
    assert_eq!(before.origin_class, OriginClass::ExternalEntity);
    assert_eq!(before.confidence_tier, ConfidenceTier::Contested);

    let hooks = hooks_with_memory();
    env.store()
        .write(|tx| merge_tx(tx, &hooks, &viewer, ME, &a.id, &b.id))
        .unwrap();

    env.store()
        .read(|r| {
            let after = MemoryEntries(r).get(&e_id)?.unwrap();
            assert_eq!(after.subject_type, "party");
            assert_eq!(after.subject_id, b.id);
            assert_eq!(after.rel_path, format!("people/{}.md", b.id));
            assert_eq!(after.source_tier, SourceTrustTier::Tier3External);
            assert_eq!(after.origin_class, OriginClass::ExternalEntity);
            assert_eq!(after.confidence_tier, ConfidenceTier::Contested);
            let evs = MemoryEvidences(r).list_for_entry(&e_id)?;
            assert!(!evs.iter().any(|e| e.origin_kind == "party_merge"));
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    assert!(!ctx_dir.join(format!("people/{}.md", a.id)).exists());
    assert!(ctx_dir.join(format!("people/{}.md", b.id)).exists());
}

#[test]
fn duplicate_entry_on_merge_merges_evidence_and_restores_on_split() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Dedup Twin");
    let shared_text = "Always write reproducible database migration regression tests";

    let target_id = write_fact(
        &env,
        &kb,
        "me",
        "me",
        "Personal Context",
        shared_text,
        "ep_dedup_target",
    );
    let source_id = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        shared_text,
        "ep_dedup_source",
    );

    let hooks = hooks_with_memory();
    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();

    env.store()
        .read(|r| {
            let tgt = MemoryEntries(r).get(&target_id)?.unwrap();
            assert_eq!(tgt.status, EntryStatus::Active);
            assert_eq!(tgt.episode_count, 2);
            let evs = MemoryEvidences(r).list_for_entry(&target_id)?;
            assert!(evs.iter().any(|e| e.episode_key == "ep_dedup_source"));

            // Must survive `delete_doc_row` of emptied `people/<dup>.md` (`doc_id` detached).
            let src = MemoryEntries(r).get(&source_id)?.unwrap();
            assert_eq!(src.status, EntryStatus::Deleted);
            assert_eq!(src.doc_id, None);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // Split restores source entry & file AND strips copied evidence on target.
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_id))
        .unwrap();

    env.store()
        .read(|r| {
            let tgt = MemoryEntries(r).get(&target_id)?.unwrap();
            assert_eq!(tgt.episode_count, 1);
            let evs = MemoryEvidences(r).list_for_entry(&target_id)?;
            assert!(!evs.iter().any(|e| e.episode_key == "ep_dedup_source"));

            let src = MemoryEntries(r).get(&source_id)?.unwrap();
            assert_eq!(src.status, EntryStatus::Active);
            assert_eq!(src.subject_type, "party");
            assert_eq!(src.subject_id, dup.id);
            assert!(src.doc_id.is_some());
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    assert!(
        kb.folder_policy()
            .default_context_dir(WS)
            .join(format!("people/{}.md", dup.id))
            .exists()
    );
}

#[test]
fn propose_source_stages_idempotent_revision_and_handles_apply_and_dismiss() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup_a = create_contact(env.store(), "Propose Twin A");
    let dup_b = create_contact(env.store(), "Propose Twin B");

    let e_a = write_fact(
        &env,
        &kb,
        "party",
        &dup_a.id,
        &dup_a.name,
        "Propose mode fact A stays staged until owner approval",
        "ep_prop_a",
    );
    let e_b = write_fact(
        &env,
        &kb,
        "party",
        &dup_b.id,
        &dup_b.name,
        "Propose mode fact B remains dismissed after owner rejection",
        "ep_prop_b",
    );
    set_default_source_write_mode(&env, &kb, WriteMode::Propose);

    let hooks = hooks_with_memory();
    let mg_a = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup_a.id, &me_party.id))
        .unwrap();
    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    assert!(
        !ctx_dir.join("me.md").exists(),
        "Propose must not touch me.md"
    );

    let rev_a_id = env
        .store()
        .read(|r| {
            let props = MemoryRevisions(r).list(WS, Some(RevisionStatus::Proposed), 50)?;
            assert_eq!(props.len(), 1);
            assert_eq!(props[0].reason, "party_merge_move");
            let e = MemoryEntries(r).get(&e_a)?.unwrap();
            assert_eq!(e.subject_id, dup_a.id);
            Ok::<_, steve_store::StoreError>(props[0].id.clone())
        })
        .unwrap();

    // 2nd sweep must not duplicate the open proposal.
    reconcile_workspace_party_memories(&env.modules, WS, env.modules.clock.now() + 5).unwrap();
    env.store()
        .read(|r| {
            assert_eq!(
                MemoryRevisions(r)
                    .list(WS, Some(RevisionStatus::Proposed), 50)?
                    .len(),
                1
            );
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // Approve proposal: executes move into me.md without duplicate Applied rows and allows split.
    let now = env.modules.clock.now();
    let applied = env
        .store()
        .write(|tx| memory_file::apply_proposed_revision(tx, WS, &rev_a_id, ME, now + 10))
        .unwrap();
    assert_eq!(applied.status, RevisionStatus::Applied);
    assert!(ctx_dir.join("me.md").exists());
    assert!(!ctx_dir.join(format!("people/{}.md", dup_a.id)).exists());

    env.store()
        .read(|r| {
            let e = MemoryEntries(r).get(&e_a)?.unwrap();
            assert_eq!(
                (e.subject_type.as_str(), e.subject_id.as_str()),
                ("me", "me")
            );
            assert_eq!(e.origin_class, OriginClass::OwnerReattributed);
            assert_eq!(
                MemoryRevisions(r)
                    .list(WS, Some(RevisionStatus::Applied), 50)?
                    .iter()
                    .filter(|rev| rev.reason == "party_merge_move")
                    .count(),
                1
            );
            let mg = ContactMerges(r).get::<Moved>(&mg_a)?.unwrap();
            assert!(mg.moved.hooks.contains_key("memory"));
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // Splitting after approved Propose apply still restores dup_a's file & entry!
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_a))
        .unwrap();
    assert!(ctx_dir.join(format!("people/{}.md", dup_a.id)).exists());
    assert!(!ctx_dir.join("me.md").exists());

    // Dismissing a proposed party merge revision keeps future sweeps from re-opening it.
    env.store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup_b.id, &me_party.id))
        .unwrap();
    let rev_b_id = env
        .store()
        .read(|r| {
            let props = MemoryRevisions(r).list(WS, Some(RevisionStatus::Proposed), 50)?;
            Ok::<_, steve_store::StoreError>(
                props
                    .into_iter()
                    .find(|p| p.after_block.contains(&dup_b.id))
                    .expect("proposal b")
                    .id,
            )
        })
        .unwrap();
    env.store()
        .write(|tx| {
            MemoryRevisions(tx).set_status(
                &rev_b_id,
                RevisionStatus::Dismissed,
                None,
                Some(now + 20),
            )
        })
        .unwrap();
    reconcile_workspace_party_memories(&env.modules, WS, now + 30).unwrap();
    env.store()
        .read(|r| {
            assert!(
                MemoryRevisions(r)
                    .list(WS, Some(RevisionStatus::Proposed), 50)?
                    .iter()
                    .all(|p| !p.after_block.contains(&dup_b.id))
            );
            let e = MemoryEntries(r).get(&e_b)?.unwrap();
            assert_eq!(e.subject_id, dup_b.id);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}

#[test]
fn read_only_source_skips_file_writes_and_reports() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "ReadOnly Twin");
    let e_id = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        "ReadOnly source keeps files untouched across merges",
        "ep_ro",
    );
    set_default_source_write_mode(&env, &kb, WriteMode::ReadOnly);

    let hooks = hooks_with_memory();
    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();

    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    assert!(ctx_dir.join(format!("people/{}.md", dup.id)).exists());
    assert!(!ctx_dir.join("me.md").exists());

    env.store()
        .read(|r| {
            let e = MemoryEntries(r).get(&e_id)?.unwrap();
            assert_eq!(e.subject_id, dup.id);
            let mg = ContactMerges(r).get::<Moved>(&mg_id)?.unwrap();
            let mv: steve_knowledge::party_memory::MovedMemory =
                serde_json::from_value(mg.moved.hooks["memory"].clone()).unwrap();
            assert_eq!(mv.read_only_skipped.len(), 1);
            assert_eq!(mv.read_only_skipped[0].entry_id, e_id);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let report =
        reconcile_workspace_party_memories(&env.modules, WS, env.modules.clock.now()).unwrap();
    assert_eq!(report.moved_entries, 0);
}

#[test]
fn split_restores_byte_exact_and_preserves_post_merge_edits() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let hooks = hooks_with_memory();
    let ctx_dir = kb.folder_policy().default_context_dir(WS);

    // Subcase A: brand-new me.md created by merge is deleted cleanly on split, and source bytes restore exact.
    let dup_a = create_contact(env.store(), "Split Brand New Target");
    let e_a = promote_external_two_episodes(
        &env,
        &kb,
        &dup_a,
        "Observed rule from external IM channel A",
        "ep_sp_a",
    );
    let from_a_path = ctx_dir.join(format!("people/{}.md", dup_a.id));
    let before_from_a = std::fs::read(&from_a_path).unwrap();
    let mg_a = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup_a.id, &me_party.id))
        .unwrap();
    assert!(ctx_dir.join("me.md").exists());
    assert!(!from_a_path.exists());
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_a))
        .unwrap();
    assert!(!ctx_dir.join("me.md").exists());
    assert_eq!(std::fs::read(&from_a_path).unwrap(), before_from_a);
    env.store()
        .read(|r| {
            let row = MemoryEntries(r).get(&e_a)?.unwrap();
            assert_eq!(row.source_tier, SourceTrustTier::Tier3External);
            assert_eq!(row.origin_class, OriginClass::ExternalEntity);
            assert_eq!(row.confidence_tier, ConfidenceTier::Contested);
            let evs = MemoryEvidences(r).list_for_entry(&e_a)?;
            assert!(!evs.iter().any(|e| e.origin_kind == "party_merge"));
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // Subcase B & C: pre-existing me.md restores byte-exact when unmodified, and preserves post-merge edits when modified.
    let existing_me_entry = write_fact(
        &env,
        &kb,
        "me",
        "me",
        "Personal Context",
        "Owner baseline preference written before merge",
        "ep_sp_me_base",
    );
    let me_path = ctx_dir.join("me.md");
    let before_me = std::fs::read(&me_path).unwrap();

    let dup_b = create_contact(env.store(), "Split Existing Target");
    let _e_b = write_fact(
        &env,
        &kb,
        "party",
        &dup_b.id,
        &dup_b.name,
        "Temporary twin preference merged into pre-existing me file",
        "ep_sp_b",
    );
    let mg_b = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup_b.id, &me_party.id))
        .unwrap();
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_b))
        .unwrap();
    assert_eq!(std::fs::read(&me_path).unwrap(), before_me);

    // Re-merge dup_b, add a post-merge rule to me.md, then split -> keeps post-merge edit, removes moved entry.
    let mg_b2 = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup_b.id, &me_party.id))
        .unwrap();
    let post_edit_text = "Owner added rule after merge must survive split";
    let post_id = write_fact(
        &env,
        &kb,
        "me",
        "me",
        "Personal Context",
        post_edit_text,
        "ep_post_merge_edit",
    );
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_b2))
        .unwrap();

    let me_after_edit_split = std::fs::read_to_string(&me_path).unwrap();
    assert!(me_after_edit_split.contains(post_edit_text));
    assert!(me_after_edit_split.contains("Owner baseline preference written before merge"));
    assert!(!me_after_edit_split.contains("Temporary twin preference merged"));
    env.store()
        .read(|r| {
            assert!(MemoryEntries(r).get(&existing_me_entry)?.is_some());
            assert!(MemoryEntries(r).get(&post_id)?.is_some());
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}

#[test]
fn tombstone_follows_merge_to_me_and_blocks_reingest() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Demo Tombstone Twin");
    let rejected_text = "Never auto-approve production releases on Friday evenings please";
    let paraphrased = "Never auto-approve production releases on Friday evenings at all";
    let sha = memory_file::block_sha256(rejected_text);
    let bg = memory_file::bigram_hashes(rejected_text);
    let now = env.modules.clock.now();
    let policy = kb.folder_policy().clone();

    env.store()
        .write(|tx| {
            RejectedPatterns(tx).record(&NewRejectedPattern {
                workspace_id: WS,
                subject_type: "party",
                subject_id: &dup.id,
                content_sha256: &sha,
                simhash: memory_file::compute_simhash(&bg),
                bigram_fingerprint: &memory_file::encode_bigram_fingerprint(&bg),
                reason: RejectionReason::OwnerDeleted,
                entry_id: None,
                created_by: ME,
                now,
            })?;
            // Also seed one pending external observation on `dup`.
            let obs = ingest::ingest_in(
                tx,
                &policy,
                WS,
                &IngestItem {
                    kind: MemoryKind::Fact,
                    subject_type: "party".into(),
                    subject_id: dup.id.clone(),
                    subject_name: dup.name.clone(),
                    scope_hint: "general".into(),
                    text: "Pending external observation waiting for 2nd episode".into(),
                    why: "single episode".into(),
                    changes_future_behavior: true,
                    origin_class: OriginClass::ExternalEntity,
                    source_tier: SourceTrustTier::Tier3External,
                    origin_kind: "channel".into(),
                    origin_id: "ep_obs_1".into(),
                    origin_label: "Chat".into(),
                    episode_key: "ep_obs_1".into(),
                    evidence_quote: "Pending external observation waiting for 2nd episode".into(),
                    requested_level: Level::Public,
                    visibility: Visibility::Private,
                    actor: "steve".into(),
                    created_by: "bot".into(),
                    is_explicit_rule: false,
                    enforce_auto_ceiling: true,
                },
                now,
            )?;
            assert!(matches!(obs, IngestOutcome::Buffered { .. }));
            Ok::<_, steve_modules::ApiError>(())
        })
        .unwrap();

    let hooks = hooks_with_memory();
    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();

    // Tombstone now blocks fuzzy re-ingest against ("me", "me"), and observation moved to ("me", "me").
    env.store()
        .write(|tx| {
            let obs_on_me = Observations(tx).list_pending_for_subject(WS, "me", "me")?;
            assert_eq!(obs_on_me.len(), 1);
            assert_eq!(obs_on_me[0].target_rel_path, "me.md");
            assert_eq!(obs_on_me[0].source_tier, SourceTrustTier::Tier1Owner);
            assert_eq!(obs_on_me[0].origin_class, OriginClass::OwnerReattributed);

            let tomb_outcome = ingest::ingest_in(
                tx,
                &policy,
                WS,
                &IngestItem {
                    kind: MemoryKind::Rule,
                    subject_type: "me".into(),
                    subject_id: "me".into(),
                    subject_name: "Personal Context".into(),
                    scope_hint: "releases".into(),
                    text: paraphrased.into(),
                    why: "re-proposed rule".into(),
                    changes_future_behavior: true,
                    origin_class: OriginClass::OwnerExplicit,
                    source_tier: SourceTrustTier::Tier1Owner,
                    origin_kind: "session".into(),
                    origin_id: "ep_reingest_tomb".into(),
                    origin_label: "Session".into(),
                    episode_key: "ep_reingest_tomb".into(),
                    evidence_quote: paraphrased.into(),
                    requested_level: Level::Public,
                    visibility: Visibility::Private,
                    actor: "steve".into(),
                    created_by: ME.into(),
                    is_explicit_rule: true,
                    enforce_auto_ceiling: true,
                },
                now + 10,
            )?;
            assert!(matches!(
                tomb_outcome,
                IngestOutcome::Dropped(IngestDropReason::BlockedTombstone)
            ));

            // Gate 2 remains strictly intact: Tier 3 direct writes into "me" are still hard-blocked.
            let gate2 = ingest::ingest_in(
                tx,
                &policy,
                WS,
                &IngestItem {
                    kind: MemoryKind::Fact,
                    subject_type: "me".into(),
                    subject_id: "me".into(),
                    subject_name: "Personal Context".into(),
                    scope_hint: "general".into(),
                    text: "Untrusted external claim trying to enter me directly".into(),
                    why: "external".into(),
                    changes_future_behavior: true,
                    origin_class: OriginClass::ExternalEntity,
                    source_tier: SourceTrustTier::Tier3External,
                    origin_kind: "channel".into(),
                    origin_id: "ep_gate2".into(),
                    origin_label: "External".into(),
                    episode_key: "ep_gate2".into(),
                    evidence_quote: "Untrusted external claim trying to enter me directly".into(),
                    requested_level: Level::Public,
                    visibility: Visibility::Private,
                    actor: "steve".into(),
                    created_by: "bot".into(),
                    is_explicit_rule: false,
                    enforce_auto_ceiling: true,
                },
                now + 12,
            )?;
            assert!(matches!(
                gate2,
                IngestOutcome::Dropped(IngestDropReason::BlockedExternal)
            ));
            Ok::<_, steve_modules::ApiError>(())
        })
        .unwrap();

    // Split restores both the pending observation (including Tier3/ExternalEntity) and tombstone.
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_id))
        .unwrap();
    env.store()
        .read(|r| {
            let obs_back = Observations(r).list_pending_for_subject(WS, "party", &dup.id)?;
            assert_eq!(obs_back.len(), 1);
            assert_eq!(obs_back[0].source_tier, SourceTrustTier::Tier3External);
            assert_eq!(obs_back[0].origin_class, OriginClass::ExternalEntity);
            let rej_back = RejectedPatterns(r).list_for_subject(WS, "party", &dup.id)?;
            assert_eq!(rej_back.len(), 1);
            assert!(
                RejectedPatterns(r)
                    .list_for_subject(WS, "me", "me")?
                    .is_empty()
            );
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}

#[test]
fn multi_hop_legacy_merge_and_missing_merge_row() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let a = create_contact(env.store(), "Hop A");
    let b = create_contact(env.store(), "Hop B");
    let orphan = create_contact(env.store(), "Orphan Unconfirmed Merge");

    let e_a = promote_external_two_episodes(
        &env,
        &kb,
        &a,
        "Legacy hop A external observation before hook existed",
        "ep_hop_a",
    );
    let e_orphan = write_fact(
        &env,
        &kb,
        "party",
        &orphan.id,
        &orphan.name,
        "Merged without any unsplit merges proof row must warn and stay un-elevated",
        "ep_orphan",
    );

    let now = env.modules.clock.now();
    // Simulate unmoved chain A -> B -> me (B -> me marked confirmed as written by
    // merge_tx_confirmed or backfilled on upgrade) and orphan -> me (without any `merges` row).
    env.store()
        .write(|tx| {
            let mut cs = Contacts::new(tx);
            for (from, into) in [
                (&a.id, &b.id),
                (&b.id, &me_party.id),
                (&orphan.id, &me_party.id),
            ] {
                cs.update(
                    from,
                    &PartyPatch {
                        status: Some("merged".into()),
                        ..Default::default()
                    },
                    None,
                )?;
                cs.set_merged_into(from, Some(into))?;
            }
            ContactMerges(tx).insert(&ContactMerge {
                id: "mg_ab".into(),
                workspace_id: WS.into(),
                from_id: a.id.clone(),
                into_id: b.id.clone(),
                moved: Moved::default(),
                actor: ME.into(),
                created: now,
                split: None,
            })?;
            ContactMerges(tx).insert(&ContactMerge {
                id: "mg_bme".into(),
                workspace_id: WS.into(),
                from_id: b.id.clone(),
                into_id: me_party.id.clone(),
                moved: Moved {
                    confirmed: true,
                    ..Default::default()
                },
                actor: ME.into(),
                created: now + 1,
                split: None,
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let report = env
        .store()
        .write(|tx| reconcile_workspace_party_memories_tx(tx, WS, ME, now + 10))
        .unwrap();
    assert_eq!(report.unconfirmed_me_merges, vec![orphan.id.clone()]);

    // After single sweep: A's entry reached me.md, orphan's stayed in people/<orphan>.md!
    env.store()
        .read(|r| {
            let ea = MemoryEntries(r).get(&e_a)?.unwrap();
            assert_eq!(
                (ea.subject_type.as_str(), ea.subject_id.as_str()),
                ("me", "me")
            );
            assert_eq!(ea.origin_class, OriginClass::OwnerReattributed);
            assert_eq!(ea.source_tier, SourceTrustTier::Tier1Owner);

            let eo = MemoryEntries(r).get(&e_orphan)?.unwrap();
            assert_eq!(eo.subject_type, "party");
            assert_eq!(eo.subject_id, orphan.id);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // Split B <- me, then A <- B: each step restores exact intermediate and original files/tiers.
    let hooks = hooks_with_memory();
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, "mg_bme"))
        .unwrap();
    env.store()
        .read(|r| {
            let ea = MemoryEntries(r).get(&e_a)?.unwrap();
            assert_eq!(
                (ea.subject_type.as_str(), ea.subject_id.as_str()),
                ("party", b.id.as_str())
            );
            assert_eq!(ea.source_tier, SourceTrustTier::Tier3External);
            assert_eq!(ea.origin_class, OriginClass::ExternalEntity);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, "mg_ab"))
        .unwrap();
    env.store()
        .read(|r| {
            let ea = MemoryEntries(r).get(&e_a)?.unwrap();
            assert_eq!(
                (ea.subject_type.as_str(), ea.subject_id.as_str()),
                ("party", a.id.as_str())
            );
            assert_eq!(ea.source_tier, SourceTrustTier::Tier3External);
            assert_eq!(ea.origin_class, OriginClass::ExternalEntity);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
}
