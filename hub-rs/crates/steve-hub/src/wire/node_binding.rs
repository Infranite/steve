//! Read-only planning for local Node workspaces. No mkdir, git probe or business mutation here.
//! Existing cwd wins, exactly as core's start path does; new work uses project metadata. The Node
//! verifies repository/path identity when preparing. Roots use the same stable path identity.
use super::node_runtime::Binding;
use sha2::Digest as _;
use std::path::{Path, PathBuf};
use steve_node_api::*;
use steve_store::{Store, StoreError};

fn lexical_review_bucket(workspace_id: &str, project_id: &str, repo_path: &str) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(workspace_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(project_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(repo_path.trim_end_matches('/').as_bytes());
    let h = hex::encode(hasher.finalize());
    h[..16].to_string()
}

pub(crate) fn root_id(path: &Path) -> Option<RootId> {
    if !path.is_absolute() {
        return None;
    }
    let trimmed = path.to_str()?.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    host_root_id(trimmed)
}

/// Convert a remote `directory` binding path into a [`RootPath`]:
/// - Absolute path (registered via `host.register_root`): deterministic [`host_root_id`] with empty `rel`.
/// - Root-relative path (`<root_id>` or `<root_id>/<rel>`): explicit [`RootId`] + [`RelPath`].
pub(crate) fn remote_dir_root_path(path: &str) -> Option<RootPath> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return None;
    }
    if trimmed.starts_with('/') {
        return Some(RootPath {
            root: host_root_id(trimmed)?,
            rel: RelPath::new("").ok()?,
        });
    }
    let (root, rel) = trimmed.split_once('/').unwrap_or((trimmed, ""));
    Some(RootPath {
        root: RootId::new(root).ok()?,
        rel: RelPath::new(rel).ok()?,
    })
}

fn at(path: &str) -> Option<RootPath> {
    Some(RootPath {
        root: root_id(Path::new(path))?,
        rel: RelPath::new("").ok()?,
    })
}

/// A binding is only a plan. The coordinator must bind it before routing a new session. Imported,
/// ended, read-only, cross-workspace or unrecognized permission settings fail closed.
/// `perm`: the harness mode the session is meant to start in (the workspace approval policy; `None`: the asking mode). `allows`: whether the Node takes a directory (its roots); a directory it does not take
/// plans nothing, and the session is refused.
pub fn binding_for(
    store: &Store,
    session: &str,
    perm: Option<&str>,
    allows: &dyn Fn(&RootPath) -> bool,
) -> Option<Binding> {
    binding_with(store, session, perm, allows, None)
}

/// [`binding_for`] on a Node that makes the items' worktrees (`worktrees`: Steve's worktrees
/// directory, one of its roots). An item of a git project working on its own worktree there
/// (`<worktrees>/<item id>` on its branch, made or not yet) gets a worktree plan at that very place:
/// the Node makes it, adopts one that is there already only if it is that worktree, and makes it
/// again after a tidy. An item whose workspace the Node first prepared as an existing directory
/// keeps that plan (the same resource is never prepared otherwise).
pub fn binding_with(
    store: &Store,
    session: &str,
    perm: Option<&str>,
    allows: &dyn Fn(&RootPath) -> bool,
    worktrees: Option<&Path>,
) -> Option<Binding> {
    plan(store, session, perm, allows, worktrees).ok()
}

/// Why a session has no binding on the local Node ([`plan`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unbound {
    /// Its rows could not be read, or a name in them is no valid id: maybe only for now.
    Unreadable,
    /// No such session.
    Missing,
    Ended,
    /// Imported from a harness's history: read only.
    ReadOnly,
    /// Not a session of Steve's on this machine.
    NotHere,
    /// It belongs to no item, or its item is in another workspace (or gone).
    NoItem,
    /// Its item's project is archived.
    Archived,
    /// Its bot is gone, disabled or in another workspace.
    Bot,
    /// A permission mode the Node path cannot express.
    Mode(String),
    /// Its directory is not one the Node takes (none of its roots).
    OutsideRoots,
}

impl Unbound {
    /// Whether this holds for good: a session that is not bound now never will be, as it is.
    /// An unreadable row may read fine the next time.
    pub fn is_permanent(&self) -> bool {
        !matches!(self, Unbound::Unreadable)
    }
}

/// [`binding_with`], saying why when there is no binding.
pub fn plan(
    store: &Store,
    session: &str,
    perm: Option<&str>,
    allows: &dyn Fn(&RootPath) -> bool,
    worktrees: Option<&Path>,
) -> Result<Binding, Unbound> {
    use Unbound::*;
    let s = store
        .sessions()
        .get(session)
        .map_err(|_| Unreadable)?
        .ok_or(Missing)?;
    if s.status == "ended" {
        return Err(Ended);
    }
    if s.readonly != 0 {
        return Err(ReadOnly);
    }
    if s.device_id != "hub" || s.source != "Steve" {
        return Err(NotHere);
    }
    let Some(item_id) = s.item_id.as_deref() else {
        return plan_scope_session(store, "local", s);
    };
    let item = store
        .items()
        .get(item_id)
        .map_err(|_| Unreadable)?
        .ok_or(NoItem)?;
    if item.workspace_id != s.workspace_id {
        return Err(NoItem);
    }
    // an archived project's directories are no roots any more ([`roots`]), its items' included
    if let Some(pid) = &item.project_id
        && store
            .projects()
            .get(pid)
            .map_err(|_| Unreadable)?
            .is_some_and(|p| p.archived)
    {
        return Err(Archived);
    }
    let bot = match s.bot_id.as_deref() {
        Some(id) => Some(store.bots().get(id).map_err(|_| Unreadable)?.ok_or(Bot)?),
        None => None,
    };
    if let Some(b) = &bot
        && (!b.enabled
            || !store
                .bots()
                .in_workspace(&b.id, &s.workspace_id)
                .map_err(|_| Unreadable)?)
    {
        return Err(Bot);
    }
    // A policy can replace the Bot's default, not hide an unrecognized stored setting. The
    // migration resets former widening settings; malformed data still fails closed on binding.
    if let Some(b) = &bot
        && !b.perm_mode.is_empty()
        && PermissionMode::parse(&b.perm_mode).is_none()
    {
        return Err(Mode(b.perm_mode.clone()));
    }
    let mode = perm.unwrap_or(PermissionMode::Ask.as_str());
    let permissions = PermissionMode::parse(mode).ok_or_else(|| Mode(mode.to_string()))?;
    let cwd = if !s.cwd.is_empty() {
        Some(s.cwd.as_str())
    } else {
        item.cwd.as_deref().filter(|p| !p.is_empty())
    };
    let resource = format!("item:{}", item.id);
    let original = prepared_as(store, &resource).map_err(|_| Unreadable)?;
    let prepare = if let Some(cwd) = cwd {
        // Never replace an existing workspace containing user changes with a fresh worktree.
        let path = Path::new(cwd);
        let wt = worktrees.and_then(|w| item_worktree(store, &item, &s.workspace_id, path, w));
        let dir = if let Some(rel) = worktrees.and_then(|w| {
            path.strip_prefix(w)
                .ok()
                .and_then(|r| r.to_str())
                .filter(|r| !r.is_empty())
                .and_then(|r| RelPath::new(r.to_string()).ok())
        }) {
            RootPath {
                root: root_id(worktrees.expect("checked")).ok_or(OutsideRoots)?,
                rel,
            }
        } else if path.file_name().and_then(|n| n.to_str()) == Some(item.id.as_str())
            && (item.project_id.is_none() || item.branch.is_some())
        {
            RootPath {
                root: path.parent().and_then(root_id).ok_or(OutsideRoots)?,
                rel: RelPath::new(item.id.clone()).map_err(|_| Unreadable)?,
            }
        } else {
            at(cwd).ok_or(OutsideRoots)?
        };
        let existing = PrepareKind::Existing { dir };
        match wt {
            Some(wt) if original.as_ref().is_none_or(|k| *k != existing) => wt,
            _ => existing,
        }
    } else if let Some(pid) = &item.project_id {
        let p = store
            .projects()
            .get(pid)
            .map_err(|_| Unreadable)?
            .ok_or(NoItem)?;
        if p.workspace_id != s.workspace_id {
            return Err(NotHere);
        }
        if p.archived {
            return Err(Archived);
        }
        let binding = store
            .read(|r| steve_store::projects::active_binding(r, &s.workspace_id, pid, "local"))
            .map_err(|_| Unreadable)?
            .ok_or(NotHere)?;
        let branch = item
            .branch
            .clone()
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| format!("steve/{}", item.id.to_lowercase()));
        match binding.mode {
            steve_types::ProjectNodeBindingMode::Directory => {
                let local_path = binding.path.as_deref().ok_or(OutsideRoots)?;
                if p.kind == "git" && p.worktree {
                    let is_review = store
                        .read(|r| steve_store::WorkflowRuns(r).is_review_item(&item.id))
                        .map_err(|_| Unreadable)?;
                    let rel_path = if is_review {
                        format!(
                            "{REVIEW_WORKTREES_SUBDIR}/{}/checkout",
                            lexical_review_bucket(&s.workspace_id, pid, local_path)
                        )
                    } else {
                        item.id.clone()
                    };
                    PrepareKind::Worktree {
                        repository: at(local_path).ok_or(OutsideRoots)?,
                        branch,
                        base: p.default_branch.clone(),
                        at: match worktrees {
                            Some(w) => Some(RootPath {
                                root: root_id(w).ok_or(OutsideRoots)?,
                                rel: RelPath::new(rel_path).map_err(|_| Unreadable)?,
                            }),
                            None => None,
                        },
                        review: is_review,
                    }
                } else {
                    PrepareKind::Existing {
                        dir: at(local_path).ok_or(OutsideRoots)?,
                    }
                }
            }
            steve_types::ProjectNodeBindingMode::RemoteGit => {
                let remote_url = p
                    .remote_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .ok_or(NotHere)?;
                PrepareKind::RemoteGit {
                    remote_url: remote_url.to_string(),
                    branch,
                    base: p.default_branch.clone(),
                }
            }
        }
    } else {
        PrepareKind::Scratch
    };
    match &prepare {
        PrepareKind::Existing { dir: at } | PrepareKind::Worktree { repository: at, .. } => {
            if !allows(at) {
                return Err(OutsideRoots);
            }
        }
        PrepareKind::Scratch | PrepareKind::RemoteGit { .. } => {}
    }
    // A resource is immutable on the Node. A project/directory change gets a deterministic
    // identity of its own; retries use the same identity and never rewrite the old workspace.
    let resource =
        workspace_resource(&resource, original.as_ref(), &prepare).map_err(|_| Unreadable)?;
    Ok(Binding {
        session: s.id,
        resource,
        prepare,
        choice: HarnessChoice {
            harness: s.harness,
            model: s.model,
            effort: s.reasoning_effort.non_default(),
        },
        policy: ExecutionPolicy {
            revision: Revision::new(format!("host-{}", bot.as_ref().map_or(0, |b| b.revision)))
                .map_err(|_| Unreadable)?,
            permissions,
            sandbox: SandboxRequirement::None,
            readable: vec![],
            network: NetworkScope::Unrestricted,
            tools: GrantId::new("hub").map_err(|_| Unreadable)?,
        },
    })
}

/// Builds an isolated, read-only (`PermissionMode::Plan`, `PrepareKind::Scratch`) Node binding for
/// an item-less foreground conversation scope session whose immutable `system` binding matches an
/// open live scope generation. Ordinary item-less sessions remain `Err(Unbound::NoItem)`.
fn plan_scope_session(
    store: &Store,
    node_id: &str,
    s: steve_store::Session,
) -> Result<Binding, Unbound> {
    use Unbound::*;
    use steve_store::conversation_scopes::{LiveScopeSessionState, validate_live_scope_session};

    let binding =
        match validate_live_scope_session(store, &s.workspace_id, &s.id).map_err(|_| Unreadable)? {
            LiveScopeSessionState::NotScope => return Err(NoItem),
            LiveScopeSessionState::Denied { .. } => return Err(NotHere),
            LiveScopeSessionState::Active { binding, .. } => binding,
        };
    let bot = match s.bot_id.as_deref() {
        Some(id) => Some(store.bots().get(id).map_err(|_| Unreadable)?.ok_or(Bot)?),
        None => None,
    };
    if let Some(b) = &bot
        && (!b.enabled
            || !store
                .bots()
                .in_workspace(&b.id, &s.workspace_id)
                .map_err(|_| Unreadable)?)
    {
        return Err(Bot);
    }
    if let Some(b) = &bot
        && !b.perm_mode.is_empty()
        && PermissionMode::parse(&b.perm_mode).is_none()
    {
        return Err(Mode(b.perm_mode.clone()));
    }
    let prepare = PrepareKind::Scratch;
    let base_resource = format!("scope:{}:{}", binding.scope_hash, binding.generation);
    let original = prepared_as_on(store, node_id, &base_resource).map_err(|_| Unreadable)?;
    let resource =
        workspace_resource(&base_resource, original.as_ref(), &prepare).map_err(|_| Unreadable)?;
    Ok(Binding {
        session: s.id,
        resource,
        prepare,
        choice: HarnessChoice {
            harness: s.harness,
            model: s.model,
            effort: s.reasoning_effort.non_default(),
        },
        policy: ExecutionPolicy {
            revision: Revision::new(format!("host-{}", bot.as_ref().map_or(0, |b| b.revision)))
                .map_err(|_| Unreadable)?,
            permissions: PermissionMode::Plan,
            sandbox: SandboxRequirement::None,
            readable: vec![],
            network: NetworkScope::Unrestricted,
            tools: GrantId::new("hub").map_err(|_| Unreadable)?,
        },
    })
}

/// The worktree plan of an item working at `cwd` when that is its own worktree in `worktrees`
/// (`<worktrees>/<item id>`, or `<worktrees>/.review/<repo_bucket>/checkout` for review items,
/// on its branch, of its git project on the Hub's device).
fn item_worktree(
    store: &Store,
    item: &steve_store::Item,
    workspace: &str,
    cwd: &Path,
    worktrees: &Path,
) -> Option<PrepareKind> {
    let branch = item.branch.as_deref().filter(|b| !b.is_empty())?;
    let pid = item.project_id.as_deref()?;
    let p = store.projects().get(pid).ok()??;
    if p.workspace_id != workspace || p.archived || p.kind != "git" || !p.worktree {
        return None;
    }
    let binding = store
        .read(|r| steve_store::projects::active_binding(r, workspace, pid, "local"))
        .ok()??;
    if binding.mode != steve_types::ProjectNodeBindingMode::Directory {
        return None;
    }
    let local_path = binding.path.as_deref()?;
    let is_review = store
        .read(|r| steve_store::WorkflowRuns(r).is_review_item(&item.id))
        .unwrap_or(false);
    let (expected_cwd, rel_str) = if is_review {
        let bucket = lexical_review_bucket(workspace, pid, local_path);
        (
            worktrees
                .join(REVIEW_WORKTREES_SUBDIR)
                .join(&bucket)
                .join("checkout"),
            format!("{REVIEW_WORKTREES_SUBDIR}/{bucket}/checkout"),
        )
    } else {
        (worktrees.join(&item.id), item.id.clone())
    };
    if cwd != expected_cwd {
        return None;
    }
    Some(PrepareKind::Worktree {
        repository: at(local_path)?,
        branch: branch.to_string(),
        base: p.default_branch.clone(),
        at: Some(RootPath {
            root: root_id(worktrees)?,
            rel: RelPath::new(rel_str).ok()?,
        }),
        review: is_review,
    })
}

/// The first specification sent for the item's base resource on `node_id`. Later failed or pending
/// requests must not redefine that immutable identity.
fn prepared_as_on(
    store: &Store,
    node_id: &str,
    resource: &str,
) -> Result<Option<PrepareKind>, StoreError> {
    store.read(|r| steve_store::node_sessions::worktree::first_prepare(r, node_id, resource))
}

fn prepared_as(store: &Store, resource: &str) -> Result<Option<PrepareKind>, StoreError> {
    prepared_as_on(store, "local", resource)
}

fn workspace_resource(
    base: &str,
    original: Option<&PrepareKind>,
    desired: &PrepareKind,
) -> ApiResult<String> {
    if original.is_none_or(|kind| kind == desired) {
        return Ok(base.to_string());
    }
    Ok(format!("{base}:workspace:{}", digest_of(desired)?.as_str()))
}

/// Build a workspace/session binding plan for a paired remote Node.
///
/// Supports:
/// - scratch items (`item.project_id == None`) -> [`PrepareKind::Scratch`]
/// - active remote `directory` project bindings -> [`PrepareKind::Worktree`] (git + worktree) or
///   [`PrepareKind::Existing`] targeting [`remote_dir_root_path`]
/// - active remote `remote_git` project bindings -> [`PrepareKind::RemoteGit`] (capability-gated
///   fail-closed via [`Capabilities::supports_remote_git_workspace`])
///
/// Never reuses Hub-local `s.cwd` or `item.cwd` on a remote Node.
pub(super) fn remote_plan(
    store: &Store,
    node_id: &str,
    session: &str,
    perm: Option<&str>,
    remote_caps: Option<&Capabilities>,
) -> Result<Binding, Unbound> {
    use Unbound::*;
    let s = store
        .sessions()
        .get(session)
        .map_err(|_| Unreadable)?
        .ok_or(Missing)?;
    if s.status == "ended" {
        return Err(Ended);
    }
    if s.readonly != 0 {
        return Err(ReadOnly);
    }
    if s.source != "Steve" {
        return Err(NotHere);
    }
    let Some(item_id) = s.item_id.as_deref() else {
        return plan_scope_session(store, node_id, s);
    };
    let item = store
        .items()
        .get(item_id)
        .map_err(|_| Unreadable)?
        .ok_or(NoItem)?;
    if item.workspace_id != s.workspace_id {
        return Err(NoItem);
    }
    let bot = match s.bot_id.as_deref() {
        Some(id) => Some(store.bots().get(id).map_err(|_| Unreadable)?.ok_or(Bot)?),
        None => None,
    };
    if let Some(b) = &bot
        && (!b.enabled
            || !store
                .bots()
                .in_workspace(&b.id, &s.workspace_id)
                .map_err(|_| Unreadable)?)
    {
        return Err(Bot);
    }
    if let Some(b) = &bot
        && !b.perm_mode.is_empty()
        && PermissionMode::parse(&b.perm_mode).is_none()
    {
        return Err(Mode(b.perm_mode.clone()));
    }
    let mode = perm.unwrap_or(PermissionMode::Ask.as_str());
    let permissions = PermissionMode::parse(mode).ok_or_else(|| Mode(mode.to_string()))?;

    let prepare = if let Some(pid) = &item.project_id {
        let p = store
            .projects()
            .get(pid)
            .map_err(|_| Unreadable)?
            .ok_or(NoItem)?;
        if p.workspace_id != s.workspace_id {
            return Err(NotHere);
        }
        if p.archived {
            return Err(Archived);
        }
        let binding = store
            .read(|r| steve_store::projects::active_binding(r, &s.workspace_id, pid, node_id))
            .map_err(|_| Unreadable)?
            .ok_or(NotHere)?;
        let branch = item
            .branch
            .clone()
            .filter(|b| !b.is_empty())
            .unwrap_or_else(|| format!("steve/{}", item.id.to_lowercase()));
        match binding.mode {
            steve_types::ProjectNodeBindingMode::Directory => {
                let raw_path = binding.path.as_deref().ok_or(OutsideRoots)?;
                let repo_at = remote_dir_root_path(raw_path).ok_or(OutsideRoots)?;
                if p.kind == "git" && p.worktree {
                    PrepareKind::Worktree {
                        repository: repo_at,
                        branch,
                        base: p.default_branch.clone(),
                        at: None,
                        review: false,
                    }
                } else {
                    PrepareKind::Existing { dir: repo_at }
                }
            }
            steve_types::ProjectNodeBindingMode::RemoteGit => {
                if !remote_caps.is_some_and(Capabilities::supports_remote_git_workspace) {
                    return Err(NotHere);
                }
                let remote_url = p
                    .remote_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .ok_or(NotHere)?;
                PrepareKind::RemoteGit {
                    remote_url: remote_url.to_string(),
                    branch,
                    base: p.default_branch.clone(),
                }
            }
        }
    } else {
        PrepareKind::Scratch
    };

    let base_resource = format!("item:{}", item.id);
    let original = prepared_as_on(store, node_id, &base_resource).map_err(|_| Unreadable)?;
    let resource =
        workspace_resource(&base_resource, original.as_ref(), &prepare).map_err(|_| Unreadable)?;

    Ok(Binding {
        session: s.id,
        resource,
        prepare,
        choice: HarnessChoice {
            harness: s.harness,
            model: s.model,
            effort: s.reasoning_effort.non_default(),
        },
        policy: ExecutionPolicy {
            revision: Revision::new(format!("host-{}", bot.as_ref().map_or(0, |b| b.revision)))
                .map_err(|_| Unreadable)?,
            permissions,
            sandbox: SandboxRequirement::None,
            readable: vec![],
            network: NetworkScope::Unrestricted,
            tools: GrantId::new("hub").map_err(|_| Unreadable)?,
        },
    })
}

/// Why a paired remote Node may not get a workspace's work ([`remote_refusal`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteRefusal {
    /// Unknown, pending, paused or revoked.
    Inactive,
    /// The user who paired it does not own the workspace.
    NotOwner,
    /// The workspace has members besides the Node's owner, so a run there may be any of theirs.
    Shared,
}

impl RemoteRefusal {
    /// Why, in the current language.
    pub fn why(&self) -> String {
        match self {
            RemoteRefusal::Inactive => steve_i18n::t!("hub.workspaces.offline"),
            RemoteRefusal::NotOwner => steve_i18n::t!("hub.node.remote.not_owner"),
            RemoteRefusal::Shared => steve_i18n::t!("hub.node.remote.shared"),
        }
    }
}

/// Whether the paired remote Node `node` may get `workspace`'s work now, and why not (H1). A
/// remote Node runs its sessions, jobs and commands with its owner's own home and logins, unsandboxed
/// and under whatever policy the Hub sends, so until runs are sandboxed it takes only its owner's
/// own work: it is active, the user who paired it (`nodes.owner`) owns the workspace, and nobody
/// else is a member of it. The Hub records no user per run (an agent works for the workspace's
/// owner, [`super::mcp_extra::owner`]), and any member of a workspace can start or steer a run in
/// it, so the only runs that are surely the owner's are those of a workspace that is theirs alone.
pub(crate) fn remote_refusal(
    r: &mut impl steve_store::Read,
    node: &str,
    workspace: &str,
) -> Result<Option<RemoteRefusal>, StoreError> {
    let admission = steve_store::node_directory::workspace_admission(r, node, workspace)?;
    Ok(match admission {
        None => Some(RemoteRefusal::Inactive),
        Some(a) if !a.active => Some(RemoteRefusal::Inactive),
        Some(a) if !a.owner => Some(RemoteRefusal::NotOwner),
        Some(a) if a.shared => Some(RemoteRefusal::Shared),
        Some(_) => None,
    })
}

/// Whether the paired remote Node `node` may get `workspace`'s work: [`remote_refusal`] has nothing
/// against it.
pub(crate) fn node_takes(
    c: &mut impl steve_store::Read,
    node: &str,
    workspace: &str,
) -> Result<bool, StoreError> {
    Ok(remote_refusal(c, node, workspace)?.is_none())
}

/// The local Node's allowlist: explicit configured roots (`extra`: the scratch and worktree
/// directories) plus project and local session directories, read-write, and knowledge folders,
/// read-only. No filesystem traversal and never `/`. A path that is both stays read-write. Built at
/// boot and again whenever projects or knowledge sources change ([`super::workspaces`]), so a
/// project added after boot binds without a restart and an archived one is refused (with the
/// directories of its items and their sessions).
pub(crate) fn roots(store: &Store, extra: &[PathBuf]) -> Result<Vec<HostRoot>, StoreError> {
    let (rw, ro) = store.read(|r| steve_store::node_sessions::placements::roots(r))?;
    let clean = |raw: String| -> Option<PathBuf> {
        let trimmed = raw.trim_end_matches('/');
        (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
    };
    let mut rw: Vec<PathBuf> = rw.into_iter().filter_map(clean).collect();
    rw.extend(
        extra
            .iter()
            .filter_map(|p| clean(p.to_string_lossy().into_owned())),
    );
    rw.sort();
    rw.dedup();
    let mut ro: Vec<PathBuf> = ro.into_iter().filter_map(clean).collect();
    ro.sort();
    ro.dedup();
    ro.retain(|p| rw.binary_search(p).is_err());
    fn norm_path(p: &Path) -> std::borrow::Cow<'_, Path> {
        if let Ok(rest) = p.strip_prefix("/private") {
            std::borrow::Cow::Owned(Path::new("/").join(rest))
        } else {
            std::borrow::Cow::Borrowed(p)
        }
    }
    let same = |a: &Path, b: &Path| -> bool { norm_path(a) == norm_path(b) };
    let under = |child: &Path, parent: &Path| -> bool {
        let c = norm_path(child);
        let p = norm_path(parent);
        c != p && c.starts_with(&*p)
    };
    let scratch_root = extra
        .iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("scratch"))
        .or_else(|| (extra.len() >= 2).then(|| &extra[0]));
    let worktrees_root = extra
        .iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("worktrees"))
        .or_else(|| extra.get(1));
    let workspaces_root = extra
        .iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("workspaces"))
        .or_else(|| extra.get(2));

    let categorize = |path: &Path, access: RootAccess| -> (RootCategory, &'static str) {
        if access == RootAccess::ReadOnly {
            return (RootCategory::Knowledge, "knowledge folder");
        }
        let name = path.file_name().and_then(|n| n.to_str());
        if scratch_root.is_some_and(|r| same(path, r)) || name == Some("scratch") {
            return (RootCategory::Scratch, "scratch");
        }
        if scratch_root.is_some_and(|r| under(path, r)) {
            return (RootCategory::Scratch, "local workspace");
        }
        if worktrees_root.is_some_and(|r| same(path, r)) || name == Some("worktrees") {
            return (RootCategory::Worktrees, "worktrees");
        }
        if worktrees_root.is_some_and(|r| under(path, r)) {
            return (RootCategory::Worktrees, "local workspace");
        }
        if workspaces_root.is_some_and(|r| same(path, r) || under(path, r))
            || extra.iter().any(|r| same(path, r))
        {
            return (RootCategory::Other, "local workspace");
        }
        (RootCategory::Project, "local workspace")
    };
    let root = |path: PathBuf, access: RootAccess| {
        let (category, display) = categorize(&path, access);
        Some(HostRoot {
            id: root_id(&path)?,
            display: display.into(),
            path,
            access,
            category: Some(category),
        })
    };
    Ok(rw
        .into_iter()
        .map(|p| (p, RootAccess::ReadWrite))
        .chain(ro.into_iter().map(|p| (p, RootAccess::ReadOnly)))
        .filter(|(p, _)| p != Path::new("/"))
        .filter_map(|(p, a)| root(p, a))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::super::node_tools::tests::fixture;
    use super::*;
    #[test]
    fn root_id_ignores_trailing_slashes_and_rejects_filesystem_root() {
        assert_eq!(
            root_id(Path::new("/repo/core/")),
            root_id(Path::new("/repo/core"))
        );
        assert_eq!(
            root_id(Path::new("/repo/core///")),
            root_id(Path::new("/repo/core"))
        );
        assert_eq!(root_id(Path::new("/")), None);
        assert_eq!(root_id(Path::new("///")), None);
    }

    #[test]
    fn changed_workspace_specs_get_stable_distinct_resources() {
        let old = PrepareKind::Scratch;
        let next = PrepareKind::Existing {
            dir: at("/project").unwrap(),
        };
        assert_eq!(
            workspace_resource("item:i1", None, &old).unwrap(),
            "item:i1"
        );
        assert_eq!(
            workspace_resource("item:i1", Some(&old), &old).unwrap(),
            "item:i1"
        );
        let resource = workspace_resource("item:i1", Some(&old), &next).unwrap();
        assert_ne!(resource, "item:i1");
        assert_eq!(
            resource,
            workspace_resource("item:i1", Some(&old), &next).unwrap()
        );
        assert_ne!(
            resource,
            workspace_resource(
                "item:i1",
                Some(&old),
                &PrepareKind::Existing {
                    dir: at("/other").unwrap()
                }
            )
            .unwrap()
        );
    }

    #[tokio::test]
    async fn a_failed_later_spec_never_redefines_a_base_resource() {
        let h = fixture(vec![]).await;
        for (n, kind) in [
            (1, PrepareKind::Scratch),
            (
                2,
                PrepareKind::Existing {
                    dir: at("/project").unwrap(),
                },
            ),
        ] {
            let req = serde_json::to_string(&Command {
                id: OperationId::new(format!("prep{n}")).unwrap(),
                issued_at: Timestamp(1),
                accept_before: Timestamp(2),
                grant: GrantId::new("hub").unwrap(),
                body: Prepare {
                    resource: "item:i1".into(),
                    kind,
                },
            })
            .unwrap();
            steve_store::testkit::hub::node_planning::seed_rejected_prepare(
                &h.store,
                &format!("prep{n}"),
                &req,
            )
            .unwrap();
        }
        assert_eq!(
            prepared_as(&h.store, "item:i1").unwrap(),
            Some(PrepareKind::Scratch)
        );
    }

    #[tokio::test]
    async fn planning_is_pure_and_preserves_cwd() {
        let h = fixture(vec![]).await;
        assert!(matches!(
            binding_for(&h.store, "s1", None, &|_| true)
                .unwrap()
                .prepare,
            PrepareKind::Scratch
        ));
        let project = h.dir.path().join("project");
        let cwd = h.dir.path().join("worktrees/i1");
        steve_store::testkit::hub::node_fixtures::seed_projects_and_set_items_project_id_p1(
            &h.store,
            project.to_str().unwrap(),
        )
        .unwrap();
        assert!(
            matches!(binding_for(&h.store, "s1", None, &|_| true).unwrap().prepare,PrepareKind::Worktree {branch,..} if branch=="steve/i1")
        );
        assert!(
            !project.exists(),
            "planning must not create or probe a repo"
        );
        steve_store::testkit::hub::node_fixtures::set_sessions_and_set_items_branch_steve(
            &h.store,
            cwd.to_str().unwrap(),
        )
        .unwrap();
        let b = binding_for(&h.store, "s1", None, &|_| true).unwrap();
        assert!(
            matches!(b.prepare,PrepareKind::Existing {dir} if dir.root==root_id(cwd.parent().unwrap()).unwrap() && dir.rel.as_str()=="i1")
        );
        assert!(!cwd.exists());
        steve_store::testkit::hub::node_fixtures::set_sessions_readonly(&h.store).unwrap();
        assert!(binding_for(&h.store, "s1", None, &|_| true).is_none());
    }

    /// An item the Node first prepared as an existing directory keeps that plan, also once its
    /// worktree is gone: the core makes it before such a session is bound (only a worktree plan
    /// is one the Node makes).
    #[tokio::test]
    async fn an_item_first_prepared_as_existing_keeps_it_with_its_worktree_gone() {
        let h = fixture(vec![]).await;
        let project = h.dir.path().join("project");
        let worktrees = h.dir.path().join("worktrees");
        let cwd = worktrees.join("i1");
        steve_store::testkit::hub::node_fixtures::seed_existing_item_project(
            &h.store,
            project.to_str().unwrap(),
            cwd.to_str().unwrap(),
            cwd.to_str().unwrap(),
        )
        .unwrap();
        let plan = || binding_with(&h.store, "s1", None, &|_| true, Some(&worktrees)).unwrap();
        assert!(matches!(plan().prepare, PrepareKind::Worktree { .. }));
        let existing = PrepareKind::Existing {
            dir: RootPath {
                root: root_id(&worktrees).unwrap(),
                rel: RelPath::new("i1").unwrap(),
            },
        };
        let c = Command {
            id: OperationId::new("prepare:s0:r0").unwrap(),
            issued_at: Timestamp(1),
            accept_before: Timestamp(2),
            grant: GrantId::new("hub").unwrap(),
            body: Prepare {
                resource: "item:i1".into(),
                kind: existing.clone(),
            },
        };
        let req = serde_json::to_string(&c).unwrap();
        steve_store::testkit::hub::workspace_cases::record_existing_prepare(
            &h.store, &existing, &req,
        )
        .unwrap();
        assert!(!cwd.exists());
        assert_eq!(plan().prepare, existing);
    }

    #[tokio::test]
    async fn review_workflow_child_binds_to_shared_review_checkout_and_keeps_it_on_resume() {
        use steve_store::workflow_runs::{NewWfAttempt, NewWfCall, WfAttemptStatus, WorkflowRuns};

        let h = fixture(vec![]).await;
        let project = h.dir.path().join("project");
        let worktrees = h.dir.path().join("worktrees");
        steve_store::testkit::hub::node_fixtures::seed_projects_and_set_items_project_id_p1(
            &h.store,
            project.to_str().unwrap(),
        )
        .unwrap();
        h.store
            .write(|w| {
                let mut repo = WorkflowRuns(w);
                let run = repo.create_run(
                    "default",
                    "parent-1",
                    1,
                    1,
                    "export default async function () {}",
                    "sha-rev",
                    None,
                )?;
                let (call, _) = repo.ensure_call(&NewWfCall {
                    run_id: &run.id,
                    workspace_id: "default",
                    identity_hash: "rev-h1",
                    phase: Some("review"),
                    title: Some("Review PR"),
                    prompt: "review it",
                    options_canonical_json: "{\"review\":true}",
                    schema_json: None,
                    occurrence: 0,
                    is_review: true,
                    mutex_key: Some("review:p1"),
                })?;
                repo.create_attempt(&NewWfAttempt {
                    call_id: &call.id,
                    run_id: &run.id,
                    parent_item_id: "parent-1",
                    parent_cycle: 1,
                    attempt_no: 1,
                    child_item_id: Some("i1"),
                    bot_id: None,
                    placement_id: None,
                    harness: Some("claude-code"),
                    model: None,
                    status: WfAttemptStatus::Dispatched,
                    dispatched_at_revision: 1,
                    error_code: None,
                    error_message: None,
                })?;
                Ok::<_, StoreError>(())
            })
            .unwrap();

        let b1 = binding_with(&h.store, "s1", None, &|_| true, Some(&worktrees)).unwrap();
        assert_ne!(
            lexical_review_bucket("default", "p1", project.to_str().unwrap()),
            lexical_review_bucket("other-ws", "p1", project.to_str().unwrap()),
            "different workspaces must never share a review checkout bucket"
        );
        assert_ne!(
            lexical_review_bucket("default", "p1", project.to_str().unwrap()),
            lexical_review_bucket("default", "p2", project.to_str().unwrap()),
            "different projects must never share a review checkout bucket"
        );
        let expected_rel = format!(
            "{REVIEW_WORKTREES_SUBDIR}/{}/checkout",
            lexical_review_bucket("default", "p1", project.to_str().unwrap())
        );
        assert!(
            matches!(
                &b1.prepare,
                PrepareKind::Worktree { at: Some(rp), review: true, .. }
                    if rp.root == root_id(&worktrees).unwrap() && rp.rel.as_str() == expected_rel
            ),
            "unexpected review prepare plan: {:?}",
            b1.prepare
        );

        let checked_out = worktrees.join(&expected_rel);
        h.store
            .items()
            .patch(
                "i1",
                &steve_store::ItemPatch {
                    cwd: Some(Some(checked_out.to_string_lossy().into_owned())),
                    branch: Some(Some("steve/i1".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        let b2 = binding_with(&h.store, "s1", None, &|_| true, Some(&worktrees)).unwrap();
        assert_eq!(b2.prepare, b1.prepare);
    }
}

#[cfg(test)]
mod remote_tests {
    use super::*;

    #[test]
    fn a_remote_node_takes_only_the_work_of_its_owners_own_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let cwd = dir.path().join("scratch/i1");
        steve_store::testkit::hub::workspace_cases::seed_remote_item(&store, cwd.to_str().unwrap())
            .unwrap();
        let why = |n: &str| store.read(|c| remote_refusal(c, n, "default")).unwrap();
        assert_eq!(why("n_a"), None);
        assert_eq!(why("n_m"), Some(RemoteRefusal::NotOwner));
        assert_eq!(why("n_p"), Some(RemoteRefusal::Inactive));
        assert_eq!(why("n_none"), Some(RemoteRefusal::Inactive));
        steve_store::testkit::hub::mutations::seed_workspace_members(&store).unwrap();
        assert_eq!(why("n_a"), Some(RemoteRefusal::Shared));
    }
}

#[cfg(test)]
mod bot_tests {
    use super::*;

    /// The seeded "Steve 开发" bot runs in `auto`: its sessions go to the Node in that mode.
    #[test]
    fn the_steve_dev_bot_binds_in_auto() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::mutations::seed_bots_for_the_steve_dev_bot_binds_in_auto(&store)
            .unwrap();
        let b =
            binding_for(&store, "s1", Some("auto"), &|_| true).expect("the Steve 开发 bot binds");
        assert_eq!(b.policy.permissions, PermissionMode::Auto);
        assert_eq!(b.policy.revision.as_str(), "host-3");
    }

    #[test]
    fn binding_requires_current_membership_and_enabled_bot_not_its_home_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::mutations::seed_workspaces(&store).unwrap();
        let bind = || plan(&store, "s1", None, &|_| true, None);
        assert_eq!(
            bind()
                .expect("a member can serve outside its home")
                .policy
                .revision
                .as_str(),
            "host-2"
        );
        store
            .bots()
            .set_workspaces("shared", &["home".into()])
            .unwrap();
        assert!(matches!(bind(), Err(Unbound::Bot)));
        store
            .bots()
            .set_workspaces("shared", &["home".into(), "default".into()])
            .unwrap();
        assert!(bind().is_ok());
        store
            .bots()
            .patch(
                "shared",
                &steve_store::BotPatch {
                    enabled: Some(false),
                    ..Default::default()
                },
                "test",
            )
            .unwrap();
        assert!(matches!(bind(), Err(Unbound::Bot)));
    }
}

#[cfg(test)]
mod host_tests {
    use super::super::node_runtime::Sink;
    use super::super::node_tools;
    use super::super::node_tools::tests::Ends;
    use super::*;
    use std::sync::Arc;
    struct NoTools;
    #[async_trait::async_trait]
    impl node_tools::Service for NoTools {
        fn catalog(&self) -> Vec<ToolDescriptor> {
            vec![]
        }
        async fn call(
            &self,
            _: steve_store::Session,
            _: &str,
            _: serde_json::Value,
        ) -> Result<String, String> {
            Err("no tools".into())
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn diagnostic_and_real_local_host_with_fake_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::Config::from_vars(|k| match k {
            "STEVE_HOME" => Some(dir.path().join("steve").to_string_lossy().into()),
            "STEVE_REPO" => Some(dir.path().join("unused").to_string_lossy().into()),
            _ => None,
        })
        .unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let local_vars: super::super::Vars =
            Arc::new(|k| (k == "STEVE_NODE_MODE").then(|| "local".into()));
        let local_err = super::super::node_mode(&local_vars, false).unwrap_err();
        assert!(
            local_err.message.contains("STEVE_NODE_MODE=local"),
            "{local_err}"
        );
        assert!(!cfg.data_dir.join("node").exists());

        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../steve-acp/tests/fake-acp.js");
        steve_store::testkit::hub::node_fixtures::seed_items_and_sessions_for_turn_ended(&store)
            .unwrap();
        let roots: Vec<steve_node::Root> =
            roots(&store, &[cfg.scratch.clone(), cfg.worktrees.clone()])
                .unwrap()
                .into_iter()
                .map(|r| steve_node::Root {
                    id: r.id,
                    display: r.display,
                    path: r.path,
                    access: r.access,
                    category: r.category,
                })
                .collect();
        let node = Arc::new(
            steve_node::LocalNode::open(steve_node::NodeConfig {
                ceiling: steve_node::PolicyCeiling::unlimited(),
                node: NodeId::new("local").unwrap(),
                home: cfg.data_dir.join("node"),
                acp: steve_acp::AcpConfig {
                    declared: Default::default(),
                    adapters: std::collections::HashMap::from([("claude-code".into(), fake)]),
                    node: "node".into(),
                    claude_executable: "/usr/bin/false".into(),
                    claude_config_dir: None,
                    steve_home: cfg.home.clone(),
                    codex_home: cfg.home.join("codex"),
                    user_home: dir.path().to_path_buf(),
                    version: cfg.version.clone(),
                },
                roots,
                capacity: steve_node_api::Capacity {
                    sessions: steve_node_api::Capacity::SESSIONS_DEFAULT,
                    jobs: 8,
                    execs: 8,
                },
                storage: steve_node::Storage::default(),
            })
            .unwrap(),
        );
        let rt = super::super::node_runtime::NodeRuntime::new(
            store.clone(),
            node.clone(),
            Arc::new(Ends),
        );
        node.connect(Arc::new(Sink(Arc::downgrade(&rt))), None);
        let tools = node_tools::NodeTools::open(
            store.clone(),
            NodeId::new("local").unwrap(),
            &cfg.data_dir,
        )
        .unwrap();
        tools.install(Arc::new(NoTools)).unwrap();
        node.connect_tools(tools).await.unwrap();
        rt.start();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !rt.is_reconciled() {
            assert!(std::time::Instant::now() < deadline, "reconcile stuck");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let b = binding_for(&store, "s1", None, &|p| node.allows(p)).unwrap();
        rt.bind(&b).unwrap();
        loop {
            let phase =
                steve_store::testkit::hub::node_checks::binding_phase_by_session(&store, "s1")
                    .unwrap();
            if phase == "ready" {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "open stuck: {phase}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        rt.prompt("s1", "@say host wired", "user", &[]).unwrap();
        loop {
            let done = steve_store::testkit::hub::node_fixtures::host_node_texts(&store).unwrap();
            if done > 0 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "no transcript");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // shutting down the Node stops its adapter's process group with it
        let pgid = steve_store::testkit::hub::node_journal::process_group(
            &cfg.data_dir.join("node/node.sqlite3"),
            "s1",
        )
        .unwrap();
        let alive = || unsafe { libc::kill(-pgid, 0) } == 0;
        assert!(alive());
        tokio::time::timeout(std::time::Duration::from_secs(10), node.shutdown())
            .await
            .expect("the Node stops within its deadline");
        let gone = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            !alive()
        });
        if !gone {
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
        assert!(gone, "the adapter outlived the Node's shutdown");
    }

    /// A new session the local Node cannot run is refused, said why, instead of becoming a dead
    /// Node session: a project directory added after the Node started (not among its roots)
    /// plans no binding, and once the Node stopped its bind is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_the_local_node_cannot_run_is_refused() {
        use steve_core::AgentRuntime;
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::Config::from_vars(|k| match k {
            "STEVE_HOME" => Some(dir.path().join("steve").to_string_lossy().into()),
            "STEVE_REPO" => Some(dir.path().join("unused").to_string_lossy().into()),
            _ => None,
        })
        .unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .bots()
            .seed(
                "steve",
                true,
                &steve_store::NewBot {
                    name: "Steve".into(),
                    harness: "claude-code".into(),
                    ..Default::default()
                },
                steve_store::WS,
            )
            .unwrap();
        std::fs::create_dir_all(&cfg.scratch).unwrap();
        std::fs::create_dir_all(&cfg.worktrees).unwrap();
        let roots: Vec<steve_node::Root> =
            roots(&store, &[cfg.scratch.clone(), cfg.worktrees.clone()])
                .unwrap()
                .into_iter()
                .map(|r| steve_node::Root {
                    id: r.id,
                    display: r.display,
                    path: r.path,
                    access: r.access,
                    category: r.category,
                })
                .collect();
        let node = Arc::new(
            steve_node::LocalNode::open(steve_node::NodeConfig {
                ceiling: steve_node::PolicyCeiling::unlimited(),
                node: NodeId::new("local").unwrap(),
                home: cfg.data_dir.join("node"),
                acp: steve_acp::AcpConfig {
                    declared: Default::default(),
                    adapters: Default::default(),
                    node: "node".into(),
                    claude_executable: "/usr/bin/false".into(),
                    claude_config_dir: None,
                    steve_home: cfg.home.clone(),
                    codex_home: cfg.home.join("codex"),
                    user_home: dir.path().to_path_buf(),
                    version: cfg.version.clone(),
                },
                roots,
                capacity: steve_node_api::Capacity {
                    sessions: steve_node_api::Capacity::SESSIONS_DEFAULT,
                    jobs: 8,
                    execs: 8,
                },
                storage: steve_node::Storage::default(),
            })
            .unwrap(),
        );
        let rt = super::super::node_runtime::NodeRuntime::new(
            store.clone(),
            node.clone(),
            Arc::new(Ends),
        );
        node.connect(Arc::new(Sink(Arc::downgrade(&rt))), None);
        let tools = node_tools::NodeTools::open(
            store.clone(),
            NodeId::new("local").unwrap(),
            &cfg.data_dir,
        )
        .unwrap();
        tools.install(Arc::new(NoTools)).unwrap();
        node.connect_tools(tools).await.unwrap();
        rt.start();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !rt.is_reconciled() {
            assert!(std::time::Instant::now() < deadline, "reconcile stuck");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let host = Arc::new(super::super::core::HubHost {
            store: store.clone(),
            data_dir: cfg.data_dir.clone(),
            core: Default::default(),
            flow: Default::default(),
            approval: Default::default(),
            local_node: Default::default(),
        });
        let _ = host.local_node.set(node.clone());
        let routed = super::super::core::RoutedRuntime {
            node: Some(rt.clone()),
            fleet: None,
            store: store.clone(),
            host,
            // no local face: the roots are not built again before a bind, so a directory added
            // after boot is still outside them (what `allows` guards)
            workspaces: super::super::workspaces::Workspaces::new(
                store.clone(),
                None,
                None,
                vec![],
            ),
            worktrees: None,
            dispatch_harnesses: Some(crate::harnesses::ready_locally(&["claude-code"], &[]).await),
        };
        let bound = |sid: &str| -> i64 {
            steve_store::testkit::hub::node_fixtures::binding_count(&store, &sid).unwrap()
        };
        // a project made after boot: its directory exists but is not a root of this Node
        let project = dir.path().join("later");
        std::fs::create_dir_all(&project).unwrap();
        steve_store::testkit::hub::node_fixtures::seed_projects_and_items(
            &store,
            project.to_str().unwrap(),
        )
        .unwrap();
        assert!(binding_for(&store, "s1", None, &|_| true).is_some());
        assert!(binding_for(&store, "s1", None, &|p| node.allows(p)).is_none());
        routed.created("s1", None);
        assert_eq!(
            bound("s1"),
            0,
            "a directory outside the roots is bound nowhere"
        );
        let why = routed.refusal("s1").expect("refused");
        assert!(why.contains("不在 Node 可用的目录里"), "{why}");
        assert!(
            routed.prompt("s1", "做事", "me", &[]).is_err(),
            "never run on the Hub"
        );
        // a scratch session could run there, but the Node stopped
        assert!(binding_for(&store, "s2", None, &|p| node.allows(p)).is_some());
        rt.stop("its tools did not connect");
        routed.created("s2", None);
        assert_eq!(bound("s2"), 0, "a stopped Node binds nothing");
        let why = routed.refusal("s2").expect("refused");
        assert!(why.contains("离线"), "{why}");
        assert!(!super::super::node_runtime::bound(&store, "s2"));
        node.shutdown().await;
    }

    #[test]
    fn permission_modes_map_and_unknown_ones_fail_closed() {
        assert_eq!(PermissionMode::parse("plan"), Some(PermissionMode::Plan));
        assert_eq!(PermissionMode::parse("ask"), Some(PermissionMode::Ask));
        assert_eq!(
            PermissionMode::parse("accept_edits"),
            Some(PermissionMode::AcceptEdits)
        );
        assert_eq!(PermissionMode::parse("auto"), Some(PermissionMode::Auto));
        assert_eq!(
            PermissionMode::parse("full_access"),
            Some(PermissionMode::FullAccess)
        );
        assert_eq!(PermissionMode::parse(""), None);
        assert_eq!(PermissionMode::parse("default"), None);
        assert_eq!(PermissionMode::parse("acceptEdits"), None);
        assert_eq!(PermissionMode::parse("bypassPermissions"), None);
        assert_eq!(PermissionMode::parse("dontAsk"), None);
    }

    #[test]
    fn roots_categorizes_containers_children_workspaces_projects_and_kb() {
        let dir1 = tempfile::tempdir().unwrap();
        let store1 = Store::open(dir1.path().join("s1.sqlite3"), steve_store::NoPublisher).unwrap();
        store1.ensure_workspace().unwrap();
        let extra = vec![
            PathBuf::from("/home/example/steve/scratch"),
            PathBuf::from("/home/example/steve/worktrees"),
            PathBuf::from("/home/example/steve/workspaces"),
        ];
        steve_store::testkit::hub::workspace_cases::seed_session_item_and_knowledge(
            &store1,
            "/private/home/example/steve/scratch/ST-2",
            "/home/example/kb",
        )
        .unwrap();
        let got1 = roots(&store1, &extra).unwrap();
        let find1 = |p: &str| {
            got1.iter()
                .find(|r| r.path == Path::new(p))
                .unwrap_or_else(|| panic!("missing root {p}: {got1:?}"))
        };
        assert_eq!(
            find1("/home/example/steve/scratch").category,
            Some(RootCategory::Scratch)
        );
        assert_eq!(find1("/home/example/steve/scratch").display, "scratch");
        assert_eq!(
            find1("/private/home/example/steve/scratch/ST-2").category,
            Some(RootCategory::Scratch)
        );
        assert_eq!(
            find1("/private/home/example/steve/scratch/ST-2").display,
            "local workspace"
        );
        assert_eq!(
            find1("/home/example/steve/worktrees").category,
            Some(RootCategory::Worktrees)
        );
        assert_eq!(find1("/home/example/steve/worktrees").display, "worktrees");
        assert_eq!(
            find1("/home/example/steve/workspaces").category,
            Some(RootCategory::Other)
        );
        assert_eq!(
            find1("/home/example/kb").category,
            Some(RootCategory::Knowledge)
        );
        assert_eq!(find1("/home/example/kb").display, "knowledge folder");

        let dir2 = tempfile::tempdir().unwrap();
        let store2 = Store::open(dir2.path().join("s2.sqlite3"), steve_store::NoPublisher).unwrap();
        store2.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_projects_and_items(
            &store2,
            "/home/example/repos/demo",
            "ST-1",
            "/private/home/example/steve/worktrees/ST-1",
            "steve/st-1",
        )
        .unwrap();
        let got2 = roots(&store2, &extra).unwrap();
        let find2 = |p: &str| {
            got2.iter()
                .find(|r| r.path == Path::new(p))
                .unwrap_or_else(|| panic!("missing root {p}: {got2:?}"))
        };
        assert_eq!(
            find2("/private/home/example/steve/worktrees/ST-1").category,
            Some(RootCategory::Worktrees)
        );
        assert_eq!(
            find2("/home/example/repos/demo").category,
            Some(RootCategory::Project)
        );
    }

    #[tokio::test]
    async fn remote_plan_handles_directory_and_capability_gated_remote_git() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        // 1) Remote Directory binding -> PrepareKind::Worktree (or Existing when worktree=false).
        let dir_proj = store
            .projects()
            .create(
                steve_store::WS,
                &steve_store::NewProject {
                    name: "RemoteDir".into(),
                    path: "/srv/remote/repo/".into(),
                    kind: "git".into(),
                    device_id: "nod_remote".into(),
                    worktree: true,
                    default_branch: Some("main".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let test_item = |title: &str, project_id: &str| steve_store::NewItem {
            title: title.into(),
            goal: format!("goal: {title}"),
            bot_id: String::new(),
            project_id: Some(project_id.into()),
            kind: None,
            phase: None,
            source: None,
            parent: None,
            tags: Vec::new(),
            requested_by: None,
            title_fallback: false,
            origin: steve_types::ItemOrigin::Requested {
                by: steve_types::RequestedBy::Member { id: "me".into() },
            },
        };
        let item_dir = store
            .items()
            .create(
                steve_store::WS,
                &test_item("Run on RemoteBox dir", &dir_proj.id),
            )
            .unwrap()
            .unwrap();
        let ses_dir = store
            .sessions()
            .create(&steve_store::NewSession {
                workspace_id: steve_store::WS.into(),
                item_id: Some(item_dir.id.clone()),
                harness: "claude-code".into(),
                cwd: String::new(),
                ..Default::default()
            })
            .unwrap();

        let dir_binding =
            remote_plan(&store, "nod_remote", &ses_dir.id, None, None).expect("remote dir plan");
        match dir_binding.prepare {
            PrepareKind::Worktree {
                repository,
                at,
                branch,
                base,
                review: false,
            } => {
                assert_eq!(repository.root, host_root_id("/srv/remote/repo").unwrap());
                assert_eq!(repository.rel.as_str(), "");
                assert!(at.is_none());
                assert!(branch.starts_with("steve/"));
                assert_eq!(base.as_deref(), Some("main"));
            }
            other => panic!("expected Worktree prepare, got {other:?}"),
        }

        // 2) Portable RemoteGit binding -> capability-gated fail-closed via FEATURE_REMOTE_GIT_WORKSPACE.
        let git_proj = store
            .projects()
            .create(
                steve_store::WS,
                &steve_store::NewProject {
                    name: "PortableGit".into(),
                    path: String::new(),
                    kind: "git".into(),
                    device_id: String::new(),
                    worktree: true,
                    remote_url: Some("https://github.com/org/portable.git".into()),
                    default_branch: Some("main".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .write::<_, StoreError>(|w| {
                steve_store::projects::upsert_binding(
                    w,
                    &steve_store::projects::UpsertProjectNodeBinding {
                        project_id: &git_proj.id,
                        workspace_id: steve_store::WS,
                        node_id: "nod_remote",
                        status: steve_types::ProjectNodeBindingStatus::Active,
                        mode: steve_types::ProjectNodeBindingMode::RemoteGit,
                        path: None,
                        access_status: steve_types::ProjectNodeAccessStatus::Verified,
                        access_reason: None,
                        access_detail: None,
                        verified_at: Some(100),
                        next_check_at: Some(10_000),
                        proposed_by: None,
                        proposed_reason: None,
                        decision_id: None,
                    },
                )?;
                Ok(())
            })
            .unwrap();
        let item_git = store
            .items()
            .create(
                steve_store::WS,
                &test_item("Run on RemoteBox remote git", &git_proj.id),
            )
            .unwrap()
            .unwrap();
        let ses_git = store
            .sessions()
            .create(&steve_store::NewSession {
                workspace_id: steve_store::WS.into(),
                item_id: Some(item_git.id.clone()),
                harness: "claude-code".into(),
                cwd: String::new(),
                ..Default::default()
            })
            .unwrap();

        // Unknown or unupgraded remote Node capabilities MUST fail closed.
        assert!(matches!(
            remote_plan(&store, "nod_remote", &ses_git.id, None, None),
            Err(Unbound::NotHere)
        ));
        let old_caps = Capabilities {
            node: NodeId::new("nod_remote").unwrap(),
            os: "macos".into(),
            version: "0.0.0".into(),
            harnesses: vec![],
            roots: vec![],
            capacity: Capacity {
                sessions: 4,
                jobs: 0,
                execs: 4,
            },
            features: vec![FEATURE_REPO_ACCESS_CHECK.into()],
        };
        assert!(matches!(
            remote_plan(&store, "nod_remote", &ses_git.id, None, Some(&old_caps)),
            Err(Unbound::NotHere)
        ));

        // Node advertising FEATURE_REMOTE_GIT_WORKSPACE plans PrepareKind::RemoteGit.
        let mut ready_caps = old_caps.clone();
        ready_caps
            .features
            .push(FEATURE_REMOTE_GIT_WORKSPACE.into());
        let git_binding = remote_plan(&store, "nod_remote", &ses_git.id, None, Some(&ready_caps))
            .expect("capable remote_git plan");
        match git_binding.prepare {
            PrepareKind::RemoteGit {
                remote_url,
                branch,
                base,
            } => {
                assert_eq!(remote_url, "https://github.com/org/portable.git");
                assert!(branch.starts_with("steve/"));
                assert_eq!(base.as_deref(), Some("main"));
            }
            other => panic!("expected RemoteGit prepare, got {other:?}"),
        }

        // Single-truth dispatch predicate agrees with remote_plan for both Directory and RemoteGit.
        let (dir_ok, git_old_ok, git_ready_ok) = store
            .read::<_, StoreError>(|r| {
                let dir_ok = crate::wire::bot_dispatch::can_execute_project_binding(
                    r,
                    steve_store::WS,
                    &dir_proj.id,
                    false,
                    steve_store::WS,
                    None,
                    "nod_remote",
                    Some(&old_caps),
                    true,
                )?;
                let git_old_ok = crate::wire::bot_dispatch::can_execute_project_binding(
                    r,
                    steve_store::WS,
                    &git_proj.id,
                    false,
                    steve_store::WS,
                    Some("https://github.com/org/portable.git"),
                    "nod_remote",
                    Some(&old_caps),
                    true,
                )?;
                let git_ready_ok = crate::wire::bot_dispatch::can_execute_project_binding(
                    r,
                    steve_store::WS,
                    &git_proj.id,
                    false,
                    steve_store::WS,
                    Some("https://github.com/org/portable.git"),
                    "nod_remote",
                    Some(&ready_caps),
                    true,
                )?;
                Ok((dir_ok, git_old_ok, git_ready_ok))
            })
            .unwrap();
        assert!(dir_ok);
        assert!(!git_old_ok);
        assert!(git_ready_ok);
    }
}
