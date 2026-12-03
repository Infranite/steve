use super::{FileScope, engine::Failure};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use steve_store::backup::{self as storage, BackupError, CancelFlag, CopyOptions};

const STATE: &[&str] = &[
    "secrets",
    "steve.env",
    "plugins/installed.lock.json",
    "plugins/stores.json",
];
const ASSETS: &[&str] = &[
    "data/files",
    "workspaces",
    "deliveries",
    "plugins/instances",
    "plugins/daemons",
];
const IDENTITY: &str = "signing/identity.json";
const SIGNING: &[&str] = &[IDENTITY, "signing/steve-signing.keychain-db"];
/// Upper bound on a companion `daemon.json` manifest read while staging a backup.
const MAX_COMPANION_STATE_BYTES: u64 = 256 * 1024;
/// Standard SQLite 3 database header prefix (first 16 bytes of every SQLite 3 database file).
const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// Bounded retries when an active plugin SQLite writer returns `SQLITE_BUSY` during snapshot.
const PLUGIN_SQLITE_BUSY_RETRIES: usize = 3;
const PLUGIN_SQLITE_BUSY_BACKOFF: Duration = Duration::from_millis(50);

/// Minimal typed projection of `daemon.json` used to decide whether a companion daemon's private
/// `data/` directory should be staged into unified backups. Defaults to `false` (fail-closed) so
/// upstream sync gateways whose local cache can be re-fetched never bloat backups.
#[derive(Deserialize)]
struct CompanionBackupPolicy {
    #[serde(default)]
    backup_data: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyFilter {
    All,
    Workspace,
    /// `plugins/instances`: descend into `<instance_id>/` directories only.
    PluginInstanceRoot,
    /// `plugins/instances/<id>`: allow only `instance.json`, `data/`, and `companion/`
    /// (excluding logs, runtime sockets, and any stray files).
    PluginInstance,
    /// `plugins/daemons`: descend into `<store>/` directories only.
    PluginDaemonStore,
    /// `plugins/daemons/<store>`: descend into `<plugin>/` directories only.
    PluginDaemonPlugin,
    /// `plugins/daemons/<store>/<plugin>` or `companion/`: always stage regular `daemon.json` and
    /// stage `data/` ONLY when that staged `daemon.json` explicitly declares `backup_data: true`.
    PluginDaemon,
    /// Regular manifest/metadata file (`installed.lock.json`, `stores.json`, `instance.json`):
    /// refuse directories and symlinks.
    PluginMetadataFile,
    /// Regular companion `daemon.json` file: staged atomically from one read so the staged bytes
    /// and the `backup_data` decision can never diverge (no TOCTOU).
    CompanionManifestFile,
    /// `data/` entry under an instance or opted-in companion directory: must itself be a directory.
    PluginDataRoot,
    /// Inside plugin/companion persistent `data/`: copy files/dirs/symlinks, snapshot SQLite DBs
    /// consistently via the online backup API (skipping paired WAL/SHM/journal sidecars), and skip
    /// live sockets/FIFOs.
    PluginData,
}

impl CopyFilter {
    fn requires_dir(self) -> bool {
        matches!(
            self,
            Self::PluginInstanceRoot
                | Self::PluginInstance
                | Self::PluginDaemonStore
                | Self::PluginDaemonPlugin
                | Self::PluginDaemon
                | Self::PluginDataRoot
        )
    }

    fn refuses_non_regular(self) -> bool {
        matches!(self, Self::PluginMetadataFile | Self::CompanionManifestFile)
    }

    fn child(self, name: &OsStr) -> Option<Self> {
        match self {
            Self::All | Self::Workspace | Self::PluginData => Some(self),
            Self::PluginDataRoot => Some(Self::PluginData),
            Self::PluginInstanceRoot => Some(Self::PluginInstance),
            Self::PluginInstance => match name.to_str() {
                Some("instance.json") => Some(Self::PluginMetadataFile),
                Some("data") => Some(Self::PluginDataRoot),
                Some("companion") => Some(Self::PluginDaemon),
                _ => None,
            },
            Self::PluginDaemonStore => Some(Self::PluginDaemonPlugin),
            Self::PluginDaemonPlugin => Some(Self::PluginDaemon),
            Self::PluginDaemon | Self::PluginMetadataFile | Self::CompanionManifestFile => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyOutcome {
    Skipped,
    Copied,
    SqliteSnapshot,
    CompanionManifest { backup_data: bool },
}

impl CopyOutcome {
    fn staged(self) -> bool {
        !matches!(self, Self::Skipped)
    }
}

#[derive(Default)]
pub(super) struct Staged {
    pub required: Vec<String>,
    pub files: u64,
    pub bytes: u64,
    pub skipped_caches: u64,
}

pub(super) fn stage(
    home: &Path,
    target: &Path,
    scope: FileScope,
    budget: Option<Duration>,
) -> Result<Staged> {
    let mut staged = Staged::default();
    if scope == FileScope::None {
        return Ok(staged);
    }
    let deadline = budget.map(|limit| Instant::now() + limit);
    let home = home.canonicalize()?;
    let mut excluded = vec![home.join("backups"), home.join("vault-keys")];
    if let Some(dir) = std::env::var_os("STEVE_VAULT_KEY_DIR") {
        excluded.push(PathBuf::from(dir));
    }
    let excluded: Vec<_> = excluded
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    let mut parts = STATE.to_vec();
    if fs::symlink_metadata(home.join(IDENTITY)).is_ok_and(|m| m.is_file()) {
        parts.extend(SIGNING);
    }
    if scope == FileScope::All {
        parts.extend(ASSETS);
    }
    for part in parts {
        let at = home.join(part);
        let source = match at.canonicalize() {
            Ok(path) => path,
            Err(e)
                if e.kind() == ErrorKind::NotFound
                    && !at.is_symlink()
                    && !part.starts_with("signing/") =>
            {
                continue;
            }
            Err(e) => return Err(e).context(Failure::Incomplete),
        };
        if part.starts_with("signing/") {
            // Only the installed identity and its known regular keychain file belong in the backup.
            ensure!(
                source == at && fs::symlink_metadata(&source)?.is_file(),
                Failure::Incomplete
            );
        } else if part.starts_with("plugins/") {
            ensure!(source == at, Failure::Incomplete);
        }
        let destination = target.join(part);
        directory(destination.parent().context("missing staging parent")?)?;
        let filter = match part {
            "workspaces" => CopyFilter::Workspace,
            "plugins/installed.lock.json" | "plugins/stores.json" => CopyFilter::PluginMetadataFile,
            "plugins/instances" => CopyFilter::PluginInstanceRoot,
            "plugins/daemons" => CopyFilter::PluginDaemonStore,
            _ => CopyFilter::All,
        };
        if copy(
            &source,
            &destination,
            &excluded,
            filter,
            deadline,
            &mut staged,
        )
        .context(Failure::Incomplete)?
        .staged()
        {
            staged.required.push(format!("/files/{part}"));
        }
    }
    Ok(staged)
}

fn directory(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn open_regular_source(source: &Path) -> io::Result<File> {
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)?;
    if !input.metadata()?.is_file() {
        return Err(io::Error::other("backup source changed type"));
    }
    Ok(input)
}

fn create_staged_output(dest: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
}

fn sqlite_sidecar_base(name: &OsStr) -> Option<OsString> {
    let text = name.to_str()?;
    for suffix in ["-wal", "-shm", "-journal"] {
        if let Some(base) = text.strip_suffix(suffix)
            && !base.is_empty()
        {
            return Some(OsString::from(base));
        }
    }
    None
}

fn remaining_budget(deadline: Option<Instant>) -> io::Result<Option<Duration>> {
    match deadline {
        None => Ok(None),
        Some(at) => at
            .checked_duration_since(Instant::now())
            .map(Some)
            .ok_or_else(|| io::Error::new(ErrorKind::TimedOut, "backup deadline exceeded")),
    }
}

fn snapshot_sqlite_file(
    source: &Path,
    dest: &Path,
    deadline: Option<Instant>,
    staged: &mut Staged,
) -> io::Result<()> {
    let dest_dir = dest
        .parent()
        .ok_or_else(|| io::Error::other("missing staging parent for SQLite snapshot"))?;
    // Isolate `offline::backup_file`'s `<name>.partial` temp file in a private scratch directory
    // so an unrelated `<name>.partial` sibling inside plugin `data/` never collides with it.
    let scratch = tempfile::Builder::new()
        .prefix(".steve-sqlite-snap-")
        .tempdir_in(dest_dir)?;
    let mut last_err: Option<BackupError> = None;
    for attempt in 0..=PLUGIN_SQLITE_BUSY_RETRIES {
        let opts = CopyOptions {
            deadline: remaining_budget(deadline)?,
            ..CopyOptions::default()
        };
        match storage::backup_file(
            source,
            scratch.path(),
            &opts,
            &|_| {},
            &CancelFlag::default(),
        ) {
            Ok(copied) => {
                fs::hard_link(&copied.path, dest)?;
                staged.files = staged.files.saturating_add(1);
                staged.bytes = staged.bytes.saturating_add(copied.bytes);
                return Ok(());
            }
            Err(err) if err.is_busy() && attempt < PLUGIN_SQLITE_BUSY_RETRIES => {
                last_err = Some(err);
                std::thread::sleep(PLUGIN_SQLITE_BUSY_BACKOFF);
            }
            Err(err) => {
                return Err(io::Error::other(format!(
                    "plugin SQLite snapshot failed: {err}"
                )));
            }
        }
    }
    Err(io::Error::other(format!(
        "plugin SQLite snapshot failed: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "database busy".into())
    )))
}

fn copy(
    source: &Path,
    dest: &Path,
    excluded: &[PathBuf],
    filter: CopyFilter,
    deadline: Option<Instant>,
    staged: &mut Staged,
) -> io::Result<CopyOutcome> {
    if excluded.iter().any(|root| source.starts_with(root)) {
        return Ok(CopyOutcome::Skipped);
    }
    let meta = fs::symlink_metadata(source)?;
    if meta.is_dir() {
        if filter.refuses_non_regular() {
            return Ok(CopyOutcome::Skipped);
        }
        if filter == CopyFilter::Workspace && steve_core::workspace::is_disposable_dir(source, None)
        {
            staged.skipped_caches = staged.skipped_caches.saturating_add(1);
            return Ok(CopyOutcome::Skipped);
        }
        directory(dest)?;
        let entries = fs::read_dir(source)?.collect::<io::Result<Vec<_>>>()?;
        if filter == CopyFilter::PluginDaemon {
            let mut daemon_entry = None;
            let mut data_entry = None;
            for entry in entries {
                match entry.file_name().to_str() {
                    Some("daemon.json") => daemon_entry = Some(entry),
                    Some("data") => data_entry = Some(entry),
                    _ => {}
                }
            }
            let backup_data = match daemon_entry {
                Some(entry) => match copy(
                    &entry.path(),
                    &dest.join(entry.file_name()),
                    excluded,
                    CopyFilter::CompanionManifestFile,
                    deadline,
                    staged,
                )? {
                    CopyOutcome::CompanionManifest { backup_data } => backup_data,
                    _ => false,
                },
                None => false,
            };
            if backup_data && let Some(entry) = data_entry {
                copy(
                    &entry.path(),
                    &dest.join(entry.file_name()),
                    excluded,
                    CopyFilter::PluginDataRoot,
                    deadline,
                    staged,
                )?;
            }
            return Ok(CopyOutcome::Copied);
        }
        if matches!(filter, CopyFilter::PluginDataRoot | CopyFilter::PluginData) {
            let mut primary = Vec::new();
            let mut sidecars = Vec::new();
            for entry in entries {
                if sqlite_sidecar_base(&entry.file_name()).is_some() {
                    sidecars.push(entry);
                } else {
                    primary.push(entry);
                }
            }
            let mut sqlite_dbs = HashSet::new();
            for entry in primary {
                let name = entry.file_name();
                let outcome = copy(
                    &entry.path(),
                    &dest.join(&name),
                    excluded,
                    CopyFilter::PluginData,
                    deadline,
                    staged,
                )?;
                if outcome == CopyOutcome::SqliteSnapshot {
                    sqlite_dbs.insert(name);
                }
            }
            for entry in sidecars {
                let name = entry.file_name();
                if sqlite_sidecar_base(&name).is_some_and(|base| sqlite_dbs.contains(&base)) {
                    continue;
                }
                copy(
                    &entry.path(),
                    &dest.join(name),
                    excluded,
                    CopyFilter::PluginData,
                    deadline,
                    staged,
                )?;
            }
            return Ok(CopyOutcome::Copied);
        }
        for entry in entries {
            let name = entry.file_name();
            let Some(next) = filter.child(&name) else {
                continue;
            };
            copy(
                &entry.path(),
                &dest.join(name),
                excluded,
                next,
                deadline,
                staged,
            )?;
        }
    } else if filter.requires_dir() {
        return Ok(CopyOutcome::Skipped);
    } else if meta.is_symlink() {
        if filter.refuses_non_regular() {
            return Ok(CopyOutcome::Skipped);
        }
        symlink(fs::read_link(source)?, dest)?;
    } else if meta.is_file() {
        let mut input = open_regular_source(source)?;
        if filter == CopyFilter::CompanionManifestFile {
            let mut buf = Vec::new();
            io::Read::by_ref(&mut input)
                .take(MAX_COMPANION_STATE_BYTES + 1)
                .read_to_end(&mut buf)?;
            let mut output = create_staged_output(dest)?;
            output.write_all(&buf)?;
            let rest = io::copy(&mut input, &mut output)?;
            output.set_permissions(meta.permissions())?;
            output.set_modified(meta.modified()?)?;
            let copied = (buf.len() as u64).saturating_add(rest);
            staged.files = staged.files.saturating_add(1);
            staged.bytes = staged.bytes.saturating_add(copied);
            // Decide `backup_data` from the exact bytes written to staging (zero TOCTOU,
            // fail-closed on oversize or malformed JSON).
            let backup_data = (buf.len() as u64 <= MAX_COMPANION_STATE_BYTES && rest == 0)
                && serde_json::from_slice::<CompanionBackupPolicy>(&buf)
                    .is_ok_and(|policy| policy.backup_data);
            return Ok(CopyOutcome::CompanionManifest { backup_data });
        }
        if filter == CopyFilter::PluginData {
            let mut head = [0u8; SQLITE_HEADER_MAGIC.len()];
            let mut head_len = 0;
            while head_len < head.len() {
                let n = input.read(&mut head[head_len..])?;
                if n == 0 {
                    break;
                }
                head_len += n;
            }
            if head_len == SQLITE_HEADER_MAGIC.len() && &head == SQLITE_HEADER_MAGIC {
                drop(input);
                snapshot_sqlite_file(source, dest, deadline, staged)?;
                return Ok(CopyOutcome::SqliteSnapshot);
            }
            let mut output = create_staged_output(dest)?;
            output.write_all(&head[..head_len])?;
            let rest = io::copy(&mut input, &mut output)?;
            output.set_permissions(meta.permissions())?;
            output.set_modified(meta.modified()?)?;
            let copied = (head_len as u64).saturating_add(rest);
            staged.files = staged.files.saturating_add(1);
            staged.bytes = staged.bytes.saturating_add(copied);
            return Ok(CopyOutcome::Copied);
        }
        let mut output = create_staged_output(dest)?;
        let copied = io::copy(&mut input, &mut output)?;
        output.set_permissions(meta.permissions())?;
        output.set_modified(meta.modified()?)?;
        staged.files = staged.files.saturating_add(1);
        staged.bytes = staged.bytes.saturating_add(copied);
    } else if filter == CopyFilter::PluginData {
        // Skip runtime Unix sockets / FIFOs created inside a plugin's live data directory.
        return Ok(CopyOutcome::Skipped);
    } else {
        return Err(io::Error::other("unsupported backup source"));
    }
    Ok(CopyOutcome::Copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn plugin_staging_includes_manifests_and_private_data_and_excludes_binaries_logs_sockets_and_gateway_data()
     {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let h = home.path();
        for dir in [
            "plugins/installed/local/demo/0.1.0",
            "plugins/instances/inst-stateful/data/nested",
            "plugins/instances/inst-stateful/companion/data",
            "plugins/instances/inst-gateway/data",
            "plugins/instances/inst-gateway/companion/data",
            "plugins/daemons/local/stateful/data",
            "plugins/daemons/local/gateway-default/data",
            "plugins/daemons/local/gateway-explicit-false/data",
            "plugins/daemons/local/corrupt-manifest/data",
            "plugins/daemons/local/missing-manifest/data",
            "plugins/daemons/local/symlink-manifest/data",
        ] {
            fs::create_dir_all(h.join(dir)).unwrap();
        }
        for (rel, body) in [
            (
                "plugins/installed.lock.json",
                r#"{"format":2,"plugins":[]}"#,
            ),
            ("plugins/stores.json", "[]"),
            ("plugins/installed/local/demo/installed.json", "{}"),
            ("plugins/installed/local/demo/0.1.0/demo-bin", "ELF-BINARY"),
            (
                "plugins/instances/inst-stateful/instance.json",
                r#"{"id":"inst-stateful"}"#,
            ),
            (
                "plugins/instances/inst-stateful/data/cursor.json",
                r#"{"offset":99}"#,
            ),
            (
                "plugins/instances/inst-stateful/data/nested/state.bin",
                "nested-state",
            ),
            ("plugins/instances/inst-stateful/plugin.log", "noisy log"),
            (
                "plugins/instances/inst-stateful/plugin.log.1",
                "rotated log",
            ),
            (
                "plugins/instances/inst-stateful/config.json",
                "forbidden-plaintext",
            ),
            ("plugins/instances/inst-stateful/token", "forbidden-token"),
            (
                "plugins/instances/inst-stateful/companion/daemon.json",
                r#"{"id":"c-stateful","backup_data":true}"#,
            ),
            (
                "plugins/instances/inst-stateful/companion/data/comp.state",
                "comp-data",
            ),
            (
                "plugins/instances/inst-stateful/companion/companion.log",
                "comp-log",
            ),
            (
                "plugins/instances/inst-gateway/instance.json",
                r#"{"id":"inst-gateway"}"#,
            ),
            (
                "plugins/instances/inst-gateway/data/cursor.json",
                r#"{"offset":7}"#,
            ),
            (
                "plugins/instances/inst-gateway/companion/daemon.json",
                r#"{"id":"c-gateway","backup_data":false}"#,
            ),
            (
                "plugins/instances/inst-gateway/companion/data/gw-cache.db",
                "ephemeral-gateway-cache",
            ),
            (
                "plugins/daemons/local/stateful/daemon.json",
                r#"{"id":"shared-stateful","backup_data":true}"#,
            ),
            (
                "plugins/daemons/local/stateful/data/shared.state",
                "shared-data",
            ),
            ("plugins/daemons/local/stateful/companion.log", "shared-log"),
            (
                "plugins/daemons/local/gateway-default/daemon.json",
                r#"{"id":"shared-gw-default"}"#,
            ),
            (
                "plugins/daemons/local/gateway-default/data/gw.cache",
                "refetchable-from-upstream",
            ),
            (
                "plugins/daemons/local/gateway-explicit-false/daemon.json",
                r#"{"id":"shared-gw-false","backup_data":false}"#,
            ),
            (
                "plugins/daemons/local/gateway-explicit-false/data/gw.cache",
                "refetchable-from-upstream",
            ),
            (
                "plugins/daemons/local/corrupt-manifest/daemon.json",
                "not-valid-json",
            ),
            (
                "plugins/daemons/local/corrupt-manifest/data/should-not-stage",
                "fail-closed",
            ),
            (
                "plugins/daemons/local/missing-manifest/data/should-not-stage",
                "fail-closed",
            ),
            (
                "plugins/daemons/local/symlink-manifest/data/should-not-stage",
                "fail-closed",
            ),
            (
                "symlink-daemon-target.json",
                r#"{"id":"symlinked","backup_data":true}"#,
            ),
        ] {
            fs::write(h.join(rel), body).unwrap();
        }
        symlink(
            h.join("symlink-daemon-target.json"),
            h.join("plugins/daemons/local/symlink-manifest/daemon.json"),
        )
        .unwrap();
        // Live Unix sockets in root, companion, and even inside data/ must not fail staging or be copied.
        let _s1 = UnixListener::bind(h.join("plugins/instances/inst-stateful/run.sock")).unwrap();
        let _s2 =
            UnixListener::bind(h.join("plugins/instances/inst-stateful/data/live.sock")).unwrap();
        let _s3 = UnixListener::bind(h.join("plugins/daemons/local/stateful/gw.sock")).unwrap();

        let none_dir = tempfile::tempdir_in("/tmp").unwrap();
        let none = stage(h, none_dir.path(), FileScope::None, None).unwrap();
        assert!(none.required.is_empty());

        let state_dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = stage(h, state_dir.path(), FileScope::State, None).unwrap();
        assert!(
            state_dir
                .path()
                .join("plugins/installed.lock.json")
                .is_file()
        );
        assert!(state_dir.path().join("plugins/stores.json").is_file());
        assert!(!state_dir.path().join("plugins/installed").exists());
        assert!(!state_dir.path().join("plugins/instances").exists());
        assert!(!state_dir.path().join("plugins/daemons").exists());
        assert!(
            state
                .required
                .contains(&"/files/plugins/installed.lock.json".to_owned())
        );
        assert!(
            state
                .required
                .contains(&"/files/plugins/stores.json".to_owned())
        );

        let all_dir = tempfile::tempdir_in("/tmp").unwrap();
        let all = stage(h, all_dir.path(), FileScope::All, None).unwrap();
        for included in [
            "plugins/installed.lock.json",
            "plugins/stores.json",
            "plugins/instances/inst-stateful/instance.json",
            "plugins/instances/inst-stateful/data/cursor.json",
            "plugins/instances/inst-stateful/data/nested/state.bin",
            "plugins/instances/inst-stateful/companion/daemon.json",
            "plugins/instances/inst-stateful/companion/data/comp.state",
            "plugins/instances/inst-gateway/instance.json",
            "plugins/instances/inst-gateway/data/cursor.json",
            "plugins/instances/inst-gateway/companion/daemon.json",
            "plugins/daemons/local/stateful/daemon.json",
            "plugins/daemons/local/stateful/data/shared.state",
            "plugins/daemons/local/gateway-default/daemon.json",
            "plugins/daemons/local/gateway-explicit-false/daemon.json",
            "plugins/daemons/local/corrupt-manifest/daemon.json",
        ] {
            assert!(
                all_dir.path().join(included).is_file(),
                "expected {included} to be staged"
            );
        }
        for excluded in [
            "plugins/installed",
            "plugins/instances/inst-stateful/plugin.log",
            "plugins/instances/inst-stateful/plugin.log.1",
            "plugins/instances/inst-stateful/config.json",
            "plugins/instances/inst-stateful/token",
            "plugins/instances/inst-stateful/run.sock",
            "plugins/instances/inst-stateful/data/live.sock",
            "plugins/instances/inst-stateful/companion/companion.log",
            "plugins/instances/inst-gateway/companion/data",
            "plugins/daemons/local/stateful/companion.log",
            "plugins/daemons/local/stateful/gw.sock",
            "plugins/daemons/local/gateway-default/data",
            "plugins/daemons/local/gateway-explicit-false/data",
            "plugins/daemons/local/corrupt-manifest/data",
            "plugins/daemons/local/missing-manifest/data",
            "plugins/daemons/local/symlink-manifest/daemon.json",
            "plugins/daemons/local/symlink-manifest/data",
        ] {
            assert!(
                !all_dir.path().join(excluded).exists(),
                "expected {excluded} to be excluded"
            );
        }
        assert!(
            all.required
                .contains(&"/files/plugins/instances".to_owned())
        );
        assert!(all.required.contains(&"/files/plugins/daemons".to_owned()));
    }

    #[test]
    fn plugin_manifest_paths_refuse_directories_in_state_and_full_backups() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let h = home.path();
        fs::create_dir_all(h.join("plugins/installed.lock.json")).unwrap();
        fs::create_dir_all(h.join("plugins/stores.json")).unwrap();
        fs::write(
            h.join("plugins/installed.lock.json/leaked.token"),
            "must-not-stage",
        )
        .unwrap();
        fs::write(
            h.join("plugins/stores.json/companion.log"),
            "must-not-stage",
        )
        .unwrap();

        for scope in [FileScope::State, FileScope::All] {
            let out = tempfile::tempdir_in("/tmp").unwrap();
            let staged = stage(h, out.path(), scope, None).unwrap();
            assert!(!out.path().join("plugins/installed.lock.json").exists());
            assert!(!out.path().join("plugins/stores.json").exists());
            assert!(
                !staged
                    .required
                    .contains(&"/files/plugins/installed.lock.json".to_owned())
            );
            assert!(
                !staged
                    .required
                    .contains(&"/files/plugins/stores.json".to_owned())
            );
        }
    }

    #[test]
    fn plugin_staging_snapshots_live_wal_sqlite_consistently_and_omits_wal_sidecars() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let h = home.path();
        let data_dir = h.join("plugins/instances/inst-db/data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(
            h.join("plugins/instances/inst-db/instance.json"),
            r#"{"id":"inst-db"}"#,
        )
        .unwrap();
        // Unrelated file ending with `-wal` without a SQLite sibling and an unrelated `.partial`
        // file must still be copied normally without colliding with SQLite snapshot staging.
        fs::write(data_dir.join("notes-wal"), "plain-text-note").unwrap();
        fs::write(data_dir.join("state.sqlite3.partial"), "unrelated-partial").unwrap();

        let db_path = data_dir.join("state.sqlite3");
        let live_store = steve_store::Store::open(&db_path, steve_store::NoPublisher).unwrap();
        live_store.ensure_workspace().unwrap();
        let mut settings = serde_json::Map::new();
        settings.insert(
            "plugin_cursor".into(),
            serde_json::Value::String("wal-commit-42".into()),
        );
        live_store
            .settings()
            .set("default", &settings, "owner")
            .unwrap();
        assert!(
            data_dir.join("state.sqlite3-wal").is_file(),
            "test expects live WAL sidecar while writer connection stays open"
        );

        let out = tempfile::tempdir_in("/tmp").unwrap();
        stage(h, out.path(), FileScope::All, None).unwrap();

        // Keep the live writer open until AFTER staging completes to prove online consistency.
        drop(live_store);

        let staged_data = out.path().join("plugins/instances/inst-db/data");
        let staged_db = staged_data.join("state.sqlite3");
        assert!(staged_db.is_file());
        assert!(
            !staged_data.join("state.sqlite3-wal").exists(),
            "WAL sidecar must be omitted once folded into consistent SQLite snapshot"
        );
        assert!(
            !staged_data.join("state.sqlite3-shm").exists(),
            "SHM sidecar must be omitted once folded into consistent SQLite snapshot"
        );
        assert_eq!(
            fs::read_to_string(staged_data.join("notes-wal")).unwrap(),
            "plain-text-note"
        );
        assert_eq!(
            fs::read_to_string(staged_data.join("state.sqlite3.partial")).unwrap(),
            "unrelated-partial"
        );

        let reopened = steve_store::Store::open(&staged_db, steve_store::NoPublisher).unwrap();
        assert_eq!(
            reopened
                .settings()
                .get::<String>("default", "plugin_cursor", String::new())
                .unwrap(),
            "wal-commit-42"
        );
    }
}
