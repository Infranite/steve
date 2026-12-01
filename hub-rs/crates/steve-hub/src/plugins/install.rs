//! Reading a library's index and installing an archive from it: fetched (with optional Bearer
//! auth for private libraries and ETag conditional requests), checked against the index's sha256
//! and optional byte size, and unpacked into a versioned directory of its own.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use sha2::{Digest, Sha256};

use super::index::{Location, MAX_INDEX_BYTES};

/// The largest archive the Hub downloads.
pub const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// What an archive may unpack to.
const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 10_000;
/// Maximum HTTP redirect hops followed when reading an index or downloading an archive.
const MAX_REDIRECTS: usize = 5;
/// Maximum stored ETag header length.
const MAX_ETAG_BYTES: usize = 200;

/// Result of reading a library index (supports conditional `If-None-Match` / `304`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchedIndex {
    NotModified,
    Body {
        bytes: Vec<u8>,
        etag: Option<String>,
    },
}

/// Parameters for downloading, verifying, and unpacking one version of a plugin.
pub struct InstallArgs<'a> {
    pub at: &'a Location,
    pub sha256: &'a str,
    pub expected_size: Option<u64>,
    pub bearer: Option<&'a str>,
    pub plugin_dir: &'a Path,
    pub version: &'a str,
    pub entry: &'a str,
    /// Additional executables inside the same archive (e.g. a bundled companion daemon entry).
    pub extra_executables: &'a [&'a str],
    pub executable: bool,
    pub check: fn(&Path) -> Result<()>,
}

pub fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("Steve-plugins/2")
        // Redirects are followed manually in `get_with_auth` so each hop is host-checked and
        // Bearer credentials are never forwarded across origins.
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(600))
        .build()
}

fn should_forward_auth(initial: &reqwest::Url, current: &reqwest::Url) -> bool {
    initial.scheme() == current.scheme()
        && initial.host_str() == current.host_str()
        && initial.port_or_known_default() == current.port_or_known_default()
}

fn is_loopback(url: &reqwest::Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
}

async fn get_with_auth(
    client: &reqwest::Client,
    url: &str,
    bearer: Option<&str>,
    if_none_match: Option<&str>,
    binary: bool,
) -> Result<reqwest::Response> {
    let initial = reqwest::Url::parse(url).context("invalid download URL")?;
    let mut current = initial.clone();
    for hop in 0..=MAX_REDIRECTS {
        if current.scheme() != "https" && !is_loopback(&current) {
            bail!("redirect left https://")
        }
        steve_modules::net::check_url(current.as_str()).map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut req = client.get(current.clone());
        if let Some(token) = bearer
            && should_forward_auth(&initial, &current)
        {
            req = req.bearer_auth(token);
        }
        if hop == 0
            && let Some(etag) = if_none_match
        {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if binary && current.host_str() == Some("api.github.com") {
            req = req.header(reqwest::header::ACCEPT, "application/octet-stream");
        }
        let r = req.send().await.context("not reachable")?;
        if r.status().is_redirection() {
            if hop == MAX_REDIRECTS {
                bail!("too many redirects from {}", host(current.as_str()))
            }
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("redirect without Location header")?;
            current = current.join(loc).context("invalid redirect target")?;
            continue;
        }
        if r.status() == reqwest::StatusCode::NOT_MODIFIED || r.status().is_success() {
            return Ok(r);
        }
        bail!(
            "{} answered {}",
            host(current.as_str()),
            r.status().as_u16()
        )
    }
    bail!("too many redirects from {}", host(url))
}

fn host(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "the server".into())
}

/// Reads the index file's bytes, supporting conditional ETag checks and Bearer auth for private
/// HTTPS/GitHub plugin libraries.
pub async fn read_index(
    client: &reqwest::Client,
    at: &Location,
    bearer: Option<&str>,
    etag: Option<&str>,
) -> Result<FetchedIndex> {
    match at {
        Location::File(p) => {
            let meta = std::fs::metadata(p)
                .with_context(|| format!("no {} there", super::index::INDEX_FILE))?;
            if meta.len() > MAX_INDEX_BYTES as u64 {
                bail!("the index is larger than 1 MiB")
            }
            Ok(FetchedIndex::Body {
                bytes: std::fs::read(p)?,
                etag: None,
            })
        }
        Location::Url(url) => {
            let resp = get_with_auth(client, url, bearer, etag, false).await?;
            if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
                return Ok(FetchedIndex::NotModified);
            }
            let next_etag = resp
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= MAX_ETAG_BYTES)
                .map(str::to_owned);
            let mut body = resp.bytes_stream();
            let mut out = Vec::new();
            while let Some(chunk) = body.next().await {
                out.extend_from_slice(&chunk.context("the index was cut short")?);
                if out.len() > MAX_INDEX_BYTES {
                    bail!("the index is larger than 1 MiB")
                }
            }
            Ok(FetchedIndex::Body {
                bytes: out,
                etag: next_etag,
            })
        }
    }
}

/// Fetches the archive to `to` and returns `(sha256_hex, byte_size)`.
async fn fetch(
    client: &reqwest::Client,
    at: &Location,
    bearer: Option<&str>,
    to: &Path,
) -> Result<(String, u64)> {
    use tokio::io::AsyncWriteExt;
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut file = tokio::fs::File::create(to).await?;
    match at {
        Location::File(p) => {
            let mut src = tokio::fs::File::open(p)
                .await
                .with_context(|| format!("no archive at {}", p.display()))?;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = tokio::io::AsyncReadExt::read(&mut src, &mut buf).await?;
                if n == 0 {
                    break;
                }
                size += n as u64;
                if size > MAX_ARCHIVE_BYTES {
                    bail!("the archive is larger than 256 MiB")
                }
                hash.update(&buf[..n]);
                file.write_all(&buf[..n]).await?;
            }
        }
        Location::Url(url) => {
            let mut body = get_with_auth(client, url, bearer, None, true)
                .await?
                .bytes_stream();
            while let Some(chunk) = body.next().await {
                let chunk = chunk.context("the download was cut short")?;
                size += chunk.len() as u64;
                if size > MAX_ARCHIVE_BYTES {
                    bail!("the archive is larger than 256 MiB")
                }
                hash.update(&chunk);
                file.write_all(&chunk).await?;
            }
        }
    }
    file.flush().await?;
    Ok((hex::encode(hash.finalize()), size))
}

/// Unpacks a `.tar.gz` into `dest` (which exists and is empty). Only directories and regular files
/// with paths inside `dest` are accepted: an archive with a link, a device or a path that leaves
/// is refused whole. A file is executable when the archive says so; nothing else of its mode,
/// owner or times is kept.
fn unpack(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut total = 0u64;
    for (n, entry) in tar.entries().context("not a .tar.gz archive")?.enumerate() {
        if n >= MAX_ENTRIES {
            bail!("the archive has more than {MAX_ENTRIES} entries")
        }
        let mut entry = entry.context("not a .tar.gz archive")?;
        let path = entry.path()?.into_owned();
        let mut rel = PathBuf::new();
        for c in path.components() {
            match c {
                Component::Normal(p) => rel.push(p),
                Component::CurDir => {}
                _ => bail!("the archive has a path that leaves it: {}", path.display()),
            }
        }
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(dest.join(&rel))?;
            continue;
        }
        if !kind.is_file() {
            bail!(
                "the archive has something other than files and directories: {}",
                path.display()
            )
        }
        if rel.as_os_str().is_empty() {
            continue;
        }
        total += entry.header().size()?;
        if total > MAX_UNPACKED_BYTES {
            bail!("the archive unpacks to more than 1 GiB")
        }
        let to = dest.join(&rel);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let executable = entry.header().mode().unwrap_or(0) & 0o111 != 0;
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&to)
            .with_context(|| format!("the archive has {} twice", path.display()))?;
        // the header's size is what was counted; never more than that from the stream
        let size = entry.header().size()?;
        std::io::copy(&mut (&mut entry).take(size), &mut out)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            out.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = executable;
    }
    Ok(())
}

/// Installs the archive as `<plugin_dir>/<version>`: downloaded beside it, checked against
/// `sha256` and optional `expected_size`, unpacked, and moved into place only when `entry` (and
/// any `extra_executables`, such as a bundled companion daemon binary) are regular files inside it.
pub async fn install(client: &reqwest::Client, args: InstallArgs<'_>) -> Result<PathBuf> {
    std::fs::create_dir_all(args.plugin_dir)?;
    let tmp = args
        .plugin_dir
        .join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp)?;
    let done = async {
        let archive = tmp.join("archive.tar.gz");
        let (got, size) = fetch(client, args.at, args.bearer, &archive).await?;
        if let Some(expected) = args.expected_size
            && size != expected
        {
            bail!("the archive size ({size}) does not match the index ({expected})")
        }
        if !got.eq_ignore_ascii_case(args.sha256) {
            bail!("the archive is not the one the index names (sha256 {got})")
        }
        let root = tmp.join("root");
        std::fs::create_dir_all(&root)?;
        let (a, r) = (archive.clone(), root.clone());
        tokio::task::spawn_blocking(move || unpack(&a, &r)).await??;
        for (rel, is_primary) in std::iter::once((args.entry, true))
            .chain(args.extra_executables.iter().map(|e| (*e, false)))
        {
            let file_path = root.join(rel);
            let meta = std::fs::symlink_metadata(&file_path)
                .with_context(|| format!("the archive has no {rel}"))?;
            if !meta.is_file() {
                bail!("{rel} in the archive is not a file")
            }
            if is_primary {
                (args.check)(&file_path)?;
            }
            #[cfg(unix)]
            if args.executable || !is_primary {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o755))?;
            }
        }
        let dest = args.plugin_dir.join(args.version);
        if dest.exists() {
            std::fs::remove_dir_all(&dest)?;
        }
        std::fs::rename(&root, &dest)?;
        Ok(dest)
    }
    .await;
    let _ = std::fs::remove_dir_all(&tmp);
    done
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A `.tar.gz` of `(path, mode, bytes)` files; returns its sha256.
    pub(crate) fn archive(to: &Path, files: &[(&str, u32, &[u8])]) -> String {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gz);
        for (path, mode, bytes) in files {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(*mode);
            h.set_cksum();
            tar.append_data(&mut h, path, *bytes).unwrap();
        }
        let bytes = tar.into_inner().unwrap().finish().unwrap();
        std::fs::write(to, &bytes).unwrap();
        hex::encode(Sha256::digest(&bytes))
    }

    #[test]
    fn auth_header_is_never_forwarded_across_origins() {
        let gh_api =
            reqwest::Url::parse("https://api.github.com/repos/org/priv/releases/assets/42")
                .unwrap();
        let gh_same =
            reqwest::Url::parse("https://api.github.com/repos/org/priv/releases/assets/99")
                .unwrap();
        let gh_cdn =
            reqwest::Url::parse("https://objects.githubusercontent.com/pre-signed/archive.tar.gz")
                .unwrap();
        let http_downgrade =
            reqwest::Url::parse("http://api.github.com/repos/org/priv/releases/assets/42").unwrap();
        assert!(should_forward_auth(&gh_api, &gh_same));
        assert!(!should_forward_auth(&gh_api, &gh_cdn));
        assert!(!should_forward_auth(&gh_api, &http_downgrade));
    }

    #[tokio::test]
    async fn an_archive_is_installed_only_when_it_is_the_one_named() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("p.tar.gz");
        let sha = archive(
            &src,
            &[
                ("bin/run", 0o755, b"#!/bin/sh\n"),
                ("bin/companion", 0o644, b"#!/bin/sh\n"),
                ("README", 0o644, b"hi"),
            ],
        );
        let actual_size = std::fs::metadata(&src).unwrap().len();
        let plugin_dir = dir.path().join("installed/p");
        let c = client().unwrap();
        let at = Location::File(src);

        let ok = |_: &Path| Ok(());
        let wrong = install(
            &c,
            InstallArgs {
                at: &at,
                sha256: &"0".repeat(64),
                expected_size: None,
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &[],
                executable: true,
                check: ok,
            },
        )
        .await;
        assert!(
            wrong
                .unwrap_err()
                .to_string()
                .contains("not the one the index names")
        );

        let wrong_size = install(
            &c,
            InstallArgs {
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size + 1),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &[],
                executable: true,
                check: ok,
            },
        )
        .await;
        assert!(wrong_size.unwrap_err().to_string().contains("archive size"));

        let missing = install(
            &c,
            InstallArgs {
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/other",
                extra_executables: &[],
                executable: true,
                check: ok,
            },
        )
        .await;
        assert!(missing.unwrap_err().to_string().contains("no bin/other"));

        let missing_companion = install(
            &c,
            InstallArgs {
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &["bin/missing-daemon"],
                executable: true,
                check: ok,
            },
        )
        .await;
        assert!(
            missing_companion
                .unwrap_err()
                .to_string()
                .contains("no bin/missing-daemon")
        );
        // nothing is left behind by refused installs
        assert_eq!(std::fs::read_dir(&plugin_dir).unwrap().count(), 0);

        let dest = install(
            &c,
            InstallArgs {
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &["bin/companion"],
                executable: true,
                check: ok,
            },
        )
        .await
        .unwrap();
        assert_eq!(dest, plugin_dir.join("1.0.0"));
        assert_eq!(std::fs::read(dest.join("README")).unwrap(), b"hi");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| {
                std::fs::metadata(dest.join(p))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777
            };
            assert_eq!(
                (mode("bin/run"), mode("bin/companion"), mode("README")),
                (0o755, 0o755, 0o644)
            );
        }
        // the same version again replaces it
        install(
            &c,
            InstallArgs {
                at: &at,
                sha256: &sha,
                expected_size: Some(actual_size),
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "1.0.0",
                entry: "bin/run",
                extra_executables: &["bin/companion"],
                executable: true,
                check: ok,
            },
        )
        .await
        .unwrap();
        // a file the plugin's kind refuses is not installed
        let refuse = |_: &Path| -> Result<()> { bail!("not a manifest") };
        let e = install(
            &c,
            InstallArgs {
                at: &at,
                sha256: &sha,
                expected_size: None,
                bearer: None,
                plugin_dir: &plugin_dir,
                version: "2.0.0",
                entry: "README",
                extra_executables: &[],
                executable: false,
                check: refuse,
            },
        )
        .await;
        assert!(e.unwrap_err().to_string().contains("not a manifest"));
        assert!(!plugin_dir.join("2.0.0").exists());
    }

    #[test]
    fn an_archive_with_a_link_or_a_path_outside_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        type Tar = tar::Builder<flate2::write::GzEncoder<Vec<u8>>>;
        let make = |f: &dyn Fn(&mut Tar)| {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::fast(),
            ));
            f(&mut tar);
            let p = dir.path().join(format!("{}.tar.gz", uuid::Uuid::new_v4()));
            std::fs::write(&p, tar.into_inner().unwrap().finish().unwrap()).unwrap();
            p
        };
        let link = make(&|tar| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            tar.append_link(&mut h, "bin/run", "/bin/sh").unwrap();
        });
        let outside = make(&|tar| {
            let mut h = tar::Header::new_gnu();
            let name = b"../escape";
            h.as_old_mut().name[..name.len()].copy_from_slice(name);
            h.set_size(1);
            h.set_mode(0o644);
            h.set_cksum();
            tar.append(&h, &b"x"[..]).unwrap();
        });
        for (archive, what) in [(link, "other than files"), (outside, "leaves it")] {
            let dest = dir.path().join(format!("out-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dest).unwrap();
            let e = unpack(&archive, &dest).unwrap_err().to_string();
            assert!(e.contains(what), "{e}");
        }
        assert!(!dir.path().join("escape").exists());
    }
}
