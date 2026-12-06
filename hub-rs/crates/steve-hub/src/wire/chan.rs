//! The two channel-message routes the channel crate has the service for but no router:
//! `POST /chan-messages/:id/recall` (C6) and `GET /chan-messages/:id/basis` (C5), relative to `/api`
//! behind the `Caller` layer. A message of a space the caller can't see is `404 没有这个消息`.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use steve_channels::{Channels, Outbox};
use steve_modules::{ApiError, ApiResult, Caller, Modules};

pub fn routes(ch: Channels, outbox: Arc<Outbox>, core: steve_core::Core) -> Router<Modules> {
    Router::new()
        .route(
            "/me/notification-policy",
            get(notification_policy).put(set_notification_policy),
        )
        .route("/me/notification-targets", get(notification_targets))
        .route("/me/notifications", get(personal_notifications))
        .route("/me/notifications/{id}/seen", post(notification_seen))
        .route("/deliveries", post(submit_delivery))
        .route("/deliveries/{id}", get(delivery))
        .route(
            "/people/{party}/output-preference",
            patch(output_preference),
        )
        .route("/chan-messages/{id}/recall", post(recall))
        .route("/chan-messages/{id}/basis", get(basis))
        .route("/chan-messages/{id}/draft-skipped", post(draft_skipped))
        .route("/conversations", get(conversations))
        .route("/conversations/channels", get(conversation_channels))
        .route(
            "/conversations/{space}/preferences",
            patch(conversation_preferences),
        )
        .route(
            "/conversations/{space}/messages",
            get(conversation_messages),
        )
        .route("/conversations/{space}/record", get(conversation_record))
        .route("/conversations/{space}/read", post(conversation_read))
        .route("/conversations/{space}/stop", post(conversation_stop))
        .layer(Extension(core))
        .layer(Extension(outbox))
        .layer(Extension(ch))
}

/// The message exists in the caller's workspace and its space is visible to them.
fn visible(ch: &Channels, who: &Caller, id: &str) -> ApiResult<()> {
    let viewer = ch.modules().viewer(who)?;
    ch.store().read(|r| {
        let space = steve_store::ChannelSources(r)
            .message_space(&who.ws, id)?
            .ok_or_else(|| ApiError::not_found("message"))?;
        steve_channels::spaces::checked_space(r, &viewer, &space)
            .map_err(|_| ApiError::not_found("message"))?;
        Ok(())
    })
}

async fn recall(
    Extension(ch): Extension<Channels>,
    Extension(outbox): Extension<Arc<Outbox>>,
    who: Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let (c2, w2, i2) = (ch.clone(), who.clone(), id.clone());
    ch.modules()
        .blocking(move |_| visible(&c2, &w2, &i2))
        .await?;
    outbox.recall(&ch, &who.ws, &who.me, &id).await?;
    Ok(Json(json!({"ok": true})))
}

async fn basis(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let c2 = ch.clone();
    ch.modules()
        .blocking(move |_| {
            let b = c2.store().read(|r| {
                visible(&c2, &who, &id)?;
                steve_channels::basis::of_message(r, &who.ws, &id)
            })?;
            Ok(Json(serde_json::to_value(b).map_err(ApiError::from)?))
        })
        .await
}

async fn draft_skipped(
    Extension(ch): Extension<Channels>,
    Extension(outbox): Extension<Arc<Outbox>>,
    who: Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let d = outbox.draft_from_skip(&ch, &who, &id).await?;
    Ok(Json(json!({
        "message_id": d.message_id(),
        "decision_id": d.decision_id(),
        "status": match d {
            steve_channels::Delivered::Drafted { .. } => "draft",
            steve_channels::Delivered::Sent { .. } => "sent",
            steve_channels::Delivered::Failed { .. } => "failed",
            steve_channels::Delivered::Blocked { .. } => "blocked",
            steve_channels::Delivered::Queued { .. } => "pending",
            steve_channels::Delivered::Skipped(_) => "skipped",
        },
    })))
}

/// steve-core's thread as the channel module's conversation port (channels §2.12).
pub struct CoreThread(pub steve_core::Core);

impl steve_channels::conversations::Thread for CoreThread {
    fn say(
        &self,
        ws: &str,
        turn: steve_channels::conversations::Turn,
    ) -> Result<steve_channels::conversations::SayReceipt, String> {
        let conv = steve_core::thread::Conv {
            space: turn.space,
            research: turn.research,
            items: turn.items,
            owner_only: turn.owner_only,
            start: turn.start,
            hands_on: turn.hands_on,
        };
        let receipt = self
            .0
            .say_in_as(
                ws,
                conv,
                &turn.text,
                &turn.meta,
                turn.user.as_deref(),
                turn.dedup_in_flight,
            )
            .map_err(|e| e.to_string())?;
        Ok(steve_channels::conversations::SayReceipt {
            message_id: receipt.message_id,
            duplicate: receipt.duplicate,
            in_flight_duplicate: receipt.in_flight_duplicate,
        })
    }

    fn stop_space(&self, ws: &str, space: &str) -> Result<bool, String> {
        self.0
            .stop_space(ws, space, None)
            .map(|outcome| outcome.stopped())
            .map_err(|e| e.to_string())
    }

    fn resolve_decision(
        &self,
        ws: &str,
        actor_user_id: &str,
        decision_id: &str,
        choice: &str,
        text: &str,
    ) -> Result<(), String> {
        let caller = steve_modules::Caller {
            ws: ws.to_owned(),
            me: actor_user_id.to_owned(),
        };
        self.0
            .decision_command(
                &caller,
                decision_id,
                None,
                steve_core::DecisionCommand::Resolve {
                    choice: choice.to_owned(),
                    text: text.to_owned(),
                },
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn dismiss_decision(
        &self,
        ws: &str,
        actor_user_id: &str,
        decision_id: &str,
    ) -> Result<(), String> {
        let caller = steve_modules::Caller {
            ws: ws.to_owned(),
            me: actor_user_id.to_owned(),
        };
        self.0
            .decision_command(
                &caller,
                decision_id,
                None,
                steve_core::DecisionCommand::Dismiss,
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// The channel module as the owner of steve-core's guest conversations.
pub struct ChanConvHost(pub steve_channels::WeakChannels);

fn guest_answer_of(
    reply: steve_channels::conversations::ConvReply,
) -> steve_core::thread::GuestAnswer {
    let outcome = reply.outcome.code();
    let mut parts = vec![format!("outcome={outcome}")];
    if reply.hits > 0 {
        parts.push(format!("hits={}", reply.hits));
    }
    if reply.anchors > 0 {
        parts.push(format!("anchors={}", reply.anchors));
    }
    if let Some(ref model) = reply.model {
        parts.push(format!("model={model}"));
    }
    let brief = parts.join(" ");
    let step = steve_core::thread::GuestStep {
        name: "channel_compose".into(),
        kind: steve_core::thread::GuestStepKind::Think,
        brief: brief.clone(),
        description: brief,
        ok: true,
        error: None,
        ms: reply.ms,
        result: Some(steve_core::thread::GuestStepResult::ChannelCompose {
            outcome: outcome.into(),
            model: reply.model.clone(),
            hits: reply.hits,
            anchors: reply.anchors,
        }),
    };
    steve_core::thread::GuestAnswer {
        text: reply.text,
        model: reply.model,
        thought: (!reply.why.trim().is_empty()).then_some(reply.why),
        steps: vec![step],
    }
}

#[async_trait::async_trait]
impl steve_core::thread::ConvHost for ChanConvHost {
    async fn answer(
        &self,
        ws: &str,
        _space: &str,
        origin: &str,
    ) -> Result<steve_core::thread::GuestAnswer, steve_modules::gateway::GatewayError> {
        let ch = self
            .0
            .upgrade()
            .ok_or_else(|| steve_i18n::t!("hub.chan.stopped"))?;
        ch.conv_reply(ws, origin, None).await.map(guest_answer_of)
    }

    fn research_context(&self, ws: &str, space: &str, origin: &str) -> String {
        self.0
            .upgrade()
            .map(|ch| ch.conv_research_context(ws, space, origin))
            .unwrap_or_default()
    }

    fn space_only_research(&self, ws: &str, _space: &str, origin: &str) -> bool {
        self.0
            .upgrade()
            .and_then(|ch| ch.conv_is_space_only_research(ws, origin).ok())
            .unwrap_or(true)
    }

    fn skip_workspace_context(&self, ws: &str, _space: &str, origin: &str) -> bool {
        self.0
            .upgrade()
            .and_then(|ch| ch.conv_skip_workspace_context(ws, origin).ok())
            .unwrap_or(true)
    }

    fn command_tool_steps(
        &self,
        ws: &str,
        _space: &str,
        origin: &str,
        run_id: &str,
    ) -> Vec<steve_core::thread::GuestStep> {
        let Some(ch) = self.0.upgrade() else {
            return Vec::new();
        };
        let Ok(audit) = ch.conv_command_tool_audit(ws, origin, run_id) else {
            return Vec::new();
        };
        audit
            .into_iter()
            .filter(|entry| {
                entry.via_registry || matches!(entry.boundary.as_str(), "external" | "unknown")
            })
            .map(|entry| {
                let kind = if entry.source == "search" {
                    steve_core::thread::GuestStepKind::Search
                } else {
                    steve_core::thread::GuestStepKind::Read
                };
                let brief = format!(
                    "boundary={} source={} outcome={}",
                    entry.boundary, entry.source, entry.outcome
                );
                steve_core::thread::GuestStep {
                    name: entry.tool.clone(),
                    kind,
                    brief: brief.clone(),
                    description: brief,
                    ok: entry.outcome == "ok",
                    error: None,
                    ms: entry.ms.max(0),
                    result: Some(steve_core::thread::GuestStepResult::CommandTool {
                        tool: entry.tool,
                        source: entry.source,
                        boundary: entry.boundary,
                        outcome: entry.outcome,
                    }),
                }
            })
            .collect()
    }

    async fn research_answer(
        &self,
        ws: &str,
        _space: &str,
        origin: &str,
        text: &str,
    ) -> Result<steve_core::thread::GuestAnswer, String> {
        let ch = self
            .0
            .upgrade()
            .ok_or_else(|| steve_i18n::t!("hub.chan.stopped"))?;
        ch.conv_reply(ws, origin, Some(text.to_string()))
            .await
            .map(guest_answer_of)
            .map_err(|e| e.to_string())
    }

    fn said(&self, ws: &str, space: &str, id: &str) {
        if let Some(ch) = self.0.upgrade() {
            ch.conv_said(ws, space, id);
        }
    }
}

/// `GET /conversations`: the IM conversations of the caller's workspace (spaces they can see),
/// newest first, with their badge (provider, space, group or DM).
async fn conversations(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Query(query): Query<steve_channels::conversations::ListQuery>,
) -> ApiResult<Json<Value>> {
    let c2 = ch.clone();
    ch.modules()
        .blocking(move |_| {
            let viewer = c2.modules().viewer(&who)?;
            let list = steve_channels::conversations::list_page(
                c2.store(),
                &who.ws,
                &viewer,
                &query,
                c2.now(),
            )?;
            Ok(Json(serde_json::to_value(list).map_err(ApiError::from)?))
        })
        .await
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationPreferences {
    closed: bool,
}

async fn conversation_preferences(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Path(space): Path<String>,
    Json(body): Json<ConversationPreferences>,
) -> ApiResult<Json<Value>> {
    let c2 = ch.clone();
    ch.modules()
        .blocking(move |_| {
            let viewer = c2.modules().viewer(&who)?;
            c2.store().write(|tx| {
                steve_channels::conversations::set_closed(tx, &who.ws, &viewer, &space, body.closed)
            })?;
            Ok(Json(
                json!({"ok": true, "space": space, "closed": body.closed}),
            ))
        })
        .await
}

/// `GET /conversations/:space/messages`: one IM conversation (`chan:<space>`), oldest first, each
/// inbound turn with the reaction state of its chat message (`reaction`).
async fn conversation_messages(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Path(space): Path<String>,
) -> ApiResult<Json<Value>> {
    let c2 = ch.clone();
    ch.modules()
        .blocking(move |_| {
            let viewer = c2.modules().viewer(&who)?;
            let v = steve_channels::conversations::messages_of(&c2, &who.ws, &viewer, &space)?;
            Ok(Json(v))
        })
        .await
}

/// `GET /conversations/channels`: the channel switcher of 对话, the channel accounts the caller sees
/// with how many of their conversations have new messages.
async fn conversation_channels(
    Extension(ch): Extension<Channels>,
    who: Caller,
) -> ApiResult<Json<Value>> {
    let c2 = ch.clone();
    ch.modules()
        .blocking(move |_| {
            let viewer = c2.modules().viewer(&who)?;
            let list = steve_channels::conv_record::channels(&c2, c2.store(), &viewer, c2.now())?;
            Ok(Json(json!({ "channels": list })))
        })
        .await
}

/// `GET /conversations/:space/record`: the space's channel messages with what Steve did with each,
/// a page at a time (`before`, `before_id`, `limit`), oldest first.
async fn conversation_record(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Path(space): Path<String>,
    Query(query): Query<steve_channels::conv_record::RecordQuery>,
) -> ApiResult<Json<Value>> {
    query.validate_remote()?;
    let viewer = ch.modules().viewer(&who)?;
    if query.is_initial_open()
        && let Some(space_id) = steve_channels::conversations::space_of_conv(&space)
    {
        let _ = ch.sync_space_if_stale(&viewer, space_id).await;
    }

    let c2 = ch.clone();
    let v2 = viewer.clone();
    let ws2 = who.ws.clone();
    let space2 = space.clone();
    let q2 = query.clone();
    let mut local = ch
        .modules()
        .blocking(move |_| {
            steve_channels::conv_record::record_local(c2.store(), &ws2, &v2, &space2, &q2)
        })
        .await?;

    if !local.is_backward_page || local.has_more {
        let meta = steve_channels::history_paging::RemoteHistoryMeta::idle(None);
        steve_channels::history_paging::attach_remote_meta(&mut local.body, &meta);
        return Ok(Json(local.body));
    }

    if query.wants_remote() && (local.record_count == 0 || query.remote_before.is_some()) {
        let now_ms = ch.now();
        let page_token = query.trimmed_remote_page_token();
        let server_ceiling_ms = local
            .oldest_local_ms
            .or(query.before)
            .unwrap_or(now_ms)
            .min(now_ms);
        let requested_before_ms = query
            .remote_before
            .or(query.before)
            .unwrap_or(server_ceiling_ms);
        let before_ms = if page_token.is_none() {
            requested_before_ms.min(server_ceiling_ms)
        } else {
            requested_before_ms.min(now_ms)
        };
        let cursor = steve_channels::history_paging::RemoteBeforeCursor {
            before_ms,
            page_token,
        };
        let meta = ch
            .older_history_fetch(&viewer, &local.space_id, cursor, local.limit)
            .await?;
        let c3 = ch.clone();
        let v3 = viewer.clone();
        let ws3 = who.ws.clone();
        let space3 = space.clone();
        let mut refreshed = ch
            .modules()
            .blocking(move |_| {
                steve_channels::conv_record::record_local(c3.store(), &ws3, &v3, &space3, &query)
            })
            .await?;
        let attached = if refreshed.has_more {
            steve_channels::history_paging::RemoteHistoryMeta::idle(None)
        } else {
            meta
        };
        steve_channels::history_paging::attach_remote_meta(&mut refreshed.body, &attached);
        return Ok(Json(refreshed.body));
    }

    let meta = ch
        .older_history_probe(
            &viewer,
            &local.space_id,
            local.oldest_local_ms.or(query.before),
        )
        .await?;
    steve_channels::history_paging::attach_remote_meta(&mut local.body, &meta);
    Ok(Json(local.body))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationRead {
    /// the newest message time the caller was shown
    at: i64,
}

/// `POST /conversations/:space/read`: the caller's read marker of the conversation moves to `at`.
async fn conversation_read(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Path(space): Path<String>,
    Json(body): Json<ConversationRead>,
) -> ApiResult<Json<Value>> {
    let c2 = ch.clone();
    ch.modules()
        .blocking(move |_| {
            let viewer = c2.modules().viewer(&who)?;
            let now = c2.now();
            c2.store().write(|tx| {
                steve_channels::conv_record::mark_read(tx, &who.ws, &viewer, &space, body.at, now)
            })?;
            Ok(Json(json!({"ok": true})))
        })
        .await
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationStop {
    #[serde(default)]
    turn: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
}

/// `POST /conversations/:space/stop`: cancels an active or queued reply in a channel conversation
/// (`chan:<space>`), cancels any open `channel.v2` Bot live turns in that space, and clears any
/// orphaned processing reaction when no thread task remains.
async fn conversation_stop(
    Extension(ch): Extension<Channels>,
    Extension(core): Extension<steve_core::Core>,
    who: Caller,
    Path(space): Path<String>,
    bytes: Bytes,
) -> ApiResult<Json<Value>> {
    let body: ConversationStop = if bytes.is_empty() {
        ConversationStop::default()
    } else {
        serde_json::from_slice(&bytes).map_err(|_| ApiError::invalid("body"))?
    };
    let turn = body
        .turn
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let message_id = body
        .message_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let (c2, core2, ws, ws_clear, space2, space_retry, turn2, mid2) = (
        ch.clone(),
        core.clone(),
        who.ws.clone(),
        who.ws.clone(),
        space.clone(),
        space.clone(),
        turn.clone(),
        message_id.clone(),
    );
    let (auth, outcome) = ch
        .modules()
        .blocking(
            move |_| -> ApiResult<(
                steve_channels::conversations::AuthorizedStop,
                steve_core::thread::StopSpaceOutcome,
            )> {
                let viewer = c2.modules().viewer(&who)?;
                let auth = c2.store().read(|r| {
                    steve_channels::conversations::authorize_stop(
                        r,
                        &ws,
                        &viewer,
                        &space2,
                        turn2.as_deref(),
                        mid2.as_deref(),
                    )
                })?;
                let outcome = if auth.reaction_only {
                    steve_core::thread::StopSpaceOutcome::Idle
                } else {
                    core2
                        .stop_space(&ws, &space2, auth.target_turn.as_deref())
                        .map_err(|e| ApiError::Internal(e.to_string()))?
                };
                Ok((auth, outcome))
            },
        )
        .await?;

    let (stopped, outcome_label) = match outcome {
        steve_core::thread::StopSpaceOutcome::CancellingActive => (true, "cancelling_active"),
        steve_core::thread::StopSpaceOutcome::StoppedQueued => (true, "stopped_queued"),
        steve_core::thread::StopSpaceOutcome::Idle => {
            // Close the `react_ack -> converse/responder` handoff window: signal cancellation to
            // any matching in-flight handoff, wait on its enqueue barrier so any committed
            // `thread.say` is visible, and re-run `stop_space` before falling back to reaction cleanup.
            let cancelled = ch.cancel_in_flight_handoffs(
                &ws_clear,
                &auth.space_id,
                auth.resolved_message_id.as_deref(),
            );
            if !cancelled.is_empty() {
                for h in &cancelled {
                    h.wait_handoff_barrier().await;
                }
                let (c3, core3, ws3, mid3, turn3) = (
                    ch.clone(),
                    core.clone(),
                    ws_clear.clone(),
                    auth.resolved_message_id.clone(),
                    auth.target_turn.clone(),
                );
                let retry_outcome = ch
                    .modules()
                    .blocking(
                        move |_| -> ApiResult<steve_core::thread::StopSpaceOutcome> {
                            let target = if let Some(t) = turn3 {
                                Some(t)
                            } else if let Some(ref mid) = mid3 {
                                match c3.store().read(|r| {
                                steve_store::channel_message_repo::records::first_turn_for_message(
                                    r, &ws3, mid,
                                )
                            })? {
                                Some((tid, tspace)) if tspace == space_retry => Some(tid),
                                _ => None,
                            }
                            } else {
                                None
                            };
                            if mid3.is_some() && target.is_none() {
                                return Ok(steve_core::thread::StopSpaceOutcome::Idle);
                            }
                            core3
                                .stop_space(&ws3, &space_retry, target.as_deref())
                                .map_err(|e| ApiError::Internal(e.to_string()))
                        },
                    )
                    .await?;
                match retry_outcome {
                    steve_core::thread::StopSpaceOutcome::CancellingActive => {
                        (true, "cancelling_active")
                    }
                    steve_core::thread::StopSpaceOutcome::StoppedQueued => (true, "stopped_queued"),
                    steve_core::thread::StopSpaceOutcome::Idle => {
                        for h in &cancelled {
                            ch.react_finish(
                                &h.message_id,
                                steve_channels::reactions::Finish::Clear,
                            )
                            .await;
                        }
                        (true, "cancelling_active")
                    }
                }
            } else if let Some(mid) = auth.resolved_message_id.as_deref()
                && ch
                    .clear_stale_ack_reaction(&ws_clear, &auth.space_id, mid)
                    .await?
            {
                (true, "cleared_reaction")
            } else {
                (false, "idle")
            }
        }
    };
    let turns_cancelled = ch.cancel_v2_space_turns(&auth.space_id).await;
    let effective_stopped = stopped || turns_cancelled > 0;
    let effective_outcome = if !stopped && turns_cancelled > 0 {
        "cancelling_active"
    } else {
        outcome_label
    };
    metrics::counter!(
        "steve_thread_stop_requests_total",
        "space_kind" => "guest",
        "outcome" => effective_outcome,
    )
    .increment(1);
    Ok(Json(json!({
        "ok": true,
        "stopped": effective_stopped,
        "outcome": effective_outcome,
        "turns_cancelled": turns_cancelled,
    })))
}

/// Same pipeline used by the existing source-reply tool; keys belong to the authenticated user.
async fn submit_delivery(
    Extension(ch): Extension<Channels>,
    Extension(outbox): Extension<Arc<Outbox>>,
    who: Caller,
    Json(intent): Json<steve_modules::outbound::DeliveryIntent>,
) -> ApiResult<Json<Value>> {
    Ok(Json(serde_json::to_value(
        outbox.submit(&ch, &who, intent).await?,
    )?))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputPreference {
    space_id: Option<String>,
}

async fn output_preference(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Path(party): Path<String>,
    Json(pref): Json<OutputPreference>,
) -> ApiResult<Json<Value>> {
    let c2 = ch.clone();
    ch.modules()
        .blocking(move |_| {
            steve_channels::pipeline::set_preference(&c2, &who, &party, pref.space_id.as_deref())?;
            Ok(Json(json!({"ok":true})))
        })
        .await
}

async fn delivery(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let c2 = ch.clone();
    ch.modules()
        .blocking(move |_| {
            Ok(Json(serde_json::to_value(steve_channels::pipeline::get(
                &c2, &who, &id,
            )?)?))
        })
        .await
}

async fn notification_policy(
    Extension(ch): Extension<Channels>,
    who: Caller,
) -> ApiResult<Json<Value>> {
    Ok(Json(serde_json::to_value(
        steve_channels::notifications::get_policy(&ch, &who)?,
    )?))
}

async fn set_notification_policy(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Json(policy): Json<steve_channels::notifications::Policy>,
) -> ApiResult<Json<Value>> {
    steve_channels::notifications::put_policy(&ch, &who, &policy)?;
    Ok(Json(json!({"ok":true})))
}

async fn notification_targets(
    Extension(ch): Extension<Channels>,
    who: Caller,
) -> ApiResult<Json<Value>> {
    Ok(Json(
        json!({"targets": steve_channels::notifications::targets(&ch, &who)?}),
    ))
}

async fn personal_notifications(
    Extension(ch): Extension<Channels>,
    who: Caller,
) -> ApiResult<Json<Value>> {
    Ok(Json(serde_json::to_value(
        steve_channels::notifications::list(&ch, &who)?,
    )?))
}

async fn notification_seen(
    Extension(ch): Extension<Channels>,
    who: Caller,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    steve_channels::notifications::seen(&ch, &who, &id)?;
    Ok(Json(json!({"ok":true})))
}
