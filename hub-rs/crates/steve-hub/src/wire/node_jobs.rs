//! Steve's think calls as streaming ACP jobs on the local Node.
//!
//! The gateway chooses one model; [`NodePrint`] checks capabilities on the selected Node before
//! creating its one job. Transport may reconcile the same operation, never send a second prompt.
//!
//! - **Start**: the job, its attempt and the `start_job` command commit in one transaction; the
//!   coordinator's send worker sends it and merges the receipt like any other command.
//! - **Facts**: the Node's events of the job are received and applied like a session's, without `events` rows (think calls never were transcripts). The attempt's row moves
//!   forward, and the caller's waiter hears the draft (whole text of the current message), the usage
//!   and the end.
//! - **Cancel**: a dropped call (the stop button, a `select!`, the Hub's own timer) asks the Node to
//!   cancel by operation id; a start that provably never left the Hub ends here instead.
//! - **Restart**: the callers are gone, so open attempts of an earlier process are cancelled (or
//!   abandoned when the Node cannot tell their end) once the Hub has reconciled, and never run again.

use std::path::PathBuf;

use steve_core::gateway::{
    GatewayError, OnText, OneCall, OneModel, OneShotError, ThinkTools, Tried, split_static,
};
use steve_store::jobs::{self, AttemptState};
use steve_store::node_jobs as job_commands;
use tokio::sync::mpsc;

use super::*;

/// What a job attempt's caller hears, in the order the Node said it.
#[derive(Debug)]
pub enum News {
    /// The whole text of the model's current message, each time it grew.
    Text(String),
    /// The whole text of the model's current reasoning/thought message, with completion flag.
    Thought {
        id: String,
        text: String,
        done: bool,
    },
    /// A tool call's whole current view (research jobs).
    Tool(ToolView),
    /// The agent's current plan entries (research jobs).
    Plan(Vec<PlanEntry>),
    /// Subagent, background task, or workflow subtask update (research jobs).
    Subtask(SubtaskView),
    GatewayProgress(GatewayPhase),
    Usage(UsageReport),
    End(Completion),
}

pub(crate) use steve_core::gateway::merged_usage as normalized_usage;

/// The callers waiting on their job attempts in this process, by attempt.
#[derive(Default)]
pub(super) struct Waiters(Mutex<HashMap<String, Waiter>>);

struct Waiter {
    /// The assistant message being written and its text so far.
    message: Option<String>,
    text: String,
    /// The thought/reasoning message being written and its text so far.
    thought_message: Option<String>,
    thought_text: String,
    /// Every message id declared with `Role::Thought` so late/replayed deltas cannot bleed into assistant text.
    thought_ids: std::collections::HashSet<String>,
    tx: mpsc::UnboundedSender<News>,
}

impl Waiters {
    pub(super) fn add(&self, attempt: &str) -> mpsc::UnboundedReceiver<News> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.0.lock().unwrap().insert(
            attempt.to_string(),
            Waiter {
                message: None,
                text: String::new(),
                thought_message: None,
                thought_text: String::new(),
                thought_ids: std::collections::HashSet::new(),
                tx,
            },
        );
        rx
    }

    fn remove(&self, attempt: &str) {
        self.0.lock().unwrap().remove(attempt);
    }

    pub(super) fn has(&self, attempt: &str) -> bool {
        self.0.lock().unwrap().contains_key(attempt)
    }

    /// Tells the attempt's caller, if it still waits, what `f` makes of the event.
    fn tell(&self, attempt: &str, f: impl FnOnce(&mut Waiter) -> Option<News>) {
        if let Some(w) = self.0.lock().unwrap().get_mut(attempt)
            && let Some(news) = f(w)
        {
            let _ = w.tx.send(news);
        }
    }
}

/// One try of one model as a think job: what [`NodeRuntime::start_think`] freezes into its spec.
pub(super) struct Think {
    /// The attempt's id, minted by its caller (whose waiter is registered under it first).
    attempt: String,
    /// The call's purpose (`CallTag`), kept with the job.
    purpose: &'static str,
    /// The call's workspace; empty: the default one.
    workspace: String,
    account: steve_core::stats::AttemptAccount,
    standalone: bool,
    head: Option<String>,
    message: String,
    tools: ThinkTools,
    images: Vec<steve_core::gateway::Image>,
    /// The harness adapter the call runs on.
    harness: String,
    model: String,
    effort: Option<steve_types::ReasoningEffort>,
    deadline: tokio::time::Instant,
    wire_deadline: Timestamp,
}

/// The completion the Hub writes for an attempt it ends on its own word.
fn ended(outcome: Outcome, stop_reason: &str, error: Option<Error>) -> Completion {
    Completion {
        outcome,
        stop_reason: stop_reason.into(),
        error,
        result: vec![],
        continuation: None,
        transient: false,
        acted: false,
        job: None,
    }
}

impl NodeRuntime {
    /// Commits a think job (one attempt, `t.model` only) with its `start_job`. Its caller's waiter
    /// is registered first; a caller gone before the commit (no waiter any more) has its job
    /// stopped right away. Its files are the attachments' own; its images become job inputs of the
    /// workspace, so every part of the prompt is an artifact the Node fetches.
    pub(super) fn start_think(
        &self,
        data_dir: &std::path::Path,
        t: &Think,
    ) -> Result<(), StoreError> {
        self.running()?;
        let files = self.think_files(t)?;
        // The authorized call owns the workspace; an attachment never selects it.
        let workspace = t.workspace.clone();
        self.owners_work_in(&workspace)?;
        let prompt = self.think_prompt(data_dir, t, &workspace, &files)?;
        let job = uid("job");
        let attempt = t.attempt.clone();
        let op = format!("op_{attempt}");
        let dispatch_tools = matches!(t.tools, ThinkTools::Dispatch);
        let spec = JobSpec {
            job: idv(job.clone())?,
            run: RunSpec {
                attempt: idv(attempt.clone())?,
                choice: HarnessChoice {
                    harness: t.harness.clone(),
                    model: (!t.model.is_empty()).then(|| t.model.to_string()),
                    effort: t.effort.clone(),
                },
                directory: RunDirectory::Scratch,
                prompt,
                policy: ExecutionPolicy {
                    revision: idv("think")?,
                    permissions: PermissionMode::Ask,
                    sandbox: SandboxRequirement::AllowFallback {
                        preferred: vec!["fs-readonly".into()],
                        acceptable: vec![],
                    },
                    readable: vec![],
                    network: NetworkScope::Unrestricted,
                    tools: idv(if dispatch_tools {
                        DISPATCH_GRANT
                    } else {
                        "hub"
                    })?,
                },
                limits: Limits {
                    deadline: t.wire_deadline,
                    offline_until: t.wire_deadline,
                    max_output_bytes: 256 << 20,
                    max_tokens: None,
                    max_cost: None,
                },
                continuation: None,
            },
            work: JobWork::Think(ThinkJob {
                instructions: t.head.clone(),
                tools: if matches!(t.tools, ThinkTools::Read(_)) {
                    ThinkToolMode::ReadAttached
                } else {
                    ThinkToolMode::None
                },
                steve_tools: dispatch_tools,
            }),
        };
        let exec = ExecutionRef::Job {
            job: spec.job.clone(),
            attempt: spec.run.attempt.clone(),
        };
        let (req, digest) = self.command(&op, spec.clone())?;
        self.write(|tx| {
            if tokio::time::Instant::now() >= t.deadline || !self.jobs.has(&attempt) {
                return Err(conflict(
                    "think job's caller is gone or its deadline elapsed",
                ));
            }
            job_commands::create_job_in(
                tx,
                &jobs::NewJob {
                    id: &job,
                    kind: jobs::JobKind::Think,
                    purpose: t.purpose,
                    workspace: &workspace,
                    node: self.node_id.as_str(),
                    thread_run: None,
                },
                &jobs::NewJobAttempt {
                    id: &attempt,
                    ordinal: 0,
                    model: &t.model,
                    operation: &op,
                    execution: &serde_json::to_value(&exec).map_err(conflict)?,
                    spec: &serde_json::to_value(&spec).map_err(conflict)?,
                    digest: &digest,
                },
                &jobs::StartJob {
                    request: &req,
                    digest: &digest,
                },
                self.clock.now(),
            )?;
            self.store
                .stats()
                .gateway_link_job(&attempt, &t.account.id, t.standalone)?;
            Ok(())
        })?;
        if !self.jobs.has(&attempt) {
            self.stop_job(&attempt);
        }
        self.wake_send.notify_one();
        Ok(())
    }

    /// Resolve only the attachments granted by the think call.
    fn think_files(&self, t: &Think) -> Result<Vec<(steve_store::FileRow, String)>, StoreError> {
        let mut files = vec![];
        if let ThinkTools::Read(readable) = &t.tools {
            for r in readable {
                let row = self
                    .store
                    .files()
                    .get(&r.file_id)?
                    .ok_or_else(|| conflict(format!("attachment {} is gone", r.file_id)))?;
                files.push((row, r.rel_path.clone()));
            }
        }
        Ok(files)
    }

    /// Build the prompt's image artifacts and validate every attachment against its workspace.
    fn think_prompt(
        &self,
        data_dir: &std::path::Path,
        t: &Think,
        workspace: &str,
        files: &[(steve_store::FileRow, String)],
    ) -> Result<Vec<Part>, StoreError> {
        let mut prompt = vec![Part::Text {
            text: t.message.to_string(),
        }];
        for img in &t.images {
            let artifact = crate::wire::node_files::job_input(
                &self.store,
                data_dir,
                &workspace,
                &img.mime,
                &img.bytes,
            )
            .map_err(|e| conflict(e.safe_detail))?;
            prompt.push(Part::Image { artifact });
        }
        for (row, name) in files {
            if row.workspace_id != workspace || row.size < 0 {
                return Err(conflict("attachments of another workspace"));
            }
            prompt.push(Part::File {
                artifact: ArtifactRef {
                    id: idv(row.id.clone())?,
                    sha256: idv(format!("sha256:{}", row.sha256))?,
                    size: row.size as u64,
                    mime: row.mime.clone(),
                },
                name: name.clone(),
            });
        }
        Ok(prompt)
    }

    /// A Node event of job `attempt` (in the transaction that applies it): the attempt's row moves
    /// forward and its caller hears the draft, the usage and the end. An attempt the Hub has no
    /// record of is passed over.
    pub(super) fn job_event_in(
        &self,
        tx: &mut W<'_>,
        ev: &NodeEvent,
        attempt: &str,
    ) -> Result<(), StoreError> {
        let Some(row) = job_commands::attempt_in(tx, attempt)? else {
            // A retained journal Final can outlive the runtime Job's retention. Billing keeps its
            // own source binding, so it still repairs the original call after Job pruning.
            if let EventBody::Usage { report } = &ev.body {
                if let Some((node, job)) = self.store.stats().gateway_job_owner(attempt)? {
                    if node == self.node_id.as_str()
                        && matches!(&ev.subject,Subject::Execution(ExecutionRef::Job {job:source_job,attempt:source}) if source_job.as_str()==job && source.as_str()==attempt)
                    {
                        self.store
                            .stats()
                            .gateway_job_report(attempt, report, ev.at.0)?;
                        self.staged_job_events
                            .lock()
                            .unwrap()
                            .push((attempt.to_string(), ev.body.clone()));
                    }
                }
            }
            return Ok(());
        };
        if row.node != self.node_id.as_str()
            || !matches!(&ev.subject,Subject::Execution(ExecutionRef::Job {job,attempt:source}) if job.as_str()==row.job && source.as_str()==attempt)
        {
            return Ok(());
        }
        match &ev.body {
            EventBody::AttemptStarted => {
                job_commands::apply_attempt_in(
                    tx,
                    attempt,
                    AttemptState::Running,
                    None,
                    None,
                    self.clock.now(),
                )?;
            }
            EventBody::Usage { report } => {
                self.store
                    .stats()
                    .gateway_job_report(attempt, report, ev.at.0)?;
            }
            EventBody::AttemptEnded { completion } => self.job_ended_in(tx, attempt, completion)?,
            _ => {}
        }
        if !matches!(&ev.body, EventBody::AttemptEnded { .. }) {
            self.staged_job_events
                .lock()
                .unwrap()
                .push((attempt.to_string(), ev.body.clone()));
        }
        Ok(())
    }

    /// Called only after the transaction that applied it committed, in its original event order.
    pub(super) fn notify_job(&self, attempt: &str, body: &EventBody) {
        match body {
            EventBody::GatewayProgress { phase } => {
                if *phase == GatewayPhase::Submitted {
                    metrics::counter!("steve_gateway_requests_total").increment(1);
                }
                self.jobs
                    .tell(attempt, |_| Some(News::GatewayProgress(*phase)));
            }
            EventBody::MessageStarted { message, role, .. } => self.jobs.tell(attempt, |w| {
                match role {
                    Role::Thought => {
                        w.thought_ids.insert(message.clone());
                        w.thought_message = Some(message.clone());
                        w.thought_text.clear();
                    }
                    Role::Assistant => {
                        w.message = Some(message.clone());
                        w.text.clear();
                    }
                    Role::User => {}
                }
                None
            }),
            EventBody::TextDelta {
                message,
                utf8_offset,
                text,
                ..
            } => self.jobs.tell(attempt, |w| {
                if w.thought_message.as_deref() == Some(message.as_str()) {
                    let at = *utf8_offset as usize;
                    if at <= w.thought_text.len() && w.thought_text.is_char_boundary(at) {
                        w.thought_text.truncate(at);
                    }
                    w.thought_text.push_str(text);
                    return (!text.is_empty()).then(|| News::Thought {
                        id: message.clone(),
                        text: w.thought_text.clone(),
                        done: false,
                    });
                }
                if w.thought_ids.contains(message) {
                    return None;
                }
                if w.message.as_deref() != Some(message.as_str()) {
                    w.message = Some(message.clone());
                    w.text.clear();
                }
                // placed at its offset: the same delta applied again (a replay) changes nothing
                let at = *utf8_offset as usize;
                if at <= w.text.len() && w.text.is_char_boundary(at) {
                    w.text.truncate(at);
                }
                w.text.push_str(text);
                (!text.is_empty()).then(|| News::Text(w.text.clone()))
            }),
            EventBody::MessageCompleted { message } => self.jobs.tell(attempt, |w| {
                if w.thought_message.as_deref() == Some(message.as_str()) {
                    let id = message.clone();
                    let text = w.thought_text.clone();
                    w.thought_message = None;
                    return (!text.is_empty()).then(|| News::Thought {
                        id,
                        text,
                        done: true,
                    });
                }
                None
            }),
            EventBody::ToolChanged { tool } => {
                self.jobs.tell(attempt, |_| Some(News::Tool(tool.clone())))
            }
            EventBody::Plan { entries } => self
                .jobs
                .tell(attempt, |_| Some(News::Plan(entries.clone()))),
            EventBody::SubtaskChanged { subtask } => self
                .jobs
                .tell(attempt, |_| Some(News::Subtask(subtask.clone()))),
            EventBody::Usage { report } => self
                .jobs
                .tell(attempt, |_| Some(News::Usage(report.clone()))),
            EventBody::AttemptEnded { completion } => self
                .jobs
                .tell(attempt, |_| Some(News::End(completion.clone()))),
            _ => {}
        }
    }

    /// Job `attempt` is over: its row, its job and its `start_job` take the end (the first end
    /// stays: a later one changes nothing), and its caller hears it.
    fn job_ended_in(
        &self,
        tx: &mut W<'_>,
        attempt: &str,
        c: &Completion,
    ) -> Result<(), StoreError> {
        let Some(row) = job_commands::attempt_in(tx, attempt)? else {
            return Ok(());
        };
        if row.state == AttemptState::Finished {
            return Ok(());
        }
        let completion = serde_json::to_value(c).map_err(conflict)?;
        let at = self.clock.now();
        job_commands::apply_attempt_in(
            tx,
            attempt,
            AttemptState::Finished,
            None,
            Some(&completion),
            at,
        )?;
        job_commands::finish_job_in(tx, &row.job, at)?;
        self.store.stats().gateway_job_end(
            attempt,
            c.outcome == Outcome::Succeeded,
            c.error.as_ref().map(|e| e.safe_detail.as_str()),
            at,
        )?;
        let terminal = self
            .store
            .read(|r| job_commands::terminal(r, &row.operation))?;
        if !terminal {
            let receipt = Receipt {
                operation: idv(row.operation.clone())?,
                state: Observed::Finished {
                    outcome: c.outcome,
                    result: Some(OperationResult::Execution(c.clone())),
                    error: c.error.clone(),
                },
            };
            let (state, success) = receipt_state(&receipt.state);
            node_write::merge_receipt_in(
                tx,
                &row.operation,
                state,
                success,
                &serde_json::to_value(&receipt).map_err(conflict)?,
                at,
            )?;
        }
        self.staged_job_events.lock().unwrap().push((
            attempt.to_string(),
            EventBody::AttemptEnded {
                completion: c.clone(),
            },
        ));
        Ok(())
    }

    /// What the Node says about a command of job `attempt` (merged already): a start that runs, a
    /// start whose end the Node cannot tell (given up, never sent again), an end, an abandon the
    /// Node has no record of.
    pub(super) fn job_receipt_in(
        &self,
        tx: &mut W<'_>,
        op: &str,
        method: &str,
        attempt: &str,
        receipt: &Receipt,
    ) -> Result<(), StoreError> {
        let (state, _) = receipt_state(&receipt.state);
        let value = serde_json::to_value(receipt).map_err(conflict)?;
        match (method, state) {
            ("start_job", ReceiptState::Accepted | ReceiptState::Active) => {
                let s = if state == ReceiptState::Accepted {
                    AttemptState::Accepted
                } else {
                    AttemptState::Running
                };
                job_commands::apply_attempt_in(
                    tx,
                    attempt,
                    s,
                    Some(&value),
                    None,
                    self.clock.now(),
                )?;
                // a cancel held back while the start's send was uncertain goes now
                if job_commands::attempt_in(tx, attempt)?
                    .is_some_and(|a| a.cancel_requested && a.state != AttemptState::Unknown)
                {
                    self.job_stop_in(tx, attempt, op, "cancel")?;
                }
            }
            ("start_job", ReceiptState::Unknown) => {
                job_commands::apply_attempt_in(
                    tx,
                    attempt,
                    AttemptState::Unknown,
                    Some(&value),
                    None,
                    self.clock.now(),
                )?;
            }
            ("start_job", ReceiptState::Finished) => {
                let c = match &receipt.state {
                    Observed::Finished {
                        result: Some(OperationResult::Execution(c)),
                        ..
                    } => c.clone(),
                    Observed::Finished { outcome, error, .. } => {
                        ended(*outcome, "error", error.clone())
                    }
                    _ => return Ok(()),
                };
                self.job_ended_in(tx, attempt, &c)?;
            }
            ("abandon", ReceiptState::Finished) => {
                if let Observed::Finished { error: Some(e), .. } = &receipt.state {
                    tracing::warn!("abandon of job attempt {attempt}: {}", e.safe_detail);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The Node refused a command of job `attempt` before accepting it: a start ends failed (it
    /// did not run), an abandon of what the Node has no record of ends the attempt.
    pub(super) fn job_refused_in(
        &self,
        tx: &mut W<'_>,
        method: &str,
        attempt: &str,
        e: &Error,
    ) -> Result<(), StoreError> {
        match method {
            "start_job" => {
                let cancelled =
                    job_commands::attempt_in(tx, attempt)?.is_some_and(|a| a.cancel_requested);
                let c = if cancelled {
                    ended(Outcome::Cancelled, "cancelled", None)
                } else if e.code == Code::Stale {
                    ended(
                        Outcome::TimedOut,
                        "timeout",
                        Some(e.clone().for_gateway(GatewayFailure::Timeout {
                            phase: TimeoutPhase::Queue,
                        })),
                    )
                } else {
                    ended(Outcome::Failed, "refused", Some(e.clone()))
                };
                self.job_ended_in(tx, attempt, &c)
            }
            "abandon" => {
                tracing::warn!("abandon of job attempt {attempt}: {}", e.safe_detail);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Queues a `cancel` or `abandon` of job `attempt` (whose `start_job` is `target`), one at a
    /// time.
    fn job_stop_in(
        &self,
        tx: &mut W<'_>,
        attempt: &str,
        target: &str,
        method: &str,
    ) -> Result<(), StoreError> {
        let (n, live) = self
            .store
            .read(|r| job_commands::stop_commands(r, method, attempt))?;
        if live {
            return Ok(());
        }
        let op = if n == 0 {
            format!("op_{method}_{attempt}")
        } else {
            format!("op_{method}_{attempt}_{n}")
        };
        let target = idv(target.to_string())?;
        let (req, digest) = if method == "abandon" {
            self.command(
                &op,
                Abandon {
                    target,
                    reason: "the Hub gives up a job attempt nobody can tell the end of".into(),
                },
            )?
        } else {
            self.command(
                &op,
                Cancel {
                    target,
                    reason: "the Hub cancels the job".into(),
                    mode: steve_node_api::CancelMode::Immediate,
                },
            )?
        };
        job_commands::insert_job_command_in(
            tx,
            &jobs::NewJobCommand {
                operation: &op,
                attempt,
                method,
                request: &req,
                digest: &digest,
            },
            self.clock.now(),
        )?;
        self.wake_send.notify_one();
        Ok(())
    }

    /// The Hub stops job `attempt` (its caller gave it up, or is gone): the intent is kept first.
    /// A start that never left the Hub ends here, cancelled; one that may be on its way waits for
    /// the Node to hold it ([`Self::job_receipt_in`]); one the Node cannot tell the end of is
    /// abandoned; a running one is cancelled.
    pub(super) fn stop_job_in(&self, tx: &mut W<'_>, attempt: &str) -> Result<(), StoreError> {
        let Some(row) = job_commands::attempt_in(tx, attempt)? else {
            return Ok(());
        };
        if row.state == AttemptState::Finished {
            return Ok(());
        }
        job_commands::cancel_attempt_in(tx, attempt, self.clock.now())?;
        let job_commands::Start {
            operation: op,
            state,
            maybe_sent,
        } = self.store.read(|r| job_commands::start(r, attempt))?;
        match state.as_str() {
            "pending" if !maybe_sent => self.job_unsent_in(tx, attempt, &op),
            "pending" => Ok(()),
            "unknown" => self.job_stop_in(tx, attempt, &op, "abandon"),
            _ if row.state == AttemptState::Unknown => {
                self.job_stop_in(tx, attempt, &op, "abandon")
            }
            _ => self.job_stop_in(tx, attempt, &op, "cancel"),
        }
    }

    fn stop_timed_out_think(
        &self,
        attempt: &str,
        phase: Option<GatewayPhase>,
    ) -> Result<TimeoutPhase, StoreError> {
        let unsent = self.write(|tx| {
            let unsent = match job_commands::attempt_in(tx, attempt)? {
                // A start blocked before its transaction cannot commit after the deadline.
                None => true,
                Some(a) if a.state == AttemptState::Finished => false,
                Some(_) => {
                    let start = self.store.read(|r| job_commands::start(r, attempt))?;
                    start.state == "pending" && !start.maybe_sent
                }
            };
            self.stop_job_in(tx, attempt)?;
            Ok(unsent)
        });
        self.wake_send.notify_one();
        Ok(GatewayPhase::timeout(
            phase,
            if unsent? {
                TimeoutPhase::Queue
            } else {
                TimeoutPhase::Unknown
            },
        ))
    }

    /// A start that is ended before the Node ran it: rejected here, the attempt cancelled.
    fn job_unsent_in(&self, tx: &mut W<'_>, attempt: &str, op: &str) -> Result<(), StoreError> {
        node_write::merge_receipt_in(
            tx,
            op,
            ReceiptState::Rejected,
            false,
            &json!({ "reason": "cancelled before it was sent" }),
            self.clock.now(),
        )?;
        self.job_ended_in(tx, attempt, &ended(Outcome::Cancelled, "cancelled", None))
    }

    /// [`Self::stop_job_in`] in its own transaction, then the send worker is woken.
    pub(super) fn stop_job(&self, attempt: &str) {
        if let Err(e) = self.write(|tx| self.stop_job_in(tx, attempt)) {
            tracing::error!("cancel job attempt {attempt}: {e}");
        }
        self.wake_send.notify_one();
    }
}

/// Core's [`OneModel`] on the selected Node: one think job per preflighted plan.
pub struct NodePrint {
    pub runtime: Arc<NodeRuntime>,
    /// Where job-input images are kept (with the attachments, under their retention).
    pub data_dir: PathBuf,
}

/// Stops its attempt unless disarmed, and forgets its waiter either way.
pub(super) struct Waiting {
    pub(super) runtime: Arc<NodeRuntime>,
    pub(super) attempt: String,
    pub(super) armed: bool,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.runtime.jobs.remove(&self.attempt);
        if !self.armed {
            return;
        }
        let (rt, attempt) = (self.runtime.clone(), std::mem::take(&mut self.attempt));
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn_blocking(move || {
                    let _ = rt.store.stats().gateway_job_detach(&attempt);
                    rt.stop_job(&attempt)
                });
            }
            Err(_) => {
                let _ = rt.store.stats().gateway_job_detach(&attempt);
                rt.stop_job(&attempt)
            }
        }
    }
}

/// Preserve a Node's typed failure. Older journal entries without phase evidence stay unknown.
fn call_error(c: &Completion, phase: Option<GatewayPhase>) -> OneShotError {
    if c.error
        .as_ref()
        .and_then(|e| e.reason.as_ref())
        .is_some_and(|r| r.is(NodeReason::LocalNodeUpdating))
    {
        return OneShotError::LocalNodeUpdating;
    }
    let detail = c.error.as_ref().map(super::said).unwrap_or_default();
    match c.error.as_ref().and_then(|e| e.gateway) {
        Some(GatewayFailure::Timeout { phase }) => return OneShotError::Timeout(phase),
        Some(GatewayFailure::NeedsTools) => return OneShotError::ToolRefused,
        Some(GatewayFailure::Startup) => return OneShotError::Failed(detail),
        Some(GatewayFailure::OutputLimit) => return OneShotError::OutputLimit,
        None => {}
    }
    if c.outcome == Outcome::TimedOut {
        return OneShotError::Timeout(GatewayPhase::timeout(phase, TimeoutPhase::Unknown));
    }
    OneShotError::Harness {
        text: if detail.is_empty() {
            format!("the harness stopped: {}", c.stop_reason)
        } else {
            detail
        },
        code: None,
        transient: c.transient,
    }
}

/// Materialize the completed think answer and dollar total, or preserve its typed failure.
fn think_reply(
    end: &Completion,
    phase: Option<GatewayPhase>,
    usage: &[UsageReport],
) -> Result<(String, Option<f64>), OneShotError> {
    if end.outcome == Outcome::Succeeded {
        let text = end
            .result
            .iter()
            .filter_map(|p| match p {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        // the run's dollars: each model's, as the harness's total was booked to them
        let costs: Vec<f64> = usage
            .iter()
            .filter_map(|r| r.cost.as_ref().and_then(steve_core::gateway::cost_f64))
            .collect();
        Ok((text, (!costs.is_empty()).then(|| costs.iter().sum::<f64>())))
    } else {
        Err(call_error(end, phase))
    }
}

/// Deterministic readiness and minimum-version evaluation of one harness on a Node, shared by
/// [`NodePrint::preflight`] and `/healthz`'s `router_harness_ready` probe.
pub(crate) fn check_harness_capability(
    node_id: &str,
    harness_id: &str,
    cap: Option<&HarnessCapability>,
    allow_missing: bool,
) -> Result<(), GatewayError> {
    use steve_core::gateway::{HarnessUnavailable, HarnessUnavailableReason};
    let make_err = |reason, detected_version, minimum_version| {
        Err(GatewayError::HarnessUnavailable(Box::new(
            HarnessUnavailable {
                harness: harness_id.to_string(),
                node: node_id.to_string(),
                reason,
                detected_version,
                minimum_version,
            },
        )))
    };
    let Some(cap) = cap else {
        if allow_missing {
            return Ok(());
        }
        return make_err(HarnessUnavailableReason::NotInstalled, None, None);
    };
    let cli_detected = steve_node_api::parse_version_in_text(&cap.version);
    if let Some(setup) = &cap.setup {
        match setup.state {
            SetupState::Installing => {
                return make_err(HarnessUnavailableReason::Installing, cli_detected, None);
            }
            SetupState::NotInstalled => {
                return make_err(HarnessUnavailableReason::NotInstalled, cli_detected, None);
            }
            _ => {}
        }
        if let Some(comp) = setup
            .components
            .iter()
            .find(|c| c.requirement_met == Some(false))
        {
            return make_err(
                HarnessUnavailableReason::ComponentTooOld,
                comp.version.clone(),
                comp.minimum.clone(),
            );
        }
    }
    if let Some(adapter) = &cap.adapter {
        match adapter.status {
            AdapterStatus::AdapterMissing => {
                return make_err(HarnessUnavailableReason::AdapterMissing, cli_detected, None);
            }
            AdapterStatus::InitializeFailed => {
                return make_err(
                    HarnessUnavailableReason::InitializeFailed,
                    cli_detected,
                    None,
                );
            }
            AdapterStatus::Ready => {}
        }
        if adapter.session_auth_required == Some(true) {
            return make_err(HarnessUnavailableReason::AuthRequired, cli_detected, None);
        }
        if adapter.cli_requirement_met == Some(false) {
            return make_err(
                HarnessUnavailableReason::CliTooOld,
                cli_detected,
                adapter.minimum_cli_version.clone(),
            );
        }
        if adapter.session.is_none()
            && let Some(err) = adapter.session_error.as_deref()
        {
            if let Some(min) = adapter
                .minimum_cli_version
                .clone()
                .or_else(|| steve_node_api::parse_minimum_version_from_error(err))
            {
                return make_err(HarnessUnavailableReason::CliTooOld, cli_detected, Some(min));
            }
            return make_err(
                HarnessUnavailableReason::SessionProbeFailed,
                cli_detected,
                None,
            );
        }
    }
    if cap
        .setup
        .as_ref()
        .is_some_and(|s| s.state == SetupState::Unavailable)
        || !cap.jobs
    {
        return make_err(
            HarnessUnavailableReason::SetupUnavailable,
            cli_detected,
            None,
        );
    }
    Ok(())
}

#[async_trait]
impl OneModel for NodePrint {
    async fn preflight(&self, call: &OneCall<'_>) -> steve_core::Result<()> {
        if self.runtime.node.is_upgrade_only() {
            return Err(GatewayError::LocalNodeUpdating.into());
        }
        let needs_read = matches!(call.spec.required_tools, ThinkTools::Read(_));
        let needs_dispatch = matches!(call.spec.required_tools, ThinkTools::Dispatch);
        let needs_tools = needs_read || needs_dispatch;
        let needs_images = !call.images.is_empty();
        if let ThinkTools::Read(required) = call.spec.required_tools {
            let workspace = think_workspace();
            self.runtime
                .owners_work_in(&workspace)
                .map_err(|_| GatewayError::ToolDenied)?;
            for file in required {
                let authorized = self
                    .runtime
                    .store
                    .files()
                    .get(&file.file_id)?
                    .is_some_and(|row| row.workspace_id == workspace && row.size >= 0);
                if !authorized {
                    return Err(GatewayError::ToolDenied.into());
                }
            }
        }
        let probe = match self.runtime.node.cached_capabilities() {
            Some(p) => p,
            None => match self.runtime.node.probe(false).await {
                Ok(p) => p,
                Err(e)
                    if e.reason
                        .as_ref()
                        .is_some_and(|r| r.is(NodeReason::LocalNodeUpdating)) =>
                {
                    return Err(GatewayError::LocalNodeUpdating.into());
                }
                Err(_) if !needs_tools && !needs_images => {
                    // Transient offline state (e.g. cold boot or reconnect) still queues in `once`
                    // until the call's deadline instead of failing preflight immediately.
                    return Ok(());
                }
                Err(_) => return Err(GatewayError::MissingCapability.into()),
            },
        };
        if !probe.supports_jobs() {
            return Err(GatewayError::LocalNodeUpdating.into());
        }
        if needs_dispatch && !probe.supports_think_steve_tools() {
            return Err(GatewayError::LocalNodeUpdating.into());
        }
        let harness = probe.harnesses.iter().find(|h| h.name == call.harness);
        if let Some(cap) = harness {
            check_harness_capability(probe.node.as_str(), call.harness, Some(cap), false)?;
        } else if needs_read || needs_dispatch {
            return Err(GatewayError::MissingCapability.into());
        } else if needs_images {
            return Err(GatewayError::UnsupportedMultimodal(steve_i18n::t!(
                "hub.gateway.unsupported_multimodal",
                harness = call.harness
            ))
            .into());
        } else {
            check_harness_capability(
                probe.node.as_str(),
                call.harness,
                None,
                probe.harnesses.is_empty(),
            )?;
            return Ok(());
        }
        if needs_read && !harness.is_some_and(|h| h.read_attached) {
            return Err(GatewayError::MissingCapability.into());
        }
        if needs_dispatch && !harness.is_some_and(|h| h.adapter.as_ref().is_none_or(|a| a.mcp_http))
        {
            return Err(GatewayError::MissingCapability.into());
        }
        if needs_images && !harness.is_some_and(|h| h.images) {
            return Err(GatewayError::UnsupportedMultimodal(steve_i18n::t!(
                "hub.gateway.unsupported_multimodal",
                harness = call.harness
            ))
            .into());
        }
        Ok(())
    }

    async fn multimodal_harness(&self, call: &OneCall<'_>) -> Option<String> {
        let needs_tools = matches!(call.spec.required_tools, ThinkTools::Read(_));
        let probe = match self.runtime.node.cached_capabilities() {
            Some(p) => p,
            None => self.runtime.node.probe(false).await.ok()?,
        };
        probe
            .harnesses
            .iter()
            .find(|h| {
                h.name != call.harness
                    && h.images
                    && (!needs_tools || h.read_attached)
                    && check_harness_capability(probe.node.as_str(), &h.name, Some(h), false)
                        .is_ok()
            })
            .map(|h| h.name.clone())
    }

    async fn once(
        &self,
        call: &OneCall<'_>,
        model: &str,
        effort: Option<steve_types::ReasoningEffort>,
        on_text: Option<OnText<'_>>,
    ) -> Tried {
        // the gateway's errors are stored with the answer: zh-CN, as core's own
        let fail = |e: String| Tried::failed(steve_core::CoreError::Msg(e));
        let tag = steve_core::stats::current_tag();
        let standalone = steve_core::stats::current_attempt().is_none();
        let account = match steve_core::stats::current_attempt() {
            Some(a) => a,
            None => match steve_core::stats::CallAccount::begin(&self.runtime.store, &tag)
                .and_then(|c| c.attempt(call.harness, model))
            {
                Ok(a) => a,
                Err(e) => return fail(format!("usage ownership: {e}")),
            },
        };
        let (head, message) = split_static(call.prompt);
        let attempt = uid("ja");
        let mut news = self.runtime.jobs.add(&attempt);
        let mut waiting = Waiting {
            runtime: self.runtime.clone(),
            attempt: attempt.clone(),
            armed: true,
        };
        let t = Think {
            attempt,
            purpose: call.spec.purpose,
            workspace: think_workspace(),
            account,
            standalone,
            head: head.map(String::from),
            message: message.to_string(),
            tools: call.spec.required_tools.clone(),
            images: call.images.to_vec(),
            harness: call.harness.to_string(),
            model: model.to_string(),
            effort,
            deadline: call.spec.deadline,
            wire_deadline: Timestamp(
                self.runtime.clock.now().saturating_add(
                    i64::try_from(
                        call.spec
                            .deadline
                            .saturating_duration_since(tokio::time::Instant::now())
                            .as_millis(),
                    )
                    .unwrap_or(i64::MAX),
                ),
            ),
        };
        // a few SQLite writes, and image files when there are any
        let (rt, dir) = (self.runtime.clone(), self.data_dir.clone());
        let start = tokio::task::spawn_blocking(move || rt.start_think(&dir, &t));
        match tokio::time::timeout_at(call.spec.deadline, start).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) if tokio::time::Instant::now() < call.spec.deadline => {
                waiting.armed = false;
                return fail(format!("Node 没能接下这次判断：{e}"));
            }
            Ok(Err(e)) => return fail(format!("Node 没能接下这次判断：{e}")),
            // The blocking task can still wake up, but start_think checks the expired deadline
            // before committing; if it did commit just before expiry, stop/reconcile as below.
            _ => {}
        }
        let mut usage: Vec<UsageReport> = vec![];
        let mut shown: Option<String> = None;
        let mut phase = None;
        let end = loop {
            match next_think_news(&mut news, call.spec.deadline).await {
                Ok(Some(News::GatewayProgress(next))) => phase = phase.max(Some(next)),
                Ok(Some(News::Text(t))) => {
                    if shown.as_deref() != Some(t.as_str()) {
                        if let Some(f) = on_text {
                            f(&t);
                        }
                        shown = Some(t);
                    }
                }
                Ok(Some(News::Usage(r))) => usage.push(r),
                Ok(Some(
                    News::Tool(_) | News::Thought { .. } | News::Plan(_) | News::Subtask(_),
                )) => {}
                Ok(Some(News::End(c))) => break c,
                Ok(None) => {
                    return Tried::of(
                        Err(OneShotError::Failed("Node job event waiter closed".into())),
                        normalized_usage(usage, model),
                    );
                }
                Err(_) => {
                    let (rt, attempt) = (waiting.runtime.clone(), waiting.attempt.clone());
                    let phase = match tokio::task::spawn_blocking(move || {
                        rt.stop_timed_out_think(&attempt, phase)
                    })
                    .await
                    {
                        Ok(Ok(phase)) => {
                            waiting.armed = false;
                            phase
                        }
                        _ => GatewayPhase::timeout(phase, TimeoutPhase::Unknown),
                    };
                    // Reports are already durable before we see them. Pick up any already queued
                    // reports here as well; later Final reports still settle through the ledger.
                    while let Ok(n) = news.try_recv() {
                        if let News::Usage(r) = n {
                            usage.push(r);
                        }
                    }
                    return Tried::of(
                        Err(OneShotError::Timeout(phase)),
                        normalized_usage(usage, model),
                    );
                }
            }
        };
        waiting.armed = false;
        drop(waiting);
        // what the harness named itself, before a report without a name is booked under `model`
        let reported = steve_core::gateway::reported_model(&usage);
        let usage = normalized_usage(usage, model);
        let reply = think_reply(&end, phase, &usage);
        let cli_min_override = match &reply {
            Err(OneShotError::Failed(detail)) => {
                steve_node_api::parse_minimum_version_from_error(detail)
            }
            _ => None,
        };
        let mut tried = Tried {
            reported_model: reported,
            ..Tried::of(reply, usage)
        };
        if let Some(min) = cli_min_override {
            let detected = self
                .runtime
                .node
                .cached_capabilities()
                .and_then(|p| p.harnesses.into_iter().find(|h| h.name == call.harness))
                .and_then(|h| steve_node_api::parse_version_in_text(&h.version));
            tried.reply = Err(GatewayError::HarnessUnavailable(Box::new(
                steve_core::gateway::HarnessUnavailable {
                    harness: call.harness.to_string(),
                    node: self.runtime.node_id.as_str().to_string(),
                    reason: steve_core::gateway::HarnessUnavailableReason::CliTooOld,
                    detected_version: detected,
                    minimum_version: Some(min),
                },
            ))
            .into());
        }
        tried
    }
}

fn think_workspace() -> String {
    let workspace = steve_core::stats::current_tag().workspace_id;
    if workspace.is_empty() {
        steve_store::WS.to_string()
    } else {
        workspace
    }
}

async fn next_think_news(
    news: &mut mpsc::UnboundedReceiver<News>,
    deadline: tokio::time::Instant,
) -> Result<Option<News>, tokio::time::error::Elapsed> {
    tokio::time::timeout_at(deadline, news.recv()).await
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    fn report(
        id: &str,
        measurement: Measurement,
        output: Option<u64>,
        cost: Option<&str>,
    ) -> UsageReport {
        UsageReport {
            report_id: id.into(),
            model: None,
            meter_epoch: Epoch::new("meter").unwrap(),
            scope: UsageScope::Main,
            measurement,
            tokens: Tokens {
                output,
                ..Default::default()
            },
            context_used: None,
            context_limit: None,
            cost: cost.map(|decimal| Money {
                decimal: decimal.into(),
                currency: "USD".into(),
            }),
        }
    }

    #[test]
    fn cumulative_cost_is_replaced_and_final_tokens_keep_that_cost() {
        let end = report("end", Measurement::Final, Some(20), None);
        let rows = normalized_usage(
            [
                report("one", Measurement::Cumulative, None, Some("0.1")),
                report("two", Measurement::Cumulative, None, Some("0.2")),
                end.clone(),
                end,
                report("stale", Measurement::Cumulative, Some(2), Some("0.1")),
            ],
            "model",
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].model.as_deref(), Some("model"));
        assert_eq!(rows[0].tokens.output, Some(20));
        assert_eq!(rows[0].cost.as_ref().unwrap().decimal, "0.2");
    }

    #[test]
    fn deltas_add_but_final_usage_replaces_them_and_other_epochs_remain() {
        let mut restart = report("restart", Measurement::Final, Some(3), Some("0.03"));
        restart.meter_epoch = Epoch::new("next").unwrap();
        let rows = normalized_usage(
            [
                report("d1", Measurement::Delta, Some(4), Some("0.1")),
                report("d2", Measurement::Delta, Some(6), Some("0.2")),
                report("f", Measurement::Final, Some(12), Some("0.25")),
                restart,
            ],
            "model",
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].tokens.output, Some(12));
        assert_eq!(rows[0].cost.as_ref().unwrap().decimal, "0.25");
        assert_eq!(rows[1].tokens.output, Some(3));
        let deltas = normalized_usage(
            [
                report("d1", Measurement::Delta, Some(4), None),
                report("d2", Measurement::Delta, Some(6), None),
            ],
            "model",
        );
        assert_eq!(deltas[0].tokens.output, Some(10));
    }

    #[test]
    fn all_scope_does_not_double_the_main_loop() {
        let mut all = report("all", Measurement::Final, Some(25), None);
        all.scope = UsageScope::All;
        let rows = normalized_usage(
            [
                report("main", Measurement::Final, Some(20), Some("0.2")),
                all,
            ],
            "model",
        );
        assert_eq!(rows.iter().filter_map(|r| r.tokens.output).sum::<u64>(), 25);
        assert_eq!(rows.iter().filter_map(|r| r.cost.as_ref()).count(), 1);
    }
}

/// A file of a research job's prompt: an attachment the Node fetches into the run's files.
#[derive(Debug, Clone)]
pub struct ResearchFile {
    pub id: String,
    /// The plain name it goes by there (one segment, unique in the job).
    pub name: String,
    /// Attached to the message the question follows up on.
    pub earlier: bool,
}

/// One research attempt (one model) as a job: what the Hub's research policy chose for it
/// (`steve_research::plan`), with the run's directories as the Node's roots.
#[derive(Debug, Clone)]
pub struct ResearchAttempt {
    /// The `thread_runs` row it serves (Steve's tools answer it only while that run is running).
    pub run: String,
    pub workspace: String,
    /// `claude-code` or `codex`.
    pub harness: String,
    /// `""`: Codex's own default.
    pub model: String,
    pub effort: Option<steve_types::ReasoningEffort>,
    pub prompt: String,
    /// The harness session to continue (`--resume`).
    pub resume: Option<String>,
    pub files: Vec<ResearchFile>,
    pub cwd: Option<RootPath>,
    pub readable: Vec<RootPath>,
    pub budget: ResearchBudget,
    pub sandbox: SandboxRequirement,
    /// The run acts with the user's full access (permission mode full_access) instead of only reading.
    pub full: bool,
    /// Steve's read-only research tools are offered.
    pub steve_tools: bool,
    /// The run's one deadline (ms since the epoch), the same for all of its attempts.
    pub deadline: i64,
}

/// The tool grant of a research job: the read-only research tools of its thread run.
pub const RESEARCH_GRANT: &str = "research";

/// The tool grant of an async Steve Bot-dispatch think job: only `steve_bots_list` and `steve_nodes_list`.
pub const DISPATCH_GRANT: &str = "dispatch";

impl NodeRuntime {
    /// Commits a research job (one attempt, `a.model` only) with its `start_job`. As with a think
    /// job, the caller's waiter is registered first, and a caller gone before the commit has its job
    /// stopped right away.
    fn start_research_in(
        &self,
        attempt: &str,
        a: &ResearchAttempt,
        account: &steve_core::stats::AttemptAccount,
        standalone: bool,
    ) -> Result<(), StoreError> {
        self.running()?;
        self.owners_work_in(&a.workspace)?;
        let (prompt, earlier) = self.research_prompt(a)?;
        let job = uid("job");
        let op = format!("op_{attempt}");
        let spec = JobSpec {
            job: idv(job.clone())?,
            run: RunSpec {
                attempt: idv(attempt.to_string())?,
                choice: HarnessChoice {
                    harness: a.harness.clone(),
                    model: (!a.model.is_empty()).then(|| a.model.clone()),
                    effort: a.effort.clone(),
                },
                directory: RunDirectory::Scratch,
                prompt,
                policy: ExecutionPolicy {
                    revision: idv("research")?,
                    permissions: if a.full {
                        PermissionMode::FullAccess
                    } else {
                        PermissionMode::Plan
                    },
                    sandbox: a.sandbox.clone(),
                    readable: vec![],
                    network: NetworkScope::Unrestricted,
                    tools: idv(RESEARCH_GRANT)?,
                },
                limits: Limits {
                    deadline: Timestamp(a.deadline),
                    offline_until: Timestamp(a.deadline),
                    max_output_bytes: 256 << 20,
                    max_tokens: None,
                    max_cost: None,
                },
                continuation: a
                    .resume
                    .as_ref()
                    .map(|s| ResumeHandle::new(s.clone()))
                    .transpose()
                    .map_err(conflict)?,
            },
            work: JobWork::Research(ResearchJob {
                cwd: a.cwd.clone(),
                readable: a.readable.clone(),
                budget: a.budget,
                steve_tools: a.steve_tools,
                earlier,
            }),
        };
        spec.check().map_err(|e| conflict(e.safe_detail))?;
        let exec = ExecutionRef::Job {
            job: spec.job.clone(),
            attempt: spec.run.attempt.clone(),
        };
        let (req, digest) = self.command(&op, spec.clone())?;
        self.write(|tx| {
            job_commands::create_job_in(
                tx,
                &jobs::NewJob {
                    id: &job,
                    kind: jobs::JobKind::Research,
                    purpose: "research",
                    workspace: &a.workspace,
                    node: self.node_id.as_str(),
                    thread_run: Some(&a.run),
                },
                &jobs::NewJobAttempt {
                    id: attempt,
                    ordinal: 0,
                    model: &a.model,
                    operation: &op,
                    execution: &serde_json::to_value(&exec).map_err(conflict)?,
                    spec: &serde_json::to_value(&spec).map_err(conflict)?,
                    digest: &digest,
                },
                &jobs::StartJob {
                    request: &req,
                    digest: &digest,
                },
                self.clock.now(),
            )?;
            self.store
                .stats()
                .gateway_link_job(attempt, &account.id, standalone)?;
            Ok(())
        })?;
        if !self.jobs.has(attempt) {
            self.stop_job(attempt);
        }
        self.wake_send.notify_one();
        Ok(())
    }

    /// Validate research attachments and retain their prompt order and earlier-message paths.
    fn research_prompt(&self, a: &ResearchAttempt) -> Result<(Vec<Part>, Vec<String>), StoreError> {
        let mut prompt = vec![Part::Text {
            text: a.prompt.clone(),
        }];
        let mut earlier = vec![];
        for f in &a.files {
            let row = self
                .store
                .files()
                .get(&f.id)?
                .ok_or_else(|| conflict(format!("attachment {} is gone", f.id)))?;
            if row.workspace_id != a.workspace || row.size < 0 {
                return Err(conflict("attachments of another workspace"));
            }
            let name = format!("{ATTACHMENTS_DIR}{}", f.name);
            if f.earlier {
                earlier.push(name.clone());
            }
            prompt.push(Part::File {
                artifact: ArtifactRef {
                    id: idv(row.id.clone())?,
                    sha256: idv(format!("sha256:{}", row.sha256))?,
                    size: row.size as u64,
                    mime: row.mime.clone(),
                },
                name,
            });
        }
        Ok((prompt, earlier))
    }

    /// Starts one research attempt as a job on this Node. Its news come through the handle until
    /// its end; dropping the handle before then cancels the job.
    pub async fn start_research(
        self: &Arc<Self>,
        a: ResearchAttempt,
    ) -> Result<ResearchJobRun, String> {
        let standalone = steve_core::stats::current_call().is_none();
        let call = match steve_core::stats::current_call() {
            Some(c) => c,
            None => steve_core::stats::CallAccount::begin(
                &self.store,
                &steve_core::stats::CallTag {
                    purpose: "research",
                    workspace_id: a.workspace.clone(),
                    item_id: steve_core::stats::current_tag().item_id,
                },
            )
            .map_err(|e| e.to_string())?,
        };
        let account = call
            .attempt(&a.harness, &a.model)
            .map_err(|e| e.to_string())?;
        let attempt = uid("ja");
        let news = self.jobs.add(&attempt);
        let mut waiting = Waiting {
            runtime: self.clone(),
            attempt: attempt.clone(),
            armed: true,
        };
        let (rt, at) = (self.clone(), attempt);
        match tokio::task::spawn_blocking(move || {
            rt.start_research_in(&at, &a, &account, standalone)
        })
        .await
        {
            Ok(Ok(())) => Ok(ResearchJobRun {
                news,
                waiting,
                cancelled: false,
            }),
            Ok(Err(e)) => {
                waiting.armed = false;
                Err(e.to_string())
            }
            Err(e) => Err(e.to_string()),
        }
    }
}

/// A research attempt running as a job on the Node, for its caller.
pub struct ResearchJobRun {
    news: mpsc::UnboundedReceiver<News>,
    waiting: Waiting,
    cancelled: bool,
}

impl ResearchJobRun {
    /// A disconnected coordinator cannot confirm the attempt's end. The caller keeps its text
    /// and drops the still-armed handle, leaving cancellation for durable reconciliation.
    pub fn unavailable(&self) -> Result<bool, String> {
        let runtime = &self.waiting.runtime;
        if runtime.is_stopped() {
            return Ok(true);
        }
        runtime
            .store
            .read(|r| job_commands::unavailable(r, &self.waiting.attempt))
            .map_err(|e| e.to_string())
    }

    /// What the Node said next; after [`News::End`] nothing more comes. `None`: the coordinator
    /// went away without telling the end.
    pub async fn next(&mut self) -> Option<News> {
        let n = self.news.recv().await;
        if matches!(n, Some(News::End(_))) {
            self.waiting.armed = false;
        }
        n
    }

    /// Asks the Node to stop the attempt (once); its end still comes through [`Self::next`].
    pub fn cancel(&mut self) {
        if self.cancelled || !self.waiting.armed {
            return;
        }
        self.cancelled = true;
        let (rt, attempt) = (self.waiting.runtime.clone(), self.waiting.attempt.clone());
        tokio::task::spawn_blocking(move || rt.stop_job(&attempt));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_refused_on_a_node_is_the_typed_error_of_an_in_process_run() {
        let refused = ended(
            Outcome::Failed,
            "error",
            Some(
                NodeReason::tool_refused("any localized detail")
                    .for_gateway(GatewayFailure::NeedsTools),
            ),
        );
        assert!(matches!(
            call_error(&refused, None),
            OneShotError::ToolRefused
        ));
        let other = ended(
            Outcome::Failed,
            "error",
            Some(Error::new(
                Code::Internal,
                "read-only policy refused a tool",
            )),
        );
        assert!(matches!(
            call_error(&other, None),
            OneShotError::Harness { .. }
        ));
    }

    #[tokio::test]
    async fn dispatch_preflight_requires_think_steve_tools_capability_and_mcp_http() {
        use steve_core::gateway::CallSpec;
        use steve_node_api::testkit::FakeNode;
        use steve_node_api::{
            AdapterInfo, AdapterStatus, FEATURE_THINK_STEVE_TOOLS, HarnessCapability,
        };

        struct NoopDomain;
        impl NodeDomain for NoopDomain {
            fn turn_ended(&self, _: &str, _: Option<&str>, _: &str, _: Option<String>) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), steve_store::NoPublisher).unwrap();
        let node = FakeNode::new("local");
        let make_harness = |mcp_http: bool| HarnessCapability {
            name: "antigravity".into(),
            version: "1.0.0".into(),
            sessions: true,
            jobs: true,
            models: vec!["gemini-3.8-flash".into()],
            resume: true,
            cancel: true,
            permissions: true,
            images: false,
            read_attached: false,
            enforcement: vec![],
            adapter: Some(AdapterInfo {
                title: "Antigravity".into(),
                builtin: true,
                status: AdapterStatus::Ready,
                error: None,
                version: Some("1.0.0".into()),
                load_session: true,
                list_sessions: false,
                mcp_http,
                embedded_context: false,
                auth: vec![],
                install_hint: None,
                system_prompt: true,
                session: None,
                session_error: None,
                session_auth_required: Some(false),
                execution_modes: None,
                resume_command: None,
                fork_command: None,
                capabilities: None,
                missing_command: None,
                minimum_cli_version: None,
                cli_requirement_met: None,
            }),
            setup: None,
        };
        let rt = NodeRuntime::new(store, node.clone(), Arc::new(NoopDomain));
        let print = NodePrint {
            runtime: rt,
            data_dir: dir.path().to_path_buf(),
        };
        let tools = ThinkTools::Dispatch;
        let call = OneCall {
            prompt: "pick a bot",
            spec: CallSpec {
                purpose: "dispatch",
                required_tools: &tools,
                auth_scope: &tools,
                deadline: tokio::time::Instant::now() + Duration::from_secs(30),
            },
            harness: "antigravity",
            images: &[],
        };

        // 1. Old Node lacking FEATURE_THINK_STEVE_TOOLS must fail explicitly with LocalNodeUpdating.
        node.set_harnesses(vec![make_harness(true)]);
        node.set_features(vec![]);
        let err = print.preflight(&call).await.unwrap_err();
        assert!(
            matches!(
                err,
                steve_core::CoreError::Gateway(GatewayError::LocalNodeUpdating)
            ),
            "old node without feature must fail with LocalNodeUpdating, got {err:?}"
        );

        // 2. Node with feature but harness lacking mcp_http must fail with MissingCapability.
        node.set_features(vec![FEATURE_THINK_STEVE_TOOLS.to_owned()]);
        node.set_harnesses(vec![make_harness(false)]);
        let err = print.preflight(&call).await.unwrap_err();
        assert!(
            matches!(
                err,
                steve_core::CoreError::Gateway(GatewayError::MissingCapability)
            ),
            "harness without mcp_http must fail with MissingCapability, got {err:?}"
        );

        // 3. Node with feature + ready harness with mcp_http succeeds.
        node.set_harnesses(vec![make_harness(true)]);
        print.preflight(&call).await.unwrap();
    }

    #[tokio::test]
    async fn tool_free_preflight_blocks_outdated_unauthenticated_and_missing_harnesses() {
        use std::sync::Arc;
        use std::time::Duration;
        use steve_core::gateway::{
            CallSpec, GatewayError, HarnessUnavailableReason, OneCall, OneModel, ThinkTools,
        };
        use steve_node_api::testkit::FakeNode;
        use steve_node_api::{
            AdapterInfo, AdapterStatus, ComponentStatus, HarnessCapability, HarnessComponent,
            HarnessSetup, SetupState,
        };
        use steve_store::Store;

        struct NoopDomain;
        impl NodeDomain for NoopDomain {
            fn turn_ended(&self, _: &str, _: Option<&str>, _: &str, _: Option<String>) {}
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), steve_store::NoPublisher).unwrap();
        let node = FakeNode::new("local");
        let rt = NodeRuntime::new(store, node.clone(), Arc::new(NoopDomain));
        let print = NodePrint {
            runtime: rt,
            data_dir: dir.path().to_path_buf(),
        };
        let tools = ThinkTools::None;
        let call = OneCall {
            prompt: "route this message",
            spec: CallSpec {
                purpose: "route",
                required_tools: &tools,
                auth_scope: &tools,
                deadline: tokio::time::Instant::now() + Duration::from_secs(30),
            },
            harness: "claude-code",
            images: &[],
        };

        let base_adapter = || AdapterInfo {
            title: "Claude Code".into(),
            builtin: true,
            status: AdapterStatus::Ready,
            error: None,
            version: Some("0.112.0".into()),
            load_session: true,
            list_sessions: false,
            mcp_http: true,
            embedded_context: false,
            auth: vec![],
            install_hint: None,
            system_prompt: true,
            session: None,
            session_error: None,
            session_auth_required: None,
            execution_modes: None,
            resume_command: None,
            fork_command: None,
            capabilities: None,
            missing_command: None,
            minimum_cli_version: None,
            cli_requirement_met: None,
        };
        let base_cap = |adapter: AdapterInfo, setup: Option<HarnessSetup>| HarnessCapability {
            name: "claude-code".into(),
            version: "2.1.326 (Claude Code)".into(),
            sessions: true,
            jobs: true,
            models: vec![],
            resume: true,
            cancel: true,
            permissions: true,
            images: true,
            read_attached: true,
            enforcement: vec![],
            adapter: Some(adapter),
            setup,
        };

        // 1. CLI too old reported structurally on AdapterInfo -> HarnessUnavailable(CliTooOld).
        let mut too_old = base_adapter();
        too_old.minimum_cli_version = Some("2.1.328".into());
        too_old.cli_requirement_met = Some(false);
        too_old.session_error = Some("too old: Update it to 2.1.328 or newer".into());
        node.set_harnesses(vec![base_cap(too_old, None)]);
        let err = print.preflight(&call).await.unwrap_err();
        match err {
            steve_core::CoreError::Gateway(GatewayError::HarnessUnavailable(u)) => {
                assert_eq!(u.reason, HarnessUnavailableReason::CliTooOld);
                assert_eq!(u.detected_version.as_deref(), Some("2.1.326"));
                assert_eq!(u.minimum_version.as_deref(), Some("2.1.328"));
            }
            other => panic!("expected CliTooOld, got {other:?}"),
        }

        // 2. Older Node sending only session_error without minimum_cli_version -> still CliTooOld.
        let mut legacy_too_old = base_adapter();
        legacy_too_old.session_error =
            Some("CLI is too old. Update it to 2.1.328 or newer.".into());
        node.set_harnesses(vec![base_cap(legacy_too_old, None)]);
        let err = print.preflight(&call).await.unwrap_err();
        assert!(matches!(
            err,
            steve_core::CoreError::Gateway(GatewayError::HarnessUnavailable(ref u))
                if u.reason == HarnessUnavailableReason::CliTooOld
                    && u.minimum_version.as_deref() == Some("2.1.328")
        ));

        // 3. Auth required -> AuthRequired.
        let mut auth = base_adapter();
        auth.session_auth_required = Some(true);
        auth.session_error = Some("adapter requires authentication".into());
        node.set_harnesses(vec![base_cap(auth, None)]);
        let err = print.preflight(&call).await.unwrap_err();
        assert!(matches!(
            err,
            steve_core::CoreError::Gateway(GatewayError::HarnessUnavailable(ref u))
                if u.reason == HarnessUnavailableReason::AuthRequired
        ));

        // 4. Component below static minimum -> ComponentTooOld.
        let setup = HarnessSetup {
            state: SetupState::Unavailable,
            components: vec![HarnessComponent {
                id: "sdk".into(),
                name: "SDK".into(),
                package: "@example/sdk".into(),
                version: Some("1.0.5".into()),
                minimum: Some("1.1.0".into()),
                requirement_met: Some(false),
                path: None,
                status: ComponentStatus::Installed,
                detected: None,
            }],
            can_install: false,
            blocked_reason: None,
            reason: None,
            help: None,
            error: None,
        };
        node.set_harnesses(vec![base_cap(base_adapter(), Some(setup))]);
        let err = print.preflight(&call).await.unwrap_err();
        assert!(matches!(
            err,
            steve_core::CoreError::Gateway(GatewayError::HarnessUnavailable(ref u))
                if u.reason == HarnessUnavailableReason::ComponentTooOld
                    && u.detected_version.as_deref() == Some("1.0.5")
                    && u.minimum_version.as_deref() == Some("1.1.0")
        ));

        // 5. Ready harness passes tool-free preflight.
        node.set_harnesses(vec![base_cap(base_adapter(), None)]);
        print.preflight(&call).await.unwrap();
    }
}
