//! One snapshot per local day at or after 03:30, with a retry after unsuccessful attempts.
use crate::backup::{self, Purpose};
use anyhow::Result;
use jiff::{Timestamp, tz::TimeZone};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};
use steve_runtime::{
    Clock, SystemClock,
    due::{DueError, DueSource, due_loop},
    policy::{Backoff, Jitter},
};
use tokio::sync::Notify;

const FIRST: Duration = Duration::from_secs(300);
const TICK: Duration = Duration::from_secs(600);
const RETRY: Duration = Duration::from_secs(3600);
const LOOP_RETRY_BASE: Duration = Duration::from_secs(60);

fn attempt(home: &Path, db: &Path, store: &steve_store::Store) -> Result<()> {
    // Hold a maintenance activity permit across the daily backup so an upgrade drain waits for
    // an in-flight daily backup instead of stopping the Hub mid-snapshot, and no new daily backup
    // starts while maintenance is active.
    let Some(_permit) = store.try_activity("backup.daily") else {
        tracing::info!("daily backup deferred while maintenance is active");
        return Ok(());
    };
    if !backup::daily_settings(store)?.enabled {
        return Ok(());
    }
    let zone = TimeZone::system();
    let now = Timestamp::now().to_zoned(zone.clone());
    if i32::from(now.hour()) * 60 + i32::from(now.minute()) < 3 * 60 + 30 {
        return Ok(());
    }
    let inventory = backup::inventory(home);
    if let Some(error) = inventory.error {
        anyhow::bail!("backup inventory: {error}");
    }
    if let Some(last) = inventory.last
        && Timestamp::from_millisecond(last.at as i64)?
            .to_zoned(zone)
            .date()
            == now.date()
    {
        return Ok(());
    }
    let receipt = backup::create(home, db, Purpose::Daily)?;
    tracing::info!(snapshot = %receipt.snapshot_id, "daily backup completed");
    Ok(())
}

struct DailyBackupSource {
    home: PathBuf,
    db: PathBuf,
    store: steve_store::Store,
    next_at: AtomicI64,
}

impl DueSource for DailyBackupSource {
    fn name(&self) -> &'static str {
        "backup.daily"
    }

    async fn next_due(&self) -> Result<Option<i64>, DueError> {
        Ok(Some(self.next_at.load(Ordering::Relaxed)))
    }

    async fn run_due(&self, now: i64) -> Result<(), DueError> {
        let (home, db, store) = (self.home.clone(), self.db.clone(), self.store.clone());
        let result = tokio::task::spawn_blocking(move || attempt(&home, &db, &store)).await;
        let wait_ms = match result {
            Ok(Ok(())) => TICK.as_millis() as i64,
            other => {
                tracing::warn!(result = ?other, "daily backup will retry");
                RETRY.as_millis() as i64
            }
        };
        self.next_at
            .store(now.saturating_add(wait_ms), Ordering::Relaxed);
        Ok(())
    }
}

/// The background loop as a supervised [`steve_runtime::Task`] driven by [`due_loop`]: checks
/// whether the day's snapshot is due and backs off for an hour on failure.
pub fn task(
    home: PathBuf,
    db: PathBuf,
    store: steve_store::Store,
    on: bool,
) -> steve_runtime::Task {
    if !on {
        return steve_runtime::spawn("backup.daily", async {
            tracing::info!("daily backup turned off (STEVE_BACKUP=off)");
        });
    }
    let clock = Arc::new(SystemClock);
    let first_at = clock.now().saturating_add(FIRST.as_millis() as i64);
    let source = Arc::new(DailyBackupSource {
        home,
        db,
        store,
        next_at: AtomicI64::new(first_at),
    });
    let backoff = Backoff {
        base: LOOP_RETRY_BASE,
        max: RETRY,
        factor: 2,
        jitter: Jitter::Equal,
        attempts: None,
        reset_after: None,
    };
    steve_runtime::spawn(
        "backup.daily",
        due_loop(source, clock, Arc::new(Notify::new()), backoff),
    )
}

/// The background loop (a Hub job): looks every ten minutes whether the day's snapshot is due.
pub async fn run(home: PathBuf, db: PathBuf, store: steve_store::Store, on: bool) {
    task(home, db, store, on).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daily_backup_defers_during_maintenance_and_holds_drain_permit_while_running() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("steve.sqlite3");
        let store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();

        // While a daily backup holds its activity permit, upgrade drain cannot seal maintenance.
        let permit = store
            .try_activity("backup.daily")
            .expect("daily backup acquires activity permit before maintenance");
        store.maintenance_set(true).unwrap();
        assert!(
            !store.maintenance_seal(),
            "upgrade drain must wait while backup.daily holds an activity permit"
        );
        assert_eq!(store.activities().get("backup.daily"), Some(&1));

        // While maintenance is active, a new daily backup attempt defers cleanly without touching
        // the backup repository.
        attempt(home.path(), &db, &store).unwrap();
        assert!(
            !home.path().join("backups").exists(),
            "deferred daily backup must not initialize or touch the backup repository"
        );

        // Dropping the in-flight permit unblocks upgrade drain sealing.
        drop(permit);
        assert!(
            store.maintenance_seal(),
            "upgrade drain must seal once backup.daily finishes"
        );
    }
}
