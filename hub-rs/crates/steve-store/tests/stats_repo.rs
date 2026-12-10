//! Statistics writes: turns, token records and marks keep `stat_daily` equal to
//! the detail rows and flag the item for the `item_stats` refresh.

use steve_store::testkit::SqliteFixtures;
mod common;

use std::collections::BTreeMap;

use common::*;
use rusqlite::Connection;
use serde_json::json;
use steve_store::{
    ModelUsage, NewBot, NewItem, NewMark, NewUsage, Store, Tokens, TurnBegin, TurnFinish, WS,
};

fn with_steve() -> T {
    let t = fresh();
    t.store
        .bots()
        .seed(
            "steve",
            true,
            &NewBot {
                name: "Steve".into(),
                harness: "claude-code".into(),
                ..Default::default()
            },
            WS,
        )
        .unwrap();
    t
}

fn item(s: &Store) -> String {
    s.items()
        .create(
            WS,
            &NewItem {
                tags: common::task_tags(&s, WS),
                title: "统计".into(),
                goal: "g".into(),
                bot_id: "steve".into(),
                project_id: None,
                kind: None,
                phase: None,
                source: None,
                parent: None,
                requested_by: Some("usr_dev".into()),
                title_fallback: false,
                origin: steve_types::ItemOrigin::Requested {
                    by: steve_types::RequestedBy::Member {
                        id: "usr_dev".into(),
                    },
                },
            },
        )
        .unwrap()
        .unwrap()
        .id
}

fn tokens(i: i64, o: i64, cr: Option<i64>, cw: Option<i64>) -> Tokens {
    Tokens {
        input: Some(i),
        output: Some(o),
        cache_read: cr,
        cache_write: cw,
        reasoning: None,
    }
}

fn begin(s: &Store, item: Option<&str>, attempt: i64, started: i64) -> String {
    s.stats()
        .turn_begin(&TurnBegin {
            workspace_id: WS.into(),
            session_id: "ses_1".into(),
            item_id: item.map(Into::into),
            bot_id: Some("steve".into()),
            project_id: None,
            harness: "claude-code".into(),
            node_id: None,
            user_seq: Some(1),
            attempt,
            started,
        })
        .unwrap()
}

fn gateway(model: &str, t: Tokens, ok: bool, day: &str) -> NewUsage {
    NewUsage {
        workspace_id: WS.into(),
        ts: 5,
        day: day.into(),
        source: "gateway".into(),
        purpose: "route".into(),
        harness: "claude-cli".into(),
        turn_id: None,
        session_id: None,
        item_id: None,
        bot_id: None,
        project_id: None,
        node_id: None,
        usage: ModelUsage {
            model: model.into(),
            tokens: t,
            cost_reported: Some(0.25),
            detail: serde_json::Value::Null,
        },
        duration_ms: Some(900),
        ok,
        attempts: 2,
    }
}

/// `stat_daily`'s token and call columns grouped by its key, and the same computed from `usage_records`.
fn cube_and_details(c: &Connection) -> (Vec<String>, Vec<String>) {
    let q = |sql: &str| -> Vec<String> {
        c.prepare(sql)
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let cols = "workspace_id||'|'||day||'|'||source||'|'||purpose||'|'||harness||'|'||model||'|'||bot_id||'|'||project_id||'|'||node_id||'|'";
    let cube = q(&format!(
        "SELECT {cols}||input||'|'||output||'|'||cache_read||'|'||cache_write||'|'||reasoning||'|'||hit_base||'|'||cost_reported||'|'||calls||'|'||failed_calls FROM stat_daily WHERE calls > 0 ORDER BY 1"
    ));
    let detail = q(&format!(
        "SELECT {cols}||sum(ifnull(input,0))||'|'||sum(ifnull(output,0))||'|'||sum(ifnull(cache_read,0))||'|'||sum(ifnull(cache_write,0))||'|'||sum(ifnull(reasoning,0))||'|'||sum(CASE WHEN input IS NOT NULL AND cache_read IS NOT NULL THEN input+cache_read+ifnull(cache_write,0) ELSE 0 END)||'|'||total(cost_reported)||'|'||count(*)||'|'||sum(1-ok) FROM (SELECT workspace_id, day, source, purpose, harness, model, ifnull(bot_id,'') AS bot_id, ifnull(project_id,'') AS project_id, node_id, input, output, cache_read, cache_write, reasoning, cost_reported, ok FROM usage_records) GROUP BY workspace_id, day, source, purpose, harness, model, bot_id, project_id, node_id ORDER BY 1"
    ));
    (cube, detail)
}

#[test]
fn turn_writes_rows_per_model_and_books_the_cube() {
    let t = with_steve();
    let s = &t.store;
    let it = item(s);
    s.fixture_write(|c| {
        // creating the item already left its first status mark (ST3), which flags the row
        assert_eq!(count(c, "SELECT count(*) FROM item_stats"), 1);
        c.execute("UPDATE item_stats SET dirty = 0", [])?;
        Ok(())
    })
    .unwrap();
    let id = begin(s, Some(&it), 0, 1_000);
    assert!(id.starts_with("tn_"));
    let mut kinds = BTreeMap::new();
    kinds.insert("execute".to_string(), 3);
    kinds.insert("mcp:steve_deliver".to_string(), 1);
    let fin = TurnFinish {
        turn_id: id.clone(),
        ended: 4_000,
        day: "2026-11-01".into(),
        model: "claude-opus-5-5".into(),
        stop_reason: Some("end_turn".into()),
        tools: 4,
        tool_errors: 1,
        tool_kinds: kinds.clone(),
        permissions: 2,
        usage: vec![
            ModelUsage {
                model: "claude-opus-5-5".into(),
                tokens: tokens(10, 200, Some(5_000), Some(300)),
                cost_reported: Some(0.5),
                detail: json!({"scope": "all"}),
            },
            ModelUsage {
                model: "claude-haiku-5-5".into(),
                tokens: tokens(4, 8, None, None),
                cost_reported: None,
                detail: json!({"scope": "all"}),
            },
        ],
        ..TurnFinish::default()
    };
    assert!(s.stats().turn_finish(&fin).unwrap());
    // a second finish counts nothing
    assert!(!s.stats().turn_finish(&fin).unwrap());
    // a second turn on the same day merges the tool counts
    let id2 = begin(s, Some(&it), 1, 5_000);
    s.stats()
        .turn_finish(&TurnFinish {
            turn_id: id2,
            ended: 5_500,
            day: "2026-11-01".into(),
            model: "claude-opus-5-5".into(),
            stop_reason: Some("error".into()),
            transient: true,
            tools: 2,
            tool_kinds: [("execute".to_string(), 2)].into(),
            ..TurnFinish::default()
        })
        .unwrap();

    s.fixture_write(|c| {
        assert_eq!(count(c, "SELECT count(*) FROM usage_records WHERE turn_id IS NOT NULL"), 2);
        let (stop, perms, tk): (String, i64, String) = c.query_row(
            "SELECT stop_reason, permissions, tool_kinds FROM agent_turns WHERE id = ?",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!((stop.as_str(), perms), ("end_turn", 2));
        assert_eq!(tk, r#"{"execute":3,"mcp:steve_deliver":1}"#);
        // the haiku row reported no cache split: NULL, not 0, and outside the hit-rate base
        assert_eq!(
            count(c, "SELECT count(*) FROM usage_records WHERE model = 'claude-haiku-5-5' AND cache_read IS NULL AND item_id IS NOT NULL AND session_id = 'ses_1'"),
            1
        );
        let row: (i64, i64, i64, i64, i64, i64, i64, i64, i64, String) = c.query_row(
            "SELECT turns, turn_ms, turn_errors, retries, tools, tool_errors, hit_base, cache_read, calls, tool_kinds FROM stat_daily WHERE model = 'claude-opus-5-5'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)),
        )?;
        // one first try, one transient retry (not an error); 3000 + 500 ms
        assert_eq!(row.0, 1);
        assert_eq!(row.1, 3_500);
        assert_eq!((row.2, row.3), (0, 1));
        assert_eq!((row.4, row.5), (6, 1));
        assert_eq!(row.6, 10 + 5_000 + 300);
        assert_eq!(row.7, 5_000);
        assert_eq!(row.8, 1);
        assert_eq!(row.9, r#"{"execute":5,"mcp:steve_deliver":1}"#);
        assert_eq!(
            c.query_row("SELECT hit_base FROM stat_daily WHERE model = 'claude-haiku-5-5'", [], |r| r.get::<_, i64>(0))?,
            0
        );
        let (cube, detail) = cube_and_details(c);
        assert_eq!(cube, detail);
        // the item is flagged for the refresh
        assert_eq!(count(c, &format!("SELECT dirty FROM item_stats WHERE item_id = '{it}'")), 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn usage_add_keeps_the_cube_equal_to_the_details() {
    let t = with_steve();
    let s = &t.store;
    let st = s.stats();
    st.usage_add(&gateway(
        "claude-haiku-5-5",
        tokens(2, 4, Some(11_097), Some(5_727)),
        true,
        "2026-11-01",
    ))
    .unwrap();
    st.usage_add(&gateway(
        "claude-haiku-5-5",
        tokens(3, 5, Some(1), Some(0)),
        true,
        "2026-11-01",
    ))
    .unwrap();
    st.usage_add(&gateway(
        "claude-haiku-5-5",
        Tokens::default(),
        false,
        "2026-11-01",
    ))
    .unwrap();
    st.usage_add(&gateway(
        "claude-sonnet-5-5",
        tokens(1, 1, None, None),
        true,
        "2026-11-02",
    ))
    .unwrap();
    let mut other = gateway("", Tokens::default(), true, "2026-11-02");
    other.source = "agent".into();
    other.purpose = "autonomous".into();
    other.bot_id = Some("steve".into());
    st.usage_add(&other).unwrap();
    s.fixture_write(|c| {
        let (cube, detail) = cube_and_details(c);
        assert_eq!(cube.len(), 3);
        assert_eq!(cube, detail);
        let (calls, failed, cost): (i64, i64, f64) = c.query_row(
            "SELECT calls, failed_calls, cost_reported FROM stat_daily WHERE day = '2026-11-01'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!((calls, failed), (3, 1));
        assert!((cost - 0.75).abs() < 1e-9);
        assert_eq!(
            count(c, "SELECT count(*) FROM usage_records WHERE detail = '{}'"),
            5
        );
        // no item, nothing flagged
        assert_eq!(count(c, "SELECT count(*) FROM item_stats"), 0);
        Ok(())
    })
    .unwrap();
}

#[test]
fn interrupt_open_closes_only_open_turns() {
    let t = with_steve();
    let s = &t.store;
    let open = begin(s, None, 0, 100);
    let done = begin(s, None, 0, 100);
    s.stats()
        .turn_finish(&TurnFinish {
            turn_id: done.clone(),
            ended: 200,
            day: "2026-11-01".into(),
            stop_reason: Some("end_turn".into()),
            ..TurnFinish::default()
        })
        .unwrap();
    // the session's last events before the restart; the Hub stayed down for hours after 400
    s.fixture_write(|c| {
        c.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO events (session_id, ts, kind, data) VALUES ('ses_1', 150, 'tool_call', '{}'), ('ses_1', 400, 'agent_message_chunk', '{}');
             PRAGMA foreign_keys = ON;",
        )?;
        Ok(())
    })
    .unwrap();
    let boot = 5 * 3_600_000;
    assert_eq!(
        s.stats()
            .interrupt_open(boot, |_, at| {
                assert_eq!(at, 400, "booked on the day of the last event");
                "2026-11-02".into()
            })
            .unwrap(),
        1
    );
    assert_eq!(
        s.stats()
            .interrupt_open(boot + 100, |_, _| "2026-11-02".into())
            .unwrap(),
        0
    );
    s.fixture_write(|c| {
        let (ended, reason): (i64, String) = c.query_row(
            "SELECT ended, stop_reason FROM agent_turns WHERE id = ?",
            [&open],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        // the long gap before the restart is not turn time
        assert_eq!((ended, reason.as_str()), (400, "interrupted"));
        let (turns, ms, interrupted): (i64, i64, i64) = c.query_row(
            "SELECT turns, turn_ms, interrupted FROM stat_daily WHERE day = '2026-11-02'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!((turns, ms, interrupted), (1, 300, 1));
        assert_eq!(count(c, "SELECT count(*) FROM usage_records"), 0);
        Ok(())
    })
    .unwrap();
}

/// A turn run on a Node is not cut by a Hub restart: only the in-process (legacy) one is closed.
#[test]
fn interrupt_open_leaves_node_turns_open() {
    let t = with_steve();
    let s = &t.store;
    let legacy = begin(s, None, 0, 100);
    let node = begin(s, None, 0, 100);
    s.fixture_write(|c| {
        c.execute_batch("PRAGMA foreign_keys = OFF;")?;
        c.execute(
            "UPDATE agent_turns SET node_attempt_id = 'att_1' WHERE id = ?",
            [&node],
        )?;
        c.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.stats()
            .interrupt_open(5_000, |_, _| "2026-11-02".into())
            .unwrap(),
        1
    );
    s.fixture_write(|c| {
        let ended = |id: &str| -> rusqlite::Result<(Option<i64>, Option<String>)> {
            c.query_row(
                "SELECT ended, stop_reason FROM agent_turns WHERE id = ?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        };
        assert_eq!(ended(&legacy)?, (Some(100), Some("interrupted".into())));
        assert_eq!(ended(&node)?, (None, None), "the Node turn stays open");
        Ok(())
    })
    .unwrap();
    // a later finish of the Node turn books its real outcome
    assert!(
        s.stats()
            .turn_finish(&TurnFinish {
                turn_id: node.clone(),
                ended: 6_000,
                day: "2026-11-02".into(),
                stop_reason: Some("abandoned".into()),
                ..TurnFinish::default()
            })
            .unwrap()
    );
}

#[test]
fn marks_flag_the_item_and_unknown_items_are_ignored() {
    let t = with_steve();
    let s = &t.store;
    let it = item(s);
    s.fixture_write(|c| {
        // the row exists since the create mark (ST3); start from clean
        c.execute("UPDATE item_stats SET dirty = 0 WHERE item_id = ?", [&it])?;
        Ok(())
    })
    .unwrap();
    let id = s
        .stats()
        .mark_add(&NewMark {
            workspace_id: WS.into(),
            item_id: it.clone(),
            ts: 10,
            kind: "status".into(),
            from_v: Some("run".into()),
            to_v: Some("done".into()),
            actor: "me".into(),
            ..NewMark::default()
        })
        .unwrap();
    assert!(id > 0);
    s.stats()
        .mark_add(&NewMark {
            workspace_id: WS.into(),
            item_id: "ST-404".into(),
            ts: 10,
            kind: "fail".into(),
            to_v: Some("stall".into()),
            detail: json!({"why": "停了"}),
            ..NewMark::default()
        })
        .unwrap();
    s.fixture_write(|c| {
        assert_eq!(
            count(
                c,
                &format!("SELECT dirty FROM item_stats WHERE item_id = '{it}'")
            ),
            1
        );
        assert_eq!(count(c, "SELECT count(*) FROM item_stats"), 1);
        // the create mark plus the two above
        assert_eq!(count(c, "SELECT count(*) FROM item_marks"), 3);
        assert_eq!(
            c.query_row(
                "SELECT detail FROM item_marks WHERE kind = 'fail'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            r#"{"why":"停了"}"#
        );
        Ok(())
    })
    .unwrap();
    s.fixture_write(|c| {
        c.execute("UPDATE item_stats SET dirty = 0", [])?;
        Ok(())
    })
    .unwrap();
    s.stats().touch_item(&it).unwrap();
    s.fixture_write(|c| {
        assert_eq!(
            count(c, "SELECT count(*) FROM item_stats WHERE dirty = 1"),
            1
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn telemetry_daily_persists_across_reopen_and_aggregates_by_day_range() {
    use steve_store::statistics::{TelemetryDaily, TelemetryMetric};

    let t = with_steve();
    let path = t.store.path().to_path_buf();
    t.store
        .write(|w| {
            TelemetryDaily(w).record_counts(
                WS,
                "2026-10-01",
                TelemetryMetric::WebNavOpen,
                [("chat", 5), ("inbox", 2)],
            )?;
            TelemetryDaily(w).record_counts(
                WS,
                "2026-11-10",
                TelemetryMetric::WebNavOpen,
                [("chat", 3), ("items", 4)],
            )?;
            TelemetryDaily(w).record_counts(
                WS,
                "2026-11-18",
                TelemetryMetric::WebNavOpen,
                [("chat", 2), ("chat", 1), ("todos", 6), ("zero", 0)],
            )?;
            TelemetryDaily(w).record_counts(
                "other_ws",
                "2026-11-18",
                TelemetryMetric::WebNavOpen,
                [("chat", 99)],
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
        .unwrap();
    drop(t.store);

    // Reopen the database to verify durable persistence across Hub restarts.
    let reopened = steve_store::Store::open(&path, steve_store::NoPublisher).unwrap();
    let read = |range: Option<(&str, &str)>| {
        let mut totals = reopened
            .read(|r| TelemetryDaily(r).totals(WS, TelemetryMetric::WebNavOpen, range))
            .unwrap();
        totals.rows.sort();
        totals
    };

    let d7 = read(Some(("2026-11-12", "2026-11-18")));
    assert_eq!(d7.since_day.as_deref(), Some("2026-11-18"));
    assert_eq!(d7.rows, vec![("chat".into(), 3), ("todos".into(), 6)]);

    let d30 = read(Some(("2026-10-20", "2026-11-18")));
    assert_eq!(d30.since_day.as_deref(), Some("2026-11-10"));
    assert_eq!(
        d30.rows,
        vec![("chat".into(), 6), ("items".into(), 4), ("todos".into(), 6),]
    );

    let all = read(None);
    assert_eq!(all.since_day.as_deref(), Some("2026-10-01"));
    assert_eq!(
        all.rows,
        vec![
            ("chat".into(), 11),
            ("inbox".into(), 2),
            ("items".into(), 4),
            ("todos".into(), 6),
        ]
    );
}

#[test]
fn acp_turns_decodes_nullable_stop_reason_and_reports_ended_explicitly() {
    use steve_store::testkit::hub::node_statistics::acp_turns;

    let t = with_steve();
    let s = &t.store;
    let db_path = t.dir.path().join("steve.sqlite3");
    let it = item(s);

    // 1. Mid-turn row has item_id already populated while ended & stop_reason are NULL.
    let tn1 = begin(s, Some(&it), 0, 100);
    let mid = acp_turns(&db_path, "ses_1").unwrap();
    assert_eq!(mid.len(), 1);
    assert_eq!(mid[0].item_id.as_deref(), Some(it.as_str()));
    assert_eq!(mid[0].ended, None);
    assert_eq!(mid[0].stop_reason, None);
    assert!(!mid[0].ended());

    // 2. Finishing with an explicit stop_reason marks ended() = true and preserves stop_reason.
    assert!(
        s.stats()
            .turn_finish(&TurnFinish {
                turn_id: tn1,
                ended: 250,
                day: "2026-11-02".into(),
                stop_reason: Some("end_turn".into()),
                ..TurnFinish::default()
            })
            .unwrap()
    );
    let after1 = acp_turns(&db_path, "ses_1").unwrap();
    assert_eq!(after1.len(), 1);
    assert_eq!(after1[0].ended, Some(250));
    assert_eq!(after1[0].stop_reason.as_deref(), Some("end_turn"));
    assert!(after1[0].ended());

    // 3. Finishing with NULL stop_reason also decodes cleanly and ended() = true.
    let tn2 = begin(s, Some(&it), 0, 300);
    assert!(
        s.stats()
            .turn_finish(&TurnFinish {
                turn_id: tn2,
                ended: 400,
                day: "2026-11-02".into(),
                stop_reason: None,
                ..TurnFinish::default()
            })
            .unwrap()
    );
    let after2 = acp_turns(&db_path, "ses_1").unwrap();
    assert_eq!(after2.len(), 2);
    assert_eq!(after2[1].ended, Some(400));
    assert_eq!(after2[1].stop_reason, None);
    assert!(after2[1].ended());
}
