use super::*;
use std::{future::Future, sync::Mutex, time::Duration};
use steve_runtime::{
    Clock, SystemClock,
    due::{DueError, DueSource, due_loop},
    policy::{Backoff, Jitter},
};
use steve_store::retention::{ALL, DEFAULT_BUDGET, Kind, SliceReport};

const INTERVAL: Duration = Duration::from_secs(5 * 60);
const OPTIMIZE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const SLICES_PER_POLICY: usize = 4;

install! { install(reg, cx) [db, mut jobs] => [db, jobs] {
    let store = db.clone();
    let home = cx.cfg.home.clone();
    let diagnostic = cx.cfg.diagnostic();
    jobs.push(Job::supervised("storage.retention", move || {
        run(store.clone(), home.clone(), diagnostic)
    }));
}}

struct State {
    due: i64,
    optimize_due: i64,
    after: [Option<i64>; ALL.len()],
    done: [bool; ALL.len()],
    resources_done: bool,
}
struct Source<F, O, R> {
    execute: F,
    optimize: O,
    resources: R,
    state: Mutex<State>,
}
impl<F, O, R> Source<F, O, R> {
    fn new(first_due: i64, execute: F, optimize: O, resources: R) -> Self {
        Self {
            execute,
            optimize,
            resources,
            state: Mutex::new(State {
                due: first_due,
                optimize_due: first_due.saturating_add(OPTIMIZE_INTERVAL.as_millis() as i64),
                after: [None; ALL.len()],
                done: [false; ALL.len()],
                resources_done: false,
            }),
        }
    }
}
impl<F, O, R, Fut, Opt, Res> DueSource for Source<F, O, R>
where
    F: Fn(Kind, i64, Option<i64>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = steve_store::Result<SliceReport<i64>>> + Send,
    O: Fn() -> Opt + Send + Sync + 'static,
    Opt: Future<Output = steve_store::Result<()>> + Send,
    R: Fn(i64) -> Res + Send + Sync + 'static,
    Res: Future<Output = steve_store::Result<bool>> + Send,
{
    fn name(&self) -> &'static str {
        "storage.retention"
    }
    async fn next_due(&self) -> Result<Option<i64>, DueError> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(Some(state.due.min(state.optimize_due)))
    }
    async fn run_due(&self, now: i64) -> Result<(), DueError> {
        let optimize_due = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .optimize_due;
        let mut error = None;
        if optimize_due <= now {
            match (self.optimize)().await {
                Ok(()) => {
                    self.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .optimize_due = now.saturating_add(OPTIMIZE_INTERVAL.as_millis() as i64)
                }
                Err(e) => error = Some(DueError(e.to_string())),
            }
        }
        let due = self.state.lock().unwrap_or_else(|e| e.into_inner()).due;
        if due <= now {
            for (index, kind) in ALL.into_iter().enumerate() {
                for _ in 0..SLICES_PER_POLICY {
                    let after = {
                        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        if state.done[index] {
                            break;
                        }
                        state.after[index]
                    };
                    match (self.execute)(kind, now, after).await {
                        Ok(report) => {
                            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            state.after[index] = report.next;
                            if !report.more() {
                                state.done[index] = true;
                                break;
                            }
                        }
                        Err(e) => {
                            error = Some(DueError(e.to_string()));
                            break;
                        }
                    }
                }
            }
            // Filesystem resources share this Source and its retry/continuation cadence,
            // but run outside SQLite row policies and all database write grants.
            let resources_done = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .resources_done;
            if !resources_done {
                match (self.resources)(now).await {
                    Ok(more) => {
                        self.state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .resources_done = !more
                    }
                    Err(e) => {
                        // Retry resources next interval, without freezing completed row policies.
                        self.state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .resources_done = true;
                        error = Some(DueError(e.to_string()));
                    }
                }
            }
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.done.iter().all(|v| *v) && state.resources_done {
                state.due = now.saturating_add(INTERVAL.as_millis() as i64);
                state.done.fill(false);
                state.resources_done = false;
            } else {
                state.due = now;
            }
        }
        error.map_or(Ok(()), Err)
    }
}
fn source(
    db: steve_store::Store,
    home: std::path::PathBuf,
    no_resume: bool,
    first_due: i64,
) -> impl DueSource {
    let optimizer = db.clone();
    let backup_store = db.clone();
    Source::new(
        first_due,
        move |kind: Kind, now: i64, after: Option<i64>| {
            let db = db.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    db.retention_slice(kind, now, DEFAULT_BUDGET, after)
                })
                .await
                .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))?
            }
        },
        move || {
            let db = optimizer.clone();
            async move {
                tokio::task::spawn_blocking(move || db.optimize())
                    .await
                    .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))?
            }
        },
        move |now: i64| {
            let home = home.clone();
            let store = backup_store.clone();
            async move {
                // A Hub on a data copy still maintains its database rows, but is not the
                // installation that owns these backup files. Do not even inventory them.
                if no_resume {
                    return Ok(false);
                }
                tokio::task::spawn_blocking(move || {
                    // Hold a maintenance activity permit so retention does not start during an
                    // upgrade drain and an in-flight prune finishes before the Hub stops.
                    let Some(_permit) = store.try_activity("backup.retention") else {
                        return Ok(false);
                    };
                    // Repository maintenance reports failures through backup telemetry.
                    crate::backup::retain(&store, &home, now.max(0) as u64)
                        .map(|()| false)
                        .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))
                })
                .await
                .map_err(|e| steve_store::StoreError::Conflict(e.to_string()))?
            }
        },
    )
}
async fn run(db: steve_store::Store, home: std::path::PathBuf, no_resume: bool) {
    let clock = Arc::new(SystemClock);
    let source = Arc::new(source(db, home, no_resume, clock.now()));
    due_loop(
        source,
        clock,
        Arc::new(tokio::sync::Notify::new()),
        Backoff {
            base: Duration::from_secs(1),
            max: Duration::from_secs(60),
            factor: 2,
            jitter: Jitter::None,
            attempts: None,
            reset_after: None,
        },
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steve_runtime::FakeClock;

    async fn settle(clock: &FakeClock, at: i64) {
        for _ in 0..1000 {
            if clock.observed(at) {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("due_loop did not reach virtual sleep at {at}");
    }

    #[tokio::test]
    async fn retention_installs_when_no_resume_is_set() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().to_path_buf();
        let vars: crate::wire::Vars = Arc::new(move |key| match key {
            "HOME" | "STEVE_HOME" => Some(path.display().to_string()),
            "STEVE_NO_RESUME" => Some("1".into()),
            "STEVE_PORT" => Some("1".into()),
            "STEVE_VAULT_KEYSTORE" => Some("file".into()),
            _ => None,
        });
        let cfg = Arc::new(Config::from_vars(|key| vars(key)).unwrap());
        assert!(cfg.diagnostic());
        let db = steve_store::Store::open(
            home.path().join("steve.sqlite3"),
            steve_store::NoPublisher,
        )
        .unwrap();
        let mut registry = HubRegistry {
            db: Some(db),
            jobs: Some(vec![]),
            ..Default::default()
        };
        let bus = Bus::new(std::sync::Arc::new(steve_runtime::cache::Caches::new(Default::default())));
        let asm = crate::extension::Assembly::empty();
        install(
            &mut registry,
            &HubEnv {
                cfg: &cfg,
                bus: &bus,
                vars: &vars,
                asm: &asm,
            },
        )
        .unwrap();
        assert_eq!(
            registry.jobs.unwrap().len(),
            1,
            "the real installer registers retention in NO_RESUME mode"
        );
    }

    #[tokio::test]
    async fn diagnostic_retention_does_not_open_the_backup_repository() {
        let home = tempfile::tempdir().unwrap();
        let path = crate::backup::root(home.path());
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "foreign file").unwrap();
        let db = steve_store::Store::open(
            home.path().join("fixture.sqlite3"),
            steve_store::NoPublisher,
        )
        .unwrap();
        source(db.clone(), home.path().into(), true, 0)
            .run_due(0).await.unwrap();
        assert!(source(db, home.path().into(), false, 0).run_due(0).await.is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "foreign file");
    }

    #[tokio::test]
    async fn retention_resource_failure_never_blocks_the_next_row_sweep() {
        let rows = Arc::new(AtomicUsize::new(0));
        let row_calls = rows.clone();
        let source = Source::new(
            0,
            move |_: Kind, _: i64, _: Option<i64>| {
                row_calls.fetch_add(1, Ordering::SeqCst);
                async {
                    Ok(SliceReport {
                        affected: 0,
                        inspected: 0,
                        elapsed_ms: 0,
                        overruns: 0,
                        failures: 0,
                        next: None,
                    })
                }
            },
            || async { Ok(()) },
            |_: i64| async {
                Err(steve_store::StoreError::Conflict(
                    "filesystem unavailable".into(),
                ))
            },
        );
        for sweep in 0..3 {
            let now = sweep * INTERVAL.as_millis() as i64;
            assert!(source.run_due(now).await.is_err());
            assert_eq!(
                rows.load(Ordering::SeqCst),
                (sweep as usize + 1) * ALL.len()
            );
            assert_eq!(
                source.next_due().await.unwrap(),
                Some(now + INTERVAL.as_millis() as i64)
            );
        }
    }

    #[tokio::test]
    async fn retention_continues_cursors_and_optimizes_hourly_on_virtual_time() {
        let clock = Arc::new(FakeClock::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let optimized = Arc::new(AtomicUsize::new(0));
        let resources = Arc::new(AtomicUsize::new(0));
        let resource_calls = resources.clone();
        let observed = calls.clone();
        let count_opt = optimized.clone();
        let source = Arc::new(Source::new(
            100,
            move |kind: Kind, _: i64, after: Option<i64>| {
                let count = observed.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Ok(SliceReport {
                        affected: 0,
                        inspected: 1,
                        elapsed_ms: 0,
                        overruns: 0,
                        failures: 0,
                        next: if kind == Kind::Tools && after.unwrap_or(0) < 5 {
                            Some(after.unwrap_or(0) + 1)
                        } else {
                            None
                        },
                    })
                }
            },
            move || {
                count_opt.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            move |_: i64| {
                let n = resource_calls.fetch_add(1, Ordering::SeqCst);
                async move { Ok(n == 0) }
            },
        ));
        assert_eq!(source.name(), "storage.retention");
        let task = tokio::spawn(due_loop(
            source.clone(),
            clock.clone(),
            Arc::new(tokio::sync::Notify::new()),
            Backoff {
                base: Duration::from_secs(1),
                max: Duration::from_secs(1),
                factor: 1,
                jitter: Jitter::None,
                attempts: None,
                reset_after: None,
            },
        ));
        settle(&clock, 0).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        clock.advance_to(100);
        settle(&clock, 100).await;
        let sweep = ALL.len() + 5;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            sweep,
            "four-slice quota continues in a second round"
        );
        assert_eq!(optimized.load(Ordering::SeqCst), 0);
        assert_eq!(
            resources.load(Ordering::SeqCst),
            2,
            "resource continuation uses the same Source"
        );
        assert_eq!(
            source.next_due().await.unwrap(),
            Some(100 + INTERVAL.as_millis() as i64)
        );
        let hour = 100 + OPTIMIZE_INTERVAL.as_millis() as i64;
        clock.advance_to(hour);
        settle(&clock, hour).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2 * sweep);
        assert_eq!(optimized.load(Ordering::SeqCst), 1);
        assert_eq!(resources.load(Ordering::SeqCst), 3);
        clock.advance_to(hour + INTERVAL.as_millis() as i64);
        settle(&clock, hour + INTERVAL.as_millis() as i64).await;
        assert_eq!(
            optimized.load(Ordering::SeqCst),
            1,
            "ordinary retention sweep does not run optimize again"
        );
        task.abort();
        let _ = task.await;
    }

    #[tokio::test]
    async fn backup_retention_defers_during_maintenance_and_holds_drain_permit() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("steve.sqlite3");
        let store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();

        // While retention holds its activity permit, upgrade drain cannot seal maintenance.
        let permit = store
            .try_activity("backup.retention")
            .expect("retention acquires permit before maintenance");
        store.maintenance_set(true).unwrap();
        assert!(
            !store.maintenance_seal(),
            "upgrade drain must wait while backup.retention holds a permit"
        );
        drop(permit);
        assert!(store.maintenance_seal());

        // Running the retention due source while maintenance is active must defer without
        // touching the backup repository (even when a broken non-directory blocks `backups`).
        std::fs::write(home.path().join("backups"), b"not-a-dir").unwrap();
        let src = source(store.clone(), home.path().to_path_buf(), false, 0);
        src.run_due(100)
            .await
            .expect("retention sweep defers cleanly during maintenance");
    }
}
