//! Images, files and cards of channel messages:
//!
//! - [`present`]: what a stored message shows — provider keys removed, a `url` for each resource
//!   that can be fetched now or the reason it cannot (`unavailable`).
//! - [`fetch_for_viewer`] (the `GET /chan-messages/:id/resources/:n` route) and [`fetch_bound`]
//!   (the agent's composer): one resource, located only through the stored message — its
//!   workspace, space, provider message id and the key recorded at index `n` — fetched as the
//!   connection that received it through its adapter's [`MediaFetch`], bounded in size, time and
//!   concurrency.
//! - [`with_unread_note`]: what the agent is told about attachments it cannot read.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_modules::accounts::connections::ConnCx;
use steve_store::base::Viewer;
use steve_store::channel_message_repo::media::{self as repo, Source};
use steve_store::{Read, channel_spaces, connections, flow_repo, settings};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::Channels;
use crate::channel::MessageRef;

/// The media view of a channel side: fetching a stored message's resources (images, files) as the
/// connection that received it. Registered with [`crate::ChannelsBuilder::media`] under the
/// `connections.adapter` it serves; the Hub calls only the view of that adapter.
#[async_trait]
pub trait MediaFetch: Send + Sync {
    /// The `connections.adapter` it serves.
    fn adapter_id(&self) -> &str;

    /// The bytes of resource `key` of message `msg` (`image`: an image, else a file), at most
    /// `max` bytes: past it, [`MediaError::TooLarge`].
    async fn download(
        &self,
        cx: &ConnCx,
        msg: &MessageRef,
        key: &str,
        image: bool,
        max: usize,
    ) -> Result<Vec<u8>, MediaError>;
}

/// The media views of the channels built in this process, for what shows a stored message without
/// a [`Channels`] at hand ([`present`]); fetching uses the [`Channels`]' own.
static VIEWS: LazyLock<RwLock<BTreeMap<String, Arc<dyn MediaFetch>>>> =
    LazyLock::new(|| RwLock::new(BTreeMap::new()));

/// Makes `m` known to [`present`] (done when [`Channels`] are built).
pub(crate) fn publish(m: &Arc<dyn MediaFetch>) {
    VIEWS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(m.adapter_id().to_string(), m.clone());
}

fn view(adapter: &str) -> Option<Arc<dyn MediaFetch>> {
    VIEWS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(adapter)
        .cloned()
}

/// The size ceiling of one resource (the web's preview has the same).
pub const MAX_BYTES: u64 = 25 * 1024 * 1024;
/// The time ceiling of one fetch.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Fetches in flight per connection …
pub const PER_CONNECTION: usize = 3;
/// … and per Hub.
pub const PER_HUB: usize = 8;
/// A fetch waits this long for a slot, then is refused (`busy`).
pub const QUEUE_WAIT: Duration = Duration::from_secs(5);

/// Limits of one fetch.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_bytes: u64,
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_BYTES,
            timeout: TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    Image,
    File,
}

/// One fetchable entry of a message (`index` into its `attachments`).
#[derive(Debug, Clone, PartialEq)]
pub struct ResourceRef {
    pub index: usize,
    pub kind: ResourceKind,
    pub name: Option<String>,
    /// `file`, `audio`, `video` for files.
    pub file_kind: Option<String>,
}

/// A fetched resource.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub bytes: Vec<u8>,
    /// Sniffed from the bytes: `image/png|jpeg|gif|webp`, else `application/octet-stream`.
    pub mime: &'static str,
    /// Safe as a file name.
    pub name: String,
    pub kind: ResourceKind,
}

/// Why a resource cannot be had. `reason()` is the contract's `Reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MediaError {
    #[error("没有这个附件")]
    NotFound,
    #[error("原文已过保留期限")]
    Purged,
    #[error("消息已撤回")]
    Recalled,
    #[error("飞书不能通过接口下载文件夹，请在飞书中查看")]
    Folder,
    #[error("飞书不能下载表情包")]
    Sticker,
    #[error("这条消息没有可下载的附件标识")]
    NoKey,
    #[error("这个空间的接入账号已经断开")]
    Disconnected,
    #[error("这个渠道不支持下载附件")]
    Unsupported,
    #[error("附件超过 25 MB，请在飞书中查看")]
    TooLarge,
    #[error("下载超时，请重试")]
    Timeout,
    #[error("下载的人太多，请稍后再试")]
    Busy,
    #[error("接入账号没有读取这条消息附件的权限")]
    NoPermission,
    #[error("机器人不在这个群里，读不到附件")]
    NotInChat,
    #[error("这条消息处于保密或防泄密模式，不能下载")]
    Restricted,
    #[error("这条消息对接入账号不可见")]
    Invisible,
    #[error("附件已被删除或不属于这条消息")]
    Gone,
    #[error("飞书限流了，请稍后再试")]
    RateLimited,
    #[error("飞书暂时取不到这个附件")]
    Provider,
}

impl MediaError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::Purged => "purged",
            Self::Recalled => "recalled",
            Self::Folder => "folder",
            Self::Sticker => "sticker",
            Self::NoKey => "no_key",
            Self::Disconnected => "disconnected",
            Self::Unsupported => "unsupported",
            Self::TooLarge => "too_large",
            Self::Timeout => "timeout",
            Self::Busy => "busy",
            Self::NoPermission => "no_permission",
            Self::NotInChat => "not_in_chat",
            Self::Restricted => "restricted",
            Self::Invisible => "invisible",
            Self::Gone => "gone",
            Self::RateLimited => "rate_limited",
            Self::Provider => "provider",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::NotFound => 404,
            Self::Folder | Self::Sticker | Self::NoKey | Self::Disconnected | Self::Unsupported => {
                409
            }
            Self::Purged | Self::Recalled => 410,
            Self::TooLarge => 413,
            Self::Busy | Self::RateLimited => 429,
            Self::Timeout => 504,
            _ => 502,
        }
    }

    pub fn message(&self) -> String {
        self.to_string()
    }
}

// ---------------------------------------------------------------- the stored message

/// The connection to fetch as: the one whose event recorded the message, else the one the space
/// was first seen through, else its voice; with `want`, only a connection of that adapter (the
/// one the resource's key belongs to). `(connection, adapter)`; `None` when none is left.
fn connection_of(db: &mut impl Read, r: &Source, want: Option<&str>) -> Option<(String, String)> {
    let mut candidates = Vec::new();
    if let Some(event) = &r.event_id
        && let Ok(Some(conn)) =
            flow_repo::channel_event_connection(db, &r.ws, event, &r.space_id, &r.id)
    {
        candidates.push(conn);
    }
    if let Ok(Some(space)) = channel_spaces::rows::get(db, &r.space_id) {
        candidates.push(space.via);
        candidates.push(space.connection_id);
    }
    candidates
        .into_iter()
        .filter(|conn| !conn.is_empty())
        .find_map(|conn| {
            connections::connection_kind(db, &conn)
                .ok()
                .flatten()
                .filter(|(ws, adapter)| ws == &r.ws && want.is_none_or(|want| want == adapter))
                .map(|(_, adapter)| (conn, adapter))
        })
}

fn supported(adapter: &str) -> bool {
    view(adapter).is_some()
}

/// Why entry `a` of message `r` cannot be fetched, if it cannot (connection aside).
fn blocked(r: &Source, a: &Value) -> Option<MediaError> {
    if r.purged.is_some() {
        return Some(MediaError::Purged);
    }
    if !matches!(r.status.as_str(), "received" | "sent") {
        return Some(MediaError::Recalled);
    }
    let downloadable = a.get("downloadable").and_then(Value::as_bool);
    match a["kind"].as_str() {
        Some("folder") => return Some(MediaError::Folder),
        Some("sticker") if downloadable != Some(true) => return Some(MediaError::Sticker),
        _ => {}
    }
    if downloadable == Some(false) {
        return Some(MediaError::Unsupported);
    }
    if a["key"].as_str().is_none_or(str::is_empty) {
        return Some(MediaError::NoKey);
    }
    None
}

fn is_resource(a: &Value) -> bool {
    matches!(a["type"].as_str(), Some("image" | "file"))
}

/// Projects `channel.v2` [`steve_channel_api::ContentBlock`] attachments and card link actions
/// into the `chan_messages.attachments` array contract consumed by [`present`],
/// [`fetch_for_viewer`], and [`crate::decide::action_link`]:
/// - `MediaKind::Image` -> `{"type": "image", "key": asset_id, ...}`
/// - `MediaKind::File | Audio | Video | Sticker` ->
///   `{"type": "file", "kind": kind.code(), "key": asset_id, ...}`
/// - `ContentBlock::Card` with `CardAction::Link` ->
///   `{"type": "card", "title": ..., "blocks": [{"t": "buttons", "items": [...]}]}`
///
/// Traverses blocks in deterministic pre-order DFS matching
/// [`steve_channel_api::MessageContent::attachments`] (bounded by
/// [`steve_channel_api::MAX_CONTENT_NESTING_DEPTH`]) so media entries align 1:1 with inline
/// `ContentBlock::Attachment` nodes in the Web renderer.
pub fn collect_v2_attachments(blocks: &[steve_channel_api::ContentBlock]) -> Vec<Value> {
    fn walk(blocks: &[steve_channel_api::ContentBlock], depth: usize, out: &mut Vec<Value>) {
        if depth > steve_channel_api::MAX_CONTENT_NESTING_DEPTH {
            return;
        }
        for block in blocks {
            match block {
                steve_channel_api::ContentBlock::Attachment { attachment } => {
                    let mut obj = serde_json::Map::new();
                    match attachment.kind {
                        steve_channel_api::MediaKind::Image => {
                            obj.insert("type".into(), json!("image"));
                        }
                        kind => {
                            obj.insert("type".into(), json!("file"));
                            obj.insert("kind".into(), json!(kind.code()));
                        }
                    }
                    obj.insert("key".into(), json!(attachment.asset_id.as_str()));
                    obj.insert("name".into(), json!(attachment.name));
                    obj.insert("mime".into(), json!(attachment.mime));
                    obj.insert("size_bytes".into(), json!(attachment.size_bytes));
                    obj.insert("downloadable".into(), json!(attachment.downloadable));
                    out.push(Value::Object(obj));
                }
                steve_channel_api::ContentBlock::List { items, .. } => {
                    for item in items {
                        walk(item, depth + 1, out);
                    }
                }
                steve_channel_api::ContentBlock::BlockQuote { blocks } => {
                    walk(blocks, depth + 1, out);
                }
                steve_channel_api::ContentBlock::Card { card } => {
                    walk(&card.body, depth + 1, out);
                    let link_items: Vec<Value> = card
                        .actions
                        .iter()
                        .filter_map(|act| match act {
                            steve_channel_api::CardAction::Link { label, url } => {
                                let trimmed = url.trim();
                                (trimmed.starts_with("https://") || trimmed.starts_with("http://"))
                                    .then(|| {
                                        json!({
                                            "text": label,
                                            "url": trimmed,
                                            "disabled": false,
                                            "callback": false,
                                        })
                                    })
                            }
                            _ => None,
                        })
                        .collect();
                    if !link_items.is_empty() {
                        let mut card_obj = json!({
                            "type": "card",
                            "title": card.header.as_ref().map(|h| h.title.as_str()),
                            "blocks": [{"t": "buttons", "items": link_items}],
                        });
                        if let Some(tone) = card.header.as_ref().map(|h| h.tone) {
                            let tone_str = match tone {
                                steve_channel_api::CardTone::Neutral => "neutral",
                                steve_channel_api::CardTone::Info => "info",
                                steve_channel_api::CardTone::Success => "success",
                                steve_channel_api::CardTone::Warn => "warn",
                                steve_channel_api::CardTone::Danger => "danger",
                            };
                            card_obj["tone"] = Value::String(tone_str.into());
                        }
                        out.push(card_obj);
                    }
                }
                steve_channel_api::ContentBlock::ForwardedBundle { bundle } => {
                    for item in &bundle.items {
                        walk(&item.content.blocks, depth + 1, out);
                    }
                }
                steve_channel_api::ContentBlock::Paragraph { .. }
                | steve_channel_api::ContentBlock::Heading { .. }
                | steve_channel_api::ContentBlock::CodeBlock { .. }
                | steve_channel_api::ContentBlock::Divider
                | steve_channel_api::ContentBlock::SharedObject { .. }
                | steve_channel_api::ContentBlock::Footer { .. }
                | steve_channel_api::ContentBlock::Unsupported { .. } => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(blocks, 0, &mut out);
    out
}

/// The key of a stored resource entry naming the `connections.adapter` its `key` belongs to.
const ADAPTER_STAMP: &str = "adapter";

/// `atts` as stored for a message received through `adapter`: every resource entry names it, so
/// only that adapter's [`MediaFetch`] is ever handed its key (whatever an entry said before).
pub(crate) fn stamped(atts: &[Value], adapter: &str) -> Vec<Value> {
    atts.iter()
        .map(|a| {
            let mut a = a.clone();
            if is_resource(&a)
                && let Some(o) = a.as_object_mut()
            {
                o.insert(ADAPTER_STAMP.into(), json!(adapter));
            }
            a
        })
        .collect()
}

/// The adapter a stored resource entry names; `None` for one stored before entries were stamped.
fn stamp_of(a: &Value) -> Option<&str> {
    a.get(ADAPTER_STAMP)
        .and_then(Value::as_str)
        .filter(|x| !x.is_empty())
}

/// The public form of one stored resource entry.
fn public_entry(msg: &str, i: usize, a: &Value, why: Option<MediaError>) -> Value {
    let mut o = a.as_object().cloned().unwrap_or_default();
    o.remove("key");
    o.remove(ADAPTER_STAMP);
    o.remove("downloadable");
    o.entry("source").or_insert(json!("message"));
    if a["type"] == "file" {
        o.entry("kind").or_insert(json!("file"));
    }
    match why {
        Some(e) => {
            o.insert("unavailable".into(), json!(e.reason()));
        }
        None => {
            o.insert(
                "url".into(),
                json!(format!("/api/chan-messages/{msg}/resources/{i}")),
            );
        }
    }
    Value::Object(o)
}

/// What a stored message shows: `(text, attachments)` with keys removed and `url` / `unavailable`
/// on each resource; outbound messages have no resources (their entries show `unsupported`).
pub fn present(db: &mut impl Read, id: &str) -> Option<(Option<String>, Value)> {
    let r = repo::get(db, id).ok().flatten()?;
    Some(present_source(db, &r))
}

pub(crate) fn present_source(db: &mut impl Read, r: &Source) -> (Option<String>, Value) {
    // purged (or text gone): nothing of it shows, whatever an older sweep left in `attachments`
    if r.purged.is_some() || r.text.is_none() {
        return (None, json!([]));
    }
    let (text, atts) = (r.text.clone(), &r.attachments);
    let Some(xs) = atts.as_array().filter(|x| !x.is_empty()) else {
        return (text, json!([]));
    };
    let out = xs
        .iter()
        .enumerate()
        .map(|(i, a)| {
            if !is_resource(a) {
                let mut public = a.clone();
                if let Some(o) = public.as_object_mut() {
                    o.remove("key");
                    o.remove(ADAPTER_STAMP);
                    o.remove("downloadable");
                }
                return public;
            }
            let why = blocked(r, a).or_else(|| {
                if r.direction != "in" {
                    return Some(MediaError::Unsupported);
                }
                match &connection_of(db, r, stamp_of(a)) {
                    None => Some(MediaError::Disconnected),
                    Some((_, ad)) if !supported(ad) => Some(MediaError::Unsupported),
                    _ => None,
                }
            });
            public_entry(&r.id, i, a, why)
        })
        .collect();
    (text, Value::Array(out))
}

/// The fetchable resources of stored attachments.
pub fn resources_of(attachments: &Value) -> Vec<ResourceRef> {
    attachments
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, a)| is_resource(a))
        .filter(|(_, a)| {
            let downloadable = a.get("downloadable").and_then(Value::as_bool);
            if downloadable == Some(false) {
                return false;
            }
            let kind = a["kind"].as_str();
            let blocked_kind =
                kind == Some("folder") || (kind == Some("sticker") && downloadable != Some(true));
            !blocked_kind && a["key"].as_str().is_some_and(|k| !k.is_empty())
        })
        .map(|(i, a)| ResourceRef {
            index: i,
            kind: if a["type"] == "image" {
                ResourceKind::Image
            } else {
                ResourceKind::File
            },
            name: a["name"].as_str().map(str::to_string),
            file_kind: a["kind"].as_str().map(str::to_string),
        })
        .collect()
}

// ---------------------------------------------------------------- the agent's note

/// The message text with a note for each attachment Steve does not read:
/// `[图片：未读取内容]`, `[文件 a.pdf：未读取内容]`, `[文件夹 x：无法读取]`, `[表情包]`. Cards are read
/// (their text is the message text) and get no note.
pub fn with_unread_note(text: &str, attachments: &Value) -> String {
    let notes = unread_note(attachments);
    match (text.trim().is_empty(), notes.is_empty()) {
        (_, true) => text.to_string(),
        (true, false) => notes,
        (false, false) => format!("{text}\n{notes}"),
    }
}

/// The note of a sticker (it has no words).
pub const STICKER_NOTE: &str = "[表情包]";

/// The notes alone ([`with_unread_note`]).
pub fn unread_note(attachments: &Value) -> String {
    attachments
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let name = a["name"]
                .as_str()
                .map(|n| sanitize_name(n, ""))
                .filter(|n| !n.is_empty());
            let named = |what: &str, tail: &str| match &name {
                Some(n) => format!("[{what} {n}：{tail}]"),
                None => format!("[{what}：{tail}]"),
            };
            match (a["type"].as_str()?, a["kind"].as_str()) {
                ("image", _) => Some("[图片：未读取内容]".to_string()),
                ("file", Some("folder")) => Some(named("文件夹", "无法读取")),
                ("file", Some("sticker")) => Some(STICKER_NOTE.to_string()),
                ("file", Some("audio")) => Some(named("音频", "未读取内容")),
                ("file", Some("video")) => Some(named("视频", "未读取内容")),
                ("file", _) => Some(named("文件", "未读取内容")),
                _ => None,
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- fetching

static HUB: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(PER_HUB)));
static PER_CONN: LazyLock<Mutex<HashMap<String, Arc<Semaphore>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

async fn slot(conn: &str) -> Result<(OwnedSemaphorePermit, OwnedSemaphorePermit), MediaError> {
    let mine = {
        let mut m = PER_CONN.lock().unwrap_or_else(|e| e.into_inner());
        m.entry(conn.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(PER_CONNECTION)))
            .clone()
    };
    let wait = async {
        let a = mine.acquire_owned().await.map_err(|_| MediaError::Busy)?;
        let b = HUB
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| MediaError::Busy)?;
        Ok((a, b))
    };
    tokio::time::timeout(QUEUE_WAIT, wait)
        .await
        .map_err(|_| MediaError::Busy)?
}

/// What a fetch needs, read under one reader.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    space_id: String,
    conn: String,
    adapter: String,
    ws: String,
    msg: MessageRef,
    key: String,
    kind: ResourceKind,
    name: Option<String>,
}

fn plan(db: &mut impl steve_store::Read, r: &Source, index: usize) -> Result<Plan, MediaError> {
    if r.direction != "in" {
        return Err(MediaError::NotFound);
    }
    if r.purged.is_some() || r.text.is_none() {
        return Err(MediaError::Purged);
    }
    if !matches!(r.status.as_str(), "received" | "sent") {
        return Err(MediaError::Recalled);
    }
    let a = r
        .attachments
        .as_array()
        .and_then(|x| x.get(index))
        .filter(|a| is_resource(a))
        .ok_or(MediaError::NotFound)?;
    if let Some(e) = blocked(r, a) {
        return Err(e);
    }
    let (conn, adapter) = connection_of(db, r, stamp_of(a)).ok_or(MediaError::Disconnected)?;
    if !supported(&adapter) {
        return Err(MediaError::Unsupported);
    }
    let msg = crate::messages::message_ref(db, &r.id, &conn)
        .map_err(|_| MediaError::Provider)?
        .ok_or(MediaError::NotFound)?;
    Ok(Plan {
        space_id: r.space_id.clone(),
        conn,
        adapter,
        ws: r.ws.clone(),
        msg,
        key: a["key"].as_str().unwrap_or_default().to_string(),
        kind: if a["type"] == "image" {
            ResourceKind::Image
        } else {
            ResourceKind::File
        },
        name: a["name"].as_str().map(str::to_string),
    })
}

/// The route's fetch: message `message_id` must be in a space `viewer` sees.
pub async fn fetch_for_viewer(
    ch: &Channels,
    viewer: &Viewer,
    message_id: &str,
    index: usize,
    limits: Limits,
) -> Result<Fetched, MediaError> {
    let check = || {
        ch.store()
            .read(|db| -> steve_store::Result<_> {
                let Some(r) = repo::get(db, message_id)? else {
                    return Ok(Err(MediaError::NotFound));
                };
                if r.ws != viewer.ws
                    || !settings::user_is_member(db, &viewer.ws, &viewer.user)?
                    || !channel_spaces::platform_chat(db, &r.space_id)?
                        .is_some_and(|chat| chat.ws == viewer.ws)
                {
                    return Ok(Err(MediaError::NotFound));
                }
                Ok(plan(db, &r, index))
            })
            .map_err(|_| MediaError::Provider)?
    };
    run(ch, check, limits).await
}

/// The agent's fetch: bound to the workspace and the space the turn came from (no viewer); the
/// same connection choice, guards, limits and slots as the route.
pub async fn fetch_bound(
    ch: &Channels,
    ws: &str,
    space_id: &str,
    message_id: &str,
    index: usize,
    limits: Limits,
) -> Result<Fetched, MediaError> {
    let check = || {
        ch.store()
            .read(|db| -> steve_store::Result<_> {
                Ok(match repo::get(db, message_id)? {
                    Some(r) if r.ws == ws && r.space_id == space_id => plan(db, &r, index),
                    _ => Err(MediaError::NotFound),
                })
            })
            .map_err(|_| MediaError::Provider)?
    };
    run(ch, check, limits).await
}

/// Plans, downloads, then plans again: a purge, recall, lost visibility or any change of the key,
/// message or connection while the bytes were coming drops them (the second check's error, or
/// `not_found`).
async fn run(
    ch: &Channels,
    check: impl Fn() -> Result<Plan, MediaError>,
    limits: Limits,
) -> Result<Fetched, MediaError> {
    let p = check()?;
    let max = limits.max_bytes.min(MAX_BYTES);
    let go = async {
        let m = ch.media(&p.adapter).ok_or(MediaError::Unsupported)?;
        let _slot = slot(&p.conn).await?;
        let cx = ch
            .connections()
            .cx(&p.ws, &p.conn)
            .map_err(|_| MediaError::Disconnected)?;
        m.download(
            &cx,
            &p.msg,
            &p.key,
            p.kind == ResourceKind::Image,
            usize::try_from(max).unwrap_or(usize::MAX),
        )
        .await
    };
    let bytes = tokio::time::timeout(limits.timeout, go)
        .await
        .map_err(|_| MediaError::Timeout)??;
    if check()? != p {
        return Err(MediaError::NotFound);
    }
    let mime = sniff(&bytes);
    let fallback = match mime {
        "image/png" => "image.png",
        "image/jpeg" => "image.jpg",
        "image/gif" => "image.gif",
        "image/webp" => "image.webp",
        _ => "file",
    };
    Ok(Fetched {
        name: sanitize_name(p.name.as_deref().unwrap_or(""), fallback),
        bytes,
        mime,
        kind: p.kind,
    })
}

/// The raster types a browser may show inline; everything else is a download.
pub fn sniff(b: &[u8]) -> &'static str {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        "image/gif"
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "application/octet-stream"
    }
}

/// A file name without control characters, path separators, `:*?"<>|` or leading dots, ≤120
/// characters; `fallback` when nothing is left.
pub fn sanitize_name(n: &str, fallback: &str) -> String {
    let s: String = n
        .chars()
        .filter(|c| !c.is_control() && !"/\\:*?\"<>|".contains(*c))
        .collect();
    let s = s.trim().trim_start_matches('.').trim();
    let s: String = s.chars().take(120).collect();
    if s.is_empty() {
        fallback.to_string()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffing_and_names() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nxx"), "image/png");
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");
        assert_eq!(sniff(b"GIF89a.."), "image/gif");
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), "image/webp");
        assert_eq!(sniff(b"<svg xmlns="), "application/octet-stream");
        assert_eq!(sniff(b"<html>"), "application/octet-stream");
        assert_eq!(sanitize_name("../../etc/passwd", "file"), "etcpasswd");
        assert_eq!(sanitize_name("..\u{0}\n", "file"), "file");
        assert_eq!(sanitize_name("报告 v2.pdf", "file"), "报告 v2.pdf");
        assert_eq!(sanitize_name(&"长".repeat(300), "f").chars().count(), 120);
    }

    #[test]
    fn notes_say_what_is_not_read() {
        let a = json!([
            {"type": "card", "blocks": []},
            {"type": "image", "key": "img_1"},
            {"type": "file", "kind": "file", "name": "季度/报告.pdf", "key": "f"},
            {"type": "file", "kind": "folder", "name": "资料", "key": "d"},
            {"type": "file", "kind": "sticker", "key": "s"},
            {"type": "file", "kind": "audio", "key": "a"},
            {"type": "file", "key": "old"},
        ]);
        assert_eq!(
            with_unread_note("看下", &a),
            "看下\n[图片：未读取内容] [文件 季度报告.pdf：未读取内容] [文件夹 资料：无法读取] [表情包] [音频：未读取内容] [文件：未读取内容]"
        );
        assert_eq!(
            with_unread_note("", &json!([{"type": "image"}])),
            "[图片：未读取内容]"
        );
        assert_eq!(with_unread_note("好", &json!([])), "好");
    }

    #[test]
    fn errors_have_stable_reasons_and_statuses() {
        assert_eq!(MediaError::Purged.status(), 410);
        assert_eq!(MediaError::TooLarge.reason(), "too_large");
        assert_eq!(MediaError::Folder.status(), 409);
        assert_eq!(MediaError::Invisible.status(), 502);
        assert_eq!(MediaError::Busy.status(), 429);
        assert_eq!(MediaError::Timeout.status(), 504);
    }

    #[test]
    fn resources_skip_cards_folders_and_missing_keys() {
        let a = json!([
            {"type": "card"},
            {"type": "image", "key": "img_1"},
            {"type": "file", "kind": "folder", "key": "d"},
            {"type": "file", "kind": "video", "key": "v", "name": "x.mp4"},
            {"type": "image", "key": ""},
        ]);
        let r = resources_of(&a);
        assert_eq!(r.iter().map(|x| x.index).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(r[1].file_kind.as_deref(), Some("video"));
    }

    #[test]
    fn collect_v2_attachments_normalizes_media_kinds_and_preserves_card_links() {
        use steve_channel_api::{
            ActionId, AssetId, AttachmentRef, CardAction, CardActionStyle, CardHeader, CardTone,
            ContentBlock, MediaKind, SemanticCard,
        };

        let att = |id: &str, kind: MediaKind, name: &str, downloadable: bool| AttachmentRef {
            asset_id: AssetId::new(id),
            kind,
            downloadable,
            name: Some(name.into()),
            mime: None,
            size_bytes: Some(42),
            width: None,
            height: None,
            duration_ms: None,
            is_voice_note: false,
            transcript: None,
            caption: None,
        };

        let blocks = vec![
            ContentBlock::Attachment {
                attachment: att("a.img", MediaKind::Image, "shot.png", true),
            },
            ContentBlock::Attachment {
                attachment: att("a.aud", MediaKind::Audio, "voice.ogg", true),
            },
            ContentBlock::Attachment {
                attachment: att("a.vid", MediaKind::Video, "demo.mp4", true),
            },
            ContentBlock::Attachment {
                attachment: att("a.stk_dl", MediaKind::Sticker, "wave.webp", true),
            },
            ContentBlock::Attachment {
                attachment: att("a.stk_no", MediaKind::Sticker, "pack.webp", false),
            },
            ContentBlock::Card {
                card: SemanticCard {
                    header: Some(CardHeader {
                        title: "Deploy Ready".into(),
                        subtitle: None,
                        tone: CardTone::Info,
                    }),
                    body: vec![ContentBlock::Attachment {
                        attachment: att("a.doc", MediaKind::File, "notes.pdf", true),
                    }],
                    fields: vec![],
                    actions: vec![
                        CardAction::Button {
                            action_id: ActionId::new("approve"),
                            label: "Approve".into(),
                            style: CardActionStyle::Primary,
                            disabled: false,
                        },
                        CardAction::Link {
                            label: "Open Pipeline".into(),
                            url: "https://ci.example.test/runs/99".into(),
                        },
                    ],
                    footer: None,
                },
            },
        ];

        let collected = collect_v2_attachments(&blocks);
        assert_eq!(collected.len(), 7);
        assert_eq!(collected[0]["type"], "image");
        assert_eq!(collected[1]["type"], "file");
        assert_eq!(collected[1]["kind"], "audio");
        assert_eq!(collected[2]["type"], "file");
        assert_eq!(collected[2]["kind"], "video");
        assert_eq!(collected[3]["type"], "file");
        assert_eq!(collected[3]["kind"], "sticker");
        assert_eq!(collected[3]["downloadable"], true);
        assert_eq!(collected[4]["type"], "file");
        assert_eq!(collected[4]["kind"], "sticker");
        assert_eq!(collected[4]["downloadable"], false);
        assert_eq!(collected[5]["type"], "file");
        assert_eq!(collected[5]["kind"], "file");
        assert_eq!(collected[6]["type"], "card");

        // CardAction::Link is visible to decide::action_link (runtime S7).
        assert_eq!(
            crate::decide::action_link(&Value::Array(collected.clone())).as_deref(),
            Some("https://ci.example.test/runs/99")
        );

        // Downloadable audio/video/sticker/image/file are all fetchable; non-downloadable sticker is skipped.
        let fetchable = resources_of(&Value::Array(collected));
        assert_eq!(
            fetchable.iter().map(|x| x.index).collect::<Vec<_>>(),
            [0, 1, 2, 3, 5]
        );
    }
}
