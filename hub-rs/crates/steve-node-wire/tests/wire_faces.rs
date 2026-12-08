//! The Workspace and Discovery faces (N0e-E0) over the wire: they answer exactly as the Node does,
//! every new kind crosses unchanged, and a secret goes Node → Hub once.

mod common;

use std::sync::Arc;
use steve_runtime::testkit::eventually_sync;

use async_trait::async_trait;
use common::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use steve_node_api::testkit::{FakeNode, FakeSecrets, build::*};
use steve_node_api::*;
use steve_node_wire::conn::{from_value, unsupported};
use steve_node_wire::methods::*;
use steve_node_wire::testkit::pair;
use steve_node_wire::{Conn, Handler, RemoteSecrets};

fn show<T: Serialize>(r: &ApiResult<T>) -> String {
    match r {
        Ok(v) => format!("ok {}", serde_json::to_string(v).unwrap()),
        Err(e) => format!("err {}", serde_json::to_string(e).unwrap()),
    }
}

fn rel(s: &str) -> RelPath {
    RelPath::new(s).unwrap()
}

fn at(root: &str, p: &str) -> RootPath {
    RootPath {
        root: RootId::new(root).unwrap(),
        rel: rel(p),
    }
}

fn page(limit: u32) -> PageRequest {
    PageRequest {
        cursor: None,
        limit,
    }
}

fn history_ref(key: &str) -> HistoryRef {
    HistoryRef {
        harness: "claude-code".into(),
        key: key.into(),
    }
}

fn status_read() -> GitReadFact {
    GitReadFact {
        read: GitRead::Status,
        observed: "abc".into(),
        answer: GitAnswer::Status {
            entries: vec![StatusEntry {
                path: rel("src/中文.rs"),
                code: "??".into(),
            }],
            truncated: false,
            total: Some(1),
        },
    }
}

fn facts() -> GitFacts {
    GitFacts {
        revision: Revision::new("g1").unwrap(),
        head: "abc".into(),
        branch: Some("steve/st-1".into()),
        dirty: false,
        refs: vec![],
        ranges: vec![],
        reads: vec![status_read()],
    }
}

/// The same fixture on any fake: two roots, files, a history entry, a workspace with git facts.
async fn fixture(n: &FakeNode) {
    n.set_roots(vec![
        RootInfo {
            id: RootId::new("code").unwrap(),
            display: "~/code".into(),
            access: RootAccess::ReadWrite,
        },
        RootInfo {
            id: RootId::new("notes").unwrap(),
            display: "~/notes".into(),
            access: RootAccess::ReadOnly,
        },
    ]);
    n.put_file("notes", "a.md", b"hello");
    n.put_file("notes", "d/b.md", &[0u8, 1, 2, 0xff]);
    n.put_file("notes", "d/big.md", &[b'x'; 64]);
    n.scan_issue(
        "notes",
        ScanIssue::Held {
            path: rel("d/up"),
            why: HeldWhy::Outside,
        },
    );
    let source = history_ref("cc:abc");
    n.put_history(
        HistoryEntry {
            source: source.clone(),
            title: "修 bug".into(),
            directory: Some("~/code/app".into()),
            updated: Timestamp(5),
            version: Revision::new("h1").unwrap(),
            size: None,
        },
        HistoryLocation {
            source,
            display: "~/.claude/projects/app/abc.jsonl".into(),
            resume: Some(ResumeHandle::new("abc").unwrap()),
            updated: None,
            recorded_id: None,
            recorded_cwd: None,
        },
    );
    n.prepare_workspace(cmd("op_w", prepare("item:ST-1")))
        .await
        .unwrap();
    n.script_git(&workspace("n1", "item:ST-1"), facts());
}

/// Runs the faces through `n` (the fake itself, or a RemoteNode in front of it).
async fn faces(n: Arc<dyn Node>) -> Vec<String> {
    let mut out = vec![];
    out.push(show(&n.list_root(at("notes", ""), page(10)).await));
    out.push(show(&n.list_root(at("etc", ""), page(10)).await));
    out.push(show(
        &n.read_file(FileRead {
            path: FileAddress::Root(at("notes", "d/b.md")),
            expected: None,
            offset: 0,
            max: 100,
        })
        .await,
    ));
    // A peer without this face returns unsupported; never reinterpret it as fs.read.
    out.push(show(
        &n.read_artifact(ArtifactRead {
            execution: ExecutionRef::Job {
                job: JobId::new("job-art").unwrap(),
                attempt: AttemptId::new("attempt-art").unwrap(),
            },
            view_digest: Digest::sha256(b"artifact view"),
            location: rel("d/b.md"),
            expected: None,
            offset: 0,
            max: u32::MAX,
        })
        .await,
    ));
    let spec = ScanSpec {
        root: at("notes", ""),
        include: vec![],
        exclude: vec![],
        limits: ScanLimits {
            max_files: 10,
            max_file_bytes: 32,
        },
    };
    out.push(show(&n.scan(cmd("op_scan", spec.clone())).await));
    let scan = OperationId::new("op_scan").unwrap();
    let p1 = n.scan_page(scan.clone(), page(2)).await;
    out.push(show(&p1));
    let p2 = n
        .scan_page(
            scan,
            PageRequest {
                cursor: p1.unwrap().next,
                limit: 2,
            },
        )
        .await;
    out.push(show(&p2));
    let w = workspace("n1", "item:ST-1");
    out.push(show(
        &n.git_facts(GitQuery {
            workspace: w.clone(),
            refs: vec![],
            ranges: vec![],
            fetch: false,
            reads: vec![GitRead::Status],
            heads_only: false,
        })
        .await,
    ));
    let f = facts();
    let push = GitApply {
        workspace: w.clone(),
        expected: f.revision.clone(),
        expected_head: f.head.clone(),
        action: GitAction::Push {
            remote: "origin".into(),
            branch: "steve/st-1".into(),
            expected_remote: None,
            url: "https://github.com/acme/app.git".into(),
            origin_must_be: Some("acme/app".into()),
            expected_local: f.head.clone(),
            auth: Some(SecretRef {
                id: "gh".into(),
                how: SecretDelivery::Header {
                    name: "Authorization".into(),
                },
            }),
            remote_branch: None,
        },
    };
    out.push(show(&n.git_apply(cmd("op_push", push.clone())).await));
    // resent: the same receipt, the secret not asked for again
    out.push(show(&n.git_apply(cmd("op_push", push)).await));
    out.push(show(&n.history(page(10)).await));
    out.push(show(&n.locate(history_ref("cc:abc")).await));
    out.push(show(&n.locate(history_ref("cc:/etc/passwd")).await));
    out
}

#[tokio::test]
async fn the_faces_answer_over_the_wire_exactly_like_the_node() {
    let direct = FakeNode::new("n1");
    let direct_secrets = Arc::new(FakeSecrets::default());
    direct_secrets.give("op_push", "gh", b"basic xyz");
    direct.connect_secrets(direct_secrets.clone());
    fixture(&direct).await;
    let a = faces(direct.clone()).await;

    let fake = FakeNode::new("n1");
    let hub_secrets = Arc::new(FakeSecrets::default());
    hub_secrets.give("op_push", "gh", b"basic xyz");
    let w = wire_with(fake.clone(), 1, Some(hub_secrets.clone()));
    // the Node takes its secrets from the Hub over the same link
    fake.connect_secrets(Arc::new(RemoteSecrets(w.link.clone())));
    fixture(&fake).await;
    let b = faces(w.remote.clone()).await;

    assert_eq!(a.len(), b.len());
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        assert_eq!(x, y, "step {i}");
    }
    assert!(a[0].starts_with("ok"), "{}", a[0]);
    assert!(a[3].contains("unsupported"), "old face refused: {}", a[3]);
    assert!(a[8].starts_with("ok"), "the push went through: {}", a[8]);
    assert!(a[12].contains("invalid"), "a forged key: {}", a[12]);
    assert_eq!(direct_secrets.taken(), hub_secrets.taken());
    assert_eq!(hub_secrets.taken().len(), 1);
    assert_eq!(direct.log(), fake.log());
}

/// A remote Node never offers secret files; a command goes to it, and runs as its own policy says
/// (B4: the Node refuses it unless its owner let commands run there). The Hub's own Node in a
/// process of its own (colocated, B1) keeps what it offers.
#[tokio::test]
async fn a_remote_node_never_offers_secret_files_and_decides_its_commands() {
    let fake = FakeNode::new("n1");
    fake.set_features(vec![FEATURE_SECRET_FILE.into(), "other".into()]);
    fake.prepare_workspace(cmd("op_w", prepare("item:ST-1")))
        .await
        .unwrap();
    let w = wire(fake.clone(), 1);
    let c = w.remote.probe(false).await.unwrap();
    assert_eq!(c.features, ["other"]);
    let r = w
        .remote
        .exec(cmd(
            "op_e",
            ExecSpec {
                workspace: workspace("n1", "item:ST-1"),
                command: "true".into(),
                cwd: None,
                policy: policy(),
                limits: limits(),
                env: vec![],
                secrets: vec![],
                unsandboxed: false,
                env_mode: ExecEnvMode::Inherit,
            },
        ))
        .await
        .unwrap();
    assert_eq!(r.operation.as_str(), "op_e");
    assert_eq!(fake.log().len(), 2, "the command reached the Node");
    w.remote.set_colocated(true);
    let c = w.remote.probe(false).await.unwrap();
    assert!(c.features.iter().any(|f| f == FEATURE_SECRET_FILE));
}

#[tokio::test]
async fn a_hub_without_secrets_answers_unsupported() {
    let fake = FakeNode::new("n1");
    let w = wire(fake, 1);
    let e = RemoteSecrets(w.link.clone())
        .take(OperationId::new("op_1").unwrap(), "gh".into())
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unsupported);
    assert!(w.remote.probe(false).await.is_ok(), "still up");
}

/// A `secret.take` whose answer is lost after the Hub got it may have used the secret up: the
/// command that needed it fails for good (`outcome_unknown`, no retry) instead of telling the Hub
/// to resend it into a second take. One never written is `unavailable` and may be resent as is.
#[tokio::test]
async fn a_lost_secret_take_is_never_retried_as_the_same_operation() {
    let fake = FakeNode::new("n1");
    fake.prepare_workspace(cmd("op_w", prepare("item:ST-1")))
        .await
        .unwrap();
    let hub_secrets = Arc::new(FakeSecrets::default());
    hub_secrets.give("op_e", "vault:k", b"s3cr3t");
    let w = wire_with(fake.clone(), 1, Some(hub_secrets.clone()));
    fake.connect_secrets(Arc::new(RemoteSecrets(w.link.clone())));
    // the Hub hands the secret over, its answer never arrives, then the link dies
    w.hub_faults
        .drop_responses
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let spec = ExecSpec {
        workspace: workspace("n1", "item:ST-1"),
        command: "deploy".into(),
        cwd: None,
        policy: policy(),
        limits: limits(),
        env: vec![],
        secrets: vec![SecretRef {
            id: "vault:k".into(),
            how: SecretDelivery::Env { name: "KEY".into() },
        }],
        unsandboxed: false,
        env_mode: ExecEnvMode::Inherit,
    };
    let run = tokio::spawn({
        let (fake, c) = (fake.clone(), cmd("op_e", spec.clone()));
        async move { fake.exec(c).await }
    });
    eventually_sync("the hub gave the secret", || hub_secrets.taken().len() == 1).await;
    w.node_faults.cut_now();
    let e = run.await.unwrap().unwrap_err();
    assert_eq!(e.code, Code::OutcomeUnknown, "{e}");
    assert_eq!(e.retry, Retry::Never);
    assert_eq!(fake.log().len(), 1, "the exec was not accepted");

    // never written (no link): offline, nothing taken, safe to send again
    let link = steve_node_wire::HubLink::new();
    let e = RemoteSecrets(link)
        .take(OperationId::new("op_x").unwrap(), "vault:k".into())
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unavailable);
    assert_eq!(e.retry, Retry::Later { after_ms: None });
}

// ── every new kind, as it crosses ──

/// Answers every call with its own arguments.
struct Echo;

#[async_trait]
impl Handler for Echo {
    async fn handle(&self, _method: &str, p: Value) -> ApiResult<Value> {
        Ok(p)
    }
}

struct ArtifactPeer(std::sync::Mutex<Option<ArtifactRead>>);

#[async_trait]
impl Handler for ArtifactPeer {
    async fn handle(&self, method: &str, p: Value) -> ApiResult<Value> {
        if method != ARTIFACT_READ {
            return Err(unsupported(method));
        }
        let q: ArtifactRead = from_value(p)?;
        let result = ReadChunk {
            offset: q.offset,
            bytes: b"artifact bytes".to_vec(),
            eof: true,
        };
        *self.0.lock().unwrap() = Some(q);
        Ok(serde_json::to_value(result).unwrap())
    }
}

#[tokio::test]
async fn artifact_reads_preserve_scope_and_bound_the_wire_chunk() {
    let (h, n) = pair();
    let hub = Conn::spawn(h.sink, h.stream, 1, Arc::new(Echo), opts("h"));
    let peer = Arc::new(ArtifactPeer(Default::default()));
    let _node = Conn::spawn(n.sink, n.stream, 1, peer.clone(), opts("n"));
    let remote = steve_node_wire::RemoteNode::new(NodeId::new("n1").unwrap());
    remote.attach(hub, false);
    let mut q = ArtifactRead {
        execution: exec_turn("s-art", "t-art", "a-art"),
        view_digest: Digest::sha256(b"principal view"),
        location: rel("report.txt"),
        expected: Some(Revision::new("v-art").unwrap()),
        offset: 123,
        max: u32::MAX,
    };
    let result = remote.read_artifact(q.clone()).await.unwrap();
    assert_eq!(result.bytes, b"artifact bytes");
    assert_eq!(result.offset, 123);
    q.max = steve_node_wire::envelope::CHUNK_BYTES;
    assert_eq!(*peer.0.lock().unwrap(), Some(q));
    assert_eq!(spec(ARTIFACT_READ).unwrap().lane, Lane::Bulk);
}

/// Both ends of a link that echoes (keep the second alive).
fn echo_link() -> (Arc<Conn>, Arc<Conn>) {
    let (h, n) = pair();
    let hub = Conn::spawn(h.sink, h.stream, 1, Arc::new(Echo), opts("h"));
    let node = Conn::spawn(n.sink, n.stream, 1, Arc::new(Echo), opts("n"));
    (hub, node)
}

async fn crosses<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(c: &Conn, v: T) {
    let back = c
        .call(GIT_INSPECT, serde_json::to_value(&v).unwrap(), None)
        .await
        .unwrap();
    let back: T = from_value(back).unwrap();
    assert_eq!(back, v);
}

#[tokio::test]
async fn every_new_kind_crosses_the_wire_unchanged() {
    let (c, _node) = echo_link();
    let range = RevRange {
        from: Some("main".into()),
        to: "HEAD".into(),
    };
    for r in [
        GitRead::Show {
            rev: "HEAD".into(),
            path: Some(rel("a")),
            max: 1,
        },
        GitRead::Show {
            rev: "HEAD".into(),
            path: None,
            max: 1,
        },
        GitRead::Log {
            range: range.clone(),
            max: 2,
        },
        GitRead::Diff {
            range: range.clone(),
            max: 3,
        },
        GitRead::DiffSummary {
            range: range.clone(),
            max_files: GIT_DIFF_SUMMARY_MAX_FILES,
        },
        GitRead::FileDiff {
            range: range.clone(),
            path: rel("a"),
            old_path: Some(rel("old_a")),
            max: 1024,
        },
        GitRead::IsAncestor {
            ancestor: "a".into(),
            of: "b".into(),
        },
        GitRead::Status,
        GitRead::Fingerprint,
        GitRead::TrackedIgnored { rel: rel("target") },
        GitRead::ChangedPaths {
            from: "t1".into(),
            to: "t2".into(),
            max: 10,
        },
        GitRead::Landed {
            commit: "c".into(),
            onto: "origin/main".into(),
        },
        GitRead::RemoteTags {
            remote: "origin".into(),
        },
        GitRead::RemoteUrl {
            remote: "origin".into(),
        },
        GitRead::DefaultBranch,
        GitRead::BranchUnpushed {
            branch: "steve/st-1".into(),
            max_commits: 5,
            default_branch: Some("pre-online".into()),
        },
    ] {
        crosses(&c, r).await;
    }
    let commit = CommitInfo {
        sha: "abc".into(),
        subject: "s".into(),
        author: "a".into(),
        time: Timestamp(9),
        abbrev: None,
        body: None,
    };
    for a in [
        GitAnswer::Blob {
            found: false,
            bytes: vec![0xde, 0xad],
            truncated: true,
        },
        GitAnswer::Commit {
            commit: commit.clone(),
            stat: "x".into(),
            patch: "y".into(),
            truncated: false,
        },
        GitAnswer::Log {
            commits: vec![commit],
            truncated: true,
            total: Some(250),
        },
        GitAnswer::Diff {
            stat: "1".into(),
            patch: "+".into(),
            truncated: false,
        },
        GitAnswer::DiffSummary {
            files: vec![GitDiffFileSummary {
                path: "a".into(),
                old_path: None,
                status: GitFileChangeKind::Modified,
                added: 1,
                removed: 0,
                binary: false,
            }],
            total_files: 2,
            omitted_files: 1,
            total_added: 5,
            total_removed: 2,
            truncated: true,
            merged: false,
        },
        GitAnswer::FileDiff {
            found: true,
            status: GitFileChangeKind::Renamed,
            old_path: Some("old_a".into()),
            added: 1,
            removed: 0,
            binary: false,
            patch: "@@ -1 +1 @@\n+a".into(),
            truncated: false,
        },
        GitAnswer::IsAncestor { yes: false },
        GitAnswer::Status {
            entries: vec![],
            truncated: false,
            total: Some(0),
        },
        GitAnswer::Fingerprint {
            tree: "t".into(),
            own: None,
        },
        GitAnswer::Fingerprint {
            tree: "t".into(),
            own: Some(OwnChange {
                base: "b".into(),
                patch: "-".into(),
            }),
        },
        GitAnswer::ChangedPaths {
            paths: vec!["a.rs".into()],
            truncated: false,
        },
        GitAnswer::Landed { commit: None },
        GitAnswer::Landed {
            commit: Some("c".into()),
        },
        GitAnswer::RemoteTags {
            tags: vec![("v1".into(), "c".into())],
        },
        GitAnswer::RemoteUrl { url: None },
        GitAnswer::DefaultBranch {
            branch: Some("trunk".into()),
        },
        GitAnswer::TrackedIgnored {
            ignored: false,
            tracked: true,
        },
        GitAnswer::BranchUnpushed {
            branch_exists: true,
            head_sha: Some("abc".into()),
            has_remotes: true,
            unpushed_commits: 1,
            landed_on_default: false,
            default_branch: Some("origin/main".into()),
            commits: vec![],
            files_changed: 1,
            insertions: 4,
            deletions: 1,
            changed_files: vec!["a.rs".into()],
        },
    ] {
        crosses(&c, a).await;
    }
    for i in [
        ScanIssue::Unreadable {
            path: Some(rel("u")),
        },
        ScanIssue::Unreadable { path: None },
        ScanIssue::OverLimit { count: 7 },
        ScanIssue::Held {
            path: rel("l"),
            why: HeldWhy::Outside,
        },
        ScanIssue::Held {
            path: rel("d"),
            why: HeldWhy::Denied,
        },
        ScanIssue::Held {
            path: rel("f"),
            why: HeldWhy::Unreadable,
        },
        ScanIssue::Interrupted,
    ] {
        crosses(&c, i).await;
    }
    for how in [
        SecretDelivery::Env { name: "A".into() },
        SecretDelivery::Stdin,
        SecretDelivery::File { env: "F".into() },
        SecretDelivery::Header {
            name: "Authorization".into(),
        },
    ] {
        crosses(
            &c,
            SecretRef {
                id: "s".into(),
                how,
            },
        )
        .await;
    }
    crosses(&c, RootAccess::ReadOnly).await;
    crosses(&c, RootAccess::ReadWrite).await;
    crosses(&c, SecretBytes::new(vec![1, 2, 3])).await;
    crosses(
        &c,
        HistoryLocation {
            source: history_ref("cc:abc"),
            display: "d".into(),
            resume: None,
            updated: None,
            recorded_id: None,
            recorded_cwd: None,
        },
    )
    .await;
    crosses(
        &c,
        ScanLimits {
            max_files: 1,
            max_file_bytes: 2,
        },
    )
    .await;
}

/// A request of a kind this end does not know (a newer peer's variant) is `unsupported`: nothing
/// ran. An answer it cannot read is never that: the peer did act on a command, so it is
/// `outcome_unknown` on the command's operation (ask, do not redo, do not route elsewhere).
struct Newer;

#[async_trait]
impl Handler for Newer {
    async fn handle(&self, method: &str, p: Value) -> ApiResult<Value> {
        Ok(match method {
            // an unknown receipt state from a malformed peer
            GIT_APPLY => json!({"operation": p["id"], "state": {"state": "teleported"}}),
            // an unknown read answer from a malformed peer
            GIT_INSPECT => json!({
                "revision": "g1", "head": "abc", "dirty": false,
                "reads": [{"read": {"type": "status"}, "observed": "abc",
                           "answer": {"type": "hologram"}}]
            }),
            _ => return Err(unsupported(method)),
        })
    }
}

#[tokio::test]
async fn an_answer_of_a_newer_kind_is_uncertain_not_unsupported() {
    let (h, n) = pair();
    let hub = Conn::spawn(h.sink, h.stream, 1, Arc::new(Echo), opts("h"));
    let _node = Conn::spawn(n.sink, n.stream, 1, Arc::new(Newer), opts("n"));
    let remote = steve_node_wire::RemoteNode::new(NodeId::new("n1").unwrap());
    remote.attach(hub.clone(), false);
    let ws = workspace("n1", "item:ST-1");
    let apply = GitApply {
        workspace: ws.clone(),
        expected: Revision::new("g1").unwrap(),
        expected_head: "abc".into(),
        action: GitAction::Rebase {
            onto: "origin/main".into(),
        },
    };
    let e = remote.git_apply(cmd("op_a", apply)).await.unwrap_err();
    assert_eq!(e.code, Code::OutcomeUnknown, "{e}");
    assert_eq!(e.retry, Retry::Later { after_ms: None });
    assert_eq!(
        e.params.0["operation"],
        OperationId::new("op_a").unwrap().to_string().into()
    );
    assert_eq!(e.params.0["state"], "unknown".into());
    // a read ran nothing: invalid, and never unsupported either
    let e = remote
        .git_facts(GitQuery {
            workspace: ws,
            refs: vec![],
            ranges: vec![],
            fetch: false,
            reads: vec![GitRead::Status],
            heads_only: false,
        })
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Invalid, "{e}");
    // while a request of a kind unknown here is unsupported
    let e = from_value::<GitRead>(json!({"type": "hologram"})).unwrap_err();
    assert_eq!(e.code, Code::Unsupported);
}

#[tokio::test]
async fn git_facts_gates_bounded_diff_reads_on_node_capability() {
    struct CountingNode {
        inner: Arc<FakeNode>,
        git_facts_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl Handler for CountingNode {
        async fn handle(&self, method: &str, params: Value) -> ApiResult<Value> {
            if method == GIT_INSPECT {
                self.git_facts_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            steve_node_wire::NodeServer::new(self.inner.clone())
                .handle(method, params)
                .await
        }
    }

    let n = FakeNode::new("n1");
    fixture(&n).await;
    let w = n
        .prepare_workspace(cmd(
            "op_prep_gate",
            Prepare {
                resource: "item:ST-GATE".into(),
                kind: PrepareKind::Existing {
                    dir: at("code", "app"),
                },
            },
        ))
        .await
        .unwrap();
    let ws = match w.state {
        Observed::Finished {
            result: Some(OperationResult::Workspace(v)),
            ..
        } => v.workspace,
        other => panic!("unexpected prepare state: {other:?}"),
    };
    let mut scripted = facts();
    scripted.reads.extend([
        GitReadFact {
            read: GitRead::DefaultBranch,
            observed: String::new(),
            answer: GitAnswer::DefaultBranch {
                branch: Some("main".into()),
            },
        },
        GitReadFact {
            read: GitRead::DiffSummary {
                range: RevRange {
                    from: Some("main".into()),
                    to: "HEAD".into(),
                },
                max_files: GIT_DIFF_SUMMARY_MAX_FILES,
            },
            observed: "abc".into(),
            answer: GitAnswer::DiffSummary {
                files: vec![],
                total_files: 0,
                omitted_files: 0,
                total_added: 0,
                total_removed: 0,
                truncated: false,
                merged: false,
            },
        },
        GitReadFact {
            read: GitRead::FileDiff {
                range: RevRange {
                    from: Some("main".into()),
                    to: "HEAD".into(),
                },
                path: rel("src/lib.rs"),
                old_path: None,
                max: 4096,
            },
            observed: "abc".into(),
            answer: GitAnswer::FileDiff {
                found: false,
                status: GitFileChangeKind::Modified,
                old_path: None,
                added: 0,
                removed: 0,
                binary: false,
                patch: String::new(),
                truncated: false,
            },
        },
        GitReadFact {
            read: GitRead::BranchUnpushed {
                branch: "steve/st-1".into(),
                max_commits: 5,
                default_branch: Some("pre-online".into()),
            },
            observed: "abc".into(),
            answer: GitAnswer::BranchUnpushed {
                branch_exists: true,
                head_sha: Some("abc".into()),
                has_remotes: true,
                unpushed_commits: 1,
                landed_on_default: false,
                default_branch: Some("origin/main".into()),
                commits: vec![],
                files_changed: 1,
                insertions: 4,
                deletions: 1,
                changed_files: vec!["src/lib.rs".into()],
            },
        },
    ]);
    n.script_git(&ws, scripted);

    // 1. Legacy peer without FEATURE_GIT_BOUNDED_DIFF: v0.17 reads (`Status`, `DefaultBranch`)
    //    succeed; new bounded-diff reads fail locally with Code::Unsupported without ever sending
    //    git.inspect over the wire.
    n.set_features(vec![]);
    let counter = Arc::new(CountingNode {
        inner: n.clone(),
        git_facts_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let (h, peer) = pair();
    let hub_conn = Conn::spawn(h.sink, h.stream, 1, Arc::new(Echo), opts("h"));
    let _node_conn = Conn::spawn(peer.sink, peer.stream, 1, counter.clone(), opts("n"));
    let remote = steve_node_wire::RemoteNode::new(NodeId::new("n1").unwrap());
    remote.attach(hub_conn, false);

    let legacy_ok = remote
        .git_facts(GitQuery {
            workspace: ws.clone(),
            refs: vec![],
            ranges: vec![],
            fetch: false,
            reads: vec![GitRead::Status],
            heads_only: false,
        })
        .await
        .expect("legacy GitRead::Status works on old Node");
    assert_eq!(legacy_ok.reads.len(), 1);

    let default_branch_ok = remote
        .git_facts(GitQuery {
            workspace: ws.clone(),
            refs: vec![],
            ranges: vec![],
            fetch: false,
            reads: vec![GitRead::DefaultBranch],
            heads_only: true,
        })
        .await
        .expect("v0.17 GitRead::DefaultBranch must not be gated behind FEATURE_GIT_BOUNDED_DIFF");
    assert_eq!(
        default_branch_ok.reads[0].answer,
        GitAnswer::DefaultBranch {
            branch: Some("main".into()),
        }
    );
    assert_eq!(
        counter
            .git_facts_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );

    for read in [
        GitRead::DiffSummary {
            range: RevRange {
                from: Some("main".into()),
                to: "HEAD".into(),
            },
            max_files: GIT_DIFF_SUMMARY_MAX_FILES,
        },
        GitRead::FileDiff {
            range: RevRange {
                from: Some("main".into()),
                to: "HEAD".into(),
            },
            path: rel("src/lib.rs"),
            old_path: None,
            max: 4096,
        },
        GitRead::BranchUnpushed {
            branch: "steve/st-1".into(),
            max_commits: 5,
            default_branch: Some("pre-online".into()),
        },
    ] {
        let err = remote
            .git_facts(GitQuery {
                workspace: ws.clone(),
                refs: vec![],
                ranges: vec![],
                fetch: false,
                reads: vec![read],
                heads_only: true,
            })
            .await
            .expect_err("bounded diff read must be gated off on old Node");
        assert_eq!(err.code, Code::Unsupported);
    }
    assert_eq!(
        counter
            .git_facts_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "gated bounded-diff reads must never be sent to old Node"
    );

    // 2. Upgraded link advertising FEATURE_GIT_BOUNDED_DIFF + FEATURE_GIT_UNPUSHED allows all new reads through.
    n.set_features(vec![
        FEATURE_GIT_BOUNDED_DIFF.into(),
        FEATURE_GIT_UNPUSHED.into(),
    ]);
    let (h2, peer2) = pair();
    let hub_conn2 = Conn::spawn(h2.sink, h2.stream, 2, Arc::new(Echo), opts("h"));
    let _node_conn2 = Conn::spawn(peer2.sink, peer2.stream, 2, counter.clone(), opts("n"));
    remote.attach(hub_conn2, false);

    let new_ok = remote
        .git_facts(GitQuery {
            workspace: ws,
            refs: vec![],
            ranges: vec![],
            fetch: false,
            reads: vec![
                GitRead::DefaultBranch,
                GitRead::DiffSummary {
                    range: RevRange {
                        from: Some("main".into()),
                        to: "HEAD".into(),
                    },
                    max_files: GIT_DIFF_SUMMARY_MAX_FILES,
                },
                GitRead::FileDiff {
                    range: RevRange {
                        from: Some("main".into()),
                        to: "HEAD".into(),
                    },
                    path: rel("src/lib.rs"),
                    old_path: None,
                    max: 4096,
                },
                GitRead::BranchUnpushed {
                    branch: "steve/st-1".into(),
                    max_commits: 5,
                    default_branch: Some("pre-online".into()),
                },
            ],
            heads_only: true,
        })
        .await
        .expect("capable Node serves bounded diff and unpushed reads");
    assert_eq!(new_ok.reads.len(), 4);
    assert_eq!(
        counter
            .git_facts_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        3
    );
}
