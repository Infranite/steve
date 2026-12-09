//! The same contract, directly against the fake Node and through the wire: receipts, errors and
//! events must come out identical.

mod common;

use std::sync::Arc;

use common::*;
use serde_json::json;
use steve_node_api::testkit::{FakeNode, RecordingSink, build::*};
use steve_node_api::*;
use steve_node_wire::RemoteSink;
use steve_node_wire::methods::{self, Lane};

fn op(s: &str) -> OperationId {
    OperationId::new(s).unwrap()
}

fn show<T: serde::Serialize>(r: &ApiResult<T>) -> String {
    match r {
        Ok(v) => format!("ok {}", serde_json::to_string(v).unwrap()),
        Err(e) => format!("err {}", serde_json::to_string(e).unwrap()),
    }
}

/// Runs one scenario through `n` (the fake itself, or a RemoteNode in front of it) and returns
/// everything it answered.
pub async fn contract(n: Arc<dyn Node>, fake: &FakeNode) -> Vec<String> {
    let mut out = vec![];
    out.push(show(
        &n.prepare_workspace(cmd("op_prep", prepare("item:s_1")))
            .await,
    ));
    out.push(show(
        &n.open_session(cmd("op_open", open("s_1", "n1"))).await,
    ));
    let t1 = cmd("op_t1", turn_on("n1", "s_1", "t_1", "a_1", "hi"));
    out.push(show(&n.start_turn(t1.clone()).await));
    // a resend: the same receipt, nothing new runs
    out.push(show(&n.start_turn(t1.clone()).await));
    // another attempt while one runs: busy
    out.push(show(
        &n.start_turn(cmd("op_t2", turn_on("n1", "s_1", "t_1", "a_2", "hi")))
            .await,
    ));
    // the same attempt under another operation: conflict
    out.push(show(
        &n.start_turn(cmd("op_t3", turn_on("n1", "s_1", "t_1", "a_1", "hi")))
            .await,
    ));
    // past its window: stale
    let mut late = cmd("op_late", turn_on("n1", "s_1", "t_9", "a_9", "x"));
    late.issued_at = Timestamp(10);
    late.accept_before = Timestamp(20);
    out.push(show(&n.start_turn(late).await));
    out.push(show(&n.session(SessionId::new("s_1").unwrap()).await));
    out.push(show(&n.session(SessionId::new("nope").unwrap()).await));
    // a permission the harness raised, answered wrong then right
    let exec = exec_turn("s_1", "t_1", "a_1");
    let req = permission("p_1", exec.clone(), "git push");
    fake.ask_permission(req.clone()).await.unwrap();
    let mut wrong = answer(&req, PermissionDecision::AllowOnce);
    wrong.action_digest = Digest::sha256(b"else");
    out.push(show(&n.resolve_permission(cmd("op_w", wrong)).await));
    out.push(show(
        &n.resolve_permission(cmd("op_r", answer(&req, PermissionDecision::AllowOnce)))
            .await,
    ));
    out.push(show(&n.operation(op("op_t1")).await));
    out.push(show(&n.operation(op("op_never")).await));
    out.push(show(
        &n.snapshot(PageRequest {
            cursor: None,
            limit: 10,
        })
        .await,
    ));
    let heads = n.streams().await.unwrap();
    out.push(serde_json::to_string(&heads).unwrap());
    let from = Watermark {
        stream: heads[0].stream.clone(),
        epoch: heads[0].epoch.clone(),
        seq: heads[0].acknowledged,
    };
    let batch = n.replay(from.clone(), 1 << 20).await;
    out.push(show(&batch));
    out.push(show(&n.replay(from.clone(), 10).await));
    let sink = RecordingSink::default();
    let ack = match batch {
        Ok(b) if !b.events.is_empty() => sink.commit(b).await.unwrap(),
        _ => EventAck::default(),
    };
    out.push(show(&n.acknowledge(ack).await));
    let mut zero = from;
    zero.seq = 0;
    out.push(show(&n.replay(zero, 1 << 20).await));
    out.push(show(
        &n.cancel(cmd(
            "op_c",
            Cancel {
                target: op("op_t1"),
                reason: "user".into(),
                mode: CancelMode::Immediate,
            },
        ))
        .await,
    ));
    out.push(show(
        &n.history(PageRequest {
            cursor: None,
            limit: 5,
        })
        .await,
    ));
    fake.finish(&exec, done()).await.unwrap();
    out.push(show(&n.operation(op("op_t1")).await));
    out.push(show(
        &n.release_session(cmd("op_rel", SessionId::new("s_1").unwrap()))
            .await,
    ));
    out
}

#[tokio::test]
async fn the_wire_answers_exactly_like_the_node() {
    let direct = FakeNode::new("n1");
    let direct_sink = Arc::new(RecordingSink::default());
    direct.connect(direct_sink.clone());
    let a = contract(direct.clone(), &direct).await;

    let fake = FakeNode::new("n1");
    let w = wire(fake.clone(), 1);
    fake.connect(Arc::new(RemoteSink(w.link.clone())));
    let b = contract(w.remote.clone(), &fake).await;
    assert_eq!(a.len(), b.len());
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        assert_eq!(x, y, "step {i}");
    }
    // the events went Node → Hub over the same link, identical
    assert_eq!(direct_sink.kinds(), w.sink.kinds());
    assert!(
        w.sink.kinds().contains(&"permission_requested".to_string()),
        "{:?}",
        w.sink.kinds()
    );
    assert_eq!(direct.log(), fake.log());
    // the digest the Node keeps is the one the Hub computed: the payload went verbatim
    let t1 = cmd("op_t1", turn_on("n1", "s_1", "t_1", "a_1", "hi"));
    let snap = fake
        .snapshot(PageRequest {
            cursor: None,
            limit: 50,
        })
        .await
        .unwrap();
    let e = snap
        .entries
        .iter()
        .find(|e| e.receipt.operation == op("op_t1"))
        .unwrap();
    assert_eq!(e.digest, t1.digest(&e.method).unwrap());
}

#[tokio::test]
async fn unknown_methods_are_unsupported_and_the_link_stays() {
    let fake = FakeNode::new("n1");
    let w = wire(fake.clone(), 1);
    let e = w
        .hub_conn
        .call_with(
            "frobnicate",
            json!({}),
            Lane::Control,
            std::time::Duration::from_secs(5),
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unsupported);
    // a Node→Hub method sent to the Node is unknown there too
    let e = w
        .hub_conn
        .call("events.commit", json!({"events": []}), None)
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unsupported);
    assert!(w.remote.probe(false).await.is_ok(), "still up");
}

#[tokio::test]
async fn a_node_without_harness_updates_refuses_a_remote_upgrade() {
    let fake = FakeNode::new("n1");
    let w = wire(fake.clone(), 1);
    assert_eq!(
        w.remote.harness_updates(false).await.unwrap_err().code,
        Code::Unsupported
    );
    let c = Command {
        id: op("optional_upgrade"),
        issued_at: Timestamp(1),
        accept_before: Timestamp(i64::MAX),
        grant: GrantId::new("owner").unwrap(),
        body: UpgradeHarness {
            harness: "fixture".into(),
            versions: std::collections::BTreeMap::from([("adapter".into(), "2.0.0".into())]),
            self_update: Vec::new(),
        },
    };
    let error = w.remote.upgrade_harness(c).await.unwrap_err();
    assert_eq!(error.code, Code::Unsupported);
    assert!(error.safe_detail.contains("harness updates unsupported"));
    assert_eq!(
        fake.operation(op("optional_upgrade"))
            .await
            .unwrap_err()
            .code,
        Code::Invalid
    );
}

#[tokio::test]
async fn every_method_is_served() {
    // each table entry reaches its port: nothing answers "unknown method"
    let fake = FakeNode::new("n1");
    let w = wire(fake.clone(), 1);
    for s in steve_node_wire::methods::ALL {
        let conn = match s.dir {
            steve_node_wire::methods::Dir::HubToNode => &w.hub_conn,
            steve_node_wire::methods::Dir::NodeToHub => &w.node_conn,
        };
        let r = conn.call(s.name, json!(null), None).await;
        if let Err(e) = r {
            assert!(
                !e.safe_detail.contains("unknown method"),
                "{} is not served: {e}",
                s.name
            );
        }
    }
}

#[tokio::test]
async fn remote_capacity_for_jobs_and_execs_is_zero() {
    let fake = FakeNode::new("n1");
    let w = wire(fake.clone(), 1);
    let c = w.remote.probe(false).await.unwrap();
    assert_eq!((c.capacity.jobs, c.capacity.execs), (0, 0));
}

#[tokio::test]
async fn live_capacity_round_trips_and_reports_the_executor_value() {
    let fake = FakeNode::new("n1");
    let w = wire(fake.clone(), 1);
    for limit in [32, 64, 1, 256] {
        w.remote.set_session_capacity(limit).await.unwrap();
        w.remote.set_session_capacity(limit).await.unwrap(); // idempotent retry
        assert_eq!(fake.probe(false).await.unwrap().capacity.sessions, limit);
        assert_eq!(
            w.remote.probe(false).await.unwrap().capacity.sessions,
            limit
        );
    }
    assert_eq!(
        w.remote.set_session_capacity(0).await.unwrap_err().code,
        Code::Invalid
    );
    assert_eq!(w.remote.probe(false).await.unwrap().capacity.sessions, 256);
}

#[tokio::test]
async fn controlled_install_serves_both_remote_and_colocated_nodes_over_the_new_face() {
    let fake = FakeNode::new("n1");
    let w = wire(fake, 1);
    let command = cmd(
        "install_pi",
        InstallHarness {
            harness: "pi".into(),
        },
    );
    // A separate Node reaches the Node's own `install_harness` face (where `LocalNode` enforces
    // its local execution policy ceiling), rather than rejecting before the wire or falling back
    // to filesystem operations on the Hub.
    let error = w.remote.install_harness(command.clone()).await.unwrap_err();
    assert_eq!(error.code, Code::Unsupported);
    assert!(
        error
            .safe_detail
            .contains("controlled harness installation unsupported")
    );
    w.remote.set_colocated(true);
    let error = w.remote.install_harness(command).await.unwrap_err();
    assert_eq!(error.code, Code::Unsupported);
    assert!(
        error
            .safe_detail
            .contains("controlled harness installation unsupported")
    );
}

#[tokio::test]
async fn component_integrity_and_other_installation_evidence_survive_the_wire() {
    let fake = FakeNode::new("n1");
    let mut harnesses = fake.probe(false).await.unwrap().harnesses;
    let component: HarnessComponent = serde_json::from_value(json!({
        "id":"adapter", "name":"ACP", "package":"example",
        "status":"unknown", "detected":{"path":"/opt/example/bin/agent","version":"1.2.3"}
    }))
    .unwrap();
    harnesses[0].setup = Some(HarnessSetup {
        state: SetupState::Ready,
        components: vec![component.clone()],
        can_install: false,
        blocked_reason: None,
        reason: None,
        help: None,
        error: None,
    });
    fake.set_harnesses(harnesses);
    let w = wire(fake, 1);
    let result = w.remote.probe(false).await.unwrap();
    assert_eq!(
        result.harnesses[0].setup.as_ref().unwrap().components,
        vec![component]
    );
}

#[tokio::test]
async fn an_upgrade_is_staged_switched_and_asked_about_over_the_link() {
    let fake = FakeNode::new("n1");
    fake.set_build(Some(BuildIdentity {
        version: "1.0.0".into(),
        commit: "a".repeat(40),
        target: "aarch64-apple-darwin".into(),
    }));
    let w = wire(fake.clone(), 1);
    let op = OperationId::new("nup_1").unwrap();
    // a node that does not say it can is told so, nothing staged
    let ask = NodeUpgrade {
        operation: op.clone(),
        build: BuildIdentity {
            version: "2.0.0".into(),
            commit: "b".repeat(40),
            target: "aarch64-apple-darwin".into(),
        },
        artifact: ArtifactId::new("node-upgrade.nup_1").unwrap(),
        size: 10,
        sha256: "0".repeat(64),
        health_secs: 60,
    };
    assert_eq!(
        w.remote.upgrade_stage(ask.clone()).await.unwrap_err().code,
        Code::Unsupported
    );
    fake.set_upgradable(true);
    assert_eq!(
        w.remote.upgrade_stage(ask.clone()).await.unwrap().phase,
        "staged"
    );
    // the same operation again answers its state
    assert_eq!(w.remote.upgrade_stage(ask).await.unwrap().phase, "staged");
    let s = w
        .remote
        .upgrade_switch(UpgradeSwitch {
            operation: op.clone(),
            abandon: false,
            force: false,
        })
        .await
        .unwrap();
    assert_eq!(s.phase, "succeeded");
    assert_eq!(
        w.remote.upgrade_status(op).await.unwrap().phase,
        "succeeded"
    );
    assert_eq!(
        w.remote.probe_build().await.unwrap().build.unwrap().version,
        "2.0.0"
    );
}

/// G2: what machine a Node is crosses the link as the Node says it (`node.host`).
#[tokio::test]
async fn host_crosses_the_link() {
    let fake = FakeNode::new("n1");
    let w = wire(fake.clone(), 1);
    let h = w.remote.host().await.unwrap();
    assert_eq!(h, fake.host().await.unwrap());
    assert_eq!(h.hostname.as_deref(), Some("Studio Mac"));
    assert_eq!((h.os.as_str(), h.arch.as_str()), ("macos", "aarch64"));
}

/// A removal is begun, confirmed and asked about over the link (`node.remove*`); a Node that does
/// not say it can is told so and nothing is begun.
#[tokio::test]
async fn a_removal_is_begun_confirmed_and_asked_about_over_the_link() {
    let fake = FakeNode::new("n1");
    let w = wire(fake.clone(), 1);
    let op = OperationId::new("nrm_1").unwrap();
    let ask = NodeRemove {
        operation: op.clone(),
        grace_secs: 60,
    };
    assert_eq!(
        w.remote.remove_begin(ask.clone()).await.unwrap_err().code,
        Code::Unsupported
    );
    assert!(fake.removal_calls().is_empty());
    fake.set_features(vec![FEATURE_NODE_REMOVE.into()]);
    assert_eq!(
        w.remote.remove_begin(ask.clone()).await.unwrap().phase,
        "ready"
    );
    // the same operation again answers its state
    assert_eq!(w.remote.remove_begin(ask).await.unwrap().phase, "ready");
    let s = w
        .remote
        .remove_commit(RemoveCommit {
            operation: op.clone(),
            abandon: false,
        })
        .await
        .unwrap();
    assert_eq!(s.phase, "removing");
    assert_eq!(
        w.remote.remove_status(op.clone()).await.unwrap().phase,
        "removing"
    );
    assert_eq!(
        fake.removal_calls(),
        vec![("begin", op.clone()), ("commit", op.clone())]
    );
}

/// Security: a paired remote Node (`NodeServer::new`) refuses every host, disk-housekeeping,
/// project-setup, and stdio-MCP RPC even when a compromised Hub sends raw wire frames directly.
#[tokio::test]
async fn remote_node_server_refuses_all_host_disk_and_mcp_rpcs() {
    let fake = FakeNode::new("n_remote");
    let w = wire(fake, 1);
    for method in [
        methods::HOST_BROWSE_DIR,
        methods::HOST_DESCRIBE_DIR,
        methods::HOST_REGISTER_ROOT,
        methods::HOST_UNREGISTER_ROOT,
        methods::HOST_PATH_CHECK,
        methods::HOST_PROJECT_SETUP_PREVIEW,
        methods::HOST_PROJECT_SETUP_START,
        methods::HOST_PROJECT_SETUP_STATUS,
        methods::WORKSPACE_DISK_INSPECT,
        methods::WORKSPACE_DISK_RECLAIM,
        methods::MCP_STDIO_LIST,
        methods::MCP_STDIO_CALL,
        methods::MCP_STDIO_SWEEP,
    ] {
        let err = w
            .hub_conn
            .call(method, json!({}), None)
            .await
            .expect_err(&format!("{method} must be refused on remote NodeServer"));
        assert_eq!(
            err.code,
            Code::Forbidden,
            "{method} expected Forbidden, got {err}"
        );
    }
}

/// N4: `Discovery::cached_capabilities()` returns the live link generation's probed capabilities
/// in O(1) without sending repeat `harness.probe` RPCs on every model/research preflight.
#[tokio::test]
async fn discovery_cached_capabilities_avoids_repeat_probe_rpcs() {
    let fake = FakeNode::new("n_cached");
    let w = wire(fake, 1);
    let disc: &dyn Discovery = &*w.remote;
    assert!(
        disc.cached_capabilities().is_none(),
        "uncached before first probe"
    );
    let probed = disc.probe(false).await.unwrap();
    let cached = disc
        .cached_capabilities()
        .expect("cached immediately after initial probe");
    assert_eq!(cached.node, probed.node);
    assert_eq!(cached.version, probed.version);
    assert_eq!(cached.capacity.jobs, probed.capacity.jobs);
    assert_eq!(cached.features, probed.features);
    // Closing the link invalidates the cached generation so stale capabilities are never served.
    w.hub_conn.close(None, 1000, "closed");
    assert!(
        disc.cached_capabilities().is_none(),
        "closed link must not return stale cached capabilities"
    );
}

#[tokio::test]
async fn ordinary_upgrade_status_preserves_structured_failure_when_advertised() {
    let fake = FakeNode::new("n_up_status");
    let op = OperationId::new("nup_wire_1").unwrap();
    let mut failure = NodeUpgradeFailure::new(
        NodeUpgradeStep::Staging,
        NodeUpgradeFailureCode::DownloadStall,
        false,
    );
    failure.path = Some(NodeUpgradeTransferPath::Http);
    failure.offset = Some(4096);
    failure.total = Some(8192);
    failure.duration_ms = Some(600_000);
    let expected = NodeUpgradeState {
        operation: op.clone(),
        phase: "failed".into(),
        version: "2.0.0".into(),
        previous: Some("1.0.0".into()),
        error: Some("download stalled at byte 4096".into()),
        failure: Some(failure.clone()),
        updated: Timestamp(12345),
    };
    fake.set_upgrade_state(expected.clone());

    // Without the feature flag, Hub falls back to frozen upgrade_v1 (strips failure).
    let w_v1 = wire(fake.clone(), 1);
    let v1_state = w_v1.remote.upgrade_status(op.clone()).await.unwrap();
    assert_eq!(v1_state.phase, "failed");
    assert_eq!(v1_state.failure, None);

    // With FEATURE_NODE_UPGRADE_STATUS advertised, ordinary mode preserves structured failure.
    fake.set_features(vec![FEATURE_NODE_UPGRADE_STATUS.into()]);
    let w_v2 = wire(fake, 2);
    let v2_state = w_v2.remote.upgrade_status(op).await.unwrap();
    assert_eq!(v2_state, expected);
}

#[tokio::test]
async fn project_ops_gate_toggles_live_and_keeps_host_only_rpcs_forbidden() {
    use std::sync::atomic::{AtomicBool, Ordering};

    assert_eq!(
        methods::spec(methods::HOST_REGISTER_ROOT).unwrap().class,
        methods::Class::Command
    );
    assert_eq!(
        methods::spec(methods::HOST_UNREGISTER_ROOT).unwrap().class,
        methods::Class::Command
    );

    let fake = FakeNode::new("n_live_gate");
    fake.set_features(vec![FEATURE_REMOTE_PROJECT_OPS.into()]);
    let allow = Arc::new(AtomicBool::new(true));
    let gate_flag = allow.clone();
    let w = wire_project_ops_gate(fake.clone(), 1, move || gate_flag.load(Ordering::Acquire));

    let reg = w
        .remote
        .register_root(RegisterRootRequest {
            path: "/srv/repos/live".into(),
            display: "live".into(),
        })
        .await
        .expect("register_root allowed while gate is true");
    assert_eq!(reg.canonical_path, "/srv/repos/live");

    // Host-only RPCs stay strictly Forbidden even when project_ops gate is true.
    for method in [
        methods::HOST_PATH_CHECK,
        methods::WORKSPACE_DISK_INSPECT,
        methods::WORKSPACE_DISK_RECLAIM,
        methods::MCP_STDIO_LIST,
        methods::MCP_STDIO_CALL,
        methods::MCP_STDIO_SWEEP,
    ] {
        let err = w
            .hub_conn
            .call(method, json!({}), None)
            .await
            .expect_err(&format!("{method} must stay Forbidden"));
        assert_eq!(err.code, Code::Forbidden);
    }

    // Live policy hot-revoke disables project ops on the existing connection immediately.
    allow.store(false, Ordering::Release);
    assert_eq!(
        w.remote
            .browse_dir(BrowseDirRequest {
                path: "/srv/repos".into(),
            })
            .await
            .unwrap_err()
            .code,
        Code::Forbidden
    );
    assert_eq!(
        w.remote
            .register_root(RegisterRootRequest {
                path: "/srv/repos/live2".into(),
                display: "live2".into(),
            })
            .await
            .unwrap_err()
            .code,
        Code::Forbidden
    );
    assert_eq!(
        w.remote
            .unregister_root(UnregisterRootRequest {
                path: "/srv/repos/live".into(),
            })
            .await
            .unwrap_err()
            .code,
        Code::Forbidden
    );

    // Re-enabling exec restores project ops on the same link without reconnect.
    allow.store(true, Ordering::Release);
    assert!(
        w.remote
            .unregister_root(UnregisterRootRequest {
                path: "/srv/repos/live".into(),
            })
            .await
            .expect("unregister_root restored after gate flips true")
            .removed
    );
}

#[tokio::test]
async fn repo_access_check_is_capability_gated_and_round_trips_over_wire() {
    let fake = FakeNode::new("n_repo_access");
    let w = wire(fake.clone(), 1);
    let req = CheckRepoAccessRequest {
        target: RepoAccessTarget::Directory {
            path: "/srv/repos/demo".into(),
            require_git: true,
        },
    };
    // Without FEATURE_REPO_ACCESS_CHECK, RemoteNode fails closed with Unsupported without calling the peer.
    let err = w
        .remote
        .check_repo_access(req.clone())
        .await
        .expect_err("older node without capability must fail closed");
    assert_eq!(err.code, Code::Unsupported);

    // Once advertised on a fresh link, check_repo_access round-trips cleanly.
    fake.set_features(vec![FEATURE_REPO_ACCESS_CHECK.into()]);
    let w2 = wire(fake.clone(), 2);
    let resp = w2
        .remote
        .check_repo_access(req)
        .await
        .expect("verified directory access");
    assert_eq!(resp.outcome, RepoAccessOutcome::Verified);
    assert_eq!(resp.resolved_path.as_deref(), Some("/srv/repos/demo"));
    assert!(resp.is_git);

    // Custom denial outcome round-trips verbatim.
    fake.set_repo_access_handler(|_| {
        Ok(CheckRepoAccessResponse::denied(
            RepoAccessFailureCode::AuthFailed,
            "authentication required",
        ))
    });
    let denied = w2
        .remote
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::RemoteGit {
                remote_url: "https://github.com/org/private.git".into(),
                branch: Some("main".into()),
            },
        })
        .await
        .expect("denied response");
    assert_eq!(denied.outcome, RepoAccessOutcome::Denied);
    assert_eq!(denied.reason, Some(RepoAccessFailureCode::AuthFailed));
    assert_eq!(denied.detail.as_deref(), Some("authentication required"));
}

#[tokio::test]
async fn remote_git_prepare_workspace_is_capability_gated_fail_closed() {
    let fake = FakeNode::new("n_remote_git");
    let w = wire(fake.clone(), 1);
    let prepare_cmd = cmd(
        "op_remote_git_1",
        Prepare {
            resource: "item:it_remote_git".into(),
            kind: PrepareKind::RemoteGit {
                remote_url: "https://github.com/org/repo.git".into(),
                branch: "steve/it_remote_git".into(),
                base: Some("main".into()),
            },
        },
    );
    // Node without FEATURE_REMOTE_GIT_WORKSPACE fails closed before wire send.
    let err = w
        .remote
        .prepare_workspace(prepare_cmd.clone())
        .await
        .expect_err("node without capability must fail closed for RemoteGit");
    assert_eq!(err.code, Code::Unsupported);

    // Once FEATURE_REMOTE_GIT_WORKSPACE is advertised, prepare_workspace succeeds over wire.
    fake.set_features(vec![FEATURE_REMOTE_GIT_WORKSPACE.into()]);
    let w2 = wire(fake.clone(), 2);
    let receipt = w2
        .remote
        .prepare_workspace(prepare_cmd)
        .await
        .expect("capable node accepts RemoteGit prepare");
    match receipt.state {
        Observed::Finished {
            outcome: Outcome::Succeeded,
            result: Some(OperationResult::Workspace(view)),
            ..
        } => {
            assert_eq!(view.branch.as_deref(), Some("steve/it_remote_git"));
            assert!(view.usable);
        }
        other => panic!("unexpected receipt state: {other:?}"),
    }
}
