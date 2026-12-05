//! Database fixtures and invariants for integration tests.
pub mod channels;
pub mod digest;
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
