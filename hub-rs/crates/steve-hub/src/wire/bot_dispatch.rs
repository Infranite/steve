//! Assess ordered Bot bindings against current authority and Node capabilities.
use steve_core::{CoreError, Result};
use steve_node_api::{
    AdapterStatus, HarnessCapability, HarnessChoice, NodeId, PermissionMode, SetupState,
};
use steve_store::{
    Bot, BotRows, Read, StoreError, bot_admin,
    bot_dispatch::{self, Scope},
    node_directory,
};

use super::{core::RoutedRuntime, node_binding};
use crate::wire::core::{BotNodeCandidate, BotNodeCandidates, BotNodeState, DispatchNodesResponse};

use steve_types::devices::{
    NodeBotEligibility, NodeBotEligibilityAction, NodeBotEligibilityReason,
    NodeDispatchEligibilityView,
};
use steve_types::{
    BotPlacement, Millis, PlacementBlocked, PlacementBlocker, PlacementExplanation,
    PlacementReason, PlacementRejection as Reason,
};

pub(crate) fn text(reason: Reason) -> String {
    match reason {
        Reason::NoCandidates => steve_i18n::t!("hub.dispatch.no_candidates"),
        Reason::OutsideTeam => steve_i18n::t!("hub.dispatch.outside_team"),
        Reason::Excluded => steve_i18n::t!("hub.dispatch.excluded"),
        Reason::Bot => steve_i18n::t!("hub.dispatch.bot"),
        Reason::Specialty => steve_i18n::t!("hub.dispatch.specialty"),
        Reason::NoBindings => steve_i18n::t!("hub.dispatch.no_bindings"),
        Reason::Unauthorized => steve_i18n::t!("hub.dispatch.unauthorized"),
        Reason::Project => steve_i18n::t!("hub.dispatch.project"),
        Reason::ProjectNodeUnbound => steve_i18n::t!("hub.dispatch.project_node_unbound"),
        Reason::NodeMismatch => steve_i18n::t!("hub.dispatch.node_mismatch"),
        Reason::Affinity => steve_i18n::t!("hub.dispatch.affinity"),
        Reason::Tag => steve_i18n::t!("hub.dispatch.tag"),
        Reason::Offline => steve_i18n::t!("hub.dispatch.offline"),
        Reason::Harness => steve_i18n::t!("hub.dispatch.harness"),
        Reason::SignIn => steve_i18n::t!("hub.dispatch.signin"),
        Reason::SessionProbe => steve_i18n::t!("hub.dispatch.session_probe"),
        Reason::Model => steve_i18n::t!("hub.dispatch.model"),
        Reason::Effort => steve_i18n::t!("hub.dispatch.effort"),
        Reason::Permission => steve_i18n::t!("hub.dispatch.permission"),
        Reason::Pending => steve_i18n::t!("hub.dispatch.pending"),
        Reason::Local => steve_i18n::t!("hub.dispatch.local"),
        Reason::BindFailed => steve_i18n::t!("hub.dispatch.bind_failed"),
        Reason::DispatchFailed => steve_i18n::t!("hub.dispatch.dispatch_failed"),
        Reason::InvalidChoice => steve_i18n::t!("hub.dispatch.invalid_choice"),
    }
}

/// Why `node` cannot be shown as a verified candidate for `choice`. `pending`: nothing says it
/// cannot run it (no current report, or one that does not say), which does not keep a session
/// from it ([`blocks`]); every other reason is a reported mismatch.
fn compatible(
    cap: Option<&HarnessCapability>,
    choice: &HarnessChoice,
    mode: Option<PermissionMode>,
) -> Option<Reason> {
    let Some(cap) = cap else {
        return Some(Reason::Harness);
    };
    match cap.setup.as_ref().map(|s| s.state) {
        Some(SetupState::Unknown) => return Some(Reason::Pending),
        Some(SetupState::Installing | SetupState::NotInstalled) => return Some(Reason::Harness),
        _ => {}
    }
    let Some(adapter) = &cap.adapter else {
        return Some(Reason::Pending);
    };
    if adapter.status != AdapterStatus::Ready {
        return Some(Reason::Harness);
    }
    if adapter.session_auth_required == Some(true) {
        return Some(Reason::SignIn);
    }
    if adapter.cli_requirement_met == Some(false) {
        return Some(Reason::SessionProbe);
    }
    let Some(offer) = &adapter.session else {
        return Some(if adapter.session_error.is_some() {
            Reason::SessionProbe
        } else {
            Reason::Pending
        });
    };
    if cap.setup.as_ref().is_some_and(|s| {
        s.state != SetupState::Ready
            || s.components
                .iter()
                .any(|c| c.requirement_met == Some(false))
    }) {
        return Some(Reason::SessionProbe);
    }
    if let Some(model) = &choice.model {
        if offer.models.is_empty() {
            return Some(Reason::Pending);
        }
        if !offer.models.iter().any(|m| &m.id == model) {
            return Some(Reason::Model);
        }
    } else if offer.default_model.as_ref().is_none_or(|m| m.is_empty()) {
        // The actual default of an opaque offer is not known.
        return Some(Reason::Pending);
    }
    let Some(modes) = &adapter.execution_modes else {
        return Some(Reason::Pending);
    };
    if mode.is_none_or(|mode| !modes.contains(&mode) || !offer.modes.contains(&mode)) {
        return Some(Reason::Permission);
    }
    None
}

/// Enforce Project <-> Node binding rules for one execution Node.
/// Only `status = 'active'` bindings are eligible:
/// - `directory` requires a valid path (`root_id` on `"local"`, `remote_dir_root_path` on remote Nodes).
/// - `remote_git` requires a non-empty `projects.remote_url`, and when `check_caps` is set, fails
///   closed unless the Node advertises [`steve_node_api::Capabilities::supports_remote_git_workspace`]
///   (returning [`Reason::Pending`] while a remote Node's capabilities are not yet known).
#[allow(clippy::too_many_arguments)]
fn project_binding_blocker(
    c: &mut impl Read,
    ws: &str,
    project_id: &str,
    archived: bool,
    project_ws: &str,
    remote_url: Option<&str>,
    node: &str,
    node_caps: Option<&steve_node_api::Capabilities>,
    check_caps: bool,
) -> steve_store::Result<Option<Reason>> {
    if archived || project_ws != ws {
        return Ok(Some(Reason::Project));
    }
    let Some(binding) = steve_store::projects::active_binding(c, ws, project_id, node)? else {
        return Ok(Some(Reason::ProjectNodeUnbound));
    };
    match binding.mode {
        steve_types::ProjectNodeBindingMode::Directory => {
            let valid = binding.path.as_deref().is_some_and(|p| {
                if node == "local" {
                    node_binding::root_id(std::path::Path::new(p)).is_some()
                } else {
                    node_binding::remote_dir_root_path(p).is_some()
                }
            });
            if !valid {
                return Ok(Some(Reason::Project));
            }
        }
        steve_types::ProjectNodeBindingMode::RemoteGit => {
            if remote_url.map(str::trim).is_none_or(str::is_empty) {
                return Ok(Some(Reason::Project));
            }
            if check_caps {
                match node_caps {
                    Some(caps) if caps.supports_remote_git_workspace() => {}
                    Some(_) => return Ok(Some(Reason::Project)),
                    None if node != "local" => return Ok(Some(Reason::Pending)),
                    None => {}
                }
            }
        }
    }
    Ok(None)
}

/// Public read-only eligibility helper mirroring [`project_binding_blocker`] so dispatch prompts
/// and `steve_nodes_list` only advertise `(project, node)` pairs that execution can actually run.
#[allow(clippy::too_many_arguments)]
pub(crate) fn can_execute_project_binding(
    c: &mut impl Read,
    ws: &str,
    project_id: &str,
    archived: bool,
    project_ws: &str,
    remote_url: Option<&str>,
    node: &str,
    node_caps: Option<&steve_node_api::Capabilities>,
    check_caps: bool,
) -> steve_store::Result<bool> {
    Ok(project_binding_blocker(
        c, ws, project_id, archived, project_ws, remote_url, node, node_caps, check_caps,
    )?
    .is_none())
}

/// Structural constraints shared by preflight and the binding transaction: authorization, the
/// project's active Node bindings, the item's tag, and the Node the item's other sessions are bound to.
fn node_blocker(
    c: &mut impl Read,
    ws: &str,
    item: &str,
    session: Option<&str>,
    node: &str,
) -> steve_store::Result<Option<Reason>> {
    if node != "local" && !node_binding::node_takes(c, node, ws)? {
        return Ok(Some(Reason::Unauthorized));
    }
    if let Some(pid) = bot_admin::item_project_id(c, item, ws)? {
        let Some(proj) = steve_store::projects::project(c, ws, &pid)? else {
            return Ok(Some(Reason::Project));
        };
        if let Some(reason) = project_binding_blocker(
            c,
            ws,
            &pid,
            proj.archived,
            ws,
            proj.remote_url.as_deref(),
            node,
            None,
            false,
        )? {
            return Ok(Some(reason));
        }
    }
    item_node_blocker(c, item, session, node)
}

fn item_node_blocker(
    c: &mut impl Read,
    item: &str,
    session: Option<&str>,
    node: &str,
) -> steve_store::Result<Option<Reason>> {
    let tags = steve_store::nodes::item_tags(c, item)?;
    if !tags.is_empty()
        && !steve_store::nodes::with_all_tags(c, &tags)?
            .iter()
            .any(|n| n == node)
    {
        return Ok(Some(Reason::Tag));
    }
    let other = bot_admin::wrong_node(c, item, session, node)?;
    if other {
        return Ok(Some(Reason::Affinity));
    }
    Ok(None)
}

/// Authorization stays current through the transaction that fixes the session Node.
pub(super) fn commit_guard(
    c: &mut impl Read,
    session: &str,
    node: &str,
) -> steve_store::Result<()> {
    let Some(row) = steve_store::node_sessions::authority::session(c, session)? else {
        return Ok(());
    };
    let Some(item) = row.item else { return Ok(()) };
    let ws = row.workspace;
    let bot = row.bot.unwrap_or_else(|| "steve".into());
    let required = bot_dispatch::initial(c, &item)?.and_then(|p| p.required_node);
    if required.as_ref().is_some_and(|id| id.as_str() != node) {
        return Err(StoreError::Conflict(text(Reason::Unauthorized)));
    }
    match bot_dispatch::scope(c, &ws, &item, &bot)? {
        Scope::Nodes(nodes) if nodes.iter().any(|n| n == node) => {
            let active = BotRows(c)
                .local(&ws, &bot)?
                .is_some_and(|(_, enabled)| enabled);
            if !active {
                return Err(StoreError::Conflict(text(Reason::Bot)));
            }
            if let Some(why) = node_blocker(c, &ws, &item, Some(session), node)? {
                return Err(StoreError::Conflict(text(why)));
            }
            Ok(())
        }
        _ => Err(StoreError::Conflict(text(Reason::BindFailed))),
    }
}

/// What keeps a session from a Node: a reported mismatch, never a report that is missing or says
/// nothing (#234). A newly bound Node still needs a verified report ([`compatible`]).
fn blocks(reason: Option<Reason>) -> Option<Reason> {
    reason.filter(|r| *r != Reason::Pending)
}

impl RoutedRuntime {
    pub(crate) fn dispatch_probe_target(&self, node: &str) -> Option<Option<u64>> {
        if node == "local" {
            self.node.as_ref().filter(|n| !n.is_stopped())?;
            if self.fleet.is_none() {
                return Some(None);
            }
        }
        let id = NodeId::new(node.to_string()).ok()?;
        Some(Some(self.fleet.as_ref()?.remote(&id).ready_generation()?))
    }

    pub(crate) fn node_load_snapshot(
        &self,
        node: &str,
    ) -> Result<steve_core::runtime::NodeLoadSnapshot> {
        let (active, room) = self.store.read(|r| {
            Ok::<_, StoreError>((
                steve_store::runtime::active_sessions_on_node(r, node)?,
                steve_store::runtime::session_room(r, node)?,
            ))
        })?;
        /// Maximum age (ms) for a Node's 1-minute CPU load average sample to affect placement.
        const PLACEMENT_NODE_VITALS_MAX_AGE_MS: i64 = 60 * 1000;
        let since = crate::nodes::now() - PLACEMENT_NODE_VITALS_MAX_AGE_MS;
        let load_per_cpu =
            crate::metrics::latest_node(node, since).and_then(|v| match (v.load, v.cpus) {
                (Some(l), Some(c)) if c > 0 && l[0].is_finite() && l[0] >= 0.0 => {
                    Some(l[0] / c as f64)
                }
                _ => None,
            });
        let running_turns = u32::try_from(room.running.max(0)).unwrap_or(u32::MAX);
        let waiting_turns = u32::try_from(room.waiting.max(0)).unwrap_or(u32::MAX);
        let bound_sessions = u32::try_from(active.max(0)).unwrap_or(u32::MAX);
        let max_sessions = if room.max > 0 {
            u32::try_from(room.max).unwrap_or(steve_core::runtime::DEFAULT_NODE_MAX_SESSIONS)
        } else {
            steve_core::runtime::DEFAULT_NODE_MAX_SESSIONS
        };
        Ok(steve_core::runtime::NodeLoadSnapshot {
            running_turns,
            waiting_turns,
            bound_sessions,
            max_sessions,
            load_per_cpu,
        })
    }

    pub(crate) fn dispatch_nodes(&self, ws: &str) -> Result<DispatchNodesResponse> {
        let (visible, tags_by_node) = self.store.read(|r| {
            let local_name = node_directory::name(r, "local")?.unwrap_or_else(|| "Hub".into());
            let mut visible = vec![("local".to_string(), local_name, true)];
            for n in node_directory::workspace_candidates(r, ws)? {
                visible.push((n.id, n.name, false));
            }
            let tags_by_node = steve_store::nodes::all_tags(r)?;
            Ok::<_, StoreError>((visible, tags_by_node))
        })?;
        let mut all_tags = std::collections::BTreeSet::new();
        let mut nodes = Vec::with_capacity(visible.len());
        for (id, name, local) in visible {
            let online = self.dispatch_probe_target(&id).is_some()
                || (local && self.node.as_ref().is_some_and(|n| !n.is_stopped()));
            let mut tags = tags_by_node.get(&id).cloned().unwrap_or_default();
            tags.sort();
            tags.dedup();
            for tag in &tags {
                all_tags.insert(tag.clone());
            }
            let snap = self.node_load_snapshot(&id)?;
            nodes.push(steve_types::DispatchNodeSummary {
                id,
                name,
                local,
                online,
                tags,
                active_sessions: snap.running_turns,
                max_sessions: snap.max_sessions,
                load_per_cpu: snap.load_per_cpu,
            });
        }
        Ok(DispatchNodesResponse {
            nodes,
            tags: all_tags.into_iter().collect(),
        })
    }

    /// Evaluates every enabled specialist Bot in `ws` against `node_id` for dispatch visibility.
    pub(crate) fn node_dispatch(
        &self,
        ws: &str,
        me: &str,
        node_id: &str,
    ) -> Result<NodeDispatchEligibilityView> {
        let (visible, paused) = self.store.read(|r| {
            let row = steve_store::nodes::get(r, node_id)?;
            let visible = if node_id == "local" {
                true
            } else {
                let owned_live = row.as_ref().is_some_and(|n| {
                    n.owner == me && matches!(n.state.as_str(), "active" | "paused")
                });
                owned_live || node_binding::node_takes(r, node_id, ws)?
            };
            let paused = if node_id == "local" {
                !steve_store::node_sessions::planning::local_admits_work(r)?
            } else {
                row.as_ref().is_some_and(|n| n.state == "paused")
            };
            Ok::<_, StoreError>((visible, paused))
        })?;
        if !visible {
            return Err(CoreError::Status(
                404,
                steve_i18n::t!("hub.nodes.admin_node_not_found"),
            ));
        }
        let bots = self.store.bots().list(Some(ws))?;
        let default_projects = self.store.bots().default_projects_in(ws)?;
        let mut out = Vec::new();
        for bot in bots.into_iter().filter(|b| b.enabled && !b.main) {
            let bound = self
                .store
                .read(|r| bot_dispatch::bindings(r, ws, &bot.id))?
                .iter()
                .any(|n| n == node_id);
            let choice = self.bot_choice(ws, &bot);
            let follows_default = bot.model.as_deref().is_none_or(|m| m.trim().is_empty());
            let model_display = bot
                .model
                .clone()
                .filter(|m| !m.trim().is_empty())
                .or_else(|| choice.model.clone());
            let project = default_projects
                .get(&bot.id)
                .map(|id| self.store.projects().get(id))
                .transpose()?
                .flatten();
            let assess = if paused {
                Some(Reason::Offline)
            } else {
                self.assess_node(ws, project.as_ref(), node_id, &choice, &bot.perm_mode)?
            };
            let (eligible, reason_code, reason_detail, can_toggle_bind, action_kind, action_target) =
                classify_dispatch_eligibility(
                    paused,
                    assess,
                    project.map(|p| p.name),
                    model_display.clone(),
                    &bot.id,
                    &bot.harness,
                    node_id,
                    bound,
                );
            out.push(NodeBotEligibility {
                bot_id: bot.id,
                name: bot.name,
                harness: bot.harness,
                model: model_display,
                follows_default,
                eligible,
                reason_code,
                reason_detail,
                bound,
                can_toggle_bind,
                action_kind,
                action_target,
            });
        }
        Ok(NodeDispatchEligibilityView {
            node_id: node_id.to_owned(),
            bots: out,
        })
    }

    pub(super) fn report(
        &self,
        node: &str,
        choice: &HarnessChoice,
        requested_mode: Option<&str>,
    ) -> (Option<Reason>, Option<i64>) {
        let Some(generation) = self.dispatch_probe_target(node) else {
            return (Some(Reason::Offline), None);
        };
        let Some((at, cap)) = self
            .dispatch_harnesses
            .as_ref()
            .and_then(|h| h.target_report(node, generation, &choice.harness))
        else {
            return (Some(Reason::Pending), None);
        };
        let mode = steve_node_api::PermissionMode::parse(requested_mode.unwrap_or("ask"));
        let bad = compatible(cap.as_ref(), choice, mode);
        (bad, Some(at))
    }

    fn bot_choice(&self, ws: &str, bot: &Bot) -> HarnessChoice {
        HarnessChoice {
            harness: bot.harness.clone(),
            model: bot.model.clone().or_else(|| {
                self.host
                    .core
                    .get()
                    .and_then(|c| c.models().agent_model(ws, &bot.harness))
            }),
            effort: bot.reasoning_effort.non_default(),
        }
    }

    pub(super) fn bot_candidates(&self, ws: &str, bot: &str) -> Result<BotNodeCandidates> {
        let bot = self
            .store
            .bots()
            .get(bot)?
            .filter(|b| !b.main)
            .ok_or(StoreError::NotFound("Bot not found"))?;
        if !self.store.bots().in_workspace(&bot.id, ws)? {
            return Err(StoreError::NotFound("Bot not found").into());
        }
        let (bindings, names, configured) = self.store.read(|r| {
            let bindings = bot_dispatch::bindings(r, ws, &bot.id)?;
            let mut names = vec![("local".to_string(), None)];
            names.extend(
                node_directory::workspace_candidates(r, ws)?
                    .into_iter()
                    .map(|n| (n.id, Some(n.name))),
            );
            // Stale bindings must remain removable, without leaking a formerly authorized Node's
            // name or capability report once its grant has disappeared.
            let visible: Vec<String> = names.iter().map(|(id, _)| id.clone()).collect();
            let configured: Vec<_> = bindings
                .iter()
                .filter(|id| visible.contains(id))
                .cloned()
                .collect();
            Ok::<_, StoreError>((bindings, names, configured))
        })?;
        let choice = self.bot_choice(ws, &bot);
        let candidates = names
            .into_iter()
            .map(|(id, name)| {
                let (reason, checked_at) = self.report(&id, &choice, Some(&bot.perm_mode));
                let (checked_at, stale) = match checked_at {
                    Some(at) => (Some(at), false),
                    None => match self
                        .dispatch_harnesses
                        .as_ref()
                        .and_then(|h| h.last_known_at(&id))
                    {
                        Some(at) => (Some(at), true),
                        None => (None, false),
                    },
                };
                let state = match reason {
                    None => BotNodeState::Candidate,
                    Some(Reason::Pending) => BotNodeState::Pending,
                    _ => BotNodeState::Unavailable,
                };
                BotNodeCandidate {
                    id,
                    name,
                    state,
                    reason,
                    checked_at,
                    stale,
                    provider_verified: false,
                }
            })
            .collect();
        Ok(BotNodeCandidates {
            unavailable_bindings: bindings.len() - configured.len(),
            bindings: configured,
            candidates,
        })
    }

    /// Cached live capabilities for `node` (`local` or a connected paired remote Node), if known.
    pub(crate) fn node_capabilities(&self, node: &str) -> Option<steve_node_api::Capabilities> {
        if node == "local" {
            return self
                .node
                .as_ref()
                .and_then(|n| n.node().cached_capabilities());
        }
        let id = NodeId::new(node).ok()?;
        let remote = self.fleet.as_ref()?.remote(&id);
        remote.generation()?;
        remote.cached_capabilities()
    }

    pub(super) fn assess_node(
        &self,
        ws: &str,
        project: Option<&steve_store::Project>,
        node: &str,
        choice: &HarnessChoice,
        mode: &str,
    ) -> Result<Option<Reason>> {
        if steve_node_api::PermissionMode::parse(mode).is_none() {
            return Ok(Some(Reason::Permission));
        }
        if node != "local" && !self.store.read(|r| node_binding::node_takes(r, node, ws))? {
            return Ok(Some(Reason::Unauthorized));
        }
        if let Some(p) = project {
            let caps = self.node_capabilities(node);
            if let Some(reason) = self.store.read(|r| {
                project_binding_blocker(
                    r,
                    ws,
                    &p.id,
                    p.archived,
                    &p.workspace_id,
                    p.remote_url.as_deref(),
                    node,
                    caps.as_ref(),
                    true,
                )
            })? {
                // Do not mask an offline remote Node as `Pending` simply because live
                // capabilities are unavailable while disconnected; let `self.report` classify Offline.
                if reason != Reason::Pending || self.dispatch_probe_target(node).is_some() {
                    return Ok(Some(reason));
                }
            }
        }
        let reason = self.report(node, choice, Some(mode)).0;
        // The Hub supervises its own Node. While its coordinator catches up, a binding is
        // durable and its commands wait in the ledger until the Node can take them.
        if reason == Some(Reason::Offline)
            && node == "local"
            && self.host.local_node.get().is_some()
            && self
                .node
                .as_ref()
                .is_some_and(|n| !n.is_stopped() && !n.is_reconciled())
        {
            return Ok(None);
        }
        Ok(blocks(reason))
    }

    fn item_routes(&self, item: &steve_store::Item, bot: &str) -> Result<Routes> {
        let (scope, initial) = self.store.read(|r| {
            Ok::<_, StoreError>((
                bot_dispatch::scope(r, &item.workspace_id, &item.id, bot)?,
                bot_dispatch::initial(r, &item.id)?,
            ))
        })?;
        let Scope::Nodes(nodes) = scope else {
            return Err(blocked(bot, &[Reason::OutsideTeam]));
        };
        let active = self
            .store
            .read(|r| BotRows(r).local(&item.workspace_id, bot))?
            .is_some_and(|(_, enabled)| enabled);
        let bot = self
            .store
            .bots()
            .get(bot)?
            .filter(|_| active)
            .ok_or_else(|| blocked(bot, &[Reason::Bot]))?;
        let project = item
            .project_id
            .as_deref()
            .map(|id| self.store.projects().get(id))
            .transpose()?
            .flatten();
        let nodes = nodes
            .into_iter()
            .enumerate()
            .filter(|(_, node)| {
                initial
                    .as_ref()
                    .and_then(|p| p.required_node.as_ref())
                    .is_none_or(|id| id.as_str() == node)
            })
            .collect();
        Ok(Routes {
            bot,
            initial,
            project,
            nodes,
        })
    }

    fn route_blocker(&self, target: &Target<'_>, node: &str) -> Result<Option<Reason>> {
        if let Some(why) = self
            .store
            .read(|r| item_node_blocker(r, &target.item.id, target.session, node))?
        {
            return Ok(Some(why));
        }
        self.assess_node(
            &target.item.workspace_id,
            target.project,
            node,
            target.choice,
            target.mode,
        )
    }

    fn scope_routes(&self, ws: &str, bot_id: &str) -> Result<Routes> {
        let active = self
            .store
            .read(|r| BotRows(r).local(ws, bot_id))?
            .is_some_and(|(_, enabled)| enabled);
        let bot = self
            .store
            .bots()
            .get(bot_id)?
            .filter(|_| active)
            .ok_or_else(|| blocked(bot_id, &[Reason::Bot]))?;
        let nodes = self
            .store
            .read(|r| bot_dispatch::bindings(r, ws, &bot.id))?
            .into_iter()
            .enumerate()
            .collect();
        Ok(Routes {
            bot,
            initial: None,
            project: None,
            nodes,
        })
    }

    /// Admission for an item-less read-only conversation scope session against `bot`'s workspace
    /// Nodes under forced `PermissionMode::Plan` (never querying an empty item id).
    pub(super) fn check_scope_dispatch_choice(
        &self,
        ws: &str,
        bot: &str,
        choice_override: Option<&HarnessChoice>,
    ) -> Result<()> {
        let routes = self.scope_routes(ws, bot)?;
        if !routes.bot.perm_mode.is_empty()
            && steve_node_api::PermissionMode::parse(&routes.bot.perm_mode).is_none()
        {
            return Err(blocked(bot, &[Reason::Permission]));
        }
        let default_choice;
        let choice = match choice_override {
            Some(c) => c,
            None => {
                default_choice = self.bot_choice(ws, &routes.bot);
                &default_choice
            }
        };
        let plan_mode = steve_node_api::PermissionMode::Plan.as_str();
        let mut rejected = Vec::new();
        for (_, node) in &routes.nodes {
            match self.assess_node(ws, None, node, choice, plan_mode)? {
                Some(why) => rejected.push(why),
                None => return Ok(()),
            }
        }
        Err(blocked(bot, &rejected))
    }

    fn bind_scope_session(
        &self,
        s: &steve_store::Session,
        after: Option<&str>,
        system_context: Option<&str>,
    ) -> Result<()> {
        use steve_store::conversation_scopes::{
            LiveScopeSessionState, validate_live_scope_session,
        };

        let session = s.id.as_str();
        let bot = s.bot_id.as_deref().unwrap_or("steve");
        if !matches!(
            validate_live_scope_session(&self.store, &s.workspace_id, session)?,
            LiveScopeSessionState::Active { .. }
        ) {
            return Err(blocked(bot, &[Reason::Local]));
        }
        let routes = self.scope_routes(&s.workspace_id, bot)?;
        let choice = HarnessChoice {
            harness: s.harness.clone(),
            model: s.model.clone(),
            effort: s.reasoning_effort.non_default(),
        };
        let plan_mode = steve_node_api::PermissionMode::Plan.as_str();
        let mut ranked = Vec::with_capacity(routes.nodes.len());
        for (priority, node) in &routes.nodes {
            let tie_rank = (*priority as u32).saturating_add(1);
            let load_key =
                steve_core::runtime::node_load_key(self.node_load_snapshot(node)?, tie_rank);
            ranked.push((*priority, node, load_key));
        }
        ranked.sort_by_key(|(_, _, key)| *key);
        let mut rejected = Vec::new();
        for (_, node, _) in ranked {
            if let Some(why) = self.assess_node(&s.workspace_id, None, node, &choice, plan_mode)? {
                rejected.push(why);
                continue;
            }
            let planned = if node.as_str() == "local" {
                self.node.as_ref().ok_or(Reason::Offline).and_then(|local| {
                    self.local_plan(session)
                        .map(|plan| (local.clone(), plan))
                        .map_err(|_| Reason::Local)
                })
            } else {
                let caps = self.node_capabilities(node);
                node_binding::remote_plan(
                    &self.store,
                    node,
                    session,
                    Some(plan_mode),
                    caps.as_ref(),
                )
                .map_err(|_| Reason::Local)
                .and_then(|plan| {
                    NodeId::new(node.clone())
                        .ok()
                        .and_then(|id| self.fleet.as_ref()?.start(&id))
                        .map(|rt| (rt, plan))
                        .ok_or(Reason::Offline)
                })
            };
            let (rt, plan) = match planned {
                Ok(p) => p,
                Err(why) => {
                    rejected.push(why);
                    continue;
                }
            };
            if plan.choice != choice
                || plan.policy.permissions != steve_node_api::PermissionMode::Plan
            {
                rejected.push(Reason::BindFailed);
                continue;
            }
            match rt.bind_after_with_context(&plan, after, system_context) {
                Ok(()) => return Ok(()),
                Err(_) => rejected.push(Reason::BindFailed),
            }
        }
        Err(blocked(bot, &rejected))
    }

    /// Admission before preparing a worktree or interrupting another session for a handoff.
    pub(super) fn check_dispatch(&self, item_id: &str, bot: &str) -> Result<()> {
        self.check_dispatch_choice(item_id, bot, None)
    }

    /// Admission for an explicit [`HarnessChoice`] (e.g. a handoff switching harness or model).
    pub(super) fn check_dispatch_choice(
        &self,
        item_id: &str,
        bot: &str,
        choice_override: Option<&HarnessChoice>,
    ) -> Result<()> {
        let item = self
            .store
            .items()
            .get(item_id)?
            .ok_or(StoreError::NotFound("Item"))?;
        let routes = self.item_routes(&item, bot)?;
        let default_choice;
        let choice = match choice_override {
            Some(c) => c,
            None => {
                default_choice = self.bot_choice(&item.workspace_id, &routes.bot);
                &default_choice
            }
        };
        let target = Target {
            item: &item,
            session: None,
            project: routes.project.as_ref(),
            choice,
            mode: &routes.bot.perm_mode,
        };
        let mut rejected = Vec::new();
        for (_, node) in &routes.nodes {
            match self.route_blocker(&target, node)? {
                Some(why) => rejected.push(why),
                None => return Ok(()),
            }
        }
        Err(blocked(bot, &rejected))
    }

    /// Bind a new item session. The item selects its Bot only once, and a handoff names its Bot
    /// explicitly (or selects via W3.1 placement). The admitted Bot's current grants and Node
    /// constraints are checked again here.
    pub(super) fn bind_dispatch(
        &self,
        session: &str,
        after: Option<&str>,
        explanation: Option<&PlacementExplanation>,
        system_context: Option<&str>,
    ) -> Result<bool> {
        let Some(s) = self.store.sessions().get(session)? else {
            return Ok(true);
        };
        let Some(item_id) = s.item_id.as_deref() else {
            let lookup = steve_store::conversation_scopes::read_scope_session_binding(
                &self.store,
                &s.workspace_id,
                &s.id,
            )?;
            if matches!(
                lookup,
                steve_store::conversation_scopes::ScopeSessionLookup::NotScope
            ) {
                return Ok(false);
            }
            if let Err(err) = self.bind_scope_session(&s, after, system_context) {
                tracing::warn!(session = %s.id, "scope session dispatch binding refused: {err}");
                if let Some(n) = self.node.as_ref().filter(|n| !n.is_stopped()) {
                    n.fell_back();
                }
            }
            return Ok(true);
        };
        let item = self
            .store
            .items()
            .get(item_id)?
            .ok_or(StoreError::NotFound("Item"))?;
        let error = match self.bind_item_session(&item, &s, after, explanation, system_context) {
            Ok(()) => return Ok(true),
            Err(CoreError::Placement(error)) => error,
            Err(other) => return Err(other),
        };
        self.store.write(|w| {
            bot_dispatch::record(w, &item.workspace_id, &item.id, Some(session), Err(&error))
        })?;
        if let Some(n) = self.node.as_ref().filter(|n| !n.is_stopped()) {
            n.fell_back();
        }
        Ok(true)
    }

    fn bind_item_session(
        &self,
        item: &steve_store::Item,
        s: &steve_store::Session,
        after: Option<&str>,
        explanation: Option<&PlacementExplanation>,
        system_context: Option<&str>,
    ) -> Result<()> {
        let session = s.id.as_str();
        let bot = s.bot_id.as_deref().unwrap_or("steve");
        let routes = self.item_routes(item, bot)?;
        let choice = HarnessChoice {
            harness: s.harness.clone(),
            model: s.model.clone(),
            effort: s.reasoning_effort.non_default(),
        };
        let mode = self.perm_mode(session);
        let target = Target {
            item,
            session: Some(session),
            project: routes.project.as_ref(),
            choice: &choice,
            mode: mode.as_deref().unwrap_or("ask"),
        };
        let initial_node = routes.initial.as_ref().map(|p| p.node.as_str());
        let mut ranked = Vec::with_capacity(routes.nodes.len());
        for (priority, node) in &routes.nodes {
            let is_initial = initial_node == Some(node.as_str());
            let tie_rank = if is_initial {
                0
            } else {
                (*priority as u32).saturating_add(1)
            };
            let load_key =
                steve_core::runtime::node_load_key(self.node_load_snapshot(node)?, tie_rank);
            ranked.push((*priority, node, (!is_initial, load_key)));
        }
        ranked.sort_by_key(|(_, _, key)| *key);
        let item_tags = self
            .store
            .read(|r| steve_store::nodes::item_tags(r, &item.id))?;
        let selection_mode = steve_core::placement::node_selection_mode(
            routes
                .initial
                .as_ref()
                .and_then(|p| p.required_node.as_ref().map(|n| n.as_str())),
            !item_tags.is_empty(),
        );
        let mut rejected = Vec::new();
        for (idx, (priority, node, _)) in ranked.iter().enumerate() {
            if let Some(why) = self.route_blocker(&target, node)? {
                rejected.push(why);
                continue;
            }
            let planned = if node.as_str() == "local" {
                self.node.as_ref().ok_or(Reason::Offline).and_then(|node| {
                    self.local_plan(session)
                        .map(|plan| (node.clone(), plan))
                        .map_err(|_| Reason::Local)
                })
            } else {
                let caps = self.node_capabilities(node);
                node_binding::remote_plan(
                    &self.store,
                    node,
                    session,
                    mode.as_deref(),
                    caps.as_ref(),
                )
                .map_err(|_| Reason::Project)
                .and_then(|plan| {
                    NodeId::new((*node).clone())
                        .ok()
                        .and_then(|id| self.fleet.as_ref()?.start(&id))
                        .map(|rt| (rt, plan))
                        .ok_or(Reason::Offline)
                })
            };
            let (rt, plan) = match planned {
                Ok(p) => p,
                Err(why) => {
                    rejected.push(why);
                    continue;
                }
            };
            if plan.choice != choice {
                rejected.push(Reason::BindFailed);
                continue;
            }
            let failed_over = routes.is_failover(node, explanation);
            let receipt = routes.placement(node, *priority, &choice, &rejected, explanation);
            match rt.bind_after_scoped(&plan, after, &receipt, system_context) {
                Ok(()) => {
                    if failed_over
                        && let Ok(payload) =
                            serde_json::to_string(&steve_types::DispatchEvent::Selected {
                                bot: receipt.explanation.bot.clone(),
                                node: Some(receipt.node.clone()),
                                why: None,
                            })
                        && let Err(e) = self.store.timeline().add(
                            &item.id,
                            "steve",
                            "dispatch",
                            &payload,
                            Some(session),
                            &[],
                        )
                    {
                        tracing::warn!(
                            item = %item.id,
                            session,
                            node,
                            "failover dispatch timeline event not recorded: {e}"
                        );
                    }
                    let mut eligible_count = 1usize;
                    for (_, other_node, _) in &ranked[idx + 1..] {
                        match self.route_blocker(&target, other_node) {
                            Ok(None) => eligible_count += 1,
                            Ok(Some(_)) => {}
                            Err(e) => tracing::debug!(
                                session,
                                node = other_node,
                                "post-bind eligible count probe failed: {e}"
                            ),
                        }
                    }
                    steve_core::placement::record_node_selection(
                        steve_core::placement::NodeSelectionStage::Bind,
                        selection_mode,
                        eligible_count,
                    );
                    return Ok(());
                }
                Err(e) => tracing::info!(session, node, "scoped binding refused: {e}"),
            }
            rejected.push(Reason::BindFailed);
        }
        Err(blocked(bot, &rejected))
    }

    pub(super) fn dispatch_refusal(&self, session: &str) -> Option<String> {
        let error = self
            .store
            .read(|r| bot_dispatch::refusal(r, session))
            .ok()??;
        Some(match error.reason {
            Reason::Local => match self
                .local_plan(session)
                .err()
                .and_then(super::core::unbound_why)
            {
                Some(why) => steve_i18n::t!("hub.node.refused", why = why),
                None => text(Reason::Local),
            },
            reason => text(reason),
        })
    }
}

struct Target<'a> {
    item: &'a steve_store::Item,
    session: Option<&'a str>,
    project: Option<&'a steve_store::Project>,
    choice: &'a HarnessChoice,
    mode: &'a str,
}

struct Routes {
    bot: Bot,
    initial: Option<BotPlacement>,
    project: Option<steve_store::Project>,
    nodes: Vec<(usize, String)>,
}

impl Routes {
    /// True only when binding the same Bot as the initial placement landed on a different Node
    /// (unpinned failover), never when a subsequent session runs for a different Bot.
    fn is_failover(&self, node: &str, override_explanation: Option<&PlacementExplanation>) -> bool {
        override_explanation.is_none()
            && self.initial.as_ref().is_some_and(|p| {
                p.explanation.bot.as_str() == self.bot.id && p.node.as_str() != node
            })
    }

    fn placement(
        &self,
        node: &str,
        priority: usize,
        choice: &HarnessChoice,
        rejected: &[Reason],
        override_explanation: Option<&PlacementExplanation>,
    ) -> BotPlacement {
        let mut explanation = override_explanation
            .cloned()
            .or_else(|| {
                self.initial
                    .as_ref()
                    .filter(|p| p.explanation.bot.as_str() == self.bot.id)
                    .map(|p| p.explanation.clone())
            })
            .unwrap_or_else(|| PlacementExplanation {
                bot: self.bot.id.clone().into(),
                reason: PlacementReason::ExistingAssignment,
                why: None,
                rejected: vec![],
                fallback: None,
                deferred_by: None,
            });
        // If binding landed on a different Node than initial placement selected (e.g. unpinned
        // failover when the initial Node went offline before bind), drop any `why` written for the
        // initial Node so the recorded receipt never contradicts actual execution.
        if self.is_failover(node, override_explanation) {
            explanation.why = None;
            if explanation.fallback.is_none() {
                explanation.fallback = rejected.first().copied();
            }
        }
        for reason in rejected {
            let blocker = PlacementBlocker {
                bot: Some(explanation.bot.clone()),
                reason: *reason,
            };
            if !explanation.rejected.contains(&blocker) {
                explanation.rejected.push(blocker);
            }
        }
        BotPlacement {
            rule_version: self.initial.as_ref().map_or(1, |p| p.rule_version),
            bot_revision: self.bot.revision,
            at: Millis(steve_store::now()),
            node: node.into(),
            required_node: self.initial.as_ref().and_then(|p| p.required_node.clone()),
            node_priority: priority as u32,
            harness: choice.harness.clone(),
            model: choice.model.clone(),
            reasoning_effort: choice.effective_effort(),
            explanation,
        }
    }
}

fn blocked(bot: &str, rejected: &[Reason]) -> CoreError {
    CoreError::Placement(PlacementBlocked {
        reason: rejected.first().copied().unwrap_or(Reason::NoBindings),
        rejected: rejected
            .iter()
            .map(|reason| PlacementBlocker {
                bot: Some(bot.into()),
                reason: *reason,
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn discovery_requires_a_scratch_session_and_node_policy_not_just_a_model_name() {
        let mut cap: HarnessCapability = serde_json::from_value(json!({
            "name":"fixture", "version":"1", "sessions":true, "jobs":false,
            "models":["work"], "resume":true, "cancel":true, "permissions":true,
            "images":false, "enforcement":[],
            "adapter":{"title":"Fixture","status":"ready"}
        }))
        .unwrap();
        let mut choice = HarnessChoice {
            harness: "fixture".into(),
            model: Some("work".into()),
            effort: Some(steve_types::ReasoningEffort::High),
        };
        let check = |cap: &HarnessCapability, choice: &HarnessChoice, mode| {
            compatible(Some(cap), choice, Some(mode))
        };
        assert_eq!(
            check(&cap, &choice, PermissionMode::Ask),
            Some(Reason::Pending)
        );
        cap.adapter.as_mut().unwrap().session_auth_required = Some(true);
        assert_eq!(
            check(&cap, &choice, PermissionMode::Ask),
            Some(Reason::SignIn)
        );
        let a = cap.adapter.as_mut().unwrap();
        a.session_auth_required = None;
        a.session = Some(serde_json::from_value(json!({
            "modes":["ask","full_access"], "models":[{"id":"work"}], "default_model":"work", "efforts":["high"]
        })).unwrap());
        assert_eq!(
            check(&cap, &choice, PermissionMode::Ask),
            Some(Reason::Pending)
        );
        cap.adapter.as_mut().unwrap().execution_modes = Some(vec![PermissionMode::Ask]);
        assert_eq!(
            check(&cap, &choice, PermissionMode::FullAccess),
            Some(Reason::Permission)
        );
        assert_eq!(check(&cap, &choice, PermissionMode::Ask), None);
        choice.model = Some("different-subscription".into());
        assert_eq!(
            check(&cap, &choice, PermissionMode::Ask),
            Some(Reason::Model)
        );
        // Canonical reasoning effort never blocks placement: adapter layer maps or falls back to default.
        choice.model = None;
        choice.effort = Some(steve_types::ReasoningEffort::Max);
        assert_eq!(check(&cap, &choice, PermissionMode::Ask), None);
        choice.effort = None;
        assert_eq!(check(&cap, &choice, PermissionMode::Ask), None);
        // an adapter listing no models cannot verify one, nor refuse it
        let offer = cap.adapter.as_mut().unwrap().session.as_mut().unwrap();
        offer.models.clear();
        choice.model = Some("work".into());
        assert_eq!(
            check(&cap, &choice, PermissionMode::Ask),
            Some(Reason::Pending)
        );
        // what is only unverified does not keep a session from a Node; a mismatch does
        assert_eq!(blocks(Some(Reason::Pending)), None);
        assert_eq!(blocks(Some(Reason::Model)), Some(Reason::Model));
    }

    #[test]
    fn failover_detection_matches_initial_bot_only() {
        let make_bot = |id: &str| Bot {
            id: id.into(),
            workspace_id: "default".into(),
            name: id.into(),
            role: String::new(),
            main: false,
            harness: "claude-code".into(),
            model: None,
            rules: String::new(),
            accept_mode: String::new(),
            perm_mode: "ask".into(),
            enabled: true,
            revision: 1,
            updated: 0,
            persona: String::new(),
            proactive: 0,
            avatar: Default::default(),
            prompt: None,
            device: None,
            owner: None,
            reasoning_effort: Default::default(),
            specialties: vec![],
        };
        let initial = BotPlacement {
            rule_version: 1,
            bot_revision: 1,
            at: Millis(1),
            node: "nod_mbp".into(),
            required_node: None,
            node_priority: 0,
            harness: "claude-code".into(),
            model: None,
            reasoning_effort: Default::default(),
            explanation: PlacementExplanation {
                bot: "dev".into(),
                reason: PlacementReason::SteveSelected,
                why: Some("mbp was idle".into()),
                rejected: vec![],
                fallback: None,
                deferred_by: None,
            },
        };
        let same_bot = Routes {
            bot: make_bot("dev"),
            initial: Some(initial.clone()),
            project: None,
            nodes: vec![],
        };
        let other_bot = Routes {
            bot: make_bot("review"),
            initial: Some(initial),
            project: None,
            nodes: vec![],
        };
        let choice = HarnessChoice {
            harness: "claude-code".into(),
            model: None,
            effort: None,
        };

        assert!(same_bot.is_failover("local", None));
        assert!(!same_bot.is_failover("nod_mbp", None));
        assert!(
            !other_bot.is_failover("local", None),
            "different bot binding on another node is not a failover of the initial bot"
        );
        let failover_receipt = same_bot.placement("local", 1, &choice, &[Reason::Offline], None);
        assert_eq!(failover_receipt.explanation.why, None);
        assert_eq!(failover_receipt.explanation.fallback, Some(Reason::Offline));

        let other_receipt = other_bot.placement("local", 0, &choice, &[Reason::Offline], None);
        assert_eq!(other_receipt.explanation.fallback, None);
    }

    #[test]
    fn classify_dispatch_eligibility_maps_project_node_unbound_to_needs_repo() {
        let project_unbound = classify_dispatch_eligibility(
            false,
            Some(Reason::ProjectNodeUnbound),
            Some("Core Repo".into()),
            Some("sonnet".into()),
            "bot_dev",
            "claude-code",
            "nod_remote",
            true,
        );
        assert_eq!(
            project_unbound,
            (
                false,
                NodeBotEligibilityReason::NeedsRepo,
                Some("Core Repo".into()),
                true,
                NodeBotEligibilityAction::LinkRepo,
                Some("bot_dev".into()),
            )
        );

        let project_missing = classify_dispatch_eligibility(
            false,
            Some(Reason::Project),
            None,
            None,
            "bot_dev",
            "claude-code",
            "nod_remote",
            false,
        );
        assert_eq!(project_missing.1, NodeBotEligibilityReason::NeedsRepo);
        assert_eq!(project_missing.4, NodeBotEligibilityAction::LinkRepo);
        assert!(!project_missing.3);

        let paused = classify_dispatch_eligibility(
            true,
            Some(Reason::ProjectNodeUnbound),
            Some("Core Repo".into()),
            None,
            "bot_dev",
            "claude-code",
            "nod_remote",
            true,
        );
        assert_eq!(paused.1, NodeBotEligibilityReason::Paused);
        assert_eq!(paused.4, NodeBotEligibilityAction::ResumeNode);
        assert_eq!(paused.5.as_deref(), Some("nod_remote"));
    }

    #[test]
    fn offline_remote_node_with_remote_git_binding_reports_offline_not_pending() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            steve_store::Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher)
                .unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_users_and_workspace_members(
            &store, "me", "me",
        )
        .unwrap();
        store
            .write::<_, StoreError>(|tx| {
                let code = "pair-nod_remote";
                steve_store::nodes::create_pairing_as(tx, code, "me", 1, 9999, true)?;
                steve_store::nodes::claim_pairing(
                    tx,
                    code,
                    &steve_store::nodes::NewNode {
                        node_id: "nod_remote",
                        name: "RemoteBox",
                        pubkey: &[3u8; 32],
                        fingerprint: "nod_remote",
                    },
                    2,
                )?;
                Ok(())
            })
            .unwrap();
        let proj = store
            .projects()
            .create(
                steve_store::WS,
                &steve_store::NewProject {
                    name: "PortableGit".into(),
                    path: String::new(),
                    kind: "git".into(),
                    device_id: String::new(),
                    worktree: true,
                    remote_url: Some("https://github.com/org/portable.git".into()),
                    default_branch: Some("main".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .write::<_, StoreError>(|w| {
                steve_store::projects::upsert_binding(
                    w,
                    &steve_store::projects::UpsertProjectNodeBinding {
                        project_id: &proj.id,
                        workspace_id: steve_store::WS,
                        node_id: "nod_remote",
                        status: steve_types::ProjectNodeBindingStatus::Active,
                        mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                        path: None,
                        access_status: steve_types::ProjectNodeAccessStatus::Verified,
                        access_reason: None,
                        access_detail: None,
                        verified_at: Some(100),
                        next_check_at: Some(10_000),
                        proposed_by: None,
                        proposed_reason: None,
                        decision_id: None,
                    },
                )?;
                Ok(())
            })
            .unwrap();
        let bot = store
            .bots()
            .create(
                steve_store::WS,
                &steve_store::NewBot {
                    name: "RemoteDev".into(),
                    harness: "claude-code".into(),
                    default_project: Some(proj.id.clone()),
                    ..Default::default()
                },
                "me",
            )
            .unwrap()
            .unwrap();
        let host = std::sync::Arc::new(super::super::core::HubHost {
            store: store.clone(),
            data_dir: dir.path().to_path_buf(),
            core: Default::default(),
            flow: Default::default(),
            approval: Default::default(),
            local_node: Default::default(),
        });
        let routed = super::super::core::RoutedRuntime {
            node: None,
            fleet: None,
            store: store.clone(),
            host,
            workspaces: super::super::workspaces::Workspaces::new(store, None, None, vec![]),
            worktrees: None,
            dispatch_harnesses: None,
        };
        let choice = HarnessChoice {
            harness: "claude-code".into(),
            model: None,
            effort: None,
        };
        assert_eq!(
            routed
                .assess_node(steve_store::WS, Some(&proj), "nod_remote", &choice, "ask")
                .unwrap(),
            Some(Reason::Offline)
        );
        let view = routed
            .node_dispatch(steve_store::WS, "me", "nod_remote")
            .unwrap();
        let row = view.bots.iter().find(|b| b.bot_id == bot.id).unwrap();
        assert_eq!(row.reason_code, NodeBotEligibilityReason::NodeOffline);
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_dispatch_eligibility(
    paused: bool,
    assess: Option<Reason>,
    project_name: Option<String>,
    model_display: Option<String>,
    bot_id: &str,
    bot_harness: &str,
    node_id: &str,
    bound: bool,
) -> (
    bool,
    NodeBotEligibilityReason,
    Option<String>,
    bool,
    NodeBotEligibilityAction,
    Option<String>,
) {
    if paused {
        return (
            false,
            NodeBotEligibilityReason::Paused,
            None,
            bound,
            NodeBotEligibilityAction::ResumeNode,
            Some(node_id.to_owned()),
        );
    }
    match assess {
        None => (
            true,
            NodeBotEligibilityReason::Ok,
            None,
            true,
            NodeBotEligibilityAction::None,
            None,
        ),
        Some(Reason::Project | Reason::ProjectNodeUnbound) => (
            false,
            NodeBotEligibilityReason::NeedsRepo,
            project_name,
            bound,
            NodeBotEligibilityAction::LinkRepo,
            Some(bot_id.to_owned()),
        ),
        Some(Reason::Tag) => (
            false,
            NodeBotEligibilityReason::TagMismatch,
            None,
            bound,
            NodeBotEligibilityAction::EditTags,
            Some(node_id.to_owned()),
        ),
        Some(Reason::SignIn) => (
            false,
            NodeBotEligibilityReason::SignIn,
            Some(bot_harness.to_owned()),
            bound,
            NodeBotEligibilityAction::FixHarness,
            Some(bot_harness.to_owned()),
        ),
        Some(Reason::Model) => (
            false,
            NodeBotEligibilityReason::ModelUnavailable,
            model_display,
            bound,
            NodeBotEligibilityAction::FixHarness,
            Some(bot_harness.to_owned()),
        ),
        Some(Reason::Harness | Reason::SessionProbe) => (
            false,
            NodeBotEligibilityReason::HarnessUnavailable,
            Some(bot_harness.to_owned()),
            bound,
            NodeBotEligibilityAction::FixHarness,
            Some(bot_harness.to_owned()),
        ),
        Some(Reason::Offline) => (
            false,
            NodeBotEligibilityReason::NodeOffline,
            None,
            bound,
            NodeBotEligibilityAction::None,
            None,
        ),
        Some(Reason::Unauthorized | Reason::Permission) => (
            false,
            NodeBotEligibilityReason::Permission,
            None,
            bound,
            NodeBotEligibilityAction::None,
            None,
        ),
        Some(_) => (
            false,
            NodeBotEligibilityReason::Unavailable,
            None,
            bound,
            NodeBotEligibilityAction::None,
            None,
        ),
    }
}
