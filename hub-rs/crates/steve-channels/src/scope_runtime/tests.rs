use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use steve_channel_api::{
    ActorOrigin, DeleteReason, EventId, ExternalBoundary, InboundEnvelope, InboundEvent,
    MessageContent, MessageContentUpdatedEvent, MessageCreatedEvent, MessageDeletedEvent,
    MessageDeletedInfo, MessageEditedEvent, MessageLocator, PlatformMessageId, PrincipalRef,
    RemoteSpaceId, SpaceChangeKind, SpaceKind as V2SpaceKind, SpaceMetadata, SpaceUpdatedEvent,
    ThreadId, TimestampMs,
};
use steve_flow::{
    Core, FlowSetup, ItemRequest, LinearExecutor, ScopeSessionError, ScopeSessionRequest,
};
use steve_modules::Clock;
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::outbound::{
    Audience, CheckCx, CheckResult, KnowledgeUse, OutboundCheck, Verdict,
};
use steve_modules::testkit::{ME, TestEnv, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::account_rows::NewAccount;
use steve_store::channel_message_repo::ingress::{self, NewInbound};
use steve_store::channel_spaces::account_settings;
use steve_store::conversation_scopes::{
    self, NewScopeTask, NewScopeTurn, OpenScope, ScopeState, ScopeTaskKind, ScopeTaskOrigin,
    TurnRouteKind, TurnStatus,
};
use steve_store::{ConnRow, HealthState, NewSession, Store};
use steve_types::{
    CommandBoundary, CommandToolScope, CommandToolTier, ConversationScopeRef,
    MAX_KNOWLEDGE_RECORDS_PER_GENERATION, ScopeKind, ScopeSurface, format_generation_suffix,
    mutation_hash, scope_hash,
};
use tempfile::TempDir;
use tokio::sync::Notify;

use super::control::{self, ResetOutcome};
use super::disclosure::{self, ForegroundKnowledgeDecision};
use super::queue::{self, DispatchStep, EnqueueOutcome, TurnCompletionOutcome};
use super::recovery;
use super::resolve::{self, ScopeControlCommand, ScopeTurnInput};
use super::{
    SCOPE_DISCLOSURE_CHECK_TIMEOUT, SCOPE_IDLE_TIMEOUT_MS, ScopeRuntime, new_uuid_v4_lower,
};
use crate::adapters::ext_ws;
use crate::fake::channel::FakeChannel;
use crate::fake::v2::{CapabilityProfile, DEFAULT_OWNER_ID, DEFAULT_PEER_ID, FakeChannelDriver};
use crate::inbound_v2::{self, InboundV2Outcome};
use crate::spaces::Mode;
use crate::{Channels, v2_session};

const OWNER_USER: &str = ME;
const UUID_1: &str = "550e8400-e29b-41d4-a716-446655440901";

#[derive(Default)]
struct StartPause {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[derive(Default)]
struct RecordingCore {
    store: Mutex<Option<Store>>,
    started: Mutex<Vec<(ScopeSessionRequest, String)>>,
    sent: Mutex<Vec<(String, String, String)>>,
    ended: Mutex<Vec<String>>,
    next_pause: Mutex<Option<Arc<StartPause>>>,
    next_id: Mutex<u64>,
}

impl RecordingCore {
    fn attach_store(&self, store: Store) {
        *self.store.lock().unwrap() = Some(store);
    }

    fn pause_next_start(&self) -> Arc<StartPause> {
        let p = Arc::new(StartPause::default());
        *self.next_pause.lock().unwrap() = Some(p.clone());
        p
    }
}

#[async_trait]
impl Core for RecordingCore {
    async fn create_item(&self, _req: ItemRequest) -> Result<String, String> {
        Ok("it_unused".into())
    }
    async fn submit_item_candidate(
        &self,
        _req: steve_flow::ports::ItemCandidateRequest,
    ) -> Result<steve_types::IntakeOutcome, String> {
        Ok(steve_types::IntakeOutcome::Proposed {
            decision_id: "dec_unused".into(),
        })
    }
    async fn pause_item(&self, _ws: &str, _item_id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume_item(&self, _ws: &str, _item_id: &str) -> Result<(), String> {
        Ok(())
    }
    async fn digest_text(&self, _ws: &str) -> Result<String, String> {
        Ok(String::new())
    }
    async fn start_scope_session(
        &self,
        req: ScopeSessionRequest,
    ) -> Result<String, ScopeSessionError> {
        let pause = self.next_pause.lock().unwrap().take();
        if let Some(p) = pause {
            p.entered.notify_waiters();
            p.release.notified().await;
        }
        let store = self.store.lock().unwrap().clone().unwrap();
        let mut seq = self.next_id.lock().unwrap();
        *seq += 1;
        let idx = *seq;
        drop(seq);
        let session = store
            .sessions()
            .create(&NewSession {
                workspace_id: req.ws.clone(),
                item_id: None,
                cycle: req.generation + 1,
                bot_id: None,
                harness: "claude".into(),
                model: None,
                reasoning_effort: Default::default(),
                cwd: req.cwd.clone(),
                title: req.title.clone(),
                token: format!("tok_scope_{idx}"),
            })
            .map_err(|e| ScopeSessionError::Other(e.to_string()))?;
        self.started.lock().unwrap().push((req, session.id.clone()));
        Ok(session.id)
    }
    async fn send_scope_session_message(
        &self,
        ws: &str,
        session_id: &str,
        text: &str,
        _actor: &str,
    ) -> Result<(), ScopeSessionError> {
        let store = self.store.lock().unwrap().clone().unwrap();
        let Some(s) = store
            .sessions()
            .get(session_id)
            .map_err(|e| ScopeSessionError::Other(e.to_string()))?
        else {
            return Err(ScopeSessionError::NotFound("missing".into()));
        };
        if s.workspace_id != ws || s.status == "ended" {
            return Err(ScopeSessionError::Conflict("ended".into()));
        }
        self.sent
            .lock()
            .unwrap()
            .push((ws.to_string(), session_id.to_string(), text.to_string()));
        Ok(())
    }
    async fn end_scope_session(&self, ws: &str, session_id: &str) -> Result<(), ScopeSessionError> {
        let store = self.store.lock().unwrap().clone().unwrap();
        if let Some(s) = store
            .sessions()
            .get(session_id)
            .map_err(|e| ScopeSessionError::Other(e.to_string()))?
            && s.workspace_id == ws
        {
            store
                .sessions()
                .patch(
                    session_id,
                    &steve_store::SessionPatch {
                        status: Some("ended".into()),
                        ..Default::default()
                    },
                )
                .map_err(|e| ScopeSessionError::Other(e.to_string()))?;
        }
        self.ended.lock().unwrap().push(session_id.to_string());
        Ok(())
    }
}

enum CheckAction {
    Immediate(Verdict),
    Paused {
        entered: Arc<Notify>,
        release: Arc<Notify>,
        verdict: Verdict,
    },
    Hang,
}

#[derive(Default)]
struct ScriptedCheck {
    actions: Mutex<VecDeque<CheckAction>>,
    seen_knowledge: Mutex<Vec<Vec<KnowledgeUse>>>,
}

impl ScriptedCheck {
    fn push(&self, action: CheckAction) {
        self.actions.lock().unwrap().push_back(action);
    }
}

#[async_trait]
impl OutboundCheck for ScriptedCheck {
    async fn check(
        &self,
        _cx: &CheckCx,
        _audience: &Audience,
        _text: &str,
        knowledge: &[KnowledgeUse],
    ) -> CheckResult {
        self.seen_knowledge.lock().unwrap().push(knowledge.to_vec());
        let action = self
            .actions
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(CheckAction::Immediate(Verdict::Pass));
        let verdict = match action {
            CheckAction::Immediate(v) => v,
            CheckAction::Paused {
                entered,
                release,
                verdict,
            } => {
                entered.notify_waiters();
                release.notified().await;
                verdict
            }
            CheckAction::Hang => {
                tokio::time::sleep(SCOPE_DISCLOSURE_CHECK_TIMEOUT + Duration::from_secs(5)).await;
                Verdict::Pass
            }
        };
        CheckResult {
            verdict,
            entries: Vec::new(),
            spans: Vec::new(),
            check_model: Some("test-check".into()),
            skipped: None,
        }
    }
}

struct Fixture {
    env: TestEnv,
    _keys: TempDir,
    ch: Channels,
    core: Arc<RecordingCore>,
    check: Arc<ScriptedCheck>,
    own_conn: String,
    owner_acc: String,
    peer_acc: String,
    driver: Arc<FakeChannelDriver>,
    bound: Arc<crate::drivers::BoundDriver>,
}

async fn build_fixture() -> Fixture {
    let core = Arc::new(RecordingCore::default());
    let check = Arc::new(ScriptedCheck::default());
    let flow_setup = FlowSetup::new(core.clone());
    let check_reg = check.clone();
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
        r.outbound_check(Box::new(CheckProxy(check_reg)));
    });
    core.attach_store(env.store().clone());
    let now = env.clock.now();
    let (own_conn, owner_acc, peer_acc) = env
        .store()
        .write(|w| -> steve_store::Result<_> {
            let me_party = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME))
                .expect("owner base party");
            let peer_new = steve_store::NewParty::new("contact", "Peer", ME);
            let peer_party = steve_store::Contacts::new(w).insert(WS, &peer_new)?;
            steve_store::Systems(w).upsert_declared(
                ext_ws::SYSTEM,
                ext_ws::SYSTEM_LABEL,
                "ext_ws",
                now,
            )?;
            let owner_v2_handle = format!("fake-realm-1:id:{DEFAULT_OWNER_ID}");
            let peer_v2_handle = format!("fake-realm-1:id:{DEFAULT_PEER_ID}");
            let owner_acc = steve_store::Accounts(w).insert(
                WS,
                &NewAccount {
                    system_id: ext_ws::SYSTEM.into(),
                    family: ext_ws::SYSTEM.into(),
                    party_id: me_party.id,
                    kind: "personal".into(),
                    handle: owner_v2_handle.clone(),
                    handle_display: owner_v2_handle,
                    display_name: "Owner".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let peer_acc = steve_store::Accounts(w).insert(
                WS,
                &NewAccount {
                    system_id: ext_ws::SYSTEM.into(),
                    family: ext_ws::SYSTEM.into(),
                    party_id: peer_party.id,
                    kind: "personal".into(),
                    handle: peer_v2_handle.clone(),
                    handle_display: peer_v2_handle,
                    display_name: "Peer".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let own_conn = steve_store::uid("con");
            steve_store::Connections(w).insert(&ConnRow {
                id: own_conn.clone(),
                workspace_id: WS.into(),
                account_id: owner_acc.id.clone(),
                adapter: ext_ws::SYSTEM.into(),
                auth: "none".into(),
                granted_scopes: Vec::new(),
                caps: vec![
                    "msg.receive".into(),
                    "msg.send".into(),
                    "msg.send_as_user".into(),
                ],
                disabled_caps: Vec::new(),
                credential_item: None,
                status: "ok".into(),
                health: HealthState::default(),
                config: json!({}),
                last_sync: None,
                created_by: OWNER_USER.into(),
                revision: 1,
                created: now,
                updated: now,
            })?;
            account_settings::initialize(w, WS, &own_conn, Mode::Own.code(), &json!([]), now)?;
            Ok((own_conn, owner_acc.id, peer_acc.id))
        })
        .expect("seed fixture");

    steve_store::testkit::channels::seed::connections::set_channel_trigger(
        env.store(),
        &json!({
            "on": true,
            "words": ["/a"],
            "where": ["*"],
            "who": ["*"],
            "reply": "thread",
            "mark": true
        })
        .to_string(),
        &own_conn,
    )
    .expect("set trigger");

    let keys = tempfile::tempdir().unwrap();
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).unwrap()),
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
    let ch = Channels::builder(env.modules.clone(), conns, Arc::new(flow.clone()))
        .adapter(fake)
        .flow(flow)
        .build();
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let bound =
        v2_session::register_v2_driver(&ch, WS, &own_conn, driver.clone(), Duration::from_secs(5))
            .await
            .expect("register v2 driver");
    Fixture {
        env,
        _keys: keys,
        ch,
        core,
        check,
        own_conn,
        owner_acc,
        peer_acc,
        driver,
        bound,
    }
}

struct CheckProxy(Arc<ScriptedCheck>);

#[async_trait]
impl OutboundCheck for CheckProxy {
    async fn check(
        &self,
        cx: &CheckCx,
        audience: &Audience,
        text: &str,
        knowledge: &[KnowledgeUse],
    ) -> CheckResult {
        self.0.check(cx, audience, text, knowledge).await
    }
}

fn env_of(id: &str, now: i64, payload: InboundEvent) -> InboundEnvelope {
    InboundEnvelope {
        event_id: EventId::new(id),
        cursor: None,
        occurred_at: TimestampMs::new(now),
        time_precision_ms: 1,
        received_at: TimestampMs::new(now),
        payload,
    }
}

async fn sync_group(fx: &Fixture, remote: &str, now: i64) -> String {
    let remote_id = RemoteSpaceId::new(remote);
    match inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            &format!("sync_{remote}_{now}"),
            now,
            InboundEvent::SpaceUpdated(SpaceUpdatedEvent {
                space_id: remote_id.clone(),
                change: SpaceChangeKind::MetadataChanged,
                metadata: Some(SpaceMetadata {
                    space_id: remote_id,
                    kind: V2SpaceKind::Group,
                    name: format!("Group {remote}"),
                    topic: None,
                    avatar_url: None,
                    avatar_asset_id: None,
                    member_count: Some(3),
                    human_member_count: Some(3),
                    bot_member_count: None,
                    external_boundary: ExternalBoundary::HasExternal,
                    shared_space_key: None,
                    archived: false,
                    native_url: None,
                }),
            }),
        ),
    )
    .await
    .expect("sync group")
    {
        InboundV2Outcome::SpaceSynced { space_id } => space_id,
        other => panic!("unexpected sync outcome: {other:?}"),
    }
}

#[allow(clippy::too_many_arguments)]
fn seed_msg(
    store: &Store,
    space_id: &str,
    ext_id: &str,
    sender_acc: &str,
    thread_key: Option<&str>,
    root_id: Option<&str>,
    reply_to: Option<&str>,
    text: &str,
    mentions: serde_json::Value,
    created: i64,
) -> String {
    store
        .write(|w| {
            ingress::insert(
                w,
                &NewInbound {
                    ws: WS,
                    space_id,
                    external_id: ext_id,
                    thread_key,
                    reply_to,
                    root_id,
                    sender_account_id: Some(sender_acc),
                    sender_party_id: None,
                    text,
                    attachments: &json!([]),
                    mentions: &mentions,
                    created,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 0,
                },
            )
        })
        .expect("insert msg")
        .expect("new msg id")
}

fn sample_knowledge(id: &str, text: &str) -> KnowledgeUse {
    KnowledgeUse {
        source_type: "mem".into(),
        source_id: id.into(),
        source_label: format!("Note {id}"),
        level: steve_types::Level::Reasoning,
        visibility: "private".into(),
        text: text.into(),
        seq: None,
    }
}

#[test]
fn canonical_scope_ref_resolution_never_guesses_from_reply_to() {
    let (r_topic, check_t) = resolve::resolve_im_scope_ref(
        WS,
        "spc_1",
        Some("omt_1"),
        Some("om_root"),
        Some("om_1"),
        false,
        true,
    )
    .unwrap();
    assert_eq!(
        r_topic,
        ConversationScopeRef::im_topic(WS, "spc_1", "omt_1")
    );
    assert!(!check_t);

    let (r_tree, check_r) = resolve::resolve_im_scope_ref(
        WS,
        "spc_1",
        None,
        Some("om_root"),
        Some("om_2"),
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        r_tree,
        ConversationScopeRef::im_reply_tree(WS, "spc_1", "om_root")
    );
    assert!(check_r);

    let (r_dm, check_d) =
        resolve::resolve_im_scope_ref(WS, "spc_1", None, None, Some("om_3"), true, false).unwrap();
    assert_eq!(r_dm, ConversationScopeRef::im_dm(WS, "spc_1"));
    assert!(!check_d);

    // Non-owner-only DM without explicit command, thread_key, or root_id returns None (never hijacked).
    assert_eq!(
        resolve::resolve_im_scope_ref(WS, "spc_1", None, None, Some("om_4"), false, false),
        None
    );

    // Explicit command on top-level non-owner-only chat anchors on its own external_id.
    let (r_anchor, check_a) =
        resolve::resolve_im_scope_ref(WS, "spc_1", None, None, Some("om_5"), false, true).unwrap();
    assert_eq!(
        r_anchor,
        ConversationScopeRef::im_reply_tree(WS, "spc_1", "om_5")
    );
    assert!(!check_a);

    // Generated UUIDv4 suffix tail matches strict RFC 4122 lowercase validation.
    let tail = new_uuid_v4_lower();
    assert!(format_generation_suffix(1, &tail).is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn topic_and_reply_tree_continue_same_session_and_isolate_non_owner_mentions_and_withdrawn_root()
 {
    let fx = build_fixture().await;
    let now = fx.env.clock.now();
    let space_id = sync_group(&fx, "oc_grp_1", now).await;
    let remote = RemoteSpaceId::new("oc_grp_1");

    // 1. Topic initial `/a` opens scope and starts session.
    inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            "ev_t1",
            now + 1,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote.clone(),
                    PlatformMessageId::new("om_t1"),
                ),
                thread_id: Some(ThreadId::new("thr_alpha")),
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a inspect status"),
                created_at: TimestampMs::new(now + 1),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .unwrap();
    let topic_ref = ConversationScopeRef::im_topic(WS, &space_id, "thr_alpha");
    let scope = fx
        .env
        .store()
        .read(|r| conversation_scopes::get_by_ref(r, &topic_ref))
        .unwrap()
        .expect("topic scope created");
    let first_sid = scope.active_session_id.clone().expect("session started");

    // Finish turn 1 via direct transition (allowing turn 2 to reuse the same session).
    let t1 = fx
        .env
        .store()
        .read(|r| {
            conversation_scopes::list_turns_by_scope_status(
                r,
                WS,
                &scope.scope_hash,
                TurnStatus::Running,
                Some(0),
                5,
            )
        })
        .unwrap()
        .remove(0);
    fx.env
        .store()
        .write(|w| {
            conversation_scopes::transition_turn_status(
                w,
                WS,
                &t1.id,
                TurnStatus::Running,
                0,
                TurnStatus::Delivered,
                None,
                Some(now + 2),
            )
        })
        .unwrap();

    // 2. Owner follow-up in the same topic WITHOUT `/a` reuses the same active_session_id.
    inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            "ev_t2",
            now + 3,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote.clone(),
                    PlatformMessageId::new("om_t2"),
                ),
                thread_id: Some(ThreadId::new("thr_alpha")),
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("follow up without trigger"),
                created_at: TimestampMs::new(now + 3),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(fx.core.started.lock().unwrap().len(), 1);
    assert_eq!(fx.core.sent.lock().unwrap().len(), 1);
    assert_eq!(fx.core.sent.lock().unwrap()[0].1, first_sid);

    // 3. Non-owner message inside topic stays read-only context (0 new turns).
    inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            "ev_peer_ctx",
            now + 4,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote.clone(),
                    PlatformMessageId::new("om_peer_1"),
                ),
                thread_id: Some(ThreadId::new("thr_alpha")),
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_PEER_ID, "Peer"),
                actor_origin: ActorOrigin::Peer,
                content: MessageContent::plain("peer commentary"),
                created_at: TimestampMs::new(now + 4),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .unwrap();
    let queued_after_peer = fx
        .env
        .store()
        .read(|r| {
            conversation_scopes::list_turns_by_scope_status(
                r,
                WS,
                &scope.scope_hash,
                TurnStatus::Queued,
                None,
                10,
            )
        })
        .unwrap();
    assert!(queued_after_peer.is_empty());

    // 4. Non-owner explicit trigger returns PassThrough (stays on command_skill::guard()).
    let peer_cmd_mid = seed_msg(
        fx.env.store(),
        &space_id,
        "om_peer_cmd",
        &fx.peer_acc,
        Some("thr_alpha"),
        None,
        None,
        "/a leak private info",
        json!([]),
        now + 5,
    );
    fx.env
        .store()
        .write(|w| {
            ingress::trigger_receipt(
                w,
                &fx.own_conn,
                &peer_cmd_mid,
                Some(&fx.peer_acc),
                None,
                false,
            )
        })
        .unwrap();
    let peer_inbound = crate::inbound::Inbound {
        message_id: peer_cmd_mid,
        space_id: space_id.clone(),
        duplicate: false,
        blocked: false,
        space_created: false,
        decision_id: None,
        sender_account_id: Some(fx.peer_acc.clone()),
        sender_party_id: None,
        sender_is_ours: false,
        type_key: "im.message".into(),
        event: None,
        facts: None,
        from_owner: false,
        history: None,
        next: crate::Next::Handle,
        response: None,
    };
    assert!(matches!(
        resolve::inspect_inbound_for_scope(&fx.ch, WS, &fx.own_conn, &peer_inbound, now + 5)
            .unwrap(),
        resolve::InboundScopeDecision::PassThrough
    ));

    // 5. Colleague side-mention and broad mention (`account_id = None`) are skipped.
    for (ext, mentions) in [
        (
            "om_side_colleague",
            json!([{"account_id": fx.peer_acc, "name": "Peer"}]),
        ),
        ("om_side_all", json!([{"account_id": null, "name": "All"}])),
    ] {
        let mid = seed_msg(
            fx.env.store(),
            &space_id,
            ext,
            &fx.owner_acc,
            Some("thr_alpha"),
            None,
            None,
            "@Peer fyi",
            mentions,
            now + 6,
        );
        let inb = crate::inbound::Inbound {
            message_id: mid,
            space_id: space_id.clone(),
            duplicate: false,
            blocked: false,
            space_created: false,
            decision_id: None,
            sender_account_id: Some(fx.owner_acc.clone()),
            sender_party_id: None,
            sender_is_ours: false,
            type_key: "im.message".into(),
            event: None,
            facts: None,
            from_owner: true,
            history: None,
            next: crate::Next::Own,
            response: None,
        };
        assert!(matches!(
            resolve::inspect_inbound_for_scope(&fx.ch, WS, &fx.own_conn, &inb, now + 6).unwrap(),
            resolve::InboundScopeDecision::Skip {
                action: "colleague_mention_skip",
                ..
            }
        ));
    }

    // 6. Owner takeover (`is_self_manual`) in topic B must NOT cancel topic A's running turn.
    inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            "ev_topic_b",
            now + 7,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote.clone(),
                    PlatformMessageId::new("om_b1"),
                ),
                thread_id: Some(ThreadId::new("thr_beta")),
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a work in topic beta"),
                created_at: TimestampMs::new(now + 7),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .unwrap();
    let alpha_running = fx
        .env
        .store()
        .read(|r| {
            conversation_scopes::list_turns_by_scope_status(
                r,
                WS,
                &scope.scope_hash,
                TurnStatus::Running,
                Some(0),
                5,
            )
        })
        .unwrap();
    assert_eq!(alpha_running.len(), 1);

    // 7. Reply-tree root deleted/recalled fails closed.
    let root_ext = "om_deleted_root";
    inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            "ev_root_create",
            now + 8,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote.clone(),
                    PlatformMessageId::new(root_ext),
                ),
                thread_id: None,
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("start tree"),
                created_at: TimestampMs::new(now + 8),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .unwrap();
    inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            "ev_del_root",
            now + 9,
            InboundEvent::MessageDeleted(MessageDeletedEvent {
                target: MessageLocator::from_platform(
                    remote.clone(),
                    PlatformMessageId::new(root_ext),
                ),
                deleted_at: TimestampMs::new(now + 9),
                actor: None,
                actor_origin: ActorOrigin::SelfManual,
                reason: DeleteReason::RecalledBySender,
            }),
        ),
    )
    .await
    .unwrap();
    let child_mid = seed_msg(
        fx.env.store(),
        &space_id,
        "om_deleted_child",
        &fx.owner_acc,
        None,
        Some(root_ext),
        Some("om_intermediate_parent"),
        "/a reply under deleted root",
        json!([]),
        now + 10,
    );
    fx.env
        .store()
        .write(|w| {
            ingress::trigger_receipt(w, &fx.own_conn, &child_mid, Some(&fx.owner_acc), None, true)
        })
        .unwrap();
    let child_inb = crate::inbound::Inbound {
        message_id: child_mid,
        space_id: space_id.clone(),
        duplicate: false,
        blocked: false,
        space_created: false,
        decision_id: None,
        sender_account_id: Some(fx.owner_acc.clone()),
        sender_party_id: None,
        sender_is_ours: false,
        type_key: "im.message".into(),
        event: None,
        facts: None,
        from_owner: true,
        history: None,
        next: crate::Next::Own,
        response: None,
    };
    assert!(matches!(
        resolve::inspect_inbound_for_scope(&fx.ch, WS, &fx.own_conn, &child_inb, now + 10).unwrap(),
        resolve::InboundScopeDecision::Skip {
            action: "withdrawn_root_skip",
            ..
        }
    ));

    // 8. Reply-tree with live root continues same scope regardless of intermediate `reply_to`.
    let live_root = "om_live_root";
    let _ = seed_msg(
        fx.env.store(),
        &space_id,
        live_root,
        &fx.owner_acc,
        None,
        None,
        None,
        "root prompt",
        json!([]),
        now + 11,
    );
    let c1 = seed_msg(
        fx.env.store(),
        &space_id,
        "om_live_c1",
        &fx.owner_acc,
        None,
        Some(live_root),
        Some(live_root),
        "/a check tree",
        json!([]),
        now + 12,
    );
    fx.env
        .store()
        .write(|w| ingress::trigger_receipt(w, &fx.own_conn, &c1, Some(&fx.owner_acc), None, true))
        .unwrap();
    let c2 = seed_msg(
        fx.env.store(),
        &space_id,
        "om_live_c2",
        &fx.owner_acc,
        None,
        Some(live_root),
        Some("om_live_c1"),
        "deeper nested reply",
        json!([]),
        now + 13,
    );
    for (mid, ext, txt) in [
        (c1, "om_live_c1", "/a check tree"),
        (c2, "om_live_c2", "deeper nested reply"),
    ] {
        let inb = crate::inbound::Inbound {
            message_id: mid,
            space_id: space_id.clone(),
            duplicate: false,
            blocked: false,
            space_created: false,
            decision_id: None,
            sender_account_id: Some(fx.owner_acc.clone()),
            sender_party_id: None,
            sender_is_ours: false,
            type_key: "im.message".into(),
            event: None,
            facts: None,
            from_owner: true,
            history: None,
            next: crate::Next::Own,
            response: None,
        };
        let _ = txt;
        let _ = ext;
        assert!(
            fx.ch
                .scope_runtime()
                .try_handle_v2_inbound(&fx.ch, WS, &fx.own_conn, &inb, now + 14)
                .await
                .unwrap()
                .is_some()
        );
    }
    let tree_ref = ConversationScopeRef::im_reply_tree(WS, &space_id, live_root);
    let tree_scope = fx
        .env
        .store()
        .read(|r| conversation_scopes::get_by_ref(r, &tree_ref))
        .unwrap()
        .expect("reply-tree scope");
    let tree_pending = fx
        .env
        .store()
        .read(|r| conversation_scopes::list_pending_turns_in_workspace(r, WS, 50))
        .unwrap()
        .into_iter()
        .filter(|t| t.scope_hash == tree_scope.scope_hash)
        .count();
    assert_eq!(tree_pending, 2);

    // 9. S8 #1260 negative guarantee: MessageContentUpdated (Changed/Unchanged), MessageEdited,
    //    is_backfill = true, and is_pre_deleted = true produce zero turn/mutation delta.
    let turns_before = fx
        .env
        .store()
        .read(|r| conversation_scopes::list_pending_turns_in_workspace(r, WS, 200))
        .unwrap()
        .len();
    let muts_before = fx
        .env
        .store()
        .read(|r| conversation_scopes::count_mutations(r, WS, &scope.scope_hash))
        .unwrap();
    for (eid, txt) in [
        ("ev_upd_changed", "/a updated card payload"),
        ("ev_upd_unchanged", "/a updated card payload"),
    ] {
        let _ = inbound_v2::handle_envelope(
            &fx.ch,
            WS,
            &fx.bound,
            env_of(
                eid,
                now + 20,
                InboundEvent::MessageContentUpdated(MessageContentUpdatedEvent {
                    target: MessageLocator::from_platform(
                        remote.clone(),
                        PlatformMessageId::new("om_t1"),
                    ),
                    updated_at: TimestampMs::new(now + 20),
                    revision: None,
                    actor: None,
                    actor_origin: ActorOrigin::SelfManual,
                    new_content: MessageContent::plain(txt),
                }),
            ),
        )
        .await
        .unwrap();
    }
    let _ = inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            "ev_edit_1",
            now + 21,
            InboundEvent::MessageEdited(MessageEditedEvent {
                target: MessageLocator::from_platform(
                    remote.clone(),
                    PlatformMessageId::new("om_t2"),
                ),
                edited_at: TimestampMs::new(now + 21),
                revision: None,
                editor: None,
                actor_origin: ActorOrigin::SelfManual,
                new_content: MessageContent::plain("/new"),
            }),
        ),
    )
    .await
    .unwrap();
    let _ = inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            "ev_backfill_1",
            now + 22,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote.clone(),
                    PlatformMessageId::new("om_backfill_1"),
                ),
                thread_id: Some(ThreadId::new("thr_alpha")),
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/new"),
                created_at: TimestampMs::new(now + 22),
                edited_at: None,
                mentions_self: false,
                is_backfill: true,
                reactions: vec![],
                deleted: None,
            }),
        ),
    )
    .await
    .unwrap();
    let _ = inbound_v2::handle_envelope(
        &fx.ch,
        WS,
        &fx.bound,
        env_of(
            "ev_predel_1",
            now + 23,
            InboundEvent::MessageCreated(MessageCreatedEvent {
                locator: MessageLocator::from_platform(
                    remote,
                    PlatformMessageId::new("om_predel_1"),
                ),
                thread_id: Some(ThreadId::new("thr_alpha")),
                root_locator: None,
                reply_to: None,
                sender: PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
                actor_origin: ActorOrigin::SelfManual,
                content: MessageContent::plain("/a should never fire"),
                created_at: TimestampMs::new(now + 23),
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: vec![],
                deleted: Some(MessageDeletedInfo {
                    deleted_at: TimestampMs::new(now + 23),
                    reason: DeleteReason::RecalledBySender,
                }),
            }),
        ),
    )
    .await
    .unwrap();
    let turns_after = fx
        .env
        .store()
        .read(|r| conversation_scopes::list_pending_turns_in_workspace(r, WS, 200))
        .unwrap()
        .len();
    let muts_after = fx
        .env
        .store()
        .read(|r| conversation_scopes::count_mutations(r, WS, &scope.scope_hash))
        .unwrap();
    assert_eq!(turns_after, turns_before);
    assert_eq!(muts_after, muts_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn atomic_reset_dedup_background_task_listing_and_distinct_resets() {
    let fx = build_fixture().await;
    let now = fx.env.clock.now();
    let space_id = sync_group(&fx, "oc_reset_1", now).await;
    let ref_a = ConversationScopeRef::im_topic(WS, &space_id, "thr_r_a");
    let ref_b = ConversationScopeRef::im_topic(WS, &space_id, "thr_r_b");

    let sid_old = fx
        .core
        .start_scope_session(ScopeSessionRequest {
            ws: WS.into(),
            scope_hash: scope_hash(&ref_a).unwrap(),
            generation: 0,
            title: "A".into(),
            opening: None,
            cwd: String::new(),
            bot: None,
            system_context: None,
            tool_scope: None,
            actor: OWNER_USER.into(),
        })
        .await
        .unwrap();
    let sid_task = fx
        .core
        .start_scope_session(ScopeSessionRequest {
            ws: WS.into(),
            scope_hash: scope_hash(&ref_a).unwrap(),
            generation: 0,
            title: "BG".into(),
            opening: None,
            cwd: String::new(),
            bot: None,
            system_context: None,
            tool_scope: None,
            actor: OWNER_USER.into(),
        })
        .await
        .unwrap();

    let (sh_a, _sh_b, turn_a_q, turn_b_q) = fx
        .env
        .store()
        .write(|w| -> steve_store::Result<_> {
            let sa = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_a,
                    title: Some("A"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )?
            .scope;
            let sb = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_b,
                    title: Some("B"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )?
            .scope;
            conversation_scopes::set_active_session_if_generation(
                w,
                WS,
                &sa.scope_hash,
                0,
                Some(&sid_old),
                now,
            )?;
            let ta = conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &sa.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "m_ra_1",
                    trigger_external_id: Some("om_ra_1"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now + 1,
                },
            )?;
            let tb = conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &sb.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "m_rb_1",
                    trigger_external_id: Some("om_rb_1"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now + 1,
                },
            )?;
            conversation_scopes::create_task(
                w,
                WS,
                &NewScopeTask {
                    scope_hash: &sa.scope_hash,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some(&sid_task),
                    ref_code: "abcdef012345",
                    origin: ScopeTaskOrigin::Promoted,
                    title: "Audit nightly logs",
                    workspace_key: None,
                    trigger_message_id: "m_ra_1",
                    trigger_external_id: None,
                    now_ms: now + 2,
                },
            )?;
            Ok((sa.scope_hash, sb.scope_hash, ta.id, tb.id))
        })
        .unwrap();

    let mkey1 = super::scope_mutation_key(&space_id, "om_new_1");
    let res1 = control::execute_reset(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        WS,
        &sh_a,
        &mkey1,
        ScopeControlCommand::New,
        now + 10,
    )
    .await
    .unwrap();
    let ResetOutcome::Reset {
        scope,
        previous_generation,
        previous_session_id,
        running_tasks,
        confirmation_text,
    } = res1
    else {
        panic!("expected Reset outcome");
    };
    assert_eq!(previous_generation, 0);
    assert_eq!(previous_session_id.as_deref(), Some(sid_old.as_str()));
    assert_eq!(scope.generation, 1);
    assert_eq!(scope.active_session_id, None);
    let suffix = scope.suffix.as_deref().expect("suffix set");
    let tail = suffix.strip_prefix("1-").expect("1- prefix");
    assert!(format_generation_suffix(1, tail).is_ok());
    assert_eq!(running_tasks.len(), 1);
    assert!(confirmation_text.contains("abcdef012345"));
    assert!(confirmation_text.contains("Audit nightly logs"));
    assert!(fx.core.ended.lock().unwrap().contains(&sid_old));
    // Scope A queued turn cancelled; scope B queued turn untouched.
    assert_eq!(
        fx.env
            .store()
            .read(|r| conversation_scopes::get_turn(r, WS, &turn_a_q))
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Cancelled
    );
    assert_eq!(
        fx.env
            .store()
            .read(|r| conversation_scopes::get_turn(r, WS, &turn_b_q))
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Queued
    );

    // Dual-account duplicate delivery with the same external_id is idempotently dropped.
    let dup = control::execute_reset(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        WS,
        &sh_a,
        &mkey1,
        ScopeControlCommand::New,
        now + 11,
    )
    .await
    .unwrap();
    assert!(matches!(dup, ResetOutcome::Duplicate { .. }));

    // A second distinct external_id (`/clear`) increments generation to 2.
    let mkey2 = super::scope_mutation_key(&space_id, "om_clear_2");
    let res2 = control::execute_reset(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        WS,
        &sh_a,
        &mkey2,
        ScopeControlCommand::Clear,
        now + 12,
    )
    .await
    .unwrap();
    assert!(matches!(res2, ResetOutcome::Reset { scope, .. } if scope.generation == 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_start_session_is_ended_when_reset_races_and_stale_knowledge_aborts() {
    let fx = build_fixture().await;
    let now = fx.env.clock.now();
    let space_id = sync_group(&fx, "oc_race_1", now).await;
    let mid = seed_msg(
        fx.env.store(),
        &space_id,
        "om_race_1",
        &fx.owner_acc,
        Some("thr_race"),
        None,
        None,
        "/a slow start",
        json!([]),
        now + 1,
    );
    let scope_ref = ConversationScopeRef::im_topic(WS, &space_id, "thr_race");
    let input = ScopeTurnInput {
        ws: WS.into(),
        connection_id: fx.own_conn.clone(),
        space_id: space_id.clone(),
        space_name: "Race".into(),
        message_id: mid,
        external_id: "om_race_1".into(),
        scope_ref: scope_ref.clone(),
        owner_user_id: OWNER_USER.into(),
        tool_scope: None,
        instruction: "slow start".into(),
        primary_item_id: None,
    };
    let EnqueueOutcome::Queued { scope, .. } = queue::enqueue_turn_for_input(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        &input,
        now + 2,
    )
    .await
    .unwrap() else {
        panic!("expected queued");
    };
    let pause = fx.core.pause_next_start();
    let ch_bg = fx.ch.clone();
    let core_bg = fx.core.clone();
    let sh = scope.scope_hash.clone();
    let handle = tokio::spawn(async move {
        queue::dispatch_next_turn(ch_bg.scope_runtime(), &ch_bg, core_bg, WS, &sh, now + 3).await
    });
    pause.entered.notified().await;

    // `/new` commits generation 1 while generation 0's `start_scope_session` is suspended.
    let mh = mutation_hash(&scope.scope_hash, "race_new").unwrap();
    fx.env
        .store()
        .write(|w| {
            conversation_scopes::reset_generation(
                w,
                WS,
                &conversation_scopes::ResetGeneration {
                    scope_hash: &scope.scope_hash,
                    mutation_hash: &mh,
                    suffix_tail: UUID_1,
                    now_ms: now + 4,
                },
            )
        })
        .unwrap();

    pause.release.notify_waiters();
    let step = handle.await.unwrap().unwrap();
    assert!(matches!(step, DispatchStep::StaleGenerationAborted { .. }));
    let (_, late_sid) = &fx.core.started.lock().unwrap()[0];
    assert!(fx.core.ended.lock().unwrap().contains(late_sid));
    let refreshed = fx
        .env
        .store()
        .read(|r| conversation_scopes::get(r, WS, &scope.scope_hash))
        .unwrap()
        .unwrap();
    assert_eq!(refreshed.generation, 1);
    assert_eq!(refreshed.active_session_id, None);

    // Late foreground knowledge write targeting generation 0 returns AbortStaleGeneration.
    let ku = sample_knowledge("k_stale", "old secret");
    assert_eq!(
        disclosure::record_foreground_knowledge_entry(
            fx.env.store(),
            WS,
            &scope.scope_hash,
            0,
            &ku,
            now + 5,
        )
        .unwrap(),
        ForegroundKnowledgeDecision::AbortStaleGeneration
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_redirects_closed_orphan_reopen_and_membership_tightening() {
    let fx = build_fixture().await;
    let now = fx.env.clock.now();
    let space_id = sync_group(&fx, "oc_merge_1", now).await;
    let ref_src = ConversationScopeRef::im_topic(WS, &space_id, "thr_src");
    let ref_tgt = ConversationScopeRef::im_topic(WS, &space_id, "thr_tgt");
    let ref_orphan = ConversationScopeRef::im_topic(WS, &space_id, "thr_orphan");
    let sid_tgt = fx
        .core
        .start_scope_session(ScopeSessionRequest {
            ws: WS.into(),
            scope_hash: scope_hash(&ref_tgt).unwrap(),
            generation: 0,
            title: "Tgt".into(),
            opening: None,
            cwd: String::new(),
            bot: None,
            system_context: None,
            tool_scope: None,
            actor: OWNER_USER.into(),
        })
        .await
        .unwrap();
    let narrow_ts = CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::Private,
        space_disclosure: steve_types::Level::Reasoning,
        ws: WS.into(),
        space_id: space_id.clone(),
        connection_id: fx.own_conn.clone(),
        user_id: OWNER_USER.into(),
        owner_only: true,
        has_cal_read: false,
        external_or_unknown: false,
    };
    let (sh_src, sh_tgt, sh_orphan) = fx
        .env
        .store()
        .write(|w| -> steve_store::Result<_> {
            let src = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_src,
                    title: Some("Src"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )?
            .scope;
            let tgt = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_tgt,
                    title: Some("Tgt"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: Some(&narrow_ts),
                    now_ms: now,
                },
            )?
            .scope;
            let orphan = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_orphan,
                    title: Some("Orphan"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )?
            .scope;
            let temp_target = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ConversationScopeRef::im_topic(WS, &space_id, "thr_temp_del"),
                    title: Some("Del"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )?
            .scope;
            conversation_scopes::set_active_session_if_generation(
                w,
                WS,
                &tgt.scope_hash,
                0,
                Some(&sid_tgt),
                now,
            )?;
            conversation_scopes::merge_into(w, WS, &src.scope_hash, &tgt.scope_hash, now + 1)?;
            conversation_scopes::merge_into(
                w,
                WS,
                &orphan.scope_hash,
                &temp_target.scope_hash,
                now + 1,
            )?;
            // Deleting target triggers `ON DELETE SET NULL`: `state='merged'`, `merged_into=NULL` -> Closed.
            conversation_scopes::delete(w, WS, &temp_target.scope_hash)?;
            Ok((src.scope_hash, tgt.scope_hash, orphan.scope_hash))
        })
        .unwrap();

    // `execute_reset` on merged source redirects to terminal target.
    let out = control::execute_reset(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        WS,
        &sh_src,
        "merge_reset_1",
        ScopeControlCommand::New,
        now + 5,
    )
    .await
    .unwrap();
    assert!(
        matches!(out, ResetOutcome::Reset { scope, .. } if scope.scope_hash == sh_tgt && scope.generation == 1)
    );

    // Orphaned merged row (`merged_into_scope_hash IS NULL`) reopens cleanly to `Open`.
    let reopen = control::execute_reset(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        WS,
        &sh_orphan,
        "orphan_reopen_1",
        ScopeControlCommand::New,
        now + 6,
    )
    .await
    .unwrap();
    assert!(matches!(reopen, ResetOutcome::Reset { scope, .. } if scope.state == ScopeState::Open));

    // Membership change in an External group tightens `tgt`'s previously-Private `tool_scope` and resets generation.
    let sid_tgt2 = fx
        .core
        .start_scope_session(ScopeSessionRequest {
            ws: WS.into(),
            scope_hash: sh_tgt.clone(),
            generation: 1,
            title: "Tgt2".into(),
            opening: None,
            cwd: String::new(),
            bot: None,
            system_context: None,
            tool_scope: Some(narrow_ts),
            actor: OWNER_USER.into(),
        })
        .await
        .unwrap();
    fx.env
        .store()
        .write(|w| {
            conversation_scopes::set_active_session_if_generation(
                w,
                WS,
                &sh_tgt,
                1,
                Some(&sid_tgt2),
                now + 7,
            )
        })
        .unwrap();
    let tightened = control::handle_membership_changed(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        WS,
        &fx.own_conn,
        &space_id,
        now + 8,
    )
    .await
    .unwrap();
    assert!(tightened >= 1);
    let after_tgt = fx
        .env
        .store()
        .read(|r| conversation_scopes::get(r, WS, &sh_tgt))
        .unwrap()
        .unwrap();
    assert_eq!(after_tgt.generation, 2);
    assert!(after_tgt.tool_scope.unwrap().external_or_unknown);
    assert!(fx.core.ended.lock().unwrap().contains(&sid_tgt2));

    // Enqueueing on merged source lands on terminal target.
    let mid = seed_msg(
        fx.env.store(),
        &space_id,
        "om_merge_enq",
        &fx.owner_acc,
        Some("thr_src"),
        None,
        None,
        "/a routed via merge",
        json!([]),
        now + 9,
    );
    let enq = queue::enqueue_turn_for_input(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        &ScopeTurnInput {
            ws: WS.into(),
            connection_id: fx.own_conn.clone(),
            space_id,
            space_name: "Merge".into(),
            message_id: mid,
            external_id: "om_merge_enq".into(),
            scope_ref: ref_src,
            owner_user_id: OWNER_USER.into(),
            tool_scope: None,
            instruction: "routed via merge".into(),
            primary_item_id: None,
        },
        now + 10,
    )
    .await
    .unwrap();
    assert!(matches!(enq, EnqueueOutcome::Queued { scope, .. } if scope.scope_hash == sh_tgt));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cumulative_disclosure_is_lock_free_and_fails_closed_on_toctou_and_truncation() {
    let fx = build_fixture().await;
    let now = fx.env.clock.now();
    let space_id = sync_group(&fx, "oc_disc_1", now).await;
    let scope_ref = ConversationScopeRef::im_topic(WS, &space_id, "thr_disc");
    let scope = fx
        .env
        .store()
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &scope_ref,
                    title: Some("Disc"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )
        })
        .unwrap()
        .scope;

    // Turn 1 records foreground knowledge.
    let k1 = sample_knowledge("k1", "confidential fact from turn 1");
    assert_eq!(
        disclosure::record_foreground_knowledge_entry(
            fx.env.store(),
            WS,
            &scope.scope_hash,
            0,
            &k1,
            now + 1,
        )
        .unwrap(),
        ForegroundKnowledgeDecision::Continue
    );

    // Pause async check to prove concurrent `store.write` does NOT block AND triggers TOCTOU drift -> Drafted.
    let m2 = seed_msg(
        fx.env.store(),
        &space_id,
        "om_d2",
        &fx.owner_acc,
        Some("thr_disc"),
        None,
        None,
        "/a summarize",
        json!([]),
        now + 2,
    );
    let t2 = fx
        .env
        .store()
        .write(|w| -> steve_store::Result<_> {
            let t = conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &scope.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: &m2,
                    trigger_external_id: Some("om_d2"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now + 2,
                },
            )?;
            conversation_scopes::transition_turn_status(
                w,
                WS,
                &t.id,
                TurnStatus::Queued,
                0,
                TurnStatus::Running,
                None,
                None,
            )?;
            Ok(t)
        })
        .unwrap();

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    fx.check.push(CheckAction::Paused {
        entered: entered.clone(),
        release: release.clone(),
        verdict: Verdict::Pass,
    });
    let ch_bg = fx.ch.clone();
    let core_bg = fx.core.clone();
    let sh = scope.scope_hash.clone();
    let t2_id = t2.id.clone();
    let fin = tokio::spawn(async move {
        queue::complete_running_turn_with_reply(
            ch_bg.scope_runtime(),
            &ch_bg,
            core_bg,
            WS,
            &sh,
            &t2_id,
            0,
            "candidate reply",
            now + 3,
        )
        .await
    });
    entered.notified().await;

    // Concurrent `store.write` succeeds immediately while `outbound::check` awaits.
    let k2 = sample_knowledge("k2", "concurrently appended knowledge");
    assert_eq!(
        disclosure::record_foreground_knowledge_entry(
            fx.env.store(),
            WS,
            &scope.scope_hash,
            0,
            &k2,
            now + 3,
        )
        .unwrap(),
        ForegroundKnowledgeDecision::Continue
    );
    release.notify_waiters();
    let out = fin.await.unwrap().unwrap();
    assert!(matches!(
        out,
        TurnCompletionOutcome::Drafted {
            reason: "toctou_drift",
            ..
        }
    ));
    assert_eq!(fx.check.seen_knowledge.lock().unwrap()[0].len(), 1);
    assert_eq!(
        fx.check.seen_knowledge.lock().unwrap()[0][0].source_id,
        "k1"
    );

    // Reaching 256 foreground entries triggers `knowledge_truncated = 1` and skips straight to Drafted.
    for i in 2..MAX_KNOWLEDGE_RECORDS_PER_GENERATION {
        let k = sample_knowledge(&format!("k_{i}"), &format!("fact {i}"));
        let d = disclosure::record_foreground_knowledge_entry(
            fx.env.store(),
            WS,
            &scope.scope_hash,
            0,
            &k,
            now + 4,
        )
        .unwrap();
        assert_eq!(d, ForegroundKnowledgeDecision::Continue);
    }
    let overflow = sample_knowledge("k_overflow", "fact overflow");
    assert_eq!(
        disclosure::record_foreground_knowledge_entry(
            fx.env.store(),
            WS,
            &scope.scope_hash,
            0,
            &overflow,
            now + 5,
        )
        .unwrap(),
        ForegroundKnowledgeDecision::Truncated
    );
    let m3 = seed_msg(
        fx.env.store(),
        &space_id,
        "om_d3",
        &fx.owner_acc,
        Some("thr_disc"),
        None,
        None,
        "/a after cap",
        json!([]),
        now + 6,
    );
    let t3 = fx
        .env
        .store()
        .write(|w| -> steve_store::Result<_> {
            let t = conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &scope.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: &m3,
                    trigger_external_id: Some("om_d3"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now + 6,
                },
            )?;
            conversation_scopes::transition_turn_status(
                w,
                WS,
                &t.id,
                TurnStatus::Queued,
                0,
                TurnStatus::Running,
                None,
                None,
            )?;
            Ok(t)
        })
        .unwrap();
    let trunc_out = queue::complete_running_turn_with_reply(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        WS,
        &scope.scope_hash,
        &t3.id,
        0,
        "truncated candidate",
        now + 7,
    )
    .await
    .unwrap();
    assert!(matches!(
        trunc_out,
        TurnCompletionOutcome::Drafted {
            reason: "knowledge_truncated",
            ..
        }
    ));
    assert_eq!(
        fx.env
            .store()
            .read(|r| conversation_scopes::get_turn(r, WS, &t3.id))
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Drafted
    );
}

#[tokio::test(start_paused = true)]
async fn disclosure_timeout_and_unchecked_fail_closed_to_draft() {
    let fx = build_fixture().await;
    let now = fx.env.clock.now();
    let space_id = sync_group(&fx, "oc_disc_to", now).await;
    let scope_ref = ConversationScopeRef::im_topic(WS, &space_id, "thr_to");
    let scope = fx
        .env
        .store()
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &scope_ref,
                    title: Some("Timeout"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )
        })
        .unwrap()
        .scope;

    for (ext, action, expected_reason) in [
        ("om_to_1", CheckAction::Hang, "timeout"),
        (
            "om_to_2",
            CheckAction::Immediate(Verdict::Unchecked),
            "unchecked",
        ),
        ("om_to_3", CheckAction::Immediate(Verdict::Leak), "leak"),
    ] {
        let mid = seed_msg(
            fx.env.store(),
            &space_id,
            ext,
            &fx.owner_acc,
            Some("thr_to"),
            None,
            None,
            "/a check",
            json!([]),
            now + 1,
        );
        let t = fx
            .env
            .store()
            .write(|w| -> steve_store::Result<_> {
                let t = conversation_scopes::enqueue_turn(
                    w,
                    WS,
                    &NewScopeTurn {
                        scope_hash: &scope.scope_hash,
                        generation: 0,
                        turn_seq: None,
                        trigger_message_id: &mid,
                        trigger_external_id: Some(ext),
                        route_kind: TurnRouteKind::Answer,
                        target_item_id: None,
                        reaction_emoji: None,
                        now_ms: now + 1,
                    },
                )?;
                conversation_scopes::transition_turn_status(
                    w,
                    WS,
                    &t.id,
                    TurnStatus::Queued,
                    0,
                    TurnStatus::Running,
                    None,
                    None,
                )?;
                Ok(t)
            })
            .unwrap();
        fx.check.push(action);
        let out = queue::complete_running_turn_with_reply(
            fx.ch.scope_runtime(),
            &fx.ch,
            fx.core.clone(),
            WS,
            &scope.scope_hash,
            &t.id,
            0,
            "reply body",
            now + 2,
        )
        .await
        .unwrap();
        assert!(
            matches!(out, TurnCompletionOutcome::Drafted { reason, .. } if reason == expected_reason),
            "expected Drafted({expected_reason}), got {out:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_recovery_and_idle_expiry_sweep() {
    let fx = build_fixture().await;
    let now = fx.env.clock.now();
    let space_id = sync_group(&fx, "oc_rec_1", now).await;
    let ref_rec = ConversationScopeRef::im_topic(WS, &space_id, "thr_rec");
    let ref_idle = ConversationScopeRef::im_topic(WS, &space_id, "thr_idle");

    let dead_sid = fx
        .core
        .start_scope_session(ScopeSessionRequest {
            ws: WS.into(),
            scope_hash: scope_hash(&ref_rec).unwrap(),
            generation: 0,
            title: "Dead".into(),
            opening: None,
            cwd: String::new(),
            bot: None,
            system_context: None,
            tool_scope: None,
            actor: OWNER_USER.into(),
        })
        .await
        .unwrap();
    fx.core.end_scope_session(WS, &dead_sid).await.unwrap();

    let idle_sid = fx
        .core
        .start_scope_session(ScopeSessionRequest {
            ws: WS.into(),
            scope_hash: scope_hash(&ref_idle).unwrap(),
            generation: 0,
            title: "Idle".into(),
            opening: None,
            cwd: String::new(),
            bot: None,
            system_context: None,
            tool_scope: None,
            actor: OWNER_USER.into(),
        })
        .await
        .unwrap();

    let m_q1 = seed_msg(
        fx.env.store(),
        &space_id,
        "om_rq_1",
        &fx.owner_acc,
        Some("thr_rec"),
        None,
        None,
        "first queued",
        json!([]),
        now + 2,
    );
    let m_q2 = seed_msg(
        fx.env.store(),
        &space_id,
        "om_rq_2",
        &fx.owner_acc,
        Some("thr_rec"),
        None,
        None,
        "second queued",
        json!([]),
        now + 3,
    );

    let (sh_rec, sh_idle, t_dead, t_q1, t_q2, t_stale_running) = fx
        .env
        .store()
        .write(|w| -> steve_store::Result<_> {
            let s_rec = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_rec,
                    title: Some("Rec"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )?
            .scope;
            let stale_r = conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &s_rec.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "m_stale_r",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now,
                },
            )?;
            conversation_scopes::transition_turn_status(
                w,
                WS,
                &stale_r.id,
                TurnStatus::Queued,
                0,
                TurnStatus::Running,
                None,
                None,
            )?;
            let mh = mutation_hash(&s_rec.scope_hash, "rec_reset").unwrap();
            let _ = conversation_scopes::reset_generation(
                w,
                WS,
                &conversation_scopes::ResetGeneration {
                    scope_hash: &s_rec.scope_hash,
                    mutation_hash: &mh,
                    suffix_tail: UUID_1,
                    now_ms: now + 1,
                },
            )?;
            conversation_scopes::set_active_session_if_generation(
                w,
                WS,
                &s_rec.scope_hash,
                1,
                Some(&dead_sid),
                now + 1,
            )?;
            let dead_t = conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &s_rec.scope_hash,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: "m_dead_r",
                    trigger_external_id: None,
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now + 1,
                },
            )?;
            conversation_scopes::transition_turn_status(
                w,
                WS,
                &dead_t.id,
                TurnStatus::Queued,
                1,
                TurnStatus::Running,
                None,
                None,
            )?;
            let q1 = conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &s_rec.scope_hash,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: &m_q1,
                    trigger_external_id: Some("om_rq_1"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now + 2,
                },
            )?;
            let q2 = conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &s_rec.scope_hash,
                    generation: 1,
                    turn_seq: None,
                    trigger_message_id: &m_q2,
                    trigger_external_id: Some("om_rq_2"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now + 3,
                },
            )?;
            let s_idle = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &ref_idle,
                    title: Some("Idle"),
                    connection_id: Some(&fx.own_conn),
                    owner_user_id: OWNER_USER,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )?
            .scope;
            conversation_scopes::set_active_session_if_generation(
                w,
                WS,
                &s_idle.scope_hash,
                0,
                Some(&idle_sid),
                now,
            )?;
            Ok((
                s_rec.scope_hash,
                s_idle.scope_hash,
                dead_t.id,
                q1.id,
                q2.id,
                stale_r.id,
            ))
        })
        .unwrap();

    let rec_report =
        recovery::recover_on_startup(fx.ch.scope_runtime(), &fx.ch, fx.core.clone(), now + 10)
            .await
            .unwrap();
    assert_eq!(rec_report.cancelled_stale, 1);
    assert_eq!(rec_report.failed_orphaned, 1);
    assert_eq!(rec_report.dispatched, 1);
    assert_eq!(
        fx.env
            .store()
            .read(|r| conversation_scopes::get_turn(r, WS, &t_stale_running))
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Cancelled
    );
    assert_eq!(
        fx.env
            .store()
            .read(|r| conversation_scopes::get_turn(r, WS, &t_dead))
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Failed
    );
    // Earliest FIFO turn (q1) dispatched; q2 waits in `conversation_scope_turns` (single active turn).
    assert_eq!(
        fx.env
            .store()
            .read(|r| conversation_scopes::get_turn(r, WS, &t_q1))
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Running
    );
    assert_eq!(
        fx.env
            .store()
            .read(|r| conversation_scopes::get_turn(r, WS, &t_q2))
            .unwrap()
            .unwrap()
            .status,
        TurnStatus::Queued
    );
    let _ = (sh_rec, &fx.driver);

    // 24 h idle expiry transitions `thr_idle` to `expired` and ends its session.
    let exp_at = now + SCOPE_IDLE_TIMEOUT_MS + 1;
    let exp_report =
        recovery::expire_idle_scopes_once(fx.ch.scope_runtime(), &fx.ch, fx.core.clone(), exp_at)
            .await
            .unwrap();
    assert!(exp_report.expired >= 1);
    assert!(exp_report.ended_sessions >= 1);
    assert!(fx.core.ended.lock().unwrap().contains(&idle_sid));
    let expired = fx
        .env
        .store()
        .read(|r| conversation_scopes::get(r, WS, &sh_idle))
        .unwrap()
        .unwrap();
    assert_eq!(expired.state, ScopeState::Expired);
    assert_eq!(expired.active_session_id, None);

    // Re-enqueueing on the expired scope opens generation 1 instead of reusing `idle_sid`.
    let m_reopen = seed_msg(
        fx.env.store(),
        &space_id,
        "om_reopen_1",
        &fx.owner_acc,
        Some("thr_idle"),
        None,
        None,
        "/a wake up",
        json!([]),
        exp_at + 1,
    );
    let reopened = queue::enqueue_turn_for_input(
        fx.ch.scope_runtime(),
        &fx.ch,
        fx.core.clone(),
        &ScopeTurnInput {
            ws: WS.into(),
            connection_id: fx.own_conn.clone(),
            space_id,
            space_name: "Rec".into(),
            message_id: m_reopen,
            external_id: "om_reopen_1".into(),
            scope_ref: ref_idle,
            owner_user_id: OWNER_USER.into(),
            tool_scope: None,
            instruction: "wake up".into(),
            primary_item_id: None,
        },
        exp_at + 2,
    )
    .await
    .unwrap();
    assert!(
        matches!(reopened, EnqueueOutcome::Queued { scope, .. } if scope.state == ScopeState::Open && scope.generation == 1 && scope.active_session_id.is_none())
    );

    // Suppress unused helper guard if runtime scope check passes.
    let _ = ScopeRuntime::new();
    let _ = (ScopeKind::Topic, ScopeSurface::Channel);
}
