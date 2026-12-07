//! Query-count scaling, zero-bot short-circuit, used_by ordering/filtering parity,
//! and repeated unchanged member-sync event suppression contracts for `/api/personas`.

#[path = "support/digest_env.rs"]
mod digest_env;

use std::sync::Arc;

use digest_env::TestEnv;
use steve_channel_api::{
    ChannelDriver, EventId, ExternalBoundary, InboundEnvelope, InboundEvent, MemberRole,
    PrincipalRef, RemoteSpaceId, SpaceChangeKind, SpaceKind as V2SpaceKind, SpaceMember,
    SpaceMetadata, SpaceUpdatedEvent, TimestampMs,
};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_GROUP_SPACE, DEFAULT_OWNER_ID, DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::{Channels, bindings, inbound_v2, personas};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::base::Viewer;
use steve_store::testkit::channels::seed::personas_perf::{
    BotEdgeCase, ScaledWorkspaceOpts, seed_bot_edge_workspace, seed_owner_call_attrs,
    seed_parity_workspace, seed_scaled_workspace,
};
use steve_store::testkit::count_read_queries;
use steve_store::{BusEvent, NoPublisher, Store};
use steve_types::{ChannelsEvent, DomainEvent};
use tempfile::TempDir;

/// Fixed-space-count row drift ceiling when scaling total workspace accounts from 50 to 1,200.
const MAX_ACCOUNT_SCALE_ROW_DRIFT: usize = 200;
/// Defensive ceiling on serialized payload bytes for one default persona when zero bots exist;
/// exact space-count invariance is asserted directly against the 4-space fixture.
const MAX_ZERO_BOT_DEFAULT_PERSONA_BYTES: usize = 1024;

struct ScaledWorkspace {
    _dir: TempDir,
    store: Store,
    viewer: Viewer,
}

fn open_scaled(opts: ScaledWorkspaceOpts) -> ScaledWorkspace {
    let dir = tempfile::tempdir().expect("tmp");
    let store = Store::open(dir.path().join("scaled.db"), NoPublisher).expect("open store");
    seed_scaled_workspace(&store, opts).expect("seed scaled");
    ScaledWorkspace {
        _dir: dir,
        store,
        viewer: Viewer::bare(WS, "usr_owner_default"),
    }
}

#[test]
fn personas_list_out_and_used_by_stay_constant_query_count_and_bound_rows() {
    let small = open_scaled(ScaledWorkspaceOpts {
        account_count: 50,
        active_spaces: 10,
        inactive_spaces: 5,
        extra_personas: 0,
        with_bots: true,
    });
    let large = open_scaled(ScaledWorkspaceOpts {
        account_count: 1_200,
        active_spaces: 10,
        inactive_spaces: 5,
        extra_personas: 0,
        with_bots: true,
    });

    let many = open_scaled(ScaledWorkspaceOpts {
        account_count: 1_200,
        active_spaces: 40,
        inactive_spaces: 20,
        extra_personas: 0,
        with_bots: true,
    });
    let many_inactive = open_scaled(ScaledWorkspaceOpts {
        account_count: 50,
        active_spaces: 10,
        inactive_spaces: 200,
        extra_personas: 0,
        with_bots: true,
    });

    let (small_out, small_counts) = count_read_queries(|| {
        small
            .store
            .read(|r| personas::list_out(r, &small.viewer))
            .expect("small list_out")
    });
    let (large_out, large_counts) = count_read_queries(|| {
        large
            .store
            .read(|r| personas::list_out(r, &large.viewer))
            .expect("large list_out")
    });
    let (many_out, many_counts) = count_read_queries(|| {
        many.store
            .read(|r| personas::list_out(r, &many.viewer))
            .expect("many spaces list_out")
    });
    let (many_inactive_out, many_inactive_counts) = count_read_queries(|| {
        many_inactive
            .store
            .read(|r| personas::list_out(r, &many_inactive.viewer))
            .expect("many inactive spaces list_out")
    });
    assert_eq!(small_out.len(), 3);
    assert_eq!(large_out.len(), 3);
    assert_eq!(many_out.len(), 3);
    assert_eq!(many_inactive_out.len(), 3);
    assert_eq!(
        small_counts.statements, large_counts.statements,
        "list_out statement count must stay O(1) w.r.t. account count at fixed active space count (small={small_counts:?}, large={large_counts:?})"
    );
    assert_eq!(
        small_counts.statements, many_counts.statements,
        "list_out statement count must stay O(1) w.r.t. active/inactive space count (small={small_counts:?}, many={many_counts:?})"
    );
    assert_eq!(
        small_counts.statements, many_inactive_counts.statements,
        "list_out statement count must stay O(1) w.r.t. inactive spaces (small={small_counts:?}, many_inactive={many_inactive_counts:?})"
    );
    assert_eq!(
        small_counts.rows, many_inactive_counts.rows,
        "list_out must filter out inactive spaces in SQL so rows stay equal as inactive spaces scale (small={small_counts:?}, many_inactive={many_inactive_counts:?})"
    );
    assert!(
        large_counts.rows <= small_counts.rows + MAX_ACCOUNT_SCALE_ROW_DRIFT,
        "rows visited must not scan all 1,200 accounts at fixed active space count (small={small_counts:?}, large={large_counts:?})"
    );

    let p_row = large
        .store
        .read(|r| personas::default_persona(r, WS))
        .expect("default")
        .unwrap();
    let (_, small_single) = count_read_queries(|| {
        small
            .store
            .read(|r| bindings::used_by(r, &small.viewer, &p_row))
            .expect("small used_by")
    });
    let (_, large_single) = count_read_queries(|| {
        large
            .store
            .read(|r| bindings::used_by(r, &large.viewer, &p_row))
            .expect("large used_by")
    });
    let (_, many_single) = count_read_queries(|| {
        many.store
            .read(|r| bindings::used_by(r, &many.viewer, &p_row))
            .expect("many spaces used_by")
    });
    let (_, many_inactive_single) = count_read_queries(|| {
        many_inactive
            .store
            .read(|r| bindings::used_by(r, &many_inactive.viewer, &p_row))
            .expect("many inactive spaces used_by")
    });
    assert_eq!(
        small_single.statements, large_single.statements,
        "used_by statement count must stay O(1) w.r.t. account count at fixed active space count (small={small_single:?}, large={large_single:?})"
    );
    assert_eq!(
        small_single.statements, many_single.statements,
        "used_by statement count must stay O(1) w.r.t. active/inactive space count (small={small_single:?}, many={many_single:?})"
    );
    assert_eq!(
        small_single.statements, many_inactive_single.statements,
        "used_by statement count must stay O(1) w.r.t. inactive spaces (small={small_single:?}, many_inactive={many_inactive_single:?})"
    );
    assert_eq!(
        small_single.rows, many_inactive_single.rows,
        "used_by must filter out inactive spaces in SQL so rows stay equal as inactive spaces scale (small={small_single:?}, many_inactive={many_inactive_single:?})"
    );
    assert!(
        large_single.rows <= small_single.rows + MAX_ACCOUNT_SCALE_ROW_DRIFT,
        "used_by rows visited must not scan 1,200 accounts (small={small_single:?}, large={large_single:?})"
    );
}

#[test]
fn personas_list_out_loads_owner_profile_once_and_preserves_call_ext_scope() {
    let one_ws = open_scaled(ScaledWorkspaceOpts {
        account_count: 20,
        active_spaces: 4,
        inactive_spaces: 0,
        extra_personas: 0,
        with_bots: true,
    });
    let six_ws = open_scaled(ScaledWorkspaceOpts {
        account_count: 20,
        active_spaces: 4,
        inactive_spaces: 0,
        extra_personas: 5,
        with_bots: true,
    });
    for w in [&one_ws, &six_ws] {
        seed_owner_call_attrs(&w.store).expect("owner call attrs");
    }

    let (one_res, one_counts) = count_read_queries(|| {
        one_ws
            .store
            .read(|r| personas::list_out(r, &one_ws.viewer))
            .expect("3 personas")
    });
    let (six_res, six_counts) = count_read_queries(|| {
        six_ws
            .store
            .read(|r| personas::list_out(r, &six_ws.viewer))
            .expect("8 personas")
    });
    assert_eq!(one_res.len(), 3);
    assert_eq!(six_res.len(), 8);
    assert_eq!(
        one_counts.statements, six_counts.statements,
        "list_out must execute the same number of SQL queries regardless of persona count (3 vs 8): one={one_counts:?}, six={six_counts:?}"
    );

    let steve = six_res.iter().find(|p| p.id == "per_default").unwrap();
    let oncall = six_res.iter().find(|p| p.id == "per_oncall").unwrap();
    assert!(
        steve.intro_preview.contains("归 Base Owner 管理"),
        "expected Base Owner in {}",
        steve.intro_preview
    );
    assert!(
        oncall.intro_preview.contains("归 Oncall Boss 管理"),
        "expected per-persona call_ext_scope override Oncall Boss in {}",
        oncall.intro_preview
    );
}

#[test]
fn personas_zero_bot_skips_spaces() {
    let four = open_scaled(ScaledWorkspaceOpts {
        account_count: 100,
        active_spaces: 4,
        inactive_spaces: 0,
        extra_personas: 0,
        with_bots: false,
    });
    let wide = open_scaled(ScaledWorkspaceOpts {
        account_count: 100,
        active_spaces: 64,
        inactive_spaces: 32,
        extra_personas: 0,
        with_bots: false,
    });

    let (four_out, four_counts) = count_read_queries(|| {
        personas::list_for_api(&four.store, &four.viewer, 1_765_000_000_000).expect("four")
    });
    let (wide_out, wide_counts) = count_read_queries(|| {
        personas::list_for_api(&wide.store, &wide.viewer, 1_765_000_000_000).expect("wide")
    });
    assert_eq!(four_out.len(), 1);
    assert_eq!(wide_out.len(), 1);
    assert!(four_out[0].used_by.accounts.is_empty());
    assert!(four_out[0].used_by.spaces.is_empty());
    let four_bytes = serde_json::to_vec(&four_out).expect("serialize four personas");
    let wide_bytes = serde_json::to_vec(&wide_out).expect("serialize wide personas");
    assert_eq!(
        wide_bytes.len(),
        four_bytes.len(),
        "0-bot persona payload size must stay invariant across space counts"
    );
    assert!(
        wide_bytes.len() <= MAX_ZERO_BOT_DEFAULT_PERSONA_BYTES,
        "expected compact payload (<= {MAX_ZERO_BOT_DEFAULT_PERSONA_BYTES}B) for 1 default persona with 0 bots, got {} bytes",
        wide_bytes.len()
    );
    assert_eq!(
        four_counts.statements, wide_counts.statements,
        "0-bot list_for_api must skip space scans completely (four={four_counts:?}, wide={wide_counts:?})"
    );
    assert_eq!(
        four_counts.rows, wide_counts.rows,
        "0-bot list_for_api must visit identical rows regardless of space count (four={four_counts:?}, wide={wide_counts:?})"
    );

    let p_row = wide
        .store
        .read(|r| personas::default_persona(r, WS))
        .expect("default")
        .unwrap();
    let (_, single_four) = count_read_queries(|| {
        four.store
            .read(|r| bindings::used_by(r, &four.viewer, &p_row))
            .expect("used_by four")
    });
    let (_, single_wide) = count_read_queries(|| {
        wide.store
            .read(|r| bindings::used_by(r, &wide.viewer, &p_row))
            .expect("used_by wide")
    });
    assert_eq!(
        single_four, single_wide,
        "0-bot used_by must short-circuit without scanning spaces"
    );
}

#[test]
fn used_by_all_and_used_by_exact_parity() {
    let dir = tempfile::tempdir().expect("tmp");
    let store = Store::open(dir.path().join("parity.db"), NoPublisher).expect("open");
    seed_parity_workspace(&store).expect("seed parity");

    for viewer in [
        Viewer::bare(WS, "usr_owner_default"),
        Viewer::bare(WS, "svc:test"),
    ] {
        let rows = store.read(|r| personas::list(r, WS)).unwrap();
        let all = store
            .read(|r| bindings::used_by_all(r, &viewer, &rows))
            .unwrap();
        for row in &rows {
            let single = store.read(|r| bindings::used_by(r, &viewer, row)).unwrap();
            assert_eq!(
                all.get(&row.id).unwrap(),
                &single,
                "viewer={viewer:?}, persona={}",
                row.id
            );
        }

        let def_used = all.get("p_def").unwrap();
        assert_eq!(def_used.accounts.len(), 2);
        let ops_used = all.get("p_ops").unwrap();
        if viewer.is_service() {
            assert_eq!(ops_used.accounts.len(), 0);
        } else {
            assert_eq!(ops_used.accounts.len(), 1);
            assert_eq!(ops_used.accounts[0].name, "b2");
        }
        let ops_space_ids: Vec<&str> = ops_used.spaces.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ops_space_ids,
            vec!["sp_manual", "sp_auto_bot", "sp_override"]
        );
        assert_eq!(
            ops_used.spaces.iter().map(|s| s.own).collect::<Vec<_>>(),
            vec![false, false, true]
        );
        assert_eq!(
            def_used
                .spaces
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["sp_stale_del"]
        );
        assert!(!def_used.spaces[0].own);
    }
}

#[tokio::test]
async fn repeated_unchanged_v2_member_sync_emits_no_space_events() {
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    let fake = Arc::new(FakeChannel::new());
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(fake.clone())
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow))
        .adapter(fake)
        .build();
    let (con, _) = FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("conn");

    let count_space_events = |evs: Vec<BusEvent>| -> usize {
        evs.into_iter()
            .filter(|e| {
                matches!(
                    e,
                    BusEvent::Domain(DomainEvent::Channels(ChannelsEvent::Space { .. }))
                )
            })
            .count()
    };

    for (complete, space_ext) in [(false, DEFAULT_GROUP_SPACE), (true, "oc_complete_group")] {
        let meta = SpaceMetadata {
            space_id: RemoteSpaceId::from(space_ext),
            kind: V2SpaceKind::Group,
            name: format!("Group {complete}"),
            topic: None,
            avatar_url: None,
            avatar_asset_id: None,
            member_count: Some(2),
            human_member_count: Some(2),
            bot_member_count: Some(0),
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: None,
            archived: false,
            native_url: None,
        };
        let members = vec![
            SpaceMember {
                principal: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                role: MemberRole::Owner,
                joined_at: None,
            },
            SpaceMember {
                principal: PrincipalRef::human(DEFAULT_PEER_ID, "Peer"),
                role: MemberRole::Member,
                joined_at: None,
            },
        ];
        let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
        driver.upsert_space(meta, members, complete);
        let hello = driver.hello().await.unwrap();
        ch.drivers().register(con.clone(), driver, hello);

        env.store()
            .write(|w| {
                steve_store::channel_spaces::registration::create(
                    w,
                    &steve_store::channel_spaces::registration::Space {
                        ws: WS,
                        system: FakeChannel::SYSTEM,
                        connection: &con,
                        kind: "group",
                        external: space_ext,
                        name: &format!("Group {complete}"),
                        member_count: 2,
                        bot_count: Some(0),
                        membership_verified_conn: None,
                        has_external: false,
                        disclosure: "internal",
                        participation_mode: steve_types::ParticipationMode::Active,
                        platform: Some("example"),
                        now: ch.now(),
                    },
                )
            })
            .unwrap();

        let _ = ch.sync_space_members_v2(WS, &con, space_ext).await.unwrap();
        assert!(count_space_events(env.take_events()) >= 1);

        let _ = ch.sync_space_members_v2(WS, &con, space_ext).await.unwrap();
        let second_spaces = count_space_events(env.take_events());
        assert_eq!(
            second_spaces, 0,
            "second unchanged member sync (complete={complete}) must emit 0 Space events, got {second_spaces}"
        );
    }
}

#[tokio::test]
async fn v2_member_sync_emits_space_on_rename_only_and_member_swap() {
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    let fake = Arc::new(FakeChannel::new());
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(fake.clone())
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow))
        .adapter(fake)
        .build();
    let (con, _) = FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("conn");

    let space_event_kinds = |evs: Vec<BusEvent>| -> Vec<steve_types::SpaceEventKind> {
        evs.into_iter()
            .filter_map(|e| match e {
                BusEvent::Domain(DomainEvent::Channels(ChannelsEvent::Space { kind, .. })) => {
                    Some(kind)
                }
                _ => None,
            })
            .collect()
    };

    let meta_named = |name: &str| SpaceMetadata {
        space_id: RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        kind: V2SpaceKind::Group,
        name: name.to_string(),
        topic: None,
        avatar_url: None,
        avatar_asset_id: None,
        member_count: Some(2),
        human_member_count: Some(2),
        bot_member_count: Some(0),
        external_boundary: ExternalBoundary::InternalOnly,
        shared_space_key: None,
        archived: false,
        native_url: None,
    };
    let initial_members = vec![
        SpaceMember {
            principal: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            role: MemberRole::Owner,
            joined_at: None,
        },
        SpaceMember {
            principal: PrincipalRef::human(DEFAULT_PEER_ID, "Peer One"),
            role: MemberRole::Member,
            joined_at: None,
        },
    ];
    let swapped_members = vec![
        SpaceMember {
            principal: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
            role: MemberRole::Owner,
            joined_at: None,
        },
        SpaceMember {
            principal: PrincipalRef::human("ou_peer_swapped", "Peer Two"),
            role: MemberRole::Member,
            joined_at: None,
        },
    ];

    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::FullBot));
    driver.upsert_space(meta_named("Before"), initial_members.clone(), true);
    let hello = driver.hello().await.unwrap();
    ch.drivers().register(con.clone(), driver.clone(), hello);

    env.store()
        .write(|w| {
            steve_store::channel_spaces::registration::create(
                w,
                &steve_store::channel_spaces::registration::Space {
                    ws: WS,
                    system: FakeChannel::SYSTEM,
                    connection: &con,
                    kind: "group",
                    external: DEFAULT_GROUP_SPACE,
                    name: "Before",
                    member_count: 2,
                    bot_count: Some(0),
                    membership_verified_conn: None,
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now: ch.now(),
                },
            )
        })
        .unwrap();

    let _ = ch
        .sync_space_members_v2(WS, &con, DEFAULT_GROUP_SPACE)
        .await
        .unwrap();
    assert!(!space_event_kinds(env.take_events()).is_empty());

    // 1. Rename only (same roster, same counts/boundary, different space name): MUST emit 1 Config Space event.
    driver.upsert_space(meta_named("After"), initial_members.clone(), true);
    let _ = ch
        .sync_space_members_v2(WS, &con, DEFAULT_GROUP_SPACE)
        .await
        .unwrap();
    let rename_kinds = space_event_kinds(env.take_events());
    let persisted_name = env
        .store()
        .read(|r| steve_store::channel_spaces::rows::list(r, WS, None, None))
        .unwrap()
        .into_iter()
        .find(|s| s.external_id == DEFAULT_GROUP_SPACE)
        .map(|s| s.name);
    assert_eq!(persisted_name.as_deref(), Some("After"));
    assert_eq!(
        rename_kinds,
        vec![steve_types::SpaceEventKind::Config],
        "rename-only member sync must emit 1 Config Space event, got {rename_kinds:?}"
    );

    // Unchanged repeat emits 0 Space events.
    let _ = ch
        .sync_space_members_v2(WS, &con, DEFAULT_GROUP_SPACE)
        .await
        .unwrap();
    assert!(space_event_kinds(env.take_events()).is_empty());

    // 2. Member swap (same count/boundary/name "After", different member): MUST emit 1 Data Space event.
    driver.upsert_space(meta_named("After"), swapped_members, true);
    let _ = ch
        .sync_space_members_v2(WS, &con, DEFAULT_GROUP_SPACE)
        .await
        .unwrap();
    let swap_kinds = space_event_kinds(env.take_events());
    assert_eq!(
        swap_kinds,
        vec![steve_types::SpaceEventKind::Data],
        "member-swap sync with identical counts and name must emit 1 Data Space event, got {swap_kinds:?}"
    );
}

#[tokio::test]
async fn v2_space_updated_emits_space_on_rename_and_unarchive_without_member_list() {
    let core = Arc::new(FakeCore::default());
    let flow_setup = FlowSetup::new(core);
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
    });
    let keys = tempfile::tempdir().expect("tmp");
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
    );
    let fake = Arc::new(FakeChannel::new());
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(fake.clone())
    .build();
    let flow = flow_setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow))
        .adapter(fake)
        .build();
    let (con, _) = FakeChannel::seed_connection(env.store(), &caller(WS, ME), None).expect("conn");

    let space_event_kinds = |evs: Vec<BusEvent>| -> Vec<steve_types::SpaceEventKind> {
        evs.into_iter()
            .filter_map(|e| match e {
                BusEvent::Domain(DomainEvent::Channels(ChannelsEvent::Space { kind, .. })) => {
                    Some(kind)
                }
                _ => None,
            })
            .collect()
    };

    let meta_with = |name: &str, boundary: ExternalBoundary| SpaceMetadata {
        space_id: RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        kind: V2SpaceKind::Group,
        name: name.to_string(),
        topic: None,
        avatar_url: None,
        avatar_asset_id: None,
        member_count: Some(2),
        human_member_count: None,
        bot_member_count: Some(0),
        external_boundary: boundary,
        shared_space_key: None,
        archived: false,
        native_url: None,
    };

    // Fake adapter without member-listing capability (`DegradedScope` -> `audience` Unavailable).
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DegradedScope));
    driver.upsert_space(
        meta_with("Before", ExternalBoundary::Unknown),
        Vec::new(),
        false,
    );
    let hello = driver.hello().await.unwrap();
    ch.drivers().register(con.clone(), driver.clone(), hello);
    let bound = ch.drivers().get(&con).expect("bound driver");

    env.store()
        .write(|w| {
            steve_store::channel_spaces::registration::create(
                w,
                &steve_store::channel_spaces::registration::Space {
                    ws: WS,
                    system: FakeChannel::SYSTEM,
                    connection: &con,
                    kind: "group",
                    external: DEFAULT_GROUP_SPACE,
                    name: "Before",
                    member_count: 2,
                    bot_count: Some(0),
                    membership_verified_conn: None,
                    has_external: false,
                    disclosure: "internal",
                    participation_mode: steve_types::ParticipationMode::Active,
                    platform: Some("example"),
                    now: ch.now(),
                },
            )
        })
        .unwrap();
    let space_id = env
        .store()
        .read(|r| steve_store::channel_spaces::rows::list(r, WS, None, None))
        .unwrap()
        .into_iter()
        .find(|s| s.external_id == DEFAULT_GROUP_SPACE)
        .expect("seeded group space")
        .id;
    let _ = env.take_events();

    let mut seq = 0i64;
    let send_update = |change: SpaceChangeKind, metadata: Option<SpaceMetadata>, seq: &mut i64| {
        *seq += 1;
        let ev_id = format!("ev_space_upd_{}", *seq);
        let ts = TimestampMs::new(ch.now() + *seq);
        let bound = bound.clone();
        let ch = ch.clone();
        async move {
            inbound_v2::handle_envelope(
                &ch,
                WS,
                &bound,
                InboundEnvelope {
                    event_id: EventId::new(ev_id),
                    cursor: None,
                    occurred_at: ts,
                    time_precision_ms: 1,
                    received_at: ts,
                    payload: InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                        space_id: RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
                        change,
                        metadata,
                    }),
                },
            )
            .await
            .unwrap()
        }
    };

    // Prime v2 metadata columns to steady state before testing pure rename & unarchive events.
    send_update(
        SpaceChangeKind::MetadataChanged,
        Some(meta_with("Before", ExternalBoundary::Unknown)),
        &mut seq,
    )
    .await;
    let _ = env.take_events();

    // a. MetadataChanged renaming "Before" -> "After" without member listing must emit 1 Config Space.
    send_update(
        SpaceChangeKind::MetadataChanged,
        Some(meta_with("After", ExternalBoundary::Unknown)),
        &mut seq,
    )
    .await;
    let rename_kinds = space_event_kinds(env.take_events());
    let row_after = env
        .store()
        .read(|r| steve_store::channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .expect("space row");
    assert_eq!(row_after.name, "After");
    assert_eq!(
        rename_kinds,
        vec![steve_types::SpaceEventKind::Config],
        "MetadataChanged rename without member listing must emit 1 Config Space event, got {rename_kinds:?}"
    );

    // b. Identical MetadataChanged push with new event_id must emit 0 Space events.
    send_update(
        SpaceChangeKind::MetadataChanged,
        Some(meta_with("After", ExternalBoundary::Unknown)),
        &mut seq,
    )
    .await;
    assert!(
        space_event_kinds(env.take_events()).is_empty(),
        "unchanged MetadataChanged repeat must emit 0 Space events"
    );

    // c. Unarchived with identical metadata must restore active status and emit 1 Config Space event.
    env.store()
        .write(|w| {
            steve_store::channel_spaces::registration::set_state(
                w,
                &space_id,
                steve_store::channel_spaces::registration::State::Archived,
                ch.now(),
            )
        })
        .unwrap();
    let _ = env.take_events();
    send_update(
        SpaceChangeKind::Unarchived,
        Some(meta_with("After", ExternalBoundary::Unknown)),
        &mut seq,
    )
    .await;
    let unarchive_kinds = space_event_kinds(env.take_events());
    let row_unarchived = env
        .store()
        .read(|r| steve_store::channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .expect("space row");
    assert_eq!(row_unarchived.status, "active");
    assert_eq!(
        unarchive_kinds,
        vec![steve_types::SpaceEventKind::Config],
        "Unarchived with identical metadata must emit 1 Config Space event, got {unarchive_kinds:?}"
    );

    // d. Repeated Unarchived on an already-active space with identical metadata must emit 0 Space events.
    send_update(
        SpaceChangeKind::Unarchived,
        Some(meta_with("After", ExternalBoundary::Unknown)),
        &mut seq,
    )
    .await;
    assert!(
        space_event_kinds(env.take_events()).is_empty(),
        "unchanged Unarchived repeat must emit 0 Space events"
    );

    // e. Unarchived with metadata: None restores active status and emits 1 Config Space event; repeat emits 0.
    env.store()
        .write(|w| {
            steve_store::channel_spaces::registration::set_state(
                w,
                &space_id,
                steve_store::channel_spaces::registration::State::Archived,
                ch.now(),
            )
        })
        .unwrap();
    let _ = env.take_events();
    send_update(SpaceChangeKind::Unarchived, None, &mut seq).await;
    let none_unarchive_kinds = space_event_kinds(env.take_events());
    let row_none_unarchived = env
        .store()
        .read(|r| steve_store::channel_spaces::rows::get(r, &space_id))
        .unwrap()
        .expect("space row");
    assert_eq!(row_none_unarchived.status, "active");
    assert_eq!(
        none_unarchive_kinds,
        vec![steve_types::SpaceEventKind::Config],
        "Unarchived without metadata must emit 1 Config Space event, got {none_unarchive_kinds:?}"
    );
    send_update(SpaceChangeKind::Unarchived, None, &mut seq).await;
    assert!(
        space_event_kinds(env.take_events()).is_empty(),
        "repeated Unarchived without metadata on active space must emit 0 Space events"
    );

    // f. MetadataChanged changing both name and external_boundary must emit at most 1 Config Space event.
    send_update(
        SpaceChangeKind::MetadataChanged,
        Some(meta_with("Final", ExternalBoundary::HasExternal)),
        &mut seq,
    )
    .await;
    let combined_kinds = space_event_kinds(env.take_events());
    assert_eq!(
        combined_kinds,
        vec![steve_types::SpaceEventKind::Config],
        "MetadataChanged updating both name and v2 metadata must emit 1 Config Space event, got {combined_kinds:?}"
    );

    // g. AvatarChanged without rename emits Data; Renamed emits Config.
    let mut avatar_only = meta_with("Final", ExternalBoundary::HasExternal);
    avatar_only.avatar_asset_id = Some("a.ext.group.01".into());
    send_update(SpaceChangeKind::AvatarChanged, Some(avatar_only), &mut seq).await;
    let avatar_kinds = space_event_kinds(env.take_events());
    assert_eq!(
        avatar_kinds,
        vec![steve_types::SpaceEventKind::Data],
        "avatar-only AvatarChanged must emit Data Space event, got {avatar_kinds:?}"
    );

    let mut renamed_with_avatar = meta_with("Final Renamed", ExternalBoundary::HasExternal);
    renamed_with_avatar.avatar_asset_id = Some("a.ext.group.02".into());
    send_update(
        SpaceChangeKind::Renamed,
        Some(renamed_with_avatar),
        &mut seq,
    )
    .await;
    let renamed_kinds = space_event_kinds(env.take_events());
    assert_eq!(
        renamed_kinds,
        vec![steve_types::SpaceEventKind::Config],
        "Renamed must emit Config Space event, got {renamed_kinds:?}"
    );
}

#[test]
fn used_by_matches_connection_account_for_revoked_and_unset_bot_connections() {
    for case in [
        BotEdgeCase::RevokedBotWithActiveSpace,
        BotEdgeCase::UnsetNonPersonalBotWithActiveSpace,
    ] {
        let dir = tempfile::tempdir().expect("tmp");
        let store = Store::open(dir.path().join("edge.db"), NoPublisher).expect("open");
        seed_bot_edge_workspace(&store, case).expect("seed edge");
        let viewer = Viewer::bare(WS, "usr_owner_default");
        let rows = store.read(|r| personas::list(r, WS)).expect("list");
        let single = store
            .read(|r| bindings::used_by(r, &viewer, &rows[0]))
            .expect("used_by");
        let all = store
            .read(|r| bindings::used_by_all(r, &viewer, &rows))
            .expect("used_by_all");
        assert_eq!(
            all.get(&rows[0].id).unwrap(),
            &single,
            "case={case:?}: used_by_all must equal used_by"
        );
        assert_eq!(
            single.spaces.len(),
            1,
            "case={case:?}: active space backed by bot connection must appear in used_by.spaces, got {single:?}"
        );
    }

    let four_dir = tempfile::tempdir().expect("tmp4");
    let four = Store::open(four_dir.path().join("four.db"), NoPublisher).expect("open");
    seed_bot_edge_workspace(
        &four,
        BotEdgeCase::PersonalOnlyWithUnrelatedNonChannelApp { active_spaces: 4 },
    )
    .expect("seed 4");

    let wide_dir = tempfile::tempdir().expect("tmp64");
    let wide = Store::open(wide_dir.path().join("wide.db"), NoPublisher).expect("open");
    seed_bot_edge_workspace(
        &wide,
        BotEdgeCase::PersonalOnlyWithUnrelatedNonChannelApp { active_spaces: 64 },
    )
    .expect("seed 64");

    let viewer = Viewer::bare(WS, "usr_owner_default");
    let (four_out, four_counts) = count_read_queries(|| {
        personas::list_for_api(&four, &viewer, 1_765_000_000_000).expect("four")
    });
    let (wide_out, wide_counts) = count_read_queries(|| {
        personas::list_for_api(&wide, &viewer, 1_765_000_000_000).expect("wide")
    });
    assert!(four_out[0].used_by.spaces.is_empty());
    assert!(wide_out[0].used_by.spaces.is_empty());
    assert_eq!(
        four_counts.statements, wide_counts.statements,
        "unrelated non-channel app connection must not disable 0-bot space short-circuit"
    );
    assert_eq!(
        four_counts.rows, wide_counts.rows,
        "unrelated non-channel app connection must keep 0-bot row count constant across space counts"
    );
}
