//! What the devices page shows of a paired Node besides its state (G1, G2, G5): how its link
//! reached the Hub and how long a call over it takes, what machine it is (asked over the system
//! protocol, `node.host`), and an event for its owner whenever any of it changes.

mod node_harness;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use steve_runtime::testkit::eventually_sync;
use steve_store::testkit::hub::node_checks;

use node_harness::*;
use serde_json::{Value, json};
use steve_hub::nodes::{self, link::Door, vitals};
use steve_node_api::testkit::FakeNode;
use steve_store::{BusEvent, FnPublisher, Store};

async fn nodes_of(h: &Hub, user: &str) -> Value {
    reqwest::Client::new()
        .get(format!("{}/api/nodes", h.url()))
        .header("x-test-user", user)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn row(h: &Hub, node: &str) -> Value {
    nodes_of(h, "u1").await["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == node)
        .cloned()
        .unwrap_or(Value::Null)
}

fn spawn_test_pair(
    generation: u64,
    proto: u32,
    fake: Arc<FakeNode>,
) -> (Arc<steve_node_wire::Conn>, Arc<steve_node_wire::Conn>) {
    use steve_node_api::PROTOCOL;
    use steve_node_api::upgrade_v1::Mode;
    use steve_node_wire::{Conn, ConnOptions, NodeServer};

    let (h_end, n_end) = steve_node_wire::testkit::pair();
    let opts = |side| ConnOptions {
        side,
        mode: Mode::between(PROTOCOL, proto),
        ..Default::default()
    };
    let node_conn = Conn::spawn(
        n_end.sink,
        n_end.stream,
        generation,
        NodeServer::new(fake),
        opts("n"),
    );
    let hub_conn = Conn::spawn(
        h_end.sink,
        h_end.stream,
        generation,
        NodeServer::new(FakeNode::new("hub")),
        opts("h"),
    );
    (hub_conn, node_conn)
}

fn install_test_upgrades(h: &Hub) -> Arc<nodes::upgrade::Upgrades> {
    let up = nodes::upgrade::Upgrades::with(
        h.store.clone(),
        h.fleet.data_dir().to_path_buf(),
        Arc::new(nodes::upgrade::LiveFleet {
            fleet: h.fleet.clone(),
        }),
        nodes::upgrade::Timing::from_vars(|_| None),
        Some(steve_node_api::BuildIdentity {
            version: "2.0.0".into(),
            commit: "b".repeat(40),
            target: env!("STEVE_BUILD_TARGET").into(),
        }),
        None,
    );
    assert!(h.svc.upgrades.set(up.clone()).is_ok());
    up
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_incompatible_node_stays_linked_and_devices_explain_the_required_upgrade() {
    use steve_node_api::{Discovery, PROTOCOL};
    for (protocol, older) in [(PROTOCOL - 1, "node"), (PROTOCOL + 1, "hub")] {
        let h = Hub::start().await;
        let (id, node) = h.paired("u1").await;
        let linked = dial_url_as(
            &h.ws_url(),
            &h.svc.hub_id,
            &id,
            &node,
            FakeNode::new(node.as_str()),
            1,
            protocol,
        )
        .await
        .unwrap();
        eventually_sync("upgrade link installed", || {
            let snap = h.svc.fleet.link_snapshot(node.as_str());
            snap.linked() && snap.protocol == Some(protocol)
        })
        .await;
        assert!(linked.conn.is_upgrade());
        let device = row(&h, node.as_str()).await;
        assert_eq!(device["linked"], true);
        assert_eq!(device["protocol"], protocol);
        assert_eq!(device["link_mode"], "upgrade_only");
        assert_eq!(device["protocol_older"], older);
        assert!(
            device["hub_version"]
                .as_str()
                .is_some_and(|v| !v.is_empty())
        );
        assert!(device["link_error"].is_null());
        let again = row(&h, node.as_str()).await;
        assert_eq!(again["link_mode"], device["link_mode"]);
        assert_eq!(again["protocol_older"], device["protocol_older"]);
        assert_eq!(again["link_error"], device["link_error"]);
        assert!(
            device["host"].is_null(),
            "ordinary host discovery is skipped"
        );
        // Vitals must skip upgrade-only links cleanly without failing or recording RTT.
        vitals::sample_once(None, Some(&h.svc)).await;
        let after_vitals = row(&h, node.as_str()).await;
        assert!(after_vitals["link"]["latency_ms"].is_null());

        let remote = h.svc.fleet.remote(&node);
        assert!(remote.is_upgrade_only());
        assert!(remote.probe(false).await.is_err());
        remote.probe_build().await.unwrap();
        assert!(!linked.conn.is_closed());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_common_upgrade_protocol_report_tells_devices_to_upgrade_the_hub() {
    use steve_node_wire::{
        handshake::{self, NodeIntro},
        tls::{self, Trust},
    };
    let h = Hub::start().await;
    let (identity, node) = h.paired("u1").await;
    let (mut sink, mut stream) = tls::connect(&h.ws_url(), &Trust::LoopbackPlaintext)
        .await
        .unwrap();
    let error = handshake::dial_protocols(
        &mut sink,
        &mut stream,
        NodeIntro {
            node: &node,
            identity: &identity,
            incarnation: 1,
            hub_id: Some(&h.svc.hub_id),
            hub_key: None,
        },
        steve_node_api::PROTOCOL,
        &[2],
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, "incompatible");
    let device = row(&h, node.as_str()).await;
    assert_eq!(device["linked"], false);
    assert_eq!(device["link_error"]["error"], "版本不一致，需要升级 Hub");
    assert_eq!(device["offline"]["reason"], "protocol_mismatch");
    assert!(h.svc.registry.current(node.as_str()).is_none());
    assert_eq!(
        node_checks::node_generation_by_node_id(&h.store, node.as_str()).unwrap(),
        0
    );
}

/// A Hub whose store's change events are kept, to read back which reached the stream.
async fn watched() -> (Hub, Arc<Mutex<Vec<BusEvent>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let dir = tempfile::tempdir().unwrap();
    let keep = seen.clone();
    let store = Store::open(
        dir.path().join("steve.sqlite3"),
        FnPublisher(move |e| keep.lock().unwrap().push(e)),
    )
    .unwrap();
    store.ensure_workspace().unwrap();
    (Hub::on(dir, store, None).await, seen)
}

fn node_events(seen: &Mutex<Vec<BusEvent>>, node: &str) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, steve_types::BusEvent::Domain(steve_types::DomainEvent::Devices(steve_types::DevicesEvent::Node { id, user })) if id.as_str() == node && user.as_str() == "u1"))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_node_owner_can_recheck_file_access_and_devices_read_it_back() {
    use steve_node_api::{FileAccessReport, FileAccessStatus};
    let (h, seen) = watched().await;
    let (identity, node) = h.paired("u1").await;
    let fake = FakeNode::new(node.as_str());
    fake.set_file_access(FileAccessReport::unknown());
    let _link = dial(&h, &identity, &node, fake.clone(), 1).await.unwrap();
    eventually_sync("initial host observation", || {
        node_events(&seen, node.as_str()) >= 4
    })
    .await;
    assert_eq!(
        row(&h, node.as_str()).await["host"]["file_access"]["status"],
        "unknown"
    );
    fake.set_file_access(FileAccessReport {
        status: FileAccessStatus::Granted,
        full_disk_access: FileAccessStatus::Granted,
        locations: vec![],
        executable_path: None,
    });
    let path = format!("/api/nodes/{node}/file-access");
    assert_eq!(h.post("u2", &path, json!({})).await.0, 404);
    let (status, report) = h.post("u1", &path, json!({})).await;
    assert_eq!(status, 200);
    assert_eq!(report["status"], "granted");
    assert_eq!(row(&h, node.as_str()).await["host"]["file_access"], report);
    assert_eq!(node_events(&seen, node.as_str()), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_node_file_access_recheck_works_for_hub_owner_even_when_registered_as_system() {
    use steve_node_api::{
        FileAccessReport, FileAccessStatus, NodeId, ProtectedAccess, ProtectedLocation,
    };
    use steve_node_wire::Identity;

    let (h, _seen) = watched().await;
    let id = Identity::generate().unwrap();
    let pubkey = id.public();
    let fp = steve_node_wire::identity::fingerprint(&pubkey);
    h.store
        .write(|w| {
            steve_store::node_directory::register_local(
                w,
                &steve_store::nodes::NewNode {
                    node_id: "local",
                    name: "Local Hub Mac",
                    pubkey: &pubkey,
                    fingerprint: &fp,
                },
                "system",
                1,
            )?;
            steve_store::UserRows(w).insert("u1", "default", "u1", "Owner", "owner", 1)?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();

    let node = NodeId::new("local").unwrap();
    let fake = FakeNode::new(node.as_str());
    fake.set_file_access(FileAccessReport {
        status: FileAccessStatus::Missing,
        full_disk_access: FileAccessStatus::Missing,
        locations: vec![ProtectedAccess {
            location: ProtectedLocation::Documents,
            status: FileAccessStatus::Missing,
            path: Some("/Users/example/Documents".into()),
        }],
        executable_path: Some("/Users/example/.steve/current/bin/steve-hub".into()),
    });
    let _link = dial(&h, &id, &node, fake.clone(), 1).await.unwrap();
    eventually_sync("local host observation", || {
        h.svc.registry.current("local").is_some()
            && h.store
                .read(|r| steve_store::nodes::get(r, "local"))
                .unwrap()
                .and_then(|n| n.host)
                .is_some()
    })
    .await;

    let initial = row(&h, "local").await;
    assert_eq!(initial["local"], true);
    assert_eq!(initial["host"]["file_access"]["status"], "missing");
    assert_eq!(
        initial["host"]["file_access"]["executable_path"],
        "/Users/example/.steve/current/bin/steve-hub"
    );

    // Non-owner cannot recheck the local Node.
    assert_eq!(
        h.post("u2", "/api/nodes/local/file-access", json!({}))
            .await
            .0,
        404
    );

    fake.set_file_access(FileAccessReport {
        status: FileAccessStatus::Granted,
        full_disk_access: FileAccessStatus::Granted,
        locations: vec![ProtectedAccess {
            location: ProtectedLocation::Documents,
            status: FileAccessStatus::Granted,
            path: Some("/Users/example/Documents".into()),
        }],
        executable_path: Some("/Users/example/.steve/current/bin/steve-hub".into()),
    });
    let (status, report) = h
        .post("u1", "/api/nodes/local/file-access", json!({}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(report["status"], "granted");
    assert_eq!(report["full_disk_access"], "granted");
    assert_eq!(row(&h, "local").await["host"]["file_access"], report);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_linked_node_says_how_it_came_what_it_is_and_how_far_it_is() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let before = row(&h, node.as_str()).await;
    assert!(before["link"].is_null(), "never linked: {before}");
    assert!(before["host"].is_null());

    let l = dial(&h, &id, &node, FakeNode::new(node.as_str()), 1)
        .await
        .unwrap();
    eventually_sync("linked", || h.svc.registry.current(node.as_str()).is_some()).await;
    eventually_sync("its machine kept", || {
        node_checks::node_host_is_not_null_with_local_with_value(&h.store).unwrap() == 1
    })
    .await;
    let v = row(&h, node.as_str()).await;
    assert_eq!(v["linked"], true);
    // G1: from loopback on the Hub's own port, straight in
    let link = &v["link"];
    assert_eq!(link["route"], "loopback", "{v}");
    assert_eq!(link["tls"], false);
    assert_eq!(link["via"], "direct");
    assert_eq!(link["peer"], "127.0.0.1");
    assert!(link["since"].as_i64().unwrap() > 0);
    assert!(link["latency_ms"].is_null(), "not measured yet");
    assert!(link["latency_at"].is_null());
    // G2: what the Node said of its machine
    assert_eq!(
        v["host"],
        json!({"hostname": "Studio Mac", "os": "macos", "os_name": "macOS", "os_version": "26.1",
               "arch": "aarch64", "cpus": 8, "mem_total": 17179869184u64})
    );

    // the round trip of the minute's sample is its latency while it is linked
    vitals::sample_once(None, Some(&h.svc)).await;
    let v = row(&h, node.as_str()).await;
    assert!(v["link"]["latency_ms"].as_i64().is_some(), "{v}");
    assert!(v["link"]["latency_at"].as_i64().unwrap() > 0);

    // away: how it last came and what it is stay, the latency goes
    l.conn.close(None, steve_node_wire::close::GOODBYE, "bye");
    eventually_sync("unlinked", || {
        h.svc.registry.current(node.as_str()).is_none()
    })
    .await;
    let v = row(&h, node.as_str()).await;
    assert_eq!(v["linked"], false);
    assert_eq!(v["link"]["route"], "loopback");
    assert!(v["link"]["latency_ms"].is_null());
    assert_eq!(v["host"]["hostname"], "Studio Mac");
}

/// A link through the tailcat tunnel's listener says so: its route is not the loopback peer the
/// tunnel's end is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_through_tailcat_says_so() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = nodes::node_router_at(h.svc.clone(), Door::Tailcat);
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    let _l = dial_url(
        &format!("ws://{addr}/node/ws"),
        &h.svc.hub_id,
        &id,
        &node,
        FakeNode::new(node.as_str()),
        1,
    )
    .await
    .unwrap();
    eventually_sync("linked", || h.svc.registry.current(node.as_str()).is_some()).await;
    let v = row(&h, node.as_str()).await;
    assert_eq!(
        (&v["link"]["via"], &v["link"]["route"], &v["link"]["peer"]),
        (&json!("tailcat"), &json!("unknown"), &Value::Null),
        "{v}"
    );
    server.abort();
}

/// G5: every change of a Node its owner's page shows is an event for its owner: it asked to join,
/// was confirmed, linked, said what it is, had its limit and state changed, and went away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_change_of_a_node_tells_its_owner() {
    let (h, seen) = watched().await;
    let (id, node) = h.paired("u1").await;
    let n = node.as_str();
    // claimed (pending) and confirmed
    assert_eq!(node_events(&seen, n), 2);
    let l = dial(&h, &id, &node, FakeNode::new(n), 1).await.unwrap();
    // linked, and what its machine is
    eventually_sync("linked and described", || node_events(&seen, n) >= 4).await;
    let initial = row(&h, n).await;
    let generation = initial["generation"].as_i64().unwrap();
    let at = initial["last_seen"].as_i64().unwrap() + 100;
    let events = node_events(&seen, n);
    for (generation, at, closed) in [
        (generation, at, false),
        (generation, at - 1, false),
        (generation - 1, at + 1, true),
    ] {
        h.store
            .write(|w| steve_store::node_directory::observe_link(w, n, generation, at, closed))
            .unwrap();
    }
    assert_eq!(row(&h, n).await["last_seen"], at);
    assert_eq!(node_events(&seen, n), events);

    let steps = [
        ("limit", json!({"max_sessions": 3})),
        ("pause", json!({})),
        ("resume", json!({})),
        ("rename", json!({"name": "Studio Mac"})),
    ];
    for (action, body) in steps {
        let before = node_events(&seen, n);
        let (s, v) = h
            .post("u1", &format!("/api/nodes/{n}/{action}"), body)
            .await;
        assert_eq!(s, 200, "{action}: {v}");
        assert_eq!(node_events(&seen, n), before + 1, "{action}");
    }
    // a refused change tells nobody
    let before = node_events(&seen, n);
    let (s, _) = h
        .post("u2", &format!("/api/nodes/{n}/pause"), json!({}))
        .await;
    assert_eq!(s, 409);
    assert_eq!(node_events(&seen, n), before);
    // gone away
    l.conn.close(None, steve_node_wire::close::GOODBYE, "bye");
    eventually_sync("unlinked", || node_events(&seen, n) > before).await;
    // the same machine again says nothing new about it
    let before = node_events(&seen, n);
    let _l = dial(&h, &id, &node, FakeNode::new(n), 2).await.unwrap();
    eventually_sync("linked again", || node_events(&seen, n) > before).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        node_events(&seen, n),
        before + 1,
        "linked; its machine unchanged"
    );
    // only ever for its owner
    assert!(seen.lock().unwrap().iter().all(|e| match e {
        steve_types::BusEvent::Domain(steve_types::DomainEvent::Devices(
            steve_types::DevicesEvent::Node { user, .. },
        )) => user.as_str() == "u1",
        _ => true,
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_list_never_mixes_new_link_with_old_protocol_during_reconnect() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use steve_node_api::PROTOCOL;
    use steve_node_wire::close;
    use tokio::sync::Barrier;

    // 4 full cycles across [PROTOCOL - 1, PROTOCOL, PROTOCOL + 1] over real loopback HTTP to keep
    // integration runtime bounded while exercising every protocol offset.
    const DEVICES_INTERLEAVE_ROUNDS: u64 = 12;
    // Bounded loopback GET budget so a missing generation update fails cleanly instead of hanging.
    const MAX_HTTP_POLLS_PER_ROUND: usize = 256;
    // Stays cleanly above generations 1..=3 used by the deterministic window assertions above.
    const INTERLEAVE_START_GENERATION: u64 = 10;

    fn device_inconsistency(device: &Value, expected_if_linked: Option<u32>) -> Option<String> {
        let Some(linked) = device["linked"].as_bool() else {
            return Some(format!("missing boolean linked: {device}"));
        };
        if linked {
            let Some(proto) = device["protocol"].as_u64().map(|p| p as u32) else {
                return Some(format!("linked device missing protocol: {device}"));
            };
            if let Some(expected_proto) = expected_if_linked
                && proto != expected_proto
            {
                return Some(format!(
                    "observed linked=true with protocol {proto} instead of {expected_proto}: {device}"
                ));
            }
            let (exp_mode, exp_older) = match proto.cmp(&PROTOCOL) {
                std::cmp::Ordering::Less => (json!("upgrade_only"), json!("node")),
                std::cmp::Ordering::Greater => (json!("upgrade_only"), json!("hub")),
                std::cmp::Ordering::Equal => (json!("normal"), Value::Null),
            };
            if device["link_mode"] != exp_mode || device["protocol_older"] != exp_older {
                return Some(format!(
                    "protocol/mode mismatch (expected mode={exp_mode}, older={exp_older}): {device}"
                ));
            }
            if !device["link_error"].is_null() || !device["offline"].is_null() {
                return Some(format!("linked device kept link_error/offline: {device}"));
            }
        } else if device["link_mode"] != json!("normal") || !device["protocol_older"].is_null() {
            return Some(format!(
                "offline device exposed upgrade mode/protocol_older: {device}"
            ));
        }
        if !device["upgrade"].is_object() {
            return Some(format!("missing upgrade view on device: {device}"));
        }
        if device["upgrade"]["link_mode"] != device["link_mode"]
            || device["upgrade"]["protocol_older"] != device["protocol_older"]
        {
            return Some(format!(
                "upgrade view disagreed with top-level device link state: {device}"
            ));
        }
        None
    }

    fn assert_device_consistent(device: &Value, expected_if_linked: Option<u32>) {
        if let Some(msg) = device_inconsistency(device, expected_if_linked) {
            panic!("{msg}");
        }
    }

    let h = Hub::start().await;
    install_test_upgrades(&h);

    let (_, node) = h.paired("u1").await;
    let n = node.as_str();
    let mut conns = Vec::new();

    // 1. Explicit window between `registry.install` and `fleet.attach_link` during replacement:
    // old conn is closed by registry.install, so GET /api/nodes must NOT report linked=true with old proto.
    let (c1_h, c1_n) = spawn_test_pair(1, PROTOCOL - 1, FakeNode::new(n));
    assert!(h.svc.registry.install(n, 1, c1_h.clone()));
    assert!(
        h.svc
            .fleet
            .attach_link(&node, c1_h.clone(), false, PROTOCOL - 1)
    );
    conns.push((c1_h.clone(), c1_n));

    let d1 = row(&h, n).await;
    assert_eq!(d1["linked"], true);
    assert_device_consistent(&d1, Some(PROTOCOL - 1));

    let (c2_h, c2_n) = spawn_test_pair(2, PROTOCOL, FakeNode::new(n));
    assert!(h.svc.registry.install(n, 2, c2_h.clone()));
    conns.push((c2_h.clone(), c2_n));

    let d_mid = row(&h, n).await;
    assert_eq!(
        d_mid["linked"], false,
        "registry installed before fleet.attach_link must not mix linked=true with old proto: {d_mid}"
    );
    assert_eq!(d_mid["protocol"], PROTOCOL - 1);
    assert_device_consistent(&d_mid, None);

    assert!(
        h.svc
            .fleet
            .attach_link(&node, c2_h.clone(), false, PROTOCOL)
    );
    let d2 = row(&h, n).await;
    assert_eq!(d2["linked"], true);
    assert_device_consistent(&d2, Some(PROTOCOL));

    // 2. Explicit window from offline failure before `fleet.attach_link`:
    h.svc.registry.remove(n, 2);
    h.svc.fleet.remote(&node).detach(2);
    c2_h.close(None, close::GOODBYE, "done");
    let attempt = h.svc.fleet.begin_link_attempt();
    assert_eq!(
        h.svc
            .fleet
            .link_failed(&node, 20, "invalid: handshake retry", attempt),
        Ok(())
    );
    let (c3_h, c3_n) = spawn_test_pair(3, PROTOCOL + 1, FakeNode::new(n));
    assert!(h.svc.registry.install(n, 3, c3_h.clone()));
    conns.push((c3_h.clone(), c3_n));

    let d_pre = row(&h, n).await;
    assert_eq!(d_pre["linked"], false);
    assert_eq!(d_pre["protocol"], PROTOCOL);
    assert_eq!(d_pre["link_error"]["error"], "invalid: handshake retry");
    assert_device_consistent(&d_pre, None);

    assert!(
        h.svc
            .fleet
            .attach_link(&node, c3_h.clone(), false, PROTOCOL + 1)
    );
    let d3 = row(&h, n).await;
    assert_eq!(d3["linked"], true);
    assert_device_consistent(&d3, Some(PROTOCOL + 1));

    h.svc.registry.remove(n, 3);
    h.svc.fleet.remote(&node).detach(3);
    c3_h.close(None, close::GOODBYE, "done");

    // 3. Interleave HTTP GET /api/nodes polls with concurrent reconnects across protocols.
    let protos = [PROTOCOL - 1, PROTOCOL, PROTOCOL + 1];
    let round_conns: Vec<_> = (0..DEVICES_INTERLEAVE_ROUNDS)
        .map(|i| {
            let generation = INTERLEAVE_START_GENERATION + i;
            let proto = protos[(i as usize) % protos.len()];
            let (hc, nc) = spawn_test_pair(generation, proto, FakeNode::new(n));
            (generation, proto, hc, nc)
        })
        .collect();

    let start_barrier = Arc::new(Barrier::new(2));
    let done_barrier = Arc::new(Barrier::new(2));
    let reader_stop = Arc::new(AtomicBool::new(false));
    let target_proto = Arc::new(std::sync::atomic::AtomicU32::new(0));

    let b_start_r = Arc::clone(&start_barrier);
    let b_done_r = Arc::clone(&done_barrier);
    let stop_r = Arc::clone(&reader_stop);
    let proto_r = Arc::clone(&target_proto);
    let svc = h.svc.clone();
    let url = h.url();
    let node_id_str = n.to_string();
    let client = reqwest::Client::new();

    let poller = tokio::spawn(async move {
        let mut failures = Vec::new();
        loop {
            b_start_r.wait().await;
            if stop_r.load(Ordering::Acquire) {
                break;
            }
            let want_proto = proto_r.load(Ordering::Acquire);
            let mut saw_target = false;
            for _ in 0..MAX_HTTP_POLLS_PER_ROUND {
                let body: Value = client
                    .get(format!("{url}/api/nodes"))
                    .header("x-test-user", "u1")
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let Some(device) = body["nodes"]
                    .as_array()
                    .and_then(|nodes| nodes.iter().find(|d| d["node_id"] == node_id_str))
                    .cloned()
                else {
                    failures.push(format!("paired node missing in GET /api/nodes: {body}"));
                    break;
                };
                if let Some(err) = device_inconsistency(&device, Some(want_proto)) {
                    failures.push(err);
                    break;
                }
                if device["linked"] == true && device["protocol"] == want_proto {
                    saw_target = true;
                    break;
                }
                tokio::task::yield_now().await;
            }
            if !saw_target && failures.is_empty() {
                failures.push(format!(
                    "poller exceeded {MAX_HTTP_POLLS_PER_ROUND} requests waiting for protocol {want_proto}"
                ));
            }
            b_done_r.wait().await;
        }
        drop(svc);
        failures
    });

    for (generation, proto, hc, _) in &round_conns {
        if *generation > INTERLEAVE_START_GENERATION {
            h.svc.registry.remove(n, generation - 1);
            h.svc.fleet.remote(&node).detach(generation - 1);
        }
        let a = h.svc.fleet.begin_link_attempt();
        assert_eq!(
            h.svc
                .fleet
                .link_failed(&node, *generation as i64, "offline: retry", a),
            Ok(())
        );
        target_proto.store(*proto, Ordering::Release);
        start_barrier.wait().await;
        assert!(h.svc.registry.install(n, *generation, hc.clone()));
        tokio::task::yield_now().await;
        assert!(h.svc.fleet.attach_link(&node, hc.clone(), false, *proto));
        done_barrier.wait().await;
    }

    reader_stop.store(true, Ordering::Release);
    start_barrier.wait().await;
    let failures = poller.await.unwrap();
    assert!(
        failures.is_empty(),
        "GET /api/nodes reconnect interleaving invariants failed:\n{}",
        failures.join("\n")
    );

    for (hc, nc) in conns {
        hc.close(None, close::GOODBYE, "done");
        nc.close(None, close::GOODBYE, "done");
    }
    for (_, _, hc, nc) in round_conns {
        hc.close(None, close::GOODBYE, "done");
        nc.close(None, close::GOODBYE, "done");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn devices_list_hides_old_node_version_and_marks_upgrade_stale_on_new_generation() {
    use steve_node_api::{BuildIdentity, PROTOCOL};
    use steve_node_wire::close;

    let h = Hub::start().await;
    let up = install_test_upgrades(&h);
    let rm = nodes::removal::Removals::new(
        h.store.clone(),
        Arc::new(nodes::removal::LiveFleet {
            svc: Arc::downgrade(&h.svc),
        }),
        nodes::removal::Timing::from_vars(|_| None),
    );
    assert!(h.svc.removals.set(rm).is_ok());

    let (_, node) = h.paired("u1").await;
    let n = node.as_str();

    // Generation 1 connects on older protocol and reports build 0.29.0 (upgradable).
    let fake1 = FakeNode::new(n);
    fake1.set_upgradable(true);
    fake1.set_build(Some(BuildIdentity {
        version: "0.29.0".into(),
        commit: "a".repeat(40),
        target: env!("STEVE_BUILD_TARGET").into(),
    }));
    let (c1_h, c1_n) = spawn_test_pair(1, PROTOCOL - 1, fake1);
    assert!(h.svc.registry.install(n, 1, c1_h.clone()));
    assert!(
        h.svc
            .fleet
            .attach_link(&node, c1_h.clone(), false, PROTOCOL - 1)
    );
    assert_eq!(up.look(n).await.unwrap().generation, 1);

    let d1 = row(&h, n).await;
    assert_eq!(d1["linked"], true);
    assert_eq!(d1["link_mode"], "upgrade_only");
    assert_eq!(d1["node_version"], "0.29.0");
    assert_eq!(d1["upgrade"]["stale"], false);
    assert_eq!(d1["upgrade"]["can"], true);
    assert_eq!(d1["upgrade"]["reason"], "outdated");

    // Generation 2 installs in registry before attach_link: both upgrade and removal see offline.
    let fake2 = FakeNode::new(n);
    fake2.set_upgradable(true);
    fake2.set_build(Some(BuildIdentity {
        version: "2.0.0".into(),
        commit: "b".repeat(40),
        target: env!("STEVE_BUILD_TARGET").into(),
    }));
    let (c2_h, c2_n) = spawn_test_pair(2, PROTOCOL, fake2);
    assert!(h.svc.registry.install(n, 2, c2_h.clone()));
    let d_mid = row(&h, n).await;
    assert_eq!(d_mid["linked"], false);
    assert_eq!(d_mid["removal"]["reason"], "offline");

    // Once generation 2 attaches (normal mode) before gen-2 build probe finishes, GET /api/nodes
    // must NOT combine gen-2 `normal` link_mode with gen-1 `node_version` or `can=true`.
    assert!(
        h.svc
            .fleet
            .attach_link(&node, c2_h.clone(), false, PROTOCOL)
    );
    let d2 = row(&h, n).await;
    assert_eq!(d2["linked"], true);
    assert_eq!(d2["link_mode"], "normal");
    assert_eq!(d2["protocol"], PROTOCOL);
    assert!(d2["node_version"].is_null());
    assert_eq!(d2["upgrade"]["stale"], true);
    assert_eq!(d2["upgrade"]["can"], false);
    assert_eq!(d2["upgrade"]["reason"], "unknown");
    assert_eq!(d2["upgrade"]["build"]["version"], "0.29.0");

    // Detaching generation 2 leaves the Node offline while gen-1 `seen` is still cached:
    // POST /api/nodes/{n}/upgrade must fail with 409 {"error":"offline"} and insert no upgrade row.
    h.svc.fleet.remote(&node).detach(2);
    let d3 = row(&h, n).await;
    assert_eq!(d3["linked"], false);
    assert_eq!(d3["upgrade"]["can"], false);
    assert_eq!(d3["upgrade"]["reason"], "unknown");
    let (start_status, start_body) = h
        .post("u1", &format!("/api/nodes/{n}/upgrade"), json!({}))
        .await;
    assert_eq!(start_status, 409, "{start_body}");
    assert_eq!(start_body["error"], "offline", "{start_body}");
    assert!(
        h.store
            .read(|c| steve_store::nodes::upgrade_latest(c, n))
            .unwrap()
            .is_none(),
        "offline POST /upgrade must not insert an upgrade row"
    );

    c1_h.close(None, close::GOODBYE, "done");
    c1_n.close(None, close::GOODBYE, "done");
    c2_h.close(None, close::GOODBYE, "done");
    c2_n.close(None, close::GOODBYE, "done");
}
