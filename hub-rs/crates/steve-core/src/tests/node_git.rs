//! An item whose git is on a Node (N0e-E11b), against a real local Node: its delivery is frozen and
//! checked through the Node off the core's lock, an unreachable Node leaves the closing as it is,
//! and the rebase before a release is applied there only on the facts it was decided on.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_node_api::*;

use crate::git::tests::{branch_with, g, git_test, repo};
use crate::node_git::{Applied, Ask, NodeGit};
use crate::patch;
use crate::repo::{Release, WS};
use crate::testkit::Kit;

/// The core's port onto a real `LocalNode` whose one root is the kit's home: each item's `cwd`
/// is prepared as an existing directory there the first time it is asked about.
struct OnNode {
    rt: tokio::runtime::Runtime,
    node: steve_node::LocalNode,
    _home: tempfile::TempDir,
    root: PathBuf,
    store: crate::repo::Db,
    items: Mutex<HashSet<String>>,
    workspaces: Mutex<HashMap<(String, String), WorkspaceRef>>,
    offline: AtomicBool,
    /// How long each read takes.
    slow: Mutex<Duration>,
    /// Runs once, right before the next apply (something moves meanwhile).
    before_apply: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    applies: Mutex<Vec<String>>,
    read_errors: Mutex<Vec<Error>>,
}

fn command<T>(op: &str, body: T) -> Command<T> {
    let now = crate::util::now();
    Command {
        id: OperationId::new(op).unwrap(),
        issued_at: Timestamp(now),
        accept_before: Timestamp(now + 60_000),
        grant: GrantId::new("grant").unwrap(),
        body,
    }
}

async fn finished(n: &steve_node::LocalNode, op: &OperationId) -> Observed {
    let result = Mutex::new(None);
    steve_runtime::testkit::eventually(
        format!("Node operation {op} finishes or reports an unknown outcome."),
        || async {
            let r = n.operation(op.clone()).await.unwrap();
            if r.state.is_finished() || matches!(r.state, Observed::Unknown { .. }) {
                *result.lock().unwrap() = Some(r.state);
                true
            } else {
                false
            }
        },
    )
    .await;
    result.into_inner().unwrap().unwrap()
}

impl OnNode {
    fn new(k: &Kit) -> Arc<OnNode> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let home = tempfile::tempdir().unwrap();
        let root = k.home().to_path_buf();
        let cfg = steve_node::NodeConfig {
            ceiling: steve_node::PolicyCeiling::unlimited(),
            node: NodeId::new("local").unwrap(),
            home: home.path().join("node"),
            acp: steve_acp::AcpConfig {
                declared: Default::default(),
                adapters: HashMap::new(),
                node: "node".into(),
                claude_executable: "claude".into(),
                claude_config_dir: None,
                steve_home: home.path().join("steve"),
                codex_home: home.path().join("codex"),
                user_home: home.path().into(),
                version: "test".into(),
            },
            roots: vec![steve_node::Root {
                id: RootId::new("home").unwrap(),
                path: root.clone(),
                display: "~".into(),
                access: RootAccess::ReadWrite,
                category: None,
            }],
            capacity: Capacity {
                sessions: 0,
                jobs: 0,
                execs: 0,
            },
            storage: steve_node::Storage::default(),
        };
        let node = {
            let _in = rt.enter();
            steve_node::LocalNode::open(cfg).unwrap()
        };
        let me = Arc::new(OnNode {
            rt,
            node,
            _home: home,
            root,
            store: k.core.store().clone(),
            items: Default::default(),
            workspaces: Default::default(),
            offline: AtomicBool::new(false),
            slow: Mutex::new(Duration::ZERO),
            before_apply: Mutex::new(None),
            applies: Mutex::new(vec![]),
            read_errors: Mutex::new(vec![]),
        });
        k.core.set_node_git(me.clone());
        me
    }

    fn put(&self, item: &str) {
        self.items.lock().unwrap().insert(item.into());
    }

    /// The item's workspace: its `cwd` under the root, prepared once per `(item, cwd)`.
    async fn workspace(&self, item: &str) -> ApiResult<WorkspaceRef> {
        let cwd = self.store.item(item).unwrap().unwrap().cwd.unwrap();
        let key = (item.to_string(), cwd.clone());
        if let Some(w) = self.workspaces.lock().unwrap().get(&key) {
            return Ok(w.clone());
        }
        let rel = Path::new(&cwd)
            .strip_prefix(&self.root)
            .unwrap()
            .to_string_lossy()
            .to_string();
        let op = format!("prep-{item}-{}", crate::util::uid("w"));
        let r = self
            .node
            .prepare_workspace(command(
                &op,
                Prepare {
                    resource: format!("item:{item}:{}", crate::util::uid("r")),
                    kind: PrepareKind::Existing {
                        dir: RootPath {
                            root: RootId::new("home").unwrap(),
                            rel: RelPath::new(rel).unwrap(),
                        },
                    },
                },
            ))
            .await?;
        let Observed::Finished {
            result: Some(OperationResult::Workspace(v)),
            ..
        } = finished(&self.node, &r.operation).await
        else {
            panic!("not prepared")
        };
        self.workspaces
            .lock()
            .unwrap()
            .insert(key, v.workspace.clone());
        Ok(v.workspace)
    }

    fn offline(&self) -> ApiResult<()> {
        match self.offline.load(Ordering::SeqCst) {
            true => Err(Error::new(Code::Unavailable, "设备离线")),
            false => Ok(()),
        }
    }
}

#[async_trait]
impl NodeGit for OnNode {
    fn on_node(&self, item: &str) -> bool {
        self.items.lock().unwrap().contains(item)
    }

    async fn facts(&self, item: &str, q: Ask) -> ApiResult<GitFacts> {
        self.offline()?;
        let slow = *self.slow.lock().unwrap();
        tokio::time::sleep(slow).await;
        let w = self.workspace(item).await?;
        let node = self.node.clone();
        let result = self
            .rt
            .spawn(async move {
                node.git_facts(GitQuery {
                    workspace: w,
                    refs: q.refs,
                    ranges: q.ranges,
                    fetch: q.fetch,
                    reads: q.reads,
                    heads_only: q.heads_only,
                })
                .await
            })
            .await
            .unwrap();
        if let Err(error) = &result {
            self.read_errors.lock().unwrap().push(error.clone());
        }
        result
    }

    async fn apply(
        &self,
        item: &str,
        operation: &str,
        _subject: &str,
        on: &GitFacts,
        action: GitAction,
    ) -> Applied {
        if let Some(f) = self.before_apply.lock().unwrap().take() {
            f();
        }
        if let Err(e) = self.offline() {
            return Applied::Failed(e);
        }
        self.applies.lock().unwrap().push(operation.into());
        let w = match self.workspace(item).await {
            Ok(w) => w,
            Err(e) => return Applied::Failed(e),
        };
        let node = self.node.clone();
        let c = command(
            operation,
            GitApply {
                workspace: w,
                expected: on.revision.clone(),
                expected_head: on.head.clone(),
                action,
            },
        );
        self.rt
            .spawn(async move {
                let r = match node.git_apply(c).await {
                    Ok(r) => r,
                    Err(e) => return Applied::Failed(e),
                };
                match finished(&node, &r.operation).await {
                    Observed::Finished {
                        result: Some(OperationResult::Git(f)),
                        ..
                    } => Applied::Done(f),
                    Observed::Finished { error: Some(e), .. } => Applied::Failed(e),
                    other => Applied::Unknown(format!("{other:?}")),
                }
            })
            .await
            .unwrap()
    }
}

/// An item delivered from the worktree of its branch, its git on the Node.
fn delivered_on_node(k: &Kit, port: &OnNode) -> (String, PathBuf) {
    let r = repo(k.home());
    let i = k.item("run", "交付与验收", None);
    let (name, wt) = branch_with(&r, &k.core.config().worktrees, &i, "b.txt", "b\n");
    k.db()
        .item_patch(
            &i,
            patch![cwd: wt.to_string_lossy().to_string(), branch: name.as_str()],
        )
        .unwrap();
    k.session(&i, "idle");
    port.put(&i);
    k.core
        .tx()
        .request_delivery_close(
            &i,
            "dev",
            crate::cycle::ClosePolicy::Human,
            false,
            "交付，等你验收",
            None,
            vec![],
        )
        .unwrap();
    (i, wt)
}

fn closing(k: &Kit, i: &str) -> crate::cycle::CloseRequest {
    k.db().item(i).unwrap().unwrap().closing.unwrap()
}

#[test]
fn a_delivery_on_a_node_is_frozen_and_checked_there() {
    let k = Kit::new();
    let port = OnNode::new(&k);
    let (i, wt) = delivered_on_node(&k, &port);
    /* frozen once the Node's facts came: what the Hub's own git says of the same worktree */
    steve_runtime::testkit::eventually_blocking(
        "The Node fingerprint request is no longer pending.",
        || !closing(&k, &i).print_pending,
    );
    let frozen = closing(&k, &i).fingerprint.unwrap();
    let probe = crate::testkit::TestNodeGit::new(k.home(), k.core.store().clone());
    assert_eq!(Some(&frozen), probe.fingerprint_dir(&wt).as_ref());
    assert_eq!(k.phase(&i), "closing");

    /* the result moves: the gate learns it from the Node and says what moved */
    std::fs::write(wt.join("c.txt"), "c\n").unwrap();
    let now = probe.fingerprint_dir(&wt).unwrap();
    let words = crate::upstream::describe_change(&wt, &frozen, &now);
    assert!(!k.core.tx().evaluate_cycle_close(&i).unwrap());
    // the phase changes first, the timeline line is written a moment later: wait for both
    let moved = format!("冻结之后结果又变了：{words}");
    steve_runtime::testkit::eventually_blocking(
        "The changed delivery reopens the item and records what changed.",
        || k.phase(&i) == "active" && k.timeline_texts(&i).iter().any(|t| t.contains(&moved)),
    );
    let tl = k.timeline_texts(&i);
    assert!(tl.iter().any(|t| t.contains(&moved)), "{tl:?}");
    assert_eq!(words, "改了 c.txt");
}

#[test]
fn an_unreachable_node_during_the_check_is_unknown_not_changed() {
    let k = Kit::new();
    let port = OnNode::new(&k);
    let (i, wt) = delivered_on_node(&k, &port);
    steve_runtime::testkit::eventually_blocking(
        "The Node fingerprint request is no longer pending.",
        || !closing(&k, &i).print_pending,
    );
    port.offline.store(true, Ordering::SeqCst);
    std::fs::write(wt.join("c.txt"), "c\n").unwrap();
    for _ in 0..5 {
        assert!(!k.core.tx().evaluate_cycle_close(&i).unwrap());
        std::thread::sleep(Duration::from_millis(50));
    }
    k.core.tx().evaluate_closing_cycles().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(k.phase(&i), "closing", "an unknown is never a change");
    assert!(
        !k.timeline_texts(&i)
            .iter()
            .any(|t| t.contains("冻结之后结果又变了"))
    );
    /* back: the change is seen */
    port.offline.store(false, Ordering::SeqCst);
    k.core.tx().evaluate_closing_cycles().unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The changed delivery reopens the item and records what changed.",
        || k.phase(&i) == "active",
    );
}

#[test]
fn a_gathering_slower_than_the_periodic_check_still_decides() {
    let k = Kit::new();
    let port = OnNode::new(&k);
    let (i, wt) = delivered_on_node(&k, &port);
    steve_runtime::testkit::eventually_blocking(
        "The Node fingerprint request is no longer pending.",
        || !closing(&k, &i).print_pending,
    );
    /* each read takes longer than the time between two checks */
    *port.slow.lock().unwrap() = Duration::from_millis(300);
    std::fs::write(wt.join("c.txt"), "c\n").unwrap();
    assert!(!k.core.tx().evaluate_cycle_close(&i).unwrap());
    let mut moved = false;
    steve_runtime::testkit::eventually_blocking(
        "The periodic check observes the changed Node worktree.",
        || {
            k.core.tx().evaluate_closing_cycles().unwrap();
            moved = k.phase(&i) == "active";
            moved
        },
    );
    assert!(moved, "the change is seen while the check keeps polling");
}

/// Answering a card that decides nothing about the item's result (a permission, an approval the
/// agent asked for, going on after a failure) never waits on the Node's git; an acceptance still
/// gathers first. Production 2026-11-06: each permission answer took 1.3–2.5 s, the gathering's
/// two git reads on the Node.
#[test]
fn a_card_that_decides_no_result_is_answered_without_waiting_on_the_node() {
    use std::time::Instant;
    let k = Kit::new();
    let port = OnNode::new(&k);
    let (i, _wt) = delivered_on_node(&k, &port);
    steve_runtime::testkit::eventually_blocking(
        "The Node fingerprint request is no longer pending.",
        || !closing(&k, &i).print_pending,
    );
    let slow = Duration::from_millis(1500);
    *port.slow.lock().unwrap() = slow;
    let s = k.db().sessions_of_item(&i).unwrap()[0].id.clone();
    let timed = |p: &str, choice: &str| {
        let t0 = Instant::now();
        k.core.resolve(p, choice, "", "me").unwrap();
        t0.elapsed()
    };
    let p = k.decision(
        &i,
        Some(&s),
        "approve",
        "tool_call",
        &["ok|允许|allow_once"],
    );
    k.rt.st().pending_permissions.insert(p.clone());
    let t = timed(&p, "ok");
    assert!(t < slow, "a permission answer waited {t:?}");
    let p = k.decision(&i, Some(&s), "approve", "action", &["yes", "no"]);
    let t = timed(&p, "yes");
    assert!(t < slow, "an approval waited {t:?}");
    let p = k.decision(&i, Some(&s), "fail", "item", &["continue", "look"]);
    let t = timed(&p, "continue");
    assert!(t < slow, "going on after a failure waited {t:?}");
    /* an acceptance decides on the result: on what the Node says now */
    let p = k.decision(&i, Some(&s), "accept", "item", &["pass", "rework"]);
    let t = timed(&p, "rework");
    assert!(t >= slow, "an acceptance gathers first ({t:?})");
}

#[test]
fn which_answers_decide_on_the_result() {
    use crate::orchestrator::decides_on_result as d;
    assert!(d("accept", "item", "pass") && d("accept", "item", "rework"));
    assert!(d("approve", "release", "yes"));
    assert!(!d("approve", "tool_call", "allow_once") && !d("approve", "action", "yes"));
    assert!(d("fail", "item", "delivered") && d("fail", "item", "release_live"));
    assert!(!d("fail", "item", "continue") && !d("fail", "item", "look"));
    assert!(!d("ask", "item", "x") && !d("propose", "item", "yes"));
}

/// A release project for `r`, its script waiting for `$STEVE_HOME/go`.
fn release_project(k: &Kit, r: &Path) -> String {
    let script = k.home().join("release.sh");
    std::fs::write(&script, super::fake_release_script("exit 0\n")).unwrap();
    let rel = Release {
        kind: "script".into(),
        cmd: script.to_string_lossy().into(),
    };
    k.db()
        .project_create(
            WS,
            "R",
            "",
            &r.to_string_lossy(),
            "git",
            true,
            None,
            Some(&rel),
        )
        .unwrap()
        .id
}

fn release_card(k: &Kit, i: &str, s: &str, branch: &str) -> String {
    k.release_decision(i, Some(s), branch)
}

fn outcome(k: &Kit, d: &str) -> Value {
    k.db().decision(d).unwrap().unwrap().result
}

#[test]
fn head_moving_between_the_facts_and_the_rebase_refuses_it_and_nothing_is_released() {
    let k = Kit::new();
    let port = OnNode::new(&k);
    let r = repo(k.home());
    let p = release_project(&k, &r);
    let i = k.item("wait", "收尾", Some(&p));
    let (name, wt) = branch_with(&r, &k.core.config().worktrees, &i, "b.txt", "b\n");
    std::fs::write(r.join("c.txt"), "c\n").unwrap();
    g(&r, &["add", "."]);
    g(&r, &["commit", "-qm", "main c"]);
    k.db()
        .item_patch(
            &i,
            patch![cwd: wt.to_string_lossy().to_string(), branch: name.as_str()],
        )
        .unwrap();
    let s = k.session(&i, "idle");
    port.put(&i);

    /* the agent commits again after Steve looked and before the rebase */
    let moved = wt.clone();
    *port.before_apply.lock().unwrap() = Some(Box::new(move || {
        std::fs::write(moved.join("b.txt"), "b2\n").unwrap();
        g(&moved, &["commit", "-qam", "b2"]);
    }));
    let head = g(&wt, &["rev-parse", "HEAD"]);
    let d = release_card(&k, &i, &s, &name);
    k.core.resolve(&d, "yes", "", "me").unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The moved head is recorded as not released.",
        || outcome(&k, &d)["outcome"] == "not_released",
    );
    assert_eq!(
        outcome(&k, &d)["reason"],
        json!("rebase 到 main 失败（核对之后分支又动了）")
    );
    assert!(k.core.tx().st.releasing.is_none(), "nothing released");
    assert_ne!(g(&wt, &["rev-parse", "HEAD"]), head);
    g(&wt, &["merge-base", "--is-ancestor", "HEAD~1", "HEAD"]);
    assert!(
        !git_test(&wt, &["merge-base", "--is-ancestor", "main", "HEAD"]).unwrap(),
        "not rebased"
    );
    assert!(
        k.user_texts(&s)
            .iter()
            .any(|t| t.starts_with("发布前 rebase 到 main 失败（核对之后分支又动了）")),
        "the agent is sent back: {:?}",
        k.user_texts(&s)
    );

    /* asked again on the facts as they are: rebased on the Node, the release starts */
    let d2 = release_card(&k, &i, &s, &name);
    k.core.resolve(&d2, "yes", "", "me").unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The new release attempt reaches the releasing state.",
        || outcome(&k, &d2)["outcome"] == "releasing",
    );
    assert!(git_test(&wt, &["merge-base", "--is-ancestor", "main", "HEAD"]).unwrap());
    assert!(
        k.timeline_texts(&i)
            .iter()
            .any(|t| t == &format!("已把 {name} rebase 到最新的 main"))
    );
    assert_eq!(port.applies.lock().unwrap().len(), 2);
}

/// A project on another device whose item's git is on that device's Node: with nothing on the
/// branch, the Node says so and publishing asks for no release (which the Hub would refuse there).
#[test]
fn nothing_to_release_on_another_devices_node_asks_for_no_release() {
    let k = Kit::new();
    let port = OnNode::new(&k);
    let r = repo(k.home());
    let p = release_project(&k, &r);
    steve_store::core_fixture::project_device(k.db().store(), &p, "mac-2");
    let i = k.item("run", "交付与验收", Some(&p));
    let (name, wt) = branch_with(&r, &k.core.config().worktrees, &i, "b.txt", "b\n");
    g(&wt, &["reset", "-q", "--hard", "main"]);
    k.db()
        .item_patch(
            &i,
            patch![cwd: wt.to_string_lossy().to_string(), branch: name.as_str()],
        )
        .unwrap();
    let sid = k.session(&i, "idle");
    port.put(&i);
    let s = k.db().session(&sid).unwrap().unwrap();
    /* one gathering through its Node, then the section that decides on it */
    let item = k.db().item(&i).unwrap().unwrap();
    k.core.tx().git_gather(&item);
    steve_runtime::testkit::eventually_blocking(
        "Git facts from the remote Node are saved for the item.",
        || k.core.tx().git_seen(&i).is_some(),
    );
    let mut t = k.core.tx();
    assert!(
        t.nothing_to_release(&item).unwrap(),
        "its Node must say nothing to release: seen={:?}, read_errors={:?}",
        t.git_seen(&i),
        port.read_errors.lock().unwrap()
    );
    let e = t.tool_publish(&s, &name, "说明").unwrap_err().to_string();
    drop(t);
    assert!(e.starts_with("没有需要发布的改动，不用发布"), "{e}");
    let kinds = k.open_kinds(&i);
    assert!(
        !kinds.iter().any(|k| k == "approve" || k == "fail"),
        "{kinds:?}"
    );
}

#[test]
fn stale_no_git_result_from_prior_cwd_is_not_reused_after_worktree_attaches() {
    let k = Kit::new();
    let port = OnNode::new(&k);
    let r = repo(k.home());
    let i = k.item("run", "先在非 git 目录交付，再挂 worktree", None);
    let non_git = k.home().to_string_lossy().to_string();
    k.db()
        .item_patch(&i, patch![cwd: non_git.as_str()])
        .unwrap();
    k.session(&i, "idle");
    port.put(&i);

    // First delivery gathers `Ok(None)` because `k.home()` is not a git repository.
    k.core
        .tx()
        .request_delivery_close(
            &i,
            "dev",
            crate::cycle::ClosePolicy::Human,
            false,
            "交付 1",
            None,
            vec![],
        )
        .unwrap();
    steve_runtime::testkit::eventually_blocking("The initial non-git gathering finishes.", || {
        !closing(&k, &i).print_pending
    });
    assert!(closing(&k, &i).fingerprint.is_none());

    // Attach a real worktree and redeliver: the cached `Ok(None)` from `k.home()` must not
    // satisfy `git_take` for the new `cwd`/`branch`.
    let (name, wt) = branch_with(&r, &k.core.config().worktrees, &i, "x.txt", "first\n");
    k.db()
        .item_patch(
            &i,
            patch![cwd: wt.to_string_lossy().to_string(), branch: name.as_str()],
        )
        .unwrap();
    k.core
        .tx()
        .invalidate_delivery(&i, crate::cycle::void::REDELIVER, "有新的交付")
        .unwrap();
    k.core
        .tx()
        .request_delivery_close(
            &i,
            "dev",
            crate::cycle::ClosePolicy::Human,
            false,
            "交付 2",
            None,
            vec![],
        )
        .unwrap();
    steve_runtime::testkit::eventually_blocking(
        "The worktree fingerprint is frozen after cwd changed.",
        || {
            let c = closing(&k, &i);
            !c.print_pending && c.fingerprint.is_some()
        },
    );
    let frozen = closing(&k, &i).fingerprint.unwrap();
    let probe = crate::testkit::TestNodeGit::new(k.home(), k.core.store().clone());
    assert_eq!(Some(&frozen), probe.fingerprint_dir(&wt).as_ref());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hanging_node_git_before_does_not_hold_core_lock_and_bounds_wait() {
    use std::time::Instant;

    struct HangingGit {
        entered: tokio::sync::Notify,
    }

    #[async_trait]
    impl NodeGit for HangingGit {
        fn on_node(&self, _item: &str) -> bool {
            true
        }
        async fn facts(&self, _item: &str, _q: Ask) -> ApiResult<GitFacts> {
            self.entered.notify_waiters();
            std::future::pending().await
        }
        async fn apply(
            &self,
            _item: &str,
            _operation: &str,
            _subject: &str,
            _on: &GitFacts,
            _action: GitAction,
        ) -> Applied {
            std::future::pending().await
        }
    }

    let k = Kit::new();
    let port = Arc::new(HangingGit {
        entered: tokio::sync::Notify::new(),
    });
    k.core.set_node_git(port.clone());
    let timeout = Duration::from_millis(180);
    k.core.set_rpc_timeouts(timeout, timeout, timeout);

    let i = k.item("run", "挂起 git 采集超时回归", None);
    let entered = port.entered.notified();
    let core = k.core.clone();
    let item_id = i.clone();
    let started = Instant::now();
    let task = tokio::spawn(async move { core.git_before_async(&item_id).await });

    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("git_before_async entered NodeGit::facts");

    // Core::lock must stay free while NodeGit::facts hangs.
    let lock_start = Instant::now();
    {
        let tx = k.core.tx();
        assert!(tx.db().item(&i).unwrap().is_some());
    }
    assert!(
        lock_start.elapsed() < Duration::from_millis(100),
        "Core::lock stalled during hung git_before_async"
    );

    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("git_before_async must respect git_gather_timeout, not 180s rebase deadline")
        .expect("task ok");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "git_before_async took {:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_before_async_clears_running_slot_when_future_is_cancelled() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CancelOnceGit {
        hang: AtomicBool,
        entered: tokio::sync::Notify,
    }

    #[async_trait]
    impl NodeGit for CancelOnceGit {
        fn on_node(&self, _item: &str) -> bool {
            true
        }
        async fn facts(&self, _item: &str, _q: Ask) -> ApiResult<GitFacts> {
            if self.hang.load(Ordering::SeqCst) {
                self.entered.notify_waiters();
                std::future::pending().await
            }
            Ok(GitFacts {
                revision: steve_node_api::Revision::new("rev1").unwrap(),
                head: "abc1234".into(),
                branch: Some("steve/cancel".into()),
                dirty: false,
                refs: vec![],
                ranges: vec![],
                reads: vec![],
            })
        }
        async fn apply(
            &self,
            _item: &str,
            _operation: &str,
            _subject: &str,
            _on: &GitFacts,
            _action: GitAction,
        ) -> Applied {
            Applied::Unknown("unused".into())
        }
    }

    let k = Kit::new();
    let port = Arc::new(CancelOnceGit {
        hang: AtomicBool::new(true),
        entered: tokio::sync::Notify::new(),
    });
    k.core.set_node_git(port.clone());

    let i = k.item("run", "取消 git_before_async 释放 running 槽", None);
    let entered = port.entered.notified();
    let core = k.core.clone();
    let item_id = i.clone();
    let task = tokio::spawn(async move { core.git_before_async(&item_id).await });

    tokio::time::timeout(Duration::from_secs(2), entered)
        .await
        .expect("git_before_async entered NodeGit::facts");
    assert!(
        k.core.tx().git_running(&i),
        "expected running slot while RPC is in flight"
    );

    // Abort the in-flight Future mid-await: Drop guard must clear `running` promptly.
    task.abort();
    let _ = task.await;
    steve_runtime::testkit::eventually_sync("running slot cleared after cancellation", || {
        !k.core.tx().git_running(&i)
    })
    .await;

    // A subsequent gather succeeds immediately instead of being wedged for 5 minutes.
    port.hang.store(false, Ordering::SeqCst);
    k.core.git_before_async(&i).await;
    let tx = k.core.tx();
    assert!(!tx.git_running(&i));
    assert!(tx.git_fresh(&i));
}

struct CountingGit {
    calls: std::sync::atomic::AtomicUsize,
}

impl CountingGit {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl NodeGit for CountingGit {
    fn on_node(&self, _item: &str) -> bool {
        true
    }
    async fn facts(&self, _item: &str, _q: Ask) -> ApiResult<GitFacts> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(GitFacts {
            revision: steve_node_api::Revision::new("rev1").unwrap(),
            head: "abc1234".into(),
            branch: Some("steve/decision".into()),
            dirty: false,
            refs: vec![],
            ranges: vec![],
            reads: vec![],
        })
    }
    async fn apply(
        &self,
        _item: &str,
        _operation: &str,
        _subject: &str,
        _on: &GitFacts,
        _action: GitAction,
    ) -> Applied {
        Applied::Unknown("unused".into())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_before_decision_async_skips_cross_workspace_stale_and_invalid_requests() {
    let k = Kit::new();
    let port = CountingGit::new();
    k.core.set_node_git(port.clone());

    let i = k.item("run", "决断前校验工作区与版本", None);
    let did = k.decision(&i, None, "accept", "item", &["pass", "rework"]);
    let d = k.db().decision(&did).unwrap().unwrap();
    let other_caller = steve_modules::Caller {
        ws: "ws_other".into(),
        me: "me".into(),
    };
    let owner_caller = steve_modules::Caller {
        ws: WS.into(),
        me: "me".into(),
    };

    // Wrong workspace -> must not touch Node.
    k.core
        .git_before_decision_async(
            crate::DecisionGitCaller::User(&other_caller),
            &d.id,
            Some(d.revision),
            "pass",
        )
        .await
        .expect("cross-workspace request returns Ok(()) without RPC");
    assert_eq!(port.count(), 0);

    // Stale revision -> must not touch Node.
    k.core
        .git_before_decision_async(
            crate::DecisionGitCaller::User(&owner_caller),
            &d.id,
            Some(d.revision + 1),
            "pass",
        )
        .await
        .expect("stale revision skips without RPC");
    assert_eq!(port.count(), 0);

    // Invalid choice -> must not touch Node.
    k.core
        .git_before_decision_async(
            crate::DecisionGitCaller::User(&owner_caller),
            &d.id,
            Some(d.revision),
            "bogus",
        )
        .await
        .expect("invalid choice skips without RPC");
    assert_eq!(port.count(), 0);

    // Valid open decision in the caller's workspace -> gathers once.
    k.core
        .git_before_decision_async(
            crate::DecisionGitCaller::User(&owner_caller),
            &d.id,
            Some(d.revision),
            "pass",
        )
        .await
        .expect("valid owner request gathers once");
    assert_eq!(port.count(), 1);

    // Once resolved, repeated calls must not touch Node.
    k.core
        .store()
        .store()
        .write(|w| {
            let mut rows = steve_store::DecisionRows(w);
            rows.apply(
                &d,
                steve_store::decision_repo::DecisionChange::Resolve,
                &json!({"choice": "pass"}),
                None,
            )
        })
        .unwrap();
    k.core
        .git_before_decision_async(
            crate::DecisionGitCaller::User(&owner_caller),
            &d.id,
            None,
            "pass",
        )
        .await
        .expect("resolved decision skips without RPC");
    assert_eq!(port.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_before_decision_async_enforces_release_owner_and_delegated_gates() {
    let k = Kit::new();
    let port = CountingGit::new();
    k.core.set_node_git(port.clone());

    let i = k.item("run", "发布与委派审批前置权限门禁", None);
    let s = k.session(&i, "idle");
    let release_did = k.release_decision(&i, Some(&s), "steve/rel");
    let release_d = k.db().decision(&release_did).unwrap().unwrap();
    let accept_did = k.decision(&i, Some(&s), "accept", "item", &["pass", "rework"]);
    let accept_d = k.db().decision(&accept_did).unwrap().unwrap();

    let guest_id = steve_store::testkit::hub::api::seed_member_session(
        k.db().store(),
        "sub_guest_git",
        "Guest",
        &[WS],
        "tok_guest_git",
    )
    .unwrap();
    let guest_caller = steve_modules::Caller {
        ws: WS.into(),
        me: guest_id,
    };
    let svc_caller = steve_modules::Caller {
        ws: WS.into(),
        me: "svc:bot".into(),
    };
    steve_store::testkit::hub::api::seed_principal_session(
        k.db().store(),
        &svc_caller.me,
        "sub_svc_git",
        "SvcBot",
        "owner",
        WS,
        "owner",
        "tok_svc_git",
    )
    .unwrap();
    let ws_only_owner_caller = steve_modules::Caller {
        ws: WS.into(),
        me: "ws_only_owner_git".into(),
    };
    steve_store::testkit::hub::api::seed_principal_session(
        k.db().store(),
        &ws_only_owner_caller.me,
        "sub_ws_owner_git",
        "WsOnlyOwner",
        "member",
        WS,
        "owner",
        "tok_ws_owner_git",
    )
    .unwrap();
    let spoofed_delegated = steve_modules::Caller {
        ws: WS.into(),
        me: steve_types::DELEGATED_APPROVAL_ACTOR.into(),
    };
    let owner_caller = steve_modules::Caller {
        ws: WS.into(),
        me: "owner_git".into(),
    };
    steve_store::testkit::hub::api::seed_principal_session(
        k.db().store(),
        &owner_caller.me,
        "sub_owner_git",
        "Owner",
        "owner",
        WS,
        "owner",
        "tok_owner_git",
    )
    .unwrap();

    // 1. Non-owner member, workspace-only owner, service principal, and spoofed delegated actor on
    //    release card -> 403, 0 Node RPCs.
    for caller in [
        &guest_caller,
        &ws_only_owner_caller,
        &svc_caller,
        &spoofed_delegated,
    ] {
        let err = k
            .core
            .git_before_decision_async(
                crate::DecisionGitCaller::User(caller),
                &release_d.id,
                Some(release_d.revision),
                "yes",
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::CoreError::Status(403, _)),
            "expected 403 for {:?}, got {err:?}",
            caller.me
        );
        assert_eq!(port.count(), 0);
    }

    // 2. Delegated caller can never slip past release approval gate -> 403, 0 Node RPCs.
    let err = k
        .core
        .git_before_decision_async(
            crate::DecisionGitCaller::Delegated {
                ws: WS,
                category: steve_types::DelegatedApprovalCategory::Acceptance,
                confidence_pct: Some(95),
            },
            &release_d.id,
            Some(release_d.revision),
            "yes",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, crate::CoreError::Status(403, _)),
        "expected 403 for delegated release approval, got {err:?}"
    );
    assert_eq!(port.count(), 0);

    // 3. Real release_owner on release card -> allowed, gathers once.
    k.core
        .git_before_decision_async(
            crate::DecisionGitCaller::User(&owner_caller),
            &release_d.id,
            Some(release_d.revision),
            "yes",
        )
        .await
        .expect("release_owner allowed");
    assert_eq!(port.count(), 1);

    // 4. Delegated path on eligible acceptance card: skipped while policy disabled, allowed once active,
    //    and rejected fail-closed on mismatched category.
    k.core
        .git_before_decision_async(
            crate::DecisionGitCaller::Delegated {
                ws: WS,
                category: steve_types::DelegatedApprovalCategory::Acceptance,
                confidence_pct: Some(95),
            },
            &accept_d.id,
            Some(accept_d.revision),
            "pass",
        )
        .await
        .expect("inactive delegated policy skips without error");
    assert_eq!(port.count(), 1);

    k.core
        .store()
        .store()
        .write(|w| {
            steve_store::delegated_approval::set_policy(
                w,
                WS,
                &owner_caller.me,
                0,
                true,
                85,
                steve_types::DelegatedApprovalCategories::default(),
                crate::util::now(),
            )
        })
        .unwrap();

    k.core
        .git_before_decision_async(
            crate::DecisionGitCaller::Delegated {
                ws: WS,
                category: steve_types::DelegatedApprovalCategory::Acceptance,
                confidence_pct: Some(95),
            },
            &accept_d.id,
            Some(accept_d.revision),
            "pass",
        )
        .await
        .expect("active delegated policy prefetches git for eligible acceptance card");
    assert_eq!(port.count(), 2);

    let err = k
        .core
        .git_before_decision_async(
            crate::DecisionGitCaller::Delegated {
                ws: WS,
                category: steve_types::DelegatedApprovalCategory::ToolCall,
                confidence_pct: Some(95),
            },
            &accept_d.id,
            Some(accept_d.revision),
            "pass",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, crate::CoreError::Status(400, _)),
        "expected 400 on mismatched delegated category, got {err:?}"
    );
    assert_eq!(port.count(), 2);
}

/* ── what the goal asks to be shown (ST-57), for an item whose git is on a Node ── */
