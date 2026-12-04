//! Migration 035: every index it adds is the one SQLite picks for the query it was added for. The
//! query texts are the production ones from the cited call sites (long column lists shortened to a
//! few columns, which does not change the plan's access path), checked with EXPLAIN QUERY PLAN on a
//! fresh database.

use steve_store::testkit::SqliteFixtures;
mod common;

use common::*;
use rusqlite::Connection;

/// The `detail` lines of the query plan.
fn plan(c: &Connection, sql: &str) -> Vec<String> {
    let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    // parameters stay unbound (NULL): the plan does not depend on their values
    let mut rows = st.raw_query();
    let mut out = Vec::new();
    while let Some(r) = rows.next().unwrap() {
        out.push(r.get::<_, String>(3).unwrap());
    }
    out
}

/// Whether a plan line reads through `index` ("USING INDEX x (...)" or "USING COVERING INDEX x").
fn uses(plan: &[String], index: &str) -> bool {
    let want = format!("INDEX {index}");
    plan.iter().any(|d| {
        d.split(" (")
            .next()
            .is_some_and(|head| head.ends_with(&want))
    })
}

/// `(index, where the query lives, query)`.
const CASES: &[(&str, &str, &str)] = &[
    // ---------------------------------------------------------------- channels
    (
        "chan_messages_outbox",
        "steve-channels outbound.rs send_due",
        "SELECT m.id, d.id, d.result FROM chan_messages m JOIN decisions d ON d.id = m.decision_id
          WHERE m.direction = 'out' AND m.status = 'pending' AND (m.sent IS NULL OR m.sent < ?)
            AND d.status = 'resolved' AND d.subject_type = ? AND d.subject_id = m.id
          ORDER BY m.created LIMIT 50",
    ),
    (
        "chan_messages_outbox",
        "steve-channels outbound.rs resume_direct",
        "SELECT m.id, m.created, s.first_at FROM chan_messages m JOIN chan_send_state s ON s.message_id = m.id
          WHERE m.direction = 'out' AND m.status = 'pending' AND m.decision_id IS NULL
            AND ((m.sent IS NULL AND m.created < ?1) OR m.sent < ?2)
          ORDER BY m.created LIMIT 50",
    ),
    (
        "chan_messages_outbox",
        "steve-channels outbound.rs settle_unknown",
        "SELECT m.id, c.adapter, s.first_at FROM chan_messages m
           JOIN spaces sp ON sp.id = m.space_id JOIN connections c ON c.id = sp.connection_id
           LEFT JOIN chan_send_state s ON s.message_id = m.id
          WHERE m.direction = 'out' AND m.status = 'unknown'
            AND NOT EXISTS (SELECT 1 FROM decisions d WHERE d.subject_type = ?1
                              AND d.subject_id = m.id AND d.status = 'open')
          ORDER BY m.created LIMIT 50",
    ),
    (
        "decisions_subject",
        "steve-channels outbound.rs settle_unknown (open card probe)",
        "SELECT m.id, c.adapter, s.first_at FROM chan_messages m
           JOIN spaces sp ON sp.id = m.space_id JOIN connections c ON c.id = sp.connection_id
           LEFT JOIN chan_send_state s ON s.message_id = m.id
          WHERE m.direction = 'out' AND m.status = 'unknown'
            AND NOT EXISTS (SELECT 1 FROM decisions d WHERE d.subject_type = ?1
                              AND d.subject_id = m.id AND d.status = 'open')
          ORDER BY m.created LIMIT 50",
    ),
    (
        "chan_messages_space_created",
        "steve-channels messages.rs page",
        "SELECT m.id, m.text FROM chan_messages m LEFT JOIN accounts a ON a.id = m.sender_account_id
            LEFT JOIN parties p ON p.id = m.sender_party_id WHERE m.space_id = ?1 AND (?2 IS NULL OR m.created < ?2)
          ORDER BY m.created DESC, m.id DESC LIMIT ?3",
    ),
    (
        "chan_messages_space_created",
        "steve-channels messages.rs context_before",
        "SELECT coalesce(nullif(a.display_name, ''), a.handle_display, p.name, ''), m.text
           FROM chan_messages m LEFT JOIN accounts a ON a.id = m.sender_account_id
           LEFT JOIN parties p ON p.id = m.sender_party_id
          WHERE m.space_id = ?1 AND m.id <> ?2 AND m.text IS NOT NULL AND m.text <> '' AND m.status IN ('received', 'sent')
            AND m.created <= (SELECT created FROM chan_messages WHERE id = ?2)
          ORDER BY m.created DESC, m.id DESC LIMIT ?3",
    ),
    (
        "chan_messages_space_created",
        "steve-channels context.rs load (before the message)",
        "SELECT m.id, m.created, m.text FROM chan_messages m LEFT JOIN accounts a ON a.id = m.sender_account_id
           LEFT JOIN parties p ON p.id = m.sender_party_id LEFT JOIN personas pe ON pe.id = m.persona_id
          WHERE m.space_id = ?1 AND m.id <> ?2 AND m.status IN ('received', 'sent') AND m.text IS NOT NULL
            AND (m.text <> '' OR coalesce(json_array_length(m.attachments), 0) > 0) AND m.created <= ?3
          ORDER BY m.created DESC, m.id DESC LIMIT ?4",
    ),
    (
        "chan_messages_sender",
        "steve-channels voice.rs read_pool (your messages)",
        "WITH RECURSIVE mine(id) AS (
       SELECT p.id FROM parties p JOIN workspace_members wm
           ON wm.user_id = p.user_id AND wm.workspace_id = ?1 AND wm.role = 'owner'
        WHERE p.workspace_id = ?1
       UNION SELECT a.party_id FROM spaces s JOIN connections c ON c.id = s.connection_id
           JOIN accounts a ON a.id = c.account_id
           JOIN channel_settings cs ON cs.connection_id = c.id AND cs.mode = 'self'
        WHERE s.id = ?2
       UNION SELECT p.id FROM parties p JOIN mine ON p.merged_into = mine.id
     ), my_accounts(id) AS (SELECT a.id FROM accounts a WHERE a.party_id IN (SELECT id FROM mine))
     SELECT m.id, m.text, p.id, e.payload
  FROM chan_messages m JOIN spaces s ON s.id = m.space_id
  LEFT JOIN chan_messages p ON p.id = (
       SELECT q.id FROM chan_messages q WHERE q.space_id = m.space_id
          AND (q.created < m.created OR (q.created = m.created AND q.id < m.id))
        ORDER BY q.created DESC, q.id DESC LIMIT 1)
  LEFT JOIN ext_events e ON e.id = p.event_id
 WHERE m.workspace_id = ?1 AND m.sender_party_id IN (SELECT id FROM mine)
   AND s.connection_id = ?3 AND m.direction = 'in' AND m.status IN ('received', 'sent')
   AND m.created < ?4 AND m.text IS NOT NULL AND m.text <> ''
 ORDER BY m.created DESC, m.id DESC LIMIT ?5",
    ),
    (
        "chan_messages_space_created",
        "steve-channels voice.rs read_pool (the message before each)",
        "WITH RECURSIVE mine(id) AS (
       SELECT p.id FROM parties p JOIN workspace_members wm
           ON wm.user_id = p.user_id AND wm.workspace_id = ?1 AND wm.role = 'owner'
        WHERE p.workspace_id = ?1
       UNION SELECT a.party_id FROM spaces s JOIN connections c ON c.id = s.connection_id
           JOIN accounts a ON a.id = c.account_id
           JOIN channel_settings cs ON cs.connection_id = c.id AND cs.mode = 'self'
        WHERE s.id = ?2
       UNION SELECT p.id FROM parties p JOIN mine ON p.merged_into = mine.id
     ), my_accounts(id) AS (SELECT a.id FROM accounts a WHERE a.party_id IN (SELECT id FROM mine))
     SELECT m.id, m.text, p.id, e.payload
  FROM chan_messages m JOIN spaces s ON s.id = m.space_id
  LEFT JOIN chan_messages p ON p.id = (
       SELECT q.id FROM chan_messages q WHERE q.space_id = m.space_id
          AND (q.created < m.created OR (q.created = m.created AND q.id < m.id))
        ORDER BY q.created DESC, q.id DESC LIMIT 1)
  LEFT JOIN ext_events e ON e.id = p.event_id
 WHERE m.workspace_id = ?1 AND m.sender_party_id IN (SELECT id FROM mine)
   AND s.connection_id = ?3 AND m.direction = 'in' AND m.status IN ('received', 'sent')
   AND m.created < ?4 AND m.text IS NOT NULL AND m.text <> ''
 ORDER BY m.created DESC, m.id DESC LIMIT ?5",
    ),
    (
        "decisions_chan_open",
        "steve-channels outbound.rs stale_cards (097)",
        "SELECT d.id, d.workspace_id, d.kind, d.subject_id, m.space_id, d.created
           FROM decisions d INDEXED BY decisions_chan_open
           JOIN chan_messages m ON m.id = d.subject_id
           JOIN spaces s ON s.id = m.space_id
           JOIN channel_settings cs ON cs.connection_id = s.connection_id AND cs.workspace_id = d.workspace_id
          WHERE d.subject_type = 'chan_message' AND d.status = 'open'
            AND cs.mode = 'self' AND cs.card_ttl_h IS NOT NULL
            AND d.created < ?1 - cs.card_ttl_h * 3600000
            AND ((d.kind = 'ask' AND m.direction = 'in')
              OR (d.kind = 'approve' AND m.direction = 'out' AND m.status = 'draft' AND m.reply_to IS NOT NULL
                  AND m.on_behalf = 'none' AND m.persona_id IS NULL))
            AND substr(d.question, 1, length(?2)) <> ?2
            AND instr(d.question, ?3) = 0 AND instr(d.question, ?4) = 0
            AND (d.created > ?5 OR (d.created = ?5 AND d.id > ?6))
          ORDER BY d.created, d.id LIMIT ?7",
    ),
    (
        "decisions_chan_answered",
        "steve-channels outbound.rs drafts_chosen (097)",
        "SELECT workspace_id, id, subject_id, draft, coalesce(json_extract(result, '$.by'), 'steve')
           FROM decisions INDEXED BY decisions_chan_answered
          WHERE subject_type = 'chan_message' AND kind = 'ask' AND status = 'resolved' AND resolved >= ?
            AND json_extract(result, '$.choice') = ? AND json_extract(result, '$.composed') IS NULL
          ORDER BY resolved LIMIT 20",
    ),
    (
        "decisions_chan_answered",
        "steve-channels outbound.rs instructions_asked (097)",
        "SELECT workspace_id, id, subject_id, coalesce(json_extract(result, '$.text'), '')
           FROM decisions INDEXED BY decisions_chan_answered
          WHERE subject_type = 'chan_message' AND kind = 'ask' AND status = 'resolved' AND resolved >= ?
            AND json_extract(result, '$.choice') = ? AND json_extract(result, '$.composed') IS NULL
          ORDER BY resolved LIMIT 20",
    ),
    (
        "chan_messages_space_created",
        "steve-channels inbound.rs answered_since_people",
        "WITH people AS (
           SELECT coalesce(max(h.created), 0) AS at FROM chan_messages h
            WHERE h.space_id = ?1 AND h.direction = 'in' AND h.sender_account_id IS NOT NULL
              AND h.sender_account_id NOT IN (SELECT account_id FROM space_members WHERE space_id = ?1 AND role = 'bot')
              AND h.sender_account_id NOT IN (SELECT id FROM accounts WHERE kind = 'app_bot')
         ), first_bot AS (
           SELECT min(b.created) AS at FROM chan_messages b, people
            WHERE b.space_id = ?1 AND b.direction = 'in' AND b.sender_account_id = ?2 AND b.created > people.at
         )
         SELECT EXISTS(
           SELECT 1 FROM chan_messages o, first_bot
            WHERE o.space_id = ?1 AND o.direction = 'out' AND o.status IN ('sent', 'recalled')
              AND first_bot.at IS NOT NULL AND coalesce(o.sent, o.created) >= first_bot.at)",
    ),
    (
        "spaces_ext",
        "steve-channels spaces.rs find",
        "SELECT s.id FROM spaces s WHERE s.workspace_id = ?1 AND s.external_id = ?2 ORDER BY s.created, s.id",
    ),
    (
        "spaces_ext",
        "steve-channels messages.rs our_echo",
        "SELECT m.id, m.space_id, coalesce(m.text, '') FROM chan_messages m JOIN spaces s ON s.id = m.space_id
          WHERE s.workspace_id = ?1 AND s.external_id = ?2 AND m.direction = 'out'
            AND m.status IN ('pending', 'sent', 'unknown') AND m.external_id IS NULL AND coalesce(m.sent, m.created) >= ?3
          ORDER BY m.created DESC, m.id",
    ),
    (
        "account_handles_handle",
        "steve-channels inbound.rs handle_known",
        "SELECT EXISTS (SELECT 1 FROM account_handles WHERE workspace_id = ? AND handle = ?)",
    ),
    (
        "reply_basis_msg",
        "steve-store contract/channel_spaces/cleanup.rs delete",
        "DELETE FROM reply_basis WHERE message_id IN (SELECT value FROM json_each(?))",
    ),
    // ---------------------------------------------------------------- decisions
    (
        "decisions_created_item",
        "steve-store repo/stats.rs refresh_pending",
        "SELECT EXISTS(SELECT 1 FROM item_stats WHERE dirty = 1) OR (?1 > 0 AND (
           EXISTS(SELECT 1 FROM decisions WHERE item_id IS NOT NULL AND created >= ?1)
           OR EXISTS(SELECT 1 FROM decisions WHERE item_id IS NOT NULL AND resolved >= ?1)))",
    ),
    (
        "decisions_resolved_item",
        "steve-store repo/stats.rs refresh_pending",
        "SELECT EXISTS(SELECT 1 FROM item_stats WHERE dirty = 1) OR (?1 > 0 AND (
           EXISTS(SELECT 1 FROM decisions WHERE item_id IS NOT NULL AND created >= ?1)
           OR EXISTS(SELECT 1 FROM decisions WHERE item_id IS NOT NULL AND resolved >= ?1)))",
    ),
    // ---------------------------------------------------------------- flows
    (
        "flow_runs_flow_started",
        "steve-flow flows.rs summary",
        "SELECT count(CASE WHEN started >= ? THEN 1 END), max(started) FROM flow_runs WHERE flow_id = ? AND dry_run = 0 AND status != 'skipped'",
    ),
    (
        "flow_runs_flow_started",
        "steve-flow runs.rs active_exists",
        "SELECT EXISTS (SELECT 1 FROM flow_runs WHERE flow_id = ? AND status IN ('running', 'waiting'))",
    ),
    (
        "flow_runs_flow_started",
        "steve-flow runs.rs page_of",
        "SELECT * FROM flow_runs WHERE flow_id = ?1 AND started < ?2 AND (?4 IS NULL OR dry_run = ?4)
           ORDER BY started DESC, rowid DESC LIMIT ?3",
    ),
    (
        "flow_runs_event",
        "steve-flow signals.rs detail",
        "SELECT id FROM flow_runs WHERE event_id = ? AND dry_run = 0 ORDER BY started, rowid",
    ),
    (
        "ext_events_conn_type",
        "steve-flow sources.rs stored_24h",
        "SELECT COUNT(*) FROM ext_events WHERE connection_id = ? AND type = ? AND received >= ?",
    ),
    // ---------------------------------------------------------------- mail, GitHub, vault
    (
        "mail_messages_conn_mid",
        "steve-mail repo.rs is_mine",
        "SELECT 1 FROM mail_messages WHERE connection_id = ? AND message_id = ? AND direction = 'out' LIMIT 1",
    ),
    (
        "mail_messages_conn_mid",
        "steve-mail repo.rs (message without Message-ID)",
        "SELECT id FROM mail_messages WHERE connection_id = ? AND message_id IS NULL
            AND from_addr = ? AND date = ? AND subject = ? LIMIT 1",
    ),
    (
        "mail_messages_expire",
        "steve-mail repo.rs expired",
        "SELECT id, raw_path FROM mail_messages WHERE workspace_id = ? AND date < ? AND purged IS NULL
          ORDER BY date LIMIT ?",
    ),
    (
        "mail_drafts_thread",
        "steve-mail threads.rs brief",
        "SELECT id, status FROM mail_drafts WHERE thread_id = ? AND status NOT IN ('sent', 'discarded') ORDER BY updated DESC, rowid DESC LIMIT 1",
    ),
    (
        "mail_drafts_thread",
        "steve-mail repo.rs thread_drafts",
        "SELECT id FROM mail_drafts WHERE thread_id = ? AND status != 'discarded' ORDER BY created, rowid",
    ),
    (
        "gh_deliveries_pending",
        "steve-github repo.rs received_deliveries",
        "SELECT d.delivery_id, d.event, i.source, i.payload
           FROM gh_deliveries d JOIN gh_delivery_inputs i ON i.delivery_id = d.delivery_id
          WHERE d.status = 'received' AND i.next_at <= ?
          ORDER BY d.received, d.rowid LIMIT ?",
    ),
    (
        "secret_uses_status",
        "steve-modules vault/use_repo.rs uses_in",
        "SELECT u.id FROM secret_uses u WHERE u.status = ? AND u.created < ? ORDER BY u.created, u.id",
    ),
    (
        "secret_uses_created",
        "steve-modules vault/use_repo.rs delete_uses_before",
        "DELETE FROM secret_uses WHERE created < ?",
    ),
    // ---------------------------------------------------------------- sessions, stats
    (
        "sessions_token",
        "steve-store repo/sessions.rs by_token",
        "SELECT * FROM sessions WHERE token_hash = ? AND status <> 'ended'",
    ),
    (
        "sessions_ws_updated",
        "steve-store repo/sessions.rs list(Some)",
        "SELECT * FROM sessions WHERE workspace_id = ? ORDER BY updated DESC LIMIT 300",
    ),
    (
        "sessions_updated",
        "steve-store repo/sessions.rs list(None)",
        "SELECT * FROM sessions ORDER BY updated DESC LIMIT 1000",
    ),
    (
        "thread_reply_tasks_token",
        "steve-store contract/thread.rs active_task_by_token",
        "SELECT * FROM thread_reply_tasks WHERE token_hash = ? AND status = 'claimed' AND cancel_requested_at IS NULL",
    ),
    (
        "thread_reply_tasks_head",
        "steve-store contract/thread.rs claim_head",
        "SELECT * FROM thread_reply_tasks WHERE workspace_id = ? AND space = ? AND status IN ('queued', 'claimed') ORDER BY input_seq ASC LIMIT 1",
    ),
    (
        "thread_reply_receipts_resume",
        "steve-store contract/thread.rs last_resumable_receipt",
        "SELECT * FROM thread_reply_receipts WHERE workspace_id = ? AND space = ? AND outcome = 'answered' AND harness_session IS NOT NULL ORDER BY committed_at DESC LIMIT 1",
    ),
    (
        "thread_notices_host",
        "steve-store contract/thread.rs close_notice",
        "SELECT id, host_message_id FROM thread_notices WHERE workspace_id = ? AND host_message_id = ? AND host_message_id IS NOT NULL",
    ),
    (
        "agent_turns_session",
        "steve-stats backfill.rs",
        "SELECT MIN(started) FROM agent_turns WHERE session_id = ? AND backfill = 0",
    ),
    (
        "agent_turns_session",
        "steve-stats views.rs",
        "SELECT COUNT(*) FROM agent_turns WHERE session_id = ? AND attempt = 0",
    ),
    // ---------------------------------------------------------------- items
    (
        "audit_target",
        "steve-knowledge context.rs item_user",
        "SELECT a.actor FROM audit a JOIN workspace_members w ON w.workspace_id = a.workspace_id AND w.user_id = a.actor
          WHERE a.workspace_id = ? AND a.action = 'item.create' AND a.target = ? ORDER BY a.id LIMIT 1",
    ),
    (
        "audit_target",
        "steve-stats backfill.rs",
        "SELECT ts, actor, action FROM audit WHERE target = ? AND action IN ('item.drop', 'item.pause') ORDER BY ts",
    ),
    (
        "revisions_object",
        "steve-store repo/items.rs plan_rounds",
        "SELECT version, patch, created FROM revisions WHERE object_type = 'item_plan' AND object_id = ? ORDER BY version",
    ),
    (
        "revisions_object",
        "steve-store repo/items.rs add_plan_round",
        "SELECT MAX(version) FROM revisions WHERE object_type = 'item_plan' AND object_id = ?",
    ),
    (
        "revisions_object",
        "steve-store base/mod.rs revisions",
        "SELECT version, patch, author, created FROM revisions WHERE workspace_id = ? AND object_type = ? AND object_id = ? ORDER BY id DESC",
    ),
    (
        "artifacts_item",
        "steve-store repo/items.rs Artifacts::list",
        "SELECT * FROM artifacts WHERE item_id = ? ORDER BY created, rowid",
    ),
    (
        "artifacts_item",
        "steve-store repo/items.rs Artifacts::roles",
        "SELECT r.artifact_id, r.role FROM artifact_roles r JOIN artifacts a ON a.id = r.artifact_id WHERE a.item_id = ? ORDER BY a.created, a.rowid",
    ),
    (
        "item_tags_tag",
        "steve-core repo/mod.rs tag_used",
        "SELECT (SELECT count(*) FROM item_tags WHERE tag_id = ?1) + (SELECT count(*) FROM entity_tags WHERE tag_id = ?1)",
    ),
    (
        "item_tags_tag",
        "steve-store repo/catalog.rs tag counts",
        "SELECT t.id, count(it.item_id) n FROM tags t LEFT JOIN item_tags it ON it.tag_id = t.id WHERE t.workspace_id = ? GROUP BY t.id",
    ),
    (
        "item_tags_tag",
        "steve-store repo/catalog.rs remove",
        "DELETE FROM item_tags WHERE tag_id = ?",
    ),
    (
        "item_deps_dep",
        "steve-store repo/items.rs dependents",
        "SELECT item_id FROM item_deps WHERE dep_id = ?",
    ),
    (
        "runtime_turns_session",
        "steve-store repo/sessions.rs latest_turn",
        "SELECT turn_id FROM runtime_turns WHERE session_id=? ORDER BY created DESC,rowid DESC LIMIT 1",
    ),
];

#[test]
fn each_new_index_serves_its_query() {
    let t = fresh();
    t.store
        .fixture_write(|c| {
            let mut wrong = Vec::new();
            for (index, at, sql) in CASES {
                let p = plan(c, sql);
                if !uses(&p, index) {
                    wrong.push(format!("{index} ({at}): {p:?}"));
                }
            }
            assert!(
                wrong.is_empty(),
                "not using the index:\n{}",
                wrong.join("\n")
            );
            Ok(())
        })
        .unwrap();
}

/// Queries whose best plan depends on the data: on an empty table the planner prefers another path,
/// so these are checked after ANALYZE on a database shaped like a real one (`PRAGMA optimize` at open
/// and hourly keeps those statistics).
const ANALYZED: &[(&str, &str, &str)] = &[
    (
        "timeline_me_ts",
        "steve-stats metrics.rs (the user's messages)",
        "SELECT COUNT(*) FROM timeline t JOIN items i ON i.id = t.item_id
         WHERE i.workspace_id = ?1 AND t.kind = 'me' AND t.actor = 'me' AND t.ts >= ?2 AND t.ts < ?3 AND (?4 IS NULL OR i.project_id = ?4) AND (?5 IS NULL OR i.bot_id = ?5)",
    ),
];

#[test]
fn indexes_that_need_statistics_serve_their_query_once_analyzed() {
    let t = fresh();
    t.store
        .fixture_write(|c| {
            // one workspace, many items, many timeline rows per item and few of them the user's own
            for i in 0..200 {
                c.execute(
                    "INSERT INTO items(id, workspace_id, no, title, phase, created, updated) VALUES (?1, 'default', ?2, 't', 'active', 1, 1)",
                    rusqlite::params![format!("ST-{i}"), i],
                )?;
                for j in 0..50 {
                    let (actor, kind) = if j == 0 { ("me", "me") } else { ("steve", "event") };
                    c.execute(
                        "INSERT INTO timeline (item_id, ts, actor, kind, text) VALUES (?, ?, ?, ?, '')",
                        rusqlite::params![format!("ST-{i}"), i * 100 + j, actor, kind],
                    )?;
                }
            }
            c.execute_batch("ANALYZE")?;
            for (index, at, sql) in ANALYZED {
                let p = plan(c, sql);
                assert!(uses(&p, index), "{index} ({at}): {p:?}");
            }
            Ok(())
        })
        .unwrap();
}

/// Indexes of 035 whose query is gone (the migration itself is frozen); a later migration drops them.
const UNQUERIED: &[&str] = &[
    // the boot repair of Codex turns recorded without tokens
    "usage_turn",
    // these two indexes are removed with their table by the native approval migration
    "yolo_actions_window",
    "yolo_actions_decision",
    // retired with thread_runs by migration 125
    "thread_runs_token",
];

#[test]
fn every_index_of_035_has_a_query() {
    let names: Vec<&str> = steve_store::db::MIGRATIONS[34]
        .lines()
        .filter_map(|l| l.strip_prefix("CREATE INDEX IF NOT EXISTS "))
        .map(|l| l.split_whitespace().next().unwrap())
        .collect();
    assert!(!names.is_empty());
    for n in names {
        assert!(
            CASES.iter().chain(ANALYZED).any(|(i, _, _)| *i == n) || UNQUERIED.contains(&n),
            "{n} has no query in CASES"
        );
    }
}

const PRESENCE_MINE_CTE: &str = "WITH RECURSIVE mine(id) AS (
       SELECT p.id FROM parties p JOIN workspace_members wm
           ON wm.user_id = p.user_id AND wm.workspace_id = ?1 AND wm.role = 'owner'
        WHERE p.workspace_id = ?1 AND p.user_id IS NOT NULL
       UNION SELECT a.party_id FROM spaces s JOIN connections c ON c.id = s.connection_id
           JOIN accounts a ON a.id = c.account_id
           JOIN channel_settings cs ON cs.connection_id = c.id AND cs.mode = 'self'
        WHERE s.id = ?2
       UNION SELECT p.id FROM parties p JOIN mine ON p.merged_into = mine.id
        WHERE p.merged_into IS NOT NULL
     ), my_accounts(id) AS MATERIALIZED (
       SELECT a.id FROM accounts a
        WHERE a.workspace_id = ?1 AND a.party_id IN (SELECT id FROM mine)
     )";

const PRESENCE_IS_MINE: &str = "(m.sender_party_id IN (SELECT id FROM mine)
    OR m.sender_account_id IN (SELECT id FROM my_accounts))";

fn assert_no_full_table_scan(label: &str, plan: &[String], tables: &[&str]) {
    for table in tables {
        let exact = format!("SCAN {table}");
        let prefix = format!("SCAN {table} ");
        assert!(
            !plan.iter().any(|line| {
                (line == &exact || line.starts_with(&prefix))
                    && !line.contains("USING INDEX")
                    && !line.contains("USING COVERING INDEX")
            }),
            "{label}: unexpected full table scan on {table}: {plan:#?}"
        );
    }
}

#[test]
fn presence_supersession_and_lines_use_indexes_without_table_scans() {
    let drafts_before = format!(
        "{PRESENCE_MINE_CTE}
         SELECT o.id, o.status, m.id FROM chan_messages o INDEXED BY chan_messages_space_out_pending
           CROSS JOIN chan_messages m
             ON m.space_id = o.space_id
            AND m.external_id = o.reply_to
            AND m.external_id IS NOT NULL
            AND m.direction = 'in'
          WHERE o.space_id = ?2 AND o.direction = 'out' AND o.status IN ('draft', 'failed')
            AND o.on_behalf = 'none' AND o.persona_id IS NULL
            AND o.sender_account_id IN (SELECT id FROM my_accounts)
            AND NOT {PRESENCE_IS_MINE} AND m.created < ?3
         UNION
         SELECT o.id, o.status, m.id FROM chan_messages o INDEXED BY chan_messages_space_out_pending
           CROSS JOIN chan_reply_sources rs ON rs.out_message_id = o.id
           CROSS JOIN chan_messages m
             ON m.id = rs.source_message_id
            AND m.space_id = o.space_id
            AND m.direction = 'in'
          WHERE o.space_id = ?2 AND o.direction = 'out' AND o.status IN ('draft', 'failed')
            AND o.on_behalf = 'none' AND o.persona_id IS NULL
            AND o.sender_account_id IN (SELECT id FROM my_accounts)
            AND NOT {PRESENCE_IS_MINE} AND m.created < ?3"
    );
    let asks_before = format!(
        "{PRESENCE_MINE_CTE}
         SELECT d.id, m.id FROM decisions d INDEXED BY decisions_open
           CROSS JOIN chan_messages m ON m.id = d.subject_id AND m.direction = 'in'
          WHERE d.workspace_id = ?1 AND d.subject_type = ?4 AND d.kind = 'ask'
            AND d.status = 'open' AND m.space_id = ?2 AND NOT {PRESENCE_IS_MINE} AND m.created < ?3"
    );
    let lines_sql = format!(
        "{PRESENCE_MINE_CTE}
         SELECT m.id, m.created, {PRESENCE_IS_MINE},
           (EXISTS (SELECT 1 FROM chan_messages o
                     WHERE o.space_id = m.space_id AND o.direction = 'out'
                       AND o.reply_to = m.external_id AND o.reply_to IS NOT NULL
                       AND o.status IN ('pending', 'sent', 'unknown', 'recalled')
                       AND o.on_behalf = 'none' AND o.persona_id IS NULL
                       AND o.sender_account_id IN (SELECT id FROM my_accounts))
            OR EXISTS (SELECT 1 FROM chan_reply_sources rs
                         CROSS JOIN chan_messages o ON o.id = rs.out_message_id
                        WHERE rs.source_message_id = m.id
                          AND o.space_id = m.space_id AND o.direction = 'out'
                          AND o.status IN ('pending', 'sent', 'unknown', 'recalled')
                          AND o.on_behalf = 'none' AND o.persona_id IS NULL
                          AND o.sender_account_id IN (SELECT id FROM my_accounts)))
           FROM chan_messages m
          WHERE m.space_id = ?2 AND m.direction = 'in' AND m.created >= ?3 AND m.created <= ?4
          ORDER BY m.created, m.rowid LIMIT ?5"
    );

    let t = fresh();
    t.store
        .fixture_write(|c| {
            let tables = ["chan_messages", "parties", "accounts", "decisions", "chan_reply_sources", "o", "m", "p", "a", "d", "rs"];
            let check = |stage: &str, c: &Connection| {
                let dp = plan(c, &drafts_before);
                assert!(uses(&dp, "parties_merged_into"), "{stage} drafts parties_merged_into: {dp:#?}");
                assert!(uses(&dp, "accounts_party"), "{stage} drafts accounts_party: {dp:#?}");
                assert!(uses(&dp, "chan_messages_space_out_pending"), "{stage} drafts out_pending: {dp:#?}");
                assert!(uses(&dp, "chan_messages_ext"), "{stage} drafts chan_messages_ext: {dp:#?}");
                assert!(
                    !uses(&dp, "chan_messages_space_created"),
                    "{stage} drafts must not scan all space messages: {dp:#?}"
                );
                assert!(
                    !uses(&dp, "chan_messages_space_out_reply_to"),
                    "{stage} drafts must use pending-only index, not all outbound replies: {dp:#?}"
                );
                assert_no_full_table_scan(&format!("{stage} drafts"), &dp, &tables);

                let ap = plan(c, &asks_before);
                assert!(uses(&ap, "parties_merged_into"), "{stage} asks parties_merged_into: {ap:#?}");
                assert!(uses(&ap, "accounts_party"), "{stage} asks accounts_party: {ap:#?}");
                assert!(uses(&ap, "decisions_open"), "{stage} asks decisions_open: {ap:#?}");
                assert!(
                    !uses(&ap, "chan_messages_space_created"),
                    "{stage} asks must not scan all space messages: {ap:#?}"
                );
                assert_no_full_table_scan(&format!("{stage} asks"), &ap, &tables);

                let lp = plan(c, &lines_sql);
                assert!(uses(&lp, "chan_messages_space_created"), "{stage} lines space_created: {lp:#?}");
                assert!(uses(&lp, "chan_messages_space_out_reply_to"), "{stage} lines out_reply_to: {lp:#?}");
                assert!(uses(&lp, "chan_reply_sources_source"), "{stage} lines reply_sources_source: {lp:#?}");
                assert_no_full_table_scan(&format!("{stage} lines"), &lp, &tables);
            };

            // 1. Fresh empty DB (before ANALYZE).
            check("empty", c);

            // 2. Production-shaped data (15k inbound rows, 100 parties/accounts, 11 drafts) + ANALYZE.
            c.execute(
                "INSERT INTO users(id, workspace_id, subject, name, role, created) VALUES ('u_owner', 'default', 'sub_owner', 'Owner', 'owner', 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO workspace_members(workspace_id, user_id, role, created) VALUES ('default', 'u_owner', 'owner', 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO parties(id, workspace_id, type, name, user_id, created_by, created, updated) VALUES ('p_owner', 'default', 'person', 'Owner', 'u_owner', 'u_owner', 1, 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES ('a_owner', 'default', 'sys', 'feishu_user', 'p_owner', 'personal', 'owner', 'owner', 'me', 1, 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO connections(id, workspace_id, account_id, adapter, auth, created_by, created, updated) VALUES ('c_self', 'default', 'a_owner', 'ext_ws', 'none', 'u_owner', 1, 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO channel_settings(connection_id, workspace_id, mode, rules, updated) VALUES ('c_self', 'default', 'self', '[]', 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated) VALUES ('spc_big', 'default', 'sys', 'c_self', 'group', 'ext_big', 'Big', 1, 1)",
                [],
            )?;
            for i in 0..100 {
                c.execute(
                    "INSERT INTO parties(id, workspace_id, type, name, created_by, created, updated) VALUES (?1, 'default', 'person', 'Other', 'u_owner', 1, 1)",
                    [format!("p_{i}")],
                )?;
                c.execute(
                    "INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES (?1, 'default', 'sys', 'feishu_user', ?2, 'personal', ?1, ?1, 'chat', 1, 1)",
                    [format!("a_{i}"), format!("p_{i}")],
                )?;
            }
            {
                let mut st = c.prepare(
                    "INSERT INTO chan_messages(id, workspace_id, space_id, external_id, direction, sender_account_id, sender_party_id, text, status, created) VALUES (?1, 'default', 'spc_big', ?2, 'in', 'a_0', 'p_0', 'msg', 'received', ?3)",
                )?;
                for i in 0..15_000_i64 {
                    st.execute(rusqlite::params![format!("cm_in_{i}"), format!("ext_{i}"), 1_000_000 + i])?;
                }
            }
            for i in 0..11_i64 {
                c.execute(
                    "INSERT INTO chan_messages(id, workspace_id, space_id, reply_to, direction, sender_account_id, on_behalf, text, status, created) VALUES (?1, 'default', 'spc_big', ?2, 'out', 'a_owner', 'none', 'draft', 'draft', ?3)",
                    rusqlite::params![format!("cm_out_{i}"), format!("ext_{i}"), 2_000_000 + i],
                )?;
                if i % 2 == 0 {
                    c.execute(
                        "INSERT INTO chan_reply_sources(out_message_id, source_message_id) VALUES (?1, ?2)",
                        rusqlite::params![format!("cm_out_{i}"), format!("cm_in_{i}")],
                    )?;
                }
            }
            c.execute_batch("ANALYZE")?;
            check("analyzed_15k", c);
            Ok(())
        })
        .unwrap();
}

/// Every retained index in the channel cleanup migration (#983) must map to a production query
/// and be chosen by SQLite both before and after `ANALYZE`.
const CLEANUP_INDEX_CASES: &[(&str, &str, &str)] = &[
    (
        "spaces_ws_account_left",
        "cleanup::selection::spaces(Account)",
        "SELECT s.id, s.name FROM spaces AS s
          WHERE s.workspace_id = ?1 AND s.connection_id IS NULL AND s.account_id IS NOT NULL AND s.account_id = ?2
            AND NOT EXISTS(SELECT 1 FROM space_identities AS i INNER JOIN connections AS c ON c.id = i.connection_id
                            WHERE i.space_id = s.id AND i.left_at IS NULL)
          ORDER BY s.id ASC",
    ),
    (
        "spaces_ws_account_left",
        "cleanup::selection::leftovers",
        "SELECT s.account_id, min(s.system_id), count(s.id) FROM spaces AS s
          WHERE s.workspace_id = ?1 AND s.connection_id IS NULL AND s.account_id IS NOT NULL
          GROUP BY s.workspace_id, s.account_id ORDER BY s.account_id ASC",
    ),
    (
        "ext_events_message_refs",
        "cleanup::selection::messages_for_spaces (ext_events work_item_id/decision_id)",
        "SELECT m.id FROM chan_messages AS m
          WHERE m.space_id IN (SELECT value FROM json_each(?1))
            AND EXISTS(SELECT 1 FROM ext_events AS e
                        WHERE e.message_id IS NOT NULL AND e.message_id = m.id AND e.work_item_id IS NOT NULL)",
    ),
    (
        "ext_events_decision",
        "cleanup::selection::decision_protected_messages (ext_events)",
        "SELECT id FROM chan_messages
          WHERE decision_id IS NOT NULL AND decision_id IN (SELECT value FROM json_each(?1))
         UNION
         SELECT message_id FROM ext_events
          WHERE decision_id IS NOT NULL AND decision_id IN (SELECT value FROM json_each(?1))
            AND message_id IS NOT NULL
         UNION
         SELECT subject_id FROM decisions
          WHERE id IN (SELECT value FROM json_each(?1)) AND subject_type = 'chan_message'",
    ),
    (
        "ext_events_actor_space",
        "cleanup::selection::contacts (OtherSignal)",
        "SELECT p.id, p.name FROM parties AS p
          WHERE p.id IN (SELECT value FROM json_each(?1)) AND p.type = 'contact'
            AND EXISTS(SELECT 1 FROM ext_events AS e
                        WHERE e.actor_party_id IS NOT NULL AND e.actor_party_id = p.id
                          AND (e.space_id IS NULL OR e.space_id NOT IN (SELECT value FROM json_each(?2))))
          ORDER BY p.id ASC",
    ),
    (
        "chan_messages_decision",
        "cleanup::selection::decision_protected_messages (chan_messages)",
        "SELECT id FROM chan_messages
          WHERE decision_id IS NOT NULL AND decision_id IN (SELECT value FROM json_each(?1))
         UNION
         SELECT message_id FROM ext_events
          WHERE decision_id IS NOT NULL AND decision_id IN (SELECT value FROM json_each(?1))
            AND message_id IS NOT NULL
         UNION
         SELECT subject_id FROM decisions
          WHERE id IN (SELECT value FROM json_each(?1)) AND subject_type = 'chan_message'",
    ),
    (
        "thread_dispatch_refs_reply",
        "cleanup::selection::messages_for_spaces (thread_dispatch_refs reply)",
        "SELECT m.id FROM chan_messages AS m
          WHERE m.space_id IN (SELECT value FROM json_each(?1))
            AND (EXISTS(SELECT 1 FROM thread_dispatch_refs AS tdr
                         WHERE tdr.workspace_id = m.workspace_id AND tdr.origin_message_id = m.id)
              OR EXISTS(SELECT 1 FROM thread_dispatch_refs AS tdr
                         WHERE tdr.reply_message_id IS NOT NULL AND tdr.reply_message_id = m.id))",
    ),
    (
        "mems_source",
        "cleanup::selection::messages_for_spaces (mems)",
        "SELECT m.id FROM chan_messages AS m
          WHERE m.space_id IN (SELECT value FROM json_each(?1))
            AND EXISTS(SELECT 1 FROM mems
                        WHERE mems.source_type = 'chan_message' AND mems.source_id IS NOT NULL
                          AND mems.source_id = m.id)",
    ),
];

#[test]
fn every_cleanup_migration_index_serves_a_query_before_and_after_analyze() {
    let migration_sql = steve_store::db::MIGRATIONS
        .iter()
        .find(|sql| sql.contains("CREATE INDEX IF NOT EXISTS ext_events_message_refs"))
        .expect("channel cleanup index migration must be registered");
    let names: Vec<&str> = migration_sql
        .lines()
        .filter_map(|l| l.strip_prefix("CREATE INDEX IF NOT EXISTS "))
        .map(|l| l.split_whitespace().next().unwrap())
        .collect();
    assert_eq!(
        names.len(),
        7,
        "cleanup index migration must stay slim with 7 core indexes, found: {names:?}"
    );
    for n in &names {
        assert!(
            CLEANUP_INDEX_CASES.iter().any(|(i, _, _)| i == n),
            "cleanup migration index `{n}` has no query in CLEANUP_INDEX_CASES"
        );
    }
    for (i, at, _) in CLEANUP_INDEX_CASES {
        assert!(
            names.contains(i),
            "CLEANUP_INDEX_CASES entry `{i}` ({at}) is missing from migration SQL"
        );
    }

    let t = fresh();
    t.store
        .fixture_write(|c| {
            let assert_all = |stage: &str, c: &Connection| {
                let mut wrong = Vec::new();
                for (index, at, sql) in CLEANUP_INDEX_CASES {
                    let p = plan(c, sql);
                    if !uses(&p, index) {
                        wrong.push(format!("{stage} {index} ({at}): {p:?}"));
                    }
                }
                assert!(
                    wrong.is_empty(),
                    "cleanup indexes not selected by planner:\n{}",
                    wrong.join("\n")
                );
            };

            // 1. Fresh empty DB (before ANALYZE).
            assert_all("before_analyze", c);

            // 2. Seed multi-page production-shaped tables + ANALYZE.
            c.execute(
                "INSERT INTO parties(id, workspace_id, type, name, contact_kind, source, revision, created_by, created, updated) VALUES ('p_self', 'default', 'contact', 'Self', 'confirmed', 'manual', 1, 'usr_dev', 1, 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES ('a_self', 'default', 'feishu', 'feishu', 'p_self', 'user', 'h_self', 'h_self', 'manual', 1, 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES ('a_left', 'default', 'feishu', 'feishu', 'p_self', 'user', 'h_left', 'h_left', 'manual', 1, 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO connections(id, workspace_id, account_id, adapter, auth, created_by, created, updated) VALUES ('c_live', 'default', 'a_self', 'feishu_app', 'oauth', 'usr_dev', 1, 1)",
                [],
            )?;

            for s in 0..120 {
                let padding = "x".repeat(120);
                c.execute(
                    "INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated, account_id) VALUES (?1, 'default', 'feishu', 'c_live', 'group', ?2, ?3, 1, 1, 'a_self')",
                    rusqlite::params![format!("sp_{s}"), format!("oc_{s}_{padding}"), format!("Group {s}")],
                )?;
            }
            for s in 0..2 {
                c.execute(
                    "INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated, account_id) VALUES (?1, 'default', 'feishu', NULL, 'group', ?2, 'Left', 1, 1, 'a_left')",
                    rusqlite::params![format!("sp_left_{s}"), format!("oc_left_{s}")],
                )?;
            }
            for i in 0..200 {
                let pid = format!("p_c_{i}");
                let aid = format!("a_c_{i}");
                c.execute(
                    "INSERT INTO parties(id, workspace_id, type, name, contact_kind, source, revision, created_by, created, updated) VALUES (?1, 'default', 'contact', 'Contact', 'unconfirmed', 'identify', 1, 'usr_dev', 1, 1)",
                    [&pid],
                )?;
                c.execute(
                    "INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES (?1, 'default', 'feishu', 'feishu', ?2, 'user', ?1, ?1, 'identify', 1, 1)",
                    [&aid, &pid],
                )?;
            }
            {
                let mut dec_st = c.prepare(
                    "INSERT INTO decisions(id, workspace_id, kind, subject_type, subject_id, question, status, requested_by, created) VALUES (?1, 'default', 'ask', 'chan_message', ?2, 'Q', 'open', 'steve', 1)",
                )?;
                for d in 0..40 {
                    dec_st.execute([format!("dec_{d}"), format!("cm_{d}")])?;
                }
            }
            {
                let payload = "p".repeat(250);
                let mut msg_st = c.prepare(
                    "INSERT INTO chan_messages(id, workspace_id, space_id, direction, sender_account_id, sender_party_id, text, decision_id, created) VALUES (?1, 'default', ?2, 'in', ?3, ?4, ?5, ?6, ?7)",
                )?;
                let mut ev_st = c.prepare(
                    "INSERT INTO ext_events(id, workspace_id, connection_id, source, type, dedupe_key, space_id, message_id, actor_account_id, actor_party_id, decision_id, occurred, received, summary, payload) VALUES (?1, 'default', 'c_live', 'im', 'im.message', ?2, ?3, ?4, ?5, ?6, ?7, 1, 1, 'sum', ?8)",
                )?;
                for i in 0..2_000 {
                    let mid = format!("cm_{i}");
                    let sid = format!("sp_{}", i % 120);
                    let pid = format!("p_c_{}", i % 200);
                    let aid = format!("a_c_{}", i % 200);
                    let dec = (i < 40).then(|| format!("dec_{i}"));
                    msg_st.execute(rusqlite::params![&mid, &sid, &aid, &pid, &payload, dec, i as i64 + 1])?;
                    let ev_dec = (40..80).contains(&i).then(|| format!("dec_{}", i - 40));
                    ev_st.execute(rusqlite::params![
                        format!("ev_{i}"),
                        format!("dk_{i}"),
                        &sid,
                        &mid,
                        &aid,
                        &pid,
                        ev_dec,
                        &payload
                    ])?;
                }
            }
            {
                let long_text = "m".repeat(250);
                let mut mem_st = c.prepare(
                    "INSERT INTO mems(id, workspace_id, kind, text, source_type, source_id, writer, created_by, created, updated) VALUES (?1, 'default', 'fact', ?2, 'chan_message', ?3, 'bot', 'usr_dev', 1, 1)",
                )?;
                for i in 0..200 {
                    mem_st.execute([format!("mem_{i}"), long_text.clone(), format!("cm_{i}")])?;
                }
            }
            {
                let slot = "s".repeat(120);
                let mut tdr_st = c.prepare(
                    "INSERT INTO thread_dispatch_refs(id, workspace_id, origin_message_id, effect_kind, dispatch_slot, reply_message_id, state, created, updated) VALUES (?1, 'default', ?2, 'create_item', ?3, ?4, 'applied', 1, 1)",
                )?;
                for i in 0..300 {
                    let reply = (i < 20).then(|| format!("cm_{}", i + 500));
                    tdr_st.execute(rusqlite::params![
                        format!("tdr_{i}"),
                        format!("cm_{i}"),
                        &slot,
                        reply
                    ])?;
                }
            }

            c.execute_batch("ANALYZE")?;
            assert_all("after_analyze", c);
            Ok(())
        })
        .unwrap();
}

#[test]
fn conversation_list_and_unseen_indexes_serve_their_queries() {
    let grouped_sql = "SELECT space, count(*) AS n, max(created) AS last
        FROM messages
        WHERE workspace_id = ?1 AND space >= 'chan:' AND space < 'chan;'
        GROUP BY space";

    let replied_sql = "SELECT s.id
        FROM spaces s
        WHERE s.workspace_id = ?1
          AND (?2 = 0 OR EXISTS (
            SELECT 1 FROM chan_messages m
            WHERE m.workspace_id = ?1 AND m.space_id = s.id
              AND m.direction = 'out' AND m.status IN ('sent', 'draft')
              AND (m.status = 'sent' OR (m.status = 'draft' AND EXISTS (
                SELECT 1 FROM decisions d
                WHERE d.id = m.decision_id AND d.workspace_id = ?1
                  AND d.kind = 'approve' AND d.status = 'open'
                  AND d.subject_type = 'chan_message' AND d.subject_id = m.id
              )))
          ))";

    let unseen_batch_sql = "WITH own_parties AS MATERIALIZED (
          SELECT id FROM parties
          WHERE workspace_id = ?2 AND user_id = ?3
        ), targets AS (
          SELECT json_extract(value, '$.id') AS space_id,
                 json_extract(value, '$.since') AS since
          FROM json_each(?1)
        )
        SELECT t.space_id,
          (SELECT count(*) FROM (
            SELECT 1 FROM chan_messages m
            WHERE m.space_id = t.space_id
              AND m.direction = 'in'
              AND m.history IS NULL
              AND m.created > t.since
              AND (m.sender_party_id IS NULL
                   OR NOT EXISTS (SELECT 1 FROM own_parties op WHERE op.id = m.sender_party_id))
            LIMIT ?4
          )) AS unread
        FROM targets t";

    let single_unseen_sql = "SELECT count(limited.id) FROM (
          SELECT m.id FROM chan_messages m
          WHERE m.space_id = ?1
            AND m.direction = 'in'
            AND m.history IS NULL
            AND m.created > ?2
            AND NOT EXISTS (
              SELECT 1 FROM parties WHERE id = m.sender_party_id AND user_id = ?3
            )
          LIMIT ?4
        ) AS limited";

    let conn_platform_sql = "SELECT dc.connection_id,
          coalesce(
            CASE WHEN json_valid(cn.config) AND json_type(cn.config, '$.platform') = 'text'
              THEN nullif(json_extract(cn.config, '$.platform'), '') END,
            (SELECT si.platform FROM space_identities si
              WHERE si.connection_id = dc.connection_id AND si.platform IS NOT NULL LIMIT 1)
          ) AS known_platform
        FROM (SELECT DISTINCT connection_id FROM spaces WHERE workspace_id = ?1 AND connection_id <> '') dc
        LEFT JOIN connections cn ON cn.id = dc.connection_id AND cn.workspace_id = ?1";

    let tables = [
        "chan_messages",
        "messages",
        "decisions",
        "parties",
        "space_identities",
        "si",
        "m",
        "d",
    ];

    let t = fresh();
    t.store
        .fixture_write(|c| {
            let check = |stage: &str, c: &Connection| {
                let gp = plan(c, grouped_sql);
                assert!(
                    uses(&gp, "messages_space"),
                    "{stage} grouped must use messages_space: {gp:#?}"
                );
                assert_no_full_table_scan(&format!("{stage} grouped"), &gp, &tables);

                let rp = plan(c, replied_sql);
                assert!(
                    uses(&rp, "chan_messages_space_out_replied"),
                    "{stage} replied must use chan_messages_space_out_replied: {rp:#?}"
                );
                assert_no_full_table_scan(&format!("{stage} replied"), &rp, &tables);

                let bp = plan(c, unseen_batch_sql);
                assert!(
                    bp.iter()
                        .any(|d| d.contains("COVERING INDEX chan_messages_space_in_unseen")),
                    "{stage} unseen_batch must use COVERING INDEX chan_messages_space_in_unseen: {bp:#?}"
                );
                assert!(
                    uses(&bp, "parties_me"),
                    "{stage} unseen_batch must use parties_me: {bp:#?}"
                );
                assert_no_full_table_scan(&format!("{stage} unseen_batch"), &bp, &tables);

                let sp = plan(c, single_unseen_sql);
                assert!(
                    sp.iter()
                        .any(|d| d.contains("COVERING INDEX chan_messages_space_in_unseen")),
                    "{stage} count_unseen must use COVERING INDEX chan_messages_space_in_unseen: {sp:#?}"
                );
                assert_no_full_table_scan(&format!("{stage} count_unseen"), &sp, &tables);

                let change_d_unseen_sql = "SELECT m.id, m.created FROM chan_messages m
                    WHERE m.space_id = ?1 AND m.direction = 'in'
                      AND (m.history IS NULL OR m.history IN ('backfill', 'late'))
                      AND m.created > ?2
                    ORDER BY m.created DESC, m.id DESC LIMIT 1";
                let dp_u = plan(c, change_d_unseen_sql);
                assert!(
                    dp_u.iter()
                        .any(|d| d.contains("COVERING INDEX chan_messages_space_in_unseen")),
                    "{stage} backfill/late unseen must use COVERING INDEX chan_messages_space_in_unseen: {dp_u:#?}"
                );
                assert_no_full_table_scan(&format!("{stage} backfill/late unseen"), &dp_u, &tables);

                let cp = plan(c, conn_platform_sql);
                assert!(
                    uses(&cp, "space_identities_conn"),
                    "{stage} conn_platform must use space_identities_conn: {cp:#?}"
                );
                assert_no_full_table_scan(&format!("{stage} conn_platform"), &cp, &tables);
            };

            check("empty", c);

            c.execute(
                "INSERT INTO users(id, workspace_id, subject, name, role, created) VALUES ('u_owner', 'default', 'sub_owner', 'Owner', 'owner', 1)",
                [],
            )?;
            c.execute(
                "INSERT INTO parties(id, workspace_id, type, name, user_id, created_by, created, updated) VALUES ('p_owner', 'default', 'person', 'Owner', 'u_owner', 'u_owner', 1, 1)",
                [],
            )?;
            for k in 0..4_i64 {
                c.execute(
                    "INSERT INTO accounts(id, workspace_id, system_id, family, party_id, kind, handle, handle_display, source, created, updated) VALUES (?1, 'default', 'sys', 'feishu_user', 'p_owner', 'personal', ?1, ?1, 'me', 1, 1)",
                    [format!("a_{k}")],
                )?;
                c.execute(
                    "INSERT INTO connections(id, workspace_id, account_id, adapter, auth, created_by, created, updated) VALUES (?1, 'default', ?2, 'ext_ws', 'none', 'u_owner', 1, 1)",
                    [format!("c_{k}"), format!("a_{k}")],
                )?;
            }
            for s in 0..50_i64 {
                let sid = format!("spc_{s}");
                let cid = format!("c_{}", s % 4);
                c.execute(
                    "INSERT INTO spaces(id, workspace_id, system_id, connection_id, kind, external_id, name, created, updated) VALUES (?1, 'default', 'sys', ?2, 'group', ?1, ?1, 1, 1)",
                    [&sid, &cid],
                )?;
                c.execute(
                    "INSERT INTO space_identities(space_id, connection_id, workspace_id, platform, joined) VALUES (?1, ?2, 'default', 'feishu', 1)",
                    [&sid, &cid],
                )?;
            }
            {
                let mut st = c.prepare(
                    "INSERT INTO chan_messages(id, workspace_id, space_id, external_id, direction, history, sender_party_id, text, status, created) VALUES (?1, 'default', ?2, ?3, 'in', ?4, 'p_other', 'msg', 'received', ?5)",
                )?;
                for i in 0..15_000_i64 {
                    let sid = format!("spc_{}", i % 50);
                    let history = match i % 10 {
                        0 => Some("backfill"),
                        1 => Some("late"),
                        2 => Some("before"),
                        _ => None,
                    };
                    st.execute(rusqlite::params![
                        format!("cm_in_{i}"),
                        sid,
                        format!("ext_{i}"),
                        history,
                        1_000_000 + i
                    ])?;
                }
            }
            for i in 0..10_i64 {
                c.execute(
                    "INSERT INTO chan_messages(id, workspace_id, space_id, direction, on_behalf, text, status, created) VALUES (?1, 'default', 'spc_0', 'out', 'none', 'sent', 'sent', ?2)",
                    rusqlite::params![format!("cm_out_{i}"), 2_000_000 + i],
                )?;
            }
            c.execute_batch("ANALYZE;")?;
            check("analyzed_15k", c);
            Ok(())
        })
        .unwrap();
}
