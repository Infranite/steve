//! Node-backed executor for project release steps ([`steve_core::ReleaseExecutor`]).
//!
//! Hub decides the exact command, explicit minimal contract environment, [`ExecutionPolicy`], and
//! wall-clock timeout; this adapter submits the step to the project's local Node through the
//! Hub-Node `node_commands` ledger (`release:<item_id>`) so execution is policy-enforced,
//! time-bounded, and at-most-once.

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use steve_core::{ReleaseExecOutcome, ReleaseExecRequest, ReleaseExecutor};
use steve_node_api::*;
use steve_store::StoreError;

use super::flow_cmd::{prepare_dir, resource_of};
use super::node_runtime::{LedgerEntry, is_transient_ledger_error};
use super::node_secrets::NodeSecrets;
use super::workspaces::{At, PlacementError, Subject, Workspaces};

/// Past the release command's own deadline, how long its final ledger receipt may take to arrive.
const ANSWER_GRACE: Duration = Duration::from_secs(60);

/// One-time secret reference ID for the release drain token delivered via `ExecSpec::secrets`.
const DRAIN_TOKEN_SECRET_ID: &str = "steve_drain_token";
/// Environment variable name under which the Node injects the one-time drain token.
const DRAIN_TOKEN_ENV_NAME: &str = "STEVE_DRAIN_TOKEN";

struct DrainTokenSecret(String);

impl steve_modules::vault::UseValues for DrainTokenSecret {
    fn value(
        &self,
        label: &str,
    ) -> steve_modules::vault::VaultResult<steve_modules::vault::secret::SecretBytes> {
        if label != DRAIN_TOKEN_SECRET_ID {
            return Err(steve_modules::ApiError::not_found("secret").into());
        }
        Ok(steve_modules::vault::secret::SecretBytes::new(
            self.0.as_bytes().to_vec(),
        ))
    }
}

/// Retires a release step's one-time secret grant when `run` returns or is cancelled.
struct SecretGrantGuard {
    secrets: Arc<NodeSecrets>,
    op: String,
}

impl Drop for SecretGrantGuard {
    fn drop(&mut self) {
        self.secrets.end(&self.op);
    }
}

pub struct NodeReleaseExecutor {
    workspaces: Arc<Workspaces>,
    secrets: Arc<NodeSecrets>,
}

impl NodeReleaseExecutor {
    pub fn new(workspaces: Arc<Workspaces>, secrets: Arc<NodeSecrets>) -> Arc<Self> {
        Arc::new(Self {
            workspaces,
            secrets,
        })
    }
}

#[async_trait]
impl ReleaseExecutor for NodeReleaseExecutor {
    async fn run(&self, req: ReleaseExecRequest) -> ReleaseExecOutcome {
        if let Err(e) = self.workspaces.refresh_roots() {
            return ReleaseExecOutcome::NotStarted {
                reason: e.to_string(),
            };
        }
        let placed = match self
            .workspaces
            .placement_of(Subject::Project(&req.project_id))
        {
            Ok(p) => p,
            Err(PlacementError::LocalOff) => {
                return ReleaseExecOutcome::NotStarted {
                    reason: "local Node is not running".into(),
                };
            }
            Err(PlacementError::Offline { .. }) => {
                return ReleaseExecOutcome::NotStarted {
                    reason: "target Node is offline".into(),
                };
            }
            Err(e) => {
                return ReleaseExecOutcome::NotStarted {
                    reason: e.to_string(),
                };
            }
        };
        // Release steps run unsandboxed with the Hub's loopback drain token and STEVE_HOME;
        // they may NEVER execute on a remote Node even if a `hub` project has a remote binding.
        if !self.workspaces.is_local_placement(&placed) {
            return ReleaseExecOutcome::NotStarted {
                reason: format!(
                    "release steps can only execute on the Hub's local Node (project resolved to remote node `{}`)",
                    placed.node_id
                ),
            };
        }
        let expected_local = match self.workspaces.hub_path(Path::new(&req.project_path)) {
            Ok(p) => p,
            Err(PlacementError::LocalOff) => {
                return ReleaseExecOutcome::NotStarted {
                    reason: "local Node is not running".into(),
                };
            }
            Err(PlacementError::Outside) => {
                return ReleaseExecOutcome::NotStarted {
                    reason: "approved release directory is outside the local Node roots".into(),
                };
            }
            Err(e) => {
                return ReleaseExecOutcome::NotStarted {
                    reason: e.to_string(),
                };
            }
        };
        if !self.workspaces.is_local_placement(&expected_local) || placed.at != expected_local.at {
            return ReleaseExecOutcome::NotStarted {
                reason:
                    "project placement directory does not match the approved release working directory"
                        .into(),
            };
        }
        let caps = match placed.node.probe(false).await {
            Ok(c) => c,
            Err(e) => {
                return ReleaseExecOutcome::NotStarted {
                    reason: format!("node probe failed: {e}"),
                };
            }
        };
        if !caps.supports_exec_policy_contract() {
            return ReleaseExecOutcome::NotStarted {
                reason: format!(
                    "node does not advertise required capability `{FEATURE_EXEC_POLICY_CONTRACT}`"
                ),
            };
        }
        let At::Root(dir) = placed.at.clone() else {
            return ReleaseExecOutcome::NotStarted {
                reason: "project directory is not inside any local Node root".into(),
            };
        };
        let workspace =
            match prepare_dir(&placed.node, resource_of(&req.project_id, &dir), dir).await {
                Ok(w) => w,
                Err(e) => return ReleaseExecOutcome::NotStarted { reason: e },
            };
        let deadline = steve_store::now() + req.timeout.as_millis() as i64;
        let has_drain_token = !req.drain_token.is_empty();
        let secrets = if has_drain_token {
            vec![SecretRef {
                id: DRAIN_TOKEN_SECRET_ID.into(),
                how: SecretDelivery::Env {
                    name: DRAIN_TOKEN_ENV_NAME.into(),
                },
            }]
        } else {
            vec![]
        };
        let spec = ExecSpec {
            workspace,
            command: req.command,
            cwd: None,
            policy: req.policy,
            limits: Limits {
                deadline: Timestamp(deadline),
                offline_until: Timestamp(deadline),
                max_output_bytes: req.max_output_bytes,
                max_tokens: None,
                max_cost: None,
            },
            env: req.env,
            secrets,
            unsandboxed: true,
            env_mode: ExecEnvMode::Minimal,
        };
        let op = derived_id("op_rel", &req.operation_id);
        let subject = format!("release:{}", req.item_id);
        let runtime = &placed.runtime;
        let _secret_guard = has_drain_token.then(|| SecretGrantGuard {
            secrets: self.secrets.clone(),
            op: op.clone(),
        });
        let submit_res = if has_drain_token {
            let values: Arc<dyn steve_modules::vault::UseValues> =
                Arc::new(DrainTokenSecret(req.drain_token));
            self.secrets.submit_push(
                &op,
                placed.node_id.clone(),
                vec![DRAIN_TOKEN_SECRET_ID.into()],
                values,
                || Ok(runtime.ledger(&op)?.is_none()),
                || runtime.submit(&op, &subject, "exec", spec),
            )
        } else {
            runtime.submit(&op, &subject, "exec", spec)
        };
        if let Err(e) = submit_res {
            match runtime.ledger(&op) {
                Ok(Some(l)) if l.subject == subject => {}
                Ok(_) => {
                    return ReleaseExecOutcome::NotStarted {
                        reason: e.to_string(),
                    };
                }
                Err(ledger_err) => {
                    return ReleaseExecOutcome::NotStarted {
                        reason: format!("{e}; ledger read failed: {ledger_err}"),
                    };
                }
            }
        }
        runtime
            .wait_ledger_until(&op, req.timeout + ANSWER_GRACE, |res| poll_ledger(res, &op))
            .await
            .unwrap_or_else(|| ReleaseExecOutcome::Unknown {
                reason: "timed out waiting for Node ledger receipt".into(),
            })
    }
}

fn poll_ledger(
    res: Result<Option<LedgerEntry>, StoreError>,
    op: &str,
) -> ControlFlow<ReleaseExecOutcome> {
    match res {
        Ok(Some(l)) if l.is_settled() => ControlFlow::Break(map_ledger(&l)),
        Ok(Some(_)) => ControlFlow::Continue(()),
        Ok(None) => ControlFlow::Break(ReleaseExecOutcome::Unknown {
            reason: format!("ledger entry `{op}` disappeared"),
        }),
        Err(e) if is_transient_ledger_error(&e) => {
            tracing::warn!("release exec {op}: {e}");
            ControlFlow::Continue(())
        }
        Err(e) => {
            tracing::error!("release exec {op}: permanent ledger read error: {e}");
            ControlFlow::Break(ReleaseExecOutcome::NotStarted {
                reason: e.to_string(),
            })
        }
    }
}

fn map_ledger(l: &LedgerEntry) -> ReleaseExecOutcome {
    if l.state == "rejected" {
        return ReleaseExecOutcome::NotStarted {
            reason: l
                .refusal
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| "refused by Node".into()),
        };
    }
    match l.receipt.as_ref().map(|r| &r.state) {
        Some(Observed::Finished {
            outcome: Outcome::TimedOut,
            result: Some(OperationResult::Exec(r)),
            ..
        }) => ReleaseExecOutcome::TimedOut {
            stdout: r.stdout.clone(),
            stderr: r.stderr.clone(),
            truncated: r.truncated,
        },
        Some(Observed::Finished {
            outcome: Outcome::TimedOut,
            ..
        }) => ReleaseExecOutcome::TimedOut {
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
        },
        Some(Observed::Finished {
            outcome: Outcome::Succeeded,
            result: Some(OperationResult::Exec(r)),
            ..
        }) => ReleaseExecOutcome::Exited {
            code: r.exit_code,
            stdout: r.stdout.clone(),
            stderr: r.stderr.clone(),
            truncated: r.truncated,
        },
        Some(Observed::Finished {
            outcome: Outcome::Failed,
            error: Some(e),
            ..
        }) => ReleaseExecOutcome::NotStarted {
            reason: e.to_string(),
        },
        Some(Observed::Finished {
            outcome: Outcome::Interrupted,
            ..
        }) => ReleaseExecOutcome::Unknown {
            reason: "release step interrupted before completion".into(),
        },
        Some(Observed::Unknown { reason, .. }) => ReleaseExecOutcome::Unknown {
            reason: reason.clone(),
        },
        _ => ReleaseExecOutcome::Unknown {
            reason: format!("ledger ended in state `{}`", l.state),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use steve_core::{
        RELEASE_OUTPUT_CAP_BYTES, ReleaseExecOutcome, ReleaseExecRequest, ReleaseExecutor,
        release_execution_policy,
    };
    use steve_node_api::testkit::FakeNode;
    use steve_node_api::*;
    use steve_store::Store;

    use super::NodeReleaseExecutor;
    use crate::wire::node_runtime::{NodeRuntime, Sink};
    use crate::wire::node_secrets::NodeSecrets;
    use crate::wire::node_tools::tests::Ends;
    use crate::wire::workspaces::{LocalFace, Workspaces};

    struct Harness {
        _tmp: tempfile::TempDir,
        root: std::path::PathBuf,
        node: Arc<steve_node::LocalNode>,
        runtime: Arc<NodeRuntime>,
        store: Store,
        secrets: Arc<NodeSecrets>,
        exec: Arc<NodeReleaseExecutor>,
    }

    fn setup(ceiling: steve_node::PolicyCeiling) -> Harness {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let store = Store::open(root.join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let node = Arc::new(
            steve_node::LocalNode::open(steve_node::NodeConfig {
                ceiling,
                node: NodeId::new("local").unwrap(),
                home: root.join("node"),
                acp: steve_acp::AcpConfig {
                    declared: Default::default(),
                    adapters: Default::default(),
                    node: "node".into(),
                    claude_executable: "/usr/bin/false".into(),
                    claude_config_dir: None,
                    steve_home: root.join("steve"),
                    codex_home: root.join("codex"),
                    user_home: root.clone(),
                    version: "test".into(),
                },
                roots: vec![],
                capacity: Capacity {
                    sessions: 0,
                    jobs: 0,
                    execs: 4,
                },
                storage: Default::default(),
            })
            .unwrap(),
        );
        let secrets = NodeSecrets::new();
        node.connect_secrets(secrets.for_node(NodeId::new("local").unwrap()));
        let runtime = NodeRuntime::new(store.clone(), node.clone(), Arc::new(Ends));
        node.connect(Arc::new(Sink(Arc::downgrade(&runtime))), None);
        runtime.start();
        let ws = Workspaces::new(
            store.clone(),
            Some(LocalFace {
                node: node.clone(),
                runtime: runtime.clone(),
            }),
            None,
            vec![],
        );
        Harness {
            _tmp: tmp,
            root,
            node,
            runtime,
            store,
            secrets: secrets.clone(),
            exec: NodeReleaseExecutor::new(ws, secrets),
        }
    }

    fn make_req(
        project_path: &std::path::Path,
        op_id: &str,
        command: &str,
        timeout: Duration,
    ) -> ReleaseExecRequest {
        ReleaseExecRequest {
            operation_id: op_id.into(),
            item_id: "ST-682".into(),
            project_id: "p1".into(),
            project_path: project_path.to_string_lossy().into_owned(),
            command: command.into(),
            display_command: command.into(),
            env: vec![
                (
                    "STEVE_REPO".into(),
                    project_path.to_string_lossy().into_owned(),
                ),
                (
                    "STEVE_HOME".into(),
                    project_path.to_string_lossy().into_owned(),
                ),
                ("STEVE_PORT".into(), "8440".into()),
                ("STEVE_RELEASE_OPERATION".into(), op_id.into()),
            ],
            drain_token: "tok-123".into(),
            policy: release_execution_policy(),
            timeout,
            max_output_bytes: RELEASE_OUTPUT_CAP_BYTES,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_exec_runs_through_ledger_with_minimal_env_and_no_parent_leak() {
        let h = setup(steve_node::PolicyCeiling::unlimited());
        let proj = h.root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        steve_store::testkit::hub::workspace_cases::seed_project(
            &h.store,
            "p1",
            "hub",
            proj.to_str().unwrap(),
        )
        .unwrap();

        let tok_file = proj.join("drain_token.out");
        let cmd = format!(
            "printf '%s' \"$STEVE_DRAIN_TOKEN\" > '{}' && env",
            tok_file.display()
        );
        let outcome = h
            .exec
            .run(make_req(&proj, "op_min_env", &cmd, Duration::from_secs(10)))
            .await;
        let ReleaseExecOutcome::Exited {
            code,
            stdout,
            truncated,
            ..
        } = outcome
        else {
            panic!("expected Exited, got {outcome:?}");
        };
        assert_eq!(code, Some(0));
        assert!(!truncated);
        assert_eq!(
            std::fs::read_to_string(&tok_file).unwrap(),
            "tok-123",
            "drain token must reach child via one-time secrets channel"
        );
        let keys: HashSet<&str> = stdout
            .lines()
            .filter_map(|l| l.split_once('=').map(|(k, _)| k))
            .collect();
        for required in [
            "STEVE_REPO",
            "STEVE_HOME",
            "STEVE_PORT",
            "STEVE_DRAIN_TOKEN",
            "STEVE_RELEASE_OPERATION",
        ] {
            assert!(keys.contains(required), "missing {required}; keys={keys:?}");
        }
        assert!(
            !keys.contains("CARGO_MANIFEST_DIR") && !keys.contains("CARGO_PKG_NAME"),
            "ambient Hub/parent process env leaked: {keys:?}"
        );

        let op = derived_id("op_rel", "op_min_env");
        let entry = h.runtime.ledger(&op).unwrap().expect("ledger entry");
        assert_eq!(entry.subject, "release:ST-682");
        assert_eq!(entry.state, "finished");
        let persisted = h
            .store
            .read(|r| steve_store::node_commands::record(r, &op, None))
            .unwrap()
            .expect("persisted command record");
        assert!(
            !persisted.request.to_string().contains("tok-123"),
            "drain token must never persist in plaintext in node_commands.request: {}",
            persisted.request
        );
        h.node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_exec_enforces_timeout_and_kills_process_group() {
        let h = setup(steve_node::PolicyCeiling::unlimited());
        let proj = h.root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        steve_store::testkit::hub::workspace_cases::seed_project(
            &h.store,
            "p1",
            "hub",
            proj.to_str().unwrap(),
        )
        .unwrap();
        let pid_file = proj.join("pgid");
        let cmd = format!(
            "/bin/sleep 30 & child=$!; printf '%s\\n' \"$$\" > '{}'; wait \"$child\"",
            pid_file.display()
        );
        let outcome = h
            .exec
            .run(make_req(
                &proj,
                "op_timeout",
                &cmd,
                Duration::from_millis(400),
            ))
            .await;
        assert!(
            matches!(outcome, ReleaseExecOutcome::TimedOut { .. }),
            "expected TimedOut, got {outcome:?}"
        );
        let pgid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let t0 = Instant::now();
        while unsafe { libc::kill(-pgid, 0) } == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "process group {pgid} survived timeout"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        h.node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_exec_fails_closed_when_node_lacks_exec_policy_contract() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let proj = root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let store = Store::open(root.join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::workspace_cases::seed_project(
            &store,
            "p1",
            "hub",
            proj.to_str().unwrap(),
        )
        .unwrap();
        // FakeNode advertises no `exec-policy-contract-v1` capability by default.
        let fake = FakeNode::new("local");
        let node_home = root.join("node");
        std::fs::create_dir_all(&node_home).unwrap();
        let host = crate::wire::host_node::ServiceNode::new(
            NodeId::new("local").unwrap(),
            fake.clone(),
            &node_home,
        );
        let runtime = NodeRuntime::new(store.clone(), fake, Arc::new(Ends));
        let ws = Workspaces::new(
            store,
            Some(LocalFace {
                node: host,
                runtime,
            }),
            None,
            vec![],
        );
        let exec = NodeReleaseExecutor::new(ws, NodeSecrets::new());
        let marker = proj.join("should-not-exist");
        let cmd = format!(": > '{}'", marker.display());
        let outcome = exec
            .run(make_req(&proj, "op_legacy", &cmd, Duration::from_secs(10)))
            .await;
        match outcome {
            ReleaseExecOutcome::NotStarted { reason } => {
                assert!(
                    reason.contains(FEATURE_EXEC_POLICY_CONTRACT),
                    "unexpected reason: {reason}"
                );
            }
            other => panic!("expected NotStarted, got {other:?}"),
        }
        assert!(!marker.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_exec_fails_closed_when_node_ceiling_forbids_full_access() {
        let ceiling = steve_node::PolicyCeiling {
            max_permissions: PermissionMode::Auto,
            exec: true,
            ..steve_node::PolicyCeiling::unlimited()
        };
        let h = setup(ceiling);
        let proj = h.root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        steve_store::testkit::hub::workspace_cases::seed_project(
            &h.store,
            "p1",
            "hub",
            proj.to_str().unwrap(),
        )
        .unwrap();
        let marker = proj.join("should-not-run");
        let cmd = format!(": > '{}'", marker.display());
        let outcome = h
            .exec
            .run(make_req(&proj, "op_ceiling", &cmd, Duration::from_secs(10)))
            .await;
        assert!(
            matches!(outcome, ReleaseExecOutcome::NotStarted { .. }),
            "expected NotStarted when ceiling forbids FullAccess, got {outcome:?}"
        );
        assert!(!marker.exists());
        h.node.shutdown().await;
    }

    struct QuietPeer;
    #[async_trait::async_trait]
    impl steve_node_wire::Handler for QuietPeer {
        async fn handle(&self, method: &str, _: serde_json::Value) -> ApiResult<serde_json::Value> {
            Err(steve_node_wire::conn::unsupported(method))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_exec_refuses_remote_bound_hub_project_without_submitting_ledger() {
        let h = setup(steve_node::PolicyCeiling::unlimited());
        let proj = h.root.join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        steve_store::testkit::hub::mutations::seed_users_for_a_remote_node_gets_only_work_of_a_workspace_its_pairer_owns(&h.store)
            .unwrap();
        steve_store::testkit::hub::workspace_cases::seed_project(
            &h.store,
            "p1",
            "hub",
            proj.to_str().unwrap(),
        )
        .unwrap();
        // Keep projects.device_id = "hub" while replacing the project_node_bindings row with an
        // active remote binding (`n_u`, `work/repo`), reproducing 943-B2.
        steve_store::testkit::hub::workspace_cases::set_project_binding_node(
            &h.store,
            "p1",
            "n_u",
            "work/repo",
        )
        .unwrap();

        let fleet = crate::nodes::NodeFleet::new(
            h.store.clone(),
            h.root.clone(),
            Some(Arc::new(Ends)),
            None,
        );
        let (hub_end, node_end) = steve_node_wire::testkit::pair();
        let hub_conn = steve_node_wire::Conn::spawn(
            hub_end.sink,
            hub_end.stream,
            1,
            Arc::new(QuietPeer),
            steve_node_wire::ConnOptions {
                side: "h",
                ..Default::default()
            },
        );
        let _peer_conn = steve_node_wire::Conn::spawn(
            node_end.sink,
            node_end.stream,
            1,
            Arc::new(QuietPeer),
            steve_node_wire::ConnOptions {
                side: "n",
                ..Default::default()
            },
        );
        assert!(
            fleet
                .remote(&NodeId::new("n_u").unwrap())
                .attach(hub_conn, false)
        );

        let ws = Workspaces::new(
            h.store.clone(),
            Some(LocalFace {
                node: h.node.clone(),
                runtime: h.runtime.clone(),
            }),
            Some(fleet),
            vec![],
        );
        // Confirm placement_of indeed routes p1 to the remote Node before calling NodeReleaseExecutor.
        let placed = ws
            .placement_of(crate::wire::workspaces::Subject::Project("p1"))
            .unwrap();
        assert_eq!(placed.node_id.as_str(), "n_u");

        let exec = NodeReleaseExecutor::new(ws, h.secrets.clone());
        let outcome = exec
            .run(make_req(
                &proj,
                "op_remote_b2",
                "echo should-not-run",
                Duration::from_secs(10),
            ))
            .await;
        match outcome {
            ReleaseExecOutcome::NotStarted { reason } => {
                assert!(
                    reason.contains("local Node") && reason.contains("n_u"),
                    "expected local-Node refusal mentioning n_u, got: {reason}"
                );
            }
            other => panic!("expected NotStarted for remote-bound hub project, got {other:?}"),
        }
        let op = derived_id("op_rel", "op_remote_b2");
        let ledger = h
            .store
            .read(|r| steve_store::node_commands::record(r, &op, None))
            .unwrap();
        assert!(
            ledger.is_none(),
            "must not submit any node_commands ledger row to a remote Node: {ledger:?}"
        );
        h.node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn release_exec_refuses_mismatched_approved_working_directory() {
        let h = setup(steve_node::PolicyCeiling::unlimited());
        let proj_a = h.root.join("proj_a");
        let proj_b = h.root.join("proj_b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();
        steve_store::testkit::hub::workspace_cases::seed_project(
            &h.store,
            "p1",
            "hub",
            proj_a.to_str().unwrap(),
        )
        .unwrap();
        steve_store::testkit::hub::workspace_cases::seed_project(
            &h.store,
            "p2",
            "hub",
            proj_b.to_str().unwrap(),
        )
        .unwrap();
        // Request claims approved working directory `proj_b` while `p1` is placed at `proj_a`.
        let outcome = h
            .exec
            .run(make_req(
                &proj_b,
                "op_dir_mismatch",
                "echo should-not-run",
                Duration::from_secs(10),
            ))
            .await;
        assert!(
            matches!(outcome, ReleaseExecOutcome::NotStarted { .. }),
            "expected NotStarted for mismatched directory, got {outcome:?}"
        );
        let op = derived_id("op_rel", "op_dir_mismatch");
        let ledger = h
            .store
            .read(|r| steve_store::node_commands::record(r, &op, None))
            .unwrap();
        assert!(ledger.is_none());
        h.node.shutdown().await;
    }
}
