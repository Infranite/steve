//! Deterministic validation, bounded model rewrite loop, template fallback, and Prometheus
//! telemetry for model-generated owner decision cards.

use std::time::Duration;

use serde::Deserialize;
use steve_types::{
    CARD_BODY_PARAGRAPH_MAX_CHARS, CARD_IMPACT_MAX_CHARS, CARD_MAX_OPTIONS, CARD_MIN_OPTIONS_MODEL,
    CARD_OPTION_EFFECT_MAX_CHARS, CARD_OPTION_EFFECT_MIN_CHARS, CARD_OPTION_LABEL_MAX_CHARS,
    CARD_OPTION_LABEL_MIN_CHARS, CARD_REWRITE_MAX_ATTEMPTS, CARD_TITLE_MAX_CHARS, CardOption,
    CardSource, CardTerm, DecisionCard, TemplateCardInput, ValidationProfile, build_template_card,
    format_violations_for_rewrite, validate_card,
};

use crate::{Gateway, Tier, gateway};

/// Timeout for one fast-tier rewrite turn when a model-generated decision card fails validation.
pub const CARD_REWRITE_TIMEOUT: Duration = Duration::from_secs(20);

const PROMPT_RULES: &str = "\
请严格按以下主人决策卡片写作规范输出 JSON（不要写一整段话）：\n\
1. `title`（必填，单行）：一句话问主人要定什么，不超过 22 个中文字符（约 44 个半角字符），确保手机 390px 宽一行显示完（例：`把「修偶发测试」存成通用技能？`）。\n\
2. `impact`（必填，单行）：一句话说明选了会怎样，不超过 60 个中文字符（例：`同意后，以后修偶发测试的 Bot 都按这 4 步做`）。\n\
3. `body`（可选，Markdown）：只放做决定需要的事实和步骤，使用无序列表 `- `、编号步骤 `1. `、加粗关键词 `**...**`；单个自然段/条目不超过 160 字；不贴大段原话。\n\
4. `options`（必填，2~5 个对象 `{\"id\":\"...\",\"label\":\"...\",\"effect\":\"...\",\"recommended\":bool}`）：禁止把 `label` 写成 `yes`/`no`/`ok`/`是`/`否` 等裸词（若调用方指定了固定 `id` 如 `yes`/`no`，`id` 必须原样保留，不要改写 `id`）；`label` 必须说清动作（2~20 字），`effect` 必须写清后果（4~60 字），最多 1 个设 `recommended: true`。\n\
5. `terms`（数组 `{\"term\":\"...\",\"plain\":\"...\"}`）：首次出现的内部名词（如 `SKILL.md`、`AGENTS.md`、`worktree`、`harness`、`MCP`、`ACP`、`PAT`）必须在 `terms` 用一句大白话解释清楚。\n\
只输出一个 JSON 对象，不要包含额外解释文字。";

/// Shared prompt instructions embedding the owner decision card writing contract.
pub fn card_writing_prompt_rules() -> &'static str {
    PROMPT_RULES
}

/// Optional option shape accepted from model JSON outputs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DraftOption {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub effect: String,
    #[serde(default)]
    pub recommended: bool,
}

/// Plain-language glossary term shape accepted from model JSON outputs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DraftTerm {
    #[serde(default)]
    pub term: String,
    #[serde(default)]
    pub plain: String,
}

/// JSON card object deserialized from model outputs before deterministic [`validate_card`] checks.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DecisionCardDraft {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub impact: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub options: Option<Vec<DraftOption>>,
    #[serde(default)]
    pub terms: Vec<DraftTerm>,
    #[serde(default)]
    pub allow_free_text: Option<bool>,
}

/// Outcome returned by [`author_or_fallback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardAuthorOutcome {
    pub card: DecisionCard,
    pub rewrite_attempts: usize,
    pub fallback_used: bool,
    pub outcome_code: &'static str,
}

/// Input to [`author_or_fallback`].
pub struct CardAuthorInput<'a> {
    /// Bounded producer label for metrics (e.g. `"knowledge_proposal"`, `"mcp_ask"`).
    pub producer: &'static str,
    /// Workspace id used to tag fast-tier rewrite gateway calls.
    pub workspace_id: &'a str,
    /// Context passed into model rewrite prompts when initial validation fails.
    pub context_hint: &'a str,
    /// Hub-verified clickable origin links attached to the card (never forged by the model).
    pub sources: Vec<CardSource>,
    /// Optional first-try candidate parsed from a primary model response; if `None`, generation begins via rewrite.
    pub initial_draft: Option<DecisionCard>,
    /// Deterministic structured fallback used when initial + rewrite attempts still violate the spec.
    pub fallback: TemplateCardInput,
    /// When true, option IDs must match `fallback.options` as an exact set (no renamed, missing, or extra IDs).
    pub lock_option_ids: bool,
}

fn extract_json_slice(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    (end >= start).then(|| &raw[start..=end])
}

/// Parses a model's JSON text into an unvalidated [`DecisionCard`] so deterministic checks can report exact violations.
pub fn parse_card_json(
    raw: &str,
    sources: &[CardSource],
    default_option_ids: &[String],
    allow_free_text_default: bool,
) -> Result<DecisionCard, &'static str> {
    let slice = extract_json_slice(raw).ok_or("missing_json")?;
    let draft: DecisionCardDraft = serde_json::from_str(slice).map_err(|_| "invalid_json")?;
    let options = match draft.options {
        Some(opts) => opts
            .into_iter()
            .enumerate()
            .map(|(idx, opt)| {
                let id = match opt
                    .id
                    .map(|explicit| explicit.trim().to_owned())
                    .filter(|explicit| !explicit.is_empty())
                {
                    Some(explicit) => explicit,
                    None => default_option_ids
                        .get(idx)
                        .cloned()
                        .unwrap_or_else(|| format!("opt_{idx}")),
                };
                CardOption {
                    id,
                    label: opt.label,
                    effect: opt.effect,
                    recommended: opt.recommended,
                }
            })
            .collect(),
        None => Vec::new(),
    };
    let terms = draft
        .terms
        .into_iter()
        .map(|t| CardTerm {
            term: t.term,
            plain: t.plain,
        })
        .collect();
    Ok(DecisionCard {
        title: draft.title,
        impact: draft.impact,
        body: draft.body,
        sources: sources.to_vec(),
        options,
        terms,
        allow_free_text: draft.allow_free_text.unwrap_or(allow_free_text_default),
        fallback_used: false,
    })
}

fn record_violation_metrics(producer: &'static str, reason: &'static str) {
    metrics::counter!(
        "steve_decision_card_validation_failures_total",
        "producer" => producer,
        "reason" => reason
    )
    .increment(1);
}

fn has_exact_option_ids(options: &[CardOption], required_ids: &[String]) -> bool {
    options.len() == required_ids.len()
        && required_ids
            .iter()
            .all(|req| options.iter().any(|opt| opt.id == *req))
}

fn validate_authored_card(
    producer: &'static str,
    card: &DecisionCard,
    required_option_ids: Option<&[String]>,
) -> Result<(), String> {
    let mut feedback = String::new();
    let mut failed = false;
    if let Err(violations) = validate_card(card, ValidationProfile::ModelGenerated) {
        failed = true;
        for v in &violations {
            record_violation_metrics(producer, v.code());
        }
        feedback = format_violations_for_rewrite(&violations);
    }
    if let Some(required) = required_option_ids
        && !has_exact_option_ids(&card.options, required)
    {
        failed = true;
        record_violation_metrics(producer, "invalid_option_ids");
        let actual: Vec<&str> = card.options.iter().map(|o| o.id.as_str()).collect();
        let line = format!(
            "[invalid_option_ids] options must contain exact ids {:?} (got {:?}); keep fixed ids verbatim and write concrete action labels in `label`",
            required, actual
        );
        if feedback.is_empty() {
            feedback = format!("1. {line}");
        } else {
            let next_idx = feedback.lines().count() + 1;
            feedback.push_str(&format!("\n{next_idx}. {line}"));
        }
    }
    if failed { Err(feedback) } else { Ok(()) }
}

fn build_rewrite_prompt(
    context_hint: &str,
    previous_json: &str,
    error_feedback: &str,
    fallback: &TemplateCardInput,
) -> String {
    let default_opts: Vec<String> = fallback
        .options
        .iter()
        .map(|o| format!("id=`{}` (参考标签 `{}`)", o.id, o.label))
        .collect();
    format!(
        "你刚才生成的主人决策卡片未通过确定性规范校验，请立即重写成合法 JSON。\n\
         规范硬约束：\n\
         - title <= {CARD_TITLE_MAX_CHARS} 中文字（单行问句）\n\
         - impact <= {CARD_IMPACT_MAX_CHARS} 中文字（单行后果说明）\n\
         - body 用简洁 Markdown 列表/步骤/加粗（每段 <= {CARD_BODY_PARAGRAPH_MAX_CHARS} 字）\n\
         - options 数量 {CARD_MIN_OPTIONS_MODEL}..={CARD_MAX_OPTIONS}，label {CARD_OPTION_LABEL_MIN_CHARS}..={CARD_OPTION_LABEL_MAX_CHARS} 字（禁止 yes/no/ok/是/否），effect {CARD_OPTION_EFFECT_MIN_CHARS}..={CARD_OPTION_EFFECT_MAX_CHARS} 字，保留原有 option id：{}\n\
         - 内部名词用 terms 数组大白话解释（如 SKILL.md、AGENTS.md、worktree、MCP、ACP、PAT）\n\n\
         本次校验失败原因：\n{error_feedback}\n\n\
         业务背景：\n{context_hint}\n\n\
         上一版草稿：\n{previous_json}\n\n\
         请只输出修正后的 JSON：{{\"title\":\"...\",\"impact\":\"...\",\"body\":\"...\",\"options\":[{{\"id\":\"...\",\"label\":\"...\",\"effect\":\"...\",\"recommended\":true}}],\"terms\":[{{\"term\":\"...\",\"plain\":\"...\"}}]}}",
        default_opts.join("、"),
    )
}

/// Validates an initial model card and, on violation, asks the fast tier to rewrite up to
/// [`CARD_REWRITE_MAX_ATTEMPTS`] times before falling back to [`build_template_card`].
pub async fn author_or_fallback(
    gateway: &dyn Gateway,
    input: CardAuthorInput<'_>,
) -> CardAuthorOutcome {
    let default_option_ids: Vec<String> = input
        .fallback
        .options
        .iter()
        .map(|o| o.id.clone())
        .collect();
    let allow_free_text = input.fallback.allow_free_text;
    let sources = if input.sources.is_empty() {
        input.fallback.sources.clone()
    } else {
        input.sources
    };

    let required_option_ids = input
        .lock_option_ids
        .then_some(default_option_ids.as_slice());

    let (mut previous_json, mut pending_feedback) = match input.initial_draft {
        Some(mut card) => {
            if card.sources.is_empty() {
                card.sources = sources.clone();
            }
            match validate_authored_card(input.producer, &card, required_option_ids) {
                Ok(()) => {
                    metrics::counter!(
                        "steve_decision_card_authoring_total",
                        "producer" => input.producer,
                        "outcome" => "valid"
                    )
                    .increment(1);
                    return CardAuthorOutcome {
                        card,
                        rewrite_attempts: 0,
                        fallback_used: false,
                        outcome_code: "valid",
                    };
                }
                Err(feedback) => {
                    let json = serde_json::to_string(&card).unwrap_or_default();
                    (json, feedback)
                }
            }
        }
        None => (
            serde_json::to_string(&build_template_card(&input.fallback)).unwrap_or_default(),
            "1. [empty_card] initial structured card was missing; generate all required fields"
                .to_owned(),
        ),
    };

    for attempt in 1..=CARD_REWRITE_MAX_ATTEMPTS {
        let attempt_label: &'static str = match attempt {
            1 => "1",
            2 => "2",
            _ => "other",
        };
        metrics::counter!(
            "steve_decision_card_rewrites_total",
            "producer" => input.producer,
            "attempt" => attempt_label
        )
        .increment(1);

        let prompt = build_rewrite_prompt(
            input.context_hint,
            &previous_json,
            &pending_feedback,
            &input.fallback,
        );
        let reply = gateway::tagged(
            "draft",
            input.workspace_id,
            gateway.run(Tier::Fast, &prompt, CARD_REWRITE_TIMEOUT),
        )
        .await;

        match reply {
            Ok(out) => {
                match parse_card_json(&out.text, &sources, &default_option_ids, allow_free_text) {
                    Ok(card) => {
                        match validate_authored_card(input.producer, &card, required_option_ids) {
                            Ok(()) => {
                                metrics::counter!(
                                    "steve_decision_card_authoring_total",
                                    "producer" => input.producer,
                                    "outcome" => "rewritten"
                                )
                                .increment(1);
                                return CardAuthorOutcome {
                                    card,
                                    rewrite_attempts: attempt,
                                    fallback_used: false,
                                    outcome_code: "rewritten",
                                };
                            }
                            Err(feedback) => {
                                previous_json = out.text;
                                pending_feedback = feedback;
                            }
                        }
                    }
                    Err(parse_err) => {
                        record_violation_metrics(input.producer, parse_err);
                        previous_json = out.text;
                        pending_feedback = format!(
                            "1. [{parse_err}] output must be a single valid JSON object matching the schema"
                        );
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    producer = input.producer,
                    attempt,
                    "card rewrite gateway call failed: {err}"
                );
                record_violation_metrics(input.producer, "gateway_error");
                pending_feedback = format!("1. [gateway_error] previous call failed: {err}");
            }
        }
    }

    let mut fallback = input.fallback;
    fallback.sources = sources;
    fallback.fallback_used = true;
    let card = build_template_card(&fallback);
    metrics::counter!(
        "steve_decision_card_authoring_total",
        "producer" => input.producer,
        "outcome" => "template_fallback"
    )
    .increment(1);
    CardAuthorOutcome {
        card,
        rewrite_attempts: CARD_REWRITE_MAX_ATTEMPTS,
        fallback_used: true,
        outcome_code: "template_fallback",
    }
}

#[cfg(test)]
mod tests {
    use steve_types::{CardSourceKind, CardTerm};

    use super::*;
    use crate::testkit::FakeGateway;

    fn sample_fallback() -> TemplateCardInput {
        TemplateCardInput {
            title: "把「修偶发测试」存成通用技能？".into(),
            impact: "同意后，以后修偶发测试的 Bot 都按这 4 步做".into(),
            body: "- **为什么保留**：确定性信号替代盲目重试\n1. 先复现偶发超时\n2. 改用条件等待"
                .into(),
            sources: vec![CardSource {
                kind: CardSourceKind::Item,
                label: "ST-260 交付时".into(),
                href: Some("#/items/ST-260".into()),
            }],
            options: vec![
                CardOption {
                    id: "yes".into(),
                    label: "存成技能".into(),
                    effect: "写入 SKILL.md，以后助手都能按此步骤排查".into(),
                    recommended: true,
                },
                CardOption {
                    id: "no".into(),
                    label: "不用".into(),
                    effect: "放弃这条建议，不改动通用技能手册".into(),
                    recommended: false,
                },
            ],
            terms: vec![CardTerm {
                term: "SKILL.md".into(),
                plain: "跨项目通用技能手册：记住后以后同类任务会直接复用".into(),
            }],
            allow_free_text: false,
            fallback_used: false,
        }
    }

    #[tokio::test]
    async fn returns_immediately_when_initial_card_is_valid() {
        let gw = FakeGateway::new();
        let valid = build_template_card(&sample_fallback());
        let outcome = author_or_fallback(
            gw.as_ref(),
            CardAuthorInput {
                producer: "knowledge_proposal",
                workspace_id: "default",
                context_hint: "test",
                sources: vec![],
                initial_draft: Some(valid.clone()),
                fallback: sample_fallback(),
                lock_option_ids: true,
            },
        )
        .await;
        assert_eq!(outcome.rewrite_attempts, 0);
        assert!(!outcome.fallback_used);
        assert_eq!(outcome.outcome_code, "valid");
        assert!(gw.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rewrites_once_when_initial_card_fails_validation() {
        let gw = FakeGateway::new();
        gw.reply(
            r#"{
              "title": "把「修偶发测试」存成通用技能？",
              "impact": "同意后，以后修偶发测试的 Bot 都按这 3 步做",
              "body": "- **结论**：在 SKILL.md 记下复现和条件等待步骤\n1. 用并发脚本复现\n2. 改用条件等待",
              "options": [
                {"id": "yes", "label": "存成技能", "effect": "写入通用技能，后续项目直接复用", "recommended": true},
                {"id": "no", "label": "不用", "effect": "放弃建议，不写通用技能", "recommended": false}
              ],
              "terms": [
                {"term": "SKILL.md", "plain": "跨项目通用技能手册：以后同类任务都会先参考这里"}
              ]
            }"#,
        );
        let invalid = DecisionCard {
            title:
                "这是一条超长超长超长超长超长超长超长超长超长超长超长超长超长的 SKILL.md 建议标题？"
                    .into(),
            impact: "".into(),
            body: "一大坨没有换行的文字描述。".repeat(25) + " 涉及 SKILL.md。",
            sources: vec![],
            options: vec![
                CardOption {
                    id: "yes".into(),
                    label: "yes".into(),
                    effect: "".into(),
                    recommended: true,
                },
                CardOption {
                    id: "no".into(),
                    label: "no".into(),
                    effect: "".into(),
                    recommended: false,
                },
            ],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        };
        let outcome = author_or_fallback(
            gw.as_ref(),
            CardAuthorInput {
                producer: "knowledge_proposal",
                workspace_id: "default",
                context_hint: "SKILL.md proposal",
                sources: vec![CardSource {
                    kind: CardSourceKind::Item,
                    label: "ST-260".into(),
                    href: Some("#/items/ST-260".into()),
                }],
                initial_draft: Some(invalid),
                fallback: sample_fallback(),
                lock_option_ids: true,
            },
        )
        .await;
        assert_eq!(outcome.rewrite_attempts, 1);
        assert!(!outcome.fallback_used);
        assert_eq!(outcome.outcome_code, "rewritten");
        let calls = gw.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, Tier::Fast);
        assert!(calls[0].1.contains("title_too_long"));
        assert!(calls[0].1.contains("empty_impact"));
        assert!(calls[0].1.contains("bare_option_label"));
        assert!(calls[0].1.contains("unexplained_term"));
        assert_eq!(
            validate_card(&outcome.card, ValidationProfile::ModelGenerated),
            Ok(())
        );
    }

    #[tokio::test]
    async fn falls_back_to_template_after_exhausting_rewrite_attempts() {
        let gw = FakeGateway::new();
        for _ in 0..CARD_REWRITE_MAX_ATTEMPTS {
            gw.reply(r#"{"title":"还是不行的一整坨长长长长长长长长长长长长长长长长标题","impact":"","body":"连续段落。","options":[{"id":"yes","label":"yes","effect":""}]}"#);
        }
        let invalid = DecisionCard {
            title: "".into(),
            impact: "".into(),
            body: "纯段落说明，未拆分，提到了 SKILL.md。".into(),
            sources: vec![],
            options: vec![CardOption {
                id: "yes".into(),
                label: "ok".into(),
                effect: "".into(),
                recommended: false,
            }],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        };
        let outcome = author_or_fallback(
            gw.as_ref(),
            CardAuthorInput {
                producer: "knowledge_proposal",
                workspace_id: "default",
                context_hint: "SKILL.md",
                sources: vec![],
                initial_draft: Some(invalid),
                fallback: sample_fallback(),
                lock_option_ids: true,
            },
        )
        .await;
        assert_eq!(outcome.rewrite_attempts, CARD_REWRITE_MAX_ATTEMPTS);
        assert!(outcome.fallback_used);
        assert_eq!(outcome.outcome_code, "template_fallback");
        assert_eq!(gw.calls.lock().unwrap().len(), CARD_REWRITE_MAX_ATTEMPTS);
        assert!(outcome.card.fallback_used);
        assert!(outcome.card.terms.iter().any(|t| t.term == "SKILL.md"));
        assert_eq!(
            validate_card(&outcome.card, ValidationProfile::SystemBuilt),
            Ok(())
        );
    }

    #[tokio::test]
    async fn falls_back_when_locked_option_ids_drift() {
        let gw = FakeGateway::new();
        for _ in 0..CARD_REWRITE_MAX_ATTEMPTS {
            gw.reply(
                r#"{
                  "title": "把「修偶发测试」存成通用技能？",
                  "impact": "同意后，以后修偶发测试的 Bot 都按这 3 步做",
                  "body": "- **结论**：写入 SKILL.md 方便复用",
                  "options": [
                    {"id": "save_skill", "label": "存成技能", "effect": "写入通用技能，后续项目直接复用", "recommended": true},
                    {"id": "skip", "label": "不用", "effect": "放弃建议，不写通用技能", "recommended": false}
                  ],
                  "terms": [
                    {"term": "SKILL.md", "plain": "跨项目通用技能手册：以后同类任务都会先参考这里"}
                  ]
                }"#,
            );
        }
        let mut drifted = build_template_card(&sample_fallback());
        drifted.options[0].id = "save_skill".into();
        drifted.options[1].id = "skip".into();
        let outcome = author_or_fallback(
            gw.as_ref(),
            CardAuthorInput {
                producer: "knowledge_proposal",
                workspace_id: "default",
                context_hint: "SKILL.md",
                sources: vec![],
                initial_draft: Some(drifted),
                fallback: sample_fallback(),
                lock_option_ids: true,
            },
        )
        .await;
        assert!(outcome.fallback_used);
        let calls = gw.calls.lock().unwrap();
        assert!(calls[0].1.contains("invalid_option_ids"));
        let ids: Vec<&str> = outcome.card.options.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, vec!["yes", "no"]);
    }
}
