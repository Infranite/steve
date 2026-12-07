//! 181: delete retired navigation counters and rewrite persisted `changesets.href` routes (#1120).

use rusqlite::{Connection, params};
use steve_store::{NoPublisher, Store, db};

#[test]
fn migration_181_prunes_retired_nav_telemetry_and_rewrites_changeset_hrefs() {
    let migration_sql = include_str!("../migrations/181.sql");
    let before = db::MIGRATIONS
        .iter()
        .position(|sql| *sql == migration_sql)
        .expect("181.sql registered in db::MIGRATIONS");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("steve_181.sqlite3");
    db::testkit::migrate_to(&path, before).unwrap();

    let href_cases = [
        // Exact matches for all 16 prefix rules.
        (
            "cs_dev_overview",
            "#/devices/overview",
            "#/settings/mydevices",
        ),
        (
            "cs_dev_nodes",
            "#/devices/nodes",
            "#/settings/mydevices/nodes",
        ),
        (
            "cs_dev_clients",
            "#/devices/clients",
            "#/settings/mydevices/clients",
        ),
        ("cs_dev_hub", "#/devices/hub", "#/settings/devices"),
        ("cs_dev_monitor", "#/devices/monitor", "#/settings/health"),
        ("cs_dev_root", "#/devices", "#/settings/mydevices"),
        ("cs_signals", "#/signals", "#/auto/signals"),
        (
            "cs_integrations",
            "#/integrations",
            "#/settings/connections",
        ),
        (
            "cs_accounts",
            "#/accounts",
            "#/settings/connections/accounts",
        ),
        ("cs_github", "#/github", "#/settings/connections/github"),
        ("cs_caps", "#/capabilities", "#/settings/caps"),
        ("cs_vault", "#/vault", "#/settings/vault"),
        ("cs_set_data", "#/settings/data", "#/settings/retention"),
        ("cs_set_stats", "#/settings/stats", "#/settings/models"),
        (
            "cs_set_runtime",
            "#/settings/runtime",
            "#/settings/mydevices",
        ),
        (
            "cs_set_accounts",
            "#/settings/accounts",
            "#/settings/connections/accounts",
        ),
        // Longest-prefix precedence with subpaths and queries.
        (
            "cs_dev_hub_sub",
            "#/devices/hub/upgrade",
            "#/settings/devices/upgrade",
        ),
        (
            "cs_dev_nodes_q",
            "#/devices/nodes/n_1?tab=logs",
            "#/settings/mydevices/nodes/n_1?tab=logs",
        ),
        (
            "cs_dev_mon_q",
            "#/devices/monitor?range=1h",
            "#/settings/health?range=1h",
        ),
        (
            "cs_dev_extra_sub",
            "#/devices/extra/sub",
            "#/settings/mydevices/extra/sub",
        ),
        (
            "cs_acc_sub_q",
            "#/accounts/acc_1?tab=perms",
            "#/settings/connections/accounts/acc_1?tab=perms",
        ),
        ("cs_sig_q", "#/signals?e=ev_1", "#/auto/signals?e=ev_1"),
        (
            "cs_gh_sub_q",
            "#/github/ghr_1?tab=pr",
            "#/settings/connections/github/ghr_1?tab=pr",
        ),
        (
            "cs_int_sub",
            "#/integrations/feishu/reg_1",
            "#/settings/connections/feishu/reg_1",
        ),
        (
            "cs_set_acc_sub",
            "#/settings/accounts/acc_9",
            "#/settings/connections/accounts/acc_9",
        ),
        (
            "cs_set_data_sub",
            "#/settings/data/export",
            "#/settings/retention/export",
        ),
        // Non-matching boundaries and canonical routes must stay untouched.
        ("cs_bound_num", "#/devices2", "#/devices2"),
        ("cs_bound_under", "#/devices_old", "#/devices_old"),
        (
            "cs_bound_word",
            "#/settings/database",
            "#/settings/database",
        ),
        (
            "cs_canonical",
            "#/settings/connections/accounts/acc_2",
            "#/settings/connections/accounts/acc_2",
        ),
        ("cs_general", "#/settings/general", "#/settings/general"),
        ("cs_item", "#/items/ST-1", "#/items/ST-1"),
        ("cs_empty", "", ""),
    ];

    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("INSERT INTO workspaces(id,name,created) VALUES('default','Fixture',1);")
            .unwrap();

        for label in [
            "integrations",
            "capabilities",
            "signals",
            "devices",
            "accounts",
            "vault",
            "github",
            "settings",
        ] {
            c.execute(
                "INSERT INTO telemetry_daily(workspace_id,day,metric,label,value) VALUES('default','2026-12-06','web.nav.open',?1,5)",
                params![label],
            )
            .unwrap();
        }
        // Different metric with the same label string must not be deleted.
        c.execute(
            "INSERT INTO telemetry_daily(workspace_id,day,metric,label,value) VALUES('default','2026-12-06','web.nav.other','devices',9)",
            [],
        )
        .unwrap();

        for (id, before_href, _) in href_cases {
            c.execute(
                "INSERT INTO changesets(id,workspace_id,target_type,target_id,target_revision,title,href,changes,ops,before,status,origin,request,basis,created_by,created,applied,undone)
                 VALUES(?1,'default','settings',NULL,NULL,'Draft',?2,'[]','[]',NULL,'draft','chat','','','u_1',10,NULL,NULL)",
                params![id, before_href],
            )
            .unwrap();
        }
    }

    let store = Store::open(&path, NoPublisher).unwrap();
    assert_eq!(store.schema_compat().unwrap().schema, db::SCHEMA_VERSION);
    drop(store);

    {
        let c = Connection::open(&path).unwrap();
        let mut stmt = c
            .prepare("SELECT metric, label, value FROM telemetry_daily ORDER BY metric, label")
            .unwrap();
        let rows: Vec<(String, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("web.nav.open".into(), "settings".into(), 5),
                ("web.nav.other".into(), "devices".into(), 9),
            ]
        );

        for (id, _, expected_href) in href_cases {
            let got: String = c
                .query_row("SELECT href FROM changesets WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(got, expected_href, "mismatch for {id}");
        }
    }

    // Reopening the database is idempotent.
    let store2 = Store::open(&path, NoPublisher).unwrap();
    drop(store2);
    let c2 = Connection::open(&path).unwrap();
    let got: String = c2
        .query_row(
            "SELECT href FROM changesets WHERE id = 'cs_dev_hub_sub'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(got, "#/settings/devices/upgrade");
}
