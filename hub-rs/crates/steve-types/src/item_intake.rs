//! Typed origin, source reference, and item-intake contracts (#1191).
//!
//! Every newly created item carries a required [`ItemOrigin`] (never [`Default`]), ensuring all
//! inferred traffic routes through the core intake gate rather than bypassing straight to `create`.

use serde::{Deserialize, Serialize};

use crate::view::CiFailureProposalData;

/// Rolling folding window (24 hours) for repeated inferred item proposals from the same source.
pub const ITEM_PROPOSAL_FOLD_WINDOW_MS: i64 = 24 * 3_600_000;

/// Wait timeout before an unacted inferred item proposal card expires silently.
/// Matches the 24-hour folding window so stale suggestions clear at the end of their fold window.
pub const ITEM_PROPOSAL_WAIT_MS: i64 = ITEM_PROPOSAL_FOLD_WINDOW_MS;

/// Maximum number of recent samples embedded directly on a folded item proposal card.
pub const ITEM_PROPOSAL_RECENT_MAX: usize = 5;

/// Hourly limit on newly opened item proposal cards from one fold key to prevent noisy floods.
pub const ITEM_PROPOSAL_MAX_PER_SOURCE_PER_HOUR: usize = 5;

/// Rolling rate-limit window (1 hour) paired with [`ITEM_PROPOSAL_MAX_PER_SOURCE_PER_HOUR`].
pub const ITEM_PROPOSAL_RATE_WINDOW_MS: i64 = 3_600_000;

/// `decisions.subject_type` for item-less inferred item proposal cards.
pub const ITEM_PROPOSAL_SUBJECT_TYPE: &str = "item_proposal";

/// Fixed proposal decision choice: approve and create the work item.
pub const ITEM_PROPOSAL_CHOICE_CREATE: &str = "create";

/// Fixed proposal decision choice: dismiss ("not needed") without creating an item or changing source settings.
pub const ITEM_PROPOSAL_CHOICE_DISMISS: &str = "dismiss";

/// Canonical participation mode for a channel space (`space_settings.participation_mode`).
///
/// Consolidates the prior overlapping `space_settings.muted` and `space_prefs.reply_as_you` switches
/// into a single source of truth shared across both personal (`mode=self`) and bot identities.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum ParticipationMode {
    /// Normal rules, flows, drafting/replying, and inferred-item intake apply.
    #[default]
    Active,
    /// Record-only: inbound messages are stored and enter digests, `/bot` still works, and on
    /// personal (`mode=self`) spaces starred alerts/handoffs still surface; all rules (including
    /// intent classification), flows, automated replies/drafts, and inferred-item intake (including
    /// bot notices) are suppressed.
    Record,
    /// Off: messages are stored and enter digests; only explicit `/bot` triggers run.
    Off,
}

impl ParticipationMode {
    pub const ALL: [ParticipationMode; 3] = [Self::Active, Self::Record, Self::Off];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Record => "record",
            Self::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.code() == s)
    }
}

/// How the intake gate handles inferred item candidates when a space is `realtime` + `active`
/// (`space_settings.item_intake`). Intentionally has no `never` variant: stopping automatic items is
/// owned by [`ParticipationMode::Record`] so only one "record-only" setting exists per space.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum ItemIntakeMode {
    /// Open or fold into an item-less `item_proposal` decision card until the owner approves.
    #[default]
    Propose,
    /// Create the inferred item immediately under the authorizing workspace owner's delegation.
    Direct,
}

impl ItemIntakeMode {
    pub const ALL: [ItemIntakeMode; 2] = [Self::Propose, Self::Direct];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Propose => "propose",
            Self::Direct => "direct",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|v| v.code() == s)
    }
}

/// Detection scope for bot messages on your own account (`space_prefs.bot_notices`).
/// Recording-only muting lives exclusively in [`ParticipationMode::Record`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum BotNotices {
    /// In a private chat with a bot, messages carrying an interactive action link become inferred
    /// item candidates; all other bot messages are only recorded.
    #[default]
    Auto,
    /// Every non-empty bot message in the space becomes an inferred item candidate.
    Item,
}

impl BotNotices {
    pub const ALL: [BotNotices; 2] = [Self::Auto, Self::Item];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Item => "item",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.code() == s)
    }
}

/// Detection path through which an inferred candidate entered the core intake gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ItemIntakePath {
    BotNotice,
    ChannelRule,
    FlowAction,
    MailTriage,
    GithubTemplate,
    ChatProposal,
}

impl ItemIntakePath {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BotNotice => "bot_notice",
            Self::ChannelRule => "channel_rule",
            Self::FlowAction => "flow_action",
            Self::MailTriage => "mail_triage",
            Self::GithubTemplate => "github_template",
            Self::ChatProposal => "chat_proposal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bot_notice" => Some(Self::BotNotice),
            "channel_rule" => Some(Self::ChannelRule),
            "flow_action" => Some(Self::FlowAction),
            "mail_triage" => Some(Self::MailTriage),
            "github_template" => Some(Self::GithubTemplate),
            "chat_proposal" => Some(Self::ChatProposal),
            _ => None,
        }
    }
}

/// Typed source reference resolved deterministically from the incoming message or event.
/// Drives source-setting reads, card folding/rate-limiting, scope supersession, and source-declared
/// quick-action options without hardcoding per-source policies in `steve-core`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceRef {
    ChannelSpace {
        connection_id: String,
        adapter: String,
        space_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        sender_id: Option<String>,
    },
    MailFolder {
        connection_id: String,
        adapter: String,
        folder_ext_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        thread_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        sender_addr: Option<String>,
    },
    GithubRepo {
        connection_id: String,
        repo_id: String,
        repo_full_name: String,
        event_type: String,
    },
    FlowSource {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        connection_id: Option<String>,
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        scope_ext_id: Option<String>,
    },
}

impl SourceRef {
    /// Deterministic connection identifier key used for per-source deduplication and hourly
    /// inferred to-do rate limits.
    pub fn connection_key(&self) -> &str {
        match self {
            Self::ChannelSpace { connection_id, .. }
            | Self::MailFolder { connection_id, .. }
            | Self::GithubRepo { connection_id, .. } => connection_id.as_str(),
            Self::FlowSource {
                connection_id,
                source,
                ..
            } => connection_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(source.as_str()),
        }
    }

    /// Bounded low-cardinality kind label used by metrics and UI badges.
    pub const fn source_kind(&self) -> &'static str {
        match self {
            Self::ChannelSpace { .. } => "chat",
            Self::MailFolder { .. } => "mail",
            Self::GithubRepo { .. } => "github",
            Self::FlowSource { .. } => "flow",
        }
    }

    /// Default folding bucket key for candidates sharing this source reference.
    pub fn fold_key(&self) -> String {
        match self {
            Self::ChannelSpace {
                space_id,
                sender_id,
                ..
            } => match sender_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(sender) => format!("chan:{space_id}:{sender}"),
                None => format!("chan:{space_id}"),
            },
            Self::MailFolder {
                connection_id,
                folder_ext_id,
                thread_id,
                sender_addr,
                ..
            } => match thread_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(thread) => format!("mail_thread:{connection_id}:{thread}"),
                None => match sender_addr
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(addr) => format!(
                        "mail:{connection_id}:{folder_ext_id}:{}",
                        addr.to_ascii_lowercase()
                    ),
                    None => format!("mail:{connection_id}:{folder_ext_id}"),
                },
            },
            Self::GithubRepo {
                repo_id,
                event_type,
                ..
            } => format!("gh:{repo_id}:{event_type}"),
            Self::FlowSource {
                source,
                scope_ext_id,
                ..
            } => format!("flow:{source}:{}", scope_ext_id.as_deref().unwrap_or("*")),
        }
    }

    /// Coarse configuration scope key used to supersede remaining open proposals when a source's own
    /// setting switches to record-only/muted.
    pub fn scope_key(&self) -> String {
        match self {
            Self::ChannelSpace { space_id, .. } => format!("space:{space_id}"),
            Self::MailFolder {
                connection_id,
                folder_ext_id,
                thread_id,
                ..
            } => match thread_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(thread) => format!("mail_thread:{thread}"),
                None => format!("mail_folder:{connection_id}:{folder_ext_id}"),
            },
            Self::GithubRepo {
                connection_id,
                repo_full_name,
                event_type,
                ..
            } => format!("gh_repo_event:{connection_id}:{repo_full_name}#{event_type}"),
            Self::FlowSource {
                source,
                scope_ext_id,
                ..
            } => format!("flow:{source}:{}", scope_ext_id.as_deref().unwrap_or("*")),
        }
    }
}

/// Explicit requester identity for items created by direct request rather than inferred intake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestedBy {
    Member { id: String },
    Schedule { flow_id: String },
    Automation { source: String },
}

/// Recorded proof of owner consent backing an [`ItemOrigin::Inferred`] item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InferredApproval {
    Proposal {
        proposal_id: String,
    },
    SourceDirect {
        source_ref: Box<SourceRef>,
        authorized_by: String,
    },
}

/// Required origin of every newly created item (`items.origin`). Intentionally does NOT implement
/// `Default` so callers must explicitly state whether an item is requested, approved-inferred, or derived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ItemOrigin {
    Requested { by: RequestedBy },
    Inferred { approval: InferredApproval },
    Derived { parent: String },
}

impl ItemOrigin {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Requested { .. } => "requested",
            Self::Inferred { .. } => "inferred",
            Self::Derived { .. } => "derived",
        }
    }
}

/// Result returned by the core intake gate (`intake::submit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum IntakeOutcome {
    Proposed { decision_id: String },
    Folded { decision_id: String },
    RateLimited,
    Muted,
    Created { item_id: String },
}

impl IntakeOutcome {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Proposed { .. } => "proposed",
            Self::Folded { .. } => "folded",
            Self::RateLimited => "rate_limited",
            Self::Muted => "muted",
            Self::Created { .. } => "created",
        }
    }
}

/// Bounded settlement labels for `steve_item_proposal_settled_total{choice}` to keep cardinality static.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemProposalSettledChoice {
    Create,
    Dismiss,
    SourceOption,
    SourceOptionCreate,
    Expired,
    Superseded,
}

impl ItemProposalSettledChoice {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Dismiss => "dismiss",
            Self::SourceOption => "source_option",
            Self::SourceOptionCreate => "source_option_create",
            Self::Expired => "expired",
            Self::Superseded => "superseded",
        }
    }
}

/// One source-specific quick action composed dynamically from the source plugin's capabilities
/// and current settings, attached directly to [`ItemProposalPrompt`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SourceDecisionOption {
    pub id: String,
    pub label: String,
    pub creates_item: bool,
    pub supersedes_scope: bool,
    pub requires_owner: bool,
}

/// One recent inferred sample folded into an [`ItemProposalPrompt`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemProposalSample {
    pub id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sender_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub url: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub at: i64,
}

/// Structured machine-authored payload for `DecisionPrompt::ItemProposal`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemProposalPrompt {
    pub path: ItemIntakePath,
    pub source_ref: SourceRef,
    pub source_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sender_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub space_id: Option<String>,
    pub title: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub link_host: Option<String>,
    #[serde(default)]
    pub recent: Vec<ItemProposalSample>,
    #[cfg_attr(test, ts(type = "number"))]
    pub total_count: u64,
    #[cfg_attr(test, ts(type = "number"))]
    pub first_at: i64,
    #[cfg_attr(test, ts(type = "number"))]
    pub last_at: i64,
    pub tier_decide: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_options: Vec<SourceDecisionOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ci_failure: Option<CiFailureProposalData>,
}

impl ItemProposalPrompt {
    /// Option IDs stored on the decision row in button display order.
    pub fn decision_options(&self) -> Vec<String> {
        let mut opts = vec![
            ITEM_PROPOSAL_CHOICE_CREATE.into(),
            ITEM_PROPOSAL_CHOICE_DISMISS.into(),
        ];
        for ext in &self.extra_options {
            if !opts.iter().any(|existing| existing == &ext.id) {
                opts.push(ext.id.clone());
            }
        }
        opts
    }

    /// Merges an incoming folded candidate from the same source key, keeping `recent` newest-first
    /// up to `max_recent` and remaining idempotent across duplicate sample IDs.
    pub fn merge_incoming(&self, incoming: &Self, max_recent: usize) -> Self {
        let mut out = self.clone();
        if !incoming.source_label.is_empty() {
            out.source_label = incoming.source_label.clone();
        }
        if incoming.sender_name.is_some() {
            out.sender_name = incoming.sender_name.clone();
        }
        if out.link_host.is_none() {
            out.link_host = incoming.link_host.clone();
        }
        if !incoming.title.is_empty() {
            out.title = incoming.title.clone();
        }
        if !incoming.summary.is_empty() {
            out.summary = incoming.summary.clone();
        }
        if !incoming.extra_options.is_empty() {
            out.extra_options = incoming.extra_options.clone();
        }
        out.tier_decide = self.tier_decide || incoming.tier_decide;
        if let (Some(prev_ci), Some(inc_ci)) = (&self.ci_failure, &incoming.ci_failure)
            && let Some(merged_ci) = prev_ci.merge_with(inc_ci)
        {
            out.ci_failure = Some(merged_ci);
        } else if out.ci_failure.is_none() {
            out.ci_failure = incoming.ci_failure.clone();
        }
        if !incoming.recent.is_empty() {
            let new_samples: Vec<ItemProposalSample> = incoming
                .recent
                .iter()
                .filter(|s| !self.recent.iter().any(|e| e.id == s.id))
                .cloned()
                .collect();
            if new_samples.is_empty() && incoming.ci_failure.is_none() {
                return out;
            }
            if !new_samples.is_empty() {
                let delta = if new_samples.len() == incoming.recent.len() {
                    incoming.total_count.max(new_samples.len() as u64)
                } else {
                    new_samples.len() as u64
                };
                out.total_count = self.total_count.saturating_add(delta);
                let mut combined = new_samples;
                combined.extend(self.recent.iter().cloned());
                combined.sort_by_key(|a| std::cmp::Reverse(a.at));
                combined.truncate(max_recent.max(1));
                out.recent = combined;
            }
        } else {
            out.total_count = self.total_count.saturating_add(incoming.total_count.max(1));
        }
        out.first_at = self.first_at.min(incoming.first_at);
        out.last_at = self.last_at.max(incoming.last_at);
        out
    }

    /// Deterministic human- and agent-readable summary derived strictly from structured fields.
    pub fn render_draft(&self) -> String {
        let who = if !self.source_label.is_empty() {
            self.source_label.as_str()
        } else if let Some(name) = self.sender_name.as_deref().filter(|s| !s.is_empty()) {
            name
        } else {
            self.path.as_str()
        };
        let mut out = if self.total_count <= 1 {
            if !self.title.is_empty() {
                format!("{who}：{}", self.title)
            } else {
                format!("来自 {who} 的事项提议")
            }
        } else {
            format!("来自 {who} 的同类事项提议（共 {} 条）", self.total_count)
        };
        if !self.summary.is_empty() && self.total_count <= 1 {
            let s = self.summary.trim();
            if !s.is_empty() && s != self.title.trim() {
                out.push_str(&format!("\n{s}"));
            }
        }
        if let Some(ref host) = self.link_host {
            out.push_str(&format!("\n链接域名：{host}"));
        }
        for sample in &self.recent {
            let line = sample.summary.trim();
            match (&sample.url, line.is_empty()) {
                (Some(url), false) => out.push_str(&format!("\n- {line} ({url})")),
                (Some(url), true) => out.push_str(&format!("\n- {url}")),
                (None, false) => out.push_str(&format!("\n- {line}")),
                (None, true) => {}
            }
        }
        if (self.total_count as usize) > self.recent.len() {
            out.push_str(&format!(
                "\n\n仅展示最近 {} 条，共 {} 条。",
                self.recent.len(),
                self.total_count
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::SourceRef;

    #[test]
    fn mail_folder_fold_key_prefers_thread_then_scoped_sender_then_folder() {
        let with_thread_a = SourceRef::MailFolder {
            connection_id: "con_1".into(),
            adapter: "gmail".into(),
            folder_ext_id: "INBOX".into(),
            thread_id: Some(" thr_123 ".into()),
            sender_addr: Some("Alice@Example.COM".into()),
        };
        assert_eq!(with_thread_a.fold_key(), "mail_thread:con_1:thr_123");

        let with_thread_other_sender = SourceRef::MailFolder {
            connection_id: "con_1".into(),
            adapter: "gmail".into(),
            folder_ext_id: "INBOX".into(),
            thread_id: Some("thr_123".into()),
            sender_addr: Some("bob@example.com".into()),
        };
        assert_eq!(
            with_thread_a.fold_key(),
            with_thread_other_sender.fold_key()
        );

        let with_thread_other_conn = SourceRef::MailFolder {
            connection_id: "con_2".into(),
            adapter: "gmail".into(),
            folder_ext_id: "INBOX".into(),
            thread_id: Some("thr_123".into()),
            sender_addr: Some("alice@example.com".into()),
        };
        assert_eq!(
            with_thread_other_conn.fold_key(),
            "mail_thread:con_2:thr_123"
        );
        assert_ne!(with_thread_a.fold_key(), with_thread_other_conn.fold_key());

        let blank_thread_with_sender = SourceRef::MailFolder {
            connection_id: "con_1".into(),
            adapter: "imap".into(),
            folder_ext_id: "INBOX".into(),
            thread_id: Some("   ".into()),
            sender_addr: Some(" Alice@Example.COM ".into()),
        };
        assert_eq!(
            blank_thread_with_sender.fold_key(),
            "mail:con_1:INBOX:alice@example.com"
        );

        let no_thread_other_folder = SourceRef::MailFolder {
            connection_id: "con_1".into(),
            adapter: "imap".into(),
            folder_ext_id: "Alerts".into(),
            thread_id: None,
            sender_addr: Some("alice@example.com".into()),
        };
        assert_eq!(
            no_thread_other_folder.fold_key(),
            "mail:con_1:Alerts:alice@example.com"
        );
        assert_ne!(
            blank_thread_with_sender.fold_key(),
            no_thread_other_folder.fold_key()
        );

        let no_sender = SourceRef::MailFolder {
            connection_id: "con_1".into(),
            adapter: "imap".into(),
            folder_ext_id: "INBOX".into(),
            thread_id: None,
            sender_addr: Some("  ".into()),
        };
        assert_eq!(no_sender.fold_key(), "mail:con_1:INBOX");
    }
}
