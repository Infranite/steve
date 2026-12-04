//! [`FakeChannel`]: a scripted [`ChannelAdapter`] for tests of the channel pipeline (C1–C6) without
//! a provider. Adapter id `fake_chan`, accounts in system `slack` (family `slack_user`). Spaces and
//! members are what the test puts in; sends and recalls are recorded.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::json;
use steve_flow::AdapterError;
use steve_modules::accounts::connections::{
    AccountInfo, AuthKind, ConnCx, ConnectionProvider, Owner, ProviderError,
};
use steve_modules::accounts::repo::NewAccount;
use steve_modules::accounts::service::ensure_seeds;
use steve_modules::contacts::service::ensure_base;
use steve_modules::{ApiResult, Caller};
use steve_store::{Store, uid};

use crate::channel::{
    ActTarget, ChannelAdapter, ChannelFeatures, HandleRef, InboundMessage, MemberInfo, OutContent,
    ReactionKind, SendKey, SendTarget, Sent, SpaceInfo, SpaceKind,
};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The scripted channel.
#[derive(Default)]
pub struct FakeChannel {
    spaces: Mutex<HashMap<String, (SpaceInfo, Vec<MemberInfo>)>>,
    /// Every send, in order, with the external id returned.
    pub sent: Mutex<Vec<(SendTarget, OutContent, String)>>,
    pub recalled: Mutex<Vec<String>>,
    /// `space_info` / `members` fail while set.
    pub fail_info: Mutex<bool>,
    /// `send` fails with this text while set (C6 tests).
    pub fail_send: Mutex<Option<String>>,
    /// `send` is refused for good with this text while set: the connection is read-only
    /// ([`ProviderError::Blocked`], the whole connection).
    pub block_send: Mutex<Option<String>>,
    /// A target-scoped refusal; recorded separately from a connection-wide policy.
    pub block_target_send: Mutex<Option<String>>,
    /// Every attempt, including refusals and deduped repeats.
    pub send_calls: Mutex<Vec<(SendTarget, OutContent)>>,
    /// Pause one external attempt so a test can exercise a stale claim's late answer.
    pub send_pause: Mutex<
        Option<(
            std::sync::Arc<tokio::sync::Barrier>,
            std::sync::Arc<tokio::sync::Barrier>,
        )>,
    >,
    /// The next send goes out, but its answer is lost (a transient error back): `unknown`.
    pub lose_answer: Mutex<bool>,
    /// Calls of `space_info` and `members`.
    pub info_calls: Mutex<u32>,
    pub member_calls: Mutex<u32>,
    /// `space_info` fails while set (fail-closed refresh tests).
    pub fail_space_info: Mutex<bool>,
    /// `members` fails while set (fail-closed refresh tests when `space_info` succeeds).
    pub fail_members: Mutex<bool>,
    /// Disable `ChannelFeatures::membership_events` when set (untracked channel tests).
    pub disable_membership_events: Mutex<bool>,
    /// Reactions on messages now: `(ext message id, kind, reaction id)`.
    pub reactions: Mutex<Vec<(String, ReactionKind, String)>>,
    /// Every reaction call in order: `+ack om_1`, `-r1 om_1`.
    pub reaction_log: Mutex<Vec<String>>,
    /// `add_reaction` / `remove_reaction` fail while set (best-effort tests).
    pub fail_reactions: Mutex<bool>,
    /// `add_reaction` waits this long first (the ack must not hold the reply up for long).
    pub reaction_delay: Mutex<Option<std::time::Duration>>,
    /// Pause one reaction deterministically, without relying on wall-clock scheduling.
    pub reaction_pause: Mutex<
        Option<(
            std::sync::Arc<tokio::sync::Barrier>,
            std::sync::Arc<tokio::sync::Barrier>,
        )>,
    >,
}

impl FakeChannel {
    pub const ID: &'static str = "fake_chan";
    /// `systems.id` of its accounts and handles.
    pub const SYSTEM: &'static str = "slack";
    /// The bot's handle: `seed_connection` creates its account with it.
    pub const BOT: &'static str = "ubot";

    pub fn new() -> Self {
        Self::default()
    }

    /// A handle in the fake's system.
    pub fn handle(h: &str) -> HandleRef {
        HandleRef::new(Self::SYSTEM, h)
    }

    /// Declares a space (`space_info` answers it, `members` lists `members` as `(handle, name)`).
    pub fn space(
        &self,
        ext_id: &str,
        name: &str,
        kind: SpaceKind,
        has_external: bool,
        members: &[(&str, &str)],
    ) {
        let ms: Vec<MemberInfo> = members
            .iter()
            .map(|(h, n)| MemberInfo {
                handle: Self::handle(h),
                aliases: Vec::new(),
                name: (*n).into(),
                avatar_asset_id: None,
                role: "member".into(),
                external: false,
            })
            .collect();
        lock(&self.spaces).insert(
            ext_id.into(),
            (
                SpaceInfo {
                    name: name.into(),
                    kind,
                    member_count: ms.len() as i64,
                    bot_count: Some(0),
                    has_external,
                },
                ms,
            ),
        );
    }

    /// Overrides the `SpaceInfo` counts returned by `space_info` for an already declared space.
    pub fn set_space_counts(
        &self,
        ext_id: &str,
        member_count: i64,
        bot_count: Option<i64>,
        has_external: bool,
    ) {
        if let Some((info, _)) = lock(&self.spaces).get_mut(ext_id) {
            info.member_count = member_count;
            info.bot_count = bot_count;
            info.has_external = has_external;
        }
    }

    /// A text message from `from` in space `space`.
    pub fn message(space: &str, id: &str, from: &str, text: &str) -> InboundMessage {
        let mut m = InboundMessage::text(space, id, Self::handle(from), text, steve_store::now());
        m.via = Some("fake".into());
        m.raw = json!({ "space": space, "id": id, "from": from, "text": text });
        m
    }

    /// A connection of this adapter in `ws` made by `caller.me`. `personal`: an account of their
    /// “我” (`mode=self`); otherwise the own organization's bot with handle [`Self::BOT`]. Returns
    /// `(connection_id, account_id)`.
    pub fn seed_connection(
        store: &Store,
        caller: &Caller,
        personal: Option<&str>,
    ) -> ApiResult<(String, String)> {
        let (handle, bot_name) = match personal {
            Some(handle) => (handle, None),
            None => (Self::BOT, Some("测试机器人")),
        };
        Self::seed_identity(store, caller, handle, bot_name)
    }

    pub fn seed_bot_connection(
        store: &Store,
        caller: &Caller,
        handle: &str,
        name: &str,
    ) -> ApiResult<(String, String)> {
        Self::seed_identity(store, caller, handle, Some(name))
    }

    fn seed_identity(
        store: &Store,
        caller: &Caller,
        handle: &str,
        bot_name: Option<&str>,
    ) -> ApiResult<(String, String)> {
        store.write(|w| {
            ensure_seeds(w, &caller.ws)?;
            let me = ensure_base(w, caller)?;
            let (party, kind, name) = match bot_name {
                Some(name) => {
                    let org = w
                        .contacts()
                        .own_org(&caller.ws)?
                        .ok_or_else(|| steve_modules::ApiError::not_found("组织"))?;
                    (org.id, "app_bot", name.to_owned())
                }
                None => (me.id, "personal", me.name),
            };
            let a = steve_store::Accounts(w).insert(
                &caller.ws,
                &NewAccount {
                    system_id: Self::SYSTEM.into(),
                    family: "slack_user".into(),
                    party_id: party,
                    kind: kind.into(),
                    handle: handle.into(),
                    handle_display: handle.into(),
                    display_name: name,
                    verified: true,
                    confidence: 1.0,
                    source: "connect".into(),
                    source_label: String::new(),
                },
            )?;
            let con = uid("con");
            steve_store::Connections(w).insert(&steve_store::ConnRow {
                id: con.clone(),
                workspace_id: caller.ws.clone(),
                account_id: a.id.clone(),
                adapter: Self::ID.into(),
                auth: "none".into(),
                granted_scopes: Vec::new(),
                caps: ["msg.receive", "msg.send", "msg.send_as_user"]
                    .map(str::to_owned)
                    .to_vec(),
                disabled_caps: Vec::new(),
                credential_item: None,
                status: "ok".into(),
                health: steve_store::HealthState::default(),
                config: json!({}),
                last_sync: None,
                created_by: caller.me.clone(),
                revision: 1,
                created: 1,
                updated: 1,
            })?;
            Ok((con, a.id))
        })
    }

    fn info(&self, ext: &str) -> Result<(SpaceInfo, Vec<MemberInfo>), AdapterError> {
        if *lock(&self.fail_info) {
            return Err(ProviderError::Transient("假渠道暂时连不上".into()).into());
        }
        lock(&self.spaces)
            .get(ext)
            .cloned()
            .ok_or_else(|| AdapterError::Malformed(format!("没有这个空间：{ext}")))
    }
}

#[async_trait]
impl ConnectionProvider for FakeChannel {
    fn id(&self) -> &str {
        Self::ID
    }
    fn system(&self) -> &str {
        Self::SYSTEM
    }
    fn name(&self) -> &str {
        "假渠道"
    }
    fn caps(&self) -> &[&'static str] {
        &["msg.receive", "msg.send", "msg.send_as_user"]
    }
    fn auth(&self) -> AuthKind {
        AuthKind::None
    }
    async fn verify(&self, _: &ConnCx) -> Result<AccountInfo, ProviderError> {
        let mut a = AccountInfo::new(Self::BOT, "测试机器人");
        a.kind = "app_bot".into();
        a.owner = Owner::Bot;
        Ok(a)
    }
}

#[async_trait]
impl ChannelAdapter for FakeChannel {
    fn features(&self) -> ChannelFeatures {
        ChannelFeatures {
            thread_reply: true,
            recall: true,
            members: true,
            reactions: true,
            membership_events: !*lock(&self.disable_membership_events),
            ..ChannelFeatures::default()
        }
    }

    /// Like Feishu's `uuid`: an hour.
    fn send_dedup(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_secs(3600))
    }

    async fn space_info(&self, _: &ConnCx, ext_id: &str) -> Result<SpaceInfo, AdapterError> {
        *lock(&self.info_calls) += 1;
        if *lock(&self.fail_space_info) {
            return Err(ProviderError::Rejected("space_info failed".into()).into());
        }
        Ok(self.info(ext_id)?.0)
    }

    async fn members(&self, _: &ConnCx, ext_id: &str) -> Result<Vec<MemberInfo>, AdapterError> {
        *lock(&self.member_calls) += 1;
        if *lock(&self.fail_members) {
            return Err(ProviderError::Rejected("members failed".into()).into());
        }
        Ok(self.info(ext_id)?.1)
    }

    async fn send_message(
        &self,
        _: &ConnCx,
        to: &ActTarget,
        content: &OutContent,
        _key: &SendKey,
    ) -> Result<Sent, AdapterError> {
        let to = &crate::channel::send_target(to);
        lock(&self.send_calls).push((to.clone(), content.clone()));
        let failed = lock(&self.fail_send).clone();
        let blocked = lock(&self.block_send).clone();
        let target = lock(&self.block_target_send).clone();
        let pause = lock(&self.send_pause).take();
        if let Some((entered, release)) = pause {
            entered.wait().await;
            release.wait().await;
        }
        // the provider refused it: nothing went out
        if let Some(e) = failed {
            return Err(ProviderError::Rejected(e).into());
        }
        if let Some(e) = blocked {
            return Err(ProviderError::Blocked(
                steve_modules::accounts::connections::BlockScope::Connection,
                e,
            )
            .into());
        }
        if let Some(e) = target {
            return Err(ProviderError::Blocked(
                steve_modules::accounts::connections::BlockScope::Target,
                e,
            )
            .into());
        }
        let mut sent = lock(&self.sent);
        // the same uuid twice sends once, like Feishu
        if let Some(u) = &content.uuid
            && let Some((_, _, id)) = sent.iter().find(|(_, c, _)| c.uuid.as_ref() == Some(u))
        {
            return Ok(Sent::id(id.clone()));
        }
        let id = format!("fm_{}", sent.len() + 1);
        sent.push((to.clone(), content.clone(), id.clone()));
        if std::mem::take(&mut *lock(&self.lose_answer)) {
            return Err(ProviderError::Transient("没有收到回应".into()).into());
        }
        Ok(Sent::id(id))
    }

    async fn recall(&self, _: &ConnCx, ext_msg_id: &str) -> Result<(), AdapterError> {
        lock(&self.recalled).push(ext_msg_id.into());
        Ok(())
    }

    async fn add_reaction(
        &self,
        _: &ConnCx,
        ext_msg_id: &str,
        kind: ReactionKind,
    ) -> Result<String, AdapterError> {
        let pause = lock(&self.reaction_pause).take();
        if let Some((entered, release)) = pause {
            entered.wait().await;
            release.wait().await;
        }
        let delay = *lock(&self.reaction_delay);
        if let Some(d) = delay {
            // Simulated slow reaction reply: race tests verify that other work does not await it.
            tokio::time::sleep(d).await;
        }
        lock(&self.reaction_log).push(format!("+{} {ext_msg_id}", kind.code()));
        if *lock(&self.fail_reactions) {
            return Err(ProviderError::Transient("假渠道不收表情".into()).into());
        }
        let mut rs = lock(&self.reactions);
        let id = format!("r{}", lock(&self.reaction_log).len());
        rs.push((ext_msg_id.into(), kind, id.clone()));
        Ok(id)
    }

    async fn remove_reaction(
        &self,
        _: &ConnCx,
        ext_msg_id: &str,
        reaction_id: &str,
    ) -> Result<(), AdapterError> {
        lock(&self.reaction_log).push(format!("-{reaction_id} {ext_msg_id}"));
        if *lock(&self.fail_reactions) {
            return Err(ProviderError::Transient("假渠道不收表情".into()).into());
        }
        lock(&self.reactions).retain(|(m, _, r)| !(m == ext_msg_id && r == reaction_id));
        Ok(())
    }
}

impl FakeChannel {
    /// The reaction kinds on a message now.
    pub fn reactions_on(&self, ext_msg_id: &str) -> Vec<ReactionKind> {
        lock(&self.reactions)
            .iter()
            .filter(|(m, _, _)| m == ext_msg_id)
            .map(|(_, k, _)| *k)
            .collect()
    }
}
