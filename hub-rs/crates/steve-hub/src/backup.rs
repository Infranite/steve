//! Installation backup policy shared by management, the daily job, and destructive operations.
mod engine;
mod files;
mod repository;

use crate::metrics::backup::{
    self as telemetry, Event, Failure as Code, Observation, Operation, Phase,
};
use anyhow::{Context, Result, ensure};
pub(crate) use engine::private as private_directory;
use engine::{Failure, private_tempdir};
use repository::{Repository, Snapshot};
use serde::Serialize;
use std::{
    ffi::CString,
    fs::{self, DirBuilder, File},
    io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use steve_store::backup::{self as storage, CancelFlag, CopyOptions};
pub use steve_store::backup_policy::DailySettings;
pub use steve_types::backup::{
    BackupPurpose as Purpose, BackupReceipt, SnapshotId, VerifiedDatabase,
};

const DATABASE_ENTRY: &str = "/data/steve.sqlite3";
const CHECKSUM_ENTRY: &str = "/data/steve.sqlite3.sha256";
/// Wall-clock budget for pre-upgrade backups (`Purpose::PreUpgrade`), taken *before* switching
/// binaries or mutating the database; if it expires, the upgrade aborts safely with the old
/// version untouched.
pub(crate) const UPGRADE_BUDGET: Duration = Duration::from_secs(120);
/// Bounded wait for an in-flight backup (for example daily backup or retention) to release the
/// repository lock before a pre-upgrade backup or rollback restore fails with
/// `backup_repository_locked`. Exceeds observed daily backup durations (~2 min) while remaining
/// strictly bounded so a wedged external holder never hangs an upgrade.
/// `UPGRADE_BUDGET + PRE_UPGRADE_LOCK_WAIT_TIMEOUT` (300s) matches
/// `steve_install::release::PRE_UPGRADE_BACKUP_TIMEOUT`.
pub(crate) const PRE_UPGRADE_LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(180);
/// Wall-clock budget for full backups, retention, and database restores (3600s, matching
/// `steve_install::release::DATABASE_RESTORE_TIMEOUT`).
pub(crate) const BACKUP_BUDGET: Duration = Duration::from_secs(3600);
/// Wall-clock budget for restoring the pre-upgrade database snapshot during upgrade rollback or
/// supervisor crash recovery. Runs *after* the candidate may already have mutated the database, so
/// it MUST NOT share the 120s pre-upgrade budget: a premature timeout would strand the site with a
/// half-migrated DB and broken `current` symlink. Matches `BACKUP_BUDGET` / `DATABASE_RESTORE_TIMEOUT`
/// (3600s, well above `steve_install::migration::TOTAL_TIMEOUT` = 15min).
pub(crate) const ROLLBACK_RESTORE_BUDGET: Duration = BACKUP_BUDGET;
/// Wall-clock budget for lightweight read-only backup status queries (`restic snapshots`).
const STATUS_BUDGET: Duration = Duration::from_secs(15);
const DAY_MS: u64 = 86_400_000;
// Allow space for both the staged SQLite copy and a full write into restic.
const DATABASE_SPACE_COPIES: u64 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileScope {
    All,
    State,
    None,
}

fn scope(purpose: Purpose) -> FileScope {
    match purpose {
        Purpose::Daily | Purpose::PreDestructive | Purpose::Manual => FileScope::All,
        Purpose::PreUpgrade => FileScope::State,
        Purpose::Diagnostic => FileScope::None,
    }
}

fn limits(purpose: Purpose, daily_days: u64) -> Option<(u64, usize)> {
    match purpose {
        Purpose::Daily => Some((daily_days, DailySettings::MAX_KEEP_DAYS as usize + 1)),
        Purpose::PreUpgrade => Some((90, 8)),
        Purpose::PreDestructive => Some((30, 8)),
        Purpose::Diagnostic => Some((7, 4)),
        Purpose::Manual => None,
    }
}

pub fn root(home: &Path) -> PathBuf {
    home.join("backups/restic")
}

pub fn create(home: &Path, db: &Path, purpose: Purpose) -> Result<BackupReceipt> {
    let lock_wait = if purpose == Purpose::PreUpgrade {
        PRE_UPGRADE_LOCK_WAIT_TIMEOUT
    } else {
        Duration::ZERO
    };
    create_with_lock_wait(home, db, purpose, lock_wait)
}

/// Retry `op` while restic reports `Failure::Locked` (exit 11) until `lock_wait_deadline`,
/// updating `waited` and emitting a `Phase::LockWait` observation once if waiting occurred.
fn retry_on_locked<T>(
    home: &Path,
    purpose: Option<Purpose>,
    lock_wait_deadline: Instant,
    op_name: &'static str,
    mut op: impl FnMut() -> Result<T>,
) -> Result<T> {
    let wait_started = Instant::now();
    let mut waited = false;
    loop {
        match op() {
            Ok(value) => {
                if waited {
                    telemetry::emit(
                        home,
                        Event::Phase {
                            phase: Phase::LockWait,
                            purpose,
                            elapsed: wait_started.elapsed(),
                        },
                    );
                }
                return Ok(value);
            }
            Err(error) if matches!(error.downcast_ref::<Failure>(), Some(Failure::Locked)) => {
                let remaining = lock_wait_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    if waited {
                        telemetry::emit(
                            home,
                            Event::Phase {
                                phase: Phase::LockWait,
                                purpose,
                                elapsed: wait_started.elapsed(),
                            },
                        );
                    }
                    return Err(error);
                }
                waited = true;
                tracing::info!(
                    op = op_name,
                    purpose = purpose.map(Purpose::code),
                    remaining_ms = remaining.as_millis() as u64,
                    "backup repository locked; retrying within bounded wait"
                );
                std::thread::sleep(engine::LOCK_POLL_INTERVAL.min(remaining));
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn create_with_lock_wait(
    home: &Path,
    db: &Path,
    purpose: Purpose,
    lock_wait: Duration,
) -> Result<BackupReceipt> {
    let _telemetry = telemetry::scope(home);
    let start = Instant::now();
    let budget = if purpose == Purpose::PreUpgrade {
        UPGRADE_BUDGET.saturating_add(lock_wait)
    } else {
        BACKUP_BUDGET
    };
    let overall_deadline = start + budget;
    let lock_wait_deadline = (start + lock_wait).min(overall_deadline);
    let result = (|| {
        let open_started = Instant::now();
        let opened = Repository::open(home, overall_deadline, true, lock_wait);
        let open_elapsed = open_started.elapsed();
        if open_elapsed >= engine::LOCK_POLL_INTERVAL
            || (!lock_wait.is_zero()
                && matches!(
                    opened
                        .as_ref()
                        .err()
                        .and_then(|e| e.downcast_ref::<Failure>()),
                    Some(Failure::Locked)
                ))
        {
            telemetry::emit(
                home,
                Event::Phase {
                    phase: Phase::LockWait,
                    purpose: Some(purpose),
                    elapsed: open_elapsed,
                },
            );
        }
        let repo = opened?.context("backup repository missing")?;
        // Finish any interrupted publication before taking this request's fresh snapshot.
        retry_on_locked(
            home,
            Some(purpose),
            lock_wait_deadline,
            "recover_publication",
            || repo.recover_publication(),
        )?;
        let stage = repo.work().join("snapshot");
        DirBuilder::new().mode(0o700).create(&stage)?;
        let stage = Scratch(stage);
        let data = stage.0.join("data");
        let snapshot_started = Instant::now();
        let copied = (|| -> Result<_> {
            let copied = storage::backup_file(
                db,
                &data,
                &CopyOptions {
                    deadline: Some(repo.remaining()?),
                    ..CopyOptions::default()
                },
                &|_| {},
                &CancelFlag::default(),
            )?;
            let staged_db = stage.0.join(&DATABASE_ENTRY[1..]);
            if copied.path != staged_db {
                fs::rename(&copied.path, &staged_db)?;
            }
            fs::write(stage.0.join(&CHECKSUM_ENTRY[1..]), copied.sha256.as_bytes())?;
            Ok(copied)
        })();
        telemetry::emit(
            home,
            Event::Phase {
                phase: Phase::SqliteSnapshot,
                purpose: Some(purpose),
                elapsed: snapshot_started.elapsed(),
            },
        );
        let copied = copied?;
        let mut required = vec![DATABASE_ENTRY.into(), CHECKSUM_ENTRY.into()];
        let stage_started = Instant::now();
        let stage_deadline = repo.remaining()?;
        let staged = files::stage(
            home,
            &stage.0.join("files"),
            scope(purpose),
            Some(stage_deadline),
        );
        telemetry::emit(
            home,
            Event::Phase {
                phase: Phase::FileStage,
                purpose: Some(purpose),
                elapsed: stage_started.elapsed(),
            },
        );
        let staged = staged?;
        telemetry::emit(
            home,
            Event::Staged {
                purpose,
                files: staged.files,
                bytes: staged.bytes,
                skipped_caches: staged.skipped_caches,
            },
        );
        required.extend(staged.required);
        let database = VerifiedDatabase {
            sha256: copied.sha256,
            bytes: copied.bytes,
        };
        // Retry only the repository backup command on external restic lock contention (exit 11) so
        // the staged SQLite snapshot and files are reused rather than copied repeatedly.
        let (snapshot, written_bytes) = retry_on_locked(
            home,
            Some(purpose),
            lock_wait_deadline,
            "repo_backup",
            || repo.backup(&stage.0, purpose, &required, &database),
        )?;
        observe_capacity(&repo.path());
        Ok(BackupReceipt {
            snapshot_id: snapshot.id.clone(),
            purpose,
            created_ms: snapshot.created_ms(),
            database,
            written_bytes,
        })
    })();
    let written = result.as_ref().ok().map(|receipt| receipt.written_bytes);
    record(
        home,
        Operation::Backup,
        Some(purpose),
        start,
        &result,
        written,
    );
    if result.is_err() {
        observe_capacity(&root(home));
    }
    result
}

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn valid_snapshot(repo: &Repository, id: &SnapshotId) -> Result<Purpose> {
    repo.snapshots()?
        .into_iter()
        .find(|s| &s.id == id)
        .and_then(|s| s.purpose())
        .context("backup_snapshot_not_found")
}

fn restore_verified(
    home: &Path,
    repo: &Repository,
    id: &SnapshotId,
    purpose: Purpose,
    target: &Path,
    db_only: bool,
) -> Result<(PathBuf, u64)> {
    let bytes = repo.restore(id, purpose, target, db_only)?;
    let verify_started = Instant::now();
    let verified = (|| -> Result<PathBuf> {
        let db = target.join(&DATABASE_ENTRY[1..]);
        let checksum = target.join(&CHECKSUM_ENTRY[1..]);
        ensure!(
            fs::symlink_metadata(target.join("data"))?.is_dir()
                && fs::symlink_metadata(&db)?.is_file()
                && fs::symlink_metadata(&checksum).is_ok_and(|m| m.is_file() && m.len() == 64),
            "backup_required_file_missing"
        );
        storage::verify_file(&db, &fs::read_to_string(checksum)?)?;
        Ok(db)
    })();
    telemetry::emit(
        home,
        Event::Phase {
            phase: Phase::SqliteVerify,
            purpose: Some(purpose),
            elapsed: verify_started.elapsed(),
        },
    );
    Ok((verified?, bytes))
}

/// Restore every backed-up file into a newly allocated private directory within `parent`.
pub fn restore_to(home: &Path, id: &SnapshotId, parent: &Path) -> Result<PathBuf> {
    restore_operation(home, id, BACKUP_BUDGET, Duration::ZERO, |repo, purpose| {
        let parent = parent.canonicalize()?;
        let path = repo.path();
        ensure!(
            !parent.starts_with(path.parent().context("missing backup directory")?),
            "restore destination overlaps the backup directory"
        );
        let stage = private_tempdir(&parent, "steve-restore-")?;
        let (_, bytes) = restore_verified(home, repo, id, purpose, stage.path(), false)?;
        Ok((stage.keep(), bytes))
    })
}

/// Restore the database with the installation instance lock held by the offline caller. Keep the failed probe
/// next to the database, then publish the verified replacement with one same-filesystem rename.
pub fn restore_database(home: &Path, db: &Path, id: &SnapshotId) -> Result<()> {
    restore_database_within(home, db, id, BACKUP_BUDGET)
}

/// Same as [`restore_database`] with an explicit wall-clock budget (callers rolling back an
/// upgrade pass [`ROLLBACK_RESTORE_BUDGET`] so large databases are never stranded mid-recovery).
pub(crate) fn restore_database_within(
    home: &Path,
    db: &Path,
    id: &SnapshotId,
    budget: Duration,
) -> Result<()> {
    let lock_wait = PRE_UPGRADE_LOCK_WAIT_TIMEOUT.min(budget);
    restore_operation(home, id, budget, lock_wait, |repo, purpose| {
        let parent = db.parent().context("missing database parent")?;
        let stage = private_tempdir(parent, ".steve-restore-")?;
        let (verified, bytes) = restore_verified(home, repo, id, purpose, stage.path(), true)?;
        File::open(&verified)?.sync_all()?;
        if db.try_exists()? {
            let mut wal_path = db.as_os_str().to_os_string();
            wal_path.push("-wal");
            if Path::new(&wal_path).try_exists()? {
                storage::close_wal(db)?;
            }
            let failed = private_tempdir(parent, "steve-before-restore-")?;
            let previous = failed.path().join("steve.sqlite3");
            fs::copy(db, &previous)?;
            fs::set_permissions(&previous, fs::Permissions::from_mode(0o600))?;
            File::open(previous)?.sync_all()?;
            File::open(failed.path())?.sync_all()?;
            let _ = failed.keep();
            File::open(parent)?.sync_all()?;
        }
        fs::rename(verified, db)?;
        File::open(parent)?.sync_all()?;
        Ok(((), bytes))
    })
}

fn restore_operation<T>(
    home: &Path,
    id: &SnapshotId,
    budget: Duration,
    lock_wait: Duration,
    restore: impl Fn(&Repository, Purpose) -> Result<(T, u64)>,
) -> Result<T> {
    let _telemetry = telemetry::scope(home);
    let start = Instant::now();
    let overall_deadline = start + budget;
    let lock_wait_deadline = (start + lock_wait).min(overall_deadline);
    let mut purpose = None;
    let result = (|| {
        let open_started = Instant::now();
        let opened = Repository::open(home, overall_deadline, false, lock_wait);
        let open_elapsed = open_started.elapsed();
        if open_elapsed >= engine::LOCK_POLL_INTERVAL
            || (!lock_wait.is_zero()
                && matches!(
                    opened
                        .as_ref()
                        .err()
                        .and_then(|e| e.downcast_ref::<Failure>()),
                    Some(Failure::Locked)
                ))
        {
            telemetry::emit(
                home,
                Event::Phase {
                    phase: Phase::LockWait,
                    purpose: None,
                    elapsed: open_elapsed,
                },
            );
        }
        let repo = opened?.context("backup_repository_missing")?;
        let found = retry_on_locked(home, None, lock_wait_deadline, "valid_snapshot", || {
            valid_snapshot(&repo, id)
        })?;
        purpose = Some(found);
        retry_on_locked(
            home,
            Some(found),
            lock_wait_deadline,
            "repo_restore",
            || restore(&repo, found),
        )
    })();
    let written = result.as_ref().ok().map(|(_, bytes)| *bytes);
    record(home, Operation::Restore, purpose, start, &result, written);
    result.map(|(value, _)| value)
}

/// Retain a snapshot if it is the latest of its automatic purpose, or within both limits.
fn expired(snapshots: &[Snapshot], now: u64, daily_days: u64, purpose: Purpose) -> Vec<SnapshotId> {
    let Some((days, copies)) = limits(purpose, daily_days) else {
        return Vec::new();
    };
    let mut own: Vec<_> = snapshots
        .iter()
        .filter(|s| s.purpose() == Some(purpose))
        .collect();
    own.sort_unstable_by(|a, b| {
        (b.created_ms(), b.id.as_str()).cmp(&(a.created_ms(), a.id.as_str()))
    });
    own.into_iter()
        .enumerate()
        .skip(1)
        .filter(|(index, snap)| {
            *index >= copies || now.saturating_sub(snap.created_ms()) > days * DAY_MS
        })
        .map(|(_, snap)| snap.id.clone())
        .collect()
}

pub fn retain(store: &steve_store::Store, home: &Path, now: u64) -> Result<()> {
    let _telemetry = telemetry::scope(home);
    let start = Instant::now();
    let result = (|| {
        let Some(repo) = Repository::open(home, start + BACKUP_BUDGET, false, Duration::ZERO)?
        else {
            return Ok(());
        };
        repo.recover_publication()?;
        let daily = daily_settings(store)?.keep_days;
        let snapshots = repo.snapshots()?;
        let by_purpose =
            Purpose::ALL.map(|purpose| (purpose, expired(&snapshots, now, daily, purpose)));
        let pending: Vec<_> = snapshots
            .into_iter()
            .filter(Snapshot::pending)
            .map(|s| s.id)
            .collect();
        if !pending.is_empty() || by_purpose.iter().any(|(_, ids)| !ids.is_empty()) {
            // Persist intent before forget so a kill between forget and prune still reclaims space.
            repo.require_prune()?;
            for (purpose, ids) in by_purpose {
                if !ids.is_empty() {
                    let start = Instant::now();
                    let count = ids.len() as u64;
                    let result = repo.forget(Some(purpose), &ids);
                    record(
                        home,
                        Operation::Cleanup,
                        Some(purpose),
                        start,
                        &result,
                        None,
                    );
                    result?;
                    telemetry::emit(
                        home,
                        Event::Deleted {
                            purpose: Some(purpose),
                            count,
                        },
                    );
                }
            }
            if !pending.is_empty() {
                let count = pending.len() as u64;
                repo.forget(None, &pending)?;
                telemetry::emit(
                    home,
                    Event::Deleted {
                        purpose: None,
                        count,
                    },
                );
            }
        }
        let before = capacity(&repo.path()).ok().map(|c| c.bytes);
        let pruned = repo.prune_if_needed()?;
        let after = observe_capacity(&repo.path()).map(|c| c.bytes);
        if pruned && let (Some(before), Some(after)) = (before, after) {
            telemetry::emit(
                home,
                Event::Reclaimed {
                    bytes: before.saturating_sub(after),
                },
            );
        }
        Ok(())
    })();
    record(home, Operation::Cleanup, None, start, &result, None);
    result
}

fn record<T>(
    home: &Path,
    operation: Operation,
    purpose: Option<Purpose>,
    start: Instant,
    result: &Result<T>,
    bytes: Option<u64>,
) {
    telemetry::report(
        home,
        Observation {
            operation,
            purpose,
            elapsed: start.elapsed(),
            bytes,
            failure: result.as_ref().err().map(error_code),
        },
    );
}

pub(super) fn error_code(error: &anyhow::Error) -> Code {
    match error.downcast_ref::<Failure>() {
        Some(Failure::Locked) => Code::Locked,
        Some(Failure::Incomplete) => Code::SourceIncomplete,
        Some(Failure::Deadline) => Code::Deadline,
        None if matches!(
            error.downcast_ref(),
            Some(storage::BackupError::DeadlineExceeded)
        ) =>
        {
            Code::Deadline
        }
        _ => Code::Failed,
    }
}

#[derive(Debug, Serialize)]
pub struct Capacity {
    pub bytes: u64,
    pub available_bytes: u64,
}

fn capacity(path: &Path) -> Result<Capacity> {
    fn bytes(path: &Path) -> io::Result<u64> {
        let mut total = 0u64;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(bytes(&entry.path())?);
            }
        }
        Ok(total)
    }
    Ok(Capacity {
        bytes: bytes(path)?,
        available_bytes: available_space(path)?,
    })
}

fn available_space(path: &Path) -> io::Result<u64> {
    let name = CString::new(path.as_os_str().as_encoded_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: valid NUL-terminated path and a buffer written on success.
    let stat = unsafe {
        if libc::statvfs(name.as_ptr(), stat.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        stat.assume_init()
    };
    Ok(u64::from(stat.f_bavail).saturating_mul(u64::from(stat.f_frsize)))
}

pub(crate) fn observe_capacity(path: &Path) -> Option<Capacity> {
    let capacity = capacity(path).ok()?;
    metrics::gauge!("steve_backup_repository_bytes").set(capacity.bytes as f64);
    Some(capacity)
}

fn estimated_database_space(db: &Path) -> io::Result<u64> {
    let mut wal = db.as_os_str().to_os_string();
    wal.push("-wal");
    let bytes = fs::metadata(db)?.len();
    let wal_bytes = match fs::metadata(wal) {
        Ok(meta) => meta.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    Ok(bytes
        .saturating_add(wal_bytes)
        .saturating_mul(DATABASE_SPACE_COPIES))
}

pub(crate) fn observe_destination(home: &Path, db: &Path) {
    // Before the repository exists, use the nearest existing parent on its destination volume.
    let available = [root(home).as_path(), home.join("backups").as_path(), home]
        .into_iter()
        .map(available_space)
        .find(|result| !matches!(result, Err(error) if error.kind() == io::ErrorKind::NotFound))
        .and_then(Result::ok);
    metrics::gauge!("steve_backup_destination_available_bytes")
        .set(available.map_or(f64::NAN, |bytes| bytes as f64));
    metrics::gauge!("steve_backup_destination_required_bytes")
        .set(estimated_database_space(db).map_or(f64::NAN, |bytes| bytes as f64));
}

#[derive(Debug, Serialize)]
pub struct Latest {
    pub snapshot_id: SnapshotId,
    pub at: u64,
}

#[derive(Debug, Serialize)]
pub struct Inventory {
    pub last: Option<Latest>,
    pub repository: Option<Capacity>,
    pub error: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct SnapshotInfo {
    pub snapshot_id: SnapshotId,
    pub purpose: Purpose,
    pub created_ms: u64,
}

pub fn list(home: &Path) -> Result<Vec<SnapshotInfo>> {
    let _telemetry = telemetry::scope(home);
    let Some(repo) = Repository::open(home, Instant::now() + STATUS_BUDGET, false, Duration::ZERO)?
    else {
        return Ok(Vec::new());
    };
    let mut list = repo
        .snapshots()?
        .into_iter()
        .filter_map(|snapshot| {
            Some(SnapshotInfo {
                purpose: snapshot.purpose()?,
                created_ms: snapshot.created_ms(),
                snapshot_id: snapshot.id,
            })
        })
        .collect::<Vec<_>>();
    list.sort_unstable_by_key(|snapshot| std::cmp::Reverse(snapshot.created_ms));
    Ok(list)
}

pub fn inventory(home: &Path) -> Inventory {
    let mut inventory = Inventory {
        last: None,
        repository: None,
        error: None,
    };
    let result = (|| {
        let Some(repo) =
            Repository::open(home, Instant::now() + STATUS_BUDGET, false, Duration::ZERO)?
        else {
            return Ok(());
        };
        let snapshots = repo.snapshots()?;
        inventory.last = snapshots
            .into_iter()
            .filter(|s| s.purpose() == Some(Purpose::Daily))
            .max_by_key(Snapshot::created_ms)
            .map(|s| Latest {
                at: s.created_ms(),
                snapshot_id: s.id,
            });
        inventory.repository = observe_capacity(&repo.path());
        Ok(())
    })();
    if let Err(e) = result {
        inventory.error = Some(error_code(&e).code());
    }
    inventory
}

pub fn daily_settings(store: &steve_store::Store) -> steve_store::Result<DailySettings> {
    store.read(|r| steve_store::backup_policy::daily(r))
}

pub fn save_daily_settings(
    store: &steve_store::Store,
    settings: DailySettings,
    author: &str,
) -> steve_store::Result<()> {
    store.write(|w| steve_store::backup_policy::set_daily(w, settings, author))
}

/// The channel cleanup adapter owns installation paths; it opens an independent snapshot,
/// so a backup never takes the Store's writer mutex.
pub struct ChannelBackup {
    home: PathBuf,
    database: PathBuf,
}
impl ChannelBackup {
    pub fn new(home: PathBuf, database: PathBuf) -> Self {
        Self { home, database }
    }
}
impl steve_channels::PreDestructiveBackup for ChannelBackup {
    fn backup(&self) -> steve_channels::ChannelResult<SnapshotId> {
        create(&self.home, &self.database, Purpose::PreDestructive)
            .map(|receipt| receipt.snapshot_id)
            .map_err(|error| steve_modules::ApiError::Internal(format!("backup_failed: {error}")))
    }
}

#[cfg(test)]
pub(crate) fn stage_all_for_test(home: &Path, target: &Path) -> Result<Vec<String>> {
    Ok(files::stage(home, target, FileScope::All, None)?.required)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_space_estimate_includes_uncheckpointed_wal_bytes() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let db = home.path().join("fixture.sqlite3");
        fs::write(&db, [0; 4096]).unwrap();
        assert_eq!(estimated_database_space(&db).unwrap(), 8192);
        fs::write(db.with_extension("sqlite3-wal"), [0; 1024]).unwrap();
        assert_eq!(estimated_database_space(&db).unwrap(), 10240);
    }

    #[test]
    fn retention_reclaims_expired_daily_payload_and_keeps_manual_and_latest() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = home.path();
        let db = path.join("fixture.db");
        let store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();
        steve_store::testkit::hub::backup::seed_retention_payload(&store).unwrap();
        let expired = create(path, &db, Purpose::Daily).unwrap();
        steve_store::testkit::hub::backup::clear_retention_payload(&store).unwrap();
        let newest = create(path, &db, Purpose::Daily).unwrap();
        let manual = create(path, &db, Purpose::Manual).unwrap();
        let before = capacity(&root(path)).unwrap().bytes;
        retain(&store, path, u64::MAX).unwrap();
        let ids: Vec<_> = list(path)
            .unwrap()
            .into_iter()
            .map(|s| s.snapshot_id)
            .collect();
        assert!(!ids.contains(&expired.snapshot_id));
        assert!(ids.contains(&newest.snapshot_id));
        assert!(ids.contains(&manual.snapshot_id));
        assert!(before.saturating_sub(capacity(&root(path)).unwrap().bytes) > 1_000_000);
        let stage = tempfile::tempdir_in("/tmp").unwrap();
        for id in ids {
            assert!(restore_to(path, &id, stage.path()).is_ok());
        }
    }

    #[test]
    fn pre_upgrade_backup_waits_for_held_repository_lock_and_succeeds() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = home.path();
        let db = path.join("fixture.db");
        let _store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();

        // Hold the repository flock (as an in-flight daily backup does) and release it shortly
        // after the pre-upgrade backup starts waiting.
        let backups_dir = path.join("backups");
        fs::create_dir_all(&backups_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&backups_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let lock_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(backups_dir.join(".restic.lock"))
            .unwrap();
        lock_file.lock().unwrap();

        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(350));
            drop(lock_file);
        });

        let started = Instant::now();
        let receipt =
            create_with_lock_wait(path, &db, Purpose::PreUpgrade, Duration::from_secs(5)).unwrap();
        holder.join().unwrap();

        assert_eq!(receipt.purpose, Purpose::PreUpgrade);
        assert!(receipt.database.bytes > 0);
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "pre-upgrade backup must wait while the lock is held"
        );
    }

    #[test]
    fn pre_upgrade_backup_respects_bounded_lock_wait_timeout() {
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let path = home.path();
        let db = path.join("fixture.db");
        let _store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();

        let backups_dir = path.join("backups");
        fs::create_dir_all(&backups_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&backups_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let lock_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(backups_dir.join(".restic.lock"))
            .unwrap();
        lock_file.lock().unwrap();

        let started = Instant::now();
        let err = create_with_lock_wait(path, &db, Purpose::PreUpgrade, Duration::from_millis(350))
            .unwrap_err();
        let elapsed = started.elapsed();
        drop(lock_file);

        assert!(
            matches!(err.downcast_ref::<Failure>(), Some(Failure::Locked)),
            "expected Failure::Locked, got: {err:#}"
        );
        assert!(
            elapsed >= Duration::from_millis(300) && elapsed < Duration::from_secs(3),
            "lock wait must be bounded: elapsed={elapsed:?}"
        );
    }
}
