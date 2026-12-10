//! Portable Proposal Pool storage contract tests (`steve_store::proposals`).

use steve_store::testkit::SqliteFixtures;
use steve_store::{BusEvent, Store, StoreError, proposals};
use steve_types::{
    CreateProposalFilterRuleRequest, CreateProposalRequest, DomainEvent, ItemId,
    MAX_WEEKLY_AUTO_CAP, MIN_WEEKLY_AUTO_CAP, PartyId, ProjectId, ProposalAttentionReason,
    ProposalAuditAction, ProposalCapabilityKind, ProposalExternalProvider,
    ProposalExternalRemoteState, ProposalExternalSyncStatus, ProposalFilterRuleKind,
    ProposalIngestOutcome, ProposalOption, ProposalSourceKind, ProposalStartedMode, ProposalStatus,
    ProposalWakeKind, ProposalWeeklyCapMode, UpdateProposalRequest, UpdateProposalSettingsRequest,
    WorkEvent,
};

fn base_req(title: &str, source_kind: ProposalSourceKind) -> CreateProposalRequest {
    CreateProposalRequest {
        title: title.to_owned(),
        source_kind,
        source_quote: "quote".to_owned(),
        source_link: "#/thread/default".to_owned(),
        source_thread_key: None,
        source_external_ref: None,
        project_id: None,
        project_assign_mode: None,
        tags: vec!["perf".to_owned()],
        suggested_tag: Some("cache".to_owned()),
        proposer_party_id: None,
        proposer_name: "Alice".to_owned(),
        beneficiary_party_id: None,
        beneficiary_name: "Owner".to_owned(),
        owner_party_id: None,
        owner_name: "Steve".to_owned(),
        conclusion: "Worth checking later".to_owned(),
        known_context: "Baseline latency is 220ms".to_owned(),
        options: vec![
            ProposalOption {
                id: "opt-1".to_owned(),
                title: "Cache index".to_owned(),
                summary: "Add read-through cache".to_owned(),
                pros: vec!["fast".to_owned()],
                cons: vec!["invalidation".to_owned()],
                recommended: true,
                chosen: false,
            },
            ProposalOption {
                id: "opt-2".to_owned(),
                title: "Query index only".to_owned(),
                summary: "SQL index".to_owned(),
                pros: vec!["simple".to_owned()],
                cons: vec!["less gain".to_owned()],
                recommended: false,
                chosen: false,
            },
        ],
        recommendation: "Try Cache index first".to_owned(),
        why_parked: "Not urgent right now".to_owned(),
        capability_kind: Some(ProposalCapabilityKind::CanDo),
        capability_hint: String::new(),
        capability_connect_target: None,
        wake_kind: Some(ProposalWakeKind::None),
        wake_at: None,
        wake_lead_ms: None,
        wake_condition_label: String::new(),
        wake_target_ref: None,
        link_reason: String::new(),
        related_item_id: None,
        related_proposal_id: None,
        origin_offer_message_id: None,
        origin_offer_id: None,
        is_auto: false,
        is_maintenance: false,
        maintenance_reason: String::new(),
    }
}

fn open_fixture() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
    store
        .fixture_write(|c| {
            c.execute(
                "INSERT INTO workspaces (id, name, created) VALUES
                 ('default', 'Default', 0),
                 ('other', 'Other', 0)",
                [],
            )?;
            c.execute(
                "INSERT INTO projects (id, workspace_id, name, kind, path, archived, device_id, created, updated) VALUES
                 ('proj-a', 'default', 'Alpha', 'git', '/tmp/a', 0, 'hub', 1, 1),
                 ('proj-b', 'default', 'Beta', 'general', '/tmp/b', 0, 'hub', 1, 1),
                 ('proj-other', 'other', 'Foreign', 'general', '/tmp/o', 0, 'hub', 1, 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO parties (id, workspace_id, type, name, created_by, created, updated) VALUES
                 ('party-wang', 'default', 'person', 'Wang', 'system', 1, 1),
                 ('party-other', 'other', 'person', 'Foreign', 'system', 1, 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO items (id, workspace_id, no, title, phase, created, updated) VALUES
                 ('ST-10', 'default', 10, 'Existing item', 'active', 1, 1),
                 ('ST-11', 'default', 11, 'Parent synthesis', 'active', 1, 1),
                 ('ST-12', 'default', 12, 'Single item', 'active', 1, 1),
                 ('OT-1', 'other', 1, 'Foreign item', 'active', 1, 1)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    (dir, store)
}

#[test]
fn ingest_merge_repetition_wake_and_search_records() {
    let (_dir, store) = open_fixture();
    let now = 10_000_000_i64;

    // 1. Work scenario: group request arrives tied to proposer party -> Resting, count 1.
    let mut req = base_req(
        "Optimize onboarding checklist",
        ProposalSourceKind::ChannelMsg,
    );
    req.proposer_party_id = Some(PartyId::from("party-wang"));
    req.proposer_name = "Wang".to_owned();
    req.source_thread_key = Some("space:feishu-ops".to_owned());
    req.source_external_ref = Some("cm_1".to_owned());
    req.is_auto = true;

    let r1 = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &req, now))
        .unwrap();
    assert_eq!(r1.outcome, ProposalIngestOutcome::CreatedResting);
    let p1 = r1.proposal.unwrap();
    assert_eq!(p1.occurrences, 1);
    assert!(!p1.attention_due);

    // 2. Second mention from same person / title with new message ref merges (+1, appends mention).
    let mut req2 = req.clone();
    req2.source_external_ref = Some("cm_2".to_owned());
    req2.source_quote = "Can we revisit onboarding checklist next week?".to_owned();
    let r2 = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &req2, now + 1_000))
        .unwrap();
    assert_eq!(r2.outcome, ProposalIngestOutcome::MergedExisting);
    let p2 = r2.proposal.unwrap();
    assert_eq!(p2.id, p1.id);
    assert_eq!(p2.occurrences, 2);
    assert!(!p2.attention_due);

    // 3. Third mention crosses threshold (=3) and wakes into attention automatically.
    let mut req3 = req.clone();
    req3.source_external_ref = Some("cm_3".to_owned());
    let r3 = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &req3, now + 2_000))
        .unwrap();
    assert_eq!(r3.outcome, ProposalIngestOutcome::MergedExisting);
    let p3 = r3.proposal.unwrap();
    assert_eq!(p3.occurrences, 3);
    assert!(p3.attention_due);
    assert_eq!(p3.attention_reason, Some(ProposalAttentionReason::Repeated));

    // Detail keeps all 3 mentions cleanly.
    let detail = store
        .read(|r| proposals::get_detail(r, "default", p1.id.as_str(), now + 2_000))
        .unwrap();
    assert_eq!(detail.mentions.len(), 3);

    // Search records returns proposal while leaving kb_fts empty.
    let hits = store
        .read(|r| proposals::search_records(r, "default", "onboarding", 10, now + 2_000))
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, p1.id);
    let kb_count: i64 = store
        .fixture_read(|c| {
            Ok::<_, StoreError>(c.query_row("SELECT COUNT(*) FROM kb_docs", [], |row| row.get(0))?)
        })
        .unwrap();
    assert_eq!(kb_count, 0);

    // Query by party returns linked proposal.
    let by_party = store
        .read(|r| proposals::proposals_for_party(r, "default", "party-wang", now + 2_000))
        .unwrap();
    assert_eq!(by_party.len(), 1);
}

#[test]
fn maintenance_skip_filter_rules_weekly_cap_and_undo() {
    let (_dir, store) = open_fixture();
    let now = 20_000_000_i64;

    // Maintenance changes never enter the pool, but leave audit trail.
    let mut maint = base_req("Refactor test fixture imports", ProposalSourceKind::Review);
    maint.is_auto = true;
    maint.is_maintenance = true;
    maint.maintenance_reason = "tests_only_no_owner_decision".to_owned();
    let skipped = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &maint, now))
        .unwrap();
    assert_eq!(skipped.outcome, ProposalIngestOutcome::SkippedMaintenance);
    assert!(skipped.proposal.is_none());
    assert_eq!(
        skipped.audit.action,
        ProposalAuditAction::SkippedMaintenance
    );

    // Structured filter rule blocks excluded source kind without regex.
    store
        .write(|w| {
            proposals::upsert_filter_rule(
                w,
                "default",
                &CreateProposalFilterRuleRequest {
                    rule_kind: ProposalFilterRuleKind::ExcludeProject,
                    target_value: "proj-b".to_owned(),
                    reason: "muted_project".to_owned(),
                },
                now,
            )
        })
        .unwrap();
    let mut ruled = base_req("Beta minor tweak", ProposalSourceKind::SteveFound);
    ruled.is_auto = true;
    ruled.project_id = Some(ProjectId::from("proj-b"));
    let filtered = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &ruled, now + 1))
        .unwrap();
    assert_eq!(filtered.outcome, ProposalIngestOutcome::SkippedFilterRule);

    // Weekly cap bounds rejection + 2-mode update + CAS conflict + undo.
    let err = store.write(|w| {
        proposals::update_settings(
            w,
            "default",
            "owner",
            &UpdateProposalSettingsRequest {
                weekly_cap_mode: ProposalWeeklyCapMode::Limit,
                weekly_cap_limit: MIN_WEEKLY_AUTO_CAP - 1,
                weekly_digest_enabled: true,
                auto_archive_days: None,
                repetition_wake_threshold: None,
                expected_revision: Some(0),
            },
            now,
        )
    });
    assert!(matches!(err, Err(StoreError::Rejected(_))));
    let err_high = store.write(|w| {
        proposals::update_settings(
            w,
            "default",
            "owner",
            &UpdateProposalSettingsRequest {
                weekly_cap_mode: ProposalWeeklyCapMode::Limit,
                weekly_cap_limit: MAX_WEEKLY_AUTO_CAP + 1,
                weekly_digest_enabled: true,
                auto_archive_days: None,
                repetition_wake_threshold: None,
                expected_revision: Some(0),
            },
            now,
        )
    });
    assert!(matches!(err_high, Err(StoreError::Rejected(_))));

    let (settings, audit) = store
        .write(|w| {
            proposals::update_settings(
                w,
                "default",
                "owner",
                &UpdateProposalSettingsRequest {
                    weekly_cap_mode: ProposalWeeklyCapMode::Limit,
                    weekly_cap_limit: MIN_WEEKLY_AUTO_CAP,
                    weekly_digest_enabled: true,
                    auto_archive_days: None,
                    repetition_wake_threshold: None,
                    expected_revision: Some(0),
                },
                now + 10,
            )
        })
        .unwrap();
    assert_eq!(settings.weekly_cap_limit, MIN_WEEKLY_AUTO_CAP);
    assert_eq!(settings.revision, 1);
    let settings_audit_id = audit.unwrap().id;

    // Fill all MIN_WEEKLY_AUTO_CAP (=5) auto slots, 6th overflows into Observing.
    for i in 0..MIN_WEEKLY_AUTO_CAP {
        let mut r = base_req(&format!("Auto item {i}"), ProposalSourceKind::Flow);
        r.is_auto = true;
        let out = store
            .write(|w| proposals::ingest_proposal(w, "default", "steve", &r, now + 100 + i))
            .unwrap();
        assert_eq!(out.outcome, ProposalIngestOutcome::CreatedResting);
    }
    let mut overflow_req = base_req("Auto overflow", ProposalSourceKind::Flow);
    overflow_req.is_auto = true;
    let ov = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &overflow_req, now + 200))
        .unwrap();
    assert_eq!(ov.outcome, ProposalIngestOutcome::CreatedObserving);
    let ov_prop = ov.proposal.unwrap();
    assert_eq!(ov_prop.status, ProposalStatus::Observing);

    // Pulling from observing promotes back to Resting.
    let pulled = store
        .write(|w| {
            proposals::pull_from_observing(w, "default", "owner", ov_prop.id.as_str(), now + 210)
        })
        .unwrap();
    assert_eq!(pulled.status, ProposalStatus::Resting);

    // Undoing settings update restores default limit (35).
    let _ = store
        .write(|w| proposals::undo_audit(w, "default", "owner", &settings_audit_id, now + 220))
        .unwrap();
    let restored_settings = store
        .read(|r| proposals::get_settings(r, "default"))
        .unwrap();
    assert_eq!(restored_settings.weekly_cap_limit, 35);
    assert_eq!(restored_settings.revision, 2);
}

#[test]
fn parent_synthesis_return_finish_drop_calendar_archive_and_external_links() {
    let (_dir, store) = open_fixture();
    let now = 50_000_000_000_i64;

    // Calendar wakeup ahead of due date (life scenario).
    let mut life = base_req("Book annual medical checkup", ProposalSourceKind::Manual);
    life.wake_kind = Some(ProposalWakeKind::CalendarDay);
    life.wake_at = Some(now + 2 * 24 * 60 * 60 * 1000); // within default 3d lead
    let life_res = store
        .write(|w| proposals::ingest_proposal(w, "default", "owner", &life, now))
        .unwrap();
    let life_view = life_res.proposal.unwrap();
    assert!(life_view.attention_due);
    assert_eq!(
        life_view.attention_reason,
        Some(ProposalAttentionReason::DateSoon)
    );
    let brief_items = store
        .read(|r| proposals::brief_attention_proposals(r, "default", now, 5))
        .unwrap();
    assert!(brief_items.iter().any(|p| p.id == life_view.id));

    // Create two proj-a proposals + one proj-b proposal to validate cross-project block.
    let mut a1 = base_req("Split metrics batching", ProposalSourceKind::Review);
    a1.project_id = Some(ProjectId::from("proj-a"));
    a1.tags = vec!["backend".to_owned()];
    let mut a2 = base_req("Add backpressure gauge", ProposalSourceKind::Review);
    a2.project_id = Some(ProjectId::from("proj-a"));
    a2.tags = vec!["observability".to_owned()];
    let mut b1 = base_req("Different project task", ProposalSourceKind::Manual);
    b1.project_id = Some(ProjectId::from("proj-b"));

    let pa1 = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &a1, now))
        .unwrap()
        .proposal
        .unwrap();
    let pa2 = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &a2, now))
        .unwrap()
        .proposal
        .unwrap();
    let pb1 = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &b1, now))
        .unwrap()
        .proposal
        .unwrap();

    // Cross-project synthesis must fail cleanly.
    let cross_err = store.read(|r| {
        proposals::validate_same_project_proposals(
            r,
            "default",
            &[pa1.id.clone(), pb1.id.clone()],
            now,
        )
    });
    assert!(matches!(cross_err, Err(StoreError::Rejected(_))));

    // Compose parent goal deterministically and start synthesis onto ST-11.
    let validated = store
        .read(|r| {
            proposals::validate_same_project_proposals(
                r,
                "default",
                &[pa1.id.clone(), pa2.id.clone()],
                now,
            )
        })
        .unwrap();
    let (goal, proj, union_tags) = proposals::compose_parent_item_goal(&validated);
    assert_eq!(proj, Some(ProjectId::from("proj-a")));
    assert_eq!(
        union_tags,
        vec!["backend".to_owned(), "observability".to_owned()]
    );
    assert!(goal.contains(&pa1.code));
    assert!(goal.contains(&pa2.title));

    let started = store
        .write(|w| {
            proposals::mark_started_parent_synthesis(
                w,
                "default",
                "owner",
                &[pa1.id.clone(), pa2.id.clone()],
                "ST-11",
                now + 10,
            )
        })
        .unwrap();
    assert!(started.iter().all(|p| p.status == ProposalStatus::Started
        && p.started_item_id == Some(ItemId::from("ST-11"))
        && p.started_mode == Some(ProposalStartedMode::ParentSynthesis)));

    // Agent returns pa2 from parent synthesis with explicit reason.
    let returned = store
        .write(|w| {
            proposals::return_from_parent(
                w,
                "default",
                "steve",
                pa2.id.as_str(),
                Some("ST-11"),
                "Out of scope for this release",
                now + 20,
            )
        })
        .unwrap();
    assert_eq!(returned.status, ProposalStatus::Resting);
    assert_eq!(
        returned.parent_synthesis_reason.as_deref(),
        Some("Out of scope for this release")
    );

    let parent_view = store
        .read(|r| proposals::proposals_for_item(r, "default", "ST-11"))
        .unwrap();
    assert!(parent_view.is_parent_synthesis);
    assert_eq!(parent_view.active_count, 1);
    assert_eq!(parent_view.returned_count, 1);

    // Finishing ST-11 transitions remaining started pa1 -> Done, while returned pa2 stays Resting.
    let done = store
        .write(|w| proposals::on_item_finished(w, "default", "ST-11", now + 30))
        .unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].id, pa1.id);
    assert_eq!(done[0].status, ProposalStatus::Done);

    // Single start + drop returns to Resting.
    let single = store
        .write(|w| {
            proposals::mark_started_single(
                w,
                "default",
                "owner",
                pb1.id.as_str(),
                "ST-12",
                ProposalStartedMode::Single,
                now + 40,
            )
        })
        .unwrap();
    assert_eq!(single.status, ProposalStatus::Started);
    let dropped = store
        .write(|w| proposals::on_item_dropped(w, "default", "ST-12", now + 50))
        .unwrap();
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].status, ProposalStatus::Resting);

    // External link round-trip & lookup.
    let ext = store
        .write(|w| {
            proposals::upsert_external_link(
                w,
                "default",
                pb1.id.as_str(),
                ProposalExternalProvider::GithubIssue,
                "Infranite/steve#999",
                "https://github.com/Infranite/steve/issues/999",
                ProposalExternalRemoteState::Open,
                ProposalExternalSyncStatus::Synced,
                "",
                now + 60,
            )
        })
        .unwrap();
    assert_eq!(ext.external_id, "Infranite/steve#999");
    let found_ext = store
        .read(|r| {
            proposals::find_by_external_id(
                r,
                "default",
                ProposalExternalProvider::GithubIssue,
                "Infranite/steve#999",
                now + 60,
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(found_ext.id, pb1.id);

    // Event wakeup for ItemDone wakes waiting resting proposal.
    let mut wait_item = base_req("Clean legacy flag after ST-10", ProposalSourceKind::Review);
    wait_item.wake_kind = Some(ProposalWakeKind::ItemDone);
    wait_item.wake_target_ref = Some("ST-10".to_owned());
    let wi = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &wait_item, now + 70))
        .unwrap()
        .proposal
        .unwrap();
    let woken = store
        .write(|w| {
            proposals::trigger_event_wakeups(
                w,
                "default",
                ProposalWakeKind::ItemDone,
                "ST-10",
                "ST-10 done",
                now + 80,
            )
        })
        .unwrap();
    assert_eq!(woken.len(), 1);
    assert_eq!(woken[0].id, wi.id);
    assert!(woken[0].attention_due);
    assert_eq!(
        woken[0].attention_reason,
        Some(ProposalAttentionReason::EventTriggered)
    );

    // Auto-archive stale proposals past 90d and verify undo restores them.
    let far_future = now + 95 * 24 * 60 * 60 * 1000;
    let archived = store
        .write(|w| proposals::auto_archive_stale(w, "default", far_future))
        .unwrap();
    assert!(!archived.is_empty());
    let logs = store
        .read(|r| proposals::list_audit_logs(r, "default", 20))
        .unwrap();
    let arch_audit = logs
        .iter()
        .find(|l| l.action == ProposalAuditAction::AutoArchived)
        .unwrap();
    let _ = store
        .write(|w| proposals::undo_audit(w, "default", "owner", &arch_audit.id, far_future + 1))
        .unwrap();

    // Update suggested tag acceptance & dismiss + restore.
    let accepted = store
        .write(|w| {
            proposals::update_proposal(
                w,
                "default",
                pb1.id.as_str(),
                &UpdateProposalRequest {
                    accept_suggested_tag: true,
                    ..Default::default()
                },
                far_future + 2,
            )
        })
        .unwrap();
    assert!(accepted.tags.contains(&"cache".to_owned()));
    assert!(accepted.suggested_tag.is_none());

    let empty_dismiss = store.write(|w| {
        proposals::dismiss_proposal(
            w,
            "default",
            "owner",
            pb1.id.as_str(),
            "   ",
            far_future + 3,
        )
    });
    assert!(matches!(empty_dismiss, Err(StoreError::Rejected(_))));
    let dismissed = store
        .write(|w| {
            proposals::dismiss_proposal(
                w,
                "default",
                "owner",
                pb1.id.as_str(),
                "No longer relevant",
                far_future + 4,
            )
        })
        .unwrap();
    assert_eq!(dismissed.status, ProposalStatus::Dismissed);
    let _ = BusEvent::from(DomainEvent::from(WorkEvent::Proposal {
        id: pb1.id,
        ws: "default".into(),
    }));
}

#[test]
fn state_machine_null_clear_manual_cap_audit_over_50_and_cross_ws_guards() {
    let (_dir, store) = open_fixture();
    let now = 50_000_000_i64;

    // Cross-workspace foreign keys are rejected with NotFound.
    let mut bad_proj = base_req("Foreign project", ProposalSourceKind::Manual);
    bad_proj.project_id = Some(ProjectId::from("proj-other"));
    assert!(matches!(
        store.write(|w| proposals::ingest_proposal(w, "default", "owner", &bad_proj, now)),
        Err(StoreError::NotFound(_))
    ));
    let mut bad_party = base_req("Foreign party", ProposalSourceKind::Manual);
    bad_party.proposer_party_id = Some(PartyId::from("party-other"));
    assert!(matches!(
        store.write(|w| proposals::ingest_proposal(w, "default", "owner", &bad_party, now)),
        Err(StoreError::NotFound(_))
    ));
    let mut bad_item = base_req("Foreign item", ProposalSourceKind::Manual);
    bad_item.related_item_id = Some(steve_types::ItemId::from("OT-1"));
    assert!(matches!(
        store.write(|w| proposals::ingest_proposal(w, "default", "owner", &bad_item, now)),
        Err(StoreError::NotFound(_))
    ));

    // Set weekly auto cap to MIN (5); manual creates must NOT consume auto cap.
    let (settings, settings_audit) = store
        .write(|w| {
            proposals::update_settings(
                w,
                "default",
                "owner",
                &UpdateProposalSettingsRequest {
                    weekly_cap_mode: ProposalWeeklyCapMode::Limit,
                    weekly_cap_limit: MIN_WEEKLY_AUTO_CAP,
                    weekly_digest_enabled: true,
                    auto_archive_days: None,
                    repetition_wake_threshold: None,
                    expected_revision: Some(0),
                },
                now,
            )
        })
        .unwrap();
    let settings_audit_id = settings_audit.unwrap().id;
    for i in 0..8 {
        let manual = base_req(&format!("Manual note {i}"), ProposalSourceKind::Manual);
        let res = store
            .write(|w| proposals::ingest_proposal(w, "default", "owner", &manual, now + i))
            .unwrap();
        assert_eq!(res.outcome, ProposalIngestOutcome::CreatedResting);
        assert_eq!(res.audit.action, ProposalAuditAction::Recorded);
    }
    let after_manual = store
        .read(|r| proposals::list_proposals(r, "default", now + 10))
        .unwrap();
    assert_eq!(after_manual.weekly_auto_used, 0);

    // Insert 5 auto proposals -> all resting; 6th overflows to observing.
    let mut auto_ids = Vec::new();
    for i in 0..MIN_WEEKLY_AUTO_CAP {
        let mut auto = base_req(&format!("Auto idea {i}"), ProposalSourceKind::SteveFound);
        auto.is_auto = true;
        auto.project_id = Some(ProjectId::from("proj-a"));
        let res = store
            .write(|w| proposals::ingest_proposal(w, "default", "steve", &auto, now + 20 + i))
            .unwrap();
        assert_eq!(res.outcome, ProposalIngestOutcome::CreatedResting);
        assert_eq!(res.audit.action, ProposalAuditAction::AutoIngested);
        auto_ids.push(res.proposal.unwrap().id);
    }
    let mut overflow = base_req("Auto overflow", ProposalSourceKind::SteveFound);
    overflow.is_auto = true;
    let ov_res = store
        .write(|w| proposals::ingest_proposal(w, "default", "steve", &overflow, now + 30))
        .unwrap();
    assert_eq!(ov_res.outcome, ProposalIngestOutcome::CreatedObserving);

    // P1-2: Clearing project_id / wake_at / wake_condition_label via Some(None), and wake_kind=None ignores stale wake_at.
    let p_target = auto_ids[0].clone();
    let with_stale_wake = store
        .write(|w| {
            proposals::update_proposal(
                w,
                "default",
                p_target.as_str(),
                &UpdateProposalRequest {
                    wake_kind: Some(ProposalWakeKind::None),
                    wake_at: Some(Some(now - 1000)),
                    wake_condition_label: Some(Some("stale".into())),
                    ..Default::default()
                },
                now + 31,
            )
        })
        .unwrap();
    assert!(
        !with_stale_wake.attention_due,
        "wake_kind=None must not wake from stale wake_at"
    );
    let cleared = store
        .write(|w| {
            proposals::update_proposal(
                w,
                "default",
                p_target.as_str(),
                &UpdateProposalRequest {
                    project_id: Some(None),
                    wake_at: Some(None),
                    wake_condition_label: Some(None),
                    ..Default::default()
                },
                now + 32,
            )
        })
        .unwrap();
    assert!(cleared.project_id.is_none());
    assert!(cleared.wake_at.is_none());
    assert_eq!(cleared.wake_condition_label, "");

    // P1-1: duplicate IDs in validate_same_project_proposals rejected.
    assert!(matches!(
        store.read(|r| proposals::validate_same_project_proposals(
            r,
            "default",
            &[auto_ids[1].clone(), auto_ids[1].clone()],
            now + 33
        )),
        Err(StoreError::Rejected(_))
    ));

    // P1-3: State machine transition guards.
    let p_start = auto_ids[1].clone();
    let p_merge_src = auto_ids[2].clone();
    let p_merge_dst = auto_ids[3].clone();
    store
        .write(|w| {
            proposals::mark_started_single(
                w,
                "default",
                "owner",
                p_start.as_str(),
                "ST-12",
                ProposalStartedMode::Single,
                now + 34,
            )
        })
        .unwrap();
    assert!(matches!(
        store.write(|w| proposals::restore_proposal(
            w,
            "default",
            "owner",
            p_start.as_str(),
            now + 35
        )),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.write(|w| proposals::dismiss_proposal(
            w,
            "default",
            "owner",
            p_start.as_str(),
            "nope",
            now + 35
        )),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.write(|w| proposals::snooze_proposal(w, "default", p_start.as_str(), None, now + 35)),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.write(|w| proposals::return_from_parent(
            w,
            "default",
            "owner",
            p_start.as_str(),
            Some("ST-10"),
            "wrong parent",
            now + 35
        )),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.write(|w| proposals::return_from_parent(
            w,
            "default",
            "owner",
            p_merge_dst.as_str(),
            Some("ST-12"),
            "not started",
            now + 35
        )),
        Err(StoreError::Conflict(_))
    ));
    let merged = store
        .write(|w| {
            proposals::merge_into(
                w,
                "default",
                "owner",
                p_merge_src.as_str(),
                p_merge_dst.as_str(),
                "dup",
                now + 36,
            )
        })
        .unwrap();
    assert_eq!(merged.occurrences, 2);
    // Re-merging already-merged row or merging dst back into merged src rejected.
    assert!(matches!(
        store.write(|w| proposals::merge_into(
            w,
            "default",
            "owner",
            p_merge_src.as_str(),
            p_merge_dst.as_str(),
            "again",
            now + 37
        )),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.write(|w| proposals::merge_into(
            w,
            "default",
            "owner",
            p_merge_dst.as_str(),
            p_merge_src.as_str(),
            "cycle",
            now + 37
        )),
        Err(StoreError::Conflict(_))
    ));

    // P1-9 & P2-8: mark_digest_sent keeps revision/updated_by stable; RestoreSettings keeps last_digest_sent_at.
    store
        .write(|w| proposals::mark_digest_sent(w, "default", now + 40))
        .unwrap();
    let after_digest = store
        .read(|r| proposals::get_settings(r, "default"))
        .unwrap();
    assert_eq!(after_digest.revision, settings.revision);
    assert_eq!(after_digest.updated_by, "owner");
    assert_eq!(after_digest.last_digest_sent_at, Some(now + 40));

    // P1-4: Undo an audit entry older than the latest 50 audit entries.
    for i in 0..55 {
        let extra = base_req(&format!("Filler entry {i}"), ProposalSourceKind::Manual);
        store
            .write(|w| proposals::ingest_proposal(w, "default", "owner", &extra, now + 100 + i))
            .unwrap();
    }
    let undone = store
        .write(|w| proposals::undo_audit(w, "default", "owner", &settings_audit_id, now + 200))
        .unwrap();
    assert_eq!(undone.id, settings_audit_id);
    assert!(undone.undone_at.is_some());
    let after_undo = store
        .read(|r| proposals::get_settings(r, "default"))
        .unwrap();
    assert_eq!(after_undo.last_digest_sent_at, Some(now + 40));

    // P1-A: double-undo returns Conflict.
    assert!(matches!(
        store.write(|w| proposals::undo_audit(
            w,
            "default",
            "owner",
            &settings_audit_id,
            now + 201
        )),
        Err(StoreError::Conflict(_))
    ));

    // P1-A: pulling an observing proposal twice returns Conflict on the second call,
    // and failed undo_audit(PullObserving) rolls back its undone_at claim.
    let ov_prop = ov_res.proposal.unwrap();
    let ov_audit_id = ov_res.audit.id;
    let pulled = store
        .write(|w| {
            proposals::pull_from_observing(w, "default", "owner", ov_prop.id.as_str(), now + 202)
        })
        .unwrap();
    assert_eq!(pulled.status, ProposalStatus::Resting);
    assert!(matches!(
        store.write(|w| proposals::pull_from_observing(
            w,
            "default",
            "owner",
            ov_prop.id.as_str(),
            now + 203
        )),
        Err(StoreError::Conflict(_))
    ));
    assert!(matches!(
        store.write(|w| proposals::undo_audit(w, "default", "owner", &ov_audit_id, now + 204)),
        Err(StoreError::Conflict(_))
    ));
    let ov_audit_after = store
        .read(|r| proposals::list_audit_logs(r, "default", 200))
        .unwrap()
        .into_iter()
        .find(|a| a.id == ov_audit_id)
        .unwrap();
    assert!(
        ov_audit_after.undone_at.is_none(),
        "failed undo_audit must roll back undone_at claim"
    );

    // P2-1: stale expected_revision returns Conflict under CAS.
    assert!(matches!(
        store.write(|w| proposals::update_settings(
            w,
            "default",
            "owner",
            &UpdateProposalSettingsRequest {
                weekly_cap_mode: ProposalWeeklyCapMode::Limit,
                weekly_cap_limit: 20,
                weekly_digest_enabled: true,
                auto_archive_days: None,
                repetition_wake_threshold: None,
                expected_revision: Some(after_undo.revision - 1),
            },
            now + 205,
        )),
        Err(StoreError::Conflict(_))
    ));

    // P2-2: remove_draft_annotations handles empty and >SQL_IN_CHUNK_SIZE batches returning 0 when absent.
    let empty_removed = store
        .write(|w| proposals::remove_draft_annotations(w, "default", "ST-12", &[]))
        .unwrap();
    assert_eq!(empty_removed, 0);
    let many_missing: Vec<String> = (0..205).map(|i| format!("ann_missing_{i}")).collect();
    let chunked_removed = store
        .write(|w| proposals::remove_draft_annotations(w, "default", "ST-12", &many_missing))
        .unwrap();
    assert_eq!(chunked_removed, 0);
}
