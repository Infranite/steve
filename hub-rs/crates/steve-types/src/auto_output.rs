//! Typed contracts for automated producer outputs, item origins, and daily digest rollups.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProducerKind {
    Digest,
    Schedule,
    Flow,
    Module,
}

impl ProducerKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Digest => "digest",
            Self::Schedule => "schedule",
            Self::Flow => "flow",
            Self::Module => "module",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "digest" => Some(Self::Digest),
            "schedule" => Some(Self::Schedule),
            "flow" => Some(Self::Flow),
            "module" => Some(Self::Module),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AudienceKind {
    Owner,
    Steve,
    External,
    Record,
}

impl AudienceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Steve => "steve",
            Self::External => "external",
            Self::Record => "record",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "owner" => Some(Self::Owner),
            "steve" => Some(Self::Steve),
            "external" => Some(Self::External),
            "record" => Some(Self::Record),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AskKind {
    Decide,
    Do,
    Know,
    None,
}

impl AskKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Decide => "decide",
            Self::Do => "do",
            Self::Know => "know",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "decide" => Some(Self::Decide),
            "do" => Some(Self::Do),
            "know" => Some(Self::Know),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AutoOutputSeverity {
    #[default]
    Normal,
    SecurityExposure,
}

impl AutoOutputSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::SecurityExposure => "security_exposure",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "normal" => Some(Self::Normal),
            "security_exposure" => Some(Self::SecurityExposure),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum InferredTodoKind {
    SelfCommitment,
    RequestToOwner,
    ApprovalWaiting,
}

impl InferredTodoKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SelfCommitment => "self_commitment",
            Self::RequestToOwner => "request_to_owner",
            Self::ApprovalWaiting => "approval_waiting",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "self_commitment" => Some(Self::SelfCommitment),
            "request_to_owner" => Some(Self::RequestToOwner),
            "approval_waiting" => Some(Self::ApprovalWaiting),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AutoOutput {
    pub id: String,
    pub producer_kind: ProducerKind,
    pub producer_id: String,
    pub audience_kind: AudienceKind,
    pub audience_ref: Option<String>,
    pub ask_kind: AskKind,
    pub due: Option<i64>,
    pub severity: AutoOutputSeverity,
    pub headline: String,
    pub source_conv: Option<String>,
    pub source_message_id: Option<String>,
    pub source_label: Option<String>,
    pub source_href: Option<String>,
    pub target_kind: Option<String>,
    pub target_id: Option<String>,
    pub parent_item_id: Option<String>,
    pub child_item_id: Option<String>,
    pub acted_at: Option<i64>,
    pub created: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemOriginView {
    pub kind: String,
    pub label: String,
    pub text: String,
    pub author: Option<String>,
    pub created: Option<i64>,
    pub href: Option<String>,
    pub schedule_id: Option<String>,
    pub schedule_name: Option<String>,
    pub backlog_count: Option<i64>,
    pub parent_item_id: Option<String>,
    pub batch_no: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DigestInputConv {
    pub conv: String,
    pub name: String,
    pub href: String,
    pub packets: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DigestRollupProgress {
    pub packets_done: i64,
    pub packets_leased: i64,
    pub packets_failed: i64,
    pub packets_waiting: i64,
    pub total_segments: i64,
    pub batch_count: i64,
    pub running_batches: i64,
    pub backlog_initial: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DigestRollupNeedsOwner {
    pub output_id: String,
    pub headline: String,
    pub ask_kind: AskKind,
    pub todo_id: Option<String>,
    pub todo_state: Option<String>,
    pub inferred_kind: Option<InferredTodoKind>,
    pub due: Option<i64>,
    pub due_quote: Option<String>,
    pub source_label: Option<String>,
    pub source_href: Option<String>,
    pub child_item_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DigestRollupExposure {
    pub output_id: String,
    pub headline: String,
    pub source_label: Option<String>,
    pub source_href: Option<String>,
    pub child_item_id: Option<String>,
    pub acted_at: Option<i64>,
    pub created: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DigestRollupRecorded {
    pub todos_count: i64,
    pub memories_count: i64,
    pub summaries_count: i64,
    pub segments_count: i64,
    pub changes_count: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DigestRollupChild {
    pub item_id: String,
    pub batch_no: i64,
    pub title: String,
    pub phase: String,
    pub outcome: Option<String>,
    pub packets_leased: i64,
    pub packets_done: i64,
    pub packets_failed: i64,
    pub todos_count: i64,
    pub changes_count: i64,
    pub inputs: Vec<DigestInputConv>,
    pub created: i64,
    pub updated: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DigestRollupAuditChange {
    pub id: String,
    pub op: String,
    pub target: String,
    pub packet_id: Option<String>,
    pub state: String,
    pub child_item_id: String,
    pub created: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DigestRollup {
    pub parent_item_id: String,
    pub flow_id: String,
    pub schedule_name: String,
    pub local_day: String,
    pub progress: DigestRollupProgress,
    pub exposures: Vec<DigestRollupExposure>,
    pub needs_owner: Vec<DigestRollupNeedsOwner>,
    pub recorded: DigestRollupRecorded,
    pub inputs: Vec<DigestInputConv>,
    pub children: Vec<DigestRollupChild>,
    pub audit_changes: Vec<DigestRollupAuditChange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DigestBatchSummary {
    pub child_item_id: String,
    pub parent_item_id: String,
    pub parent_title: String,
    pub flow_id: String,
    pub schedule_name: String,
    pub local_day: String,
    pub batch_no: i64,
    pub packets_leased: i64,
    pub packets_done: i64,
    pub packets_failed: i64,
    pub backlog_at_start: i64,
    pub todos_count: i64,
    pub changes_count: i64,
    pub inputs: Vec<DigestInputConv>,
    pub needs_owner: Vec<DigestRollupNeedsOwner>,
    pub exposures: Vec<DigestRollupExposure>,
    pub audit_changes: Vec<DigestRollupAuditChange>,
}
