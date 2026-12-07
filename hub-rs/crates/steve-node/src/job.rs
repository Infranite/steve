//! Think jobs: one Steve model call, a one-shot ACP call of the chosen harness adapter
//! ([`steve_acp::oneshot`]) with exactly one model, in a scratch directory of its own. The Hub chose
//! the model and keeps the fallback; a failing model ends the attempt as failed and nothing here
//! tries another.
//!
//! The harness leads its own process group, recorded in the journal before it runs on ([`procs`]),
//! so a cancel, a deadline or the Hub's abandon after a restart stops the whole group and proves it
//! gone. The draft streams as `message_started`/`text_delta` (a new message replaces the draft), the
//! usage is journaled as collected (including during cancellation), and the answer is the completion's text.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use steve_acp::StateDirRuntime;
use steve_acp::oneshot::{Image, OneShotError};
use steve_confine as steve_research_sandbox;
use steve_node_api::*;
use tokio::sync::Notify;

use crate::journal::Tx;
use crate::procs::{self, Stopped};
use crate::{Inner, emit_all, now};

/// The key a job attempt's process group is recorded under (the journal keeps groups by session).
pub(crate) fn group_key(attempt: &AttemptId) -> SessionId {
    SessionId::new(derived_id("job", attempt.as_str())).expect("derived id")
}

/// The attempt's own scratch directory under the Node's home.
fn scratch(inner: &Inner, attempt: &AttemptId) -> PathBuf {
    use sha2::Digest as _;
    let h = hex::encode(sha2::Sha256::digest(attempt.as_str().as_bytes()));
    inner.cfg.home.join("jobs").join(&h[..32])
}

/// Stops the recorded group of a job attempt (if any) and forgets it once it is gone.
pub(crate) async fn stop_group(inner: &Inner, key: &SessionId) -> Stopped {
    let p = match inner.j.read(|t| t.proc_of(key)) {
        Ok(Some(p)) => p,
        Ok(None) => return Stopped::Gone,
        Err(_) => return Stopped::Uncertain,
    };
    let s = procs::stop(p.pgid, p.started).await;
    if s.gone() && inner.j.tx(|t| t.drop_proc(key, p.pgid)).is_err() {
        return Stopped::Uncertain;
    }
    s
}

/// Why the Node stopped an attempt before the harness ended it.
enum Stop {
    /// It ends with this outcome and error (`None`: a cancel).
    End(Outcome, Option<Error>, &'static str),
    /// The Node shuts down: the attempt stays open and is `unknown` at the next start.
    Shutdown,
}

/// What the model has written so far, as events went out.
#[derive(Default)]
struct Draft {
    /// The number of the adapter's current message.
    current: Option<u32>,
    /// Messages started (for their ids).
    n: u32,
    text: String,
}

/// Runs the accepted think job `spec` under operation `op` to its end (or to the Node's shutdown).
pub(crate) async fn run(inner: Arc<Inner>, op: OperationId, spec: JobSpec, cancel: Arc<Notify>) {
    let exec = ExecutionRef::Job {
        job: spec.job.clone(),
        attempt: spec.run.attempt.clone(),
    };
    let budget_epoch = inner.j.budget_epoch();
    let key = group_key(&spec.run.attempt);
    let dir = scratch(&inner, &spec.run.attempt);
    let group: Mutex<Option<(i64, Option<u64>)>> = Mutex::new(None);
    let output = AtomicU64::new(0);
    let broken = AtomicBool::new(false);
    let draft = Mutex::new(Draft::default());
    // Final reports survive a failed streaming write and the dropping of a cancelled call's
    // return value. They join the retryable terminal transaction if still uncommitted.
    let pending_usage = Mutex::new(Vec::<UsageReport>::new());
    let phase = Mutex::new(None);
    let lim = spec.run.limits.clone();

    let spawned = |pid: u32| record_job_group(&inner, &key, &group, pid);
    let on_message = |m: u32, text: &str| {
        record_draft(&inner, &exec, &draft, &output, &broken, m, text);
    };
    let stop_execution = Notify::new();
    let work = async {
        let prepared = tokio::select! {
            biased;
            _ = stop_execution.notified() => return Err(Error::new(Code::Internal, "cancelled during preparation")),
            result = prepare(&inner, &exec, &spec, &dir) => result,
        };
        let (images, message) = match prepared {
            Ok(x) => x,
            Err(e) => return Err(e),
        };
        Ok(acp_think(
            &inner,
            &spec,
            &dir,
            &message,
            &images,
            &spawned,
            &on_message,
            &pending_usage,
            &phase,
            &stop_execution,
            &broken,
        )
        .await)
    };
    let stop = async {
        loop {
            if let Some(s) = why_stop(&inner, &op, &lim, &output, &broken, budget_epoch) {
                return s;
            }
            tokio::select! {
                _ = cancel.notified() => return Stop::End(Outcome::Cancelled, None, "cancelled"),
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    };
    // boxed, so the run (and its process handle) can go before its directory does
    let mut work = Box::pin(work);
    let ended = tokio::select! {
        biased;
        s = stop => Err(match s {
            Stop::End(Outcome::TimedOut, Some(error), why) => Stop::End(
                Outcome::TimedOut,
                Some(error.for_gateway(GatewayFailure::Timeout {
                    phase: GatewayPhase::timeout(*phase.lock().unwrap(), TimeoutPhase::Queue),
                })),
                why,
            ),
            other => other,
        }),
        r = &mut work => Ok(r),
    };
    // Do not drop a stopped ACP run: it owns source settlement and the Final callback.
    // Preparation has the same stop signal, so cancellation cannot start a new adapter later.
    if ended.is_err() {
        stop_execution.notify_one();
        let _ = (&mut work).await;
    }
    let recorded = *group.lock().unwrap();
    let stopped = match recorded {
        None => Stopped::Gone,
        // Settlement may have taken seconds since the leader exited. Recheck the recorded
        // birth identity; a bare PGID is no longer proof that a newly appearing group is ours.
        Some((pgid, started)) => {
            let mut state = procs::stop(pgid, started).await;
            let until = tokio::time::Instant::now() + procs::GONE_WAIT;
            while !state.gone() && tokio::time::Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(20)).await;
                state = procs::state(pgid, started);
            }
            state
        }
    };
    drop(work);
    let _ = std::fs::remove_dir_all(&dir);
    let pending_usage = pending_usage.lock().unwrap().clone();
    complete_think(
        ThinkAttempt {
            inner: &inner,
            op: &op,
            exec: &exec,
            key: &key,
            budget_epoch,
        },
        recorded,
        stopped,
        ended,
        pending_usage,
    )
    .await;
}

/// Record the born process before the gated think harness is allowed to proceed.
fn record_job_group(
    inner: &Inner,
    key: &SessionId,
    group: &Mutex<Option<(i64, Option<u64>)>>,
    pid: u32,
) -> bool {
    let pid = pid as i64;
    let started = procs::start_time(pid);
    let ok = inner
        .j
        .tx(|t| t.put_proc(key, pid, 0, inner.incarnation, "job", started))
        .is_ok();
    if ok {
        *group.lock().unwrap() = Some((pid, started));
    }
    ok
}

/// Journal a message replacement or suffix before waking the event sender.
fn record_draft(
    inner: &Inner,
    exec: &ExecutionRef,
    draft: &Mutex<Draft>,
    output: &AtomicU64,
    broken: &AtomicBool,
    m: u32,
    text: &str,
) {
    let mut d = draft.lock().unwrap();
    let mut evs = vec![];
    if d.current != Some(m) || !text.starts_with(d.text.as_str()) {
        d.current = Some(m);
        d.n += 1;
        d.text.clear();
        evs.push(EventBody::MessageStarted {
            message: message_id(exec, d.n),
            block: "b0".into(),
            role: Role::Assistant,
        });
    }
    let add = &text[d.text.len()..];
    if !add.is_empty() {
        evs.push(EventBody::TextDelta {
            message: message_id(exec, d.n),
            block: "b0".into(),
            utf8_offset: d.text.len() as u64,
            text: add.to_string(),
        });
        output.fetch_add(add.len() as u64, Ordering::SeqCst);
        d.text = text.to_string();
    }
    let evs = evs
        .into_iter()
        .map(|b| (Subject::Execution(exec.clone()), b))
        .collect();
    if let Err(error) = inner.j.events(evs, None) {
        event_failed(inner, broken, &error);
    }
    inner.wake.notify_one();
}

struct ThinkAttempt<'a> {
    inner: &'a Inner,
    op: &'a OperationId,
    exec: &'a ExecutionRef,
    key: &'a SessionId,
    budget_epoch: u64,
}

/// Translate the settled attempt and retained Final reports into its terminal transaction.
async fn complete_think(
    attempt: ThinkAttempt<'_>,
    recorded: Option<(i64, Option<u64>)>,
    stopped: Stopped,
    ended: Result<ApiResult<Ran>, Stop>,
    pending_usage: Vec<UsageReport>,
) {
    let ThinkAttempt {
        inner,
        op,
        exec,
        key,
        budget_epoch,
    } = attempt;
    let gone = stopped.gone();
    let completion = match ended {
        Err(Stop::Shutdown) => {
            if gone && let Some((pgid, _)) = recorded {
                let _ = inner.j.tx(|t| t.drop_proc(key, pgid));
            }
            return;
        }
        _ if !gone => {
            return finish(inner, |t| unknown(inner, t, op, "the harness did not stop")).await;
        }
        Err(Stop::End(outcome, error, stop_reason)) => Completion {
            outcome,
            stop_reason: stop_reason.into(),
            error,
            ..ended_with(Outcome::Cancelled, "")
        },
        Ok(Err(e)) => Completion {
            error: Some(e),
            ..ended_with(Outcome::Failed, "error")
        },
        Ok(Ok(mut ran)) => {
            ran.usage.extend(pending_usage);
            return end(inner, op, exec, key, recorded, ran, budget_epoch).await;
        }
    };
    let before = pending_usage
        .into_iter()
        .map(|report| EventBody::Usage { report })
        .collect();
    end_with(
        inner,
        op,
        exec,
        key,
        recorded,
        completion,
        before,
        budget_epoch,
    )
    .await;
}

/// What the adapter ended the call with: its answer or error, how it stopped (ACP's
/// `stopReason`), and the usage it reported either way.
struct Ran {
    reply: Result<String, OneShotError>,
    stop_reason: String,
    usage: Vec<UsageReport>,
}

/// Exact read-only Steve MCP tools permitted during a dispatch Think job (`ThinkJob::steve_tools`).
const DISPATCH_STEVE_TOOLS: &[&str] = &["steve_bots_list", "steve_nodes_list"];

/// The think job as a one-shot ACP call. The prompt's stable head goes as the session's system
/// prompt where the adapter takes one; without tools the harness's own tools are off where it
/// declares how.
async fn acp_think(
    inner: &Inner,
    spec: &JobSpec,
    dir: &Path,
    message: &str,
    images: &[Image],
    spawned: &(dyn Fn(u32) -> bool + Send + Sync),
    on_message: &(dyn Fn(u32, &str) + Send + Sync),
    pending_usage: &Mutex<Vec<UsageReport>>,
    phase: &Mutex<Option<GatewayPhase>>,
    stop_execution: &Notify,
    broken: &AtomicBool,
) -> Ran {
    use crate::acp_job::OneShotError;
    use serde_json::json;

    let failed = |error| Ran {
        reply: Err(error),
        stop_reason: "error".into(),
        usage: vec![],
    };
    let JobWork::Think(think) = &spec.work else {
        return failed(OneShotError::Failed("not a think job".into()));
    };
    let mut prompt = vec![json!({"type": "text", "text": message})];
    prompt.extend(images.iter().map(steve_acp::oneshot::image_block));
    let properties = inner.cfg.acp.adapter_properties(&spec.run.choice.harness);
    if think.tools == ThinkToolMode::ReadAttached && !properties.read_attached {
        return failed(OneShotError::ToolRefused);
    }
    let sandbox = match think_sandbox(inner, dir, &properties) {
        Ok(sandbox) => sandbox,
        Err(error) => return failed(error),
    };
    let state = Mutex::new((None::<String>, 0u32, String::new()));
    let event = |ev: EventBody| {
        if let EventBody::GatewayProgress { phase: next } = &ev {
            *phase.lock().unwrap() = Some(*next);
        }
        record_think_event(inner, spec, &state, on_message, pending_usage, broken, ev);
    };
    let wrap = crate::acp_job::wrap(
        sandbox.as_ref(),
        properties.nested_sandbox.then_some(&inner.confine),
        Some(dir),
        &inner.cfg.acp.user_home,
        &properties.outer_sandbox_args,
    );
    let exec = ExecutionRef::Job {
        job: spec.job.clone(),
        attempt: spec.run.attempt.clone(),
    };
    let mcp_servers = if think.steve_tools {
        let Some(url) = inner.tools_url.lock().unwrap().clone() else {
            return failed(OneShotError::Failed(
                "Node tools server unavailable for think job".into(),
            ));
        };
        let token = inner.tools.job_token(&exec);
        json!([{
            "type": "http",
            "name": "steve",
            "url": url,
            "headers": [{ "name": "Authorization", "value": format!("Bearer {token}") }]
        }])
    } else {
        json!([])
    };
    let req = crate::acp_job::Request {
        cfg: &inner.cfg.acp,
        harness: &spec.run.choice.harness,
        cwd: dir,
        model: spec.run.choice.model.as_deref(),
        effort: spec.run.choice.effective_effort(),
        resume: None,
        head: think.instructions.as_deref(),
        tools_off: think.tools == ThinkToolMode::None,
        mode: PermissionMode::Plan,
        prompt,
        mcp_servers,
        wrap: Some(&wrap),
        timeout: Duration::from_millis((spec.run.limits.deadline.0 - now()).max(0) as u64),
        prefix: spec.run.attempt.as_str(),
        on_session: None,
        max_output_bytes: spec.run.limits.max_output_bytes,
        on_activity: None,
        emit_thoughts: false,
        allow_steve_mcp_tools: if think.steve_tools {
            DISPATCH_STEVE_TOOLS
        } else {
            &[]
        },
    };
    let ran =
        crate::acp_job::run_cancellable(req, spawned, &event, stop_execution.notified()).await;
    if think.steve_tools {
        inner.tools.revoke_job(&exec);
    }
    match ran {
        Ok(out) => Ran {
            reply: Ok(out.text),
            stop_reason: out.stop_reason,
            usage: vec![],
        },
        Err(e) => Ran {
            reply: Err(e),
            stop_reason: "error".into(),
            usage: vec![],
        },
    }
}

/// Build only the declared read-only sandbox and the directories the harness may write.
fn think_sandbox(
    inner: &Inner,
    dir: &Path,
    properties: &steve_harness_spec::AdapterProperties,
) -> Result<Option<crate::acp_job::ReadonlySandbox>, OneShotError> {
    let state_dirs = properties
        .state
        .as_ref()
        .map(|st| st.ambient_dirs(&inner.cfg.acp.user_home))
        .unwrap_or_default();
    let writable: Vec<PathBuf> = std::iter::once(dir.to_path_buf())
        .chain(state_dirs)
        .flat_map(|p| {
            let real = steve_research::guard::resolve(&p);
            if real == p { vec![p] } else { vec![p, real] }
        })
        .collect();
    if let Err(e) = std::fs::create_dir_all(dir.join("tmp")) {
        return Err(OneShotError::Io(e));
    }
    // Keep the existing Auto sandbox policy: use the adapter's own read-only sandbox where
    // declared, otherwise apply the host's read-only wrapper when the platform provides it.
    Ok(
        if !properties.self_read_only
            && properties.nested_sandbox
            && steve_research_sandbox::available()
        {
            if cfg!(target_os = "macos") {
                let Some(profile) = steve_research_sandbox::readonly_profile(&writable) else {
                    return Err(OneShotError::Failed(
                        "invalid read-only sandbox paths".into(),
                    ));
                };
                // and the control plane out of reach, after the profile's own allows ([`crate::confine`])
                let profile = format!(
                    "{profile}{}",
                    inner.confine.seatbelt_rules().unwrap_or_default()
                );
                let path = dir.join("readonly.sb");
                if let Err(e) = std::fs::write(&path, profile) {
                    return Err(OneShotError::Io(e));
                }
                Some(crate::acp_job::ReadonlySandbox::Seatbelt(path))
            } else {
                Some(crate::acp_job::ReadonlySandbox::Bwrap {
                    dir: dir.to_path_buf(),
                    writable: writable.clone(),
                })
            }
        } else {
            None
        },
    )
}

/// Preserve draft identity, diagnostics and retryable Final usage from one ACP event.
fn record_think_event(
    inner: &Inner,
    spec: &JobSpec,
    state: &Mutex<(Option<String>, u32, String)>,
    on_message: &(dyn Fn(u32, &str) + Send + Sync),
    pending_usage: &Mutex<Vec<UsageReport>>,
    broken: &AtomicBool,
    ev: EventBody,
) {
    let mut state = state.lock().unwrap();
    match ev {
        EventBody::MessageStarted {
            message,
            role: Role::Assistant,
            ..
        } => {
            state.0 = Some(message);
            state.1 += 1;
            state.2.clear();
        }
        EventBody::TextDelta { message, text, .. }
            if state.0.as_deref() == Some(message.as_str()) =>
        {
            state.2.push_str(&text);
            on_message(state.1, &state.2);
        }
        progress @ (EventBody::Diagnostic { .. } | EventBody::GatewayProgress { .. }) => {
            let exec = ExecutionRef::Job {
                job: spec.job.clone(),
                attempt: spec.run.attempt.clone(),
            };
            if let Err(error) = inner
                .j
                .events(vec![(Subject::Execution(exec), progress)], None)
            {
                event_failed(inner, broken, &error);
            }
            inner.wake.notify_one();
        }
        tool @ EventBody::ToolChanged { .. } if matches!(&spec.work, JobWork::Think(t) if t.steve_tools) =>
        {
            let exec = ExecutionRef::Job {
                job: spec.job.clone(),
                attempt: spec.run.attempt.clone(),
            };
            if let Err(error) = inner.j.events(vec![(Subject::Execution(exec), tool)], None) {
                event_failed(inner, broken, &error);
            }
            inner.wake.notify_one();
        }
        EventBody::Usage { report } => {
            let id = report.report_id.clone();
            pending_usage.lock().unwrap().push(report.clone());
            let exec = ExecutionRef::Job {
                job: spec.job.clone(),
                attempt: spec.run.attempt.clone(),
            };
            if let Err(error) = inner.j.events(
                vec![(Subject::Execution(exec), EventBody::Usage { report })],
                None,
            ) {
                event_failed(inner, broken, &error);
            } else {
                pending_usage.lock().unwrap().retain(|r| r.report_id != id);
            }
            inner.wake.notify_one();
        }
        _ => {}
    }
}

/// The id of the attempt's `n`th message.
fn message_id(exec: &ExecutionRef, n: u32) -> String {
    format!("{}.m{n}", exec.attempt())
}

/// The prompt as the harness gets it: its files placed in the scratch directory at the names the
/// prompt uses, its images as bytes, its text as the message.
async fn prepare(
    inner: &Arc<Inner>,
    exec: &ExecutionRef,
    spec: &JobSpec,
    dir: &Path,
) -> ApiResult<(Vec<Image>, String)> {
    let io = |e: std::io::Error| Error::new(Code::Internal, e.to_string());
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(io)?;
    let mut text = vec![];
    let mut images = vec![];
    for p in &spec.run.prompt {
        match p {
            Part::Text { text: t } => text.push(t.as_str()),
            Part::Image { artifact } => {
                let path = crate::fetch(inner, exec, artifact).await?;
                images.push(Image {
                    mime: artifact.mime.clone(),
                    bytes: std::fs::read(path).map_err(io)?,
                });
            }
            Part::File { artifact, name } => {
                // the name was checked when the job was taken: `.steve/attachments/<file>`
                let path = crate::fetch(inner, exec, artifact).await?;
                let to = dir.join(name);
                if let Some(parent) = to.parent() {
                    std::fs::create_dir_all(parent).map_err(io)?;
                }
                std::fs::copy(path, &to).map_err(io)?;
            }
            Part::Diff { .. } => {}
        }
    }
    Ok((images, text.join("\n\n")))
}

/// A local budget refusal stops this job; a journal IO failure faults the Node.
fn event_failed(inner: &Inner, broken: &AtomicBool, error: &Error) {
    match error.code {
        Code::Exhausted => broken.store(true, Ordering::SeqCst),
        Code::Internal => inner.fault(),
        // Journal event writes produce only Exhausted (budget) or Internal (storage).
        // Other API errors do not identify either condition and must not set their flags.
        _ => {}
    }
}

/// The Node stops the attempt: a cancel, its deadline, the Hub gone past the lease, its output
/// limit, a full or failing journal, or the Node shutting down.
fn why_stop(
    inner: &Inner,
    op: &OperationId,
    lim: &Limits,
    output: &AtomicU64,
    broken: &AtomicBool,
    budget_epoch: u64,
) -> Option<Stop> {
    let now = now();
    let hub_down = inner.hub_down_since().is_some_and(|since| since < now);
    let exhausted = |why: NodeStop| Some(Stop::End(Outcome::Cancelled, Some(why.error()), "error"));
    if inner.closed.load(Ordering::SeqCst) {
        Some(Stop::Shutdown)
    } else if inner
        .j
        .read(|t| t.op(op))
        .ok()
        .flatten()
        .is_some_and(|o| o.cancel.is_some())
    {
        Some(Stop::End(Outcome::Cancelled, None, "cancelled"))
    } else if now >= lim.deadline.0 {
        Some(Stop::End(
            Outcome::TimedOut,
            Some(NodeStop::Deadline.error()),
            "timeout",
        ))
    } else if hub_down && now >= lim.offline_until.0 {
        Some(Stop::End(
            Outcome::TimedOut,
            Some(NodeStop::HubUnreachable.error()),
            "timeout",
        ))
    } else if output.load(Ordering::SeqCst) > lim.max_output_bytes {
        Some(Stop::End(
            Outcome::Cancelled,
            Some(
                NodeStop::OutputLimit
                    .error()
                    .for_gateway(GatewayFailure::OutputLimit),
            ),
            "error",
        ))
    } else if broken.load(Ordering::SeqCst)
        || inner.over_limit()
        || inner.j.budget_epoch() != budget_epoch
    {
        exhausted(NodeStop::JournalBudget)
    } else if inner.faulted() {
        Some(Stop::End(
            Outcome::Failed,
            Some(NodeStop::JournalFails.error()),
            "error",
        ))
    } else {
        None
    }
}

fn ended_with(outcome: Outcome, stop_reason: &str) -> Completion {
    Completion {
        outcome,
        stop_reason: stop_reason.into(),
        error: None,
        result: vec![],
        continuation: None,
        transient: false,
        acted: false,
        job: None,
    }
}

/// The adapter's own end. A turn it ended (`end_turn`) succeeds with its answer; any other
/// `stopReason` it gave (`max_tokens`, `refusal`, `cancelled`) fails with that reason. A call that
/// failed is `timeout` or `error`, its `error.safe_detail` what the adapter said and `transient`
/// whether another try may succeed, so the Hub can put it in its own words.
async fn end(
    inner: &Inner,
    op: &OperationId,
    exec: &ExecutionRef,
    key: &SessionId,
    group: Option<(i64, Option<u64>)>,
    ran: Ran,
    budget_epoch: u64,
) {
    let completion = match ran.reply {
        Ok(text) if ran.stop_reason == "end_turn" => Completion {
            result: vec![Part::Text { text }],
            ..ended_with(Outcome::Succeeded, "end_turn")
        },
        Ok(_) => Completion {
            error: Some(Error::new(
                Code::Internal,
                format!("the harness stopped: {}", ran.stop_reason),
            )),
            ..ended_with(Outcome::Failed, &ran.stop_reason)
        },
        Err(e) => {
            let transient = e.transient();
            let (outcome, kind, error) = match e {
                OneShotError::OutputLimit => (
                    Outcome::Cancelled,
                    "error",
                    NodeStop::OutputLimit
                        .error()
                        .for_gateway(GatewayFailure::OutputLimit),
                ),
                OneShotError::Timeout(phase) => (
                    Outcome::TimedOut,
                    "timeout",
                    NodeStop::Deadline
                        .error()
                        .for_gateway(GatewayFailure::Timeout { phase }),
                ),
                OneShotError::ToolRefused => (
                    Outcome::Failed,
                    "error",
                    NodeReason::tool_refused(e.to_string()).for_gateway(GatewayFailure::NeedsTools),
                ),
                OneShotError::Unsupported(_) => (
                    Outcome::Failed,
                    "error",
                    Error::new(Code::Unsupported, e.to_string())
                        .for_gateway(GatewayFailure::Startup),
                ),
                OneShotError::Failed(_) | OneShotError::Io(_) => (
                    Outcome::Failed,
                    "error",
                    Error::new(Code::Internal, e.to_string()).for_gateway(GatewayFailure::Startup),
                ),
                _ => (
                    Outcome::Failed,
                    "error",
                    Error::new(Code::Internal, e.to_string()),
                ),
            };
            Completion {
                outcome,
                error: Some(error),
                transient,
                ..ended_with(outcome, kind)
            }
        }
    };
    let usage = ran
        .usage
        .into_iter()
        .map(|report| EventBody::Usage { report })
        .collect();
    end_with(inner, op, exec, key, group, completion, usage, budget_epoch).await;
}

/// The attempt's last events, its final state and `attempt_ended`, and its group forgotten, in one
/// transaction.
async fn end_with(
    inner: &Inner,
    op: &OperationId,
    exec: &ExecutionRef,
    key: &SessionId,
    group: Option<(i64, Option<u64>)>,
    completion: Completion,
    before: Vec<EventBody>,
    budget_epoch: u64,
) {
    finish(inner, |t| {
        let completion = inner
            .j
            .recorded_completion(budget_epoch, completion.clone());
        if let Some((pgid, _)) = group {
            t.drop_proc(key, pgid)?;
        }
        let state = Observed::Finished {
            outcome: completion.outcome,
            result: Some(OperationResult::Execution(completion.clone())),
            error: completion.error.clone(),
        };
        t.set_state(op, &state)?;
        let mut evs: Vec<_> = before
            .iter()
            .cloned()
            .map(|b| (Subject::Execution(exec.clone()), b))
            .collect();
        evs.push((
            Subject::Execution(exec.clone()),
            EventBody::AttemptEnded {
                completion: completion.clone(),
            },
        ));
        emit_all(inner, t, evs)
    })
    .await;
}

/// The attempt may still run (its group did not stop): it stays unknown, its group recorded, until
/// the Hub abandons it.
fn unknown(inner: &Inner, t: &Tx, op: &OperationId, why: &str) -> ApiResult<()> {
    let state = Observed::Unknown { reason: why.into() };
    t.set_state(op, &state)?;
    emit_all(
        inner,
        t,
        vec![(
            Subject::Operation {
                operation: op.clone(),
            },
            EventBody::OperationChanged {
                receipt: Receipt {
                    operation: op.clone(),
                    state,
                },
            },
        )],
    )
}

/// Writes the end, again until the journal takes it (the end of an attempt is always written).
async fn finish(inner: &Inner, f: impl Fn(&Tx) -> ApiResult<()> + Send + Sync) {
    loop {
        let r = inner.j.tx(&f);
        inner.wake.notify_one();
        match r {
            Ok(()) => return,
            Err(e) => {
                tracing::error!("job end: {e}");
                inner.fault();
                if inner.closed.load(Ordering::SeqCst) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

#[cfg(test)]
mod recording_tests {
    use super::*;
    use crate::{LocalNode, NodeConfig, PolicyCeiling, Storage};

    #[tokio::test]
    async fn local_event_errors_distinguish_journal_budget_from_io_failure() {
        for code in [Code::Exhausted, Code::Internal, Code::Busy] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let node = LocalNode::open(NodeConfig {
                node: NodeId::new("test").unwrap(),
                home: root.join("node"),
                acp: steve_acp::AcpConfig {
                    declared: Default::default(),
                    adapters: Default::default(),
                    node: "node".into(),
                    claude_executable: "claude".into(),
                    claude_config_dir: None,
                    steve_home: root.join("steve"),
                    codex_home: root.join("codex"),
                    user_home: root.into(),
                    version: "test".into(),
                },
                roots: vec![],
                capacity: Capacity {
                    sessions: 0,
                    jobs: 1,
                    execs: 0,
                },
                storage: Storage::default(),
                ceiling: PolicyCeiling::unlimited(),
            })
            .unwrap();
            let broken = AtomicBool::new(false);
            event_failed(&node.0, &broken, &Error::new(code, "event write fixture"));
            assert_eq!(broken.load(Ordering::SeqCst), code == Code::Exhausted);
            assert_eq!(node.0.faulted(), code == Code::Internal);
            let limits = Limits {
                deadline: Timestamp(now() + 60_000),
                offline_until: Timestamp(now() + 60_000),
                ..steve_node_api::testkit::build::limits()
            };
            let stop = why_stop(
                &node.0,
                &OperationId::new("job").unwrap(),
                &limits,
                &AtomicU64::new(0),
                &broken,
                node.0.j.budget_epoch(),
            );
            match (code, stop) {
                (Code::Exhausted, Some(Stop::End(Outcome::Cancelled, Some(error), _))) => {
                    assert_eq!(error, NodeStop::JournalBudget.error())
                }
                (Code::Internal, Some(Stop::End(Outcome::Failed, Some(error), _))) => {
                    assert_eq!(error, NodeStop::JournalFails.error())
                }
                (Code::Busy, None) => {}
                _ => panic!("wrong journal stop classification for {code:?}"),
            }
        }
    }
}
