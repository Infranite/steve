//! `GET /api/stream`: one SSE stream for everything the UI shows; clients refetch what changed.
//! Typed deliveries are encoded here after visibility filtering; the stream also adds Hono's ping
//! (`event: ping\ndata: \n\n` every 25 s).
//!
//! Resuming is opt-in. A client that sends a cursor (`?after=<epoch>:<n>`, from the snapshot's
//! `cursor` or the last `id:` it saw; or the `Last-Event-ID` header, the query wins) gets:
//! - first, every kept frame after the cursor that its workspace may see, each preceded by
//!   `id: <epoch>:<n>`, then one `{"type":"stream.gap"}` (no id): transcript chunks and drafts from the gap are
//!   not replayed, the per-session events API has them;
//! - or, when the cursor can't be continued (another epoch: the Hub restarted; ahead of the log; older than
//!   the retained window), one `id: <epoch>:<head>` + `{"type":"stream.reset"}`: refetch everything;
//! - then live frames, with an `id:` line when they are kept in the log; frames already replayed are skipped.
//!
//! Falling behind the bus replays from the last frame written (or resets). A subscriber without a cursor
//! receives `stream.reset` without an id and refetches everything. Its ordinary live frames still have no
//! `id:` lines. Pings never carry an id.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::Response;
use futures::stream::{self, Stream, StreamExt};
use serde::Deserialize;
use tokio::sync::broadcast::{
    Receiver,
    error::{RecvError, TryRecvError},
};
use tokio::time::{Instant, Interval, interval_at};

use super::{AppState, Ctx};
use crate::bus::{Bus, Cursor, Delivery, Replay};
use crate::presence::Here;
use steve_types::{BusEvent, Envelope, LiveEvent, Scoped, StreamControl};

fn is_locale_sensitive(event: &Envelope<BusEvent>) -> bool {
    match &event.event {
        BusEvent::Live(LiveEvent::Work(steve_types::WorkLiveEvent::Event { kind, .. })) => {
            kind == "system"
        }
        BusEvent::Patch(patch) => patch
            .ops
            .iter()
            .any(|op| matches!(op.view, Some(steve_types::View::Message(_)))),
        _ => false,
    }
}

pub(crate) fn encode_event_in(event: &Envelope<BusEvent>, lang: &'static str) -> Bytes {
    let json = steve_i18n::with(lang, || {
        if let BusEvent::Live(LiveEvent::Work(steve_types::WorkLiveEvent::Event { .. })) =
            &event.event
        {
            let mut slim = event.clone();
            if let BusEvent::Live(LiveEvent::Work(steve_types::WorkLiveEvent::Event {
                kind,
                data,
                ..
            })) = &mut slim.event
            {
                let mut value = serde_json::to_value(&*data).expect("transcript JSON");
                super::sessions::system_shown(kind, &mut value);
                let value = super::slim::ev_out(kind, value);
                *data = steve_types::RawJson::from_str(
                    &serde_json::to_string(&value).expect("slim JSON"),
                )
                .expect("validated JSON");
            }
            serde_json::to_string(&slim).expect("egress event")
        } else if is_locale_sensitive(event) {
            let mut localized = event.clone();
            if let BusEvent::Patch(patch) = &mut localized.event {
                for op in &mut patch.ops {
                    if let Some(steve_types::View::Message(m)) = &mut op.view {
                        crate::notify::localize_message_view(m);
                    }
                }
            }
            serde_json::to_string(&localized).expect("egress event")
        } else {
            serde_json::to_string(event).expect("egress event")
        }
    });
    Bytes::from(json)
}

/// The single JSON encoding used by SSE and the plugin boundary. No plugin declares a need for
/// full transcript payloads: both public exits use the existing SSE slimming policy, while
/// internal typed taps keep the original opaque data. Keep the transform on the API side.
pub(crate) fn encode_event(event: &Envelope<BusEvent>) -> Bytes {
    encode_event_in(event, steve_i18n::current())
}

fn frame_bytes_for(event: &Envelope<BusEvent>, lang: &'static str) -> Bytes {
    let json = encode_event_in(event, lang);
    let mut bytes = Vec::with_capacity(json.len() + 8);
    bytes.extend_from_slice(b"data: ");
    bytes.extend_from_slice(&json);
    bytes.extend_from_slice(b"\n\n");
    Bytes::from(bytes)
}

fn frame_bytes(event: &Delivery, lang: &'static str) -> Bytes {
    if !is_locale_sensitive(&event.envelope) {
        return event
            .encoded
            .get_or_init(|| frame_bytes_for(&event.envelope, lang))
            .clone();
    }
    frame_bytes_for(&event.envelope, lang)
}

enum PatchFilter {
    Unfiltered,
    Skip,
    Filtered(Envelope<BusEvent>),
}

fn filter_patch_for_user(event: &Envelope<BusEvent>, user: Option<&str>) -> PatchFilter {
    let BusEvent::Patch(patch) = &event.event else {
        return PatchFilter::Unfiltered;
    };
    let has_scoped_decision = patch.ops.iter().any(|op| {
        matches!(
            &op.view,
            Some(steve_types::View::Decision(d)) if d.owner_user.is_some()
        )
    });
    if !has_scoped_decision {
        return PatchFilter::Unfiltered;
    }
    let mut cloned = patch.clone();
    cloned.ops.retain(|op| {
        !matches!(
            &op.view,
            Some(steve_types::View::Decision(d))
                if d.owner_user.as_deref().is_some_and(|u| Some(u) != user)
        )
    });
    if cloned.ops.is_empty() {
        PatchFilter::Skip
    } else {
        PatchFilter::Filtered(Envelope {
            event: BusEvent::Patch(cloned),
            rev: event.rev,
        })
    }
}

fn frame_bytes_for_user(event: &Delivery, lang: &'static str, user: Option<&str>) -> Option<Bytes> {
    match filter_patch_for_user(&event.envelope, user) {
        PatchFilter::Unfiltered => Some(frame_bytes(event, lang)),
        PatchFilter::Skip => None,
        PatchFilter::Filtered(filtered) => Some(frame_bytes_for(&filtered, lang)),
    }
}

/// One SSE frame, encoded once at the stream boundary and shared across readers and replay.
#[derive(Debug)]
pub struct Frame {
    pub bytes: Bytes,
    pub scope: crate::bus::Scope,
    pub id: Option<u64>,
}

impl From<&Delivery> for Frame {
    fn from(event: &Delivery) -> Self {
        Self {
            bytes: frame_bytes(event, steve_i18n::current()),
            scope: event.envelope.scope(),
            id: event.id,
        }
    }
}

pub const PING_EVERY: Duration = Duration::from_secs(25);

/// How many bytes one written chunk gathers before it goes out.
const CHUNK: usize = 256 * 1024;

pub fn ping_frame() -> Bytes {
    Bytes::from_static(b"event: ping\ndata: \n\n")
}

/// Where a resumable subscriber is in the change log.
struct Resume {
    bus: Bus,
    /// every kept frame up to this id has been written or was not visible
    last: u64,
}

/// Tracks currently open SSE connections (`steve_sse_active_connections`), decrementing on drop.
struct ActiveSseGuard {
    gauge: metrics::Gauge,
}

impl ActiveSseGuard {
    fn open() -> Self {
        let gauge = metrics::gauge!("steve_sse_active_connections");
        gauge.increment(1.0);
        Self { gauge }
    }
}

impl Drop for ActiveSseGuard {
    fn drop(&mut self) {
        self.gauge.decrement(1.0);
    }
}

struct Sub {
    /// The workspace the stream shows; Hub events reach every connection.
    ws: String,
    /// Authenticated caller user id, used to enforce per-user visibility on space-scoped live
    /// events (`mode=self` private spaces). `None` fails closed on `space: Some("chan:...")`.
    user: Option<String>,
    /// Store handle used to check channel space visibility (`space_identities.owner_user`).
    store: Option<steve_store::Store>,
    lang: &'static str,
    rx: Receiver<Arc<Delivery>>,
    ping: Interval,
    /// `None`: a subscriber without a cursor (it had no state to resume from)
    resume: Option<Resume>,
    /// what to write before anything else (a replay)
    pending: Pending,
    /// the signed-in client this stream keeps online; the stream ends when it is signed out
    here: Option<Here>,
    _active: ActiveSseGuard,
}

fn space_visible_to_user(store: &steve_store::Store, ws: &str, user: &str, space_id: &str) -> bool {
    store
        .read(|r| -> steve_store::Result<bool> {
            if !steve_store::settings::user_is_member(r, ws, user)? {
                return Ok(false);
            }
            let Some(space) = steve_store::channel_spaces::rows::get_in_workspace(r, ws, space_id)?
            else {
                return Ok(false);
            };
            let receivers = steve_store::channel_spaces::registration::receivers(r, &space.id)?;
            let active_identities = steve_store::channel_spaces::rows::identities(r, &space.id)?;
            if !active_identities.is_empty() {
                let owner_by_conn: std::collections::HashMap<&str, Option<&str>> = receivers
                    .iter()
                    .map(|row| (row.connection.as_str(), row.user.as_deref()))
                    .collect();
                for id in &active_identities {
                    let owner = match owner_by_conn
                        .get(id.connection_id.as_str())
                        .copied()
                        .flatten()
                    {
                        Some(u) => Some(u.to_owned()),
                        None if id.personal => steve_store::connections::lifecycle::personal_user(
                            r,
                            ws,
                            &id.connection_id,
                        )?,
                        None => None,
                    };
                    if owner.is_none() || owner.as_deref() == Some(user) {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
            if !receivers.is_empty() {
                for row in &receivers {
                    let owner = match row.user.as_deref() {
                        Some(u) => Some(u.to_owned()),
                        None => steve_store::connections::lifecycle::personal_user(
                            r,
                            ws,
                            &row.connection,
                        )?,
                    };
                    if owner.is_none() || owner.as_deref() == Some(user) {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
            let conn_id = if !space.connection_id.is_empty() {
                Some(space.connection_id.as_str())
            } else if !space.via.is_empty() {
                Some(space.via.as_str())
            } else {
                None
            };
            match conn_id {
                Some(cid) => {
                    let owner = steve_store::connections::lifecycle::personal_user(r, ws, cid)?;
                    Ok(owner.is_none() || owner.as_deref() == Some(user))
                }
                None => Ok(false),
            }
        })
        .unwrap_or(false)
}

/// Resolves once the stream's client was signed out; never for a stream without one.
async fn kicked(here: &mut Option<Here>) {
    match here {
        Some(h) => h.kicked().await,
        None => std::future::pending().await,
    }
}

/// One queued piece of a replay.
enum Part {
    /// a replayed frame, written as `id: <epoch>:<id>` + its bytes when its chunk is built
    Frame(Arc<Delivery>, u64),
    /// bytes written as they are (the trailing gap, a reset)
    Bytes(Bytes),
}

/// A replay waiting to be written. It holds the frames the log handed out (shared `Arc`s), not copies of
/// their bytes: chunks of about [`CHUNK`] bytes are built one at a time as the stream is polled, so a resume
/// from the start of a full window costs one chunk of memory per subscriber, not the whole window.
struct Pending {
    parts: VecDeque<Part>,
    /// the bus epoch the `id:` lines carry (constant for a bus)
    epoch: Arc<str>,
    lang: &'static str,
}

impl Default for Pending {
    fn default() -> Self {
        Self {
            parts: VecDeque::new(),
            epoch: Arc::from(""),
            lang: steve_i18n::ZH_CN,
        }
    }
}

impl Pending {
    fn push(&mut self, p: Part) {
        self.parts.push_back(p);
    }

    /// The next chunk: queued parts gathered until it reaches [`CHUNK`] bytes; `None` when nothing waits.
    fn pop_front(&mut self) -> Option<Bytes> {
        let first = self.parts.pop_front()?;
        let mut buf: Vec<u8> = Vec::new();
        let mut part = Some(first);
        while let Some(p) = part.take() {
            match p {
                Part::Frame(f, id) => {
                    buf.extend_from_slice(format!("id: {}:{id}\n", self.epoch).as_bytes());
                    buf.extend_from_slice(&frame_bytes(f.as_ref(), self.lang));
                }
                Part::Bytes(b) => buf.extend_from_slice(&b),
            }
            if buf.len() >= CHUNK {
                break;
            }
            part = self.parts.pop_front();
        }
        Some(Bytes::from(buf))
    }
}

fn with_id(epoch: &str, id: u64, bytes: &[u8]) -> Vec<u8> {
    let mut b = format!("id: {epoch}:{id}\n").into_bytes();
    b.extend_from_slice(bytes);
    b
}

#[derive(Clone, Copy)]
enum FrameType {
    Patch,
    Live,
    Event,
    Control,
}

/// `steve_sse_frames_total{type}`, registered once.
fn frames_total(t: FrameType) -> &'static metrics::Counter {
    static ALL: std::sync::OnceLock<[metrics::Counter; 4]> = std::sync::OnceLock::new();
    &ALL.get_or_init(|| {
        ["patch", "live", "event", "control"]
            .map(|t| metrics::counter!("steve_sse_frames_total", "type" => t))
    })[t as usize]
}

fn gap_frame() -> &'static [u8] {
    b"data: {\"type\":\"stream.gap\"}\n\n"
}

fn reset_frame(epoch: &str, head: u64) -> Vec<u8> {
    with_id(epoch, head, b"data: {\"type\":\"stream.reset\"}\n\n")
}

impl Sub {
    /// A subscriber that continues after `after` (as sent on the wire). Subscribes before reading the log, so
    /// a frame sent in between arrives on the broadcast too and is dropped there as already replayed.
    #[cfg(test)]
    fn resumed(bus: &Bus, ws: String, after: &str) -> Sub {
        Sub::resumed_on(bus, ws, bus.subscribe(), after)
    }

    /// [`Sub::resumed`] on a receiver subscribed before this call.
    #[cfg(test)]
    fn resumed_on(bus: &Bus, ws: String, rx: Receiver<Arc<Delivery>>, after: &str) -> Sub {
        Sub::resumed_for_user_on(bus, ws, None, None, rx, after)
    }

    fn resumed_for_user(
        bus: &Bus,
        ws: String,
        user: Option<String>,
        store: Option<steve_store::Store>,
        after: &str,
    ) -> Sub {
        Sub::resumed_for_user_on(bus, ws, user, store, bus.subscribe(), after)
    }

    fn resumed_for_user_on(
        bus: &Bus,
        ws: String,
        user: Option<String>,
        store: Option<steve_store::Store>,
        rx: Receiver<Arc<Delivery>>,
        after: &str,
    ) -> Sub {
        let replay = bus.replay_from(after);
        let lang = steve_i18n::current();
        let mut sub = Sub {
            ws,
            user,
            store,
            lang,
            here: None,
            rx,
            ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
            resume: Some(Resume {
                bus: bus.clone(),
                last: 0,
            }),
            pending: Pending {
                lang,
                ..Pending::default()
            },
            _active: ActiveSseGuard::open(),
        };
        sub.write_replay(replay);
        sub
    }

    fn can_see(&self, f: &Delivery) -> bool {
        if !f.visible_to(&self.ws) {
            return false;
        }
        if let Some(space_id) = f.channel_space_id() {
            let (Some(user), Some(store)) = (self.user.as_deref(), self.store.as_ref()) else {
                return false;
            };
            return space_visible_to_user(store, &self.ws, user, space_id);
        }
        true
    }

    /// Queues what a replay found and moves the cursor to its head.
    fn write_replay(&mut self, replay: Replay) {
        let Some(r) = self.resume.as_mut() else {
            return;
        };
        let last = r.last;
        let epoch_changed = *self.pending.epoch != *r.bus.epoch();
        if epoch_changed {
            self.pending.epoch = r.bus.epoch().into();
        }
        match replay {
            Replay::Frames { frames, head } => {
                // Keep typed Arcs; encode only a chunk at a time in `Pending::pop_front`.
                for f in frames {
                    let Some(id) = f.id else { continue };
                    if id <= last || !self.can_see(&f) {
                        continue;
                    }
                    match filter_patch_for_user(&f.envelope, self.user.as_deref()) {
                        PatchFilter::Unfiltered => self.pending.push(Part::Frame(f, id)),
                        PatchFilter::Skip => continue,
                        PatchFilter::Filtered(filtered) => {
                            let bytes = frame_bytes_for(&filtered, self.lang);
                            let epoch = self.pending.epoch.as_ref().to_owned();
                            self.pending
                                .push(Part::Bytes(Bytes::from(with_id(&epoch, id, &bytes))));
                        }
                    }
                }
                self.pending
                    .push(Part::Bytes(Bytes::from_static(gap_frame())));
                frames_total(FrameType::Control).increment(1);
                if let Some(r) = self.resume.as_mut() {
                    r.last = r.last.max(head);
                }
            }
            Replay::Reset { head } => {
                let frame = reset_frame(r.bus.epoch(), head);
                self.pending.push(Part::Bytes(Bytes::from(frame)));
                frames_total(FrameType::Control).increment(1);
                if let Some(r) = self.resume.as_mut() {
                    r.last = head;
                }
            }
        }
    }

    /// Fell behind the bus: a resumable subscriber continues from the log, a cursorless one is told to refetch.
    fn lagged(&mut self) -> Option<Bytes> {
        crate::metrics::once!(counter "steve_sse_lagged_total").increment(1);
        match &self.resume {
            Some(r) => {
                let replay = r.bus.replay(&Cursor {
                    epoch: r.bus.epoch().to_string(),
                    n: r.last,
                });
                self.write_replay(replay);
                None
            }
            None => Some(self.resync_frame()),
        }
    }

    /// The bytes `f` goes out as on this stream, or `None` when it is not for this subscriber or was
    /// already written.
    fn take(&mut self, f: &Delivery) -> Option<Bytes> {
        let visible = self.can_see(f);
        let bytes = match (self.resume.as_mut(), f.id) {
            (Some(r), Some(id)) => {
                if id <= r.last {
                    return None;
                }
                r.last = id;
                if !visible {
                    return None;
                }
                let raw = frame_bytes_for_user(f, self.lang, self.user.as_deref())?;
                Bytes::from(with_id(r.bus.epoch(), id, &raw))
            }
            _ => {
                if !visible {
                    return None;
                }
                frame_bytes_for_user(f, self.lang, self.user.as_deref())?
            }
        };
        // a live frame on its way out: from its publish after commit to here
        frames_total(match &f.envelope.event {
            BusEvent::Patch(_) => FrameType::Patch,
            BusEvent::Live(_) => FrameType::Live,
            BusEvent::Domain(_) => FrameType::Event,
        })
        .increment(1);
        crate::metrics::once!(histogram "steve_sse_delivery_seconds")
            .record(f.published.elapsed().as_secs_f64());
        Some(bytes)
    }

    /// The frame plus whatever else is already waiting, as one chunk: under load this turns thousands of
    /// small writes per second into a few larger ones. Frame boundaries (`\n\n`) are unchanged.
    fn coalesce(&mut self, first: Bytes) -> Bytes {
        let mut buf: Option<Vec<u8>> = None;
        // Bound work as well as bytes: a busy unrelated workspace must not starve ping/resync.
        for _ in 0..1024 {
            match self.rx.try_recv() {
                Ok(f) => {
                    let Some(more) = self.take(&f) else { continue };
                    crate::metrics::once!(counter "steve_sse_coalesced_frames_total").increment(1);
                    let b = buf.get_or_insert_with(|| first.to_vec());
                    b.extend_from_slice(&more);
                    if b.len() >= CHUNK {
                        break;
                    }
                }
                Err(TryRecvError::Lagged(n)) => {
                    tracing::warn!("sse subscriber lagged by {n} events while coalescing");
                    if let Some(more) = self.lagged() {
                        buf.get_or_insert_with(|| first.to_vec())
                            .extend_from_slice(&more);
                    }
                    break;
                }
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        match buf {
            Some(b) => Bytes::from(b),
            None => first,
        }
    }

    fn resync_frame(&self) -> Bytes {
        frames_total(FrameType::Control).increment(1);
        let json = serde_json::to_string(&StreamControl::Reset).expect("stream control serializes");
        Bytes::from(format!("data: {json}\n\n"))
    }

    async fn next(mut self) -> Option<(Result<Bytes, Infallible>, Sub)> {
        loop {
            if let Some(b) = self.pending.pop_front() {
                return Some((Ok(b), self));
            }
            tokio::select! {
                // signed out: the stream ends, and the page's reconnect is refused
                _ = kicked(&mut self.here) => return None,
                _ = self.ping.tick() => return Some((Ok(ping_frame()), self)),
                got = self.rx.recv() => match got {
                    Ok(f) => {
                        if let Some(b) = self.take(&f) {
                            return Some((Ok(self.coalesce(b)), self));
                        }
                    }
                    // fell behind the bus: replay from the log, or ask the web to refetch everything
                    Err(RecvError::Lagged(n)) => {
                        tracing::warn!("sse subscriber lagged by {n} events");
                        if let Some(b) = self.lagged() {
                            return Some((Ok(b), self));
                        }
                    }
                    Err(RecvError::Closed) => return None,
                },
            }
        }
    }
}

/// The SSE byte stream for one subscriber in workspace `ws`; `after` is the cursor to resume from (`None`:
/// live frames only, without ids).
pub fn events(
    st: &AppState,
    ws: String,
    here: Option<Here>,
    after: Option<String>,
) -> impl Stream<Item = Result<Bytes, Infallible>> + Send + use<> {
    events_for_user(st, ws, None, None, here, after)
}

fn events_for_user(
    st: &AppState,
    ws: String,
    user: Option<String>,
    store: Option<steve_store::Store>,
    here: Option<Here>,
    after: Option<String>,
) -> impl Stream<Item = Result<Bytes, Infallible>> + Send + use<> {
    let lang = steve_i18n::current();
    let mut sub = match after {
        Some(a) => Sub::resumed_for_user(&st.bus, ws, user, store, &a),
        None => Sub {
            rx: st.bus.subscribe(),
            ws,
            user,
            store,
            lang,
            ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
            resume: None,
            pending: Pending {
                lang,
                ..Pending::default()
            },
            here: None,
            _active: ActiveSseGuard::open(),
        },
    };
    sub.here = here;
    stream::unfold(sub, Sub::next).inspect(|chunk| {
        if let Ok(b) = chunk {
            crate::metrics::once!(counter "steve_sse_bytes_total").increment(b.len() as u64);
        }
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct StreamQuery {
    after: Option<String>,
}

/// The cursor a request resumes from: `?after=` wins over `Last-Event-ID`; empty means none.
fn cursor_of(q: &StreamQuery, h: &HeaderMap) -> Option<String> {
    let header = h
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    q.after
        .clone()
        .filter(|a| !a.trim().is_empty())
        .or(header.filter(|a| !a.trim().is_empty()))
}

pub async fn stream(
    State(st): State<AppState>,
    Extension(c): Extension<Ctx>,
    Query(q): Query<StreamQuery>,
    headers: HeaderMap,
) -> Response {
    let after = cursor_of(&q, &headers);
    // a signed-in client is online while this stream is open (G6)
    let store = st.modules.as_ref().map(|m| &m.store);
    let here = c
        .client
        .as_ref()
        .map(|cl| st.presence.enter(store, &cl.id, &c.me));
    let mut res = Response::new(Body::from_stream(events_for_user(
        &st,
        c.ws,
        Some(c.me),
        store.cloned(),
        here,
        after,
    )));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/event-stream"),
    );
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache"),
    );
    h.insert(
        header::CONNECTION,
        header::HeaderValue::from_static("keep-alive"),
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Scope;

    fn delivery(scope: Scope) -> Arc<Delivery> {
        let event: BusEvent = match scope {
            Scope::Ws(ws) => steve_types::ConfigEvent::Project { id: "p".into(), ws }.into(),
            Scope::Hub => steve_types::DevicesEvent::Device { id: "d".into() }.into(),
        };
        Arc::new(Delivery {
            envelope: Arc::new(Envelope {
                event,
                rev: steve_types::Rev(1),
            }),
            id: None,
            encoded: Default::default(),
            published: std::time::Instant::now(),
        })
    }

    #[tokio::test]
    async fn visible_connections_and_replay_share_one_lazy_encoding() {
        let events: [BusEvent; 4] = [
            steve_types::ConfigEvent::Project {
                id: "item".into(),
                ws: "a".into(),
            }
            .into(),
            steve_types::WorkLiveEvent::Event {
                session_id: "s".into(),
                seq: steve_types::Seq(1),
                kind: "tool".into(),
                data: steve_types::RawJson::from_str(
                    &serde_json::json!({"tool": {"id": "t1", "result": [{"type": "text", "text": "x".repeat(5000)}]}}).to_string(),
                )
                .unwrap(),
                ws: "a".into(),
            }
            .into(),
            steve_types::DevicesEvent::Node {
                id: "node".into(),
                user: "owner".into(),
            }
            .into(),
            steve_types::DevicesEvent::Client {
                id: "client".into(),
                user: "owner".into(),
            }
            .into(),
        ];
        for event in events {
            let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            )));
            let start = bus.cursor();
            let subscriber = |ws: &str| Sub {
                ws: ws.into(),
                user: None,
                store: None,
                lang: steve_i18n::ZH_CN,
                here: None,
                rx: bus.subscribe(),
                ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
                resume: None,
                pending: Pending::default(),
                _active: ActiveSseGuard::open(),
            };
            let second_ws = if event.scope() == Scope::Hub {
                "b"
            } else {
                "a"
            };
            let (first, second) = (subscriber("a"), subscriber(second_ws));
            let mut watch = bus.subscribe();
            bus.publish(event);
            let delivery = tokio::time::timeout(Duration::from_secs(5), watch.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                delivery.encoded.get().is_none(),
                "publication must not encode"
            );
            let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(first.next(), second.next())
            })
            .await
            .unwrap();
            let first = first.unwrap().0.unwrap();
            let second = second.unwrap().0.unwrap();
            // Both real connections receive the same allocation, rather than separately encoded copies.
            assert_eq!(first.as_ptr(), second.as_ptr());
            assert_eq!(first.as_ptr(), delivery.encoded.get().unwrap().as_ptr());
            if delivery.id.is_some() {
                let Replay::Frames { frames, .. } = bus.replay(&start) else {
                    panic!("retained event must be replayable");
                };
                assert_eq!(frames.len(), 1);
                assert!(Arc::ptr_eq(&frames[0], &delivery));
                assert_eq!(
                    Frame::from(frames[0].as_ref()).bytes.as_ptr(),
                    first.as_ptr()
                );
            }
        }
    }

    #[tokio::test]
    async fn signing_out_closes_only_that_clients_streams_after_hub_notifications() {
        let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
            Default::default(),
        )));
        let presence = Arc::new(crate::presence::Presence::default());
        let subscriber = |client: &str, ws: &str| Sub {
            ws: ws.into(),
            user: None,
            store: None,
            lang: steve_i18n::ZH_CN,
            here: Some(presence.enter(None, client, "owner")),
            rx: bus.subscribe(),
            ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
            resume: None,
            pending: Pending::default(),
            _active: ActiveSseGuard::open(),
        };
        let (first, second, other) = (
            subscriber("client-a", "a"),
            subscriber("client-a", "b"),
            subscriber("client-b", "c"),
        );
        bus.publish(steve_types::DevicesEvent::Client {
            id: "client-a".into(),
            user: "owner".into(),
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let (first, second, other) = tokio::join!(first.next(), second.next(), other.next());
            let first = first.unwrap().1;
            let second = second.unwrap().1;
            let other = other.unwrap().1;
            assert!(presence.kick(None, "client-a"));
            assert!(first.next().await.is_none());
            assert!(second.next().await.is_none());
            bus.publish(steve_types::DevicesEvent::Node {
                id: "node".into(),
                user: "owner".into(),
            });
            let bytes = other.next().await.unwrap().0.unwrap();
            assert!(
                std::str::from_utf8(&bytes)
                    .unwrap()
                    .contains("\"type\":\"node\"")
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn coalescing_lag_emits_reset_and_keeps_surviving_frames() {
        let (tx, rx) = tokio::sync::broadcast::channel(2);
        let mut sub = Sub {
            ws: "private-a".into(),
            user: None,
            store: None,
            lang: steve_i18n::ZH_CN,
            here: None,
            rx,
            ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
            resume: None,
            pending: Pending::default(),
            _active: ActiveSseGuard::open(),
        };
        tx.send(delivery(Scope::Hub)).unwrap();
        let first = Frame::from(sub.rx.recv().await.unwrap().as_ref()).bytes;
        for _ in 0..4 {
            tx.send(delivery(Scope::Ws("private-a".into()))).unwrap();
        }
        let out = sub.coalesce(first);
        let out = std::str::from_utf8(&out).unwrap();
        assert!(out.contains("\"type\":\"stream.reset\""));
        assert!(sub.rx.try_recv().is_ok());
    }

    #[tokio::test]
    async fn coalescing_does_not_include_other_workspaces() {
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        let first = Frame::from(delivery(Scope::Ws("a".into())).as_ref());
        let mut sub = Sub {
            ws: "a".into(),
            user: None,
            store: None,
            lang: steve_i18n::ZH_CN,
            here: None,
            rx,
            ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
            resume: None,
            pending: Pending::default(),
            _active: ActiveSseGuard::open(),
        };
        tx.send(delivery(Scope::Ws("b".into()))).unwrap();
        assert_eq!(sub.coalesce(first.bytes.clone()), first.bytes);
    }

    mod resume {
        use super::super::*;

        async fn sent(rx: &mut Receiver<Arc<Delivery>>, n: usize) -> Vec<Arc<Delivery>> {
            let mut out = vec![];
            for _ in 0..n {
                out.push(
                    tokio::time::timeout(Duration::from_secs(10), rx.recv())
                        .await
                        .expect("in time")
                        .expect("frame"),
                );
            }
            out
        }

        /// What `next` would write, without waiting for pings: the queued replay, then everything waiting.
        fn drain(sub: &mut Sub) -> String {
            let mut out: Vec<u8> = vec![];
            loop {
                if let Some(b) = sub.pending.pop_front() {
                    out.extend_from_slice(&b);
                    continue;
                }
                match sub.rx.try_recv() {
                    Ok(f) => {
                        if let Some(b) = sub.take(&f) {
                            out.extend_from_slice(&sub.coalesce(b));
                        }
                    }
                    Err(TryRecvError::Lagged(_)) => {
                        if let Some(b) = sub.lagged() {
                            out.extend_from_slice(&b);
                        }
                    }
                    Err(_) => break,
                }
            }
            String::from_utf8(out).expect("utf8")
        }

        fn project(bus: &Bus, id: &str) {
            bus.publish(steve_types::ConfigEvent::Project {
                id: id.into(),
                ws: "a".into(),
            });
        }
        fn in_ws(bus: &Bus, id: &str, ws: &str) {
            bus.publish(steve_types::ConfigEvent::Project {
                id: id.into(),
                ws: ws.into(),
            });
        }

        #[tokio::test]
        async fn cursorless_frames_keep_scoped_payload_without_cursor_lines() {
            let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            )));
            let mut sub = Sub {
                ws: "a".into(),
                user: None,
                store: None,
                lang: steve_i18n::ZH_CN,
                here: None,
                rx: bus.subscribe(),
                ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
                resume: None,
                pending: Pending::default(),
                _active: ActiveSseGuard::open(),
            };
            let mut watch = bus.subscribe();
            project(&bus, "ST-1");
            in_ws(&bus, "p", "b");
            sent(&mut watch, 2).await;
            assert_eq!(
                drain(&mut sub),
                "data: {\"type\":\"project\",\"id\":\"ST-1\",\"ws\":\"a\",\"rev\":1}\n\n"
            );
        }

        #[tokio::test]
        async fn resume_replays_only_later_visible_frames_then_a_gap() {
            let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            )));
            let mut watch = bus.subscribe();
            project(&bus, "ST-1");
            sent(&mut watch, 1).await;
            let c = bus.cursor();
            project(&bus, "ST-2");
            in_ws(&bus, "secret", "b");
            in_ws(&bus, "mine", "a");
            sent(&mut watch, 3).await;
            let e = bus.epoch().to_string();
            let mut sub = Sub::resumed(&bus, "a".into(), &c.to_string());
            let out = drain(&mut sub);
            assert_eq!(
                out,
                format!(
                    "id: {e}:{}\ndata: {{\"type\":\"project\",\"id\":\"ST-2\",\"ws\":\"a\",\"rev\":2}}\n\n\
                     id: {e}:{}\ndata: {{\"type\":\"project\",\"id\":\"mine\",\"ws\":\"a\",\"rev\":4}}\n\n\
                     data: {{\"type\":\"stream.gap\"}}\n\n",
                    c.n + 1,
                    c.n + 3
                )
            );
            // live frames carry their id; frames without one go out as they are
            project(&bus, "ST-3");
            bus.publish(steve_types::WorkLiveEvent::SteveDraft {
                ws: "a".into(),
                space: None,
                mid: "m".into(),
                thought: "".into(),
                text: "x".into(),
            });
            sent(&mut watch, 2).await;
            assert_eq!(
                drain(&mut sub),
                format!(
                    "id: {e}:{}\ndata: {{\"type\":\"project\",\"id\":\"ST-3\",\"ws\":\"a\",\"rev\":5}}\n\n\
                     data: {{\"type\":\"steve.draft\",\"ws\":\"a\",\"mid\":\"m\",\"thought\":\"\",\"text\":\"x\",\"rev\":5}}\n\n",
                    c.n + 4
                )
            );
        }

        #[tokio::test]
        async fn a_frame_sent_between_subscribe_and_replay_arrives_once() {
            let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            )));
            let c = bus.cursor();
            let rx = bus.subscribe();
            let mut watch = bus.subscribe();
            project(&bus, "ST-1");
            sent(&mut watch, 1).await;
            // ST-1 is now both waiting on `rx` and in the log the replay reads
            let mut sub = Sub::resumed_on(&bus, "a".into(), rx, &c.to_string());
            let out = drain(&mut sub);
            assert_eq!(out.matches("ST-1").count(), 1, "{out}");
            assert!(
                out.ends_with("data: {\"type\":\"stream.gap\"}\n\n"),
                "{out}"
            );
        }

        #[tokio::test]
        async fn a_stale_epoch_or_evicted_cursor_resets_once_at_the_head() {
            let bus = Bus::with_window(2, usize::MAX);
            let mut watch = bus.subscribe();
            for i in 0..4 {
                project(&bus, &format!("ST-{i}"));
            }
            sent(&mut watch, 4).await;
            let e = bus.epoch().to_string();
            let head = bus.cursor().n;
            for after in [
                format!("ep_other:{head}"),
                format!("{e}:1"),
                format!("{e}:{}", head + 5),
                "garbage".to_string(),
            ] {
                let mut sub = Sub::resumed(&bus, "a".into(), &after);
                assert_eq!(
                    drain(&mut sub),
                    format!("id: {e}:{head}\ndata: {{\"type\":\"stream.reset\"}}\n\n"),
                    "{after}"
                );
                if after == "garbage" {
                    // later frames continue after the head, no second reset
                    project(&bus, "ST-9");
                    sent(&mut watch, 1).await;
                    let out = drain(&mut sub);
                    assert_eq!(
                        out,
                        format!(
                            "id: {e}:{}\ndata: {{\"type\":\"project\",\"id\":\"ST-9\",\"ws\":\"a\",\"rev\":5}}\n\n",
                            head + 1
                        )
                    );
                }
            }
        }

        #[tokio::test]
        async fn lag_replays_from_the_log_instead_of_a_workspace_frame() {
            let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            )));
            let mut watch = bus.subscribe();
            let c = bus.cursor();
            for i in 0..5 {
                project(&bus, &format!("ST-{i}"));
            }
            let frames = sent(&mut watch, 5).await;
            // a receiver that holds two frames: feeding it five makes it lag
            let (tx, rx) = tokio::sync::broadcast::channel(2);
            for f in frames {
                tx.send(f).unwrap();
            }
            let mut sub = Sub {
                ws: "a".into(),
                user: None,
                store: None,
                lang: steve_i18n::ZH_CN,
                here: None,
                rx,
                ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
                resume: Some(Resume {
                    bus: bus.clone(),
                    last: c.n,
                }),
                pending: Pending::default(),
                _active: ActiveSseGuard::open(),
            };
            let out = drain(&mut sub);
            assert!(!out.contains("\"type\":\"workspace\""), "{out}");
            for i in 0..5 {
                assert_eq!(out.matches(&format!("\"ST-{i}\"")).count(), 1, "{out}");
            }
            assert_eq!(out.matches("id: ").count(), 5, "{out}");
            assert!(
                out.ends_with("data: {\"type\":\"stream.gap\"}\n\n"),
                "{out}"
            );
        }

        #[tokio::test]
        async fn a_large_replay_is_queued_as_shared_frames_and_written_chunk_by_chunk() {
            let bus = Bus::with_window(64, usize::MAX);
            let mut watch = bus.subscribe();
            let c = bus.cursor();
            let big = "x".repeat(100 * 1024);
            for i in 0..40 {
                in_ws(&bus, &format!("{i}-{big}"), "a");
            }
            let frames = sent(&mut watch, 40).await;
            let mut sub = Sub::resumed(&bus, "a".into(), &c.to_string());
            // resuming copies no frame bytes: the queue holds the bus's own Arcs
            let queued: Vec<&Arc<Delivery>> = sub
                .pending
                .parts
                .iter()
                .filter_map(|p| match p {
                    Part::Frame(f, _) => Some(f),
                    Part::Bytes(_) => None,
                })
                .collect();
            assert_eq!(queued.len(), 40);
            for (q, f) in queued.iter().zip(&frames) {
                assert!(Arc::ptr_eq(q, f));
            }
            // chunks are built one at a time, each about CHUNK bytes
            let e = bus.epoch().to_string();
            let mut out: Vec<u8> = vec![];
            let mut chunks = 0;
            while let Some(b) = sub.pending.pop_front() {
                assert!(b.len() < CHUNK + 110 * 1024, "{}", b.len());
                out.extend_from_slice(&b);
                chunks += 1;
            }
            assert!(chunks > 10, "{chunks}");
            let mut want: Vec<u8> = vec![];
            for f in &frames {
                want.extend_from_slice(&with_id(&e, f.id.unwrap(), &Frame::from(f.as_ref()).bytes));
            }
            want.extend_from_slice(gap_frame());
            assert!(out == want, "replayed bytes differ");
        }

        #[tokio::test]
        async fn replay_byte_limit_matches_encoded_utf8_and_escaped_frames_exactly() {
            let id = "quoted\"\n😀";
            let expected = format!(
                "data: {{\"type\":\"project\",\"id\":{},\"ws\":\"a\",\"rev\":1}}\n\n",
                serde_json::to_string(id).unwrap()
            );
            for (budget, kept) in [(expected.len() * 2, 2), (expected.len() * 2 - 1, 1)] {
                let bus = Bus::with_window(10, budget);
                let mut watch = bus.subscribe();
                let start = bus.cursor();
                project(&bus, id);
                project(&bus, id);
                let deliveries = sent(&mut watch, 2).await;
                assert_eq!(
                    Frame::from(deliveries[0].as_ref()).bytes.as_ref(),
                    expected.as_bytes()
                );
                match bus.replay(&Cursor {
                    epoch: bus.epoch().into(),
                    n: 1,
                }) {
                    Replay::Frames { frames, .. } => assert_eq!(frames.len(), 1),
                    _ => panic!("the newest frame must remain"),
                }
                assert_eq!(
                    matches!(bus.replay(&start), Replay::Frames { .. }),
                    kept == 2
                );
            }
        }

        #[tokio::test]
        async fn pings_carry_no_id_and_do_not_move_the_cursor() {
            let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            )));
            let mut sub = Sub::resumed(&bus, "a".into(), &bus.cursor().to_string());
            sub.ping = interval_at(Instant::now(), PING_EVERY);
            assert_eq!(drain(&mut sub), "data: {\"type\":\"stream.gap\"}\n\n");
            let last = sub.resume.as_ref().map(|r| r.last);
            let (b, sub) = sub.next().await.expect("ping");
            let b = b.unwrap();
            assert_eq!(b, ping_frame());
            assert!(!std::str::from_utf8(&b).unwrap().contains("id:"));
            assert_eq!(sub.resume.as_ref().map(|r| r.last), last);
        }

        #[test]
        fn the_query_cursor_wins_over_last_event_id() {
            let mut h = HeaderMap::new();
            h.insert("last-event-id", "ep_x:3".parse().unwrap());
            let q = |a: Option<&str>| StreamQuery {
                after: a.map(str::to_string),
            };
            assert_eq!(cursor_of(&q(Some("ep_y:4")), &h).as_deref(), Some("ep_y:4"));
            assert_eq!(cursor_of(&q(None), &h).as_deref(), Some("ep_x:3"));
            assert_eq!(cursor_of(&q(Some("")), &h).as_deref(), Some("ep_x:3"));
            assert_eq!(cursor_of(&q(None), &HeaderMap::new()), None);
        }

        #[test]
        fn active_sse_guard_tracks_open_and_closed_streams() {
            let recorder = crate::metrics::test_recorder();
            let handle = recorder.handle();
            metrics::with_local_recorder(&recorder, || {
                let first = ActiveSseGuard::open();
                let second = ActiveSseGuard::open();
                assert!(
                    handle
                        .render()
                        .lines()
                        .any(|l| l == "steve_sse_active_connections 2"),
                    "{}",
                    handle.render()
                );
                drop(first);
                assert!(
                    handle
                        .render()
                        .lines()
                        .any(|l| l == "steve_sse_active_connections 1"),
                    "{}",
                    handle.render()
                );
                drop(second);
                assert!(
                    handle
                        .render()
                        .lines()
                        .any(|l| l == "steve_sse_active_connections 0"),
                    "{}",
                    handle.render()
                );
            });
        }

        #[tokio::test]
        async fn system_event_parked_follows_subscriber_language() {
            let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            )));
            let mut sub_zh = steve_i18n::scope(steve_i18n::ZH_CN, async {
                Sub {
                    ws: "a".into(),
                    user: None,
                    store: None,
                    lang: steve_i18n::current(),
                    here: None,
                    rx: bus.subscribe(),
                    ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
                    resume: None,
                    pending: Pending::default(),
                    _active: ActiveSseGuard::open(),
                }
            })
            .await;
            let mut sub_en = steve_i18n::scope(steve_i18n::EN, async {
                Sub {
                    ws: "a".into(),
                    user: None,
                    store: None,
                    lang: steve_i18n::current(),
                    here: None,
                    rx: bus.subscribe(),
                    ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
                    resume: None,
                    pending: Pending::default(),
                    _active: ActiveSseGuard::open(),
                }
            })
            .await;
            let mut watch = bus.subscribe();
            bus.publish(steve_types::WorkLiveEvent::Event {
                session_id: "s1".into(),
                seq: steve_types::Seq(1),
                kind: "system".into(),
                data: steve_types::RawJson::from_str(
                    &serde_json::json!({ "parked": true, "text": "raw english" }).to_string(),
                )
                .unwrap(),
                ws: "a".into(),
            });
            let d = sent(&mut watch, 1).await.pop().unwrap();
            let zh = drain(&mut sub_zh);
            let en = drain(&mut sub_en);
            assert!(
                d.encoded.get().is_none(),
                "locale-sensitive system events must not share encoded cache"
            );
            assert!(zh.contains("该会话绑定的 Node 当前不可用"), "{zh}");
            assert!(
                en.contains("bound to a Node, but its Node is unavailable"),
                "{en}"
            );
        }

        #[tokio::test]
        async fn message_view_patch_notice_follows_subscriber_language() {
            let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            )));
            let mut sub_zh = Sub {
                ws: "a".into(),
                user: None,
                store: None,
                lang: steve_i18n::ZH_CN,
                here: None,
                rx: bus.subscribe(),
                ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
                resume: None,
                pending: Pending::default(),
                _active: ActiveSseGuard::open(),
            };
            let mut sub_en = Sub {
                ws: "a".into(),
                user: None,
                store: None,
                lang: steve_i18n::EN,
                here: None,
                rx: bus.subscribe(),
                ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
                resume: None,
                pending: Pending::default(),
                _active: ActiveSseGuard::open(),
            };
            let mut watch = bus.subscribe();
            let view = steve_types::MessageView {
                id: "m1".to_string().into(),
                ws: "a".to_string().into(),
                author: "steve".into(),
                text: "stored fallback".into(),
                item_id: None,
                created: steve_types::Millis(10),
                meta: steve_types::RawJson::from_str(
                    &serde_json::json!({
                        "notice": {
                            "kind": "system",
                            "level": "fail",
                            "ref": "n1",
                            "code": "hub.notice.outbox_dead",
                            "params": { "consumer": "work", "topic": "work.item.done", "why": "boom" }
                        }
                    })
                    .to_string(),
                )
                .unwrap(),
            };
            bus.publish_patch(
                steve_types::Patch::new(
                    "a".to_string().into(),
                    vec![steve_types::PatchOp {
                        kind: steve_types::ViewKind::Message,
                        op: steve_types::Op::Upsert,
                        id: "m1".into(),
                        view: Some(steve_types::View::Message(view)),
                    }],
                ),
                steve_types::Rev(1),
            );
            let d = sent(&mut watch, 1).await.pop().unwrap();
            let zh = drain(&mut sub_zh);
            let en = drain(&mut sub_en);
            assert!(
                d.encoded.get().is_none(),
                "locale-sensitive MessageView patches must not share encoded cache"
            );
            assert!(zh.contains("后台投递 work"), "{zh}");
            assert!(en.contains("Background delivery work"), "{en}");
        }

        #[tokio::test]
        async fn private_self_mode_channel_live_events_are_isolated_per_owner() {
            let dir = tempfile::tempdir().unwrap();
            let store = steve_store::Store::open(
                dir.path().join("steve.sqlite3"),
                steve_store::NoPublisher,
            )
            .unwrap();
            store.ensure_workspace().unwrap();
            let ws = "default";
            steve_store::testkit::hub::seed_workspace_user(
                &store,
                ws,
                "u_alice",
                "alice",
                "Alice",
                "alice@example.test",
                "owner",
            )
            .unwrap();
            steve_store::testkit::hub::seed_workspace_user(
                &store,
                ws,
                "u_bob",
                "bob",
                "Bob",
                "bob@example.test",
                "member",
            )
            .unwrap();
            steve_store::testkit::channels::seed_space_with_identity(
                &store,
                "spc_alice_self",
                ws,
                "ext_ws",
                None,
                "dm",
                "ext_alice_dm",
                "Alice Self DM",
                1,
                None,
                None,
                Some("con_alice"),
                Some("u_alice"),
            )
            .unwrap();
            steve_store::testkit::channels::seed_space_with_identity(
                &store,
                "spc_shared_bot",
                ws,
                "ext_ws",
                None,
                "group",
                "ext_group",
                "Shared Bot Group",
                3,
                None,
                None,
                Some("con_bot"),
                None,
            )
            .unwrap();

            let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(
                Default::default(),
            )));
            let mk_sub = |user: Option<&str>| Sub {
                ws: ws.into(),
                user: user.map(str::to_owned),
                store: Some(store.clone()),
                lang: steve_i18n::ZH_CN,
                here: None,
                rx: bus.subscribe(),
                ping: interval_at(Instant::now() + PING_EVERY, PING_EVERY),
                resume: None,
                pending: Pending::default(),
                _active: ActiveSseGuard::open(),
            };
            let mut sub_alice = mk_sub(Some("u_alice"));
            let mut sub_bob = mk_sub(Some("u_bob"));
            let mut sub_anon = mk_sub(None);
            let mut watch = bus.subscribe();

            bus.live(steve_types::LiveEvent::Work(
                steve_types::WorkLiveEvent::SteveThinking {
                    on: true,
                    ws: ws.into(),
                    space: Some("chan:spc_alice_self".into()),
                    mid: None,
                    phase: Some("private-secret-step".into()),
                    started_at: None,
                    at: None,
                },
            ));
            bus.live(steve_types::LiveEvent::Work(
                steve_types::WorkLiveEvent::SteveThinking {
                    on: true,
                    ws: ws.into(),
                    space: Some("chan:spc_shared_bot".into()),
                    mid: None,
                    phase: Some("shared-bot-step".into()),
                    started_at: None,
                    at: None,
                },
            ));
            sent(&mut watch, 2).await;

            let alice_out = drain(&mut sub_alice);
            let bob_out = drain(&mut sub_bob);
            let anon_out = drain(&mut sub_anon);

            assert!(
                alice_out.contains("private-secret-step"),
                "Alice must receive her own private mode=self space live event: {alice_out}"
            );
            assert!(
                alice_out.contains("shared-bot-step"),
                "Alice must receive shared bot space live event: {alice_out}"
            );
            assert!(
                !bob_out.contains("private-secret-step"),
                "Bob MUST NOT receive Alice's private mode=self space live event: {bob_out}"
            );
            assert!(
                bob_out.contains("shared-bot-step"),
                "Bob may receive shared bot space live event: {bob_out}"
            );
            assert!(
                !anon_out.contains("private-secret-step") && !anon_out.contains("shared-bot-step"),
                "anonymous subscriber must fail closed on space-scoped live events: {anon_out}"
            );
        }
    }
}

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new().route("/stream", get(stream::stream))
}
