//! 159: single user time zone source (`users.timezone`), deterministic legacy `'UTC'` repair,
//! duplicate storage cleanup, and replacement brief-alarm trigger.

use rusqlite::Connection;
use steve_store::db;

fn user_tz(c: &Connection, id: &str) -> Option<String> {
    c.query_row("SELECT timezone FROM users WHERE id = ?", [id], |r| {
        r.get(0)
    })
    .unwrap()
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn migration_159_repairs_default_utc_and_preserves_explicit_or_ambiguous_choices() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite3");
    db::testkit::migrate_to(&path, 158).unwrap();

    let c = Connection::open(&path).unwrap();
    c.execute_batch(
        "INSERT INTO workspaces(id,name,created) VALUES
           ('default','Default',1),
           ('ws_tz','WS TZ',2),
           ('ws_stats','WS Stats',3),
           ('ws_utc','WS Explicit UTC',4),
           ('ws_quiet_sh','WS Quiet + Shanghai',5),
           ('ws_invalid_contact','WS Invalid Contact',6),
           ('ws_audit_other','WS Audit Other',7),
           ('ws_stats_changed','WS Stats Changed',8),
           ('ws_stats_orphan','WS Stats Orphan',9);
         INSERT INTO users(id,workspace_id,subject,name,role,created) VALUES
           ('u_new','default','s_new','New','member',1),
           ('u_default_utc','default','s_def','Default UTC','owner',1),
           ('u_explicit_non_utc','default','s_ny','NY','member',2),
           ('u_audit_utc','default','s_aud','Audit UTC','member',3),
           ('u_audit_utc_wins','ws_audit_other','s_aud2','Audit UTC Wins','owner',12),
           ('u_ambiguous_quiet_utc','default','s_qutc','Quiet UTC','member',4),
           ('u_quiet_with_shanghai','ws_quiet_sh','s_qsh','Quiet SH','owner',5),
           ('u_ws_tz','ws_tz','s_wstz','WS Owner','owner',6),
           ('u_ws_stats','ws_stats','s_wsst','Stats Owner','owner',7),
           ('u_ws_explicit_utc','ws_utc','s_wsutc','UTC Owner','owner',8),
           ('u_me_iana','default','s_me','Me IANA','member',9),
           ('u_me_freetext','default','s_ft','Me Freetext','member',10),
           ('u_me_utc','default','s_meutc','Me UTC','member',11),
           ('u_me_invalid_iana','ws_invalid_contact','s_inv','Invalid IANA','owner',13),
           ('u_stats_changed','ws_stats_changed','s_stch','Stats Changed','owner',14);
         INSERT INTO workspace_members(workspace_id,user_id,role,created) VALUES
           ('default','u_default_utc','owner',1),
           ('ws_quiet_sh','u_quiet_with_shanghai','owner',1),
           ('ws_tz','u_ws_tz','owner',1),
           ('ws_stats','u_ws_stats','owner',1),
           ('ws_utc','u_ws_explicit_utc','owner',1),
           ('ws_invalid_contact','u_me_invalid_iana','owner',1),
           ('ws_audit_other','u_audit_utc_wins','owner',1),
           ('ws_stats_changed','u_stats_changed','owner',1);

         -- Auto-default 'UTC' from enabling notifications without quiet hours -> must become NULL (follow Hub)
         INSERT INTO notification_policies(workspace_id,user_id,enabled,mode,timezone,consented_at,consent_since_seq,updated)
           VALUES('default','u_default_utc',1,'now','UTC',10,0,10);

         -- Explicit non-UTC in notification_policies -> must be preserved
         INSERT INTO notification_policies(workspace_id,user_id,enabled,mode,timezone,consented_at,consent_since_seq,updated)
           VALUES('default','u_explicit_non_utc',1,'now','America/New_York',10,0,10);

         -- Explicit switch from Asia/Shanghai to UTC in audit history -> must preserve 'UTC'
         INSERT INTO notification_policies(workspace_id,user_id,enabled,mode,timezone,consented_at,consent_since_seq,updated)
           VALUES('default','u_audit_utc',1,'now','UTC',10,0,20);
         INSERT INTO audit(workspace_id,ts,actor,action,target,detail)
           VALUES('default',10,'u_audit_utc','notification.policy.updated','u_audit_utc','{\"timezone\":\"Asia/Shanghai\"}'),
                 ('default',20,'u_audit_utc','notification.policy.updated','u_audit_utc','{\"timezone\":\"UTC\"}');

         -- Copilot #5 regression: older non-UTC sources (another workspace policy, own contact card,
         -- and owner workspace settings.tz at t=10) must NOT override a newer explicit switch to UTC at t=30.
         INSERT INTO notification_policies(workspace_id,user_id,enabled,mode,timezone,consented_at,consent_since_seq,updated)
           VALUES('ws_audit_other','u_audit_utc_wins',1,'now','Asia/Shanghai',10,0,10),
                 ('default','u_audit_utc_wins',1,'now','UTC',10,0,30);
         INSERT INTO audit(workspace_id,ts,actor,action,target,detail)
           VALUES('default',20,'u_audit_utc_wins','notification.policy.updated','u_audit_utc_wins','{\"timezone\":\"Asia/Shanghai\"}'),
                 ('default',30,'u_audit_utc_wins','notification.policy.updated','u_audit_utc_wins','{\"timezone\":\"UTC\"}');
         INSERT INTO settings(workspace_id,key,value,updated)
           VALUES('ws_audit_other','tz','\"Asia/Tokyo\"',10);

         -- Ambiguous: UTC with quiet hours enabled and no conflicting non-UTC zone -> conservatively keep 'UTC'
         INSERT INTO notification_policies(workspace_id,user_id,enabled,mode,timezone,quiet_start,quiet_end,consented_at,consent_since_seq,updated)
           VALUES('default','u_ambiguous_quiet_utc',1,'now','UTC',1320,420,10,0,10);

         -- UTC with quiet hours enabled, BUT explicit Asia/Shanghai in workspace settings -> migrate to Asia/Shanghai
         INSERT INTO notification_policies(workspace_id,user_id,enabled,mode,timezone,quiet_start,quiet_end,consented_at,consent_since_seq,updated)
           VALUES('ws_quiet_sh','u_quiet_with_shanghai',1,'now','UTC',1320,420,10,0,10);
         INSERT INTO settings(workspace_id,key,value,updated) VALUES('ws_quiet_sh','tz','\"Asia/Shanghai\"',15);

         -- Legacy workspace settings.tz / stats.tz
         INSERT INTO settings(workspace_id,key,value,updated) VALUES
           ('ws_tz','tz','\"Asia/Tokyo\"',10),
           ('ws_stats','stats.tz','\"Europe/Berlin\"',10),
           ('ws_utc','stats.tz','\"UTC\"',10),
           ('ws_invalid_contact','tz','\"Asia/Seoul\"',10),
           ('ws_stats_changed','stats.tz','\"UTC\"',10),
           ('ws_stats_orphan','stats.tz','\"UTC\"',10);
         -- Owner of ws_stats_changed has newer notification policy Asia/Shanghai -> effective stats tz changes UTC -> Asia/Shanghai
         INSERT INTO notification_policies(workspace_id,user_id,enabled,mode,timezone,consented_at,consent_since_seq,updated)
           VALUES('ws_stats_changed','u_stats_changed',1,'now','Asia/Shanghai',10,0,25);

         -- Own contact ('Me') tz attrs: valid IANA, free-text, explicit UTC, invalid slash string ('Mars/Base'),
         -- older non-UTC on u_audit_utc_wins, and another colleague's tz attr
         INSERT INTO parties(id,workspace_id,type,name,user_id,status,created_by,created,updated) VALUES
           ('p_me_iana','default','contact','Me IANA','u_me_iana','active','u_me_iana',1,1),
           ('p_me_ft','default','contact','Me Freetext','u_me_freetext','active','u_me_freetext',1,1),
           ('p_me_utc','default','contact','Me UTC','u_me_utc','active','u_me_utc',1,1),
           ('p_me_inv','ws_invalid_contact','contact','Me Invalid','u_me_invalid_iana','active','u_me_invalid_iana',1,1),
           ('p_me_aud2','ws_audit_other','contact','Me Aud2','u_audit_utc_wins','active','u_audit_utc_wins',1,1),
           ('p_colleague','default','contact','Colleague',NULL,'active','u_default_utc',1,1);
         INSERT INTO attr_values(id,workspace_id,party_id,key,label,value,level,source,status,created,updated) VALUES
           ('a1','default','p_me_iana','tz','时区','Europe/Paris','public','manual','confirmed',1,1),
           ('a2','default','p_me_ft','tz','时区','北京时间','public','manual','confirmed',1,1),
           ('a3','default','p_me_utc','tz','时区','UTC','public','manual','confirmed',1,1),
           ('a4','default','p_colleague','tz','时区','America/Los_Angeles','public','manual','confirmed',1,1),
           ('a5','ws_invalid_contact','p_me_inv','tz','时区','Mars/Base','public','manual','confirmed',1,100),
           ('a6','ws_audit_other','p_me_aud2','tz','时区','Europe/London','public','manual','confirmed',1,10);

         -- Existing morning brief should be marked dirty so it replans after migration
         INSERT INTO flows(id,workspace_id,kind,name,enabled,graph,origin,schedule,created_by,created,updated)
           VALUES('flw_brief','default','schedule','晨报',1,'{}','steve','{\"requester\":\"u_default_utc\",\"when\":\"工作日 08:30\",\"cron\":\"30 8 * * 1-5\",\"tz\":\"UTC\",\"what\":\"\",\"bot\":\"\",\"mode\":\"brief\"}','u_default_utc',1,1);",
    )
    .unwrap();

    db::migrate(&c).unwrap();
    db::migrate(&c).unwrap();
    assert_eq!(db::compat(&c).unwrap().schema, db::SCHEMA_VERSION);

    // 1) New user -> NULL (follows Hub)
    assert_eq!(user_tz(&c, "u_new"), None);
    // 2) Legacy auto-default UTC without quiet hours -> repaired to NULL (follows Hub)
    assert_eq!(user_tz(&c, "u_default_utc"), None);
    // 3) Explicit non-UTC in notification_policies -> preserved
    assert_eq!(
        user_tz(&c, "u_explicit_non_utc").as_deref(),
        Some("America/New_York")
    );
    // 4) Explicit switch to UTC in audit -> preserved, even over older non-UTC contact/workspace/other-ws policy
    assert_eq!(user_tz(&c, "u_audit_utc").as_deref(), Some("UTC"));
    assert_eq!(user_tz(&c, "u_audit_utc_wins").as_deref(), Some("UTC"));
    // 5) Ambiguous quiet-hours UTC with no conflicting zone -> preserved
    assert_eq!(user_tz(&c, "u_ambiguous_quiet_utc").as_deref(), Some("UTC"));
    // 6) Quiet-hours UTC overridden by explicit Asia/Shanghai elsewhere -> Asia/Shanghai
    assert_eq!(
        user_tz(&c, "u_quiet_with_shanghai").as_deref(),
        Some("Asia/Shanghai")
    );
    // 7) Legacy settings.tz / stats.tz backfilled for workspace owners
    assert_eq!(user_tz(&c, "u_ws_tz").as_deref(), Some("Asia/Tokyo"));
    assert_eq!(user_tz(&c, "u_ws_stats").as_deref(), Some("Europe/Berlin"));
    assert_eq!(user_tz(&c, "u_ws_explicit_utc").as_deref(), Some("UTC"));
    // 8) Own contact IANA & explicit UTC backfilled; free-text and invalid slash strings ('Mars/Base') ignored
    assert_eq!(user_tz(&c, "u_me_iana").as_deref(), Some("Europe/Paris"));
    assert_eq!(user_tz(&c, "u_me_freetext"), None);
    assert_eq!(user_tz(&c, "u_me_utc").as_deref(), Some("UTC"));
    assert_eq!(
        user_tz(&c, "u_me_invalid_iana").as_deref(),
        Some("Asia/Seoul"),
        "invalid contact tz Mars/Base must not block workspace settings.tz fallback"
    );
    assert_eq!(
        user_tz(&c, "u_stats_changed").as_deref(),
        Some("Asia/Shanghai")
    );

    // 9) Workspaces whose effective stats timezone changed are flagged in stat_rebuild_pending;
    //    unchanged workspaces (default: None->None, ws_stats: Berlin->Berlin, ws_utc: UTC->UTC) are not.
    let mut pending_ws: Vec<String> = c
        .prepare("SELECT workspace_id FROM stat_rebuild_pending ORDER BY workspace_id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    pending_ws.sort();
    assert_eq!(
        pending_ws,
        vec![
            "ws_audit_other",
            "ws_invalid_contact",
            "ws_quiet_sh",
            "ws_stats_changed",
            "ws_stats_orphan",
            "ws_tz",
        ]
    );

    // Duplicate storage removed; non-me colleague's tz attr preserved
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM pragma_table_info('notification_policies') WHERE name='timezone'"
        ),
        0
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM settings WHERE key IN ('tz','stats.tz')"
        ),
        0
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM attr_values WHERE key='tz' AND party_id IN ('p_me_iana','p_me_ft','p_me_utc')"
        ),
        0
    );
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM attr_values WHERE key='tz' AND party_id='p_colleague' AND value='America/Los_Angeles'"
        ),
        1
    );

    // Existing brief marked dirty for immediate replanning
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM time_alarm_dirty WHERE workspace_id='default' AND subject='brief:flw_brief'"
        ),
        1
    );

    // Replacement trigger fires only when the brief owner's users.timezone changes
    c.execute_batch("DELETE FROM time_alarm_dirty;").unwrap();
    c.execute(
        "UPDATE users SET name='Renamed' WHERE id='u_default_utc'",
        [],
    )
    .unwrap();
    assert_eq!(count(&c, "SELECT count(*) FROM time_alarm_dirty"), 0);
    c.execute(
        "UPDATE users SET timezone='Asia/Shanghai' WHERE id='u_default_utc'",
        [],
    )
    .unwrap();
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM time_alarm_dirty WHERE subject='brief:flw_brief'"
        ),
        1
    );
    assert_eq!(
        count(&c, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
}
