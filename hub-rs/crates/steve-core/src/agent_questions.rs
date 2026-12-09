//! Structured card builders for session questions (`steve_ask`) and approvals (`steve_request_approval`).

use steve_types::{
    CARD_IMPACT_MAX_CHARS, CardOption, CardSource, CardSourceKind, CardTerm, DecisionCard,
    TemplateCardInput, build_template_card, clip_display_chars, is_bare_option_label,
};

fn session_sources(item_id: Option<&str>, session_id: Option<&str>) -> Vec<CardSource> {
    let mut sources = Vec::new();
    if let Some(id) = item_id.map(str::trim).filter(|s| !s.is_empty()) {
        sources.push(CardSource {
            kind: CardSourceKind::Item,
            label: format!("事项 {id}"),
            href: Some(format!("#/items/{id}")),
        });
    }
    if let Some(id) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
        sources.push(CardSource {
            kind: CardSourceKind::Session,
            label: "执行会话".into(),
            href: Some(format!("#/sessions/{id}")),
        });
    }
    sources
}

/// Builds a specification-compliant question card from concise structured parameters (`tool_ask`).
pub fn build_ask_card(
    question: &str,
    options: &[String],
    recommended: Option<&str>,
    why: Option<&str>,
    item_id: Option<&str>,
    session_id: Option<&str>,
) -> DecisionCard {
    let impact = why
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| clip_display_chars(s, CARD_IMPACT_MAX_CHARS))
        .unwrap_or_else(|| "回答后，助手会按你的选择立即继续推进当前任务".into());
    let mut body_parts = Vec::new();
    let trimmed_q = question.trim();
    if !trimmed_q.is_empty()
        && steve_types::display_chars(trimmed_q) > steve_types::CARD_TITLE_MAX_CHARS
    {
        body_parts.push(format!("- **完整问题**：{trimmed_q}"));
    }
    if let Some(rec) = recommended.map(str::trim).filter(|s| !s.is_empty()) {
        let mut line = format!("- **助手建议**：**{rec}**");
        if let Some(w) = why.map(str::trim).filter(|s| !s.is_empty()) {
            line.push_str(&format!("（{w}）"));
        }
        body_parts.push(line);
    }
    let rec_trimmed = recommended.map(str::trim).filter(|s| !s.is_empty());
    let card_options: Vec<CardOption> = if options.is_empty() {
        vec![CardOption {
            id: "reply".into(),
            label: "补充说明并继续".into(),
            effect: "把你的要求发给助手并恢复当前任务".into(),
            recommended: false,
        }]
    } else {
        options
            .iter()
            .enumerate()
            .map(|(idx, raw)| {
                let label = if raw.trim().is_empty() || is_bare_option_label(raw) {
                    if idx == 0 {
                        "选择此方案".into()
                    } else {
                        "按其他方式处理".into()
                    }
                } else {
                    raw.trim().to_owned()
                };
                CardOption {
                    id: raw.clone(),
                    label,
                    effect: "按这个选择答复助手并继续推进当前任务".into(),
                    recommended: rec_trimmed.is_some_and(|r| r == raw.trim()),
                }
            })
            .collect()
    };
    build_template_card(&TemplateCardInput {
        title: trimmed_q.to_owned(),
        impact,
        body: body_parts.join("\n"),
        sources: session_sources(item_id, session_id),
        options: card_options,
        terms: Vec::<CardTerm>::new(),
        allow_free_text: true,
        fallback_used: false,
    })
}

/// Builds a specification-compliant external-effect approval card from concise structured parameters (`tool_request_approval`).
pub fn build_approval_card(
    action: &str,
    impact: Option<&str>,
    detail: &str,
    item_id: Option<&str>,
    session_id: Option<&str>,
) -> DecisionCard {
    let impact_text = impact
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| clip_display_chars(s, CARD_IMPACT_MAX_CHARS))
        .unwrap_or_else(|| "批准后将立即执行这项具有外部影响的操作".into());
    build_template_card(&TemplateCardInput {
        title: action.trim().to_owned(),
        impact: impact_text,
        body: detail.trim().to_owned(),
        sources: session_sources(item_id, session_id),
        options: vec![
            CardOption {
                id: "yes".into(),
                label: "批准执行".into(),
                effect: "同意执行这次操作并继续推进任务".into(),
                recommended: false,
            },
            CardOption {
                id: "no".into(),
                label: "暂不执行".into(),
                effect: "拒绝这次操作，让助手改用其他方案".into(),
                recommended: false,
            },
        ],
        terms: Vec::<CardTerm>::new(),
        allow_free_text: true,
        fallback_used: false,
    })
}
