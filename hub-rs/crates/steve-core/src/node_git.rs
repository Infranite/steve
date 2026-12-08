//! The git of an item whose work is in a workspace on a Node (N0e-E11b): what the closing gate, the
//! release read about it is asked of that Node off the core's lock, and a
//! rebase before a release is applied there only on the facts it was decided on.
//!
//! The core never waits on a Node inside its critical section. A section that needs an item's git
//! takes the facts gathered for it ([`Tx::git_take`]); when there are none fresh it starts a
//! gathering and goes on as if it can't tell yet: the closing holds (an unreachable Node is
//! unknown, never "changed"), nothing is released. The facts come back through
//! [`Core::git_arrived`], which checks the closing again. A gathering asked for while one runs is
//! run again after it, so facts that come back are never older than the last ask; the periodic
//! closing check asking for the same facts again is no such ask.
//!
//! Without the port ([`Core::set_node_git`]), or for an item the port says is not on a Node, every
//! read is the Hub's own git in `items.cwd`, as before.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use steve_node_api as na;

use crate::cycle::{CLOSING, CloseKind, same_result};
use crate::orchestrator::To;
use crate::repo::Item;
use crate::util::now;
use crate::{Core, Tx, detach};

/// Caller identity for [`Core::git_before_decision_async`], explicitly separating interactive
/// callers from the system delegated-approval worker (`DELEGATED_APPROVAL_ACTOR`) so permission
/// and policy gates fail closed before any Node git RPC runs.
#[derive(Debug, Clone, Copy)]
pub enum DecisionGitCaller<'a> {
    /// Interactive caller settling a decision through `Core::decision_command`.
    User(&'a steve_modules::Caller),
    /// System delegated-approval worker (`DELEGATED_APPROVAL_ACTOR`) settling an eligible
    /// decision category through `Core::settle_delegated_decision`.
    Delegated {
        ws: &'a str,
        category: steve_types::DelegatedApprovalCategory,
        confidence_pct: Option<u8>,
    },
}

enum OwnedDecisionGitCaller {
    User(steve_modules::Caller),
    Delegated {
        ws: String,
        category: steve_types::DelegatedApprovalCategory,
        confidence_pct: Option<u8>,
    },
}

impl From<DecisionGitCaller<'_>> for OwnedDecisionGitCaller {
    fn from(caller: DecisionGitCaller<'_>) -> Self {
        match caller {
            DecisionGitCaller::User(c) => Self::User(c.clone()),
            DecisionGitCaller::Delegated {
                ws,
                category,
                confidence_pct,
            } => Self::Delegated {
                ws: ws.to_owned(),
                category,
                confidence_pct,
            },
        }
    }
}

/// How long a remote fetch + rebase on a Node may take before its outcome counts as unknown.
const REBASE_DEADLINE: Duration = Duration::from_secs(180);
/// A gathering that has not come back after this is taken for lost.
const GATHER_STUCK_MS: i64 = 5 * 60_000;

/// A query without its workspace: the port knows which one is the item's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ask {
    pub refs: Vec<String>,
    pub ranges: Vec<(String, String)>,
    pub fetch: bool,
    pub reads: Vec<na::GitRead>,
    /// HEAD and the branch only: no status scan (see [`na::GitQuery::heads_only`]).
    pub heads_only: bool,
}

/// How a git action on a Node ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Applied {
    /// Done: the facts after it.
    Done(na::GitFacts),
    /// Refused or failed, the workspace as before (`stale`: it moved off the facts; `conflict`: a
    /// conflict backed out, the paths one per line; `busy`: uncommitted changes).
    Failed(na::Error),
    /// It may or may not have happened: never retried, said so.
    Unknown(String),
}

/// The Hub's way to the Node an item's git is on.
#[async_trait]
pub trait NodeGit: Send + Sync {
    /// Whether the item's git is in a workspace on a Node (its latest bound session's). A store
    /// read, called under the core's lock: it never waits on a Node.
    fn on_node(&self, item: &str) -> bool;
    /// The facts `q` asks for in the item's workspace; `offline` when its Node is not there.
    async fn facts(&self, item: &str, q: Ask) -> na::ApiResult<na::GitFacts>;
    /// The facts `q` asks for in a project's repository on its Node (used when an item's
    /// dedicated worktree has been tidied or when verifying commits in a shared repository).
    async fn project_facts(&self, _project_id: &str, _q: Ask) -> na::ApiResult<na::GitFacts> {
        Err(na::Error::new(
            na::Code::Invalid,
            "project git facts unavailable",
        ))
    }
    /// Applies `action` in the item's workspace on the facts `on`, through the Hub's ledger as
    /// `operation` for `subject`, and waits for its end.
    async fn apply(
        &self,
        item: &str,
        operation: &str,
        subject: &str,
        on: &na::GitFacts,
        action: na::GitAction,
    ) -> Applied;
}

/// What the core asks about an item's worktree in one gathering.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Want {
    /// The item's workspace path (`items.cwd`), so facts gathered before `cwd` changed (including
    /// `Ok(None)` when the previous path was not a git checkout) are never reused for a different
    /// checkout.
    pub cwd: Option<String>,
    /// The frozen fingerprint a change is described against.
    pub frozen: Option<String>,
    /// The item's branch, for whether there is anything to release.
    pub branch: Option<String>,
    /// Project's configured or GitHub-synced target integration branch, if known.
    pub default_branch: Option<String>,
}

/// Maximum commits fetched inside [`na::GitRead::BranchUnpushed`] for decision card formatting.
pub(crate) const UNPUSHED_CARD_MAX_COMMITS: u32 = 5;

/// Deterministic unpushed-commit and PR-check summary gathered from a Node for an item's branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BranchUnpushedFacts {
    pub branch: String,
    pub branch_exists: bool,
    pub head_sha: Option<String>,
    pub has_remotes: bool,
    pub unpushed_commits: u32,
    pub landed_on_default: bool,
    pub default_branch: Option<String>,
    pub commits: Vec<na::CommitInfo>,
    pub files_changed: u32,
    pub insertions: u64,
    pub deletions: u64,
    pub changed_files: Vec<String>,
}

pub(crate) type BranchUnpushedResult = std::result::Result<BranchUnpushedFacts, String>;

#[derive(Debug, Clone)]
pub(crate) struct BranchUnpushedSlot {
    pub project_id: Option<String>,
    pub branch: String,
    pub default_branch: Option<String>,
    pub result: BranchUnpushedResult,
    pub fresh: bool,
    pub taken_in: u64,
}

pub(crate) type BranchUnpushedSlots = HashMap<String, BranchUnpushedSlot>;

/// What a gathering found in a git workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Seen {
    pub head: String,
    /// `head:tree[:base:patch]`, as [`crate::cycle::fingerprint`] writes it.
    pub print: String,
    /// What it was asked for.
    pub want: Want,
    /// The change from `want.frozen` in words, when the result moved.
    pub moved: Option<String>,
    /// Anything a release could ship ([`crate::git::has_changes`]); `None`: can't tell.
    pub changes: Option<bool>,
    /// The worktree has changes not committed (tracked or untracked), as `print` was taken.
    pub dirty: bool,
    /// Deterministic unpushed-branch facts for `want.branch`, gathered in the same Node read.
    pub branch_unpushed: Option<BranchUnpushedResult>,
}

/// A gathering's result: `Ok(None)` is no git checkout there; `Err` is can't tell now (the Node
/// is offline, git did not answer).
pub(crate) type Gathered = std::result::Result<Option<Seen>, String>;

/// The git facts of one item.
#[derive(Debug, Default)]
pub(crate) struct Slot {
    /// The target (`Want`) alongside its gathered result so even `Ok(None)` ("no git checkout")
    /// or `Err(_)` is invalidated whenever `cwd`, `branch`, or the frozen fingerprint changes.
    last: Option<(Want, Gathered)>,
    /// Not yet decided on.
    fresh: bool,
    /// The critical section that took them (it may read them again).
    taken_in: u64,
    /// Asks so far, and the running gathering: the ask it serves, since when, what it asks.
    asked: u64,
    running: Option<(u64, i64, Want)>,
}

/// Runs `f` to completion from synchronous code that holds NO `Core::lock` or SQLite write lock.
///
/// Async request and event paths must use native `.await` counterparts (`*_async`) instead of
/// calling this bridge. On a multi-thread runtime (e.g. inside `spawn_blocking`), `block_in_place`
/// runs directly on the blocking thread without stalling Tokio async workers; on a `current_thread`
/// runtime (unit tests), a short helper thread avoids panicking inside `Handle::block_on`.
pub(crate) fn block_on<F>(f: F) -> Option<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(h) => match h.runtime_flavor() {
            tokio::runtime::RuntimeFlavor::MultiThread => {
                Some(tokio::task::block_in_place(|| h.block_on(f)))
            }
            _ => std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()
                    .map(|rt| rt.block_on(f))
            })
            .join()
            .ok()
            .flatten(),
        },
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .map(|rt| rt.block_on(f)),
    }
}

fn parse_branch_unpushed_answer(branch: &str, f: &na::GitFacts) -> BranchUnpushedResult {
    for r in &f.reads {
        if let na::GitAnswer::BranchUnpushed {
            branch_exists,
            head_sha,
            has_remotes,
            unpushed_commits,
            landed_on_default,
            default_branch,
            commits,
            files_changed,
            insertions,
            deletions,
            changed_files,
        } = &r.answer
        {
            return Ok(BranchUnpushedFacts {
                branch: branch.to_string(),
                branch_exists: *branch_exists,
                head_sha: head_sha.clone(),
                has_remotes: *has_remotes,
                unpushed_commits: *unpushed_commits,
                landed_on_default: *landed_on_default,
                default_branch: default_branch.clone(),
                commits: commits.clone(),
                files_changed: *files_changed,
                insertions: *insertions,
                deletions: *deletions,
                changed_files: changed_files.clone(),
            });
        }
    }
    Err("Node returned unexpected answer to GitRead::BranchUnpushed".into())
}

async fn fetch_branch_unpushed_for_project(
    port: &dyn NodeGit,
    project_id: &str,
    branch: &str,
    default_branch: Option<String>,
) -> BranchUnpushedResult {
    let ask = Ask {
        refs: vec![],
        ranges: vec![],
        fetch: false,
        reads: vec![na::GitRead::BranchUnpushed {
            branch: branch.to_string(),
            max_commits: UNPUSHED_CARD_MAX_COMMITS,
            default_branch,
        }],
        heads_only: true,
    };
    match port.project_facts(project_id, ask).await {
        Ok(f) => parse_branch_unpushed_answer(branch, &f),
        Err(e) => Err(e.safe_detail),
    }
}

/// Gathers `want` for `item` through `port`.
pub(crate) async fn gather(port: &dyn NodeGit, item: &str, want: Want) -> Gathered {
    let mut refs = vec!["main".to_string()];
    if let Some(b) = &want.branch {
        refs.push(format!("refs/heads/{b}"));
    }
    let f = match port
        .facts(
            item,
            Ask {
                refs,
                reads: vec![na::GitRead::Fingerprint],
                ..Default::default()
            },
        )
        .await
    {
        Ok(f) => f,
        // a workspace that is no git checkout with a commit
        Err(e) if e.code == na::Code::Invalid => return Ok(None),
        Err(e) => return Err(e.safe_detail),
    };
    let branch_unpushed = match want.branch.as_deref() {
        Some(b) => {
            let ask = Ask {
                refs: vec![],
                ranges: vec![],
                fetch: false,
                reads: vec![na::GitRead::BranchUnpushed {
                    branch: b.to_string(),
                    max_commits: UNPUSHED_CARD_MAX_COMMITS,
                    default_branch: want.default_branch.clone(),
                }],
                heads_only: true,
            };
            Some(match port.facts(item, ask).await {
                Ok(buf) => parse_branch_unpushed_answer(b, &buf),
                Err(e) => Err(e.safe_detail),
            })
        }
        None => None,
    };
    let Some((tree, own)) = f.reads.iter().find_map(|r| match &r.answer {
        na::GitAnswer::Fingerprint { tree, own } => Some((tree, own)),
        _ => None,
    }) else {
        return Err("the Node gave no fingerprint".into());
    };
    let print = match own {
        Some(o) => format!("{}:{tree}:{}:{}", f.head, o.base, o.patch),
        None => format!("{}:{tree}", f.head),
    };
    let changes = gathered_changes(port, item, &want, &f).await;
    let moved = gathered_movement(port, item, &want, &print).await;
    Ok(Some(Seen {
        head: f.head.clone(),
        print,
        want,
        moved,
        changes,
        dirty: f.dirty,
        branch_unpushed,
    }))
}

async fn gathered_movement(
    port: &dyn NodeGit,
    item: &str,
    want: &Want,
    print: &str,
) -> Option<String> {
    let moved = match &want.frozen {
        Some(frozen) if !same_result(frozen, &print) => {
            let pairs = crate::upstream::describe_pairs(frozen, &print);
            let reads = pairs
                .iter()
                .map(|(from, to)| na::GitRead::ChangedPaths {
                    from: from.clone(),
                    to: to.clone(),
                    max: 1000,
                })
                .collect();
            let names: Vec<Vec<String>> = match port
                .facts(
                    item,
                    Ask {
                        reads,
                        ..Default::default()
                    },
                )
                .await
            {
                Ok(r) => r
                    .reads
                    .iter()
                    .map(|r| match &r.answer {
                        na::GitAnswer::ChangedPaths { paths, .. } => paths.clone(),
                        _ => vec![],
                    })
                    .collect(),
                Err(_) => vec![],
            };
            let of = |from: &str, to: &str| {
                pairs
                    .iter()
                    .position(|(a, b)| a == from && b == to)
                    .and_then(|i| names.get(i).cloned())
                    .unwrap_or_default()
            };
            Some(crate::upstream::describe_with(frozen, &print, of))
        }
        _ => None,
    };
    moved
}

async fn gathered_changes(
    port: &dyn NodeGit,
    item: &str,
    want: &Want,
    f: &na::GitFacts,
) -> Option<bool> {
    let ref_of = |r: &str| {
        f.refs
            .iter()
            .find(|(n, _)| n == r)
            .and_then(|(_, sha)| sha.clone())
    };
    /* anything to release: the branch beyond main, and when the workspace is on the item's branch
     * (its worktree) its own commits and changes too */
    let changes = match (&want.branch, ref_of("main")) {
        (None, _) | (_, None) => None,
        (Some(b), Some(_)) => {
            let branch = ref_of(&format!("refs/heads/{b}"));
            let on_branch = f.branch.as_deref() == Some(b.as_str());
            let mut ranges = vec![];
            if branch.is_some() {
                ranges.push(("main".to_string(), format!("refs/heads/{b}")));
            }
            if on_branch {
                ranges.push(("main".to_string(), "HEAD".to_string()));
            }
            if ranges.is_empty() {
                Some(false)
            } else {
                match port
                    .facts(
                        item,
                        Ask {
                            ranges,
                            ..Default::default()
                        },
                    )
                    .await
                {
                    Ok(r) => Some(r.ranges.iter().any(|r| r.ahead > 0) || (on_branch && r.dirty)),
                    Err(_) => None,
                }
            }
        }
    };
    changes
}

/// How a rebase before a release went, in `git::Rebase`'s terms.
async fn rebase(port: &dyn NodeGit, item: &str, operation: &str) -> crate::git::Rebase {
    use crate::git::Rebase;
    let f = match port
        .facts(
            item,
            Ask {
                reads: vec![
                    na::GitRead::Status,
                    na::GitRead::IsAncestor {
                        ancestor: "main".into(),
                        of: "HEAD".into(),
                    },
                ],
                ..Default::default()
            },
        )
        .await
    {
        Ok(f) => f,
        Err(e) => return Rebase::Error(e.safe_detail),
    };
    let mut tracked = vec![];
    let mut on_main = false;
    let mut status_truncated = false;
    for r in &f.reads {
        match &r.answer {
            na::GitAnswer::Status {
                entries, truncated, ..
            } => {
                status_truncated |= *truncated;
                tracked.extend(
                    entries
                        .iter()
                        .filter(|e| e.code != "??")
                        .map(|e| format!("{} {}", e.code, e.path.as_str())),
                );
            }
            na::GitAnswer::IsAncestor { yes } => on_main = *yes,
            _ => {}
        }
    }
    if !tracked.is_empty() {
        tracked.truncate(10);
        return Rebase::Dirty(tracked.join("\n"));
    }
    if on_main && !status_truncated {
        return Rebase::Ok { moved: false };
    }
    let action = na::GitAction::Rebase {
        onto: "main".into(),
    };
    let subject = format!("release:{item}");
    match port.apply(item, operation, &subject, &f, action).await {
        Applied::Done(after) => Rebase::Ok {
            moved: after.head != f.head,
        },
        Applied::Failed(e) => match e.code {
            na::Code::Conflict => Rebase::Conflict(
                e.safe_detail
                    .lines()
                    .filter(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("、"),
            ),
            na::Code::Busy => Rebase::Dirty(e.safe_detail),
            na::Code::Stale => Rebase::Error("核对之后分支又动了".into()),
            na::Code::Unavailable => Rebase::Error("设备离线".into()),
            _ => Rebase::Error(e.safe_detail),
        },
        Applied::Unknown(why) => Rebase::Error(format!("结果未知（{why}），不会自动重试")),
    }
}

/// Cancellation-safe drop guard that clears `Slot::running` if `git_before` / `git_before_async`
/// is cancelled, dropped, or panics before `finish_git_before` completes.
struct GitBeforeGuard {
    core: Core,
    item: String,
    ask: u64,
    armed: bool,
}

impl GitBeforeGuard {
    fn new(core: Core, item: String, ask: u64) -> Self {
        Self {
            core,
            item,
            ask,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for GitBeforeGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let core = self.core.clone();
        let item = std::mem::take(&mut self.item);
        let ask = self.ask;
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn_blocking(move || core.clear_git_running(&item, ask));
            }
            Err(_) => {
                core.clear_git_running(&item, ask);
            }
        }
    }
}

struct ProjectBranchFetch {
    port: Arc<dyn NodeGit>,
    project_id: String,
    branch: String,
    default_branch: Option<String>,
    deadline: Duration,
}

impl Core {
    /// Wires the Hub's way to items' Nodes in (once).
    pub fn set_node_git(&self, g: Arc<dyn NodeGit>) {
        let _ = self.0.node_git.set(g);
    }

    pub(crate) fn node_git(&self) -> Option<Arc<dyn NodeGit>> {
        self.0.node_git.get().cloned()
    }

    /// Gathers an item's facts now, before a critical section that decides on them (a delivery
    /// freezing its result, a publish, an answered card). Never under the lock: the caller holds
    /// none. When the item has no direct Node checkout, falls back to project-level `BranchUnpushed`.
    pub(crate) fn git_before(&self, item: &str) {
        let Some(port) = self.node_git() else {
            return;
        };
        let mut need_project_fallback = !port.on_node(item);
        if !need_project_fallback
            && let Some((_, ask, want, deadline)) = self.prepare_git_before(item)
        {
            let mut guard = GitBeforeGuard::new(self.clone(), item.to_string(), ask);
            let item_owned = item.to_string();
            let want_for_rpc = want.clone();
            let Some(got) = block_on(async move {
                match tokio::time::timeout(deadline, gather(&*port, &item_owned, want_for_rpc))
                    .await
                {
                    Ok(res) => res,
                    Err(_) => {
                        tracing::warn!(
                            item = %item_owned,
                            timeout_ms = deadline.as_millis() as u64,
                            "node git_before timed out"
                        );
                        Err("timed out".into())
                    }
                }
            }) else {
                return;
            };
            if matches!(got, Ok(None)) {
                need_project_fallback = true;
            }
            self.finish_git_before(item, ask, want, got);
            guard.disarm();
        }
        if need_project_fallback {
            let Some(fetch) = self.prepare_branch_unpushed_for_project(item) else {
                return;
            };
            let port = fetch.port;
            let proj_for_rpc = fetch.project_id.clone();
            let branch_for_rpc = fetch.branch.clone();
            let default_for_rpc = fetch.default_branch.clone();
            let deadline = fetch.deadline;
            let Some(res) = block_on(async move {
                tokio::time::timeout(
                    deadline,
                    fetch_branch_unpushed_for_project(
                        &*port,
                        &proj_for_rpc,
                        &branch_for_rpc,
                        default_for_rpc,
                    ),
                )
                .await
                .unwrap_or_else(|_| Err("timed out".into()))
            }) else {
                return;
            };
            self.finish_branch_unpushed_for_project(
                item,
                fetch.project_id,
                fetch.branch,
                fetch.default_branch,
                res,
            );
        }
    }

    /// Native async counterpart to [`Self::git_before`] so async callers never invoke `block_on`
    /// or `block_in_place` on a Tokio worker thread. Safe against Future cancellation: a Drop
    /// guard clears `Slot::running` if the await is aborted mid-flight.
    pub async fn git_before_async(&self, item: &str) {
        let core = self.clone();
        let item_owned = item.to_string();
        let prep = tokio::task::spawn_blocking(move || {
            let port = core.node_git()?;
            if !port.on_node(&item_owned) {
                return Some(None);
            }
            let (port, ask, want, deadline) = core.prepare_git_before(&item_owned)?;
            let guard = GitBeforeGuard::new(core, item_owned, ask);
            Some(Some((port, ask, want, deadline, guard)))
        })
        .await
        .ok()
        .flatten();
        let mut need_project_fallback = match prep {
            Some(None) => true,
            None => return,
            Some(Some((port, ask, want, deadline, mut guard))) => {
                let got = match tokio::time::timeout(deadline, gather(&*port, item, want.clone()))
                    .await
                {
                    Ok(res) => res,
                    Err(_) => {
                        tracing::warn!(
                            item,
                            timeout_ms = deadline.as_millis() as u64,
                            "node git_before_async timed out"
                        );
                        Err("timed out".into())
                    }
                };
                let is_none = matches!(got, Ok(None));
                let core = self.clone();
                let item_owned = item.to_string();
                let finished = tokio::task::spawn_blocking(move || {
                    core.finish_git_before(&item_owned, ask, want, got);
                })
                .await
                .is_ok();
                if finished {
                    guard.disarm();
                }
                is_none
            }
        };
        if need_project_fallback {
            let core = self.clone();
            let item_owned = item.to_string();
            let Some(fetch) = tokio::task::spawn_blocking(move || {
                core.prepare_branch_unpushed_for_project(&item_owned)
            })
            .await
            .ok()
            .flatten() else {
                return;
            };
            need_project_fallback = false;
            let _ = need_project_fallback;
            let res = tokio::time::timeout(
                fetch.deadline,
                fetch_branch_unpushed_for_project(
                    &*fetch.port,
                    &fetch.project_id,
                    &fetch.branch,
                    fetch.default_branch.clone(),
                ),
            )
            .await
            .unwrap_or_else(|_| Err("timed out".into()));
            let core = self.clone();
            let item_owned = item.to_string();
            let _ = tokio::task::spawn_blocking(move || {
                core.finish_branch_unpushed_for_project(
                    &item_owned,
                    fetch.project_id,
                    fetch.branch,
                    fetch.default_branch,
                    res,
                );
            })
            .await;
        }
    }

    /// Asynchronously gathers fresh git facts for the item attached to open decision `id` when
    /// resolving at `revision` with `choice` decides on the item's result (acceptance, release,
    /// failure choice). Pre-validates caller authorization (including `release_owner` for `release`
    /// cards and explicit `CandidateClassification`/policy checks for delegated approval), workspace
    /// ownership, open status, revision, non-module ownership, and choice validity so unauthorized,
    /// cross-workspace, or stale requests fail closed and never trigger a Node RPC.
    pub async fn git_before_decision_async(
        &self,
        caller: DecisionGitCaller<'_>,
        id: &str,
        revision: Option<i64>,
        choice: &str,
    ) -> crate::error::Result<()> {
        let core = self.clone();
        let owned_caller = OwnedDecisionGitCaller::from(caller);
        let id_owned = id.to_string();
        let choice_owned = choice.to_string();
        let item_id = tokio::task::spawn_blocking(steve_i18n::carry(
            move || -> crate::error::Result<Option<String>> {
                let Some(d) = core.store().decision(&id_owned)? else {
                    return Ok(None);
                };
                match owned_caller {
                    OwnedDecisionGitCaller::User(caller) => {
                        if d.workspace_id != caller.ws {
                            return Ok(None);
                        }
                        core.check_decision_caller_permission(&caller, &d)?;
                        if d.status != steve_types::DecisionStatus::Open
                            || revision.is_some_and(|r| d.revision != r)
                            || core
                                .modules()
                                .is_some_and(|m| m.registry.handles_decision(&d.subject_type))
                            || crate::orchestrator::validate_decision_choice(&d, &choice_owned)
                                .is_err()
                            || !crate::orchestrator::decides_on_result(
                                &d.kind,
                                &d.subject_type,
                                &choice_owned,
                            )
                        {
                            return Ok(None);
                        }
                        Ok(d.item_id)
                    }
                    OwnedDecisionGitCaller::Delegated {
                        ws,
                        category,
                        confidence_pct,
                    } => {
                        if d.workspace_id != ws
                            || d.status != steve_types::DecisionStatus::Open
                            || revision.is_some_and(|r| d.revision != r)
                        {
                            return Ok(None);
                        }
                        if d.subject_type == "release" {
                            return Err(crate::error::CoreError::Status(
                                403,
                                "only the owner can answer a release approval card".into(),
                            ));
                        }
                        if crate::delegated_approval::classify_decision(&d)
                            != crate::delegated_approval::CandidateClassification::Eligible(
                                category,
                            )
                        {
                            return Err(crate::error::CoreError::Status(
                                400,
                                format!(
                                    "unsupported delegated decision: {}/{}",
                                    d.kind, d.subject_type
                                ),
                            ));
                        }
                        let active = core.store().store().read(|r| {
                            steve_store::delegated_approval::is_active_for(
                                r,
                                &ws,
                                category,
                                confidence_pct,
                            )
                        })?;
                        if !active
                            || crate::orchestrator::validate_decision_choice(&d, &choice_owned)
                                .is_err()
                            || !crate::orchestrator::decides_on_result(
                                &d.kind,
                                &d.subject_type,
                                &choice_owned,
                            )
                        {
                            return Ok(None);
                        }
                        Ok(d.item_id)
                    }
                }
            },
        ))
        .await
        .map_err(|e| crate::error::CoreError::Msg(format!("git_before_decision task: {e}")))??;
        if let Some(item) = item_id
            && self.node_git().is_some()
        {
            self.git_before_async(&item).await;
        }
        Ok(())
    }

    fn prepare_git_before(&self, item: &str) -> Option<(Arc<dyn NodeGit>, u64, Want, Duration)> {
        let port = self.node_git()?;
        if !port.on_node(item) {
            return None;
        }
        let deadline = self.git_gather_timeout();
        let (ask, want) = {
            let mut t = self.tx();
            let Ok(Some(i)) = t.db().item(item) else {
                return None;
            };
            let want = t.git_want(&i);
            let s = t.st.git.entry(item.into()).or_default();
            s.asked += 1;
            s.running = Some((s.asked, now(), want.clone()));
            (s.asked, want)
        };
        Some((port, ask, want, deadline))
    }

    fn clear_git_running(&self, item: &str, ask: u64) {
        let mut t = self.tx();
        if let Some(s) = t.st.git.get_mut(item)
            && s.running.as_ref().is_some_and(|(a, _, _)| *a == ask)
        {
            s.running = None;
        }
    }

    fn prepare_branch_unpushed_for_project(&self, item: &str) -> Option<ProjectBranchFetch> {
        let port = self.node_git()?;
        let deadline = self.git_gather_timeout();
        let t = self.tx();
        let i = t.db().item(item).ok()??;
        let branch = i
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())?;
        let p = t.db().project(i.project_id.as_deref()).ok()??;
        if p.kind != "git" {
            return None;
        }
        let default_branch = t.project_target_branch(&i.workspace_id, &p.id);
        Some(ProjectBranchFetch {
            port,
            project_id: p.id,
            branch: branch.to_string(),
            default_branch,
            deadline,
        })
    }

    fn finish_branch_unpushed_for_project(
        &self,
        item: &str,
        project_id: String,
        branch: String,
        default_branch: Option<String>,
        res: BranchUnpushedResult,
    ) {
        let mut t = self.tx();
        if let Some(slot) = t.st.git.get_mut(item)
            && !matches!(slot.last, Some((_, Ok(None))))
        {
            slot.last = None;
            slot.fresh = false;
            slot.taken_in = 0;
        }
        t.st.branch_unpushed.insert(
            item.into(),
            BranchUnpushedSlot {
                project_id: Some(project_id),
                branch,
                default_branch,
                result: res,
                fresh: true,
                taken_in: 0,
            },
        );
    }

    fn finish_git_before(&self, item: &str, ask: u64, want: Want, got: Gathered) {
        let mut t = self.tx();
        let s = t.st.git.entry(item.into()).or_default();
        if s.running.as_ref().is_some_and(|(a, _, _)| *a == ask) {
            s.running = None;
        }
        /* only the newest ask makes them fresh; a gathering of an older one still running stays */
        if s.asked == ask {
            s.last = Some((want, got));
            s.fresh = true;
            s.taken_in = 0;
            t.st.branch_unpushed.remove(item);
        }
    }

    /// A gathering came back: kept, and the closing it was for is checked again (with the
    /// release reports that waited for it). One asked for meanwhile runs now.
    pub(crate) fn git_arrived(&self, item: &str, ask: u64, want: Want, got: Gathered) {
        let mut t = self.tx();
        let s = t.st.git.entry(item.into()).or_default();
        if s.running.as_ref().is_some_and(|(a, _, _)| *a != ask) {
            return;
        }
        s.running = None;
        if s.asked > ask {
            /* asked again (or invalidated) while it ran: what it found may be older than that ask */
            s.last = Some((want, got));
            let Ok(Some(i)) = t.db().item(item) else {
                return;
            };
            if i.phase == CLOSING {
                t.git_gather(&i);
            }
            return;
        }
        s.last = Some((want, got));
        s.fresh = true;
        s.taken_in = 0;
        t.st.branch_unpushed.remove(item);
        match t.db().item(item) {
            Ok(Some(i)) if i.phase == CLOSING => {
                if let Err(e) = t.evaluate_cycle_close(item) {
                    tracing::warn!(item, "closing check: {e}");
                }
            }
            _ => {}
        }
    }
}

impl Tx<'_> {
    /// Whether the item's git is read on its Node.
    pub(crate) fn git_on_node(&self, item: &str) -> bool {
        self.c.node_git().is_some_and(|g| g.on_node(item))
    }

    /// What a gathering for `i` asks now: the item's worktree path, the frozen fingerprint, and
    /// its branch.
    pub(crate) fn git_want(&self, i: &Item) -> Want {
        let frozen = i
            .closing
            .clone()
            .filter(|c| i.phase == CLOSING && c.kind == CloseKind::Complete)
            .and_then(|c| c.fingerprint);
        let default_branch = i
            .project_id
            .as_deref()
            .and_then(|pid| self.project_target_branch(&i.workspace_id, pid));
        Want {
            cwd: i.cwd.clone().filter(|c| !c.is_empty()),
            frozen,
            branch: i.branch.clone().filter(|b| !b.is_empty()),
            default_branch,
        }
    }

    /// Marks any previously gathered (or in-flight) git facts for `item` stale when its closing
    /// is invalidated so a subsequent delivery gathers fresh facts.
    pub(crate) fn git_invalidate(&mut self, item: &str) {
        if let Some(s) = self.st.git.get_mut(item) {
            s.fresh = false;
            s.taken_in = 0;
            if s.running.is_some() {
                s.asked += 1;
            }
        }
        self.st.branch_unpushed.remove(item);
    }

    pub(crate) fn branch_unpushed_seen(
        &mut self,
        item: &Item,
        seen: Option<&Seen>,
    ) -> Option<BranchUnpushedResult> {
        let want = self.git_want(item);
        let want_branch = want.branch.as_deref()?;
        let seq = self.st.tx_seq;
        if let Some(s) = seen {
            if s.want.branch.as_deref() == Some(want_branch)
                && s.want.cwd == want.cwd
                && s.want.default_branch == want.default_branch
                && let Some(res) = s.branch_unpushed.as_ref()
            {
                return Some(res.clone());
            }
            return None;
        }
        if let Some(slot) = self.st.git.get_mut(&item.id)
            && let Some((last_want, got)) = &slot.last
            && last_want.branch.as_deref() == Some(want_branch)
            && last_want.cwd == want.cwd
            && last_want.default_branch == want.default_branch
            && (slot.fresh || slot.taken_in == seq)
        {
            match got {
                Ok(Some(s)) => {
                    if let Some(res) = s.branch_unpushed.as_ref() {
                        slot.fresh = false;
                        slot.taken_in = seq;
                        return Some(res.clone());
                    }
                }
                Err(e) => {
                    slot.fresh = false;
                    slot.taken_in = seq;
                    return Some(Err(e.clone()));
                }
                Ok(None) => {}
            }
        }
        if let Some(slot) = self.st.branch_unpushed.get_mut(&item.id)
            && slot.project_id.as_deref() == item.project_id.as_deref()
            && slot.branch == want_branch
            && slot.default_branch == want.default_branch
            && (slot.fresh || slot.taken_in == seq)
        {
            slot.fresh = false;
            slot.taken_in = seq;
            return Some(slot.result.clone());
        }
        None
    }

    /// Starts a gathering for `i` (one at a time; one asked for while it runs runs after it).
    pub(crate) fn git_gather(&mut self, i: &Item) {
        let Some(port) = self.c.node_git() else {
            return;
        };
        let want = self.git_want(i);
        let t = now();
        let polling = self.st.git_polling;
        let s = self.st.git.entry(i.id.clone()).or_default();
        if let Some((_, since, serves)) = &s.running
            && t - since < GATHER_STUCK_MS
        {
            /* the periodic check asking for the same facts again is no reason to outdate them
             * (else a gathering slower than its period never comes back fresh); anything else
             * runs again after it */
            if !(polling && *serves == want) {
                s.asked += 1;
            }
            return;
        }
        s.asked += 1;
        let ask = s.asked;
        s.running = Some((ask, t, want.clone()));
        let (core, item, deadline) = (self.c.clone(), i.id.clone(), self.c.git_gather_timeout());
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(async move {
                    let got =
                        match tokio::time::timeout(deadline, gather(&*port, &item, want.clone()))
                            .await
                        {
                            Ok(res) => res,
                            Err(_) => {
                                tracing::warn!(
                                    item = %item,
                                    timeout_ms = deadline.as_millis() as u64,
                                    "node git_gather timed out"
                                );
                                Err("timed out".into())
                            }
                        };
                    let _ = tokio::task::spawn_blocking(move || {
                        core.git_arrived(&item, ask, want, got)
                    })
                    .await;
                });
            }
            Err(_) => {
                detach(move || {
                    let item_for_rpc = item.clone();
                    let want_for_rpc = want.clone();
                    let got = block_on(async move {
                        match tokio::time::timeout(
                            deadline,
                            gather(&*port, &item_for_rpc, want_for_rpc),
                        )
                        .await
                        {
                            Ok(res) => res,
                            Err(_) => {
                                tracing::warn!(
                                    item = %item_for_rpc,
                                    timeout_ms = deadline.as_millis() as u64,
                                    "node git_gather timed out"
                                );
                                Err("timed out".into())
                            }
                        }
                    })
                    .unwrap_or_else(|| Err("no runtime".into()));
                    core.git_arrived(&item, ask, want, got);
                });
            }
        }
    }

    /// The facts gathered for `i` to decide on in this critical section: fresh ones (taken now,
    /// and again by the same section), else a gathering starts and `None`. Facts gathered for
    /// another closing, branch, or worktree than the one there is now are not fresh.
    pub(crate) fn git_take(&mut self, i: &Item) -> Option<Gathered> {
        let seq = self.st.tx_seq;
        let want = self.git_want(i);
        let s = self.st.git.entry(i.id.clone()).or_default();
        let usable = match &s.last {
            Some((last_want, _)) => *last_want == want,
            None => false,
        };
        if usable && (s.fresh || s.taken_in == seq) {
            s.fresh = false;
            s.taken_in = seq;
            return s.last.as_ref().map(|(_, got)| got.clone());
        }
        self.git_gather(i);
        None
    }

    /// The last facts gathered for `item`, fresh or not (what a projection may show).
    #[cfg(test)]
    pub(crate) fn git_seen(&self, item: &str) -> Option<&Seen> {
        match &self.st.git.get(item)?.last.as_ref()?.1 {
            Ok(Some(s)) => Some(s),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn git_running(&self, item: &str) -> bool {
        self.st.git.get(item).is_some_and(|s| s.running.is_some())
    }

    #[cfg(test)]
    pub(crate) fn git_fresh(&self, item: &str) -> bool {
        self.st.git.get(item).is_some_and(|s| s.fresh)
    }

    /// The rebase before a release of an item on a Node: done there off the lock, its outcome
    /// handled as the Hub's own rebase is (`rebase_for_release`); the release starts only if the
    /// rebase went through and the item still waits for that release.
    pub(crate) fn rebase_on_node(&mut self, item_id: &str, branch: &str, to: &To, decision: &str) {
        let Some(port) = self.c.node_git() else {
            return;
        };
        let (core, item, branch, to) = (
            self.c.clone(),
            item_id.to_string(),
            branch.to_string(),
            to.clone(),
        );
        /* one rebase per approval: the ledger takes the same operation once */
        let operation = format!("rebase-{decision}");
        let finish_rebase = move |outcome| {
            let mut t = core.tx();
            match t.rebased(&item, &branch, &to, outcome) {
                Ok(true) => {
                    if let Err(e) = t.start_release(&branch, &item) {
                        tracing::error!(item, "release after the rebase: {e}");
                    }
                }
                Ok(false) => {}
                Err(e) => tracing::error!(item, "rebase before the release: {e}"),
            }
        };
        let item_for_run = item_id.to_string();
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(async move {
                    let outcome = match tokio::time::timeout(
                        REBASE_DEADLINE,
                        rebase(&*port, &item_for_run, &operation),
                    )
                    .await
                    {
                        Ok(res) => res,
                        Err(_) => {
                            tracing::warn!(
                                item = %item_for_run,
                                operation = %operation,
                                timeout_ms = REBASE_DEADLINE.as_millis() as u64,
                                "node rebase timed out"
                            );
                            crate::git::Rebase::Error("结果未知（超时），不会自动重试".into())
                        }
                    };
                    let _ = tokio::task::spawn_blocking(move || finish_rebase(outcome)).await;
                });
            }
            Err(_) => {
                detach(move || {
                    let outcome = block_on(async move {
                        match tokio::time::timeout(
                            REBASE_DEADLINE,
                            rebase(&*port, &item_for_run, &operation),
                        )
                        .await
                        {
                            Ok(res) => res,
                            Err(_) => {
                                tracing::warn!(
                                    item = %item_for_run,
                                    operation = %operation,
                                    timeout_ms = REBASE_DEADLINE.as_millis() as u64,
                                    "node rebase timed out"
                                );
                                crate::git::Rebase::Error("结果未知（超时），不会自动重试".into())
                            }
                        }
                    })
                    .unwrap_or_else(|| crate::git::Rebase::Error("no runtime".into()));
                    finish_rebase(outcome);
                });
            }
        }
    }
}

/// The per-item git state the core keeps.
pub(crate) type Slots = HashMap<String, Slot>;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use steve_node_api as na;

    use super::{Applied, Ask, NodeGit, rebase};

    struct TruncatedStatusPort {
        apply_called: AtomicBool,
    }

    #[async_trait]
    impl NodeGit for TruncatedStatusPort {
        fn on_node(&self, _item: &str) -> bool {
            true
        }

        async fn facts(&self, _item: &str, _q: Ask) -> na::ApiResult<na::GitFacts> {
            Ok(na::GitFacts {
                revision: na::Revision::new("rev1").unwrap(),
                head: "abc1234".into(),
                branch: Some("steve/st-1".into()),
                dirty: true,
                refs: vec![],
                ranges: vec![],
                reads: vec![
                    na::GitReadFact {
                        read: na::GitRead::Status,
                        observed: "abc1234".into(),
                        answer: na::GitAnswer::Status {
                            entries: vec![na::StatusEntry {
                                path: na::RelPath::new("untracked.txt").unwrap(),
                                code: "??".into(),
                            }],
                            truncated: true,
                            total: None,
                        },
                    },
                    na::GitReadFact {
                        read: na::GitRead::IsAncestor {
                            ancestor: "main".into(),
                            of: "HEAD".into(),
                        },
                        observed: "abc1234".into(),
                        answer: na::GitAnswer::IsAncestor { yes: true },
                    },
                ],
            })
        }

        async fn apply(
            &self,
            _item: &str,
            _operation: &str,
            _subject: &str,
            _on: &na::GitFacts,
            _action: na::GitAction,
        ) -> Applied {
            self.apply_called.store(true, Ordering::SeqCst);
            Applied::Failed(na::Error::new(na::Code::Busy, " M tracked.rs"))
        }
    }

    #[tokio::test]
    async fn rebase_does_not_skip_dirty_check_when_status_is_truncated() {
        let port = TruncatedStatusPort {
            apply_called: AtomicBool::new(false),
        };
        let outcome = rebase(&port, "ST-1", "op-1").await;
        assert!(
            port.apply_called.load(Ordering::SeqCst),
            "truncated status listing must not bypass Node dirty check via on_main shortcut"
        );
        assert_eq!(outcome, crate::git::Rebase::Dirty(" M tracked.rs".into()));
    }
}
