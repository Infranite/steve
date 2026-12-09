//! Offers and conversation-originated items backed by durable `thread_dispatch_refs`
//! (at most one `create_item` dispatch per origin message across races, retries, and restarts).

use super::project_infer::ProjectCandidate;
use super::{lock, meta_of};
use crate::Core;
use crate::error::{CoreError, Result};
use crate::gateway::{
    MAX_NODE_TAGS_PER_ITEM, MAX_OFFER_GROUP_CHARS, MAX_OFFER_KEY_CHARS, MAX_OFFER_RATIONALE_CHARS,
    MAX_OFFERS_PER_REPLY, Offer,
};
use crate::intake::{CoreItemOrigin, ItemCandidate};
use crate::orchestrator::{CreateItem, normalize_node_tags};
use crate::repo::{BotExt, FileRef, Item, Message};
use crate::util::{js_head, js_len, now};
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::LazyLock;
use steve_store::{DispatchClaim, PendingChatOrigin, ReceiptDispatch, thread};
use steve_types::{
    CreateProposalRequest, IntakeOutcome, ItemIntakePath, ItemProposalSample, OfferState,
    OfferWarning, PlacementBlocked, PlacementBlocker, PlacementReason, PlacementRejection,
    ProposalProjectAssignMode, ProposalSourceKind, RequestedBy, SourceRef, ThreadOffer,
};

fn record_dispatch_invalid_choice(source: &'static str, reason: PlacementRejection) {
    let reason_code = reason.as_str();
    metrics::counter!(
        "steve_dispatch_invalid_choice_total",
        "source" => source,
        "reason" => reason_code
    )
    .increment(1);
}

fn record_offer_bot_override(from: &'static str) {
    metrics::counter!("steve_offer_bot_override_total", "from" => from).increment(1);
}

fn record_offer_action(action: &'static str, bot_override: &'static str) {
    thread_local! {
        static ACTION_TOTAL: std::cell::RefCell<
            std::collections::HashMap<(&'static str, &'static str), metrics::Counter>,
        > = std::cell::RefCell::new(std::collections::HashMap::new());
    }
    ACTION_TOTAL.with(|cache| {
        cache
            .borrow_mut()
            .entry((action, bot_override))
            .or_insert_with(|| {
                metrics::counter!(
                    "steve_offer_action_total",
                    "action" => action,
                    "bot_override" => bot_override
                )
            })
            .increment(1);
    });
}

/// Optional placement/project override supplied when accepting an offer.
#[derive(Debug, Clone, Default)]
pub struct OfferOverride {
    pub bot: Option<String>,
    /// `None`: keep offer's node; `Some(None)`: clear to auto; `Some(Some(id))`: pin Node.
    pub node: Option<Option<String>>,
    /// `None`: keep offer's `node_tags`; `Some(tags)`: replace required Node tags.
    pub node_tags: Option<Vec<String>>,
    /// `None`: keep offer's project; `Some(None)`: unbind project; `Some(Some(id))`: set project.
    pub project: Option<Option<String>>,
}

/// Per-offer override entry inside a batch dispatch (`TakeAll`).
#[derive(Debug, Clone, Default)]
pub struct OfferBatchItem {
    pub offer_id: String,
    pub overrides: OfferOverride,
}

/// Action requested against one or all offers carried by a Steve answer message.
#[derive(Debug, Clone)]
pub enum OfferAction {
    TakeOne {
        offer_id: Option<String>,
        overrides: OfferOverride,
    },
    TakeAll {
        items: Vec<OfferBatchItem>,
    },
    /// Dismiss targeted open offers, or all open offers when `offer_ids` is empty.
    Dismiss {
        offer_ids: Vec<String>,
    },
    /// Park targeted open offers (or all open offers when `offer_ids` is empty) into the Proposal Pool.
    Park {
        offer_ids: Vec<String>,
        reason: Option<String>,
    },
}

/// Minimum number of options needed to form a mutually exclusive OFFER group; singleton groups collapse into ordinary independent offers.
const MIN_EXCLUSIVE_GROUP_OPTIONS: usize = 2;
/// Maximum delivery summary characters embedded in an item opening so recent chat turns stay within the 6000-char opening budget.
const MAX_OPENING_DELIVERY_SUMMARY_CHARS: usize = 2000;
/// Lookback window (24 hours in ms) during which an un-acted offer card remains eligible for natural-language confirmation/routing.
const ACTIVE_OFFER_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// Surface from which the user started an OFFER (card UI click vs. conversational chat reply).
#[derive(Clone, Copy)]
pub(crate) enum OfferActionSource {
    Card,
    Chat,
}

impl OfferActionSource {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Card => "card",
            Self::Chat => "chat",
        }
    }
}

/// Exclusive group key scoped by `(delivery_round, group)` so rework re-deliveries never collide with prior rounds.
type ExclusiveGroupKey = (Option<String>, String);

fn exclusive_group_key(offer: &ThreadOffer) -> Option<ExclusiveGroupKey> {
    offer
        .group
        .as_ref()
        .map(|g| (offer.round.clone(), g.clone()))
}

fn active_round_offers<'a>(
    offers: &'a [ThreadOffer],
    meta: &serde_json::Map<String, Value>,
) -> Vec<&'a ThreadOffer> {
    if let Some(round) = meta.get("delivery_offer_key").and_then(Value::as_str) {
        let scoped: Vec<&ThreadOffer> = offers
            .iter()
            .filter(|o| o.round.as_deref() == Some(round))
            .collect();
        if !scoped.is_empty() {
            return scoped;
        }
    }
    offers.iter().collect()
}

/// Parse typed [`ThreadOffer`] entries from a message's `meta.offers` array.
pub(crate) fn parse_offers(meta: &Value) -> Vec<ThreadOffer> {
    meta.get("offers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value::<ThreadOffer>(v.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Open [`ThreadOffer`] entries on a message in order.
pub(crate) fn open_offers_of(meta: &Value) -> Vec<ThreadOffer> {
    parse_offers(meta)
        .into_iter()
        .filter(|o| o.state == OfferState::Open)
        .collect()
}

/// Whether a message carries at least one open [`ThreadOffer`].
pub(crate) fn has_open_offers(meta: &Value) -> bool {
    parse_offers(meta)
        .iter()
        .any(|o| o.state == OfferState::Open)
}

fn record_offer_dep_invalid(reason: &'static str) {
    metrics::counter!("steve_offer_dep_invalid_total", "reason" => reason).increment(1);
}

fn is_dep_reachable(from: &str, target: &str, edges: &HashMap<String, Vec<String>>) -> bool {
    let mut visited = BTreeSet::new();
    let mut stack = vec![from];
    while let Some(cur) = stack.pop() {
        if cur == target {
            return true;
        }
        if !visited.insert(cur) {
            continue;
        }
        if let Some(nexts) = edges.get(cur) {
            for next in nexts {
                stack.push(next.as_str());
            }
        }
    }
    false
}

fn wrap_offer_placement(offer: &ThreadOffer, err: CoreError) -> CoreError {
    match err {
        CoreError::Placement(blocked) => CoreError::OfferPlacement {
            offer_id: offer.id.clone(),
            offer_title: offer.title.clone(),
            blocked,
        },
        other => other,
    }
}

/// The result of a click on an offer, a suggestion card or a correction.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Handled {
    /// Steve's message that says what happened (or the message continued)
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<Item>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Item>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposal_ids: Vec<String>,
    /// it was handled before: nothing changed now (the API answers 409 with this result)
    #[serde(skip)]
    pub already: bool,
    /// Durable `thread_dispatch_refs.id` when this action created or appended to an item.
    #[serde(skip)]
    pub dispatch_ref_id: Option<String>,
}

fn resolve_target_offer_ids(offers: &[ThreadOffer], offer_ids: &[String]) -> Result<Vec<String>> {
    if offer_ids.is_empty() {
        return Ok(offers.iter().map(|o| o.id.clone()).collect());
    }
    let mut deduped = Vec::with_capacity(offer_ids.len());
    for raw in offer_ids {
        let id = raw.trim().to_owned();
        if id.is_empty() || !offers.iter().any(|o| o.id == id) {
            return Err(CoreError::Status(
                400,
                steve_i18n::t!("core.message.no_offer"),
            ));
        }
        if !deduped.contains(&id) {
            deduped.push(id);
        }
    }
    Ok(deduped)
}

/// A short reply that confirms Steve's last proposal.
static CONFIRM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(好|好的|好啊|行|可以|嗯|对|改吧|做吧|就这么办|按建议|按你说的|那就改|那就做|做成事项|改一下吧|好，?(改|做)吧)[。！!，,～~ ]*$")
        .expect("valid regex")
});

/// Whether `text` only confirms a proposal (“好/改吧/做吧/按建议/可以”).
pub(crate) fn confirms(text: &str) -> bool {
    CONFIRM.is_match(text.trim())
}

pub(crate) fn not_found() -> CoreError {
    CoreError::Status(404, steve_i18n::t!("core.message.not_found"))
}

/// What a new item made from the conversation needs.
pub(crate) struct ThreadItem<'a> {
    pub ws: &'a str,
    /// the user message it starts from
    pub origin: &'a str,
    pub title: String,
    pub title_fallback: bool,
    pub goal: String,
    pub bot: Option<String>,
    pub node: Option<String>,
    pub node_tags: Vec<String>,
    pub placement_reason: Option<PlacementReason>,
    pub placement_why: Option<String>,
    /// `None` lets the chosen Bot's `default_project` apply; `Some(None)` forces scratch; `Some(Some(id))` pins a project.
    pub project: Option<Option<String>>,
    pub tags: Vec<String>,
    pub deps: Vec<String>,
    pub files: Vec<FileRef>,
    pub from_question: bool,
    /// the answer it grows out of: the conversation up to it goes into the opening
    pub answer: Option<&'a Message>,
    /// the owner asked for it: work starts. Anyone else: a proposal the owner says yes to first.
    pub start: bool,
    /// The member who said it (`None`: not known), whose access the item's runs use.
    pub by: Option<String>,
    /// Stable per-offer dispatch slot inside `(ws, origin, "create_item")`.
    pub dispatch_slot: &'a str,
}

impl Default for ThreadItem<'_> {
    fn default() -> Self {
        Self {
            ws: "",
            origin: "",
            title: String::new(),
            title_fallback: false,
            goal: String::new(),
            bot: None,
            node: None,
            node_tags: Vec::new(),
            placement_reason: None,
            placement_why: None,
            project: None,
            tags: Vec::new(),
            deps: Vec::new(),
            files: Vec::new(),
            from_question: false,
            answer: None,
            start: true,
            by: None,
            dispatch_slot: "",
        }
    }
}

fn hm(t: i64, zone: steve_runtime::tz::Zone) -> String {
    zone.local(t)
        .map(|d| d.format("%H:%M").to_string())
        .unwrap_or_default()
}

pub(crate) enum ThreadItemOutcome {
    Item {
        item: Item,
        already: bool,
        dispatch_ref_id: String,
    },
    Deferred(IntakeOutcome),
}

impl Core {
    fn resolve_offer_tags(
        &self,
        ws: &str,
        tag_ids: &[String],
    ) -> Result<(Vec<String>, Vec<String>)> {
        let mut ids = Vec::new();
        let mut names = Vec::new();
        for id in tag_ids {
            let trimmed = id.trim();
            if trimmed.is_empty() || ids.iter().any(|seen| seen == trimmed) {
                continue;
            }
            if let Some(tag) = self.store().tag(trimmed)?.filter(|t| t.workspace_id == ws) {
                ids.push(tag.id);
                names.push(tag.name);
            }
        }
        Ok((ids, names))
    }

    fn assess_offer_placement(
        &self,
        ws: &str,
        bot_id: Option<&str>,
        project: Option<Option<&str>>,
        node: Option<&str>,
        node_tags: &[String],
        reason: Option<PlacementReason>,
        why: Option<String>,
        require_when_auto: bool,
    ) -> std::result::Result<
        (
            Option<String>,
            Option<String>,
            Option<PlacementReason>,
            Option<PlacementRejection>,
        ),
        CoreError,
    > {
        let db = self.store();
        let norm_tags = normalize_node_tags(node_tags)?;
        let (team, required_nodes) = db.store().read(|r| {
            let team = steve_store::bot_dispatch::selected(r, ws, None)?;
            let req = (!norm_tags.is_empty())
                .then(|| steve_store::nodes::with_all_tags(r, &norm_tags))
                .transpose()?;
            Ok::<_, steve_store::StoreError>((team, req))
        })?;
        let project_opt = project.map(|opt| opt.map(str::to_owned));
        let default_model = |rt_id: &str| self.models().agent_model(ws, rt_id);

        if let Some(chosen) = bot_id {
            let use_reason = reason.unwrap_or(PlacementReason::SteveSelected);
            match crate::placement::check_bot(
                db,
                self.rt(),
                &crate::placement::DispatchRequest {
                    workspace: ws,
                    bot: Some(chosen),
                    harness: None,
                    model: None,
                    effort: None,
                    team: team.as_ref(),
                    project: &project_opt,
                    required_specialties: &[],
                    node,
                    required_nodes: required_nodes.as_deref(),
                    excluded_bots: &[],
                    allow_main: use_reason != PlacementReason::SteveSelected,
                },
                default_model,
                use_reason,
                why,
            ) {
                Ok((placement, _)) => Ok((
                    Some(placement.explanation.bot.as_str().to_owned()),
                    placement.explanation.why,
                    Some(placement.explanation.reason),
                    None,
                )),
                Err(CoreError::Placement(blocked)) => Err(CoreError::Placement(blocked)),
                Err(e) => Err(e),
            }
        } else {
            let assessed = crate::placement::eligible(
                db,
                self.rt(),
                &crate::placement::DispatchRequest {
                    workspace: ws,
                    bot: None,
                    harness: None,
                    model: None,
                    effort: None,
                    team: team.as_ref(),
                    project: &project_opt,
                    required_specialties: &[],
                    node,
                    required_nodes: required_nodes.as_deref(),
                    excluded_bots: &[],
                    allow_main: false,
                },
                default_model,
            )?;
            if require_when_auto && assessed.candidates.is_empty() {
                return Err(CoreError::Placement(PlacementBlocked {
                    reason: assessed
                        .primary_rejection
                        .unwrap_or(PlacementRejection::NoCandidates),
                    rejected: assessed.rejected,
                }));
            }
            Ok(match assessed.candidates.as_slice() {
                [] => (
                    None,
                    None,
                    None,
                    Some(
                        assessed
                            .primary_rejection
                            .unwrap_or(PlacementRejection::NoCandidates),
                    ),
                ),
                [only] => (
                    Some(only.bot.id.clone()),
                    None,
                    Some(PlacementReason::OnlyEligible),
                    None,
                ),
                _ => (None, None, None, None),
            })
        }
    }

    /// `meta.offers` of an answer: assigns stable ids, resolves sibling deps, validates
    /// placement constraints without silently swapping explicit Bots/Nodes, and fills the sole
    /// eligible executor when Steve omitted `bot`.
    pub(crate) fn offers_meta(
        &self,
        ws: &str,
        raw_offers: &[Offer],
        default_project: Option<&str>,
        tag_ids: &[String],
    ) -> Result<Value> {
        self.offers_meta_with(ws, raw_offers, default_project, tag_ids, false, &[])
    }

    pub(crate) fn offers_meta_with(
        &self,
        ws: &str,
        raw_offers: &[Offer],
        default_project: Option<&str>,
        tag_ids: &[String],
        project_needed: bool,
        project_candidates: &[ProjectCandidate],
    ) -> Result<Value> {
        let (tags, _tag_names) = self.resolve_offer_tags(ws, tag_ids)?;
        let capped: Vec<&Offer> = raw_offers.iter().take(MAX_OFFERS_PER_REPLY).collect();
        let mut truncated_keys: BTreeSet<String> = BTreeSet::new();
        for (idx, o) in raw_offers.iter().enumerate().skip(MAX_OFFERS_PER_REPLY) {
            truncated_keys.insert((idx + 1).to_string());
            if let Some(k) = o
                .key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| js_head(s, MAX_OFFER_KEY_CHARS).to_string())
            {
                truncated_keys.insert(k);
            }
        }

        let declared_keys: BTreeSet<String> = capped
            .iter()
            .filter_map(|o| {
                o.key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| js_head(s, MAX_OFFER_KEY_CHARS).to_string())
            })
            .collect();

        let mut ids = Vec::with_capacity(capped.len());
        let mut warnings_by_idx: Vec<Vec<OfferWarning>> = Vec::with_capacity(capped.len());
        let mut key_to_id: HashMap<String, String> = HashMap::new();
        let mut used_ids: BTreeSet<String> = BTreeSet::new();
        for (idx, o) in capped.iter().enumerate() {
            let candidate = o
                .key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| js_head(s, MAX_OFFER_KEY_CHARS).to_string());
            let mut warnings = Vec::new();
            let id = match candidate {
                Some(ref k) if used_ids.insert(k.clone()) => {
                    key_to_id.entry(k.clone()).or_insert_with(|| k.clone());
                    k.clone()
                }
                dup => {
                    if let Some(k) = dup {
                        tracing::warn!(ws, key = %k, "duplicate offer key; assigning generated id");
                        warnings.push(OfferWarning::DuplicateKey { key: k });
                    }
                    let mut n = idx + 1;
                    let mut gen_id = n.to_string();
                    while used_ids.contains(&gen_id) || declared_keys.contains(&gen_id) {
                        n += 1;
                        gen_id = n.to_string();
                    }
                    used_ids.insert(gen_id.clone());
                    gen_id
                }
            };
            ids.push(id);
            warnings_by_idx.push(warnings);
        }
        if raw_offers.len() > MAX_OFFERS_PER_REPLY
            && let Some(first_warnings) = warnings_by_idx.first_mut()
        {
            tracing::warn!(
                ws,
                kept = MAX_OFFERS_PER_REPLY,
                total = raw_offers.len(),
                "truncating excess offer proposals beyond per-reply cap"
            );
            record_offer_dep_invalid("truncated");
            first_warnings.push(OfferWarning::OffersTruncated {
                kept: MAX_OFFERS_PER_REPLY as u32,
                total: raw_offers.len() as u32,
            });
        }
        // Register 1-based positional aliases only for indices not claimed by any explicit key.
        for (idx, id) in ids.iter().enumerate() {
            let fallback_id = (idx + 1).to_string();
            if !declared_keys.contains(&fallback_id) {
                key_to_id.entry(fallback_id).or_insert_with(|| id.clone());
            }
        }

        let mut raw_groups: Vec<Option<String>> = Vec::with_capacity(capped.len());
        let mut group_counts: HashMap<String, usize> = HashMap::new();
        for o in &capped {
            let group = o
                .group
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| js_head(s, MAX_OFFER_GROUP_CHARS).trim().to_owned())
                .filter(|s| !s.is_empty());
            if let Some(ref g) = group {
                *group_counts.entry(g.clone()).or_insert(0) += 1;
            }
            raw_groups.push(group);
        }
        let mut normalized_groups: Vec<Option<String>> = Vec::with_capacity(capped.len());
        let mut normalized_recommended: Vec<bool> = Vec::with_capacity(capped.len());
        let mut recommended_seen: BTreeSet<String> = BTreeSet::new();
        for (idx, o) in capped.iter().enumerate() {
            let group = raw_groups[idx]
                .as_ref()
                .filter(|g| {
                    group_counts.get(*g).copied().unwrap_or(0) >= MIN_EXCLUSIVE_GROUP_OPTIONS
                })
                .cloned();
            let recommended = if let Some(ref g) = group {
                o.recommended && recommended_seen.insert(g.clone())
            } else {
                false
            };
            normalized_groups.push(group);
            normalized_recommended.push(recommended);
        }
        let id_to_group: HashMap<&str, &str> = ids
            .iter()
            .zip(&normalized_groups)
            .filter_map(|(id, g)| g.as_deref().map(|grp| (id.as_str(), grp)))
            .collect();

        let mut dag_edges: HashMap<String, Vec<String>> = HashMap::new();
        let mut out = Vec::with_capacity(capped.len());
        for (idx, o) in capped.iter().enumerate() {
            let own_id = ids[idx].clone();
            let own_group = normalized_groups[idx].clone();
            let own_recommended = normalized_recommended[idx];
            let own_rationale = o
                .rationale
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| js_head(s, MAX_OFFER_RATIONALE_CHARS).to_string());
            let mut warnings = std::mem::take(&mut warnings_by_idx[idx]);
            let (eff_project, assess_project, explicit_no_project) = match &o.project {
                None => match default_project {
                    Some(p) => (Some(p.to_owned()), Some(Some(p.to_owned())), false),
                    None => (None, None, false),
                },
                Some(None) => (None, Some(None), true),
                Some(Some(p)) => (Some(p.clone()), Some(Some(p.clone())), false),
            };
            let node = match o.node.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => Some(
                    self.store()
                        .store()
                        .read(|r| steve_store::node_directory::resolve_workspace_node(r, ws, raw))?
                        .unwrap_or_else(|| raw.to_owned()),
                ),
                None => None,
            };
            let mut deps = Vec::new();
            for raw_dep in &o.deps {
                let dep = raw_dep.trim();
                if dep.is_empty() {
                    continue;
                }
                if let Some(sib) = key_to_id.get(dep) {
                    if sib == &own_id {
                        tracing::warn!(ws, offer = %own_id, dep, "ignoring self dependency on offer");
                        record_offer_dep_invalid("self");
                        warnings.push(OfferWarning::SelfDep {
                            dep: dep.to_owned(),
                        });
                        continue;
                    }
                    if let Some(ref grp) = own_group
                        && id_to_group.get(sib.as_str()).copied() == Some(grp.as_str())
                    {
                        tracing::warn!(ws, offer = %own_id, dep = %sib, group = %grp, "ignoring dependency within same exclusive offer group");
                        record_offer_dep_invalid("exclusive_group");
                        warnings.push(OfferWarning::ExclusiveGroupDep { dep: sib.clone() });
                        continue;
                    }
                    if is_dep_reachable(sib, &own_id, &dag_edges) {
                        tracing::warn!(ws, offer = %own_id, dep = %sib, "breaking cyclic dependency on offer");
                        record_offer_dep_invalid("cycle");
                        warnings.push(OfferWarning::CycleBroken { dep: sib.clone() });
                        continue;
                    }
                    if !deps.contains(sib) {
                        deps.push(sib.clone());
                        dag_edges
                            .entry(own_id.clone())
                            .or_default()
                            .push(sib.clone());
                    }
                } else if truncated_keys.contains(dep) {
                    tracing::warn!(ws, offer = %own_id, dep, "ignoring dependency on offer beyond cap");
                    record_offer_dep_invalid("beyond_cap");
                    warnings.push(OfferWarning::BeyondCapDep {
                        dep: dep.to_owned(),
                    });
                } else {
                    let upper = dep.trim_start_matches('#').to_uppercase();
                    if let Some(item_id) = self
                        .store()
                        .item(&upper)?
                        .filter(|i| i.workspace_id == ws && i.kind == "task")
                        .map(|i| i.id)
                    {
                        if !deps.contains(&item_id) {
                            deps.push(item_id);
                        }
                    } else {
                        tracing::warn!(ws, offer = %own_id, dep, "ignoring unknown dependency on offer");
                        record_offer_dep_invalid("unknown");
                        warnings.push(OfferWarning::UnknownDep {
                            dep: dep.to_owned(),
                        });
                    }
                }
            }

            let (node_tags, tags_invalid) = match normalize_node_tags(&o.node_tags) {
                Ok(valid) => (valid, false),
                Err(_) => {
                    tracing::warn!(ws, offer = %own_id, "invalid or excess node_tags on offer");
                    warnings.push(OfferWarning::InvalidNodeTags);
                    let mut valid = Vec::new();
                    for raw in &o.node_tags {
                        if let Some(tag) = steve_store::nodes::tag_of(raw)
                            && !valid.contains(&tag)
                        {
                            valid.push(tag);
                            if valid.len() >= MAX_NODE_TAGS_PER_ITEM {
                                break;
                            }
                        }
                    }
                    (valid, true)
                }
            };

            let (bot, why, reason, rejected) = if tags_invalid {
                record_dispatch_invalid_choice("offer", PlacementRejection::Tag);
                (
                    o.bot.clone(),
                    o.why.clone(),
                    None,
                    Some(PlacementRejection::Tag),
                )
            } else if project_needed {
                // Do not pre-evaluate placement against an unset/scratch project before the owner picks one.
                (
                    o.bot.clone(),
                    o.bot.as_ref().and(o.why.clone()),
                    o.bot.as_ref().map(|_| PlacementReason::SteveSelected),
                    None,
                )
            } else {
                match self.assess_offer_placement(
                    ws,
                    o.bot.as_deref(),
                    assess_project.as_ref().map(|p| p.as_deref()),
                    node.as_deref(),
                    &node_tags,
                    o.bot.as_ref().map(|_| PlacementReason::SteveSelected),
                    o.why.clone(),
                    false,
                ) {
                    Ok(res) => res,
                    Err(CoreError::Placement(blocked)) => {
                        record_dispatch_invalid_choice("offer", blocked.reason);
                        (o.bot.clone(), o.why.clone(), None, Some(blocked.reason))
                    }
                    Err(e) => return Err(e),
                }
            };
            let mut relations: Vec<steve_types::OfferRelation> = Vec::new();
            for rel in &o.relations {
                let trimmed = rel.item.trim();
                let sibling = key_to_id.get(trimmed).or_else(|| {
                    key_to_id
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(trimmed))
                        .map(|(_, v)| v)
                });
                let (resolved_target, is_sibling, is_valid) = if let Some(sib) = sibling {
                    if sib == &own_id {
                        (String::new(), true, false)
                    } else {
                        (sib.clone(), true, true)
                    }
                } else {
                    let norm = trimmed.trim_start_matches('#').to_uppercase();
                    let ok = !norm.is_empty()
                        && self
                            .store()
                            .item(&norm)
                            .ok()
                            .flatten()
                            .is_some_and(|i| i.workspace_id == ws && i.kind == "task");
                    (norm, false, ok)
                };
                if is_valid
                    && !relations
                        .iter()
                        .any(|existing| existing.item_id.as_str() == resolved_target)
                {
                    let mut eff_kind = rel.kind;
                    if eff_kind == steve_types::ItemRelationKind::Blocks {
                        if is_sibling {
                            let same_group = own_group.as_ref().is_some_and(|grp| {
                                id_to_group.get(resolved_target.as_str()).copied()
                                    == Some(grp.as_str())
                            });
                            if same_group || is_dep_reachable(&resolved_target, &own_id, &dag_edges)
                            {
                                eff_kind = steve_types::ItemRelationKind::Relates;
                            } else if !deps.contains(&resolved_target) {
                                deps.push(resolved_target.clone());
                                dag_edges
                                    .entry(own_id.clone())
                                    .or_default()
                                    .push(resolved_target.clone());
                            }
                        } else if !deps.contains(&resolved_target) {
                            deps.push(resolved_target.clone());
                        }
                    }
                    relations.push(steve_types::OfferRelation {
                        item_id: resolved_target.into(),
                        kind: eff_kind,
                        reason: (!rel.why.trim().is_empty()).then(|| rel.why.trim().to_string()),
                        source: rel.source.clone(),
                    });
                }
            }
            out.push(ThreadOffer {
                id: own_id,
                title: o.title.clone(),
                goal: o.goal.clone(),
                project: eff_project,
                tags: tags.clone(),
                bot,
                node,
                node_tags,
                deps,
                relations,
                group: own_group,
                recommended: own_recommended,
                rationale: own_rationale,
                why,
                reason,
                rejected,
                warnings,
                title_fallback: o.title_fallback,
                project_needed,
                explicit_no_project,
                project_candidates: project_candidates.to_vec(),
                state: OfferState::Open,
                item: None,
                proposal_id: None,
                folded: None,
                round: None,
            });
        }
        Ok(serde_json::to_value(out)?)
    }

    /// A new offer folds older open offers in earlier replies (they stay clickable).
    pub(crate) fn fold_offers(&self, ws: &str, newest: &str) -> Result<()> {
        let space = self.conv_of(newest);
        if space.is_empty() {
            return Ok(());
        }
        for m in self.conv_messages(ws, &space)? {
            if m.id == newest {
                continue;
            }
            let mut offers = parse_offers(&m.meta);
            if offers.is_empty() {
                continue;
            }
            let mut changed = false;
            for o in &mut offers {
                if o.state == OfferState::Open && o.folded.is_none() {
                    o.folded = Some(true);
                    changed = true;
                }
            }
            if !changed {
                continue;
            }
            let mut meta = meta_of(&m);
            meta.insert("offers".into(), serde_json::to_value(&offers)?);
            self.store()
                .message_patch_meta(&m.id, &Value::Object(meta))?;
        }
        Ok(())
    }

    /// The opening of an item made from the conversation.
    pub(crate) fn opening_for(
        &self,
        ws: &str,
        origin: &str,
        goal: &str,
        answer: Option<&Message>,
    ) -> Result<String> {
        let all = match self.store().message(origin)? {
            Some(o) => {
                let upto = answer.map_or(o.created, |a| a.created.max(o.created));
                self.store()
                    .store()
                    .messages()
                    .list_until(ws, &o.space, upto, 200)?
            }
            None => vec![],
        };
        let Some(at) = all.iter().position(|m| m.id == origin) else {
            return Ok(format!("这件事来自你和用户的主线对话。\n目标：{goal}"));
        };
        let place = all[at]
            .meta
            .get("chan")
            .filter(|c| c.is_object())
            .map(|c| {
                format!(
                    "这件事来自{}「{}」里 {} 的消息（渠道对话，进展会回到那里）。",
                    c["provider"].as_str().unwrap_or("渠道"),
                    c["space_name"].as_str().unwrap_or(""),
                    c["sender"].as_str().unwrap_or("某人"),
                )
            })
            .unwrap_or_else(|| "这件事来自你和用户的主线对话。".to_string());
        let end = answer
            .and_then(|a| all.iter().position(|m| m.id == a.id))
            .unwrap_or(at)
            .max(at);
        let mut start = at;
        while start > 0
            && at - start < 7
            && all[start].created - all[start - 1].created <= 30 * 60 * 1000
        {
            start -= 1;
        }
        let zone = self
            .store()
            .store()
            .read(|r| steve_modules::zone::Zone::for_owner(r, ws))?;
        let zone = steve_runtime::tz::Zone::parse(zone.name()).expect("IANA zone");
        let line = |m: &Message| {
            let who = if m.author == "me" { "用户" } else { "Steve" };
            let mut s = format!(
                "  {who} {}：{}",
                hm(m.created, zone),
                js_head(&m.text, 4000)
            );
            let read: Vec<String> = m.meta["steps"]["tools"]
                .as_array()
                .map(|ts| {
                    ts.iter()
                        .filter(|t| t["name"] == "Read")
                        .filter_map(|t| t["args"]["brief"].as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if !read.is_empty() {
                s.push_str(&format!("\n    读过的文件：{}", read.join("、")));
            }
            if let Some(delivery) = m
                .meta
                .get("card")
                .and_then(|c| c.get("delivery"))
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|d| !d.is_empty() && !m.text.contains(*d))
            {
                s.push_str(&format!(
                    "\n    交付摘要：{}",
                    js_head(delivery, MAX_OPENING_DELIVERY_SUMMARY_CHARS)
                ));
            }
            s
        };
        let mut lines: Vec<String> = all[start..=end]
            .iter()
            .filter(|m| {
                m.id == origin || answer.is_some_and(|a| a.id == m.id) || m.item_id.is_none()
            })
            .map(line)
            .collect();
        while lines.len() > 2 && lines.iter().map(|l| js_len(l)).sum::<usize>() > 6000 {
            lines.remove(0);
        }
        Ok(format!(
            "{place}\n目标：{goal}\n对话里相关的部分（原文，旧→新）：\n{}\n用户后续在对话里说的话会转给你；你的交付摘要会贴回对话给用户看：第一段用三句话以内写结论，能单独读懂。",
            lines.join("\n")
        ))
    }

    /// Rebuilt opening and attachments for an item created from a conversation.
    pub(crate) fn thread_start(&self, item: &Item) -> Result<Option<(String, Vec<FileRef>)>> {
        let Some(ti) = self
            .store()
            .store()
            .read(|r| thread::dispatch_by_item(r, &item.id))?
        else {
            return Ok(None);
        };
        let goal = self.store().goal(&item.id).unwrap_or_default();
        let answer = self
            .store()
            .store()
            .messages()
            .promoted_to(&item.workspace_id, &item.id)?;
        let opening = self.opening_for(
            &item.workspace_id,
            &ti.origin_message_id,
            &goal,
            answer.as_ref(),
        )?;
        let refs = |m: &Message, key: &str| -> Vec<FileRef> {
            m.meta
                .get(key)
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default()
        };
        let mut files = match self.store().message(&ti.origin_message_id)? {
            Some(m) => refs(&m, "files"),
            None => vec![],
        };
        if let Some(a) = &answer {
            for f in refs(a, "chatFiles") {
                if !files.iter().any(|x| x.id == f.id) {
                    files.push(f);
                }
            }
        }
        Ok(Some((opening, files)))
    }

    /// Outcome of admitting a conversation item candidate (`Item` if created immediately, or
    /// `Deferred` if routed through the inferred proposal/record gate).
    pub(crate) fn thread_item_once(&self, n: ThreadItem<'_>) -> Result<(Item, bool, String)> {
        self.thread_item_once_slot(n)
    }

    pub(crate) fn thread_item_intake(&self, n: ThreadItem<'_>) -> Result<ThreadItemOutcome> {
        if n.start {
            let (item, already, dispatch_ref_id) = self.thread_item_once_slot(n)?;
            return Ok(ThreadItemOutcome::Item {
                item,
                already,
                dispatch_ref_id,
            });
        }

        let conv_space = self.conv_of(n.origin);
        let raw_space_id = conv_space
            .strip_prefix("chan:")
            .unwrap_or(&conv_space)
            .to_owned();
        let space_row = if raw_space_id.is_empty() {
            None
        } else {
            self.store().store().read(|r| {
                steve_store::channel_spaces::rows::get_in_workspace(r, n.ws, &raw_space_id)
            })?
        };
        let msg_row = self.store().message(n.origin)?;
        let sender_id = msg_row
            .as_ref()
            .and_then(|m| {
                m.meta["chan"]["party"]
                    .as_str()
                    .or_else(|| m.meta["chan"]["sender"].as_str())
                    .or((!m.author.is_empty()).then_some(m.author.as_str()))
            })
            .map(str::to_owned);
        let sender_name = msg_row
            .as_ref()
            .and_then(|m| {
                m.meta["chan"]["sender_name"]
                    .as_str()
                    .or((!m.author.is_empty()).then_some(m.author.as_str()))
            })
            .map(str::to_owned);

        let connection_id = space_row
            .as_ref()
            .map(|s| s.connection_id.clone())
            .unwrap_or_default();
        let adapter = space_row
            .as_ref()
            .map(|s| s.system_id.clone())
            .unwrap_or_else(|| "channel".into());
        let source_label = space_row
            .as_ref()
            .filter(|s| !s.name.trim().is_empty())
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "对话里的提议".into());

        let opening = Some(self.opening_for(n.ws, n.origin, &n.goal, n.answer)?);
        let clean_summary = {
            let stripped = steve_modules::outbound::strip_untrusted_fences(&n.goal);
            if stripped.trim().is_empty() {
                steve_modules::outbound::strip_untrusted_fences(&n.title)
            } else {
                stripped
            }
        };
        let clean_sample_summary = steve_modules::outbound::strip_untrusted_fences(&n.title);
        let at = msg_row.as_ref().map_or_else(now, |m| m.created);
        let announce_space = if conv_space.is_empty() {
            super::MAIN.to_owned()
        } else {
            conv_space
        };
        let candidate = ItemCandidate {
            ws: n.ws.into(),
            title: n.title.clone(),
            goal: n.goal,
            bot: n.bot,
            node: n.node,
            node_tags: n.node_tags,
            required_specialties: Vec::new(),
            excluded_bots: Vec::new(),
            project: n.project,
            tag_ids: n.tags,
            deps: n.deps,
            source: (
                "对话里别人的提议".into(),
                steve_types::ItemSourceKind::ChatProposal,
            ),
            accept_auto: false,
            opening,
            files: n.files,
            requester: n.by,
            placement_reason: n.placement_reason,
            placement_why: n.placement_why,
            title_fallback: n.title_fallback,
            path: ItemIntakePath::ChatProposal,
            source_ref: SourceRef::ChannelSpace {
                connection_id,
                adapter,
                space_id: raw_space_id.clone(),
                thread_id: None,
                sender_id,
            },
            source_label,
            sender_name: sender_name.clone(),
            space_id: (!raw_space_id.is_empty()).then_some(raw_space_id),
            summary: clean_summary,
            link_host: None,
            sample: Some(ItemProposalSample {
                id: n.origin.to_owned(),
                summary: clean_sample_summary,
                sender_name,
                url: None,
                at,
            }),
            fold_key_override: None,
            ci_failure: None,
            links: Vec::new(),
            tier_decide: Some(true),
            chat_origin: Some(PendingChatOrigin {
                origin_message_id: n.origin.to_owned(),
                space: announce_space,
                dispatch_slot: n.dispatch_slot.to_owned(),
                from_question: n.from_question,
                announce_text: "好，已按你的确认开始做。".into(),
            }),
        };

        let outcome = self.submit_item_candidate(candidate)?;
        if let IntakeOutcome::Created { ref item_id } = outcome
            && let Some(item) = self.store().item(item_id)?
        {
            let disp = self.store().store().read(|r| {
                thread::dispatch_by_origin_slot(r, n.ws, n.origin, "create_item", n.dispatch_slot)
            })?;
            return Ok(ThreadItemOutcome::Item {
                item,
                already: false,
                dispatch_ref_id: disp.map(|d| d.id).unwrap_or_default(),
            });
        }
        Ok(ThreadItemOutcome::Deferred(outcome))
    }

    /// Claim an origin-and-slot-scoped `create_item` dispatch slot and create (or return existing)
    /// item. Returns `(item, already_existed, dispatch_ref_id)`.
    pub(crate) fn thread_item_once_slot(&self, n: ThreadItem<'_>) -> Result<(Item, bool, String)> {
        if !n.start {
            return Err(CoreError::Status(
                400,
                "non-owner chat proposals must pass through thread_item_intake".into(),
            ));
        }
        let claim = self.store().store().write(|w| {
            thread::claim_dispatch_slot(
                w,
                n.ws,
                n.origin,
                "create_item",
                n.dispatch_slot,
                n.from_question,
                now(),
            )
        })?;
        match claim {
            DispatchClaim::Existing(mut existing) => {
                // If another Core/worker just claimed the dispatch slot and is mid-commit,
                // wait briefly for it to settle so concurrent callers observe idempotency.
                for _ in 0..200 {
                    if existing.state != "pending" {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    if let Some(next) = self.store().store().read(|r| {
                        thread::dispatch_by_origin_slot(
                            r,
                            n.ws,
                            n.origin,
                            "create_item",
                            n.dispatch_slot,
                        )
                    })? {
                        existing = next;
                    } else {
                        break;
                    }
                }
                if existing.state == "applied"
                    && let Some(ref item_id) = existing.target_item_id
                    && let Some(item) = self.store().item(item_id)?
                {
                    return Ok((item, true, existing.id));
                }
                Err(CoreError::Status(
                    409,
                    steve_i18n::t!("core.thread.not_promotable"),
                ))
            }
            DispatchClaim::Claimed(disp) => {
                let opening = Some(self.opening_for(n.ws, n.origin, &n.goal, n.answer)?);
                let actor_id = n.by.clone().unwrap_or_else(|| "owner".into());
                match self.tx().create_chat_item(CreateItem {
                    ws: n.ws.into(),
                    goal: n.goal,
                    title: n.title,
                    title_fallback: n.title_fallback,
                    bot: n.bot,
                    team: None,
                    node: n.node,
                    node_tags: n.node_tags,
                    required_specialties: Vec::new(),
                    excluded_bots: Vec::new(),
                    placement_reason: n.placement_reason,
                    placement_why: n.placement_why,
                    project: n.project,
                    branch: None,
                    source: Some(if n.start {
                        ("对话".into(), steve_types::ItemSourceKind::Chat)
                    } else {
                        (
                            "对话里别人的提议".into(),
                            steve_types::ItemSourceKind::ChatProposal,
                        )
                    }),
                    parent: None,
                    tag_ids: n.tags,
                    deps: n.deps,
                    opening,
                    files: n.files,
                    propose: false,
                    proposal_prompt: None,
                    proposal_draft: None,
                    accept_auto: false,
                    actor: n.by.clone(),
                    requester: n.by,
                    origin: CoreItemOrigin::Requested(RequestedBy::Member { id: actor_id }),
                }) {
                    Ok(item) => {
                        self.store().store().write(|w| {
                            thread::settle_dispatch(
                                w,
                                &disp.id,
                                "applied",
                                Some(&item.id),
                                None,
                                now(),
                            )
                        })?;
                        Ok((item, false, disp.id))
                    }
                    Err(e) => {
                        let _ = self.store().store().write(|w| {
                            thread::settle_dispatch(w, &disp.id, "rejected", None, None, now())
                        });
                        Err(e)
                    }
                }
            }
        }
    }

    /// Steve's message announcing an item made from the conversation; tied to the item's origin.
    pub(crate) fn announce(
        &self,
        ws: &str,
        item: &Item,
        origin: &str,
        text: &str,
        mut meta: serde_json::Map<String, Value>,
    ) -> Result<String> {
        meta.insert("origin".into(), json!(origin));
        let space = self.conv_of(origin);
        let space = if space.is_empty() {
            super::MAIN.to_string()
        } else {
            space
        };
        let blocked = self.unplaced_reply(item);
        let id = self.store().message_add_in(
            ws,
            &space,
            "steve",
            blocked.as_deref().unwrap_or(text),
            Some(&item.id),
            &Value::Object(meta),
        )?;
        self.store()
            .store()
            .write(|w| thread::set_dispatch_reply(w, &item.id, &id))?;
        super::flowback::adopt_quiet(self.store(), &item.id, &id);
        self.said(ws, &space, &id);
        Ok(id)
    }

    pub(crate) fn unplaced_reply(&self, item: &Item) -> Option<String> {
        if item.bot_id.is_some() {
            return None;
        }
        let dispatching = self
            .store()
            .store()
            .read(|r| steve_store::bot_dispatch::is_dispatching(r, &item.id))
            .unwrap_or(false);
        if dispatching {
            return Some(steve_i18n::t!(
                "core.thread.dispatching_execution_bot",
                id = item.id
            ));
        }
        Some(format!(
            "已做成事项 {}。{}",
            item.id,
            steve_i18n::t!("core.thread.choose_execution_bot")
        ))
    }

    /// “Steve 开发 Bot” / “Steve” for an item's bot.
    pub(crate) fn bot_name(&self, item: &Item) -> String {
        item.bot_id
            .as_deref()
            .and_then(|b| self.store().bot(b).ok().flatten())
            .map(|b| b.display())
            .unwrap_or_else(|| "它".into())
    }

    /// The question an answer replied to: its `meta.origin`, else the user message right before it.
    pub(crate) fn origin_of(&self, ws: &str, m: &Message) -> Result<String> {
        if let Some(o) = m.meta.get("origin").and_then(Value::as_str) {
            return Ok(o.into());
        }
        Ok(self
            .conv_messages(ws, &m.space)?
            .into_iter()
            .rfind(|x| x.author == "me" && x.created <= m.created)
            .map(|x| x.id)
            .unwrap_or_else(|| m.id.clone()))
    }

    fn batch_item_summary(&self, item: &Item) -> String {
        if item.bot_id.is_some() {
            return steve_i18n::t!(
                "core.thread.offer_batch_item_placed",
                id = item.id,
                bot = self.bot_name(item)
            );
        }
        let dispatching = self
            .store()
            .store()
            .read(|r| steve_store::bot_dispatch::is_dispatching(r, &item.id))
            .unwrap_or(false);
        if dispatching {
            steve_i18n::t!("core.thread.offer_batch_item_dispatching", id = item.id)
        } else {
            steve_i18n::t!("core.thread.offer_batch_item_unplaced", id = item.id)
        }
    }

    /// Post announcement/card messages for newly created offer items: single item gets one
    /// combined announcement+card; a batch gets one summary message plus one `card_only`
    /// host message per item so items never share or overwrite each other's living card.
    fn post_offer_cards(
        &self,
        ws: &str,
        origin: &str,
        msg_id: &str,
        created_items: &[Item],
    ) -> Result<String> {
        if created_items.len() == 1 {
            let only = &created_items[0];
            let announce_text = format!(
                "好，做成事项 {} 交给 {} 了，对话内容作为上下文带入。",
                only.id,
                self.bot_name(only)
            );
            return self.announce(
                ws,
                only,
                origin,
                &announce_text,
                serde_json::Map::from_iter([("reply_to".to_string(), json!(msg_id))]),
            );
        }
        let summary_parts: Vec<String> = created_items
            .iter()
            .map(|it| self.batch_item_summary(it))
            .collect();
        let announce_text = steve_i18n::t!(
            "core.thread.offer_batch_announced",
            count = created_items.len(),
            summary = summary_parts.join("、")
        );
        let space = self.conv_of(origin);
        let space = if space.is_empty() {
            super::MAIN.to_string()
        } else {
            space
        };
        let batch_ids: Vec<&str> = created_items.iter().map(|it| it.id.as_str()).collect();
        let summary_id = self.store().message_add_in(
            ws,
            &space,
            "steve",
            &announce_text,
            None,
            &json!({
                "origin": origin,
                "reply_to": msg_id,
                "batch_items": batch_ids,
            }),
        )?;
        self.said(ws, &space, &summary_id);
        for item in created_items {
            let card_text = self.unplaced_reply(item).unwrap_or_else(|| item.id.clone());
            let card_msg_id = self.store().message_add_in(
                ws,
                &space,
                "steve",
                &card_text,
                Some(&item.id),
                &json!({
                    "origin": origin,
                    "reply_to": msg_id,
                    "card_only": true,
                }),
            )?;
            self.store()
                .store()
                .write(|w| thread::set_dispatch_reply(w, &item.id, &card_msg_id))?;
            super::flowback::adopt_quiet(self.store(), &item.id, &card_msg_id);
            self.said(ws, &space, &card_msg_id);
        }
        Ok(summary_id)
    }

    /// Take (`take: true`) or dismiss offers on Steve's answer `msg_id` (`POST /api/thread/:id/offer`).
    pub fn offer(
        &self,
        ws: &str,
        msg_id: &str,
        take: bool,
        bot: Option<&str>,
        by: Option<&str>,
    ) -> Result<Handled> {
        let action = if take {
            OfferAction::TakeOne {
                offer_id: None,
                overrides: OfferOverride {
                    bot: bot
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    ..Default::default()
                },
            }
        } else {
            OfferAction::Dismiss { offer_ids: vec![] }
        };
        self.offer_action(ws, msg_id, action, by)
    }

    /// Take or dismiss specific or batched offers on Steve's answer `msg_id`.
    pub fn offer_action(
        &self,
        ws: &str,
        msg_id: &str,
        action: OfferAction,
        by: Option<&str>,
    ) -> Result<Handled> {
        self.offer_action_as(ws, msg_id, action, true, by)
    }

    pub(crate) fn offer_action_as(
        &self,
        ws: &str,
        msg_id: &str,
        action: OfferAction,
        start: bool,
        by: Option<&str>,
    ) -> Result<Handled> {
        self.offer_action_as_with_source(ws, msg_id, action, start, by, OfferActionSource::Card)
    }

    pub(crate) fn offer_action_as_with_source(
        &self,
        ws: &str,
        msg_id: &str,
        action: OfferAction,
        start: bool,
        by: Option<&str>,
        source: OfferActionSource,
    ) -> Result<Handled> {
        let _one = lock(&self.0.thread.acting);
        let m = self
            .store()
            .message(msg_id)?
            .filter(|m| m.workspace_id == ws)
            .ok_or_else(not_found)?;
        let mut offers = parse_offers(&m.meta);
        if offers.is_empty() {
            return Err(CoreError::Status(
                400,
                steve_i18n::t!("core.message.no_offer"),
            ));
        }

        let is_flowback_host = m.item_id.is_some()
            || m.meta.get("card").is_some_and(Value::is_object)
            || m.meta.get("offer_source_item").is_some();
        let origin = if is_flowback_host {
            m.id.clone()
        } else {
            self.origin_of(ws, &m)?
        };
        let mut meta = meta_of(&m);

        let load_items = |ids: &[&str]| -> Vec<Item> {
            ids.iter()
                .filter_map(|id| self.store().item(id).ok().flatten())
                .collect()
        };

        // 1. Dismiss targeted open offers (or all open offers when `offer_ids` is empty).
        if let OfferAction::Dismiss { offer_ids } = &action {
            let target_ids = resolve_target_offer_ids(&offers, offer_ids)?;
            let mut changed = false;
            for o in &mut offers {
                if target_ids.contains(&o.id) && o.state == OfferState::Open {
                    o.state = OfferState::Dismissed;
                    changed = true;
                }
            }
            if !changed {
                record_offer_action("already", "auto");
                let scope: Vec<&ThreadOffer> = if offer_ids.is_empty() {
                    active_round_offers(&offers, &meta)
                } else {
                    offers.iter().collect()
                };
                let existing_ids: Vec<&str> = scope
                    .into_iter()
                    .filter(|o| target_ids.contains(&o.id) && o.state == OfferState::Taken)
                    .filter_map(|o| o.item.as_deref())
                    .collect();
                let items = load_items(&existing_ids);
                let first = items.first().cloned();
                let dispatch_ref_id =
                    self.existing_dispatch_id(ws, &origin, first.as_ref().map(|i| i.id.as_str()))?;
                return Ok(Handled {
                    message_id: msg_id.into(),
                    item: first,
                    items,
                    already: true,
                    dispatch_ref_id,
                    ..Default::default()
                });
            }
            meta.insert("offers".into(), serde_json::to_value(&offers)?);
            self.store()
                .message_patch_meta(msg_id, &Value::Object(meta))?;
            if !is_flowback_host && offers.iter().all(|o| o.state == OfferState::Dismissed) {
                self.store().store().write(|w| {
                    thread::update_receipt_outcome(
                        w,
                        &origin,
                        "offer_dismissed",
                        None,
                        ReceiptDispatch::NoDispatch,
                    )
                })?;
            }
            record_offer_action("dismiss", "auto");
            super::record_route_override("offer_dismiss");
            return Ok(Handled {
                message_id: msg_id.into(),
                ..Default::default()
            });
        }

        // 1b. Park targeted open offers into the Proposal Pool ("先放着").
        if let OfferAction::Park { offer_ids, reason } = &action {
            let target_ids = resolve_target_offer_ids(&offers, offer_ids)?;
            let space = self.conv_of(&origin);
            let why_parked = reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("owner_parked")
                .to_owned();
            let actor = by.unwrap_or("owner");
            let ts = now();
            let quote = js_head(&m.text, 400).to_owned();
            let mut parked_ids = Vec::new();
            let mut already_ids = Vec::new();

            for o in &mut offers {
                if !target_ids.contains(&o.id) {
                    continue;
                }
                if o.state != OfferState::Open {
                    if let Some(pid) = &o.proposal_id {
                        already_ids.push(pid.clone());
                    }
                    continue;
                }
                let offer_id = o.id.clone();
                let title = if o.title.trim().is_empty() {
                    js_head(&m.text, 72).to_owned()
                } else {
                    o.title.clone()
                };
                let project_id = o.project.clone().map(steve_types::ProjectId::from);
                let project_assign_mode = Some(if project_id.is_some() {
                    ProposalProjectAssignMode::Deterministic
                } else {
                    ProposalProjectAssignMode::Unassigned
                });
                let res = self.store().store().write(|w| {
                    steve_store::proposals::ingest_proposal(
                        w,
                        ws,
                        actor,
                        &CreateProposalRequest {
                            title,
                            source_kind: ProposalSourceKind::ChatOffer,
                            source_quote: quote.clone(),
                            source_link: "#/".to_owned(),
                            source_thread_key: (!space.is_empty())
                                .then(|| format!("chat:{ws}:{space}")),
                            source_external_ref: Some(format!("offer:{msg_id}:{offer_id}")),
                            project_id,
                            project_assign_mode,
                            tags: o.tags.clone(),
                            suggested_tag: None,
                            proposer_party_id: None,
                            proposer_name: "Steve".to_owned(),
                            beneficiary_party_id: None,
                            beneficiary_name: String::new(),
                            owner_party_id: None,
                            owner_name: String::new(),
                            conclusion: o.goal.clone(),
                            known_context: o.why.clone().unwrap_or_default(),
                            options: Vec::new(),
                            recommendation: o.goal.clone(),
                            why_parked: why_parked.clone(),
                            capability_kind: None,
                            capability_hint: String::new(),
                            capability_connect_target: None,
                            wake_kind: None,
                            wake_at: None,
                            wake_lead_ms: None,
                            wake_condition_label: String::new(),
                            wake_target_ref: None,
                            link_reason: String::new(),
                            related_item_id: None,
                            related_proposal_id: None,
                            origin_offer_message_id: Some(steve_types::MessageId::from(msg_id)),
                            origin_offer_id: Some(offer_id),
                            is_auto: false,
                            is_maintenance: false,
                            maintenance_reason: String::new(),
                        },
                        ts,
                    )
                })?;
                if let Some(prop) = res.proposal {
                    let pid = prop.id.as_str().to_owned();
                    o.state = OfferState::Parked;
                    o.proposal_id = Some(pid.clone());
                    parked_ids.push(pid);
                }
            }

            if parked_ids.is_empty() {
                record_offer_action("already", "auto");
                return Ok(Handled {
                    message_id: msg_id.into(),
                    proposal_ids: already_ids,
                    already: true,
                    ..Default::default()
                });
            }

            meta.insert("offers".into(), serde_json::to_value(&offers)?);
            if !offers.iter().any(|o| o.state == OfferState::Open) {
                meta.remove("chat");
            }
            self.store()
                .message_patch_meta(msg_id, &Value::Object(meta))?;
            if offers
                .iter()
                .all(|o| matches!(o.state, OfferState::Parked | OfferState::Dismissed))
            {
                self.store().store().write(|w| {
                    thread::update_receipt_outcome(
                        w,
                        &origin,
                        "offer_parked",
                        None,
                        ReceiptDispatch::NoDispatch,
                    )
                })?;
            }
            record_offer_action("park", "auto");
            return Ok(Handled {
                message_id: msg_id.into(),
                proposal_ids: parked_ids,
                ..Default::default()
            });
        }
        // 2. Collect targeted offers + per-offer overrides for TakeOne / TakeAll.
        let requested_pairs: Vec<(String, OfferOverride)> = match action {
            OfferAction::TakeOne {
                offer_id: Some(id),
                overrides,
            } => {
                let id = id.trim().to_owned();
                if !offers.iter().any(|o| o.id == id) {
                    return Err(CoreError::Status(
                        400,
                        steve_i18n::t!("core.message.no_offer"),
                    ));
                }
                vec![(id, overrides)]
            }
            OfferAction::TakeOne {
                offer_id: None,
                overrides,
            } => {
                let open_ids: Vec<String> = offers
                    .iter()
                    .filter(|o| o.state == OfferState::Open)
                    .map(|o| o.id.clone())
                    .collect();
                if open_ids.len() > 1 {
                    return Err(CoreError::Status(
                        400,
                        steve_i18n::t!("core.thread.offer_select_required"),
                    ));
                }
                if open_ids.is_empty() {
                    active_round_offers(&offers, &meta)
                        .into_iter()
                        .map(|o| (o.id.clone(), overrides.clone()))
                        .collect()
                } else {
                    open_ids
                        .into_iter()
                        .map(|id| (id, overrides.clone()))
                        .collect()
                }
            }
            OfferAction::TakeAll { items } => {
                if items.is_empty() {
                    let mut open_groups: HashMap<ExclusiveGroupKey, usize> = HashMap::new();
                    for o in offers.iter().filter(|o| o.state == OfferState::Open) {
                        if let Some(gk) = exclusive_group_key(o) {
                            *open_groups.entry(gk).or_insert(0) += 1;
                        }
                    }
                    if open_groups.values().any(|&cnt| cnt > 1) {
                        return Err(CoreError::Status(
                            400,
                            steve_i18n::t!("core.thread.offer_exclusive_conflict"),
                        ));
                    }
                    let open_ids: Vec<String> = offers
                        .iter()
                        .filter(|o| o.state == OfferState::Open)
                        .map(|o| o.id.clone())
                        .collect();
                    if open_ids.is_empty() {
                        active_round_offers(&offers, &meta)
                            .into_iter()
                            .map(|o| (o.id.clone(), OfferOverride::default()))
                            .collect()
                    } else {
                        open_ids
                            .into_iter()
                            .map(|id| (id, OfferOverride::default()))
                            .collect()
                    }
                } else {
                    let mut out = Vec::with_capacity(items.len());
                    for entry in items {
                        let id = entry.offer_id.trim().to_owned();
                        if !offers.iter().any(|o| o.id == id) {
                            return Err(CoreError::Status(
                                400,
                                steve_i18n::t!("core.message.no_offer"),
                            ));
                        }
                        if !out.iter().any(|(seen, _)| seen == &id) {
                            out.push((id, entry.overrides));
                        }
                    }
                    out
                }
            }
            OfferAction::Dismiss { .. } | OfferAction::Park { .. } => unreachable!(),
        };

        let taken_groups: HashMap<ExclusiveGroupKey, String> = offers
            .iter()
            .filter(|o| o.state == OfferState::Taken)
            .filter_map(|o| {
                exclusive_group_key(o).and_then(|gk| o.item.as_ref().map(|it| (gk, it.clone())))
            })
            .collect();
        let requested_id_set: BTreeSet<String> =
            requested_pairs.iter().map(|(id, _)| id.clone()).collect();
        let mut overrides_by_id: HashMap<String, OfferOverride> = HashMap::new();
        let mut open_targets: Vec<String> = Vec::new();
        let mut targeted_groups: BTreeSet<ExclusiveGroupKey> = BTreeSet::new();
        for (id, ov) in requested_pairs {
            if let Some(o) = offers
                .iter()
                .find(|o| o.id == id && o.state == OfferState::Open)
            {
                if let Some(gk) = exclusive_group_key(o) {
                    if taken_groups.contains_key(&gk) {
                        continue;
                    }
                    if !targeted_groups.insert(gk) {
                        return Err(CoreError::Status(
                            400,
                            steve_i18n::t!("core.thread.offer_exclusive_conflict"),
                        ));
                    }
                }
                overrides_by_id.insert(id.clone(), ov);
                open_targets.push(id);
            }
        }

        if open_targets.is_empty() {
            record_offer_action("already", "auto");
            let mut taken_ids: Vec<&str> = offers
                .iter()
                .filter(|o| requested_id_set.contains(&o.id) && o.state == OfferState::Taken)
                .filter_map(|o| o.item.as_deref())
                .collect();
            for o in offers.iter().filter(|o| requested_id_set.contains(&o.id)) {
                if o.state != OfferState::Taken
                    && let Some(gk) = exclusive_group_key(o)
                    && let Some(item_id) = taken_groups.get(&gk)
                    && !taken_ids.contains(&item_id.as_str())
                {
                    taken_ids.push(item_id.as_str());
                }
            }
            let items = load_items(&taken_ids);
            let first = items.first().cloned();
            let dispatch_ref_id =
                self.existing_dispatch_id(ws, &origin, first.as_ref().map(|i| i.id.as_str()))?;
            return Ok(Handled {
                message_id: msg_id.into(),
                item: first,
                items,
                already: true,
                dispatch_ref_id,
                ..Default::default()
            });
        }

        // 3. Topological sort over targeted offers so sibling dependencies are created first.
        let ordered_ids = toposort_offers(&open_targets, &offers)?;

        // 4. Pre-validate every offer in the batch (placement, project, and external deps)
        //    before creating any item.
        let sibling_ids: BTreeSet<String> = offers.iter().map(|o| o.id.clone()).collect();
        struct PlannedTake {
            offer_idx: usize,
            offer_id: String,
            chosen_bot: Option<String>,
            chosen_node: Option<String>,
            chosen_node_tags: Vec<String>,
            chosen_project_req: Option<Option<String>>,
            chosen_reason: Option<PlacementReason>,
            chosen_why: Option<String>,
            tags: Vec<String>,
            override_from: Option<&'static str>,
            override_label: &'static str,
        }
        let mut plans = Vec::with_capacity(ordered_ids.len());
        for offer_id in &ordered_ids {
            let offer_idx = offers
                .iter()
                .position(|o| &o.id == offer_id)
                .ok_or_else(|| CoreError::Status(400, steve_i18n::t!("core.message.no_offer")))?;
            let offer = &offers[offer_idx];
            let ov = overrides_by_id.get(offer_id).cloned().unwrap_or_default();
            let (tags, _tag_names) = self.resolve_offer_tags(ws, &offer.tags)?;
            let bot_override = ov.bot.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let node_override = ov.node.as_ref().map(|opt| {
                opt.as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
            let eff_node = match &node_override {
                Some(n) => n.clone(),
                None => offer.node.clone(),
            };
            // Pinning a specific Node replaces inherited node_tags unless the caller explicitly
            // supplied node_tags alongside the pin.
            let eff_node_tags = match (&ov.node_tags, &node_override) {
                (Some(ts), _) => {
                    normalize_node_tags(ts).map_err(|e| wrap_offer_placement(offer, e))?
                }
                (None, Some(Some(_))) => Vec::new(),
                (None, _) => normalize_node_tags(&offer.node_tags)
                    .map_err(|e| wrap_offer_placement(offer, e))?,
            };
            if offer.project_needed && ov.project.is_none() {
                return Err(CoreError::Status(
                    400,
                    steve_i18n::t!("core.error.invalid", fields = "project"),
                ));
            }
            let eff_project_req: Option<Option<String>> = match &ov.project {
                Some(opt) => Some(
                    opt.as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                ),
                None if offer.explicit_no_project => Some(None),
                None => offer.project.clone().map(Some),
            };
            if let Some(Some(pid)) = &eff_project_req
                && !pid.is_empty()
                && self
                    .store()
                    .project(Some(pid))?
                    .filter(|p| p.workspace_id == ws && !p.archived)
                    .is_none()
            {
                return Err(CoreError::OfferPlacement {
                    offer_id: offer.id.clone(),
                    offer_title: offer.title.clone(),
                    blocked: PlacementBlocked {
                        reason: PlacementRejection::Project,
                        rejected: vec![],
                    },
                });
            }
            for dep in &offer.deps {
                if !sibling_ids.contains(dep)
                    && self
                        .store()
                        .item(dep)?
                        .filter(|i| i.workspace_id == ws && i.kind == "task")
                        .is_none()
                {
                    return Err(crate::cycle::conflict(steve_i18n::t!(
                        "core.thread.offer_dep_missing",
                        dep = dep
                    )));
                }
            }
            let node_or_project_overridden =
                ov.node.is_some() || ov.node_tags.is_some() || ov.project.is_some();
            let override_label = if bot_override.is_some() || node_override.is_some() {
                "explicit"
            } else {
                "auto"
            };
            let override_from = bot_override.map(|_| {
                if offer.rejected.is_some() {
                    "invalid"
                } else if offer.bot.is_some() {
                    "valid"
                } else {
                    "none"
                }
            });

            let eff_project_arg = eff_project_req.as_ref().map(|opt| opt.as_deref());
            let (chosen_bot, chosen_reason, chosen_why) = if let Some(explicit_bot) = bot_override {
                let (_, _, reason, _) = self
                    .assess_offer_placement(
                        ws,
                        Some(explicit_bot),
                        eff_project_arg,
                        eff_node.as_deref(),
                        &eff_node_tags,
                        Some(PlacementReason::Explicit),
                        None,
                        true,
                    )
                    .map_err(|e| wrap_offer_placement(offer, e))?;
                (Some(explicit_bot.to_owned()), reason, None)
            } else if offer.bot.is_some() && offer.rejected.is_some() && !node_or_project_overridden
            {
                // Never silently swap a rejected Steve choice: owner must pick Bot/Node/project.
                let rej = offer.rejected.unwrap_or(PlacementRejection::NoCandidates);
                let rejected = offer
                    .bot
                    .as_ref()
                    .map(|b| PlacementBlocker {
                        bot: Some(b.clone().into()),
                        reason: rej,
                    })
                    .into_iter()
                    .collect();
                return Err(CoreError::OfferPlacement {
                    offer_id: offer.id.clone(),
                    offer_title: offer.title.clone(),
                    blocked: PlacementBlocked {
                        reason: rej,
                        rejected,
                    },
                });
            } else if let Some(selected_bot) = offer.bot.as_deref() {
                let req_reason = offer.reason.unwrap_or(PlacementReason::SteveSelected);
                let (bot, why, reason, _) = self
                    .assess_offer_placement(
                        ws,
                        Some(selected_bot),
                        eff_project_arg,
                        eff_node.as_deref(),
                        &eff_node_tags,
                        Some(req_reason),
                        offer.why.clone(),
                        true,
                    )
                    .map_err(|e| wrap_offer_placement(offer, e))?;
                (bot, reason, why)
            } else {
                let require_when_auto = eff_node.is_some() || !eff_node_tags.is_empty();
                match self.assess_offer_placement(
                    ws,
                    None,
                    eff_project_arg,
                    eff_node.as_deref(),
                    &eff_node_tags,
                    None,
                    None,
                    require_when_auto,
                ) {
                    Ok(_) => (None, None, None),
                    Err(CoreError::Placement(ref blocked))
                        if eff_node.as_deref().is_some_and(|node_id| {
                            matches!(
                                blocked.reason,
                                PlacementRejection::NoCandidates
                                    | PlacementRejection::NoBindings
                                    | PlacementRejection::OutsideTeam
                                    | PlacementRejection::Specialty
                            ) && self
                                .rt()
                                .inspect_remote_nodes(ws)
                                .ok()
                                .and_then(|nodes| nodes.into_iter().find(|n| n.id == node_id))
                                .is_some_and(|n| {
                                    super::remote_node::diagnose_remote_node(&n)
                                        == super::remote_node::RemoteNodeVerdict::Ready
                                })
                        }) =>
                    {
                        // Remote Node is online and ready on the Node channel, just missing an
                        // eligible workspace Bot: let item creation proceed into NoExecutor wait.
                        (None, None, None)
                    }
                    Err(e) => return Err(wrap_offer_placement(offer, e)),
                }
            };

            plans.push(PlannedTake {
                offer_idx,
                offer_id: offer_id.clone(),
                chosen_bot,
                chosen_node: eff_node,
                chosen_node_tags: eff_node_tags,
                chosen_project_req: eff_project_req,
                chosen_reason,
                chosen_why,
                tags,
                override_from,
                override_label,
            });
        }

        // 5. Execute all pre-validated creations in topological order, persisting each card's
        //    progress immediately so partial creation cannot leave offers stale or orphaned.
        let from_question = !is_flowback_host
            && (self
                .store()
                .store()
                .read(|r| thread::receipt_by_origin(r, &origin))?
                .is_some_and(|r| r.route_signals.iter().any(|s| s == "question"))
                || super::decide::pure_question(
                    &self
                        .store()
                        .message(&origin)?
                        .map(|x| x.text)
                        .unwrap_or_default(),
                ));
        let chat_files: Vec<FileRef> = m
            .meta
            .get("chatFiles")
            .cloned()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let mut created_id_by_offer: HashMap<String, String> = offers
            .iter()
            .filter_map(|o| {
                (o.state == OfferState::Taken)
                    .then(|| {
                        o.item
                            .as_ref()
                            .map(|item_id| (o.id.clone(), item_id.clone()))
                    })
                    .flatten()
            })
            .collect();

        let mut created_items: Vec<Item> = Vec::with_capacity(plans.len());
        let mut newly_created_items: Vec<Item> = Vec::with_capacity(plans.len());
        let mut created_disp_ids: Vec<String> = Vec::with_capacity(plans.len());
        let mut first_new_disp: Option<(String, String)> = None;

        for plan in &plans {
            let mut deps = Vec::new();
            for dep in &offers[plan.offer_idx].deps {
                if let Some(created_sib) = created_id_by_offer.get(dep) {
                    if !deps.contains(created_sib) {
                        deps.push(created_sib.clone());
                    }
                } else if !sibling_ids.contains(dep) && !deps.contains(dep) {
                    deps.push(dep.clone());
                }
                // Intentional: if a sibling prerequisite was dismissed by the user, waive that
                // sibling edge so the remaining dependent card can still be dispatched alone.
            }
            for rel in &offers[plan.offer_idx].relations {
                if rel.kind == steve_types::ItemRelationKind::Blocks {
                    let raw = rel.item_id.as_str();
                    if let Some(created_sib) = created_id_by_offer.get(raw) {
                        if !deps.contains(created_sib) {
                            deps.push(created_sib.clone());
                        }
                    } else if !sibling_ids.contains(raw) && !deps.iter().any(|d| d == raw) {
                        deps.push(raw.to_owned());
                    }
                }
            }
            // Single offers use the default origin slot (`""`) so stale duplicate offer
            // messages for the same origin cannot create a second item; multi-offer batches and
            // flow-back hosted offers shard by `(msg_id, round, offer_id)` so rerouting,
            // parent items, and multiple delivery rounds stay isolated.
            let slot = if offers.len() == 1 && !is_flowback_host {
                String::new()
            } else if let Some(ref round) = offers[plan.offer_idx].round {
                format!("offer:{msg_id}:{round}:{}", plan.offer_id)
            } else {
                format!("offer:{msg_id}:{}", plan.offer_id)
            };
            let title = offers[plan.offer_idx].title.clone();
            let title_fallback = offers[plan.offer_idx].title_fallback;
            let goal = offers[plan.offer_idx].goal.clone();
            let created = match self.thread_item_intake(ThreadItem {
                ws,
                origin: &origin,
                title,
                title_fallback,
                goal,
                bot: plan.chosen_bot.clone(),
                node: plan.chosen_node.clone(),
                node_tags: plan.chosen_node_tags.clone(),
                placement_reason: plan.chosen_reason,
                placement_why: plan.chosen_why.clone(),
                project: plan.chosen_project_req.clone(),
                tags: plan.tags.clone(),
                deps,
                files: chat_files.clone(),
                from_question,
                start,
                answer: Some(&m),
                by: by.map(String::from),
                dispatch_slot: &slot,
            }) {
                Ok(ThreadItemOutcome::Item {
                    item,
                    already,
                    dispatch_ref_id,
                }) => (item, already, dispatch_ref_id),
                Ok(ThreadItemOutcome::Deferred(_)) => {
                    if newly_created_items.is_empty() {
                        return Ok(Handled {
                            message_id: msg_id.into(),
                            item: None,
                            items: vec![],
                            proposal_ids: vec![],
                            already: false,
                            dispatch_ref_id: None,
                        });
                    }
                    continue;
                }
                Err(err) => {
                    if !newly_created_items.is_empty() {
                        if !is_flowback_host && let Some((item0, disp0)) = &first_new_disp {
                            let _ = self.store().store().write(|w| {
                                thread::update_receipt_outcome(
                                    w,
                                    &origin,
                                    "offer_taken",
                                    Some(item0),
                                    ReceiptDispatch::Dispatched(disp0),
                                )
                            });
                        }
                        let _ = self.post_offer_cards(ws, &origin, msg_id, &newly_created_items);
                    }
                    return Err(wrap_offer_placement(&offers[plan.offer_idx], err));
                }
            };
            let (item, already_slot, disp_id) = created;
            if !already_slot {
                record_offer_action("take", plan.override_label);
                if let Some(from) = plan.override_from {
                    record_offer_bot_override(from);
                }
                if first_new_disp.is_none() {
                    first_new_disp = Some((item.id.clone(), disp_id.clone()));
                }
                newly_created_items.push(item.clone());
            }
            let initial = self
                .store()
                .store()
                .read(|r| steve_store::bot_dispatch::initial(r, &item.id))?;
            created_id_by_offer.insert(plan.offer_id.clone(), item.id.clone());

            let target = &mut offers[plan.offer_idx];
            target.state = OfferState::Taken;
            target.item = Some(item.id.clone());
            target.project = item.project_id.clone();
            target.project_needed = false;
            target.tags = plan.tags.clone();
            target.bot = item.bot_id.clone();
            target.node = initial
                .as_ref()
                .map(|p| p.node.to_string())
                .or_else(|| plan.chosen_node.clone());
            target.node_tags = plan.chosen_node_tags.clone();
            target.reason = initial.as_ref().map(|p| p.explanation.reason);
            target.why = initial.as_ref().and_then(|p| p.explanation.why.clone());
            target.rejected = None;
            let chosen_group_key = exclusive_group_key(target);
            let chosen_id = target.id.clone();
            if let Some(ref group_key) = chosen_group_key {
                for sib in &mut offers {
                    if exclusive_group_key(sib).as_ref() == Some(group_key)
                        && sib.id != chosen_id
                        && sib.state == OfferState::Open
                    {
                        sib.state = OfferState::Dismissed;
                    }
                }
                metrics::counter!(
                    "steve_offer_exclusive_pick_total",
                    "source" => source.as_str()
                )
                .increment(1);
            }

            meta.insert("offers".into(), serde_json::to_value(&offers)?);
            if !offers.iter().any(|o| o.state == OfferState::Open) {
                meta.remove("chat");
            }
            if !is_flowback_host {
                meta.entry("promoted".to_string())
                    .or_insert_with(|| json!(item.id));
            }
            self.store()
                .message_patch_meta(msg_id, &Value::Object(meta.clone()))?;

            created_items.push(item);
            created_disp_ids.push(disp_id);
        }

        // Apply typed relations (including sibling-key targets across the batch) now that every
        // newly taken offer in `plans` has a concrete item ID in `created_id_by_offer`.
        for (plan, item) in plans.iter().zip(created_items.iter()) {
            let rels: Vec<(String, steve_types::ItemRelationKind, String, String)> = offers
                [plan.offer_idx]
                .relations
                .iter()
                .filter_map(|rel| {
                    let raw = rel.item_id.as_str();
                    let resolved = if let Some(sib_item) = created_id_by_offer.get(raw) {
                        sib_item.clone()
                    } else if sibling_ids.contains(raw) {
                        return None;
                    } else {
                        raw.to_owned()
                    };
                    Some((
                        resolved,
                        rel.kind,
                        rel.reason.clone().unwrap_or_default(),
                        rel.source.clone().unwrap_or_else(|| "model".to_string()),
                    ))
                })
                .collect();
            if !rels.is_empty() {
                self.apply_item_relations(ws, &item.id, &rels, by.unwrap_or("me"));
            }
        }

        let first_item = created_items.first().cloned();
        let first_disp = created_disp_ids.first().cloned();
        if newly_created_items.is_empty() {
            record_offer_action("already", "auto");
            return Ok(Handled {
                message_id: msg_id.into(),
                item: first_item,
                items: created_items,
                already: true,
                dispatch_ref_id: first_disp,
                ..Default::default()
            });
        }

        if !is_flowback_host && let Some((item0, disp0)) = &first_new_disp {
            self.store().store().write(|w| {
                thread::update_receipt_outcome(
                    w,
                    &origin,
                    "offer_taken",
                    Some(item0),
                    ReceiptDispatch::Dispatched(disp0),
                )
            })?;
        }
        let announce_id = self.post_offer_cards(ws, &origin, msg_id, &newly_created_items)?;
        Ok(Handled {
            message_id: announce_id,
            item: first_item,
            items: created_items,
            already: false,
            dispatch_ref_id: first_disp,
            ..Default::default()
        })
    }

    fn offer_effective_at(m: &Message) -> i64 {
        m.created
            .max(m.meta.get("offers_at").and_then(Value::as_i64).unwrap_or(0))
            .max(
                m.meta
                    .get("card")
                    .and_then(|c| c.get("at"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            )
    }

    /// Offer card targeted by a bare confirmation (`"好"`, `"做吧"`): either the explicitly
    /// quoted message or the latest Steve message (directly or via `meta.offer_ref`), within 24h.
    pub(crate) fn open_offer_for_confirm(
        &self,
        ws: &str,
        before: &str,
        reply_to: Option<&str>,
    ) -> Result<Option<Message>> {
        let space = self.conv_of(before);
        if space.is_empty() {
            return Ok(None);
        }
        let all = self.conv_messages(ws, &space)?;
        let at = all.iter().position(|m| m.id == before).unwrap_or(all.len());
        let visible: Vec<&Message> = all[..at]
            .iter()
            .filter(|m| m.author == "steve" && !super::hidden(m))
            .collect();
        if let Some(rid) = reply_to
            && let Some(quoted) = visible.iter().copied().find(|m| m.id == rid)
            && has_open_offers(&quoted.meta)
        {
            return Ok(Some(quoted.clone()));
        }
        let Some(latest) = visible
            .iter()
            .copied()
            .filter(|m| {
                m.meta.get("batch_items").is_none()
                    && !(m.item_id.is_some()
                        && !has_open_offers(&m.meta)
                        && m.meta.get("offer_ref").is_none()
                        && !matches!(
                            m.meta
                                .get("card")
                                .and_then(|c| c.get("state"))
                                .and_then(Value::as_str),
                            Some("deliver" | "done" | "ask" | "fail")
                        ))
            })
            .max_by_key(|m| (Self::offer_effective_at(m), m.created))
        else {
            return Ok(None);
        };
        let cutoff = ACTIVE_OFFER_WINDOW_MS;
        if has_open_offers(&latest.meta) && now() - Self::offer_effective_at(latest) < cutoff {
            return Ok(Some(latest.clone()));
        }
        if let Some(ref_id) = latest.meta.get("offer_ref").and_then(Value::as_str)
            && let Some(target) = visible.iter().copied().find(|m| m.id == ref_id)
            && has_open_offers(&target.meta)
            && now() - Self::offer_effective_at(target) < cutoff
        {
            return Ok(Some(target.clone()));
        }
        Ok(None)
    }

    /// Active open offer card available for conversational routing (`"做 B"`, `"按推荐来"`, `"不用"`):
    /// falls back to the most recently updated unfolded offer card within 24h.
    pub(crate) fn active_open_offer(
        &self,
        ws: &str,
        before: &str,
        reply_to: Option<&str>,
    ) -> Result<Option<Message>> {
        if let Some(m) = self.open_offer_for_confirm(ws, before, reply_to)? {
            return Ok(Some(m));
        }
        let space = self.conv_of(before);
        if space.is_empty() {
            return Ok(None);
        }
        let all = self.conv_messages(ws, &space)?;
        let at = all.iter().position(|m| m.id == before).unwrap_or(all.len());
        let cutoff = ACTIVE_OFFER_WINDOW_MS;
        Ok(all[..at]
            .iter()
            .filter(|m| {
                m.author == "steve"
                    && !super::hidden(m)
                    && m.meta.get("batch_items").is_none()
                    && now() - Self::offer_effective_at(m) < cutoff
                    && open_offers_of(&m.meta)
                        .iter()
                        .any(|o| o.folded != Some(true))
            })
            .max_by_key(|m| (Self::offer_effective_at(m), m.created))
            .cloned())
    }
}

/// Topologically sort targeted open offer IDs so any sibling dependency runs before its dependents.
fn toposort_offers(targeted_ids: &[String], all_offers: &[ThreadOffer]) -> Result<Vec<String>> {
    let target_set: BTreeSet<&str> = targeted_ids.iter().map(String::as_str).collect();
    let offer_by_id: HashMap<&str, &ThreadOffer> =
        all_offers.iter().map(|o| (o.id.as_str(), o)).collect();
    let mut indegree: HashMap<&str, usize> = targeted_ids
        .iter()
        .map(|id| (id.as_str(), 0usize))
        .collect();
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();

    for id in targeted_ids {
        let Some(offer) = offer_by_id.get(id.as_str()) else {
            continue;
        };
        for dep in &offer.deps {
            let Some(sib) = offer_by_id.get(dep.as_str()) else {
                continue;
            };
            if target_set.contains(dep.as_str()) {
                dependents
                    .entry(dep.as_str())
                    .or_default()
                    .push(id.as_str());
                *indegree.entry(id.as_str()).or_insert(0) += 1;
            } else if sib.state == OfferState::Open {
                return Err(CoreError::Status(
                    400,
                    steve_i18n::t!("core.thread.offer_prereq_open"),
                ));
            }
        }
    }

    let mut queue: VecDeque<&str> = targeted_ids
        .iter()
        .map(String::as_str)
        .filter(|id| indegree.get(id).copied().unwrap_or(0) == 0)
        .collect();
    let mut order = Vec::with_capacity(targeted_ids.len());
    while let Some(id) = queue.pop_front() {
        order.push(id.to_owned());
        if let Some(children) = dependents.get(id) {
            for child in children {
                if let Some(deg) = indegree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.push_back(child);
                    }
                }
            }
        }
    }
    if order.len() != targeted_ids.len() {
        return Err(CoreError::Status(
            400,
            steve_i18n::t!("core.thread.offer_cycle"),
        ));
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn runtime_dst_table() {
        for (name, text) in [
            ("America/New_York", "2026-03-08 02:15"),
            ("Europe/London", "2026-10-25 01:30"),
        ] {
            let z = steve_runtime::tz::Zone::parse(name).unwrap();
            let wall = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").unwrap();
            let ms = z.instant(wall).unwrap();
            assert_eq!(hm(ms, z), z.local(ms).unwrap().format("%H:%M").to_string());
        }
    }
}
