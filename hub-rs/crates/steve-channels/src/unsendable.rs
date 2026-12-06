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
                let now = self.now();
                self.store().write(|w| -> ChannelResult<()> {
                    settings::clear_unsendable(w, ws, conn)?;
                    steve_store::notify::close_cause_in(
                        w,
                        ws,
                        steve_store::notify::NoticeCause::TriggerUnsendable {
                            connection_id: conn,
                        },
                        steve_store::notify::NoticeCloseReason::Recovered,
                        now,
                    )?;
                    Ok(())
                })?;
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
                    steve_store::notify::post_coded_in(
                        w,
                        ws,
                        NOTICE_KIND,
                        steve_store::notify::NoticeClass::itemless_fail(
                            steve_store::notify::NoticeCause::TriggerUnsendable {
                                connection_id: conn,
                            },
                        ),
                        &text,
                        "hub.notice.trigger_unsendable",
                        &params,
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

    #[test]
    fn unsendable_notice_closes_with_recovered_when_send_succeeds() {
        use std::sync::Arc;
        use steve_flow::testkit::FakeCore;
        use steve_flow::{FlowSetup, LinearExecutor};
        use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
        use steve_modules::testkit::{ME, TestEnv, WS, caller};
        use steve_modules::vault::Vault;
        use steve_modules::vault::keystore::FileKeyStore;

        let core = Arc::new(FakeCore::default());
        let flow_setup = FlowSetup::new(core);
        let env = TestEnv::new(|r| {
            flow_setup.register(r);
            connections::register(r);
        });
        let keys = tempfile::tempdir().unwrap();
        let vault = Vault::new(
            env.store().clone(),
            Arc::new(FileKeyStore::open(keys.path()).unwrap()),
        );
        let fake = Arc::new(crate::fake::channel::FakeChannel::new());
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
            .build();

        let caller_me = caller(WS, ME);
        let (conn1, _) =
            crate::fake::channel::FakeChannel::seed_connection(env.store(), &caller_me, Some("a1"))
                .expect("conn1");
        let (conn2, _) =
            crate::fake::channel::FakeChannel::seed_connection(env.store(), &caller_me, Some("a2"))
                .expect("conn2");

        ch.after_trigger_send(
            WS,
            &conn1,
            &Delivered::Failed {
                message_id: "cm_1".into(),
                decision_id: "dec_1".into(),
            },
        );
        ch.after_trigger_send(
            WS,
            &conn2,
            &Delivered::Failed {
                message_id: "cm_2".into(),
                decision_id: "dec_2".into(),
            },
        );

        let notice_for = |conn: &str| {
            let key = steve_store::notify::NoticeCause::TriggerUnsendable {
                connection_id: conn,
            }
            .causal_key();
            env.store()
                .read(|r| steve_store::thread::list_notices(r, WS, 20))
                .unwrap()
                .into_iter()
                .find(|n| n.causal_key.as_deref() == Some(key.as_str()))
                .expect("unsendable notice")
        };

        let n1_before = notice_for(&conn1);
        assert_eq!(n1_before.level, "fail");
        assert_eq!(
            n1_before.code.as_deref(),
            Some("hub.notice.trigger_unsendable")
        );
        assert_eq!(n1_before.closed_at, None);
        assert_eq!(notice_for(&conn2).closed_at, None);

        // Sending a message through conn1 closes ONLY conn1's notice with `closed_by = "recovered"`.
        ch.after_trigger_send(
            WS,
            &conn1,
            &Delivered::Sent {
                message_id: "cm_ok_1".into(),
            },
        );

        let n1_after = notice_for(&conn1);
        assert!(n1_after.closed_at.is_some());
        assert_eq!(n1_after.closed_by.as_deref(), Some("recovered"));
        assert!(
            !env.store()
                .read(|r| settings::unsendable_reported(r, WS, &conn1))
                .unwrap()
        );
        assert_eq!(notice_for(&conn2).closed_at, None);
    }
}
