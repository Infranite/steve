//! SQLite transactions and staging for Store write scopes.

use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::Connection;

use crate::contract::{Backend, Sqlite};
use crate::{BusEvent, Store, StoreError};

static NEXT_SAVEPOINT_ID: AtomicU64 = AtomicU64::new(1);

type RollbackHook = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct Staged {
    events: Vec<BusEvent>,
    diagnostics: Vec<crate::diagnostics::Record>,
    diagnostic_until: i64,
    outbox: bool,
    on_rollback: Vec<RollbackHook>,
}

impl Staged {
    fn merge(&mut self, child: Staged) {
        self.events.extend(child.events);
        self.diagnostics.extend(child.diagnostics);
        self.diagnostic_until = self.diagnostic_until.max(child.diagnostic_until);
        self.outbox |= child.outbox;
        self.on_rollback.extend(child.on_rollback);
    }

    fn run_rollbacks(self) {
        for hook in self.on_rollback.into_iter().rev() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(hook)).is_err() {
                tracing::error!("store write on_rollback callback panicked");
            }
        }
    }
}

struct ActiveWrite {
    conn: NonNull<Connection>,
    frames: Vec<Staged>,
}

thread_local! {
    static ACTIVE_WRITES: RefCell<Vec<(usize, ActiveWrite)>> = const { RefCell::new(Vec::new()) };
}

pub(crate) struct SavepointTx<'a> {
    c: &'a Connection,
    name: String,
    committed: bool,
    meter: Option<crate::instrumentation::TxMeter>,
}

impl Drop for SavepointTx<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.c.execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT {0}; RELEASE SAVEPOINT {0}",
                self.name
            ));
        }
        drop(self.meter.take());
    }
}

/// Either an outer `BEGIN IMMEDIATE` transaction or a nested SQLite `SAVEPOINT` when `c` is
/// already inside an open transaction on this connection.
pub(crate) enum WriteTx<'a> {
    Root {
        tx: rusqlite::Transaction<'a>,
        meter: Option<crate::instrumentation::TxMeter>,
    },
    Savepoint(SavepointTx<'a>),
}

impl<'a> WriteTx<'a> {
    pub(crate) fn begin(c: &'a Connection) -> rusqlite::Result<Self> {
        if c.is_autocommit() {
            let meter =
                crate::instrumentation::TxMeter::start(crate::instrumentation::TxKind::Root);
            let tx = crate::immediate(c)?;
            Ok(Self::Root { tx, meter })
        } else {
            let meter =
                crate::instrumentation::TxMeter::start(crate::instrumentation::TxKind::Savepoint);
            let id = NEXT_SAVEPOINT_ID.fetch_add(1, Ordering::Relaxed);
            let name = format!("steve_sp_{id}");
            c.execute_batch(&format!("SAVEPOINT {name}"))?;
            Ok(Self::Savepoint(SavepointTx {
                c,
                name,
                committed: false,
                meter,
            }))
        }
    }

    pub(crate) fn commit(self) -> rusqlite::Result<()> {
        match self {
            Self::Root { tx, meter } => {
                tx.commit()?;
                if let Some(m) = meter {
                    m.commit();
                }
                Ok(())
            }
            Self::Savepoint(mut sp) => {
                sp.c.execute_batch(&format!("RELEASE SAVEPOINT {}", sp.name))?;
                sp.committed = true;
                if let Some(m) = sp.meter.take() {
                    m.commit();
                }
                Ok(())
            }
        }
    }
}

impl WriteTx<'_> {
    pub(crate) fn connection(&self) -> &Connection {
        match self {
            Self::Root { tx, .. } => tx,
            Self::Savepoint(sp) => sp.c,
        }
    }
}

struct BackendWrite<'a> {
    db: &'a mut dyn Backend,
    committed: bool,
    meter: Option<crate::instrumentation::TxMeter>,
}

impl Drop for BackendWrite<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.db.batch("ROLLBACK");
        }
        drop(self.meter.take());
    }
}

struct RootScopeGuard {
    store_id: usize,
}

impl Drop for RootScopeGuard {
    fn drop(&mut self) {
        let store_id = self.store_id;
        let removed = ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            list.iter()
                .position(|(id, _)| *id == store_id)
                .map(|pos| list.swap_remove(pos).1)
        });
        if let Some(entry) = removed {
            for frame in entry.frames.into_iter().rev() {
                frame.run_rollbacks();
            }
        }
    }
}

/// An open nested scope ([`Store::open_scope`]).
pub(crate) struct Scope {
    name: String,
    frame: NestedFrameGuard,
    meter: Option<crate::instrumentation::TxMeter>,
}

struct NestedFrameGuard {
    store_id: usize,
    armed: bool,
}

impl NestedFrameGuard {
    fn take(mut self) -> Staged {
        self.armed = false;
        let store_id = self.store_id;
        ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            let (_, entry) = list
                .iter_mut()
                .find(|(id, _)| *id == store_id)
                .expect("active write entry must exist for nested frame");
            entry.frames.pop().expect("nested staged frame must exist")
        })
    }
}

impl Drop for NestedFrameGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let store_id = self.store_id;
        let popped = ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            list.iter_mut()
                .find(|(id, _)| *id == store_id)
                .and_then(|(_, entry)| entry.frames.pop())
        });
        if let Some(frame) = popped {
            frame.run_rollbacks();
        }
    }
}

impl Store {
    pub(crate) fn active_conn(&self) -> Option<&Connection> {
        let store_id = self.inner_id();
        let ptr = ACTIVE_WRITES.with(|cell| {
            let list = cell.borrow();
            list.iter()
                .find(|(id, entry)| *id == store_id && !entry.frames.is_empty())
                .map(|(_, entry)| entry.conn)
        })?;
        // SAFETY: `RootScopeGuard` keeps `ptr` live for the exact stack lifetime of the active
        // root `MutexGuard<Connection>` on this thread, and only shared `&Connection` references
        // are ever constructed.
        Some(unsafe { ptr.as_ref() })
    }

    pub(crate) fn try_stage_event(&self, e: BusEvent) -> Result<(), BusEvent> {
        let store_id = self.inner_id();
        ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            if let Some((_, entry)) = list.iter_mut().find(|(id, _)| *id == store_id)
                && let Some(frame) = entry.frames.last_mut()
            {
                frame.events.push(e);
                return Ok(());
            }
            Err(e)
        })
    }

    pub(crate) fn emit_event(&self, e: BusEvent) {
        if let Err(e) = self.try_stage_event(e) {
            self.inner.bus.publish_batch(vec![e]);
        }
    }

    pub(crate) fn try_stage_diagnostic(
        &self,
        r: crate::diagnostics::Record,
    ) -> Result<(), crate::diagnostics::Record> {
        let store_id = self.inner_id();
        ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            if let Some((_, entry)) = list.iter_mut().find(|(id, _)| *id == store_id)
                && let Some(frame) = entry.frames.last_mut()
            {
                frame.diagnostics.push(r);
                return Ok(());
            }
            Err(r)
        })
    }

    pub(crate) fn stage_diagnostic(&self, r: crate::diagnostics::Record) {
        if let Err(r) = self.try_stage_diagnostic(r) {
            let _ = self.diagnostics().record(r);
        }
    }

    pub(crate) fn try_stage_diagnostic_until(&self, until: i64) -> bool {
        let store_id = self.inner_id();
        ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            if let Some((_, entry)) = list.iter_mut().find(|(id, _)| *id == store_id)
                && let Some(frame) = entry.frames.last_mut()
            {
                frame.diagnostic_until = frame.diagnostic_until.max(until);
                return true;
            }
            false
        })
    }

    pub(crate) fn stage_diagnostic_until(&self, until: i64) {
        if !self.try_stage_diagnostic_until(until) {
            self.diagnostics().activate_until(until);
        }
    }

    pub(crate) fn try_stage_outbox(&self) -> bool {
        let store_id = self.inner_id();
        ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            if let Some((_, entry)) = list.iter_mut().find(|(id, _)| *id == store_id)
                && let Some(frame) = entry.frames.last_mut()
            {
                frame.outbox = true;
                return true;
            }
            false
        })
    }

    pub(crate) fn try_stage_on_rollback(&self, hook: RollbackHook) -> bool {
        let store_id = self.inner_id();
        ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            if let Some((_, entry)) = list.iter_mut().find(|(id, _)| *id == store_id)
                && let Some(frame) = entry.frames.last_mut()
            {
                frame.on_rollback.push(hook);
                return true;
            }
            false
        })
    }

    /// Opens a nested scope on the active write: a `SAVEPOINT` and a staging frame of its own.
    pub(crate) fn open_scope(&self, db: &mut dyn Backend) -> Result<Scope, StoreError> {
        let meter =
            crate::instrumentation::TxMeter::start(crate::instrumentation::TxKind::Savepoint);
        let name = format!(
            "steve_sp_{}",
            NEXT_SAVEPOINT_ID.fetch_add(1, Ordering::Relaxed)
        );
        db.batch(&format!("SAVEPOINT {name}"))?;
        let store_id = self.inner_id();
        ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            let (_, entry) = list
                .iter_mut()
                .find(|(id, _)| *id == store_id)
                .expect("active write entry must exist");
            entry.frames.push(Staged::default());
        });
        Ok(Scope {
            name,
            frame: NestedFrameGuard {
                store_id,
                armed: true,
            },
            meter,
        })
    }

    /// Closes a scope with what ran in it: kept (its staging merged into the enclosing scope's) when
    /// `out` is `Ok`, rolled back alone with everything it staged otherwise. A scope that cannot be
    /// closed fails as [`StoreError::Storage`], so the whole write rolls back.
    pub(crate) fn close_scope<T, E: From<StoreError>>(
        &self,
        db: &mut dyn Backend,
        scope: Scope,
        out: Result<T, E>,
    ) -> Result<T, E> {
        let Scope { name, frame, meter } = scope;
        if out.is_ok() {
            if let Err(e) = db.batch(&format!("RELEASE SAVEPOINT {name}")) {
                let _ = db.batch(&format!(
                    "ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name}"
                ));
                let child = frame.take();
                drop(meter);
                child.run_rollbacks();
                return Err(e.into());
            }
            if let Some(m) = meter {
                m.commit();
            }
            let child = frame.take();
            let store_id = self.inner_id();
            ACTIVE_WRITES.with(|cell| {
                let mut list = cell.borrow_mut();
                let (_, entry) = list
                    .iter_mut()
                    .find(|(id, _)| *id == store_id)
                    .expect("active write entry must exist");
                entry
                    .frames
                    .last_mut()
                    .expect("parent staged frame must exist")
                    .merge(child);
            });
            return out;
        }
        let rollback = db
            .batch(&format!(
                "ROLLBACK TO SAVEPOINT {name}; RELEASE SAVEPOINT {name}"
            ))
            .map_err(|e| StoreError::Storage(format!("rolling back a scope: {e}")));
        let child = frame.take();
        drop(meter);
        child.run_rollbacks();
        rollback?;
        out
    }

    /// The outermost write: the writer lock, one transaction on the write connection (`f` gets it
    /// as the SQLite connection and the query backend), committed if `f` returns `Ok`
    /// and rolled back otherwise (also on a panic). What was staged goes out after the commit.
    #[track_caller]
    pub(crate) fn root<T, E: From<StoreError>>(
        &self,
        f: impl FnOnce(&Connection, &mut dyn Backend) -> Result<T, E>,
    ) -> Result<T, E> {
        let guard = self.lock();
        let c = guard.connection();
        self.root_on(c, &mut Sqlite(c), f)
    }

    pub(crate) fn root_on<T, E: From<StoreError>>(
        &self,
        c: &Connection,
        db: &mut dyn Backend,
        f: impl FnOnce(&Connection, &mut dyn Backend) -> Result<T, E>,
    ) -> Result<T, E> {
        let store_id = self.inner_id();
        let meter = crate::instrumentation::TxMeter::start(crate::instrumentation::TxKind::Root);
        db.begin_write()?;
        ACTIVE_WRITES.with(|cell| {
            cell.borrow_mut().push((
                store_id,
                ActiveWrite {
                    conn: NonNull::from(c),
                    frames: vec![Staged::default()],
                },
            ));
        });
        let root_guard = RootScopeGuard { store_id };
        let mut write = BackendWrite {
            db,
            committed: false,
            meter,
        };
        let out = f(c, write.db)?;
        write.db.batch("COMMIT")?;
        write.committed = true;
        if let Some(m) = write.meter.take() {
            m.commit();
        }
        let mut staged = ACTIVE_WRITES.with(|cell| {
            let mut list = cell.borrow_mut();
            let pos = list
                .iter()
                .position(|(id, _)| *id == store_id)
                .expect("root write entry must exist");
            let (_, mut entry) = list.swap_remove(pos);
            entry.frames.pop().unwrap_or_default()
        });
        staged.on_rollback.clear();
        drop(root_guard);

        if staged.diagnostic_until > 0 {
            self.diagnostics().activate_until(staged.diagnostic_until);
        }
        for event in staged.diagnostics {
            self.diagnostics().record(event);
        }
        self.inner.bus.publish_batch(staged.events);
        self.notify_committed();
        if staged.outbox {
            self.inner.outbox_wake.notify_one();
        }
        Ok(out)
    }

    /// Runs `f` on a pooled read-only connection (or the active write connection inside [`Store::write`]).
    pub(crate) fn sqlite_read<T, E: From<StoreError>>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, E>,
    ) -> Result<T, E> {
        if let Some(c) = self.active_conn() {
            return f(c);
        }
        if let Some(c) = self.active_snapshot() {
            return f(c.conn());
        }
        let c = self.acquire_reader()?;
        f(c.conn())
    }
}

#[cfg(test)]
mod rollback_hook_tests {
    use std::sync::{Arc, Mutex};

    use crate::{NoPublisher, Store, StoreError};

    fn open_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("tx_rollback.sqlite3"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        (dir, store)
    }

    #[test]
    fn root_commit_discards_on_rollback_callbacks() {
        let (_dir, store) = open_store();
        let log: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let log_a = Arc::clone(&log);
        let log_b = Arc::clone(&log);
        store
            .write::<_, StoreError>(|w| {
                w.on_rollback(move || log_a.lock().unwrap().push("outer"));
                w.scope::<_, StoreError>(|w| {
                    w.on_rollback(move || log_b.lock().unwrap().push("inner"));
                    Ok(())
                })?;
                Ok(())
            })
            .unwrap();
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn root_rollback_and_nested_scope_rollback_run_lifo() {
        let (_dir, store) = open_store();
        let log: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let res = store.write::<(), StoreError>(|w| {
            let l1 = Arc::clone(&log);
            w.on_rollback(move || l1.lock().unwrap().push("outer_1"));

            let inner_err = w.scope::<(), StoreError>(|w| {
                let l2 = Arc::clone(&log);
                let l3 = Arc::clone(&log);
                w.on_rollback(move || l2.lock().unwrap().push("rolled_inner_1"));
                w.on_rollback(move || l3.lock().unwrap().push("rolled_inner_2"));
                Err(StoreError::Hook("inner fail".into()))
            });
            assert!(inner_err.is_err());
            assert_eq!(
                *log.lock().unwrap(),
                vec!["rolled_inner_2", "rolled_inner_1"]
            );

            w.scope::<(), StoreError>(|w| {
                let l4 = Arc::clone(&log);
                w.on_rollback(move || l4.lock().unwrap().push("released_inner"));
                Ok(())
            })?;
            let l5 = Arc::clone(&log);
            w.on_rollback(move || l5.lock().unwrap().push("outer_2"));
            Err(StoreError::Hook("outer fail".into()))
        });
        assert!(res.is_err());
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "rolled_inner_2",
                "rolled_inner_1",
                "outer_2",
                "released_inner",
                "outer_1",
            ]
        );
    }

    #[test]
    fn panic_inside_write_runs_on_rollback_lifo() {
        let (_dir, store) = open_store();
        let log: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let l1 = Arc::clone(&log);
        let l2 = Arc::clone(&log);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = store.write::<(), StoreError>(|w| {
                w.on_rollback(move || l1.lock().unwrap().push("first"));
                w.scope::<(), StoreError>(|w| {
                    w.on_rollback(move || l2.lock().unwrap().push("second"));
                    panic!("boom inside savepoint");
                })
            });
        }));
        assert!(caught.is_err());
        assert_eq!(*log.lock().unwrap(), vec!["second", "first"]);
    }
}
