//! Queue-driven starts reuse the ordinary schedule engine and item/ACP execution path. No model
//! gateway, process, file or backend-specific call belongs here.
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use steve_digest::{bot, queue};
use steve_flow::{FlowCx, policy::OverlapPolicy, runs, schedules};
use steve_modules::{ApiError, ApiResult, Body, Caller, Modules};
use steve_store::bot_dispatch::{Scope, default_team, scope_for};
use steve_store::digest::batches_on;
use steve_store::notify::{NoticeCause, NoticeClass, post_in};
use steve_store::outbox::{ConsumeError, Consumer, Event, Since};
use steve_store::{Store, auto_outputs};
use steve_types::AutoOutputSeverity;

pub fn routes(flow: Arc<FlowCx>, core: Option<steve_core::Core>) -> Router<Modules> {
    Router::new()
        .route("/digest/bot", get(read).put(bind))
        .layer(Extension(flow))
        .layer(Extension(core))
}
fn owner(m: &Modules, who: &Caller) -> ApiResult<()> {
    if m.store.read(|r| r.members().owner(&who.ws))?.as_deref() != Some(who.me.as_str()) {
        return Err(ApiError::Forbidden(
            "Only the digest data owner can configure its Bot".into(),
        ));
    }
    Ok(())
}
fn compute_digest_state(
    r: &mut impl steve_store::Read,
    ws: &str,
    owner: Option<&str>,
    schedule_id: Option<&str>,
) -> ApiResult<steve_types::DigestState> {
    let Some(id) = schedule_id else {
        return Ok(steve_types::DigestState::Unbound);
    };
    let Some(s) = schedules::get(r, ws, id)? else {
        return Ok(steve_types::DigestState::Unbound);
    };
    if !s.enabled {
        return Ok(steve_types::DigestState::Paused {
            reason: steve_i18n::t!("hub.digest_bot.paused_disabled"),
        });
    }
    if !matches!(
        s.spec.mode,
        schedules::Mode::Item | schedules::Mode::ItemAuto
    ) || s.spec.requester.is_none()
        || s.spec.requester.as_deref() != owner
        || s.spec.overlap != OverlapPolicy::Skip
    {
        return Ok(steve_types::DigestState::Paused {
            reason: steve_i18n::t!("hub.digest_bot.paused_config"),
        });
    }
    if let Err(e) = schedules::check_refs(r, ws, &s.spec) {
        return Ok(steve_types::DigestState::Paused {
            reason: e.to_string(),
        });
    }
    if let Some(revision) = steve_flow::scheduler::startup_revision(r, ws, id)? {
        match runs::startup_check(r, ws, id, BOT_SOURCE, &revision)? {
            runs::StartupCheck::State(Some(state)) if state.state == runs::StartupStatus::Dead => {
                return Ok(steve_types::DigestState::Paused {
                    reason: steve_i18n::t!("hub.digest_bot.paused_startup_failed"),
                });
            }
            runs::StartupCheck::Invalid(diagnostic) => {
                return Ok(steve_types::DigestState::Paused {
                    reason: diagnostic.message,
                });
            }
            runs::StartupCheck::State(_) => {}
        }
    }
    Ok(steve_types::DigestState::Running)
}

async fn read(State(m): State<Modules>, who: Caller) -> ApiResult<Json<Value>> {
    m.blocking(move |m| {
        owner(m, &who)?;
        let (id, mut diagnostics, digest_state) = m.store.read::<_, ApiError>(|r| {
            let id = r.digest_packets().schedule(&who.ws)?;
            let owner_id = r.members().owner(&who.ws)?;
            let mut diagnostics: Vec<Value> = match &id {
                Some(id) => runs::startup_diagnostic(r, &who.ws, id, BOT_SOURCE)?
                    .map(|d| json!(d))
                    .into_iter()
                    .collect(),
                None => Vec::new(),
            };
            if let Some(id) = &id
                && let Some(s) = schedules::get(r, &who.ws, id)?
            {
                let team = default_team(r, &who.ws)?;
                if scope_for(r, &who.ws, team.as_ref(), &s.spec.bot)? == Scope::OutsideTeam {
                    diagnostics.push(json!({
                        "code": "bot_outside_team",
                        "message": steve_i18n::t!("hub.digest.bot_outside_team"),
                    }));
                }
            }
            let digest_state =
                compute_digest_state(r, &who.ws, owner_id.as_deref(), id.as_deref())?;
            Ok((id, diagnostics, digest_state))
        })?;
        Ok(Json(json!({
            "schedule_id": id,
            "digest_state": digest_state,
            "template": bot::template(),
            "diagnostics": diagnostics,
        })))
    })
    .await
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bind {
    schedule_id: Option<String>,
}
async fn bind(
    State(m): State<Modules>,
    Extension(flow): Extension<Arc<FlowCx>>,
    Extension(core): Extension<Option<steve_core::Core>>,
    who: Caller,
    Body(b): Body<Bind>,
) -> ApiResult<Json<Value>> {
    m.blocking(move |m| {
        owner(m, &who)?;
        let now = m.clock.now();
        let stale_parents = m.store.write(|w| {
            let previous = w.digest_packets().schedule(&who.ws)?;
            if let Some(id) = &b.schedule_id {
                let s = schedules::own(w, &who.ws, id)?;
                schedules::check_refs(w, &who.ws, &s.spec)?;
                if !matches!(s.spec.mode, schedules::Mode::Item | schedules::Mode::ItemAuto)
                    || s.spec.requester.as_deref() != Some(who.me.as_str()) || s.spec.overlap != OverlapPolicy::Skip {
                    return Err(ApiError::rule("Bind an item-mode schedule with requester set to your user id and overlap=skip"));
                }
                let team = default_team(w, &who.ws)?;
                if scope_for(w, &who.ws, team.as_ref(), &s.spec.bot)? == Scope::OutsideTeam {
                    metrics::counter!(
                        "steve_digest_bind_rejected_total",
                        "reason" => "outside_team",
                    )
                    .increment(1);
                    return Err(ApiError::rule(steve_i18n::t!("hub.digest.bot_outside_team")));
                }
            }
            w.digest_packets().bind_schedule(&who.ws, b.schedule_id.as_deref(), now)?;
            let mut stale = Vec::new();
            if let Some(prev) = previous.as_deref()
                && previous.as_deref() != b.schedule_id.as_deref()
            {
                schedules::set_time_trigger_enabled(w, &who.ws, prev, true, now)?;
                for parent in batches_on(w).active_parents_for_flow(&who.ws, prev)? {
                    if !batches_on(w).has_open_batches(&who.ws, &parent.parent_item_id)? {
                        stale.push(parent.parent_item_id);
                    }
                }
            }
            if let Some(id) = b.schedule_id.as_deref() {
                // Queue-driven starts via `digest.bot` replace blind wall-clock cron polling.
                schedules::set_time_trigger_enabled(w, &who.ws, id, false, now)?;
            }
            Ok::<_, ApiError>(stale)
        })?;
        if let Some(core) = core {
            for parent_item_id in stale_parents {
                if let Err(err) = core.converge_digest_parent(&who.ws, &parent_item_id, true, now) {
                    tracing::warn!(
                        ws = %who.ws,
                        parent_item_id = %parent_item_id,
                        "digest parent close on unbind skipped: {err}"
                    );
                }
            }
        }
        flow.wake();
        Ok(Json(json!({"schedule_id": b.schedule_id})))
    }).await
}

/// The ordinary flow scheduler remains the Bot's execution and policy boundary.
struct Runner(
    Arc<FlowCx>,
    std::sync::Mutex<std::collections::HashSet<String>>,
);
const BOT_SOURCE: &str = "digest.bot";
const START_LIMIT: i64 = 3;
/// Minimum cooldown between consecutive Digest Bot starts so failed/empty runs cannot spin.
const MIN_START_GAP_MS: i64 = 60_000;

impl Runner {
    fn new(flow: Arc<FlowCx>) -> Self {
        Self(flow, Default::default())
    }

    fn runnable(
        &self,
        c: &mut impl steve_store::Read,
        ws: &str,
        id: &str,
        owner: Option<&str>,
    ) -> ApiResult<Option<i64>> {
        let Some(s) = schedules::get(c, ws, id)? else {
            return Ok(None);
        };
        if !s.enabled
            || !matches!(
                s.spec.mode,
                schedules::Mode::Item | schedules::Mode::ItemAuto
            )
            || s.spec.overlap != OverlapPolicy::Skip
            || s.spec.requester.is_none()
            || s.spec.requester.as_deref() != owner
        {
            return Ok(None);
        }
        if let Err(e) = schedules::check_refs(c, ws, &s.spec) {
            tracing::debug!(workspace = ws, "digest Bot binding: {e}");
            return Ok(None);
        }
        use steve_store::{ItemReads, RunRows};
        let items = RunRows(c).work_items(ws, id)?;
        if RunRows(c).active(ws, id)? || ItemReads(c).unfinished(ws, &items)? {
            return Ok(None);
        }
        let Some(revision) = steve_flow::scheduler::startup_revision(c, ws, id)? else {
            return Ok(None);
        };
        let result = runs::startup_check(c, ws, id, BOT_SOURCE, &revision)?;
        match result {
            runs::StartupCheck::State(Some(state)) if state.state == runs::StartupStatus::Dead => {
                return Ok(None);
            }
            runs::StartupCheck::Invalid(diagnostic) => {
                // Observability only: never use this set as source liveness or retry state.
                let first = self
                    .1
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(diagnostic.run_id.clone());
                if first {
                    tracing::warn!(workspace = ws, flow = %id, run = %diagnostic.run_id,
                    code = diagnostic.code, "digest Bot startup metadata is damaged");
                }
                return Ok(None);
            }
            runs::StartupCheck::State(_) => {}
        }
        // A skipped/failed/empty run must not immediately start again while packets still wait.
        // All runs (including cron/manual starts) share this minute, using durable run history.
        let last = RunRows(c).latest_start(ws, id)?;
        Ok(Some(last.map_or(i64::MIN, |at| {
            at.saturating_add(MIN_START_GAP_MS)
        })))
    }
}

impl queue::BotRunner for Runner {
    fn ready(&self, ws: &str) -> Result<Option<i64>, steve_store::StoreError> {
        let store = self.0.store();
        store.read(|r| {
            let id = r.digest_packets().schedule(ws)?;
            let owner = r.members().owner(ws)?;
            let Some(id) = id else {
                return Ok(None);
            };
            self.runnable(r, ws, &id, owner.as_deref())
                .map_err(|e| steve_store::StoreError::Hook(e.to_string()))
        })
    }
    fn start(&self, ws: &str, now: i64) -> Result<(), steve_store::StoreError> {
        let store = self.0.store();
        let Some(id) = store.read(|r| r.digest_packets().schedule(ws))? else {
            return Ok(());
        };
        let outcome = steve_flow::scheduler::start_from_source(
            &self.0,
            ws,
            &id,
            BOT_SOURCE,
            START_LIMIT,
            now,
            |w| {
                let bound = w.digest_packets().schedule(ws)?;
                let owner = w.members().owner(ws)?;
                Ok(bound.as_deref() == Some(id.as_str())
                    && self
                        .runnable(w, ws, &id, owner.as_deref())?
                        .is_some_and(|at| at <= now))
            },
        )?;
        if let Some((run, true)) = outcome {
            drop(steve_flow::scheduler::spawn_drive(self.0.clone(), run));
        }
        Ok(())
    }
}

/// Tables read by BotSource and runnable/check_refs, including schedule reference checks.
/// This is only a recheck hint; queue and policy decisions always read the store again.
fn wake(store: &steve_store::Store) -> Arc<tokio::sync::Notify> {
    store.commit_wake(queue::BOT_WAKE_TABLES)
}

/// Packet-count/age and lease deadlines, woken by committed changes to their input tables.
pub async fn run(m: Modules, flow: Arc<FlowCx>) {
    let wake = wake(&m.store);
    let backoff = steve_runtime::policy::Backoff {
        base: Duration::from_secs(1),
        max: Duration::from_secs(60),
        factor: 2,
        jitter: steve_runtime::policy::Jitter::None,
        attempts: None,
        reset_after: None,
    };
    let source = Arc::new(queue::BotSource::new(&m, Runner::new(flow)));
    steve_runtime::due::due_loop(source, m.clock.clone(), wake, backoff).await;
}

/// Watches child digest batch items closing and updates/closes their daily parent container (#1202).
pub struct BatchCloseConsumer {
    store: Store,
    core: steve_core::Core,
}

impl BatchCloseConsumer {
    pub const ID: &'static str = "digest.batch_close";

    pub fn new(store: Store, core: steve_core::Core) -> Arc<Self> {
        Arc::new(Self { store, core })
    }

    pub fn effect_at(&self, ev: &Event, now: i64) -> Result<(), ConsumeError> {
        let d = steve_core::outbox_work::item_lifecycle_of(ev)?;
        if d.transition != "closed" {
            return Ok(());
        }
        let ws = ev.workspace_id.as_str();
        let Some(batch) = self
            .store
            .read(|r| batches_on(r).batch_by_child(ws, &d.item_id))
            .map_err(outbox_retry)?
        else {
            return Ok(());
        };
        let outcome_label = match d.outcome.as_deref() {
            Some("completed") => "completed",
            Some("failed") => "failed",
            Some("cancelled") => "cancelled",
            _ => "other",
        };

        let parent_item_id = self
            .store
            .write(|w| -> steve_store::Result<String> {
                let _ = steve_digest::rollup::refresh_parent_progress(
                    w,
                    ws,
                    &batch.parent_item_id,
                    "batch_closed",
                    now,
                )?;
                let child_exposures: Vec<_> = auto_outputs::list_for_child(w, ws, &d.item_id)
                    .map_err(|e| steve_store::StoreError::Hook(e.to_string()))?
                    .into_iter()
                    .filter(|o| {
                        o.severity == AutoOutputSeverity::SecurityExposure && o.acted_at.is_none()
                    })
                    .collect();
                if let Some(first) = child_exposures.first() {
                    let cause = NoticeCause::DigestSecurityExposure {
                        child_item_id: &d.item_id,
                    };
                    if !steve_store::thread::has_notice_with_causal_key(
                        w,
                        ws,
                        cause.causal_key().as_str(),
                    )? {
                        let body = steve_i18n::t!(
                            "hub.digest.security_exposure_notice",
                            count = child_exposures.len(),
                            headline = first.headline
                        );
                        post_in(
                            w,
                            ws,
                            "digest_security",
                            NoticeClass::warn(Some(&batch.parent_item_id)).with_cause(cause),
                            &body,
                        )?;
                    }
                }
                Ok(batch.parent_item_id.clone())
            })
            .map_err(outbox_retry)?;

        self.core
            .converge_digest_parent(ws, &parent_item_id, false, now)
            .map_err(outbox_retry)?;
        metrics::counter!("steve_digest_batches_total", "outcome" => outcome_label).increment(1);
        Ok(())
    }
}

fn outbox_retry(e: impl std::fmt::Display) -> ConsumeError {
    ConsumeError::Retry(e.to_string())
}

impl Consumer for BatchCloseConsumer {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn topic(&self) -> &'static str {
        steve_core::outbox_work::ITEM_LIFECYCLE
    }

    fn since(&self) -> Since {
        Since::Now
    }

    fn effect(&self, ev: &Event) -> Result<(), ConsumeError> {
        self.effect_at(ev, steve_store::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use steve_digest::queue::BotRunner;
    use steve_flow::testkit::FlowEnv;
    use steve_modules::Clock;
    use steve_modules::testkit::{ME, OTHER, WS, call, caller};
    use steve_runtime::due::DueSource;
    use steve_store::testkit::{flow as flow_fixture, hub::digest as fixtures};

    async fn bound() -> (FlowEnv, String) {
        let e = FlowEnv::new();
        let (st, schedule) = call(
            &e.router(),
            Some(&caller(WS, ME)),
            "POST",
            "/schedules",
            Some(&json!({
                "name":"Digest", "cron":"*/30 * * * *", "what":"Organize", "bot":"steve",
                "mode":"item_auto", "overlap":"skip", "requester":ME,
            })),
        )
        .await;
        assert_eq!(st, 200, "{schedule}");
        let id = schedule["id"].as_str().unwrap().to_string();
        let api = routes(e.flow.clone(), None).with_state(e.env.modules.clone());
        let changed = wake(e.env.store());
        let (st, v) = call(
            &api,
            Some(&caller(WS, ME)),
            "PUT",
            "/digest/bot",
            Some(&json!({"schedule_id":id})),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        assert!(changed.notified().now_or_never().is_some());
        (e, id)
    }

    fn packet(e: &FlowEnv, ws: &str, at: i64) -> String {
        e.env
            .store()
            .write(|w| -> steve_store::Result<_> {
                fixtures::configure_packet(w, ws)?;
                w.digest_packets().insert(
                    &queue::NewPacket {
                        ws,
                        conv: "space:fixture",
                        seq: 1,
                        kind: "window",
                        trigger: "quiet",
                        first_id: "m",
                        last_id: "m",
                        first_at: at,
                        last_at: at,
                        count: 1,
                        priority: 1,
                        facts: &json!({}),
                        candidates: &json!([]),
                    },
                    &[],
                    at - 60_000,
                )
            })
            .unwrap()
    }

    // WS uses the production runner against a graph that always rejects startup. Other
    // workspaces replace only the consumer, keeping the same source and durable packet queue.
    struct PartlyBroken(Runner);
    impl queue::BotRunner for PartlyBroken {
        fn ready(&self, ws: &str) -> Result<Option<i64>, steve_store::StoreError> {
            if ws == WS {
                self.0.ready(ws)
            } else {
                Ok(Some(i64::MIN))
            }
        }
        fn start(&self, ws: &str, now: i64) -> Result<(), steve_store::StoreError> {
            if ws == WS {
                return self.0.start(ws, now);
            }
            self.0.0.store().write(|w| -> steve_store::Result<()> {
                let b = w.digest_packets().batching(ws)?;
                let (_, ids) = w
                    .digest_packets()
                    .lease_matching(ws, now, &b, 10, |_, _| Ok(true))?;
                for id in ids {
                    let p = w.digest_packets().get(ws, &id)?.unwrap();
                    w.digest_packets().packet_done(&p, true, None, &b, now)?;
                }
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn a_broken_schedule_defers_only_itself_and_healthy_workspaces_keep_their_deadlines() {
        use steve_runtime::{Clock, due::DueSource};
        let (e, id) = bound().await;
        let now = e.env.clock.now();
        let bad = packet(&e, WS, now);
        let healthy = packet(&e, "ws_digest_healthy", now);
        let future = packet(&e, "ws_digest_future", now + 17_123);
        flow_fixture::set_raw_flow_graph(e.env.store(), &id, "broken json").unwrap();
        assert!(matches!(
            steve_flow::scheduler::start_manual(&e.flow, WS, &id),
            Err(ApiError::Rule(_))
        ));
        let source =
            queue::BotSource::new(&e.env.modules, PartlyBroken(Runner::new(e.flow.clone())));
        let changed = wake(e.env.store());
        assert_eq!(source.next_due().await.unwrap(), Some(now));
        source
            .run_due(now)
            .await
            .expect("a row rejection must not back off the source");
        assert!(
            changed.notified().now_or_never().is_some(),
            "the failed run writes a production wake table"
        );
        let history = || {
            e.env
                .store()
                .read(|c| runs::page(c, WS, &id, None, 10))
                .unwrap()
        };
        let rows = history();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "failed");
        assert_eq!(rows[0].ended, Some(now));
        assert_eq!(rows[0].error.as_deref(), Some(runs::START_REJECTED_CODE));
        assert_eq!(
            rows[0].context["start_error"],
            json!({"code":runs::START_REJECTED_CODE,"params":{}})
        );
        assert_eq!(
            Runner::new(e.flow.clone()).ready(WS).unwrap(),
            Some(now + 60_000)
        );
        let state = |ws: &str, packet: &str| {
            e.env
                .store()
                .read(|r| r.digest_packets().get(ws, packet))
                .unwrap()
                .unwrap()
                .state
        };
        assert_eq!(state(WS, &bad), "queued");
        assert_eq!(state("ws_digest_healthy", &healthy), "done");
        assert_eq!(source.next_due().await.unwrap(), Some(now + 17_123));
        source.run_due(now).await.unwrap();
        assert_eq!(
            history().len(),
            1,
            "own commit hints cannot cause another failed start"
        );
        e.env.clock.advance(17_123);
        source.run_due(now + 17_123).await.unwrap();
        assert_eq!(state("ws_digest_future", &future), "done");
        assert_eq!(source.next_due().await.unwrap(), Some(now + 60_000));
        e.env.clock.advance(60_000 - 17_123);
        source.run_due(now + 60_000).await.unwrap();
        let repeated = history();
        assert_eq!(
            repeated.len(),
            1,
            "consecutive failures share one history entry"
        );
        assert_eq!(repeated[0].id, rows[0].id);
        assert_eq!(repeated[0].context["start_failures"], 2);
        assert_eq!(repeated[0].started, now + 60_000);
        assert_eq!(steve_flow::runs::view(&repeated[0]).at, now + 60_000);
        assert_eq!(source.next_due().await.unwrap(), Some(now + 120_000));
    }

    #[tokio::test]
    async fn a_day_of_broken_schedule_starts_keeps_one_counted_history_entry() {
        use steve_runtime::{Clock, due::DueSource};
        let (e, id) = bound().await;
        let now = e.env.clock.now();
        packet(&e, WS, now);
        flow_fixture::set_raw_flow_graph(e.env.store(), &id, "broken json").unwrap();
        let source = queue::BotSource::new(&e.env.modules, Runner::new(e.flow.clone()));
        source.run_due(now).await.unwrap();
        let history = || {
            e.env
                .store()
                .read(|c| runs::page(c, WS, &id, None, 50))
                .unwrap()
        };
        let first = history().pop().unwrap();
        for minute in 1..1440 {
            e.env.clock.advance(60_000);
            source.run_due(now + minute * 60_000).await.unwrap();
        }
        let rows = history();
        assert_eq!(
            rows.len(),
            1,
            "1440 failed starts must not fill the run list"
        );
        let last = &rows[0];
        assert_eq!(last.id, first.id);
        assert_eq!(last.context["start_failures"], START_LIMIT);
        assert_eq!(last.context["first_at"], now);
        let view = steve_flow::runs::view(last);
        assert_eq!(view.start_failures, Some(START_LIMIT));
        assert_eq!(
            serde_json::to_value(&view).unwrap()["start_failures"],
            START_LIMIT
        );
        assert_eq!(last.error.as_deref(), Some(runs::START_REJECTED_CODE));
        assert_eq!(
            last.context["start_error"],
            json!({"code":runs::START_REJECTED_CODE,"params":{}})
        );
        assert_eq!(
            view.error.as_deref(),
            Some(steve_flow::scheduler::start_rejected().as_str())
        );
        assert_eq!(
            last.attempts, 0,
            "flow action retry attempts are independent"
        );
        assert_eq!(last.started, now + (START_LIMIT - 1) * 60_000);
        assert_eq!(last.ended, Some(last.started));
        assert_eq!(
            steve_flow::runs::view(last).at,
            last.started,
            "the run list shows the latest failure time"
        );
        assert_eq!(source.next_due().await.unwrap(), None);
        source.run_due(e.env.clock.now()).await.unwrap();
        assert_eq!(
            history(),
            rows,
            "an own commit at the same wall time cannot add a failure"
        );
    }

    #[tokio::test]
    async fn failure_to_update_a_coalesced_start_remains_a_source_error_and_rolls_back() {
        use steve_runtime::{Clock, due::DueSource};
        let (e, id) = bound().await;
        let now = e.env.clock.now();
        packet(&e, WS, now);
        flow_fixture::set_raw_flow_graph(e.env.store(), &id, "broken json").unwrap();
        let source = queue::BotSource::new(&e.env.modules, Runner::new(e.flow.clone()));
        source.run_due(now).await.unwrap();
        let before = e
            .env
            .store()
            .read(|c| runs::page(c, WS, &id, None, 50))
            .unwrap();
        steve_store::testkit::hub::mutations::create_reject_failed_update(e.env.store()).unwrap();
        e.env.clock.advance(60_000);
        let error = source.run_due(now + 60_000).await.unwrap_err();
        assert!(error.0.contains("cannot update failed start"));
        assert_eq!(
            e.env
                .store()
                .read(|c| runs::page(c, WS, &id, None, 50))
                .unwrap(),
            before,
            "failed updates cannot partly change the count, timestamp or history"
        );
    }

    #[tokio::test]
    async fn failure_to_persist_a_rejected_start_remains_a_source_error() {
        use steve_runtime::{Clock, due::DueSource};
        let (e, id) = bound().await;
        let now = e.env.clock.now();
        packet(&e, WS, now);
        fixtures::reject_failed_start(e.env.store(), &id).unwrap();
        let source = queue::BotSource::new(&e.env.modules, Runner::new(e.flow.clone()));
        let error = source.run_due(now).await.unwrap_err();
        assert!(error.0.contains("cannot persist failed start"));
        assert!(
            e.env
                .store()
                .read(|c| runs::page(c, WS, &id, None, 10))
                .unwrap()
                .is_empty()
        );
    }

    struct StartupRequests {
        env: FlowEnv,
        source: Arc<queue::BotSource<Runner>>,
    }
    impl StartupRequests {
        fn new() -> Self {
            let env = FlowEnv::new();
            env.env.clock.set(1_800_000_000_000);
            let source = Arc::new(queue::BotSource::new(
                &env.env.modules,
                Runner::new(env.flow.clone()),
            ));
            Self { env, source }
        }
        fn recorded(&self, state: &str) -> Vec<String> {
            fixtures::recorded_workspaces(self.env.env.store(), state).unwrap()
        }
    }
    impl steve_runtime::due::contract::Fixture for StartupRequests {
        type Source = queue::BotSource<Runner>;
        fn source(&self) -> &Self::Source {
            &self.source
        }
        fn batch(&self) -> usize {
            queue::BOT_BATCH
        }
        fn add(&self, at: i64, poison: bool) -> String {
            let ws = steve_store::uid("ws");
            self.env.env.store().write(|w| -> ApiResult<()> {
                fixtures::seed_owner_workspace(w, &ws, ME)?;
                let spec: schedules::Spec=serde_json::from_value(json!({"when":"fixture","cron":"*/30 * * * *","tz":"UTC","what":"Organize","bot":"steve","mode":"item_auto","overlap":"skip","requester":ME})).unwrap();
                let id=schedules::insert(w,&ws,ME,&schedules::Fields{name:"startup contract",spec:&spec,enabled:true},&schedules::Origin::default(),at-60_000)?;
                w.digest_packets().bind_schedule(&ws, Some(&id), 1)?;
                if poison { fixtures::break_graph(w, &id)?; }
                Ok(())
            }).unwrap();
            packet(&self.env, &ws, at);
            ws
        }
        fn done(&self) -> Vec<String> {
            self.recorded("started")
        }
        fn dead(&self) -> Vec<String> {
            self.recorded("dead")
        }
    }

    #[tokio::test]
    async fn startup_failures_pass_the_bounded_due_contract_with_real_flow_history() {
        steve_runtime::due::contract::check(
            StartupRequests::new,
            1_800_000_000_000,
            START_LIMIT as u32,
        )
        .await;
    }

    #[tokio::test]
    async fn exhausted_startups_revive_only_after_schedule_or_bot_edits() {
        use steve_runtime::{Clock, due::DueSource};
        for repair in ["schedule", "name", "bot", "binding"] {
            let (e, id) = bound().await;
            let now = e.env.clock.now();
            let original = fixtures::flow_graph(e.env.store(), &id).unwrap();
            packet(&e, WS, now);
            fixtures::set_graph_blob(e.env.store(), &id).unwrap();
            let source = queue::BotSource::new(&e.env.modules, Runner::new(e.flow.clone()));
            for _ in 0..START_LIMIT {
                source
                    .run_due(e.env.clock.now())
                    .await
                    .expect("a corrupt graph column is a row failure");
                e.env.clock.advance(60_000);
            }
            assert_eq!(source.next_due().await.unwrap(), None);
            let history = || {
                e.env
                    .store()
                    .read(|c| runs::page(c, WS, &id, None, 50))
                    .unwrap()
            };
            let before = history();
            assert_eq!(before[0].context["startup"]["attempts"], START_LIMIT);
            assert_eq!(before[0].context["startup"]["state"], "dead");
            source
                .run_due(e.env.clock.now() + 86_400_000)
                .await
                .unwrap();
            assert_eq!(
                history(),
                before,
                "elapsed time and direct calls do not revive dead starts"
            );
            flow_fixture::set_raw_flow_graph(e.env.store(), &id, &original).unwrap();
            assert_eq!(
                source.next_due().await.unwrap(),
                None,
                "an unversioned write is not an owner revision"
            );
            match repair {
                "schedule" | "name" => {
                    e.env
                        .store()
                        .write(|tx| -> ApiResult<()> {
                            let old = schedules::own(tx, WS, &id)?;
                            let mut spec = old.spec.clone();
                            if repair == "schedule" {
                                spec.what = "Repaired digest".into();
                            }
                            // Any deliberate save, including a name-only edit, reopens the budget.
                            let name = if repair == "name" {
                                "Renamed digest"
                            } else {
                                &old.name
                            };
                            schedules::update(
                                tx,
                                &old,
                                &schedules::Fields {
                                    name,
                                    spec: &spec,
                                    enabled: true,
                                },
                                ME,
                                "owner repair",
                                e.env.clock.now(),
                            )?;
                            if repair == "name" {
                                let changed = schedules::own(tx, WS, &id)?;
                                assert_eq!(
                                    changed.version, old.version,
                                    "name-only edit keeps the graph version"
                                );
                                assert!(changed.updated > old.updated);
                            }
                            Ok(())
                        })
                        .unwrap();
                }
                "bot" => {
                    let patch =
                        serde_json::from_value(json!({"role":"Repaired organizer"})).unwrap();
                    e.env.store().bots().patch("steve", &patch, ME).unwrap();
                }
                _ => {
                    let (status,schedule)=call(&e.router(),Some(&caller(WS,ME)),"POST","/schedules",Some(&json!({"name":"replacement","cron":"*/30 * * * *","what":"Organize","bot":"steve","mode":"item_auto","overlap":"skip","requester":ME}))).await;
                    assert_eq!(status, 200, "{schedule}");
                    let api = routes(e.flow.clone(), None).with_state(e.env.modules.clone());
                    let (status, value) = call(
                        &api,
                        Some(&caller(WS, ME)),
                        "PUT",
                        "/digest/bot",
                        Some(&json!({"schedule_id":schedule["id"]})),
                    )
                    .await;
                    assert_eq!(status, 200, "{value}");
                }
            }
            assert!(
                source.next_due().await.unwrap().is_some(),
                "{repair}: new configuration is eligible"
            );
            source.run_due(e.env.clock.now()).await.unwrap();
            let started: i64 = fixtures::started_count(e.env.store(), WS).unwrap();
            assert_eq!(
                started, 1,
                "{repair}: a real ordinary schedule start is persisted"
            );
        }
    }

    #[tokio::test]
    async fn runnable_excludes_disabled_busy_and_ownerless_bindings_and_spaces_restarts() {
        let (e, id) = bound().await;
        let changed = wake(e.env.store());
        let assert_changed = || assert!(changed.notified().now_or_never().is_some());
        let read = || Runner::new(e.flow.clone()).ready(WS).unwrap();
        assert_eq!(read(), Some(i64::MIN));
        fixtures::disable_flow(e.env.store(), &id).unwrap();
        assert_changed();
        assert!(read().is_none());
        fixtures::seed_busy_flow(e.env.store(), WS, &id).unwrap();
        assert_changed();
        assert!(read().is_none());
        fixtures::finish_busy_flow(e.env.store()).unwrap();
        assert_changed();
        assert_eq!(
            read(),
            Some(61_000),
            "an empty/failed start cannot spin on queued packets"
        );
        steve_store::testkit::hub::authority::remove_member(e.env.store(), WS, ME).unwrap();
        assert_changed();
        assert!(read().is_none());
    }

    #[tokio::test]
    async fn binding_requires_owner_and_explicit_personal_item_schedule() {
        let e = FlowEnv::new();
        let api = routes(e.flow.clone(), None).with_state(e.env.modules.clone());
        let (st, v) = call(&api, Some(&caller(WS, ME)), "GET", "/digest/bot", None).await;
        assert_eq!(st, 200);
        assert!(
            v["template"]["bot"]["rules"]
                .as_str()
                .unwrap()
                .contains("steve_tool_call")
        );
        assert_eq!(
            call(&api, Some(&caller(WS, OTHER)), "GET", "/digest/bot", None)
                .await
                .0,
            403
        );
        for requester in [None, Some(ME)] {
            let mut body = json!({"name": "Digest", "cron": "*/30 * * * *", "what": "Organize", "bot": "steve", "mode": "item_auto", "overlap": "skip"});
            if let Some(user) = requester {
                body["requester"] = json!(user);
            }
            let (st, schedule) = call(
                &e.router(),
                Some(&caller(WS, ME)),
                "POST",
                "/schedules",
                Some(&body),
            )
            .await;
            assert_eq!(st, 200, "{schedule}");
            let bind = json!({"schedule_id": schedule["id"]});
            let (st, _) = call(
                &api,
                Some(&caller(WS, ME)),
                "PUT",
                "/digest/bot",
                Some(&bind),
            )
            .await;
            assert_eq!(st, if requester.is_some() { 200 } else { 400 });
            assert_eq!(
                call(
                    &api,
                    Some(&caller(WS, OTHER)),
                    "PUT",
                    "/digest/bot",
                    Some(&bind)
                )
                .await
                .0,
                403
            );
        }
        assert!(
            e.env
                .store()
                .read(|r| r.digest_packets().schedule(WS))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            call(
                &api,
                Some(&caller(WS, ME)),
                "PUT",
                "/digest/bot",
                Some(&json!({"schedule_id": null}))
            )
            .await
            .0,
            200
        );
        assert!(
            e.env
                .store()
                .read(|r| r.digest_packets().schedule(WS))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_running_insert_storage_fault_returns_source_error_without_charging_a_row() {
        use steve_runtime::{Clock, due::DueSource};
        for seed_failure in [false, true] {
            let (e, id) = bound().await;
            let now = e.env.clock.now();
            packet(&e, WS, now);
            let revision = e
                .env
                .store()
                .read::<_, steve_store::StoreError>(|c| {
                    Ok(steve_flow::scheduler::startup_revision(c, WS, &id))
                })
                .unwrap()
                .unwrap()
                .unwrap();
            if seed_failure {
                e.env
                    .store()
                    .write(|tx| {
                        runs::record_start_failure(
                            tx,
                            &runs::FailedStart {
                                ws: WS,
                                flow_id: &id,
                                flow_version: 1,
                                source: BOT_SOURCE,
                                error: &steve_flow::scheduler::start_rejected(),
                                now: now - 60_000,
                                revision: &revision,
                                limit: START_LIMIT,
                            },
                        )
                    })
                    .unwrap();
            }
            let history = || {
                e.env
                    .store()
                    .read(|c| runs::page(c, WS, &id, None, 50))
                    .unwrap()
            };
            let budget = || {
                e.env
                    .store()
                    .read::<_, steve_store::StoreError>(|c| {
                        Ok(runs::startup_state(c, WS, &id, BOT_SOURCE, &revision))
                    })
                    .unwrap()
                    .unwrap()
            };
            let (before_rows, before_budget) = (history(), budget());
            steve_store::testkit::hub::mutations::create_reject_running_start(e.env.store())
                .unwrap();
            let source = queue::BotSource::new(&e.env.modules, Runner::new(e.flow.clone()));
            let error = source.run_due(now).await.unwrap_err();
            assert!(error.0.contains("running insert unavailable"));
            assert_eq!(
                history(),
                before_rows,
                "a storage failure creates no failed run"
            );
            assert_eq!(
                budget(),
                before_budget,
                "a storage failure spends no row budget"
            );
        }
    }

    #[tokio::test]
    async fn stable_start_rejections_keep_distinct_internal_error_fingerprints() {
        use steve_runtime::{Clock, due::DueSource};
        let (e, id) = bound().await;
        let now = e.env.clock.now();
        packet(&e, WS, now);
        flow_fixture::set_raw_flow_graph(e.env.store(), &id, "broken json").unwrap();
        let source = queue::BotSource::new(&e.env.modules, Runner::new(e.flow.clone()));
        source.run_due(now).await.unwrap();
        e.env.clock.advance(60_000);
        fixtures::set_graph_blob(e.env.store(), &id).unwrap();
        source.run_due(now + 60_000).await.unwrap();
        let rows = e
            .env
            .store()
            .read(|c| runs::page(c, WS, &id, None, 50))
            .unwrap();
        assert_eq!(
            rows.len(),
            2,
            "distinct decoder errors retain separate history"
        );
        for row in &rows {
            assert_eq!(
                steve_flow::runs::view(row).error.as_deref(),
                Some(steve_flow::scheduler::start_rejected().as_str())
            );
            assert_eq!(steve_flow::runs::view(row).start_failures, Some(1));
            assert!(!row.context.to_string().contains("Blob"));
            assert_eq!(row.context["error_fingerprint"].as_str().unwrap().len(), 64);
        }
        assert_ne!(
            rows[0].context["error_fingerprint"],
            rows[1].context["error_fingerprint"]
        );
        assert_eq!(
            steve_flow::runs::view(&rows[0])
                .startup
                .as_ref()
                .unwrap()
                .attempts,
            2
        );
    }

    #[tokio::test]
    async fn only_the_owner_can_read_corrupt_startup_metadata_diagnostics() {
        use steve_runtime::{Clock, due::DueSource};
        let (e, id) = bound().await;
        let now = e.env.clock.now();
        packet(&e, WS, now);
        flow_fixture::set_raw_flow_graph(e.env.store(), &id, "broken json").unwrap();
        let source = queue::BotSource::new(&e.env.modules, Runner::new(e.flow.clone()));
        source.run_due(now).await.unwrap();
        let run = e
            .env
            .store()
            .read(|c| runs::page(c, WS, &id, None, 50))
            .unwrap()[0]
            .id
            .clone();
        flow_fixture::set_run_context_field(
            e.env.store(),
            &run,
            "$.startup.attempts",
            &json!("broken"),
        )
        .unwrap();
        e.env.clock.advance(60_000);
        assert_eq!(source.next_due().await.unwrap(), None);
        let api = routes(e.flow.clone(), None).with_state(e.env.modules.clone());
        assert_eq!(
            call(&api, Some(&caller(WS, OTHER)), "GET", "/digest/bot", None)
                .await
                .0,
            403
        );
        // ME owns both fixture workspaces; the other scope is readable but must contain no
        // diagnostic or binding from WS. Non-owner access above still returns 403.
        let (other_status, other) =
            call(&api, Some(&caller("w2", ME)), "GET", "/digest/bot", None).await;
        assert_eq!(other_status, 200);
        assert!(other["diagnostics"].as_array().unwrap().is_empty());
        assert!(other["schedule_id"].is_null());
        assert!(!other.to_string().contains(&run));
        let (status, body) = call(&api, Some(&caller(WS, ME)), "GET", "/digest/bot", None).await;
        assert_eq!(status, 200);
        assert_eq!(body["diagnostics"].as_array().unwrap().len(), 1);
        let d = &body["diagnostics"][0];
        assert_eq!(d["code"], "startup_metadata_invalid");
        assert_eq!(d["flow_id"], id);
        assert_eq!(d["run_id"], run);
        assert!(
            d["message"]
                .as_str()
                .unwrap()
                .contains("修改调度或 Bot 即可恢复")
        );
        assert!(!body.to_string().contains("invalid type"));
    }

    #[tokio::test]
    async fn damaged_metadata_warns_once_and_real_schedule_or_bot_edits_recover() {
        use std::io::Write;
        use steve_runtime::{Clock, due::DueSource};
        #[derive(Clone)]
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for repair in ["schedule", "bot"] {
            let (e, id) = bound().await;
            let now = e.env.clock.now();
            packet(&e, WS, now);
            flow_fixture::set_raw_flow_graph(e.env.store(), &id, "broken json").unwrap();
            let runner = Runner::new(e.flow.clone());
            queue::BotRunner::start(&runner, WS, now).unwrap();
            let old = e
                .env
                .store()
                .read(|c| runs::page(c, WS, &id, None, 50))
                .unwrap()[0]
                .id
                .clone();
            flow_fixture::damage_startup_run(
                e.env.store(),
                &old,
                flow_fixture::DamagedRunColumn::Cost,
            )
            .unwrap();
            e.env.clock.advance(60_000);
            let buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = buffer.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .without_time()
                .with_ansi(false)
                .with_writer(move || Capture(sink.clone()))
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                for _ in 0..5 {
                    assert_eq!(runner.ready(WS).unwrap(), None);
                }
            });
            let log = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
            assert_eq!(
                log.matches("digest Bot startup metadata is damaged")
                    .count(),
                1,
                "{log}"
            );
            assert!(log.contains(&old));
            let api = routes(e.flow.clone(), None).with_state(e.env.modules.clone());
            let (status, body) =
                call(&api, Some(&caller(WS, ME)), "GET", "/digest/bot", None).await;
            assert_eq!(status, 200);
            assert_eq!(body["diagnostics"][0]["run_id"], old);
            assert!(
                body["diagnostics"][0]["message"]
                    .as_str()
                    .unwrap()
                    .contains("修改调度或 Bot 即可恢复")
            );
            if repair == "schedule" {
                e.env
                    .store()
                    .write(|tx| -> ApiResult<()> {
                        let old = schedules::own(tx, WS, &id)?;
                        schedules::update(
                            tx,
                            &old,
                            &schedules::Fields {
                                name: "owner saved",
                                spec: &old.spec,
                                enabled: true,
                            },
                            ME,
                            "repair",
                            e.env.clock.now(),
                        )?;
                        Ok(())
                    })
                    .unwrap();
            } else {
                let patch = serde_json::from_value(json!({"role":"owner saved"})).unwrap();
                e.env.store().bots().patch("steve", &patch, ME).unwrap();
            }
            let source = queue::BotSource::new(&e.env.modules, runner);
            assert!(source.next_due().await.unwrap().is_some());
            source.run_due(e.env.clock.now()).await.unwrap();
            let revision = e
                .env
                .store()
                .read::<_, steve_store::StoreError>(|c| {
                    Ok(steve_flow::scheduler::startup_revision(c, WS, &id))
                })
                .unwrap()
                .unwrap()
                .unwrap();
            let state = e
                .env
                .store()
                .read::<_, steve_store::StoreError>(|c| {
                    Ok(runs::startup_state(c, WS, &id, BOT_SOURCE, &revision))
                })
                .unwrap()
                .unwrap()
                .unwrap();
            assert_ne!(state.run_id, old);
            assert_eq!(state.attempts, if repair == "schedule" { 0 } else { 1 });
            let (status, body) =
                call(&api, Some(&caller(WS, ME)), "GET", "/digest/bot", None).await;
            assert_eq!(status, 200);
            assert_eq!(
                body["diagnostics"][0]["run_id"], old,
                "old damaged run remains diagnosable after recovery"
            );
            let original: (String, String) =
                fixtures::damaged_run_columns(e.env.store(), &old).unwrap();
            assert_eq!(original, ("broken".into(), "blob".into()));
        }
    }

    #[tokio::test]
    async fn bound_digest_schedule_suppresses_cron_and_runs_only_when_packets_are_due() {
        use steve_runtime::{Clock, due::DueSource};
        let (e, id) = bound().await;
        // Binding disables the wall-clock time trigger immediately.
        assert_eq!(
            flow_fixture::enabled_trigger_count(e.env.store(), &id).unwrap(),
            0
        );
        assert_eq!(
            flow_fixture::trigger_next_at(e.env.store(), &id).unwrap(),
            None
        );
        // Advancing across multiple 30-minute intervals starts zero idle runs.
        let triggers = steve_flow::scheduler::Triggers::new(e.flow.clone());
        let bot_source = queue::BotSource::new(&e.env.modules, Runner::new(e.flow.clone()));
        for _ in 0..4 {
            e.env.clock.advance(30 * 60_000);
            let now = e.env.clock.now();
            triggers.run_due(now).await.unwrap();
            bot_source.run_due(now).await.unwrap();
        }
        assert!(
            e.env
                .store()
                .read(|c| runs::page(c, WS, &id, None, 10))
                .unwrap()
                .is_empty(),
            "idle digest bot must not start runs on wall-clock cron"
        );
        // Editing the bound schedule keeps its wall-clock trigger disabled.
        let (st, v) = call(
            &e.router(),
            Some(&caller(WS, ME)),
            "PATCH",
            &format!("/schedules/{id}"),
            Some(&json!({"what": "Organize updated"})),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(
            flow_fixture::enabled_trigger_count(e.env.store(), &id).unwrap(),
            0
        );
        // Even if an upgraded installation still has an enabled cron trigger on the bound
        // schedule, the scheduler suppresses and disables it instead of launching an empty run.
        let now = e.env.clock.now();
        e.env
            .store()
            .write(|w| schedules::set_time_trigger_enabled(w, WS, &id, true, now))
            .unwrap();
        assert_eq!(
            flow_fixture::enabled_trigger_count(e.env.store(), &id).unwrap(),
            1
        );
        e.env.clock.advance(30 * 60_000);
        triggers.run_due(e.env.clock.now()).await.unwrap();
        assert!(
            e.env
                .store()
                .read(|c| runs::page(c, WS, &id, None, 10))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            flow_fixture::enabled_trigger_count(e.env.store(), &id).unwrap(),
            0
        );
        // Queueing a real digest packet starts the Digest Bot via BotSource.
        let now = e.env.clock.now();
        packet(&e, WS, now);
        assert!(bot_source.next_due().await.unwrap().is_some());
        bot_source.run_due(now).await.unwrap();
        assert_eq!(
            e.env
                .store()
                .read(|c| runs::page(c, WS, &id, None, 10))
                .unwrap()
                .len(),
            1
        );
        // Unbinding restores the schedule's normal wall-clock time trigger.
        let api = routes(e.flow.clone(), None).with_state(e.env.modules.clone());
        let (st, v) = call(
            &api,
            Some(&caller(WS, ME)),
            "PUT",
            "/digest/bot",
            Some(&json!({"schedule_id": null})),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        assert_eq!(
            flow_fixture::enabled_trigger_count(e.env.store(), &id).unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn read_reports_unbound_running_and_paused_digest_states() {
        let (e, id) = bound().await;
        let api = routes(e.flow.clone(), None).with_state(e.env.modules.clone());
        let caller_me = caller(WS, ME);

        let (st, running) = call(&api, Some(&caller_me), "GET", "/digest/bot", None).await;
        assert_eq!(st, 200);
        assert_eq!(running["digest_state"], json!({"state": "running"}));

        // Disable the schedule -> paused with localized reason.
        let (st, v) = call(
            &e.router(),
            Some(&caller_me),
            "PATCH",
            &format!("/schedules/{id}"),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let (st, disabled) = call(&api, Some(&caller_me), "GET", "/digest/bot", None).await;
        assert_eq!(st, 200);
        assert_eq!(disabled["digest_state"]["state"], "paused");
        assert!(
            !disabled["digest_state"]["reason"]
                .as_str()
                .unwrap_or("")
                .is_empty()
        );

        // Unbind schedule -> unbound.
        let (st, _) = call(
            &api,
            Some(&caller_me),
            "PUT",
            "/digest/bot",
            Some(&json!({"schedule_id": null})),
        )
        .await;
        assert_eq!(st, 200);
        let (st, unbound) = call(&api, Some(&caller_me), "GET", "/digest/bot", None).await;
        assert_eq!(st, 200);
        assert_eq!(unbound["digest_state"], json!({"state": "unbound"}));
    }

    #[tokio::test]
    async fn bind_rejects_bot_outside_default_team_and_reports_diagnostic() {
        let e = FlowEnv::new();
        // Seed a secondary bot and set a default Team excluding it.
        let bot = e
            .env
            .store()
            .bots()
            .create(
                WS,
                &steve_store::NewBot {
                    name: "Outside".into(),
                    harness: "codex".into(),
                    ..Default::default()
                },
                ME,
            )
            .unwrap()
            .unwrap();
        steve_store::core_fixture::thread::default_team(e.env.store(), WS, "steve");
        let (st, sched) = call(
            &e.router(),
            Some(&caller(WS, ME)),
            "POST",
            "/schedules",
            Some(&json!({
                "name":"Digest Outside", "cron":"*/30 * * * *", "what":"Organize",
                "bot":bot.id, "mode":"item_auto", "overlap":"skip", "requester":ME,
            })),
        )
        .await;
        assert_eq!(st, 200, "{sched}");
        let sched_id = sched["id"].as_str().unwrap().to_string();
        let api = routes(e.flow.clone(), None).with_state(e.env.modules.clone());
        let (st, v) = call(
            &api,
            Some(&caller(WS, ME)),
            "PUT",
            "/digest/bot",
            Some(&json!({"schedule_id": sched_id})),
        )
        .await;
        assert_eq!(st, 400, "{v}");

        // Existing bound schedule whose bot is removed from Team later surfaces bot_outside_team diagnostic.
        e.env
            .store()
            .write(|w| w.digest_packets().bind_schedule(WS, Some(&sched_id), 2))
            .unwrap();
        let (st, read_v) = call(&api, Some(&caller(WS, ME)), "GET", "/digest/bot", None).await;
        assert_eq!(st, 200, "{read_v}");
        let diags = read_v["diagnostics"].as_array().unwrap();
        assert!(
            diags.iter().any(|d| d["code"] == "bot_outside_team"),
            "{read_v}"
        );
    }

    async fn wait_run_settled(
        store: &Store,
        flow_id: &str,
        expected_len: usize,
    ) -> Vec<runs::RunRow> {
        for _ in 0..200 {
            let list = store
                .read(|r| runs::page(r, WS, flow_id, None, 10))
                .unwrap();
            if list.len() == expected_len && list[0].status != "running" {
                assert_eq!(
                    list[0].status, "done",
                    "run failed: status={}, error={:?}, outcome_label={}",
                    list[0].status, list[0].error, list[0].outcome_label
                );
                return list;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let last = store
            .read(|r| runs::page(r, WS, flow_id, None, 10))
            .unwrap();
        panic!("timed out waiting for run to settle (expected_len={expected_len}): {last:?}");
    }

    #[tokio::test]
    async fn bound_digest_schedule_creates_daily_parent_and_batch_children() {
        let (e, id) = bound().await;
        let now = e.env.clock.now();
        packet(&e, WS, now);
        let bot_source = queue::BotSource::new(&e.env.modules, Runner::new(e.flow.clone()));
        bot_source.run_due(now).await.unwrap();

        let runs_list = wait_run_settled(e.env.store(), &id, 1).await;
        let child_id = runs_list[0].work_item_id.clone().expect("batch child item");
        let (parent, batch1) = e
            .env
            .store()
            .read(|r| -> steve_store::Result<_> {
                let b = batches_on(r).batch_by_child(WS, &child_id)?.unwrap();
                let p = batches_on(r)
                    .parent_by_item(WS, &b.parent_item_id)?
                    .unwrap();
                Ok((p, b))
            })
            .unwrap();
        assert_eq!(batch1.batch_no, 1);
        assert_eq!(parent.flow_id, id);

        // Close batch 1 child & packet so second batch same local day reuses same daily parent and bumps batch_no.
        e.env
            .store()
            .write(|w| -> steve_store::Result<()> {
                let b = w.digest_packets().batching(WS)?;
                let (_, ids) = w
                    .digest_packets()
                    .lease_matching(WS, now, &b, 10, |_, _| Ok(true))?;
                for pid in ids {
                    let p = w.digest_packets().get(WS, &pid)?.unwrap();
                    w.digest_packets()
                        .packet_done(&p, true, None, &b, now + 10)?;
                }
                steve_store::lifecycle_write_in(
                    w,
                    &child_id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        outcome: Some("completed".into()),
                        ..Default::default()
                    },
                )?;
                steve_store::lifecycle_write_in(
                    w,
                    &parent.parent_item_id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        outcome: Some("completed".into()),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();

        e.env.clock.advance(65_000);
        let now2 = e.env.clock.now();
        e.env
            .store()
            .write(|w| {
                w.digest_packets().insert(
                    &queue::NewPacket {
                        ws: WS,
                        conv: "space:fixture",
                        seq: 2,
                        kind: "window",
                        trigger: "quiet",
                        first_id: "m2",
                        last_id: "m2",
                        first_at: now2,
                        last_at: now2,
                        count: 1,
                        priority: 1,
                        facts: &json!({}),
                        candidates: &json!([]),
                    },
                    &[],
                    now2 - 60_000,
                )
            })
            .unwrap();
        bot_source.run_due(now2).await.unwrap();

        let runs_after = wait_run_settled(e.env.store(), &id, 2).await;
        let child2_id = runs_after[0]
            .work_item_id
            .clone()
            .expect("second batch child");
        assert_ne!(child2_id, child_id);
        let batches = e
            .env
            .store()
            .read(|r| batches_on(r).batches_for_parent(WS, &parent.parent_item_id))
            .unwrap();
        let parent_item = e.env.store().items().get(&parent.parent_item_id).unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[1].batch_no, 2);
        assert_eq!(parent_item.unwrap().phase, steve_types::ItemPhase::Active);
    }

    fn real_core(env: &steve_modules::testkit::TestEnv) -> steve_core::Core {
        let home = env.dir.path().to_string_lossy().into_owned();
        let cfg = Arc::new(
            crate::config::Config::from_vars(|k: &str| match k {
                "HOME" | "STEVE_HOME" => Some(home.clone()),
                "STEVE_VERSION" => Some("0.24.2".into()),
                "STEVE_WEB_DIR" => Some(env.dir.path().join("web").to_string_lossy().into_owned()),
                "STEVE_VAULT_KEYSTORE" => Some("file".into()),
                "STEVE_FORBID_REAL_HOSTS" => Some("1".into()),
                "STEVE_NO_RESUME" => Some("1".into()),
                "STEVE_ADAPTER_CLAUDE" | "STEVE_ADAPTER_CODEX" => Some("unused".into()),
                _ => None,
            })
            .unwrap(),
        );
        let bus = crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        crate::wire::core::CoreDomain::for_test(&cfg, env.store().clone(), &bus, None)
            .core
            .clone()
    }

    fn closed_child_event(ws: &str, child_id: &str, outcome: &str, created: i64) -> Event {
        Event {
            seq: 1,
            id: "evt_close_1".into(),
            workspace_id: ws.into(),
            topic: steve_core::outbox_work::ITEM_LIFECYCLE.into(),
            version: 1,
            payload: json!({
                "item_id": child_id,
                "cycle": 1,
                "revision": 0,
                "transition": "closed",
                "phase": "closed",
                "outcome": outcome,
                "acceptance": "automatic",
                "reason": "test",
            }),
            created,
        }
    }

    async fn setup_real_digest_env(
        now: i64,
    ) -> (
        FlowEnv,
        steve_core::Core,
        String,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let e = FlowEnv::new();
        e.env.clock.set(now);
        let saw_batch_before_session = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct SpyRuntime {
            store: Store,
            saw_batch_before_session: Arc<std::sync::atomic::AtomicBool>,
        }
        impl steve_core::AgentRuntime for SpyRuntime {
            fn prompt(
                &self,
                sid: &str,
                _: &str,
                _: &str,
                _: &[steve_core::repo::FileRef],
            ) -> steve_core::Result<steve_core::Prompted> {
                if let Ok(Some(sess)) = self.store.sessions().get(sid)
                    && let Some(item_id) = sess.item_id
                    && let Ok(Some(_batch)) = self
                        .store
                        .read(|r| batches_on(r).batch_by_child(WS, &item_id))
                {
                    let links = self
                        .store
                        .read(|r| {
                            steve_store::base::links::Links(r).destinations(
                                WS,
                                &steve_store::base::ObjRef::new("item", &item_id),
                                "from",
                                "flow_run",
                            )
                        })
                        .unwrap_or_default();
                    if !links.is_empty() {
                        self.saw_batch_before_session
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                Ok(steve_core::Prompted::Sent)
            }
            fn running(&self, _: &str) -> Option<steve_core::Running> {
                None
            }
            fn stop(&self, _: &steve_core::Running) -> steve_core::Result<steve_core::Stop> {
                Ok(steve_core::Stop::NotRunning)
            }
            fn stop_after_prompt(
                &self,
                _: &steve_core::Running,
            ) -> steve_core::Result<steve_core::Stop> {
                Ok(steve_core::Stop::NotRunning)
            }
            fn is_busy(&self, _: &str) -> bool {
                false
            }
            fn flush(&self, _: &str, _: Option<(&str, &str)>) -> steve_core::Flushed {
                steve_core::Flushed::Empty
            }
            fn release(&self, _: &str) -> steve_core::Result<steve_core::Released> {
                Ok(steve_core::Released::Gone)
            }
            fn answer_permission(
                &self,
                _: steve_core::PermissionAnswer<'_>,
            ) -> steve_core::Result<steve_core::Answered> {
                Ok(steve_core::Answered::Gone)
            }
            fn hold(&self, _: bool) {}
            fn is_holding(&self) -> bool {
                false
            }
            fn running_turns(&self) -> usize {
                0
            }
        }
        struct DummyGw;
        #[async_trait::async_trait]
        impl steve_core::ModelGateway for DummyGw {
            async fn call(
                &self,
                _: &str,
                _: steve_core::Tier,
                _: Duration,
                _: &steve_core::gateway::ThinkTools,
            ) -> steve_core::Result<steve_core::gateway::Printed> {
                Err(steve_core::CoreError::Msg("unused".into()))
            }
        }
        let mut core_cfg = steve_core::CoreConfig::for_home(e.env.dir.path());
        core_cfg.data_dir = e.env.dir.path().join("data");
        core_cfg.worktrees = e.env.dir.path().join("worktrees");
        let core = steve_core::Core::new(
            steve_core::repo::Db::new(e.env.store().clone()),
            Arc::new(SpyRuntime {
                store: e.env.store().clone(),
                saw_batch_before_session: saw_batch_before_session.clone(),
            }),
            Arc::new(DummyGw),
            core_cfg,
        );
        let spec: schedules::Spec = serde_json::from_value(json!({
            "when":"every 30m", "cron":"*/30 * * * *", "tz":"UTC",
            "what":"Organize", "bot":"steve", "mode":"item_auto",
            "overlap":"skip", "requester":ME
        }))
        .unwrap();
        let flow_id = e
            .env
            .store()
            .write(|w| -> steve_store::Result<String> {
                let id = schedules::insert(
                    w,
                    WS,
                    ME,
                    &schedules::Fields {
                        name: "对话整理",
                        spec: &spec,
                        enabled: true,
                    },
                    &schedules::Origin::default(),
                    now,
                )
                .map_err(|e| steve_store::StoreError::Hook(e.to_string()))?;
                w.digest_packets().bind_schedule(WS, Some(&id), now)?;
                Ok(id)
            })
            .unwrap();
        (e, core, flow_id, saw_batch_before_session)
    }

    fn seed_flow_run(store: &Store, ws: &str, flow_id: &str, now: i64) -> String {
        store
            .write(|w| {
                steve_store::RunRows(w).insert(&steve_store::NewRun {
                    ws,
                    flow_id,
                    flow_version: 1,
                    trigger_kind: "event",
                    status: "running",
                    outcome_label: "",
                    error: None,
                    cursor: None,
                    context: &json!({}),
                    now,
                })
            })
            .unwrap()
    }

    #[test]
    fn create_digest_batch_is_atomic_before_session_and_closes_stale_day_parent() {
        let day1_ms = 1_796_640_000_000_i64; // 2026-12-07T10:40:00Z
        let day2_ms = day1_ms + 86_400_000; // 2026-12-08T10:40:00Z
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (e, core, flow_id, saw_before_session) = rt.block_on(setup_real_digest_env(day1_ms));
        let run_d1 = seed_flow_run(e.env.store(), WS, &flow_id, day1_ms);
        let run_d2 = seed_flow_run(e.env.store(), WS, &flow_id, day2_ms);

        let created1 = core
            .create_digest_batch(steve_core::DigestBatchCreateRequest {
                ws: WS.into(),
                flow_id: flow_id.clone(),
                flow_run_id: run_d1,
                schedule_name: "对话整理".into(),
                local_day: "2026-12-07".into(),
                mm_dd: "12-07".into(),
                what: "Organize".into(),
                planned: "2026-12-07 10:40".into(),
                last: String::new(),
                bot: "steve".into(),
                project: None,
                tag_ids: vec![],
                requester: Some(ME.into()),
                propose: false,
                accept_auto: true,
                now: day1_ms,
            })
            .unwrap();
        assert!(
            saw_before_session.load(std::sync::atomic::Ordering::SeqCst),
            "digest_batch_runs and from link must exist BEFORE start_or_fail_files starts child session"
        );
        let parent1 = e
            .env
            .store()
            .items()
            .get(&created1.parent_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            parent1.bot_id.as_deref(),
            Some("steve"),
            "container_only parent persists bot_id"
        );
        assert!(
            e.env
                .store()
                .sessions()
                .of_item(&parent1.id)
                .unwrap()
                .is_empty(),
            "container_only parent never starts a session"
        );
        let child1 = e
            .env
            .store()
            .items()
            .get(&created1.child_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(child1.accept_mode.as_deref(), Some("auto"));

        // Close day 1 child (leaving queued day-1 packet so parent1 stayed active until day 2).
        e.env
            .store()
            .write(|w| {
                steve_store::lifecycle_write_in(
                    w,
                    &created1.child_item_id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        outcome: Some("completed".into()),
                        closed_at: Some(day1_ms + 5_000),
                        ..Default::default()
                    },
                )
            })
            .unwrap();

        let created2 = core
            .create_digest_batch(steve_core::DigestBatchCreateRequest {
                ws: WS.into(),
                flow_id: flow_id.clone(),
                flow_run_id: run_d2,
                schedule_name: "对话整理".into(),
                local_day: "2026-12-08".into(),
                mm_dd: "12-08".into(),
                what: "Organize".into(),
                planned: "2026-12-08 10:40".into(),
                last: String::new(),
                bot: "steve".into(),
                project: None,
                tag_ids: vec![],
                requester: Some(ME.into()),
                propose: false,
                accept_auto: true,
                now: day2_ms,
            })
            .unwrap();
        assert_ne!(created2.parent_item_id, created1.parent_item_id);
        let stale_parent = e
            .env
            .store()
            .items()
            .get(&created1.parent_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(
            stale_parent.phase,
            steve_types::ItemPhase::Closed,
            "previous local day active parent must be closed when a new day starts"
        );
    }

    #[test]
    fn batch_close_consumer_since_is_now_and_converges_partial_fail_cancel_and_idempotent_retry() {
        let day_ms = 1_796_640_000_000_i64; // 2026-12-07T10:40:00Z
        let rt = tokio::runtime::Runtime::new().unwrap();

        // Case A: partial packet failure (done > 0, failed > 0) closes parent as completed with reason;
        // plus retrying effect_at twice produces only 1 digest_security notice & 1 progress line.
        let (e, core, flow_id, _) = rt.block_on(setup_real_digest_env(day_ms));
        let run_a = seed_flow_run(e.env.store(), WS, &flow_id, day_ms);
        let created = core
            .create_digest_batch(steve_core::DigestBatchCreateRequest {
                ws: WS.into(),
                flow_id: flow_id.clone(),
                flow_run_id: run_a,
                schedule_name: "对话整理".into(),
                local_day: "2026-12-07".into(),
                mm_dd: "12-07".into(),
                what: "Organize".into(),
                planned: "2026-12-07 10:40".into(),
                last: String::new(),
                bot: "steve".into(),
                project: None,
                tag_ids: vec![],
                requester: Some(ME.into()),
                propose: false,
                accept_auto: true,
                now: day_ms,
            })
            .unwrap();
        e.env
            .store()
            .write(|w| -> steve_store::Result<()> {
                batches_on(w).record_leased(WS, &created.child_item_id, 2, &[], day_ms + 1)?;
                batches_on(w).record_packet_done(WS, &created.child_item_id, day_ms + 2)?;
                batches_on(w).record_packet_failed(WS, &created.child_item_id, day_ms + 3)?;
                let _ = auto_outputs::insert(
                    w,
                    &steve_store::NewAutoOutput {
                        ws: WS,
                        producer_kind: steve_types::ProducerKind::Digest,
                        producer_id: &flow_id,
                        audience_kind: steve_types::AudienceKind::Owner,
                        audience_ref: Some(ME),
                        ask_kind: steve_types::AskKind::Do,
                        due: None,
                        severity: AutoOutputSeverity::SecurityExposure,
                        headline: "Plaintext token exposed",
                        source_conv: None,
                        source_message_id: Some("msg_sec"),
                        source_label: Some("#sec"),
                        source_href: None,
                        target_kind: None,
                        target_id: None,
                        parent_item_id: Some(&created.parent_item_id),
                        child_item_id: Some(&created.child_item_id),
                        dedupe_key: Some("sec:retry_test"),
                        now: day_ms + 4,
                    },
                )
                .map_err(|err| steve_store::StoreError::Hook(err.to_string()))?;
                steve_store::lifecycle_write_in(
                    w,
                    &created.child_item_id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        outcome: Some("completed".into()),
                        closed_at: Some(day_ms + 5),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();

        let consumer = BatchCloseConsumer::new(e.env.store().clone(), core.clone());
        assert_eq!(consumer.since(), Since::Now);
        let ev = closed_child_event(WS, &created.child_item_id, "completed", day_ms + 6);
        consumer.effect_at(&ev, day_ms + 6).unwrap();
        consumer.effect_at(&ev, day_ms + 7).unwrap();

        let parent = e
            .env
            .store()
            .items()
            .get(&created.parent_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(parent.phase, steve_types::ItemPhase::Closed);
        assert_eq!(parent.outcome.as_deref(), Some("completed"));
        assert_eq!(
            parent.closed_reason.as_deref(),
            Some("digest_day_drained_with_failures")
        );
        let sec_notices = e
            .env
            .store()
            .read(|r| steve_store::thread::list_notices(r, WS, 20))
            .unwrap()
            .into_iter()
            .filter(|n| n.kind == "digest_security")
            .count();
        let progress_lines = e
            .env
            .store()
            .timeline()
            .list(&created.parent_item_id)
            .unwrap()
            .into_iter()
            .filter(|t| t.kind == "progress")
            .count();
        assert_eq!(
            sec_notices, 1,
            "retry must deduplicate digest_security notices"
        );
        assert_eq!(
            progress_lines, 2,
            "retry must not add a duplicate progress timeline line (only batch_started + first batch_closed)"
        );

        // Case B: all packets failed -> parent closes failed.
        let (e_fail, core_fail, flow_fail, _) = rt.block_on(setup_real_digest_env(day_ms));
        let run_f = seed_flow_run(e_fail.env.store(), WS, &flow_fail, day_ms);
        let cf = core_fail
            .create_digest_batch(steve_core::DigestBatchCreateRequest {
                ws: WS.into(),
                flow_id: flow_fail.clone(),
                flow_run_id: run_f,
                schedule_name: "对话整理".into(),
                local_day: "2026-12-07".into(),
                mm_dd: "12-07".into(),
                what: "Organize".into(),
                planned: "2026-12-07 10:40".into(),
                last: String::new(),
                bot: "steve".into(),
                project: None,
                tag_ids: vec![],
                requester: Some(ME.into()),
                propose: false,
                accept_auto: true,
                now: day_ms,
            })
            .unwrap();
        e_fail
            .env
            .store()
            .write(|w| -> steve_store::Result<()> {
                batches_on(w).record_leased(WS, &cf.child_item_id, 1, &[], day_ms + 1)?;
                batches_on(w).record_packet_failed(WS, &cf.child_item_id, day_ms + 2)?;
                steve_store::lifecycle_write_in(
                    w,
                    &cf.child_item_id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        outcome: Some("failed".into()),
                        closed_at: Some(day_ms + 3),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();
        BatchCloseConsumer::new(e_fail.env.store().clone(), core_fail.clone())
            .effect_at(
                &closed_child_event(WS, &cf.child_item_id, "failed", day_ms + 4),
                day_ms + 4,
            )
            .unwrap();
        let pf = e_fail
            .env
            .store()
            .items()
            .get(&cf.parent_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(pf.phase, steve_types::ItemPhase::Closed);
        assert_eq!(pf.outcome.as_deref(), Some("failed"));

        // Case C: all child batches cancelled -> parent closes cancelled.
        let (e_cancel, core_cancel, flow_cancel, _) = rt.block_on(setup_real_digest_env(day_ms));
        let run_c = seed_flow_run(e_cancel.env.store(), WS, &flow_cancel, day_ms);
        let cc = core_cancel
            .create_digest_batch(steve_core::DigestBatchCreateRequest {
                ws: WS.into(),
                flow_id: flow_cancel.clone(),
                flow_run_id: run_c,
                schedule_name: "对话整理".into(),
                local_day: "2026-12-07".into(),
                mm_dd: "12-07".into(),
                what: "Organize".into(),
                planned: "2026-12-07 10:40".into(),
                last: String::new(),
                bot: "steve".into(),
                project: None,
                tag_ids: vec![],
                requester: Some(ME.into()),
                propose: false,
                accept_auto: true,
                now: day_ms,
            })
            .unwrap();
        e_cancel
            .env
            .store()
            .write(|w| {
                steve_store::lifecycle_write_in(
                    w,
                    &cc.child_item_id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        outcome: Some("cancelled".into()),
                        closed_at: Some(day_ms + 3),
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        BatchCloseConsumer::new(e_cancel.env.store().clone(), core_cancel.clone())
            .effect_at(
                &closed_child_event(WS, &cc.child_item_id, "cancelled", day_ms + 4),
                day_ms + 4,
            )
            .unwrap();
        let pc = e_cancel
            .env
            .store()
            .items()
            .get(&cc.parent_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(pc.phase, steve_types::ItemPhase::Closed);
        assert_eq!(pc.outcome.as_deref(), Some("cancelled"));
    }

    #[tokio::test]
    async fn backlog_gating_keeps_due_bound_parent_open_and_closes_on_not_due_disabled_or_unbind() {
        let day_ms = 1_796_640_000_000_i64; // 2026-12-07T10:40:00Z
        let (e, core, flow_id, _) = setup_real_digest_env(day_ms).await;
        let run_b = seed_flow_run(e.env.store(), WS, &flow_id, day_ms);
        let created = core
            .create_digest_batch(steve_core::DigestBatchCreateRequest {
                ws: WS.into(),
                flow_id: flow_id.clone(),
                flow_run_id: run_b,
                schedule_name: "对话整理".into(),
                local_day: "2026-12-07".into(),
                mm_dd: "12-07".into(),
                what: "Organize".into(),
                planned: "2026-12-07 10:40".into(),
                last: String::new(),
                bot: "steve".into(),
                project: None,
                tag_ids: vec![],
                requester: Some(ME.into()),
                propose: false,
                accept_auto: true,
                now: day_ms,
            })
            .unwrap();
        // Close child batch and insert 1 queued packet older than batching window -> due!
        e.env
            .store()
            .write(|w| -> steve_store::Result<()> {
                fixtures::configure_packet(w, WS)?;
                w.digest_packets().insert(
                    &queue::NewPacket {
                        ws: WS,
                        conv: "space:fixture",
                        seq: 1,
                        kind: "window",
                        trigger: "quiet",
                        first_id: "m",
                        last_id: "m",
                        first_at: day_ms - 600_000,
                        last_at: day_ms - 600_000,
                        count: 1,
                        priority: 1,
                        facts: &json!({}),
                        candidates: &json!([]),
                    },
                    &[],
                    day_ms - 600_000,
                )?;
                batches_on(w).record_leased(WS, &created.child_item_id, 1, &[], day_ms + 1)?;
                batches_on(w).record_packet_done(WS, &created.child_item_id, day_ms + 2)?;
                steve_store::lifecycle_write_in(
                    w,
                    &created.child_item_id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        outcome: Some("completed".into()),
                        closed_at: Some(day_ms + 3),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();
        let closed_while_due = core
            .converge_digest_parent(WS, &created.parent_item_id, false, day_ms + 5)
            .unwrap();
        assert!(
            !closed_while_due,
            "due same-day backlog keeps parent active"
        );

        // Unbind via PUT /digest/bot -> parent closes immediately despite queued packet.
        let api = routes(e.flow.clone(), Some(real_core(&e.env))).with_state(e.env.modules.clone());
        let (st, v) = call(
            &api,
            Some(&caller(WS, ME)),
            "PUT",
            "/digest/bot",
            Some(&json!({"schedule_id": null})),
        )
        .await;
        assert_eq!(st, 200, "{v}");
        let p = e
            .env
            .store()
            .items()
            .get(&created.parent_item_id)
            .unwrap()
            .unwrap();
        assert_eq!(p.phase, steve_types::ItemPhase::Closed);

        // Fresh workspace/day with non-due single packet -> closes immediately.
        let (e2, core2, flow2, _) = setup_real_digest_env(day_ms).await;
        let run_nondue = seed_flow_run(e2.env.store(), WS, &flow2, day_ms);
        let c2 = core2
            .create_digest_batch(steve_core::DigestBatchCreateRequest {
                ws: WS.into(),
                flow_id: flow2.clone(),
                flow_run_id: run_nondue,
                schedule_name: "对话整理".into(),
                local_day: "2026-12-07".into(),
                mm_dd: "12-07".into(),
                what: "Organize".into(),
                planned: "2026-12-07 10:40".into(),
                last: String::new(),
                bot: "steve".into(),
                project: None,
                tag_ids: vec![],
                requester: Some(ME.into()),
                propose: false,
                accept_auto: true,
                now: day_ms,
            })
            .unwrap();
        e2.env
            .store()
            .write(|w| -> steve_store::Result<()> {
                fixtures::configure_packet(w, WS)?;
                w.digest_packets().insert(
                    &queue::NewPacket {
                        ws: WS,
                        conv: "space:fixture",
                        seq: 2,
                        kind: "window",
                        trigger: "quiet",
                        first_id: "m2",
                        last_id: "m2",
                        first_at: day_ms,
                        last_at: day_ms,
                        count: 1,
                        priority: 1,
                        facts: &json!({}),
                        candidates: &json!([]),
                    },
                    &[],
                    day_ms,
                )?;
                steve_store::lifecycle_write_in(
                    w,
                    &c2.child_item_id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        outcome: Some("completed".into()),
                        closed_at: Some(day_ms + 3),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();
        let closed_nondue = core2
            .converge_digest_parent(WS, &c2.parent_item_id, false, day_ms + 5)
            .unwrap();
        assert!(
            closed_nondue,
            "non-due packet converges parent closed instead of sticking active"
        );

        // Midnight cross-day converges even if packet IS due.
        let (e3, core3, flow3, _) = setup_real_digest_env(day_ms).await;
        let run_mid = seed_flow_run(e3.env.store(), WS, &flow3, day_ms);
        let c3 = core3
            .create_digest_batch(steve_core::DigestBatchCreateRequest {
                ws: WS.into(),
                flow_id: flow3.clone(),
                flow_run_id: run_mid,
                schedule_name: "对话整理".into(),
                local_day: "2026-12-07".into(),
                mm_dd: "12-07".into(),
                what: "Organize".into(),
                planned: "2026-12-07 10:40".into(),
                last: String::new(),
                bot: "steve".into(),
                project: None,
                tag_ids: vec![],
                requester: Some(ME.into()),
                propose: false,
                accept_auto: true,
                now: day_ms,
            })
            .unwrap();
        e3.env
            .store()
            .write(|w| -> steve_store::Result<()> {
                fixtures::configure_packet(w, WS)?;
                w.digest_packets().insert(
                    &queue::NewPacket {
                        ws: WS,
                        conv: "space:fixture",
                        seq: 3,
                        kind: "window",
                        trigger: "quiet",
                        first_id: "m3",
                        last_id: "m3",
                        first_at: day_ms - 600_000,
                        last_at: day_ms - 600_000,
                        count: 1,
                        priority: 1,
                        facts: &json!({}),
                        candidates: &json!([]),
                    },
                    &[],
                    day_ms - 600_000,
                )?;
                steve_store::lifecycle_write_in(
                    w,
                    &c3.child_item_id,
                    &steve_store::LifecycleWrite {
                        phase: steve_types::ItemPhase::Closed,
                        outcome: Some("completed".into()),
                        closed_at: Some(day_ms + 3),
                        ..Default::default()
                    },
                )?;
                Ok(())
            })
            .unwrap();
        let closed_midnight = core3
            .converge_digest_parent(WS, &c3.parent_item_id, false, day_ms + 86_400_000)
            .unwrap();
        assert!(
            closed_midnight,
            "past local day converges parent closed even with due packet"
        );
    }
}
