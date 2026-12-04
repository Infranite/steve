use super::*;
#[test]
fn manifest_rejects_mixed_versions() {
    let mut m = fixture();
    assert!(client::validate_manifest(&m, "0.2.0").is_ok());
    m.web_version = "0.1.0".into();
    assert!(client::validate_manifest(&m, "0.2.0").is_err());
}
fn fixture() -> Manifest {
    Manifest {
        format_version: 1,
        version: "0.2.0".into(),
        commit: "a".repeat(40),
        hub_version: "0.2.0".into(),
        web_version: "0.2.0".into(),
        api_protocol: 1,
        schema: Schema {
            min_read: 1,
            max_read: 1,
            target: 1,
        },
        assets: vec![],
    }
}
#[test]
fn archive_links_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    header.set_mode(0o777);
    header.set_cksum();
    tar.append_link(&mut header, "escape", "/tmp").unwrap();
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    assert!(client::unpack(&bytes, dir.path(), &fixture()).is_err());
}
fn fast_check_backoff() -> steve_runtime::policy::Backoff {
    steve_runtime::policy::Backoff {
        base: Duration::from_millis(1),
        max: Duration::from_millis(5),
        factor: 2,
        jitter: steve_runtime::policy::Jitter::None,
        attempts: Some(CHECK_RETRY_ATTEMPTS),
        reset_after: None,
    }
}

fn test_updates(home: &Path) -> Updates {
    Updates {
        home: home.into(),
        repository: "Infranite/steve".into(),
        current_hub: "0.1.0".into(),
        current_web: "0.1.0".into(),
        managed: true,
        blocked_reason: None,
        client: reqwest::Client::builder().no_proxy().build().unwrap(),
        api_base: String::new(),
        web_base: String::new(),
        repo: PathBuf::new(),
        kind: None,
        launch: crate::upgrades::runner::Launch::Launchd,
        check_timeout: Duration::from_secs(2),
        check_backoff: fast_check_backoff(),
    }
}

#[test]
fn durable_request_is_idempotent_and_permission_separated() {
    let dir = tempfile::tempdir().unwrap();
    let u = test_updates(dir.path());
    let op = u.request("0.2.0", "one", "agent:s", false).unwrap();
    assert_eq!(op.phase, "awaiting_approval");
    assert_eq!(op.previous_version.as_deref(), Some("0.1.0"));
    assert_eq!(op.source, OperationSource::InApp);
    assert_eq!(
        u.request("0.2.0", "one", "agent:s", false).unwrap().id,
        op.id
    );
    assert!(u.request("0.3.0", "one", "agent:s", false).is_err());
    assert!(u.request("0.2.0", "two", "agent:other", false).is_err());
    assert_eq!(u.approve(&op.id, "owner").unwrap().phase, "staging");
}

#[test]
fn an_unmanaged_install_names_its_kind_and_why_it_is_not_upgraded_here() {
    let dir = tempfile::tempdir().unwrap();
    let u = Updates {
        managed: false,
        ..test_updates(dir.path())
    };
    // the test binary runs from a cargo target dir: source, or external when that lives elsewhere
    let install = u.install(Path::new(""));
    let reason = install.reason().unwrap();
    let status = u.status().unwrap();
    assert_eq!(status.install.kind, install.kind);
    assert!(!status.capability.managed);
    assert_eq!(status.capability.reason, reason);
    let refused = u.request("0.2.0", "one", "agent:s", false).unwrap_err();
    assert_eq!(refused.to_string(), reason);
}

#[test]
fn legacy_macos_service_disables_one_click_and_returns_typed_state() {
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join("logs/release");
    fs::create_dir_all(&logs).unwrap();
    atomic(
        &logs.join("macos-upgrade-0.13.0-20261126-220000.json"),
        &json!({
            "version": "0.13.0",
            "release": "/Users/example/.steve/releases/0.13.0-aaaaaaaa",
            "previous": "/Users/example/.steve/releases/0.12.0",
            "previous_version": "0.12.0",
            "started": "20261126-220000",
            "started_at": 1_764_165_600_000_u64,
            "finished": "20261126-220030",
            "finished_at": 1_764_165_630_000_u64,
            "ok": false,
            "recovered": true,
            "error": "probe failed: database busy",
        }),
    )
    .unwrap();
    let u = Updates {
        current_hub: "0.12.0".into(),
        current_web: "0.12.0".into(),
        kind: Some(install::InstallKind::LegacyMacosService),
        ..test_updates(dir.path())
    };
    let reason = u.execution_reason().expect("one-click must be disabled");
    let status = u.status().unwrap();
    assert_eq!(
        status.install.kind,
        install::InstallKind::LegacyMacosService
    );
    assert_eq!(
        status.capability.reason_code,
        Some(CapabilityReasonCode::LegacyMacosService)
    );
    assert_eq!(status.capability.reason, reason);
    let op = status
        .operation
        .expect("legacy macOS service must still surface latest upgrade receipt");
    assert_eq!(op.phase, "rolled_back");
    assert_eq!(op.version, "0.13.0");
    assert_eq!(op.previous_version.as_deref(), Some("0.12.0"));
    assert_eq!(op.source, OperationSource::TerminalDeploy);
    assert!(u.request("0.13.0", "legacy-macos", "owner", true).is_err());
}

#[tokio::test]
async fn github_checks_validate_assets_and_bind_cache_to_repository_and_both_versions() {
    use axum::response::IntoResponse;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    let home = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let fetch_calls = calls.clone();
    let outage = Arc::new(AtomicBool::new(true));
    let fail = outage.clone();
    let url = base.clone();
    let app=axum::Router::new().route("/repos/test/{repo}/releases/latest",axum::routing::get(move|axum::extract::Path(repo):axum::extract::Path<String>|{
        let url=url.clone();let calls=fetch_calls.clone();let fail=fail.clone();async move{
            calls.fetch_add(1,Ordering::SeqCst);
            if repo=="absent"{return axum::http::StatusCode::NOT_FOUND.into_response()}
            if repo=="limited"{return axum::http::StatusCode::TOO_MANY_REQUESTS.into_response()}
            if repo=="flaky"&&fail.load(Ordering::SeqCst){return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()}
            let mut assets=vec![];
            if repo!="no-manifest"{assets.push(json!({"name":"steve-release.json","browser_download_url":format!("{url}/manifest/{repo}")}));}
            if repo!="missing-bundle"{assets.push(json!({"name":"bundle.tar.gz","browser_download_url":format!("{url}/bundle")}));}
            axum::Json(json!({"tag_name":"v0.2.0","html_url":"https://github.com/test/release","body":"changes","draft":false,"prerelease":false,"assets":assets})).into_response()
        }
    })).route("/manifest/{repo}",axum::routing::get(|axum::extract::Path(repo):axum::extract::Path<String>|async move{
        if repo=="broken"{return axum::Json(json!({"invalid":"manifest"})).into_response()}
        let mut manifest=fixture();manifest.assets.push(Asset{target:if repo=="unsupported"{"other-platform".into()}else{platform()},name:"bundle.tar.gz".into(),size:4,sha256:"a".repeat(64)});
        axum::Json(manifest).into_response()
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut u = Updates {
        repository: "test/good".into(),
        api_base: base,
        ..test_updates(home.path())
    };
    assert_eq!(u.check().await.unwrap().status, CheckStatus::Available);
    let first = calls.load(Ordering::SeqCst);
    assert_eq!(u.check().await.unwrap().status, CheckStatus::Available);
    assert_eq!(calls.load(Ordering::SeqCst), first);
    u.current_hub = "0.2.0".into();
    assert!(u.status().unwrap().check.is_none());
    assert_eq!(u.check().await.unwrap().status, CheckStatus::Available);
    assert_eq!(calls.load(Ordering::SeqCst), first + 1);
    u.current_web = "0.2.0".into();
    assert_eq!(u.check().await.unwrap().status, CheckStatus::UpToDate);
    assert_eq!(calls.load(Ordering::SeqCst), first + 2);
    u.current_hub = "0.10.0".into();
    assert_eq!(u.check().await.unwrap().status, CheckStatus::Ahead);
    u.current_hub = "dev".into();
    assert_eq!(u.check().await.unwrap().status, CheckStatus::UnknownCurrent);
    for (repo, status, error_kind) in [
        ("absent", CheckStatus::NoRelease, None),
        (
            "no-manifest",
            CheckStatus::Error,
            Some(CheckErrorKind::InvalidManifest),
        ),
        (
            "broken",
            CheckStatus::Error,
            Some(CheckErrorKind::InvalidManifest),
        ),
        ("unsupported", CheckStatus::UnsupportedPlatform, None),
        ("missing-bundle", CheckStatus::UnsupportedPlatform, None),
    ] {
        u.repository = format!("test/{repo}");
        let got = u.check().await.unwrap();
        assert_eq!((got.status, got.error_kind), (status, error_kind), "{repo}");
    }
    u.repository = "test/flaky".into();
    let flaky = u.check().await.unwrap();
    assert_eq!(flaky.status, CheckStatus::Unavailable);
    assert_eq!(flaky.error_kind, Some(CheckErrorKind::UpstreamServer));
    outage.store(false, Ordering::SeqCst);
    let before = calls.load(Ordering::SeqCst);
    assert_eq!(u.check().await.unwrap().status, CheckStatus::Unavailable);
    assert_eq!(calls.load(Ordering::SeqCst), before);
    let mut cached = u.cached_check().unwrap();
    cached.result.checked_at = now() - 61_000;
    atomic(&u.dir().join("check.json"), &cached).unwrap();
    assert_eq!(u.check().await.unwrap().status, CheckStatus::UnknownCurrent);
    assert_eq!(calls.load(Ordering::SeqCst), before + 1);
    u.repository = "test/limited".into();
    let limited = u.check().await.unwrap();
    assert_eq!(limited.status, CheckStatus::Unavailable);
    assert_eq!(limited.error_kind, Some(CheckErrorKind::RateLimited));
    let before = calls.load(Ordering::SeqCst);
    let mut cached = u.cached_check().unwrap();
    cached.result.checked_at = now() - 61_000;
    atomic(&u.dir().join("check.json"), &cached).unwrap();
    assert_eq!(u.check().await.unwrap().status, CheckStatus::Unavailable);
    assert_eq!(calls.load(Ordering::SeqCst), before);
    server.abort();
}

#[tokio::test]
async fn github_bundle_stages_only_after_hash_and_pair_validation() {
    use sha2::{Digest, Sha256};
    let home = tempfile::tempdir().unwrap();
    let embedded = fixture();
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    for (name, bytes) in [
        ("release.json", serde_json::to_vec(&embedded).unwrap()),
        ("web/dist/release.json", br#"{"version":"0.2.0"}"#.to_vec()),
        ("web/dist/index.html", b"<html>release</html>".to_vec()),
        ("bin/steve-hub", b"#!/bin/sh\nexit 0\n".to_vec()),
        ("bin/steve-node", b"#!/bin/sh\nexit 0\n".to_vec()),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, name, bytes.as_slice()).unwrap();
    }
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    let mut manifest = fixture();
    manifest.assets.push(Asset {
        target: platform(),
        name: "bundle.tar.gz".into(),
        size: bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(&bytes)),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let release = json!({"tag_name":"v0.2.0","html_url":"https://github.com/test/good/releases/tag/v0.2.0","body":"changes","draft":false,"prerelease":false,"assets":[{"name":"steve-release.json","browser_download_url":format!("{base}/manifest")},{"name":"bundle.tar.gz","browser_download_url":format!("{base}/bundle")}]});
    let corrupt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let switch = corrupt.clone();
    let app = axum::Router::new()
        .route(
            "/repos/test/good/releases/tags/v0.2.0",
            axum::routing::get(move || {
                let r = release.clone();
                async move { axum::Json(r) }
            }),
        )
        .route(
            "/manifest",
            axum::routing::get(move || {
                let m = manifest.clone();
                async move { axum::Json(m) }
            }),
        )
        .route(
            "/bundle",
            axum::routing::get(move || {
                let mut b = bytes.clone();
                if switch.load(std::sync::atomic::Ordering::Relaxed) {
                    b[0] ^= 1
                }
                // A real streamed body leaves time to observe a durable, partial download.
                async move {
                    axum::body::Body::from_stream(futures::stream::unfold(
                        (b, 0),
                        |(b, at)| async move {
                            if at >= b.len() {
                                return None;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(650)).await;
                            let end = (at + b.len().div_ceil(2)).min(b.len());
                            Some((Ok::<_, std::io::Error>(b[at..end].to_vec()), (b, end)))
                        },
                    ))
                }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let u = Updates {
        repository: "test/good".into(),
        api_base: base,
        ..test_updates(home.path())
    };
    let mut op = u.request("0.2.0", "download", "owner", true).unwrap();
    let id = op.id.clone();
    let observe = async {
        for _ in 0..60 {
            let receipt = u.operation(&id).unwrap();
            if let Some(p) = receipt.progress.and_then(|p| p.download)
                && p.received_bytes > 0
                && p.received_bytes < p.total_bytes
            {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    };
    let (staged, partial) = tokio::join!(u.stage(&mut op), observe);
    staged.unwrap();
    assert!(
        partial,
        "the journal exposes measured progress before download completes"
    );
    assert_eq!(op.phase, "ready");
    assert!(
        PathBuf::from(op.target.clone().unwrap())
            .join("bin/steve-hub")
            .exists()
    );
    assert!(
        PathBuf::from(op.target.clone().unwrap())
            .join("bin/steve-node")
            .exists()
    );
    assert!(!home.path().join("current").exists());
    u.phase(&mut op, "failed", None).unwrap();
    corrupt.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut bad = u.request("0.2.0", "corrupt", "owner", true).unwrap();
    assert!(
        u.stage(&mut bad)
            .await
            .unwrap_err()
            .to_string()
            .contains("SHA256")
    );
    assert!(bad.target.is_none());
    assert!(!home.path().join("current").exists());
    server.abort();
}

#[test]
fn unpack_rejects_bundle_without_steve_node() {
    let home = tempfile::tempdir().unwrap();
    let dest = home.path().join("unpacked");
    fs::create_dir_all(&dest).unwrap();
    let embedded = fixture();
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    for (name, bytes) in [
        ("release.json", serde_json::to_vec(&embedded).unwrap()),
        ("web/dist/release.json", br#"{"version":"0.2.0"}"#.to_vec()),
        ("web/dist/index.html", b"<html>release</html>".to_vec()),
        ("bin/steve-hub", b"#!/bin/sh\nexit 0\n".to_vec()),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_size(bytes.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        tar.append_data(&mut h, name, bytes.as_slice()).unwrap();
    }
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    let err = super::client::unpack(&bytes, &dest, &embedded).unwrap_err();
    assert!(
        err.to_string().contains("Hub/Node/Web"),
        "expected missing Hub/Node/Web error, got: {err:#}"
    );
}

#[test]
fn interrupted_journal_pointer_is_repaired_without_stealing_another_operation() {
    let home = tempfile::tempdir().unwrap();
    let u = Updates {
        repository: "test/good".into(),
        ..test_updates(home.path())
    };
    let orphan = u.request("0.2.0", "interrupted", "owner", false).unwrap();
    fs::remove_file(u.dir().join("active.json")).unwrap();
    assert_eq!(
        u.request("0.2.0", "interrupted", "owner", false)
            .unwrap()
            .id,
        orphan.id
    );
    assert_eq!(u.active().unwrap().unwrap().id, orphan.id);
    fs::remove_file(u.dir().join("active.json")).unwrap();
    let active = u.request("0.3.0", "other", "owner", false).unwrap();
    assert!(
        u.request("0.2.0", "interrupted", "owner", false)
            .unwrap_err()
            .to_string()
            .contains("冲突")
    );
    assert_eq!(u.active().unwrap().unwrap().id, active.id);
    assert!(u.approve(&orphan.id, "owner").is_err());
    let mut expired = active;
    expired.created_at = now() - 86_400_001;
    u.save(&expired).unwrap();
    assert!(u.approve(&expired.id, "owner").is_err());
    assert_eq!(u.operation(&expired.id).unwrap().phase, "failed");
}

#[test]
#[allow(clippy::zombie_processes)] // The nested fixture intentionally dies with its child via process-group SIGKILL.
fn managed_orphan_exit_kills_group_descendants() {
    use std::os::unix::process::ExitStatusExt;
    const FIXTURE: &str = "STEVE_TEST_ORPHAN_DESCENDANT_FILE";
    if let Ok(path) = std::env::var(FIXTURE) {
        eprintln!(
            "orphan fixture pid={} pgid={}",
            std::process::id(),
            unsafe { libc::getpgrp() }
        );
        let descendant = std::process::Command::new("/bin/sleep")
            .arg("60")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        fs::write(path, descendant.id().to_string()).unwrap();
        exit_orphaned_managed_hub();
    }
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "upgrades::tests::managed_orphan_exit_kills_group_descendants",
        "--nocapture",
    ])
    .env(FIXTURE, &pid_file)
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());
    let process = steve_runtime::testkit::ProcessGuard::spawn_direct(&mut cmd).unwrap();
    let child_pid = process.id();
    let output = process.wait_with_output().unwrap();
    // macOS can report the explicit fallback exit before delivering SIGKILL to the fixture itself.
    // Neither status proves its workers died: observe the descendant before any parent cleanup.
    let expected_status =
        output.status.signal() == Some(libc::SIGKILL) || output.status.code() == Some(70);
    let pid = fs::read_to_string(&pid_file)
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .filter(|pid| *pid > 0);
    let mut descendant_dead = false;
    if let Some(pid) = pid {
        for _ in 0..40 {
            if unsafe { libc::kill(pid, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                descendant_dead = true;
                break;
            }
            // An exited orphan awaiting init reaping is also dead, not a surviving worker.
            if let Ok(out) = std::process::Command::new("/bin/ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
            {
                let state = String::from_utf8_lossy(&out.stdout);
                if out.status.success() && state.trim().starts_with('Z') {
                    descendant_dead = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    // Preserve the observations above. Cleanup must never make a broken group kill pass this test.
    if !expected_status || !descendant_dead {
        unsafe {
            libc::kill(-(child_pid as i32), libc::SIGKILL);
            if let Some(pid) = pid {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
    assert!(
        descendant_dead,
        "managed Hub descendant survived process-group shutdown (or its PID was unavailable): fixture={child_pid}, descendant={pid:?}, status={}; stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        expected_status,
        "orphan fixture pid={child_pid}, status={}, code={:?}; stdout={} stderr={}",
        output.status,
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn status_names_the_backup_a_failed_upgrade_recovers_from() {
    let dir = tempfile::tempdir().unwrap();
    let u = test_updates(dir.path());
    assert!(u.status().unwrap().backup.is_none());
    let mut op = u.request("0.2.0", "one", "owner", true).unwrap();
    let status = u.status().unwrap();
    let backup = status.backup.unwrap();
    assert!(
        backup.snapshot_id.is_none(),
        "no backup before the supervisor made one"
    );
    assert_eq!(backup.dir, crate::backup::root(&u.home));
    let snapshot = "a".repeat(64);
    op.backup_snapshot = Some(snapshot.clone().try_into().unwrap());
    u.save(&op).unwrap();
    assert_eq!(
        u.status()
            .unwrap()
            .backup
            .unwrap()
            .snapshot_id
            .unwrap()
            .as_str(),
        snapshot
    );
}

/// The signing keychain's password in these homes (ops/sign-setup.sh's form).
const SIGNING_PASS: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A local_release install as `ops/local-release.py` leaves it: the signing identity and keychain files and
/// a checkout. The runner job is recorded, never started.
/// A Hub ready for a one-click local build. Only on macOS: elsewhere `runner::local_missing` names
/// the platform, so the tests that use this are ignored there.
fn local(home: &Path, repo: &Path, api_base: String) -> (Updates, Arc<Mutex<Vec<Operation>>>) {
    fs::create_dir_all(home.join("signing")).unwrap();
    fs::write(
        home.join("signing/identity.json"),
        r#"{"label":"dev.example.steve","hub_identifier":"h","keyhelper_identifier":"k","vault_service":"v"}"#,
    )
    .unwrap();
    fs::write(home.join("signing/steve-signing.keychain-db"), "").unwrap();
    let store =
        steve_modules::vault::keystore::FileKeyStore::open(home.join("vault-keys")).unwrap();
    steve_modules::vault::keystore::signing::set(&store, SIGNING_PASS).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let started = Arc::new(Mutex::new(vec![]));
    let u = Updates {
        home: home.into(),
        repository: "test/good".into(),
        current_hub: "0.2.0".into(),
        current_web: "0.2.0".into(),
        managed: false,
        blocked_reason: None,
        client: reqwest::Client::new(),
        api_base: api_base.clone(),
        web_base: api_base,
        repo: repo.into(),
        kind: Some(install::InstallKind::LocalRelease),
        launch: runner::Launch::Fake(started.clone()),
        check_timeout: Duration::from_secs(2),
        check_backoff: fast_check_backoff(),
    };
    (u, started)
}
use std::sync::{Arc, Mutex};

fn release_server_app(base: &str) -> axum::Router {
    let mut manifest = fixture();
    for v in [
        &mut manifest.version,
        &mut manifest.hub_version,
        &mut manifest.web_version,
    ] {
        *v = "0.3.0".into();
    }
    manifest.commit = "b".repeat(40);
    let stable = json!({"tag_name":"v0.3.0","html_url":"https://github.com/test/good/releases/tag/v0.3.0","body":"","draft":false,"prerelease":false,"assets":[{"name":"steve-release.json","browser_download_url":format!("{base}/manifest")}]});
    let draft = json!({"tag_name":"v0.4.0","html_url":"https://github.com/test/good/releases/tag/v0.4.0","body":"","draft":true,"prerelease":false,"assets":[]});
    axum::Router::new()
        .route(
            "/repos/test/good/releases/tags/v0.3.0",
            axum::routing::get(move || {
                let r = stable.clone();
                async move { axum::Json(r) }
            }),
        )
        .route(
            "/repos/test/good/releases/tags/v0.4.0",
            axum::routing::get(move || {
                let r = draft.clone();
                async move { axum::Json(r) }
            }),
        )
        .route(
            "/manifest",
            axum::routing::get(move || {
                let m = manifest.clone();
                async move { axum::Json(m) }
            }),
        )
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "a local_release upgrade needs macOS (codesign, launchd)"
)]
async fn local_release_upgrades_only_to_a_newer_stable_tag_one_at_a_time_outside_the_hub() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = release_server_app(&base);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (u, started) = local(home.path(), repo.path(), base);
    fs::remove_dir_all(repo.path().join(".git")).unwrap();

    // An installed release remains upgradable without a source checkout.
    assert_eq!(u.execution_reason(), None);
    assert_eq!(
        u.status().unwrap().capability.reason,
        "local_release runner"
    );
    use steve_modules::vault::keystore::{FileKeyStore, KeyStore, signing};
    let store = FileKeyStore::open(home.path().join("vault-keys")).unwrap();
    store.delete(signing::ACCOUNT).unwrap();
    let reason = u.execution_reason().unwrap();
    assert!(
        reason.contains("signing password in the key store"),
        "{reason}"
    );
    assert!(u.request("0.3.0", "k0", "owner", true).is_err());
    signing::set(&store, SIGNING_PASS).unwrap();

    // tags only: stable, strictly newer than what runs
    for refused in ["0.2.0", "0.1.9", "0.3.0-rc.1", "main", "v0.3.0+local"] {
        assert!(
            u.request(refused, &format!("k-{refused}"), "owner", true)
                .is_err(),
            "{refused}"
        );
    }
    let mut op = u.request("v0.3.0", "k1", "owner", true).unwrap();
    assert_eq!(op.phase, "staging");
    let spec = op.runner.clone().unwrap();
    assert_eq!(spec.kind, "release_bundle");
    assert!(spec.source.ends_with("/test/good.git"), "{}", spec.source);
    assert_eq!(
        spec.commit, None,
        "the commit comes from the release, not the request"
    );

    // one at a time
    let busy = u.request("0.3.0", "k2", "owner", true).unwrap_err();
    assert!(busy.to_string().contains("进行中"), "{busy}");

    // resolved from the configured repository's release, then handed to the runner job
    runner::launch(&u, &mut op).await.unwrap();
    let launched = started.lock().unwrap().clone();
    assert_eq!(launched.len(), 1);
    let spec = launched[0].runner.clone().unwrap();
    assert_eq!(spec.commit.as_deref(), Some("b".repeat(40).as_str()));
    assert!(spec.log.unwrap().contains("logs/release/upgrade-0.3.0-"));
    assert!(spec.launched_at.is_some());
    assert_eq!(u.operation(&op.id).unwrap().runner, launched[0].runner);
    // launching again (a retried approve) starts nothing new
    runner::launch(&u, &mut op).await.unwrap();
    assert_eq!(started.lock().unwrap().len(), 1);

    // the runner holds its lock: the operation is in progress however long the build takes
    let mut old = u.operation(&op.id).unwrap();
    old.updated_at = now() - 3_600_000;
    old.runner.as_mut().unwrap().launched_at = Some(now() - 3_600_000);
    u.save(&old).unwrap();
    let held = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(u.dir().join("runner.lock"))
        .unwrap();
    held.lock().unwrap();
    assert_eq!(u.status().unwrap().operation.unwrap().phase, "staging");
    // the runner is gone without a result (a reboot): failed, saying the version was not switched
    drop(held);
    // a process another test forks keeps a copy of the descriptor (and the lock) until it execs
    let mut status = u.status().unwrap();
    for _ in 0..50 {
        if status.operation.as_ref().map(|o| o.phase.as_str()) == Some("failed") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        status = u.status().unwrap();
    }
    let failed_op = status.operation.unwrap();
    assert_eq!(failed_op.phase, "failed");
    let error = failed_op.error.as_deref().unwrap();
    assert!(
        error.contains("没有切换") && error.contains("upgrade-0.3.0-"),
        "{error}"
    );
    assert_eq!(status.backup.unwrap().dir, crate::backup::root(home.path()));

    // a draft is no target, even when someone asks for it
    let mut draft = u.request("0.4.0", "k3", "owner", true).unwrap();
    let e = runner::launch(&u, &mut draft).await.unwrap_err();
    assert!(e.to_string().contains("stable"), "{e}");
    assert_eq!(started.lock().unwrap().len(), 1);
    server.abort();
}

#[test]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "a local_release upgrade needs macOS (codesign, launchd)"
)]
fn a_release_script_or_local_release_running_refuses_a_local_upgrade() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let (u, _) = local(home.path(), repo.path(), String::new());
    let lock = home.path().join("releases/.release.lock");
    fs::create_dir_all(lock.parent().unwrap()).unwrap();
    fs::write(&lock, "").unwrap();
    // another process holds the fcntl lock, the way ops/release.sh and local-release.py do
    let Ok(mut holder) = steve_runtime::testkit::process::Command::new("python3")
        .args([
            "-c",
            "import fcntl,sys,time; f=open(sys.argv[1],'a'); fcntl.lockf(f,fcntl.LOCK_EX); print('held',flush=True); time.sleep(30)",
        ])
        .arg(&lock)
        .stdout(std::process::Stdio::piped())
        .spawn()
    else {
        eprintln!("no python3: skipped");
        return;
    };
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(holder.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    assert_eq!(line.trim(), "held");
    let refused = u
        .request("0.3.0", "while-releasing", "owner", true)
        .unwrap_err();
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert!(refused.to_string().contains(".release.lock"), "{refused}");
    assert!(u.request("0.3.0", "after", "owner", true).is_ok());
}

/// Native signing receives the installation password in-process after checking release trust.
#[test]
#[cfg_attr(not(target_os = "macos"), ignore = "local signing needs macOS")]
fn verified_bundle_preparation_needs_no_checkout_and_rechecks_trust() {
    use steve_modules::vault::keystore::{FileKeyStore, KeyStore, signing};

    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    let (u, _) = local(home.path(), repo.path(), String::new());
    fs::remove_dir_all(repo.path().join(".git")).unwrap();
    let mut op = u.request("0.3.0", "artifact", "owner", true).unwrap();
    let candidate = home
        .path()
        .join("releases")
        .join(format!("0.3.0-{}", op.id));
    fs::create_dir_all(&candidate).unwrap();
    let mut spec = op.runner.clone().unwrap();
    spec.commit = Some("b".repeat(40));
    let source = spec.source.clone();
    let trust = runner::Trust {
        home: Some(home.path().into()),
        release: Box::new(move |_| Ok((source.clone(), "b".repeat(40)))),
    };
    let prepare =
        |home: &Path, bundle: &Path, version: &str, commit: &str, password: &str| -> Result<()> {
            assert_eq!(version, "0.3.0");
            assert_eq!(commit, "b".repeat(40));
            assert_eq!(password, SIGNING_PASS);
            fs::write(home.join("prepared"), bundle.to_string_lossy().as_bytes())?;
            Ok(())
        };
    runner::prepare_bundle_with(&u, &mut op, &spec, &candidate, &trust, prepare).unwrap();
    assert_eq!(
        fs::read_to_string(home.path().join("prepared")).unwrap(),
        candidate.to_string_lossy()
    );
    fs::remove_file(home.path().join("prepared")).unwrap();
    spec.commit = Some("a".repeat(40));
    assert!(runner::prepare_bundle_with(&u, &mut op, &spec, &candidate, &trust, prepare).is_err());
    assert!(!home.path().join("prepared").exists());

    // A trusted bundle still cannot be prepared if this installation has no signing password.
    spec.commit = Some("b".repeat(40));
    let store = FileKeyStore::open(home.path().join("vault-keys")).unwrap();
    store.delete(signing::ACCOUNT).unwrap();
    let error =
        runner::prepare_bundle_with(&u, &mut op, &spec, &candidate, &trust, prepare).unwrap_err();
    assert_eq!(
        error.to_string(),
        "no existing installation signing identity"
    );
    assert!(!home.path().join("prepared").exists());
}

#[test]
fn the_page_notice_reads_only_an_available_check_for_this_hub() {
    let home = tempfile::tempdir().unwrap();
    let cfg = crate::config::Config::from_vars(|k: &str| match k {
        "HOME" | "STEVE_HOME" => Some(home.path().to_string_lossy().into_owned()),
        "STEVE_VERSION" => Some("0.2.0".into()),
        "STEVE_WEB_DIR" => Some(home.path().join("web").to_string_lossy().into_owned()),
        "STEVE_ADAPTER_CLAUDE" | "STEVE_ADAPTER_CODEX" => Some("unused".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(available(&cfg), None);
    let cached = |status: CheckStatus, hub: &str| CachedCheck {
        repository: "Infranite/steve".into(),
        current_hub: hub.into(),
        current_web: crate::web::web_version(&cfg),
        result: Check {
            status,
            checked_at: now(),
            version: Some("0.3.0".into()),
            release_url: None,
            notes: None,
            error_kind: None,
            error: None,
        },
    };
    atomic(
        &home.path().join("updates/check.json"),
        &cached(CheckStatus::Available, &cfg.version),
    )
    .unwrap();
    assert_eq!(available(&cfg).as_deref(), Some("0.3.0"));
    atomic(
        &home.path().join("updates/check.json"),
        &cached(CheckStatus::UpToDate, &cfg.version),
    )
    .unwrap();
    assert_eq!(available(&cfg), None);
    // a check made by the Hub before an upgrade says nothing about this one
    atomic(
        &home.path().join("updates/check.json"),
        &cached(CheckStatus::Available, "0.0.1"),
    )
    .unwrap();
    assert_eq!(available(&cfg), None);
}

#[tokio::test]
async fn a_rate_limited_api_falls_back_to_the_github_release_redirect() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut manifest = fixture();
    manifest.assets.push(Asset {
        target: platform(),
        name: "bundle.tar.gz".into(),
        size: 4,
        sha256: "a".repeat(64),
    });
    let url = base.clone();
    let app = axum::Router::new()
        .route(
            "/repos/test/good/releases/latest",
            axum::routing::get(|| async { axum::http::StatusCode::FORBIDDEN }),
        )
        .route(
            "/test/good/releases/latest",
            axum::routing::get(move || {
                let url = url.clone();
                async move {
                    axum::response::Redirect::to(&format!("{url}/test/good/releases/tag/v0.2.0"))
                }
            }),
        )
        .route(
            "/test/good/releases/download/v0.2.0/steve-release.json",
            axum::routing::get(move || {
                let m = manifest.clone();
                async move { axum::Json(m) }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let u = Updates {
        repository: "test/good".into(),
        api_base: base.clone(),
        web_base: base,
        ..test_updates(home.path())
    };
    let c = u.check().await.unwrap();
    assert_eq!(
        (c.status, c.version.as_deref()),
        (CheckStatus::Available, Some("0.2.0")),
        "{c:?}"
    );
    server.abort();
}

#[cfg(unix)]
#[test]
fn the_runner_trusts_the_accounts_own_steve_home_not_the_environment() {
    let t = runner::Trust::installed();
    let home = t.home.expect("the account has a home directory");
    assert!(home.is_absolute() && home.ends_with(".steve"), "{home:?}");
}

/// The supervisor asks the candidate's own `--check-config` before it drains, in the environment the
/// child would get; a candidate from before the check is not asked (it would start a Hub).
#[cfg(unix)]
#[tokio::test]
async fn the_supervisor_asks_the_candidate_about_this_environment_before_draining() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let cfg = crate::config::Config::from_vars(|k: &str| match k {
        "HOME" | "STEVE_HOME" => Some(home.path().to_string_lossy().into_owned()),
        "STEVE_HOST" => Some("127.0.0.1,::1".into()),
        "STEVE_PORT" => Some("9123".into()),
        "STEVE_ADAPTER_CLAUDE" | "STEVE_ADAPTER_CODEX" => Some("unused".into()),
        _ => None,
    })
    .unwrap();
    let bundle = |name: &str, check: bool| {
        let d = home.path().join(name);
        fs::create_dir_all(d.join("bin")).unwrap();
        let asked = d.join("asked");
        let info = if check { r#","check_config":true"# } else { "" };
        let hub = d.join("bin/steve-hub");
        fs::write(
            &hub,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  --build-info) echo '{{\"version\":\"0.2.0\"{info}}}' ;;\n  \
                 --check-config) echo \"$STEVE_HOST|$STEVE_PORT|$STEVE_HOME\" > '{}'\n    \
                 echo '{{\"ok\":false,\"errors\":[\"STEVE_X: refused\"],\"listen\":[]}}'; exit 2 ;;\n  \
                 *) exit 9 ;;\nesac\n",
                asked.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hub, fs::Permissions::from_mode(0o755)).unwrap();
        (d, asked)
    };
    let (d, asked) = bundle("new", true);
    let e = supervisor::check_candidate(&cfg, &d, &fixture())
        .await
        .expect_err("refused");
    let e = format!("{e:#}");
    assert!(
        e.contains("STEVE_X: refused") && e.contains("没有排空"),
        "{e}"
    );
    assert_eq!(
        fs::read_to_string(&asked).unwrap().trim(),
        format!("127.0.0.1,::1|9123|{}", cfg.home.display())
    );

    let (d, asked) = bundle("old", false);
    supervisor::check_candidate(&cfg, &d, &fixture())
        .await
        .expect("an older candidate is not asked");
    assert!(!asked.exists());
}

#[tokio::test]
async fn update_check_retries_transient_5xx_and_timeout_and_distinguishes_manifest_errors() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let recover_hits = Arc::new(AtomicUsize::new(0));
    let always_500_hits = Arc::new(AtomicUsize::new(0));
    let timeout_hits = Arc::new(AtomicUsize::new(0));
    let bad_manifest_hits = Arc::new(AtomicUsize::new(0));

    let url = base.clone();
    let rh = recover_hits.clone();
    let ah = always_500_hits.clone();
    let th = timeout_hits.clone();
    let bh = bad_manifest_hits.clone();

    let app = axum::Router::new()
        .route(
            "/repos/test/{repo}/releases/latest",
            axum::routing::get(
                move |axum::extract::Path(repo): axum::extract::Path<String>| {
                    let url = url.clone();
                    async move {
                        let asset_url = format!("{url}/manifest/{repo}");
                        axum::Json(json!({
                            "tag_name": "v0.12.0",
                            "html_url": "https://github.com/test/release/v0.12.0",
                            "body": "notes",
                            "draft": false,
                            "prerelease": false,
                            "assets": [
                                {"name": "steve-release.json", "browser_download_url": asset_url},
                                {"name": "bundle.tar.gz", "browser_download_url": format!("{url}/bundle")},
                            ],
                        }))
                        .into_response()
                    }
                },
            ),
        )
        .route(
            "/manifest/{repo}",
            axum::routing::get(
                move |axum::extract::Path(repo): axum::extract::Path<String>| {
                    let rh = rh.clone();
                    let ah = ah.clone();
                    let th = th.clone();
                    let bh = bh.clone();
                    async move {
                        match repo.as_str() {
                            "recover" => {
                                let n = rh.fetch_add(1, Ordering::SeqCst);
                                if n < 2 {
                                    return axum::http::StatusCode::INTERNAL_SERVER_ERROR
                                        .into_response();
                                }
                                let mut m = fixture();
                                m.version = "0.12.0".into();
                                m.hub_version = "0.12.0".into();
                                m.web_version = "0.12.0".into();
                                m.assets.push(Asset {
                                    target: platform(),
                                    name: "bundle.tar.gz".into(),
                                    size: 4,
                                    sha256: "a".repeat(64),
                                });
                                axum::Json(m).into_response()
                            }
                            "always500" => {
                                ah.fetch_add(1, Ordering::SeqCst);
                                axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
                            }
                            "slow" => {
                                th.fetch_add(1, Ordering::SeqCst);
                                tokio::time::sleep(Duration::from_millis(250)).await;
                                axum::http::StatusCode::OK.into_response()
                            }
                            "badmanifest" => {
                                bh.fetch_add(1, Ordering::SeqCst);
                                axum::Json(json!({"format_version": 99})).into_response()
                            }
                            _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                },
            ),
        );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let home = tempfile::tempdir().unwrap();
    let mut u = Updates {
        repository: "test/recover".into(),
        current_hub: "0.11.0".into(),
        current_web: "0.11.0".into(),
        api_base: base,
        check_timeout: Duration::from_millis(80),
        ..test_updates(home.path())
    };

    // 1) Transient 500s on steve-release.json retry with bounded backoff and succeed when upstream recovers.
    let recovered = u.check().await.unwrap();
    assert_eq!(recovered.status, CheckStatus::Available);
    assert_eq!(recovered.error_kind, None);
    assert_eq!(recovered.error, None);
    assert_eq!(
        recover_hits.load(Ordering::SeqCst),
        (CHECK_RETRY_ATTEMPTS + 1) as usize
    );

    // 2) Persistent 500 exhausts bounded retries and reports typed Unavailable (not permanent Error).
    u.repository = "test/always500".into();
    let outage = u.check().await.unwrap();
    assert_eq!(outage.status, CheckStatus::Unavailable);
    assert_eq!(outage.error_kind, Some(CheckErrorKind::UpstreamServer));
    assert!(outage.error.as_deref().unwrap_or_default().contains("500"));
    assert_eq!(
        always_500_hits.load(Ordering::SeqCst),
        (CHECK_RETRY_ATTEMPTS + 1) as usize
    );

    // 3) Request timeout exhausts bounded retries and reports typed Unavailable / Timeout.
    u.repository = "test/slow".into();
    let timed_out = u.check().await.unwrap();
    assert_eq!(timed_out.status, CheckStatus::Unavailable);
    assert_eq!(timed_out.error_kind, Some(CheckErrorKind::Timeout));
    assert_eq!(
        timeout_hits.load(Ordering::SeqCst),
        (CHECK_RETRY_ATTEMPTS + 1) as usize
    );

    // 4) Semantic manifest error is NOT retried and reports permanent Error / InvalidManifest.
    u.repository = "test/badmanifest".into();
    let invalid = u.check().await.unwrap();
    assert_eq!(invalid.status, CheckStatus::Error);
    assert_eq!(invalid.error_kind, Some(CheckErrorKind::InvalidManifest));
    assert_eq!(bad_manifest_hits.load(Ordering::SeqCst), 1);

    server.abort();
}

#[test]
fn status_prefers_latest_terminal_deploy_and_enriches_restored_version() {
    let home = tempfile::tempdir().unwrap();
    let mut u = Updates {
        current_hub: "0.11.0".into(),
        current_web: "0.11.0".into(),
        ..test_updates(home.path())
    };
    let op_id = uuid::Uuid::new_v4().to_string();
    let failed_at = parse_local_stamp_ms("20261126-143012").unwrap();
    let failed_op = Operation {
        id: op_id.clone(),
        idempotency_key: "web-upgrade:Infranite/steve:0.12.0".into(),
        version: "0.12.0".into(),
        phase: "rolled_back".into(),
        created_at: failed_at,
        updated_at: failed_at + 500,
        requested_by: "owner".into(),
        approved_by: Some("owner".into()),
        approved_at: Some(failed_at),
        error: Some("backup failed: restic unavailable".into()),
        error_code: None,
        failed_phase: None,
        previous: None,
        previous_version: None,
        target: Some("/tmp/releases/0.12.0".into()),
        source: OperationSource::InApp,
        runner: Some(runner::Spec {
            kind: "release_bundle".into(),
            source: "https://github.com/Infranite/steve.git".into(),
            ..Default::default()
        }),
        backup_snapshot: None,
        progress: None,
        drain: None,
    };
    u.save(&failed_op).unwrap();
    atomic(&u.dir().join("active.json"), &json!({"id": op_id})).unwrap();

    // Matching pre-operation_id local receipt written by the same failed in-app deploy.
    let logs = home.path().join("logs/release");
    fs::create_dir_all(&logs).unwrap();
    atomic(
        &logs.join("local-0.12.0-20261126-143012.json"),
        &json!({
            "version": "0.12.0",
            "release": "/tmp/releases/0.12.0",
            "previous": "/Users/example/.steve/releases/0.11.0-local-abcdef1",
            "started": "20261126-143012",
            "ok": false,
            "phase": "backup",
            "error": "backup failed: restic unavailable",
            "recovered": true
        }),
    )
    .unwrap();

    // While still running 0.11.0: the rolled-back in-app op is shown with enriched previous_version=0.11.0,
    // and its paired local-*.json is deduplicated rather than duplicated into history.
    let before = u.status().unwrap();
    let current_op = before.operation.expect("active failure shown on 0.11.0");
    assert_eq!(current_op.id, op_id);
    assert_eq!(current_op.version, "0.12.0");
    assert_eq!(current_op.previous_version.as_deref(), Some("0.11.0"));
    assert!(before.history.is_empty(), "{:?}", before.history);

    // Owner then upgrades to 0.12.0 via terminal `--local-release deploy`.
    atomic(
        &logs.join("local-0.12.0-20261126-150000.json"),
        &json!({
            "version": "0.12.0",
            "release": "/Users/example/.steve/releases/0.12.0-local-1234567",
            "previous": "/Users/example/.steve/releases/0.11.0-local-abcdef1",
            "started": "20261126-150000",
            "finished": "20261126-150045",
            "ok": true
        }),
    )
    .unwrap();
    u.current_hub = "0.12.0".into();
    u.current_web = "0.12.0".into();

    let after = u.status().unwrap();
    let latest = after
        .operation
        .expect("latest terminal deploy becomes current status");
    assert_eq!(latest.source, OperationSource::TerminalDeploy);
    assert_eq!(latest.phase, "succeeded");
    assert_eq!(latest.version, "0.12.0");
    assert_eq!(latest.previous_version.as_deref(), Some("0.11.0"));
    assert_eq!(after.history.len(), 1);
    assert_eq!(after.history[0].id, op_id);
    assert_eq!(after.history[0].phase, "rolled_back");
    assert_eq!(after.history[0].previous_version.as_deref(), Some("0.11.0"));
}

#[test]
fn status_hides_stale_failure_when_running_version_already_matches_target() {
    let home = tempfile::tempdir().unwrap();
    let mut u = Updates {
        current_hub: "0.12.0".into(),
        current_web: "0.12.0".into(),
        ..test_updates(home.path())
    };
    let op_id = uuid::Uuid::new_v4().to_string();
    let failed_op = Operation {
        id: op_id.clone(),
        idempotency_key: "k-stale".into(),
        version: "0.12.0".into(),
        phase: "rolled_back".into(),
        created_at: 1_000,
        updated_at: 2_000,
        requested_by: "owner".into(),
        approved_by: Some("owner".into()),
        approved_at: Some(1_000),
        error: Some("backup failed".into()),
        error_code: None,
        failed_phase: None,
        previous: Some("/Users/example/.steve/releases/0.11.0-local-aaaaaaa".into()),
        previous_version: Some("0.11.0".into()),
        target: Some("/Users/example/.steve/releases/0.12.0".into()),
        source: OperationSource::InApp,
        runner: None,
        backup_snapshot: None,
        progress: None,
        drain: None,
    };
    u.save(&failed_op).unwrap();
    atomic(&u.dir().join("active.json"), &json!({"id": op_id})).unwrap();

    // No terminal receipt at all, yet Hub + Web are already 0.12.0 -> stale failure moves to history only.
    let status = u.status().unwrap();
    assert!(
        status.operation.is_none(),
        "stale failure must not appear as current status"
    );
    assert_eq!(status.history.len(), 1);
    assert_eq!(status.history[0].id, op_id);
    assert_eq!(
        status.history[0].previous_version.as_deref(),
        Some("0.11.0")
    );

    // Pair mismatch (Hub 0.12.0, Web 0.11.0): a failed 0.12.0 repair is NOT stale and still shows.
    u.current_web = "0.11.0".into();
    let mismatched = u.status().unwrap();
    assert_eq!(
        mismatched.operation.as_ref().map(|o| o.id.as_str()),
        Some(op_id.as_str())
    );
    assert!(mismatched.history.is_empty());
}

#[tokio::test]
async fn check_retry_policy_retries_5xx_and_timeout_and_stops_on_manifest_error() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let backoff = fast_check_backoff();

    // Transient 500 recovers on the final bounded retry.
    let hits = AtomicUsize::new(0);
    let recovered = backoff
        .retry(
            || async {
                let n = hits.fetch_add(1, Ordering::SeqCst);
                if n < CHECK_RETRY_ATTEMPTS as usize {
                    Err(client::classify_http_status(
                        reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                        "500".into(),
                    ))
                } else {
                    Ok("0.12.0")
                }
            },
            client::CheckFailure::retry_action,
        )
        .await;
    assert_eq!(recovered.unwrap(), "0.12.0");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        (CHECK_RETRY_ATTEMPTS + 1) as usize
    );

    // Persistent timeout exhausts bounded retries and maps to CheckStatus::Unavailable.
    let timeout_hits = AtomicUsize::new(0);
    let timed_out = backoff
        .retry(
            || async {
                timeout_hits.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>(client::CheckFailure {
                    kind: CheckErrorKind::Timeout,
                    detail: "timed out".into(),
                })
            },
            client::CheckFailure::retry_action,
        )
        .await
        .unwrap_err();
    assert_eq!(timed_out.status(), CheckStatus::Unavailable);
    assert_eq!(timed_out.kind, CheckErrorKind::Timeout);
    assert_eq!(
        timeout_hits.load(Ordering::SeqCst),
        (CHECK_RETRY_ATTEMPTS + 1) as usize
    );

    // Manifest error stops immediately without retrying and maps to CheckStatus::Error.
    let manifest_hits = AtomicUsize::new(0);
    let invalid = backoff
        .retry(
            || async {
                manifest_hits.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>(client::CheckFailure {
                    kind: CheckErrorKind::InvalidManifest,
                    detail: "bad manifest".into(),
                })
            },
            client::CheckFailure::retry_action,
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.status(), CheckStatus::Error);
    assert_eq!(invalid.kind, CheckErrorKind::InvalidManifest);
    assert_eq!(manifest_hits.load(Ordering::SeqCst), 1);
}

fn maintenance_test_env() -> (tempfile::TempDir, Config, steve_store::Store, Updates) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = crate::config::Config::from_vars(|k: &str| match k {
        "HOME" | "STEVE_HOME" => Some(dir.path().to_string_lossy().into_owned()),
        "STEVE_VERSION" => Some("0.22.0".into()),
        "STEVE_WEB_DIR" => Some(dir.path().join("web").to_string_lossy().into_owned()),
        "STEVE_ADAPTER_CLAUDE" | "STEVE_ADAPTER_CODEX" => Some("unused".into()),
        _ => None,
    })
    .unwrap();
    let db = cfg.db_path();
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();
    let u = test_updates(dir.path());
    (dir, cfg, store, u)
}

fn sample_upgrade_op(phase: &str, updated_at: u64) -> Operation {
    Operation {
        id: uuid::Uuid::new_v4().to_string(),
        idempotency_key: format!("k-{phase}-{updated_at}"),
        version: "0.23.0".into(),
        phase: phase.into(),
        created_at: updated_at.saturating_sub(1_000),
        updated_at,
        requested_by: "owner".into(),
        approved_by: Some("owner".into()),
        approved_at: Some(updated_at.saturating_sub(1_000)),
        error: None,
        error_code: None,
        failed_phase: None,
        previous: None,
        previous_version: Some("0.22.0".into()),
        target: None,
        source: OperationSource::InApp,
        runner: Some(runner::Spec {
            kind: "release_bundle".into(),
            source: "https://github.com/Infranite/steve.git".into(),
            commit: None,
            log: None,
            launched_at: Some(updated_at.saturating_sub(1_000)),
        }),
        backup_snapshot: None,
        progress: None,
        drain: None,
    }
}

#[test]
fn old_hub_boot_clears_leftover_maintenance_after_failed_upgrade_and_preserves_active_or_manual_drain()
 {
    let (_dir, cfg, store, u) = maintenance_test_env();

    // 1) Pure manual drain (no upgrade records): boot must preserve durable maintenance.
    store.maintenance_set(true).unwrap();
    assert!(!clear_abandoned_maintenance_with(&cfg, &store, false));
    assert!(store.maintenance());

    // 2) Pre-switch failed upgrade recorded at or after `settings.updated` with no locks held:
    //    boot clears stale maintenance and writes succeed again.
    let maint_ts = store.maintenance_updated_at().unwrap().unwrap();
    let mut failed_op = sample_upgrade_op("failed", maint_ts + 500);
    failed_op.failed_phase = Some("backup".into());
    failed_op.error = Some("backup failed: backup_repository_locked".into());
    u.save(&failed_op).unwrap();
    assert!(clear_abandoned_maintenance_with(&cfg, &store, false));
    assert!(!store.maintenance());
    store
        .write(|_| Ok::<(), steve_store::StoreError>(()))
        .expect("writes must succeed once stale maintenance is cleared");

    // 3) Active upgrade holding runner.lock or supervisor.lock: boot must NOT clear maintenance.
    store.maintenance_set(true).unwrap();
    let maint_ts2 = store.maintenance_updated_at().unwrap().unwrap();
    let mut newer_failed = sample_upgrade_op("failed", maint_ts2 + 500);
    newer_failed.failed_phase = Some("backup".into());
    u.save(&newer_failed).unwrap();

    let runner_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(u.dir().join("runner.lock"))
        .unwrap();
    runner_lock.lock().unwrap();
    assert!(!clear_abandoned_maintenance_with(&cfg, &store, false));
    assert!(store.maintenance());
    drop(runner_lock);

    let sup_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(u.dir().join("supervisor.lock"))
        .unwrap();
    sup_lock.lock().unwrap();
    assert!(!clear_abandoned_maintenance_with(&cfg, &store, false));
    assert!(store.maintenance());
    drop(sup_lock);

    // 4) Once the latest upgrade succeeded, a later manual drain must be preserved.
    let ok_op = sample_upgrade_op("succeeded", maint_ts2 + 1_000);
    u.save(&ok_op).unwrap();
    assert!(!clear_abandoned_maintenance_with(&cfg, &store, false));
    assert!(store.maintenance());

    // 5) Active interrupted mid-backup upgrade (not probing) with free locks clears stale maintenance.
    let mut crashed_op = sample_upgrade_op("backing_up", maint_ts2 + 2_000);
    crashed_op.progress = Some(Progress {
        step: "backing_up".into(),
        started_at: maint_ts2 + 1_500,
        updated_at: maint_ts2 + 2_000,
        download: None,
    });
    u.save(&crashed_op).unwrap();
    atomic(&u.dir().join("active.json"), &json!({"id": crashed_op.id})).unwrap();
    assert!(clear_abandoned_maintenance_with(&cfg, &store, false));
    assert!(!store.maintenance());
}

#[test]
fn clear_abandoned_maintenance_refuses_all_unsafe_post_mutation_and_manual_drain_states() {
    // Case 1: CommittedStartupFailed (post-commit degraded Hub) MUST stay in maintenance.
    {
        let (_dir, cfg, store, u) = maintenance_test_env();
        store.maintenance_set(true).unwrap();
        let maint_ts = store.maintenance_updated_at().unwrap().unwrap();
        let mut op = sample_upgrade_op("failed", maint_ts + 500);
        op.error_code = Some(OperationErrorCode::CommittedStartupFailed);
        op.error = Some("committed startup failed".into());
        u.save(&op).unwrap();
        assert!(
            !clear_abandoned_maintenance_with(&cfg, &store, false),
            "committed_startup_failed must keep maintenance for operator inspection"
        );
        assert!(store.maintenance());
    }

    // Case 2: releases/.macos-rollback.json in stage="probed" OR stage="backed_up" with a
    // non-null probe_pid (mid-probe crash/power loss) MUST stay in maintenance.
    for (case_name, payload) in [
        (
            "stage=probed",
            json!({
                "stage": "probed",
                "started": "20261203-040000",
                "updated": "20261203-040001"
            }),
        ),
        (
            "stage=backed_up with non-null probe_pid",
            json!({
                "stage": "backed_up",
                "probe_pid": 42424,
                "started": "20261203-040000",
                "updated": "20261203-040001"
            }),
        ),
    ] {
        let (dir, cfg, store, _u) = maintenance_test_env();
        store.maintenance_set(true).unwrap();
        let maint_ts = store.maintenance_updated_at().unwrap().unwrap();
        fs::create_dir_all(dir.path().join("releases")).unwrap();
        let mut body = payload;
        body["updated_at_ms"] = json!(maint_ts + 500);
        atomic(&dir.path().join("releases/.macos-rollback.json"), &body).unwrap();
        assert!(
            !clear_abandoned_maintenance_with(&cfg, &store, false),
            "macos-rollback ({case_name}) touched the DB and must keep maintenance"
        );
        assert!(store.maintenance());
    }

    // Case 3: In-app deploy crashed during candidate probe (phase="backing_up", step="probing")
    // MUST stay in maintenance.
    {
        let (_dir, cfg, store, u) = maintenance_test_env();
        store.maintenance_set(true).unwrap();
        let maint_ts = store.maintenance_updated_at().unwrap().unwrap();
        let mut op = sample_upgrade_op("backing_up", maint_ts + 500);
        op.progress = Some(Progress {
            step: "probing".into(),
            started_at: maint_ts + 100,
            updated_at: maint_ts + 500,
            download: None,
        });
        u.save(&op).unwrap();
        atomic(&u.dir().join("active.json"), &json!({"id": op.id})).unwrap();
        assert!(
            !clear_abandoned_maintenance_with(&cfg, &store, false),
            "deploy crashed in step=probing must keep maintenance"
        );
        assert!(store.maintenance());
    }

    // Case 4: DatabaseRecoveryRequired, RollbackFailed, rolling_back, and unknown failed_phase
    // MUST all stay in maintenance.
    for (label, configure) in [
        (
            "database_recovery_required",
            Box::new(|op: &mut Operation| {
                op.phase = "failed".into();
                op.error_code = Some(OperationErrorCode::DatabaseRecoveryRequired);
            }) as Box<dyn Fn(&mut Operation)>,
        ),
        (
            "rollback_failed",
            Box::new(|op: &mut Operation| {
                op.phase = "failed".into();
                op.error_code = Some(OperationErrorCode::RollbackFailed);
            }),
        ),
        (
            "rolling_back",
            Box::new(|op: &mut Operation| {
                op.phase = "rolling_back".into();
            }),
        ),
        (
            "unknown_failed_phase",
            Box::new(|op: &mut Operation| {
                op.phase = "failed".into();
                op.failed_phase = None;
            }),
        ),
    ] {
        let (_dir, cfg, store, u) = maintenance_test_env();
        store.maintenance_set(true).unwrap();
        let maint_ts = store.maintenance_updated_at().unwrap().unwrap();
        let mut op = sample_upgrade_op("failed", maint_ts + 500);
        configure(&mut op);
        u.save(&op).unwrap();
        atomic(&u.dir().join("active.json"), &json!({"id": op.id})).unwrap();
        assert!(
            !clear_abandoned_maintenance_with(&cfg, &store, false),
            "{label} must keep maintenance"
        );
        assert!(store.maintenance());
    }

    // Case 5: Historical pre-switch failure at T1 followed by a LATER manual drain at T2 > T1
    // MUST preserve maintenance.
    {
        let (_dir, cfg, store, u) = maintenance_test_env();
        store.maintenance_set(true).unwrap();
        let maint_ts = store.maintenance_updated_at().unwrap().unwrap();
        let mut old_failed = sample_upgrade_op("failed", maint_ts.saturating_sub(60_000));
        old_failed.failed_phase = Some("backup".into());
        u.save(&old_failed).unwrap();
        assert!(
            !clear_abandoned_maintenance_with(&cfg, &store, false),
            "manual drain enabled after an older failure must remain in maintenance"
        );
        assert!(store.maintenance());
    }

    // Case 6: Stale releases/.macos-rollback.json (stage="rolled_back" at T1) superseded by a
    // newer succeeded deploy (T2) and later manual drain (T3) MUST preserve maintenance.
    {
        let (dir, cfg, store, u) = maintenance_test_env();
        store.maintenance_set(true).unwrap();
        let maint_ts = store.maintenance_updated_at().unwrap().unwrap();
        fs::create_dir_all(dir.path().join("releases")).unwrap();
        atomic(
            &dir.path().join("releases/.macos-rollback.json"),
            &json!({
                "stage": "rolled_back",
                "updated_at_ms": maint_ts.saturating_sub(120_000),
                "started": "20261201-010000",
                "updated": "20261201-010030"
            }),
        )
        .unwrap();
        let newer_ok = sample_upgrade_op("succeeded", maint_ts.saturating_sub(60_000));
        u.save(&newer_ok).unwrap();
        assert!(
            !clear_abandoned_maintenance_with(&cfg, &store, false),
            "stale .macos-rollback.json rolled_back must never override newer succeeded or later manual drain"
        );
        assert!(store.maintenance());
    }
}

#[test]
fn clear_abandoned_maintenance_respects_release_lock_upgrade_id_and_fail_closed_locks() {
    use std::io::BufRead;
    use std::process::{Command, Stdio};

    let (dir, cfg, store, u) = maintenance_test_env();
    store.maintenance_set(true).unwrap();
    let maint_ts = store.maintenance_updated_at().unwrap().unwrap();
    let mut failed_op = sample_upgrade_op("failed", maint_ts + 500);
    failed_op.failed_phase = Some("backup".into());
    u.save(&failed_op).unwrap();

    // 1) STEVE_UPGRADE_ID set (candidate Hub under supervisor verification): must NOT clear.
    assert!(!clear_abandoned_maintenance_with(&cfg, &store, true));
    assert!(store.maintenance());

    // 2) Cross-process POSIX fcntl lock held on releases/.release.lock: must NOT clear.
    let releases = dir.path().join("releases");
    fs::create_dir_all(&releases).unwrap();
    let release_lock_path = releases.join(".release.lock");
    let mut holder = Command::new("python3")
        .args([
            "-c",
            "import fcntl, sys\nf = open(sys.argv[1], 'a+')\nfcntl.lockf(f, fcntl.LOCK_EX)\nprint('LOCKED', flush=True)\nsys.stdin.read()\n",
        ])
        .arg(&release_lock_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn python3 release lock holder");
    let mut stdout = std::io::BufReader::new(holder.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "LOCKED");

    assert!(
        runner::held(&release_lock_path),
        "runner::held must detect cross-process fcntl lock"
    );
    assert!(
        !clear_abandoned_maintenance_with(&cfg, &store, false),
        "active releases/.release.lock must block startup maintenance clearing"
    );
    assert!(store.maintenance());

    drop(holder.stdin.take());
    let _ = holder.wait();
    assert!(!runner::held(&release_lock_path));

    // 3) Unreadable lock files fail closed (busy/held return true) rather than fail open.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked_runner = u.dir().join("runner.lock");
        fs::write(&locked_runner, b"").unwrap();
        fs::set_permissions(&locked_runner, fs::Permissions::from_mode(0o000)).unwrap();
        let denied = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&locked_runner)
            .is_err();
        let busy_res = runner::busy(&locked_runner);
        let held_res = runner::held(&locked_runner);
        fs::set_permissions(&locked_runner, fs::Permissions::from_mode(0o600)).unwrap();
        let _ = fs::remove_file(&locked_runner);
        if denied {
            assert!(
                busy_res,
                "runner::busy must fail closed on permission error"
            );
            assert!(
                held_res,
                "runner::held must fail closed on permission error"
            );
        }
    }

    // 4) Once locks are free and upgrade_id_set=false, clearing succeeds.
    assert!(clear_abandoned_maintenance_with(&cfg, &store, false));
    assert!(!store.maintenance());
}

#[tokio::test(flavor = "multi_thread")]
async fn supervisor_drain_times_out_within_budget_lifts_maintenance_and_names_blocking_route() {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use tokio::sync::Notify;

    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    assert_ne!(port, 8440);
    let vars: std::collections::HashMap<String, String> = [
        ("HOME", h.display().to_string()),
        ("STEVE_HOME", h.join("steve").display().to_string()),
        ("STEVE_PORT", port.to_string()),
        ("STEVE_HOST", "127.0.0.1".into()),
        ("STEVE_PUBLIC_URL", format!("http://127.0.0.1:{port}")),
        ("STEVE_DEV_LOGIN", "1".into()),
        ("STEVE_REPO", "/nonexistent".into()),
        ("STEVE_VAULT_KEYSTORE", "file".into()),
        ("STEVE_FORBID_REAL_HOSTS", "1".into()),
        ("STEVE_NO_RESUME", "1".into()),
        ("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CLAUDE", "/usr/bin/false".into()),
        ("STEVE_ADAPTER_CODEX", "/usr/bin/false".into()),
        ("STEVE_WEB_DIR", h.join("no-web").display().to_string()),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v))
    .collect();
    let vars = Arc::new(vars);
    let get = {
        let vars = vars.clone();
        move |k: &str| vars.get(k).cloned()
    };
    let cfg = Arc::new(crate::config::Config::from_vars(&get).unwrap());
    for d in [&cfg.data_dir, &cfg.worktrees, &cfg.scratch] {
        std::fs::create_dir_all(d).unwrap();
    }
    let bus = crate::bus::Bus::new(Arc::new(steve_runtime::cache::Caches::new(
        Default::default(),
    )));
    let assembly = crate::Assembly::builtin();
    let w = crate::wire::wire_assembly(&cfg, &bus, Arc::new(get.clone()), &assembly).unwrap();
    let store = w.modules.as_ref().unwrap().store.clone();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let hang_routes = axum::Router::new().route(
        "/test/hang/{id}",
        axum::routing::post({
            let entered = entered.clone();
            let release = release.clone();
            move || {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    axum::http::StatusCode::OK
                }
            }
        }),
    );
    let st = crate::api::AppState::new(cfg.clone(), w.backend, w.domain, bus)
        .with_modules(w.modules)
        .with_node(w.node);
    crate::app::boot(&st).await.unwrap();
    let app = crate::app::app(
        st,
        w.auth,
        w.mcp,
        w.module_routes.merge(hang_routes),
        w.root_routes,
    );
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let base = format!("http://127.0.0.1:{port}");
    let web = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let login = web.get(format!("{base}/auth/dev")).send().await.unwrap();
    let cookie = login
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|c| c.starts_with("steve_session="))
        .map(|c| c.split(';').next().unwrap_or_default().to_string())
        .unwrap();

    let token = "synthetic-supervisor-token-for-test-00000000000000000";
    std::fs::create_dir_all(cfg.home.join("updates")).unwrap();
    std::fs::write(
        cfg.home.join("updates/control-token.json"),
        serde_json::to_vec(token).unwrap(),
    )
    .unwrap();

    let entered_wait = entered.notified();
    let hang_handle = tokio::spawn({
        let web = web.clone();
        let base = base.clone();
        let cookie = cookie.clone();
        async move {
            let _ = web
                .post(format!("{base}/api/test/hang/secret-item-123"))
                .header("cookie", cookie)
                .send()
                .await;
        }
    });
    tokio::time::timeout(Duration::from_secs(5), entered_wait)
        .await
        .expect("hanging handler must start before drain begins");

    let u = test_updates(&cfg.home);
    let mut op = u.request("0.2.0", "drain-hang", "agent:s", false).unwrap();
    let control_client = supervisor::local_client().unwrap();
    let drain_budget = Duration::from_millis(400);
    let started = std::time::Instant::now();
    let err = supervisor::drain_with_timeout(
        &cfg,
        &u,
        &control_client,
        &mut op,
        drain_budget,
        Duration::from_millis(40),
    )
    .await
    .expect_err("hanging mutation must fail drain");
    supervisor::release_maintenance(&cfg, &control_client)
        .await
        .expect("maintenance must lift cleanly after drain timeout");
    let total_elapsed = started.elapsed();

    assert!(
        total_elapsed < Duration::from_secs(2),
        "drain + lift must stay bounded near drain_budget (got {total_elapsed:?})"
    );
    assert!(
        !store.maintenance(),
        "maintenance must be inactive after drain failure recovery"
    );
    let after = web
        .post(format!("{base}/api/workspaces"))
        .header("cookie", &cookie)
        .json(&json!({"name": "after-lift"}))
        .send()
        .await
        .unwrap();
    assert_ne!(
        after.status().as_u16(),
        503,
        "POST mutations must succeed again once maintenance is lifted"
    );

    let msg = format!("{err:#}");
    assert!(
        msg.contains("upgrade_drain_timed_out") && msg.contains("POST /api/test/hang/{id}"),
        "error must explain the blocking route: {msg}"
    );
    assert!(
        !msg.contains("secret-item-123"),
        "route template must not leak entity IDs: {msg}"
    );

    let drain_val = op
        .drain
        .as_ref()
        .expect("operation retains final drain view");
    let blockers = drain_val["blockers"].as_array().unwrap();
    let activity = blockers
        .iter()
        .find(|b| b["kind"] == "activity" && b["state"] == "http_mutation")
        .expect("http_mutation blocker recorded");
    assert_eq!(activity["count"], 1);
    let reqs = activity["requests"].as_array().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["method"], "POST");
    assert_eq!(reqs[0]["route"], "/api/test/hang/{id}");
    assert!(reqs[0]["started_at"].as_u64().unwrap() > 0);
    assert!(reqs[0]["age_ms"].as_u64().unwrap() >= 200);
    assert!(
        !drain_val.to_string().contains("secret-item-123"),
        "drain view must only carry matched route template"
    );

    release.notify_one();
    let _ = hang_handle.await;
    let settled = steve_runtime::testkit::eventually("permit releases after response", || async {
        store.activities().is_empty()
    })
    .await;
    assert!(settled);
    server.abort();
}
