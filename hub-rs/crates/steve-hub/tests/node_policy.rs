//! Integration & security tests for Hub-initiated, host-confirmed remote Node policy management.

mod node_harness;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use node_harness::{Hub, dial};
use serde_json::{Value, json};
use steve_acp::AcpConfig;
use steve_node::{LocalNode, NodeConfig, PolicyCeiling, Root};
use steve_node_api::testkit::RecordingSink;
use steve_node_api::*;
use steve_node_cli::dial::spawn_policy_forwarder;
use steve_node_cli::policy_ipc::PolicySocket;
use steve_node_wire::{Handler, NodeServer};
use steve_runtime::testkit::eventually_sync;
use steve_store::{BusEvent, FnPublisher, Store};

struct RemoteNodeFixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    node: LocalNode,
    _socket: PolicySocket,
}

impl RemoteNodeFixture {
    fn open(root_work: &Path, node_id: &NodeId) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("n");
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../steve-acp/tests/fake-acp.js");
        let adapter = dir.path().join("adapter.sh");
        let log = dir.path().join("acp.log");
        std::fs::write(
            &adapter,
            format!(
                "#!/bin/sh\nexport FAKE_ACP_LOG='{}'\nexec node '{}' \"$@\"\n",
                log.display(),
                fake.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::create_dir_all(root_work).unwrap();
        let node = LocalNode::open(NodeConfig {
            ceiling: PolicyCeiling::default(),
            node: node_id.clone(),
            home: home.clone(),
            acp: AcpConfig {
                declared: Default::default(),
                adapters: HashMap::from([("claude-code".to_string(), adapter)]),
                node: "node".into(),
                claude_executable: "claude".into(),
                claude_config_dir: None,
                steve_home: dir.path().join("steve"),
                codex_home: dir.path().join("codex"),
                user_home: dir.path().to_path_buf(),
                version: "test".into(),
            },
            roots: vec![Root {
                id: RootId::new("work").unwrap(),
                path: root_work.to_path_buf(),
                display: "~/work".into(),
                access: RootAccess::ReadWrite,
            }],
            capacity: Capacity {
                sessions: 4,
                jobs: 1,
                execs: 4,
            },
            storage: Default::default(),
        })
        .unwrap();
        node.connect(Arc::new(RecordingSink::default()), None);
        node.enable_policy_control(home.clone(), 4, None);
        let socket = PolicySocket::start(&home, node.clone()).unwrap();
        Self {
            _dir: dir,
            home,
            node,
            _socket: socket,
        }
    }
}

async fn get_json(hub: &Hub, user: &str, path: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .get(format!("{}{path}", hub.url()))
        .header("x-test-user", user)
        .send()
        .await
        .unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

async fn delete_json(hub: &Hub, user: &str, path: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .delete(format!("{}{path}", hub.url()))
        .header("x-test-user", user)
        .send()
        .await
        .unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

async fn watched_hub() -> (Hub, Arc<Mutex<Vec<BusEvent>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let keep = events.clone();
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(
        dir.path().join("steve.sqlite3"),
        FnPublisher(move |e| keep.lock().unwrap().push(e)),
    )
    .unwrap();
    store.ensure_workspace().unwrap();
    (Hub::on(dir, store, None).await, events)
}

fn node_event_count(events: &Mutex<Vec<BusEvent>>, node_id: &str) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| {
            matches!(
                e,
                BusEvent::Domain(steve_types::DomainEvent::Devices(
                    steve_types::DevicesEvent::Node { id, user }
                )) if id.as_str() == node_id && user.as_str() == "u1"
            )
        })
        .count()
}

fn find_node<'a>(list: &'a Value, node_id: &str) -> &'a Value {
    list["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == node_id)
        .expect("node in list")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_owner_can_manage_requests_and_offline_or_forged_wire_rpcs_are_rejected() {
    let h = Hub::start().await;
    let (identity, node_id) = h.paired("u1").await;

    // Non-owner cannot submit proposals (404), and owner gets 409 when Node is offline.
    let (s, _) = h
        .post(
            "u2",
            &format!("/api/nodes/{node_id}/policy-requests"),
            json!({ "change": { "key": "exec", "value": true } }),
        )
        .await;
    assert_eq!(s, 404);

    let (s, err) = h
        .post(
            "u1",
            &format!("/api/nodes/{node_id}/policy-requests"),
            json!({ "change": { "key": "exec", "value": true } }),
        )
        .await;
    assert_eq!(s, 409, "{err}");

    let fix = RemoteNodeFixture::open(&h.dir.path().join("w1"), &node_id);
    let _linked = dial(&h, &identity, &node_id, Arc::new(fix.node.clone()), 1)
        .await
        .unwrap();
    eventually_sync("attached", || {
        h.fleet.remote(&node_id).generation().is_some()
    })
    .await;

    // Non-owner still receives 404 even when the Node is live.
    let (s, _) = h
        .post(
            "u2",
            &format!("/api/nodes/{node_id}/policy-requests"),
            json!({ "change": { "key": "exec", "value": true } }),
        )
        .await;
    assert_eq!(s, 404);

    // Forged wire methods that try to approve or directly mutate policy must never exist/succeed.
    assert!(steve_node_wire::methods::spec("node.policy_approve").is_none());
    assert!(steve_node_wire::methods::spec("node.policy_set").is_none());
    let srv = NodeServer::new(Arc::new(fix.node.clone()));
    for forged in [
        "node.policy_approve",
        "node.policy_set",
        "node.policy_reject",
    ] {
        let res = srv
            .handle(forged, json!({ "exec": true }))
            .await
            .unwrap_err();
        assert_eq!(res.code, Code::Unsupported, "{forged}: {res:?}");
    }
    assert!(!fix.home.join(NODE_POLICY_FILE).exists());
    assert!(!fix.node.policy_state().policy.exec);

    fix.node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_request_local_socket_approve_hot_reloads_and_pushes_to_hub_without_restart() {
    let (h, events) = watched_hub().await;
    let refreshes = Arc::new(AtomicUsize::new(0));
    let refreshes_cb = refreshes.clone();
    let (identity, node_id) = h.paired("u1").await;
    let node_id_cb = node_id.clone();
    let _ = h.svc.policy_refresh.set(Arc::new(move |id: &str| {
        if id == node_id_cb.as_str() {
            refreshes_cb.fetch_add(1, Ordering::SeqCst);
        }
    }));

    let fix = RemoteNodeFixture::open(&h.dir.path().join("w2"), &node_id);
    let linked = dial(&h, &identity, &node_id, Arc::new(fix.node.clone()), 1)
        .await
        .unwrap();
    let _forwarder = spawn_policy_forwarder(fix.node.clone(), linked.link.clone());

    steve_runtime::testkit::eventually("initial host info persisted", || async {
        let (s, v) = get_json(&h, "u1", "/api/nodes").await;
        s == 200 && find_node(&v, node_id.as_str())["host"]["policy"].is_object()
    })
    .await;

    let initial_gen = h.svc.registry.current(node_id.as_str());
    assert!(initial_gen.is_some());

    // Step 1: Owner requests exec=on from Hub. exec must remain OFF until local confirmation.
    let (s, created) = h
        .post(
            "u1",
            &format!("/api/nodes/{node_id}/policy-requests"),
            json!({ "change": { "key": "exec", "value": true } }),
        )
        .await;
    assert_eq!(s, 200, "{created}");
    assert_eq!(created["policy"]["policy"]["exec"], false);
    let pending = created["policy"]["pending_requests"].as_array().unwrap();
    assert_eq!(pending.len(), 1);
    let req_id = pending[0]["request_id"].as_str().unwrap().to_string();
    assert!(!fix.home.join(NODE_POLICY_FILE).exists());

    let (s, nodes_before) = get_json(&h, "u1", "/api/nodes").await;
    assert_eq!(s, 200);
    let nb = find_node(&nodes_before, node_id.as_str());
    assert_eq!(nb["host"]["policy"]["policy"]["exec"], false);
    assert_eq!(
        nb["host"]["policy"]["pending_requests"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let refreshes_before = refreshes.load(Ordering::SeqCst);
    let events_before = node_event_count(&events, node_id.as_str());

    // Step 2: Approve locally via CLI against the live PolicySocket (no Node restart).
    let home_for_cli = fix.home.clone();
    let req_id_cli = req_id.clone();
    let exit_code = tokio::task::spawn_blocking(move || {
        steve_install::policy::run_command(
            &home_for_cli,
            vec!["approve".into(), req_id_cli, "--json".into()],
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(exit_code, 0);

    // Step 3: Node pushes "policy_changed" control frame -> Hub updates GET /api/nodes,
    // invalidates caches, and publishes DevicesEvent::Node without breaking the WebSocket link.
    steve_runtime::testkit::eventually(
        "Hub reflects approved policy via policy_changed push",
        || async {
            let (s, v) = get_json(&h, "u1", "/api/nodes").await;
            if s != 200 {
                return false;
            }
            let n = find_node(&v, node_id.as_str());
            n["host"]["policy"]["policy"]["exec"] == true
                && n["host"]["policy"]
                    .get("pending_requests")
                    .and_then(|p| p.as_array())
                    .is_none_or(|a| a.is_empty())
        },
    )
    .await;

    assert_eq!(
        h.svc.registry.current(node_id.as_str()),
        initial_gen,
        "WebSocket link generation must stay unchanged (zero Node restart)"
    );
    assert!(refreshes.load(Ordering::SeqCst) > refreshes_before);
    assert!(node_event_count(&events, node_id.as_str()) > events_before);

    let caps = tokio::time::timeout(
        Duration::from_secs(5),
        h.fleet.remote(&node_id).probe(false),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(caps.capacity.execs > 0);

    // Step 4: Cancel flow also works end-to-end without touching policy.json.
    let (s, job_req) = h
        .post(
            "u1",
            &format!("/api/nodes/{node_id}/policy-requests"),
            json!({ "change": { "key": "jobs", "value": true } }),
        )
        .await;
    assert_eq!(s, 200, "{job_req}");
    let job_req_id = job_req["policy"]["pending_requests"][0]["request_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (s, cancelled) = delete_json(
        &h,
        "u1",
        &format!("/api/nodes/{node_id}/policy-requests/{job_req_id}"),
    )
    .await;
    assert_eq!(s, 200, "{cancelled}");
    assert!(
        cancelled["policy"]
            .get("pending_requests")
            .and_then(|p| p.as_array())
            .is_none_or(|a| a.is_empty())
    );
    assert_eq!(cancelled["policy"]["policy"]["jobs"], false);

    let on_disk: NodePolicyFile =
        serde_json::from_slice(&std::fs::read(fix.home.join(NODE_POLICY_FILE)).unwrap()).unwrap();
    assert!(on_disk.exec);
    assert!(!on_disk.jobs);

    fix.node.shutdown().await;
}

async fn post_host(
    hub: &Hub,
    user: &str,
    host: &str,
    path: &str,
    body: Value,
) -> (u16, Value, bool) {
    let r = reqwest::Client::new()
        .post(format!("{}{path}", hub.url()))
        .header("x-test-user", user)
        .header("host", host)
        .json(&body)
        .send()
        .await
        .unwrap();
    let s = r.status().as_u16();
    let no_store = r
        .headers()
        .get("cache-control")
        .is_some_and(|v| v == "no-store");
    (s, r.json().await.unwrap_or(Value::Null), no_store)
}

async fn delete_host(hub: &Hub, user: &str, host: &str, path: &str) -> (u16, Value) {
    let r = reqwest::Client::new()
        .delete(format!("{}{path}", hub.url()))
        .header("x-test-user", user)
        .header("host", host)
        .send()
        .await
        .unwrap();
    let s = r.status().as_u16();
    (s, r.json().await.unwrap_or(Value::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hub_passkey_enroll_relax_tighten_revoke_and_maintenance_log_end_to_end() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use webauthn_authenticator_rs::WebauthnAuthenticator;
    use webauthn_authenticator_rs::prelude::{CreationChallengeResponse, RequestChallengeResponse};
    use webauthn_authenticator_rs::softpasskey::SoftPasskey;
    use webauthn_rs::prelude::Url;

    const RP_HOST: &str = "steve.example.dev";
    const RP_ORIGIN: &str = "https://steve.example.dev";

    let (h, _events) = watched_hub().await;
    let (identity, node_id) = h.paired("u1").await;
    let fix = RemoteNodeFixture::open(&h.dir.path().join("w_pk"), &node_id);
    let linked = dial(&h, &identity, &node_id, Arc::new(fix.node.clone()), 1)
        .await
        .unwrap();
    let _forwarder = spawn_policy_forwarder(fix.node.clone(), linked.link.clone());

    steve_runtime::testkit::eventually("node attached for passkey e2e", || async {
        let (s, v) = get_json(&h, "u1", "/api/nodes").await;
        s == 200 && find_node(&v, node_id.as_str())["host"]["policy"]["passkey_supported"] == true
    })
    .await;

    // 1. Even before public_urls is configured, non-owner always gets 404 on every new endpoint.
    for (method, suffix) in [
        ("POST", "policy/tighten"),
        ("POST", "policy/relax/start"),
        ("POST", "policy/relax/finish"),
        ("POST", "policy/passkeys/register/start"),
        ("POST", "policy/passkeys/register/finish"),
        ("DELETE", "policy/passkeys/npk_missing"),
        ("GET", "maintenance-log"),
    ] {
        let url = format!("{}/api/nodes/{node_id}/{suffix}", h.url());
        let client = reqwest::Client::new();
        let req = match method {
            "GET" => client.get(url),
            "DELETE" => client.delete(url),
            _ => client.post(url).json(&json!({ "change": { "key": "exec", "value": true }, "label": "k", "challenge_id": "c", "credential": {}, "assertion": {} })),
        };
        let resp = req
            .header("x-test-user", "u2")
            .header("host", RP_HOST)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status().as_u16(),
            404,
            "{method} {suffix} for non-owner"
        );
    }

    // Without STEVE_PUBLIC_URLS (or non-HTTPS RP), owner gets 400 on passkey routes.
    let (s, _, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/passkeys/register/start"),
        json!({ "label": "MacBook" }),
    )
    .await;
    assert_eq!(s, 400);

    // Configure Hub public_urls for HTTPS WebAuthn RP.
    let _ = h.svc.public_urls.set(vec![RP_ORIGIN.into()]);

    // 2. Enroll passkey via Hub HTTP -> Wire -> Node.
    let mut key = SoftPasskey::new(true);
    let (s, reg_start, no_store) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/passkeys/register/start"),
        json!({ "label": "MacBook Touch ID" }),
    )
    .await;
    assert_eq!(s, 200, "{reg_start}");
    assert!(no_store);
    let ccr: CreationChallengeResponse =
        serde_json::from_value(reg_start["options"].clone()).unwrap();
    let cred = key
        .do_registration(Url::parse(RP_ORIGIN).unwrap(), ccr)
        .unwrap();

    let (s, reg_finish, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/passkeys/register/finish"),
        json!({ "challenge_id": reg_start["challenge_id"], "credential": cred }),
    )
    .await;
    assert_eq!(s, 200, "{reg_finish}");
    let pke_id = reg_finish["policy"]["pending_passkey_enrollments"][0]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(pke_id.starts_with("pke_"));
    assert!(
        reg_finish["policy"]
            .get("passkeys")
            .and_then(|p| p.as_array())
            .is_none_or(|a| a.is_empty())
    );

    // Before host approval, relaxation must be rejected with 403.
    let (s, _, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/relax/start"),
        json!({ "change": { "key": "exec", "value": true } }),
    )
    .await;
    assert_eq!(s, 403);

    // 3. Local host approves enrollment -> key becomes active on Node & pushed to Hub.
    let home_for_cli = fix.home.clone();
    let pke_for_cli = pke_id.clone();
    let code = tokio::task::spawn_blocking(move || {
        steve_install::policy::run_command(
            &home_for_cli,
            vec!["approve".into(), pke_for_cli, "--json".into()],
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(code, 0);

    steve_runtime::testkit::eventually("approved passkey visible in GET /api/nodes", || async {
        let (s, v) = get_json(&h, "u1", "/api/nodes").await;
        s == 200
            && find_node(&v, node_id.as_str())["host"]["policy"]["passkeys"]
                .as_array()
                .is_some_and(|arr| arr.len() == 1)
    })
    .await;
    let (s, v) = get_json(&h, "u1", "/api/nodes").await;
    assert_eq!(s, 200);
    let enrolled_key_id = find_node(&v, node_id.as_str())["host"]["policy"]["passkeys"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    // 4. Forged signature -> 403; consuming challenge -> replay -> 409.
    let (s, relax_forged, no_store) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/relax/start"),
        json!({ "change": { "key": "exec", "value": true } }),
    )
    .await;
    assert_eq!(s, 200, "{relax_forged}");
    assert!(no_store);
    let rcr: RequestChallengeResponse =
        serde_json::from_value(relax_forged["options"].clone()).unwrap();
    let mut forged = serde_json::to_value(
        key.do_authentication(Url::parse(RP_ORIGIN).unwrap(), rcr)
            .unwrap(),
    )
    .unwrap();
    let mut sig = URL_SAFE_NO_PAD
        .decode(forged["response"]["signature"].as_str().unwrap())
        .unwrap();
    sig[0] ^= 0xff;
    forged["response"]["signature"] = json!(URL_SAFE_NO_PAD.encode(sig));

    let (s, _, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/relax/finish"),
        json!({
            "challenge_id": relax_forged["challenge_id"],
            "change": { "key": "exec", "value": true },
            "assertion": forged
        }),
    )
    .await;
    assert_eq!(s, 403);

    // Replay same challenge -> 409.
    let (s, _, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/relax/finish"),
        json!({
            "challenge_id": relax_forged["challenge_id"],
            "change": { "key": "exec", "value": true },
            "assertion": forged
        }),
    )
    .await;
    assert_eq!(s, 409);

    // 5. Change/challenge mismatch -> 403.
    let (s, relax_mis, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/relax/start"),
        json!({ "change": { "key": "exec", "value": true } }),
    )
    .await;
    assert_eq!(s, 200);
    let rcr_mis: RequestChallengeResponse =
        serde_json::from_value(relax_mis["options"].clone()).unwrap();
    let assertion_mis = key
        .do_authentication(Url::parse(RP_ORIGIN).unwrap(), rcr_mis)
        .unwrap();
    let (s, _, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/relax/finish"),
        json!({
            "challenge_id": relax_mis["challenge_id"],
            "change": { "key": "jobs", "value": true },
            "assertion": assertion_mis
        }),
    )
    .await;
    assert_eq!(s, 403);

    // 6. Valid passkey relaxation succeeds -> 200, exec=true on disk & in Hub.
    let (s, relax_ok, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/relax/start"),
        json!({ "change": { "key": "exec", "value": true } }),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(relax_ok["summary"]["key"], "exec");
    assert_eq!(relax_ok["summary"]["from_value"], "off");
    assert_eq!(relax_ok["summary"]["to_value"], "on");
    let rcr_ok: RequestChallengeResponse =
        serde_json::from_value(relax_ok["options"].clone()).unwrap();
    let assertion_ok = key
        .do_authentication(Url::parse(RP_ORIGIN).unwrap(), rcr_ok)
        .unwrap();
    let (s, relaxed_resp, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/relax/finish"),
        json!({
            "challenge_id": relax_ok["challenge_id"],
            "change": { "key": "exec", "value": true },
            "assertion": assertion_ok
        }),
    )
    .await;
    assert_eq!(s, 200, "{relaxed_resp}");
    assert_eq!(relaxed_resp["policy"]["policy"]["exec"], true);

    // 7. Immediate tightening -> 200 (no passkey or host confirmation); widening via tighten -> 403.
    let (s, _, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/tighten"),
        json!({ "change": { "key": "jobs", "value": true } }),
    )
    .await;
    assert_eq!(s, 403);

    let (s, tightened, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/tighten"),
        json!({ "change": { "key": "exec", "value": false } }),
    )
    .await;
    assert_eq!(s, 200, "{tightened}");
    assert_eq!(tightened["policy"]["policy"]["exec"], false);

    // 8. Revoke enrolled passkey -> 200, further relax/start refused with 403.
    let (s, revoked) = delete_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/passkeys/{enrolled_key_id}"),
    )
    .await;
    assert_eq!(s, 200, "{revoked}");
    assert!(
        revoked["policy"]
            .get("passkeys")
            .and_then(|p| p.as_array())
            .is_none_or(|a| a.is_empty())
    );

    let (s, _, _) = post_host(
        &h,
        "u1",
        RP_HOST,
        &format!("/api/nodes/{node_id}/policy/relax/start"),
        json!({ "change": { "key": "exec", "value": true } }),
    )
    .await;
    assert_eq!(s, 403);

    // 9. Maintenance & audit log returns structured entries newest first.
    let (s, log_resp) = get_json(&h, "u1", &format!("/api/nodes/{node_id}/maintenance-log")).await;
    assert_eq!(s, 200, "{log_resp}");
    let entries = log_resp["entries"].as_array().unwrap();
    let actions: Vec<&str> = entries
        .iter()
        .filter_map(|e| e["policy"]["action"].as_str())
        .collect();
    assert!(actions.contains(&"passkey_enroll"), "{entries:?}");
    assert!(actions.contains(&"relax"), "{entries:?}");
    assert!(actions.contains(&"tighten"), "{entries:?}");
    assert!(actions.contains(&"passkey_revoke"), "{entries:?}");

    fix.node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_node_without_policy_passkey_capability_returns_501() {
    let h = Hub::start().await;
    let _ = h
        .svc
        .public_urls
        .set(vec!["https://steve.example.dev".into()]);
    let (identity, node_id) = h.paired("u1").await;
    let stub = steve_node_api::testkit::FakeNode::new(node_id.as_str());
    stub.set_features(vec![FEATURE_POLICY_CONTROL.into()]);
    let _linked = dial(&h, &identity, &node_id, stub, 1).await.unwrap();
    steve_runtime::testkit::eventually("legacy stub attached", || async {
        h.fleet.remote(&node_id).generation().is_some()
    })
    .await;

    let (s, _, _) = post_host(
        &h,
        "u1",
        "steve.example.dev",
        &format!("/api/nodes/{node_id}/policy/tighten"),
        json!({ "change": { "key": "exec", "value": false } }),
    )
    .await;
    assert_eq!(s, 501);
}
