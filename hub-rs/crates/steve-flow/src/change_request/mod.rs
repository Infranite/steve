//! Platform-neutral automated change-request (PR/MR) review, rework, and merge engine.

pub mod actions;
pub mod api;
pub mod error;
pub mod events;
pub mod host;
pub mod pre_merge;
pub mod reviewer;
pub mod skill;
pub mod template;
pub mod verdict;

pub use error::ChangeRequestError;
pub use events::{
    AUTOMATION_SOURCE_FOLLOWUP, AUTOMATION_SOURCE_REVIEW, AUTOMATION_SOURCE_REWORK, CHECKS_FAILED,
    CHECKS_PASSED, CLOSED, ChangeRequestEventPayload, ESCALATION_SUBJECT_TYPE,
    FOLLOWUP_SOURCE_LABEL, MAX_PRE_MERGE_FILE_BYTES, MAX_REWORK_ROUNDS, MERGED,
    REVIEW_SOURCE_LABEL, REWORK_SOURCE_LABEL, SOURCE, UPDATED,
};
pub use host::{
    BranchCiHealth, BranchComparison, ChangeRequestAuthorAssociation, ChangeRequestComment,
    ChangeRequestHost, ChangeRequestHosts, LinkedItemInfo, LiveChangeRequest, MergeMethod,
    MergeOutcome, MergeRequest, PostedComment, RepoReviewConfig, UpdateBranchOutcome,
};
pub use reviewer::{
    REVIEW_SPECIALTIES, ReviewerCandidate, ReviewerSelectionError, SelectedReviewer,
    select_reviewer_bot,
};
pub use skill::{
    DEFAULT_PR_REVIEW_SKILL, DEFAULT_REVIEW_SKILL_DESCRIPTION, DEFAULT_REVIEW_SKILL_NAME,
    ResolvedReviewSkill, resolve_review_skill,
};
pub use template::review_merge_graph;
