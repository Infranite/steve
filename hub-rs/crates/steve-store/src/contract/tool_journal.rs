//! Durable local fence for Hub tool calls. Publication of external effects cannot share this
//! database transaction, so the journal only records intent and observed results.

use std::{
    fs::{File, OpenOptions},
    path::Path,
    sync::Mutex,
};

use rusqlite::{Connection, OptionalExtension, params};
use steve_node_api::{ApiResult, Code, Digest, Error, NodeId, OperationId, Revision, ToolResult};

/// Indirect capability dispatcher name; must match `steve_modules::caps::tools::CALL`.
pub const INDIRECT_TOOL_NAME: &str = "steve_tool_call";
/// Lowest existing journal schema version that upgrades in place instead of dropping `calls`.
const MIN_MIGRATABLE_VERSION: i64 = 2;
/// Current tool journal schema version (v3 prunes expired indirect-call receipts on open).
const JOURNAL_VERSION: i64 = 3;

pub struct Journal {
    db: Mutex<Connection>,
    _lock: File,
}

pub struct Intent<'a> {
    pub key: &'a str,
    pub digest: &'a Digest,
    pub operation: &'a OperationId,
    pub node: &'a NodeId,
    pub holder: &'a str,
    pub workspace: &'a str,
    pub name: &'a str,
    pub catalog: &'a Revision,
    pub deadline: i64,
    pub at: i64,
}

pub struct Recorded {
    pub name: String,
    pub result: ToolResult,
}

fn internal(error: impl std::fmt::Display) -> Error {
    tracing::error!("tool journal: {error}");
    Error::new(Code::Internal, "Node host storage unavailable")
}

impl Journal {
    pub fn open(home: &Path) -> ApiResult<Self> {
        std::fs::create_dir_all(home).map_err(internal)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(home.join("host-tools.lock"))
            .map_err(internal)?;
        lock.try_lock()
            .map_err(|_| Error::new(Code::Busy, "another tool host owns this ledger"))?;
        let mut db = Connection::open(home.join("host-tools.sqlite3")).map_err(internal)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;")
            .map_err(internal)?;
        let tx = db.transaction().map_err(internal)?;
        let version: i64 = tx
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(internal)?;
        if version > JOURNAL_VERSION {
            return Err(Error::new(Code::Unsupported, "newer tool journal"));
        }
        let mut reset = false;
        if version < MIN_MIGRATABLE_VERSION {
            let has_calls: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'calls'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(internal)?;
            if has_calls.is_some() {
                tracing::warn!(
                    old_version = version,
                    target_version = JOURNAL_VERSION,
                    "dropping incompatible tool journal table"
                );
                metrics::counter!("steve_tool_journal_resets_total").increment(1);
                tx.execute_batch("DROP TABLE IF EXISTS calls;")
                    .map_err(internal)?;
                reset = true;
            }
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS calls (key TEXT PRIMARY KEY, digest TEXT NOT NULL, operation TEXT NOT NULL,
                node TEXT NOT NULL, session TEXT NOT NULL, workspace TEXT NOT NULL, name TEXT NOT NULL,
                catalog TEXT NOT NULL, deadline INTEGER NOT NULL, created INTEGER NOT NULL,
                updated INTEGER NOT NULL, state TEXT NOT NULL, result TEXT, cancel_requested INTEGER NOT NULL DEFAULT 0);
             UPDATE calls SET state='unknown' WHERE state='running';",
        )
        .map_err(internal)?;
        if !reset && (MIN_MIGRATABLE_VERSION..JOURNAL_VERSION).contains(&version) {
            // `steve_debug` diagnostics run only as a direct call; through `steve_tool_call` they are
            // refused. Completed indirect-call receipts whose deadline has elapsed carry no
            // audience check on replay, so prune them by structured columns on v2->v3 open (#1120).
            tx.execute(
                "DELETE FROM calls WHERE name = ?1 AND state = 'done' AND deadline < ?2",
                params![INDIRECT_TOOL_NAME, crate::now()],
            )
            .map_err(internal)?;
        }
        tx.pragma_update(None, "user_version", JOURNAL_VERSION)
            .map_err(internal)?;
        tx.commit().map_err(internal)?;
        Ok(Self {
            db: Mutex::new(db),
            _lock: lock,
        })
    }

    pub fn read(&self, key: &str, digest: Option<&Digest>) -> ApiResult<Option<Recorded>> {
        find(&self.db.lock().unwrap(), key, digest)
    }

    /// Return the existing call or durably reserve the key. The process lock keeps the journal
    /// exclusive and this mutex makes the lookup and insert indivisible across callers.
    pub fn reserve(&self, intent: Intent<'_>) -> ApiResult<Option<ToolResult>> {
        let db = self.db.lock().unwrap();
        if let Some(record) = find(&db, intent.key, Some(intent.digest))? {
            return Ok(Some(record.result));
        }
        db.execute(
            "INSERT INTO calls(key,digest,operation,node,session,workspace,name,catalog,deadline,created,updated,state)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10,'running')",
            params![intent.key, intent.digest.as_str(), intent.operation.as_str(), intent.node.as_str(),
                intent.holder, intent.workspace, intent.name, intent.catalog.as_str(), intent.deadline, intent.at],
        ).map_err(internal)?;
        Ok(None)
    }

    pub fn cancelled(&self, key: &str) -> ApiResult<bool> {
        self.db
            .lock()
            .unwrap()
            .query_row(
                "SELECT cancel_requested FROM calls WHERE key=?",
                [key],
                |row| row.get(0),
            )
            .map_err(internal)
    }

    pub fn complete(&self, key: &str, result: &ToolResult, at: i64) -> ApiResult<()> {
        let encoded = serde_json::to_string(result).map_err(internal)?;
        self.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE calls SET state='done',result=?2,updated=?3 WHERE key=?1",
                params![key, encoded, at],
            )
            .map_err(internal)?;
        Ok(())
    }

    pub fn unknown(&self, key: &str, at: i64) -> ApiResult<()> {
        self.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE calls SET state='unknown',updated=?2 WHERE key=?1 AND state='running'",
                params![key, at],
            )
            .map_err(internal)?;
        Ok(())
    }

    pub fn cancel(&self, key: &str, at: i64) -> ApiResult<()> {
        self.db.lock().unwrap().execute(
            "UPDATE calls SET cancel_requested=1,state=CASE WHEN state='running' THEN 'unknown' ELSE state END,updated=?2 WHERE key=?1",
            params![key, at],
        ).map_err(internal)?;
        Ok(())
    }
}

fn find(db: &Connection, key: &str, digest: Option<&Digest>) -> ApiResult<Option<Recorded>> {
    let row: Option<(String, String, String, Option<String>, String)> = db
        .query_row(
            "SELECT digest,operation,state,result,name FROM calls WHERE key=?",
            [key],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(internal)?;
    let Some((saved_digest, op, state, result, name)) = row else {
        return Ok(None);
    };
    if digest.is_some_and(|digest| digest.as_str() != saved_digest) {
        return Err(Error::new(
            Code::Conflict,
            "ToolKey reused with different name/arguments",
        ));
    }
    let operation = OperationId::new(op).map_err(internal)?;
    let result = match result {
        Some(raw) => serde_json::from_str(&raw).map_err(internal)?,
        None if state == "running" => ToolResult::Running { operation },
        None => ToolResult::Unknown { operation },
    };
    Ok(Some(Recorded { name, result }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_calls_table(path: &Path, version: i64, done_result: &str) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE calls (
                key TEXT PRIMARY KEY, digest TEXT NOT NULL, operation TEXT NOT NULL,
                node TEXT NOT NULL, session TEXT NOT NULL, workspace TEXT NOT NULL, name TEXT NOT NULL,
                catalog TEXT NOT NULL, deadline INTEGER NOT NULL, created INTEGER NOT NULL,
                updated INTEGER NOT NULL, state TEXT NOT NULL, result TEXT,
                cancel_requested INTEGER NOT NULL DEFAULT 0
             );",
        )
        .unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
        let digest = Digest::sha256(b"d").to_string();
        for (k, op, state, res) in [
            ("k_done", "op_done", "done", Some(done_result)),
            ("k_running", "op_run", "running", None),
        ] {
            db.execute(
                "INSERT INTO calls(key,digest,operation,node,session,workspace,name,catalog,deadline,created,updated,state,result)
                 VALUES (?1,?2,?3,'n1','s1','default','tool','cat_1',999,1,1,?4,?5)",
                params![k, digest, op, state, res],
            )
            .unwrap();
        }
    }

    #[test]
    fn older_tool_journal_is_dropped_and_recreated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host-tools.sqlite3");
        seed_calls_table(
            &path,
            1,
            r#"{"status":"failed","error":{"code":"offline","retry":"same_operation","safe_detail":"node away"}}"#,
        );

        let journal = Journal::open(dir.path()).unwrap();
        assert!(journal.read("k_done", None).unwrap().is_none());
        assert!(journal.read("k_running", None).unwrap().is_none());

        let digest = Digest::sha256(b"fresh");
        let op = OperationId::new("op_fresh").unwrap();
        let node = NodeId::new("n1").unwrap();
        let catalog = Revision::new("cat_1").unwrap();
        assert!(
            journal
                .reserve(Intent {
                    key: "k_fresh",
                    digest: &digest,
                    operation: &op,
                    node: &node,
                    holder: "s1",
                    workspace: "default",
                    name: "tool",
                    catalog: &catalog,
                    deadline: 999,
                    at: 10,
                })
                .unwrap()
                .is_none()
        );
        let saved = ToolResult::Failed {
            error: Error::new(Code::Unavailable, "fresh failure"),
        };
        journal.complete("k_fresh", &saved, 11).unwrap();
        assert_eq!(
            journal.read("k_fresh", None).unwrap().unwrap().result,
            saved
        );
        drop(journal);

        let db = Connection::open(&path).unwrap();
        let version: i64 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, JOURNAL_VERSION);
        drop(db);
        let journal2 = Journal::open(dir.path()).unwrap();
        assert_eq!(
            journal2.read("k_fresh", None).unwrap().unwrap().result,
            saved
        );
    }

    #[test]
    fn opening_v2_prunes_expired_indirect_tool_calls_by_structured_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host-tools.sqlite3");
        drop(Journal::open(dir.path()).unwrap());
        let now = crate::now();
        let past_deadline = now - 10_000;
        let future_deadline = now + 60_000;
        let payload = serde_json::json!({"status":"completed","end_turn":false,
            "parts":[{"type":"text","text":"{\"rows\":[]}"}]})
        .to_string();
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch("PRAGMA user_version=2;").unwrap();
            let digest = Digest::sha256(b"d").to_string();
            let cases = [
                (
                    "k_expired_indirect",
                    INDIRECT_TOOL_NAME,
                    "done",
                    past_deadline,
                    Some(payload.as_str()),
                ),
                (
                    "k_unexpired_indirect",
                    INDIRECT_TOOL_NAME,
                    "done",
                    future_deadline,
                    Some(payload.as_str()),
                ),
                (
                    "k_non_done_indirect",
                    INDIRECT_TOOL_NAME,
                    "unknown",
                    past_deadline,
                    None,
                ),
                (
                    "k_direct_expired",
                    "steve_debug",
                    "done",
                    past_deadline,
                    Some(payload.as_str()),
                ),
            ];
            for (k, name, state, deadline, res) in cases {
                db.execute(
                    "INSERT INTO calls(key,digest,operation,node,session,workspace,name,catalog,deadline,created,updated,state,result)
                     VALUES (?1,?2,'op','n1','s1','default',?3,'cat_1',?4,1,1,?5,?6)",
                    params![k, digest, name, deadline, state, res],
                )
                .unwrap();
            }
        }
        let journal = Journal::open(dir.path()).unwrap();
        assert!(
            journal.read("k_expired_indirect", None).unwrap().is_none(),
            "expired completed indirect call should be pruned on v2->v3 open"
        );
        for kept in [
            "k_unexpired_indirect",
            "k_non_done_indirect",
            "k_direct_expired",
        ] {
            assert!(
                journal.read(kept, None).unwrap().is_some(),
                "{kept} should be kept"
            );
        }
        drop(journal);

        // Reopening at v3 must be idempotent and not re-run the v2->v3 prune.
        {
            let db = Connection::open(&path).unwrap();
            let version: i64 = db
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, JOURNAL_VERSION);
            let digest = Digest::sha256(b"d").to_string();
            db.execute(
                "INSERT INTO calls(key,digest,operation,node,session,workspace,name,catalog,deadline,created,updated,state,result)
                 VALUES ('k_v3_inserted',?1,'op','n1','s1','default',?2,'cat_1',?3,1,1,'done',?4)",
                params![digest, INDIRECT_TOOL_NAME, past_deadline, payload.as_str()],
            )
            .unwrap();
        }
        let journal2 = Journal::open(dir.path()).unwrap();
        for kept in [
            "k_unexpired_indirect",
            "k_non_done_indirect",
            "k_direct_expired",
            "k_v3_inserted",
        ] {
            assert!(
                journal2.read(kept, None).unwrap().is_some(),
                "{kept} should remain after reopening v3 journal"
            );
        }
    }

    #[test]
    fn current_tool_journal_recovers_running_and_preserves_done() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host-tools.sqlite3");
        let saved = ToolResult::Failed {
            error: Error::new(Code::Unavailable, "node away"),
        };
        let done_json = serde_json::to_string(&saved).unwrap();
        seed_calls_table(&path, JOURNAL_VERSION, &done_json);

        let journal = Journal::open(dir.path()).unwrap();
        assert_eq!(journal.read("k_done", None).unwrap().unwrap().result, saved);
        assert_eq!(
            journal.read("k_running", None).unwrap().unwrap().result,
            ToolResult::Unknown {
                operation: OperationId::new("op_run").unwrap(),
            }
        );
    }

    #[test]
    fn newer_tool_journal_returns_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host-tools.sqlite3");
        seed_calls_table(&path, JOURNAL_VERSION + 1, "{}");

        let err = match Journal::open(dir.path()) {
            Ok(_) => panic!("expected newer journal error"),
            Err(e) => e,
        };
        assert_eq!(err.code, Code::Unsupported);

        let db = Connection::open(&path).unwrap();
        let count: i64 = db
            .query_row("SELECT COUNT(*) FROM calls", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 2);
    }
}
