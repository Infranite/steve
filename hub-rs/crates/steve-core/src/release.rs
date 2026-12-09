//! Releases: execute the project's release step through the Hub-Node execution contract
//! (`ExecutionPolicy` decided by Hub, enforced by Node) with an explicit minimal environment and
//! a wall-clock timeout. Hub's own binary restart stays a separate Hub-owned upgrade step.
//!
//! Hand-off: a release step may ask this Hub over loopback (with a one-off token) to drain — no new
//! turns, new prompts queue — and poll until running turns have ended. Results written to
//! `releases/last.json` (or `releases/rollback.json`) are reported once.
//!
//! Only a project on the Hub's device (`projects.device_id = "hub"`) can run a release step.

use crate::error::Result;
use crate::gateway::{jstr, truthy};
use crate::git::Rebase;
use crate::occupancy::Hold;
use crate::orchestrator::To;
use crate::repo::{Decision, Item, Project, WS};
use crate::util::{now, token};
use crate::{Core, Releasing, Tx};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use steve_node_api::{
    ExecutionPolicy, GrantId, NetworkScope, PermissionMode, Revision, SandboxRequirement,
};

/// The Hub's own device (`projects.device_id`), the only one a release step runs for.
pub(crate) const HUB_DEVICE: &str = "hub";

/// Default wall-clock limit for a single project release step (matches [`PENDING_LIMIT_S`]).
/// Enforced by the Node: on expiry, the entire process group is terminated.
pub const RELEASE_EXEC_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Maximum stdout / stderr bytes kept per stream from a release step execution.
pub const RELEASE_OUTPUT_CAP_BYTES: u64 = 64 * 1024;

/// Hex characters of the contract-environment SHA-256 digest shown on release approval cards.
const ENV_DIGEST_DISPLAY_CHARS: usize = 12;

/// The outcome of an approved release whose step is running.
const RELEASING: &str = "releasing";

/// Why a release that never reported a result failed.
pub(crate) const NO_RESULT: &str = "发布脚本没有报告结果就退出了";

/// A `pending` last.json older than this is given up on even if the lock looks held.
const PENDING_LIMIT_S: i64 = 30 * 60;

/// How long a drain hold lasts if the step neither restarts the Hub nor exits.
const HOLD_LIMIT: Duration = Duration::from_secs(20 * 60);

/// How often the running-turn count of a hold is published while it lasts.
const HOLD_TICK: Duration = Duration::from_secs(2);

/// Request passed from `steve-core` to the Node-backed release step executor.
///
/// Hub decides the exact command, explicit minimal contract environment, [`ExecutionPolicy`],
/// and wall-clock limit; Node enforces them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseExecRequest {
    pub operation_id: String,
    pub item_id: String,
    pub project_id: String,
    pub project_path: String,
    /// POSIX shell command passed to `/bin/sh -c` on the Node.
    pub command: String,
    /// Exact human-readable command shown on the approval card and recorded in operation evidence.
    pub display_command: String,
    /// Explicit non-secret minimal contract environment variables (never carries Hub secrets or
    /// the drain token).
    pub env: Vec<(String, String)>,
    /// One-off loopback drain token delivered through the Node's one-time secrets channel
    /// (`ExecSpec::secrets` -> `STEVE_DRAIN_TOKEN`), never persisted in `node_commands.request`.
    pub drain_token: String,
    /// Execution policy decided by Hub and enforced by Node.
    pub policy: ExecutionPolicy,
    /// Wall-clock time limit enforced by Node (process group killed on expiry).
    pub timeout: Duration,
    /// Per-stream output byte cap enforced by Node.
    pub max_output_bytes: u64,
}

/// Typed outcome returned by [`ReleaseExecutor::run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReleaseExecOutcome {
    /// The command exited before the deadline.
    Exited {
        code: Option<i32>,
        stdout: String,
        stderr: String,
        truncated: bool,
    },
    /// The command exceeded `timeout` and the Node killed its process group.
    TimedOut {
        stdout: String,
        stderr: String,
        truncated: bool,
    },
    /// Execution never started (Node offline, unsupported capability, or policy refusal).
    NotStarted { reason: String },
    /// Execution started, but the Node stopped or disconnected before returning a final outcome.
    Unknown { reason: String },
}

/// Port implemented by `steve-hub` (`NodeReleaseExecutor`) to run project release steps through
/// the unified Hub-Node execution contract.
#[async_trait]
pub trait ReleaseExecutor: Send + Sync {
    async fn run(&self, req: ReleaseExecRequest) -> ReleaseExecOutcome;
}

/// Canonical [`ExecutionPolicy`] for project release steps: decided by Hub, enforced by Node.
/// Release steps run explicitly outside the OS sandbox (`unsandboxed: true`,
/// `SandboxRequirement::None`, `PermissionMode::FullAccess`) with an explicit minimal environment.
pub fn release_execution_policy() -> ExecutionPolicy {
    ExecutionPolicy {
        revision: Revision::new("release-step").expect("constant id"),
        permissions: PermissionMode::FullAccess,
        sandbox: SandboxRequirement::None,
        readable: vec![],
        network: NetworkScope::Unrestricted,
        tools: GrantId::new("hub").expect("constant id"),
    }
}

/// Deterministic execution plan shared by `tool_publish` (approval card) and `start_release`
/// (execution) so what the owner approves is frozen in the decision record and verified
/// byte-for-byte before Node execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseCommandPlan {
    pub project_id: String,
    pub script_path: PathBuf,
    pub maintainer_cut: bool,
    pub cwd: String,
    pub shell_command: String,
    pub display_command: String,
    pub timeout: Duration,
    /// SHA-256 digest of the non-secret contract environment and isolation policy.
    pub env_digest: String,
}

impl ReleaseCommandPlan {
    pub(crate) fn into_decision_source(
        &self,
        attempt: Option<String>,
        origin: String,
    ) -> steve_store::DecisionSource {
        steve_store::DecisionSource::ReleaseStep {
            attempt,
            origin,
            project_id: self.project_id.clone(),
            shell_command: self.shell_command.clone(),
            display_command: self.display_command.clone(),
            cwd: self.cwd.clone(),
            maintainer_cut: self.maintainer_cut,
            script_path: self.script_path.to_string_lossy().into_owned(),
            timeout_ms: u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
            env_digest: self.env_digest.clone(),
        }
    }
}

/// Builds the non-secret release contract environment (`STEVE_REPO`, `STEVE_HOME`, `STEVE_PORT`)
/// and a deterministic SHA-256 digest anchoring the contract environment and isolation mode
/// (`unsandboxed=true`, `env_mode=minimal`, `STEVE_DRAIN_TOKEN` via one-time secrets channel).
pub(crate) fn contract_env_and_digest(
    cfg: &crate::CoreConfig,
    project_path: &str,
) -> (Vec<(String, String)>, String) {
    let home = cfg.home.to_string_lossy().into_owned();
    let port = cfg.port.to_string();
    let env = vec![
        ("STEVE_REPO".into(), project_path.to_owned()),
        ("STEVE_HOME".into(), home.clone()),
        ("STEVE_PORT".into(), port.clone()),
    ];
    let digest = crate::util::sha(&format!(
        "v1\0unsandboxed=true\0env_mode=minimal\0STEVE_REPO={project_path}\0STEVE_HOME={home}\0STEVE_PORT={port}\0secret=STEVE_DRAIN_TOKEN"
    ));
    (env, digest)
}

/// Unconditional POSIX single-quote escaping for shell execution.
fn sh_quote_strict(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Human-readable POSIX quoting for displaying the exact command on approval cards.
fn sh_quote_display(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'+' | b'@')
        })
    {
        s.to_string()
    } else {
        sh_quote_strict(s)
    }
}

fn format_timeout_zh(timeout: Duration) -> String {
    let secs = timeout.as_secs();
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} 分钟", secs / 60)
    } else if secs >= 1 {
        format!("{secs} 秒")
    } else {
        format!("{} 毫秒", timeout.as_millis())
    }
}

/// Resolves the exact release command for `(project, branch, item_id)` without executing anything.
pub(crate) fn resolve_release_command(
    cfg: &crate::CoreConfig,
    project: &Project,
    branch: &str,
    item_id: &str,
) -> Result<Option<ReleaseCommandPlan>> {
    let Some(script) = project
        .release
        .as_ref()
        .map(|r| r.cmd.trim().to_string())
        .filter(|c| !c.is_empty())
    else {
        return Ok(None);
    };
    if script.chars().any(char::is_control)
        || branch.chars().any(char::is_control)
        || item_id.chars().any(char::is_control)
    {
        return Err(crate::error::msg(
            "release command contains control characters",
        ));
    }
    let legacy_steve_script = is_legacy_steve_release_cmd(&script)
        || (crate::config::is_steve_project(&project.path, &cfg.steve_repo)
            && !Path::new(&script).exists()
            && Path::new(&project.path)
                .join("ops/cut-release.py")
                .is_file());
    let (script_path, maintainer_cut, program, args) = if legacy_steve_script {
        if !cfg.maintainer_workflow {
            return Err(crate::error::CoreError::MaintainerWorkflowRequired);
        }
        let cut_release = Path::new(&project.path).join("ops/cut-release.py");
        (
            cut_release.clone(),
            true,
            "python3".to_string(),
            vec![cut_release.to_string_lossy().into_owned(), "cut".into()],
        )
    } else {
        (
            PathBuf::from(&script),
            false,
            "/bin/zsh".to_string(),
            vec![script, branch.to_owned(), item_id.to_owned()],
        )
    };
    let mut shell_parts = Vec::with_capacity(args.len() + 2);
    shell_parts.push("exec".to_string());
    shell_parts.push(sh_quote_strict(&program));
    for arg in &args {
        shell_parts.push(sh_quote_strict(arg));
    }
    let mut display_parts = Vec::with_capacity(args.len() + 1);
    display_parts.push(sh_quote_display(&program));
    for arg in &args {
        display_parts.push(sh_quote_display(arg));
    }
    let (_, env_digest) = contract_env_and_digest(cfg, &project.path);
    Ok(Some(ReleaseCommandPlan {
        project_id: project.id.clone(),
        script_path,
        maintainer_cut,
        cwd: project.path.clone(),
        shell_command: shell_parts.join(" "),
        display_command: display_parts.join(" "),
        timeout: cfg.release_timeout,
        env_digest,
    }))
}

/// Renders the release approval card body so the owner sees the exact command, working directory,
/// minimal-environment guarantee, timeout, and the fact that it runs outside the OS sandbox.
pub(crate) fn approval_draft(summary: &str, plan: &ReleaseCommandPlan) -> String {
    let timeout = format_timeout_zh(plan.timeout);
    let digest_short: String = plan
        .env_digest
        .chars()
        .take(ENV_DIGEST_DISPLAY_CHARS)
        .collect();
    format!(
        "{summary}\n\n**执行命令（沙箱外执行，无 OS 沙箱隔离）**\n```sh\n{}\n```\n- 工作目录：`{}`\n- 环境与上限：显式最小环境变量（不继承 Hub 凭据，环境摘要 `{digest_short}`），最长运行 {timeout}，超时或退出时终止整个进程组\n- Hub 自身重启由 Hub 托管升级流程单独处理；若仅改前端则无需重启，检查不通过会保留或回滚当前版本",
        plan.display_command, plan.cwd
    )
}

/// What the Hub is holding for (`/api/summary` `hold`, SSE `release.hold`): the releasing item, the turns
/// still running that the restart waits for, and since when new turns wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HoldStatus {
    pub item: String,
    pub running: usize,
    pub since: i64,
}

/// The drain endpoint's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DrainStatus {
    pub idle: bool,
    pub running: usize,
}

impl Core {
    /// Wires the Hub's Node-backed release step executor in (once).
    pub fn set_release_executor(&self, executor: Arc<dyn ReleaseExecutor>) {
        let _ = self.0.release_executor.set(executor);
    }

    pub(crate) fn release_executor(&self) -> Option<Arc<dyn ReleaseExecutor>> {
        self.0.release_executor.get().cloned()
    }
    /// A release is running or the Hub holds new turns for one.
    pub fn release_busy(&self) -> bool {
        let t = self.tx();
        t.st.releasing.is_some() || t.holding()
    }

    /// The release script's drain call (`/internal/release/drain`): start holding (once, if `start`) and report
    /// whether running turns are left; `None` for a wrong token or when no release is running.
    pub fn drain(&self, token: &str, start: bool) -> Result<Option<DrainStatus>> {
        self.tx().drain(token, start)
    }

    /// The release hold, while there is one.
    pub fn source_release_busy(&self) -> bool {
        self.tx().st.releasing.is_some()
    }
    pub fn hold_status(&self) -> Option<HoldStatus> {
        self.tx().hold_status()
    }

    /// Read `releases/last.json` and `releases/rollback.json` and report each final result once (boot, file
    /// watcher, tests).
    pub fn report_release(&self) -> Result<()> {
        let mut t = self.tx();
        t.report_release()?;
        t.report_rollback()
    }

    /// The canonical release watcher: metadata changes and pending scripts, every three seconds.
    pub fn watch_releases(
        self,
        clock: std::sync::Arc<dyn steve_runtime::Clock>,
    ) -> steve_runtime::Task {
        fn one(f: &Path) -> Option<SystemTime> {
            std::fs::metadata(f).and_then(|m| m.modified()).ok()
        }
        fn stamp(f: &Path) -> (Option<SystemTime>, Option<SystemTime>) {
            (one(f), one(&f.with_file_name("rollback.json")))
        }
        let file = self.config().releases_last();
        let last = std::sync::Arc::new(std::sync::Mutex::new(None));
        steve_runtime::every(
            "core.releases",
            clock,
            Duration::from_secs(3),
            steve_runtime::FirstRun::Immediate,
            move || {
                let (c, file, last) = (self.clone(), file.clone(), last.clone());
                async move {
                    if let Err(e) = tokio::task::spawn_blocking(move || {
                        let cur = stamp(&file);
                        let seen = last.lock().unwrap_or_else(|e| e.into_inner()).replace(cur);
                        // An unfinished script may exit without changing its result file.
                        if (seen.is_some_and(|seen| seen != cur) || pending(&file))
                            && let Err(e) = c.report_release()
                        {
                            tracing::error!("report release {e}");
                        }
                    })
                    .await
                    {
                        tracing::error!("report release task {e}");
                    }
                }
            },
        )
    }
}

/// `now` (and the agent's answer, prefixed) when an accepted item has nothing for a release to ship.
pub(crate) const NOTHING_TO_RELEASE: &str = "没有需要发布的改动";

impl Tx<'_> {
    /// An item in a release project whose branch has no commits beyond main and a clean worktree (or neither
    /// exists): accepting it finishes it, there is nothing to publish. False whenever git can't tell.
    pub(crate) fn nothing_to_release(&mut self, i: &Item) -> Result<bool> {
        let Some(branch) = i.branch.as_deref().filter(|b| !b.is_empty()) else {
            return Ok(false);
        };
        let Some(_p) = self.db().project(i.project_id.as_deref())? else {
            return Ok(false);
        };
        if self.git_on_node(&i.id) {
            /* as its Node says in the facts this section decides on (on whichever device it is); none
            is can't tell */
            let branch = branch.to_string();
            return Ok(matches!(self.git_take(i), Some(Ok(Some(s)))
                if s.want.branch.as_deref() == Some(branch.as_str()) && s.changes == Some(false)));
        }
        Ok(false)
    }

    /// Rebase the item's branch onto main in its worktree; on any problem the agent is sent back and nothing is released.
    pub(crate) fn rebase_for_release(
        &mut self,
        item_id: &str,
        branch: &str,
        to: &To,
    ) -> Result<bool> {
        let Some(i) = self.db().item(item_id)? else {
            return Ok(true);
        };
        /* a project on another device: its cwd is that device's, the Hub touches no git here and
        start_release refuses it */
        if self
            .db()
            .project(i.project_id.as_deref())?
            .is_some_and(|p| p.device_id != HUB_DEVICE)
        {
            return Ok(true);
        }
        if i.branch.as_deref() != Some(branch) {
            return Ok(true);
        }
        if self.git_on_node(item_id) {
            /* on its Node, off the lock: the release starts when the rebase comes back done */
            let Some(d) = self.open_release(item_id)? else {
                return Ok(false);
            };
            self.rebase_on_node(item_id, branch, to, &d.id);
            return Ok(false);
        }
        if i.cwd.as_deref().is_none_or(str::is_empty) {
            return Ok(true);
        }
        self.rebase_outcome(
            item_id,
            branch,
            to,
            Rebase::Error(steve_i18n::t!("core.release.no_node_rebase")),
        )
    }

    /// A rebase on the item's Node came back. The release starts (`true`) only if it went through
    /// and the item still waits for the release it was for: the same branch, its approval still
    /// open, no release running.
    pub(crate) fn rebased(
        &mut self,
        item_id: &str,
        branch: &str,
        to: &To,
        r: Rebase,
    ) -> Result<bool> {
        let Some(i) = self.db().item(item_id)? else {
            return Ok(false);
        };
        if i.branch.as_deref() != Some(branch)
            || self
                .open_release(item_id)?
                .is_none_or(|d| d.result.get("outcome").is_some())
            || self.st.releasing.is_some()
        {
            return Ok(false);
        }
        self.rebase_outcome(item_id, branch, to, r)
    }

    /// What a rebase before a release means: on any problem the agent is sent back and nothing is
    /// released (`false`).
    fn rebase_outcome(&mut self, item_id: &str, branch: &str, to: &To, r: Rebase) -> Result<bool> {
        let (m, note, reason) = match r {
            Rebase::Ok { moved } => {
                if moved {
                    self.db().timeline_add(
                        item_id,
                        "steve",
                        "sys",
                        &format!("已把 {branch} rebase 到最新的 main"),
                        None,
                    )?;
                }
                return Ok(true);
            }
            Rebase::Dirty(d) => {
                let m = format!(
                    "工作区有未提交的改动（{d}），没有发布。先把改动提交到 {branch}，再用 steve_publish 请求发布。"
                );
                (m.clone(), m, format!("工作区有未提交的改动（{d}）"))
            }
            Rebase::Conflict(d) => (
                format!(
                    "发布前要把 {branch} rebase 到最新的 main，自动 rebase 有冲突（{d}），已经撤销，没有发布。请在工作区里执行 git rebase main，解决冲突，重新跑类型检查和测试并提交，然后再用 steve_publish 请求发布。不要强推，也不要改 main。"
                ),
                format!("rebase 到 main 有冲突，已撤销，交回给它处理：{d}"),
                format!("rebase 到 main 有冲突（{d}）"),
            ),
            Rebase::Error(d) => {
                let m = format!(
                    "发布前 rebase 到 main 失败（{d}），没有发布。请检查分支 {branch} 的状态，处理后再用 steve_publish 请求发布。"
                );
                (m.clone(), m, format!("rebase 到 main 失败（{d}）"))
            }
        };
        self.db()
            .timeline_add(item_id, "steve", "sys", &note, None)?;
        self.not_released(item_id, &reason, "已交回给它处理")?;
        self.send(to, &m)?;
        Ok(false)
    }

    /// The newest approved release decision of an item still waiting for its outcome ("releasing", or none
    /// recorded yet), so a result is never written onto an older, settled one.
    fn open_release(&self, item_id: &str) -> Result<Option<Decision>> {
        Ok(self
            .db()
            .decisions_of_item(item_id)?
            .into_iter()
            .rev()
            .find(|d| {
                d.kind == "approve"
                    && d.subject_type == "release"
                    && d.status == steve_types::DecisionStatus::Resolved
                    && d.result.get("approved").is_some_and(truthy)
                    && d.result
                        .get("outcome")
                        .is_none_or(|o| o.as_str() == Some(RELEASING))
            }))
    }

    /// Record on the approved release decision what became of it: `releasing`, `not_released` (it never
    /// started), `failed` or `released`. The card shows this instead of a bare "approved".
    pub(crate) fn release_outcome(
        &mut self,
        item_id: &str,
        outcome: &str,
        extra: Value,
    ) -> Result<()> {
        let Some(d) = self.open_release(item_id)? else {
            return Ok(());
        };
        self.record_release_outcome(d, item_id, outcome, extra)
    }

    fn record_release_outcome(
        &mut self,
        d: Decision,
        item_id: &str,
        outcome: &str,
        extra: Value,
    ) -> Result<()> {
        let mut r = match d.result {
            Value::Object(o) => o,
            _ => Map::new(),
        };
        r.insert("outcome".into(), outcome.into());
        if let Value::Object(x) = extra {
            r.extend(x);
        }
        self.mark_release(item_id, &d.id, outcome, &r); // stats (ST3)
        self.db().decision_set_result(&d.id, &Value::Object(r))
    }

    /// An approved release that did not start: the decision says so and the user is told, not only the agent.
    fn not_released(&mut self, item_id: &str, reason: &str, then: &str) -> Result<()> {
        self.release_outcome(item_id, "not_released", json!({"reason": reason}))?;
        let ws = self.item(item_id)?.workspace_id;
        let text = format!("The release was approved but did not go out: {reason}; {then}");
        let params = json!({ "reason": reason, "then": then });
        steve_store::notify::post_coded(
            self.db().store(),
            &ws,
            "release",
            steve_store::notify::NoticeClass::item_fail(item_id),
            &text,
            "hub.notice.not_released_then",
            &params,
        )?;
        Ok(())
    }

    /// The release could not start at all (no script, another one running): nothing changed, a fail card asks what next.
    fn refuse_release(&mut self, item_id: &str, reason: &str, why: &str) -> Result<()> {
        self.not_released(item_id, reason, "等你决定怎么处理")?;
        self.fail(item_id, crate::marks::fail_reason::RELEASE, why)
    }

    pub(crate) fn start_release(&mut self, branch: &str, item_id: &str) -> Result<()> {
        if self.db().store().maintenance() {
            return Err(crate::error::msg(steve_i18n::t!(
                "core.release.maintenance"
            )));
        }
        let Some(item) = self.db().item(item_id)? else {
            return Ok(());
        };
        let Some(approval) = self
            .open_release(item_id)?
            .filter(|approval| approval.subject_id == branch)
        else {
            return Ok(());
        };
        if item.is_closed() || crate::cycle::stopping(&item) {
            return self.release_outcome(
                item_id,
                "not_released",
                json!({"reason": "item_cycle_closed"}),
            );
        }
        let p = self.db().project(item.project_id.as_deref())?;
        /* before the script lookup: its path names a file on the other device, not on this one */
        if let Some(device) = p
            .as_ref()
            .map(|p| p.device_id.as_str())
            .filter(|d| *d != HUB_DEVICE)
        {
            return self.refuse_release(
                item_id,
                &format!("项目在设备 {device} 上，发布脚本只能在 Hub 所在的设备上运行"),
                &format!(
                    "这个项目在设备 {device} 上；发布脚本只能在 Hub 所在的设备上运行，无法发布"
                ),
            );
        }
        let Some(p) = p else {
            let shown = item_project_script(self, &item.project_id)?;
            return self.refuse_release(
                item_id,
                &format!("发布脚本不存在（{shown}）"),
                &format!("这个项目的发布脚本不存在（{shown}），无法发布"),
            );
        };
        let Some(current) = resolve_release_command(self.cfg(), &p, branch, item_id)? else {
            let shown = item_project_script(self, &item.project_id)?;
            return self.refuse_release(
                item_id,
                &format!("发布脚本不存在（{shown}）"),
                &format!("这个项目的发布脚本不存在（{shown}），无法发布"),
            );
        };
        let Some(steve_store::DecisionSource::ReleaseStep {
            project_id: approved_project_id,
            shell_command: approved_shell_command,
            display_command: approved_display_command,
            cwd: approved_cwd,
            maintainer_cut: approved_maintainer_cut,
            script_path: approved_script_path,
            timeout_ms: approved_timeout_ms,
            env_digest: approved_env_digest,
            ..
        }) = approval.source_revision.clone()
        else {
            metrics::counter!("steve_release_executions_total", "outcome" => "not_started")
                .increment(1);
            return self.refuse_release(
                item_id,
                "发布审批卡缺少冻结的执行计划，请重新发起发布审批",
                "这张发布审批卡没有绑定审批时的命令与环境摘要，拒绝执行；请重新发起发布审批",
            );
        };
        let current_timeout_ms = u64::try_from(current.timeout.as_millis()).unwrap_or(u64::MAX);
        let plan_matches = approved_project_id == current.project_id
            && approved_shell_command == current.shell_command
            && approved_display_command == current.display_command
            && approved_cwd == current.cwd
            && approved_maintainer_cut == current.maintainer_cut
            && approved_script_path == current.script_path.to_string_lossy()
            && approved_timeout_ms == current_timeout_ms
            && approved_env_digest == current.env_digest;
        if !plan_matches {
            metrics::counter!("steve_release_executions_total", "outcome" => "not_started")
                .increment(1);
            return self.refuse_release(
                item_id,
                "审批后发布配置或执行环境已变化，拒绝按旧审批卡执行",
                "发布审批卡生成后，项目的发布命令、目录或执行环境发生了变化；为防止与审批内容不一致，已拒绝执行，请重新发起发布审批",
            );
        }
        let approved_script = PathBuf::from(&approved_script_path);
        if approved_maintainer_cut {
            if !approved_script.is_file() {
                return self.refuse_release(
                    item_id,
                    &format!("发布脚本不存在（{}）", approved_script.display()),
                    &format!(
                        "这个项目的维护者发布工具不存在（{}），无法发布",
                        approved_script.display()
                    ),
                );
            }
        } else if !approved_script.exists() {
            let shown = item_project_script(self, &item.project_id)?;
            return self.refuse_release(
                item_id,
                &format!("发布脚本不存在（{shown}）"),
                &format!("这个项目的发布脚本不存在（{shown}），无法发布"),
            );
        }
        if let Some(r) = &self.st.releasing {
            let other = r.item.clone();
            return self.refuse_release(
                item_id,
                &format!("另一个发布（{other}）正在进行"),
                &format!("另一个发布（{other}）正在进行；它结束后选“继续”，让它重新请求发布"),
            );
        }
        let Some(executor) = self.c.release_executor() else {
            metrics::counter!("steve_release_executions_total", "outcome" => "not_started")
                .increment(1);
            let reason = steve_i18n::t!("core.release.no_node_executor");
            return self.refuse_release(item_id, &reason, &reason);
        };
        let logs = self.cfg().home.join("logs");
        std::fs::create_dir_all(&logs)?;
        let log = logs.join(format!("release-{}.log", now()));
        let tok = token();
        self.st.release_generation += 1;
        let generation = self.st.release_generation;
        let (operation, fresh) = self.record_item_operation(
            &item,
            crate::cycle::OP_RELEASE,
            Some(&approval.id),
            false,
            "running",
            "发布",
            json!({
                "log": log.to_string_lossy(),
                "branch": branch,
                "scope": self.scope_revision(item_id)?,
                "command": approved_display_command,
                "cwd": approved_cwd,
                "env_digest": approved_env_digest,
                "unsandboxed": true,
            }),
        )?;
        if !fresh {
            return Ok(());
        }
        self.st.releasing = Some(Releasing {
            token: tok.clone(),
            item: item_id.into(),
            operation: Some(operation.id.clone()),
            generation,
            hold_since: None,
        });
        self.release_outcome(item_id, RELEASING, json!({"log": log.to_string_lossy()}))?;
        self.db().timeline_add(
            item_id,
            "steve",
            "sys",
            &format!("开始发布 {branch}，日志 {}", log.display()),
            None,
        )?;
        metrics::counter!("steve_release_executions_total", "outcome" => "started").increment(1);
        let timeout = Duration::from_millis(approved_timeout_ms);
        let (mut env, _) = contract_env_and_digest(self.cfg(), &approved_cwd);
        env.push(("STEVE_RELEASE_OPERATION".into(), operation.id.clone()));
        let req = ReleaseExecRequest {
            operation_id: operation.id.clone(),
            item_id: item_id.to_owned(),
            project_id: approved_project_id,
            project_path: approved_cwd,
            command: approved_shell_command,
            display_command: approved_display_command,
            env,
            drain_token: tok,
            policy: release_execution_policy(),
            timeout,
            max_output_bytes: RELEASE_OUTPUT_CAP_BYTES,
        };
        let core = self.c.clone();
        let started_at = Instant::now();
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(async move {
                    let outcome = executor.run(req).await;
                    let _ = tokio::task::spawn_blocking(move || {
                        write_release_log(&log, &outcome);
                        core.finish_release_exec(generation, started_at, timeout, outcome);
                    })
                    .await;
                });
            }
            Err(_) => {
                crate::detach(move || {
                    let outcome = crate::node_git::block_on(async move { executor.run(req).await })
                        .unwrap_or_else(|| ReleaseExecOutcome::NotStarted {
                            reason: "no async runtime".into(),
                        });
                    write_release_log(&log, &outcome);
                    core.finish_release_exec(generation, started_at, timeout, outcome);
                });
            }
        }
        Ok(())
    }

    pub(crate) fn drain(&mut self, tok: &str, start: bool) -> Result<Option<DrainStatus>> {
        let Some(r) = self.st.releasing.clone() else {
            return Ok(None);
        };
        if tok.is_empty() || tok != r.token {
            return Ok(None);
        }
        if start && !self.held_by(Hold::Release) {
            self.set_hold(Hold::Release, true);
            if let Some(r) = self.st.releasing.as_mut() {
                r.hold_since = Some(now());
            }
            self.publish_hold();
            let n = self.running_turns();
            let note = if n > 0 {
                format!(
                    "新版本已构建好，等 {n} 个正在进行的回合结束后重启；新消息先排队，重启后送达"
                )
            } else {
                "新版本已构建好，没有正在进行的回合，马上重启".into()
            };
            self.db()
                .timeline_add(&r.item, "steve", "sys", &note, None)?;
            /* the script restarts us or exits; if neither happens, don't hold forever */
            let core = self.c.clone();
            let generation = r.generation;
            /* the web shows how many turns the restart still waits for */
            let watch = self.c.clone();
            crate::detach(move || {
                let mut last = None;
                loop {
                    std::thread::sleep(HOLD_TICK);
                    let t = watch.tx();
                    let Some(h) = t.hold_status().filter(|_| {
                        t.st.releasing
                            .as_ref()
                            .is_some_and(|r| r.generation == generation)
                    }) else {
                        return;
                    };
                    if last != Some(h.running) {
                        last = Some(h.running);
                        t.publish_hold();
                    }
                }
            });
            crate::detach(move || {
                std::thread::sleep(HOLD_LIMIT);
                let mut t = core.tx();
                if t.st
                    .releasing
                    .as_ref()
                    .is_some_and(|r| r.generation == generation)
                    && let Err(e) = t.end_hold()
                {
                    tracing::error!("end hold {e}");
                }
            });
        }
        let n = self.running_turns();
        Ok(Some(DrainStatus {
            idle: n == 0,
            running: n,
        }))
    }

    pub(crate) fn hold_status(&self) -> Option<HoldStatus> {
        let r = self.st.releasing.as_ref()?;
        if !self.held_by(Hold::Release) {
            return None;
        }
        Some(HoldStatus {
            item: r.item.clone(),
            running: self.running_turns(),
            since: r.hold_since.unwrap_or_else(now),
        })
    }

    /// SSE `release.hold` with the current hold (or `null`).
    pub(crate) fn publish_hold(&self) {
        let hold = self
            .hold_status()
            .and_then(|h| serde_json::to_value(h).ok());
        self.db().store().publish(steve_types::DomainEvent::from(
            steve_types::DevicesEvent::ReleaseHold {
                hold: {
                    let value: Option<serde_json::Value> = hold;
                    value.map(|value| {
                        steve_types::RawJson::from_str(
                            &serde_json::to_string(&value).expect("JSON value"),
                        )
                        .expect("validated JSON")
                    })
                },
            },
        ));
    }

    pub(crate) fn end_hold(&mut self) -> Result<()> {
        if !self.held_by(Hold::Release) {
            return Ok(());
        }
        self.set_hold(Hold::Release, false);
        self.publish_hold();
        self.flush_queued()
    }

    /// `releases/rollback.json`, once: noted on the item it undid and as a
    /// notification. A rollback is
    /// never the item's release: nothing about the item's state changes.
    pub(crate) fn report_rollback(&mut self) -> Result<()> {
        let f = self.cfg().home.join("releases/rollback.json");
        let Ok(raw) = std::fs::read_to_string(&f) else {
            return Ok(());
        };
        let Ok(mut r) = serde_json::from_str::<Value>(&raw) else {
            return Ok(());
        };
        if r.get("reported").is_some_and(truthy) {
            return Ok(());
        }
        if let Some(o) = r.as_object_mut() {
            o.insert("reported".into(), Value::Bool(true));
        }
        std::fs::write(&f, pretty1(&r))?;
        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or_default();
        let ok = r.get("ok").is_some_and(truthy);
        let text = if ok {
            format!("已回滚到 {}（之前是 {}）", s("version"), s("prev"))
        } else {
            format!(
                "回滚到 {} 没有成功：{}",
                s("version"),
                Some(s("error"))
                    .filter(|e| !e.is_empty())
                    .unwrap_or("健康检查没有通过")
            )
        };
        let item = Some(s("item"))
            .filter(|i| !i.is_empty())
            .map(|i| self.db().item(i))
            .transpose()?
            .flatten();
        if let Some(i) = &item {
            self.db().timeline_add(&i.id, "steve", "sys", &text, None)?;
        }
        let ws = item
            .as_ref()
            .map(|i| i.workspace_id.clone())
            .unwrap_or_else(|| WS.into());
        let item_id = item.as_ref().map(|i| i.id.as_str());
        let class = match (ok, item_id) {
            (true, id) => steve_store::notify::NoticeClass::success(id),
            (false, Some(id)) => steve_store::notify::NoticeClass::item_fail(id),
            (false, None) => steve_store::notify::NoticeClass::itemless_fail(
                steve_store::notify::NoticeCause::UnlinkedRollback {
                    version: s("version"),
                },
            ),
        };
        steve_store::notify::post(self.db().store(), &ws, "release", class, &text)?;
        Ok(())
    }

    pub(crate) fn report_release(&mut self) -> Result<()> {
        let f = self.cfg().releases_last();
        let Ok(raw) = std::fs::read_to_string(&f) else {
            return Ok(());
        };
        let Ok(mut r) = serde_json::from_str::<Value>(&raw) else {
            return Ok(());
        };
        if r.get("reported").is_some_and(truthy) {
            return Ok(());
        }
        /* still pending: wait while its script runs; once no script holds the release lock any more (or it has
         * been far too long) nothing will ever report it — it failed */
        let abandoned = r.get("pending").is_some_and(truthy);
        if abandoned {
            let at = r.get("at").and_then(Value::as_i64);
            if !pending_abandoned(&f, at, now() / 1000) {
                return Ok(());
            }
        }
        if let Some(o) = r.as_object_mut()
            && abandoned
        {
            o.insert("ok".into(), Value::Bool(false));
            o.insert("pending".into(), Value::Bool(false));
            o.insert("error".into(), NO_RESULT.into());
        }
        /* JS template literals: undefined → "undefined", `??` falls back on null and undefined */
        let tpl = |k: &str| r.get(k).map(jstr).unwrap_or_else(|| "undefined".into());
        let or = |k: &str, d: &str| match r.get(k) {
            None | Some(Value::Null) => d.to_string(),
            Some(v) => jstr(v),
        };
        /* `||` falls back on every falsy value */
        let or_falsy = |k: &str, d: &str| match r.get(k).filter(|v| truthy(v)) {
            Some(v) => jstr(v),
            None => d.to_string(),
        };
        /* kind: "hub" restarted the Hub, "web" only switched the web build, "hub+web" did both; absent before the split */
        let kind = r.get("kind").and_then(Value::as_str).unwrap_or_default();
        let what = match kind {
            "web" => "前端",
            "hub+web" => "Hub 和前端",
            _ => "",
        };
        /* degraded: the new Hub migrated the database past what the previous one reads, so it stays */
        let degraded = r.get("degraded").is_some_and(truthy);
        let back = if degraded {
            "没有回滚，新版本保留（降级运行）".to_string()
        } else if kind == "hub+web" && r.get("hub_ok").is_some_and(truthy) {
            format!(
                "Hub 已是新版本，前端仍是 {}",
                or_falsy("web_prev", "上一个版本")
            )
        } else {
            format!("已回到 {}", or_falsy("prev", "上一个版本"))
        };
        let text = if abandoned {
            /* nobody knows which version is live now: don't claim a rollback */
            format!(
                "发布{what} {} 失败：{NO_RESULT}，不确定现在是哪个版本；请看发布日志 {}",
                or("version", ""),
                or("log", "")
            )
            .replace("  ", " ")
        } else if r.get("ok").is_some_and(truthy) {
            format!(
                "已发布{what}新版本 {}{}",
                tpl("version"),
                if kind == "web" {
                    "（Hub 没有重启，刷新页面生效）"
                } else {
                    ""
                }
            )
        } else {
            format!(
                "发布{what} {} 失败，{back}：{}",
                or("version", ""),
                or("error", "健康检查没有通过")
            )
        };
        let item = match r.get("item").filter(|v| truthy(v)) {
            Some(v) => self.db().item(&jstr(v))?,
            None => None,
        };
        let version = r.get("version").filter(|v| truthy(v)).map(jstr);
        let ok = r.get("ok").is_some_and(truthy);
        let mut fresh = item.is_none();
        if let Some(i) = &item
            && let Some(operation) = r.get("operation").and_then(Value::as_str)
            && let Some((op, approval)) = self.running_release(operation, &i.id)?
        {
            let current = self.release_is_current(i, &op)?;
            let (state, outcome, mut result) = if abandoned {
                ("unknown", "unknown", json!({"reason": NO_RESULT}))
            } else if ok {
                ("succeeded", "released", json!({"prev": r.get("prev")}))
            } else {
                (
                    "failed",
                    "failed",
                    json!({
                        "reason": or("error", "健康检查没有通过"),
                        "note": back,
                        "hub_ok": r.get("hub_ok").is_some_and(truthy),
                        "web_ok": r.get("web_ok").is_some_and(truthy),
                        "degraded": degraded,
                    }),
                )
            };
            result["version"] = json!(version);
            result["kind"] = json!(kind);
            let store = self.db().store().clone();
            fresh = store.write(|w| -> Result<bool> {
                if !steve_store::operation_repo::set(
                    w,
                    &op.id,
                    state,
                    &json!({"version": version, "kind": kind, "commit": r.get("commit"),
                        "prev": r.get("prev"), "error": r.get("error"), "log": r.get("log")}),
                )? {
                    return Ok(false);
                }
                let approval_id = approval.id.clone();
                self.record_release_outcome(approval, &i.id, outcome, result)?;
                if ok {
                    self.db().timeline_add(&i.id, "steve", "sys", &text, None)?;
                    if current {
                        crate::thread::flowback::flow_quiet(
                            self.db(),
                            &i.id,
                            crate::thread::flowback::Update {
                                kind: "release",
                                text: version.clone().unwrap_or_default(),
                                ..Default::default()
                            },
                        );
                    }
                } else if current {
                    if abandoned {
                        self.release_unknown_for(
                            &i.id,
                            &text,
                            Some(steve_store::DecisionSource::Revision {
                                revision: format!("release_unknown:{approval_id}"),
                            }),
                        )?;
                    } else {
                        self.fail_with_source(
                            &i.id,
                            crate::marks::fail_reason::RELEASE,
                            &text,
                            Some(steve_store::DecisionSource::Revision {
                                revision: format!("release_fail:{approval_id}"),
                            }),
                        )?;
                    }
                }
                Ok(true)
            })?;
        } else if item.is_some() {
            metrics::counter!("steve_item_stale_delivery_total").increment(1);
        }
        if fresh {
            let ws = item
                .as_ref()
                .map(|i| i.workspace_id.clone())
                .unwrap_or_else(|| WS.into());
            let item_id = item.as_ref().map(|i| i.id.as_str());
            let class = match (ok, item_id) {
                (true, id) => steve_store::notify::NoticeClass::success(id),
                (false, Some(id)) => steve_store::notify::NoticeClass::item_fail(id),
                (false, None) => steve_store::notify::NoticeClass::itemless_fail(
                    steve_store::notify::NoticeCause::UnlinkedRelease {
                        version: version.as_deref().unwrap_or(""),
                    },
                ),
            };
            steve_store::notify::post(self.db().store(), &ws, "release", class, &text)?;
        }
        /* only now the file says it was reported: a crash before this reports it again, harmlessly */
        if let Some(o) = r.as_object_mut() {
            o.insert("reported".into(), Value::Bool(true));
        }
        std::fs::write(&f, pretty1(&r))?;
        Ok(())
    }
}

impl Tx<'_> {
    fn running_release(
        &self,
        operation: &str,
        item: &str,
    ) -> Result<Option<(steve_store::ItemOperation, Decision)>> {
        let Some(op) = self
            .db()
            .store()
            .items()
            .operation(operation)?
            .filter(|op| {
                op.item_id == item && op.kind == crate::cycle::OP_RELEASE && op.status == "running"
            })
        else {
            return Ok(None);
        };
        let Some(approval) = op.effect_id.as_deref() else {
            return Ok(None);
        };
        let Some(approval) = self
            .db()
            .decision(approval)?
            .filter(|d| d.item_id.as_deref() == Some(item) && d.subject_type == "release")
        else {
            return Ok(None);
        };
        Ok(Some((op, approval)))
    }

    fn release_is_current(
        &self,
        item: &Item,
        operation: &steve_store::ItemOperation,
    ) -> Result<bool> {
        Ok(!item.is_closed()
            && operation.cycle == item.cycle
            && operation.revision == item.delivery_revision
            && operation.evidence.get("scope").and_then(Value::as_i64)
                == Some(self.scope_revision(&item.id)?))
    }

    /// The process we started exited without reporting its operation.
    fn unreported(&mut self, item: &str, operation: &str) -> Result<()> {
        let Some((op, approval)) = self.running_release(operation, item)? else {
            return Ok(());
        };
        let i = self.item(item)?;
        let why = format!("{NO_RESULT}，不知道有没有发布；请看发布日志");
        let current = self.release_is_current(&i, &op)?;
        let store = self.db().store().clone();
        store.write(|w| {
            steve_store::operation_repo::set(w, &op.id, "failed", &json!({"reason": NO_RESULT}))?;
            self.record_release_outcome(approval, item, "failed", json!({"reason": NO_RESULT}))?;
            if current {
                self.fail(item, crate::marks::fail_reason::RELEASE, &why)?;
            }
            steve_store::notify::post_in(
                w,
                &i.workspace_id,
                "release",
                steve_store::notify::NoticeClass::item_fail(item),
                &why,
            )?;
            Ok(())
        })
    }

    /// The Node refused or failed to start the release step before any command ran.
    fn release_not_started(&mut self, item: &str, operation: &str, reason: &str) -> Result<()> {
        let Some((op, approval)) = self.running_release(operation, item)? else {
            return Ok(());
        };
        let i = self.item(item)?;
        let current = self.release_is_current(&i, &op)?;
        let text = format!("The release was approved but did not go out: {reason}");
        let params = json!({ "reason": reason });
        self.settle_item_operation(&op.id, "failed", json!({"reason": reason}))?;
        let store = self.db().store().clone();
        store.write(|w| {
            self.record_release_outcome(approval, item, "not_released", json!({"reason": reason}))?;
            steve_store::notify::post_coded_in(
                w,
                &i.workspace_id,
                "release",
                steve_store::notify::NoticeClass::item_fail(item),
                &text,
                "hub.notice.not_released",
                &params,
            )?;
            if current {
                self.fail(
                    item,
                    crate::marks::fail_reason::RELEASE,
                    &format!("{reason}，没有发布"),
                )?;
            }
            Ok(())
        })
    }

    /// The Node terminated the release step's process group when it exceeded its time limit.
    fn release_timed_out(&mut self, item: &str, operation: &str, timeout: Duration) -> Result<()> {
        let Some((op, approval)) = self.running_release(operation, item)? else {
            return Ok(());
        };
        let i = self.item(item)?;
        let limit = format_timeout_zh(timeout);
        let reason = steve_i18n::t!("core.release.timed_out", limit = limit);
        let why = format!("{reason}；请看发布日志");
        let current = self.release_is_current(&i, &op)?;
        let store = self.db().store().clone();
        store.write(|w| {
            steve_store::operation_repo::set(
                w,
                &op.id,
                "failed",
                &json!({"reason": reason, "timed_out": true}),
            )?;
            self.record_release_outcome(
                approval,
                item,
                "failed",
                json!({"reason": reason, "timed_out": true}),
            )?;
            if current {
                self.fail(item, crate::marks::fail_reason::RELEASE, &why)?;
            }
            steve_store::notify::post_in(
                w,
                &i.workspace_id,
                "release",
                steve_store::notify::NoticeClass::item_fail(item),
                &why,
            )?;
            Ok(())
        })
    }

    /// Execution started on the Node, but ended with an unknown outcome: never retry blindly.
    fn release_unknown_exec(&mut self, item: &str, operation: &str, detail: &str) -> Result<()> {
        let Some((op, approval)) = self.running_release(operation, item)? else {
            return Ok(());
        };
        let i = self.item(item)?;
        let reason = format!("发布结果未知（{detail}）");
        let current = self.release_is_current(&i, &op)?;
        let approval_id = approval.id.clone();
        let store = self.db().store().clone();
        store.write(|w| {
            steve_store::operation_repo::set(w, &op.id, "unknown", &json!({"reason": reason}))?;
            self.record_release_outcome(approval, item, "unknown", json!({"reason": reason}))?;
            if current {
                self.release_unknown_for(
                    item,
                    &reason,
                    Some(steve_store::DecisionSource::Revision {
                        revision: format!("release_unknown:{approval_id}"),
                    }),
                )?;
            }
            steve_store::notify::post_in(
                w,
                &i.workspace_id,
                "release",
                steve_store::notify::NoticeClass::item_fail(item),
                &reason,
            )?;
            Ok(())
        })
    }
}

/// Appends the Node-captured release output and status summary to the release log file.
fn write_release_log(log: &Path, outcome: &ReleaseExecOutcome) {
    let mut buf = String::new();
    match outcome {
        ReleaseExecOutcome::Exited {
            code,
            stdout,
            stderr,
            truncated,
        } => {
            if !stdout.is_empty() {
                buf.push_str(stdout);
                if !stdout.ends_with('\n') {
                    buf.push('\n');
                }
            }
            if !stderr.is_empty() {
                buf.push_str(stderr);
                if !stderr.ends_with('\n') {
                    buf.push('\n');
                }
            }
            if *truncated {
                buf.push_str("[output truncated at cap]\n");
            }
            if let Some(c) = code {
                buf.push_str(&format!("[exit status: {c}]\n"));
            } else {
                buf.push_str("[terminated by signal]\n");
            }
        }
        ReleaseExecOutcome::TimedOut {
            stdout,
            stderr,
            truncated,
        } => {
            if !stdout.is_empty() {
                buf.push_str(stdout);
                if !stdout.ends_with('\n') {
                    buf.push('\n');
                }
            }
            if !stderr.is_empty() {
                buf.push_str(stderr);
                if !stderr.ends_with('\n') {
                    buf.push('\n');
                }
            }
            if *truncated {
                buf.push_str("[output truncated at cap]\n");
            }
            buf.push_str("[timed out; process group terminated]\n");
        }
        ReleaseExecOutcome::NotStarted { reason } => {
            buf.push_str(&format!("[not started: {reason}]\n"));
        }
        ReleaseExecOutcome::Unknown { reason } => {
            buf.push_str(&format!("[unknown outcome: {reason}]\n"));
        }
    }
    if let Err(e) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .and_then(|mut f| std::io::Write::write_all(&mut f, buf.as_bytes()))
    {
        tracing::warn!(path = %log.display(), "write release log failed: {e}");
    }
}

/// last.json says a release is in progress.
fn pending(f: &Path) -> bool {
    std::fs::read_to_string(f)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .is_some_and(|r| {
            r.get("pending").is_some_and(truthy) && !r.get("reported").is_some_and(truthy)
        })
}

/// A pending release nobody will finish: no live process holds `releases/.release.lock`, or it was
/// written (`at`, epoch seconds) longer than [`PENDING_LIMIT_S`] ago.
pub(crate) fn pending_abandoned(last: &Path, at: Option<i64>, now_s: i64) -> bool {
    if at.is_some_and(|at| now_s - at > PENDING_LIMIT_S) {
        return true;
    }
    let lock = last.with_file_name(".release.lock");
    !lock_holder(&lock).is_some_and(alive)
}

/// The pid holding a write lock on `f` (`fcntl` `F_WRLCK` on `releases/.release.lock`).
pub(crate) fn lock_holder(f: &Path) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f)
        .ok()?;
    // SAFETY: a zeroed flock is a valid argument; F_GETLK only fills it in.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    // SAFETY: the fd is open for the duration of the call and `fl` outlives it.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut fl) };
    (rc == 0 && fl.l_type != libc::F_UNLCK as libc::c_short).then_some(fl.l_pid)
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 0
        && (unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// True when a project's configured release command targets the retired Steve runtime release
/// scripts (`ops/release.sh` or `schema_gate.py`).
fn is_legacy_steve_release_cmd(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    trimmed == "ops/release.sh"
        || trimmed.ends_with("/ops/release.sh")
        || trimmed.contains("ops/release.sh")
        || trimmed.contains("schema_gate.py")
}

/// `${script ?? "没有配置"}` for the missing-script failure.
fn item_project_script(t: &Tx, project: &Option<String>) -> Result<String> {
    Ok(t.db()
        .project(project.as_deref())?
        .and_then(|p| p.release)
        .map(|r| r.cmd)
        .filter(|c| !c.trim().is_empty())
        .unwrap_or_else(|| "没有配置".into()))
}

/// `JSON.stringify(v, null, 1)`
fn pretty1(v: &Value) -> String {
    let mut buf = Vec::new();
    let fmt = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, fmt);
    if v.serialize(&mut ser).is_err() {
        return v.to_string();
    }
    String::from_utf8(buf).unwrap_or_else(|_| v.to_string())
}

impl Core {
    /// Settles a Node-executed release step after [`ReleaseExecutor::run`] returns.
    fn finish_release_exec(
        &self,
        generation: u64,
        started_at: Instant,
        timeout: Duration,
        outcome: ReleaseExecOutcome,
    ) {
        let mut t = self.tx();
        if !t
            .st
            .releasing
            .as_ref()
            .is_some_and(|r| r.generation == generation)
        {
            return;
        }
        let release = t.st.releasing.take();
        if let Err(e) = t.end_hold() {
            tracing::error!("end hold {e}");
        }
        let elapsed_s = started_at.elapsed().as_secs_f64();
        let Some(release) = release else {
            return;
        };
        let Some(operation) = release.operation else {
            return;
        };
        let metric_outcome: &'static str = match outcome {
            ReleaseExecOutcome::NotStarted { reason } => {
                let why = format!("发布脚本没有启动（{reason}）");
                if let Err(e) = t.release_not_started(&release.item, &operation, &why) {
                    tracing::error!("release not started {e}");
                }
                "not_started"
            }
            ReleaseExecOutcome::TimedOut { .. } => {
                if let Err(e) = t
                    .report_release()
                    .and_then(|()| t.release_timed_out(&release.item, &operation, timeout))
                {
                    tracing::error!("release timed out {e}");
                }
                match t
                    .db()
                    .store()
                    .items()
                    .operation(&operation)
                    .ok()
                    .flatten()
                    .map(|op| op.status)
                    .as_deref()
                {
                    Some("succeeded") => "exited",
                    _ => "timed_out",
                }
            }
            ReleaseExecOutcome::Unknown { reason } => {
                if let Err(e) = t
                    .report_release()
                    .and_then(|()| t.release_unknown_exec(&release.item, &operation, &reason))
                {
                    tracing::error!("release unknown {e}");
                }
                match t
                    .db()
                    .store()
                    .items()
                    .operation(&operation)
                    .ok()
                    .flatten()
                    .map(|op| op.status)
                    .as_deref()
                {
                    Some("succeeded") => "exited",
                    Some("failed") => "failed",
                    _ => "unknown",
                }
            }
            ReleaseExecOutcome::Exited { .. } => {
                /* its result may have just been written: report it now rather than on the next poll;
                 * a step that ended without one must not leave the item "正在发布" forever */
                if let Err(e) = t
                    .report_release()
                    .and_then(|()| t.unreported(&release.item, &operation))
                {
                    tracing::error!("release done {e}");
                }
                match t
                    .db()
                    .store()
                    .items()
                    .operation(&operation)
                    .ok()
                    .flatten()
                    .map(|op| op.status)
                    .as_deref()
                {
                    Some("succeeded") => "exited",
                    Some("unknown") => "unknown",
                    _ => "failed",
                }
            }
        };
        metrics::counter!("steve_release_executions_total", "outcome" => metric_outcome)
            .increment(1);
        metrics::histogram!("steve_release_execution_duration_seconds", "outcome" => metric_outcome)
            .record(elapsed_s);
    }
}

impl Tx<'_> {
    /// A release whose result nobody knows: the requirement waits for you to check, nothing retries it.
    pub(crate) fn release_unknown_for(
        &mut self,
        item_id: &str,
        text: &str,
        source: Option<steve_store::DecisionSource>,
    ) -> Result<()> {
        let i = self.item(item_id)?;
        crate::lifecycle::supersede(self.db(), item_id, &["fail"], "发布结果未知")?;
        let source = source.unwrap_or_else(|| steve_store::DecisionSource::Revision {
            revision: format!("release_unknown:{}:{}", i.cycle, crate::util::sha(text)),
        });
        let opts = vec!["release_live".into(), "release_retry".into(), "look".into()];
        let release_card = steve_store::card_fallback::synthesize_card(
            "fail",
            "item",
            item_id,
            Some(item_id),
            None,
            "线上发布状态不明，请核实？",
            None,
            &format!("- **情况说明**：{text}\n- 请确认线上版本是否已经生效，避免重复发布"),
            &opts,
            false,
        );
        self.db().decision_create(crate::repo::NewDecision {
            workspace_id: i.workspace_id.clone(),
            kind: "fail".into(),
            subject_type: "item".into(),
            subject_id: item_id.into(),
            item_id: Some(item_id.into()),
            question: format!("{text}。请核对线上版本：已经上线，还是需要重新发布？"),
            options: Some(opts),
            requested_by: "steve".into(),
            source: Some(source),
            card: Some(release_card),
            ..Default::default()
        })?;
        Ok(())
    }
}
