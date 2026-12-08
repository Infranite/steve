use rusqlite::Connection;
use steve_store::{NoPublisher, Store, db};
use steve_types::{
    CreateProposalRequest, ProposalIngestOutcome, ProposalSourceKind, ProposalStatus,
    ProposalWeeklyCapMode, UpdateProposalSettingsRequest,
};

const WS: &str = steve_store::WS;

#[test]
fn migration_193_creates_proposal_pool_tables_and_round_trips() {
    let idx = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE proposals ("))
        .expect("proposal pool migration registered");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");

    {
        db::testkit::migrate_to(&path, idx).unwrap();
        let c = Connection::open(&path).unwrap();
        c.execute(
            "INSERT INTO workspaces(id, name, created) VALUES (?1, 'W', 1)",
            [WS],
        )
        .unwrap();
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    let now = 1_700_000_000_000_i64;

    let res = store
        .write(|w| {
            steve_store::proposals::ingest_proposal(
                w,
                WS,
                "owner",
                &CreateProposalRequest {
                    title: "Upgrade smoke proposal".into(),
                    source_kind: ProposalSourceKind::Manual,
                    source_quote: "quote".into(),
                    source_link: "#/".into(),
                    source_thread_key: None,
                    source_external_ref: None,
                    project_id: None,
                    project_assign_mode: None,
                    tags: vec!["ops".into()],
                    suggested_tag: None,
                    proposer_party_id: None,
                    proposer_name: "Alex".into(),
                    beneficiary_party_id: None,
                    beneficiary_name: String::new(),
                    owner_party_id: None,
                    owner_name: "Steve".into(),
                    conclusion: String::new(),
                    known_context: String::new(),
                    options: Vec::new(),
                    recommendation: String::new(),
                    why_parked: "later".into(),
                    capability_kind: None,
                    capability_hint: String::new(),
                    capability_connect_target: None,
                    wake_kind: None,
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
                },
                now,
            )
        })
        .unwrap();
    assert_eq!(res.outcome, ProposalIngestOutcome::CreatedResting);
    let pid = res.proposal.expect("created proposal").id;

    let listed = store
        .read(|r| steve_store::proposals::list_proposals(r, WS, now))
        .unwrap();
    assert_eq!(listed.resting.len(), 1);
    assert_eq!(listed.resting[0].id, pid);

    let (settings, _) = store
        .write(|w| {
            steve_store::proposals::update_settings(
                w,
                WS,
                "owner",
                &UpdateProposalSettingsRequest {
                    weekly_cap_mode: ProposalWeeklyCapMode::Unlimited,
                    weekly_cap_limit: 35,
                    weekly_digest_enabled: false,
                    auto_archive_days: None,
                    repetition_wake_threshold: None,
                    expected_revision: Some(0),
                },
                now + 1,
            )
        })
        .unwrap();
    assert_eq!(settings.weekly_cap_mode, ProposalWeeklyCapMode::Unlimited);

    let dismissed = store
        .write(|w| {
            steve_store::proposals::dismiss_proposal(w, WS, "owner", pid.as_str(), "done", now + 2)
        })
        .unwrap();
    assert_eq!(dismissed.status, ProposalStatus::Dismissed);
}
