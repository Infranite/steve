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

/// How long one gathering (or a rebase) may take before it counts as unknown.
const GATHER_DEADLINE: Duration = Duration::from_secs(180);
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
}

/// Maximum commits fetched inside [`GitRead::BranchUnpushed`] for decision card formatting.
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
pub(crate) type BranchUnpushedSlots = HashMap<String, (String, BranchUnpushedResult)>;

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
    /// Deterministic unpushed-branch facts for `want.branch`, gathered in the same Node read when supported.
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

/// Runs `f` to completion from synchronous code that holds no lock: on the caller's runtime when
/// there is one (a blocking thread of it), else on a small one of its own.
pub(crate) fn block_on<F: std::future::Future>(f: F) -> Option<F::Output> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => Some(match h.runtime_flavor() {
            tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| h.block_on(f))
            }
            _ => h.block_on(f),
        }),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .map(|rt| rt.block_on(f)),
    }
}

#[derive(Clone, Copy)]
enum BranchFactsTarget<'a> {
    Item(&'a str),
    Project(&'a str),
}

async fn query_branch_target(
    port: &dyn NodeGit,
    target: BranchFactsTarget<'_>,
    ask: Ask,
) -> na::ApiResult<na::GitFacts> {
    match target {
        BranchFactsTarget::Item(id) => port.facts(id, ask).await,
        BranchFactsTarget::Project(pid) => port.project_facts(pid, ask).await,
    }
}

async fn fetch_branch_unpushed_legacy(
    port: &dyn NodeGit,
    target: BranchFactsTarget<'_>,
    branch: &str,
) -> BranchUnpushedResult {
    let head_ref = format!("refs/heads/{branch}");
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let facts = query_branch_target(
        port,
        target,
        Ask {
            refs: vec![head_ref.clone(), remote_ref.clone()],
            ranges: vec![],
            fetch: false,
            reads: vec![
                na::GitRead::RemoteUrl {
                    remote: "origin".into(),
                },
                na::GitRead::DefaultBranch,
            ],
            heads_only: true,
        },
    )
    .await
    .map_err(|e| format!("legacy branch verification failed: {}", e.safe_detail))?;

    let head_sha = facts
        .refs
        .iter()
        .find(|(name, _)| name == &head_ref)
        .and_then(|(_, sha)| sha.clone());
    let Some(head_sha) = head_sha else {
        return Ok(BranchUnpushedFacts {
            branch: branch.to_string(),
            branch_exists: false,
            head_sha: None,
            has_remotes: false,
            unpushed_commits: 0,
            landed_on_default: false,
            default_branch: None,
            commits: vec![],
            files_changed: 0,
            insertions: 0,
            deletions: 0,
            changed_files: vec![],
        });
    };

    let remote_sha = facts
        .refs
        .iter()
        .find(|(name, _)| name == &remote_ref)
        .and_then(|(_, sha)| sha.clone());
    let has_remotes = matches!(
        facts.reads.first().map(|r| &r.answer),
        Some(na::GitAnswer::RemoteUrl { url: Some(_) })
    ) || remote_sha.is_some();

    if !has_remotes {
        return Ok(BranchUnpushedFacts {
            branch: branch.to_string(),
            branch_exists: true,
            head_sha: Some(head_sha),
            has_remotes: false,
            unpushed_commits: 0,
            landed_on_default: false,
            default_branch: None,
            commits: vec![],
            files_changed: 0,
            insertions: 0,
            deletions: 0,
            changed_files: vec![],
        });
    }

    let default_branch = match facts.reads.get(1).map(|r| &r.answer) {
        Some(na::GitAnswer::DefaultBranch { branch: b }) => b.clone(),
        _ => None,
    };

    if remote_sha.as_deref() == Some(head_sha.as_str()) {
        return Ok(BranchUnpushedFacts {
            branch: branch.to_string(),
            branch_exists: true,
            head_sha: Some(head_sha),
            has_remotes: true,
            unpushed_commits: 0,
            landed_on_default: false,
            default_branch: default_branch.map(|b| format!("origin/{b}")),
            commits: vec![],
            files_changed: 0,
            insertions: 0,
            deletions: 0,
            changed_files: vec![],
        });
    }

    let Some(db) = default_branch else {
        return Err("legacy Node lacks git-unpushed-v1 and has no default branch".into());
    };
    let origin_default_ref = format!("refs/remotes/origin/{db}");
    let mut ranges = vec![(origin_default_ref.clone(), head_ref.clone())];
    if remote_sha.is_some() {
        ranges.push((remote_ref.clone(), head_ref.clone()));
    }
    let follow = query_branch_target(
        port,
        target,
        Ask {
            refs: vec![origin_default_ref.clone()],
            ranges,
            fetch: false,
            reads: vec![na::GitRead::Landed {
                commit: head_sha.clone(),
                onto: origin_default_ref.clone(),
            }],
            heads_only: true,
        },
    )
    .await
    .map_err(|e| format!("legacy branch verification failed: {}", e.safe_detail))?;

    let origin_default_exists = follow
        .refs
        .iter()
        .any(|(name, sha)| name == &origin_default_ref && sha.is_some());
    if !origin_default_exists {
        return Err("legacy Node lacks git-unpushed-v1 and origin default ref is absent".into());
    }

    let unpushed_commits = if let Some(remote_range) = follow.ranges.get(1) {
        remote_range.ahead
    } else if let Some(def_range) = follow.ranges.first() {
        def_range.ahead
    } else {
        return Err("legacy Node returned no range facts".into());
    };
    let landed_on_default = matches!(
        follow.reads.first().map(|r| &r.answer),
        Some(na::GitAnswer::Landed { commit: Some(_) })
    ) || follow
        .ranges
        .first()
        .is_some_and(|r| r.ahead == 0 && r.merge_base.as_deref() == Some(head_sha.as_str()));

    Ok(BranchUnpushedFacts {
        branch: branch.to_string(),
        branch_exists: true,
        head_sha: Some(head_sha),
        has_remotes: true,
        unpushed_commits,
        landed_on_default,
        default_branch: Some(format!("origin/{db}")),
        commits: vec![],
        files_changed: 0,
        insertions: 0,
        deletions: 0,
        changed_files: vec![],
    })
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

async fn fetch_branch_unpushed(
    port: &dyn NodeGit,
    target: BranchFactsTarget<'_>,
    branch: &str,
) -> BranchUnpushedResult {
    let ask = Ask {
        refs: vec![],
        ranges: vec![],
        fetch: false,
        reads: vec![na::GitRead::BranchUnpushed {
            branch: branch.to_string(),
            max_commits: UNPUSHED_CARD_MAX_COMMITS,
        }],
        heads_only: true,
    };
    match query_branch_target(port, target, ask).await {
        Ok(f) => parse_branch_unpushed_answer(branch, &f),
        Err(e) if e.code == na::Code::Unsupported => {
            fetch_branch_unpushed_legacy(port, target, branch).await
        }
        Err(e) => Err(e.safe_detail),
    }
}

/// Gathers `want` for `item` through `port`.
pub(crate) async fn gather(port: &dyn NodeGit, item: &str, want: Want) -> Gathered {
    let mut refs = vec!["main".to_string()];
    let mut reads = vec![na::GitRead::Fingerprint];
    if let Some(b) = &want.branch {
        refs.push(format!("refs/heads/{b}"));
        reads.push(na::GitRead::BranchUnpushed {
            branch: b.clone(),
            max_commits: UNPUSHED_CARD_MAX_COMMITS,
        });
    }
    let ask = Ask {
        refs: refs.clone(),
        reads,
        ..Default::default()
    };
    let (f, branch_unpushed) = match port.facts(item, ask).await {
        Ok(f) => {
            let unpushed = want
                .branch
                .as_deref()
                .map(|b| parse_branch_unpushed_answer(b, &f));
            (f, unpushed)
        }
        // a workspace that is no git checkout with a commit
        Err(e) if e.code == na::Code::Invalid => return Ok(None),
        Err(e) if e.code == na::Code::Unsupported && want.branch.is_some() => {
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
                Err(e) if e.code == na::Code::Invalid => return Ok(None),
                Err(e) => return Err(e.safe_detail),
            };
            let branch = want.branch.as_deref().expect("checked is_some");
            let unpushed = Some(
                fetch_branch_unpushed_legacy(port, BranchFactsTarget::Item(item), branch).await,
            );
            (f, unpushed)
        }
        Err(e) => return Err(e.safe_detail),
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
    /// none. Nothing for an item that is not on a Node.
    pub(crate) fn git_before(&self, item: &str) {
        let Some(port) = self.node_git() else {
            return;
        };
        let mut need_project_fallback = !port.on_node(item);
        if !need_project_fallback {
            let (ask, want) = {
                let mut t = self.tx();
                let Ok(Some(i)) = t.db().item(item) else {
                    return;
                };
                let want = t.git_want(&i);
                let s = t.st.git.entry(item.into()).or_default();
                s.asked += 1;
                s.running = Some((s.asked, now(), want.clone()));
                (s.asked, want)
            };
            let Some(got) = block_on(async {
                tokio::time::timeout(GATHER_DEADLINE, gather(&*port, item, want.clone()))
                    .await
                    .unwrap_or_else(|_| Err("timed out".into()))
            }) else {
                let mut t = self.tx();
                if let Some(s) = t.st.git.get_mut(item)
                    && s.running.as_ref().is_some_and(|(a, _, _)| *a == ask)
                {
                    s.running = None;
                }
                return;
            };
            if matches!(got, Ok(None)) {
                need_project_fallback = true;
            }
            let mut t = self.tx();
            let s = t.st.git.entry(item.into()).or_default();
            if s.running.as_ref().is_some_and(|(a, _, _)| *a == ask) {
                s.running = None;
            }
            /* only the newest ask makes them fresh; a gathering of an older one still running stays */
            if s.asked == ask {
                if matches!(got, Ok(Some(ref seen)) if seen.branch_unpushed.is_some()) {
                    t.st.branch_unpushed.remove(item);
                }
                t.st.git.entry(item.into()).or_default().last = Some((want, got));
                t.st.git.entry(item.into()).or_default().fresh = true;
            }
        }
        if need_project_fallback {
            self.gather_branch_unpushed_for_project(&*port, item);
        }
    }

    fn gather_branch_unpushed_for_project(&self, port: &dyn NodeGit, item: &str) {
        let (project_id, branch) = {
            let t = self.tx();
            let Ok(Some(i)) = t.db().item(item) else {
                return;
            };
            let Some(branch) = i.branch.as_deref().map(str::trim).filter(|b| !b.is_empty()) else {
                return;
            };
            let Ok(Some(p)) = t.db().project(i.project_id.as_deref()) else {
                return;
            };
            if p.kind != "git" {
                return;
            }
            (p.id, branch.to_string())
        };
        let Some(res) = block_on(async {
            tokio::time::timeout(
                GATHER_DEADLINE,
                fetch_branch_unpushed(port, BranchFactsTarget::Project(&project_id), &branch),
            )
            .await
            .unwrap_or_else(|_| Err("timed out".into()))
        }) else {
            return;
        };
        let mut t = self.tx();
        if let Some(slot) = t.st.git.get_mut(item) {
            slot.last = None;
            slot.fresh = false;
        }
        t.st.branch_unpushed.insert(item.into(), (branch, res));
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
        Want {
            cwd: i.cwd.clone().filter(|c| !c.is_empty()),
            frozen,
            branch: i.branch.clone().filter(|b| !b.is_empty()),
        }
    }

    /// Marks any previously gathered (or in-flight) git facts for `item` stale when its closing
    /// is invalidated so a subsequent delivery gathers fresh facts.
    pub(crate) fn git_invalidate(&mut self, item: &str) {
        if let Some(s) = self.st.git.get_mut(item) {
            s.fresh = false;
            if s.running.is_some() {
                s.asked += 1;
            }
        }
        self.st.branch_unpushed.remove(item);
    }

    pub(crate) fn branch_unpushed_seen<'a>(
        &'a self,
        item: &Item,
        seen: Option<&'a Seen>,
    ) -> Option<std::result::Result<&'a BranchUnpushedFacts, &'a str>> {
        let want_branch = item
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty());
        if let Some(res) = seen.and_then(|s| s.branch_unpushed.as_ref())
            && seen.and_then(|s| s.want.branch.as_deref()) == want_branch
        {
            return Some(res.as_ref().map_err(String::as_str));
        }
        if let Some(slot) = self.st.git.get(&item.id)
            && let Some((want, got)) = &slot.last
            && want.branch.as_deref() == want_branch
        {
            match got {
                Ok(Some(s)) => {
                    if let Some(res) = s.branch_unpushed.as_ref() {
                        return Some(res.as_ref().map_err(String::as_str));
                    }
                }
                Err(e) => return Some(Err(e.as_str())),
                Ok(None) => {}
            }
        }
        if let Some((b, res)) = self.st.branch_unpushed.get(&item.id)
            && Some(b.as_str()) == want_branch
        {
            return Some(res.as_ref().map_err(String::as_str));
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
        let (core, item) = (self.c.clone(), i.id.clone());
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(async move {
                    let got =
                        tokio::time::timeout(GATHER_DEADLINE, gather(&*port, &item, want.clone()))
                            .await
                            .unwrap_or_else(|_| Err("timed out".into()));
                    let _ = tokio::task::spawn_blocking(move || {
                        core.git_arrived(&item, ask, want, got)
                    })
                    .await;
                });
            }
            Err(_) => {
                detach(move || {
                    let got = block_on(async {
                        tokio::time::timeout(GATHER_DEADLINE, gather(&*port, &item, want.clone()))
                            .await
                            .unwrap_or_else(|_| Err("timed out".into()))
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
                    let outcome = tokio::time::timeout(
                        GATHER_DEADLINE,
                        rebase(&*port, &item_for_run, &operation),
                    )
                    .await
                    .unwrap_or_else(|_| {
                        crate::git::Rebase::Error("结果未知（超时），不会自动重试".into())
                    });
                    let _ = tokio::task::spawn_blocking(move || finish_rebase(outcome)).await;
                });
            }
            Err(_) => {
                detach(move || {
                    let outcome = block_on(async {
                        tokio::time::timeout(
                            GATHER_DEADLINE,
                            rebase(&*port, &item_for_run, &operation),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            crate::git::Rebase::Error("结果未知（超时），不会自动重试".into())
                        })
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
