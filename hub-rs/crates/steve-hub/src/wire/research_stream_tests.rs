use super::*;
use crate::wire::node_runtime::{NodeDomain, Sink};
use std::sync::atomic::AtomicBool;
use steve_core::thread::{Researcher, ResumeFrom};
use steve_node::{LocalNode, NodeConfig, Storage};
use steve_node_api::*;
use steve_store::Store;

struct Domain;
impl NodeDomain for Domain {
    fn turn_ended(&self, _: &str, _: Option<&str>, _: &str, _: Option<String>) {}
}

#[derive(Default)]
struct Seen {
    text: Mutex<Vec<String>>,
    stages: Mutex<Vec<ThreadResearchStage>>,
    thoughts: Mutex<Vec<(String, String, bool)>>,
    plans: Mutex<Vec<Vec<ThreadPlanEntry>>>,
    tools_running: Mutex<Vec<(String, String, String)>>,
    tools_done: Mutex<Vec<ToolSeen>>,
    subtasks: Mutex<Vec<ThreadSubtask>>,
}
impl ResearchSink for Seen {
    fn text(&self, text: &str) {
        self.text.lock().unwrap().push(text.into());
    }
    fn tool(&self, t: &ToolSeen) {
        self.tools_done.lock().unwrap().push(t.clone());
    }
    fn tool_running(&self, t: &ToolRunningSeen<'_>) {
        self.tools_running.lock().unwrap().push((
            t.name.into(),
            t.brief.into(),
            t.description.into(),
        ));
    }
    fn stage(&self, stage: ThreadResearchStage) {
        self.stages.lock().unwrap().push(stage);
    }
    fn thought(&self, id: &str, text: &str, done: bool) {
        self.thoughts
            .lock()
            .unwrap()
            .push((id.into(), text.into(), done));
    }
    fn plan(&self, entries: &[ThreadPlanEntry]) {
        self.plans.lock().unwrap().push(entries.to_vec());
    }
    fn subtask(&self, subtask: &ThreadSubtask) {
        self.subtasks.lock().unwrap().push(subtask.clone());
    }
}

struct Test {
    _dir: tempfile::TempDir,
    root: PathBuf,
    research: ResearchAdapter,
    runtime: Arc<NodeRuntime>,
    node: Arc<LocalNode>,
    store: Store,
}

impl Test {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let store =
            Store::open(root.join("steve.sqlite3"), steve_store::FnPublisher(|_| {})).unwrap();
        store.ensure_workspace().unwrap();
        let cfg = NodeConfig {
            ceiling: steve_node::PolicyCeiling::unlimited(),
            node: NodeId::new("hub").unwrap(),
            home: root.join("node"),
            acp: steve_acp::AcpConfig {
                declared: Default::default(),
                adapters: [(
                    "test-research".into(),
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/fixtures/research-acp.js"),
                )]
                .into_iter()
                .collect(),
                node: "node".into(),
                claude_executable: "unused".into(),
                claude_config_dir: None,
                steve_home: root.join("state"),
                codex_home: root.join("adapter-state"),
                user_home: root.clone(),
                version: "test".into(),
            },
            roots: vec![steve_node::Root {
                id: RootId::new("project").unwrap(),
                display: "project".into(),
                path: project.clone(),
                access: RootAccess::ReadOnly,
            }],
            capacity: Capacity {
                sessions: 0,
                jobs: 2,
                execs: 0,
            },
            storage: Storage::default(),
        };
        let node = Arc::new(LocalNode::open(cfg).unwrap());
        let mut research = steve_research::ResearchConfig::new(root.join("scratch"));
        research.home = root.clone();
        research.files_root = root.join("files");
        node.enable_research(research);
        let hub_research = crate::wire::research::policy::ResearchConfig::new();
        let runtime = NodeRuntime::new(store.clone(), node.clone(), Arc::new(Domain));
        node.connect(Arc::new(Sink(Arc::downgrade(&runtime))), None);
        runtime.start();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !runtime.is_reconciled() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        Self {
            _dir: dir,
            root: root.clone(),
            research: ResearchAdapter::new(
                hub_research,
                steve_core::repo::Db::new(store.clone()),
                root.join("data"),
            )
            .on_node(NodeResearch {
                runtime: runtime.clone(),
                roots: Arc::new(move || {
                    Ok(vec![steve_node_api::HostRoot {
                        id: RootId::new("project").unwrap(),
                        display: "project".into(),
                        path: project.clone(),
                        access: RootAccess::ReadOnly,
                    }])
                }),
            }),
            runtime,
            node,
            store,
        }
    }

    fn project(&self, device: &str) -> steve_core::repo::Project {
        sample_project(&self.root, device)
    }

    fn request(&self, run: &str, models: &[&str]) -> ResearchRequest {
        sample_request(&self.root, run, models)
    }

    fn specs(&self) -> Vec<JobSpec> {
        steve_store::testkit::hub::node_fixtures::job_specs(&self.store).unwrap()
    }

    async fn run(&self, q: ResearchRequest, sink: &Seen) -> ResearchOutcome {
        // This is a safety guard for real Node processes, not a response-latency assertion.
        // A fallback opens and reaps two ACP peers; allow busy CI scheduling without
        // retrying the run or changing its completion/order/content assertions.
        let limit = Duration::from_secs(60);
        let run = q.run.clone();
        match tokio::time::timeout(limit, self.research.research(q, sink)).await {
            Ok(out) => out,
            Err(_) => {
                let state =
                    steve_store::testkit::hub::node_fixtures::research_run_trace(&self.store, &run);
                let text = sink.text.lock().unwrap().clone();
                // Best-effort fixture cleanup, still bounded if the Node itself is stuck.
                // Dropping the timed-out future may already have requested cancellation.
                let cleanup = tokio::time::timeout(Duration::from_secs(5), self.close()).await;
                panic!(
                    "research {run} did not complete within {limit:?}; \
                     attempts (id,model,state,cancelled,outcome,command,state): {state:?}; \
                     received text: {text:?}; cleanup: {cleanup:?}"
                );
            }
        }
    }

    async fn close(&self) {
        self.runtime.stop("test finished");
        self.node.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn research_model_failure_falls_back_before_any_text_or_tools() {
    let t = Test::new().await;
    let seen = Seen::default();
    // Repeated quick adapter errors exercise exit/reap races before the next model starts.
    for n in 0..8 {
        let out = t
            .run(
                t.request(&format!("run-fallback-{n}"), &["unavailable", "ready"]),
                &seen,
            )
            .await;
        assert_eq!(out.end, RunEnd::Done, "{out:?}");
        assert_eq!(out.model.as_deref(), Some("ready"));
        assert_eq!(out.text, "answer");
    }
    assert_eq!(*seen.text.lock().unwrap(), vec!["answer"; 8]);
    assert_eq!(
        t.specs()
            .iter()
            .map(|s| s.run.choice.model.clone().unwrap())
            .collect::<Vec<_>>(),
        ["unavailable", "ready"].repeat(8)
    );
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_research_continuation_starts_fresh_with_the_whole_prompt() {
    let t = Test::new().await;
    let first = t
        .run(t.request("run-original", &["ready"]), &Seen::default())
        .await;
    assert_eq!(first.end, RunEnd::Done, "{first:?}");
    let mut q = t.request("run-followup", &["ready"]);
    q.history = vec![steve_core::gateway::Said {
        author: "steve".into(),
        text: first.text,
    }];
    q.resume = Some(ResumeFrom {
        run: "run-original".into(),
        session: first.session.unwrap(),
        harness: "test-research".into(),
        model: "ready".into(),
    });
    let out = t.run(q, &Seen::default()).await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    assert_eq!(out.text, "fresh answer with prior context");
    let specs = t.specs();
    assert_eq!(specs.len(), 3, "new, failed load, fresh");
    assert!(specs[0].run.continuation.is_none());
    assert_eq!(
        specs[1].run.continuation.as_ref().map(|c| c.as_str()),
        Some("expired-session")
    );
    assert!(specs[2].run.continuation.is_none());
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_readable_projects_do_not_block_local_research() {
    let t = Test::new().await;
    let mut q = t.request("run-remote", &["ready"]);
    q.readable.push(t.project("remote"));
    let out = t.run(q, &Seen::default()).await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    let specs = t.specs();
    let JobWork::Research(job) = &specs[0].work else {
        panic!("not research")
    };
    assert!(job.readable.is_empty(), "the cwd is already readable");
    assert!(job.cwd.is_some());
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_project_is_not_read_as_a_local_path() {
    let t = Test::new().await;
    let mut q = t.request("run-remote-project", &["ready"]);
    // Its path deliberately exists locally: device identity must still forbid that substitution.
    let mut remote = t.project("remote");
    remote.path = t.project("hub").path;
    q.project = Some(remote);
    let out = t.run(q, &Seen::default()).await;
    assert_eq!(out.end, RunEnd::Failed, "{out:?}");
    assert!(out.error.unwrap().contains("另一节点"));
    assert!(t.specs().is_empty());
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopped_runtime_returns_partial_research_and_persists_cancellation() {
    let t = Test::new().await;
    let seen = Seen::default();
    let pending = t.run(t.request("run-stop", &["slow"]), &seen);
    tokio::pin!(pending);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                out = &mut pending => panic!("ended before runtime stopped: {out:?}"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {
                    if !seen.text.lock().unwrap().is_empty() { break; }
                }
            }
        }
    })
    .await
    .unwrap();
    t.runtime.stop("test connection lost");
    let out = tokio::time::timeout(Duration::from_secs(3), &mut pending)
        .await
        .unwrap();
    assert_eq!(out.end, RunEnd::Failed, "{out:?}");
    assert!(out.text.starts_with("answer"));
    assert!(out.text.contains("Node 连接中断"));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let cancelled =
                steve_store::testkit::hub::node_fixtures::job_cancel_requested(&t.store).unwrap();
            if cancelled {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    t.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn research_streams_stage_thought_plan_and_enriched_tool_views() {
    let t = Test::new().await;
    let seen = Seen::default();
    let out = t.run(t.request("run-rich", &["rich"]), &seen).await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    assert_eq!(out.text, "rich answer");

    let stages = seen.stages.lock().unwrap().clone();
    assert!(
        stages.contains(&ThreadResearchStage::Submitted)
            && stages.contains(&ThreadResearchStage::Responding),
        "{stages:?}"
    );

    let plans = seen.plans.lock().unwrap().clone();
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].len(), 2);
    assert_eq!(plans[0][0].content, "Inspect repository");
    assert_eq!(plans[0][0].status, ThreadPlanStatus::InProgress);

    let thoughts = seen.thoughts.lock().unwrap().clone();
    assert!(
        thoughts
            .iter()
            .any(|(_, text, _)| text.contains("Checking main implementation")),
        "{thoughts:?}"
    );

    let running = seen.tools_running.lock().unwrap().clone();
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].1, "src/lib.rs");
    assert_eq!(running[0].2, "Read crate entrypoint");

    let done = seen.tools_done.lock().unwrap().clone();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].description, "Read crate entrypoint");
    assert!(
        done[0]
            .excerpt
            .as_deref()
            .is_some_and(|e| e.contains("pub fn run()")),
        "{done:?}"
    );
    assert!(done[0].step_started_at.is_some());

    t.close().await;
}

fn sample_project(root: &Path, device: &str) -> steve_core::repo::Project {
    steve_core::repo::Project {
        id: format!("project-{device}"),
        workspace_id: steve_store::WS.into(),
        name: device.into(),
        description: String::new(),
        device_id: device.into(),
        path: if device == "hub" {
            root.join("project").display().to_string()
        } else {
            "/remote/unavailable".into()
        },
        kind: "dir".into(),
        worktree: false,
        default_bot: None,
        release: None,
        archived: false,
        created: 1,
        updated: 1,
        remote_url: None,
        default_branch: None,
    }
}

fn sample_request(root: &Path, run: &str, models: &[&str]) -> ResearchRequest {
    ResearchRequest {
        run: run.into(),
        ws: steve_store::WS.into(),
        mid: "message".into(),
        user: None,
        full: false,
        brief: String::new(),
        question: "@wire-check".into(),
        history: vec![],
        main: steve_core::repo::Bot {
            specialties: vec![],
            id: "main".into(),
            workspace_id: steve_store::WS.into(),
            owner: None,
            name: "Steve".into(),
            role: String::new(),
            main: true,
            harness: "test-research".into(),
            model: None,
            rules: String::new(),
            accept_mode: String::new(),
            perm_mode: "plan".into(),
            enabled: true,
            revision: 1,
            updated: 1,
            persona: String::new(),
            proactive: 1,
            avatar: Default::default(),
            prompt: None,
            device: None,
            reasoning_effort: steve_types::ReasoningEffort::Default,
        },
        context: String::new(),
        project: Some(sample_project(root, "hub")),
        readable: vec![sample_project(root, "hub")],
        files: vec![],
        earlier_files: vec![],
        resume: None,
        stop: Arc::new(AtomicBool::new(false)),
        mcp: None,
        models: steve_core::models::Choice {
            harness: "test-research".into(),
            models: models.iter().map(|m| m.to_string()).collect(),
            effort: None,
        },
        ui: false,
    }
}

#[tokio::test]
async fn research_probe_failure_fails_explicitly_without_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let store = Store::open(root.join("steve.sqlite3"), steve_store::FnPublisher(|_| {})).unwrap();
    store.ensure_workspace().unwrap();
    let fake = steve_node_api::testkit::FakeNode::new("hub");
    fake.refuse_next("probe", Error::new(Code::Internal, "probe boom"));
    let runtime = NodeRuntime::new(store.clone(), fake, Arc::new(Domain));
    let adapter = ResearchAdapter::new(
        crate::wire::research::policy::ResearchConfig::new(),
        steve_core::repo::Db::new(store),
        root.join("data"),
    )
    .on_node(NodeResearch {
        runtime,
        roots: Arc::new(|| Ok(vec![])),
    });

    let out = adapter
        .research(
            sample_request(&root, "run-probe-err", &["ready"]),
            &Seen::default(),
        )
        .await;
    assert_eq!(out.end, RunEnd::Failed, "{out:?}");
    assert!(
        out.error
            .as_deref()
            .is_some_and(|e| e.contains("probe boom")),
        "expected probe error detail, got: {:?}",
        out.error
    );
}

#[tokio::test]
async fn research_filters_non_local_and_portable_projects_with_localized_errors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let store = Store::open(root.join("steve.sqlite3"), steve_store::FnPublisher(|_| {})).unwrap();
    store.ensure_workspace().unwrap();
    let fake = steve_node_api::testkit::FakeNode::new("hub");
    let runtime = NodeRuntime::new(store.clone(), fake, Arc::new(Domain));
    let adapter = ResearchAdapter::new(
        crate::wire::research::policy::ResearchConfig::new(),
        steve_core::repo::Db::new(store),
        root.join("data"),
    )
    .on_node(NodeResearch {
        runtime,
        roots: Arc::new(|| Ok(vec![])),
    });

    let mut req = sample_request(&root, "run-m1-filter", &["ready"]);
    let mut remote_proj = sample_project(&root, "n_remote");
    remote_proj.path = "/remote/only/repo".into();
    let mut portable_proj = sample_project(&root, "");
    portable_proj.path = String::new();
    portable_proj.remote_url = Some("https://example.invalid/repo.git".into());
    req.readable = vec![
        sample_project(&root, "hub"),
        remote_proj.clone(),
        portable_proj.clone(),
    ];
    req.project = Some(portable_proj.clone());

    let built = adapter.request(&req);
    assert!(built.cwd.is_none());
    assert_eq!(built.add_dirs, vec![root.join("project")]);

    let out_remote = {
        let mut r = req.clone();
        r.project = Some(remote_proj);
        steve_i18n::scope(steve_i18n::EN, adapter.research(r, &Seen::default())).await
    };
    assert_eq!(out_remote.end, RunEnd::Failed);
    assert_eq!(
        out_remote.error.as_deref(),
        Some(
            steve_i18n::scope(steve_i18n::EN, async {
                steve_i18n::t!("hub.research.remote_project_unreadable")
            })
            .await
            .as_str()
        )
    );

    let out_portable = {
        let mut r = req;
        r.project = Some(portable_proj);
        steve_i18n::scope(steve_i18n::ZH_CN, adapter.research(r, &Seen::default())).await
    };
    assert_eq!(out_portable.end, RunEnd::Failed);
    assert_eq!(
        out_portable.error.as_deref(),
        Some(
            steve_i18n::scope(steve_i18n::ZH_CN, async {
                steve_i18n::t!("hub.research.portable_git_no_local_dir")
            })
            .await
            .as_str()
        )
    );
}
