//! Loopback-only acceptance fixture: real accounts/connection HTTP routes and `channel.v2`
//! `ext_ws` adapter, isolated SQLite/vault, fake `channel.v2` WebSocket service. Fixture writes
//! bypass the UI's normal approval flow deliberately to exercise the final adapter boundary.
//! Never use real account credentials.
use axum::{
    Extension, Json, Router,
    extract::Path,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
use steve_channel_api::{
    ActorOrigin, MessageContent, PrincipalRef, RemoteSpaceId, TimestampMs, WritePolicy,
};
use steve_channel_wire::{DEFAULT_TEST_WS_TOKEN, WsChannelServer};
use steve_channels::{
    Channels,
    adapters::ext_ws::{self, ExtWs, ExtWsHook},
    channel::{ActAsUser, ActTarget, MessageRef, OutContent, ReactionKind, SendKey},
    fake::v2::{CapabilityProfile, DEFAULT_GROUP_SPACE, FakeChannelDriver},
    history::HistoryRead,
    lifecycle::ConnectionRuntime,
};
use steve_flow::{FlowSetup, LinearExecutor, testkit::FakeCore};
use steve_modules::{
    Clock,
    accounts::{
        connections::{self, Connections, ConnectionsConfig},
        service::ensure_seeds,
    },
    testkit::{ME, TestEnv, WS, caller},
    vault::{Vault, keystore::FileKeyStore},
};
use zeroize::Zeroizing;

struct Fixture {
    env: TestEnv,
    _keys: tempfile::TempDir,
    _server: WsChannelServer,
    fake: Arc<FakeChannelDriver>,
    ext: Arc<ExtWs>,
    conns: Connections,
    conn: String,
}
type F = Extension<Arc<Fixture>>;

async fn state(Extension(f): F) -> Json<Value> {
    let conn = f.conns.get(&caller(WS, ME), &f.conn).unwrap();
    let inbound = steve_store::testkit::channels::inbound_history(f.env.store()).unwrap();
    let sent = f.fake.sent_messages().len();
    Json(json!({
        "connection": conn,
        "sent_count": sent,
        "acked": f.fake.acked_seq(),
        "inbound": inbound,
        "now": f.env.clock.now()
    }))
}

async fn policy(Extension(f): F, Json(body): Json<Value>) -> Json<Value> {
    let policy_str = body["policy"].as_str().unwrap_or("allowed");
    let wp = match policy_str {
        "restricted" => WritePolicy::Restricted,
        "forbidden" => WritePolicy::Forbidden,
        _ => WritePolicy::Allowed,
    };
    f.fake.set_write_policy(wp);
    if body["target_blocked"] == true {
        f.fake.forbid_space(DEFAULT_GROUP_SPACE);
    } else {
        f.fake.unforbid_space(DEFAULT_GROUP_SPACE);
    }
    Json(json!({"policy": policy_str, "target_blocked": body["target_blocked"] == true}))
}

async fn write(Extension(f): F, Path(method): Path<String>) -> Json<Value> {
    let cx = f.conns.cx(WS, &f.conn).unwrap();
    let target = MessageRef::platform(DEFAULT_GROUP_SPACE, "m_target");
    let key = SendKey(steve_store::uid("manual"));
    let result = match method.as_str() {
        "send" => f
            .ext
            .send(
                &cx,
                &ActTarget::Space {
                    ext_id: DEFAULT_GROUP_SPACE.into(),
                },
                &OutContent::text("explicit fixture send"),
                &key,
            )
            .await
            .map(|_| ()),
        "reply" => f
            .ext
            .send(
                &cx,
                &ActTarget::Reply {
                    to: target,
                    in_thread: true,
                },
                &OutContent::text("explicit fixture reply"),
                &key,
            )
            .await
            .map(|_| ()),
        "recall" => f.ext.recall(&cx, &target).await,
        "add" => f
            .ext
            .add_reaction(&cx, &target, ReactionKind::Ack)
            .await
            .map(|_| ()),
        "remove" => f.ext.remove_reaction(&cx, &target, "r_target").await,
        _ => return Json(json!({"ok": false, "error": "unknown fixture operation"})),
    };
    Json(match result {
        Ok(()) => json!({"ok": true}),
        Err(e) => json!({"ok": false, "error": e.to_string()}),
    })
}

async fn read(Extension(f): F) -> Json<Value> {
    let cx = f.conns.cx(WS, &f.conn).unwrap();
    let now = f.env.clock.now();
    let result = f
        .ext
        .read(&cx, DEFAULT_GROUP_SPACE, now - 3_600_000, now, 10)
        .await;
    Json(json!({"ok": result.is_ok()}))
}

async fn message(Extension(f): F) -> Json<Value> {
    let _loc = f.fake.inject_message(
        RemoteSpaceId::from(DEFAULT_GROUP_SPACE),
        PrincipalRef::human("u_other", "Other"),
        ActorOrigin::Peer,
        MessageContent::plain("old message before enabling"),
        None,
        None,
    );
    Json(json!({"ok": true, "at": TimestampMs::new(f.env.clock.now()).as_i64()}))
}

async fn advance(Extension(f): F) -> Json<Value> {
    f.env.clock.advance(5 * 60_000);
    Json(json!({"now": f.env.clock.now()}))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fake = Arc::new(FakeChannelDriver::new(CapabilityProfile::DelegatedUser));
    let server = WsChannelServer::start(DEFAULT_TEST_WS_TOKEN, fake.clone()).await?;
    let setup = FlowSetup::new(Arc::new(FakeCore::default()));
    let env = TestEnv::new(|r| {
        setup.register(r);
        connections::register(r);
    });
    env.store().write(|w| ensure_seeds(w, WS))?;
    env.store().write(|w| {
        steve_store::Systems(w).upsert_declared(
            ext_ws::SYSTEM,
            ext_ws::SYSTEM_LABEL,
            "ext_ws",
            steve_store::now(),
        )
    })?;
    let keys = tempfile::tempdir()?;
    let vault = Vault::new(
        env.store().clone(),
        Arc::new(FileKeyStore::open(keys.path())?),
    );
    vault.init(WS, ME)?;
    let ext = Arc::new(ExtWs::new());
    let conns = Connections::builder(
        env.modules.clone(),
        vault,
        ConnectionsConfig::new(Vec::new(), true, |_| None),
    )
    .provider(ext.clone())
    .build();
    let flow = setup
        .connections(conns.clone())
        .build(env.modules.clone(), Arc::new(LinearExecutor));
    let ch = Channels::builder(env.modules.clone(), conns.clone(), Arc::new(flow))
        .decl(ext_ws::decl())
        .build();
    let mut fields = BTreeMap::new();
    fields.insert(ext_ws::URL.into(), Zeroizing::new(server.ws_url()));
    fields.insert(
        ext_ws::TOKEN.into(),
        Zeroizing::new(DEFAULT_TEST_WS_TOKEN.into()),
    );
    let conn = conns
        .create(&caller(WS, ME), ext_ws::ADAPTER, &fields, json!({}))
        .await?
        .id;
    conns.patch(
        &caller(WS, ME),
        &conn,
        None,
        Some(vec!["msg.receive".into()]),
    )?;
    let rt = ConnectionRuntime::builder(ch.clone())
        .hook(
            ext_ws::ADAPTER,
            Some(ext_ws::decl()),
            Arc::new(ExtWsHook::new(ch.clone(), ext.clone())),
        )
        .build();
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    drop(rt.start(rx));
    let modules = env.modules.clone();
    let fixture = Arc::new(Fixture {
        env,
        _keys: keys,
        _server: server,
        fake,
        ext,
        conns: conns.clone(),
        conn,
    });
    let events = fixture.clone();
    tokio::spawn(async move {
        loop {
            for event in events.env.take_events() {
                let _ = tx.send(steve_modules::testkit::notification(event)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    });
    let api = connections::routes(conns.clone())
        .merge(steve_modules::accounts::api::routes(conns))
        .merge(steve_channels::channels_api::routes(ch.clone()))
        .merge(steve_channels::api::routes(ch));
    let app = Router::new()
        .nest("/api", api)
        .route("/fixture/state", get(state))
        .route("/fixture/policy", post(policy))
        .route("/fixture/write/{method}", post(write))
        .route("/fixture/read", get(read))
        .route("/fixture/message", post(message))
        .route("/fixture/advance", post(advance))
        .layer(Extension(fixture))
        .layer(Extension(caller(WS, ME)))
        .with_state(modules);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    println!("http://{}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
