//! Pure JSON-RPC 2.0 wire codec, method table, and `SMV2` binary media header definitions for
//! `channel.v2`.

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use steve_channel_api::{
    AccountMode, AckBatchReq, CHANNEL_PROTOCOL_VERSION, CapabilityKey, ChannelDriver, ChannelError,
    ChannelErrorCode, ChannelHello, CloseTurnReq, ConfigureCapabilitiesReq, DeleteMessageReq,
    DepartmentListReq, DepartmentMembersReq, DirectoryLookupReq, DirectorySearchReq, DisconnectReq,
    EditMessageReq, ErrorDetail, ErrorScope, ExpandForwardReq, GetMessagesReq, HistoryReq,
    InteractionAck, InteractionId, MAX_FRAME_BYTES_CEILING, MarkReadReq, MediaDownloadReq,
    MediaKind, MediaUploadRes, MemberListReq, MessageCreatedEvent, OpenDirectSpaceReq, OpenTurnReq,
    PrincipalId, ProactiveNotifyReq, ProfileCallReq, ProfileLookupReq, PromptApprovalReq,
    PromptHumanInputReq, ReactionReq, RemoteSpaceId, RetryDirective, SearchReq, SendMessageReq,
    SettleApprovalReq, SettleHumanInputReq, SpaceListReq, ThreadHistoryReq, TimestampMs,
    TurnEventReq, TypingReq,
};

// ---------------------------------------------------------------------------------------------
// Normative JSON-RPC 2.0 method names (`protocol.rs` §3–§10).

pub const METHOD_HELLO: &str = "hello";
pub const METHOD_PING: &str = "ping";
pub const METHOD_HEALTH_GET: &str = "health.get";
pub const METHOD_SESSION_DISCONNECT: &str = "session.disconnect";
pub const METHOD_CAPABILITIES_CONFIGURE: &str = "capabilities.configure";

pub const METHOD_CHANGES_SUBSCRIBE: &str = "changes.subscribe";
pub const METHOD_CHANGES_ACK: &str = "changes.ack";
pub const METHOD_CHANGES_BATCH: &str = "changes.batch";
pub const METHOD_METRICS_REPORT: &str = "metrics.report";

pub const METHOD_SPACES_GET: &str = "spaces.get";
pub const METHOD_SPACES_LIST: &str = "spaces.list";
pub const METHOD_SPACES_MEMBERS: &str = "spaces.members";
pub const METHOD_PEOPLE_LOOKUP: &str = "people.lookup";
pub const METHOD_SPACES_OPEN_DIRECT: &str = "spaces.open_direct";

pub const METHOD_DIRECTORY_SELF_CONTEXT: &str = "directory.self_context";
pub const METHOD_DIRECTORY_PEOPLE_LOOKUP: &str = "directory.people.lookup";
pub const METHOD_DIRECTORY_DEPARTMENTS_LIST: &str = "directory.departments.list";
pub const METHOD_DIRECTORY_DEPARTMENT_MEMBERS: &str = "directory.department_members.list";
pub const METHOD_DIRECTORY_PEOPLE_SEARCH: &str = "directory.people.search";

pub const METHOD_MESSAGES_GET: &str = "messages.get";
pub const METHOD_MESSAGES_HISTORY: &str = "messages.history";
pub const METHOD_THREADS_HISTORY: &str = "threads.history";
pub const METHOD_MESSAGES_EXPAND_FORWARD: &str = "messages.expand_forward";
pub const METHOD_MESSAGES_SEARCH: &str = "messages.search";

pub const METHOD_MESSAGES_SEND: &str = "messages.send";
pub const METHOD_MESSAGES_EDIT: &str = "messages.edit";
pub const METHOD_MESSAGES_DELETE: &str = "messages.delete";
pub const METHOD_REACTIONS_MUTATE: &str = "reactions.mutate";
pub const METHOD_MESSAGES_MARK_READ: &str = "messages.mark_read";
pub const METHOD_SIGNALS_TYPING: &str = "signals.typing";
pub const METHOD_INTERACTIONS_ACK: &str = "interactions.ack";
pub const METHOD_PROFILE_CALL: &str = "profile.call";

pub const METHOD_TURNS_OPEN: &str = "turns.open";
pub const METHOD_TURNS_EVENT: &str = "turns.event";
pub const METHOD_TURNS_CLOSE: &str = "turns.close";
pub const METHOD_TURNS_PROMPT_APPROVAL: &str = "turns.prompt_approval";
pub const METHOD_TURNS_SETTLE_APPROVAL: &str = "turns.settle_approval";
pub const METHOD_TURNS_PROMPT_INPUT: &str = "turns.prompt_input";
pub const METHOD_TURNS_SETTLE_INPUT: &str = "turns.settle_input";
pub const METHOD_TURNS_NOTIFY: &str = "turns.notify";

/// Four-byte magic prefix identifying an out-of-band binary media stream on a Unix Domain Socket.
pub const UNIX_MEDIA_MAGIC: &[u8; 4] = b"SMV2";

/// Upper bound for the JSON metadata header line on an `SMV2` binary media connection (16 KiB).
pub const MAX_MEDIA_HEADER_BYTES: usize = 16 * 1024;

// ---------------------------------------------------------------------------------------------
// Single-field / empty wire wrappers matching `protocol.rs`.

/// Optional `channel.v2` extensions advertised by the Hub during `hello`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubFeature {
    /// Hub accepts `InboundEvent::MessageContentUpdated` for non-edit content refreshes.
    MessageContentUpdated,
    #[serde(other)]
    Unknown,
}

/// Features advertised by this build of the Hub in `hello`.
pub const HUB_SUPPORTED_FEATURES: &[HubFeature] = &[HubFeature::MessageContentUpdated];

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct HelloParams {
    pub protocol_version: u32,
    pub hub_version: String,
    pub time_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_capabilities: Vec<CapabilityKey>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hub_features: Vec<HubFeature>,
}

impl HelloParams {
    pub fn supports_feature(&self, feature: HubFeature) -> bool {
        self.hub_features.contains(&feature)
    }
}

/// Negotiated result returned by [`handle_hello`].
#[derive(Clone, PartialEq, Debug)]
pub struct HelloOutcome {
    pub hello: ChannelHello,
    pub hub_features: Vec<HubFeature>,
}

impl HelloOutcome {
    pub fn supports_feature(&self, feature: HubFeature) -> bool {
        self.hub_features.contains(&feature)
    }
}

#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct EmptyParams {}

#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct EmptyRes {}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct PingRes {
    pub time_ms: TimestampMs,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SpaceGetParams {
    pub space_id: RemoteSpaceId,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct GetMessagesRes {
    pub messages: Vec<Option<MessageCreatedEvent>>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct InteractionAckParams {
    pub interaction_id: InteractionId,
    pub ack: InteractionAck,
}

/// Request metadata line sent right after [`UNIX_MEDIA_MAGIC`] on a Unix socket media stream.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MediaStreamReqHeader {
    Download {
        req: MediaDownloadReq,
    },
    Upload {
        expected_sender: PrincipalId,
        expected_mode: AccountMode,
        kind: MediaKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        mime: String,
        size_bytes: u64,
    },
}

/// Response metadata line sent by a Unix socket server before any raw download payload bytes.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MediaStreamResHeader {
    DownloadOk {
        mime: String,
        size_bytes: u64,
        sha256_hex: String,
    },
    UploadOk {
        res: MediaUploadRes,
    },
    Err {
        error: ChannelError,
    },
}

// ---------------------------------------------------------------------------------------------
// JSON-RPC 2.0 frame envelopes and strict parser.

#[derive(Serialize)]
struct RpcRequestEnvelope<'a, P: Serialize> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: &'a P,
}

#[derive(Serialize)]
struct RpcOkEnvelope<'a, R: Serialize> {
    jsonrpc: &'static str,
    id: u64,
    result: &'a R,
}

#[derive(Serialize)]
struct RpcErrEnvelope<'a> {
    jsonrpc: &'static str,
    id: u64,
    error: RpcErrorWire<'a>,
}

#[derive(Serialize)]
struct RpcErrorWire<'a> {
    code: i64,
    message: &'static str,
    data: &'a ChannelError,
}

#[derive(Serialize)]
struct RpcNotificationEnvelope<'a, P: Serialize> {
    jsonrpc: &'static str,
    method: &'a str,
    params: &'a P,
}

fn deserialize_present_raw<'de, D>(de: D) -> Result<Option<Box<RawValue>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Box::<RawValue>::deserialize(de).map(Some)
}

#[derive(Deserialize)]
struct RawRpcFrame {
    jsonrpc: String,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "deserialize_present_raw")]
    result: Option<Box<RawValue>>,
    #[serde(default)]
    error: Option<RawRpcError>,
}

#[derive(Deserialize)]
struct RawRpcError {
    #[allow(dead_code)]
    code: i64,
    #[serde(default)]
    data: Option<ChannelError>,
}

/// Classified valid JSON-RPC 2.0 frame.
#[derive(Debug)]
pub enum IncomingFrame {
    Response {
        id: u64,
        result: Result<Box<RawValue>, ChannelError>,
    },
    Request {
        id: u64,
        method: String,
        params: Option<Box<RawValue>>,
    },
    Notification {
        method: String,
        params: Option<Box<RawValue>>,
    },
}

/// Protocol framing error that terminates the transport without acking.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum WireFrameError {
    FrameTooLarge { bytes: usize, max_bytes: usize },
    MalformedJsonRpc { reason_code: &'static str },
}

/// Strictly validates and classifies one JSON-RPC 2.0 frame (`protocol.rs` §2, §10).
pub fn parse_incoming_frame(
    text: &str,
    max_frame_bytes: usize,
) -> Result<IncomingFrame, WireFrameError> {
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES_CEILING);
    if text.len() > cap {
        return Err(WireFrameError::FrameTooLarge {
            bytes: text.len(),
            max_bytes: cap,
        });
    }
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return Err(WireFrameError::MalformedJsonRpc {
            reason_code: "not_json_object",
        });
    }
    let raw: RawRpcFrame =
        serde_json::from_str(trimmed).map_err(|_| WireFrameError::MalformedJsonRpc {
            reason_code: "invalid_json",
        })?;
    if raw.jsonrpc != "2.0" {
        return Err(WireFrameError::MalformedJsonRpc {
            reason_code: "wrong_jsonrpc_version",
        });
    }

    match (raw.id, raw.method) {
        (Some(id), Some(method)) => Ok(IncomingFrame::Request {
            id,
            method,
            params: raw.params,
        }),
        (None, Some(method)) => Ok(IncomingFrame::Notification {
            method,
            params: raw.params,
        }),
        (Some(id), None) => {
            if let Some(err) = raw.error {
                let typed = err.data.unwrap_or_else(|| {
                    ChannelError::simple(
                        ChannelErrorCode::InternalError,
                        RetryDirective::Never,
                        ErrorScope::Operation,
                    )
                });
                Ok(IncomingFrame::Response {
                    id,
                    result: Err(typed),
                })
            } else if let Some(res) = raw.result {
                Ok(IncomingFrame::Response {
                    id,
                    result: Ok(res),
                })
            } else {
                Err(WireFrameError::MalformedJsonRpc {
                    reason_code: "missing_result_and_error",
                })
            }
        }
        (None, None) => Err(WireFrameError::MalformedJsonRpc {
            reason_code: "missing_id_and_method",
        }),
    }
}

/// Encodes one JSON-RPC 2.0 request frame and enforces `max_frame_bytes`.
pub fn encode_request<P: Serialize>(
    id: u64,
    method: &str,
    params: &P,
    max_frame_bytes: usize,
) -> Result<String, ChannelError> {
    let text = serde_json::to_string(&RpcRequestEnvelope {
        jsonrpc: "2.0",
        id,
        method,
        params,
    })
    .map_err(|_| ChannelError::invalid_field("params", "serialize_failed"))?;
    check_frame_size(&text, max_frame_bytes)?;
    Ok(text)
}

/// Encodes one JSON-RPC 2.0 success response frame and enforces `max_frame_bytes`.
pub fn encode_ok_response<R: Serialize>(
    id: u64,
    result: &R,
    max_frame_bytes: usize,
) -> Result<String, ChannelError> {
    let text = serde_json::to_string(&RpcOkEnvelope {
        jsonrpc: "2.0",
        id,
        result,
    })
    .map_err(|_| {
        ChannelError::simple(
            ChannelErrorCode::InternalError,
            RetryDirective::Never,
            ErrorScope::Operation,
        )
    })?;
    check_frame_size(&text, max_frame_bytes)?;
    Ok(text)
}

/// Encodes one JSON-RPC 2.0 structured error response frame.
pub fn encode_err_response(id: u64, error: &ChannelError) -> String {
    serde_json::to_string(&RpcErrEnvelope {
        jsonrpc: "2.0",
        id,
        error: RpcErrorWire {
            code: error.code.json_rpc_code(),
            message: error.code.as_code(),
            data: error,
        },
    })
    .unwrap_or_else(|_| {
        format!(
            r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":-32603,"message":"internal_error","data":{{"code":"internal_error","retry":{{"kind":"never"}},"scope":"operation","detail":{{"kind":"none"}}}}}}}}"#
        )
    })
}

/// Encodes one JSON-RPC 2.0 notification frame and enforces `max_frame_bytes`.
pub fn encode_notification<P: Serialize>(
    method: &str,
    params: &P,
    max_frame_bytes: usize,
) -> Result<String, ChannelError> {
    let text = serde_json::to_string(&RpcNotificationEnvelope {
        jsonrpc: "2.0",
        method,
        params,
    })
    .map_err(|_| ChannelError::invalid_field("params", "serialize_failed"))?;
    check_frame_size(&text, max_frame_bytes)?;
    Ok(text)
}

fn check_frame_size(text: &str, max_frame_bytes: usize) -> Result<(), ChannelError> {
    let cap = max_frame_bytes.min(MAX_FRAME_BYTES_CEILING);
    if text.len() > cap {
        return Err(ChannelError::limit_exceeded(
            ChannelErrorCode::ContentTooLarge,
            "max_frame_bytes",
            cap as u64,
            Some(text.len() as u64),
        ));
    }
    Ok(())
}

/// Decodes `params` into a strongly-typed request struct (defaulting missing params to `{}`).
pub fn decode_params<T: serde::de::DeserializeOwned>(
    params: Option<&RawValue>,
) -> Result<T, ChannelError> {
    let text = params.map_or("{}", RawValue::get);
    serde_json::from_str(text).map_err(|_| ChannelError::invalid_field("params", "invalid_shape"))
}

/// Validates a `hello` request and executes `driver.hello()` (enforcing exact `protocol_version == 2`).
pub async fn handle_hello(
    driver: &dyn ChannelDriver,
    params: Option<&RawValue>,
) -> Result<HelloOutcome, ChannelError> {
    let req: HelloParams = decode_params(params)?;
    if req.protocol_version != CHANNEL_PROTOCOL_VERSION {
        return Err(ChannelError {
            code: ChannelErrorCode::UnsupportedVersion,
            retry: RetryDirective::Never,
            scope: ErrorScope::Connection,
            detail: ErrorDetail::UnsupportedVersion {
                supported: vec![CHANNEL_PROTOCOL_VERSION],
            },
            platform_raw_code: None,
        });
    }
    if !req.enabled_capabilities.is_empty() {
        let _ = driver
            .configure_capabilities(ConfigureCapabilitiesReq {
                enabled_capabilities: req.enabled_capabilities,
            })
            .await;
    }
    let hello = driver.hello().await?;
    Ok(HelloOutcome {
        hello,
        hub_features: req.hub_features,
    })
}

/// Dispatches one post-`hello` RPC request (except `changes.subscribe`, which requires stream
/// ownership in the transport server) against any [`ChannelDriver`].
pub async fn dispatch_rpc_method(
    driver: &dyn ChannelDriver,
    id: u64,
    method: &str,
    params: Option<&RawValue>,
    max_frame_bytes: usize,
) -> String {
    let res: Result<String, ChannelError> = match method {
        METHOD_PING => driver
            .ping()
            .await
            .and_then(|time_ms| encode_ok_response(id, &PingRes { time_ms }, max_frame_bytes)),
        METHOD_HEALTH_GET => driver
            .health()
            .await
            .and_then(|h| encode_ok_response(id, &h, max_frame_bytes)),
        METHOD_SESSION_DISCONNECT => match decode_params::<DisconnectReq>(params) {
            Ok(req) => driver
                .disconnect(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_CAPABILITIES_CONFIGURE => match decode_params::<ConfigureCapabilitiesReq>(params) {
            Ok(req) => driver
                .configure_capabilities(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_CHANGES_ACK => match decode_params::<AckBatchReq>(params) {
            Ok(req) => driver
                .ack(req)
                .await
                .and_then(|()| encode_ok_response(id, &EmptyRes {}, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_SPACES_GET => match decode_params::<SpaceGetParams>(params) {
            Ok(req) => driver
                .get_space(&req.space_id)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_SPACES_LIST => match decode_params::<SpaceListReq>(params) {
            Ok(req) => driver
                .list_spaces(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_SPACES_MEMBERS => match decode_params::<MemberListReq>(params) {
            Ok(req) => driver
                .list_members(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_PEOPLE_LOOKUP => match decode_params::<ProfileLookupReq>(params) {
            Ok(req) => driver
                .lookup_principals(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_SPACES_OPEN_DIRECT => match decode_params::<OpenDirectSpaceReq>(params) {
            Ok(req) => driver
                .open_direct_space(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_MESSAGES_GET => match decode_params::<GetMessagesReq>(params) {
            Ok(req) => driver.get_messages(req).await.and_then(|messages| {
                encode_ok_response(id, &GetMessagesRes { messages }, max_frame_bytes)
            }),
            Err(e) => Err(e),
        },
        METHOD_MESSAGES_HISTORY => match decode_params::<HistoryReq>(params) {
            Ok(req) => driver
                .list_history(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_THREADS_HISTORY => match decode_params::<ThreadHistoryReq>(params) {
            Ok(req) => driver
                .list_thread_messages(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_MESSAGES_EXPAND_FORWARD => match decode_params::<ExpandForwardReq>(params) {
            Ok(req) => driver
                .expand_forward(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_MESSAGES_SEARCH => match decode_params::<SearchReq>(params) {
            Ok(req) => driver
                .search_messages(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_MESSAGES_SEND => match decode_params::<SendMessageReq>(params) {
            Ok(req) => driver
                .send_message(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_MESSAGES_EDIT => match decode_params::<EditMessageReq>(params) {
            Ok(req) => driver
                .edit_message(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_MESSAGES_DELETE => match decode_params::<DeleteMessageReq>(params) {
            Ok(req) => driver
                .delete_message(req)
                .await
                .and_then(|()| encode_ok_response(id, &EmptyRes {}, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_REACTIONS_MUTATE => match decode_params::<ReactionReq>(params) {
            Ok(req) => driver
                .mutate_reaction(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_MESSAGES_MARK_READ => match decode_params::<MarkReadReq>(params) {
            Ok(req) => driver
                .mark_read(req)
                .await
                .and_then(|()| encode_ok_response(id, &EmptyRes {}, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_SIGNALS_TYPING => match decode_params::<TypingReq>(params) {
            Ok(req) => driver
                .send_typing(req)
                .await
                .and_then(|()| encode_ok_response(id, &EmptyRes {}, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_INTERACTIONS_ACK => match decode_params::<InteractionAckParams>(params) {
            Ok(req) => driver
                .ack_interaction(&req.interaction_id, req.ack)
                .await
                .and_then(|()| encode_ok_response(id, &EmptyRes {}, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_PROFILE_CALL => match decode_params::<ProfileCallReq>(params) {
            Ok(req) => driver
                .profile_call(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_DIRECTORY_SELF_CONTEXT => driver
            .directory_self_context()
            .await
            .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
        METHOD_DIRECTORY_PEOPLE_LOOKUP => match decode_params::<DirectoryLookupReq>(params) {
            Ok(req) => driver
                .directory_lookup_people(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_DIRECTORY_DEPARTMENTS_LIST => match decode_params::<DepartmentListReq>(params) {
            Ok(req) => driver
                .directory_list_departments(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_DIRECTORY_DEPARTMENT_MEMBERS => {
            match decode_params::<DepartmentMembersReq>(params) {
                Ok(req) => driver
                    .directory_list_department_members(req)
                    .await
                    .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
                Err(e) => Err(e),
            }
        }
        METHOD_DIRECTORY_PEOPLE_SEARCH => match decode_params::<DirectorySearchReq>(params) {
            Ok(req) => driver
                .directory_search_people(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_TURNS_OPEN => match decode_params::<OpenTurnReq>(params) {
            Ok(req) => driver
                .open_turn(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_TURNS_EVENT => match decode_params::<TurnEventReq>(params) {
            Ok(req) => driver
                .push_turn_event(req)
                .await
                .and_then(|()| encode_ok_response(id, &EmptyRes {}, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_TURNS_CLOSE => match decode_params::<CloseTurnReq>(params) {
            Ok(req) => driver
                .close_turn(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_TURNS_PROMPT_APPROVAL => match decode_params::<PromptApprovalReq>(params) {
            Ok(req) => driver
                .prompt_approval(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_TURNS_SETTLE_APPROVAL => match decode_params::<SettleApprovalReq>(params) {
            Ok(req) => driver
                .settle_approval(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_TURNS_PROMPT_INPUT => match decode_params::<PromptHumanInputReq>(params) {
            Ok(req) => driver
                .prompt_human_input(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_TURNS_SETTLE_INPUT => match decode_params::<SettleHumanInputReq>(params) {
            Ok(req) => driver
                .settle_human_input(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        METHOD_TURNS_NOTIFY => match decode_params::<ProactiveNotifyReq>(params) {
            Ok(req) => driver
                .send_proactive_notify(req)
                .await
                .and_then(|r| encode_ok_response(id, &r, max_frame_bytes)),
            Err(e) => Err(e),
        },
        _ => Err(ChannelError::invalid_field("method", "unknown_method")),
    };
    match res {
        Ok(frame) => frame,
        Err(err) => encode_err_response(id, &err),
    }
}
