//! The storage operations for a confirmed channel cleanup.

use sea_query::{Expr, ExprTrait, Query, SelectStatement};
use steve_types::WorkEvent;

use crate::contract::Q;
use crate::{Result, W};

pub fn purge_text(w: &mut W<'_>, messages: &[String], now: i64) -> Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let keys = w.db().dialect().text_array(messages)?;
    w.exec(
        Query::update()
            .table("chan_messages")
            .value("text", Option::<String>::None)
            .value("attachments", "[]")
            .value("purged", now)
            .and_where(Expr::col("id").in_subquery(keys.clone())),
    )?;
    // Keep the fingerprint and routing receipt, while clearing the duplicate body in the intent.
    w.exec(
        Query::update()
            .table("output_deliveries")
            .value(
                "intent",
                Expr::cust_with_expr("json_set(?, '$.content', json('{}'))", Expr::col("intent")),
            )
            .and_where(Expr::col("message_id").in_subquery(keys.clone())),
    )?;
    w.exec(
        Query::update()
            .table("ext_events")
            .value("payload", Option::<String>::None)
            .value("payload_purged", now)
            .and_where(Expr::col("message_id").is_not_null())
            .and_where(Expr::col("message_id").in_subquery(keys))
            .and_where(Expr::col("payload").is_not_null()),
    )?;
    Ok(())
}

pub struct Deletion<'a> {
    pub workspace: &'a str,
    pub decisions: &'a [String],
    pub spaces: &'a [String],
    pub messages: &'a [String],
    pub parties: &'a [String],
    pub accounts: &'a [String],
    pub messages_to_purge: &'a [String],
}

fn remove_rows(
    w: &mut W<'_>,
    table: &'static str,
    column: &'static str,
    ids: &SelectStatement,
) -> Result<()> {
    w.exec(
        Query::delete()
            .from_table(table)
            .and_where(Expr::col(column).in_subquery(ids.clone())),
    )?;
    Ok(())
}

fn retire_decisions(w: &mut W<'_>, workspace: &str, decisions: &[String]) -> Result<()> {
    if decisions.is_empty() {
        return Ok(());
    }
    let ids = w.db().dialect().text_array(decisions)?;
    for table in ["chan_messages", "ext_events"] {
        w.exec(
            Query::update()
                .table(table)
                .value("decision_id", None::<String>)
                .and_where(Expr::col("decision_id").is_not_null())
                .and_where(Expr::col("decision_id").in_subquery(ids.clone())),
        )?;
    }
    remove_rows(w, "decisions", "id", &ids)?;
    for id in decisions {
        w.emit(WorkEvent::Decision {
            id: id.as_str().into(),
            item_id: Some(None),
            ws: workspace.into(),
        });
    }
    Ok(())
}

fn detach_signals_by_column(
    w: &mut W<'_>,
    column: &'static str,
    ids: &SelectStatement,
    now: i64,
) -> Result<()> {
    let referenced = |table| {
        Expr::exists(
            Query::select()
                .column(("x", "event_id"))
                .from_as(table, "x")
                .and_where(Expr::col(("x", "event_id")).is_not_null())
                .and_where(Expr::col(("x", "event_id")).eq(Expr::col(("ext_events", "id"))))
                .take(),
        )
    };
    w.exec(
        Query::delete()
            .from_table("ext_events")
            .and_where(Expr::col(column).is_not_null())
            .and_where(Expr::col(column).in_subquery(ids.clone()))
            .and_where(Expr::col("work_item_id").is_null())
            .and_where(Expr::col("decision_id").is_null())
            .and_where(referenced("flow_runs").not())
            .and_where(referenced("digest_entries").not())
            .and_where(referenced("signal_corrections").not()),
    )?;
    w.exec(
        Query::update()
            .table("ext_events")
            .value("payload", None::<String>)
            .value("payload_purged", now)
            .value("message_id", None::<String>)
            .value("space_id", None::<String>)
            .and_where(Expr::col(column).is_not_null())
            .and_where(Expr::col(column).in_subquery(ids.clone())),
    )?;
    Ok(())
}

fn detach_signals(
    w: &mut W<'_>,
    spaces: Option<&SelectStatement>,
    msgs: Option<&SelectStatement>,
    now: i64,
) -> Result<()> {
    if let Some(msgs) = msgs {
        detach_signals_by_column(w, "message_id", msgs, now)?;
    }
    if let Some(spaces) = spaces {
        detach_signals_by_column(w, "space_id", spaces, now)?;
    }
    Ok(())
}

fn remove_deliveries(
    w: &mut W<'_>,
    spaces: Option<&SelectStatement>,
    msgs: Option<&SelectStatement>,
) -> Result<()> {
    if let Some(msgs) = msgs {
        remove_rows(w, "output_deliveries", "message_id", msgs)?;
        w.exec(
            Query::update()
                .table("output_deliveries")
                .value("reply_message_id", None::<String>)
                .and_where(Expr::col("reply_message_id").is_not_null())
                .and_where(Expr::col("reply_message_id").in_subquery(msgs.clone())),
        )?;
    }
    if let Some(spaces) = spaces {
        remove_rows(w, "output_deliveries", "space_id", spaces)?;
        for column in ["manual_space_id", "learned_space_id"] {
            w.exec(
                Query::update()
                    .table("output_channel_preferences")
                    .value(column, None::<String>)
                    .and_where(Expr::col(column).is_not_null())
                    .and_where(Expr::col(column).in_subquery(spaces.clone())),
            )?;
        }
    }
    Ok(())
}

fn untag(w: &mut W<'_>, workspace: &str, kind: &str, ids: &SelectStatement) -> Result<()> {
    w.exec(
        Query::delete()
            .from_table("entity_tags")
            .and_where(Expr::col("workspace_id").eq(workspace))
            .and_where(Expr::col("object_type").eq(kind))
            .and_where(Expr::col("object_id").in_subquery(ids.clone())),
    )?;
    Ok(())
}

fn remove_contacts(
    w: &mut W<'_>,
    workspace: &str,
    parties: Option<&SelectStatement>,
    accounts: Option<&SelectStatement>,
) -> Result<()> {
    if let Some(parties) = parties {
        remove_rows(w, "output_channel_preferences", "party_id", parties)?;
    }
    if let Some(accounts) = accounts {
        remove_rows(w, "space_members", "account_id", accounts)?;
        remove_rows(w, "account_handles", "account_id", accounts)?;
        w.exec(
            Query::update()
                .table("chan_messages")
                .value("sender_account_id", None::<String>)
                .and_where(Expr::col("sender_account_id").is_not_null())
                .and_where(Expr::col("sender_account_id").in_subquery(accounts.clone())),
        )?;
        remove_rows(w, "accounts", "id", accounts)?;
    }
    if let Some(parties) = parties {
        for (type_col, id_col) in [("subject_type", "subject_id"), ("object_type", "object_id")] {
            w.exec(
                Query::delete()
                    .from_table("links")
                    .and_where(Expr::col("workspace_id").eq(workspace))
                    .and_where(Expr::col(type_col).eq("party"))
                    .and_where(Expr::col(id_col).in_subquery(parties.clone())),
            )?;
        }
        untag(w, workspace, "party", parties)?;
        remove_rows(w, "parties", "id", parties)?;
    }
    Ok(())
}

pub fn delete(w: &mut W<'_>, plan: Deletion<'_>, now: i64) -> Result<()> {
    let dialect = w.db().dialect();
    let spaces = (!plan.spaces.is_empty())
        .then(|| dialect.text_array(plan.spaces))
        .transpose()?;
    let messages = (!plan.messages.is_empty())
        .then(|| dialect.text_array(plan.messages))
        .transpose()?;
    let parties = (!plan.parties.is_empty())
        .then(|| dialect.text_array(plan.parties))
        .transpose()?;
    let accounts = (!plan.accounts.is_empty())
        .then(|| dialect.text_array(plan.accounts))
        .transpose()?;

    retire_decisions(w, plan.workspace, plan.decisions)?;
    detach_signals(w, spaces.as_ref(), messages.as_ref(), now)?;
    if let Some(ref msgs) = messages {
        for table in ["reply_basis", "chan_reactions"] {
            remove_rows(w, table, "message_id", msgs)?;
        }
        for (table, col) in [
            ("thread_submit_keys", "message_id"),
            ("thread_reply_receipts", "origin_message_id"),
            ("thread_reply_tasks", "origin_message_id"),
            ("thread_delivery_refs", "origin_message_id"),
        ] {
            remove_rows(w, table, col, msgs)?;
        }
    }
    remove_deliveries(w, spaces.as_ref(), messages.as_ref())?;
    crate::contract::channel_messages::retention::remove(w, plan.messages)?;
    if let Some(ref sp) = spaces {
        for table in [
            "space_members",
            "space_settings",
            "persona_bindings",
            "space_prefs",
            "space_identities",
        ] {
            remove_rows(w, table, "space_id", sp)?;
        }
        untag(w, plan.workspace, "space", sp)?;
        let digest_convs: Vec<String> = plan
            .spaces
            .iter()
            .map(|id| format!("space:{id}"))
            .collect();
        let convs = dialect.text_array(&digest_convs)?;
        w.exec(
            Query::delete()
                .from_table("digest_cursors")
                .and_where(Expr::col("workspace_id").eq(plan.workspace))
                .and_where(Expr::col("conv").in_subquery(convs)),
        )?;
        remove_rows(w, "spaces", "id", sp)?;
    }
    remove_contacts(w, plan.workspace, parties.as_ref(), accounts.as_ref())?;
    purge_text(w, plan.messages_to_purge, now)?;
    Ok(())
}

pub mod selection;
