//! An account that cannot send what Steve says for your trigger words (a read-only connection, a
//! channel service that forbids writes, a missing permission): the reply stays in Steve's
//! conversation of the chat, the send's own fail card says what became of that one message, and you
//! are told once, in the notifications and your conversation, that this account does not send and
//! where that is fixed. Not again for every message: the account is remembered in `settings`
//! (`trigger.unsendable.<connection>`) until a send from it goes out, after which a new failure is
//! told again.
//!
//! A write the channel refused for good ([`crate::write_blocks`]) has its own one notice already
//! (the card of the first refused message): no second one is given here for it.

use steve_store::connections::Connections;
use steve_store::{Accounts, Read, audit_repo, channel_message_repo, settings};

use crate::deliver::Delivered;
use crate::{ChannelResult, Channels};

/// `notice.kind` of the notice.
pub const NOTICE_KIND: &str = "channel";

fn fallback_notice_text(provider: &str, account: &str, error: &str) -> String {
    let err = if error.is_empty() {
        "Channel did not give a reason"
    } else {
        error
    };
    format!(
        "Your {provider} account ({account}) can't send messages right now: {err}. Replies to trigger words, and why one failed, stay in this chat's conversation in Steve and aren't sent back to the chat. Allow sending for this account in Connections to resume."
    )
}

/// The account of connection `conn` as you know it: its provider and its name there.

fn account(r: &mut impl Read, ws: &str, conn: &str) -> ChannelResult<(String, String)> {
    let account = match Connections::new(r).source(ws, conn)? {
        Some(connection) => Accounts(r).get(&connection.account_id)?,
        None => None,
    };
    let Some(account) = account else {
        return Ok((String::new(), conn.to_owned()));
    };
    let provider = crate::spaces::provider_label(r, ws, &account.system_id, conn)?;
    let name = if account.display_name.is_empty() {
        account.handle_display
    } else {
        account.display_name
    };
    Ok((provider, name))
}

impl Channels {
    /// What became of a trigger word's message sent as you from connection `conn`: a failure
    /// tells you once that the account does not send; a send that went out forgets it. Best-effort.
    pub(crate) fn after_trigger_send(&self, ws: &str, conn: &str, d: &Delivered) {
        if let Err(e) = self.after_trigger_send_inner(ws, conn, d) {
            tracing::warn!(connection = conn, "trigger send outcome not recorded: {e}");
        }
    }

    fn after_trigger_send_inner(&self, ws: &str, conn: &str, d: &Delivered) -> ChannelResult<()> {
        match d {
            Delivered::Sent { .. } => {
                self.store()
                    .write(|w| settings::clear_unsendable(w, ws, conn))?;
            }
            Delivered::Failed { message_id, .. } => {
                let now = self.now();
                self.store().write(|w| -> ChannelResult<()> {
                    if settings::unsendable_reported(w, ws, conn)? {
                        return Ok(());
                    }
                    let space = channel_message_repo::space_of(w, ws, message_id)?;
                    if crate::write_blocks::active(w, conn, space.as_deref().unwrap_or(""), now)?
                        .is_some()
                    {
                        return Ok(());
                    }
                    let error =
                        audit_repo::channel_send_error(w, ws, message_id)?.unwrap_or_default();
                    let (provider, name) = account(w, ws, conn)?;
                    let why = error.trim().trim_end_matches('。');
                    let text = fallback_notice_text(&provider, &name, why);
                    let params = serde_json::json!({
                        "provider": provider,
                        "account": name,
                        "error": why,
                    });
                    settings::report_unsendable(w, ws, conn, &error, now)?;
                    steve_store::notify::notify_in_with_code(
                        w,
                        ws,
                        NOTICE_KIND,
                        "fail",
                        &text,
                        "hub.notice.trigger_unsendable",
                        &params,
                        None,
                    )?;
                    Ok(())
                })?;
            }
            // refused for good and told once already (the write block's card)
            Delivered::Blocked { .. } => {}
            Delivered::Drafted { .. } | Delivered::Queued { .. } | Delivered::Skipped(_) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_notice_includes_provider_account_and_reason() {
        let text = fallback_notice_text("Feishu", "Alice", "read-only connection");
        assert!(
            text.contains("Feishu")
                && text.contains("Alice")
                && text.contains("read-only connection")
        );
        let empty_reason = fallback_notice_text("Feishu", "Alice", "");
        assert!(empty_reason.contains("Channel did not give a reason"));
    }

    #[test]
    fn unsendable_account_uses_connections_resolved_localized_platform() {
        let env = steve_modules::testkit::TestEnv::new(|_| {});
        let caller =
            steve_modules::testkit::caller(steve_modules::testkit::WS, steve_modules::testkit::ME);
        let (con, _) =
            crate::fake::channel::FakeChannel::seed_connection(env.store(), &caller, Some("me"))
                .expect("connection");
        steve_store::testkit::channels::seed::connections::set_fixture_connection_adapter(
            env.store(),
            &con,
            "ext_ws",
            &serde_json::json!({"platform": "feishu"}).to_string(),
        )
        .expect("update");
        let en = steve_i18n::with(steve_i18n::EN, || {
            env.store()
                .read(|r| account(r, steve_modules::testkit::WS, &con))
                .expect("account")
        });
        assert_eq!(en.0, "Feishu");
        let zh = steve_i18n::with(steve_i18n::ZH_CN, || {
            env.store()
                .read(|r| account(r, steve_modules::testkit::WS, &con))
                .expect("account")
        });
        assert_eq!(zh.0, "飞书");
    }
}
