//! Query-plan capture harness executing real storage repository functions with bound parameters.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use sea_query::Values;

use crate::contract::{Backend, Dialect, Row, Sqlite, sqlite};
use crate::{R, Result, Store, W};

/// Captured `EXPLAIN QUERY PLAN` output for a single SQL statement emitted by a repository call.
#[derive(Debug, Clone)]
pub struct CapturedQueryPlan {
    pub op: &'static str,
    pub sql: String,
    pub param_count: usize,
    pub details: Vec<String>,
}

struct ExplainBackend<'c> {
    inner: Sqlite<'c>,
    plans: Vec<CapturedQueryPlan>,
}

impl<'c> ExplainBackend<'c> {
    fn new(conn: &'c Connection) -> Self {
        Self {
            inner: Sqlite(conn),
            plans: Vec::new(),
        }
    }
}

impl Backend for ExplainBackend<'_> {
    fn dialect(&self) -> Dialect {
        self.inner.dialect()
    }

    fn lock_instance(&mut self) -> Result<()> {
        self.inner.lock_instance()
    }

    fn begin_write(&mut self) -> Result<()> {
        self.inner.begin_write()
    }

    fn begin_read(&mut self) -> Result<()> {
        self.inner.begin_read()
    }

    fn batch(&mut self, sql: &str) -> Result<()> {
        self.inner.batch(sql)
    }

    fn exec(&mut self, sql: &str, values: &Values) -> Result<u64> {
        let details = sqlite::explain_plan(self.inner.0, sql, values)?;
        self.plans.push(CapturedQueryPlan {
            op: "EXEC",
            sql: sql.to_owned(),
            param_count: values.0.len(),
            details,
        });
        self.inner.exec(sql, values)
    }

    fn query(
        &mut self,
        sql: &str,
        values: &Values,
        each: &mut dyn FnMut(&Row<'_>) -> Result<()>,
    ) -> Result<()> {
        let details = sqlite::explain_plan(self.inner.0, sql, values)?;
        self.plans.push(CapturedQueryPlan {
            op: "QUERY",
            sql: sql.to_owned(),
            param_count: values.0.len(),
            details,
        });
        self.inner.query(sql, values, each)
    }
}

struct ReadRollbackGuard<'c>(&'c Connection);

impl Drop for ReadRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.0.is_autocommit() {
            let _ = self.0.execute_batch("ROLLBACK");
        }
    }
}

struct SavepointGuard<'c>(&'c Connection);

impl Drop for SavepointGuard<'_> {
    fn drop(&mut self) {
        let _ = self
            .0
            .execute_batch("ROLLBACK TO SAVEPOINT explain_probe; RELEASE SAVEPOINT explain_probe;");
    }
}

/// Runs a read closure over `path` inside a read-only transaction and captures `EXPLAIN QUERY PLAN`
/// for every executed statement with its real SQL and bound parameters.
pub fn explain_read<T>(
    path: &Path,
    f: impl FnOnce(&mut R<'_>) -> Result<T>,
) -> Result<(T, Vec<CapturedQueryPlan>)> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.pragma_update(None, "query_only", true)?;
    let mut backend = ExplainBackend::new(&conn);
    backend.begin_read()?;
    let _guard = ReadRollbackGuard(&conn);
    let out = {
        let mut r = R::test_with_backend(&conn, &mut backend);
        f(&mut r)?
    };
    let plans = backend.plans;
    Ok((out, plans))
}

/// Runs a write closure inside a rolled-back savepoint on `store` and captures `EXPLAIN QUERY PLAN`
/// for every executed statement with its real SQL and bound parameters.
pub fn explain_write_rollback<T>(
    store: &Store,
    f: impl FnOnce(&mut W<'_>) -> Result<T>,
) -> Result<(T, Vec<CapturedQueryPlan>)> {
    store.write(|outer_w| {
        let conn = outer_w.fixture_connection();
        conn.execute_batch("SAVEPOINT explain_probe;")
            .map_err(sqlite::err)?;
        let _guard = SavepointGuard(conn);
        let mut backend = ExplainBackend::new(conn);
        let out = {
            let mut inner_w = W::test_with_backend(store, conn, &mut backend);
            f(&mut inner_w)?
        };
        let plans = backend.plans;
        Ok((out, plans))
    })
}
