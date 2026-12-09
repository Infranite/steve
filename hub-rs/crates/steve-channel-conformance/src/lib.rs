//! Standalone capability-grouped conformance suite (`steve-channel-conformance`) for certifying
//! `channel.v2` drivers, managed Unix-socket plugins, and remote WSS gateways.
//!
//! Reads [`steve_channel_api::ChannelHello`] first, executes all 7 mandatory core groups (`G0`–`G6`) and all 5
//! capability-gated groups (`T-*`), enforces per-run unique idempotency keys and `WritePolicy`
//! awareness so real plugins can run repeatedly without false failures, and distinguishes full
//! certification ([`SuiteReport::is_certified`], requiring zero failures and zero
//! `HarnessNotProvided` skips) from live smoke runs ([`SuiteReport::smoke_passed`]).

pub mod attention;
pub mod content;
pub mod directory;
pub mod errors;
pub mod handshake;
pub mod history_audience;
pub mod interactive;
pub mod lifecycle;
pub mod live_turn;
pub mod ops;
pub mod outbound;
pub mod stream;

use std::fmt;
#[cfg(unix)]
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use steve_channel_api::{
    AccountMode, AuthState, CapabilityGapReason, ChannelDriver, ChannelError, DeleteReason,
    EmojiRef, ForwardExpandRef, ForwardedBundle, GapScope, IdempotencyKey, InboundBatch,
    InboundEvent, InteractionEvent, InteractionId, MessageContent, MessageLocator, PluginId,
    PrincipalRef, ReactionOp, RemoteSpaceId, StreamGapReason, SyncCursor, SystemNoticeEvent,
    ThreadId, TimestampMs, WritePolicy,
};
use steve_channel_wire::{WireChannelDriver, WireTiming};

/// Default timeout waiting for an expected live event on a subscribed stream.
pub const DEFAULT_EVENT_TIMEOUT: Duration = Duration::from_secs(2);

/// Default quiet window confirming no extra unexpected batch arrives during backpressure/watermark
/// checks.
pub const DEFAULT_QUIET_WINDOW: Duration = Duration::from_millis(80);

/// Default space ID used when callers do not override [`ConformanceConfig::space_id`].
pub const DEFAULT_CONFORMANCE_SPACE: &str = "space_group_1";

/// Default peer principal ID used when callers do not override [`ConformanceConfig::peer`].
pub const DEFAULT_CONFORMANCE_PEER: &str = "u_peer_1";

/// Forbidden placeholder strings that MUST NOT be emitted by conforming plugins for unknown or
/// system messages (checked by conformance fixtures, never globally blocking human discussion in
/// `MessageContent::validate`).
pub const CONFORMANCE_FORBIDDEN_PLACEHOLDERS: &[&str] = &[
    "[system message]",
    "[unknown]",
    "[unsupported message]",
    "[unsupported]",
];

static RUN_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Execution strictness mode.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    /// Full certification: fails on any failed case OR any `HarnessNotProvided` skip.
    Certify,
    /// Online smoke against a live un-mocked plugin/gateway: allows `HarnessNotProvided` skips
    /// while still failing on any protocol violation or capability dishonesty.
    Smoke,
}

/// Conformance group identifiers matching `protocol.rs` §11.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SuiteGroup {
    G0HandshakeHonesty,
    G1CursorAckGap,
    G2IdempotencyIdentity,
    G3ContentModel,
    G4EchoAttribution,
    G5ErrorTaxonomy,
    G6OpsDrain,
    TThreadReply,
    TRichCardMedia,
    TLifecycleEditDelete,
    THistoryAudience,
    TInteractive,
    TDirectory,
    TLiveTurn,
    TAttention,
}

impl SuiteGroup {
    pub const ALL: [Self; 15] = [
        Self::G0HandshakeHonesty,
        Self::G1CursorAckGap,
        Self::G2IdempotencyIdentity,
        Self::G3ContentModel,
        Self::G4EchoAttribution,
        Self::G5ErrorTaxonomy,
        Self::G6OpsDrain,
        Self::TThreadReply,
        Self::TRichCardMedia,
        Self::TLifecycleEditDelete,
        Self::THistoryAudience,
        Self::TInteractive,
        Self::TDirectory,
        Self::TLiveTurn,
        Self::TAttention,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::G0HandshakeHonesty => "G0.handshake_honesty",
            Self::G1CursorAckGap => "G1.cursor_ack_gap",
            Self::G2IdempotencyIdentity => "G2.idempotency_identity",
            Self::G3ContentModel => "G3.content_model",
            Self::G4EchoAttribution => "G4.echo_attribution",
            Self::G5ErrorTaxonomy => "G5.error_taxonomy",
            Self::G6OpsDrain => "G6.ops_drain",
            Self::TThreadReply => "T.thread_reply",
            Self::TRichCardMedia => "T.rich_card_media",
            Self::TLifecycleEditDelete => "T.lifecycle_edit_delete",
            Self::THistoryAudience => "T.history_audience",
            Self::TInteractive => "T.interactive",
            Self::TDirectory => "T.directory",
            Self::TLiveTurn => "T.live_turn",
            Self::TAttention => "T.attention",
        }
    }
}

/// Reason a conformance case was skipped.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkipReason {
    CapabilityUnavailable(CapabilityGapReason),
    ModeNotApplicable(AccountMode),
    WritePolicyRestricted(WritePolicy),
    HarnessNotProvided,
}

/// Outcome of one conformance test case.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum CaseVerdict {
    Passed,
    Failed { reason: String },
    Skipped { reason: SkipReason },
}

/// Result of one conformance case.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
pub struct CaseReport {
    pub group: SuiteGroup,
    pub name: &'static str,
    pub verdict: CaseVerdict,
}

impl CaseReport {
    pub fn pass(group: SuiteGroup, name: &'static str) -> Self {
        Self {
            group,
            name,
            verdict: CaseVerdict::Passed,
        }
    }

    pub fn fail(group: SuiteGroup, name: &'static str, reason: impl Into<String>) -> Self {
        Self {
            group,
            name,
            verdict: CaseVerdict::Failed {
                reason: reason.into(),
            },
        }
    }

    pub fn skip(group: SuiteGroup, name: &'static str, reason: SkipReason) -> Self {
        Self {
            group,
            name,
            verdict: CaseVerdict::Skipped { reason },
        }
    }
}

/// Aggregate report returned by [`ConformanceSuite::run`].
#[derive(Clone, Debug, Serialize)]
pub struct SuiteReport {
    pub plugin_id: PluginId,
    pub protocol_version: u32,
    pub account_mode: AccountMode,
    pub write_policy: WritePolicy,
    pub cases: Vec<CaseReport>,
}

impl SuiteReport {
    pub fn passed_count(&self) -> usize {
        self.cases
            .iter()
            .filter(|c| matches!(c.verdict, CaseVerdict::Passed))
            .count()
    }

    pub fn failed_count(&self) -> usize {
        self.cases
            .iter()
            .filter(|c| matches!(c.verdict, CaseVerdict::Failed { .. }))
            .count()
    }

    pub fn skipped_count(&self) -> usize {
        self.cases
            .iter()
            .filter(|c| matches!(c.verdict, CaseVerdict::Skipped { .. }))
            .count()
    }

    /// Number of cases skipped solely because no inbound/fault `ConformanceHarness` was provided.
    pub fn harness_skipped_count(&self) -> usize {
        self.cases
            .iter()
            .filter(|c| {
                matches!(
                    c.verdict,
                    CaseVerdict::Skipped {
                        reason: SkipReason::HarnessNotProvided
                    }
                )
            })
            .count()
    }

    /// True ONLY when zero cases failed AND zero cases were skipped due to missing harness
    /// (the strict certification bar: "declared capabilities == tested capabilities").
    pub fn is_certified(&self) -> bool {
        self.failed_count() == 0 && self.harness_skipped_count() == 0
    }

    /// True for live smoke runs without a fault/inbound harness: zero failures, though
    /// `HarnessNotProvided` skips may remain unverified.
    pub fn smoke_passed(&self) -> bool {
        self.failed_count() == 0
    }

    /// Evaluates pass/fail according to `mode`.
    pub fn passed_for(&self, mode: RunMode) -> bool {
        match mode {
            RunMode::Certify => self.is_certified(),
            RunMode::Smoke => self.smoke_passed(),
        }
    }

    pub fn failures(&self) -> Vec<&CaseReport> {
        self.cases
            .iter()
            .filter(|c| matches!(c.verdict, CaseVerdict::Failed { .. }))
            .collect()
    }

    pub fn cases_in(&self, group: SuiteGroup) -> Vec<&CaseReport> {
        self.cases.iter().filter(|c| c.group == group).collect()
    }

    /// Panics with a formatted failure report unless the driver passes full certification (0
    /// failures AND 0 `HarnessNotProvided` skips).
    pub fn assert_certified(&self) {
        if !self.is_certified() {
            panic!("{self}");
        }
    }

    /// Panics if any executed case failed (permits `HarnessNotProvided` skips for live smoke).
    pub fn assert_smoke_passed(&self) {
        if !self.smoke_passed() {
            panic!("{self}");
        }
    }
}

impl fmt::Display for SuiteReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "channel.v2 conformance report for {} (v{}, {:?}, {:?}): {} passed, {} failed, {} skipped ({} harness-unverified)",
            self.plugin_id,
            self.protocol_version,
            self.account_mode,
            self.write_policy,
            self.passed_count(),
            self.failed_count(),
            self.skipped_count(),
            self.harness_skipped_count(),
        )?;
        for case in self.failures() {
            if let CaseVerdict::Failed { reason } = &case.verdict {
                writeln!(
                    f,
                    "  FAIL [{}] {}: {}",
                    case.group.code(),
                    case.name,
                    reason
                )?;
            }
        }
        if self.harness_skipped_count() > 0 {
            writeln!(
                f,
                "  UNVERIFIED (missing harness): {} cases skipped (cannot certify without harness/mock upstream)",
                self.harness_skipped_count()
            )?;
        }
        Ok(())
    }
}

/// Configuration selecting the target space, peer actor, and unique per-run nonce so repeated
/// runs within a 24h idempotency retention window never false-fail.
#[derive(Clone, Debug)]
pub struct ConformanceConfig {
    pub space_id: RemoteSpaceId,
    pub peer: PrincipalRef,
    pub run_nonce: String,
    pub event_timeout: Duration,
    pub quiet_window: Duration,
}

impl ConformanceConfig {
    pub fn new(space_id: impl Into<RemoteSpaceId>, peer: PrincipalRef) -> Self {
        let seq = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let ts = TimestampMs::now_utc().as_i64();
        Self {
            space_id: space_id.into(),
            peer,
            run_nonce: format!("{ts:x}-{seq}"),
            event_timeout: DEFAULT_EVENT_TIMEOUT,
            quiet_window: DEFAULT_QUIET_WINDOW,
        }
    }

    /// Builds a unique valid `IdempotencyKey` scoped to this conformance run.
    pub fn idem_key(&self, suffix: &str) -> IdempotencyKey {
        IdempotencyKey::from(format!("conf-{}-{suffix}", self.run_nonce))
    }
}

impl Default for ConformanceConfig {
    fn default() -> Self {
        Self::new(
            DEFAULT_CONFORMANCE_SPACE,
            PrincipalRef::human(DEFAULT_CONFORMANCE_PEER, "Ada"),
        )
    }
}

/// Optional side-channel inbound stimulus and fault injector for full certification against both
/// in-memory fakes and real plugin processes wired to a mock/sandbox upstream.
#[async_trait]
pub trait ConformanceHarness: Send + Sync {
    async fn inject_peer_message(
        &self,
        space_id: &RemoteSpaceId,
        content: MessageContent,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageLocator>,
    ) -> MessageLocator;

    async fn inject_self_manual_message(
        &self,
        space_id: &RemoteSpaceId,
        content: MessageContent,
    ) -> MessageLocator;

    async fn inject_peer_edit(&self, target: MessageLocator, new_content: MessageContent);

    async fn inject_peer_delete(&self, target: MessageLocator, reason: DeleteReason);

    /// Optional hook: injects a `SystemNotice` event (verifying it never arrives as bot chat).
    async fn inject_system_notice(&self, _event: SystemNoticeEvent) -> bool {
        false
    }

    /// Optional hook: injects a `ReactionChanged` event (with `self_manual` flag).
    async fn inject_reaction(
        &self,
        _target: MessageLocator,
        _emoji: EmojiRef,
        _op: ReactionOp,
        _self_manual: bool,
    ) -> bool {
        false
    }

    /// Optional hook: marks a saved cursor expired (`CursorTooOld`).
    async fn mark_cursor_too_old(&self, _sync_token: SyncCursor) -> bool {
        false
    }

    /// Optional hook: injects a `StreamGap` event.
    async fn inject_stream_gap(
        &self,
        _reason: StreamGapReason,
        _affected_spaces: GapScope,
        _from_ms: TimestampMs,
        _to_ms: TimestampMs,
    ) -> bool {
        false
    }

    /// Optional hook: injects a single-shot fault for the next `send_message`.
    async fn fail_next_send_with(&self, _error: ChannelError) -> bool {
        false
    }

    /// Optional hook: updates upstream auth state / write policy and emits `AuthStateChanged`.
    async fn set_auth_and_write_policy(
        &self,
        _auth_state: AuthState,
        _write_policy: WritePolicy,
        _reason_code: Option<String>,
    ) -> bool {
        false
    }

    /// Optional hook: seeds an expandable merged-forward bundle.
    async fn seed_forward(&self, _expand_ref: ForwardExpandRef, _bundle: ForwardedBundle) -> bool {
        false
    }

    /// Optional hook: injects an inbound `InteractionTriggered` callback.
    async fn inject_interaction(&self, _event: InteractionEvent) -> bool {
        false
    }

    /// Optional hook: marks an interaction callback expired (`CallbackDeadlineMissed`).
    async fn mark_interaction_expired(
        &self,
        _interaction_id: InteractionId,
        _deadline_ms: u32,
        _elapsed_ms: u64,
    ) -> bool {
        false
    }

    /// Optional hook: supplies an [`attention::AttentionConformanceTarget`] when certifying a
    /// plugin or intake gate that declares attention owner to-dos (`T.attention`).
    fn attention_target(&self) -> Option<&dyn attention::AttentionConformanceTarget> {
        None
    }
}

/// Entry point executing all 12 `channel.v2` conformance groups against any [`ChannelDriver`].
pub struct ConformanceSuite;

impl ConformanceSuite {
    /// Runs the full 12-group conformance suite against an already-constructed [`ChannelDriver`].
    pub async fn run(
        driver: &dyn ChannelDriver,
        harness: Option<&dyn ConformanceHarness>,
        cfg: &ConformanceConfig,
    ) -> SuiteReport {
        let hello = match driver.hello().await {
            Ok(h) => h,
            Err(err) => {
                return SuiteReport {
                    plugin_id: PluginId::from("unknown"),
                    protocol_version: 0,
                    account_mode: AccountMode::Bot,
                    write_policy: WritePolicy::Forbidden,
                    cases: vec![CaseReport::fail(
                        SuiteGroup::G0HandshakeHonesty,
                        "hello_succeeds",
                        format!("hello() failed: {err}"),
                    )],
                };
            }
        };

        let mut cases = Vec::new();
        cases.extend(handshake::run(driver, &hello, cfg).await);
        cases.extend(stream::run(driver, &hello, harness, cfg).await);
        cases.extend(outbound::run(driver, &hello, cfg).await);
        cases.extend(content::run(driver, &hello, harness, cfg).await);
        cases.extend(lifecycle::run(driver, &hello, harness, cfg).await);
        cases.extend(errors::run(driver, &hello, harness, cfg).await);
        cases.extend(history_audience::run(driver, &hello, harness, cfg).await);
        cases.extend(interactive::run(driver, &hello, harness, cfg).await);
        cases.extend(directory::run(driver, &hello, cfg).await);
        cases.extend(live_turn::run(driver, &hello, harness, cfg).await);
        match harness.and_then(ConformanceHarness::attention_target) {
            Some(target) => cases.extend(attention::run_attention_conformance(target).await),
            None => cases.extend(attention::skipped_cases(
                CapabilityGapReason::PlatformUnsupported,
            )),
        }
        // G6 runs last because it exercises graceful `disconnect(revoke_upstream: true)`.
        cases.extend(ops::run(driver, &hello, harness, cfg).await);

        SuiteReport {
            plugin_id: hello.plugin_id,
            protocol_version: hello.protocol_version,
            account_mode: hello.account_mode,
            write_policy: hello.write_policy,
            cases,
        }
    }

    /// Connects to a local `channel.v2` Unix Domain Socket plugin (`NDJSON` + `SMV2` binary media)
    /// and executes the full 12-group conformance suite over the wire.
    #[cfg(unix)]
    pub async fn run_unix(
        socket_path: &Path,
        timing: WireTiming,
        harness: Option<&dyn ConformanceHarness>,
        cfg: &ConformanceConfig,
    ) -> Result<SuiteReport, ChannelError> {
        let driver = WireChannelDriver::connect_unix(socket_path, timing).await?;
        Ok(Self::run(&driver, harness, cfg).await)
    }

    /// Connects to a remote `channel.v2` WebSocket gateway (`WSS` / loopback `WS` + HTTP
    /// `/v2/media`) and executes the full 12-group conformance suite over the wire.
    pub async fn run_ws(
        url: &str,
        token: &str,
        pin: Option<&str>,
        timing: WireTiming,
        harness: Option<&dyn ConformanceHarness>,
        cfg: &ConformanceConfig,
    ) -> Result<SuiteReport, ChannelError> {
        let driver = WireChannelDriver::connect_ws(url, token, pin, timing).await?;
        Ok(Self::run(&driver, harness, cfg).await)
    }
}

/// Checks whether a `plain_fallback` string violates conformance translation rules (generic
/// legacy placeholder or leaked raw mention token syntax).
pub(crate) fn check_conformance_plain_translation(plain: &str) -> Result<(), String> {
    let trimmed = plain.trim();
    for &p in CONFORMANCE_FORBIDDEN_PLACEHOLDERS {
        if trimmed.eq_ignore_ascii_case(p) {
            return Err(format!("plain_fallback used forbidden placeholder {p:?}"));
        }
    }
    if let Some(pos) = plain.find("@_user_") {
        let end = plain[pos + 7..]
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .map_or(plain.len(), |n| pos + 7 + n);
        return Err(format!(
            "plain_fallback leaked raw mention token {:?}",
            &plain[pos..end]
        ));
    }
    if let Some(pos) = plain.find("<at ")
        && let Some(close) = plain[pos..].find('>')
    {
        return Err(format!(
            "plain_fallback leaked raw mention tag {:?}",
            &plain[pos..pos + close + 1]
        ));
    }
    Ok(())
}

/// Helper: receives batches until an event matching `predicate` arrives within `timeout`,
/// acknowledging every batch so bounded backpressure windows never stall.
pub(crate) async fn next_matching_event<F>(
    driver: &dyn ChannelDriver,
    rx: &mut tokio::sync::mpsc::Receiver<InboundBatch>,
    timeout: Duration,
    mut predicate: F,
) -> Option<InboundEvent>
where
    F: FnMut(&InboundEvent) -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return None;
        }
        let batch = tokio::time::timeout(rem, rx.recv()).await.ok()??;
        let _ = driver
            .ack(steve_channel_api::AckBatchReq {
                subscription: batch.subscription.clone(),
                seq: batch.seq,
            })
            .await;
        for env in batch.events {
            if predicate(&env.payload) {
                return Some(env.payload);
            }
        }
    }
}

/// Builds a locator retaining only `source_id` (proving drivers never require `platform_id`).
pub(crate) fn source_only_locator(loc: &MessageLocator) -> MessageLocator {
    MessageLocator {
        space_id: loc.space_id.clone(),
        source_id: loc.source_id.clone(),
        platform_id: None,
    }
}
