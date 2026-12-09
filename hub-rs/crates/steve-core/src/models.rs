//! Which harness and models Steve's own judgments use (设置 · 模型).
//!
//! Steve is a bot: every judgment (routing, chat answers, research, titles, extraction, disclosure,
//! drafts…) runs on the main Steve bot's harness and model, with its reasoning effort, as
//! set on its Bot page. A purpose may override the harness, ordered model list, and effort.
//! Overrides are stored per workspace in the settings table (`models.<purpose>`) and read
//! on every call, so a change takes effect without a restart.
//!
//! Every model call goes through [`Models::for_call`]: [`crate::SingleModelGateway`] asks it with the call's
//! [`crate::stats::CallTag`] (purpose and workspace). The agent-session default per harness
//! (`models.agent.<harness>`) is unchanged.
//!
//! Upgrade: values stored before Steve became a bot (`{"models": [...], "effort": ...}`, no harness) ran
//! on Claude Code, so they read as Claude Code overrides. [`Models::migrate`] adds once, per workspace,
//! explicit operator fast-list overrides of the cheap purposes. Discovered quick models are
//! suggestions only. Users choose a primary model plus an optional workspace lightweight model;
//! individual purpose overrides remain available as advanced configuration.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use steve_store::Store;
use steve_types::ReasoningEffort;

use crate::config::CoreConfig;
use crate::gateway::Tier;

/// One decision Steve makes with a model of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Purpose {
    /// The stats purpose (`usage_records.purpose`) and the setting's key suffix.
    pub key: &'static str,
    /// The tier its calls used before Steve became a bot; fast purposes get a recommended override.
    pub tier: Tier,
}

const fn p(key: &'static str, tier: Tier) -> Purpose {
    Purpose { key, tier }
}

/// Every purpose, in the order the settings list them.
pub const PURPOSES: [Purpose; 12] = [
    p("route", Tier::Fast),
    p("chat", Tier::Smart),
    p("research", Tier::Smart),
    p("dispatch", Tier::Smart),
    p("title", Tier::Fast),
    p("extract", Tier::Smart),
    p("disclosure", Tier::Fast),
    p("draft", Tier::Smart),
    p("flow", Tier::Fast),
    p("mail", Tier::Smart),
    p("compose", Tier::Smart),
    p("judge", Tier::Smart),
];

pub use crate::harnesses::{Harness, HarnessModel, HarnessSource};

/// The display name of a harness id as declared or built in (`claude-code` → `Claude Code`);
/// unknown ids as they are. [`Models::harness_name`] knows the adapters the Hub declares too.
pub fn harness_name(h: &str) -> String {
    steve_harness_spec::spec(h, None).name
}

/// The Chinese label of a canonical [`ReasoningEffort`] (used in model-facing config prompts).
pub fn effort_label(e: ReasoningEffort) -> &'static str {
    match e {
        ReasoningEffort::Default => "默认",
        ReasoningEffort::Low => "低",
        ReasoningEffort::Medium => "中",
        ReasoningEffort::High => "高",
        ReasoningEffort::Max => "最高",
    }
}

/// [`effort_label`] as the UI shows it, in the request's language.
pub fn effort_shown(e: ReasoningEffort) -> String {
    match e {
        ReasoningEffort::Default => steve_i18n::t!("core.effort.default"),
        ReasoningEffort::Low => steve_i18n::t!("core.effort.low"),
        ReasoningEffort::Medium => steve_i18n::t!("core.effort.medium"),
        ReasoningEffort::High => steve_i18n::t!("core.effort.high"),
        ReasoningEffort::Max => steve_i18n::t!("core.effort.max"),
    }
}

/// Steve's five canonical reasoning effort levels as `{key, label}` in the request's language.
pub fn canonical_efforts_shown() -> Vec<Value> {
    ReasoningEffort::ALL
        .into_iter()
        .map(|k| json!({"key": k.as_str(), "label": effort_shown(k)}))
        .collect()
}

/// A purpose's label as the UI shows it, in the request's language.
pub fn purpose_label(key: &str) -> String {
    match key {
        "route" => steve_i18n::t!("core.purpose.route.label"),
        "chat" => steve_i18n::t!("core.purpose.chat.label"),
        "research" => steve_i18n::t!("core.purpose.research.label"),
        "dispatch" => steve_i18n::t!("core.purpose.dispatch.label"),
        "title" => steve_i18n::t!("core.purpose.title.label"),
        "extract" => steve_i18n::t!("core.purpose.extract.label"),
        "disclosure" => steve_i18n::t!("core.purpose.disclosure.label"),
        "draft" => steve_i18n::t!("core.purpose.draft.label"),
        "flow" => steve_i18n::t!("core.purpose.flow.label"),
        "mail" => steve_i18n::t!("core.purpose.mail.label"),
        "compose" => steve_i18n::t!("core.purpose.compose.label"),
        "judge" => steve_i18n::t!("core.purpose.judge.label"),
        _ => key.to_string(),
    }
}

/// A purpose's description as the UI shows it, in the request's language.
pub fn purpose_desc(key: &str) -> String {
    match key {
        "route" => steve_i18n::t!("core.purpose.route.desc"),
        "chat" => steve_i18n::t!("core.purpose.chat.desc"),
        "research" => steve_i18n::t!("core.purpose.research.desc"),
        "dispatch" => steve_i18n::t!("core.purpose.dispatch.desc"),
        "title" => steve_i18n::t!("core.purpose.title.desc"),
        "extract" => steve_i18n::t!("core.purpose.extract.desc"),
        "disclosure" => steve_i18n::t!("core.purpose.disclosure.desc"),
        "draft" => steve_i18n::t!("core.purpose.draft.desc"),
        "flow" => steve_i18n::t!("core.purpose.flow.desc"),
        "mail" => steve_i18n::t!("core.purpose.mail.desc"),
        "compose" => steve_i18n::t!("core.purpose.compose.desc"),
        "judge" => steve_i18n::t!("core.purpose.judge.desc"),
        _ => String::new(),
    }
}

/// At most this many models in one fallback list.
pub const MAX_MODELS: usize = 5;

/// A `day` no usage record at or after `since` is filed before, whatever zone its workspace counts days
/// in (no zone is a day off UTC): bounds a query by `ts` so the `(workspace_id, day)` index serves it.
fn day_floor(since: i64) -> String {
    steve_stats::day(since - 86_400_000, steve_stats::tz(Some("UTC")))
}

/// The setting purpose a stats purpose is chosen by: `intent` (channel rules) is a kind of routing;
/// `digest` and `other` have no setting and follow Steve.
pub fn purpose_of(tag: &str) -> Option<&'static Purpose> {
    let k = match tag {
        "intent" => "route",
        k => k,
    };
    PURPOSES.iter().find(|p| p.key == k)
}

/// The settings key of a purpose's override.
pub fn key(purpose: &str) -> String {
    format!("models.{purpose}")
}

/// The settings key of a harness's agent default.
pub fn agent_key(harness: &str) -> String {
    format!("models.agent.{harness}")
}

/// Set once per workspace by [`Models::migrate`] (or an explicit selection): the environment's
/// model lists are not seeded again.
pub const SEEDED_KEY: &str = "models.seeded";

fn default_adapter() -> String {
    steve_harness_spec::DEFAULT_ADAPTER.0.into()
}

/// The harness to run on, the models to try in order (empty: the harness's own default) and the effort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub harness: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffort>,
}

impl Default for Choice {
    fn default() -> Self {
        Choice {
            harness: default_adapter(),
            models: vec![],
            effort: None,
        }
    }
}

impl Choice {
    /// A choice on the default adapter (tests, the gateway without a resolver).
    pub fn default_adapter(models: Vec<String>) -> Choice {
        Choice {
            models,
            ..Choice::default()
        }
    }

    /// `Claude Code · claude-haiku-5-5 → claude-sonnet-5-5`
    pub fn describe(&self) -> String {
        self.describe_with(&[])
    }

    pub fn describe_with(&self, harnesses: &[Harness]) -> String {
        let models = if self.models.is_empty() {
            "默认模型".to_string()
        } else {
            self.models.join(" → ")
        };
        format!(
            "{} · {models}",
            crate::harnesses::name_of(harnesses, &self.harness)
        )
    }

    /// [`Choice::describe`] as the UI shows it, in the request's language.
    pub fn describe_shown(&self) -> String {
        self.describe_shown_with(&[])
    }

    pub fn describe_shown_with(&self, harnesses: &[Harness]) -> String {
        let models = if self.models.is_empty() {
            steve_i18n::t!("core.models.default_model")
        } else {
            self.models.join(" → ")
        };
        format!(
            "{} · {models}",
            crate::harnesses::name_of(harnesses, &self.harness)
        )
    }
}

/// A human's explicit default choice; saving it never calls a model or probes a provider.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SteveSelection {
    pub harness: String,
    pub model: Option<String>,
    pub expected_revision: i64,
    /// Clear this workspace's purpose overrides so they also stop using an exhausted provider.
    pub follow_purposes: bool,
    /// Optional workspace-wide choice for frequent small judgments. None follows the main model.
    #[serde(default)]
    pub lightweight: Option<Choice>,
}

/// What the environment says (`STEVE_MODELS_*`, `STEVE_DEFAULT_MODEL_*`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Defaults {
    pub fast: Vec<String>,
    pub smart: Vec<String>,
    /// `STEVE_MODELS_RESEARCH` (no longer a default: research follows Steve; kept for the config view).
    pub research: Vec<String>,
    /// `STEVE_MODELS_CHECK`: the recommended disclosure override; empty: the fast list.
    pub check: Vec<String>,
    /// Agent sessions per harness (`STEVE_DEFAULT_MODEL_CLAUDE`).
    pub agent: BTreeMap<String, String>,
}

impl Defaults {
    pub fn of(c: &CoreConfig) -> Defaults {
        Defaults {
            fast: c.models_fast.clone(),
            smart: c.models_smart.clone(),
            research: c.models_research.clone(),
            check: c.models_check.clone(),
            agent: c
                .default_models
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    /// The models of `h` when nothing names one: Steve's smart list (`STEVE_MODELS_SMART`) where
    /// the adapter falls back down it, else none: the adapter's own default model.
    fn harness_list(&self, h: Option<&Harness>) -> Vec<String> {
        match h {
            Some(h) if h.model_fallback => self.smart.clone(),
            _ => vec![],
        }
    }
}

/// The main Steve bot as the runner of Steve's judgments.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Steve {
    pub bot_id: Option<String>,
    pub name: String,
    /// The bot's harness as set on its Bot page.
    pub harness: String,
    /// The bot's model as set (`None`: the harness default).
    pub model: Option<String>,
    /// The bot's reasoning effort as set.
    pub bot_effort: ReasoningEffort,
    /// What its judgments run on: its harness (judgments fail while that adapter is missing).
    pub runs_on: String,
    /// Model preferences (the Bot's model first). The gateway only dispatches the first.
    pub models: Vec<String>,
    /// Steve's canonical reasoning effort passed to the harness (the adapter maps or falls back).
    pub effort: ReasoningEffort,
    /// Why its judgments cannot run now, when they cannot (its adapter is missing).
    pub note: Option<String>,
    /// Where the first model comes from when the bot names none.
    pub model_note: Option<String>,
}

/// The resolver. Cheap to clone.
#[derive(Clone)]
pub struct Models {
    store: Store,
    defaults: Arc<Defaults>,
    /// Shared by every clone: the Hub sets it once it knows its adapters.
    harnesses: Arc<std::sync::RwLock<HarnessSource>>,
    bot_harnesses: Arc<std::sync::RwLock<Option<BotHarnessSource>>>,
}

/// Choices supported by each known target of a Bot, with unknown probes left unknown.
/// The Hub computes the intersection; another Node's larger offer must not certify a target.
pub type BotHarnessSource = Arc<dyn Fn(Option<&str>) -> Vec<Harness> + Send + Sync>;

/// A model id: what `--model` takes (`claude-opus-5-5`, `opus`, `us.anthropic.x-v1:0`, `x[1m]`, `@cf/meta/x`).
static MODEL_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9@][A-Za-z0-9._:/@+\[\]-]{0,255}$").expect("valid regex")
});

/// Is `m` something `--model` could take?
pub fn valid_model(m: &str) -> bool {
    MODEL_ID.is_match(m)
}

/// Check the selection a Bot write would leave behind, using the same ID contract as model
/// settings. A harness switch must also check the model/effort it would inherit. Other partial
/// writes only check the fields they name: an old selection must not prevent editing a role.
/// `None` is creation; explicit JSON null keeps the harness/workspace default, never the old value.
/// Only a successful probe is evidence of support (including an empty list). Declared fallbacks
/// and failed/unavailable probes are unknown: accept well-formed values without certifying them.
pub fn validate_bot_patch(
    current: Option<&Map<String, Value>>,
    patch: &Map<String, Value>,
    harnesses: &[Harness],
) -> Result<(), String> {
    let selection = ["harness", "model", "reasoning_effort", "fallback_surfaces"];
    if current.is_some() && !selection.iter().any(|k| patch.contains_key(*k)) {
        return Ok(());
    }
    let primary_changed = current.is_none()
        || ["harness", "model", "reasoning_effort"]
            .iter()
            .any(|k| patch.contains_key(*k));
    if primary_changed {
        let get = |key: &str| patch.get(key).or_else(|| current.and_then(|b| b.get(key)));
        let harness = get("harness")
            .and_then(Value::as_str)
            .unwrap_or(steve_harness_spec::DEFAULT_ADAPTER.0);
        let h = harnesses
            .iter()
            .find(|h| h.id == harness)
            .ok_or_else(|| steve_i18n::t!("core.models.invalid.no_harness", harness = harness))?;
        let switched =
            current.is_none_or(|b| b.get("harness").and_then(Value::as_str) != Some(harness));
        for key in ["model", "reasoning_effort"] {
            if !switched && !patch.contains_key(key) {
                continue;
            }
            let Some(value) = get(key).filter(|v| !v.is_null()) else {
                continue;
            };
            validate_surface_field(h, key, value)?;
        }
    }
    if let Some(raw) = patch.get("fallback_surfaces") {
        let arr = raw.as_array().ok_or_else(|| {
            steve_i18n::t!("core.bot.invalid_selection", field = "fallback_surfaces")
        })?;
        if arr.len() > 8 {
            return Err(steve_i18n::t!(
                "core.bot.invalid_selection",
                field = "fallback_surfaces"
            ));
        }
        for entry in arr {
            let obj = entry.as_object().ok_or_else(|| {
                steve_i18n::t!("core.bot.invalid_selection", field = "fallback_surfaces")
            })?;
            let rt_id = obj
                .get("harness")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    steve_i18n::t!("core.bot.invalid_selection", field = "fallback_surfaces")
                })?;
            let h = harnesses
                .iter()
                .find(|h| h.id == rt_id)
                .ok_or_else(|| steve_i18n::t!("core.models.invalid.no_harness", harness = rt_id))?;
            for key in ["model", "reasoning_effort"] {
                if let Some(value) = obj.get(key).filter(|v| !v.is_null()) {
                    validate_surface_field(h, key, value)?;
                }
            }
        }
    }
    Ok(())
}

fn validate_surface_field(h: &Harness, key: &str, value: &Value) -> Result<(), String> {
    if key == "reasoning_effort" {
        let Some(raw) = value.as_str() else {
            return Err(steve_i18n::t!("core.bot.invalid_selection", field = key));
        };
        if ReasoningEffort::parse(raw).is_none() {
            return Err(steve_i18n::t!("core.bot.invalid_selection", field = key));
        }
        return Ok(());
    }
    let Some(value) = value.as_str().filter(|v| valid_model(v)) else {
        return Err(steve_i18n::t!("core.bot.invalid_selection", field = key));
    };
    if h.ready != Some(true) {
        return Ok(());
    }
    let supported = h.models.iter().any(|m| m.id == value);
    if !supported {
        return Err(steve_i18n::t!(
            "core.bot.unsupported_selection",
            harness = h.name,
            field = key,
            value = value
        ));
    }
    Ok(())
}

/// Field names on a Bot that configure its execution surface/model and require instance admin
/// for the shared main Bot (`steve`).
pub const MAIN_BOT_MODEL_FIELDS: &[&str] =
    &["harness", "model", "reasoning_effort", "fallback_surfaces"];

/// Returns `true` when a serialized Bot object marks the shared main Bot (`steve`).
pub fn is_main_bot_obj(bot: &Map<String, Value>) -> bool {
    bot.get("main").and_then(Value::as_bool) == Some(true)
        || bot.get("main").and_then(Value::as_i64) == Some(1)
}

/// Returns `true` when a Bot patch/change payload touches any model or runtime field.
pub fn touches_main_bot_model(patch: &Map<String, Value>) -> bool {
    MAIN_BOT_MODEL_FIELDS
        .iter()
        .any(|field| patch.contains_key(*field))
}

/// Fail-closed check that `actor` holds instance-wide admin (`users.role = 'owner'`).
pub fn is_instance_admin(c: &mut impl steve_store::Read, actor: &str) -> steve_store::Result<bool> {
    steve_store::UserRows(c).is_hub_admin(actor)
}

/// Fail-closed check that `actor` is an owner of workspace `ws` (`workspace_members.role = 'owner'`).
pub fn is_workspace_owner(
    c: &mut impl steve_store::Read,
    ws: &str,
    actor: &str,
) -> steve_store::Result<bool> {
    steve_store::Members::new(c).is_owner(ws, actor)
}

/// Returns `true` when `map` touches any setting marked `editor = "workspace_owner"` in `schema`.
pub fn touches_workspace_owner_setting_in(
    schema: &steve_types::settings::WorkspaceSettingsSchema,
    map: &Map<String, Value>,
) -> bool {
    map.keys().any(|k| schema.requires_workspace_owner(k))
}

/// Returns `true` when `map` touches any setting marked `editor = "workspace_owner"` in the embedded settings schema.
pub fn touches_workspace_owner_setting(map: &Map<String, Value>) -> bool {
    touches_workspace_owner_setting_in(steve_types::settings::schema(), map)
}

/// Validates a bot's `perm_mode` against its target harness, and when switching harnesses without
/// specifying a new `perm_mode`, resets an incompatible carried-over mode to the target harness's
/// default. Returns `Err("perm_mode")` when an explicitly provided `perm_mode` is not offered.
pub fn reconcile_bot_perm_mode(
    current: Option<&Map<String, Value>>,
    patch: &mut Map<String, Value>,
    harnesses: &[Harness],
) -> Result<(), &'static str> {
    let cur_h = current
        .and_then(|b| b.get("harness"))
        .and_then(Value::as_str);
    let switched_to = patch
        .get("harness")
        .and_then(Value::as_str)
        .filter(|h| !h.is_empty() && cur_h != Some(*h))
        .map(str::to_string);
    let target_id = switched_to.as_deref().or(cur_h).unwrap_or_default();
    let Some(target) = harnesses.iter().find(|h| h.id == target_id) else {
        return Ok(());
    };
    if let Some(pm) = patch.get("perm_mode").and_then(Value::as_str) {
        if steve_node_api::PermissionMode::parse(pm).is_some_and(|m| !target.offers_bot_mode(m)) {
            return Err("perm_mode");
        }
    } else if switched_to.is_some()
        && let Some(cur_pm) = current
            .and_then(|b| b.get("perm_mode"))
            .and_then(Value::as_str)
        && steve_node_api::PermissionMode::parse(cur_pm).is_some_and(|m| !target.offers_bot_mode(m))
    {
        patch.insert("perm_mode".into(), json!(target.default_perm_mode()));
    }
    Ok(())
}

/// Validates `perm_mode` on bot creation (no prior bot state).
pub fn validate_bot_perm_mode(
    fields: &Map<String, Value>,
    harnesses: &[Harness],
) -> Result<(), &'static str> {
    let target_id = fields
        .get("harness")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(target) = harnesses.iter().find(|h| h.id == target_id)
        && let Some(pm) = fields.get("perm_mode").and_then(Value::as_str)
        && steve_node_api::PermissionMode::parse(pm).is_some_and(|m| !target.offers_bot_mode(m))
    {
        return Err("perm_mode");
    }
    Ok(())
}

impl Models {
    pub fn new(store: Store, defaults: Defaults) -> Models {
        Models {
            store,
            defaults: Arc::new(defaults),
            harnesses: Arc::new(std::sync::RwLock::new(crate::harnesses::builtin_source())),
            bot_harnesses: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// From now on (this resolver and its clones) over the Hub's adapters ([`crate::harnesses`]).
    pub fn set_harnesses(&self, harnesses: HarnessSource) {
        *self.harnesses.write().unwrap_or_else(|e| e.into_inner()) = harnesses;
    }

    pub fn set_bot_harnesses(&self, source: BotHarnessSource) {
        *self
            .bot_harnesses
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(source);
    }

    pub fn bot_harnesses(&self, bot: Option<&str>) -> Vec<Harness> {
        let source = self
            .bot_harnesses
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        source.map_or_else(|| self.harnesses(), |f| f(bot))
    }

    pub fn validate_bot_patch(
        &self,
        current: Option<&Map<String, Value>>,
        patch: &Map<String, Value>,
    ) -> Result<(), String> {
        let bot = current.and_then(|b| b.get("id")).and_then(Value::as_str);
        validate_bot_patch(current, patch, &self.bot_harnesses(bot))
    }

    /// The harness adapters Steve can run on now.
    pub fn harnesses(&self) -> Vec<Harness> {
        let source = self
            .harnesses
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        source()
    }

    /// Default `(harness_id, perm_mode)` for a new bot: Steve's harness when it is not proven
    /// unavailable, else the first ready harness, else the first not proven unavailable.
    pub fn default_bot(&self) -> (String, String) {
        let list = self.harnesses();
        let main = self.store.bots().main().ok().flatten().map(|b| b.harness);
        crate::harnesses::default_bot_choice(&list, main.as_deref())
    }

    /// Default `perm_mode` for a new bot on `harness`.
    pub fn default_perm_mode_for(&self, harness: &str) -> String {
        self.harness(harness)
            .map(|h| h.default_perm_mode().to_string())
            .unwrap_or_else(|| "default".into())
    }

    /// Adapter `id`, if the Hub has it.
    pub fn harness(&self, id: &str) -> Option<Harness> {
        self.harnesses().into_iter().find(|h| h.id == id)
    }

    /// The display name of adapter `id`.
    pub fn harness_name(&self, id: &str) -> String {
        crate::harnesses::name_of(&self.harnesses(), id)
    }

    pub fn defaults(&self) -> &Defaults {
        &self.defaults
    }

    /// The workspace a call with no workspace is for: the only one there is, else none.
    fn ws_of(&self, ws: &str) -> Option<String> {
        if !ws.is_empty() {
            return Some(ws.to_string());
        }
        match self.store.workspaces().ids() {
            Ok(ids) if ids.len() == 1 => ids.into_iter().next(),
            _ => None,
        }
    }

    /// The main bot and what its judgments run on.
    pub fn steve(&self) -> Steve {
        let bot = match self.store.bots().main() {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("models: main bot not read: {e}");
                None
            }
        };
        let (bot_id, name, harness, model, bot_effort) = match bot {
            Some(b) => (
                Some(b.id),
                b.name,
                b.harness,
                b.model.filter(|m| valid_model(m)),
                b.reasoning_effort,
            ),
            None => (
                None,
                "Steve".into(),
                default_adapter(),
                None,
                ReasoningEffort::Default,
            ),
        };
        // the bot's harness, whatever it is: a missing or unavailable adapter fails its judgments
        // (and says so) rather than moving them silently to another one
        let h = self.harness(&harness);
        let note = h.as_ref().is_none_or(|x| x.ready == Some(false)).then(|| {
            steve_i18n::t!(
                "core.models.note.harness_missing",
                harness = self.harness_name(&harness)
            )
        });
        let mut models: Vec<String> = model.iter().cloned().collect();
        // after the bot's model, Steve's lists where the adapter falls back down them (a 503 on
        // one model is common); otherwise the bot's model only, or the adapter's own default
        for m in self.defaults.harness_list(h.as_ref()) {
            if !models.contains(&m) && models.len() < MAX_MODELS {
                models.push(m);
            }
        }
        let effort = bot_effort;
        let model_note = match &model {
            Some(_) => None,
            None if models.is_empty() => Some(steve_i18n::t!("core.models.note.adapter_default")),
            None => Some(steve_i18n::t!("core.models.note.bot_default")),
        };
        Steve {
            bot_id,
            name,
            runs_on: harness.clone(),
            harness,
            model,
            bot_effort,
            models,
            effort,
            note,
            model_note,
        }
    }

    /// The override of `purpose`, if one is stored (a broken value counts as none).
    pub fn custom(&self, ws: &str, purpose: &str) -> Option<Choice> {
        let ws = self.ws_of(ws)?;
        let v: Option<Value> = match self.store.settings().get(&ws, &key(purpose), None) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("models: setting {purpose} not read: {e}");
                None
            }
        };
        let c: Choice = serde_json::from_value(v?).ok()?;
        let _h = self.harness(&c.harness)?;
        let c = Choice {
            models: c.models.into_iter().filter(|m| valid_model(m)).collect(),
            effort: c.effort.and_then(ReasoningEffort::non_default),
            harness: c.harness,
        };
        Some(c)
    }

    /// One explicit lightweight default shared by every fast purpose; individual overrides win.
    pub fn lightweight(&self, ws: &str) -> Option<Choice> {
        let ws = self.ws_of(ws)?;
        self.store
            .settings()
            .get(&ws, "models.lightweight", None)
            .ok()
            .flatten()
    }

    /// The recommended override of `purpose`, for the cheap high-volume purposes only (none for the
    /// others): the fast list on the default adapter where the environment names one, else the
    /// quick model Steve's own harness says it has ([`Harness::fast_model`]) - without either, a
    /// routing decision waits for the harness's strongest model.
    pub fn recommended(&self, purpose: &Purpose) -> Option<Choice> {
        if purpose.tier != Tier::Fast {
            return None;
        }
        let d = &self.defaults;
        let models = if purpose.key == "disclosure" && !d.check.is_empty() {
            d.check.clone()
        } else {
            d.fast.clone()
        };
        if !models.is_empty() {
            let def = default_adapter();
            let harness = if self.harness(&def).is_none_or(|x| x.ready == Some(false)) {
                self.steve().runs_on
            } else {
                def
            };
            return Some(Choice {
                harness,
                models,
                effort: None,
            });
        }
        if self.named() {
            return None;
        }
        let primary = self.harness(&self.steve().runs_on);
        if let Some(c) = primary
            .as_ref()
            .filter(|h| h.tools_off_enforced && h.offers_mode(steve_node_api::PermissionMode::Plan))
            .and_then(Self::fast_choice)
        {
            return Some(c);
        }
        if let Some(c) = self
            .harnesses()
            .into_iter()
            .filter(|h| {
                h.ready == Some(true)
                    && h.tools_off_enforced
                    && h.offers_mode(steve_node_api::PermissionMode::Plan)
            })
            .find_map(|h| Self::fast_choice(&h))
        {
            return Some(c);
        }
        primary
            .as_ref()
            .filter(|h| h.offers_mode(steve_node_api::PermissionMode::Plan))
            .and_then(Self::fast_choice)
    }

    fn fast_choice(h: &Harness) -> Option<Choice> {
        Some(Choice {
            models: vec![h.fast_model()?],
            harness: h.id.clone(),
            effort: None,
        })
    }

    /// The environment names the cheap purposes' models itself (`STEVE_MODELS_FAST`, `STEVE_MODELS_CHECK`).
    fn named(&self) -> bool {
        !self.defaults.fast.is_empty() || !self.defaults.check.is_empty()
    }

    /// `models::for_purpose`: what a call for `purpose` of workspace `ws` uses.
    pub fn for_purpose(&self, ws: &str, purpose: &str) -> Choice {
        self.for_call(ws, purpose, Tier::Smart)
    }

    /// What one call uses: the purpose's override, else Steve's harness, models and effort. An override
    /// with no models uses Steve's models when it is on Steve's harness, else that harness's defaults;
    /// with no effort, Steve's effort on Steve's harness. `_tier` is the call site's old tier (unused:
    /// Steve's model answers every call that is not overridden).
    pub fn for_call(&self, ws: &str, purpose: &str, _tier: Tier) -> Choice {
        let st = self.steve();
        self.resolve(ws, purpose, &st)
    }

    /// Like [`Models::for_call`], excluding `exclude_model` when another configured or offered
    /// model is available (used by the `disclosure` purpose so cross-model auditing does not run
    /// on the same model that drafted the reply).
    pub fn for_call_excluding(
        &self,
        ws: &str,
        purpose: &str,
        _tier: Tier,
        exclude_model: Option<&str>,
    ) -> Choice {
        let st = self.steve();
        let mut choice = self.resolve(ws, purpose, &st);
        let Some(excluded) = exclude_model.map(str::trim).filter(|m| !m.is_empty()) else {
            return choice;
        };
        let excluded_is_first = match choice.models.first() {
            Some(m) => m == excluded,
            None => {
                self.harness(&choice.harness)
                    .and_then(|h| h.default_model)
                    .as_deref()
                    == Some(excluded)
            }
        };
        if !excluded_is_first {
            choice.models.retain(|m| m != excluded);
            return choice;
        }
        choice.models.retain(|m| m != excluded);
        if !choice.models.is_empty() {
            return choice;
        }
        let without = |candidate: Option<Choice>| -> Option<Choice> {
            let mut c = candidate?;
            c.models.retain(|m| m != excluded);
            (!c.models.is_empty()).then_some(c)
        };
        if let Some(p) = purpose_of(purpose)
            && let Some(c) = without(self.recommended(p)).filter(|c| c.harness.eq(&choice.harness))
        {
            return c;
        }
        if let Some(c) = without(self.lightweight_effective(ws)) {
            return c;
        }
        if let Some(alt) = st.models.iter().find(|m| m.as_str() != excluded) {
            return Choice {
                harness: st.runs_on.clone(),
                models: vec![alt.clone()],
                effort: None,
            };
        }
        if let Some(h) = self.harness(&choice.harness) {
            if let Some(fast) = h.fast_model().filter(|m| m != excluded) {
                return Choice {
                    harness: h.id,
                    models: vec![fast],
                    effort: None,
                };
            }
            if let Some(alt) = h
                .models
                .iter()
                .map(|m| m.id.as_str())
                .find(|m| valid_model(m) && *m != excluded)
            {
                return Choice {
                    harness: h.id,
                    models: vec![alt.to_string()],
                    effort: None,
                };
            }
        }
        tracing::warn!(
            purpose,
            excluded,
            harness = %choice.harness,
            "no alternate model available for exclude_model; using configured choice"
        );
        self.resolve(ws, purpose, &st)
    }

    fn resolve(&self, ws: &str, purpose: &str, st: &Steve) -> Choice {
        if let Some(p) = purpose_of(purpose) {
            if let Some(c) = self.custom(ws, p.key) {
                let inherit_effort = p.tier != Tier::Fast || c.models.is_empty();
                return self.resolve_choice(Some(c), st, inherit_effort);
            }
            if p.key == "dispatch"
                && let Some(c) = self.custom(ws, "chat")
            {
                return self.resolve_choice(Some(c), st, true);
            }
            if p.tier == Tier::Fast
                && let Some(c) = self.lightweight_effective(ws)
            {
                return c;
            }
        }
        self.resolve_choice(None, st, true)
    }

    /// A role's empty model list means its own adapter default, even on the primary harness.
    /// It also has its own effort; a lightweight judgment does not inherit primary reasoning.
    fn lightweight_effective(&self, ws: &str) -> Option<Choice> {
        let mut c = self.lightweight(ws)?;
        if let Some(h) = self.harness(&c.harness) {
            if c.models.is_empty()
                && let Some(m) = h.default_model.clone().filter(|m| valid_model(m))
            {
                c.models.push(m);
            }
            c.effort = c.effort.and_then(ReasoningEffort::non_default);
        }
        Some(c)
    }

    fn resolve_choice(&self, choice: Option<Choice>, st: &Steve, inherit_effort: bool) -> Choice {
        match choice {
            Some(c) => {
                // the same adapter as Steve's (an id, not a name check)
                let same = c.harness.eq(&st.runs_on);
                Choice {
                    models: if !c.models.is_empty() {
                        c.models
                    } else if same {
                        st.models.clone()
                    } else {
                        self.defaults
                            .harness_list(self.harness(&c.harness).as_ref())
                    },
                    effort: c.effort.and_then(ReasoningEffort::non_default).or_else(|| {
                        (inherit_effort && same)
                            .then(|| st.effort.non_default())
                            .flatten()
                    }),
                    harness: c.harness,
                }
            }
            None => Choice {
                harness: st.runs_on.clone(),
                models: st.models.clone(),
                effort: st.effort.non_default(),
            },
        }
    }

    /// Seeds only an operator's explicit environment model lists, once per workspace. Discovery
    /// never chooses a provider or a lightweight model on the user's behalf. Existing overrides
    /// stay intact; the owner can replace them together when saving an explicit role allocation.
    pub fn migrate(&self, ws: &str) -> steve_store::Result<bool> {
        let s = self.store.settings();
        if s.get::<Option<Value>>(ws, SEEDED_KEY, None)?.is_some() {
            return Ok(false);
        }
        let mut values = Map::new();
        if self.named() {
            for p in &PURPOSES {
                let Some(r) = self.recommended(p) else {
                    continue;
                };
                let stored: Option<Value> = s.get(ws, &key(p.key), None)?;
                if !stored.is_some_and(|v| !v.is_null()) {
                    values.insert(key(p.key), serde_json::to_value(r)?);
                }
            }
        }
        let wrote = !values.is_empty();
        values.insert(SEEDED_KEY.into(), json!(true));
        self.write(ws, &values, "steve", "settings.models.migrate")?;
        Ok(wrote)
    }

    /// [`Models::migrate`] for every workspace (the Hub calls it when its harness list changes).
    pub fn migrate_all(&self) {
        let ids = match self.store.workspaces().ids() {
            Ok(ids) => ids,
            Err(e) => return tracing::warn!("models: workspaces not read: {e}"),
        };
        for ws in ids {
            match self.migrate(&ws) {
                Ok(true) => tracing::info!("models: operator overrides written for {ws}"),
                Ok(false) => {}
                Err(e) => tracing::warn!("models: operator overrides of {ws}: {e}"),
            }
        }
    }

    /// The model of a new agent session on `harness` for a bot that names none.
    pub fn agent_model(&self, ws: &str, harness: &str) -> Option<String> {
        let set = self.ws_of(ws).and_then(|ws| {
            self.store
                .settings()
                .get::<Option<String>>(&ws, &agent_key(harness), None)
                .ok()
                .flatten()
                .filter(|m| valid_model(m))
        });
        set.or_else(|| self.defaults.agent.get(harness).cloned())
    }

    /// Harnesses referenced by workspace model roles (including Steve's primary/lightweight roles).
    pub fn referenced_harnesses(&self, ws: &str) -> std::collections::BTreeSet<String> {
        let mut set = std::collections::BTreeSet::new();
        let st = self.steve();
        if !st.runs_on.is_empty() {
            set.insert(st.runs_on);
        }
        for p in &PURPOSES {
            if let Some(c) = self.custom(ws, p.key)
                && !c.harness.is_empty()
            {
                set.insert(c.harness);
            }
        }
        if let Some(c) = self.lightweight(ws)
            && !c.harness.is_empty()
        {
            set.insert(c.harness);
        }
        set
    }

    /// What each purpose ran on recently (gateway and research calls since `since`): per purpose the
    /// last call and the calls per harness and model, busiest first. `intent` counts as `route`.
    pub fn recent(&self, ws: &str, since: i64) -> BTreeMap<String, Value> {
        let day = day_floor(since);
        let rows = self
            .store
            .read(|r| steve_store::core_usage::recent_gateway_use(r, ws, &day, since))
            .unwrap_or_default();
        type Used = (String, String, i64, i64, i64);
        let mut by: BTreeMap<String, Vec<Used>> = BTreeMap::new();
        for steve_store::core_usage::RecentUse {
            purpose: p,
            harness: h,
            model: m,
            calls: n,
            at,
            failed,
        } in rows
        {
            let p = purpose_of(&p).map_or(p, |x| x.key.to_string());
            let list = by.entry(p).or_default();
            match list.iter_mut().find(|x| x.0 == h && x.1 == m) {
                Some(x) => {
                    x.2 += n;
                    x.3 = x.3.max(at);
                    x.4 += failed;
                }
                None => list.push((h, m, n, at, failed)),
            }
        }
        by.into_iter()
            .map(|(p, mut list)| {
                list.sort_by(|a, b| b.2.cmp(&a.2).then(b.3.cmp(&a.3)));
                let last = list.iter().max_by_key(|x| x.3).cloned();
                let v = json!({
                    "last": last.map(|(h, m, _, at, _)| json!({"harness": h, "model": m, "at": at})),
                    "used": list.iter().map(|(h, m, n, at, failed)| json!({"harness": h, "model": m, "calls": n, "failed": failed, "at": at})).collect::<Vec<_>>(),
                });
                (p, v)
            })
            .collect()
    }

    /// The models `harness` ran with since `since` (agent turns and Steve's own calls of workspace `ws`):
    /// per model the calls, the last success and the last failure. A passive check of which models
    /// currently answer: no model is asked anything.
    pub fn used(&self, ws: &str, harness: &str, since: i64) -> BTreeMap<String, Value> {
        let day = day_floor(since);
        self.store
            .read(|r| steve_store::core_usage::harness_model_use(r, ws, &day, harness, since))
            .unwrap_or_default()
            .into_iter()
            .map(|row| {
                (
                    row.model,
                    json!({"calls": row.calls, "ok_at": row.ok_at, "failed_at": row.failed_at}),
                )
            })
            .collect()
    }

    /// `GET /api/settings/models`: Steve's runtime, every purpose with its override, what it resolves
    /// to and what it ran on recently, the agent defaults, the harnesses and their efforts.
    pub fn view(&self, ws: &str) -> Value {
        let st = self.steve();
        let recent = self
            .ws_of(ws)
            .map(|w| self.recent(&w, steve_store::now() - 7 * 86_400_000))
            .unwrap_or_default();
        let purposes: Vec<Value> = PURPOSES
            .iter()
            .map(|p| {
                let custom = self.custom(ws, p.key);
                let effective = self.resolve(ws, p.key, &st);
                json!({
                    "key": p.key, "label": purpose_label(p.key), "desc": purpose_desc(p.key),
                    "value": custom,
                    "follows": custom.is_none(),
                    "role": if p.tier == Tier::Fast { "lightweight" } else { "primary" },
                    "source": if custom.is_some() {
                        "override"
                    } else if p.key == "dispatch" && self.custom(ws, "chat").is_some() {
                        "chat"
                    } else if p.tier == Tier::Fast && self.lightweight(ws).is_some() {
                        "lightweight"
                    } else {
                        "primary"
                    },
                    "effective": effective,
                    "recommended": self.recommended(p),
                    "recent": recent.get(p.key),
                })
            })
            .collect();
        let list = self.harnesses();
        let agents: Vec<Value> = list
            .iter()
            .map(|h| {
                let value = self.ws_of(ws).and_then(|w| {
                    self.store
                        .settings()
                        .get::<Option<String>>(&w, &agent_key(&h.id), None)
                        .ok()
                        .flatten()
                });
                json!({
                    "harness": h.id, "name": h.name, "models": h.model_ids(),
                    "default": self.defaults.agent.get(&h.id),
                    "value": value,
                })
            })
            .collect();
        let harnesses: Vec<Value> = list
            .iter()
            .map(|h| {
                json!({
                    "id": h.id, "name": h.name, "builtin": h.builtin, "ready": h.ready,
                    "modes": h.modes,
                    "tools_off_enforced": h.tools_off_enforced,
                    "judgments": h.offers_mode(steve_node_api::PermissionMode::Plan),
                    "efforts": canonical_efforts_shown(),
                    "effort_mode": h.effort_mode,
                    "effort_map": h.effort_map(None),
                    "default_model": h.default_model,
                    "default_models": self.defaults.harness_list(Some(h)),
                })
            })
            .collect();
        json!({
            "lightweight": self.lightweight(ws),
            "lightweight_effective": self.lightweight_effective(ws).unwrap_or_else(|| self.resolve_choice(None, &st, true)),
            "steve": st,
            "bot_revision": self.store.bots().main().ok().flatten().map(|b| b.revision),
            "purposes": purposes,
            "agents": agents,
            "harnesses": harnesses,
            "max": MAX_MODELS,
        })
    }

    /// The current stored value of every key `patch` touches (for undo and the audit's `before`).
    pub fn stored(&self, ws: &str, patch: &Map<String, Value>) -> Map<String, Value> {
        patch
            .keys()
            .map(|k| {
                let v: Option<Value> = self.store.settings().get(ws, k, None).ok().flatten();
                (k.clone(), v.unwrap_or(Value::Null))
            })
            .collect()
    }

    /// Switch Steve and (when requested) the current workspace's judgments together. Re-entrant
    /// repository calls share the transaction: readers and events never see a half-applied choice.
    /// Unknown quota is deliberately not treated as a successful provider health check.
    pub fn select_steve(
        &self,
        ws: &str,
        choice: &SteveSelection,
        actor: &str,
    ) -> crate::Result<Value> {
        use crate::CoreError;
        let invalid = || CoreError::Status(400, steve_i18n::t!("core.models.selection.invalid"));
        let target = self.harness(&choice.harness).ok_or_else(invalid)?;
        if target.ready == Some(false)
            || !target.offers_mode(steve_node_api::PermissionMode::Plan)
            || choice.model.as_deref().is_some_and(|m| !valid_model(m))
        {
            return Err(invalid());
        }
        if let Some(light) = &choice.lightweight {
            let h = self.harness(&light.harness).ok_or_else(invalid)?;
            if h.ready == Some(false) || !h.offers_mode(steve_node_api::PermissionMode::Plan) {
                return Err(invalid());
            }
            validate(&json!({"purposes": {"route": light}}), &self.harnesses())
                .map_err(|_| invalid())?;
        }
        self.store.write::<_, crate::CoreError>(|_w| {
            let bot = self.store.bots().main()?.ok_or_else(invalid)?;
            if !self.store.bots().in_workspace(&bot.id, ws)? {
                return Err(CoreError::Status(
                    403,
                    steve_i18n::t!("core.models.selection.forbidden"),
                ));
            }
            if bot.revision != choice.expected_revision {
                return Err(CoreError::Status(
                    409,
                    steve_i18n::t!("core.models.selection.changed"),
                ));
            }
            let patch = steve_store::BotPatch {
                harness: Some(choice.harness.clone()),
                model: Some(choice.model.clone()),
                // Canonical Steve reasoning effort is preserved across adapters; the adapter layer
                // maps it to the target harness/model or falls back to model default.
                reasoning_effort: Some(bot.reasoning_effort),
                ..Default::default()
            };
            self.store.bots().patch(&bot.id, &patch, actor)?;
            let mut values = Map::new();
            if choice.follow_purposes {
                for p in PURPOSES {
                    values.insert(key(p.key), Value::Null);
                }
                // A later discovery must not silently put the initial fast-model overrides back.
                values.insert(SEEDED_KEY.into(), json!(true));
            }
            values.insert("models.lightweight".into(), json!(choice.lightweight));
            values.insert(agent_key(&choice.harness), json!(choice.model));
            self.write(ws, &values, actor, "settings.models.select")?;
            Ok(self.view(ws))
        })
    }

    /// Validates `patch` ([`validate`]), stores it (a settings revision) and audits it. Returns the
    /// settings keys written.
    pub fn apply(
        &self,
        ws: &str,
        patch: &Value,
        actor: &str,
    ) -> std::result::Result<Map<String, Value>, String> {
        let values = validate(patch, &self.harnesses())?;
        self.write(ws, &values, actor, "settings.models")
            .map_err(|e| e.to_string())?;
        Ok(values)
    }

    /// Stores settings keys already validated, with a revision and an audit row (`before` and `after`).
    pub fn write(
        &self,
        ws: &str,
        values: &Map<String, Value>,
        actor: &str,
        action: &str,
    ) -> steve_store::Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        let before = self.stored(ws, values);
        self.store.settings().set(ws, values, actor)?;
        self.store.audit(
            actor,
            action,
            ws,
            &json!({"before": before, "after": values}),
            ws,
        )
    }

    /// Atomically verifies `actor` owns `ws` inside the same [`Store::write`] transaction that
    /// writes `values` and records the audit entry. Returns `Ok(false)` without mutating state
    /// when `actor` is not an owner of `ws`.
    pub fn write_if_workspace_owner(
        &self,
        ws: &str,
        values: &Map<String, Value>,
        actor: &str,
        action: &str,
    ) -> steve_store::Result<bool> {
        self.store.write(|w| {
            if !is_workspace_owner(w, ws, actor)? {
                return Ok(false);
            }
            self.write(ws, values, actor, action)?;
            Ok(true)
        })
    }
}

/// Checks a `PATCH /api/settings/models` body and turns it into settings keys:
/// `{"purposes": {"route": {"harness": "<adapter>", "models": [...], "effort": "high"} | null}, "agents": {"<adapter>": "id" | null}}`.
/// `null` (or an empty object) puts a purpose back on Steve. A missing harness means the default
/// adapter. A harness is one of `harnesses`, an effort one it takes.
pub fn validate(
    patch: &Value,
    harnesses: &[Harness],
) -> std::result::Result<Map<String, Value>, String> {
    let o = patch
        .as_object()
        .ok_or_else(|| steve_i18n::t!("core.models.invalid.not_object"))?;
    let mut out = Map::new();
    for k in o.keys() {
        if k != "purposes" && k != "agents" {
            return Err(steve_i18n::t!(
                "core.models.invalid.unknown_field",
                field = k
            ));
        }
    }
    if let Some(ps) = o.get("purposes") {
        let ps = ps
            .as_object()
            .ok_or_else(|| steve_i18n::t!("core.models.invalid.purposes_object"))?;
        for (k, v) in ps {
            let p = PURPOSES
                .iter()
                .find(|p| p.key == k)
                .ok_or_else(|| steve_i18n::t!("core.models.invalid.no_purpose", purpose = k))?;
            out.insert(key(p.key), choice_value(p, v, harnesses)?);
        }
    }
    if let Some(ags) = o.get("agents") {
        let ags = ags
            .as_object()
            .ok_or_else(|| steve_i18n::t!("core.models.invalid.agents_object"))?;
        for (h, v) in ags {
            if !harnesses.iter().any(|x| &x.id == h) {
                return Err(steve_i18n::t!(
                    "core.models.invalid.no_harness",
                    harness = h
                ));
            }
            let m = match v {
                Value::Null => Value::Null,
                Value::String(s) if s.trim().is_empty() => Value::Null,
                Value::String(s) if valid_model(s.trim()) => json!(s.trim()),
                _ => {
                    return Err(steve_i18n::t!(
                        "core.models.invalid.agent_model",
                        harness = h
                    ));
                }
            };
            out.insert(agent_key(h), m);
        }
    }
    if out.is_empty() {
        return Err(steve_i18n::t!("core.models.invalid.nothing"));
    }
    Ok(out)
}

fn choice_value(
    p: &Purpose,
    v: &Value,
    harnesses: &[Harness],
) -> std::result::Result<Value, String> {
    let o = match v {
        Value::Null => return Ok(Value::Null),
        Value::Object(o) => o,
        _ => {
            return Err(steve_i18n::t!(
                "core.models.invalid.choice",
                purpose = purpose_label(p.key)
            ));
        }
    };
    let mut models: Vec<String> = vec![];
    for (k, x) in o {
        match k.as_str() {
            "models" => {
                let a = x.as_array().ok_or_else(|| {
                    steve_i18n::t!(
                        "core.models.invalid.models_list",
                        purpose = purpose_label(p.key)
                    )
                })?;
                for m in a {
                    let m = m.as_str().map(str::trim).ok_or_else(|| {
                        steve_i18n::t!(
                            "core.models.invalid.model_text",
                            purpose = purpose_label(p.key)
                        )
                    })?;
                    if !valid_model(m) {
                        return Err(steve_i18n::t!(
                            "core.models.invalid.model_name",
                            purpose = purpose_label(p.key),
                            model = m
                        ));
                    }
                    if models.iter().any(|x| x == m) {
                        return Err(steve_i18n::t!(
                            "core.models.invalid.model_dup",
                            purpose = purpose_label(p.key),
                            model = m
                        ));
                    }
                    models.push(m.to_string());
                }
                if models.len() > MAX_MODELS {
                    return Err(steve_i18n::t!(
                        "core.models.invalid.too_many",
                        purpose = purpose_label(p.key),
                        max = MAX_MODELS
                    ));
                }
            }
            "effort" | "harness" => {}
            _ => {
                return Err(steve_i18n::t!(
                    "core.models.invalid.choice_field",
                    purpose = purpose_label(p.key),
                    field = k
                ));
            }
        }
    }
    let known = |h: &str| harnesses.iter().find(|x| x.id == h);
    let harness = match o.get("harness") {
        None | Some(Value::Null) => None,
        Some(Value::String(h)) if known(h).is_some() => Some(h.clone()),
        Some(_) => {
            return Err(steve_i18n::t!(
                "core.models.invalid.choice_harness",
                purpose = purpose_label(p.key)
            ));
        }
    };
    let h = harness.clone().unwrap_or_else(default_adapter);
    let effort = match o.get("effort") {
        None | Some(Value::Null) => None,
        Some(Value::String(e)) if e.trim().is_empty() => None,
        Some(Value::String(e)) => match ReasoningEffort::parse(e.trim()) {
            Some(ReasoningEffort::Default) => None,
            Some(explicit) => Some(explicit),
            None => {
                return Err(steve_i18n::t!(
                    "core.models.invalid.choice_effort",
                    purpose = purpose_label(p.key)
                ));
            }
        },
        Some(_) => {
            return Err(steve_i18n::t!(
                "core.models.invalid.choice_effort",
                purpose = purpose_label(p.key)
            ));
        }
    };
    if harness.is_none() && models.is_empty() && effort.is_none() {
        return Ok(Value::Null);
    }
    Ok(serde_json::to_value(Choice {
        harness: h,
        models,
        effort,
    })
    .unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_store::{BotPatch, NewBot, NewUsage};

    const CLAUDE_CODE: &str = "claude-code";
    const CODEX: &str = "codex";

    fn store(dir: &std::path::Path) -> Store {
        let s = Store::open(dir.join("steve.sqlite3"), steve_store::FnPublisher(|_| {})).unwrap();
        s.ensure_workspace().unwrap();
        s
    }

    /// The main bot as `orchestrator::seed` makes it, on `harness` with `model`.
    fn steve_bot(s: &Store, harness: &str, model: Option<&str>) {
        s.bots()
            .seed(
                "steve",
                true,
                &NewBot {
                    name: "Steve".into(),
                    harness: harness.into(),
                    model: model.map(String::from),
                    ..NewBot::default()
                },
                "default",
            )
            .unwrap();
    }

    fn patch_bot(s: &Store, p: BotPatch) {
        s.bots().patch("steve", &p, "me").unwrap();
    }

    fn defaults() -> Defaults {
        Defaults {
            fast: vec!["haiku".into(), "sonnet".into()],
            smart: vec!["sonnet".into(), "opus".into()],
            research: vec!["r1".into(), "r2".into()],
            check: vec![],
            agent: BTreeMap::from([("claude-code".into(), "opus".into())]),
        }
    }

    fn l(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn ch(h: &str, m: &[&str], e: Option<ReasoningEffort>) -> Choice {
        Choice {
            harness: h.into(),
            models: l(m),
            effort: e,
        }
    }

    #[test]
    fn everything_follows_the_steve_bot() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        let m = Models::new(s.clone(), defaults());
        // no main bot at all: Claude Code on the smart list
        assert_eq!(
            m.for_purpose("default", "chat"),
            ch(CLAUDE_CODE, &["sonnet", "opus"], None)
        );

        // a Claude Code Steve with no model: the smart list, for every purpose and any tier
        steve_bot(&s, CLAUDE_CODE, None);
        for p in [
            "route",
            "chat",
            "research",
            "title",
            "disclosure",
            "digest",
            "other",
            "intent",
        ] {
            assert_eq!(
                m.for_call("default", p, Tier::Fast),
                ch(CLAUDE_CODE, &["sonnet", "opus"], None),
                "{p}"
            );
        }
        // its model comes first, the smart list is the fallback; its effort is passed on
        patch_bot(
            &s,
            BotPatch {
                model: Some(Some("claude-opus-5-5".into())),
                reasoning_effort: Some(ReasoningEffort::High),
                ..BotPatch::default()
            },
        );
        assert_eq!(
            m.for_purpose("", "chat"),
            ch(
                CLAUDE_CODE,
                &["claude-opus-5-5", "sonnet", "opus"],
                Some(ReasoningEffort::High)
            )
        );
        // Codex Steve: its model, no fallback list; canonical Max maps on Codex at adapter layer
        patch_bot(
            &s,
            BotPatch {
                harness: Some(CODEX.into()),
                model: Some(Some("gpt-6-luna".into())),
                reasoning_effort: Some(ReasoningEffort::Max),
                ..BotPatch::default()
            },
        );
        assert_eq!(
            m.for_purpose("default", "route"),
            ch(CODEX, &["gpt-6-luna"], Some(ReasoningEffort::Max))
        );
        patch_bot(
            &s,
            BotPatch {
                model: Some(None),
                reasoning_effort: Some(ReasoningEffort::Max),
                ..BotPatch::default()
            },
        );
        // no model: the adapter's own default, shown as such
        assert_eq!(
            m.for_purpose("default", "chat"),
            ch(CODEX, &[], Some(ReasoningEffort::Max))
        );
        let st = m.steve();
        assert_eq!(
            (st.harness.as_str(), st.runs_on.as_str(), st.note),
            (CODEX, CODEX, None)
        );
        assert_eq!(st.model_note.as_deref(), Some("该 harness 自己的默认模型"));
        // a harness with no adapter here: still that harness (its judgments fail), said so; never
        // moved to another one
        patch_bot(
            &s,
            BotPatch {
                harness: Some("no-such-harness".into()),
                model: Some(Some("no-such-x".into())),
                ..BotPatch::default()
            },
        );
        let st = m.steve();
        assert_eq!(st.runs_on, "no-such-harness");
        assert!(
            st.note
                .as_deref()
                .is_some_and(|n| n.contains("no-such-harness"))
        );
        assert_eq!(
            m.for_purpose("default", "chat"),
            ch(
                "no-such-harness",
                &["no-such-x"],
                Some(ReasoningEffort::Max)
            )
        );
    }

    #[test]
    fn an_override_wins_with_its_harness_models_and_effort() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        steve_bot(&s, CLAUDE_CODE, Some("claude-sonnet-5-5"));
        let m = Models::new(s.clone(), defaults());
        m.apply(
            "default",
            &json!({"purposes": {
                "route": {"harness": "claude-code", "models": ["opus", "haiku"], "effort": "low"},
                "chat": {"harness": "codex", "models": ["gpt-6-sol"], "effort": "max"},
                "draft": {"harness": "codex"},
                "title": {"harness": "claude-code", "effort": "max"},
            }}),
            "me",
        )
        .unwrap();
        assert_eq!(
            m.for_call("default", "route", Tier::Fast),
            ch(CLAUDE_CODE, &["opus", "haiku"], Some(ReasoningEffort::Low))
        );
        // channel-rule intent is routing; a call with no workspace is for the only workspace
        assert_eq!(
            m.for_call("", "intent", Tier::Fast).models,
            l(&["opus", "haiku"])
        );
        assert_eq!(
            m.for_purpose("default", "chat"),
            ch(CODEX, &["gpt-6-sol"], Some(ReasoningEffort::Max))
        );
        // a harness alone: that harness's default model (not Steve's, which is another harness's)
        assert_eq!(m.for_purpose("default", "draft"), ch(CODEX, &[], None));
        // on Steve's harness with no models: Steve's models, the override's effort
        assert_eq!(
            m.for_purpose("default", "title"),
            ch(
                CLAUDE_CODE,
                &["claude-sonnet-5-5", "sonnet", "opus"],
                Some(ReasoningEffort::Max)
            )
        );
        // null goes back to following Steve
        m.apply("default", &json!({"purposes": {"route": null}}), "me")
            .unwrap();
        assert_eq!(
            m.for_purpose("default", "route"),
            ch(CLAUDE_CODE, &["claude-sonnet-5-5", "sonnet", "opus"], None)
        );
        // agent defaults are unchanged
        m.apply(
            "default",
            &json!({"agents": {"claude-code": "sonnet"}}),
            "me",
        )
        .unwrap();
        assert_eq!(
            m.agent_model("default", "claude-code").as_deref(),
            Some("sonnet")
        );
        m.apply("default", &json!({"agents": {"claude-code": ""}}), "me")
            .unwrap();
        assert_eq!(
            m.agent_model("default", "claude-code").as_deref(),
            Some("opus")
        );
        assert_eq!(m.agent_model("default", "codex"), None);
    }

    #[test]
    fn migration_keeps_the_cheap_purposes_on_the_fast_list_once() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        steve_bot(&s, CODEX, None);
        let mut df = defaults();
        df.check = l(&["check"]);
        let m = Models::new(s.clone(), df);
        // an override the user made before stays as it is
        s.settings()
            .set(
                "default",
                json!({"models.title": {"harness": "claude-code", "models": ["opus"]}})
                    .as_object()
                    .unwrap(),
                "me",
            )
            .unwrap();
        assert!(m.migrate("default").unwrap());
        assert_eq!(
            m.for_purpose("default", "route"),
            ch(CLAUDE_CODE, &["haiku", "sonnet"], None)
        );
        assert_eq!(
            m.for_purpose("default", "flow"),
            ch(CLAUDE_CODE, &["haiku", "sonnet"], None)
        );
        assert_eq!(
            m.for_purpose("default", "disclosure"),
            ch(CLAUDE_CODE, &["check"], None)
        );
        assert_eq!(
            m.for_purpose("default", "title"),
            ch(CLAUDE_CODE, &["opus"], None)
        );
        // the rest follows Steve (Codex here)
        for p in ["chat", "research", "extract", "draft", "mail", "compose"] {
            assert_eq!(m.for_purpose("default", p), ch(CODEX, &[], None), "{p}");
            assert!(m.custom("default", p).is_none());
        }
        // once: removing an override afterwards is respected
        m.apply("default", &json!({"purposes": {"route": null}}), "me")
            .unwrap();
        assert!(!m.migrate("default").unwrap());
        assert_eq!(m.for_purpose("default", "route").harness, CODEX);
        let v = m.view("default");
        let route = v["purposes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["key"] == "route")
            .unwrap();
        assert_eq!(route["follows"], json!(true));
        assert_eq!(
            route["recommended"],
            json!({"harness": "claude-code", "models": ["haiku", "sonnet"]})
        );
        assert_eq!(v["steve"]["runs_on"], json!("codex"));
    }

    /// The built-in adapters, `id` having answered a probe with `models`.
    fn probed(m: &Models, id: &'static str, models: &'static [&'static str]) {
        m.set_harnesses(Arc::new(move || {
            let mut list = crate::harnesses::builtin();
            for h in list.iter_mut().filter(|h| h.id == id) {
                h.ready = Some(true);
                h.models = models
                    .iter()
                    .map(|m| HarnessModel {
                        id: m.to_string(),
                        name: None,
                        description: None,
                        efforts: None,
                    })
                    .collect();
            }
            list
        }));
    }

    #[test]
    fn discovered_fast_models_are_recommendations_not_user_preferences() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        steve_bot(&s, CLAUDE_CODE, Some("opus"));
        let m = Models::new(s.clone(), Defaults::default());
        assert!(!m.migrate("default").unwrap());
        probed(&m, CLAUDE_CODE, &["opus", "claude-haiku-5-5"]);
        assert!(m.recommended(purpose_of("route").unwrap()).is_some());
        m.migrate_all();
        for p in PURPOSES {
            assert!(m.custom("default", p.key).is_none());
            assert_eq!(m.for_purpose("default", p.key).models, ["opus"]);
        }
        assert!(m.lightweight("default").is_none());
    }

    #[test]
    fn recent_usage_per_purpose() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        let m = Models::new(s.clone(), defaults());
        let add = |purpose: &str, harness: &str, model: &str, ok: bool, ts: i64| {
            s.stats()
                .usage_add(&NewUsage {
                    workspace_id: "default".into(),
                    ts,
                    day: steve_stats::day(ts, None),
                    source: "gateway".into(),
                    purpose: purpose.into(),
                    harness: harness.into(),
                    turn_id: None,
                    session_id: None,
                    item_id: None,
                    bot_id: None,
                    project_id: None,
                    node_id: None,
                    usage: steve_store::ModelUsage {
                        model: model.into(),
                        ..Default::default()
                    },
                    duration_ms: None,
                    ok,
                    attempts: 1,
                })
                .unwrap();
        };
        let now = steve_store::now();
        add("route", "claude-code", "claude-haiku-5-5", true, now - 5000);
        add(
            "intent",
            "claude-code",
            "claude-haiku-5-5",
            true,
            now - 4000,
        );
        add("route", "codex", "gpt-6-luna", false, now - 1000);
        add("chat", "claude-code", "old", true, now - 30 * 86_400_000);
        let r = m.recent("default", now - 7 * 86_400_000);
        assert_eq!(
            r["route"]["last"],
            json!({"harness": "codex", "model": "gpt-6-luna", "at": now - 1000})
        );
        assert_eq!(r["route"]["used"][0]["calls"], json!(2));
        assert_eq!(r["route"]["used"][0]["harness"], json!("claude-code"));
        assert_eq!(r["route"]["used"][1]["failed"], json!(1));
        assert!(!r.contains_key("chat"), "older than the window");
    }

    /// The day bound of the usage queries never cuts a record of the window, in any zone.
    #[test]
    fn the_day_floor_is_not_after_any_zone_s_day() {
        let since = steve_store::now();
        for z in ["Pacific/Kiritimati", "Etc/GMT+12", "Asia/Shanghai", "UTC"] {
            assert!(
                day_floor(since) <= steve_stats::day(since, steve_stats::tz(Some(z))),
                "{z}"
            );
        }
        assert!(day_floor(since) <= steve_stats::day(since, None));
    }

    #[test]
    fn validation() {
        let bad = [
            json!([]),
            json!({}),
            json!({"x": 1}),
            json!({"purposes": {"nope": null}}),
            json!({"purposes": {"route": "haiku"}}),
            json!({"purposes": {"route": {"models": "haiku"}}}),
            json!({"purposes": {"route": {"models": ["a b"]}}}),
            json!({"purposes": {"route": {"models": ["-x"]}}}),
            json!({"purposes": {"route": {"models": ["a", "a"]}}}),
            json!({"purposes": {"route": {"models": ["a", "b", "c", "d", "e", "f"]}}}),
            json!({"purposes": {"route": {"models": ["a"], "effort": "huge"}}}),
            json!({"purposes": {"route": {"models": ["a"], "tier": "fast"}}}),
            json!({"purposes": {"route": {"harness": "no-such-harness"}}}),
            // harness-native effort names are rejected — only Steve's five canonical levels are accepted
            json!({"purposes": {"route": {"harness": "claude-code", "effort": "ultra"}}}),
            json!({"purposes": {"route": {"harness": "codex", "effort": "ultra"}}}),
            json!({"purposes": {"route": {"harness": "claude-code", "effort": "xhigh"}}}),
            json!({"purposes": {"route": {"harness": "codex", "effort": "minimal"}}}),
            json!({"agents": {"no-such-harness": "x"}}),
            json!({"agents": {"codex": 3}}),
        ];
        let hs = crate::harnesses::builtin();
        for b in bad {
            assert!(validate(&b, &hs).is_err(), "{b}");
        }
        let ok = validate(
            &json!({"purposes": {
            "research": {"models": [" claude-opus-5-5[1m] ", "us.anthropic.claude-x-v1:0"], "effort": "high"},
            "chat": {"models": []},
            "route": {"harness": "codex", "effort": "max"},
        }, "agents": {"codex": "gpt-6-sol"}}),
            &hs,
        )
        .unwrap();
        assert_eq!(
            Value::Object(ok),
            json!({
                "models.research": {"harness": "claude-code", "models": ["claude-opus-5-5[1m]", "us.anthropic.claude-x-v1:0"], "effort": "high"},
                "models.chat": null,
                "models.route": {"harness": "codex", "models": [], "effort": "max"},
                "models.agent.codex": "gpt-6-sol",
            })
        );
    }

    #[test]
    fn changes_are_revisions_and_audited() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        let m = Models::new(s.clone(), defaults());
        m.apply(
            "default",
            &json!({"purposes": {"draft": {"models": ["opus"]}}}),
            "u1",
        )
        .unwrap();
        m.apply(
            "default",
            &json!({"purposes": {"draft": {"harness": "codex", "models": ["g"]}}}),
            "u1",
        )
        .unwrap();
        let (audits, revs) = steve_store::core_fixture::usage::model_audit(&s, "u1");
        assert_eq!(revs, 2);
        assert_eq!(audits.len(), 2);
        let last = &audits[1];
        assert_eq!(last["before"]["models.draft"]["models"], json!(["opus"]));
        assert_eq!(
            last["after"]["models.draft"],
            json!({"harness": "codex", "models": ["g"]})
        );
        let v = m.view("default");
        let y = v["purposes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["key"] == "draft")
            .unwrap();
        assert_eq!(y["value"]["models"], json!(["g"]));
        assert_eq!(y["effective"]["harness"], json!("codex"));
        assert_eq!(v["purposes"].as_array().unwrap().len(), PURPOSES.len());
        assert_eq!(v["harnesses"][1]["efforts"][0]["key"], json!("default"));
        assert_eq!(v["harnesses"][1]["efforts"][1]["key"], json!("low"));
    }

    #[test]
    fn for_call_excluding_avoids_drafting_model_for_disclosure() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        steve_bot(&s, CLAUDE_CODE, Some("claude-sonnet-5-5"));
        let m = Models::new(s.clone(), Defaults::default());
        probed(&m, CLAUDE_CODE, &["claude-sonnet-5-5", "claude-haiku-5-5"]);
        m.apply(
            "default",
            &json!({"purposes": {"disclosure": {"models": ["claude-sonnet-5-5", "claude-haiku-5-5"]}}}),
            "u1",
        )
        .unwrap();

        let excluded = m.for_call_excluding(
            "default",
            "disclosure",
            Tier::Fast,
            Some("claude-sonnet-5-5"),
        );
        assert_eq!(excluded.models, vec!["claude-haiku-5-5"]);

        // Single-model override matching the excluded model falls back to another harness candidate.
        m.apply(
            "default",
            &json!({"purposes": {"disclosure": {"models": ["claude-sonnet-5-5"]}}}),
            "u1",
        )
        .unwrap();
        let alt = m.for_call_excluding(
            "default",
            "disclosure",
            Tier::Fast,
            Some("claude-sonnet-5-5"),
        );
        assert_eq!(alt.models, vec!["claude-haiku-5-5"]);
    }

    #[test]
    fn fast_custom_model_override_does_not_inherit_steve_reasoning_effort() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        steve_bot(&s, CLAUDE_CODE, Some("claude-opus-5-5"));
        patch_bot(
            &s,
            BotPatch {
                reasoning_effort: Some(ReasoningEffort::High),
                ..BotPatch::default()
            },
        );
        let m = Models::new(s.clone(), Defaults::default());
        probed(&m, CLAUDE_CODE, &["claude-opus-5-5", "claude-haiku-5-5"]);

        m.apply(
            "default",
            &json!({"purposes": {"disclosure": {"models": ["claude-haiku-5-5"]}}}),
            "u1",
        )
        .unwrap();
        assert_eq!(
            m.for_purpose("default", "disclosure"),
            ch(CLAUDE_CODE, &["claude-haiku-5-5"], None)
        );
        assert_eq!(
            m.for_call_excluding("default", "disclosure", Tier::Fast, Some("claude-opus-5-5")),
            ch(CLAUDE_CODE, &["claude-haiku-5-5"], None)
        );

        m.apply(
            "default",
            &json!({"purposes": {"disclosure": {"models": ["claude-haiku-5-5"], "effort": "low"}}}),
            "u1",
        )
        .unwrap();
        assert_eq!(
            m.for_purpose("default", "disclosure"),
            ch(
                CLAUDE_CODE,
                &["claude-haiku-5-5"],
                Some(ReasoningEffort::Low)
            )
        );

        m.apply(
            "default",
            &json!({"purposes": {"disclosure": {"models": []}, "draft": {"models": ["claude-opus-5-5"]}}}),
            "u1",
        )
        .unwrap();
        assert_eq!(
            m.for_purpose("default", "disclosure"),
            ch(
                CLAUDE_CODE,
                &["claude-opus-5-5"],
                Some(ReasoningEffort::High)
            )
        );
        assert_eq!(
            m.for_purpose("default", "draft"),
            ch(
                CLAUDE_CODE,
                &["claude-opus-5-5"],
                Some(ReasoningEffort::High)
            )
        );
    }

    #[test]
    fn write_if_workspace_owner_guards_and_writes_in_one_tx() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        s.write::<_, steve_store::StoreError>(|w| {
            steve_store::UserRows(w).insert(
                "usr_member_models",
                "default",
                "sub_member_models",
                "Member",
                "member",
                1,
            )?;
            steve_store::Members::new(w).add("default", "usr_member_models", "member", 1)?;
            steve_store::UserRows(w).insert(
                "usr_owner_models",
                "default",
                "sub_owner_models",
                "Owner",
                "member",
                2,
            )?;
            steve_store::Members::new(w).add("default", "usr_owner_models", "owner", 2)?;
            Ok(())
        })
        .unwrap();
        let m = Models::new(s.clone(), Defaults::default());
        probed(&m, CLAUDE_CODE, &["claude-opus-5-5", "claude-haiku-5-5"]);
        let values = validate(
            &json!({"purposes": {"route": {"harness": CLAUDE_CODE, "models": ["claude-haiku-5-5"]}}}),
            &m.harnesses(),
        )
        .unwrap();

        assert!(
            !m.write_if_workspace_owner("default", &values, "usr_member_models", "settings.models")
                .unwrap()
        );
        assert_eq!(
            s.settings()
                .get("default", "models.route", Value::Null)
                .unwrap(),
            Value::Null
        );
        assert!(
            m.write_if_workspace_owner("default", &values, "usr_owner_models", "settings.models")
                .unwrap()
        );
        assert_eq!(
            s.settings()
                .get("default", "models.route", Value::Null)
                .unwrap(),
            json!({"harness": CLAUDE_CODE, "models": ["claude-haiku-5-5"]})
        );
    }

    #[test]
    fn touches_workspace_owner_setting_reads_schema_editor_without_allowlist() {
        let mut schema = steve_types::settings::schema().clone();
        schema.items.push(steve_types::settings::SettingSpec {
            key: "customGuard".into(),
            label: "Custom guard".into(),
            values: vec!["off".into(), "on".into()],
            def: "off".into(),
            live: true,
            scope: steve_types::settings::SettingScope::Workspace,
            editor: steve_types::settings::SettingEditor::WorkspaceOwner,
            labels: None,
        });
        let custom_patch: Map<String, Value> =
            serde_json::from_value(json!({ "customGuard": "on" })).unwrap();
        let member_patch: Map<String, Value> =
            serde_json::from_value(json!({ "archDays": "7" })).unwrap();
        assert!(touches_workspace_owner_setting_in(&schema, &custom_patch));
        assert!(!touches_workspace_owner_setting(&custom_patch));
        assert!(!touches_workspace_owner_setting_in(&schema, &member_patch));
    }

    #[test]
    fn recommended_route_prefers_ready_tools_off_enforced_harness_and_exposes_flag() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        steve_bot(&s, "antigravity", Some("gemini-pro"));
        let m = Models::new(s, Defaults::default());
        m.set_harnesses(Arc::new(|| {
            let mut list = crate::harnesses::builtin();
            for h in &mut list {
                match h.id.as_str() {
                    "antigravity" => {
                        h.ready = Some(true);
                        h.models = ["gemini-pro", "gemini-flash"]
                            .into_iter()
                            .map(|id| HarnessModel {
                                id: id.into(),
                                name: None,
                                description: None,
                                efforts: None,
                            })
                            .collect();
                    }
                    CLAUDE_CODE => {
                        h.ready = Some(true);
                        h.models = ["claude-opus-5-5", "claude-haiku-5-5"]
                            .into_iter()
                            .map(|id| HarnessModel {
                                id: id.into(),
                                name: None,
                                description: None,
                                efforts: None,
                            })
                            .collect();
                    }
                    _ => {}
                }
            }
            list
        }));

        let rec = m
            .recommended(purpose_of("route").unwrap())
            .expect("route recommendation");
        assert_eq!(rec.harness, CLAUDE_CODE);
        assert_eq!(rec.models, vec!["claude-haiku-5-5"]);

        let view = m.view("default");
        let harnesses = view["harnesses"].as_array().unwrap();
        let claude = harnesses.iter().find(|h| h["id"] == CLAUDE_CODE).unwrap();
        let agy = harnesses.iter().find(|h| h["id"] == "antigravity").unwrap();
        assert_eq!(claude["tools_off_enforced"], json!(true));
        assert_eq!(agy["tools_off_enforced"], json!(false));
    }

    #[test]
    fn for_call_excluding_never_crosses_to_unconfigured_recommended_harness() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        steve_bot(&s, "antigravity", Some("gemini-pro"));
        let m = Models::new(s, Defaults::default());
        m.set_harnesses(Arc::new(|| {
            let mut list = crate::harnesses::builtin();
            for h in &mut list {
                match h.id.as_str() {
                    "antigravity" => {
                        h.ready = Some(true);
                        h.modes = Some(vec![steve_node_api::PermissionMode::Plan]);
                        h.models = ["gemini-pro", "gemini-flash"]
                            .into_iter()
                            .map(|id| HarnessModel {
                                id: id.into(),
                                name: None,
                                description: None,
                                efforts: None,
                            })
                            .collect();
                    }
                    CLAUDE_CODE => {
                        h.ready = Some(true);
                        h.modes = Some(vec![steve_node_api::PermissionMode::Plan]);
                        h.models = ["claude-opus-5-5", "claude-haiku-5-5"]
                            .into_iter()
                            .map(|id| HarnessModel {
                                id: id.into(),
                                name: None,
                                description: None,
                                efforts: None,
                            })
                            .collect();
                    }
                    _ => {}
                }
            }
            list
        }));

        // UI recommendation still points to ready tools_off_enforced claude-code with Plan mode.
        assert_eq!(
            m.recommended(purpose_of("route").unwrap()).unwrap().harness,
            CLAUDE_CODE
        );

        // Runtime disclosure exclusion stays on antigravity instead of silently crossing providers.
        let disc = m.for_call_excluding("default", "disclosure", Tier::Fast, Some("gemini-pro"));
        assert_eq!(disc.harness, "antigravity");
        assert_eq!(disc.models, vec!["gemini-flash"]);

        // Single-model pinned route retry stays on antigravity (picks antigravity alternate or retains pinned).
        m.apply(
            "default",
            &json!({"purposes": {"route": {"harness": "antigravity", "models": ["gemini-pro"]}}}),
            "u1",
        )
        .unwrap();
        let route_alt = m.for_call_excluding("default", "route", Tier::Fast, Some("gemini-pro"));
        assert_eq!(route_alt.harness, "antigravity");
        assert_eq!(route_alt.models, vec!["gemini-flash"]);

        // Even when antigravity has no alternate model at all, do not fail over to unconfigured claude-code.
        m.set_harnesses(Arc::new(|| {
            let mut list = crate::harnesses::builtin();
            for h in &mut list {
                match h.id.as_str() {
                    "antigravity" => {
                        h.ready = Some(true);
                        h.modes = Some(vec![steve_node_api::PermissionMode::Plan]);
                        h.models = vec![HarnessModel {
                            id: "gemini-pro".into(),
                            name: None,
                            description: None,
                            efforts: None,
                        }];
                    }
                    CLAUDE_CODE => {
                        h.ready = Some(true);
                        h.modes = Some(vec![steve_node_api::PermissionMode::Plan]);
                        h.models = vec![HarnessModel {
                            id: "claude-haiku-5-5".into(),
                            name: None,
                            description: None,
                            efforts: None,
                        }];
                    }
                    _ => {}
                }
            }
            list
        }));
        let route_single = m.for_call_excluding("default", "route", Tier::Fast, Some("gemini-pro"));
        assert_eq!(route_single.harness, "antigravity");
        assert_eq!(route_single.models, vec!["gemini-pro"]);
        let disc_single =
            m.for_call_excluding("default", "disclosure", Tier::Fast, Some("gemini-pro"));
        assert_eq!(disc_single.harness, "antigravity");
        assert_eq!(disc_single.models, vec!["gemini-pro"]);
    }

    #[test]
    fn recommended_skips_tools_off_enforced_harness_without_plan_mode() {
        let d = tempfile::tempdir().unwrap();
        let s = store(d.path());
        steve_bot(&s, "antigravity", Some("gemini-pro"));
        let m = Models::new(s, Defaults::default());
        m.set_harnesses(Arc::new(|| {
            let mut list = crate::harnesses::builtin();
            for h in &mut list {
                match h.id.as_str() {
                    "antigravity" => {
                        h.ready = Some(true);
                        h.modes = Some(vec![steve_node_api::PermissionMode::Plan]);
                        h.models = ["gemini-pro", "gemini-flash"]
                            .into_iter()
                            .map(|id| HarnessModel {
                                id: id.into(),
                                name: None,
                                description: None,
                                efforts: None,
                            })
                            .collect();
                    }
                    CLAUDE_CODE => {
                        h.ready = Some(true);
                        h.modes = Some(vec![steve_node_api::PermissionMode::FullAccess]);
                        h.models = vec![HarnessModel {
                            id: "claude-haiku-5-5".into(),
                            name: None,
                            description: None,
                            efforts: None,
                        }];
                    }
                    _ => {}
                }
            }
            list
        }));

        let rec = m
            .recommended(purpose_of("route").unwrap())
            .expect("falls back to primary harness offering Plan");
        assert_eq!(rec.harness, "antigravity");
        assert_eq!(rec.models, vec!["gemini-flash"]);
    }
}
