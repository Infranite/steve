//! A migrated store, the vault on a file key store, connections with the built-in calendar sources
//! and a scripted one, a [`Calendar`], and an ICS server on loopback. Synthetic data only.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use serde_json::Value;
use steve_calendar::profile::{
    Busy, CalendarSource, Changes, Features, RemoteCalendar, RemoteEvent, SourceError, Window,
};
use steve_calendar::sources::{DemoSource, IcsSource};
use steve_calendar::{Calendar, Features as F};
use steve_modules::Caller;
use steve_modules::accounts::connections::{
    AccountInfo, AuthKind, ConnCx, ConnectionProvider, Connections, ConnectionsConfig, FieldDef,
    ProviderError,
};
use steve_modules::testkit::{ME, TestEnv, WS, caller};
use steve_modules::vault::Vault;
use steve_modules::vault::keystore::FileKeyStore;
use steve_store::calendar::{CalRow, CalendarRepo, EventRow};
use tempfile::TempDir;
use tokio::sync::Notify;
use zeroize::Zeroizing;

pub const DAY: i64 = 86_400_000;

/// A source whose answers the test sets: calendars, a changes script, free/busy.
#[derive(Default)]
pub struct Scripted {
    pub calendars: Mutex<Vec<RemoteCalendar>>,
    /// `changes` answers, in order (cursor in, answer out).
    pub changes: Mutex<Vec<Changes>>,
    pub cursors: Mutex<Vec<Option<String>>>,
    /// Once the script is used up: every event the source has. Asked without a cursor it answers
    /// those in the window (cursor `all`); with one, that nothing changed.
    pub all: Mutex<Vec<RemoteEvent>>,
    pub fail: Mutex<Option<SourceError>>,
    pub get: Mutex<Option<RemoteEvent>>,
    pub calendar_calls: AtomicUsize,
    pub changes_calls: AtomicUsize,
    pub list_calls: AtomicUsize,
    pub get_calls: AtomicUsize,
    pub calendar_called: Notify,
    #[allow(clippy::type_complexity)]
    pub on_changes: Mutex<
        Option<
            Box<dyn Fn(&str, Option<&str>) -> Option<Result<Changes, SourceError>> + Send + Sync>,
        >,
    >,
}

pub struct ScriptedSource(pub Arc<Scripted>);

#[async_trait]
impl ConnectionProvider for ScriptedSource {
    fn id(&self) -> &str {
        "cal_script"
    }
    fn system(&self) -> &str {
        "cal_script"
    }
    fn name(&self) -> &str {
        "Scripted"
    }
    fn caps(&self) -> &[&'static str] {
        &["cal.read"]
    }
    fn auth(&self) -> AuthKind {
        AuthKind::Credential
    }
    fn fields(&self) -> &[FieldDef] {
        &[]
    }
    async fn verify(&self, cx: &ConnCx) -> Result<AccountInfo, ProviderError> {
        Ok(AccountInfo::new(format!("s:{}", cx.id()), "Scripted").kind("calendar"))
    }
}

#[async_trait]
impl CalendarSource for ScriptedSource {
    fn adapter(&self) -> &str {
        "cal_script"
    }
    fn cached_features(&self, _: &ConnCx) -> Option<Features> {
        Some(F::of(&["changes", "instances", "ical_uid"]))
    }
    async fn features(&self, cx: &ConnCx) -> Result<Option<Features>, SourceError> {
        Ok(self.cached_features(cx))
    }
    async fn calendars(&self, _: &ConnCx) -> Result<Vec<RemoteCalendar>, SourceError> {
        self.0.calendar_calls.fetch_add(1, Ordering::Relaxed);
        self.0.calendar_called.notify_waiters();
        if let Some(e) = self.0.fail.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(self.0.calendars.lock().unwrap().clone())
    }
    async fn changes(
        &self,
        _: &ConnCx,
        calendar: &str,
        cursor: Option<&str>,
        w: Window,
    ) -> Result<Changes, SourceError> {
        self.0.changes_calls.fetch_add(1, Ordering::Relaxed);
        self.0
            .cursors
            .lock()
            .unwrap()
            .push(cursor.map(str::to_string));
        let hook_result = {
            let guard = self.0.on_changes.lock().unwrap();
            guard.as_ref().and_then(|f| f(calendar, cursor))
        };
        if let Some(res) = hook_result {
            return res;
        }
        let mut xs = self.0.changes.lock().unwrap();
        if xs.is_empty() {
            let all = self.0.all.lock().unwrap();
            let events = match cursor {
                Some(_) => Vec::new(),
                None => all
                    .iter()
                    .filter(|e| {
                        e.start.ms.is_some_and(|s| s < w.to_ms)
                            && e.end.ms.is_some_and(|e| e > w.from_ms)
                    })
                    .cloned()
                    .collect(),
            };
            let cursor = match cursor {
                None if !all.is_empty() => Some("all".to_string()),
                c => c.map(str::to_string),
            };
            return Ok(Changes {
                events,
                cursor,
                ..Default::default()
            });
        }
        Ok(xs.remove(0))
    }
    async fn list(&self, _: &ConnCx, _: &str, _: Window) -> Result<Vec<RemoteEvent>, SourceError> {
        self.0.list_calls.fetch_add(1, Ordering::Relaxed);
        Err(SourceError::Unsupported)
    }
    async fn get(&self, _: &ConnCx, _: &str, _: &str) -> Result<Option<RemoteEvent>, SourceError> {
        self.0.get_calls.fetch_add(1, Ordering::Relaxed);
        Ok(self.0.get.lock().unwrap().clone())
    }
    async fn freebusy(&self, _: &ConnCx, _: &str, _: Window) -> Result<Vec<Busy>, SourceError> {
        Err(SourceError::Unsupported)
    }
}

/// An ICS file served on loopback; the test changes what it answers.
#[derive(Clone)]
pub struct IcsServer {
    pub url: String,
    pub state: Arc<Mutex<(u16, String)>>,
}

impl IcsServer {
    pub async fn start(body: &str) -> Self {
        let state = Arc::new(Mutex::new((200u16, body.to_string())));
        let s2 = state.clone();
        let app = Router::new().route(
            "/cal.ics",
            axum::routing::get(move || {
                let s = s2.clone();
                async move {
                    let (code, body) = s.lock().unwrap().clone();
                    (axum::http::StatusCode::from_u16(code).unwrap(), body)
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/cal.ics", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        Self { url, state }
    }
    pub fn set(&self, code: u16, body: &str) {
        *self.state.lock().unwrap() = (code, body.to_string());
    }
}

pub struct H {
    pub env: TestEnv,
    pub _keys: TempDir,
    pub conns: Connections,
    pub cal: Calendar,
    pub script: Arc<Scripted>,
    pub router: axum::Router,
}

pub fn me() -> Caller {
    caller(WS, ME)
}

pub async fn setup() -> H {
    let env = TestEnv::new(|r| steve_modules::accounts::connections::register(r));
    // the tests' wall times are UTC+8: the user says so, not the host's zone (CI runs in UTC)
    env.store()
        .write(|w| steve_store::TimezoneSettings(w).set_user(ME, Some("Asia/Shanghai")))
        .unwrap();
    env.store()
        .write(|w| {
            for (id, label) in [
                ("ics", "ICS"),
                ("cal_demo", "Demo"),
                ("cal_script", "Scripted"),
            ] {
                steve_store::Systems(w).upsert_declared(
                    id,
                    label,
                    "calendar",
                    steve_store::now(),
                )?;
            }
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    let keys = tempfile::tempdir().unwrap();
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path()).unwrap()),
    );
    vault.init(WS, ME).unwrap();
    let script = Arc::new(Scripted::default());
    let ics = Arc::new(IcsSource::new());
    let demo = Arc::new(DemoSource::new());
    let scripted = Arc::new(ScriptedSource(script.clone()));
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(vec!["http://127.0.0.1:8441".into()], true, |_| None),
    )
    .provider(ics.clone())
    .provider(demo.clone())
    .provider(scripted.clone())
    .build();
    let cal = Calendar::builder(env.modules.clone(), conns.clone())
        .source(ics)
        .source(demo)
        .source(scripted)
        .build();
    let router = steve_calendar::api::routes(cal.clone()).with_state(env.modules.clone());
    H {
        env,
        _keys: keys,
        conns,
        cal,
        script,
        router,
    }
}

impl H {
    pub async fn connect(&self, adapter: &str, fields: &[(&str, &str)]) -> String {
        let f: BTreeMap<String, Zeroizing<String>> = fields
            .iter()
            .map(|(k, v)| (k.to_string(), Zeroizing::new(v.to_string())))
            .collect();
        self.conns
            .create(&me(), adapter, &f, Value::Object(Default::default()))
            .await
            .unwrap_or_else(|e| panic!("connect {adapter}: {e}"))
            .id
    }
    pub async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        steve_modules::testkit::call(&self.router, Some(&me()), method, path, body.as_ref()).await
    }
    pub async fn call_as(
        &self,
        who: &Caller,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        steve_modules::testkit::call(&self.router, Some(who), method, path, body.as_ref()).await
    }
    pub fn now(&self) -> i64 {
        self.env.modules.clock.now()
    }
    pub fn calendars(&self, conn: &str) -> Vec<CalRow> {
        self.env
            .store()
            .read(|r| CalendarRepo::new(r).of_connection(conn))
            .unwrap()
    }

    pub fn events(&self, calendar: &str) -> Vec<EventRow> {
        self.env
            .store()
            .read(|r| CalendarRepo::new(r).events_of(calendar))
            .unwrap()
    }

    pub fn event(&self, id: &str) -> Option<EventRow> {
        self.env
            .store()
            .read(|r| CalendarRepo::new(r).event(id))
            .unwrap()
    }

    /// A contact with an email address Steve knows.
    pub fn contact(&self, name: &str, email: &str) -> String {
        use steve_modules::accounts::service::{self as accounts, NewAccountBody};
        use steve_modules::contacts::service::{NewContact, create_contact};

        let m = &self.env.modules;
        let party = create_contact(
            m,
            &me(),
            NewContact {
                name: name.into(),
                aliases: vec![],
                rels: vec![],
                org_id: None,
                title: None,
                kind: None,
                note: None,
                visibility: None,
            },
        )
        .unwrap()
        .head
        .id;
        accounts::create(
            m,
            &self.conns,
            &me(),
            NewAccountBody {
                system_id: "mail".into(),
                party_id: Some(party.clone()),
                kind: "work_email".into(),
                handle: email.into(),
                display_name: None,
            },
        )
        .unwrap();
        party
    }
}
