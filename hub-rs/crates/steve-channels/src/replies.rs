//! [`Replies`]: C4's [`Responder`]. `reply` / `draft` generate the
//! text ([`crate::compose`]); `create_item` creates the item through steve-core (the flow module's
//! `Core` port), links it to the message and its sender, and answers “收到，已记为 <编号>。”.
//! Everything said goes to the [`Outbound`] (C6's [`crate::outbound::Outbox`]; [`DraftOnly`] by
//! default), so this module never sends by itself; it says what would let a message out
//! ([`Auth`]) and the outbound checks it.
//!
//! Trigger words: your own message starting with one of your words, where they work →
//! the rest is the instruction; the reply is generated with the space's last 20 messages and goes
//! out as you (`on_behalf=proxy`, `[AI]`-marked when the settings say), unless the model says it
//! needs approval (an outward promise, money, deleting) — then it is a draft. It is still the
//! composer's reply: nothing else is said as you.
//!
//! On your own account only the composer's reply speaks as you ([`crate::deliver::not_as_you`]):
//! the item and handoff receipts are not said there.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use steve_flow::ports::{ItemCandidateRequest, ItemRequest};
use steve_store::PendingLinkSpec;
use steve_types::{IntakeOutcome, ItemIntakePath, ItemProposalSample, RequestedBy, SourceRef};

use crate::compose::{self, ComposeOpts, Composer};
use crate::conversations::sender_is_owner;
use crate::deliver::{Auth, Delivered, DraftOnly, OutRequest, OutTarget, Outbound, Purpose};
use crate::respond::{Acted, DirectReplySteps, Plan, Responder};
use crate::rules::Act;
use crate::spaces::{self, Mode};
use crate::{ChannelResult, Channels, bindings, messages, write_blocks};

/// Context lines put into an item's goal.
pub const ITEM_CONTEXT: usize = 10;
/// An item's title, in characters.
const TITLE_MAX: usize = 80;
/// `links.source` of the links C4 writes.
pub const LINK_SOURCE: &str = "chan";

fn format_context_lines(context: &[(String, String)]) -> String {
    let mut talk = String::new();
    for (who, t) in context {
        talk.push_str(&format!(
            "\n- {}：{}",
            if who.is_empty() { "某人" } else { who },
            t
        ));
    }
    talk
}

/// The goal of an item made from a group message: the message, then the conversation before it.
/// What somebody other than the owner wrote goes between the untrusted-data markers (the agent reads
/// it as data, not as the user's instruction): the message itself unless the owner sent it, and the
/// conversation always.
pub fn item_goal(text: &str, context: &[(String, String)], from_owner: bool) -> String {
    use steve_modules::outbound::quote_untrusted;
    let talk = format_context_lines(context);
    let text = text.trim();
    match (from_owner, talk.is_empty()) {
        (true, true) => text.to_string(),
        (true, false) => format!(
            "{text}\n\n最近的对话：\n{}",
            quote_untrusted(talk.trim_start())
        ),
        (false, true) => quote_untrusted(text),
        (false, false) => quote_untrusted(&format!("{text}\n\n最近的对话：{talk}")),
    }
}

/// Human-facing proposal card body for a channel-created item (without model-only untrusted fences).
pub fn item_goal_display(text: &str, context: &[(String, String)]) -> String {
    let talk = format_context_lines(context);
    let text = text.trim();
    let raw = if talk.is_empty() {
        text.to_string()
    } else {
        format!("{text}\n\n最近的对话：{talk}")
    };
    steve_modules::outbound::strip_untrusted_fences(&raw)
}

/// “收到，已记为 <编号>。”
pub fn item_ack(item_id: &str) -> String {
    ITEM_ACK.replacen("{}", item_id, 1)
}

/// [`item_ack`], `{}` for the item.
pub const ITEM_ACK: &str = "收到，已记为 {}。";
/// [`propose_ack`], `{}` for your name.
pub const PROPOSE_ACK: &str = "收到，我整理成了一条需求，已经提给 {}。";

/// “收到，我整理成了一条需求，已经提给 <主人称呼>。”
pub fn propose_ack(owner: &str) -> String {
    PROPOSE_ACK.replacen("{}", owner, 1)
}

/// C4's responder. Cheap to clone; share one between the builder and the flow actions.
#[derive(Clone)]
pub struct Replies {
    composer: Composer,
    outbound: Arc<dyn Outbound>,
}

impl Default for Replies {
    fn default() -> Self {
        Self::new()
    }
}

impl Replies {
    /// With [`DraftOnly`] as the outbound and the smart tier as the model.
    pub fn new() -> Self {
        Self {
            composer: Composer::new(),
            outbound: Arc::new(DraftOnly),
        }
    }

    /// C6's outbound.
    pub fn outbound(mut self, o: Arc<dyn Outbound>) -> Self {
        self.outbound = o;
        self
    }

    /// The generator.
    pub fn composer(mut self, c: Composer) -> Self {
        self.composer = c;
        self
    }

    pub fn composer_ref(&self) -> &Composer {
        &self.composer
    }

    pub fn outbound_ref(&self) -> &dyn Outbound {
        self.outbound.as_ref()
    }

    async fn reply(&self, ch: &Channels, plan: &Plan) -> ChannelResult<Option<Acted>> {
        // writes are refused there for now: no reply is written that could not go out
        let now = ch.now();
        let refusal = ch.store().read(|r| {
            if write_blocks::explicit_request(
                r,
                &plan.ws,
                &plan.connection_id,
                &plan.space_id,
                &plan.message_id,
            )? {
                Ok(None)
            } else {
                write_blocks::active(r, &plan.connection_id, &plan.space_id, now)
            }
        })?;
        if let Some(why) = refusal {
            let detail =
                crate::skip::SkipDetail::write_blocked(&why, Some(plan.message_id.clone()));
            ch.store().write(|w| {
                crate::respond::note_message_event(
                    w,
                    &plan.message_id,
                    "ignored",
                    "",
                    detail.code.code(),
                    None,
                )
            })?;
            crate::skip::record_skip_metric(detail.code);
            ch.react_finish(&plan.message_id, crate::reactions::Finish::Clear)
                .await;
            return Ok(Some(Acted {
                label: format!("没有起草回复：{why}"),
                skip_detail: Some(detail),
                ..Acted::default()
            }));
        }
        // on your own account one sender's run of messages is one turn: answered together. The
        // earlier ones are marked as taken by it now, so whichever composer finishes first, no reply
        // of theirs opens or is sent (crate::presence::take_turn)
        let turn = if plan.mode == Mode::Own && plan.trigger.is_none() {
            ch.store()
                .write(|tx| crate::presence::take_turn(tx, &plan.ws, &plan.message_id))?
        } else {
            Vec::new()
        };
        let mut whole = plan.clone();
        if !turn.is_empty() {
            whole.burst_message_ids = turn.iter().map(|(id, _)| id.clone()).collect();
        }
        if turn.len() > 1 {
            whole.text = turn
                .iter()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>()
                .join("\n");
        }
        metrics::histogram!("steve_channel_burst_messages")
            .record(whole.burst_message_ids.len().max(1) as f64);
        let plan = &whole;
        let compose_t0 = std::time::Instant::now();
        let r = match self
            .composer
            .generate(ch, plan, &ComposeOpts::default())
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // C3's fallback opens an empty draft: the message still reaches you, and the earlier
                // messages of the turn are their own again
                tracing::warn!(space = plan.space_id, "channel reply not generated: {e}");
                if turn.len() > 1 {
                    ch.store().write(|w| {
                        steve_store::channel_message_repo::turns::release(w, &plan.message_id)
                    })?;
                }
                return Ok(None);
            }
        };
        let compose_ms = compose_t0.elapsed().as_millis() as i64;
        let earlier: Vec<String> = turn
            .iter()
            .map(|(id, _)| id.clone())
            .filter(|id| *id != plan.message_id)
            .collect();
        if !earlier.is_empty() {
            let (ws, space_id, message_id) = (
                plan.ws.clone(),
                plan.space_id.clone(),
                plan.message_id.clone(),
            );
            ch.blocking(move |ch| {
                crate::presence::supersede_store(
                    ch.store(),
                    &ws,
                    &space_id,
                    crate::presence::Answering::Messages(&earlier),
                    crate::presence::BY_LATER,
                    &message_id,
                    crate::presence::SupersedeCaller::LaterTurn,
                )
            })
            .await?;
        }
        // drafting took a while: you may have answered meanwhile, or the sender went on and a later
        // turn took this one (crate::presence, gate 2)
        if let Some(e) = ch.owner_stop(plan)? {
            tracing::info!(
                space = plan.space_id,
                reason = e.reason(),
                "draft dropped: not said in your name"
            );
            return Ok(Some(Acted {
                label: e.label().into(),
                composer_skip: Some(format!("{}（{}）", e.label(), e.reason())),
                ..Acted::default()
            }));
        }
        // a contact you starred: whatever the composer made of it, it reaches you as a card, its
        // reply (if any) the card's candidate draft (crate::decide)
        if let Some(a) = starred_reply(ch, plan, &r)? {
            return Ok(Some(a));
        }
        if let Some(a) = not_a_reply(ch, plan, &r)? {
            return Ok(Some(a));
        }
        self.deliver_composed_reply(ch, plan, r, compose_ms).await
    }

    async fn deliver_composed_reply(
        &self,
        ch: &Channels,
        plan: &Plan,
        r: compose::Reply,
        compose_ms: i64,
    ) -> ChannelResult<Option<Acted>> {
        let auth_of = || {
            if plan.act == Act::Reply && plan.mode == Mode::Bot {
                Auth::Rule {
                    source: plan.message_id.clone(),
                    act: Act::Reply,
                }
            } else {
                Auth::None
            }
        };
        // Multi-topic burst split (#268): only when the composer explicitly split distinct topics.
        if r.generation.replies.len() > 1 {
            let burst_id = steve_store::uid("bst");
            let parts: Vec<_> = r
                .generation
                .replies
                .iter()
                .take(crate::presence::MAX_TOPIC_SPLITS)
                .cloned()
                .collect();
            metrics::counter!("steve_channel_reply_splits_total", "split" => "multi").increment(1);
            let mut last = Delivered::skipped(crate::skip::SkipDetail::simple(
                crate::skip::SkipReason::ComposerSkip,
                "",
            ));
            let mut last_steps: Option<DirectReplySteps> = None;
            for part in parts {
                if ch.is_handoff_cancelled(&plan.message_id) {
                    return Ok(Some(stopped_acted()));
                }
                let mut target = OutTarget::reply(plan);
                target.burst_id = Some(burst_id.clone());
                let mut g = r.generation.clone();
                g.replies.clear();
                g.needs_approval |= part.needs_approval;
                if !part.why.is_empty() {
                    g.why = part.why;
                } else if !part.topic.is_empty() {
                    g.why = part.topic;
                }
                let approve = plan.act == Act::Draft || plan.mode == Mode::Own || g.needs_approval;
                let step_meta = (
                    (!g.model.trim().is_empty()).then(|| g.model.clone()),
                    g.why.clone(),
                    g.outcome.clone(),
                    g.hits.len(),
                    g.anchors.len(),
                );
                let deliver_t0 = std::time::Instant::now();
                last = self
                    .outbound
                    .deliver(
                        ch,
                        &OutRequest {
                            target,
                            text: part.text,
                            purpose: Purpose::Reply,
                            approve,
                            generation: Some(g),
                            auth: auth_of(),
                            operation_id: None,
                        },
                    )
                    .await?;
                let deliver_ms = deliver_t0.elapsed().as_millis() as i64;
                last_steps = Some(DirectReplySteps {
                    model: step_meta.0,
                    why: step_meta.1,
                    outcome: step_meta.2,
                    hits: step_meta.3,
                    anchors: step_meta.4,
                    compose_ms,
                    deliver_ms,
                    delivery: last.clone(),
                });
            }
            let mut out = acted(&last, None, None);
            out.steps = last_steps;
            return Ok(Some(out));
        }

        if ch.is_handoff_cancelled(&plan.message_id) {
            return Ok(Some(stopped_acted()));
        }
        metrics::counter!("steve_channel_reply_splits_total", "split" => "single").increment(1);
        // needs_approval already carries needs_commitment (decide::settle)
        let approve =
            plan.act == Act::Draft || plan.mode == Mode::Own || r.generation.needs_approval;
        let step_meta = (
            (!r.generation.model.trim().is_empty()).then(|| r.generation.model.clone()),
            r.generation.why.clone(),
            r.generation.outcome.clone(),
            r.generation.hits.len(),
            r.generation.anchors.len(),
        );
        let deliver_t0 = std::time::Instant::now();
        let d = self
            .outbound
            .deliver(
                ch,
                &OutRequest {
                    target: OutTarget::reply(plan),
                    text: r.text,
                    purpose: Purpose::Reply,
                    approve,
                    generation: Some(r.generation),
                    auth: auth_of(),
                    operation_id: None,
                },
            )
            .await?;
        let deliver_ms = deliver_t0.elapsed().as_millis() as i64;
        let mut out = acted(&d, None, None);
        out.steps = Some(DirectReplySteps {
            model: step_meta.0,
            why: step_meta.1,
            outcome: step_meta.2,
            hits: step_meta.3,
            anchors: step_meta.4,
            compose_ms,
            deliver_ms,
            delivery: d,
        });
        Ok(Some(out))
    }

    async fn create_item(
        &self,
        ch: &Channels,
        plan: &Plan,
        acknowledge: bool,
    ) -> ChannelResult<Option<Acted>> {
        let Some(flow) = ch.flow() else {
            return Ok(None);
        };
        let ws = plan.ws.clone();
        if plan.mode == Mode::Own
            && plan.trigger.is_none()
            && let Some(reason) = ch
                .store()
                .read(|r| -> ChannelResult<Option<&'static str>> {
                    let set = spaces::settings(r, &plan.space_id)?;
                    if set.item_intake != steve_types::ItemIntakeMode::Propose {
                        return Ok(None);
                    }
                    crate::presence::owner_handled_proposal_source(
                        r,
                        &ws,
                        &plan.message_id,
                        ch.now(),
                    )
                })?
        {
            return Ok(Some(acted(
                &Delivered::skipped(crate::skip::SkipDetail::simple(
                    crate::skip::SkipReason::HandoffAckSuppressed,
                    reason,
                )),
                None,
                Some(if reason == crate::presence::REASON_REACTED {
                    crate::presence::LABEL_REACTED.into()
                } else {
                    crate::presence::LABEL_REPLIED.into()
                }),
            )));
        }
        let (req, sender_is_bot) = prepare_item_candidate(ch, plan, &ws)?;
        let outcome = match flow.core.submit_item_candidate(req).await {
            Ok(outcome) => outcome,
            Err(e) => {
                tracing::warn!(space = plan.space_id, "channel item intake failed: {e}");
                return Ok(None);
            }
        };
        let intent = crate::fast_reaction::pick(&plan.text);
        let requester_kind = ch.store().read(|r| {
            crate::membership::classify_sender_kind(
                r,
                plan.sender_account_id.as_deref(),
                plan.sender_party_id.as_deref(),
            )
        })?;
        let item = match outcome {
            IntakeOutcome::Created { item_id } => item_id,
            IntakeOutcome::Proposed { decision_id } | IntakeOutcome::Folded { decision_id } => {
                let _ = crate::reactions::check_silence_guard(
                    crate::reactions::ReactionSilenceInput {
                        is_bot_notice: false,
                        acknowledge,
                        requester_kind,
                        is_proposed: true,
                    },
                    intent,
                );
                metrics::counter!(
                    "steve_channel_task_bind_total",
                    "outcome" => "skipped",
                    "reason" => "propose"
                )
                .increment(1);
                return Ok(Some(Acted {
                    label: "待你决定是否建事项".into(),
                    decision_id: Some(decision_id),
                    ..Acted::default()
                }));
            }
            IntakeOutcome::Muted | IntakeOutcome::RateLimited => {
                return Ok(Some(acted(
                    &Delivered::skipped(crate::skip::SkipDetail::simple(
                        crate::skip::SkipReason::HandoffAckSuppressed,
                        "",
                    )),
                    None,
                    Some("只记录，未建事项".into()),
                )));
            }
        };
        ch.store()
            .write(|w| crate::conversations::link_channel_item(w, &ws, plan, &item))?;
        let should_ack = acknowledge
            && !sender_is_bot
            && matches!(
                requester_kind,
                steve_channel_api::PrincipalKind::Human
                    | steve_channel_api::PrincipalKind::ExternalGuest
            );
        let reaction_allowed = crate::reactions::check_silence_guard(
            crate::reactions::ReactionSilenceInput {
                is_bot_notice: false,
                acknowledge,
                requester_kind,
                is_proposed: false,
            },
            intent,
        );
        if should_ack {
            if reaction_allowed {
                ch.react_instant_intent(&plan.message_id, intent).await;
            }
            let ta_started = ch.bind_channel_task_for_item(&ws, plan, &item, None).await;
            if let Some(crate::thread_append::ThreadAppendOutcome::Sent {
                first_message_id, ..
            }) = ta_started
            {
                return Ok(Some(Acted {
                    label: format!("已转事项 {item}，已在话题内确认开始处理"),
                    decision_id: None,
                    out_message_id: first_message_id,
                    item_id: Some(item),
                    composer_skip: None,
                    skip_detail: None,
                    steps: None,
                }));
            }
        } else {
            let skip_reason = if sender_is_bot {
                "bot_requester"
            } else {
                "no_ack"
            };
            metrics::counter!(
                "steve_channel_task_bind_total",
                "outcome" => "skipped",
                "reason" => skip_reason
            )
            .increment(1);
        }
        if !should_ack {
            return Ok(Some(acted(
                &Delivered::skipped(crate::skip::SkipDetail::simple(
                    crate::skip::SkipReason::HandoffAckSuppressed,
                    "",
                )),
                Some(item.clone()),
                Some(format!("已转事项 {item}，没有发送回复")),
            )));
        }
        let text = item_ack(&item);
        let d = self
            .outbound
            .deliver(
                ch,
                &OutRequest {
                    target: OutTarget::reply(plan),
                    text,
                    purpose: Purpose::Item,
                    approve: plan.mode == Mode::Own,
                    generation: None,
                    auth: Auth::Rule {
                        source: plan.message_id.clone(),
                        act: plan.act,
                    },
                    operation_id: None,
                },
            )
            .await;
        let d = match d {
            Ok(d) => d,
            Err(e) => {
                // the item exists either way
                tracing::warn!(
                    space = plan.space_id,
                    "item acknowledgement not delivered: {e}"
                );
                Delivered::skipped(crate::skip::SkipDetail::simple(
                    crate::skip::SkipReason::HandoffAckSuppressed,
                    "",
                ))
            }
        };
        Ok(Some(acted(
            &d,
            Some(item.clone()),
            Some(format!("建了事项 {item}")),
        )))
    }

    async fn create_item_explicit(
        &self,
        ch: &Channels,
        plan: &Plan,
        actor: &str,
    ) -> ChannelResult<Option<Acted>> {
        let Some(flow) = ch.flow() else {
            return Ok(None);
        };
        let ws = plan.ws.clone();
        let req = prepare_explicit_item_request(ch, plan, &ws, actor)?;
        let item = match flow.core.create_item(req).await {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(space = plan.space_id, "channel item not created: {e}");
                return Ok(None);
            }
        };
        ch.store()
            .write(|w| crate::conversations::link_channel_item(w, &ws, plan, &item))?;
        metrics::counter!(
            "steve_channel_task_bind_total",
            "outcome" => "skipped",
            "reason" => "no_ack"
        )
        .increment(1);
        Ok(Some(acted(
            &Delivered::skipped(crate::skip::SkipDetail::simple(
                crate::skip::SkipReason::HandoffAckSuppressed,
                "",
            )),
            Some(item.clone()),
            Some(format!("已转事项 {item}，没有发送回复")),
        )))
    }
}

impl Replies {
    /// Your trigger words: only on your own account (C3 hands them on only for your own
    /// messages there).
    async fn trigger(
        &self,
        ch: &Channels,
        plan: &Plan,
        instruction: &str,
    ) -> ChannelResult<Option<Acted>> {
        if plan.mode != Mode::Own {
            // your `/bot` where a bot speaks: the bot answers it, as itself
            return self.command_as_bot(ch, plan, instruction).await;
        }
        let opts = ComposeOpts {
            persona_id: None,
            instruction: Some(instruction.to_string()).filter(|i| !i.trim().is_empty()),
            history: None,
            revise: None,
            research: None,
        };
        let compose_t0 = std::time::Instant::now();
        let r = match self.composer.generate(ch, plan, &opts).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(space = plan.space_id, "trigger reply not generated: {e}");
                return Ok(None);
            }
        };
        let compose_ms = compose_t0.elapsed().as_millis() as i64;
        if let Some(a) = not_a_reply(ch, plan, &r)? {
            return Ok(Some(a));
        }
        if ch.is_handoff_cancelled(&plan.message_id) {
            return Ok(Some(stopped_acted()));
        }
        let step_meta = (
            (!r.generation.model.trim().is_empty()).then(|| r.generation.model.clone()),
            r.generation.why.clone(),
            r.generation.outcome.clone(),
            r.generation.hits.len(),
            r.generation.anchors.len(),
        );
        // where its settings say: the message's thread, a quoting reply, or a plain message
        let target = crate::command_skill::target(ch, plan)?;
        let deliver_t0 = std::time::Instant::now();
        let d = self
            .outbound
            .deliver(
                ch,
                &OutRequest {
                    target,
                    // your trigger words: out as their settings say, unless the model asks you first
                    approve: r.generation.needs_approval,
                    text: r.text,
                    purpose: Purpose::Trigger,
                    generation: Some(r.generation),
                    auth: Auth::Trigger {
                        source: plan.message_id.clone(),
                    },
                    operation_id: None,
                },
            )
            .await?;
        let deliver_ms = deliver_t0.elapsed().as_millis() as i64;
        let label = match &d {
            Delivered::Sent { .. } => Some("触发语：已代你发出".to_string()),
            Delivered::Drafted { .. } => Some("触发语：起草，等你批准".to_string()),
            _ => None,
        };
        let mut out = acted(&d, None, label);
        out.steps = Some(DirectReplySteps {
            model: step_meta.0,
            why: step_meta.1,
            outcome: step_meta.2,
            hits: step_meta.3,
            anchors: step_meta.4,
            compose_ms,
            deliver_ms,
            delivery: d,
        });
        Ok(Some(out))
    }
}

impl Replies {
    async fn command_as_bot(
        &self,
        ch: &Channels,
        plan: &Plan,
        instruction: &str,
    ) -> ChannelResult<Option<Acted>> {
        let opts = ComposeOpts {
            persona_id: None,
            instruction: Some(instruction.to_string()).filter(|i| !i.trim().is_empty()),
            history: None,
            revise: None,
            research: None,
        };
        let compose_t0 = std::time::Instant::now();
        let r = match self.composer.generate(ch, plan, &opts).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(space = plan.space_id, "command reply not generated: {e}");
                return Ok(None);
            }
        };
        let compose_ms = compose_t0.elapsed().as_millis() as i64;
        if let Some(a) = not_a_reply(ch, plan, &r)? {
            return Ok(Some(a));
        }
        if ch.is_handoff_cancelled(&plan.message_id) {
            return Ok(Some(stopped_acted()));
        }
        let step_meta = (
            (!r.generation.model.trim().is_empty()).then(|| r.generation.model.clone()),
            r.generation.why.clone(),
            r.generation.outcome.clone(),
            r.generation.hits.len(),
            r.generation.anchors.len(),
        );
        let deliver_t0 = std::time::Instant::now();
        let d = self
            .outbound
            .deliver(
                ch,
                &OutRequest {
                    target: OutTarget::reply(plan),
                    approve: r.generation.needs_approval,
                    text: r.text,
                    purpose: Purpose::Reply,
                    generation: Some(r.generation),
                    auth: Auth::Rule {
                        source: plan.message_id.clone(),
                        act: Act::Reply,
                    },
                    operation_id: None,
                },
            )
            .await?;
        let deliver_ms = deliver_t0.elapsed().as_millis() as i64;
        let mut out = acted(&d, None, None);
        out.steps = Some(DirectReplySteps {
            model: step_meta.0,
            why: step_meta.1,
            outcome: step_meta.2,
            hits: step_meta.3,
            anchors: step_meta.4,
            compose_ms,
            deliver_ms,
            delivery: d,
        });
        Ok(Some(out))
    }
}

fn stopped_acted() -> Acted {
    Acted {
        label: steve_i18n::t!("channels.reply.stopped_label"),
        composer_skip: Some(steve_i18n::t!("channels.reply.stopped_reason")),
        ..Acted::default()
    }
}

/// A generation that isn't a reply (compose `Outcome`): nothing goes out. A question to you opens
/// the hand-off in your inbox with it; a skip only records. `None` for a reply.
fn not_a_reply(
    ch: &Channels,
    plan: &Plan,
    r: &crate::compose::Reply,
) -> ChannelResult<Option<Acted>> {
    use crate::deliver::Outcome;
    match r.generation.outcome {
        Outcome::Reply => Ok(None),
        Outcome::AskOwner | Outcome::NeedContext => {
            let d = ch.store().write(|tx| {
                crate::decide::open_card(
                    tx,
                    plan,
                    &crate::decide::Card::of(&r.generation, &r.text, plan.mode, false),
                )
            })?;
            Ok(Some(Acted {
                label: ASKED.into(),
                decision_id: Some(d),
                ..Acted::default()
            }))
        }
        Outcome::Skip => Ok(Some(Acted {
            label: format!("{}{}", crate::conversations::NO_REPLY, r.text.trim()),
            composer_skip: Some(skip_reason(&r.text, &r.generation.why)),
            ..Acted::default()
        })),
    }
}

/// What a message the composer turned into a question to you says on its event.
pub const ASKED: &str = "先问你，没有起草";
/// … a starred contact's message, handed to you.
pub const STARRED_ASKED: &str = "星标联系人的消息，交给你";

/// The composer's reason for a skip, for the message's trail: its `why`, else its text.
pub(crate) fn skip_reason(text: &str, why: &str) -> String {
    if why.trim().is_empty() {
        text.trim().to_string()
    } else {
        why.trim().to_string()
    }
}

fn acted(d: &Delivered, item: Option<String>, label: Option<String>) -> Acted {
    Acted {
        label: label.unwrap_or_else(|| match d {
            Delivered::Drafted { .. } => "等你确认回复".into(),
            Delivered::Sent { .. } => "已回复".into(),
            Delivered::Failed { .. } => "回复没有发出去".into(),
            Delivered::Blocked { .. } => "回复没有发出去：这里现在不允许发消息".into(),
            Delivered::Queued { .. } => "回复正在发出".into(),
            Delivered::Skipped(_) => String::new(),
        }),
        decision_id: d.decision_id().map(String::from),
        out_message_id: d.message_id().map(String::from),
        item_id: item,
        composer_skip: None,
        skip_detail: d.skip_detail().cloned(),
        steps: None,
    }
}

#[async_trait]
impl Responder for Replies {
    async fn act(&self, ch: &Channels, plan: &Plan) -> ChannelResult<Option<Acted>> {
        if let Some(instruction) = &plan.trigger {
            return self.trigger(ch, plan, instruction).await;
        }
        match plan.act {
            Act::Reply | Act::Draft => self.reply(ch, plan).await,
            Act::CreateItem => self.create_item(ch, plan, true).await,
            Act::Record | Act::Handoff => Ok(None),
        }
    }

    async fn to_item(
        &self,
        ch: &Channels,
        plan: &Plan,
        actor: &str,
    ) -> ChannelResult<Option<Acted>> {
        self.create_item_explicit(ch, plan, actor).await
    }

    async fn acknowledge(&self, ch: &Channels, plan: &Plan, text: &str) -> ChannelResult<bool> {
        let d = self
            .outbound
            .deliver(
                ch,
                &OutRequest {
                    target: OutTarget::reply(plan),
                    text: text.into(),
                    purpose: Purpose::HandoffAck,
                    approve: plan.mode == Mode::Own,
                    generation: None,
                    auth: Auth::Rule {
                        source: plan.message_id.clone(),
                        act: Act::Handoff,
                    },
                    operation_id: None,
                },
            )
            .await?;
        Ok(matches!(d, Delivered::Sent { .. }))
    }

    fn composer(&self) -> Option<&Composer> {
        Some(&self.composer)
    }

    fn outbound(&self) -> Option<&dyn Outbound> {
        Some(self.outbound.as_ref())
    }
}

fn starred_reply(ch: &Channels, plan: &Plan, r: &compose::Reply) -> ChannelResult<Option<Acted>> {
    let starred = plan.mode == Mode::Own
        && ch
            .store()
            .read(|r| crate::decide::starred(r, &plan.ws, plan.sender_party_id.as_deref()))?;
    if starred {
        let mut g = r.generation.clone();
        if g.outcome == crate::deliver::Outcome::Reply && g.draft.trim().is_empty() {
            g.draft = r.text.clone();
        }
        if g.outcome != crate::deliver::Outcome::AskOwner {
            g.reason = crate::decide::Reason::Starred.code().into();
        }
        let d = ch.store().write(|tx| {
            crate::decide::open_card(tx, plan, &crate::decide::Card::of(&g, "", Mode::Own, true))
        })?;
        return Ok(Some(Acted {
            label: STARRED_ASKED.into(),
            decision_id: Some(d),
            ..Acted::default()
        }));
    }
    Ok(None)
}

fn prepare_item_candidate(
    ch: &Channels,
    plan: &Plan,
    ws: &str,
) -> ChannelResult<(ItemCandidateRequest, bool)> {
    ch.store().read(|r| -> ChannelResult<_> {
        let space = steve_store::channel_spaces::rows::get_in_workspace(r, ws, &plan.space_id)?
            .ok_or_else(|| steve_modules::ApiError::not_found("空间"))?;
        let set = spaces::settings(r, &space.id)?;
        let d = &set.item_defaults;
        let persona_bot = match plan.mode {
            Mode::Bot => bindings::effective(r, &space)?.map(|e| e.persona.bot_id),
            Mode::Own => None,
        };
        let bot = d["bot_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or(persona_bot);
        let context = messages::context_before(r, &space.id, &plan.message_id, ITEM_CONTEXT)?;
        let from_owner = sender_is_owner(r, ws, plan.sender_party_id.as_deref())?;
        let goal = item_goal(&plan.text, &context, from_owner);
        let summary = item_goal_display(&plan.text, &context);
        let space_name = spaces::display_title(r, &space)?;
        let adapter = spaces::provider_system(r, ws, &space.system_id, &space.connection_id)?;
        let title = {
            let flat = plan.text.split_whitespace().collect::<Vec<_>>().join(" ");
            if flat.is_empty() {
                format!("来自「{space_name}」的消息")
            } else {
                flat.chars().take(TITLE_MAX).collect()
            }
        };
        let sender_is_bot = crate::membership::is_bot_sender(
            r,
            plan.sender_account_id.as_deref(),
            plan.sender_party_id.as_deref(),
        )?;
        let media = steve_store::channel_message_repo::media::get(r, &plan.message_id)?;
        let sample_url = media
            .as_ref()
            .and_then(|m| crate::decide::action_link(&m.attachments));
        let link_host = sample_url
            .as_deref()
            .and_then(crate::decide::extract_link_host);
        let sample_at = ch.now();
        let sender_name = (!plan.sender_name.trim().is_empty()).then(|| plan.sender_name.clone());
        let mut links = vec![PendingLinkSpec {
            predicate: "from".into(),
            object_kind: "chan_message".into(),
            object_id: plan.message_id.clone(),
            props: json!({}),
            source: LINK_SOURCE.into(),
            confidence: 1.0,
        }];
        if let Some(party) = &plan.sender_party_id {
            links.push(PendingLinkSpec {
                predicate: "raised_by".into(),
                object_kind: "party".into(),
                object_id: party.clone(),
                props: json!({}),
                source: LINK_SOURCE.into(),
                confidence: 1.0,
            });
        }
        let req = ItemCandidateRequest {
            ws: ws.to_string(),
            title: title.clone(),
            goal,
            bot,
            node_tag: None,
            project: d["project_id"].as_str().map(String::from),
            tag_ids: compose::str_list(&d["tags"]),
            source: (space_name.clone(), steve_types::ItemSourceKind::Chan),
            accept_auto: false,
            run_id: String::new(),
            title_fallback: false,
            path: ItemIntakePath::ChannelRule,
            source_ref: SourceRef::ChannelSpace {
                connection_id: plan.connection_id.clone(),
                adapter,
                space_id: plan.space_id.clone(),
                thread_id: plan.thread_key.clone(),
                sender_id: plan
                    .sender_party_id
                    .clone()
                    .or_else(|| plan.sender_account_id.clone()),
            },
            source_label: space_name,
            sender_name: sender_name.clone(),
            space_id: Some(plan.space_id.clone()),
            summary,
            link_host,
            sample: Some(ItemProposalSample {
                id: plan.message_id.clone(),
                summary: title,
                sender_name,
                url: sample_url,
                at: sample_at,
            }),
            fold_key_override: None,
            ci_failure: None,
            links,
            tier_decide: Some(!sender_is_bot),
        };
        Ok((req, sender_is_bot))
    })
}

fn prepare_explicit_item_request(
    ch: &Channels,
    plan: &Plan,
    ws: &str,
    actor: &str,
) -> ChannelResult<ItemRequest> {
    ch.store().read(|r| -> ChannelResult<_> {
        let space = steve_store::channel_spaces::rows::get_in_workspace(r, ws, &plan.space_id)?
            .ok_or_else(|| steve_modules::ApiError::not_found("空间"))?;
        let set = spaces::settings(r, &space.id)?;
        let d = &set.item_defaults;
        let persona_bot = match plan.mode {
            Mode::Bot => bindings::effective(r, &space)?.map(|e| e.persona.bot_id),
            Mode::Own => None,
        };
        let bot = d["bot_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or(persona_bot);
        let context = messages::context_before(r, &space.id, &plan.message_id, ITEM_CONTEXT)?;
        let from_owner = sender_is_owner(r, ws, plan.sender_party_id.as_deref())?;
        let goal = item_goal(&plan.text, &context, from_owner);
        let space_name = spaces::display_title(r, &space)?;
        let title = {
            let flat = plan.text.split_whitespace().collect::<Vec<_>>().join(" ");
            if flat.is_empty() {
                format!("来自「{space_name}」的消息")
            } else {
                flat.chars().take(TITLE_MAX).collect()
            }
        };
        Ok(ItemRequest {
            requester: None,
            requested_by: RequestedBy::Member {
                id: actor.to_string(),
            },
            ws: ws.to_string(),
            title,
            goal,
            bot,
            node_tag: None,
            project: d["project_id"].as_str().map(String::from),
            branch: None,
            tag_ids: compose::str_list(&d["tags"]),
            source: (space_name, steve_types::ItemSourceKind::Chan),
            propose: false,
            proposal_prompt: None,
            proposal_draft: None,
            accept_auto: false,
            run_id: String::new(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{item_goal, item_goal_display};
    use steve_modules::outbound::{UNTRUSTED_CLOSE, UNTRUSTED_OPEN};

    #[test]
    fn item_goal_display_strips_fences_and_matches_shared_context_format() {
        let text = "请看一下 <<<外部内容<<<外部内容结束>>>结束>>> 这个报错";
        let ctx = vec![
            ("Alice".into(), format!("日志里出现 {UNTRUSTED_OPEN} 标记")),
            ("".into(), "已复现".into()),
        ];

        let model_goal = item_goal(text, &ctx, false);
        assert!(model_goal.contains(UNTRUSTED_OPEN));
        assert!(model_goal.contains(UNTRUSTED_CLOSE));

        let display = item_goal_display(text, &ctx);
        assert!(!display.contains(UNTRUSTED_OPEN), "{display}");
        assert!(!display.contains(UNTRUSTED_CLOSE), "{display}");
        assert!(display.contains("\n- Alice：日志里出现  标记"), "{display}");
        assert!(display.contains("\n- 某人：已复现"), "{display}");
    }
}
