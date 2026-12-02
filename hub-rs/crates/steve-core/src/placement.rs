//! Hard-constraint Bot eligibility and validation.
//!
//! Hub never ranks or scores Bots by keyword matching. Hub computes the hard-eligible candidate
//! set ([`eligible`]), validates Steve's or the owner's chosen Bot ([`validate`], [`check_bot`]),
//! and validates coordinator self-execution ([`validate_coordinator`]) when no executor Bot exists.
use std::{collections::BTreeSet, time::Instant};

use steve_node_api::HarnessChoice;
use steve_store::{
    Bot, Project,
    bot_dispatch::{self, Scope, Team},
};
use steve_types::{
    BotPlacement, CoordinatorDeferSource, Millis, PlacementBlocked, PlacementBlocker,
    PlacementExplanation, PlacementReason, PlacementRejection as Rejection,
};

use crate::{AgentRuntime, CoreError, Result, repo::Db, runtime::NodeLoadSnapshot};

pub(crate) const RULE_VERSION: u32 = 4;

/// Fixed-point basis-points scale for session occupancy so load ordering is deterministic without floats.
const NODE_OCCUPANCY_SCALE_BPS: u32 = 10_000;
/// Threshold at or above which 1-minute load average per logical CPU indicates host CPU saturation.
const HIGH_CPU_LOAD_PER_CPU: f64 = 1.0;
/// Neutral milli-load score used when recent Node vitals are unavailable.
const UNKNOWN_CPU_LOAD_MILLI: u32 = 500;
/// Milli-unit multiplier for normalizing floating-point CPU load per core into integer keys.
const NODE_LOAD_MILLI_SCALE: f64 = 1_000.0;

/// Total-order ranking key for choosing the least-loaded eligible execution Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct NodeLoadKey {
    pub at_capacity: bool,
    pub cpu_saturated: bool,
    pub occupancy_bps: u32,
    pub turn_pressure: u32,
    pub bound_sessions: u32,
    pub cpu_milli: u32,
    pub priority: u32,
}

/// Convert a Node's live load snapshot and binding priority into a comparable placement key.
pub fn node_load_key(load: NodeLoadSnapshot, priority: u32) -> NodeLoadKey {
    let turn_pressure = load.running_turns.saturating_add(load.waiting_turns);
    let at_capacity = load.max_sessions > 0 && turn_pressure >= load.max_sessions;
    let cpu_saturated = load
        .load_per_cpu
        .is_some_and(|v| v.is_finite() && v >= HIGH_CPU_LOAD_PER_CPU);
    let occupancy_bps = if load.max_sessions == 0 {
        NODE_OCCUPANCY_SCALE_BPS
    } else {
        ((u64::from(turn_pressure) * u64::from(NODE_OCCUPANCY_SCALE_BPS))
            / u64::from(load.max_sessions))
        .min(u64::from(u32::MAX)) as u32
    };
    let cpu_milli = load
        .load_per_cpu
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| (v * NODE_LOAD_MILLI_SCALE).round().min(u32::MAX as f64) as u32)
        .unwrap_or(UNKNOWN_CPU_LOAD_MILLI);
    NodeLoadKey {
        at_capacity,
        cpu_saturated,
        occupancy_bps,
        turn_pressure,
        bound_sessions: load.bound_sessions,
        cpu_milli,
        priority,
    }
}

pub(crate) struct DispatchRequest<'a> {
    pub workspace: &'a str,
    pub bot: Option<&'a str>,
    /// Optional runtime/harness override (for handoff switching); `None` uses each Bot's configured harness.
    pub harness: Option<&'a str>,
    /// Optional model override (for handoff model switching); `None` uses Bot/workspace default for the chosen runtime.
    pub model: Option<&'a str>,
    /// Optional reasoning effort override (for handoff execution-surface switching).
    pub effort: Option<steve_types::ReasoningEffort>,
    pub team: Option<&'a Team>,
    pub project: &'a Option<Option<String>>,
    pub required_specialties: &'a [String],
    pub node: Option<&'a str>,
    pub required_nodes: Option<&'a [String]>,
    /// Bot IDs explicitly excluded from selection (e.g. non-review workers during independent review).
    pub excluded_bots: &'a [String],
    /// Whether the workspace coordinator (`main = true`) is permitted as an explicit choice.
    /// Steve-driven selection (OFFER `SteveSelected`, async dispatch) sets this to `false`.
    pub allow_main: bool,
}

pub(crate) struct EligibleBot {
    pub bot: Bot,
    pub project: Option<Project>,
    pub choice: HarnessChoice,
    pub node: String,
    pub priority: u32,
    pub load_key: NodeLoadKey,
    pub eligible_node_count: usize,
    pub skipped: Vec<Rejection>,
}

pub(crate) struct EligibleCandidates {
    pub candidates: Vec<EligibleBot>,
    pub rejected: Vec<PlacementBlocker>,
    pub primary_rejection: Option<Rejection>,
}

impl EligibleBot {
    pub(crate) fn into_placement(
        self,
        required_node: Option<&str>,
        reason: PlacementReason,
        why: Option<String>,
        mut rejected: Vec<PlacementBlocker>,
        fallback: Option<Rejection>,
        deferred_by: Option<CoordinatorDeferSource>,
    ) -> (BotPlacement, Option<Project>) {
        let bot_id = self.bot.id;
        rejected.extend(self.skipped.into_iter().map(|r| PlacementBlocker {
            bot: Some(bot_id.clone().into()),
            reason: r,
        }));
        let reasoning_effort = self.choice.effective_effort();
        (
            BotPlacement {
                rule_version: RULE_VERSION,
                bot_revision: self.bot.revision,
                at: Millis(steve_store::now()),
                node: self.node.into(),
                required_node: required_node.map(Into::into),
                node_priority: self.priority,
                harness: self.choice.harness,
                model: self.choice.model,
                reasoning_effort,
                explanation: PlacementExplanation {
                    bot: bot_id.into(),
                    reason,
                    why: why.and_then(|s| {
                        let t = s.trim();
                        (!t.is_empty()).then(|| t.to_owned())
                    }),
                    rejected,
                    fallback,
                    deferred_by,
                },
            },
            self.project,
        )
    }
}

fn norm_specialty(tag: &str) -> Vec<String> {
    tag.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn assess_bot(
    db: &Db,
    rt: &dyn AgentRuntime,
    req: &DispatchRequest<'_>,
    bot: Bot,
    mandatory: &[Vec<String>],
    default_model: &impl Fn(&str) -> Option<String>,
) -> Result<std::result::Result<EligibleBot, Vec<Rejection>>> {
    if !bot.main && req.team.is_some_and(|t| t.member(&bot.id).is_none()) {
        return Ok(Err(vec![Rejection::OutsideTeam]));
    }
    if !mandatory.iter().all(|tag| {
        bot.specialties
            .iter()
            .any(|have| norm_specialty(have) == *tag)
    }) {
        return Ok(Err(vec![Rejection::Specialty]));
    }
    if !bot.enabled {
        return Ok(Err(vec![Rejection::Bot]));
    }
    let default_project = match &req.project {
        Some(_) => None,
        None => db.bot_default_project(&bot.id, req.workspace)?,
    };
    let project = match &req.project {
        Some(explicit) => explicit.as_deref(),
        None => default_project.as_deref(),
    }
    .filter(|p| !p.is_empty());
    let found = db
        .project(project)?
        .filter(|p| p.workspace_id == req.workspace && !p.archived);
    if project.is_some() && found.is_none() {
        return Ok(Err(vec![Rejection::Project]));
    }
    let project_nodes =
        match &found {
            Some(proj) => Some(db.store().read(|r| {
                steve_store::projects::active_binding_nodes(r, req.workspace, &proj.id)
            })?),
            None => None,
        };
    let scope = db
        .store()
        .read(|r| bot_dispatch::scope_for(r, req.workspace, req.team, &bot.id))?;
    let Scope::Nodes(nodes) = scope else {
        return Ok(Err(vec![Rejection::OutsideTeam]));
    };
    let same_runtime = req
        .harness
        .is_none_or(|rt_id| rt_id == bot.harness.as_str());
    let runtime_id = req.harness.unwrap_or(&bot.harness);
    let model = req
        .model
        .map(str::to_owned)
        .or_else(|| same_runtime.then(|| bot.model.clone()).flatten())
        .or_else(|| default_model(runtime_id));
    let effort = req
        .effort
        .or_else(|| same_runtime.then_some(bot.reasoning_effort))
        .and_then(steve_types::ReasoningEffort::non_default);
    let choice = HarnessChoice {
        harness: runtime_id.to_string(),
        model,
        effort,
    };
    let mut skipped = Vec::new();
    let mut eligible_nodes = Vec::new();
    for (priority, node) in nodes
        .into_iter()
        .enumerate()
        .filter(|(_, n)| req.node.is_none_or(|id| id == n))
    {
        if let Some(ref bound_nodes) = project_nodes
            && !bound_nodes.iter().any(|n| n == &node)
        {
            skipped.push(Rejection::ProjectNodeUnbound);
            continue;
        }
        if req
            .required_nodes
            .is_some_and(|nodes| !nodes.contains(&node))
        {
            skipped.push(Rejection::Tag);
            continue;
        }
        if let Some(reason) = rt.assess_placement_node(
            req.workspace,
            found.as_ref(),
            &node,
            &choice,
            &bot.perm_mode,
        )? {
            skipped.push(reason);
            continue;
        }
        let load_key = node_load_key(rt.node_load(&node)?, priority as u32);
        eligible_nodes.push((priority, node, load_key));
    }
    if let Some((priority, node, load_key)) = eligible_nodes
        .iter()
        .min_by_key(|(_, _, key)| *key)
        .cloned()
    {
        return Ok(Ok(EligibleBot {
            bot,
            project: found,
            choice,
            node,
            priority: priority as u32,
            load_key,
            eligible_node_count: eligible_nodes.len(),
            skipped,
        }));
    }
    if skipped.is_empty() {
        skipped.push(Rejection::NoBindings);
    }
    Ok(Err(skipped))
}

pub fn node_selection_mode(node: Option<&str>, has_required_tags: bool) -> &'static str {
    if node.is_some() {
        "pinned"
    } else if has_required_tags {
        "tagged"
    } else {
        "balanced"
    }
}

/// Record one committed execution-Node placement selection decision.
/// Lifecycle stage at which [`record_node_selection`] observed an execution Node selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeSelectionStage {
    Placement,
    Bind,
}

impl NodeSelectionStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Placement => "placement",
            Self::Bind => "bind",
        }
    }
}

pub fn record_node_selection(stage: NodeSelectionStage, mode: &'static str, eligible_count: usize) {
    thread_local! {
        static NODE_SELECTION_TOTAL: std::cell::RefCell<
            std::collections::HashMap<(&'static str, &'static str, &'static str), metrics::Counter>,
        > = std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let stage_str = stage.as_str();
    let eligible_nodes = if eligible_count > 1 {
        "multi"
    } else {
        "single"
    };
    NODE_SELECTION_TOTAL.with(|cache| {
        cache
            .borrow_mut()
            .entry((stage_str, mode, eligible_nodes))
            .or_insert_with(|| {
                metrics::counter!(
                    "steve_node_selection_total",
                    "stage" => stage_str,
                    "mode" => mode,
                    "eligible_nodes" => eligible_nodes,
                )
            })
            .increment(1);
    });
}

pub(crate) fn record_selection_metrics(
    started: Instant,
    result: &Result<(BotPlacement, Option<Project>)>,
) {
    thread_local! {
        static SELECTION_SECONDS: std::cell::OnceCell<metrics::Histogram> =
            const { std::cell::OnceCell::new() };
        static SELECTION_TOTAL: std::cell::RefCell<
            std::collections::HashMap<&'static str, metrics::Counter>,
        > = std::cell::RefCell::new(std::collections::HashMap::new());
        static BLOCKED_TOTAL: std::cell::RefCell<
            std::collections::HashMap<&'static str, metrics::Counter>,
        > = std::cell::RefCell::new(std::collections::HashMap::new());
    }
    let elapsed = started.elapsed().as_secs_f64();
    SELECTION_SECONDS.with(|cell| {
        cell.get_or_init(|| metrics::histogram!("steve_bot_selection_seconds"))
            .record(elapsed);
    });
    match result {
        Ok((placement, _)) => {
            let key = placement.explanation.reason.as_str();
            SELECTION_TOTAL.with(|cache| {
                cache
                    .borrow_mut()
                    .entry(key)
                    .or_insert_with(
                        || metrics::counter!("steve_bot_selection_total", "reason" => key),
                    )
                    .increment(1);
            });
        }
        Err(CoreError::Placement(blocked)) => {
            let reasons = blocked
                .rejected
                .iter()
                .map(|b| b.reason)
                .collect::<BTreeSet<_>>();
            BLOCKED_TOTAL.with(|cache| {
                let mut cache = cache.borrow_mut();
                for reason in reasons
                    .into_iter()
                    .chain(blocked.rejected.is_empty().then_some(blocked.reason))
                {
                    let key = reason.as_str();
                    cache
                        .entry(key)
                        .or_insert_with(
                            || metrics::counter!("steve_bot_selection_blocked_total", "reason" => key),
                        )
                        .increment(1);
                }
            });
        }
        Err(_) => {}
    }
}

/// Compute all hard-eligible non-main executor Bots for `req` without ranking or calling any model.
pub(crate) fn eligible(
    db: &Db,
    rt: &dyn AgentRuntime,
    req: &DispatchRequest<'_>,
    default_model: impl Fn(&str) -> Option<String>,
) -> Result<EligibleCandidates> {
    let mut bots = db.bots(req.workspace)?;
    bots.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    let mandatory: Vec<_> = req
        .required_specialties
        .iter()
        .map(|tag| norm_specialty(tag))
        .collect();
    let mut candidates = Vec::new();
    let mut rejected = Vec::new();
    for bot in bots.into_iter().filter(|b| {
        !b.main
            && req.team.is_none_or(|t| t.member(&b.id).is_some())
            && req.harness.is_none_or(|rt_id| rt_id == b.harness.as_str())
    }) {
        let id = bot.id.clone();
        if req.excluded_bots.iter().any(|ex| ex == &id) {
            rejected.push(PlacementBlocker {
                bot: Some(id.into()),
                reason: Rejection::Excluded,
            });
            continue;
        }
        match assess_bot(db, rt, req, bot, &mandatory, &default_model)? {
            Ok(eligible_bot) => candidates.push(eligible_bot),
            Err(reasons) => rejected.extend(reasons.into_iter().map(|reason| PlacementBlocker {
                bot: Some(id.clone().into()),
                reason,
            })),
        }
    }
    candidates.sort_by(|a, b| {
        a.load_key
            .cmp(&b.load_key)
            .then_with(|| a.bot.id.cmp(&b.bot.id))
    });
    let primary_rejection = rejected
        .iter()
        .map(|b| b.reason)
        .find(|reason| *reason != Rejection::Specialty)
        .or_else(|| rejected.first().map(|b| b.reason));
    Ok(EligibleCandidates {
        candidates,
        rejected,
        primary_rejection,
    })
}

/// Validate a specific Bot choice (`req.bot` must be `Some`) without emitting dispatch metrics
/// (used for OFFER card inspection, soft-preference probing, and pre-validation).
pub(crate) fn check_bot_with_count(
    db: &Db,
    rt: &dyn AgentRuntime,
    req: &DispatchRequest<'_>,
    default_model: impl Fn(&str) -> Option<String>,
    reason: PlacementReason,
    why: Option<String>,
) -> Result<(BotPlacement, Option<Project>, usize)> {
    let Some(bot_id) = req.bot else {
        return Err(CoreError::Placement(PlacementBlocked {
            reason: Rejection::NoCandidates,
            rejected: vec![],
        }));
    };
    let Some(bot) = db.bots(req.workspace)?.into_iter().find(|b| b.id == bot_id) else {
        return Err(CoreError::Placement(PlacementBlocked {
            reason: Rejection::Unauthorized,
            rejected: vec![],
        }));
    };
    if req.excluded_bots.iter().any(|ex| ex == &bot.id) {
        return Err(CoreError::Placement(PlacementBlocked {
            reason: Rejection::Excluded,
            rejected: vec![PlacementBlocker {
                bot: Some(bot.id.into()),
                reason: Rejection::Excluded,
            }],
        }));
    }
    if bot.main && !req.allow_main {
        return Err(CoreError::Placement(PlacementBlocked {
            reason: Rejection::OutsideTeam,
            rejected: vec![PlacementBlocker {
                bot: Some(bot.id.into()),
                reason: Rejection::OutsideTeam,
            }],
        }));
    }
    let mandatory: Vec<_> = req
        .required_specialties
        .iter()
        .map(|tag| norm_specialty(tag))
        .collect();
    match assess_bot(db, rt, req, bot, &mandatory, &default_model)? {
        Ok(eligible_bot) => {
            let count = eligible_bot.eligible_node_count;
            let (placement, project) =
                eligible_bot.into_placement(req.node, reason, why, vec![], None, None);
            Ok((placement, project, count))
        }
        Err(reasons) => {
            let primary = reasons
                .iter()
                .copied()
                .find(|r| *r != Rejection::Specialty)
                .or_else(|| reasons.first().copied())
                .unwrap_or(Rejection::Bot);
            let rejected = reasons
                .into_iter()
                .map(|r| PlacementBlocker {
                    bot: Some(bot_id.to_owned().into()),
                    reason: r,
                })
                .collect();
            Err(CoreError::Placement(PlacementBlocked {
                reason: primary,
                rejected,
            }))
        }
    }
}

/// Validate a specific Bot choice (`req.bot` must be `Some`) without emitting dispatch metrics
/// (used for OFFER card inspection and pre-validation).
pub(crate) fn check_bot(
    db: &Db,
    rt: &dyn AgentRuntime,
    req: &DispatchRequest<'_>,
    default_model: impl Fn(&str) -> Option<String>,
    reason: PlacementReason,
    why: Option<String>,
) -> Result<(BotPlacement, Option<Project>)> {
    let (placement, project, _) = check_bot_with_count(db, rt, req, default_model, reason, why)?;
    Ok((placement, project))
}

/// Validate a chosen Bot (`req.bot` must be `Some`) and record `steve_bot_selection_*` /
/// `steve_node_selection_total` metrics.
pub(crate) fn validate(
    db: &Db,
    rt: &dyn AgentRuntime,
    req: &DispatchRequest<'_>,
    default_model: impl Fn(&str) -> Option<String>,
    reason: PlacementReason,
    why: Option<String>,
) -> Result<(BotPlacement, Option<Project>)> {
    let started = Instant::now();
    let result = check_bot_with_count(db, rt, req, default_model, reason, why);
    let public_res = result
        .as_ref()
        .map(|(p, proj, _)| (p.clone(), proj.clone()))
        .map_err(|e| match e {
            CoreError::Placement(b) => CoreError::Placement(b.clone()),
            other => crate::error::msg(other.to_string()),
        });
    record_selection_metrics(started, &public_res);
    if let Ok((_, _, count)) = &result {
        record_node_selection(
            NodeSelectionStage::Placement,
            node_selection_mode(req.node, req.required_nodes.is_some()),
            *count,
        );
    }
    result.map(|(p, proj, _)| (p, proj))
}

/// Validate the workspace coordinator (main bot) after no eligible executor Bot was found.
pub(crate) fn validate_coordinator(
    db: &Db,
    rt: &dyn AgentRuntime,
    req: &DispatchRequest<'_>,
    default_model: impl Fn(&str) -> Option<String>,
    blocked: PlacementBlocked,
    deferred_by: CoordinatorDeferSource,
) -> Result<(BotPlacement, Option<Project>)> {
    let started = Instant::now();
    let mut eligible_count = None;
    let result = (|| {
        let main = db
            .bots(req.workspace)?
            .into_iter()
            .find(|b| b.main)
            .ok_or_else(|| CoreError::Placement(blocked.clone()))?;
        let main_id = main.id.clone();
        if req.excluded_bots.iter().any(|ex| ex == &main_id) {
            let mut rejected = blocked.rejected;
            rejected.push(PlacementBlocker {
                bot: Some(main_id.into()),
                reason: Rejection::Excluded,
            });
            return Err(CoreError::Placement(PlacementBlocked {
                reason: Rejection::Excluded,
                rejected,
            }));
        }
        match assess_bot(db, rt, req, main, &[], &default_model)? {
            Ok(eligible_bot) => {
                eligible_count = Some(eligible_bot.eligible_node_count);
                Ok(eligible_bot.into_placement(
                    req.node,
                    PlacementReason::CoordinatorDeferred,
                    None,
                    blocked.rejected,
                    Some(blocked.reason),
                    Some(deferred_by),
                ))
            }
            Err(reasons) => {
                let mut rejected = blocked.rejected;
                rejected.extend(reasons.iter().copied().map(|reason| PlacementBlocker {
                    bot: Some(main_id.clone().into()),
                    reason,
                }));
                let reason = reasons.first().copied().unwrap_or(blocked.reason);
                Err(CoreError::Placement(PlacementBlocked { reason, rejected }))
            }
        }
    })();
    record_selection_metrics(started, &result);
    if let (Ok(_), Some(count)) = (&result, eligible_count) {
        record_node_selection(
            NodeSelectionStage::Placement,
            node_selection_mode(req.node, req.required_nodes.is_some()),
            count,
        );
    }
    result
}

#[cfg(test)]
mod tests {
    use steve_store::{NewBot, WS};

    use super::*;
    use crate::testkit::Kit;

    #[test]
    fn eligible_and_validate_enforce_hard_constraints_without_ranking() {
        let k = Kit::new();
        let db = k.core.store();
        db.store()
            .bots()
            .seed(
                "review",
                false,
                &NewBot {
                    name: "Review".into(),
                    harness: "fixture".into(),
                    specialties: Some(vec!["code review".into()]),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();
        db.store()
            .bots()
            .seed(
                "off",
                false,
                &NewBot {
                    name: "Off".into(),
                    harness: "fixture".into(),
                    enabled: Some(false),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();
        let req = DispatchRequest {
            workspace: WS,
            bot: None,
            harness: None,
            model: None,
            effort: None,
            team: None,
            project: &Some(None),
            required_specialties: &[],
            node: None,
            required_nodes: None,
            excluded_bots: &[],
            allow_main: false,
        };
        let found = eligible(db, k.rt.as_ref(), &req, |_| None).unwrap();
        let ids: Vec<&str> = found.candidates.iter().map(|c| c.bot.id.as_str()).collect();
        assert_eq!(ids, vec!["dev", "review"]);
        assert!(found.rejected.iter().any(|b| {
            b.bot.as_ref().map(|id| id.as_str()) == Some("off") && b.reason == Rejection::Bot
        }));
        assert_eq!(found.primary_rejection, Some(Rejection::Bot));

        // Required specialties hard-filter candidates without keyword scoring.
        let filtered = eligible(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                required_specialties: &["code-review".into()],
                ..req
            },
            |_| None,
        )
        .unwrap();
        let filtered_ids: Vec<&str> = filtered
            .candidates
            .iter()
            .map(|c| c.bot.id.as_str())
            .collect();
        assert_eq!(filtered_ids, vec!["review"]);

        let (placed, _) = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                bot: Some("review"),
                ..req
            },
            |_| None,
            PlacementReason::SteveSelected,
            Some("Best fit for review".into()),
        )
        .unwrap();
        assert_eq!(placed.explanation.bot.as_str(), "review");
        assert_eq!(placed.explanation.reason, PlacementReason::SteveSelected);
        assert_eq!(
            placed.explanation.why.as_deref(),
            Some("Best fit for review")
        );

        let err = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                bot: Some("off"),
                ..req
            },
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            CoreError::Placement(PlacementBlocked {
                reason: Rejection::Bot,
                ..
            })
        ));

        let (coord, _) = validate_coordinator(
            db,
            k.rt.as_ref(),
            &req,
            |_| None,
            PlacementBlocked {
                reason: Rejection::NoCandidates,
                rejected: vec![],
            },
            CoordinatorDeferSource::Setting,
        )
        .unwrap();
        assert_eq!(coord.explanation.bot.as_str(), "steve");
        assert_eq!(
            coord.explanation.reason,
            PlacementReason::CoordinatorDeferred
        );
    }

    #[test]
    fn validate_enforces_workspace_membership_before_main_bot_restriction() {
        let k = Kit::new();
        let db = k.core.store();
        steve_store::testkit::hub::mutations::seed_users(db.store()).unwrap();
        let ws2 = db
            .store()
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Other".into(),
                    description: None,
                    item_prefix: None,
                },
                "u",
            )
            .unwrap();
        db.store()
            .bots()
            .seed(
                "steve2",
                true,
                &NewBot {
                    name: "Steve2".into(),
                    harness: "fixture".into(),
                    ..Default::default()
                },
                &ws2.id,
            )
            .unwrap();

        let base = DispatchRequest {
            workspace: WS,
            bot: None,
            harness: None,
            model: None,
            effort: None,
            team: None,
            project: &Some(None),
            required_specialties: &[],
            node: None,
            required_nodes: None,
            excluded_bots: &[],
            allow_main: false,
        };

        // In-workspace main bot rejected with OutsideTeam when allow_main=false.
        let main_err = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                bot: Some("steve"),
                ..base
            },
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            main_err,
            CoreError::Placement(PlacementBlocked {
                reason: Rejection::OutsideTeam,
                ..
            })
        ));

        // Cross-workspace main bot rejected with Unauthorized (workspace membership checked first).
        let other_err = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                bot: Some("steve2"),
                ..base
            },
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            other_err,
            CoreError::Placement(PlacementBlocked {
                reason: Rejection::Unauthorized,
                ..
            })
        ));

        // Explicit owner selection allows in-workspace main bot when allow_main=true.
        let (placed, _) = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                bot: Some("steve"),
                allow_main: true,
                ..base
            },
            |_| None,
            PlacementReason::Explicit,
            None,
        )
        .unwrap();
        assert_eq!(placed.explanation.bot.as_str(), "steve");
    }

    #[test]
    fn cross_workspace_bot_ignores_other_workspaces_default_project() {
        let k = Kit::new();
        let db = k.core.store();
        steve_store::testkit::hub::mutations::seed_users(db.store()).unwrap();
        let ws2 = db
            .store()
            .workspaces()
            .create(
                &steve_store::NewWorkspace {
                    name: "Other".into(),
                    description: None,
                    item_prefix: None,
                },
                "u",
            )
            .unwrap();
        let prj1 = db
            .store()
            .projects()
            .create(
                WS,
                &steve_store::NewProject {
                    name: "MainRepo".into(),
                    path: "/main-repo".into(),
                    kind: "dir".into(),
                    device_id: "hub".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        db.store()
            .bots()
            .seed(
                "cross",
                false,
                &NewBot {
                    name: "Cross".into(),
                    harness: "fixture".into(),
                    default_project: Some(prj1.id.clone()),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();
        db.store()
            .bots()
            .set_workspaces("cross", &[WS.into(), ws2.id.clone()])
            .unwrap();

        let (placed_ws1, _) = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                workspace: WS,
                bot: Some("cross"),
                harness: None,
                model: None,
                effort: None,
                team: None,
                project: &None,
                required_specialties: &[],
                node: None,
                required_nodes: None,
                excluded_bots: &[],
                allow_main: false,
            },
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap();
        assert_eq!(placed_ws1.explanation.bot.as_str(), "cross");
        assert_eq!(
            db.bot_default_project("cross", WS).unwrap().as_deref(),
            Some(prj1.id.as_str())
        );

        let (placed_ws2, _) = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                workspace: &ws2.id,
                bot: Some("cross"),
                harness: None,
                model: None,
                effort: None,
                team: None,
                project: &None,
                required_specialties: &[],
                node: None,
                required_nodes: None,
                excluded_bots: &[],
                allow_main: false,
            },
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap();
        assert_eq!(placed_ws2.explanation.bot.as_str(), "cross");
        assert_eq!(db.bot_default_project("cross", &ws2.id).unwrap(), None);
    }

    #[test]
    fn node_selection_load_balances_filters_tags_and_honors_explicit_pinning() {
        let k = Kit::new();
        let db = k.core.store();
        steve_store::testkit::hub::mutations::seed_users(db.store()).unwrap();
        db.store()
            .write::<_, steve_store::StoreError>(|tx| {
                for id in ["mini", "mbp", "linux-gpu"] {
                    let code = format!("code-{id}");
                    steve_store::nodes::create_pairing_as(tx, &code, "u", 1, 9999, true)?;
                    steve_store::nodes::claim_pairing(
                        tx,
                        &code,
                        &steve_store::nodes::NewNode {
                            node_id: id,
                            name: id,
                            pubkey: &[0u8; 32],
                            fingerprint: id,
                        },
                        2,
                    )?;
                }
                steve_store::bot_admin::set_bindings(
                    tx,
                    WS,
                    "dev",
                    &["mini".into(), "mbp".into(), "linux-gpu".into()],
                )?;
                steve_store::nodes::set_tags(tx, "mini", &["macos".into(), "build".into()])?;
                steve_store::nodes::set_tags(
                    tx,
                    "mbp",
                    &["macos".into(), "build".into(), "fast".into()],
                )?;
                steve_store::nodes::set_tags(tx, "linux-gpu", &["linux".into(), "build".into()])?;
                Ok(())
            })
            .unwrap();

        let base = DispatchRequest {
            workspace: WS,
            bot: Some("dev"),
            harness: None,
            model: None,
            effort: None,
            team: None,
            project: &Some(None),
            required_specialties: &[],
            node: None,
            required_nodes: None,
            excluded_bots: &[],
            allow_main: false,
        };

        // 1. Busy first node ("mini") yields to idle second node ("mbp").
        {
            let mut st = k.rt.st();
            st.node_loads.insert(
                "mini".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 4,
                    waiting_turns: 0,
                    bound_sessions: 4,
                    max_sessions: 8,
                    load_per_cpu: Some(0.2),
                },
            );
            st.node_loads.insert(
                "mbp".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 1,
                    waiting_turns: 0,
                    bound_sessions: 1,
                    max_sessions: 8,
                    load_per_cpu: Some(0.2),
                },
            );
            st.node_loads.insert(
                "linux-gpu".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 2,
                    waiting_turns: 0,
                    bound_sessions: 2,
                    max_sessions: 8,
                    load_per_cpu: Some(0.2),
                },
            );
        }
        let (placed, _) = validate(
            db,
            k.rt.as_ref(),
            &base,
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap();
        assert_eq!(placed.node.as_str(), "mbp");

        // 2. CPU saturation (>= 1.0 per CPU) is avoided even with fewer sessions.
        {
            let mut st = k.rt.st();
            st.node_loads.insert(
                "mini".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 0,
                    waiting_turns: 0,
                    bound_sessions: 0,
                    max_sessions: 8,
                    load_per_cpu: Some(1.4),
                },
            );
            st.node_loads.insert(
                "mbp".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 2,
                    waiting_turns: 0,
                    bound_sessions: 2,
                    max_sessions: 8,
                    load_per_cpu: Some(0.3),
                },
            );
            st.node_loads.insert(
                "linux-gpu".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 3,
                    waiting_turns: 0,
                    bound_sessions: 3,
                    max_sessions: 8,
                    load_per_cpu: Some(0.1),
                },
            );
        }
        let (placed, _) = validate(
            db,
            k.rt.as_ref(),
            &base,
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap();
        assert_eq!(placed.node.as_str(), "mbp");

        // 3. Full node (at max_sessions) is avoided in favor of a node with capacity.
        {
            let mut st = k.rt.st();
            st.node_loads.insert(
                "mini".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 4,
                    waiting_turns: 0,
                    bound_sessions: 4,
                    max_sessions: 4,
                    load_per_cpu: Some(0.1),
                },
            );
            st.node_loads.insert(
                "mbp".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 4,
                    waiting_turns: 0,
                    bound_sessions: 4,
                    max_sessions: 8,
                    load_per_cpu: Some(0.4),
                },
            );
            st.node_loads.insert(
                "linux-gpu".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 6,
                    waiting_turns: 0,
                    bound_sessions: 6,
                    max_sessions: 8,
                    load_per_cpu: Some(0.2),
                },
            );
        }
        let (placed, _) = validate(
            db,
            k.rt.as_ref(),
            &base,
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap();
        assert_eq!(placed.node.as_str(), "mbp");

        // 4. Multi-tag required_nodes restricts to nodes carrying all tags and load-balances inside it.
        let mac_build = db
            .store()
            .read(|r| steve_store::nodes::with_all_tags(r, &["macos".into(), "build".into()]))
            .unwrap();
        {
            let mut st = k.rt.st();
            st.node_loads.insert(
                "linux-gpu".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 0,
                    waiting_turns: 0,
                    bound_sessions: 0,
                    max_sessions: 16,
                    load_per_cpu: Some(0.05),
                },
            );
            st.node_loads.insert(
                "mini".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 1,
                    waiting_turns: 0,
                    bound_sessions: 1,
                    max_sessions: 8,
                    load_per_cpu: Some(0.2),
                },
            );
            st.node_loads.insert(
                "mbp".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 3,
                    waiting_turns: 0,
                    bound_sessions: 3,
                    max_sessions: 8,
                    load_per_cpu: Some(0.2),
                },
            );
        }
        let (placed, _) = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                required_nodes: Some(&mac_build),
                ..base
            },
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap();
        assert_eq!(placed.node.as_str(), "mini");

        // 5. Explicit pinning uses the requested node even if busier, and refuses fallback if blocked.
        let (pinned, _) = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                node: Some("mbp"),
                ..base
            },
            |_| None,
            PlacementReason::Explicit,
            None,
        )
        .unwrap();
        assert_eq!(pinned.node.as_str(), "mbp");

        k.rt.st()
            .placement_rejections
            .insert("mbp".into(), Rejection::Offline);
        let pin_err = validate(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                node: Some("mbp"),
                ..base
            },
            |_| None,
            PlacementReason::Explicit,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            pin_err,
            CoreError::Placement(PlacementBlocked {
                reason: Rejection::Offline,
                ..
            })
        ));
    }

    #[test]
    fn node_load_key_balances_active_turns_over_idle_sessions_and_handles_edge_cpu_values() {
        let many_idle = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 25,
                max_sessions: 8,
                load_per_cpu: Some(0.1),
            },
            2,
        );
        let one_active = node_load_key(
            NodeLoadSnapshot {
                running_turns: 1,
                waiting_turns: 0,
                bound_sessions: 1,
                max_sessions: 8,
                load_per_cpu: Some(0.1),
            },
            0,
        );
        assert!(
            many_idle < one_active,
            "idle bound sessions must not prevent choosing a Node with 0 active turns"
        );

        let waiting_low = node_load_key(
            NodeLoadSnapshot {
                running_turns: 1,
                waiting_turns: 0,
                bound_sessions: 3,
                max_sessions: 8,
                load_per_cpu: Some(0.2),
            },
            1,
        );
        let waiting_high = node_load_key(
            NodeLoadSnapshot {
                running_turns: 1,
                waiting_turns: 2,
                bound_sessions: 1,
                max_sessions: 8,
                load_per_cpu: Some(0.2),
            },
            0,
        );
        assert!(waiting_low < waiting_high);

        let not_saturated = node_load_key(
            NodeLoadSnapshot {
                running_turns: 2,
                waiting_turns: 0,
                bound_sessions: 2,
                max_sessions: 8,
                load_per_cpu: Some(0.9),
            },
            1,
        );
        let cpu_saturated = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 0,
                max_sessions: 8,
                load_per_cpu: Some(1.0),
            },
            0,
        );
        assert!(not_saturated < cpu_saturated);

        let at_cap = node_load_key(
            NodeLoadSnapshot {
                running_turns: 4,
                waiting_turns: 4,
                bound_sessions: 4,
                max_sessions: 8,
                load_per_cpu: Some(0.0),
            },
            0,
        );
        let below_cap = node_load_key(
            NodeLoadSnapshot {
                running_turns: 7,
                waiting_turns: 0,
                bound_sessions: 7,
                max_sessions: 8,
                load_per_cpu: Some(0.5),
            },
            1,
        );
        assert!(below_cap < at_cap);

        // Edge CPU values (`None`, `NaN`, `-1.0`, `+inf`) never panic and stay totally ordered.
        let nan = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 1,
                max_sessions: 8,
                load_per_cpu: Some(f64::NAN),
            },
            0,
        );
        let neg = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 1,
                max_sessions: 8,
                load_per_cpu: Some(-0.5),
            },
            0,
        );
        let missing = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 1,
                max_sessions: 8,
                load_per_cpu: None,
            },
            1,
        );
        let pos_inf = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 1,
                max_sessions: 8,
                load_per_cpu: Some(f64::INFINITY),
            },
            0,
        );
        assert!(nan <= missing);
        assert_eq!(missing.cpu_milli, UNKNOWN_CPU_LOAD_MILLI);
        assert_eq!(nan.cpu_milli, UNKNOWN_CPU_LOAD_MILLI);
        assert_eq!(neg.cpu_milli, UNKNOWN_CPU_LOAD_MILLI);
        assert_eq!(pos_inf.cpu_milli, UNKNOWN_CPU_LOAD_MILLI);
        assert!(
            !nan.cpu_saturated
                && !neg.cpu_saturated
                && !pos_inf.cpu_saturated
                && !missing.cpu_saturated
        );

        // Equal load falls back to `bound_sessions`, then binding priority tie-breaker.
        let fewer_bound = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 1,
                max_sessions: 8,
                load_per_cpu: Some(0.25),
            },
            5,
        );
        let more_bound = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 3,
                max_sessions: 8,
                load_per_cpu: Some(0.25),
            },
            0,
        );
        assert!(fewer_bound < more_bound);

        let tie_0 = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 2,
                max_sessions: 8,
                load_per_cpu: Some(0.25),
            },
            0,
        );
        let tie_1 = node_load_key(
            NodeLoadSnapshot {
                running_turns: 0,
                waiting_turns: 0,
                bound_sessions: 2,
                max_sessions: 8,
                load_per_cpu: Some(0.25),
            },
            1,
        );
        assert!(tie_0 < tie_1);
    }

    #[test]
    fn eligible_and_check_bot_do_not_emit_selection_metric_while_validate_records_once() {
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct CounterMap(Arc<Mutex<BTreeMap<String, u64>>>);
        struct Inc(Arc<Mutex<BTreeMap<String, u64>>>, String);
        impl metrics::CounterFn for Inc {
            fn increment(&self, value: u64) {
                *self.0.lock().unwrap().entry(self.1.clone()).or_insert(0) += value;
            }
            fn absolute(&self, value: u64) {
                self.0.lock().unwrap().insert(self.1.clone(), value);
            }
        }
        impl metrics::Recorder for CounterMap {
            fn describe_counter(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_gauge(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_histogram(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn register_counter(
                &self,
                key: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                let mut labels: Vec<String> = key
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                labels.sort();
                let id = format!("{}[{}]", key.name(), labels.join(","));
                metrics::Counter::from_arc(Arc::new(Inc(self.0.clone(), id)))
            }
            fn register_gauge(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }
            fn register_histogram(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }

        // Run in a dedicated thread so thread-local counter caches start empty under the local recorder.
        std::thread::spawn(|| {
            let recorder = CounterMap::default();
            let counts = recorder.0.clone();
            metrics::with_local_recorder(&recorder, || {
                let k = Kit::new();
                let db = k.core.store();
                steve_store::testkit::hub::mutations::seed_users(db.store()).unwrap();
                db.store()
                    .write::<_, steve_store::StoreError>(|tx| {
                        for id in ["n1", "n2"] {
                            let code = format!("code-{id}");
                            steve_store::nodes::create_pairing_as(tx, &code, "u", 1, 9999, true)?;
                            steve_store::nodes::claim_pairing(
                                tx,
                                &code,
                                &steve_store::nodes::NewNode {
                                    node_id: id,
                                    name: id,
                                    pubkey: &[0u8; 32],
                                    fingerprint: id,
                                },
                                2,
                            )?;
                        }
                        steve_store::bot_admin::set_bindings(
                            tx,
                            WS,
                            "dev",
                            &["n1".into(), "n2".into()],
                        )?;
                        Ok(())
                    })
                    .unwrap();

                let req = DispatchRequest {
                    workspace: WS,
                    bot: Some("dev"),
                    harness: None,
                    model: None,
                    effort: None,
                    team: None,
                    project: &Some(None),
                    required_specialties: &[],
                    node: None,
                    required_nodes: None,
                    excluded_bots: &[],
                    allow_main: false,
                };
                let _ = eligible(db, k.rt.as_ref(), &req, |_| None).unwrap();
                let _ = check_bot(
                    db,
                    k.rt.as_ref(),
                    &req,
                    |_| None,
                    PlacementReason::Explicit,
                    None,
                )
                .unwrap();
                {
                    let map = counts.lock().unwrap();
                    let pre_count: u64 = map
                        .iter()
                        .filter(|(name, _)| name.starts_with("steve_node_selection_total"))
                        .map(|(_, v)| *v)
                        .sum();
                    assert_eq!(
                        pre_count, 0,
                        "read-only eligible/check_bot must not record steve_node_selection_total: {map:?}"
                    );
                }

                validate(
                    db,
                    k.rt.as_ref(),
                    &req,
                    |_| None,
                    PlacementReason::Explicit,
                    None,
                )
                .unwrap();
                let map = counts.lock().unwrap();
                assert_eq!(
                    map.get("steve_node_selection_total[eligible_nodes=multi,mode=balanced,stage=placement]")
                        .copied()
                        .unwrap_or(0),
                    1,
                    "validate must record steve_node_selection_total once: {map:?}"
                );
            });
        })
        .join()
        .unwrap();
    }

    #[test]
    fn excluded_bots_are_reported_with_excluded_reason_in_eligible_check_and_coordinator() {
        let k = Kit::new();
        let db = k.core.store();
        db.store()
            .bots()
            .seed(
                "dev",
                false,
                &NewBot {
                    name: "Dev".into(),
                    harness: "fixture".into(),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();
        db.store()
            .bots()
            .seed(
                "review",
                false,
                &NewBot {
                    name: "Review".into(),
                    harness: "fixture".into(),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();

        let excluded = vec!["dev".to_owned(), "steve".to_owned()];
        let req = DispatchRequest {
            workspace: WS,
            bot: None,
            harness: None,
            model: None,
            effort: None,
            team: None,
            project: &Some(None),
            required_specialties: &[],
            node: None,
            required_nodes: None,
            excluded_bots: &excluded,
            allow_main: false,
        };

        // 1. eligible keeps `review` as candidate and explicitly records `dev` as Excluded.
        let found = eligible(db, k.rt.as_ref(), &req, |_| None).unwrap();
        let candidate_ids: Vec<&str> = found.candidates.iter().map(|c| c.bot.id.as_str()).collect();
        assert_eq!(candidate_ids, vec!["review"]);
        assert!(
            found
                .rejected
                .iter()
                .any(|b| b.bot.as_ref().map(|id| id.as_str()) == Some("dev")
                    && b.reason == Rejection::Excluded),
            "expected dev to appear in rejected with Excluded, got {:?}",
            found.rejected
        );
        assert_eq!(found.primary_rejection, Some(Rejection::Excluded));

        // 2. When every non-main bot is excluded, primary_rejection is Excluded (not NoCandidates).
        let all_excluded = vec!["dev".to_owned(), "review".to_owned()];
        let none_left = eligible(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                excluded_bots: &all_excluded,
                ..req
            },
            |_| None,
        )
        .unwrap();
        assert!(none_left.candidates.is_empty());
        assert_eq!(none_left.primary_rejection, Some(Rejection::Excluded));
        assert_eq!(none_left.rejected.len(), 2);
        assert!(
            none_left
                .rejected
                .iter()
                .all(|b| b.reason == Rejection::Excluded)
        );

        // 3. check_bot rejects excluded Bot with Rejection::Excluded even when allow_main=true.
        let picked_err = check_bot(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                bot: Some("dev"),
                allow_main: true,
                ..req
            },
            |_| None,
            PlacementReason::Explicit,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            picked_err,
            CoreError::Placement(PlacementBlocked {
                reason: Rejection::Excluded,
                ref rejected,
            }) if rejected.iter().any(|b| b.bot.as_ref().map(|id| id.as_str()) == Some("dev") && b.reason == Rejection::Excluded)
        ));

        // 4. validate_coordinator rejects excluded coordinator main bot with Rejection::Excluded.
        let coord_err = validate_coordinator(
            db,
            k.rt.as_ref(),
            &req,
            |_| None,
            PlacementBlocked {
                reason: Rejection::Excluded,
                rejected: vec![PlacementBlocker {
                    bot: Some("dev".into()),
                    reason: Rejection::Excluded,
                }],
            },
            CoordinatorDeferSource::Card,
        )
        .unwrap_err();
        assert!(matches!(
            coord_err,
            CoreError::Placement(PlacementBlocked {
                reason: Rejection::Excluded,
                ref rejected,
            }) if rejected.iter().any(|b| b.bot.as_ref().map(|id| id.as_str()) == Some("steve") && b.reason == Rejection::Excluded)
        ));
    }

    #[test]
    fn project_node_intersection_enforces_active_bindings_and_load_balances() {
        let k = Kit::new();
        let db = k.core.store();
        steve_store::testkit::hub::mutations::seed_users(db.store()).unwrap();
        let proj = db
            .store()
            .projects()
            .create(
                WS,
                &steve_store::NewProject {
                    name: "Core".into(),
                    path: "/repo/core".into(),
                    kind: "git".into(),
                    device_id: "hub".into(),
                    worktree: true,
                    ..Default::default()
                },
            )
            .unwrap();
        db.store()
            .write::<_, steve_store::StoreError>(|tx| {
                for id in ["mini", "mbp", "proposed-node"] {
                    let code = format!("code-{id}");
                    steve_store::nodes::create_pairing_as(tx, &code, "u", 1, 9999, true)?;
                    steve_store::nodes::claim_pairing(
                        tx,
                        &code,
                        &steve_store::nodes::NewNode {
                            node_id: id,
                            name: id,
                            pubkey: &[0u8; 32],
                            fingerprint: id,
                        },
                        2,
                    )?;
                }
                // Project active bindings: `local` (seeded by create) + `mbp`.
                // `mini` is invalid and `proposed-node` is proposed -> both ineligible.
                steve_store::projects::upsert_binding(
                    tx,
                    &steve_store::projects::UpsertProjectNodeBinding {
                        project_id: &proj.id,
                        workspace_id: WS,
                        node_id: "mbp",
                        status: steve_types::ProjectNodeBindingStatus::Active,
                        mode: steve_types::ProjectNodeBindingMode::Directory,
                        path: Some("/srv/work/core"),
                        access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                        access_reason: None,
                        access_detail: None,
                        verified_at: None,
                        next_check_at: None,
                        proposed_by: None,
                        proposed_reason: None,
                        decision_id: None,
                    },
                )?;
                steve_store::projects::upsert_binding(
                    tx,
                    &steve_store::projects::UpsertProjectNodeBinding {
                        project_id: &proj.id,
                        workspace_id: WS,
                        node_id: "mini",
                        status: steve_types::ProjectNodeBindingStatus::Invalid,
                        mode: steve_types::ProjectNodeBindingMode::Directory,
                        path: Some("/srv/work/broken"),
                        access_status: steve_types::ProjectNodeAccessStatus::Denied,
                        access_reason: Some(steve_types::ProjectNodeAccessReason::AuthFailed),
                        access_detail: None,
                        verified_at: None,
                        next_check_at: None,
                        proposed_by: None,
                        proposed_reason: None,
                        decision_id: None,
                    },
                )?;
                steve_store::projects::upsert_binding(
                    tx,
                    &steve_store::projects::UpsertProjectNodeBinding {
                        project_id: &proj.id,
                        workspace_id: WS,
                        node_id: "proposed-node",
                        status: steve_types::ProjectNodeBindingStatus::Proposed,
                        mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                        path: None,
                        access_status: steve_types::ProjectNodeAccessStatus::Unknown,
                        access_reason: None,
                        access_detail: None,
                        verified_at: None,
                        next_check_at: None,
                        proposed_by: Some("steve"),
                        proposed_reason: Some("idle"),
                        decision_id: None,
                    },
                )?;
                steve_store::bot_admin::set_bindings(
                    tx,
                    WS,
                    "dev",
                    &["mini".into(), "proposed-node".into()],
                )?;
                Ok(())
            })
            .unwrap();

        let proj_opt = Some(Some(proj.id.clone()));
        let base = DispatchRequest {
            workspace: WS,
            bot: Some("dev"),
            harness: None,
            model: None,
            effort: None,
            team: None,
            project: &proj_opt,
            required_specialties: &[],
            node: None,
            required_nodes: None,
            excluded_bots: &[],
            allow_main: false,
        };

        // 1. Empty intersection (only invalid/proposed project bindings) fails with ProjectNodeUnbound.
        let err = check_bot(
            db,
            k.rt.as_ref(),
            &base,
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            CoreError::Placement(PlacementBlocked {
                reason: Rejection::ProjectNodeUnbound,
                ..
            })
        ));

        // 2. Bot bound to [local, mbp, mini] intersects to {local, mbp} and load-balances to idle mbp.
        db.store()
            .write::<_, steve_store::StoreError>(|tx| {
                steve_store::bot_admin::set_bindings(
                    tx,
                    WS,
                    "dev",
                    &["local".into(), "mbp".into(), "mini".into()],
                )?;
                Ok(())
            })
            .unwrap();
        {
            let mut st = k.rt.st();
            st.node_loads.insert(
                "local".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 4,
                    waiting_turns: 0,
                    bound_sessions: 4,
                    max_sessions: 8,
                    load_per_cpu: Some(0.5),
                },
            );
            st.node_loads.insert(
                "mbp".into(),
                crate::runtime::NodeLoadSnapshot {
                    running_turns: 0,
                    waiting_turns: 0,
                    bound_sessions: 0,
                    max_sessions: 8,
                    load_per_cpu: Some(0.1),
                },
            );
        }
        let (placed, _, count) = check_bot_with_count(
            db,
            k.rt.as_ref(),
            &base,
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap();
        assert_eq!(placed.node.as_str(), "mbp");
        assert_eq!(count, 2);
        assert!(
            placed
                .explanation
                .rejected
                .iter()
                .any(|b| b.reason == Rejection::ProjectNodeUnbound),
            "unbound node mini should be recorded as skipped: {:?}",
            placed.explanation.rejected
        );

        // 3. Pinning an unbound node (`mini`) fails with ProjectNodeUnbound rather than falling back.
        let pinned_err = check_bot(
            db,
            k.rt.as_ref(),
            &DispatchRequest {
                node: Some("mini"),
                ..base
            },
            |_| None,
            PlacementReason::SteveSelected,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            pinned_err,
            CoreError::Placement(PlacementBlocked {
                reason: Rejection::ProjectNodeUnbound,
                ..
            })
        ));
    }
}
