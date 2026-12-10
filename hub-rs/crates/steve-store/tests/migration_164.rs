//! 164: channel.v2 structured content, lifecycle, space metadata, locked connection account_mode
//! & capabilities, structured emoji reactions (inbound + outbound), and task-thread bindings.

use rusqlite::Connection;
use steve_channel_api::{
    AccountMode, ActorOrigin, CapabilityGapReason, CapabilityState, ChannelCapabilities,
    ContentBlock, ContentProvenance, DeleteReason, EmojiRef, ExternalBoundary, InlineNode,
    MessageContent, MessageLocator, ReactionSpec, TenantInfo, TenantKind, TextStyleFlags,
};
use steve_store::channel_message_repo::v2::{
    ContentUpdateCheck, MessageRowKind, UpsertReactionV2, V2ContentUpdateOutcome, V2MessagePatch,
    apply_content_update, apply_delete, apply_edit, apply_sent_edit, check_content_update,
    content_payload_hash, load_v2_by_ids, record_v2_fields, resolve_locator, upsert_v2_reaction,
};
use steve_store::channel_spaces::v2::{
    SpaceV2MetaUpdate, get_meta, list_meta, update_meta, update_presentation_meta,
};
use steve_store::channel_task_bindings::{
    BindTaskChannel, TaskReportingMode, bind, find_active_by_space_thread, get,
    update_status_message,
};
use steve_store::connections::v2::{
    SaveConnectionV2Outcome, load_state, save_state, set_org_party_id, update_capabilities,
};
use steve_store::{BusEvent, FnPublisher, NoPublisher, Store, StoreError, db};
use steve_types::{ChannelsEvent, DomainEvent, SpaceEventKind};

fn sample_capabilities() -> ChannelCapabilities {
    let unavail = CapabilityGapReason::PlatformUnsupported;
    ChannelCapabilities {
        threads: CapabilityState::unavailable(unavail.clone()),
        reply_quote: CapabilityState::unavailable(unavail.clone()),
        rich_text: CapabilityState::unavailable(unavail.clone()),
        attachments: CapabilityState::unavailable(unavail.clone()),
        cards: CapabilityState::unavailable(unavail.clone()),
        editing: CapabilityState::unavailable(unavail.clone()),
        deletion: CapabilityState::unavailable(unavail.clone()),
        reactions: CapabilityState::available(ReactionSpec {
            receives_inbound_reactions: true,
            can_add_remove_reactions: true,
            supports_custom_emoji: true,
            distinguishes_manual_origin: true,
        }),
        read_state: CapabilityState::unavailable(unavail.clone()),
        history: CapabilityState::unavailable(unavail.clone()),
        audience: CapabilityState::unavailable(unavail.clone()),
        interactivity: CapabilityState::unavailable(unavail.clone()),
        signals: CapabilityState::unavailable(unavail.clone()),
        native_links: CapabilityState::unavailable(unavail.clone()),
        directory: CapabilityState::unavailable(unavail.clone()),
        live_turn: CapabilityState::unavailable(unavail),
    }
}

#[test]
fn migration_164_backfills_legacy_spaces_fail_closed_and_projects_plain_content() {
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| sql.contains("CREATE TABLE IF NOT EXISTS task_channel_bindings"))
        .expect("migration 164 registered") as i64;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version(v INTEGER NOT NULL);
         CREATE TABLE schema_compat(min_reader INTEGER NOT NULL);",
    )
    .unwrap();
    for (i, migration) in db::MIGRATIONS[..before as usize].iter().enumerate() {
        if i == 119 {
            for table in ["bots", "sessions"] {
                let present: bool = c
                    .query_row(
                        &format!(
                            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name = 'reasoning_effort')"
                        ),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                if !present {
                    c.execute_batch(&format!(
                        "ALTER TABLE {table} ADD COLUMN reasoning_effort TEXT"
                    ))
                    .unwrap();
                }
            }
        }
        c.execute_batch(migration).unwrap();
        if i + 1 == 122 {
            c.execute_batch(db::ITEM_LIFECYCLE).unwrap();
        }
    }

    c.execute_batch(&format!(
        r#"INSERT INTO schema_version VALUES({before});
           INSERT INTO schema_compat VALUES({before});
           INSERT INTO workspaces(id, name, created) VALUES('default', 'Fixture', 1);
           INSERT INTO parties(id, workspace_id, type, name, created_by, created, updated)
             VALUES('p_1', 'default', 'person', 'Ada', 'owner', 1, 1);
           INSERT INTO systems(id, workspace_id, name, kind, family, created)
             VALUES('chat', 'default', 'Chat', 'comm', 'other', 1);
           INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated)
             VALUES('acc_1', 'default', 'chat', 'other', 'p_1', 'personal', 'u1', 'u1', 'Ada', 'connect', 1, 1);
           INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, caps, created_by, created, updated)
             VALUES('conn_1', 'default', 'acc_1', 'ext_ws', 'credential', 'ok', '[]', 'owner', 1, 1);
           INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, member_count, has_external, created, updated)
             VALUES
               ('spc_ext', 'default', 'chat', 'conn_1', 'group', 'ext_chat', 'External', 4, 1, 1, 1),
               ('spc_int', 'default', 'chat', 'conn_1', 'group', 'int_chat', 'InternalUnverified', 2, 0, 1, 1);
           INSERT INTO chan_messages(id, workspace_id, space_id, external_id, direction, text, status, created)
             VALUES('cm_old', 'default', 'spc_int', 'm_old', 'in', 'legacy plain text', 'received', 100);"#
    ))
    .unwrap();
    drop(c);

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);

    store
        .read(|r| {
            // has_external = 1 -> HasExternal; has_external = 0 -> Unknown + members_complete = false (fail-closed)
            let ext = get_meta(r, "spc_ext")?.unwrap();
            assert_eq!(ext.external_boundary, ExternalBoundary::HasExternal);
            assert!(!ext.members_complete);

            let int = get_meta(r, "spc_int")?.unwrap();
            assert_eq!(int.external_boundary, ExternalBoundary::Unknown);
            assert!(!int.members_complete);

            // Historical content_json IS NULL deterministically projects to MessageContent::plain(text)
            let loaded = load_v2_by_ids(r, &["cm_old".to_string()], -1)?;
            let old = loaded.get("cm_old").unwrap();
            assert_eq!(old.content.plain_fallback, "legacy plain text");
            assert_eq!(old.kind, MessageRowKind::Message);
            assert_eq!(old.actor_origin, ActorOrigin::Unknown);
            assert!(old.edited_at.is_none());
            assert!(old.deleted_at.is_none());
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn v2_repositories_round_trip_messages_spaces_connections_reactions_and_task_bindings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    let store = Store::open(&path, NoPublisher).unwrap();

    // Seed baseline workspace, accounts, connection, space, space_identities, and two messages (in + out).
    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO workspaces(id, name, created) VALUES('default', 'Fixture', 1);
           INSERT INTO parties(id, workspace_id, type, name, created_by, created, updated)
             VALUES
               ('p_me', 'default', 'person', 'Owner', 'owner', 1, 1),
               ('p_bob', 'default', 'person', 'Bob', 'owner', 1, 1),
               ('p_org_acme', 'default', 'org', 'Acme Corp', 'owner', 1, 1);
           INSERT INTO systems(id, workspace_id, name, kind, family, created)
             VALUES('chat', 'default', 'Chat', 'comm', 'other', 1);
           INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated)
             VALUES
               ('acc_me', 'default', 'chat', 'other', 'p_me', 'personal', 'me', 'me', 'Owner', 'connect', 1, 1),
               ('acc_personal', 'default', 'chat', 'other', 'p_me', 'personal', 'me_personal', 'me_personal', 'Owner Personal', 'connect', 1, 1),
               ('acc_bob', 'default', 'chat', 'other', 'p_bob', 'personal', 'bob', 'bob', 'Bob', 'sync', 1, 1);
           INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, caps, created_by, created, updated)
             VALUES
               ('conn_1', 'default', 'acc_me', 'ext_ws', 'credential', 'ok', '[]', 'owner', 1, 1),
               ('conn_personal', 'default', 'acc_personal', 'ext_ws', 'credential', 'ok', '[]', 'owner', 1, 1);
           INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, member_count, has_external, created, updated)
             VALUES('spc_1', 'default', 'chat', 'conn_1', 'group', 'chat_1', 'Core', 0, 0, 1, 1);
           INSERT INTO space_identities(space_id, connection_id, workspace_id, ordinal, joined)
             VALUES('spc_1', 'conn_1', 'default', 0, 1);
           INSERT INTO chan_messages(id, workspace_id, space_id, external_id, direction, text, status, created)
             VALUES
               ('cm_in', 'default', 'spc_1', 'plat_1', 'in', 'initial', 'received', 100),
               ('cm_in_src_only', 'default', 'spc_1', NULL, 'in', 'reply target', 'received', 110),
               ('cm_out', 'default', 'spc_1', 'plat_out_1', 'out', 'draft reply', 'sent', 120);
           INSERT INTO chan_message_seen(connection_id, source_id, message_id)
             VALUES
               ('conn_1', 'src_1', 'cm_in'),
               ('conn_1', 'src_only_2', 'cm_in_src_only'),
               ('conn_1', 'src_out_1', 'cm_out');"#,
    )
    .unwrap();
    drop(c);

    // 1. Space metadata: fail-closed when members_complete=false, complete sync with human/bot split,
    //    and clearing membership_verified_conn when verified_conn=None (S2). Also verify dead spaces.avatar_url is absent (B5).
    {
        let c = Connection::open(&path).unwrap();
        let has_avatar_url: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('spaces') WHERE name = 'avatar_url')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !has_avatar_url,
            "migration 164 must not add dead legacy spaces.avatar_url column"
        );
    }
    store
        .write(|w| {
            let ok = update_meta(
                w,
                "default",
                "spc_1",
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("a.c.chat_1.YWJj"),
                    native_url: Some("https://chat.example.invalid/c/chat_1"),
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: false,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: Some("conn_1"),
                },
                SpaceEventKind::Data,
                200,
            )?;
            assert!(ok);
            let m = get_meta(w, "spc_1")?.unwrap();
            assert_eq!(m.external_boundary, ExternalBoundary::Unknown);
            assert!(!m.members_complete);
            assert_eq!(m.avatar_asset_id.as_deref(), Some("a.c.chat_1.YWJj"));
            let row = steve_store::channel_spaces::rows::get(w, "spc_1")?.unwrap();
            assert_eq!(row.membership_verified_conn, None);

            update_meta(
                w,
                "default",
                "spc_1",
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("a.c.chat_1.YWJj"),
                    native_url: Some("https://chat.example.invalid/c/chat_1"),
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: Some("conn_1"),
                },
                SpaceEventKind::Data,
                210,
            )?;
            let row = steve_store::channel_spaces::rows::get(w, "spc_1")?.unwrap();
            assert_eq!(row.membership_verified_conn.as_deref(), Some("conn_1"));
            assert_eq!(row.membership_verified_at, Some(210));
            let batch = list_meta(w, &["spc_1".to_string()])?;
            let m = batch.get("spc_1").unwrap();
            assert_eq!(m.external_boundary, ExternalBoundary::InternalOnly);
            assert!(m.members_complete);
            assert_eq!(m.human_member_count, Some(2));
            assert_eq!(m.bot_member_count, Some(1));
            assert_eq!(m.avatar_asset_id.as_deref(), Some("a.c.chat_1.YWJj"));
            assert_eq!(
                m.native_url.as_deref(),
                Some("https://chat.example.invalid/c/chat_1")
            );

            // S2: verified_conn=None must explicitly clear prior membership_verified_conn/at.
            update_meta(
                w,
                "default",
                "spc_1",
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("a.c.chat_1.YWJj"),
                    native_url: Some("https://chat.example.invalid/c/chat_1"),
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: None,
                },
                SpaceEventKind::Data,
                220,
            )?;
            let row = steve_store::channel_spaces::rows::get(w, "spc_1")?.unwrap();
            assert_eq!(row.membership_verified_conn, None);
            assert_eq!(row.membership_verified_at, None);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // 2. Connection v2 state: lock account_mode, reject silent mode flip, bind org only for Enterprise,
    //    refuse org binding for Personal, and update capabilities.
    store
        .write(|w| {
            let caps = sample_capabilities();
            let enterprise = TenantInfo::enterprise("acme-1", "Acme Corp");
            assert_eq!(
                save_state(
                    w,
                    "default",
                    "conn_1",
                    AccountMode::DelegatedUser,
                    &enterprise,
                    Some("p_org_acme"),
                    &caps,
                    300,
                )?,
                SaveConnectionV2Outcome::Saved
            );
            assert_eq!(
                save_state(
                    w,
                    "default",
                    "conn_1",
                    AccountMode::Bot,
                    &enterprise,
                    Some("p_org_acme"),
                    &caps,
                    310,
                )?,
                SaveConnectionV2Outcome::AccountModeConflict {
                    locked: AccountMode::DelegatedUser,
                    attempted: AccountMode::Bot,
                }
            );
            assert!(update_capabilities(w, "default", "conn_1", &caps, 320)?);
            let st = load_state(w, "default", "conn_1")?.unwrap();
            assert_eq!(st.account_mode, Some(AccountMode::DelegatedUser));
            assert_eq!(st.tenant_kind, Some(TenantKind::Enterprise));
            assert_eq!(st.tenant_name.as_deref(), Some("Acme Corp"));
            assert_eq!(st.org_party_id.as_deref(), Some("p_org_acme"));
            assert_eq!(st.capabilities_updated_at, Some(320));
            assert_eq!(st.capabilities, Some(caps.clone()));

            // Personal account MUST refuse binding an org_party_id and store no org/tenant name.
            let personal = TenantInfo::personal();
            assert_eq!(
                save_state(
                    w,
                    "default",
                    "conn_personal",
                    AccountMode::DelegatedUser,
                    &personal,
                    Some("p_org_acme"),
                    &caps,
                    330,
                )?,
                SaveConnectionV2Outcome::NonEnterpriseCannotBindOrg {
                    kind: TenantKind::Personal,
                }
            );
            assert_eq!(
                save_state(
                    w,
                    "default",
                    "conn_personal",
                    AccountMode::DelegatedUser,
                    &personal,
                    None,
                    &caps,
                    340,
                )?,
                SaveConnectionV2Outcome::Saved
            );
            assert_eq!(
                set_org_party_id(w, "default", "conn_personal", Some("p_org_acme"))?,
                SaveConnectionV2Outcome::NonEnterpriseCannotBindOrg {
                    kind: TenantKind::Personal,
                }
            );
            let pst = load_state(w, "default", "conn_personal")?.unwrap();
            assert_eq!(pst.tenant_kind, Some(TenantKind::Personal));
            assert_eq!(pst.tenant_name, None);
            assert_eq!(pst.org_party_id, None);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // 3. Messages v2: source_id reply resolution, edit, sent_edit, delete, and inbound + outbound reactions.
    let rich = MessageContent::from_blocks(
        vec![ContentBlock::Paragraph {
            inlines: vec![InlineNode::styled(
                TextStyleFlags {
                    bold: true,
                    ..TextStyleFlags::default()
                },
                vec![InlineNode::text("edited rich")],
            )],
        }],
        ContentProvenance::default(),
    );
    store
        .write(|w| {
            let src_only_loc = MessageLocator::from_source("chat_1", "src_only_2");
            let reply_target = resolve_locator(w, "conn_1", "spc_1", &src_only_loc)?;
            assert_eq!(reply_target.as_deref(), Some("cm_in_src_only"));

            assert!(record_v2_fields(
                w,
                "default",
                "spc_1",
                "cm_in",
                &V2MessagePatch {
                    content: &MessageContent::plain("initial v2"),
                    kind: MessageRowKind::Message,
                    actor_origin: ActorOrigin::Peer,
                    reply_to_message_id: reply_target.as_deref(),
                },
            )?);

            let plat_loc = MessageLocator::both("chat_1", "src_1", "plat_1");
            let edited = apply_edit(w, "default", "conn_1", "spc_1", &plat_loc, &rich, 400)?
                .expect("edit resolved by platform_id");
            assert_eq!(edited.id, "cm_in");

            let out_updated = apply_sent_edit(
                w,
                "default",
                "spc_1",
                "cm_out",
                &MessageContent::plain("updated outbound progress"),
                410,
            )?;
            assert!(out_updated);

            let del = apply_delete(
                w,
                "default",
                "conn_1",
                "spc_1",
                &src_only_loc,
                420,
                DeleteReason::RecalledBySender,
            )?
            .expect("delete resolved by source_id");
            assert_eq!(del.id, "cm_in_src_only");

            // Add structured Unicode + Custom reactions on BOTH inbound and outbound messages.
            upsert_v2_reaction(
                w,
                &UpsertReactionV2 {
                    ws: "default",
                    conn: "conn_1",
                    space_ext_id: "chat_1",
                    message_ext_id: "plat_1",
                    message_source_id: "src_1",
                    message_id: Some("cm_in"),
                    actor_account_id: "acc_bob",
                    emoji: &EmojiRef::Unicode {
                        glyph: "👍".into()
                    },
                    origin: "manual",
                    removed: false,
                    at: 430,
                    time_source: "provider",
                    revision: Some(1),
                },
            )?;
            upsert_v2_reaction(
                w,
                &UpsertReactionV2 {
                    ws: "default",
                    conn: "conn_1",
                    space_ext_id: "chat_1",
                    message_ext_id: "plat_out_1",
                    message_source_id: "src_out_1",
                    message_id: Some("cm_out"),
                    actor_account_id: "acc_bob",
                    emoji: &EmojiRef::Custom {
                        key: "party_parrot".into(),
                        shortcode: "parrot".into(),
                        asset: None,
                    },
                    origin: "manual",
                    removed: false,
                    at: 440,
                    time_source: "provider",
                    revision: Some(1),
                },
            )?;

            let ids = vec![
                "cm_in".to_string(),
                "cm_in_src_only".to_string(),
                "cm_out".to_string(),
            ];
            let loaded = load_v2_by_ids(w, &ids, -1)?;

            let m_in = loaded.get("cm_in").unwrap();
            assert_eq!(m_in.content, rich);
            assert_eq!(m_in.reply_to_message_id.as_deref(), Some("cm_in_src_only"));
            assert_eq!(m_in.edited_at, Some(400));
            assert_eq!(m_in.reactions.len(), 1);
            assert_eq!(
                m_in.reactions[0].emoji,
                Some(EmojiRef::Unicode {
                    glyph: "👍".into()
                })
            );

            let m_del = loaded.get("cm_in_src_only").unwrap();
            assert_eq!(m_del.deleted_at, Some(420));
            assert_eq!(m_del.delete_reason, Some(DeleteReason::RecalledBySender));

            let m_out = loaded.get("cm_out").unwrap();
            assert_eq!(m_out.content.plain_fallback, "updated outbound progress");
            assert_eq!(m_out.edited_at, Some(410));
            assert_eq!(
                m_out.reactions.len(),
                1,
                "outbound messages must load chan_message_reactions too"
            );
            assert_eq!(
                m_out.reactions[0].emoji,
                Some(EmojiRef::Custom {
                    key: "party_parrot".into(),
                    shortcode: "parrot".into(),
                    asset: None,
                })
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // 4. task_channel_bindings lifecycle (live_turn + active_turn_id + record_report + terminal_delivered).
    store
        .write(|w| {
            bind(
                w,
                &BindTaskChannel {
                    task_id: "item_42",
                    workspace_id: "default",
                    connection_id: "conn_1",
                    space_id: "spc_1",
                    thread_key: Some("th_9"),
                    root_message_id: Some("cm_in"),
                    status_message_id: Some("cm_out"),
                    reporting_mode: TaskReportingMode::LiveTurn,
                    requester_principal_id: Some("u_req_1"),
                    requester_name: Some("Alice"),
                    now_ms: 500,
                },
            )?;
            let b = get(w, "default", "item_42")?.unwrap();
            assert_eq!(b.reporting_mode, TaskReportingMode::LiveTurn);
            assert_eq!(b.requester_principal_id.as_deref(), Some("u_req_1"));
            assert!(!b.terminal_delivered);
            assert!(b.active);

            assert!(steve_store::channel_task_bindings::set_active_turn(
                w,
                "default",
                "item_42",
                Some("turn_live_1"),
                None,
                None,
                505,
            )?);
            assert_eq!(
                get(w, "default", "item_42")?
                    .unwrap()
                    .active_turn_id
                    .as_deref(),
                Some("turn_live_1")
            );

            let active = find_active_by_space_thread(w, "default", "spc_1", Some("th_9"))?;
            assert_eq!(active.len(), 1);
            assert_eq!(active[0].task_id, "item_42");

            assert!(update_status_message(
                w, "default", "item_42", "cm_in", 510
            )?);
            assert_eq!(
                get(w, "default", "item_42")?
                    .unwrap()
                    .status_message_id
                    .as_deref(),
                Some("cm_in")
            );

            assert!(steve_store::channel_task_bindings::record_report(
                w,
                "default",
                "item_42",
                &steve_store::channel_task_bindings::RecordTaskReport {
                    thread_key: None,
                    status_message_id: Some("cm_out"),
                    stage: steve_store::channel_task_bindings::TaskStage::Completed,
                    summary_hash: "sha_done",
                    error_hash: None,
                    diag_seq: Some(7),
                    terminal_delivered: true,
                    now_ms: 520,
                },
            )?);
            let done = get(w, "default", "item_42")?.unwrap();
            assert!(!done.active);
            assert!(done.terminal_delivered);
            assert!(done.active_turn_id.is_none());
            assert_eq!(done.last_diag_seq, 7);
            assert!(find_active_by_space_thread(w, "default", "spc_1", Some("th_9"))?.is_empty());
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // 5. channel_proactive_outbox: idempotency, 3/10m rate limit, crash inflight recovery,
    //    exponential backoff retry, and 15m TTL expiry.
    store
        .write(|w| {
            use steve_channel_api::ProactiveNotifyKind;
            use steve_store::channel_proactive_outbox::{
                AdmitOutcome, AdmitProactiveNotify, ProactiveOutboxPolicy, ProactiveOutboxStatus,
                RetryOutcome, admit, claim_due, get as outbox_get, mark_delivered,
                recover_inflight, schedule_retry_or_fail,
            };

            let policy = ProactiveOutboxPolicy::default();
            let base = 1_000_000i64;
            let first = admit(
                w,
                &AdmitProactiveNotify {
                    id: "po_1",
                    workspace_id: "default",
                    connection_id: "conn_1",
                    space_id: "spc_1",
                    task_id: Some("item_42"),
                    thread_key: Some("th_9"),
                    reply_to_message_id: Some("cm_in"),
                    requester_principal_id: Some("u_req_1"),
                    requester_name: Some("Alice"),
                    kind: ProactiveNotifyKind::Completion,
                    summary: "Build finished cleanly.".into(),
                    mention_requester: true,
                    idempotency_key: "idem_po_1",
                    now_ms: base,
                },
                policy,
            )?;
            assert!(matches!(first, AdmitOutcome::Admitted(_)));

            // Duplicate idempotency key returns existing row without incrementing count.
            let dup = admit(
                w,
                &AdmitProactiveNotify {
                    id: "po_1_dup",
                    workspace_id: "default",
                    connection_id: "conn_1",
                    space_id: "spc_1",
                    task_id: Some("item_42"),
                    thread_key: Some("th_9"),
                    reply_to_message_id: Some("cm_in"),
                    requester_principal_id: Some("u_req_1"),
                    requester_name: Some("Alice"),
                    kind: ProactiveNotifyKind::Completion,
                    summary: "Build finished cleanly.".into(),
                    mention_requester: true,
                    idempotency_key: "idem_po_1",
                    now_ms: base + 100,
                },
                policy,
            )?;
            assert!(matches!(dup, AdmitOutcome::Duplicate(r) if r.id == "po_1"));

            // Claim and simulate crash while inflight -> active lease is protected, and startup
            // `recover_inflight` requeues once the inflight lease TTL expires (B3).
            let claimed = claim_due(w, base + 200, 10)?;
            assert_eq!(claimed.len(), 1);
            assert_eq!(claimed[0].status, ProactiveOutboxStatus::Inflight);
            assert_eq!(recover_inflight(w, base + 300)?, (0, 0));
            let t_rec =
                base + 200 + steve_store::channel_proactive_outbox::PROACTIVE_INFLIGHT_LEASE_MS;
            let (requeued, expired) = recover_inflight(w, t_rec)?;
            assert_eq!((requeued, expired), (1, 0));
            assert_eq!(
                outbox_get(w, "po_1")?.unwrap().status,
                ProactiveOutboxStatus::Pending
            );

            // Claim -> retry with 1s backoff -> deliver.
            let _ = claim_due(w, t_rec + 200, 10)?;
            let retry =
                schedule_retry_or_fail(w, "po_1", "transient_timeout", t_rec + 250, policy)?;
            assert_eq!(
                retry,
                RetryOutcome::Scheduled {
                    next_attempt_at: t_rec + 1_250,
                    attempts: 1,
                }
            );
            assert!(claim_due(w, t_rec + 800, 10)?.is_empty());
            let due_again = claim_due(w, t_rec + 1_250, 10)?;
            assert_eq!(due_again.len(), 1);
            assert!(mark_delivered(w, "po_1", Some("cm_out"), t_rec + 1_300)?);
            assert_eq!(
                outbox_get(w, "po_1")?.unwrap().status,
                ProactiveOutboxStatus::Delivered
            );

            // Fill remaining 2 slots of 3/10m rate limit, then 4th is RateLimited.
            for (id, key) in [("po_2", "idem_po_2"), ("po_3", "idem_po_3")] {
                let r = admit(
                    w,
                    &AdmitProactiveNotify {
                        id,
                        workspace_id: "default",
                        connection_id: "conn_1",
                        space_id: "spc_1",
                        task_id: Some("item_42"),
                        thread_key: Some("th_9"),
                        reply_to_message_id: None,
                        requester_principal_id: None,
                        requester_name: None,
                        kind: ProactiveNotifyKind::Attention,
                        summary: "Need review",
                        mention_requester: false,
                        idempotency_key: key,
                        now_ms: base + 2_000,
                    },
                    policy,
                )?;
                assert!(matches!(r, AdmitOutcome::Admitted(_)));
            }
            let fourth = admit(
                w,
                &AdmitProactiveNotify {
                    id: "po_4",
                    workspace_id: "default",
                    connection_id: "conn_1",
                    space_id: "spc_1",
                    task_id: Some("item_42"),
                    thread_key: Some("th_9"),
                    reply_to_message_id: None,
                    requester_principal_id: None,
                    requester_name: None,
                    kind: ProactiveNotifyKind::Attention,
                    summary: "Fourth inside 10m window",
                    mention_requester: false,
                    idempotency_key: "idem_po_4",
                    now_ms: base + 3_000,
                },
                policy,
            )?;
            assert_eq!(fourth, AdmitOutcome::RateLimited);

            // Advancing past 15m TTL retires po_2 & po_3 cleanly to Expired.
            assert!(claim_due(w, base + policy.ttl_ms + 5_000, 10)?.is_empty());
            assert_eq!(
                outbox_get(w, "po_2")?.unwrap().status,
                ProactiveOutboxStatus::Expired
            );
            assert_eq!(
                outbox_get(w, "po_3")?.unwrap().status,
                ProactiveOutboxStatus::Expired
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn retention_purge_clears_content_json_and_load_v2_filters_purged() {
    use steve_channel_api::{CardHeader, CardTone, SemanticCard};
    use steve_store::channel_message_repo::retention;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_retention.sqlite3");
    let store = Store::open(&path, NoPublisher).unwrap();

    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO workspaces(id, name, created) VALUES('ws_1', 'Retention', 1);
           INSERT INTO parties(id, workspace_id, type, name, created_by, created, updated)
             VALUES('p_1', 'ws_1', 'person', 'Owner', 'owner', 1, 1);
           INSERT INTO systems(id, workspace_id, name, kind, family, created)
             VALUES('chat', 'ws_1', 'Chat', 'comm', 'other', 1);
           INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated)
             VALUES('acc_1', 'ws_1', 'chat', 'other', 'p_1', 'personal', 'u1', 'u1', 'Owner', 'connect', 1, 1);
           INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, caps, created_by, created, updated)
             VALUES('conn_1', 'ws_1', 'acc_1', 'ext_ws', 'credential', 'ok', '[]', 'owner', 1, 1);
           INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, member_count, has_external, created, updated)
             VALUES('spc_1', 'ws_1', 'chat', 'conn_1', 'group', 'chat_1', 'Ops', 2, 0, 1, 1);
           INSERT INTO chan_messages(id, workspace_id, space_id, external_id, direction, text, attachments, status, created)
             VALUES
               ('cm_due', 'ws_1', 'spc_1', 'ext_due', 'in', 'placeholder', '[{"type":"image","key":"k"}]', 'received', 1000),
               ('cm_stale_purged', 'ws_1', 'spc_1', 'ext_stale', 'in', NULL, '[]', 'received', 1000),
               ('cm_fresh', 'ws_1', 'spc_1', 'ext_fresh', 'in', 'keep me', '[]', 'received', 2500);"#,
    )
    .unwrap();
    drop(c);

    let card_content = MessageContent::from_blocks(
        vec![ContentBlock::Card {
            card: SemanticCard {
                header: Some(CardHeader {
                    title: "Incident Alert".into(),
                    subtitle: None,
                    tone: CardTone::Danger,
                }),
                body: vec![ContentBlock::Paragraph {
                    inlines: vec![InlineNode::text("Sensitive body text past retention")],
                }],
                fields: vec![],
                actions: vec![],
                footer: None,
            },
        }],
        ContentProvenance::default(),
    );

    store
        .write(|w| {
            record_v2_fields(
                w,
                "ws_1",
                "spc_1",
                "cm_due",
                &V2MessagePatch {
                    content: &card_content,
                    kind: MessageRowKind::Message,
                    actor_origin: ActorOrigin::Peer,
                    reply_to_message_id: None,
                },
            )?;
            record_v2_fields(
                w,
                "ws_1",
                "spc_1",
                "cm_fresh",
                &V2MessagePatch {
                    content: &MessageContent::plain("keep me"),
                    kind: MessageRowKind::Message,
                    actor_origin: ActorOrigin::Peer,
                    reply_to_message_id: None,
                },
            )?;
            // Simulate a row purged by an older Hub version that left content_json behind.
            record_v2_fields(
                w,
                "ws_1",
                "spc_1",
                "cm_stale_purged",
                &V2MessagePatch {
                    content: &card_content,
                    kind: MessageRowKind::Message,
                    actor_origin: ActorOrigin::Peer,
                    reply_to_message_id: None,
                },
            )?;
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // Mark cm_stale_purged as already purged with stale content_json still present on disk.
    let c = Connection::open(&path).unwrap();
    c.execute(
        "UPDATE chan_messages SET text = NULL, purged = 1500 WHERE id = 'cm_stale_purged'",
        [],
    )
    .unwrap();
    drop(c);

    // 1. Even before clear_purged_attachments runs, load_v2_by_ids must hide purged content_json.
    store
        .read(|r| {
            let loaded = load_v2_by_ids(r, &["cm_stale_purged".to_string()], -1)?;
            let stale = loaded.get("cm_stale_purged").unwrap();
            assert!(!stale.has_stored_content);
            assert_eq!(stale.content, MessageContent::plain(""));
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // 2. clear_purged_attachments scrubs leftover content_json on previously purged rows,
    //    and purge_before clears text, attachments, AND content_json on newly expired rows.
    store
        .write(|w| {
            retention::clear_purged_attachments(w)?;
            let n = retention::purge_before(w, "ws_1", 2000, 3000, 100)?;
            assert_eq!(n, 1);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    let c = Connection::open(&path).unwrap();
    for id in ["cm_due", "cm_stale_purged"] {
        let (text, content_json, attachments, purged): (
            Option<String>,
            Option<String>,
            String,
            Option<i64>,
        ) = c
            .query_row(
                "SELECT text, content_json, attachments, purged FROM chan_messages WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(text, None, "{id}");
        assert_eq!(content_json, None, "{id}");
        assert_eq!(attachments, "[]", "{id}");
        assert!(purged.is_some(), "{id}");
    }
    let fresh_json: Option<String> = c
        .query_row(
            "SELECT content_json FROM chan_messages WHERE id = 'cm_fresh'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(fresh_json.is_some());
    drop(c);

    store
        .read(|r| {
            let loaded = load_v2_by_ids(r, &["cm_due".to_string(), "cm_fresh".to_string()], -1)?;
            let due = loaded.get("cm_due").unwrap();
            assert!(!due.has_stored_content);
            assert_eq!(due.content, MessageContent::plain(""));
            let fresh = loaded.get("cm_fresh").unwrap();
            assert!(fresh.has_stored_content);
            assert_eq!(fresh.content.plain_fallback, "keep me");
            Ok::<_, StoreError>(())
        })
        .unwrap();
}

#[test]
fn update_meta_and_presentation_meta_suppress_noop_writes_and_events() {
    use std::sync::{Arc, Mutex};
    use steve_store::testkit::SqliteFixtures;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_noop_meta.sqlite3");
    let events: Arc<Mutex<Vec<BusEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_sink = Arc::clone(&events);
    let store = Store::open(
        &path,
        FnPublisher(move |ev| events_sink.lock().unwrap().push(ev)),
    )
    .unwrap();

    store
        .fixture_write(|c| {
            c.execute_batch(
                r#"INSERT INTO workspaces(id, name, created) VALUES('default', 'Fixture', 1);
                   INSERT INTO parties(id, workspace_id, type, name, created_by, created, updated)
                     VALUES('p_me', 'default', 'person', 'Owner', 'owner', 1, 1);
                   INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated)
                     VALUES('acc_me', 'default', 'chat', 'other', 'p_me', 'app_bot', 'me', 'me', 'Bot', 'connect', 1, 1);
                   INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, caps, created_by, created, updated)
                     VALUES('conn_1', 'default', 'acc_me', 'ext_ws', 'credential', 'ok', '[]', 'owner', 1, 1);
                   INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, member_count, has_external, created, updated)
                     VALUES('spc_1', 'default', 'chat', 'conn_1', 'group', 'chat_1', 'Core', 0, 0, 100, 100);"#,
            )?;
            Ok(())
        })
        .unwrap();

    let take_space_events = |ev: &Mutex<Vec<BusEvent>>| -> Vec<SpaceEventKind> {
        ev.lock()
            .unwrap()
            .drain(..)
            .filter_map(|e| match e {
                BusEvent::Domain(DomainEvent::Channels(ChannelsEvent::Space { kind, .. })) => {
                    Some(kind)
                }
                _ => None,
            })
            .collect()
    };
    let read_timestamps = |store: &Store| -> (i64, Option<String>, Option<i64>) {
        store
            .read(|r| {
                let row = steve_store::channel_spaces::rows::get(r, "spc_1")?.unwrap();
                Ok::<_, StoreError>((
                    row.updated,
                    row.membership_verified_conn,
                    row.membership_verified_at,
                ))
            })
            .unwrap()
    };

    // 1. Initial incomplete sync writes and emits Space once; identical repeat must no-op cleanly.
    let changed_first = store
        .write(|w| {
            update_meta(
                w,
                "default",
                "spc_1",
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("a.c.chat_1.YWJj"),
                    native_url: Some("https://chat.example.invalid/c/chat_1"),
                    external_boundary: ExternalBoundary::Unknown,
                    members_complete: false,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: None,
                    verified_conn: None,
                },
                SpaceEventKind::Data,
                200,
            )
        })
        .unwrap();
    assert!(changed_first);
    assert_eq!(take_space_events(&events), vec![SpaceEventKind::Data]);
    assert_eq!(read_timestamps(&store), (200, None, None));

    let changed_repeat = store
        .write(|w| {
            update_meta(
                w,
                "default",
                "spc_1",
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("a.c.chat_1.YWJj"),
                    native_url: Some("https://chat.example.invalid/c/chat_1"),
                    external_boundary: ExternalBoundary::Unknown,
                    members_complete: false,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: None,
                    verified_conn: None,
                },
                SpaceEventKind::Data,
                300,
            )
        })
        .unwrap();
    assert!(
        !changed_repeat,
        "identical incomplete update_meta must return false"
    );
    assert!(
        take_space_events(&events).is_empty(),
        "identical incomplete update_meta must emit 0 Space events"
    );
    assert_eq!(
        read_timestamps(&store).0,
        200,
        "spaces.updated must remain untouched on no-op"
    );

    // 2. Transition to verified InternalOnly writes, emits once, skips recent no-op, and silently
    //    renews membership_verified_at past half-TTL without bumping updated or emitting Space.
    let verified_first = store
        .write(|w| {
            update_meta(
                w,
                "default",
                "spc_1",
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("a.c.chat_1.YWJj"),
                    native_url: Some("https://chat.example.invalid/c/chat_1"),
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: Some("conn_1"),
                },
                SpaceEventKind::Data,
                400,
            )
        })
        .unwrap();
    assert!(verified_first);
    assert_eq!(take_space_events(&events), vec![SpaceEventKind::Data]);
    assert_eq!(
        read_timestamps(&store),
        (400, Some("conn_1".into()), Some(400))
    );

    let verified_early_repeat = store
        .write(|w| {
            update_meta(
                w,
                "default",
                "spc_1",
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("a.c.chat_1.YWJj"),
                    native_url: Some("https://chat.example.invalid/c/chat_1"),
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: Some("conn_1"),
                },
                SpaceEventKind::Data,
                40_400,
            )
        })
        .unwrap();
    assert!(!verified_early_repeat);
    assert!(take_space_events(&events).is_empty());
    assert_eq!(
        read_timestamps(&store),
        (400, Some("conn_1".into()), Some(400))
    );

    // After >= TTL / 2 (150_000 ms for 5 min TTL): renews membership_verified_at silently.
    let renewed = store
        .write(|w| {
            update_meta(
                w,
                "default",
                "spc_1",
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("a.c.chat_1.YWJj"),
                    native_url: Some("https://chat.example.invalid/c/chat_1"),
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: Some("conn_1"),
                },
                SpaceEventKind::Data,
                160_400,
            )
        })
        .unwrap();
    assert!(
        !renewed,
        "TTL renewal alone must not report metadata change or emit Space"
    );
    assert!(take_space_events(&events).is_empty());
    assert_eq!(
        read_timestamps(&store),
        (400, Some("conn_1".into()), Some(160_400))
    );

    // 3. Real change (verified_conn: None) still writes, clears verification, bumps updated, emits Space.
    let cleared = store
        .write(|w| {
            update_meta(
                w,
                "default",
                "spc_1",
                &SpaceV2MetaUpdate {
                    avatar_asset_id: Some("a.c.chat_1.YWJj"),
                    native_url: Some("https://chat.example.invalid/c/chat_1"),
                    external_boundary: ExternalBoundary::InternalOnly,
                    members_complete: true,
                    member_count: Some(3),
                    human_member_count: Some(2),
                    bot_member_count: Some(1),
                    verified_conn: None,
                },
                SpaceEventKind::Data,
                160_500,
            )
        })
        .unwrap();
    assert!(cleared);
    assert_eq!(take_space_events(&events), vec![SpaceEventKind::Data]);
    assert_eq!(read_timestamps(&store), (160_500, None, None));

    // 4. update_presentation_meta: no-op emits 0 and leaves updated untouched; real change emits Config.
    let pres_noop = store
        .write(|w| {
            update_presentation_meta(
                w,
                "default",
                "spc_1",
                Some("a.c.chat_1.YWJj"),
                Some("https://chat.example.invalid/c/chat_1"),
                SpaceEventKind::Config,
                170_000,
            )
        })
        .unwrap();
    assert!(!pres_noop);
    assert!(take_space_events(&events).is_empty());
    assert_eq!(read_timestamps(&store).0, 160_500);

    let pres_changed = store
        .write(|w| {
            update_presentation_meta(
                w,
                "default",
                "spc_1",
                None,
                None,
                SpaceEventKind::Config,
                170_100,
            )
        })
        .unwrap();
    assert!(pres_changed);
    assert_eq!(take_space_events(&events), vec![SpaceEventKind::Config]);
    assert_eq!(read_timestamps(&store).0, 170_100);

    let pres_none_repeat = store
        .write(|w| {
            update_presentation_meta(
                w,
                "default",
                "spc_1",
                None,
                None,
                SpaceEventKind::Config,
                170_200,
            )
        })
        .unwrap();
    assert!(!pres_none_repeat);
    assert!(take_space_events(&events).is_empty());
    assert_eq!(read_timestamps(&store).0, 170_100);

    // Empty-name backfill CAS: writing a non-empty name, updating only `kind`, or updating both
    // all emit one Config event, while an unchanged snapshot emits nothing.
    store
        .fixture_write(|c| {
            c.execute_batch(
                "INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, status, member_count, has_external, created, updated)
                 VALUES
                   ('spc_nameless', 'default', 'chat', 'conn_1', 'group', 'chat_empty_1', '', 'active', 0, 0, 100, 100),
                   ('spc_kind_only', 'default', 'chat', 'conn_1', 'group', 'chat_empty_2', '', 'active', 0, 0, 100, 100),
                   ('spc_name_and_kind', 'default', 'chat', 'conn_1', 'group', 'chat_empty_3', '', 'active', 0, 0, 100, 100);",
            )?;
            Ok(())
        })
        .unwrap();
    store
        .write(|w| {
            let name_fill = steve_store::channel_spaces::registration::fill_empty_metadata_cas(
                w,
                &steve_store::channel_spaces::registration::EmptySpaceMetadataCas {
                    ws: "default",
                    space_id: "spc_nameless",
                    external_id: "chat_empty_1",
                    expected_name: "",
                    expected_kind: "group",
                    expected_status: "active",
                    expected_updated: 100,
                    name: "Ops Alerts",
                    kind: "group",
                    now: 200_000,
                },
            )?;
            assert_eq!(
                name_fill,
                steve_store::channel_spaces::registration::EmptySpaceFill::Updated
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
    assert_eq!(take_space_events(&events), vec![SpaceEventKind::Config]);

    store
        .write(|w| {
            let kind_fill = steve_store::channel_spaces::registration::fill_empty_metadata_cas(
                w,
                &steve_store::channel_spaces::registration::EmptySpaceMetadataCas {
                    ws: "default",
                    space_id: "spc_kind_only",
                    external_id: "chat_empty_2",
                    expected_name: "",
                    expected_kind: "group",
                    expected_status: "active",
                    expected_updated: 100,
                    name: "",
                    kind: "dm",
                    now: 200_100,
                },
            )?;
            assert_eq!(
                kind_fill,
                steve_store::channel_spaces::registration::EmptySpaceFill::Updated
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
    assert_eq!(take_space_events(&events), vec![SpaceEventKind::Config]);

    store
        .write(|w| {
            let both_fill = steve_store::channel_spaces::registration::fill_empty_metadata_cas(
                w,
                &steve_store::channel_spaces::registration::EmptySpaceMetadataCas {
                    ws: "default",
                    space_id: "spc_name_and_kind",
                    external_id: "chat_empty_3",
                    expected_name: "",
                    expected_kind: "group",
                    expected_status: "active",
                    expected_updated: 100,
                    name: "Incident Room",
                    kind: "channel",
                    now: 200_200,
                },
            )?;
            assert_eq!(
                both_fill,
                steve_store::channel_spaces::registration::EmptySpaceFill::Updated
            );
            let noop_fill = steve_store::channel_spaces::registration::fill_empty_metadata_cas(
                w,
                &steve_store::channel_spaces::registration::EmptySpaceMetadataCas {
                    ws: "default",
                    space_id: "spc_kind_only",
                    external_id: "chat_empty_2",
                    expected_name: "",
                    expected_kind: "dm",
                    expected_status: "active",
                    expected_updated: 200_100,
                    name: "",
                    kind: "dm",
                    now: 200_300,
                },
            )?;
            assert_eq!(
                noop_fill,
                steve_store::channel_spaces::registration::EmptySpaceFill::Unchanged
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
    assert_eq!(take_space_events(&events), vec![SpaceEventKind::Config]);
}

#[test]
fn v2_content_update_preserves_edited_at_skips_unchanged_and_guards_purged() {
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve.sqlite3");
    let published: Arc<Mutex<Vec<BusEvent>>> = Arc::default();
    let store = Store::open(
        &path,
        FnPublisher({
            let published = Arc::clone(&published);
            move |e| published.lock().unwrap().push(e)
        }),
    )
    .unwrap();

    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        r#"INSERT INTO workspaces(id, name, created) VALUES('ws_s8', 'S8', 1);
           INSERT INTO parties(id, workspace_id, type, name, created_by, created, updated)
             VALUES('p_me', 'ws_s8', 'person', 'Owner', 'owner', 1, 1);
           INSERT INTO systems(id, workspace_id, name, kind, family, created)
             VALUES('chat', 'ws_s8', 'Chat', 'comm', 'other', 1);
           INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, display_name, source, created, updated)
             VALUES('acc_me', 'ws_s8', 'chat', 'other', 'p_me', 'personal', 'me', 'me', 'Owner', 'connect', 1, 1);
           INSERT INTO connections(id, workspace_id, account_id, adapter, auth, status, caps, created_by, created, updated)
             VALUES('conn_1', 'ws_s8', 'acc_me', 'ext_ws', 'credential', 'ok', '[]', 'owner', 1, 1);
           INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, member_count, has_external, created, updated)
             VALUES('spc_1', 'ws_s8', 'chat', 'conn_1', 'group', 'chat_1', 'Core', 0, 0, 1, 1);
           INSERT INTO chan_messages(id, workspace_id, space_id, external_id, direction, text, content_json, status, created, purged)
             VALUES
               ('cm_refresh', 'ws_s8', 'spc_1', 'plat_r', 'in', 'legacy plain', NULL, 'received', 100, NULL),
               ('cm_purged', 'ws_s8', 'spc_1', 'plat_p', 'in', 'expired plain', NULL, 'received', 110, NULL);"#,
    )
    .unwrap();
    drop(c);

    let loc_refresh = MessageLocator::both("chat_1", "src_r", "plat_r");
    let loc_purged = MessageLocator::both("chat_1", "src_p", "plat_p");

    // Seed digest_pending for cm_purged before simulating retention purge (mirrors production rows).
    store
        .write(|w| {
            record_v2_fields(
                w,
                "ws_s8",
                "spc_1",
                "cm_purged",
                &V2MessagePatch {
                    content: &MessageContent::plain("expired plain"),
                    kind: MessageRowKind::Message,
                    actor_origin: ActorOrigin::Peer,
                    reply_to_message_id: None,
                },
            )
        })
        .unwrap();
    let c = Connection::open(&path).unwrap();
    c.execute(
        "UPDATE chan_messages SET text = NULL, content_json = NULL, purged = 500 WHERE id = 'cm_purged'",
        [],
    )
    .unwrap();
    drop(c);
    published.lock().unwrap().clear();

    // 1. Legacy row with `content_json IS NULL` is treated as Changed even when plain text matches.
    let legacy_plain = MessageContent::plain("legacy plain");
    store
        .read(|r| {
            assert_eq!(
                check_content_update(r, "ws_s8", "conn_1", "spc_1", &loc_refresh, &legacy_plain)?,
                ContentUpdateCheck::Changed {
                    id: "cm_refresh".to_owned(),
                }
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let out1 = store
        .write(|w| apply_content_update(w, "ws_s8", "conn_1", "spc_1", &loc_refresh, &legacy_plain))
        .unwrap();
    assert_eq!(
        out1,
        V2ContentUpdateOutcome::Updated {
            id: "cm_refresh".to_owned(),
            space_id: "spc_1".to_owned(),
        }
    );
    assert_eq!(published.lock().unwrap().len(), 1);
    assert!(matches!(
        &published.lock().unwrap()[0],
        BusEvent::Domain(DomainEvent::Channels(ChannelsEvent::ChanMessage { id, space_id, ws }))
            if id.as_str() == "cm_refresh" && space_id.as_str() == "spc_1" && ws.as_str() == "ws_s8"
    ));

    // 2. Identical content now returns Unchanged and skips all SQLite mutations & BusEvent emits.
    assert_ne!(
        content_payload_hash("legacy plain", "{}"),
        content_payload_hash("legacy plain", "{ \"diff\": 1 }")
    );
    store
        .read(|r| {
            assert_eq!(
                check_content_update(r, "ws_s8", "conn_1", "spc_1", &loc_refresh, &legacy_plain)?,
                ContentUpdateCheck::Unchanged {
                    id: "cm_refresh".to_owned(),
                }
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let events_before_noop = published.lock().unwrap().len();
    let out_noop = store
        .write(|w| apply_content_update(w, "ws_s8", "conn_1", "spc_1", &loc_refresh, &legacy_plain))
        .unwrap();
    assert_eq!(
        out_noop,
        V2ContentUpdateOutcome::Unchanged {
            id: "cm_refresh".to_owned(),
            space_id: "spc_1".to_owned(),
        }
    );
    assert_eq!(published.lock().unwrap().len(), events_before_noop);

    // 3. Content update on unedited row updates content & keeps edited_at = None.
    let step1 = MessageContent::plain("card step 1");
    let out2 = store
        .write(|w| apply_content_update(w, "ws_s8", "conn_1", "spc_1", &loc_refresh, &step1))
        .unwrap();
    assert_eq!(
        out2,
        V2ContentUpdateOutcome::Updated {
            id: "cm_refresh".to_owned(),
            space_id: "spc_1".to_owned(),
        }
    );
    store
        .read(|r| {
            let loaded = load_v2_by_ids(r, &["cm_refresh".to_string()], -1)?;
            let row = &loaded["cm_refresh"];
            assert_eq!(row.content.plain_fallback, "card step 1");
            assert_eq!(row.edited_at, None);
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // 4. Genuine edit sets edited_at = Some(400); subsequent content update preserves Some(400).
    let manual_edit = MessageContent::plain("user edited body");
    store
        .write(|w| {
            apply_edit(
                w,
                "ws_s8",
                "conn_1",
                "spc_1",
                &loc_refresh,
                &manual_edit,
                400,
            )
        })
        .unwrap()
        .expect("apply_edit");
    let post_edit_card = MessageContent::plain("streaming card append after user edit");
    let out3 = store
        .write(|w| {
            apply_content_update(w, "ws_s8", "conn_1", "spc_1", &loc_refresh, &post_edit_card)
        })
        .unwrap();
    assert_eq!(
        out3,
        V2ContentUpdateOutcome::Updated {
            id: "cm_refresh".to_owned(),
            space_id: "spc_1".to_owned(),
        }
    );
    store
        .read(|r| {
            let loaded = load_v2_by_ids(r, &["cm_refresh".to_string()], -1)?;
            let row = &loaded["cm_refresh"];
            assert_eq!(
                row.content.plain_fallback,
                "streaming card append after user edit"
            );
            assert_eq!(row.edited_at, Some(400));
            Ok::<_, StoreError>(())
        })
        .unwrap();

    // 5. Purged row stays NotFound without writes or emissions.
    let events_before_purged = published.lock().unwrap().len();
    store
        .read(|r| {
            assert_eq!(
                check_content_update(r, "ws_s8", "conn_1", "spc_1", &loc_purged, &step1)?,
                ContentUpdateCheck::NotFound
            );
            Ok::<_, StoreError>(())
        })
        .unwrap();
    let out_purged = store
        .write(|w| apply_content_update(w, "ws_s8", "conn_1", "spc_1", &loc_purged, &step1))
        .unwrap();
    assert_eq!(out_purged, V2ContentUpdateOutcome::NotFound);
    assert_eq!(published.lock().unwrap().len(), events_before_purged);

    steve_store::testkit::digest::audit(&store).unwrap();
}
