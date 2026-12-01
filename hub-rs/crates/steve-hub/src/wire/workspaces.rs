//! Where a project's, item's, session's or knowledge source's files are: which Node, and where on
//! it ([`Workspaces::placement_of`]). The Hub's own device (`hub`) is the local Node; any other
//! device is a paired remote Node, through N2's [`NodeFleet`]. A Node that is not there gives
//! [`PlacementError::Offline`] (`设备离线`), never a fallback to the Hub's own disk.
//!
//! The local Node's workspace faces open with the colocated `steve-node` process and never on
//! a `STEVE_NO_RESUME` copy (D8): without it, the Hub's own device answers
//! [`PlacementError::LocalOff`] and callers keep their own path.
//!
//! The local Node's roots follow the Hub: they are built again whenever projects or knowledge
//! sources change ([`Workspaces::follow`]) and before a session is bound
//! ([`Workspaces::refresh_roots`]), so a new project needs no restart (only configured roots,
//! D11: no "anywhere under ~").
//!
//! An item's git (the closing gate, the release, the completion probe) is read in its bound
//! workspace through [`super::item_git::ItemGit`] (N0e-E11b).
//!
//! Workspace operations that change things go through the ledger
//! ([`super::node_runtime::NodeRuntime::submit`]) of [`Placement::runtime`].

#[cfg(test)]
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Bounded timeout for async colocated Node `path_check` probes before entering Core's lock.
const CWD_CHECK_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a `cwd_usable` answer read inside Core's lock may be reused: long enough to cover
/// one flush of queued messages after its prefetch, short enough that a directory removed since
/// is noticed on the next attempt.
const CWD_CACHE_TTL: Duration = Duration::from_secs(5);
/// Distinct working directories remembered at once; one per active colocated session is plenty.
const CWD_CACHE_MAX_ENTRIES: u64 = 256;

use steve_node_api::*;
use steve_store::{Read, Store, StoreError, node_sessions::placements};

use super::node_binding::root_id;
use super::node_runtime::NodeRuntime;
use crate::nodes::NodeFleet;

/// The id of the Hub's own device (`projects.device_id`, `sessions.device_id`).
pub const HUB_DEVICE: &str = "hub";

/// The local Node: the Node itself (host bridges such as [`HostNode::set_roots`])
/// and its coordinator.
pub struct LocalFace {
    pub node: Arc<dyn super::host_node::HostNode>,
    pub runtime: Arc<NodeRuntime>,
}

/// What to find the place of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject<'a> {
    Project(&'a str),
    Item(&'a str),
    Session(&'a str),
    KbSource(&'a str),
}

impl Subject<'_> {
    pub fn kind(&self) -> Kind {
        match self {
            Subject::Project(_) => Kind::Project,
            Subject::Item(_) => Kind::Item,
            Subject::Session(_) => Kind::Session,
            Subject::KbSource(_) => Kind::KbSource,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Project,
    Item,
    Session,
    KbSource,
}

/// Where on the Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum At {
    /// A directory under one of the Node's roots (a project, a knowledge folder, an item's directory).
    Root(RootPath),
    /// A workspace the Node prepared (a bound session's).
    Workspace(WorkspaceRef),
}

pub struct Placement {
    pub node_id: NodeId,
    /// The Node's faces (workspace, discovery, control).
    pub node: Arc<dyn Node>,
    /// Its coordinator: the ledger operations go through it.
    pub runtime: Arc<NodeRuntime>,
    pub at: At,
}

#[derive(Debug)]
pub enum PlacementError {
    /// The device is unknown, not paired and active, or not linked now.
    Offline {
        device: String,
    },
    /// The Hub's own device, with no local Node on a diagnostic Hub.
    LocalOff,
    NotFound(Kind),
    /// It has no files anywhere yet (an item with no project, cwd or bound session).
    NoWorkspace,
    /// A directory of the Hub's own device under none of the local Node's roots (D11: only
    /// configured roots, no "anywhere under ~").
    Outside,
    /// A remote Node that takes only its owner's own work, and this may be someone else's
    /// ([`super::node_binding::remote_refusal`]).
    NotOwners {
        device: String,
        why: super::node_binding::RemoteRefusal,
    },
    Store(StoreError),
}

impl std::fmt::Display for PlacementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Offline { .. } => steve_i18n::t!("hub.workspaces.offline"),
            Self::LocalOff => steve_i18n::t!("hub.workspaces.local_off"),
            Self::NotFound(Kind::Project) => steve_i18n::t!("hub.not_found.project"),
            Self::NotFound(Kind::Item) => steve_i18n::t!("hub.not_found.item"),
            Self::NotFound(Kind::Session) => steve_i18n::t!("hub.not_found.session"),
            Self::NotFound(Kind::KbSource) => steve_i18n::t!("hub.not_found.kb_source"),
            Self::NoWorkspace => steve_i18n::t!("hub.workspaces.no_workspace"),
            Self::Outside => steve_i18n::t!("hub.workspaces.outside"),
            Self::NotOwners { device, why } => steve_i18n::t!(
                "hub.node.remote.refused",
                node = device.as_str(),
                why = why.why()
            ),
            Self::Store(e) => return write!(f, "{e}"),
        };
        f.write_str(&text)
    }
}

impl std::error::Error for PlacementError {}

impl From<StoreError> for PlacementError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

/// The directories the Hub configures for the local Node besides projects and sessions.
pub fn configured(cfg: &crate::config::Config) -> Vec<PathBuf> {
    vec![
        cfg.scratch.clone(),
        cfg.worktrees.clone(),
        cfg.home.join("workspaces"),
    ]
}

pub struct Workspaces {
    store: Store,
    local: Option<LocalFace>,
    fleet: Option<Arc<NodeFleet>>,
    /// [`configured`], for building the local roots again.
    extra: Vec<PathBuf>,
    /// Held from reading the store to setting the roots, so a rebuild that read earlier never
    /// replaces a later one ([`Workspaces::follow`] and a session's bind both rebuild).
    rebuild: Mutex<()>,
    /// Bounded TTL cache of colocated Node `path_check` usability results populated asynchronously
    /// outside Core's lock so [`crate::wire::core::RoutedRuntime::cwd_usable`] never blocks on RPC.
    cwd_cache: steve_runtime::cache::SyncTtlCache<String, bool>,
}

/// Where a thing is, as the store says, before any Node is asked.
#[cfg_attr(test, derive(Debug, PartialEq))]
enum Place {
    Device(String, At),
    Bound(String, WorkspaceRef),
}

impl Workspaces {
    pub fn new(
        store: Store,
        local: Option<LocalFace>,
        fleet: Option<Arc<NodeFleet>>,
        extra: Vec<PathBuf>,
    ) -> Arc<Workspaces> {
        Arc::new(Workspaces {
            store,
            local,
            fleet,
            extra,
            rebuild: Mutex::new(()),
            cwd_cache: steve_runtime::cache::SyncTtlCache::new(
                CWD_CACHE_MAX_ENTRIES,
                CWD_CACHE_TTL,
            ),
        })
    }

    /// Probes `cwd` on the colocated Node asynchronously (outside any Core/SQLite lock) and
    /// caches the result for [`Self::cached_cwd_usable`]. Returns `true` when the local Node is
    /// offline/updating/timed out so normal queueing handles transient unavailability.
    pub async fn probe_cwd_usable(&self, cwd: &str) -> bool {
        if cwd.is_empty() {
            return false;
        }
        let Some(local) = self.local_node() else {
            return true;
        };
        match tokio::time::timeout(
            CWD_CHECK_TIMEOUT,
            local.path_check(PathCheckRequest {
                path: cwd.to_string(),
            }),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let usable = resp.exists && resp.is_dir && resp.writable;
                self.cwd_cache.insert(cwd.to_string(), usable);
                usable
            }
            _ => true,
        }
    }

    /// Non-blocking cache lookup for [`crate::wire::core::RoutedRuntime::cwd_usable`].
    pub fn cached_cwd_usable(&self, cwd: &str) -> Option<bool> {
        self.cwd_cache.get(cwd)
    }

    /// The Node and the place of `what`.
    pub fn placement_of(&self, what: Subject<'_>) -> Result<Placement, PlacementError> {
        let (place, workspace) = self.place(what)?;
        let (device, at) = match place {
            Place::Device(d, at) => (d, at),
            Place::Bound(node, w) => (node, At::Workspace(w)),
        };
        self.on(&device, at, &workspace)
    }

    /// `at` on the Node of a device: the local one for `hub` (and its node id `local`), else a
    /// paired, active and linked remote Node that may get `workspace`'s work
    /// ([`super::node_binding::remote_refusal`]: paired by the workspace's owner, its only member).
    fn on(&self, device: &str, at: At, workspace: &str) -> Result<Placement, PlacementError> {
        let offline = || PlacementError::Offline {
            device: device.into(),
        };
        if device == HUB_DEVICE || self.is_local(device) {
            let l = self.local.as_ref().ok_or(PlacementError::LocalOff)?;
            return Ok(Placement {
                node_id: l.runtime.node_id().clone(),
                node: l.node.node(),
                runtime: l.runtime.clone(),
                at,
            });
        }
        if device == "local" {
            return Err(PlacementError::LocalOff);
        }
        let (Some(fleet), Ok(id)) = (&self.fleet, NodeId::new(device)) else {
            return Err(offline());
        };
        let refusal = self
            .store
            .read(|c| super::node_binding::remote_refusal(c, id.as_str(), workspace))?;
        match refusal {
            None => {}
            Some(super::node_binding::RemoteRefusal::Inactive) => return Err(offline()),
            Some(why) => {
                return Err(PlacementError::NotOwners {
                    device: device.into(),
                    why,
                });
            }
        }
        let remote = fleet.remote(&id);
        if remote.generation().is_none() {
            return Err(offline());
        }
        let runtime = fleet.start(&id).ok_or_else(offline)?;
        Ok(Placement {
            node_id: id,
            node: remote,
            runtime,
            at,
        })
    }

    /// The colocated Node handle, when enabled (not a diagnostic copy).
    pub fn local_node(&self) -> Option<Arc<dyn Node>> {
        self.local.as_ref().map(|l| l.node.node())
    }

    /// The local Node's roots as the Hub configures them now (what [`Workspaces::refresh_roots`]
    /// gives it). [`PlacementError::LocalOff`] without a local Node.
    pub fn local_roots(&self) -> Result<Vec<HostRoot>, PlacementError> {
        if self.local.is_none() {
            return Err(PlacementError::LocalOff);
        }
        Ok(super::node_binding::roots(&self.store, &self.extra)?)
    }

    /// An absolute directory of the Hub's own device (a project's path being chosen) on the local
    /// Node: under the deepest of [`Workspaces::local_roots`] that holds it, else
    /// [`PlacementError::Outside`]. The Node checks the path itself (links included) when asked.
    pub fn hub_path(&self, path: &Path) -> Result<Placement, PlacementError> {
        let roots = self.local_roots()?;
        let at = within(&roots, path).ok_or(PlacementError::Outside)?;
        self.on(HUB_DEVICE, At::Root(at), "")
    }

    /// Whether an item's git is in a workspace on a Node: its latest session is bound to one, on
    /// the local Node while it is on here or on a paired remote Node (reachable or not). A store
    /// read only.
    pub fn item_on_node(&self, item: &str) -> bool {
        let bound = self.store.read(|r| placements::latest_bound(r, item));
        match bound {
            Ok(Some(workspace)) => {
                let node = workspace.node.as_str();
                self.is_local(node)
                    || (node != HUB_DEVICE && node != "local" && self.fleet.is_some())
            }
            _ => false,
        }
    }

    /// Whether `p` is on the local Node (the Hub's own machine).
    pub fn is_local_placement(&self, p: &Placement) -> bool {
        self.is_local(p.node_id.as_str())
    }

    fn is_local(&self, node: &str) -> bool {
        self.local
            .as_ref()
            .is_some_and(|l| l.runtime.node_id().as_str() == node)
    }

    /// The place of `what` and the workspace it belongs to.
    fn place(&self, what: Subject<'_>) -> Result<(Place, String), PlacementError> {
        let (found, workspace) = self.store.read(|c| {
            let subject = match what {
                Subject::Project(id) => placements::Subject::Project(id),
                Subject::Session(id) => placements::Subject::Session(id),
                Subject::Item(id) => placements::Subject::Item(id),
                Subject::KbSource(id) => placements::Subject::KnowledgeSource(id),
            };
            let workspace = placements::owner(c, subject)?;
            let found = match what {
                Subject::Project(id) => project_in(c, id)?,
                Subject::Session(id) => session_in(c, id)?,
                Subject::Item(id) => item_in(c, id)?,
                Subject::KbSource(id) => kb_source_in(c, id)?,
            };
            Ok::<_, StoreError>((found, workspace))
        })?;
        match (found, workspace) {
            (Found::Missing, _) | (_, None) => Err(PlacementError::NotFound(what.kind())),
            (Found::Nowhere, _) => Err(PlacementError::NoWorkspace),
            (Found::At(p), Some(w)) => Ok((p, w)),
        }
    }

    /// Builds the local Node's roots again from the store (nothing without a local Node).
    pub fn refresh_roots(&self) -> Result<(), StoreError> {
        if let Some(l) = &self.local {
            let _one = self.rebuild.lock().unwrap_or_else(|e| e.into_inner());
            l.node
                .set_roots(super::node_binding::roots(&self.store, &self.extra)?);
        }
        Ok(())
    }

    /// Keeps the local roots in step with projects and knowledge sources: `events` are the bus's
    /// `project` and `kb` events. A burst is one rebuild.
    pub async fn follow(
        self: Arc<Self>,
        job: &'static str,
        mut events: tokio::sync::mpsc::Receiver<steve_types::Notification>,
    ) {
        while events.recv().await.is_some() {
            while events.try_recv().is_ok() {}
            steve_runtime::round(job, async {
                let me = self.clone();
                match tokio::task::spawn_blocking(move || me.refresh_roots()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::error!("local Node roots: {e}"),
                    Err(e) => tracing::error!("local Node roots: {e}"),
                }
            })
            .await;
        }
    }
}

/// The knowledge folder sources' view of the router (N0e-E4): their Node scans and reads them.
/// Wired only with the local Node on; a folder there is a read-only root.
pub struct KbFolders(pub Arc<Workspaces>);

#[async_trait::async_trait]
impl steve_knowledge::sources::folder_node::FolderPlaces for KbFolders {
    async fn place(
        &self,
        source: &str,
        scanning: bool,
    ) -> Result<
        Option<steve_knowledge::sources::folder_node::FolderPlace>,
        steve_knowledge::sources::folder_node::Unplaced,
    > {
        use steve_knowledge::sources::folder_node::{FolderPlace, Unplaced};
        let (w, id) = (self.0.clone(), source.to_string());
        // a folder just added is a root once the roots are built again; the scan needs it now
        let placed = tokio::task::spawn_blocking(move || {
            if scanning {
                w.refresh_roots()?;
            }
            w.placement_of(Subject::KbSource(&id))
        })
        .await
        .map_err(|e| Unplaced::Failed(e.to_string()))?;
        match placed {
            Ok(Placement {
                node,
                at: At::Root(root),
                ..
            }) => Ok(Some(FolderPlace {
                files: node.clone(),
                control: node,
                root,
            })),
            Ok(_)
            | Err(
                PlacementError::NotFound(_) | PlacementError::NoWorkspace | PlacementError::Outside,
            ) => Err(Unplaced::Nowhere),
            Err(PlacementError::LocalOff) => Ok(None),
            Err(PlacementError::Offline { .. }) => Err(Unplaced::Offline),
            Err(e @ PlacementError::NotOwners { .. }) => Err(Unplaced::Failed(e.to_string())),
            Err(PlacementError::Store(e)) => Err(Unplaced::Failed(e.to_string())),
        }
    }

    async fn check_path(
        &self,
        path: &str,
    ) -> Result<Option<PathCheckResponse>, steve_knowledge::sources::folder_node::Unplaced> {
        use steve_knowledge::sources::folder_node::Unplaced;
        let Some(node) = self.0.local_node() else {
            return Err(Unplaced::Offline);
        };
        match node
            .path_check(PathCheckRequest {
                path: path.to_string(),
            })
            .await
        {
            Ok(resp) => Ok(Some(resp)),
            Err(e) if e.code == Code::Unavailable => Err(Unplaced::Offline),
            Err(e) => Err(Unplaced::Failed(e.safe_detail)),
        }
    }
}

/// `path` (absolute, normalized) as a place under the deepest root that holds it; the match is by
/// whole path components, made on the names alone.
pub(crate) fn within(roots: &[HostRoot], path: &Path) -> Option<RootPath> {
    roots
        .iter()
        .filter_map(|r| {
            let rest = path.strip_prefix(&r.path).ok()?;
            let rel = rest
                .components()
                .map(|c| c.as_os_str().to_str())
                .collect::<Option<Vec<_>>>()?
                .join("/");
            Some((r.path.components().count(), r.id.clone(), rel))
        })
        .max_by_key(|(depth, ..)| *depth)
        .and_then(|(_, root, rel)| {
            Some(RootPath {
                root,
                rel: RelPath::new(rel).ok()?,
            })
        })
}

#[cfg_attr(test, derive(Debug, PartialEq))]
enum Found {
    Missing,
    Nowhere,
    At(Place),
}

/// A directory of the Hub's own device as a root path (the local roots are named by path).
fn hub_dir(path: &str) -> Option<At> {
    Some(At::Root(RootPath {
        root: root_id(Path::new(path))?,
        rel: RelPath::new("").ok()?,
    }))
}

/// A directory on a remote device: registered project directories keep their canonical absolute
/// path (`host_root_id`); explicit relative root selections keep `<root id>/<rel>`.
fn remote_dir(path: &str) -> Option<At> {
    if path.is_empty() {
        return None;
    }
    if path.starts_with('/') {
        return hub_dir(path);
    }
    let (root, rel) = path.split_once('/').unwrap_or((path, ""));
    Some(At::Root(RootPath {
        root: RootId::new(root).ok()?,
        rel: RelPath::new(rel).ok()?,
    }))
}

fn dir_on(device: String, path: &str) -> Found {
    let at = if device == HUB_DEVICE {
        hub_dir(path)
    } else {
        remote_dir(path)
    };
    match at {
        Some(at) => Found::At(Place::Device(device, at)),
        None => Found::Nowhere,
    }
}

fn project_in(c: &mut impl Read, id: &str) -> Result<Found, StoreError> {
    Ok(match placements::project(c, id)? {
        None => Found::Missing,
        Some(p) if p.archived || p.path.is_empty() || p.device.is_empty() => Found::Nowhere,
        Some(p) => dir_on(p.device, &p.path),
    })
}

/// A session bound to a Node uses its workspace there. Other sessions use their device directory.
fn session_in(c: &mut impl Read, id: &str) -> Result<Found, StoreError> {
    if let Some(workspace) = placements::bound(c, id)? {
        return Ok(Found::At(Place::Bound(
            workspace.node.to_string(),
            workspace,
        )));
    }
    Ok(match placements::session(c, id)? {
        None => Found::Missing,
        Some(p) if p.device.is_empty() || p.path.is_empty() || p.archived => Found::Nowhere,
        Some(p) => dir_on(p.device, &p.path),
    })
}

/// An item's latest binding takes precedence over the item or project directory.
fn item_in(c: &mut impl Read, id: &str) -> Result<Found, StoreError> {
    let Some(item) = placements::item(c, id)? else {
        return Ok(Found::Missing);
    };
    if let Some(workspace) = placements::latest_bound(c, id)? {
        return Ok(Found::At(Place::Bound(
            workspace.node.to_string(),
            workspace,
        )));
    }
    if item.archived {
        return Ok(Found::Nowhere);
    }
    if let Some(pid) = item.project {
        let Some(proj) = placements::project(c, &pid)? else {
            return Ok(Found::Nowhere);
        };
        if proj.archived {
            return Ok(Found::Nowhere);
        }
        if proj.device == HUB_DEVICE {
            if let Some(cwd) = item.cwd.filter(|p| !p.is_empty()) {
                return Ok(dir_on(HUB_DEVICE.into(), &cwd));
            }
            return Ok(if proj.path.is_empty() {
                Found::Nowhere
            } else {
                dir_on(proj.device, &proj.path)
            });
        }
        return Ok(if proj.device.is_empty() || proj.path.is_empty() {
            Found::Nowhere
        } else {
            dir_on(proj.device, &proj.path)
        });
    }
    if let Some(cwd) = item.cwd.filter(|p| !p.is_empty()) {
        return Ok(dir_on(HUB_DEVICE.into(), &cwd));
    }
    Ok(Found::Nowhere)
}

/// A knowledge folder is a read-only root of the Hub's own device.
fn kb_source_in(c: &mut impl Read, id: &str) -> Result<Found, StoreError> {
    Ok(match placements::knowledge_source(c, id)? {
        None => Found::Missing,
        Some(placements::KnowledgeSource {
            kind,
            path: Some(path),
        }) if kind == "folder" => dir_on(HUB_DEVICE.into(), &path),
        Some(_) => Found::Nowhere,
    })
}

#[cfg(test)]
mod tests {
    use super::super::node_tools::tests::Ends;
    use super::*;
    use std::time::Duration;

    struct T {
        dir: tempfile::TempDir,
        store: Store,
        node: Arc<steve_node::LocalNode>,
        ws: Arc<Workspaces>,
    }

    /// A store and a local Node opened on boot's roots (none but scratch), with no harness;
    /// `remote`: remote Nodes are listened for (a fleet with no Node linked).
    fn local(remote: bool) -> T {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        local_in(dir, store, remote)
    }

    /// [`local`] over `store`.
    fn local_in(dir: tempfile::TempDir, store: Store, remote: bool) -> T {
        let extra = vec![dir.path().join("scratch")];
        std::fs::create_dir_all(&extra[0]).unwrap();
        let node = Arc::new(
            steve_node::LocalNode::open(steve_node::NodeConfig {
                ceiling: steve_node::PolicyCeiling::unlimited(),
                node: NodeId::new("local").unwrap(),
                home: dir.path().join("node"),
                acp: steve_acp::AcpConfig {
                    declared: Default::default(),
                    adapters: Default::default(),
                    node: "node".into(),
                    claude_executable: "/usr/bin/false".into(),
                    claude_config_dir: None,
                    steve_home: dir.path().join("steve"),
                    codex_home: dir.path().join("codex"),
                    user_home: dir.path().to_path_buf(),
                    version: "test".into(),
                },
                roots: super::super::node_binding::roots(&store, &extra).unwrap(),
                capacity: Capacity {
                    sessions: 0,
                    jobs: 0,
                    execs: 0,
                },
                storage: Default::default(),
            })
            .unwrap(),
        );
        node.enable_host_ops();
        let runtime = NodeRuntime::new(store.clone(), node.clone(), Arc::new(Ends));
        let fleet = remote.then(|| {
            NodeFleet::new(
                store.clone(),
                dir.path().to_path_buf(),
                Some(Arc::new(Ends)),
                None,
            )
        });
        let ws = Workspaces::new(
            store.clone(),
            Some(LocalFace {
                node: node.clone(),
                runtime,
            }),
            fleet,
            extra,
        );
        T {
            dir,
            store,
            node,
            ws,
        }
    }

    fn project(t: &T, id: &str, device: &str, path: &str) {
        steve_store::testkit::hub::workspace_cases::seed_project(&t.store, id, device, path)
            .unwrap();
    }

    fn root_of(p: &Placement) -> RootPath {
        match &p.at {
            At::Root(r) => r.clone(),
            other => panic!("not a root: {other:?}"),
        }
    }

    async fn prepare(node: &steve_node::LocalNode, op: &str, at: RootPath) -> ApiResult<Receipt> {
        let now = steve_store::now();
        node.prepare_workspace(Command {
            id: OperationId::new(op).unwrap(),
            issued_at: Timestamp(now),
            accept_before: Timestamp(now + 60_000),
            grant: GrantId::new("hub").unwrap(),
            body: Prepare {
                resource: format!("project:{op}"),
                kind: PrepareKind::Existing { dir: at },
            },
        })
        .await
    }

    #[test]
    fn a_hub_path_is_under_the_deepest_root_that_holds_it() {
        let root = |p: &str| steve_node::Root {
            id: root_id(Path::new(p)).unwrap(),
            display: "local workspace".into(),
            path: PathBuf::from(p),
            access: RootAccess::ReadWrite,
        };
        let roots = [root("/w/code"), root("/w/code/app")];
        let at = within(&roots, Path::new("/w/code/app/src/x")).unwrap();
        assert_eq!(at.root, roots[1].id);
        assert_eq!(at.rel.as_str(), "src/x");
        let at = within(&roots, Path::new("/w/code")).unwrap();
        assert_eq!((at.root, at.rel.as_str()), (roots[0].id.clone(), ""));
        // whole components only: /w/codex is not under /w/code
        assert!(within(&roots, Path::new("/w/codex")).is_none());
        assert!(within(&roots, Path::new("/w")).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_projects_directory_is_read_only_under_the_local_roots() {
        let t = local(false);
        let p = t.dir.path().join("proj");
        std::fs::create_dir_all(p.join("sub")).unwrap();
        project(&t, "p1", "hub", p.to_str().unwrap());
        let at = root_of(&t.ws.hub_path(&p.join("sub")).unwrap());
        assert_eq!(at.root, root_id(&p).unwrap());
        assert_eq!(at.rel.as_str(), "sub");
        // not configured: no root, whatever is on the disk (no "anywhere under ~")
        assert!(matches!(
            t.ws.hub_path(t.dir.path()),
            Err(PlacementError::Outside)
        ));
        // without the local Node the Hub reads its own disk
        let off = Workspaces::new(t.store.clone(), None, None, vec![]);
        assert!(matches!(off.hub_path(&p), Err(PlacementError::LocalOff)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_hub_device_is_the_local_node_and_any_other_is_offline() {
        let t = local(true);
        let p = t.dir.path().join("proj");
        std::fs::create_dir_all(&p).unwrap();
        project(&t, "p1", "hub", p.to_str().unwrap());
        project(&t, "p2", "n_far", "work/repo");
        project(&t, "p3", "n_gone", "work");
        steve_store::testkit::hub::mutations::seed_users(&t.store).unwrap();
        let local = t.ws.placement_of(Subject::Project("p1")).unwrap();
        assert_eq!(local.node_id.as_str(), "local");
        assert_eq!(local.node.id().as_str(), "local");
        assert_eq!(root_of(&local).root, root_id(&p).unwrap());
        // a paired Node that is not linked now, and a device nobody paired: offline, never the Hub
        for p in ["p2", "p3"] {
            let e = t.ws.placement_of(Subject::Project(p)).err().unwrap();
            assert!(matches!(e, PlacementError::Offline { .. }), "{p}: {e:?}");
            assert_eq!(e.to_string(), "设备离线");
        }
        assert_eq!(
            steve_i18n::scope("en", async {
                PlacementError::Offline { device: "x".into() }.to_string()
            })
            .await,
            "Device offline"
        );
        assert!(matches!(
            t.ws.placement_of(Subject::Project("nope")),
            Err(PlacementError::NotFound(Kind::Project))
        ));
        // without the local Node the Hub's own device has no faces
        let off = Workspaces::new(t.store.clone(), None, None, vec![]);
        assert!(matches!(
            off.placement_of(Subject::Project("p1")),
            Err(PlacementError::LocalOff)
        ));
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// N0e-E11b: an item's git is on its Node once a session of it is bound there; its facts are
    /// read and a rebase applied in that workspace, the rebase through the ledger.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_items_git_is_read_and_rebased_on_its_node_once_bound() {
        use steve_core::node_git::{Applied, Ask, NodeGit};
        let t = local(false);
        let cwd = t.dir.path().join("wt");
        std::fs::create_dir_all(&cwd).unwrap();
        for a in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@example.com"],
            &["commit", "-q", "--allow-empty", "-m", "a"],
            &["checkout", "-q", "-b", "steve/i1"],
            &["commit", "-q", "--allow-empty", "-m", "b"],
            &["checkout", "-q", "main"],
            &["commit", "-q", "--allow-empty", "-m", "c"],
            &["checkout", "-q", "steve/i1"],
        ] {
            git(&cwd, a);
        }
        steve_store::testkit::hub::workspace_cases::seed_item_session(
            &t.store,
            cwd.to_str().unwrap(),
        )
        .unwrap();
        t.ws.refresh_roots().unwrap();
        let g = super::super::item_git::ItemGit::new(t.ws.clone());
        // an item no session of which is bound yet: the Hub's own git
        assert!(!g.on_node("i1"));
        let at = root_of(&t.ws.placement_of(Subject::Item("i1")).unwrap());
        let r = prepare(&t.node, "op_i1", at).await.unwrap();
        let w = loop {
            match t.node.operation(r.operation.clone()).await.unwrap().state {
                Observed::Finished {
                    result: Some(OperationResult::Workspace(v)),
                    ..
                } => break v.workspace,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        steve_store::testkit::hub::workspace_cases::bind_placement(&t.store, "s1", &w).unwrap();
        assert!(g.on_node("i1"));
        let f = g
            .facts(
                "i1",
                Ask {
                    reads: vec![GitRead::IsAncestor {
                        ancestor: "main".into(),
                        of: "HEAD".into(),
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(f.branch.as_deref(), Some("steve/i1"));
        assert_eq!(f.reads[0].answer, GitAnswer::IsAncestor { yes: false });
        let rt = t.ws.placement_of(Subject::Item("i1")).unwrap().runtime;
        t.node.connect(
            Arc::new(super::super::node_runtime::Sink(Arc::downgrade(&rt))),
            None,
        );
        rt.start();
        let rebase = || GitAction::Rebase {
            onto: "main".into(),
        };
        let done = g.apply("i1", "rebase-d1", "release:i1", &f, rebase()).await;
        let Applied::Done(after) = done else {
            panic!("not rebased: {done:?}")
        };
        assert_eq!(git(&cwd, &["rev-parse", "HEAD"]), after.head);
        git(&cwd, &["merge-base", "--is-ancestor", "main", "HEAD"]);
        // on facts that moved since: refused, nothing done
        let again = g.apply("i1", "rebase-d2", "release:i1", &f, rebase()).await;
        let Applied::Failed(e) = again else {
            panic!("applied on old facts: {again:?}")
        };
        assert_eq!(e.code, Code::Stale);
        assert_eq!(git(&cwd, &["rev-parse", "HEAD"]), after.head);
        // the local Node off: the Hub's own git again
        let off = Workspaces::new(t.store.clone(), None, None, vec![]);
        assert!(!super::super::item_git::ItemGit::new(off).on_node("i1"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_items_and_knowledge_folders_have_their_place() {
        let t = local(false);
        let cwd = t.dir.path().join("item");
        let kb = t.dir.path().join("wiki");
        steve_store::testkit::hub::workspace_cases::seed_session_item_and_knowledge(
            &t.store,
            cwd.to_str().unwrap(),
            kb.to_str().unwrap(),
        )
        .unwrap();
        // a legacy session: its directory
        let s1 = t.ws.placement_of(Subject::Session("s1")).unwrap();
        assert_eq!(root_of(&s1).root, root_id(&cwd).unwrap());
        assert!(matches!(
            t.ws.placement_of(Subject::Session("s2")),
            Err(PlacementError::NoWorkspace)
        ));
        // the item's directory, until one of its sessions is bound: then that workspace
        assert_eq!(
            root_of(&t.ws.placement_of(Subject::Item("i1")).unwrap()).root,
            root_id(&cwd).unwrap()
        );
        let w = WorkspaceRef {
            node: NodeId::new("local").unwrap(),
            id: WorkspaceId::new(derived_id("w", "item:i1")).unwrap(),
        };
        steve_store::testkit::hub::workspace_cases::bind_placement(&t.store, "s2", &w).unwrap();
        for what in [Subject::Item("i1"), Subject::Session("s2")] {
            assert_eq!(
                t.ws.placement_of(what).unwrap().at,
                At::Workspace(w.clone())
            );
        }
        assert!(matches!(
            t.ws.placement_of(Subject::Item("i2")),
            Err(PlacementError::NoWorkspace)
        ));
        // a knowledge folder is a read-only root of the local Node
        let k1 = t.ws.placement_of(Subject::KbSource("k1")).unwrap();
        assert_eq!(root_of(&k1).root, root_id(&kb).unwrap());
        assert!(matches!(
            t.ws.placement_of(Subject::KbSource("k2")),
            Err(PlacementError::NoWorkspace)
        ));
        std::fs::create_dir_all(&kb).unwrap();
        t.ws.refresh_roots().unwrap();
        let caps = t.node.probe(false).await.unwrap();
        let info = caps
            .roots
            .iter()
            .find(|r| r.id == root_of(&k1).root)
            .unwrap();
        assert_eq!(info.access, RootAccess::ReadOnly);
        let e = prepare(&t.node, "op_kb", root_of(&k1)).await.unwrap_err();
        assert_eq!(
            e.code,
            Code::Forbidden,
            "a read-only root takes no workspace"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_project_added_after_boot_is_prepared_without_a_restart() {
        let t = local(false);
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(t.ws.clone().follow("workspaces.follow", rx));
        let p = t.dir.path().join("later");
        std::fs::create_dir_all(&p).unwrap();
        project(&t, "p9", "hub", p.to_str().unwrap());
        let at = root_of(&t.ws.placement_of(Subject::Project("p9")).unwrap());
        // boot's roots do not have it
        assert_eq!(
            prepare(&t.node, "op_a", at.clone()).await.unwrap_err().code,
            Code::Forbidden
        );
        // the project event rebuilds them
        tx.try_send(steve_modules::testkit::notification(
            steve_types::ConfigEvent::Project {
                id: "p9".into(),
                ws: steve_store::WS.into(),
            },
        ))
        .unwrap();
        let mut taken = false;
        for i in 0..200 {
            if prepare(&t.node, &format!("op_b{i}"), at.clone())
                .await
                .is_ok()
            {
                taken = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(taken, "the new project's root was never allowed");
        // a dir project's item and session work in the project's directory (core's prepare_cwd)
        steve_store::testkit::hub::workspace_cases::seed_directory_project_item(
            &t.store,
            p.to_str().unwrap(),
        )
        .unwrap();
        t.ws.refresh_roots().unwrap();
        assert!(matches!(
            super::super::node_binding::binding_for(&t.store, "s9", None, &|p| t.node.allows(p))
                .unwrap()
                .prepare,
            PrepareKind::Existing { .. }
        ));
        // archived: its root goes, and its items' and sessions' directories with it
        steve_store::testkit::hub::mutations::update_projects_id_p9(&t.store).unwrap();
        t.ws.refresh_roots().unwrap();
        assert_eq!(
            prepare(&t.node, "op_c", at).await.unwrap_err().code,
            Code::Forbidden
        );
        for what in [
            Subject::Project("p9"),
            Subject::Item("i9"),
            Subject::Session("s9"),
        ] {
            assert!(
                matches!(t.ws.placement_of(what), Err(PlacementError::NoWorkspace)),
                "{what:?}"
            );
        }
        assert!(
            super::super::node_binding::binding_for(&t.store, "s9", None, &|p| t.node.allows(p))
                .is_none()
        );
    }

    struct Quiet;
    #[async_trait::async_trait]
    impl steve_node_wire::Handler for Quiet {
        async fn handle(&self, method: &str, _: Value) -> ApiResult<Value> {
            Err(steve_node_wire::conn::unsupported(method))
        }
    }

    /// Links the remote Node `id` of `fleet` to a peer that answers nothing; keep the peer.
    fn link(fleet: &NodeFleet, id: &str) -> Arc<steve_node_wire::Conn> {
        let (h, n) = steve_node_wire::testkit::pair();
        let opts = |side| steve_node_wire::ConnOptions {
            side,
            ..Default::default()
        };
        let hub = steve_node_wire::Conn::spawn(h.sink, h.stream, 1, Arc::new(Quiet), opts("h"));
        let peer = steve_node_wire::Conn::spawn(n.sink, n.stream, 1, Arc::new(Quiet), opts("n"));
        assert!(fleet.remote(&NodeId::new(id).unwrap()).attach(hub, false));
        peer
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_remote_node_gets_only_work_of_a_workspace_its_pairer_owns() {
        let t = local(false);
        let fleet = NodeFleet::new(
            t.store.clone(),
            t.dir.path().to_path_buf(),
            Some(Arc::new(Ends)),
            None,
        );
        let ws = Workspaces::new(t.store.clone(), None, Some(fleet.clone()), vec![]);
        steve_store::testkit::hub::mutations::seed_users_for_a_remote_node_gets_only_work_of_a_workspace_its_pairer_owns(&t.store).unwrap();
        project(&t, "pu", "n_u", "work/repo");
        project(&t, "pm", "n_m", "work/repo");
        steve_store::testkit::hub::mutations::seed_items_for_a_remote_node_gets_only_work_of_a_workspace_its_pairer_owns(&t.store).unwrap();
        let _peers = [link(&fleet, "n_u"), link(&fleet, "n_m")];
        // the owner's linked Node has the owner's workspace's project and items
        for what in [Subject::Project("pu"), Subject::Item("iu")] {
            let p = ws.placement_of(what).unwrap();
            assert_eq!(p.node_id.as_str(), "n_u");
        }
        // a Node someone else paired takes none of it, linked and active as it is
        for what in [Subject::Project("pm"), Subject::Item("im")] {
            let e = ws.placement_of(what).err().unwrap();
            assert!(
                matches!(
                    e,
                    PlacementError::NotOwners {
                        why: super::super::node_binding::RemoteRefusal::NotOwner,
                        ..
                    }
                ),
                "{what:?}: {e:?}"
            );
        }
        // H1: with another member in the workspace a run may be theirs, so not even the owner's
        steve_store::testkit::hub::mutations::seed_workspace_members(&t.store).unwrap();
        let e = ws.placement_of(Subject::Project("pu")).err().unwrap();
        assert!(
            matches!(
                e,
                PlacementError::NotOwners {
                    why: super::super::node_binding::RemoteRefusal::Shared,
                    ..
                }
            ),
            "{e:?}"
        );
        let text = steve_i18n::scope(steve_i18n::EN, async { e.to_string() }).await;
        assert!(
            text.contains("n_u") && text.contains("other members"),
            "{text}"
        );
        let text = steve_i18n::scope(steve_i18n::ZH_CN, async { e.to_string() }).await;
        assert!(text.contains("n_u") && text.contains("其他成员"), "{text}");
        steve_store::testkit::hub::mutations::clear_workspace_members_user_id_m(&t.store).unwrap();
        assert!(ws.placement_of(Subject::Project("pu")).is_ok());
        // and the owner's is offline once paused
        steve_store::testkit::hub::mutations::update_nodes_state_paused_node_id_n_u(&t.store)
            .unwrap();
        assert!(matches!(
            ws.placement_of(Subject::Project("pu")),
            Err(PlacementError::Offline { .. })
        ));
    }

    /// N0e-E4: with the local Node on, a knowledge folder is scanned and read by it (a read-only
    /// root), and the Hub's index follows as it does without it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_knowledge_folder_is_scanned_and_read_by_the_local_node() {
        use steve_knowledge::sources::folder::{self, FolderPolicy, SourceBody};
        let env = steve_modules::testkit::TestEnv::new(|_| {});
        let t = local_in(tempfile::tempdir().unwrap(), env.store().clone(), false);
        let home = t.dir.path().canonicalize().unwrap().join("home");
        let wiki = home.join("wiki");
        std::fs::create_dir_all(wiki.join("sub")).unwrap();
        std::fs::create_dir_all(home.join(".steve")).unwrap();
        std::fs::write(wiki.join("a.md"), "# 甲\n苹果").unwrap();
        std::fs::write(wiki.join("sub/b.md"), "---\ntitle: 香蕉页\n---\n香蕉").unwrap();
        let kb = steve_knowledge::Knowledge::bare();
        assert!(kb.set_folder_policy(FolderPolicy::new(&home, home.join(".steve"))));
        assert!(kb.set_folder_places(Arc::new(KbFolders(t.ws.clone()))));
        let m = &env.modules;
        let who =
            steve_modules::testkit::caller(steve_modules::testkit::WS, steve_modules::testkit::ME);
        let src = folder::create(
            m,
            &kb,
            &who,
            SourceBody {
                kind: "folder".into(),
                name: "Wiki".into(),
                path: wiki.to_string_lossy().into(),
                include: None,
                exclude: None,
                visibility: None,
                level: None,
                role: None,
                write_mode: None,
            },
        )
        .unwrap();
        // no restart, no follow job here: the scan builds the roots it needs
        let r = folder::sync_now(m, &kb, &src.id).await.unwrap().unwrap();
        assert_eq!((r.files, r.changed, r.deleted), (2, 2, 0), "{r:?}");
        let snap = t
            .node
            .snapshot(PageRequest {
                cursor: None,
                limit: 100,
            })
            .await
            .unwrap();
        assert_eq!(
            snap.entries.iter().filter(|e| e.method == "scan").count(),
            1,
            "scanned by the Node"
        );
        let docs = || {
            let mut d = env
                .store()
                .read(|c| steve_store::knowledge::Documents(c).docs_of_source(&src.id))
                .unwrap();
            d.sort_by(|a, b| a.r#ref.cmp(&b.r#ref));
            d
        };
        let d = docs();
        assert_eq!(
            d.iter()
                .map(|d| (d.r#ref.as_str(), d.status.as_str(), d.title.as_str()))
                .collect::<Vec<_>>(),
            [("a.md", "active", "a"), ("sub/b.md", "active", "香蕉页")]
        );
        assert!(d.iter().all(|d| d.indexed.is_some() && d.chunks > 0));

        std::fs::remove_file(wiki.join("a.md")).unwrap();
        let r = folder::sync_now(m, &kb, &src.id).await.unwrap().unwrap();
        assert_eq!(r.deleted, 1, "{r:?}");
        assert_eq!(docs()[0].status, "deleted");
    }

    #[test]
    fn item_in_and_session_in_respect_remote_and_portable_project_devices() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let mk_proj = |name: &str, device_id: &str, path: &str, remote_url: Option<&str>| {
            store
                .projects()
                .create(
                    "default",
                    &steve_store::NewProject {
                        name: name.into(),
                        description: String::new(),
                        device_id: device_id.into(),
                        path: path.into(),
                        kind: "git".into(),
                        worktree: true,
                        default_bot: None,
                        release: None,
                        remote_url: remote_url.map(str::to_string),
                        default_branch: None,
                    },
                )
                .unwrap()
        };
        let p_hub = mk_proj("Hub", "hub", "/hub/repo", None);
        let p_rem = mk_proj("Rem", "n_remote", "/remote/repo", None);
        let p_port = mk_proj("Port", "", "", Some("https://example.invalid/repo.git"));
        let kind = store.tags().kinds("default").unwrap().remove(0).id;
        let mk_item = |title: &str, project_id: &str, cwd: &str| {
            let item = store
                .items()
                .create(
                    "default",
                    &steve_store::NewItem {
                        title: title.into(),
                        goal: "g".into(),
                        bot_id: String::new(),
                        project_id: Some(project_id.into()),
                        tags: vec![kind.clone()],
                        ..Default::default()
                    },
                )
                .unwrap()
                .unwrap();
            store
                .items()
                .patch(
                    &item.id,
                    &steve_store::ItemPatch {
                        cwd: Some(Some(cwd.into())),
                        ..Default::default()
                    },
                )
                .unwrap()
                .unwrap()
        };
        let i_hub = mk_item("Hub", &p_hub.id, "/hub/work");
        let i_rem = mk_item("Rem", &p_rem.id, "/remote/stale-cwd");
        let i_port = mk_item("Port", &p_port.id, "/portable/stale-cwd");
        let s_rem = store
            .sessions()
            .create(&steve_store::NewSession {
                workspace_id: "default".into(),
                item_id: Some(i_rem.id.clone()),
                harness: "claude-code".into(),
                cwd: "/remote/repo".into(),
                ..Default::default()
            })
            .unwrap();
        let s_port = store
            .sessions()
            .create(&steve_store::NewSession {
                workspace_id: "default".into(),
                item_id: Some(i_port.id.clone()),
                harness: "claude-code".into(),
                cwd: "/portable/repo".into(),
                ..Default::default()
            })
            .unwrap();

        store
            .read(|tx| -> steve_store::Result<()> {
                assert_eq!(
                    item_in(tx, &i_hub.id)?,
                    Found::At(Place::Device(
                        HUB_DEVICE.into(),
                        hub_dir("/hub/work").unwrap()
                    ))
                );
                assert_eq!(
                    item_in(tx, &i_rem.id)?,
                    Found::At(Place::Device(
                        "n_remote".into(),
                        remote_dir("/remote/repo").unwrap()
                    ))
                );
                assert_eq!(item_in(tx, &i_port.id)?, Found::Nowhere);
                assert_eq!(
                    session_in(tx, &s_rem.id)?,
                    Found::At(Place::Device(
                        "n_remote".into(),
                        remote_dir("/remote/repo").unwrap()
                    ))
                );
                assert_eq!(session_in(tx, &s_port.id)?, Found::Nowhere);
                Ok(())
            })
            .unwrap();
    }
}
