use sea_query::{Expr, ExprTrait, Func, Iden, OnConflict, Order, Query, SelectStatement};

use crate::contract::Row;
use crate::{Read, Result, W};

const EXTERNAL: &str = "ext";
const SPACE_SYNC: &str = "sync";

fn space_sync_container(space_id: &str) -> String {
    format!("sync:{space_id}")
}

#[derive(Iden, Clone, Copy)]
enum Column {
    ConnectionId,
    WorkspaceId,
    Container,
    Kind,
    ChatId,
    Cursor,
    Boundary,
    LastNew,
    Polled,
    Error,
    ErrorAt,
    Created,
    Updated,
}

/// Timestamp and boundary IDs for a Feishu chat or thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollPosition {
    pub container: String,
    pub kind: String,
    pub chat_id: String,
    pub cursor: Option<i64>,
    pub boundary: Vec<String>,
    pub last_new: Option<i64>,
    pub polled: Option<i64>,
    pub error: Option<String>,
    pub error_at: Option<i64>,
}

fn polls(connection: &str) -> SelectStatement {
    Query::select()
        .columns(["container", "kind", "chat_id"])
        .column(Column::Cursor)
        .columns(["boundary", "last_new", "polled", "error", "error_at"])
        .from("chan_cursors")
        .and_where(Expr::col("connection_id").eq(connection))
        .take()
}

fn poll_row(row: &Row<'_>) -> Result<PollPosition> {
    Ok(PollPosition {
        container: row.get(0)?,
        kind: row.get(1)?,
        chat_id: row.get(2)?,
        cursor: row.get(3)?,
        boundary: serde_json::from_str(&row.get::<String>(4)?).unwrap_or_default(),
        last_new: row.get(5)?,
        polled: row.get(6)?,
        error: row.get(7)?,
        error_at: row.get(8)?,
    })
}

pub fn poll(r: &mut impl Read, connection: &str, container: &str) -> Result<Option<PollPosition>> {
    r.one(
        polls(connection).and_where(Expr::col("container").eq(container)),
        poll_row,
    )
}

pub fn active_threads(
    r: &mut impl Read,
    connection: &str,
    since: i64,
    limit: u64,
) -> Result<Vec<PollPosition>> {
    r.all(
        polls(connection)
            .and_where(Expr::col("kind").eq("thread"))
            .and_where(Expr::col("last_new").gte(since))
            .order_by_expr(
                Expr::from(Func::coalesce([Expr::col("polled"), Expr::val(0_i64)])),
                Order::Asc,
            )
            .order_by("container", Order::Asc)
            .limit(limit),
        poll_row,
    )
}

pub fn save_poll(
    w: &mut W<'_>,
    ws: &str,
    connection: &str,
    cursor: &PollPosition,
    now: i64,
) -> Result<()> {
    use Column::*;
    w.exec(
        Query::insert()
            .into_table("chan_cursors")
            .columns([
                ConnectionId,
                WorkspaceId,
                Container,
                Kind,
                ChatId,
                Cursor,
                Boundary,
                LastNew,
                Polled,
                Error,
                ErrorAt,
                Created,
                Updated,
            ])
            .values_panic([
                connection.into(),
                ws.into(),
                cursor.container.as_str().into(),
                cursor.kind.as_str().into(),
                cursor.chat_id.as_str().into(),
                cursor.cursor.into(),
                serde_json::to_string(&cursor.boundary)?.into(),
                cursor.last_new.into(),
                cursor.polled.into(),
                cursor.error.as_deref().into(),
                cursor.error_at.into(),
                now.into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::columns(["connection_id", "container"])
                    .update_columns([Cursor, Boundary, LastNew, Polled, Error, ErrorAt, Updated])
                    .to_owned(),
            ),
    )?;
    Ok(())
}

pub fn external_token(
    r: &mut impl Read,
    connection: &str,
    container: &str,
) -> Result<Option<String>> {
    Ok(r.one(
        Query::select()
            .column("token")
            .from("chan_cursors")
            .and_where(Expr::col("connection_id").eq(connection))
            .and_where(Expr::col("container").eq(container))
            .and_where(Expr::col("kind").eq(EXTERNAL)),
        |row| row.get::<Option<String>>(0),
    )?
    .flatten())
}

/// Returns false when the container already belongs to the self poller.
pub fn save_external_token(
    w: &mut W<'_>,
    ws: &str,
    connection: &str,
    container: &str,
    token: &str,
    now: i64,
) -> Result<bool> {
    Ok(w.exec(
        Query::insert()
            .into_table("chan_cursors")
            .columns([
                "connection_id",
                "workspace_id",
                "container",
                "kind",
                "chat_id",
                "token",
                "created",
                "updated",
            ])
            .values_panic([
                connection.into(),
                ws.into(),
                container.into(),
                EXTERNAL.into(),
                container.into(),
                token.into(),
                now.into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::columns(["connection_id", "container"])
                    .update_columns(["token", "updated"])
                    .action_and_where(Expr::col(("chan_cursors", "kind")).eq(EXTERNAL))
                    .to_owned(),
            ),
    )? == 1)
}

/// Durable external stream cursor token alongside its last update timestamp (`chan_cursors.updated`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCursor {
    pub token: Option<String>,
    pub updated: i64,
}

/// Reads the external stream cursor row (`token` and `updated`) for `(connection, container)`.
pub fn external_cursor(
    r: &mut impl Read,
    connection: &str,
    container: &str,
) -> Result<Option<ExternalCursor>> {
    r.one(
        Query::select()
            .columns(["token", "updated"])
            .from("chan_cursors")
            .and_where(Expr::col("connection_id").eq(connection))
            .and_where(Expr::col("container").eq(container))
            .and_where(Expr::col("kind").eq(EXTERNAL)),
        |row| {
            Ok(ExternalCursor {
                token: row.get(0)?,
                updated: row.get(1)?,
            })
        },
    )
}

/// Records the initial empty baseline timestamp for `(connection, container)` when no cursor row
/// exists yet. Leaves `token` SQL `NULL` so `external_token` stays `None` until the first batch
/// cursor is saved, while persisting `updated = now` for subsequent `cursor_reset` lookback.
pub fn save_external_baseline(
    w: &mut W<'_>,
    ws: &str,
    connection: &str,
    container: &str,
    now: i64,
) -> Result<bool> {
    Ok(w.exec(
        Query::insert()
            .into_table("chan_cursors")
            .columns([
                "connection_id",
                "workspace_id",
                "container",
                "kind",
                "chat_id",
                "token",
                "created",
                "updated",
            ])
            .values_panic([
                connection.into(),
                ws.into(),
                container.into(),
                EXTERNAL.into(),
                container.into(),
                Option::<String>::None.into(),
                now.into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::columns(["connection_id", "container"])
                    .do_nothing()
                    .to_owned(),
            ),
    )? == 1)
}

/// Clears an expired external cursor token to `""` via compare-and-set on `expected_token`,
/// keeping `chan_cursors.updated` intact so interrupted or retried reconnects preserve the outage
/// start timestamp.
pub fn clear_external_token_preserving_updated(
    w: &mut W<'_>,
    connection: &str,
    container: &str,
    expected_token: &str,
) -> Result<bool> {
    Ok(w.exec(
        Query::update()
            .table("chan_cursors")
            .value("token", "")
            .and_where(Expr::col("connection_id").eq(connection))
            .and_where(Expr::col("container").eq(container))
            .and_where(Expr::col("kind").eq(EXTERNAL))
            .and_where(Expr::col("token").eq(expected_token)),
    )? == 1)
}

/// Advances the baseline `updated` timestamp monotonically after a gap/baseline backfill finishes,
/// rejecting the write if a live batch cursor token or newer timestamp already committed.
pub fn advance_external_baseline(
    w: &mut W<'_>,
    connection: &str,
    container: &str,
    expected_updated: i64,
    now: i64,
) -> Result<bool> {
    if now <= expected_updated {
        return Ok(false);
    }
    Ok(w.exec(
        Query::update()
            .table("chan_cursors")
            .value("updated", now)
            .and_where(Expr::col("connection_id").eq(connection))
            .and_where(Expr::col("container").eq(container))
            .and_where(Expr::col("kind").eq(EXTERNAL))
            .and_where(Expr::col("updated").eq(expected_updated))
            .and_where(Expr::col("token").is_null().or(Expr::col("token").eq(""))),
    )? == 1)
}

/// Reads the durable per-space reconciliation timestamp (milliseconds) recorded when the space
/// was last reconciled backward against the provider's history API.
pub fn space_reconciled_at(
    r: &mut impl Read,
    connection: &str,
    space_id: &str,
) -> Result<Option<i64>> {
    let container = space_sync_container(space_id);
    Ok(r.one(
        Query::select()
            .column(Column::Polled)
            .from("chan_cursors")
            .and_where(Expr::col("connection_id").eq(connection))
            .and_where(Expr::col("container").eq(container))
            .and_where(Expr::col("kind").eq(SPACE_SYNC)),
        |row| row.get::<Option<i64>>(0),
    )?
    .flatten())
}

/// Persists a monotonic per-space reconciliation timestamp in `chan_cursors` (`kind = 'sync'`)
/// without modifying external stream cursors or introducing schema migrations. Returns `true`
/// when the row was inserted or `polled` advanced.
pub fn save_space_reconciled_at(
    w: &mut W<'_>,
    ws: &str,
    connection: &str,
    space_id: &str,
    reconciled_at: i64,
    now: i64,
) -> Result<bool> {
    let container = space_sync_container(space_id);
    Ok(w.exec(
        Query::insert()
            .into_table("chan_cursors")
            .columns([
                "connection_id",
                "workspace_id",
                "container",
                "kind",
                "chat_id",
                "polled",
                "created",
                "updated",
            ])
            .values_panic([
                connection.into(),
                ws.into(),
                container.into(),
                SPACE_SYNC.into(),
                space_id.into(),
                reconciled_at.into(),
                now.into(),
                now.into(),
            ])
            .on_conflict(
                OnConflict::columns(["connection_id", "container"])
                    .update_columns(["polled", "updated"])
                    .action_and_where(
                        Expr::col(("chan_cursors", "kind")).eq(SPACE_SYNC).and(
                            Expr::col(("chan_cursors", "polled"))
                                .is_null()
                                .or(Expr::cust("excluded.polled > chan_cursors.polled")),
                        ),
                    )
                    .to_owned(),
            ),
    )? == 1)
}

/// Removes the durable per-space reconciliation marker for `(connection, space_id)`.
pub fn clear_space_reconciled_at(w: &mut W<'_>, connection: &str, space_id: &str) -> Result<()> {
    let container = space_sync_container(space_id);
    w.exec(
        Query::delete()
            .from_table("chan_cursors")
            .and_where(Expr::col("connection_id").eq(connection))
            .and_where(Expr::col("container").eq(container))
            .and_where(Expr::col("kind").eq(SPACE_SYNC)),
    )?;
    Ok(())
}

pub(crate) fn remove_connection(w: &mut W<'_>, connection: &str) -> Result<()> {
    w.exec(
        Query::delete()
            .from_table("chan_cursors")
            .and_where(Expr::col("connection_id").eq(connection)),
    )?;
    Ok(())
}

#[cfg(feature = "testkit")]
pub fn count(r: &mut impl Read, connection: &str) -> Result<i64> {
    Ok(r.one(
        Query::select()
            .expr(Expr::cust("count(*)"))
            .from("chan_cursors")
            .and_where(Expr::col("connection_id").eq(connection)),
        |row| row.get(0),
    )?
    .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NoPublisher, Store, WS};

    fn seed_connection(store: &Store, conn_id: &str) {
        store
            .write(|w| {
                w.exec(
                    Query::insert()
                        .into_table("parties")
                        .columns([
                            "id",
                            "workspace_id",
                            "type",
                            "name",
                            "created_by",
                            "created",
                            "updated",
                        ])
                        .values_panic([
                            "pty_test".into(),
                            WS.into(),
                            "bot".into(),
                            "Bot".into(),
                            "owner".into(),
                            1_i64.into(),
                            1_i64.into(),
                        ]),
                )?;
                w.exec(
                    Query::insert()
                        .into_table("accounts")
                        .columns([
                            "id",
                            "workspace_id",
                            "system_id",
                            "family",
                            "party_id",
                            "kind",
                            "handle",
                            "handle_display",
                            "source",
                            "created",
                            "updated",
                        ])
                        .values_panic([
                            "acc_test".into(),
                            WS.into(),
                            "ext_ws".into(),
                            "ext_ws".into(),
                            "pty_test".into(),
                            "app_bot".into(),
                            "bot_test".into(),
                            "bot_test".into(),
                            "connect".into(),
                            1_i64.into(),
                            1_i64.into(),
                        ]),
                )?;
                w.exec(
                    Query::insert()
                        .into_table("connections")
                        .columns([
                            "id",
                            "workspace_id",
                            "account_id",
                            "adapter",
                            "auth",
                            "created_by",
                            "created",
                            "updated",
                        ])
                        .values_panic([
                            conn_id.into(),
                            WS.into(),
                            "acc_test".into(),
                            "ext_ws".into(),
                            "none".into(),
                            "owner".into(),
                            1_i64.into(),
                            1_i64.into(),
                        ]),
                )?;
                Ok::<_, crate::StoreError>(())
            })
            .unwrap();
    }

    #[test]
    fn external_baseline_and_cas_cursor_helpers_preserve_timestamps_and_token_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let conn = "con_cursor_test";
        let container = "channel_v2_stream";
        seed_connection(&store, conn);

        let inserted = store
            .write(|w| save_external_baseline(w, WS, conn, container, 1_000))
            .unwrap();
        assert!(inserted);
        assert_eq!(
            store.read(|r| external_token(r, conn, container)).unwrap(),
            None,
            "baseline row must leave external_token() == None"
        );
        assert_eq!(
            store.read(|r| external_cursor(r, conn, container)).unwrap(),
            Some(ExternalCursor {
                token: None,
                updated: 1_000,
            })
        );

        // Second baseline insert does not overwrite existing row.
        assert!(
            !store
                .write(|w| save_external_baseline(w, WS, conn, container, 2_000))
                .unwrap()
        );
        // Baseline advance CAS checks expected_updated and monotonic clock.
        assert!(
            !store
                .write(|w| advance_external_baseline(w, conn, container, 999, 2_500))
                .unwrap()
        );
        assert!(
            !store
                .write(|w| advance_external_baseline(w, conn, container, 1_000, 1_000))
                .unwrap()
        );
        assert!(
            store
                .write(|w| advance_external_baseline(w, conn, container, 1_000, 2_500))
                .unwrap()
        );
        assert_eq!(
            store.read(|r| external_cursor(r, conn, container)).unwrap(),
            Some(ExternalCursor {
                token: None,
                updated: 2_500,
            })
        );

        // Live batch persists token + updated, and advance_external_baseline must refuse non-empty tokens.
        assert!(
            store
                .write(|w| save_external_token(w, WS, conn, container, "cur_1", 5_000))
                .unwrap()
        );
        assert!(
            !store
                .write(|w| advance_external_baseline(w, conn, container, 5_000, 6_000))
                .unwrap()
        );

        // Clearing an expired token requires exact expected_token match and preserves updated = 5_000.
        assert!(
            !store
                .write(|w| clear_external_token_preserving_updated(w, conn, container, "wrong"))
                .unwrap()
        );
        assert!(
            store
                .write(|w| clear_external_token_preserving_updated(w, conn, container, "cur_1"))
                .unwrap()
        );
        assert_eq!(
            store.read(|r| external_token(r, conn, container)).unwrap(),
            Some(String::new())
        );
        assert_eq!(
            store.read(|r| external_cursor(r, conn, container)).unwrap(),
            Some(ExternalCursor {
                token: Some(String::new()),
                updated: 5_000,
            })
        );
        assert!(
            store
                .write(|w| advance_external_baseline(w, conn, container, 5_000, 9_000))
                .unwrap()
        );
        assert_eq!(
            store
                .read(|r| external_cursor(r, conn, container))
                .unwrap()
                .map(|c| c.updated),
            Some(9_000)
        );
    }

    #[test]
    fn space_reconciled_at_is_monotonic_and_isolated_from_external_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let conn = "con_sync_marker_test";
        let space_id = "spc_marker_1";
        let ext_container = "channel_v2_stream";
        seed_connection(&store, conn);

        store
            .write(|w| save_external_token(w, WS, conn, ext_container, "cur_ext", 1_000))
            .unwrap();
        assert_eq!(
            store
                .read(|r| space_reconciled_at(r, conn, space_id))
                .unwrap(),
            None
        );

        assert!(
            store
                .write(|w| save_space_reconciled_at(w, WS, conn, space_id, 2_000, 2_000))
                .unwrap()
        );
        assert_eq!(
            store
                .read(|r| space_reconciled_at(r, conn, space_id))
                .unwrap(),
            Some(2_000)
        );

        // Older or equal timestamps must not overwrite the marker.
        assert!(
            !store
                .write(|w| save_space_reconciled_at(w, WS, conn, space_id, 1_500, 2_100))
                .unwrap()
        );
        assert!(
            !store
                .write(|w| save_space_reconciled_at(w, WS, conn, space_id, 2_000, 2_200))
                .unwrap()
        );
        assert_eq!(
            store
                .read(|r| space_reconciled_at(r, conn, space_id))
                .unwrap(),
            Some(2_000)
        );

        // Newer timestamp advances monotonically without disturbing external cursors.
        assert!(
            store
                .write(|w| save_space_reconciled_at(w, WS, conn, space_id, 3_500, 3_500))
                .unwrap()
        );
        assert_eq!(
            store
                .read(|r| space_reconciled_at(r, conn, space_id))
                .unwrap(),
            Some(3_500)
        );
        assert_eq!(
            store
                .read(|r| external_cursor(r, conn, ext_container))
                .unwrap(),
            Some(ExternalCursor {
                token: Some("cur_ext".to_owned()),
                updated: 1_000,
            })
        );

        store
            .write(|w| clear_space_reconciled_at(w, conn, space_id))
            .unwrap();
        assert_eq!(
            store
                .read(|r| space_reconciled_at(r, conn, space_id))
                .unwrap(),
            None
        );
    }
}
