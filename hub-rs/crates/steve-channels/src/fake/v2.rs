//! Full-capability configurable fake [`ChannelDriver`] (`FakeChannelDriver`) for `channel.v2`
//! conformance tests and Hub integration tests.
//!
//! Models 5 distinct capability profiles (`FullBot`, `DelegatedUser`, `NoThreadNoEdit`,
//! `DegradedScope`, `MinimalTextOnly`), runtime capability degradation (`CapabilitiesChanged`),
//! fault injection, strict idempotency & sender/mode guards, echo attribution (`SelfViaPlugin`
//! vs `SelfManual`), and sequenced event batches with cursor/ack tracking.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use steve_channel_api::{
    AccountMode, AckBatchReq, ActorOrigin, ApprovalOutcome, AssetId, AttachmentSpec, AudienceSpec,
    AuthState, AuthStateEvent, CHANNEL_PROFILE_ID, CHANNEL_PROTOCOL_VERSION, CapabilityGapReason,
    CapabilityKey, CapabilityState, CardSpec, ChannelCapabilities, ChannelDriver, ChannelError,
    ChannelErrorCode, ChannelHello, ChannelLimits, CloseTurnReq, ConfigureCapabilitiesReq,
    ContentBlock, DEFAULT_DIRECTORY_PAGE_LIMIT, DEFAULT_INTERACTION_ACK_DEADLINE_MS,
    DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS, DEFAULT_LIVE_TURN_STREAM_INTERVAL_MS, DegradationCode,
    DeleteMessageReq, DeleteReason, DeleteSpec, DepartmentId, DepartmentListPage,
    DepartmentListReq, DepartmentMembersReq, DepartmentRef, DirectoryLookupReq, DirectoryLookupRes,
    DirectorySearchReq, DirectorySelfContext, DirectorySpec, DisconnectReq, DisconnectRes,
    DriverHealth, EditMessageReq, EditReceipt, EditSpec, EmojiRef, ErrorDetail, ErrorScope,
    EventId, ExpandForwardReq, ExternalBoundary, ForwardExpandRef, ForwardedBundle, GapScope,
    GetMessagesReq, HistoryOrder, HistoryPage, HistoryReq, HistorySpec, HumanInputOutcome,
    IdempotencyKey, IdentityKey, IdentityKeyKind, InboundBatch, InboundEnvelope, InboundEvent,
    InteractionAck, InteractionEvent, InteractionId, InteractivitySpec, LiveTurnSpec,
    MAX_DIRECT_REPORTS_SEED, MAX_DIRECTORY_PAGE_LIMIT, MAX_REPORTING_CHAIN_HOPS, MarkReadReq,
    MediaDownloadReq, MediaKind, MediaPayload, MediaUploadReq, MediaUploadRes, MemberListPage,
    MemberListReq, MemberRole, MessageContent, MessageCreatedEvent, MessageDeletedEvent,
    MessageDeletedInfo, MessageEditedEvent, MessageLocator, MessageReactionSummary, MessageReceipt,
    MessageSourceId, NameResolutionSource, NativeLinkSpec, OpenDirectSpaceReq, OpenTurnReq,
    OrgMemberProfile, OrgPersonPage, OrgPersonRecord, OutboundTarget, PlatformCode,
    PlatformMessageId, PluginId, PrincipalId, PrincipalKind, PrincipalRef, ProactiveNotifyReq,
    ProfileCallReq, ProfileCallRes, ProfileDecl, ProfileLookupReq, ProfileLookupRes,
    PromptApprovalReq, PromptHumanInputReq, PromptRequestId, RawJson, ReactionChangedEvent,
    ReactionId, ReactionOp, ReactionReceipt, ReactionReq, ReactionSpec, ReactionValue,
    ReadStateSpec, ReadUpdatedEvent, RealmId, RemoteSpaceId, ReplyQuoteSpec, RetryDirective,
    RevokeStatus, RichTextSpec, SearchReq, SendMessageReq, SettleApprovalReq, SettleHumanInputReq,
    SignalSpec, SpaceKind, SpaceListPage, SpaceListReq, SpaceMember, SpaceMetadata, StreamGapEvent,
    StreamGapReason, SubscribeFrom, SubscribeReq, SubscribeRes, SubscriptionId, SyncCursor,
    SystemNoticeEvent, TenantInfo, TextStyleFlags, ThreadHistoryReq, ThreadId, ThreadModel,
    ThreadSpec, ThreadTarget, TimestampMs, TurnEvent, TurnEventReq, TurnHandle, TurnId,
    TurnReceipt, TurnTerminalStatus, TypingReq, UpstreamState, WorkLocation, WritePolicy,
    is_valid_idempotency_key, is_valid_opaque_id,
};
use tokio::sync::mpsc;

/// Default pre-seeded IDs for test fixtures.
pub const DEFAULT_GROUP_SPACE: &str = "space_group_1";
pub const DEFAULT_DIRECT_SPACE: &str = "space_dm_1";
pub const DEFAULT_SELF_SPACE: &str = "space_self_1";
pub const DEFAULT_PEER_ID: &str = "u_peer_1";
pub const DEFAULT_OWNER_ID: &str = "u_owner_1";
pub const DEFAULT_BOT_ID: &str = "u_bot_1";
pub const DEFAULT_MANAGER_ID: &str = "u_mgr_1";
pub const MISSING_MEMBERS_SCOPE: &str = "im:chat.members:readonly";
pub const MISSING_DIRECTORY_SCOPE: &str = "contact:directory:readonly";

const SUBSCRIBER_CHANNEL_CAPACITY: usize = 128;
const DEFAULT_MEDIA_LIMIT_BYTES: u64 = 25 * 1024 * 1024;
const DEFAULT_EDIT_WINDOW_SECS: u64 = 86_400;
const DEFAULT_EDIT_INTERVAL_MS: u32 = 500;
const DELEGATED_EDIT_INTERVAL_MS: u32 = 1_000;
const DEFAULT_MAX_EDITS: u32 = 20;
const DELEGATED_MAX_EDITS: u32 = 10;
const DEFAULT_MAX_CARD_ACTIONS: u16 = 8;
const DEFAULT_PAGE_LIMIT: u32 = 50;
const CLOCK_TICK_STEP_MS: i64 = 1;
const JOINED_OWNER_OFFSET_MS: i64 = 60_000;
const JOINED_PEER_OFFSET_MS: i64 = 30_000;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn require_cap<'a, T>(
    state: &'a CapabilityState<T>,
    key: CapabilityKey,
    check: impl FnOnce(&T) -> Option<CapabilityGapReason>,
) -> Result<&'a T, ChannelError> {
    match state {
        CapabilityState::Unavailable { reason } => {
            Err(ChannelError::capability_unsupported(key, reason.clone()))
        }
        CapabilityState::Available { spec, .. } | CapabilityState::Degraded { spec, .. } => {
            if let Some(gap) = check(spec) {
                Err(ChannelError::capability_unsupported(key, gap))
            } else {
                Ok(spec)
            }
        }
    }
}

fn split_member_counts(members: &[SpaceMember]) -> (Option<u64>, Option<u32>, Option<u32>) {
    let total = members.len() as u64;
    let humans = members
        .iter()
        .filter(|m| m.principal.kind == PrincipalKind::Human)
        .count() as u32;
    let bots = members
        .iter()
        .filter(|m| m.principal.kind == PrincipalKind::Bot)
        .count() as u32;
    (Some(total), Some(humans), Some(bots))
}

/// Predefined capability profiles modeling distinct real-world IM platforms and account modes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CapabilityProfile {
    /// Bot account with every bot-applicable capability domain `Available`.
    FullBot,
    /// Delegated human account: rich text, edits, deletes, reactions (`SelfManual` origin),
    /// read state, history/forward expand, audience; no outbound cards or interactive callbacks.
    DelegatedUser,
    /// Bot account on a platform without threads, editing, deletion, reactions, or cards.
    NoThreadNoEdit,
    /// Delegated human account missing the member-listing OAuth scope (`MissingPermission`).
    DegradedScope,
    /// Minimal plain-text-only bot account.
    MinimalTextOnly,
}

impl CapabilityProfile {
    pub fn account_mode(self) -> AccountMode {
        match self {
            Self::FullBot | Self::NoThreadNoEdit | Self::MinimalTextOnly => AccountMode::Bot,
            Self::DelegatedUser | Self::DegradedScope => AccountMode::DelegatedUser,
        }
    }

    pub fn capabilities(self) -> ChannelCapabilities {
        match self {
            Self::FullBot => full_bot_capabilities(),
            Self::DelegatedUser => delegated_user_capabilities(),
            Self::NoThreadNoEdit => no_thread_no_edit_capabilities(),
            Self::DegradedScope => {
                let mut caps = delegated_user_capabilities();
                caps.audience =
                    CapabilityState::unavailable(CapabilityGapReason::MissingPermission {
                        scope_code: MISSING_MEMBERS_SCOPE.to_owned(),
                    });
                caps.directory =
                    CapabilityState::unavailable(CapabilityGapReason::MissingPermission {
                        scope_code: MISSING_DIRECTORY_SCOPE.to_owned(),
                    });
                caps
            }
            Self::MinimalTextOnly => minimal_text_only_capabilities(),
        }
    }
}

pub fn full_bot_capabilities() -> ChannelCapabilities {
    ChannelCapabilities {
        threads: CapabilityState::available(ThreadSpec {
            model: ThreadModel::SubStream,
            can_start_from_message: true,
            can_create_standalone_topic: true,
            supports_broadcast_to_space: true,
            supports_thread_history: true,
        }),
        reply_quote: CapabilityState::available(ReplyQuoteSpec {
            supports_inbound_quote: true,
            supports_outbound_quote: true,
            supports_quote_inside_thread: true,
            degrades_to_prefix_quote: false,
        }),
        rich_text: CapabilityState::available(RichTextSpec {
            inbound_styles: TextStyleFlags::ALL,
            outbound_styles: TextStyleFlags::ALL,
            supports_code_blocks: true,
            supports_lists: true,
            supports_headings: true,
            supports_block_quotes: true,
            supports_dividers: true,
            supports_footer_block: true,
            supports_inline_mentions: true,
            supports_custom_emoji: true,
        }),
        attachments: CapabilityState::available(AttachmentSpec {
            readable_kinds: vec![
                MediaKind::Image,
                MediaKind::File,
                MediaKind::Audio,
                MediaKind::Video,
                MediaKind::Sticker,
            ],
            writable_kinds: vec![
                MediaKind::Image,
                MediaKind::File,
                MediaKind::Audio,
                MediaKind::Video,
            ],
            supports_embedded_rich_media: true,
            supports_voice_transcript: true,
            max_upload_bytes: Some(DEFAULT_MEDIA_LIMIT_BYTES),
            max_download_bytes: Some(DEFAULT_MEDIA_LIMIT_BYTES),
        }),
        cards: CapabilityState::available(CardSpec {
            can_extract_inbound: true,
            can_send_outbound: true,
            supports_actions: true,
            supports_fields: true,
            supports_footer: true,
            max_actions: Some(DEFAULT_MAX_CARD_ACTIONS),
        }),
        editing: CapabilityState::available(EditSpec {
            receives_inbound_edits: true,
            can_edit_text: true,
            can_edit_card: true,
            min_interval_ms: DEFAULT_EDIT_INTERVAL_MS,
            max_window_secs: Some(DEFAULT_EDIT_WINDOW_SECS),
            max_edits_per_message: Some(DEFAULT_MAX_EDITS),
        }),
        deletion: CapabilityState::available(DeleteSpec {
            receives_inbound_deletes: true,
            can_delete_own_messages: true,
            max_window_secs: Some(DEFAULT_EDIT_WINDOW_SECS),
        }),
        reactions: CapabilityState::available(ReactionSpec {
            receives_inbound_reactions: true,
            can_add_remove_reactions: true,
            supports_custom_emoji: true,
            distinguishes_manual_origin: true,
        }),
        read_state: CapabilityState::unavailable(CapabilityGapReason::ModeUnsupported),
        history: CapabilityState::available(HistorySpec {
            supports_space_history: true,
            supports_get_message: true,
            supports_thread_history: true,
            supports_forward_expand: true,
            supports_platform_search: true,
            retention_window_secs: None,
        }),
        audience: CapabilityState::available(AudienceSpec {
            can_list_spaces: true,
            can_list_members: true,
            reports_member_count: true,
            reports_external_boundary: true,
            receives_membership_events: true,
            cross_app_keys: vec![IdentityKeyKind::UnionId, IdentityKeyKind::Email],
        }),
        interactivity: CapabilityState::available(InteractivitySpec {
            card_actions: true,
            slash_commands: true,
            ack_deadline_ms: DEFAULT_INTERACTION_ACK_DEADLINE_MS,
            supports_in_place_card_update: true,
        }),
        signals: CapabilityState::available(SignalSpec {
            receives_typing: true,
            can_send_typing: true,
            supports_pin_events: true,
            can_open_direct_space: true,
        }),
        native_links: CapabilityState::available(NativeLinkSpec {
            space_links: true,
            thread_links: true,
            message_links: true,
        }),
        directory: CapabilityState::available(DirectorySpec {
            supports_self_context: true,
            supports_people_lookup: true,
            supports_department_list: true,
            supports_department_members: true,
            supports_search: true,
            provides_reporting_line: true,
            provides_work_location: true,
            max_page_limit: DEFAULT_DIRECTORY_PAGE_LIMIT,
        }),
        live_turn: CapabilityState::available(LiveTurnSpec {
            supports_streaming_updates: true,
            supports_structured_process: true,
            supports_stop_action: true,
            supports_approval_prompt: true,
            supports_human_input_form: true,
            supports_proactive_notify: true,
            stream_update_interval_ms: DEFAULT_LIVE_TURN_STREAM_INTERVAL_MS,
            max_card_answer_chars: Some(DEFAULT_LIVE_TURN_MAX_ANSWER_CHARS),
        }),
    }
}

pub fn delegated_user_capabilities() -> ChannelCapabilities {
    let mut caps = full_bot_capabilities();
    caps.cards = CapabilityState::available(CardSpec {
        can_extract_inbound: true,
        can_send_outbound: false,
        supports_actions: false,
        supports_fields: false,
        supports_footer: false,
        max_actions: None,
    });
    caps.editing = CapabilityState::available(EditSpec {
        receives_inbound_edits: true,
        can_edit_text: true,
        can_edit_card: false,
        min_interval_ms: DELEGATED_EDIT_INTERVAL_MS,
        max_window_secs: Some(DEFAULT_EDIT_WINDOW_SECS),
        max_edits_per_message: Some(DELEGATED_MAX_EDITS),
    });
    caps.read_state = CapabilityState::available(ReadStateSpec {
        receives_inbound_read_watermarks: true,
        can_mark_read_outbound: true,
        reports_unread_count: true,
    });
    caps.interactivity = CapabilityState::unavailable(CapabilityGapReason::ModeUnsupported);
    caps.live_turn = CapabilityState::unavailable(CapabilityGapReason::ModeUnsupported);
    caps.signals = CapabilityState::available(SignalSpec {
        receives_typing: true,
        can_send_typing: false,
        supports_pin_events: true,
        can_open_direct_space: false,
    });
    caps
}

pub fn no_thread_no_edit_capabilities() -> ChannelCapabilities {
    let mut caps = full_bot_capabilities();
    caps.threads = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    caps.reply_quote = CapabilityState::available(ReplyQuoteSpec {
        supports_inbound_quote: true,
        supports_outbound_quote: true,
        supports_quote_inside_thread: false,
        degrades_to_prefix_quote: false,
    });
    caps.editing = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    caps.deletion = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    caps.reactions = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    caps.cards = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    caps.interactivity = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    caps.live_turn = CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported);
    caps.history = CapabilityState::available(HistorySpec {
        supports_space_history: true,
        supports_get_message: true,
        supports_thread_history: false,
        supports_forward_expand: false,
        supports_platform_search: false,
        retention_window_secs: None,
    });
    caps
}

fn platform_unavail<T>() -> CapabilityState<T> {
    CapabilityState::unavailable(CapabilityGapReason::PlatformUnsupported)
}

pub fn minimal_text_only_capabilities() -> ChannelCapabilities {
    ChannelCapabilities {
        threads: platform_unavail(),
        reply_quote: platform_unavail(),
        rich_text: platform_unavail(),
        attachments: platform_unavail(),
        cards: platform_unavail(),
        editing: platform_unavail(),
        deletion: platform_unavail(),
        reactions: platform_unavail(),
        read_state: platform_unavail(),
        history: CapabilityState::available(HistorySpec {
            supports_space_history: true,
            supports_get_message: true,
            supports_thread_history: false,
            supports_forward_expand: false,
            supports_platform_search: false,
            retention_window_secs: None,
        }),
        audience: platform_unavail(),
        interactivity: platform_unavail(),
        signals: platform_unavail(),
        native_links: platform_unavail(),
        directory: platform_unavail(),
        live_turn: platform_unavail(),
    }
}

/// Stored message record inside [`FakeChannelDriver`].
#[derive(Clone, Debug)]
pub struct StoredMessage {
    pub event: MessageCreatedEvent,
    pub deleted: bool,
    pub edit_count: u32,
    pub reactions: Vec<(ReactionId, PrincipalRef, EmojiRef)>,
}

impl StoredMessage {
    fn sync_reaction_summaries(&mut self) {
        let mut counts: Vec<(EmojiRef, Vec<PrincipalId>, Vec<PrincipalRef>)> = Vec::new();
        for (_, actor, emoji) in &self.reactions {
            if let Some(entry) = counts.iter_mut().find(|(e, _, _)| e == emoji) {
                entry.1.push(actor.id.clone());
                entry.2.push(actor.clone());
            } else {
                counts.push((emoji.clone(), vec![actor.id.clone()], vec![actor.clone()]));
            }
        }
        self.event.reactions = counts
            .into_iter()
            .map(
                |(emoji, reactors, reactor_profiles)| MessageReactionSummary {
                    emoji,
                    count: reactors.len() as u32,
                    reactors,
                    reactor_profiles,
                    includes_self: false,
                },
            )
            .collect();
    }
}

#[derive(Clone)]
struct StoredSpace {
    metadata: SpaceMetadata,
    members: Vec<SpaceMember>,
    members_complete: bool,
}

/// Snapshot of one live turn recorded inside [`FakeChannelDriver`].
#[derive(Clone, Debug)]
pub struct StoredLiveTurn {
    pub req: OpenTurnReq,
    pub handle: TurnHandle,
    pub events: Vec<(u64, TurnEvent)>,
    pub terminal_status: Option<TurnTerminalStatus>,
    pub final_markdown: Option<String>,
    pub error: Option<String>,
    pub receipt: Option<TurnReceipt>,
}

/// Snapshot of one interactive approval prompt recorded inside [`FakeChannelDriver`].
#[derive(Clone, Debug)]
pub struct StoredApprovalPrompt {
    pub req: PromptApprovalReq,
    pub receipt: MessageReceipt,
    pub outcome: Option<ApprovalOutcome>,
}

/// Snapshot of one structured human-input prompt recorded inside [`FakeChannelDriver`].
#[derive(Clone, Debug)]
pub struct StoredHumanInputPrompt {
    pub req: PromptHumanInputReq,
    pub receipt: MessageReceipt,
    pub outcome: Option<HumanInputOutcome>,
}

#[derive(Clone)]
enum IdempotencyResult {
    Send(MessageReceipt),
    Edit(EditReceipt),
    Delete,
    Reaction(Option<ReactionReceipt>),
    OpenTurn(TurnHandle),
    CloseTurn(TurnReceipt),
    PromptApproval(MessageReceipt),
    SettleApproval(EditReceipt),
    PromptHumanInput(MessageReceipt),
    SettleHumanInput(EditReceipt),
    ProactiveNotify(MessageReceipt),
}

#[derive(Clone)]
struct IdempotencyEntry {
    fingerprint: String,
    result: IdempotencyResult,
}

struct Subscriber {
    sub_id: SubscriptionId,
    tx: mpsc::Sender<InboundBatch>,
    sent_seq: u64,
}

type ProfileHandler =
    Arc<dyn Fn(&ProfileCallReq) -> Result<serde_json::Value, ChannelError> + Send + Sync>;

struct FakeState {
    plugin_id: PluginId,
    plugin_version: String,
    platform_code: PlatformCode,
    realm: RealmId,
    tenant: TenantInfo,
    self_org_profile: Option<OrgMemberProfile>,
    account_mode: AccountMode,
    self_principal: PrincipalRef,
    auth_state: AuthState,
    write_policy: WritePolicy,
    upstream_state: UpstreamState,
    limits: ChannelLimits,
    capabilities: ChannelCapabilities,
    extra_profiles: Vec<ProfileDecl>,
    profile_handler: Option<ProfileHandler>,
    profile_calls: Vec<ProfileCallReq>,
    hello_count: u64,
    history_call_count: u64,
    now_ms: TimestampMs,
    source_only_ids: bool,
    emit_outbound_echoes: bool,
    drop_reply_in_thread: bool,
    dishonest_edit: bool,
    slow_history_delay: Option<Duration>,
    forbidden_spaces: HashSet<RemoteSpaceId>,
    spaces: HashMap<RemoteSpaceId, StoredSpace>,
    principals: HashMap<PrincipalId, PrincipalRef>,
    departments: Vec<DepartmentRef>,
    org_people: Vec<(DepartmentId, OrgPersonRecord)>,
    messages: Vec<StoredMessage>,
    forwards: HashMap<ForwardExpandRef, ForwardedBundle>,
    media: HashMap<AssetId, MediaPayload>,
    idempotency: HashMap<IdempotencyKey, IdempotencyEntry>,
    sent_requests: Vec<(SendMessageReq, MessageReceipt)>,
    interaction_acks: Vec<(InteractionId, InteractionAck)>,
    read_watermarks: HashMap<RemoteSpaceId, MessageLocator>,
    batches: Vec<InboundBatch>,
    subscribers: Vec<Subscriber>,
    next_seq: u64,
    acked_seq: u64,
    next_sub_num: u64,
    next_msg_num: u64,
    next_event_num: u64,
    next_thread_num: u64,
    next_reaction_num: u64,
    next_asset_num: u64,
    next_send_fault: Option<ChannelError>,
    too_old_cursors: HashSet<SyncCursor>,
    expired_interactions: HashMap<InteractionId, (u32, u64)>,
    upstream_revoke_status: RevokeStatus,
    upstream_revoke_reason_code: Option<String>,
    upstream_revoke_manual_command: Option<String>,
    fail_live_turn_cards: bool,
    live_turns: HashMap<TurnId, StoredLiveTurn>,
    approval_prompts: HashMap<PromptRequestId, StoredApprovalPrompt>,
    human_input_prompts: HashMap<PromptRequestId, StoredHumanInputPrompt>,
    proactive_notifies: Vec<(ProactiveNotifyReq, MessageReceipt)>,
    directory_self_context_calls: u64,
}

impl FakeState {
    fn new(profile: CapabilityProfile) -> Self {
        let now_ms = TimestampMs::now_utc();
        let account_mode = profile.account_mode();
        let self_principal = match account_mode {
            AccountMode::Bot => PrincipalRef::bot(DEFAULT_BOT_ID, "Steve Bot")
                .with_name_source(NameResolutionSource::Directory)
                .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_bot_1")),
            AccountMode::DelegatedUser => PrincipalRef::human(DEFAULT_OWNER_ID, "Owner")
                .with_name_source(NameResolutionSource::Directory)
                .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_owner_1"))
                .with_cross_app_key(IdentityKey::new(
                    IdentityKeyKind::Email,
                    "owner@example.com",
                )),
        };
        let peer = PrincipalRef::human(DEFAULT_PEER_ID, "Ada")
            .with_name_source(NameResolutionSource::Directory)
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_peer_1"))
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::Email, "ada@example.com"));
        let owner = PrincipalRef::human(DEFAULT_OWNER_ID, "Owner")
            .with_name_source(NameResolutionSource::Directory)
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_owner_1"))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::Email,
                "owner@example.com",
            ));
        let manager = PrincipalRef::human(DEFAULT_MANAGER_ID, "Grace")
            .with_name_source(NameResolutionSource::Directory)
            .with_cross_app_key(IdentityKey::new(IdentityKeyKind::UnionId, "on_mgr_1"))
            .with_cross_app_key(IdentityKey::new(
                IdentityKeyKind::Email,
                "grace@example.com",
            ));

        let mut principals = HashMap::new();
        principals.insert(self_principal.id.clone(), self_principal.clone());
        principals.insert(peer.id.clone(), peer.clone());
        principals.insert(owner.id.clone(), owner.clone());
        principals.insert(manager.id.clone(), manager.clone());

        let dept_eng = DepartmentRef {
            id: DepartmentId::new("dept_eng"),
            name: "Engineering".to_owned(),
            parent_id: None,
        };
        let dept_platform = DepartmentRef {
            id: DepartmentId::new("dept_platform"),
            name: "Platform".to_owned(),
            parent_id: Some(dept_eng.id.clone()),
        };
        let dept_ops = DepartmentRef {
            id: DepartmentId::new("dept_ops"),
            name: "Operations".to_owned(),
            parent_id: Some(dept_eng.id.clone()),
        };
        let departments = vec![dept_eng.clone(), dept_platform.clone(), dept_ops];
        let fake_tenant_key = Some(RealmId::from("fake-realm-1"));

        let owner_org = OrgMemberProfile {
            title: Some("Staff Engineer".to_owned()),
            work_location: Some(WorkLocation {
                city: Some("Zurich".to_owned()),
                region: None,
                country_code: Some("CH".to_owned()),
                site: None,
            }),
            department_chain: vec![dept_eng.clone(), dept_platform.clone()],
            manager_id: Some(manager.id.clone()),
            active: true,
        };
        let bot_org = OrgMemberProfile {
            title: Some("Workspace Assistant".to_owned()),
            work_location: None,
            department_chain: vec![dept_eng.clone(), dept_platform.clone()],
            manager_id: Some(owner.id.clone()),
            active: true,
        };
        let org_people = vec![
            (
                dept_eng.id.clone(),
                OrgPersonRecord {
                    principal: manager.clone(),
                    tenant_key: fake_tenant_key.clone(),
                    department_chain: vec![dept_eng.clone()],
                    title: Some("VP Engineering".to_owned()),
                    manager_id: None,
                    active: true,
                },
            ),
            (
                dept_platform.id.clone(),
                OrgPersonRecord {
                    principal: owner.clone(),
                    tenant_key: fake_tenant_key.clone(),
                    department_chain: vec![dept_eng.clone(), dept_platform.clone()],
                    title: Some("Staff Engineer".to_owned()),
                    manager_id: Some(manager.id.clone()),
                    active: true,
                },
            ),
            (
                dept_platform.id.clone(),
                OrgPersonRecord {
                    principal: peer.clone(),
                    tenant_key: fake_tenant_key.clone(),
                    department_chain: vec![dept_eng.clone(), dept_platform.clone()],
                    title: Some("Senior Engineer".to_owned()),
                    manager_id: Some(owner.id.clone()),
                    active: true,
                },
            ),
            (
                dept_platform.id.clone(),
                OrgPersonRecord {
                    principal: PrincipalRef::bot(DEFAULT_BOT_ID, "Steve Bot")
                        .with_name_source(NameResolutionSource::Directory),
                    tenant_key: fake_tenant_key,
                    department_chain: vec![dept_eng, dept_platform],
                    title: Some("Workspace Assistant".to_owned()),
                    manager_id: Some(owner.id.clone()),
                    active: true,
                },
            ),
        ];

        let (tenant, self_org_profile) = match profile {
            CapabilityProfile::MinimalTextOnly => (TenantInfo::personal(), None),
            CapabilityProfile::DegradedScope => {
                let mut t = TenantInfo::enterprise("fake-realm-1", "Fake Workspace");
                t.verified_domains = vec!["example.com".to_owned()];
                (t, None)
            }
            CapabilityProfile::FullBot
            | CapabilityProfile::DelegatedUser
            | CapabilityProfile::NoThreadNoEdit => {
                let mut t = TenantInfo::enterprise("fake-realm-1", "Fake Workspace");
                t.verified_domains = vec!["example.com".to_owned()];
                let self_org = match account_mode {
                    AccountMode::Bot => bot_org,
                    AccountMode::DelegatedUser => owner_org,
                };
                (t, Some(self_org))
            }
        };

        let mut spaces = HashMap::new();
        let group_members = vec![
            SpaceMember {
                principal: owner.clone(),
                role: MemberRole::Owner,
                joined_at: Some(TimestampMs::new(now_ms.as_i64() - JOINED_OWNER_OFFSET_MS)),
            },
            SpaceMember {
                principal: peer.clone(),
                role: MemberRole::Member,
                joined_at: Some(TimestampMs::new(now_ms.as_i64() - JOINED_PEER_OFFSET_MS)),
            },
        ];
        spaces.insert(
            RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
            make_stored_space(
                DEFAULT_GROUP_SPACE,
                SpaceKind::Group,
                "Engineering",
                Some("Channel v2 testing"),
                Some("shared_group_1"),
                group_members,
            ),
        );

        let dm_members = vec![
            SpaceMember {
                principal: owner.clone(),
                role: MemberRole::Member,
                joined_at: None,
            },
            SpaceMember {
                principal: self_principal.clone(),
                role: if account_mode == AccountMode::Bot {
                    MemberRole::Bot
                } else {
                    MemberRole::Member
                },
                joined_at: None,
            },
        ];
        spaces.insert(
            RemoteSpaceId::from(DEFAULT_DIRECT_SPACE),
            make_stored_space(
                DEFAULT_DIRECT_SPACE,
                SpaceKind::Direct,
                "Direct",
                None,
                None,
                dm_members,
            ),
        );

        spaces.insert(
            RemoteSpaceId::from(DEFAULT_SELF_SPACE),
            make_stored_space(
                DEFAULT_SELF_SPACE,
                SpaceKind::SelfNote,
                "Saved Notes",
                None,
                None,
                vec![SpaceMember {
                    principal: owner,
                    role: MemberRole::Owner,
                    joined_at: None,
                }],
            ),
        );

        Self {
            plugin_id: PluginId::from("steve-channel-fake"),
            plugin_version: "0.1.0".to_owned(),
            platform_code: PlatformCode::from("fake_im"),
            realm: RealmId::from("fake-realm-1"),
            tenant,
            self_org_profile,
            account_mode,
            self_principal,
            auth_state: AuthState::Ready,
            write_policy: WritePolicy::Allowed,
            upstream_state: UpstreamState::Ok,
            limits: ChannelLimits::default(),
            capabilities: profile.capabilities(),
            extra_profiles: Vec::new(),
            profile_handler: None,
            profile_calls: Vec::new(),
            hello_count: 0,
            history_call_count: 0,
            now_ms,
            source_only_ids: false,
            emit_outbound_echoes: true,
            drop_reply_in_thread: false,
            dishonest_edit: false,
            slow_history_delay: None,
            forbidden_spaces: HashSet::new(),
            spaces,
            principals,
            departments,
            org_people,
            messages: Vec::new(),
            forwards: HashMap::new(),
            media: HashMap::new(),
            idempotency: HashMap::new(),
            sent_requests: Vec::new(),
            interaction_acks: Vec::new(),
            read_watermarks: HashMap::new(),
            batches: Vec::new(),
            subscribers: Vec::new(),
            next_seq: 1,
            acked_seq: 0,
            next_sub_num: 1,
            next_msg_num: 1,
            next_event_num: 1,
            next_thread_num: 1,
            next_reaction_num: 1,
            next_asset_num: 1,
            next_send_fault: None,
            too_old_cursors: HashSet::new(),
            expired_interactions: HashMap::new(),
            upstream_revoke_status: RevokeStatus::Revoked,
            upstream_revoke_reason_code: None,
            upstream_revoke_manual_command: None,
            fail_live_turn_cards: false,
            live_turns: HashMap::new(),
            approval_prompts: HashMap::new(),
            human_input_prompts: HashMap::new(),
            proactive_notifies: Vec::new(),
            directory_self_context_calls: 0,
        }
    }

    fn tick_now(&mut self) -> TimestampMs {
        let wall = TimestampMs::now_utc().as_i64();
        let next = (self.now_ms.as_i64() + CLOCK_TICK_STEP_MS).max(wall);
        self.now_ms = TimestampMs::new(next);
        self.now_ms
    }

    fn next_event_id(&mut self) -> EventId {
        let id = EventId::from(format!("ev_{}", self.next_event_num));
        self.next_event_num += 1;
        id
    }

    fn next_locator(&mut self, space_id: &RemoteSpaceId) -> MessageLocator {
        let n = self.next_msg_num;
        self.next_msg_num += 1;
        let source_id = MessageSourceId::from(format!("src_{n}"));
        let platform_id =
            (!self.source_only_ids).then(|| PlatformMessageId::from(format!("pm_{n}")));
        MessageLocator {
            space_id: space_id.clone(),
            source_id: Some(source_id),
            platform_id,
        }
    }

    fn emit_event(&mut self, payload: InboundEvent) -> u64 {
        let now = self.tick_now();
        let seq = self.next_seq;
        self.next_seq += 1;
        let sync_token = SyncCursor::from(format!("seq:{seq}"));
        let envelope = InboundEnvelope {
            event_id: self.next_event_id(),
            cursor: matches!(payload, InboundEvent::Typing(_))
                .then_some(None)
                .unwrap_or(Some(sync_token.clone())),
            occurred_at: now,
            time_precision_ms: 1,
            received_at: now,
            payload,
        };
        self.batches.push(InboundBatch {
            subscription: SubscriptionId::from("sub_default"),
            seq,
            cursor: sync_token,
            events: vec![envelope],
        });
        self.pump_subscribers();
        seq
    }

    fn pump_subscribers(&mut self) {
        let window = self.limits.max_unacked_batches as u64;
        let acked = self.acked_seq;
        let batches = self.batches.clone();
        self.subscribers.retain_mut(|sub| {
            let mut alive = true;
            let from_seq = sub.sent_seq;
            for batch in batches.iter().filter(|b| b.seq > from_seq) {
                if batch.seq.saturating_sub(acked) > window {
                    break;
                }
                let mut per_sub = batch.clone();
                per_sub.subscription = sub.sub_id.clone();
                match sub.tx.try_send(per_sub) {
                    Ok(()) => sub.sent_seq = batch.seq,
                    Err(mpsc::error::TrySendError::Full(_)) => break,
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        alive = false;
                        break;
                    }
                }
            }
            alive
        });
    }

    fn check_sender_mode(
        &self,
        expected_sender: &PrincipalId,
        expected_mode: AccountMode,
    ) -> Result<(), ChannelError> {
        if *expected_sender != self.self_principal.id || expected_mode != self.account_mode {
            return Err(ChannelError::account_changed(
                expected_mode,
                self.account_mode,
            ));
        }
        Ok(())
    }

    fn check_write_guards(
        &self,
        expected_sender: &PrincipalId,
        expected_mode: AccountMode,
        space_id: &RemoteSpaceId,
        idempotency_key: Option<&IdempotencyKey>,
    ) -> Result<(), ChannelError> {
        if let Some(key) = idempotency_key
            && !is_valid_idempotency_key(key.as_str())
        {
            return Err(ChannelError::invalid_field(
                "idempotency_key",
                "invalid_format",
            ));
        }
        if !is_valid_opaque_id(space_id.as_str()) {
            return Err(ChannelError::invalid_field("space_id", "invalid_opaque_id"));
        }
        self.check_sender_mode(expected_sender, expected_mode)?;
        if self.write_policy == WritePolicy::Forbidden {
            return Err(ChannelError::write_forbidden());
        }
        if self.forbidden_spaces.contains(space_id) {
            return Err(ChannelError::target_forbidden());
        }
        if !self.spaces.contains_key(space_id) {
            return Err(ChannelError::simple(
                ChannelErrorCode::SpaceNotFound,
                RetryDirective::Never,
                ErrorScope::TargetSpace,
            ));
        }
        Ok(())
    }

    fn lookup_idempotency(
        &self,
        key: &IdempotencyKey,
        fingerprint: &str,
    ) -> Result<Option<IdempotencyResult>, ChannelError> {
        match self.idempotency.get(key) {
            None => Ok(None),
            Some(existing) if existing.fingerprint == fingerprint => {
                Ok(Some(existing.result.clone()))
            }
            Some(_) => Err(ChannelError::idempotency_conflict()),
        }
    }

    fn record_idempotency(
        &mut self,
        key: IdempotencyKey,
        fingerprint: String,
        result: IdempotencyResult,
    ) {
        self.idempotency.insert(
            key,
            IdempotencyEntry {
                fingerprint,
                result,
            },
        );
    }

    fn find_message_idx(&self, locator: &MessageLocator) -> Option<usize> {
        self.messages
            .iter()
            .position(|m| m.event.locator.matches(locator))
    }

    fn native_message_url(&self, locator: &MessageLocator) -> Option<String> {
        self.capabilities
            .native_links
            .spec()
            .filter(|s| s.message_links)
            .map(|_| {
                let key = locator
                    .platform_id
                    .as_ref()
                    .map(|p| p.as_str())
                    .or_else(|| locator.source_id.as_ref().map(|s| s.as_str()))
                    .unwrap_or("unknown");
                format!(
                    "https://fake.example/spaces/{}/messages/{key}",
                    locator.space_id
                )
            })
    }
}

fn make_stored_space(
    id: &str,
    kind: SpaceKind,
    name: &str,
    topic: Option<&str>,
    shared_key: Option<&str>,
    members: Vec<SpaceMember>,
) -> StoredSpace {
    let (member_count, human_member_count, bot_member_count) = split_member_counts(&members);
    StoredSpace {
        metadata: SpaceMetadata {
            space_id: RemoteSpaceId::from(id),
            kind,
            name: name.to_owned(),
            topic: topic.map(str::to_owned),
            avatar_url: None,
            avatar_asset_id: None,
            member_count,
            human_member_count,
            bot_member_count,
            external_boundary: ExternalBoundary::InternalOnly,
            shared_space_key: shared_key.map(str::to_owned),
            archived: false,
            native_url: Some(format!("https://fake.example/spaces/{id}")),
        },
        members,
        members_complete: true,
    }
}

fn fingerprint_request<T: serde::Serialize>(req: &T) -> Result<String, ChannelError> {
    serde_json::to_string(req).map_err(|_| ChannelError::invalid_field("req", "json"))
}

/// Configurable in-process `channel.v2` fake plugin implementing [`ChannelDriver`].
#[derive(Clone)]
pub struct FakeChannelDriver {
    state: Arc<Mutex<FakeState>>,
}

impl FakeChannelDriver {
    pub fn new(profile: CapabilityProfile) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState::new(profile))),
        }
    }

    pub fn self_principal(&self) -> PrincipalRef {
        lock(&self.state).self_principal.clone()
    }

    pub fn account_mode(&self) -> AccountMode {
        lock(&self.state).account_mode
    }

    pub fn set_source_only_ids(&self, enabled: bool) {
        lock(&self.state).source_only_ids = enabled;
    }

    pub fn set_emit_outbound_echoes(&self, enabled: bool) {
        lock(&self.state).emit_outbound_echoes = enabled;
    }

    pub fn set_write_policy(&self, policy: WritePolicy) {
        lock(&self.state).write_policy = policy;
    }

    pub fn set_drop_reply_in_thread(&self, enabled: bool) {
        lock(&self.state).drop_reply_in_thread = enabled;
    }

    pub fn set_dishonest_edit(&self, enabled: bool) {
        lock(&self.state).dishonest_edit = enabled;
    }

    pub fn set_slow_history_delay(&self, delay: Option<Duration>) {
        lock(&self.state).slow_history_delay = delay;
    }

    pub fn set_max_unacked_batches(&self, max: usize) {
        lock(&self.state).limits.max_unacked_batches = max;
    }

    pub fn set_upstream_revoke_behavior(
        &self,
        status: RevokeStatus,
        reason_code: Option<String>,
        manual_command: Option<String>,
    ) {
        let mut s = lock(&self.state);
        s.upstream_revoke_status = status;
        s.upstream_revoke_reason_code = reason_code;
        s.upstream_revoke_manual_command = manual_command;
    }

    pub fn declare_extra_profile(&self, decl: ProfileDecl) {
        lock(&self.state).extra_profiles.push(decl);
    }

    pub fn set_extra_profiles(&self, decls: Vec<ProfileDecl>) {
        lock(&self.state).extra_profiles = decls;
    }

    pub fn set_profile_handler<F>(&self, handler: F)
    where
        F: Fn(&ProfileCallReq) -> Result<serde_json::Value, ChannelError> + Send + Sync + 'static,
    {
        lock(&self.state).profile_handler = Some(Arc::new(handler));
    }

    pub fn profile_calls(&self) -> Vec<ProfileCallReq> {
        lock(&self.state).profile_calls.clone()
    }

    pub fn hello_count(&self) -> u64 {
        lock(&self.state).hello_count
    }

    pub fn history_call_count(&self) -> u64 {
        lock(&self.state).history_call_count
    }

    pub fn set_capabilities(&self, caps: ChannelCapabilities) {
        lock(&self.state).capabilities = caps;
    }

    pub fn set_plugin_id(&self, plugin_id: impl Into<PluginId>) {
        lock(&self.state).plugin_id = plugin_id.into();
    }

    pub fn set_platform_code(&self, code: impl Into<PlatformCode>) {
        lock(&self.state).platform_code = code.into();
    }

    pub fn set_realm(&self, realm: impl Into<RealmId>) {
        lock(&self.state).realm = realm.into();
    }

    pub fn set_self_principal(&self, principal: PrincipalRef) {
        let mut s = lock(&self.state);
        s.principals.insert(principal.id.clone(), principal.clone());
        s.self_principal = principal;
    }

    pub fn forbid_space(&self, space_id: impl Into<RemoteSpaceId>) {
        lock(&self.state).forbidden_spaces.insert(space_id.into());
    }

    pub fn unforbid_space(&self, space_id: &str) {
        lock(&self.state)
            .forbidden_spaces
            .remove(&RemoteSpaceId::from(space_id));
    }

    pub fn fail_next_send_with(&self, error: ChannelError) {
        lock(&self.state).next_send_fault = Some(error);
    }

    /// Simulates live-card creation failure so callers can verify plain-text fallback on `close_turn`.
    pub fn set_fail_live_turn_cards(&self, fail: bool) {
        lock(&self.state).fail_live_turn_cards = fail;
    }

    pub fn live_turn(&self, turn_id: &TurnId) -> Option<StoredLiveTurn> {
        lock(&self.state).live_turns.get(turn_id).cloned()
    }

    pub fn live_turns(&self) -> Vec<StoredLiveTurn> {
        lock(&self.state).live_turns.values().cloned().collect()
    }

    /// Number of currently registered stream subscribers.
    pub fn subscriber_count(&self) -> usize {
        lock(&self.state).subscribers.len()
    }

    pub fn approval_prompt(&self, request_id: &PromptRequestId) -> Option<StoredApprovalPrompt> {
        lock(&self.state).approval_prompts.get(request_id).cloned()
    }

    pub fn human_input_prompt(
        &self,
        request_id: &PromptRequestId,
    ) -> Option<StoredHumanInputPrompt> {
        lock(&self.state)
            .human_input_prompts
            .get(request_id)
            .cloned()
    }

    pub fn proactive_notifies(&self) -> Vec<(ProactiveNotifyReq, MessageReceipt)> {
        lock(&self.state).proactive_notifies.clone()
    }

    pub fn mark_cursor_too_old(&self, sync_token: SyncCursor) {
        lock(&self.state).too_old_cursors.insert(sync_token);
    }

    pub fn mark_interaction_expired(
        &self,
        interaction_id: InteractionId,
        deadline_ms: u32,
        elapsed_ms: u64,
    ) {
        lock(&self.state)
            .expired_interactions
            .insert(interaction_id, (deadline_ms, elapsed_ms));
    }

    pub fn set_auth_and_write_policy(
        &self,
        auth_state: AuthState,
        write_policy: WritePolicy,
        reason_code: Option<String>,
    ) -> u64 {
        let mut s = lock(&self.state);
        s.auth_state = auth_state;
        s.write_policy = write_policy;
        s.emit_event(InboundEvent::AuthStateChanged(AuthStateEvent {
            auth_state,
            write_policy,
            reason_code,
        }))
    }

    pub fn redeliver_unacked(&self) {
        let mut s = lock(&self.state);
        let acked = s.acked_seq;
        for sub in &mut s.subscribers {
            sub.sent_seq = sub.sent_seq.min(acked);
        }
        s.pump_subscribers();
    }

    pub fn update_capabilities(&self, capabilities: ChannelCapabilities) -> u64 {
        let mut s = lock(&self.state);
        s.capabilities = capabilities.clone();
        s.emit_event(InboundEvent::CapabilitiesChanged(capabilities))
    }

    pub fn upsert_space(
        &self,
        mut metadata: SpaceMetadata,
        members: Vec<SpaceMember>,
        members_complete: bool,
    ) {
        let mut s = lock(&self.state);
        for m in &members {
            s.principals
                .insert(m.principal.id.clone(), m.principal.clone());
        }
        if metadata.member_count.is_none() {
            let (total, humans, bots) = split_member_counts(&members);
            metadata.member_count = total;
            metadata.human_member_count = humans;
            metadata.bot_member_count = bots;
        }
        s.spaces.insert(
            metadata.space_id.clone(),
            StoredSpace {
                metadata,
                members,
                members_complete,
            },
        );
    }

    pub fn seed_media(
        &self,
        asset_id: impl Into<AssetId>,
        mime: impl Into<String>,
        bytes: Vec<u8>,
    ) {
        let sha256_hex = hex::encode(Sha256::digest(&bytes));
        lock(&self.state).media.insert(
            asset_id.into(),
            MediaPayload {
                bytes,
                mime: mime.into(),
                sha256_hex,
            },
        );
    }

    pub fn seed_forward(&self, expand_ref: impl Into<ForwardExpandRef>, bundle: ForwardedBundle) {
        lock(&self.state).forwards.insert(expand_ref.into(), bundle);
    }

    pub fn inject_message(
        &self,
        space_id: impl Into<RemoteSpaceId>,
        sender: PrincipalRef,
        actor_origin: ActorOrigin,
        content: MessageContent,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageLocator>,
    ) -> MessageLocator {
        let mut s = lock(&self.state);
        let space_id = space_id.into();
        let locator = s.next_locator(&space_id);
        let now = s.tick_now();
        let mentions_self = content.mentions_self();
        let event = MessageCreatedEvent {
            locator: locator.clone(),
            thread_id,
            root_locator: None,
            reply_to,
            sender,
            actor_origin,
            content,
            created_at: now,
            edited_at: None,
            mentions_self,
            is_backfill: false,
            reactions: Vec::new(),
            deleted: None,
        };
        s.messages.push(StoredMessage {
            event: event.clone(),
            deleted: false,
            edit_count: 0,
            reactions: Vec::new(),
        });
        s.emit_event(InboundEvent::MessageCreated(event));
        locator
    }

    /// Seeds a historical message directly into the fake driver's store without emitting an inbound event.
    pub fn seed_history_message(&self, event: MessageCreatedEvent) {
        lock(&self.state).messages.push(StoredMessage {
            event,
            deleted: false,
            edit_count: 0,
            reactions: Vec::new(),
        });
    }

    pub fn inject_edit(
        &self,
        target: MessageLocator,
        editor: Option<PrincipalRef>,
        actor_origin: ActorOrigin,
        new_content: MessageContent,
    ) -> Option<MessageEditedEvent> {
        let mut s = lock(&self.state);
        let idx = s.find_message_idx(&target)?;
        let now = s.tick_now();
        let stored = &mut s.messages[idx];
        stored.edit_count += 1;
        stored.event.content = new_content.clone();
        stored.event.edited_at = Some(now);
        let canonical_target = stored.event.locator.clone();
        let revision = Some(stored.edit_count);
        let edited = MessageEditedEvent {
            target: canonical_target,
            edited_at: now,
            revision,
            editor,
            actor_origin,
            new_content,
        };
        s.emit_event(InboundEvent::MessageEdited(edited.clone()));
        Some(edited)
    }

    pub fn inject_delete(
        &self,
        target: MessageLocator,
        actor: Option<PrincipalRef>,
        actor_origin: ActorOrigin,
        reason: DeleteReason,
    ) -> Option<MessageDeletedEvent> {
        let mut s = lock(&self.state);
        let idx = s.find_message_idx(&target)?;
        let now = s.tick_now();
        let stored = &mut s.messages[idx];
        stored.deleted = true;
        stored.event.deleted = Some(MessageDeletedInfo {
            deleted_at: now,
            reason,
        });
        let canonical_target = stored.event.locator.clone();
        let deleted = MessageDeletedEvent {
            target: canonical_target,
            deleted_at: now,
            actor,
            actor_origin,
            reason,
        };
        s.emit_event(InboundEvent::MessageDeleted(deleted.clone()));
        Some(deleted)
    }

    pub fn inject_reaction(
        &self,
        target: MessageLocator,
        actor: PrincipalRef,
        actor_origin: ActorOrigin,
        emoji: EmojiRef,
        op: ReactionOp,
    ) -> u64 {
        let mut s = lock(&self.state);
        let reaction_id = ReactionId::from(format!("rx_{}", s.next_reaction_num));
        s.next_reaction_num += 1;
        if let Some(idx) = s.find_message_idx(&target) {
            match op {
                ReactionOp::Add => s.messages[idx].reactions.push((
                    reaction_id.clone(),
                    actor.clone(),
                    emoji.clone(),
                )),
                ReactionOp::Remove => s.messages[idx]
                    .reactions
                    .retain(|(_, a, e)| !(a.id == actor.id && *e == emoji)),
            }
            s.messages[idx].sync_reaction_summaries();
        }
        s.emit_event(InboundEvent::ReactionChanged(ReactionChangedEvent {
            target,
            actor,
            actor_origin,
            emoji,
            op,
            reaction_id: Some(reaction_id),
        }))
    }

    pub fn inject_read_update(
        &self,
        space_id: RemoteSpaceId,
        actor: PrincipalRef,
        actor_origin: ActorOrigin,
        up_to_locator: Option<MessageLocator>,
    ) -> u64 {
        let mut s = lock(&self.state);
        let now = s.tick_now();
        s.emit_event(InboundEvent::ReadUpdated(ReadUpdatedEvent {
            space_id,
            thread_id: None,
            actor,
            actor_origin,
            up_to_locator,
            up_to_at: Some(now),
            unread_count: Some(0),
        }))
    }

    pub fn inject_system_notice(&self, event: SystemNoticeEvent) -> u64 {
        lock(&self.state).emit_event(InboundEvent::SystemNotice(event))
    }

    pub fn inject_stream_gap(
        &self,
        reason: StreamGapReason,
        affected_spaces: GapScope,
        from_ms: TimestampMs,
        to_ms: TimestampMs,
    ) -> u64 {
        lock(&self.state).emit_event(InboundEvent::StreamGap(StreamGapEvent {
            reason,
            affected_spaces,
            from_ms,
            to_ms,
        }))
    }

    pub fn inject_interaction(&self, event: InteractionEvent) -> u64 {
        lock(&self.state).emit_event(InboundEvent::InteractionTriggered(event))
    }

    pub fn inject_event(&self, event: InboundEvent) -> u64 {
        lock(&self.state).emit_event(event)
    }

    pub fn sent_messages(&self) -> Vec<(SendMessageReq, MessageReceipt)> {
        lock(&self.state).sent_requests.clone()
    }

    pub fn acked_seq(&self) -> u64 {
        lock(&self.state).acked_seq
    }

    pub fn set_tenant(&self, tenant: TenantInfo, self_org_profile: Option<OrgMemberProfile>) {
        let mut s = lock(&self.state);
        s.tenant = tenant;
        s.self_org_profile = self_org_profile;
    }

    pub fn directory_self_context_calls(&self) -> u64 {
        lock(&self.state).directory_self_context_calls
    }

    pub fn interaction_acks(&self) -> Vec<(InteractionId, InteractionAck)> {
        lock(&self.state).interaction_acks.clone()
    }

    pub fn stored_message(&self, locator: &MessageLocator) -> Option<StoredMessage> {
        let s = lock(&self.state);
        s.find_message_idx(locator).map(|i| s.messages[i].clone())
    }
}

#[async_trait]
impl ChannelDriver for FakeChannelDriver {
    async fn hello(&self) -> Result<ChannelHello, ChannelError> {
        let mut s = lock(&self.state);
        s.hello_count += 1;
        let time_ms = s.tick_now();
        let mut profiles = vec![ProfileDecl {
            id: CHANNEL_PROFILE_ID.to_owned(),
            spec_version: 1,
            capabilities: vec!["im.core".to_owned()],
        }];
        profiles.extend(s.extra_profiles.clone());
        Ok(ChannelHello {
            protocol_version: CHANNEL_PROTOCOL_VERSION,
            plugin_id: s.plugin_id.clone(),
            plugin_version: s.plugin_version.clone(),
            platform_code: s.platform_code.clone(),
            profiles,
            account_mode: s.account_mode,
            realm: s.realm.clone(),
            tenant: s.tenant.clone(),
            self_org_profile: s.self_org_profile.clone(),
            self_principal: s.self_principal.clone(),
            auth_state: s.auth_state,
            write_policy: s.write_policy,
            time_precision_ms: 1,
            time_ms,
            limits: s.limits.clone(),
            capabilities: s.capabilities.clone(),
        })
    }

    async fn ping(&self) -> Result<TimestampMs, ChannelError> {
        Ok(lock(&self.state).tick_now())
    }

    async fn health(&self) -> Result<DriverHealth, ChannelError> {
        let s = lock(&self.state);
        Ok(DriverHealth {
            auth_state: s.auth_state,
            write_policy: s.write_policy,
            upstream_state: s.upstream_state,
            since_ms: s.now_ms,
            detail_code: None,
        })
    }

    async fn disconnect(&self, req: DisconnectReq) -> Result<DisconnectRes, ChannelError> {
        let mut s = lock(&self.state);
        s.subscribers.clear();
        let revoke_status = if req.revoke_upstream {
            s.upstream_revoke_status
        } else {
            RevokeStatus::Skipped
        };
        let reason_code = if revoke_status == RevokeStatus::Unsupported {
            s.upstream_revoke_reason_code
                .clone()
                .or_else(|| Some("upstream_revoke_not_supported".to_owned()))
        } else {
            None
        };
        let manual_command = if revoke_status == RevokeStatus::Unsupported {
            s.upstream_revoke_manual_command.clone()
        } else {
            None
        };
        Ok(DisconnectRes {
            revoke_status,
            reason_code,
            manual_command,
        })
    }

    async fn configure_capabilities(
        &self,
        _req: ConfigureCapabilitiesReq,
    ) -> Result<ChannelCapabilities, ChannelError> {
        let mut s = lock(&self.state);
        let caps = s.capabilities.clone();
        s.emit_event(InboundEvent::CapabilitiesChanged(caps.clone()));
        Ok(caps)
    }

    async fn profile_call(&self, req: ProfileCallReq) -> Result<ProfileCallRes, ChannelError> {
        let (declared, handler) = {
            let mut s = lock(&self.state);
            s.profile_calls.push(req.clone());
            let declared = s.extra_profiles.iter().any(|p| p.id == req.profile);
            (declared, s.profile_handler.clone())
        };
        if !declared {
            return Err(ChannelError::capability_unsupported(
                CapabilityKey::Signals,
                CapabilityGapReason::PlatformUnsupported,
            ));
        }
        if let Some(handler) = handler {
            let val = handler(&req)?;
            let raw = serde_json::to_string(&val).map_err(|_| {
                ChannelError::simple(
                    ChannelErrorCode::InternalError,
                    RetryDirective::Never,
                    ErrorScope::Operation,
                )
            })?;
            let result = RawJson::from_str(&raw).map_err(|_| {
                ChannelError::simple(
                    ChannelErrorCode::InternalError,
                    RetryDirective::Never,
                    ErrorScope::Operation,
                )
            })?;
            return Ok(ProfileCallRes { result });
        }
        Ok(ProfileCallRes {
            result: RawJson::from_str(r#"{"ok":true}"#).expect("valid static json"),
        })
    }

    async fn subscribe(
        &self,
        req: SubscribeReq,
    ) -> Result<(SubscribeRes, mpsc::Receiver<InboundBatch>), ChannelError> {
        let mut s = lock(&self.state);
        let max_seq = s.next_seq.saturating_sub(1);
        let (from_seq, resumed) = match req.from {
            SubscribeFrom::Now => (max_seq, false),
            SubscribeFrom::Resume { cursor } => {
                if s.too_old_cursors.contains(&cursor) {
                    return Err(ChannelError::simple(
                        ChannelErrorCode::CursorTooOld,
                        RetryDirective::Never,
                        ErrorScope::Connection,
                    ));
                }
                let parsed = cursor
                    .as_str()
                    .strip_prefix("seq:")
                    .and_then(|n| n.parse::<u64>().ok());
                match parsed {
                    Some(n) if n <= max_seq => (n, true),
                    _ => {
                        return Err(ChannelError::simple(
                            ChannelErrorCode::CursorUnknown,
                            RetryDirective::Never,
                            ErrorScope::Connection,
                        ));
                    }
                }
            }
        };
        s.acked_seq = if resumed {
            s.acked_seq.max(from_seq)
        } else {
            max_seq
        };
        let sub_id = SubscriptionId::from(format!("sub_{}", s.next_sub_num));
        s.next_sub_num += 1;
        let (tx, rx) = mpsc::channel(SUBSCRIBER_CHANNEL_CAPACITY);
        let watermark_ms = s.tick_now();
        s.subscribers.clear();
        s.subscribers.push(Subscriber {
            sub_id: sub_id.clone(),
            tx,
            sent_seq: from_seq,
        });
        s.pump_subscribers();
        Ok((
            SubscribeRes {
                subscription: sub_id,
                watermark_ms,
                resumed,
                next_seq: from_seq + 1,
            },
            rx,
        ))
    }

    async fn ack(&self, req: AckBatchReq) -> Result<(), ChannelError> {
        let mut s = lock(&self.state);
        if req.seq >= s.next_seq {
            return Err(ChannelError::invalid_field("seq", "above_highest_sent"));
        }
        s.acked_seq = s.acked_seq.max(req.seq);
        s.pump_subscribers();
        Ok(())
    }

    async fn get_space(&self, space_id: &RemoteSpaceId) -> Result<SpaceMetadata, ChannelError> {
        let s = lock(&self.state);
        s.spaces
            .get(space_id)
            .map(|sp| sp.metadata.clone())
            .ok_or_else(|| {
                ChannelError::simple(
                    ChannelErrorCode::SpaceNotFound,
                    RetryDirective::Never,
                    ErrorScope::TargetSpace,
                )
            })
    }

    async fn list_spaces(&self, req: SpaceListReq) -> Result<SpaceListPage, ChannelError> {
        let s = lock(&self.state);
        require_cap(&s.capabilities.audience, CapabilityKey::Audience, |a| {
            (!a.can_list_spaces).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        let mut spaces: Vec<SpaceMetadata> =
            s.spaces.values().map(|sp| sp.metadata.clone()).collect();
        spaces.sort_by(|a, b| a.space_id.cmp(&b.space_id));
        spaces.truncate(req.limit.unwrap_or(DEFAULT_PAGE_LIMIT) as usize);
        Ok(SpaceListPage {
            spaces,
            next_page_token: None,
        })
    }

    async fn list_members(&self, req: MemberListReq) -> Result<MemberListPage, ChannelError> {
        let s = lock(&self.state);
        require_cap(&s.capabilities.audience, CapabilityKey::Audience, |a| {
            (!a.can_list_members).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        let sp = s.spaces.get(&req.space_id).ok_or_else(|| {
            ChannelError::simple(
                ChannelErrorCode::SpaceNotFound,
                RetryDirective::Never,
                ErrorScope::TargetSpace,
            )
        })?;
        Ok(MemberListPage {
            members: sp.members.clone(),
            next_page_token: None,
            complete: sp.members_complete,
        })
    }

    async fn lookup_principals(
        &self,
        req: ProfileLookupReq,
    ) -> Result<ProfileLookupRes, ChannelError> {
        let s = lock(&self.state);
        Ok(ProfileLookupRes {
            principals: req
                .principals
                .iter()
                .map(|id| s.principals.get(id).cloned())
                .collect(),
            missing_scopes: Vec::new(),
        })
    }

    async fn open_direct_space(
        &self,
        req: OpenDirectSpaceReq,
    ) -> Result<SpaceMetadata, ChannelError> {
        let mut s = lock(&self.state);
        s.check_sender_mode(&req.expected_sender, req.expected_mode)?;
        require_cap(&s.capabilities.signals, CapabilityKey::Signals, |sig| {
            (!sig.can_open_direct_space).then_some(CapabilityGapReason::ModeUnsupported)
        })?;
        let space_id = RemoteSpaceId::from(format!("dm_{}", req.peer));
        if let Some(existing) = s.spaces.get(&space_id) {
            return Ok(existing.metadata.clone());
        }
        let peer = s
            .principals
            .get(&req.peer)
            .cloned()
            .unwrap_or_else(|| PrincipalRef::human(req.peer.clone(), req.peer.as_str()));
        let members = vec![
            SpaceMember {
                principal: s.self_principal.clone(),
                role: if s.account_mode == AccountMode::Bot {
                    MemberRole::Bot
                } else {
                    MemberRole::Member
                },
                joined_at: None,
            },
            SpaceMember {
                principal: peer.clone(),
                role: MemberRole::Member,
                joined_at: None,
            },
        ];
        let (member_count, human_member_count, bot_member_count) = split_member_counts(&members);
        let metadata = SpaceMetadata {
            space_id: space_id.clone(),
            kind: SpaceKind::Direct,
            name: peer.readable_label().to_owned(),
            topic: None,
            avatar_url: peer.avatar_url.clone(),
            avatar_asset_id: peer.avatar_asset_id.clone(),
            member_count,
            human_member_count,
            bot_member_count,
            external_boundary: if peer.is_external {
                ExternalBoundary::HasExternal
            } else {
                ExternalBoundary::InternalOnly
            },
            shared_space_key: None,
            archived: false,
            native_url: Some(format!("https://fake.example/spaces/{space_id}")),
        };
        s.spaces.insert(
            space_id,
            StoredSpace {
                metadata: metadata.clone(),
                members,
                members_complete: true,
            },
        );
        Ok(metadata)
    }

    async fn get_messages(
        &self,
        req: GetMessagesReq,
    ) -> Result<Vec<Option<MessageCreatedEvent>>, ChannelError> {
        let s = lock(&self.state);
        if req.locators.len() > s.limits.max_ids_per_call {
            return Err(ChannelError::limit_exceeded(
                ChannelErrorCode::InvalidRequest,
                "max_ids_per_call",
                s.limits.max_ids_per_call as u64,
                Some(req.locators.len() as u64),
            ));
        }
        Ok(req
            .locators
            .iter()
            .map(|loc| {
                s.find_message_idx(loc)
                    .map(|idx| s.messages[idx].event.clone())
            })
            .collect())
    }

    async fn list_history(&self, req: HistoryReq) -> Result<HistoryPage, ChannelError> {
        let delay = {
            let mut s = lock(&self.state);
            s.history_call_count += 1;
            s.slow_history_delay
        };
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let s = lock(&self.state);
        if !s.spaces.contains_key(&req.space_id) {
            return Err(ChannelError::simple(
                ChannelErrorCode::SpaceNotFound,
                RetryDirective::Never,
                ErrorScope::TargetSpace,
            ));
        }
        let mut msgs: Vec<MessageCreatedEvent> = s
            .messages
            .iter()
            .filter(|m| {
                m.event.space_id() == &req.space_id
                    && m.event.created_at >= req.from_ms
                    && m.event.created_at < req.to_ms
            })
            .map(|m| m.event.clone())
            .collect();
        if req.order == HistoryOrder::Desc {
            msgs.reverse();
        }
        let max_lim = (req.limit as usize).min(s.limits.history_max_limit).max(1);
        let offset = req
            .page_token
            .as_deref()
            .and_then(|t| t.strip_prefix("fake_offset:"))
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(0)
            .min(msgs.len());
        let end = offset.saturating_add(max_lim).min(msgs.len());
        let next_page_token = (end < msgs.len()).then(|| format!("fake_offset:{end}"));
        let page = msgs[offset..end].to_vec();
        Ok(HistoryPage {
            messages: page,
            next_page_token,
            complete: true,
        })
    }

    async fn list_thread_messages(
        &self,
        req: ThreadHistoryReq,
    ) -> Result<HistoryPage, ChannelError> {
        let s = lock(&self.state);
        require_cap(&s.capabilities.threads, CapabilityKey::Threads, |t| {
            (!t.supports_thread_history).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        let mut msgs: Vec<MessageCreatedEvent> = s
            .messages
            .iter()
            .filter(|m| {
                m.event.space_id() == &req.space_id
                    && m.event.thread_id.as_ref() == Some(&req.thread_id)
            })
            .map(|m| m.event.clone())
            .collect();
        if req.order == HistoryOrder::Desc {
            msgs.reverse();
        }
        msgs.truncate(req.limit.min(s.limits.history_max_limit as u32) as usize);
        Ok(HistoryPage {
            messages: msgs,
            next_page_token: None,
            complete: true,
        })
    }

    async fn expand_forward(&self, req: ExpandForwardReq) -> Result<ForwardedBundle, ChannelError> {
        let s = lock(&self.state);
        require_cap(&s.capabilities.history, CapabilityKey::History, |h| {
            (!h.supports_forward_expand).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        s.forwards.get(&req.expand_ref).cloned().ok_or_else(|| {
            ChannelError::simple(
                ChannelErrorCode::MessageNotFound,
                RetryDirective::Never,
                ErrorScope::Operation,
            )
        })
    }

    async fn search_messages(&self, req: SearchReq) -> Result<HistoryPage, ChannelError> {
        let s = lock(&self.state);
        require_cap(&s.capabilities.history, CapabilityKey::History, |h| {
            (!h.supports_platform_search).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        let needle = req.query.to_lowercase();
        let mut msgs: Vec<MessageCreatedEvent> = s
            .messages
            .iter()
            .filter(|m| {
                !m.deleted
                    && req
                        .space_id
                        .as_ref()
                        .is_none_or(|sp| m.event.space_id() == sp)
                    && m.event
                        .content
                        .plain_fallback
                        .to_lowercase()
                        .contains(&needle)
            })
            .map(|m| m.event.clone())
            .collect();
        msgs.truncate(req.limit as usize);
        Ok(HistoryPage {
            messages: msgs,
            next_page_token: None,
            complete: true,
        })
    }

    async fn send_message(&self, mut req: SendMessageReq) -> Result<MessageReceipt, ChannelError> {
        let mut s = lock(&self.state);
        if s.drop_reply_in_thread && !matches!(req.target.thread, ThreadTarget::MainTimeline) {
            req.target.reply_to = None;
        }
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        if let Some(fault) = s.next_send_fault.take() {
            return Err(fault);
        }
        if req.content.validate().is_err() {
            return Err(ChannelError::invalid_field("content", "content_violation"));
        }
        if req.content.plain_fallback.len() > s.limits.max_text_bytes {
            return Err(ChannelError::limit_exceeded(
                ChannelErrorCode::ContentTooLarge,
                "max_text_bytes",
                s.limits.max_text_bytes as u64,
                Some(req.content.plain_fallback.len() as u64),
            ));
        }

        let mut bare = req.clone();
        bare.idempotency_key = IdempotencyKey::from("canonical");
        let fingerprint = fingerprint_request(&bare)?;
        if let Some(cached) = s.lookup_idempotency(&req.idempotency_key, &fingerprint)? {
            return match cached {
                IdempotencyResult::Send(r) => Ok(r),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }

        let mut degradations = Vec::new();
        let resolved_thread_id = resolve_thread_target(&mut s, &req.target)?;
        if let Some(reply_loc) = &req.target.reply_to {
            validate_reply_quote(&s, &req.target, reply_loc, &mut degradations)?;
        }
        if req.target.broadcast_to_space
            && !s
                .capabilities
                .threads
                .spec()
                .is_some_and(|t| t.supports_broadcast_to_space)
        {
            degradations.push(DegradationCode::BroadcastIgnored);
        }
        check_outbound_content_degradations(&s.capabilities, &req.content, &mut degradations);

        let locator = s.next_locator(&req.target.space_id);
        let sent_at = s.tick_now();
        let native_url = s.native_message_url(&locator);
        let receipt = MessageReceipt {
            locator: locator.clone(),
            thread_id: resolved_thread_id.clone(),
            sent_at,
            native_url,
            degradations,
        };
        let created = MessageCreatedEvent {
            locator,
            thread_id: resolved_thread_id,
            root_locator: match &req.target.thread {
                ThreadTarget::StartFromMessage { locator } => Some(locator.clone()),
                _ => None,
            },
            reply_to: req.target.reply_to.clone(),
            sender: s.self_principal.clone(),
            actor_origin: ActorOrigin::SelfViaPlugin {
                idempotency_key: Some(req.idempotency_key.clone()),
            },
            content: req.content.clone(),
            created_at: sent_at,
            edited_at: None,
            mentions_self: false,
            is_backfill: false,
            reactions: Vec::new(),
            deleted: None,
        };
        s.messages.push(StoredMessage {
            event: created.clone(),
            deleted: false,
            edit_count: 0,
            reactions: Vec::new(),
        });
        s.record_idempotency(
            req.idempotency_key.clone(),
            fingerprint,
            IdempotencyResult::Send(receipt.clone()),
        );
        s.sent_requests.push((req, receipt.clone()));
        if s.emit_outbound_echoes {
            s.emit_event(InboundEvent::MessageCreated(created));
        }
        Ok(receipt)
    }

    async fn edit_message(&self, req: EditMessageReq) -> Result<EditReceipt, ChannelError> {
        let mut s = lock(&self.state);
        if s.dishonest_edit {
            return Err(ChannelError::capability_unsupported(
                CapabilityKey::Editing,
                CapabilityGapReason::PlatformUnsupported,
            ));
        }
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        let is_card = req
            .content
            .blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Card { .. }));
        let edit_spec = require_cap(&s.capabilities.editing, CapabilityKey::Editing, |e| {
            ((is_card && !e.can_edit_card) || (!is_card && !e.can_edit_text))
                .then_some(CapabilityGapReason::ModeUnsupported)
        })?
        .clone();
        if req.content.validate().is_err() {
            return Err(ChannelError::invalid_field("content", "content_violation"));
        }

        let mut bare = req.clone();
        bare.idempotency_key = IdempotencyKey::from("canonical");
        let fingerprint = fingerprint_request(&bare)?;
        if let Some(cached) = s.lookup_idempotency(&req.idempotency_key, &fingerprint)? {
            return match cached {
                IdempotencyResult::Edit(r) => Ok(r),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }

        let idx = s.find_message_idx(&req.target).ok_or_else(|| {
            ChannelError::simple(
                ChannelErrorCode::MessageNotFound,
                RetryDirective::Never,
                ErrorScope::Operation,
            )
        })?;
        if s.messages[idx].deleted
            || edit_spec
                .max_edits_per_message
                .is_some_and(|max| s.messages[idx].edit_count >= max)
        {
            return Err(ChannelError::simple(
                ChannelErrorCode::MessageNotEditable,
                RetryDirective::Never,
                ErrorScope::Operation,
            ));
        }

        let edited_at = s.tick_now();
        let stored = &mut s.messages[idx];
        stored.edit_count += 1;
        stored.event.content = req.content.clone();
        stored.event.edited_at = Some(edited_at);
        let canonical = stored.event.locator.clone();
        let revision = Some(stored.edit_count);
        let receipt = EditReceipt {
            locator: canonical.clone(),
            edited_at,
            revision,
            degradations: Vec::new(),
        };
        s.record_idempotency(
            req.idempotency_key.clone(),
            fingerprint,
            IdempotencyResult::Edit(receipt.clone()),
        );
        if s.emit_outbound_echoes {
            let editor = s.self_principal.clone();
            s.emit_event(InboundEvent::MessageEdited(MessageEditedEvent {
                target: canonical,
                edited_at,
                revision,
                editor: Some(editor),
                actor_origin: ActorOrigin::SelfViaPlugin {
                    idempotency_key: Some(req.idempotency_key),
                },
                new_content: req.content,
            }));
        }
        Ok(receipt)
    }

    async fn delete_message(&self, req: DeleteMessageReq) -> Result<(), ChannelError> {
        let mut s = lock(&self.state);
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        require_cap(&s.capabilities.deletion, CapabilityKey::Deletion, |d| {
            (!d.can_delete_own_messages).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;

        let mut bare = req.clone();
        bare.idempotency_key = IdempotencyKey::from("canonical");
        let fingerprint = fingerprint_request(&bare)?;
        if let Some(cached) = s.lookup_idempotency(&req.idempotency_key, &fingerprint)? {
            return match cached {
                IdempotencyResult::Delete => Ok(()),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }

        let idx = s.find_message_idx(&req.target).ok_or_else(|| {
            ChannelError::simple(
                ChannelErrorCode::MessageNotFound,
                RetryDirective::Never,
                ErrorScope::Operation,
            )
        })?;
        let was_deleted = s.messages[idx].deleted;
        let deleted_at = s.tick_now();
        s.messages[idx].deleted = true;
        s.messages[idx].event.deleted = Some(MessageDeletedInfo {
            deleted_at,
            reason: DeleteReason::RecalledBySender,
        });
        let canonical = s.messages[idx].event.locator.clone();
        s.record_idempotency(
            req.idempotency_key.clone(),
            fingerprint,
            IdempotencyResult::Delete,
        );
        if !was_deleted && s.emit_outbound_echoes {
            let actor = s.self_principal.clone();
            s.emit_event(InboundEvent::MessageDeleted(MessageDeletedEvent {
                target: canonical,
                deleted_at,
                actor: Some(actor),
                actor_origin: ActorOrigin::SelfViaPlugin {
                    idempotency_key: Some(req.idempotency_key),
                },
                reason: DeleteReason::RecalledBySender,
            }));
        }
        Ok(())
    }

    async fn mutate_reaction(
        &self,
        req: ReactionReq,
    ) -> Result<Option<ReactionReceipt>, ChannelError> {
        let mut s = lock(&self.state);
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        require_cap(&s.capabilities.reactions, CapabilityKey::Reactions, |r| {
            (!r.can_add_remove_reactions).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;

        let mut bare = req.clone();
        bare.idempotency_key = IdempotencyKey::from("canonical");
        let fingerprint = fingerprint_request(&bare)?;
        if let Some(cached) = s.lookup_idempotency(&req.idempotency_key, &fingerprint)? {
            return match cached {
                IdempotencyResult::Reaction(r) => Ok(r),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }

        let idx = s.find_message_idx(&req.target).ok_or_else(|| {
            ChannelError::simple(
                ChannelErrorCode::MessageNotFound,
                RetryDirective::Never,
                ErrorScope::Operation,
            )
        })?;
        let emoji = match &req.reaction {
            ReactionValue::Semantic { semantic } => EmojiRef::unicode(semantic.default_unicode()),
            ReactionValue::Emoji { emoji } => emoji.clone(),
        };
        let self_principal = s.self_principal.clone();
        let canonical = s.messages[idx].event.locator.clone();
        let receipt = match req.op {
            ReactionOp::Add => {
                let reaction_id = ReactionId::from(format!("rx_{}", s.next_reaction_num));
                s.next_reaction_num += 1;
                s.messages[idx].reactions.push((
                    reaction_id.clone(),
                    self_principal.clone(),
                    emoji.clone(),
                ));
                s.messages[idx].sync_reaction_summaries();
                Some(ReactionReceipt { reaction_id })
            }
            ReactionOp::Remove => {
                s.messages[idx].reactions.retain(|(id, actor, e)| {
                    if let Some(want_id) = &req.reaction_id {
                        id != want_id
                    } else {
                        !(actor.id == self_principal.id && *e == emoji)
                    }
                });
                s.messages[idx].sync_reaction_summaries();
                None
            }
        };
        s.record_idempotency(
            req.idempotency_key.clone(),
            fingerprint,
            IdempotencyResult::Reaction(receipt.clone()),
        );
        if s.emit_outbound_echoes {
            s.emit_event(InboundEvent::ReactionChanged(ReactionChangedEvent {
                target: canonical,
                actor: self_principal,
                actor_origin: ActorOrigin::SelfViaPlugin {
                    idempotency_key: Some(req.idempotency_key),
                },
                emoji,
                op: req.op,
                reaction_id: receipt.as_ref().map(|r| r.reaction_id.clone()),
            }));
        }
        Ok(receipt)
    }

    async fn mark_read(&self, req: MarkReadReq) -> Result<(), ChannelError> {
        let mut s = lock(&self.state);
        s.check_write_guards(&req.expected_sender, req.expected_mode, &req.space_id, None)?;
        require_cap(&s.capabilities.read_state, CapabilityKey::ReadState, |r| {
            (!r.can_mark_read_outbound).then_some(CapabilityGapReason::ModeUnsupported)
        })?;
        s.read_watermarks.insert(req.space_id, req.up_to);
        Ok(())
    }

    async fn send_typing(&self, req: TypingReq) -> Result<(), ChannelError> {
        let s = lock(&self.state);
        s.check_write_guards(&req.expected_sender, req.expected_mode, &req.space_id, None)?;
        require_cap(&s.capabilities.signals, CapabilityKey::Signals, |sig| {
            (!sig.can_send_typing).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        Ok(())
    }

    async fn ack_interaction(
        &self,
        interaction_id: &InteractionId,
        ack: InteractionAck,
    ) -> Result<(), ChannelError> {
        let mut s = lock(&self.state);
        require_cap(
            &s.capabilities.interactivity,
            CapabilityKey::Interactivity,
            |_| None,
        )?;
        if let Some(&(deadline_ms, elapsed_ms)) = s.expired_interactions.get(interaction_id) {
            return Err(ChannelError {
                code: ChannelErrorCode::CallbackDeadlineMissed,
                retry: RetryDirective::Never,
                scope: ErrorScope::Operation,
                detail: ErrorDetail::CallbackExpired {
                    deadline_ms,
                    elapsed_ms,
                },
                platform_raw_code: None,
            });
        }
        s.interaction_acks.push((interaction_id.clone(), ack));
        Ok(())
    }

    async fn download_media(&self, req: MediaDownloadReq) -> Result<MediaPayload, ChannelError> {
        let s = lock(&self.state);
        require_cap(
            &s.capabilities.attachments,
            CapabilityKey::Attachments,
            |_| None,
        )?;
        let payload = s.media.get(&req.asset_id).ok_or_else(|| {
            ChannelError::simple(
                ChannelErrorCode::MessageNotFound,
                RetryDirective::Never,
                ErrorScope::Operation,
            )
        })?;
        let cap = s
            .limits
            .max_attachment_bytes
            .map_or(req.max_bytes, |l| l.min(req.max_bytes));
        if (payload.bytes.len() as u64) > cap {
            return Err(ChannelError::limit_exceeded(
                ChannelErrorCode::ContentTooLarge,
                "max_attachment_bytes",
                cap,
                Some(payload.bytes.len() as u64),
            ));
        }
        Ok(payload.clone())
    }

    async fn upload_media(&self, req: MediaUploadReq) -> Result<MediaUploadRes, ChannelError> {
        let mut s = lock(&self.state);
        s.check_sender_mode(&req.expected_sender, req.expected_mode)?;
        let spec = require_cap(
            &s.capabilities.attachments,
            CapabilityKey::Attachments,
            |a| {
                (!a.writable_kinds.contains(&req.kind))
                    .then_some(CapabilityGapReason::PlatformUnsupported)
            },
        )?
        .clone();
        if let Some(max_bytes) = spec.max_upload_bytes
            && (req.bytes.len() as u64) > max_bytes
        {
            return Err(ChannelError::limit_exceeded(
                ChannelErrorCode::ContentTooLarge,
                "max_upload_bytes",
                max_bytes,
                Some(req.bytes.len() as u64),
            ));
        }
        let sha256_hex = hex::encode(Sha256::digest(&req.bytes));
        let size_bytes = req.bytes.len() as u64;
        let asset_id = AssetId::from(format!("asset_{}", s.next_asset_num));
        s.next_asset_num += 1;
        s.media.insert(
            asset_id.clone(),
            MediaPayload {
                bytes: req.bytes,
                mime: req.mime,
                sha256_hex: sha256_hex.clone(),
            },
        );
        Ok(MediaUploadRes {
            asset_id,
            sha256_hex,
            size_bytes,
        })
    }

    async fn directory_self_context(&self) -> Result<DirectorySelfContext, ChannelError> {
        let mut s = lock(&self.state);
        s.directory_self_context_calls += 1;
        let spec = require_cap(&s.capabilities.directory, CapabilityKey::Directory, |d| {
            (!d.supports_self_context).then_some(CapabilityGapReason::PlatformUnsupported)
        })?
        .clone();
        let self_profile = s
            .self_org_profile
            .clone()
            .unwrap_or_else(|| OrgMemberProfile {
                department_chain: Vec::new(),
                title: None,
                work_location: None,
                manager_id: None,
                active: true,
            });
        let mut manager_chain = Vec::new();
        if spec.provides_reporting_line {
            let mut visited = HashSet::new();
            visited.insert(s.self_principal.id.clone());
            let mut next_mgr = self_profile.manager_id.clone();
            while let Some(mid) = next_mgr {
                if manager_chain.len() >= MAX_REPORTING_CHAIN_HOPS || !visited.insert(mid.clone()) {
                    break;
                }
                if let Some((_, rec)) = s.org_people.iter().find(|(_, p)| p.principal.id == mid) {
                    next_mgr = rec.manager_id.clone();
                    manager_chain.push(rec.clone());
                } else {
                    break;
                }
            }
        }
        let mut direct_reports = Vec::new();
        if spec.provides_reporting_line {
            for (_, rec) in &s.org_people {
                if rec.manager_id.as_ref() == Some(&s.self_principal.id)
                    && rec.principal.id != s.self_principal.id
                {
                    direct_reports.push(rec.clone());
                    if direct_reports.len() >= MAX_DIRECT_REPORTS_SEED {
                        break;
                    }
                }
            }
        }
        Ok(DirectorySelfContext {
            tenant: s.tenant.clone(),
            self_profile,
            manager_chain,
            direct_reports,
        })
    }

    async fn directory_lookup_people(
        &self,
        req: DirectoryLookupReq,
    ) -> Result<DirectoryLookupRes, ChannelError> {
        let s = lock(&self.state);
        require_cap(&s.capabilities.directory, CapabilityKey::Directory, |d| {
            (!d.supports_people_lookup).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        if req.ids.len() > s.limits.max_ids_per_call {
            return Err(ChannelError::invalid_field(
                "ids",
                "exceeds_max_ids_per_call",
            ));
        }
        let mut people = Vec::new();
        let mut not_found = Vec::new();
        for id in req.ids {
            if let Some((_, rec)) = s.org_people.iter().find(|(_, p)| p.principal.id == id) {
                people.push(rec.clone());
            } else {
                not_found.push(id);
            }
        }
        Ok(DirectoryLookupRes { people, not_found })
    }

    async fn directory_list_departments(
        &self,
        req: DepartmentListReq,
    ) -> Result<DepartmentListPage, ChannelError> {
        let s = lock(&self.state);
        let spec = require_cap(&s.capabilities.directory, CapabilityKey::Directory, |d| {
            (!d.supports_department_list).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        let cap = spec.max_page_limit.min(MAX_DIRECTORY_PAGE_LIMIT).max(1);
        let limit = req.limit.clamp(1, cap) as usize;
        let offset = match req.cursor.as_ref() {
            None => 0usize,
            Some(tok) => tok
                .as_str()
                .strip_prefix("off:")
                .and_then(|n| n.parse::<usize>().ok())
                .ok_or_else(|| ChannelError::invalid_field("cursor", "invalid_cursor"))?,
        };
        let filtered: Vec<DepartmentRef> = s
            .departments
            .iter()
            .filter(|d| match &req.parent_id {
                None => true,
                Some(pid) => d.parent_id.as_ref() == Some(pid),
            })
            .cloned()
            .collect();
        let end = (offset + limit).min(filtered.len());
        let slice = if offset < filtered.len() {
            filtered[offset..end].to_vec()
        } else {
            Vec::new()
        };
        let has_more = end < filtered.len();
        let next_cursor = has_more.then(|| SyncCursor::from(format!("off:{end}")));
        Ok(DepartmentListPage {
            departments: slice,
            next_cursor,
            has_more,
        })
    }

    async fn directory_list_department_members(
        &self,
        req: DepartmentMembersReq,
    ) -> Result<OrgPersonPage, ChannelError> {
        let s = lock(&self.state);
        let spec = require_cap(&s.capabilities.directory, CapabilityKey::Directory, |d| {
            (!d.supports_department_members).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        if !is_valid_opaque_id(req.department_id.as_str()) {
            return Err(ChannelError::invalid_field(
                "department_id",
                "invalid_opaque_id",
            ));
        }
        let cap = spec.max_page_limit.min(MAX_DIRECTORY_PAGE_LIMIT).max(1);
        let limit = req.limit.clamp(1, cap) as usize;
        let offset = match req.cursor.as_ref() {
            None => 0usize,
            Some(tok) => tok
                .as_str()
                .strip_prefix("off:")
                .and_then(|n| n.parse::<usize>().ok())
                .ok_or_else(|| ChannelError::invalid_field("cursor", "invalid_cursor"))?,
        };
        let filtered: Vec<OrgPersonRecord> = s
            .org_people
            .iter()
            .filter(|(dept_id, _)| dept_id == &req.department_id)
            .map(|(_, rec)| rec.clone())
            .collect();
        let end = (offset + limit).min(filtered.len());
        let slice = if offset < filtered.len() {
            filtered[offset..end].to_vec()
        } else {
            Vec::new()
        };
        let has_more = end < filtered.len();
        let next_cursor = has_more.then(|| SyncCursor::from(format!("off:{end}")));
        Ok(OrgPersonPage {
            people: slice,
            next_cursor,
            has_more,
        })
    }

    async fn directory_search_people(
        &self,
        req: DirectorySearchReq,
    ) -> Result<OrgPersonPage, ChannelError> {
        let s = lock(&self.state);
        let spec = require_cap(&s.capabilities.directory, CapabilityKey::Directory, |d| {
            (!d.supports_search).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        if req.query.trim().is_empty() {
            return Err(ChannelError::invalid_field("query", "empty"));
        }
        if req.limit > MAX_DIRECTORY_PAGE_LIMIT {
            return Err(ChannelError::invalid_field(
                "limit",
                "exceeds_max_directory_page_limit",
            ));
        }
        let cap = spec.max_page_limit.min(MAX_DIRECTORY_PAGE_LIMIT).max(1);
        let limit = req.limit.clamp(1, cap) as usize;
        let needle = req.query.trim().to_ascii_lowercase();
        let filtered: Vec<OrgPersonRecord> = s
            .org_people
            .iter()
            .filter(|(_, rec)| {
                rec.principal
                    .display_name
                    .as_deref()
                    .is_some_and(|n| n.to_ascii_lowercase().contains(&needle))
                    || rec
                        .title
                        .as_deref()
                        .is_some_and(|t| t.to_ascii_lowercase().contains(&needle))
            })
            .map(|(_, rec)| rec.clone())
            .collect();
        let end = limit.min(filtered.len());
        let slice = filtered[..end].to_vec();
        let has_more = end < filtered.len();
        let next_cursor = has_more.then(|| SyncCursor::from(format!("off:{end}")));
        Ok(OrgPersonPage {
            people: slice,
            next_cursor,
            has_more,
        })
    }

    async fn open_turn(&self, req: OpenTurnReq) -> Result<TurnHandle, ChannelError> {
        let mut s = lock(&self.state);
        require_cap(&s.capabilities.live_turn, CapabilityKey::LiveTurn, |lt| {
            (!lt.supports_streaming_updates).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        req.validate()?;
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        let fp = format!(
            "open_turn:{}:{}:{:?}",
            req.turn_id, req.target.space_id, req.target.thread
        );
        if let Some(prev) = s.lookup_idempotency(&req.idempotency_key, &fp)? {
            return match prev {
                IdempotencyResult::OpenTurn(handle) => Ok(handle),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }
        let mut degradations = Vec::new();
        let thread_id = resolve_thread_target(&mut s, &req.target)?;
        if let Some(reply_loc) = &req.target.reply_to {
            validate_reply_quote(&s, &req.target, reply_loc, &mut degradations)?;
        }
        let started_at = s.tick_now();
        let locator = if s.fail_live_turn_cards {
            degradations.push(DegradationCode::CardDegradedToRichText);
            degradations.push(DegradationCode::RichTextDegradedToPlain);
            None
        } else {
            let loc = s.next_locator(&req.target.space_id);
            let event = MessageCreatedEvent {
                locator: loc.clone(),
                thread_id: thread_id.clone(),
                root_locator: None,
                reply_to: req.target.reply_to.clone(),
                sender: s.self_principal.clone(),
                actor_origin: ActorOrigin::SelfViaPlugin {
                    idempotency_key: Some(req.idempotency_key.clone()),
                },
                content: MessageContent::plain("live_turn:running"),
                created_at: started_at,
                edited_at: None,
                mentions_self: false,
                is_backfill: false,
                reactions: Vec::new(),
                deleted: None,
            };
            s.messages.push(StoredMessage {
                event,
                deleted: false,
                edit_count: 0,
                reactions: Vec::new(),
            });
            Some(loc)
        };
        let handle = TurnHandle {
            turn_id: req.turn_id.clone(),
            locator,
            thread_id,
            started_at,
            degradations,
        };
        s.live_turns.insert(
            req.turn_id.clone(),
            StoredLiveTurn {
                req: req.clone(),
                handle: handle.clone(),
                events: Vec::new(),
                terminal_status: None,
                final_markdown: None,
                error: None,
                receipt: None,
            },
        );
        s.record_idempotency(
            req.idempotency_key,
            fp,
            IdempotencyResult::OpenTurn(handle.clone()),
        );
        Ok(handle)
    }

    async fn push_turn_event(&self, req: TurnEventReq) -> Result<(), ChannelError> {
        let mut s = lock(&self.state);
        require_cap(&s.capabilities.live_turn, CapabilityKey::LiveTurn, |lt| {
            (!lt.supports_streaming_updates).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        req.validate()?;
        let Some(turn) = s.live_turns.get_mut(&req.turn_id) else {
            return Err(ChannelError::simple(
                ChannelErrorCode::MessageNotFound,
                RetryDirective::Never,
                ErrorScope::Operation,
            ));
        };
        if turn.receipt.is_some() {
            return Err(ChannelError::simple(
                ChannelErrorCode::MessageNotEditable,
                RetryDirective::Never,
                ErrorScope::Operation,
            ));
        }
        if let Some((last_seq, _)) = turn.events.last()
            && req.seq <= *last_seq
        {
            return Ok(());
        }
        turn.events.push((req.seq, req.event));
        Ok(())
    }

    async fn close_turn(&self, req: CloseTurnReq) -> Result<TurnReceipt, ChannelError> {
        let mut s = lock(&self.state);
        let max_card_chars =
            require_cap(&s.capabilities.live_turn, CapabilityKey::LiveTurn, |lt| {
                (!lt.supports_streaming_updates).then_some(CapabilityGapReason::PlatformUnsupported)
            })?
            .max_card_answer_chars;
        req.validate()?;
        let (space_id, thread_id, reply_to, primary_existing, open_degradations) = {
            let Some(turn) = s.live_turns.get(&req.turn_id) else {
                return Err(ChannelError::simple(
                    ChannelErrorCode::MessageNotFound,
                    RetryDirective::Never,
                    ErrorScope::Operation,
                ));
            };
            (
                turn.req.target.space_id.clone(),
                turn.handle.thread_id.clone(),
                turn.req.target.reply_to.clone(),
                turn.handle.locator.clone(),
                turn.handle.degradations.clone(),
            )
        };
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &space_id,
            Some(&req.idempotency_key),
        )?;
        let fp = format!(
            "close_turn:{}:{:?}:{}",
            req.turn_id,
            req.status,
            req.final_markdown.as_deref().unwrap_or("")
        );
        if let Some(prev) = s.lookup_idempotency(&req.idempotency_key, &fp)? {
            return match prev {
                IdempotencyResult::CloseTurn(rcpt) => Ok(rcpt),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }

        let closed_at = s.tick_now();
        let mut degradations = open_degradations;
        let mut continuation_locators = Vec::new();
        let answer_text = req.final_markdown.as_deref().unwrap_or("");
        let mut primary_locator = primary_existing;
        let mut answer_truncated_in_card = false;

        if primary_locator.is_none() {
            // Card delivery failed during `open_turn`: fallback to plain-text chunks on close.
            if !answer_text.is_empty() || req.error.is_some() {
                let loc = s.next_locator(&space_id);
                let body = if !answer_text.is_empty() {
                    answer_text.to_owned()
                } else {
                    req.error.clone().unwrap_or_default()
                };
                let event = MessageCreatedEvent {
                    locator: loc.clone(),
                    thread_id: thread_id.clone(),
                    root_locator: None,
                    reply_to: reply_to.clone(),
                    sender: s.self_principal.clone(),
                    actor_origin: ActorOrigin::SelfViaPlugin {
                        idempotency_key: Some(req.idempotency_key.clone()),
                    },
                    content: MessageContent::plain(body),
                    created_at: closed_at,
                    edited_at: None,
                    mentions_self: false,
                    is_backfill: false,
                    reactions: Vec::new(),
                    deleted: None,
                };
                s.messages.push(StoredMessage {
                    event,
                    deleted: false,
                    edit_count: 0,
                    reactions: Vec::new(),
                });
                primary_locator = Some(loc);
            }
        } else if let Some(cap) = max_card_chars
            && answer_text.chars().count() > cap as usize
        {
            answer_truncated_in_card = true;
            let chunk_limit = steve_channel_api::MAX_TEXT_CHARS_DEFAULT as usize;
            let total_chars = answer_text.chars().count();
            let chunk_count = total_chars.div_ceil(chunk_limit).max(1);
            for i in 0..chunk_count {
                let loc = s.next_locator(&space_id);
                let chunk_str: String = answer_text
                    .chars()
                    .skip(i * chunk_limit)
                    .take(chunk_limit)
                    .collect();
                let event = MessageCreatedEvent {
                    locator: loc.clone(),
                    thread_id: thread_id.clone(),
                    root_locator: None,
                    reply_to: reply_to.clone(),
                    sender: s.self_principal.clone(),
                    actor_origin: ActorOrigin::SelfViaPlugin {
                        idempotency_key: Some(req.idempotency_key.clone()),
                    },
                    content: MessageContent::plain(chunk_str),
                    created_at: closed_at,
                    edited_at: None,
                    mentions_self: false,
                    is_backfill: false,
                    reactions: Vec::new(),
                    deleted: None,
                };
                s.messages.push(StoredMessage {
                    event,
                    deleted: false,
                    edit_count: 0,
                    reactions: Vec::new(),
                });
                continuation_locators.push(loc);
            }
        }
        degradations.dedup();
        let receipt = TurnReceipt {
            turn_id: req.turn_id.clone(),
            primary_locator,
            continuation_locators,
            thread_id,
            closed_at,
            answer_truncated_in_card,
            degradations,
        };
        if let Some(turn) = s.live_turns.get_mut(&req.turn_id) {
            turn.terminal_status = Some(req.status);
            turn.final_markdown = req.final_markdown;
            turn.error = req.error;
            turn.receipt = Some(receipt.clone());
        }
        s.record_idempotency(
            req.idempotency_key,
            fp,
            IdempotencyResult::CloseTurn(receipt.clone()),
        );
        Ok(receipt)
    }

    async fn prompt_approval(
        &self,
        req: PromptApprovalReq,
    ) -> Result<MessageReceipt, ChannelError> {
        let mut s = lock(&self.state);
        require_cap(&s.capabilities.live_turn, CapabilityKey::LiveTurn, |lt| {
            (!lt.supports_approval_prompt).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        req.validate()?;
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        let fp = format!(
            "prompt_approval:{}:{}:{}",
            req.request_id, req.target.space_id, req.tool_name
        );
        if let Some(prev) = s.lookup_idempotency(&req.idempotency_key, &fp)? {
            return match prev {
                IdempotencyResult::PromptApproval(rcpt) => Ok(rcpt),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }
        let mut degradations = Vec::new();
        let thread_id = resolve_thread_target(&mut s, &req.target)?;
        if let Some(reply_loc) = &req.target.reply_to {
            validate_reply_quote(&s, &req.target, reply_loc, &mut degradations)?;
        }
        let sent_at = s.tick_now();
        let locator = s.next_locator(&req.target.space_id);
        let receipt = MessageReceipt {
            locator: locator.clone(),
            thread_id: thread_id.clone(),
            sent_at,
            native_url: None,
            degradations,
        };
        let event = MessageCreatedEvent {
            locator,
            thread_id,
            root_locator: None,
            reply_to: req.target.reply_to.clone(),
            sender: s.self_principal.clone(),
            actor_origin: ActorOrigin::SelfViaPlugin {
                idempotency_key: Some(req.idempotency_key.clone()),
            },
            content: MessageContent::plain(format!("approval:{}:{}", req.tool_name, req.reason)),
            created_at: sent_at,
            edited_at: None,
            mentions_self: false,
            is_backfill: false,
            reactions: Vec::new(),
            deleted: None,
        };
        s.messages.push(StoredMessage {
            event,
            deleted: false,
            edit_count: 0,
            reactions: Vec::new(),
        });
        s.approval_prompts.insert(
            req.request_id.clone(),
            StoredApprovalPrompt {
                req: req.clone(),
                receipt: receipt.clone(),
                outcome: None,
            },
        );
        s.record_idempotency(
            req.idempotency_key,
            fp,
            IdempotencyResult::PromptApproval(receipt.clone()),
        );
        Ok(receipt)
    }

    async fn settle_approval(&self, req: SettleApprovalReq) -> Result<EditReceipt, ChannelError> {
        let mut s = lock(&self.state);
        require_cap(&s.capabilities.live_turn, CapabilityKey::LiveTurn, |lt| {
            (!lt.supports_approval_prompt).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        req.validate()?;
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        let fp = format!("settle_approval:{}:{:?}", req.request_id, req.outcome);
        if let Some(prev) = s.lookup_idempotency(&req.idempotency_key, &fp)? {
            return match prev {
                IdempotencyResult::SettleApproval(rcpt) => Ok(rcpt),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }
        let edited_at = s.tick_now();
        if let Some(prompt) = s.approval_prompts.get_mut(&req.request_id) {
            prompt.outcome = Some(req.outcome);
        }
        let receipt = EditReceipt {
            locator: req.target,
            edited_at,
            revision: Some(1),
            degradations: Vec::new(),
        };
        s.record_idempotency(
            req.idempotency_key,
            fp,
            IdempotencyResult::SettleApproval(receipt.clone()),
        );
        Ok(receipt)
    }

    async fn prompt_human_input(
        &self,
        req: PromptHumanInputReq,
    ) -> Result<MessageReceipt, ChannelError> {
        let mut s = lock(&self.state);
        require_cap(&s.capabilities.live_turn, CapabilityKey::LiveTurn, |lt| {
            (!lt.supports_human_input_form).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        req.validate()?;
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        let fp = format!(
            "prompt_input:{}:{}:{}",
            req.request_id,
            req.target.space_id,
            req.questions.len()
        );
        if let Some(prev) = s.lookup_idempotency(&req.idempotency_key, &fp)? {
            return match prev {
                IdempotencyResult::PromptHumanInput(rcpt) => Ok(rcpt),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }
        let mut degradations = Vec::new();
        let thread_id = resolve_thread_target(&mut s, &req.target)?;
        if let Some(reply_loc) = &req.target.reply_to {
            validate_reply_quote(&s, &req.target, reply_loc, &mut degradations)?;
        }
        let sent_at = s.tick_now();
        let locator = s.next_locator(&req.target.space_id);
        let receipt = MessageReceipt {
            locator: locator.clone(),
            thread_id: thread_id.clone(),
            sent_at,
            native_url: None,
            degradations,
        };
        let event = MessageCreatedEvent {
            locator,
            thread_id,
            root_locator: None,
            reply_to: req.target.reply_to.clone(),
            sender: s.self_principal.clone(),
            actor_origin: ActorOrigin::SelfViaPlugin {
                idempotency_key: Some(req.idempotency_key.clone()),
            },
            content: MessageContent::plain(format!("human_input:{}", req.request_id)),
            created_at: sent_at,
            edited_at: None,
            mentions_self: false,
            is_backfill: false,
            reactions: Vec::new(),
            deleted: None,
        };
        s.messages.push(StoredMessage {
            event,
            deleted: false,
            edit_count: 0,
            reactions: Vec::new(),
        });
        s.human_input_prompts.insert(
            req.request_id.clone(),
            StoredHumanInputPrompt {
                req: req.clone(),
                receipt: receipt.clone(),
                outcome: None,
            },
        );
        s.record_idempotency(
            req.idempotency_key,
            fp,
            IdempotencyResult::PromptHumanInput(receipt.clone()),
        );
        Ok(receipt)
    }

    async fn settle_human_input(
        &self,
        req: SettleHumanInputReq,
    ) -> Result<EditReceipt, ChannelError> {
        let mut s = lock(&self.state);
        require_cap(&s.capabilities.live_turn, CapabilityKey::LiveTurn, |lt| {
            (!lt.supports_human_input_form).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        req.validate()?;
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        let fp = format!("settle_input:{}:{:?}", req.request_id, req.outcome);
        if let Some(prev) = s.lookup_idempotency(&req.idempotency_key, &fp)? {
            return match prev {
                IdempotencyResult::SettleHumanInput(rcpt) => Ok(rcpt),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }
        let edited_at = s.tick_now();
        if let Some(prompt) = s.human_input_prompts.get_mut(&req.request_id) {
            prompt.outcome = Some(req.outcome);
        }
        let receipt = EditReceipt {
            locator: req.target,
            edited_at,
            revision: Some(1),
            degradations: Vec::new(),
        };
        s.record_idempotency(
            req.idempotency_key,
            fp,
            IdempotencyResult::SettleHumanInput(receipt.clone()),
        );
        Ok(receipt)
    }

    async fn send_proactive_notify(
        &self,
        req: ProactiveNotifyReq,
    ) -> Result<MessageReceipt, ChannelError> {
        let mut s = lock(&self.state);
        require_cap(&s.capabilities.live_turn, CapabilityKey::LiveTurn, |lt| {
            (!lt.supports_proactive_notify).then_some(CapabilityGapReason::PlatformUnsupported)
        })?;
        req.validate()?;
        s.check_write_guards(
            &req.expected_sender,
            req.expected_mode,
            &req.target.space_id,
            Some(&req.idempotency_key),
        )?;
        if let Some(fault) = s.next_send_fault.take() {
            return Err(fault);
        }
        let fp = format!(
            "proactive_notify:{}:{:?}:{}",
            req.target.space_id, req.kind, req.summary
        );
        if let Some(prev) = s.lookup_idempotency(&req.idempotency_key, &fp)? {
            return match prev {
                IdempotencyResult::ProactiveNotify(rcpt) => Ok(rcpt),
                _ => Err(ChannelError::idempotency_conflict()),
            };
        }
        let mut degradations = Vec::new();
        let thread_id = resolve_thread_target(&mut s, &req.target)?;
        if let Some(reply_loc) = &req.target.reply_to {
            validate_reply_quote(&s, &req.target, reply_loc, &mut degradations)?;
        }
        let sent_at = s.tick_now();
        let locator = s.next_locator(&req.target.space_id);
        let receipt = MessageReceipt {
            locator: locator.clone(),
            thread_id: thread_id.clone(),
            sent_at,
            native_url: None,
            degradations,
        };
        let event = MessageCreatedEvent {
            locator,
            thread_id,
            root_locator: None,
            reply_to: req.target.reply_to.clone(),
            sender: s.self_principal.clone(),
            actor_origin: ActorOrigin::SelfViaPlugin {
                idempotency_key: Some(req.idempotency_key.clone()),
            },
            content: MessageContent::plain(req.summary.clone()),
            created_at: sent_at,
            edited_at: None,
            mentions_self: false,
            is_backfill: false,
            reactions: Vec::new(),
            deleted: None,
        };
        s.messages.push(StoredMessage {
            event,
            deleted: false,
            edit_count: 0,
            reactions: Vec::new(),
        });
        s.proactive_notifies.push((req.clone(), receipt.clone()));
        s.record_idempotency(
            req.idempotency_key,
            fp,
            IdempotencyResult::ProactiveNotify(receipt.clone()),
        );
        Ok(receipt)
    }
}

fn resolve_thread_target(
    s: &mut FakeState,
    target: &OutboundTarget,
) -> Result<Option<ThreadId>, ChannelError> {
    match &target.thread {
        ThreadTarget::MainTimeline => Ok(None),
        ThreadTarget::Existing { thread_id } => {
            require_cap(&s.capabilities.threads, CapabilityKey::Threads, |_| None)?;
            if !is_valid_opaque_id(thread_id.as_str()) {
                return Err(ChannelError::invalid_field(
                    "thread_id",
                    "invalid_opaque_id",
                ));
            }
            Ok(Some(thread_id.clone()))
        }
        ThreadTarget::StartFromMessage { locator } => {
            require_cap(&s.capabilities.threads, CapabilityKey::Threads, |t| {
                (!t.can_start_from_message).then_some(CapabilityGapReason::PlatformUnsupported)
            })?;
            if !locator.is_valid() || locator.space_id != target.space_id {
                return Err(ChannelError::invalid_field("thread.locator", "invalid"));
            }
            let idx = s.find_message_idx(locator).ok_or_else(|| {
                ChannelError::simple(
                    ChannelErrorCode::MessageNotFound,
                    RetryDirective::Never,
                    ErrorScope::Operation,
                )
            })?;
            if let Some(existing) = s.messages[idx].event.thread_id.clone() {
                return Ok(Some(existing));
            }
            let tid = ThreadId::from(format!("th_{}", s.next_thread_num));
            s.next_thread_num += 1;
            s.messages[idx].event.thread_id = Some(tid.clone());
            Ok(Some(tid))
        }
        ThreadTarget::CreateTopic { title } => {
            require_cap(&s.capabilities.threads, CapabilityKey::Threads, |t| {
                (!t.can_create_standalone_topic).then_some(CapabilityGapReason::PlatformUnsupported)
            })?;
            if title.trim().is_empty() {
                return Err(ChannelError::invalid_field("thread.title", "empty"));
            }
            let tid = ThreadId::from(format!("th_topic_{}", s.next_thread_num));
            s.next_thread_num += 1;
            Ok(Some(tid))
        }
    }
}

fn validate_reply_quote(
    s: &FakeState,
    target: &OutboundTarget,
    reply_loc: &MessageLocator,
    degradations: &mut Vec<DegradationCode>,
) -> Result<(), ChannelError> {
    if !reply_loc.is_valid() || reply_loc.space_id != target.space_id {
        return Err(ChannelError::invalid_field("reply_to", "invalid_locator"));
    }
    let spec = require_cap(
        &s.capabilities.reply_quote,
        CapabilityKey::ReplyQuote,
        |q| {
            (!matches!(target.thread, ThreadTarget::MainTimeline)
                && !q.supports_quote_inside_thread)
                .then_some(CapabilityGapReason::PlatformUnsupported)
        },
    )?;
    if s.find_message_idx(reply_loc).is_none() {
        return Err(ChannelError::simple(
            ChannelErrorCode::MessageNotFound,
            RetryDirective::Never,
            ErrorScope::Operation,
        ));
    }
    if !spec.supports_outbound_quote {
        if spec.degrades_to_prefix_quote {
            degradations.push(DegradationCode::ReplyQuoteDegradedToPrefix);
        } else {
            return Err(ChannelError::capability_unsupported(
                CapabilityKey::ReplyQuote,
                CapabilityGapReason::PlatformUnsupported,
            ));
        }
    }
    Ok(())
}

fn check_outbound_content_degradations(
    caps: &ChannelCapabilities,
    content: &MessageContent,
    degradations: &mut Vec<DegradationCode>,
) {
    let has_card = content
        .blocks
        .iter()
        .any(|b| matches!(b, ContentBlock::Card { .. }));
    let can_send_card = caps.cards.spec().is_some_and(|c| c.can_send_outbound);
    if has_card && !can_send_card {
        degradations.push(DegradationCode::CardDegradedToRichText);
    }
    let has_rich = content.blocks.iter().any(|b| {
        matches!(
            b,
            ContentBlock::Heading { .. }
                | ContentBlock::List { .. }
                | ContentBlock::BlockQuote { .. }
                | ContentBlock::CodeBlock { .. }
                | ContentBlock::Divider
                | ContentBlock::Footer { .. }
        )
    });
    if (has_rich || (has_card && !can_send_card)) && !caps.rich_text.is_usable() {
        degradations.push(DegradationCode::RichTextDegradedToPlain);
    }
}
