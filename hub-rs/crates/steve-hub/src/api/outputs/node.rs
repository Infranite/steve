/* ── outputs read strictly through the Node that holds the item's files and git ──
Every document, file, folder, branch, or commit outside Hub-owned durable deliverables is read
strictly via `steve-node-api` (`list_root` / `list_dir` / `read_file` / `git_facts`). The Hub
never touches project directories, worktrees, or runs `git` locally. */

use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use serde_json::{Value, json};
use steve_node_api as na;
use steve_runtime::cache::{CacheSpace, Tag};

use super::{
    DIFF_MAX, Found, LIST_MAX, Out, TEXT_MAX, first_word, home_tilde, is_hash, media, plain,
    text_value,
};
use crate::api::blocking;
use crate::api::projects::{normalize, offline, placement_error};
use crate::error::ApiError;
use crate::wire::workspaces::{At, PlacementError, Subject, Workspaces};

/// A place on a Node and how it is shown.
#[derive(Clone)]
pub(crate) struct Addr {
    node: Arc<dyn na::Node>,
    at: Place,
    shown: String,
}

#[derive(Clone, PartialEq)]
enum Place {
    Root(na::RootPath),
    /// In a workspace, at this path inside it (`""`: its top).
    Ws(na::WorkspaceRef, String),
}

/// Where the branch and commit views read git (always through a Node, never Hub-local git).
#[derive(Clone)]
enum Git {
    /// A prepared workspace on a Node (and optional project root on the same Node to prepare if
    /// the primary workspace has no git repository).
    Node {
        node: Arc<dyn na::Node>,
        workspace: na::WorkspaceRef,
        fallback_root: Option<na::RootPath>,
    },
    /// A project root on the colocated Node that can be prepared on demand for git queries.
    ProjectRoot {
        node: Arc<dyn na::Node>,
        root: na::RootPath,
    },
    /// On another device with no prepared workspace to ask: not shown.
    Elsewhere,
}

/// The Hub's own device (accessed through the colocated Node).
struct Local {
    ws: Arc<Workspaces>,
    /// The item's places as the Hub has them (its directory, project, worktree and scratch dir).
    places: Vec<PathBuf>,
    /// The temp directories: the Hub's own, read where they are.
    tmp: Vec<PathBuf>,
}

pub(crate) struct View {
    bases: Vec<Addr>,
    local: Option<Local>,
    git: Git,
}

/// What a file or directory is, as its Node lists it.
pub(crate) struct Entry {
    is_dir: bool,
    size: u64,
    mtime: Option<i64>,
    version: Option<na::Revision>,
}

impl Entry {
    fn dir() -> Entry {
        Entry {
            is_dir: true,
            size: 0,
            mtime: None,
            version: None,
        }
    }
    pub(crate) fn is_dir(&self) -> bool {
        self.is_dir
    }
    pub(crate) fn size(&self) -> u64 {
        self.size
    }
}

enum Seen {
    Here(Entry),
    Gone,
    /// Refused: outside its root, through a link out.
    Outside,
}

/// Why an output cannot be shown: said in the preview, or the request failed (device offline).
pub(crate) enum Fail {
    Missing(String),
    Api(ApiError),
}

impl From<ApiError> for Fail {
    fn from(e: ApiError) -> Self {
        Fail::Api(e)
    }
}

pub(crate) enum Located {
    Node(Addr, Entry),
    /// Read by the Hub (its temp directory).
    Disk(Found),
    /// Gone from disk, kept by git: rev, path, content.
    Git(String, String, String),
}

fn node_error(e: na::Error) -> ApiError {
    match e.code {
        na::Code::Unavailable => offline(),
        _ => ApiError::internal(e.safe_detail),
    }
}

/// `rel` below `base` (both relative, `/`-separated): `.` dropped, `..` only within `rel`.
fn joined(base: &str, rel: &str) -> Option<(String, String)> {
    let mut parts: Vec<&str> = vec![];
    for c in FsPath::new(rel).components() {
        match c {
            Component::Normal(n) => parts.push(n.to_str()?),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            _ => return None,
        }
    }
    let tail = parts.join("/");
    let all = match (base, tail.as_str()) {
        ("", t) => t.to_string(),
        (b, "") => b.to_string(),
        (b, t) => format!("{b}/{t}"),
    };
    na::RelPath::new(all.clone()).ok()?;
    Some((all, tail))
}

impl Addr {
    fn rel(&self) -> &str {
        match &self.at {
            Place::Root(at) => at.rel.as_str(),
            Place::Ws(_, rel) => rel,
        }
    }

    fn at_rel(&self, rel: String, shown: String) -> Option<Addr> {
        let at = match &self.at {
            Place::Root(at) => Place::Root(na::RootPath {
                root: at.root.clone(),
                rel: na::RelPath::new(rel).ok()?,
            }),
            Place::Ws(w, _) => Place::Ws(w.clone(), rel),
        };
        Some(Addr {
            node: self.node.clone(),
            at,
            shown,
        })
    }

    /// `rel` below this place, shown below it.
    fn join(&self, rel: &str) -> Option<Addr> {
        let (all, tail) = joined(self.rel(), rel)?;
        let shown = match tail.as_str() {
            "" => self.shown.clone(),
            t => format!("{}/{t}", self.shown.trim_end_matches('/')),
        };
        self.at_rel(all, shown)
    }

    pub(crate) fn name(&self) -> String {
        self.rel()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string()
    }

    fn file(&self) -> na::FileAddress {
        match &self.at {
            Place::Root(at) => na::FileAddress::Root(at.clone()),
            Place::Ws(w, rel) => na::FileAddress::Workspace(na::PathRef {
                workspace: w.clone(),
                rel: na::RelPath::new(rel.clone()).expect("checked when joined"),
            }),
        }
    }

    async fn page(
        &self,
        cursor: Option<na::Cursor>,
        limit: u32,
    ) -> Result<na::Page<na::FileInfo>, na::Error> {
        let page = na::PageRequest { cursor, limit };
        match &self.at {
            Place::Root(at) => self.node.list_root(at.clone(), page).await,
            Place::Ws(w, rel) => {
                let rel = na::RelPath::new(rel.clone()).expect("checked when joined");
                let p = na::PathRef {
                    workspace: w.clone(),
                    rel,
                };
                self.node.list_dir(p, page).await
            }
        }
    }

    /// What is there: the place itself is a directory when it lists; anything below is found in
    /// its directory's listing.
    async fn stat(&self) -> Result<Seen, ApiError> {
        let seen = |e: na::Error| match e.code {
            na::Code::Invalid | na::Code::NotFound => Ok(Seen::Gone),
            na::Code::Forbidden => Ok(Seen::Outside),
            _ => Err(node_error(e)),
        };
        let rel = self.rel().to_string();
        let parent = match rel.rsplit_once('/') {
            _ if rel.is_empty() => {
                return match self.page(None, 1).await {
                    Ok(_) => Ok(Seen::Here(Entry::dir())),
                    Err(e) => seen(e),
                };
            }
            Some((p, _)) => p.to_string(),
            None => String::new(),
        };
        let Some(up) = self.at_rel(parent, String::new()) else {
            return Ok(Seen::Gone);
        };
        let mut cursor = None;
        loop {
            let page = match up.page(cursor, 1000).await {
                Ok(p) => p,
                Err(e) => return seen(e),
            };
            if let Some(f) = page.items.into_iter().find(|f| f.path.as_str() == rel) {
                return Ok(Seen::Here(Entry {
                    is_dir: f.is_dir,
                    size: f.size,
                    mtime: f.mtime.map(|t| t.0),
                    version: Some(f.version),
                }));
            }
            cursor = page.next;
            if cursor.is_none() {
                return Ok(Seen::Gone);
            }
        }
    }

    /// Everything right below, as far as a person could look through.
    async fn list(&self) -> Result<Vec<na::FileInfo>, ApiError> {
        const MAX: usize = 50_000;
        let mut out = vec![];
        let mut cursor = None;
        loop {
            let page = match self.page(cursor, 1000).await {
                Ok(p) => p,
                Err(e)
                    if matches!(
                        e.code,
                        na::Code::Invalid | na::Code::NotFound | na::Code::Forbidden
                    ) =>
                {
                    return Ok(out);
                }
                Err(e) => return Err(node_error(e)),
            };
            out.extend(page.items);
            cursor = page.next;
            if cursor.is_none() || out.len() >= MAX {
                return Ok(out);
            }
        }
    }

    async fn read(
        &self,
        expected: Option<na::Revision>,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, na::Error> {
        let mut out = vec![];
        let mut step: Option<u64> = None;
        while (out.len() as u64) < len {
            let at = offset + out.len() as u64;
            let left = len - out.len() as u64;
            let each = step.unwrap_or(left).max(1);
            let n = match step {
                Some(_) => left.div_ceil(each).min(READ_WINDOW) as usize,
                None => 1,
            };
            let reads = (0..n as u64).map(|i| {
                self.node.read_file(na::FileRead {
                    path: self.file(),
                    expected: expected.clone(),
                    offset: at + i * each,
                    max: (left - i * each).min(each).min(u32::MAX as u64) as u32,
                })
            });
            let chunks = futures::future::join_all(reads).await;
            for (i, c) in chunks.into_iter().enumerate() {
                if at + i as u64 * each != offset + out.len() as u64 {
                    break;
                }
                let c = c?;
                let none = c.bytes.is_empty();
                if step.is_none() {
                    step = Some(c.bytes.len() as u64);
                }
                out.extend(c.bytes);
                if c.eof || none {
                    out.truncate(len as usize);
                    return Ok(out);
                }
            }
        }
        out.truncate(len as usize);
        Ok(out)
    }
}

/// Reads of one file in flight at once ([`Addr::read`]).
const READ_WINDOW: u64 = 4;

/// Where the outputs of `item` are read through its Node (colocated or remote).
pub(super) async fn view(
    ws: Arc<Workspaces>,
    item: String,
    project: Option<String>,
    o: &Out,
    tmp: Vec<PathBuf>,
) -> Result<View, ApiError> {
    let (cwd, proj) = (o.cwd.clone(), o.project.clone());
    let places = o.roots.clone();
    let w = ws.clone();
    enum Pre {
        Local {
            bound: Option<(Arc<dyn na::Node>, na::WorkspaceRef)>,
            bases: Vec<Addr>,
            project_root: Option<(Arc<dyn na::Node>, na::RootPath)>,
        },
        Remote(Vec<crate::wire::workspaces::Placement>),
    }
    let pre = blocking(move || {
        let item_p = match w.placement_of(Subject::Item(&item)) {
            Ok(p) => Some(p),
            Err(PlacementError::NoWorkspace | PlacementError::NotFound(_)) => None,
            Err(e) => return Err(placement_error(e)),
        };
        if item_p.as_ref().is_none_or(|p| w.is_local_placement(p)) {
            if let Err(e) = w.local_roots() {
                return Err(placement_error(e));
            }
            let bound = item_p.and_then(|p| match p.at {
                At::Workspace(r) => Some((p.node, r)),
                At::Root(_) => None,
            });
            let mut bases = vec![];
            let mut project_root = None;
            for (is_proj, d) in [(false, cwd), (true, proj)]
                .into_iter()
                .filter_map(|(is_p, d)| d.map(|p| (is_p, p)))
            {
                match w.hub_path(&PathBuf::from(normalize(&d.to_string_lossy()))) {
                    Ok(p) => {
                        if let At::Root(at) = p.at {
                            if is_proj {
                                project_root = Some((p.node.clone(), at.clone()));
                            }
                            bases.push(Addr {
                                node: p.node,
                                at: Place::Root(at),
                                shown: home_tilde(&d),
                            });
                        }
                    }
                    Err(PlacementError::Outside) => {}
                    Err(e) => return Err(placement_error(e)),
                }
            }
            return Ok(Pre::Local {
                bound,
                bases,
                project_root,
            });
        }
        let mut found = vec![item_p.expect("not on the Hub's device")];
        if let Some(pid) = project {
            match w.placement_of(Subject::Project(&pid)) {
                Ok(p) if p.at != found[0].at => found.push(p),
                Ok(_) | Err(PlacementError::NoWorkspace | PlacementError::NotFound(_)) => {}
                Err(e) => return Err(placement_error(e)),
            }
        }
        Ok(Pre::Remote(found))
    })
    .await?;
    Ok(match pre {
        Pre::Local {
            bound,
            bases: rest,
            project_root,
        } => local_view(ws, places, tmp, bound, rest, project_root).await?,
        Pre::Remote(found) => {
            let mut bases = vec![];
            let mut git = Git::Elsewhere;
            for p in found {
                match p.at {
                    At::Workspace(w) => {
                        if let Some(a) = workspace_base(&p.node, &w).await? {
                            bases.push(a);
                            if matches!(git, Git::Elsewhere) {
                                git = Git::Node {
                                    node: p.node.clone(),
                                    workspace: w,
                                    fallback_root: None,
                                };
                            }
                        }
                    }
                    At::Root(at) => bases.push(Addr {
                        node: p.node,
                        shown: match at.rel.as_str() {
                            "" => at.root.as_str().to_string(),
                            rel => format!("{}/{rel}", at.root.as_str()),
                        },
                        at: Place::Root(at),
                    }),
                }
            }
            View {
                bases,
                local: None,
                git,
            }
        }
    })
}

/// A local bound workspace's Node git, with optional fallback to the project's root workspace on
/// the same colocated Node (never Hub-local git).
async fn local_view(
    ws: Arc<Workspaces>,
    places: Vec<PathBuf>,
    tmp: Vec<PathBuf>,
    bound: Option<(Arc<dyn na::Node>, na::WorkspaceRef)>,
    rest: Vec<Addr>,
    project_root: Option<(Arc<dyn na::Node>, na::RootPath)>,
) -> Result<View, ApiError> {
    let mut bases = vec![];
    let git = match bound {
        Some((node, w)) => match workspace_base(&node, &w).await? {
            Some(a) => {
                bases.push(a);
                Git::Node {
                    node,
                    workspace: w,
                    fallback_root: project_root.map(|(_, r)| r),
                }
            }
            None => match project_root {
                Some((node, root)) => Git::ProjectRoot { node, root },
                None => Git::Elsewhere,
            },
        },
        None => match project_root {
            Some((node, root)) => Git::ProjectRoot { node, root },
            None => Git::Elsewhere,
        },
    };
    bases.extend(rest);
    Ok(View {
        bases,
        local: Some(Local { ws, places, tmp }),
        git,
    })
}

/// Prepares a read-only handle to a project root directory on the colocated Node so git queries
/// run on the Node when an item's worktree is gone or is not itself a checkout.
async fn prepare_root_workspace(
    node: &Arc<dyn na::Node>,
    root: &na::RootPath,
) -> Result<na::WorkspaceRef, na::Error> {
    let resource = format!("preview-root:{}:{}", root.root.as_str(), root.rel.as_str());
    let now = steve_store::now();
    let op = na::OperationId::new(format!("op_prev_{}", uuid::Uuid::new_v4().simple()))
        .map_err(|e| na::Error::new(na::Code::Invalid, e.to_string()))?;
    let cmd = na::Command {
        id: op.clone(),
        issued_at: na::Timestamp(now),
        accept_before: na::Timestamp(now + 60_000),
        grant: na::GrantId::new("hub").expect("constant grant"),
        body: na::Prepare {
            resource,
            kind: na::PrepareKind::Existing { dir: root.clone() },
        },
    };
    let mut r = node.prepare_workspace(cmd).await?;
    for _ in 0..100 {
        match r.state {
            na::Observed::Finished {
                result: Some(na::OperationResult::Workspace(v)),
                ..
            } => return Ok(v.workspace),
            na::Observed::Finished { error: Some(e), .. } => return Err(e),
            na::Observed::Finished { .. } | na::Observed::Unknown { .. } => {
                return Err(na::Error::new(
                    na::Code::Internal,
                    "prepare workspace ended",
                ));
            }
            _ => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                r = node.operation(op.clone()).await?;
            }
        }
    }
    Err(na::Error::new(
        na::Code::Internal,
        "prepare workspace timed out",
    ))
}

/// The top of a bound workspace, shown as its Node shows it; `None` when it is gone there.
async fn workspace_base(
    node: &Arc<dyn na::Node>,
    w: &na::WorkspaceRef,
) -> Result<Option<Addr>, ApiError> {
    match node.workspace(w.clone()).await {
        Ok(v) => Ok(Some(Addr {
            node: node.clone(),
            at: Place::Ws(w.clone(), String::new()),
            shown: v.display,
        })),
        Err(e) if e.code == na::Code::Unavailable => Err(offline()),
        Err(_) => Ok(None),
    }
}

/// [`super::locate`] through the Node.
pub(crate) async fn locate(o: &Out, v: &View, sub: Option<&str>) -> Result<Located, Fail> {
    let Some(loc) = o.loc.as_deref().map(str::trim).filter(|l| !l.is_empty()) else {
        return Err(Fail::Missing(steve_i18n::t!("hub.output.no_location")));
    };
    let loc = super::super::projects::expand(loc);
    let outside = || Fail::Missing(steve_i18n::t!("hub.output.outside_roots"));
    let abs = FsPath::new(&loc).is_absolute();
    let base = if abs {
        let Some(l) = &v.local else {
            return Err(outside());
        };
        let p = PathBuf::from(normalize(&loc));
        let target = if l
            .places
            .iter()
            .any(|r| p.starts_with(normalize(&r.to_string_lossy())))
        {
            Some(p)
        } else if let Some(local_node) = l.ws.local_node() {
            // Resolve symlinks (e.g. macOS `/var` -> `/private/var`) on the colocated Node so the
            // Hub never calls `canonicalize` on project/worktree paths directly.
            let resolved = local_node
                .path_check(na::PathCheckRequest {
                    path: p.to_string_lossy().into_owned(),
                })
                .await
                .ok()
                .and_then(|r| r.canonical)
                .map(PathBuf::from);
            let mut matched = None;
            if let Some(resolved) = resolved {
                for r in &l.places {
                    let norm_r = normalize(&r.to_string_lossy());
                    if resolved.starts_with(&norm_r) {
                        matched = Some(resolved.clone());
                        break;
                    }
                    if let Ok(rc) = local_node
                        .path_check(na::PathCheckRequest {
                            path: r.to_string_lossy().into_owned(),
                        })
                        .await
                        && let Some(canon_r) = rc.canonical
                        && resolved.starts_with(FsPath::new(&canon_r))
                    {
                        matched = Some(resolved.clone());
                        break;
                    }
                }
            }
            matched
        } else {
            None
        };
        let Some(p) = target else {
            // the temp directory is the Hub's own: read where it is, as always
            let hub = Out {
                cwd: None,
                project: None,
                roots: l.tmp.clone(),
                ..o.clone()
            };
            let sub = sub.map(str::to_string);
            return blocking(move || Ok(super::locate(&hub, sub.as_deref())))
                .await?
                .map(Located::Disk)
                .map_err(Fail::Missing);
        };
        let ws = l.ws.clone();
        let q = p.clone();
        let placed = blocking(move || Ok(ws.hub_path(&q))).await?;
        let a = match placed {
            Ok(pl) => match pl.at {
                At::Root(at) => Addr {
                    node: pl.node,
                    at: Place::Root(at),
                    shown: home_tilde(&p),
                },
                At::Workspace(_) => return Err(outside()),
            },
            Err(PlacementError::Outside) => return Err(outside()),
            Err(e) => return Err(Fail::Api(placement_error(e))),
        };
        match a.stat().await? {
            Seen::Here(e) => Some((a, e)),
            Seen::Outside => return Err(outside()),
            Seen::Gone => None,
        }
    } else {
        let mut found = None;
        for b in &v.bases {
            let Some(a) = b.join(&loc) else { continue };
            match a.stat().await? {
                Seen::Here(e) => {
                    found = Some((a, e));
                    break;
                }
                Seen::Outside => return Err(outside()),
                Seen::Gone => {}
            }
        }
        found
    };
    let Some((base, entry)) = base else {
        // a document of a finished item: its worktree is gone, the branch or main still has it
        if !abs
            && sub.is_none()
            && plain(&loc).is_some()
            && let Some(g) = node_doc(o, v, &loc).await?
        {
            return Ok(g);
        }
        return Err(Fail::Missing(steve_i18n::t!(
            "hub.output.cleaned_up",
            loc = loc
        )));
    };
    match sub.filter(|s| !s.is_empty()) {
        None => Ok(Located::Node(base, entry)),
        Some(s) => {
            let bad = || Fail::Missing(steve_i18n::t!("hub.output.bad_path"));
            plain(s).ok_or_else(bad)?;
            let missing = || Fail::Missing(steve_i18n::t!("hub.output.path_missing", path = s));
            if !entry.is_dir {
                return Err(missing());
            }
            let a = base.join(s).ok_or_else(bad)?;
            let a = Addr {
                shown: format!("{}/{}", base.shown.trim_end_matches('/'), s),
                ..a
            };
            match a.stat().await? {
                Seen::Here(e) => Ok(Located::Node(a, e)),
                Seen::Gone => Err(missing()),
                Seen::Outside => Err(bad()),
            }
        }
    }
}

async fn read_git_doc_in(
    node: &Arc<dyn na::Node>,
    w: &na::WorkspaceRef,
    o: &Out,
    loc: &str,
) -> Result<Option<Located>, Fail> {
    let Ok(path) = na::RelPath::new(loc) else {
        return Ok(None);
    };
    let revs = o
        .branch
        .iter()
        .filter(|b| !b.is_empty() && !b.starts_with('-'))
        .cloned()
        .chain(["HEAD".to_string()]);
    for rev in revs {
        let read = na::GitRead::Show {
            rev: rev.clone(),
            path: Some(path.clone()),
            max: (TEXT_MAX + 4096) as u32,
        };
        let f = match facts(node, w, vec![], vec![read]).await {
            Ok(f) => f,
            Err(e) => match e.code {
                na::Code::Unavailable => return Err(Fail::Api(offline())),
                na::Code::Invalid | na::Code::Unsupported => continue,
                _ => return Err(Fail::Missing(steve_i18n::t!("hub.output.git_failed"))),
            },
        };
        if let Some(na::GitAnswer::Blob {
            found: true, bytes, ..
        }) = f.reads.into_iter().next().map(|r| r.answer)
        {
            let text = String::from_utf8_lossy(&bytes).trim().to_string();
            return Ok(Some(Located::Git(rev, loc.to_string(), text)));
        }
    }
    Ok(None)
}

/// The document `loc` as the item's branch, else HEAD, has it on its Node.
async fn node_doc(o: &Out, v: &View, loc: &str) -> Result<Option<Located>, Fail> {
    match &v.git {
        Git::Elsewhere => Ok(None),
        Git::Node {
            node,
            workspace,
            fallback_root,
        } => {
            if let Some(found) = read_git_doc_in(node, workspace, o, loc).await? {
                return Ok(Some(found));
            }
            if let Some(root) = fallback_root
                && let Ok(pw) = prepare_root_workspace(node, root).await
            {
                return read_git_doc_in(node, &pw, o, loc).await;
            }
            Ok(None)
        }
        Git::ProjectRoot { node, root } => {
            let pw = match prepare_root_workspace(node, root).await {
                Ok(w) => w,
                Err(e) if e.code == na::Code::Unavailable => return Err(Fail::Api(offline())),
                Err(_) => return Ok(None),
            };
            read_git_doc_in(node, &pw, o, loc).await
        }
    }
}

async fn facts(
    node: &Arc<dyn na::Node>,
    w: &na::WorkspaceRef,
    refs: Vec<String>,
    reads: Vec<na::GitRead>,
) -> Result<na::GitFacts, na::Error> {
    node.git_facts(na::GitQuery {
        workspace: w.clone(),
        refs,
        ranges: vec![],
        fetch: false,
        reads,
        // a preview reads no working tree: no untracked-file scan for it
        heads_only: true,
    })
    .await
}

fn missing(reason: String) -> Value {
    json!({ "type": "missing", "reason": reason })
}

/// [`super::describe`] through the Node.
pub(crate) async fn describe(o: Out, v: View, sub: Option<String>) -> Result<Value, ApiError> {
    if let Some(u) = o
        .loc
        .as_deref()
        .filter(|l| l.starts_with("http://") || l.starts_with("https://"))
    {
        return Ok(json!({ "type": "link", "url": u }));
    }
    let k = steve_store::canonical_output_kind(&o.kind);
    if sub.is_none() {
        let is_commit = k == "commit";
        if is_commit || k == "branch" {
            return match &v.git {
                Git::Elsewhere => Ok(missing(steve_i18n::t!("hub.output.git_elsewhere"))),
                Git::Node {
                    node,
                    workspace,
                    fallback_root,
                } => {
                    let shown = match is_commit {
                        true => node_commit(&o, node, workspace).await?,
                        false => node_branch(&o, &v, node, workspace).await?,
                    };
                    match shown {
                        Ok(shown) => Ok(shown),
                        Err(reason) => {
                            if let Some(root) = fallback_root
                                && let Ok(pw) = prepare_root_workspace(node, root).await
                            {
                                let fb = match is_commit {
                                    true => node_commit(&o, node, &pw).await?,
                                    false => node_branch(&o, &v, node, &pw).await?,
                                };
                                return Ok(fb.unwrap_or_else(missing));
                            }
                            Ok(missing(reason))
                        }
                    }
                }
                Git::ProjectRoot { node, root } => {
                    let pw = match prepare_root_workspace(node, root).await {
                        Ok(w) => w,
                        Err(e) if e.code == na::Code::Unavailable => return Err(offline()),
                        Err(_) => return Ok(missing(steve_i18n::t!("hub.output.no_repo"))),
                    };
                    let shown = match is_commit {
                        true => node_commit(&o, node, &pw).await?,
                        false => node_branch(&o, &v, node, &pw).await?,
                    };
                    Ok(shown.unwrap_or_else(missing))
                }
            };
        }
    }
    match locate(&o, &v, sub.as_deref()).await {
        Ok(Located::Node(a, e)) if e.is_dir => node_dir(&a).await,
        Ok(Located::Node(a, e)) => node_file(&a, &e).await,
        Ok(Located::Disk(f)) => blocking(move || Ok(super::shown(f))).await,
        Ok(Located::Git(rev, rel, text)) => Ok(super::from_git(&rev, &rel, &text)),
        Err(Fail::Missing(r)) => Ok(missing(r)),
        Err(Fail::Api(e)) => Err(e),
    }
}

async fn node_dir(a: &Addr) -> Result<Value, ApiError> {
    let mut ents: Vec<(bool, String, u64, Value)> = a
        .list()
        .await?
        .into_iter()
        .filter_map(|f| {
            let name = f.path.as_str().rsplit('/').next()?.to_string();
            let m = f.mtime.map(|t| json!(t.0 as u64)).unwrap_or(Value::Null);
            (!name.starts_with('.')).then_some((!f.is_dir, name, f.size, m))
        })
        .collect();
    ents.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let more = ents.len() > LIST_MAX;
    let entries: Vec<Value> = ents
        .into_iter()
        .take(LIST_MAX)
        .map(|(file, name, size, m)| {
            let form = if file { media(&name).0 } else { None };
            json!({ "name": name, "dir": !file, "size": if file { json!(size) } else { Value::Null }, "modified": m, "form": form })
        })
        .collect();
    Ok(json!({ "type": "dir", "path": a.shown, "entries": entries, "truncated": more }))
}

async fn node_file(a: &Addr, e: &Entry) -> Result<Value, ApiError> {
    let name = a.name();
    let mut v = match media(&name) {
        (Some(form), mime) => {
            json!({ "type": form, "name": name, "mime": mime, "large": super::large(form, e.size) })
        }
        (None, _) => {
            let buf = match a.read(e.version.clone(), 0, TEXT_MAX as u64 + 1).await {
                Ok(b) => b,
                Err(err) if err.code == na::Code::Unavailable => return Err(offline()),
                Err(_) => vec![],
            };
            text_value(&name, &buf)
        }
    };
    v["path"] = json!(a.shown);
    v["size"] = json!(e.size);
    v["modified"] = e.mtime.map(|t| json!(t as u64)).unwrap_or(Value::Null);
    Ok(v)
}

type Shown = Result<Value, String>;

fn git_miss(e: na::Error, otherwise: String) -> Result<Shown, ApiError> {
    match e.code {
        na::Code::Unavailable => Err(offline()),
        na::Code::Unsupported => Ok(Ok(missing(steve_i18n::t!("hub.output.git_elsewhere")))),
        na::Code::Invalid => Ok(Err(otherwise)),
        _ => Ok(Ok(missing(steve_i18n::t!("hub.output.git_failed")))),
    }
}

fn short(c: &na::CommitInfo) -> String {
    c.abbrev
        .clone()
        .unwrap_or_else(|| c.sha[..c.sha.len().min(7)].to_string())
}

fn at_ms(t: na::Timestamp) -> Value {
    json!(t.0 as u64)
}

async fn node_commit(
    o: &Out,
    node: &Arc<dyn na::Node>,
    w: &na::WorkspaceRef,
) -> Result<Shown, ApiError> {
    let hash = [
        first_word(&o.title),
        o.loc.as_deref().map(first_word).unwrap_or_default(),
    ]
    .into_iter()
    .find(|h| is_hash(h));
    let Some(hash) = hash else {
        return Ok(Ok(missing(steve_i18n::t!("hub.output.no_commit_hash"))));
    };
    let read = na::GitRead::Show {
        rev: hash.to_string(),
        path: None,
        max: DIFF_MAX as u32,
    };
    let f = match facts(node, w, vec![], vec![read]).await {
        Ok(f) => f,
        Err(e) => return git_miss(e, steve_i18n::t!("hub.output.no_repo")),
    };
    let Some(na::GitAnswer::Commit {
        commit,
        stat,
        patch,
        truncated,
    }) = f.reads.into_iter().next().map(|r| r.answer)
    else {
        return Ok(Err(steve_i18n::t!("hub.output.commit_gone", hash = hash)));
    };
    Ok(Ok(json!({
        "type": "commit",
        "hash": commit.sha,
        "author": commit.author,
        "at": at_ms(commit.time),
        "message": commit.body.as_deref().unwrap_or_default().trim(),
        "stat": stat,
        "diff": patch,
        "truncated": truncated,
    })))
}

/// Maximum commits loaded for one branch in both artifact branch previews and `/api/items/{id}/git`.
/// Keeps Node payloads bounded while covering long-running feature branches.
const BRANCH_LOG_MAX_COMMITS: u32 = 200;

/// Short in-process TTL for `/api/items/{id}/git` responses so rapid tab switches or reconnects do
/// not repeatedly hit the Node. Item/session events invalidate entries immediately via `Tag::of("item", id)`.
const ITEM_GIT_CACHE_TTL: Duration = Duration::from_secs(5);

/// Cache key for `/api/items/{id}/git`: binds the item metadata so branch/project/cwd changes
/// miss immediately even before an event invalidation arrives.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) struct ItemGitCacheKey {
    pub ws: String,
    pub item_id: String,
    pub branch: Option<String>,
    pub project_id: Option<String>,
    pub worktree_hint: Option<String>,
}

/// Owned item metadata passed from `api/items.rs::git` after its single workspace-ownership check.
#[derive(Clone, Debug)]
pub(crate) struct ItemGitMeta {
    pub ws: String,
    pub branch: Option<String>,
    pub project_id: Option<String>,
    pub worktree_hint: Option<String>,
}

/// Approximate memory weight (bytes) of one cached `ItemGitResponse` for moka capacity accounting.
fn weigh_item_git(resp: &steve_types::ItemGitResponse) -> u32 {
    let mut bytes = 256usize + resp.stat.len();
    for c in &resp.commits {
        bytes += 96 + c.subject.len() + c.body.as_ref().map_or(0, String::len) + c.author.len();
    }
    for f in &resp.files {
        bytes += 64 + f.path.len() + f.patch.len();
    }
    bytes.min(u32::MAX as usize) as u32
}

pub(crate) static ITEM_GIT_SPACE: CacheSpace<ItemGitCacheKey, steve_types::ItemGitResponse> =
    CacheSpace {
        name: "item_git",
        ttl: ITEM_GIT_CACHE_TTL,
        stale_for: Duration::ZERO,
        share_pct: 5,
        tags: |key| vec![Tag::of("item", &key.item_id)],
        weigh: weigh_item_git,
    };

pub(crate) const ITEM_GIT_CACHE_SPEC: (&str, u8) = (ITEM_GIT_SPACE.name, ITEM_GIT_SPACE.share_pct);

#[cfg(test)]
pub(crate) fn register_cache_spaces(caches: &steve_runtime::cache::Caches) {
    let _ = caches.space(&ITEM_GIT_SPACE);
}

/// Shared Node-backed snapshot of one Git branch (commits, base, unified diff, and optional
/// working-tree status when the workspace is checked out on that exact branch).
struct BranchSnapshot {
    branch: String,
    base: Option<String>,
    head: Option<String>,
    dirty: bool,
    dirty_files: u32,
    commits: Vec<steve_types::ItemGitCommit>,
    stat: String,
    diff: String,
    truncated: bool,
}

enum BranchQueryError {
    Probe(na::Error),
    Detail(na::Error),
}

/// Unified Node-backed Git branch query shared by artifact branch previews (`node_branch`) and
/// `GET /api/items/{id}/git`.
///
/// - Resolves the repository's real default branch via `GitRead::DefaultBranch` instead of hardcoding `main`/`master`.
/// - Falls back to the workspace's checked-out `HEAD` branch ONLY when `branch_candidates` is empty
///   and `allow_checked_out_fallback` is true (never on a shared project root, and never when an
///   explicit item branch was specified but does not exist).
/// - Attaches `dirty` / `dirty_files` only when `include_status` is true AND the workspace is
///   checked out on the resolved branch (preventing a shared repo's working tree from leaking onto
///   another branch).
async fn query_branch_snapshot(
    node: &Arc<dyn na::Node>,
    w: &na::WorkspaceRef,
    branch_candidates: &[&str],
    allow_checked_out_fallback: bool,
    include_status: bool,
) -> Result<Option<BranchSnapshot>, BranchQueryError> {
    let mut valid_candidates: Vec<&str> = Vec::new();
    for b in branch_candidates {
        if !b.is_empty() && !b.starts_with('-') && !valid_candidates.contains(b) {
            valid_candidates.push(b);
        }
    }
    let refs = valid_candidates
        .iter()
        .map(|b| format!("refs/heads/{b}"))
        .collect();
    let mut probe_reads = vec![na::GitRead::DefaultBranch];
    if include_status {
        probe_reads.push(na::GitRead::Status);
    }
    let probe = node
        .git_facts(na::GitQuery {
            workspace: w.clone(),
            refs,
            ranges: vec![],
            fetch: false,
            reads: probe_reads,
            heads_only: !include_status,
        })
        .await
        .map_err(BranchQueryError::Probe)?;

    let has = |b: &str| {
        probe
            .refs
            .iter()
            .any(|(r, sha)| sha.is_some() && r.strip_prefix("refs/heads/") == Some(b))
    };
    let mut default_branch: Option<String> = None;
    let mut status_entries: u32 = 0;
    for r in &probe.reads {
        match &r.answer {
            na::GitAnswer::DefaultBranch { branch } => {
                default_branch = branch.clone();
            }
            na::GitAnswer::Status { entries } => {
                status_entries = entries.len() as u32;
            }
            _ => {}
        }
    }

    let resolved = valid_candidates
        .iter()
        .find(|b| has(b))
        .map(|b| (*b).to_string())
        .or_else(|| {
            if valid_candidates.is_empty() && allow_checked_out_fallback {
                probe.branch.clone()
            } else {
                None
            }
        });
    let Some(branch) = resolved else {
        return Ok(None);
    };

    let base = default_branch
        .filter(|b| b != &branch && b.strip_prefix("origin/") != Some(branch.as_str()));

    let rev_range = na::RevRange {
        from: base.clone(),
        to: branch.clone(),
    };
    let mut detail_reads = vec![na::GitRead::Log {
        range: rev_range.clone(),
        max: BRANCH_LOG_MAX_COMMITS,
    }];
    if base.is_some() {
        detail_reads.push(na::GitRead::Diff {
            range: rev_range,
            max: DIFF_MAX as u32,
        });
    }
    let detail = node
        .git_facts(na::GitQuery {
            workspace: w.clone(),
            refs: vec![],
            ranges: vec![],
            fetch: false,
            reads: detail_reads,
            heads_only: true,
        })
        .await
        .map_err(BranchQueryError::Detail)?;

    let mut commits = Vec::new();
    let mut stat = String::new();
    let mut diff = String::new();
    let mut truncated = false;
    for r in detail.reads {
        match r.answer {
            na::GitAnswer::Log {
                commits: cs,
                truncated: log_cut,
            } => {
                truncated |= log_cut;
                commits = cs
                    .into_iter()
                    .map(|c| {
                        let abbrev = short(&c);
                        let body = c
                            .body
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != c.subject.trim())
                            .map(str::to_string);
                        steve_types::ItemGitCommit {
                            hash: c.sha,
                            abbrev,
                            subject: c.subject,
                            body,
                            author: c.author,
                            at: c.time.0,
                        }
                    })
                    .collect();
            }
            na::GitAnswer::Diff {
                stat: s,
                patch,
                truncated: diff_cut,
            } => {
                stat = s;
                diff = patch;
                truncated |= diff_cut;
            }
            _ => {}
        }
    }

    let on_branch = probe.branch.as_deref() == Some(branch.as_str());
    let head = commits
        .first()
        .map(|c| c.hash.clone())
        .or_else(|| (on_branch && !probe.head.is_empty()).then_some(probe.head.clone()));
    Ok(Some(BranchSnapshot {
        branch,
        base,
        head,
        dirty: include_status && on_branch && probe.dirty,
        dirty_files: if include_status && on_branch {
            status_entries
        } else {
            0
        },
        commits,
        stat,
        diff,
        truncated,
    }))
}

async fn node_branch(
    o: &Out,
    v: &View,
    node: &Arc<dyn na::Node>,
    w: &na::WorkspaceRef,
) -> Result<Shown, ApiError> {
    let named = first_word(&o.title);
    let candidates: Vec<&str> = [Some(named), o.branch.as_deref()]
        .into_iter()
        .flatten()
        .filter(|b| !b.is_empty() && !b.starts_with('-'))
        .collect();
    let snap = match query_branch_snapshot(node, w, &candidates, false, false).await {
        Ok(Some(s)) => s,
        Ok(None) => {
            let shown = if named.is_empty() {
                o.branch.as_deref().unwrap_or_default()
            } else {
                named
            };
            return Ok(Err(steve_i18n::t!(
                "hub.output.branch_gone",
                branch = shown
            )));
        }
        Err(BranchQueryError::Probe(e)) => {
            return git_miss(e, steve_i18n::t!("hub.output.no_repo"));
        }
        Err(BranchQueryError::Detail(e)) => match e.code {
            na::Code::Unavailable => return Err(offline()),
            na::Code::Invalid | na::Code::Unsupported => {
                let name = candidates.first().copied().unwrap_or_default().to_string();
                BranchSnapshot {
                    branch: name,
                    base: None,
                    head: None,
                    dirty: false,
                    dirty_files: 0,
                    commits: vec![],
                    stat: String::new(),
                    diff: String::new(),
                    truncated: false,
                }
            }
            _ => return Ok(Ok(missing(steve_i18n::t!("hub.output.git_failed")))),
        },
    };
    let commits: Vec<Value> = snap
        .commits
        .into_iter()
        .map(|c| {
            json!({
                "hash": c.abbrev,
                "subject": c.subject,
                "author": c.author,
                "at": at_ms(na::Timestamp(c.at)),
            })
        })
        .collect();
    Ok(Ok(json!({
        "type": "branch",
        "branch": snap.branch,
        "base": snap.base,
        "worktree": worktree(o, v).await?,
        "commits": commits,
        "stat": snap.stat,
        "diff": snap.diff,
        "truncated": snap.truncated,
    })))
}

/// The branch's worktree when it is still there (on the Hub's device, under a local root).
async fn worktree(o: &Out, v: &View) -> Result<Value, ApiError> {
    let (Some(l), Some(loc)) = (&v.local, o.loc.as_deref()) else {
        return Ok(Value::Null);
    };
    let p = PathBuf::from(loc);
    if !p.is_absolute() {
        return Ok(Value::Null);
    }
    let (ws, q) = (l.ws.clone(), PathBuf::from(normalize(loc)));
    let Ok(pl) = blocking(move || Ok(ws.hub_path(&q))).await? else {
        return Ok(Value::Null);
    };
    let At::Root(at) = pl.at else {
        return Ok(Value::Null);
    };
    let a = Addr {
        node: pl.node,
        at: Place::Root(at),
        shown: String::new(),
    };
    Ok(match a.stat().await? {
        Seen::Here(_) => json!(home_tilde(&p)),
        _ => Value::Null,
    })
}

/// `len` bytes of the file at `a` from `start`, read from its Node as they are sent.
pub(crate) fn stream(a: Addr, e: &Entry, start: u64, len: u64) -> Body {
    const CHUNK: u64 = 96 * 1024;
    let expected = e.version.clone();
    let s = futures::stream::unfold((a, start, len), move |(a, at, left)| {
        let expected = expected.clone();
        async move {
            if left == 0 {
                return None;
            }
            match a.read(expected, at, left.min(CHUNK)).await {
                Ok(b) if !b.is_empty() => {
                    let n = b.len() as u64;
                    Some((Ok(b), (a, at + n, left - n)))
                }
                Ok(_) => Some((
                    Err(std::io::Error::other("the file ended early")),
                    (a, at, 0),
                )),
                Err(err) => Some((Err(std::io::Error::other(err.safe_detail)), (a, at, 0))),
            }
        }
    });
    Body::from_stream(s)
}

fn empty_item_git(status: steve_types::ItemGitStatus) -> steve_types::ItemGitResponse {
    steve_types::ItemGitResponse {
        status,
        branch: None,
        base: None,
        worktree: None,
        head: None,
        dirty: false,
        dirty_files: 0,
        commits: Vec::new(),
        files: Vec::new(),
        stat: String::new(),
        truncated: false,
    }
}

/// Deterministically split a unified `git diff` string into strongly-typed per-file entries.
pub(crate) fn parse_unified_diff(patch: &str) -> Vec<steve_types::ItemGitDiffFile> {
    if patch.trim().is_empty() {
        return Vec::new();
    }
    let mut blocks: Vec<&str> = Vec::new();
    let mut start: Option<usize> = None;
    let mut offset = 0usize;
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            if let Some(s) = start {
                blocks.push(&patch[s..offset]);
            }
            start = Some(offset);
        }
        offset += line.len();
    }
    if let Some(s) = start {
        blocks.push(&patch[s..]);
    }
    blocks
        .into_iter()
        .filter_map(|block| {
            let trimmed = block.trim_end_matches('\n');
            let first = trimmed.lines().next()?;
            let mut path = first
                .strip_prefix("diff --git ")
                .and_then(|rest| rest.rsplit_once(" b/").map(|(_, b)| b))
                .unwrap_or("?")
                .to_string();
            let mut status = steve_types::ItemGitFileStatus::Modified;
            let mut binary = false;
            let mut added: u32 = 0;
            let mut removed: u32 = 0;
            let mut body_start: Option<usize> = None;
            let mut pos = 0usize;
            for line in trimmed.split_inclusive('\n') {
                let l = line.trim_end_matches('\n');
                if l.starts_with("new file mode ") {
                    status = steve_types::ItemGitFileStatus::Added;
                } else if l.starts_with("deleted file mode ") {
                    status = steve_types::ItemGitFileStatus::Deleted;
                } else if let Some(to) = l.strip_prefix("rename to ") {
                    status = steve_types::ItemGitFileStatus::Renamed;
                    path = to.to_string();
                } else if l.starts_with("Binary files ") || l == "GIT binary patch" {
                    binary = true;
                } else if l.starts_with("@@") && body_start.is_none() {
                    body_start = Some(pos);
                }
                if body_start.is_some() {
                    if l.starts_with('+') && !l.starts_with("+++") {
                        added = added.saturating_add(1);
                    } else if l.starts_with('-') && !l.starts_with("---") {
                        removed = removed.saturating_add(1);
                    }
                }
                pos += line.len();
            }
            let hunk_patch = body_start
                .map(|idx| trimmed[idx..].to_string())
                .unwrap_or_default();
            Some(steve_types::ItemGitDiffFile {
                path,
                status,
                added,
                removed,
                patch: hunk_patch,
                binary,
            })
        })
        .collect()
}

/// Query one Node workspace for live Git branch, commits, status, and branch diff via the shared
/// [`query_branch_snapshot`] helper.
async fn query_item_git_in(
    node: &Arc<dyn na::Node>,
    w: &na::WorkspaceRef,
    preferred_branch: Option<&str>,
    allow_checked_out_fallback: bool,
    worktree_display: Option<String>,
) -> Result<steve_types::ItemGitResponse, na::Error> {
    let candidates: Vec<&str> = preferred_branch
        .into_iter()
        .filter(|b| !b.is_empty() && !b.starts_with('-'))
        .collect();
    let snap =
        match query_branch_snapshot(node, w, &candidates, allow_checked_out_fallback, true).await {
            Ok(Some(s)) => s,
            Ok(None) => {
                let mut resp = empty_item_git(steve_types::ItemGitStatus::NoBranch);
                resp.worktree = worktree_display;
                return Ok(resp);
            }
            Err(BranchQueryError::Probe(e) | BranchQueryError::Detail(e)) => return Err(e),
        };
    let files = parse_unified_diff(&snap.diff);
    Ok(steve_types::ItemGitResponse {
        status: steve_types::ItemGitStatus::Ready,
        branch: Some(snap.branch),
        base: snap.base,
        worktree: worktree_display,
        head: snap.head,
        dirty: snap.dirty,
        dirty_files: snap.dirty_files,
        commits: snap.commits,
        files,
        stat: snap.stat,
        truncated: snap.truncated,
    })
}

/// Strictly Node-backed live Git facts for `GET /api/items/{id}/git` (zero Hub-local git),
/// served through the short-TTL process cache (`ITEM_GIT_SPACE`) invalidated on item/session events.
pub(crate) async fn item_git(
    st: &crate::api::AppState,
    id: &str,
    meta: ItemGitMeta,
) -> Result<steve_types::ItemGitResponse, ApiError> {
    let Some(workspaces) = st.workspaces.clone() else {
        return Ok(empty_item_git(steve_types::ItemGitStatus::Unavailable));
    };

    #[derive(Clone)]
    enum LoadErr {
        Uncached(steve_types::ItemGitResponse),
        Api(ApiError),
    }

    let key = ItemGitCacheKey {
        ws: meta.ws.clone(),
        item_id: id.to_string(),
        branch: meta.branch.clone(),
        project_id: meta.project_id.clone(),
        worktree_hint: meta.worktree_hint.clone(),
    };
    let item_id = id.to_string();
    let res = st
        .item_git_cache
        .get_or_load(key, || async move {
            let resp = load_item_git(workspaces, &item_id, meta)
                .await
                .map_err(LoadErr::Api)?;
            if matches!(
                resp.status,
                steve_types::ItemGitStatus::Offline | steve_types::ItemGitStatus::Unavailable
            ) {
                return Err(LoadErr::Uncached(resp));
            }
            Ok(resp)
        })
        .await;
    match res {
        Ok(cached) => Ok((*cached).clone()),
        Err(LoadErr::Uncached(resp)) => Ok(resp),
        Err(LoadErr::Api(e)) => Err(e),
    }
}

async fn load_item_git(
    workspaces: Arc<Workspaces>,
    id: &str,
    meta: ItemGitMeta,
) -> Result<steve_types::ItemGitResponse, ApiError> {
    let ItemGitMeta {
        branch,
        project_id,
        worktree_hint,
        ..
    } = meta;
    let (w, item_key, proj_key) = (workspaces, id.to_string(), project_id);
    enum Target {
        Workspace {
            node: Arc<dyn na::Node>,
            workspace: na::WorkspaceRef,
            fallback_root: Option<(Arc<dyn na::Node>, na::RootPath)>,
        },
        ProjectRoot {
            node: Arc<dyn na::Node>,
            root: na::RootPath,
        },
        Status(steve_types::ItemGitStatus),
    }

    let target = blocking(move || {
        let item_p = match w.placement_of(Subject::Item(&item_key)) {
            Ok(p) => Some(p),
            Err(PlacementError::NoWorkspace | PlacementError::NotFound(_)) => None,
            Err(PlacementError::Offline { .. } | PlacementError::LocalOff) => {
                return Ok(Target::Status(steve_types::ItemGitStatus::Offline));
            }
            Err(err) => {
                tracing::warn!(item_id = %item_key, error = %err, "item git placement lookup failed");
                return Ok(Target::Status(steve_types::ItemGitStatus::Unavailable));
            }
        };
        let proj_root = proj_key.as_deref().and_then(|pid| {
            w.placement_of(Subject::Project(pid))
                .ok()
                .and_then(|p| match p.at {
                    At::Root(r) => Some((p.node, r)),
                    At::Workspace(_) => None,
                })
        });
        match item_p {
            Some(p) => match p.at {
                At::Workspace(ws_ref) => Ok(Target::Workspace {
                    node: p.node,
                    workspace: ws_ref,
                    fallback_root: proj_root,
                }),
                At::Root(r) => Ok(Target::ProjectRoot {
                    node: p.node,
                    root: r,
                }),
            },
            None => match proj_root {
                Some((node, root)) => Ok(Target::ProjectRoot { node, root }),
                None => Ok(Target::Status(steve_types::ItemGitStatus::NoWorkspace)),
            },
        }
    })
    .await?;

    let map_err = |stage: &'static str, e: na::Error| {
        tracing::warn!(
            item_id = %id,
            stage,
            code = ?e.code,
            detail = %e.safe_detail,
            "item git node query failed"
        );
        match e.code {
            na::Code::Unavailable => steve_types::ItemGitStatus::Offline,
            na::Code::Invalid => steve_types::ItemGitStatus::NoRepo,
            _ => steve_types::ItemGitStatus::Unavailable,
        }
    };

    match target {
        Target::Status(s) => Ok(empty_item_git(s)),
        Target::Workspace {
            node,
            workspace,
            fallback_root,
        } => {
            // Avoid an extra `node.workspace(...)` RPC when the DB already has `items.cwd`.
            let display = match worktree_hint {
                Some(hint) => Some(hint),
                None => match node.workspace(workspace.clone()).await {
                    Ok(v) => Some(v.display),
                    Err(e) => {
                        tracing::warn!(
                            item_id = %id,
                            code = ?e.code,
                            detail = %e.safe_detail,
                            "item git workspace display lookup failed"
                        );
                        None
                    }
                },
            };
            let allow_checked_out_fallback = branch.is_none();
            match query_item_git_in(
                &node,
                &workspace,
                branch.as_deref(),
                allow_checked_out_fallback,
                display.clone(),
            )
            .await
            {
                Ok(resp) => Ok(resp),
                Err(e) if e.code == na::Code::Invalid => {
                    if let Some((fnode, froot)) = fallback_root {
                        match prepare_root_workspace(&fnode, &froot).await {
                            Ok(pw) => {
                                // Shared project root: never fall back to the root's checked-out branch.
                                return Ok(query_item_git_in(
                                    &fnode,
                                    &pw,
                                    branch.as_deref(),
                                    false,
                                    display,
                                )
                                .await
                                .unwrap_or_else(|err| {
                                    empty_item_git(map_err("fallback_root_query", err))
                                }));
                            }
                            Err(err) => {
                                let _ = map_err("fallback_root_prepare", err);
                            }
                        }
                    }
                    Ok(empty_item_git(steve_types::ItemGitStatus::NoRepo))
                }
                Err(e) => Ok(empty_item_git(map_err("workspace_query", e))),
            }
        }
        Target::ProjectRoot { node, root } => {
            let pw = match prepare_root_workspace(&node, &root).await {
                Ok(w) => w,
                Err(e) => return Ok(empty_item_git(map_err("project_root_prepare", e))),
            };
            // Shared project root: strictly require the item's own branch; never show main as ready.
            Ok(
                query_item_git_in(&node, &pw, branch.as_deref(), false, worktree_hint)
                    .await
                    .unwrap_or_else(|e| empty_item_git(map_err("project_root_query", e))),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{g, out, repo};
    use super::super::{describe as on_disk, locate as locate_disk};
    use super::*;
    use std::time::Duration;
    use steve_node_api::WorkspaceExecutor as _;
    use steve_node_api::testkit::FakeNode;

    fn local_node(dir: &FsPath) -> Arc<steve_node::LocalNode> {
        Arc::new(
            steve_node::LocalNode::open(steve_node::NodeConfig {
                ceiling: steve_node::PolicyCeiling::unlimited(),
                node: na::NodeId::new("local").unwrap(),
                home: dir.join("node"),
                acp: steve_acp::AcpConfig {
                    declared: Default::default(),
                    adapters: Default::default(),
                    node: "node".into(),
                    claude_executable: "/usr/bin/false".into(),
                    claude_config_dir: None,
                    steve_home: dir.join("steve"),
                    codex_home: dir.join("codex"),
                    user_home: dir.to_path_buf(),
                    version: "test".into(),
                },
                roots: vec![steve_node::Root {
                    id: na::RootId::new("r").unwrap(),
                    path: dir.to_path_buf(),
                    display: "local workspace".into(),
                    access: na::RootAccess::ReadWrite,
                }],
                capacity: na::Capacity {
                    sessions: 0,
                    jobs: 0,
                    execs: 0,
                },
                storage: Default::default(),
            })
            .unwrap(),
        )
    }

    fn root_at(node: Arc<dyn na::Node>, dir: &FsPath, rel: &str) -> Addr {
        Addr {
            node,
            at: Place::Root(na::RootPath {
                root: na::RootId::new("r").unwrap(),
                rel: na::RelPath::new(rel).unwrap(),
            }),
            shown: home_tilde(&dir.join(rel)),
        }
    }

    async fn workspace_of(n: &Arc<steve_node::LocalNode>, rel: &str) -> na::WorkspaceRef {
        let mut c = na::testkit::build::cmd(
            "op_prep",
            na::Prepare {
                resource: "item:i1".into(),
                kind: na::PrepareKind::Existing {
                    dir: na::RootPath {
                        root: na::RootId::new("r").unwrap(),
                        rel: na::RelPath::new(rel).unwrap(),
                    },
                },
            },
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        c.issued_at = na::Timestamp(now);
        c.accept_before = na::Timestamp(now + 60_000);
        n.prepare_workspace(c).await.unwrap();
        let w = na::WorkspaceRef {
            node: na::NodeId::new("local").unwrap(),
            id: na::WorkspaceId::new(na::derived_id("w", "item:i1")).unwrap(),
        };
        for _ in 0..500 {
            if n.workspace(w.clone()).await.is_ok() {
                return w;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the workspace was not prepared")
    }

    fn view(bases: Vec<Addr>, git: Git) -> View {
        View {
            bases,
            local: None,
            git,
        }
    }

    async fn through(o: &Out, v: &View, sub: Option<&str>) -> Value {
        let v = View {
            bases: v.bases.clone(),
            local: None,
            git: v.git.clone(),
        };
        describe(o.clone(), v, sub.map(str::to_string))
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn documents_folders_and_media_read_the_same_through_the_node() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().canonicalize().unwrap();
        let w = dir.join("wt");
        std::fs::create_dir_all(w.join("docs/shots")).unwrap();
        std::fs::write(w.join("docs/说明.md"), "# 标题\n\n正文").unwrap();
        std::fs::write(w.join("docs/shots/a.png"), [0x89, b'P', b'N', b'G', 0, 0]).unwrap();
        std::fs::write(w.join("docs/shots/b.bin"), [1, 0, 2]).unwrap();
        std::fs::write(w.join("docs/shots/.hidden"), "x").unwrap();
        std::fs::write(w.join("docs/报告.docx"), [b'P', b'K', 3, 4, 0]).unwrap();
        std::fs::write(w.join("long.txt"), "中".repeat(TEXT_MAX / 3 + 10)).unwrap();
        let n = local_node(&dir);
        let ws = workspace_of(&n, "wt").await;
        let node: Arc<dyn na::Node> = n.clone();
        let as_root = view(vec![root_at(node.clone(), &dir, "wt")], Git::Elsewhere);
        let mut top = Addr {
            node: node.clone(),
            at: Place::Ws(ws.clone(), String::new()),
            shown: home_tilde(&w),
        };
        let as_ws = view(
            vec![top.clone()],
            Git::Node {
                node: node.clone(),
                workspace: ws.clone(),
                fallback_root: None,
            },
        );
        for v in [&as_root, &as_ws] {
            for (loc, sub) in [
                ("docs/说明.md", None),
                ("docs/shots/", None),
                ("docs/shots", Some("a.png")),
                ("docs/shots", Some("b.bin")),
                ("docs/shots", Some(".hidden")),
                ("docs/shots", Some("../说明.md")),
                ("docs/shots", Some("/etc/hosts")),
                ("docs/shots", Some("nope.png")),
                ("docs/报告.docx", None),
                ("long.txt", None),
                ("nope.md", None),
                ("https://a.example/x", None),
            ] {
                let o = out("document", "x", Some(loc), &w, None);
                let disk = on_disk(&o, sub);
                let got = through(&o, v, sub).await;
                assert_eq!(got, disk, "{loc} {sub:?}");
            }
        }
        assert_eq!(
            through(
                &out("document", "x", Some("docs/说明.md"), &w, None),
                &as_ws,
                None
            )
            .await["text"],
            "# 标题\n\n正文"
        );

        let o = out("file", "x", Some("docs/shots"), &w, None);
        let Ok(Located::Node(a, e)) = locate(&o, &as_ws, Some("a.png")).await else {
            panic!("located")
        };
        assert!(matches!(
            locate_disk(&o, Some("a.png")),
            Ok(super::super::Found::Disk(..))
        ));
        let read = |a: Addr, start, len| {
            let body = stream(a, &e, start, len);
            async move { axum::body::to_bytes(body, usize::MAX).await.unwrap() }
        };
        assert_eq!(
            &read(a.clone(), 0, 6).await[..],
            [0x89, b'P', b'N', b'G', 0, 0]
        );
        assert_eq!(&read(a.clone(), 1, 3).await[..], b"PNG");
        std::fs::write(w.join("docs/shots/a.png"), b"changed!").unwrap();
        let body = stream(a, &e, 0, 6);
        assert!(axum::body::to_bytes(body, usize::MAX).await.is_err());

        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("key"), "s").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), w.join("link")).unwrap();
        let o = out("file", "x", Some("link/key"), &w, None);
        for v in [&as_root, &as_ws] {
            let disk = on_disk(&o, None);
            let got = through(&o, v, None).await;
            assert_eq!(disk["type"], "missing");
            assert_eq!(got, disk);
        }
        top.shown = "x".into();
        assert!(top.join("../wt").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn branches_commits_and_documents_from_git_through_the_node() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().canonicalize().unwrap();
        let r = repo(&dir);
        g(&r, &["config", "core.abbrev", "10"]);
        g(&r, &["checkout", "-q", "-b", "steve/st-1"]);
        std::fs::create_dir_all(r.join("docs")).unwrap();
        std::fs::write(r.join("docs/方案.md"), "# 方案\n").unwrap();
        g(&r, &["add", "."]);
        g(&r, &["commit", "-q", "-m", "加方案"]);
        let hash = g(&r, &["rev-parse", "--short", "HEAD"]);
        g(&r, &["checkout", "-q", "main"]);
        let gone = dir.join("gone-worktree");
        let n = local_node(&dir);
        let ws = workspace_of(&n, "repo").await;
        let node: Arc<dyn na::Node> = n.clone();
        let v = view(
            vec![Addr {
                node: node.clone(),
                at: Place::Ws(ws.clone(), String::new()),
                shown: home_tilde(&r),
            }],
            Git::Node {
                node: node.clone(),
                workspace: ws.clone(),
                fallback_root: None,
            },
        );

        let mut b = out(
            "branch",
            "steve/st-1（已 rebase 到 0.2.19）",
            Some(&gone.to_string_lossy()),
            &gone,
            Some(&r),
        );
        let got = through(&b, &v, None).await;
        assert_eq!(got["type"], "branch", "{got}");
        assert_eq!(got["base"], "main");
        assert_eq!(got["commits"][0]["subject"], "加方案");
        assert_eq!(got["commits"][0]["hash"].as_str().unwrap().len(), 10);
        assert!(got["diff"].as_str().unwrap().contains("+# 方案"));
        assert_eq!(got["worktree"], Value::Null);

        let c = through(
            &out("commit", &format!("{hash} 加方案"), None, &gone, Some(&r)),
            &v,
            None,
        )
        .await;
        assert_eq!(c["type"], "commit", "{c}");
        assert_eq!(c["message"], "加方案");
        assert!(c["stat"].as_str().unwrap().contains("docs/方案.md"));
        assert!(
            c["diff"]
                .as_str()
                .unwrap()
                .contains("diff --git a/docs/方案.md")
        );
        assert_eq!(
            through(
                &out("commit", "1234567 不存在", None, &gone, Some(&r)),
                &v,
                None
            )
            .await["type"],
            "missing"
        );
        assert_eq!(
            through(&out("commit", "无", None, &gone, Some(&r)), &v, None).await["type"],
            "missing"
        );

        b.kind = "document".into();
        b.loc = Some("docs/方案.md".into());
        b.branch = Some("steve/st-1".into());
        let doc = through(&b, &v, None).await;
        assert_eq!(doc["type"], "text", "{doc}");
        assert_eq!(doc["text"], "# 方案");
        assert_eq!(doc["from"], "git steve/st-1");

        b.kind = "branch".into();
        b.title = "steve/st-9".into();
        b.branch = None;
        assert_eq!(through(&b, &v, None).await["type"], "missing");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_workspace_that_is_no_checkout_falls_back_to_the_projects_node_workspace() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().canonicalize().unwrap();
        let r = repo(&dir);
        g(&r, &["checkout", "-q", "-b", "steve/st-1"]);
        std::fs::write(r.join("方案.md"), "# 方案\n").unwrap();
        g(&r, &["add", "."]);
        g(&r, &["commit", "-q", "-m", "加方案"]);
        let hash = g(&r, &["rev-parse", "--short", "HEAD"]);
        g(&r, &["checkout", "-q", "main"]);
        let plain = dir.join("scratch");
        std::fs::create_dir_all(&plain).unwrap();
        let n = local_node(&dir);
        let ws = workspace_of(&n, "scratch").await;
        let node: Arc<dyn na::Node> = n.clone();
        let top = Addr {
            node: node.clone(),
            at: Place::Ws(ws.clone(), String::new()),
            shown: home_tilde(&plain),
        };
        let with_project = view(
            vec![top.clone()],
            Git::Node {
                node: node.clone(),
                workspace: ws.clone(),
                fallback_root: Some(na::RootPath {
                    root: na::RootId::new("r").unwrap(),
                    rel: na::RelPath::new("repo").unwrap(),
                }),
            },
        );
        let mut doc = out("document", "x", Some("方案.md"), &plain, Some(&r));
        doc.branch = Some("steve/st-1".into());
        for (o, expected_type) in [
            (
                out("branch", "steve/st-1", None, &plain, Some(&r)),
                "branch",
            ),
            (
                out("commit", &format!("{hash} 加方案"), None, &plain, Some(&r)),
                "commit",
            ),
            (
                out("commit", "1234567 不存在", None, &plain, Some(&r)),
                "missing",
            ),
            (doc, "text"),
        ] {
            let got = through(&o, &with_project, None).await;
            assert_eq!(got["type"], expected_type, "{got}");
        }
        let far = view(
            vec![top],
            Git::Node {
                node: node.clone(),
                workspace: ws,
                fallback_root: None,
            },
        );
        let o = out("branch", "steve/st-1", None, &plain, Some(&r));
        let shown = describe(o, far, None).await.unwrap();
        assert_eq!(
            shown,
            json!({"type": "missing", "reason": steve_i18n::t!("hub.output.no_repo")})
        );
    }

    #[test]
    fn git_not_finishing_is_said_not_shown_as_a_rewritten_commit() {
        let failed = |code| git_miss(na::Error::new(code, "x"), "gone".into());
        for code in [na::Code::Internal, na::Code::Stale] {
            assert_eq!(
                failed(code).unwrap(),
                Ok(missing(steve_i18n::t!("hub.output.git_failed")))
            );
        }
        assert_eq!(failed(na::Code::Invalid).unwrap(), Err("gone".into()));
        assert_eq!(failed(na::Code::Unavailable).unwrap_err(), offline());
        assert_eq!(
            short(&na::CommitInfo {
                sha: "65c3f544aa".into(),
                abbrev: None,
                subject: String::new(),
                author: String::new(),
                time: na::Timestamp(0),
                body: None,
            }),
            "65c3f54"
        );
    }

    #[tokio::test]
    async fn on_another_device_files_come_from_its_node_and_git_is_not_shown() {
        let n = FakeNode::new("n1");
        n.set_roots(vec![na::RootInfo {
            id: na::RootId::new("work").unwrap(),
            display: "~/work".into(),
            access: na::RootAccess::ReadWrite,
        }]);
        n.put_file("work", "far/docs/a.md", b"# A");
        n.put_file("work", "far/docs/b.png", b"png");
        let node: Arc<dyn na::Node> = n.clone();
        let v = View {
            bases: vec![Addr {
                node,
                at: Place::Root(na::RootPath {
                    root: na::RootId::new("work").unwrap(),
                    rel: na::RelPath::new("far").unwrap(),
                }),
                shown: "work/far".into(),
            }],
            local: None,
            git: Git::Elsewhere,
        };
        let o = |kind: &str, loc: &str| Out {
            kind: kind.into(),
            title: "steve/st-1".into(),
            loc: Some(loc.into()),
            cwd: None,
            project: Some(PathBuf::from("work/far")),
            branch: None,
            roots: vec![],
        };
        let d = |o: Out, sub: Option<&str>| {
            let v = View {
                bases: v.bases.clone(),
                local: None,
                git: Git::Elsewhere,
            };
            describe(o, v, sub.map(str::to_string))
        };
        let text = d(o("document", "docs/a.md"), None).await.unwrap();
        assert_eq!(
            (&text["type"], &text["text"], &text["path"]),
            (&json!("text"), &json!("# A"), &json!("work/far/docs/a.md"))
        );
        let dir = d(o("file", "docs"), None).await.unwrap();
        let names: Vec<&str> = dir["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["a.md", "b.png"]);
        assert_eq!(
            d(o("file", "docs"), Some("b.png")).await.unwrap()["type"],
            "image"
        );
        let abs = d(o("file", "/etc/hosts"), None).await.unwrap();
        assert_eq!(abs["reason"], steve_i18n::t!("hub.output.outside_roots"));
        let mut far = v.bases[0].clone();
        far.at = Place::Root(na::RootPath {
            root: na::RootId::new("elsewhere").unwrap(),
            rel: na::RelPath::new("").unwrap(),
        });
        assert!(matches!(far.stat().await.unwrap(), Seen::Outside));
        let cleaned = d(o("document", "docs/gone.md"), None).await.unwrap();
        assert_eq!(cleaned["type"], "missing");
        for kind in ["branch", "commit"] {
            let v = d(o(kind, "x"), None).await.unwrap();
            assert_eq!(
                v,
                json!({"type": "missing", "reason": "这个事项的 git 记录在另一台设备上，暂时不能在这里查看"})
            );
        }
    }

    #[test]
    fn an_offline_node_fails_the_request_with_device_offline() {
        let e = node_error(na::Error::new(na::Code::Unavailable, "link down"));
        assert_eq!(e, ApiError::Json(503, "设备离线".into()));
        assert_eq!(
            node_error(na::Error::new(na::Code::Internal, "boom")),
            ApiError::internal("boom")
        );
    }

    #[test]
    fn a_location_stays_below_its_place() {
        assert_eq!(
            joined("app", "docs/./a.md"),
            Some(("app/docs/a.md".into(), "docs/a.md".into()))
        );
        assert_eq!(joined("", "a/../b"), Some(("b".into(), "b".into())));
        assert_eq!(joined("app", ""), Some(("app".into(), String::new())));
        assert_eq!(joined("app", "../x"), None);
        assert_eq!(joined("app", "/etc"), None);
    }

    #[test]
    fn parse_unified_diff_extracts_status_counts_and_hunks() {
        let raw = "\
diff --git a/crates/export/src/worker.rs b/crates/export/src/worker.rs
index 1111111..2222222 100644
--- a/crates/export/src/worker.rs
+++ b/crates/export/src/worker.rs
@@ -1,3 +1,4 @@
 fn run() {
-    old();
+    new_one();
+    new_two();
 }
diff --git a/crates/export/tests/new_test.rs b/crates/export/tests/new_test.rs
new file mode 100644
--- /dev/null
+++ b/crates/export/tests/new_test.rs
@@ -0,0 +1,2 @@
+#[test]
+fn works() {}
diff --git a/old.txt b/new.txt
similarity index 100%
rename from old.txt
rename to new.txt
diff --git a/img.png b/img.png
Binary files a/img.png and b/img.png differ
";
        let files = parse_unified_diff(raw);
        assert_eq!(files.len(), 4);
        assert_eq!(files[0].path, "crates/export/src/worker.rs");
        assert_eq!(files[0].status, steve_types::ItemGitFileStatus::Modified);
        assert_eq!((files[0].added, files[0].removed), (2, 1));
        assert!(files[0].patch.starts_with("@@ -1,3 +1,4 @@"));
        assert_eq!(files[1].status, steve_types::ItemGitFileStatus::Added);
        assert_eq!((files[1].added, files[1].removed), (2, 0));
        assert_eq!(files[2].path, "new.txt");
        assert_eq!(files[2].status, steve_types::ItemGitFileStatus::Renamed);
        assert!(files[3].binary);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn item_git_shared_root_never_falls_back_to_default_branch_and_detects_custom_default() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().canonicalize().unwrap();
        let r = dir.join("repo");
        std::fs::create_dir_all(&r).unwrap();
        g(&r, &["init", "-q", "-b", "trunk"]);
        g(&r, &["config", "init.defaultBranch", "trunk"]);
        g(&r, &["config", "user.email", "test@example.com"]);
        g(&r, &["config", "user.name", "Test"]);
        std::fs::write(r.join("README.md"), "# Trunk\n").unwrap();
        g(&r, &["add", "."]);
        g(&r, &["commit", "-q", "-m", "initial trunk commit"]);

        // Create a feature branch off `trunk` with one commit, then switch back to `trunk` and dirty it.
        g(&r, &["checkout", "-q", "-b", "steve/st-custom"]);
        std::fs::write(r.join("feature.rs"), "pub fn ok() -> bool { true }\n").unwrap();
        g(&r, &["add", "."]);
        g(&r, &["commit", "-q", "-m", "add feature"]);
        // Also create an untouched clean branch at `trunk` tip.
        g(&r, &["branch", "steve/st-clean", "trunk"]);
        g(&r, &["checkout", "-q", "trunk"]);
        std::fs::write(r.join("untracked-on-trunk.txt"), "dirty on shared root").unwrap();

        let n = local_node(&dir);
        let ws = workspace_of(&n, "repo").await;
        let node: Arc<dyn na::Node> = n.clone();

        // 1. Shared project root with no preferred branch MUST return `NoBranch` (never `trunk`!).
        let no_branch = query_item_git_in(&node, &ws, None, false, None)
            .await
            .unwrap();
        assert_eq!(no_branch.status, steve_types::ItemGitStatus::NoBranch);
        assert!(no_branch.branch.is_none());
        assert!(!no_branch.dirty);
        assert_eq!(no_branch.dirty_files, 0);

        // 2. Explicit missing branch MUST return `NoBranch` even if fallback were allowed.
        let missing_branch =
            query_item_git_in(&node, &ws, Some("steve/does-not-exist"), true, None)
                .await
                .unwrap();
        assert_eq!(missing_branch.status, steve_types::ItemGitStatus::NoBranch);
        assert!(missing_branch.branch.is_none());

        // 3. Existing item branch diffs against custom default branch `trunk`, and does NOT inherit
        //    dirty files from `trunk` checked out in the shared root.
        let custom = query_item_git_in(&node, &ws, Some("steve/st-custom"), false, None)
            .await
            .unwrap();
        assert_eq!(custom.status, steve_types::ItemGitStatus::Ready);
        assert_eq!(custom.branch.as_deref(), Some("steve/st-custom"));
        assert_eq!(custom.base.as_deref(), Some("trunk"));
        assert_eq!(custom.commits.len(), 1);
        assert_eq!(custom.commits[0].subject, "add feature");
        assert_eq!(custom.files.len(), 1);
        assert_eq!(custom.files[0].path, "feature.rs");
        assert!(!custom.dirty);
        assert_eq!(custom.dirty_files, 0);

        // 4. Clean branch at base tip returns `Ready` with empty `files` and `commits`.
        let clean = query_item_git_in(&node, &ws, Some("steve/st-clean"), false, None)
            .await
            .unwrap();
        assert_eq!(clean.status, steve_types::ItemGitStatus::Ready);
        assert_eq!(clean.branch.as_deref(), Some("steve/st-clean"));
        assert_eq!(clean.base.as_deref(), Some("trunk"));
        assert!(clean.files.is_empty());
        assert!(clean.commits.is_empty());
        assert!(!clean.dirty);
    }
}
