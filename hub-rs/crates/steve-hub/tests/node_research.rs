//! Inline research as jobs on the local Node (N0d-9): a run's attempts as research jobs on a
//! scripted ACP adapter (`steve-node`'s research-script.mjs, no model): the outcome, drafts, tool
//! rows, statistics row and audit; a follow-up continues the session; admission, the stop button
//! and shutdown; Steve's research tools answer a research job only, and only while its run is
//! running; and nothing runs without the Node or outside its roots.
#![cfg(unix)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use steve_runtime::testkit::eventually_sync;
use steve_store::testkit::hub::node_checks;

use serde_json::{Value, json};
use steve_core::thread::{
    ResearchRequest, ResearchSink, Researcher, ResumeFrom, RunEnd, ToolRunningSeen, ToolSeen,
};
use steve_hub::wire::node_files::NodeFiles;
use steve_hub::wire::node_runtime::{NodeDomain, NodeRuntime, Sink};
use steve_hub::wire::node_tools::{NodeTools, Service};
use steve_hub::wire::research::{NodeResearch, ResearchAdapter};
use steve_node_api::*;
use steve_store::{FnPublisher, Store};

/// The offer line of the scripted answers.
const OFFER: &str = "OFFER: {\"title\":\"实现 add\",\"goal\":\"让 add 返回和\"}";

struct NoDomain;
impl NodeDomain for NoDomain {
    fn turn_ended(&self, _: &str, _: Option<&str>, _: &str, _: Option<String>) {}
}

/// Steve's tools as a stand-in: a research tool answers, a session's tool exists too.
struct Tools;
#[async_trait::async_trait]
impl Service for Tools {
    fn catalog(&self) -> Vec<ToolDescriptor> {
        vec![ToolDescriptor {
            name: "steve_update".into(),
            description: "write".into(),
            input_schema: json!({"type": "object"}),
            read_only: false,
            annotations: serde_json::Value::Null,
        }]
    }
    async fn call(&self, _: steve_store::Session, _: &str, _: Value) -> Result<String, String> {
        Ok("session tool".into())
    }
    async fn research_catalog(&self, _: &steve_store::ThreadTask) -> Vec<ToolDescriptor> {
        steve_hub::wire::research_mcp::descriptors()
    }
    async fn research_call(
        &self,
        run: steve_store::ThreadTask,
        name: &str,
        _: Value,
    ) -> Result<String, String> {
        Ok(format!("{name} for {}", run.id))
    }
}

#[derive(Default)]
struct Seen {
    text: Mutex<Vec<String>>,
    tools: Mutex<Vec<ToolSeen>>,
    /// calls that began: (name, kind, brief)
    running: Mutex<Vec<(String, String, String)>>,
}
impl ResearchSink for Seen {
    fn text(&self, t: &str) {
        self.text.lock().unwrap().push(t.into());
    }
    fn tool(&self, t: &ToolSeen) {
        self.tools.lock().unwrap().push(t.clone());
    }
    fn tool_running(&self, t: &ToolRunningSeen<'_>) {
        self.running
            .lock()
            .unwrap()
            .push((t.name.into(), t.kind.into(), t.brief.into()));
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The research statistics rows, without ids, times and durations.
fn rows(store: &Store) -> Vec<Value> {
    steve_store::testkit::hub::node_usage::research_rows(store).unwrap()
}

/// The shared files: the project and the scripted adapter.
struct World {
    _dir: tempfile::TempDir,
    root: PathBuf,
    proj: PathBuf,
    log: PathBuf,
    adapter: PathBuf,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let proj = root.join("proj");
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::write(proj.join("src/lib.rs"), "fn add() {}\n").unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        let log = root.join("fake");
        let adapter = root.join("adapter.sh");
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../steve-node/tests/research-script.mjs");
        std::fs::write(
            &adapter,
            format!(
                "#!/bin/sh\nexport FAKE_RESEARCH_LOG='{}'\nexec node '{}'\n",
                log.display(),
                script.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
        World {
            _dir: dir,
            root,
            proj,
            log,
            adapter,
        }
    }

    fn read(&self, what: &str) -> String {
        std::fs::read_to_string(format!("{}.{what}", self.log.display())).unwrap_or_default()
    }

    fn spawns(&self) -> usize {
        self.read("spawns").lines().count()
    }

    fn reset(&self) {
        for what in ["spawns", "config", "prompt", "pid", "load", "new"] {
            let _ = std::fs::remove_file(format!("{}.{what}", self.log.display()));
        }
    }

    /// The text of the last prompt.
    fn prompt(&self) -> String {
        let v: Value = serde_json::from_str(&self.read("prompt")).unwrap_or(Value::Null);
        v[0]["text"].as_str().unwrap_or_default().to_string()
    }

    async fn pid(&self) -> i32 {
        eventually_sync("the adapter's child", || {
            !self.read("pid").trim().is_empty()
        })
        .await;
        self.read("pid").trim().parse().unwrap()
    }

    /// The question that answers with a read of the project and an offer, its usage reported.
    fn answering(&self, question: &str) -> String {
        format!(
            "{question}\n@msg m1\n@say 我先看看\n@read {}\n@msg m2\n@say add 什么都不做。\\n{OFFER}\n@usage 3 2 5 0.25",
            self.proj.join("src/lib.rs").display()
        )
    }
}

/// A question whose run writes a little and then waits (with a child) until it is stopped.
fn hanging(question: &str) -> String {
    format!("{question}\n@msg m1\n@say 写到一半\n@child\n@wait")
}

/// One Hub (its own store) with research on its local Node, or with no Node at all.
struct Hub {
    store: Store,
    project: steve_store::Project,
    adapter: Arc<ResearchAdapter>,
    // the coordinator the Node's sink reaches (held weakly there)
    rt: Option<Arc<NodeRuntime>>,
    tools: Option<Arc<NodeTools>>,
    data: PathBuf,
    /// What the adapter is told the local Node's roots are (a test may break them).
    roots: Arc<Mutex<Result<Vec<steve_node::Root>, String>>>,
    image_files: Option<Arc<CountedFiles>>,
}

/// Observe the real Node -> Hub file port, without replacing its storage or authorization.
struct CountedFiles {
    inner: NodeFiles,
    transfers: AtomicUsize,
}
#[async_trait::async_trait]
impl HubFiles for CountedFiles {
    async fn fetch(
        &self,
        a: FileAccess,
        id: ArtifactId,
        at: u64,
        max: u32,
    ) -> ApiResult<ReadChunk> {
        self.inner.fetch(a, id, at, max).await
    }
    async fn begin_upload(&self, b: BeginUpload) -> ApiResult<Transfer> {
        self.transfers.fetch_add(1, Ordering::SeqCst);
        self.inner.begin_upload(b).await
    }
    async fn upload(&self, b: BlobChunk) -> ApiResult<Transfer> {
        self.transfers.fetch_add(1, Ordering::SeqCst);
        self.inner.upload(b).await
    }
    async fn finish_upload(&self, id: TransferId) -> ApiResult<ArtifactRef> {
        self.transfers.fetch_add(1, Ordering::SeqCst);
        self.inner.finish_upload(id).await
    }
    async fn upload_status(&self, id: TransferId) -> ApiResult<TransferState> {
        self.transfers.fetch_add(1, Ordering::SeqCst);
        self.inner.upload_status(id).await
    }
    async fn abort_upload(&self, id: TransferId) -> ApiResult<TransferState> {
        self.transfers.fetch_add(1, Ordering::SeqCst);
        self.inner.abort_upload(id).await
    }
}

impl Hub {
    async fn new(w: &World, name: &str, on_node: bool, max_global: usize) -> Hub {
        Hub::with(
            w,
            name,
            on_node,
            max_global,
            steve_research::SandboxMode::Off,
        )
        .await
    }

    /// [`Hub::new`] whose research asks the Node for `sandbox`.
    async fn with(
        w: &World,
        name: &str,
        on_node: bool,
        max_global: usize,
        sandbox: steve_research::SandboxMode,
    ) -> Hub {
        let base = w.root.join(name);
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let store = Store::open(base.join("steve.sqlite3"), FnPublisher(|_| {})).unwrap();
        store.ensure_workspace().unwrap();
        let project = store
            .projects()
            .create(
                "default",
                &steve_store::NewProject {
                    name: "add".into(),
                    description: "加法".into(),
                    device_id: "hub".into(),
                    path: w.proj.display().to_string(),
                    kind: "dir".into(),
                    worktree: false,
                    ..Default::default()
                },
            )
            .unwrap();
        let mut cfg = steve_research::ResearchConfig::new(base.join("scratch"));
        cfg.models = vec!["m1".into()];
        cfg.home = w.root.join("home");
        cfg.files_root = base.join("files");
        cfg.sandbox = sandbox;
        cfg.max_global = max_global;
        let mut hub_cfg = steve_hub::wire::research::policy::ResearchConfig::new();
        hub_cfg.models = vec!["m1".into()];
        hub_cfg.max_global = max_global;
        hub_cfg.sandbox = sandbox;
        let adapter = ResearchAdapter::new(
            hub_cfg,
            steve_core::repo::Db::new(store.clone()),
            data.clone(),
        );
        if !on_node {
            return Hub {
                store,
                project,
                adapter: Arc::new(adapter),
                rt: None,
                tools: None,
                data,
                roots: Arc::new(Mutex::new(Ok(vec![]))),
                image_files: None,
            };
        }
        let roots = vec![steve_node::Root {
            id: RootId::new("proj").unwrap(),
            path: w.proj.clone(),
            display: "proj".into(),
            access: RootAccess::ReadWrite,
            category: None,
        }];
        // the scripted adapter as Steve's default one (research follows Steve's harness)
        let id = steve_harness_spec::DEFAULT_ADAPTER.0.to_string();
        let node = Arc::new(
            steve_node::LocalNode::open(steve_node::NodeConfig {
                ceiling: steve_node::PolicyCeiling::unlimited(),
                node: NodeId::new("local").unwrap(),
                home: base.join("node"),
                acp: steve_acp::AcpConfig {
                    declared: HashMap::from([(
                        id.clone(),
                        serde_json::from_value(json!({"properties": {"nested_sandbox": false, "usage_fallback": "none"}}))
                            .unwrap(),
                    )]),
                    adapters: HashMap::from([(id, w.adapter.clone())]),
                    node: "node".into(),
                    claude_executable: "claude".into(),
                    claude_config_dir: Some(base.join("claude-config")),
                    steve_home: base.join("steve"),
                    codex_home: base.join("codex-home"),
                    user_home: w.root.clone(),
                    version: "test".into(),
                },
                roots: roots.clone(),
                capacity: Capacity {
                    sessions: 0,
                    jobs: steve_node::LOCAL_JOB_CAPACITY,
                    execs: 0,
                },
                storage: steve_node::Storage::default(),
            })
            .unwrap(),
        );
        node.enable_research(cfg);
        let rt = NodeRuntime::new(store.clone(), node.clone(), Arc::new(NoDomain));
        let image_files = Arc::new(CountedFiles {
            inner: NodeFiles::new(store.clone(), NodeId::new("local").unwrap(), data.clone()),
            transfers: AtomicUsize::new(0),
        });
        node.connect(
            Arc::new(Sink(Arc::downgrade(&rt))),
            Some(image_files.clone()),
        );
        let tools = NodeTools::open(
            store.clone(),
            NodeId::new("local").unwrap(),
            &base.join("host"),
        )
        .unwrap();
        tools.install(Arc::new(Tools)).unwrap();
        node.connect_tools(tools.clone()).await.unwrap();
        rt.start();
        eventually_sync("reconciled", || rt.is_reconciled()).await;
        let told = Arc::new(Mutex::new(Ok(roots)));
        let now = told.clone();
        let adapter = adapter.on_node(NodeResearch {
            runtime: rt.clone(),
            roots: Arc::new(move || now.lock().unwrap().clone()),
        });
        Hub {
            store,
            project,
            adapter: Arc::new(adapter),
            rt: Some(rt),
            tools: Some(tools),
            data,
            roots: told,
            image_files: Some(image_files),
        }
    }

    /// A file of the workspace, its bytes where the Hub keeps them.
    fn file(&self, id: &str, name: &str, body: &str) -> steve_store::FileRef {
        use sha2::Digest as _;
        let sha = hex::encode(sha2::Sha256::digest(body.as_bytes()));
        let row = self
            .store
            .files()
            .create(&steve_store::NewFile {
                id: id.into(),
                workspace_id: "default".into(),
                sha256: sha,
                name: name.into(),
                mime: "text/markdown".into(),
                size: body.len() as i64,
                created_by: "u".into(),
            })
            .unwrap();
        let p = steve_core::attachments::blob_path(&self.data, &row);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
        steve_store::FileRef {
            id: id.into(),
            name: name.into(),
            mime: row.mime,
            size: row.size,
        }
    }

    fn thread_run(&self, run: &str, ws: &str) {
        steve_store::testkit::hub::node_fixtures::seed_thread_runs(&self.store, &run, &ws).unwrap();
    }

    fn request(&self, run: &str, ws: &str, question: &str) -> ResearchRequest {
        let project = if ws == "default" {
            self.project.clone()
        } else if let Some(existing) = self
            .store
            .projects()
            .list(ws, false)
            .unwrap()
            .into_iter()
            .next()
        {
            existing
        } else {
            match ws {
                "other" => {
                    steve_store::testkit::hub::node_fixtures::seed_bot_foreign_workspace(
                        &self.store,
                    )
                    .unwrap();
                }
                "w2" => {
                    steve_store::testkit::hub::node_fixtures::seed_workspaces(&self.store).unwrap();
                }
                _ => panic!("unsupported test workspace {ws}"),
            }
            self.store
                .projects()
                .create(
                    ws,
                    &steve_store::NewProject {
                        name: "add".into(),
                        description: "加法".into(),
                        device_id: "hub".into(),
                        path: self.project.path.clone(),
                        kind: "dir".into(),
                        worktree: false,
                        ..Default::default()
                    },
                )
                .unwrap()
        };
        request_for(project, run, ws, question)
    }
}

fn bot() -> steve_core::repo::Bot {
    steve_core::repo::Bot {
        specialties: vec![],
        id: "steve".into(),
        workspace_id: "default".into(),
        owner: None,
        name: "Steve".into(),
        role: "r".into(),
        main: true,
        harness: "claude-code".into(),
        model: None,
        reasoning_effort: Default::default(),
        rules: "说重点。".into(),
        accept_mode: "inherit".into(),
        perm_mode: "ask".into(),
        enabled: true,
        revision: 1,
        updated: 0,
        persona: String::new(),
        proactive: 1,
        avatar: Default::default(),
        prompt: None,
        device: None,
    }
}

fn request_for(
    project: steve_core::repo::Project,
    run: &str,
    ws: &str,
    question: &str,
) -> ResearchRequest {
    ResearchRequest {
        run: run.into(),
        ws: ws.into(),
        mid: "msg_1".into(),
        user: None,
        full: false,
        brief: String::new(),
        question: question.into(),
        history: vec![],
        main: bot(),
        context: String::new(),
        project: Some(project.clone()),
        readable: vec![project],
        files: vec![],
        earlier_files: vec![],
        resume: None,
        stop: Arc::new(AtomicBool::new(false)),
        mcp: None,
        models: Default::default(),
        ui: false,
        turn_cause: Default::default(),
    }
}

fn tool_rows(s: &Seen) -> Vec<(String, String, bool, Option<String>)> {
    s.tools
        .lock()
        .unwrap()
        .iter()
        .map(|t| (t.name.clone(), t.brief.clone(), t.ok, t.error.clone()))
        .collect()
}

/// A question on the Node: the outcome (answer without its offer line, the offer, end, model,
/// session, turns), drafts, tool rows and statistics row. A busy model falls back to the next one,
/// and a follow-up continues the session with its model. Each attempt is one research job of its
/// thread run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_on_the_node_answers_falls_back_and_continues() {
    let w = World::new();
    let node = Hub::new(&w, "node", true, 3).await;
    let seen = Seen::default();
    let out = node
        .adapter
        .research(
            node.request("tr_1", "default", &w.answering("add 怎么工作？")),
            &seen,
        )
        .await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    assert_eq!(w.spawns(), 1);
    assert_eq!(w.read("config"), "model=m1\n");
    assert!(w.prompt().contains("add 怎么工作？"));
    assert!(w.prompt().contains("说重点。"));
    assert!(out.first_text_ms.is_some());
    assert_eq!(out.text, "add 什么都不做。");
    assert_eq!(out.offers[0].title, "实现 add");
    assert_eq!(out.session.as_deref(), Some("sess-1"));
    assert_eq!(out.model.as_deref(), Some("m1"));
    assert_eq!(out.turns, 2);
    assert_eq!(
        seen.text.lock().unwrap().last().map(String::as_str),
        Some(format!("add 什么都不做。\n{OFFER}").as_str())
    );
    let tools = tool_rows(&seen);
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert!(tools[0].2);
    let booked = rows(&node.store);
    assert_eq!(booked.len(), 1);
    assert_eq!(booked[0][1], "research");
    assert_eq!(booked[0][2], "claude-code");
    assert_eq!(booked[0][3], "m1");
    assert_eq!(booked[0][4], 3);
    assert_eq!(booked[0][9], 0.25);
    // one research job of the thread run, finished
    assert_eq!(
        node_checks::job_kind_purpose_thread_run_id_state(&node.store).unwrap(),
        "research research tr_1 finished"
    );

    // a busy first model: the next one answers
    w.reset();
    let mut r = node.request(
        "tr_2",
        "default",
        &w.answering("add 怎么工作？\n@failon m-busy API Error: 503 overloaded"),
    );
    r.models = steve_core::models::Choice {
        harness: "claude-code".into(),
        models: vec!["m-busy".into(), "m2".into()],
        effort: Some(steve_types::ReasoningEffort::Max),
    };
    let out = node.adapter.research(r, &Seen::default()).await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    assert_eq!(w.spawns(), 2);
    assert!(w.read("config").contains("effort=max"));
    assert_eq!(out.model.as_deref(), Some("m2"));
    assert_eq!(
        node_checks::job_count_by_thread_run(&node.store, "tr_2").unwrap(),
        2
    );

    // a follow-up continues the session with the model that answered, which is still one to try
    w.reset();
    let mut r = node.request("tr_3", "default", "然后呢？\n@msg m3\n@say 接着说。");
    r.models = steve_core::models::Choice {
        harness: "claude-code".into(),
        models: vec!["m-busy".into(), "m2".into()],
        effort: Some(steve_types::ReasoningEffort::Max),
    };
    r.resume = Some(ResumeFrom {
        run: "tr_2".into(),
        session: "sess-1".into(),
        harness: "claude-code".into(),
        model: "m2".into(),
    });
    let out = node.adapter.research(r, &Seen::default()).await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    assert_eq!(w.spawns(), 1);
    assert_eq!(w.read("load"), "sess-1");
    assert!(w.read("config").contains("model=m2"));
    assert_eq!(out.text, "接着说。");
}

/// A permission request in a read-only one-shot run is refused and audited as a violation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_violation_ends_and_is_audited() {
    let w = World::new();
    let node = Hub::new(&w, "node", true, 3).await;
    let out = node
        .adapter
        .research(
            node.request(
                "tr_v",
                "default",
                "跑一下\n@perm execute touch x\n@sleep 5000",
            ),
            &Seen::default(),
        )
        .await;
    assert_eq!(out.end, RunEnd::Violated, "{out:?}");
    let audit =
        node_checks::audit_action_target_detail_thread_research_violation(&node.store).unwrap();
    assert!(audit.contains("permission_refused"), "{audit}");
}

/// What ends a read-only run is what the owner's own run is for: with `full` the job is sent with
/// full access and no read-only sandbox (a Node refuses the two together), and without a project
/// it starts in the user's home.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owners_own_run_acts_on_the_machine() {
    let w = World::new();
    let node = Hub::with(&w, "node", true, 3, steve_research::SandboxMode::Auto).await;
    let made = w.root.join("made-by-the-run");
    let question = format!(
        "整理一下\n@msg m1\n@asking execute touch not-started\n@running execute touch x\n@touch {}\n@msg m2\n@say 整理好了",
        made.display()
    );
    let mut req = node.request("tr_f", "default", &question);
    req.full = true;
    let seen = Seen::default();
    let out = node.adapter.research(req, &seen).await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    assert_eq!(out.text, "整理好了");
    // Only the reported running call is shown; a pending one has not started.
    let running = seen.running.lock().unwrap().clone();
    assert_eq!(running.len(), 1, "{running:?}");
    assert_eq!(
        (running[0].1.as_str(), running[0].2.as_str()),
        ("exec", "touch x"),
        "{running:?}"
    );
    assert!(tool_rows(&seen).is_empty());
    assert!(made.exists(), "outside the project, and written");
    let new: Value = serde_json::from_str(&w.read("new")).unwrap();
    assert_eq!(
        new["cwd"],
        w.proj.to_str().unwrap(),
        "the project it is about"
    );
    assert_eq!(
        node_checks::audit_count_by_action(&node.store, "thread.research_violation").unwrap(),
        0
    );

    w.reset();
    let mut req = node.request("tr_h", "default", "磁盘还剩多少\n@msg m1\n@say 还有一半");
    req.full = true;
    req.project = None;
    req.readable = vec![];
    let out = node.adapter.research(req, &Seen::default()).await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    let new: Value = serde_json::from_str(&w.read("new")).unwrap();
    assert_eq!(new["cwd"], w.root.to_str().unwrap(), "the user's home");
}

/// The real Node's research ACP path must keep TMPDIR images before its own cleanup. A second
/// workspace gets another immutable attachment, and restricted runs cannot capture outside scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn temporary_inline_images_survive_research_cleanup_and_stay_scoped() {
    use base64::Engine as _;
    let w = World::new();
    let hub = Hub::new(&w, "inline", true, 3).await;
    let mut png = std::io::Cursor::new(vec![]);
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let bytes = png.into_inner();
    let question = format!(
        "显示授权图片\n@msg image\n@image {}",
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    );
    let mut req = hub.request("tr_inline_full", "default", &question);
    req.full = true;
    let seen = Seen::default();
    let result = hub.adapter.research(req, &seen).await;
    assert_eq!(result.end, RunEnd::Done, "{result:?}");
    let source = PathBuf::from(w.read("image"));
    assert!(
        !source.exists(),
        "research has removed its temporary source"
    );
    assert!(
        result.text.starts_with("![授权二维码](/api/files/"),
        "{}",
        result.text
    );
    assert!(
        result
            .text
            .contains("?ws=default) ![重复二维码](/api/files/")
    );
    assert!(!result.text.contains(source.to_str().unwrap()));
    assert!(
        seen.text
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .contains("/api/files/")
    );
    let id = result
        .text
        .split("/api/files/")
        .nth(1)
        .unwrap()
        .split('?')
        .next()
        .unwrap();
    let row = hub.store.files().get(id).unwrap().unwrap();
    let saved = steve_core::attachments::blob_path(&hub.data, &row);
    assert_eq!(std::fs::read(saved).unwrap(), bytes);
    assert_eq!(
        node_checks::files_count(&hub.store).unwrap(),
        1,
        "duplicate reference is one blob"
    );

    let outside = w.root.join("outside.png");
    std::fs::write(&outside, &bytes).unwrap();
    let denied = format!(
        "越界图片\n@msg denied\n@say 普通文本 ![越界]({})",
        outside.display()
    );
    let result = hub
        .adapter
        .research(
            hub.request("tr_inline_denied", "default", &denied),
            &Seen::default(),
        )
        .await;
    assert_eq!(result.end, RunEnd::Done, "{result:?}");
    assert!(result.text.contains("普通文本 ![越界]"));
    assert!(!result.text.contains("/api/files/"));
    assert_eq!(node_checks::files_count(&hub.store).unwrap(), 1);

    std::fs::write(w.proj.join("bad.png"), b"\x89PNG\r\n\x1a\ntruncated").unwrap();
    std::fs::write(w.proj.join(".env.png"), &bytes).unwrap();
    std::os::unix::fs::symlink(&outside, w.proj.join("link.png")).unwrap();
    let bad =
        "异常图片\n@msg bad\n@say 普通文本 ![坏图](bad.png) ![敏感](.env.png) ![链接](link.png)";
    let result = hub
        .adapter
        .research(
            hub.request("tr_inline_invalid", "default", bad),
            &Seen::default(),
        )
        .await;
    assert_eq!(result.end, RunEnd::Done, "{result:?}");
    assert!(result.text.contains("普通文本 ![坏图]"));
    assert!(!result.text.contains("/api/files/"));
    assert_eq!(node_checks::files_count(&hub.store).unwrap(), 1);

    let mut req = hub.request("tr_inline_other", "other", &question);
    req.full = true;
    let result = hub.adapter.research(req, &Seen::default()).await;
    assert_eq!(result.end, RunEnd::Done, "{result:?}");
    assert!(result.text.contains("?ws=other)"), "{}", result.text);
    let other = result
        .text
        .split("/api/files/")
        .nth(1)
        .unwrap()
        .split('?')
        .next()
        .unwrap();
    assert_ne!(other, id);
    assert_eq!(
        hub.store.files().get(other).unwrap().unwrap().workspace_id,
        "other"
    );
    assert!(hub.adapter.shutdown(Duration::from_secs(5)).await);
}

/// GFM literal autolinks never authorize even a transfer call, with a real temporary image present.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gfm_autolinks_never_capture_local_images_on_real_node() {
    use base64::Engine as _;
    let w = World::new();
    let hub = Hub::new(&w, "gfm-inline", true, 3).await;
    let mut png = std::io::Cursor::new(vec![]);
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let question = format!(
        "GFM 语义\n@msg url\n@urlimage {}",
        base64::engine::general_purpose::STANDARD.encode(png.into_inner())
    );
    let mut req = hub.request("tr_gfm_inline", "default", &question);
    req.full = true;
    let result = hub.adapter.research(req, &Seen::default()).await;
    assert_eq!(result.end, RunEnd::Done, "{result:?}");
    let source = PathBuf::from(w.read("image"));
    assert!(!source.exists());
    assert_eq!(
        result.text,
        format!(
            "https://example.test/![授权二维码]({})\nwww.example.test/![授权二维码]({})",
            source.display(),
            source.display()
        )
    );
    assert_eq!(
        hub.image_files
            .as_ref()
            .unwrap()
            .transfers
            .load(Ordering::SeqCst),
        0
    );
    assert_eq!(node_checks::files_count(&hub.store).unwrap(), 0);
    assert!(hub.adapter.shutdown(Duration::from_secs(5)).await);
}

/// No test abort, restart or TTL wait: malformed PNGs must not poison this Node's next captures.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_bad_images_do_not_block_same_message_or_next_research_execution() {
    use base64::Engine as _;
    let w = World::new();
    let hub = Hub::new(&w, "bad-inline", true, 3).await;
    let mut png = std::io::Cursor::new(vec![]);
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let bytes = png.into_inner();
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut question = "坏图恢复\n@msg images\n".to_string();
    for i in 0..4 {
        let mut bad = b"\x89PNG\r\n\x1a\ninvalid-".to_vec();
        bad.extend(i.to_string().as_bytes());
        question.push_str(&format!("@image {}\n", encode(&bad)));
    }
    question.push_str(&format!(
        "@image {}\n@say SAME_MESSAGE_DONE",
        encode(&bytes)
    ));
    for (run, prompt, marker) in [
        ("tr_bad_inline", question, "SAME_MESSAGE_DONE"),
        (
            "tr_next_inline",
            format!(
                "正常图片\n@msg fresh\n@image {}\n@say NEXT_EXECUTION_DONE",
                encode(&bytes)
            ),
            "NEXT_EXECUTION_DONE",
        ),
    ] {
        let mut req = hub.request(run, "default", &prompt);
        req.full = true;
        let result = hub.adapter.research(req, &Seen::default()).await;
        assert_eq!(result.end, RunEnd::Done, "{result:?}");
        assert!(result.text.contains(marker), "{}", result.text);
        assert!(!PathBuf::from(w.read("image")).exists(), "source cleaned");
        let id = result
            .text
            .split("/api/files/")
            .nth(1)
            .expect("good image survived four failures")
            .split('?')
            .next()
            .unwrap();
        let row = hub.store.files().get(id).unwrap().unwrap();
        assert_eq!(
            std::fs::read(steve_core::attachments::blob_path(&hub.data, &row)).unwrap(),
            bytes
        );
        assert_eq!(node_checks::files_count(&hub.store).unwrap(), 1);
    }
    assert!(hub.adapter.shutdown(Duration::from_secs(5)).await);
}

/// The stop button ends the job on the Node with what it wrote, its processes gone; shutdown says
/// the processes are gone only once they are, and admits nothing after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_and_shutdown_end_the_harness() {
    let w = World::new();
    let node = Hub::new(&w, "node", true, 3).await;
    let r = node.request("tr_s", "default", &hanging("慢慢读"));
    let stop = r.stop.clone();
    let a = node.adapter.clone();
    let seen = Arc::new(Seen::default());
    let during_run = seen.clone();
    let run = tokio::spawn(async move { a.research(r, &*during_run).await });
    let pid = w.pid().await;
    eventually_sync("the partial draft reaches the caller before Stop", || {
        seen.text
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.starts_with("写到一半"))
    })
    .await;
    stop.store(true, Ordering::SeqCst);
    let out = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out.end, RunEnd::Stopped, "{out:?}");
    assert!(!alive(pid), "the adapter's child is gone");
    assert!(out.text.starts_with("写到一半"), "{:?}", out.text);

    // shutdown: the running adapter is stopped and gone before it says true
    w.reset();
    let a = node.adapter.clone();
    let r = node.request("tr_d", "default", &hanging("再读"));
    let run = tokio::spawn(async move { a.research(r, &Seen::default()).await });
    let pid = w.pid().await;
    assert!(node.adapter.shutdown(Duration::from_secs(20)).await);
    assert!(!alive(pid));
    let out = run.await.unwrap();
    assert_eq!(out.end, RunEnd::Stopped, "{out:?}");
    let out = node
        .adapter
        .research(
            node.request("tr_e", "default", "还能问吗"),
            &Seen::default(),
        )
        .await;
    assert_eq!(out.end, RunEnd::Failed);
    assert_eq!(out.error.as_deref(), Some("服务正在关闭，研究已停止"));
    assert_eq!(
        node_checks::job_count_by_thread_run(&node.store, "tr_e").unwrap(),
        0
    );
}

/// One run per workspace and `max_global` at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_and_full_are_refused() {
    let w = World::new();
    let node = Hub::new(&w, "node", true, 1).await;
    let r = node.request("tr_a", "default", &hanging("读"));
    let stop = r.stop.clone();
    let a = node.adapter.clone();
    let run = tokio::spawn(async move { a.research(r, &Seen::default()).await });
    w.pid().await;
    let busy = node
        .adapter
        .research(node.request("tr_b", "default", "又问"), &Seen::default())
        .await;
    assert_eq!(
        busy.error.as_deref(),
        Some("这个工作空间已经有一个研究在跑")
    );
    let full = node
        .adapter
        .research(node.request("tr_c", "w2", "另一个空间"), &Seen::default())
        .await;
    assert_eq!(full.error.as_deref(), Some("同时在跑的研究太多，稍后再问"));
    stop.store(true, Ordering::SeqCst);
    assert_eq!(run.await.unwrap().end, RunEnd::Stopped);
    // the slot is free again
    let out = node
        .adapter
        .research(
            node.request("tr_f", "default", &w.answering("现在呢")),
            &Seen::default(),
        )
        .await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
}

/// The question's attachments and those of the message it follows up on reach the run: copied
/// where it may read them and named in the prompt, the earlier ones marked so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attachments_reach_the_run_with_their_marks() {
    let w = World::new();
    let node = Hub::new(&w, "node", true, 3).await;
    let mut r = node.request("tr_f", "default", &w.answering("看看附件"));
    r.files = vec![node.file("fil_a", "notes.md", "# 笔记")];
    r.earlier_files = vec![node.file("fil_b", "old.md", "# 旧的")];
    let out = node.adapter.research(r, &Seen::default()).await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    let prompt = w.prompt();
    let notes: Vec<String> = prompt
        .lines()
        .filter(|l| l.starts_with("- ") && l.contains("text/markdown"))
        .map(|l| {
            // the copy's directory is the run's own
            let path = l.split("（text").next().unwrap_or(l);
            let file = path.rsplit('/').next().unwrap_or(path);
            let mark = if l.contains("（前面消息里的）") {
                "earlier "
            } else {
                ""
            };
            format!("{mark}{file}")
        })
        .collect();
    assert_eq!(notes.len(), 2, "{prompt}");
    assert!(notes[0].starts_with("notes.md"), "{notes:?}");
    assert!(notes[1].starts_with("earlier old.md"), "{notes:?}");
}

/// Steve's tools through the Node answer a research job with the research catalog only, every
/// call checked again: a tool outside it is refused, and nothing answers once the run is no
/// longer running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn research_tools_answer_only_a_running_research_job() {
    let w = World::new();
    let node = Hub::new(&w, "node", true, 3).await;
    node.thread_run("tr_t", "default");
    let mut r = node.request("tr_t", "default", &hanging("用工具"));
    r.mcp = Some(steve_core::McpEndpoint {
        url: "http://127.0.0.1:9/mcp".into(),
        token: "unused".into(),
    });
    let stop = r.stop.clone();
    let a = node.adapter.clone();
    let run = tokio::spawn(async move { a.research(r, &Seen::default()).await });
    w.pid().await;
    // the adapter was given the Node's own endpoint, never the Hub's /mcp
    let mcp = node_checks::runtime_job_attempts_spec(&node.store).unwrap();
    assert!(mcp.contains("\"steve_tools\":true"), "{mcp}");
    let new: Value = serde_json::from_str(&w.read("new")).unwrap();
    let url = new["mcpServers"][0]["url"].as_str().unwrap_or_default();
    assert!(
        url.starts_with("http://127.0.0.1:") && !url.contains(":9/"),
        "{new}"
    );
    let allow: Vec<&str> = new
        .pointer("/_meta/claudeCode/options/settings/permissions/allow")
        .and_then(Value::as_array)
        .expect("research job with steve_tools must inject declarative permissions.allow")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in [
        "mcp__steve__steve_items_search",
        "mcp__steve__steve_item_read",
        "mcp__steve__steve_knowledge_search",
        "mcp__steve__steve_bots_list",
        "mcp__steve__steve_nodes_list",
        "mcp__steve__steve_calendar_agenda",
        "mcp__steve__steve_calendar_search",
        "mcp__steve__steve_calendar_get",
        "mcp__steve__steve_calendar_find_time",
    ] {
        assert!(
            allow.contains(&expected),
            "{expected} missing from {allow:?}"
        );
    }
    assert!(
        !allow
            .iter()
            .any(|r| r.contains("onboard") || r.contains("deliver")),
        "mutating tools must never be allowlisted in research: {allow:?}"
    );
    let exec: ExecutionRef =
        serde_json::from_str(&node_checks::runtime_job_attempts_execution(&node.store).unwrap())
            .unwrap();
    let tools = node.tools.clone().unwrap();
    let catalog = tools.catalog(exec.clone()).await.unwrap();
    let names: Vec<&str> = catalog.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"steve_items_search"), "{names:?}");
    assert!(!names.contains(&"steve_update"));
    assert!(catalog.tools.iter().all(|t| t.read_only));
    let call = |name: &str, n: u32| ToolCall {
        id: CallId::new(format!("call-{n}")).unwrap(),
        execution: exec.clone(),
        catalog: catalog.revision.clone(),
        name: name.into(),
        args: json!({"query": "add"}),
        deadline: Timestamp(steve_store::now() + 60_000),
    };
    match tools.call(call("steve_items_search", 1)).await.unwrap() {
        ToolResult::Completed { parts, .. } => {
            assert_eq!(
                parts,
                vec![Part::Text {
                    text: "steve_items_search for tr_t".into()
                }]
            )
        }
        other => panic!("{other:?}"),
    }
    let refused = tools.call(call("steve_update", 2)).await.unwrap_err();
    assert_eq!(refused.code, Code::Forbidden);
    // the run is over (the thread wrote its end): nothing more for this job
    steve_store::testkit::hub::node_fixtures::set_thread_runs_status_done(&node.store).unwrap();
    assert_eq!(
        tools.catalog(exec.clone()).await.unwrap_err().code,
        Code::Forbidden
    );
    assert_eq!(
        tools
            .call(call("steve_items_search", 3))
            .await
            .unwrap_err()
            .code,
        Code::Forbidden
    );
    stop.store(true, Ordering::SeqCst);
    assert_eq!(run.await.unwrap().end, RunEnd::Stopped);
}

/// A setting without a wall time gives the job a deadline that never ends a live run: not the
/// old 6 h backstop the Node reported as the time budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_wall_time_is_no_deadline_on_the_node() {
    let w = World::new();
    let node = Hub::new(&w, "node", true, 3).await;
    let t0 = steve_store::now();
    let out = node
        .adapter
        .research(
            node.request("tr_w", "default", &w.answering("add 怎么工作？")),
            &Seen::default(),
        )
        .await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    let deadline = node_checks::runtime_job_attempts_limits_deadline(&node.store).unwrap();
    let far = i64::try_from(steve_hub::wire::research::NO_WALL_LIMIT.as_millis()).unwrap();
    assert!(
        deadline >= t0 + far,
        "deadline {deadline} is {} ms away",
        deadline - t0
    );
}

/// A run whose project is under none of the Node's roots, or whose roots cannot be read, fails
/// with a reason, counted where `/healthz` shows it; a Hub without its Node has no research.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_the_node_cannot_read_fails_and_is_counted() {
    let w = World::new();
    let node = Hub::new(&w, "node", true, 3).await;
    let rt = node.rt.clone().unwrap();
    let health = || {
        steve_hub::wire::node_runtime::health(&node.store, Some(&rt), false, true, None).unwrap()
    };
    assert_eq!(health()["research_fallbacks"], 0);

    // under the roots: on the Node, nothing counted
    let out = node
        .adapter
        .research(
            node.request("tr_1", "default", &w.answering("add 怎么工作？")),
            &Seen::default(),
        )
        .await;
    assert_eq!(out.end, RunEnd::Done, "{out:?}");
    assert_eq!(rt.research_fallbacks(), 0);

    // a project outside every root: refused, counted, no job
    let outside = w.root.join("elsewhere");
    std::fs::create_dir_all(&outside).unwrap();
    let outside_project = node
        .store
        .projects()
        .create(
            "default",
            &steve_store::NewProject {
                name: "elsewhere".into(),
                description: "outside".into(),
                device_id: "hub".into(),
                path: outside.display().to_string(),
                kind: "dir".into(),
                worktree: false,
                ..Default::default()
            },
        )
        .unwrap();
    let r = request_for(outside_project, "tr_2", "default", "然后呢？");
    let out = node.adapter.research(r, &Seen::default()).await;
    assert_eq!(out.end, RunEnd::Failed, "{out:?}");
    assert!(out.error.is_some());
    assert_eq!(rt.research_fallbacks(), 1);
    assert_eq!(
        node_checks::job_count_by_thread_run(&node.store, "tr_2").unwrap(),
        0
    );

    // the roots cannot be read: refused too, counted, not hidden as "no roots"
    *node.roots.lock().unwrap() = Err("store: locked".into());
    let out = node
        .adapter
        .research(
            node.request("tr_3", "default", "add 怎么工作？"),
            &Seen::default(),
        )
        .await;
    assert_eq!(out.end, RunEnd::Failed, "{out:?}");
    assert!(
        out.error
            .as_deref()
            .is_some_and(|msg| msg.contains("store: locked")),
        "expected roots read error in ResearchOutcome: {:?}",
        out.error
    );
    assert_eq!(rt.research_fallbacks(), 2);
    assert_eq!(health()["research_fallbacks"], 2);

    // no local Node: no research, said so
    let off = Hub::new(&w, "off", false, 3).await;
    let out = off
        .adapter
        .research(off.request("tr_4", "default", "问"), &Seen::default())
        .await;
    assert_eq!(out.end, RunEnd::Failed);
    assert!(out.error.is_some());
}
