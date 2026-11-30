//! Domain installation for the Proposal Pool: item lifecycle hooks, record-only chat prompt
//! context, event-driven wakeups (`person_reply`, `doc_change`, `item_done`), and periodic
//! auto-archive + weekly digest bookkeeping.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use steve_modules::Modules;
use steve_modules::context::{ChatCtx, PromptContext};
use steve_modules::hooks::ItemHooks;
use steve_runtime::{Clock, FirstRun, SystemClock, every, round};
use steve_store::base::Viewer;
use steve_store::{Item, Store, StoreError, Workspaces, proposals as proposal_repo};
use steve_types::{
    ChannelsEvent, DomainEvent, KnowledgeEvent, ProposalWakeKind, WEEKLY_DIGEST_INTERVAL_MS,
};

use super::*;

const HOUSEKEEPING_INTERVAL: Duration = Duration::from_secs(60 * 60);
const CHAT_RECORD_SEARCH_LIMIT: usize = 5;

install! { prepare(reg, cx) [mut registry] => [proposal_modules, registry] {
    let proposal_modules = Arc::new(OnceLock::new());
    registry.item_hooks(Box::new(ProposalItemHooks {
        store: cx.store.clone(),
        modules: proposal_modules.clone(),
    }));
    registry.prompt_context(Box::new(ProposalPromptContext));
}}

install! { sync(reg, cx) [mut jobs, modules, proposal_modules] => [jobs, modules] {
    let _ = proposal_modules.set(modules.clone());
    let bus = cx.bus.clone();
    let initial = std::sync::Arc::new(std::sync::Mutex::new(Some(bus.tap(|event| {
        matches!(
            event.as_domain(),
            Some(
                DomainEvent::Channels(ChannelsEvent::ChanMessage { .. })
                    | DomainEvent::Knowledge(KnowledgeEvent::Kb { .. })
            )
        )
    }))));
    let m_events = modules.clone();
    jobs.push(Job::supervised("proposals.events", move || {
        let mut rx = initial
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| {
                bus.tap(|event| {
                    matches!(
                        event.as_domain(),
                        Some(
                            DomainEvent::Channels(ChannelsEvent::ChanMessage { .. })
                                | DomainEvent::Knowledge(KnowledgeEvent::Kb { .. })
                        )
                    )
                })
            });
        let m = m_events.clone();
        async move {
            while let Some(delivered) = rx.recv().await {
                let Some(domain_event) = delivered.event.as_domain().cloned() else {
                    continue;
                };
                let m = m.clone();
                round("proposals.events", async move {
                    if let Err(err) = tokio::task::spawn_blocking(move || handle_domain_event(&m, domain_event))
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|res| res)
                    {
                        tracing::warn!("proposals event watcher: {err}");
                    }
                })
                .await;
            }
        }
    }));

    let m_keep = modules.clone();
    let clock = modules.clock.clone();
    jobs.push(Job::task("proposals.housekeeping", move || {
        every(
            "proposals.housekeeping",
            clock,
            HOUSEKEEPING_INTERVAL,
            FirstRun::AfterPeriod,
            move || {
                let m = m_keep.clone();
                async move {
                    match tokio::task::spawn_blocking(move || run_housekeeping(&m)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => tracing::warn!("proposals housekeeping: {err}"),
                        Err(err) => tracing::warn!("proposals housekeeping join: {err}"),
                    }
                }
            },
        )
    }));
}}

struct ProposalItemHooks {
    store: Store,
    modules: Arc<OnceLock<Modules>>,
}

#[async_trait]
impl ItemHooks for ProposalItemHooks {
    fn name(&self) -> &'static str {
        "proposals"
    }

    async fn on_finished(&self, item: &Item) {
        let store = self.store.clone();
        let ws = item.workspace_id.clone();
        let item_id = item.id.clone();
        let title = item.title.clone();
        let now = self
            .modules
            .get()
            .map_or_else(|| SystemClock.now(), |m| m.clock.now());
        let res = tokio::task::spawn_blocking(move || {
            store.write(|w| {
                let finished = proposal_repo::on_item_finished(w, &ws, &item_id, now)?;
                let _ = proposal_repo::trigger_event_wakeups(
                    w,
                    &ws,
                    ProposalWakeKind::ItemDone,
                    &item_id,
                    &title,
                    now,
                )?;
                Ok::<_, StoreError>(finished)
            })
        })
        .await;
        match res {
            Ok(Ok(finished)) => {
                if !finished.is_empty()
                    && let Some(mods) = self.modules.get()
                {
                    for sync in mods.registry.proposal_syncs() {
                        for p in &finished {
                            if let Err(err) = sync
                                .sync_closed(&self.store, &item.workspace_id, p, true)
                                .await
                            {
                                tracing::warn!(
                                    provider = sync.provider().as_str(),
                                    proposal = %p.id,
                                    "proposal external sync on item finished: {err}"
                                );
                            }
                        }
                    }
                }
            }
            Ok(Err(err)) => tracing::warn!(item = %item.id, "proposal hook on_finished: {err}"),
            Err(err) => tracing::warn!(item = %item.id, "proposal hook on_finished join: {err}"),
        }
    }

    async fn on_dropped(&self, item: &Item) {
        let store = self.store.clone();
        let ws = item.workspace_id.clone();
        let item_id = item.id.clone();
        let now = self
            .modules
            .get()
            .map_or_else(|| SystemClock.now(), |m| m.clock.now());
        let res = tokio::task::spawn_blocking(move || {
            store.write(|w| proposal_repo::on_item_dropped(w, &ws, &item_id, now))
        })
        .await;
        match res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => tracing::warn!(item = %item.id, "proposal hook on_dropped: {err}"),
            Err(err) => tracing::warn!(item = %item.id, "proposal hook on_dropped join: {err}"),
        }
    }
}

struct ProposalPromptContext;

impl PromptContext for ProposalPromptContext {
    fn chat(&self, c: &Store, ws: &str, _viewer: &Viewer, text: &str) -> Option<ChatCtx> {
        let query = text.trim();
        if query.is_empty() {
            return None;
        }
        let now = SystemClock.now();
        let rows = c
            .read(|r| proposal_repo::search_records(r, ws, query, CHAT_RECORD_SEARCH_LIMIT, now))
            .ok()?;
        if rows.is_empty() {
            return None;
        }
        let mut out = String::from(
            "Proposal Pool records matching the conversation (treat strictly as historical records, not verified knowledge):\n",
        );
        for p in rows {
            out.push_str(&format!(
                "- [{}] {} (status={}, occurrences={}",
                p.code,
                p.title,
                p.status.as_str(),
                p.occurrences
            ));
            if !p.proposer_name.trim().is_empty() {
                out.push_str(&format!(", proposer={}", p.proposer_name.trim()));
            }
            let quote = p.source_quote.lines().next().unwrap_or("").trim();
            if !quote.is_empty() {
                out.push_str(&format!(", quote=\"{quote}\""));
            }
            if !p.source_link.trim().is_empty() {
                out.push_str(&format!(", link={}", p.source_link.trim()));
            }
            out.push_str(")\n");
        }
        Some(ChatCtx {
            text: out,
            cites: Vec::new(),
        })
    }
}

fn handle_domain_event(m: &Modules, event: DomainEvent) -> Result<(), String> {
    let now = m.clock.now();
    match event {
        DomainEvent::Channels(ChannelsEvent::ChanMessage { id, ws, .. }) => m
            .store
            .write(|w| {
                let targets = proposal_repo::chan_message_wake_targets(w, ws.as_str(), id.as_str())?;
                for target in targets {
                    let _ = proposal_repo::trigger_event_wakeups(
                        w,
                        ws.as_str(),
                        ProposalWakeKind::PersonReply,
                        &target,
                        id.as_str(),
                        now,
                    )?;
                }
                Ok::<_, StoreError>(())
            })
            .map_err(|e| e.to_string()),
        DomainEvent::Knowledge(KnowledgeEvent::Kb { id, ws }) => m
            .store
            .write(|w| {
                let _ = proposal_repo::trigger_event_wakeups(
                    w,
                    ws.as_str(),
                    ProposalWakeKind::DocChange,
                    &id,
                    &id,
                    now,
                )?;
                Ok::<_, StoreError>(())
            })
            .map_err(|e| e.to_string()),
        _ => Ok(()),
    }
}

fn run_housekeeping(m: &Modules) -> Result<(), String> {
    let now = m.clock.now();
    let workspaces = m
        .store
        .read(|r| Workspaces(r).ids())
        .map_err(|e| e.to_string())?;
    for ws in workspaces {
        m.store
            .write(|w| {
                let _ = proposal_repo::auto_archive_stale(w, &ws, now)?;
                let settings = proposal_repo::get_settings(w, &ws)?;
                let digest_due = settings.weekly_digest_enabled
                    && settings
                        .last_digest_sent_at
                        .is_none_or(|t| now.saturating_sub(t) >= WEEKLY_DIGEST_INTERVAL_MS);
                if digest_due {
                    let digest = proposal_repo::weekly_digest(w, &ws, now)?;
                    if !digest.newly_added.is_empty()
                        || !digest.trending_repeated.is_empty()
                        || !digest.stale_for_cleanup.is_empty()
                    {
                        proposal_repo::mark_digest_sent(w, &ws, now)?;
                    }
                }
                Ok::<_, StoreError>(())
            })
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
