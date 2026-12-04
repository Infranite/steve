//! A durable admission gate shared by workers using the same Store.
//! Permits span external work, never SQLite transactions. Closing the gate stops new work;
//! sealing it with zero permits also stops authenticated continuations at the ready boundary.
use crate::{Result, Store};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Busy timeout (ms) when clearing a persisted maintenance flag directly in SQLite during
/// offline upgrade abandonment recovery.
const CLEAR_PERSISTED_BUSY_TIMEOUT_MS: i64 = 5_000;

/// Clear a persisted `upgrade.maintenance` flag directly in an offline installation's SQLite
/// database when an upgrade is abandoned before committing and the Hub cannot be reached over HTTP.
///
/// Callers must hold `updates/instance.lock` so no live Hub process has a divergent in-memory
/// maintenance gate. Returns `Ok(true)` if the persisted flag was `"true"` and was atomically
/// reset to `"false"`, or `Ok(false)` if the database does not exist, has no `settings` table, or
/// was already off. Permission or I/O errors are returned as `Err` rather than masked. Never
/// creates a database, runs migrations, or alters `schema_version` / `schema_compat`.
pub fn clear_persisted(db_path: &Path) -> Result<bool> {
    if !crate::db::path_exists(db_path)? {
        return Ok(false);
    }
    let c = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.pragma_update(None, "busy_timeout", CLEAR_PERSISTED_BUSY_TIMEOUT_MS)?;
    let has_settings: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='settings')",
        [],
        |r| r.get(0),
    )?;
    if !has_settings {
        return Ok(false);
    }
    let changed = c.execute(
        "UPDATE settings SET value='false', updated=? WHERE workspace_id='__system__' AND key='upgrade.maintenance' AND value='true'",
        rusqlite::params![crate::now()],
    )?;
    Ok(changed > 0)
}

/// Structured metadata identifying an activity holding a maintenance permit.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct ActivityDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<&'static str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

/// Point-in-time snapshot of an active maintenance permit for drain diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ActivitySnapshot {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    pub started_at: u64,
    pub age_ms: u64,
}

struct Entry {
    kind: String,
    detail: ActivityDetail,
    started_at: u64,
    started: std::time::Instant,
}

#[derive(Default)]
struct State {
    active: bool,
    /// Once ready is published, even an old running-session token cannot admit more work.
    sealed: bool,
    running: BTreeMap<String, usize>,
    next_id: u64,
    entries: BTreeMap<u64, Entry>,
}
#[derive(Default)]
pub(crate) struct Gate {
    state: Mutex<State>,
    wake: tokio::sync::Notify,
}
pub struct Permit {
    gate: Arc<Gate>,
    kind: String,
    id: u64,
}
impl Drop for Permit {
    fn drop(&mut self) {
        let mut s = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
        s.entries.remove(&self.id);
        if let Some(n) = s.running.get_mut(&self.kind) {
            *n -= 1;
            if *n == 0 {
                s.running.remove(&self.kind);
            }
        }
    }
}

fn insert_entry(g: &mut State, kind: &str, detail: ActivityDetail) -> u64 {
    let id = loop {
        let candidate = g.next_id;
        g.next_id = g.next_id.wrapping_add(1);
        if !g.entries.contains_key(&candidate) {
            break candidate;
        }
    };
    let started_at = crate::now().max(0) as u64;
    let started = std::time::Instant::now();
    *g.running.entry(kind.into()).or_default() += 1;
    g.entries.insert(
        id,
        Entry {
            kind: kind.into(),
            detail,
            started_at,
            started,
        },
    );
    id
}
impl Gate {
    pub(crate) fn load(c: &rusqlite::Connection) -> Result<Self> {
        let active = c.query_row("SELECT value FROM settings WHERE workspace_id='__system__' AND key='upgrade.maintenance'", [], |r| r.get::<_,String>(0)).optional()?.is_some_and(|s| s == "true");
        Ok(Self {
            state: Mutex::new(State {
                active,
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}
impl Store {
    pub fn maintenance(&self) -> bool {
        self.inner
            .maintenance
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
    }
    /// Epoch-millisecond timestamp recorded when `upgrade.maintenance` was last set to `"true"`,
    /// or `None` when persisted maintenance is not active.
    pub fn maintenance_updated_at(&self) -> Result<Option<u64>> {
        self.read_conn(|c| {
            let row: Option<(String, i64)> = c
                .query_row(
                    "SELECT value, updated FROM settings WHERE workspace_id='__system__' AND key='upgrade.maintenance'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            Ok(row.and_then(|(val, updated)| {
                (val == "true" && updated >= 0).then_some(updated as u64)
            }))
        })
    }
    pub fn maintenance_set(&self, on: bool) -> Result<()> {
        // Lock order: `store.writer` (`write_locked`) always precedes `maintenance.state` so
        // callers reading `maintenance()` or dropping a `Permit` inside a write transaction (for
        // example `NodeRuntime::write` during `observe_attempt_start` / `plan_state_in`) cannot
        // form an AB-BA deadlock with `maintenance_set`. `maintenance.state` is a strict leaf lock
        // across this module; holding `write_locked` across the in-memory update keeps the SQLite
        // row and in-memory flag serialized across concurrent callers.
        self.write_locked(|c| {
            c.execute(
                "INSERT INTO settings(workspace_id,key,value,updated) VALUES('__system__','upgrade.maintenance',?,?) ON CONFLICT(workspace_id,key) DO UPDATE SET value=excluded.value,updated=excluded.updated",
                rusqlite::params![if on { "true" } else { "false" }, crate::now()],
            )?;
            let mut g = self
                .inner
                .maintenance
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // Retrying POST is idempotent: only DELETE may reopen a sealed drain.
            if !on || !g.active {
                g.sealed = false;
            }
            g.active = on;
            Ok(())
        })?;
        self.inner.maintenance.wake.notify_waiters();
        if !on {
            self.inner.outbox_wake.notify_one();
        }
        Ok(())
    }
    /// Atomically close even continuation admission at the final ready boundary. The caller
    /// must first confirm its adapters are gone. Empty counters and sealing share the same lock
    /// with both normal and continuation admission, so no late token can race ready=true.
    pub fn maintenance_seal(&self) -> bool {
        let mut g = self
            .inner
            .maintenance
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !g.active || !g.running.is_empty() {
            return false;
        }
        g.sealed = true;
        true
    }
    pub fn try_activity(&self, kind: &str) -> Option<Permit> {
        self.try_activity_with(kind, ActivityDetail::default())
    }
    pub fn try_activity_with(&self, kind: &str, detail: ActivityDetail) -> Option<Permit> {
        let mut g = self
            .inner
            .maintenance
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if g.sealed
            || (g.active
                && !ADMITTED_STORE
                    .try_with(|id| *id == Arc::as_ptr(&self.inner) as usize)
                    .unwrap_or(false))
        {
            return None;
        }
        let id = insert_entry(&mut g, kind, detail);
        Some(Permit {
            gate: self.inner.maintenance.clone(),
            kind: kind.into(),
            id,
        })
    }
    pub async fn activity(&self, kind: &str) -> Permit {
        loop {
            let wake = self.inner.maintenance.wake.notified();
            if let Some(p) = self.try_activity(kind) {
                return p;
            }
            wake.await;
        }
    }
    pub fn activities(&self) -> BTreeMap<String, usize> {
        self.inner
            .maintenance
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .running
            .clone()
    }
    /// Atomically snapshot active counts alongside oldest-first per-permit metadata.
    pub fn activities_snapshot(&self) -> (BTreeMap<String, usize>, Vec<ActivitySnapshot>) {
        let (running, mut items) = {
            let g = self
                .inner
                .maintenance
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            let items: Vec<(std::time::Instant, u64, ActivitySnapshot)> = g
                .entries
                .iter()
                .map(|(id, entry)| {
                    let age_ms = now.saturating_duration_since(entry.started).as_millis() as u64;
                    (
                        entry.started,
                        *id,
                        ActivitySnapshot {
                            kind: entry.kind.clone(),
                            method: entry.detail.method.map(str::to_owned),
                            route: entry.detail.route.clone(),
                            started_at: entry.started_at,
                            age_ms,
                        },
                    )
                })
                .collect();
            (g.running.clone(), items)
        };
        items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let details = items.into_iter().map(|(_, _, snap)| snap).collect();
        (running, details)
    }
}

// Scope is entered only by a worker which already owns an admission permit. Its nested
// operations may finish while maintenance is on; unrelated tasks never inherit the scope.
tokio::task_local! { static ADMITTED_STORE: usize; }
impl Store {
    /// Synchronous counterpart of [`Self::admitted`], for workers which already own a permit
    /// and may block on nested async work. Unrelated spawned tasks do not inherit this scope.
    pub fn admitted_sync<T>(&self, work: impl FnOnce() -> T) -> T {
        ADMITTED_STORE.sync_scope(Arc::as_ptr(&self.inner) as usize, work)
    }

    pub async fn admitted<F: std::future::Future>(&self, future: F) -> F::Output {
        ADMITTED_STORE
            .scope(Arc::as_ptr(&self.inner) as usize, future)
            .await
    }
    /// A separately authenticated RPC belonging to an already-running session.
    /// Callers must verify that session; this is not a general bypass for new work.
    pub fn continuing_activity(
        &self,
        kind: &str,
        still_running: impl FnOnce() -> bool,
    ) -> Option<Permit> {
        self.continuing_activity_with(kind, ActivityDetail::default(), still_running)
    }

    /// Variant of [`Self::continuing_activity`] that attaches structured request metadata.
    pub fn continuing_activity_with(
        &self,
        kind: &str,
        detail: ActivityDetail,
        still_running: impl FnOnce() -> bool,
    ) -> Option<Permit> {
        // The check may read the database, so it runs before the gate lock, which every permit and
        // drop waits on. Sealing still decides under the lock: it needs `running` empty, and this
        // admission counts itself under the same lock.
        let ok = still_running();
        let mut g = self
            .inner
            .maintenance
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if g.sealed || !ok {
            return None;
        }
        let id = insert_entry(&mut g, kind, detail);
        Some(Permit {
            gate: self.inner.maintenance.clone(),
            kind: kind.into(),
            id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NoPublisher;

    #[test]
    fn clear_persisted_resets_leftover_maintenance_without_touching_missing_or_clean_dbs() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.sqlite3");
        assert!(!clear_persisted(&missing).unwrap());
        assert!(!missing.exists());

        // Minimal schema-only fixture (no `settings` table) must no-op cleanly.
        let minimal = dir.path().join("minimal.sqlite3");
        crate::db::testkit::set_schema(&minimal, 53, Some(53)).unwrap();
        assert!(!clear_persisted(&minimal).unwrap());

        // Real migrated store with `upgrade.maintenance = true` is reset to false cleanly,
        // and `maintenance_updated_at` tracks the persisted timestamp only while active.
        let db = dir.path().join("steve.sqlite3");
        let store = Store::open(&db, NoPublisher).unwrap();
        assert_eq!(store.maintenance_updated_at().unwrap(), None);
        assert!(!clear_persisted(&db).unwrap());
        let before = crate::now() as u64;
        store.maintenance_set(true).unwrap();
        assert!(store.maintenance());
        let updated = store
            .maintenance_updated_at()
            .unwrap()
            .expect("active maintenance records its updated timestamp");
        assert!(updated >= before);
        drop(store);

        assert!(clear_persisted(&db).unwrap());
        assert!(!clear_persisted(&db).unwrap());
        let reopened = Store::open(&db, NoPublisher).unwrap();
        assert!(!reopened.maintenance());
        assert_eq!(reopened.maintenance_updated_at().unwrap(), None);
        drop(reopened);

        // Permission-denied database must return Err rather than silently returning Ok(false).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked_db = dir.path().join("unreadable.sqlite3");
            std::fs::copy(&db, &locked_db).unwrap();
            std::fs::set_permissions(&locked_db, std::fs::Permissions::from_mode(0o000)).unwrap();
            let denied_for_user = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&locked_db)
                .is_err();
            let res = clear_persisted(&locked_db);
            std::fs::set_permissions(&locked_db, std::fs::Permissions::from_mode(0o600)).unwrap();
            if denied_for_user {
                assert!(
                    res.is_err(),
                    "permission error on existing DB must not be masked as Ok(false)"
                );
            }
        }
    }

    #[test]
    fn maintenance_set_does_not_deadlock_with_maintenance_read_inside_write_tx() {
        const ROUNDS: usize = 200;
        const DEADLOCK_GUARD: std::time::Duration = std::time::Duration::from_secs(10);

        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("steve.sqlite3");
        let store = Store::open(&db, NoPublisher).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let store_reader = store.clone();
        let barrier_reader = barrier.clone();
        let done_reader = done_tx.clone();
        let reader_thread = std::thread::spawn(move || {
            for _ in 0..ROUNDS {
                barrier_reader.wait();
                store_reader
                    .write(|_| {
                        let _ = store_reader.maintenance();
                        let _ = store_reader.activities();
                        Ok::<_, crate::StoreError>(())
                    })
                    .unwrap();
            }
            let _ = done_reader.send("writer_reader");
        });

        let store_setter = store.clone();
        let barrier_setter = barrier.clone();
        let done_setter = done_tx;
        let setter_thread = std::thread::spawn(move || {
            for i in 0..ROUNDS {
                barrier_setter.wait();
                store_setter.maintenance_set(i % 2 == 0).unwrap();
            }
            let _ = done_setter.send("maintenance_set");
        });

        for _ in 0..2 {
            done_rx.recv_timeout(DEADLOCK_GUARD).expect(
                "maintenance_set must not deadlock with write transaction reading maintenance()",
            );
        }
        reader_thread.join().unwrap();
        setter_thread.join().unwrap();
        assert!(!store.maintenance());

        // Retrying `maintenance_set(true)` preserves a sealed drain; `maintenance_set(false)` reopens it.
        store.maintenance_set(true).unwrap();
        assert!(store.maintenance_seal());
        store.maintenance_set(true).unwrap();
        assert!(store.try_activity("after_idempotent_post").is_none());
        store.maintenance_set(false).unwrap();
        assert!(store.try_activity("after_cancel").is_some());
    }

    #[test]
    fn activity_snapshot_tracks_metadata_oldest_first_and_releases_on_drop_or_unwind() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("steve.sqlite3");
        let store = Store::open(&db, NoPublisher).unwrap();

        let p1 = store
            .try_activity_with(
                "http_mutation",
                ActivityDetail {
                    method: Some("POST"),
                    route: Some("/api/channels/cleanup/preview".into()),
                },
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let p2 = store
            .continuing_activity_with(
                "node_permission_answer",
                ActivityDetail {
                    method: Some("POST"),
                    route: Some("/api/decisions/{id}".into()),
                },
                || true,
            )
            .unwrap();

        let (counts, details) = store.activities_snapshot();
        assert_eq!(counts.get("http_mutation"), Some(&1));
        assert_eq!(counts.get("node_permission_answer"), Some(&1));
        assert_eq!(details.len(), 2);
        assert_eq!(details[0].kind, "http_mutation");
        assert_eq!(details[0].method.as_deref(), Some("POST"));
        assert_eq!(
            details[0].route.as_deref(),
            Some("/api/channels/cleanup/preview")
        );
        assert!(details[0].started_at > 0);
        assert_eq!(details[1].kind, "node_permission_answer");
        assert_eq!(details[1].route.as_deref(), Some("/api/decisions/{id}"));
        assert!(details[0].age_ms >= details[1].age_ms);

        // Unwinding across a held permit must decrement running and erase entry metadata.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = store
                .try_activity_with(
                    "http_mutation",
                    ActivityDetail {
                        method: Some("POST"),
                        route: Some("/api/panic".into()),
                    },
                )
                .unwrap();
            panic!("simulated handler panic");
        }));
        assert!(panicked.is_err());

        drop(p1);
        let (counts, details) = store.activities_snapshot();
        assert!(!counts.contains_key("http_mutation"));
        assert_eq!(counts.get("node_permission_answer"), Some(&1));
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].kind, "node_permission_answer");

        drop(p2);
        let (counts, details) = store.activities_snapshot();
        assert!(counts.is_empty());
        assert!(details.is_empty());
    }
}
