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
                category: None,
            }],
            capacity: Capacity {
                sessions: 4,
                jobs: 0,
                execs: 0,
            },
            storage: Default::default(),
        })
        .unwrap();
        node.connect(Arc::new(RecordingSink::default()), None);
        node.enable_policy_control(
            home.clone(),
            steve_node::REMOTE_EXEC_CAPACITY,
            steve_node::REMOTE_JOB_CAPACITY,
            None,
        );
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
    let create_events_before = node_event_count(&events, node_id.as_str());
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

    // Creating a proposal must emit exactly one DevicesEvent::Node (no duplicate host RPC/SSE push).
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        node_event_count(&events, node_id.as_str()),
        create_events_before + 1
    );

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
    let step4_create_events_before = node_event_count(&events, node_id.as_str());
    let (s, job_req) = h
        .post(
            "u1",
            &format!("/api/nodes/{node_id}/policy-requests"),
            json!({ "change": { "key": "jobs", "value": true } }),
        )
        .await;
    assert_eq!(s, 200, "{job_req}");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        node_event_count(&events, node_id.as_str()),
        step4_create_events_before + 1
    );
    let job_req_id = job_req["policy"]["pending_requests"][0]["request_id"]
        .as_str()
        .unwrap()
        .to_string();

    let cancel_events_before = node_event_count(&events, node_id.as_str());
    let (s, cancelled) = delete_json(
        &h,
        "u1",
        &format!("/api/nodes/{node_id}/policy-requests/{job_req_id}"),
    )
    .await;
    assert_eq!(s, 200, "{cancelled}");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        node_event_count(&events, node_id.as_str()),
        cancel_events_before + 1
    );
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
