//! Bot use of secrets: `steve_secret_use` asks, the user approves (or a
//! grant covers it), Steve runs the command with the values injected and gives back its output.
//!
//! - Every use is a decision `{kind:"approve", subject_type:"secret_use"}` unless an open grant of this
//!   bot on this item covers the session's scope (its project, or `{"scratch":true}`). `high` items and
//!   bank cards are never covered: their options are only `once` / `deny`; others also offer
//!   `grant_1h|8h|24h`.
//! - Covered: the command runs now and the tool returns `Exit code <n>.\n<output>`.
//! - Asked: the tool returns `Approval requested. ` + END (the integrator marks pending=approval like
//!   `steve_request_approval`). The answer reaches [`UseDecisions`]; it records the choice (and the
//!   grant) in the dispatch transaction and queues a job. The job runs after that transaction commits
//!   (it waits for the store's write lock and re-reads the row), runs the command and sends the result
//!   to the item's session through [`SessionSink`] (steve-core's `send`).
//! - The request itself (command, directory, injections) is held in memory between asking and
//!   answering: no table has columns for it and the schema is frozen. On restart open requests are
//!   expired ([`SecretUses::start`]) and their sessions told so.
//!
//! Nothing here holds a value except [`SecretUses::execute`], between decrypting and the end of the
//! run.
//!
//! On a Node (N0e-E7, with [`SecretUses::set_nodes`]): secret-injected commands execute
//! exclusively on the session's Node, in the session's workspace (`cwd` relative to it), and the
//! Node takes each value from the Hub when it starts ([`UseValues`]: decrypted then, once). A Node
//! that may not write files (any but the Hub's own machine) gets no `files`: the request is refused
//! before anything is asked or run. When no execution Node is available, the request is refused
//! with [`VaultError::NoExecutionNode`]; the Hub never executes project commands locally.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_store::{
    BotRows, Decision, DecisionRows, ItemReads, NewDecision, Read, SessionEvidence, W, now, uid,
    vault_items::VaultItems,
};
use tokio::sync::mpsc;

use super::grants::{self, add_grant};
use super::inject::{self, DEFAULT_TIMEOUT_S, How, Injection, MAX_TIMEOUT_S, RunOutput, RunSpec};
use super::items::templates::BANK_CARD;
use super::{Vault, VaultError, VaultResult};
use crate::decisions::{DecisionCx, DecisionHandler, DecisionOutcome, choice_result};
use crate::{ApiError, ApiResult};
use steve_store::secret_uses::{SecretUses as UseRows, UseRecord};
use steve_store::vault_items::{FieldRow, ItemFilter, ItemRow};

fn record_vault_exec_refusal(reason: &'static str) {
    metrics::counter!(
        "steve_security_refusals_total",
        "boundary" => "vault_exec",
        "reason" => reason
    )
    .increment(1);
}

/// The decisions' `subject_type`.
pub const SUBJECT: &str = "secret_use";
/// The tool result when the item doesn't exist or isn't visible, verbatim.
pub const NO_SUCH: &str = "No such credential. Call steve_secret_list.";
/// Same as steve-mcp's `END`; agents rely on this wording.
pub const END: &str = "End your turn now. The user's answer will arrive as your next message.";
/// Characters of output in the message to the session.
pub const MESSAGE_OUTPUT: usize = 8000;
pub const OPTIONS: [&str; 5] = ["once", "grant_1h", "grant_8h", "grant_24h", "deny"];
pub const OPTIONS_HIGH: [&str; 2] = ["once", "deny"];

const DAY_MS: i64 = 86_400_000;
/// Unanswered requests expire after a day.
const PENDING_MS: i64 = DAY_MS;
/// Use rows are kept for a year.
const RETENTION_MS: i64 = 365 * DAY_MS;
const PURPOSE_MAX: usize = 500;
const COMMAND_MAX: usize = 8000;

/// steve-core's “send to the item's active session” (`send`): prompt the session if it is not
/// ended, otherwise start a new session on the item with this text. The integrator implements it.
#[async_trait]
pub trait SessionSink: Send + Sync {
    async fn send(&self, ws: &str, item_id: Option<&str>, session_id: Option<&str>, text: &str);
}

/// Where a session's secret uses run on a Node (N0e-E7). The integrator implements it on its Nodes.
#[async_trait]
pub trait UseNodes: Send + Sync {
    /// The Node `session` (of `ws`) works on. Returns [`VaultError::NoExecutionNode`] or a
    /// placement/policy error when no execution Node is available.
    async fn place(&self, ws: &str, session: &str) -> VaultResult<NodePlace>;
    /// Runs `u` there. The Node takes the values from `values`, one field at a time.
    async fn run(&self, u: NodeUse, values: Arc<dyn UseValues>) -> RunOutput;
}

/// The Node a session works on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodePlace {
    /// `secret_uses.device_id`.
    pub device: String,
    /// It may get a value as a temp file (`files`): only the Hub's own machine's Node.
    pub files: bool,
}

/// One use to run on a Node. Holds no value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeUse {
    pub use_id: String,
    pub ws: String,
    pub session: String,
    /// Inside the session's workspace, `/`-separated, never `..` (`None`: the workspace itself).
    pub cwd: Option<String>,
    pub command: String,
    pub injections: Vec<Injection>,
    pub timeout: Duration,
}

/// The values of one use, for its Node: a field's value, decrypted when the Node takes it.
pub trait UseValues: Send + Sync {
    /// Blocking (it reads the store). Only the use's own fields.
    fn value(&self, label: &str) -> VaultResult<super::secret::SecretBytes>;
}

/// The values of one approved use (`labels` of `item`).
struct Values {
    vault: Vault,
    ws: String,
    item: String,
    labels: Vec<String>,
}

impl UseValues for Values {
    fn value(&self, label: &str) -> VaultResult<super::secret::SecretBytes> {
        if !self.labels.iter().any(|l| l == label) {
            return Err(ApiError::not_found("字段").into());
        }
        let mut v = self
            .vault
            .injection_values(&self.ws, &self.item, &[label.to_string()])?;
        let (_, value) = v
            .pop()
            .ok_or_else(|| VaultError::internal("no value for a field"))?;
        Ok(value)
    }
}

/// `cwd` of a request for a session on a Node, relative to its workspace: a relative path without
/// `..`, or an absolute one inside the session's own directory `workdir`.
fn node_cwd(workdir: &str, cwd: Option<&str>) -> VaultResult<Option<String>> {
    let outside =
        || -> VaultError { ApiError::rule(steve_i18n::t!("modules.vault.cwd_outside")).into() };
    let Some(c) = cwd.map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(None);
    };
    let rel = if c.starts_with('/') {
        let base = workdir.trim_end_matches('/');
        if base.is_empty() || !workdir.starts_with('/') {
            return Err(outside());
        }
        match c.strip_prefix(base) {
            Some("") => "",
            Some(rest) if rest.starts_with('/') => rest,
            _ => return Err(outside()),
        }
    } else {
        c
    };
    let mut parts = Vec::new();
    for p in rel.split('/') {
        match p {
            "" | "." => {}
            ".." => return Err(outside()),
            p if p.contains('\\') || p.contains('\0') => return Err(outside()),
            p => parts.push(p),
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join("/")))
}

/// The message after a denial, verbatim.
pub fn denied_message(title: &str) -> String {
    format!(
        "用户没有批准使用「{title}」。不要再尝试获取这个机密，换一种不需要它的做法，或者用 steve_ask 问用户。"
    )
}

/// The message after an approved run, verbatim; the output is cut to [`MESSAGE_OUTPUT`].
pub fn approved_message(title: &str, out: &RunOutput) -> String {
    let all = out.combined();
    let cut: String = all.chars().take(MESSAGE_OUTPUT).collect();
    format!(
        "用户批准了使用「{title}」。命令已执行，退出码 {}。输出：\n{cut}",
        out.code()
    )
}

/// What a bot asks for (the `steve_secret_use` arguments). Holds field labels, never values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UseRequest {
    /// Item id or exact title.
    pub item: String,
    pub purpose: String,
    pub command: String,
    /// Relative to the session's working directory.
    pub cwd: Option<String>,
    /// `VAR → field label`.
    pub env: Vec<(String, String)>,
    /// `VAR → field label`; VAR receives a temp file path.
    pub files: Vec<(String, String)>,
    pub stdin: Option<String>,
    pub timeout_s: Option<f64>,
}

/// The session a request comes from (resolved by steve-mcp from the bearer token).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UseCx {
    pub ws: String,
    /// The user the agent works for: personal vault items are theirs only.
    pub user: String,
    pub bot_id: String,
    pub item_id: Option<String>,
    pub session_id: Option<String>,
}

impl From<&crate::contacts::mcp::McpCx> for UseCx {
    fn from(c: &crate::contacts::mcp::McpCx) -> Self {
        Self {
            ws: c.ws.clone(),
            user: c.user.clone(),
            bot_id: c.bot_id.clone(),
            item_id: c.item_id.clone(),
            session_id: c.session_id.clone(),
        }
    }
}

/// What became of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UseOutcome {
    /// A grant covered it; this is the result.
    Ran { use_id: String, out: RunOutput },
    /// A decision is open.
    Asked { use_id: String, decision_id: String },
}

/// A request between asking and the answer.
#[derive(Debug, Clone)]
struct Pending {
    ws: String,
    item_id: String,
    title: String,
    bot_id: String,
    work_item: Option<String>,
    session_id: Option<String>,
    scope: Value,
    spec: RunSpec,
    /// Relative directory inside the session's workspace on its Node (`None`: workspace root).
    node_cwd: Option<String>,
}

impl Pending {
    fn labels(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for i in &self.spec.injections {
            if !out.contains(&i.label) {
                out.push(i.label.clone());
            }
        }
        out
    }
}

struct UseContext {
    session: String,
    item: ItemRow,
    fields: Vec<FieldRow>,
    workdir: String,
    work_item: Option<String>,
    project: Option<String>,
    bot_name: String,
}

fn request_injections(fields: &[FieldRow], r: &UseRequest) -> VaultResult<Vec<Injection>> {
    // injections: every label must be a field of the item, every VAR valid and used once
    let mut injections = Vec::new();
    let mut vars: Vec<&str> = Vec::new();
    let labels: Vec<&str> = fields.iter().map(|f| f.label.as_str()).collect();
    let check_label = |l: &str| -> VaultResult<()> {
        if labels.contains(&l) {
            Ok(())
        } else {
            Err(ApiError::rule(format!(
                "No field \"{l}\" in this credential. Its fields: {}.",
                labels.join(", ")
            ))
            .into())
        }
    };
    for (how, list) in [(How::Env, &r.env), (How::File, &r.files)] {
        for (var, label) in list {
            if !inject::valid_var(var) {
                return Err(
                    ApiError::rule(format!("\"{var}\" is not a valid variable name.")).into(),
                );
            }
            if vars.contains(&var.as_str()) {
                return Err(ApiError::rule(format!("Variable {var} is given twice.")).into());
            }
            vars.push(var);
            check_label(label)?;
            injections.push(Injection {
                var: var.clone(),
                label: label.clone(),
                how,
            });
        }
    }
    if let Some(l) = &r.stdin {
        check_label(l)?;
        injections.push(Injection {
            var: String::new(),
            label: l.clone(),
            how: How::Stdin,
        });
    }
    if injections.is_empty() {
        return Err(ApiError::rule(
            "Nothing to inject: name at least one field in env, files or stdin.",
        )
        .into());
    }
    Ok(injections)
}

fn pending_use(
    cx: &UseCx,
    r: &UseRequest,
    place: &NodePlace,
    context: &UseContext,
    injections: Vec<Injection>,
) -> VaultResult<Pending> {
    let UseContext {
        item,
        workdir,
        work_item,
        project,
        ..
    } = context;
    let session = context.session.as_str();
    if !place.files && injections.iter().any(|i| i.how == How::File) {
        record_vault_exec_refusal("files_not_allowed");
        return Err(ApiError::rule(steve_i18n::t!("modules.vault.files_remote")).into());
    }
    let rel = node_cwd(workdir, r.cwd.as_deref())?;
    let cwd = match &rel {
        Some(rel) => Path::new(workdir).join(rel),
        None => PathBuf::from(workdir),
    };
    let secs = r
        .timeout_s
        .filter(|t| t.is_finite() && *t > 0.0)
        .map_or(DEFAULT_TIMEOUT_S, |t| {
            (t.ceil() as u64).clamp(1, MAX_TIMEOUT_S)
        });
    let scope = match &project {
        Some(p) => json!({ "project_id": p }),
        None => json!({ "scratch": true }),
    };
    let use_id = uid("su");
    Ok(Pending {
        ws: cx.ws.clone(),
        item_id: item.id.clone(),
        title: item.title.clone(),
        bot_id: cx.bot_id.clone(),
        work_item: work_item.clone(),
        session_id: Some(session.to_string()),
        scope: scope.clone(),
        spec: RunSpec {
            use_id: use_id.clone(),
            cwd,
            command: r.command.clone(),
            injections,
            timeout: Duration::from_secs(secs),
        },
        node_cwd: rel,
    })
}

fn pending_row(
    cx: &UseCx,
    r: &UseRequest,
    place: &NodePlace,
    context: &UseContext,
    pending: &Pending,
) -> UseRecord {
    let item = &context.item;
    let work_item = &context.work_item;
    let use_id = &pending.spec.use_id;
    let session = context.session.as_str();
    let shown = r.command.clone();
    let at = now();
    UseRecord {
        id: use_id.clone(),
        workspace_id: cx.ws.clone(),
        item_id: item.id.clone(),
        actor_type: "bot".into(),
        actor_id: cx.bot_id.clone(),
        session_id: Some(session.to_string()),
        work_item_id: work_item.clone(),
        purpose: r.purpose.trim().into(),
        mode: mode_of(&pending.spec.injections).into(),
        command: Some(shown.clone()),
        fields: pending.labels(),
        decision_id: None,
        grant_id: None,
        device_id: place.device.clone(),
        status: "pending".into(),
        exit_code: None,
        created: at,
        finished: None,
        run_id: None,
    }
}

struct ExpiredUse {
    use_id: String,
    ws: String,
    item: Option<String>,
    session: Option<String>,
    text: String,
}

enum Job {
    Run(String),
    Denied(String),
}

/// The secret-use service. Cheap to clone.
#[derive(Clone)]
pub struct SecretUses(Arc<Inner>);

struct Inner {
    vault: Vault,
    sink: Arc<dyn SessionSink>,
    pending: Mutex<HashMap<String, Pending>>,
    nodes: std::sync::OnceLock<Arc<dyn UseNodes>>,
    jobs: mpsc::UnboundedSender<Job>,
    rx: Mutex<Option<mpsc::UnboundedReceiver<Job>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `ITEM_VAR ← 令牌`, `KEY ← 私钥（文件）`, `标准输入 ← 密码`.
fn injection_text(inj: &[Injection]) -> String {
    inj.iter()
        .map(|i| match i.how {
            How::Env => format!("{} ← {}", i.var, i.label),
            How::File => format!("{} ← {}（文件）", i.var, i.label),
            How::Stdin => format!("标准输入 ← {}", i.label),
        })
        .collect::<Vec<_>>()
        .join("、")
}

fn mode_of(inj: &[Injection]) -> &'static str {
    [How::Env, How::File, How::Stdin]
        .into_iter()
        .find(|h| inj.iter().any(|i| i.how == *h))
        .map_or("env", How::mode)
}

/// The item a bot names: an id, or an exact title, among the items `user` sees (never the system
/// vault). Several items with that title → `400` listing their ids.
fn find_item(c: &mut impl Read, ws: &str, user: &str, name: &str) -> VaultResult<ItemRow> {
    let name = name.trim();
    if let Ok((i, _)) = super::items::own_item(c, ws, user, name) {
        return Ok(i);
    }
    let all = VaultItems(c).list(ws, user, &ItemFilter::default())?;
    let hits: Vec<ItemRow> = all.into_iter().filter(|i| i.title == name).collect();
    match hits.len() {
        0 => Err(ApiError::not_found("条目").into()),
        1 => Ok(hits
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::not_found("条目"))?),
        _ => Err(ApiError::rule(format!(
            "Several credentials are titled \"{name}\": {}. Use the id.",
            hits.iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .into()),
    }
}

impl SecretUses {
    pub fn new(vault: Vault, sink: Arc<dyn SessionSink>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self(Arc::new(Inner {
            vault,
            sink,
            pending: Mutex::default(),
            nodes: std::sync::OnceLock::new(),
            jobs: tx,
            rx: Mutex::new(Some(rx)),
        }))
    }

    pub fn vault(&self) -> &Vault {
        &self.0.vault
    }

    /// Runs the uses of sessions on their execution Node ([`UseNodes`]). Set once, at startup.
    pub fn set_nodes(&self, nodes: Arc<dyn UseNodes>) {
        let _ = self.0.nodes.set(nodes);
    }

    /// The handler to register: `registry.decision(use::SUBJECT, uses.decision_handler())`.
    pub fn decision_handler(&self) -> Box<dyn DecisionHandler> {
        Box::new(UseDecisions(self.clone()))
    }

    /// At startup, inside the runtime: fails uses that were running when the Hub stopped, expires
    /// the requests still waiting (their commands were only in memory) and tells their sessions;
    /// then starts the job worker and the hourly retention cleanup.
    pub fn start(&self) {
        match self.expire_waiting(i64::MAX, true) {
            Ok(notes) => self.notify(notes),
            Err(e) => tracing::error!(error = %e, "vault: startup cleanup of secret uses failed"),
        }
        let Some(mut rx) = lock(&self.0.rx).take() else {
            return;
        };
        let me = self.clone();
        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                let me = me.clone();
                tokio::spawn(async move { me.job(job).await });
            }
        });
        let me = self.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval(Duration::from_secs(3600));
            t.tick().await;
            loop {
                t.tick().await;
                if let Err(e) = me.hourly().await {
                    tracing::error!(error = %e, "vault: hourly cleanup failed");
                }
            }
        });
    }

    /// Log retention is independent of approval deadlines.
    pub async fn hourly(&self) -> VaultResult<()> {
        self.0
            .vault
            .blocking(move |v| {
                v.store().write(|tx| {
                    UseRows(tx).delete_before(now() - RETENTION_MS)?;
                    Ok::<_, VaultError>(())
                })
            })
            .await
    }

    pub fn next_expiry(r: &mut impl steve_store::Read) -> steve_store::Result<Option<i64>> {
        Ok(UseRows(r).first_pending_at()?.map(|at| at + PENDING_MS))
    }

    pub fn expire_due(&self, at: i64) -> VaultResult<()> {
        let expired = self.expire_waiting(at - PENDING_MS, false)?;
        self.notify(expired);
        Ok(())
    }

    fn notify(&self, notes: Vec<ExpiredUse>) {
        if notes.is_empty() {
            return;
        }
        {
            let mut pending = lock(&self.0.pending);
            for note in &notes {
                pending.remove(&note.use_id);
            }
        }
        let sink = self.0.sink.clone();
        tokio::spawn(async move {
            for note in notes {
                sink.send(
                    &note.ws,
                    note.item.as_deref(),
                    note.session.as_deref(),
                    &note.text,
                )
                .await;
            }
        });
    }

    /// Invalidate uncommitted in-memory requests on restart, or close those that have timed out.
    fn expire_waiting(&self, before: i64, startup: bool) -> VaultResult<Vec<ExpiredUse>> {
        let store = self.0.vault.store();
        store.write(|tx| {
            let at = now();
            let mut notes = Vec::new();
            if startup {
                for u in UseRows(tx).in_status("running", i64::MAX, u64::MAX / 2)? {
                    UseRows(tx).transition(&u.id, "running", "failed", None, None, Some(at))?;
                    tx.audit(&u.workspace_id, "steve", "vault.use_failed", &u.item_id, &json!({"use": u.id, "reason": "restart"}))?;
                    publish(tx, &u);
                }
            }
            let limit = if startup { i64::MAX as u64 } else { 64 };
            for u in UseRows(tx).in_status("pending", before, limit)? {
                UseRows(tx).transition(&u.id, "pending", "expired", None, None, Some(at))?;
                if let Some(d) = &u.decision_id {
                    steve_store::decision_repo::expire_unapplied(tx, d, &json!({"expired": true}))?;
                }
                tx.audit(&u.workspace_id, "steve", "vault.use_expired", &u.item_id, &json!({"use": u.id}))?;
                publish(tx, &u);
                let title = VaultItems(tx).item(&u.item_id)?.map(|i| i.title).unwrap_or_default();
                let text = if startup {
                    format!("请求使用「{title}」的审批在 Steve 重启时失效了。需要的话请重新调用 steve_secret_use。")
                } else {
                    format!("用户一天内没有处理使用「{title}」的请求，请求已失效。需要的话请重新调用 steve_secret_use，或者换一种做法。")
                };
                notes.push(ExpiredUse {
                    use_id: u.id, ws: u.workspace_id, item: u.work_item_id, session: u.session_id, text,
                });
            }
            Ok(notes)
        })
    }

    /// `steve_secret_use`: runs now under a grant, or opens a decision.
    /// Requires an isolated execution Node; refuses with [`VaultError::NoExecutionNode`] when none
    /// is available rather than running commands inside the Hub process.
    pub async fn request(&self, cx: &UseCx, r: UseRequest) -> VaultResult<UseOutcome> {
        let session = cx
            .session_id
            .as_deref()
            .ok_or_else(|| ApiError::rule("steve_secret_use only works inside a Steve session."))?;
        let Some(nodes) = self.0.nodes.get() else {
            record_vault_exec_refusal("no_nodes_backend");
            return Err(VaultError::NoExecutionNode);
        };
        let place = nodes.place(&cx.ws, session).await?;
        let me = self.clone();
        let cx2 = cx.clone();
        let prepared = self
            .0
            .vault
            .blocking(move |_| me.prepare(&cx2, &r, &place))
            .await?;
        match prepared {
            Prepared::Asked {
                use_id,
                decision_id,
            } => Ok(UseOutcome::Asked {
                use_id,
                decision_id,
            }),
            Prepared::Run { use_id, pending } => {
                let out = self.execute(&use_id, &pending).await;
                Ok(UseOutcome::Ran { use_id, out })
            }
        }
    }

    fn prepare(&self, cx: &UseCx, r: &UseRequest, place: &NodePlace) -> VaultResult<Prepared> {
        let mut chk = crate::Check::new();
        chk.len("purpose", r.purpose.trim(), 1, PURPOSE_MAX).len(
            "command",
            r.command.trim(),
            1,
            COMMAND_MAX,
        );
        chk.done()?;
        let session = cx
            .session_id
            .as_deref()
            .ok_or_else(|| ApiError::rule("steve_secret_use only works inside a Steve session."))?;
        let context = self.use_context(cx, r, session)?;
        let injections = request_injections(&context.fields, r)?;
        let pending = pending_use(cx, r, place, &context, injections)?;
        let use_id = pending.spec.use_id.clone();
        let mut row = pending_row(cx, r, place, &context, &pending);
        let store = self.0.vault.store();
        let item = &context.item;
        let grant = self
            .0
            .vault
            .read(|r| grants::covering(r, &cx.ws, item, &cx.bot_id, &pending.scope))?;
        if let Some(g) = grant {
            row.status = "running".into();
            row.grant_id = Some(g.clone());
            store.write(|tx| {
                UseRows(tx).insert(&row)?;
                tx.audit(
                    &cx.ws,
                    &cx.bot_id,
                    "vault.use_start",
                    &item.id,
                    &json!({"use": use_id, "grant": g, "mode": row.mode, "fields": row.fields}),
                )?;
                publish(tx, &row);
                Ok::<_, VaultError>(())
            })?;
            return Ok(Prepared::Run {
                use_id,
                pending: Box::new(pending),
            });
        }
        self.ask_use(cx, r, &context, pending, row)
    }

    fn use_context(&self, cx: &UseCx, r: &UseRequest, session: &str) -> VaultResult<UseContext> {
        let (item, fields, workdir, work_item, project, bot_name) = self.0.vault.read(|c| {
            let (cwd, s_item) = SessionEvidence(c)
                .workdir(&cx.ws, session)?
                .ok_or_else(|| ApiError::not_found("会话"))?;
            let item = find_item(c, &cx.ws, &cx.user, &r.item)?;
            let fields = VaultItems(c).fields(&item.id)?;
            let work_item = cx.item_id.clone().or(s_item);
            let project = match &work_item {
                Some(w) => ItemReads(c).project_id(&cx.ws, w)?.flatten(),
                None => None,
            };
            let bot = BotRows(c)
                .name(&cx.bot_id)?
                .unwrap_or_else(|| cx.bot_id.clone());
            Ok::<_, VaultError>((item, fields, cwd, work_item, project, bot))
        })?;
        Ok(UseContext {
            session: session.to_string(),
            item,
            fields,
            workdir,
            work_item,
            project,
            bot_name,
        })
    }

    fn ask_use(
        &self,
        cx: &UseCx,
        r: &UseRequest,
        context: &UseContext,
        pending: Pending,
        row: UseRecord,
    ) -> VaultResult<Prepared> {
        let store = self.0.vault.store();
        let item = &context.item;
        let bot_name = &context.bot_name;
        let work_item = &context.work_item;
        let session = context.session.as_str();
        let use_id = pending.spec.use_id.clone();
        let shown = &r.command;
        let cwd = &pending.spec.cwd;
        let high = !grants::grantable(item);
        let mut question = format!("{bot_name} 想用「{}」：{}", item.title, r.purpose.trim());
        if item.template == BANK_CARD {
            question.push_str("（这次使用可能涉及付款）");
        }
        let draft = format!(
            "命令：{shown}\n目录：{}\n注入：{}",
            cwd.display(),
            injection_text(&pending.spec.injections)
        );
        let options: Vec<String> = if high {
            OPTIONS_HIGH.iter().map(|s| s.to_string()).collect()
        } else {
            OPTIONS.iter().map(|s| s.to_string()).collect()
        };
        let mut synth = steve_store::card_fallback::synthesize_card(
            "approve",
            SUBJECT,
            &use_id,
            work_item.as_deref(),
            Some(session),
            &question,
            None,
            &draft,
            &options,
            false,
        );
        let item_short = steve_types::clip_display_chars(&item.title, 8);
        let vault_card = steve_types::build_template_card(&steve_types::TemplateCardInput {
            title: format!("允许使用密钥「{item_short}」？"),
            impact: if item.template == BANK_CARD {
                "同意后，本次操作将读取付款/银行卡机密，请注意核对金额与用途".into()
            } else {
                "同意后，助手将按限定用途使用这项保险箱密钥".into()
            },
            body: format!(
                "- **发起方**：{bot_name}\n- **用途说明**：{}\n- **执行命令**：`{shown}`\n- **工作目录**：`{}`\n- **注入方式**：{}",
                r.purpose.trim(),
                cwd.display(),
                injection_text(&pending.spec.injections)
            ),
            sources: std::mem::take(&mut synth.sources),
            options: std::mem::take(&mut synth.options),
            terms: vec![steve_types::CardTerm {
                term: "worktree / 环境变量注入".into(),
                plain: "仅向当前这一步子进程临时提供所需凭证，不会把明文写进对话历史".into(),
            }],
            allow_free_text: true,
            fallback_used: false,
        });
        lock(&self.0.pending).insert(use_id.clone(), pending);
        let opened = store.write(|tx| {
            UseRows(tx).insert(&row)?;
            let d = DecisionRows(tx).open(&NewDecision {
                workspace_id: cx.ws.clone(),
                kind: "approve".into(),
                subject_type: SUBJECT.into(),
                subject_id: use_id.clone(),
                item_id: work_item.clone(),
                session_id: Some(session.to_string()),
                question: question.clone(),
                draft: Some(draft.clone()),
                options: Some(options.clone()),
                requested_by: cx.bot_id.clone(),
                question_template: None,
                source: Some(steve_store::DecisionSource::Record),
                wait: steve_types::WaitContract::bounded(
                    steve_types::WaitOwner::Owner,
                    row.created,
                    PENDING_MS,
                    steve_types::WaitTimeoutAction::Close,
                )
                .ok(),
                card: Some(vault_card),
            })?;
            UseRows(tx).set_decision(&use_id, &d.id)?;
            tx.audit(
                &cx.ws,
                &cx.bot_id,
                "vault.use_request",
                &item.id,
                &json!({"use": use_id, "decision": d.id, "mode": row.mode, "fields": row.fields}),
            )?;
            publish(tx, &row);
            Ok::<_, VaultError>(d.id)
        });
        match opened {
            Ok(decision_id) => Ok(Prepared::Asked {
                use_id,
                decision_id,
            }),
            Err(e) => {
                lock(&self.0.pending).remove(&use_id);
                Err(e)
            }
        }
    }

    /// Executes on the session's Node and records the result. Never runs commands in the Hub.
    async fn execute(&self, use_id: &str, p: &Pending) -> RunOutput {
        let Some(nodes) = self.0.nodes.get() else {
            record_vault_exec_refusal("no_nodes_backend");
            let out = RunOutput {
                exit_code: None,
                timed_out: false,
                stdout: String::new(),
                stderr: String::new(),
                error: Some(VaultError::NoExecutionNode.to_string()),
            };
            return self.record(use_id, out).await;
        };
        let values = Arc::new(Values {
            vault: self.0.vault.clone(),
            ws: p.ws.clone(),
            item: p.item_id.clone(),
            labels: p.labels(),
        });
        let u = NodeUse {
            use_id: use_id.to_string(),
            ws: p.ws.clone(),
            session: p.session_id.clone().unwrap_or_default(),
            cwd: p.node_cwd.clone(),
            command: p.spec.command.clone(),
            injections: p.spec.injections.clone(),
            timeout: p.spec.timeout,
        };
        let out = nodes.run(u, values).await;
        self.record(use_id, out).await
    }

    /// Records how a use ran.
    async fn record(&self, use_id: &str, out: RunOutput) -> RunOutput {
        let (id, o) = (use_id.to_string(), out.clone());
        let recorded = self
            .0
            .vault
            .blocking(move |v| {
                v.store().write(|tx| {
                    let to = if o.ok() { "ok" } else { "failed" };
                    let Some(u) = UseRows(tx).get(&id)? else {
                        return Ok(());
                    };
                    UseRows(tx).transition(&id, "running", to, None, Some(i64::from(o.code())), Some(now()))?;
                    tx.audit(&u.workspace_id,
                        &u.actor_id,
                        "vault.use",
                        &u.item_id,
                        &json!({"use": id, "mode": u.mode, "fields": u.fields, "exit_code": o.code(),
                                "timed_out": o.timed_out, "grant": u.grant_id, "decision": u.decision_id}),
                    )?;
                    publish(tx, &u);
                    Ok::<_, VaultError>(())
                })
            })
            .await;
        if let Err(e) = recorded {
            tracing::error!(error = %e, "vault: could not record a secret use");
        }
        tracing::info!(use_id, code = out.code(), "vault: secret use ran");
        out
    }

    /// Waits until the use left `pending` (the answering transaction committed) and is in `want`.
    async fn claim(&self, use_id: &str, want: &str) -> Option<UseRecord> {
        for _ in 0..50 {
            let id = use_id.to_string();
            let u = self
                .0
                .vault
                .blocking(move |v| Ok(v.store().read(|r| UseRows(r).get(&id))?))
                .await
                .ok()
                .flatten()?;
            if u.status == want {
                return Some(u);
            }
            if u.status != "pending" {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }

    async fn job(&self, job: Job) {
        match job {
            Job::Run(id) => {
                if self.claim(&id, "running").await.is_none() {
                    return;
                }
                let Some(p) = lock(&self.0.pending).remove(&id) else {
                    return;
                };
                let out = self.execute(&id, &p).await;
                let text = approved_message(&p.title, &out);
                self.0
                    .sink
                    .send(
                        &p.ws,
                        p.work_item.as_deref(),
                        p.session_id.as_deref(),
                        &text,
                    )
                    .await;
            }
            Job::Denied(id) => {
                if self.claim(&id, "denied").await.is_none() {
                    return;
                }
                let Some(p) = lock(&self.0.pending).remove(&id) else {
                    return;
                };
                self.0
                    .sink
                    .send(
                        &p.ws,
                        p.work_item.as_deref(),
                        p.session_id.as_deref(),
                        &denied_message(&p.title),
                    )
                    .await;
            }
        }
    }

    /// Requests waiting for an answer (tests, diagnostics).
    pub fn waiting(&self) -> usize {
        lock(&self.0.pending).len()
    }
}

enum Prepared {
    Run {
        use_id: String,
        pending: Box<Pending>,
    },
    Asked {
        use_id: String,
        decision_id: String,
    },
}

fn publish(tx: &mut W<'_>, u: &UseRecord) {
    tx.emit(steve_types::DomainEvent::from(
        steve_types::VaultEvent::Vault {
            id: {
                let value: String = u.item_id.clone();
                steve_types::VaultItemId::from(value)
            },
            ws: {
                let value: String = u.workspace_id.clone();
                steve_types::WorkspaceId::from(value)
            },
        },
    ));
}

/// The `secret_use` decision handler.
pub struct UseDecisions(SecretUses);

impl DecisionHandler for UseDecisions {
    fn resolve(&self, tx: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let inner = &self.0.0;
        let u = UseRows(tx)
            .get(&d.subject_id)?
            .filter(|u| u.workspace_id == cx.ws)
            .ok_or_else(|| ApiError::not_found("使用记录"))?;
        if u.status != "pending" {
            return Err(ApiError::conflict(steve_i18n::t!(
                "modules.vault.use_handled"
            )));
        }
        let Some(p) = lock(&inner.pending).get(&u.id).cloned() else {
            return Err(ApiError::conflict(steve_i18n::t!(
                "modules.vault.use_expired"
            )));
        };
        let at = now();
        let mut result = choice_result(cx);
        result["use"] = json!(u.id);
        let job = match cx.choice {
            "deny" => {
                UseRows(tx).transition(&u.id, "pending", "denied", None, None, Some(at))?;
                tx.audit(
                    cx.ws,
                    cx.actor,
                    "vault.use_denied",
                    &u.item_id,
                    &json!({"use": u.id, "decision": d.id}),
                )?;
                Job::Denied(u.id.clone())
            }
            "once" => {
                UseRows(tx).transition(&u.id, "pending", "running", None, None, None)?;
                Job::Run(u.id.clone())
            }
            c => {
                let hours = match c {
                    "grant_1h" => 1,
                    "grant_8h" => 8,
                    "grant_24h" => 24,
                    _ => return Err(ApiError::invalid("choice")),
                };
                let item = VaultItems(tx)
                    .item(&u.item_id)?
                    .filter(|i| i.status == "active")
                    .ok_or_else(|| ApiError::not_found("条目"))?;
                let g = add_grant(
                    tx,
                    cx.ws,
                    &item,
                    &p.bot_id,
                    &p.scope,
                    hours,
                    cx.actor,
                    Some(&d.id),
                )
                .map_err(|e| match e {
                    VaultError::Api(a) => a,
                    e => ApiError::Rule(e.to_string()),
                })?;
                UseRows(tx).transition(&u.id, "pending", "running", Some(&g), None, None)?;
                result["grant"] = json!(g);
                Job::Run(u.id.clone())
            }
        };
        publish(tx, &u);
        // runs after the commit: the job waits for the write lock and re-reads the row
        let _ = inner.jobs.send(job);
        Ok(result.into())
    }

    fn before_undo(&self, _: &mut W<'_>, _: &Decision) -> ApiResult<()> {
        Err(ApiError::rule(steve_i18n::t!(
            "modules.vault.use_not_undoable"
        )))
    }

    fn expire(&self, tx: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        if UseRows(tx).transition(&d.subject_id, "pending", "expired", None, None, Some(now()))? {
            lock(&self.0.0.pending).remove(&d.subject_id);
            if let Some(u) = UseRows(tx).get(&d.subject_id)? {
                publish(tx, &u);
            }
        }
        Ok(())
    }
}
