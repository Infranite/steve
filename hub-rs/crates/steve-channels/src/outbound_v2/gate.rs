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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteGateRequirement {
    /// Must be a Hub `Mode::Bot` connection running in `AccountMode::Bot`.
    BotOnly,
    /// Must be a Hub `Mode::Own` connection running in `AccountMode::DelegatedUser` (proxy).
    DelegatedUserProxy,
    /// Either mode, provided Hub DB mode and driver `account_mode` strictly agree.
    MatchingHubMode,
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

fn write_forbidden(msg: impl Into<String>) -> ChannelError {
    let mut err = ChannelError::write_forbidden();
    err.platform_raw_code = Some(msg.into());
    err
}

fn auth_not_ready(msg: impl Into<String>) -> ChannelError {
    let mut err = ChannelError::simple(
        ChannelErrorCode::AuthExpired,
        RetryDirective::Never,
        ErrorScope::Connection,
    );
    err.platform_raw_code = Some(msg.into());
    err
}

fn account_mismatch(msg: impl Into<String>) -> ChannelError {
    let mut err = ChannelError::simple(
        ChannelErrorCode::AccountChanged,
        RetryDirective::Never,
        ErrorScope::Connection,
    );
    err.platform_raw_code = Some(msg.into());
    err
}

/// Enforces driver-level auth and write-policy gates even when no Hub `Store` context is passed.
pub fn check_driver_writable(
    path: WriteGatePath,
    hello: &ChannelHello,
) -> Result<(), ChannelError> {
    if hello.auth_state != AuthState::Ready {
        record_gate(path, "auth_not_ready");
        return Err(auth_not_ready(format!(
            "channel driver auth_state is {:?}, refusing write",
            hello.auth_state
        )));
    }
    if hello.write_policy == WritePolicy::Forbidden {
        record_gate(path, "write_policy_forbidden");
        return Err(write_forbidden(
            "channel driver write_policy is forbidden, refusing write",
        ));
    }
    Ok(())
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
    let hello = bound.effective_hello();
    check_driver_writable(path, &hello)?;

    if bound.connection_id() != cx.connection_id {
        record_gate(path, "connection_mismatch");
        return Err(account_mismatch(format!(
            "bound driver connection {} does not match target connection {}",
            bound.connection_id(),
            cx.connection_id
        )));
    }

    let check_res: Result<(), (&'static str, ChannelError)> = store
        .read(
            |r| -> steve_store::Result<Result<(), (&'static str, ChannelError)>> {
                // 1. Verify Hub connection exists, belongs to `ws`, and its mode matches driver & caller.
                let (account_id, hub_mode) =
                    match bindings::connection_account(r, cx.ws, cx.connection_id) {
                        Ok(pair) => pair,
                        Err(_) => {
                            return Ok(Err((
                                "connection_missing",
                                write_forbidden("channel connection not found in workspace"),
                            )));
                        }
                    };

                let expected_driver_mode = match hub_mode {
                    Mode::Bot => AccountMode::Bot,
                    Mode::Own => AccountMode::DelegatedUser,
                };
                if hello.account_mode != expected_driver_mode {
                    return Ok(Err((
                        "mode_mismatch",
                        account_mismatch(format!(
                            "driver account_mode {:?} disagrees with Hub connection mode {:?}",
                            hello.account_mode, hub_mode
                        )),
                    )));
                }
                match cx.requirement {
                    WriteGateRequirement::BotOnly if hub_mode != Mode::Bot => {
                        return Ok(Err((
                            "bot_mode_required",
                            write_forbidden("Bot mode is required for this write path"),
                        )));
                    }
                    WriteGateRequirement::DelegatedUserProxy if hub_mode != Mode::Own => {
                        return Ok(Err((
                            "delegated_mode_required",
                            write_forbidden("DelegatedUser mode is required for this write path"),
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
                    return Ok(Err((
                        "locked_mode_mismatch",
                        account_mismatch(format!(
                            "driver account_mode {:?} conflicts with locked mode {:?}",
                            hello.account_mode, locked_mode
                        )),
                    )));
                }

                if let Some(conn_row) = steve_store::Connections(r).get(cx.connection_id)?
                    && conn_row.workspace_id == cx.ws
                {
                    if let Some(pinned_policy) =
                        conn_row.config.get(WRITE_POLICY).and_then(|v| v.as_str())
                        && pinned_policy == "forbidden"
                    {
                        return Ok(Err((
                            "config_write_policy_forbidden",
                            write_forbidden("connection write_policy is forbidden in Hub config"),
                        )));
                    }
                    if let Some(pinned_realm) = conn_row.config.get(REALM).and_then(|v| v.as_str())
                        && !pinned_realm.is_empty()
                        && pinned_realm != hello.realm.as_str()
                    {
                        return Ok(Err((
                            "realm_mismatch",
                            account_mismatch("driver realm conflicts with Hub connection binding"),
                        )));
                    }
                    if let Some(pinned_me) = conn_row.config.get(ME).and_then(|v| v.as_str())
                        && !pinned_me.is_empty()
                        && pinned_me != hello.self_principal.id.as_str()
                    {
                        return Ok(Err((
                            "principal_mismatch",
                            account_mismatch(
                                "driver self_principal conflicts with Hub connection binding",
                            ),
                        )));
                    }
                }
                if let Some(acc) = steve_store::Accounts(r).get(&account_id)? {
                    let prefix = format!("{}:id:", hello.realm.as_str());
                    if let Some(bound_id) = acc.handle.strip_prefix(&prefix)
                        && !bound_id.is_empty()
                        && bound_id != hello.self_principal.id.as_str()
                    {
                        return Ok(Err((
                            "account_handle_mismatch",
                            account_mismatch(
                                "driver self_principal conflicts with bound Hub account handle",
                            ),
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
                    return Ok(Err((
                        "missing_cap",
                        write_forbidden(format!(
                            "Hub capability {required_cap} is disabled on connection {}",
                            cx.connection_id
                        )),
                    )));
                }

                // 4. Verify target space is active and not write-blocked or forbidden by space policy.
                let Some(space) =
                    steve_store::channel_spaces::rows::get_in_workspace(r, cx.ws, cx.hub_space_id)?
                else {
                    return Ok(Err((
                        "space_not_found",
                        write_forbidden("target channel space not found in workspace"),
                    )));
                };
                if space.status != "active" {
                    return Ok(Err((
                        "space_inactive",
                        write_forbidden(format!(
                            "target channel space status is {}, refusing write",
                            space.status
                        )),
                    )));
                }
                if let Some(why) =
                    write_blocks::active(r, cx.connection_id, cx.hub_space_id, cx.now_ms)?
                {
                    return Ok(Err((
                        "write_blocked",
                        write_forbidden(format!("channel write blocked: {why}")),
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
                    return Ok(Err((
                        "space_attention_blocked",
                        write_forbidden("target space attention is blocked"),
                    )));
                }
                if path.is_automated() && attention == Attention::Quiet {
                    return Ok(Err((
                        "space_attention_quiet",
                        write_forbidden("target space attention is quiet, refusing automated write"),
                    )));
                }
                if path.is_automated() && muted {
                    return Ok(Err((
                        "space_muted",
                        write_forbidden("target space is muted (record-only), refusing automated write"),
                    )));
                }
                if hub_mode == Mode::Own {
                    if reply_as_you == ReplyAsYou::Off {
                        return Ok(Err((
                            "reply_as_you_off",
                            write_forbidden("reply_as_you is off for target space"),
                        )));
                    }
                    if reply_as_you == ReplyAsYou::Record
                        && (path.is_automated()
                            || cx.requirement == WriteGateRequirement::DelegatedUserProxy)
                    {
                        return Ok(Err((
                            "reply_as_you_record",
                            write_forbidden(
                                "reply_as_you is record-only for target space, refusing automated/proxy write",
                            ),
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
                    return Ok(Err((
                        "live_turn_non_private_audience",
                        write_forbidden(
                            "Bot live streaming cards require a strictly verified owner-only Private audience",
                        ),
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
                    return Ok(Err((
                        "disclosure_blocked",
                        write_forbidden(format!(
                            "outbound disclosure check blocked sensitive terms: {}",
                            leaks.join(", ")
                        )),
                    )));
                }

                Ok(Ok(()))
            },
        )
        .map_err(|e| {
            let mut err = ChannelError::simple(
                ChannelErrorCode::InternalError,
                RetryDirective::Backoff,
                ErrorScope::Operation,
            );
            err.platform_raw_code = Some(format!("write gate store error: {e}"));
            err
        })?;

    match check_res {
        Ok(()) => {
            record_gate(path, "allowed");
            Ok(hello)
        }
        Err((label, err)) => {
            record_gate(path, label);
            Err(err)
        }
    }
}
