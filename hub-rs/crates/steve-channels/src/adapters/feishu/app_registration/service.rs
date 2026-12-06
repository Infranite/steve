//! Attempts on the database and their background work (poll, save, check and bind). The rules are
//! in the module docs.

mod polling;
use polling::{PollControl, PollReply};

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use steve_modules::accounts::connections::{BindExistingError, Connections, SecretError};
use steve_modules::vault::{VaultError, VaultResult};
use steve_modules::{ApiError, Caller, Modules};
use steve_store::feishu_registration::{self as repo, Registration as Row};
use steve_store::{R, W, uid};

pub use steve_store::feishu_registration::state;
use zeroize::Zeroizing;

use super::super::auth::{APP_ADAPTER, APP_SECRET, MintError};
use super::super::client::{self, NetworkKind, guard_url, scrub_detail};
use super::super::verify::{AppVerifyError, verify_app_with_timeout};
use super::protocol::{
    ARCHETYPE, Bases, Brand, MAX_INTERVAL_S, PATH, Poll, Secret, classify, parse_begin,
};

const BEGIN_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_TIMEOUT: Duration = Duration::from_secs(30);
/// The vault item's title while it belongs to the registration.
const ITEM_TITLE: &str = "飞书应用（注册中）";
/// The vault item holding the bearer ticket while pending.
const TICKET_TITLE: &str = "飞书应用注册确认码";
/// Its one field.
const TICKET_FIELD: &str = "device_code";

/// Our own error kinds and texts (never the provider's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Denied,
    Expired,
    Network,
    Provider,
    /// Decode-only legacy classification kept for pre-existing database rows; never written for new failures.
    VerifyFailed,
    VerifyTokenRejected,
    VerifyTokenNetwork,
    VerifyBotUnavailable,
    VerifyNotSelfBuilt,
    VerifyBrandMismatch,
    VerifyNetwork,
    VerifyTimeout,
    VerifyRateLimited,
    VerifyUpsertRejected,
    VerifyMissingCredentials,
    VerifyVaultUnavailable,
    Conflict,
    MemberGone,
    CredentialsLost,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ErrorMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feishu_code: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scene_type: Option<i64>,
}

impl ErrorMeta {
    fn is_empty(self) -> bool {
        self.feishu_code.is_none() && self.scene_type.is_none()
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredError {
    text: String,
    #[serde(flatten)]
    meta: ErrorMeta,
}

fn encode_error(kind: Kind, meta: ErrorMeta) -> String {
    let text = kind.text_with(meta);
    if meta.is_empty() {
        text
    } else {
        serde_json::to_string(&StoredError { text, meta }).unwrap_or_else(|_| kind.text().into())
    }
}

fn decode_error(raw: Option<&str>) -> (Option<String>, ErrorMeta) {
    let Some(s) = raw else {
        return (None, ErrorMeta::default());
    };
    if let Ok(parsed) = serde_json::from_str::<StoredError>(s) {
        return (Some(parsed.text), parsed.meta);
    }
    (Some(s.to_string()), ErrorMeta::default())
}

impl Kind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Network => "network",
            Self::Provider => "provider",
            Self::VerifyFailed => "verify_failed",
            Self::VerifyTokenRejected => "verify_token_rejected",
            Self::VerifyTokenNetwork => "verify_token_network",
            Self::VerifyBotUnavailable => "verify_bot_unavailable",
            Self::VerifyNotSelfBuilt => "verify_not_self_built",
            Self::VerifyBrandMismatch => "verify_brand_mismatch",
            Self::VerifyNetwork => "verify_network",
            Self::VerifyTimeout => "verify_timeout",
            Self::VerifyRateLimited => "verify_rate_limited",
            Self::VerifyUpsertRejected => "verify_upsert_rejected",
            Self::VerifyMissingCredentials => "verify_missing_credentials",
            Self::VerifyVaultUnavailable => "verify_vault_unavailable",
            Self::Conflict => "conflict",
            Self::MemberGone => "member_gone",
            Self::CredentialsLost => "credentials_lost",
        }
    }

    /// The kind of a stored `error_kind` code.
    pub fn from_code(code: &str) -> Option<Self> {
        [
            Self::Denied,
            Self::Expired,
            Self::Network,
            Self::Provider,
            Self::VerifyFailed,
            Self::VerifyTokenRejected,
            Self::VerifyTokenNetwork,
            Self::VerifyBotUnavailable,
            Self::VerifyNotSelfBuilt,
            Self::VerifyBrandMismatch,
            Self::VerifyNetwork,
            Self::VerifyTimeout,
            Self::VerifyRateLimited,
            Self::VerifyUpsertRejected,
            Self::VerifyMissingCredentials,
            Self::VerifyVaultUnavailable,
            Self::Conflict,
            Self::MemberGone,
            Self::CredentialsLost,
        ]
        .into_iter()
        .find(|k| k.code() == code)
    }

    /// [`Kind::text`] in the request's language, for API answers.
    pub fn message(self) -> String {
        match self {
            Self::Denied => steve_i18n::t!("channels.registration.denied"),
            Self::Expired => steve_i18n::t!("channels.registration.expired"),
            Self::Network => steve_i18n::t!("channels.registration.network"),
            Self::Provider => steve_i18n::t!("channels.registration.provider"),
            Self::VerifyFailed => steve_i18n::t!("channels.registration.verify_failed"),
            Self::VerifyTokenRejected => {
                steve_i18n::t!("channels.registration.verify_token_rejected")
            }
            Self::VerifyTokenNetwork => {
                steve_i18n::t!("channels.registration.verify_token_network")
            }
            Self::VerifyBotUnavailable => {
                steve_i18n::t!("channels.registration.verify_bot_unavailable")
            }
            Self::VerifyNotSelfBuilt => {
                steve_i18n::t!("channels.registration.verify_not_self_built")
            }
            Self::VerifyBrandMismatch => {
                steve_i18n::t!("channels.registration.verify_brand_mismatch")
            }
            Self::VerifyNetwork => steve_i18n::t!("channels.registration.verify_network"),
            Self::VerifyTimeout => steve_i18n::t!("channels.registration.verify_timeout"),
            Self::VerifyRateLimited => {
                steve_i18n::t!("channels.registration.verify_rate_limited")
            }
            Self::VerifyUpsertRejected => {
                steve_i18n::t!("channels.registration.verify_upsert_rejected")
            }
            Self::VerifyMissingCredentials => {
                steve_i18n::t!("channels.registration.verify_missing_credentials")
            }
            Self::VerifyVaultUnavailable => {
                steve_i18n::t!("channels.registration.verify_vault_unavailable")
            }
            Self::Conflict => steve_i18n::t!("channels.registration.conflict"),
            Self::MemberGone => steve_i18n::t!("channels.registration.member_gone"),
            Self::CredentialsLost => steve_i18n::t!("channels.registration.credentials_lost"),
        }
    }

    pub(crate) fn message_with(self, meta: ErrorMeta) -> String {
        match (self, meta.feishu_code, meta.scene_type) {
            (Self::VerifyTokenRejected, Some(code), _) => {
                steve_i18n::t!(
                    "channels.registration.verify_token_rejected_code",
                    code = code
                )
            }
            (Self::VerifyBotUnavailable, Some(code), _) => {
                steve_i18n::t!(
                    "channels.registration.verify_bot_unavailable_code",
                    code = code
                )
            }
            (Self::VerifyNotSelfBuilt, _, Some(scene_type)) => {
                steve_i18n::t!(
                    "channels.registration.verify_not_self_built_scene",
                    scene_type = scene_type
                )
            }
            (Self::VerifyNotSelfBuilt, Some(code), None) => {
                steve_i18n::t!(
                    "channels.registration.verify_not_self_built_code",
                    code = code
                )
            }
            (Self::VerifyBrandMismatch, Some(code), _) => {
                steve_i18n::t!(
                    "channels.registration.verify_brand_mismatch_code",
                    code = code
                )
            }
            (Self::VerifyRateLimited, Some(code), _) => {
                steve_i18n::t!(
                    "channels.registration.verify_rate_limited_code",
                    code = code
                )
            }
            _ => self.message(),
        }
    }

    /// The text stored in `error` (zh-CN); answers show [`Kind::message`] for its `error_kind`.
    pub fn text(self) -> &'static str {
        match self {
            Self::Denied => "你在飞书里拒绝了创建应用",
            Self::Expired => "确认码已经过期，请重新开始",
            Self::Network => "暂时连不上飞书，稍后再试",
            Self::Provider => "飞书没有完成这次创建，请重新开始",
            Self::VerifyFailed => {
                "应用已经创建，但 Steve 用它连接平台没有成功；凭据已保存，可以重试"
            }
            Self::VerifyTokenRejected => {
                "平台拒绝了这组应用凭据（可能是刚创建尚未生效、被停用或密钥不匹配），请稍等片刻再重试连接检查"
            }
            Self::VerifyTokenNetwork => {
                "换取应用访问令牌时连不上平台或服务端暂不可用，请稍后重试连接检查"
            }
            Self::VerifyBotUnavailable => {
                "这个应用的机器人能力还不能用：请到开发者后台开启机器人能力并发布一个版本，再回来重试连接检查"
            }
            Self::VerifyNotSelfBuilt => {
                "这个应用不是企业自建应用，Steve 只支持企业自建应用：请在开发者后台创建企业自建应用后再接入"
            }
            Self::VerifyBrandMismatch => {
                "飞书和 Lark 版本与当前应用不匹配：请核对应用所在的平台并重新发起连接"
            }
            Self::VerifyNetwork => "验证机器人连接时网络不通，请稍后点击“重试连接检查”",
            Self::VerifyTimeout => "连接平台检查机器人时超时，请确认网络畅通后重试连接检查",
            Self::VerifyRateLimited => "平台请求过于频繁被暂时限制，请稍等片刻再点击“重试连接检查”",
            Self::VerifyUpsertRejected => {
                "应用凭据已保存，但未能绑定到当前工作空间的连接规则；请检查已有连接或账号归属后重试"
            }
            Self::VerifyMissingCredentials => {
                "本地保存的应用凭据不完整，请取消本次连接后重新开始，或在开发者后台查看凭据并用“使用已有应用”接入"
            }
            Self::VerifyVaultUnavailable => {
                "本机保险箱暂时不可用，暂时无法读取已保存的应用凭据（凭据仍保留在本地，请勿取消）；请解锁保险箱、恢复密钥、允许钥匙串访问或等待密钥轮换完成后点击“重试连接检查”"
            }
            Self::Conflict => "这个应用已经接入了，没有替换已有的连接",
            Self::MemberGone => "发起人已经不在这个工作空间，没有接入",
            Self::CredentialsLost => {
                "飞书那边可能已经创建了应用，但 Steve 没有收到凭据；请在开发者后台重置 App Secret 后用“使用已有应用”接入"
            }
        }
    }

    pub(crate) fn text_with(self, meta: ErrorMeta) -> String {
        match (self, meta.feishu_code, meta.scene_type) {
            (Self::VerifyTokenRejected, Some(code), _) => {
                format!(
                    "平台拒绝了这组应用凭据（返回码 {code}，可能是刚创建尚未生效、被停用或密钥不匹配），请稍等片刻再重试连接检查"
                )
            }
            (Self::VerifyBotUnavailable, Some(code), _) => {
                format!(
                    "这个应用的机器人能力还不能用（返回码 {code}）：请到开发者后台开启机器人能力并发布一个版本，再回来重试连接检查"
                )
            }
            (Self::VerifyNotSelfBuilt, _, Some(scene_type)) => {
                format!(
                    "这个应用不是企业自建应用（应用类型编号 {scene_type}），Steve 只支持企业自建应用：请在开发者后台创建企业自建应用后再接入"
                )
            }
            (Self::VerifyNotSelfBuilt, Some(code), None) => {
                format!(
                    "这个应用不是企业自建应用（返回码 {code}），Steve 只支持企业自建应用：请在开发者后台创建企业自建应用后再接入"
                )
            }
            (Self::VerifyBrandMismatch, Some(code), _) => {
                format!(
                    "飞书和 Lark 版本与当前应用不匹配（返回码 {code}）：请核对应用所在的平台并重新发起连接"
                )
            }
            (Self::VerifyRateLimited, Some(code), _) => {
                format!(
                    "平台请求过于频繁被暂时限制（返回码 {code}），请稍等片刻再点击“重试连接检查”"
                )
            }
            _ => self.text().to_string(),
        }
    }
}

trait RegistrationView {
    fn who(&self) -> Caller;
    fn brand(&self) -> Brand;
    fn out(&self) -> Value;
}

impl RegistrationView for Row {
    fn who(&self) -> Caller {
        Caller {
            ws: self.ws.clone(),
            me: self.initiator.clone(),
        }
    }
    fn brand(&self) -> Brand {
        Brand::parse(&self.brand).unwrap_or(Brand::Feishu)
    }
    /// The API view: no device code, no secret, no App ID; the code and page only while pending.
    fn out(&self) -> Value {
        let pending = self.state == state::PENDING;
        let mut v = json!({
            "id": self.id,
            "brand": self.brand,
            "state": self.state,
            "expires_at": self.expires_at,
            "interval": self.interval_s,
            "app_may_exist": self.app_may_exist,
        });
        let o = v.as_object_mut().expect("object");
        let mut put = |k: &str, x: &Option<String>| {
            if let Some(x) = x {
                o.insert(k.into(), json!(x));
            }
        };
        if pending {
            put("verification_uri_complete", &self.verification_uri_complete);
            put("user_code", &self.user_code);
        }
        put("connection_id", &self.connection_id);
        put("account_id", &self.account_id);
        // the stored text is zh-CN: an answer words a known kind in the request's language
        let (raw_text, meta) = decode_error(self.error.as_deref());
        let error = match self.error_kind.as_deref().and_then(Kind::from_code) {
            Some(k) if raw_text.is_some() => Some(k.message_with(meta)),
            _ => raw_text,
        };
        put("error", &error);
        put("error_kind", &self.error_kind);
        if let Some(code) = meta.feishu_code {
            o.insert("feishu_code".into(), json!(code));
        }
        if let Some(scene) = meta.scene_type {
            o.insert("scene_type".into(), json!(scene));
        }
        v
    }
}

fn store_err(e: impl std::fmt::Display) -> ApiError {
    ApiError::Internal(format!("注册记录读写失败：{e}"))
}

#[derive(Default)]
struct TaskMarks {
    running: HashSet<String>,
    reverify: HashSet<String>,
}

/// Feishu / Lark app registrations of one Hub.
#[derive(Clone)]
pub struct Registrations {
    conns: Connections,
    bases: Arc<Bases>,
    /// One second in the Hub; tests shorten it (intervals are counted in it).
    tick: Duration,
    /// Per-HTTP-call timeout when verifying a saved credential (tests shorten it).
    verify_timeout: Duration,
    tasks: Arc<Mutex<TaskMarks>>,
    /// One begin at a time per person and workspace (held across the provider call, not a DB lock).
    begins: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Removes a running mark when its task ends (or panics).
struct Running {
    tasks: Arc<Mutex<TaskMarks>>,
    key: String,
    disarmed: bool,
}

impl Running {
    fn new(tasks: Arc<Mutex<TaskMarks>>, key: String) -> Self {
        Self {
            tasks,
            key,
            disarmed: false,
        }
    }

    fn release_locked(&mut self, marks: &mut TaskMarks) {
        marks.running.remove(&self.key);
        self.disarmed = true;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.disarmed {
            lock(&self.tasks).running.remove(&self.key);
        }
    }
}

impl Registrations {
    pub fn new(conns: Connections, bases: Bases) -> Self {
        Self {
            conns,
            bases: Arc::new(bases),
            tick: Duration::from_secs(1),
            verify_timeout: client::TIMEOUT,
            tasks: Arc::new(Mutex::new(TaskMarks::default())),
            begins: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// The unit of `interval` (tests).
    pub fn with_tick(mut self, tick: Duration) -> Self {
        self.tick = tick;
        self
    }

    /// Timeout per verification HTTP request (tests).
    pub fn with_verify_timeout(mut self, timeout: Duration) -> Self {
        self.verify_timeout = timeout;
        self
    }

    /// Whether a background poll or verification worker is currently running for `id`.
    pub fn has_background_task(&self, id: &str) -> bool {
        let marks = lock(&self.tasks);
        marks.running.contains(&format!("poll:{id}"))
            || marks.running.contains(&format!("verify:{id}"))
    }

    fn is_running(&self, kind: &str, id: &str) -> bool {
        lock(&self.tasks).running.contains(&format!("{kind}:{id}"))
    }

    fn modules(&self) -> &Modules {
        self.conns.modules()
    }

    fn now(&self) -> i64 {
        self.modules().clock.now()
    }

    fn read<T>(&self, f: impl FnOnce(&mut R<'_>) -> steve_store::Result<T>) -> VaultResult<T> {
        Ok(self.modules().store.read(f).map_err(store_err)?)
    }

    fn write<T>(&self, f: impl FnOnce(&mut W<'_>) -> VaultResult<T>) -> VaultResult<T> {
        self.modules().store.write(f)
    }

    /// The caller's own attempt `id` (404 for anyone else's).
    fn own(&self, who: &Caller, id: &str) -> VaultResult<Row> {
        self.read(|c| repo::get(c, id))?
            .filter(|r| r.ws == who.ws && r.initiator == who.me)
            .ok_or_else(|| ApiError::not_found("应用注册").into())
    }

    /// Settles an overdue `pending` row as expired (any reader may); returns whether it did.
    fn settle_overdue(&self, tx: &mut W<'_>, r: &Row) -> VaultResult<bool> {
        if r.state != state::PENDING || r.expires_at > self.now() {
            return Ok(false);
        }
        // a running poll ends its own attempt (it may be saving a credential issued in time)
        if self.is_running("poll", &r.id) {
            return Ok(false);
        }
        self.drop_ticket(tx, &r.id)?;
        Ok(repo::finish_pending(
            tx,
            &r.id,
            state::EXPIRED,
            (Kind::Expired.text(), Kind::Expired.code()),
            false,
            self.now(),
        )?)
    }

    /// Destroys the row's bearer ticket (in `tx`) and forgets it.
    fn drop_ticket(&self, tx: &mut W<'_>, id: &str) -> VaultResult<()> {
        let Some(r) = repo::get(tx, id)? else {
            return Ok(());
        };
        if let Some(item) = &r.device_item {
            self.conns.destroy_item(tx, &r.ws, &r.initiator, item)?;
            repo::clear_ticket(tx, id)?;
        }
        Ok(())
    }

    /// The bearer ticket, decrypted for one poll (logged as internal use). `Ok(None)`: it is gone
    /// for good (no item, destroyed, no field); `Err`: could not be read now (store or key service),
    /// try again later — never treated as gone.
    async fn ticket(&self, r: &Row) -> Result<Option<Zeroizing<String>>, ()> {
        let Some(item) = r.device_item.clone() else {
            return Ok(None);
        };
        let (conns, ws, id) = (self.conns.clone(), r.ws.clone(), r.id.clone());
        let res = tokio::task::spawn_blocking(move || {
            conns
                .vault()
                .with_credential(&ws, &item, &id, "应用注册", |c| {
                    c.text(TICKET_FIELD).map(|v| Zeroizing::new(v.to_string()))
                })
        })
        .await
        .map_err(|_| ())?;
        match res {
            Ok(v) => Ok(v),
            Err(VaultError::Api(ApiError::NotFound(_))) => Ok(None),
            Err(_) => Err(()),
        }
    }

    /// `GET current`: the caller's active attempt here, after settling an overdue one.
    pub fn current(&self, who: &Caller) -> VaultResult<Option<Value>> {
        let r = self.read(|c| repo::for_initiator(c, &who.ws, &who.me))?;
        let Some(r) = r else { return Ok(None) };
        let settled = self.write(|tx| self.settle_overdue(tx, &r))?;
        if settled {
            return Ok(None);
        }
        self.ensure_running(&r);
        Ok(Some(r.out()))
    }

    /// `GET :id`.
    pub fn get(&self, who: &Caller, id: &str) -> VaultResult<Value> {
        let r = self.own(who, id)?;
        if self.write(|tx| self.settle_overdue(tx, &r))? {
            return Ok(self.own(who, id)?.out());
        }
        self.ensure_running(&r);
        Ok(r.out())
    }

    /// `POST`: the caller's active attempt if there is one, else a new begin. Begins of one person
    /// in one workspace run one at a time, so a double click asks the provider once.
    pub async fn begin(&self, who: &Caller, brand: Brand) -> VaultResult<Value> {
        let gate = lock(&self.begins)
            .entry(format!("{}\u{1f}{}", who.ws, who.me))
            .or_default()
            .clone();
        let _one = gate.lock().await;
        if let Some(v) = self.current(who)? {
            return Ok(v);
        }
        // preflight before anything leaves the Hub: a member here, and a vault that can seal
        if !self.read(|c| steve_store::settings::user_is_member(c, &who.ws, &who.me))? {
            return Err(ApiError::forbidden(steve_i18n::t!("channels.error.not_member")).into());
        }
        drop(
            self.conns
                .prepare_credential(
                    who,
                    TICKET_TITLE,
                    vec![(TICKET_FIELD.to_string(), Zeroizing::new("-".into()))],
                )
                .await?,
        );
        let url = format!("{}{PATH}", self.bases.accounts(Brand::Feishu));
        let form = [
            ("action", "begin"),
            ("archetype", ARCHETYPE),
            ("auth_method", "client_secret"),
            ("request_user_info", "open_id tenant_brand"),
        ];
        let (status, v) = self
            .post(&url, &form, BEGIN_TIMEOUT)
            .await
            .map_err(|k| ApiError::rule(k.message()))?;
        let b = (status < 400)
            .then(|| parse_begin(&v, &self.bases, brand))
            .flatten()
            .ok_or_else(|| {
                tracing::warn!(status, "feishu app registration: begin refused");
                ApiError::rule(Kind::Provider.message())
            })?;
        // the ticket is sealed now and written with the row (never in plain text)
        let ticket = self
            .conns
            .prepare_credential(
                who,
                TICKET_TITLE,
                vec![(TICKET_FIELD.to_string(), b.device_code.clone())],
            )
            .await?;
        let now = self.now();
        let id = uid("reg");
        let conns = self.conns.clone();
        let inserted = self.write(|tx| {
            // a concurrent begin of the same person won the slot: answer with theirs
            if let Some(r) = repo::for_initiator(tx, &who.ws, &who.me)? {
                return Ok(Err(r));
            }
            let item = conns.insert_prepared(tx, &ticket)?;
            repo::create(
                tx,
                repo::NewRegistration {
                    id: &id,
                    ws: &who.ws,
                    initiator: &who.me,
                    requested_brand: brand.code(),
                    brand: Brand::Feishu.code(),
                    device_item: &item,
                    user_code: &b.user_code,
                    page: &b.verification_uri_complete,
                    interval_s: b.interval_s,
                    expires_at: now + b.expire_s * 1000,
                    now,
                },
            )?;
            Ok(Ok(()))
        })?;
        let r = match inserted {
            Ok(()) => self.own(who, &id)?,
            Err(theirs) => theirs,
        };
        tracing::info!(registration = %r.id, brand = brand.code(), "feishu app registration begun");
        self.ensure_running(&r);
        Ok(r.out())
    }

    /// `POST :id/cancel`: commits before or after a binding, never in between (the write lock).
    pub fn cancel(&self, who: &Caller, id: &str) -> VaultResult<Value> {
        let r = self.own(who, id)?;
        let conns = self.conns.clone();
        let now = self.now();
        self.write(|tx| {
            let Some(cur) = repo::get(tx, &r.id)? else {
                return Ok(());
            };
            if !state::ACTIVE.contains(&cur.state.as_str()) {
                return Ok(());
            }
            for item in [&cur.vault_item, &cur.device_item].into_iter().flatten() {
                conns.destroy_item(tx, &cur.ws, &cur.initiator, item)?;
            }
            repo::cancel(tx, &cur.id, now)?;
            Ok(())
        })?;
        tracing::info!(registration = %r.id, "feishu app registration cancel requested");
        Ok(self.own(who, id)?.out())
    }

    /// `POST :id/retry`: checks the saved credential again (`credentials_saved` only).
    pub fn retry(&self, who: &Caller, id: &str) -> VaultResult<Value> {
        let r = self.own(who, id)?;
        let now = self.now();
        let queued = self.write(|tx| Ok(repo::request_retry(tx, &r.id, now)?))?;
        if !queued {
            return Err(
                ApiError::conflict(steve_i18n::t!("channels.error.nothing_to_retry")).into(),
            );
        }
        self.spawn_verify(r.id.clone());
        Ok(self.own(who, id)?.out())
    }

    /// At start: resumes every attempt a stop interrupted (pending until its own deadline, a
    /// half-done check, a saved credential not yet checked). Returns how many it picked up.
    pub fn resume(&self) -> VaultResult<usize> {
        let now = self.now();
        let rows = self.read(|r| repo::active(r))?;
        let mut n = 0;
        for r in rows {
            match r.state.as_str() {
                state::PENDING if r.expires_at <= now => {
                    self.write(|tx| self.settle_overdue(tx, &r))?;
                }
                state::PENDING => {
                    self.spawn_poll(r.id.clone(), true);
                    n += 1;
                }
                state::VERIFYING => {
                    // stopped mid-check: the binding never committed (it would have said succeeded)
                    if self.write(|tx| Ok(repo::retry_interrupted_check(tx, &r.id, now)?))? {
                        self.spawn_verify(r.id.clone());
                        n += 1;
                    }
                }
                _ if r.error.is_none() && r.error_kind.is_none() => {
                    self.spawn_verify(r.id.clone());
                    n += 1;
                }
                _ => {}
            }
        }
        Ok(n)
    }

    /// The background work an active row needs, if it is not running.
    fn ensure_running(&self, r: &Row) {
        match r.state.as_str() {
            state::PENDING => self.spawn_poll(r.id.clone(), false),
            state::SAVED if r.error.is_none() && r.error_kind.is_none() => {
                self.spawn_verify(r.id.clone())
            }
            // verifying with no check running (it died): check again
            state::VERIFYING if !self.is_running("verify", &r.id) => {
                let now = self.now();
                let reset = self.write(|tx| Ok(repo::retry_interrupted_check(tx, &r.id, now)?));
                if matches!(reset, Ok(true)) {
                    self.spawn_verify(r.id.clone());
                }
            }
            _ => {}
        }
    }

    fn mark(&self, key: String) -> Option<Running> {
        let mut m = lock(&self.tasks);
        if !m.running.insert(key.clone()) {
            return None;
        }
        Some(Running::new(self.tasks.clone(), key))
    }

    fn spawn_poll(&self, id: String, resumed: bool) {
        let Some(mark) = self.mark(format!("poll:{id}")) else {
            return;
        };
        let me = self.clone();
        tokio::spawn(async move {
            let _mark = mark;
            if let Err(e) = me.poll_until_done(&id, resumed).await {
                tracing::error!(registration = %id, "feishu app registration poll stopped: {e}");
            }
        });
    }

    fn finish_verify_iteration(&self, id: &str, guard: &mut Running) -> bool {
        let mut m = lock(&self.tasks);
        if m.reverify.remove(id) {
            true
        } else {
            guard.release_locked(&mut m);
            false
        }
    }

    async fn run_verify_loop(self, id: String, mut guard: Running) {
        loop {
            if let Err(e) = self.verify(&id).await {
                // an internal failure mid-check: back to a retryable saved credential, never stuck
                tracing::error!(registration = %id, "feishu app registration check stopped: {e}");
                if let Err(e) = self.back_to_saved(&id, Kind::Network, ErrorMeta::default()) {
                    tracing::error!(registration = %id, "feishu app registration: could not reset: {e}");
                }
            }
            if !self.finish_verify_iteration(&id, &mut guard) {
                break;
            }
        }
    }

    fn spawn_verify(&self, id: String) {
        let key = format!("verify:{id}");
        let guard = {
            let mut m = lock(&self.tasks);
            if !m.running.insert(key.clone()) {
                m.reverify.insert(id);
                return;
            }
            Running::new(self.tasks.clone(), key)
        };
        tokio::spawn(self.clone().run_verify_loop(id, guard));
    }

    /// A form POST on one of our hosts; the JSON answer whatever the status (poll errors come
    /// with 400). Never puts the URL, the form or the answer in an error.
    async fn post(
        &self,
        url: &str,
        form: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<(u16, Value), Kind> {
        if guard_url(url).is_err() {
            return Err(Kind::Network);
        }
        let res = self
            .conns
            .http()
            .post(url)
            .form(form)
            .timeout(timeout)
            .send()
            .await
            .map_err(|_| Kind::Network)?;
        let status = res.status().as_u16();
        let bytes = res.bytes().await.map_err(|_| Kind::Network)?;
        let v = serde_json::from_slice::<Value>(&bytes).map_err(|_| Kind::Provider)?;
        Ok((status, v))
    }

    /// Ends a pending row in a terminal state (if it is still pending).
    fn end(&self, id: &str, st: &str, kind: Kind, may_exist: bool) -> VaultResult<()> {
        let now = self.now();
        self.write(|tx| {
            if repo::finish_pending(tx, id, st, (kind.text(), kind.code()), may_exist, now)? {
                self.drop_ticket(tx, id)?;
            }
            Ok(())
        })
    }

    async fn poll_until_done(&self, id: &str, resumed: bool) -> VaultResult<()> {
        let mut first = true;
        let mut slept = false;
        loop {
            let Some(r) = self.read(|c| repo::get(c, id))? else {
                return Ok(());
            };
            if r.state != state::PENDING {
                return Ok(());
            }
            if r.expires_at <= self.now() {
                // after a restart the credential may have been issued and missed
                let kind = if resumed {
                    Kind::CredentialsLost
                } else {
                    Kind::Expired
                };
                return self.end(id, state::EXPIRED, kind, resumed);
            }
            // wait between polls (not before the first, nor right after a brand switch); then
            // reload and re-check state and deadline before polling
            if !first && !slept {
                let wait = self
                    .tick
                    .saturating_mul(r.interval_s.clamp(1, MAX_INTERVAL_S) as u32);
                let left_ms = (r.expires_at - self.now()).max(0) as u64;
                self.modules()
                    .clock
                    .sleep(wait.min(Duration::from_millis(left_ms).max(self.tick)))
                    .await;
                slept = true;
                continue;
            }
            first = false;
            slept = false;
            let code = match self.ticket(&r).await {
                Ok(Some(c)) => c,
                Ok(None) => {
                    tracing::warn!(registration = %id, "feishu app registration: ticket gone");
                    return self.end(id, state::FAILED, Kind::Provider, resumed);
                }
                Err(()) => {
                    // the vault could not be read now: keep the ticket, try again within the deadline
                    tracing::warn!(registration = %id, "feishu app registration: ticket not readable now, retrying");
                    continue;
                }
            };
            let v = match self.request_poll(id, &r, code.as_str(), resumed).await? {
                PollReply::Answer(v) => v,
                PollReply::Retry => continue,
                PollReply::Finished => return Ok(()),
            };
            match self.apply_poll_response(id, &r, &v, resumed).await? {
                PollControl::Wait => {}
                PollControl::Switched => first = true,
                PollControl::Finished => return Ok(()),
            }
        }
    }

    fn set_interval(&self, id: &str, n: i64) -> VaultResult<()> {
        let now = self.now();
        self.write(|tx| {
            repo::set_interval(tx, id, n, now)?;
            Ok(())
        })
    }

    /// The issued credential: sealed now, written with the row's move to `credentials_saved` — or
    /// not at all when the row left `pending` meanwhile (cancelled: nothing is kept, the provider's
    /// app may exist).
    async fn save(&self, r: &Row, client_id: &str, secret: Secret) -> VaultResult<()> {
        let who = r.who();
        let fields = vec![(APP_SECRET.to_string(), secret.0)];
        let prepared = self
            .conns
            .prepare_credential(&who, ITEM_TITLE, fields)
            .await?;
        let (conns, now) = (self.conns.clone(), self.now());
        let me = self.clone();
        let saved = me.write(|tx| {
            // still pending, or ended by its deadline meanwhile (the credential was issued in time:
            // keep it); a cancel is never overridden
            let still = repo::can_save(
                tx,
                &r.id,
                [Kind::Expired.code(), Kind::CredentialsLost.code()],
            )?;
            if !still {
                repo::mark_app_may_exist(tx, &r.id, now)?;
                return Ok(false);
            }
            let item = conns.insert_prepared(tx, &prepared)?;
            // kept even if the initiator left (the only copy of the secret), but never bound for them
            let member = steve_store::settings::user_is_member(tx, &r.ws, &r.initiator)?;
            let error = (!member).then(|| (Kind::MemberGone.text(), Kind::MemberGone.code()));
            repo::save(tx, &r.id, &item, client_id, error, now)?;
            self.drop_ticket(tx, &r.id)?;
            Ok(true)
        })?;
        if saved {
            tracing::info!(registration = %r.id, "feishu app registration: credential saved");
        } else {
            tracing::info!(registration = %r.id, "feishu app registration: issued after cancel, not kept");
        }
        Ok(())
    }

    /// Checks the saved credential and binds a new bot connection on it.
    async fn verify(&self, id: &str) -> VaultResult<()> {
        let now = self.now();
        let claimed = self.write(|w| Ok(repo::claim_verification(w, id, now)?))?;
        if !claimed {
            return Ok(());
        }
        let Some(r) = self.read(|c| repo::get(c, id))? else {
            return Ok(());
        };
        let member =
            self.read(|c| steve_store::settings::user_is_member(c, &r.ws, &r.initiator))?;
        if !member {
            return self.record_verify_failure(
                &r,
                VerifyFailure {
                    stage: "member",
                    kind: Kind::MemberGone,
                    meta: ErrorMeta::default(),
                    log_detail: "initiating user is no longer a workspace member".into(),
                },
                &[],
            );
        }
        let (Some(item), Some(app_id)) = (
            r.vault_item.clone().filter(|s| !s.trim().is_empty()),
            r.client_id.clone().filter(|s| !s.trim().is_empty()),
        ) else {
            return self.record_verify_failure(
                &r,
                VerifyFailure {
                    stage: "credential",
                    kind: Kind::VerifyMissingCredentials,
                    meta: ErrorMeta::default(),
                    log_detail: format!(
                        "missing registration credential fields (has_vault_item={}, has_client_id={})",
                        r.vault_item.as_deref().is_some_and(|s| !s.trim().is_empty()),
                        r.client_id.as_deref().is_some_and(|s| !s.trim().is_empty()),
                    ),
                },
                &[],
            );
        };
        let Some(polled_brand) = Brand::parse(&r.brand) else {
            return self.record_verify_failure(
                &r,
                VerifyFailure {
                    stage: "config",
                    kind: Kind::VerifyBrandMismatch,
                    meta: ErrorMeta::default(),
                    log_detail: format!("unrecognized registration brand: {}", r.brand),
                },
                &[],
            );
        };
        let brand_mismatch =
            !r.switched && Brand::parse(&r.brand_requested).is_some_and(|req| req != polled_brand);
        let mut config = json!({"app_id": app_id, "domain": r.brand});
        if let Some(b) = &self.bases.api_base {
            config["api_base"] = json!(b);
        }
        let rid = id.to_string();
        let (ws, initiator) = (r.ws.clone(), r.initiator.clone());
        let gone = Arc::new(Mutex::new(false));
        let gone_in = gone.clone();
        let timeout = self.verify_timeout;
        let known_secrets = Arc::new(Mutex::new(Vec::<Zeroizing<String>>::new()));
        let known_for_verify = known_secrets.clone();
        let res = self
            .conns
            .bind_existing(
                &r.who(),
                APP_ADAPTER,
                &item,
                config,
                Vec::new(),
                None,
                move |cx| async move {
                    verify_app_with_timeout(&cx, timeout, Some(known_for_verify)).await
                },
                move |w, done| {
                    if !steve_store::settings::user_is_member(w, &ws, &initiator)? {
                        *lock(&gone_in) = true;
                        return Err(VaultError::Api(ApiError::conflict(Kind::MemberGone.text())));
                    }
                    if !repo::bound(
                        w,
                        &rid,
                        &done.connection_id,
                        &done.account_id,
                        steve_store::now(),
                    )? {
                        return Err(VaultError::Api(ApiError::conflict("这次注册已经取消")));
                    }
                    Ok(())
                },
            )
            .await;
        match res {
            Ok(d) => {
                tracing::info!(registration = %id, connection = %d.connection_id, "feishu app registration succeeded");
                Ok(())
            }
            Err(BindExistingError::Guard(_)) if *lock(&gone) => self.record_verify_failure(
                &r,
                VerifyFailure {
                    stage: "guard",
                    kind: Kind::MemberGone,
                    meta: ErrorMeta::default(),
                    log_detail: "initiating user left workspace before connection commit".into(),
                },
                &[],
            ),
            Err(BindExistingError::Guard(_)) => {
                tracing::info!(
                    registration = %id,
                    "feishu app registration: binding rolled back (registration cancelled)"
                );
                Ok(())
            }
            Err(BindExistingError::Verify(e)) => {
                let failure = classify_verify_error(e, brand_mismatch);
                let known = lock(&known_secrets).clone();
                self.record_verify_failure(&r, failure, &known)
            }
            Err(BindExistingError::Upsert(e)) => {
                let known = lock(&known_secrets).clone();
                self.record_verify_failure(&r, classify_vault_error("upsert", e), &known)
            }
            Err(BindExistingError::Setup(e)) => {
                let known = lock(&known_secrets).clone();
                self.record_verify_failure(&r, classify_vault_error("setup", e), &known)
            }
        }
    }

    fn record_verify_failure(
        &self,
        r: &Row,
        failure: VerifyFailure,
        known_secrets: &[Zeroizing<String>],
    ) -> VaultResult<()> {
        let recorded = self.back_to_saved(&r.id, failure.kind, failure.meta)?;
        if recorded {
            let secret_refs: Vec<&str> = known_secrets.iter().map(|s| s.as_str()).collect();
            let scrubbed_detail = scrub_detail(&failure.log_detail, &secret_refs);
            tracing::warn!(
                registration = %r.id,
                brand = %r.brand,
                brand_requested = %r.brand_requested,
                stage = failure.stage,
                error_kind = failure.kind.code(),
                feishu_code = failure.meta.feishu_code,
                scene_type = failure.meta.scene_type,
                detail = %scrubbed_detail,
                "feishu app registration: verification failed (credential kept)"
            );
        } else {
            tracing::debug!(
                registration = %r.id,
                stage = failure.stage,
                error_kind = failure.kind.code(),
                "feishu app registration: verification failure discarded (registration no longer verifying)"
            );
        }
        Ok(())
    }

    /// A check that did not bind: back to `credentials_saved` with the reason (if still verifying;
    /// a cancel committed first stays cancelled). Returns `true` when this call wrote the failure.
    fn back_to_saved(&self, id: &str, kind: Kind, meta: ErrorMeta) -> VaultResult<bool> {
        let now = self.now();
        let stored_error = encode_error(kind, meta);
        self.write(|tx| {
            Ok(repo::verification_failed(
                tx,
                id,
                (&stored_error, kind.code()),
                now,
            )?)
        })
    }
}

struct VerifyFailure {
    stage: &'static str,
    kind: Kind,
    meta: ErrorMeta,
    log_detail: String,
}

fn classify_verify_error(err: AppVerifyError, brand_mismatch: bool) -> VerifyFailure {
    match err {
        AppVerifyError::MissingAppId => VerifyFailure {
            stage: "credential",
            kind: Kind::VerifyMissingCredentials,
            meta: ErrorMeta::default(),
            log_detail: err.to_string(),
        },
        AppVerifyError::Secret(s) => classify_secret_error(s),
        AppVerifyError::Mint(m) => {
            let log_detail = m.log_detail();
            match m {
                MintError::CredentialsRejected { code, .. } => VerifyFailure {
                    stage: "token",
                    kind: if brand_mismatch {
                        Kind::VerifyBrandMismatch
                    } else {
                        Kind::VerifyTokenRejected
                    },
                    meta: ErrorMeta {
                        feishu_code: Some(code),
                        scene_type: None,
                    },
                    log_detail,
                },
                MintError::Rejected { code, .. } => VerifyFailure {
                    stage: "token",
                    kind: Kind::VerifyTokenRejected,
                    meta: ErrorMeta {
                        feishu_code: Some(code),
                        scene_type: None,
                    },
                    log_detail,
                },
                MintError::Unauthorized { .. } => VerifyFailure {
                    stage: "token",
                    kind: Kind::VerifyTokenRejected,
                    meta: ErrorMeta::default(),
                    log_detail,
                },
                MintError::RateLimited { code, .. } => VerifyFailure {
                    stage: "token",
                    kind: Kind::VerifyRateLimited,
                    meta: ErrorMeta {
                        feishu_code: code,
                        scene_type: None,
                    },
                    log_detail,
                },
                MintError::Network(NetworkKind::Timeout) => VerifyFailure {
                    stage: "token",
                    kind: Kind::VerifyTimeout,
                    meta: ErrorMeta::default(),
                    log_detail,
                },
                MintError::Network(_)
                | MintError::Server { .. }
                | MintError::Decode { .. }
                | MintError::MissingToken
                | MintError::HostForbidden(_) => VerifyFailure {
                    stage: "token",
                    kind: Kind::VerifyTokenNetwork,
                    meta: ErrorMeta::default(),
                    log_detail,
                },
            }
        }
        AppVerifyError::TokenRejected { code, detail } => VerifyFailure {
            stage: "bot_info",
            kind: Kind::VerifyTokenRejected,
            meta: ErrorMeta {
                feishu_code: code,
                scene_type: None,
            },
            log_detail: detail,
        },
        AppVerifyError::BotUnavailable { code, detail, .. } => VerifyFailure {
            stage: "bot_info",
            kind: Kind::VerifyBotUnavailable,
            meta: ErrorMeta {
                feishu_code: code,
                scene_type: None,
            },
            log_detail: detail,
        },
        AppVerifyError::NotSelfBuilt {
            scene_type,
            feishu_code,
            detail,
        } => VerifyFailure {
            stage: "app_info",
            kind: Kind::VerifyNotSelfBuilt,
            meta: ErrorMeta {
                feishu_code,
                scene_type,
            },
            log_detail: detail,
        },
        AppVerifyError::RateLimited {
            stage,
            code,
            detail,
        } => VerifyFailure {
            stage: stage.as_str(),
            kind: Kind::VerifyRateLimited,
            meta: ErrorMeta {
                feishu_code: code,
                scene_type: None,
            },
            log_detail: detail,
        },
        AppVerifyError::Timeout { stage, detail } => VerifyFailure {
            stage: stage.as_str(),
            kind: Kind::VerifyTimeout,
            meta: ErrorMeta::default(),
            log_detail: detail,
        },
        AppVerifyError::Network { stage, detail, .. } => VerifyFailure {
            stage: stage.as_str(),
            kind: Kind::VerifyNetwork,
            meta: ErrorMeta::default(),
            log_detail: detail,
        },
    }
}

fn classify_secret_error(err: SecretError) -> VerifyFailure {
    let log_detail = err.to_string();
    let kind = match err {
        SecretError::NoCredential | SecretError::MissingItem | SecretError::MissingField(_) => {
            Kind::VerifyMissingCredentials
        }
        SecretError::Vault(v) => match v {
            VaultError::Locked
            | VaultError::Denied
            | VaultError::KeyMissing
            | VaultError::Rotating
            | VaultError::NotInitialized
            | VaultError::AlreadyInitialized
            | VaultError::KeyExists
            | VaultError::BadRecoveryCode
            | VaultError::StaleLogin
            | VaultError::NoExecutionNode => Kind::VerifyVaultUnavailable,
            VaultError::TimedOut => Kind::VerifyTimeout,
            VaultError::Api(api) => match api {
                ApiError::Conflict(_) => Kind::Conflict,
                ApiError::NotFound(_) => Kind::VerifyMissingCredentials,
                ApiError::Rule(_)
                | ApiError::Invalid(_)
                | ApiError::Forbidden(_)
                | ApiError::Unauthenticated
                | ApiError::Typed(_) => Kind::VerifyUpsertRejected,
                ApiError::Internal(_) => Kind::VerifyVaultUnavailable,
                ApiError::Gateway(_) => Kind::VerifyNetwork,
            },
        },
    };
    VerifyFailure {
        stage: "credential",
        kind,
        meta: ErrorMeta::default(),
        log_detail,
    }
}

fn classify_vault_error(stage: &'static str, err: VaultError) -> VerifyFailure {
    let log_detail = err.to_string();
    let kind = match err {
        VaultError::Locked
        | VaultError::Denied
        | VaultError::KeyMissing
        | VaultError::Rotating
        | VaultError::NotInitialized
        | VaultError::AlreadyInitialized
        | VaultError::KeyExists
        | VaultError::BadRecoveryCode
        | VaultError::StaleLogin
        | VaultError::NoExecutionNode => Kind::VerifyVaultUnavailable,
        VaultError::TimedOut => Kind::VerifyTimeout,
        VaultError::Api(api) => match api {
            ApiError::Conflict(_) => Kind::Conflict,
            ApiError::Rule(_)
            | ApiError::Invalid(_)
            | ApiError::Forbidden(_)
            | ApiError::NotFound(_)
            | ApiError::Unauthenticated
            | ApiError::Typed(_)
            | ApiError::Internal(_)
            | ApiError::Gateway(_) => Kind::VerifyUpsertRejected,
        },
    };
    VerifyFailure {
        stage,
        kind,
        meta: ErrorMeta::default(),
        log_detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::feishu::auth::FeishuApp;
    use crate::fake::feishu::{Endpoint, FakeFeishu, World};
    use steve_modules::accounts::connections::{self, Connections, ConnectionsConfig};
    use steve_modules::testkit::{ME, TestEnv, WS, caller};
    use steve_modules::vault::Vault;
    use steve_modules::vault::keystore::FileKeyStore;
    use steve_runtime::testkit::eventually_sync;

    #[tokio::test(flavor = "multi_thread")]
    async fn retry_while_verifying_worker_is_unwinding_runs_a_second_pass() {
        let fake = FakeFeishu::start_with(World::sample())
            .await
            .expect("fake feishu");
        fake.deny(Endpoint::BotInfo);
        fake.reg_polls(vec![fake.reg_issued("feishu")]);

        let env = TestEnv::new(connections::register);
        let keys = tempfile::tempdir().expect("tmp");
        let vault = Vault::new(
            env.store().clone(),
            Arc::new(FileKeyStore::open(keys.path()).expect("keys")),
        );
        vault.init(WS, ME).expect("vault init");
        let cfg = ConnectionsConfig::new(vec!["http://hub.test:8440".into()], true, |_| None);
        let conns = Connections::builder(env.modules.clone(), vault, cfg)
            .provider(Arc::new(FeishuApp::new()))
            .build();
        let regs = Registrations::new(conns, Bases::fake(fake.base_url()))
            .with_tick(Duration::from_millis(1));
        let me = caller(WS, ME);

        let started = regs.begin(&me, Brand::Feishu).await.expect("begin");
        let id = started["id"].as_str().expect("id").to_string();

        eventually_sync("registration settles in failed credentials_saved", || {
            let Ok(Some(row)) = env.store().read(|r| repo::get(r, &id)) else {
                return false;
            };
            row.state == state::SAVED
                && row.error_kind.as_deref() == Some(Kind::VerifyBotUnavailable.code())
                && !regs.has_background_task(&id)
        })
        .await;

        fake.allow(Endpoint::BotInfo);

        // A stale reverify cannot bypass an uncleared verification failure.
        regs.verify(&id).await.expect("verify on failed saved row");
        assert_eq!(
            regs.get(&me, &id).expect("get")["state"],
            state::SAVED,
            "failed credential stays saved until explicitly retried"
        );

        // Simulate the exact race: back_to_saved committed, verify mark still held by unwinding task.
        let mut guard = regs
            .mark(format!("verify:{id}"))
            .expect("verify mark free before retry");
        let retried = regs.retry(&me, &id).expect("retry queued during unwind");
        assert_eq!(retried["state"], state::SAVED);
        assert!(retried["error"].is_null(), "{retried}");
        assert!(retried["error_kind"].is_null(), "{retried}");
        assert!(lock(&regs.tasks).reverify.contains(&id));

        assert!(
            regs.finish_verify_iteration(&id, &mut guard),
            "unwinding worker must observe reverify instead of dropping mark"
        );
        regs.clone().run_verify_loop(id.clone(), guard).await;

        assert!(!regs.has_background_task(&id));
        let done = regs.get(&me, &id).expect("final get");
        assert_eq!(done["state"], state::SUCCEEDED, "{done}");
        assert_eq!(
            steve_store::feishu_registration::fixtures::connections(env.store(), None).unwrap(),
            1
        );
    }

    #[test]
    fn temporary_vault_states_and_vault_errors_avoid_missing_credentials_and_verify_failed() {
        let secret_cases: Vec<(SecretError, Kind)> = vec![
            (SecretError::NoCredential, Kind::VerifyMissingCredentials),
            (SecretError::MissingItem, Kind::VerifyMissingCredentials),
            (
                SecretError::MissingField("app_secret".into()),
                Kind::VerifyMissingCredentials,
            ),
            (
                SecretError::Vault(VaultError::Locked),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::Denied),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::KeyMissing),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::Rotating),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::NotInitialized),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::AlreadyInitialized),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::KeyExists),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::BadRecoveryCode),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::StaleLogin),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::NoExecutionNode),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::TimedOut),
                Kind::VerifyTimeout,
            ),
            (
                SecretError::Vault(VaultError::Api(ApiError::Conflict("dup".into()))),
                Kind::Conflict,
            ),
            (
                SecretError::Vault(VaultError::Api(ApiError::NotFound("item".into()))),
                Kind::VerifyMissingCredentials,
            ),
            (
                SecretError::Vault(VaultError::Api(ApiError::Rule("r".into()))),
                Kind::VerifyUpsertRejected,
            ),
            (
                SecretError::Vault(VaultError::Api(ApiError::Invalid(vec!["f".into()]))),
                Kind::VerifyUpsertRejected,
            ),
            (
                SecretError::Vault(VaultError::Api(ApiError::Forbidden("no".into()))),
                Kind::VerifyUpsertRejected,
            ),
            (
                SecretError::Vault(VaultError::Api(ApiError::Unauthenticated)),
                Kind::VerifyUpsertRejected,
            ),
            (
                SecretError::Vault(VaultError::Api(ApiError::Typed(steve_types::Error::new(
                    steve_types::Code::Invalid,
                    "typed",
                )))),
                Kind::VerifyUpsertRejected,
            ),
            (
                SecretError::Vault(VaultError::Api(ApiError::Internal("db".into()))),
                Kind::VerifyVaultUnavailable,
            ),
            (
                SecretError::Vault(VaultError::Api(ApiError::Gateway(
                    steve_modules::gateway::GatewayError::NeedsTools,
                ))),
                Kind::VerifyNetwork,
            ),
        ];
        for (err, expected) in secret_cases {
            let f = classify_secret_error(err);
            assert_eq!(
                f.kind, expected,
                "unexpected secret classification: {:?}",
                f.kind
            );
            assert_ne!(f.kind, Kind::VerifyFailed);
        }

        let vault_cases: Vec<(VaultError, Kind)> = vec![
            (VaultError::Locked, Kind::VerifyVaultUnavailable),
            (VaultError::Denied, Kind::VerifyVaultUnavailable),
            (VaultError::KeyMissing, Kind::VerifyVaultUnavailable),
            (VaultError::Rotating, Kind::VerifyVaultUnavailable),
            (VaultError::NotInitialized, Kind::VerifyVaultUnavailable),
            (VaultError::AlreadyInitialized, Kind::VerifyVaultUnavailable),
            (VaultError::KeyExists, Kind::VerifyVaultUnavailable),
            (VaultError::BadRecoveryCode, Kind::VerifyVaultUnavailable),
            (VaultError::StaleLogin, Kind::VerifyVaultUnavailable),
            (VaultError::NoExecutionNode, Kind::VerifyVaultUnavailable),
            (VaultError::TimedOut, Kind::VerifyTimeout),
            (
                VaultError::Api(ApiError::Conflict("dup".into())),
                Kind::Conflict,
            ),
            (
                VaultError::Api(ApiError::Rule("r".into())),
                Kind::VerifyUpsertRejected,
            ),
            (
                VaultError::Api(ApiError::Invalid(vec!["f".into()])),
                Kind::VerifyUpsertRejected,
            ),
            (
                VaultError::Api(ApiError::Forbidden("no".into())),
                Kind::VerifyUpsertRejected,
            ),
            (
                VaultError::Api(ApiError::NotFound("x".into())),
                Kind::VerifyUpsertRejected,
            ),
            (
                VaultError::Api(ApiError::Unauthenticated),
                Kind::VerifyUpsertRejected,
            ),
            (
                VaultError::Api(ApiError::Typed(steve_types::Error::new(
                    steve_types::Code::Invalid,
                    "typed",
                ))),
                Kind::VerifyUpsertRejected,
            ),
            (
                VaultError::Api(ApiError::Internal("db".into())),
                Kind::VerifyUpsertRejected,
            ),
            (
                VaultError::Api(ApiError::Gateway(
                    steve_modules::gateway::GatewayError::NeedsTools,
                )),
                Kind::VerifyUpsertRejected,
            ),
        ];
        for (err, expected) in vault_cases {
            let f = classify_vault_error("upsert", err);
            assert_eq!(
                f.kind, expected,
                "unexpected vault classification: {:?}",
                f.kind
            );
            assert_ne!(f.kind, Kind::VerifyFailed);
        }
    }
}
