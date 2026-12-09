//! Canonical IM [`ConversationScopeRef`] mapping, withdrawn-root fail-closed checks, mention/owner
//! gating, merge-target resolution, control command parsing, and deterministic [`ThreadRef`]
//! reconstruction (zero extra schema columns).

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use steve_channel_api::PrincipalKind;
use steve_store::channel_message_repo::ingress::{self, Stored, StoredMention};
use steve_store::channel_spaces::rows as space_rows;
use steve_store::conversation_scopes::{self, ConversationScope};
use steve_types::{
    CommandBoundary, CommandToolScope, CommandToolTier, ConversationScopeRef, ItemId,
    MAX_THREAD_REFS, ScopeKind, ThreadRef,
};

static TASK_REF_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([0-9a-f]{12})\b").expect("valid task ref_code regex"));

use super::{
    LABEL_SCOPE_SKIPPED_MERGE_ERROR, LABEL_SCOPE_SKIPPED_OWNER_MISMATCH,
    LABEL_SCOPE_SKIPPED_SIDE_MENTION, LABEL_SCOPE_SKIPPED_WITHDRAWN_ROOT,
};
use crate::arbiter::{self, CommandMatch};
use crate::inbound::Inbound;
use crate::spaces::Mode;
use crate::{ChannelResult, Channels};

/// Subcommands parsed for explicit `/task` directives inside persistent IM scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskSubcommand {
    List,
    Run { prompt: String },
    Inspect { ref_code: String },
    Stop { ref_code: String },
    Invalid { usage: &'static str },
}

/// Concise syntax reminder returned when a `/task` directive has unexpected arguments.
pub const TASK_COMMAND_USAGE: &str =
    "用法：/task [list] | /task run <任务说明> | /task <12位编号> | /task stop <12位编号>";

/// Explicit control commands accepted inside persistent IM scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeControlCommand {
    New,
    Clear,
    Task(TaskSubcommand),
}

impl ScopeControlCommand {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::New => "/new",
            Self::Clear => "/clear",
            Self::Task(_) => "/task",
        }
    }
}

fn is_task_ref_code(token: &str) -> bool {
    token.len() == 12 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_task_subcommand(rest: &str) -> TaskSubcommand {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return TaskSubcommand::List;
    }
    let (head, tail) = match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim()),
        None => (trimmed, ""),
    };
    if head.eq_ignore_ascii_case("list") {
        if tail.is_empty() {
            TaskSubcommand::List
        } else {
            TaskSubcommand::Invalid {
                usage: TASK_COMMAND_USAGE,
            }
        }
    } else if head.eq_ignore_ascii_case("run") {
        if tail.is_empty() {
            TaskSubcommand::Invalid {
                usage: TASK_COMMAND_USAGE,
            }
        } else {
            TaskSubcommand::Run {
                prompt: tail.to_string(),
            }
        }
    } else if head.eq_ignore_ascii_case("stop") {
        if is_task_ref_code(tail) {
            TaskSubcommand::Stop {
                ref_code: tail.to_ascii_lowercase(),
            }
        } else {
            TaskSubcommand::Invalid {
                usage: TASK_COMMAND_USAGE,
            }
        }
    } else if tail.is_empty() && is_task_ref_code(head) {
        TaskSubcommand::Inspect {
            ref_code: head.to_ascii_lowercase(),
        }
    } else {
        TaskSubcommand::Invalid {
            usage: TASK_COMMAND_USAGE,
        }
    }
}

/// Reason a candidate IM message cannot resolve to a live conversation scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeResolveReject {
    WithdrawnOrMissingRoot,
    UnresolvableMerge,
}

/// Validated control command targeting a persistent IM conversation scope.
#[derive(Debug, Clone)]
pub(crate) struct ScopeControlInput {
    pub(crate) ws: String,
    pub(crate) connection_id: String,
    pub(crate) space_id: String,
    pub(crate) space_name: String,
    pub(crate) message_id: String,
    pub(crate) external_id: String,
    pub(crate) thread_key: Option<String>,
    pub(crate) scope_ref: ConversationScopeRef,
    pub(crate) owner_user_id: String,
    pub(crate) tool_scope: Option<CommandToolScope>,
    pub(crate) command: ScopeControlCommand,
}

/// Validated owner prompt turn targeting a persistent IM conversation scope.
#[derive(Debug, Clone)]
pub(crate) struct ScopeTurnInput {
    pub(crate) ws: String,
    pub(crate) connection_id: String,
    pub(crate) space_id: String,
    pub(crate) space_name: String,
    pub(crate) message_id: String,
    pub(crate) external_id: String,
    pub(crate) thread_key: Option<String>,
    pub(crate) scope_ref: ConversationScopeRef,
    pub(crate) owner_user_id: String,
    pub(crate) tool_scope: Option<CommandToolScope>,
    pub(crate) instruction: String,
    pub(crate) primary_item_id: Option<String>,
}

/// Classification produced for a `channel.v2` inbound message before any write transaction begins.
#[derive(Debug)]
pub(crate) enum InboundScopeDecision {
    PassThrough,
    NonOwnerContext {
        scope_kind: ScopeKind,
    },
    Skip {
        scope_kind: Option<ScopeKind>,
        action: &'static str,
        label: &'static str,
    },
    Control(ScopeControlInput),
    Turn(ScopeTurnInput),
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// Maps separated canonical `(thread_key, root_id)` fields directly to an IM
/// [`ConversationScopeRef`]. Intentionally never infers a reply-tree root from `reply_to`.
pub fn resolve_im_scope_ref(
    ws: &str,
    space_id: &str,
    thread_key: Option<&str>,
    root_id: Option<&str>,
    external_id: Option<&str>,
    owner_only: bool,
    explicit_command: bool,
) -> Option<(ConversationScopeRef, bool)> {
    if let Some(tid) = non_empty_trimmed(thread_key) {
        return Some((ConversationScopeRef::im_topic(ws, space_id, tid), false));
    }
    if let Some(root) = non_empty_trimmed(root_id) {
        return Some((
            ConversationScopeRef::im_reply_tree(ws, space_id, root),
            true,
        ));
    }
    if owner_only {
        return Some((ConversationScopeRef::im_dm(ws, space_id), false));
    }
    if explicit_command && let Some(ext) = non_empty_trimmed(external_id) {
        return Some((
            ConversationScopeRef::im_reply_tree(ws, space_id, ext),
            false,
        ));
    }
    None
}

/// Parses an exact standalone `/new`, `/clear`, or `/task` directive (ASCII case-insensitive).
pub fn parse_control_command(text: &str) -> Option<ScopeControlCommand> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("/new") {
        Some(ScopeControlCommand::New)
    } else if trimmed.eq_ignore_ascii_case("/clear") {
        Some(ScopeControlCommand::Clear)
    } else if trimmed.eq_ignore_ascii_case("/task") {
        Some(ScopeControlCommand::Task(TaskSubcommand::List))
    } else if trimmed.len() > 5
        && trimmed.is_char_boundary(5)
        && trimmed[..5].eq_ignore_ascii_case("/task")
        && trimmed[5..].starts_with(char::is_whitespace)
    {
        Some(ScopeControlCommand::Task(parse_task_subcommand(
            &trimmed[5..],
        )))
    } else {
        None
    }
}

/// Returns `true` when `mentions` addresses one or more non-self recipients and none of the
/// mentions resolves to one of the space's active identity accounts or the owner's own accounts.
/// Broad mentions (`All`, `Here`, `Role`, `Space`) store `account_id = None` (`is_connection = false`),
/// so un-triggered follow-ups directed at them are also skipped.
pub fn is_colleague_side_mention(
    r: &mut impl steve_store::Read,
    ws: &str,
    space_id: &str,
    mentions: &[StoredMention],
) -> ChannelResult<bool> {
    if mentions.is_empty() {
        return Ok(false);
    }
    let space_accounts = steve_store::channel_spaces::direct::identity_accounts(r, space_id)?;
    for mention in mentions {
        let Some(account_id) = mention.account_id.as_deref() else {
            continue;
        };
        if space_accounts.iter().any(|a| a == account_id) || arbiter::is_yours(r, ws, account_id)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Follows `merged_into_scope_hash` chains up to [`steve_types::MAX_SCOPE_MERGE_HOPS`], failing
/// closed whenever a cycle, hop-limit overflow, or unresolved terminal merged record is detected.
pub fn resolve_live_target_scope(
    r: &mut impl steve_store::Read,
    ws: &str,
    scope_hash: &str,
) -> ChannelResult<Result<ConversationScope, ScopeResolveReject>> {
    let resolved = conversation_scopes::resolve_merge_target(r, ws, scope_hash)?;
    if resolved.cycle_detected || resolved.hop_limit_reached {
        return Ok(Err(ScopeResolveReject::UnresolvableMerge));
    }
    let Some(terminal) = resolved.terminal else {
        return Ok(Err(ScopeResolveReject::UnresolvableMerge));
    };
    if terminal.effective_state() == conversation_scopes::ScopeState::Merged {
        return Ok(Err(ScopeResolveReject::UnresolvableMerge));
    }
    Ok(Ok(terminal))
}

fn boundary_breadth_rank(boundary: CommandBoundary) -> u8 {
    match boundary {
        CommandBoundary::Private => 0,
        CommandBoundary::Internal => 1,
        CommandBoundary::External => 2,
        CommandBoundary::Unknown => 3,
    }
}

/// Returns `true` when transitioning from `prev` to `next` widens the audience boundary or tightens
/// the allowed command tool tier, requiring the stored snapshot update and a generation reset so an
/// older foreground session cannot retain narrower-audience context.
pub fn tool_scope_requires_reset(prev: Option<&CommandToolScope>, next: &CommandToolScope) -> bool {
    let Some(prev) = prev else {
        return next.external_or_unknown;
    };
    boundary_breadth_rank(next.boundary) > boundary_breadth_rank(prev.boundary)
        || (prev.owner_only && !next.owner_only)
        || (prev.tier == CommandToolTier::FullReadOnly && next.tier == CommandToolTier::SpaceOnly)
}

/// Deterministically reconstructs up to [`MAX_THREAD_REFS`] deduplicated, workspace-verified
/// [`ThreadRef`] item links from the primary item id, optional quoted message thread binding,
/// workspace item-key mentions (e.g. `PREFIX-42`), and optional 12-hex task `ref_code` tokens.
pub fn extract_thread_refs(
    r: &mut impl steve_store::Read,
    ws: &str,
    scope_hash: Option<&str>,
    text: &str,
    reply_to_message_id: Option<&str>,
    primary_item_id: Option<&str>,
) -> ChannelResult<(Option<String>, Vec<ThreadRef>)> {
    let mut seen = HashSet::new();
    let mut refs = Vec::new();

    if let Some(id) = primary_item_id.map(str::trim).filter(|s| !s.is_empty())
        && let Some((vid, title)) = conversation_scopes::item_ref_by_id(r, ws, id)?
    {
        push_item_ref(vid, title, "primary_target", &mut seen, &mut refs);
    }
    if let Some(reply_mid) = reply_to_message_id
        && let Some(item_id) = crate::messages::thread_item(r, ws, reply_mid, true)?
        && let Some((vid, title)) = conversation_scopes::item_ref_by_id(r, ws, &item_id)?
    {
        push_item_ref(vid, title, "quoted_message", &mut seen, &mut refs);
    }

    let prefix =
        conversation_scopes::workspace_item_prefix(r, ws)?.unwrap_or_else(|| "ST".to_string());
    if !prefix.is_empty()
        && refs.len() < MAX_THREAD_REFS
        && let Ok(re) = Regex::new(&format!(r"\b{}-([0-9]{{1,9}})\b", regex::escape(&prefix)))
    {
        for cap in re.captures_iter(text) {
            if refs.len() >= MAX_THREAD_REFS {
                break;
            }
            let Ok(no) = cap[1].parse::<i64>() else {
                continue;
            };
            if let Some((vid, title)) = conversation_scopes::item_ref_by_no(r, ws, no)? {
                push_item_ref(vid, title, "message_mention", &mut seen, &mut refs);
            }
        }
    }

    if let Some(sh) = scope_hash
        && refs.len() < MAX_THREAD_REFS
    {
        for cap in TASK_REF_CODE_RE.captures_iter(text) {
            if refs.len() >= MAX_THREAD_REFS {
                break;
            }
            if let Some(task) = conversation_scopes::get_task_by_ref(r, ws, sh, &cap[1])?
                && let Some(item_id) = task.item_id
                && let Some((vid, title)) = conversation_scopes::item_ref_by_id(r, ws, &item_id)?
            {
                push_item_ref(vid, title, "task_ref_code", &mut seen, &mut refs);
            }
        }
    }

    let primary = refs.first().map(|tr| tr.item_id().to_string());
    Ok((primary, refs))
}

fn push_item_ref(
    id: String,
    title: String,
    why: &str,
    seen: &mut HashSet<String>,
    refs: &mut Vec<ThreadRef>,
) {
    if refs.len() >= MAX_THREAD_REFS || !seen.insert(id.clone()) {
        return;
    }
    refs.push(ThreadRef::Item {
        id: ItemId::from(id),
        title: (!title.trim().is_empty()).then_some(title),
        relation: None,
        why: Some(why.to_string()),
    });
}

/// Formats reconstructed [`ThreadRef`] hints as a short deterministic header prefix ahead of the
/// owner's turn prompt so restarts reproduce identical item pointers with zero extra columns.
pub fn format_prompt_with_thread_refs(instruction: &str, refs: &[ThreadRef]) -> String {
    if refs.is_empty() {
        return instruction.to_string();
    }
    let mut out = String::from("[Referenced items]\n");
    for tr in refs {
        let ThreadRef::Item { id, title, why, .. } = tr;
        out.push_str("- ");
        out.push_str(id.as_str());
        if let Some(t) = title {
            out.push_str(": ");
            out.push_str(t);
        }
        if let Some(w) = why {
            out.push_str(" (");
            out.push_str(w);
            out.push(')');
        }
        out.push('\n');
    }
    out.push('\n');
    out.push_str(instruction);
    out
}

/// Extracts the clean instruction text for dispatching a stored scope trigger message by stripping
/// explicit command prefixes (when recognized by [`arbiter::classify_command`]) or leading `@`
/// mentions, then appending any unread-attachment note.
pub(crate) fn extract_dispatch_instruction(
    r: &mut impl steve_store::Read,
    ws: &str,
    space_id: &str,
    conn_id: Option<&str>,
    message_id: &str,
    stored: &Stored,
) -> ChannelResult<String> {
    let admitted = match conn_id {
        Some(conn) => match space_rows::get_in_workspace(r, ws, space_id)? {
            Some(space) => match arbiter::classify_command(r, ws, &space, conn, message_id)? {
                Some(CommandMatch::Admitted(cmd)) => Some(cmd.instruction),
                _ => None,
            },
            None => None,
        },
        None => None,
    };
    let body = admitted.unwrap_or_else(|| {
        crate::rules::strip_leading_mentions(&stored.text, &stored.mention_names)
            .trim()
            .to_string()
    });
    Ok(crate::media::with_unread_note(&body, &stored.attachments))
}

fn is_connection_owner_sender(
    r: &mut impl steve_store::Read,
    ws: &str,
    conn: &str,
    owner_user_id: &str,
    sender_account: Option<&str>,
    sender_party: Option<&str>,
) -> ChannelResult<bool> {
    let conn_account = crate::bindings::connection_account(r, ws, conn)
        .ok()
        .map(|(account_id, _)| account_id);
    if sender_account
        .zip(conn_account.as_deref())
        .is_some_and(|(sa, ca)| sa == ca)
    {
        return Ok(true);
    }
    let (effective_party, synthetic_sender) = match sender_account
        .map(|aid| steve_store::Accounts(r).get(aid))
        .transpose()?
        .flatten()
    {
        Some(acc) => {
            let party = sender_party
                .map(str::to_owned)
                .or_else(|| (!acc.party_id.trim().is_empty()).then_some(acc.party_id));
            (
                party,
                crate::channel::Sender {
                    handle: crate::channel::HandleRef::new(acc.system_id, acc.handle),
                    display_name: None,
                    is_bot: false,
                    external: false,
                    aliases: Vec::new(),
                },
            )
        }
        None => (
            sender_party.map(str::to_owned),
            crate::channel::Sender {
                handle: crate::channel::HandleRef::new("", ""),
                display_name: None,
                is_bot: false,
                external: false,
                aliases: Vec::new(),
            },
        ),
    };
    arbiter::from_owner(
        r,
        ws,
        &[owner_user_id.to_string()],
        effective_party.as_deref(),
        &synthetic_sender,
    )
}

pub(crate) fn inspect_inbound_for_scope(
    ch: &Channels,
    ws: &str,
    conn: &str,
    inbound: &Inbound,
    now_ms: i64,
) -> ChannelResult<InboundScopeDecision> {
    let allow_tier_c = ch.allow_external_command_cross_source_tools();
    ch.store().read(|r| {
        if arbiter::mode_of(r, ws, conn)? != Mode::Own {
            return Ok(InboundScopeDecision::PassThrough);
        }
        let Some(space) = space_rows::get_in_workspace(r, ws, &inbound.space_id)? else {
            return Ok(InboundScopeDecision::PassThrough);
        };
        if space.status != "active"
            || !steve_store::channel_spaces::is_active_connection(r, &space.id, conn)?
        {
            return Ok(InboundScopeDecision::PassThrough);
        }
        let set = crate::spaces::settings(r, &space.id)?;
        if set.attention == crate::spaces::Attention::Blocked {
            return Ok(InboundScopeDecision::PassThrough);
        }
        let Some(stored) = ingress::stored(r, &inbound.message_id)? else {
            return Ok(InboundScopeDecision::PassThrough);
        };
        if inbound.sender_is_ours
            || inbound.next == crate::Next::Record(crate::inbound::LABEL_BOT)
            || inbound.next == crate::Next::Record(crate::inbound::LABEL_ECHO)
        {
            return Ok(InboundScopeDecision::PassThrough);
        }
        let Ok(owner_user_id) = crate::compose::owner_user(r, ws, conn) else {
            return Ok(InboundScopeDecision::PassThrough);
        };
        let src = ingress::source(r, ws, &inbound.message_id)?;
        let sender_account = src
            .as_ref()
            .and_then(|s| s.account.as_deref())
            .or(inbound.sender_account_id.as_deref());
        let sender_party = src
            .as_ref()
            .and_then(|s| s.party.as_deref())
            .or(inbound.sender_party_id.as_deref());
        // Always exclude bot/system principals, even when `set.collab == true` lets bot messages
        // clear generic inbound filtering.
        let sender_kind = crate::membership::classify_sender_kind(r, sender_account, sender_party)?;
        if !matches!(
            sender_kind,
            PrincipalKind::Human | PrincipalKind::ExternalGuest
        ) {
            return Ok(InboundScopeDecision::PassThrough);
        }
        let trigger_cfg = crate::spaces::channel_settings(r, ws, conn)?
            .map(|s| crate::rules::Trigger::from_value(&s.trigger))
            .unwrap_or_else(|| crate::rules::Trigger::from_value(&serde_json::Value::Null));
        if arbiter::automated(&stored.text, &stored.mention_names, &trigger_cfg) {
            return Ok(InboundScopeDecision::PassThrough);
        }

        // Bind owner identity strictly to this connection's `owner_user_id` (and connection account)
        // using persisted message sender metadata so duplicate deliveries (`inbound.from_owner == false`)
        // preserve handed-off thread semantics and multi-owner workspaces stay isolated.
        let is_owner_sender =
            is_connection_owner_sender(r, ws, conn, &owner_user_id, sender_account, sender_party)?;

        let cmd_match = crate::command_skill::pending_command_match_for_scope(
            r,
            ws,
            &space,
            conn,
            &inbound.message_id,
            is_owner_sender,
        )?;
        let (explicit_command, admitted_instruction, cmd_from_self) = match cmd_match {
            Some(CommandMatch::BareTrigger) => return Ok(InboundScopeDecision::PassThrough),
            Some(CommandMatch::Admitted(cmd)) => (true, Some(cmd.instruction), cmd.from_self),
            None => (false, None, false),
        };
        // Non-owner explicit trigger commands (including another owner's command on this connection)
        // must stay exclusively on `command_skill::guard()`.
        if explicit_command && (!cmd_from_self || !is_owner_sender) {
            return Ok(InboundScopeDecision::PassThrough);
        }

        let owner_only =
            crate::outbound_v2::gate::is_space_private_audience(r, ws, conn, &space, now_ms)?;
        let root_id = ingress::root_id_of(r, &space.id, &inbound.message_id)?;
        let stripped_plain =
            crate::rules::strip_leading_mentions(&stored.text, &stored.mention_names)
                .trim()
                .to_string();
        let standalone_control = parse_control_command(&stripped_plain);
        let control_cmd = admitted_instruction
            .as_deref()
            .and_then(parse_control_command)
            .or(standalone_control);

        let Some((scope_ref, must_verify_root)) = resolve_im_scope_ref(
            ws,
            &space.id,
            stored.thread_key.as_deref(),
            root_id.as_deref(),
            Some(stored.external_id.as_str()),
            owner_only,
            explicit_command,
        ) else {
            return Ok(InboundScopeDecision::PassThrough);
        };

        let existing = conversation_scopes::get_by_ref(r, &scope_ref)?;
        if !is_owner_sender {
            return Ok(match existing {
                Some(scope) => InboundScopeDecision::NonOwnerContext {
                    scope_kind: scope.scope_kind,
                },
                None => InboundScopeDecision::PassThrough,
            });
        }

        // Wait until an explicit command opens the scope; without one, only continue or control
        // an already-existing persistent topic/reply-tree/DM scope (never hijack unquoted casual
        // human chat in a non-owner-only DM or unopened top-level thread).
        if !explicit_command && existing.is_none() {
            return Ok(InboundScopeDecision::PassThrough);
        }

        // In a non-owner-only space without a thread/root (already filtered out above) or when
        // continuing an existing DM/topic without an explicit trigger (including `@colleague /new`),
        // ignore side-remarks addressing colleagues (or broad mentions where `is_connection == false`).
        if !explicit_command && is_colleague_side_mention(r, ws, &space.id, &stored.mentions)? {
            return Ok(InboundScopeDecision::Skip {
                scope_kind: Some(scope_ref.kind),
                action: "colleague_mention_skip",
                label: LABEL_SCOPE_SKIPPED_SIDE_MENTION,
            });
        }

        if must_verify_root
            && let Some(root_ext) = non_empty_trimmed(root_id.as_deref())
            && !ingress::is_live_by_external(r, ws, &space.id, root_ext)?
        {
            return Ok(InboundScopeDecision::Skip {
                scope_kind: Some(scope_ref.kind),
                action: "withdrawn_root_skip",
                label: LABEL_SCOPE_SKIPPED_WITHDRAWN_ROOT,
            });
        }

        let mut effective_ref = scope_ref.clone();
        let mut resolved_existing_hash = None;
        if let Some(found) = existing {
            if found.workspace_id.as_str() != ws || found.owner_user_id != owner_user_id {
                return Ok(InboundScopeDecision::Skip {
                    scope_kind: Some(found.scope_kind),
                    action: "owner_mismatch",
                    label: LABEL_SCOPE_SKIPPED_OWNER_MISMATCH,
                });
            }
            if found.effective_state() == conversation_scopes::ScopeState::Merged {
                match resolve_live_target_scope(r, ws, &found.scope_hash)? {
                    Ok(terminal) => {
                        if terminal.owner_user_id != owner_user_id {
                            return Ok(InboundScopeDecision::Skip {
                                scope_kind: Some(terminal.scope_kind),
                                action: "owner_mismatch",
                                label: LABEL_SCOPE_SKIPPED_OWNER_MISMATCH,
                            });
                        }
                        resolved_existing_hash = Some(terminal.scope_hash.clone());
                        effective_ref = terminal.scope_ref();
                    }
                    Err(_) => {
                        return Ok(InboundScopeDecision::Skip {
                            scope_kind: Some(found.scope_kind),
                            action: "merge_resolve_error",
                            label: LABEL_SCOPE_SKIPPED_MERGE_ERROR,
                        });
                    }
                }
            } else {
                resolved_existing_hash = Some(found.scope_hash);
            }
        }

        // Follow-ups inside an already handed-off item thread stay with that item's pipeline,
        // unless that item belongs to a background task owned by this conversation scope.
        if !explicit_command
            && control_cmd.is_none()
            && let Some(thread_item_id) =
                crate::messages::thread_item(r, ws, &inbound.message_id, true)?
        {
            let owned_by_scope = match resolved_existing_hash.as_deref() {
                Some(scope_hash) => conversation_scopes::get_task_by_item(r, ws, &thread_item_id)?
                    .is_some_and(|task| task.scope_hash == scope_hash),
                None => false,
            };
            if !owned_by_scope {
                return Ok(InboundScopeDecision::PassThrough);
            }
        }

        let space_name = crate::spaces::display_title(r, &space)?;
        let tool_scope = Channels::compute_scope_tool_scope(
            r,
            ch.connections(),
            ws,
            &space,
            conn,
            &owner_user_id,
            now_ms,
            allow_tier_c,
        )?;

        if let Some(command) = control_cmd {
            return Ok(InboundScopeDecision::Control(ScopeControlInput {
                ws: ws.to_string(),
                connection_id: conn.to_string(),
                space_id: space.id,
                space_name,
                message_id: inbound.message_id.clone(),
                external_id: stored.external_id,
                thread_key: stored.thread_key,
                scope_ref: effective_ref,
                owner_user_id,
                tool_scope,
                command,
            }));
        }

        let body_text = admitted_instruction.unwrap_or(stripped_plain);
        let instruction = crate::media::with_unread_note(&body_text, &stored.attachments);
        if instruction.trim().is_empty() {
            return Ok(InboundScopeDecision::PassThrough);
        }
        let (primary_item_id, _refs) = extract_thread_refs(
            r,
            ws,
            resolved_existing_hash.as_deref(),
            &instruction,
            stored.reply_to_message_id.as_deref(),
            None,
        )?;
        Ok(InboundScopeDecision::Turn(ScopeTurnInput {
            ws: ws.to_string(),
            connection_id: conn.to_string(),
            space_id: space.id,
            space_name,
            message_id: inbound.message_id.clone(),
            external_id: stored.external_id,
            thread_key: stored.thread_key,
            scope_ref: effective_ref,
            owner_user_id,
            tool_scope,
            instruction,
            primary_item_id,
        }))
    })
}
