//! Flow-back, as one living card per item: an item made from the conversation
//! has exactly one card in it (`meta.card` on one message), updated in place as the item moves —
//! running, waiting for you, delivered, released, failed, done — with the latest delivery summary and
//! the latest reply to something forwarded from the conversation. Lifecycle events never post a message
//! of their own. The PR follower updates this same card for milestones, not routine snapshots.
//!
//! Where the card is: on Steve's announcement of the item, or on Steve's acknowledgement of the user's
//! latest message to it ([`adopt`]). Only when the user's input is needed (a question, an approval, a
//! delivery to accept, a failure) — or a question's answer arrives — while the card is far up the
//! conversation does it move to a new message at the bottom, quoting the origin once; that message is
//! the item's only card-only message (a later move hides it and posts the next one), so the
//! conversation never fills with one message per event.
//!
//! Release results belong to the notifications; the card only shows “已发布”. A failed Release build
//! after the item is done is a line of its own on the card (`build`), never a version.
//!
//! Called from the orchestrator's state-changing paths (inside its critical section): only the store is
//! touched, never the core lock.

use super::hidden;
use crate::Core;
use crate::error::Result;
use crate::repo::{Db, Message};
use crate::util::{js_head, now};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap};
use steve_types::{OfferState, ThreadOffer};

/// Maximum concurrent background delivery follow-up offer extractions across workspaces.
pub const MAX_CONCURRENT_DELIVERY_OFFERS: usize = 4;
/// Bounded recent-message tail scanned when locating or moving an item's flow-back host card.
const FLOWBACK_HOST_SCAN_LIMIT: i64 = 200;

/// Background request to extract optional follow-up offers from a delivered item flow-back.
#[derive(Debug, Clone)]
pub struct DeliveryOfferJob {
    pub ws: String,
    pub item_id: String,
    pub cycle: i64,
    pub delivery_revision: i64,
    pub message_id: String,
    pub summary: String,
    pub outputs: Vec<crate::runtime::Output>,
    pub checks: Vec<crate::runtime::Check>,
}

/// Kinds that go back even when the user turned following off.
const ALWAYS: [&str; 3] = ["ask", "deliver", "fail"];
/// The card counts as far up once this many messages are below it.
pub const FAR: usize = 3;

/// What happened to the item.
#[derive(Debug, Clone, Default)]
pub struct Update<'a> {
    /// ask | reply | deliver | done | drop | fail | release | build
    pub kind: &'a str,
    pub text: String,
    /// the decision to answer here (ask, approval, fail, acceptance)
    pub decision: Option<String>,
    /// the forwarded message a reply answers
    pub reference: Option<String>,
    /// the delivery summary in full (items that came from a question)
    pub full: bool,
}

impl Update<'_> {
    /// The user has to do something: answer, approve, accept, or decide what to do about a failure.
    fn needs_you(&self) -> bool {
        matches!(self.kind, "ask" | "fail") || (self.kind == "deliver" && self.decision.is_some())
    }
}

/// The first paragraph of a summary, ≤600 chars.
pub fn first_paragraph(s: &str) -> String {
    let p = s
        .trim()
        .split("\n\n")
        .find(|p| !p.trim().is_empty())
        .unwrap_or("")
        .trim();
    js_head(p, 600).to_string()
}

fn card_of(m: &Message) -> Option<&Value> {
    m.meta.get("card").filter(|c| c.is_object())
}

fn card_only(m: &Message) -> bool {
    m.meta.get("card_only").is_some_and(crate::gateway::truthy)
}

/// `u` applied to the card `c`.
fn merged(c: Option<&Value>, item: &str, u: &Update<'_>, at: i64) -> Value {
    let mut c = c.cloned().unwrap_or_else(|| json!({}));
    c["item"] = json!(item);
    c["at"] = json!(at);
    c["state"] = json!(u.kind);
    match u.kind {
        "deliver" => {
            let mut d = json!({"text": u.text, "full": u.full, "at": at});
            if let Some(x) = &u.decision {
                d["decision"] = json!(x);
            }
            c["delivery"] = d;
        }
        "reply" => c["reply"] = json!({"text": u.text, "ref": u.reference, "at": at}),
        "release" => c["released"] = json!({"version": u.text, "at": at}),
        "build" => c["build"] = json!({"text": u.text, "at": at}),
        _ => {}
    }
    /* the line of what is going on now (a question, a failure); a later event clears it */
    if matches!(u.kind, "ask" | "fail") {
        c["text"] = json!(u.text);
    } else if let Some(o) = c.as_object_mut() {
        o.remove("text");
    }
    match &u.decision {
        Some(d) => c["decision"] = json!(d),
        None => {
            if let Some(o) = c.as_object_mut() {
                o.remove("decision");
            }
        }
    }
    c
}

/// The message carrying the item's card: the latest visible one with `meta.card` for it, else the
/// announcement (provided it does not already carry a different item's card). Index into `visible`.
fn host(visible: &[Message], item: &str, announce: Option<&str>) -> Option<usize> {
    visible
        .iter()
        .rposition(|m| card_of(m).is_some_and(|c| c["item"] == item))
        .or_else(|| {
            announce.and_then(|a| {
                visible
                    .iter()
                    .position(|m| m.id == a && card_of(m).is_none_or(|c| c["item"] == item))
            })
        })
}

fn with_meta(m: &Message, f: impl FnOnce(&mut Map<String, Value>)) -> Value {
    let mut meta = m.meta.as_object().cloned().unwrap_or_default();
    f(&mut meta);
    Value::Object(meta)
}

/// The card leaves `m`: a card-only message is hidden, any other keeps its text (and the item
/// reference the conversation shows for it). When `meta` is already unchanged (for instance, a
/// legacy pre-2026-11-04 host reply with `NULL` meta and no card), returns without writing `'{}'`.
fn release_host(db: &Db, m: &Message) -> Result<()> {
    let mut changed = false;
    let meta = with_meta(m, |o| {
        if card_only(m) {
            if o.get("hidden") != Some(&json!(true)) {
                o.insert("hidden".into(), json!(true));
                changed = true;
            }
        } else if let Some(c) = o.remove("card") {
            o.insert("was_card".into(), c);
            changed = true;
        }
    });
    if !changed {
        return Ok(());
    }
    db.message_patch_meta(&m.id, &meta)
}

/// The text of a card-only message: what the card is about now (shown when the card cannot be drawn).
fn headline(item: &str, card: &Value) -> String {
    let s = |k: &str| card.get(k).and_then(Value::as_str).unwrap_or("");
    match s("state") {
        "deliver" => format!(
            "{item} 交付了：{}",
            card["delivery"]["text"].as_str().unwrap_or("")
        ),
        "ask" | "fail" => s("text").to_string(),
        "build" => card["build"]["text"].as_str().unwrap_or(item).to_string(),
        _ => item.to_string(),
    }
}

/// The conversation an item's origin message is in (`steve` for the web's; `chan:…` for an IM
/// space's): its flow-back goes there.
fn conv_of(db: &Db, origin: &str) -> String {
    db.message(origin)
        .ok()
        .flatten()
        .map(|m| m.space)
        .unwrap_or_else(|| super::MAIN.into())
}

fn non_empty_reply_to(m: &Message) -> Option<&str> {
    m.meta
        .get("reply_to")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_reply_to(
    db: &Db,
    previous_host: Option<&Message>,
    ti: &steve_store::thread::DispatchRef,
) -> Result<String> {
    if let Some(reply_to) = previous_host.and_then(non_empty_reply_to) {
        return Ok(reply_to.to_owned());
    }
    if let Some(reply_id) = ti.reply_message_id.as_deref()
        && previous_host.is_none_or(|m| m.id != reply_id)
        && let Some(reply_msg) = db.message(reply_id)?
        && let Some(reply_to) = non_empty_reply_to(&reply_msg)
    {
        return Ok(reply_to.to_owned());
    }
    Ok(ti.origin_message_id.clone())
}

/// Post `u` for `item` if it came from the conversation; the message whose card shows it.
pub fn flow(db: &Db, item: &str, u: Update<'_>) -> Result<Option<String>> {
    let Some(ti) = db
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, item))?
    else {
        return Ok(None);
    };
    if !ti.follow && !ALWAYS.contains(&u.kind) {
        return Ok(None);
    }
    let at = now();
    let space = conv_of(db, &ti.origin_message_id);
    let visible: Vec<Message> = db
        .messages_in(&ti.workspace_id, &space, FLOWBACK_HOST_SCAN_LIMIT)?
        .into_iter()
        .filter(|m| !hidden(m))
        .collect();
    let h = host(&visible, item, ti.reply_message_id.as_deref());
    let below = h.map_or(usize::MAX, |i| visible.len() - 1 - i);
    let card = merged(h.and_then(|i| card_of(&visible[i])), item, &u, at);
    /* an answer to a question is worth reading where the user is now, like the user's input */
    let urgent = u.needs_you() || (u.kind == "deliver" && u.full);
    let text = headline(item, &card);
    if let Some(i) = h
        && !(urgent && below >= FAR)
    {
        let m = &visible[i];
        let meta = with_meta(m, |o| {
            o.insert("card".into(), card.clone());
        });
        if card_only(m) {
            db.store().messages().patch_text_meta(&m.id, &text, &meta)?;
        } else {
            db.message_patch_meta(&m.id, &meta)?;
        }
        db.store()
            .write(|w| steve_store::thread::set_dispatch_last_post(w, item, at))?;
        return Ok(Some(m.id.clone()));
    }
    let reply_to = resolve_reply_to(db, h.map(|i| &visible[i]), &ti)?;
    if let Some(i) = h {
        release_host(db, &visible[i])?;
    }
    /* a question's answer is a normal message (the summary is its text); otherwise the card is the message */
    let full = u.kind == "deliver" && u.full;
    let text = if full { u.text } else { text };
    let meta = json!({"card": card, "card_only": !full, "reply_to": reply_to});
    let id = db.message_add_in(&ti.workspace_id, &space, "steve", &text, Some(item), &meta)?;
    db.store()
        .write(|w| steve_store::thread::set_dispatch_last_post(w, item, at))?;
    Ok(Some(id))
}

/// [`flow`] that only logs a failure: flow-back never breaks the item operation it hangs off.
pub fn flow_quiet(db: &Db, item: &str, u: Update<'_>) -> Option<String> {
    match flow(db, item, u) {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(item, "thread flow-back: {e}");
            None
        }
    }
}

/// The item is working again (it went on, was resumed, or handed to Steve): a failure its card still
/// shows is over. The card goes back to running in place, never moves, and is left alone in any other
/// state; the failure itself stays in the item's timeline. No-op for items not made from the conversation.
pub fn recover(db: &Db, item: &str) -> Result<()> {
    let Some(ti) = db
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, item))?
    else {
        return Ok(());
    };
    let visible: Vec<Message> = db
        .messages_in(
            &ti.workspace_id,
            &conv_of(db, &ti.origin_message_id),
            FLOWBACK_HOST_SCAN_LIMIT,
        )?
        .into_iter()
        .filter(|m| !hidden(m))
        .collect();
    let Some(m) = host(&visible, item, ti.reply_message_id.as_deref()).map(|i| &visible[i]) else {
        return Ok(());
    };
    let Some(c) = card_of(m).filter(|c| c["state"] == "fail") else {
        return Ok(());
    };
    let card = merged(
        Some(c),
        item,
        &Update {
            kind: "run",
            ..Default::default()
        },
        now(),
    );
    let meta = with_meta(m, |o| {
        o.insert("card".into(), card.clone());
    });
    if card_only(m) {
        db.store()
            .messages()
            .patch_text_meta(&m.id, &headline(item, &card), &meta)?;
        Ok(())
    } else {
        db.message_patch_meta(&m.id, &meta)
    }
}

/// [`recover`] that only logs a failure.
pub fn recover_quiet(db: &Db, item: &str) {
    if let Err(e) = recover(db, item) {
        tracing::warn!(item, "thread card: {e}");
    }
}

/// The card goes on `msg` (Steve's announcement of the item, or its acknowledgement of the user's latest
/// message to it): the card it had elsewhere comes along, that message lets it go. No-op for items not
/// made from the conversation.
pub fn adopt(db: &Db, item: &str, msg: &str) -> Result<()> {
    let Some(ti) = db
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, item))?
    else {
        return Ok(());
    };
    let visible: Vec<Message> = db
        .messages_in(
            &ti.workspace_id,
            &conv_of(db, &ti.origin_message_id),
            FLOWBACK_HOST_SCAN_LIMIT,
        )?
        .into_iter()
        .filter(|m| !hidden(m) && m.id != msg)
        .collect();
    let mut card = json!({"item": item, "state": "run", "at": now()});
    if let Some(i) = host(
        &visible,
        item,
        ti.reply_message_id.as_deref().filter(|r| *r != msg),
    ) {
        let m = &visible[i];
        if let Some(c) = card_of(m) {
            card = c.clone();
        }
        release_host(db, m)?;
    }
    if let Some(m) = db.message(msg)? {
        let meta = with_meta(&m, |o| {
            o.insert("card".into(), card);
        });
        db.message_patch_meta(msg, &meta)?;
    }
    Ok(())
}

/// [`adopt`] that only logs a failure.
pub fn adopt_quiet(db: &Db, item: &str, msg: &str) {
    if let Err(e) = adopt(db, item, msg) {
        tracing::warn!(item, "thread card: {e}");
    }
}

/// The delivery summary as it goes back: the first paragraph, or all of it (≤4000) when the item came
/// from a question.
pub fn delivery(db: &Db, item: &str, summary: &str) -> Result<(String, bool)> {
    let q = db
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, item))?
        .is_some_and(|t| t.from_question);
    Ok(if q {
        (js_head(summary.trim(), 4000).to_string(), true)
    } else {
        (first_paragraph(summary), false)
    })
}

fn delivery_offer_key(item_id: &str, cycle: i64, delivery_revision: i64) -> String {
    format!("{item_id}:{cycle}:{delivery_revision}")
}

struct DeliveryInflightGuard {
    core: Core,
    key: String,
}

impl Drop for DeliveryInflightGuard {
    fn drop(&mut self) {
        super::lock(&self.core.0.delivery_offer_inflight).remove(&self.key);
    }
}

enum DeliveryHostCheck {
    Stale,
    Already,
    Ready(Box<(crate::repo::Item, Message)>),
}

#[derive(Clone, Copy)]
enum DeliveryOfferOutcome {
    Generated,
    Empty,
    Duplicate,
    Stale,
    Already,
    Failed,
}

impl DeliveryOfferOutcome {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Generated => "generated",
            Self::Empty => "empty",
            Self::Duplicate => "duplicate",
            Self::Stale => "stale",
            Self::Already => "already",
            Self::Failed => "failed",
        }
    }
}

fn record_delivery_offer_outcome(outcome: DeliveryOfferOutcome, elapsed_secs: Option<f64>) {
    let outcome_label = outcome.as_str();
    metrics::counter!("steve_delivery_offer_total", "outcome" => outcome_label).increment(1);
    if let Some(secs) = elapsed_secs {
        metrics::histogram!(
            "steve_delivery_offer_duration_seconds",
            "outcome" => outcome_label
        )
        .record(secs);
    }
}

fn find_delivery_host(
    db: &Db,
    item: &crate::repo::Item,
    hint_msg_id: &str,
) -> Result<Option<Message>> {
    if let Some(m) = db.message(hint_msg_id)?
        && m.workspace_id == item.workspace_id
        && !hidden(&m)
        && card_of(&m).is_some_and(|c| c["item"] == item.id)
    {
        return Ok(Some(m));
    }
    let Some(ti) = db
        .store()
        .read(|r| steve_store::thread::dispatch_by_item(r, &item.id))?
    else {
        return Ok(None);
    };
    let space = conv_of(db, &ti.origin_message_id);
    let messages = db.messages_in(&ti.workspace_id, &space, FLOWBACK_HOST_SCAN_LIMIT)?;
    Ok(messages
        .into_iter()
        .rev()
        .find(|m| !hidden(m) && card_of(m).is_some_and(|c| c["item"] == item.id)))
}

/// Tag a delivery batch with `round_key`, disambiguate any IDs colliding with `taken_offers`,
/// rewrite intra-batch `deps` to follow renamed IDs, and merge with prior `taken_offers`.
fn isolate_delivery_round_offers(
    taken_offers: Vec<ThreadOffer>,
    mut new_offers: Vec<ThreadOffer>,
    round_key: &str,
    delivery_revision: i64,
) -> (Vec<ThreadOffer>, Vec<ThreadOffer>) {
    let mut assigned: BTreeSet<String> = taken_offers.iter().map(|o| o.id.clone()).collect();
    let batch_ids: BTreeSet<String> = new_offers.iter().map(|o| o.id.clone()).collect();
    let mut renamed: HashMap<String, String> = HashMap::new();
    for offer in &mut new_offers {
        offer.round = Some(round_key.to_owned());
        if !assigned.insert(offer.id.clone()) {
            let old_id = offer.id.clone();
            let mut n = 1usize;
            loop {
                let cand = format!("{old_id}-r{delivery_revision}-{n}");
                if !batch_ids.contains(&cand) && assigned.insert(cand.clone()) {
                    offer.id = cand.clone();
                    renamed.insert(old_id, cand);
                    break;
                }
                n += 1;
            }
        }
    }
    if !renamed.is_empty() {
        for offer in &mut new_offers {
            for dep in &mut offer.deps {
                if let Some(mapped) = renamed.get(dep) {
                    *dep = mapped.clone();
                }
            }
        }
    }
    let mut combined = taken_offers;
    combined.extend(new_offers.iter().cloned());
    (combined, new_offers)
}

fn assess_delivery_host(
    core: &Core,
    job: &DeliveryOfferJob,
    key: &str,
) -> Result<DeliveryHostCheck> {
    let Some(item) = core.store().item(&job.item_id)? else {
        return Ok(DeliveryHostCheck::Stale);
    };
    if item.workspace_id != job.ws
        || item.cycle != job.cycle
        || item.delivery_revision != job.delivery_revision
        || matches!(
            item.outcome.as_deref(),
            Some("cancelled" | "failed" | "superseded")
        )
    {
        return Ok(DeliveryHostCheck::Stale);
    }
    let Some(host) = find_delivery_host(core.store(), &item, &job.message_id)? else {
        return Ok(DeliveryHostCheck::Stale);
    };
    let already_stamped = host.meta.get("delivery_offer_key").and_then(Value::as_str) == Some(key)
        || host
            .meta
            .get("card")
            .and_then(|c| c.get("offer_delivery_key"))
            .and_then(Value::as_str)
            == Some(key);
    if already_stamped {
        return Ok(DeliveryHostCheck::Already);
    }
    Ok(DeliveryHostCheck::Ready(Box::new((item, host))))
}

impl Core {
    /// Run the standard "answer -> offer" extraction on an item's delivery flow-back, attaching
    /// any actionable follow-up offers (including exclusive option groups) onto the flow-back host
    /// message at most once per `(item, cycle, delivery_revision)`.
    pub async fn evaluate_delivery_offers(
        &self,
        job: DeliveryOfferJob,
    ) -> Result<Vec<ThreadOffer>> {
        let key = delivery_offer_key(&job.item_id, job.cycle, job.delivery_revision);
        let _inflight = {
            let mut set = super::lock(&self.0.delivery_offer_inflight);
            if !set.insert(key.clone()) {
                record_delivery_offer_outcome(DeliveryOfferOutcome::Duplicate, None);
                return Ok(vec![]);
            }
            DeliveryInflightGuard {
                core: self.clone(),
                key: key.clone(),
            }
        };
        let Ok(_permit) = self.0.delivery_offer_permits.clone().acquire_owned().await else {
            return Ok(vec![]);
        };
        let (item, _host) = match assess_delivery_host(self, &job, &key)? {
            DeliveryHostCheck::Stale => {
                record_delivery_offer_outcome(DeliveryOfferOutcome::Stale, None);
                return Ok(vec![]);
            }
            DeliveryHostCheck::Already => {
                record_delivery_offer_outcome(DeliveryOfferOutcome::Already, None);
                return Ok(vec![]);
            }
            DeliveryHostCheck::Ready(pair) => *pair,
        };
        let goal = self.store().goal(&job.item_id).unwrap_or_default();
        let started = std::time::Instant::now();
        let raw_offers = match crate::stats::tagged(
            "chat",
            &job.ws,
            crate::gateway::delivery_offers(
                self.gw(),
                &crate::gateway::DeliveryOfferInput {
                    item_id: &item.id,
                    item_title: &item.title,
                    item_goal: &goal,
                    summary: &job.summary,
                    outputs: &job.outputs,
                    checks: &job.checks,
                    project: item.project_id.as_deref(),
                },
            ),
        )
        .await
        {
            Ok(offers) => offers,
            Err(e) => {
                record_delivery_offer_outcome(
                    DeliveryOfferOutcome::Failed,
                    Some(started.elapsed().as_secs_f64()),
                );
                return Err(e);
            }
        };

        let _acting = super::lock(&self.0.thread.acting);
        let (item, host) = match assess_delivery_host(self, &job, &key)? {
            DeliveryHostCheck::Stale => {
                record_delivery_offer_outcome(
                    DeliveryOfferOutcome::Stale,
                    Some(started.elapsed().as_secs_f64()),
                );
                return Ok(vec![]);
            }
            DeliveryHostCheck::Already => {
                record_delivery_offer_outcome(
                    DeliveryOfferOutcome::Already,
                    Some(started.elapsed().as_secs_f64()),
                );
                return Ok(vec![]);
            }
            DeliveryHostCheck::Ready(pair) => *pair,
        };

        let mut meta = super::meta_of(&host);
        meta.insert("delivery_offer_key".into(), json!(key));
        if let Some(card) = meta.get_mut("card").and_then(Value::as_object_mut) {
            card.insert("offer_delivery_key".into(), json!(key));
        }

        let taken_offers: Vec<ThreadOffer> = super::offer::parse_offers(&host.meta)
            .into_iter()
            .filter(|o| o.state == OfferState::Taken)
            .collect();

        if raw_offers.is_empty() {
            if taken_offers.is_empty() {
                meta.remove("offers");
                meta.remove("offers_at");
            } else {
                meta.insert("offers".into(), serde_json::to_value(&taken_offers)?);
            }
            self.store()
                .message_patch_meta(&host.id, &Value::Object(meta))?;
            record_delivery_offer_outcome(
                DeliveryOfferOutcome::Empty,
                Some(started.elapsed().as_secs_f64()),
            );
            return Ok(vec![]);
        }

        let normalized = self.offers_meta(&job.ws, &raw_offers, item.project_id.as_deref(), &[])?;
        let new_offers: Vec<ThreadOffer> = serde_json::from_value(normalized)?;
        let (combined, finalized_offers) =
            isolate_delivery_round_offers(taken_offers, new_offers, &key, job.delivery_revision);
        meta.insert("offers".into(), serde_json::to_value(&combined)?);
        meta.insert("offers_at".into(), json!(now()));
        meta.insert("offer_source_item".into(), json!(item.id));
        self.store()
            .message_patch_meta(&host.id, &Value::Object(meta))?;
        self.fold_offers(&job.ws, &host.id)?;
        record_delivery_offer_outcome(
            DeliveryOfferOutcome::Generated,
            Some(started.elapsed().as_secs_f64()),
        );
        Ok(finalized_offers)
    }
}

#[cfg(test)]
mod tests {
    use super::isolate_delivery_round_offers;
    use steve_types::{OfferState, ThreadOffer};

    fn mk_offer(id: &str, state: OfferState, deps: Vec<&str>, group: Option<&str>) -> ThreadOffer {
        ThreadOffer {
            id: id.to_owned(),
            title: id.to_owned(),
            goal: id.to_owned(),
            project: None,
            tags: vec![],
            bot: None,
            node: None,
            node_tags: vec![],
            deps: deps.into_iter().map(str::to_owned).collect(),
            relations: vec![],
            group: group.map(str::to_owned),
            recommended: false,
            rationale: None,
            why: None,
            reason: None,
            rejected: None,
            warnings: vec![],
            title_fallback: false,
            project_needed: false,
            explicit_no_project: false,
            project_candidates: vec![],
            state,
            item: (state == OfferState::Taken).then(|| "ST-99".to_owned()),
            proposal_id: None,
            folded: None,
            round: None,
        }
    }

    #[test]
    fn isolate_delivery_round_offers_stamps_round_and_rewrites_colliding_deps() {
        let mut old_a = mk_offer("A", OfferState::Taken, vec![], Some("plan"));
        old_a.round = Some("ST-1:1:1".into());
        let old_b = mk_offer("A-r2-1", OfferState::Taken, vec![], None);
        let new_batch = vec![
            mk_offer("A", OfferState::Open, vec![], None),
            mk_offer("A-r2-1", OfferState::Open, vec!["A"], None),
            mk_offer("C", OfferState::Open, vec!["A", "ST-1"], Some("plan")),
        ];
        let (combined, finalized) =
            isolate_delivery_round_offers(vec![old_a, old_b], new_batch, "ST-1:1:2", 2);

        assert_eq!(combined.len(), 5);
        assert_eq!(finalized.len(), 3);
        assert!(
            finalized
                .iter()
                .all(|o| o.round.as_deref() == Some("ST-1:1:2"))
        );
        assert_eq!(finalized[0].id, "A-r2-2");
        assert_eq!(finalized[1].id, "A-r2-1-r2-1");
        assert_eq!(finalized[1].deps, vec!["A-r2-2".to_string()]);
        assert_eq!(
            finalized[2].deps,
            vec!["A-r2-2".to_string(), "ST-1".to_string()]
        );
        assert_eq!(combined[2].id, "A-r2-2");
        assert_eq!(
            combined[4].deps,
            vec!["A-r2-2".to_string(), "ST-1".to_string()]
        );
    }

    #[test]
    fn release_host_skips_noop_write_for_legacy_null_meta_reply_without_card() {
        let k = crate::testkit::Kit::new();
        let db = k.db();
        let id = db
            .message_add(
                crate::repo::WS,
                "steve",
                "好，停下了。",
                None,
                Some(&serde_json::json!({"origin": "pre_patch"})),
            )
            .expect("insert main-thread reply");
        let mut legacy_null_host = db.message(&id).unwrap().unwrap();
        legacy_null_host.meta = serde_json::Value::Null;

        // Before this guard, `with_meta` produced `{}` on a non-card-only row with NULL meta,
        // tripping `StoreError::UntypedSteveMessage` inside `message_patch_meta`.
        super::release_host(db, &legacy_null_host)
            .expect("release_host without card or hidden change must be a no-op");
        assert_eq!(
            db.message(&id).unwrap().unwrap().meta,
            serde_json::json!({"origin": "pre_patch"})
        );
    }
}
