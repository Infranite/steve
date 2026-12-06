//! Unified fail-closed outbound write gate for all `channel.v2` write paths
//! (`outbound_v2`, `live_turn`, `proactive_outbox`, `thread_append`).
//!
//! Enforces every Hub-side invariant at one boundary before any driver write RPC runs:
//! 1. Live driver auth & write policy (`AuthState::Ready`, `WritePolicy != Forbidden`).
//! 2. Hub connection mode & identity binding (`Mode::Bot <-> AccountMode::Bot`,
//!    `Mode::Own <-> AccountMode::DelegatedUser`, locked `connections.account_mode`, and pinned
//!    `config.realm` / `config.me` / `accounts.handle` identity match — never blindly trusting
//!    driver self-report).
//! 3. Live `connections.caps` (`msg.send` for Bot, `msg.send_as_user` for DelegatedUser proxy).
//! 4. Space lifecycle (`status == "active"`), `write_blocks::active`, and space policy
//!    (`attention != blocked`, and for DelegatedUser proxy `reply_as_you != off`).
//! 5. Audience-aware deterministic `Disclosure` check on outbound text.

use steve_channel_api::{
    AccountMode, AuthState, ChannelError, ChannelErrorCode, ChannelHello, ErrorScope,
    RetryDirective, WritePolicy,
};
use steve_store::Store;
use steve_store::connections::v2 as conn_v2;

use crate::adapters::ext_ws::{ME, REALM, WRITE_POLICY};
use crate::bindings;
use crate::disclosure;
use crate::drivers::BoundDriver;
use crate::spaces::{self, Attention, Mode, ReplyAsYou};
use crate::write_blocks;

/// Logical outbound write path recorded in `steve_channel_v2_write_gate_total{path, result}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteGatePath {
    SendIntent,
    EditIntent,
    Reaction,
    LiveTurnOpen,
    LiveTurnEvent,
    LiveTurnClose,
    LiveTurnPrompt,
    ProactiveOutbox,
    ThreadAppend,
}

impl WriteGatePath {
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::SendIntent => "send_intent",
            Self::EditIntent => "edit_intent",
            Self::Reaction => "reaction",
            Self::LiveTurnOpen => "live_turn_open",
            Self::LiveTurnEvent => "live_turn_event",
            Self::LiveTurnClose => "live_turn_close",
            Self::LiveTurnPrompt => "live_turn_prompt",
            Self::ProactiveOutbox => "proactive_outbox",
            Self::ThreadAppend => "thread_append",
        }
    }

    /// Returns `true` for autonomous/automated outbound paths that must also respect `Attention::Quiet`,
    /// `space_settings.muted`, and `ReplyAsYou::Record` ("只记录").
    pub const fn is_automated(self) -> bool {
        matches!(
            self,
            Self::LiveTurnOpen
                | Self::LiveTurnEvent
                | Self::LiveTurnPrompt
                | Self::ProactiveOutbox
                | Self::ThreadAppend
        )
    }
}

/// Evaluates whether `space` is strictly verified as [`disclosure::AudienceScope::Private`]
/// (owner-only audience). Fails closed (`Ok(false)`) whenever the sending account or workspace
/// owner cannot be resolved.
pub fn is_space_private_audience(
    r: &mut impl steve_store::Read,
    ws: &str,
    connection_id: &str,
    space: &spaces::SpaceRow,
    now_ms: i64,
) -> steve_store::Result<bool> {
    let Ok((account, _)) = bindings::connection_account(r, ws, connection_id) else {
        return Ok(false);
    };
    let Ok(owner) = crate::compose::owner_user(r, ws, connection_id) else {
        return Ok(false);
    };
    let eval = disclosure::evaluate_space_audience(r, space, &account, &owner, now_ms)?;
    Ok(eval.scope == disclosure::AudienceScope::Private)
}

/// Account mode requirement enforced against BOTH the Hub connection record and driver handshake.
///
/// Precedence on `Mode::Own` (`spaces.rs` / `inbound.rs`):
/// `屏蔽 (Attention::Blocked)` > `your /bot (/a)` > `不提醒` > `reply_as_you` > `只记录` > `rules`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteGateRequirement {
    /// Must be a Hub `Mode::Bot` connection running in `AccountMode::Bot`.
    BotOnly,
    /// Must be a Hub `Mode::Own` connection running in `AccountMode::DelegatedUser` (proxy).
    DelegatedUserProxy,
    /// Must be a Hub `Mode::Own` connection delivering an explicit command typed by the owner
    /// (`/a` or `/bot` trigger). Bypasses `ReplyAsYou::Off` / `ReplyAsYou::Record` while still
    /// honoring `Attention::Blocked`, `write_blocks`, `missing_cap`, and `Disclosure`.
    OwnerCommand,
    /// Either mode, provided Hub DB mode and driver `account_mode` strictly agree.
    MatchingHubMode,
}

/// Typed reason why Hub's local fail-closed write gate refused an outbound write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteGateReason {
    AuthNotReady,
    WritePolicyForbidden,
    ConnectionMismatch,
    ConnectionMissing,
    ModeMismatch,
    BotModeRequired,
    DelegatedModeRequired,
    LockedModeMismatch,
    ConfigWritePolicyForbidden,
    RealmMismatch,
    PrincipalMismatch,
    AccountHandleMismatch,
    MissingCap,
    SpaceNotFound,
    SpaceInactive,
    WriteBlocked,
    SpaceAttentionBlocked,
    SpaceAttentionQuiet,
    SpaceMuted,
    ReplyAsYouOff,
    ReplyAsYouRecord,
    LiveTurnNonPrivateAudience,
    DisclosureBlocked,
    StoreError,
}

impl WriteGateReason {
    /// Every local write-gate refusal variant, in canonical order.
    pub const ALL: [Self; 24] = [
        Self::AuthNotReady,
        Self::WritePolicyForbidden,
        Self::ConnectionMismatch,
        Self::ConnectionMissing,
        Self::ModeMismatch,
        Self::BotModeRequired,
        Self::DelegatedModeRequired,
        Self::LockedModeMismatch,
        Self::ConfigWritePolicyForbidden,
        Self::RealmMismatch,
        Self::PrincipalMismatch,
        Self::AccountHandleMismatch,
        Self::MissingCap,
        Self::SpaceNotFound,
        Self::SpaceInactive,
        Self::WriteBlocked,
        Self::SpaceAttentionBlocked,
        Self::SpaceAttentionQuiet,
        Self::SpaceMuted,
        Self::ReplyAsYouOff,
        Self::ReplyAsYouRecord,
        Self::LiveTurnNonPrivateAudience,
        Self::DisclosureBlocked,
        Self::StoreError,
    ];

    /// Bounded Prometheus metric label (`steve_channel_v2_write_gate_total{result=...}`),
    /// log field value, and user-facing diagnostic tag.
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::AuthNotReady => "auth_not_ready",
            Self::WritePolicyForbidden => "write_policy_forbidden",
            Self::ConnectionMismatch => "connection_mismatch",
            Self::ConnectionMissing => "connection_missing",
            Self::ModeMismatch => "mode_mismatch",
            Self::BotModeRequired => "bot_mode_required",
            Self::DelegatedModeRequired => "delegated_mode_required",
            Self::LockedModeMismatch => "locked_mode_mismatch",
            Self::ConfigWritePolicyForbidden => "config_write_policy_forbidden",
            Self::RealmMismatch => "realm_mismatch",
            Self::PrincipalMismatch => "principal_mismatch",
            Self::AccountHandleMismatch => "account_handle_mismatch",
            Self::MissingCap => "missing_cap",
            Self::SpaceNotFound => "space_not_found",
            Self::SpaceInactive => "space_inactive",
            Self::WriteBlocked => "write_blocked",
            Self::SpaceAttentionBlocked => "space_attention_blocked",
            Self::SpaceAttentionQuiet => "space_attention_quiet",
            Self::SpaceMuted => "space_muted",
            Self::ReplyAsYouOff => "reply_as_you_off",
            Self::ReplyAsYouRecord => "reply_as_you_record",
            Self::LiveTurnNonPrivateAudience => "live_turn_non_private_audience",
            Self::DisclosureBlocked => "disclosure_blocked",
            Self::StoreError => "store_error",
        }
    }
}

/// Structured local write-gate refusal carrying the typed [`WriteGateReason`], diagnostic detail,
/// and `channel.v2` [`ChannelError`].
#[derive(Debug, Clone)]
pub struct WriteGateDenial {
    pub reason: WriteGateReason,
    pub detail: String,
    pub missing_cap: Option<&'static str>,
    pub auth_state: Option<AuthState>,
    pub channel_error: Box<ChannelError>,
}

impl WriteGateDenial {
    fn with_error(
        reason: WriteGateReason,
        detail: impl Into<String>,
        missing_cap: Option<&'static str>,
        auth_state: Option<AuthState>,
        mut channel_error: ChannelError,
    ) -> Self {
        let detail = detail.into();
        channel_error.platform_raw_code = Some(format!("{}: {}", reason.as_label(), detail));
        Self {
            reason,
            detail,
            missing_cap,
            auth_state,
            channel_error: Box::new(channel_error),
        }
    }

    fn write_forbidden(reason: WriteGateReason, detail: impl Into<String>) -> Self {
        Self::with_error(reason, detail, None, None, ChannelError::write_forbidden())
    }

    fn missing_cap(cap: &'static str, detail: impl Into<String>) -> Self {
        Self::with_error(
            WriteGateReason::MissingCap,
            detail,
            Some(cap),
            None,
            ChannelError::write_forbidden(),
        )
    }

    fn auth_not_ready(auth_state: AuthState, detail: impl Into<String>) -> Self {
        let (code, retry) = match auth_state {
            AuthState::Degraded => (
                ChannelErrorCode::UpstreamUnavailable,
                RetryDirective::Backoff,
            ),
            AuthState::Locked => (ChannelErrorCode::SessionLocked, RetryDirective::Never),
            AuthState::AuthRequired | AuthState::Ready => {
                (ChannelErrorCode::AuthExpired, RetryDirective::Never)
            }
        };
        let err = ChannelError::simple(code, retry, ErrorScope::Connection);
        Self::with_error(
            WriteGateReason::AuthNotReady,
            detail,
            None,
            Some(auth_state),
            err,
        )
    }

    fn account_mismatch(reason: WriteGateReason, detail: impl Into<String>) -> Self {
        let err = ChannelError::simple(
            ChannelErrorCode::AccountChanged,
            RetryDirective::Never,
            ErrorScope::Connection,
        );
        Self::with_error(reason, detail, None, None, err)
    }

    fn store_error(detail: impl Into<String>) -> Self {
        let err = ChannelError::simple(
            ChannelErrorCode::InternalError,
            RetryDirective::Backoff,
            ErrorScope::Operation,
        );
        Self::with_error(WriteGateReason::StoreError, detail, None, None, err)
    }

    /// Localized user-facing refusal message that explicitly names this local write-gate reason
    /// without misattributing it to an upstream read-only service error.
    pub fn user_message(&self) -> String {
        match self.reason {
            WriteGateReason::AuthNotReady => match self.auth_state {
                Some(AuthState::Degraded) => {
                    steve_i18n::t!("channels.write_gate.auth_not_ready_degraded")
                }
                Some(AuthState::Locked) => {
                    steve_i18n::t!("channels.write_gate.auth_not_ready_locked")
                }
                Some(AuthState::AuthRequired | AuthState::Ready) | None => {
                    steve_i18n::t!("channels.write_gate.auth_not_ready_auth")
                }
            },
            WriteGateReason::WritePolicyForbidden => {
                steve_i18n::t!("channels.write_gate.write_policy_forbidden")
            }
            WriteGateReason::ConnectionMismatch
            | WriteGateReason::ModeMismatch
            | WriteGateReason::LockedModeMismatch
            | WriteGateReason::RealmMismatch
            | WriteGateReason::PrincipalMismatch
            | WriteGateReason::AccountHandleMismatch => steve_i18n::t!(
                "channels.write_gate.identity_mismatch",
                reason = self.reason.as_label()
            ),
            WriteGateReason::ConnectionMissing => {
                steve_i18n::t!("channels.write_gate.connection_missing")
            }
            WriteGateReason::BotModeRequired => {
                steve_i18n::t!("channels.write_gate.bot_mode_required")
            }
            WriteGateReason::DelegatedModeRequired => {
                steve_i18n::t!("channels.write_gate.delegated_mode_required")
            }
            WriteGateReason::ConfigWritePolicyForbidden => {
                steve_i18n::t!("channels.write_gate.config_write_policy_forbidden")
            }
            WriteGateReason::MissingCap => steve_i18n::t!(
                "channels.write_gate.missing_cap",
                cap = self.missing_cap.unwrap_or(spaces::SEND_CAP)
            ),
            WriteGateReason::SpaceNotFound => {
                steve_i18n::t!("channels.write_gate.space_not_found")
            }
            WriteGateReason::SpaceInactive => match self.detail.as_str() {
                "archived" => steve_i18n::t!("channels.write_gate.space_inactive_archived"),
                "disbanded" => steve_i18n::t!("channels.write_gate.space_inactive_disbanded"),
                "left" => steve_i18n::t!("channels.write_gate.space_inactive_left"),
                _ => steve_i18n::t!("channels.write_gate.space_inactive", detail = self.detail),
            },
            WriteGateReason::WriteBlocked => {
                steve_i18n::t!("channels.write_gate.write_blocked")
            }
            WriteGateReason::SpaceAttentionBlocked => {
                steve_i18n::t!("channels.write_gate.space_attention_blocked")
            }
            WriteGateReason::SpaceAttentionQuiet => {
                steve_i18n::t!("channels.write_gate.space_attention_quiet")
            }
            WriteGateReason::SpaceMuted => {
                steve_i18n::t!("channels.write_gate.space_muted")
            }
            WriteGateReason::ReplyAsYouOff => {
                steve_i18n::t!("channels.write_gate.reply_as_you_off")
            }
            WriteGateReason::ReplyAsYouRecord => {
                steve_i18n::t!("channels.write_gate.reply_as_you_record")
            }
            WriteGateReason::LiveTurnNonPrivateAudience => {
                steve_i18n::t!("channels.write_gate.live_turn_non_private_audience")
            }
            WriteGateReason::DisclosureBlocked => {
                if self.detail == "audience_unresolvable" {
                    steve_i18n::t!("channels.write_gate.disclosure_audience_unknown")
                } else {
                    steve_i18n::t!(
                        "channels.write_gate.disclosure_blocked",
                        detail = self.detail
                    )
                }
            }
            WriteGateReason::StoreError => steve_i18n::t!("channels.write_gate.store_error"),
        }
    }

    pub fn into_channel_error(self) -> ChannelError {
        *self.channel_error
    }
}

/// Hub storage context evaluated by [`enforce_write_gate`].
#[derive(Debug, Clone, Copy)]
pub struct WriteGateCx<'a> {
    pub ws: &'a str,
    pub connection_id: &'a str,
    pub hub_space_id: &'a str,
    pub now_ms: i64,
    pub requirement: WriteGateRequirement,
    /// Outbound text checked against deterministic audience-aware `Disclosure` rules when `Some`.
    pub text: Option<&'a str>,
}

fn record_gate(path: WriteGatePath, result: &'static str) {
    metrics::counter!(
        "steve_channel_v2_write_gate_total",
        "path" => path.as_label(),
        "result" => result,
    )
    .increment(1);
}

fn check_driver_writable_inner(hello: &ChannelHello) -> Result<(), WriteGateDenial> {
    if hello.auth_state != AuthState::Ready {
        return Err(WriteGateDenial::auth_not_ready(
            hello.auth_state,
            format!(
                "channel driver auth_state is {:?}, refusing write",
                hello.auth_state
            ),
        ));
    }
    if hello.write_policy == WritePolicy::Forbidden {
        return Err(WriteGateDenial::write_forbidden(
            WriteGateReason::WritePolicyForbidden,
            "channel driver write_policy is forbidden, refusing write",
        ));
    }
    Ok(())
}

/// Detailed driver-level auth and write-policy check returning typed [`WriteGateDenial`] details.
pub fn check_driver_writable_detailed(
    path: WriteGatePath,
    hello: &ChannelHello,
) -> Result<(), WriteGateDenial> {
    match check_driver_writable_inner(hello) {
        Ok(()) => Ok(()),
        Err(denial) => {
            record_gate(path, denial.reason.as_label());
            tracing::warn!(
                path = path.as_label(),
                reason = denial.reason.as_label(),
                detail = %denial.detail,
                "channel.v2 driver write gate refused outbound write"
            );
            Err(denial)
        }
    }
}

/// Enforces driver-level auth and write-policy gates even when no Hub `Store` context is passed.
pub fn check_driver_writable(
    path: WriteGatePath,
    hello: &ChannelHello,
) -> Result<(), ChannelError> {
    check_driver_writable_detailed(path, hello).map_err(WriteGateDenial::into_channel_error)
}

fn record_and_log_denial(
    path: WriteGatePath,
    cx: &WriteGateCx<'_>,
    denial: WriteGateDenial,
) -> WriteGateDenial {
    record_gate(path, denial.reason.as_label());
    tracing::warn!(
        path = path.as_label(),
        reason = denial.reason.as_label(),
        ws = cx.ws,
        connection_id = cx.connection_id,
        space_id = cx.hub_space_id,
        detail = %denial.detail,
        "channel.v2 local write gate refused outbound write"
    );
    denial
}

/// Full fail-closed Hub write gate returning [`WriteGateDenial`] with structured local refusal
/// reasons, metrics recording, and warning logs.
pub fn enforce_write_gate_detailed(
    path: WriteGatePath,
    store: &Store,
    bound: &BoundDriver,
    cx: &WriteGateCx<'_>,
) -> Result<ChannelHello, WriteGateDenial> {
    let hello = bound.effective_hello();
    if let Err(denial) = check_driver_writable_inner(&hello) {
        return Err(record_and_log_denial(path, cx, denial));
    }

    if bound.connection_id() != cx.connection_id {
        return Err(record_and_log_denial(
            path,
            cx,
            WriteGateDenial::account_mismatch(
                WriteGateReason::ConnectionMismatch,
                format!(
                    "bound driver connection {} does not match target connection {}",
                    bound.connection_id(),
                    cx.connection_id
                ),
            ),
        ));
    }

    let check_res: Result<(), WriteGateDenial> = store
        .read(|r| -> steve_store::Result<Result<(), WriteGateDenial>> {
            // 1. Verify Hub connection exists, belongs to `ws`, and its mode matches driver & caller.
            let (account_id, hub_mode) =
                match bindings::connection_account(r, cx.ws, cx.connection_id) {
                    Ok(pair) => pair,
                    Err(_) => {
                        return Ok(Err(WriteGateDenial::write_forbidden(
                            WriteGateReason::ConnectionMissing,
                            "channel connection not found in workspace",
                        )));
                    }
                };

            let expected_driver_mode = match hub_mode {
                Mode::Bot => AccountMode::Bot,
                Mode::Own => AccountMode::DelegatedUser,
            };
            if hello.account_mode != expected_driver_mode {
                return Ok(Err(WriteGateDenial::account_mismatch(
                    WriteGateReason::ModeMismatch,
                    format!(
                        "driver account_mode {:?} disagrees with Hub connection mode {:?}",
                        hello.account_mode, hub_mode
                    ),
                )));
            }
            match cx.requirement {
                WriteGateRequirement::BotOnly if hub_mode != Mode::Bot => {
                    return Ok(Err(WriteGateDenial::write_forbidden(
                        WriteGateReason::BotModeRequired,
                        "Bot mode is required for this write path",
                    )));
                }
                WriteGateRequirement::DelegatedUserProxy | WriteGateRequirement::OwnerCommand
                    if hub_mode != Mode::Own =>
                {
                    return Ok(Err(WriteGateDenial::write_forbidden(
                        WriteGateReason::DelegatedModeRequired,
                        "DelegatedUser mode is required for this write path",
                    )));
                }
                _ => {}
            }

            // 2. Verify locked `connections.account_mode` and pinned `config` / `accounts.handle`
            //    identity (never trusting driver self-reported `self_principal.id` or `account_mode`).
            if let Some(v2_state) = conn_v2::load_state(r, cx.ws, cx.connection_id)?
                && let Some(locked_mode) = v2_state.account_mode
                && locked_mode != hello.account_mode
            {
                return Ok(Err(WriteGateDenial::account_mismatch(
                    WriteGateReason::LockedModeMismatch,
                    format!(
                        "driver account_mode {:?} conflicts with locked mode {:?}",
                        hello.account_mode, locked_mode
                    ),
                )));
            }

            if let Some(conn_row) = steve_store::Connections(r).get(cx.connection_id)?
                && conn_row.workspace_id == cx.ws
            {
                if let Some(pinned_policy) =
                    conn_row.config.get(WRITE_POLICY).and_then(|v| v.as_str())
                    && pinned_policy == "forbidden"
                {
                    return Ok(Err(WriteGateDenial::write_forbidden(
                        WriteGateReason::ConfigWritePolicyForbidden,
                        "connection write_policy is forbidden in Hub config",
                    )));
                }
                if let Some(pinned_realm) = conn_row.config.get(REALM).and_then(|v| v.as_str())
                    && !pinned_realm.is_empty()
                    && pinned_realm != hello.realm.as_str()
                {
                    return Ok(Err(WriteGateDenial::account_mismatch(
                        WriteGateReason::RealmMismatch,
                        "driver realm conflicts with Hub connection binding",
                    )));
                }
                if let Some(pinned_me) = conn_row.config.get(ME).and_then(|v| v.as_str())
                    && !pinned_me.is_empty()
                    && pinned_me != hello.self_principal.id.as_str()
                {
                    return Ok(Err(WriteGateDenial::account_mismatch(
                        WriteGateReason::PrincipalMismatch,
                        "driver self_principal conflicts with Hub connection binding",
                    )));
                }
            }
            if let Some(acc) = steve_store::Accounts(r).get(&account_id)? {
                let prefix = format!("{}:id:", hello.realm.as_str());
                if let Some(bound_id) = acc.handle.strip_prefix(&prefix)
                    && !bound_id.is_empty()
                    && bound_id != hello.self_principal.id.as_str()
                {
                    return Ok(Err(WriteGateDenial::account_mismatch(
                        WriteGateReason::AccountHandleMismatch,
                        "driver self_principal conflicts with bound Hub account handle",
                    )));
                }
            }

            // 3. Verify Hub `connections.caps` write capability.
            let required_cap = match hub_mode {
                Mode::Bot => spaces::SEND_CAP,
                Mode::Own => spaces::SEND_AS_USER_CAP,
            };
            if !steve_store::connections::lifecycle::has_enabled_cap(
                r,
                cx.connection_id,
                required_cap,
            )? {
                return Ok(Err(WriteGateDenial::missing_cap(
                    required_cap,
                    format!(
                        "Hub capability {required_cap} is disabled on connection {}",
                        cx.connection_id
                    ),
                )));
            }

            // 4. Verify target space is active and not write-blocked or forbidden by space policy.
            let Some(space) =
                steve_store::channel_spaces::rows::get_in_workspace(r, cx.ws, cx.hub_space_id)?
            else {
                return Ok(Err(WriteGateDenial::write_forbidden(
                    WriteGateReason::SpaceNotFound,
                    "target channel space not found in workspace",
                )));
            };
            if space.status != "active" {
                return Ok(Err(WriteGateDenial::write_forbidden(
                    WriteGateReason::SpaceInactive,
                    space.status,
                )));
            }
            if let Some(why) = write_blocks::active(r, cx.connection_id, cx.hub_space_id, cx.now_ms)?
            {
                return Ok(Err(WriteGateDenial::write_forbidden(
                    WriteGateReason::WriteBlocked,
                    format!("channel write blocked: {why}"),
                )));
            }
            let settings_row =
                steve_store::channel_spaces::preferences::settings(r, cx.hub_space_id)?;
            let attention = settings_row
                .as_ref()
                .and_then(|s| s.attention.as_deref())
                .and_then(Attention::parse)
                .unwrap_or(Attention::Realtime);
            let muted = settings_row.as_ref().is_some_and(|s| s.muted);
            let reply_as_you = settings_row
                .as_ref()
                .and_then(|s| s.reply_as_you.as_deref())
                .and_then(ReplyAsYou::parse)
                .unwrap_or_default();

            if attention == Attention::Blocked {
                return Ok(Err(WriteGateDenial::write_forbidden(
                    WriteGateReason::SpaceAttentionBlocked,
                    "target space attention is blocked",
                )));
            }
            if path.is_automated() && attention == Attention::Quiet {
                return Ok(Err(WriteGateDenial::write_forbidden(
                    WriteGateReason::SpaceAttentionQuiet,
                    "target space attention is quiet, refusing automated write",
                )));
            }
            if path.is_automated() && muted {
                return Ok(Err(WriteGateDenial::write_forbidden(
                    WriteGateReason::SpaceMuted,
                    "target space is muted (record-only), refusing automated write",
                )));
            }
            if hub_mode == Mode::Own {
                let allow_owner_cmd = path == WriteGatePath::SendIntent
                    && cx.requirement == WriteGateRequirement::OwnerCommand;
                if reply_as_you == ReplyAsYou::Off && !allow_owner_cmd {
                    return Ok(Err(WriteGateDenial::write_forbidden(
                        WriteGateReason::ReplyAsYouOff,
                        "reply_as_you is off for target space",
                    )));
                }
                if reply_as_you == ReplyAsYou::Record
                    && (path.is_automated()
                        || cx.requirement == WriteGateRequirement::DelegatedUserProxy)
                {
                    return Ok(Err(WriteGateDenial::write_forbidden(
                        WriteGateReason::ReplyAsYouRecord,
                        "reply_as_you is record-only for target space, refusing automated/proxy write",
                    )));
                }
            }

            // 5. Bot live streaming turns (`LiveTurnOpen` / `LiveTurnEvent`) push unreviewed
            //    thinking, tool activity, and draft tokens in real time, so they are restricted
            //    strictly to verified `AudienceScope::Private` (owner-only) spaces. Non-private
            //    spaces must deliver only after full terminal `#807` Disclosure review.
            if matches!(
                path,
                WriteGatePath::LiveTurnOpen | WriteGatePath::LiveTurnEvent
            ) && !is_space_private_audience(r, cx.ws, cx.connection_id, &space, cx.now_ms)?
            {
                return Ok(Err(WriteGateDenial::write_forbidden(
                    WriteGateReason::LiveTurnNonPrivateAudience,
                    "Bot live streaming cards require a strictly verified owner-only Private audience",
                )));
            }

            // 6. Audience-aware deterministic Disclosure check on outbound body text.
            if let Some(text) = cx.text
                && let Some(leaks) = disclosure::check_v2_outbound_text(
                    r,
                    cx.ws,
                    cx.connection_id,
                    &space,
                    text,
                    cx.now_ms,
                )?
            {
                return Ok(Err(WriteGateDenial::write_forbidden(
                    WriteGateReason::DisclosureBlocked,
                    leaks.join(", "),
                )));
            }

            Ok(Ok(()))
        })
        .map_err(|e| {
            record_and_log_denial(
                path,
                cx,
                WriteGateDenial::store_error(format!("write gate store error: {e}")),
            )
        })?;

    match check_res {
        Ok(()) => {
            record_gate(path, "allowed");
            Ok(hello)
        }
        Err(denial) => Err(record_and_log_denial(path, cx, denial)),
    }
}

/// Full fail-closed Hub write gate verifying driver state, Hub connection identity & mode binding,
/// `connections.caps`, `write_blocks`, space policy, and deterministic `Disclosure`.
///
/// Returns the verified [`ChannelHello`] snapshot when all checks pass.
pub fn enforce_write_gate(
    path: WriteGatePath,
    store: &Store,
    bound: &BoundDriver,
    cx: &WriteGateCx<'_>,
) -> Result<ChannelHello, ChannelError> {
    enforce_write_gate_detailed(path, store, bound, cx).map_err(WriteGateDenial::into_channel_error)
}
