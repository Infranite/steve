//! Steve's short model calls use one model on the purpose's harness, with one absolute deadline. The router, chat answers and config drafts
//! are built here from data the caller collected under the core lock, so no lock is held while a model runs.

use crate::error::{CoreError, Result, msg};
use crate::repo::{Bot, Project, Tag};
use crate::util::{js_head, js_len, js_tail};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::time::{Duration, Instant};
pub use steve_modules::gateway::{
    GatewayError, HarnessUnavailable, HarnessUnavailableReason, TimeoutPhase,
};
pub use steve_node_api::UsageReport;
pub use steve_node_api::{Image, OneShotError};
pub use steve_store::ModelUsage;

/// "fast" is for routing and other short calls, "smart" for answers and drafts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Fast,
    Smart,
}

/// A model's reply and which model of the tier gave it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Printed {
    pub text: String,
    /// The model of the tier that was asked (what the call is booked under).
    pub model: String,
    /// The model the harness itself named for the answering run, in its own reports; `None` when
    /// it named none (a harness default, a harness that reports no model). Not the model asked for:
    /// a caller that records who answered takes this one.
    pub reported_model: Option<String>,
    /// The dollars the answering run reported, when it reports any (module budgets add them up).
    pub cost_usd: Option<f64>,
    /// Tokens per accounting model in the answering attempt.
    pub usage: Vec<ModelUsage>,
    /// Attempts made by this call.
    pub attempts: u32,
    /// Wall time of the whole call.
    pub duration_ms: u64,
}

/// One call as the statistics see it: the reply or the error, and what it took either way.
#[derive(Debug)]
pub struct Attempt {
    pub result: Result<Printed>,
    /// Models tried.
    pub attempts: u32,
    pub duration_ms: u64,
    /// Tokens per model, failed tries included.
    pub usage: Vec<ModelUsage>,
    /// The model that answered, or the last one tried.
    pub model: String,
    /// `<model>: <error>` of each try that failed (503, timeout…).
    pub failures: Vec<String>,
    /// The harness adapter the call ran on (its id); empty: none was chosen.
    pub harness: String,
}

impl Attempt {
    pub fn before_dispatch(error: CoreError, duration_ms: u64) -> Self {
        Self {
            failures: vec![error.to_string()],
            result: Err(error),
            attempts: 0,
            duration_ms,
            usage: vec![],
            model: String::new(),
            harness: String::new(),
        }
    }
}

/// Told what the model has written so far in its current message, each time it grows.
pub type OnText<'a> = &'a (dyn Fn(&str) + Send + Sync);

/// One planned model call; implemented by [`SingleModelGateway`], faked in tests.
#[async_trait]
pub trait ModelGateway: Send + Sync {
    /// `claudePrintWith`: `tools` are what the call may use besides answering (a chat answer that reads
    /// its attachments: [`ThinkTools::Read`]); most calls use none.
    async fn call(
        &self,
        prompt: &str,
        tier: Tier,
        timeout: Duration,
        tools: &ThinkTools,
    ) -> Result<Printed>;
    /// [`ModelGateway::call`] that reports the text while it is generated (a chat answer shown as it is
    /// written). Without streaming, `on_text` hears the whole text once.
    async fn call_streaming(
        &self,
        prompt: &str,
        tier: Tier,
        timeout: Duration,
        tools: &ThinkTools,
        on_text: OnText<'_>,
    ) -> Result<Printed> {
        let p = self.call(prompt, tier, timeout, tools).await?;
        on_text(&p.text);
        Ok(p)
    }
    /// `claudePrint`: the text only.
    async fn print(&self, prompt: &str, tier: Tier, timeout: Duration) -> Result<String> {
        Ok(self
            .call(prompt, tier, timeout, &ThinkTools::None)
            .await?
            .text)
    }
    /// [`ModelGateway::call`] (or [`ModelGateway::call_streaming`] with `on_text`) that also tells, when
    /// the call fails, how many models were tried and what they used; for [`crate::stats::RecordingGateway`].
    async fn attempt(
        &self,
        prompt: &str,
        tier: Tier,
        timeout: Duration,
        tools: &ThinkTools,
        on_text: Option<OnText<'_>>,
    ) -> Attempt {
        let t0 = Instant::now();
        let result = match on_text {
            Some(f) => self.call_streaming(prompt, tier, timeout, tools, f).await,
            None => self.call(prompt, tier, timeout, tools).await,
        };
        let ms = elapsed_ms(t0);
        match result {
            Ok(p) => Attempt {
                attempts: p.attempts.max(1),
                duration_ms: if p.duration_ms > 0 { p.duration_ms } else { ms },
                usage: p.usage.clone(),
                model: p.model.clone(),
                failures: vec![],
                harness: String::new(),
                result: Ok(p),
            },
            Err(e) => Attempt {
                attempts: 1,
                duration_ms: ms,
                usage: vec![],
                model: String::new(),
                failures: vec![js_head(&e.to_string(), 200).to_string()],
                harness: String::new(),
                result: Err(e),
            },
        }
    }
}

fn elapsed_ms(t0: Instant) -> u64 {
    u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// One try of one model ([`OneModel::once`]): its reply (text and `total_cost_usd`) or error, and the
/// tokens it reported either way (a failed try spent them too).
pub struct Tried {
    pub reply: Result<(String, Option<f64>)>,
    pub usage: Vec<ModelUsage>,
    /// The model the harness named in its own reports of this try ([`reported_model`]), before a
    /// report without one is booked under the model asked for.
    pub reported_model: Option<String>,
}

/// The model a harness named itself in its usage reports of one run: that of its main
/// conversation, else of its whole run (the last one named); `None` when no report names one.
pub fn reported_model(reports: &[UsageReport]) -> Option<String> {
    use steve_node_api::UsageScope;
    let named = |scope: UsageScope| {
        reports
            .iter()
            .rev()
            .filter(|r| r.scope == scope)
            .find_map(|r| r.model.clone().filter(|m| !m.is_empty()))
    };
    named(UsageScope::Main).or_else(|| named(UsageScope::All))
}

impl Tried {
    /// A try that failed before the model ran (nothing spent).
    pub fn failed(e: CoreError) -> Tried {
        Tried {
            reply: Err(e),
            usage: vec![],
            reported_model: None,
        }
    }

    /// A one-shot run in the gateway's terms: its error in Steve's words, its usage as rows. A run
    /// elsewhere (a Node job) is put back into these terms too. Runners that know the selected
    /// model resolve missing report names with `merged_usage` before calling this boundary.
    pub fn of(
        reply: std::result::Result<(String, Option<f64>), OneShotError>,
        usage: Vec<UsageReport>,
    ) -> Tried {
        // Normalize reports before turning them into accounting rows.
        let reports = merged_usage(usage, "");
        let costs: Vec<_> = reports
            .iter()
            .filter_map(|r| {
                r.cost
                    .as_ref()
                    .filter(|m| m.currency == "USD")
                    .and_then(cost_f64)
            })
            .collect();
        let cost = (!costs.is_empty())
            .then(|| costs.iter().sum::<f64>())
            .filter(|n| n.is_finite());
        let mut usage = vec![];
        merge_usage(
            &mut usage,
            reports.iter().cloned().map(model_usage).collect(),
        );
        for u in &mut usage {
            if u.tokens == steve_store::Tokens::default()
                && reports
                    .iter()
                    .filter(|r| r.model.as_deref().unwrap_or_default() == u.model)
                    .all(|r| !steve_node_api::usage::accounting_tokens(r, &reports))
            {
                u.detail["accounting_tokens"] = json!(false);
            }
        }
        Tried {
            reply: reply
                .map(|(text, reported)| {
                    (
                        text,
                        cost.or(reported.filter(|n| n.is_finite() && *n >= 0.0)),
                    )
                })
                .map_err(call_error),
            usage,
            // a runner that knows sets it: what reaches here may name the model asked for already
            reported_model: None,
        }
    }
}

/// What a failed one-shot call says: the adapter's words, cut to 300 characters.
fn call_error(e: OneShotError) -> CoreError {
    match e {
        OneShotError::OutputLimit => msg("输出超出这次运行的限制"),
        OneShotError::Timeout(phase) => GatewayError::Timeout(phase).into(),
        OneShotError::Failed(err) => GatewayError::Startup(js_head(&err, 300).to_string()).into(),
        OneShotError::ToolRefused => GatewayError::NeedsTools.into(),
        OneShotError::Harness { text, .. } => msg(js_head(&text, 300).to_string()),
        OneShotError::Unsupported(cap) => {
            if cap.to_ascii_lowercase().contains("image") {
                GatewayError::UnsupportedMultimodal(cap.to_string()).into()
            } else {
                msg(OneShotError::Unsupported(cap).to_string())
            }
        }
        OneShotError::LocalNodeUpdating => GatewayError::LocalNodeUpdating.into(),
        OneShotError::Io(e) => CoreError::Io(e),
    }
}

/// Dollars as reported (`Money.decimal`), read back.
pub fn cost_f64(m: &steve_node_api::Money) -> Option<f64> {
    steve_node_api::usage::amount(m)
}

// The durable ledger and Node jobs share this accounting primitive.
pub use steve_node_api::merged_usage;

/// A usage report as the statistics' row (its dollars back to the same `f64`).
pub use steve_store::gateway_ledger::model_usage;

/// The purpose, required capabilities, and trusted attachment grants of a single plan.
/// This is built from caller intent, never inferred from the prompt or expanded by the model.
pub struct CallSpec<'a> {
    pub purpose: &'static str,
    pub required_tools: &'a ThinkTools,
    pub auth_scope: &'a ThinkTools,
    pub deadline: tokio::time::Instant,
}

impl CallSpec<'_> {
    pub fn authorize(&self) -> Result<()> {
        match (self.required_tools, self.auth_scope) {
            (ThinkTools::None, _) => Ok(()),
            (ThinkTools::Dispatch, ThinkTools::Dispatch) => Ok(()),
            (ThinkTools::Read(required), ThinkTools::Read(granted))
                if !required.is_empty() && required.iter().all(|file| granted.contains(file)) =>
            {
                Ok(())
            }
            _ => Err(GatewayError::ToolDenied.into()),
        }
    }
}

/// One planned inference at the selected adapter. Images and attachments cannot widen its grant.
pub struct OneCall<'a> {
    pub prompt: &'a str,
    pub spec: CallSpec<'a>,
    pub harness: &'a str,
    pub images: &'a [Image],
}

#[async_trait]
pub trait OneModel: Send + Sync {
    /// Discover capabilities without starting an inference. Fail closed for tool-bearing calls
    /// unless the backend implements discovery for the selected target.
    async fn preflight(&self, call: &OneCall<'_>) -> Result<()> {
        if call.spec.required_tools.any() {
            Err(GatewayError::MissingCapability.into())
        } else {
            Ok(())
        }
    }

    /// Optional fallback harness discovery for image-bearing calls (#278): when the primary
    /// harness lacks multimodal support, returns another ready harness on the backend that
    /// supports image input (if any).
    async fn multimodal_harness(&self, call: &OneCall<'_>) -> Option<String> {
        let _ = call;
        None
    }

    /// Runs `model` (empty: the harness's default) once; streaming when `on_text` is given.
    async fn once(
        &self,
        call: &OneCall<'_>,
        model: &str,
        effort: Option<steve_types::ReasoningEffort>,
        on_text: Option<OnText<'_>>,
    ) -> Tried;
}

/// Select the first configured model for the purpose, or the adapter default. A failure never
/// causes a second prompt or selects a different harness.
pub struct SingleModelGateway<M> {
    pub one: M,
    pub fast: Vec<String>,
    pub smart: Vec<String>,
    /// The model-settings resolver; tests can supply fixed tier lists instead.
    pub models: Option<crate::models::Models>,
}

/// The router's time limit: a route that takes longer fails explicitly with [`RouteError::ModelCall`]
/// (successful routes take under 20 s).
pub const ROUTE_TIMEOUT: Duration = Duration::from_secs(30);

/// Why routing a user message did not produce a valid route.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouteError {
    #[error("router model call failed: {0}")]
    ModelCall(GatewayError),
    #[error("router returned unusable output: {0}")]
    UnusableOutput(String),
}

impl RouteError {
    pub fn is_local_node_updating(&self) -> bool {
        matches!(self, Self::ModelCall(GatewayError::LocalNodeUpdating))
    }
}

/// Map a typed [`HarnessUnavailable`] failure to a stable error code and localized, actionable
/// owner-facing explanation naming the concrete cause and where to fix it.
pub fn describe_harness_unavailable(u: &HarnessUnavailable) -> (&'static str, String) {
    match u.reason {
        HarnessUnavailableReason::CliTooOld | HarnessUnavailableReason::ComponentTooOld => {
            let minimum = u.minimum_version.as_deref().unwrap_or("unknown");
            let text = match u.detected_version.as_deref().filter(|s| !s.is_empty()) {
                Some(detected) => steve_i18n::t!(
                    "core.thread.route_failed_cli_too_old",
                    harness = u.harness,
                    detected = detected,
                    minimum = minimum
                ),
                None => steve_i18n::t!(
                    "core.thread.route_failed_version_too_old",
                    harness = u.harness,
                    minimum = minimum
                ),
            };
            ("route_harness_too_old", text)
        }
        HarnessUnavailableReason::AuthRequired => (
            "route_harness_auth",
            steve_i18n::t!("core.thread.route_failed_auth", harness = u.harness),
        ),
        HarnessUnavailableReason::AdapterMissing | HarnessUnavailableReason::NotInstalled => (
            "route_harness_missing",
            steve_i18n::t!("core.thread.route_failed_missing", harness = u.harness),
        ),
        HarnessUnavailableReason::Installing => (
            "route_harness_installing",
            steve_i18n::t!("core.thread.route_failed_installing", harness = u.harness),
        ),
        HarnessUnavailableReason::InitializeFailed
        | HarnessUnavailableReason::SessionProbeFailed
        | HarnessUnavailableReason::SetupUnavailable => (
            "route_harness_unavailable",
            steve_i18n::t!(
                "core.thread.route_failed_harness_unavailable",
                harness = u.harness
            ),
        ),
    }
}

/// Format a [`RouteError`] for user-visible chat replies or HTTP errors without leaking raw
/// model output or internal paths. Guests always receive a privacy-safe generic message.
pub fn describe_route_error(err: &RouteError, guest: bool) -> (&'static str, String) {
    if err.is_local_node_updating() {
        return (
            "local_node_updating",
            steve_i18n::t!("core.node.local_updating"),
        );
    }
    if guest {
        return (
            "route_failed",
            steve_i18n::t!("core.thread.route_failed_guest"),
        );
    }
    match err {
        RouteError::ModelCall(GatewayError::HarnessUnavailable(u)) => {
            describe_harness_unavailable(u)
        }
        RouteError::ModelCall(GatewayError::Timeout(_)) => (
            "route_timeout",
            steve_i18n::t!("core.thread.route_failed_timeout"),
        ),
        RouteError::ModelCall(GatewayError::Startup(_)) => (
            "route_startup",
            steve_i18n::t!("core.thread.route_failed_startup"),
        ),
        RouteError::ModelCall(GatewayError::NeedsTools) => (
            "route_needs_tools",
            steve_i18n::t!("core.thread.route_failed_needs_tools"),
        ),
        RouteError::ModelCall(_) | RouteError::UnusableOutput(_) => {
            ("route_failed", steve_i18n::t!("core.thread.route_failed"))
        }
    }
}

/// The images of [`with_images`] blocks (`{"type":"image","source":{"type":"base64",…}}`); a block
/// without base64 data is left out.
fn images_of(blocks: &[Value]) -> Vec<Image> {
    use base64::Engine;
    blocks
        .iter()
        .filter_map(|b| {
            let src = &b["source"];
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(src["data"].as_str()?)
                .ok()?;
            Some(Image {
                mime: src["media_type"].as_str().unwrap_or("").to_string(),
                bytes,
            })
        })
        .collect()
}

pub use steve_modules::gateway::{STATIC_END, split_static, with_static};

tokio::task_local! {
    /// Image blocks for the user message of the calls made inside [`with_images`].
    static IMAGES: std::sync::Arc<Vec<Value>>;
}

/// Runs `f` with `images` (`{"type":"image","source":{…}}` blocks) attached to the user message of every
/// model call it makes, like [`crate::stats::tagged`] carries the call's purpose: a chat answer about a
/// screenshot sees the screenshot without a tool call.
pub async fn with_images<F: std::future::Future>(images: Vec<Value>, f: F) -> F::Output {
    if images.is_empty() {
        return f.await;
    }
    IMAGES.scope(std::sync::Arc::new(images), f).await
}

tokio::task_local! {
    /// The harness and models the calls made inside [`with_choice`] run on.
    static CHOICE: crate::models::Choice;
    /// A model to avoid selecting during [`with_excluded_model`] (e.g. the drafting model during
    /// a `disclosure` audit).
    static EXCLUDE_MODEL: String;
}

/// Runs `f` with its model calls on `choice` instead of what 设置 · 模型 says for their purpose: a
/// caller that resolved the purpose itself and narrowed it (the completion judge keeps off the
/// worker's model, `crate::judge`). The purpose still books the calls.
pub async fn with_choice<F: std::future::Future>(choice: crate::models::Choice, f: F) -> F::Output {
    CHOICE.scope(choice, f).await
}

/// Runs `f` excluding `model` from selection when another candidate is available.
pub async fn with_excluded_model<F: std::future::Future>(model: Option<&str>, f: F) -> F::Output {
    match model.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => EXCLUDE_MODEL.scope(m.to_string(), f).await,
        None => f.await,
    }
}

/// The choice of [`with_choice`], if the current call runs inside one.
pub fn current_choice() -> Option<crate::models::Choice> {
    CHOICE.try_with(Clone::clone).ok()
}

/// The model excluded by [`with_excluded_model`], if any.
pub fn current_excluded_model() -> Option<String> {
    EXCLUDE_MODEL.try_with(Clone::clone).ok()
}

/// The images of the current call, if any (see [`with_images`]).
pub fn current_images() -> Option<std::sync::Arc<Vec<Value>>> {
    IMAGES
        .try_with(|i| i.clone())
        .ok()
        .filter(|i| !i.is_empty())
}

/// A file a think call may read: the attachment's id and where its copy sits relative to the call's
/// working directory (`.steve/attachments/<id>-<name>`, as the prompt names it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readable {
    pub file_id: String,
    pub rel_path: String,
}

/// What a think call may use besides answering. The Node places the files and configures the harness.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ThinkTools {
    /// No tools at all (the harness's own system prompt and tools left out where it allows).
    #[default]
    None,
    /// The Read tool only, for these files (copied into the job directory).
    Read(Vec<Readable>),
    /// Read-only Steve Bot/Node inspection tools (`steve_bots_list`, `steve_nodes_list`) via MCP.
    Dispatch,
}

impl ThinkTools {
    /// Whether the call has any tool.
    pub fn any(&self) -> bool {
        matches!(self, ThinkTools::Read(_) | ThinkTools::Dispatch)
    }
}

/// Time limit for Steve's async Bot-selection Think job.
pub const DISPATCH_TIMEOUT: Duration = Duration::from_secs(45);

/// Parsed result of Steve's async Bot-selection Think job.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DispatchChoice {
    pub bot: Option<String>,
    pub node: Option<String>,
    pub node_tags: Vec<String>,
    pub why: Option<String>,
}

/// Prompt input describing an unassigned item and its hard dispatch constraints for Steve.
pub struct DispatchPromptInput<'a> {
    pub title: &'a str,
    pub goal: &'a str,
    pub tags: &'a [String],
    pub project_id: Option<&'a str>,
    pub project_name: Option<&'a str>,
    pub project_nodes: &'a [String],
    pub team: Option<&'a steve_store::bot_dispatch::Team>,
    pub required_node: Option<&'a str>,
    pub node_tags: &'a [String],
    pub required_specialties: &'a [String],
    pub excluded_bots: &'a [String],
}

/// Build the cached-head prompt for Steve's async Bot-selection Think job.
pub fn dispatch_prompt(input: &DispatchPromptInput<'_>) -> String {
    let head = concat!(
        "你是 Steve，这个工作空间的协调者。现在有一个新建事项需要你思考并选出最合适的执行 Bot。\n",
        "1. 先调用只读工具 steve_bots_list 和 steve_nodes_list，查看各 Bot 的角色描述、专长、默认项目、所属 Team、绑定 Node、当前负载与最近成果，以及各 Node 的在线状态、transport、exec_allowed 执行策略、已绑定项目、已就绪 harness、权限档位和负载容量（远程机器一律通过 Steve Node 通道运行，绝不走 SSH）。\n",
        "2. 严格遵守下面给出的所有硬性约束（所属 Team、指定 Node、Node 标签、必需专长、项目可用绑定 Node、权限档位）：带项目的事项只能跑在「Bot 绑定 Node ∩ 项目可用绑定 Node」的交集内；不得选择主协调者 Bot（main=true）、已停用 Bot、不在 Team 里的 Bot，或交集内无在线/可用 Node 的 Bot。\n",
        "3. 派活说明必须与实际执行严格一致：可选字段 \"node\" 或 \"node_tags\" 是硬校验约束，系统绝不会静默改派到其他 Node——若所选 Node 不满足项目绑定/在线/权限约束，派发会被拦截并出卡等待主人处理。未核实目标 Node 在交集内并写入 \"node\"（或它是交集内唯一 Node）前，不得在 \"why\" 里宣称将运行在某台 Node 上；若交集为空或无 Bot 满足条件，必须输出 {\"bot\":null,\"why\":\"<一句话写明原因>\"}。只输出一行 JSON，不要输出其他解释或 Markdown：\n",
        "   {\"bot\":\"<bot_id>\",\"node\":\"<可选node_id>\",\"why\":\"<一句话说明为什么选这个 Bot/Node>\"}\n",
        "   如果核实后确实没有任何 Bot 满足条件，输出：{\"bot\":null,\"why\":\"<一句话原因>\"}"
    );
    let mut lines = vec![
        format!("事项标题：{}", input.title.trim()),
        format!("事项目标：{}", js_head(input.goal.trim(), 2000)),
    ];
    if !input.tags.is_empty() {
        lines.push(format!("标签：{}", input.tags.join("、")));
    }
    if let Some(pid) = input.project_id {
        let pname = input.project_name.unwrap_or(pid);
        let bound = if input.project_nodes.is_empty() {
            "无可用绑定 Node".to_string()
        } else {
            input.project_nodes.join(", ")
        };
        lines.push(format!("项目：{pname} ({pid})，已绑定可用 Node：[{bound}]"));
    }
    if let Some(team) = input.team {
        let members: Vec<String> = team
            .members
            .iter()
            .map(|m| match m.nodes.as_deref() {
                Some(nodes) if !nodes.is_empty() => {
                    format!("{} (nodes: {})", m.bot, nodes.join(", "))
                }
                Some(_) => format!("{} (nodes: none)", m.bot),
                None => m.bot.clone(),
            })
            .collect();
        lines.push(format!(
            "限定 Team：{} ({})，成员 Bot ID：[{}]",
            team.name,
            team.id,
            members.join(", ")
        ));
    }
    if let Some(node) = input.required_node {
        lines.push(format!("指定 Node：{node}"));
    }
    if !input.node_tags.is_empty() {
        lines.push(format!("要求 Node 标签：{}", input.node_tags.join("、")));
    }
    if !input.required_specialties.is_empty() {
        lines.push(format!(
            "必需专长：{}",
            input.required_specialties.join("、")
        ));
    }
    if !input.excluded_bots.is_empty() {
        lines.push(format!(
            "不得选择的 Bot ID（独立复核约束）：{}",
            input.excluded_bots.join("、")
        ));
    }
    with_static(head, &lines.join("\n"))
}

/// Parse Steve's JSON choice `{"bot": "<id>" | null, "node"?: "...", "node_tags"?: [...], "why"?: "..."}` from Think output.
///
/// Requires a JSON object with an explicit `"bot"` key (`null` or non-empty trimmed string).
/// Missing `"bot"`, empty `"bot"`, or non-string `"bot"` return `None` so callers fail honestly
/// with `DispatchFailed`. Malformed optional `node`, `node_tags`, or `why` fields are logged via
/// `tracing::debug!` and ignored instead of failing the entire dispatch.
pub fn parse_dispatch_choice(text: &str) -> Option<DispatchChoice> {
    fn parse_obj(raw: &str) -> Option<DispatchChoice> {
        let value: Value = serde_json::from_str(raw).ok()?;
        let obj = value.as_object()?;
        let bot = match obj.get("bot")? {
            Value::Null => None,
            Value::String(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return None;
                }
                Some(trimmed.to_owned())
            }
            _ => return None,
        };
        let node = match obj.get("node") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    tracing::debug!("ignoring empty optional `node` in dispatch choice");
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            Some(other) => {
                tracing::debug!(value = %other, "ignoring non-string optional `node` in dispatch choice");
                None
            }
        };
        let mut node_tags = Vec::new();
        match obj.get("node_tags") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for item in items {
                    let Value::String(raw) = item else {
                        tracing::debug!(value = %item, "ignoring non-string entry in dispatch choice `node_tags`");
                        continue;
                    };
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() && !node_tags.iter().any(|t| t == trimmed) {
                        node_tags.push(trimmed.to_owned());
                    }
                    if node_tags.len() >= MAX_NODE_TAGS_PARSE_RAW {
                        break;
                    }
                }
            }
            Some(other) => {
                tracing::debug!(value = %other, "ignoring non-array optional `node_tags` in dispatch choice");
            }
        }
        let why = match obj.get("why") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| js_head(trimmed, MAX_OFFER_WHY_CHARS).to_owned())
            }
            Some(other) => {
                tracing::debug!(value = %other, "ignoring non-string optional `why` in dispatch choice");
                None
            }
        };
        Some(DispatchChoice {
            bot,
            node,
            node_tags,
            why,
        })
    }

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(str::trim)
        .and_then(|s| s.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    if let Some(choice) = parse_obj(stripped) {
        return Some(choice);
    }
    if let Some(fence_end) = trimmed.rfind("```") {
        let before_end = trimmed[..fence_end].trim_end();
        if let Some(fence_start) = before_end.rfind("```") {
            let block = before_end[fence_start + 3..].trim();
            let block = block.strip_prefix("json").map(str::trim).unwrap_or(block);
            if let Some(choice) = parse_obj(block) {
                return Some(choice);
            }
        }
    }
    let start = stripped.rfind('{')?;
    let end = stripped.rfind('}')?;
    (start < end)
        .then(|| parse_obj(&stripped[start..=end]))
        .flatten()
}

/// The tools of a chat answer: none without readable attachments, else Read for those files.
pub fn answer_tools(files: &ChatFiles) -> ThinkTools {
    if files.readable.is_empty() {
        ThinkTools::None
    } else {
        ThinkTools::Read(files.readable.clone())
    }
}

use steve_store::gateway_ledger::merge_usage;

impl<M: OneModel> SingleModelGateway<M> {
    /// The models (and effort) of this call: its purpose and workspace come from the caller's
    /// [`crate::stats::CallTag`].
    pub fn choice(&self, tier: Tier) -> crate::models::Choice {
        let excluded = current_excluded_model();
        /* a caller that chose for itself ([`with_choice`]: the judge, kept off the worker's model) */
        if let Some(mut c) = current_choice() {
            if let Some(ex) = excluded.as_deref().filter(|s| !s.is_empty()) {
                let filtered: Vec<String> = c
                    .models
                    .iter()
                    .filter(|m| m.as_str() != ex)
                    .cloned()
                    .collect();
                if !filtered.is_empty() {
                    c.models = filtered;
                }
            }
            return c;
        }
        match &self.models {
            Some(m) => {
                let tag = crate::stats::current_tag();
                m.for_call_excluding(&tag.workspace_id, tag.purpose, tier, excluded.as_deref())
            }
            None => {
                let mut models = match tier {
                    Tier::Fast => self.fast.clone(),
                    Tier::Smart => self.smart.clone(),
                };
                if let Some(ex) = excluded.as_deref().filter(|s| !s.is_empty()) {
                    let filtered: Vec<String> = models
                        .iter()
                        .filter(|m| m.as_str() != ex)
                        .cloned()
                        .collect();
                    if !filtered.is_empty() {
                        models = filtered;
                    }
                }
                crate::models::Choice::default_adapter(models)
            }
        }
    }

    async fn run_once(
        &self,
        prompt: &str,
        tier: Tier,
        timeout: Duration,
        tools: &ThinkTools,
        on_text: Option<OnText<'_>>,
    ) -> Attempt {
        let t0 = tokio::time::Instant::now();
        let choice = self.choice(tier);
        let primary_harness = choice.harness.clone();
        let primary_model = choice.models.first().cloned().unwrap_or_default();
        let images = current_images().map(|b| images_of(&b)).unwrap_or_default();
        let purpose = crate::stats::current_tag().purpose;
        let deadline = t0 + timeout;
        let queue_timeout = || GatewayError::Timeout(TimeoutPhase::Queue).into();
        let preflight = {
            let fut = async {
                let call = OneCall {
                    prompt,
                    spec: CallSpec {
                        purpose,
                        required_tools: tools,
                        auth_scope: tools, // the legacy call form supplies only its explicit attachment grants
                        deadline,
                    },
                    harness: &primary_harness,
                    images: &images,
                };
                call.spec.authorize()?;
                match self.one.preflight(&call).await {
                    Ok(()) => Ok((primary_harness.clone(), primary_model.clone())),
                    Err(CoreError::Gateway(GatewayError::UnsupportedMultimodal(detail)))
                        if !images.is_empty() =>
                    {
                        if let Some(alt) = self.one.multimodal_harness(&call).await {
                            let alt_call = OneCall {
                                prompt,
                                spec: CallSpec {
                                    purpose,
                                    required_tools: tools,
                                    auth_scope: tools,
                                    deadline,
                                },
                                harness: &alt,
                                images: &images,
                            };
                            self.one.preflight(&alt_call).await?;
                            metrics::counter!(
                                "steve_gateway_multimodal_reroute_total",
                                "from" => primary_harness.clone(),
                                "to" => alt.clone(),
                            )
                            .increment(1);
                            Ok((alt, String::new()))
                        } else {
                            Err(GatewayError::UnsupportedMultimodal(detail).into())
                        }
                    }
                    Err(e) => Err(e),
                }
            };
            if tokio::time::Instant::now() >= deadline {
                Err(queue_timeout())
            } else {
                tokio::time::timeout_at(deadline, fut)
                    .await
                    .unwrap_or_else(|_| Err(queue_timeout()))
            }
        };

        let mut harness = primary_harness;
        let mut model = primary_model;
        let mut attempts = 0;
        let tried = async {
            let (selected_harness, selected_model) = preflight?;
            harness = selected_harness;
            model = selected_model;
            if tokio::time::Instant::now() >= deadline {
                return Err(queue_timeout());
            }
            let call = OneCall {
                prompt,
                spec: CallSpec {
                    purpose,
                    required_tools: tools,
                    auth_scope: tools,
                    deadline,
                },
                harness: &harness,
                images: &images,
            };
            let account = crate::stats::current_call()
                .map(|c| c.attempt(&harness, &model))
                .transpose()
                .map_err(|e| msg(format!("usage ownership: {e}")))?;
            attempts = 1;
            let run = self.one.once(&call, &model, choice.effort, on_text);
            let tried = match &account {
                Some(a) => a.scope(run).await,
                None => run.await,
            };
            if let Some(account) = account {
                let error = tried.reply.as_ref().err().map(ToString::to_string);
                if let Err(e) = account.call.store.stats().gateway_attempt_end(
                    &account.id,
                    tried.reply.is_ok(),
                    error.as_deref(),
                    steve_store::now(),
                ) {
                    tracing::warn!("stats: attempt end: {e}");
                }
            }
            Ok(tried)
        }
        .await
        .unwrap_or_else(Tried::failed);

        let duration_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        let result = tried.reply.map(|(text, cost_usd)| Printed {
            text,
            cost_usd,
            model: model.clone(),
            reported_model: tried.reported_model,
            usage: tried.usage.clone(),
            attempts,
            duration_ms,
        });
        let failures = result
            .as_ref()
            .err()
            .map(|e| {
                let detail = js_head(&e.to_string(), 200).to_string();
                tracing::warn!(harness = %harness, model = %model, "gateway: {detail}");
                format!("{model}: {detail}")
            })
            .into_iter()
            .collect();
        Attempt {
            result,
            attempts,
            duration_ms,
            usage: tried.usage,
            model,
            failures,
            harness,
        }
    }
}

#[async_trait]
impl<M: OneModel> ModelGateway for SingleModelGateway<M> {
    async fn call(
        &self,
        prompt: &str,
        tier: Tier,
        timeout: Duration,
        tools: &ThinkTools,
    ) -> Result<Printed> {
        self.run_once(prompt, tier, timeout, tools, None)
            .await
            .result
    }
    async fn call_streaming(
        &self,
        prompt: &str,
        tier: Tier,
        timeout: Duration,
        tools: &ThinkTools,
        on_text: OnText<'_>,
    ) -> Result<Printed> {
        self.run_once(prompt, tier, timeout, tools, Some(on_text))
            .await
            .result
    }
    async fn attempt(
        &self,
        prompt: &str,
        tier: Tier,
        timeout: Duration,
        tools: &ThinkTools,
        on_text: Option<OnText<'_>>,
    ) -> Attempt {
        self.run_once(prompt, tier, timeout, tools, on_text).await
    }
}

/// Steve's gateway as the modules' [`steve_modules::Gateway`] (B1), so core and modules share one model
/// gateway: same selection policy, same scratch directory.
pub struct SharedGateway(pub std::sync::Arc<dyn ModelGateway>);

#[async_trait]
impl steve_modules::Gateway for SharedGateway {
    async fn run_excluding(
        &self,
        tier: steve_modules::Tier,
        prompt: &str,
        exclude_model: Option<&str>,
        timeout: Duration,
    ) -> std::result::Result<steve_modules::GatewayOut, GatewayError> {
        with_excluded_model(exclude_model, self.run(tier, prompt, timeout)).await
    }

    async fn run_with_images(
        &self,
        tier: steve_modules::Tier,
        prompt: &str,
        images: &[Value],
        timeout: Duration,
    ) -> std::result::Result<steve_modules::GatewayOut, GatewayError> {
        with_images(images.to_vec(), self.run(tier, prompt, timeout)).await
    }

    async fn run(
        &self,
        tier: steve_modules::Tier,
        prompt: &str,
        timeout: Duration,
    ) -> std::result::Result<steve_modules::GatewayOut, GatewayError> {
        let tier = match tier {
            steve_modules::Tier::Fast => Tier::Fast,
            steve_modules::Tier::Smart => Tier::Smart,
        };
        self.0
            .call(prompt, tier, timeout, &ThinkTools::None)
            .await
            .map(|p| steve_modules::GatewayOut {
                text: p.text,
                cost_usd: p.cost_usd,
                model: p.model,
                usage: p.usage,
                attempts: p.attempts,
                duration_ms: p.duration_ms,
            })
            .map_err(gateway_error)
    }
}

/// Keep typed gateway failures across the module and conversation boundaries.
pub fn gateway_error(error: CoreError) -> GatewayError {
    match error {
        CoreError::Gateway(error) => error,
        error => GatewayError::Other(error.to_string()),
    }
}

/// JS `String(v)` for a JSON value.
pub fn jstr(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::Array(a) => a
            .iter()
            .map(|x| if x.is_null() { String::new() } else { jstr(x) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

pub use steve_runtime::json::truthy;

/// The greedy first `{…}` of a model reply, parsed; `None` without braces, an error for bad JSON.
pub fn first_json(t: &str) -> Result<Option<Value>> {
    Ok(steve_runtime::json::first_json(t)?)
}

/// The string value of `"key": "…` in a reply still being written, as far as it has got (escapes decoded,
/// an escape cut off at the end left out); `None` until the value has begun.
pub fn partial_str(t: &str, key: &str) -> Option<String> {
    let k = format!("\"{key}\"");
    let b = t.as_bytes();
    let mut from = 0;
    let start = loop {
        let at = from + t[from..].find(&k)?;
        let rest = t[at + k.len()..].trim_start();
        if let Some(v) = rest.strip_prefix(':').map(str::trim_start)
            && let Some(v) = v.strip_prefix('"')
        {
            break t.len() - v.len();
        }
        from = at + k.len();
    };
    let mut i = start;
    while i < b.len() {
        match b[i] {
            b'"' => break,
            b'\\' if b.get(i + 1) == Some(&b'u') => {
                if i + 6 > b.len() {
                    break;
                }
                i += 6
            }
            b'\\' if i + 1 >= b.len() => break,
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    let body = &t[start..i];
    let decode = |s: &str| serde_json::from_str::<String>(&format!("\"{s}\"")).ok();
    /* a high surrogate whose pair is still to come */
    decode(body).or_else(|| decode(&body[..body.rfind("\\u")?]))
}

/// The tag categories a new tag may have; `kind` holds only the six item categories (ST-34).
pub const TAG_CATS: [&str; 4] = ["project", "domain", "client", "topic"];

/// The routing results.
pub const KINDS: [&str; 9] = [
    "answer",
    "research",
    "item",
    "ask",
    "supplement",
    "status",
    "config",
    "reroute",
    "offer",
];

/// Why the router chose what it chose; the guards in `thread::decide` read them.
pub const SIGNALS: [&str; 7] = [
    "explicit",
    "change",
    "deliverable",
    "long",
    "question",
    "lookup",
    "vague",
];

#[derive(Debug, Clone, PartialEq)]
pub struct NewTag {
    pub name: String,
    pub cat: String,
    pub description: String,
}

/// Maximum characters kept for an OFFER title.
pub const MAX_OFFER_TITLE_CHARS: usize = 40;
/// Maximum characters kept for Steve's one-sentence OFFER bot-selection rationale.
pub const MAX_OFFER_WHY_CHARS: usize = 200;
/// Maximum characters kept for an exclusive OFFER group identifier.
pub const MAX_OFFER_GROUP_CHARS: usize = 32;
/// Maximum characters kept for an OFFER trade-off / recommendation rationale.
pub const MAX_OFFER_RATIONALE_CHARS: usize = 240;
/// Time limit for extracting follow-up OFFERs from an item delivery flow-back.
pub const DELIVERY_OFFER_TIMEOUT: Duration = Duration::from_secs(45);
/// Bounded prefix of an item's goal passed to follow-up OFFER extraction so prompt budget stays dominated by the delivery itself.
const MAX_DELIVERY_OFFER_GOAL_CHARS: usize = 1500;
/// Bounded prefix of a delivery summary passed to follow-up OFFER extraction to keep fast-turn latency and context bounded.
const MAX_DELIVERY_OFFER_SUMMARY_CHARS: usize = 6000;
/// Maximum number of delivered output descriptors included in the follow-up OFFER extraction prompt.
const MAX_DELIVERY_OFFER_OUTPUTS: usize = 12;
/// Maximum number of delivery check descriptors included in the follow-up OFFER extraction prompt.
const MAX_DELIVERY_OFFER_CHECKS: usize = 12;
/// Maximum number of decomposed OFFER cards accepted in a single Steve reply.
pub const MAX_OFFERS_PER_REPLY: usize = 12;
/// Upper bound on raw parsed OFFER entries preserved so `offers_meta` can warn on >12 truncation and dependencies beyond the cap.
pub const MAX_OFFERS_PARSE_RAW: usize = 64;
/// Maximum number of required Node tags stored or parsed on one item or OFFER.
pub const MAX_NODE_TAGS_PER_ITEM: usize = 8;
/// Upper bound on raw parsed Node tag strings kept so offer/dispatch validation can warn on >8 tags.
const MAX_NODE_TAGS_PARSE_RAW: usize = 32;
/// Maximum characters kept for a symbolic sibling OFFER dependency key.
pub const MAX_OFFER_KEY_CHARS: usize = 32;
/// Time limit for the dedicated fast item-naming / tag-triage call (#671).
pub const ITEM_NAME_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum UTF-16 code units of user input forwarded to [`name_item_prompt`].
/// Bounds token usage and keeps fast naming calls within [`ITEM_NAME_TIMEOUT`] when users
/// paste long logs or stack traces, while preserving the opening request and project context.
pub const MAX_NAME_ITEM_INPUT_CHARS: usize = 2000;
/// Maximum recent workspace items included as structured router context.
pub const ROUTE_CONTEXT_ITEMS_MAX: usize = 20;
/// Maximum message characters forwarded to the fast router model (delivery always uses verbatim text).
pub const ROUTE_INPUT_MAX_CHARS: usize = 8000;
/// Prefix characters kept when clipping a huge message solely for the router prompt.
pub const ROUTE_INPUT_HEAD_CHARS: usize = 6000;
/// Suffix characters kept when clipping a huge message solely for the router prompt.
pub const ROUTE_INPUT_TAIL_CHARS: usize = 1500;
/// Maximum number of typed relations parsed per route or offer.
const MAX_ROUTE_RELATIONS: usize = 200;

/// Typed item relation proposed by the router (always verified against workspace items before use).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RouteRelation {
    pub item: String,
    pub kind: steve_types::ItemRelationKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Work an answer, research run, or item delivery leads to; the user decides whether it becomes an item.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct Offer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub title: String,
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub node_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relations: Vec<RouteRelation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recommended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_fallback: bool,
}

impl Offer {
    pub fn new(title: impl Into<String>, goal: impl Into<String>) -> Self {
        let title = title.into();
        let goal = goal.into();
        let (clean, title_fallback) = crate::thread::title::sanitize_offer_title(&title, &goal);
        Self {
            title: clean,
            goal,
            title_fallback,
            ..Default::default()
        }
    }
}

/// Active open offers in the conversation that a user reply may answer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ActiveOfferContext {
    pub message_id: String,
    pub offers: Vec<steve_types::ThreadOffer>,
}

/// Typed offer action chosen by the user in chat (`kind = "offer"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfferReply {
    Take { offer_ids: Vec<String> },
    Dismiss { offer_ids: Vec<String> },
}

/// The router's decision for a message.
#[derive(Debug, Clone, PartialEq)]
pub struct Route {
    /// one of [`KINDS`]
    pub kind: String,
    /// 0–1, 0.5 when the model gave none
    pub confidence: f64,
    /// a subset of [`SIGNALS`]
    pub signals: Vec<String>,
    /// work to offer after an answer or research
    pub offers: Vec<Offer>,
    /// response to an active open offer card when `kind == "offer"`
    pub offer_reply: Option<OfferReply>,
    /// structured tasks output when splitting a multi-task request
    pub tasks: Vec<Offer>,
    /// the primary item a supplement, status or reroute is about (verified against this workspace)
    pub item: Option<String>,
    /// all verified items a supplement targets in order
    pub items: Vec<String>,
    /// model's rationale for targeting the item(s)
    pub item_why: String,
    /// true when the model proposed item id(s) that failed workspace existence/ownership check
    pub item_ref_rejected: bool,
    /// verified typed item relations proposed by the router
    pub relations: Vec<RouteRelation>,
    /// count of model-proposed relations dropped because target did not exist in this workspace
    pub relations_rejected: usize,
    /// choices of an `ask`
    pub options: Vec<String>,
    pub title: String,
    /// True when `title` fell back to deterministic truncation/sentence extraction (#671).
    pub title_fallback: bool,
    /// The task for the bot, self-contained (a follow-up like “按建议” restated from Steve's reply).
    pub goal: String,
    pub project: Option<String>,
    /// True when the router detects project-scoped work with multiple candidates and cannot tell which project owns it.
    pub project_needed: bool,
    /// True when the model explicitly determines the request asks for no project (scratch).
    pub explicit_no_project: bool,
    pub tag_ids: Vec<String>,
    pub new_tags: Vec<NewTag>,
    /// one sentence for the user, without the tags (the code adds them once)
    pub reply: String,
    /// the router's one-sentence reason (≤200)
    pub why: String,
    /// which model routed
    pub model: Option<String>,
    /// Asked only while Steve is still answering earlier messages ([`RouteCtx::pending`]): the message
    /// needs that answer first (“就按你说的改”, “再详细点”).
    pub after: bool,
}

impl Default for Route {
    fn default() -> Route {
        Route {
            kind: "answer".into(),
            confidence: 0.5,
            signals: vec![],
            offers: vec![],
            offer_reply: None,
            tasks: vec![],
            item: None,
            items: vec![],
            item_why: String::new(),
            item_ref_rejected: false,
            relations: vec![],
            relations_rejected: 0,
            options: vec![],
            title: String::new(),
            title_fallback: false,
            goal: String::new(),
            project: None,
            project_needed: false,
            explicit_no_project: false,
            tag_ids: vec![],
            new_tags: vec![],
            reply: String::new(),
            why: String::new(),
            model: None,
            after: false,
        }
    }
}

impl Route {
    /// Route selected directly by deterministic domain logic without calling the router model.
    pub fn deterministic(kind: &str, text: &str, project: Option<String>, why: &str) -> Route {
        Route {
            kind: kind.into(),
            confidence: 1.0,
            title: crate::thread::title::fallback_title(text),
            title_fallback: true,
            goal: text.into(),
            project,
            why: why.into(),
            ..Route::default()
        }
    }
}

/// A thread message as context for the router and chat answers.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub author: String,
    pub text: String,
}

/// An open item of the conversation the router may send a message to.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FocusItem {
    pub id: String,
    pub title: String,
    pub status: String,
    /// the start of the user message it came from
    pub origin: String,
}

/// What the router may pick from (collected under the core lock).
#[derive(Debug, Clone, Default)]
pub struct RouteCtx {
    /// enabled bots of the workspace
    pub bots: Vec<Bot>,
    pub projects: Vec<Project>,
    pub tags: Vec<Tag>,
    /// the project whose path is `STEVE_REPO`, if any
    pub steve_project: Option<String>,
    /// the conversation's open items, most recent first (≤3)
    pub focus: Vec<FocusItem>,
    /// active open offer card in this conversation, if any
    pub active_offers: Option<ActiveOfferContext>,
    /// ids of all workspace items: model-inferred item refs must exist in this set
    pub items: Vec<String>,
    /// Recent workspace items (open, closed, or cancelled) supplied as structured router context.
    pub recent_items: Vec<FocusItem>,
    /// Structured `@` / API references attached to the user message, if any.
    pub refs: Vec<steve_types::ThreadRef>,
    /// an inline research run is reading right now
    pub researching: bool,
    /// The main conversation's messages Steve is still answering (running first, then waiting): the
    /// router says whether this message needs those answers first ([`Route::after`]).
    pub pending: Vec<String>,
    pub debug: bool,
    /// The workspace's own conversation: its research may act on the Hub's machine with the
    /// owner's access ([`crate::thread::ResearchRequest::full`]), so work on the machine stays in it.
    pub operator: bool,
}

fn js_json(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// The fixed part of the router prompt: principles, kinds and examples.
pub const ROUTE_RULES: &str = include_str!("thread/route_prompt.txt");

/// The router prompt: [`ROUTE_RULES`] plus what exists in the workspace and the recent conversation.
///
/// Laid out for the prompt cache: the rules, the workspace (bots, projects, tags) and the reply format
/// come first and are the same for every message of the workspace; after [`STATIC_END`] come the
/// conversation's open items, the recent conversation and the message.
pub fn route_prompt(c: &RouteCtx, text: &str, history: &[Said], promote: bool) -> String {
    route_prompt_for(c, &[text.to_string()], history, promote)
}

/// Maximum recent conversation messages included in the route classification prompt.
const ROUTE_HISTORY_MAX: usize = 6;
/// Character cap per recent conversation message in the route classification prompt.
const ROUTE_HISTORY_CHARS: usize = 800;
/// Maximum recent conversation messages included in the direct chat answer prompt.
const ANSWER_HISTORY_MAX: usize = 10;

/// Clip an oversized message strictly for the router prompt while keeping full text verbatim for delivery.
fn clip_route_input(text: &str) -> String {
    let total = js_len(text);
    if total <= ROUTE_INPUT_MAX_CHARS {
        return text.to_string();
    }
    let head = js_head(text, ROUTE_INPUT_HEAD_CHARS);
    let tail = js_tail(text, ROUTE_INPUT_TAIL_CHARS);
    let omitted = total.saturating_sub(js_len(head) + js_len(tail));
    format!(
        "{head}\n…[omitted {omitted} chars; full text is preserved verbatim for item delivery]…\n{tail}"
    )
}

/// The router prompt for several messages the user sent in a row, decided in one call ([`route_many`]);
/// one message gives exactly [`route_prompt`].
pub fn route_prompt_for(c: &RouteCtx, texts: &[String], history: &[Said], promote: bool) -> String {
    let skip = history.len().saturating_sub(ROUTE_HISTORY_MAX);
    let recent: Vec<String> = history[skip..]
        .iter()
        .map(|m| {
            let t = if js_len(&m.text) > ROUTE_HISTORY_CHARS {
                format!("{}…", js_head(&m.text, ROUTE_HISTORY_CHARS))
            } else {
                m.text.clone()
            };
            format!(
                "  {}: {}",
                if m.author == "me" { "User" } else { "Steve" },
                js_json(&t)
            )
        })
        .collect();
    let mut head = route_instructions(c);
    let mut lines: Vec<String> = vec![];
    if !c.focus.is_empty() {
        lines.push(
            "Open items of this conversation (id: title · status · from the user's message):"
                .into(),
        );
        lines.extend(c.focus.iter().map(|f| {
            format!(
                "  {}: {} · {} · {}",
                f.id,
                f.title,
                f.status,
                js_json(js_head(&f.origin, 80))
            )
        }));
    }
    if let Some(active) = &c.active_offers
        && !active.offers.is_empty()
    {
        lines.push(
            "Active open offer card in this conversation (id · group · recommended · title · rationale):"
                .into(),
        );
        lines.extend(active.offers.iter().map(|o| {
            let group = o
                .group
                .as_deref()
                .map(|g| format!("group={g}"))
                .unwrap_or_else(|| "independent".to_string());
            let rec = if o.recommended { "recommended" } else { "-" };
            let project_info = if o.project_needed {
                if o.project_candidates.is_empty() {
                    " · project_needed".to_string()
                } else {
                    let cands = o
                        .project_candidates
                        .iter()
                        .map(|c| format!("{}:{}", c.id, c.name))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(" · project_needed candidates=[{cands}]")
                }
            } else {
                String::new()
            };
            let rationale = o
                .rationale
                .as_deref()
                .map(|r| format!(" · {}", js_json(r)))
                .unwrap_or_default();
            format!(
                "  {}: {} · {} · {}{project_info}{rationale}",
                o.id, group, rec, o.title
            )
        }));
        lines.push(
            "If the user responds to this active offer card — picking an option (\"做 B\", \"选方案 B\", \"按推荐来\", \"第一个\"), dispatching independent items (\"都修了吧\", \"修 1 和 3\"), or declining (\"不用\", \"算了\", \"先不做\") — set kind to \"offer\" and \"offer_action\":{\"action\":\"take\"|\"dismiss\",\"offer_ids\":[\"<exact id>\"]}. For \"按推荐来\", pick the id marked recommended. For an exclusive group, pick AT MOST ONE id from that group. If the user says yes (\"要/做吧\") without naming which option in a multi-option exclusive group, set kind to \"ask\" with the options in \"options\" (marking the recommended one). For declining the whole card (\"不用\"), use {\"action\":\"dismiss\",\"offer_ids\":[]}. For an active offer marked project_needed: when the user picks a project or says no project/scratch, set kind to \"offer\", offer_action to {\"action\":\"take\",\"offer_ids\":[\"<id>\"]}, and set \"project\" to that project id (or \"explicit_no_project\": true for scratch/no project). When the user declines/cancels or asks something unrelated, set offer_action to dismiss or route normally. If unrelated, ignore the active offer card and route normally."
                .into(),
        );
    }
    if !c.recent_items.is_empty() {
        lines.push(
            "Recent items of this workspace (id: title · status — supplements can target open, closed, or cancelled items; Hub handles item state deterministically):"
                .into(),
        );
        lines.extend(
            c.recent_items
                .iter()
                .map(|it| format!("  {}: {} · {}", it.id, it.title, it.status)),
        );
    }
    if !c.refs.is_empty() {
        lines.push(
            "Structured item refs attached by the caller (id · relation · title · why):".into(),
        );
        lines.extend(c.refs.iter().map(|r| match r {
            steve_types::ThreadRef::Item {
                id,
                title,
                relation,
                why,
            } => format!(
                "  {}: {} · {} · {}",
                id.as_str(),
                relation.map(|k| k.as_str()).unwrap_or("unspecified"),
                title.as_deref().unwrap_or(""),
                why.as_deref().unwrap_or("")
            ),
        }));
    }
    if c.researching {
        lines.push("Steve is reading for an earlier question right now. What the user says meanwhile does not become an item unless they explicitly ask for one.".into());
    }
    if !c.pending.is_empty() {
        lines.push("Steve is still answering these earlier messages of the user (their answers are not in the conversation yet):".into());
        lines.extend(
            c.pending
                .iter()
                .map(|q| format!("  {}", js_json(js_head(q, 200)))),
        );
        lines.push("Add \"after\": true or false to the JSON. true when the message only makes sense once those answers are out: it refers to them (“就按你说的改”, “再详细点”, “第二个方案”, “那退款那块呢”), follows them up or widens them, or you are not sure. false only when it stands on its own: an instruction for one of the open items, new work with a clear object, a status question, a setting.".into());
    }
    if !recent.is_empty() {
        lines.push("Recent conversation, oldest first:".into());
        lines.extend(recent);
    }
    match texts {
        [text] => lines.push(format!(
            "User message: {}",
            js_json(&clip_route_input(text))
        )),
        _ => {
            lines.push("The user sent these messages in a row, oldest first. Decide each one on its own; a later one may build on an earlier one:".into());
            lines.extend(
                texts
                    .iter()
                    .enumerate()
                    .map(|(n, t)| format!("  {}: {}", n + 1, js_json(&clip_route_input(t)))),
            );
        }
    }
    lines.push(if promote {
        "The user pressed “做成事项” on Steve's last answer: kind is \"item\"; goal is the work this conversation is about, drawn from the question and Steve's answer.".into()
    } else {
        "If the message only confirms or picks up something Steve proposed in its last reply (e.g. “按建议”, “就这么办”, “好，做吧”, “改吧”, “可以”, “第二个”), it is about that proposal: when the proposal is work, kind is \"item\" with signal \"explicit\" and goal restates the proposed work completely from Steve's reply; when it is a change of Steve's own settings or bots (new bots, their roles and rules), kind is \"config\".".into()
    });
    lines.push(if texts.len() == 1 {
        "Reply with ONLY the JSON object described in the instructions.".into()
    } else {
        format!(
            "Reply with ONLY a JSON array of {} objects, one per message in the same order, each the JSON object described in the instructions.",
            texts.len()
        )
    });
    head.retain(|l| !l.is_empty());
    lines.retain(|l| !l.is_empty());
    with_static(&head.join("\n"), &lines.join("\n"))
}

/// Build the stable routing instructions and workspace catalog before conversation-specific context.
/// Bot rosters are deliberately omitted: `Route` does not select a Bot, and keeping bots out of
/// the static head saves per-message tokens and preserves prompt-cache stability across bot edits.
fn route_instructions(c: &RouteCtx) -> Vec<String> {
    let mut head: Vec<String> = vec![
        ROUTE_RULES.trim_end().to_string(),
        "For item proposals, use task tags that describe the work and do not assign or name a Bot in the reply.".into(),
    ];
    head.push("Projects (id: name — description · default bot). For an item: the project whose directory the work happens in; for research: the project to read; null if none fits:".into());
    head.extend(c.projects.iter().map(|p| {
        format!(
            "  {}: {} — {}{}",
            p.id,
            p.name,
            p.description,
            p.default_bot
                .as_deref()
                .map(|b| format!(" · {b}"))
                .unwrap_or_default()
        )
    }));
    head.push("Project flags: set \"explicit_no_project\": true ONLY when the user explicitly says not to attach any project (keep as scratch), in which case \"project\" must be null. Set \"project_needed\": true ONLY when a code/project item's target project is genuinely ambiguous across the workspace projects above and \"project\" is null; otherwise false.".into());
    if c.operator {
        head.push("In this conversation Steve also acts on the machine the Hub runs on, with the owner's own access (files, commands, and network on the Hub host only). Looking at, organising, installing or checking things on the Hub's local machine (\"看下本机的目录\", \"把下载目录里的截图归到一个文件夹\", \"装一下 ripgrep\", \"磁盘还剩多少\", \"上网搜一下…\") is research: Steve does it right in the conversation, never an item and never suggest. Any other remote machine or paired Node always operates through the Steve Node channel (dispatching Bot sessions / Node operations), NEVER SSH (tailcat SSH is strictly for initial remote Node installation): checking or operating on a remote Node is \"research\" (to inspect Node/Bot status via steve_nodes_list/steve_bots_list or propose an OFFER) or \"item\" when work on that Node is requested. Changing a project's code or documents is still an item.".into());
    }
    if let Some(s) = &c.steve_project {
        head.push(format!("Anything about Steve itself — its chat page, web UI, cards, Hub, bots, knowledge system, releases, design — is in project {s}."));
    }
    let (kinds, domains): (Vec<&Tag>, Vec<&Tag>) = c
        .tags
        .iter()
        .partition(|t| t.cat == steve_store::kinds::KIND_CAT);
    if !kinds.is_empty() {
        head.push("Item tags (OPTIONAL; omit or return [] when uncertain — never guess a category tag; NEVER label new features, UI/UX/design/theme/styling changes, layout feedback, or refactors as 'bug'; only choose 'bug' when the request explicitly fixes a defect, crash, regression, or broken behavior):".into());
        head.extend(
            kinds
                .iter()
                .map(|t| format!("  {}: {} · {}", t.id, t.name, t.description)),
        );
    }
    head.push("is_defect_fix: set to true ONLY when the message explicitly asks to fix a defect, bug, error, crash, failure, or regression; set to false for new features, UI/UX/design/theme/styling changes, layout feedback, docs, or refactors. Only include a 'bug' tag when \"is_defect_fix\" is true and you are sure.".into());
    head.push(format!(
        "Domain tags (id: name · category · description), for items only, added after any optional kind tag. Choose existing tags that fit; only if none fits and you are sure, propose ONE new tag with category in {} and a concrete description:",
        TAG_CATS.join("/")
    ));
    head.extend(
        domains
            .iter()
            .map(|t| format!("  {}: {} · {} · {}", t.id, t.name, t.cat, t.description)),
    );
    head.push("goal: the task, self-contained, in the user language, written as short Markdown a person can scan: first one sentence saying what will be done and what counts as done; then only the sections that apply, each a few short bullets: **背景** (why, at most two lines), **要做**, **验收** (how to check it is done), **不做/约束**. Keep it under about 12 lines; never paste a wall of text, logs or file lists into it (the conversation keeps those). For a short ordinary message whose meaning is plain, the goal may be that one sentence. title: summarize concisely what this item does in <= 40 chars in the user language; never copy request wrappers ('create an item for...'), never leave unclosed brackets or half-sentences.".into());
    head.push("Reply with ONLY one JSON object: {\"kind\":\"answer\"|\"research\"|\"item\"|\"suggest\"|\"ask\"|\"supplement\"|\"status\"|\"config\"|\"reroute\"|\"offer\",\"confidence\":0.0-1.0,\"signals\":[\"explicit\"|\"change\"|\"deliverable\"|\"long\"|\"question\"|\"lookup\"|\"vague\"],\"offers\":[{\"key\":\"1\",\"title\":\"\",\"goal\":\"\"}] or null,\"offer_action\":{\"action\":\"take\"|\"dismiss\",\"offer_ids\":[\"\"]} or null,\"item\":\"<item id or null>\",\"options\":[\"\"],\"title\":\"<= 40 chars concise complete title in user language\",\"goal\":\"\",\"project\":\"<project id or null>\",\"project_needed\":false,\"explicit_no_project\":false,\"is_defect_fix\":false,\"tags\":[\"<tag id>\"],\"newTags\":[{\"name\":\"\",\"cat\":\"\",\"description\":\"\"}],\"reply\":\"one short sentence in the user language, without tags\",\"why\":\"one short sentence in the user language: why this kind\"}".into());
    head
}

static TAG_NOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*标签[：:][^。]*(。|$)").expect("valid regex"));

/// The router's reply without the tag note the code appends itself (“标签：前端。” once, not twice).
pub fn strip_tag_note(reply: &str) -> String {
    TAG_NOTE.replace_all(reply, "").trim().to_string()
}

fn offer_key_str(v: &Value) -> Option<String> {
    let raw = match v {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n
            .as_i64()
            .map(|i| i.to_string())
            .or_else(|| n.as_u64().map(|u| u.to_string()))?,
        _ => return None,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(js_head(trimmed, MAX_OFFER_KEY_CHARS).trim().to_owned())
    }
}

fn parse_relations(
    valid_items: Option<&[String]>,
    value: Option<&Value>,
) -> (Vec<RouteRelation>, usize) {
    let mut out: Vec<RouteRelation> = Vec::new();
    let mut rejected = 0usize;
    let Some(arr) = value.and_then(Value::as_array) else {
        return (out, 0);
    };
    for raw in arr {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let raw_target = obj
            .get("item")
            .or_else(|| obj.get("id"))
            .or_else(|| obj.get("target"))
            .and_then(Value::as_str)
            .map(|s| s.trim().trim_start_matches('#'))
            .unwrap_or_default();
        if raw_target.is_empty() {
            continue;
        }
        let norm_id = raw_target.to_uppercase();
        if let Some(valid) = valid_items
            && !valid.contains(&norm_id)
        {
            rejected += 1;
            continue;
        }
        let item = if valid_items.is_some() {
            norm_id
        } else {
            // Preserve raw casing before sibling-key resolution so lowercase sibling keys ("api") survive.
            raw_target.to_owned()
        };
        let uncertain = obj.get("uncertain").and_then(Value::as_bool) == Some(true);
        let conf = obj
            .get("confidence")
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite());
        let raw_kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let kind = match raw_kind.as_str() {
            "blocks" if !uncertain && conf.is_none_or(|c| c >= 0.8) => {
                steve_types::ItemRelationKind::Blocks
            }
            "from" => steve_types::ItemRelationKind::From,
            // Uncertain "blocks", "relates", or any unrecognized kind defaults safely to Relates.
            _ => steve_types::ItemRelationKind::Relates,
        };
        let why = obj
            .get("why")
            .or_else(|| obj.get("reason"))
            .map(jstr)
            .map(|s| js_head(s.trim(), 200).to_string())
            .unwrap_or_default();
        if !out.iter().any(|r| r.item.eq_ignore_ascii_case(&item)) {
            out.push(RouteRelation {
                item,
                kind,
                why,
                source: Some("model".to_string()),
            });
            if out.len() >= MAX_ROUTE_RELATIONS {
                break;
            }
        }
    }
    (out, rejected)
}

fn filter_relations_with_siblings(
    valid_items: &[String],
    sibling_keys: &std::collections::HashMap<String, String>,
    own_key: Option<&str>,
    rels: &mut Vec<RouteRelation>,
) -> usize {
    let mut rejected = 0usize;
    let mut kept: Vec<RouteRelation> = Vec::with_capacity(rels.len());
    for mut rel in std::mem::take(rels) {
        let upper = rel.item.trim().trim_start_matches('#').to_ascii_uppercase();
        let resolved = if let Some(canon_sib) = sibling_keys.get(&upper) {
            if own_key.is_some_and(|k| k.eq_ignore_ascii_case(canon_sib)) {
                None
            } else {
                Some(canon_sib.clone())
            }
        } else if valid_items.contains(&upper) {
            Some(upper)
        } else {
            None
        };
        match resolved {
            Some(target) => {
                rel.item = target;
                if !kept.iter().any(|existing| existing.item == rel.item) {
                    kept.push(rel);
                }
            }
            None => rejected += 1,
        }
    }
    *rels = kept;
    rejected
}

/// An `{title, goal, bot?, node?, node_tags?, project?, deps?, relations?, group?, recommended?, rationale?, key?, why?}` object as an [`Offer`];
/// `None` without a title.
pub fn offer_of(o: &Value) -> Option<Offer> {
    if !o.is_object() {
        return None;
    }
    let raw_title = o.get("title").map(jstr).unwrap_or_default();
    let raw_title = raw_title.trim();
    if raw_title.is_empty() {
        return None;
    }
    let goal = match o.get("goal").map(jstr) {
        Some(g) if !g.trim().is_empty() => g.trim().to_string(),
        _ => raw_title.to_string(),
    };
    let key = o.get("key").and_then(offer_key_str);
    let (title, title_fallback) = crate::thread::title::sanitize_offer_title(raw_title, &goal);
    let bot = o
        .get("bot")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let node = o
        .get("node")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut node_tags = Vec::new();
    match o.get("node_tags") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for item in arr {
                let raw = match item {
                    Value::String(s) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        steve_store::nodes::tag_of(trimmed).unwrap_or_else(|| trimmed.to_owned())
                    }
                    _ => "<invalid>".to_owned(),
                };
                if !node_tags.contains(&raw) {
                    node_tags.push(raw);
                    if node_tags.len() >= MAX_NODE_TAGS_PARSE_RAW {
                        break;
                    }
                }
            }
        }
        Some(_) => node_tags.push("<invalid>".to_owned()),
    }
    let project = match o.get("project") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some(None)
            } else {
                Some(Some(trimmed.to_owned()))
            }
        }
        Some(_) => None,
    };
    let mut deps = Vec::new();
    if let Some(arr) = o.get("deps").and_then(Value::as_array) {
        for raw in arr.iter().filter_map(offer_key_str) {
            if !raw.is_empty() && !deps.contains(&raw) {
                deps.push(raw);
                if deps.len() >= MAX_OFFERS_PER_REPLY * 2 {
                    break;
                }
            }
        }
    }
    let group = o
        .get("group")
        .and_then(offer_key_str)
        .map(|g| js_head(&g, MAX_OFFER_GROUP_CHARS).trim().to_owned())
        .filter(|g| !g.is_empty());
    let recommended = o
        .get("recommended")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let rationale = o
        .get("rationale")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| js_head(s, MAX_OFFER_RATIONALE_CHARS).to_string());
    let (relations, _) = parse_relations(None, o.get("relations"));
    let why = o
        .get("why")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| js_head(s, MAX_OFFER_WHY_CHARS).to_string());
    Some(Offer {
        key,
        title,
        goal,
        bot,
        node,
        node_tags,
        project,
        deps,
        relations,
        group,
        recommended,
        rationale,
        why,
        title_fallback,
    })
}

/// Extract zero or more valid [`Offer`] entries from a JSON object or JSON array (up to [`MAX_OFFERS_PARSE_RAW`]).
pub fn offers_of(v: &Value) -> Vec<Offer> {
    match v {
        Value::Array(items) => items
            .iter()
            .filter_map(offer_of)
            .take(MAX_OFFERS_PARSE_RAW)
            .collect(),
        Value::Object(_) => offer_of(v).into_iter().collect(),
        _ => vec![],
    }
}

/// Lift standalone `OFFER: {…}` or `OFFER: [{…}, …]` JSON lines from an answer, returning the
/// cleaned text and every parsed [`Offer`] in order (up to [`MAX_OFFERS_PARSE_RAW`], before
/// `offers_meta` enforces [`MAX_OFFERS_PER_REPLY`] and records truncation warnings).
/// Non-JSON lines and inline mentions of `OFFER:` stay untouched.
pub fn split_offers(text: &str) -> (String, Vec<Offer>) {
    let mut offers = Vec::new();
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("OFFER:")
            && let Ok(val) = serde_json::from_str::<Value>(rest.trim())
        {
            let parsed = offers_of(&val);
            if !parsed.is_empty() {
                for offer in parsed {
                    if offers.len() < MAX_OFFERS_PARSE_RAW {
                        offers.push(offer);
                    }
                }
                continue;
            }
        }
        kept.push(line);
    }
    (kept.join("\n").trim_end().to_string(), offers)
}

/// Validate a router reply against what exists; `None` when it is unusable (the caller falls back).
pub fn parse_route(c: &RouteCtx, text: &str, raw: &str, promote: bool) -> Option<Route> {
    parse_route_value(c, text, &first_json(raw).ok()??, promote)
}

/// The routes of several messages from one reply ([`route_prompt_for`]): a JSON array with one usable
/// object per message, in order; `None` when any is missing or unusable (each is then routed alone).
pub fn parse_routes(c: &RouteCtx, texts: &[String], raw: &str) -> Option<Vec<Route>> {
    let (from, to) = (raw.find('[')?, raw.rfind(']')?);
    let a: Vec<Value> = serde_json::from_str(raw.get(from..=to)?).ok()?;
    if a.len() != texts.len() {
        return None;
    }
    texts
        .iter()
        .zip(&a)
        .map(|(t, r)| parse_route_value(c, t, r, false))
        .collect()
}

fn parse_route_value(c: &RouteCtx, text: &str, r: &Value, promote: bool) -> Option<Route> {
    let mut kind = match r.get("kind").and_then(Value::as_str)? {
        "suggest" => "research",
        k if KINDS.contains(&k) => k,
        _ => return None,
    };
    if promote {
        kind = "item";
    }
    let str_of = |k: &str| match r.get(k) {
        None | Some(Value::Null) => None,
        Some(v) => Some(jstr(v)).filter(|s| !s.trim().is_empty()),
    };
    /* Model-inferred item references: normalize and verify existence + workspace ownership. */
    let mut raw_candidates: Vec<String> = Vec::new();
    let push_candidate = |list: &mut Vec<String>, s: &str| {
        let norm = s.trim().trim_start_matches('#').to_uppercase();
        if !norm.is_empty() && !list.iter().any(|x| x == &norm) {
            list.push(norm);
        }
    };
    if let Some(primary) = str_of("item") {
        push_candidate(&mut raw_candidates, &primary);
    }
    if let Some(arr) = r.get("items").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                push_candidate(&mut raw_candidates, s);
            }
        }
    }
    let items: Vec<String> = raw_candidates
        .iter()
        .filter(|id| c.items.contains(id))
        .cloned()
        .collect();
    let all_item_refs_rejected = !raw_candidates.is_empty() && items.is_empty();
    let item_ref_rejected = items.len() < raw_candidates.len();
    let items = if all_item_refs_rejected && matches!(kind, "supplement" | "status") {
        kind = "research";
        Vec::new()
    } else if raw_candidates.is_empty() && matches!(kind, "supplement" | "status") {
        return None;
    } else {
        items
    };
    let item = items.first().cloned();
    let item_why = str_of("itemWhy")
        .or_else(|| str_of("item_why"))
        .map(|s| js_head(s.trim(), 200).to_string())
        .unwrap_or_default();
    let mut project = r
        .get("project")
        .and_then(Value::as_str)
        .filter(|p| c.projects.iter().any(|x| x.id == *p))
        .map(String::from);
    let raw_tag_ids = route_tag_ids(c, r.get("tags"))?;
    let explicit_tag_conf = r
        .get("tag_confidence")
        .or_else(|| r.get("confidence"))
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite())
        .map(|x| x.clamp(0.0, 1.0));
    let is_defect_fix = r.get("is_defect_fix").and_then(Value::as_bool);
    let tag_ids = crate::thread::tags::guard_item_tags(
        raw_tag_ids,
        &c.tags,
        explicit_tag_conf,
        is_defect_fix,
    );
    let new_tags = route_new_tags(r.get("newTags"))?;
    let confidence = r
        .get("confidence")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite())
        .map(|x| x.clamp(0.0, 1.0))
        .unwrap_or(0.5);
    let has_raw_title = str_of("title").is_some();
    let (mut title, mut title_fallback) = match str_of("title") {
        Some(raw_title) => match crate::thread::title::validate_generated_title(&raw_title) {
            Some(clean) => (clean, false),
            None => (crate::thread::title::fallback_title(text), true),
        },
        None => (crate::thread::title::fallback_title(text), true),
    };
    let project_needed = r
        .get("project_needed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let explicit_no_project = r
        .get("explicit_no_project")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let signals = match r.get("signals") {
        Some(Value::Array(a)) => {
            let mut v: Vec<String> = vec![];
            for s in a.iter().filter_map(Value::as_str) {
                if SIGNALS.contains(&s) && !v.iter().any(|x| x == s) {
                    v.push(s.into());
                }
            }
            v
        }
        _ => vec![],
    };
    let offer_reply = if kind == "offer" {
        Some(parse_route_offer_reply(c, r)?)
    } else {
        None
    };
    let (mut relations, mut relations_rejected) =
        parse_relations(Some(&c.items), r.get("relations"));
    let mut offers = r.get("offers").map(offers_of).unwrap_or_default();
    let mut tasks = r.get("tasks").map(offers_of).unwrap_or_default();
    let sibling_map = |list: &[Offer]| -> std::collections::HashMap<String, String> {
        let mut m = std::collections::HashMap::new();
        for o in list {
            if let Some(ref k) = o.key {
                m.entry(k.to_ascii_uppercase()).or_insert_with(|| k.clone());
            }
        }
        m
    };
    let offer_siblings = sibling_map(&offers);
    for o in &mut offers {
        relations_rejected += filter_relations_with_siblings(
            &c.items,
            &offer_siblings,
            o.key.as_deref(),
            &mut o.relations,
        );
    }
    let task_siblings = sibling_map(&tasks);
    for t in &mut tasks {
        relations_rejected += filter_relations_with_siblings(
            &c.items,
            &task_siblings,
            t.key.as_deref(),
            &mut t.relations,
        );
    }
    if kind == "item" && tasks.is_empty() && offers.len() > 1 {
        tasks = std::mem::take(&mut offers);
    }
    let mut goal = str_of("goal").unwrap_or_default();
    if kind == "item" && tasks.len() == 1 {
        if !has_raw_title && !tasks[0].title.trim().is_empty() {
            title = tasks[0].title.clone();
            title_fallback = tasks[0].title_fallback;
        }
        if goal.trim().is_empty() && !tasks[0].goal.trim().is_empty() {
            goal = tasks[0].goal.clone();
        }
        if project.is_none()
            && let Some(Some(ref p)) = tasks[0].project
            && c.projects.iter().any(|x| &x.id == p)
        {
            project = Some(p.clone());
        }
        if relations.is_empty() && !tasks[0].relations.is_empty() {
            relations = tasks[0].relations.clone();
        }
    } else if kind == "item"
        && tasks.len() > 1
        && !has_raw_title
        && !tasks[0].title.trim().is_empty()
    {
        title = tasks[0].title.clone();
        title_fallback = tasks[0].title_fallback;
    }
    if goal.trim().is_empty() {
        goal = text.to_string();
    }
    let options = match r.get("options") {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(3)
            .map(String::from)
            .collect(),
        _ => vec![],
    };
    Some(Route {
        kind: kind.into(),
        confidence,
        signals,
        offers,
        offer_reply,
        tasks,
        item,
        items,
        item_why,
        item_ref_rejected,
        relations,
        relations_rejected,
        options,
        title,
        title_fallback,
        goal,
        project,
        project_needed,
        explicit_no_project,
        tag_ids,
        new_tags,
        reply: match r.get("reply") {
            None | Some(Value::Null) => String::new(),
            Some(v) => strip_tag_note(&jstr(v)),
        },
        why: match r.get("why") {
            None | Some(Value::Null) => String::new(),
            Some(v) => js_head(&jstr(v), 200).to_string(),
        },
        model: None,
        /* asked and not said: it waits, the safe side */
        after: r
            .get("after")
            .and_then(Value::as_bool)
            .unwrap_or(!c.pending.is_empty()),
    })
}

fn parse_route_offer_reply(c: &RouteCtx, r: &Value) -> Option<OfferReply> {
    let active = c.active_offers.as_ref().filter(|a| !a.offers.is_empty())?;
    let obj = r.get("offer_action")?.as_object()?;
    let action = obj.get("action")?.as_str()?;
    let mut resolved = Vec::new();
    match obj.get("offer_ids") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for entry in arr {
                let raw = offer_key_str(entry)?;
                let matched = active
                    .offers
                    .iter()
                    .find(|o| o.id.eq_ignore_ascii_case(&raw))?;
                if !resolved.contains(&matched.id) {
                    resolved.push(matched.id.clone());
                }
            }
        }
        Some(_) => return None,
    }
    match action {
        "take" => {
            if resolved.is_empty() {
                if active.offers.len() == 1 {
                    resolved.push(active.offers[0].id.clone());
                } else {
                    return None;
                }
            }
            let mut groups = std::collections::BTreeSet::new();
            for id in &resolved {
                if let Some(group) = active
                    .offers
                    .iter()
                    .find(|o| &o.id == id)
                    .and_then(|o| o.group.as_deref())
                    && !groups.insert(group)
                {
                    return None;
                }
            }
            Some(OfferReply::Take {
                offer_ids: resolved,
            })
        }
        "dismiss" => Some(OfferReply::Dismiss {
            offer_ids: resolved,
        }),
        _ => None,
    }
}

/// Validate and normalize the router's tags list using its original ordering rules.
fn route_tag_ids(c: &RouteCtx, value: Option<&Value>) -> Option<Vec<String>> {
    Some(match value {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => {
            /* known tags once each, and one category at most: the first named */
            let mut v: Vec<String> = vec![];
            let mut kind = false;
            for x in a.iter().filter_map(Value::as_str) {
                let Some(t) = c.tags.iter().find(|t| t.id == x) else {
                    continue;
                };
                let is_kind = t.cat == steve_store::kinds::KIND_CAT;
                if v.iter().any(|y| y == x) || (is_kind && kind) {
                    continue;
                }
                kind |= is_kind;
                if is_kind {
                    v.insert(0, x.into());
                } else {
                    v.push(x.into());
                }
            }
            v
        }
        Some(_) => return None,
    })
}

/// Validate and normalize the router's newTags list using its original ordering rules.
fn route_new_tags(value: Option<&Value>) -> Option<Vec<NewTag>> {
    Some(match value {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a
            .iter()
            .filter(|t| {
                t.get("name").is_some_and(truthy)
                    && t.get("cat")
                        .and_then(Value::as_str)
                        .is_some_and(|x| TAG_CATS.contains(&x))
                    && t.get("description").is_some_and(truthy)
            })
            .take(1)
            .map(|t| NewTag {
                name: jstr(&t["name"]),
                cat: jstr(&t["cat"]),
                description: jstr(&t["description"]),
            })
            .collect(),
        Some(_) => return None,
    })
}

const ROUTE_NO_TOOLS_REMINDER: &str = "REMINDER: ALL tools are disabled for this router call. Do NOT invoke any tool or request permission to run tools; reply ONLY with the JSON object described in the instructions.";

/// Options controlling a single [`route_with_options`] attempt.
#[derive(Debug, Clone, Default)]
pub(crate) struct RouteOptions<'a> {
    /// Model id to exclude when an alternate model is configured or offered.
    pub exclude_model: Option<&'a str>,
    /// Append an explicit reminder reinforcing that tool calls are disabled.
    pub no_tools_reminder: bool,
}

/// Failure detail from [`route_with_options`], preserving the attempted harness and model for
/// fallback selection and diagnostics.
#[derive(Debug, Clone)]
pub(crate) struct RouteAttemptError {
    pub error: RouteError,
    pub harness: String,
    pub model: String,
}

fn route_call_error(scope: &str, harness: &str, model: &str, e: CoreError) -> RouteError {
    let gw_err = gateway_error(e);
    let reason = match &gw_err {
        GatewayError::LocalNodeUpdating => {
            tracing::warn!("{scope} blocked: local node updating");
            "local_node_updating"
        }
        GatewayError::NeedsTools => {
            let h = if harness.is_empty() {
                "unknown"
            } else {
                harness
            };
            let m = if model.is_empty() { "unknown" } else { model };
            tracing::warn!(
                harness = h,
                model = m,
                "{scope} refused tool use under tools_off"
            );
            metrics::counter!(
                "steve_router_tool_refused_total",
                "harness" => h.to_string(),
                "model" => m.to_string(),
            )
            .increment(1);
            "needs_tools"
        }
        _ => {
            tracing::error!("{scope} failed {gw_err}");
            "model_call"
        }
    };
    metrics::counter!("steve_router_failures_total", "reason" => reason).increment(1);
    RouteError::ModelCall(gw_err)
}

async fn call_router_json<T>(
    gw: &dyn ModelGateway,
    scope: &'static str,
    prompt: &str,
    timeout: Duration,
    exclude_model: Option<&str>,
    interpret: impl FnOnce(&str, String) -> std::result::Result<T, RouteError>,
) -> std::result::Result<T, RouteAttemptError> {
    let attempt = with_excluded_model(
        exclude_model,
        gw.attempt(prompt, Tier::Fast, timeout, &ThinkTools::None, None),
    )
    .await;
    match attempt.result {
        Ok(Printed {
            text: raw,
            model: printed_model,
            ..
        }) => interpret(&raw, printed_model).map_err(|error| RouteAttemptError {
            error,
            harness: attempt.harness,
            model: attempt.model,
        }),
        Err(e) => Err(RouteAttemptError {
            error: route_call_error(scope, &attempt.harness, &attempt.model, e),
            harness: attempt.harness,
            model: attempt.model,
        }),
    }
}

/// Route a burst in one call; failures and unusable replies return [`RouteError`]. Do not replay a
/// failed batch as individual model calls.
pub async fn route_many(
    gw: &dyn ModelGateway,
    c: &RouteCtx,
    texts: &[String],
    history: &[Said],
) -> std::result::Result<Vec<Route>, RouteError> {
    let prompt = route_prompt_for(c, texts, history, false);
    call_router_json(
        gw,
        "route batch",
        &prompt,
        ROUTE_TIMEOUT,
        None,
        |raw, model| {
            received_routes(c, texts, raw, model).ok_or_else(|| {
                metrics::counter!("steve_router_failures_total", "reason" => "unusable_output")
                    .increment(1);
                RouteError::UnusableOutput(js_head(raw, 200).into())
            })
        },
    )
    .await
    .map_err(|e| e.error)
}

/// Interpret one successful batch reply and attach its answering model after validation.
fn received_routes(c: &RouteCtx, texts: &[String], raw: &str, model: String) -> Option<Vec<Route>> {
    if c.debug {
        tracing::info!("route batch raw: {raw}");
    }
    let rs = parse_routes(c, texts, raw);
    if rs.is_none() {
        tracing::warn!("route batch unusable: {}", js_head(raw, 200));
    }
    rs.map(|rs| {
        rs.into_iter()
            .map(|r| Route {
                model: Some(model.clone()),
                ..r
            })
            .collect()
    })
}

/// Route a message through the router model; failures and unusable replies return [`RouteError`].
pub async fn route(
    gw: &dyn ModelGateway,
    c: &RouteCtx,
    text: &str,
    history: &[Said],
    promote: bool,
) -> std::result::Result<Route, RouteError> {
    route_with_options(gw, c, text, history, promote, RouteOptions::default())
        .await
        .map_err(|e| e.error)
}

pub(crate) async fn route_with_options(
    gw: &dyn ModelGateway,
    c: &RouteCtx,
    text: &str,
    history: &[Said],
    promote: bool,
    opts: RouteOptions<'_>,
) -> std::result::Result<Route, RouteAttemptError> {
    let mut prompt = route_prompt(c, text, history, promote);
    if opts.no_tools_reminder {
        prompt.push('\n');
        prompt.push_str(ROUTE_NO_TOOLS_REMINDER);
    }
    call_router_json(
        gw,
        "route",
        &prompt,
        ROUTE_TIMEOUT,
        opts.exclude_model,
        |raw, model| {
            received_route(c, text, raw, model, promote).ok_or_else(|| {
                metrics::counter!("steve_router_failures_total", "reason" => "unusable_output")
                    .increment(1);
                RouteError::UnusableOutput(js_head(raw, 200).into())
            })
        },
    )
    .await
}

/// Interpret one successful routing reply; unusable output returns `None`.
fn received_route(
    c: &RouteCtx,
    text: &str,
    raw: &str,
    model: String,
    promote: bool,
) -> Option<Route> {
    if c.debug {
        tracing::info!("route raw: {raw}");
    }
    if let Some(r) = parse_route(c, text, raw, promote) {
        return Some(Route {
            model: Some(model),
            ..r
        });
    }
    tracing::warn!("route unusable: {}", js_head(raw, 200));
    None
}

/// Structured output from [`name_item`] for direct `@Bot` and explicit item creation (#671).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedItem {
    pub title: String,
    pub tag_ids: Vec<String>,
    pub project: Option<String>,
    pub project_needed: bool,
    pub explicit_no_project: bool,
}

/// Prompt for generating a concise, complete item title and conservative category tag for
/// direct-created items.
pub fn name_item_prompt(c: &RouteCtx, text: &str) -> String {
    let mut head = vec![
        "You name a single work item requested directly in chat and optionally classify its tag and workspace project.".to_string(),
        "This call runs with ALL tools disabled (no files, shell, search, or MCP tools exist). Do NOT invoke any tool or inspect files; answer ONLY from the text provided below.".to_string(),
        "Rules for \"title\":".to_string(),
        "- Write one concise, self-contained summary of what this item will do, in the user's language (<= 40 chars).".to_string(),
        "- NEVER copy request phrasing like 'please create an item for ...' or its equivalent in the user's language, NEVER end mid-clause or with '…'/'...', and NEVER leave unclosed brackets or parentheses.".to_string(),
        "Rules for \"tag\" and \"is_defect_fix\":".to_string(),
        "- Set \"is_defect_fix\": true ONLY when the message explicitly asks to fix a bug, error, crash, failure, or regression. UI/UX changes, styling/theme/color changes, layout polish, new features, or feedback are NOT defect fixes (\"is_defect_fix\": false).".to_string(),
        "- Set \"tag\" to null whenever uncertain (\"tag_confidence\" < 0.8); NEVER return \"bug\" unless \"is_defect_fix\" is true.".to_string(),
    ];
    if !c.projects.is_empty() {
        head.push("Workspace projects (id: name — description):".to_string());
        head.extend(
            c.projects
                .iter()
                .map(|p| format!("  {}: {} — {}", p.id, p.name, p.description)),
        );
        head.push("Set \"explicit_no_project\": true if the user says not to attach any project. Set \"project\" to the matching project id, or null. Set \"project_needed\": true ONLY when it clearly targets a code/project task whose project is ambiguous across the list above.".to_string());
    }
    let kinds: Vec<&Tag> = c
        .tags
        .iter()
        .filter(|t| t.cat == steve_store::kinds::KIND_CAT)
        .collect();
    if !kinds.is_empty() {
        head.push("Optional item category tags (id: name · description):".to_string());
        head.extend(
            kinds
                .iter()
                .map(|t| format!("  {}: {} · {}", t.id, t.name, t.description)),
        );
    }
    head.push("Reply with ONLY one JSON object: {\"title\":\"concise complete title\",\"tag\":\"<kind tag id or null>\",\"tag_confidence\":0.0-1.0,\"is_defect_fix\":false,\"project\":\"<project id or null>\",\"project_needed\":false,\"explicit_no_project\":false}".to_string());
    let clipped = if js_len(text) > MAX_NAME_ITEM_INPUT_CHARS {
        format!("{}…", js_head(text, MAX_NAME_ITEM_INPUT_CHARS))
    } else {
        text.to_string()
    };
    let tail = format!("User message: {}", js_json(&clipped));
    with_static(&head.join("\n"), &tail)
}

/// Validates and sanitizes the JSON returned by [`name_item`]; returns `None` when unusable so
/// callers deterministically fall back and mark `title_fallback = true`.
pub fn parse_named_item(c: &RouteCtx, _text: &str, raw: &str) -> Option<NamedItem> {
    let val = first_json(raw).ok()??;
    let obj = val.as_object()?;
    let raw_title = obj.get("title").map(jstr)?;
    let title = crate::thread::title::validate_generated_title(&raw_title)?;

    let mut raw_tags: Vec<String> = Vec::new();
    if let Some(tag_val) = obj.get("tag").and_then(Value::as_str) {
        let trimmed = tag_val.trim();
        if !trimmed.is_empty()
            && let Some(matched) = c.tags.iter().find(|t| {
                t.id == trimmed || (t.cat == steve_store::kinds::KIND_CAT && t.name == trimmed)
            })
        {
            raw_tags.push(matched.id.clone());
        }
    }
    if let Some(arr) = route_tag_ids(c, obj.get("tags")) {
        for id in arr {
            if !raw_tags.contains(&id) {
                raw_tags.push(id);
            }
        }
    }

    let tag_confidence = obj
        .get("tag_confidence")
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite())
        .map(|x| x.clamp(0.0, 1.0))
        .unwrap_or(0.0);
    let is_defect_fix = obj
        .get("is_defect_fix")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tag_ids = crate::thread::tags::guard_item_tags(
        raw_tags,
        &c.tags,
        Some(tag_confidence),
        Some(is_defect_fix),
    );

    let project = obj
        .get("project")
        .and_then(Value::as_str)
        .filter(|pid| c.projects.iter().any(|p| p.id == *pid))
        .map(str::to_owned);
    let project_needed = obj
        .get("project_needed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let explicit_no_project = obj
        .get("explicit_no_project")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Some(NamedItem {
        title,
        tag_ids,
        project,
        project_needed,
        explicit_no_project,
    })
}

/// Calls the fast model to generate a concise title and conservative tag/project hint for
/// direct `@Bot` and explicit-item requests. Callers should fall back cleanly on `Ok(None)` or `Err`.
pub async fn name_item(
    gw: &dyn ModelGateway,
    c: &RouteCtx,
    text: &str,
) -> std::result::Result<Option<NamedItem>, RouteError> {
    let prompt = name_item_prompt(c, text);
    call_router_json(
        gw,
        "name_item",
        &prompt,
        ITEM_NAME_TIMEOUT,
        None,
        |raw, _| Ok(parse_named_item(c, text, raw)),
    )
    .await
    .map_err(|e| e.error)
}

/// Attachments of a chat message, as copied next to the print-mode run (its cwd is the scratch dir).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatFiles {
    /// how many the user attached
    pub count: usize,
    /// the path note, or `\n（附件没能读取：…）` when copying failed
    pub note: String,
    /// copied files that are not inline images: the model reads them with the Read tool only
    pub readable: Vec<Readable>,
    /// images that go into the message itself (`{"type":"image","source":{…}}`)
    pub images: Vec<Value>,
}

/// How Steve may draw an interface in an answer of the main conversation (ST-46): the chat
/// answer and in-place research of the web conversation get it; an IM conversation's answers never do.
pub const A2UI_HINT: &str = include_str!("a2ui_hint.txt");

/// The chat-answer prompt (gateway.ts, with the “做成事项” hint replaced by an offer). `extra` is module context (B1 `PromptContext::chat`),
/// inserted after the main bot's part and before the history; `""` leaves the prompt as in TS.
pub fn answer_prompt(
    main: &Bot,
    text: &str,
    history: &[Said],
    files: &ChatFiles,
    extra: &str,
) -> String {
    let skip = history.len().saturating_sub(ANSWER_HISTORY_MAX);
    let ctx = history[skip..]
        .iter()
        .map(|m| {
            format!(
                "{}: {}",
                if m.author == "me" { "User" } else { "Steve" },
                m.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let read = match (
        files.count > 0,
        !files.readable.is_empty(),
        files.images.is_empty(),
    ) {
        (false, ..) => "",
        (true, true, true) => "Read the attached files with the Read tool before answering.\n\n",
        (true, true, false) => {
            "The attached images are in this message; read the other attached files with the Read tool before answering.\n\n"
        }
        (true, false, _) => {
            "The attached images are in this message: look at them before answering.\n\n"
        }
    };
    let extra = if extra.is_empty() {
        String::new()
    } else {
        format!("{extra}\n\n")
    };
    // the bot and the reply format are the cached head; module context and the conversation change
    with_static(
        &format!(
            "You are {}, the user's assistant. {} {}\nAnswer in the user's language, briefly. You answer in the conversation: you don't change anything, change settings or start work from this reply, so never claim you did. Remote machines paired as Steve Nodes always run through the Steve Node channel (Bot sessions / Node operations), NEVER SSH (tailcat SSH is only for initial remote Node installation). Steve can change its own settings when the user says the change itself in the conversation (e.g. “把免打扰改成 22:00 – 09:00”, “停用写作 Bot”, “加一个验收 Bot”): for supported settings, it drafts a card the user applies and can undo. Workspace permissions are changed only by the workspace owner in Settings or More; they cannot be set from chat. Asked whether or how settings can be changed, say so and give an example sentence; never claim it is impossible. When the user asks for a change or reports a problem, give a concrete plan right away; never ask whether to plan here or make it an item. If the answer leads to tracked changes worth making (single task, decomposed into multiple coordinated sub-tasks, or mutually exclusive alternative plans), put them in \"offers\" as an array of offer objects (or leave \"offers\" null / [] when no work should be created). Each offer object accepts: title (<= 24 chars), goal (self-contained), and optional key (for sibling deps or short option keys like \"A\"/\"B\"), bot, node (leave unset unless pinned), node_tags ([\"...\"]), project (a project only runs on its actively bound Nodes; set null when no project applies or when targeting a Node not bound to that project), deps ([\"earlier_key\"]), group (shared string when options are mutually exclusive alternatives to pick one from), recommended (true on at most one option in a group), rationale (one short trade-off/recommendation sentence), and why.\n{}\nReply with ONLY one JSON object: {{\"thought\":\"2-4 short sentences in the user's language: what the user is asking and how you approach the answer\",\"answer\":\"the answer itself (markdown allowed)\",\"offers\":[{{\"key\":\"1\",\"title\":\"<= 24 chars\",\"goal\":\"the work, self-contained\"}}] or null}}",
            main.name,
            main.persona,
            main.rules,
            A2UI_HINT.trim_end()
        ),
        &format!(
            "{read}{extra}Recent conversation:\n{ctx}\n\nUser: {text}{}",
            files.note
        ),
    )
}

/// Input from a delivered item flow-back for Steve's standard "answer -> offer" extraction.
pub struct DeliveryOfferInput<'a> {
    pub item_id: &'a str,
    pub item_title: &'a str,
    pub item_goal: &'a str,
    pub summary: &'a str,
    pub outputs: &'a [crate::runtime::Output],
    pub checks: &'a [crate::runtime::Check],
    pub project: Option<&'a str>,
}

/// Prompt for extracting optional follow-up [`Offer`] cards from a delivered item's flow-back.
pub fn delivery_offers_prompt(input: &DeliveryOfferInput<'_>) -> String {
    let head = concat!(
        "You are Steve, the user's assistant. An item has just delivered its result back into the conversation. Treat the delivered content like a research/answer outcome and extract follow-up work into \"offers\" ONLY if there is concrete, actionable follow-up work the user should decide whether to start next (for example: implementing a delivered design/report/plan, fixing actionable issues found in a review, or executing recommended follow-up changes).\n",
        "Rules:\n",
        "- Judge purely from the delivery content, outputs, and checks — never assume based on labels or item categories.\n",
        "- Return {\"offers\":[]} when no actionable follow-up remains: e.g. code/fix is already implemented and PR is merged/ready, a pure operational task finished cleanly, or a failed PR review is already handled by an automated PR review/rework loop.\n",
        "- If the delivery proposes 2 or more mutually exclusive alternative plans/approaches, emit one offer per option with short \"key\" (\"A\", \"B\", ...), the SAME \"group\" identifier (e.g. \"plan\"), \"recommended\": true on the single recommended option (when one is recommended), and a concise \"rationale\" explaining its trade-offs and recommendation.\n",
        "- If the delivery identifies multiple independent actionable items (e.g. several fixable issues from a review), emit one offer per actionable item with NO \"group\" field (use \"deps\" only when strictly ordered).\n",
        "- If the delivery leads to one clear follow-up implementation, emit 1 offer with NO \"group\".\n",
        "- Each offer's \"title\" must be <= 24 chars in the user's language; \"goal\" must be self-contained, reference the source item id (e.g. ",
        "ST-N), and summarize what to implement or fix without pasting walls of text.\n",
        "Reply with ONLY one JSON object: {\"offers\":[{\"key\":\"...\",\"title\":\"...\",\"goal\":\"...\",\"group\":\"...\",\"recommended\":false,\"rationale\":\"...\"}] or []}"
    );
    let mut lines = vec![
        format!(
            "Delivered item: {} — {}",
            input.item_id,
            input.item_title.trim()
        ),
        format!(
            "Original goal: {}",
            js_head(input.item_goal.trim(), MAX_DELIVERY_OFFER_GOAL_CHARS)
        ),
        format!(
            "Delivery summary:\n{}",
            js_head(input.summary.trim(), MAX_DELIVERY_OFFER_SUMMARY_CHARS)
        ),
    ];
    if let Some(project) = input.project.filter(|p| !p.trim().is_empty()) {
        lines.push(format!("Item project: {project}"));
    }
    if !input.outputs.is_empty() {
        let out_lines: Vec<String> = input
            .outputs
            .iter()
            .take(MAX_DELIVERY_OFFER_OUTPUTS)
            .map(|o| {
                let loc = o
                    .location
                    .as_deref()
                    .map(|l| format!(" @ {l}"))
                    .unwrap_or_default();
                let role = o
                    .role
                    .as_deref()
                    .map(|r| format!(" [{r}]"))
                    .unwrap_or_default();
                format!("  - {} · {}{}{}", o.kind, o.title, loc, role)
            })
            .collect();
        lines.push(format!("Delivered outputs:\n{}", out_lines.join("\n")));
    }
    if !input.checks.is_empty() {
        let chk_lines: Vec<String> = input
            .checks
            .iter()
            .take(MAX_DELIVERY_OFFER_CHECKS)
            .map(|c| {
                format!(
                    "  - {} (passed={}, scope={}, operated={})",
                    c.name,
                    c.passed,
                    c.effective_scope(),
                    c.operated
                )
            })
            .collect();
        lines.push(format!("Reported checks:\n{}", chk_lines.join("\n")));
    }
    with_static(head, &lines.join("\n"))
}

/// Parse follow-up [`Offer`]s from `delivery_offers` model output.
pub fn parse_delivery_offers(raw: &str) -> Vec<Offer> {
    if let Ok(Some(val)) = first_json(raw) {
        if let Some(offers) = val.get("offers") {
            return offers_of(offers);
        }
        if val.is_object() && val.get("title").is_some() {
            return offers_of(&val);
        }
    }
    split_offers(raw).1
}

/// Extract optional follow-up [`Offer`]s from a delivered item's flow-back.
pub async fn delivery_offers(
    gw: &dyn ModelGateway,
    input: &DeliveryOfferInput<'_>,
) -> Result<Vec<Offer>> {
    let prompt = delivery_offers_prompt(input);
    let printed = gw
        .call(
            &prompt,
            Tier::Smart,
            DELIVERY_OFFER_TIMEOUT,
            &ThinkTools::None,
        )
        .await?;
    Ok(parse_delivery_offers(&printed.text))
}

/// A direct answer, with a short account of how Steve got there (shown folded above the answer).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Answer {
    pub text: String,
    pub thought: String,
    /// work the answer leads to
    pub offers: Vec<Offer>,
    pub model: Option<String>,
    pub failed: bool,
    /// It failed because the question needs tools the answer does not have ([`steve_modules::gateway::GatewayError::NeedsTools`]).
    pub needs_tools: bool,
}

/// Told the reasoning and the answer so far while a chat answer is written.
pub type OnDraft<'a> = &'a (dyn Fn(&str, &str) + Send + Sync);

/// The reasoning and the answer so far in a chat answer still being written (see [`answer_prompt`]). A reply
/// that is not the JSON object asked for is the answer itself, as when it is done.
pub fn draft_of(raw: &str) -> (String, String) {
    let thought = partial_str(raw, "thought").unwrap_or_default();
    let answer = match partial_str(raw, "answer") {
        Some(a) => a,
        None if raw.trim_start().starts_with(['{', '`']) => String::new(),
        None => raw.to_string(),
    };
    (thought.trim().to_string(), answer.trim_start().to_string())
}

/// Answer a chat message; a failure becomes the reply text. `on_draft` hears the answer as it is written.
pub async fn answer(
    gw: &dyn ModelGateway,
    main: &Bot,
    text: &str,
    history: &[Said],
    files: &ChatFiles,
    context: &str,
    on_draft: OnDraft<'_>,
) -> Answer {
    let tools = answer_tools(files);
    let timeout = Duration::from_secs(if files.count > 0 { 150 } else { 90 });
    let on_text = |raw: &str| {
        let (t, a) = draft_of(raw);
        on_draft(&t, &a)
    };
    match with_images(
        files.images.clone(),
        gw.call_streaming(
            &answer_prompt(main, text, history, files, context),
            Tier::Smart,
            timeout,
            &tools,
            &on_text,
        ),
    )
    .await
    {
        Ok(Printed {
            text: raw, model, ..
        }) => {
            let r = first_json(&raw).ok().flatten();
            match r
                .as_ref()
                .and_then(|r| r.get("answer"))
                .and_then(Value::as_str)
                .filter(|a| !a.trim().is_empty())
            {
                Some(a) => {
                    let thought = match r.as_ref().and_then(|r| r.get("thought")) {
                        None | Some(Value::Null) => String::new(),
                        Some(v) => js_head(jstr(v).trim(), 1200).to_string(),
                    };
                    let (text, line_offers) = split_offers(a.trim());
                    let json_offers = r
                        .as_ref()
                        .and_then(|r| r.get("offers"))
                        .map(offers_of)
                        .unwrap_or_default();
                    let offers = if !json_offers.is_empty() {
                        json_offers
                    } else {
                        line_offers
                    };
                    Answer {
                        text,
                        thought,
                        offers,
                        model: Some(model),
                        failed: false,
                        needs_tools: false,
                    }
                }
                None => {
                    let (text, offers) = split_offers(raw.trim());
                    Answer {
                        text,
                        thought: String::new(),
                        offers,
                        model: Some(model),
                        failed: false,
                        needs_tools: false,
                    }
                }
            }
        }
        Err(CoreError::Gateway(GatewayError::LocalNodeUpdating)) => Answer {
            text: steve_i18n::t!("core.node.local_updating"),
            thought: String::new(),
            offers: vec![],
            model: None,
            failed: true,
            needs_tools: false,
        },
        Err(e) => Answer {
            text: format!("（回答失败：{}）", js_head(&e.to_string(), 80)),
            thought: String::new(),
            offers: vec![],
            model: None,
            failed: true,
            needs_tools: gateway_error(e).can_handoff(),
        },
    }
}

pub use steve_modules::changes::FieldSpec;

/// Map a request onto fields; returns `(key, value)` for known keys only.
pub async fn draft_fields(
    gw: &dyn ModelGateway,
    target: &str,
    fields: &[FieldSpec],
    request: &str,
) -> Result<Vec<(String, Value)>> {
    let mut lines = vec![
        format!(
            "You configure \"{target}\" in Steve, a personal assistant app. Map the user's request onto these fields. Change only what the request asks for."
        ),
        "Fields (key · label · type · allowed values · current value):".to_string(),
    ];
    for f in fields {
        let vals = f
            .values
            .as_ref()
            .map(|v| format!(" · {}", v.join("|")))
            .unwrap_or_default();
        lines.push(format!(
            "  {} · {} · {}{} · {}",
            f.key, f.label, f.ty, vals, f.current
        ));
    }
    lines.push("For free-text fields, write the full new value in the user's language (append to the current text if the request adds a rule).".into());
    lines.push("Reply with ONLY JSON: {\"changes\":[{\"key\":\"\",\"value\":...}]}".into());
    let prompt = with_static(&lines.join("\n"), &format!("Request: {}", js_json(request)));
    let raw = gw
        .print(&prompt, Tier::Smart, Duration::from_secs(90))
        .await?;
    let r = first_json(&raw)?;
    let Some(Value::Array(cs)) = r.as_ref().and_then(|r| r.get("changes")) else {
        return Ok(vec![]);
    };
    Ok(cs
        .iter()
        .filter_map(|c| {
            let k = c.get("key")?.as_str()?;
            fields.iter().any(|f| f.key == k).then(|| {
                (
                    k.to_string(),
                    c.get("value").cloned().unwrap_or(Value::Null),
                )
            })
        })
        .collect())
}

#[cfg(test)]
mod usage_tests {
    use super::*;
    use steve_node_api::{Epoch, Measurement, Money, Tokens, UsageScope};

    fn report(
        id: &str,
        measurement: Measurement,
        output: Option<u64>,
        cost: Option<&str>,
    ) -> UsageReport {
        UsageReport {
            report_id: id.into(),
            model: Some("model".into()),
            meter_epoch: Epoch::new("meter").unwrap(),
            scope: UsageScope::Main,
            measurement,
            tokens: Tokens {
                output,
                ..Tokens::default()
            },
            cost: cost.map(|decimal| Money {
                decimal: decimal.into(),
                currency: "USD".into(),
            }),
            context_used: None,
            context_limit: None,
        }
    }

    #[test]
    fn tried_accepts_raw_reports_and_already_normalized_reports_equally() {
        let mut restart = report("restart", Measurement::Delta, Some(3), Some("0.03"));
        restart.meter_epoch = Epoch::new("next").unwrap();
        let reports = vec![
            report("delta", Measurement::Delta, Some(4), Some("0.1")),
            report("live", Measurement::Cumulative, Some(9), Some("0.2")),
            report("end", Measurement::Final, Some(12), Some("0.25")),
            report("end", Measurement::Final, Some(12), Some("0.25")),
            report("stale", Measurement::Cumulative, Some(2), Some("0.01")),
            restart,
        ];
        let raw = Tried::of(Ok(("ok".into(), None)), reports.clone());
        let normalized = Tried::of(Ok(("ok".into(), None)), merged_usage(reports, "model"));
        assert_eq!(raw.usage, normalized.usage);
        assert_eq!(
            raw.usage.len(),
            1,
            "epochs of one model are one accounting row"
        );
        assert_eq!(raw.usage[0].tokens.output, Some(15));
        assert_eq!(raw.usage[0].cost_reported, Some(0.28));
        assert_eq!(raw.reply.unwrap().1, Some(0.28));
    }

    #[test]
    fn cumulative_and_final_replace_deltas_field_by_field_and_ignore_replays() {
        let mut delta = report("d1", Measurement::Delta, Some(4), Some("0.1"));
        delta.tokens.input = Some(8);
        delta.tokens.cache_read = Some(2);
        let mut live = report("live", Measurement::Cumulative, Some(9), Some("0.2"));
        live.tokens.input = Some(10);
        let mut end = report("end", Measurement::Final, Some(0), None);
        end.tokens.reasoning = Some(0);
        let rows = merged_usage(
            [
                delta.clone(),
                delta,
                live.clone(),
                live,
                end.clone(),
                end,
                report("late", Measurement::Delta, Some(10), Some("1")),
            ],
            "model",
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].tokens,
            Tokens {
                input: Some(10),
                output: Some(0),
                cache_read: Some(2),
                cache_write: None,
                reasoning: Some(0),
            }
        );
        assert_eq!(rows[0].cost.as_ref().unwrap().decimal, "0.2");
    }

    #[test]
    fn context_only_and_cost_only_reports_do_not_reset_token_counts_or_finalize_them() {
        let mut context = report("context", Measurement::Final, None, None);
        context.context_used = Some(100);
        let rows = merged_usage(
            [
                report("d1", Measurement::Delta, Some(4), None),
                context,
                report("cost", Measurement::Cumulative, None, Some("0.2")),
                report("d2", Measurement::Delta, Some(6), None),
                report("end", Measurement::Final, Some(12), None),
            ],
            "model",
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tokens.output, Some(12));
        assert_eq!(rows[0].tokens.input, None);
        assert_eq!(rows[0].context_used, Some(100));
        assert_eq!(rows[0].cost.as_ref().unwrap().decimal, "0.2");
    }

    #[test]
    fn all_is_selected_per_model_and_epoch_with_main_as_a_field_fallback() {
        let mut main = report("main", Measurement::Final, Some(20), Some("0.2"));
        main.tokens.input = Some(10);
        let mut all = report("all", Measurement::Final, Some(25), None);
        all.scope = UsageScope::All;
        let mut other_model = report("other-model", Measurement::Final, Some(7), Some("0.07"));
        other_model.model = Some("other".into());
        let mut other_epoch = report("other-epoch", Measurement::Final, Some(3), Some("0.03"));
        other_epoch.meter_epoch = Epoch::new("next").unwrap();
        let rows = merged_usage([main, all, other_model, other_epoch], "model");
        assert_eq!(
            rows.len(),
            3,
            "main/all of one model and epoch share one bill"
        );
        let all = rows.iter().find(|r| r.scope == UsageScope::All).unwrap();
        assert_eq!((all.tokens.input, all.tokens.output), (Some(10), Some(25)));
        assert_eq!(all.cost.as_ref().unwrap().decimal, "0.2");
        assert!(
            rows.iter()
                .any(|r| r.model.as_deref() == Some("other") && r.tokens.output == Some(7))
        );
        assert!(
            rows.iter()
                .any(|r| r.meter_epoch.as_str() == "next" && r.tokens.output == Some(3))
        );
        assert_eq!(
            merged_usage(rows.clone(), "model"),
            rows,
            "normalization is idempotent"
        );
    }

    #[test]
    fn switching_scopes_across_epochs_does_not_create_an_extra_model_call() {
        let mut all = report("all", Measurement::Final, Some(25), None);
        all.scope = UsageScope::All;
        let mut restart = report("restart", Measurement::Final, Some(3), Some("0.03"));
        restart.meter_epoch = Epoch::new("next").unwrap();
        let tried = Tried::of(
            Ok(("ok".into(), None)),
            vec![
                report("main", Measurement::Final, Some(20), Some("0.2")),
                all,
                restart,
            ],
        );
        assert_eq!(tried.usage.len(), 1);
        assert_eq!(tried.usage[0].tokens.output, Some(28));
        assert_eq!(tried.usage[0].cost_reported, Some(0.23));
        assert_eq!(tried.usage[0].detail, json!({"scope": "all"}));
    }

    #[test]
    fn choosing_all_preserves_the_first_model_for_call_metadata() {
        let mut other = report("other", Measurement::Final, Some(7), None);
        other.model = Some("other".into());
        let mut all = report("all", Measurement::Final, Some(25), None);
        all.scope = UsageScope::All;
        let tried = Tried::of(
            Ok(("ok".into(), None)),
            vec![
                report("main", Measurement::Final, Some(20), None),
                other,
                all,
            ],
        );
        assert_eq!(
            tried
                .usage
                .iter()
                .map(|u| (u.model.as_str(), u.tokens.output))
                .collect::<Vec<_>>(),
            [("model", Some(25)), ("other", Some(7)),]
        );
    }

    #[test]
    fn empty_or_cost_only_all_does_not_erase_main_tokens_and_background_is_not_this_attempt() {
        for (output, cost, want_output, want_cost) in [
            (None, None, Some(20), "0.2"),
            (None, Some("0.3"), Some(20), "0.3"),
            (Some(0), Some("0"), Some(0), "0"),
        ] {
            let mut all = report("all", Measurement::Final, output, cost);
            all.scope = UsageScope::All;
            let mut background = report("background", Measurement::Final, Some(99), Some("9"));
            background.scope = UsageScope::Background;
            let rows = merged_usage(
                [
                    report("main", Measurement::Final, Some(20), Some("0.2")),
                    all,
                    background,
                ],
                "model",
            );
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].tokens.output, want_output);
            assert_eq!(rows[0].cost.as_ref().unwrap().decimal, want_cost);
        }
    }

    #[test]
    fn missing_models_are_filled_before_selecting_scopes() {
        let mut main = report("main", Measurement::Final, Some(20), None);
        main.model = None;
        let mut all = report("all", Measurement::Final, Some(25), None);
        all.scope = UsageScope::All;
        let rows = merged_usage([main, all], "model");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tokens.output, Some(25));
    }

    #[test]
    fn invalid_delta_cost_does_not_become_a_reported_zero() {
        let rows = merged_usage(
            [
                report("d1", Measurement::Delta, Some(0), Some("invalid")),
                report("d2", Measurement::Delta, None, Some("0")),
            ],
            "model",
        );
        assert_eq!(model_usage(rows[0].clone()).cost_reported, None);
        for decimal in ["NaN", "inf", "-inf"] {
            assert_eq!(
                cost_f64(&Money {
                    decimal: decimal.into(),
                    currency: "USD".into()
                }),
                None
            );
        }
    }

    #[test]
    fn delta_snapshots_are_idempotent_even_with_context_and_cost_only_updates() {
        let reports = vec![
            report("d1", Measurement::Delta, Some(4), None),
            report("context", Measurement::Cumulative, None, None),
            report("d2", Measurement::Delta, Some(6), None),
            report("cost", Measurement::Cumulative, None, Some("0.1")),
        ];
        let rows = merged_usage(reports.clone(), "model");
        assert_eq!(rows[0].tokens.output, Some(10));
        assert_eq!(rows[0].tokens.input, None);
        assert_eq!(rows[0].measurement, Measurement::Cumulative);
        assert_eq!(merged_usage(rows.clone(), "model"), rows);
        assert_eq!(
            Tried::of(Ok(("ok".into(), None)), reports).usage,
            Tried::of(Ok(("ok".into(), None)), rows).usage,
        );
        let unknown_cost = vec![report("bad", Measurement::Delta, None, Some("invalid"))];
        let rows = merged_usage(unknown_cost.clone(), "model");
        assert!(rows.is_empty());
        assert_eq!(
            Tried::of(Ok(("ok".into(), None)), unknown_cost).usage,
            Tried::of(Ok(("ok".into(), None)), rows).usage,
        );
    }

    #[test]
    fn invalid_or_mixed_currency_deltas_stay_unknown_until_a_valid_snapshot() {
        let mut foreign = report("foreign", Measurement::Delta, Some(2), Some("0.2"));
        foreign.cost.as_mut().unwrap().currency = "EUR".into();
        let reports = vec![
            report("d1", Measurement::Delta, Some(4), Some("0.1")),
            foreign,
            report("d2", Measurement::Delta, Some(3), Some("0")),
        ];
        let rows = merged_usage(reports.clone(), "model");
        assert_eq!(rows[0].tokens.output, Some(9));
        assert_eq!(rows[0].cost, None);
        let rows = merged_usage(
            reports
                .into_iter()
                .chain([report("end", Measurement::Final, Some(10), Some("0.4"))]),
            "model",
        );
        assert_eq!(rows[0].cost.as_ref().unwrap().decimal, "0.4");
    }

    #[test]
    fn failed_retries_of_the_same_model_are_added_after_each_attempt_is_settled() {
        let mut total = vec![];
        for _ in 0..2 {
            let tried = Tried::of(
                Err(OneShotError::Failed("failed".into())),
                vec![
                    report("live", Measurement::Cumulative, Some(4), Some("0.04")),
                    report("end", Measurement::Final, Some(6), Some("0.06")),
                ],
            );
            merge_usage(&mut total, tried.usage);
        }
        assert_eq!(total.len(), 1);
        assert_eq!(total[0].tokens.output, Some(12));
        assert_eq!(total[0].tokens.input, None);
        assert_eq!(total[0].cost_reported, Some(0.12));
    }

    #[test]
    fn cancellation_and_timeout_keep_consumed_usage_without_a_successful_reply() {
        for error in [
            OneShotError::Timeout(TimeoutPhase::Execution),
            OneShotError::Harness {
                text: "cancelled".into(),
                code: None,
                transient: false,
            },
        ] {
            let tried = Tried::of(
                Err(error),
                vec![
                    report("live", Measurement::Cumulative, Some(10), Some("0.1")),
                    report("end", Measurement::Final, Some(12), Some("0.12")),
                ],
            );
            assert!(tried.reply.is_err());
            assert_eq!(tried.usage.len(), 1);
            assert_eq!(tried.usage[0].tokens.output, Some(12));
            assert_eq!(tried.usage[0].cost_reported, Some(0.12));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bot(id: &str) -> Bot {
        Bot {
            id: id.into(),
            workspace_id: "default".into(),
            owner: None,
            name: id.into(),
            role: "r".into(),
            specialties: vec![],
            main: id == "steve",
            harness: "claude-code".into(),
            model: None,
            reasoning_effort: steve_types::ReasoningEffort::Default,
            rules: String::new(),
            accept_mode: "inherit".into(),
            perm_mode: "ask".into(),
            enabled: true,
            revision: 1,
            updated: 0,
            persona: String::new(),
            proactive: 1,
            avatar: Default::default(),
            prompt: None,
            device: None,
        }
    }
    fn project(id: &str, default_bot: Option<&str>) -> Project {
        Project {
            id: id.into(),
            workspace_id: "default".into(),
            name: id.into(),
            description: String::new(),
            device_id: "hub".into(),
            path: "/x".into(),
            kind: "dir".into(),
            worktree: false,
            default_bot: default_bot.map(String::from),
            release: None,
            archived: false,
            created: 0,
            updated: 0,
            remote_url: None,
            default_branch: None,
            build_artifact_paths: vec![],
            review_skill_id: None,
            pre_merge_checks: Vec::new(),
        }
    }
    fn ctx() -> RouteCtx {
        RouteCtx {
            bots: vec![bot("steve"), bot("dev"), bot("writer")],
            projects: vec![project("prj_a", Some("dev")), project("prj_b", None)],
            tags: vec![
                Tag {
                    id: "tag_1".into(),
                    workspace_id: "default".into(),
                    name: "t".into(),
                    cat: "domain".into(),
                    description: "d".into(),
                    created_by: "你".into(),
                    created: 0,
                },
                Tag {
                    id: "tag_bug".into(),
                    workspace_id: "default".into(),
                    name: "bug".into(),
                    cat: "kind".into(),
                    description: "修复".into(),
                    created_by: "Steve".into(),
                    created: 0,
                },
                Tag {
                    id: "tag_feat".into(),
                    workspace_id: "default".into(),
                    name: "feat".into(),
                    cat: "kind".into(),
                    description: "新增".into(),
                    created_by: "Steve".into(),
                    created: 0,
                },
            ],
            steve_project: Some("prj_a".into()),
            ..Default::default()
        }
    }

    #[test]
    fn first_json_is_greedy() {
        assert_eq!(
            first_json("x {\"a\":{\"b\":1}} y").unwrap(),
            Some(json!({"a":{"b":1}}))
        );
        assert_eq!(first_json("none").unwrap(), None);
        assert!(first_json("{bad}").is_err());
    }

    #[test]
    fn route_validates_against_what_exists() {
        let c = ctx();
        let r = parse_route(&c, "做个东西", r#"{"kind":"item","title":"","bot":"ghost","project":"prj_x","tags":["tag_1","tag_9"],"newTags":[{"name":"x","cat":"kind","description":"d"},{"name":"n","cat":"domain","description":"d"},{"name":"m","cat":"domain","description":"d"}],"reply":"好"}"#, false).unwrap();
        assert_eq!(r.project, None);
        assert_eq!(r.title, "做个东西");
        assert_eq!(r.goal, "做个东西");
        assert_eq!(r.tag_ids, vec!["tag_1"]);
        // a new tag never goes under kind: the first one that may is taken
        assert_eq!(
            r.new_tags.iter().map(|t| &*t.name).collect::<Vec<_>>(),
            ["n"]
        );
        // one category at most, the first named, put first
        let r = parse_route(
            &c,
            "修",
            r#"{"kind":"item","tags":["tag_1","tag_bug","tag_feat","tag_1"]}"#,
            false,
        )
        .unwrap();
        assert_eq!(r.tag_ids, vec!["tag_bug", "tag_1"]);
        assert!(parse_route(&c, "x", r#"{"kind":"nope"}"#, false).is_none());
        assert!(parse_route(&c, "x", "no json", false).is_none());
    }

    #[test]
    fn route_prompt_includes_structured_recent_items_and_clips_giant_inputs() {
        let mut c = ctx();
        c.items = vec!["ST-2".into(), "ST-20".into(), "ST-206".into()];
        c.recent_items = vec![
            FocusItem {
                id: "ST-20".into(),
                title: "旧任务".into(),
                status: "closed".into(),
                origin: String::new(),
            },
            FocusItem {
                id: "ST-206".into(),
                title: "新任务".into(),
                status: "open".into(),
                origin: String::new(),
            },
        ];
        let huge = "a".repeat(ROUTE_INPUT_MAX_CHARS + 500);
        let p = route_prompt_for(&c, &[huge], &[], false);
        let (head, tail) = split_static(&p);
        assert!(!head.unwrap().contains("Recent items of this workspace"));
        assert!(tail.contains("  ST-20: 旧任务 · closed\n"));
        assert!(tail.contains("  ST-206: 新任务 · open\n"));
        assert!(tail.contains("omitted 1000 chars"));
        assert_eq!(
            parse_route(
                &c,
                "ST-206 进度怎么样了？",
                r#"{"kind":"status","item":"ST-206"}"#,
                false
            )
            .unwrap()
            .kind,
            "status"
        );
    }

    #[test]
    fn route_prompt_has_context() {
        let c = ctx();
        let h = vec![
            Said {
                author: "me".into(),
                text: "问".into(),
            },
            Said {
                author: "steve".into(),
                text: "答".into(),
            },
        ];
        let p = route_prompt(&c, "按建议", &h, false);
        assert!(p.contains("Recent conversation, oldest first:\n  User: \"问\"\n  Steve: \"答\""));
        assert!(p.contains("is in project prj_a."));
        assert!(p.contains("User message: \"按建议\""));
        // the workspace part is the cached head, the conversation comes after it
        let (head, tail) = split_static(&p);
        let head = head.unwrap();
        assert!(head.starts_with(ROUTE_RULES.trim_end()));
        assert!(
            head.contains("is in project prj_a.")
                && head.contains("Reply with ONLY one JSON object")
        );
        assert!(!head.contains("User message:") && tail.contains("User message: \"按建议\""));
        assert!(!head.contains("\n\n") && !tail.contains("\n\n"));
        // the same workspace gives the same head whatever the message
        assert_eq!(
            split_static(&route_prompt(&c, "别的", &[], true)).0,
            Some(head)
        );
    }

    fn readable(id: &str, name: &str) -> Readable {
        Readable {
            file_id: id.into(),
            rel_path: format!(".steve/attachments/{}-{name}", &id[4..]),
        }
    }

    #[test]
    fn an_answer_reading_attachments_has_read_and_nothing_else() {
        let none = ChatFiles::default();
        assert_eq!(
            answer_tools(&none),
            ThinkTools::None,
            "no attachments: no tools"
        );
        // attached, but only inline images: nothing to read, still no tools
        let images = ChatFiles {
            count: 1,
            images: vec![json!({"type": "image"})],
            ..ChatFiles::default()
        };
        assert_eq!(answer_tools(&images), ThinkTools::None);
        let files = ChatFiles {
            readable: vec![readable("fil_a1", "log.txt"), readable("fil_b2", "big.png")],
            count: 3,
            images: vec![json!({"type": "image"})],
            ..ChatFiles::default()
        };
        let t = answer_tools(&files);
        assert_eq!(
            t,
            ThinkTools::Read(vec![
                Readable {
                    file_id: "fil_a1".into(),
                    rel_path: ".steve/attachments/a1-log.txt".into()
                },
                Readable {
                    file_id: "fil_b2".into(),
                    rel_path: ".steve/attachments/b2-big.png".into()
                },
            ])
        );
        assert!(t.any() && !ThinkTools::None.any());
    }

    #[test]
    fn a_reply_being_written_is_read_as_far_as_it_goes() {
        let full = "```json\n{\"thought\":\"用户问\\\"你好\\\"\",\"answer\":\"你好\\n**呀** \\ud83d\\ude00\"}\n```";
        let mut seen = vec![];
        for n in (0..=full.len()).filter(|n| full.is_char_boundary(*n)) {
            seen.push(draft_of(&full[..n]));
        }
        assert_eq!(seen[0], (String::new(), String::new()));
        assert!(seen.contains(&("用户".into(), String::new())));
        assert!(
            seen.contains(&("用户问\"".into(), String::new())),
            "an escape is decoded once whole"
        );
        assert!(
            seen.contains(&("用户问\"你好\"".into(), "你好\n**呀** ".into())),
            "a cut-off \\u escape or surrogate pair is left out"
        );
        assert_eq!(
            seen.last().unwrap(),
            &("用户问\"你好\"".into(), "你好\n**呀** 😀".into())
        );
        /* it only ever grows */
        for w in seen.windows(2) {
            assert!(w[1].1.starts_with(&w[0].1), "{:?} → {:?}", w[0], w[1]);
        }
        assert_eq!(
            partial_str(
                r#"{"thought":"说 \"answer\": \"x\"","answer": "y"#,
                "answer"
            )
            .as_deref(),
            Some("y")
        );
        assert_eq!(draft_of("直接回答"), (String::new(), "直接回答".into()));
    }

    /// What a failed call says: the adapter's words, cut.
    #[test]
    fn a_failed_run_says_why_in_steves_words() {
        let said = |e| call_error(e).to_string();
        assert_eq!(
            said(OneShotError::Timeout(TimeoutPhase::FirstByte)),
            "网关在 first_byte 阶段超时"
        );
        assert_eq!(
            said(OneShotError::Failed("nope".into())),
            "模型请求无法启动：nope"
        );
        let long = "x".repeat(400);
        assert_eq!(
            said(OneShotError::Failed(long.clone())).len(),
            "模型请求无法启动：".len() + 300
        );
        assert_eq!(
            said(OneShotError::Harness {
                text: long,
                code: None,
                transient: false
            })
            .len(),
            300
        );
        assert_eq!(
            said(OneShotError::Unsupported("images")),
            "当前模型或运行环境不支持读取图片：images"
        );
        assert_eq!(
            said(OneShotError::Unsupported("audio")),
            "unsupported: audio"
        );
    }

    #[test]
    fn deterministic_route_preserves_kind_project_and_title() {
        let r = Route::deterministic(
            "research",
            "先检查登录回调问题，再补充完整的端到端测试；最后顺便把日志里的冗余字段也清理掉",
            Some("prj_a".into()),
            "确定性规则",
        );
        assert!(r.title_fallback);
        assert!(r.title.chars().count() <= crate::thread::title::MAX_FALLBACK_TITLE_CHARS);
        assert_eq!(r.title, "先检查登录回调问题，再补充完整的端到端测试");
        assert_eq!(r.kind, "research");
        assert_eq!(r.project.as_deref(), Some("prj_a"));
        assert_eq!(r.why, "确定性规则");
        assert_eq!(
            Route::deterministic("answer", "x", None, "why").kind,
            "answer"
        );
    }

    #[tokio::test]
    async fn a_failing_or_unusable_router_returns_explicit_error() {
        enum GwMode {
            Reply(&'static str),
            Timeout,
            LocalUpdating,
        }
        struct Gw(GwMode);
        #[async_trait]
        impl ModelGateway for Gw {
            async fn call(&self, _: &str, _: Tier, _: Duration, _: &ThinkTools) -> Result<Printed> {
                match self.0 {
                    GwMode::Reply(t) => Ok(Printed {
                        text: t.into(),
                        model: "m".into(),
                        cost_usd: None,
                        ..Default::default()
                    }),
                    GwMode::Timeout => Err(msg("Command timed out after 60000 ms")),
                    GwMode::LocalUpdating => Err(GatewayError::LocalNodeUpdating.into()),
                }
            }
        }
        let c = ctx();
        assert!(matches!(
            route(&Gw(GwMode::Timeout), &c, "知识系统怎么运作", &[], false).await,
            Err(RouteError::ModelCall(GatewayError::Other(m))) if m.contains("60000")
        ));
        let single_updating = route(&Gw(GwMode::LocalUpdating), &c, "帮我看看状态", &[], false)
            .await
            .unwrap_err();
        assert_eq!(
            single_updating,
            RouteError::ModelCall(GatewayError::LocalNodeUpdating)
        );
        assert!(single_updating.is_local_node_updating());
        let batch_updating = route_many(
            &Gw(GwMode::LocalUpdating),
            &c,
            &["帮我看看状态".into()],
            &[],
        )
        .await
        .unwrap_err();
        assert_eq!(
            batch_updating,
            RouteError::ModelCall(GatewayError::LocalNodeUpdating)
        );
        assert!(batch_updating.is_local_node_updating());
        for bad in ["不是 JSON", r#"{"kind":"build"}"#] {
            assert!(matches!(
                route(&Gw(GwMode::Reply(bad)), &c, "知识系统怎么运作", &[], false).await,
                Err(RouteError::UnusableOutput(_))
            ));
        }
        assert!(
            route(&Gw(GwMode::Timeout), &c, "x", &[], true)
                .await
                .is_err()
        );
    }

    #[test]
    fn route_reads_the_new_fields() {
        let mut c = ctx();
        c.items = vec!["ST-3".into()];
        let r = parse_route(&c, "x", r#"{"kind":"research","confidence":0.82,"signals":["question","lookup","nope","question"],"offers":[{"title":"修评论渲染","goal":""}],"project":"prj_a","bot":"steve"}"#, false).unwrap();
        assert_eq!(r.kind, "research");
        assert_eq!(r.confidence, 0.82);
        assert_eq!(r.signals, vec!["question", "lookup"]);
        assert_eq!(r.offers, vec![Offer::new("修评论渲染", "修评论渲染")]);
        let r = parse_route(&c, "x", r#"{"kind":"answer"}"#, false).unwrap();
        assert_eq!((r.kind.as_str(), r.confidence), ("answer", 0.5));
        let r = parse_route(
            &c,
            "x",
            r##"{"kind":"supplement","item":"#st-3","confidence":2}"##,
            false,
        )
        .unwrap();
        assert_eq!(
            (r.item.as_deref(), r.confidence, r.item_ref_rejected),
            (Some("ST-3"), 1.0, false)
        );
        let rejected = parse_route(
            &c,
            "x",
            r#"{"kind":"supplement","item":"ST-9","itemWhy":"外工作区"}"#,
            false,
        )
        .unwrap();
        assert_eq!(
            rejected.kind, "research",
            "invalid/foreign item ref falls back to no-ref"
        );
        assert_eq!(rejected.item, None);
        assert!(rejected.items.is_empty());
        assert!(rejected.item_ref_rejected);

        // Partial rejection keeps valid IDs while still flagging `item_ref_rejected` for telemetry.
        let partial_rejected = parse_route(
            &c,
            "x",
            r#"{"kind":"supplement","items":["ST-3","ST-9"],"itemWhy":"含越权目标"}"#,
            false,
        )
        .unwrap();
        assert_eq!(partial_rejected.kind, "supplement");
        assert_eq!(partial_rejected.items, vec!["ST-3"]);
        assert_eq!(partial_rejected.item.as_deref(), Some("ST-3"));
        assert!(partial_rejected.item_ref_rejected);
        assert!(parse_route(&c, "x", r#"{"kind":"supplement"}"#, false).is_none());
        assert!(parse_route(&c, "x", r#"{"kind":"status"}"#, false).is_none());
        let r = parse_route(&c, "x", r#"{"kind":"reroute","item":"ST-9"}"#, false).unwrap();
        assert_eq!(r.item, None);
        assert!(r.item_ref_rejected);
        let multi = parse_route(
            &c,
            "做两件事",
            r#"{"kind":"item","confidence":0.95,"signals":["explicit"],"tasks":[{"key":"api","title":"第一件","goal":"做一"},{"key":"ui","title":"第二件","goal":"做二","deps":["api"],"relations":[{"item":"api","kind":"relates","why":"依赖第一件接口"},{"item":"ST-3","kind":"from","why":"基于原事项"}]}]}"#,
            false,
        )
        .unwrap();
        assert_eq!(multi.tasks.len(), 2);
        assert_eq!(multi.tasks[1].deps, vec!["api"]);
        assert_eq!(multi.tasks[1].relations.len(), 2);
        assert_eq!(multi.tasks[1].relations[0].item, "api");
        assert_eq!(
            multi.tasks[1].relations[0].kind,
            steve_types::ItemRelationKind::Relates
        );
        assert_eq!(multi.tasks[1].relations[1].item, "ST-3");
        assert_eq!(
            multi.tasks[1].relations[1].kind,
            steve_types::ItemRelationKind::From
        );
        assert_eq!(multi.relations_rejected, 0);
        let r = parse_route(
            &c,
            "x",
            r#"{"kind":"ask","options":["对话页"," ","事项页","设置页","更多"]}"#,
            false,
        )
        .unwrap();
        assert_eq!(r.options, vec!["对话页", "事项页", "设置页"]);
        for k in KINDS {
            if k == "offer" {
                let mut oc = c.clone();
                oc.active_offers = Some(ActiveOfferContext {
                    message_id: "m_1".into(),
                    offers: vec![steve_types::ThreadOffer {
                        id: "B".into(),
                        title: "方案 B".into(),
                        goal: "实现 B".into(),
                        project: None,
                        tags: vec![],
                        bot: None,
                        node: None,
                        node_tags: vec![],
                        deps: vec![],
                        relations: vec![],
                        group: Some("plan".into()),
                        recommended: false,
                        rationale: None,
                        why: None,
                        reason: None,
                        rejected: None,
                        warnings: vec![],
                        state: steve_types::OfferState::Open,
                        item: None,
                        proposal_id: None,
                        folded: None,
                        round: None,
                        project_needed: false,
                        explicit_no_project: false,
                        project_candidates: vec![],
                        title_fallback: false,
                    }],
                });
                let parsed = parse_route(
                    &oc,
                    "做 B",
                    r#"{"kind":"offer","offer_action":{"action":"take","offer_ids":["b"]}}"#,
                    false,
                )
                .unwrap();
                assert_eq!(
                    parsed.offer_reply,
                    Some(OfferReply::Take {
                        offer_ids: vec!["B".into()]
                    })
                );
            } else {
                assert!(
                    parse_route(
                        &c,
                        "x",
                        &format!(r#"{{"kind":"{k}","item":"ST-3"}}"#),
                        false
                    )
                    .is_some()
                );
            }
        }

        c.items = vec![
            "ST-268".into(),
            "ST-269".into(),
            "ST-10".into(),
            "ST-11".into(),
        ];
        let typed = parse_route(
            &c,
            "做新事项，和 ST-268 衔接",
            r##"{
              "kind":"item",
              "title":"新功能",
              "goal":"实现新功能",
              "relations":[
                {"item":"#st-268","kind":"blocks","why":"不确定是否阻塞","uncertain":true},
                {"item":"ST-269","kind":"relates","why":"衔接上下文"},
                {"item":"ST-10","kind":"blocks","why":"强依赖前置","uncertain":false},
                {"item":"ST-11","kind":"from","why":"从旧事项拆分"},
                {"item":"ST-999","kind":"blocks","why":"外工作区未知事项"}
              ]
            }"##,
            false,
        )
        .unwrap();
        assert_eq!(typed.relations_rejected, 1);
        assert_eq!(typed.relations.len(), 4);
        assert_eq!(typed.relations[0].item, "ST-268");
        assert_eq!(
            typed.relations[0].kind,
            steve_types::ItemRelationKind::Relates,
            "uncertain blocks must fall back to relates"
        );
        assert_eq!(
            typed.relations[1].kind,
            steve_types::ItemRelationKind::Relates
        );
        assert_eq!(
            typed.relations[2].kind,
            steve_types::ItemRelationKind::Blocks
        );
        assert_eq!(typed.relations[3].kind, steve_types::ItemRelationKind::From);
    }

    #[test]
    fn route_offer_rejects_missing_context_and_same_group_multi_take() {
        let mut c = ctx();
        // Without active_offers, kind="offer" is unusable.
        assert!(
            parse_route(
                &c,
                "做 B",
                r#"{"kind":"offer","offer_action":{"action":"take","offer_ids":["B"]}}"#,
                false
            )
            .is_none()
        );
        let mk = |id: &str, group: Option<&str>, recommended: bool| steve_types::ThreadOffer {
            id: id.into(),
            title: format!("方案 {id}"),
            goal: format!("做 {id}"),
            project: None,
            tags: vec![],
            bot: None,
            node: None,
            node_tags: vec![],
            deps: vec![],
            relations: vec![],
            group: group.map(String::from),
            recommended,
            rationale: Some("对比取舍".into()),
            why: None,
            reason: None,
            rejected: None,
            warnings: vec![],
            state: steve_types::OfferState::Open,
            item: None,
            proposal_id: None,
            folded: None,
            round: None,
            project_needed: false,
            explicit_no_project: false,
            project_candidates: vec![],
            title_fallback: false,
        };
        c.active_offers = Some(ActiveOfferContext {
            message_id: "m_1".into(),
            offers: vec![
                mk("A", Some("plan"), true),
                mk("B", Some("plan"), false),
                mk("C", None, false),
            ],
        });
        // Reject picking two from the same exclusive group.
        assert!(
            parse_route(
                &c,
                "A 和 B 都做",
                r#"{"kind":"offer","offer_action":{"action":"take","offer_ids":["A","B"]}}"#,
                false
            )
            .is_none()
        );
        // Allow picking one from the group + an independent offer.
        let mixed = parse_route(
            &c,
            "选 A 和 C",
            r#"{"kind":"offer","offer_action":{"action":"take","offer_ids":["a","c"]}}"#,
            false,
        )
        .unwrap();
        assert_eq!(
            mixed.offer_reply,
            Some(OfferReply::Take {
                offer_ids: vec!["A".into(), "C".into()]
            })
        );
        // Dismiss all when offer_ids is empty.
        let dismiss = parse_route(
            &c,
            "不用",
            r#"{"kind":"offer","offer_action":{"action":"dismiss","offer_ids":[]}}"#,
            false,
        )
        .unwrap();
        assert_eq!(
            dismiss.offer_reply,
            Some(OfferReply::Dismiss { offer_ids: vec![] })
        );
    }

    #[test]
    fn parse_delivery_offers_and_prompt_cover_groups_and_empty_deliveries() {
        let prompt = delivery_offers_prompt(&DeliveryOfferInput {
            item_id: "ST-269",
            item_title: "方案报告",
            item_goal: "评估两种接入方案",
            summary: "建议优先采用方案 A。",
            outputs: &[crate::runtime::Output {
                kind: "report".into(),
                title: "设计报告".into(),
                location: Some("outputs/report.md".into()),
                role: None,
            }],
            checks: &[crate::runtime::Check {
                name: "review".into(),
                passed: true,
                operated: false,
                scope: Some("unit".into()),
            }],
            project: Some("prj_a"),
        });
        assert!(prompt.contains("Delivered item: ST-269 — 方案报告"));
        assert!(prompt.contains("outputs/report.md"));

        let parsed = parse_delivery_offers(
            r#"{"offers":[{"key":"A","title":"方案 A","goal":"实现 A","group":"plan","recommended":true,"rationale":"改动小"},{"key":"B","title":"方案 B","goal":"实现 B","group":"plan","rationale":"长期更稳"}]}"#,
        );
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].group.as_deref(), Some("plan"));
        assert!(parsed[0].recommended);
        assert_eq!(parsed[0].rationale.as_deref(), Some("改动小"));
        assert!(!parsed[1].recommended);
        assert!(parse_delivery_offers(r#"{"offers":[]}"#).is_empty());
    }

    #[test]
    fn the_tag_note_is_left_to_the_code() {
        assert_eq!(
            strip_tag_note("好，交给开发 Bot 了。 标签：前端。"),
            "好，交给开发 Bot 了。"
        );
        assert_eq!(
            strip_tag_note("好。标签：前端、发布交付（新建）。 标签：前端。"),
            "好。"
        );
        assert_eq!(strip_tag_note("标签：前端"), "");
        let r = parse_route(
            &ctx(),
            "x",
            r#"{"kind":"item","reply":"交给它了。 标签：前端。"}"#,
            false,
        )
        .unwrap();
        assert_eq!(r.reply, "交给它了。");
    }

    #[test]
    fn an_offer_line_is_taken_off_the_answer() {
        let (t, offers) = split_offers(
            "结论在前。\n\n细节。\nOFFER: {\"title\":\"修评论\",\"goal\":\"让评论支持 markdown\",\"bot\":\"dev\",\"why\":\"熟悉前端渲染\"}\n",
        );
        assert_eq!(t, "结论在前。\n\n细节。");
        assert_eq!(offers.len(), 1);
        let o = &offers[0];
        assert_eq!(o.goal, "让评论支持 markdown");
        assert_eq!(o.bot.as_deref(), Some("dev"));
        assert_eq!(o.why.as_deref(), Some("熟悉前端渲染"));

        // Multi-line OFFERs and JSON arrays preserve order, tags, project override, and sibling deps.
        let (t2, multi) = split_offers(
            "拆解如下：\nOFFER: {\"key\":\"api\",\"title\":\"后端接口\",\"goal\":\"写 API\",\"node_tags\":[\"Linux\",\"gpu\"],\"project\":null}\nOFFER: [{\"key\":\"ui\",\"title\":\"前端页面\",\"goal\":\"写 UI\",\"node\":\"macbook\",\"deps\":[\"api\"]}]\n",
        );
        assert_eq!(t2, "拆解如下：");
        assert_eq!(multi.len(), 2);
        assert_eq!(multi[0].key.as_deref(), Some("api"));
        assert_eq!(multi[0].node_tags, vec!["linux", "gpu"]);
        assert_eq!(multi[0].project, Some(None));
        assert_eq!(multi[1].node.as_deref(), Some("macbook"));
        assert_eq!(multi[1].deps, vec!["api"]);

        let (t, offers) = split_offers("说到 OFFER: 这个词");
        assert_eq!(
            (t.as_str(), offers.is_empty()),
            ("说到 OFFER: 这个词", true)
        );
        let (t, offers) = split_offers("答\nOFFER: 不是 JSON");
        assert_eq!(
            (t.as_str(), offers.is_empty()),
            ("答\nOFFER: 不是 JSON", true)
        );
    }

    #[test]
    fn the_router_hears_about_the_machine_where_steve_operates_it() {
        const MACHINE: &str = "acts on the machine the Hub runs on";
        let c = ctx();
        assert!(!c.operator);
        assert!(!route_prompt(&c, "看下本机的目录", &[], false).contains(MACHINE));
        let c = RouteCtx {
            operator: true,
            ..ctx()
        };
        let p = route_prompt(&c, "看下本机的目录", &[], false);
        assert!(p.contains(MACHINE), "{p}");
        assert!(
            p.contains("is research") && p.contains("is still an item"),
            "{p}"
        );
    }

    #[test]
    fn a_burst_is_one_prompt_and_one_array() {
        let c = ctx();
        let one = route_prompt(&c, "修登录页", &[], false);
        assert_eq!(one, route_prompt_for(&c, &["修登录页".into()], &[], false));
        let texts: Vec<String> = vec!["修登录页".into(), "加一个叫财务的标签".into()];
        let p = route_prompt_for(&c, &texts, &[], false);
        assert!(p.contains("  1: \"修登录页\"\n  2: \"加一个叫财务的标签\""));
        assert!(p.contains("a JSON array of 2 objects"));
        assert!(!p.contains("User message:"));
        let raw = r#"[{"kind":"item","confidence":0.9,"signals":["change"]},{"kind":"config","confidence":0.9}]"#;
        let rs = parse_routes(&c, &texts, &format!("好的：\n{raw}")).unwrap();
        assert_eq!(
            rs.iter().map(|r| r.kind.as_str()).collect::<Vec<_>>(),
            ["item", "config"]
        );
        /* one missing or unusable: use deterministic routes for the batch */
        assert!(parse_routes(&c, &texts, r#"[{"kind":"item"}]"#).is_none());
        assert!(parse_routes(&c, &texts, r#"[{"kind":"item"},{"kind":"nope"}]"#).is_none());
        assert!(parse_routes(&c, &texts, r#"{"kind":"item"}"#).is_none());
    }

    #[test]
    fn route_prompt_lists_focus_items_and_research() {
        let mut c = ctx();
        c.focus = vec![FocusItem {
            id: "ST-21".into(),
            title: "改按钮".into(),
            status: "run".into(),
            origin: "帮我把按钮改了".into(),
        }];
        c.researching = true;
        let p = route_prompt(&c, "x", &[], false);
        assert!(p.starts_with("You are the router of Steve"));
        assert!(p.contains("Reading code, docs or the knowledge base to answer a question is research, not an item."));
        assert!(p.contains("  ST-21: 改按钮 · run · \"帮我把按钮改了\""));
        assert!(p.contains("Steve is reading for an earlier question right now."));
        assert!(p.contains("  prj_a: prj_a —  · dev"));
        assert!(!p.contains("Bots (id: role):"));
    }
    #[tokio::test]
    async fn shared_gateway_passes_images_and_clears_the_scope() {
        struct Capture;
        #[async_trait]
        impl ModelGateway for Capture {
            async fn call(&self, _: &str, _: Tier, _: Duration, _: &ThinkTools) -> Result<Printed> {
                let images = current_images().expect("image scope reaches actual model gateway");
                assert_eq!(images[0]["source"]["data"], "aW1hZ2U=");
                Ok(Printed::default())
            }
        }
        use steve_modules::Gateway;
        let g = SharedGateway(std::sync::Arc::new(Capture));
        let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"aW1hZ2U="}});
        g.run_with_images(
            steve_modules::Tier::Smart,
            "read",
            &[image],
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert!(current_images().is_none());
    }

    #[tokio::test]
    async fn shared_gateway_passes_exclude_model_and_clears_scope() {
        struct Capture;
        #[async_trait]
        impl ModelGateway for Capture {
            async fn call(&self, _: &str, _: Tier, _: Duration, _: &ThinkTools) -> Result<Printed> {
                assert_eq!(
                    current_excluded_model().as_deref(),
                    Some("claude-sonnet-5-5")
                );
                Ok(Printed {
                    model: "claude-haiku-5-5".into(),
                    ..Printed::default()
                })
            }
        }
        use steve_modules::Gateway;
        let g = SharedGateway(std::sync::Arc::new(Capture));
        let out = g
            .run_excluding(
                steve_modules::Tier::Fast,
                "check",
                Some("claude-sonnet-5-5"),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert_eq!(out.model, "claude-haiku-5-5");
        assert!(current_excluded_model().is_none());

        // SingleModelGateway also skips the excluded model on fixed tier lists.
        struct NoopOne;
        #[async_trait]
        impl OneModel for NoopOne {
            async fn once(
                &self,
                _: &OneCall<'_>,
                _: &str,
                _: Option<steve_types::ReasoningEffort>,
                _: Option<OnText<'_>>,
            ) -> Tried {
                unreachable!()
            }
        }
        let single = SingleModelGateway {
            one: NoopOne,
            fast: vec!["claude-sonnet-5-5".into(), "claude-haiku-5-5".into()],
            smart: vec![],
            models: None,
        };
        let picked = with_excluded_model(Some("claude-sonnet-5-5"), async {
            single.choice(Tier::Fast)
        })
        .await;
        assert_eq!(picked.models, vec!["claude-haiku-5-5"]);
    }

    #[test]
    fn parse_dispatch_choice_requires_explicit_bot_field_and_prompt_includes_team_node_limits() {
        assert_eq!(
            parse_dispatch_choice(r#"{"bot":"dev","why":"owns migrations"}"#),
            Some(DispatchChoice {
                bot: Some("dev".into()),
                why: Some("owns migrations".into()),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_dispatch_choice(
                r#"{"bot":"dev","node":"mini","node_tags":["macos","fast"],"why":"fit"}"#
            ),
            Some(DispatchChoice {
                bot: Some("dev".into()),
                node: Some("mini".into()),
                node_tags: vec!["macos".into(), "fast".into()],
                why: Some("fit".into()),
            })
        );
        assert_eq!(
            parse_dispatch_choice(r#"{"bot":null,"why":"all bots busy"}"#),
            Some(DispatchChoice {
                bot: None,
                why: Some("all bots busy".into()),
                ..Default::default()
            })
        );
        assert_eq!(
            parse_dispatch_choice(
                "Checked tools.\n```json\n{\"bot\":\"dev\",\"why\":\"fit\"}\n```"
            ),
            Some(DispatchChoice {
                bot: Some("dev".into()),
                why: Some("fit".into()),
                ..Default::default()
            })
        );
        for invalid in [
            "",
            "{}",
            r#"{"error":"rate limit"}"#,
            r#"{"bot":""}"#,
            r#"{"bot":"   "}"#,
            r#"{"bot":123}"#,
            r#"Some prose ending in {"foo":"bar"}"#,
        ] {
            assert_eq!(
                parse_dispatch_choice(invalid),
                None,
                "invalid dispatch output must not parse: {invalid}"
            );
        }

        let team = steve_store::bot_dispatch::Team {
            id: "team_1".into(),
            name: "Core".into(),
            members: vec![
                steve_store::bot_dispatch::Member {
                    bot: "dev".into(),
                    nodes: Some(vec!["local".into(), "node_b".into()]),
                },
                steve_store::bot_dispatch::Member {
                    bot: "blocked".into(),
                    nodes: Some(vec![]),
                },
                steve_store::bot_dispatch::Member {
                    bot: "review".into(),
                    nodes: None,
                },
            ],
        };
        let node_tags = vec!["macos".into(), "build".into()];
        let prompt = dispatch_prompt(&DispatchPromptInput {
            title: "Add index".into(),
            goal: "Add sqlite index".into(),
            tags: &[],
            project_id: None,
            project_name: None,
            project_nodes: &[],
            team: Some(&team),
            required_node: None,
            node_tags: &node_tags,
            required_specialties: &[],
            excluded_bots: &[],
        });
        assert!(prompt.contains("dev (nodes: local, node_b)"), "{prompt}");
        assert!(prompt.contains("blocked (nodes: none)"), "{prompt}");
        assert!(prompt.contains("review"), "{prompt}");
        assert!(prompt.contains("要求 Node 标签：macos、build"), "{prompt}");
    }

    #[test]
    fn parse_offer_and_dispatch_cut_over_to_canonical_fields_and_preserve_raw_tags() {
        let (_text, offers) = split_offers(
            r#"方案如下：
OFFER: [{"key":1,"title":"步一","goal":"A","node_tags":["Linux","BAD TAG","t1","t2","t3","t4","t5","t6","t7","t8"]},{"key":2,"title":"步二","goal":"B","deps":[1],"node_tag":"legacy_only","id":"legacy_id"}]"#,
        );
        assert_eq!(offers.len(), 2);
        assert_eq!(offers[0].key.as_deref(), Some("1"));
        // Preserves normalized valid tags and invalid/excess entries up to raw parse cap so offers_meta emits warnings.
        assert_eq!(offers[0].node_tags.len(), 10);
        assert_eq!(offers[0].node_tags[0], "linux");
        assert_eq!(offers[0].node_tags[1], "BAD TAG");
        assert_eq!(offers[1].key.as_deref(), Some("2"));
        assert_eq!(offers[1].deps, vec!["1"]);

        // Legacy `node_tag` and `id` fallbacks are not read.
        let (_t2, legacy_only) =
            split_offers(r#"OFFER: {"id":"old","title":"X","goal":"x","node_tag":"gpu"}"#);
        assert_eq!(legacy_only.len(), 1);
        assert_eq!(legacy_only[0].key, None);
        assert!(legacy_only[0].node_tags.is_empty());

        // parse_dispatch_choice honors canonical optional `node` / `node_tags` and ignores `node_tag`.
        let choice = parse_dispatch_choice(
            r#"{"bot":"dev","node":"node-a","node_tags":["GPU","fast"],"why":"load"}"#,
        )
        .unwrap();
        assert_eq!(choice.node.as_deref(), Some("node-a"));
        assert_eq!(choice.node_tags, vec!["GPU", "fast"]);

        let legacy_choice =
            parse_dispatch_choice(r#"{"bot":"dev","node_tag":"gpu","why":"legacy"}"#).unwrap();
        assert!(legacy_choice.node_tags.is_empty());
    }

    #[test]
    fn parse_dispatch_choice_tolerates_malformed_optional_fields_and_offers_of_preserves_overflow()
    {
        assert_eq!(
            parse_dispatch_choice(r#"{"bot":"review","node":"","node_tags":"gpu","why":99}"#),
            Some(DispatchChoice {
                bot: Some("review".into()),
                node: None,
                node_tags: vec![],
                why: None,
            })
        );
        assert_eq!(
            parse_dispatch_choice(
                r#"{"bot":"review","node":123,"node_tags":["gpu",42,"fast"],"why":""}"#
            ),
            Some(DispatchChoice {
                bot: Some("review".into()),
                node: None,
                node_tags: vec!["gpu".into(), "fast".into()],
                why: None,
            })
        );

        let many: Vec<Value> = (1..=14)
            .map(|i| json!({"key": format!("k{i}"), "title": format!("步{i}"), "goal": format!("G{i}")}))
            .collect();
        let raw_line = format!("OFFER: {}", Value::Array(many));
        let (_text, parsed) = split_offers(&raw_line);
        assert_eq!(
            parsed.len(),
            14,
            "split_offers must preserve overflow beyond 12 up to raw parse cap so offers_meta can warn"
        );
    }

    #[test]
    fn route_prompt_documents_new_fields_and_parse_route_preserves_bug_when_flag_omitted() {
        let mut c = ctx();
        c.tags.push(Tag {
            id: "tag_bug".into(),
            workspace_id: "default".into(),
            name: "bug".into(),
            cat: steve_store::kinds::KIND_CAT.into(),
            description: "Defect fix".into(),
            created_by: "steve".into(),
            created: 0,
        });
        c.active_offers = Some(ActiveOfferContext {
            message_id: "m_offer".into(),
            offers: vec![steve_types::ThreadOffer {
                id: "o1".into(),
                title: "排查故障".into(),
                goal: "排查故障".into(),
                project: None,
                tags: Vec::new(),
                bot: None,
                node: None,
                node_tags: Vec::new(),
                deps: Vec::new(),
                relations: Vec::new(),
                group: None,
                recommended: false,
                rationale: None,
                why: None,
                reason: None,
                rejected: None,
                warnings: Vec::new(),
                title_fallback: false,
                project_needed: true,
                explicit_no_project: false,
                project_candidates: vec![steve_types::OfferProjectCandidate {
                    id: "prj_a".into(),
                    name: "alpha".into(),
                }],
                state: steve_types::OfferState::Open,
                item: None,
                proposal_id: None,
                folded: None,
                round: None,
            }],
        });

        let prompt = route_prompt(&c, "alpha", &[], false);
        assert!(prompt.contains("Project flags: set \"explicit_no_project\": true"));
        assert!(prompt.contains("\"project_needed\": true"));
        assert!(prompt.contains("is_defect_fix: set to true ONLY"));
        assert!(prompt.contains("project_needed candidates=[prj_a:alpha]"));
        assert!(prompt.contains("Signals (always populate \"signals\" independently of \"kind\""));
        assert!(prompt.contains("- \"lookup\":"));
        assert!(prompt.contains("- \"change\":"));

        // Omitting `is_defect_fix` with high confidence MUST preserve `bug` tag.
        let omitted = parse_route(
            &c,
            "登录接口返回 500 崩溃了，修一下",
            r#"{"kind":"item","confidence":0.95,"signals":["change"],"title":"修复登录接口 500 崩溃","tags":["tag_bug"]}"#,
            false,
        )
        .unwrap();
        assert_eq!(omitted.tag_ids, vec!["tag_bug"]);

        // Explicit `is_defect_fix: true` preserves `bug`.
        let explicit_true = parse_route(
            &c,
            "登录接口返回 500 崩溃了，修一下",
            r#"{"kind":"item","confidence":0.95,"signals":["change"],"title":"修复登录接口 500 崩溃","is_defect_fix":true,"tags":["tag_bug"]}"#,
            false,
        )
        .unwrap();
        assert_eq!(explicit_true.tag_ids, vec!["tag_bug"]);

        // Explicit `is_defect_fix: false` strips `bug`.
        let explicit_false = parse_route(
            &c,
            "把主色改成墨黑",
            r#"{"kind":"item","confidence":0.95,"signals":["change"],"title":"调整主色为墨黑","is_defect_fix":false,"tags":["tag_bug"]}"#,
            false,
        )
        .unwrap();
        assert!(explicit_false.tag_ids.is_empty());

        // Low confidence still strips `bug` even if `is_defect_fix` is omitted.
        let low_conf = parse_route(
            &c,
            "看看登录",
            r#"{"kind":"item","confidence":0.6,"signals":["change"],"title":"排查登录问题","tags":["tag_bug"]}"#,
            false,
        )
        .unwrap();
        assert!(low_conf.tag_ids.is_empty());
    }

    #[test]
    fn name_item_prompt_truncates_long_user_input_to_named_limit() {
        let c = ctx();
        let long_text = "x".repeat(MAX_NAME_ITEM_INPUT_CHARS + 500);
        let prompt = name_item_prompt(&c, &long_text);
        let line = prompt
            .lines()
            .find(|l| l.starts_with("User message: "))
            .expect("User message line");
        let forwarded: String = serde_json::from_str(&line["User message: ".len()..]).unwrap();
        assert_eq!(js_len(&forwarded), MAX_NAME_ITEM_INPUT_CHARS + 1);
        assert!(forwarded.ends_with('…'));
    }

    #[test]
    fn describe_route_error_gives_actionable_owner_guidance_and_sanitizes_guests() {
        let too_old = RouteError::ModelCall(GatewayError::HarnessUnavailable(Box::new(
            HarnessUnavailable {
                harness: "claude-code".into(),
                node: "local".into(),
                reason: HarnessUnavailableReason::CliTooOld,
                detected_version: Some("2.1.326".into()),
                minimum_version: Some("2.1.328".into()),
            },
        )));
        let (code, zh) =
            steve_i18n::with(steve_i18n::ZH_CN, || describe_route_error(&too_old, false));
        assert_eq!(code, "route_harness_too_old");
        assert!(
            zh.contains("claude-code")
                && zh.contains("2.1.326")
                && zh.contains("2.1.328")
                && zh.contains("设备")
                && zh.contains("设置 → 模型"),
            "{zh}"
        );

        let (en_code, en) =
            steve_i18n::with(steve_i18n::EN, || describe_route_error(&too_old, false));
        assert_eq!(en_code, "route_harness_too_old");
        assert!(
            en.contains("claude-code")
                && en.contains("2.1.326")
                && en.contains("2.1.328")
                && en.contains("Devices")
                && en.contains("Settings → Models"),
            "{en}"
        );

        let (guest_code, guest_msg) =
            steve_i18n::with(steve_i18n::ZH_CN, || describe_route_error(&too_old, true));
        assert_eq!(guest_code, "route_failed");
        assert!(!guest_msg.contains("2.1.326") && !guest_msg.contains("claude-code"));

        let auth = RouteError::ModelCall(GatewayError::HarnessUnavailable(Box::new(
            HarnessUnavailable {
                harness: "codex".into(),
                node: "local".into(),
                reason: HarnessUnavailableReason::AuthRequired,
                detected_version: None,
                minimum_version: None,
            },
        )));
        let (auth_code, auth_msg) =
            steve_i18n::with(steve_i18n::EN, || describe_route_error(&auth, false));
        assert_eq!(auth_code, "route_harness_auth");
        assert!(
            auth_msg.contains("codex") && auth_msg.contains("Devices"),
            "{auth_msg}"
        );

        let timeout = RouteError::ModelCall(GatewayError::Timeout(TimeoutPhase::Execution));
        let (t_code, t_msg) =
            steve_i18n::with(steve_i18n::EN, || describe_route_error(&timeout, false));
        assert_eq!(t_code, "route_timeout");
        assert!(t_msg.contains("Settings → Models"), "{t_msg}");
    }

    #[test]
    fn route_and_name_item_prompts_forbid_tool_calls_keeping_prefixes() {
        let c = ctx();
        let rp = route_prompt(&c, "hi", &[], false);
        assert!(rp.starts_with("You are the router"));
        assert!(rp.contains("ALL tools disabled"));
        assert!(rp.contains("Do NOT invoke any tool"));

        let np = name_item_prompt(&c, "fix login");
        assert!(np.starts_with("You name a single"));
        assert!(np.contains("ALL tools disabled"));
        assert!(np.contains("Do NOT invoke any tool"));
    }

    #[test]
    fn describe_route_error_handles_needs_tools_and_sanitizes_guest() {
        let needs = RouteError::ModelCall(GatewayError::NeedsTools);
        let (zh_code, zh_msg) =
            steve_i18n::with(steve_i18n::ZH_CN, || describe_route_error(&needs, false));
        assert_eq!(zh_code, "route_needs_tools");
        assert!(
            zh_msg.contains("工具") && zh_msg.contains("设置 → 模型"),
            "{zh_msg}"
        );

        let (en_code, en_msg) =
            steve_i18n::with(steve_i18n::EN, || describe_route_error(&needs, false));
        assert_eq!(en_code, "route_needs_tools");
        assert!(
            en_msg.contains("tool") && en_msg.contains("Settings → Models"),
            "{en_msg}"
        );

        let (guest_code, guest_msg) =
            steve_i18n::with(steve_i18n::ZH_CN, || describe_route_error(&needs, true));
        assert_eq!(guest_code, "route_failed");
        assert_eq!(guest_msg, steve_i18n::t!("core.thread.route_failed_guest"));
    }

    #[tokio::test]
    async fn route_needs_tools_records_reason_and_harness_model_metrics() {
        use std::collections::BTreeMap;
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::{Arc, Mutex};
        use std::task::{Context, Poll};

        type CountMap = BTreeMap<(String, Vec<(String, String)>), u64>;
        struct CounterHandle(Arc<Mutex<CountMap>>, (String, Vec<(String, String)>));
        impl metrics::CounterFn for CounterHandle {
            fn increment(&self, value: u64) {
                *self.0.lock().unwrap().entry(self.1.clone()).or_default() += value;
            }
            fn absolute(&self, value: u64) {
                self.0.lock().unwrap().insert(self.1.clone(), value);
            }
        }
        #[derive(Default)]
        struct TestRecorder(Arc<Mutex<CountMap>>);
        impl TestRecorder {
            fn count(&self, name: &str, labels: &[(&str, &str)]) -> u64 {
                let mut sorted: Vec<(String, String)> = labels
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect();
                sorted.sort();
                self.0
                    .lock()
                    .unwrap()
                    .get(&(name.to_owned(), sorted))
                    .copied()
                    .unwrap_or(0)
            }
        }
        impl metrics::Recorder for TestRecorder {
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
                let mut labels: Vec<(String, String)> = key
                    .labels()
                    .map(|l| (l.key().to_owned(), l.value().to_owned()))
                    .collect();
                labels.sort();
                metrics::Counter::from_arc(Arc::new(CounterHandle(
                    self.0.clone(),
                    (key.name().to_owned(), labels),
                )))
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
        struct WithRecorder<F, R> {
            fut: Pin<Box<F>>,
            recorder: Arc<R>,
        }
        impl<F: Future, R: metrics::Recorder + Send + Sync> Future for WithRecorder<F, R> {
            type Output = F::Output;
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                let rec = self.recorder.clone();
                metrics::with_local_recorder(rec.as_ref(), || self.fut.as_mut().poll(cx))
            }
        }

        struct NeedsToolsGw;
        #[async_trait]
        impl ModelGateway for NeedsToolsGw {
            async fn call(&self, _: &str, _: Tier, _: Duration, _: &ThinkTools) -> Result<Printed> {
                Err(GatewayError::NeedsTools.into())
            }
            async fn attempt(
                &self,
                _: &str,
                _: Tier,
                _: Duration,
                _: &ThinkTools,
                _: Option<OnText<'_>>,
            ) -> Attempt {
                Attempt {
                    result: Err(GatewayError::NeedsTools.into()),
                    attempts: 1,
                    duration_ms: 5,
                    usage: vec![],
                    model: "gemini-flash".into(),
                    failures: vec!["gemini-flash: needs tools".into()],
                    harness: "antigravity".into(),
                }
            }
        }

        let rec = Arc::new(TestRecorder::default());
        let c = ctx();
        let err = WithRecorder {
            fut: Box::pin(route(&NeedsToolsGw, &c, "hi", &[], false)),
            recorder: rec.clone(),
        }
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            RouteError::ModelCall(GatewayError::NeedsTools)
        ));
        assert_eq!(
            rec.count("steve_router_failures_total", &[("reason", "needs_tools")]),
            1
        );
        assert_eq!(
            rec.count(
                "steve_router_tool_refused_total",
                &[("harness", "antigravity"), ("model", "gemini-flash")]
            ),
            1
        );
    }
}
