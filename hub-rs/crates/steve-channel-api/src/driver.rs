//! Unified [`ChannelDriver`] trait for `channel.v2`.
//!
//! Replaces the legacy split across `ChannelAdapter`, `ActAsUser`, `HistoryRead`,
//! `ProfileAdapter`, `MediaFetch`, and `PlatformLinks` with a single per-connection async port
//! parameterized by [`crate::AccountMode`].

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::capabilities::{CapabilityGapReason, CapabilityKey, ChannelCapabilities, ChannelHello};
use crate::content::ForwardedBundle;
use crate::error::ChannelError;
use crate::events::{MessageCreatedEvent, SpaceMetadata};
use crate::ids::{InteractionId, RemoteSpaceId, TimestampMs};
use crate::live_turn::{
    CloseTurnReq, OpenTurnReq, ProactiveNotifyReq, PromptApprovalReq, PromptHumanInputReq,
    SettleApprovalReq, SettleHumanInputReq, TurnEventReq, TurnHandle, TurnReceipt,
};
use crate::outbound::{
    AckBatchReq, ConfigureCapabilitiesReq, DeleteMessageReq, DepartmentListPage, DepartmentListReq,
    DepartmentMembersReq, DirectoryLookupReq, DirectoryLookupRes, DirectorySearchReq,
    DirectorySelfContext, DisconnectReq, DisconnectRes, DriverHealth, EditMessageReq, EditReceipt,
    ExpandForwardReq, GetMessagesReq, HistoryPage, HistoryReq, InboundBatch, InteractionAck,
    MarkReadReq, MediaDownloadReq, MediaPayload, MediaUploadReq, MediaUploadRes, MemberListPage,
    MemberListReq, MessageReceipt, OpenDirectSpaceReq, OrgPersonPage, ProfileCallReq,
    ProfileCallRes, ProfileLookupReq, ProfileLookupRes, ReactionReceipt, ReactionReq, SearchReq,
    SendMessageReq, SpaceListPage, SpaceListReq, SubscribeReq, SubscribeRes, ThreadHistoryReq,
    TypingReq,
};

/// Single unified port for every `channel.v2` connection (both `Bot` and `DelegatedUser`, local
/// Unix Socket plugin and remote WSS gateway).
#[async_trait]
pub trait ChannelDriver: Send + Sync {
    // --- Handshake, health, configuration, and lifecycle ---

    /// Returns the latest `ChannelHello` snapshot (updated whenever `CapabilitiesChanged` or
    /// `AuthStateChanged` transitions occur).
    async fn hello(&self) -> Result<ChannelHello, ChannelError>;

    async fn ping(&self) -> Result<TimestampMs, ChannelError>;

    async fn health(&self) -> Result<DriverHealth, ChannelError>;

    async fn disconnect(&self, req: DisconnectReq) -> Result<DisconnectRes, ChannelError>;

    /// Updates user-enabled capability domains on an active connection (`capabilities.configure`).
    async fn configure_capabilities(
        &self,
        _req: ConfigureCapabilitiesReq,
    ) -> Result<ChannelCapabilities, ChannelError> {
        Ok(self.hello().await?.capabilities)
    }

    // --- Event stream & cumulative acknowledgement ---

    async fn subscribe(
        &self,
        req: SubscribeReq,
    ) -> Result<(SubscribeRes, mpsc::Receiver<InboundBatch>), ChannelError>;

    async fn ack(&self, req: AckBatchReq) -> Result<(), ChannelError>;

    // --- Directory & audience facts ---

    async fn get_space(&self, space_id: &RemoteSpaceId) -> Result<SpaceMetadata, ChannelError>;

    async fn list_spaces(&self, req: SpaceListReq) -> Result<SpaceListPage, ChannelError>;

    async fn list_members(&self, req: MemberListReq) -> Result<MemberListPage, ChannelError>;

    async fn lookup_principals(
        &self,
        req: ProfileLookupReq,
    ) -> Result<ProfileLookupRes, ChannelError>;

    async fn open_direct_space(
        &self,
        req: OpenDirectSpaceReq,
    ) -> Result<SpaceMetadata, ChannelError>;

    // --- Bounded organization & contact directory (`directory.*`) ---

    async fn directory_self_context(&self) -> Result<DirectorySelfContext, ChannelError>;

    async fn directory_lookup_people(
        &self,
        req: DirectoryLookupReq,
    ) -> Result<DirectoryLookupRes, ChannelError>;

    async fn directory_list_departments(
        &self,
        req: DepartmentListReq,
    ) -> Result<DepartmentListPage, ChannelError>;

    async fn directory_list_department_members(
        &self,
        req: DepartmentMembersReq,
    ) -> Result<OrgPersonPage, ChannelError>;

    async fn directory_search_people(
        &self,
        req: DirectorySearchReq,
    ) -> Result<OrgPersonPage, ChannelError>;

    // --- Message reads, history, threads, forwards, search ---

    async fn get_messages(
        &self,
        req: GetMessagesReq,
    ) -> Result<Vec<Option<MessageCreatedEvent>>, ChannelError>;

    async fn list_history(&self, req: HistoryReq) -> Result<HistoryPage, ChannelError>;

    async fn list_thread_messages(
        &self,
        req: ThreadHistoryReq,
    ) -> Result<HistoryPage, ChannelError>;

    async fn expand_forward(&self, req: ExpandForwardReq) -> Result<ForwardedBundle, ChannelError>;

    async fn search_messages(&self, req: SearchReq) -> Result<HistoryPage, ChannelError>;

    // --- Outbound actions (idempotent, identity-guarded) ---

    async fn send_message(&self, req: SendMessageReq) -> Result<MessageReceipt, ChannelError>;

    async fn edit_message(&self, req: EditMessageReq) -> Result<EditReceipt, ChannelError>;

    async fn delete_message(&self, req: DeleteMessageReq) -> Result<(), ChannelError>;

    async fn mutate_reaction(
        &self,
        req: ReactionReq,
    ) -> Result<Option<ReactionReceipt>, ChannelError>;

    async fn mark_read(&self, req: MarkReadReq) -> Result<(), ChannelError>;

    async fn send_typing(&self, req: TypingReq) -> Result<(), ChannelError>;

    async fn ack_interaction(
        &self,
        interaction_id: &InteractionId,
        ack: InteractionAck,
    ) -> Result<(), ChannelError>;

    // --- Live turn execution, fail-closed prompts, and proactive notify (`turns.*`) ---

    async fn open_turn(&self, _req: OpenTurnReq) -> Result<TurnHandle, ChannelError> {
        Err(ChannelError::capability_unsupported(
            CapabilityKey::LiveTurn,
            CapabilityGapReason::PlatformUnsupported,
        ))
    }

    async fn push_turn_event(&self, _req: TurnEventReq) -> Result<(), ChannelError> {
        Err(ChannelError::capability_unsupported(
            CapabilityKey::LiveTurn,
            CapabilityGapReason::PlatformUnsupported,
        ))
    }

    async fn close_turn(&self, _req: CloseTurnReq) -> Result<TurnReceipt, ChannelError> {
        Err(ChannelError::capability_unsupported(
            CapabilityKey::LiveTurn,
            CapabilityGapReason::PlatformUnsupported,
        ))
    }

    async fn prompt_approval(
        &self,
        _req: PromptApprovalReq,
    ) -> Result<MessageReceipt, ChannelError> {
        Err(ChannelError::capability_unsupported(
            CapabilityKey::LiveTurn,
            CapabilityGapReason::PlatformUnsupported,
        ))
    }

    async fn settle_approval(&self, _req: SettleApprovalReq) -> Result<EditReceipt, ChannelError> {
        Err(ChannelError::capability_unsupported(
            CapabilityKey::LiveTurn,
            CapabilityGapReason::PlatformUnsupported,
        ))
    }

    async fn prompt_human_input(
        &self,
        _req: PromptHumanInputReq,
    ) -> Result<MessageReceipt, ChannelError> {
        Err(ChannelError::capability_unsupported(
            CapabilityKey::LiveTurn,
            CapabilityGapReason::PlatformUnsupported,
        ))
    }

    async fn settle_human_input(
        &self,
        _req: SettleHumanInputReq,
    ) -> Result<EditReceipt, ChannelError> {
        Err(ChannelError::capability_unsupported(
            CapabilityKey::LiveTurn,
            CapabilityGapReason::PlatformUnsupported,
        ))
    }

    async fn send_proactive_notify(
        &self,
        _req: ProactiveNotifyReq,
    ) -> Result<MessageReceipt, ChannelError> {
        Err(ChannelError::capability_unsupported(
            CapabilityKey::LiveTurn,
            CapabilityGapReason::PlatformUnsupported,
        ))
    }

    // --- Out-of-band media transfer ---

    async fn download_media(&self, req: MediaDownloadReq) -> Result<MediaPayload, ChannelError>;

    async fn upload_media(&self, req: MediaUploadReq) -> Result<MediaUploadRes, ChannelError>;

    // --- Multi-profile coexistence (`profile.call`, `protocol.rs` §10) ---

    /// Dispatches a method to a non-IM coexisting profile declared in `ChannelHello.profiles`
    /// (for example `calendar.v1`). Drivers without extra profiles return `CapabilityUnsupported`.
    async fn profile_call(&self, _req: ProfileCallReq) -> Result<ProfileCallRes, ChannelError> {
        Err(ChannelError::capability_unsupported(
            CapabilityKey::Signals,
            CapabilityGapReason::PlatformUnsupported,
        ))
    }
}
