//! Query-count scaling, zero-bot short-circuit, used_by ordering/filtering parity,
//! and repeated unchanged member-sync event suppression contracts for `/api/personas`.

#[path = "support/digest_env.rs"]
mod digest_env;

use std::sync::Arc;

use digest_env::TestEnv;
use steve_channel_api::{
    ChannelDriver, ExternalBoundary, MemberRole, PrincipalRef, RemoteSpaceId,
    SpaceKind as V2SpaceKind, SpaceMember, SpaceMetadata,
};
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{
    CapabilityProfile, DEFAULT_GROUP_SPACE, DEFAULT_OWNER_ID, DEFAULT_PEER_ID, FakeChannelDriver,
};
use steve_channels::{Channels, bindings, personas};
use steve_flow::testkit::FakeCore;
use steve_flow::{FlowSetup, LinearExecutor};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::testkit::{ME, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::base::Viewer;
use steve_store::testkit::channels::seed::personas_perf::{
    ScaledWorkspaceOpts, seed_parity_workspace, seed_scaled_workspace,
};
use steve_store::testkit::count_read_queries;
use steve_store::{BusEvent, NoPublisher, Store};
use steve_types::{ChannelsEvent, DomainEvent};
use tempfile::TempDir;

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
    assert_eq!(small_out.len(), 3);
    assert_eq!(large_out.len(), 3);
    assert_eq!(
        small_counts.statements, large_counts.statements,
        "list_out statement count must stay O(1) w.r.t. account and space counts (small={small_counts:?}, large={large_counts:?})"
    );
    assert!(
        large_counts.rows <= small_counts.rows + 200,
        "rows visited must scale only with active spaces/bot accounts, not total accounts (small={small_counts:?}, large={large_counts:?})"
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
    assert_eq!(
        small_single.statements, large_single.statements,
        "used_by statement count must stay O(1) (small={small_single:?}, large={large_single:?})"
    );
    assert!(
        large_single.rows <= small_single.rows + 200,
        "used_by rows visited must not scan 1,200 accounts (small={small_single:?}, large={large_single:?})"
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
    let json_bytes = serde_json::to_vec(&wide_out).expect("serialize personas");
    assert!(
        (400..=600).contains(&json_bytes.len()),
        "expected compact ~473B payload for 1 default persona with 0 bots, got {} bytes",
        json_bytes.len()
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
                        muted: false,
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
