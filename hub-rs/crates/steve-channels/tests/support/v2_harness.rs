//! Shared [`ConformanceHarness`] implementation wrapping [`FakeChannelDriver`] for integration
//! tests.

use async_trait::async_trait;
use steve_channel_api::{
    ActorOrigin, AuthState, ChannelError, DeleteReason, EmojiRef, ForwardExpandRef,
    ForwardedBundle, GapScope, InteractionEvent, InteractionId, MessageContent, MessageLocator,
    PrincipalRef, ReactionOp, RemoteSpaceId, StreamGapReason, SyncCursor, SystemNoticeEvent,
    ThreadId, TimestampMs, WritePolicy,
};
use steve_channel_conformance::ConformanceHarness;
use steve_channels::fake::v2::FakeChannelDriver;

pub struct FakeDriverHarness {
    driver: FakeChannelDriver,
    peer: PrincipalRef,
}

impl FakeDriverHarness {
    pub fn new(driver: FakeChannelDriver, peer: PrincipalRef) -> Self {
        Self { driver, peer }
    }
}

#[async_trait]
impl ConformanceHarness for FakeDriverHarness {
    async fn inject_peer_message(
        &self,
        space_id: &RemoteSpaceId,
        content: MessageContent,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageLocator>,
    ) -> MessageLocator {
        self.driver.inject_message(
            space_id.clone(),
            self.peer.clone(),
            ActorOrigin::Peer,
            content,
            thread_id,
            reply_to,
        )
    }

    async fn inject_self_manual_message(
        &self,
        space_id: &RemoteSpaceId,
        content: MessageContent,
    ) -> MessageLocator {
        self.driver.inject_message(
            space_id.clone(),
            self.driver.self_principal(),
            ActorOrigin::SelfManual,
            content,
            None,
            None,
        )
    }

    async fn inject_peer_edit(&self, target: MessageLocator, new_content: MessageContent) {
        self.driver.inject_edit(
            target,
            Some(self.peer.clone()),
            ActorOrigin::Peer,
            new_content,
        );
    }

    async fn inject_peer_delete(&self, target: MessageLocator, reason: DeleteReason) {
        self.driver
            .inject_delete(target, Some(self.peer.clone()), ActorOrigin::Peer, reason);
    }

    async fn inject_system_notice(&self, event: SystemNoticeEvent) -> bool {
        self.driver.inject_system_notice(event);
        true
    }

    async fn inject_reaction(
        &self,
        target: MessageLocator,
        emoji: EmojiRef,
        op: ReactionOp,
        self_manual: bool,
    ) -> bool {
        let (actor, origin) = if self_manual {
            (self.driver.self_principal(), ActorOrigin::SelfManual)
        } else {
            (self.peer.clone(), ActorOrigin::Peer)
        };
        self.driver
            .inject_reaction(target, actor, origin, emoji, op);
        true
    }

    async fn mark_cursor_too_old(&self, sync_token: SyncCursor) -> bool {
        self.driver.mark_cursor_too_old(sync_token);
        true
    }

    async fn inject_stream_gap(
        &self,
        reason: StreamGapReason,
        affected_spaces: GapScope,
        from_ms: TimestampMs,
        to_ms: TimestampMs,
    ) -> bool {
        self.driver
            .inject_stream_gap(reason, affected_spaces, from_ms, to_ms);
        true
    }

    async fn fail_next_send_with(&self, error: ChannelError) -> bool {
        self.driver.fail_next_send_with(error);
        true
    }

    async fn set_auth_and_write_policy(
        &self,
        auth_state: AuthState,
        write_policy: WritePolicy,
        reason_code: Option<String>,
    ) -> bool {
        self.driver
            .set_auth_and_write_policy(auth_state, write_policy, reason_code);
        true
    }

    async fn seed_forward(&self, expand_ref: ForwardExpandRef, bundle: ForwardedBundle) -> bool {
        self.driver.seed_forward(expand_ref, bundle);
        true
    }

    async fn inject_interaction(&self, event: InteractionEvent) -> bool {
        self.driver.inject_interaction(event);
        true
    }

    async fn mark_interaction_expired(
        &self,
        interaction_id: InteractionId,
        deadline_ms: u32,
        elapsed_ms: u64,
    ) -> bool {
        self.driver
            .mark_interaction_expired(interaction_id, deadline_ms, elapsed_ms);
        true
    }
}
