//! Signed HTTP download (`GET /node/upgrades/{operation}`): peer trust, signature and header
//! rejections (no cookie or bearer auth), 200/206 Range streaming, cancellation, and progress tracking.

mod node_harness;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::header::RETRY_AFTER;
use axum::http::{Request, StatusCode};
use futures::StreamExt;
use node_harness::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use steve_hub::api::AppState;
use steve_hub::bus::Bus;
use steve_hub::config::Config;
use steve_hub::nodes::upgrade::{LiveFleet, Timing, Upgrades};
use steve_hub::nodes::{self, NodeService, api_router, node_router, now};
use steve_node_api::upgrade_bridge::ARTIFACT_PREFIX;
use steve_node_wire::{Identity, identity};
use steve_store::Store;
use steve_store::nodes::{self as store_nodes, UPGRADE_DONE, UpgradeRow};
use steve_types::devices::{
    NODE_UPGRADE_RATE_LIMIT_MAX_BPS, NODE_UPGRADE_RATE_LIMIT_MIN_BPS, NodeUpgradeFailure,
    NodeUpgradeFailureCode, NodeUpgradeStep, NodeUpgradeTransferPath,
};
use tower::ServiceExt;

#[path = "support/local_node.rs"]
mod local_node;

fn seed_upgrade(
    store: &Store,
    dir: &std::path::Path,
    op: &str,
    node: &str,
    phase: &str,
    payload: &[u8],
) -> (std::path::PathBuf, String) {
    let upgrades_dir = dir.join("node-upgrades");
    std::fs::create_dir_all(&upgrades_dir).unwrap();
    let sha = hex::encode(Sha256::digest(payload));
    let file = upgrades_dir.join(format!("{sha}.tar.gz"));
    std::fs::write(&file, payload).unwrap();
    seed_upgrade_with_path(store, op, node, phase, &file, &sha, payload.len() as i64);
    (file, sha)
}

fn seed_upgrade_with_path(
    store: &Store,
    op: &str,
    node: &str,
    phase: &str,
    file: &std::path::Path,
    sha: &str,
    size: i64,
) {
    let row = UpgradeRow {
        operation_id: op.into(),
        node_id: node.into(),
        version: "0.99.0".into(),
        commit_sha: "c".repeat(40),
        target: env!("STEVE_BUILD_TARGET").into(),
        from_version: Some("0.98.0".into()),
        artifact: format!("{ARTIFACT_PREFIX}{op}"),
        file: file.display().to_string(),
        sha256: sha.into(),
        size,
        requested_by: "u1".into(),
        force: false,
        phase: phase.into(),
        cancelled_from: None,
        error: None,
        failure: None,
        created: 1,
        updated: 1,
    };
    let prev = store
        .read(|r| store_nodes::upgrade_latest(r, node))
        .unwrap();
    if let Some(prev) = prev
        && !steve_store::nodes::UPGRADE_DONE.contains(&prev.phase.as_str())
    {
        store
            .write(|tx| {
                store_nodes::upgrade_phase(tx, &prev.operation_id, "abandoned", None, None, now())
            })
            .unwrap();
    }
    let inserted = store
        .write(|tx| store_nodes::upgrade_insert(tx, &row))
        .unwrap();
    assert!(inserted, "upgrade_insert must insert {op}");
}

fn signed_headers(
    hub_id: &str,
    node_id: &str,
    op: &str,
    at_ms: i64,
    signer: &Identity,
) -> [(String, String); 3] {
    let msg = identity::upgrade_fetch_message(hub_id, node_id, op, at_ms);
    let sig = signer.sign(&msg);
    [
        (identity::UPGRADE_FETCH_NODE_HEADER.into(), node_id.into()),
        (identity::UPGRADE_FETCH_AT_HEADER.into(), at_ms.to_string()),
        (identity::UPGRADE_FETCH_SIG_HEADER.into(), hex::encode(sig)),
    ]
}

async fn send_router(
    app: &axum::Router,
    peer: SocketAddr,
    uri: &str,
    extra: &[(&str, &str)],
) -> axum::response::Response {
    let mut builder = Request::builder().method("GET").uri(uri);
    for (k, v) in extra {
        builder = builder.header(*k, *v);
    }
    let mut req = builder.body(Body::empty()).unwrap();
    req.extensions_mut().insert(ConnectInfo(peer));
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn rejected_requests_return_403_for_auth_peer_state_time_and_path_checks() {
    let h = Hub::start().await;
    let (id_a, node_a) = h.paired("u1").await;
    let (id_b, node_b) = h.paired("u1").await;
    let payload = b"archive-bytes-for-403-matrix";
    let (file, sha) = seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_a",
        node_a.as_str(),
        "staging",
        payload,
    );
    h.fleet
        .upgrade_transfers()
        .begin("nup_a", payload.len() as u64);
    seed_upgrade_with_path(
        &h.store,
        "nup_b",
        node_b.as_str(),
        "staging",
        &file,
        &sha,
        payload.len() as i64,
    );
    h.fleet
        .upgrade_transfers()
        .begin("nup_b", payload.len() as u64);
    let app = node_router(h.svc.clone());
    let local: SocketAddr = "127.0.0.1:41000".parse().unwrap();

    // 1. Unsigned -> empty-body 403.
    let res = send_router(&app, local, "/node/upgrades/nup_a", &[]).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(
        axum::body::to_bytes(res.into_body(), 1024)
            .await
            .unwrap()
            .is_empty()
    );

    // 2. Signed by another paired Node (`id_b` claiming `node_a`).
    let bad_key = signed_headers(&h.svc.hub_id, node_a.as_str(), "nup_a", now(), &id_b);
    let hdrs: Vec<(&str, &str)> = bad_key
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let res = send_router(&app, local, "/node/upgrades/nup_a", &hdrs).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 3. Node A validly signed, asking for Node B's operation.
    let wrong_op_owner = signed_headers(&h.svc.hub_id, node_a.as_str(), "nup_b", now(), &id_a);
    let hdrs: Vec<(&str, &str)> = wrong_op_owner
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let res = send_router(&app, local, "/node/upgrades/nup_b", &hdrs).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 4. Unknown / inactive operation returns 409 Conflict matching non-staging checks.
    let missing_op = signed_headers(&h.svc.hub_id, node_a.as_str(), "nup_missing", now(), &id_a);
    let hdrs: Vec<(&str, &str)> = missing_op
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let res = send_router(&app, local, "/node/upgrades/nup_missing", &hdrs).await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let missing_body: Value =
        serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1024).await.unwrap())
            .unwrap();
    assert_eq!(
        missing_body,
        json!({ "error": "upgrade is no longer staging" })
    );

    // 5. Non-proxy remote peer, even with valid signature.
    let remote_peer: SocketAddr = "198.51.100.25:55555".parse().unwrap();
    let valid_a = signed_headers(&h.svc.hub_id, node_a.as_str(), "nup_a", now(), &id_a);
    let hdrs: Vec<(&str, &str)> = valid_a
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let res = send_router(&app, remote_peer, "/node/upgrades/nup_a", &hdrs).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 6. Timestamp outside allowed clock skew (both too old and too far ahead).
    let stale = signed_headers(
        &h.svc.hub_id,
        node_a.as_str(),
        "nup_stale",
        now() - identity::UPGRADE_FETCH_MAX_SKEW_MS - 10_000,
        &id_a,
    );
    seed_upgrade_with_path(
        &h.store,
        "nup_stale",
        node_a.as_str(),
        "staging",
        &file,
        &sha,
        payload.len() as i64,
    );
    h.fleet
        .upgrade_transfers()
        .begin("nup_stale", payload.len() as u64);
    let hdrs: Vec<(&str, &str)> = stale
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let res = send_router(&app, local, "/node/upgrades/nup_stale", &hdrs).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let skew: identity::UpgradeHttpRefusal =
        serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 4096).await.unwrap())
            .unwrap();
    let identity::UpgradeHttpRefusal::ClockSkew { hub_ms } = skew;
    assert!(hub_ms > 0);
    let future = signed_headers(
        &h.svc.hub_id,
        node_a.as_str(),
        "nup_future",
        now() + identity::UPGRADE_FETCH_MAX_SKEW_MS + 10_000,
        &id_a,
    );
    seed_upgrade_with_path(
        &h.store,
        "nup_future",
        node_a.as_str(),
        "staging",
        &file,
        &sha,
        payload.len() as i64,
    );
    h.fleet
        .upgrade_transfers()
        .begin("nup_future", payload.len() as u64);
    let hdrs: Vec<(&str, &str)> = future
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let res = send_router(&app, local, "/node/upgrades/nup_future", &hdrs).await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let skew_future: identity::UpgradeHttpRefusal =
        serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 4096).await.unwrap())
            .unwrap();
    let identity::UpgradeHttpRefusal::ClockSkew { hub_ms } = skew_future;
    assert!(hub_ms > 0);

    // 6b. Trusted-proxy ingress requires exactly `x-forwarded-proto: https`.
    let proxy_svc = nodes::from_vars(&h.store, h.fleet.clone(), |k| {
        (k == "STEVE_NODE_PROXY_PEERS").then(|| "192.0.2.10".to_string())
    })
    .expect("proxy-enabled node service");
    let proxy_app = node_router(proxy_svc.clone());
    seed_upgrade_with_path(
        &h.store,
        "nup_proxy",
        node_a.as_str(),
        "staging",
        &file,
        &sha,
        payload.len() as i64,
    );
    proxy_svc
        .fleet
        .upgrade_transfers()
        .begin("nup_proxy", payload.len() as u64);
    let proxy_peer: SocketAddr = "192.0.2.10:50000".parse().unwrap();
    let proxy_sig = signed_headers(
        &proxy_svc.hub_id,
        node_a.as_str(),
        "nup_proxy",
        now(),
        &id_a,
    );
    let mut http_hdrs: Vec<(&str, &str)> = proxy_sig
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    http_hdrs.push(("x-forwarded-proto", "http"));
    assert_eq!(
        send_router(
            &proxy_app,
            proxy_peer,
            "/node/upgrades/nup_proxy",
            &http_hdrs
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let mut https_hdrs: Vec<(&str, &str)> = proxy_sig
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    https_hdrs.push(("x-forwarded-proto", "https"));
    assert_eq!(
        send_router(
            &proxy_app,
            proxy_peer,
            "/node/upgrades/nup_proxy",
            &https_hdrs
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        send_router(
            &proxy_app,
            remote_peer,
            "/node/upgrades/nup_proxy",
            &https_hdrs
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );

    // 7. Operations outside `staging` owned by the authenticated Node return 409 Conflict.
    for (i, phase) in [
        "preparing",
        "staged",
        "draining",
        "succeeded",
        "failed",
        "abandoned",
    ]
    .into_iter()
    .enumerate()
    {
        let op = format!("nup_phase_{i}");
        seed_upgrade_with_path(
            &h.store,
            &op,
            node_a.as_str(),
            phase,
            &file,
            &sha,
            payload.len() as i64,
        );
        let sig = signed_headers(&h.svc.hub_id, node_a.as_str(), &op, now(), &id_a);
        let hdrs: Vec<(&str, &str)> = sig.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let res = send_router(&app, local, &format!("/node/upgrades/{op}"), &hdrs).await;
        assert_eq!(res.status(), StatusCode::CONFLICT, "phase {phase}");
        let body: Value =
            serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 1024).await.unwrap())
                .unwrap();
        assert_eq!(
            body,
            json!({ "error": "upgrade is no longer staging" }),
            "phase {phase}"
        );
    }

    // 8. Archive path outside `<data>/node-upgrades` is refused.
    let outside = h.dir.path().join("outside.tar.gz");
    std::fs::write(&outside, payload).unwrap();
    seed_upgrade_with_path(
        &h.store,
        "nup_outside",
        node_a.as_str(),
        "staging",
        &outside,
        &sha,
        payload.len() as i64,
    );
    h.fleet
        .upgrade_transfers()
        .begin("nup_outside", payload.len() as u64);
    let sig = signed_headers(&h.svc.hub_id, node_a.as_str(), "nup_outside", now(), &id_a);
    let hdrs: Vec<(&str, &str)> = sig.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(
        send_router(&app, local, "/node/upgrades/nup_outside", &hdrs)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    // 9. Bearer token or cookie on node_router is always 403 (alone or paired with signature).
    for (k, v) in [
        ("authorization", "Bearer stt_owner_token"),
        ("cookie", "steve_session=owner_cookie"),
    ] {
        assert_eq!(
            send_router(&app, local, "/node/upgrades/nup_a", &[(k, v)])
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        let op = format!("nup_reject_{k}");
        seed_upgrade_with_path(
            &h.store,
            &op,
            node_a.as_str(),
            "staging",
            &file,
            &sha,
            payload.len() as i64,
        );
        let sig = signed_headers(&h.svc.hub_id, node_a.as_str(), &op, now(), &id_a);
        let mut hdrs: Vec<(&str, &str)> =
            sig.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        hdrs.push((k, v));
        assert_eq!(
            send_router(&app, local, &format!("/node/upgrades/{op}"), &hdrs)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_hub_app_refuses_real_owner_session_cookie_and_bearer_token() {
    steve_modules::net::forbid_in_this_process();
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut vars: HashMap<String, String> = HashMap::new();
    for (k, v) in [
        ("HOME", h.display().to_string()),
        ("STEVE_HOME", h.join("steve").display().to_string()),
        ("STEVE_PORT", port.to_string()),
        ("STEVE_HOST", "127.0.0.1".into()),
        ("STEVE_PUBLIC_URL", format!("http://127.0.0.1:{port}")),
        ("STEVE_DEV_LOGIN", "1".into()),
        ("STEVE_REPO", "/nonexistent".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_FORBID_REAL_HOSTS", "1".into()),
        ("STEVE_NO_RESUME", "0".into()),
        ("STEVE_LOCAL_NODE_PORT", "0".into()),
        ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
        ("STEVE_MODELS_FAST", "claude-haiku-5-5".into()),
        ("STEVE_MODELS_SMART", "claude-sonnet-5-5".into()),
        ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
        ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
        ("STEVE_BACKUP", "off".into()),
    ] {
        vars.insert(k.into(), v);
    }
    let vars = Arc::new(vars);
    let get = {
        let vars = vars.clone();
        move |k: &str| vars.get(k).cloned()
    };
    let cfg = Arc::new(Config::from_vars(&get).unwrap());
    for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    let bus = Bus::new(Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let w = steve_hub::wire::wire_with(&cfg, &bus, Arc::new(get.clone())).unwrap();
    let _local = local_node::attach(&w, &cfg, &vars).await;
    let store = Store::open(cfg.db_path(), steve_store::FnPublisher(|_| {})).unwrap();
    store.ensure_workspace().unwrap();
    steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();
    let payload = b"owner-auth-must-not-download-node-upgrades";
    seed_upgrade(
        &store,
        &cfg.data_dir,
        "nup_owner_deny",
        "n_a",
        "staging",
        payload,
    );

    let st = AppState::new(cfg.clone(), w.backend, w.domain, bus)
        .with_nodes(w.nodes.clone())
        .with_modules(w.modules)
        .with_oidc(w.oidc.clone());
    steve_hub::app::boot(&st).await.unwrap();
    let app = steve_hub::app::app(st, w.auth, w.mcp, w.module_routes, w.root_routes);
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let dev = client.get(format!("{base}/auth/dev")).send().await.unwrap();
    let cookie = dev
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|s| s.split(';').next())
        .find(|s| s.starts_with("steve_session="))
        .expect("dev login sets steve_session cookie")
        .to_string();

    let res_cookie = client
        .get(format!("{base}/node/upgrades/nup_owner_deny"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(res_cookie.status(), reqwest::StatusCode::FORBIDDEN);

    let owner = store.access().owner().unwrap().expect("owner");
    let (_, tok) = store
        .access()
        .token_create(&owner.id, "upgrade-test", None)
        .unwrap();
    let sign_in = client
        .post(format!("{base}/auth/token"))
        .json(&json!({
            "user": owner.name,
            "token": tok,
            "client": { "kind": "cli", "name": "test", "platform": "macOS", "version": "1" },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(sign_in.status(), reqwest::StatusCode::OK);
    let signed: Value = sign_in.json().await.unwrap();
    let cred = signed["credential"].as_str().unwrap();

    let res_bearer = client
        .get(format!("{base}/node/upgrades/nup_owner_deny"))
        .header("authorization", format!("Bearer {cred}"))
        .send()
        .await
        .unwrap();
    assert_eq!(res_bearer.status(), reqwest::StatusCode::FORBIDDEN);

    // Owner API `/api/nodes` resolves structured `failure` (while leaving plain `error`) and
    // requester identity (`requested_by_self` / `requested_by_name`).
    let pk = [7u8; 32];
    store
        .write(|tx| {
            store_nodes::create_pairing_as(tx, "hash_owner_node", &owner.id, 1, i64::MAX, true)?;
            store_nodes::claim_pairing(
                tx,
                "hash_owner_node",
                &store_nodes::NewNode {
                    node_id: "n_owner_view",
                    name: "Build box",
                    pubkey: &pk,
                    fingerprint: "fp_owner",
                },
                2,
            )?;
            let mut stall = NodeUpgradeFailure::new(
                NodeUpgradeStep::Staging,
                NodeUpgradeFailureCode::StageStall,
                false,
            );
            stall.path = Some(NodeUpgradeTransferPath::Http);
            stall.done = Some(43_201_331);
            stall.total = Some(97_517_568);
            stall.duration_ms = Some(600_000);
            let row = UpgradeRow {
                operation_id: "nup_owner_fail".into(),
                node_id: "n_owner_view".into(),
                version: "0.25.0".into(),
                commit_sha: "d".repeat(40),
                target: env!("STEVE_BUILD_TARGET").into(),
                from_version: Some("0.24.0".into()),
                artifact: format!("{ARTIFACT_PREFIX}nup_owner_fail"),
                file: String::new(),
                sha256: "e".repeat(64),
                size: 97_517_568,
                requested_by: owner.id.clone(),
                force: false,
                phase: "failed".into(),
                cancelled_from: None,
                error: Some("fetched 41.2 MB of 93.0 MB via HTTP; no new data for 10 min".into()),
                failure: Some(stall),
                created: 10,
                updated: 20,
            };
            store_nodes::upgrade_insert(tx, &row)?;
            Ok::<(), steve_store::StoreError>(())
        })
        .unwrap();

    let api_nodes = client
        .get(format!("{base}/api/nodes"))
        .header("authorization", format!("Bearer {cred}"))
        .send()
        .await
        .unwrap();
    assert_eq!(api_nodes.status(), reqwest::StatusCode::OK);
    let body: Value = api_nodes.json().await.unwrap();
    let owned = body["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == "n_owner_view")
        .expect("owned node listed in /api/nodes");
    let latest = &owned["upgrade"]["latest"];
    assert_eq!(
        latest["error"],
        "fetched 41.2 MB of 93.0 MB via HTTP; no new data for 10 min"
    );
    assert_eq!(latest["failure"]["step"], "staging");
    assert_eq!(latest["failure"]["code"], "stage_stall");
    assert_eq!(latest["failure"]["switched"], false);
    assert_eq!(latest["failure"]["path"], "http");
    assert_eq!(latest["failure"]["done"], 43_201_331);
    assert_eq!(latest["failure"]["total"], 97_517_568);
    assert_eq!(latest["failure"]["duration_ms"], 600_000);
    assert_eq!(latest["requested_by_self"], true);
    assert_eq!(latest["requested_by_name"], owner.name);

    server.abort();
}

#[tokio::test]
async fn range_requests_return_206_exact_bytes_etag_and_record_http_progress() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let payload: Vec<u8> = (0..(256 * 1024 + 321))
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect();
    let (_, sha) = seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_range",
        node.as_str(),
        "staging",
        &payload,
    );
    h.svc
        .fleet
        .upgrade_transfers()
        .begin("nup_range", payload.len() as u64);

    let client = reqwest::Client::new();
    let url = format!("{}/node/upgrades/nup_range", h.url());

    // 1. Full GET -> 200 with ETag == "<sha256>" and Accept-Ranges: bytes.
    let s = signed_headers(&h.svc.hub_id, node.as_str(), "nup_range", now(), &id);
    let mut req = client.get(&url);
    for (k, v) in &s {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("accept-ranges")
            .and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    assert_eq!(
        resp.headers().get("etag").and_then(|v| v.to_str().ok()),
        Some(format!("\"{sha}\"").as_str())
    );
    let full_bytes = resp.bytes().await.unwrap();
    assert_eq!(full_bytes.as_ref(), payload.as_slice());

    // 2. Partial closed Range -> 206.
    let op2 = "nup_range_resume";
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        op2,
        node.as_str(),
        "staging",
        &payload,
    );
    h.svc
        .fleet
        .upgrade_transfers()
        .begin(op2, payload.len() as u64);
    let url2 = format!("{}/node/upgrades/{op2}", h.url());

    let s1 = signed_headers(&h.svc.hub_id, node.as_str(), op2, now(), &id);
    let mut req = client.get(&url2).header("range", "bytes=0-131071");
    for (k, v) in &s1 {
        req = req.header(k.as_str(), v.as_str());
    }
    let r1 = req.send().await.unwrap();
    assert_eq!(r1.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r1.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 0-131071/{}", payload.len()).as_str())
    );
    assert_eq!(
        r1.headers().get("etag").and_then(|v| v.to_str().ok()),
        Some(format!("\"{sha}\"").as_str())
    );
    let b1 = r1.bytes().await.unwrap();
    assert_eq!(b1.as_ref(), &payload[..131072]);

    let snap1 = h
        .svc
        .fleet
        .upgrade_transfers()
        .snapshot(op2)
        .expect("transfer snapshot after first HTTP range");
    assert_eq!(snap1.path, Some(NodeUpgradeTransferPath::Http));
    assert_eq!(snap1.done, 131072);
    assert_eq!(snap1.total, payload.len() as u64);
    assert_eq!(snap1.restarts, 0);

    // 3. Resumed open-ended Range from offset 131072 -> 206, increments restarts and finishes total.
    let s2 = signed_headers(&h.svc.hub_id, node.as_str(), op2, now(), &id);
    let mut req = client.get(&url2).header("range", "bytes=131072-");
    for (k, v) in &s2 {
        req = req.header(k.as_str(), v.as_str());
    }
    let r2 = req.send().await.unwrap();
    assert_eq!(r2.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r2.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 131072-{}/{}", payload.len() - 1, payload.len()).as_str())
    );
    let b2 = r2.bytes().await.unwrap();
    assert_eq!(b2.as_ref(), &payload[131072..]);

    let snap2 = h.svc.fleet.upgrade_transfers().snapshot(op2).unwrap();
    assert_eq!(snap2.path, Some(NodeUpgradeTransferPath::Http));
    assert_eq!(snap2.done, payload.len() as u64);
    assert_eq!(snap2.restarts, 1);

    // 3b. Upgrades::view exposes `"transfer"` recording `path: "http"`.
    let up = Upgrades::with(
        h.store.clone(),
        h.fleet.data_dir().to_path_buf(),
        Arc::new(LiveFleet {
            fleet: h.fleet.clone(),
        }),
        Timing::from_vars(|_| None),
        None,
        None,
    );
    let node_row = h
        .store
        .read(|c| store_nodes::get(c, node.as_str()))
        .unwrap()
        .unwrap();
    let op_row = h
        .store
        .read(|c| store_nodes::upgrade_get(c, op2))
        .unwrap()
        .unwrap();
    let viewed = up.view(
        &node_row,
        "notify",
        Some(&op_row),
        None,
        &h.fleet.link_snapshot(node.as_str()),
        None,
    );
    assert_eq!(viewed["transfer"]["path"], "http");
    assert_eq!(viewed["transfer"]["done"], payload.len() as u64);
    assert_eq!(viewed["transfer"]["restarts"], 1);

    // 3c. Suffix Range: bytes=-100 -> 206 with exact last 100 bytes.
    let s_suffix = signed_headers(&h.svc.hub_id, node.as_str(), op2, now(), &id);
    let mut req = client.get(&url2).header("range", "bytes=-100");
    for (k, v) in &s_suffix {
        req = req.header(k.as_str(), v.as_str());
    }
    let r_suffix = req.send().await.unwrap();
    assert_eq!(r_suffix.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        r_suffix
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(
            format!(
                "bytes {}-{}/{}",
                payload.len() - 100,
                payload.len() - 1,
                payload.len()
            )
            .as_str()
        )
    );
    let b_suffix = r_suffix.bytes().await.unwrap();
    assert_eq!(b_suffix.as_ref(), &payload[payload.len() - 100..]);

    // 4. Out-of-bounds Range -> 416 Content-Range: bytes */<total>.
    let s3 = signed_headers(&h.svc.hub_id, node.as_str(), op2, now(), &id);
    let mut req = client
        .get(&url2)
        .header("range", format!("bytes={}-", payload.len()));
    for (k, v) in &s3 {
        req = req.header(k.as_str(), v.as_str());
    }
    let r3 = req.send().await.unwrap();
    assert_eq!(r3.status(), reqwest::StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        r3.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes */{}", payload.len()).as_str())
    );

    // 5. HEAD returns metadata headers without incrementing restarts, and inactive board returns 409
    // without creating or resurrecting any TransferBoard entry.
    let restarts_before_head = h
        .svc
        .fleet
        .upgrade_transfers()
        .snapshot(op2)
        .unwrap()
        .restarts;
    assert_eq!(restarts_before_head, 2);
    let s_head = signed_headers(&h.svc.hub_id, node.as_str(), op2, now(), &id);
    let mut head_req = client.head(&url2);
    for (k, v) in &s_head {
        head_req = head_req.header(k.as_str(), v.as_str());
    }
    let head_resp = head_req.send().await.unwrap();
    assert_eq!(head_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        head_resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok()),
        Some(payload.len().to_string().as_str())
    );
    assert_eq!(
        h.svc
            .fleet
            .upgrade_transfers()
            .snapshot(op2)
            .unwrap()
            .restarts,
        restarts_before_head
    );

    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_unbegun",
        node.as_str(),
        "staging",
        &payload,
    );
    let s_unbegun = signed_headers(&h.svc.hub_id, node.as_str(), "nup_unbegun", now(), &id);
    let mut unbegun_req = client.get(format!("{}/node/upgrades/nup_unbegun", h.url()));
    for (k, v) in &s_unbegun {
        unbegun_req = unbegun_req.header(k.as_str(), v.as_str());
    }
    let r_unbegun = unbegun_req.send().await.unwrap();
    assert_eq!(r_unbegun.status(), reqwest::StatusCode::CONFLICT);
    assert!(
        h.svc
            .fleet
            .upgrade_transfers()
            .snapshot("nup_unbegun")
            .is_none()
    );
}

#[tokio::test]
async fn watch_signal_alone_terminates_active_http_response_without_db_change() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let payload = vec![0x51u8; 8 * 1024 * 1024];
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_watch_only",
        node.as_str(),
        "staging",
        &payload,
    );
    h.svc
        .fleet
        .upgrade_transfers()
        .begin("nup_watch_only", payload.len() as u64);

    let client = reqwest::Client::new();
    let url = format!("{}/node/upgrades/nup_watch_only", h.url());
    let s = signed_headers(&h.svc.hub_id, node.as_str(), "nup_watch_only", now(), &id);
    let mut req = client.get(&url);
    for (k, v) in &s {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let mut stream = resp.bytes_stream();
    let first = stream.next().await.expect("first chunk").expect("chunk ok");
    assert!(!first.is_empty());

    // Signal watch ONLY (SQLite still says `staging` — well under the 1 s DB recheck interval).
    h.svc
        .fleet
        .upgrade_transfers()
        .finish_staging("nup_watch_only");

    let mut received = first.len();
    let mut ended_with_error = false;
    let deadline = tokio::time::sleep(Duration::from_millis(750));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("watch signal alone did not stop stream quickly"),
            item = stream.next() => match item {
                Some(Ok(chunk)) => received += chunk.len(),
                Some(Err(_)) => {
                    ended_with_error = true;
                    break;
                }
                None => break,
            }
        }
    }
    assert!(
        ended_with_error || received < payload.len(),
        "watch signal alone must stop active stream (received {received} of {})",
        payload.len()
    );
}

#[tokio::test]
async fn leaving_staging_mid_stream_terminates_active_http_response() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    // Large enough (> several socket buffers / 64 KiB stream chunks) to remain mid-stream.
    let payload = vec![0x42u8; 8 * 1024 * 1024];
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_cancel",
        node.as_str(),
        "staging",
        &payload,
    );
    h.svc
        .fleet
        .upgrade_transfers()
        .begin("nup_cancel", payload.len() as u64);

    let client = reqwest::Client::new();
    let url = format!("{}/node/upgrades/nup_cancel", h.url());
    let s = signed_headers(&h.svc.hub_id, node.as_str(), "nup_cancel", now(), &id);
    let mut req = client.get(&url);
    for (k, v) in &s {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let mut stream = resp.bytes_stream();
    let first = stream.next().await.expect("first chunk").expect("chunk ok");
    assert!(!first.is_empty());

    // Transition out of `staging` and signal active transfers.
    h.store
        .write(|tx| store_nodes::upgrade_phase(tx, "nup_cancel", "abandoned", None, None, now()))
        .unwrap();
    h.svc.fleet.upgrade_transfers().finish_staging("nup_cancel");

    let mut received = first.len();
    let mut ended_with_error = false;
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("stream did not terminate after cancellation"),
            item = stream.next() => match item {
                Some(Ok(chunk)) => received += chunk.len(),
                Some(Err(_)) => {
                    ended_with_error = true;
                    break;
                }
                None => break,
            }
        }
    }
    assert!(
        ended_with_error || received < payload.len(),
        "response must abort or end short once staging stops (received {received} of {})",
        payload.len()
    );
}

/// 2 MiB paced at 128 KiB/s (~16 s uncancelled, 32 KiB / 250 ms slice) keeps the server-side
/// stream deterministically mid-flight across `STREAM_PHASE_CHECK_INTERVAL` (1 s) and the
/// background `spawn_blocking` SQLite phase probe, independent of OS loopback TCP buffer sizes.
const DB_CANCEL_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
const DB_CANCEL_RATE_BPS: i64 = 128 * 1024;

#[tokio::test]
async fn db_transition_out_of_staging_without_board_signal_stops_http_stream() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let payload = vec![0x24u8; DB_CANCEL_PAYLOAD_BYTES];
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_db_cancel",
        node.as_str(),
        "staging",
        &payload,
    );
    assert!(
        h.store
            .write(|tx| {
                store_nodes::set_upgrade_rate_limit(tx, node.as_str(), Some(DB_CANCEL_RATE_BPS))
            })
            .unwrap(),
        "paired remote node must accept per-node upgrade rate limit"
    );
    h.svc
        .fleet
        .upgrade_transfers()
        .begin("nup_db_cancel", payload.len() as u64);

    let client = reqwest::Client::new();
    let url = format!("{}/node/upgrades/nup_db_cancel", h.url());
    let s = signed_headers(&h.svc.hub_id, node.as_str(), "nup_db_cancel", now(), &id);
    let mut req = client.get(&url);
    for (k, v) in &s {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let mut stream = resp.bytes_stream();
    let first = stream.next().await.expect("first chunk").expect("chunk ok");
    assert!(!first.is_empty());

    // Update DB phase only (no explicit TransferBoard::finish_staging call); server-side pacing
    // spans the 1 s periodic DB phase check while the client drains chunks without a blind sleep.
    h.store
        .write(|tx| store_nodes::upgrade_phase(tx, "nup_db_cancel", "abandoned", None, None, now()))
        .unwrap();

    let mut received = first.len();
    let mut ended_with_error = false;
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("stream did not stop after DB phase change"),
            item = stream.next() => match item {
                Some(Ok(chunk)) => received += chunk.len(),
                Some(Err(_)) => {
                    ended_with_error = true;
                    break;
                }
                None => break,
            }
        }
    }
    assert!(
        ended_with_error && received < payload.len(),
        "DB transition out of staging must abort active stream early (ended_with_error={ended_with_error}, received {received} of {})",
        payload.len()
    );
}

#[tokio::test]
async fn progress_endpoint_requires_signed_staging_request() {
    let h = Hub::start().await;
    let (_id, _node) = h.paired("u1").await;
    let client = reqwest::Client::new();
    let resp_inactive = client
        .post(format!("{}/node/upgrades/nup_prog/progress", h.url()))
        .json(&serde_json::json!({ "received": 100 }))
        .send()
        .await
        .unwrap();
    // Inactive operations are rejected with 409 Conflict (not 404/405 unmounted).
    assert_eq!(resp_inactive.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        resp_inactive.json::<Value>().await.unwrap(),
        json!({ "error": "upgrade is no longer staging" })
    );

    // Once active on the transfer board, unsigned POST to /progress must return 403 Forbidden.
    h.svc.fleet.upgrade_transfers().begin("nup_prog", 1024);
    let resp_active = client
        .post(format!("{}/node/upgrades/nup_prog/progress", h.url()))
        .json(&serde_json::json!({ "received": 100 }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_active.status(), reqwest::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn progress_endpoint_updates_transfer_board_and_enforces_auth_bounds_and_separate_rate_limit()
{
    let h = Hub::start().await;
    let (id_a, node_a) = h.paired("u1").await;
    let (id_b, _node_b) = h.paired("u1").await;
    let payload = vec![0x7au8; 2048];
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_prog_ok",
        node_a.as_str(),
        "staging",
        &payload,
    );
    let transfers = h.svc.fleet.upgrade_transfers();
    transfers.begin("nup_prog_ok", payload.len() as u64);

    let app = node_router(h.svc.clone());
    let local: SocketAddr = "127.0.0.1:41010".parse().unwrap();
    let send_progress = |op: &str, hdrs: &[(&str, &str)], body_bytes: Vec<u8>| {
        let app = app.clone();
        let uri = format!("/node/upgrades/{op}/progress");
        let mut builder = Request::builder()
            .method("POST")
            .uri(&uri)
            .header("content-type", "application/json");
        for (k, v) in hdrs {
            builder = builder.header(*k, *v);
        }
        let mut req = builder.body(Body::from(body_bytes)).unwrap();
        req.extensions_mut().insert(ConnectInfo(local));
        async move { app.oneshot(req).await.unwrap() }
    };
    let prog_headers = |signer: &Identity, node_id: &str, op: &str, at: i64, rec: u64| {
        let msg = identity::upgrade_progress_message(&h.svc.hub_id, node_id, op, at, rec);
        let sig = signer.sign(&msg);
        [
            (identity::UPGRADE_FETCH_NODE_HEADER, node_id.to_string()),
            (identity::UPGRADE_FETCH_AT_HEADER, at.to_string()),
            (identity::UPGRADE_FETCH_SIG_HEADER, hex::encode(sig)),
        ]
    };

    // Valid signed progress report returns 204 and updates TransferBoard snapshot.
    let h1 = prog_headers(&id_a, node_a.as_str(), "nup_prog_ok", now(), 512);
    let refs1: Vec<(&str, &str)> = h1.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let r1 = send_progress("nup_prog_ok", &refs1, br#"{"received":512}"#.to_vec()).await;
    assert_eq!(r1.status(), StatusCode::NO_CONTENT);
    assert_eq!(transfers.snapshot("nup_prog_ok").unwrap().done, 512);

    // Owner credentials refused (403).
    let mut with_auth = refs1.clone();
    with_auth.push(("authorization", "Bearer owner-tok"));
    assert_eq!(
        send_progress("nup_prog_ok", &with_auth, br#"{"received":512}"#.to_vec())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    // Wrong Node key refused (403).
    let wrong_key = prog_headers(&id_b, node_a.as_str(), "nup_prog_ok", now(), 600);
    let refs_wrong: Vec<(&str, &str)> = wrong_key.iter().map(|(k, v)| (*k, v.as_str())).collect();
    assert_eq!(
        send_progress("nup_prog_ok", &refs_wrong, br#"{"received":600}"#.to_vec())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    // Forged `received` differing from signed value refused (403 bad_signature).
    assert_eq!(
        send_progress("nup_prog_ok", &refs1, br#"{"received":1024}"#.to_vec())
            .await
            .status(),
        StatusCode::FORBIDDEN
    );

    // Stale timestamp returns 403 typed ClockSkew JSON.
    let stale = prog_headers(
        &id_a,
        node_a.as_str(),
        "nup_prog_ok",
        now() - identity::UPGRADE_FETCH_MAX_SKEW_MS - 10_000,
        700,
    );
    let refs_stale: Vec<(&str, &str)> = stale.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let r_stale = send_progress("nup_prog_ok", &refs_stale, br#"{"received":700}"#.to_vec()).await;
    assert_eq!(r_stale.status(), StatusCode::FORBIDDEN);
    let skew_refusal: identity::UpgradeHttpRefusal = serde_json::from_slice(
        &axum::body::to_bytes(r_stale.into_body(), 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let identity::UpgradeHttpRefusal::ClockSkew { hub_ms } = skew_refusal;
    assert!(hub_ms > 0);

    // Non-staging operation owned by this Node returns 409 Conflict (consistent with GET); seeded
    // after nup_prog_ok assertions so seed_upgrade_with_path does not abandon nup_prog_ok beforehand.
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_prog_done",
        node_a.as_str(),
        "staged",
        &payload,
    );
    let non_staging = prog_headers(&id_a, node_a.as_str(), "nup_prog_done", now(), 100);
    let refs_done: Vec<(&str, &str)> = non_staging.iter().map(|(k, v)| (*k, v.as_str())).collect();
    assert_eq!(
        send_progress("nup_prog_done", &refs_done, br#"{"received":100}"#.to_vec())
            .await
            .status(),
        StatusCode::CONFLICT
    );

    // Exhausting POST /progress limiter (burst 5 -> 429 with Retry-After) must NOT throttle
    // GET /node/upgrades/{op}.
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_rl_sep",
        node_a.as_str(),
        "staging",
        &payload,
    );
    transfers.begin("nup_rl_sep", payload.len() as u64);
    let mut saw_429 = false;
    for step in 1..=8u64 {
        let ph = prog_headers(&id_a, node_a.as_str(), "nup_rl_sep", now(), step * 10);
        let refs_ph: Vec<(&str, &str)> = ph.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = serde_json::to_vec(&json!({ "received": step * 10 })).unwrap();
        let resp = send_progress("nup_rl_sep", &refs_ph, body).await;
        let st = resp.status();
        if st == StatusCode::TOO_MANY_REQUESTS {
            let ra = resp
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .expect("429 response must include integer Retry-After header");
            assert!(
                (1..=identity::UPGRADE_HTTP_RATE_LIMIT_PER.as_secs()).contains(&ra),
                "unexpected Retry-After seconds: {ra}"
            );
            saw_429 = true;
            break;
        }
        assert_eq!(st, StatusCode::NO_CONTENT);
    }
    assert!(saw_429, "progress bucket must enforce rate limit");
    let get_hdrs = signed_headers(&h.svc.hub_id, node_a.as_str(), "nup_rl_sep", now(), &id_a);
    let get_refs: Vec<(&str, &str)> = get_hdrs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let get_resp = send_router(&app, local, "/node/upgrades/nup_rl_sep", &get_refs).await;
    assert_eq!(get_resp.status(), StatusCode::OK);

    // Malformed / unknown field / oversized / out_of_range payloads return 400 on a fresh op.
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_bad_prog",
        node_a.as_str(),
        "staging",
        &payload,
    );
    transfers.begin("nup_bad_prog", payload.len() as u64);
    let bad_hdrs = prog_headers(&id_a, node_a.as_str(), "nup_bad_prog", now(), 999_999);
    let bad_refs: Vec<(&str, &str)> = bad_hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    assert_eq!(
        send_progress("nup_bad_prog", &bad_refs, b"{bad".to_vec())
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send_progress("nup_bad_prog", &bad_refs, vec![b'a'; 300])
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send_progress(
            "nup_bad_prog",
            &bad_refs,
            br#"{"received":1,"extra":2}"#.to_vec()
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send_progress(
            "nup_bad_prog",
            &bad_refs,
            br#"{"received":999999}"#.to_vec()
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // Owner Cookie credentials refused (403), and inactive TransferBoard (staging ended on board
    // while DB check catches up) returns 409 on a dedicated op so nup_bad_prog stays under burst 5.
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_prog_inactive",
        node_a.as_str(),
        "staging",
        &payload,
    );
    transfers.begin("nup_prog_inactive", payload.len() as u64);
    let fin_hdrs = prog_headers(&id_a, node_a.as_str(), "nup_prog_inactive", now(), 128);
    let fin_refs: Vec<(&str, &str)> = fin_hdrs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut with_cookie = fin_refs.clone();
    with_cookie.push(("cookie", "steve_session=fake"));
    assert_eq!(
        send_progress(
            "nup_prog_inactive",
            &with_cookie,
            br#"{"received":128}"#.to_vec()
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    transfers.finish_staging("nup_prog_inactive");
    assert_eq!(
        send_progress(
            "nup_prog_inactive",
            &fin_refs,
            br#"{"received":128}"#.to_vec()
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
}

#[tokio::test]
async fn owner_cancel_and_rate_limit_endpoints_enforce_ownership_and_bounds() {
    let h = Hub::start().await;
    let (id_a, node_a) = h.paired("u1").await;
    let payload = b"archive-bytes-for-cancel-and-rate-limit";
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_http_cancel",
        node_a.as_str(),
        "staging",
        payload,
    );
    h.svc
        .fleet
        .upgrade_transfers()
        .begin("nup_http_cancel", payload.len() as u64);

    let up = Upgrades::with(
        h.store.clone(),
        h.fleet.data_dir().to_path_buf(),
        Arc::new(LiveFleet {
            fleet: h.fleet.clone(),
        }),
        Timing::from_vars(|_| None),
        None,
        None,
    );
    h.svc.upgrades.set(up).ok().unwrap();

    let call_api = |user: &str, method: &str, uri: &str, body: Option<Value>| {
        let app = api_router(h.svc.clone());
        let user = user.to_string();
        let method = method.to_string();
        let uri = uri.to_string();
        async move {
            let mut builder = Request::builder().method(method.as_str()).uri(&uri);
            let bytes = match body {
                Some(v) => {
                    builder = builder.header("content-type", "application/json");
                    serde_json::to_vec(&v).unwrap()
                }
                None => Vec::new(),
            };
            let mut req = builder.body(Body::from(bytes)).unwrap();
            req.extensions_mut().insert(steve_modules::Caller {
                ws: "default".into(),
                me: user,
            });
            app.oneshot(req).await.unwrap()
        }
    };

    // 1. Non-owner is rejected with 403 for both cancel and rate-limit, leaving state intact.
    assert_eq!(
        call_api(
            "non_owner",
            "POST",
            &format!("/nodes/{}/upgrade/cancel", node_a.as_str()),
            None,
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.store
            .read(|c| store_nodes::upgrade_get(c, "nup_http_cancel"))
            .unwrap()
            .unwrap()
            .phase,
        "staging"
    );
    assert_eq!(
        call_api(
            "non_owner",
            "PUT",
            &format!("/nodes/{}/upgrade/rate-limit", node_a.as_str()),
            Some(json!({ "bytes_per_sec": 262_144 })),
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        h.store
            .read(|c| store_nodes::upgrade_rate_limit(c, node_a.as_str()))
            .unwrap(),
        None
    );

    // 2. Owner rate-limit validation, persistence, GET /api/nodes exposure, and clear to unlimited.
    for invalid in [
        0,
        -5,
        NODE_UPGRADE_RATE_LIMIT_MIN_BPS - 1,
        NODE_UPGRADE_RATE_LIMIT_MAX_BPS + 1,
    ] {
        assert_eq!(
            call_api(
                "u1",
                "PUT",
                &format!("/nodes/{}/upgrade/rate-limit", node_a.as_str()),
                Some(json!({ "bytes_per_sec": invalid })),
            )
            .await
            .status(),
            StatusCode::BAD_REQUEST,
            "invalid rate {invalid} must be rejected"
        );
    }
    assert_eq!(
        call_api(
            "u1",
            "PUT",
            "/nodes/local/upgrade/rate-limit",
            Some(json!({ "bytes_per_sec": 262_144 })),
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let ok_set = call_api(
        "u1",
        "PUT",
        &format!("/nodes/{}/upgrade/rate-limit", node_a.as_str()),
        Some(json!({ "bytes_per_sec": 262_144 })),
    )
    .await;
    assert_eq!(ok_set.status(), StatusCode::OK);
    let list_res = call_api("u1", "GET", "/nodes", None).await;
    assert_eq!(list_res.status(), StatusCode::OK);
    let list_json: Value = serde_json::from_slice(
        &axum::body::to_bytes(list_res.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let listed_node = list_json["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == node_a.as_str())
        .unwrap();
    assert_eq!(listed_node["upgrade"]["rate_limit_bps"], 262_144);

    let cleared = call_api(
        "u1",
        "PUT",
        &format!("/nodes/{}/upgrade/rate-limit", node_a.as_str()),
        Some(json!({ "bytes_per_sec": null })),
    )
    .await;
    assert_eq!(cleared.status(), StatusCode::OK);
    assert_eq!(
        h.store
            .read(|c| store_nodes::upgrade_rate_limit(c, node_a.as_str()))
            .unwrap(),
        None
    );

    // 3. Cancel active `staging` upgrade: returns 202, marks `abandoned`, terminates archive route & link chunk reads.
    assert_eq!(
        call_api("u1", "POST", "/nodes/local/upgrade/cancel", None)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let cancel_res = call_api(
        "u1",
        "POST",
        &format!("/nodes/{}/upgrade/cancel", node_a.as_str()),
        None,
    )
    .await;
    assert_eq!(cancel_res.status(), StatusCode::ACCEPTED);
    let cancel_body: Value = serde_json::from_slice(
        &axum::body::to_bytes(cancel_res.into_body(), 4096)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cancel_body["operation"], "nup_http_cancel");
    assert_eq!(
        h.store
            .read(|c| store_nodes::upgrade_get(c, "nup_http_cancel"))
            .unwrap()
            .unwrap()
            .phase,
        "abandoned"
    );
    assert!(!h.svc.fleet.upgrade_transfers().is_active("nup_http_cancel"));

    let node_app = node_router(h.svc.clone());
    let local: SocketAddr = "127.0.0.1:41000".parse().unwrap();
    let sig = signed_headers(
        &h.svc.hub_id,
        node_a.as_str(),
        "nup_http_cancel",
        now(),
        &id_a,
    );
    let hdrs: Vec<(&str, &str)> = sig.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    assert_eq!(
        send_router(&node_app, local, "/node/upgrades/nup_http_cancel", &hdrs)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let op_id = steve_node_api::OperationId::new("nup_http_cancel").unwrap();
    let art_id =
        steve_node_api::ArtifactId::new(format!("{ARTIFACT_PREFIX}nup_http_cancel")).unwrap();
    assert_eq!(
        steve_hub::nodes::upgrade::read_chunk(
            &h.store,
            h.fleet.data_dir(),
            &node_a,
            &op_id,
            &art_id,
            0,
            64,
            Some(h.svc.fleet.upgrade_transfers().as_ref()),
        )
        .unwrap_err()
        .code,
        steve_node_api::Code::Forbidden
    );
    assert_eq!(
        call_api(
            "u1",
            "POST",
            &format!("/nodes/{}/upgrade/cancel", node_a.as_str()),
            None,
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let _ = UPGRADE_DONE;
}

#[tokio::test]
async fn serve_archive_enforces_per_node_rate_limit_deterministically_and_stops_on_cancel() {
    let h = Hub::start().await;
    let (id_a, node_a) = h.paired("u1").await;
    let payload = vec![0x5au8; 512 * 1024];
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_paced",
        node_a.as_str(),
        "staging",
        &payload,
    );
    h.store
        .write(|tx| store_nodes::set_upgrade_rate_limit(tx, node_a.as_str(), Some(128 * 1024)))
        .unwrap();
    h.svc
        .fleet
        .upgrade_transfers()
        .begin("nup_paced", payload.len() as u64);

    let app = node_router(h.svc.clone());
    let local: SocketAddr = "127.0.0.1:41000".parse().unwrap();

    tokio::time::pause();
    let sig = signed_headers(&h.svc.hub_id, node_a.as_str(), "nup_paced", now(), &id_a);
    let hdrs: Vec<(&str, &str)> = sig.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let t0 = tokio::time::Instant::now();
    let resp = send_router(&app, local, "/node/upgrades/nup_paced", &hdrs).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let mut received = Vec::with_capacity(payload.len());
    let mut stream = resp.into_body().into_data_stream();
    while let Some(chunk) = stream.next().await {
        received.extend_from_slice(&chunk.unwrap());
    }
    let elapsed_paced = t0.elapsed();
    assert_eq!(received.len(), payload.len());
    assert_eq!(received, payload);
    // 512 KiB at 128 KiB/s = 4.000 s (check within +-5%).
    assert!(
        elapsed_paced >= Duration::from_millis(3_800)
            && elapsed_paced <= Duration::from_millis(4_200),
        "paced download duration {elapsed_paced:?} outside +-5% tolerance around 4s"
    );

    // Unlimited node completes the same 512 KiB stream with negligible mocked delay.
    h.store
        .write(|tx| store_nodes::set_upgrade_rate_limit(tx, node_a.as_str(), None))
        .unwrap();
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_unlim",
        node_a.as_str(),
        "staging",
        &payload,
    );
    h.svc
        .fleet
        .upgrade_transfers()
        .begin("nup_unlim", payload.len() as u64);
    let sig_unlim = signed_headers(&h.svc.hub_id, node_a.as_str(), "nup_unlim", now(), &id_a);
    let hdrs_unlim: Vec<(&str, &str)> = sig_unlim
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let t1 = tokio::time::Instant::now();
    let resp_unlim = send_router(&app, local, "/node/upgrades/nup_unlim", &hdrs_unlim).await;
    assert_eq!(resp_unlim.status(), StatusCode::OK);
    let mut stream_unlim = resp_unlim.into_body().into_data_stream();
    let mut unlim_len = 0usize;
    while let Some(chunk) = stream_unlim.next().await {
        unlim_len += chunk.unwrap().len();
    }
    let elapsed_unlim = t1.elapsed();
    assert_eq!(unlim_len, payload.len());
    assert!(
        elapsed_unlim < Duration::from_millis(50),
        "unlimited download should not be paced: {elapsed_unlim:?}"
    );

    // Cancelling a paced stream mid-transfer aborts the body promptly without finishing the transfer.
    h.store
        .write(|tx| store_nodes::set_upgrade_rate_limit(tx, node_a.as_str(), Some(64 * 1024)))
        .unwrap();
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_cancel_paced",
        node_a.as_str(),
        "staging",
        &payload,
    );
    h.svc
        .fleet
        .upgrade_transfers()
        .begin("nup_cancel_paced", payload.len() as u64);
    let sig_c = signed_headers(
        &h.svc.hub_id,
        node_a.as_str(),
        "nup_cancel_paced",
        now(),
        &id_a,
    );
    let hdrs_c: Vec<(&str, &str)> = sig_c
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let resp_c = send_router(&app, local, "/node/upgrades/nup_cancel_paced", &hdrs_c).await;
    assert_eq!(resp_c.status(), StatusCode::OK);
    let mut stream_c = resp_c.into_body().into_data_stream();
    let first_chunk = stream_c.next().await.unwrap().unwrap();
    assert!(!first_chunk.is_empty());
    assert!(first_chunk.len() < payload.len());
    h.svc
        .fleet
        .upgrade_transfers()
        .finish_staging("nup_cancel_paced");
    let after_cancel = stream_c.next().await;
    assert!(
        matches!(after_cancel, Some(Err(_)) | None),
        "cancelled paced stream must terminate promptly: {after_cancel:?}"
    );
    tokio::time::resume();
}

#[tokio::test]
async fn unauthenticated_floods_and_bad_signatures_never_throttle_verified_nodes() {
    let h = Hub::start().await;
    let (id_a, node_a) = h.paired("u1").await;
    let (id_b, node_b) = h.paired("u1").await;
    let payload = b"archive-bytes-for-rate-limit";
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_a",
        node_a.as_str(),
        "staging",
        payload,
    );
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_b",
        node_b.as_str(),
        "staging",
        payload,
    );
    h.fleet
        .upgrade_transfers()
        .begin("nup_a", payload.len() as u64);
    h.fleet
        .upgrade_transfers()
        .begin("nup_b", payload.len() as u64);

    let send_progress_req = |app: &axum::Router,
                             peer: SocketAddr,
                             op: &str,
                             extra: &[(&str, &str)],
                             body_bytes: Vec<u8>| {
        let app = app.clone();
        let uri = format!("/node/upgrades/{op}/progress");
        let mut builder = Request::builder()
            .method("POST")
            .uri(&uri)
            .header("content-type", "application/json");
        for (k, v) in extra {
            builder = builder.header(*k, *v);
        }
        let mut req = builder.body(Body::from(body_bytes)).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        async move { app.oneshot(req).await.unwrap() }
    };
    let prog_headers =
        |hub_id: &str, signer: &Identity, node_id: &str, op: &str, at: i64, rec: u64| {
            let msg = identity::upgrade_progress_message(hub_id, node_id, op, at, rec);
            let sig = signer.sign(&msg);
            [
                (identity::UPGRADE_FETCH_NODE_HEADER, node_id.to_string()),
                (identity::UPGRADE_FETCH_AT_HEADER, at.to_string()),
                (identity::UPGRADE_FETCH_SIG_HEADER, hex::encode(sig)),
            ]
        };

    // Case 1: Unverified GET floods against an active operation (missing headers, wrong signature,
    // clock skew) never touch a verified Node's archive download quota.
    let clock = Arc::new(steve_runtime::FakeClock::new(0));
    let svc =
        NodeService::with_upgrade_clock(h.store.clone(), h.fleet.clone(), None, clock.clone())
            .unwrap();
    let app = node_router(svc.clone());
    let shared_peer: SocketAddr = "127.0.0.1:41000".parse().unwrap();

    for _ in 0..15 {
        let res = send_router(&app, shared_peer, "/node/upgrades/nup_a", &[]).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
    for _ in 0..15 {
        let bad_key = signed_headers(&svc.hub_id, node_a.as_str(), "nup_a", now(), &id_b);
        let hdrs: Vec<(&str, &str)> = bad_key
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let res = send_router(&app, shared_peer, "/node/upgrades/nup_a", &hdrs).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
    for _ in 0..15 {
        let skewed_at = now() - (identity::UPGRADE_FETCH_MAX_SKEW_MS + 60_000);
        let skewed = signed_headers(&svc.hub_id, node_a.as_str(), "nup_a", skewed_at, &id_a);
        let hdrs: Vec<(&str, &str)> = skewed
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let res = send_router(&app, shared_peer, "/node/upgrades/nup_a", &hdrs).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    let signed_a = signed_headers(&svc.hub_id, node_a.as_str(), "nup_a", now(), &id_a);
    let hdrs_a: Vec<(&str, &str)> = signed_a
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    for i in 0..identity::UPGRADE_HTTP_RATE_LIMIT_BURST {
        let res = send_router(&app, shared_peer, "/node/upgrades/nup_a", &hdrs_a).await;
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "full verified archive burst must stay intact after unverified attempts (attempt {i})"
        );
    }
    let throttled = send_router(&app, shared_peer, "/node/upgrades/nup_a", &hdrs_a).await;
    assert_eq!(throttled.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(throttled.headers().get(RETRY_AFTER).unwrap(), "10");

    let signed_b = signed_headers(&svc.hub_id, node_b.as_str(), "nup_b", now(), &id_b);
    let hdrs_b: Vec<(&str, &str)> = signed_b
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let ok_b = send_router(&app, shared_peer, "/node/upgrades/nup_b", &hdrs_b).await;
    assert_eq!(ok_b.status(), StatusCode::OK);

    clock.advance(identity::UPGRADE_HTTP_RATE_LIMIT_PER.as_millis() as i64 - 1);
    let still_throttled = send_router(&app, shared_peer, "/node/upgrades/nup_a", &hdrs_a).await;
    assert_eq!(still_throttled.status(), StatusCode::TOO_MANY_REQUESTS);
    clock.advance(1);
    let refilled = send_router(&app, shared_peer, "/node/upgrades/nup_a", &hdrs_a).await;
    assert_eq!(refilled.status(), StatusCode::OK);

    // Case 2: Unauthenticated / malformed / forged POST /progress floods against an active operation
    // must not drain a Node's verified progress-reporting quota.
    let prog_clock = Arc::new(steve_runtime::FakeClock::new(0));
    let prog_svc =
        NodeService::with_upgrade_clock(h.store.clone(), h.fleet.clone(), None, prog_clock.clone())
            .unwrap();
    let prog_app = node_router(prog_svc.clone());
    prog_svc
        .fleet
        .upgrade_transfers()
        .begin("nup_a", payload.len() as u64);

    for _ in 0..15 {
        let res = send_progress_req(
            &prog_app,
            shared_peer,
            "nup_a",
            &[],
            br#"{"received":4}"#.to_vec(),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
    for _ in 0..15 {
        let ph = prog_headers(&prog_svc.hub_id, &id_a, node_a.as_str(), "nup_a", now(), 4);
        let refs: Vec<(&str, &str)> = ph.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let res = send_progress_req(&prog_app, shared_peer, "nup_a", &refs, b"{bad".to_vec()).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }
    for _ in 0..15 {
        let wrong_ph = prog_headers(&prog_svc.hub_id, &id_b, node_a.as_str(), "nup_a", now(), 4);
        let refs: Vec<(&str, &str)> = wrong_ph.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let res = send_progress_req(
            &prog_app,
            shared_peer,
            "nup_a",
            &refs,
            br#"{"received":4}"#.to_vec(),
        )
        .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    for i in 1..=identity::UPGRADE_HTTP_RATE_LIMIT_BURST {
        let rec = i as u64 * 4;
        let ph = prog_headers(
            &prog_svc.hub_id,
            &id_a,
            node_a.as_str(),
            "nup_a",
            now(),
            rec,
        );
        let refs: Vec<(&str, &str)> = ph.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = serde_json::to_vec(&json!({ "received": rec })).unwrap();
        let res = send_progress_req(&prog_app, shared_peer, "nup_a", &refs, body).await;
        assert_eq!(
            res.status(),
            StatusCode::NO_CONTENT,
            "full verified progress burst must stay intact after unverified attempts (attempt {i})"
        );
    }
    let extra_ph = prog_headers(&prog_svc.hub_id, &id_a, node_a.as_str(), "nup_a", now(), 24);
    let extra_refs: Vec<(&str, &str)> = extra_ph.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let prog_429 = send_progress_req(
        &prog_app,
        shared_peer,
        "nup_a",
        &extra_refs,
        br#"{"received":24}"#.to_vec(),
    )
    .await;
    assert_eq!(prog_429.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(prog_429.headers().get(RETRY_AFTER).unwrap(), "10");

    // GET /node/upgrades/nup_a remains unaffected while POST /progress is depleted.
    let get_prog_a = signed_headers(&prog_svc.hub_id, node_a.as_str(), "nup_a", now(), &id_a);
    let get_prog_refs: Vec<(&str, &str)> = get_prog_a
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        send_router(
            &prog_app,
            shared_peer,
            "/node/upgrades/nup_a",
            &get_prog_refs
        )
        .await
        .status(),
        StatusCode::OK
    );

    // Case 3: Heavy unauthenticated floods from the SAME loopback peer IP (`127.0.0.1`, modeling
    // a shared local reverse proxy / tailcat / colocated listener) across random operations,
    // headerless requests, and forged signatures never trigger 429 on any legitimate Node.
    let flood_clock = Arc::new(steve_runtime::FakeClock::new(0));
    let flood_svc = NodeService::with_upgrade_clock(
        h.store.clone(),
        h.fleet.clone(),
        None,
        flood_clock.clone(),
    )
    .unwrap();
    let flood_app = node_router(flood_svc.clone());
    flood_svc
        .fleet
        .upgrade_transfers()
        .begin("nup_a", payload.len() as u64);
    flood_svc
        .fleet
        .upgrade_transfers()
        .begin("nup_b", payload.len() as u64);

    for i in 0..300 {
        let random_op = format!("nup_flood_{i}");
        let res_get = send_router(
            &flood_app,
            shared_peer,
            &format!("/node/upgrades/{random_op}"),
            &[],
        )
        .await;
        assert_eq!(res_get.status(), StatusCode::CONFLICT);

        let res_prog = send_progress_req(
            &flood_app,
            shared_peer,
            &random_op,
            &[],
            br#"{"received":1}"#.to_vec(),
        )
        .await;
        assert_eq!(res_prog.status(), StatusCode::CONFLICT);
    }
    for _ in 0..100 {
        assert_eq!(
            send_router(&flood_app, shared_peer, "/node/upgrades/nup_a", &[])
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send_progress_req(
                &flood_app,
                shared_peer,
                "nup_a",
                &[],
                br#"{"received":1}"#.to_vec(),
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        let bad_sig = signed_headers(&flood_svc.hub_id, node_a.as_str(), "nup_a", now(), &id_b);
        let bad_refs: Vec<(&str, &str)> = bad_sig
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            send_router(&flood_app, shared_peer, "/node/upgrades/nup_a", &bad_refs)
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    // At t = 0 on the exact same `127.0.0.1` peer, both verified Nodes retain 100% of their burst.
    let signed_flood_a = signed_headers(&flood_svc.hub_id, node_a.as_str(), "nup_a", now(), &id_a);
    let hdrs_flood_a: Vec<(&str, &str)> = signed_flood_a
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    for i in 0..identity::UPGRADE_HTTP_RATE_LIMIT_BURST {
        let res = send_router(
            &flood_app,
            shared_peer,
            "/node/upgrades/nup_a",
            &hdrs_flood_a,
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "node_a full verified archive burst on same peer IP must remain untouched (attempt {i})"
        );
    }
    assert_eq!(
        send_router(
            &flood_app,
            shared_peer,
            "/node/upgrades/nup_a",
            &hdrs_flood_a
        )
        .await
        .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    for i in 1..=identity::UPGRADE_HTTP_RATE_LIMIT_BURST {
        let rec = i as u64 * 4;
        let ph = prog_headers(
            &flood_svc.hub_id,
            &id_a,
            node_a.as_str(),
            "nup_a",
            now(),
            rec,
        );
        let refs: Vec<(&str, &str)> = ph.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let body = serde_json::to_vec(&json!({ "received": rec })).unwrap();
        let res = send_progress_req(&flood_app, shared_peer, "nup_a", &refs, body).await;
        assert_eq!(
            res.status(),
            StatusCode::NO_CONTENT,
            "node_a full verified progress burst on same peer IP must remain untouched (attempt {i})"
        );
    }
    let signed_flood_b = signed_headers(&flood_svc.hub_id, node_b.as_str(), "nup_b", now(), &id_b);
    let hdrs_flood_b: Vec<(&str, &str)> = signed_flood_b
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    for i in 0..identity::UPGRADE_HTTP_RATE_LIMIT_BURST {
        assert_eq!(
            send_router(
                &flood_app,
                shared_peer,
                "/node/upgrades/nup_b",
                &hdrs_flood_b
            )
            .await
            .status(),
            StatusCode::OK,
            "node_b verified archive burst on same peer IP must remain untouched (attempt {i})"
        );
    }

    // Case 4: Pre-verification inactive-operation 409 response matches verified non-staging 409
    // identically across status, content-type, and JSON body for both endpoints.
    seed_upgrade(
        &h.store,
        h.fleet.data_dir(),
        "nup_staged_done",
        node_a.as_str(),
        "staged",
        payload,
    );
    let unknown_get = send_router(
        &flood_app,
        shared_peer,
        "/node/upgrades/nup_unknown_op",
        &[],
    )
    .await;
    let unknown_prog = send_progress_req(
        &flood_app,
        shared_peer,
        "nup_unknown_op",
        &[],
        br#"{"received":4}"#.to_vec(),
    )
    .await;

    let staged_get_hdrs = signed_headers(
        &flood_svc.hub_id,
        node_a.as_str(),
        "nup_staged_done",
        now(),
        &id_a,
    );
    let staged_get_refs: Vec<(&str, &str)> = staged_get_hdrs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let staged_prog_hdrs = prog_headers(
        &flood_svc.hub_id,
        &id_a,
        node_a.as_str(),
        "nup_staged_done",
        now(),
        4,
    );
    let staged_prog_refs: Vec<(&str, &str)> = staged_prog_hdrs
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();

    let inactive_staged_get = send_router(
        &flood_app,
        shared_peer,
        "/node/upgrades/nup_staged_done",
        &staged_get_refs,
    )
    .await;
    let inactive_staged_prog = send_progress_req(
        &flood_app,
        shared_peer,
        "nup_staged_done",
        &staged_prog_refs,
        br#"{"received":4}"#.to_vec(),
    )
    .await;

    flood_svc
        .fleet
        .upgrade_transfers()
        .begin("nup_staged_done", payload.len() as u64);
    let db_staged_get = send_router(
        &flood_app,
        shared_peer,
        "/node/upgrades/nup_staged_done",
        &staged_get_refs,
    )
    .await;
    let db_staged_prog = send_progress_req(
        &flood_app,
        shared_peer,
        "nup_staged_done",
        &staged_prog_refs,
        br#"{"received":4}"#.to_vec(),
    )
    .await;
    flood_svc
        .fleet
        .upgrade_transfers()
        .finish_staging("nup_staged_done");

    let mut expected_ct: Option<axum::http::HeaderValue> = None;
    let mut expected_body: Option<axum::body::Bytes> = None;
    for resp in [
        unknown_get,
        unknown_prog,
        inactive_staged_get,
        inactive_staged_prog,
        db_staged_get,
        db_staged_prog,
    ] {
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let ct = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .cloned()
            .expect("409 response includes content-type");
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({ "error": "upgrade is no longer staging" })
        );
        if let Some(ref prev_ct) = expected_ct {
            assert_eq!(&ct, prev_ct);
        } else {
            expected_ct = Some(ct);
        }
        if let Some(ref prev_body) = expected_body {
            assert_eq!(&body, prev_body);
        } else {
            expected_body = Some(body);
        }
    }
}
