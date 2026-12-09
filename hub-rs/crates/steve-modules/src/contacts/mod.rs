//! Contacts, organizations and teams (slices P1, P2, P3): “我”, contacts,
//! the workspace's own organization, organizations with domains, jobs (`works_at` links), attribute
//! definitions and values with disclosure levels, virtual and org-chart teams ([`teams`]); P3: memories
//! about parties ([`memory`]), people on items, `@` and the guess from names ([`item_people`]), the `@`
//! menu and ⌘K ([`mentions`]), the agents' MCP tools ([`mcp`]) and contact cards for prompts ([`cards`]);
//! ownership (归属与负责人): [`stewards`] and its routes [`stewards_api`].
//!
//! - [`repo`]: the SQL (tables of migration 4, owned by steve-store);
//! - [`service`]: the domain rules, callable from the REST handlers, MCP tools and drafts alike;
//! - [`api`]: the REST handlers; [`routes`] is what the integrator mounts under `/api`.
//!
//! Other modules plug in through [`Ports`]: [`PartyHooks`] (accounts and channel members follow a
//! deleted or merged contact inside the same transaction) and [`HandleSearch`] (account handles in
//! `GET /contacts?q=` and the account counts of `ContactBrief`), [`SpacePort`] (a team's bound group) and
//! [`TeamSync`] (the directory sync behind `POST /teams/sync`).
//!
//! Integration (integrator): `.merge(steve_modules::contacts::routes(ports))` on the `/api` router,
//! behind the layer that inserts [`crate::Caller`].

pub mod api;
pub mod cards;
pub mod changes;
pub mod item_people;
pub mod mcp;
pub mod memory;
pub mod mentions;
pub mod merge;
pub mod ownership_mcp;
pub mod people_repo;
pub mod profile;
pub mod repo;
pub mod service;
pub mod stewards;
pub mod stewards_api;
pub mod sync;
pub mod teams;

use std::sync::Arc;

use serde_json::Value;
use steve_store::W;

use crate::ApiResult;

pub use api::routes;
pub use cards::{CardAttr, CardMem, CardMemSource, ContactCard, contact_cards, item_contact_cards};
pub use item_people::{
    Mention, TimelineEntry, TimelineSource, check_mentions, infer_item_people, link_mentions,
    mention_note,
};
pub use teams::{Seen, SeenMessage, SeenSpace, SpacePort, TeamSync};

/// Distinguishes background enrichment merges from explicit human-confirmed or
/// OAuth-verified merges so settings/config SSE subscribers stay quiet during sync
/// and only confirmed merges may reattribute memories into `me.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeOrigin {
    /// Automatic data-plane enrichment (`merge_tx`, e.g. `accounts::enrich`).
    Background,
    /// Explicit manual merge, approved `party_merge` decision, or `reclaim_self_keys` (`merge_tx_confirmed`).
    Confirmed,
}

/// Typed transaction context delivered to [`PartyHooks::on_merge`].
#[derive(Debug, Clone, Copy)]
pub struct MergeContext<'a> {
    pub ws: &'a str,
    pub merge_id: &'a str,
    pub from: &'a str,
    pub into: &'a str,
    pub actor: &'a str,
    /// Whether invoked via background enrichment (`merge_tx`) or an explicit human-confirmed /
    /// OAuth-proven flow (`merge_tx_confirmed`).
    pub origin: MergeOrigin,
    pub now: i64,
}

/// Typed transaction context delivered to [`PartyHooks::on_split`].
#[derive(Debug, Clone, Copy)]
pub struct SplitContext<'a> {
    pub ws: &'a str,
    pub merge_id: &'a str,
    pub from: &'a str,
    pub into: &'a str,
    pub actor: &'a str,
    pub now: i64,
}

/// Callbacks into other modules when a contact goes away or is merged. Every method runs
/// inside the contacts transaction; an error rolls the whole operation back.
pub trait PartyHooks: Send + Sync {
    /// The key under which [`PartyHooks::on_merge`]'s result is kept in `merges.moved.hooks`.
    fn name(&self) -> &str;

    /// A contact was deleted (the accounts module deletes its accounts).
    fn on_delete(&self, tx: &mut W<'_>, ws: &str, party_id: &str) -> ApiResult<()> {
        let _ = (tx, ws, party_id);
        Ok(())
    }

    /// `ctx.from` is being merged into `ctx.into`; returns what was moved, for the split.
    fn on_merge(&self, tx: &mut W<'_>, ctx: &MergeContext<'_>) -> ApiResult<Value> {
        let _ = (tx, ctx);
        Ok(Value::Null)
    }

    /// A merge is being split; `moved` is what [`PartyHooks::on_merge`] returned.
    fn on_split(&self, tx: &mut W<'_>, ctx: &SplitContext<'_>, moved: &Value) -> ApiResult<()> {
        let _ = (tx, ctx, moved);
        Ok(())
    }
}

/// Account handles, provided by the accounts module. Without it, `q` matches only
/// names, aliases, organizations and titles, and `accounts` counts are 0.
pub trait HandleSearch: Send + Sync {
    /// Party ids of `ws` owning an account whose handle contains `q` (case-insensitive).
    fn parties(&self, c: &mut steve_store::R<'_>, ws: &str, q: &str) -> ApiResult<Vec<String>>;

    /// Number of accounts of a party.
    fn count(&self, c: &mut steve_store::R<'_>, ws: &str, party_id: &str) -> ApiResult<i64>;

    /// The account handles of a party as agents may see them (`sarah@acme.com`, `飞书 Sarah`), for
    /// `steve_contacts_find`. Default: none.
    fn handles(
        &self,
        c: &mut steve_store::R<'_>,
        ws: &str,
        party_id: &str,
    ) -> ApiResult<Vec<String>> {
        let _ = (c, ws, party_id);
        Ok(Vec::new())
    }
}

/// What other modules plug into the contacts module. Built once at startup by the integrator.
#[derive(Clone, Default)]
pub struct Ports {
    pub hooks: Vec<Arc<dyn PartyHooks>>,
    pub handles: Option<Arc<dyn HandleSearch>>,
    /// The channels module's spaces; without it a team's `space_id` can only be `null`.
    pub spaces: Option<Arc<dyn SpacePort>>,
    /// The directory sync (slice P6); without it `POST /teams/sync` answers `400`.
    pub sync: Option<Arc<dyn TeamSync>>,
    /// What other modules add to `GET /parties/:id/timeline` (messages, mail, meetings, events).
    pub timelines: Vec<Arc<dyn TimelineSource>>,
}
