//! Contracts for PR 2: memories, observations, and tombstones follow party merges and splits,
//! and verified owner `me_party` memories reconcile into `me.md`.

use std::sync::Arc;

use serde_json::json;
use steve_knowledge::ingest::{self, IngestDropReason, IngestItem, IngestOutcome};
use steve_knowledge::memory_file;
use steve_knowledge::party_memory::{
    MemoryFileHooks, apply_proposed_party_move, has_structural_self_proof,
    reconcile_workspace_party_memories, reconcile_workspace_party_memories_tx,
};
use steve_knowledge::{FolderPolicy, Knowledge, sync};
use steve_modules::ApiError;
use steve_modules::contacts::PartyHooks;
use steve_modules::contacts::merge::{Moved, merge_tx, merge_tx_confirmed, split_tx};
use steve_modules::contacts::service as contacts;
use steve_modules::testkit::{ME, TestEnv, WS, caller};
use steve_store::base::{Level, Viewer, Visibility};
use steve_store::knowledge::{
    ConfidenceTier, Documents, EntryStatus, MemoryEntries, MemoryEvidences, MemoryKind,
    MemoryRevisions, NewDoc, NewMemoryEvidence, NewMemoryRevision, NewRejectedPattern,
    Observations, OriginClass, RejectedPatterns, RejectionReason, RelocateEntry, RevisionOp,
    RevisionStatus, SourceRow, SourceTrustTier, WriteMode,
};
use steve_store::{
    ContactMerge, ContactMerges, Contacts, NewParty, Party, PartyPatch, Store, StoreError, UserRows,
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

fn seed_unconfirmed_merge(store: &Store, mg_id: &str, from_id: &str, into_id: &str, now: i64) {
    store
        .write(|tx| {
            let mut cs = Contacts::new(tx);
            cs.update(
                from_id,
                &PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            cs.set_merged_into(from_id, Some(into_id))?;
            ContactMerges(tx).insert(&ContactMerge {
                id: mg_id.into(),
                workspace_id: WS.into(),
                from_id: from_id.into(),
                into_id: into_id.into(),
                moved: Moved {
                    confirmed: false,
                    ..Default::default()
                },
                actor: ME.into(),
                created: now,
                split: None,
            })?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

fn seed_pending_obs_and_tombstone(
    env: &TestEnv,
    kb: &Knowledge,
    party: &Party,
    obs_text: &str,
    rej_text: &str,
    ep_key: &str,
    now: i64,
) {
    let policy = kb.folder_policy().clone();
    let bg = memory_file::bigram_hashes(rej_text);
    let sh = memory_file::compute_simhash(&bg);
    let sha = format!("sha_{ep_key}");
    env.store()
        .write(|tx| {
            RejectedPatterns(tx).record(&NewRejectedPattern {
                workspace_id: WS,
                subject_type: "party",
                subject_id: &party.id,
                content_sha256: &sha,
                simhash: sh,
                bigram_fingerprint: &memory_file::encode_bigram_fingerprint(&bg),
                reason: RejectionReason::OwnerDeleted,
                entry_id: None,
                created_by: ME,
                now,
            })?;
            let obs = ingest::ingest_in(
                tx,
                &policy,
                WS,
                &IngestItem {
                    kind: MemoryKind::Fact,
                    subject_type: "party".into(),
                    subject_id: party.id.clone(),
                    subject_name: party.name.clone(),
                    scope_hint: "general".into(),
                    text: obs_text.into(),
                    why: "single episode".into(),
                    changes_future_behavior: true,
                    origin_class: OriginClass::ExternalEntity,
                    source_tier: SourceTrustTier::Tier3External,
                    origin_kind: "channel".into(),
                    origin_id: ep_key.into(),
                    origin_label: "Chat".into(),
                    episode_key: ep_key.into(),
                    evidence_quote: obs_text.into(),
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
            Ok::<_, ApiError>(())
        })
        .unwrap();
}

#[test]
fn unconfirmed_merge_into_primary_me_is_never_laundered_by_pass_b_or_split() {
    for me_initially_populated in [false, true] {
        let (env, kb) = setup();
        let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
        let dup = create_contact(env.store(), "Unconfirmed Twin");
        let now = env.modules.clock.now();
        let dup_text = "Unconfirmed external claim must never reach me.md";
        let dup_entry = promote_external_two_episodes(&env, &kb, &dup, dup_text, "ep_unconf");
        if me_initially_populated {
            let _ = write_fact(
                &env,
                &kb,
                "party",
                &me_party.id,
                &me_party.name,
                "Legitimate pre-existing me_party note",
                "ep_me_seed",
            );
        }
        seed_unconfirmed_merge(env.store(), "mg_unconf", &dup.id, &me_party.id, now);

        for round in 1..=2 {
            let report =
                reconcile_workspace_party_memories(&env.modules, WS, now + round * 10).unwrap();
            assert!(
                report.unconfirmed_me_merges.contains(&dup.id),
                "round {round} (me_seeded={me_initially_populated}) must report unconfirmed merge"
            );
            let ctx_dir = kb.folder_policy().default_context_dir(WS);
            assert!(ctx_dir.join(format!("people/{}.md", dup.id)).exists());
            assert!(!ctx_dir.join(format!("people/{}.md", me_party.id)).exists());
            if let Ok(me_raw) = std::fs::read_to_string(ctx_dir.join("me.md")) {
                assert!(
                    !me_raw.contains(dup_text),
                    "me.md must never contain unconfirmed entry"
                );
            }
            env.store()
                .read(|r| {
                    let row = MemoryEntries(r).get(&dup_entry)?.unwrap();
                    assert_eq!(row.subject_type, "party");
                    assert_eq!(row.subject_id, dup.id);
                    assert_eq!(row.origin_class, OriginClass::ExternalEntity);
                    Ok::<_, StoreError>(())
                })
                .unwrap();
        }

        let hooks = hooks_with_memory();
        env.store()
            .write(|tx| split_tx(tx, &hooks, &viewer, ME, "mg_unconf"))
            .unwrap();
        let ctx_dir = kb.folder_policy().default_context_dir(WS);
        if let Ok(me_raw) = std::fs::read_to_string(ctx_dir.join("me.md")) {
            assert!(!me_raw.contains(dup_text));
        }
        env.store()
            .read(|r| {
                let me_rows = MemoryEntries(r).list_non_deleted_by_subject(WS, "me", "me")?;
                assert!(me_rows.iter().all(|row| row.id != dup_entry));
                assert!(me_rows.iter().all(|row| {
                    !matches!(
                        (row.origin_class, row.confidence_tier),
                        (OriginClass::OwnerFile, ConfidenceTier::Verified)
                    )
                }));
                Ok::<_, StoreError>(())
            })
            .unwrap();
    }
}

#[test]
fn file_rollback_guard_stays_armed_until_savepoint_and_root_commit() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Rollback Twin");
    let e_id = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        "Must roll back on savepoint and outer tx abort",
        "ep_rb_1",
    );
    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    let dup_path = ctx_dir.join(format!("people/{}.md", dup.id));
    let me_path = ctx_dir.join("me.md");
    let orig_dup = std::fs::read_to_string(&dup_path).unwrap();
    let hooks = hooks_with_memory();

    // (a) Inner savepoint rollback restores disk after `merge_tx_confirmed` returned `Ok`.
    env.store()
        .write(|tx| {
            let inner = tx.scope(|sp| {
                let _ = merge_tx_confirmed(sp, &hooks, &viewer, ME, &dup.id, &me_party.id)?;
                assert!(me_path.exists());
                assert!(!dup_path.exists());
                Err::<(), ApiError>(ApiError::conflict("abort savepoint"))
            });
            assert!(inner.is_err());
            Ok::<_, ApiError>(())
        })
        .unwrap();
    assert_eq!(std::fs::read_to_string(&dup_path).unwrap(), orig_dup);
    assert!(!me_path.exists());

    // (b) Outer root tx rollback restores disk after `merge_tx_confirmed` returned `Ok`.
    let outer_err = env.store().write(|tx| {
        let _ = merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id)?;
        assert!(me_path.exists());
        assert!(!dup_path.exists());
        Err::<(), ApiError>(ApiError::conflict("abort outer merge"))
    });
    assert!(outer_err.is_err());
    assert_eq!(std::fs::read_to_string(&dup_path).unwrap(), orig_dup);
    assert!(!me_path.exists());

    // (c) Committed merge keeps disk changes; aborted split (savepoint and outer) restores merged state.
    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();
    assert!(!dup_path.exists());
    let merged_me = std::fs::read_to_string(&me_path).unwrap();

    env.store()
        .write(|tx| {
            let inner = tx.scope(|sp| {
                split_tx(sp, &hooks, &viewer, ME, &mg_id)?;
                assert!(dup_path.exists());
                Err::<(), ApiError>(ApiError::conflict("abort split savepoint"))
            });
            assert!(inner.is_err());
            Ok::<_, ApiError>(())
        })
        .unwrap();
    assert!(!dup_path.exists());
    assert_eq!(std::fs::read_to_string(&me_path).unwrap(), merged_me);

    let split_outer_err = env.store().write(|tx| {
        split_tx(tx, &hooks, &viewer, ME, &mg_id)?;
        Err::<(), ApiError>(ApiError::conflict("abort outer split"))
    });
    assert!(split_outer_err.is_err());
    assert!(!dup_path.exists());
    assert_eq!(std::fs::read_to_string(&me_path).unwrap(), merged_me);
    env.store()
        .read(|r| {
            let row = MemoryEntries(r).get(&e_id)?.unwrap();
            assert_eq!(
                (row.subject_type.as_str(), row.subject_id.as_str()),
                ("me", "me")
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn propose_split_dismisses_pending_and_apply_revalidates_before_writing() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Propose Split Twin");
    let now = env.modules.clock.now();
    let e_id = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        "Staged fact that must be dismissed when merge splits",
        "ep_prop_split",
    );
    let src = set_default_source_write_mode(&env, &kb, WriteMode::Propose);
    let hooks = hooks_with_memory();
    let ctx_dir = kb.folder_policy().default_context_dir(WS);

    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();
    let stale_rev = env
        .store()
        .read(|r| {
            let props = MemoryRevisions(r).list(WS, Some(RevisionStatus::Proposed), 20)?;
            assert_eq!(props.len(), 1);
            Ok::<_, StoreError>(props[0].clone())
        })
        .unwrap();

    // Mismatched `proposal.source_id != rev.source_id` -> Conflict, zero writes.
    let mut bad_src_rev = stale_rev.clone();
    bad_src_rev.after_block = stale_rev.after_block.replace(&src.id, "ks_other_mismatch");
    let res = env
        .store()
        .write(|tx| apply_proposed_party_move(tx, WS, &bad_src_rev, ME, now + 1));
    assert!(matches!(res, Err(ApiError::Conflict(_))));
    assert!(!ctx_dir.join("me.md").exists());

    // Source switched to ReadOnly -> Conflict, zero writes (`force_direct` cannot bypass ReadOnly).
    let _ = set_default_source_write_mode(&env, &kb, WriteMode::ReadOnly);
    let res = env
        .store()
        .write(|tx| apply_proposed_party_move(tx, WS, &stale_rev, ME, now + 2));
    assert!(matches!(res, Err(ApiError::Conflict(_))));
    assert!(!ctx_dir.join("me.md").exists());
    let _ = set_default_source_write_mode(&env, &kb, WriteMode::Propose);

    // Splitting the unapproved merge marks the pending proposal Dismissed.
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_id))
        .unwrap();
    let after_split = env
        .store()
        .read(|r| MemoryRevisions(r).get(&stale_rev.id))
        .unwrap()
        .unwrap();
    assert_eq!(after_split.status, RevisionStatus::Dismissed);

    // Direct call with a crafted `Proposed` snapshot pointing at the split merge -> Conflict.
    let crafted_split_rev = env
        .store()
        .write(|tx| {
            MemoryRevisions(tx).insert(&NewMemoryRevision {
                workspace_id: WS,
                source_id: &src.id,
                rel_path: "me.md",
                entry_id: Some(&e_id),
                op: RevisionOp::Update,
                write_mode: WriteMode::Propose,
                status: RevisionStatus::Proposed,
                heading_path: "Facts",
                before_block: "",
                after_block: &stale_rev.after_block,
                diff_preview: "",
                reason: "party_merge_move",
                origin_class: OriginClass::OwnerReattributed.code(),
                actor: ME,
                now: now + 3,
                applied_at: None,
            })
        })
        .unwrap();
    let res = env
        .store()
        .write(|tx| apply_proposed_party_move(tx, WS, &crafted_split_rev, ME, now + 4));
    assert!(matches!(res, Err(ApiError::Conflict(_))));
    assert!(!ctx_dir.join("me.md").exists());

    // SelfPartySweep with `proof: None` and with non-primary owner party -> Conflict.
    let no_proof_payload = json!({
        "version": 1,
        "kind": "self_party_sweep",
        "workspace_id": WS,
        "source_id": src.id,
        "from_party_id": me_party.id,
        "into_party_id": me_party.id,
        "target_subject_type": "me",
        "target_subject_id": "me",
        "target_rel_path": "me.md",
        "merge_id": null,
        "reattribute": true,
        "proof": null,
        "entry_ids": [e_id],
    })
    .to_string();
    let stale_owner_payload = json!({
        "version": 1,
        "kind": "self_party_sweep",
        "workspace_id": WS,
        "source_id": src.id,
        "from_party_id": dup.id,
        "into_party_id": dup.id,
        "target_subject_type": "me",
        "target_subject_id": "me",
        "target_rel_path": "me.md",
        "merge_id": null,
        "reattribute": true,
        "proof": "rels_me",
        "entry_ids": [e_id],
    })
    .to_string();
    for payload in [no_proof_payload, stale_owner_payload] {
        let rev = env
            .store()
            .write(|tx| {
                MemoryRevisions(tx).insert(&NewMemoryRevision {
                    workspace_id: WS,
                    source_id: &src.id,
                    rel_path: "me.md",
                    entry_id: Some(&e_id),
                    op: RevisionOp::Update,
                    write_mode: WriteMode::Propose,
                    status: RevisionStatus::Proposed,
                    heading_path: "Facts",
                    before_block: "",
                    after_block: &payload,
                    diff_preview: "",
                    reason: "self_party_move",
                    origin_class: OriginClass::OwnerReattributed.code(),
                    actor: ME,
                    now: now + 5,
                    applied_at: None,
                })
            })
            .unwrap();
        let res = env
            .store()
            .write(|tx| apply_proposed_party_move(tx, WS, &rev, ME, now + 6));
        assert!(matches!(res, Err(ApiError::Conflict(_))));
    }
    assert!(!ctx_dir.join("me.md").exists());
    env.store()
        .read(|r| {
            let row = MemoryEntries(r).get(&e_id)?.unwrap();
            assert_eq!(row.subject_type, "party");
            assert_eq!(row.subject_id, dup.id);
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn corrupt_merges_moved_aborts_sweep_and_split_without_overwriting() {
    assert!(
        serde_json::from_str::<Moved>(r#"{"attrs":[]}"#).is_err(),
        "Moved.confirmed must be required during deserialization"
    );
    let (env, kb) = setup();
    let (viewer, target) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Corrupt Merge Row");
    let now = env.modules.clock.now();
    let _ = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        "Entry behind merge row missing confirmed",
        "ep_corrupt",
    );
    let raw_payload = json!({ "attrs": ["at_keep"], "custom": "preserve" });
    env.store()
        .write(|tx| {
            let mut cs = Contacts::new(tx);
            cs.update(
                &dup.id,
                &PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            cs.set_merged_into(&dup.id, Some(&target.id))?;
            ContactMerges(tx).insert(&ContactMerge {
                id: "mg_missing_confirmed".into(),
                workspace_id: WS.into(),
                from_id: dup.id.clone(),
                into_id: target.id.clone(),
                moved: raw_payload.clone(),
                actor: ME.into(),
                created: now,
                split: None,
            })?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    assert!(
        env.store()
            .write(|tx| reconcile_workspace_party_memories_tx(tx, WS, ME, now + 1))
            .is_err()
    );
    let hooks = hooks_with_memory();
    assert!(
        env.store()
            .write(|tx| split_tx(tx, &hooks, &viewer, ME, "mg_missing_confirmed"))
            .is_err()
    );
    let stored = env
        .store()
        .read(|r| ContactMerges(r).get_strict::<serde_json::Value>("mg_missing_confirmed"))
        .unwrap()
        .unwrap();
    assert_eq!(stored.moved, raw_payload);
}

#[test]
fn custom_non_canonical_path_and_same_file_merge_and_split() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let alice = create_contact(env.store(), "Custom Path Alice");
    let same = create_contact(env.store(), "Same File Twin");
    let policy = kb.folder_policy().clone();
    let now = env.modules.clock.now();
    let ctx_dir = policy.default_context_dir(WS);

    // 1. Custom path `notes/alice.md` sharing file with an unrelated line.
    let e_alice = write_fact(
        &env,
        &kb,
        "party",
        &alice.id,
        &alice.name,
        "Alice prefers morning standups",
        "ep_custom_alice",
    );
    let custom_rel = "notes/alice.md";
    let custom_md = "# Alice Notes\n\n## Facts\n\n- Alice prefers morning standups\n- Unrelated project checklist item\n";
    std::fs::create_dir_all(ctx_dir.join("notes")).unwrap();
    std::fs::write(ctx_dir.join(custom_rel), custom_md).unwrap();
    let _ = std::fs::remove_file(ctx_dir.join(format!("people/{}.md", alice.id)));
    env.store()
        .write(|tx| {
            let src = memory_file::ensure_default_memory_source(tx, &policy, WS, ME, now)?;
            let doc_id = "kd_custom_alice".to_string();
            Documents(tx).insert_doc(
                WS,
                &NewDoc {
                    id: doc_id.clone(),
                    source_id: src.id.clone(),
                    r#ref: custom_rel.into(),
                    title: "Alice Notes".into(),
                    mime: "text/markdown".into(),
                    size: custom_md.len() as i64,
                    mtime: Some(now),
                    created_by: ME.into(),
                    ..Default::default()
                },
                now,
            )?;
            let row = MemoryEntries(tx).get(&e_alice)?.unwrap();
            MemoryEntries(tx).relocate_entry(
                &e_alice,
                &RelocateEntry {
                    rel_path: custom_rel,
                    doc_id: Some(&doc_id),
                    block_anchor: "custom_a1",
                    obsidian_id: None,
                    heading_path: "Facts",
                    line_start: 5,
                    line_end: 5,
                    subject_type: "party",
                    subject_id: &alice.id,
                    source_tier: row.source_tier,
                    origin_class: row.origin_class,
                    confidence_tier: row.confidence_tier,
                    episode_count: row.episode_count,
                    correction_count: row.correction_count,
                    has_conflict: row.has_conflict,
                    level: row.level,
                    visibility: &row.visibility,
                    status: row.status,
                    verified_at: row.verified_at,
                    now,
                },
            )?;
            let doc = Documents(tx).doc(&doc_id)?.unwrap();
            memory_file::reconcile_memory_file(tx, &doc, &src, custom_md, now)?;
            // Restore only `e_alice`'s subject ownership to `party:<alice.id>` while keeping the
            // sibling bullet scoped to `topic:alice` in the shared non-canonical file.
            let row = MemoryEntries(tx).get(&e_alice)?.unwrap();
            MemoryEntries(tx).relocate_entry(
                &e_alice,
                &RelocateEntry {
                    rel_path: &row.rel_path,
                    doc_id: row.doc_id.as_deref(),
                    block_anchor: &row.block_anchor,
                    obsidian_id: row.obsidian_id.as_deref(),
                    heading_path: &row.heading_path,
                    line_start: row.line_start,
                    line_end: row.line_end,
                    subject_type: "party",
                    subject_id: &alice.id,
                    source_tier: row.source_tier,
                    origin_class: row.origin_class,
                    confidence_tier: row.confidence_tier,
                    episode_count: row.episode_count,
                    correction_count: row.correction_count,
                    has_conflict: row.has_conflict,
                    level: row.level,
                    visibility: &row.visibility,
                    status: row.status,
                    verified_at: row.verified_at,
                    now,
                },
            )?;
            Ok::<_, ApiError>(())
        })
        .unwrap();

    // 1b. Second custom non-canonical file scoped to `alice` via YAML front matter.
    let custom_fm_rel = "notes/alice-fm.md";
    let custom_fm_md = format!(
        "---\nsubject_type: party\nsubject_id: {}\n---\n\n# Alice Releases\n\n## Facts\n\n- Alice tracks releases on Thursdays\n",
        alice.id
    );
    std::fs::write(ctx_dir.join(custom_fm_rel), &custom_fm_md).unwrap();
    let e_alice_fm = env
        .store()
        .write(|tx| {
            let src = memory_file::ensure_default_memory_source(tx, &policy, WS, ME, now)?;
            let doc_id = "kd_custom_alice_fm".to_string();
            Documents(tx).insert_doc(
                WS,
                &NewDoc {
                    id: doc_id.clone(),
                    source_id: src.id.clone(),
                    r#ref: custom_fm_rel.into(),
                    title: "Alice Releases".into(),
                    mime: "text/markdown".into(),
                    size: custom_fm_md.len() as i64,
                    mtime: Some(now),
                    created_by: ME.into(),
                    ..Default::default()
                },
                now,
            )?;
            let doc = Documents(tx).doc(&doc_id)?.unwrap();
            memory_file::reconcile_memory_file(tx, &doc, &src, &custom_fm_md, now)?;
            let rows = MemoryEntries(tx).by_source_path(&src.id, custom_fm_rel)?;
            assert_eq!(rows.len(), 1);
            Ok::<_, ApiError>(rows[0].id.clone())
        })
        .unwrap();

    let hooks = hooks_with_memory();
    let mg_alice = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &alice.id, &me_party.id))
        .unwrap();
    let remaining_custom = std::fs::read_to_string(ctx_dir.join(custom_rel)).unwrap();
    assert!(!remaining_custom.contains("Alice prefers morning standups"));
    assert!(remaining_custom.contains("Unrelated project checklist item"));
    assert!(!ctx_dir.join(custom_fm_rel).exists());
    let me_after_alice = std::fs::read_to_string(ctx_dir.join("me.md")).unwrap();
    assert!(me_after_alice.contains("Alice prefers morning standups"));
    assert!(me_after_alice.contains("Alice tracks releases on Thursdays"));

    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_alice))
        .unwrap();
    let restored_custom = std::fs::read_to_string(ctx_dir.join(custom_rel)).unwrap();
    assert_eq!(
        restored_custom
            .matches("Alice prefers morning standups")
            .count(),
        1
    );
    assert_eq!(
        restored_custom
            .matches("Unrelated project checklist item")
            .count(),
        1
    );
    assert_eq!(
        std::fs::read_to_string(ctx_dir.join(custom_fm_rel)).unwrap(),
        custom_fm_md
    );
    env.store()
        .read(|r| {
            let row = MemoryEntries(r).get(&e_alice)?.unwrap();
            assert_eq!(row.rel_path, custom_rel);
            let doc = Documents(r).doc(row.doc_id.as_deref().unwrap())?.unwrap();
            assert_eq!(doc.r#ref, custom_rel);
            let fm_row = MemoryEntries(r).get(&e_alice_fm)?.unwrap();
            assert_eq!(fm_row.rel_path, custom_fm_rel);
            assert_eq!(fm_row.subject_type, "party");
            assert_eq!(fm_row.subject_id, alice.id);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // 2. Same-file relocation (`entry.rel_path == "me.md"` and `target.rel_path == "me.md"`),
    //    with YAML front matter declaring `party:<same.id>` so Markdown-as-truth holds across reconcile.
    let same_line = "Already living inside me.md before merge";
    let same_md = format!(
        "---\nsubject_type: party\nsubject_id: {}\n---\n\n# Same Twin\n\n## Facts\n\n- {same_line}\n",
        same.id
    );
    std::fs::write(ctx_dir.join("me.md"), &same_md).unwrap();
    let e_same = env
        .store()
        .write(|tx| {
            let src = memory_file::ensure_default_memory_source(tx, &policy, WS, ME, now)?;
            let doc_id = "kd_same_me".to_string();
            Documents(tx).insert_doc(
                WS,
                &NewDoc {
                    id: doc_id.clone(),
                    source_id: src.id.clone(),
                    r#ref: "me.md".into(),
                    title: "Same Twin".into(),
                    mime: "text/markdown".into(),
                    size: same_md.len() as i64,
                    mtime: Some(now),
                    created_by: ME.into(),
                    ..Default::default()
                },
                now,
            )?;
            let doc = Documents(tx).doc(&doc_id)?.unwrap();
            memory_file::reconcile_memory_file(tx, &doc, &src, &same_md, now)?;
            let rows = MemoryEntries(tx).by_source_path(&src.id, "me.md")?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].subject_type, "party");
            assert_eq!(rows[0].subject_id, same.id);
            Ok::<_, ApiError>(rows[0].id.clone())
        })
        .unwrap();
    let mg_same = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &same.id, &me_party.id))
        .unwrap();
    let me_after_same = std::fs::read_to_string(ctx_dir.join("me.md")).unwrap();
    assert_eq!(
        me_after_same.matches(same_line).count(),
        1,
        "same-file merge must not duplicate the bullet block"
    );
    assert!(me_after_same.contains("subject_type: me"));
    assert!(me_after_same.contains("subject_id: me"));
    env.store()
        .read(|r| {
            let row = MemoryEntries(r).get(&e_same)?.unwrap();
            assert_eq!(row.subject_type, "me");
            assert_eq!(row.subject_id, "me");
            assert_eq!(row.rel_path, "me.md");
            Ok::<_, StoreError>(())
        })
        .unwrap();
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_same))
        .unwrap();
    let me_after_split = std::fs::read_to_string(ctx_dir.join("me.md")).unwrap();
    assert_eq!(me_after_split, same_md);
    assert_eq!(me_after_split.matches(same_line).count(), 1);
    env.store()
        .read(|r| {
            let row = MemoryEntries(r).get(&e_same)?.unwrap();
            assert_eq!(row.subject_type, "party");
            assert_eq!(row.subject_id, same.id);
            assert_eq!(row.rel_path, "me.md");
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn non_actionable_source_skips_and_read_only_or_paused_split_conflicts() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup_paused = create_contact(env.store(), "Paused Twin");
    let dup_ro = create_contact(env.store(), "Split Guard Twin");
    let policy = kb.folder_policy().clone();
    let now = env.modules.clock.now();
    let _ = write_fact(
        &env,
        &kb,
        "party",
        &dup_paused.id,
        &dup_paused.name,
        "Paused source entry must not fail merge with 500",
        "ep_paused",
    );
    let _ = write_fact(
        &env,
        &kb,
        "party",
        &dup_ro.id,
        &dup_ro.name,
        "Moved entry protected from split while read-only or paused",
        "ep_split_guard",
    );

    // Pause source: merge still succeeds without touching files.
    let src_id = env
        .store()
        .write(|tx| {
            let mut src = memory_file::ensure_default_memory_source(tx, &policy, WS, ME, now)?;
            src.paused = true;
            Documents(tx).update_source(&src, now)?;
            Ok::<_, ApiError>(src.id)
        })
        .unwrap();
    let hooks = hooks_with_memory();
    env.store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup_paused.id, &me_party.id))
        .unwrap();
    let ctx_dir = policy.default_context_dir(WS);
    assert!(!ctx_dir.join("me.md").exists());

    // Unpause the original source (do not call `ensure_default_memory_source`, which creates a new
    // source while the existing one is paused), merge `dup_ro`, then verify both `ReadOnly` and
    // `paused` reject `split_tx` with Conflict.
    env.store()
        .write(|tx| {
            let mut src = Documents(tx).source(&src_id)?.unwrap();
            src.paused = false;
            Documents(tx).update_source(&src, now)?;
            Ok::<_, ApiError>(())
        })
        .unwrap();
    let mg_ro = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup_ro.id, &me_party.id))
        .unwrap();
    let me_before = std::fs::read_to_string(ctx_dir.join("me.md")).unwrap();

    env.store()
        .write(|tx| {
            let mut src = Documents(tx).source(&src_id)?.unwrap();
            src.write_mode = WriteMode::ReadOnly;
            Documents(tx).update_source(&src, now)?;
            Ok::<_, ApiError>(())
        })
        .unwrap();
    assert!(matches!(
        env.store()
            .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_ro)),
        Err(ApiError::Conflict(_))
    ));
    env.store()
        .write(|tx| {
            let mut src = Documents(tx).source(&src_id)?.unwrap();
            src.write_mode = WriteMode::DirectWrite;
            src.paused = true;
            Documents(tx).update_source(&src, now)?;
            Ok::<_, ApiError>(())
        })
        .unwrap();
    assert!(matches!(
        env.store()
            .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_ro)),
        Err(ApiError::Conflict(_))
    ));
    assert_eq!(
        std::fs::read_to_string(ctx_dir.join("me.md")).unwrap(),
        me_before
    );
    assert!(!ctx_dir.join(format!("people/{}.md", dup_ro.id)).exists());
}

#[test]
fn empty_prose_entry_is_skipped_without_empty_bullet_or_tombstone() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Empty Prose Twin");
    let e_id = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        "Text removed before merge",
        "ep_empty_prose",
    );
    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    std::fs::remove_file(ctx_dir.join(format!("people/{}.md", dup.id))).unwrap();
    env.store()
        .write(|tx| steve_knowledge::index::remove(tx, "memory_entry", &e_id))
        .unwrap();

    let hooks = hooks_with_memory();
    env.store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();
    assert!(!ctx_dir.join("me.md").exists());
    env.store()
        .read(|r| {
            let row = MemoryEntries(r).get(&e_id)?.unwrap();
            assert_eq!(row.status, EntryStatus::Active);
            assert!(
                RejectedPatterns(r)
                    .list_for_subject(WS, "me", "me")?
                    .is_empty()
            );
            assert!(
                RejectedPatterns(r)
                    .list_for_subject(WS, "party", &dup.id)?
                    .is_empty()
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn split_dedup_recomputes_evidence_and_preserves_post_merge_evidence_and_verified() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Double Dedup Twin");
    let now = env.modules.clock.now();
    let shared = "Verify staging schema parity before deploying production";

    let tgt_id = write_fact(
        &env,
        &kb,
        "me",
        "me",
        "Personal Context",
        shared,
        "ep_tgt_base",
    );
    env.store()
        .write(|tx| {
            let row = MemoryEntries(tx).get(&tgt_id)?.unwrap();
            MemoryEntries(tx).relocate_entry(
                &tgt_id,
                &RelocateEntry {
                    rel_path: &row.rel_path,
                    doc_id: row.doc_id.as_deref(),
                    block_anchor: &row.block_anchor,
                    obsidian_id: row.obsidian_id.as_deref(),
                    heading_path: &row.heading_path,
                    line_start: row.line_start,
                    line_end: row.line_end,
                    subject_type: "me",
                    subject_id: "me",
                    source_tier: SourceTrustTier::Tier2Indirect,
                    origin_class: OriginClass::ImplicitPattern,
                    confidence_tier: ConfidenceTier::Provisional,
                    episode_count: 1,
                    correction_count: 0,
                    has_conflict: false,
                    level: row.level,
                    visibility: &row.visibility,
                    status: row.status,
                    verified_at: None,
                    now,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let src_1 = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        shared,
        "ep_src_dup_1",
    );
    // Seed a second distinct party entry on a separate front-matter-scoped file with identical
    // prose so two separate dedup records hit `tgt_id` during the same merge.
    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    let dup2_rel = "notes/dup2.md";
    let dup2_md = format!(
        "---\nsubject_type: party\nsubject_id: {}\n---\n\n# Dup Second File\n\n## Facts\n\n- {shared}\n",
        dup.id
    );
    std::fs::create_dir_all(ctx_dir.join("notes")).unwrap();
    std::fs::write(ctx_dir.join(dup2_rel), &dup2_md).unwrap();
    let policy = kb.folder_policy().clone();
    let src_2 = env
        .store()
        .write(|tx| {
            let src = memory_file::ensure_default_memory_source(tx, &policy, WS, ME, now)?;
            let doc_id = "kd_dup2".to_string();
            Documents(tx).insert_doc(
                WS,
                &NewDoc {
                    id: doc_id.clone(),
                    source_id: src.id.clone(),
                    r#ref: dup2_rel.into(),
                    title: "Dup Second File".into(),
                    mime: "text/markdown".into(),
                    size: dup2_md.len() as i64,
                    mtime: Some(now),
                    created_by: ME.into(),
                    ..Default::default()
                },
                now,
            )?;
            let doc = Documents(tx).doc(&doc_id)?.unwrap();
            memory_file::reconcile_memory_file(tx, &doc, &src, &dup2_md, now)?;
            let rows = MemoryEntries(tx).by_source_path(&src.id, dup2_rel)?;
            assert_eq!(rows.len(), 1);
            let id = rows[0].id.clone();
            MemoryEvidences(tx).add(&NewMemoryEvidence {
                workspace_id: WS,
                entry_id: &id,
                origin_kind: "session",
                origin_id: "ses_dup2",
                origin_label: "Dup 2 session",
                episode_key: "ep_src_dup_2",
                quote_hash: "qh_dup2",
                rationale: "second duplicate source",
                source_tier: SourceTrustTier::Tier2Indirect,
                now,
            })?;
            Ok::<_, ApiError>(id)
        })
        .unwrap();

    let hooks = hooks_with_memory();
    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();
    env.store()
        .read(|r| {
            assert_eq!(
                MemoryEntries(r).get(&src_1)?.unwrap().status,
                EntryStatus::Deleted
            );
            assert_eq!(
                MemoryEntries(r).get(&src_2)?.unwrap().status,
                EntryStatus::Deleted
            );
            assert_eq!(MemoryEntries(r).get(&tgt_id)?.unwrap().episode_count, 3);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // Add post-merge corroborating evidence AND upgrade target to Verified after merge.
    env.store()
        .write(|tx| {
            MemoryEvidences(tx).add(&NewMemoryEvidence {
                workspace_id: WS,
                entry_id: &tgt_id,
                origin_kind: "session",
                origin_id: "ses_post",
                origin_label: "Post-merge session",
                episode_key: "ep_post_merge",
                quote_hash: "qh_post",
                rationale: "corroborated after merge",
                source_tier: SourceTrustTier::Tier1Owner,
                now: now + 10,
            })?;
            MemoryEntries(tx).bump_episode(&tgt_id, 4, ConfidenceTier::Verified, now + 10)?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_id))
        .unwrap();
    env.store()
        .read(|r| {
            let tgt = MemoryEntries(r).get(&tgt_id)?.unwrap();
            assert_eq!(
                tgt.episode_count, 2,
                "must retain ep_tgt_base + ep_post_merge"
            );
            assert_eq!(
                tgt.confidence_tier,
                ConfidenceTier::Verified,
                "post-merge Verified tier must not be downgraded on split"
            );
            assert_eq!(
                MemoryEntries(r).get(&src_1)?.unwrap().status,
                EntryStatus::Active
            );
            assert_eq!(
                MemoryEntries(r).get(&src_2)?.unwrap().status,
                EntryStatus::Active
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn non_contact_party_with_user_id_is_ignored_by_self_proof() {
    let (env, _kb) = setup();
    let org = env
        .store()
        .write(|tx| {
            Contacts::new(tx).insert(
                WS,
                &NewParty {
                    user_id: Some(ME.into()),
                    rels: vec!["me".into()],
                    visibility: Visibility::Workspace,
                    ..NewParty::new("org", "Org Wearing Me", ME)
                },
            )
        })
        .unwrap();
    env.store()
        .read(|r| {
            assert_eq!(has_structural_self_proof(r, WS, &org)?, None);
            assert!(
                Contacts::new(r)
                    .active_user_parties(WS)?
                    .into_iter()
                    .all(|p| p.id != org.id)
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn propose_and_read_only_defer_observation_and_tombstone_reattribution() {
    // Part 1: Propose mode defers observations & tombstones until approval (and never moves if dismissed).
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Deferred Propose Twin");
    let now = env.modules.clock.now();
    let _ = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        "Propose entry gating observation reattribution",
        "ep_p18_prop",
    );
    seed_pending_obs_and_tombstone(
        &env,
        &kb,
        &dup,
        "Prefers quarterly hardware refresh meetings in Zurich",
        "Never schedule Friday night PostgreSQL vacuum windows",
        "ep_p18_obs",
        now,
    );
    let _ = set_default_source_write_mode(&env, &kb, WriteMode::Propose);

    let hooks = hooks_with_memory();
    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();
    let assert_still_on_dup = || {
        env.store()
            .read(|r| {
                let obs = Observations(r).list_pending_for_subject(WS, "party", &dup.id)?;
                assert_eq!(obs.len(), 1);
                assert_eq!(obs[0].source_tier, SourceTrustTier::Tier3External);
                assert_eq!(obs[0].origin_class, OriginClass::ExternalEntity);
                assert_ne!(obs[0].target_rel_path, "me.md");
                assert!(
                    Observations(r)
                        .list_pending_for_subject(WS, "me", "me")?
                        .is_empty()
                );
                assert_eq!(
                    RejectedPatterns(r)
                        .list_for_subject(WS, "party", &dup.id)?
                        .len(),
                    1
                );
                assert!(
                    RejectedPatterns(r)
                        .list_for_subject(WS, "me", "me")?
                        .is_empty()
                );
                Ok::<_, StoreError>(())
            })
            .unwrap();
    };
    assert_still_on_dup();
    let sweep = reconcile_workspace_party_memories(&env.modules, WS, now + 5).unwrap();
    assert_eq!(sweep.moved_observations, 0);
    assert_still_on_dup();

    // Approving the proposal moves entries AND deferred observation/tombstone together.
    let rev = env
        .store()
        .read(|r| {
            Ok::<_, StoreError>(
                MemoryRevisions(r)
                    .list(WS, Some(RevisionStatus::Proposed), 10)?
                    .remove(0),
            )
        })
        .unwrap();
    env.store()
        .write(|tx| apply_proposed_party_move(tx, WS, &rev, ME, now + 10))
        .unwrap();
    env.store()
        .read(|r| {
            let obs = Observations(r).list_pending_for_subject(WS, "me", "me")?;
            assert_eq!(obs.len(), 1);
            assert_eq!(obs[0].source_tier, SourceTrustTier::Tier1Owner);
            assert_eq!(obs[0].origin_class, OriginClass::OwnerReattributed);
            assert_eq!(obs[0].target_rel_path, "me.md");
            assert_eq!(
                RejectedPatterns(r).list_for_subject(WS, "me", "me")?.len(),
                1
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
    // Splitting restores them cleanly too.
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_id))
        .unwrap();
    assert_still_on_dup();

    // Part 2: Dismissed Propose revision keeps observation & tombstone on dup.
    let dup_dis = create_contact(env.store(), "Dismissed Propose Twin");
    let _ = set_default_source_write_mode(&env, &kb, WriteMode::DirectWrite);
    let _ = write_fact(
        &env,
        &kb,
        "party",
        &dup_dis.id,
        &dup_dis.name,
        "Dismissed propose entry",
        "ep_p18_dis",
    );
    seed_pending_obs_and_tombstone(
        &env,
        &kb,
        &dup_dis,
        "Uses metric torque wrenches when servicing bicycles",
        "Avoid boiling oolong tea leaves above ninety degrees",
        "ep_p18_dis_obs",
        now + 20,
    );
    let _ = set_default_source_write_mode(&env, &kb, WriteMode::Propose);
    env.store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup_dis.id, &me_party.id))
        .unwrap();
    let rev_dis = env
        .store()
        .read(|r| {
            Ok::<_, StoreError>(
                MemoryRevisions(r)
                    .list(WS, Some(RevisionStatus::Proposed), 20)?
                    .into_iter()
                    .find(|p| p.after_block.contains(&dup_dis.id))
                    .unwrap(),
            )
        })
        .unwrap();
    env.store()
        .write(|tx| {
            MemoryRevisions(tx).set_status(
                &rev_dis.id,
                RevisionStatus::Dismissed,
                None,
                Some(now + 21),
            )
        })
        .unwrap();
    reconcile_workspace_party_memories(&env.modules, WS, now + 22).unwrap();
    env.store()
        .read(|r| {
            assert_eq!(
                Observations(r)
                    .list_pending_for_subject(WS, "party", &dup_dis.id)?
                    .len(),
                1
            );
            assert_eq!(
                RejectedPatterns(r)
                    .list_for_subject(WS, "party", &dup_dis.id)?
                    .len(),
                1
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // Part 3: ReadOnly source does not elevate observations or tombstones.
    let (env_ro, kb_ro) = setup();
    let (viewer_ro, me_ro) = contacts::start(&env_ro.modules, &caller(WS, ME)).unwrap();
    let dup_ro = create_contact(env_ro.store(), "ReadOnly Deferred Twin");
    let now_ro = env_ro.modules.clock.now();
    let _ = write_fact(
        &env_ro,
        &kb_ro,
        "party",
        &dup_ro.id,
        &dup_ro.name,
        "ReadOnly fact gating observations",
        "ep_p18_ro",
    );
    seed_pending_obs_and_tombstone(
        &env_ro,
        &kb_ro,
        &dup_ro,
        "Stores archival negatives inside cedar flat files",
        "Skip automatic kernel upgrades on audio workstations",
        "ep_p18_ro_obs",
        now_ro,
    );
    let _ = set_default_source_write_mode(&env_ro, &kb_ro, WriteMode::ReadOnly);
    env_ro
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer_ro, ME, &dup_ro.id, &me_ro.id))
        .unwrap();
    reconcile_workspace_party_memories(&env_ro.modules, WS, now_ro + 5).unwrap();
    env_ro
        .store()
        .read(|r| {
            let obs = Observations(r).list_pending_for_subject(WS, "party", &dup_ro.id)?;
            assert_eq!(obs.len(), 1);
            assert_eq!(obs[0].source_tier, SourceTrustTier::Tier3External);
            assert!(
                Observations(r)
                    .list_pending_for_subject(WS, "me", "me")?
                    .is_empty()
            );
            assert_eq!(
                RejectedPatterns(r)
                    .list_for_subject(WS, "party", &dup_ro.id)?
                    .len(),
                1
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn cyclic_merge_chain_and_deleted_target_file_on_split_are_handled_safely() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let self_loop = create_contact(env.store(), "Self Loop");
    let c1 = create_contact(env.store(), "Cycle One");
    let c2 = create_contact(env.store(), "Cycle Two");
    let e_self = write_fact(
        &env,
        &kb,
        "party",
        &self_loop.id,
        &self_loop.name,
        "Self loop note",
        "ep_sl",
    );
    let e_c1 = write_fact(
        &env,
        &kb,
        "party",
        &c1.id,
        &c1.name,
        "Cycle node one note",
        "ep_c1",
    );
    env.store()
        .write(|tx| {
            let mut cs = Contacts::new(tx);
            for (from, into) in [
                (&self_loop.id, &self_loop.id),
                (&c1.id, &c2.id),
                (&c2.id, &c1.id),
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
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let report =
        reconcile_workspace_party_memories(&env.modules, WS, env.modules.clock.now()).unwrap();
    assert_eq!(report.moved_entries, 0);
    env.store()
        .read(|r| {
            assert_eq!(
                MemoryEntries(r).get(&e_self)?.unwrap().subject_id,
                self_loop.id
            );
            assert_eq!(MemoryEntries(r).get(&e_c1)?.unwrap().subject_id, c1.id);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // Deleted target file after merge: split must not recreate a 0-byte `me.md`.
    let dup = create_contact(env.store(), "Deleted Target Twin");
    let _ = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        "Keep me.md absent if deleted",
        "ep_del_tgt",
    );
    let hooks = hooks_with_memory();
    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();
    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    let me_path = ctx_dir.join("me.md");
    assert!(me_path.exists());
    std::fs::remove_file(&me_path).unwrap();

    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_id))
        .unwrap();
    assert!(
        !me_path.exists(),
        "split must not recreate a 0-byte me.md after deletion"
    );
    assert!(ctx_dir.join(format!("people/{}.md", dup.id)).exists());
}

#[test]
fn apply_proposed_move_conflicts_when_coowner_promoted_to_primary_me() {
    for confirmed in [true, false] {
        let (env, kb) = setup();
        let (viewer, _primary_me) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
        let now = env.modules.clock.now();
        let coowner = env
            .store()
            .write(|tx| {
                UserRows(tx).insert(
                    "usr_coowner",
                    WS,
                    "sub_coowner",
                    "Secondary CoOwner",
                    "owner",
                    now + 10_000,
                )?;
                steve_store::Members::new(tx).add(WS, "usr_coowner", "owner", now + 10_000)?;
                Contacts::new(tx).insert(
                    WS,
                    &NewParty {
                        user_id: Some("usr_coowner".into()),
                        rels: vec!["me".into()],
                        visibility: Visibility::Workspace,
                        ..NewParty::new("contact", "Secondary CoOwner", "usr_coowner")
                    },
                )
            })
            .unwrap();
        let dup = create_contact(env.store(), "CoOwner Twin");
        let e_id = write_fact(
            &env,
            &kb,
            "party",
            &dup.id,
            &dup.name,
            "Staged move targeting secondary co-owner before promotion",
            "ep_r3_coowner",
        );
        let _ = set_default_source_write_mode(&env, &kb, WriteMode::Propose);
        let hooks = hooks_with_memory();
        let mg_id = env
            .store()
            .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &coowner.id))
            .unwrap();
        if !confirmed {
            env.store()
                .write(|tx| {
                    let mut moved = ContactMerges(tx)
                        .get_strict::<serde_json::Value>(&mg_id)?
                        .unwrap()
                        .moved;
                    moved["confirmed"] = json!(false);
                    ContactMerges(tx).update_moved(&mg_id, &moved)?;
                    Ok::<_, StoreError>(())
                })
                .unwrap();
        }

        let rev = env
            .store()
            .read(|r| {
                Ok::<_, StoreError>(
                    MemoryRevisions(r)
                        .list(WS, Some(RevisionStatus::Proposed), 10)?
                        .remove(0),
                )
            })
            .unwrap();
        let payload: serde_json::Value = serde_json::from_str(&rev.after_block).unwrap();
        assert_eq!(payload["target_subject_type"], "party");
        assert_eq!(payload["target_subject_id"], coowner.id);
        assert_eq!(payload["reattribute"], false);

        // Demote the original primary owner so `coowner` is promoted to `verified_primary_me`.
        env.store()
            .write(|tx| {
                steve_store::Members::new(tx).set_role(WS, ME, "member")?;
                assert_eq!(
                    steve_store::Members::new(tx).owners(WS)?,
                    vec!["usr_coowner".to_string()]
                );
                Ok::<_, StoreError>(())
            })
            .unwrap();

        let res = env
            .store()
            .write(|tx| apply_proposed_party_move(tx, WS, &rev, "usr_coowner", now + 20));
        assert!(
            matches!(res, Err(ApiError::Conflict(_))),
            "expected Conflict when target co-owner promoted to primary me (confirmed={confirmed}), got {res:?}"
        );
        let ctx_dir = kb.folder_policy().default_context_dir(WS);
        assert!(!ctx_dir.join("me.md").exists());
        assert!(!ctx_dir.join(format!("people/{}.md", coowner.id)).exists());
        env.store()
            .read(|r| {
                assert_eq!(
                    MemoryRevisions(r).get(&rev.id)?.unwrap().status,
                    RevisionStatus::Proposed
                );
                let row = MemoryEntries(r).get(&e_id)?.unwrap();
                assert_eq!(row.status, EntryStatus::Active);
                assert_eq!(row.subject_type, "party");
                assert_eq!(row.subject_id, dup.id);
                Ok::<_, StoreError>(())
            })
            .unwrap();
    }
}

#[test]
fn empty_prose_entry_skips_write_tx_in_sweep_and_unblocks_propose_reattribution() {
    // Part A: Orphaned empty-prose entry alone must stay on the read-only sweep fast path.
    for mode in [WriteMode::DirectWrite, WriteMode::Propose] {
        let (env, kb) = setup();
        let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
        let dup = create_contact(env.store(), "Orphan Empty Twin");
        let now = env.modules.clock.now();
        let e_empty = write_fact(
            &env,
            &kb,
            "party",
            &dup.id,
            &dup.name,
            "Ephemeral text stripped before sweep",
            "ep_r3_only_empty",
        );
        let ctx_dir = kb.folder_policy().default_context_dir(WS);
        std::fs::remove_file(ctx_dir.join(format!("people/{}.md", dup.id))).unwrap();
        env.store()
            .write(|tx| steve_knowledge::index::remove(tx, "memory_entry", &e_empty))
            .unwrap();
        let _ = set_default_source_write_mode(&env, &kb, mode);
        let hooks = hooks_with_memory();
        env.store()
            .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
            .unwrap();

        let writes_before = env.store().write_tx_count();
        let report = reconcile_workspace_party_memories(&env.modules, WS, now + 10).unwrap();
        assert_eq!(report.moved_entries, 0);
        assert_eq!(report.proposed_revisions, 0);
        assert_eq!(
            env.store().write_tx_count(),
            writes_before,
            "sweep must not open a write transaction for empty-prose entries in {mode:?}"
        );
    }

    // Part B: In `Propose` mode with `[e_valid, e_empty]`, approving `e_valid`'s proposal also
    // relocates deferred pending observations and rejection tombstones without starvation.
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Mixed Valid Empty Twin");
    let now = env.modules.clock.now();
    let valid_text = "Prefers concise changelog bullet summaries";
    let empty_text = "Orphaned bullet removed directly from disk";
    let e_valid = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        valid_text,
        "ep_r3_valid",
    );
    // Place `e_empty` on a separate front-matter-scoped file and strip both the file and cached
    // chunk so moving `e_valid` out of `people/<dup>.md` does not reconcile `e_empty` to `Deleted`;
    // `e_empty` stays `Active` with empty prose when `me_reattribution_blocked_by_sources` runs.
    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    let orphan_rel = "notes/orphan.md";
    let orphan_md = format!(
        "---\nsubject_type: party\nsubject_id: {}\n---\n\n# Orphan\n\n## Facts\n\n- {empty_text}\n",
        dup.id
    );
    std::fs::create_dir_all(ctx_dir.join("notes")).unwrap();
    std::fs::write(ctx_dir.join(orphan_rel), &orphan_md).unwrap();
    let policy = kb.folder_policy().clone();
    let e_empty = env
        .store()
        .write(|tx| {
            let src = memory_file::ensure_default_memory_source(tx, &policy, WS, ME, now)?;
            let doc_id = "kd_r3_orphan".to_string();
            Documents(tx).insert_doc(
                WS,
                &NewDoc {
                    id: doc_id.clone(),
                    source_id: src.id.clone(),
                    r#ref: orphan_rel.into(),
                    title: "Orphan".into(),
                    mime: "text/markdown".into(),
                    size: orphan_md.len() as i64,
                    mtime: Some(now),
                    created_by: ME.into(),
                    ..Default::default()
                },
                now,
            )?;
            let doc = Documents(tx).doc(&doc_id)?.unwrap();
            memory_file::reconcile_memory_file(tx, &doc, &src, &orphan_md, now)?;
            let id = MemoryEntries(tx).by_source_path(&src.id, orphan_rel)?[0]
                .id
                .clone();
            steve_knowledge::index::remove(tx, "memory_entry", &id)?;
            Ok::<_, ApiError>(id)
        })
        .unwrap();
    std::fs::remove_file(ctx_dir.join(orphan_rel)).unwrap();
    seed_pending_obs_and_tombstone(
        &env,
        &kb,
        &dup,
        "Schedules fountain pen nib tuning every October",
        "Never store roasted coffee beans inside freezers",
        "ep_r3_obs",
        now,
    );
    let _ = set_default_source_write_mode(&env, &kb, WriteMode::Propose);

    let hooks = hooks_with_memory();
    env.store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();
    let rev = env
        .store()
        .read(|r| {
            let mut revs = MemoryRevisions(r).list(WS, Some(RevisionStatus::Proposed), 10)?;
            assert_eq!(revs.len(), 1);
            Ok::<_, StoreError>(revs.remove(0))
        })
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&rev.after_block).unwrap();
    assert_eq!(payload["entry_ids"], json!([e_valid]));

    let writes_before_approve = env.store().write_tx_count();
    let _ = reconcile_workspace_party_memories(&env.modules, WS, now + 5).unwrap();
    assert_eq!(
        env.store().write_tx_count(),
        writes_before_approve,
        "already-proposed valid entry alongside empty-prose orphan must stay on read-only path"
    );

    env.store()
        .write(|tx| apply_proposed_party_move(tx, WS, &rev, ME, now + 10))
        .unwrap();
    assert!(
        std::fs::read_to_string(ctx_dir.join("me.md"))
            .unwrap()
            .contains(valid_text)
    );
    env.store()
        .read(|r| {
            let obs = Observations(r).list_pending_for_subject(WS, "me", "me")?;
            assert_eq!(obs.len(), 1);
            assert_eq!(obs[0].source_tier, SourceTrustTier::Tier1Owner);
            assert_eq!(obs[0].origin_class, OriginClass::OwnerReattributed);
            assert_eq!(obs[0].target_rel_path, "me.md");
            assert_eq!(
                MemoryEntries(r).get(&e_empty)?.unwrap().status,
                EntryStatus::Active,
                "e_empty must still be Active with empty prose to exercise the unblock guard"
            );
            assert_eq!(
                RejectedPatterns(r).list_for_subject(WS, "me", "me")?.len(),
                1
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let writes_after_approve = env.store().write_tx_count();
    let _ = reconcile_workspace_party_memories(&env.modules, WS, now + 15).unwrap();
    assert_eq!(env.store().write_tx_count(), writes_after_approve);
}

#[test]
fn apply_proposed_move_allows_legacy_non_me_merge_without_merge_row() {
    let (env, kb) = setup();
    let (_viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let now = env.modules.clock.now();
    let dup = create_contact(env.store(), "Legacy Non-Me Source");
    let bob = create_contact(env.store(), "Ordinary Target Bob");
    let fact_text = "Historical contact note with no merges table record";
    let e_id = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        fact_text,
        "ep_r3_legacy_bob",
    );
    let _ = set_default_source_write_mode(&env, &kb, WriteMode::Propose);

    // Simulate a merged party row with no corresponding row in `merges`.
    env.store()
        .write(|tx| {
            let mut cs = Contacts::new(tx);
            cs.update(
                &dup.id,
                &PartyPatch {
                    status: Some("merged".into()),
                    ..Default::default()
                },
                None,
            )?;
            cs.set_merged_into(&dup.id, Some(&bob.id))?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let report = reconcile_workspace_party_memories(&env.modules, WS, now + 5).unwrap();
    assert_eq!(report.proposed_revisions, 1);
    let rev = env
        .store()
        .read(|r| {
            Ok::<_, StoreError>(
                MemoryRevisions(r)
                    .list(WS, Some(RevisionStatus::Proposed), 10)?
                    .remove(0),
            )
        })
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&rev.after_block).unwrap();
    assert!(payload["merge_id"].is_null());
    assert_eq!(payload["target_subject_type"], "party");
    assert_eq!(payload["target_subject_id"], bob.id);

    env.store()
        .write(|tx| apply_proposed_party_move(tx, WS, &rev, ME, now + 10))
        .unwrap();
    let ctx_dir = kb.folder_policy().default_context_dir(WS);
    assert!(
        std::fs::read_to_string(ctx_dir.join(format!("people/{}.md", bob.id)))
            .unwrap()
            .contains(fact_text)
    );
    env.store()
        .read(|r| {
            assert_eq!(
                MemoryRevisions(r).get(&rev.id)?.unwrap().status,
                RevisionStatus::Applied
            );
            let row = MemoryEntries(r).get(&e_id)?.unwrap();
            assert_eq!(row.subject_type, "party");
            assert_eq!(row.subject_id, bob.id);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // A `merge_id: null` proposal targeting `me` must still be rejected with Conflict.
    let mut forged_me_rev = rev;
    let forged_payload = json!({
        "version": 1,
        "kind": "merge",
        "workspace_id": WS,
        "source_id": forged_me_rev.source_id,
        "from_party_id": dup.id,
        "into_party_id": me_party.id,
        "target_subject_type": "me",
        "target_subject_id": "me",
        "target_rel_path": "me.md",
        "merge_id": null,
        "reattribute": true,
        "proof": null,
        "entry_ids": [e_id],
    });
    forged_me_rev.status = RevisionStatus::Proposed;
    forged_me_rev.after_block = forged_payload.to_string();
    env.store()
        .write(|tx| {
            let created = MemoryRevisions(tx).insert(&NewMemoryRevision {
                workspace_id: WS,
                source_id: &forged_me_rev.source_id,
                rel_path: "me.md",
                entry_id: Some(&e_id),
                op: RevisionOp::Update,
                write_mode: WriteMode::Propose,
                status: RevisionStatus::Proposed,
                heading_path: "",
                before_block: "",
                after_block: &forged_me_rev.after_block,
                diff_preview: "",
                reason: &forged_me_rev.reason,
                origin_class: OriginClass::OwnerReattributed.code(),
                actor: ME,
                now: now + 15,
                applied_at: None,
            })?;
            Contacts::new(tx).set_merged_into(&dup.id, Some(&me_party.id))?;
            let err = apply_proposed_party_move(tx, WS, &created, ME, now + 16);
            assert!(matches!(err, Err(ApiError::Conflict(_))));
            Ok::<_, ApiError>(())
        })
        .unwrap();
}

#[test]
fn split_dedup_does_not_preserve_verified_when_target_has_conflict() {
    let (env, kb) = setup();
    let (viewer, me_party) = contacts::start(&env.modules, &caller(WS, ME)).unwrap();
    let dup = create_contact(env.store(), "Conflicted Dedup Twin");
    let now = env.modules.clock.now();
    let shared = "Run database vacuum check after Sunday archival export";
    let tgt_id = write_fact(
        &env,
        &kb,
        "me",
        "me",
        "Personal Context",
        shared,
        "ep_r3_conf_tgt",
    );
    let _src_id = write_fact(
        &env,
        &kb,
        "party",
        &dup.id,
        &dup.name,
        shared,
        "ep_r3_conf_src",
    );
    let hooks = hooks_with_memory();
    let mg_id = env
        .store()
        .write(|tx| merge_tx_confirmed(tx, &hooks, &viewer, ME, &dup.id, &me_party.id))
        .unwrap();
    env.store()
        .write(|tx| {
            let row = MemoryEntries(tx).get(&tgt_id)?.unwrap();
            MemoryEntries(tx).relocate_entry(
                &tgt_id,
                &RelocateEntry {
                    rel_path: &row.rel_path,
                    doc_id: row.doc_id.as_deref(),
                    block_anchor: &row.block_anchor,
                    obsidian_id: row.obsidian_id.as_deref(),
                    heading_path: &row.heading_path,
                    line_start: row.line_start,
                    line_end: row.line_end,
                    subject_type: &row.subject_type,
                    subject_id: &row.subject_id,
                    source_tier: row.source_tier,
                    origin_class: row.origin_class,
                    confidence_tier: ConfidenceTier::Verified,
                    episode_count: row.episode_count,
                    correction_count: row.correction_count,
                    has_conflict: true,
                    level: row.level,
                    visibility: &row.visibility,
                    status: row.status,
                    verified_at: row.verified_at,
                    now: now + 5,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();
    env.store()
        .write(|tx| split_tx(tx, &hooks, &viewer, ME, &mg_id))
        .unwrap();
    env.store()
        .read(|r| {
            assert_eq!(
                MemoryEntries(r).get(&tgt_id)?.unwrap().confidence_tier,
                ConfidenceTier::Contested
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
}
