//! Shared attention-candidate contract types re-exported from `steve-types` so external
//! `channel.v2` plugins and `steve-channel-conformance` stay aligned with Hub intake (`#1207`).

pub use steve_types::{
    AUTO_OUTPUT_MIN_ACT_RATE, AUTO_OUTPUT_REVIEW_WINDOW_DAYS, AttentionCandidate,
    AttentionRecordReason, AttentionSpec, AttentionSubmitOutcome, CandidateKind, CandidateType,
    CandidateTypeId, INFERRED_TODO_PER_SOURCE_PER_HOUR, SourceRef, TodoDue, TodoOrigin,
    TodoRequester, UpstreamState,
};
