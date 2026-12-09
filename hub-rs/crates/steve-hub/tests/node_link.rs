//! A remote Node over a real loopback WebSocket: the coordinator talks to it through RemoteNode
//! exactly as to a local Node. The fake Node answers the contract identically through the wire;
//! a LocalNode with the scripted ACP adapter runs a whole turn (a permission, one of Steve's tools
//! through MCP and the link, the end) and survives a dropped link with its events replayed once.

mod node_harness;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use steve_runtime::testkit::{eventually_sync, on_timeout};
use steve_store::testkit::hub::node_checks;

use node_harness::*;
use steve_acp::AcpConfig;
use steve_hub::wire::node_runtime::Binding;
use steve_node::{LocalNode, NodeConfig, Root};
use steve_node_api::testkit::{FakeNode, build::*};
use steve_node_api::*;
use steve_node_cli::config::Pairing;
use steve_node_wire::Identity;
use steve_node_wire::tls::Trust;

fn show<T: serde::Serialize>(r: &ApiResult<T>) -> String {
    match r {
        Ok(v) => format!("ok {}", serde_json::to_string(v).unwrap()),
        Err(e) => format!("err {}", serde_json::to_string(e).unwrap()),
    }
}

async fn scenario(n: &dyn Node, node: &str) -> Vec<String> {
    let mut out = vec![];
    out.push(show(
        &n.prepare_workspace(cmd("op_prep", prepare("item:s_1")))
            .await,
    ));
    out.push(show(
        &n.open_session(cmd("op_open", open("s_1", node))).await,
    ));
    let t = cmd("op_t1", turn_on(node, "s_1", "t_1", "a_1", "hi"));
    out.push(show(&n.start_turn(t.clone()).await));
    out.push(show(&n.start_turn(t).await));
    out.push(show(
        &n.start_turn(cmd("op_t2", turn_on(node, "s_1", "t_1", "a_2", "hi")))
            .await,
    ));
    out.push(show(
        &n.start_turn(cmd("op_t3", turn_on(node, "s_1", "t_1", "a_1", "hi")))
            .await,
    ));
    out.push(show(&n.session(SessionId::new("nope").unwrap()).await));
    out.push(show(&n.operation(OperationId::new("op_t1").unwrap()).await));
    out.push(show(&n.streams().await));
    out.push(show(
        &n.cancel(cmd(
            "op_c",
            Cancel {
                target: OperationId::new("op_t1").unwrap(),
                reason: "x".into(),
                mode: CancelMode::Immediate,
            },
        ))
        .await,
    ));
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_fake_node_answers_the_same_over_a_real_socket() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let direct = FakeNode::new(node.as_str());
    let a = scenario(direct.as_ref(), node.as_str()).await;
    let fake = FakeNode::new(node.as_str());
    let _l = dial(&h, &id, &node, fake.clone(), 1).await.unwrap();
    let remote = h.fleet.remote(&node);
    eventually_sync("attached", || remote.generation() == Some(1)).await;
    let b = scenario(remote.as_ref(), node.as_str()).await;
    assert_eq!(a, b);
    assert_eq!(direct.log(), fake.log());
}

// ── a LocalNode with the scripted adapter ──

fn local_config(root: &Path, node: &NodeId) -> (NodeConfig, PathBuf) {
    let log = root.join("acp.log");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../steve-acp/tests/fake-acp.js");
    let adapter = root.join("adapter.sh");
    if !adapter.exists() {
        std::fs::write(
            &adapter,
            format!(
                "#!/bin/sh\nexport FAKE_ACP_LOG='{}'\nexec node '{}' \"$@\"\n",
                log.display(),
                fake.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::create_dir_all(root.join("work")).unwrap();
    (
        NodeConfig {
            ceiling: steve_node::PolicyCeiling::unlimited(),
            node: node.clone(),
            home: root.join("node"),
            acp: AcpConfig {
                declared: Default::default(),
                adapters: HashMap::from([("claude-code".to_string(), adapter)]),
                node: "node".into(),
                claude_executable: "claude".into(),
                claude_config_dir: None,
                steve_home: root.join("steve"),
                codex_home: root.join("codex"),
                user_home: root.to_path_buf(),
                version: "test".into(),
            },
            roots: vec![Root {
                id: RootId::new("work").unwrap(),
                path: root.join("work"),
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
        },
        log,
    )
}

struct Running {
    node: LocalNode,
    log: PathBuf,
    _dir: tempfile::TempDir,
    task: tokio::task::JoinHandle<()>,
}

/// The steve-node dial loop around a LocalNode on its own home.
async fn local_node(h: &Hub, id: Identity, node: &NodeId) -> Running {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, log) = local_config(dir.path(), node);
    let local = LocalNode::open(cfg).unwrap();
    let p = Pairing {
        hub_url: h.url(),
        node_id: node.to_string(),
        hub_id: h.svc.hub_id.clone(),
        pin: None,
        loopback: true,
        hub_key: None,
        name: "local".into(),
    };
    let n = local.clone();
    let task = tokio::spawn(async move {
        let r = steve_node_cli::dial::serve(n, &p, &id, &Trust::LoopbackPlaintext).await;
        eprintln!("node stopped: {r:?}");
    });
    Running {
        node: local,
        log,
        _dir: dir,
        task,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_with_many_historical_streams_links_and_reconciles_every_head() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = local_config(dir.path(), &node);
    let local = LocalNode::open(cfg).unwrap();
    steve_store::testkit::hub::node_journal::seed_historical_streams(
        &dir.path().join("node/node.sqlite3"),
        800,
    )
    .unwrap();
    local.shutdown().await;
    drop(local);
    // the Node keeps its stream heads in memory: rows seeded behind it count from its next open
    let (cfg, _) = local_config(dir.path(), &node);
    let local = LocalNode::open(cfg).unwrap();
    let pairing = Pairing {
        hub_url: h.url(),
        node_id: node.to_string(),
        hub_id: h.svc.hub_id.clone(),
        pin: None,
        loopback: true,
        hub_key: None,
        name: "local".into(),
    };
    let task = tokio::spawn(async move {
        steve_node_cli::dial::serve(local, &pairing, &id, &Trust::LoopbackPlaintext).await
    });
    let remote = h.fleet.remote(&node);
    eventually_sync("attached with 800 heads", || remote.generation() == Some(1)).await;
    let snapshot = steve_hub::wire::node_runtime::read_snapshot(remote.as_ref(), 100)
        .await
        .unwrap();
    assert_eq!(snapshot.heads.len(), 800);
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_node_with_200_large_ops_links_and_reconciles_within_frame_budget() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = local_config(dir.path(), &node);
    let local = LocalNode::open(cfg).unwrap();
    steve_store::testkit::hub::node_journal::seed_large_ops(
        &dir.path().join("node/node.sqlite3"),
        200,
        1_350,
    )
    .unwrap();
    local.shutdown().await;
    drop(local);

    let (cfg, _) = local_config(dir.path(), &node);
    let local = LocalNode::open(cfg).unwrap();
    let pairing = Pairing {
        hub_url: h.url(),
        node_id: node.to_string(),
        hub_id: h.svc.hub_id.clone(),
        pin: None,
        loopback: true,
        hub_key: None,
        name: "local".into(),
    };
    let task = tokio::spawn(async move {
        steve_node_cli::dial::serve(local, &pairing, &id, &Trust::LoopbackPlaintext).await
    });
    let remote = h.fleet.remote(&node);
    eventually_sync("attached with 200 large ops", || {
        remote.generation() == Some(1)
    })
    .await;
    let snapshot = steve_hub::wire::node_runtime::read_snapshot(
        remote.as_ref(),
        steve_hub::wire::node_runtime::SNAPSHOT_PAGE_LIMIT_DEFAULT,
    )
    .await
    .unwrap();
    assert_eq!(snapshot.entries.len(), 200);
    task.abort();
}

fn phase(h: &Hub, s: &str) -> String {
    node_checks::binding_phase_by_session(&h.store, &s).unwrap()
}

fn texts(h: &Hub, node: &NodeId) -> Vec<String> {
    steve_store::testkit::hub::node_fixtures::node_texts(&h.store, node.as_str()).unwrap()
}

async fn mcp(url: &str, token: &str, body: serde_json::Value) -> serde_json::Value {
    let r = reqwest::Client::new()
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .header("Mcp-Protocol-Version", "2025-06-18")
        .header("Authorization", format!("Bearer {token}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let body = r.text().await.unwrap();
    body.find('{')
        .and_then(|i| body.rfind('}').map(|j| &body[i..=j]))
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or(serde_json::Value::Null)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_node_runs_a_whole_turn_through_the_link() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    h.session("s1");
    let rt = h.bind(&node, "s1");
    let n = local_node(&h, id, &node).await;
    eventually_sync(
        on_timeout(|| async {
            format!(
                "Bound session s1 is ready before its prompt is submitted; {}",
                h.dump()
            )
        }),
        || phase(&h, "s1") == "ready",
    )
    .await;
    assert_eq!(phase(&h, "s1"), "ready", "{}", h.dump());
    rt.prompt(
        "s1",
        "@say hello @perm Bash @sleep 800 @say done",
        "user",
        &[],
    )
    .unwrap();
    eventually_sync("permission card", || {
        node_checks::decision_count_tool_call_open(&h.store).unwrap() == 1
    })
    .await;
    let d: String = node_checks::decision_id_by_subject_type(&h.store, "tool_call").unwrap();
    assert!(
        rt.answer_permission(steve_core::PermissionAnswer::resolve(
            &d,
            1,
            "owner",
            "allow_once",
            ""
        ))
        .unwrap()
    );
    // one of Steve's tools, called by the harness on the Node's MCP endpoint
    let log = std::fs::read_to_string(&n.log).unwrap();
    let new = log
        .lines()
        .find(|l| l.contains("\"method\":\"session/new\""))
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(new).unwrap();
    let server = &v["params"]["mcpServers"][0];
    let url = server["url"].as_str().unwrap().to_string();
    assert!(
        url.starts_with("http://127.0.0.1:"),
        "MCP stays on the Node"
    );
    let token = server["headers"][0]["value"]
        .as_str()
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap()
        .to_string();
    let called = mcp(
        &url,
        &token,
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "steve_update", "arguments": {"now": "写测试"}}}),
    )
    .await;
    assert_eq!(
        called["result"]["content"][0]["text"], "Steve updated the item.",
        "{called}"
    );
    eventually_sync("turn end", || !h.ends.turns.lock().unwrap().is_empty()).await;
    let calls = h.service.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "s1");
    let t = texts(&h, &node).join("");
    assert!(t.contains("hello") && t.contains("done"), "{t}");
    assert!(t.contains("perm:selected:once"), "{t}");
    // Steve's own words only: no ACP payload became an event
    let acp: i64 = node_checks::unprocessed_acp_event_count(&h.store).unwrap();
    assert_eq!(acp, 0);
    n.task.abort();
    n.node.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_link_reconnects_and_replays_once() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    h.session("s1");
    let rt = h.bind(&node, "s1");
    let n = local_node(&h, id, &node).await;
    eventually_sync(
        on_timeout(|| async {
            format!(
                "Bound session s1 is ready before its prompt is submitted; {}",
                h.dump()
            )
        }),
        || phase(&h, "s1") == "ready",
    )
    .await;
    assert_eq!(phase(&h, "s1"), "ready", "{}", h.dump());
    rt.prompt("s1", "@say one @sleep 1200 @say two", "user", &[])
        .unwrap();
    eventually_sync("first words", || texts(&h, &node).join("").contains("one")).await;
    let g1 = h.svc.registry.current(node.as_str()).unwrap();
    // the link breaks mid-turn; the Node journals on and dials again
    h.svc.registry.conn(node.as_str()).unwrap().close(
        None,
        steve_node_wire::close::GOODBYE,
        "test",
    );
    eventually_sync("turn end", || !h.ends.turns.lock().unwrap().is_empty()).await;
    let g2 = h.svc.registry.current(node.as_str()).unwrap();
    assert!(g2 > g1, "a new generation: {g1} → {g2}");
    let t = texts(&h, &node).join("");
    assert_eq!(t.matches("one").count(), 1, "{t}");
    assert_eq!(t.matches("two").count(), 1, "{t}");
    assert_eq!(h.ends.turns.lock().unwrap().len(), 1);
    let starts: i64 =
        node_checks::command_count_by_node_id_start_turn(&h.store, node.as_str()).unwrap();
    assert_eq!(starts, 1);
    // every stream applied in order, none faulted
    let faulted: i64 =
        node_checks::stream_count_by_node_id_with_value(&h.store, node.as_str()).unwrap();
    assert_eq!(faulted, 0);
    n.task.abort();
    n.node.shutdown().await;
}

/// A paired device's LocalNode (the `steve-node` binary) has no discovery switch on: over the
/// link it lists, reads and locates no history, even with transcripts under its user's home, and
/// its probe reports no harness version.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_local_node_refuses_history() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let n = local_node(&h, id, &node).await;
    let home = n.log.parent().unwrap().to_path_buf();
    let sid = "0b7f2c1e-1111-4222-8333-444455556666";
    let t = home.join(format!(".claude/projects/-w/{sid}.jsonl"));
    std::fs::create_dir_all(t.parent().unwrap()).unwrap();
    std::fs::write(
        &t,
        format!(
            r#"{{"type":"user","cwd":"/w","sessionId":"{sid}","message":{{"role":"user","content":"secret"}}}}"#
        ) + "\n",
    )
    .unwrap();
    let remote = h.fleet.remote(&node);
    eventually_sync("attached", || remote.generation().is_some()).await;
    let unsupported = |r: String| {
        assert!(r.contains("\"unsupported\""), "{r}");
        assert!(!r.contains("secret"), "{r}");
    };
    unsupported(show(
        &remote
            .history(PageRequest {
                cursor: None,
                limit: 50,
            })
            .await,
    ));
    let source = HistoryRef {
        harness: "claude-code".into(),
        key: format!("cc:{sid}"),
    };
    unsupported(show(&remote.locate(source.clone()).await));
    unsupported(show(
        &remote
            .import_history(cmd(
                "op_imp",
                HistoryImport {
                    source,
                    expected: Revision::new("m1-s1").unwrap(),
                },
            ))
            .await,
    ));
    unsupported(show(
        &remote
            .import_page(
                OperationId::new("op_imp").unwrap(),
                PageRequest {
                    cursor: None,
                    limit: 50,
                },
            )
            .await,
    ));
    let caps = remote.probe(true).await.unwrap();
    assert!(
        caps.harnesses
            .iter()
            .all(|h| h.version.is_empty() && h.models.is_empty()),
        "{caps:?}"
    );
    n.task.abort();
    n.node.shutdown().await;
}

/// H1: a remote Node takes only its owner's own work until runs are sandboxed. Once someone else
/// is a member of the workspace a run there may be theirs: no session binds to the Node and no
/// turn is planned on it (the message is refused, saying why), and it takes work again once the
/// workspace is the owner's alone. The local Node is not affected (see the local tests).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_node_takes_only_its_owners_work() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    h.session("s1");
    h.session("s2");
    let rt = h.bind(&node, "s1");
    assert!(rt.is_remote());
    let n = local_node(&h, id, &node).await;
    eventually_sync(
        on_timeout(|| async {
            format!(
                "Bound session s1 is ready before its prompt is submitted; {}",
                h.dump()
            )
        }),
        || phase(&h, "s1") == "ready",
    )
    .await;
    assert_eq!(phase(&h, "s1"), "ready", "{}", h.dump());
    // recorded at bind (path model S1): nobody asked for it, so the workspace's service principal
    let (p, a): (String, String) =
        steve_store::testkit::hub::node_fixtures::binding_principal_audience_s1(&h.store).unwrap();
    assert_eq!(
        (p.as_str(), a.as_str()),
        ("svc:default", r#"["workspace:default"]"#)
    );
    // and its view in shadow (S2); a remote Node's own roots are not known to the Hub
    let (digest, extra): (String, Option<i64>) =
        steve_store::testkit::hub::node_fixtures::view_shadow_v_digest_v_extra_count_s1(&h.store)
            .unwrap();
    assert_eq!((digest.len(), extra), (64, None));
    let member =
        |on: bool| steve_store::testkit::hub::node_fixtures::set_link_member(&h.store, on).unwrap();
    member(true);
    let e = rt.prompt("s1", "@say hi", "user", &[]).unwrap_err();
    assert!(
        e.to_string().contains(node.as_str()) && e.to_string().contains("其他成员"),
        "{e}"
    );
    let queued: i64 = node_checks::queued_count_by_session(&h.store, "s1").unwrap();
    assert_eq!(queued, 0, "nothing queued for it either");
    let binding = Binding {
        session: "s2".into(),
        resource: "item:s2".into(),
        prepare: PrepareKind::Scratch,
        choice: choice(),
        policy: policy(),
    };
    let e = rt.bind(&binding).unwrap_err();
    assert!(e.to_string().contains("其他成员"), "{e}");
    let bound: i64 = node_checks::binding_count_by_session(&h.store, "s2").unwrap();
    assert_eq!(bound, 0);
    // a session of a workspace the Node's owner does not own: refused too
    steve_store::testkit::hub::node_fixtures::seed_workspaces(&h.store).unwrap();
    let e = rt
        .bind(&Binding {
            session: "s3".into(),
            resource: "item:s3".into(),
            ..binding.clone()
        })
        .unwrap_err();
    assert!(e.to_string().contains("所有者配对"), "{e}");
    // the owner's alone again: it runs
    member(false);
    rt.prompt("s1", "@say hello", "user", &[]).unwrap();
    eventually_sync("turn end", || !h.ends.turns.lock().unwrap().is_empty()).await;
    rt.bind(&binding).unwrap();
    n.task.abort();
    n.node.shutdown().await;
}

/// A remote Node that cannot link tells its Hub why in place of a hello: the devices page
/// (`GET /api/nodes`) shows it as the Node's `link_error` until the Node links.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_nodes_link_failure_reaches_the_devices_page() {
    use steve_node_wire::handshake;
    use steve_node_wire::tls;
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    let nodes = || async {
        reqwest::Client::new()
            .get(format!("{}/api/nodes", h.url()))
            .header("x-test-user", "u1")
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()
    };
    let error_of = |v: &serde_json::Value| {
        let rows = v.get("nodes").unwrap_or(v).as_array().unwrap().clone();
        rows.into_iter()
            .find(|n| n["node_id"] == node.as_str())
            .unwrap()["link_error"]
            .clone()
    };
    assert!(error_of(&nodes().await).is_null());

    let (mut sink, mut stream) = tls::connect(&h.ws_url(), &Trust::LoopbackPlaintext)
        .await
        .unwrap();
    let why = "invalid: a welcome whose signature does not hold";
    handshake::report(&mut sink, &mut stream, &node, &id, Some(&h.svc.hub_id), why)
        .await
        .unwrap();
    let e = error_of(&nodes().await);
    assert_eq!(e["error"], why);
    assert!(e["at"].as_i64().unwrap() > 0);
    assert_eq!(
        h.fleet.remote(&node).generation(),
        None,
        "a report links nothing"
    );

    // another identity cannot speak for it
    let other = Identity::generate().unwrap();
    let (mut sink, mut stream) = tls::connect(&h.ws_url(), &Trust::LoopbackPlaintext)
        .await
        .unwrap();
    let r = handshake::report(
        &mut sink,
        &mut stream,
        &node,
        &other,
        Some(&h.svc.hub_id),
        "forged",
    )
    .await;
    assert_eq!(r.unwrap_err().code, "denied");
    assert_eq!(error_of(&nodes().await)["error"], why);

    // once it links, the reason is gone
    let fake = FakeNode::new(node.as_str());
    let _l = dial(&h, &id, &node, fake, 1).await.unwrap();
    eventually_sync("linked", || h.fleet.remote(&node).generation().is_some()).await;
    assert!(error_of(&nodes().await).is_null());
}

/// The steve-node dial loop itself: a hello the Hub cannot take (its store fails here) is a
/// fault the Node tells the Hub in a report, and the reason is gone once the Node links.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_dial_loop_reports_a_fault_and_links_once_it_clears() {
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;
    steve_store::testkit::hub::node_fixtures::create_no_links(&h.store).unwrap();
    let n = local_node(&h, id, &node).await;
    eventually_sync("the fault reported", || {
        h.fleet.link_snapshot(node.as_str()).link_failure.is_some()
    })
    .await;
    let why = h
        .fleet
        .link_snapshot(node.as_str())
        .link_failure
        .unwrap()
        .reason;
    assert!(why.starts_with("internal:"), "{why}");
    assert_eq!(h.fleet.remote(&node).generation(), None);
    steve_store::testkit::hub::node_fixtures::remove_no_links(&h.store).unwrap();
    eventually_sync("linked", || h.fleet.remote(&node).generation().is_some()).await;
    assert_eq!(h.fleet.link_snapshot(node.as_str()).link_failure, None);
    n.task.abort();
}

/// A disconnected or upgrade-only Node leaves the queued command unleased. A compatible Node
/// can then receive the registered operation once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_commands_survive_an_upgrade_mode_reconnect_and_resume_on_the_same_operation() {
    use std::sync::Arc;
    use steve_node_wire::RemoteSink;
    let h = Hub::start().await;
    let (identity, node) = h.paired("u1").await;
    let fake = FakeNode::new(node.as_str());
    let first = dial(&h, &identity, &node, fake.clone(), 1).await.unwrap();
    fake.connect(Arc::new(RemoteSink(first.link.clone())));
    h.session("s_pending");
    let rt = h.bind(&node, "s_pending");
    eventually_sync("session reconciled and ready", || {
        phase(&h, "s_pending") == "ready"
    })
    .await;
    first
        .conn
        .close(None, steve_node_wire::close::GOODBYE, "replacing release");
    eventually_sync("first link detached", || {
        h.svc.registry.current(node.as_str()).is_none()
    })
    .await;
    rt.prompt("s_pending", "queued across upgrade", "user", &[])
        .unwrap();
    let operation: String =
        node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap();
    let incompatible = dial_url_as(
        &h.ws_url(),
        &h.svc.hub_id,
        &identity,
        &node,
        fake.clone(),
        1,
        PROTOCOL + 1,
    )
    .await
    .unwrap();
    eventually_sync("upgrade link attached", || {
        h.fleet.remote(&node).is_upgrade()
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;
    let state: String = node_checks::command_state_by_method(&h.store, "start_turn").unwrap();
    assert_eq!(state, "pending", "{}", h.dump());
    assert_eq!(
        node_checks::command_lease_generation_by_method(&h.store, "start_turn").unwrap(),
        0
    );
    assert_eq!(
        node_checks::command_maybe_sent_by_method(&h.store, "start_turn").unwrap(),
        0
    );
    assert!(!fake.log().iter().any(|(method, _)| *method == "start_turn"));
    assert_eq!(
        node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap(),
        operation
    );
    incompatible
        .conn
        .close(None, steve_node_wire::close::GOODBYE, "upgraded");
    eventually_sync("upgrade link detached", || {
        h.svc.registry.current(node.as_str()).is_none()
    })
    .await;
    let restored = dial(&h, &identity, &node, fake.clone(), 1).await.unwrap();
    fake.connect(Arc::new(RemoteSink(restored.link.clone())));
    eventually_sync("same queued operation delivered", || {
        fake.log()
            .iter()
            .any(|(method, op)| *method == "start_turn" && op.as_str() == operation)
    })
    .await;
    eventually_sync("receipt accepted", || {
        node_checks::command_state_by_method(&h.store, "start_turn").unwrap() != "pending"
    })
    .await;
    assert_eq!(
        fake.log()
            .iter()
            .filter(|(method, _)| *method == "start_turn")
            .count(),
        1
    );
    assert_eq!(
        node_checks::command_operation_id_by_method(&h.store, "start_turn").unwrap(),
        operation
    );
    assert_ne!(
        node_checks::command_state_by_method(&h.store, "start_turn").unwrap(),
        "rejected"
    );
    rt.stop("test complete");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_upgrade_link_preserves_unknown_incarnation_until_ordinary_introduction() {
    let h = Hub::start().await;
    let (identity, node) = h.paired("u1").await;
    let fake = FakeNode::new(node.as_str());
    let incarnation = || node_checks::node_incarnation_by_node_id(&h.store, node.as_str()).unwrap();
    assert_eq!(incarnation(), None);
    let first = dial_url_as(
        &h.ws_url(),
        &h.svc.hub_id,
        &identity,
        &node,
        fake.clone(),
        77,
        PROTOCOL + 1,
    )
    .await
    .unwrap();
    eventually_sync("upgrade link installed", || {
        h.svc.registry.current(node.as_str()).is_some()
    })
    .await;
    assert_eq!(
        incarnation(),
        None,
        "bootstrap must not invent incarnation zero"
    );
    first.conn.close(
        None,
        steve_node_wire::close::GOODBYE,
        "compatible release ready",
    );
    eventually_sync("upgrade link detached", || {
        h.svc.registry.current(node.as_str()).is_none()
    })
    .await;
    let normal = dial(&h, &identity, &node, fake, 123).await.unwrap();
    eventually_sync("ordinary link ready", || {
        h.svc.fleet.remote(&node).ready_generation() == Some(normal.generation)
    })
    .await;
    assert_eq!(normal.generation, 2);
    assert_eq!(incarnation(), Some(123));
    assert!(
        !h.svc.fleet.remote(&node).is_reconciling(),
        "unknown incarnation is not a restart"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_link_failure_report_does_not_overwrite_newer_link_state() {
    use steve_node_wire::handshake;
    use steve_node_wire::tls;
    let h = Hub::start().await;
    let (id, node) = h.paired("u1").await;

    // Simulate an earlier in-flight handshake attempt whose failure arrives after a newer link.
    let stale_before_link = h.fleet.begin_link_attempt();

    // First report before connecting populates link_failure.
    let (mut sink, mut stream) = tls::connect(&h.ws_url(), &Trust::LoopbackPlaintext)
        .await
        .unwrap();
    handshake::report(
        &mut sink,
        &mut stream,
        &node,
        &id,
        Some(&h.svc.hub_id),
        "initial: failed",
    )
    .await
    .unwrap();
    assert_eq!(
        h.fleet
            .link_snapshot(node.as_str())
            .link_failure
            .map(|f| f.reason),
        Some("initial: failed".into())
    );

    // Connect: generation becoming Some immediately implies cleared link_failure and new proto.
    let link = dial(&h, &id, &node, FakeNode::new(node.as_str()), 1)
        .await
        .unwrap();
    eventually_sync("linked", || h.fleet.remote(&node).generation().is_some()).await;
    let linked_snap = h.fleet.link_snapshot(node.as_str());
    assert_eq!(linked_snap.link_failure, None);
    assert_eq!(h.fleet.offline(&node), None);
    assert_eq!(linked_snap.protocol, Some(PROTOCOL));

    // A wire failure report arriving while linked is discarded without `noted`, so the Node
    // does not suppress retries if the fault persists after the link drops.
    let (mut sink, mut stream) = tls::connect(&h.ws_url(), &Trust::LoopbackPlaintext)
        .await
        .unwrap();
    let live_err = handshake::report(
        &mut sink,
        &mut stream,
        &node,
        &id,
        Some(&h.svc.hub_id),
        "internal: arrived while linked",
    )
    .await
    .unwrap_err();
    assert_eq!(live_err.code, "offline", "{live_err}");
    assert_eq!(h.fleet.link_snapshot(node.as_str()).link_failure, None);
    assert_eq!(h.fleet.offline(&node), None);

    // After disconnecting, neither the discarded report nor a stale pre-link attempt surfaces.
    link.conn
        .close(None, steve_node_wire::close::GOODBYE, "test disconnect");
    eventually_sync("detached", || {
        h.svc.registry.current(node.as_str()).is_none()
            && h.fleet.remote(&node).generation().is_none()
    })
    .await;
    assert_eq!(h.fleet.link_snapshot(node.as_str()).link_failure, None);
    assert_eq!(h.fleet.offline(&node).as_deref(), Some("未连接"));
    assert_eq!(
        h.fleet
            .link_failed(&node, 200, "stale: predates newer link", stale_before_link),
        Err(steve_hub::nodes::LinkFailureDiscardReason::StaleAttempt)
    );
    assert_eq!(h.fleet.link_snapshot(node.as_str()).link_failure, None);
    assert_eq!(h.fleet.offline(&node).as_deref(), Some("未连接"));

    // Retrying the same report after the old link detaches is accepted and noted.
    let (mut sink, mut stream) = tls::connect(&h.ws_url(), &Trust::LoopbackPlaintext)
        .await
        .unwrap();
    handshake::report(
        &mut sink,
        &mut stream,
        &node,
        &id,
        Some(&h.svc.hub_id),
        "internal: arrived while linked",
    )
    .await
    .unwrap();
    assert_eq!(
        h.fleet
            .link_snapshot(node.as_str())
            .link_failure
            .map(|f| f.reason),
        Some("internal: arrived while linked".into())
    );
    assert_eq!(
        h.fleet.offline(&node).as_deref(),
        Some("internal: arrived while linked")
    );
}
