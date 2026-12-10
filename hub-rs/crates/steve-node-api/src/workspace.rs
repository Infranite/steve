//! Working directories, git, commands and files on a Node. The Hub decides when to prepare, tidy,
//! merge or publish; the Node returns facts and applies an action only when its preconditions still
//! hold. No arbitrary git argv, no decision (merge or rebase, resolve a conflict, delete a branch).

use serde::{Deserialize, Serialize};

use crate::ids::*;
use crate::run::{ExecutionPolicy, Limits, PathRef, WorkspaceRef};

/// A place under one of the Node's allowed roots.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RootPath {
    pub root: RootId,
    pub rel: RelPath,
}

/// Hard cap on simultaneously existing git worktrees per repository so runaway items or
/// unclosed PR worktrees cannot exhaust host disk space or git metadata.
pub const MAX_CONCURRENT_WORKTREES_PER_REPO: usize = 12;

/// Maximum concurrent shared review checkouts per repository; review branches switch in-place
/// inside the shared checkout to reuse `CARGO_TARGET_DIR` and incremental build artifacts.
pub const MAX_CONCURRENT_REVIEW_WORKTREES_PER_REPO: usize = 1;

/// Subdirectory under `worktrees` storing per-repository shared review checkouts and build caches.
pub const REVIEW_WORKTREES_SUBDIR: &str = ".review";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PrepareKind {
    /// Work in the directory itself.
    Existing { dir: RootPath },
    /// A fresh scratch directory owned by the Node.
    Scratch,
    /// A worktree of `repository` on `branch` (created from `base` when the branch is new), at
    /// `at` when given (a directory that need not exist yet, under a read-write root; one that is
    /// there already is adopted only if it is that worktree), else where the Node keeps its own.
    /// When `review` is true, checks out in the per-repository shared review working copy and shares
    /// toolchain build directories (`CARGO_TARGET_DIR`) across branches/PRs.
    Worktree {
        repository: RootPath,
        branch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<RootPath>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        review: bool,
    },
    /// A standalone Git checkout created on the Node from a protected bare mirror of `remote_url`,
    /// checked out on `branch` (created from `base` or the remote default branch).
    /// Capability-gated behind [`crate::FEATURE_REMOTE_GIT_WORKSPACE`].
    RemoteGit {
        remote_url: String,
        branch: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prepare {
    /// The Hub's stable id of what the workspace is for, namespaced (`item:it_3f2a…`, not the visible
    /// `ST-12`). Preparing again with the same resource and the same kind gives the same workspace;
    /// with another kind, repository or branch it is a conflict.
    pub resource: String,
    pub kind: PrepareKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceView {
    pub workspace: WorkspaceRef,
    pub revision: Revision,
    /// Exists and is writable.
    pub usable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// What to show a person ("~/code/steve/.worktrees/ST-12"); never an address.
    pub display: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tidy {
    pub workspace: WorkspaceRef,
    pub expected: Revision,
    pub keep_branch: bool,
}

/// Which facts to collect, in one round trip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitQuery {
    pub workspace: WorkspaceRef,
    /// Refs to resolve (`HEAD`, `main`, `origin/main`).
    #[serde(default)]
    pub refs: Vec<String>,
    /// Pairs to compute the merge base of and the commits between.
    #[serde(default)]
    pub ranges: Vec<(String, String)>,
    /// Whether to fetch first (a network call on the Node).
    #[serde(default)]
    pub fetch: bool,
    /// Further reads, answered in [`GitFacts::reads`] in the same order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<GitRead>,
    /// Leave the working tree out: no status scan, `dirty` is false and the revision is HEAD and
    /// the branch only (never equal to one with the tree in it). For reads that never look at the
    /// tree, such as a preview of a commit or a branch. A Node that does not know it scans as
    /// before (a fuller revision, never a wrong one). A full `git status` is the slow part of a query
    /// that only asks for refs or reads.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub heads_only: bool,
}

/// Maximum changed file summary entries returned by one [`GitRead::DiffSummary`] read.
/// Shared between Hub and Node so wire frames and workbench rendering stay bounded in lockstep.
pub const GIT_DIFF_SUMMARY_MAX_FILES: u32 = 500;

/// Maximum commit entries returned by one [`GitRead::Log`] read for branch inspection.
/// Shared between Hub and Node so Hub requests and Node clamping never drift apart.
pub const GIT_LOG_MAX_COMMITS: u32 = 200;

/// A commit range: `from..to`, or everything reachable from `to` when `from` is `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevRange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub to: String,
}

/// One read-only git question. Each kind is a fixed command on the Node; there is no free argv.
/// `max` bounds what comes back (bytes of content, or entries of a log).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GitRead {
    /// A file at `rev` (`rev:path`), or with no path the commit itself (message, stat and patch).
    /// A `rev` that names no commit answers a `Blob` with `found: false`, with or without a path.
    Show {
        rev: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<RelPath>,
        max: u32,
    },
    /// Commits of `range`, newest first, at most `max`.
    Log { range: RevRange, max: u32 },
    /// Stat and patch of `range`, the patch cut at `max` bytes.
    Diff { range: RevRange, max: u32 },
    /// Bounded per-file summary (path, status, added/removed, binary) of `range`, plus exact totals.
    /// Capability-gated behind [`crate::FEATURE_GIT_BOUNDED_DIFF`].
    DiffSummary { range: RevRange, max_files: u32 },
    /// Bounded unified diff of one file (`path`, optional `old_path` for renames) across `range`.
    /// Capability-gated behind [`crate::FEATURE_GIT_BOUNDED_DIFF`].
    FileDiff {
        range: RevRange,
        path: RelPath,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_path: Option<RelPath>,
        max: u32,
    },
    /// Whether `ancestor` is an ancestor of (or equal to) `of`.
    IsAncestor { ancestor: String, of: String },
    /// The working tree's changes (what `status --porcelain` lists).
    Status,
    /// The tree the working directory would commit as, untracked files included, without
    /// touching the index (it changes whenever the content does).
    Fingerprint,
    /// Whether `rel` is ignored, and whether anything under it is tracked.
    TrackedIgnored { rel: RelPath },
    /// The paths that differ between two trees or commits (`diff --name-only`), at most `max`.
    ChangedPaths { from: String, to: String, max: u32 },
    /// The commit on `onto` that brought `commit`'s change in: `commit` itself when it is on
    /// `onto`, the rebased copy of its last commit, or a squash of all of its own. What the Node
    /// has locally (fetch first).
    Landed { commit: String, onto: String },
    /// The tags `remote` has and the commits they point at (annotated tags peeled), as the remote
    /// says (`ls-remote`): a network call, under the fetch deadline.
    RemoteTags { remote: String },
    /// The URL `remote` is configured with (`insteadOf` not applied), never with credentials.
    RemoteUrl { remote: String },
    /// The repository's default branch name (`origin/HEAD`, `init.defaultBranch`, or `main`/`master`).
    DefaultBranch,
    /// Deterministic unpushed-commit and landed status for a local branch (`refs/heads/<branch>`).
    /// Capability-gated behind [`crate::FEATURE_GIT_UNPUSHED`].
    BranchUnpushed {
        branch: String,
        max_commits: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_branch: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub sha: String,
    pub subject: String,
    pub author: String,
    pub time: Timestamp,
    /// The hash as git abbreviates it in this repository (`%h`: its length grows with the
    /// repository and follows `core.abbrev`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abbrev: Option<String>,
    /// The full message, for a single commit's `Show`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusEntry {
    pub path: RelPath,
    /// The two porcelain status letters (`" M"`, `"??"`, `"UU"`).
    pub code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitFileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffFileSummary {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub status: GitFileChangeKind,
    pub added: u32,
    pub removed: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
}

/// The answer to one [`GitRead`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GitAnswer {
    /// `Show` with a path: a missing file at that revision is `found: false`. Also `Show` without
    /// a path of a revision that names no commit.
    Blob {
        found: bool,
        #[serde(with = "crate::blob::hexbytes")]
        bytes: Vec<u8>,
        truncated: bool,
    },
    /// `Show` without a path.
    Commit {
        commit: CommitInfo,
        stat: String,
        patch: String,
        truncated: bool,
    },
    Log {
        commits: Vec<CommitInfo>,
        truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u32>,
    },
    Diff {
        stat: String,
        patch: String,
        truncated: bool,
    },
    DiffSummary {
        files: Vec<GitDiffFileSummary>,
        total_files: u32,
        omitted_files: u32,
        total_added: u64,
        total_removed: u64,
        truncated: bool,
        /// True when the target branch had commits of its own that are already ancestors of `from`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        merged: bool,
    },
    FileDiff {
        found: bool,
        status: GitFileChangeKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_path: Option<String>,
        added: u32,
        removed: u32,
        binary: bool,
        patch: String,
        truncated: bool,
    },
    IsAncestor {
        yes: bool,
    },
    Status {
        entries: Vec<StatusEntry>,
        /// True when `entries` was truncated by the git output cap or wire-frame budget.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        /// Exact entry count before wire-frame trimming (`None` if git stdout itself hit its cap or from an older Node).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u32>,
    },
    Fingerprint {
        tree: String,
        /// The item's own change in that tree: where its branch left the default branch (the
        /// nearest of the remote's and the local one) and the patch id of the diff from there
        /// (`-` for none). The same change rebased keeps its patch id. `None`: no such base.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        own: Option<OwnChange>,
    },
    TrackedIgnored {
        ignored: bool,
        tracked: bool,
    },
    ChangedPaths {
        paths: Vec<String>,
        truncated: bool,
    },
    /// `commit: None`: the change is not on `onto`.
    Landed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
    /// `(name, commit)` pairs, in the remote's order.
    RemoteTags {
        tags: Vec<(String, String)>,
    },
    /// `None`: no such remote.
    RemoteUrl {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// The repository's resolved default branch (`trunk`, `main`, `origin/trunk`, …), or `None`.
    DefaultBranch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    /// Deterministic answer to [`GitRead::BranchUnpushed`].
    BranchUnpushed {
        branch_exists: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_sha: Option<String>,
        has_remotes: bool,
        unpushed_commits: u32,
        landed_on_default: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_branch: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        commits: Vec<CommitInfo>,
        files_changed: u32,
        insertions: u64,
        deletions: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        changed_files: Vec<String>,
    },
}

/// See [`GitAnswer::Fingerprint`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnChange {
    pub base: String,
    pub patch: String,
}

/// A read with its answer and the commit it was answered at: the resolved `rev` of a `Show`, the
/// resolved `to` of a range, HEAD for the working-tree reads. A later decision checks it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitReadFact {
    pub read: GitRead,
    pub observed: String,
    pub answer: GitAnswer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeFacts {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_base: Option<String>,
    /// Commits of `to` that `from` lacks (`from..to`).
    pub ahead: u32,
    /// Commits of `from` that `to` lacks (`to..from`).
    pub behind: u32,
    /// Files both sides touched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlap: Vec<RelPath>,
    /// Would merging conflict, and where.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<RelPath>,
}

/// What git says, with the revision it was observed at (an apply checks it again).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFacts {
    /// Changes whenever HEAD or any ref (branches, remote-tracking refs, tags) moves.
    pub revision: Revision,
    pub head: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub dirty: bool,
    #[serde(default)]
    pub refs: Vec<(String, Option<String>)>,
    #[serde(default)]
    pub ranges: Vec<RangeFacts>,
    /// The answers to [`GitQuery::reads`], in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reads: Vec<GitReadFact>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GitAction {
    /// Rebases the branch checked out in the workspace onto `onto`. On a conflict the Node aborts
    /// the rebase (the worktree as before) and the operation fails with `conflict`, its detail the
    /// conflicting paths one per line; uncommitted changes to tracked files fail it with `busy`.
    Rebase { onto: String },
    /// Pushes the local `branch` (which must be at `expected_local`) to the same branch at `url`.
    /// `expected_remote` is the remote ref's sha the push may replace, whatever it is (a lease);
    /// `None` is a plain push, which the remote takes as a new branch or a fast-forward only. The
    /// push runs from a throwaway repository that borrows the workspace's objects, with no system
    /// or global git config: the workspace's own config (hooks, `insteadOf`, credential helpers)
    /// plays no part.
    Push {
        remote: String,
        branch: String,
        expected_remote: Option<String>,
        /// The canonical target (`https://github.com/owner/name.git`), pushed to directly: what
        /// the repository's own remote config says never redirects it.
        url: String,
        /// `owner/name` the workspace's `remote` must point at, or the push is refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_must_be: Option<String>,
        expected_local: String,
        /// The credential, taken from [`crate::ports::HubSecrets`] for this one push and handed to
        /// git as an HTTP header ([`SecretDelivery::Header`]); never on argv, never on disk.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth: Option<SecretRef>,
        /// The branch at `url` it goes to, when not `branch` itself (the merge queue's batch
        /// branch for a pull request); `expected_remote` is that branch's. Only on the Hub's own
        /// Node for now.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_branch: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitApply {
    pub workspace: WorkspaceRef,
    /// The revision of the [`GitFacts`] the decision was made on (refs, index, dirty state).
    pub expected: Revision,
    pub expected_head: String,
    pub action: GitAction,
}

/// A secret delivered for one operation over the non-persistent channel; never its bytes here. The
/// Node takes the bytes with [`crate::ports::HubSecrets::take`] under the operation's id, once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRef {
    pub id: String,
    pub how: SecretDelivery,
}

/// How the process gets the secret. `File` writes a temporary file: a Node offers it only when it
/// says so in its capabilities (`secret-file`), and the Hub allows it only for Nodes it trusts with
/// that (the Hub's own machine, for now).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SecretDelivery {
    Env {
        name: String,
    },
    Stdin,
    File {
        env: String,
    },
    /// An HTTP header for git (`name: <the secret>`), passed through git's environment config
    /// like `Env`: only for [`GitAction::Push`].
    Header {
        name: String,
    },
}

/// The bytes of a secret on their way to the one operation that uses them. Never printed: `Debug`
/// shows its length only; wiped on drop.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretBytes(#[serde(with = "crate::blob::hexbytes")] Vec<u8>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        SecretBytes(bytes)
    }
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

/// The bytes are wiped when it goes.
impl Drop for SecretBytes {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SecretBytes(<{} bytes>)", self.0.len())
    }
}

/// How the Node constructs the base environment of an [`ExecSpec`] before layering
/// [`ExecSpec::env`] and [`ExecSpec::secrets`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecEnvMode {
    /// Inherit the Node's baseline environment (or `fresh_env()` when confined at level 2),
    /// with Hub-only upgrade control tokens removed. Only permitted for confined (`unsandboxed: false`)
    /// execution.
    Inherit,
    /// Clear the process environment (`env_clear()`), keeping only the explicit minimal POSIX
    /// baseline (`PATH`, `HOME`, `USER`, `LOGNAME`, `LANG`, `LC_ALL`, `TMPDIR`, `TZ`) plus
    /// `ExecSpec::env` and `ExecSpec::secrets`. Hub/Node secrets (`steve.env`, provider keys,
    /// tokens) are never inherited. Required whenever `unsandboxed` is `true`.
    Minimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecSpec {
    pub workspace: WorkspaceRef,
    /// `sh -c` text, run in the workspace (or `cwd` inside it).
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<RelPath>,
    pub policy: ExecutionPolicy,
    /// `limits.deadline` is the deadline: past it the whole process group is killed.
    pub limits: Limits,
    /// Plain environment for the command (never a secret: those go in `secrets`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<SecretRef>,
    /// Explicitly run outside the Node's OS sandbox (`steve-confine`).
    /// Defaults to `false` so all ordinary `exec` operations remain confined.
    /// Setting `true` requires `policy.sandbox == SandboxRequirement::None`,
    /// `policy.permissions == PermissionMode::FullAccess`, and `env_mode == ExecEnvMode::Minimal`,
    /// enforced against the Node's ceiling.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsandboxed: bool,
    /// Explicit base environment isolation mode (no default; callers must state `minimal` or
    /// `inherit`).
    pub env_mode: ExecEnvMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: Option<i32>,
    /// Bounded.
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInfo {
    pub path: RelPath,
    pub is_dir: bool,
    pub size: u64,
    /// Changes when the file does (mtime + size, or a hash).
    pub version: Revision,
    /// When it was last modified, as the Node's filesystem says (what a knowledge folder compares
    /// with size to tell a changed file). `None`: the Node does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime: Option<Timestamp>,
    /// Over the scan's `max_file_bytes`: listed, so it is not taken for gone, but not to be read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub too_big: bool,
}

/// A file on a Node: inside a workspace, or under an allowed root read as is (a knowledge folder,
/// never made a workspace).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "in", rename_all = "snake_case")]
pub enum FileAddress {
    Workspace(PathRef),
    Root(RootPath),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRead {
    pub path: FileAddress,
    /// `None` reads whatever is there; otherwise a changed file answers `conflict` (read again).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<Revision>,
    pub offset: u64,
    pub max: u32,
}

/// Strict delivery snapshot chunk. Every chunk names the same size and revision; callers must
/// pin `FileRead::expected` after the first chunk and require exact offsets, length and EOF.
/// Unlike `read_file`, no symlink or multiply-linked file is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryChunk {
    pub size: u64,
    pub version: Revision,
    pub chunk: crate::blob::ReadChunk,
}

/// A best-effort request from the Node's transcript normalizer, not a harness tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyCapture {
    pub execution: crate::common::ExecutionRef,
    pub markdown: String,
}

pub const MAX_REPLY_CAPTURE: usize = 32 * 1024;

/// A delivery from the current accepted turn. The Node resolves absolute or relative input
/// against its captured workspace, never a Hub path or a caller-selected root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionDeliveryRead {
    pub execution: crate::common::ExecutionRef,
    pub workspace: WorkspaceRef,
    pub location: String,
    /// Automatic reads forbid sensitive paths and overlapping workspace ownership.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reply: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<Revision>,
    pub offset: u64,
    pub max: u32,
}

/// A file produced by one accepted execution. Unlike a general [`FileRead`], this cannot name
/// an arbitrary root: the Node takes the directory from the execution's durable artifact grant.
/// The Hub authorizes the reader before calling this face. A digest is a scope binding, not a
/// bearer token. Initially only session turns with an explicit artifact view are supported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRead {
    pub execution: crate::common::ExecutionRef,
    pub view_digest: Digest,
    /// Plain relative names below the execution's workspace; no symlink is followed.
    pub location: RelPath,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<Revision>,
    pub offset: u64,
    /// Bounded by the Node and transport even when the caller asks for more.
    pub max: u32,
}

/// A directory tree to list for a knowledge source (or a project's description).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanSpec {
    pub root: RootPath,
    /// Files to list ([`crate::glob`]); empty is [`crate::glob::DEFAULT_INCLUDE`].
    #[serde(default)]
    pub include: Vec<String>,
    /// Files and directories to leave out ([`crate::glob::Rules::skips_dir`]).
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub limits: ScanLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanLimits {
    /// Wanted files beyond this are left out, and the scan is incomplete.
    pub max_files: u32,
    /// Bigger files are listed with [`FileInfo::too_big`].
    pub max_file_bytes: u64,
}

impl Default for ScanLimits {
    /// The knowledge folder's limits.
    fn default() -> Self {
        ScanLimits {
            max_files: 20_000,
            max_file_bytes: 2 * 1024 * 1024,
        }
    }
}

/// Something a scan reports besides its entries. Two kinds, as the knowledge folder's walk has
/// always had them ([`ScanIssue::hides_files`]): a gap (an unreadable directory or entry, files past
/// `max_files`, a cut-short scan) may hide files, and makes the scan incomplete; a hold is one
/// wanted path the scan saw but did not list, with why, and leaves the rest of the scan whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScanIssue {
    /// Gap: a directory that could not be listed, or an entry whose name or type could not be
    /// read (so it may be a directory). An entry without a readable name has no path.
    Unreadable {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<RelPath>,
    },
    /// Gap: `count` wanted files past `max_files`.
    OverLimit { count: u64 },
    /// Gap: cut short (a restart, a cancel, the deadline).
    Interrupted,
    /// Hold: a wanted path that is there but was not listed, and why. A dangling link is neither
    /// listed nor held: its file is gone.
    Held { path: RelPath, why: HeldWhy },
}

/// Why a scan held a path back, and what that means for the file's document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldWhy {
    /// A link resolving outside the root: not followed, its document fails (as reading it would).
    Outside,
    /// A path the Node's rules refuse: its document fails.
    Denied,
    /// Its metadata, or its link, could not be read (a loop, a permission): its document stays.
    Unreadable,
}

impl ScanIssue {
    /// A gap: the scan may not show every file that is there.
    pub fn hides_files(&self) -> bool {
        !matches!(self, ScanIssue::Held { .. })
    }
}

/// One page of a scan, its paths relative to the scanned root ([`RootPath::root`], usable as a
/// [`FileAddress::Root`]). Only a scan that ends with `complete` may be used to decide a file is gone;
/// a cut-short one (offline, limits, an unreadable directory) keeps the old index. Pages before the
/// last one are never complete, and no page with a gap ([`ScanIssue::hides_files`]) is; held paths
/// leave a scan complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanPage {
    pub scan: OperationId,
    /// The version of this scan's manifest; every page of one scan has the same.
    pub manifest: Revision,
    pub entries: Vec<FileInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Cursor>,
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<ScanIssue>,
}

impl ScanPage {
    /// The rule above: `complete` only on the last page and only with no gap.
    pub fn is_consistent(&self) -> bool {
        !self.complete || (self.next.is_none() && !self.issues.iter().any(ScanIssue::hides_files))
    }
}

/// `owner/name` of a GitHub remote URL (https, `git@github.com:`, `ssh://`, `git://`), lowercased;
/// `None` for anything else.
pub fn github_repo(url: &str) -> Option<String> {
    let u = url.trim();
    let rest = u
        .strip_prefix("https://github.com/")
        .or_else(|| u.strip_prefix("http://github.com/"))
        .or_else(|| u.strip_prefix("git@github.com:"))
        .or_else(|| u.strip_prefix("ssh://git@github.com/"))
        .or_else(|| u.strip_prefix("git://github.com/"))
        .or_else(|| {
            // https://user@github.com/o/r
            u.strip_prefix("https://")
                .and_then(|r| r.split_once('@'))
                .and_then(|(_, r)| r.strip_prefix("github.com/"))
        })?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (o, n) = rest.split_once('/')?;
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    };
    (ok(o) && ok(n) && !n.contains('/')).then(|| format!("{o}/{n}").to_lowercase())
}

// ── Host roots, git refusal codes, host project setup, housekeeping, and stdio MCP ──

/// A directory root configured for a colocated or standalone Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostRoot {
    pub id: RootId,
    pub path: std::path::PathBuf,
    /// How it is shown (`~/code`).
    pub display: String,
    /// A read-only root is listed, read and scanned; no workspace is prepared in it.
    pub access: crate::discovery::RootAccess,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<crate::RootCategory>,
}

/// Where a prepared workspace lives on the colocated machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDir {
    pub path: std::path::PathBuf,
    pub owned: bool,
}

/// Stable git push refusal detail strings returned by a Node's `git_apply` face.
pub const GIT_HOST_FORBIDDEN: &str = "push target forbidden by STEVE_FORBID_REAL_HOSTS";
pub const GIT_BRANCH_MOVED: &str = "the branch moved";
pub const GIT_NO_BRANCH: &str = "no such branch";
pub const GIT_WRONG_REMOTE: &str = "the workspace's remote points elsewhere";

/// Colocated host directory browser request (owner-only, before a directory becomes a root).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseDirRequest {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseDirEntry {
    pub name: String,
    pub path: String,
    pub git: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseDirResponse {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub exists: bool,
    pub denied: bool,
    pub git: bool,
    #[serde(default)]
    pub dirs: Vec<BrowseDirEntry>,
    pub more: bool,
}

/// Colocated host directory inspection for project creation / AI description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescribeDirRequest {
    pub path: String,
    /// When true, also collect top-level names and README heads for description drafting.
    #[serde(default)]
    pub with_readme: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DescribeDirResponse {
    pub resolved_path: String,
    pub exists: bool,
    pub is_dir: bool,
    pub git: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readmes: Vec<(String, String)>,
}

/// Request to register an existing project directory as a persistent read-write root on a Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRootRequest {
    pub path: String,
    pub display: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisterRootResponse {
    pub root: crate::discovery::RootInfo,
    pub canonical_path: String,
}

/// Request to remove a previously registered project root from a Node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisterRootRequest {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisterRootResponse {
    pub removed: bool,
}

/// Maximum accepted Git remote URL length (bytes).
pub const MAX_GIT_REMOTE_LEN: usize = 4096;
/// Maximum accepted Git branch name length (bytes).
pub const MAX_GIT_BRANCH_LEN: usize = 255;

/// Deterministic [`RootId`] for a canonical absolute project directory path (trailing slashes
/// stripped; filesystem root `"/"` is rejected).
pub fn host_root_id(path: &str) -> Option<RootId> {
    if !path.starts_with('/') {
        return None;
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    RootId::new(derived_id("host-root", trimmed)).ok()
}

fn is_ext_git_remote(trimmed: &str) -> bool {
    trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ext::"))
        || trimmed
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ext://"))
}

/// True when an `http://` or `https://` URL (case-insensitive) carries an RFC 3986 `userinfo@`
/// segment inside its authority component (for example `https://user:pass@host/repo.git` or
/// `https://token@host/repo.git`). SSH URLs (`ssh://git@...`, `git@host:...`) and `@` characters
/// in the path/query/fragment are not matched.
pub fn has_http_userinfo(trimmed: &str) -> bool {
    let rest = if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        &trimmed[7..]
    } else if trimmed
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        &trimmed[8..]
    } else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    rest[..authority_end].contains('@')
}

/// Validate a Git remote URL or local filesystem path before invoking host-side Git.
/// Rejects empty, oversized, option-like (`-...`), or control-character values, blocks Git's
/// `ext::` external command transport helper (case-insensitive after trimming), and refuses
/// `http://` / `https://` URLs with embedded `userinfo@` segments so plaintext credentials are
/// never persisted to the database or audit trail.
/// Allows `https://`, `http://` (including non-loopback), `ssh://`, SCP `host:path`,
/// `git://`, `file://`, and local paths.
pub fn validate_git_remote(raw: &str) -> Result<String, ProjectSetupError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_GIT_REMOTE_LEN
        || trimmed.starts_with('-')
        || trimmed.chars().any(char::is_control)
        || is_ext_git_remote(trimmed)
        || has_http_userinfo(trimmed)
    {
        return Err(ProjectSetupError::Remote);
    }
    Ok(trimmed.to_string())
}

/// True when `target` (already trimmed) names a relative local filesystem path rather than an
/// absolute path, a `scheme://` URL, a `<helper>::` transport address, or an SCP `host:path`
/// address (where no `/` precedes the first `:`).
pub fn is_relative_local_git_remote(target: &str) -> bool {
    !target.starts_with('/')
        && !target.contains("://")
        && !target.contains("::")
        && target
            .split_once(':')
            .is_none_or(|(before, _)| before.contains('/'))
}

/// Validate a literal Git branch name (never a revision expression, flag, wildcard, or `HEAD`).
pub fn validate_git_branch(raw: &str) -> Result<String, ProjectSetupError> {
    if raw.is_empty()
        || raw.starts_with('-')
        || raw == "HEAD"
        || raw.len() > MAX_GIT_BRANCH_LEN
        || raw.contains("..")
        || raw.contains("@{")
        || raw.ends_with('.')
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
        || raw
            .split('/')
            .any(|p| p.is_empty() || p.starts_with('.') || p.ends_with(".lock"))
    {
        return Err(ProjectSetupError::Branch);
    }
    Ok(raw.to_string())
}

/// Colocated path check (canonicalization + directory check, e.g. for knowledge folder policy).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathCheckRequest {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathCheckResponse {
    pub exists: bool,
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical: Option<String>,
    /// True when the path is an existing directory writable by the Node process.
    #[serde(default)]
    pub writable: bool,
}

/// Typed refusal reasons for owner-initiated project directory provisioning on the colocated Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSetupError {
    DirectoryName,
    Parent,
    Conflict,
    Filesystem,
    Remote,
    Branch,
    DefaultBranch,
    Git,
    Authentication,
    Network,
    Timeout,
    Clone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSetupPreviewRequest {
    pub parent: String,
    pub directory: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProjectSetupPreview {
    Ready { path: String },
    Failed { error: ProjectSetupError },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProjectSetupMode {
    Empty,
    Clone {
        remote: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSetupRequest {
    pub parent: String,
    pub directory: String,
    pub preview: String,
    pub mode: ProjectSetupMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSetupStatus {
    pub operation: OperationId,
    /// `connecting` | `receiving` | `resolving` | `checkout` | `done` | `failed`.
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProjectSetupError>,
}

impl ProjectSetupStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self.phase.as_str(), "done" | "failed")
    }
}

/// One worktree or scratch directory to measure on the colocated Node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInspectTarget {
    pub item: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    /// Project-configured relative build artifact directories in addition to toolchain definitions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_artifact_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInspectRequest {
    pub worktrees_root: String,
    #[serde(default)]
    pub entries: Vec<DiskInspectTarget>,
    #[serde(default)]
    pub scratch: Vec<DiskInspectTarget>,
    /// Skip cache discovery and recursive byte-size walks; return only existence, `in_use`, and
    /// branch fields.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_sizes: bool,
    /// Skip `worktrees_root` orphan enumeration, `.trash` measurement, `git --version`, and
    /// volume space query.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_orphans: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_root: Option<String>,
    /// When true, populate deterministic unpushed-branch and worktree-dirty metrics on `entries`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inspect_unsubmitted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskEntryMeasure {
    pub item: String,
    pub exists: bool,
    pub bytes: u64,
    pub cache_bytes: u64,
    #[serde(default)]
    pub caches: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_use: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_merged: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpushed_commits: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_landed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_remotes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_dirty: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty_tracked: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty_untracked: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpushed_subjects: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insertions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskOrphan {
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInspectResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<String>,
    pub trash: u64,
    #[serde(default)]
    pub entries: Vec<DiskEntryMeasure>,
    #[serde(default)]
    pub scratch: Vec<DiskEntryMeasure>,
    #[serde(default)]
    pub orphans: Vec<DiskOrphan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<crate::VolumeVitals>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimClosedTarget {
    pub item: String,
    pub path: String,
    pub repo: String,
    pub branch: String,
    pub keep_unmerged: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_artifact_paths: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimCacheTarget {
    pub item: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_artifact_paths: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskReclaimRequest {
    pub worktrees_root: String,
    #[serde(default)]
    pub git_projects: Vec<String>,
    #[serde(default)]
    pub closed_worktrees: Vec<ReclaimClosedTarget>,
    #[serde(default)]
    pub idle_worktrees: Vec<ReclaimCacheTarget>,
    #[serde(default)]
    pub ended_scratch: Vec<ReclaimCacheTarget>,
    /// Closed items' scratch directories whose build artifacts are always reclaimed while
    /// preserving source files and deliveries, regardless of free disk space.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_scratch: Vec<ReclaimCacheTarget>,
    /// Explicit item workspaces/scratch dirs whose build artifacts should be reclaimed immediately.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_targets: Vec<ReclaimCacheTarget>,
    pub low_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskFreed {
    pub item: String,
    pub caches: Vec<String>,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskKept {
    pub item: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskReclaimResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_before: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_after: Option<u64>,
    #[serde(default)]
    pub freed: Vec<DiskFreed>,
    #[serde(default)]
    pub removed: Vec<String>,
    #[serde(default)]
    pub kept: Vec<DiskKept>,
    /// Branches deleted because they were already merged (`item -> branch`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_branches: Vec<(String, String)>,
    /// Branches kept with short head (`(item, path, branch, head)` — `head` empty if unresolvable).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept_branches: Vec<(String, String, String, String)>,
    /// Merged branches that failed `git branch -d` after the worktree was removed (`(item, branch, error)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branch_delete_failed: Vec<(String, String, String)>,
    /// Merged branches deleted for an already-absent worktree (`(item, branch)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absent_deleted_branches: Vec<(String, String)>,
    /// Merged branches that failed deletion for an already-absent worktree (`(item, branch, error)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absent_branch_delete_failed: Vec<(String, String, String)>,
}

/// External library `stdio` MCP server specification hosted inside the colocated Node's sandbox.
/// Secret values never cross the wire here: `secret_env` names `(ENV_VAR, secret_id)` pairs that
/// the Node fetches once via `HubSecrets::take(operation, secret_id)` when opening the process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpStdioServer {
    pub id: String,
    pub updated: i64,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub secret_env: Vec<(String, String)>,
    pub operation: OperationId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpStdioTool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    #[serde(default)]
    pub annotations: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpStdioCallRequest {
    pub server: McpStdioServer,
    pub tool: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpStdioCallResponse {
    pub result: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpStdioSweepRequest {
    /// Currently existing `(server_id, updated)` versions in the Hub store.
    pub live: Vec<(String, i64)>,
}

/// Target verified by [`crate::WorkspaceExecutor::check_repo_access`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RepoAccessTarget {
    /// Existing checkout directory on the Node; must stay inside allowed read-write roots and
    /// never point at sensitive host directories or symlinked `.git`.
    Directory {
        path: String,
        /// When true, also verify the directory is a readable Git repository.
        #[serde(default)]
        require_git: bool,
    },
    /// Remote Git repository verified with read-only, non-interactive `git ls-remote` from this
    /// Node's authentication context.
    RemoteGit {
        remote_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
}

/// Request payload for `workspace.check_repo_access`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRepoAccessRequest {
    pub target: RepoAccessTarget,
}

/// Deterministic access verification verdict returned by a Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoAccessOutcome {
    Verified,
    Denied,
    Error,
}

impl RepoAccessOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Denied => "denied",
            Self::Error => "error",
        }
    }
}

/// Machine-readable reason returned when `workspace.check_repo_access` does not verify access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoAccessFailureCode {
    AuthFailed,
    RepoNotFound,
    DirMissing,
    OutsideRoots,
    NodeExecDisabled,
    GitUnavailable,
    NetworkError,
    Timeout,
    InvalidTarget,
    #[serde(other)]
    Unknown,
}

impl RepoAccessFailureCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthFailed => "auth_failed",
            Self::RepoNotFound => "repo_not_found",
            Self::DirMissing => "dir_missing",
            Self::OutsideRoots => "outside_roots",
            Self::NodeExecDisabled => "node_exec_disabled",
            Self::GitUnavailable => "git_unavailable",
            Self::NetworkError => "network_error",
            Self::Timeout => "timeout",
            Self::InvalidTarget => "invalid_target",
            Self::Unknown => "unknown",
        }
    }
}

/// Deterministic access verification fact returned by `workspace.check_repo_access`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRepoAccessResponse {
    pub outcome: RepoAccessOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RepoAccessFailureCode>,
    /// Static, credential-free diagnostic detail safe to store and display to operators.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Canonicalized directory path on this Node (populated for verified `Directory` targets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    /// True when the verified target is a readable Git repository.
    #[serde(default)]
    pub is_git: bool,
    /// Verified branch or remote default branch name when discovered (`ls-remote --symref`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
}

impl CheckRepoAccessResponse {
    pub fn verified_dir(resolved_path: String, is_git: bool) -> Self {
        Self {
            outcome: RepoAccessOutcome::Verified,
            reason: None,
            detail: None,
            resolved_path: Some(resolved_path),
            is_git,
            default_branch: None,
        }
    }

    pub fn verified_remote(default_branch: Option<String>) -> Self {
        Self {
            outcome: RepoAccessOutcome::Verified,
            reason: None,
            detail: None,
            resolved_path: None,
            is_git: true,
            default_branch,
        }
    }

    pub fn denied(reason: RepoAccessFailureCode, detail: impl Into<String>) -> Self {
        Self {
            outcome: RepoAccessOutcome::Denied,
            reason: Some(reason),
            detail: Some(detail.into()),
            resolved_path: None,
            is_git: false,
            default_branch: None,
        }
    }

    pub fn error(reason: RepoAccessFailureCode, detail: impl Into<String>) -> Self {
        Self {
            outcome: RepoAccessOutcome::Error,
            reason: Some(reason),
            detail: Some(detail.into()),
            resolved_path: None,
            is_git: false,
            default_branch: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_root_id_requires_absolute_path_and_is_deterministic() {
        assert!(host_root_id("relative/path").is_none());
        assert!(host_root_id("/").is_none());
        assert!(host_root_id("///").is_none());
        let a = host_root_id("/srv/repos/demo").unwrap();
        let b = host_root_id("/srv/repos/demo/").unwrap();
        let c = host_root_id("/srv/repos/other").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn remote_git_prepare_kind_serde_round_trips() {
        let with_base = PrepareKind::RemoteGit {
            remote_url: "https://github.com/org/repo.git".into(),
            branch: "steve/st-1".into(),
            base: Some("main".into()),
        };
        let encoded = serde_json::to_string(&with_base).unwrap();
        assert_eq!(
            serde_json::from_str::<PrepareKind>(&encoded).unwrap(),
            with_base
        );

        let no_base = PrepareKind::RemoteGit {
            remote_url: "file:///srv/repos/demo.git".into(),
            branch: "steve/st-2".into(),
            base: None,
        };
        let encoded_no_base = serde_json::to_string(&no_base).unwrap();
        assert!(!encoded_no_base.contains("\"base\""));
        assert_eq!(
            serde_json::from_str::<PrepareKind>(&encoded_no_base).unwrap(),
            no_base
        );
    }

    #[test]
    fn validate_git_remote_blocks_only_ext_and_malformed_inputs() {
        assert_eq!(
            validate_git_remote("  https://github.com/org/repo.git  ").unwrap(),
            "https://github.com/org/repo.git"
        );
        for ok in [
            "HTTPS://github.com/org/repo.git",
            "https://github.com/org/@scope/repo.git",
            "http://example.com/repo.git",
            "http://127.0.0.1:8080/repo.git",
            "http://[::1]:8080/repo.git",
            "http://localhost:9000/repo.git",
            "ssh://git@github.com:2222/org/repo.git",
            "git@github.com:org/repo.git",
            "git://github.com/org/repo.git",
            "file:///tmp/repo.git",
            "file:///tmp/my repo/repo.git",
            "/tmp/repo.git",
            "/tmp/项目/repo.git",
            "../repo.git",
            "./repo.git",
        ] {
            assert!(validate_git_remote(ok).is_ok(), "{ok} should be allowed");
        }
        let oversized = "a".repeat(MAX_GIT_REMOTE_LEN + 1);
        for bad in [
            "",
            "   ",
            "-ufoo",
            "--upload-pack=sh",
            "ext::sh -c id",
            "  EXT::sh -c id  ",
            "ExT::cmd",
            "ext::",
            "ext://helper",
            "https://user:pass@github.com/org/repo.git",
            "HTTPS://user:pass@github.com/org/repo.git",
            "http://user:pass@example.com/repo.git",
            "https://inline-auth@github.com/org/repo.git",
            "https://:pass@github.com/org/repo.git",
            "https://@github.com/org/repo.git",
            "http://user:pass@[::1]:8080/repo.git",
            "https://user:pass\\@github.com/org/repo.git",
            "https://example.com/\nrepo",
            "a\0b",
            oversized.as_str(),
        ] {
            assert!(
                matches!(validate_git_remote(bad), Err(ProjectSetupError::Remote)),
                "{bad:?} must fail"
            );
        }
        for rel in [
            "../repo.git",
            "./repo.git",
            "repo.git",
            "dir/repo.git",
            "./a:b.git",
        ] {
            assert!(
                is_relative_local_git_remote(rel),
                "{rel} should count as relative local path"
            );
        }
        for non_rel in [
            "/tmp/repo.git",
            "file:///tmp/repo.git",
            "file:/tmp/repo.git",
            "git@github.com:org/repo.git",
            "ssh-alias:repo.git",
            "https://github.com/org/repo.git",
            "ext::cmd",
        ] {
            assert!(
                !is_relative_local_git_remote(non_rel),
                "{non_rel} must not count as relative local path"
            );
        }
    }

    #[test]
    fn validate_git_branch_rejects_revs_flags_and_special_names() {
        assert_eq!(validate_git_branch("main").unwrap(), "main");
        assert_eq!(
            validate_git_branch("feat/host-git").unwrap(),
            "feat/host-git"
        );
        for bad in [
            "", "-main", "HEAD", "a..b", "refs@{0}", "a/", "/a", "a.", "a.lock", "a//b", "a*b",
        ] {
            assert!(validate_git_branch(bad).is_err(), "{bad} should fail");
        }
    }

    #[test]
    fn repo_access_failure_code_deserializes_unknown_variants_compatibly() {
        let decoded: RepoAccessFailureCode =
            serde_json::from_str("\"some_future_failure_code\"").unwrap();
        assert_eq!(decoded, RepoAccessFailureCode::Unknown);
    }
}
