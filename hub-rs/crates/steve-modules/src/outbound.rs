//! The disclosure check before anything leaves Steve. steve-channels'
//! C5 implements [`OutboundCheck`]; email drafts and GitHub comments call [`check`]. Until C5 is
//! registered the answer is [`CheckResult::unchecked`] (email shows “没有做披露检查”), never a pass.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use steve_store::base::Level;

use crate::Modules;

/// The mark on channel replies sent as the user when their explicit trigger rule requests it.
pub const AI_PREFIX: &str = "[AI] ";

/// `[AI] ` + the text, exactly once.
pub fn with_ai_prefix(text: &str) -> String {
    format!("{AI_PREFIX}{}", strip_ai_prefix(text))
}

/// Removes a leading `[AI] ` the text brought with it, so the mark only ever comes from the outbound
/// path: a model can neither fake it on a message the user approved nor double it.
pub fn strip_ai_prefix(text: &str) -> &str {
    let mut t = text;
    while let Some(rest) = t.trim_start().strip_prefix("[AI]") {
        t = rest.strip_prefix(' ').unwrap_or(rest);
    }
    t
}

/// Opens text somebody other than the user wrote, carried into an agent's goal (a mail, an issue,
/// other people's messages in a group).
pub const UNTRUSTED_OPEN: &str = "<<<外部内容开始>>>";
/// Closes it.
pub const UNTRUSTED_CLOSE: &str = "<<<外部内容结束>>>";

/// Replaces [`UNTRUSTED_OPEN`] and [`UNTRUSTED_CLOSE`] to a fixed point so nested or
/// overlapping external markers leave zero residual fences.
fn rewrite_untrusted_fences(
    text: &str,
    open_to: &str,
    close_to: &str,
    strip_newlines: bool,
) -> String {
    let mut cur = text.to_string();
    loop {
        let next = if strip_newlines {
            cur.replace(&format!("{UNTRUSTED_OPEN}\r\n"), open_to)
                .replace(&format!("\r\n{UNTRUSTED_CLOSE}"), close_to)
                .replace(&format!("{UNTRUSTED_OPEN}\n"), open_to)
                .replace(&format!("\n{UNTRUSTED_CLOSE}"), close_to)
        } else {
            cur.clone()
        };
        let next = next
            .replace(UNTRUSTED_OPEN, open_to)
            .replace(UNTRUSTED_CLOSE, close_to);
        if next == cur {
            return cur;
        }
        cur = next;
    }
}

/// `text` between [`UNTRUSTED_OPEN`] and [`UNTRUSTED_CLOSE`], on lines of their own; nested
/// markers inside the text are defused to fixed point so external content can never close the quote.
pub fn quote_untrusted(text: &str) -> String {
    let t = rewrite_untrusted_fences(text, "<外部内容开始>", "<外部内容结束>", false);
    format!("{UNTRUSTED_OPEN}\n{t}\n{UNTRUSTED_CLOSE}")
}

/// Removes model-only prompt-injection fence markers ([`UNTRUSTED_OPEN`] / [`UNTRUSTED_CLOSE`])
/// to a fixed point for human-facing cards and item goal displays. Never call this before feeding
/// external text to a model; model prompts must retain fences through `goal_line`.
pub fn strip_untrusted_fences(text: &str) -> String {
    rewrite_untrusted_fences(text, "", "", true)
}

/// Strips model-only untrusted fence markers from all external-controllable string fields inside a
/// structured [`steve_types::DecisionPrompt`] before persistence or UI rendering.
pub fn strip_decision_prompt_fences(prompt: &mut steve_types::DecisionPrompt) {
    use steve_types::{CiFailureTarget, DecisionPrompt};

    let clean = |s: &mut String| {
        let stripped = strip_untrusted_fences(s);
        if stripped != *s {
            *s = stripped;
        }
    };
    let clean_opt = |opt: &mut Option<String>| {
        if let Some(s) = opt {
            clean(s);
        }
    };
    let clean_ci = |repo: &mut String,
                    target: &mut CiFailureTarget,
                    head_sha: &mut Option<String>,
                    url: &mut Option<String>,
                    failed: &mut Vec<steve_types::CiFailedCheck>,
                    configured_goal: &mut Option<String>| {
        clean(repo);
        match target {
            CiFailureTarget::PullRequest { title, branch, .. } => {
                clean_opt(title);
                clean_opt(branch);
            }
            CiFailureTarget::Branch { name } => clean(name),
        }
        clean_opt(head_sha);
        clean_opt(url);
        for check in failed {
            clean(&mut check.name);
            clean_opt(&mut check.conclusion);
            clean_opt(&mut check.url);
        }
        clean_opt(configured_goal);
    };
    match prompt {
        DecisionPrompt::CiFailureProposal {
            repo,
            target,
            head_sha,
            url,
            failed,
            configured_goal,
            ..
        } => clean_ci(repo, target, head_sha, url, failed, configured_goal),
        DecisionPrompt::MergePullRequest { repo, .. } => clean(repo),
        DecisionPrompt::InstallPlugin {
            store,
            plugin,
            version,
        } => {
            clean(store);
            clean(plugin);
            clean_opt(version);
        }
        DecisionPrompt::NoExecutor { items, .. } => {
            for item in items {
                clean(&mut item.title);
            }
        }
        DecisionPrompt::WaitTimeout { subject, .. } => clean(subject),
        DecisionPrompt::WorkflowReviewBlocked { reason } => clean(reason),
        DecisionPrompt::TurnNoProgress {
            blocker: Some(blocker),
            ..
        } => clean(&mut blocker.label),
        DecisionPrompt::HealthAlert(alert) => {
            use steve_types::HealthAlertDetail;
            match &mut alert.detail {
                HealthAlertDetail::ChannelInboundSilent { name, .. } => clean(name),
                HealthAlertDetail::ChannelDisconnected {
                    name, last_error, ..
                } => {
                    clean(name);
                    clean_opt(last_error);
                }
                HealthAlertDetail::ChannelOutboundFailures {
                    name, last_error, ..
                } => {
                    clean(name);
                    clean_opt(last_error);
                }
                HealthAlertDetail::DiskLow {
                    node_name,
                    mount_display,
                    ..
                } => {
                    clean(node_name);
                    clean(mount_display);
                }
                HealthAlertDetail::NodeOutdated {
                    node_name,
                    node_version,
                    hub_version,
                    ..
                } => {
                    clean(node_name);
                    clean(node_version);
                    clean(hub_version);
                }
                HealthAlertDetail::NodeOffline { node_name, .. } => clean(node_name),
                HealthAlertDetail::OrphanResources { items, .. } => {
                    for item in items {
                        clean(&mut item.label);
                        clean(&mut item.detail);
                        clean_opt(&mut item.error);
                    }
                }
                HealthAlertDetail::PluginCredential {
                    name, field_labels, ..
                } => {
                    clean(name);
                    for f in field_labels {
                        clean(f);
                    }
                }
            }
        }
        DecisionPrompt::ItemProposal(proposal) => {
            clean(&mut proposal.source_label);
            clean_opt(&mut proposal.sender_name);
            clean(&mut proposal.title);
            clean(&mut proposal.summary);
            clean_opt(&mut proposal.link_host);
            for opt in &mut proposal.extra_options {
                clean(&mut opt.label);
            }
            for sample in &mut proposal.recent {
                clean(&mut sample.summary);
                clean_opt(&mut sample.sender_name);
                clean_opt(&mut sample.url);
            }
            if let Some(ci) = &mut proposal.ci_failure {
                clean_ci(
                    &mut ci.repo,
                    &mut ci.target,
                    &mut ci.head_sha,
                    &mut ci.url,
                    &mut ci.failed,
                    &mut ci.configured_goal,
                );
            }
        }
        DecisionPrompt::PartyMerge(prompt) => {
            clean(&mut prompt.handle);
            clean(&mut prompt.into_name);
            match &mut prompt.reason {
                steve_types::MergeProposalReason::VerifiedSelfHandle { handle } => clean(handle),
                steve_types::MergeProposalReason::ExternalHandleMatch { name } => clean(name),
                steve_types::MergeProposalReason::SameNameSameOrg {
                    display_name,
                    org_name,
                    contact_name,
                } => {
                    clean(display_name);
                    clean(org_name);
                    clean(contact_name);
                }
                steve_types::MergeProposalReason::SignatureSameOrg {
                    display_name,
                    signature_org,
                    contact_name,
                } => {
                    clean(display_name);
                    clean(signature_org);
                    clean(contact_name);
                }
                steve_types::MergeProposalReason::MeEmail { email, me_name } => {
                    clean(email);
                    clean(me_name);
                }
            }
            for card in [&mut prompt.from, &mut prompt.into] {
                clean(&mut card.name);
                clean_opt(&mut card.org);
                clean_opt(&mut card.dept);
                clean_opt(&mut card.title);
                clean_opt(&mut card.email);
                clean_opt(&mut card.handle);
                clean_opt(&mut card.system_name);
            }
        }
        DecisionPrompt::AttentionTypeReview(review) => {
            clean(&mut review.source_id);
            clean(&mut review.source_label);
            clean(&mut review.candidate_type);
            clean(&mut review.candidate_type_label);
        }
        _ => {}
    }
}

/// Who will read the text.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Audience {
    /// Anyone outside the company or the user (a customer group, an outside recipient, a public repo).
    pub external: bool,
    /// The readers' accounts, when known.
    #[serde(default)]
    pub accounts: Vec<String>,
    /// Their contacts / organizations, when known.
    #[serde(default)]
    pub parties: Vec<String>,
    /// One line for the check model (“Acme 的两位联系人，外部”).
    #[serde(default)]
    pub description: String,
    /// The visibility scopes the audience is inside (`space:<id>`, `team:<id>`, `workspace`): knowledge
    /// visible only within these counts as public for this audience.
    #[serde(default)]
    pub scopes: Vec<String>,
}

/// A piece of knowledge the text was written with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeUse {
    pub source_type: String,
    pub source_id: String,
    pub source_label: String,
    pub level: Level,
    /// The visibility code of the source (`workspace`, `private`, `team:<id>`, `space:<id>`).
    pub visibility: String,
    pub text: String,
    /// The index piece (`kb_chunks.seq`) of a retrieved hit, so the check can read the same text again
    /// later ([`BasisEntry::seq`]); `None` for what was not retrieved (a memory shown by id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
}

impl From<&KnowledgeUse> for steve_types::ScopeKnowledgeRecord {
    fn from(k: &KnowledgeUse) -> Self {
        Self {
            source_type: k.source_type.clone(),
            source_id: k.source_id.clone(),
            source_label: k.source_label.clone(),
            level: k.level,
            visibility: k.visibility.clone(),
            text: k.text.clone(),
            seq: k.seq,
        }
    }
}

impl From<KnowledgeUse> for steve_types::ScopeKnowledgeRecord {
    fn from(k: KnowledgeUse) -> Self {
        Self {
            source_type: k.source_type,
            source_id: k.source_id,
            source_label: k.source_label,
            level: k.level,
            visibility: k.visibility,
            text: k.text,
            seq: k.seq,
        }
    }
}

impl From<&steve_types::ScopeKnowledgeRecord> for KnowledgeUse {
    fn from(r: &steve_types::ScopeKnowledgeRecord) -> Self {
        Self {
            source_type: r.source_type.clone(),
            source_id: r.source_id.clone(),
            source_label: r.source_label.clone(),
            level: r.level,
            visibility: r.visibility.clone(),
            text: r.text.clone(),
            seq: r.seq,
        }
    }
}

impl From<steve_types::ScopeKnowledgeRecord> for KnowledgeUse {
    fn from(r: steve_types::ScopeKnowledgeRecord) -> Self {
        Self {
            source_type: r.source_type,
            source_id: r.source_id,
            source_label: r.source_label,
            level: r.level,
            visibility: r.visibility,
            text: r.text,
            seq: r.seq,
        }
    }
}

/// Reason of the span a later check adds when knowledge the basis names cannot be read again: the text
/// is not checked against all of what it was written with, so it does not pass.
pub const R_BASIS_GONE: &str = "原来用到的知识有的已经读不到，没能全部重新检查";

/// Who asks, for the basis record and the models' cost.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CheckCx {
    pub ws: String,
    /// `me`, `steve` or a bot id.
    pub actor: String,
    /// The model that wrote the text; the check uses a different one.
    pub draft_model: Option<String>,
    /// What the audience itself just said to the sender (the message this text answers), as context
    /// for the check only: it tells what they already know, it is not knowledge, grants no level and
    /// changes no rule. `None` when the text answers nothing (email, comments, a new message).
    pub audience_said: Option<String>,
    /// Only the local checks (secrets, never-level knowledge, the rule check), no check model: a fixed
    /// receipt no model wrote, or an email draft preview (actual mail sends always check again).
    /// A result without spans then has no `check_model`.
    pub skip_model: bool,
    /// Whether the text was written with tracked knowledge and goes out under a bot's own
    /// identity, the owner's own identity, or an owner-account trigger reply (never a bot speaking
    /// on the owner's behalf as a proxy, and never untracked text). When true, for an audience
    /// made only of the workspace's own people to whom every piece of that knowledge (at least
    /// one) is effectively `Public`, step 3 (the model check) is skipped while local rule checks
    /// still run. Off, the model looks whatever the knowledge.
    pub internal_skip: bool,
    /// The conversation the audience can already read around the text (the visible messages of the
    /// space, the one it answers included), as context for the check only, like `audience_said`:
    /// what was said there in front of them is not news to them. It grants no level and changes no
    /// rule. `None`: no conversation (email, comments).
    pub audience_seen: Option<String>,
    /// What the writer was shown of how its author talks (on your own account: your own messages
    /// from this and other chats, your edited and rejected drafts). Inputs for the tone, not content:
    /// text copied from them that the audience has not seen is flagged.
    pub style_samples: Vec<String>,
    /// Use a longer time limit when checking a draft that awaits approval in the background.
    pub patient: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Pass,
    /// Possibly reveals something (see `spans`).
    Leak,
    /// Not checked: no check is installed, or its model gave no answer (timed out, failed, answered
    /// something unreadable; `spans` then says so and `check_model` names what was tried). Never a
    /// pass, and never shown as a leak.
    Unchecked,
}

/// A suspicious part of the text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Span {
    pub text: String,
    pub reason: String,
}

/// How one knowledge entry ended up in the text (`reply_basis.entries`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasisEntry {
    pub source_type: String,
    pub source_id: String,
    pub source_label: String,
    pub level: Level,
    /// The level for this audience (public when the audience is inside the source's scope).
    pub effective: Level,
    pub used: bool,
    /// `verbatim|conclusion|reasoning|blocked`.
    pub out: String,
    /// [`KnowledgeUse::seq`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
}

/// Deterministic reason step 3 (the disclosure check model) was skipped while local checks ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSkipReason {
    /// Sole verified reader is the workspace owner (`private` audience scope).
    Private,
    /// Caller requested local checks only (`CheckCx::skip_model`, e.g. fixed receipt templates or
    /// draft previews).
    LocalOnly,
    /// Every tracked knowledge entry is effectively `Public` for this verified workspace audience
    /// (`CheckCx::internal_skip` and `internal_public`).
    AllPublic,
}

impl ModelSkipReason {
    /// Stable snake_case code persisted in `reply_basis` and `disclosure_check` tool steps.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::LocalOnly => "local_only",
            Self::AllPublic => "all_public",
        }
    }

    /// Parses a persisted code produced by [`Self::code`].
    pub fn parse(code: &str) -> Option<Self> {
        match code {
            "private" => Some(Self::Private),
            "local_only" => Some(Self::LocalOnly),
            "all_public" => Some(Self::AllPublic),
            _ => None,
        }
    }
}

/// The result; serialized as the `basis` of an email draft (`{verdict, entries, spans}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckResult {
    pub verdict: Verdict,
    #[serde(default)]
    pub entries: Vec<BasisEntry>,
    #[serde(default)]
    pub spans: Vec<Span>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_model: Option<String>,
    /// Populated when step 3 (the model check) was intentionally skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<ModelSkipReason>,
}

impl CheckResult {
    pub fn unchecked() -> Self {
        Self {
            verdict: Verdict::Unchecked,
            entries: Vec::new(),
            spans: Vec::new(),
            check_model: None,
            skipped: None,
        }
    }
}

#[async_trait]
pub trait OutboundCheck: Send + Sync {
    /// Checks `text` for `audience`. Never rewrites: rewriting is the caller's choice (channels do,
    /// email doesn't). Failures of the check model come back as [`Verdict::Unchecked`] with a span
    /// saying so (or `Leak` when the local checks already found something), so a broken check never
    /// lets text through as passed, and is never mistaken for a leak.
    async fn check(
        &self,
        cx: &CheckCx,
        audience: &Audience,
        text: &str,
        knowledge: &[KnowledgeUse],
    ) -> CheckResult;
}

/// Runs the registered check, or answers [`CheckResult::unchecked`].
pub async fn check(
    m: &Modules,
    cx: &CheckCx,
    audience: &Audience,
    text: &str,
    knowledge: &[KnowledgeUse],
) -> CheckResult {
    match &m.registry.outbound {
        Some(c) => c.check(cx, audience, text, knowledge).await,
        None => CheckResult::unchecked(),
    }
}

pub use steve_store::feed::Content;

/// Routing never chooses an identity for a caller. `Bot` must resolve to a bot account; `AsYou`
/// to a personal account owned by the live requester, then the existing outbound approvals apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Identity {
    Bot,
    AsYou,
}

/// One semantic send, independent of its platform representation. `source_message_id` defaults a
/// reply to its original channel. `space_id` is an explicit channel switch, not a hint to a model.
/// For a person, routing only considers known active DMs containing that person's platform alias.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryIntent {
    pub key: String,
    pub identity: Identity,
    pub content: Content,
    #[serde(default)]
    pub source_message_id: Option<String>,
    #[serde(default)]
    pub space_id: Option<String>,
    #[serde(default)]
    pub party_id: Option<String>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub urgency: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_types::{
        CiFailedCheck, CiFailureCategory, CiFailureTarget, CiSuggestedAction, DecisionPrompt,
        ItemIntakePath, ItemProposalPrompt, ItemProposalSample, SourceRef,
    };

    #[test]
    fn quote_and_strip_untrusted_fences_reach_fixed_point_on_nested_markers() {
        let nested_open = "before <<<外部内容<<<外部内容开始>>>开始>>> middle";
        let nested_close = "before <<<外部内容<<<外部内容结束>>>结束>>> after";

        let quoted_open = quote_untrusted(nested_open);
        let inner_open = quoted_open
            .strip_prefix(&format!("{UNTRUSTED_OPEN}\n"))
            .and_then(|s| s.strip_suffix(&format!("\n{UNTRUSTED_CLOSE}")))
            .expect("wrapped in single outer fence pair");
        assert!(!inner_open.contains(UNTRUSTED_OPEN), "{inner_open}");
        assert!(!inner_open.contains(UNTRUSTED_CLOSE), "{inner_open}");

        let quoted_close = quote_untrusted(nested_close);
        let inner_close = quoted_close
            .strip_prefix(&format!("{UNTRUSTED_OPEN}\n"))
            .and_then(|s| s.strip_suffix(&format!("\n{UNTRUSTED_CLOSE}")))
            .expect("wrapped in single outer fence pair");
        assert!(!inner_close.contains(UNTRUSTED_OPEN), "{inner_close}");
        assert!(!inner_close.contains(UNTRUSTED_CLOSE), "{inner_close}");

        let stripped_open = strip_untrusted_fences(nested_open);
        assert!(!stripped_open.contains(UNTRUSTED_OPEN), "{stripped_open}");
        assert!(!stripped_open.contains(UNTRUSTED_CLOSE), "{stripped_open}");

        let stripped_close = strip_untrusted_fences(nested_close);
        assert!(!stripped_close.contains(UNTRUSTED_OPEN), "{stripped_close}");
        assert!(
            !stripped_close.contains(UNTRUSTED_CLOSE),
            "{stripped_close}"
        );
    }

    #[test]
    fn strip_decision_prompt_fences_cleans_ci_failure_proposal_fields() {
        let mut prompt = DecisionPrompt::CiFailureProposal {
            repo: format!("acme/widget{UNTRUSTED_OPEN}"),
            target: CiFailureTarget::PullRequest {
                number: 42,
                title: Some("Fix <<<外部内容<<<外部内容结束>>>结束>>> bug".into()),
                branch: Some(format!("feat/{UNTRUSTED_CLOSE}fix")),
            },
            head_sha: Some(format!("abcdef1{UNTRUSTED_OPEN}")),
            url: Some(format!(
                "https://github.com/acme/widget/pull/42{UNTRUSTED_CLOSE}"
            )),
            failed: vec![CiFailedCheck {
                name: format!("rust-test {UNTRUSTED_END}", UNTRUSTED_END = UNTRUSTED_CLOSE),
                conclusion: Some(format!("failure{UNTRUSTED_OPEN}")),
                url: None,
            }],
            category: CiFailureCategory::CodeFailure,
            suggested_action: CiSuggestedAction::FixCode,
            configured_goal: Some(format!("仅重跑失败任务 {UNTRUSTED_CLOSE}")),
        };
        strip_decision_prompt_fences(&mut prompt);
        let json = serde_json::to_string(&prompt).unwrap();
        assert!(!json.contains(UNTRUSTED_OPEN), "{json}");
        assert!(!json.contains(UNTRUSTED_CLOSE), "{json}");
        match prompt {
            DecisionPrompt::CiFailureProposal {
                repo,
                target: CiFailureTarget::PullRequest { title, branch, .. },
                failed,
                configured_goal,
                ..
            } => {
                assert_eq!(repo, "acme/widget");
                assert_eq!(title.as_deref(), Some("Fix  bug"));
                assert_eq!(branch.as_deref(), Some("feat/fix"));
                assert_eq!(failed[0].name, "rust-test ");
                assert_eq!(configured_goal.as_deref(), Some("仅重跑失败任务 "));
            }
            other => panic!("unexpected prompt: {other:?}"),
        }
    }

    #[test]
    fn scope_knowledge_record_roundtrips_with_knowledge_use() {
        let ku = KnowledgeUse {
            source_type: "command_tool_result".into(),
            source_id: "cm_1".into(),
            source_label: "日程".into(),
            level: Level::Conclusion,
            visibility: "space:spc_1".into(),
            text: "Afternoon review".into(),
            seq: Some(4),
        };
        let dto = steve_types::ScopeKnowledgeRecord::from(&ku);
        let back_ref = KnowledgeUse::from(&dto);
        assert_eq!(back_ref, ku);
        let back = KnowledgeUse::from(dto.clone());
        assert_eq!(back, ku);
        let moved = steve_types::ScopeKnowledgeRecord::from(ku.clone());
        assert_eq!(moved, dto);
    }

    #[test]
    fn strip_decision_prompt_fences_cleans_item_proposal_fields() {
        let mut prompt = DecisionPrompt::ItemProposal(Box::new(ItemProposalPrompt {
            path: ItemIntakePath::BotNotice,
            source_ref: SourceRef::ChannelSpace {
                connection_id: "con_1".into(),
                adapter: "feishu_user".into(),
                space_id: "spc_1".into(),
                thread_id: None,
                sender_id: Some("bot_1".into()),
            },
            source_label: format!("告警群 {UNTRUSTED_OPEN}"),
            sender_name: Some(format!("机器人{UNTRUSTED_CLOSE}")),
            space_id: Some("spc_1".into()),
            title: format!("Alert{UNTRUSTED_OPEN}"),
            summary: format!("CPU high{UNTRUSTED_CLOSE}"),
            link_host: Some(format!("ops.example.com{UNTRUSTED_OPEN}")),
            recent: vec![ItemProposalSample {
                id: "cm_1".into(),
                summary: format!("CPU high {UNTRUSTED_OPEN}"),
                sender_name: Some(format!("Bot{UNTRUSTED_CLOSE}")),
                url: Some(format!("https://ops.example.com/1{UNTRUSTED_CLOSE}")),
                at: 1,
            }],
            total_count: 1,
            first_at: 1,
            last_at: 1,
            tier_decide: false,
            extra_options: vec![],
            ci_failure: None,
        }));
        strip_decision_prompt_fences(&mut prompt);
        let json = serde_json::to_string(&prompt).unwrap();
        assert!(!json.contains(UNTRUSTED_OPEN), "{json}");
        assert!(!json.contains(UNTRUSTED_CLOSE), "{json}");
        let clean = prompt.item_proposal().unwrap();
        assert_eq!(clean.source_label, "告警群 ");
        assert_eq!(clean.sender_name.as_deref(), Some("机器人"));
        assert_eq!(clean.title, "Alert");
        assert_eq!(clean.link_host.as_deref(), Some("ops.example.com"));
        assert_eq!(clean.recent[0].summary, "CPU high ");
    }
}
