//! Test doubles: a scripted agent runtime that behaves like acp.ts's turn bookkeeping, a canned model
//! gateway, and a temp-dir harness.

use crate::error::{Result, msg};
use crate::gateway::{ModelGateway, Tier};
use crate::repo::{BusEvent, Db as Store};
use crate::runtime::{AgentRuntime, Answered, Flushed, Prompted, Released, Running, Stop, TurnEnd};
use crate::{Core, CoreConfig};
use async_trait::async_trait;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use steve_store::Ingest;

#[derive(Default)]
pub struct FakeState {
    pub placement_rejections: HashMap<String, steve_types::PlacementRejection>,
    /// (session, text, via) of every turn started
    pub prompts: Vec<(String, String, String)>,
    pub turning: HashSet<String>,
    /// The attempt each turning session runs now (`a1`, `a2`, … across the runtime).
    pub attempts: HashMap<String, String>,
    pub next_attempt: u64,
    /// Sessions whose running turn a stop reached.
    pub cancelled: Vec<String>,
    /// Sessions whose running turn was interrupted with [`AgentRuntime::stop_after_prompt`].
    pub cancelled_after_prompt: Vec<String>,
    /// Every `stop` and what it did.
    pub stops: Vec<(Running, Stop)>,
    /// The user's stops ([`AgentRuntime::stop`]), each a cancel too.
    pub stopped: Vec<String>,
    pub released: Vec<String>,
    /// What `release` answers per session ([`Released::Gone`] when not set).
    pub release_answers: HashMap<String, Released>,
    /// `created` calls: (session, the release it waits for)
    pub created: Vec<(String, Option<String>)>,
    /// Personal `system_context` passed to `created_with_placement` per session.
    pub system_contexts: HashMap<String, String>,
    /// A Node starts only after another thread can read the committed session (ST-174).
    pub starts_require_commit: bool,
    /// decision id → still answerable
    pub permissions: HashSet<String>,
    /// decision id → answerable through a queued command (a Node's): answers are [`Answered::Pending`]
    pub pending_permissions: HashSet<String>,
    /// Every answer fails (the backend's store, say).
    pub answer_error: bool,
    /// A decision's input queue refuses the write.
    pub decision_prompt_error: bool,
    /// The user's stop fails: the backend cannot tell whether it reached the turn (its Node
    /// unreachable, say). Recorded in `stopped`, nothing is cancelled.
    pub user_stop_error: bool,
    pub answered: Vec<(String, Option<String>)>,
    pub holding: bool,
    /// `set_mode` calls: (session, mode)
    /// Every `set_mode` fails (not recorded in `modes`).
    /// Every `set_mode` is a mode the backend cannot express (recorded in `modes`).
    /// (session, files) of every prompt sent right away
    pub files: Vec<(String, Vec<crate::repo::FileRef>)>,
    /// Per `flush`: whether it ran inside a tokio runtime (the real runtime spawns the turn there).
    pub flush_in_runtime: Vec<bool>,
    /// Sessions whose last attempt's outcome nobody can tell ([`AgentRuntime::uncertain`]).
    pub uncertain: HashSet<String>,
    /// Working directories simulated as unusable ([`AgentRuntime::cwd_usable`] returns `false`).
    pub unusable_cwds: HashSet<String>,
    /// Sessions whose backend recovers them after a restart ([`AgentRuntime::recovers_itself`]).
    pub recovers_itself: HashSet<String>,
    /// Why new sessions cannot run ([`AgentRuntime::refusal`]); `None`: they run.
    pub refuse: Option<String>,
    /// Synthetic error returned from [`AgentRuntime::prompt`]; `None`: normal prompt delivery.
    pub prompt_error: Option<String>,
    /// Why no Bot can run an item now ([`AgentRuntime::can_run`], the preflight); `None`: they can.
    pub cannot_run: Option<String>,
    /// Every session's Node has no link, for this reason.
    pub node_offline: Option<String>,
    /// `flush` takes nothing and answers false (a session still opening, say).
    pub flush_stuck: bool,
    /// The next `stop` comes too late: the turn it names ended just before and took the queue as
    /// its follow-up (a new attempt), so the stop reaches nothing.
    pub follow_up_before_stop: bool,
    /// The backend makes items' worktrees ([`AgentRuntime::makes_worktrees`]).
    pub makes_worktrees: bool,
    /// `created` binds the session where its worktree is made (else it stays with the core).
    pub binds_worktrees: bool,
    /// `created` binds the session to a directory it only opens (its item was first prepared
    /// there as an existing directory): it makes no worktree.
    pub binds_existing: bool,
    /// Per `created` that bound a session: whether its directory was there by then.
    pub bound_with_dir: Vec<bool>,
    /// Sessions whose worktree the backend makes ([`AgentRuntime::makes_workspace`]).
    pub node_made: HashSet<String>,
    /// `tidy` calls: (session, keep_branch).
    pub tidies: Vec<(String, bool)>,
    /// What [`AgentRuntime::mode_state`] says per session (none: it cannot tell).
    pub mode_states: HashMap<String, crate::runtime::ModeState>,
    /// Optional BotProposal returned by [`AgentRuntime::propose_bot`].
    pub bot_proposal: Option<steve_types::BotProposal>,
    /// Simulated non-local remote Nodes visible across workspaces in tests.
    pub remote_nodes: Vec<crate::runtime::RemoteNodeSnapshot>,
    /// Optional test hook invoked after a session is created (with `self.st()` lock released).
    pub on_created: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// Simulated Node load snapshots keyed by `node_id` for placement tests.
    pub node_loads: HashMap<String, crate::runtime::NodeLoadSnapshot>,
}

/// acp.ts in miniature: turns are tracked, prompts queue behind a running turn or the hold, and a test
/// ends turns explicitly with [`FakeRuntime::end_turn`].
pub struct FakeRuntime {
    pub store: Store,
    pub s: Mutex<FakeState>,
    /// Signalled after every `flush`.
    pub flushed: tokio::sync::Notify,
    /// Signalled after every `stop`.
    pub stopped: tokio::sync::Notify,
    /// Every `stop` takes it shared first: a test holding it exclusively delays the stops.
    pub stop_gate: RwLock<()>,
}

impl FakeRuntime {
    fn session_blocker(&self, sid: &str) -> Result<Option<steve_store::item_gate::GateBlocker>> {
        Ok(steve_store::core_fixture::thread::session_blocker(
            self.store.store(),
            sid,
        )?)
    }

    pub fn st(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.s.lock().unwrap()
    }
    fn run(&self, st: &mut FakeState, sid: &str, msgs: &[(String, String)]) {
        st.turning.insert(sid.into());
        st.next_attempt += 1;
        let attempt = format!("a{}", st.next_attempt);
        st.attempts.insert(sid.into(), attempt);
        for (t, v) in msgs {
            let _ = self
                .store
                .event_add(sid, "user", json!({"text": t, "via": v}));
        }
        let text = msgs
            .iter()
            .map(|(t, _)| t.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let via = msgs.first().map(|(_, v)| v.clone()).unwrap_or_default();
        st.prompts.push((sid.into(), text, via));
        let s = self.store.session(sid).ok().flatten();
        let status = if s.and_then(|s| s.acp_session_id).is_some() {
            "running"
        } else {
            "starting"
        };
        let _ = self.store.session_patch(sid, crate::patch![status: status]);
    }
    /// Texts prompted to a session, in order.
    pub fn prompts_of(&self, sid: &str) -> Vec<String> {
        self.st()
            .prompts
            .iter()
            .filter(|p| p.0 == sid)
            .map(|p| p.1.clone())
            .collect()
    }
    /// End the running turn like acp.ts `runTurn`: queued rows run next (no turn-end callback), else the core hears about it.
    pub fn end_turn(&self, core: &Core, sid: &str, stop: &str, error: Option<&str>) {
        let (next, attempt) = {
            let mut st = self.st();
            st.turning.remove(sid);
            let attempt = st.attempts.remove(sid);
            let _ = self.store.session_patch(
                sid,
                crate::patch![status: if stop == "error" { "error" } else { "idle" }],
            );
            let _ = self
                .store
                .event_add(sid, "turn_end", json!({"stopReason": stop}));
            let q = if st.holding || self.session_blocker(sid).unwrap().is_some() {
                vec![]
            } else {
                self.store.queue_take(sid).unwrap()
            };
            if !q.is_empty() {
                let msgs: Vec<_> = q.into_iter().map(|q| (q.text, q.via)).collect();
                self.run(&mut st, sid, &msgs);
                return;
            }
            (
                st.holding && !self.store.queued(sid).unwrap().is_empty(),
                attempt,
            )
        };
        if next {
            return;
        }
        core.on_turn_end(TurnEnd {
            session_id: sid.into(),
            attempt,
            stop_reason: stop.into(),
            error: error.map(String::from),
        })
        .unwrap();
    }
    /// The agent says something (stored as a `steve.v1` text entry, as the Node path writes it).
    pub fn say(&self, sid: &str, text: &str) {
        self.store
            .event_add(
                sid,
                steve_transcript::TEXT,
                json!({"role": "assistant", "text": text}),
            )
            .unwrap();
    }
}

impl AgentRuntime for FakeRuntime {
    fn inspect_remote_nodes(
        &self,
        _workspace: &str,
    ) -> Result<Vec<crate::runtime::RemoteNodeSnapshot>> {
        Ok(self.st().remote_nodes.clone())
    }

    fn assess_placement_node(
        &self,
        _workspace: &str,
        _project: Option<&steve_store::Project>,
        node: &str,
        _choice: &steve_node_api::HarnessChoice,
        _mode: &str,
    ) -> Result<Option<steve_types::PlacementRejection>> {
        Ok(self.st().placement_rejections.get(node).copied())
    }

    fn node_load(&self, node: &str) -> Result<crate::runtime::NodeLoadSnapshot> {
        if let Some(snap) = self.st().node_loads.get(node).copied() {
            return Ok(snap);
        }
        let (bound, room) = self.store.store().read(|r| {
            Ok::<_, steve_store::StoreError>((
                steve_store::runtime::active_sessions_on_node(r, node)?,
                steve_store::runtime::session_room(r, node)?,
            ))
        })?;
        Ok(crate::runtime::NodeLoadSnapshot {
            running_turns: u32::try_from(room.running.max(0)).unwrap_or(u32::MAX),
            waiting_turns: u32::try_from(room.waiting.max(0)).unwrap_or(u32::MAX),
            bound_sessions: u32::try_from(bound.max(0)).unwrap_or(u32::MAX),
            max_sessions: if room.max > 0 {
                u32::try_from(room.max).unwrap_or(crate::runtime::DEFAULT_NODE_MAX_SESSIONS)
            } else {
                crate::runtime::DEFAULT_NODE_MAX_SESSIONS
            },
            load_per_cpu: None,
        })
    }

    fn can_run(&self, _item: &str, _bot: &str, _harness: &str) -> Result<()> {
        match self.st().cannot_run.clone() {
            Some(why) => Err(msg(why)),
            None => Ok(()),
        }
    }
    fn propose_bot(
        &self,
        req: &crate::CreateItem,
        blocked: &steve_types::PlacementBlocked,
    ) -> Result<Option<steve_types::BotProposal>> {
        let draft = if let Some(preset) = self.st().bot_proposal.clone() {
            preset
        } else if req.bot.as_deref().is_none_or(str::is_empty)
            && matches!(
                blocked.reason,
                steve_types::PlacementRejection::NoCandidates
                    | steve_types::PlacementRejection::NoBindings
                    | steve_types::PlacementRejection::OutsideTeam
                    | steve_types::PlacementRejection::Specialty
            )
            && let Some(node_id) = req.node.as_deref()
        {
            let remote = self
                .st()
                .remote_nodes
                .iter()
                .find(|n| n.id == node_id)
                .cloned();
            let Some(node) = remote else {
                return Ok(None);
            };
            if crate::thread::remote_node::diagnose_remote_node(&node)
                != crate::thread::remote_node::RemoteNodeVerdict::Ready
            {
                return Ok(None);
            }
            let Some(harness) = node.ready_harnesses.first().cloned() else {
                return Ok(None);
            };
            let display = if node.name.trim().is_empty() {
                node.id.clone()
            } else {
                node.name.clone()
            };
            let team = self
                .store
                .store()
                .read(|r| steve_store::bot_dispatch::selected(r, &req.ws, req.team.as_deref()))?
                .map(|t| steve_types::ProposalTeam {
                    id: t.id,
                    name: t.name,
                });
            steve_types::BotProposal {
                id: steve_store::uid("bp"),
                revision: 1,
                name: format!("{display} Bot").chars().take(40).collect(),
                role: req.title.chars().take(200).collect(),
                specialties: steve_store::bot_dispatch::specialties(
                    req.required_specialties.clone(),
                ),
                harness,
                model: None,
                node: node.id.clone().into(),
                node_name: (!node.name.trim().is_empty()).then_some(node.name),
                perm_mode: Some("ask".into()),
                supported_perm_modes: vec!["ask".into(), "plan".into()],
                team,
            }
        } else {
            return Ok(None);
        };
        let actor = req
            .actor
            .as_deref()
            .or(req.requester.as_deref())
            .unwrap_or("owner");
        let project = req.project.as_ref().and_then(|p| p.as_deref());
        self.store.store().write(|w| {
            if steve_store::bot_dispatch::proposal_by_id(w, &req.ws, &draft.id)?.is_none() {
                steve_store::bot_dispatch::save_proposal(w, &req.ws, actor, project, &draft)?;
            }
            Ok::<_, steve_store::StoreError>(())
        })?;
        Ok(Some(draft))
    }
    fn confirm_bot_proposal(
        &self,
        ws: &str,
        actor: &str,
        id: &str,
        edit: steve_types::ConfirmBotProposal,
    ) -> Result<String> {
        self.store.store().write::<_, crate::CoreError>(|w| {
            let Some(proposal) = steve_store::bot_dispatch::proposal_by_id(w, ws, id)? else {
                return Err(msg("Bot proposal not found"));
            };
            if let Some(bot) = proposal.confirmed_bot {
                return Ok(bot);
            }
            if edit.expected_revision != proposal.draft.revision {
                return Err(msg("Bot proposal revision mismatch"));
            }
            let mode = edit
                .perm_mode
                .as_deref()
                .or(proposal.draft.perm_mode.as_deref())
                .unwrap_or("ask");
            if !matches!(mode, "ask" | "plan") {
                return Err(msg("Unsupported proposal permission mode"));
            }
            let bot = self
                .store
                .store()
                .bots()
                .create(
                    ws,
                    &steve_store::NewBot {
                        name: edit.name,
                        role: Some(edit.role),
                        specialties: Some(edit.specialties),
                        harness: edit.harness,
                        model: edit.model,
                        perm_mode: Some(mode.into()),
                        ..Default::default()
                    },
                    actor,
                )?
                .ok_or_else(|| msg("created bot missing"))?;
            w.emit(steve_types::ConfigEvent::Bot {
                id: bot.id.clone().into(),
                ws: ws.into(),
            });
            steve_store::bot_admin::set_bindings(
                w,
                ws,
                &bot.id,
                &[proposal.draft.node.as_str().to_owned()],
            )?;
            if let Some(team) = &proposal.draft.team
                && let Some(mut existing) =
                    steve_store::bot_dispatch::selected(w, ws, Some(&team.id))?
            {
                existing.members.push(steve_store::bot_dispatch::Member {
                    bot: bot.id.clone(),
                    nodes: None,
                });
                steve_store::bot_admin::save(
                    w,
                    ws,
                    Some(&existing.id),
                    &existing.name,
                    &existing.members,
                )?;
            }
            steve_store::bot_dispatch::confirm(w, id, &bot.id)?;
            Ok(bot.id)
        })
    }
    fn prompt(
        &self,
        sid: &str,
        text: &str,
        via: &str,
        files: &[crate::repo::FileRef],
    ) -> Result<Prompted> {
        if let Some(why) = self.session_blocker(sid)? {
            return Err(msg(why.code()));
        }
        if let Some(err) = self.st().prompt_error.clone() {
            return Err(msg(err));
        }
        let s = self.store.session(sid)?.ok_or_else(|| msg("no session"))?;
        let mut st = self.st();
        if st.turning.contains(sid) || st.holding {
            if st.holding && !st.turning.contains(sid) && s.status == "starting" {
                self.store
                    .session_patch(sid, crate::patch![status: "idle"])?;
            }
            if self.store.queue_add_unless_waiting(sid, text, via, files)? {
                let mut ev = json!({"text": text, "via": via});
                if !files.is_empty() {
                    ev["files"] = json!(files);
                }
                self.store.event_add(sid, "queued", ev)?;
            }
            return Ok(Prompted::Queued);
        }
        st.files.push((sid.into(), files.to_vec()));
        self.run(&mut st, sid, &[(text.into(), via.into())]);
        Ok(Prompted::Sent)
    }
    fn stage_decision_prompt(
        &self,
        w: &mut steve_store::W<'_>,
        sid: &str,
        text: &str,
    ) -> Result<()> {
        if let Some(why) = steve_store::item_gate::session_blocker(w, sid)? {
            return Err(msg(why.code()));
        }
        if steve_store::node_sessions::ended(w, sid)? {
            return Err(msg("已结束的会话不能接收新消息，请使用当前会话。"));
        }
        let (err, queued, holding) = {
            let st = self.st();
            (
                st.decision_prompt_error,
                st.turning.contains(sid) || st.holding,
                st.holding && !st.turning.contains(sid),
            )
        };
        if err {
            return Err(msg("input queue refused"));
        }
        let at = steve_store::now();
        if holding {
            steve_store::node_sessions::set_status(w, sid, "idle", at)?;
        }
        steve_store::node_sessions::queue(w, &steve_store::uid("q"), sid, text, "steve", &[], at)?;
        if queued {
            w.events().add(
                sid,
                "queued",
                json!({"text": text, "via": "steve"}),
                None,
                at,
            )?;
        }
        steve_store::node_sessions::changed_event(w, sid)?;
        Ok(())
    }
    fn running(&self, sid: &str) -> Option<Running> {
        self.st().attempts.get(sid).map(|a| Running {
            session: sid.into(),
            attempt: a.clone(),
        })
    }
    fn stop(&self, turn: &Running) -> Result<Stop> {
        let _gate = self.stop_gate.read().unwrap();
        let stop = {
            let mut st = self.st();
            if std::mem::take(&mut st.follow_up_before_stop) {
                let taken = self.store.queue_take(&turn.session).unwrap();
                let msgs: Vec<_> = taken.into_iter().map(|q| (q.text, q.via)).collect();
                self.run(&mut st, &turn.session, &msgs);
            }
            let stop = if st.attempts.get(&turn.session) == Some(&turn.attempt) {
                st.cancelled.push(turn.session.clone());
                Stop::Requested
            } else {
                Stop::NotRunning
            };
            st.stops.push((turn.clone(), stop));
            stop
        };
        self.stopped.notify_waiters();
        Ok(stop)
    }
    fn stop_after_prompt(&self, turn: &Running) -> Result<Stop> {
        let stop = self.stop(turn)?;
        if stop == Stop::Requested {
            self.st().cancelled_after_prompt.push(turn.session.clone());
        }
        Ok(stop)
    }
    fn user_stop(&self, sid: &str) -> Result<Stop> {
        {
            let mut st = self.st();
            st.stopped.push(sid.into());
            if st.user_stop_error {
                return Err(msg("Node 没有回应，不知道停止是否送达"));
            }
        }
        self.cancel(sid)
    }
    fn is_busy(&self, sid: &str) -> bool {
        self.st().turning.contains(sid)
    }
    fn created_with_placement(
        &self,
        sid: &str,
        after: Option<&str>,
        _explanation: Option<&steve_types::PlacementExplanation>,
        system_context: Option<&str>,
    ) {
        if let Some(ctx) = system_context {
            self.st()
                .system_contexts
                .insert(sid.to_string(), ctx.to_string());
        }
        self.created(sid, after);
    }
    fn created(&self, sid: &str, after: Option<&str>) {
        if self.st().starts_require_commit {
            let (store, id) = (self.store.clone(), sid.to_string());
            let visible = std::thread::spawn(move || store.session(&id).unwrap().is_some())
                .join()
                .unwrap();
            assert!(
                visible,
                "Node startup must follow the session transaction's commit"
            );
        }
        let on_created = {
            let mut st = self.st();
            st.created.push((sid.into(), after.map(String::from)));
            if st.makes_worktrees && st.binds_worktrees {
                if st.binds_existing {
                    let there = self
                        .store
                        .session(sid)
                        .ok()
                        .flatten()
                        .is_some_and(|s| std::path::Path::new(&s.cwd).exists());
                    st.bound_with_dir.push(there);
                } else {
                    st.node_made.insert(sid.into());
                }
            }
            st.on_created.clone()
        };
        if let Some(cb) = on_created {
            cb(sid);
        }
    }
    fn makes_worktrees(&self) -> bool {
        self.st().makes_worktrees
    }
    fn would_make_workspace(&self, _sid: &str) -> bool {
        let st = self.st();
        st.makes_worktrees && st.binds_worktrees && !st.binds_existing
    }
    fn makes_workspace(&self, sid: &str) -> bool {
        self.st().node_made.contains(sid)
    }
    fn tidy(&self, sid: &str, keep_branch: bool) -> Result<bool> {
        let mut st = self.st();
        if !st.node_made.contains(sid) {
            return Ok(false);
        }
        st.tidies.push((sid.into(), keep_branch));
        Ok(true)
    }
    fn release(&self, sid: &str) -> Result<Released> {
        let mut st = self.st();
        st.released.push(sid.into());
        Ok(st
            .release_answers
            .get(sid)
            .cloned()
            .unwrap_or(Released::Gone))
    }
    fn answer_permission(&self, answer: crate::PermissionAnswer<'_>) -> Result<Answered> {
        let decision = answer.decision_id;
        let option = answer.option();
        let mut st = self.st();
        if st.answer_error {
            return Err(msg("store unavailable"));
        }
        st.answered
            .push((decision.into(), option.map(String::from)));
        Ok(if st.permissions.remove(decision) {
            Answered::Applied
        } else if st.pending_permissions.remove(decision) {
            Answered::Pending
        } else {
            Answered::Gone
        })
    }
    fn hold(&self, on: bool) {
        self.st().holding = on;
    }
    fn mode_state(&self, sid: &str) -> Option<crate::runtime::ModeState> {
        self.st().mode_states.get(sid).cloned()
    }

    fn is_holding(&self) -> bool {
        self.st().holding
    }
    fn running_turns(&self) -> usize {
        self.st().turning.len()
    }
    fn uncertain(&self, sid: &str) -> bool {
        self.st().uncertain.contains(sid)
    }
    fn cwd_usable(&self, _sid: &str, cwd: &str) -> bool {
        !cwd.is_empty() && !self.st().unusable_cwds.contains(cwd)
    }
    fn node_offline(&self, _sid: &str) -> Option<String> {
        self.st().node_offline.clone()
    }
    fn recovers_itself(&self, sid: &str) -> bool {
        self.st().recovers_itself.contains(sid)
    }
    fn refusal(&self, _sid: &str) -> Option<String> {
        self.st().refuse.clone()
    }
    fn flush(&self, sid: &str, lead: Option<(&str, &str)>) -> Flushed {
        let sent = self.flush_now(sid, lead);
        self.flushed.notify_one();
        sent
    }
}

impl FakeRuntime {
    fn flush_now(&self, sid: &str, lead: Option<(&str, &str)>) -> Flushed {
        if self.session_blocker(sid).unwrap().is_some() {
            return Flushed::Held;
        }
        let mut st = self.st();
        st.flush_in_runtime
            .push(tokio::runtime::Handle::try_current().is_ok());
        if st.turning.contains(sid) {
            return Flushed::Busy;
        }
        if st.holding || st.flush_stuck {
            return Flushed::Held;
        }
        let mut seen = HashSet::new();
        let mut msgs: Vec<(String, String)> = lead
            .map(|(t, v)| vec![(t.to_string(), v.to_string())])
            .unwrap_or_default();
        let taken = self.store.queue_take(sid).unwrap();
        let files: Vec<_> = taken.iter().flat_map(|q| q.files.iter().cloned()).collect();
        if !files.is_empty() {
            st.files.push((sid.into(), files));
        }
        msgs.extend(taken.into_iter().map(|q| (q.text, q.via)));
        msgs.retain(|(t, _)| seen.insert(t.clone()));
        if msgs.is_empty() {
            return Flushed::Empty;
        }
        self.run(&mut st, sid, &msgs);
        Flushed::Started(Running {
            session: sid.into(),
            attempt: st.attempts[sid].clone(),
        })
    }
}

type Script = Box<dyn Fn(&str, Tier) -> Result<String> + Send + Sync>;

/// Answers model calls from a script; records every prompt.
pub struct FakeGateway {
    pub script: Mutex<Script>,
    pub calls: Mutex<Vec<String>>,
    /// the tools of each call
    pub tools: Mutex<Vec<crate::gateway::ThinkTools>>,
    /// the image blocks of each call ([`crate::gateway::with_images`])
    pub images: Mutex<Vec<Vec<serde_json::Value>>>,
    /// how long a call whose prompt starts with the text takes (awaited, so a stop can cut it short)
    pub slow: Mutex<Option<(&'static str, Duration)>>,
    /// the model the fake harness names itself in its reports (`None`: it names none)
    pub reported: Mutex<Option<String>>,
}
impl FakeGateway {
    pub fn set(&self, f: impl Fn(&str, Tier) -> Result<String> + Send + Sync + 'static) {
        *self.script.lock().unwrap() = Box::new(f);
    }
}
#[async_trait]
impl ModelGateway for FakeGateway {
    async fn call(
        &self,
        prompt: &str,
        tier: Tier,
        _t: Duration,
        tools: &crate::gateway::ThinkTools,
    ) -> Result<crate::gateway::Printed> {
        /* read before the call is listed: a test that sees the call may change `slow` for the next */
        let slow = *self.slow.lock().unwrap();
        self.calls.lock().unwrap().push(prompt.into());
        self.tools.lock().unwrap().push(tools.clone());
        if let Some((_, d)) = slow.filter(|(head, _)| prompt.starts_with(head)) {
            tokio::time::sleep(d).await;
        }
        self.images.lock().unwrap().push(
            crate::gateway::current_images()
                .map(|i| i.to_vec())
                .unwrap_or_default(),
        );
        let text = (self.script.lock().unwrap())(prompt, tier)?;
        Ok(crate::gateway::Printed {
            text,
            model: "fake-model".into(),
            reported_model: self.reported.lock().unwrap().clone(),
            cost_usd: None,
            ..Default::default()
        })
    }
}

pub struct Kit {
    pub dir: tempfile::TempDir,
    pub core: Core,
    pub rt: Arc<FakeRuntime>,
    pub gw: Arc<FakeGateway>,
    pub events: Arc<Mutex<Vec<BusEvent>>>,
    pub release_exec: Option<Arc<TestReleaseExecutor>>,
}

impl Kit {
    pub fn new() -> Kit {
        Kit::with(|_| {})
    }
    pub fn with(f: impl FnOnce(&mut CoreConfig)) -> Kit {
        Kit::build(true, Arc::new(TestNodeHousekeeping), f)
    }
    pub fn with_housekeeping(
        housekeeping: Arc<dyn crate::workspace::NodeHousekeeping>,
        f: impl FnOnce(&mut CoreConfig),
    ) -> Kit {
        Kit::build(true, housekeeping, f)
    }
    pub fn without_release_executor() -> Kit {
        Kit::build(false, Arc::new(TestNodeHousekeeping), |_| {})
    }
    fn build(
        wire_release_executor: bool,
        housekeeping: Arc<dyn crate::workspace::NodeHousekeeping>,
        f: impl FnOnce(&mut CoreConfig),
    ) -> Kit {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = CoreConfig::for_home(dir.path());
        /* the boot resume runs when a test says so (`core.fire_resume()`), not on a clock */
        cfg.resume_delay = Duration::from_secs(3600);
        /* a stopped agent reaches the card at once unless a test lets Steve continue it (`takeover`) */
        cfg.takeover_continues = 0;
        cfg.gh = "/nonexistent/gh".into();
        /* the machine's free space decides nothing unless a test sets thresholds (`workspace`) */
        cfg.disk = crate::workspace::DiskPolicy {
            floor: 0,
            low: 0,
            idle_ms: i64::MAX,
            alert_bytes: Some(0),
            item_warn_bytes: u64::MAX,
        };
        f(&mut cfg);
        for d in [&cfg.worktrees, &cfg.scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::create_dir_all(dir.path().join("data")).unwrap();
        let events = Arc::new(Mutex::new(vec![]));
        let ev = events.clone();
        let raw = steve_store::Store::open(
            dir.path().join("data/steve.sqlite3"),
            steve_store::FnPublisher(move |e| ev.lock().unwrap().push(e)),
        )
        .unwrap();
        let store = Store::new(raw);
        let rt = Arc::new(FakeRuntime {
            store: store.clone(),
            s: Mutex::new(FakeState::default()),
            flushed: tokio::sync::Notify::new(),
            stopped: tokio::sync::Notify::new(),
            stop_gate: RwLock::new(()),
        });
        let gw = Arc::new(FakeGateway {
            script: Mutex::new(Box::new(|_, _| Err(msg("no model in tests")))),
            calls: Mutex::new(vec![]),
            tools: Mutex::new(vec![]),
            images: Mutex::new(vec![]),
            slow: Mutex::new(None),
            reported: Mutex::new(Some("fake-model".into())),
        });
        let core = Core::new(store, rt.clone(), gw.clone(), cfg);
        core.set_housekeeping(housekeeping);
        let release_exec = wire_release_executor.then(|| {
            let exec = TestReleaseExecutor::new(dir.path());
            core.set_release_executor(exec.clone());
            exec
        });
        core.seed().unwrap();
        /* the second Bot the tests give work to: an installation has it only beside Steve's own source */
        core.store()
            .bot_seed(
                "dev",
                false,
                crate::orchestrator::dev_bot(None),
                crate::repo::WS,
            )
            .unwrap();
        Kit {
            dir,
            core,
            rt,
            gw,
            events,
            release_exec,
        }
    }
    pub fn release_requests(&self) -> Vec<crate::ReleaseExecRequest> {
        self.release_exec
            .as_ref()
            .map(|e| e.requests())
            .unwrap_or_default()
    }
    pub fn db(&self) -> &Store {
        self.core.store()
    }
    /// A Hub restart: a new core on the same SQLite file opened afresh (nothing kept in memory),
    /// with the same runtime, gateway and settings.
    pub fn reopened(&self) -> Core {
        let raw = steve_store::Store::open(
            self.dir.path().join("data/steve.sqlite3"),
            steve_store::NoPublisher,
        )
        .unwrap();
        let core = Core::new(
            Store::new(raw),
            self.rt.clone(),
            self.gw.clone(),
            self.core.config().clone(),
        );
        core.set_housekeeping(Arc::new(TestNodeHousekeeping));
        core
    }
    /// Wires a real `LocalNode`-backed [`crate::node_git::NodeGit`] rooted at `self.home()`,
    /// serving any item whose `cwd` lies under `self.home()`.
    pub fn wire_node_git(&self) -> Arc<TestNodeGit> {
        let port = TestNodeGit::new(self.home(), self.core.store().clone());
        self.core.set_node_git(port.clone());
        port
    }
    /// One outbox pass with Work's consumers (`work.tidy`), as the Hub's dispatcher does after a commit.
    pub fn pump_outbox(&self) -> steve_store::outbox::Pumped {
        self.pump_outbox_at(steve_store::now())
    }
    /// [`Self::pump_outbox`] at `now` (past a back-off).
    pub fn pump_outbox_at(&self, now: i64) -> steve_store::outbox::Pumped {
        let s = self.core.store().store();
        let d = steve_store::outbox::Dispatcher::new(self.core.outbox_consumers());
        d.register(s).unwrap();
        d.pump(s, now).unwrap()
    }
    pub fn home(&self) -> &std::path::Path {
        self.dir.path()
    }
    /// Deliveries wait for your acceptance (the default before 2026-11-09), for tests of that path.
    pub fn manual_acceptance(&self) {
        self.db()
            .settings_set(
                crate::repo::WS,
                &serde_json::json!({"accDefault": "manual"})
                    .as_object()
                    .unwrap()
                    .clone(),
                "me",
            )
            .unwrap();
    }

    pub fn open_kinds(&self, item: &str) -> Vec<String> {
        self.db()
            .decisions_of_item(item)
            .unwrap()
            .into_iter()
            .filter(|d| d.status == steve_types::DecisionStatus::Open)
            .map(|d| d.kind)
            .collect()
    }
    /// An uploaded attachment of the default workspace (row + blob).
    pub fn file(&self, name: &str, mime: &str, bytes: &[u8]) -> crate::repo::FileRef {
        let f = crate::repo::FileRow {
            id: crate::util::uid("fil"),
            workspace_id: crate::repo::WS.into(),
            sha256: crate::util::sha(&String::from_utf8_lossy(bytes)),
            name: name.into(),
            mime: mime.into(),
            size: bytes.len() as i64,
            created_by: "me".into(),
            created: crate::util::now(),
        };
        let p = crate::attachments::blob_path(&self.core.config().data_dir, &f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, bytes).unwrap();
        self.db().file_create(&f).unwrap();
        f.file_ref()
    }
    pub fn timeline_texts(&self, item: &str) -> Vec<String> {
        self.db()
            .timeline(item)
            .unwrap()
            .into_iter()
            .map(|t| t.text)
            .collect()
    }
}

/// One step of a scripted research run.
#[derive(Clone)]
pub enum Step {
    /// the answer grows by this much
    Text(&'static str),
    /// a tool call finished
    Tool(&'static str, &'static str),
    /// a tool call of this category began (name, kind, brief)
    Running(&'static str, &'static str, &'static str),
    ToolFailure(&'static str, &'static str, &'static str),
    /// the executor stops the run with this outcome
    End(crate::thread::RunEnd),
    /// pause (lets drafts go out, lets a test act while it runs)
    Sleep(u64),
    /// wait until the test opens the gate (or the run is stopped)
    Gate,
}

/// A research executor that plays a script.
pub struct FakeResearch {
    pub script: Mutex<Vec<Step>>,
    pub offers: Mutex<Vec<crate::gateway::Offer>>,
    pub gate: tokio::sync::Semaphore,
    /// every request it got
    pub seen: Mutex<Vec<crate::thread::ResearchRequest>>,
}

impl FakeResearch {
    pub fn new(script: Vec<Step>) -> Arc<FakeResearch> {
        Arc::new(FakeResearch {
            script: Mutex::new(script),
            offers: Mutex::new(vec![]),
            gate: tokio::sync::Semaphore::new(0),
            seen: Mutex::new(vec![]),
        })
    }
    pub fn open(&self, n: usize) {
        self.gate.add_permits(n);
    }
}

#[async_trait]
impl crate::thread::Researcher for FakeResearch {
    async fn research(
        &self,
        req: crate::thread::ResearchRequest,
        sink: &dyn crate::thread::ResearchSink,
    ) -> crate::thread::ResearchOutcome {
        use std::sync::atomic::Ordering;
        self.seen.lock().unwrap().push(req.clone());
        let script = self.script.lock().unwrap().clone();
        let mut text = String::new();
        let mut end = crate::thread::RunEnd::Done;
        for s in script {
            if req.stop.load(Ordering::SeqCst) {
                end = crate::thread::RunEnd::Stopped;
                break;
            }
            match s {
                Step::Text(t) => {
                    text.push_str(t);
                    sink.text(&text);
                }
                Step::Tool(name, brief) => sink.tool(&crate::thread::ToolSeen {
                    call: None,
                    name: name.into(),
                    kind: String::new(),
                    brief: brief.into(),
                    ok: true,
                    error: None,
                    ms: 3,
                    description: String::new(),
                    step_started_at: None,
                    excerpt: None,
                }),
                Step::Running(name, kind, brief) => {
                    sink.tool_running(&crate::thread::ToolRunningSeen {
                        call: None,
                        name,
                        kind,
                        brief,
                        description: "",
                        step_started_at: crate::util::now(),
                    })
                }
                Step::ToolFailure(name, brief, error) => sink.tool(&crate::thread::ToolSeen {
                    call: None,
                    name: name.into(),
                    kind: String::new(),
                    brief: brief.into(),
                    ok: false,
                    error: Some(error.into()),
                    ms: 1,
                    description: String::new(),
                    step_started_at: None,
                    excerpt: None,
                }),
                Step::End(reason) => {
                    end = reason;
                    break;
                }
                Step::Sleep(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                Step::Gate => loop {
                    if req.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(p) = self.gate.try_acquire() {
                        p.forget();
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                },
            }
        }
        if req.stop.load(Ordering::SeqCst) {
            end = crate::thread::RunEnd::Stopped;
        }
        crate::thread::ResearchOutcome {
            text,
            offers: self.offers.lock().unwrap().clone(),
            end,
            model: Some("fake-research".into()),
            session: Some("cs_1".into()),
            turns: 2,
            ..Default::default()
        }
    }
}

/* release steps run through the Node executor; shut the test LocalNode down before the temp dir
 * is removed so no script process group outlives the test */
impl Drop for Kit {
    fn drop(&mut self) {
        if let Some(exec) = &self.release_exec {
            exec.shutdown();
        }
    }
}

struct TestReleaseNode {
    rt: tokio::runtime::Runtime,
    node: steve_node::LocalNode,
    secrets: Arc<TestDrainSecrets>,
    _home: tempfile::TempDir,
}

#[derive(Default)]
struct TestDrainSecrets(Mutex<HashMap<(String, String), Vec<u8>>>);

#[async_trait]
impl steve_node_api::HubSecrets for TestDrainSecrets {
    async fn take(
        &self,
        operation: steve_node_api::OperationId,
        id: String,
    ) -> steve_node_api::ApiResult<steve_node_api::SecretBytes> {
        let val = self
            .0
            .lock()
            .unwrap()
            .remove(&(operation.to_string(), id))
            .ok_or_else(|| {
                steve_node_api::Error::new(steve_node_api::Code::NotFound, "missing test secret")
            })?;
        Ok(steve_node_api::SecretBytes::new(val))
    }
}

/// Test [`crate::ReleaseExecutor`] backed by a lazily initialized `steve_node::LocalNode`
/// rooted at the test kit's home directory.
pub struct TestReleaseExecutor {
    root: std::path::PathBuf,
    inner: Mutex<Option<TestReleaseNode>>,
    requests: Mutex<Vec<crate::ReleaseExecRequest>>,
}

impl TestReleaseExecutor {
    pub fn new(root: &std::path::Path) -> Arc<Self> {
        Arc::new(Self {
            root: root.to_path_buf(),
            inner: Mutex::new(None),
            requests: Mutex::new(vec![]),
        })
    }

    pub fn requests(&self) -> Vec<crate::ReleaseExecRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn node_and_rt(
        &self,
    ) -> (
        steve_node::LocalNode,
        Arc<TestDrainSecrets>,
        tokio::runtime::Handle,
    ) {
        use steve_node_api::*;
        let mut guard = self.inner.lock().unwrap();
        if let Some(inner) = guard.as_ref() {
            return (
                inner.node.clone(),
                inner.secrets.clone(),
                inner.rt.handle().clone(),
            );
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let home = tempfile::tempdir().unwrap();
        let cfg = steve_node::NodeConfig {
            ceiling: steve_node::PolicyCeiling::unlimited(),
            node: NodeId::new("local").unwrap(),
            home: home.path().join("node"),
            acp: steve_acp::AcpConfig {
                declared: Default::default(),
                adapters: HashMap::new(),
                node: "node".into(),
                claude_executable: "/usr/bin/false".into(),
                claude_config_dir: None,
                steve_home: home.path().join("steve"),
                codex_home: home.path().join("codex"),
                user_home: home.path().into(),
                version: "test".into(),
            },
            roots: vec![steve_node::Root {
                id: RootId::new("home").unwrap(),
                path: self.root.clone(),
                display: "~".into(),
                access: RootAccess::ReadWrite,
                category: None,
            }],
            capacity: Capacity {
                sessions: 0,
                jobs: 0,
                execs: 4,
            },
            storage: steve_node::Storage::default(),
        };
        let secrets = Arc::new(TestDrainSecrets::default());
        let node = {
            let _in = rt.enter();
            let node = steve_node::LocalNode::open(cfg).unwrap();
            node.connect_secrets(secrets.clone());
            node
        };
        let out = (node.clone(), secrets.clone(), rt.handle().clone());
        *guard = Some(TestReleaseNode {
            rt,
            node,
            secrets,
            _home: home,
        });
        out
    }

    pub fn shutdown(&self) {
        let Some(inner) = self.inner.lock().unwrap().take() else {
            return;
        };
        let stop = move || {
            inner.rt.block_on(inner.node.shutdown());
            drop(inner);
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            let _ = std::thread::spawn(stop).join();
        } else {
            stop();
        }
    }
}

#[async_trait]
impl crate::ReleaseExecutor for TestReleaseExecutor {
    async fn run(&self, req: crate::ReleaseExecRequest) -> crate::ReleaseExecOutcome {
        use steve_node_api::*;
        self.requests.lock().unwrap().push(req.clone());
        let rel = match std::path::Path::new(&req.project_path).strip_prefix(&self.root) {
            Ok(p) => p.to_string_lossy().to_string(),
            Err(_) => {
                return crate::ReleaseExecOutcome::NotStarted {
                    reason: format!("project path outside test root: {}", req.project_path),
                };
            }
        };
        let (node, secrets, rt) = self.node_and_rt();
        rt.spawn(async move {
            let now = crate::util::now();
            let uid = crate::util::uid("relw");
            let prep = Command {
                id: OperationId::new(format!("prep-{uid}")).unwrap(),
                issued_at: Timestamp(now),
                accept_before: Timestamp(now + 60_000),
                grant: GrantId::new("hub").unwrap(),
                body: Prepare {
                    resource: format!("release:{}:{}", req.project_id, uid),
                    kind: PrepareKind::Existing {
                        dir: RootPath {
                            root: RootId::new("home").unwrap(),
                            rel: RelPath::new(rel).unwrap(),
                        },
                    },
                },
            };
            let prep_res = match node.prepare_workspace(prep).await {
                Ok(r) => r,
                Err(e) => {
                    return crate::ReleaseExecOutcome::NotStarted {
                        reason: e.safe_detail,
                    };
                }
            };
            let workspace = loop {
                let rec = match node.operation(prep_res.operation.clone()).await {
                    Ok(r) => r,
                    Err(e) => {
                        return crate::ReleaseExecOutcome::NotStarted {
                            reason: e.safe_detail,
                        };
                    }
                };
                match rec.state {
                    Observed::Finished {
                        result: Some(OperationResult::Workspace(v)),
                        ..
                    } => break v.workspace,
                    Observed::Finished { error: Some(e), .. } => {
                        return crate::ReleaseExecOutcome::NotStarted {
                            reason: e.safe_detail,
                        };
                    }
                    Observed::Finished { .. } | Observed::Unknown { .. } => {
                        return crate::ReleaseExecOutcome::NotStarted {
                            reason: format!("prepare failed: {:?}", rec.state),
                        };
                    }
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            };
            let now = crate::util::now();
            let deadline = now + req.timeout.as_millis() as i64;
            let op_id = OperationId::new(format!("rel-{}", req.operation_id)).unwrap();
            let secret_refs = if !req.drain_token.is_empty() {
                secrets.0.lock().unwrap().insert(
                    (op_id.to_string(), "steve_drain_token".into()),
                    req.drain_token.into_bytes(),
                );
                vec![SecretRef {
                    id: "steve_drain_token".into(),
                    how: SecretDelivery::Env {
                        name: "STEVE_DRAIN_TOKEN".into(),
                    },
                }]
            } else {
                vec![]
            };
            let exec_cmd = Command {
                id: op_id,
                issued_at: Timestamp(now),
                accept_before: Timestamp(deadline.max(now + 60_000)),
                grant: GrantId::new("hub").unwrap(),
                body: ExecSpec {
                    workspace,
                    command: req.command,
                    cwd: None,
                    policy: req.policy,
                    limits: Limits {
                        deadline: Timestamp(deadline),
                        offline_until: Timestamp(deadline),
                        max_output_bytes: req.max_output_bytes,
                        max_tokens: None,
                        max_cost: None,
                    },
                    env: req.env,
                    secrets: secret_refs,
                    unsandboxed: true,
                    env_mode: ExecEnvMode::Minimal,
                },
            };
            let exec_res = match node.exec(exec_cmd).await {
                Ok(r) => r,
                Err(e) => {
                    return crate::ReleaseExecOutcome::NotStarted {
                        reason: e.safe_detail,
                    };
                }
            };
            loop {
                let rec = match node.operation(exec_res.operation.clone()).await {
                    Ok(r) => r,
                    Err(e) => {
                        return crate::ReleaseExecOutcome::Unknown {
                            reason: e.safe_detail,
                        };
                    }
                };
                match rec.state {
                    Observed::Finished {
                        outcome: Outcome::TimedOut,
                        result: Some(OperationResult::Exec(r)),
                        ..
                    } => {
                        return crate::ReleaseExecOutcome::TimedOut {
                            stdout: r.stdout,
                            stderr: r.stderr,
                            truncated: r.truncated,
                        };
                    }
                    Observed::Finished {
                        outcome: Outcome::TimedOut,
                        ..
                    } => {
                        return crate::ReleaseExecOutcome::TimedOut {
                            stdout: String::new(),
                            stderr: String::new(),
                            truncated: false,
                        };
                    }
                    Observed::Finished {
                        outcome: Outcome::Interrupted,
                        ..
                    } => {
                        return crate::ReleaseExecOutcome::Unknown {
                            reason: "node shutting down".into(),
                        };
                    }
                    Observed::Finished {
                        result: Some(OperationResult::Exec(r)),
                        ..
                    } => {
                        return crate::ReleaseExecOutcome::Exited {
                            code: r.exit_code,
                            stdout: r.stdout,
                            stderr: r.stderr,
                            truncated: r.truncated,
                        };
                    }
                    Observed::Finished { error: Some(e), .. } => {
                        return crate::ReleaseExecOutcome::NotStarted {
                            reason: e.safe_detail,
                        };
                    }
                    Observed::Finished { .. } => {
                        return crate::ReleaseExecOutcome::Unknown {
                            reason: "unexpected empty exec result".into(),
                        };
                    }
                    Observed::Unknown { reason, .. } => {
                        return crate::ReleaseExecOutcome::Unknown { reason };
                    }
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .unwrap_or_else(|e| crate::ReleaseExecOutcome::Unknown {
            reason: e.to_string(),
        })
    }
}

/// Records model selection at the gateway boundary without launching an adapter.
#[derive(Clone)]
pub struct ModelScript {
    reply: Arc<Mutex<String>>,
    runs: Arc<Mutex<Vec<serde_json::Value>>>,
    pub absent: Option<String>,
}

impl ModelScript {
    pub fn new(reply: &str) -> Self {
        Self {
            reply: Arc::new(Mutex::new(reply.into())),
            runs: Default::default(),
            absent: None,
        }
    }

    pub fn set_reply(&self, reply: String) {
        *self.reply.lock().unwrap() = reply;
    }

    pub fn runs(&self) -> Vec<serde_json::Value> {
        std::mem::take(&mut *self.runs.lock().unwrap())
    }
}

#[async_trait::async_trait]
impl crate::OneModel for ModelScript {
    async fn once(
        &self,
        call: &crate::gateway::OneCall<'_>,
        model: &str,
        effort: Option<steve_types::ReasoningEffort>,
        on_text: Option<crate::gateway::OnText<'_>>,
    ) -> crate::gateway::Tried {
        use crate::gateway::Tried;
        if self.absent.as_deref() == Some(call.harness) {
            return Tried::failed(crate::error::msg(format!("{} unavailable", call.harness)));
        }
        self.runs.lock().unwrap().push(serde_json::json!({
            "harness": call.harness,
            "model": (!model.is_empty()).then_some(model),
            "effort": effort.map(|e| e.as_str()),
            "prompt": call.prompt,
            "images": call.images.iter().map(steve_acp::oneshot::image_block).collect::<Vec<_>>(),
        }));
        if matches!(model, "broken" | "busy") {
            return Tried::failed(crate::error::msg("model unavailable"));
        }
        let text = self.reply.lock().unwrap().clone();
        if let Some(on_text) = on_text {
            on_text(&text);
        }
        Tried {
            reply: Ok((text, Some(0.000829045))),
            usage: vec![steve_store::ModelUsage {
                model: model.into(),
                tokens: steve_store::Tokens {
                    input: Some(2),
                    output: Some(4),
                    cache_read: Some(11_097),
                    cache_write: Some(5_727),
                    reasoning: None,
                },
                cost_reported: Some(0.000829045),
                detail: json!({"scope": "main"}),
            }],
            reported_model: (!model.is_empty()).then(|| model.to_string()),
        }
    }
}

/// Test [`crate::workspace::NodeHousekeeping`] adapter delegating directly to
/// `steve_node::housekeeping` under an isolated confined [`HousekeepingContext`].
pub struct TestNodeHousekeeping;

fn test_housekeeping_ctx() -> &'static steve_node::housekeeping::HousekeepingContext {
    static CTX: std::sync::OnceLock<(
        tempfile::TempDir,
        steve_node::housekeeping::HousekeepingContext,
    )> = std::sync::OnceLock::new();
    &CTX.get_or_init(|| {
        let td = tempfile::tempdir().expect("tempdir for TestNodeHousekeeping");
        let steve_home = td.path().join("steve");
        let node_home = steve_home.join("data/node");
        let ctx = steve_node::housekeeping::HousekeepingContext::open(steve_home, node_home, None)
            .expect("open HousekeepingContext");
        (td, ctx)
    })
    .1
}

#[async_trait]
impl crate::workspace::NodeHousekeeping for TestNodeHousekeeping {
    async fn disk_inspect(
        &self,
        req: steve_node_api::DiskInspectRequest,
    ) -> steve_node_api::ApiResult<steve_node_api::DiskInspectResponse> {
        tokio::task::spawn_blocking(move || {
            let ctx = test_housekeeping_ctx();
            steve_node::housekeeping::disk_inspect_in(&req, ctx.host_git_context())
        })
        .await
        .map_err(|e| steve_node_api::Error::new(steve_node_api::Code::Internal, e.to_string()))
    }

    async fn disk_reclaim(
        &self,
        req: steve_node_api::DiskReclaimRequest,
    ) -> steve_node_api::ApiResult<steve_node_api::DiskReclaimResponse> {
        tokio::task::spawn_blocking(move || {
            let ctx = test_housekeeping_ctx();
            steve_node::housekeeping::disk_reclaim_in(&req, ctx.host_git_context())
        })
        .await
        .map_err(|e| steve_node_api::Error::new(steve_node_api::Code::Internal, e.to_string()))
    }
}

/// Test [`crate::node_git::NodeGit`] adapter backed by a real `steve_node::LocalNode` rooted at a
/// test kit's home directory.
pub struct TestNodeGit {
    rt: tokio::runtime::Runtime,
    node: steve_node::LocalNode,
    _home: tempfile::TempDir,
    root: std::path::PathBuf,
    store: crate::repo::Db,
    workspaces: Mutex<HashMap<(String, String), steve_node_api::WorkspaceRef>>,
}

impl TestNodeGit {
    pub fn new(root: &std::path::Path, store: crate::repo::Db) -> Arc<Self> {
        use steve_node_api::*;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = root.to_path_buf();
        let cfg = steve_node::NodeConfig {
            ceiling: steve_node::PolicyCeiling::unlimited(),
            node: NodeId::new("local").unwrap(),
            home: home.path().join("node"),
            acp: steve_acp::AcpConfig {
                declared: Default::default(),
                adapters: HashMap::new(),
                node: "node".into(),
                claude_executable: "claude".into(),
                claude_config_dir: None,
                steve_home: home.path().join("steve"),
                codex_home: home.path().join("codex"),
                user_home: home.path().into(),
                version: "test".into(),
            },
            roots: vec![steve_node::Root {
                id: RootId::new("home").unwrap(),
                path: root.clone(),
                display: "~".into(),
                access: RootAccess::ReadWrite,
                category: None,
            }],
            capacity: Capacity {
                sessions: 0,
                jobs: 0,
                execs: 0,
            },
            storage: steve_node::Storage::default(),
        };
        let node = {
            let _in = rt.enter();
            steve_node::LocalNode::open(cfg).unwrap()
        };
        Arc::new(Self {
            rt,
            node,
            _home: home,
            root,
            store,
            workspaces: Default::default(),
        })
    }

    async fn workspace_for_dir(
        &self,
        scope: &str,
        dir: &str,
    ) -> steve_node_api::ApiResult<steve_node_api::WorkspaceRef> {
        use steve_node_api::*;
        if !std::path::Path::new(dir).exists() {
            return Err(Error::new(Code::NotFound, "workspace directory absent"));
        }
        let key = (scope.to_string(), dir.to_string());
        if let Some(w) = self.workspaces.lock().unwrap().get(&key) {
            return Ok(w.clone());
        }
        let rel = std::path::Path::new(dir)
            .strip_prefix(&self.root)
            .map_err(|_| Error::new(Code::Forbidden, "outside root"))?
            .to_string_lossy()
            .to_string();
        let now = crate::util::now();
        let uid = crate::util::uid("w");
        let cmd = Command {
            id: OperationId::new(format!("prep-{uid}")).unwrap(),
            issued_at: Timestamp(now),
            accept_before: Timestamp(now + 60_000),
            grant: GrantId::new("grant").unwrap(),
            body: Prepare {
                resource: format!("{scope}:{uid}"),
                kind: PrepareKind::Existing {
                    dir: RootPath {
                        root: RootId::new("home").unwrap(),
                        rel: RelPath::new(rel).unwrap(),
                    },
                },
            },
        };
        let node = self.node.clone();
        let r = self
            .rt
            .spawn(async move { node.prepare_workspace(cmd).await })
            .await
            .unwrap()?;
        let op = r.operation;
        let node = self.node.clone();
        let ws = self
            .rt
            .spawn(async move {
                loop {
                    let rec = node.operation(op.clone()).await?;
                    match rec.state {
                        Observed::Finished {
                            result: Some(OperationResult::Workspace(v)),
                            ..
                        } => return Ok(v.workspace),
                        Observed::Finished { error: Some(e), .. } => return Err(e),
                        Observed::Finished { .. } | Observed::Unknown { .. } => {
                            return Err(Error::new(
                                Code::Internal,
                                format!("prepare_workspace ended unexpectedly: {:?}", rec.state),
                            ));
                        }
                        _ => tokio::time::sleep(Duration::from_millis(10)).await,
                    }
                }
            })
            .await
            .unwrap()?;
        self.workspaces.lock().unwrap().insert(key, ws.clone());
        Ok(ws)
    }

    async fn workspace(
        &self,
        item: &str,
    ) -> steve_node_api::ApiResult<steve_node_api::WorkspaceRef> {
        use steve_node_api::*;
        let cwd = self
            .store
            .item(item)
            .ok()
            .flatten()
            .and_then(|i| i.cwd)
            .ok_or_else(|| Error::new(Code::Invalid, "no cwd"))?;
        self.workspace_for_dir(&format!("item:{item}"), &cwd).await
    }

    async fn project_workspace(
        &self,
        project_id: &str,
    ) -> steve_node_api::ApiResult<steve_node_api::WorkspaceRef> {
        use steve_node_api::*;
        let path = self
            .store
            .project(Some(project_id))
            .ok()
            .flatten()
            .map(|p| p.path)
            .ok_or_else(|| Error::new(Code::NotFound, "no project"))?;
        self.workspace_for_dir(&format!("project:{project_id}"), &path)
            .await
    }

    /// Computes a Node git fingerprint for any directory under `self.root`.
    pub fn fingerprint_dir(&self, dir: &std::path::Path) -> Option<String> {
        use steve_node_api::*;
        let rel = dir
            .strip_prefix(&self.root)
            .ok()?
            .to_string_lossy()
            .to_string();
        let key = format!("fp-{}", crate::util::uid("t"));
        let now = crate::util::now();
        let cmd = Command {
            id: OperationId::new(format!("prep-{key}")).unwrap(),
            issued_at: Timestamp(now),
            accept_before: Timestamp(now + 60_000),
            grant: GrantId::new("grant").unwrap(),
            body: Prepare {
                resource: format!("dir:{key}"),
                kind: PrepareKind::Existing {
                    dir: RootPath {
                        root: RootId::new("home").unwrap(),
                        rel: RelPath::new(rel).unwrap(),
                    },
                },
            },
        };
        let node = self.node.clone();
        self.rt.block_on(async move {
            let r = node.prepare_workspace(cmd).await.ok()?;
            let ws = loop {
                let rec = node.operation(r.operation.clone()).await.ok()?;
                match rec.state {
                    Observed::Finished {
                        result: Some(OperationResult::Workspace(v)),
                        ..
                    } => break v.workspace,
                    Observed::Finished { .. } | Observed::Unknown { .. } => return None,
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            };
            let facts = node
                .git_facts(GitQuery {
                    workspace: ws,
                    refs: vec![],
                    ranges: vec![],
                    fetch: false,
                    reads: vec![GitRead::Fingerprint],
                    heads_only: false,
                })
                .await
                .ok()?;
            match facts.reads.into_iter().next().map(|r| r.answer) {
                Some(GitAnswer::Fingerprint {
                    tree,
                    own: Some(own),
                }) => Some(format!("{}:{tree}:{}:{}", facts.head, own.base, own.patch)),
                Some(GitAnswer::Fingerprint { tree, own: None }) => {
                    Some(format!("{}:{tree}", facts.head))
                }
                _ => None,
            }
        })
    }
}

#[async_trait]
impl crate::node_git::NodeGit for TestNodeGit {
    fn on_node(&self, item: &str) -> bool {
        self.store
            .item(item)
            .ok()
            .flatten()
            .and_then(|i| i.cwd)
            .is_some_and(|cwd| std::path::Path::new(&cwd).starts_with(&self.root))
    }

    async fn facts(
        &self,
        item: &str,
        q: crate::node_git::Ask,
    ) -> steve_node_api::ApiResult<steve_node_api::GitFacts> {
        use steve_node_api::*;
        let w = self.workspace(item).await?;
        let node = self.node.clone();
        self.rt
            .spawn(async move {
                node.git_facts(GitQuery {
                    workspace: w,
                    refs: q.refs,
                    ranges: q.ranges,
                    fetch: q.fetch,
                    reads: q.reads,
                    heads_only: q.heads_only,
                })
                .await
            })
            .await
            .unwrap()
    }

    async fn project_facts(
        &self,
        project_id: &str,
        q: crate::node_git::Ask,
    ) -> steve_node_api::ApiResult<steve_node_api::GitFacts> {
        use steve_node_api::*;
        let w = self.project_workspace(project_id).await?;
        let node = self.node.clone();
        self.rt
            .spawn(async move {
                node.git_facts(GitQuery {
                    workspace: w,
                    refs: q.refs,
                    ranges: q.ranges,
                    fetch: q.fetch,
                    reads: q.reads,
                    heads_only: q.heads_only,
                })
                .await
            })
            .await
            .unwrap()
    }

    async fn apply(
        &self,
        item: &str,
        operation: &str,
        _subject: &str,
        on: &steve_node_api::GitFacts,
        action: steve_node_api::GitAction,
    ) -> crate::node_git::Applied {
        use steve_node_api::*;
        let w = match self.workspace(item).await {
            Ok(w) => w,
            Err(e) => return crate::node_git::Applied::Failed(e),
        };
        let now = crate::util::now();
        let cmd = Command {
            id: OperationId::new(operation).unwrap(),
            issued_at: Timestamp(now),
            accept_before: Timestamp(now + 60_000),
            grant: GrantId::new("grant").unwrap(),
            body: GitApply {
                workspace: w,
                expected: on.revision.clone(),
                expected_head: on.head.clone(),
                action,
            },
        };
        let node = self.node.clone();
        self.rt
            .spawn(async move {
                let r = match node.git_apply(cmd).await {
                    Ok(r) => r,
                    Err(e) => return crate::node_git::Applied::Failed(e),
                };
                loop {
                    let rec = node.operation(r.operation.clone()).await.unwrap();
                    match rec.state {
                        Observed::Finished {
                            result: Some(OperationResult::Git(f)),
                            ..
                        } => return crate::node_git::Applied::Done(f),
                        Observed::Finished { error: Some(e), .. } => {
                            return crate::node_git::Applied::Failed(e);
                        }
                        Observed::Finished { .. } | Observed::Unknown { .. } => {
                            return crate::node_git::Applied::Unknown(format!("{:?}", rec.state));
                        }
                        _ => tokio::time::sleep(Duration::from_millis(10)).await,
                    }
                }
            })
            .await
            .unwrap()
    }
}
