//! The webhook entries: `POST /hooks/github` for the App, and the PAT
//! repository hooks that arrive on the signals route `POST /hooks/<connection_id>` and are handed
//! here by adapter.
//!
//! Unauthenticated by design, so strict and in this order:
//! 1. body ≤ 1 MiB (`Content-Length` first, then while reading), else `413`;
//! 2. `X-Hub-Signature-256` checked over the raw bytes with the right secret, in constant time;
//!    anything wrong → `401` with an empty body, and nothing written;
//! 3. `X-GitHub-Event` / `X-GitHub-Delivery` / JSON body present, else `400`;
//! 4. ≤ 120 deliveries per connection per minute, else `429`;
//! 5. a known `X-GitHub-Delivery` → `200` (redelivery, not processed again);
//! 6. `gh_deliveries(status=received)` with its source and payload, committed, and onto the queue →
//!    `202`. The work happens off the request (GitHub wants an answer within 10 seconds); its result
//!    lands on the delivery row. What a restart interrupted is still `received`: the recovery
//!    ([`GitHub::recover_deliveries`], on start and with every poll tick) queues it again.
//!
//! Before the signature is checked only reads happen: the App comes from the
//! `X-GitHub-Hook-Installation-Target-ID` header (or the payload's installation), the secret from
//! an in-memory cache filled from the vault without logging
//! ([`Vault::with_credential_unlogged`](steve_modules::vault::Vault::with_credential_unlogged)).
//! The vault's daily “used by Steve” row is written only after a signature verified with it, so a
//! forged request leaves every table as it was, cold cache or not.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use axum::body::{Body, Bytes};
use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Router};
use futures::FutureExt;
use serde_json::Value;
use steve_modules::ApiError;
use tokio::sync::{Notify, Semaphore, mpsc};
use zeroize::Zeroizing;

use steve_store::github::{Deliveries, DeliveryInput, DeliveryRow, RECEIVED};
use steve_store::outbox;

use crate::adapters::github_app::WEBHOOK_SECRET;
use crate::sync::Source;
use crate::{GitHub, Inner, signature};
use steve_store::github::AppRow;

/// Largest body accepted.
pub const BODY_LIMIT: usize = 1024 * 1024;
/// Deliveries the recovery queues per pass.
pub const RECOVER_BATCH: u64 = 200;
/// Deliveries per connection per minute (same as signals).
pub const RATE_PER_MINUTE: usize = 120;
/// The vault field of a repository hook's secret item.
pub const HOOK_SECRET_FIELD: &str = "webhook_secret";

/// `/hooks/github`, at the root (not under `/api`, no session).
pub fn routes<S: Clone + Send + Sync + 'static>(gh: GitHub) -> Router<S> {
    Router::new()
        .route(crate::manifest::HOOK_PATH, post(app_hook))
        .layer(Extension(gh))
}

/// For the signals route: is `connection_id` a connection whose hooks this module handles?
pub fn handles(adapter: &str) -> bool {
    adapter == crate::adapters::github_pat::ID
}

fn empty(code: StatusCode) -> Response {
    (code, [(header::CACHE_CONTROL, "no-store")]).into_response()
}

/// Reads at most [`BODY_LIMIT`] bytes; `Err(413)` beyond.
pub async fn read_body(headers: &HeaderMap, body: Body) -> Result<Bytes, Box<Response>> {
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > BODY_LIMIT as u64) {
        return Err(Box::new(empty(StatusCode::PAYLOAD_TOO_LARGE)));
    }
    axum::body::to_bytes(body, BODY_LIMIT)
        .await
        .map_err(|_| Box::new(empty(StatusCode::PAYLOAD_TOO_LARGE)))
}

async fn app_hook(Extension(gh): Extension<GitHub>, headers: HeaderMap, body: Body) -> Response {
    let bytes = match read_body(&headers, body).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    gh.receive_app(&headers, &bytes).await
}

/// `POST /hooks/<connection_id>` when the connection is a `github_pat` (the signals route calls
/// this; see [`handles`]). Same rules as `/hooks/github`.
pub async fn connection_hook(
    Extension(gh): Extension<GitHub>,
    Path(connection_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let bytes = match read_body(&headers, body).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    gh.receive_connection(&connection_id, &headers, &bytes)
        .await
}

fn header_str<'a>(h: &'a HeaderMap, k: &str) -> Option<&'a str> {
    h.get(k).and_then(|v| v.to_str().ok()).map(str::trim)
}

/// Delivery ids and event names: short, printable, no separators that could confuse a key.
fn token_ok(s: &str, max: usize) -> bool {
    !s.is_empty()
        && s.len() <= max
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// One job for the worker.
struct Job {
    source: Source,
    delivery_id: String,
    event: String,
    payload: Value,
    /// Queued by the recovery: processed after it was received.
    late: bool,
}

/// The delivery queue: one worker per service, started on first use, holding only a weak
/// reference so dropping the service stops it.
#[derive(Default)]
pub(crate) struct Queue {
    tasks: Mutex<tokio::task::JoinSet<()>>,
    closed: AtomicBool,
    tx: Mutex<Option<mpsc::UnboundedSender<Job>>>,
    pub(crate) pending: AtomicUsize,
    idle: Notify,
    /// Delivery ids queued or being processed, so the recovery doesn't queue one twice.
    queued: Mutex<HashSet<String>>,
}

/// The webhook contract shared by GitHub and the Hub's connection hook route.
/// The domain clock is read at each check, so replay and tests use the same time as ingestion.
pub fn hook_limiter(
    clock: Arc<dyn steve_modules::Clock>,
) -> steve_runtime::policy::Limiter<String> {
    steve_runtime::policy::Limiter::with_clock(
        steve_runtime::policy::RateLimit::Window {
            sliding: true,
            len: std::time::Duration::from_secs(60),
            max: RATE_PER_MINUTE as u32,
        },
        clock,
    )
}

impl Queue {
    pub(crate) fn spawn(
        &self,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> bool {
        let mut tasks = lock(&self.tasks);
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        while tasks.try_join_next().is_some() {}
        tasks.spawn(future);
        true
    }
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        lock(&self.tx).take();
        lock(&self.tasks).abort_all();
        lock(&self.queued).clear();
        self.pending.store(0, Ordering::SeqCst);
        self.idle.notify_waiters();
    }
}

pub(crate) struct Limiter(steve_runtime::policy::Limiter<String>);
impl Limiter {
    pub(crate) fn new(clock: Arc<dyn steve_modules::Clock>) -> Self {
        Self(hook_limiter(clock))
    }
    fn allow(&self, key: &str) -> bool {
        self.0.check(&key.to_owned()).is_ok()
    }
}

/// A cached webhook secret and whether its use has been logged in the vault yet (only after a
/// signature verified with it).
#[derive(Clone)]
struct Cached {
    secret: Zeroizing<String>,
    logged: bool,
}

/// Webhook secrets by `app:<app id>` / `item:<vault item>`. Never expire on their own; dropped
/// when the repo or App they belong to changes.
#[derive(Default)]
pub(crate) struct Secrets(Mutex<HashMap<String, Cached>>);

impl Secrets {
    fn get(&self, k: &str) -> Option<Cached> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(k)
            .cloned()
    }
    fn put(&self, k: &str, secret: Zeroizing<String>, logged: bool) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(k.into(), Cached { secret, logged });
    }
    /// Marks the use as logged; `true` if it was not yet (the caller writes the log row).
    fn mark_logged(&self, k: &str) -> bool {
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match m.get_mut(k) {
            Some(c) if !c.logged => {
                c.logged = true;
                true
            }
            _ => false,
        }
    }
    pub(crate) fn forget(&self, k: &str) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(k);
    }
}

/// Where a webhook secret lives in the vault, and who uses it (for the use log).
struct SecretRef {
    key: String,
    ws: String,
    item: String,
    field: &'static str,
    actor: String,
    purpose: &'static str,
}

fn record_webhook_metric(kind: &'static str, outcome: &'static str) {
    metrics::counter!(
        "steve_github_webhook_total",
        "kind" => kind,
        "outcome" => outcome,
    )
    .increment(1);
}

impl GitHub {
    /// `/hooks/github` after the body is read.
    pub async fn receive_app(&self, headers: &HeaderMap, body: &[u8]) -> Response {
        let Some(sig) = header_str(headers, signature::SIGNATURE_HEADER) else {
            record_webhook_metric("app", "unauthorized");
            return empty(StatusCode::UNAUTHORIZED);
        };
        let Some(app) = self.hook_app(headers, body) else {
            record_webhook_metric("app", "unauthorized");
            return empty(StatusCode::UNAUTHORIZED);
        };
        let sref = SecretRef {
            key: format!("app:{}", app.app_id),
            ws: app.workspace_id.clone(),
            item: app.credential_item.clone(),
            field: WEBHOOK_SECRET,
            actor: app.id.clone(),
            purpose: "GitHub App",
        };
        let Some(secret) = self.webhook_secret(&sref).await else {
            record_webhook_metric("app", "unavailable");
            return empty(StatusCode::SERVICE_UNAVAILABLE);
        };
        if !signature::verify(secret.as_bytes(), body, sig) {
            record_webhook_metric("app", "unauthorized");
            return empty(StatusCode::UNAUTHORIZED);
        }
        self.log_secret_use(&sref).await;
        let payload: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(_) => {
                record_webhook_metric("app", "bad_request");
                return empty(StatusCode::BAD_REQUEST);
            }
        };
        // The connection of this App's installation (for the rate limit), else the App.
        let rate_key = payload["installation"]["id"]
            .as_i64()
            .and_then(|i| {
                self.store()
                    .read(|c| {
                        steve_store::connections::app_installation_connections(
                            c,
                            &app.workspace_id,
                            app.app_id,
                            i,
                        )
                        .map_err(ApiError::from)
                    })
                    .ok()
                    .and_then(|v| v.into_iter().next())
            })
            .unwrap_or_else(|| app.id.clone());
        self.accept(
            Source::App {
                ws: app.workspace_id.clone(),
                app_id: Some(app.app_id),
            },
            &rate_key,
            headers,
            payload,
        )
    }

    /// A PAT repository hook (`/hooks/<connection_id>`) after the body is read.
    pub async fn receive_connection(
        &self,
        connection_id: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Response {
        let Some(sig) = header_str(headers, signature::SIGNATURE_HEADER) else {
            record_webhook_metric("connection", "unauthorized");
            return empty(StatusCode::UNAUTHORIZED);
        };
        let ws = match self.store().read(|c| {
            steve_store::connections::connection_kind(c, connection_id).map_err(ApiError::from)
        }) {
            Ok(Some((ws, adapter))) if handles(&adapter) => ws,
            _ => {
                record_webhook_metric("connection", "unauthorized");
                return empty(StatusCode::UNAUTHORIZED);
            }
        };
        // Which repo's secret: the payload says, but nothing is trusted until it verifies.
        let Ok(payload) = serde_json::from_slice::<Value>(body) else {
            record_webhook_metric("connection", "unauthorized");
            return empty(StatusCode::UNAUTHORIZED);
        };
        let Some(gh_id) = payload["repository"]["id"].as_i64() else {
            record_webhook_metric("connection", "unauthorized");
            return empty(StatusCode::UNAUTHORIZED);
        };
        let r = match self
            .store()
            .read(|c| steve_store::github::repo_by_gh(c, &ws, gh_id).map_err(ApiError::from))
        {
            Ok(Some(r)) if r.connection_id == connection_id => r,
            _ => {
                record_webhook_metric("connection", "unauthorized");
                return empty(StatusCode::UNAUTHORIZED);
            }
        };
        let Some(item) = r.poll_state["hook_item"].as_str().map(String::from) else {
            record_webhook_metric("connection", "unauthorized");
            return empty(StatusCode::UNAUTHORIZED);
        };
        let sref = SecretRef {
            key: format!("item:{item}"),
            ws: ws.clone(),
            item,
            field: HOOK_SECRET_FIELD,
            actor: r.id.clone(),
            purpose: "GitHub Webhook",
        };
        let Some(secret) = self.webhook_secret(&sref).await else {
            record_webhook_metric("connection", "unavailable");
            return empty(StatusCode::SERVICE_UNAVAILABLE);
        };
        if !signature::verify(secret.as_bytes(), body, sig) {
            record_webhook_metric("connection", "unauthorized");
            return empty(StatusCode::UNAUTHORIZED);
        }
        self.log_secret_use(&sref).await;
        self.accept(
            Source::Conn {
                ws,
                connection_id: connection_id.into(),
            },
            connection_id,
            headers,
            payload,
        )
    }

    /// Steps 3–6, after a valid signature.
    fn accept(
        &self,
        source: Source,
        rate_key: &str,
        headers: &HeaderMap,
        payload: Value,
    ) -> Response {
        let hook_kind = match &source {
            Source::App { .. } => "app",
            Source::Conn { .. } | Source::Poll { .. } => "connection",
        };
        let (Some(event), Some(delivery)) = (
            header_str(headers, "X-GitHub-Event").filter(|e| token_ok(e, 64)),
            header_str(headers, "X-GitHub-Delivery").filter(|d| token_ok(d, 100)),
        ) else {
            record_webhook_metric(hook_kind, "bad_request");
            return empty(StatusCode::BAD_REQUEST);
        };
        let now = self.now();
        if !self.0.limiter.allow(rate_key) {
            record_webhook_metric(hook_kind, "rate_limited");
            return empty(StatusCode::TOO_MANY_REQUESTS);
        }
        let ws = match &source {
            Source::App { ws, .. } | Source::Conn { ws, .. } => Some(ws.clone()),
            Source::Poll { .. } => None,
        };
        // the linked repo of this source, so the repo's 投递记录 shows it while it waits
        // (and an unbound repo or mismatched App never attaches to another connection's repo)
        let repo_id = match (&source, payload["repository"]["id"].as_i64()) {
            (Source::App { ws, app_id }, Some(gh_id)) => {
                let inst_conns = payload["installation"]["id"]
                    .as_i64()
                    .and_then(|i| {
                        self.store()
                            .read(|c| {
                                match app_id {
                                    Some(aid) => {
                                        steve_store::connections::app_installation_connections(
                                            c, ws, *aid, i,
                                        )
                                    }
                                    None => {
                                        steve_store::connections::installation_connections(c, ws, i)
                                    }
                                }
                                .map_err(ApiError::from)
                            })
                            .ok()
                    })
                    .unwrap_or_default();
                self.store()
                    .read(|c| steve_store::github::repo_by_gh(c, ws, gh_id).map_err(ApiError::from))
                    .ok()
                    .flatten()
                    .filter(|r| inst_conns.contains(&r.connection_id))
                    .map(|r| r.id)
            }
            (Source::Conn { ws, connection_id }, Some(gh_id)) => self
                .store()
                .read(|c| steve_store::github::repo_by_gh(c, ws, gh_id).map_err(ApiError::from))
                .ok()
                .flatten()
                .filter(|r| r.connection_id == *connection_id)
                .map(|r| r.id),
            _ => None,
        };
        let row = DeliveryRow {
            delivery_id: delivery.into(),
            workspace_id: ws,
            repo_id,
            event: event.into(),
            action: payload["action"]
                .as_str()
                .map(|a| a.chars().take(64).collect()),
            status: RECEIVED.into(),
            error: None,
            received: now,
        };
        let src = serde_json::to_string(&source).unwrap_or_default();
        let body = payload.to_string();
        let fresh = match self.store().write(|tx| {
            Deliveries::new(tx)
                .insert_delivery(&row, &src, &body)
                .map_err(ApiError::from)
        }) {
            Ok(f) => f,
            Err(e) => {
                tracing::error!(error = %e, "github delivery not recorded");
                record_webhook_metric(hook_kind, "error");
                return empty(StatusCode::INTERNAL_SERVER_ERROR);
            }
        };
        if !fresh {
            record_webhook_metric(hook_kind, "duplicate");
            return empty(StatusCode::OK);
        }
        self.enqueue(Job {
            source,
            delivery_id: row.delivery_id,
            event: row.event,
            payload,
            late: false,
        });
        record_webhook_metric(hook_kind, "accepted");
        empty(StatusCode::ACCEPTED)
    }

    fn enqueue(&self, job: Job) {
        if !lock(&self.0.queue.queued).insert(job.delivery_id.clone()) {
            return;
        }
        self.enqueue_claimed(job);
    }

    fn enqueue_claimed(&self, job: Job) {
        let q = &self.0.queue;
        let mut tx = q.tx.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed.load(Ordering::SeqCst) {
            lock(&q.queued).remove(&job.delivery_id);
            return;
        }
        q.pending.fetch_add(1, Ordering::SeqCst);
        if tx.as_ref().is_none_or(|t| t.is_closed()) {
            let (t, rx) = mpsc::unbounded_channel();
            q.spawn(worker(Arc::downgrade(&self.0), rx));
            *tx = Some(t);
        }
        if let Some(t) = tx.as_ref()
            && let Err(e) = t.send(job)
        {
            tracing::error!(delivery = %e.0.delivery_id, "github queue closed");
            self.done_one(&e.0.delivery_id);
        }
    }

    /// Marks a delivery as being processed right here (a poll applies its own inline), so the
    /// recovery doesn't queue it meanwhile. `false`: it is already queued or being processed.
    pub(crate) fn take_delivery(&self, delivery: &str) -> bool {
        lock(&self.0.queue.queued).insert(delivery.to_string())
    }

    /// The end of [`GitHub::take_delivery`].
    pub(crate) fn release_delivery(&self, delivery: &str) {
        lock(&self.0.queue.queued).remove(delivery);
    }

    fn done_one(&self, delivery: &str) {
        lock(&self.0.queue.queued).remove(delivery);
        self.settled_one();
    }

    /// One piece of work counted by [`GitHub::settle`] is over.
    pub(crate) fn settled_one(&self) {
        let q = &self.0.queue;
        if q.pending
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            == Ok(1)
        {
            q.idle.notify_waiters();
        }
    }

    /// Queues the deliveries still `received` (accepted, not processed: a restart came between)
    /// that aren't queued already. On start and with every poll tick. Returns how many.
    pub fn recover_deliveries(&self) -> usize {
        let rows = match self.store().read(|c| {
            Deliveries::new(c)
                .received_deliveries(self.now(), RECOVER_BATCH)
                .map_err(ApiError::from)
        }) {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(error = %e, "github: received deliveries not read");
                return 0;
            }
        };
        let mut n = 0;
        for DeliveryInput {
            delivery_id,
            event,
            source,
            payload,
        } in rows
        {
            let (Ok(source), Ok(payload)) = (
                serde_json::from_str::<Source>(&source),
                serde_json::from_str::<Value>(&payload),
            ) else {
                self.reject_unreadable_delivery(&delivery_id);
                continue;
            };
            if self.claim_recovered_delivery(&delivery_id).is_none() {
                continue;
            }
            self.enqueue_claimed(Job {
                source,
                delivery_id,
                event,
                payload,
                late: true,
            });
            n += 1;
        }
        n
    }

    /// Mark an input that cannot be decoded failed rather than retrying it forever.
    fn reject_unreadable_delivery(&self, delivery_id: &str) {
        // never readable: recorded as failed rather than tried forever
        let r = self.store().write(|tx| {
            Deliveries::new(tx)
                .set_delivery_result(
                    delivery_id,
                    None,
                    None,
                    "failed",
                    Some("存下的内容读不出来"),
                )
                .map_err(ApiError::from)
        });
        if let Err(e) = r {
            tracing::error!(error = %e, "github: unreadable delivery not recorded");
        }
    }

    /// Claim in memory, then recheck SQLite so a just-finished delivery cannot be queued again.
    fn claim_recovered_delivery(&self, delivery_id: &str) -> Option<()> {
        if !lock(&self.0.queue.queued).insert(delivery_id.to_string()) {
            return None;
        }
        // A worker commits `delivered` (changing status or advancing `next_at`) BEFORE
        // `done_one` removes `delivery_id` from `queued`. Re-checking SQLite after claiming
        // `queued` closes the window where `received_deliveries` read the row right before
        // the worker finished and released `queued`.
        match self.store().read(|c| {
            Deliveries::new(c)
                .delivery_due(delivery_id, self.now())
                .map_err(ApiError::from)
        }) {
            Ok(true) => {}
            Ok(false) => {
                lock(&self.0.queue.queued).remove(delivery_id);
                return None;
            }
            Err(e) => {
                tracing::error!(error = %e, delivery = %delivery_id, "github: delivery due check failed");
                lock(&self.0.queue.queued).remove(delivery_id);
                return None;
            }
        }
        Some(())
    }

    /// Waits until every accepted delivery has been processed, runs the due effects (opening,
    /// merging a PR, a comment) and delivers what they put in the outbox ([`crate::after`]) as the
    /// Hub's runners would (tests).
    pub async fn settle(&self) {
        loop {
            loop {
                let n = self.0.queue.idle.notified();
                if self.0.queue.pending.load(Ordering::SeqCst) == 0 {
                    break;
                }
                n.await;
            }
            let ran = self.run_effects().await;
            let d = Arc::new(steve_store::outbox::Dispatcher::new(vec![
                self.outbox_consumer(),
            ]));
            let store = self.store().clone();
            let pumped = tokio::task::spawn_blocking(move || {
                d.register(&store)?;
                d.pump(&store, steve_store::now())
            })
            .await;
            match pumped {
                // finishing an item may queue more work
                Ok(Ok(p)) if p.any() || ran > 0 => continue,
                Ok(Ok(_)) => return,
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "github: outbox not delivered");
                    return;
                }
                Err(e) => {
                    tracing::error!(error = %e, "github: outbox pass panicked");
                    return;
                }
            }
        }
    }

    /// Processes one delivery and records how it went ([`GitHub::delivered`]).
    async fn run_job(&self, job: Job) {
        // queued by the recovery while a worker finished it: nothing left to do
        let still = self
            .store()
            .read(|r| Deliveries::new(r).is_received(&job.delivery_id))
            .unwrap_or(false);
        if !still {
            return;
        }
        let source_kind = job.source.kind();
        let out = self
            .apply_as(
                &job.source,
                &job.event,
                &job.payload,
                job.late,
                Some(&job.delivery_id),
            )
            .await;
        self.delivered(source_kind, &job.delivery_id, &job.event, &out);
    }

    /// Records how processing a delivery went. A failure stays `received` and is tried again
    /// after a back-off ([`outbox::backoff`], by the recovery); after [`outbox::MAX_ATTEMPTS`] it
    /// is `failed` for good, its input kept to look at.
    pub(crate) fn delivered(
        &self,
        source_kind: &'static str,
        delivery: &str,
        event: &str,
        out: &crate::sync::Outcome,
    ) {
        metrics::counter!(
            "steve_github_delivery_outcome_total",
            "source" => source_kind,
            "status" => out.status,
        )
        .increment(1);
        if out.status == "failed" {
            tracing::warn!(delivery, event, error = ?out.error, "github delivery failed");
        }
        let now = self.now();
        let r = self.store().write(|tx| {
            if let (Some(ws), Some(_)) = (&out.ws, &out.repo_id) {
                crate::events::emit(tx, ws, delivery);
            }
            if out.status == "failed" {
                let n = Deliveries::new(tx).delivery_attempts(delivery)? + 1;
                if n < outbox::MAX_ATTEMPTS {
                    let why = out.error.as_deref().unwrap_or("处理失败");
                    Deliveries::new(tx).delivery_retry(delivery, why, now + outbox::backoff(n))?;
                    return Ok(());
                }
            }
            Deliveries::new(tx)
                .set_delivery_result(
                    delivery,
                    out.ws.as_deref(),
                    out.repo_id.as_deref(),
                    out.status,
                    out.error.as_deref(),
                )
                .map_err(ApiError::from)
        });
        if let Err(e) = r {
            tracing::error!(error = %e, "github delivery result not recorded");
        }
    }

    /// The App a delivery claims to be for: the hook target header, else the payload's
    /// installation (or `hook.app_id` of a ping). Reads only.
    fn hook_app(&self, headers: &HeaderMap, body: &[u8]) -> Option<AppRow> {
        let from_header = (header_str(headers, "X-GitHub-Hook-Installation-Target-Type")
            == Some("integration"))
        .then(|| header_str(headers, "X-GitHub-Hook-Installation-Target-ID"))
        .flatten()
        .and_then(|v| v.parse::<i64>().ok());
        let app_id = match from_header {
            Some(a) => a,
            None => {
                let v: Value = serde_json::from_slice(body).ok()?;
                match v["hook"]["app_id"].as_i64() {
                    Some(a) => a,
                    None => {
                        let inst = v["installation"]["id"].as_i64()?;
                        self.store()
                            .read(|c| {
                                steve_store::connections::app_of_installation(c, inst)
                                    .map_err(ApiError::from)
                            })
                            .ok()
                            .flatten()?
                    }
                }
            }
        };
        self.store()
            .read(|c| steve_store::github::app_by_app_id(c, app_id).map_err(ApiError::from))
            .ok()
            .flatten()
    }

    /// A webhook secret from the cache, else opened from the vault without logging (nothing is
    /// written before the signature is checked).
    async fn webhook_secret(&self, r: &SecretRef) -> Option<Zeroizing<String>> {
        if let Some(c) = self.0.secrets.get(&r.key) {
            return Some(c.secret);
        }
        let (gh, ws, item, field) = (self.clone(), r.ws.clone(), r.item.clone(), r.field);
        let s = tokio::task::spawn_blocking(move || {
            gh.connections()
                .vault()
                .with_credential_unlogged(&ws, &item, |c| {
                    c.text(field).map(|v| Zeroizing::new(v.to_string()))
                })
                .map_err(|e| tracing::warn!(error = %e, "github webhook secret unavailable"))
                .ok()
                .flatten()
        })
        .await
        .ok()
        .flatten()
        .filter(|v| !v.is_empty())?;
        self.0.secrets.put(&r.key, s.clone(), false);
        Some(s)
    }

    /// After a signature verified: the vault's use log, once per cached secret (the vault itself
    /// keeps it to one row per item, actor and day).
    async fn log_secret_use(&self, r: &SecretRef) {
        if !self.0.secrets.mark_logged(&r.key) {
            return;
        }
        let (gh, ws, item, actor, purpose) = (
            self.clone(),
            r.ws.clone(),
            r.item.clone(),
            r.actor.clone(),
            r.purpose,
        );
        let res = tokio::task::spawn_blocking(move || {
            gh.connections()
                .vault()
                .log_internal_use(&ws, &item, &actor, purpose)
        })
        .await;
        if !matches!(res, Ok(Ok(()))) {
            tracing::warn!("github webhook secret use not logged");
        }
    }

    /// A secret Steve just created (it is logged as created, not as used).
    pub(crate) fn remember_secret(&self, item: &str, s: Zeroizing<String>) {
        self.0.secrets.put(&format!("item:{item}"), s, false);
    }

    pub(crate) fn forget_secret(&self, item: &str) {
        self.0.secrets.forget(&format!("item:{item}"));
    }
}

/// Lanes processing deliveries at the same time.
const LANES_AT_ONCE: usize = 4;

/// The ordering domain of a job: one App installation or one PAT connection (each its own rate
/// limit). Jobs of one lane run in order; different lanes do not wait on each other.
fn lane_of(job: &Job) -> String {
    match &job.source {
        Source::App { ws, app_id } => format!(
            "app:{ws}:{}:{}",
            app_id.unwrap_or_default(),
            job.payload["installation"]["id"]
        ),
        Source::Conn { connection_id, .. } => format!("conn:{connection_id}"),
        Source::Poll { repo_id } => format!("poll:{repo_id}"),
    }
}

/// Hands each job to its lane, started on first use. Lanes live as long as the worker (there is
/// one per installation or connection, so few).
async fn worker(inner: Weak<Inner>, mut rx: mpsc::UnboundedReceiver<Job>) {
    let permits = Arc::new(Semaphore::new(LANES_AT_ONCE));
    let mut lanes: HashMap<String, mpsc::UnboundedSender<Job>> = HashMap::new();
    while let Some(job) = rx.recv().await {
        let key = lane_of(&job);
        let tx = lanes.entry(key).or_insert_with(|| {
            let (t, r) = mpsc::unbounded_channel();
            if let Some(service) = inner.upgrade() {
                service.queue.spawn(lane(inner.clone(), r, permits.clone()));
            }
            t
        });
        if let Err(e) = tx.send(job) {
            // the lane is gone (the service is being dropped): still count the job as over
            if let Some(inner) = inner.upgrade() {
                GitHub(inner).done_one(&e.0.delivery_id);
            }
        }
    }
}

/// One lane: its jobs one at a time, each while holding one of the shared permits.
async fn lane(inner: Weak<Inner>, mut rx: mpsc::UnboundedReceiver<Job>, permits: Arc<Semaphore>) {
    while let Some(job) = rx.recv().await {
        let Some(inner) = inner.upgrade() else {
            break;
        };
        let gh = GitHub(inner);
        let id = job.delivery_id.clone();
        let event = job.event.clone();
        let source_kind = job.source.kind();
        let Ok(_permit) = permits.acquire().await else {
            gh.done_one(&id);
            break;
        };
        // a panicking job must not take the lane down or leave its id queued for good; it counts
        // as a failed attempt (back-off, `failed` after MAX_ATTEMPTS) so the recovery doesn't
        // queue it again on every tick
        if AssertUnwindSafe(gh.run_job(job))
            .catch_unwind()
            .await
            .is_err()
        {
            tracing::error!(delivery = %id, "github delivery panicked");
            gh.delivered(
                source_kind,
                &id,
                &event,
                &crate::sync::Outcome {
                    status: "failed",
                    error: Some("处理时崩溃".into()),
                    ws: None,
                    repo_id: None,
                },
            );
        }
        gh.done_one(&id);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_window_table_keeps_later_hits_and_rejections_do_not_count() {
        let clock = Arc::new(steve_modules::FakeClock::new(0));
        let l = Limiter::new(clock.clone());
        for (at, count) in [(0, 60), (30_000, 60)] {
            clock.set(at);
            for _ in 0..count {
                assert!(l.allow("a"));
            }
        }
        for (at, count, allowed) in [
            (59_999, 3, false),
            (60_000, 60, true),
            (60_000, 1, false),
            (89_999, 1, false),
            (90_000, 60, true),
        ] {
            clock.set(at);
            for _ in 0..count {
                assert_eq!(l.allow("a"), allowed, "at {at}");
            }
        }
        assert!(l.allow("b"));
        clock.advance(60_000);
        assert!(l.0.is_empty());
    }

    #[test]
    fn limiter_allows_120_a_minute_per_key() {
        let clock = Arc::new(steve_modules::FakeClock::new(1000));
        let l = Limiter::new(clock.clone());
        for i in 0..RATE_PER_MINUTE {
            clock.set(1_000 + i as i64);
            assert!(l.allow("a"));
        }
        clock.set(2_000);
        assert!(!l.allow("a"));
        assert!(l.allow("b"), "keys are separate");
        clock.set(61_000);
        assert!(l.allow("a"), "the window slides");
    }

    #[test]
    fn delivery_tokens() {
        assert!(token_ok("72d3162e-cc78-11e3-81ab-4c9367dc0958", 100));
        assert!(token_ok("pull_request_review", 64));
        assert!(!token_ok("", 64));
        assert!(!token_ok("a b", 64));
        assert!(!token_ok("a:b", 64));
        assert!(!token_ok(&"a".repeat(65), 64));
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    #[tokio::test]
    async fn closing_the_delivery_owner_cancels_worker_lanes_and_rejects_new_work() {
        let q = Queue::default();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        assert!(q.spawn(async move {
            let _tx = tx;
            std::future::pending::<()>().await;
        }));
        q.close();
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), rx)
                .await
                .unwrap()
                .is_err()
        );
        assert!(!q.spawn(async { panic!("closed queue must not spawn") }));
        assert_eq!(q.pending.load(Ordering::SeqCst), 0);
    }
}
