//! One provider message, one response.
//!
//! A space is one row per (installation, external chat id) whichever identities see it
//! (`space_identities`), so a provider message is stored once (the unique `(space, external_id)`
//! index): the copy through the other identity or a redelivery is a duplicate. On top of that:
//!
//! - **only the voice answers**: the space's speaking identity ([`crate::spaces::voice`]) is the
//!   only one whose rules run; the other identity observes;
//! - **`/bot` from you** ([`command`]): your command wherever it is first seen (on your own account,
//!   or received by a bot), answered by the voice, or, with no voice, in your web conversation.
//!   Precedence 屏蔽 > `/bot` > 不提醒 > role rules;
//! - **echoes are not messages** ([`crate::messages::our_echo`], compared by [`echo_key`]); a message
//!   on your account that looks like another assistant's automatic reply is never an instruction
//!   ([`looks_automated`]).

use crate::ChannelResult;
use crate::spaces::{self, Mode, SpaceRow};

/// … of a message no identity can answer (the space has no voice).
pub const LABEL_OBSERVE: &str = "由这个群的发言身份处理，这里只记录";
/// … of an automatic reply by another assistant on your account.
pub const LABEL_AUTOMATED: &str = "看起来是其他助手的自动回复，只记录";
/// … of a trigger word with no instruction (and not quote-replying to another message).
pub const LABEL_BARE_TRIGGER: &str = "只有触发词，没有指令，只记录";

/// The text without what Steve adds on the way out (the `[AI]` mark, the proxy mark), whitespace
/// collapsed: what an echo is compared by.
pub fn echo_key(text: &str) -> String {
    let t = steve_modules::outbound::strip_ai_prefix(text.trim());
    let t = t.trim_end().trim_end_matches(crate::outbound::PROXY_MARK);
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Do two texts count as the same message for echo detection ([`echo_key`]s equal, or one a prefix
/// of the other: a signature line added on the way out)?
pub fn same_text(a: &str, b: &str) -> bool {
    let (a, b) = (echo_key(a), echo_key(b));
    !a.is_empty() && !b.is_empty() && (a == b || a.starts_with(&b) || b.starts_with(&a))
}

/// Text another assistant posts on your account by itself (“🤖 AI 代答，仅供参考”, an `[AI]` mark,
/// Steve's own proxy mark): recorded, never read as a command or a question to answer.
pub use steve_store::views::looks_automated;

/// Is `account` yours (the account of one of your own connections, or the same person)?
pub fn is_yours(r: &mut impl steve_store::Read, ws: &str, account: &str) -> ChannelResult<bool> {
    use steve_store::accounts::owned_party;
    let own = steve_store::channel_spaces::account_settings::personal_accounts(r, ws)?;
    if own.iter().any(|a| a == account) {
        return Ok(true);
    }
    let Some(party) = owned_party(r, ws, account)? else {
        return Ok(false);
    };
    for other in own {
        if owned_party(r, ws, &other)?.as_deref() == Some(&party) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Is the sender the user or one of the accounts they use in this workspace?
pub fn from_you(
    r: &mut impl steve_store::Read,
    ws: &str,
    sender_account: Option<&str>,
    sender_party: Option<&str>,
) -> ChannelResult<bool> {
    if let Some(id) = sender_party
        && steve_store::Contacts::new(r)
            .party(id)?
            .is_some_and(|p| p.is_me())
    {
        return Ok(true);
    }
    match sender_account {
        Some(account) => is_yours(r, ws, account),
        None => Ok(false),
    }
}

/// How many merges the sender's identity follows before looking at handles.
const MERGE_HOPS: usize = 16;

/// Is the sender one of the connection or workspace owners, by party, merge,
/// account handle, alias or email?
pub fn from_owner(
    r: &mut impl steve_store::Read,
    ws: &str,
    users: &[String],
    sender_party: Option<&str>,
    sender: &crate::channel::Sender,
) -> ChannelResult<bool> {
    use steve_store::{Accounts, Contacts, UserRows};
    let mut owners = Vec::new();
    for user in users {
        if let Some(id) = Contacts::new(r).user_party(ws, user)? {
            owners.push((id, user));
        }
    }
    if owners.is_empty() {
        return Ok(false);
    }
    let mut current = sender_party.map(str::to_owned);
    for _ in 0..MERGE_HOPS {
        let Some(party) = current else { break };
        if owners.iter().any(|(id, _)| id == &party) {
            return Ok(true);
        }
        current = Contacts::new(r).party(&party)?.and_then(|p| p.merged_into);
    }
    let seen: std::collections::HashSet<_> = std::iter::once(&sender.handle)
        .chain(sender.aliases.iter())
        .flat_map(|h| std::iter::once(&h.handle).chain(h.extra.iter()))
        .map(|h| h.trim().to_lowercase())
        .filter(|h| !h.is_empty())
        .collect();
    if seen.is_empty() {
        return Ok(false);
    }
    for (owner, user) in owners {
        let parties = Contacts::new(r).merged_party_ids(&owner)?;
        let handles = Accounts(r).party_handles(ws, &parties)?;
        let aliases = Contacts::new(r)
            .party(&owner)?
            .map(|p| p.aliases)
            .unwrap_or_default();
        let email = UserRows(r).email(user)?;
        if handles
            .into_iter()
            .chain(aliases)
            .chain(email)
            .any(|handle| seen.contains(&handle.trim().to_lowercase()))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An instruction admitted using the live receiving connection's verified author.
pub struct Command {
    pub instruction: String,
    pub sender_account: Option<String>,
    pub sender_party: Option<String>,
    pub from_self: bool,
}

/// Classification of a stored message against the receiving personal connection's trigger rules.
pub enum CommandMatch {
    /// A trigger word with an instruction (or a quote-reply / content-bearing attachment on a bare
    /// trigger), or a follow-up inside an active trigger thread.
    Admitted(Command),
    /// A trigger word with nothing left after removing whitespace, Unicode format/variation
    /// markers, punctuation, standalone emoji, and `@mentions` targeting ourselves, not sent as a
    /// quote-reply and carrying no content-bearing attachment.
    BareTrigger,
}

fn self_mention_names<'a>(
    r: &mut impl steve_store::Read,
    ws: &str,
    space_id: &str,
    mentions: &'a [steve_store::channel_message_repo::ingress::StoredMention],
) -> ChannelResult<Vec<&'a str>> {
    if mentions.is_empty() {
        return Ok(Vec::new());
    }
    let space_accounts = steve_store::channel_spaces::direct::identity_accounts(r, space_id)?;
    let mut names = Vec::new();
    for mention in mentions {
        let Some(account_id) = mention.account_id.as_deref() else {
            continue;
        };
        let ours = space_accounts.iter().any(|a| a == account_id) || is_yours(r, ws, account_id)?;
        if ours && !mention.name.trim().is_empty() {
            names.push(mention.name.as_str());
        }
    }
    Ok(names)
}

/// Built-in automation markers and the receiving account's extra prefixes. Mentions do not hide
/// a prefix; this check also applies to follow-ups without a trigger word and at send time.
pub fn automated(text: &str, mentions: &[String], trigger: &crate::rules::Trigger) -> bool {
    let raw = text.trim_start();
    let text = crate::rules::strip_leading_mentions(raw, mentions).trim_start();
    looks_automated(raw)
        || looks_automated(text)
        || trigger.ignore_prefixes.iter().any(|prefix| {
            let prefix = prefix.trim();
            !prefix.is_empty() && (raw.starts_with(prefix) || text.starts_with(prefix))
        })
}

/// Classifies a stored message on the receiving personal connection as an admitted command, a
/// bare trigger with no instruction, or not a trigger (`None`).
///
/// A bare trigger (only whitespace, Unicode format/variation markers, punctuation, standalone
/// emoji, or `@mentions` of ourselves after the trigger word) is still admitted when:
/// - sent as a quote-reply to another message (`reply_to` or `reply_to_message_id` present), or
/// - carrying a content-bearing attachment (image, file, media, or readable card; stickers and
///   empty cards stay bare).
pub fn classify_command(
    r: &mut impl steve_store::Read,
    ws: &str,
    space: &SpaceRow,
    conn: &str,
    msg: &str,
) -> ChannelResult<Option<CommandMatch>> {
    let Some(cs) = spaces::channel_settings(r, ws, conn)? else {
        return Ok(None);
    };
    if cs.mode != Mode::Own
        || spaces::settings(r, &space.id)?.attention == spaces::Attention::Blocked
    {
        return Ok(None);
    }
    use steve_store::channel_message_repo::trigger::{self, Receipt};
    let Some(Receipt {
        sender_account,
        sender_party,
        from_self,
    }) = trigger::admitted_receipt(r, ws, &space.id, conn, msg)?
    else {
        return Ok(None);
    };
    let t = crate::rules::Trigger::from_value(&cs.trigger);
    let m = crate::inbound::stored(r, msg)?;
    if automated(&m.text, &m.mention_names, &t) || !t.allows(from_self, sender_party.as_deref()) {
        return Ok(None);
    }
    let dm = space.kind == crate::channel::SpaceKind::Dm.code();
    match t.instruction(&space.id, dm, &m.text, &m.mention_names) {
        Some(instruction) => {
            let self_names = self_mention_names(r, ws, &space.id, &m.mentions)?;
            if !m.is_quote_reply()
                && !crate::decide::has_content_attachment(&m.attachments)
                && !crate::rules::has_trigger_instruction(&instruction, &self_names)
            {
                return Ok(Some(CommandMatch::BareTrigger));
            }
            Ok(Some(CommandMatch::Admitted(Command {
                instruction,
                sender_account,
                sender_party,
                from_self,
            })))
        }
        None if t.on
            && t.applies(&space.id, dm)
            && trigger::continues(r, &space.id, msg, conn)? =>
        {
            let said = crate::rules::strip_leading_mentions(&m.text, &m.mention_names).trim();
            Ok((!said.is_empty()).then(|| {
                CommandMatch::Admitted(Command {
                    instruction: said.to_string(),
                    sender_account,
                    sender_party,
                    from_self,
                })
            }))
        }
        None => Ok(None),
    }
}

/// The command in a stored message, or a follow-up to one, admitted on the actual receiving
/// personal connection. Sending reuses this exact check, including the persisted receipt, current
/// connection settings, author, automation filter, scope, blocked-space boundary, and non-bare
/// trigger requirement. Bot copies, bot authors and historical messages cannot create a
/// personal-send authorization.
pub fn command(
    r: &mut impl steve_store::Read,
    ws: &str,
    space: &SpaceRow,
    conn: &str,
    msg: &str,
) -> ChannelResult<Option<Command>> {
    Ok(match classify_command(r, ws, space, conn, msg)? {
        Some(CommandMatch::Admitted(command)) => Some(command),
        Some(CommandMatch::BareTrigger) | None => None,
    })
}

/// The mode of a connection (its channel settings; bot when it has none).
pub fn mode_of(r: &mut impl steve_store::Read, ws: &str, conn: &str) -> ChannelResult<Mode> {
    Ok(spaces::channel_settings(r, ws, conn)?
        .map(|s| s.mode)
        .unwrap_or(Mode::Bot))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_keys_drop_steves_marks() {
        assert!(same_text("[AI] 好的", "好的\n—— Steve"));
        assert!(!same_text("", ""));
        assert_eq!(echo_key("[AI] 好的，明天十点"), "好的，明天十点");
        assert_eq!(
            echo_key("好的，明天十点（由 Steve 代发）"),
            "好的，明天十点"
        );
        assert_eq!(echo_key("  好的，\n明天十点 "), "好的， 明天十点");
    }

    #[test]
    fn literal_prefixes_work_before_or_after_mentions() {
        let t = crate::rules::Trigger::from_value(
            &serde_json::json!({"ignore_prefixes":["AUTO:","@worker"]}),
        );
        assert!(automated(" @worker automatic follow-up", &[], &t));
        assert!(automated(
            " @Person AUTO: follow-up",
            &["Person".into()],
            &t
        ));
        assert!(automated("@Person [AI] follow-up", &["Person".into()], &t));
        assert!(!automated(
            "a person discussing AUTO: in a sentence",
            &[],
            &t
        ));
        assert!(!automated("auto: a different literal prefix", &[], &t));
    }

    #[test]
    fn automatic_replies_are_not_commands() {
        assert!(looks_automated("没能生成回答…🤖 AI 代答，仅供参考"));
        assert!(looks_automated("[AI] 收到"));
        assert!(looks_automated("好的（由 Steve 代发）"));
        assert!(!looks_automated("/bot 帮我回一下"));
        assert!(!looks_automated("明天开会吗？"));
    }
}
