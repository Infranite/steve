//! State-machine tests with a fake runtime and a temp database. `lifecycle`, `inbox`, `supersede` and
//! `restart` port hub/test/*.test.ts case by case; the others cover the rest of the orchestrator.

mod changes;
mod conversations;
mod coordinator;
mod cycle;
mod dependencies;
mod flows;
mod holds;
mod i18n;
mod inbox;
mod item_delivery;
mod kinds;
mod lifecycle;
mod models;
mod module_undo;
mod modules;
mod new_cycle;
mod node_git;
mod onboard;
mod outbox;
mod parent_closure;
mod queued;
mod refused;
mod release_cleanup;
mod release_outcome;
mod restart;
mod routing;
mod stall;
mod stats_marks;
mod supersede;
mod takeover;
mod thread;
mod turn_receipts;
mod work_state;
mod workspace;
mod worktrees;

use crate::repo::{NewDecision, NewItem, NewSession, Release, WS};
use crate::testkit::Kit;

/// A fake release script: waits for `$STEVE_HOME/go`, then runs `then`. It gives up (exit 1) when its
/// `STEVE_HOME` is gone or after about 30 s, so one a test leaves behind can't poll forever.
pub fn fake_release_script(then: &str) -> String {
    format!(
        "n=0\nwhile [ ! -f \"$STEVE_HOME/go\" ]; do\n  [ -d \"$STEVE_HOME\" ] || exit 1\n  n=$((n+1)); [ $n -ge 600 ] && exit 1\n  sleep 0.05\ndone\n{then}"
    )
}

/// An item in 交付与验收 with an idle session and an open accept decision (lifecycle.test.ts `delivered`).
pub struct Delivered {
    pub id: String,
    pub session: String,
    pub decision: String,
}

fn finish_owner(core: &crate::Core, id: &str) -> crate::Result<crate::repo::Item> {
    let item = core.tx().item(id)?;
    core.lifecycle_command(
        id,
        "finish",
        item.cycle,
        item.cas_revision,
        None,
        None,
        None,
        "me",
    )
}

impl Kit {
    pub fn project_with_release(&self) -> String {
        let script = self.home().join("release.sh");
        let rel = Release {
            kind: "script".into(),
            cmd: script.to_string_lossy().into(),
        };
        match self
            .db()
            .project_by_path(WS, &self.home().to_string_lossy())
            .unwrap()
        {
            Some(p) => p.id,
            None => {
                self.db()
                    .project_create(
                        WS,
                        "P",
                        "",
                        &self.home().to_string_lossy(),
                        "dir",
                        false,
                        Some("dev"),
                        Some(&rel),
                    )
                    .unwrap()
                    .id
            }
        }
    }

    pub fn task_tags(&self, ws: &str) -> Vec<String> {
        vec![
            self.db()
                .kinds(ws)
                .unwrap()
                .into_iter()
                .find(|tag| tag.name == "feat")
                .expect("fixture feat category")
                .id,
        ]
    }

    pub fn item(&self, status: &str, _stage: &str, project: Option<&str>) -> String {
        let id = self
            .db()
            .item_create(
                WS,
                &NewItem {
                    title: "t".into(),
                    goal: "g".into(),
                    bot_id: "dev".into(),
                    project_id: project.map(String::from),
                    kind: None,
                    phase: Some(match status {
                        "pause" => steve_types::ItemPhase::Paused,
                        "prop" | "propose" => steve_types::ItemPhase::Ready,
                        _ => steve_types::ItemPhase::Active,
                    }),
                    source: None,
                    parent: None,
                    tags: self.task_tags(WS),
                    requested_by: Some("me".into()),
                    title_fallback: false,
                    origin: steve_types::ItemOrigin::Requested {
                        by: steve_types::RequestedBy::Member { id: "me".into() },
                    },
                },
            )
            .unwrap()
            .id;
        // an item made already finished is closed, as migration 027 records old ones
        let outcome = match status {
            "done" => Some("completed"),
            "drop" => Some("cancelled"),
            _ => None,
        };
        if let Some(o) = outcome {
            steve_store::core_fixture::item(
                self.db().store(),
                &id,
                steve_store::core_fixture::ItemState::ClosedAtUpdate { outcome: o },
            );
        }
        id
    }

    pub fn session(&self, item: &str, status: &str) -> String {
        let s = self
            .db()
            .session_create(&NewSession {
                workspace_id: WS.into(),
                item_id: Some(item.into()),
                bot_id: Some("dev".into()),
                harness: "claude-code".into(),
                model: None,
                reasoning_effort: steve_types::ReasoningEffort::Default,
                cwd: self.home().to_string_lossy().into(),
                cycle: self
                    .db()
                    .item(item)
                    .ok()
                    .flatten()
                    .map(|i| i.cycle)
                    .unwrap_or(1),
                title: "t".into(),
                token: format!("tok-{item}-{}", crate::util::uid("x")),
            })
            .unwrap();
        self.db()
            .session_patch(&s.id, crate::patch![status: status])
            .unwrap();
        s.id
    }

    pub fn decision(
        &self,
        item: &str,
        session: Option<&str>,
        kind: &str,
        subject_type: &str,
        options: &[&str],
    ) -> String {
        self.db()
            .decision_create(NewDecision {
                workspace_id: WS.into(),
                kind: kind.into(),
                subject_type: subject_type.into(),
                subject_id: session.unwrap_or(item).into(),
                item_id: Some(item.into()),
                session_id: session.map(String::from),
                question: "验收".into(),
                options: Some(options.iter().map(|s| s.to_string()).collect()),
                requested_by: "dev".into(),
                ..Default::default()
            })
            .unwrap()
            .id
    }

    /// Creates a release approval decision with its frozen [`steve_store::DecisionSource::ReleaseStep`]
    /// captured from the project's current release plan (matching `tool_publish`).
    pub fn release_decision(&self, item: &str, session: Option<&str>, branch: &str) -> String {
        let project = self
            .db()
            .item(item)
            .unwrap()
            .and_then(|i| self.db().project(i.project_id.as_deref()).unwrap());
        let plan = project.as_ref().and_then(|p| {
            crate::release::resolve_release_command(self.core.config(), p, branch, item)
                .ok()
                .flatten()
        });
        let (draft, source) = match &plan {
            Some(plan) => (
                Some(crate::release::approval_draft("测试发布", plan)),
                Some(plan.into_decision_source(None, crate::util::uid("relsrc"))),
            ),
            None => (None, None),
        };
        self.db()
            .decision_create(NewDecision {
                workspace_id: WS.into(),
                kind: "approve".into(),
                subject_type: "release".into(),
                subject_id: branch.into(),
                item_id: Some(item.into()),
                session_id: session.map(String::from),
                question: format!("发布新版本（分支 {branch}）"),
                draft,
                options: Some(vec!["yes".into(), "no".into()]),
                requested_by: "dev".into(),
                source,
                ..Default::default()
            })
            .unwrap()
            .id
    }

    pub fn delivered(&self, with_release: bool) -> Delivered {
        let project = with_release.then(|| self.project_with_release());
        let id = self.item("run", "交付与验收", project.as_deref());
        let home = self.home().to_string_lossy().to_string();
        self.db()
            .item_patch(
                &id,
                crate::patch![cwd: home.as_str(), branch: with_release.then_some("steve/x")],
            )
            .unwrap();
        let session = self.session(&id, "idle");
        let decision = self.decision(&id, Some(&session), "accept", "item", &["pass", "rework"]);
        // delivered = a completion request waiting for this acceptance, as `steve_deliver` leaves it
        self.core
            .tx()
            .request_delivery_close(
                &id,
                "dev",
                crate::cycle::ClosePolicy::Human,
                false,
                "交付，等你验收",
                Some(decision.clone()),
                vec![],
            )
            .unwrap();
        Delivered {
            id,
            session,
            decision,
        }
    }

    /// The user marks the item done (the human acceptance of a completion request).
    pub fn finish(&self, item: &str) -> crate::Result<crate::repo::Item> {
        finish_owner(&self.core, item)
    }

    pub fn new_cycle(&self, item: &str) -> crate::Result<crate::repo::Item> {
        let i = self.db().item(item)?.unwrap();
        self.core.lifecycle_command(
            item,
            "new_cycle",
            i.cycle,
            i.cas_revision,
            None,
            None,
            None,
            "me",
        )
    }

    pub fn phase(&self, item: &str) -> String {
        self.db().item(item).unwrap().unwrap().phase.as_str().into()
    }

    pub fn item_label(&self, item: &str) -> &'static str {
        let state = self.db().item(item).unwrap().unwrap();
        if state.is_closed() {
            return match state.outcome.as_deref() {
                Some("completed") => "done",
                Some("failed") => "fail",
                _ => "drop",
            };
        }
        if state.is_paused() {
            return "pause";
        }
        if self
            .db()
            .store()
            .dependency_waits()
            .get(item)
            .unwrap()
            .is_some_and(|w| w.state == "waiting")
        {
            return "block";
        }
        if self
            .db()
            .decisions_of_item(item)
            .unwrap()
            .iter()
            .any(|d| d.status == steve_types::DecisionStatus::Open)
        {
            return "wait";
        }
        "run"
    }

    pub fn user_texts(&self, sid: &str) -> Vec<String> {
        self.db()
            .events_after(sid, 0)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "user")
            .map(|e| e.data["text"].as_str().unwrap_or("").to_string())
            .collect()
    }

    pub fn open_fails(&self, item: &str) -> Vec<String> {
        self.db()
            .decisions_of_item(item)
            .unwrap()
            .into_iter()
            .filter(|d| d.kind == "fail" && d.status == steve_types::DecisionStatus::Open)
            .map(|d| d.question)
            .collect()
    }
}

mod scope_session;
#[path = "../../tests/fixtures/thread_replay.rs"]
mod thread_replay;
mod unpushed_guard;
