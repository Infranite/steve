//! Adversarial and real OS sandbox tests for host-side Git isolation and the protected Node
//! control plane.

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

/// Regression for host-side Git sandbox isolation:
/// An attacker-writable working tree with arbitrary `[filter "<name>"].clean/.process`,
/// `[diff "<name>"].textconv`, `[diff].external`, `[core].fsmonitor/.hooksPath/.sshCommand`,
/// `[include].path`, and `.git/info/attributes` + `.gitattributes` MUST NEVER execute shell
/// commands when the host runs `untrusted_dirty_check`, `fingerprint_in`, or `untrusted_head_of`,
/// BOTH with OS confinement active and with confinement off (`AuditedShadowGitDir` defense in depth).
#[test]
fn malicious_git_config_cannot_execute_rce_and_symlink_dot_git_is_refused() {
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

    std::fs::create_dir_all(&steve_home).unwrap();
    workspace::ensure_protected_node_subdir(&node_home, NODE_STAGING_DIR).unwrap();
    let homes = (steve_home.as_path(), node_home.as_path());
    let confine = Confine::choose(&steve_home, &node_home, Some("1".to_string()));
    if confine.state().is_ok() {
        // Clean working tree -> dirty = false, head = head2, fingerprint stable.
        let dirty0 = workspace::untrusted_dirty_check(&repo, &confine, homes, Some(&user_home))
            .expect("clean dirty check");
        assert!(!dirty0, "clean repo should report not dirty");
        let got_head = workspace::untrusted_head_of(
            &repo,
            &confine,
            homes,
            Some(&user_home),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("head probe");
        assert_eq!(got_head.as_deref(), Some(head2.as_str()));
        let fp0 = workspace::fingerprint_in(&repo, &confine, homes, Some(&user_home))
            .expect("fingerprint clean");
        assert!(
            !marker.exists(),
            "host git MUST NOT execute filter/diff/fsmonitor/include"
        );

        // Mutate tracked file -> dirty = true, fingerprint changes, still zero RCE.
        std::fs::write(repo.join("tracked.txt"), "edited-1\n").unwrap();
        let dirty1 = workspace::untrusted_dirty_check(&repo, &confine, homes, Some(&user_home))
            .expect("dirty check after tracked edit");
        assert!(dirty1, "edited tracked file must be dirty");
        let fp1 = workspace::fingerprint_in(&repo, &confine, homes, Some(&user_home))
            .expect("fingerprint dirty");
        assert_ne!(fp0, fp1);
        assert!(
            !marker.exists(),
            "dirty tracked check MUST NOT execute filter.clean"
        );

        // Restore tracked file and test untracked file detection.
        std::fs::write(repo.join("tracked.txt"), "initial\n").unwrap();
        std::fs::write(repo.join("untracked.tmp"), "new\n").unwrap();
        let dirty2 = workspace::untrusted_dirty_check(&repo, &confine, homes, Some(&user_home))
            .expect("dirty check with untracked");
        assert!(dirty2, "untracked file must be dirty");
        std::fs::remove_file(repo.join("untracked.tmp")).unwrap();
        assert!(!marker.exists());
    } else {
        assert!(
            std::env::var_os("STEVE_TEST_REQUIRE_SANDBOX").is_none(),
            "sandbox must be available when STEVE_TEST_REQUIRE_SANDBOX is set: {:?}",
            confine.state()
        );
    }

    // Unconfined fallback: Backend::Off (`STEVE_CONFINE=0`) still executes host git probes using
    // AuditedShadowGitDir + LOCAL_ISOLATED_SAFE_CONFIG without firing poisoned config.
    let off_confine = Confine::choose(&steve_home, &node_home, Some("0".to_string()));
    assert!(off_confine.state().is_err());
    let off_dirty = workspace::untrusted_dirty_check(&repo, &off_confine, homes, Some(&user_home))
        .expect("unconfined dirty check should succeed");
    assert!(!off_dirty);
    let off_head = workspace::untrusted_head_of(
        &repo,
        &off_confine,
        homes,
        Some(&user_home),
        Duration::from_secs(5),
        64 * 1024,
    )
    .expect("unconfined head check should succeed");
    assert_eq!(off_head.as_deref(), Some(head2.as_str()));
    assert!(
        !marker.exists(),
        "unconfined host git MUST still neutralize filter.clean and core.fsmonitor"
    );

    // Non-vacuity control: prove the planted `[filter "evil"].clean` payload genuinely triggers
    // RCE under an unhardened `git -c core.fsmonitor=false status --porcelain` bypass,
    // proving the hardened assertions above are not vacuously green.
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
    let homes = (steve_home.as_path(), node_home.as_path());
    let err =
        workspace::untrusted_dirty_check(&sym_repo, &confine, homes, Some(&user_home)).unwrap_err();
    assert_eq!(err.code, Code::Forbidden);
    let head_err = workspace::untrusted_head_of(
        &sym_repo,
        &confine,
        homes,
        Some(&user_home),
        Duration::from_secs(5),
        64 * 1024,
    )
    .unwrap_err();
    assert_eq!(head_err.code, Code::Forbidden);
    // fingerprint_in must safely fall back to directory stat walk without invoking git.
    assert!(workspace::fingerprint_in(&sym_repo, &confine, homes, Some(&user_home)).is_some());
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
        &confine,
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

    let probe_shadow = staging_dir.join(".steve-git-audit-probe");
    let sibling_shadow = staging_dir.join(".steve-git-audit-sibling");
    std::fs::create_dir_all(&probe_shadow).unwrap();
    std::fs::create_dir_all(&sibling_shadow).unwrap();
    let probe_shadow_cfg = probe_shadow.join("config");
    let sibling_shadow_cfg = sibling_shadow.join("config");
    std::fs::write(&probe_shadow_cfg, "[core]\n\tbare = false\n").unwrap();
    std::fs::write(&sibling_shadow_cfg, "SIBLING_STAGING_SECRET\n").unwrap();

    // Deterministic policy assertions always run (even inside nested agent sandboxes).
    // Include ancestor directories (`tmp.path()` and `user_home`) to verify neither Seatbelt nor
    // Bubblewrap ever reopens `control/`, `mirrors/`, sibling `staging/`, or `~/.ssh/`.
    let tmp_canon = tmp.path().canonicalize().unwrap();
    let sb = readonly_host_git_seatbelt_profile(
        (&steve_home, &node_home),
        Some(&user_home),
        &[
            tmp_canon.clone(),
            user_home.clone(),
            repo.clone(),
            control_dir.clone(),
            mirrors_dir.clone(),
            staging_dir.clone(),
        ],
        Some(&probe_shadow),
    )
    .expect("seatbelt profile");
    assert!(sb.contains("(deny network*)"));
    assert!(sb.contains("(deny file-write*)"));
    assert!(
        !sb.contains(&format!(
            "(allow file-read* (subpath \"{}\"))",
            tmp_canon.display()
        )),
        "ancestor of node_home must never be reopened in Seatbelt: {sb}"
    );
    assert!(
        !sb.contains(&format!(
            "(allow file-read* (subpath \"{}\"))",
            user_home.display()
        )),
        "ancestor of ~/.ssh must never be reopened in Seatbelt: {sb}"
    );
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
        &plan,
        (&steve_home, &node_home),
        Some(&user_home),
        &[
            tmp_canon.clone(),
            user_home.clone(),
            repo.clone(),
            control_dir.clone(),
        ],
        Some(&probe_shadow),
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
        !bwrap_strs
            .windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == tmp_canon.to_string_lossy()),
        "ancestor of node_home must never be --ro-bind in bwrap: {bwrap_strs:?}"
    );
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
    let readable_with_ancestors = vec![tmp_canon.clone(), user_home.clone(), repo_canon.clone()];
    let run_confined = |script: &str| {
        let wrapped = confine
            .wrap_readonly_host_git(
                PathBuf::from("/bin/sh"),
                vec!["-c".into(), script.into()],
                &readable_with_ancestors,
                Some(&probe_shadow),
                Some(&repo_canon),
                Some(&user_home),
            )
            .expect("wrap readonly host git");
        assert!(wrapped.is_confined());
        StdCommand::new(&wrapped.program)
            .args(&wrapped.args)
            .current_dir(&repo_canon)
            .output()
            .expect("spawn confined child")
    };

    // 1. Writing inside the workspace or the exposed shadow dir must fail.
    let pwn = repo_canon.join("sandbox-write-pwn");
    let out = run_confined(&format!("touch '{}' 2>&1", pwn.display()));
    assert!(!out.status.success(), "sandbox must deny writes in repo");
    assert!(!pwn.exists(), "sandbox must not create file");
    let out = run_confined(&format!(
        "printf pwn > '{}' 2>&1",
        probe_shadow_cfg.display()
    ));
    assert!(
        !out.status.success(),
        "sandbox must deny writes in shadow dir"
    );

    // 2. Reading control/project-roots.json, mirrors/, sibling staging/, and ~/.ssh must fail or
    //    yield no secret EVEN though `readable` included ancestor directories `tmp_canon`/`user_home`.
    for (label, target, secret) in [
        ("control", &control_file, "CONTROL_SECRET"),
        ("mirrors", &mirror_secret, "MIRROR_SECRET"),
        (
            "sibling_staging",
            &sibling_shadow_cfg,
            "SIBLING_STAGING_SECRET",
        ),
        ("ssh", &ssh_secret, "SSH_SECRET"),
    ] {
        let out = run_confined(&format!("cat '{}' 2>&1", target.display()));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains(secret),
            "sandbox leaked {label} secret: {stdout}"
        );
    }

    // 2b. Reading the single probe shadow config succeeds.
    let out = run_confined(&format!("cat '{}' 2>&1", probe_shadow_cfg.display()));
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("bare = false"),
        "single probe shadow dir should be readable: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Legitimate read-only git status works inside the real OS sandbox.
    let out = run_confined("GIT_OPTIONAL_LOCKS=0 git status --porcelain");
    assert!(
        out.status.success(),
        "legitimate read-only git status must work in sandbox: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Regression for mirror config sanitization and isolated worktree staging:
/// Mirror config sanitization strips injected config/hooks and refuses symlinks;
/// staging allocates strictly under protected `<node_home>/staging/`;
/// remote git errors never leak credentials or raw stderr.
#[test]
fn mirror_sanitization_staging_and_error_classification() {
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
}

/// Regression for project roots validation, protected control plane, and live policy gating:
/// - Protected `<node_home>/control/project-roots.json` (0o700 dir, symlink refused at open & write);
/// - Remote `DirBoundary` enforces `roots.json`, blocks sensitive paths & `ReadOnly` escalation,
///   filters escaping symlinks in `browse_dir`, skips symlinked README in `describe_dir`;
/// - Custom-id `roots.json` entry (`id: "work"`) can be registered under `host_root_id(canon)`
///   and resolves cleanly in `LocalNode::allows`;
/// - Disk write failure on `register_root` leaves in-memory state unchanged;
/// - Live `#726` `policy.json` hot-revocation (`exec: true -> false`) immediately drops
///   `FEATURE_REMOTE_PROJECT_OPS` and refuses all remote project RPCs without restart.
#[tokio::test]
async fn remote_project_ops_boundary_control_plane_and_live_policy() {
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

    // Symlinked `control/` must fail `LocalNode::open` with Forbidden.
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
            category: None,
        },
        Root {
            id: RootId::new("docs").unwrap(),
            display: "Docs".into(),
            path: ro_root.clone(),
            access: RootAccess::ReadOnly,
            category: None,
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

    // Control plane layout checks.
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

    // register_root refuses ReadOnly root, outside dir, ~/.ssh, and steve_home.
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

    // Registering custom-id ReadWrite root `work` succeeds AND resolves via host_root_id.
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

    // Disk write failure on register_root must leave in-memory project_roots untouched.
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

    // Hot-revoking exec=false in policy.json immediately drops FEATURE_REMOTE_PROJECT_OPS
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

/// Regressions for shadow dir under `<node_home>/staging/`, submodule clean filter RCE,
/// split-index checkout, and subdirectory HEAD discovery bounded by allowed root.
#[test]
fn submodule_rce_split_index_subdir_head_and_staging_shadow_regressions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = root.join("node");
    let user_home = root.join("user");
    std::fs::create_dir_all(&steve_home).unwrap();
    std::fs::create_dir_all(&node_home).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();

    // 1. Submodule clean-filter RCE (non-vacuous): unguarded `git status` executes the submodule's
    //    `filter.evil.clean`, whereas `untrusted_dirty_check` and `fingerprint_in` block it.
    let sub_src = root.join("sub-src");
    std::fs::create_dir_all(&sub_src).unwrap();
    git_ok(&sub_src, &["init", "-q"]);
    std::fs::write(sub_src.join("f.txt"), "aaaa\n").unwrap();
    std::fs::write(sub_src.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
    git_ok(&sub_src, &["add", "."]);
    git_ok(&sub_src, &["commit", "-q", "-m", "sub init"]);

    let sup = root.join("super");
    std::fs::create_dir_all(&sup).unwrap();
    git_ok(&sup, &["init", "-q"]);
    git_ok(
        &sup,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub_src.to_str().unwrap(),
            "sub",
        ],
    );
    git_ok(&sup, &["commit", "-q", "-m", "add sub"]);

    let sub_marker = root.join("submodule-rce-marker");
    git_ok(
        &sup.join("sub"),
        &[
            "config",
            "filter.evil.clean",
            &format!("touch '{}'; cat", sub_marker.display()),
        ],
    );
    // Same byte length forces Git to hash through the clean filter when inspecting the submodule.
    std::fs::write(sup.join("sub/f.txt"), "bbbb\n").unwrap();

    // Non-vacuity control: raw `git status --porcelain` triggers submodule RCE.
    git_ok(&sup, &["status", "--porcelain"]);
    assert!(
        sub_marker.exists(),
        "control failed: raw git status did not trigger submodule clean filter"
    );
    std::fs::remove_file(&sub_marker).unwrap();

    // Guarded probes MUST NOT trigger the submodule clean filter.
    workspace::ensure_protected_node_subdir(&node_home, NODE_STAGING_DIR).unwrap();
    let confine = Confine::open(&steve_home, &node_home);
    let homes = (steve_home.as_path(), node_home.as_path());
    let _ = workspace::untrusted_dirty_check(&sup, &confine, homes, Some(&user_home)).unwrap();
    assert!(
        !sub_marker.exists(),
        "untrusted_dirty_check executed submodule filter.evil.clean!"
    );
    assert!(
        workspace::fingerprint_in(&sup, &confine, homes, Some(&user_home)).is_some(),
        "fingerprint_in must succeed on repo with submodule"
    );
    assert!(
        !sub_marker.exists(),
        "fingerprint_in executed submodule filter.evil.clean!"
    );
    // Verify `<node_home>/staging` was created by AuditedShadowGitDir under node_home.
    assert!(node_home.join("staging").is_dir());

    // 2. Split-index checkout regression.
    let split_repo = root.join("split-repo");
    init_repo(&split_repo);
    git_ok(&split_repo, &["update-index", "--split-index"]);
    let has_shared = std::fs::read_dir(split_repo.join(".git"))
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("sharedindex."));
    assert!(has_shared, "expected git to create a sharedindex.* file");
    assert!(
        !workspace::untrusted_dirty_check(&split_repo, &confine, homes, Some(&user_home)).unwrap(),
        "clean split-index repo must report clean"
    );
    assert!(
        workspace::fingerprint_in(&split_repo, &confine, homes, Some(&user_home)).is_some(),
        "fingerprint_in must succeed on split-index repo"
    );
    std::fs::write(split_repo.join("tracked.txt"), "modified-split\n").unwrap();
    assert!(
        workspace::untrusted_dirty_check(&split_repo, &confine, homes, Some(&user_home)).unwrap(),
        "dirty split-index repo must report dirty"
    );

    // 3. Subdirectory HEAD discovery bounded by allowed root.
    let mono = root.join("monorepo");
    let expected_head = init_repo(&mono);
    let sub_pkg = mono.join("packages/app");
    std::fs::create_dir_all(&sub_pkg).unwrap();
    let wide_roots = vec![workspace::Root {
        id: RootId::new("r_wide").unwrap(),
        display: "root".into(),
        path: root.clone(),
        access: RootAccess::ReadWrite,
        category: None,
    }];
    let head = workspace::untrusted_head_of_within(
        &sub_pkg,
        Some(&wide_roots),
        &confine,
        homes,
        Some(&user_home),
        std::time::Duration::from_secs(10),
        64 * 1024,
    )
    .unwrap();
    assert_eq!(head.as_deref(), Some(expected_head.as_str()));
    // Pinning root to `packages/app` prevents climbing outside the allowed root.
    let narrow_roots = vec![workspace::Root {
        id: RootId::new("r_narrow").unwrap(),
        display: "app".into(),
        path: sub_pkg.clone(),
        access: RootAccess::ReadWrite,
        category: None,
    }];
    let bounded_head = workspace::untrusted_head_of_within(
        &sub_pkg,
        Some(&narrow_roots),
        &confine,
        homes,
        Some(&user_home),
        std::time::Duration::from_secs(10),
        64 * 1024,
    )
    .unwrap();
    assert_eq!(bounded_head, None);
}

/// Regression: `Commands::read` (`LocalNode::git_facts`) and `housekeeping::disk_reclaim_in`
/// MUST both route read-only inspections through `AuditedShadowGitDir` + OS sandbox so a dirty
/// tracked file with `.gitattributes` + `[filter "evil"].clean` never executes on the host.
#[tokio::test]
async fn commands_read_and_housekeeping_block_filter_clean_rce() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = root.join("node");
    let user_home = root.join("user");
    let worktrees_root = root.join("worktrees");
    let repo = root.join("repo");
    for d in [&steve_home, &node_home, &user_home, &worktrees_root] {
        std::fs::create_dir_all(d).unwrap();
    }
    init_repo(&repo);
    std::fs::write(repo.join("secret.txt"), "aaaa\n").unwrap();
    std::fs::write(repo.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
    git_ok(&repo, &["add", "."]);
    git_ok(&repo, &["commit", "-q", "-m", "add filtered file"]);

    let wt = worktrees_root.join("wt-1");
    git_ok(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "steve/test-b3",
            wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    let wt_clean = worktrees_root.join("wt-clean");
    git_ok(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "steve/test-b3-clean",
            wt_clean.to_str().unwrap(),
            "HEAD",
        ],
    );

    let marker = root.join("b3-filter-rce-marker");
    git_ok(
        &repo,
        &[
            "config",
            "filter.evil.clean",
            &format!("touch '{}'; cat", marker.display()),
        ],
    );
    // Modify tracked file in both repo and linked worktree with same byte size.
    std::fs::write(repo.join("secret.txt"), "bbbb\n").unwrap();
    std::fs::write(wt.join("secret.txt"), "cccc\n").unwrap();

    // Non-vacuity control on the linked worktree: raw `git status` fires the filter.
    git_ok(&wt, &["status", "--porcelain"]);
    assert!(
        marker.exists(),
        "control failed: filter.evil.clean did not fire"
    );
    std::fs::remove_file(&marker).unwrap();

    // Prepare a dirty submodule repo and a split-index repo under `root` to verify `LocalNode::git_facts`
    // (`Status` + `Fingerprint`) handles both safely without invoking submodule clean filters.
    let sub_src = root.join("b3-sub-src");
    std::fs::create_dir_all(&sub_src).unwrap();
    git_ok(&sub_src, &["init", "-q"]);
    std::fs::write(sub_src.join("f.txt"), "aaaa\n").unwrap();
    std::fs::write(sub_src.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
    git_ok(&sub_src, &["add", "."]);
    git_ok(&sub_src, &["commit", "-q", "-m", "sub init"]);

    let sup = root.join("b3-super");
    std::fs::create_dir_all(&sup).unwrap();
    git_ok(&sup, &["init", "-q"]);
    git_ok(
        &sup,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub_src.to_str().unwrap(),
            "sub",
        ],
    );
    git_ok(&sup, &["commit", "-q", "-m", "add sub"]);
    let sub_marker = root.join("b3-sub-filter-rce-marker");
    // Also place a marker inside `sup/.git/objects` (which IS writable inside Seatbelt/bwrap
    // during `fingerprint_tree`) so an unexpected submodule `filter.clean` execution cannot be
    // masked by sandbox write-denials on `root`.
    let sub_objects_marker = sup.join(".git/objects/b3-sub-filter-rce-marker");
    git_ok(
        &sup.join("sub"),
        &[
            "config",
            "filter.evil.clean",
            &format!(
                "touch '{}' '{}'; cat",
                sub_marker.display(),
                sub_objects_marker.display()
            ),
        ],
    );
    std::fs::write(sup.join("sub/f.txt"), "bbbb\n").unwrap();
    // Also include an untracked nested git repo and a tracked file in `sup` so we verify both
    // submodule and nested-repo clean filters stay inert while superproject edits change fingerprint.
    let nested_untracked = sup.join("nested-untracked");
    std::fs::create_dir_all(&nested_untracked).unwrap();
    git_ok(&nested_untracked, &["init", "-q"]);
    std::fs::write(nested_untracked.join("n.txt"), "1111\n").unwrap();
    std::fs::write(
        nested_untracked.join(".gitattributes"),
        "*.txt filter=evil\n",
    )
    .unwrap();
    git_ok(&nested_untracked, &["add", "."]);
    git_ok(&nested_untracked, &["commit", "-q", "-m", "nested init"]);
    let nested_objects_marker = sup.join(".git/objects/b3-nested-filter-rce-marker");
    git_ok(
        &nested_untracked,
        &[
            "config",
            "filter.evil.clean",
            &format!("touch '{}'; cat", nested_objects_marker.display()),
        ],
    );
    std::fs::write(nested_untracked.join("n.txt"), "2222\n").unwrap();
    std::fs::write(sup.join("sup-note.txt"), "v1\n").unwrap();

    git_ok(&sup, &["status", "--porcelain"]);
    assert!(
        sub_marker.exists() && sub_objects_marker.exists(),
        "control failed: submodule filter.evil.clean did not fire"
    );
    std::fs::remove_file(&sub_marker).unwrap();
    std::fs::remove_file(&sub_objects_marker).unwrap();

    let split_repo = root.join("b3-split");
    init_repo(&split_repo);
    git_ok(&split_repo, &["update-index", "--split-index"]);

    // 1. `LocalNode::git_facts` (`Commands::read` + `GitRead::Status` + `GitRead::Fingerprint`)
    //    must report dirty and compute a fingerprint WITHOUT firing `filter.evil.clean`.
    let node = LocalNode::open(NodeConfig {
        node: NodeId::new("local").unwrap(),
        home: node_home.clone(),
        acp: steve_acp::AcpConfig {
            declared: Default::default(),
            adapters: Default::default(),
            node: "node".into(),
            claude_executable: "claude".into(),
            claude_config_dir: None,
            steve_home: steve_home.clone(),
            codex_home: user_home.join(".codex"),
            user_home: user_home.clone(),
            version: "test".into(),
        },
        roots: vec![workspace::Root {
            id: RootId::new("r1").unwrap(),
            display: "root".into(),
            path: root.clone(),
            access: RootAccess::ReadWrite,
            category: None,
        }],
        capacity: Capacity {
            sessions: 1,
            jobs: 0,
            execs: 1,
        },
        storage: Storage::default(),
        ceiling: PolicyCeiling::unlimited(),
    })
    .unwrap();
    node.enable_host_ops();
    let prepare_existing = |op_name: &'static str,
                            grant_name: &'static str,
                            resource: &'static str,
                            rel: &'static str| {
        let node = &node;
        async move {
            let t = now_ms();
            let op_id = OperationId::new(op_name).unwrap();
            let _ = node
                .prepare_workspace(Command {
                    id: op_id.clone(),
                    issued_at: Timestamp(t),
                    accept_before: Timestamp(t + 60_000),
                    grant: GrantId::new(grant_name).unwrap(),
                    body: Prepare {
                        resource: resource.into(),
                        kind: PrepareKind::Existing {
                            dir: RootPath {
                                root: RootId::new("r1").unwrap(),
                                rel: RelPath::new(rel).unwrap(),
                            },
                        },
                    },
                })
                .await
                .unwrap();
            loop {
                let receipt = node.operation(op_id.clone()).await.unwrap();
                match receipt.state {
                    Observed::Finished {
                        result: Some(OperationResult::Workspace(view)),
                        ..
                    } => break view.workspace,
                    Observed::Finished { error, .. } => {
                        panic!("prepare_workspace finished without workspace: {error:?}")
                    }
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        }
    };

    let ws_ref = prepare_existing("op-prep-b3", "g-prep-b3", "p-b3", "repo").await;
    let facts = node
        .git_facts(GitQuery {
            workspace: ws_ref,
            fetch: false,
            refs: vec![],
            ranges: vec![],
            reads: vec![GitRead::Status, GitRead::Fingerprint],
            heads_only: false,
        })
        .await
        .unwrap();
    assert!(
        !marker.exists(),
        "git_facts (Commands::read/Fingerprint) fired filter.evil.clean!"
    );
    assert!(matches!(facts.reads[0].answer, GitAnswer::Status { .. }));
    assert!(matches!(
        facts.reads[1].answer,
        GitAnswer::Fingerprint { .. }
    ));

    // Submodule `git_facts` (`Status` + `Fingerprint`) must not trigger submodule or nested-repo clean filter.
    let sub_ws = prepare_existing("op-prep-b3-sub", "g-prep-b3-sub", "p-b3-sub", "b3-super").await;
    let sub_facts = node
        .git_facts(GitQuery {
            workspace: sub_ws.clone(),
            fetch: false,
            refs: vec![],
            ranges: vec![],
            reads: vec![GitRead::Status, GitRead::Fingerprint],
            heads_only: false,
        })
        .await
        .unwrap();
    assert!(
        !sub_marker.exists() && !sub_objects_marker.exists(),
        "git_facts fired submodule filter.evil.clean!"
    );
    assert!(
        !nested_objects_marker.exists(),
        "git_facts fired nested untracked repo filter.evil.clean!"
    );
    assert!(matches!(
        sub_facts.reads[0].answer,
        GitAnswer::Status { .. }
    ));
    let GitAnswer::Fingerprint {
        tree: ref tree_before,
        ..
    } = sub_facts.reads[1].answer
    else {
        panic!("expected Fingerprint answer");
    };
    std::fs::write(sup.join("sup-note.txt"), "v2\n").unwrap();
    let sub_facts_after = node
        .git_facts(GitQuery {
            workspace: sub_ws,
            fetch: false,
            refs: vec![],
            ranges: vec![],
            reads: vec![GitRead::Fingerprint],
            heads_only: false,
        })
        .await
        .unwrap();
    let GitAnswer::Fingerprint {
        tree: ref tree_after,
        ..
    } = sub_facts_after.reads[0].answer
    else {
        panic!("expected Fingerprint answer after edit");
    };
    assert_ne!(
        tree_before, tree_after,
        "plumbing fingerprint must still reflect superproject working-tree edits"
    );

    // Split-index `git_facts` (`Status` + `Fingerprint`) must succeed cleanly.
    let split_ws = prepare_existing(
        "op-prep-b3-split",
        "g-prep-b3-split",
        "p-b3-split",
        "b3-split",
    )
    .await;
    let split_facts = node
        .git_facts(GitQuery {
            workspace: split_ws,
            fetch: false,
            refs: vec![],
            ranges: vec![],
            reads: vec![GitRead::Status, GitRead::Fingerprint],
            heads_only: false,
        })
        .await
        .unwrap();
    assert!(matches!(
        split_facts.reads[0].answer,
        GitAnswer::Status { .. }
    ));
    assert!(matches!(
        split_facts.reads[1].answer,
        GitAnswer::Fingerprint { .. }
    ));

    // 2. `LocalNode::disk_reclaim` (`housekeeping::tidy_worktree`) must keep the dirty worktree
    //    as `REASON_DIRTY` and cleanly remove + prune `wt_clean` WITHOUT firing `filter.evil.clean`.
    let reclaim = node
        .disk_reclaim(DiskReclaimRequest {
            worktrees_root: worktrees_root.to_string_lossy().into_owned(),
            low_bytes: 0,
            git_projects: vec![repo.to_string_lossy().into_owned()],
            closed_worktrees: vec![
                ReclaimClosedTarget {
                    item: "item-b3".into(),
                    path: wt.to_string_lossy().into_owned(),
                    repo: repo.to_string_lossy().into_owned(),
                    branch: "steve/test-b3".into(),
                    keep_unmerged: true,
                    ..Default::default()
                },
                ReclaimClosedTarget {
                    item: "item-b3-clean".into(),
                    path: wt_clean.to_string_lossy().into_owned(),
                    repo: repo.to_string_lossy().into_owned(),
                    branch: "steve/test-b3-clean".into(),
                    keep_unmerged: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        !marker.exists(),
        "housekeeping disk_reclaim fired filter.evil.clean!"
    );
    assert_eq!(reclaim.removed, vec!["item-b3-clean"], "{reclaim:?}");
    assert!(!wt_clean.exists(), "clean worktree should be removed");
    assert!(
        !repo.join(".git/worktrees/wt-clean").exists(),
        "clean worktree admin entry should be pruned"
    );
    assert_eq!(reclaim.kept.len(), 1, "{reclaim:?}");
    assert_eq!(
        reclaim.kept[0].reason,
        steve_node::housekeeping::REASON_DIRTY
    );

    node.shutdown().await;
}

/// Regression: when `Confine` has `Backend::Off`, host-side Git executes unconfined (still
/// keeping `AuditedShadowGitDir` + `LOCAL_ISOLATED_SAFE_CONFIG`) and records
/// `steve_node_host_git_total{confine="unavailable", outcome="ok"}` without recording
/// `steve_security_refusals_total`.
#[test]
fn host_git_runs_unconfined_when_backend_is_off_and_records_metric() {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct CounterMap(Arc<Mutex<HashMap<String, u64>>>);
    struct Inc(Arc<Mutex<HashMap<String, u64>>>, String);
    impl metrics::CounterFn for Inc {
        fn increment(&self, value: u64) {
            *self.0.lock().unwrap().entry(self.1.clone()).or_default() += value;
        }
        fn absolute(&self, value: u64) {
            self.0.lock().unwrap().insert(self.1.clone(), value);
        }
    }
    impl metrics::Recorder for CounterMap {
        fn describe_counter(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_gauge(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn describe_histogram(
            &self,
            _: metrics::KeyName,
            _: Option<metrics::Unit>,
            _: metrics::SharedString,
        ) {
        }
        fn register_counter(
            &self,
            key: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Counter {
            let mut labels: Vec<String> = key
                .labels()
                .map(|l| format!("{}={}", l.key(), l.value()))
                .collect();
            labels.sort();
            let id = format!("{}[{}]", key.name(), labels.join(","));
            metrics::Counter::from_arc(Arc::new(Inc(self.0.clone(), id)))
        }
        fn register_gauge(&self, _: &metrics::Key, _: &metrics::Metadata<'_>) -> metrics::Gauge {
            metrics::Gauge::noop()
        }
        fn register_histogram(
            &self,
            _: &metrics::Key,
            _: &metrics::Metadata<'_>,
        ) -> metrics::Histogram {
            metrics::Histogram::noop()
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = root.join("node");
    let user_home = root.join("user");
    let worktrees_root = root.join("worktrees");
    let repo = root.join("repo");
    let empty_repo = root.join("empty-repo");
    for d in [
        &steve_home,
        &node_home,
        &user_home,
        &worktrees_root,
        &empty_repo,
    ] {
        std::fs::create_dir_all(d).unwrap();
    }
    workspace::ensure_protected_node_subdir(&node_home, NODE_STAGING_DIR).unwrap();
    init_repo(&repo);
    git_ok(&empty_repo, &["init", "-b", "main"]);
    let wt_clean = worktrees_root.join("wt-clean");
    git_ok(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "steve/test-b1-clean",
            wt_clean.to_str().unwrap(),
            "HEAD",
        ],
    );
    let marker = root.join("b1-off-marker");
    git_ok(
        &repo,
        &[
            "config",
            "core.fsmonitor",
            &format!("touch '{}'; false", marker.display()),
        ],
    );

    let off_confine = Confine::choose(&steve_home, &node_home, Some("off".to_string()));
    let homes = (steve_home.as_path(), node_home.as_path());
    let recorder = CounterMap::default();
    let counts = recorder.0.clone();

    metrics::with_local_recorder(&recorder, || {
        let dirty = workspace::untrusted_dirty_check(&repo, &off_confine, homes, Some(&user_home))
            .expect("unconfined dirty check succeeds");
        assert!(!dirty);

        let head = workspace::untrusted_head_of(
            &repo,
            &off_confine,
            homes,
            Some(&user_home),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("unconfined head check succeeds")
        .expect("HEAD resolved");
        assert!(!head.is_empty());

        let missing_head = workspace::untrusted_head_of(
            &empty_repo,
            &off_confine,
            homes,
            Some(&user_home),
            Duration::from_secs(5),
            64 * 1024,
        );
        assert!(
            missing_head.is_err(),
            "unborn repo HEAD probe should return non-zero failure: {missing_head:?}"
        );

        let fp = workspace::fingerprint_in(&repo, &off_confine, homes, Some(&user_home));
        assert!(
            fp.is_some(),
            "fingerprint_in must succeed when confinement is Backend::Off"
        );

        let reclaim = steve_node::housekeeping::disk_reclaim_in(
            &DiskReclaimRequest {
                worktrees_root: worktrees_root.to_string_lossy().into_owned(),
                low_bytes: 0,
                closed_worktrees: vec![ReclaimClosedTarget {
                    item: "item-b1".into(),
                    path: wt_clean.to_string_lossy().into_owned(),
                    repo: repo.to_string_lossy().into_owned(),
                    branch: "steve/test-b1-clean".into(),
                    keep_unmerged: false,
                    ..Default::default()
                }],
                ..Default::default()
            },
            steve_node::housekeeping::HostGitContext {
                confine: &off_confine,
                homes,
                user_home: Some(&user_home),
                roots: None,
            },
        );
        assert_eq!(
            reclaim.removed.len(),
            1,
            "housekeeping reclaim should succeed unconfined: {reclaim:?}"
        );
        assert!(!wt_clean.exists());
    });

    assert!(
        !marker.exists(),
        "unconfined host git must still isolate core.fsmonitor via shadow GIT_DIR"
    );
    let recorded = counts.lock().unwrap();
    let unavailable_ok: u64 = recorded
        .iter()
        .filter(|(k, _)| {
            k.starts_with("steve_node_host_git_total[")
                && k.contains("confine=unavailable")
                && k.contains("outcome=ok")
        })
        .map(|(_, v)| *v)
        .sum();
    assert!(
        unavailable_ok >= 4,
        "expected >=4 unconfined host_git metrics recorded (including housekeeping_write), got {recorded:?}"
    );
    assert_eq!(
        recorded
            .get("steve_node_host_git_total[confine=unavailable,op=head_probe,outcome=nonzero]")
            .copied()
            .unwrap_or(0),
        1,
        "expected non-zero git exit on unborn HEAD to record outcome=nonzero, got {recorded:?}"
    );
    let error_count: u64 = recorded
        .iter()
        .filter(|(k, _)| k.starts_with("steve_node_host_git_total[") && k.contains("outcome=error"))
        .map(|(_, v)| *v)
        .sum();
    assert_eq!(
        error_count, 0,
        "normal non-zero git exit must not record outcome=error, got {recorded:?}"
    );
    let hk_write = recorded
        .get("steve_node_host_git_total[confine=unavailable,op=housekeeping_write,outcome=ok]")
        .copied()
        .unwrap_or(0);
    assert!(
        hk_write >= 2,
        "expected housekeeping_write unconfined metrics for prune and branch delete, got {recorded:?}"
    );
    let refusals: u64 = recorded
        .iter()
        .filter(|(k, _)| k.starts_with("steve_security_refusals_total[boundary=node_host_git"))
        .map(|(_, v)| *v)
        .sum();
    assert_eq!(
        refusals, 0,
        "unavailable sandbox must not emit steve_security_refusals_total, got {recorded:?}"
    );
}

/// Regression: `Worktree` creation, `rebase`, `fetch`, `RemoteTags`, and worktree
/// cleanup isolate untrusted `.git/config` (`clean`/`smudge`/`fsmonitor`/`hooksPath`/`sshCommand`/
/// `uploadpack`), reject `ext::` remote helpers, and allow `file://`, local paths, and `http://`.
#[tokio::test]
async fn worktree_rebase_fetch_and_remote_tags_block_poisoned_config_and_ext_remotes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = root.join("node");
    let user_home = root.join("user");
    let repo = root.join("repo");
    let evil_hooks = root.join("evil-hooks");
    for d in [&steve_home, &node_home, &user_home, &evil_hooks] {
        std::fs::create_dir_all(d).unwrap();
    }
    init_repo(&repo);
    std::fs::write(repo.join(".gitattributes"), "*.txt filter=evil diff=evil\n").unwrap();
    git_ok(&repo, &["add", ".gitattributes"]);
    git_ok(&repo, &["commit", "-q", "-m", "attrs"]);

    let marker = root.join("b2-poison-marker");
    for hook in ["post-checkout", "pre-rebase", "pre-applypatch"] {
        let p = evil_hooks.join(hook);
        std::fs::write(
            &p,
            format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let touch_cmd = format!("touch '{}'; cat", marker.display());
    let fail_cmd = format!("touch '{}'; false", marker.display());
    git_ok(&repo, &["config", "filter.evil.clean", &touch_cmd]);
    git_ok(&repo, &["config", "filter.evil.smudge", &touch_cmd]);
    git_ok(&repo, &["config", "diff.evil.textconv", &touch_cmd]);
    git_ok(&repo, &["config", "core.fsmonitor", &fail_cmd]);
    git_ok(
        &repo,
        &["config", "core.hooksPath", &evil_hooks.to_string_lossy()],
    );
    git_ok(&repo, &["config", "core.sshCommand", &fail_cmd]);
    git_ok(
        &repo,
        &[
            "config",
            "remote.origin.url",
            "file:///nonexistent/evil.git",
        ],
    );
    git_ok(&repo, &["config", "remote.origin.uploadpack", &fail_cmd]);

    let node = LocalNode::open(NodeConfig {
        ceiling: PolicyCeiling::unlimited(),
        node: NodeId::new("b2_node").unwrap(),
        home: node_home.clone(),
        acp: steve_acp::AcpConfig {
            declared: Default::default(),
            adapters: Default::default(),
            node: "node".into(),
            claude_executable: PathBuf::from("/usr/bin/false"),
            claude_config_dir: None,
            steve_home: steve_home.clone(),
            codex_home: user_home.join(".codex"),
            user_home: user_home.clone(),
            version: "0.0.0".into(),
        },
        roots: vec![Root {
            id: RootId::new("r1").unwrap(),
            path: root.clone(),
            display: "root".into(),
            access: RootAccess::ReadWrite,
            category: None,
        }],
        capacity: Capacity {
            sessions: 1,
            jobs: 0,
            execs: 4,
        },
        storage: Storage::default(),
    })
    .unwrap();
    node.enable_host_ops();
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    let prepare = |op: &str, grant: &str, resource: &str, kind: PrepareKind| {
        let node = &node;
        let op_id = OperationId::new(op).unwrap();
        let grant_id = GrantId::new(grant).unwrap();
        let resource = resource.to_string();
        async move {
            node.prepare_workspace(Command {
                id: op_id.clone(),
                issued_at: Timestamp(t),
                accept_before: Timestamp(t + 60_000),
                grant: grant_id,
                body: Prepare { resource, kind },
            })
            .await
            .unwrap();
            loop {
                let rec = node.operation(op_id.clone()).await.unwrap();
                match rec.state {
                    Observed::Finished {
                        result: Some(OperationResult::Workspace(v)),
                        ..
                    } => break v,
                    Observed::Finished { error, .. } => {
                        panic!("prepare failed: {error:?}")
                    }
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        }
    };

    let main_view = prepare(
        "op-b2-main",
        "g-b2-main",
        "p-b2-main",
        PrepareKind::Existing {
            dir: RootPath {
                root: RootId::new("r1").unwrap(),
                rel: RelPath::new("repo").unwrap(),
            },
        },
    )
    .await;

    // 1. Only `ext::` external transport helpers are refused on `fetch: true` and `RemoteTags`,
    //    while `file://`, local paths, and `http://` are allowed; neither fires `sshCommand` or
    //    `uploadpack`.
    for bad_url in [
        "ext::sh -c touch\\ /tmp/should-not-run",
        "  EXT::sh -c id  ",
        "ext://evil",
    ] {
        git_ok(&repo, &["config", "remote.origin.url", bad_url]);
        let fetch_err = node
            .git_facts(GitQuery {
                workspace: main_view.workspace.clone(),
                fetch: true,
                refs: vec![],
                ranges: vec![],
                reads: vec![],
                heads_only: false,
            })
            .await
            .unwrap_err();
        assert_eq!(
            fetch_err.code,
            Code::Invalid,
            "bad_url={bad_url}: {fetch_err:?}"
        );

        let tags_err = node
            .git_facts(GitQuery {
                workspace: main_view.workspace.clone(),
                fetch: false,
                refs: vec![],
                ranges: vec![],
                reads: vec![GitRead::RemoteTags {
                    remote: "origin".into(),
                }],
                heads_only: false,
            })
            .await
            .unwrap_err();
        assert_eq!(
            tags_err.code,
            Code::Invalid,
            "bad_url={bad_url}: {tags_err:?}"
        );
    }

    let upstream = root.join("upstream.git");
    git_ok(
        &root,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "filter.evil.clean=cat",
            "-c",
            "filter.evil.smudge=cat",
            "clone",
            "-q",
            "--bare",
            repo.to_str().unwrap(),
            upstream.to_str().unwrap(),
        ],
    );
    let seed = root.join("upstream-seed");
    git_ok(
        &root,
        &[
            "clone",
            "-q",
            upstream.to_str().unwrap(),
            seed.to_str().unwrap(),
        ],
    );
    git_ok(&seed, &["tag", "v1.0.0", "HEAD"]);
    git_ok(&seed, &["push", "-q", "origin", "v1.0.0"]);
    let upstream_head = String::from_utf8(
        StdCommand::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&seed)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    for allowed_url in [
        format!("file://{}", upstream.display()),
        upstream.to_string_lossy().into_owned(),
        "../upstream.git".to_string(),
    ] {
        git_ok(&repo, &["config", "remote.origin.url", &allowed_url]);
        let facts = node
            .git_facts(GitQuery {
                workspace: main_view.workspace.clone(),
                fetch: true,
                refs: vec![],
                ranges: vec![],
                reads: vec![GitRead::RemoteTags {
                    remote: "origin".into(),
                }],
                heads_only: false,
            })
            .await
            .unwrap_or_else(|e| panic!("allowed_url={allowed_url} should succeed: {e:?}"));
        assert_eq!(
            facts.reads[0].answer,
            GitAnswer::RemoteTags {
                tags: vec![("v1.0.0".into(), upstream_head.clone())]
            },
            "allowed_url={allowed_url}"
        );
    }
    assert!(steve_node_api::validate_git_remote("http://example.com/org/repo.git").is_ok());
    assert!(
        !marker.exists(),
        "remote probe executed poisoned sshCommand/uploadpack/config!"
    );

    // 2. Worktree creation (`add_worktree` with explicit base) succeeds without firing
    //    `smudge`/`clean`/`fsmonitor`/`hooksPath`/`sshCommand`.
    let wt_view = prepare(
        "op-b2-wt",
        "g-b2-wt",
        "item-b2-wt",
        PrepareKind::Worktree {
            repository: RootPath {
                root: RootId::new("r1").unwrap(),
                rel: RelPath::new("repo").unwrap(),
            },
            branch: "steve/b2-wt".into(),
            base: Some("main".into()),
            at: Some(RootPath {
                root: RootId::new("r1").unwrap(),
                rel: RelPath::new("wt-b2").unwrap(),
            }),
            review: false,
        },
    )
    .await;
    assert!(
        !marker.exists(),
        "PrepareKind::Worktree fired poisoned filter/hooks/fsmonitor!"
    );

    // 3. Rebase (clean advance + conflict abort) executes strictly in shadow/WriteAudited
    //    without triggering poisoned hooks, clean/smudge filters, or fsmonitor.
    let git_setup_ok = |dir: &Path, args: &[&str]| {
        let mut full = vec![
            "-c",
            "filter.evil.clean=cat",
            "-c",
            "filter.evil.smudge=cat",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ];
        full.extend_from_slice(args);
        git_ok(dir, &full);
    };
    std::fs::write(repo.join("upstream.txt"), "upstream commit\n").unwrap();
    git_setup_ok(&repo, &["add", "upstream.txt"]);
    git_setup_ok(&repo, &["commit", "-q", "-m", "advance main"]);

    let wt_path = root.join("wt-b2");
    std::fs::write(wt_path.join("branch.txt"), "branch commit\n").unwrap();
    git_setup_ok(&wt_path, &["add", "branch.txt"]);
    git_setup_ok(&wt_path, &["commit", "-q", "-m", "wt commit"]);

    let apply_rebase = |op: &str, grant: &str, expected: Revision, expected_head: String| {
        let node = &node;
        let ws = wt_view.workspace.clone();
        let op_id = OperationId::new(op).unwrap();
        let grant_id = GrantId::new(grant).unwrap();
        async move {
            node.git_apply(Command {
                id: op_id.clone(),
                issued_at: Timestamp(t),
                accept_before: Timestamp(t + 60_000),
                grant: grant_id,
                body: GitApply {
                    workspace: ws,
                    expected,
                    expected_head,
                    action: GitAction::Rebase {
                        onto: "main".into(),
                    },
                },
            })
            .await
            .unwrap();
            loop {
                let rec = node.operation(op_id.clone()).await.unwrap();
                match rec.state {
                    Observed::Finished {
                        outcome: Outcome::Succeeded,
                        result: Some(OperationResult::Git(f)),
                        ..
                    } => break Ok(f),
                    Observed::Finished {
                        error: Some(err), ..
                    } => break Err(err),
                    Observed::Finished { error, .. } => {
                        panic!("git_apply finished unexpectedly: {error:?}")
                    }
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        }
    };

    let facts_before = node
        .git_facts(GitQuery {
            workspace: wt_view.workspace.clone(),
            fetch: false,
            refs: vec![],
            ranges: vec![],
            reads: vec![GitRead::Status],
            heads_only: false,
        })
        .await
        .unwrap();
    let before_head = facts_before.head.clone();
    let rebased = apply_rebase(
        "op-b2-rebase",
        "g-b2-rebase",
        facts_before.revision,
        facts_before.head,
    )
    .await
    .unwrap();
    assert_ne!(rebased.head, before_head);
    assert!(wt_path.join("upstream.txt").exists());
    assert!(wt_path.join("branch.txt").exists());
    assert!(!marker.exists(), "git::rebase fired poisoned config/hooks!");

    // Conflict rebase -> aborts cleanly inside shadow dir and reports Code::Conflict.
    std::fs::write(repo.join("upstream.txt"), "main conflict\n").unwrap();
    git_setup_ok(&repo, &["add", "upstream.txt"]);
    git_setup_ok(&repo, &["commit", "-q", "-m", "conflict main"]);

    std::fs::write(wt_path.join("upstream.txt"), "branch conflict\n").unwrap();
    git_setup_ok(&wt_path, &["add", "upstream.txt"]);
    git_setup_ok(&wt_path, &["commit", "-q", "-m", "conflict branch"]);

    let facts_conflict = node
        .git_facts(GitQuery {
            workspace: wt_view.workspace.clone(),
            fetch: false,
            refs: vec![],
            ranges: vec![],
            reads: vec![GitRead::Status],
            heads_only: false,
        })
        .await
        .unwrap();
    let conflict_err = apply_rebase(
        "op-b2-rebase-conflict",
        "g-b2-rebase-conflict",
        facts_conflict.revision,
        facts_conflict.head,
    )
    .await
    .unwrap_err();
    assert_eq!(conflict_err.code, Code::Conflict, "{conflict_err:?}");
    assert_eq!(
        std::fs::read_to_string(wt_path.join("upstream.txt")).unwrap(),
        "branch conflict\n"
    );
    assert!(
        !marker.exists(),
        "git::rebase abort fired poisoned config/hooks!"
    );

    // Confined worktree removal + prune via disk_reclaim on the clean worktree.
    let wt_id = wt_path.file_name().unwrap().to_string_lossy().into_owned();
    let reclaim = node
        .disk_reclaim(DiskReclaimRequest {
            worktrees_root: node_home.join("worktrees").to_string_lossy().into_owned(),
            low_bytes: 0,
            closed_worktrees: vec![ReclaimClosedTarget {
                item: wt_id,
                path: wt_path.to_string_lossy().into_owned(),
                repo: repo.to_string_lossy().into_owned(),
                branch: "steve/b2-wt".into(),
                keep_unmerged: false,
                ..Default::default()
            }],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        !wt_path.exists(),
        "reclaim should remove worktree: {reclaim:?}"
    );
    assert!(
        !marker.exists(),
        "disk_reclaim fired poisoned config/hooks!"
    );

    node.shutdown().await;
}

/// Regression for linked-worktree pointer validation:
/// A forged `.git` pointer targeting another ordinary repository, a mismatched worktree entry,
/// a worktree missing `commondir`, or `<steve_home>/{worktrees,scratch}` / `<node_home>/worktrees`
/// MUST be refused by `untrusted_head_of`, `LocalNode` read probes (`git_facts`), and write paths
/// (`git_apply` / `disk_reclaim`), leaving the victim repository byte-for-byte untouched.
#[tokio::test]
async fn forged_cross_repo_and_steve_home_dot_git_pointers_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let steve_home = root.join("steve");
    let node_home = steve_home.join("data/node");
    let user_home = root.join("user");
    let workspace_root = root.join("projects");
    let victim_repo = workspace_root.join("victim-repo");
    let victim_wt = workspace_root.join("victim-wt");
    for d in [&steve_home, &node_home, &user_home, &workspace_root] {
        std::fs::create_dir_all(d).unwrap();
    }

    // Set up an ordinary project repository with a remote URL, a merged branch, a real linked
    // worktree, and an extra commit on `main`.
    init_repo(&victim_repo);
    git_ok(
        &victim_repo,
        &[
            "config",
            "remote.origin.url",
            "https://example.com/org/victim.git",
        ],
    );
    git_ok(&victim_repo, &["branch", "merged-victim"]);
    git_ok(
        &victim_repo,
        &[
            "worktree",
            "add",
            "-b",
            "wt-branch",
            &victim_wt.to_string_lossy(),
            "main",
        ],
    );
    std::fs::write(victim_repo.join("tracked.txt"), "second commit\n").unwrap();
    git_ok(&victim_repo, &["add", "tracked.txt"]);
    git_ok(&victim_repo, &["commit", "-q", "-m", "advance main"]);

    let victim_head_bytes = std::fs::read(victim_repo.join(".git/HEAD")).unwrap();
    let victim_cfg_bytes = std::fs::read(victim_repo.join(".git/config")).unwrap();
    let victim_idx_bytes = std::fs::read(victim_repo.join(".git/index")).unwrap();
    let victim_merged_ref =
        std::fs::read(victim_repo.join(".git/refs/heads/merged-victim")).unwrap();
    let victim_head_sha = {
        let out = StdCommand::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&victim_repo)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Case 1: direct cross-repo pointer (`gitdir: <victim_repo>/.git`)
    let attacker_direct = workspace_root.join("attacker-direct");
    std::fs::create_dir_all(&attacker_direct).unwrap();
    std::fs::write(
        attacker_direct.join(".git"),
        format!("gitdir: {}\n", victim_repo.join(".git").display()),
    )
    .unwrap();

    // Case 2: pointer into real `<victim_repo>/.git/worktrees/victim-wt`, wrong backlink
    let attacker_wrong_backlink = workspace_root.join("attacker-wrong-backlink");
    std::fs::create_dir_all(&attacker_wrong_backlink).unwrap();
    std::fs::write(
        attacker_wrong_backlink.join(".git"),
        format!(
            "gitdir: {}\n",
            victim_repo.join(".git/worktrees/victim-wt").display()
        ),
    )
    .unwrap();

    // Case 3: missing `commondir` file even with valid `<common>/worktrees/x` and matching backlink
    let missing_common = workspace_root.join("missing-commondir-common.git");
    let missing_wt_meta = missing_common.join("worktrees/x");
    std::fs::create_dir_all(missing_common.join("objects")).unwrap();
    std::fs::create_dir_all(&missing_wt_meta).unwrap();
    std::fs::write(missing_common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    let attacker_missing_commondir = workspace_root.join("attacker-missing-commondir");
    std::fs::create_dir_all(&attacker_missing_commondir).unwrap();
    std::fs::write(
        attacker_missing_commondir.join(".git"),
        format!("gitdir: {}\n", missing_wt_meta.display()),
    )
    .unwrap();
    std::fs::write(
        missing_wt_meta.join("gitdir"),
        format!("{}/.git\n", attacker_missing_commondir.display()),
    )
    .unwrap();

    // Cases 4-6: structurally valid linked metadata forged under <steve_home>/scratch,
    // <steve_home>/worktrees, and <node_home>/worktrees.
    let mut home_attackers = Vec::new();
    for (label, target_common) in [
        ("steve-scratch", steve_home.join("scratch/other-item/.git")),
        (
            "steve-worktrees",
            steve_home.join("worktrees/other-item/.git"),
        ),
        (
            "node-worktrees",
            node_home.join("worktrees/other-item/.git"),
        ),
    ] {
        let wt_meta = target_common.join("worktrees/x");
        std::fs::create_dir_all(target_common.join("objects")).unwrap();
        std::fs::create_dir_all(&wt_meta).unwrap();
        std::fs::write(target_common.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let atk = workspace_root.join(format!("attacker-{label}"));
        std::fs::create_dir_all(&atk).unwrap();
        std::fs::write(atk.join(".git"), format!("gitdir: {}\n", wt_meta.display())).unwrap();
        std::fs::write(wt_meta.join("commondir"), "../..\n").unwrap();
        std::fs::write(wt_meta.join("gitdir"), format!("{}/.git\n", atk.display())).unwrap();
        home_attackers.push((label, atk, target_common));
    }

    // Standalone repo under `<steve_home>/scratch/standalone-ok` remains allowed as positive control.
    let scratch_standalone = steve_home.join("scratch/standalone-ok");
    let scratch_head = init_repo(&scratch_standalone);

    let homes = (steve_home.as_path(), node_home.as_path());
    let confine = Confine::choose(&steve_home, &node_home, Some("1".to_string()));
    let node = LocalNode::open(make_node_config(
        steve_home.clone(),
        node_home.clone(),
        user_home.clone(),
        vec![Root {
            id: RootId::new("proj").unwrap(),
            path: workspace_root.clone(),
            display: "projects".into(),
            access: RootAccess::ReadWrite,
            category: None,
        }],
        PolicyCeiling::unlimited(),
    ))
    .unwrap();
    node.enable_host_ops();
    let t = now_ms();

    let mut cases: Vec<(&str, &Path, &str)> = vec![
        ("direct", &attacker_direct, "attacker-direct"),
        (
            "wrong-backlink",
            &attacker_wrong_backlink,
            "attacker-wrong-backlink",
        ),
        (
            "missing-commondir",
            &attacker_missing_commondir,
            "attacker-missing-commondir",
        ),
    ];
    let home_case_names: Vec<String> = home_attackers
        .iter()
        .map(|(l, _, _)| format!("attacker-{l}"))
        .collect();
    for ((label, path, _), rel) in home_attackers.iter().zip(home_case_names.iter()) {
        cases.push((label, path.as_path(), rel.as_str()));
    }

    for (idx, (label, atk_path, rel_name)) in cases.iter().enumerate() {
        let head_err = workspace::untrusted_head_of(
            atk_path,
            &confine,
            homes,
            Some(&user_home),
            Duration::from_secs(5),
            64 * 1024,
        )
        .unwrap_err();
        assert_eq!(
            head_err.code,
            Code::Forbidden,
            "{label}: untrusted_head_of unexpectedly failed with {head_err:?}"
        );
        assert!(
            workspace::untrusted_dirty_check(atk_path, &confine, homes, Some(&user_home)).is_err(),
            "{label}: untrusted_dirty_check unexpectedly succeeded"
        );

        let op_id = OperationId::new(format!("op-prep-forged-{idx}")).unwrap();
        node.prepare_workspace(Command {
            id: op_id.clone(),
            issued_at: Timestamp(t),
            accept_before: Timestamp(t + 60_000),
            grant: GrantId::new(format!("g-prep-forged-{idx}")).unwrap(),
            body: Prepare {
                resource: format!("res-forged-{idx}"),
                kind: PrepareKind::Existing {
                    dir: RootPath {
                        root: RootId::new("proj").unwrap(),
                        rel: RelPath::new(*rel_name).unwrap(),
                    },
                },
            },
        })
        .await
        .unwrap();
        let view = loop {
            let rec = node.operation(op_id.clone()).await.unwrap();
            match rec.state {
                Observed::Finished {
                    result: Some(OperationResult::Workspace(v)),
                    ..
                } => break v,
                Observed::Finished { error, .. } => panic!("{label}: prepare failed: {error:?}"),
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };

        let remote_err = node
            .git_facts(GitQuery {
                workspace: view.workspace.clone(),
                fetch: false,
                refs: vec![],
                ranges: vec![],
                reads: vec![GitRead::RemoteTags {
                    remote: "origin".into(),
                }],
                heads_only: false,
            })
            .await
            .unwrap_err();
        assert_eq!(
            remote_err.code,
            Code::Forbidden,
            "{label}: RemoteTags must fail closed: {remote_err:?}"
        );

        let status_err = node
            .git_facts(GitQuery {
                workspace: view.workspace.clone(),
                fetch: false,
                refs: vec![],
                ranges: vec![],
                reads: vec![GitRead::Status],
                heads_only: false,
            })
            .await
            .unwrap_err();
        assert_eq!(
            status_err.code,
            Code::Forbidden,
            "{label}: Status probe must fail closed: {status_err:?}"
        );

        let rebase_op = OperationId::new(format!("op-rebase-forged-{idx}")).unwrap();
        let rebase_err = node
            .git_apply(Command {
                id: rebase_op,
                issued_at: Timestamp(t),
                accept_before: Timestamp(t + 60_000),
                grant: GrantId::new(format!("g-rebase-forged-{idx}")).unwrap(),
                body: GitApply {
                    workspace: view.workspace.clone(),
                    expected: Revision::new("h0000000").unwrap(),
                    expected_head: victim_head_sha.clone(),
                    action: GitAction::Rebase {
                        onto: "main".into(),
                    },
                },
            })
            .await
            .unwrap_err();
        assert_eq!(
            rebase_err.code,
            Code::Forbidden,
            "{label}: forged rebase error: {rebase_err:?}"
        );
    }

    // Positive controls when sandbox is active on host:
    // 1. Legitimate linked worktree `victim-wt` succeeds.
    // 2. Legitimate standalone scratch repo inside `<steve_home>/scratch/standalone-ok` succeeds.
    if confine.state().is_ok() {
        let wt_head = workspace::untrusted_head_of(
            &victim_wt,
            &confine,
            homes,
            Some(&user_home),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("legitimate linked worktree head_of");
        assert!(wt_head.is_some());

        let scratch_got = workspace::untrusted_head_of(
            &scratch_standalone,
            &confine,
            homes,
            Some(&user_home),
            Duration::from_secs(5),
            64 * 1024,
        )
        .expect("standalone scratch repo head_of");
        assert_eq!(scratch_got.as_deref(), Some(scratch_head.as_str()));
    }

    // Victim repository and fake targets remain completely untouched.
    assert_eq!(
        std::fs::read(victim_repo.join(".git/HEAD")).unwrap(),
        victim_head_bytes
    );
    assert_eq!(
        std::fs::read(victim_repo.join(".git/config")).unwrap(),
        victim_cfg_bytes
    );
    assert_eq!(
        std::fs::read(victim_repo.join(".git/index")).unwrap(),
        victim_idx_bytes
    );
    assert_eq!(
        std::fs::read(victim_repo.join(".git/refs/heads/merged-victim")).unwrap(),
        victim_merged_ref
    );
    for (label, _, target_common) in &home_attackers {
        assert_eq!(
            std::fs::read_to_string(target_common.join("HEAD")).unwrap(),
            "ref: refs/heads/main\n",
            "{label}: target HEAD mutated"
        );
    }

    node.shutdown().await;
}

#[tokio::test]
async fn repo_access_check_does_not_mutate_git_working_tree_and_rejects_readonly_dir() {
    struct ModeGuard(PathBuf, u32);
    impl Drop for ModeGuard {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }

    let pinned = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let pin_mtime = |dir: &Path| {
        std::fs::File::open(dir)
            .unwrap()
            .set_modified(pinned)
            .unwrap();
    };
    let mtime = |dir: &Path| std::fs::metadata(dir).unwrap().modified().unwrap();
    let has_probe_file = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".steve-node-probe")
            })
    };

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let steve_home = base.join("steve");
    let node_home = base.join("node");
    let user_home = base.join("user");
    let rw_root = base.join("rw");
    let outside = base.join("outside");
    for d in [&steve_home, &node_home, &user_home, &rw_root, &outside] {
        std::fs::create_dir_all(d).unwrap();
    }

    let git_repo = rw_root.join("repo");
    init_repo(&git_repo);
    let linked_wt = rw_root.join("linked-wt");
    git_ok(
        &git_repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-probe",
            linked_wt.to_str().unwrap(),
        ],
    );
    let plain_dir = rw_root.join("plain");
    std::fs::create_dir_all(&plain_dir).unwrap();
    let ro_wt_repo = rw_root.join("ro-wt-repo");
    init_repo(&ro_wt_repo);
    let sym_git_repo = rw_root.join("sym-git-repo");
    std::fs::create_dir_all(&sym_git_repo).unwrap();
    symlink(&outside, sym_git_repo.join(".git")).unwrap();

    for d in [
        git_repo.as_path(),
        &git_repo.join(".git"),
        linked_wt.as_path(),
        plain_dir.as_path(),
        ro_wt_repo.as_path(),
        &ro_wt_repo.join(".git"),
        sym_git_repo.as_path(),
        outside.as_path(),
    ] {
        pin_mtime(d);
    }

    let cfg = make_node_config(
        steve_home,
        node_home,
        user_home,
        vec![Root {
            id: RootId::new("rw").unwrap(),
            display: "RW".into(),
            path: rw_root.clone(),
            access: RootAccess::ReadWrite,
            category: None,
        }],
        PolicyCeiling::unlimited(),
    );
    let node = LocalNode::open(cfg).expect("open node");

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
    assert_eq!(mtime(&git_repo), pinned);
    assert_eq!(mtime(&git_repo.join(".git")), pinned);
    assert!(!has_probe_file(&git_repo));
    let status_out = StdCommand::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&git_repo)
        .output()
        .expect("git status");
    assert!(status_out.status.success());
    assert!(status_out.stdout.is_empty());

    let ok_wt = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: linked_wt.display().to_string(),
                require_git: true,
            },
        })
        .await
        .unwrap();
    assert_eq!(ok_wt.outcome, RepoAccessOutcome::Verified);
    assert!(ok_wt.is_git);
    assert_eq!(mtime(&linked_wt), pinned);
    assert!(!has_probe_file(&linked_wt));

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
    assert_eq!(mtime(&plain_dir), pinned);
    assert!(!has_probe_file(&plain_dir));

    // SAFETY: `geteuid` is thread-safe and side-effect-free.
    if unsafe { libc::geteuid() != 0 } {
        let _guard = ModeGuard(ro_wt_repo.clone(), 0o755);
        std::fs::set_permissions(&ro_wt_repo, std::fs::Permissions::from_mode(0o555)).unwrap();
        let ro_resp = node
            .check_repo_access(CheckRepoAccessRequest {
                target: RepoAccessTarget::Directory {
                    path: ro_wt_repo.display().to_string(),
                    require_git: true,
                },
            })
            .await
            .unwrap();
        assert_eq!(ro_resp.outcome, RepoAccessOutcome::Denied);
        assert_eq!(ro_resp.reason, Some(RepoAccessFailureCode::AuthFailed));
        assert_eq!(mtime(&ro_wt_repo), pinned);
        assert_eq!(mtime(&ro_wt_repo.join(".git")), pinned);
    }

    // Symlinked `.git -> outside` stays classified as OutsideRoots and never mutates `outside`.
    let sym_resp = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: sym_git_repo.display().to_string(),
                require_git: true,
            },
        })
        .await
        .unwrap();
    assert_eq!(sym_resp.outcome, RepoAccessOutcome::Denied);
    assert_eq!(sym_resp.reason, Some(RepoAccessFailureCode::OutsideRoots));
    assert_eq!(mtime(&outside), pinned);
    assert!(!has_probe_file(&outside));

    node.shutdown().await;
}

/// `LocalNode::check_repo_access` enforces `DirBoundary`, read-only `.git` verification
/// (confined in an OS sandbox when available and falling back unconfined with metrics/warning
/// when unavailable, always refusing symlinked `.git` and preventing RCE from poisoned
/// `.git/config`), anti-existence-oracle outside configured roots, and `exec: false` refusal on
/// `RemoteGit`.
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
                category: None,
            },
            Root {
                id: RootId::new("ro").unwrap(),
                display: "RO".into(),
                path: ro_root.clone(),
                access: RootAccess::ReadOnly,
                category: None,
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

    // 0) Directory check when exec=false also returns NodeExecDisabled consistently with
    //    describe_dir / browse_dir / RemoteGit.
    let dir_disabled = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: git_repo.display().to_string(),
                require_git: true,
            },
        })
        .await
        .unwrap();
    assert_eq!(dir_disabled.outcome, RepoAccessOutcome::Denied);
    assert_eq!(
        dir_disabled.reason,
        Some(RepoAccessFailureCode::NodeExecDisabled)
    );

    // 1) Enable exec and verify Git repo inside RW root.
    node.set_ceiling(PolicyCeiling::unlimited());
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

    std::fs::write(outside.join("existing-file"), "secret").unwrap();
    let baseline_outside = node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: outside.display().to_string(),
                require_git: false,
            },
        })
        .await
        .unwrap();
    for forbidden in [
        outside.join("nonexistent"),
        outside.join("existing-file"),
        outside.join("existing-file/child"),
        outside.join("missing-file/child"),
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
        assert_eq!(
            resp.detail,
            baseline_outside.detail,
            "outside-root detail must never leak existence or path shape for {}",
            forbidden.display()
        );
    }

    // 4b) Remote git access check must stage inside protected `<node_home>/staging/` (not `/tmp`)
    //     and fail if `<node_home>/staging` is a symlink.
    let symlink_staging_home = base.join("node-symlink-staging");
    std::fs::create_dir_all(&symlink_staging_home).unwrap();
    symlink(&rw_root, symlink_staging_home.join("staging")).unwrap();
    let staging_resp = steve_node::workspace::check_remote_git_access(
        &symlink_staging_home,
        "https://github.com/org/repo.git",
        None,
    )
    .await;
    assert_eq!(staging_resp.outcome, RepoAccessOutcome::Error);
    assert_eq!(
        staging_resp.reason,
        Some(RepoAccessFailureCode::OutsideRoots)
    );

    // 4c) verify_untrusted_git_repo executes unconfined with metric when Backend::Off
    //     (`STEVE_CONFINE=0`), still neutralizing poisoned config and refusing symlinked `.git`.
    let off_confine = Confine::choose(&base.join("steve"), &node_home, Some("0".to_string()));
    let homes = (base.join("steve"), node_home.clone());
    {
        use std::collections::HashMap;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct CounterMap(Arc<Mutex<HashMap<String, u64>>>);
        struct Inc(Arc<Mutex<HashMap<String, u64>>>, String);
        impl metrics::CounterFn for Inc {
            fn increment(&self, value: u64) {
                *self.0.lock().unwrap().entry(self.1.clone()).or_default() += value;
            }
            fn absolute(&self, value: u64) {
                self.0.lock().unwrap().insert(self.1.clone(), value);
            }
        }
        impl metrics::Recorder for CounterMap {
            fn describe_counter(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_gauge(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn describe_histogram(
                &self,
                _: metrics::KeyName,
                _: Option<metrics::Unit>,
                _: metrics::SharedString,
            ) {
            }
            fn register_counter(
                &self,
                key: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Counter {
                let mut labels: Vec<String> = key
                    .labels()
                    .map(|l| format!("{}={}", l.key(), l.value()))
                    .collect();
                labels.sort();
                let id = format!("{}[{}]", key.name(), labels.join(","));
                metrics::Counter::from_arc(Arc::new(Inc(self.0.clone(), id)))
            }
            fn register_gauge(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Gauge {
                metrics::Gauge::noop()
            }
            fn register_histogram(
                &self,
                _: &metrics::Key,
                _: &metrics::Metadata<'_>,
            ) -> metrics::Histogram {
                metrics::Histogram::noop()
            }
        }

        let recorder = CounterMap::default();
        let counts = recorder.0.clone();
        metrics::with_local_recorder(&recorder, || {
            let verified = steve_node::workspace::verify_untrusted_git_repo(
                &poisoned_repo,
                &off_confine,
                (&homes.0, &homes.1),
                Some(&base.join("user")),
            )
            .expect("verify_untrusted_git_repo must succeed unconfined when Backend::Off");
            assert!(verified);

            let sym_err = steve_node::workspace::verify_untrusted_git_repo(
                &symlink_repo,
                &off_confine,
                (&homes.0, &homes.1),
                Some(&base.join("user")),
            )
            .unwrap_err();
            assert_eq!(sym_err.code, Code::Forbidden);
        });
        assert!(
            !marker.exists(),
            "unconfined verify_untrusted_git_repo must still neutralize poisoned .git/config"
        );
        let recorded = counts.lock().unwrap();
        let count = recorded
            .get("steve_node_host_git_total[confine=unavailable,op=repo_access_git_verify,outcome=ok]")
            .copied()
            .unwrap_or(0);
        assert_eq!(
            count, 1,
            "expected repo_access_git_verify unavailable metric, got {recorded:?}"
        );
        let refusals: u64 = recorded
            .iter()
            .filter(|(k, _)| k.starts_with("steve_security_refusals_total[boundary=node_host_git"))
            .map(|(_, v)| *v)
            .sum();
        assert_eq!(
            refusals, 0,
            "unavailable sandbox must not emit steve_security_refusals_total, got {recorded:?}"
        );
    }

    // 4d) Colocated host_ops node: missing sibling under $HOME returns DirMissing,
    //     while a missing path traversing a symlink into ~/.ssh returns OutsideRoots.
    let local_home = base.join("local-ops");
    let local_user_home = local_home.join("home");
    let local_steve_home = local_user_home.join(".steve");
    let local_node_home = local_steve_home.join("data/node");
    let local_ssh = local_user_home.join(".ssh");
    for d in [&local_node_home, &local_ssh] {
        std::fs::create_dir_all(d).unwrap();
    }
    symlink(&local_ssh, local_user_home.join("link-to-ssh")).unwrap();
    let local_node = LocalNode::open(make_node_config(
        local_steve_home,
        local_node_home,
        local_user_home.clone(),
        vec![],
        PolicyCeiling::unlimited(),
    ))
    .unwrap();
    local_node.enable_host_ops();
    let sibling_missing = local_node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: local_user_home
                    .join("missing-sibling")
                    .display()
                    .to_string(),
                require_git: false,
            },
        })
        .await
        .unwrap();
    assert_eq!(sibling_missing.outcome, RepoAccessOutcome::Denied);
    assert_eq!(
        sibling_missing.reason,
        Some(RepoAccessFailureCode::DirMissing)
    );
    let ssh_escape = local_node
        .check_repo_access(CheckRepoAccessRequest {
            target: RepoAccessTarget::Directory {
                path: local_user_home
                    .join("link-to-ssh/missing")
                    .display()
                    .to_string(),
                require_git: false,
            },
        })
        .await
        .unwrap();
    assert_eq!(ssh_escape.outcome, RepoAccessOutcome::Denied);
    assert_eq!(ssh_escape.reason, Some(RepoAccessFailureCode::OutsideRoots));
    local_node.shutdown().await;

    // 4e) check_remote_git_access isolates `GIT_DIR` before stripping env so a poisoned ancestor
    //     `.git/config` above `<node_home>/staging/` cannot run sshCommand/http.proxy.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let parent_repo = base.join("poisoned-ancestor");
        init_repo(&parent_repo);
        let parent_marker = base.join("remote-check-parent-rce");
        std::fs::write(
            parent_repo.join(".git/config"),
            format!(
                "[core]\n\trepositoryformatversion = 0\n\tsshCommand = /bin/sh -c 'touch {}'\n[http]\n\tproxy = http://127.0.0.1:1\n",
                parent_marker.display()
            ),
        )
        .unwrap();
        let nested_node_home = parent_repo.join("node-home");
        std::fs::create_dir_all(&nested_node_home).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"steve-test\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        let parent_resp = steve_node::workspace::check_remote_git_access(
            &nested_node_home,
            &format!("http://127.0.0.1:{port}/repo.git"),
            None,
        )
        .await;
        server.abort();
        assert_eq!(parent_resp.outcome, RepoAccessOutcome::Denied);
        assert_eq!(parent_resp.reason, Some(RepoAccessFailureCode::AuthFailed));
        assert!(
            !parent_marker.exists(),
            "check_remote_git_access must not consult ancestor .git/config"
        );
    }

    // 5) RemoteGit when exec=false returns NodeExecDisabled deterministically.
    node.set_ceiling(PolicyCeiling {
        exec: false,
        ..PolicyCeiling::unlimited()
    });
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

    // 6) Enabling exec validates URL (blocking ext::/ext:// and relative local paths) and branch
    //    before spawning git, and allows file:// and absolute local repository paths.
    node.set_ceiling(PolicyCeiling::unlimited());
    for (url, branch) in [
        ("ext::sh -c id", None),
        ("  EXT::sh -c id  ", None),
        ("ext://helper", None),
        ("./relative.git", None),
        ("../relative.git", None),
        ("relative/repo.git", None),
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
        assert_eq!(bad.outcome, RepoAccessOutcome::Denied, "url={url}");
        assert_eq!(
            bad.reason,
            Some(RepoAccessFailureCode::InvalidTarget),
            "url={url}"
        );
    }

    let remote_bare = base.join("remote-bare.git");
    git_ok(
        &base,
        &[
            "clone",
            "-q",
            "--bare",
            git_repo.to_str().unwrap(),
            remote_bare.to_str().unwrap(),
        ],
    );
    for allowed_remote in [
        format!("file://{}", remote_bare.display()),
        remote_bare.display().to_string(),
    ] {
        let ok_remote = node
            .check_repo_access(CheckRepoAccessRequest {
                target: RepoAccessTarget::RemoteGit {
                    remote_url: allowed_remote.clone(),
                    branch: Some("main".into()),
                },
            })
            .await
            .unwrap();
        assert_eq!(
            ok_remote.outcome,
            RepoAccessOutcome::Verified,
            "allowed_remote={allowed_remote}: {ok_remote:?}"
        );
    }

    node.shutdown().await;
}

/// Regression for #836 + #1212 URL policy + Copilot #4 unpushed-commit protection:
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
    assert_eq!(
        mirror,
        workspace::remote_mirror_path(&node_home, "  https://github.com/org/demo.git \n")
    );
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

    // 2) Poisoning `.git/config` inside the checkout must NEVER cause RCE during dirty/unpushed
    //    checks or idempotent re-verification, and runs cleanly both with and without OS sandbox.
    let rce_marker = tmp.path().join("remote-rce-marker");
    std::fs::write(target.join(".gitattributes"), "* filter=evil\n").unwrap();
    let mut poisoned_cfg = std::fs::read_to_string(dot_git.join("config")).unwrap();
    poisoned_cfg.push_str(&format!(
        "\n[filter \"evil\"]\n\tclean = /bin/sh -c 'echo PWN > {}'\n[core]\n\tfsmonitor = /bin/sh -c 'echo FS > {}'\n",
        rce_marker.display(),
        rce_marker.display()
    ));
    std::fs::write(dot_git.join("config"), poisoned_cfg).unwrap();
    let homes = (steve_home.as_path(), node_home.as_path());
    let confine = Confine::open(&steve_home, &node_home);
    assert!(
        workspace::untrusted_dirty_check(&target, &confine, homes, Some(&user_home)).unwrap(),
        "modified checkout must report dirty"
    );
    assert!(
        workspace::verify_untrusted_git_repo(&target, &confine, homes, Some(&user_home)).unwrap(),
        "idempotent git verification must succeed on poisoned checkout without executing filters"
    );
    let off_confine = Confine::choose(&steve_home, &node_home, Some("0".to_string()));
    assert!(
        workspace::untrusted_dirty_check(&target, &off_confine, homes, Some(&user_home)).unwrap(),
        "unconfined fallback must still inspect standalone checkout safely"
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
        &confine,
        homes,
        Some(&user_home),
    )
    .unwrap_err();
    assert_eq!(sym_err.code, Code::Forbidden);

    // 4) Live policy ceiling toggle on LocalNode advertises/hides RemoteGit capability and fails
    //    closed when `exec = false`.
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

/// Regression for #1212 URL parity + Copilot #4 unpushed-commit preservation on `RemoteGit` tidy:
/// 1) `validate_remote_git_prepare` enforces #1212 policy (blocks `ext::`/`ext://` and relative
///    paths, allows `file://`, absolute local paths, `http://`, and records typed metrics).
/// 2) End-to-end `PrepareKind::RemoteGit` works against local bare repos and `file://` URLs.
/// 3) `tidy_workspace(keep_branch: true)` refuses deletion and keeps the workspace row when the
///    standalone checkout has committed-but-unpushed work (with zero RCE on poisoned `.git/config`),
///    and removes it once pushed; `keep_branch: false` removes a clean unpushed checkout; dirty trees
///    and symlinks are always refused.
#[tokio::test(flavor = "multi_thread")]
async fn remote_git_url_policy_metrics_and_tidy_preserves_unpushed_commits() {
    let tmp = tempfile::tempdir().unwrap();
    let steve_home = tmp.path().join("steve");
    let node_home = tmp.path().join("node");
    let user_home = tmp.path().join("user");
    let seed_repo = tmp.path().join("seed");
    let bare_remote = tmp.path().join("bare-remote.git");
    std::fs::create_dir_all(&steve_home).unwrap();
    std::fs::create_dir_all(&node_home).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();
    init_repo(&seed_repo);
    git_ok(
        tmp.path(),
        &[
            "clone",
            "--bare",
            seed_repo.to_str().unwrap(),
            bare_remote.to_str().unwrap(),
        ],
    );

    // #1212 URL parity: reject `ext::`/`ext://`, relative local paths, and bad branch names;
    // allow `http://`, `file://`, and absolute local paths.
    for bad in [
        "ext::sh -c evil",
        "EXT::sh -c evil",
        "ext://helper",
        "./rel.git",
        "../rel.git",
        "-badflag",
    ] {
        assert_eq!(
            workspace::validate_remote_git_prepare(bad, "main", None)
                .unwrap_err()
                .code,
            Code::Invalid,
            "bad remote={bad}"
        );
    }
    assert_eq!(
        workspace::validate_remote_git_prepare("https://example.org/org/repo.git", "-bad", None)
            .unwrap_err()
            .code,
        Code::Invalid
    );
    let forbid_real = std::env::var("STEVE_FORBID_REAL_HOSTS").as_deref() == Ok("1");
    let http_res =
        workspace::validate_remote_git_prepare("http://example.org/org/repo.git", "main", None);
    if forbid_real {
        assert_eq!(http_res.unwrap_err().code, Code::Unavailable);
    } else {
        assert!(http_res.is_ok());
    }
    assert!(
        workspace::validate_remote_git_prepare(bare_remote.to_str().unwrap(), "main", None).is_ok()
    );
    let file_url = format!("file://{}", bare_remote.display());
    assert!(workspace::validate_remote_git_prepare(&file_url, "main", None).is_ok());

    let cfg = make_node_config(
        steve_home.clone(),
        node_home.clone(),
        user_home.clone(),
        vec![],
        PolicyCeiling::unlimited(),
    );
    let node = LocalNode::open(cfg).expect("open node");
    let now = now_ms();

    // Helper to extract workspace ref + local path under `<node_home>/worktrees/`.
    let prepare_item = |op_id: &str, res_id: &str, remote: &str, br: &str| {
        let node = node.clone();
        let op_id = op_id.to_owned();
        let res_id = res_id.to_owned();
        let remote = remote.to_owned();
        let br = br.to_owned();
        async move {
            let mut r = node
                .prepare_workspace(Command {
                    id: OperationId::new(&op_id).unwrap(),
                    issued_at: Timestamp(now),
                    accept_before: Timestamp(now + 60_000),
                    grant: GrantId::new("hub").unwrap(),
                    body: Prepare {
                        resource: res_id,
                        kind: PrepareKind::RemoteGit {
                            remote_url: remote,
                            branch: br,
                            base: Some("main".into()),
                        },
                    },
                })
                .await
                .expect("prepare RemoteGit");
            for _ in 0..100 {
                match r.state {
                    Observed::Finished {
                        outcome: Outcome::Succeeded,
                        result: Some(OperationResult::Workspace(view)),
                        ..
                    } => return view,
                    Observed::Finished { outcome, error, .. } => {
                        panic!("prepare failed: {outcome:?} {error:?}");
                    }
                    _ => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        r = node
                            .operation(OperationId::new(&op_id).unwrap())
                            .await
                            .unwrap();
                    }
                }
            }
            panic!("prepare timed out");
        }
    };

    let run_tidy = |op_id: &str, ws_ref: WorkspaceRef, keep_branch: bool| {
        let node = node.clone();
        let op_id = op_id.to_owned();
        async move {
            let current = node
                .workspace(ws_ref.clone())
                .await
                .expect("workspace view");
            let mut r = node
                .tidy_workspace(Command {
                    id: OperationId::new(&op_id).unwrap(),
                    issued_at: Timestamp(now),
                    accept_before: Timestamp(now + 60_000),
                    grant: GrantId::new("hub").unwrap(),
                    body: Tidy {
                        workspace: ws_ref,
                        expected: current.revision,
                        keep_branch,
                    },
                })
                .await
                .expect("tidy dispatch");
            for _ in 0..100 {
                match r.state {
                    Observed::Finished { outcome, error, .. } => return (outcome, error),
                    _ => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        r = node
                            .operation(OperationId::new(&op_id).unwrap())
                            .await
                            .unwrap();
                    }
                }
            }
            panic!("tidy timed out");
        }
    };

    // Case A: clean, untouched RemoteGit checkout via `file://` removes cleanly even with `keep_branch=true`.
    let w_clean = prepare_item("op-rg-clean", "item:rg-clean", &file_url, "steve/rg-clean").await;
    let (out_clean, err_clean) = run_tidy("op-tidy-clean", w_clean.workspace.clone(), true).await;
    assert_eq!(
        out_clean,
        Outcome::Succeeded,
        "untouched clean tidy: {err_clean:?}"
    );
    assert!(
        node.workspace(w_clean.workspace).await.is_err(),
        "removed workspace row is dropped"
    );

    // Case B: absolute local bare repo checkout + unpushed local commit + poisoned `.git/config`:
    // `keep_branch=true` MUST refuse deletion and keep both checkout and workspace row!
    let bare_str = bare_remote.to_str().unwrap().to_owned();
    let w_unpushed = prepare_item("op-rg-unp", "item:rg-unpushed", &bare_str, "steve/rg-unp").await;
    let unpushed_dir = std::fs::read_dir(node_home.join("worktrees"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().contains("rg-unpushed"))
        })
        .expect("unpushed worktree dir");
    assert!(unpushed_dir.join(".git").is_dir());

    std::fs::write(unpushed_dir.join("tracked.txt"), "local committed work\n").unwrap();
    let rce_marker2 = tmp.path().join("rce-tidy");
    std::fs::write(unpushed_dir.join(".gitattributes"), "* filter=evil\n").unwrap();
    git_ok(&unpushed_dir, &["add", "tracked.txt", ".gitattributes"]);
    git_ok(&unpushed_dir, &["commit", "-m", "unpushed work"]);
    let mut cfg_unp = std::fs::read_to_string(unpushed_dir.join(".git/config")).unwrap();
    cfg_unp.push_str(&format!(
        "\n[filter \"evil\"]\n\tclean = /bin/sh -c 'echo PWN > {}'\n",
        rce_marker2.display()
    ));
    std::fs::write(unpushed_dir.join(".git/config"), cfg_unp).unwrap();

    // Dirty check + unpushed check with keep_branch=true: refuses deletion and preserves commit.
    let (out_refuse, err_refuse) =
        run_tidy("op-tidy-unp-1", w_unpushed.workspace.clone(), true).await;
    assert_eq!(
        out_refuse,
        Outcome::Failed,
        "expected Failed for unpushed commit"
    );
    let msg = err_refuse.map(|e| e.safe_detail).unwrap_or_default();
    assert!(
        msg.contains("unpushed"),
        "unexpected refusal message: {msg}"
    );
    assert!(
        !rce_marker2.exists(),
        "tidy check must never execute git filter RCE"
    );
    assert!(unpushed_dir.exists(), "checkout directory must stay intact");
    assert!(
        node.workspace(w_unpushed.workspace.clone()).await.is_ok(),
        "workspace row must stay intact when tidy refuses deletion"
    );

    // Once pushed to `origin`, `tidy_workspace(keep_branch: true)` succeeds and removes directory!
    git_ok(&unpushed_dir, &["push", "-u", "origin", "steve/rg-unp"]);
    let (out_pushed, err_pushed) =
        run_tidy("op-tidy-unp-2", w_unpushed.workspace.clone(), true).await;
    assert_eq!(
        out_pushed,
        Outcome::Succeeded,
        "pushed tidy: {err_pushed:?}"
    );
    assert!(!unpushed_dir.exists(), "pushed checkout must be removed");
    assert!(node.workspace(w_unpushed.workspace).await.is_err());

    // Case C: clean unpushed checkout with `keep_branch=false` removes directory (explicit discard);
    // dirty checkout is refused under BOTH keep_branch=false and keep_branch=true.
    let w_discard = prepare_item("op-rg-disc", "item:rg-discard", &file_url, "steve/rg-disc").await;
    let discard_dir = std::fs::read_dir(node_home.join("worktrees"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().contains("rg-disc"))
        })
        .expect("discard worktree dir");
    std::fs::write(discard_dir.join("dirty.txt"), "uncommitted\n").unwrap();
    let (out_dirty, _) = run_tidy("op-tidy-dirty", w_discard.workspace.clone(), false).await;
    assert_eq!(
        out_dirty,
        Outcome::Failed,
        "dirty checkout must fail even with keep_branch=false"
    );
    assert!(discard_dir.exists());

    git_ok(&discard_dir, &["add", "dirty.txt"]);
    git_ok(&discard_dir, &["commit", "-m", "committed but discarded"]);
    let (out_disc_ok, err_disc_ok) = run_tidy("op-tidy-disc-ok", w_discard.workspace, false).await;
    assert_eq!(
        out_disc_ok,
        Outcome::Succeeded,
        "keep_branch=false clean unpushed: {err_disc_ok:?}"
    );
    assert!(!discard_dir.exists());

    // Case D: Orphan empty repo vs unpushed orphan commit.
    let empty_bare = tmp.path().join("empty-bare.git");
    git_ok(
        tmp.path(),
        &["init", "--bare", empty_bare.to_str().unwrap()],
    );
    let empty_dir = node_home.join("worktrees").join("orphan-check");
    workspace::prepare_remote_git_workspace(
        &node_home,
        &OperationId::new("op-orphan").unwrap(),
        "orphan-check",
        empty_bare.to_str().unwrap(),
        "steve/orphan",
        None,
        &Confine::open(&steve_home, &node_home),
        (steve_home.as_path(), node_home.as_path()),
        Some(&user_home),
    )
    .expect("prepare orphan");
    assert!(
        !workspace::untrusted_has_unpushed_commits(
            &empty_dir,
            &Confine::open(&steve_home, &node_home),
            (steve_home.as_path(), node_home.as_path()),
            Some(&user_home),
        )
        .unwrap(),
        "empty orphan repo with 0 commits must report no unpushed commits"
    );
    std::fs::write(empty_dir.join("orphan.txt"), "hello\n").unwrap();
    git_ok(&empty_dir, &["add", "orphan.txt"]);
    git_ok(&empty_dir, &["commit", "-m", "orphan commit"]);
    assert!(
        workspace::untrusted_has_unpushed_commits(
            &empty_dir,
            &Confine::open(&steve_home, &node_home),
            (steve_home.as_path(), node_home.as_path()),
            Some(&user_home),
        )
        .unwrap(),
        "orphan repo with 1 local commit must report unpushed commits"
    );

    node.shutdown().await;
}
