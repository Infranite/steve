//! Wired `steve-hub` regression tests for item-less read-only foreground conversation scope
//! sessions (#1267 r2):
//! 1. Real `RoutedRuntime::can_run_scope_choice` never looks up an empty item row.
//! 2. Real `node_binding::plan` & `remote_plan` yield `PrepareKind::Scratch` + forced
//!    `PermissionMode::Plan` while keeping ordinary `item_id = None` sessions at `Err(NoItem)` and
//!    rejecting stale-generation scope sessions with `Err(NotHere)`.
//! 3. Real `approval::Catalog::desired` permanently forces `PermissionMode::Plan` even over Bot
//!    `full_access` / workspace `ApprovalMode::Auto`, and remains `Plan` after `/new` clears
//!    `active_session_id`.
//! 4. Real assembled `ToolService::{registry, session_catalog, call}` enforces `CommandToolScope`
//!    (`SpaceOnly` vs `FullReadOnly`, `owner_only`, `has_cal_read`, blocks write tools), persists
//!    N3 `KnowledgeUse` rows into `conversation_scope_knowledge` and feeds cross-turn disclosure,
//!    and permanently denies stale-generation scope sessions fail-closed after `reset_generation`.
//! 5. Real `steve_transcript::of_node` projected `steve.v1` events (multi-chunk assistant, thought,
//!    user, >200 rows, tool preamble discard, late update preservation) flow through
//!    `ScopeRuntime::handle_session_event` cleanly.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use steve_channels::fake::channel::FakeChannel;
use steve_channels::fake::v2::{CapabilityProfile, DEFAULT_OWNER_ID, FakeChannelDriver};
use steve_channels::scope_runtime::disclosure::{
    DisclosureDecision, ForegroundKnowledgeDecision, check_cumulative_disclosure,
    record_foreground_knowledge_entry,
};
use steve_channels::{Channels, v2_session};
use steve_core::AgentRuntime;
use steve_flow::{
    Core, FlowSetup, ItemRequest, LinearExecutor, ScopeSessionError, ScopeSessionRequest,
};
use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
use steve_modules::outbound::{
    Audience, CheckCx, CheckResult, KnowledgeUse, OutboundCheck, Verdict,
};
use steve_modules::testkit::{ME, TestEnv, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_node_api::{
    CallId, EventBody, HarnessChoice, PermissionMode, PrepareKind, Role, ToolCategory, ToolOrigin,
    ToolPhase, ToolView,
};
use steve_store::account_rows::NewAccount;
use steve_store::channel_message_repo::ingress::{self, NewInbound};
use steve_store::conversation_scopes::{
    self, NewScopeTurn, OpenScope, ResetGeneration, TurnRouteKind, TurnStatus,
};
use steve_store::{ConnRow, HealthState, NewBot, NewSession, Store};
use steve_types::{
    ApprovalMode, CommandBoundary, CommandToolScope, CommandToolTier, ConversationScopeRef, Level,
    mutation_hash,
};

use super::approval::ApprovalModes;
use super::node_binding::{self, Unbound};
use super::tool_service::Reach;

const UUID_G1: &str = "550e8400-e29b-41d4-a716-446655440701";

fn assemble_test_hub(port: u16) -> (tempfile::TempDir, super::Wired) {
    steve_modules::net::forbid_in_this_process();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("hub");
    let vars: HashMap<&str, String> = [
        ("HOME", dir.path().display().to_string()),
        ("STEVE_HOME", home.display().to_string()),
        ("STEVE_PORT", port.to_string()),
        ("STEVE_NO_RESUME", "1".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_BACKUP", "off".into()),
        (
            "STEVE_REPO",
            dir.path().join("no-repo").display().to_string(),
        ),
        (
            "STEVE_WEB_DIR",
            dir.path().join("no-web").display().to_string(),
        ),
        ("CODEX_HOME", dir.path().join("codex").display().to_string()),
    ]
    .into_iter()
    .collect();
    let get = move |k: &str| {
        vars.get(k).cloned().or_else(|| {
            k.starts_with("STEVE_ADAPTER_")
                .then(|| "/usr/bin/false".into())
        })
    };
    let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
    for path in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(path).unwrap();
    }
    let bus = crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(cfg.cache)));
    let wired = super::wire_with(&cfg, &bus, Arc::new(get)).unwrap();
    (dir, wired)
}

fn seed_scope_and_session(
    store: &Store,
    bot_id: &str,
    space_id: &str,
    thread_key: &str,
    tool_scope: &CommandToolScope,
    now_ms: i64,
) -> (String, steve_store::Session) {
    let scope_ref = ConversationScopeRef::im_topic(tool_scope.ws.as_str(), space_id, thread_key);
    let scope = store
        .write(|w| {
            conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &scope_ref,
                    title: Some("Wired scope"),
                    connection_id: Some(&tool_scope.connection_id),
                    owner_user_id: &tool_scope.user_id,
                    parent_scope_hash: None,
                    tool_scope: Some(tool_scope),
                    now_ms,
                },
            )
        })
        .unwrap()
        .scope;
    let session = store
        .sessions()
        .create(&NewSession {
            workspace_id: tool_scope.ws.clone(),
            item_id: None,
            cycle: 1,
            bot_id: Some(bot_id.into()),
            harness: "codex".into(),
            model: None,
            reasoning_effort: Default::default(),
            cwd: "/etc".into(),
            title: "Scope session".into(),
            token: format!("tok_{thread_key}"),
        })
        .unwrap();
    store
        .events()
        .add(
            &session.id,
            "system",
            json!({
                "scope_session": true,
                "scope_hash": scope.scope_hash,
                "generation": scope.generation,
                "read_only": true,
                "tool_scope": tool_scope,
            }),
        )
        .unwrap();
    store
        .write(|w| {
            let bound = conversation_scopes::set_active_session_if_generation(
                w,
                &tool_scope.ws,
                &scope.scope_hash,
                scope.generation,
                Some(&session.id),
                now_ms + 1,
            )?;
            assert!(bound);
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    (scope.scope_hash, session)
}

#[tokio::test]
async fn scope_session_routed_runtime_binding_approval_tool_scope_and_knowledge_e2e() {
    let (_dir, wired) = assemble_test_hub(18991);
    let store = wired.tool_service.extra.store.clone();
    let now = 5_000_000_i64;
    store.ensure_workspace().unwrap();
    let owner_id = store
        .users()
        .create("u_owner", "Owner", None, "owner")
        .unwrap();
    let cur_policy = store
        .read(|r| steve_store::approval::policy(r, steve_store::WS))
        .unwrap();
    store
        .write(|w| {
            steve_store::approval::set(
                w,
                steve_store::WS,
                &owner_id,
                cur_policy.revision,
                ApprovalMode::Auto,
                cur_policy.preauthorized,
            )?;
            steve_store::Systems(w).upsert_declared("ext_ws", "Ext", "ext_ws", now)?;
            let owner_party = steve_store::Contacts::new(w).insert(
                steve_store::WS,
                &steve_store::NewParty::new("contact", "Owner", &owner_id),
            )?;
            let owner_acc = steve_store::Accounts(w).insert(
                steve_store::WS,
                &NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: owner_party.id,
                    kind: "personal".into(),
                    handle: "fake-realm-1:id:owner_wired".into(),
                    handle_display: "Owner".into(),
                    display_name: "Owner".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            steve_store::Connections(w).insert(&ConnRow {
                id: "conn_1".into(),
                workspace_id: steve_store::WS.into(),
                account_id: owner_acc.id,
                adapter: "ext_ws".into(),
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
                created_by: owner_id.clone(),
                revision: 1,
                created: now,
                updated: now,
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let bot = store
        .bots()
        .create(
            steve_store::WS,
            &NewBot {
                name: "FullAccessBot".into(),
                harness: "codex".into(),
                perm_mode: Some("full_access".into()),
                ..Default::default()
            },
            "u_owner",
        )
        .unwrap()
        .unwrap();
    let disabled_bot = store
        .bots()
        .create(
            steve_store::WS,
            &NewBot {
                name: "DisabledBot".into(),
                harness: "codex".into(),
                ..Default::default()
            },
            "u_owner",
        )
        .unwrap()
        .unwrap();
    store
        .bots()
        .patch(
            &disabled_bot.id,
            &steve_store::BotPatch {
                enabled: Some(false),
                ..Default::default()
            },
            "u_owner",
        )
        .unwrap();
    store
        .items()
        .create(
            steve_store::WS,
            &steve_store::NewItem {
                title: "QuarterlyBudgetNeedle".into(),
                goal: "Verify read-only scope search".into(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
                requested_by: Some(owner_id.clone()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: owner_id.clone(),
                    },
                },
            },
        )
        .unwrap()
        .expect("item created");

    // P0-1: RoutedRuntime::can_run_scope_choice checks workspace bot & node instead of items().get("").
    let host = Arc::new(super::core::HubHost {
        store: store.clone(),
        data_dir: _dir.path().to_path_buf(),
        core: Default::default(),
        flow: Default::default(),
        approval: Default::default(),
        local_node: Default::default(),
    });
    let routed = super::core::RoutedRuntime {
        node: None,
        fleet: None,
        store: store.clone(),
        host,
        workspaces: super::workspaces::Workspaces::new(store.clone(), None, None, vec![]),
        worktrees: None,
        dispatch_harnesses: None,
    };
    let choice = HarnessChoice {
        harness: "codex".into(),
        model: None,
        effort: None,
    };
    let check_res = routed.can_run_scope_choice(steve_store::WS, &bot.id, &choice);
    assert!(
        !matches!(
            &check_res,
            Err(steve_core::CoreError::Store(
                steve_store::StoreError::NotFound("Item")
            ))
        ),
        "must not query empty item row, got {check_res:?}"
    );
    let disabled_err = routed
        .can_run_scope_choice(steve_store::WS, &disabled_bot.id, &choice)
        .unwrap_err();
    assert!(
        matches!(disabled_err, steve_core::CoreError::Placement(_)),
        "disabled bot must fail placement, got {disabled_err:?}"
    );

    let ts_space_only = CommandToolScope {
        tier: CommandToolTier::SpaceOnly,
        boundary: CommandBoundary::External,
        space_disclosure: Level::Conclusion,
        ws: steve_store::WS.into(),
        space_id: "spc_ext".into(),
        connection_id: "conn_1".into(),
        user_id: owner_id.clone(),
        owner_only: false,
        has_cal_read: false,
        external_or_unknown: true,
    };
    let ts_group_ro = CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::Internal,
        space_disclosure: Level::Conclusion,
        ws: steve_store::WS.into(),
        space_id: "spc_int".into(),
        connection_id: "conn_1".into(),
        user_id: owner_id.clone(),
        owner_only: false,
        has_cal_read: false,
        external_or_unknown: false,
    };
    let ts_private_ro = CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::Private,
        space_disclosure: Level::Public,
        ws: steve_store::WS.into(),
        space_id: "spc_priv".into(),
        connection_id: "conn_1".into(),
        user_id: owner_id.clone(),
        owner_only: true,
        has_cal_read: true,
        external_or_unknown: false,
    };

    let (sh_ext, sess_ext) =
        seed_scope_and_session(&store, &bot.id, "spc_ext", "th_ext", &ts_space_only, now);
    let (sh_int, sess_int) =
        seed_scope_and_session(&store, &bot.id, "spc_int", "th_int", &ts_group_ro, now);
    let (_sh_priv, sess_priv) =
        seed_scope_and_session(&store, &bot.id, "spc_priv", "th_priv", &ts_private_ro, now);

    // Ordinary item-less session stays `Err(Unbound::NoItem)`.
    let plain = store
        .sessions()
        .create(&NewSession {
            workspace_id: steve_store::WS.into(),
            item_id: None,
            cycle: 1,
            bot_id: Some(bot.id.clone()),
            harness: "codex".into(),
            title: "Ordinary itemless".into(),
            token: "tok_plain".into(),
            ..Default::default()
        })
        .unwrap();
    let deny_all = |_: &steve_node_api::RootPath| false;
    assert!(matches!(
        node_binding::plan(&store, &plain.id, Some("full_access"), &deny_all, None),
        Err(Unbound::NoItem)
    ));

    // P0-1: Scope session plans as `PrepareKind::Scratch` with isolated resource and forced `Plan`.
    let local_plan =
        node_binding::plan(&store, &sess_int.id, Some("full_access"), &deny_all, None).unwrap();
    assert_eq!(local_plan.prepare, PrepareKind::Scratch);
    assert_eq!(
        local_plan.resource,
        format!("scope:{sh_int}:0:{}", sess_int.id)
    );
    assert_eq!(local_plan.policy.permissions, PermissionMode::Plan);

    let remote_plan = node_binding::remote_plan(
        &store,
        "nod_remote",
        &sess_int.id,
        Some("full_access"),
        None,
    )
    .unwrap();
    assert_eq!(remote_plan.prepare, PrepareKind::Scratch);
    assert_eq!(
        remote_plan.resource,
        format!("scope:{sh_int}:0:{}", sess_int.id)
    );
    assert_eq!(remote_plan.policy.permissions, PermissionMode::Plan);

    // P0-2: approval::Catalog::desired forces `PermissionMode::Plan` over Bot `full_access` and
    // workspace `ApprovalMode::Auto`.
    let approval = ApprovalModes::default();
    let desired_before = approval.desired(&store, &sess_int.id).unwrap().unwrap();
    assert_eq!(desired_before.mode, PermissionMode::Plan);

    // SpaceOnly exposes the 3 `steve_im_*` tools plus `steve_scope_send` (never `steve_scope_spawn_task`).
    let ext_reg = wired.tool_service.registry(&sess_ext, Reach::All).await;
    let mut ext_names: Vec<String> = ext_reg.entries.iter().map(|e| e.name.clone()).collect();
    ext_names.sort();
    assert_eq!(
        ext_names,
        vec![
            "steve_im_history",
            "steve_im_media",
            "steve_im_thread",
            "steve_scope_send",
        ]
    );
    assert!(
        wired
            .tool_service
            .call(
                sess_ext.clone(),
                "steve_items_search",
                json!({"query": "Quarterly"})
            )
            .await
            .is_err()
    );
    assert!(
        wired
            .tool_service
            .call(
                sess_ext.clone(),
                "steve_tools_search",
                json!({"query": "item"})
            )
            .await
            .is_err()
    );
    let _ = sh_ext;

    // P0-2: FullReadOnly with `owner_only = false, has_cal_read = false` hides & blocks secret/calendar/write tools.
    let int_reg = wired.tool_service.registry(&sess_int, Reach::All).await;
    assert!(
        !int_reg
            .entries
            .iter()
            .any(|e| e.name == "steve_secret_list")
    );
    assert!(
        !int_reg
            .entries
            .iter()
            .any(|e| steve_calendar::tools::handles(&e.name))
    );
    assert!(!int_reg.entries.iter().any(|e| {
        !e.read_only
            && !matches!(
                e.name.as_str(),
                "steve_tool_call" | "steve_scope_send" | "steve_scope_spawn_task"
            )
    }));
    assert!(
        wired
            .tool_service
            .call(sess_int.clone(), "steve_secret_list", json!({}))
            .await
            .is_err()
    );
    assert!(
        wired
            .tool_service
            .call(
                sess_int.clone(),
                "steve_item_create",
                json!({"title": "nope"})
            )
            .await
            .is_err()
    );

    // FullReadOnly with `owner_only = true, has_cal_read = true` unlocks read-only secret list & calendar, never writes.
    let priv_reg = wired.tool_service.registry(&sess_priv, Reach::All).await;
    assert!(
        priv_reg
            .entries
            .iter()
            .any(|e| e.name == "steve_secret_list")
    );
    assert!(
        priv_reg
            .entries
            .iter()
            .any(|e| steve_calendar::tools::handles(&e.name))
    );
    assert!(!priv_reg.entries.iter().any(|e| {
        !e.read_only
            && !matches!(
                e.name.as_str(),
                "steve_tool_call" | "steve_scope_send" | "steve_scope_spawn_task"
            )
    }));

    // P0-3: Successful read tool call persists N3 `KnowledgeUse` onto `(ws, scope_hash, gen)`.
    let search_out = wired
        .tool_service
        .call(
            sess_int.clone(),
            "steve_items_search",
            json!({"query": "QuarterlyBudgetNeedle"}),
        )
        .await
        .expect("read-only item search permitted");
    assert!(
        search_out.contains("QuarterlyBudgetNeedle"),
        "got {search_out}"
    );
    let stored_k = store
        .read(|r| conversation_scopes::list_foreground_knowledge(r, steve_store::WS, &sh_int, 0))
        .unwrap();
    assert_eq!(stored_k.len(), 1);
    assert_eq!(stored_k[0].record.source_type, "tool_result");
    assert_eq!(stored_k[0].record.level, Level::Reasoning);
    assert_eq!(stored_k[0].record.visibility, "private");
    assert!(stored_k[0].record.text.contains("QuarterlyBudgetNeedle"));

    // Verify stale-generation reset permanently locks the old-generation session fail-closed (never
    // falling back to unrestricted Bot permissions or tools even after `active_session_id` clears).
    let mh = mutation_hash(&sh_int, "control:spc_int:new_1").unwrap();
    store
        .write(|w| {
            conversation_scopes::reset_generation(
                w,
                steve_store::WS,
                &ResetGeneration {
                    scope_hash: &sh_int,
                    mutation_hash: &mh,
                    suffix_tail: UUID_G1,
                    now_ms: now + 100,
                },
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    assert_eq!(
        approval
            .desired(&store, &sess_int.id)
            .unwrap()
            .unwrap()
            .mode,
        PermissionMode::Plan
    );
    assert!(matches!(
        node_binding::plan(&store, &sess_int.id, Some("full_access"), &deny_all, None),
        Err(Unbound::NotHere)
    ));
    assert!(
        wired
            .tool_service
            .registry(&sess_int, Reach::All)
            .await
            .entries
            .is_empty()
    );
    assert!(
        wired
            .tool_service
            .call(
                sess_int.clone(),
                "steve_items_search",
                json!({"query": "Quarterly"})
            )
            .await
            .is_err()
    );
    assert!(
        wired
            .tool_service
            .call(
                sess_int.clone(),
                "steve_item_create",
                json!({"title": "escalate"})
            )
            .await
            .is_err()
    );
    let stale_rec = record_foreground_knowledge_entry(
        &store,
        steve_store::WS,
        &sh_int,
        0,
        &KnowledgeUse::from(&stored_k[0].record),
        now + 101,
    )
    .unwrap();
    assert_eq!(stale_rec, ForegroundKnowledgeDecision::AbortStaleGeneration);
}

struct NoopCore;

#[async_trait]
impl Core for NoopCore {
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
        _req: ScopeSessionRequest,
    ) -> Result<String, ScopeSessionError> {
        Err(ScopeSessionError::Unwired)
    }
    async fn send_scope_session_message(
        &self,
        _ws: &str,
        _session_id: &str,
        _text: &str,
        _actor: &str,
    ) -> Result<(), ScopeSessionError> {
        Err(ScopeSessionError::Unwired)
    }
    async fn end_scope_session(
        &self,
        _ws: &str,
        _session_id: &str,
    ) -> Result<(), ScopeSessionError> {
        Err(ScopeSessionError::Unwired)
    }
    async fn spawn_scope_item_task(
        &self,
        _req: steve_flow::SpawnScopeItemTask,
    ) -> Result<steve_flow::ScopeTaskCreated, steve_types::ScopeTaskError> {
        Err(steve_types::ScopeTaskError::Unwired)
    }
    async fn drop_item(
        &self,
        _ws: &str,
        _item_id: &str,
        _actor: &str,
    ) -> Result<(), steve_types::ScopeTaskError> {
        Err(steve_types::ScopeTaskError::Unwired)
    }
    async fn route_scope_turn(
        &self,
        _req: steve_flow::ScopeRouteRequest,
    ) -> Result<steve_flow::ScopeRouteOutcome, steve_flow::ScopeRouteError> {
        Err(steve_flow::ScopeRouteError::Unwired)
    }
}

struct CaptureCheck(Arc<std::sync::Mutex<Vec<Vec<KnowledgeUse>>>>);

#[async_trait]
impl OutboundCheck for CaptureCheck {
    async fn check(
        &self,
        _cx: &CheckCx,
        _audience: &Audience,
        _text: &str,
        knowledge: &[KnowledgeUse],
    ) -> CheckResult {
        self.0.lock().unwrap().push(knowledge.to_vec());
        CheckResult {
            verdict: Verdict::Pass,
            entries: vec![],
            spans: vec![],
            check_model: Some("capture".into()),
            skipped: None,
        }
    }
}

#[tokio::test]
async fn steve_transcript_of_node_events_and_cross_turn_disclosure_flow() {
    let captured = Arc::new(std::sync::Mutex::new(Vec::<Vec<KnowledgeUse>>::new()));
    let core: Arc<dyn Core> = Arc::new(NoopCore);
    let flow_setup = FlowSetup::new(core.clone());
    let cap_clone = captured.clone();
    let env = TestEnv::new(|r| {
        flow_setup.register(r);
        connections::register(r);
        r.outbound_check(Box::new(CaptureCheck(cap_clone)));
    });
    let now = 6_000_000_i64;
    let keys = tempfile::tempdir().unwrap();
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path().join("k")).unwrap()),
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
        .scope_runtime(Arc::new(steve_channels::scope_runtime::ScopeRuntime::new()))
        .build();
    let (conn_id, owner_acc) = env
        .store()
        .write(|w| -> steve_store::Result<_> {
            let me = steve_modules::contacts::service::ensure_base(w, &caller(WS, ME)).unwrap();
            let peer = steve_store::Contacts::new(w)
                .insert(WS, &steve_store::NewParty::new("contact", "Colleague", ME))?;
            steve_store::Systems(w).upsert_declared("ext_ws", "Ext", "ext_ws", now)?;
            let owner_acc = steve_store::Accounts(w).insert(
                WS,
                &NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: me.id,
                    kind: "personal".into(),
                    handle: format!("fake-realm-1:id:{DEFAULT_OWNER_ID}"),
                    handle_display: "Owner".into(),
                    display_name: "Owner".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let _bot_acc = steve_store::Accounts(w).insert(
                WS,
                &NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: peer.id,
                    kind: "app_bot".into(),
                    handle: "r:id:bot".into(),
                    handle_display: "Bot".into(),
                    display_name: "Bot".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let conn_id = "conn_tr_e2e".to_string();
            steve_store::Connections(w).insert(&ConnRow {
                id: conn_id.clone(),
                workspace_id: WS.into(),
                account_id: owner_acc.id.clone(),
                adapter: "ext_ws".into(),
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
                created_by: ME.into(),
                revision: 1,
                created: now,
                updated: now,
            })?;
            steve_store::channel_spaces::account_settings::initialize(
                w,
                WS,
                &conn_id,
                steve_channels::spaces::Mode::Own.code(),
                &json!([]),
                now,
            )?;
            Ok((conn_id, owner_acc.id))
        })
        .unwrap();
    let driver = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let bound =
        v2_session::register_v2_driver(&ch, WS, &conn_id, driver.clone(), Duration::from_secs(5))
            .await
            .unwrap();
    let remote_id =
        steve_channel_api::RemoteSpaceId::new(steve_channels::fake::v2::DEFAULT_GROUP_SPACE);
    driver.seed_history_message(steve_channel_api::MessageCreatedEvent {
        locator: steve_channel_api::MessageLocator::from_platform(
            remote_id.clone(),
            steve_channel_api::PlatformMessageId::new("om_tr_e2e_1"),
        ),
        thread_id: Some(steve_channel_api::ThreadId::new("th_1")),
        root_locator: None,
        reply_to: None,
        sender: steve_channel_api::PrincipalRef::human(DEFAULT_OWNER_ID, "Owner"),
        actor_origin: steve_channel_api::ActorOrigin::SelfManual,
        content: steve_channel_api::MessageContent::plain("/a summarize"),
        created_at: steve_channel_api::TimestampMs::new(now),
        edited_at: None,
        mentions_self: false,
        is_backfill: false,
        reactions: vec![],
        deleted: None,
    });
    let space_id = match steve_channels::inbound_v2::handle_envelope(
        &ch,
        WS,
        &bound,
        steve_channel_api::InboundEnvelope {
            event_id: steve_channel_api::EventId::new("ev_sync_grp_tr_e2e"),
            cursor: None,
            occurred_at: steve_channel_api::TimestampMs::new(now),
            time_precision_ms: 1,
            received_at: steve_channel_api::TimestampMs::new(now),
            payload: steve_channel_api::InboundEvent::SpaceUpdated(
                steve_channel_api::SpaceUpdatedEvent {
                    space_id: remote_id.clone(),
                    change: steve_channel_api::SpaceChangeKind::MetadataChanged,
                    metadata: Some(steve_channel_api::SpaceMetadata {
                        space_id: remote_id,
                        kind: steve_channel_api::SpaceKind::Group,
                        name: "Group".into(),
                        topic: None,
                        avatar_url: None,
                        avatar_asset_id: None,
                        member_count: Some(3),
                        human_member_count: Some(3),
                        bot_member_count: None,
                        external_boundary: steve_channel_api::ExternalBoundary::HasExternal,
                        shared_space_key: None,
                        archived: false,
                        native_url: None,
                    }),
                },
            ),
        },
    )
    .await
    .unwrap()
    {
        steve_channels::inbound_v2::InboundV2Outcome::SpaceSynced { space_id } => space_id,
        other => panic!("unexpected sync outcome: {other:?}"),
    };
    let sh = env
        .store()
        .write(|w| -> steve_store::Result<String> {
            let msg_id = ingress::insert(
                w,
                &NewInbound {
                    ws: WS,
                    space_id: &space_id,
                    external_id: "om_tr_e2e_1",
                    thread_key: Some("th_1"),
                    reply_to: None,
                    root_id: None,
                    sender_account_id: Some(&owner_acc),
                    sender_party_id: None,
                    text: "/a summarize",
                    attachments: &json!([]),
                    mentions: &json!([]),
                    created: now,
                    content_key: None,
                    fallback_from: None,
                    history: None,
                    seen_by: 0,
                },
            )?
            .unwrap();
            let scope_ref = ConversationScopeRef::im_topic(WS, &space_id, "th_1");
            let scope = conversation_scopes::open_or_get(
                w,
                &OpenScope {
                    scope_ref: &scope_ref,
                    title: Some("Group"),
                    connection_id: Some(&conn_id),
                    owner_user_id: ME,
                    parent_scope_hash: None,
                    tool_scope: None,
                    now_ms: now,
                },
            )?
            .scope;
            let turn = conversation_scopes::enqueue_turn(
                w,
                WS,
                &NewScopeTurn {
                    scope_hash: &scope.scope_hash,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: &msg_id,
                    trigger_external_id: Some("om_tr_e2e_1"),
                    route_kind: TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now,
                },
            )?;
            conversation_scopes::transition_turn_status(
                w,
                WS,
                &turn.id,
                TurnStatus::Queued,
                0,
                TurnStatus::Running,
                None,
                None,
            )?;
            Ok(scope.scope_hash)
        })
        .unwrap();
    let session = env
        .store()
        .sessions()
        .create(&NewSession {
            workspace_id: WS.into(),
            item_id: None,
            cycle: 1,
            harness: "codex".into(),
            title: "tr".into(),
            token: "tok_tr".into(),
            ..Default::default()
        })
        .unwrap();
    env.store()
        .write(|w| {
            conversation_scopes::set_active_session_if_generation(
                w,
                WS,
                &sh,
                0,
                Some(&session.id),
                now + 1,
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // Persist a foreground KnowledgeUse record and confirm disclosure receives it verbatim.
    record_foreground_knowledge_entry(
        env.store(),
        WS,
        &sh,
        0,
        &KnowledgeUse {
            source_type: "tool_result".into(),
            source_id: format!("{sh}:steve_items_search"),
            source_label: "工具 steve_items_search".into(),
            level: Level::Reasoning,
            visibility: "private".into(),
            text: "QuarterlyBudgetNeedle".into(),
            seq: None,
        },
        now + 2,
    )
    .unwrap();
    let decision = check_cumulative_disclosure(
        &ch,
        WS,
        &conn_id,
        &space_id,
        &sh,
        0,
        "Projected reply",
        None,
        now + 3,
    )
    .await;
    assert_eq!(decision, DisclosureDecision::Allow);
    assert_eq!(captured.lock().unwrap()[0][0].text, "QuarterlyBudgetNeedle");

    // Project genuine `steve_transcript::of_node` entries spanning >200 rows.
    let mut projected = Vec::new();
    let delta = |message: &str, text: String, offset: u64| EventBody::TextDelta {
        message: message.into(),
        block: "b0".into(),
        utf8_offset: offset,
        text,
    };
    for i in 0..210_u64 {
        projected.extend(steve_transcript::of_node(
            &delta("m_th", format!("THOUGHT_{i}"), i * 16),
            Some(Role::Thought),
        ));
    }
    projected.extend(steve_transcript::of_node(
        &delta("m_u", "USER_ECHO_NO".into(), 0),
        Some(Role::User),
    ));
    projected.extend(steve_transcript::of_node(
        &delta("m_pre", "PRE_TOOL_NO".into(), 0),
        Some(Role::Assistant),
    ));
    projected.extend(steve_transcript::of_node(
        &EventBody::ToolChanged {
            tool: ToolView {
                id: CallId::new("tc_9").unwrap(),
                parent: None,
                origin: ToolOrigin::Steve,
                name: "steve_items_search".into(),
                category: ToolCategory::Search,
                title: "search".into(),
                description: None,
                target: None,
                phase: ToolPhase::Running,
                action: None,
                evidence: None,
                result: vec![],
                error: None,
                duration_ms: None,
            },
        },
        None,
    ));
    projected.extend(steve_transcript::of_node(
        &delta("m_a", "Hello, ".into(), 0),
        Some(Role::Assistant),
    ));
    projected.extend(steve_transcript::of_node(
        &EventBody::ToolChanged {
            tool: ToolView {
                id: CallId::new("tc_9").unwrap(),
                parent: None,
                origin: ToolOrigin::Steve,
                name: "steve_items_search".into(),
                category: ToolCategory::Search,
                title: "search".into(),
                description: None,
                target: None,
                phase: ToolPhase::Succeeded,
                action: None,
                evidence: None,
                result: vec![],
                error: None,
                duration_ms: None,
            },
        },
        None,
    ));
    projected.extend(steve_transcript::of_node(
        &delta("m_a", "world!".into(), 7),
        Some(Role::Assistant),
    ));
    for entry in projected {
        env.store()
            .events()
            .add(&session.id, &entry.kind, entry.data)
            .unwrap();
    }
    env.store()
        .sessions()
        .patch(
            &session.id,
            &steve_store::SessionPatch {
                status: Some("idle".into()),
                ..Default::default()
            },
        )
        .unwrap();

    ch.scope_runtime()
        .expect("scope runtime wired")
        .handle_session_event(&ch, core, WS, &session.id.into(), None, now + 4)
        .await
        .unwrap();
    let sent = driver.sent_messages();
    assert_eq!(sent.len(), 1);
    let rendered = format!("{:?}", sent[0].0.content);
    assert!(rendered.contains("Hello, world!"), "got {rendered}");
    assert!(!rendered.contains("THOUGHT_"), "got {rendered}");
    assert!(!rendered.contains("USER_ECHO_NO"), "got {rendered}");
    assert!(!rendered.contains("PRE_TOOL_NO"), "got {rendered}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r3_node_tools_cached_replay_status_cancel_and_fenced_refuse_stale_scope_session() {
    use steve_node_api::testkit::{FakeNode, build};
    use steve_node_api::{
        CallId, Code, ExecutionRef, GrantId, HubTools, NodeId, PrepareKind, Timestamp, ToolCall,
        ToolDescriptor,
    };
    use tokio_util::sync::CancellationToken;

    use super::node_runtime::{Binding, NodeRuntime, Sink};
    use super::node_tools::{NodeTools, Service};

    struct GatedService {
        pause_once: std::sync::Mutex<Option<(CancellationToken, CancellationToken)>>,
    }

    #[async_trait::async_trait]
    impl Service for GatedService {
        fn catalog(&self) -> Vec<ToolDescriptor> {
            vec![ToolDescriptor {
                name: "scope_read_probe".into(),
                description: "probe".into(),
                input_schema: json!({"type": "object"}),
                read_only: true,
                annotations: serde_json::Value::Null,
            }]
        }

        async fn session_catalog(&self, _session: &steve_store::Session) -> Vec<ToolDescriptor> {
            let gate = self.pause_once.lock().unwrap().take();
            if let Some((entered, release)) = gate {
                entered.cancel();
                release.cancelled().await;
            }
            self.catalog()
        }

        async fn call(
            &self,
            _session: steve_store::Session,
            _name: &str,
            _args: serde_json::Value,
        ) -> Result<String, String> {
            Ok(format!("cached scope payload {}", steve_mcp::tools::END))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ledger_dir = tempfile::tempdir().unwrap();
    let store = Store::open(
        dir.path().join("steve.sqlite3"),
        steve_store::FnPublisher(|_| {}),
    )
    .unwrap();
    store.ensure_workspace().unwrap();
    let now = steve_store::now();
    let owner_id = store
        .users()
        .create("r3_owner", "R3 Owner", None, "owner")
        .unwrap();
    let bot = store
        .bots()
        .create(
            steve_store::WS,
            &NewBot {
                name: "R3ScopeBot".into(),
                harness: "claude".into(),
                ..Default::default()
            },
            &owner_id,
        )
        .unwrap()
        .unwrap();
    store
        .write(|w| {
            steve_store::Systems(w).upsert_declared("ext_ws", "Ext", "ext_ws", now)?;
            let party = steve_store::Contacts::new(w).insert(
                steve_store::WS,
                &steve_store::NewParty::new("contact", "Owner", &owner_id),
            )?;
            let acc = steve_store::Accounts(w).insert(
                steve_store::WS,
                &NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: party.id,
                    kind: "personal".into(),
                    handle: "fake-realm-1:id:r3_owner".into(),
                    handle_display: "Owner".into(),
                    display_name: "Owner".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            steve_store::Connections(w).insert(&ConnRow {
                id: "conn_1".into(),
                workspace_id: steve_store::WS.into(),
                account_id: acc.id,
                adapter: "ext_ws".into(),
                auth: "none".into(),
                granted_scopes: Vec::new(),
                caps: vec!["msg.receive".into(), "msg.send".into()],
                disabled_caps: Vec::new(),
                credential_item: None,
                status: "ok".into(),
                health: HealthState::default(),
                config: json!({}),
                last_sync: None,
                created_by: owner_id.clone(),
                revision: 1,
                created: now,
                updated: now,
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let ts = CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::Internal,
        space_disclosure: Level::Conclusion,
        ws: steve_store::WS.into(),
        space_id: "spc_r3".into(),
        connection_id: "conn_1".into(),
        user_id: owner_id.clone(),
        owner_only: false,
        has_cal_read: false,
        external_or_unknown: false,
    };
    let (sh, sess) = seed_scope_and_session(&store, &bot.id, "spc_r3", "th_r3", &ts, now);

    // P2-4a: `plan_scope_session` must require a concrete `bot_id`.
    let no_bot_sess = store
        .sessions()
        .create(&steve_store::NewSession {
            workspace_id: steve_store::WS.into(),
            item_id: None,
            bot_id: None,
            harness: "claude".into(),
            model: None,
            reasoning_effort: Default::default(),
            cwd: String::new(),
            title: "no bot scope".into(),
            token: "tok_no_bot".into(),
            cycle: 1,
        })
        .unwrap();
    store
        .events()
        .add(
            &no_bot_sess.id,
            "system",
            json!({
                "scope_session": true,
                "scope_hash": sh,
                "generation": 0,
                "read_only": true,
                "tool_scope": ts,
            }),
        )
        .unwrap();
    store
        .write(|w| {
            conversation_scopes::set_active_session_if_generation(
                w,
                steve_store::WS,
                &sh,
                0,
                Some(&no_bot_sess.id),
                now + 1,
            )
        })
        .unwrap();
    let deny_all = |_: &steve_node_api::RootPath| false;
    assert!(matches!(
        super::node_binding::plan(
            &store,
            &no_bot_sess.id,
            Some("full_access"),
            &deny_all,
            None
        ),
        Err(super::node_binding::Unbound::Bot)
    ));
    store
        .write(|w| {
            conversation_scopes::set_active_session_if_generation(
                w,
                steve_store::WS,
                &sh,
                0,
                Some(&sess.id),
                now + 1,
            )
        })
        .unwrap();

    let node = FakeNode::new("local");
    let rt = NodeRuntime::new(
        store.clone(),
        node.clone(),
        Arc::new(super::node_tools::tests::Ends),
    );
    node.connect(Arc::new(Sink(Arc::downgrade(&rt))));
    rt.start();
    let mut policy = build::policy();
    policy.tools = GrantId::new("hub").unwrap();
    rt.bind(&Binding {
        session: sess.id.clone(),
        resource: format!("scope:{sh}:0:{}", sess.id),
        prepare: PrepareKind::Scratch,
        choice: build::choice(),
        policy: policy.clone(),
    })
    .unwrap();
    for _ in 0..200 {
        if steve_store::testkit::hub::node_checks::binding_phase_by_session(&store, &sess.id)
            .unwrap()
            == "ready"
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    rt.prompt(&sess.id, "run probe", "steve", &[]).unwrap();
    let exec_raw = steve_store::testkit::hub::node_checks::attempt_execution(&store).unwrap();
    let exec: ExecutionRef = serde_json::from_str(&exec_raw).unwrap();

    let tools = NodeTools::open(
        store.clone(),
        NodeId::new("local").unwrap(),
        ledger_dir.path(),
    )
    .unwrap();
    let service = Arc::new(GatedService {
        pause_once: std::sync::Mutex::new(None),
    });
    tools.install(service.clone()).unwrap();
    let revision = tools.catalog(exec.clone()).await.unwrap().revision;
    let call_1 = ToolCall {
        id: CallId::new("call_r3_1").unwrap(),
        catalog: revision.clone(),
        execution: exec.clone(),
        name: "scope_read_probe".into(),
        args: json!({"k": "v"}),
        deadline: Timestamp(steve_store::now() + 60_000),
    };

    // Populate durable ledger receipt while generation 0 is live.
    tools.call(call_1.clone()).await.unwrap();
    tools.call_status(call_1.key()).await.unwrap();

    // Prime a concurrent `fenced` call on `call_r3_2`: pause `fenced_waiter` after its initial
    // `saved()` miss and active `ensure_live_scope_session` pass, let `winner` commit the receipt
    // while generation 0 is live, then rotate to generation 1 before releasing `fenced_waiter`.
    let call_2 = ToolCall {
        id: CallId::new("call_r3_2").unwrap(),
        catalog: revision,
        execution: exec,
        name: "scope_read_probe".into(),
        args: json!({"k": "v2"}),
        deadline: Timestamp(steve_store::now() + 60_000),
    };
    let entered = CancellationToken::new();
    let release = CancellationToken::new();
    *service.pause_once.lock().unwrap() = Some((entered.clone(), release.clone()));
    let tools_waiter = tools.clone();
    let call_2_waiter = call_2.clone();
    let fenced_waiter = tokio::spawn(async move { tools_waiter.call(call_2_waiter).await });
    tokio::time::timeout(std::time::Duration::from_secs(10), entered.cancelled())
        .await
        .expect("timed out waiting for fenced_waiter inside session_catalog");
    tools.call(call_2).await.unwrap();

    // Advance scope generation 0 -> 1 so the gen-0 session becomes `Denied`.
    let mhash = mutation_hash(&sh, "control:spc_r3:new_1").unwrap();
    store
        .write(|w| {
            conversation_scopes::reset_generation(
                w,
                steve_store::WS,
                &conversation_scopes::ResetGeneration {
                    scope_hash: &sh,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440999",
                    mutation_hash: &mhash,
                    now_ms: now + 5,
                },
            )
        })
        .unwrap();

    assert_eq!(
        tools.call(call_1.clone()).await.unwrap_err().code,
        Code::Forbidden
    );
    assert_eq!(
        tools.call_status(call_1.key()).await.unwrap_err().code,
        Code::Forbidden
    );
    assert_eq!(
        tools.cancel_call(call_1.key()).await.unwrap_err().code,
        Code::Forbidden
    );

    release.cancel();
    let fenced_err = fenced_waiter.await.unwrap().unwrap_err();
    assert_eq!(fenced_err.code, Code::Forbidden);

    // Release the primary ledger handle and reopen as another node: `caller(..., false)` failure
    // must propagate fail-closed rather than returning the cached `ToolResult`.
    drop(tools);
    let wrong_node_tools = NodeTools::open(
        store.clone(),
        NodeId::new("other-node").unwrap(),
        ledger_dir.path(),
    )
    .unwrap();
    wrong_node_tools.install(service).unwrap();
    let wrong_node_err = wrong_node_tools.call(call_1).await.unwrap_err();
    assert_eq!(wrong_node_err.code, Code::Forbidden);
}

#[tokio::test]
async fn scope_pr4a_direct_tools_g4_g8_and_non_scope_isolation() {
    let (_dir, wired) = assemble_test_hub(18995);
    let store = wired.tool_service.extra.store.clone();
    let now = 5_100_000_i64;
    store.ensure_workspace().unwrap();
    let owner_id = store
        .users()
        .create("u_owner_pr4a", "Owner PR4a", None, "owner")
        .unwrap();
    store
        .write(|w| {
            steve_store::Systems(w).upsert_declared("ext_ws", "Ext", "ext_ws", now)?;
            let owner_party = steve_store::Contacts::new(w).insert(
                steve_store::WS,
                &steve_store::NewParty::new("contact", "Owner PR4a", &owner_id),
            )?;
            let owner_acc = steve_store::Accounts(w).insert(
                steve_store::WS,
                &NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: owner_party.id,
                    kind: "personal".into(),
                    handle: "fake-realm-1:id:owner_pr4a".into(),
                    handle_display: "Owner PR4a".into(),
                    display_name: "Owner PR4a".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            steve_store::Connections(w).insert(&ConnRow {
                id: "conn_1".into(),
                workspace_id: steve_store::WS.into(),
                account_id: owner_acc.id,
                adapter: "ext_ws".into(),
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
                created_by: owner_id.clone(),
                revision: 1,
                created: now,
                updated: now,
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let bot = store
        .bots()
        .create(
            steve_store::WS,
            &NewBot {
                name: "ScopePR4aBot".into(),
                harness: "codex".into(),
                ..Default::default()
            },
            &owner_id,
        )
        .unwrap()
        .unwrap();
    store
        .write(|w| {
            steve_store::bot_dispatch::join_bot_to_workspace(w, steve_store::WS, &bot.id, &[])
        })
        .unwrap();

    let ts_space_only = CommandToolScope {
        tier: CommandToolTier::SpaceOnly,
        boundary: CommandBoundary::External,
        space_disclosure: Level::Conclusion,
        ws: steve_store::WS.into(),
        space_id: "spc_pr4a_so".into(),
        connection_id: "conn_1".into(),
        user_id: owner_id.clone(),
        owner_only: false,
        has_cal_read: false,
        external_or_unknown: true,
    };
    let ts_ext_full = CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::External,
        space_disclosure: Level::Conclusion,
        ws: steve_store::WS.into(),
        space_id: "spc_pr4a_ext_full".into(),
        connection_id: "conn_1".into(),
        user_id: owner_id.clone(),
        owner_only: false,
        has_cal_read: false,
        external_or_unknown: true,
    };

    let (_sh_so, sess_so) =
        seed_scope_and_session(&store, &bot.id, "spc_pr4a_so", "th_so", &ts_space_only, now);
    let (sh_ext_full, sess_ext_full) = seed_scope_and_session(
        &store,
        &bot.id,
        "spc_pr4a_ext_full",
        "th_ext_full",
        &ts_ext_full,
        now,
    );
    store
        .write(|w| {
            let t = conversation_scopes::enqueue_turn(
                w,
                steve_store::WS,
                &conversation_scopes::NewScopeTurn {
                    scope_hash: &sh_ext_full,
                    generation: 0,
                    turn_seq: None,
                    trigger_message_id: "cm_pr4a_hub_1",
                    trigger_external_id: Some("om_pr4a_hub_1"),
                    route_kind: conversation_scopes::TurnRouteKind::Answer,
                    target_item_id: None,
                    reaction_emoji: None,
                    now_ms: now + 2,
                },
            )?;
            conversation_scopes::transition_turn_status(
                w,
                steve_store::WS,
                &t.id,
                conversation_scopes::TurnStatus::Queued,
                0,
                conversation_scopes::TurnStatus::Running,
                None,
                None,
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    // SpaceOnly lists `steve_scope_send`, hides `steve_scope_spawn_task`, and refuses direct call.
    let so_reg = wired.tool_service.registry(&sess_so, Reach::All).await;
    assert!(so_reg.listed.iter().any(|n| n == "steve_scope_send"));
    assert!(
        !so_reg
            .entries
            .iter()
            .any(|e| e.name == "steve_scope_spawn_task")
    );
    let refused = wired
        .tool_service
        .call(
            sess_so.clone(),
            "steve_scope_spawn_task",
            json!({"prompt": "escalate"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused, super::research_mcp::REFUSED);

    // FullReadOnly + external_or_unknown with cross-source enabled lists spawn and forces propose=true.
    wired
        .tool_service
        .extra
        .tools
        .channels
        .set_allow_external_command_cross_source_tools(true);
    let ext_full_reg = wired
        .tool_service
        .registry(&sess_ext_full, Reach::All)
        .await;
    assert!(ext_full_reg.listed.iter().any(|n| n == "steve_scope_send"));
    assert!(
        ext_full_reg
            .listed
            .iter()
            .any(|n| n == "steve_scope_spawn_task")
    );
    let spawn_raw = wired
        .tool_service
        .call(
            sess_ext_full.clone(),
            "steve_scope_spawn_task",
            json!({"prompt": "Draft release notes", "title": "Release notes"}),
        )
        .await
        .expect("external FullReadOnly should return proposed task");
    let spawn_json: serde_json::Value = serde_json::from_str(&spawn_raw).unwrap();
    assert_eq!(spawn_json["status"], "proposed");
    assert!(
        store
            .read(|r| conversation_scopes::list_running_tasks_in_workspace(r, steve_store::WS, 10))
            .unwrap()
            .is_empty(),
        "external FullReadOnly proposal must not insert a running scope task"
    );

    // Indirect invocation through `steve_tool_call` is forbidden for both direct scope tools.
    for tool_name in ["steve_scope_send", "steve_scope_spawn_task"] {
        let nested_err = wired
            .tool_service
            .call(
                sess_ext_full.clone(),
                "steve_tool_call",
                json!({"name": tool_name, "arguments": {}}),
            )
            .await
            .unwrap_err();
        assert!(
            nested_err.contains("directly"),
            "expected direct-call rejection for {tool_name}, got: {nested_err}"
        );
    }

    // G8: disabling live cross-source toggle narrows the same active session to SpaceOnly immediately.
    wired
        .tool_service
        .extra
        .tools
        .channels
        .set_allow_external_command_cross_source_tools(false);
    let narrowed_reg = wired
        .tool_service
        .registry(&sess_ext_full, Reach::All)
        .await;
    assert!(narrowed_reg.listed.iter().any(|n| n == "steve_scope_send"));
    assert!(
        !narrowed_reg
            .entries
            .iter()
            .any(|e| e.name == "steve_scope_spawn_task")
    );
    let narrowed_err = wired
        .tool_service
        .call(
            sess_ext_full.clone(),
            "steve_scope_spawn_task",
            json!({"prompt": "should be refused after G8 toggle"}),
        )
        .await
        .unwrap_err();
    assert_eq!(narrowed_err, super::research_mcp::REFUSED);

    // Ordinary non-scope session cannot see or invoke either scope tool.
    let plain = store
        .sessions()
        .create(&NewSession {
            workspace_id: steve_store::WS.into(),
            item_id: None,
            cycle: 1,
            bot_id: Some(bot.id),
            harness: "codex".into(),
            title: "Plain".into(),
            token: "tok_plain_pr4a".into(),
            ..Default::default()
        })
        .unwrap();
    let plain_reg = wired.tool_service.registry(&plain, Reach::All).await;
    assert!(!plain_reg.entries.iter().any(|e| matches!(
        e.name.as_str(),
        "steve_scope_send" | "steve_scope_spawn_task"
    )));
    assert!(
        wired
            .tool_service
            .call(plain.clone(), "steve_scope_send", json!({"text": "hi"}))
            .await
            .is_err()
    );
    assert!(
        wired
            .tool_service
            .call(plain, "steve_scope_spawn_task", json!({"prompt": "hi"}))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn scope_pr4b_promoted_research_tools_knowledge_binding_approval_and_metric_catalog() {
    use steve_store::conversation_scopes::{
        NewScopeTask, ResetGeneration, ScopeTaskKind, ScopeTaskOrigin, ScopeTaskStatus,
    };

    let (_dir, wired) = assemble_test_hub(18996);
    let store = wired.tool_service.extra.store.clone();
    let now = 5_200_000_i64;
    store.ensure_workspace().unwrap();
    let owner_id = store
        .users()
        .create("u_owner_pr4b", "Owner PR4b", None, "owner")
        .unwrap();
    store
        .write(|w| {
            steve_store::Systems(w).upsert_declared("ext_ws", "Ext", "ext_ws", now)?;
            let owner_party = steve_store::Contacts::new(w).insert(
                steve_store::WS,
                &steve_store::NewParty::new("contact", "Owner PR4b", &owner_id),
            )?;
            let owner_acc = steve_store::Accounts(w).insert(
                steve_store::WS,
                &NewAccount {
                    system_id: "ext_ws".into(),
                    family: "ext_ws".into(),
                    party_id: owner_party.id,
                    kind: "personal".into(),
                    handle: "fake-realm-1:id:owner_pr4b".into(),
                    handle_display: "Owner PR4b".into(),
                    display_name: "Owner PR4b".into(),
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            steve_store::Connections(w).insert(&ConnRow {
                id: "conn_pr4b".into(),
                workspace_id: steve_store::WS.into(),
                account_id: owner_acc.id,
                adapter: "ext_ws".into(),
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
                created_by: owner_id.clone(),
                revision: 1,
                created: now,
                updated: now,
            })?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let bot = store
        .bots()
        .create(
            steve_store::WS,
            &NewBot {
                name: "ScopePR4bBot".into(),
                harness: "codex".into(),
                perm_mode: Some(PermissionMode::FullAccess.as_str().into()),
                ..Default::default()
            },
            &owner_id,
        )
        .unwrap()
        .unwrap();
    store
        .write(|w| {
            steve_store::bot_dispatch::join_bot_to_workspace(w, steve_store::WS, &bot.id, &[])
        })
        .unwrap();
    store
        .items()
        .create(
            steve_store::WS,
            &steve_store::NewItem {
                title: "PromotedResearchNeedle".into(),
                goal: "Check task knowledge write".into(),
                bot_id: String::new(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                tags: vec![],
                requested_by: Some(owner_id.clone()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: owner_id.clone(),
                    },
                },
            },
        )
        .unwrap();

    let ts_priv = CommandToolScope {
        tier: CommandToolTier::FullReadOnly,
        boundary: CommandBoundary::Private,
        space_disclosure: Level::Conclusion,
        ws: steve_store::WS.into(),
        space_id: "spc_pr4b_priv".into(),
        connection_id: "conn_pr4b".into(),
        user_id: owner_id.clone(),
        owner_only: true,
        has_cal_read: false,
        external_or_unknown: false,
    };
    let (sh, sess_prom) =
        seed_scope_and_session(&store, &bot.id, "spc_pr4b_priv", "th_pr4b", &ts_priv, now);

    // G5: promoted session and a second same-generation foreground session yield distinct resources.
    let task = store
        .write(|w| {
            let t = conversation_scopes::create_task(
                w,
                steve_store::WS,
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 0,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some(&sess_prom.id),
                    ref_code: "hubprom00001",
                    origin: ScopeTaskOrigin::Promoted,
                    title: "Promoted hub check",
                    workspace_key: None,
                    trigger_message_id: "cm_hub_pr4b",
                    trigger_external_id: Some("ext_hub_pr4b"),
                    now_ms: now + 2,
                },
            )?;
            conversation_scopes::set_active_session_if_generation(
                w,
                steve_store::WS,
                &sh,
                0,
                None,
                now + 2,
            )?;
            Ok::<_, steve_store::StoreError>(t)
        })
        .unwrap();

    let sess_fg_2 = store
        .sessions()
        .create(&NewSession {
            workspace_id: steve_store::WS.into(),
            item_id: None,
            cycle: 1,
            bot_id: Some(bot.id.clone()),
            harness: "codex".into(),
            cwd: "/etc".into(),
            title: "FG 2".into(),
            token: "tok_pr4b_fg2".into(),
            ..Default::default()
        })
        .unwrap();
    store
        .events()
        .add(
            &sess_fg_2.id,
            "system",
            json!({
                "scope_session": true,
                "scope_hash": sh,
                "generation": 0,
                "read_only": true,
                "tool_scope": ts_priv,
            }),
        )
        .unwrap();
    let deny_all = |_: &steve_node_api::RootPath| false;
    let plan_prom =
        node_binding::plan(&store, &sess_prom.id, Some("full_access"), &deny_all, None).unwrap();
    let plan_fg2 =
        node_binding::plan(&store, &sess_fg_2.id, Some("full_access"), &deny_all, None).unwrap();
    assert_ne!(plan_prom.resource, plan_fg2.resource);
    assert_eq!(plan_prom.resource, format!("scope:{sh}:0:{}", sess_prom.id));
    assert_eq!(plan_fg2.resource, format!("scope:{sh}:0:{}", sess_fg_2.id));

    // G4 recursive spawn guard: PromotedResearch hides and refuses `steve_scope_spawn_task`.
    let reg = wired.tool_service.registry(&sess_prom, Reach::All).await;
    assert!(reg.listed.iter().any(|n| n == "steve_scope_send"));
    assert!(
        !reg.entries
            .iter()
            .any(|e| e.name == "steve_scope_spawn_task")
    );
    let spawn_err = wired
        .tool_service
        .call(
            sess_prom.clone(),
            "steve_scope_spawn_task",
            json!({"prompt": "nested fanout"}),
        )
        .await
        .unwrap_err();
    assert_eq!(spawn_err, super::research_mcp::REFUSED);

    // G3 cross-`/new`: advance scope to generation 1; promoted research read writes task knowledge
    // without touching generation 1 foreground knowledge or triggering stale-generation abort.
    store
        .write(|w| {
            let mh = steve_types::mutation_hash(&sh, "hub_pr4b_reset").unwrap();
            let _ = conversation_scopes::reset_generation(
                w,
                steve_store::WS,
                &ResetGeneration {
                    scope_hash: &sh,
                    mutation_hash: &mh,
                    suffix_tail: "550e8400-e29b-41d4-a716-446655440992",
                    now_ms: now + 3,
                },
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let read_out = wired
        .tool_service
        .call(
            sess_prom.clone(),
            "steve_tool_call",
            json!({"name": "steve_items_search", "arguments": {"query": "PromotedResearchNeedle"}}),
        )
        .await
        .expect("promoted research read should succeed across /new");
    assert!(read_out.contains("PromotedResearchNeedle"));
    let (fg_g1_count, task_count) = store
        .read(|r| {
            let fg = conversation_scopes::list_foreground_knowledge(r, steve_store::WS, &sh, 1)?;
            let tk = conversation_scopes::list_task_knowledge(r, steve_store::WS, &task.id)?;
            Ok::<_, steve_store::StoreError>((fg.len(), tk.len()))
        })
        .unwrap();
    assert_eq!(
        fg_g1_count, 0,
        "promoted research read must not write into generation 1 foreground pool"
    );
    assert_eq!(
        task_count, 1,
        "promoted research read must persist into task knowledge"
    );

    // Stopping the task revokes tool execution immediately (`scope_task_not_running`).
    store
        .write(|w| {
            conversation_scopes::transition_task_status(
                w,
                steve_store::WS,
                &task.id,
                ScopeTaskStatus::Running,
                ScopeTaskStatus::Cancelled,
                Some(now + 4),
                now + 4,
            )
        })
        .unwrap();
    let stopped_err = wired
        .tool_service
        .call(
            sess_prom,
            "steve_scope_send",
            json!({"text": "late update"}),
        )
        .await
        .unwrap_err();
    assert_eq!(stopped_err, super::research_mcp::REFUSED);

    // Unmarked session referenced by `conversation_scope_tasks.session_id` is locked to `Plan`.
    let sess_unmarked = store
        .sessions()
        .create(&NewSession {
            workspace_id: steve_store::WS.into(),
            item_id: None,
            cycle: 1,
            bot_id: Some(bot.id.clone()),
            harness: "codex".into(),
            cwd: "/etc".into(),
            title: "Unmarked task session".into(),
            token: "tok_pr4b_unmarked".into(),
            ..Default::default()
        })
        .unwrap();
    store
        .write(|w| {
            conversation_scopes::create_task(
                w,
                steve_store::WS,
                &NewScopeTask {
                    scope_hash: &sh,
                    generation: 1,
                    task_kind: ScopeTaskKind::Research,
                    item_id: None,
                    session_id: Some(&sess_unmarked.id),
                    ref_code: "hubprom00002",
                    origin: ScopeTaskOrigin::Promoted,
                    title: "Unmarked lock check",
                    workspace_key: None,
                    trigger_message_id: "cm_hub_pr4b_2",
                    trigger_external_id: None,
                    now_ms: now + 5,
                },
            )
        })
        .unwrap();
    let approval = ApprovalModes::default();
    let desired = approval
        .desired(&store, &sess_unmarked.id)
        .unwrap()
        .unwrap();
    assert_eq!(desired.mode, PermissionMode::Plan);
}
