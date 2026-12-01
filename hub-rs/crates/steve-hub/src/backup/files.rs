use super::{FileScope, engine::Failure};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{self, ErrorKind},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
};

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
    /// `plugins/daemons/<store>/<plugin>` or `companion/`: allow only `daemon.json` and `data/`.
    PluginDaemon,
    /// Regular metadata file (`instance.json` or `daemon.json`): ignore directories and symlinks.
    PluginMetadataFile,
    /// `data/` entry under an instance or companion directory: must itself be a directory.
    PluginDataRoot,
    /// Inside plugin/companion persistent `data/`: copy files/dirs/symlinks and skip live sockets.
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

    fn child(self, name: &std::ffi::OsStr) -> Option<Self> {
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
            Self::PluginDaemon => match name.to_str() {
                Some("daemon.json") => Some(Self::PluginMetadataFile),
                Some("data") => Some(Self::PluginDataRoot),
                _ => None,
            },
            Self::PluginMetadataFile => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Staged {
    pub required: Vec<String>,
    pub files: u64,
    pub bytes: u64,
    pub skipped_caches: u64,
}

pub(super) fn stage(home: &Path, target: &Path, scope: FileScope) -> Result<Staged> {
    let mut staged = Staged::default();
    if scope == FileScope::None {
        return Ok(staged);
    }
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
            "plugins/instances" => CopyFilter::PluginInstanceRoot,
            "plugins/daemons" => CopyFilter::PluginDaemonStore,
            _ => CopyFilter::All,
        };
        if copy(&source, &destination, &excluded, filter, &mut staged)
            .context(Failure::Incomplete)?
        {
            staged.required.push(format!("/files/{part}"));
        }
    }
    Ok(staged)
}

fn directory(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn copy(
    source: &Path,
    dest: &Path,
    excluded: &[PathBuf],
    filter: CopyFilter,
    staged: &mut Staged,
) -> io::Result<bool> {
    if excluded.iter().any(|root| source.starts_with(root)) {
        return Ok(false);
    }
    let meta = fs::symlink_metadata(source)?;
    if meta.is_dir() {
        if filter == CopyFilter::PluginMetadataFile {
            return Ok(false);
        }
        if filter == CopyFilter::Workspace && steve_core::workspace::is_disposable_dir(source, None)
        {
            staged.skipped_caches = staged.skipped_caches.saturating_add(1);
            return Ok(false);
        }
        directory(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(next) = filter.child(&name) else {
                continue;
            };
            copy(&entry.path(), &dest.join(name), excluded, next, staged)?;
        }
    } else if filter.requires_dir() {
        return Ok(false);
    } else if meta.is_symlink() {
        if filter == CopyFilter::PluginMetadataFile {
            return Ok(false);
        }
        symlink(fs::read_link(source)?, dest)?;
    } else if meta.is_file() {
        let mut input = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(source)?;
        if !input.metadata()?.is_file() {
            return Err(io::Error::other("backup source changed type"));
        }
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dest)?;
        let copied = io::copy(&mut input, &mut output)?;
        output.set_permissions(meta.permissions())?;
        output.set_modified(meta.modified()?)?;
        staged.files = staged.files.saturating_add(1);
        staged.bytes = staged.bytes.saturating_add(copied);
    } else if filter == CopyFilter::PluginData {
        // Skip runtime Unix sockets / FIFOs created inside a plugin's live data directory.
        return Ok(false);
    } else {
        return Err(io::Error::other("unsupported backup source"));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn plugin_staging_includes_manifests_and_private_data_and_excludes_binaries_logs_and_sockets() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let h = home.path();
        for dir in [
            "plugins/installed/local/demo/0.1.0",
            "plugins/instances/inst-1/data/nested",
            "plugins/instances/inst-1/companion/data",
            "plugins/daemons/local/demo/data",
        ] {
            fs::create_dir_all(h.join(dir)).unwrap();
        }
        for (rel, body) in [
            (
                "plugins/installed.lock.json",
                r#"{"format":1,"plugins":[]}"#,
            ),
            ("plugins/stores.json", "[]"),
            ("plugins/installed/local/demo/installed.json", "{}"),
            ("plugins/installed/local/demo/0.1.0/demo-bin", "ELF-BINARY"),
            (
                "plugins/instances/inst-1/instance.json",
                r#"{"id":"inst-1"}"#,
            ),
            (
                "plugins/instances/inst-1/data/cursor.json",
                r#"{"offset":99}"#,
            ),
            (
                "plugins/instances/inst-1/data/nested/state.db",
                "nested-state",
            ),
            ("plugins/instances/inst-1/plugin.log", "noisy log"),
            ("plugins/instances/inst-1/plugin.log.1", "rotated log"),
            (
                "plugins/instances/inst-1/config.json",
                "forbidden-plaintext",
            ),
            ("plugins/instances/inst-1/token", "forbidden-token"),
            (
                "plugins/instances/inst-1/companion/daemon.json",
                r#"{"id":"c1"}"#,
            ),
            (
                "plugins/instances/inst-1/companion/data/comp.state",
                "comp-data",
            ),
            (
                "plugins/instances/inst-1/companion/companion.log",
                "comp-log",
            ),
            (
                "plugins/daemons/local/demo/daemon.json",
                r#"{"id":"shared"}"#,
            ),
            (
                "plugins/daemons/local/demo/data/shared.state",
                "shared-data",
            ),
            ("plugins/daemons/local/demo/companion.log", "shared-log"),
        ] {
            fs::write(h.join(rel), body).unwrap();
        }
        // Live Unix sockets in root, companion, and even inside data/ must not fail staging or be copied.
        let _s1 = UnixListener::bind(h.join("plugins/instances/inst-1/run.sock")).unwrap();
        let _s2 = UnixListener::bind(h.join("plugins/instances/inst-1/data/live.sock")).unwrap();
        let _s3 = UnixListener::bind(h.join("plugins/daemons/local/demo/gw.sock")).unwrap();

        let none_dir = tempfile::tempdir_in("/tmp").unwrap();
        let none = stage(h, none_dir.path(), FileScope::None).unwrap();
        assert!(none.required.is_empty());

        let state_dir = tempfile::tempdir_in("/tmp").unwrap();
        let state = stage(h, state_dir.path(), FileScope::State).unwrap();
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
        let all = stage(h, all_dir.path(), FileScope::All).unwrap();
        for included in [
            "plugins/installed.lock.json",
            "plugins/stores.json",
            "plugins/instances/inst-1/instance.json",
            "plugins/instances/inst-1/data/cursor.json",
            "plugins/instances/inst-1/data/nested/state.db",
            "plugins/instances/inst-1/companion/daemon.json",
            "plugins/instances/inst-1/companion/data/comp.state",
            "plugins/daemons/local/demo/daemon.json",
            "plugins/daemons/local/demo/data/shared.state",
        ] {
            assert!(
                all_dir.path().join(included).is_file(),
                "expected {included} to be staged"
            );
        }
        for excluded in [
            "plugins/installed",
            "plugins/instances/inst-1/plugin.log",
            "plugins/instances/inst-1/plugin.log.1",
            "plugins/instances/inst-1/config.json",
            "plugins/instances/inst-1/token",
            "plugins/instances/inst-1/run.sock",
            "plugins/instances/inst-1/data/live.sock",
            "plugins/instances/inst-1/companion/companion.log",
            "plugins/daemons/local/demo/companion.log",
            "plugins/daemons/local/demo/gw.sock",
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
}
