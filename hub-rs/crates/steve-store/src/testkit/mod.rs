//! Database fixtures and invariants for integration tests.
pub mod channels;
pub mod digest;
pub mod explain;
pub mod flow;
pub mod knowledge;
pub mod stats;

pub mod hub;
pub mod modules;
pub mod vault;
pub mod workflow_runs;

/// The active write connection for driver-level tests in this crate.
pub fn sqlite_writer<'a>(write: &crate::W<'a>) -> &'a rusqlite::Connection {
    write.conn
}

/// Direct SQLite access for the engine and migration integration tests in this crate.
pub trait SqliteFixtures {
    fn fixture_write<T>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> crate::Result<T>,
    ) -> crate::Result<T>;
    fn fixture_read<T, E: From<crate::StoreError>>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> Result<T, E>,
    ) -> Result<T, E>;
}

impl SqliteFixtures for crate::Store {
    fn fixture_write<T>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> crate::Result<T>,
    ) -> crate::Result<T> {
        self.write_locked(f)
    }

    fn fixture_read<T, E: From<crate::StoreError>>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> Result<T, E>,
    ) -> Result<T, E> {
        self.sqlite_read(f)
    }
}

/// Installs SQLite triggers that abort writes to `settings` for `key`, so cross-table write
/// atomicity tests can verify rollback when a workspace setting write fails mid-request.
pub fn install_settings_write_failure_trigger(
    store: &crate::Store,
    key: &str,
) -> crate::Result<()> {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(crate::StoreError::Rejected(format!(
            "invalid trigger key: {key}"
        )));
    }
    let sql = format!(
        "DROP TRIGGER IF EXISTS fail_settings_insert;
         DROP TRIGGER IF EXISTS fail_settings_update;
         CREATE TRIGGER fail_settings_insert BEFORE INSERT ON settings
         WHEN NEW.key = '{key}'
         BEGIN
             SELECT RAISE(ABORT, 'injected settings write failure');
         END;
         CREATE TRIGGER fail_settings_update BEFORE UPDATE ON settings
         WHEN NEW.key = '{key}'
         BEGIN
             SELECT RAISE(ABORT, 'injected settings write failure');
         END;"
    );
    store.fixture_write(|c| {
        c.execute_batch(&sql)?;
        Ok(())
    })
}

/// Removes SQLite triggers installed by [`install_settings_write_failure_trigger`].
pub fn clear_settings_write_failure_trigger(store: &crate::Store) -> crate::Result<()> {
    store.fixture_write(|c| {
        c.execute_batch(
            "DROP TRIGGER IF EXISTS fail_settings_insert;
             DROP TRIGGER IF EXISTS fail_settings_update;",
        )?;
        Ok(())
    })
}

/// Counts SQL read statements and rows visited through [`crate::Read`] inside a closure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReadQueryCount {
    pub statements: usize,
    pub rows: usize,
}

thread_local! {
    static READ_QUERY_COUNT: std::cell::Cell<Option<ReadQueryCount>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn record_read_statement() {
    READ_QUERY_COUNT.with(|cell| {
        if let Some(mut counts) = cell.get() {
            counts.statements += 1;
            cell.set(Some(counts));
        }
    });
}

pub(crate) fn record_read_row() {
    READ_QUERY_COUNT.with(|cell| {
        if let Some(mut counts) = cell.get() {
            counts.rows += 1;
            cell.set(Some(counts));
        }
    });
}

struct ReadQueryGuard(Option<ReadQueryCount>);

impl Drop for ReadQueryGuard {
    fn drop(&mut self) {
        let prev = self.0;
        READ_QUERY_COUNT.with(|cell| cell.set(prev));
    }
}

/// Executes `f` while counting [`crate::Read`] SQL statements and returned rows on the current thread.
pub fn count_read_queries<T>(f: impl FnOnce() -> T) -> (T, ReadQueryCount) {
    let prev = READ_QUERY_COUNT.with(|cell| {
        let prev = cell.get();
        cell.set(Some(ReadQueryCount::default()));
        prev
    });
    let _guard = ReadQueryGuard(prev);
    let out = f();
    let counts = READ_QUERY_COUNT.with(|cell| cell.get().unwrap_or_default());
    (out, counts)
}
