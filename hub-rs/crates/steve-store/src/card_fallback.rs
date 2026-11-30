//! Storage-boundary structured card synthesis and validation fallback.
//!
//! Ensures every stored or projected decision carries a valid [`DecisionCard`] even for legacy
//! pre-migration SQL rows (`card IS NULL`) or bare internal test fixtures. All branching uses
//! ASCII domain codes only (never Chinese literal comparisons).

use steve_types::{
    CARD_TITLE_MAX_CHARS, CardOption, CardSource, CardSourceKind, CardTerm, DecisionCard,
    DecisionPrompt, TemplateCardInput, ValidationProfile, WaitKind, build_template_card,
    clip_display_chars, clip_question_title, validate_card,
};

use crate::NewDecision;

fn prompt_title_and_impact(prompt: &DecisionPrompt) -> (String, String, String) {
    match prompt {
        DecisionPrompt::TurnRepeatedFailure => (
            "同一报错连续失败，怎么处理？".into(),
            "选择后将决定恢复当前会话、人工介入还是放弃此次任务".into(),
            "- 当前执行器在同一问题上连续多次失败，已自动暂停\n- 你可以查看错误后让它继续，或先人工接管排查".into(),
        ),
        DecisionPrompt::TurnNoProgress { minutes, blocker } => {
            let mins = minutes.unwrap_or(15);
            let blocker_line = blocker
                .as_ref()
                .map(|b| format!("- **阻塞原因**：{}", b.label))
                .unwrap_or_else(|| "- 长时间没有产生新的工具进展或输出".into());
            (
                format!("已经 {mins} 分钟没进展，怎么处理？"),
                "选择后将决定继续等待恢复、人工查看还是放弃任务".into(),
                blocker_line,
            )
        }
        DecisionPrompt::MergePullRequest { number, repo } => (
            format!("合并 {repo} 的 PR #{number}？"),
            "同意后将把这次拉取请求正式合入目标分支".into(),
            format!("- **目标仓库**：`{repo}`\n- **拉取请求**：`#{number}`\n- 合并后变更会立即进入主线分支"),
        ),
        DecisionPrompt::NoExecutor { items, reason, .. } => {
            let count = items.len();
            let list = items
                .iter()
                .take(5)
                .map(|it| format!("- `{}` {}", it.id, it.title))
                .collect::<Vec<_>>()
                .join("\n");
            (
                format!("有 {count} 个事项缺少可执行的 Bot？"),
                "指定或新建 Bot 后，等待中的事项会立即开始执行".into(),
                format!("- **原因代码**：`{reason:?}`\n{list}"),
            )
        }
        DecisionPrompt::WaitTimeout { wait_kind, subject } => {
            let kind_text = match wait_kind {
                WaitKind::Dependency => "前置依赖等待超时",
                WaitKind::ItemOperation => "外部操作等待超时",
                WaitKind::ExternalEffect => "GitHub 外部写操作等待超时",
                WaitKind::MailDraft => "邮件草稿确认超时",
                WaitKind::ChannelDraft => "群聊回复草稿确认超时",
                WaitKind::Decision => "等待处理超时",
                WaitKind::FlowWait => "自动化流程等待超时",
            };
            (
                format!("{kind_text}，怎么处理？"),
                "选择后将决定重试继续等待还是放弃这次等待".into(),
                format!("- **等待类型**：{kind_text}\n- **对象**：`{subject}`"),
            )
        }
        DecisionPrompt::WorkflowScriptFault { fault_code } => (
            "自动化编排脚本运行异常，怎么处理？".into(),
            "选择后将决定重试当前步骤、修改脚本还是取消这次编排".into(),
            format!("- **异常代码**：`{fault_code}`"),
        ),
        DecisionPrompt::WorkflowNonDeterministicReplay => (
            "自动化编排重放结果不一致，怎么处理？".into(),
            "选择后将决定修正脚本、切回单会话执行还是取消工作流".into(),
            "- 重放过程中脚本步骤顺序与此前记录不一致，已暂停防止重复副作用".into(),
        ),
        DecisionPrompt::WorkflowBudgetExhausted { scope, used, limit } => (
            "编排任务已到预算上限，要追加预算吗？".into(),
            "追加预算后将继续执行剩余步骤，取消则停止后续子任务".into(),
            format!("- **预算范围**：`{}`\n- **已用 / 上限**：`{used} / {limit}`", scope.as_str()),
        ),
        DecisionPrompt::WorkflowReviewBlocked { reason } => (
            "独立验收未通过，怎么继续处理？".into(),
            "选择后将决定让它修订、转单会话执行还是取消这次工作流".into(),
            format!("- **阻塞原因**：{reason}"),
        ),
        DecisionPrompt::WorkflowSingleSessionOverride => (
            "改用单会话直接执行这个事项？".into(),
            "切换后会退出脚本编排并由单个 Bot 直接接手完成剩余工作".into(),
            "- 当前脚本工作流多次未收敛，建议改为单会话连续推进".into(),
        ),
    }
}

fn default_impact(kind: &str, subject_type: &str) -> &'static str {
    match (kind, subject_type) {
        ("approve", "tool_call") => "同意后，执行器将立即运行这次工具或命令调用",
        ("approve", "chan_message") => "同意后，系统会按草稿发出这条群聊或私聊回复",
        ("approve", "mail_draft") => "同意后，系统会正式向收件人发送这封邮件",
        ("approve", "release") => "同意后，将开始构建并发布新版本到线上环境",
        ("approve", "gh_pr_open") => "同意后，将在 GitHub 上正式创建这个拉取请求",
        ("approve", "gh_pr_merge") => "同意后，将把这个拉取请求正式合入目标分支",
        ("approve", "gh_comment") => "同意后，将在 GitHub 议题或 PR 下公开这条评论",
        ("approve", "secret_use") => "同意后，对应 Bot 将在限定范围内读取一次或限时使用该凭证",
        ("approve", "flow_step") => "同意后，自动化流程将继续执行这一步对外操作",
        ("approve", _) => "同意后，系统将立即执行这项外部操作并记录结果",
        ("accept", _) => "确认通过将结束本轮事项并触发后续收尾，退回则会重新开工",
        ("propose", "party_merge") => "同意合并会把两条联系人档案合为同一人（事后仍可拆分）",
        ("propose", "space") => "同意后，这类低频提醒在当前会话里只做记录，不再打扰你",
        ("propose", _) => "同意后将立即按这个方案新建或启动后续执行",
        ("confirm", "agents_proposal") => "同意后，后续匹配范围内的助手都会按这条经验或规范工作",
        ("confirm", "mem") => "同意后，这条记忆会写入长期知识档案并在后续对话生效",
        ("confirm", _) => "确认后将正式保存或生效这条记录",
        ("fail", "connection") => "选择后将重新授权恢复同步，或暂停接收该账号的新消息",
        ("fail", _) => "选择后将按你的指令重试恢复、人工接手或结束当前等待",
        _ => "选择后，助手会立即按你的决定继续推进当前任务",
    }
}

fn describe_option(kind: &str, subject_type: &str, raw: &str, idx: usize) -> CardOption {
    // tool_call carries `<id>|<label>|<kind>`
    if subject_type == "tool_call" && raw.contains('|') {
        let parts: Vec<&str> = raw.splitn(3, '|').collect();
        if parts.len() == 3 {
            let (id, label, role) = (parts[0], parts[1], parts[2]);
            let effect = match role {
                "allow_once" => "仅允许执行这一次操作，后续类似调用仍会询问",
                "allow_always" => "以后同类型安全操作直接放行，不再重复打扰",
                _ => "拒绝这次操作，执行器将另寻替代方案或停止",
            };
            return CardOption {
                id: id.to_owned(),
                label: label.to_owned(),
                effect: effect.into(),
                recommended: role == "allow_once",
            };
        }
    }
    let (label, effect, recommended) = match (kind, subject_type, raw) {
        (_, "chan_message", "send_draft") => {
            ("发这条草稿", "检查无敏感泄露后发出这条拟定回复", true)
        }
        (_, "chan_message", "instruct") => {
            ("按我的话回", "根据你补充的说明重新起草后再给你确认", false)
        }
        (_, "chan_message", "verbatim") => {
            ("按原文发出", "把你输入的文字一字不改地直接发出去", false)
        }
        (_, "chan_message", "to_item") => (
            "转成事项",
            "把这条消息建为独立事项跟进，暂不直接回复",
            false,
        ),
        (_, "chan_message", "done") => ("不用处理", "忽略这条消息，只留在记录里", false),
        ("approve", "chan_message", "yes") => ("批准发出", "立即发送这条聊天回复", true),
        ("approve", "chan_message", "no") => ("不发送", "放弃发送这条草稿并结束当前等待", false),
        (_, "chan_message", "rewrite") => {
            ("重写一版", "让助手按规则重写回复草稿后再请你确认", false)
        }
        (_, "chan_message", "retry") => ("重新发送", "再次尝试发送这条之前失败的消息", true),
        (_, "chan_message", "discard") => ("放弃发送", "不再发送这条消息并关闭提示", false),
        (_, "chan_message", "sent") => ("已手动发出", "标记为已发送并关闭当前等待", false),
        ("approve", "mail_draft", "send") => ("发送邮件", "正式将这封邮件草稿投递给收件人", true),
        ("approve", "mail_draft", "no") => ("不发送", "放弃发送并关闭当前审批卡片", false),
        ("fail", "mail_draft", "retry") => ("重试发送", "重新投递这封此前发送失败的邮件", true),
        ("fail", "mail_draft", "discard") => ("放弃发送", "废弃这封邮件草稿并结束等待", false),
        ("fail", "mail_draft", "confirmed_not_sent") => {
            ("确认未发出", "确认邮件未曾发出后关闭异常告警", false)
        }
        (_, "secret_use", "once") => ("仅批准本次", "允许本次调用临时读取一次该机密", true),
        (_, "secret_use", "grant_1h") => {
            ("授权 1 小时", "在接下来 1 小时内免确认使用该机密", false)
        }
        (_, "secret_use", "grant_8h") => {
            ("授权 8 小时", "在接下来 8 小时内免确认使用该机密", false)
        }
        (_, "secret_use", "grant_24h") => {
            ("授权 24 小时", "在接下来 24 小时内免确认使用该机密", false)
        }
        (_, "secret_use", "deny") => ("拒绝使用", "阻止读取机密并通知执行器", false),
        (_, "connection", "reauth") => ("重新授权", "前往账号页面重新完成授权登录恢复连接", true),
        (_, "connection", "pause") => ("暂停接收", "暂停该连接的新消息拉取，后续也不补收", false),
        (_, "space", "record_only") => ("仅做记录", "以后该群同类消息只做静默记录不再提示", true),
        (_, "space", "keep") => ("保持现状", "维持当前规则，继续按原方式提醒处理", false),
        (_, "party_merge", "merge") => ("合并联系人", "把两个账号资料合并为同一位联系人", true),
        (_, "party_merge", "not_same") => {
            ("不是同一人", "保持两位联系人互相独立，不再重复建议", false)
        }
        (_, "no_executor", "assign_bot") => (
            "指定执行 Bot",
            "将当前等待事项指派给所选 Bot 立即开干",
            true,
        ),
        (_, "no_executor", "confirm_proposal") => (
            "建新 Bot 并开工",
            "按建议创建新 Bot 并立即接手等待事项",
            false,
        ),
        (_, "no_executor", "retry_dispatch") => {
            ("重新尝试派发", "再次评估在线节点和 Bot 并发起派发", false)
        }
        (_, "no_executor", "later") => (
            "改由 Steve 接手",
            "由协调者 Steve 直接接管后续无空闲执行器的事项",
            false,
        ),
        (_, "wf_run", "retry") => ("重试这一步", "重新执行当前出错的编排脚本步骤", true),
        (_, "wf_run", "revise") => ("修改编排脚本", "唤醒主会话重新调整工作流脚本后继续", false),
        (_, "wf_run", "cancel") => ("取消工作流", "终止这次多步骤编排运行并释放子任务", false),
        (_, "wf_run", "single_session") => {
            ("改用单会话", "停止编排并发起单会话直接继续完成", false)
        }
        (_, "wf_run", "add_budget") => (
            "追加运行预算",
            "提高当前工作流的调用和费用上限后恢复",
            false,
        ),
        (_, "signal", "done") => ("知道了", "标记已阅并关闭这条提醒", false),
        (_, "signal", "to_item") => ("转成事项", "为这条通知创建一条可跟进事项", true),
        (_, "flow_run", "continue_once") => {
            ("预算翻倍继续", "将当前流程运行预算翻倍并继续执行", true)
        }
        (_, "flow_run", "stop") => ("停止运行", "立即终止这次超出预算的自动化运行", false),
        ("accept", _, "pass") => ("验收通过", "确认交付达标，正式完成并关闭本轮事项", true),
        ("accept", _, "rework") => ("退回返工", "附带修改意见打回给执行 Bot 继续改进", false),
        ("fail", _, "continue") => ("让它继续", "恢复执行并允许附带补充指令", true),
        ("fail", _, "retry") => ("立即重试", "重新尝试启动或执行当前失败的任务", true),
        ("fail", _, "delivered") => ("其实做完了", "跳过异常状态，直接进入完成验收流程", false),
        ("fail", _, "look") => ("我来排查", "暂停自动推进，等你亲自查看后再处理", false),
        ("fail", _, "tosteve") => ("转交 Steve", "改由协调者 Steve 接手排查并继续", false),
        ("fail", _, "drop") => ("放弃任务", "结束当前失败事项，不再继续重试", false),
        ("fail", _, "release_live") => ("确认已上线", "确认版本已在线上生效并结束等待", true),
        ("fail", _, "release_retry") => ("重新发布", "重新执行发布流程并更新线上版本", false),
        ("fail", _, "release_waive") => ("无需发布", "跳过这次发布确认并收尾事项", false),
        ("fail", _, "dismiss") => ("确认已忽略", "关闭这条超时告警记录", false),
        ("approve", "release", "yes") => ("批准发布", "立即开始构建并发布新版本", true),
        ("approve", "release", "no") => ("暂不发布", "取消本次发布操作，保留当前线上版本", false),
        ("approve", "gh_pr_merge", "yes") => ("批准合并 PR", "立即将这个 PR 合并进目标分支", true),
        ("approve", "gh_pr_merge", "no") => ("暂不合并", "保持 PR 打开，先不合入目标分支", false),
        ("approve", "gh_pr_open", "yes") => {
            ("批准创建 PR", "允许在 GitHub 上公开提交这个拉取请求", true)
        }
        ("approve", "gh_pr_open", "no") => ("暂不创建", "先不提交拉取请求，等待进一步修改", false),
        ("approve", "gh_comment", "yes") => {
            ("批准发布评论", "在 GitHub 上公开这条分析或回复评论", true)
        }
        ("approve", "gh_comment", "no") => {
            ("不发评论", "取消这次对外评论，不向 GitHub 发送", false)
        }
        ("approve", _, "yes") => ("批准执行", "允许继续执行这次带有外部影响的操作", true),
        ("approve", _, "no") => ("暂不批准", "阻止这次操作并等待后续指示", false),
        ("propose", _, "yes") => ("按方案启动", "确认方向并立即开始推进这个事项", true),
        ("propose", _, "no") => ("暂不需要", "取消这个提议，不启动执行", false),
        ("confirm", "agents_proposal", "yes") => {
            ("写入规范", "采纳这条经验并记入项目或通用规范", true)
        }
        ("confirm", "agents_proposal", "no") => ("不用", "忽略这条建议，不修改规范文件", false),
        ("confirm", _, "yes") => ("确认保存", "确认将这条信息写入长期档案", true),
        ("confirm", _, "no") => ("不保存", "忽略这条候选记录，保持现状", false),
        ("ask", _, other) => {
            let trimmed = other.trim();
            if trimmed.chars().count() < steve_types::CARD_OPTION_LABEL_MIN_CHARS
                || steve_types::is_bare_option_label(trimmed)
            {
                let fallback = if idx == 0 {
                    "选择方案一"
                } else {
                    "选择方案二"
                };
                return CardOption {
                    id: raw.to_owned(),
                    label: fallback.into(),
                    effect: "按这个选项答复提问并继续推进当前任务".into(),
                    recommended: idx == 0,
                };
            }
            return CardOption {
                id: raw.to_owned(),
                label: clip_display_chars(trimmed, steve_types::CARD_OPTION_LABEL_MAX_CHARS),
                effect: "选择此方案答复提问并继续推进当前任务".into(),
                recommended: false,
            };
        }
        (_, _, other) => {
            let trimmed = other.trim();
            let label = if trimmed.chars().count() < steve_types::CARD_OPTION_LABEL_MIN_CHARS
                || steve_types::is_bare_option_label(trimmed)
            {
                "按此方式继续"
            } else {
                trimmed
            };
            return CardOption {
                id: raw.to_owned(),
                label: clip_display_chars(label, steve_types::CARD_OPTION_LABEL_MAX_CHARS),
                effect: "按这个选择继续处理当前待办卡片".into(),
                recommended: idx == 0,
            };
        }
    };
    CardOption {
        id: raw.to_owned(),
        label: label.into(),
        effect: effect.into(),
        recommended,
    }
}

fn default_sources(
    subject_type: &str,
    subject_id: &str,
    item_id: Option<&str>,
    session_id: Option<&str>,
) -> Vec<CardSource> {
    let mut sources = Vec::new();
    if let Some(item) = item_id.filter(|s| !s.trim().is_empty()) {
        sources.push(CardSource {
            kind: CardSourceKind::Item,
            label: format!("事项 {item}"),
            href: Some(format!("#/items/{item}")),
        });
    }
    if let Some(session) = session_id.filter(|s| !s.trim().is_empty()) {
        sources.push(CardSource {
            kind: CardSourceKind::Session,
            label: "关联执行会话".into(),
            href: Some(format!("#/sessions/{session}")),
        });
    }
    match subject_type {
        "mail_draft" if !subject_id.trim().is_empty() => {
            sources.push(CardSource {
                kind: CardSourceKind::Mail,
                label: "邮件草稿".into(),
                href: Some("#/mail".into()),
            });
        }
        "connection" if !subject_id.trim().is_empty() => {
            sources.push(CardSource {
                kind: CardSourceKind::Account,
                label: "外部账号连接".into(),
                href: Some("#/accounts".into()),
            });
        }
        "space" if !subject_id.trim().is_empty() => {
            sources.push(CardSource {
                kind: CardSourceKind::Chat,
                label: "群聊空间设置".into(),
                href: Some(format!("#/channels/space/{subject_id}")),
            });
        }
        _ => {}
    }
    sources
}

/// Synthesizes a valid structured [`DecisionCard`] from legacy decision fields or `question_template`.
#[allow(clippy::too_many_arguments)]
pub fn synthesize_card(
    kind: &str,
    subject_type: &str,
    subject_id: &str,
    item_id: Option<&str>,
    session_id: Option<&str>,
    question: &str,
    question_template: Option<&DecisionPrompt>,
    draft: &str,
    options: &[String],
    fallback_used: bool,
) -> DecisionCard {
    let (raw_title, impact, template_body) = match question_template {
        Some(prompt) => prompt_title_and_impact(prompt),
        None => {
            let trimmed_q = question.trim();
            let first_line = trimmed_q.lines().next().unwrap_or(trimmed_q).trim();
            let title = if first_line.is_empty() {
                "请确认下一步处理方式？".to_owned()
            } else {
                first_line.to_owned()
            };
            (
                title,
                default_impact(kind, subject_type).to_owned(),
                String::new(),
            )
        }
    };

    let clipped_title = clip_question_title(&raw_title, CARD_TITLE_MAX_CHARS);
    let mut body_parts = Vec::new();
    if !template_body.is_empty() {
        body_parts.push(template_body);
    } else if !question.trim().is_empty()
        && (question.contains('\n')
            || steve_types::display_chars(question.trim()) > CARD_TITLE_MAX_CHARS)
        && clipped_title != question.trim()
    {
        body_parts.push(format!("- **说明**：{}", question.trim()));
    }
    let trimmed_draft = draft.trim();
    if !trimmed_draft.is_empty() {
        body_parts.push(trimmed_draft.to_owned());
    }
    let body = body_parts.join("\n\n");

    let card_options: Vec<CardOption> = if options.is_empty() {
        match kind {
            "approve" => vec![
                describe_option(kind, subject_type, "yes", 0),
                describe_option(kind, subject_type, "no", 1),
            ],
            "accept" => vec![
                describe_option(kind, subject_type, "pass", 0),
                describe_option(kind, subject_type, "rework", 1),
            ],
            _ => vec![describe_option(kind, subject_type, "confirm", 0)],
        }
    } else {
        options
            .iter()
            .enumerate()
            .map(|(idx, opt)| describe_option(kind, subject_type, opt, idx))
            .collect()
    };

    let allow_free_text = matches!(kind, "ask" | "accept" | "approve")
        || options.iter().any(|o| o == "continue" || o == "instruct");

    let mut terms: Vec<CardTerm> = Vec::new();
    if subject_type == "agents_proposal" {
        terms.push(CardTerm {
            term: "AGENTS.md / SKILL.md".into(),
            plain: "项目规范或跨项目通用技能手册：记住后助手以后都会按规则执行".into(),
        });
    }

    build_template_card(&TemplateCardInput {
        title: raw_title,
        impact,
        body,
        sources: default_sources(subject_type, subject_id, item_id, session_id),
        options: card_options,
        terms,
        allow_free_text,
        fallback_used,
    })
}

/// Storage-boundary invariant enforcement executed inside [`crate::DecisionRows::open_in`].
/// Never persists an invalid card; records validation failure metrics if an explicit card failed checks.
pub fn ensure_valid_card(d: &NewDecision) -> DecisionCard {
    if let Some(card) = d.card.as_ref() {
        match validate_card(card, ValidationProfile::SystemBuilt) {
            Ok(()) => return card.clone(),
            Err(violations) => {
                for v in &violations {
                    metrics::counter!(
                        "steve_decision_card_validation_failures_total",
                        "producer" => "storage_boundary",
                        "reason" => v.code()
                    )
                    .increment(1);
                }
                metrics::counter!(
                    "steve_decision_card_authoring_total",
                    "producer" => "storage_boundary",
                    "outcome" => "template_fallback"
                )
                .increment(1);
                return build_template_card(&TemplateCardInput {
                    title: card.title.clone(),
                    impact: card.impact.clone(),
                    body: card.body.clone(),
                    sources: card.sources.clone(),
                    options: card.options.clone(),
                    terms: card.terms.clone(),
                    allow_free_text: card.allow_free_text,
                    fallback_used: true,
                });
            }
        }
    }

    let options = d.options.as_deref().unwrap_or_default();
    synthesize_card(
        &d.kind,
        &d.subject_type,
        &d.subject_id,
        d.item_id.as_deref(),
        d.session_id.as_deref(),
        &d.question,
        d.question_template.as_ref(),
        d.draft.as_deref().unwrap_or_default(),
        options,
        false,
    )
}

/// Resolves the [`DecisionCard`] exposed on a [`steve_types::DecisionView`], synthesizing one
/// deterministically for historical pre-migration rows where SQL `card IS NULL`.
#[allow(clippy::too_many_arguments)]
pub fn card_for_view(
    stored: Option<DecisionCard>,
    kind: &str,
    subject_type: &str,
    subject_id: &str,
    item_id: Option<&str>,
    session_id: Option<&str>,
    question: &str,
    question_template: Option<&DecisionPrompt>,
    draft: &str,
    options: &[String],
) -> DecisionCard {
    if let Some(card) = stored
        && validate_card(&card, ValidationProfile::SystemBuilt).is_ok()
    {
        return card;
    }
    synthesize_card(
        kind,
        subject_type,
        subject_id,
        item_id,
        session_id,
        question,
        question_template,
        draft,
        options,
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_boundary_falls_back_when_explicit_card_is_invalid() {
        let bad = DecisionCard {
            title: "太长太长太长太长太长太长太长太长太长太长太长太长太长太长的标题".into(),
            impact: "".into(),
            body: "一大段文字。".repeat(40),
            sources: vec![],
            options: vec![CardOption {
                id: "yes".into(),
                label: "yes".into(),
                effect: "".into(),
                recommended: true,
            }],
            terms: vec![],
            allow_free_text: false,
            fallback_used: false,
        };
        let nd = NewDecision {
            workspace_id: "default".into(),
            kind: "ask".into(),
            subject_type: "question".into(),
            subject_id: "s1".into(),
            question: "fallback".into(),
            requested_by: "bot".into(),
            card: Some(bad),
            ..Default::default()
        };
        let ensured = ensure_valid_card(&nd);
        assert!(ensured.fallback_used);
        assert_eq!(
            validate_card(&ensured, ValidationProfile::SystemBuilt),
            Ok(())
        );
    }

    #[test]
    fn synthesizes_valid_card_for_legacy_rows_without_card_json() {
        let card = card_for_view(
            None,
            "confirm",
            "agents_proposal",
            "pp_1",
            Some("ST-1"),
            None,
            "建议写入 通用技能方法 的 SKILL.md：测试方法",
            None,
            "项目：通用技能方法\n目标文件：SKILL.md",
            &["yes".into(), "no".into()],
        );
        assert_eq!(validate_card(&card, ValidationProfile::SystemBuilt), Ok(()));
        assert!(card.terms.iter().any(|t| t.term.contains("SKILL.md")));
        assert!(!card.sources.is_empty());
        assert_eq!(card.options[0].label, "写入规范");
    }
}
