//! Platform-neutral multi-turn conversation scope contracts, hashes, tool scopes,
//! knowledge DTOs, and deterministic instant reaction intents.

use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Level, WorkspaceId};

/// Domain separator for [`scope_hash`] preimages.
pub const SCOPE_HASH_DOMAIN: &str = "steve/conversation-scope/v1";
/// Domain separator for [`mutation_hash`] preimages.
pub const SCOPE_MUTATION_HASH_DOMAIN: &str = "steve/scope-mutation/v1";
/// Domain separator for [`ScopeKnowledgeRecord::entry_hash`] preimages.
pub const SCOPE_KNOWLEDGE_HASH_DOMAIN: &str = "steve/scope-knowledge/v1";

/// Canonical `container_id` for the Web main conversation (`messages.space = "steve"`).
pub const WEB_MAIN_CONTAINER_ID: &str = "steve";
/// Canonical `scope_key` for an IM private (`owner_only`) DM container scope.
pub const IM_DM_SCOPE_KEY: &str = "dm";
/// Reserved `scope_key` for the Web main conversation unclassified container scope.
pub const WEB_UNCLASSIFIED_SCOPE_KEY: &str = "unclassified";

/// Maximum control mutation hashes retained per scope (FIFO ring).
pub const MAX_SCOPE_MUTATION_HASHES: usize = 1024;
/// Maximum cumulative knowledge entries stored per `(scope_hash, generation)` or background task.
pub const MAX_KNOWLEDGE_RECORDS_PER_GENERATION: usize = 256;
/// Maximum hops followed when resolving `conversation_scopes.merged_into_scope_hash`.
pub const MAX_SCOPE_MERGE_HOPS: usize = 8;
/// Exact character length of short scope task reference codes (`ref_code`).
pub const SCOPE_REF_CODE_LEN: usize = 12;
/// Length in characters of lowercase hexadecimal SHA-256 digests (`scope_hash`, `mutation_hash`, `entry_hash`).
pub const SHA256_HEX_LEN: usize = 64;
/// Default concurrent running background tasks allowed per persistent conversation scope.
pub const DEFAULT_MAX_BACKGROUND_TASKS_PER_SCOPE: usize = 2;
/// Hard ceiling on concurrent running background tasks allowed per persistent conversation scope.
pub const MAX_BACKGROUND_TASKS_CEILING: usize = 8;
/// Maximum prompt length (Unicode scalar values) accepted when spawning a scope background task.
pub const MAX_TASK_PROMPT_CHARS: usize = 2_000;
/// Maximum outbound messages (replies, milestones, notices, final) permitted per foreground scope turn.
pub const MAX_MESSAGES_PER_TURN: i64 = 6;
/// Default maximum mid-turn milestone messages permitted per foreground scope turn.
pub const DEFAULT_MAX_MILESTONES_PER_TURN: i64 = 5;
/// Default maximum appended updates permitted per background scope task.
pub const DEFAULT_MAX_APPENDS_PER_TASK: i64 = 8;
/// Cumulative mid-turn disclosure check budget in milliseconds before non-final beats are deferred.
pub const TURN_DISCLOSURE_TOTAL_BUDGET_MS: u64 = 45_000;
/// Foreground `research` turn elapsed threshold in milliseconds before auto-promoting to a
/// background scope research task (#1276, part of #1262).
pub const AUTO_BACKGROUND_RESEARCH_MS: u64 = 10_000;
/// Minimum router confidence required before automatically routing a turn as `supplement`
/// (rule 5 in `steve-core::thread::decide`, #1276).
pub const CONFIDENCE_AUTO_SUPPLEMENT: f64 = 0.80;

/// Typed errors raised when spawning, inspecting, or stopping persistent scope background tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ScopeTaskError {
    CapExceeded,
    WorkspaceBusy { conflicting_ref: Option<String> },
    PromptTooLong,
    NotFound,
    NotRunning,
    InvalidWorkspaceKey,
    ScopeNotOpen,
    StaleGeneration,
    Unwired,
    Internal(String),
}

impl fmt::Display for ScopeTaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapExceeded => write!(f, "background task concurrency cap reached for scope"),
            Self::WorkspaceBusy {
                conflicting_ref: Some(ref_code),
            } => write!(f, "workspace is busy with running task {ref_code}"),
            Self::WorkspaceBusy {
                conflicting_ref: None,
            } => write!(f, "workspace is busy with another running task"),
            Self::PromptTooLong => {
                write!(f, "task prompt exceeds {MAX_TASK_PROMPT_CHARS} characters")
            }
            Self::NotFound => write!(f, "scope task not found"),
            Self::NotRunning => write!(f, "scope task is not running"),
            Self::InvalidWorkspaceKey => write!(f, "invalid canonical workspace key"),
            Self::ScopeNotOpen => write!(f, "conversation scope is not open"),
            Self::StaleGeneration => write!(f, "conversation scope generation is stale"),
            Self::Unwired => write!(f, "scope task port is not wired"),
            Self::Internal(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for ScopeTaskError {}

/// Typed validation errors for scope identifiers, hashes, and workspace lock keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeValidationError {
    EmptyPart { field: &'static str },
    WhitespaceOnly { field: &'static str },
    ControlChar { field: &'static str },
    InvalidHashLength { field: &'static str, len: usize },
    InvalidHashHex { field: &'static str },
    InvalidNodeId { field: &'static str },
    InvalidWorkspaceKey { field: &'static str },
    InvalidGeneration,
    InvalidGenerationSuffix { field: &'static str },
}

impl fmt::Display for ScopeValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPart { field } => write!(f, "{field} must not be empty"),
            Self::WhitespaceOnly { field } => write!(f, "{field} must not be whitespace-only"),
            Self::ControlChar { field } => {
                write!(f, "{field} must not contain control characters")
            }
            Self::InvalidHashLength { field, len } => {
                write!(
                    f,
                    "{field} must be {SHA256_HEX_LEN} hex characters, got {len}"
                )
            }
            Self::InvalidHashHex { field } => {
                write!(
                    f,
                    "{field} must be lowercase {SHA256_HEX_LEN}-char sha256 hex"
                )
            }
            Self::InvalidNodeId { field } => {
                write!(f, "{field} must not contain ':' or whitespace")
            }
            Self::InvalidWorkspaceKey { field } => {
                write!(
                    f,
                    "{field} must use canonical '<node_id>:<canonical_cwd>' with an absolute normalized path"
                )
            }
            Self::InvalidGeneration => {
                write!(
                    f,
                    "generation suffix requires generation >= 1 (generation 0 uses NULL)"
                )
            }
            Self::InvalidGenerationSuffix { field } => {
                write!(f, "{field} must be a canonical lowercase UUIDv4 string")
            }
        }
    }
}

impl std::error::Error for ScopeValidationError {}

/// Validates a non-empty, non-blank, control-character-free scope identifier component.
pub fn validated_scope_part<'a>(
    field: &'static str,
    value: &'a str,
) -> Result<&'a str, ScopeValidationError> {
    if value.is_empty() {
        return Err(ScopeValidationError::EmptyPart { field });
    }
    if value.trim().is_empty() {
        return Err(ScopeValidationError::WhitespaceOnly { field });
    }
    if value.chars().any(char::is_control) {
        return Err(ScopeValidationError::ControlChar { field });
    }
    Ok(value)
}

/// Validates a lowercase 64-character SHA-256 hex digest string.
pub fn validate_sha256_hex<'a>(
    field: &'static str,
    value: &'a str,
) -> Result<&'a str, ScopeValidationError> {
    if value.len() != SHA256_HEX_LEN {
        return Err(ScopeValidationError::InvalidHashLength {
            field,
            len: value.len(),
        });
    }
    if !value
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(ScopeValidationError::InvalidHashHex { field });
    }
    Ok(value)
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(SHA256_HEX_LEN);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn push_len_prefixed(buf: &mut Vec<u8>, part: &str) {
    buf.extend_from_slice(part.len().to_string().as_bytes());
    buf.push(b':');
    buf.extend_from_slice(part.as_bytes());
}

/// Surface hosting a conversation scope (`channel` for IM spaces, `web` for Web main topics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeSurface {
    Channel,
    Web,
}

impl ScopeSurface {
    pub const ALL: [Self; 2] = [Self::Channel, Self::Web];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Channel => "channel",
            Self::Web => "web",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == raw)
    }
}

/// Structural grouping inside a surface container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeKind {
    Container,
    Topic,
    ReplyTree,
}

impl ScopeKind {
    pub const ALL: [Self; 3] = [Self::Container, Self::Topic, Self::ReplyTree];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Container => "container",
            Self::Topic => "topic",
            Self::ReplyTree => "reply_tree",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == raw)
    }
}

/// Canonical typed identity for a platform-neutral conversation scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConversationScopeRef {
    pub workspace_id: WorkspaceId,
    pub surface: ScopeSurface,
    pub container_id: String,
    pub kind: ScopeKind,
    pub key: String,
}

impl ConversationScopeRef {
    /// Builds an `owner_only` IM DM scope (`container` / `"dm"`).
    pub fn im_dm(workspace_id: impl Into<WorkspaceId>, space_id: impl Into<String>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            surface: ScopeSurface::Channel,
            container_id: space_id.into(),
            kind: ScopeKind::Container,
            key: IM_DM_SCOPE_KEY.to_string(),
        }
    }

    /// Builds a native IM group topic scope (`topic` / `thread_id`).
    pub fn im_topic(
        workspace_id: impl Into<WorkspaceId>,
        space_id: impl Into<String>,
        thread_id: impl Into<String>,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            surface: ScopeSurface::Channel,
            container_id: space_id.into(),
            kind: ScopeKind::Topic,
            key: thread_id.into(),
        }
    }

    /// Builds an IM reply-tree scope (`reply_tree` / `root_msg_id`).
    pub fn im_reply_tree(
        workspace_id: impl Into<WorkspaceId>,
        space_id: impl Into<String>,
        root_msg_id: impl Into<String>,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            surface: ScopeSurface::Channel,
            container_id: space_id.into(),
            kind: ScopeKind::ReplyTree,
            key: root_msg_id.into(),
        }
    }

    /// Builds a Web main conversation matter topic scope (`web` / `"steve"` / `topic` / `matter_id`).
    pub fn web_topic(workspace_id: impl Into<WorkspaceId>, matter_id: impl Into<String>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            surface: ScopeSurface::Web,
            container_id: WEB_MAIN_CONTAINER_ID.to_string(),
            kind: ScopeKind::Topic,
            key: matter_id.into(),
        }
    }

    /// Builds the Web main conversation unclassified bucket scope.
    pub fn web_unclassified(workspace_id: impl Into<WorkspaceId>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            surface: ScopeSurface::Web,
            container_id: WEB_MAIN_CONTAINER_ID.to_string(),
            kind: ScopeKind::Container,
            key: WEB_UNCLASSIFIED_SCOPE_KEY.to_string(),
        }
    }

    /// Validates that every component of this scope reference is non-blank and free of control chars.
    pub fn validate(&self) -> Result<(), ScopeValidationError> {
        validated_scope_part("workspace_id", self.workspace_id.as_str())?;
        validated_scope_part("container_id", &self.container_id)?;
        validated_scope_part("key", &self.key)?;
        Ok(())
    }

    /// Computes the canonical domain-separated SHA-256 hex digest for this scope reference.
    pub fn scope_hash(&self) -> Result<String, ScopeValidationError> {
        scope_hash(self)
    }
}

/// Computes the domain-separated, UTF-8 byte-length-prefixed SHA-256 hex digest for `scope`.
pub fn scope_hash(scope: &ConversationScopeRef) -> Result<String, ScopeValidationError> {
    scope.validate()?;
    let mut buf = Vec::with_capacity(160);
    buf.extend_from_slice(SCOPE_HASH_DOMAIN.as_bytes());
    buf.push(0);
    push_len_prefixed(&mut buf, scope.workspace_id.as_str());
    push_len_prefixed(&mut buf, scope.surface.as_str());
    push_len_prefixed(&mut buf, &scope.container_id);
    push_len_prefixed(&mut buf, scope.kind.as_str());
    push_len_prefixed(&mut buf, &scope.key);
    Ok(sha256_hex(&buf))
}

/// Computes the replay-dedup digest for a scope control command (`/new`, `/clear`, `/task`),
/// hashing `(scope_hash, msg_key)` with domain separation and byte-length prefixes (never text).
pub fn mutation_hash(scope_hash_hex: &str, msg_key: &str) -> Result<String, ScopeValidationError> {
    let sh = validate_sha256_hex("scope_hash", scope_hash_hex)?;
    let mk = validated_scope_part("msg_key", msg_key)?;
    let mut buf = Vec::with_capacity(128);
    buf.extend_from_slice(SCOPE_MUTATION_HASH_DOMAIN.as_bytes());
    buf.push(0);
    push_len_prefixed(&mut buf, sh);
    push_len_prefixed(&mut buf, mk);
    Ok(sha256_hex(&buf))
}

fn is_canonical_lowercase_uuid_v4(value: &str) -> bool {
    const UUID_LEN: usize = 36;
    let bytes = value.as_bytes();
    if bytes.len() != UUID_LEN {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        match idx {
            8 | 13 | 18 | 23 => {
                if b != b'-' {
                    return false;
                }
            }
            14 => {
                if b != b'4' {
                    return false;
                }
            }
            19 => {
                if !matches!(b, b'8' | b'9' | b'a' | b'b') {
                    return false;
                }
            }
            _ => {
                if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
                    return false;
                }
            }
        }
    }
    true
}

/// Formats `<generation>-<uuid_v4>` for `conversation_scopes.suffix` when `generation >= 1`.
/// Requires `tail` to be a canonical hyphenated lowercase RFC 4122 UUIDv4 string.
pub fn format_generation_suffix(
    generation: i64,
    tail: &str,
) -> Result<String, ScopeValidationError> {
    if generation < 1 {
        return Err(ScopeValidationError::InvalidGeneration);
    }
    validated_scope_part("suffix_tail", tail)?;
    if !is_canonical_lowercase_uuid_v4(tail) {
        return Err(ScopeValidationError::InvalidGenerationSuffix {
            field: "suffix_tail",
        });
    }
    Ok(format!("{generation}-{tail}"))
}

fn validate_workspace_node_id(node_id: &str) -> Result<&str, ScopeValidationError> {
    let nid = validated_scope_part("node_id", node_id)?;
    if nid.contains(':') || nid.chars().any(char::is_whitespace) {
        return Err(ScopeValidationError::InvalidNodeId { field: "node_id" });
    }
    Ok(nid)
}

fn has_valid_canonical_segments(rest: &str, sep: char) -> bool {
    !rest
        .split(sep)
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

fn validate_canonical_cwd(canonical_cwd: &str) -> Result<&str, ScopeValidationError> {
    let cwd = validated_scope_part("canonical_cwd", canonical_cwd)?;
    let invalid = || ScopeValidationError::InvalidWorkspaceKey {
        field: "canonical_cwd",
    };
    if cwd.trim() != cwd {
        return Err(invalid());
    }
    let bytes = cwd.as_bytes();
    if bytes.first() == Some(&b'/') {
        if cwd == "/" {
            return Ok(cwd);
        }
        if cwd.ends_with('/') || !has_valid_canonical_segments(&cwd[1..], '/') {
            return Err(invalid());
        }
        return Ok(cwd);
    }
    if bytes.get(..2) == Some(b"\\\\") {
        if cwd.contains('/') || cwd.ends_with('\\') {
            return Err(invalid());
        }
        let rest = &cwd[2..];
        let mut parts = rest.split('\\');
        let (Some(server), Some(share)) = (parts.next(), parts.next()) else {
            return Err(invalid());
        };
        if server.is_empty()
            || server == "."
            || server == ".."
            || server.chars().any(char::is_whitespace)
            || share.is_empty()
            || share == "."
            || share == ".."
            || share.trim() != share
        {
            return Err(invalid());
        }
        if parts.any(|seg| seg.is_empty() || seg == "." || seg == "..") {
            return Err(invalid());
        }
        return Ok(cwd);
    }
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        if cwd.contains('/') {
            return Err(invalid());
        }
        if cwd.len() == 3 {
            return Ok(cwd);
        }
        if cwd.ends_with('\\') || !has_valid_canonical_segments(&cwd[3..], '\\') {
            return Err(invalid());
        }
        return Ok(cwd);
    }
    Err(invalid())
}

/// Formats a node-qualified `workspace_key` (`<node_id>:<canonical_cwd>`) for `worktree = 0` mutual exclusion.
pub fn format_workspace_key(
    node_id: &str,
    canonical_cwd: &str,
) -> Result<String, ScopeValidationError> {
    let nid = validate_workspace_node_id(node_id)?;
    let cwd = validate_canonical_cwd(canonical_cwd)?;
    Ok(format!("{nid}:{cwd}"))
}

/// Validates a node-qualified `workspace_key` (`<node_id>:<canonical_cwd>`), returning
/// `(node_id, canonical_cwd)` on success. Splits on the first `':'` to mirror
/// [`format_workspace_key`] while allowing `':'` inside Windows drive paths.
pub fn validate_workspace_key(value: &str) -> Result<(&str, &str), ScopeValidationError> {
    validated_scope_part("workspace_key", value)?;
    let Some((node_id, canonical_cwd)) = value.split_once(':') else {
        return Err(ScopeValidationError::InvalidWorkspaceKey {
            field: "workspace_key",
        });
    };
    let nid = validate_workspace_node_id(node_id)?;
    let cwd = validate_canonical_cwd(canonical_cwd)?;
    Ok((nid, cwd))
}

/// Audience boundary classification for an owner `/a` command turn, unified with channel disclosure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandBoundary {
    Private,
    Internal,
    External,
    Unknown,
}

impl CommandBoundary {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Internal => "internal",
            Self::External => "external",
            Self::Unknown => "unknown",
        }
    }

    pub const fn is_external_or_unknown(self) -> bool {
        matches!(self, Self::External | Self::Unknown)
    }
}

/// Effective tool exposure tier for an owner's `/a` command research turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandToolTier {
    /// Tier A: external or unverified group (when Tier C switch is off) — only this space's own
    /// history/thread/media tools (`steve_im_history`, `steve_im_thread`, `steve_im_media`).
    SpaceOnly,
    /// Tier B (verified private DM or verified-internal space) or Tier C (external/unknown when switch is on):
    /// read-only Steve tools and authorized read-only plugin connector operations in addition to
    /// this space's tools (plus read-only owner calendar tools when `cal.read` is enabled).
    FullReadOnly,
}

/// Live authorization snapshot for an owner's `/a` command turn answering a channel conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandToolScope {
    pub tier: CommandToolTier,
    pub boundary: CommandBoundary,
    pub space_disclosure: Level,
    pub ws: String,
    pub space_id: String,
    pub connection_id: String,
    pub user_id: String,
    pub owner_only: bool,
    pub has_cal_read: bool,
    pub external_or_unknown: bool,
}

/// Platform-neutral disclosure knowledge entry DTO stored per `(scope_hash, generation)` or task,
/// mirroring `steve_modules::outbound::KnowledgeUse` without pulling `steve-modules` into `steve-store`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeKnowledgeRecord {
    pub source_type: String,
    pub source_id: String,
    pub source_label: String,
    pub level: Level,
    /// The visibility code of the source (`workspace`, `private`, `team:<id>`, `space:<id>`).
    pub visibility: String,
    pub text: String,
    /// Index piece (`kb_chunks.seq`) of a retrieved hit, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
}

impl ScopeKnowledgeRecord {
    /// Computes the canonical content-addressable SHA-256 hex digest for deduplicating records.
    pub fn entry_hash(&self) -> String {
        let mut buf = Vec::with_capacity(256 + self.text.len());
        buf.extend_from_slice(SCOPE_KNOWLEDGE_HASH_DOMAIN.as_bytes());
        buf.push(0);
        push_len_prefixed(&mut buf, &self.source_type);
        push_len_prefixed(&mut buf, &self.source_id);
        push_len_prefixed(&mut buf, &self.source_label);
        push_len_prefixed(&mut buf, self.level.code());
        push_len_prefixed(&mut buf, &self.visibility);
        push_len_prefixed(&mut buf, &self.text);
        match self.seq {
            Some(seq) => {
                buf.push(1);
                push_len_prefixed(&mut buf, &seq.to_string());
            }
            None => buf.push(0),
        }
        sha256_hex(&buf)
    }
}

/// Pure platform-neutral intent for instant cosmetic acknowledgment reactions on accepted owner turns.
/// Never carries authorization, routing, or disclosure meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReactionIntent {
    Inspect,
    Action,
    Questioning,
    Approve,
    Thanks,
    Greeting,
}

impl ReactionIntent {
    pub const ALL: [Self; 6] = [
        Self::Inspect,
        Self::Action,
        Self::Questioning,
        Self::Approve,
        Self::Thanks,
        Self::Greeting,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inspect => "inspect",
            Self::Action => "action",
            Self::Questioning => "questioning",
            Self::Approve => "approve",
            Self::Thanks => "thanks",
            Self::Greeting => "greeting",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|i| i.as_str() == raw)
    }

    /// Standard Unicode emoji set for deterministic instant acknowledgment reactions (#1262).
    pub const fn emoji(self) -> &'static str {
        match self {
            Self::Inspect => "👀",
            Self::Action => "👌",
            Self::Questioning => "🤔",
            Self::Approve => "👍",
            Self::Thanks => "🙏",
            Self::Greeting => "👋",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_hash_is_domain_separated_and_length_prefixed() {
        let a = ConversationScopeRef::im_topic("ws_1", "spc:a", "b");
        let b = ConversationScopeRef::im_topic("ws_1", "spc", "a:b");
        let ha = scope_hash(&a).unwrap();
        let hb = scope_hash(&b).unwrap();
        assert_eq!(ha.len(), 64);
        assert_ne!(ha, hb);

        let c = ConversationScopeRef::im_reply_tree("ws_1", "ab", "c");
        let d = ConversationScopeRef::im_reply_tree("ws_1", "a", "bc");
        assert_ne!(scope_hash(&c).unwrap(), scope_hash(&d).unwrap());

        // Multibyte UTF-8 must use exact byte lengths cleanly without panicking.
        let utf8 = ConversationScopeRef::web_topic("ws_1", "事项_🚀");
        assert_eq!(utf8.scope_hash().unwrap().len(), 64);
    }

    #[test]
    fn scope_ref_validation_rejects_empty_whitespace_and_control_chars() {
        let cases = [
            ConversationScopeRef::im_dm("", "spc_1"),
            ConversationScopeRef::im_dm("ws_1", "   "),
            ConversationScopeRef::im_topic("ws_1", "spc_1", "th\n1"),
            ConversationScopeRef::web_topic("ws_1", "mat\0id"),
        ];
        for bad in cases {
            assert!(
                bad.validate().is_err(),
                "expected validation failure for {bad:?}"
            );
            assert!(bad.scope_hash().is_err());
        }
    }

    #[test]
    fn mutation_hash_validates_inputs_and_is_domain_separated() {
        let scope_h = ConversationScopeRef::im_dm("ws_1", "spc_1")
            .scope_hash()
            .unwrap();
        let m1 = mutation_hash(&scope_h, "om_123").unwrap();
        let m2 = mutation_hash(&scope_h, "om_123").unwrap();
        assert_eq!(m1, m2);
        assert_eq!(m1.len(), 64);
        assert_ne!(m1, scope_h);
        assert_ne!(m1, mutation_hash(&scope_h, "om_124").unwrap());

        assert!(matches!(
            mutation_hash("short", "om_123"),
            Err(ScopeValidationError::InvalidHashLength { .. })
        ));
        assert!(matches!(
            mutation_hash(&scope_h.to_ascii_uppercase(), "om_123"),
            Err(ScopeValidationError::InvalidHashHex { .. })
        ));
        assert!(matches!(
            mutation_hash(&scope_h, "\t"),
            Err(ScopeValidationError::WhitespaceOnly { .. })
        ));
    }

    #[test]
    fn command_tool_scope_and_knowledge_record_roundtrip_and_hash() {
        let scope = CommandToolScope {
            tier: CommandToolTier::FullReadOnly,
            boundary: CommandBoundary::External,
            space_disclosure: Level::Conclusion,
            ws: "default".into(),
            space_id: "spc_1".into(),
            connection_id: "con_1".into(),
            user_id: "usr_1".into(),
            owner_only: false,
            has_cal_read: true,
            external_or_unknown: true,
        };
        let encoded = serde_json::to_string(&scope).unwrap();
        let decoded: CommandToolScope = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, scope);

        let rec = ScopeKnowledgeRecord {
            source_type: "command_tool_result".into(),
            source_id: "run_1:1".into(),
            source_label: "日程工具".into(),
            level: Level::Reasoning,
            visibility: "private".into(),
            text: "10:00 sync".into(),
            seq: None,
        };
        let mut with_seq = rec.clone();
        with_seq.seq = Some(0);
        assert_ne!(rec.entry_hash(), with_seq.entry_hash());

        let mut diff_level = rec.clone();
        diff_level.level = Level::Public;
        assert_ne!(rec.entry_hash(), diff_level.entry_hash());
    }

    #[test]
    fn reaction_intent_emojis_and_workspace_key_validation() {
        let expected = [
            (ReactionIntent::Inspect, "👀"),
            (ReactionIntent::Action, "👌"),
            (ReactionIntent::Questioning, "🤔"),
            (ReactionIntent::Approve, "👍"),
            (ReactionIntent::Thanks, "🙏"),
            (ReactionIntent::Greeting, "👋"),
        ];
        for (intent, emoji) in expected {
            assert_eq!(intent.emoji(), emoji);
            assert_eq!(ReactionIntent::parse(intent.as_str()), Some(intent));
        }
        assert_eq!(
            format_workspace_key("nod_1", "/repo/steve").unwrap(),
            "nod_1:/repo/steve"
        );
        assert!(matches!(
            format_workspace_key("nod:1", "/repo/steve"),
            Err(ScopeValidationError::InvalidNodeId { .. })
        ));
    }

    #[test]
    fn validate_workspace_key_checks_node_and_cwd() {
        for (raw, expected_node, expected_cwd) in [
            ("nod_1:/", "nod_1", "/"),
            ("nod_1:/repo/steve", "nod_1", "/repo/steve"),
            (
                "nod_1:/srv/work/项目 空间/steve",
                "nod_1",
                "/srv/work/项目 空间/steve",
            ),
            ("nod_1:C:\\", "nod_1", "C:\\"),
            ("nod_1:C:\\repo\\steve", "nod_1", "C:\\repo\\steve"),
            ("nod_1:D:\\项目\\steve", "nod_1", "D:\\项目\\steve"),
            (
                "nod_1:\\\\fileserver\\share",
                "nod_1",
                "\\\\fileserver\\share",
            ),
            (
                "nod_1:\\\\fileserver\\share\\repo",
                "nod_1",
                "\\\\fileserver\\share\\repo",
            ),
        ] {
            assert_eq!(
                validate_workspace_key(raw).unwrap(),
                (expected_node, expected_cwd),
                "expected valid workspace_key: {raw:?}"
            );
            assert_eq!(
                format_workspace_key(expected_node, expected_cwd).unwrap(),
                raw
            );
        }
        for bad in [
            "",
            "   ",
            "/repo/a",
            ":/repo/a",
            "   :/repo/a",
            " nod_1:/repo/a",
            "nod_1 :/repo/a",
            "nod 1:/repo/a",
            "nod_1:",
            "nod_1:   ",
            "nod_1:\t\n",
            "nod_1: /repo/a",
            "nod_1:/repo/a ",
            "nod_1:/repo\na",
            "nod\0_1:/repo",
            "nod_1:relative/path",
            "nod_1:./repo",
            "nod_1:../repo",
            "nod_1:中文相对路径",
            "nod_1:/repo/.",
            "nod_1:/repo/..",
            "nod_1:/repo/../other",
            "nod_1:/repo/./sub",
            "nod_1://repo/a",
            "nod_1:/repo//a",
            "nod_1:/repo/a/",
            "nod_1:C:relative",
            "nod_1:C:/repo/steve",
            "nod_1:C:\\repo/steve",
            "nod_1:C:\\repo\\steve\\",
            "nod_1:C:\\\\repo\\steve",
            "nod_1:C:\\repo\\\\steve",
            "nod_1:C:\\repo\\..\\other",
            "nod_1:C:\\repo\\.\\sub",
            "nod_1:\\root-relative",
            "nod_1:\\\\server",
            "nod_1:\\\\server\\",
            "nod_1:\\\\\\share",
            "nod_1:\\\\server\\\\share",
            "nod_1:\\\\server\\share\\",
            "nod_1:\\\\server\\share/sub",
            "nod_1:\\\\server\\share\\..",
            "nod_1:\\\\server\\.",
            "nod_1:\\\\..\\share",
        ] {
            assert!(
                validate_workspace_key(bad).is_err(),
                "expected validate_workspace_key({bad:?}) to fail"
            );
        }
        assert!(format_workspace_key("nod_1", "/repo/a/").is_err());
        assert!(format_workspace_key(" nod_1", "/repo/a").is_err());
        assert!(format_workspace_key("nod_1", "relative").is_err());
    }

    #[test]
    fn format_generation_suffix_requires_positive_gen_and_lowercase_uuid_v4() {
        let valid = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(
            format_generation_suffix(1, valid).unwrap(),
            format!("1-{valid}")
        );
        assert_eq!(
            format_generation_suffix(42, "12345678-1234-4123-8123-123456789abc").unwrap(),
            "42-12345678-1234-4123-8123-123456789abc"
        );
        assert!(matches!(
            format_generation_suffix(0, valid),
            Err(ScopeValidationError::InvalidGeneration)
        ));
        assert!(matches!(
            format_generation_suffix(-1, valid),
            Err(ScopeValidationError::InvalidGeneration)
        ));
        for bad in [
            "",
            "   ",
            "uuid-gen-1",
            "550E8400-E29B-41D4-A716-446655440000", // uppercase hex
            "550e8400e29b41d4a716446655440000",     // missing hyphens
            "550e8400-e29b-11d4-a716-446655440000", // version 1, not 4
            "550e8400-e29b-41d4-7716-446655440000", // non-RFC4122 variant
            " 550e8400-e29b-41d4-a716-446655440000",
            "550e8400-e29b-41d4-a716-446655440000 ",
            "中文后缀",
        ] {
            assert!(
                format_generation_suffix(1, bad).is_err(),
                "expected format_generation_suffix(1, {bad:?}) to fail"
            );
        }
    }
}
