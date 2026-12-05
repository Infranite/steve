//! One-click upgrade of a local_release install (a signed macOS Hub). The Hub is the process the deploy
//! replaces, so the work runs in a one-shot launchd job (`steve-hub --upgrade-runner <home> <id>`): it
//! downloads the published release bundle, verifies its identity, preserves the installation's signing
//! identity and deploys through the native installation library. No interpreter, checkout or compiler is needed.
//! The deployment writes its steps into the same journal
//! the managed supervisor uses. The page follows it across the restart by reading the journal.
use super::*;
use std::process::Command;
use std::sync::Arc;
use steve_modules::vault::keystore::KeyStore;

/// Upper bound for downloading a verified release bundle archive in `run_bundle` (up to 512 MiB).
const BUNDLE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// What the runner builds, recorded in the operation when it is requested (paths, never secrets).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Spec {
    pub kind: String,
    /// The configured repository's git URL: the only place the tag comes from.
    pub source: String,
    /// The commit the release manifest names, set once the release is resolved.
    #[serde(default)]
    pub commit: Option<String>,
    #[serde(default)]
    pub log: Option<String>,
    #[serde(default)]
    pub launched_at: Option<u64>,
}

/// How a runner job is started: launchd, or (tests) recorded instead of run.
#[derive(Clone, Debug)]
pub enum Launch {
    Launchd,
    #[cfg(test)]
    Fake(std::sync::Arc<std::sync::Mutex<Vec<Operation>>>),
}

/// Held by the runner for its whole life: free means no runner is running.
fn runner_lock(u: &Updates) -> PathBuf {
    u.dir().join("runner.lock")
}

/// Whether another process holds the flock on `p` (the runner's lock).
/// Fails closed (returns `true`) on non-`NotFound` I/O errors so permission/FD failures never
/// falsely claim an upgrade runner is absent.
pub(super) fn busy(p: &Path) -> bool {
    match OpenOptions::new().read(true).write(true).open(p) {
        Ok(f) => f.try_lock().is_err(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Whether a live process holds the fcntl lock on `p`: ops/release.sh and ops/local-release.py both take
/// it on `releases/.release.lock` (`zsystem flock`, `fcntl.lockf`).
/// Fails closed (returns `true`) on non-`NotFound` open errors or `fcntl` errors.
pub(super) fn held(p: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let file = match OpenOptions::new().read(true).write(true).open(p) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    // SAFETY: a zeroed flock is a valid argument; F_GETLK only fills it in.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    // SAFETY: the fd is open for the duration of the call and `fl` outlives it.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut fl) };
    if rc < 0 {
        return true;
    }
    fl.l_type != libc::F_UNLCK as libc::c_short
}

/// What the runner holds a build to before it hands it the signing keychain's password. Whoever can
/// run the signed Hub (any process of the user, an agent's shell among them) can start
/// `steve-hub --upgrade-runner <home> <id>` with a journal and an environment of their own, so neither
/// decides: the home is the account's `~/.steve`, steve-keyhelper the one in it (not
/// `STEVE_KEYHELPER`), and the source and commit those of the release manifest of the configured
/// repository, read again here rather than taken from the journal.
/// What this can't rule out, as long as agents run unconfined as the same user: a build whose inputs
/// they changed (the checkout's objects, `~/.cargo`, Homebrew's directory, `STEVE_UPDATE_REPOSITORY`
/// in the caller's environment) still gets signed as the Hub. That takes an OS sandbox around the
/// agents, not checks here.
pub(super) struct Trust {
    /// The one `STEVE_HOME` whose password a build gets.
    pub home: Option<PathBuf>,
    /// For a version: the repository's git URL and the commit its release manifest names.
    #[allow(clippy::type_complexity)]
    pub release: Box<dyn Fn(&str) -> Result<(String, String)>>,
}

impl Trust {
    /// What only this binary decides.
    pub(super) fn installed() -> Self {
        Self {
            home: account_home().map(|h| h.join(".steve")),
            release: Box::new(released),
        }
    }

    /// Why the build of `spec` (release `version`, `commit`) in `home` does not get the password.
    fn refuses(&self, home: &Path, version: &str, spec: &Spec, commit: &str) -> Option<String> {
        let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let ours = self.home.as_deref().map(real);
        if ours.as_deref() != Some(real(home).as_path()) {
            return Some(steve_i18n::t!(
                "hub.upgrade.local.untrusted_home",
                home = ours
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
                    .as_str(),
                got = home.to_string_lossy().as_ref()
            ));
        }
        match (self.release)(version) {
            Ok((source, manifest)) if source == spec.source && manifest == commit => None,
            Ok((source, manifest)) => Some(steve_i18n::t!(
                "hub.upgrade.local.release_other",
                version = version,
                source = source.as_str(),
                commit = manifest.as_str()
            )),
            Err(e) => Some(steve_i18n::t!(
                "hub.upgrade.local.release_unconfirmed",
                version = version,
                error = format!("{e:#}").as_str()
            )),
        }
    }
}

/// This user's home directory as the account database has it (not `HOME`, which a caller sets).
pub(super) fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: a zeroed passwd is a valid out-parameter; getpwuid_r writes only into it and `buf`
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut out: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call, `buf.len()` is its size
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut pw,
            buf.as_mut_ptr(),
            buf.len(),
            &mut out,
        )
    };
    if rc != 0 || out.is_null() || pw.pw_dir.is_null() {
        return None;
    }
    // SAFETY: pw_dir points into `buf`, NUL-terminated, while `buf` lives
    let dir = unsafe { std::ffi::CStr::from_ptr(pw.pw_dir) };
    let dir = PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes()));
    dir.is_absolute().then_some(dir)
}

/// The configured repository's git URL and the commit of `version`'s release manifest, from GitHub.
fn released(version: &str) -> Result<(String, String)> {
    let repository = repository()?;
    let version = version.to_owned();
    // the runner runs inside the Hub binary's runtime; this blocks on a runtime of its own
    std::thread::spawn(move || -> Result<(String, String)> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let u = Updates {
            repository: repository.clone(),
            client: reqwest::Client::builder()
                .user_agent("Steve-updater/1")
                .timeout(std::time::Duration::from_secs(120))
                .build()?,
            api_base: "https://api.github.com".into(),
            web_base: "https://github.com".into(),
            ..Updates::journal(Path::new("/"))
        };
        let (_, manifest) = rt.block_on(u.resolve(&version))?;
        Ok((format!("{}/{repository}.git", u.web_base), manifest.commit))
    })
    .join()
    .map_err(|_| anyhow::anyhow!("the release check stopped"))?
}

fn identity_label(home: &Path) -> Result<String> {
    let ident: Value = read(&home.join("signing/identity.json"))?;
    let label = ident["label"].as_str().unwrap_or_default();
    if label.is_empty()
        || !label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    {
        bail!("signing/identity.json has no usable label")
    }
    Ok(label.to_owned())
}

/// What this machine lacks for a one-click local build and deploy; empty when it has everything.
pub fn local_missing(u: &Updates) -> Vec<String> {
    let mut missing = vec![];
    // Match the signing runner's trust boundary before offering the action. Custom-home managed
    // installs do not use this signing path; never advertise a local signer that will refuse later.
    let check_home = match &u.launch {
        Launch::Launchd => true,
        #[cfg(test)]
        Launch::Fake(_) => false,
    };
    if check_home {
        let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        match account_home().map(|h| h.join(".steve")) {
            Some(home) if real(&home) == real(&u.home) => {}
            Some(home) => missing.push(steve_i18n::t!(
                "hub.upgrade.local.untrusted_home",
                home = home.to_string_lossy().as_ref(),
                got = u.home.to_string_lossy().as_ref()
            )),
            None => missing.push("the account's installation home cannot be established".into()),
        }
    }
    if !cfg!(target_os = "macos") {
        missing.push("macOS (codesign, launchd)".to_owned());
    }
    if identity_label(&u.home).is_err() {
        missing.push("signing/identity.json".to_owned());
    }
    if !u.home.join("signing/steve-signing.keychain-db").is_file() {
        missing.push("signing/steve-signing.keychain-db".to_owned());
    }
    let store = signing_store(u, super::signing::helper);
    if !matches!(super::signing::password(store.as_deref()), Ok(Some(_))) {
        missing.push("signing password in the key store".to_owned());
    }
    missing
}

/// Both fake upgrade paths use the fixture's store, not process-wide vault settings.
fn signing_store(
    u: &Updates,
    lookup: impl FnOnce(&Path) -> Option<Arc<dyn KeyStore>>,
) -> Option<Arc<dyn KeyStore>> {
    #[cfg(test)]
    if matches!(u.launch, Launch::Fake(_)) {
        return steve_modules::vault::keystore::FileKeyStore::open(u.home.join("vault-keys"))
            .ok()
            .map(|store| Arc::new(store) as _);
    }
    lookup(&u.home)
}

/// The runner part of a new local_release request: only a stable version newer than this Hub, only when
/// no release (ops/release.sh, local-release.py, another runner) is running.
pub(super) fn prepare(u: &Updates, version: &semver::Version) -> Result<Spec> {
    let current = semver::Version::parse(u.current_hub.trim_start_matches('v')).map_err(|_| {
        anyhow::anyhow!(
            "{}",
            steve_i18n::t!(
                "hub.upgrade.local.unknown_current",
                current = u.current_hub.as_str()
            )
        )
    })?;
    if *version <= current {
        bail!(
            "{}",
            steve_i18n::t!(
                "hub.upgrade.local.not_newer",
                version = version.to_string(),
                current = current.to_string()
            )
        )
    }
    if busy(&runner_lock(u)) {
        bail!("{}", steve_i18n::t!("hub.upgrade.in_progress"))
    }
    if held(&u.home.join("releases/.release.lock")) {
        bail!("{}", steve_i18n::t!("hub.upgrade.local.release_running"))
    }
    Ok(Spec {
        kind: "release_bundle".into(),
        source: format!("{}/{}.git", u.web_base, u.repository),
        commit: None,
        log: None,
        launched_at: None,
    })
}

/// Resolve the release (tags only, from the configured repository), record its commit, start the job.
pub(super) async fn launch(u: &Updates, op: &mut Operation) -> Result<()> {
    let (_, manifest) = u.resolve(&op.version).await?;
    {
        let _guard = lock(&u.dir().join("journal.lock"))?;
        let mut fresh = u.operation(&op.id)?;
        if fresh.phase != "staging"
            || fresh
                .runner
                .as_ref()
                .is_none_or(|r| r.launched_at.is_some())
        {
            *op = fresh;
            return Ok(());
        }
        if busy(&runner_lock(u)) {
            bail!("{}", steve_i18n::t!("hub.upgrade.in_progress"))
        }
        let log = u.home.join("logs/release").join(format!(
            "upgrade-{}-{}.log",
            fresh.version,
            &fresh.id[..8]
        ));
        let spec = fresh.runner.as_mut().context("not a local upgrade")?;
        spec.commit = Some(manifest.commit.clone());
        spec.log = Some(log.to_string_lossy().into_owned());
        spec.launched_at = Some(now());
        fresh.updated_at = now();
        u.save(&fresh)?;
        *op = fresh;
    }
    match &u.launch {
        Launch::Launchd => launchd(u, op),
        #[cfg(test)]
        Launch::Fake(started) => {
            started.lock().unwrap().push(op.clone());
            Ok(())
        }
    }
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The job's environment: what finding the tools and the Hub takes, never the Hub's own environment
/// (steve.env holds credentials).
fn job_env(u: &Updates) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = [
        "HOME",
        "PATH",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "STEVE_PORT",
        // the repository the runner reads the release manifest from again
        "STEVE_UPDATE_REPOSITORY",
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok().map(|v| ((*k).to_owned(), v)))
    .collect();
    env.push(("STEVE_HOME".into(), u.home.to_string_lossy().into_owned()));
    env.push(("NO_COLOR".into(), "1".into()));
    env
}

pub(super) fn plist(label: &str, args: &[String], env: &[(String, String)], log: &str) -> String {
    let args: String = args
        .iter()
        .map(|a| format!("<string>{}</string>", xml(a)))
        .collect();
    let env: String = env
        .iter()
        .map(|(k, v)| format!("<key>{}</key><string>{}</string>", xml(k), xml(v)))
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array>{args}</array>
<key>EnvironmentVariables</key><dict>{env}</dict>
<key>RunAtLoad</key><true/>
<key>AbandonProcessGroup</key><true/>
<key>ProcessType</key><string>Standard</string>
<key>StandardOutPath</key><string>{log}</string>
<key>StandardErrorPath</key><string>{log}</string>
</dict></plist>
"#,
        label = xml(label),
        log = xml(log)
    )
}

fn launchd(u: &Updates, op: &Operation) -> Result<()> {
    let spec = op.runner.as_ref().context("not a local upgrade")?;
    let label = format!("{}.upgrade", identity_label(&u.home)?);
    // the release directory's own binary: `current` moves during the deploy
    let exe = fs::canonicalize(std::env::current_exe()?)?;
    let log = spec.log.clone().context("no log path")?;
    let log_path = PathBuf::from(&log);
    fs::create_dir_all(log_path.parent().context("log needs a parent")?)?;
    {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&log_path)?;
    }
    let file = u.dir().join("runner").join(format!("{}.plist", op.id));
    let args = [
        exe.to_string_lossy().into_owned(),
        "--upgrade-runner".into(),
        u.home.to_string_lossy().into_owned(),
        op.id.clone(),
    ];
    let body = plist(&label, &args, &job_env(u), &log);
    fs::create_dir_all(file.parent().unwrap())?;
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&file)?;
        f.write_all(body.as_bytes())?;
    }
    // Matches `steve_install::release::LAUNCHCTL_TIMEOUT` (30s) for local launchd job control.
    const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(30);
    let domain = format!("gui/{}", unsafe { libc::getuid() });
    // an earlier runner job stays loaded after it exits; the free runner lock says it isn't running
    let mut bootout = Command::new("/bin/launchctl");
    bootout.args(["bootout", &format!("{domain}/{label}")]);
    let _ = steve_runtime::process::run_bounded(
        &mut bootout,
        "/bin/launchctl",
        steve_runtime::process::BoundedOptions::silent("launchctl", LAUNCHCTL_TIMEOUT),
    );
    let mut bootstrap = Command::new("/bin/launchctl");
    bootstrap.arg("bootstrap").arg(&domain).arg(&file);
    let out = steve_runtime::process::run_bounded(
        &mut bootstrap,
        "/bin/launchctl",
        steve_runtime::process::BoundedOptions::capture("launchctl", LAUNCHCTL_TIMEOUT),
    )?;
    if !out.status.success() {
        bail!(
            "launchctl bootstrap {label}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
    }
    Ok(())
}

/// A local upgrade nobody finishes: its runner is gone (a reboot, a crash, the job never started)
/// without writing a result. Said once, with whether `current` had already moved.
pub(super) fn reap(u: &Updates, op: &mut Operation) -> Result<()> {
    let Some(spec) = op.runner.as_ref() else {
        return Ok(());
    };
    if op.terminal() || op.phase == "awaiting_approval" {
        return Ok(());
    }
    // the Hub resolves the release before the job starts, and launchd takes a moment to start it
    let (since, grace) = match spec.launched_at {
        Some(at) => (at.max(op.updated_at), 60_000),
        None => (op.updated_at, 600_000),
    };
    if now().saturating_sub(since) < grace || busy(&runner_lock(u)) {
        return Ok(());
    }
    let _guard = lock(&u.dir().join("journal.lock"))?;
    let mut fresh = u.operation(&op.id)?;
    if fresh.terminal() || busy(&runner_lock(u)) {
        *op = fresh;
        return Ok(());
    }
    let log = spec.log.clone().unwrap_or_default();
    let current = fs::canonicalize(u.home.join("current")).ok();
    let switched = current.is_some()
        && fresh.target.as_ref().and_then(|t| fs::canonicalize(t).ok()) == current;
    if switched {
        u.fail_committed(
            &mut fresh,
            steve_i18n::t!("hub.upgrade.local.gone_switched", log = log.as_str()),
        )?;
    } else {
        u.phase(
            &mut fresh,
            "failed",
            Some(steve_i18n::t!("hub.upgrade.local.gone", log = log.as_str())),
        )?;
    }
    *op = fresh;
    Ok(())
}

fn say(msg: impl std::fmt::Display) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    // SAFETY: localtime_r only writes the zeroed tm it is given.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    println!(
        "{:02}:{:02}:{:02} upgrade-runner: {msg}",
        tm.tm_hour, tm.tm_min, tm.tm_sec
    );
}

/// `steve-hub --upgrade-runner <home> <id>`: the job launchd starts. Exit 0 once the journal has a result.
pub fn main(home: &Path, id: &str) -> i32 {
    main_with(home, id, &Trust::installed())
}

/// [`main`], holding the build to `trust`.
pub(super) fn main_with(home: &Path, id: &str, trust: &Trust) -> i32 {
    let u = Updates::journal(home);
    let Ok(guard) = lock_file(&runner_lock(&u)) else {
        say("another runner holds the runner lock");
        return 75;
    };
    let mut op = match u.operation(id) {
        Ok(op) => op,
        Err(e) => {
            say(format!("no operation {id}: {e:#}"));
            return 1;
        }
    };
    if op.phase != "staging" || op.runner.is_none() {
        say(format!("operation {id} is {}: nothing to do", op.phase));
        return 0;
    }
    let result = run(&u, &mut op, trust);
    let code = match result {
        Ok(()) => 0,
        Err(e) => {
            say(format!("✗ {e:#}"));
            if let Ok(mut fresh) = u.operation(id)
                && !fresh.terminal()
            {
                let _ = u.phase(&mut fresh, "failed", Some(format!("{e:#}")));
            }
            1
        }
    };
    if let Ok(op) = u.operation(id) {
        say(format!(
            "result: {} {}",
            op.phase,
            op.error.unwrap_or_default()
        ));
    }
    drop(guard);
    code
}

fn lock_file(p: &Path) -> Result<File> {
    fs::create_dir_all(p.parent().context("lock needs a parent")?)?;
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(p)?;
    f.try_lock().map_err(|_| anyhow::anyhow!("busy"))?;
    Ok(f)
}

fn run(u: &Updates, op: &mut Operation, trust: &Trust) -> Result<()> {
    match op.runner.as_ref().map(|s| s.kind.as_str()) {
        Some("release_bundle") => run_bundle(u, op, trust),
        _ => bail!("unsupported upgrade runner"),
    }
}

/// A published artifact takes the same verified deployment path as an explicit maintainer build.
/// Nothing in this path invokes a compiler, package manager or Git checkout.
fn run_bundle(u: &Updates, op: &mut Operation, trust: &Trust) -> Result<()> {
    let spec = op.runner.clone().context("not a bundle upgrade")?;
    let commit = spec.commit.as_deref().context("release commit missing")?;
    if let Some(why) = trust.refuses(&u.home, &op.version, &spec, commit) {
        bail!("{why}")
    }
    let home = u.home.clone();
    let repository = repository()?;
    let mut staged = op.clone();
    // The CLI already runs within Tokio. Keep this one-shot runner's network on its own runtime.
    *op = std::thread::spawn(move || -> Result<Operation> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let network = Updates {
            home,
            repository,
            api_base: "https://api.github.com".into(),
            web_base: "https://github.com".into(),
            client: reqwest::Client::builder()
                .user_agent("Steve-updater/1")
                .timeout(BUNDLE_DOWNLOAD_TIMEOUT)
                .build()?,
            ..Updates::journal(Path::new("/"))
        };
        rt.block_on(network.stage(&mut staged))?;
        Ok(staged)
    })
    .join()
    .map_err(|_| anyhow::anyhow!("release download stopped"))??;
    let candidate = PathBuf::from(op.target.as_ref().context("download has no candidate")?);
    prepare_bundle(u, op, &spec, &candidate, trust)?;
    u.phase(op, "ready", None)?;
    let result = steve_install::release::deploy(
        &u.home,
        &candidate,
        Some(&op.id),
        steve_install::release::DEFAULT_DRAIN_TIMEOUT,
    )?;
    finish_deploy(u, op, &spec, Some(result.exit_code))
}

pub(super) fn prepare_bundle(
    u: &Updates,
    op: &mut Operation,
    spec: &Spec,
    candidate: &Path,
    trust: &Trust,
) -> Result<()> {
    prepare_bundle_with(
        u,
        op,
        spec,
        candidate,
        trust,
        |home, candidate, version, commit, password| {
            steve_install::signing::prepare_bundle(home, candidate, version, commit, password)
                .map(|_| ())
        },
    )
}

pub(super) fn prepare_bundle_with(
    u: &Updates,
    op: &mut Operation,
    spec: &Spec,
    candidate: &Path,
    trust: &Trust,
    prepare: impl FnOnce(&Path, &Path, &str, &str, &str) -> Result<()>,
) -> Result<()> {
    let commit = spec.commit.as_deref().context("release commit missing")?;
    if let Some(why) = trust.refuses(&u.home, &op.version, spec, commit) {
        bail!("{why}")
    }
    u.progress(op, "signing", None)?;
    let store = signing_store(u, super::signing::installed_helper);
    let pass = super::signing::password(store.as_deref())?
        .context("no existing installation signing identity")?;
    prepare(&u.home, candidate, &op.version, commit, pass.as_str())
}

fn finish_deploy(u: &Updates, op: &mut Operation, spec: &Spec, code: Option<i32>) -> Result<()> {
    let log = spec.log.clone().unwrap_or_default();
    let mut fresh = u.operation(&op.id)?;
    if fresh.terminal() {
        *op = fresh;
        return Ok(());
    }
    // The deploy exited before writing a terminal journal phase: map its exit code.
    let unchanged = matches!(fresh.phase.as_str(), "staging" | "ready");
    if code == Some(3) {
        u.fail_committed(
            &mut fresh,
            steve_i18n::t!("hub.upgrade.local.committed_failed", log = log.as_str()),
        )?;
        *op = fresh;
        return Ok(());
    }
    let pre_switch_untouched =
        matches!(fresh.phase.as_str(), "draining" | "stopping" | "backing_up")
            && fresh.progress.as_ref().map(|p| p.step.as_str()) != Some("probing");
    let prior_phase = fresh.phase.clone();
    let (phase, error) = match code {
        Some(0) => ("succeeded", None),
        Some(1) if unchanged => (
            "failed",
            Some(steve_i18n::t!(
                "hub.upgrade.local.deploy_refused",
                log = log.as_str()
            )),
        ),
        Some(1) => (
            "rolled_back",
            Some(steve_i18n::t!(
                "hub.upgrade.local.rolled_back",
                log = log.as_str()
            )),
        ),
        _ => {
            if pre_switch_untouched {
                fresh.failed_phase = Some(prior_phase);
            } else if !unchanged {
                fresh.error_code = Some(OperationErrorCode::RollbackFailed);
            }
            (
                "failed",
                Some(steve_i18n::t!(
                    "hub.upgrade.local.not_recovered",
                    log = log.as_str()
                )),
            )
        }
    };
    u.phase(&mut fresh, phase, error)?;
    *op = fresh;
    Ok(())
}
