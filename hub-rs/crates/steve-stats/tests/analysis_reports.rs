//! Closed GitHub analysis report items (`github_analysis` links) must not count toward
//! completed throughput, daily/hourly Done series, completed item lead/per-item/session metrics,
//! or `only=done` drill-down lists, while genuine completed tasks (even with report-like titles
//! or non-report links), WIP tracking, and cost/usage totals remain accurate.

use steve_stats::metrics::{Query, summary, wip_by_day};
use steve_stats::refresh;
use steve_stats::views::{self, Bucket, Metric};
use steve_store::statistics::{ItemStats, ReportScope};
use steve_store::testkit::stats::{
    seed_accept_rework, seed_analysis_report_mix, seed_item_mark, seed_only_report_item,
};
use steve_store::{NewBot, NoPublisher, Store, WS};

const T0: i64 = 1_793_491_200_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;

fn m(x: i64) -> i64 {
    T0 + x * MIN
}

fn base_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(dir.path().join("steve.sqlite3"), NoPublisher).unwrap();
    s.ensure_workspace().unwrap();
    for (id, name) in [("dev", "开发"), ("rev", "评审")] {
        s.bots()
            .seed(
                id,
                false,
                &NewBot {
                    name: name.into(),
                    harness: "claude-code".into(),
                    model: Some("claude-opus-5-5".into()),
                    ..Default::default()
                },
                WS,
            )
            .unwrap();
    }
    (dir, s)
}

fn store() -> (tempfile::TempDir, Store) {
    let (dir, s) = base_store();
    seed_analysis_report_mix(&s, m).unwrap();
    refresh::rebuild(&s, WS).unwrap();
    (dir, s)
}

fn day_query() -> Query {
    Query {
        workspace_id: WS.into(),
        from: "2026-11-01".into(),
        to: "2026-11-01".into(),
        ..Query::default()
    }
}

#[test]
fn closed_analysis_reports_are_excluded_consistently_across_summary_series_and_drill_down() {
    let (_d, s) = store();
    let q = day_query();
    let sm = s.read(|c| summary(c, &q)).unwrap().unwrap();

    // Summary throughput & WIP: ST-1 and ST-2 are done (excluding ST-10/ST-11 reports); ST-3 dropped;
    // ST-12 reopened -> WIP. Method A keeps throughput.net balanced (`created - all_done - dropped = 6 - 5 - 1 = 0`)
    // because `created` includes reports and completed reports must not inflate net backlog.
    assert_eq!(
        (
            sm.throughput.created,
            sm.throughput.done,
            sm.throughput.dropped,
            sm.throughput.wip,
            sm.throughput.net,
        ),
        (6, 2, 1, 1, 0)
    );
    assert_eq!(sm.throughput.drop_rate, Some(1.0 / 3.0));
    assert_eq!(
        s.read(|c| wip_by_day(c, &q)).unwrap(),
        [("2026-11-01".to_string(), 1)]
    );

    // Completed-item metrics only aggregate ST-1 (60 min) and ST-2 (120 min), not ST-10/ST-11 (0 min) or ST-12.
    assert_eq!(sm.time.lead.n, 2);
    assert_eq!(sm.time.lead.p50, Some(60 * MIN));
    assert_eq!(sm.time.lead.p85, Some(120 * MIN));
    assert_eq!(sm.per_item.tokens.n, 2);
    assert_eq!(sm.per_item.tokens.sum, 360);
    assert!(
        sm.per_item
            .est_top
            .iter()
            .all(|(id, _)| id == "ST-1" || id == "ST-2"),
        "est_top unexpectedly contained analysis report: {:?}",
        sm.per_item.est_top
    );
    assert_eq!(sm.delivery.sessions_per_item.n, 2);
    assert_eq!(sm.delivery.sessions_per_item.sum, 3);

    // Derived per-done & quality rates exclude analysis report interactions/stalls/reopens while keeping total counts visible:
    // - ST-1 has 3 resolved decisions + 1 owner message; ST-10 report publish approval + note are excluded from human.per_done (4 / 2 = 2.0).
    // - ST-10 and ST-3 both stall (fails["stall"] == 2), while fails_per_done (0.5) and stalled_then_done (0.0) exclude ST-10.
    // - ST-12's report reopen mark is excluded from quality.reopened (0).
    assert_eq!(sm.quality.reworks_per_done, Some(0.5));
    assert_eq!(sm.quality.fails.get("stall"), Some(&2));
    assert_eq!(sm.quality.fails_per_done, Some(0.5));
    assert_eq!(sm.quality.stalled_then_done, Some(0.0));
    assert_eq!(sm.quality.reopened, 0);
    assert_eq!(sm.human.decisions, 4);
    assert_eq!(sm.human.messages, 2);
    assert_eq!(sm.human.per_done, Some(2.0));

    // Total usage/spend stays honest and includes analysis report tokens (120 + 240 + 600 = 960).
    assert_eq!(sm.usage.total, 960);

    // Direct ItemStats::completed agrees with summary/drill-down.
    let scope = ReportScope {
        ws: WS,
        lo: T0,
        hi: T0 + 24 * HOUR,
        project: None,
        bot: None,
    };
    let mut direct_completed: Vec<String> = s
        .read(|c| ItemStats(c).completed(scope))
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect();
    direct_completed.sort();
    assert_eq!(direct_completed, ["ST-1", "ST-2"]);

    // Scoped summaries by bot & project only count the genuine completed item in each slice,
    // and exercise `DecisionReads::created` with item filters (`items AS i`).
    for (bot, expected_done) in [("dev", 1_i64), ("rev", 1_i64)] {
        let bq = Query {
            bot: Some(bot.into()),
            ..q.clone()
        };
        let bs = s.read(|c| summary(c, &bq)).unwrap().unwrap();
        assert_eq!(bs.throughput.done, expected_done, "bot {bot}");
        assert_eq!(bs.time.lead.n, expected_done as usize, "bot {bot} lead.n");
        assert_eq!(bs.quality.reopened, 0, "bot {bot} reopened");
        if bot == "dev" {
            assert_eq!(bs.throughput.drop_rate, Some(0.5), "bot dev drop_rate");
            assert_eq!(
                bs.quality.reworks_per_done,
                Some(1.0),
                "bot dev reworks_per_done"
            );
            assert_eq!(
                bs.quality.fails_per_done,
                Some(1.0),
                "bot dev fails_per_done excludes ST-10"
            );
            assert_eq!(
                bs.human.per_done,
                Some(4.0),
                "bot dev per_done excludes ST-10"
            );
            assert_eq!(
                bs.quality.stalled_then_done,
                Some(0.0),
                "bot dev stalled_then_done excludes ST-10"
            );
        } else {
            assert_eq!(bs.throughput.drop_rate, Some(0.0), "bot rev drop_rate");
            assert_eq!(
                bs.quality.reworks_per_done,
                Some(0.0),
                "bot rev reworks_per_done"
            );
            assert_eq!(
                bs.quality.fails_per_done,
                Some(0.0),
                "bot rev fails_per_done"
            );
            assert_eq!(bs.human.per_done, Some(0.0), "bot rev per_done");
            assert_eq!(
                bs.quality.stalled_then_done, None,
                "bot rev stalled_then_done"
            );
        }
    }
    for (project, expected_done) in [("p1", 1_i64), ("p2", 1_i64)] {
        let pq = Query {
            project: Some(project.into()),
            ..q.clone()
        };
        let ps = s.read(|c| summary(c, &pq)).unwrap().unwrap();
        assert_eq!(ps.throughput.done, expected_done, "project {project}");
        assert_eq!(
            ps.time.lead.n, expected_done as usize,
            "project {project} lead.n"
        );
    }

    // Series: Done by day (total, by bot, by project), Done by hour, and Lead by day.
    let done_day = s
        .read(|c| views::series(c, &q, Metric::Done, "none", Bucket::Day))
        .unwrap();
    assert_eq!(done_day.series[0].values, vec![Some(2.0)]);

    let done_bot = s
        .read(|c| views::series(c, &q, Metric::Done, "bot", Bucket::Day))
        .unwrap();
    let bot_val = |k: &str| {
        done_bot
            .series
            .iter()
            .find(|l| l.key == k)
            .and_then(|l| l.values[0])
    };
    assert_eq!(bot_val("dev"), Some(1.0));
    assert_eq!(bot_val("rev"), Some(1.0));

    let done_project = s
        .read(|c| views::series(c, &q, Metric::Done, "project", Bucket::Day))
        .unwrap();
    let proj_val = |k: &str| {
        done_project
            .series
            .iter()
            .find(|l| l.key == k)
            .and_then(|l| l.values[0])
    };
    assert_eq!(proj_val("p1"), Some(1.0));
    assert_eq!(proj_val("p2"), Some(1.0));

    let done_hour = s
        .read(|c| {
            views::series(
                c,
                &q,
                Metric::Done,
                "none",
                Bucket::Hour {
                    now: T0 + 25 * HOUR,
                },
            )
        })
        .unwrap();
    let hour_vals = &done_hour.series[0].values;
    assert_eq!(hour_vals[0], Some(0.0)); // reopened ST-12 completed at m(20)
    assert_eq!(hour_vals[1], Some(1.0)); // ST-1 only, not ST-10
    assert_eq!(hour_vals[2], Some(1.0)); // ST-2 only, not ST-11
    let hour_sum: f64 = hour_vals.iter().flatten().sum();
    assert_eq!(hour_sum, 2.0);

    let lead_day = s
        .read(|c| views::series(c, &q, Metric::Lead, "none", Bucket::Day))
        .unwrap();
    assert_eq!(lead_day.series[0].key, "p50");
    assert_eq!(lead_day.series[0].values, vec![Some((60 * MIN) as f64)]);
    assert_eq!(lead_day.series[1].key, "p85");
    assert_eq!(lead_day.series[1].values, vec![Some((120 * MIN) as f64)]);

    // Drill-down: `only=done` (whole day and per hour) must match Metric::Done and throughput.done.
    let done_page = s
        .read(|c| views::items(c, &q, "done_at", Some("done"), None, 100, 0))
        .unwrap();
    assert_eq!(done_page.total as i64, sm.throughput.done);
    let mut done_ids: Vec<String> = done_page.rows.iter().map(|r| r.item_id.clone()).collect();
    done_ids.sort();
    assert_eq!(done_ids, ["ST-1", "ST-2"]);

    for (hr, expected) in [(0, vec![]), (1, vec!["ST-1"]), (2, vec!["ST-2"])] {
        let p = s
            .read(|c| views::items(c, &q, "done_at", Some("done"), Some(hr), 100, 0))
            .unwrap();
        let ids: Vec<String> = p.rows.into_iter().map(|r| r.item_id).collect();
        assert_eq!(ids, expected, "hour {hr}");
    }

    let created_page = s
        .read(|c| views::items(c, &q, "est", Some("created"), None, 100, 0))
        .unwrap();
    assert_eq!(created_page.total as i64, sm.throughput.created);

    // Unfiltered item table (`TopItems`) keeps analysis report cost/tokens visible.
    let all_page = s
        .read(|c| views::items(c, &q, "tokens", None, None, 100, 0))
        .unwrap();
    let st10_row = all_page
        .rows
        .iter()
        .find(|r| r.item_id == "ST-10")
        .expect("ST-10 visible in unfiltered cost table");
    assert_eq!(st10_row.tokens, 600);

    // Individual item detail on a closed analysis report keeps its done_at timestamp intact.
    let detail = s
        .read(|c| views::item_detail(c, "ST-10", m(300), true))
        .unwrap()
        .expect("ST-10 detail")
        .1;
    assert_eq!(detail.facts.done_at, Some(m(65)));
}

#[test]
fn reworks_per_done_excludes_analysis_report_reworks() {
    let (_d, s) = store();
    // Reopened analysis report ST-12 gets a rework verdict: total reworks rises to 2,
    // while reworks_per_done must still exclude ST-12 on both sides (1 / 2 = 0.5, not 1.0).
    seed_accept_rework(&s, "d_reopen_rework", "ST-12", m(45), m(50)).unwrap();
    refresh::rebuild(&s, WS).unwrap();

    let q = day_query();
    let sm = s.read(|c| summary(c, &q)).unwrap().unwrap();
    assert_eq!(sm.throughput.done, 2);
    assert_eq!(sm.quality.reworks, 2);
    assert_eq!(sm.quality.reworks_per_done, Some(0.5));

    let dev = Query {
        bot: Some("dev".into()),
        ..q.clone()
    };
    let dev_sm = s.read(|c| summary(c, &dev)).unwrap().unwrap();
    assert_eq!(dev_sm.throughput.done, 1);
    assert_eq!(dev_sm.quality.reworks, 2);
    assert_eq!(dev_sm.quality.reworks_per_done, Some(1.0));

    // When only a reworked analysis report exists (`done == 0`), `reworks_per_done` must be `None`.
    let (_d2, only) = base_store();
    seed_only_report_item(&only, "R-1", "dev", m(0)).unwrap();
    seed_item_mark(
        &only,
        "R-1",
        m(10),
        "status",
        Some("active"),
        Some("completed"),
        "steve",
    )
    .unwrap();
    seed_accept_rework(&only, "d_r1", "R-1", m(5), m(8)).unwrap();
    refresh::rebuild(&only, WS).unwrap();

    let only_sm = only.read(|c| summary(c, &day_query())).unwrap().unwrap();
    assert_eq!(only_sm.throughput.done, 0);
    assert_eq!(only_sm.quality.reworks, 1);
    assert_eq!(only_sm.quality.reworks_per_done, None);
}

#[test]
fn drop_rate_excludes_analysis_report_cancellations() {
    let (_d, s) = store();
    // Reopened analysis report ST-12 is cancelled: raw `dropped` rises to 2 (net = 6 - 5 - 2 = -1),
    // while `drop_rate` excludes ST-12 on both sides (1 / (2 + 1), not 2 / (2 + 2) = 0.5).
    seed_item_mark(
        &s,
        "ST-12",
        m(45),
        "status",
        Some("active"),
        Some("cancelled"),
        "usr_1",
    )
    .unwrap();
    refresh::rebuild(&s, WS).unwrap();

    let q = day_query();
    let sm = s.read(|c| summary(c, &q)).unwrap().unwrap();
    assert_eq!(sm.throughput.done, 2);
    assert_eq!(sm.throughput.dropped, 2);
    assert_eq!(sm.throughput.net, -1);
    assert_eq!(sm.throughput.drop_rate, Some(1.0 / 3.0));

    let dev = Query {
        bot: Some("dev".into()),
        ..q.clone()
    };
    let dev_sm = s.read(|c| summary(c, &dev)).unwrap().unwrap();
    assert_eq!(dev_sm.throughput.done, 1);
    assert_eq!(dev_sm.throughput.dropped, 2);
    assert_eq!(dev_sm.throughput.drop_rate, Some(0.5));

    // When only a cancelled analysis report exists (`done == 0`), `drop_rate` must be `None`, not `1.0`.
    let (_d2, only) = base_store();
    seed_only_report_item(&only, "R-1", "dev", m(0)).unwrap();
    seed_item_mark(
        &only,
        "R-1",
        m(10),
        "status",
        Some("active"),
        Some("cancelled"),
        "usr_1",
    )
    .unwrap();
    refresh::rebuild(&only, WS).unwrap();

    let only_sm = only.read(|c| summary(c, &day_query())).unwrap().unwrap();
    assert_eq!(only_sm.throughput.done, 0);
    assert_eq!(only_sm.throughput.dropped, 1);
    assert_eq!(only_sm.throughput.drop_rate, None);
}

#[test]
fn fails_per_done_excludes_analysis_report_failures() {
    let (_d, s) = store();
    // Add an error failure on reopened report ST-12 in addition to ST-10's stall:
    // raw `fails` keeps both visible (stall=2, error=1), while `fails_per_done` only counts ST-3 (1 / 2 = 0.5).
    seed_item_mark(&s, "ST-12", m(45), "fail", None, Some("error"), "dev").unwrap();
    refresh::rebuild(&s, WS).unwrap();

    let q = day_query();
    let sm = s.read(|c| summary(c, &q)).unwrap().unwrap();
    assert_eq!(sm.quality.fails.get("stall"), Some(&2));
    assert_eq!(sm.quality.fails.get("error"), Some(&1));
    assert_eq!(sm.quality.fails_per_done, Some(0.5));

    let dev = Query {
        bot: Some("dev".into()),
        ..q.clone()
    };
    let dev_sm = s.read(|c| summary(c, &dev)).unwrap().unwrap();
    assert_eq!(dev_sm.throughput.done, 1);
    assert_eq!(dev_sm.quality.fails.get("stall"), Some(&2));
    assert_eq!(dev_sm.quality.fails.get("error"), Some(&1));
    assert_eq!(dev_sm.quality.fails_per_done, Some(1.0));

    let rev = Query {
        bot: Some("rev".into()),
        ..q
    };
    let rev_sm = s.read(|c| summary(c, &rev)).unwrap().unwrap();
    assert_eq!(rev_sm.quality.fails_per_done, Some(0.0));

    // When only a failed analysis report exists (`done == 0`), `fails_per_done` must be `None`.
    let (_d2, only) = base_store();
    seed_only_report_item(&only, "R-1", "dev", m(0)).unwrap();
    seed_item_mark(
        &only,
        "R-1",
        m(10),
        "status",
        Some("active"),
        Some("completed"),
        "steve",
    )
    .unwrap();
    seed_item_mark(&only, "R-1", m(5), "fail", None, Some("error"), "dev").unwrap();
    refresh::rebuild(&only, WS).unwrap();

    let only_sm = only.read(|c| summary(c, &day_query())).unwrap().unwrap();
    assert_eq!(only_sm.throughput.done, 0);
    assert_eq!(only_sm.quality.fails.get("error"), Some(&1));
    assert_eq!(only_sm.quality.fails_per_done, None);
}
