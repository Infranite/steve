//! The shared base every new Hub module builds on (slice B0):
//!
//! - [`ApiError`] and the extractors ([`Caller`], [`Body`], [`Check`]): the error-code conventions;
//! - [`Modules`]: the state module routers run on (store, model gateway, registries);
//! - [`changes`]: persisted conversational-config drafts as operation lists, apply/undo in one
//!   transaction, `409` when the target moved, 24-hour undo;
//! - [`decisions`]: dispatch of `POST /api/decisions/:id` to the module that opened the decision, and the
//!   `confirm` kind;
//! - [`own`]: the `own_<x>(ws, me, id)` check;
//! - [`sse`]: which subscribers get a module event;
//! - B1, the seams between modules and steve-core: [`gateway`] (model calls),
//!   [`hooks`] (item lifecycle), [`context`] (extra prompt context), [`panels`] (item sidebar panels),
//!   [`outbound`] (disclosure check), [`clock`]; decision handlers are in [`decisions`];
//! - [`zone`]: whose clock a local date or time is read on (a person's, else the workspace's);
//! - [`net`]: the `STEVE_FORBID_REAL_HOSTS=1` guard every outbound client calls before connecting.
//!
//! The SQL lives in `steve_store::base` (tables of migration 4). Integration (steve-hub / steve-core,
//! done by the integrator):
//! 1. build a [`Registry`], let every module register its targets, operations and decision handlers,
//!    then `Modules::new(store, gateway, registry)`;
//! 2. on `/api`, after `require_user`: insert `Caller { ws, me }` into the request extensions and
//!    `.merge(module_routes)`;
//! 3. `POST /api/config/draft`: kinds in `registry.target_kinds()` go to [`changes::draft`];
//!    `POST /api/config/:id/apply|undo|drop` run through [`changes::apply`] / [`changes::undo`] /
//!    [`changes::drop_draft`] over SQLite `changesets`; `pickTarget` appends [`changes::candidates`];
//! 4. Decision commands select the registered subject handler through the settlement service;
//! 5. `/api/stream`: filter typed envelopes using `Scoped::scope()`;
//! 6. `undoDecision`: call [`Registry::before_undo`] in its transaction first;
//! 7. the B1 call points: `registry.hooks()` in createItem / accept / finish / drop,
//!    `registry.contexts()` in `startSession` and `answer`, [`panels::panels`] / [`panels::action`]
//!    behind `GET /api/items/:id/panels` and `POST /api/items/:id/panels/:panel/actions/:action`.

steve_i18n::init!();

pub mod accounts;
pub mod attention;
pub mod caps;
pub mod card_author;
pub mod changes;
pub mod clock;
pub mod contacts;
pub mod context;
pub mod decisions;
mod error;
mod extract;
pub mod gateway;
pub mod hooks;
pub mod item_sources;
pub mod net;
pub mod outbound;
pub mod panels;
pub mod proposals;
pub mod shown;
pub mod testkit;
pub mod vault;
pub mod zone;

use std::collections::BTreeMap;
use std::sync::Arc;

use steve_store::Store;
use steve_store::base::Viewer;
use steve_store::base::Visibility;
use steve_store::base::mems::Mem;

pub use clock::{Clock, FakeClock, SystemClock};
pub use error::{ApiError, ApiResult};
pub use extract::{Body, Caller, Check, parse};
pub use gateway::{Gateway, GatewayOut, Tier};

/// Everything registered by the modules at startup. Immutable once [`Modules`] is built, so lookups
/// need no lock. Registering a key twice is a programming error and panics at startup.
#[derive(Default)]
pub struct Registry {
    targets: BTreeMap<String, Box<dyn changes::DraftTarget>>,
    ops: BTreeMap<String, Box<dyn changes::ChangeOp>>,
    handlers: BTreeMap<String, Box<dyn decisions::DecisionHandler>>,
    hooks: hooks::ItemHookList,
    contexts: context::PromptContexts,
    panels: Vec<Box<dyn panels::ItemPanel>>,
    outbound: Option<Box<dyn outbound::OutboundCheck>>,
    digests: Vec<Box<dyn DigestNotes>>,
    bot_deleted: Vec<Box<dyn BotDeleted>>,
    file_memory_ops: Option<Box<dyn FileMemoryOps>>,
    item_sources: Vec<Box<dyn item_sources::ItemSourceProvider>>,
    proposal_syncs: Vec<Arc<dyn proposals::ProposalExternalSync>>,
}

/// Port registered by `steve-knowledge` for file-backed `me_*` memory operations (reading prose
/// from disk when FTS chunks are absent, atomic text/metadata edits with FTS sync, and atomic disk
/// deletion with anchor archival and tombstones). Keeps `steve-modules` decoupled from
/// `steve-knowledge`.
pub trait FileMemoryOps: Send + Sync {
    fn read_entry_text(
        &self,
        r: &mut steve_store::R<'_>,
        entry: &steve_store::knowledge::MemoryEntryRow,
    ) -> ApiResult<Option<String>>;

    #[allow(clippy::too_many_arguments)]
    fn patch_entry(
        &self,
        tx: &mut steve_store::W<'_>,
        viewer: &Viewer,
        actor: &str,
        entry: &steve_store::knowledge::MemoryEntryRow,
        text: Option<&str>,
        level: Option<steve_store::base::Level>,
        status: Option<steve_store::knowledge::EntryStatus>,
        visibility: Option<&Visibility>,
        pinned: Option<bool>,
        now: i64,
    ) -> ApiResult<(steve_store::knowledge::MemoryEntryRow, String)>;

    fn delete_entry(
        &self,
        tx: &mut steve_store::W<'_>,
        viewer: &Viewer,
        actor: &str,
        entry: &steve_store::knowledge::MemoryEntryRow,
        now: i64,
    ) -> ApiResult<()>;
}

/// A module that keeps references to Bots (channel personas, flow `bot` nodes): steve-core calls
/// it after `deleteBot`, once per workspace the Bot served, with the heir it used there, all
/// modules in one transaction.
pub trait BotDeleted: Send + Sync {
    fn on_bot_deleted(
        &self,
        tx: &mut steve_store::W<'_>,
        ws: &str,
        bot: &str,
        heir: &str,
        now: i64,
    ) -> ApiResult<()>;
}

/// Notes a module collected for the next report (`/汇报`; steve-flow's `digest` action). `take`
/// marks them as reported.
pub trait DigestNotes: Send + Sync {
    fn take(&self, ws: &str) -> Vec<String>;
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// `changes::register(kind, Box<dyn DraftTarget>)`: a `target.kind` of `POST /api/config/draft`.
    pub fn target(&mut self, kind: &str, t: Box<dyn changes::DraftTarget>) -> &mut Self {
        assert!(
            self.targets.insert(kind.into(), t).is_none(),
            "draft target {kind} registered twice"
        );
        self
    }

    /// `changes::register_op(op, Box<dyn ChangeOp>)`: an operation name like `party.patch`.
    pub fn op(&mut self, name: &str, op: Box<dyn changes::ChangeOp>) -> &mut Self {
        assert!(
            self.ops.insert(name.into(), op).is_none(),
            "change op {name} registered twice"
        );
        self
    }

    /// `decisions::register(subject_type, Box<dyn DecisionHandler>)`.
    pub fn decision(
        &mut self,
        subject_type: &str,
        h: Box<dyn decisions::DecisionHandler>,
    ) -> &mut Self {
        assert!(
            self.handlers.insert(subject_type.into(), h).is_none(),
            "decision handler {subject_type} registered twice"
        );
        self
    }

    /// The draft target kinds the modules handle (the rest stay with steve-core's changes.rs).
    pub fn target_kinds(&self) -> Vec<&str> {
        self.targets.keys().map(String::as_str).collect()
    }

    pub fn handles_decision(&self, subject_type: &str) -> bool {
        self.handlers.contains_key(subject_type)
    }

    pub fn decision_subjects(&self) -> Vec<&str> {
        self.handlers.keys().map(String::as_str).collect()
    }

    /// `undoDecision` calls this in its transaction before reopening `d`: the handler of its
    /// `subject_type` may undo its side or refuse (`Err` → the undo is rolled back). No handler = Ok.
    pub fn before_undo(
        &self,
        w: &mut steve_store::W<'_>,
        d: &steve_store::Decision,
    ) -> ApiResult<()> {
        match self.handlers.get(&d.subject_type) {
            Some(h) => h.before_undo(w, d),
            None => Ok(()),
        }
    }

    /// Item lifecycle hooks, called in registration order.
    pub fn item_hooks(&mut self, h: Box<dyn hooks::ItemHooks>) -> &mut Self {
        self.hooks.push(h);
        self
    }

    /// A provider of extra prompt context.
    pub fn prompt_context(&mut self, p: Box<dyn context::PromptContext>) -> &mut Self {
        self.contexts.push(p);
        self
    }

    /// A provider of item panels; its id must be unique.
    pub fn item_panel(&mut self, p: Box<dyn panels::ItemPanel>) -> &mut Self {
        assert!(
            self.panels.iter().all(|x| x.id() != p.id()),
            "item panel {} registered twice",
            p.id()
        );
        self.panels.push(p);
        self
    }

    /// The disclosure check (one, from steve-channels).
    pub fn outbound_check(&mut self, c: Box<dyn outbound::OutboundCheck>) -> &mut Self {
        assert!(self.outbound.is_none(), "outbound check registered twice");
        self.outbound = Some(c);
        self
    }

    /// File-backed memory operations (one, from steve-knowledge).
    pub fn file_memory_ops(&mut self, ops: Box<dyn FileMemoryOps>) -> &mut Self {
        assert!(
            self.file_memory_ops.is_none(),
            "file memory ops registered twice"
        );
        self.file_memory_ops = Some(ops);
        self
    }

    pub fn get_file_memory_ops(&self) -> Option<&dyn FileMemoryOps> {
        self.file_memory_ops.as_deref()
    }

    /// A module's reaction to a deleted Bot.
    pub fn bot_deleted(&mut self, h: Box<dyn BotDeleted>) -> &mut Self {
        self.bot_deleted.push(h);
        self
    }

    /// Runs every [`BotDeleted`] for one workspace in `tx`.
    pub fn on_bot_deleted(
        &self,
        tx: &mut steve_store::W<'_>,
        ws: &str,
        bot: &str,
        heir: &str,
        now: i64,
    ) -> ApiResult<()> {
        for h in &self.bot_deleted {
            h.on_bot_deleted(tx, ws, bot, heir, now)?;
        }
        Ok(())
    }

    /// A source of report notes.
    pub fn digest_notes(&mut self, d: Box<dyn DigestNotes>) -> &mut Self {
        self.digests.push(d);
        self
    }

    /// Takes every module's notes for `ws`, in registration order.
    pub fn take_digest(&self, ws: &str) -> Vec<String> {
        self.digests.iter().flat_map(|d| d.take(ws)).collect()
    }

    pub fn hooks(&self) -> &hooks::ItemHookList {
        &self.hooks
    }

    pub fn contexts(&self) -> &context::PromptContexts {
        &self.contexts
    }

    /// Registers a source-owned [`item_sources::ItemSourceProvider`]; panics on duplicate id.
    pub fn item_source(&mut self, p: Box<dyn item_sources::ItemSourceProvider>) -> &mut Self {
        assert!(
            self.item_sources.iter().all(|x| x.id() != p.id()),
            "item source provider {} registered twice",
            p.id()
        );
        self.item_sources.push(p);
        self
    }

    /// Returns the registered provider that owns `source`, if any.
    pub fn item_source_for(
        &self,
        source: &steve_types::SourceRef,
    ) -> Option<&dyn item_sources::ItemSourceProvider> {
        self.item_sources
            .iter()
            .find(|provider| provider.supports(source))
            .map(Box::as_ref)
    }

    /// Returns the registered provider with exact id `id`, if any.
    pub fn item_source_by_id(&self, id: &str) -> Option<&dyn item_sources::ItemSourceProvider> {
        self.item_sources
            .iter()
            .find(|provider| provider.id() == id)
            .map(Box::as_ref)
    }

    /// Returns all declared [`steve_types::AttentionSpec`] entries in deterministic order.
    pub fn attention_specs(&self) -> Vec<steve_types::AttentionSpec> {
        let mut specs: Vec<_> = self
            .item_sources
            .iter()
            .filter_map(|provider| provider.attention_spec())
            .collect();
        specs.sort_by(|a, b| a.source_id.cmp(&b.source_id));
        specs
    }

    /// Registers an optional external sync adapter for the Proposal Pool.
    pub fn proposal_sync(&mut self, sync: Arc<dyn proposals::ProposalExternalSync>) -> &mut Self {
        self.proposal_syncs.push(sync);
        self
    }

    /// Optional external sync adapters registered at startup.
    pub fn proposal_syncs(&self) -> &[Arc<dyn proposals::ProposalExternalSync>] {
        &self.proposal_syncs
    }
}

/// Shared state of the module routers. Cheap to clone.
#[derive(Clone)]
pub struct Modules(Arc<Inner>);

pub struct Inner {
    pub store: Store,
    pub gateway: Arc<dyn Gateway>,
    pub registry: Registry,
    pub clock: Arc<dyn Clock>,
}

impl std::ops::Deref for Modules {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl Modules {
    pub fn new(store: Store, gateway: Arc<dyn Gateway>, registry: Registry) -> Self {
        Self::with_clock(store, gateway, registry, Arc::new(SystemClock))
    }

    /// Like [`Modules::new`] with a given clock (tests: [`FakeClock`]).
    pub fn with_clock(
        store: Store,
        gateway: Arc<dyn Gateway>,
        registry: Registry,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self(Arc::new(Inner {
            store,
            gateway,
            registry,
            clock,
        }))
    }

    /// Runs synchronous store work off the async runtime (the store is synchronous by design).
    pub async fn blocking<R: Send + 'static>(
        &self,
        f: impl FnOnce(&Modules) -> ApiResult<R> + Send + 'static,
    ) -> ApiResult<R> {
        let m = self.clone();
        tokio::task::spawn_blocking(steve_i18n::carry(move || f(&m)))
            .await
            .map_err(|e| ApiError::Internal(format!("task failed: {e}")))?
    }

    /// Single-user read visibility needs no team/space providers or database reads.
    /// The caller's identity and workspace still govern identity-specific operations.
    pub fn viewer(&self, c: &Caller) -> ApiResult<Viewer> {
        Ok(Viewer::bare(&c.ws, &c.me))
    }
}

/// An object the ownership check applies to.
pub trait Owned {
    fn workspace_id(&self) -> &str;
    /// `None` for objects without a visibility (visible to the whole workspace).
    fn visibility(&self) -> Option<&Visibility>;
    fn created_by(&self) -> &str;
}

impl Owned for Mem {
    fn workspace_id(&self) -> &str {
        &self.workspace_id
    }
    fn visibility(&self) -> Option<&Visibility> {
        Some(&self.visibility)
    }
    fn created_by(&self) -> &str {
        &self.created_by
    }
}

/// `own_<x>(ws, me, id)`: exists, in the viewer's workspace, visible to them; otherwise
/// `404 没有这个<noun>`. Also for objects referenced from a request body (with their own noun).
pub fn own<T: Owned>(x: Option<T>, viewer: &Viewer, noun: &str) -> ApiResult<T> {
    match x {
        Some(x)
            if x.workspace_id() == viewer.ws
                && x.visibility()
                    .is_none_or(|v| viewer.sees(v, x.created_by())) =>
        {
            Ok(x)
        }
        _ => Err(ApiError::not_found(noun)),
    }
}
