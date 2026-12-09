//! Digest attention candidate provider (`asked_me`) and deterministic reply completion (`#1207`).

use steve_modules::ApiResult;
use steve_modules::item_sources::{ItemSourceProvider, SourceIntakeState, SourceOptionResult};
use steve_store::digest::Todos;
use steve_store::{ChannelSources, Connections, MailSources, Read, Result, W};
use steve_types::{AttentionSpec, CandidateType, SourceDecisionOption, SourceRef, UpstreamState};

use crate::conv::ConvRef;

/// Declared candidate type id for explicit questions/requests directed to the workspace owner
/// extracted from channel/mail conversations.
pub const DIGEST_ASKED_ME_TYPE: &str = "asked_me";

/// Closed label persisted when an `asked_me` to-do closes automatically on the owner's reply.
pub const DIGEST_REPLIED_CLOSED_LABEL: &str = "replied";

/// Declares the digest module's [`AttentionSpec`] so Settings switches and 14-day act-rate
/// reviews are generated without any platform-specific branches in core.
pub struct DigestAttentionProvider;

impl ItemSourceProvider for DigestAttentionProvider {
    fn id(&self) -> &'static str {
        "digest"
    }

    fn supports(&self, source: &SourceRef) -> bool {
        matches!(source, SourceRef::FlowSource { source, .. } if source == "digest")
    }

    fn intake_mode(
        &self,
        _w: &mut W<'_>,
        _ws: &str,
        _source: &SourceRef,
    ) -> ApiResult<SourceIntakeState> {
        Ok(SourceIntakeState::Propose)
    }

    fn proposal_options(
        &self,
        _w: &mut W<'_>,
        _ws: &str,
        _source: &SourceRef,
    ) -> ApiResult<Vec<SourceDecisionOption>> {
        Ok(Vec::new())
    }

    fn apply_option(
        &self,
        _w: &mut W<'_>,
        _ws: &str,
        _actor: &str,
        _source: &SourceRef,
        _option_id: &str,
        _now: i64,
    ) -> ApiResult<SourceOptionResult> {
        Ok(SourceOptionResult::default())
    }

    fn attention_spec(&self) -> Option<AttentionSpec> {
        Some(AttentionSpec {
            source_id: "digest".to_owned(),
            source_label: "Digest".to_owned(),
            candidate_types: vec![CandidateType {
                id: DIGEST_ASKED_ME_TYPE.to_owned(),
                label: "Asked me".to_owned(),
                description: Some(
                    "Direct requests or questions addressed to you in conversations; closes automatically when you reply.".to_owned(),
                ),
                default_enabled: true,
            }],
            supports_state_sync: true,
            supports_complete_upstream: false,
        })
    }
}

/// Builds a typed [`SourceRef`] from a digest [`ConvRef`] deterministically using stored space or
/// mail-thread metadata.
pub fn conv_source_ref(
    c: &mut impl Read,
    ws: &str,
    conv: &ConvRef,
    sender_id: Option<String>,
) -> Result<SourceRef> {
    match conv.kind.as_str() {
        "space" => {
            let space = ChannelSources(c).space(ws, &conv.id)?;
            let conn = space
                .as_ref()
                .and_then(|s| s.connection.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "digest".to_owned());
            let adapter = if let Some(s) = space.as_ref() {
                let a = Connections(c).adapter(s.connection.as_deref())?;
                if a.trim().is_empty() {
                    "channel".to_owned()
                } else {
                    a
                }
            } else {
                "channel".to_owned()
            };
            Ok(SourceRef::ChannelSpace {
                connection_id: conn,
                adapter,
                space_id: conv.id.clone(),
                thread_id: None,
                sender_id,
            })
        }
        "mail_thread" => {
            let thread = MailSources(c).thread(ws, &conv.id)?;
            let conn = thread
                .as_ref()
                .and_then(|t| t.connection.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "digest".to_owned());
            let adapter = if let Some(t) = thread.as_ref() {
                let a = Connections(c).adapter(t.connection.as_deref())?;
                if a.trim().is_empty() {
                    "mail".to_owned()
                } else {
                    a
                }
            } else {
                "mail".to_owned()
            };
            Ok(SourceRef::MailFolder {
                connection_id: conn,
                adapter,
                folder_ext_id: "inbox".to_owned(),
                thread_id: Some(conv.id.clone()),
                sender_addr: sender_id,
            })
        }
        _ => Ok(SourceRef::FlowSource {
            connection_id: None,
            source: "digest".to_owned(),
            scope_ext_id: Some(conv.key()),
        }),
    }
}

/// Deterministically closes open, non-detached `asked_me` inferred to-dos in `conv` when the
/// workspace owner sends a reply at `reply_at`. Returns the closed to-do ids.
pub fn complete_asked_me_on_owner_reply(
    w: &mut W<'_>,
    ws: &str,
    owner: &str,
    conv: &ConvRef,
    reply_at: i64,
    now: i64,
) -> Result<Vec<String>> {
    let key = conv.key();
    let open = Todos(w).open_asked_me_for_conv(ws, owner, &key)?;
    let mut closed = Vec::new();
    for td in open {
        let msg_ids: Vec<String> = Todos(w)
            .sources(&td.id)?
            .into_iter()
            .filter_map(|(c, mid)| (c == key).then_some(mid))
            .collect();
        let source_at = if msg_ids.is_empty() {
            td.created
        } else {
            crate::conv::by_ids(w, ws, conv, &msg_ids)?
                .into_iter()
                .map(|m| m.at)
                .max()
                .unwrap_or(td.created)
        };
        if source_at > reply_at {
            continue;
        }
        let conn = td
            .source_connection
            .as_deref()
            .or_else(|| td.origin.source_ref().map(SourceRef::connection_key))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("digest");
        let writer = format!("source:{conn}");
        if Todos(w).close_from_upstream(
            ws,
            &td.id,
            "done",
            &writer,
            UpstreamState::Done,
            Some(DIGEST_REPLIED_CLOSED_LABEL),
            now,
        )? {
            crate::emit(w, ws, &td.id);
            metrics::counter!("steve_attention_upstream_sync_total", "state" => "done")
                .increment(1);
            metrics::counter!("steve_todo_closed_total", "by" => "source", "state" => "done")
                .increment(1);
            closed.push(td.id);
        }
    }
    Ok(closed)
}
