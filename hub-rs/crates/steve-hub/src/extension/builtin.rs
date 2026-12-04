//! The extensions of the `steve-hub` binary: Feishu as the bot and as you, an external channel
//! service, IMAP mailboxes, GitHub, the built-in calendar sources. They register the same objects the Hub created inline before
//! the extension entry.

use std::sync::{Arc, Mutex};

use steve_channels::adapters::ext_ws::{self, ExtWs, ExtWsHook};
use steve_channels::adapters::feishu::{self, Domain, FeishuApp, FeishuEnv, FeishuUser};
use steve_channels::ext::ChannelSide;
use steve_modules::accounts::connections::ConnectionProvider;

use super::{Declare, Extension, ExtensionError, Job, Mounted, Started};

/// `feishu.bot`: the bot's app (long connection, sending as the bot, its address book), the app
/// registrations started from Steve, and one long connection per bot connection.
pub(crate) struct FeishuBot;

pub(super) const FEISHU_BOT_ID: &str = "feishu.bot";

impl Extension for FeishuBot {
    fn id(&self) -> &str {
        FEISHU_BOT_ID
    }

    fn declare(&self, d: &mut Declare<'_>) -> Result<(), ExtensionError> {
        let app = Arc::new(FeishuApp::new());
        d.channel(
            ChannelSide::new(feishu::app_decl(&app), app.clone())
                .adapter(app.clone())
                .profiles(app.clone())
                .media(Arc::new(feishu::FeishuMedia::new(app.id())))
                .links(Arc::new(feishu::links::FeishuLinks))
                .syntax(Arc::new(feishu::FeishuSyntax)),
        )
    }

    fn start(&self, s: &Started) -> Result<Mounted, ExtensionError> {
        // the bot's app created from Steve (PersonalAgent registration): the real hosts, or the
        // fake a test home points STEVE_FEISHU_API_BASE at
        let bases = match FeishuEnv::from_env(|k| (s.vars)(k)).api_base {
            Some(b) => feishu::app_registration::Bases::fake(&b),
            None => feishu::app_registration::Bases::real(),
        };
        let registrations =
            feishu::app_registration::Registrations::new(s.connections.clone(), bases);
        let api_routes = feishu::app_registration::routes(registrations.clone())
            .with_state(s.channels.modules().clone());
        // app registrations a stop interrupted: polled until their own deadline, checks resumed
        let resume = Job::new("feishu.registrations", async move {
            match registrations.resume() {
                Ok(n) if n > 0 => tracing::info!("feishu app registrations resumed: {n}"),
                Ok(_) => {}
                Err(e) => tracing::error!("feishu app registrations not resumed: {e}"),
            }
        });
        // none on a fresh STEVE_HOME; started and stopped as connections change
        Ok(Mounted::default().routes(api_routes).job(resume).lifecycle(
            feishu::auth::APP_ADAPTER,
            Arc::new(feishu::BotHook::new(s.channels.clone())),
        ))
    }
}

/// `feishu.self`: you on Feishu (F6), one provider for connections, the device flow, acting as
/// you (C6: sending, reactions, recalling what you sent), looking people up as you (first, before
/// the bot), the media of your messages, and one self poller per connection with `msg.receive`.
#[derive(Default)]
pub(crate) struct FeishuSelf {
    /// The provider its last declaration registered, for its routes and its pollers.
    user: Mutex<Option<Arc<FeishuUser>>>,
}

impl Extension for FeishuSelf {
    fn id(&self) -> &str {
        "feishu.self"
    }

    fn declare(&self, d: &mut Declare<'_>) -> Result<(), ExtensionError> {
        let user = Arc::new(FeishuEnv::from_env(|k| (d.vars)(k)).user_provider(Domain::Feishu));
        d.channel(
            ChannelSide::new(feishu::user_decl(), user.clone())
                .act_as_user(user.clone())
                .profiles(user.clone())
                .media(Arc::new(feishu::FeishuMedia::new(user.id())))
                .history(user.clone())
                .links(Arc::new(feishu::links::FeishuLinks))
                .syntax(Arc::new(feishu::FeishuSyntax)),
        )?;
        // the one its start goes with (an assembly wired again declares again)
        *self.user.lock().unwrap_or_else(|e| e.into_inner()) = Some(user);
        Ok(())
    }

    fn start(&self, s: &Started) -> Result<Mounted, ExtensionError> {
        let user = self
            .user
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| ExtensionError::new("started without its declared provider"))?;
        let api_routes = feishu::device_routes(feishu::DeviceFlows::new(
            s.connections.clone(),
            user.clone(),
        ))
        .merge(feishu::user_routes(s.connections.clone()))
        .with_state(s.channels.modules().clone());
        Ok(Mounted::default().routes(api_routes).lifecycle(
            feishu::auth::USER_ADAPTER,
            Arc::new(feishu::SelfPollHook::new(s.channels.clone(), user)),
        ))
    }
}

/// External channel services the Hub dials over WebSocket: self (`ext_ws`, ActAsUser) and an
/// explicitly selected bot (`ext_ws.bot`, ChannelAdapter). Each has its own feed/session registry;
/// both expose media, explicit history, connector tools and people. Nothing runs until connected.
#[derive(Default)]
pub(crate) struct ExternalChannel {
    /// The views its last declaration registered, shared with its feeds.
    ext: Mutex<Option<(Arc<ExtWs>, Arc<ExtWs>)>>,
}

impl Extension for ExternalChannel {
    fn id(&self) -> &str {
        "ext_ws"
    }

    fn declare(&self, d: &mut Declare<'_>) -> Result<(), ExtensionError> {
        d.system(ext_ws::SYSTEM, ext_ws::SYSTEM_LABEL)?;
        let ext = Arc::new(ExtWs::new());
        d.channel(
            ChannelSide::new(ext_ws::decl(), ext.clone())
                .act_as_user(ext.clone())
                .media(ext.clone())
                .connector(ext.clone())
                .history(ext.clone())
                .profiles(ext.clone()),
        )?;
        let bot = Arc::new(ExtWs::bot());
        d.channel(
            ChannelSide::new(ext_ws::bot_decl(), bot.clone())
                .adapter(bot.clone())
                .media(bot.clone())
                .connector(bot.clone())
                .history(bot.clone())
                .profiles(bot.clone()),
        )?;
        *self.ext.lock().unwrap_or_else(|e| e.into_inner()) = Some((ext, bot));
        Ok(())
    }

    fn start(&self, s: &Started) -> Result<Mounted, ExtensionError> {
        let (ext, bot) = self
            .ext
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| ExtensionError::new("started without its declared provider"))?;
        Ok(Mounted::default()
            .lifecycle(
                ext_ws::ADAPTER,
                Arc::new(ExtWsHook::new(s.channels.clone(), ext)),
            )
            .lifecycle(
                ext_ws::BOT_ADAPTER,
                Arc::new(ExtWsHook::new(s.channels.clone(), bot)),
            ))
    }
}

/// `mail.imap`: IMAP + SMTP mailboxes (E1).
pub(crate) struct MailImap;

impl Extension for MailImap {
    fn id(&self) -> &str {
        "mail.imap"
    }

    fn declare(&self, d: &mut Declare<'_>) -> Result<(), ExtensionError> {
        let cfg = steve_mail::MailConfig::from_env(|k| (d.vars)(k))
            .map_err(|e| ExtensionError::new(format!("mail config: {e}")))?;
        d.mail(Arc::new(steve_mail::ImapAdapter::new(cfg)))
    }
}

/// `github`: the GitHub App and token adapters (G1), each an event source for flows too.
pub(crate) struct GitHub;

impl Extension for GitHub {
    fn id(&self) -> &str {
        "github"
    }

    fn declare(&self, d: &mut Declare<'_>) -> Result<(), ExtensionError> {
        // the same env as the GitHub module's (`github_pat` honours STEVE_GITHUB_API_BASE)
        let env = steve_github::GitHubEnv::from_env(|k| (d.vars)(k));
        for p in steve_github::providers_for(&env) {
            d.provider(p.clone())?;
            d.event_source(Arc::new(crate::wire::signals::GithubSource(p)))?;
        }
        Ok(())
    }
}

/// `calendar`: the built-in calendar sources: ICS subscriptions and files, and (only with
/// `STEVE_CALENDAR_DEMO=1`) the synthetic demo calendar.
pub(crate) struct Calendars;

/// Registers the demo calendar source when set to `1`.
pub const CALENDAR_DEMO_VAR: &str = "STEVE_CALENDAR_DEMO";

impl Extension for Calendars {
    fn id(&self) -> &str {
        "calendar"
    }

    fn declare(&self, d: &mut Declare<'_>) -> Result<(), ExtensionError> {
        use steve_calendar::sources::{DemoSource, IcsSource};
        d.system(IcsSource::ID, "ICS 日历")?;
        d.calendar(Arc::new(LocalizedCalendar::ics(IcsSource::new())))?;
        if (d.vars)(CALENDAR_DEMO_VAR).as_deref().map(str::trim) == Some("1") {
            d.system(DemoSource::ID, "示例日历")?;
            d.calendar(Arc::new(LocalizedCalendar::demo(DemoSource::new())))?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum CalendarKind {
    Ics,
    Demo,
}

struct LocalizedCalendar<T> {
    inner: T,
    kind: CalendarKind,
}

impl<T> LocalizedCalendar<T> {
    fn ics(inner: T) -> Self {
        Self {
            inner,
            kind: CalendarKind::Ics,
        }
    }

    fn demo(inner: T) -> Self {
        Self {
            inner,
            kind: CalendarKind::Demo,
        }
    }

    fn localized_name(&self) -> String {
        match self.kind {
            CalendarKind::Ics => steve_i18n::t!("hub.calendar.ics.name"),
            CalendarKind::Demo => steve_i18n::t!("hub.calendar.demo.name"),
        }
    }

    fn localized_note(&self) -> String {
        match self.kind {
            CalendarKind::Ics => steve_i18n::t!("hub.calendar.ics.note"),
            CalendarKind::Demo => steve_i18n::t!("hub.calendar.demo.note"),
        }
    }

    fn localized_field(
        &self,
        f: &steve_modules::accounts::connections::FieldDef,
    ) -> steve_modules::accounts::connections::FieldOut {
        let (label, hint) = match (self.kind, f.key) {
            (CalendarKind::Ics, "name") => (
                steve_i18n::t!("hub.calendar.ics.field_name"),
                Some(steve_i18n::t!("hub.calendar.ics.field_name_hint")),
            ),
            (CalendarKind::Ics, "url") => (
                steve_i18n::t!("hub.calendar.ics.field_url"),
                Some(steve_i18n::t!("hub.calendar.ics.field_url_hint")),
            ),
            (CalendarKind::Ics, "tz") => (
                steve_i18n::t!("hub.calendar.ics.field_tz"),
                Some(steve_i18n::t!("hub.calendar.ics.field_tz_hint")),
            ),
            (CalendarKind::Demo, "tz") => (
                steve_i18n::t!("hub.calendar.demo.field_tz"),
                Some(steve_i18n::t!("hub.calendar.demo.field_tz_hint")),
            ),
            _ => (f.label.to_owned(), f.hint.map(str::to_owned)),
        };
        steve_modules::accounts::connections::FieldOut {
            key: f.key,
            label,
            secret: f.secret,
            required: f.required,
            kind: f.kind,
            default: f.default,
            hint,
        }
    }
}

#[async_trait::async_trait]
impl<T: ConnectionProvider> ConnectionProvider for LocalizedCalendar<T> {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn system(&self) -> &str {
        self.inner.system()
    }
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn display_name(&self) -> String {
        self.localized_name()
    }
    fn caps(&self) -> &[&'static str] {
        self.inner.caps()
    }
    fn auth(&self) -> steve_modules::accounts::connections::AuthKind {
        self.inner.auth()
    }
    fn oauth(&self) -> Option<&steve_modules::accounts::connections::OAuthSpec> {
        self.inner.oauth()
    }
    fn fields(&self) -> &[steve_modules::accounts::connections::FieldDef] {
        self.inner.fields()
    }
    fn display_fields(&self) -> Vec<steve_modules::accounts::connections::FieldOut> {
        self.inner
            .fields()
            .iter()
            .map(|f| self.localized_field(f))
            .collect()
    }
    fn token_kind(&self) -> steve_modules::accounts::connections::TokenKind {
        self.inner.token_kind()
    }
    fn available_caps(&self, granted_scopes: &[String]) -> Vec<String> {
        self.inner.available_caps(granted_scopes)
    }
    fn available_caps_for(
        &self,
        granted_scopes: &[String],
        config: &serde_json::Value,
    ) -> Vec<String> {
        self.inner.available_caps_for(granted_scopes, config)
    }
    fn default_caps_for(&self, available: &[String], config: &serde_json::Value) -> Vec<String> {
        self.inner.default_caps_for(available, config)
    }
    fn integration(&self) -> steve_modules::accounts::connections::Integration {
        let mut i = self.inner.integration();
        i.provider_name = self.display_name();
        let note = self.localized_note();
        for c in &mut i.capabilities {
            c.note = Some(note.clone());
        }
        i
    }
    fn integration_for(
        &self,
        config: &serde_json::Value,
    ) -> steve_modules::accounts::connections::Integration {
        let mut i = self.inner.integration_for(config);
        i.provider_name = self.display_name();
        let note = self.localized_note();
        for c in &mut i.capabilities {
            c.note = Some(note.clone());
        }
        i
    }
    fn connection_capabilities(
        &self,
        integration: &steve_modules::accounts::connections::Integration,
        enabled: &[String],
        available: &[String],
        config: &serde_json::Value,
    ) -> Vec<steve_modules::accounts::connections::CapState> {
        self.inner
            .connection_capabilities(integration, enabled, available, config)
    }
    fn integration_detail(
        &self,
        config: &serde_json::Value,
        caps: &[steve_modules::accounts::connections::CapState],
    ) -> Option<serde_json::Value> {
        self.inner.integration_detail(config, caps)
    }
    async fn recheck(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
    ) -> Option<serde_json::Value> {
        self.inner.recheck(cx).await
    }
    fn reauth_question(&self, account: &str) -> String {
        self.inner.reauth_question(account)
    }
    async fn oauth_client(
        &self,
        cx: &steve_modules::accounts::connections::StartCx<'_>,
    ) -> Result<
        Option<steve_modules::accounts::connections::OAuthClient>,
        steve_modules::accounts::connections::ProviderError,
    > {
        self.inner.oauth_client(cx).await
    }
    async fn refresh_tokens(
        &self,
        http: &reqwest::Client,
        client: &steve_modules::accounts::connections::OAuthClient,
        refresh_token: &str,
    ) -> Result<
        steve_modules::accounts::connections::TokenSet,
        steve_modules::accounts::connections::ProviderError,
    > {
        self.inner.refresh_tokens(http, client, refresh_token).await
    }
    async fn refresh_tokens_for(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
        http: &reqwest::Client,
        client: &steve_modules::accounts::connections::OAuthClient,
        refresh_token: &str,
    ) -> Result<
        steve_modules::accounts::connections::TokenSet,
        steve_modules::accounts::connections::ProviderError,
    > {
        self.inner
            .refresh_tokens_for(cx, http, client, refresh_token)
            .await
    }
    async fn verify(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
    ) -> Result<
        steve_modules::accounts::connections::AccountInfo,
        steve_modules::accounts::connections::ProviderError,
    > {
        self.inner.verify(cx).await
    }
    async fn health(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
    ) -> steve_modules::accounts::connections::Health {
        self.inner.health(cx).await
    }
    async fn mint(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
    ) -> Result<
        steve_modules::accounts::connections::Minted,
        steve_modules::accounts::connections::ProviderError,
    > {
        self.inner.mint(cx).await
    }
    fn pairing(&self) -> Option<steve_modules::accounts::connections::Pairing> {
        self.inner.pairing()
    }
    fn check_config(
        &self,
        cx: &steve_modules::accounts::connections::StartCx<'_>,
        config: &serde_json::Value,
    ) -> Result<(), steve_modules::accounts::connections::ProviderError> {
        self.inner.check_config(cx, config)
    }
    fn claims_self(&self) -> bool {
        self.inner.claims_self()
    }
    fn config_version(&self) -> u32 {
        self.inner.config_version()
    }
    fn upstream_credential_info(
        &self,
        config: &serde_json::Value,
    ) -> steve_modules::accounts::connections::UpstreamCredentialInfo {
        self.inner.upstream_credential_info(config)
    }
    async fn revoke(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
    ) -> Result<
        steve_modules::accounts::connections::UpstreamRevoke,
        steve_modules::accounts::connections::ProviderError,
    > {
        self.inner.revoke(cx).await
    }
}

#[async_trait::async_trait]
impl<T: steve_calendar::CalendarSource> steve_calendar::CalendarSource for LocalizedCalendar<T> {
    fn adapter(&self) -> &str {
        self.inner.adapter()
    }
    fn cached_features(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
    ) -> Option<steve_calendar::Features> {
        self.inner.cached_features(cx)
    }
    async fn features(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
    ) -> Result<Option<steve_calendar::Features>, steve_calendar::SourceError> {
        self.inner.features(cx).await
    }
    async fn calendars(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
    ) -> Result<Vec<steve_calendar::profile::RemoteCalendar>, steve_calendar::SourceError> {
        self.inner.calendars(cx).await
    }
    async fn changes(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
        calendar: &str,
        cursor: Option<&str>,
        w: steve_calendar::profile::Window,
    ) -> Result<steve_calendar::profile::Changes, steve_calendar::SourceError> {
        self.inner.changes(cx, calendar, cursor, w).await
    }
    async fn list(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
        calendar: &str,
        w: steve_calendar::profile::Window,
    ) -> Result<Vec<steve_calendar::profile::RemoteEvent>, steve_calendar::SourceError> {
        self.inner.list(cx, calendar, w).await
    }
    async fn get(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
        calendar: &str,
        event: &str,
    ) -> Result<Option<steve_calendar::profile::RemoteEvent>, steve_calendar::SourceError> {
        self.inner.get(cx, calendar, event).await
    }
    async fn freebusy(
        &self,
        cx: &steve_modules::accounts::connections::ConnCx,
        calendar: &str,
        w: steve_calendar::profile::Window,
    ) -> Result<Vec<steve_calendar::profile::Busy>, steve_calendar::SourceError> {
        self.inner.freebusy(cx, calendar, w).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_calendar::sources::{DemoSource, IcsSource};

    #[test]
    fn calendar_providers_localize_name_fields_and_notes_in_zh_and_en() {
        let ics = LocalizedCalendar::ics(IcsSource::new());
        let demo = LocalizedCalendar::demo(DemoSource::new());

        steve_i18n::with(steve_i18n::ZH_CN, || {
            assert_eq!(ics.display_name(), "ICS 日历订阅");
            assert_eq!(ics.display_fields()[0].label, "名称");
            assert_eq!(ics.display_fields()[1].label, "订阅地址");
            assert!(
                ics.display_fields()[1]
                    .hint
                    .as_deref()
                    .unwrap()
                    .contains("上传 .ics 文件")
            );
            assert!(
                ics.integration().capabilities[0]
                    .note
                    .as_deref()
                    .unwrap()
                    .contains("只读")
            );

            assert_eq!(demo.display_name(), "示例日历");
            assert_eq!(demo.display_fields()[0].label, "时区");
            assert!(
                demo.integration().capabilities[0]
                    .note
                    .as_deref()
                    .unwrap()
                    .contains("示例日程")
            );
        });

        steve_i18n::with(steve_i18n::EN, || {
            assert_eq!(ics.display_name(), "ICS calendar subscription");
            assert_eq!(ics.display_fields()[0].label, "Name");
            assert_eq!(ics.display_fields()[1].label, "Subscription address");
            assert!(
                ics.display_fields()[1]
                    .hint
                    .as_deref()
                    .unwrap()
                    .contains("upload an .ics file")
            );
            assert!(
                ics.integration().capabilities[0]
                    .note
                    .as_deref()
                    .unwrap()
                    .contains("read only")
            );

            assert_eq!(demo.display_name(), "Demo calendar");
            assert_eq!(demo.display_fields()[0].label, "Time zone");
            assert!(
                demo.integration().capabilities[0]
                    .note
                    .as_deref()
                    .unwrap()
                    .contains("Made-up demo")
            );
        });
    }
}
