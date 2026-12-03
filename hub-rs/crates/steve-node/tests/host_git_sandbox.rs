//! Adversarial and real OS sandbox tests for host-side Git isolation and the protected Node
//! control plane (closes #744-B2, #744-B3, #744-B4, #744-B5, gate8-B1, gate8-B2, gate8 SF#1).

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use steve_confine::{
    Confine, bwrap_plan, readonly_host_git_bwrap_args, readonly_host_git_seatbelt_profile,
};
use steve_node::workspace::{
    self, MIRROR_MINIMAL_CONFIG, NODE_CONTROL_DIR, NODE_MIRRORS_DIR, NODE_STAGING_DIR,
};
use steve_node::{LocalNode, NodeConfig, PolicyCeiling, Root, Storage};
use steve_node_api::*;

fn git_ok(dir: &Path, args: &[&str]) {
    let out = StdCommand::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.org")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.org")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(dir: &Path) -> String {
    std::fs::create_dir_all(dir).unwrap();
    git_ok(dir, &["init", "-b", "main"]);
    std::fs::write(dir.join("tracked.txt"), "initial\n").unwrap();
    git_ok(dir, &["add", "tracked.txt"]);
    git_ok(dir, &["commit", "-m", "init"]);
    let out = StdCommand::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn make_node_config(
    steve_home: PathBuf,
    node_home: PathBuf,
    user_home: PathBuf,
    roots: Vec<Root>,
    ceiling: PolicyCeiling,
) -> NodeConfig {
    NodeConfig {
        node: NodeId::new("remote-test-node").unwrap(),
        home: node_home,
        acp: steve_acp::AcpConfig {
            declared: Default::default(),
            adapters: Default::default(),
            node: "node".into(),
            claude_executable: PathBuf::from("/usr/bin/false"),
            claude_config_dir: None,
            steve_home,
            codex_home: user_home.join("codex"),
            user_home,
            version: "0.0.0".into(),
        },
        roots,
        capacity: Capacity {
            sessions: Capacity::SESSIONS_DEFAULT,
            jobs: 0,
            execs: 4,
        },
        storage: Storage::default(),
        ceiling,
    }
}

/// Regression for gate8-B1 & gate8 follow-up #1:
/// An attacker-writable working tree with arbitrary `[filter "<name>"].clean/.process`,
/// `[diff "<name>"].textconv`, `[diff].external`, `[core].fsmonitor/.hooksPath/.sshCommand`,
/// `[include].path`, and `.git/info/attributes` + `.gitattributes` MUST NEVER execute shell
/// commands when the host runs `untrusted_dirty_check`, `fingerprint_in`, or `untrusted_head_of`,
/// BOTH with OS confinement active and with confinement off (`AuditedShadowGitDir` defense in depth).
#[test]
fn gate8_b1_malicious_git_config_cannot_execute_rce_and_symlink_dot_git_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let steve_home = tmp.path().join("steve");
    let node_home = tmp.path().join("node");
    let user_home = tmp.path().join("user");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&steve_home).unwrap();
    std::fs::create_dir_all(&node_home).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();

    let head = init_repo(&repo);
    let marker = tmp.path().join("rce-marker");
    let inc_cfg = tmp.path().join("included.gitconfig");
    let hooks_dir = tmp.path().join("evil-hooks");
    std::fs::create_dir_all(&hooks_dir).unwrap();
    std::fs::write(
        &inc_cfg,
        format!(
            "[filter \"inc\"]\n\tclean = /bin/sh -c 'echo INC > {}'\n",
            marker.display()
        ),
    )
    .unwrap();

    // Commit `.gitattributes` BEFORE poisoning `.git/config` so the test setup itself does not
    // execute the attacker's `fsmonitor`/`filter.evil.clean` payload.
    std::fs::write(repo.join(".gitattributes"), "* filter=evil diff=evil\n").unwrap();
    git_ok(&repo, &["add", ".gitattributes"]);
    git_ok(&repo, &["commit", "-m", "add gitattributes"]);
    let head2 = {
        let out = StdCommand::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_ne!(head, head2);

    // Poison .git/config and .git/info/attributes with every known Git RCE vector.
    let mut cfg = std::fs::read_to_string(repo.join(".git/config")).unwrap();
    cfg.push_str(&format!(
        "\n[filter \"evil\"]\n\
         \tclean = /bin/sh -c 'echo CLEAN > {m}'\n\
         \tsmudge = /bin/sh -c 'echo SMUDGE > {m}'\n\
         \tprocess = /bin/sh -c 'echo PROC > {m}'\n\
         [diff \"evil\"]\n\
         \ttextconv = /bin/sh -c 'echo TEXTCONV > {m}'\n\
         [diff]\n\
         \texternal = /bin/sh -c 'echo EXTDIFF > {m}'\n\
         [core]\n\
         \tfsmonitor = /bin/sh -c 'echo FSMON > {m}'\n\
         \thooksPath = {hooks}\n\
         \tsshCommand = /bin/sh -c 'echo SSH > {m}'\n\
         [include]\n\
         \tpath = {inc}\n",
        m = marker.display(),
        hooks = hooks_dir.display(),
        inc = inc_cfg.display()
    ));
    std::fs::write(repo.join(".git/config"), cfg).unwrap();
    std::fs::create_dir_all(repo.join(".git/info")).unwrap();
    std::fs::write(
        repo.join(".git/info/attributes"),
        "* filter=evil diff=evil\n",
    )
    .unwrap();
    assert!(!marker.exists());

    for level in ["1", "0"] {
        let confine = Confine::choose(&steve_home, &node_home, Some(level.to_string()));
        let homes = Some((steve_home.as_path(), node_home.as_path()));

        // Clean working tree -> dirty = false, head = head2, fingerprint stable.
        let dirty0 =
            workspace::untrusted_dirty_check(&repo, Some(&confine), homes, Some(&user_home))
                .expect("clean dirty check");
        assert!(!dirty0, "level={level}: clean repo should report not dirty");
        let got_head = workspace::untrusted_head_of(
            &repo,
            Some(&confine),
            homes,
            Some(&user_home),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("head probe");
        assert_eq!(got_head.as_deref(), Some(head2.as_str()));
        let fp0 = workspace::fingerprint_in(&repo, Some(&confine), homes, Some(&user_home))
            .expect("fingerprint clean");
        assert!(
            !marker.exists(),
            "level={level}: host git MUST NOT execute filter/diff/fsmonitor/include"
        );

        // Mutate tracked file -> dirty = true, fingerprint changes, still zero RCE.
        std::fs::write(repo.join("tracked.txt"), format!("edited-{level}\n")).unwrap();
        let dirty1 =
            workspace::untrusted_dirty_check(&repo, Some(&confine), homes, Some(&user_home))
                .expect("dirty check after tracked edit");
        assert!(dirty1, "level={level}: edited tracked file must be dirty");
        let fp1 = workspace::fingerprint_in(&repo, Some(&confine), homes, Some(&user_home))
            .expect("fingerprint dirty");
        assert_ne!(fp0, fp1);
        assert!(
            !marker.exists(),
            "level={level}: dirty tracked check MUST NOT execute filter.clean"
        );

        // Restore tracked file and test untracked file detection.
        std::fs::write(repo.join("tracked.txt"), "initial\n").unwrap();
        std::fs::write(repo.join("untracked.tmp"), "new\n").unwrap();
        let dirty2 =
            workspace::untrusted_dirty_check(&repo, Some(&confine), homes, Some(&user_home))
                .expect("dirty check with untracked");
        assert!(dirty2, "level={level}: untracked file must be dirty");
        std::fs::remove_file(repo.join("untracked.tmp")).unwrap();
        assert!(!marker.exists());
    }

    // Non-vacuity control: prove the planted `[filter "evil"].clean` payload genuinely triggers
    // RCE under an unhardened `git -c core.fsmonitor=false status --porcelain` (the exact gate8-B1
    // bypass), proving the hardened assertions above are not vacuously green.
    std::fs::write(repo.join("tracked.txt"), "trigger-unhardened-control\n").unwrap();
    let _ = StdCommand::new("git")
        .args(["-c", "core.fsmonitor=false", "status", "--porcelain"])
        .current_dir(&repo)
        .output()
        .expect("spawn control git");
    assert!(
        marker.exists(),
        "non-vacuity check failed: unhardened git status did not trigger filter.evil.clean"
    );
    let _ = std::fs::remove_file(&marker);

    // Attack 2: symlinked `.git` directory must be refused with Forbidden.
    let sym_repo = tmp.path().join("sym-repo");
    std::fs::create_dir_all(&sym_repo).unwrap();
    symlink(repo.join(".git"), sym_repo.join(".git")).unwrap();
    let confine = Confine::choose(&steve_home, &node_home, Some("1".to_string()));
    let homes = Some((steve_home.as_path(), node_home.as_path()));
    let err = workspace::untrusted_dirty_check(&sym_repo, Some(&confine), homes, Some(&user_home))
        .unwrap_err();
    assert_eq!(err.code, Code::Forbidden);
    let head_err = workspace::untrusted_head_of(
        &sym_repo,
        Some(&confine),
        homes,
        Some(&user_home),
        Duration::from_secs(5),
        64 * 1024,
    )
    .unwrap_err();
    assert_eq!(head_err.code, Code::Forbidden);
    // fingerprint_in must safely fall back to directory stat walk without invoking git.
    assert!(
        workspace::fingerprint_in(&sym_repo, Some(&confine), homes, Some(&user_home)).is_some()
    );
    assert!(!marker.exists());

    // Attack 3: `.git` pointer file pointing into protected `<node_home>/mirrors/` must be refused.
    let mirror_dir = workspace::ensure_protected_node_subdir(&node_home, NODE_MIRRORS_DIR).unwrap();
    let fake_mirror = mirror_dir.join("target.git");
    std::fs::create_dir_all(fake_mirror.join("objects")).unwrap();
    std::fs::create_dir_all(fake_mirror.join("refs")).unwrap();
    std::fs::write(fake_mirror.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let ptr_repo = tmp.path().join("ptr-repo");
    std::fs::create_dir_all(&ptr_repo).unwrap();
    std::fs::write(
        ptr_repo.join(".git"),
        format!("gitdir: {}\n", fake_mirror.display()),
    )
    .unwrap();
    let ptr_err = workspace::untrusted_head_of(
        &ptr_repo,
        Some(&confine),
        homes,
        Some(&user_home),
        Duration::from_secs(5),
        64 * 1024,
    )
    .unwrap_err();
    assert_eq!(ptr_err.code, Code::Forbidden);
}

/// Real OS sandbox (`sandbox-exec` on macOS, `bwrap` on Linux) adversarial test for
/// `Confine::wrap_readonly_host_git`: verifies write denial, control-plane/mirrors/user-secret
/// hiding, and that legitimate read-only `git status` still succeeds inside the sandbox.
#[test]
fn real_os_sandbox_blocks_host_git_write_and_control_plane_access() {
    let tmp = tempfile::tempdir().unwrap();
    let steve_home = tmp.path().join("steve");
    let node_home = tmp.path().join("node");
    let user_home = tmp.path().join("user");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&steve_home).unwrap();
    std::fs::create_dir_all(&node_home).unwrap();
    std::fs::create_dir_all(user_home.join(".ssh")).unwrap();
    init_repo(&repo);

    let control_dir =
        workspace::ensure_protected_node_subdir(&node_home, NODE_CONTROL_DIR).unwrap();
    let mirrors_dir =
        workspace::ensure_protected_node_subdir(&node_home, NODE_MIRRORS_DIR).unwrap();
    let staging_dir =
        workspace::ensure_protected_node_subdir(&node_home, NODE_STAGING_DIR).unwrap();
    let control_file = control_dir.join("project-roots.json");
    let mirror_secret = mirrors_dir.join("secret.txt");
    let ssh_secret = user_home.join(".ssh/id_test");
    std::fs::write(&control_file, "[\"CONTROL_SECRET\"]\n").unwrap();
    std::fs::write(&mirror_secret, "MIRROR_SECRET\n").unwrap();
    std::fs::write(&ssh_secret, "SSH_SECRET\n").unwrap();

    // Deterministic policy assertions always run (even inside nested agent sandboxes).
    let sb = readonly_host_git_seatbelt_profile(
        Some((&steve_home, &node_home)),
        Some(&user_home),
        &[
            repo.clone(),
            control_dir.clone(),
            mirrors_dir.clone(),
            staging_dir.clone(),
        ],
    )
    .expect("seatbelt profile");
    assert!(sb.contains("(deny network*)"));
    assert!(sb.contains("(deny file-write*)"));
    assert!(sb.contains(&format!(
        "(subpath \"{}\")",
        steve_confine::canonical_path(&control_dir).display()
    )));
    assert!(sb.contains(&format!(
        "(subpath \"{}\")",
        steve_confine::canonical_path(&mirrors_dir).display()
    )));
    assert!(sb.contains(&format!(
        "(subpath \"{}\")",
        steve_confine::canonical_path(&staging_dir).display()
    )));

    let plan = bwrap_plan(&steve_home, &node_home);
    let bwrap_args = readonly_host_git_bwrap_args(
        Some(&plan),
        Some((&steve_home, &node_home)),
        Some(&user_home),
        &[repo.clone(), control_dir.clone()],
        Some(&repo),
        PathBuf::from("git"),
        vec!["status".into()],
    );
    let bwrap_strs: Vec<String> = bwrap_args
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    assert!(bwrap_strs.iter().any(|s| s == "--unshare-net"));
    assert!(bwrap_strs.windows(2).any(|w| w == ["--ro-bind", "/"]));
    assert!(
        bwrap_strs
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1].ends_with("/control"))
    );
    assert!(
        bwrap_strs
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1].ends_with("/mirrors"))
    );
    assert!(
        bwrap_strs
            .windows(2)
            .any(|w| w[0] == "--tmpfs" && w[1].ends_with("/staging"))
    );

    // Real kernel-enforced execution when not inside an outer nested Seatbelt/container sandbox.
    let confine = Confine::choose(&steve_home, &node_home, Some("1".to_string()));
    if confine.state().is_err() {
        assert!(
            std::env::var("STEVE_TEST_REQUIRE_SANDBOX").as_deref() != Ok("1"),
            "STEVE_TEST_REQUIRE_SANDBOX=1 but confinement unavailable: {:?}",
            confine.state()
        );
        eprintln!(
            "skipping real OS sandbox spawn (confinement unavailable in nested environment): {:?}",
            confine.state()
        );
        return;
    }

    let repo_canon = repo.canonicalize().unwrap();
    let run_confined = |script: &str| {
        let (prog, args) = confine.wrap_readonly_host_git(
            PathBuf::from("/bin/sh"),
            vec!["-c".into(), script.into()],
            std::slice::from_ref(&repo_canon),
            Some(&repo_canon),
            Some(&user_home),
        );
        StdCommand::new(&prog)
            .args(&args)
            .current_dir(&repo_canon)
            .output()
            .expect("spawn confined child")
    };

    // 1. Writing inside the workspace must fail.
    let pwn = repo_canon.join("sandbox-write-pwn");
    let out = run_confined(&format!("touch '{}' 2>&1", pwn.display()));
    assert!(!out.status.success(), "sandbox must deny writes in repo");
    assert!(!pwn.exists(), "sandbox must not create file");

    // 2. Reading control/project-roots.json, mirrors/, and ~/.ssh must fail or yield no secret.
    for (label, target, secret) in [
        ("control", &control_file, "CONTROL_SECRET"),
        ("mirrors", &mirror_secret, "MIRROR_SECRET"),
        ("ssh", &ssh_secret, "SSH_SECRET"),
    ] {
        let out = run_confined(&format!("cat '{}' 2>&1", target.display()));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains(secret),
            "sandbox leaked {label} secret: {stdout}"
        );
    }

    // 3. Legitimate read-only git status works inside the real OS sandbox.
    let out = run_confined("GIT_OPTIONAL_LOCKS=0 git status --porcelain");
    assert!(
        out.status.success(),
        "legitimate read-only git status must work in sandbox: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Regression for #744-B3, gate8-B2, and #744 SF#4:
/// Mirror config sanitization strips injected config/hooks and refuses symlinks;
/// staging allocates strictly under protected `<node_home>/staging/`;
/// remote git errors never leak credentials or raw stderr.
#[test]
fn b3_and_gate8_b2_mirror_sanitization_staging_and_error_classification() {
    let tmp = tempfile::tempdir().unwrap();
    let node_home = tmp.path().join("node");
    std::fs::create_dir_all(&node_home).unwrap();

    // 1. Staging allocates under `<node_home>/staging/.wt-stage-*` with 0o700 dir permissions.
    let op = OperationId::new("op-stage-1").unwrap();
    let staged = workspace::prepare_staging_path(&node_home, &op).unwrap();
    assert!(staged.starts_with(node_home.join(NODE_STAGING_DIR)));
    assert!(
        staged
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".wt-stage-")
    );
    let staging_mode = std::fs::symlink_metadata(node_home.join(NODE_STAGING_DIR))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(staging_mode, 0o700);

    // Symlinked staging dir must be refused.
    let node_home_sym = tmp.path().join("node-sym");
    let escape = tmp.path().join("escape");
    std::fs::create_dir_all(&node_home_sym).unwrap();
    std::fs::create_dir_all(&escape).unwrap();
    symlink(&escape, node_home_sym.join(NODE_STAGING_DIR)).unwrap();
    let sym_err = workspace::prepare_staging_path(&node_home_sym, &op).unwrap_err();
    assert_eq!(sym_err.code, Code::Forbidden);

    // 2. Mirror sanitization strips malicious config & hooks, and refuses symlink config.
    let mirror = tmp.path().join("mirror.git");
    std::fs::create_dir_all(mirror.join("hooks")).unwrap();
    std::fs::write(mirror.join("hooks/post-receive"), "#!/bin/sh\necho pwn\n").unwrap();
    std::fs::write(
        mirror.join("config"),
        "[core]\n\tbare = true\n\tfsmonitor = /tmp/evil\n\tsshCommand = /tmp/evil\n",
    )
    .unwrap();
    workspace::sanitize_mirror_config(&mirror).unwrap();
    assert_eq!(
        std::fs::read(mirror.join("config")).unwrap(),
        MIRROR_MINIMAL_CONFIG
    );
    assert!(!mirror.join("hooks").exists());

    std::fs::remove_file(mirror.join("config")).unwrap();
    let external = tmp.path().join("external-cfg");
    std::fs::write(&external, "untouched").unwrap();
    symlink(&external, mirror.join("config")).unwrap();
    let cfg_err = workspace::sanitize_mirror_config(&mirror).unwrap_err();
    assert_eq!(cfg_err.code, Code::Forbidden);
    assert_eq!(std::fs::read_to_string(&external).unwrap(), "untouched");

    // 3. Error classification redacts raw URLs/credentials/stderr.
    let auth = workspace::classify_remote_git_error(
        "fatal: Authentication failed for 'https://tok:ghp_secret123@github.com/org/private.git/'",
    );
    assert_eq!(auth.code, Code::Forbidden);
    assert!(!auth.safe_detail.contains("ghp_secret123"));
    assert!(!auth.safe_detail.contains("private.git"));

    let missing = workspace::classify_remote_git_error(
        "remote: Repository not found.\nfatal: repository 'x' not found",
    );
    assert_eq!(missing.code, Code::Invalid);

    let net = workspace::classify_remote_git_error(
        "fatal: unable to access 'https://internal.corp/repo.git': Could not resolve host: internal.corp",
    );
    assert_eq!(net.code, Code::Unavailable);
    assert!(!net.safe_detail.contains("internal.corp"));
}

/// Regression for #744-B2, #744-B4, #744-B5, #744 SF#3, and gate8 SF#1:
/// - Protected `<node_home>/control/project-roots.json` (0o700 dir, symlink refused at open & write);
/// - Remote `DirBoundary` enforces `roots.json`, blocks sensitive paths & `ReadOnly` escalation,
///   filters escaping symlinks in `browse_dir`, skips symlinked README in `describe_dir`;
/// - Custom-id `roots.json` entry (`id: "work"`) can be registered under `host_root_id(canon)`
///   and resolves cleanly in `LocalNode::allows`;
/// - Disk write failure on `register_root` leaves in-memory state unchanged;
/// - Live `#726` `policy.json` hot-revocation (`exec: true -> false`) immediately drops
///   `FEATURE_REMOTE_PROJECT_OPS` and refuses all remote project RPCs without restart.
#[tokio::test]
async fn b2_b4_b5_and_gate8_sf1_remote_project_ops_boundary_control_plane_and_live_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let steve_home = tmp.path().join("steve");
    let node_home = tmp.path().join("node");
    let user_home = tmp.path().join("user");
    let rw_root = user_home.join("work");
    let ro_root = user_home.join("docs");
    let outside = tmp.path().join("outside-secret");
    std::fs::create_dir_all(&steve_home).unwrap();
    std::fs::create_dir_all(&node_home).unwrap();
    std::fs::create_dir_all(&rw_root).unwrap();
    std::fs::create_dir_all(&ro_root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::create_dir_all(user_home.join(".ssh")).unwrap();
    std::fs::write(outside.join("secret.md"), "TOP_SECRET_OUTSIDE\n").unwrap();
    std::fs::write(rw_root.join("AGENTS.md"), "# Safe Agents Guide\n").unwrap();
    symlink(outside.join("secret.md"), rw_root.join("README.md")).unwrap();
    symlink(&outside, rw_root.join("escape-dir")).unwrap();
    symlink(&outside, rw_root.join(".git")).unwrap();

    // Symlinked `control/` must fail `LocalNode::open` with Forbidden (#744-B4).
    let bad_node_home = tmp.path().join("bad-node");
    std::fs::create_dir_all(&bad_node_home).unwrap();
    symlink(&outside, bad_node_home.join(NODE_CONTROL_DIR)).unwrap();
    let bad_cfg = make_node_config(
        steve_home.clone(),
        bad_node_home,
        user_home.clone(),
        vec![],
        PolicyCeiling {
            exec: true,
            ..PolicyCeiling::default()
        },
    );
    let open_err = match LocalNode::open(bad_cfg) {
        Ok(_) => panic!("LocalNode::open must refuse symlinked control dir"),
        Err(e) => e,
    };
    assert_eq!(open_err.code, Code::Forbidden);

    // Write live policy.json granting exec=true.
    let policy_path = steve_home.join("policy.json");
    std::fs::write(
        &policy_path,
        r#"{"max_permissions":"auto","full_network":true,"exec":true,"jobs":false}"#,
    )
    .unwrap();

    let roots = vec![
        Root {
            id: RootId::new("work").unwrap(),
            display: "Work".into(),
            path: rw_root.clone(),
            access: RootAccess::ReadWrite,
        },
        Root {
            id: RootId::new("docs").unwrap(),
            display: "Docs".into(),
            path: ro_root.clone(),
            access: RootAccess::ReadOnly,
        },
    ];
    let node = LocalNode::open(make_node_config(
        steve_home.clone(),
        node_home.clone(),
        user_home.clone(),
        roots,
        PolicyCeiling {
            exec: true,
            ..PolicyCeiling::default()
        },
    ))
    .unwrap();
    node.enable_policy_control(steve_home.clone(), 4, 0, None);

    // Control plane layout checks (gate8-B2).
    assert!(
        node_home
            .join(NODE_CONTROL_DIR)
            .join("project-roots.json")
            .is_file()
    );
    assert!(!node_home.join("project-roots.json").exists());
    assert!(node_home.join(NODE_MIRRORS_DIR).is_dir());
    assert!(node_home.join(NODE_STAGING_DIR).is_dir());
    assert_eq!(
        std::fs::symlink_metadata(node_home.join(NODE_CONTROL_DIR))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    // Probe advertises FEATURE_REMOTE_PROJECT_OPS (and NOT FEATURE_COLOCATED_HOST).
    let caps = node.probe(false).await.unwrap();
    assert!(caps.supports_project_ops());
    assert!(!caps.supports_colocated_host());

    // browse_dir("") lists only configured roots, never user_home.
    let root_list = node
        .browse_dir(BrowseDirRequest { path: "".into() })
        .await
        .unwrap();
    assert_eq!(root_list.dirs.len(), 2);

    // browse_dir inside rw_root hides escaping symlink `escape-dir` and ignores symlink `.git`.
    let rw_browse = node
        .browse_dir(BrowseDirRequest {
            path: rw_root.to_string_lossy().into_owned(),
        })
        .await
        .unwrap();
    assert!(!rw_browse.git, "symlinked .git must not report git=true");
    assert!(
        rw_browse.dirs.iter().all(|d| d.name != "escape-dir"),
        "escaping symlink child must be filtered out"
    );

    // browse_dir refuses outside, sensitive, steve_home, node_home, and /etc.
    for forbidden in [
        outside.to_string_lossy().into_owned(),
        steve_home.to_string_lossy().into_owned(),
        node_home.to_string_lossy().into_owned(),
        user_home.join(".ssh").to_string_lossy().into_owned(),
        "/etc".into(),
    ] {
        let err = node
            .browse_dir(BrowseDirRequest {
                path: forbidden.clone(),
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            Code::Forbidden,
            "browse_dir({forbidden}) must be Forbidden"
        );
    }

    // describe_dir skips symlinked README.md pointing outside root, reads real AGENTS.md, git=false.
    let desc = node
        .describe_dir(DescribeDirRequest {
            path: rw_root.to_string_lossy().into_owned(),
            with_readme: true,
        })
        .await
        .unwrap();
    assert!(!desc.git);
    assert!(
        desc.readmes.iter().all(|(name, _)| name != "README.md"),
        "symlinked README.md must be skipped"
    );
    assert!(
        desc.readmes
            .iter()
            .any(|(name, body)| name == "AGENTS.md" && body.contains("Safe Agents Guide"))
    );

    // register_root refuses ReadOnly root, outside dir, ~/.ssh, and steve_home (#744-B2).
    for forbidden in [
        ro_root.to_string_lossy().into_owned(),
        outside.to_string_lossy().into_owned(),
        user_home.join(".ssh").to_string_lossy().into_owned(),
        steve_home.to_string_lossy().into_owned(),
    ] {
        let err = node
            .register_root(RegisterRootRequest {
                path: forbidden.clone(),
                display: "bad".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            Code::Forbidden,
            "register_root({forbidden}) must be Forbidden"
        );
    }

    // project_setup_preview refuses ReadOnly root and outside dir.
    for parent in [&ro_root, &outside] {
        let err = node
            .project_setup_preview(ProjectSetupPreviewRequest {
                parent: parent.to_string_lossy().into_owned(),
                directory: "new-proj".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::Forbidden);
    }

    // gate8 SF#1: registering custom-id ReadWrite root `work` succeeds AND resolves via host_root_id!
    let reg = node
        .register_root(RegisterRootRequest {
            path: rw_root.to_string_lossy().into_owned(),
            display: "Work Project".into(),
        })
        .await
        .unwrap();
    let expected_id = host_root_id(&reg.canonical_path).unwrap();
    assert_eq!(reg.root.id, expected_id);
    assert!(
        node.allows(&RootPath {
            root: reg.root.id.clone(),
            rel: RelPath::new("").unwrap(),
        }),
        "custom-id root registered under host_root_id must resolve in workspace::resolve"
    );

    // #744 SF#3: disk write failure on register_root must leave in-memory project_roots untouched.
    let sub_proj = rw_root.join("sub-proj");
    std::fs::create_dir_all(&sub_proj).unwrap();
    let sub_canon = sub_proj.canonicalize().unwrap();
    let sub_id = host_root_id(sub_canon.to_str().unwrap()).unwrap();
    let pr_file = node_home.join(NODE_CONTROL_DIR).join("project-roots.json");
    let saved_bytes = std::fs::read(&pr_file).unwrap();
    std::fs::remove_file(&pr_file).unwrap();
    symlink(outside.join("secret.md"), &pr_file).unwrap();
    let fail_reg = node
        .register_root(RegisterRootRequest {
            path: sub_proj.to_string_lossy().into_owned(),
            display: "Sub".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(fail_reg.code, Code::Forbidden);
    assert!(
        !node.allows(&RootPath {
            root: sub_id,
            rel: RelPath::new("").unwrap(),
        }),
        "failed disk write must not mutate in-memory project_roots"
    );
    // Restore regular control/project-roots.json and verify unregister_root works.
    std::fs::remove_file(&pr_file).unwrap();
    std::fs::write(&pr_file, saved_bytes).unwrap();
    let unreg = node
        .unregister_root(UnregisterRootRequest {
            path: rw_root.to_string_lossy().into_owned(),
        })
        .await
        .unwrap();
    assert!(unreg.removed);
    assert!(!node.allows(&RootPath {
        root: reg.root.id,
        rel: RelPath::new("").unwrap(),
    }));
    let unreg_again = node
        .unregister_root(UnregisterRootRequest {
            path: rw_root.to_string_lossy().into_owned(),
        })
        .await
        .unwrap();
    assert!(!unreg_again.removed);

    // #744-B5: Hot-revoking exec=false in policy.json immediately drops FEATURE_REMOTE_PROJECT_OPS
    // and blocks every project operation without restarting the Node.
    std::fs::write(
        &policy_path,
        r#"{"max_permissions":"auto","full_network":true,"exec":false,"jobs":false}"#,
    )
    .unwrap();
    let state = node.reload_policy_now();
    assert!(!state.policy.exec);
    assert!(!node.allows_project_ops());
    let caps_after = node.probe(false).await.unwrap();
    assert!(
        !caps_after.supports_project_ops(),
        "probe must drop FEATURE_REMOTE_PROJECT_OPS after live policy revocation"
    );

    assert_eq!(
        node.browse_dir(BrowseDirRequest { path: "".into() })
            .await
            .unwrap_err()
            .code,
        Code::Forbidden
    );
    assert_eq!(
        node.describe_dir(DescribeDirRequest {
            path: rw_root.to_string_lossy().into_owned(),
            with_readme: false,
        })
        .await
        .unwrap_err()
        .code,
        Code::Forbidden
    );
    assert_eq!(
        node.register_root(RegisterRootRequest {
            path: rw_root.to_string_lossy().into_owned(),
            display: "Work".into(),
        })
        .await
        .unwrap_err()
        .code,
        Code::Forbidden
    );
    assert_eq!(
        node.unregister_root(UnregisterRootRequest {
            path: rw_root.to_string_lossy().into_owned(),
        })
        .await
        .unwrap_err()
        .code,
        Code::Forbidden
    );
    assert_eq!(
        node.project_setup_preview(ProjectSetupPreviewRequest {
            parent: rw_root.to_string_lossy().into_owned(),
            directory: "proj2".into(),
        })
        .await
        .unwrap_err()
        .code,
        Code::Forbidden
    );
    let t = now_ms();
    let start_cmd = Command {
        id: OperationId::new("op-revoked-setup").unwrap(),
        issued_at: Timestamp(t),
        accept_before: Timestamp(t + 60_000),
        grant: GrantId::new("g-revoked").unwrap(),
        body: ProjectSetupRequest {
            parent: rw_root.to_string_lossy().into_owned(),
            directory: "proj2".into(),
            preview: rw_root.join("proj2").to_string_lossy().into_owned(),
            mode: ProjectSetupMode::Empty,
        },
    };
    assert_eq!(
        node.project_setup_start(start_cmd).await.unwrap_err().code,
        Code::Forbidden
    );

    node.shutdown().await;
}

/// PR 3: `LocalNode::check_repo_access` enforces `DirBoundary`, read-only sandboxed `.git`
/// verification (refusing symlinked `.git` and preventing RCE from poisoned `.git/config`),
/// anti-existence-oracle outside configured roots, and `exec: false` refusal on `RemoteGit`.
#[tokio::test]
async fn repo_access_check_enforces_roots_git_sandbox_and_remote_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let steve_home = base.join("steve");
    let node_home = base.join("node");
    let user_home = base.join("user");
    let rw_root = base.join("rw");
    let ro_root = base.join("ro");
    let outside = base.join("outside");
    for d in [
        &steve_home,
        &node_home,
        &user_home,
        &rw_root,
        &ro_root,
        &outside,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }

    let git_repo = rw_root.join("repo-ok");
    init_repo(&git_repo);
    let plain_dir = rw_root.join("plain-dir");
    std::fs::create_dir_all(&plain_dir).unwrap();
    let ro_repo = ro_root.join("ro-repo");
    init_repo(&ro_repo);

    // Poisoned `.git/config` inside rw_root must still verify safely without executing commands.
    let poisoned_repo = rw_root.join("poisoned");
    init_repo(&poisoned_repo);
    let marker = base.join("repo-access-rce-marker");
    std::fs::write(
        poisoned_repo.join(".git/config"),
        format!(
            "[core]\n\trepositoryformatversion = 0\n\tfsmonitor = /bin/sh -c 'echo PWN > {}'\n\thooksPath = /tmp\n",
            marker.display()
        ),
    )
    .unwrap();

    // Symlinked `.git` inside rw_root must be rejected with OutsideRoots.
    let symlink_repo = rw_root.join("symlink-git");
    std::fs::create_dir_all(&symlink_repo).unwrap();
    symlink(git_repo.join(".git"), symlink_repo.join(".git")).unwrap();

    let cfg = make_node_config(
        steve_home,
        node_home.clone(),
        user_home,
        vec![
            Root {
                id: RootId::new("rw").unwrap(),
                display: "RW".into(),
                path: rw_root.clone(),
                access: RootAccess::ReadWrite,
            },
            Root {
                id: RootId::new("ro").unwrap(),
                display: "RO".into(),
                path: ro_root.clone(),
                access: RootAccess::ReadOnly,
            },
        ],
        PolicyCeiling {
            exec: false,
            ..PolicyCeiling::unlimited()
        },
    );
    let node = LocalNode::open(cfg).expect("open remote node");
    let caps = node.probe(false).await.unwrap();
    assert!(
        caps.supports_repo_access_check(),
        "LocalNode must advertise FEATURE_REPO_ACCESS_CHECK"
    );

    // 1) Verified Git repo inside RW root works even when exec=false.
    let ok_git = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: git_repo.display().to_string(),
                require_git: true,
            },
        })
        .await
        .unwrap();
    assert_eq!(ok_git.outcome, RepoAccessOutcome::Verified);
    assert!(ok_git.is_git);
    assert_eq!(
        ok_git.resolved_path.as_deref(),
        Some(git_repo.to_str().unwrap())
    );

    // 2) Plain directory: verified when require_git=false, RepoNotFound when require_git=true.
    let ok_plain = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: plain_dir.display().to_string(),
                require_git: false,
            },
        })
        .await
        .unwrap();
    assert_eq!(ok_plain.outcome, RepoAccessOutcome::Verified);
    assert!(!ok_plain.is_git);

    let need_git = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: plain_dir.display().to_string(),
                require_git: true,
            },
        })
        .await
        .unwrap();
    assert_eq!(need_git.outcome, RepoAccessOutcome::Denied);
    assert_eq!(need_git.reason, Some(RepoAccessFailureCode::RepoNotFound));

    // 3) Poisoned `.git/config` does not trigger RCE; symlinked `.git` is refused.
    let poisoned = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: poisoned_repo.display().to_string(),
                require_git: true,
            },
        })
        .await
        .unwrap();
    assert_eq!(poisoned.outcome, RepoAccessOutcome::Verified);
    assert!(!marker.exists(), "poisoned .git/config must never execute");

    let sym = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: symlink_repo.display().to_string(),
                require_git: true,
            },
        })
        .await
        .unwrap();
    assert_eq!(sym.outcome, RepoAccessOutcome::Denied);
    assert_eq!(sym.reason, Some(RepoAccessFailureCode::OutsideRoots));

    // 4) Missing inside RW root -> DirMissing; missing or existing outside roots / RO root / node home -> OutsideRoots.
    let missing_in_root = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: rw_root.join("missing-proj").display().to_string(),
                require_git: false,
            },
        })
        .await
        .unwrap();
    assert_eq!(missing_in_root.outcome, RepoAccessOutcome::Denied);
    assert_eq!(
        missing_in_root.reason,
        Some(RepoAccessFailureCode::DirMissing)
    );

    for forbidden in [
        outside.join("nonexistent"),
        outside.clone(),
        ro_repo.clone(),
        node_home.clone(),
    ] {
        let resp = node
            .check_repo_access(CheckRepoAccessRequest {
                target: RepoAccessTarget::Directory {
                    path: forbidden.display().to_string(),
                    require_git: false,
                },
            })
            .await
            .unwrap();
        assert_eq!(
            resp.outcome,
            RepoAccessOutcome::Denied,
            "expected Denied for {}",
            forbidden.display()
        );
        assert_eq!(
            resp.reason,
            Some(RepoAccessFailureCode::OutsideRoots),
            "expected OutsideRoots for {}",
            forbidden.display()
        );
    }

    // 5) RemoteGit when exec=false returns NodeExecDisabled deterministically.
    let remote_disabled = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::RemoteGit {
                remote_url: "https://github.com/org/repo.git".into(),
                branch: Some("main".into()),
            },
        })
        .await
        .unwrap();
    assert_eq!(remote_disabled.outcome, RepoAccessOutcome::Denied);
    assert_eq!(
        remote_disabled.reason,
        Some(RepoAccessFailureCode::NodeExecDisabled)
    );

    // 6) Enabling exec validates URL and branch before spawning git.
    node.set_ceiling(PolicyCeiling::unlimited());
    for (url, branch) in [
        ("file:///tmp/evil.git", None),
        ("ext::sh -c id", None),
        ("https://github.com/org/repo.git", Some("-bad-branch")),
    ] {
        let bad = node
            .check_repo_access(CheckRepoAccessRequest {
                target: RepoAccessTarget::RemoteGit {
                    remote_url: url.into(),
                    branch: branch.map(str::to_owned),
                },
            })
            .await
            .unwrap();
        assert_eq!(bad.outcome, RepoAccessOutcome::Denied);
        assert_eq!(bad.reason, Some(RepoAccessFailureCode::InvalidTarget));
    }

    node.shutdown().await;
}

/// Regression for PR 4 (#744-B3, #744-B5, gate8-B1, gate8-B2):
/// 1) Standalone checkout from a protected bare mirror produces an isolated `.git` directory with
///    NO `commondir` pointing into `<node_home>/mirrors/`, rewrites `origin` to the remote URL,
///    cleans staging, and adopts idempotently without executing poisoned `.git/config` RCE.
/// 2) Symlinked checkout targets under `worktrees/` are refused with `Forbidden`.
/// 3) Live `PolicyCeiling` toggle (`exec: true` <-> `exec: false`) dynamically advertises/hides
///    `FEATURE_REMOTE_PROJECT_OPS` + `FEATURE_REMOTE_GIT_WORKSPACE` and fails closed on
///    `PrepareKind::RemoteGit` when `exec=false`.
#[tokio::test(flavor = "multi_thread")]
async fn remote_git_standalone_checkout_live_policy_and_safe_remove() {
    let tmp = tempfile::tempdir().unwrap();
    let steve_home = tmp.path().join("steve");
    let node_home = tmp.path().join("node");
    let user_home = tmp.path().join("user");
    let seed_repo = tmp.path().join("seed");
    std::fs::create_dir_all(&steve_home).unwrap();
    std::fs::create_dir_all(&node_home).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();

    // Build a realistic bare mirror under protected `<node_home>/mirrors/`.
    let head = init_repo(&seed_repo);
    let mirrors_dir =
        workspace::ensure_protected_node_subdir(&node_home, NODE_MIRRORS_DIR).unwrap();
    let remote_url = "https://github.com/org/demo.git";
    let mirror = workspace::remote_mirror_path(&node_home, remote_url);
    assert!(mirror.starts_with(&mirrors_dir));
    git_ok(
        &mirrors_dir,
        &[
            "clone",
            "--bare",
            seed_repo.to_str().unwrap(),
            mirror.to_str().unwrap(),
        ],
    );

    // 1) Standalone checkout from protected mirror into `worktrees/item-st-900`.
    let target = node_home.join("worktrees").join("item-st-900");
    let op = OperationId::new("op-remote-checkout-1").unwrap();
    let actual_branch = workspace::checkout_standalone_from_mirror(
        &node_home,
        &op,
        &mirror,
        remote_url,
        &target,
        "steve/st-900",
        Some("main"),
    )
    .expect("standalone checkout from mirror");
    assert_eq!(actual_branch, "steve/st-900");

    // Verify isolated `.git` directory (NO commondir back to mirrors/) and rewritten `origin`.
    let dot_git = target.join(".git");
    let dot_git_meta = std::fs::symlink_metadata(&dot_git).unwrap();
    assert!(dot_git_meta.is_dir() && !dot_git_meta.file_type().is_symlink());
    assert!(
        !dot_git.join("commondir").exists(),
        "standalone checkout must never share commondir with protected mirror"
    );
    let cfg_text = std::fs::read_to_string(dot_git.join("config")).unwrap();
    assert!(
        cfg_text.contains(remote_url),
        "origin must be rewritten to remote_url: {cfg_text}"
    );
    assert!(
        !cfg_text.contains(mirror.to_str().unwrap()),
        "origin must never leak protected mirror path: {cfg_text}"
    );
    assert_eq!(
        std::fs::read_to_string(target.join("tracked.txt")).unwrap(),
        "initial\n"
    );
    let branch_out = StdCommand::new("git")
        .args(["symbolic-ref", "--short", "HEAD"])
        .current_dir(&target)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&branch_out.stdout).trim(),
        "steve/st-900"
    );
    let head_out = StdCommand::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&target)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&head_out.stdout).trim(), head);
    // Staging directory must be completely empty after publish.
    assert_eq!(
        std::fs::read_dir(node_home.join(NODE_STAGING_DIR))
            .unwrap()
            .count(),
        0
    );

    // 2) Poisoning `.git/config` inside the checkout must NEVER cause RCE during dirty checks
    //    or idempotent re-verification (`gate8-B1`).
    let rce_marker = tmp.path().join("remote-rce-marker");
    std::fs::write(target.join(".gitattributes"), "* filter=evil\n").unwrap();
    let mut poisoned_cfg = std::fs::read_to_string(dot_git.join("config")).unwrap();
    poisoned_cfg.push_str(&format!(
        "\n[filter \"evil\"]\n\tclean = /bin/sh -c 'echo PWN > {}'\n[core]\n\tfsmonitor = /bin/sh -c 'echo FS > {}'\n",
        rce_marker.display(),
        rce_marker.display()
    ));
    std::fs::write(dot_git.join("config"), poisoned_cfg).unwrap();
    let homes = Some((steve_home.as_path(), node_home.as_path()));
    assert!(
        workspace::untrusted_dirty_check(&target, None, homes, Some(&user_home)).unwrap(),
        "modified checkout must report dirty"
    );
    assert!(
        workspace::verify_untrusted_git_repo(&target, None, homes, Some(&user_home)).unwrap(),
        "idempotent git verification must succeed on poisoned checkout without executing filters"
    );
    assert!(
        !rce_marker.exists(),
        "host git checks on standalone checkout must never trigger filter/fsmonitor RCE"
    );

    // 3) Symlinked target under `worktrees/` must be rejected with Forbidden.
    let sym_name = "item-sym-901";
    let sym_target = node_home.join("worktrees").join(sym_name);
    symlink(&seed_repo, &sym_target).unwrap();
    let sym_err = workspace::prepare_remote_git_workspace(
        &node_home,
        &OperationId::new("op-sym-901").unwrap(),
        sym_name,
        "https://127.0.0.1:9/repo.git",
        "steve/st-901",
        None,
        None,
        homes,
        Some(&user_home),
    )
    .unwrap_err();
    assert_eq!(sym_err.code, Code::Forbidden);

    // 4) Live policy ceiling toggle on LocalNode advertises/hides RemoteGit capability and fails
    //    closed when `exec = false` (#744-B5).
    let cfg = make_node_config(
        steve_home,
        node_home,
        user_home,
        vec![],
        PolicyCeiling::unlimited(),
    );
    let node = LocalNode::open(cfg).expect("open remote node");
    let caps_on = node.probe(false).await.unwrap();
    assert!(caps_on.supports_project_ops());
    assert!(caps_on.supports_remote_git_workspace());

    node.set_ceiling(PolicyCeiling {
        exec: false,
        ..PolicyCeiling::unlimited()
    });
    let caps_off = node.probe(false).await.unwrap();
    assert!(!caps_off.supports_project_ops());
    assert!(!caps_off.supports_remote_git_workspace());

    let now = now_ms();
    let refused = node
        .prepare_workspace(Command {
            id: OperationId::new("op-remote-git-denied").unwrap(),
            issued_at: Timestamp(now),
            accept_before: Timestamp(now + 60_000),
            grant: GrantId::new("hub").unwrap(),
            body: Prepare {
                resource: "item:st-902".into(),
                kind: PrepareKind::RemoteGit {
                    remote_url: remote_url.into(),
                    branch: "steve/st-902".into(),
                    base: Some("main".into()),
                },
            },
        })
        .await
        .unwrap_err();
    assert_eq!(
        refused.code,
        Code::Forbidden,
        "PrepareKind::RemoteGit must fail closed when exec=false"
    );

    node.shutdown().await;
}
